use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde::de::DeserializeOwned;
use tokio_util::sync::CancellationToken;

use protocol::{FittedImage, ImageRef, InvocationOutcome};

use crate::changes::{FileChangeObserver, FileChangeToken};
use crate::presentation::ToolDisplayData;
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
}

impl MutationIntent {
    pub fn raw_path(&self) -> &str {
        match self {
            Self::Write { raw_path } => raw_path,
        }
    }
}

pub trait ImageStore: Send + Sync {
    fn store_fitted(&self, fitted: &FittedImage) -> Result<std::path::PathBuf, String>;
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
    pub image_store: Option<Arc<dyn ImageStore>>,
    pub changes: Option<Arc<dyn FileChangeObserver>>,
    pub change_call: Option<crate::changes::FileChangeCall>,
    pub call_id: Option<String>,
    pub turn_id: Option<String>,
    pub output_pump_slot: Option<Arc<std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>>,
}

impl std::fmt::Debug for ToolContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolContext")
            .field("cwd", &self.cwd)
            .field("read_phase", &format_args!("{:?}", self.read_phase))
            .field("has_read_guard", &self.read_guard.is_some())
            .field("has_write_guard", &self.write_guard.is_some())
            .field("has_snapshot", &self.snapshot.is_some())
            .field("has_changes", &self.changes.is_some())
            .field("call_id", &self.call_id)
            .field("turn_id", &self.turn_id)
            .field("has_output_pump_slot", &self.output_pump_slot.is_some())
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
            image_store: None,
            changes: None,
            change_call: None,
            call_id: None,
            turn_id: None,
            output_pump_slot: None,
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

    pub fn with_image_store(mut self, image_store: Arc<dyn ImageStore>) -> Self {
        self.image_store = Some(image_store);
        self
    }

    pub fn with_changes(mut self, changes: Arc<dyn FileChangeObserver>) -> Self {
        self.changes = Some(changes);
        self
    }

    pub fn with_change_call(mut self, call: crate::changes::FileChangeCall) -> Self {
        self.change_call = Some(call);
        self
    }

    pub fn with_call_id(mut self, call_id: impl Into<String>) -> Self {
        self.call_id = Some(call_id.into());
        self
    }

    pub fn with_opt_call_id(mut self, call_id: Option<String>) -> Self {
        self.call_id = call_id;
        self
    }

    pub fn with_turn_id(mut self, turn_id: Option<String>) -> Self {
        self.turn_id = turn_id;
        self
    }

    pub fn with_output_pump_slot(
        mut self,
        slot: Option<Arc<std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>>,
    ) -> Self {
        self.output_pump_slot = slot;
        self
    }

    pub(crate) async fn observe_change_before(&self, path: &Path) -> Option<FileChangeToken> {
        let observer = self.changes.clone()?;
        let ctx = self.clone();
        let path = path.to_path_buf();
        tokio::spawn(async move { observer.before_write(&ctx, &path).await })
            .await
            .unwrap_or_default()
    }

    pub(crate) async fn observe_change_after(
        &self,
        token: Option<FileChangeToken>,
        write_ok: bool,
    ) {
        let (Some(observer), Some(token)) = (self.changes.clone(), token) else {
            return;
        };
        let ctx = self.clone();
        let _ =
            tokio::spawn(async move { observer.after_write(&ctx, token, write_ok).await }).await;
    }

    /// Open without following a trailing symlink when a read/write guard is set.
    /// Anchored paths walk from cwd or an extra writable root; others use leaf
    /// `O_NOFOLLOW` so intermediate dir symlinks (e.g. `/var`) still resolve.
    pub fn open_guarded(&self, path: &Path) -> std::io::Result<File> {
        let result = if let Some(root) = self.anchored_open_root(path) {
            crate::anchored::open_nofollow(&root, path)
        } else if self.has_path_guard() {
            crate::anchored::open_leaf_nofollow(path)
        } else {
            #[cfg(test)]
            crate::anchored::fault::take_before_open(path);
            return File::open(path);
        };
        match result {
            Err(err) if err.kind() == std::io::ErrorKind::Unsupported => File::open(path),
            other => other,
        }
    }

    pub fn read_to_string_guarded(&self, path: &Path) -> std::io::Result<String> {
        let mut file = self.open_guarded(path)?;
        let mut buf = String::new();
        std::io::Read::read_to_string(&mut file, &mut buf)?;
        Ok(buf)
    }

    fn has_path_guard(&self) -> bool {
        self.read_guard.is_some() || self.write_guard.is_some()
    }

    fn anchored_open_root(&self, path: &Path) -> Option<PathBuf> {
        if let Some(root) = self
            .write_guard
            .as_ref()
            .and_then(|g| g.lexical_write_root(path))
        {
            return Some(root);
        }
        if self.read_guard.is_some() && crate::anchored::is_lexical_under(&self.cwd, path) {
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
    pub display: Option<ToolDisplayData>,
    pub outcome: InvocationOutcome,
    /// List captured under the same lock as `prompt_text`. Later calls must
    /// not change this snapshot.
    pub todo_list: Option<crate::implementations::todo::TodoListSnapshot>,
    pub images: Vec<ImageRef>,
}

impl ToolRunResult {
    pub fn new(ok: bool, prompt_text: impl Into<String>, summary: impl Into<String>) -> Self {
        Self {
            ok,
            prompt_text: prompt_text.into(),
            summary: summary.into(),
            display: None,
            outcome: if ok {
                InvocationOutcome::Succeeded
            } else {
                InvocationOutcome::Failed
            },
            todo_list: None,
            images: Vec::new(),
        }
    }

    pub fn with_todo_list(
        mut self,
        snapshot: crate::implementations::todo::TodoListSnapshot,
    ) -> Self {
        self.todo_list = Some(snapshot);
        self
    }

    pub fn from_outcome(
        outcome: InvocationOutcome,
        prompt_text: impl Into<String>,
        summary: impl Into<String>,
    ) -> Self {
        Self {
            ok: outcome == InvocationOutcome::Succeeded,
            prompt_text: prompt_text.into(),
            summary: summary.into(),
            display: None,
            outcome,
            todo_list: None,
            images: Vec::new(),
        }
    }

    pub fn with_display(mut self, display: ToolDisplayData) -> Self {
        self.display = Some(display);
        self
    }

    pub fn with_images(mut self, images: Vec<ImageRef>) -> Self {
        self.images = images;
        self
    }
}

#[async_trait]
pub trait Tool: Send + Sync + 'static {
    type Args: DeserializeOwned + Send + schemars::JsonSchema;
    type Output: Into<ToolRunResult> + Send;
    fn id(&self) -> &'static str;
    fn description(&self) -> &'static str;
    fn parameters_schema(&self) -> serde_json::Value {
        crate::schema::generate_schema::<Self::Args>()
    }
    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output;
}

