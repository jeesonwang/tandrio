use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde::de::DeserializeOwned;
use tokio_util::sync::CancellationToken;

use protocol::{ExecutionOwner, FittedImage, ImageRef, InvocationOutcome};

use crate::backends::{
    BackendError, BackendErrorKind, BackendOperationContext, FileBackend, FileIntent, PathIdentity,
    SandboxRequirement, TextRevision, TextSnapshot, WriteGuarantee, WritePrecondition,
    WriteReceipt,
};
use crate::changes::{FileChangeObserver, FileChangeToken};
use crate::file_op_lock::{workspace_mutations, FileOpLock};
use crate::file_read_state::{FileReadKey, FileReadPathMode, FileReadState};
use crate::presentation::ToolDisplayData;
use crate::rules::{ReadGuardPhase, ReadPathGuard, WritePathGuard};

#[derive(Clone, Debug)]
pub struct ToolOutputDelta {
    pub text: String,
    pub bytes: Option<Vec<u8>>,
}

/// Maximum raw block accepted by a reliable command output observer.
pub const RELIABLE_OUTPUT_BLOCK_BYTES: usize = 64 * 1024;

/// Reliable output may wait for the session's bounded event budget.
#[async_trait]
pub trait ToolOutputObserver: Send + Sync {
    async fn send(&self, delta: ToolOutputDelta) -> bool;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureStatus {
    Captured { existed: bool },
    AlreadyCaptured { existed: bool },
    Tainted,
}

pub trait SnapshotObserver: Send + Sync {
    fn capture_before(&self, cwd: &Path, raw_path: &str) -> CaptureStatus;

    fn capture_before_with_home(
        &self,
        cwd: &Path,
        _session_home: Option<&Path>,
        raw_path: &str,
    ) -> CaptureStatus {
        self.capture_before(cwd, raw_path)
    }

    /// First-wins before-image for a read. Must not taint: a later mutation
    /// still captures, and a failed read must not refuse rewind of other files.
    fn capture_read(&self, _cwd: &Path, _raw_path: &str) -> CaptureStatus {
        CaptureStatus::Tainted
    }

    fn capture_read_with_home(
        &self,
        cwd: &Path,
        _session_home: Option<&Path>,
        raw_path: &str,
    ) -> CaptureStatus {
        self.capture_read(cwd, raw_path)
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
        "write_file" | "edit_file" => args
            .get("file_path")
            .and_then(serde_json::Value::as_str)
            .map(|raw_path| MutationIntent::Write {
                raw_path: raw_path.to_string(),
            }),
        _ => None,
    }
}

/// Final admission decision for an upcoming Bash dispatch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShellDispatchCheck {
    Proceed,
    Recheck,
    Cancelled,
}

#[derive(Clone)]
pub struct ToolContext {
    pub cwd: PathBuf,
    /// Session-authorized namespace and roots. None means no scope proof.
    pub workspace: Option<protocol::WorkspaceIdentity>,
    pub cancel: CancellationToken,
    pub output: Option<tokio::sync::mpsc::Sender<ToolOutputDelta>>,
    /// Synchronous reliable delivery for output that must not use the preview queue.
    pub output_observer: Option<Arc<dyn ToolOutputObserver>>,
    pub read_guard: Option<ReadPathGuard>,
    pub read_phase: ReadGuardPhase,
    pub file_read_path_mode: FileReadPathMode,
    pub file_reads: Option<FileReadState>,
    pub write_guard: Option<WritePathGuard>,
    pub snapshot: Option<Arc<dyn SnapshotObserver>>,
    pub image_store: Option<Arc<dyn ImageStore>>,
    pub changes: Option<Arc<dyn FileChangeObserver>>,
    pub change_call: Option<crate::changes::FileChangeCall>,
    pub execution_owner: ExecutionOwner,
    pub sandbox: SandboxRequirement,
    /// Set when an ACP client confirmed the call. Backends must not treat this as a sandbox.
    pub acp_confirmed: bool,
    /// Workspace file authority. `None` uses the guarded local backend, not a second read in the tool.
    pub files: Option<Arc<dyn FileBackend>>,
    /// Already-authorized AGENTS and skill reads. Not the workspace editor.
    pub discovery: Option<Arc<dyn skills::DiscoverySource>>,
    /// Optional owner for publishing a client terminal before release.
    pub terminal_observer: Option<Arc<dyn crate::TerminalObserver>>,
    pub call_id: Option<String>,
    pub turn_id: Option<String>,
    /// Original submitted request, retained across approval and execution retries.
    pub sampling_request_id: Option<String>,
    pub stall_view: Arc<crate::StallView>,
    pub task_origin: Option<crate::TaskOriginRef>,
    pub output_pump_slot: Option<Arc<std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>>,
    pub tool_snapshot: Option<crate::ToolSnapshot>,
    pub read_only_bash: bool,
    /// Shell state and startup configuration approved for this Bash invocation.
    pub approved_shell_state: Option<Arc<crate::ShellStateSnapshot>>,
    pub approved_shell_environment: Option<Arc<crate::ShellEnvironmentEvidence>>,
    /// Called after approval checks and immediately before Bash dispatch. The
    /// shell state lock may be held, so the callback must not acquire it.
    pub shell_dispatch_check: Option<Arc<dyn Fn() -> ShellDispatchCheck + Send + Sync>>,
    pub home_dir: Option<PathBuf>,
}

