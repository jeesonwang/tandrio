use std::io::{self, Read};
use std::path::{Path, PathBuf};

use async_trait::async_trait;

use protocol::WorkspaceIdentity;

use crate::anchored::{
    open_regular_nofollow, read_dir_nofollow, read_dir_nofollow_limited, write_nofollow_anchored,
    AnchoredDirKind, AnchoredWrite, PinnedRoot,
};
use crate::file_op_lock::FileOpLock;
use crate::paths::{canonicalize_nearest_existing, logical_workspace_path};
use crate::rules::{
    anchored_workspace_root, path_within_roots, ReadPathGuard, SessionPolicy, WritePathGuard,
};

use super::{
    BackendError, BackendErrorKind, BackendOperationContext, BackendResult, DirectoryEntry,
    DirectoryEntryKind, FileBackend, FileIntent, PathIdentity, TextRevision, TextSnapshot,
    WriteGuarantee, WritePrecondition, WriteReceipt,
};

pub const NATIVE_AUTHORITY: &str = "native";
pub(crate) const DEFAULT_MAX_FILE_READ_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone)]
pub struct NativeFileBackend {
    workspace: WorkspaceIdentity,
    shell_authorized_workspace: Option<WorkspaceIdentity>,
    read_guard: ReadPathGuard,
    write_guard: WritePathGuard,
    lock: FileOpLock,
    disk_edit: bool,
    /// Workspace roots plus configured writable roots. The extra roots are not
    /// session additionalDirectories.
    boundary: Vec<PathBuf>,
    read_limits: Option<(usize, usize)>,
    pinned_roots: Option<std::sync::Arc<Vec<PinnedRoot>>>,
}

impl NativeFileBackend {
    pub fn new(workspace: WorkspaceIdentity, policy: SessionPolicy, lock: FileOpLock) -> Self {
        let cwd = workspace
            .roots()
            .first()
            .expect("workspace identity has a root")
            .clone();
        let mut boundary = workspace.roots().to_vec();
        for root in &policy.writable_roots {
            if !boundary.iter().any(|existing| existing == root) {
                boundary.push(root.clone());
            }
        }
        let writable_roots = boundary.iter().skip(1).cloned().collect();
        let session = SessionPolicy {
            policy: policy.policy,
            writable_roots,
            enforce_workspace_boundary: true,
            bash_enforcement: policy.bash_enforcement,
            sandbox_available: policy.sandbox_available,
        };
        let read_guard = ReadPathGuard::from_policy(&session, cwd.clone());
        let write_guard = WritePathGuard::from_policy(&session, cwd);
        Self {
            workspace,
            shell_authorized_workspace: None,
            read_guard,
            write_guard,
            lock,
            disk_edit: false,
            boundary,
            read_limits: None,
            pinned_roots: None,
        }
    }

    /// Binds shell path proof to the host's separate authorized workspace. The
    /// authorized roots must be a prefix of the runtime workspace in the same
    /// namespace. File operations continue to use the original backend scope.
    pub fn with_shell_authorized_workspace(mut self, workspace: WorkspaceIdentity) -> Self {
        self.shell_authorized_workspace = Some(workspace);
        self
    }

    // A host pathname walk cannot serve as evidence for pinned descriptors.
    // The optional read scope narrows walks when the host declared two scopes.
    pub(crate) fn shell_roots(
        &self,
        workspace: &WorkspaceIdentity,
    ) -> Option<(&[PathBuf], Option<&[PathBuf]>)> {
        if self.pinned_roots.is_some() {
            return None;
        }
        match &self.shell_authorized_workspace {
            Some(authorized)
                if authorized == workspace
                    && authorized.namespace() == self.workspace.namespace()
                    && self.workspace.roots().starts_with(authorized.roots()) =>
            {
                Some((&self.boundary, Some(authorized.roots())))
            }
            None if &self.workspace == workspace => Some((&self.boundary, None)),
            _ => None,
        }
    }

    /// Opt-in allocation bounds for private workspace services. Native callers
    /// keep their existing unlimited contract unless they select these limits.
    pub fn with_read_limits(mut self, max_bytes: usize, max_entries: usize) -> Self {
        self.read_limits = Some((max_bytes, max_entries));
        self
    }

    /// Pin trusted directory inodes before publishing a private service.
    /// Initialization follows no symlink components. All subsequent file I/O
    /// uses these same handles; clone/drop share/close them through RAII.
    pub fn with_pinned_roots(mut self) -> Result<Self, Box<BackendError>> {
        let roots = self
            .workspace
            .roots()
            .iter()
            .map(|root| PinnedRoot::open(root).map_err(|err| Box::new(map_read_error(err))))
            .collect::<Result<Vec<_>, _>>()?;
        self.pinned_roots = Some(std::sync::Arc::new(roots));
        Ok(self)
    }

    /// Derive narrower write roots from the same pinned read authority, so
    /// startup cannot bind read and write to different root generations.
    pub fn with_pinned_roots_from(mut self, source: &Self) -> Result<Self, Box<BackendError>> {
        let roots = self
            .workspace
            .roots()
            .iter()
            .map(|path| {
                source
                    .pinned_root(path)?
                    .ok_or_else(|| BackendError::unsupported("source roots are not pinned"))?
                    .descendant(path)
                    .map_err(|err| Box::new(map_read_error(err)))
            })
            .collect::<Result<Vec<_>, Box<BackendError>>>()?;
        self.pinned_roots = Some(std::sync::Arc::new(roots));
        Ok(self)
    }

    fn pinned_root(&self, path: &Path) -> Result<Option<&PinnedRoot>, Box<BackendError>> {
        match &self.pinned_roots {
            Some(roots) => roots
                .iter()
                .find(|root| path.starts_with(root.path()))
                .map(Some)
                .ok_or_else(|| Box::new(BackendError::denied("path is outside pinned roots"))),
            None => Ok(None),
        }
    }

    /// The whole native read/write/binary/directory operation is a disk edit.
    pub fn with_disk_edit(mut self) -> Self {
        self.disk_edit = true;
        self
    }

    fn ensure_active(op: &BackendOperationContext) -> Result<(), Box<BackendError>> {
        if op.cancel.is_cancelled() {
            Err(Box::new(BackendError::cancelled()))
        } else {
            Ok(())
        }
    }

    /// Cancel before the write is issued. This is not an in-flight commit.
    fn ensure_write_not_started(op: &BackendOperationContext) -> Result<(), Box<BackendError>> {
        if op.cancel.is_cancelled() {
            Err(Box::new(BackendError::cancelled_before_start()))
        } else {
            Ok(())
        }
    }

    fn ensure_identity(&self, path: &PathIdentity) -> Result<(), Box<BackendError>> {
        if path.authority != NATIVE_AUTHORITY || path.namespace != self.workspace.namespace() {
            return Err(Box::new(BackendError::denied(
                "path identity is not from this backend",
            )));
        }
        Ok(())
    }

