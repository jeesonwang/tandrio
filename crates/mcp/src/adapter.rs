use std::sync::Arc;

use async_trait::async_trait;
use base64::Engine as _;
use protocol::{InvocationOutcome, ToolSpec, MAX_RAW_IMAGE_BYTES};
use rmcp::model::{ContentBlock, ImageContent};
use tools::{
    mcp_display, mcp_header_summary, mcp_status_label, ClassifierProjection, ErasedTool,
    ImageStore, McpResultPreview, ToolContext, ToolRunResult,
};

use crate::client::McpClient;
use crate::config::{McpError, McpServerRole};
use crate::output::{render_result_with_images, PreparedImageBlock};
use crate::resources::{McpResourceAccess, McpResourceContent};

pub type ResourcePermit = Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;

pub struct ResourceToolConfig {
    pub access: Arc<dyn McpResourceAccess>,
    pub role_of: Arc<dyn Fn(&str) -> McpServerRole + Send + Sync>,
    pub permit: ResourcePermit,
}

pub struct ReadMcpResourceTool {
    access: Arc<dyn McpResourceAccess>,
    role_of: Arc<dyn Fn(&str) -> McpServerRole + Send + Sync>,
    permit: ResourcePermit,
}

pub fn read_mcp_resource_tool(config: ResourceToolConfig) -> tools::RegisteredTool {
    tools::RegisteredTool {
        tool: Arc::new(ReadMcpResourceTool {
            access: config.access,
            role_of: config.role_of,
            permit: config.permit,
        }),
        origin: tools::ToolOrigin::Builtin,
        access: tools::RegistrationAccess::Builtin,
    }
}

pub fn insert_controlled_tool(
    tools: &mut Vec<tools::RegisteredTool>,
    tool: tools::RegisteredTool,
) -> Result<(), McpError> {
    if tool.tool.id() != "read_mcp_resource" {
        return Err(McpError::InvalidCatalog(format!(
            "invalid tool name: {}",
            tool.tool.id()
        )));
    }
    if tools
        .iter()
        .any(|existing| existing.tool.id() == tool.tool.id())
    {
        return Err(McpError::InvalidCatalog(format!(
            "duplicate tool name: {}",
            tool.tool.id()
        )));
    }
    tools.push(tool);
    Ok(())
}

#[async_trait]
impl ErasedTool for ReadMcpResourceTool {
    fn id(&self) -> &str {
        "read_mcp_resource"
    }

    fn definition(&self) -> ToolSpec {
        ToolSpec {
            name: "read_mcp_resource".into(),
            description: "Read one resource from a configured MCP server by explicit server name and URI (use URIs from [resource_link ...] tool outputs or user instructions).".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "server": {
                        "type": "string",
                        "description": "Configured MCP server name."
                    },
                    "uri": {
                        "type": "string",
                        "description": "Exact resource URI to read (for example from a prior MCP tool's [resource_link <uri>] output or user instructions)."
                    }
                },
                "required": ["server", "uri"],
                "additionalProperties": false
            }),
        }
    }

    fn should_defer(&self) -> bool {
        true
    }

    fn search_hint(&self) -> &str {
        "mcp resource read uri"
    }

    fn classifier_input(&self, args: &serde_json::Value) -> String {
        self.classifier_projection(args).text
    }

    fn classifier_projection(&self, args: &serde_json::Value) -> ClassifierProjection {
        let server = args.get("server").and_then(serde_json::Value::as_str);
        let uri = args.get("uri").and_then(serde_json::Value::as_str);
        let (Some(server), Some(uri)) = (server, uri) else {
            return ClassifierProjection::default();
        };
        let server_proj = tools::classifier_input::redact_and_bound(
            server,
            tools::classifier_input::MAX_NAME_CHARS,
        );
        let uri_proj = tools::classifier_input::redact_and_bound(
            uri,
            tools::classifier_input::MAX_STRING_CHARS,
        );
        ClassifierProjection {
            text: serde_json::json!({
                "server": server_proj.text,
                "uri": uri_proj.text,
            })
            .to_string(),
            truncated: server_proj.truncated || uri_proj.truncated,
        }
    }

    async fn call(&self, ctx: ToolContext, args: serde_json::Value) -> ToolRunResult {
        let server = args.get("server").and_then(serde_json::Value::as_str);
        let uri = args.get("uri").and_then(serde_json::Value::as_str);
        let (Some(server), Some(uri)) = (server, uri) else {
            return ToolRunResult::new(
                false,
                "invalid arguments: missing required server or uri",
                "invalid arguments",
            );
        };
        if (self.role_of)(server) != McpServerRole::ModelTools {
            return ToolRunResult::new(
                false,
                "server is not available to read_mcp_resource",
                "permission denied",
            );
        }
        if !(self.permit)(server, uri) {
            return ToolRunResult::new(false, "permission denied", "permission denied");
        }
        let cancel = ctx.cancel.clone();
        match self.access.read(server, uri, ctx.cancel).await {
            Ok(contents) => {
                let text = render_resource_contents(&contents);
                ToolRunResult::new(true, text, "read resource")
            }
            Err(err) if err.code == -32800 || cancel.is_cancelled() => {
                ToolRunResult::from_outcome(InvocationOutcome::Cancelled, "cancelled", "cancelled")
            }
            Err(err) if err.code == -32001 => {
                ToolRunResult::from_outcome(InvocationOutcome::TimedOut, "timed out", "timed out")
            }
            Err(err) => ToolRunResult::from_outcome(
                InvocationOutcome::Failed,
                crate::runtime::redact_status_error(&err.to_string()),
                "mcp resource error",
            ),
        }
    }
}