impl std::fmt::Debug for ToolContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolContext")
            .field("cwd", &self.cwd)
            .field("read_phase", &format_args!("{:?}", self.read_phase))
            .field(
                "file_read_path_mode",
                &format_args!("{:?}", self.file_read_path_mode),
            )
            .field("has_file_reads", &self.file_reads.is_some())
            .field("has_read_guard", &self.read_guard.is_some())
            .field("has_write_guard", &self.write_guard.is_some())
            .field("has_snapshot", &self.snapshot.is_some())
            .field("has_changes", &self.changes.is_some())
            .field("sandbox", &format_args!("{:?}", self.sandbox))
            .field("acp_confirmed", &self.acp_confirmed)
            .field("has_files", &self.files.is_some())
            .field("has_discovery", &self.discovery.is_some())
            .field("call_id", &self.call_id)
            .field("turn_id", &self.turn_id)
            .field("has_output_pump_slot", &self.output_pump_slot.is_some())
            .field("read_only_bash", &self.read_only_bash)
            .field("has_home_dir", &self.home_dir.is_some())
            .finish_non_exhaustive()
    }
}

impl ToolContext {
    pub fn new(cwd: PathBuf, cancel: CancellationToken) -> Self {
        Self {
            cwd,
            workspace: None,
            cancel,
            output: None,
            output_observer: None,
            read_guard: None,
            read_phase: ReadGuardPhase::Preview,
            file_read_path_mode: FileReadPathMode::default(),
            file_reads: None,
            write_guard: None,
            snapshot: None,
            image_store: None,
            changes: None,
            change_call: None,
            execution_owner: ExecutionOwner {
                session_id: String::new(),
                executor_id: None,
                turn_id: None,
            },
            sandbox: SandboxRequirement::NotRequired,
            acp_confirmed: false,
            files: None,
            discovery: None,
            terminal_observer: None,
            call_id: None,
            turn_id: None,
            sampling_request_id: None,
            stall_view: Arc::default(),
            task_origin: None,
            output_pump_slot: None,
            tool_snapshot: None,
            read_only_bash: false,
            approved_shell_state: None,
            approved_shell_environment: None,
            shell_dispatch_check: None,
            home_dir: None,
        }
    }

    pub fn with_home_dir(mut self, home_dir: Option<PathBuf>) -> Self {
        self.home_dir = home_dir;
        self
    }

    pub fn with_read_only_bash(mut self, read_only: bool) -> Self {
        self.read_only_bash = read_only;
        self
    }

    pub fn with_tool_snapshot(mut self, snapshot: crate::ToolSnapshot) -> Self {
        self.tool_snapshot = Some(snapshot);
        self
    }

    pub fn with_terminal_observer(mut self, observer: Arc<dyn crate::TerminalObserver>) -> Self {
        self.terminal_observer = Some(observer);
        self
    }

    /// Deliver reliable command output directly into the session event budget.
    pub fn with_output_observer(mut self, observer: Arc<dyn ToolOutputObserver>) -> Self {
        self.output_observer = Some(observer);
        self
    }

    pub fn with_files(mut self, files: Arc<dyn FileBackend>) -> Self {
        self.files = Some(files);
        self
    }

    pub fn with_workspace(mut self, workspace: protocol::WorkspaceIdentity) -> Self {
        self.workspace = Some(workspace);
        self
    }

    pub fn with_discovery(mut self, discovery: Arc<dyn skills::DiscoverySource>) -> Self {
        self.discovery = Some(discovery);
        self
    }

    pub fn backend_operation(&self) -> BackendOperationContext {
        BackendOperationContext {
            owner: self.execution_owner.clone(),
            cancel: self.cancel.clone(),
            phase: self.read_phase.clone(),
        }
    }

    pub fn file_backend(&self) -> Arc<dyn FileBackend> {
        if let Some(files) = &self.files {
            return Arc::clone(files);
        }
        Arc::new(LocalToolFiles {
            cwd: self.cwd.clone(),
            read_guard: self.read_guard.clone(),
            write_guard: self.write_guard.clone(),
            phase: self.read_phase.clone(),
            lock: FileOpLock::new(),
        })
    }

    pub fn with_execution(mut self, owner: ExecutionOwner) -> Self {
        self.execution_owner = owner;
        self
    }