    fn logical(&self, path: &Path) -> Result<PathBuf, Box<BackendError>> {
        let primary = self
            .workspace
            .roots()
            .first()
            .ok_or_else(|| BackendError::denied("workspace has no roots"))?;
        Ok(logical_workspace_path(primary, path))
    }

    fn authorize(
        &self,
        logical: &Path,
        intent: FileIntent,
        op: &BackendOperationContext,
    ) -> Result<(), Box<BackendError>> {
        if !path_within_roots(logical, &self.boundary) {
            return Err(Box::new(BackendError::denied(
                "path is outside workspace roots",
            )));
        }
        match intent {
            FileIntent::Read => {
                if self.read_guard.blocks_read(logical, &op.phase) {
                    return Err(Box::new(BackendError::denied(
                        "read denied by permission policy",
                    )));
                }
            }
            FileIntent::Write => {
                if let Err(reason) = self.write_guard.check(logical) {
                    return Err(Box::new(BackendError::denied(reason)));
                }
            }
        }
        Ok(())
    }

    fn anchor(&self, logical: &Path) -> Result<PathBuf, Box<BackendError>> {
        anchored_workspace_root(logical, &self.boundary)
            .map(Path::to_path_buf)
            .ok_or_else(|| Box::new(BackendError::denied("path is outside workspace roots")))
    }

    fn create_target(&self, path: &PathIdentity) -> Result<(PathBuf, PathBuf), Box<BackendError>> {
        let (root, target) = self
            .write_guard
            .create_target(&path.logical_path, &path.verified)
            .ok_or_else(|| {
                BackendError::denied(
                    "path is outside workspace roots or its resolved entry changed",
                )
            })?;
        self.write_guard
            .check_create(&target)
            .map_err(BackendError::denied)?;
        Ok((root, target))
    }

    fn create_identity(&self, logical: &Path) -> Result<String, Box<BackendError>> {
        self.write_guard
            .check_create(logical)
            .map_err(BackendError::denied)?;
        if let Some(root) = self.pinned_root(logical)? {
            Ok(root.entry_identity(logical).map_err(map_write_error)?)
        } else {
            Ok(crate::paths::native_entry_identity(
                &crate::paths::canonical_directory_entry(logical).map_err(map_write_error)?,
            ))
        }
    }

    fn verified_identity(
        &self,
        logical: &Path,
        phase: &crate::ReadGuardPhase,
    ) -> Result<String, Box<BackendError>> {
        if let Some(root) = self.pinned_root(logical)? {
            return root
                .verify(logical, !self.read_guard.blocks_read(logical, phase))
                .map_err(|err| Box::new(map_read_error(err)));
        }
        let verified = canonicalize_nearest_existing(logical).map_err(map_read_error)?;
        if !path_within_roots(&verified, &self.boundary) {
            return Err(Box::new(BackendError::denied(
                "path is outside workspace roots",
            )));
        }
        Ok(verified.to_string_lossy().into_owned())
    }

    fn read_bytes(&self, logical: &Path) -> Result<Vec<u8>, Box<BackendError>> {
        let root = self.anchor(logical)?;
        let file = if let Some(root) = self.pinned_root(logical)? {
            root.open_read(logical, true)
        } else {
            open_regular_nofollow(&root, logical)
        }
        .map_err(map_read_error)?;
        let max_bytes = self
            .read_limits
            .map_or(DEFAULT_MAX_FILE_READ_BYTES, |(max, _)| max);
        let limit_err = || {
            if self.read_limits.is_some() {
                BackendError::unsupported("native read content limit exceeded")
            } else {
                BackendError::io(format!(
                    "file exceeds maximum read size ({max_bytes} bytes)"
                ))
            }
        };
        if file.metadata().map_err(map_read_error)?.len() > max_bytes as u64 {
            return Err(Box::new(limit_err()));
        }
        let probe = max_bytes
            .checked_add(1)
            .and_then(|value| u64::try_from(value).ok())
            .ok_or_else(|| BackendError::unsupported("invalid native read limit"))?;
        let mut buf = Vec::new();
        file.take(probe)
            .read_to_end(&mut buf)
            .map_err(map_read_error)?;
        if buf.len() > max_bytes {
            return Err(Box::new(limit_err()));
        }
        Ok(buf)
    }

    fn read_snapshot(&self, logical: &Path) -> Result<TextSnapshot, Box<BackendError>> {
        match self.read_bytes(logical) {
            Ok(bytes) => {
                let text = String::from_utf8(bytes).map_err(|err| {
                    BackendError::unsupported(format!("file is not utf-8: {err}"))
                })?;
                Ok(TextSnapshot::Present {
                    revision: TextRevision {
                        token: revision_token(text.as_bytes()),
                    },
                    text,
                })
            }
            Err(err) if err.kind() == BackendErrorKind::NotFound => Ok(TextSnapshot::Missing),
            Err(err) => Err(err),
        }
    }
}

#[async_trait]
impl FileBackend for NativeFileBackend {
    fn supports_conditional_create(&self) -> bool {
        true
    }

    fn matches_approved_create(&self, resolved: &PathIdentity, approved: &Path) -> bool {
        match self.pinned_root(approved) {
            Ok(Some(root)) => {
                // Pinned writes use the retained inode and the exact logical suffix.
                resolved.logical_path == approved
                    && root
                        .entry_identity(approved)
                        .is_ok_and(|key| key == resolved.verified)
            }
            Ok(None) => resolved.verified == crate::paths::native_entry_identity(approved),
            Err(_) => false,
        }
    }

    async fn resolve_for_create(
        &self,
        path: &Path,
        op: &BackendOperationContext,
    ) -> BackendResult<PathIdentity> {
        Self::ensure_active(op)?;
        let logical_path = self.logical(path)?;
        #[cfg(test)]
        let _ = tests::CREATE_STAGE.try_with(|hook| hook(tests::CreateStage::Resolving));
        let verified = self.create_identity(&logical_path)?;
        #[cfg(test)]
        let _ = tests::CREATE_STAGE.try_with(|hook| hook(tests::CreateStage::Resolved));
        Ok(PathIdentity {
            authority: NATIVE_AUTHORITY.into(),
            namespace: self.workspace.namespace().into(),
            logical_path,
            verified,
        })
    }

    async fn is_absent_for_write(
        &self,
        path: &PathIdentity,
        op: &BackendOperationContext,
    ) -> BackendResult<bool> {
        Self::ensure_active(op)?;
        self.ensure_identity(path)?;
        self.write_guard
            .check_create(&path.logical_path)
            .map_err(BackendError::denied)?;
        match self.pinned_root(&path.logical_path)? {
            Some(root) => root.is_absent(&path.logical_path),
            None => {
                let (root, target) = self.create_target(path)?;
                crate::anchored::absent_nofollow(&root, &target)
            }
        }
        .map_err(map_write_error)
    }