pub fn permission_denied(reason: &str) -> ToolRunResult {
    let prompt_text = if reason.is_empty() {
        "permission denied".to_string()
    } else {
        format!("permission denied: {reason}")
    };
    ToolRunResult::new(false, prompt_text, "permission denied")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_derives_outcome_from_ok() {
        let ok = ToolRunResult::new(true, "done", "ok");
        assert!(ok.ok);
        assert_eq!(ok.outcome, InvocationOutcome::Succeeded);

        let failed = ToolRunResult::new(false, "boom", "failed");
        assert!(!failed.ok);
        assert_eq!(failed.outcome, InvocationOutcome::Failed);
    }

    #[test]
    fn from_outcome_derives_ok_from_terminal_state() {
        let denied = ToolRunResult::from_outcome(InvocationOutcome::Denied, "no", "denied");
        assert!(!denied.ok);
        assert_eq!(denied.outcome, InvocationOutcome::Denied);

        let succeeded = ToolRunResult::from_outcome(InvocationOutcome::Succeeded, "done", "ok");
        assert!(succeeded.ok);
        assert_eq!(succeeded.outcome, InvocationOutcome::Succeeded);

        for outcome in [
            InvocationOutcome::Cancelled,
            InvocationOutcome::TimedOut,
            InvocationOutcome::Failed,
            InvocationOutcome::Skipped,
        ] {
            let result = ToolRunResult::from_outcome(outcome, "x", "y");
            assert!(!result.ok);
            assert_eq!(result.outcome, outcome);
        }
    }

    #[test]
    fn permission_denied_uses_failed_outcome_via_new() {
        let denied = permission_denied("path");
        assert!(!denied.ok);
        assert_eq!(denied.outcome, InvocationOutcome::Failed);
    }
}
