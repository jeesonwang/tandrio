use std::collections::HashSet;
use std::time::{Duration, Instant};

use rmcp::model::{
    ClientRequest, ListToolsRequest, ListToolsResult, PaginatedRequestParams, ServerResult, Tool,
};
use rmcp::service::{Peer, PeerRequestOptions, RoleClient, ServiceError};
use tokio_util::sync::CancellationToken;

use crate::config::McpError;
use crate::names::{is_name_segment, qualified_name};
use crate::{MAX_PAGES_PER_SERVER, MAX_TOOLS_PER_SERVER, MAX_TOOL_SCHEMA_BYTES};

#[derive(Clone, Debug)]
pub(crate) struct CatalogEntry {
    pub raw_name: String,
    pub description: String,
    pub schema: serde_json::Value,
}

#[derive(Clone, Debug)]
pub(crate) struct IngestedTools {
    pub entries: Vec<CatalogEntry>,
    pub diagnostics: Vec<String>,
}

pub(crate) fn resource_names(items: &[serde_json::Value]) -> Vec<(String, String)> {
    items
        .iter()
        .filter_map(|item| {
            let uri = item.get("uri").and_then(serde_json::Value::as_str)?;
            if uri.trim().is_empty() {
                return None;
            }
            let name = item
                .get("name")
                .and_then(serde_json::Value::as_str)
                .filter(|name| !name.trim().is_empty())
                .unwrap_or(uri)
                .to_string();
            Some((uri.to_string(), name))
        })
        .collect()
}

pub fn normalize_input_schema(schema: serde_json::Value) -> Result<serde_json::Value, McpError> {
    let mut object = match schema {
        serde_json::Value::Object(object) => object,
        _ => {
            return Err(McpError::InvalidCatalog(
                "tool input schema must be a JSON object".into(),
            ));
        }
    };

    match object.get("type") {
        None => {
            object.insert("type".into(), serde_json::json!("object"));
        }
        Some(serde_json::Value::String(kind)) if kind == "object" => {}
        Some(_) => {
            return Err(McpError::InvalidCatalog(
                "tool input schema type must be object".into(),
            ));
        }
    }
    object
        .entry("properties")
        .or_insert_with(|| serde_json::json!({}));
    Ok(serde_json::Value::Object(object))
}

pub(crate) fn ingest_tools(server: &str, tools: &[Tool]) -> Result<IngestedTools, McpError> {
    let mut seen = HashSet::new();
    let mut entries = Vec::new();
    let mut diagnostics = Vec::new();
    for tool in tools {
        if entries.len() >= MAX_TOOLS_PER_SERVER {
            return Err(McpError::CatalogLimit(format!(
                "server '{server}' exceeds {MAX_TOOLS_PER_SERVER} tools"
            )));
        }
        let raw_name = tool.name.as_ref();
        if raw_name.contains("__") || !is_name_segment(raw_name) {
            diagnostics.push(format!("skipped tool '{raw_name}': illegal MCP name"));
            continue;
        }
        if !seen.insert(raw_name.to_string()) {
            return Err(McpError::InvalidCatalog(format!(
                "server '{server}' repeated tool name '{raw_name}'"
            )));
        }
        if let Err(err) = qualified_name(server, raw_name) {
            diagnostics.push(format!("skipped tool '{raw_name}': {err}"));
            continue;
        }
        if !tool_is_model_visible(tool) {
            diagnostics.push(format!("skipped tool '{raw_name}': app-only visibility"));
            continue;
        }
        let description = tool.description.as_deref().unwrap_or("").to_string();
        let schema = serde_json::Value::Object((*tool.input_schema).clone());
        let schema = match normalize_input_schema(schema) {
            Ok(schema) => schema,
            Err(err) => {
                diagnostics.push(format!("skipped tool '{raw_name}': {err}"));
                continue;
            }
        };
        let encoded = serde_json::to_vec(&schema).unwrap_or_default();
        if encoded.len().saturating_add(description.len()) > MAX_TOOL_SCHEMA_BYTES {
            return Err(McpError::CatalogLimit(format!(
                "server '{server}' tool '{raw_name}' schema exceeds {MAX_TOOL_SCHEMA_BYTES} bytes"
            )));
        }
        entries.push(CatalogEntry {
            raw_name: raw_name.to_string(),
            description,
            schema,
        });
    }
    Ok(IngestedTools {
        entries,
        diagnostics,
    })
}