    fn disk_edit(&self) -> bool {
        self.disk_edit
    }

    async fn resolve(
        &self,
        path: &Path,
        intent: FileIntent,
        op: &BackendOperationContext,
    ) -> BackendResult<PathIdentity> {
        Self::ensure_active(op)?;
        let logical = self.logical(path)?;
        self.authorize(&logical, intent, op)?;
        let verified = self.verified_identity(&logical, &op.phase)?;
        Ok(PathIdentity {
            authority: NATIVE_AUTHORITY.to_string(),
            namespace: self.workspace.namespace().to_string(),
            logical_path: logical,
            verified,
        })
    }

    async fn read_text(
        &self,
        path: &PathIdentity,
        op: &BackendOperationContext,
    ) -> BackendResult<TextSnapshot> {
        Self::ensure_active(op)?;
        self.ensure_identity(path)?;
        self.authorize(&path.logical_path, FileIntent::Read, op)?;
        let this = self.clone();
        let logical = path.logical_path.clone();
        let cancel = op.cancel.clone();
        tokio::task::spawn_blocking(move || -> Result<_, Box<BackendError>> {
            if cancel.is_cancelled() {
                return Err(BackendError::cancelled().into());
            }
            this.read_snapshot(&logical)
        })
        .await
        .map_err(|err| BackendError::io(format!("blocking read task failed: {err}")))?
        .map_err(BackendError::from)
    }