    pub fn with_sandbox(mut self, sandbox: SandboxRequirement) -> Self {
        self.sandbox = sandbox;
        self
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

    pub fn with_file_reads(mut self, mode: FileReadPathMode, state: FileReadState) -> Self {
        self.file_read_path_mode = mode;
        self.file_reads = Some(state);
        self
    }

    /// Track only paths that this context can associate with its file I/O.
    /// The local fallback can interpret `..` after a symlink differently from
    /// the lexical key, so use a direct path to obtain proof for a tracked edit.
    pub fn file_read_key(&self, path: &Path) -> Option<FileReadKey> {
        self.file_reads.as_ref()?;
        let native = self.file_read_path_mode == FileReadPathMode::Native;
        if native
            && (matches!(self.read_phase, ReadGuardPhase::WriteOnly)
                || self.check_read_path(&self.policy_path(path)).is_err())
        {
            // Without read access we cannot prove an ambiguous fallback traversal.
            if self.files.is_none()
                && path
                    .components()
                    .any(|c| c == std::path::Component::ParentDir)
            {
                return None;
            }
            return Some(crate::file_read_state::track_key_with_access(
                &self.cwd,
                self.workspace.as_ref(),
                self.file_read_path_mode,
                path,
                false,
            ));
        }
        let key = crate::admissible_track_key(
            &self.cwd,
            self.workspace.as_ref(),
            self.file_read_path_mode,
            path,
            native && self.files.is_none(),
        )?;
        #[cfg(target_os = "macos")]
        if native {
            self.file_reads
                .as_ref()?
                .reconcile_native_alias(&key, |old| self.check_read_path(old).is_ok());
        }
        Some(key)
    }

    pub fn is_local_native_file_io(&self) -> bool {
        self.file_read_path_mode == FileReadPathMode::Native
            && self
                .workspace
                .as_ref()
                .is_none_or(|w| matches!(w.namespace(), "native" | "local"))
            && self
                .files
                .as_ref()
                .is_none_or(|b| matches!(b.authority().as_str(), "native" | "local"))
    }

    pub fn format_display_path(&self, path: &Path) -> String {
        if self.is_local_native_file_io() {
            crate::paths::format_session_display_path(&self.cwd, self.home_dir.as_deref(), path)
        } else {
            crate::paths::format_session_display_path_lexical(
                &self.cwd,
                self.home_dir.as_deref(),
                path,
            )
        }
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

    fn has_path_guard(&self) -> bool {
        self.read_guard.is_some() || self.write_guard.is_some()
    }

    pub(crate) fn anchored_open_root(&self, path: &Path) -> Option<PathBuf> {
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

    pub(crate) fn policy_path(&self, path: &Path) -> PathBuf {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.cwd.join(path)
        }
    }

    fn check_read_path(&self, path: &Path) -> Result<(), Box<BackendError>> {
        if self.cancel.is_cancelled() {
            return Err(Box::new(BackendError::cancelled()));
        }
        if self
            .read_guard
            .as_ref()
            .is_some_and(|guard| guard.blocks_read(path, &self.read_phase))
        {
            return Err(Box::new(BackendError::denied(
                "read denied by permission policy",
            )));
        }
        Ok(())
    }

    pub(crate) fn check_write_path(&self, path: &Path) -> Result<(), Box<BackendError>> {
        self.check_write_intent(path, false)
    }

    pub(crate) fn check_write_intent(
        &self,
        path: &Path,
        create_only: bool,
    ) -> Result<(), Box<BackendError>> {
        if self.cancel.is_cancelled() {
            return Err(Box::new(BackendError::cancelled_before_start()));
        }
        if let Some(guard) = &self.write_guard {
            if create_only {
                guard.check_create(path)
            } else {
                guard.check(path)
            }
            .map_err(BackendError::denied)?;
        }
        if let Some(files) = &self.files {
            self.check_remote_workspace_path(path, &files.authority())?;
        }
        Ok(())
    }

    fn check_remote_workspace_path(
        &self,
        path: &Path,
        authority: &str,
    ) -> Result<(), Box<BackendError>> {
        if matches!(authority, "local" | "native") {
            return Ok(());
        }
        if let Some(workspace) = &self.workspace {
            let logical = crate::paths::logical_workspace_path(&self.cwd, path);
            if !logical.is_absolute()
                || !workspace
                    .roots()
                    .iter()
                    .any(|root| logical.starts_with(root))
            {
                return Err(Box::new(BackendError::denied(
                    "path is outside authorized workspace",
                )));
            }
        }
        Ok(())
    }

    /// Remote logical identities must identify the path that was authorized.
    /// Do not rewrite a returned identity: its verifier may bind the exact path.
    fn check_resolved_path(
        &self,
        requested: &Path,
        identity: &PathIdentity,
        authority: &str,
    ) -> Result<(), Box<BackendError>> {
        if identity.authority != authority {
            return Err(Box::new(BackendError::denied(
                "workspace backend authority mismatch",
            )));
        }
        if let Some(workspace) = &self.workspace {
            let local_alias = matches!(authority, "local" | "native")
                && matches!(workspace.namespace(), "local" | "native")
                && matches!(identity.namespace.as_str(), "local" | "native");
            if !local_alias && identity.namespace != workspace.namespace() {
                return Err(Box::new(BackendError::denied(
                    "workspace backend namespace mismatch",
                )));
            }
        }
        if authority != "local" && authority != "native" {
            let expected = crate::paths::logical_workspace_path(&self.cwd, requested);
            if !expected.is_absolute() || identity.logical_path.as_os_str() != expected.as_os_str()
            {
                return Err(Box::new(BackendError::denied(
                    "remote workspace path identity mismatch",
                )));
            }
        }
        Ok(())
    }

    pub(crate) async fn is_absent_for_write(&self, path: &Path) -> Result<bool, Box<BackendError>> {
        self.check_write_intent(&self.policy_path(path), true)?;
        let backend = self.file_backend();
        let op = self.backend_operation();
        let identity = select_backend(&self.cancel, backend.resolve_for_create(path, &op)).await?;
        self.check_resolved_path(path, &identity, &backend.authority())?;
        self.check_write_intent(&identity.logical_path, true)?;
        select_backend(&self.cancel, backend.is_absent_for_write(&identity, &op)).await
    }

    #[allow(
        clippy::result_large_err,
        reason = "Keep the public ToolContext error type consistent with FileBackend."
    )]
    pub async fn read_text_snapshot(&self, path: &Path) -> Result<TextSnapshot, BackendError> {
        self.check_read_path(&self.policy_path(path))?;
        let backend = self.file_backend();
        let authority = backend.authority();
        self.check_remote_workspace_path(path, &authority)?;
        let op = self.backend_operation();
        let identity =
            select_backend(&self.cancel, backend.resolve(path, FileIntent::Read, &op)).await?;
        self.check_resolved_path(path, &identity, &authority)?;
        self.check_read_path(&identity.logical_path)?;
        select_backend(&self.cancel, backend.read_text(&identity, &op))
            .await
            .map_err(BackendError::from)
    }

