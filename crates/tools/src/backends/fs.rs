use std::path::{Path, PathBuf};
use std::sync::Arc;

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
    /// Publish a new file only when it is still absent. Native backends enforce
    /// this atomically (`WriteGuarantee::Atomic`); client/remote backends enforce
    /// it via locked pre-write absence recheck (`WriteGuarantee::BestEffort`).
    CreateIfAbsent,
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
    /// A supplied post-write snapshot could not be verified. The commit itself is confirmed.
    pub after_invalid: bool,
    pub guarantee: WriteGuarantee,
}

impl WriteReceipt {
    /// A supplied observation can invalidate evidence for the submitted bytes.
    pub(crate) fn confirms_digest(&self, submitted: [u8; 32]) -> bool {
        if self.after_invalid {
            return false;
        }
        match &self.after {
            None => true,
            Some(TextSnapshot::Missing) => false,
            Some(TextSnapshot::Present { text, .. }) => crate::file_read_digest(text) == submitted,
        }
    }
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
    /// A process-local dispatch check proved the command has not started.
    shell_dispatch_recheck: bool,
    /// The message originated outside the process and must not enter tool or UI output.
    untrusted_detail: bool,
    /// This exact unknown operation was already registered by the backend.
    quarantine_recorded: bool,
}

impl BackendError {
    pub fn kind(&self) -> BackendErrorKind {
        self.kind
    }

    /// Mark free-form error details from an untrusted backend response.
    pub fn with_untrusted_detail(mut self) -> Self {
        self.untrusted_detail = true;
        self
    }

    /// Record that the backend has already registered this unknown operation.
    pub fn with_quarantine_recorded(mut self) -> Self {
        self.quarantine_recorded = true;
        self
    }

    pub fn quarantine_recorded(&self) -> bool {
        self.quarantine_recorded
    }

    /// Safe text for model-visible results and permission previews. The full
    /// structured error and write ownership remain available to internal callers.
    pub fn user_message(&self) -> String {
        if !self.untrusted_detail {
            return self.to_string();
        }
        match self.kind {
            BackendErrorKind::NotFound => "resource not found".into(),
            BackendErrorKind::Denied => "operation denied".into(),
            BackendErrorKind::Unsupported => "operation unsupported".into(),
            BackendErrorKind::Conflict => "operation conflict".into(),
            BackendErrorKind::CommitUnknown => format!(
                "commit unknown for operation {} owned by {}: write outcome is unconfirmed",
                self.operation_id.as_deref().unwrap_or(""),
                self.owner
                    .as_ref()
                    .map(|owner| owner.session_id.as_str())
                    .unwrap_or(""),
            ),
            BackendErrorKind::Cancelled => "cancelled".into(),
            BackendErrorKind::Io => "file request failed".into(),
        }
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

    pub(crate) fn shell_dispatch_recheck() -> Self {
        Self {
            shell_dispatch_recheck: true,
            ..Self::conflict("shell approval changed before dispatch")
        }
    }

    /// Whether a local dispatch check rejected this command before it started.
    pub fn is_shell_dispatch_recheck(&self) -> bool {
        self.kind == BackendErrorKind::Conflict && self.shell_dispatch_recheck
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
            shell_dispatch_recheck: false,
            untrusted_detail: false,
            quarantine_recorded: false,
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
            shell_dispatch_recheck: false,
            untrusted_detail: false,
            quarantine_recorded: false,
        }
    }