    async fn read_binary(
        &self,
        path: &PathIdentity,
        op: &BackendOperationContext,
    ) -> BackendResult<Vec<u8>> {
        Self::ensure_active(op)?;
        self.ensure_identity(path)?;
        self.authorize(&path.logical_path, FileIntent::Read, op)?;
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

    async fn read_image(
        &self,
        path: &PathIdentity,
        op: &BackendOperationContext,
    ) -> BackendResult<Option<Vec<u8>>> {
        Self::ensure_active(op)?;
        self.ensure_identity(path)?;
        self.authorize(&path.logical_path, FileIntent::Read, op)?;
        let this = self.clone();
        let logical = path.logical_path.clone();
        let cancel = op.cancel.clone();
        tokio::task::spawn_blocking(move || -> Result<_, Box<BackendError>> {
            if cancel.is_cancelled() {
                return Err(BackendError::cancelled().into());
            }
            let root = this.anchor(&logical)?;
            let mut file = if let Some(root) = this.pinned_root(&logical)? {
                root.open_read(&logical, true)
            } else {
                open_regular_nofollow(&root, &logical)
            }
            .map_err(map_read_error)?;
            let mut prefix = [0_u8; 12];
            let mut count = 0;
            while count < prefix.len() {
                match file.read(&mut prefix[count..]) {
                    Ok(0) => break,
                    Ok(n) => count += n,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(map_read_error(error).into()),
                }
            }
            if !super::is_image_signature(&prefix[..count]) {
                return Ok(None);
            }
            let cap = this
                .read_limits
                .map_or(protocol::MAX_RAW_IMAGE_BYTES + 1, |(max, _)| {
                    max.saturating_add(1).min(protocol::MAX_RAW_IMAGE_BYTES + 1)
                });
            let mut bytes = prefix[..count.min(cap)].to_vec();
            file.take(cap.saturating_sub(bytes.len()) as u64)
                .read_to_end(&mut bytes)
                .map_err(map_read_error)?;
            if this.read_limits.is_some_and(|(max, _)| bytes.len() > max) {
                return Err(Box::new(BackendError::unsupported(
                    "native read content limit exceeded",
                )));
            }
            Ok(Some(bytes))
        })
        .await
        .map_err(|err| BackendError::io(format!("blocking image read task failed: {err}")))?
        .map_err(BackendError::from)
    }

    async fn list_dir(
        &self,
        path: &PathIdentity,
        op: &BackendOperationContext,
    ) -> BackendResult<Vec<DirectoryEntry>> {
        Self::ensure_active(op)?;
        self.ensure_identity(path)?;
        self.authorize(&path.logical_path, FileIntent::Read, op)?;
        let this = self.clone();
        let logical = path.logical_path.clone();
        let phase = op.phase.clone();
        let cancel = op.cancel.clone();
        tokio::task::spawn_blocking(move || -> Result<_, Box<BackendError>> {
            if cancel.is_cancelled() {
                return Err(BackendError::cancelled().into());
            }
            let root = this.anchor(&logical)?;
            let entries = if let Some(root) = this.pinned_root(&logical)? {
                root.list(&logical, this.read_limits.map(|(_, entries)| entries))
            } else {
                match this.read_limits {
                    Some((_, max_entries)) => {
                        read_dir_nofollow_limited(&root, &logical, max_entries)
                    }
                    None => read_dir_nofollow(&root, &logical),
                }
            }
            .map_err(map_read_error)?;
            let mut listed = Vec::with_capacity(entries.len());
            for entry in entries {
                let kind = match entry.kind {
                    AnchoredDirKind::File => DirectoryEntryKind::File,
                    AnchoredDirKind::Directory => DirectoryEntryKind::Directory,
                    AnchoredDirKind::Symlink => DirectoryEntryKind::Symlink,
                    AnchoredDirKind::Other => continue,
                };
                let child = logical.join(entry.name);
                if this.read_guard.blocks_read(&child, &phase) {
                    continue;
                }
                listed.push(DirectoryEntry { path: child, kind });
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
    ) -> BackendResult<WriteReceipt> {
        Self::ensure_write_not_started(op)?;
        self.ensure_identity(path)?;
        let create_only = precondition == WritePrecondition::CreateIfAbsent;
        let lock_key = if create_only {
            #[cfg(test)]
            let _ = tests::CREATE_STAGE.try_with(|hook| hook(tests::CreateStage::Writing(path)));
            let key = self.create_identity(&path.logical_path)?;
            if key != path.verified {
                return Err(BackendError::conflict(
                    "resolved entry changed before creation",
                ));
            }
            // Lock paths retain the same representation as existing-file operations.
            if self.pinned_root(&path.logical_path)?.is_some() {
                key
            } else {
                let entry = crate::paths::canonical_directory_entry(&path.logical_path)
                    .map_err(map_write_error)?;
                if crate::paths::native_entry_identity(&entry) != path.verified {
                    return Err(BackendError::conflict(
                        "resolved entry changed before creation",
                    ));
                }
                entry.to_string_lossy().into_owned()
            }
        } else {
            self.authorize(&path.logical_path, FileIntent::Write, op)?;
            self.verified_identity(&path.logical_path, &op.phase)?
        };
        if matches!(precondition, WritePrecondition::AtomicRevision(_)) {
            return Err(BackendError::unsupported(
                "native file backend has no atomic compare-and-swap",
            ));
        }
        let operation_id = uuid::Uuid::now_v7().to_string();
        let _guard = self.lock.wait_for_path(&lock_key).await;
        Self::ensure_write_not_started(op)?;
        if let WritePrecondition::CheckRevision(expected) = &precondition {
            match self.read_snapshot(&path.logical_path)? {
                TextSnapshot::Present { revision, .. } if revision.token == expected.token => {}
                TextSnapshot::Present { .. } | TextSnapshot::Missing => {
                    return Err(BackendError::conflict(
                        "revision changed on disk; re-read with read_file and revise the change before retrying",
                    ));
                }
            }
        }
        let written = match self.pinned_root(&path.logical_path)? {
            Some(pinned) => pinned.write(&path.logical_path, text.as_bytes(), create_only),
            None if create_only => {
                let (root, target) = self.create_target(path)?;
                write_nofollow_anchored(&root, &target, text.as_bytes(), true)
            }
            None => write_nofollow_anchored(
                &self.anchor(&path.logical_path)?,
                &path.logical_path,
                text.as_bytes(),
                false,
            ),
        };
        match written {
            AnchoredWrite::Committed => {}
            AnchoredWrite::Failed(err) => return Err(map_write_error(err)),
            AnchoredWrite::Unconfirmed(err) => {
                return Err(BackendError::commit_unknown(
                    operation_id,
                    op.owner.clone(),
                    err.to_string(),
                ));
            }
        }
        let after = if self.read_guard.blocks_read(&path.logical_path, &op.phase) {
            None
        } else {
            self.read_snapshot(&path.logical_path).ok()
        };
        Ok(WriteReceipt {
            after_invalid: false,
            operation_id,
            after,
            guarantee: if create_only {
                WriteGuarantee::Atomic
            } else {
                WriteGuarantee::BestEffort
            },
        })
    }
}

fn revision_token(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}:{}", bytes.len())
}

fn map_read_error(err: io::Error) -> BackendError {
    match err.kind() {
        io::ErrorKind::NotFound => BackendError::not_found(err.to_string()),
        io::ErrorKind::PermissionDenied => BackendError::denied(err.to_string()),
        _ if crate::anchored::is_unsupported_file_read(&err) => {
            BackendError::unsupported(err.to_string())
        }
        _ => BackendError::io(err.to_string()),
    }
}

fn map_write_error(err: io::Error) -> BackendError {
    match err.kind() {
        io::ErrorKind::NotFound => BackendError::not_found(err.to_string()),
        io::ErrorKind::PermissionDenied => BackendError::denied(err.to_string()),
        io::ErrorKind::AlreadyExists => BackendError::conflict("file already exists"),
        io::ErrorKind::Unsupported => BackendError::unsupported(err.to_string()),
        _ => BackendError::io(err.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use tokio_util::sync::CancellationToken;

    use super::super::{
        BackendErrorKind, BackendOperationContext, FileIntent, WriteGuarantee, WritePrecondition,
    };
    use super::*;
    use crate::rules::{ReadGuardPhase, SessionPolicy};
    use crate::FileOpLock;
    use protocol::{ExecutionOwner, WorkspaceIdentity};

    fn operation() -> BackendOperationContext {
        BackendOperationContext {
            owner: ExecutionOwner {
                session_id: "session-1".into(),
                executor_id: None,
                turn_id: None,
            },
            cancel: CancellationToken::new(),
            phase: ReadGuardPhase::Preview,
        }
    }

    fn backend(cwd: &Path) -> NativeFileBackend {
        let extra = cwd.join("extra-root");
        fs::create_dir_all(&extra).unwrap();
        let workspace =
            WorkspaceIdentity::new("shared".into(), cwd.to_path_buf(), vec![extra]).unwrap();
        NativeFileBackend::new(workspace, SessionPolicy::default(), FileOpLock::new())
    }

    #[tokio::test]
    async fn pinned_native_alias_reservations_follow_the_retained_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("workspace");
        fs::create_dir_all(root.join("Src")).unwrap();
        let file = root.join("Src/Foo.rs");
        let alias = root.join("src/foo.rs");
        fs::write(&file, "old").unwrap();
        if !alias.try_exists().unwrap() {
            return;
        }
        let native = backend(&root).with_pinned_roots().unwrap();
        fs::rename(&root, root.with_file_name("moved")).unwrap();
        fs::create_dir(&root).unwrap();
        let first = native
            .verified_identity(&file, &ReadGuardPhase::Preview)
            .unwrap();
        let second = native
            .verified_identity(&alias, &ReadGuardPhase::Preview)
            .unwrap();
        let held = native.lock.reserve_write_path(&first).wait().await;
        let waiting = native.lock.reserve_write_path(&second);
        assert!(!waiting.is_ready());
        drop(held);
        waiting.wait().await;
    }

    #[tokio::test]
    async fn protected_native_fallback_never_opens_target_for_post_write_read() {
        use crate::implementations::write_file::{WriteFileArgs, WriteFileTool};
        use crate::{
            FileReadPathMode, FileReadState, PermissionPolicy, PermissionRule, RuleAction,
            RuleTool, Tool, ToolContext,
        };
        let mut confidential = Vec::new();
        for (action, existing) in [
            (RuleAction::Deny, false),
            (RuleAction::Deny, true),
            (RuleAction::Ask, false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let file = root.join("note");
            if existing {
                fs::write(&file, [0xff]).unwrap();
            }
            let session = SessionPolicy {
                policy: PermissionPolicy::compile(&[PermissionRule {
                    action,
                    tool: RuleTool::Read,
                    pattern: Some("note".into()),
                }])
                .unwrap(),
                ..SessionPolicy::default()
            };
            let ctx = ToolContext::new(root.clone(), CancellationToken::new())
                .with_files(std::sync::Arc::new(backend(&root)))
                .with_guards(
                    Some(ReadPathGuard::from_policy(&session, root.clone())),
                    Some(WritePathGuard::from_policy(&session, root)),
                )
                .with_file_reads(FileReadPathMode::Native, FileReadState::default());
            let opened = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            crate::anchored::fault::set_before_open_for(file.clone(), {
                let opened = opened.clone();
                move || opened.store(true, std::sync::atomic::Ordering::SeqCst)
            });
            let result = WriteFileTool
                .run(
                    &ctx,
                    WriteFileArgs {
                        file_path: "note".into(),
                        content: "mine".into(),
                    },
                )
                .await;
            assert!(result.ok, "{result:?}");
            assert!(
                !opened.load(std::sync::atomic::Ordering::SeqCst),
                "protected bytes were opened"
            );
            crate::anchored::fault::take_before_open(&file);
            assert_eq!(fs::read_to_string(&file).unwrap(), "mine");
            if action == RuleAction::Deny {
                confidential.push(result.display);
            }
        }
        assert_eq!(confidential[0], confidential[1]);
    }

    #[tokio::test]
    async fn confidential_write_stays_write_only_after_observer_removes_protected_alias() {
        use crate::implementations::write_file::{WriteFileArgs, WriteFileTool};
        use crate::{
            FileChangeObserver, FileChangeToken, FileReadPathMode, FileReadState, PermissionPolicy,
            PermissionRule, RuleAction, RuleTool, Tool, ToolContext,
        };
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };

        struct RemoveAlias;
        #[async_trait]
        impl FileChangeObserver for RemoveAlias {
            async fn before_write(
                &self,
                ctx: &ToolContext,
                path: &Path,
            ) -> Option<FileChangeToken> {
                let guard = ctx.read_guard.as_ref().unwrap();
                assert!(guard.blocks_read(path, &ctx.read_phase));
                fs::remove_file(path).unwrap();
                assert!(!guard.blocks_read(path, &ctx.read_phase));
                None
            }
            async fn after_write(&self, _: &ToolContext, _: FileChangeToken, _: bool) {}
        }

        for tracked in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let protected = root.join("secret");
            let alias = root.join("alias");
            fs::write(&protected, "protected").unwrap();
            std::os::unix::fs::symlink(&protected, &alias).unwrap();
            let session = SessionPolicy {
                policy: PermissionPolicy::compile(&[PermissionRule {
                    action: RuleAction::Deny,
                    tool: RuleTool::Read,
                    pattern: Some("secret".into()),
                }])
                .unwrap(),
                ..SessionPolicy::default()
            };
            let mut ctx = ToolContext::new(root.clone(), CancellationToken::new())
                .with_files(Arc::new(backend(&root)))
                .with_guards(Some(ReadPathGuard::from_policy(&session, root)), None)
                .with_changes(Arc::new(RemoveAlias));
            if tracked {
                ctx = ctx.with_file_reads(FileReadPathMode::Native, FileReadState::default());
            }
            let opened = Arc::new(AtomicBool::new(false));
            crate::anchored::fault::set_before_open_for(alias.clone(), {
                let opened = opened.clone();
                move || opened.store(true, Ordering::SeqCst)
            });
            let result = WriteFileTool
                .run(
                    &ctx,
                    WriteFileArgs {
                        file_path: "alias".into(),
                        content: "mine".into(),
                    },
                )
                .await;
            assert!(result.ok, "{result:?}");
            assert!(
                !opened.load(Ordering::SeqCst),
                "blind commit read after the alias changed"
            );
            crate::anchored::fault::take_before_open(&alias);
            assert_eq!(fs::read_to_string(&protected).unwrap(), "protected");
            assert_eq!(fs::read_to_string(&alias).unwrap(), "mine");
            assert!(
                matches!(result.display, Some(crate::ToolDisplayData::Edit(edit)) if edit.prior_existence_unknown)
            );
        }
    }

    #[tokio::test]
    async fn conditional_create_accepts_configured_root_alias_and_preserves_descendant_entries() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().canonicalize().unwrap();
        let cwd = parent.join("workspace");
        let writable = parent.join("real/extra");
        let alias = parent.join("alias");
        fs::create_dir(&cwd).unwrap();
        fs::create_dir_all(&writable).unwrap();
        std::os::unix::fs::symlink(writable.parent().unwrap(), &alias).unwrap();
        let session = SessionPolicy {
            writable_roots: vec![writable.clone()],
            enforce_workspace_boundary: true,
            ..SessionPolicy::default()
        };
        let workspace = WorkspaceIdentity::new("native".into(), cwd.clone(), vec![]).unwrap();
        let native = NativeFileBackend::new(workspace, session.clone(), FileOpLock::new());
        let local = crate::ToolContext::new(cwd.clone(), CancellationToken::new()).with_guards(
            None,
            Some(WritePathGuard::from_policy(&session, cwd.clone())),
        );
        let native = crate::ToolContext::new(cwd, CancellationToken::new())
            .with_files(std::sync::Arc::new(native));
        for (name, ctx) in [("native", native), ("local", local)] {
            let logical = alias.join("extra").join(name);
            let file = logical.join("note");
            assert!(ctx.is_absent_for_write(&file).await.unwrap());
            ctx.commit_text(&file, "original", WritePrecondition::CreateIfAbsent)
                .await
                .unwrap();
            assert!(!ctx.is_absent_for_write(&file).await.unwrap());
            let error = ctx
                .commit_text(&file, "replacement", WritePrecondition::CreateIfAbsent)
                .await
                .unwrap_err();
            assert_eq!(error.kind(), BackendErrorKind::Conflict);
            assert_eq!(
                fs::read_to_string(writable.join(name).join("note")).unwrap(),
                "original"
            );

            // A link back to the writable root still lies below the approved prefix.
            std::os::unix::fs::symlink(&writable, logical.join("redirect")).unwrap();
            let redirected = logical.join("redirect/unexpected");
            assert!(ctx.is_absent_for_write(&redirected).await.is_err());
            assert!(ctx
                .commit_text(&redirected, "changed", WritePrecondition::CreateIfAbsent)
                .await
                .is_err());
            assert!(!writable.join("unexpected").exists());
        }
    }

    pub(super) enum CreateStage<'a> {
        Resolving,
        Resolved,
        Writing(&'a PathIdentity),
    }

    tokio::task_local! {
        pub(super) static CREATE_STAGE: Box<dyn Fn(CreateStage<'_>) + Send + Sync>;
    }

    #[tokio::test]
    async fn conditional_create_rejects_transient_native_resolution_before_write() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().canonicalize().unwrap();
        let cwd = parent.join("workspace");
        let first = parent.join("first");
        let second = parent.join("second");
        for root in [&cwd, &first, &second] {
            fs::create_dir(root).unwrap();
        }
        let alias = parent.join("alias");
        std::os::unix::fs::symlink(&first, &alias).unwrap();
        let logical = alias.join("note");
        let policy = SessionPolicy {
            writable_roots: vec![first.clone(), second.clone()],
            enforce_workspace_boundary: true,
            ..SessionPolicy::default()
        };
        let guard = WritePathGuard::from_policy(&policy, cwd.clone());
        let approved = guard.target_identity(&logical).unwrap();
        let workspace = WorkspaceIdentity::new("native".into(), cwd.clone(), vec![]).unwrap();
        let native = NativeFileBackend::new(workspace, policy, FileOpLock::new());
        let ctx = crate::ToolContext::new(cwd, CancellationToken::new())
            .with_files(std::sync::Arc::new(native))
            .with_guards(None, Some(guard.with_approved_target(approved)));

        let hook = move |stage: CreateStage<'_>| {
            let target = match stage {
                CreateStage::Resolving => parent.join("second"),
                CreateStage::Resolved => parent.join("first"),
                CreateStage::Writing(path) => {
                    panic!(
                        "unapproved entry reached native write_text: {}",
                        path.verified
                    )
                }
            };
            fs::remove_file(&alias).unwrap();
            std::os::unix::fs::symlink(target, &alias).unwrap();
        };
        let result = CREATE_STAGE
            .scope(
                Box::new(hook),
                ctx.commit_text(&logical, "new", WritePrecondition::CreateIfAbsent),
            )
            .await;

        assert_eq!(result.unwrap_err().kind(), BackendErrorKind::Denied);
        assert!(!first.join("note").exists());
        assert!(!second.join("note").exists());
    }

    #[tokio::test]
    async fn conditional_create_with_approval_uses_retained_pinned_root() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().canonicalize().unwrap();
        let root = parent.join("workspace");
        let retained = parent.join("retained");
        fs::create_dir(&root).unwrap();
        let native = backend(&root).with_pinned_roots().unwrap();
        let path = root.join("note");
        let guard = WritePathGuard::from_policy(&SessionPolicy::default(), root.clone());
        let approved = guard.target_identity(&path).unwrap();
        let ctx = crate::ToolContext::new(root.clone(), CancellationToken::new())
            .with_files(std::sync::Arc::new(native))
            .with_guards(None, Some(guard.with_approved_target(approved)));

        fs::rename(&root, &retained).unwrap();
        fs::create_dir(&root).unwrap();
        ctx.commit_text(&path, "pinned", WritePrecondition::CreateIfAbsent)
            .await
            .unwrap();
        assert_eq!(fs::read(retained.join("note")).unwrap(), b"pinned");
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn conditional_create_traverses_search_only_ancestor() {
        struct RestorePermissions(PathBuf, fs::Permissions);
        impl Drop for RestorePermissions {
            fn drop(&mut self) {
                let _ = fs::set_permissions(&self.0, self.1.clone());
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let ancestor = dir.path().canonicalize().unwrap().join("search-only");
        let root = ancestor.join("writable-root");
        fs::create_dir_all(&root).unwrap();
        let native = backend(&root);
        let _restore = RestorePermissions(
            ancestor.clone(),
            fs::metadata(&ancestor).unwrap().permissions(),
        );
        fs::set_permissions(&ancestor, fs::Permissions::from_mode(0o111)).unwrap();
        let local = crate::ToolContext::new(root.clone(), CancellationToken::new());
        let native = local.clone().with_files(std::sync::Arc::new(native));

        for (name, ctx) in [("native", native), ("local", local)] {
            let path = root.join(name);
            assert!(ctx.is_absent_for_write(&path).await.unwrap());
            ctx.commit_text(&path, "new", WritePrecondition::CreateIfAbsent)
                .await
                .unwrap();
            assert!(!ctx.is_absent_for_write(&path).await.unwrap());
            assert_eq!(fs::read(&path).unwrap(), b"new");
        }
    }

    #[tokio::test]
    async fn conditional_create_rejects_root_or_ancestor_replaced_before_open() {
        for ancestor in [false, true] {
            for local in [false, true] {
                for probe in [false, true] {
                    let dir = tempfile::tempdir().unwrap();
                    let parent = dir.path().canonicalize().unwrap();
                    let root = parent.join("approved/root");
                    let outside = parent.join("outside");
                    fs::create_dir_all(&root).unwrap();
                    fs::create_dir_all(outside.join("root")).unwrap();
                    let native = backend(&root);
                    let backend: std::sync::Arc<dyn FileBackend> = if local {
                        crate::ToolContext::new(root.clone(), CancellationToken::new())
                            .file_backend()
                    } else {
                        std::sync::Arc::new(native)
                    };
                    let path = root.join("note");
                    let op = operation();
                    let identity = backend.resolve_for_create(&path, &op).await.unwrap();
                    crate::anchored::fault::set_before_open_for(root.clone(), {
                        let replaced = if ancestor {
                            root.parent().unwrap().to_path_buf()
                        } else {
                            root.clone()
                        };
                        let outside = outside.clone();
                        move || {
                            fs::rename(&replaced, replaced.with_extension("saved")).unwrap();
                            std::os::unix::fs::symlink(&outside, &replaced).unwrap();
                        }
                    });
                    let result = if probe {
                        backend
                            .is_absent_for_write(&identity, &op)
                            .await
                            .map(|_| ())
                    } else {
                        backend
                            .write_text(&identity, "new", WritePrecondition::CreateIfAbsent, &op)
                            .await
                            .map(|_| ())
                    };
                    // Remove an unused hook on the pre-fix path before dropping the fixture.
                    crate::anchored::fault::take_before_open(&root);
                    assert!(
                        result.is_err(),
                        "ancestor={ancestor}, local={local}, probe={probe}: {result:?}"
                    );
                    assert!(!outside.join("note").exists());
                    assert!(!outside.join("root/note").exists());
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn conditional_create_supports_non_utf8_roots() {
        use std::os::unix::ffi::OsStringExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir
            .path()
            .join(std::ffi::OsString::from_vec(b"root-\xff".to_vec()));
        fs::create_dir(&root).unwrap();
        let native = backend(&root);
        let local = crate::ToolContext::new(root.clone(), CancellationToken::new()).file_backend();
        for (name, backend) in [
            (
                "native",
                std::sync::Arc::new(native) as std::sync::Arc<dyn FileBackend>,
            ),
            ("local", local),
        ] {
            let op = operation();
            let path = root.join(name);
            let identity = backend.resolve_for_create(&path, &op).await.unwrap();
            assert!(backend.is_absent_for_write(&identity, &op).await.unwrap());
            backend
                .write_text(&identity, "new", WritePrecondition::CreateIfAbsent, &op)
                .await
                .unwrap();
            assert_eq!(fs::read_to_string(path).unwrap(), "new");
        }
    }

    #[tokio::test]
    async fn conditional_create_keeps_resolved_entry_when_root_alias_changes() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().canonicalize().unwrap();
        let cwd = parent.join("workspace");
        let first = parent.join("first");
        let second = parent.join("second");
        for root in [&cwd, &first, &second] {
            fs::create_dir(root).unwrap();
        }
        let session = SessionPolicy {
            writable_roots: vec![first.clone(), second.clone()],
            enforce_workspace_boundary: true,
            ..SessionPolicy::default()
        };
        let workspace = WorkspaceIdentity::new("native".into(), cwd.clone(), vec![]).unwrap();
        let lock = FileOpLock::new();
        let native = NativeFileBackend::new(workspace, session.clone(), lock.clone());
        let local = crate::ToolContext::new(cwd.clone(), CancellationToken::new())
            .with_guards(None, Some(WritePathGuard::from_policy(&session, cwd)))
            .file_backend();
        let op = operation();
        let alias = parent.join("alias");
        let path = alias.join("note");
        for (backend, queued) in [
            (
                std::sync::Arc::new(native) as std::sync::Arc<dyn FileBackend>,
                true,
            ),
            (local, false),
        ] {
            std::os::unix::fs::symlink(&first, &alias).unwrap();
            let resolved = backend.resolve_for_create(&path, &op).await.unwrap();
            let mut write =
                backend.write_text(&resolved, "new", WritePrecondition::CreateIfAbsent, &op);
            let reservation = lock.reserve_write_path(&resolved.verified);
            if queued {
                tokio::select! {
                    biased;
                    result = &mut write => panic!("write finished before its lock was released: {result:?}"),
                    () = std::future::ready(()) => {}
                }
            }
            fs::remove_file(&alias).unwrap();
            std::os::unix::fs::symlink(&second, &alias).unwrap();
            drop(reservation);
            let result = write.await;
            assert!(
                !second.join("note").exists(),
                "creation moved to a different entry: {result:?}"
            );
            assert!(backend.is_absent_for_write(&resolved, &op).await.is_err());
            fs::remove_file(&alias).unwrap();
        }
    }

    #[tokio::test]
    async fn conditional_create_raced_symlink_before_backend_resolve_is_occupied() {
        for pinned in [false, true] {
            for leaf in ["inside", "dangling", "outside"] {
                let dir = tempfile::tempdir().unwrap();
                let outside = tempfile::tempdir().unwrap();
                let root = dir.path().canonicalize().unwrap();
                let file = root.join("new");
                let backend = backend(&root);
                let backend = if pinned {
                    backend.with_pinned_roots().unwrap()
                } else {
                    backend
                };
                let ctx = crate::ToolContext::new(root.clone(), CancellationToken::new())
                    .with_files(std::sync::Arc::new(backend));
                assert!(ctx.is_absent_for_write(&file).await.unwrap());
                let referent = if leaf == "outside" {
                    outside.path().join("target")
                } else {
                    root.join("target")
                };
                if leaf != "dangling" {
                    fs::write(&referent, "preserve").unwrap();
                }
                std::os::unix::fs::symlink(&referent, &file).unwrap();
                assert!(!ctx
                    .is_absent_for_write(&file)
                    .await
                    .expect("every occupied entry is present"));
                let error = ctx
                    .commit_text(&file, "mine", WritePrecondition::CreateIfAbsent)
                    .await
                    .unwrap_err();
                assert_eq!(error.kind(), BackendErrorKind::Conflict);
                assert_eq!(fs::read_link(file).unwrap(), referent);
                if leaf == "dangling" {
                    assert!(!referent.exists());
                } else {
                    assert_eq!(fs::read_to_string(&referent).unwrap(), "preserve");
                }
            }
        }
    }

    #[tokio::test]
    async fn conditional_create_native_conflicts_on_file_or_symlink_at_publication() {
        for symlink in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let file = root.join("new");
            let other = root.join("other");
            fs::write(&other, "concurrent").unwrap();
            let backend = backend(&root).with_pinned_roots().unwrap();
            let op = operation();
            let identity = backend
                .resolve(&file, FileIntent::Write, &op)
                .await
                .unwrap();
            assert!(backend.is_absent_for_write(&identity, &op).await.unwrap());
            crate::anchored::fault::set_before_open_for(file.clone(), {
                let file = file.clone();
                let other = other.clone();
                move || {
                    if symlink {
                        std::os::unix::fs::symlink(other, file).unwrap();
                    } else {
                        fs::write(file, "concurrent").unwrap();
                    }
                }
            });
            let error = backend
                .write_text(&identity, "mine", WritePrecondition::CreateIfAbsent, &op)
                .await
                .unwrap_err();
            assert_eq!(error.kind(), BackendErrorKind::Conflict);
            assert_eq!(fs::read_to_string(&file).unwrap(), "concurrent");
            assert_eq!(fs::read_to_string(other).unwrap(), "concurrent");
            assert_eq!(file.is_symlink(), symlink);
            assert!(!fs::read_dir(root).unwrap().any(|entry| entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".tandrio-tmp-")));
        }
    }

    #[tokio::test]
    async fn native_text_snapshot_rejects_unreadable_file_types() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let target = cwd.join("target");
        let regular = cwd.join("regular");
        fs::write(&regular, "file contents").unwrap();
        let backend = backend(&cwd);
        let op = operation();

        fs::create_dir(&target).unwrap();
        let identity = backend
            .resolve(&target, FileIntent::Read, &op)
            .await
            .unwrap();
        let directory = backend.read_text(&identity, &op).await.unwrap_err();
        assert_eq!(directory.kind(), BackendErrorKind::Unsupported);

        fs::remove_dir(&target).unwrap();
        std::os::unix::fs::symlink(&regular, &target).unwrap();
        let identity = backend
            .resolve(&target, FileIntent::Read, &op)
            .await
            .unwrap();
        let symlink = backend.read_text(&identity, &op).await.unwrap_err();
        assert_eq!(symlink.kind(), BackendErrorKind::Unsupported);
    }

    #[tokio::test]
    async fn bounded_read_rechecks_growth_and_special_file_swap_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("grow");
        fs::write(&path, b"a").unwrap();
        let backend = backend(dir.path()).with_read_limits(8, 16);
        let op = operation();
        let identity = backend.resolve(&path, FileIntent::Read, &op).await.unwrap();
        crate::anchored::fault::set_before_open_for(path.clone(), {
            let path = path.clone();
            move || fs::write(path, vec![b'x'; 9]).unwrap()
        });
        assert!(
            backend.read_text(&identity, &op).await.is_err(),
            "growth after resolve escaped limit"
        );
        crate::anchored::fault::set_before_open_for(path.clone(), {
            let path = path.clone();
            move || {
                fs::remove_file(&path).unwrap();
                assert!(std::process::Command::new("mkfifo")
                    .arg(path)
                    .status()
                    .unwrap()
                    .success());
            }
        });
        assert!(
            backend.read_binary(&identity, &op).await.is_err(),
            "special file swap must fail without waiting for a writer"
        );
    }

    #[tokio::test]
    async fn service_root_swap_between_validation_and_open_never_reads_decoy() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().canonicalize().unwrap();
        let root = parent.join("trusted");
        let outside = parent.join("outside");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(root.join("note"), "authorized-original").unwrap();
        fs::write(outside.join("note"), "outside-decoy").unwrap();
        let workspace = WorkspaceIdentity::new("service".into(), root.clone(), vec![]).unwrap();
        let backend =
            NativeFileBackend::new(workspace, SessionPolicy::default(), FileOpLock::new())
                .with_read_limits(1024, 16)
                .with_pinned_roots()
                .unwrap();
        let op = operation();
        let identity = backend
            .resolve(&root.join("note"), FileIntent::Read, &op)
            .await
            .unwrap();
        crate::anchored::fault::set_before_open_for(root.join("note"), {
            let root = root.clone();
            let outside = outside.clone();
            let old = parent.join("original");
            move || {
                fs::rename(&root, old).unwrap();
                std::os::unix::fs::symlink(outside, root).unwrap();
            }
        });
        let result = backend.read_text(&identity, &op).await;
        assert!(
            matches!(result, Ok(TextSnapshot::Present { text, .. }) if text == "authorized-original"),
            "root substitution crossed the trusted authority"
        );
    }

    #[tokio::test]
    async fn pinned_write_survives_ancestor_swap_without_touching_outside_decoy() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().canonicalize().unwrap();
        let ancestor = parent.join("ancestor");
        let root = ancestor.join("root");
        let outside = parent.join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(outside.join("root")).unwrap();
        fs::write(root.join("note"), "authorized").unwrap();
        fs::write(outside.join("root/note"), "outside-decoy").unwrap();
        let workspace = WorkspaceIdentity::new("service".into(), root.clone(), vec![]).unwrap();
        let backend =
            NativeFileBackend::new(workspace, SessionPolicy::default(), FileOpLock::new())
                .with_read_limits(1024, 16)
                .with_pinned_roots()
                .unwrap();
        let op = operation();
        let identity = backend
            .resolve(&root.join("note"), FileIntent::Write, &op)
            .await
            .unwrap();
        let original = parent.join("original");
        crate::anchored::fault::set_before_open_for(root.join("note"), {
            let ancestor = ancestor.clone();
            let original = original.clone();
            let outside = outside.clone();
            move || {
                fs::rename(&ancestor, original).unwrap();
                std::os::unix::fs::symlink(outside, ancestor).unwrap();
            }
        });
        backend
            .write_text(&identity, "changed", WritePrecondition::None, &op)
            .await
            .unwrap();
        assert_eq!(
            fs::read_to_string(original.join("root/note")).unwrap(),
            "changed"
        );
        assert_eq!(
            fs::read_to_string(outside.join("root/note")).unwrap(),
            "outside-decoy"
        );
    }