    #[allow(
        clippy::result_large_err,
        reason = "Keep the public ToolContext error type consistent with FileBackend."
    )]
    pub async fn read_binary_snapshot(&self, path: &Path) -> Result<Vec<u8>, BackendError> {
        self.check_read_path(&self.policy_path(path))?;
        let backend = self.file_backend();
        let authority = backend.authority();
        self.check_remote_workspace_path(path, &authority)?;
        let op = self.backend_operation();
        let identity =
            select_backend(&self.cancel, backend.resolve(path, FileIntent::Read, &op)).await?;
        self.check_resolved_path(path, &identity, &authority)?;
        self.check_read_path(&identity.logical_path)?;
        select_backend(&self.cancel, backend.read_binary(&identity, &op))
            .await
            .map_err(BackendError::from)
    }

    #[allow(
        clippy::result_large_err,
        reason = "Keep the public ToolContext error type consistent with FileBackend."
    )]
    pub async fn list_backend_dir(
        &self,
        path: &Path,
    ) -> Result<Vec<crate::DirectoryEntry>, BackendError> {
        self.check_read_path(&self.policy_path(path))?;
        let backend = self.file_backend();
        let authority = backend.authority();
        self.check_remote_workspace_path(path, &authority)?;
        let op = self.backend_operation();
        let identity =
            select_backend(&self.cancel, backend.resolve(path, FileIntent::Read, &op)).await?;
        self.check_resolved_path(path, &identity, &authority)?;
        self.check_read_path(&identity.logical_path)?;
        select_backend(&self.cancel, backend.list_dir(&identity, &op))
            .await
            .map_err(BackendError::from)
    }

    /// Write through the file authority. Unconfirmed commits stay quarantined until a receipt or a proved stop.
    #[allow(
        clippy::result_large_err,
        reason = "Keep the public ToolContext error type consistent with FileBackend."
    )]
    pub async fn commit_text(
        &self,
        path: &Path,
        text: &str,
        precondition: WritePrecondition,
    ) -> Result<WriteReceipt, BackendError> {
        let create_only = precondition == WritePrecondition::CreateIfAbsent;
        self.check_write_intent(&self.policy_path(path), create_only)?;
        let backend = self.file_backend();
        let authority = backend.authority();
        let mut op = self.backend_operation();
        // Creating a directory entry needs no content read. Blind writes have no read grant.
        if matches!(op.phase, ReadGuardPhase::WriteOnly)
            || create_only
            || (precondition == WritePrecondition::None
                && self.read_guard.as_ref().is_some_and(|guard| {
                    guard.blocks_read(&self.policy_path(path), &ReadGuardPhase::Preview)
                }))
        {
            op.phase = ReadGuardPhase::WriteOnly;
        }
        let resolution = if create_only {
            backend.resolve_for_create(path, &op)
        } else {
            backend.resolve(path, FileIntent::Write, &op)
        };
        let identity = select_backend(&self.cancel, resolution)
            .await
            .map_err(|error| {
                if error.kind() == BackendErrorKind::Cancelled {
                    BackendError::cancelled_before_start()
                } else {
                    BackendError::from(error)
                }
            })?;
        self.check_resolved_path(path, &identity, &authority)?;
        self.check_write_intent(&identity.logical_path, create_only)?;
        if self
            .write_guard
            .as_ref()
            .and_then(WritePathGuard::approved_remote_identity)
            .is_some_and(|approved| !backend.matches_approved_identity(&identity, approved))
        {
            return Err(BackendError::denied(
                "resolved entry differs from the approved edit target; retry the edit",
            ));
        }
        if create_only
            && self
                .write_guard
                .as_ref()
                .and_then(WritePathGuard::approved_target)
                .is_some_and(|approved| !backend.matches_approved_create(&identity, approved))
        {
            return Err(BackendError::denied(
                "resolved entry differs from the approved edit target; retry the edit",
            ));
        }
        let quarantine_path = identity.logical_path.clone();
        if workspace_mutations().is_quarantined(&authority, &quarantine_path) {
            return Err(BackendError::conflict(
                "path is quarantined after an unconfirmed write",
            ));
        }
        // Keep write_text's result after it has started. A ready caller token
        // must not drop the future or invent a cancelled error with no operation id.
        let result = backend.write_text(&identity, text, precondition, &op).await;
        match result {
            // A successful receipt belongs to this operation only. An unknown
            // registered concurrently may belong to a different operation.
            Ok(receipt) => Ok(receipt),
            Err(error) if error.kind() == BackendErrorKind::CommitUnknown => {
                if !error.quarantine_recorded() {
                    let operation_id = error.operation_id.clone().unwrap_or_default();
                    workspace_mutations().note_unconfirmed(
                        &authority,
                        &quarantine_path,
                        &operation_id,
                        &self.execution_owner,
                    );
                }
                Err(error)
            }
            // Proving this operation did not start does not prove that a
            // different operation on the same path has stopped.
            Err(error) if error.proved_unstarted() => Err(error),
            Err(error) if error.kind() == BackendErrorKind::Cancelled => {
                if !error.quarantine_recorded() {
                    let operation_id = error.operation_id.clone().unwrap_or_default();
                    workspace_mutations().note_unconfirmed(
                        &authority,
                        &quarantine_path,
                        &operation_id,
                        &self.execution_owner,
                    );
                }
                Err(error)
            }
            Err(error) => Err(error),
        }
    }
}

async fn select_backend<T>(
    cancel: &tokio_util::sync::CancellationToken,
    fut: impl std::future::Future<Output = Result<T, BackendError>>,
) -> Result<T, Box<BackendError>> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(Box::new(BackendError::cancelled())),
        result = fut => result.map_err(Box::new),
    }
}

#[derive(Clone)]
struct LocalToolFiles {
    cwd: PathBuf,
    read_guard: Option<ReadPathGuard>,
    write_guard: Option<WritePathGuard>,
    phase: ReadGuardPhase,
    lock: FileOpLock,
}