fn render_resource_contents(contents: &[McpResourceContent]) -> String {
    let mut out = String::new();
    for content in contents {
        match content {
            McpResourceContent::Text { text, .. } => out.push_str(text),
            McpResourceContent::Blob { bytes, .. } => {
                out.push_str(&format!("blob bytes={}", bytes.len()));
            }
        }
    }
    out
}

pub struct McpToolAdapter {
    qualified: String,
    server: String,
    raw_name: String,
    description: String,
    schema: serde_json::Value,
    annotations: Option<tools::classifier_input::McpToolHints>,
    search_hint: String,
    client: Arc<McpClient>,
}

impl McpToolAdapter {
    pub(crate) fn new(
        qualified: String,
        server: String,
        raw_name: String,
        description: String,
        schema: serde_json::Value,
        annotations: Option<tools::classifier_input::McpToolHints>,
        client: Arc<McpClient>,
    ) -> Self {
        let search_hint = format!("mcp {server}");
        Self {
            qualified,
            server,
            raw_name,
            description,
            schema,
            annotations,
            search_hint,
            client,
        }
    }
}

pub fn prepare_image_blocks(
    content: &[ContentBlock],
    image_store: Option<&dyn ImageStore>,
) -> Vec<PreparedImageBlock> {
    let mut blocks = Vec::new();
    for (index, block) in content.iter().enumerate() {
        if let ContentBlock::Image(image) = block {
            blocks.push(prepare_image_block(index, image, image_store));
        }
    }
    blocks
}

fn prepare_image_block(
    index: usize,
    image: &ImageContent,
    image_store: Option<&dyn ImageStore>,
) -> PreparedImageBlock {
    let Some(image_store) = image_store else {
        return omitted_image(index, &image.mime_type);
    };
    let bytes = match decode_mcp_image_data(&image.data) {
        Some(bytes) => bytes,
        None => return omitted_image(index, &image.mime_type),
    };
    let fitted = match protocol::fit_image(&bytes) {
        Ok(fitted) => fitted,
        Err(_) => return omitted_image(index, &image.mime_type),
    };
    match image_store.store_fitted(&fitted) {
        Ok(path) => PreparedImageBlock::Stored {
            index,
            image: protocol::ImageRef::path(path.to_string_lossy().into_owned()),
            mime: fitted.mime,
        },
        Err(_) => omitted_image(index, &image.mime_type),
    }
}

fn omitted_image(index: usize, declared_mime: &str) -> PreparedImageBlock {
    PreparedImageBlock::Omitted {
        index,
        declared_mime: declared_mime.to_string(),
    }
}

fn decode_mcp_image_data(data: &str) -> Option<Vec<u8>> {
    if data.starts_with("data:") {
        return protocol::decode_data_url(data).ok();
    }
    decode_raw_base64(data)
}

fn decode_raw_base64(payload: &str) -> Option<Vec<u8>> {
    let decoded_len = standard_decoded_len(payload)?;
    if decoded_len > MAX_RAW_IMAGE_BYTES {
        return None;
    }
    let estimate = base64::decoded_len_estimate(payload.len());
    let mut output = vec![0u8; estimate];
    let written = base64::engine::general_purpose::STANDARD
        .decode_slice(payload, &mut output)
        .ok()?;
    output.truncate(written);
    if output.len() > MAX_RAW_IMAGE_BYTES {
        return None;
    }
    Some(output)
}

fn standard_decoded_len(payload: &str) -> Option<usize> {
    let bytes = payload.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    let padding = if bytes.ends_with(b"==") {
        2
    } else if bytes.ends_with(b"=") {
        1
    } else {
        0
    };
    if padding == 2 && bytes.len() >= 3 && bytes[bytes.len() - 3] == b'=' {
        return None;
    }
    Some(bytes.len() / 4 * 3 - padding)
}

