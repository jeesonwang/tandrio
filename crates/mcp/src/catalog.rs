use std::collections::HashSet;
use std::fmt;
use std::time::{Duration, Instant};

use rmcp::model::{
    ClientRequest, ListToolsRequest, ListToolsResult, PaginatedRequestParams, ServerResult, Tool,
};
use rmcp::service::{Peer, PeerRequestOptions, RoleClient, ServiceError};
use tokio_util::sync::CancellationToken;

use crate::config::McpError;
use crate::names::{is_name_segment, qualified_name};
use crate::{MAX_PAGES_PER_SERVER, MAX_TOOLS_PER_SERVER, MAX_TOOL_SCHEMA_BYTES};

const MAX_CATALOG_DIAGNOSTIC_BYTES: usize = 512;

// Reserve a quarter of the diagnostic budget for each name preview: 128 bytes.
const fn diagnostic_name_limit() -> usize {
    MAX_CATALOG_DIAGNOSTIC_BYTES / 4
}

// The longest catalog diagnostic contains three previews and at most 110
// fixed bytes, including the error wrapper and truncation notice.
const _: () = assert!(3 * (diagnostic_name_limit() + 3) + 110 <= MAX_CATALOG_DIAGNOSTIC_BYTES);

struct NamePreview<'a>(&'a str);

impl fmt::Display for NamePreview<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut end = self.0.len().min(diagnostic_name_limit());
        while !self.0.is_char_boundary(end) {
            end -= 1;
        }
        formatter.write_str(&self.0[..end])?;
        if end < self.0.len() {
            formatter.write_str("...")?;
        }
        Ok(())
    }
}

fn catalog_qualified_name(server: &str, tool: &str) -> Result<String, McpError> {
    let name_limit = diagnostic_name_limit();
    if server.len() <= name_limit && tool.len() <= name_limit {
        return qualified_name(server, tool);
    }

    // Preserve qualified_name's error precedence, even if the distinguishing
    // character occurs beyond the preview.
    if server.contains("__") || tool.contains("__") {
        return Err(McpError::InvalidCatalog(format!(
            "ambiguous MCP name '{}' / '{}'",
            NamePreview(server),
            NamePreview(tool)
        )));
    }
    if !is_name_segment(server) || !is_name_segment(tool) {
        return Err(McpError::InvalidCatalog(format!(
            "invalid MCP name '{}' / '{}'",
            NamePreview(server),
            NamePreview(tool)
        )));
    }

    // Both inputs are ASCII here, and an input longer than the preview already
    // exceeds the qualified-name limit. Let the public validator supply the
    // original reason using bounded prefixes, without constructing the long name.
    let server_prefix = &server[..server.len().min(name_limit)];
    let tool_prefix = &tool[..tool.len().min(name_limit)];
    match qualified_name(server_prefix, tool_prefix) {
        Err(McpError::InvalidCatalog(message)) => Err(McpError::InvalidCatalog(format!(
            "{message} (name preview truncated)"
        ))),
        result => result,
    }
}

#[derive(Clone, Debug)]
pub(crate) struct CatalogEntry {
    pub raw_name: String,
    pub description: String,
    pub schema: serde_json::Value,
    pub annotations: Option<tools::classifier_input::McpToolHints>,
}