impl LocalToolFiles {
    /// Conditional creation always walks from an authorized root without following links.
    fn create_target(&self, path: &PathIdentity) -> Result<(PathBuf, PathBuf), Box<BackendError>> {
        let logical = &path.logical_path;
        let expected = path.verified.as_str();
        let target = match &self.write_guard {
            Some(guard) => guard.create_target(logical, expected).or_else(|| {
                if guard.enforces_boundary() {
                    return None;
                }
                let root = logical.ancestors().last().unwrap_or(&self.cwd);
                crate::anchored::create_target(logical, expected, std::iter::once(root))
            }),
            None => crate::anchored::create_target(
                logical,
                expected,
                std::iter::once(self.cwd.as_path()),
            ),
        };
        let (root, target) = target.ok_or_else(|| {
            Box::new(BackendError::denied(
                "path is outside workspace roots or its resolved entry changed",
            ))
        })?;
        if let Some(guard) = &self.write_guard {
            guard
                .check_create(&target)
                .map_err(|msg| Box::new(BackendError::denied(msg)))?;
        }
        Ok((root, target))
    }

    fn open_read(&self, path: &Path) -> std::io::Result<File> {
        let anchored = self
            .write_guard
            .as_ref()
            .and_then(|guard| guard.lexical_write_root(path))
            .or_else(|| {
                if self.read_guard.is_some() && crate::anchored::is_lexical_under(&self.cwd, path) {
                    Some(self.cwd.clone())
                } else {
                    None
                }
            });
        let guarded = self.read_guard.is_some() || self.write_guard.is_some();
        match anchored {
            #[cfg(unix)]
            Some(root) => crate::anchored::open_regular_nofollow(&root, path),
            _ => crate::anchored::open_regular_path(path, guarded),
        }
    }

    fn read_bytes(&self, path: &Path) -> Result<Vec<u8>, Box<BackendError>> {
        if self
            .read_guard
            .as_ref()
            .is_some_and(|guard| guard.blocks_read(path, &self.phase))
        {
            return Err(Box::new(BackendError::denied(
                "read denied by permission policy",
            )));
        }
        let map_error = |err| {
            if crate::anchored::is_unsupported_file_read(&err) {
                BackendError::unsupported(err.to_string())
            } else {
                map_local_io(err)
            }
        };
        let file = self.open_read(path).map_err(map_error)?;
        let max_bytes = crate::backends::DEFAULT_MAX_FILE_READ_BYTES;
        if file.metadata().map_err(map_error)?.len() > max_bytes as u64 {
            return Err(Box::new(BackendError::io(format!(
                "file exceeds maximum read size ({max_bytes} bytes)"
            ))));
        }
        let mut buf = Vec::new();
        std::io::Read::read_to_end(
            &mut std::io::Read::take(file, (max_bytes.saturating_add(1)) as u64),
            &mut buf,
        )
        .map_err(map_error)?;
        if buf.len() > max_bytes {
            return Err(Box::new(BackendError::io(format!(
                "file exceeds maximum read size ({max_bytes} bytes)"
            ))));
        }
        Ok(buf)
    }

    fn snapshot(&self, path: &Path) -> Result<TextSnapshot, Box<BackendError>> {
        match self.read_bytes(path) {
            Ok(bytes) => {
                let text = String::from_utf8(bytes).map_err(|err| {
                    BackendError::unsupported(format!("file is not utf-8: {err}"))
                })?;
                Ok(TextSnapshot::Present {
                    revision: TextRevision {
                        token: local_revision(text.as_bytes()),
                    },
                    text,
                })
            }
            Err(error) if error.kind() == BackendErrorKind::NotFound => Ok(TextSnapshot::Missing),
            Err(error) => Err(error),
        }
    }

    fn write_bytes(&self, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
        if let Some(root) = self
            .write_guard
            .as_ref()
            .and_then(|guard| guard.write_root(path))
        {
            crate::anchored::write_nofollow(&root, path, bytes)
        } else if self
            .write_guard
            .as_ref()
            .is_some_and(|guard| !guard.enforces_boundary())
        {
            if path
                .components()
                .any(|comp| matches!(comp, std::path::Component::ParentDir))
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "write path must not contain '..'",
                ));
            }
            let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "write path must have a parent directory",
                ));
            };
            let Some(leaf) = path.file_name() else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "write path must have a file name",
                ));
            };
            let mut missing_tail = Vec::new();
            let mut cursor = parent.to_path_buf();
            let anchor_root = loop {
                if cursor.as_os_str().is_empty() {
                    break std::fs::canonicalize(&self.cwd)?;
                }
                match std::fs::canonicalize(&cursor) {
                    Ok(canon) => break canon,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        let Some(name) = cursor.file_name() else {
                            return Err(err);
                        };
                        missing_tail.push(name.to_os_string());
                        cursor = cursor.parent().map(Path::to_path_buf).unwrap_or_default();
                    }
                    Err(err) => return Err(err),
                }
            };
            let mut target = anchor_root.clone();
            for part in missing_tail.iter().rev() {
                target.push(part);
            }
            target.push(leaf);
            if let Some(guard) = &self.write_guard {
                guard.check(&target).map_err(|msg| {
                    std::io::Error::new(std::io::ErrorKind::PermissionDenied, msg)
                })?;
            }
            crate::anchored::write_nofollow(&anchor_root, &target, bytes)
        } else {
            crate::anchored::write_nofollow(&self.cwd, path, bytes)
        }
    }
}

#[async_trait::async_trait]
impl FileBackend for LocalToolFiles {
    fn supports_conditional_create(&self) -> bool {
        true
    }