fn mcp_run(
    server: &str,
    tool: &str,
    args: &serde_json::Value,
    mut result: ToolRunResult,
    unknown: bool,
) -> ToolRunResult {
    result.summary = mcp_header_summary(server, tool, mcp_status_label(result.outcome));
    result.display = Some(mcp_display(
        server,
        tool,
        args,
        Some(McpResultPreview {
            preview: result.prompt_text.clone(),
            truncated: false,
            unknown,
        }),
    ));
    result
}

#[async_trait]
impl ErasedTool for McpToolAdapter {
    fn id(&self) -> &str {
        &self.qualified
    }

    fn definition(&self) -> ToolSpec {
        ToolSpec {
            name: self.qualified.clone(),
            description: self.description.clone(),
            parameters: self.schema.clone(),
        }
    }

    fn should_defer(&self) -> bool {
        true
    }

    fn search_hint(&self) -> &str {
        &self.search_hint
    }

    fn classifier_input(&self, args: &serde_json::Value) -> String {
        self.classifier_projection(args).text
    }

    fn classifier_projection(&self, args: &serde_json::Value) -> ClassifierProjection {
        tools::classifier_input::build_mcp_classifier_input(
            &self.server,
            &self.raw_name,
            self.annotations.as_ref(),
            args,
        )
    }

