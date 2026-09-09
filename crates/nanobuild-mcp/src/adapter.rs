use std::sync::Arc;

use async_trait::async_trait;
use nanobuild_tools::{
    mcp_display, mcp_header_summary, mcp_status_label, ErasedTool, McpResultPreview, ToolContext,
    ToolRunResult,
};
use nanobuild_types::{InvocationOutcome, ToolSpec};

use crate::client::McpClient;
use crate::config::McpError;
use crate::output::render_result;

pub struct McpToolAdapter {
    qualified: String,
    server: String,
    raw_name: String,
    description: String,
    schema: serde_json::Value,
    client: Arc<McpClient>,
}

impl McpToolAdapter {
    pub(crate) fn new(
        qualified: String,
        server: String,
        raw_name: String,
        description: String,
        schema: serde_json::Value,
        client: Arc<McpClient>,
    ) -> Self {
        Self {
            qualified,
            server,
            raw_name,
            description,
            schema,
            client,
        }
    }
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

    async fn call(&self, ctx: ToolContext, args: serde_json::Value) -> ToolRunResult {
        match self
            .client
            .call(&self.raw_name, args.clone(), ctx.cancel)
            .await
        {
            Ok(result) => mcp_run(
                &self.server,
                &self.raw_name,
                &args,
                render_result(result),
                false,
            ),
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