    fn matches_approved_create(&self, resolved: &PathIdentity, approved: &Path) -> bool {
        resolved.verified == crate::paths::native_entry_identity(approved)
    }

    async fn resolve_for_create(
        &self,
        path: &Path,
        op: &BackendOperationContext,
    ) -> Result<PathIdentity, BackendError> {
        if op.cancel.is_cancelled() {
            return Err(BackendError::cancelled_before_start());
        }
        let logical_path = self.cwd.join(path);
        if let Some(guard) = &self.write_guard {
            guard
                .check_create(&logical_path)
                .map_err(BackendError::denied)?;
        }
        let verified = crate::paths::native_entry_identity(
            &crate::paths::canonical_directory_entry(&logical_path).map_err(map_local_io)?,
        );
        Ok(PathIdentity {
            authority: self.authority(),
            namespace: "local".into(),
            logical_path,
            verified,
        })
    }

    async fn is_absent_for_write(
        &self,
        path: &PathIdentity,
        op: &BackendOperationContext,
    ) -> Result<bool, BackendError> {
        if op.cancel.is_cancelled() {
            return Err(BackendError::cancelled_before_start());
        }
        if let Some(guard) = &self.write_guard {
            guard
                .check_create(&path.logical_path)
                .map_err(BackendError::denied)?;
        }
        let (root, target) = self.create_target(path)?;
        crate::anchored::absent_nofollow(&root, &target).map_err(map_local_io)
    }

    fn authority(&self) -> String {
        "local".into()
    }

    async fn resolve(
        &self,
        path: &Path,
        intent: FileIntent,
        op: &BackendOperationContext,
    ) -> Result<PathIdentity, BackendError> {
        if op.cancel.is_cancelled() {
            return Err(BackendError::cancelled());
        }
        let logical = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.cwd.join(path)
        };
        match intent {
            FileIntent::Read => {
                if self
                    .read_guard
                    .as_ref()
                    .is_some_and(|guard| guard.blocks_read(&logical, &op.phase))
                {
                    return Err(BackendError::denied("read denied by permission policy"));
                }
            }
            FileIntent::Write => {
                if let Some(guard) = &self.write_guard {
                    if let Err(reason) = guard.check(&logical) {
                        return Err(BackendError::denied(reason));
                    }
                }
            }
        }
        Ok(PathIdentity {
            authority: "local".into(),
            namespace: "local".into(),
            logical_path: logical.clone(),
            verified: logical.to_string_lossy().into_owned(),
        })
    }

    async fn read_text(
        &self,
        path: &PathIdentity,
        op: &BackendOperationContext,
    ) -> Result<TextSnapshot, BackendError> {
        if op.cancel.is_cancelled() {
            return Err(BackendError::cancelled());
        }
        let this = self.clone();
        let logical = path.logical_path.clone();
        let cancel = op.cancel.clone();
        tokio::task::spawn_blocking(move || -> Result<_, Box<BackendError>> {
            if cancel.is_cancelled() {
                return Err(BackendError::cancelled().into());
            }
            this.snapshot(&logical)
        })
        .await
        .map_err(|err| BackendError::io(format!("blocking read task failed: {err}")))?
        .map_err(BackendError::from)
    }

    async fn read_binary(
        &self,
        path: &PathIdentity,
        op: &BackendOperationContext,
    ) -> Result<Vec<u8>, BackendError> {
        if op.cancel.is_cancelled() {
            return Err(BackendError::cancelled());
        }
        let this = self.clone();
        let logical = path.logical_path.clone();
        let cancel = op.cancel.clone();
        tokio::task::spawn_blocking(move || -> Result<_, Box<BackendError>> {
            if cancel.is_cancelled() {
                return Err(BackendError::cancelled().into());
            }
            this.read_bytes(&logical)
        })
        .await
        .map_err(|err| BackendError::io(format!("blocking read task failed: {err}")))?
        .map_err(BackendError::from)
    }

    async fn list_dir(
        &self,
        path: &PathIdentity,
        op: &BackendOperationContext,
    ) -> Result<Vec<crate::DirectoryEntry>, BackendError> {
        if op.cancel.is_cancelled() {
            return Err(BackendError::cancelled());
        }
        let this = self.clone();
        let logical = path.logical_path.clone();
        let phase = op.phase.clone();
        let cancel = op.cancel.clone();
        tokio::task::spawn_blocking(move || -> Result<_, Box<BackendError>> {
            if cancel.is_cancelled() {
                return Err(BackendError::cancelled().into());
            }
            let entries = std::fs::read_dir(&logical).map_err(map_local_io)?;
            let mut listed = Vec::new();
            for entry in entries {
                if cancel.is_cancelled() {
                    return Err(BackendError::cancelled().into());
                }
                let entry = entry.map_err(map_local_io)?;
                let child = entry.path();
                if this
                    .read_guard
                    .as_ref()
                    .is_some_and(|guard| guard.blocks_read(&child, &phase))
                {
                    continue;
                }
                let kind = match entry.file_type().map_err(map_local_io)? {
                    meta if meta.is_symlink() => crate::DirectoryEntryKind::Symlink,
                    meta if meta.is_dir() => crate::DirectoryEntryKind::Directory,
                    meta if meta.is_file() => crate::DirectoryEntryKind::File,
                    _ => continue,
                };
                listed.push(crate::DirectoryEntry { path: child, kind });
            }
            Ok(listed)
        })
        .await
        .map_err(|err| BackendError::io(format!("blocking list_dir task failed: {err}")))?
        .map_err(BackendError::from)
    }

    async fn write_text(
        &self,
        path: &PathIdentity,
        text: &str,
        precondition: WritePrecondition,
        op: &BackendOperationContext,
    ) -> Result<WriteReceipt, BackendError> {
        if op.cancel.is_cancelled() {
            return Err(BackendError::cancelled_before_start());
        }
        let create_only = precondition == WritePrecondition::CreateIfAbsent;
        if let Some(guard) = &self.write_guard {
            if create_only {
                guard.check_create(&path.logical_path)
            } else {
                guard.check(&path.logical_path)
            }
            .map_err(BackendError::denied)?;
        }
        if matches!(precondition, WritePrecondition::AtomicRevision(_)) {
            return Err(BackendError::unsupported(
                "local file backend has no atomic compare-and-swap",
            ));
        }
        let lock_key = if create_only {
            let entry = crate::paths::canonical_directory_entry(&path.logical_path)
                .map_err(map_local_io)?;
            if crate::paths::native_entry_identity(&entry) != path.verified {
                return Err(BackendError::conflict(
                    "resolved entry changed before creation",
                ));
            }
            entry.to_string_lossy().into_owned()
        } else if matches!(op.phase, ReadGuardPhase::WriteOnly) {
            crate::paths::canonical_directory_entry(&path.logical_path)
                .map_err(map_local_io)?
                .to_string_lossy()
                .into_owned()
        } else {
            FileOpLock::native_path_key(&path.logical_path)
                .to_string_lossy()
                .into_owned()
        };
        let _guard = self.lock.wait_for_path(&lock_key).await;
        if let WritePrecondition::CheckRevision(expected) = &precondition {
            match self.snapshot(&path.logical_path)? {
                TextSnapshot::Present { revision, .. } if revision.token == expected.token => {}
                TextSnapshot::Present { .. } | TextSnapshot::Missing => {
                    return Err(BackendError::conflict(
                        "revision changed on disk; re-read with read_file and revise the change before retrying",
                    ));
                }
            }
        }
        if create_only {
            let (root, target) = self.create_target(path)?;
            crate::anchored::create_nofollow(&root, &target, text.as_bytes())
        } else {
            self.write_bytes(&path.logical_path, text.as_bytes())
        }
        .map_err(map_local_io)?;
        Ok(WriteReceipt {
            after_invalid: false,
            operation_id: uuid::Uuid::now_v7().to_string(),
            after: if matches!(op.phase, ReadGuardPhase::WriteOnly) {
                None
            } else {
                self.snapshot(&path.logical_path).ok()
            },
            guarantee: if create_only {
                WriteGuarantee::Atomic
            } else {
                WriteGuarantee::BestEffort
            },
        })
    }
}