    #[tokio::test]
    async fn pin_startup_rejects_ancestor_symlink_replacement_without_side_effects() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().canonicalize().unwrap();
        let ancestor = parent.join("ancestor");
        let root = ancestor.join("root");
        let outside = parent.join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(outside.join("root")).unwrap();
        fs::write(outside.join("root/keep"), "decoy").unwrap();
        let workspace = WorkspaceIdentity::new("service".into(), root.clone(), vec![]).unwrap();
        crate::anchored::fault::set_before_open_for(root.clone(), {
            let ancestor = ancestor.clone();
            let outside = outside.clone();
            let old = parent.join("old");
            move || {
                fs::rename(&ancestor, old).unwrap();
                std::os::unix::fs::symlink(outside, ancestor).unwrap();
            }
        });
        assert!(
            NativeFileBackend::new(workspace, SessionPolicy::default(), FileOpLock::new())
                .with_pinned_roots()
                .is_err()
        );
        assert_eq!(
            fs::read_to_string(outside.join("root/keep")).unwrap(),
            "decoy"
        );
    }

    #[tokio::test]
    async fn narrowed_clone_keeps_the_original_pinned_read_generation() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().canonicalize().unwrap();
        let root = parent.join("root");
        let outside = parent.join("outside");
        let original = parent.join("original");
        fs::create_dir_all(root.join("write")).unwrap();
        fs::create_dir_all(outside.join("write")).unwrap();
        fs::write(root.join("write/note"), "authorized").unwrap();
        fs::write(outside.join("write/note"), "decoy").unwrap();
        let read_workspace =
            WorkspaceIdentity::new("service".into(), root.clone(), vec![]).unwrap();
        let reads =
            NativeFileBackend::new(read_workspace, SessionPolicy::default(), FileOpLock::new())
                .with_pinned_roots()
                .unwrap();
        fs::rename(&root, &original).unwrap();
        std::os::unix::fs::symlink(&outside, &root).unwrap();
        let write_workspace =
            WorkspaceIdentity::new("service".into(), root.join("write"), vec![]).unwrap();
        let writes =
            NativeFileBackend::new(write_workspace, SessionPolicy::default(), FileOpLock::new())
                .with_read_limits(1024, 16)
                .with_pinned_roots_from(&reads)
                .unwrap();
        let clone = writes.clone();
        drop(writes);
        drop(reads);
        let op = operation();
        let identity = clone
            .resolve(&root.join("write/note"), FileIntent::Write, &op)
            .await
            .unwrap();
        clone
            .write_text(&identity, "changed", WritePrecondition::None, &op)
            .await
            .unwrap();
        assert_eq!(
            fs::read_to_string(original.join("write/note")).unwrap(),
            "changed"
        );
        assert_eq!(
            fs::read_to_string(outside.join("write/note")).unwrap(),
            "decoy"
        );
    }

    #[tokio::test]
    async fn confirmed_write_keeps_receipt_when_after_read_fails() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("note.txt");
        fs::write(&file, "before").unwrap();
        let backend = backend(dir.path());
        let op = operation();
        let identity = backend
            .resolve(&file, FileIntent::Write, &op)
            .await
            .unwrap();
        crate::anchored::fault::set_before_open_for(file.clone(), {
            let file = file.clone();
            move || {
                let mut perms = fs::metadata(&file).unwrap().permissions();
                perms.set_mode(0o000);
                fs::set_permissions(&file, perms).unwrap();
            }
        });
        let receipt = backend
            .write_text(&identity, "after", WritePrecondition::None, &op)
            .await
            .unwrap();
        assert!(
            receipt.after.is_none(),
            "failed after-read stays a committed receipt: {receipt:?}"
        );
        assert_eq!(receipt.guarantee, WriteGuarantee::BestEffort);
        assert!(!receipt.operation_id.is_empty());
        let _ = fs::set_permissions(&file, fs::Permissions::from_mode(0o644));
        assert_eq!(fs::read_to_string(&file).unwrap(), "after");
    }

    #[tokio::test]
    async fn commit_unknown_keeps_the_side_effect() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("note.txt");
        fs::write(&file, "before").unwrap();
        let backend = backend(dir.path());
        let op = operation();
        let identity = backend
            .resolve(&file, FileIntent::Write, &op)
            .await
            .unwrap();
        crate::anchored::fault::unconfirm_write_for(file.clone());
        let err = backend
            .write_text(&identity, "changed", WritePrecondition::None, &op)
            .await
            .expect_err("unconfirmed commit is not success and not a clean miss");
        assert_eq!(err.kind(), BackendErrorKind::CommitUnknown);
        assert!(!err.operation_id.as_deref().unwrap_or("").is_empty());
        assert_eq!(
            err.owner.as_ref().map(|owner| owner.session_id.as_str()),
            Some("session-1")
        );
        assert_eq!(fs::read_to_string(&file).unwrap(), "changed");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn read_binary_rejects_fifo_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe");
        assert!(std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());
        let backend = backend(dir.path());
        let op = operation();
        let identity = backend.resolve(&fifo, FileIntent::Read, &op).await.unwrap();
        let err = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            backend.read_binary(&identity, &op),
        )
        .await
        .expect("read_binary must not block on FIFO")
        .unwrap_err();
        assert_eq!(err.kind(), BackendErrorKind::Unsupported);
    }
}
