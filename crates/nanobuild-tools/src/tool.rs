use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde::de::DeserializeOwned;
use tokio_util::sync::CancellationToken;

use crate::rules::{ReadGuardPhase, ReadPathGuard, WritePathGuard};

#[derive(Clone, Debug)]
pub struct ToolOutputDelta {
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureStatus {
    Captured { existed: bool },
    AlreadyCaptured { existed: bool },
    Tainted,
}

pub trait SnapshotObserver: Send + Sync {
    fn capture_before(&self, cwd: &Path, raw_path: &str) -> CaptureStatus;

    /// First-wins before-image for a read. Must not taint: a later mutation
    /// still captures, and a failed read must not refuse rewind of other files.
    fn capture_read(&self, _cwd: &Path, _raw_path: &str) -> CaptureStatus {
        CaptureStatus::Tainted
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MutationIntent {
    Write { raw_path: String },
    Delete { raw_path: String },
}

impl MutationIntent {
    pub fn raw_path(&self) -> &str {
        match self {
            Self::Write { raw_path } | Self::Delete { raw_path } => raw_path,
        }
    }
}

pub fn mutation_intent_for(
    _cwd: &Path,
    name: &str,
    args: &serde_json::Value,
) -> Option<MutationIntent> {
    match name {
        "write_file" => args
            .get("path")
            .and_then(serde_json::Value::as_str)
            .map(|raw_path| MutationIntent::Write {
                raw_path: raw_path.to_string(),
            }),
        "search_replace" => args
            .get("file_path")
            .and_then(serde_json::Value::as_str)
            .map(|raw_path| MutationIntent::Write {
                raw_path: raw_path.to_string(),
            }),
        "delete_file" => args
            .get("path")
            .and_then(serde_json::Value::as_str)
            .map(|raw_path| MutationIntent::Delete {
                raw_path: raw_path.to_string(),
            }),
        _ => None,
    }
}

#[derive(Clone)]
pub struct ToolContext {
    pub cwd: PathBuf,
    pub cancel: CancellationToken,
    pub output: Option<tokio::sync::mpsc::Sender<ToolOutputDelta>>,
    pub read_guard: Option<ReadPathGuard>,
    pub read_phase: ReadGuardPhase,
    pub write_guard: Option<WritePathGuard>,
    pub snapshot: Option<Arc<dyn SnapshotObserver>>,
}

impl std::fmt::Debug for ToolContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolContext")
            .field("cwd", &self.cwd)
            .field("read_phase", &format_args!("{:?}", self.read_phase))
            .field("has_read_guard", &self.read_guard.is_some())
            .field("has_write_guard", &self.write_guard.is_some())
            .field("has_snapshot", &self.snapshot.is_some())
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
            snapshot: None,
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

    pub fn with_snapshot(mut self, snapshot: Option<Arc<dyn SnapshotObserver>>) -> Self {
        self.snapshot = snapshot;
        self
    }

    /// Open via `O_NOFOLLOW` from cwd or an extra writable root so a post-check
    /// symlink cannot escape. `File::open` only when no approved root applies.
    pub fn open_guarded(&self, path: &Path) -> std::io::Result<File> {
        match self.approved_open_root(path) {
            Some(root) => crate::anchored::open_nofollow(&root, path),
            None => File::open(path),
        }
    }

    pub fn read_to_string_guarded(&self, path: &Path) -> std::io::Result<String> {
        match self.approved_open_root(path) {
            Some(root) => crate::anchored::read_to_string_nofollow(&root, path),
            None => std::fs::read_to_string(path),
        }
    }

    fn approved_open_root(&self, path: &Path) -> Option<PathBuf> {
        if let Some(root) = self.write_guard.as_ref().and_then(|g| g.write_root(path)) {
            return Some(root);
        }
        if self.read_guard.is_some() && crate::anchored::relative_to_root(&self.cwd, path).is_ok() {
            return Some(self.cwd.clone());
        }
        None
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
