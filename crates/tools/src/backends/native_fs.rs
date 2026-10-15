use std::io::{self, Read};
use std::path::{Path, PathBuf};

use async_trait::async_trait;

use protocol::WorkspaceIdentity;

use crate::anchored::{
    open_nofollow, read_dir_nofollow, write_nofollow_anchored, AnchoredDirKind, AnchoredWrite,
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

#[derive(Clone)]
pub struct NativeFileBackend {
    workspace: WorkspaceIdentity,
    read_guard: ReadPathGuard,
    write_guard: WritePathGuard,
    lock: FileOpLock,
    disk_edit: bool,
}

impl NativeFileBackend {
    pub fn new(workspace: WorkspaceIdentity, policy: SessionPolicy, lock: FileOpLock) -> Self {
        let cwd = workspace
            .roots()
            .first()
            .expect("workspace identity has a root")
            .clone();
        let writable_roots = workspace.roots().iter().skip(1).cloned().collect();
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
            read_guard,
            write_guard,
            lock,
            disk_edit: false,
        }
    }

    /// The whole native read/write/binary/directory operation is a disk edit.
    pub fn with_disk_edit(mut self) -> Self {
        self.disk_edit = true;
        self
    }

    fn ensure_active(op: &BackendOperationContext) -> BackendResult<()> {
        if op.cancel.is_cancelled() {
            Err(BackendError::cancelled())
        } else {
            Ok(())
        }
    }

    /// Cancel before the write is issued. This is not an in-flight commit.
    fn ensure_write_not_started(op: &BackendOperationContext) -> BackendResult<()> {
        if op.cancel.is_cancelled() {
            Err(BackendError::cancelled_before_start())
        } else {
            Ok(())
        }
    }

    fn ensure_identity(&self, path: &PathIdentity) -> BackendResult<()> {
        if path.authority != NATIVE_AUTHORITY || path.namespace != self.workspace.namespace() {
            return Err(BackendError::denied(
                "path identity is not from this backend",
            ));
        }
        Ok(())
    }

    fn logical(&self, path: &Path) -> BackendResult<PathBuf> {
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
    ) -> BackendResult<()> {
        if !path_within_roots(logical, self.workspace.roots()) {
            return Err(BackendError::denied("path is outside workspace roots"));
        }
        match intent {
            FileIntent::Read => {
                if self.read_guard.blocks_read(logical, &op.phase) {
                    return Err(BackendError::denied("read denied by permission policy"));
                }
            }
            FileIntent::Write => {
                if let Err(reason) = self.write_guard.check(logical) {
                    return Err(BackendError::denied(reason));
                }
            }
        }
        Ok(())
    }

    fn anchor(&self, logical: &Path) -> BackendResult<PathBuf> {
        anchored_workspace_root(logical, self.workspace.roots())
            .map(Path::to_path_buf)
            .ok_or_else(|| BackendError::denied("path is outside workspace roots"))
    }

    fn verified_identity(&self, logical: &Path) -> BackendResult<String> {
        let verified = canonicalize_nearest_existing(logical).map_err(map_read_error)?;
        if !path_within_roots(&verified, self.workspace.roots()) {
            return Err(BackendError::denied("path is outside workspace roots"));
        }
        Ok(verified.to_string_lossy().into_owned())
    }

    fn read_bytes(&self, logical: &Path) -> BackendResult<Vec<u8>> {
        let root = self.anchor(logical)?;
        let mut file = open_nofollow(&root, logical).map_err(map_read_error)?;
        let mut buf = Vec::new();
        file.read_to_end(&mut buf).map_err(map_read_error)?;
        Ok(buf)
    }

    fn read_snapshot(&self, logical: &Path) -> BackendResult<TextSnapshot> {
        match self.read_bytes(logical) {
            Ok(bytes) => {
                let text = String::from_utf8(bytes)
                    .map_err(|err| BackendError::io(format!("file is not utf-8: {err}")))?;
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
        let verified = self.verified_identity(&logical)?;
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
        self.read_snapshot(&path.logical_path)
    }

    async fn read_binary(
        &self,
        path: &PathIdentity,
        op: &BackendOperationContext,
    ) -> BackendResult<Vec<u8>> {
        Self::ensure_active(op)?;
        self.ensure_identity(path)?;
        self.authorize(&path.logical_path, FileIntent::Read, op)?;
        self.read_bytes(&path.logical_path)
    }

    async fn list_dir(
        &self,
        path: &PathIdentity,
        op: &BackendOperationContext,
    ) -> BackendResult<Vec<DirectoryEntry>> {
        Self::ensure_active(op)?;
        self.ensure_identity(path)?;
        self.authorize(&path.logical_path, FileIntent::Read, op)?;
        let root = self.anchor(&path.logical_path)?;
        let entries = read_dir_nofollow(&root, &path.logical_path).map_err(map_read_error)?;
        let mut listed = Vec::with_capacity(entries.len());
        for entry in entries {
            let kind = match entry.kind {
                AnchoredDirKind::File => DirectoryEntryKind::File,
                AnchoredDirKind::Directory => DirectoryEntryKind::Directory,
                AnchoredDirKind::Symlink => DirectoryEntryKind::Symlink,
                AnchoredDirKind::Other => continue,
            };
            let child = path.logical_path.join(entry.name);
            if self.read_guard.blocks_read(&child, &op.phase) {
                continue;
            }
            listed.push(DirectoryEntry { path: child, kind });
        }
        Ok(listed)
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
        self.authorize(&path.logical_path, FileIntent::Write, op)?;
        if matches!(precondition, WritePrecondition::AtomicRevision(_)) {
            return Err(BackendError::unsupported(
                "native file backend has no atomic compare-and-swap",
            ));
        }
        let operation_id = uuid::Uuid::now_v7().to_string();
        let lock_key = self.verified_identity(&path.logical_path)?;
        let _guard = self.lock.wait_for_path(&lock_key).await;
        Self::ensure_write_not_started(op)?;
        if let WritePrecondition::CheckRevision(expected) = &precondition {
            match self.read_snapshot(&path.logical_path)? {
                TextSnapshot::Present { revision, .. } if revision.token == expected.token => {}
                TextSnapshot::Present { .. } | TextSnapshot::Missing => {
                    return Err(BackendError::conflict(
                        "revision changed; preview and authorize again before writing",
                    ));
                }
            }
        }
        let root = self.anchor(&path.logical_path)?;
        match write_nofollow_anchored(&root, &path.logical_path, text.as_bytes()) {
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
        let after = match self.read_snapshot(&path.logical_path) {
            Ok(snapshot) => Some(snapshot),
            Err(_) => None,
        };
        Ok(WriteReceipt {
            operation_id,
            after,
            guarantee: WriteGuarantee::BestEffort,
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
        _ => BackendError::io(err.to_string()),
    }
}

fn map_write_error(err: io::Error) -> BackendError {
    match err.kind() {
        io::ErrorKind::NotFound => BackendError::not_found(err.to_string()),
        io::ErrorKind::PermissionDenied => BackendError::denied(err.to_string()),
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
}