fn extract_tool_hints(
    annotations: Option<&rmcp::model::ToolAnnotations>,
) -> Option<tools::classifier_input::McpToolHints> {
    let annotations = annotations?;
    let hints = tools::classifier_input::McpToolHints {
        read_only_hint: annotations.read_only_hint,
        destructive_hint: annotations.destructive_hint,
        idempotent_hint: annotations.idempotent_hint,
        open_world_hint: annotations.open_world_hint,
    };
    (!hints.is_empty()).then_some(hints)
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
                "server '{}' exceeds {MAX_TOOLS_PER_SERVER} tools",
                NamePreview(server)
            )));
        }
        let raw_name = tool.name.as_ref();
        if raw_name.contains("__") || !is_name_segment(raw_name) {
            diagnostics.push(format!(
                "skipped tool '{}': illegal MCP name",
                NamePreview(raw_name)
            ));
            continue;
        }
        if !seen.insert(raw_name) {
            return Err(McpError::InvalidCatalog(format!(
                "server '{}' repeated tool name '{}'",
                NamePreview(server),
                NamePreview(raw_name)
            )));
        }
        if let Err(err) = catalog_qualified_name(server, raw_name) {
            diagnostics.push(format!("skipped tool '{}': {err}", NamePreview(raw_name)));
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
                "server '{}' tool '{}' schema exceeds {MAX_TOOL_SCHEMA_BYTES} bytes",
                NamePreview(server),
                NamePreview(raw_name)
            )));
        }
        entries.push(CatalogEntry {
            raw_name: raw_name.to_string(),
            description,
            schema,
            annotations: extract_tool_hints(tool.annotations.as_ref()),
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
                    "server '{}' repeated tools/list cursor",
                    NamePreview(server)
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
        let next = append_page(&mut collected, page_result);
        if collected.len() > MAX_TOOLS_PER_SERVER {
            return Err(McpError::CatalogLimit(format!(
                "server '{}' exceeds {MAX_TOOLS_PER_SERVER} tools",
                NamePreview(server)
            )));
        }
        match next {
            None => break,
            Some(next) => {
                if page + 1 == MAX_PAGES_PER_SERVER {
                    return Err(McpError::CatalogLimit(format!(
                        "server '{}' exceeds {MAX_PAGES_PER_SERVER} tools/list pages",
                        NamePreview(server)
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

fn append_page(collected: &mut Vec<Tool>, page: ListToolsResult) -> Option<String> {
    let next = page.next_cursor;
    collected.extend(page.tools);
    next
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
    fn append_page_preserves_tool_order_and_cursor() {
        let mut first = ListToolsResult::with_all_items(vec![
            Tool::new("first", "", empty_object_schema()),
            Tool::new("second", "", empty_object_schema()),
        ]);
        first.next_cursor = Some("next-page".into());
        let second =
            ListToolsResult::with_all_items(vec![Tool::new("third", "", empty_object_schema())]);
        let mut collected = Vec::new();
        assert_eq!(
            append_page(&mut collected, first).as_deref(),
            Some("next-page")
        );
        assert_eq!(append_page(&mut collected, second), None);
        let names: Vec<_> = collected.iter().map(|tool| tool.name.as_ref()).collect();
        assert_eq!(names, ["first", "second", "third"]);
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
    fn catalog_diagnostics_bound_illegal_utf8_names_at_preview_boundary() {
        const MAX_DIAGNOSTIC_BYTES: usize = 512;
        let tools: Vec<_> = ["é", "界", "🦀"]
            .into_iter()
            .flat_map(|character| {
                (125..=129).map(move |prefix_len| {
                    let illegal = format!(
                        "{}{character} {}",
                        "x".repeat(prefix_len),
                        "x".repeat(if character == "é" && prefix_len == 125 {
                            1_048_448
                        } else {
                            1_024
                        })
                    );
                    Tool::new(illegal, "", empty_object_schema())
                })
            })
            .collect();
        let Ok(ingested) = ingest_tools("docs", &tools) else {
            panic!("illegal names unexpectedly failed the catalog");
        };
        assert!(ingested.entries.is_empty());
        assert_eq!(ingested.diagnostics.len(), 15);
        for ((character, prefix_len), diagnostic) in ["é", "界", "🦀"]
            .into_iter()
            .flat_map(|character| (125..=129).map(move |prefix_len| (character, prefix_len)))
            .zip(&ingested.diagnostics)
        {
            assert!(
                diagnostic.len() <= MAX_DIAGNOSTIC_BYTES,
                "catalog diagnostic exceeded byte limit: {}",
                diagnostic.len()
            );
            assert!(diagnostic.starts_with("skipped tool '"));
            assert!(diagnostic.ends_with(": illegal MCP name"));
            assert!(!diagnostic.contains('\u{fffd}'));
            let mut expected_preview = "x".repeat(prefix_len.min(128));
            if prefix_len + character.len() <= 128 {
                expected_preview.push_str(character);
                if expected_preview.len() < 128 {
                    expected_preview.push(' ');
                    expected_preview.push_str(&"x".repeat(128 - expected_preview.len()));
                }
            }
            assert!(
                *diagnostic == format!("skipped tool '{expected_preview}...': illegal MCP name"),
                "diagnostic did not retain the UTF-8 prefix at the 128-byte boundary"
            );
        }
    }

    #[test]
    fn catalog_diagnostics_bound_oversized_ascii_tool_name() {
        const MAX_DIAGNOSTIC_BYTES: usize = 512;
        let tools = vec![Tool::new("a".repeat(1_048_576), "", empty_object_schema())];
        let Ok(ingested) = ingest_tools("docs", &tools) else {
            panic!("oversized name unexpectedly failed the catalog");
        };
        assert!(ingested.entries.is_empty());
        assert_eq!(ingested.diagnostics.len(), 1);
        let diagnostic = &ingested.diagnostics[0];
        assert!(
            diagnostic.len() <= MAX_DIAGNOSTIC_BYTES,
            "catalog diagnostic exceeded byte limit: {}",
            diagnostic.len()
        );
        assert!(diagnostic.contains("MCP qualified name exceeds 64 characters"));
    }

    #[test]
    fn short_illegal_name_retains_existing_diagnostic() {
        let tools = vec![Tool::new("bad__name", "", empty_object_schema())];
        let ingested = ingest_tools("docs", &tools).unwrap();
        assert!(ingested.entries.is_empty());
        assert_eq!(ingested.diagnostics.len(), 1);
        assert_eq!(
            ingested.diagnostics[0],
            "skipped tool 'bad__name': illegal MCP name"
        );
    }

    #[test]
    fn repeated_oversized_tool_name_remains_invalid_catalog() {
        const MAX_DIAGNOSTIC_BYTES: usize = 512;
        let name = "a".repeat(1_048_576);
        let tools = vec![
            Tool::new(name.clone(), "", empty_object_schema()),
            Tool::new(name, "", empty_object_schema()),
        ];
        let Err(McpError::InvalidCatalog(message)) = ingest_tools("docs", &tools) else {
            panic!("repeated oversized name did not yield InvalidCatalog");
        };
        assert!(
            message.len() <= MAX_DIAGNOSTIC_BYTES,
            "duplicate error exceeded byte limit: {}",
            message.len()
        );
        assert!(message.contains("repeated tool name"));
    }

    #[test]
    fn repeated_short_tool_name_retains_existing_error() {
        let tools = vec![
            Tool::new("echo", "", empty_object_schema()),
            Tool::new("echo", "", empty_object_schema()),
        ];
        let error = ingest_tools("docs", &tools).unwrap_err();
        let McpError::InvalidCatalog(message) = error else {
            panic!("repeated name did not yield InvalidCatalog");
        };
        assert_eq!(message, "server 'docs' repeated tool name 'echo'");
    }

    #[test]
    fn catalog_diagnostics_bound_long_server_names_and_preserve_reason() {
        let tool = Tool::new("echo", "", empty_object_schema());
        for (server, reason) in [
            (
                "s".repeat(1_048_576),
                "MCP qualified name exceeds 64 characters",
            ),
            (format!("{}__", "s".repeat(1_048_576)), "ambiguous MCP name"),
            (format!("{} ", "s".repeat(1_048_576)), "invalid MCP name"),
        ] {
            let Ok(ingested) = ingest_tools(&server, std::slice::from_ref(&tool)) else {
                panic!("server name unexpectedly failed the catalog");
            };
            assert!(ingested.entries.is_empty());
            assert_eq!(ingested.diagnostics.len(), 1);
            let diagnostic = &ingested.diagnostics[0];
            assert!(
                diagnostic.len() <= 512,
                "server diagnostic exceeded byte limit: {}",
                diagnostic.len()
            );
            assert!(diagnostic.contains(reason));
        }
        let tools = vec![tool.clone(), tool];
        let Err(McpError::InvalidCatalog(message)) = ingest_tools(&"s".repeat(1_048_576), &tools)
        else {
            panic!("repeated tool name did not yield InvalidCatalog");
        };
        assert!(
            message.len() <= 512,
            "duplicate error exceeded byte limit: {}",
            message.len()
        );
        assert!(message.contains("repeated tool name"));
    }

    #[test]
    fn catalog_long_server_and_tool_diagnostic_stays_bounded() {
        let server = "s".repeat(1_048_576);
        let tools = vec![Tool::new("t".repeat(1_048_576), "", empty_object_schema())];
        let Ok(ingested) = ingest_tools(&server, &tools) else {
            panic!("long names unexpectedly failed the catalog");
        };
        assert!(ingested.entries.is_empty());
        assert_eq!(ingested.diagnostics.len(), 1);
        let diagnostic = &ingested.diagnostics[0];
        assert!(
            diagnostic.len() <= 512,
            "combined diagnostic exceeded byte limit: {}",
            diagnostic.len()
        );
        assert!(diagnostic.contains("MCP qualified name exceeds 64 characters"));
        assert!(diagnostic.contains("name preview truncated"));
    }

    #[test]
    fn catalog_diagnostics_bound_each_of_256_tool_names() {
        const MAX_DIAGNOSTIC_BYTES: usize = 512;
        let tools: Vec<_> = (0..256)
            .map(|_| {
                Tool::new(
                    format!("{} é", "x".repeat(16_384)),
                    "",
                    empty_object_schema(),
                )
            })
            .collect();
        let Ok(ingested) = ingest_tools("docs", &tools) else {
            panic!("illegal names unexpectedly failed the catalog");
        };
        assert!(ingested.entries.is_empty());
        assert_eq!(ingested.diagnostics.len(), 256);
        assert!(
            ingested.diagnostics.iter().all(|diagnostic| {
                diagnostic.len() <= MAX_DIAGNOSTIC_BYTES && diagnostic.contains("illegal MCP name")
            }),
            "one or more catalog diagnostics violated the byte limit or omitted the reason"
        );
    }

    #[test]
    fn short_qualified_name_error_retains_existing_diagnostic() {
        let name = "a".repeat(64);
        let tools = vec![Tool::new(name.clone(), "", empty_object_schema())];
        let ingested = ingest_tools("docs", &tools).unwrap();
        assert!(ingested.entries.is_empty());
        assert_eq!(ingested.diagnostics.len(), 1);
        assert_eq!(
            ingested.diagnostics[0],
            format!("skipped tool '{name}': mcp invalid catalog: MCP qualified name exceeds 64 characters: docs__{name}")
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
