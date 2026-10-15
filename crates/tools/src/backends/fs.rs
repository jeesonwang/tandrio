use std::path::{Path, PathBuf};

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use protocol::ExecutionOwner;

use crate::rules::ReadGuardPhase;

pub type BackendAuthorityId = String;
pub type BackendResult<T> = Result<T, BackendError>;

#[derive(Debug, Clone)]
pub struct BackendOperationContext {
    pub owner: ExecutionOwner,
    pub cancel: CancellationToken,
    pub phase: ReadGuardPhase,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextRevision {
    pub token: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirectoryEntryKind {
    File,
    Directory,
    Symlink,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryEntry {
    pub path: PathBuf,
    pub kind: DirectoryEntryKind,
}

/// Identity returned by one backend. `logical_path` is not a local
/// canonicalize of a remote path; `verified` is that backend's own check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathIdentity {
    pub authority: BackendAuthorityId,
    pub namespace: String,
    pub logical_path: PathBuf,
    pub verified: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextSnapshot {
    Missing,
    Present {
        text: String,
        revision: TextRevision,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WritePrecondition {
    None,
    /// Same-origin recheck before a best-effort write. Not compare-and-swap.
    CheckRevision(TextRevision),
    /// Atomic compare-and-swap. Backends without CAS return Unsupported.
    AtomicRevision(TextRevision),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteGuarantee {
    BestEffort,
    Atomic,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteReceipt {
    pub operation_id: String,
    pub after: Option<TextSnapshot>,
    pub guarantee: WriteGuarantee,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileIntent {
    Read,
    Write,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendErrorKind {
    NotFound,
    Denied,
    Unsupported,
    Conflict,
    CommitUnknown,
    Cancelled,
    Io,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendError {
    pub kind: BackendErrorKind,
    pub message: String,
    pub operation_id: Option<String>,
    pub owner: Option<ExecutionOwner>,
    /// Set only when this backend observed cancel before it issued the write.
    proved_unstarted: bool,
}

impl BackendError {
    pub fn kind(&self) -> BackendErrorKind {
        self.kind
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::plain(BackendErrorKind::NotFound, message)
    }

    pub fn denied(message: impl Into<String>) -> Self {
        Self::plain(BackendErrorKind::Denied, message)
    }

    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::plain(BackendErrorKind::Unsupported, message)
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::plain(BackendErrorKind::Conflict, message)
    }

    pub fn cancelled() -> Self {
        Self::plain(BackendErrorKind::Cancelled, "cancelled")
    }

    /// Cancel was observed before this backend issued the write.
    pub fn cancelled_before_start() -> Self {
        Self {
            kind: BackendErrorKind::Cancelled,
            message: "cancelled".into(),
            operation_id: None,
            owner: None,
            proved_unstarted: true,
        }
    }

    pub fn proved_unstarted(&self) -> bool {
        self.proved_unstarted
    }

    pub fn io(message: impl Into<String>) -> Self {
        Self::plain(BackendErrorKind::Io, message)
    }

    /// The write may have landed. Callers must not retry as if it did not.
    pub fn commit_unknown(
        operation_id: impl Into<String>,
        owner: ExecutionOwner,
        message: impl Into<String>,
    ) -> Self {
        Self {
            kind: BackendErrorKind::CommitUnknown,
            message: message.into(),
            operation_id: Some(operation_id.into()),
            owner: Some(owner),
            proved_unstarted: false,
        }
    }

    fn plain(kind: BackendErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            operation_id: None,
            owner: None,
            proved_unstarted: false,
        }
    }
}

impl std::fmt::Display for BackendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.kind == BackendErrorKind::CommitUnknown {
            write!(
                f,
                "commit unknown for operation {} owned by {}: {}",
                self.operation_id.as_deref().unwrap_or(""),
                self.owner
                    .as_ref()
                    .map(|owner| owner.session_id.as_str())
                    .unwrap_or(""),
                self.message
            )
        } else {
            write!(f, "{}", self.message)
        }
    }
}

impl std::error::Error for BackendError {}

#[async_trait]
pub trait FileBackend: Send + Sync {
    /// File authority that shares one in-process path lock. Native disk is `"native"`.
    fn authority(&self) -> BackendAuthorityId {
        "native".into()
    }

    async fn resolve(
        &self,
        path: &Path,
        intent: FileIntent,
        op: &BackendOperationContext,
    ) -> BackendResult<PathIdentity>;

    async fn read_text(
        &self,
        path: &PathIdentity,
        op: &BackendOperationContext,
    ) -> BackendResult<TextSnapshot>;

    async fn write_text(
        &self,
        path: &PathIdentity,
        text: &str,
        precondition: WritePrecondition,
        op: &BackendOperationContext,
    ) -> BackendResult<WriteReceipt>;

    async fn read_binary(
        &self,
        path: &PathIdentity,
        op: &BackendOperationContext,
    ) -> BackendResult<Vec<u8>>;

    async fn list_dir(
        &self,
        path: &PathIdentity,
        op: &BackendOperationContext,
    ) -> BackendResult<Vec<DirectoryEntry>>;

    /// Partial client caps fell back to a full disk write. Editor buffers do not.
    fn disk_edit(&self) -> bool {
        false
    }
}