fn local_revision(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}:{}", bytes.len())
}

fn map_local_io(err: std::io::Error) -> BackendError {
    match err.kind() {
        std::io::ErrorKind::NotFound => BackendError::not_found(err.to_string()),
        std::io::ErrorKind::PermissionDenied => BackendError::denied(err.to_string()),
        std::io::ErrorKind::AlreadyExists => BackendError::conflict("file already exists"),
        std::io::ErrorKind::Unsupported => BackendError::unsupported(err.to_string()),
        _ => BackendError::io(err.to_string()),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum TaskOperation {
    GetTaskOutput,
    KillTask,
}

/// Byte position of a host-rendered status, never discovered by searching stdout.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TaskVisibleProof {
    pub offset: usize,
    pub line: String,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TaskObservation {
    pub operation: TaskOperation,
    pub task_id: String,
    /// Effective wait after clamping. Zero means a poll for GetTaskOutput.
    pub timeout_ms: u64,
    pub reason: crate::WaitReason,
    pub wait_timed_out: bool,
    pub detached: bool,
    pub cleanup_unconfirmed: bool,
    pub output_drain_incomplete: bool,
    pub terminal: Option<crate::TerminationReason>,
    pub exit_code: Option<i32>,
    pub visible_proof: Option<TaskVisibleProof>,
    pub tool_call_id: Option<String>,
    pub bridged: bool,
    pub display_id: Option<String>,
    pub batch_id: Option<String>,
    pub assistant_offset: Option<usize>,
    pub raw_index: Option<usize>,
}

impl TaskObservation {
    pub(crate) fn new(
        ctx: &ToolContext,
        operation: TaskOperation,
        id: &str,
        timeout_ms: u64,
        reason: crate::WaitReason,
        record: Option<&crate::TaskRecordSnapshot>,
    ) -> Self {
        let terminal = record
            .filter(|_| {
                matches!(
                    reason,
                    crate::WaitReason::Completed | crate::WaitReason::Snapshot
                )
            })
            .and_then(crate::TaskRecordSnapshot::confirmed_termination)
            .cloned();
        let exit_code = match terminal {
            Some(crate::TerminationReason::Exited(c)) => Some(c),
            _ => None,
        };
        Self {
            operation,
            task_id: id.to_owned(),
            timeout_ms,
            reason,
            wait_timed_out: matches!(
                reason,
                crate::WaitReason::Deadline
                    | crate::WaitReason::DeadlineWithOutput
                    | crate::WaitReason::ProgressUnknown
            ),
            detached: record.is_some_and(|r| r.detached),
            cleanup_unconfirmed: record.is_some_and(|r| r.cleanup_unconfirmed),
            output_drain_incomplete: record.is_some_and(|r| r.output_drain_incomplete),
            terminal,
            exit_code,
            visible_proof: None,
            tool_call_id: ctx.call_id.clone(),
            bridged: false,
            display_id: None,
            batch_id: None,
            assistant_offset: None,
            raw_index: None,
        }
    }
}

/// Separate host status from tail/log bytes so a stale alert can be
/// withdrawn without changing command output or a sibling observation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StallDiagnostic {
    /// Host-rendered identity required for delivery, independent of withdrawal.
    pub task_id_line: Option<TaskVisibleProof>,
    pub alert: TaskVisibleProof,
    pub material: Option<TaskVisibleProof>,
}

impl TaskVisibleProof {
    pub fn visible_in(&self, text: &str) -> bool {
        !self.line.is_empty()
            && text.get(self.offset..self.offset.saturating_add(self.line.len()))
                == Some(self.line.as_str())
    }
}

impl StallDiagnostic {
    pub fn visible_in(&self, text: &str) -> bool {
        self.task_id_line
            .as_ref()
            .is_some_and(|id| id.visible_in(text))
            && self.alert.visible_in(text)
            && self.material.as_ref().is_some_and(|m| m.visible_in(text))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolRunResult {
    /// Host-rendered diagnostics, kept separate from terminal proofs.
    pub stalls: Vec<(crate::StallEvidence, StallDiagnostic)>,
    pub task_observations: Vec<TaskObservation>,
    /// Applied by the session only when it accepts this successful result.
    pub file_read_evidence: Option<crate::FileReadEvidence>,
    pub ok: bool,
    pub prompt_text: String,
    pub summary: String,
    pub display: Option<ToolDisplayData>,
    pub outcome: InvocationOutcome,
    /// List captured under the same lock as `prompt_text`. Later calls must
    /// not change this snapshot.
    pub todo_list: Option<crate::implementations::todo::TodoListSnapshot>,
    pub images: Vec<ImageRef>,
    pub control: Option<ToolControl>,
}

/// Typed tool control. Callers must not infer this by scanning result text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolControl {
    /// The Bash invocation needs fresh approval and has not been dispatched.
    ShellStateChanged,
    WaitingUser {
        question_id: String,
        message: String,
    },
    Rejected {
        code: i32,
        message: String,
    },
}

impl ToolRunResult {
    pub fn new(ok: bool, prompt_text: impl Into<String>, summary: impl Into<String>) -> Self {
        Self {
            ok,
            prompt_text: prompt_text.into(),
            summary: summary.into(),
            display: None,
            file_read_evidence: None,
            stalls: Vec::new(),
            task_observations: Vec::new(),
            outcome: if ok {
                InvocationOutcome::Succeeded
            } else {
                InvocationOutcome::Failed
            },
            todo_list: None,
            images: Vec::new(),
            control: None,
        }
    }

    pub fn with_file_read_evidence(mut self, evidence: Option<crate::FileReadEvidence>) -> Self {
        self.file_read_evidence = evidence;
        self
    }

    pub fn with_control(mut self, control: ToolControl) -> Self {
        self.control = Some(control);
        self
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
            file_read_evidence: None,
            stalls: Vec::new(),
            task_observations: Vec::new(),
            outcome,
            todo_list: None,
            images: Vec::new(),
            control: None,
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

/// Safety-projected tool arguments for the AUTO approval classifier.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClassifierProjection {
    pub text: String,
    pub truncated: bool,
}

#[async_trait]
pub trait Tool: Send + Sync + 'static {
    type Args: DeserializeOwned + Send + schemars::JsonSchema;
    type Output: Into<ToolRunResult> + Send;
    fn id(&self) -> &'static str;
    fn description(&self) -> &'static str;
    fn dynamic_description(&self) -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed(self.description())
    }
    /// Check execution constraints before permission review, independently of the declared schema.
    fn validate_preflight(&self, _args: &serde_json::Value) -> Result<(), String> {
        Ok(())
    }

    fn should_defer(&self) -> bool {
        false
    }
    fn always_load(&self) -> bool {
        false
    }
    fn search_hint(&self) -> &'static str {
        ""
    }
    fn parameters_schema(&self) -> serde_json::Value {
        crate::schema::generate_schema::<Self::Args>()
    }
    /// Format argument deserialization errors shown back to the model.
    fn format_args_error(&self, _raw_args: &serde_json::Value, err: &serde_json::Error) -> String {
        err.to_string()
    }
    /// Return a safety-only projection string for the approval classifier;
    /// defaults to empty so un-overridden tools never leak raw arguments.
    fn classifier_input(&self, _args: &Self::Args) -> String {
        String::new()
    }
    /// Return the classifier projection together with whether any field was truncated.
    fn classifier_projection(&self, args: &Self::Args) -> ClassifierProjection {
        ClassifierProjection {
            text: self.classifier_input(args),
            truncated: false,
        }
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

    #[cfg(unix)]
    #[test]
    fn outside_workspace_overwrite_never_follows_leaf_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let target_secret = outside.join("target.txt");
        std::fs::write(&target_secret, b"original-secret").unwrap();
        let leaf_link = outside.join("note.txt");
        std::os::unix::fs::symlink(&target_secret, &leaf_link).unwrap();

        let session_policy = crate::rules::SessionPolicy {
            enforce_workspace_boundary: false,
            ..Default::default()
        };
        let guard = WritePathGuard::from_policy(&session_policy, ws.clone());

        let files = LocalToolFiles {
            cwd: ws,
            read_guard: None,
            write_guard: Some(guard),
            phase: ReadGuardPhase::Preview,
            lock: FileOpLock::new(),
        };
        let error = files.write_bytes(&leaf_link, b"new-content").unwrap_err();

        assert_eq!(
            std::fs::read(&target_secret).unwrap(),
            b"original-secret",
            "leaf symlink target must never be overwritten"
        );
        assert!(error.to_string().contains("symlink"));
        assert!(std::fs::symlink_metadata(&leaf_link)
            .unwrap()
            .file_type()
            .is_symlink());
    }
}
