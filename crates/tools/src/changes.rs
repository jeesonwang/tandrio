use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::tool::ToolContext;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FileChangeStatus {
    Added,
    Modified,
    Deleted,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangesAvailability {
    Ready,
    Loading,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct FileChangeSnapshot {
    pub path: String,
    pub status: FileChangeStatus,
    pub additions: Option<usize>,
    pub deletions: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionChangesSnapshot {
    pub parent_session_id: String,
    pub revision: u64,
    pub availability: ChangesAvailability,
    pub durable: bool,
    pub files: Vec<FileChangeSnapshot>,
}

/// Latest live diff for one parent turn. The session ledger has its own storage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnDiffSnapshot {
    pub parent_session_id: String,
    pub turn_id: Option<String>,
    pub revision: u64,
    pub availability: ChangesAvailability,
    pub files: Vec<FileChangeSnapshot>,
}

/// Identity of one write invocation. Display replay of the same executor,
/// turn, and call does not register a second change. A reused call id in
/// another turn or another executing session is a different operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileChangeCall {
    pub executor_session_id: String,
    pub turn_id: String,
    pub call_id: String,
}

/// Opaque operation id created by a [`FileChangeObserver`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FileChangeToken {
    id: u64,
}

impl FileChangeToken {
    pub fn fresh() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
        }
    }

    pub fn raw(&self) -> u64 {
        self.id
    }
}

/// Optional observation around a file write or shell command.
///
/// `before_write` and `after_write` run while the caller already holds the
/// per-path file operation lock. Implementations must not take that lock again.
/// Failures stay inside the observer: the write tool keeps its own result.
#[async_trait]
pub trait FileChangeObserver: Send + Sync {
    async fn before_write(&self, ctx: &ToolContext, path: &Path) -> Option<FileChangeToken>;

    async fn after_write(&self, ctx: &ToolContext, token: FileChangeToken, write_ok: bool);

    /// Capture a shell command's baseline before it starts. Read-only commands
    /// bypass this hook, and failed launches drop the observation.
    async fn before_shell(
        self: Arc<Self>,
        _ctx: &ToolContext,
        _cwd: &Path,
        _writes: Option<crate::ShellWritePlan>,
    ) -> Option<Box<dyn ShellChangeObservation>> {
        None
    }
}

/// An observation owned by the command until its foreground or background wait ends.
#[async_trait]
pub trait ShellChangeObservation: Send {
    /// The ordinary exit status with complete, empty stderr and confirmed cleanup.
    /// An interruption, diagnostic, or missing exit evidence yields `None`.
    async fn finish(self: Box<Self>, exit_code: Option<i32>);
}

/// Logical-line additions and deletions. A trailing newline change is a
/// one-line replacement, and a final line without a newline still counts.
pub fn text_line_delta(before: &str, after: &str) -> (usize, usize) {
    let diff = similar::TextDiff::from_lines(before, after);
    let mut additions = 0usize;
    let mut deletions = 0usize;
    for change in diff.iter_all_changes() {
        match change.tag() {
            similar::ChangeTag::Insert => additions += 1,
            similar::ChangeTag::Delete => deletions += 1,
            similar::ChangeTag::Equal => {}
        }
    }
    (additions, deletions)
}

#[cfg(any(test, feature = "test-support"))]
type WriteFault = Box<dyn FnOnce(std::io::Result<()>) -> std::io::Result<()> + Send>;

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn inject_write_fault(
    path: impl Into<std::path::PathBuf>,
    fault: impl FnOnce(std::io::Result<()>) -> std::io::Result<()> + Send + 'static,
) {
    WRITE_FAULTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push((path.into(), Box::new(fault)));
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) fn take_write_fault(path: &Path) -> Option<WriteFault> {
    let mut pending = WRITE_FAULTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let index = pending
        .iter()
        .position(|(candidate, _)| candidate == path)?;
    Some(pending.remove(index).1)
}

#[cfg(any(test, feature = "test-support"))]
static WRITE_FAULTS: std::sync::Mutex<Vec<(std::path::PathBuf, WriteFault)>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(any(test, feature = "test-support"))]
pub(crate) fn apply_write_fault(path: &Path, res: std::io::Result<()>) -> std::io::Result<()> {
    if let Some(fault) = take_write_fault(path) {
        fault(res)
    } else {
        res
    }
}

#[cfg(not(any(test, feature = "test-support")))]
#[inline(always)]
pub(crate) fn apply_write_fault(_path: &Path, res: std::io::Result<()>) -> std::io::Result<()> {
    res
}

impl SessionChangesSnapshot {
    pub fn totals(&self) -> Option<(usize, usize)> {
        sum_diff(self.availability, &self.files)
    }
}

impl TurnDiffSnapshot {
    pub fn totals(&self) -> Option<(usize, usize)> {
        sum_diff(self.availability, &self.files)
    }
}

fn sum_diff(
    availability: ChangesAvailability,
    files: &[FileChangeSnapshot],
) -> Option<(usize, usize)> {
    if availability != ChangesAvailability::Ready {
        return None;
    }
    let mut added = 0usize;
    let mut removed = 0usize;
    for file in files {
        if file.status == FileChangeStatus::Unknown {
            return None;
        }
        added = added.checked_add(file.additions?)?;
        removed = removed.checked_add(file.deletions?)?;
    }
    Some((added, removed))
}