    fn plain(kind: BackendErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            operation_id: None,
            owner: None,
            proved_unstarted: false,
            shell_dispatch_recheck: false,
            untrusted_detail: false,
            quarantine_recorded: false,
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

// Synchronous boundaries box this error to keep their Result small. Moving the
// original value back preserves the complete owner and all write/privacy flags.
impl From<Box<BackendError>> for BackendError {
    fn from(error: Box<BackendError>) -> Self {
        *error
    }
}

#[async_trait]
pub trait FileBackend: Send + Sync {
    /// File authority that shares one in-process path lock. Native disk is `"native"`.
    fn authority(&self) -> BackendAuthorityId {
        "native".into()
    }

    /// Whether this authority supports [`WritePrecondition::CreateIfAbsent`] (atomic on native
    /// filesystems; locked pre-write absence recheck on client/remote backends).
    fn supports_conditional_create(&self) -> bool {
        false
    }

    /// Resolve the directory entry for a conditional create without following its leaf.
    async fn resolve_for_create(
        &self,
        path: &Path,
        op: &BackendOperationContext,
    ) -> BackendResult<PathIdentity> {
        self.resolve(path, FileIntent::Write, op).await
    }

    /// Native writers compare the selected create entry with the path saved at approval,
    /// without resolving that path again. Wrappers delegate to their edit authority.
    /// Other authorities retain their logical-path checks and opaque verification tokens.
    fn matches_approved_create(&self, _resolved: &PathIdentity, _approved: &Path) -> bool {
        true
    }

    /// Compare commit-time resolved identity with the remote identity approved at preflight.
    fn matches_approved_identity(&self, resolved: &PathIdentity, approved: &PathIdentity) -> bool {
        resolved == approved
    }

    /// Optional write-authorized absence check. It must neither follow the leaf nor read content.
    async fn is_absent_for_write(
        &self,
        _path: &PathIdentity,
        _op: &BackendOperationContext,
    ) -> BackendResult<bool> {
        Ok(false)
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

    /// Probe a supplemental same-workspace source for image bytes. A non-image
    /// is never returned as a replacement for editor text.
    async fn read_image(
        &self,
        path: &PathIdentity,
        op: &BackendOperationContext,
    ) -> BackendResult<Option<Vec<u8>>> {
        let bytes = self.read_binary(path, op).await?;
        Ok(is_image_signature(&bytes).then_some(bytes))
    }

    /// Original text authority before any supplemental binary wrapper.
    fn standalone_source_reader(&self) -> Option<Arc<dyn FileBackend>> {
        self.standalone_reader()
    }

    /// Same-workspace source used only to supplement binary images.
    fn standalone_image_source(&self) -> Option<Arc<dyn FileBackend>> {
        None
    }

    /// Optional authority for a standalone read. An edit continues to use this
    /// backend for its complete read, preview, commit, and change record.
    fn standalone_reader(&self) -> Option<Arc<dyn FileBackend>> {
        None
    }

    /// Partial client caps fell back to a full disk write. Editor buffers do not.
    fn disk_edit(&self) -> bool {
        false
    }
}

/// Supported image formats are identified by bytes, never by a filename suffix.
pub fn is_image_signature(input: &[u8]) -> bool {
    input.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a])
        || input.starts_with(&[0xff, 0xd8, 0xff])
        || input.starts_with(b"GIF87a")
        || input.starts_with(b"GIF89a")
        || (input.len() >= 12 && input.starts_with(b"RIFF") && &input[8..12] == b"WEBP")
}

#[cfg(test)]
mod tests {
    use super::{BackendError, BackendErrorKind, BackendResult, ExecutionOwner};

    async fn caller(result: Result<(), Box<BackendError>>) -> BackendResult<()> {
        result?;
        Ok(())
    }

    #[tokio::test]
    async fn boxed_error_preserves_public_fields_and_write_state() {
        let owner = ExecutionOwner {
            session_id: "session".into(),
            executor_id: Some("executor".into()),
            turn_id: Some("turn".into()),
        };
        let mut error = BackendError::commit_unknown("operation", owner.clone(), "private detail")
            .with_untrusted_detail()
            .with_quarantine_recorded();
        // Downstream callers can still assign the original public field types.
        error.kind = BackendErrorKind::CommitUnknown;
        error.message = String::from("private detail");
        error.operation_id = Some(String::from("operation"));
        error.owner = Some(owner.clone());
        let expected = error.clone();
        let error = caller(Err(Box::new(error))).await.unwrap_err();
        assert_eq!(error, expected);
        assert_eq!(error.owner, Some(owner));
        assert_eq!(error.operation_id.as_deref(), Some("operation"));
        assert!(error.quarantine_recorded());
        assert!(!error.proved_unstarted());
        assert!(!error.user_message().contains("private detail"));
        assert!(error.to_string().contains("private detail"));
    }

    #[tokio::test]
    async fn boxed_cancel_preserves_proved_unstarted() {
        for error in [
            BackendError::cancelled_before_start(),
            BackendError::cancelled(),
        ] {
            let expected = error.clone();
            let error = caller(Err(Box::new(error))).await.unwrap_err();
            assert_eq!(error, expected);
            assert_eq!(error.proved_unstarted(), expected.proved_unstarted());
            assert!(!error.quarantine_recorded());
        }
    }
}