    async fn call(&self, ctx: ToolContext, args: serde_json::Value) -> ToolRunResult {
        match self
            .client
            .call_in_turn(
                &self.raw_name,
                args.clone(),
                ctx.cancel,
                ctx.execution_owner.turn_id.clone(),
            )
            .await
        {
            Ok(result) => {
                let blocks = prepare_image_blocks(&result.content, ctx.image_store.as_deref());
                mcp_run(
                    &self.server,
                    &self.raw_name,
                    &args,
                    render_result_with_images(result, blocks),
                    false,
                )
            }
            Err(McpError::Cancelled) => mcp_run(
                &self.server,
                &self.raw_name,
                &args,
                ToolRunResult::from_outcome(InvocationOutcome::Cancelled, "cancelled", "cancelled"),
                true,
            ),
            Err(McpError::Timeout) => mcp_run(
                &self.server,
                &self.raw_name,
                &args,
                ToolRunResult::from_outcome(InvocationOutcome::TimedOut, "timed out", "timed out"),
                true,
            ),
            Err(McpError::Transport(_)) | Err(McpError::CatalogLimit(_)) => mcp_run(
                &self.server,
                &self.raw_name,
                &args,
                ToolRunResult::from_outcome(
                    InvocationOutcome::Failed,
                    "result unknown: the remote tool may have already executed; it was not undone",
                    "result unknown",
                ),
                true,
            ),
            Err(err) => mcp_run(
                &self.server,
                &self.raw_name,
                &args,
                ToolRunResult::from_outcome(
                    InvocationOutcome::Failed,
                    err.to_string(),
                    "mcp tool error",
                ),
                false,
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::resources::ScopedResourceAccess;

    #[test]
    fn read_mcp_resource_tool_is_deferred_by_default() {
        let registered = read_mcp_resource_tool(ResourceToolConfig {
            access: Arc::new(ScopedResourceAccess {
                session_id: "test".into(),
                servers: BTreeMap::new(),
            }),
            role_of: Arc::new(|_| McpServerRole::ModelTools),
            permit: Arc::new(|_, _| true),
        });
        assert!(registered.tool.should_defer());
        assert!(!registered.tool.always_load());
        assert!(!registered.tool.search_hint().is_empty());
        assert!(!registered.tool.search_hint().contains('\n'));
    }

    #[tokio::test]
    async fn mcp_tool_adapter_bounds_oversized_and_control_char_names() {
        use crate::transport::{McpNotificationStream, McpRpcError};
        use crate::{McpMessageTransport, McpServerConfig};
        use serde_json::json;
        use tokio_util::sync::CancellationToken;

        struct EmptyTransport;

        #[async_trait]
        impl McpMessageTransport for EmptyTransport {
            async fn request(
                &self,
                method: &str,
                _params: Option<serde_json::Value>,
                _cancel: CancellationToken,
            ) -> Result<serde_json::Value, McpRpcError> {
                match method {
                    "initialize" => Ok(json!({
                        "protocolVersion": "2025-03-26",
                        "capabilities": {},
                        "serverInfo": {"name": "mock", "version": "1.0"}
                    })),
                    "tools/list" => Ok(json!({"tools": []})),
                    other => Err(McpRpcError::new(
                        -32601,
                        format!("unexpected {other}"),
                        None,
                    )),
                }
            }

            async fn notify(
                &self,
                _method: &str,
                _params: Option<serde_json::Value>,
            ) -> Result<(), McpRpcError> {
                Ok(())
            }

            fn notification_stream(&self) -> McpNotificationStream {
                Box::pin(futures::stream::pending())
            }
        }

        let client = McpClient::connect_injected(
            McpServerConfig::stdio("srv", "noop"),
            Arc::new(EmptyTransport),
            CancellationToken::new(),
            "sess-adapter",
        )
        .await
        .expect("connect");

        let adapter = McpToolAdapter::new(
            "srv__bad".into(),
            "srv\r\n\u{0000}".into(),
            format!("{}\u{2028}", "x".repeat(220)),
            "desc".into(),
            json!({"type": "object", "properties": {}}),
            Some(tools::classifier_input::McpToolHints {
                read_only_hint: Some(true),
                destructive_hint: None,
                idempotent_hint: None,
                open_world_hint: Some(false),
            }),
            client,
        );
        let proj = adapter.classifier_projection(&json!({"q": "ok"}));
        assert!(proj.truncated);
        assert_eq!(adapter.classifier_input(&json!({"q": "ok"})), proj.text);
        let parsed: serde_json::Value = serde_json::from_str(&proj.text).unwrap();
        assert_eq!(parsed["name_truncated"], true);
        assert!(parsed.get("arguments_truncated").is_none());
        assert_eq!(
            parsed["annotations"],
            json!({"readOnlyHint": true, "openWorldHint": false})
        );
        assert!(!parsed["server"].as_str().unwrap().contains('\r'));
        assert!(!parsed["server"].as_str().unwrap().contains('\u{0000}'));
        assert!(parsed["tool"].as_str().unwrap().contains("…[truncated "));
    }

    #[tokio::test]
    async fn read_mcp_resource_maps_cancel_timeout_and_redacts_errors() {
        use crate::resources::{McpResourceContent, McpResourceSubscription};
        use crate::transport::McpRpcError;
        use tokio_util::sync::CancellationToken;

        struct ScriptedAccess(Vec<Result<Vec<McpResourceContent>, McpRpcError>>);

        #[async_trait]
        impl McpResourceAccess for ScriptedAccess {
            async fn list(
                &self,
                _server: &str,
                _cursor: Option<String>,
                _cancel: CancellationToken,
            ) -> Result<crate::resources::McpResourcePage, McpRpcError> {
                unreachable!()
            }

            async fn read(
                &self,
                _server: &str,
                uri: &str,
                _cancel: CancellationToken,
            ) -> Result<Vec<McpResourceContent>, McpRpcError> {
                let idx = match uri {
                    "res://cancel" => 0,
                    "res://timeout" => 1,
                    _ => 2,
                };
                self.0[idx].clone()
            }

            async fn subscribe(
                &self,
                _server: &str,
                _uri: &str,
                _cancel: CancellationToken,
            ) -> Result<McpResourceSubscription, McpRpcError> {
                unreachable!()
            }
        }

        let tool = ReadMcpResourceTool {
            access: Arc::new(ScriptedAccess(vec![
                Err(McpRpcError::cancelled()),
                Err(McpRpcError::new(-32001, "request timed out", None)),
                Err(McpRpcError::new(
                    -32603,
                    "GET https://alice:super-secret@mcp.example.com/sse?token=secret-tok failed",
                    None,
                )),
            ])),
            role_of: Arc::new(|_| McpServerRole::ModelTools),
            permit: Arc::new(|_, _| true),
        };

        let ctx = ToolContext::new(std::path::PathBuf::from("."), CancellationToken::new());
        let cancel_res = tool
            .call(
                ctx.clone(),
                serde_json::json!({"server": "s", "uri": "res://cancel"}),
            )
            .await;
        assert_eq!(cancel_res.outcome, InvocationOutcome::Cancelled);

        let timeout_res = tool
            .call(
                ctx.clone(),
                serde_json::json!({"server": "s", "uri": "res://timeout"}),
            )
            .await;
        assert_eq!(timeout_res.outcome, InvocationOutcome::TimedOut);

        let redacted_res = tool
            .call(ctx, serde_json::json!({"server": "s", "uri": "res://err"}))
            .await;
        assert_eq!(redacted_res.outcome, InvocationOutcome::Failed);
        assert!(!redacted_res.prompt_text.contains("super-secret"));
        assert!(!redacted_res.prompt_text.contains("secret-tok"));
        assert!(redacted_res
            .prompt_text
            .contains("https://[REDACTED]@mcp.example.com/sse?…"));
    }
}
