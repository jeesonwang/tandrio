use std::sync::Arc;

use async_trait::async_trait;
use nanobuild_tools::{ErasedTool, ToolContext, ToolRunResult};
use nanobuild_types::{InvocationOutcome, ToolSpec};

use crate::client::McpClient;
use crate::config::McpError;
use crate::output::render_result;

pub struct McpToolAdapter {
    qualified: String,
    raw_name: String,
    description: String,
    schema: serde_json::Value,
    client: Arc<McpClient>,
}

impl McpToolAdapter {
    pub(crate) fn new(
        qualified: String,
        raw_name: String,
        description: String,
        schema: serde_json::Value,
        client: Arc<McpClient>,
    ) -> Self {
        Self {
            qualified,
            raw_name,
            description,
            schema,
            client,
        }
    }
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
        match self.client.call(&self.raw_name, args, ctx.cancel).await {
            Ok(result) => render_result(result),
            Err(McpError::Cancelled) => {
                ToolRunResult::from_outcome(InvocationOutcome::Cancelled, "cancelled", "cancelled")
            }
            Err(McpError::Timeout) => {
                ToolRunResult::from_outcome(InvocationOutcome::TimedOut, "timed out", "timed out")
            }
            Err(McpError::Transport(_)) | Err(McpError::CatalogLimit(_)) => {
                ToolRunResult::from_outcome(
                    InvocationOutcome::Failed,
                    "result unknown: the remote tool may have already executed; it was not undone",
                    "result unknown",
                )
            }
            Err(err) => ToolRunResult::from_outcome(
                InvocationOutcome::Failed,
                err.to_string(),
                "mcp tool error",
            ),
        }
    }
}
