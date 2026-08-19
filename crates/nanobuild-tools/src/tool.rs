use std::path::PathBuf;

use async_trait::async_trait;
use serde::de::DeserializeOwned;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug)]
pub struct ToolOutputDelta {
    pub text: String,
}

#[derive(Clone, Debug)]
pub struct ToolContext {
    pub cwd: PathBuf,
    pub cancel: CancellationToken,
    pub output: Option<tokio::sync::mpsc::UnboundedSender<ToolOutputDelta>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolRunResult {
    pub ok: bool,
    pub prompt_text: String,
    pub summary: String,
}

#[async_trait]
pub trait Tool: Send + Sync + 'static {
    type Args: DeserializeOwned + Send;
    type Output: Into<ToolRunResult> + Send;
    fn id(&self) -> &'static str;
    fn description(&self) -> &'static str;
    fn parameters_schema(&self) -> serde_json::Value;
    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output;
}