pub(crate) async fn list_server_tools(
    server: &str,
    peer: &Peer<RoleClient>,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<IngestedTools, McpError> {
    let mut cursor: Option<String> = None;
    let mut seen_cursors = HashSet::new();
    let mut collected = Vec::new();
    for page in 0..MAX_PAGES_PER_SERVER {
        if cancel.is_cancelled() {
            return Err(McpError::Cancelled);
        }
        if Instant::now() >= deadline {
            return Err(McpError::Timeout);
        }
        if let Some(current) = &cursor {
            if !seen_cursors.insert(current.clone()) {
                return Err(McpError::CatalogLimit(format!(
                    "server '{server}' repeated tools/list cursor"
                )));
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        let page_result = list_tools_page(
            peer,
            Some(PaginatedRequestParams::default().with_cursor(cursor.clone())),
            remaining,
            cancel,
        )
        .await?;
        collected.extend(page_result.tools.iter().cloned());
        if collected.len() > MAX_TOOLS_PER_SERVER {
            return Err(McpError::CatalogLimit(format!(
                "server '{server}' exceeds {MAX_TOOLS_PER_SERVER} tools"
            )));
        }
        match next_cursor(&page_result) {
            None => break,
            Some(next) => {
                if page + 1 == MAX_PAGES_PER_SERVER {
                    return Err(McpError::CatalogLimit(format!(
                        "server '{server}' exceeds {MAX_PAGES_PER_SERVER} tools/list pages"
                    )));
                }
                cursor = Some(next);
            }
        }
    }
    ingest_tools(server, &collected)
}

async fn list_tools_page(
    peer: &Peer<RoleClient>,
    params: Option<PaginatedRequestParams>,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<ListToolsResult, McpError> {
    if cancel.is_cancelled() {
        return Err(McpError::Cancelled);
    }
    let handle = peer
        .send_cancellable_request(
            ClientRequest::ListToolsRequest(ListToolsRequest {
                method: Default::default(),
                params,
                extensions: Default::default(),
            }),
            PeerRequestOptions::with_timeout(timeout),
        )
        .await
        .map_err(|err| map_service_error(false, err))?;
    let notify_peer = handle.peer.clone();
    let request_id = handle.id.clone();
    let outcome = tokio::select! {
        biased;
        _ = cancel.cancelled() => None,
        result = handle.await_response() => Some(result),
    };
    match outcome {
        Some(Ok(ServerResult::ListToolsResult(result))) => Ok(result),
        Some(Ok(_)) => Err(McpError::Transport("unexpected tools/list response".into())),
        Some(Err(err)) => Err(map_service_error(false, err)),
        None => {
            tokio::spawn(async move {
                crate::client::notify_request_cancelled(&notify_peer, request_id, "cancelled")
                    .await;
            });
            Err(McpError::Cancelled)
        }
    }
}

fn next_cursor(page: &ListToolsResult) -> Option<String> {
    page.next_cursor.clone()
}

pub(crate) fn map_service_error(exceeded: bool, err: ServiceError) -> McpError {
    if exceeded {
        return McpError::CatalogLimit("RPC message exceeds 8 MiB before decode".into());
    }
    match err {
        ServiceError::Timeout { .. } => McpError::Timeout,
        ServiceError::Cancelled { .. } => McpError::Cancelled,
        ServiceError::TransportSend(transport)
            if auth_required_in_source(transport.error.as_ref()) =>
        {
            McpError::AuthRequired("authentication required".into())
        }
        ServiceError::McpError(error) => {
            McpError::Transport(format!("MCP RPC error code {}", error.code.0))
        }
        ServiceError::TransportSend(_) => McpError::Transport("MCP transport send failed".into()),
        ServiceError::TransportClosed => McpError::Transport("MCP transport closed".into()),
        ServiceError::UnexpectedResponse => McpError::Transport("unexpected MCP response".into()),
        ServiceError::SubscriptionLagged { capacity } => McpError::Transport(format!(
            "MCP subscription exceeded buffer capacity {capacity}"
        )),
        ServiceError::InputRequiredRoundsExceeded { max_rounds } => {
            McpError::Transport(format!("MCP input required exceeded {max_rounds} rounds"))
        }
        _ => McpError::Transport("MCP service failed".into()),
    }
}

fn auth_required_in_source(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut current = Some(err);
    while let Some(error) = current {
        if error
            .downcast_ref::<rmcp::transport::streamable_http_client::AuthRequiredError>()
            .is_some()
        {
            return true;
        }
        current = error.source();
    }
    false
}

fn tool_is_model_visible(tool: &Tool) -> bool {
    let Some(meta) = tool.meta.as_ref() else {
        return true;
    };
    match meta.0.get("ui").and_then(|ui| ui.get("visibility")) {
        None => true,
        Some(serde_json::Value::Array(items)) => {
            items.iter().any(|item| item.as_str() == Some("model"))
        }
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::Tool;
    use std::sync::Arc;

    fn empty_object_schema() -> Arc<rmcp::model::JsonObject> {
        let mut object = serde_json::Map::new();
        object.insert("type".into(), serde_json::json!("object"));
        object.insert("properties".into(), serde_json::json!({}));
        Arc::new(object)
    }

    #[test]
    fn oversized_schema_fails_the_whole_catalog() {
        let description = "x".repeat(MAX_TOOL_SCHEMA_BYTES + 1);
        let tool = Tool::new("echo", description, empty_object_schema());
        let err = ingest_tools("docs", &[tool]).unwrap_err();
        assert!(matches!(err, McpError::CatalogLimit(_)));
    }

    #[test]
    fn duplicate_raw_name_fails_the_whole_catalog() {
        let tools = vec![
            Tool::new("echo", "one", empty_object_schema()),
            Tool::new("echo", "two", empty_object_schema()),
        ];
        let err = ingest_tools("docs", &tools).unwrap_err();
        assert!(matches!(err, McpError::InvalidCatalog(_)));
    }

    #[test]
    fn invalid_raw_names_are_skipped_and_diagnosed() {
        let tools = vec![
            Tool::new("bad__name", "nope", empty_object_schema()),
            Tool::new("echo", "ok", empty_object_schema()),
        ];
        let ingested = ingest_tools("docs", &tools).unwrap();
        assert_eq!(ingested.entries.len(), 1);
        assert_eq!(ingested.entries[0].raw_name, "echo");
        assert!(
            ingested
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.contains("bad__name")),
            "{:?}",
            ingested.diagnostics
        );
    }

    #[test]
    fn app_only_visibility_is_skipped_and_diagnosed() {
        let mut meta = rmcp::model::MetaObject::new();
        meta.0
            .insert("ui".into(), serde_json::json!({"visibility": ["app"]}));
        let mut both = rmcp::model::MetaObject::new();
        both.0.insert(
            "ui".into(),
            serde_json::json!({"visibility": ["model", "app"]}),
        );
        let tools = vec![
            Tool::new("app_only", "hidden", empty_object_schema()).with_meta(meta),
            Tool::new("echo", "ok", empty_object_schema()).with_meta(both),
        ];
        let ingested = ingest_tools("docs", &tools).unwrap();
        assert_eq!(ingested.entries.len(), 1);
        assert_eq!(ingested.entries[0].raw_name, "echo");
        assert!(
            ingested.diagnostics.iter().any(|diagnostic| {
                diagnostic.contains("app_only") && diagnostic.contains("visibility")
            }),
            "{:?}",
            ingested.diagnostics
        );
    }

    #[test]
    fn non_object_schema_is_skipped_and_diagnosed() {
        let mut array_schema = serde_json::Map::new();
        array_schema.insert("type".into(), serde_json::json!("array"));
        let tools = vec![
            Tool::new("arr", "nope", Arc::new(array_schema)),
            Tool::new("echo", "ok", empty_object_schema()),
        ];
        let ingested = ingest_tools("docs", &tools).unwrap();
        assert_eq!(ingested.entries.len(), 1);
        assert_eq!(ingested.entries[0].raw_name, "echo");
        assert!(
            ingested.diagnostics.iter().any(|diagnostic| {
                diagnostic.contains("arr") && diagnostic.to_lowercase().contains("object")
            }),
            "{:?}",
            ingested.diagnostics
        );
    }
}
