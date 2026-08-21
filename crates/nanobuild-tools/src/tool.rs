use std::path::PathBuf;

use async_trait::async_trait;
use serde::de::DeserializeOwned;
use tokio_util::sync::CancellationToken;

use crate::rules::{ReadGuardPhase, ReadPathGuard, WritePathGuard};

#[derive(Clone, Debug)]
pub struct ToolOutputDelta {
    pub text: String,
}

#[derive(Clone)]
pub struct ToolContext {
    pub cwd: PathBuf,
    pub cancel: CancellationToken,
    pub output: Option<tokio::sync::mpsc::Sender<ToolOutputDelta>>,
    pub read_guard: Option<ReadPathGuard>,
    pub read_phase: ReadGuardPhase,
    pub write_guard: Option<WritePathGuard>,
}

impl std::fmt::Debug for ToolContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolContext")
            .field("cwd", &self.cwd)
            .field("read_phase", &format_args!("{:?}", self.read_phase))
            .field("has_read_guard", &self.read_guard.is_some())
            .field("has_write_guard", &self.write_guard.is_some())
            .finish_non_exhaustive()
    }
}

impl ToolContext {
    pub fn new(cwd: PathBuf, cancel: CancellationToken) -> Self {
        Self {
            cwd,
            cancel,
            output: None,
            read_guard: None,
            read_phase: ReadGuardPhase::Preview,
            write_guard: None,
        }
    }

    pub fn with_output(
        mut self,
        output: Option<tokio::sync::mpsc::Sender<ToolOutputDelta>>,
    ) -> Self {
        self.output = output;
        self
    }

    pub fn with_read_phase(mut self, phase: ReadGuardPhase) -> Self {
        self.read_phase = phase;
        self
    }

    pub fn with_guards(
        mut self,
        read_guard: Option<ReadPathGuard>,
        write_guard: Option<WritePathGuard>,
    ) -> Self {
        self.read_guard = read_guard;
        self.write_guard = write_guard;
        self
    }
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

pub fn permission_denied(reason: &str) -> ToolRunResult {
    let prompt_text = if reason.is_empty() {
        "permission denied".to_string()
    } else {
        format!("permission denied: {reason}")
    };
    ToolRunResult {
        ok: false,
        prompt_text,
        summary: "permission denied".into(),
    }
}
