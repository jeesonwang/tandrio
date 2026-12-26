use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tools::{
    canonicalize_nearest_existing, copy_nofollow, filesystem_available_bytes,
    open_snapshot_nofollow, relative_to_root, rename_nofollow, write_nofollow, SnapshotOpen,
    WritePathGuard,
};

use crate::persist;
use crate::rewind::{
    blocking_taints, detect_conflicts, rewind_points_path, snapshot_file, write_points_file,
    CheckpointTaint, Conflict, ConflictKind, FileSnapshot, RewindFilePlan, RewindPoint,
    SnapshotOutcome,
};
use crate::usage;

#[derive(Debug, thiserror::Error)]
pub enum PrepareError {
    #[error("rewind conflicts detected")]
    Conflicts(Vec<Conflict>),
    #[error("rewind refused because the checkpoint range is tainted")]
    Taints(Vec<CheckpointTaint>),
    #[error("{0}")]
    Policy(String),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("{0}")]
    Other(String),
}

#[derive(Debug, thiserror::Error)]
pub enum TxnError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("rewind recovery conflict at {}: {kind:?}", path.display())]
    RecoveryConflict { path: PathBuf, kind: ConflictKind },
    #[error("{0}")]
    Other(String),
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RewindPhase {
    Prepared,
    Applying,
    Committed,
    RollingBack,
    RolledBack,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FileOpPhase {
    #[default]
    Prepared,
    Applying,
    Applied,
    RollingBack,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileOp {
    pub path: PathBuf,
    /// Anchors no-follow file operations for this target. Empty only in
    /// journals written before per-file roots were introduced.
    #[serde(default)]
    pub write_root: PathBuf,
    pub backup_path: Option<PathBuf>,
    pub staged_path: Option<PathBuf>,
    pub existed: bool,
    pub unix_mode: Option<u32>,
    pub restore_to: FileSnapshot,
    pub expected_now: FileSnapshot,
    #[serde(default)]
    pub applied: bool,
    #[serde(default)]
    pub phase: FileOpPhase,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RewindJournal {
    pub id: String,
    pub target: u64,
    pub phase: RewindPhase,
    pub write_root: PathBuf,
    pub session_path: PathBuf,
    pub file_backups: Vec<FileOp>,
    pub staged_files: Vec<PathBuf>,
    pub conversation_tmp: PathBuf,
    pub meta_tmp: PathBuf,
    pub points_tmp: PathBuf,
    #[serde(default)]
    pub history_tmp: PathBuf,
    pub conversation_backup: Option<PathBuf>,
    pub meta_backup: Option<PathBuf>,
    pub points_backup: Option<PathBuf>,
    #[serde(default)]
    pub history_backup: Option<PathBuf>,
    #[serde(default)]
    pub conversation_applied: bool,
    #[serde(default)]
    pub meta_applied: bool,
    #[serde(default)]
    pub points_applied: bool,
    #[serde(default)]
    pub history_applied: bool,
}

#[derive(Debug)]
pub struct RewindTransaction {
    pub journal: RewindJournal,
}

#[derive(Debug, Default)]
pub struct ApplyFiles {
    pub restored: Vec<PathBuf>,
    pub deleted: Vec<PathBuf>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecoveredRewind {
    pub recovered: bool,
}

pub fn rewind_txn_path(session: &Path) -> PathBuf {
    sidecar_suffix(session, ".rewind_txn.json")
}

pub fn sidecar_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}

#[allow(clippy::too_many_arguments)]
pub async fn prepare_rewind_transaction(
    session_path: &Path,
    write_root: &Path,
    txn_id: String,
    target: u64,
    plans: &[RewindFilePlan],
    remaining_points: &[RewindPoint],
    conversation_tmp: PathBuf,
    meta_tmp: PathBuf,
    history_tmp: PathBuf,
    taints: &[CheckpointTaint],
    write_guard: Option<&WritePathGuard>,
) -> Result<RewindTransaction, PrepareError> {
    let blocking = blocking_taints(taints);
    if !blocking.is_empty() {
        return Err(PrepareError::Taints(blocking));
    }

    let plan_roots = precheck_plans(plans, write_root, write_guard)?;
    let mut conflicts = Vec::new();
    for (plan, root) in plans.iter().zip(&plan_roots) {
        conflicts.extend(detect_conflicts(root, std::slice::from_ref(plan)).await);
    }
    if !conflicts.is_empty() {
        return Err(PrepareError::Conflicts(conflicts));
    }
    precheck_disk_space(session_path, &plan_roots, plans)?;

    let mut created: Vec<PathBuf> = Vec::new();
    let result: Result<RewindTransaction, PrepareError> = async {
        let mut file_ops = Vec::new();
        let mut staged_files = Vec::new();
        for (plan, plan_root) in plans.iter().zip(&plan_roots) {
            let op = stage_file(plan_root, &txn_id, plan)?;
            if let Some(path) = &op.backup_path {
                created.push(path.clone());
            }
            if let Some(path) = &op.staged_path {
                created.push(path.clone());
                staged_files.push(path.clone());
            }
            file_ops.push(op);
        }

        let points_path = rewind_points_path(session_path);
        let points_tmp = sidecar_suffix(&points_path, &format!(".rewind-{txn_id}.tmp"));
        write_points_file(&points_tmp, remaining_points).await?;
        created.push(points_tmp.clone());

        let conversation_backup = if session_path.exists() {
            let backup = sidecar_suffix(session_path, &format!(".rewind-{txn_id}.bak"));
            persist::copy_private_file(session_path, &backup)?;
            created.push(backup.clone());
            Some(backup)
        } else {
            None
        };
        let meta_path = usage::meta_path_for(session_path);
        let meta_backup = if meta_path.exists() {
            let backup = sidecar_suffix(&meta_path, &format!(".rewind-{txn_id}.bak"));
            persist::copy_private_file(&meta_path, &backup)?;
            created.push(backup.clone());
            Some(backup)
        } else {
            None
        };
        let points_backup = if points_path.exists() {
            let backup = sidecar_suffix(&points_path, &format!(".rewind-{txn_id}.bak"));
            persist::copy_private_file(&points_path, &backup)?;
            created.push(backup.clone());
            Some(backup)
        } else {
            None
        };
        let history_path = persist::rewind_history_path(session_path);
        let history_backup = if history_path.exists() {
            let backup = sidecar_suffix(&history_path, &format!(".rewind-{txn_id}.bak"));
            persist::copy_private_file(&history_path, &backup)?;
            created.push(backup.clone());
            Some(backup)
        } else {
            None
        };

        let journal = RewindJournal {
            id: txn_id,
            target,
            phase: RewindPhase::Prepared,
            write_root: write_root.to_path_buf(),
            session_path: session_path.to_path_buf(),
            file_backups: file_ops,
            staged_files,
            conversation_tmp,
            meta_tmp,
            points_tmp,
            history_tmp,
            conversation_backup,
            meta_backup,
            points_backup,
            history_backup,
            conversation_applied: false,
            meta_applied: false,
            points_applied: false,
            history_applied: false,
        };
        let txn = RewindTransaction { journal };
        txn.persist_journal()?;
        Ok(txn)
    }
    .await;

    if result.is_err() {
        for path in created {
            let _ = std::fs::remove_file(path);
        }
    }
    result
}

fn precheck_plans(
    plans: &[RewindFilePlan],
    write_root: &Path,
    write_guard: Option<&WritePathGuard>,
) -> Result<Vec<PathBuf>, PrepareError> {
    let mut roots = Vec::with_capacity(plans.len());
    for plan in plans {
        let root = if let Some(guard) = write_guard {
            if let Err(reason) = guard.check(&plan.path) {
                return Err(PrepareError::Policy(reason));
            }
            match guard.write_root(&plan.path) {
                Some(root) => root,
                None if guard.enforces_boundary() => {
                    return Err(PrepareError::Policy(format!(
                        "path is outside configured writable roots: {}",
                        plan.path.display()
                    )));
                }
                None => {
                    let parent = plan.path.parent().unwrap_or_else(|| Path::new("."));
                    canonicalize_nearest_existing(parent)?
                }
            }
        } else {
            if relative_to_root(write_root, &plan.path).is_err() {
                return Err(PrepareError::Policy(format!(
                    "path is not under the rewind write root: {}",
                    plan.path.display()
                )));
            }
            write_root.to_path_buf()
        };
        if plan.restore_to.content.is_some() {
            let parent = plan
                .path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            if !parent.exists() {
                return Err(PrepareError::Other(format!(
                    "parent directory missing for {}",
                    plan.path.display()
                )));
            }
        }
        roots.push(root);
    }
    Ok(roots)
}

fn precheck_disk_space(
    session_path: &Path,
    write_roots: &[PathBuf],
    plans: &[RewindFilePlan],
) -> Result<(), PrepareError> {
    let mut needed = 0u64;
    for plan in plans {
        if let Some(content) = &plan.expected_now.content {
            needed = needed.saturating_add(content.len() as u64);
        }
        if let Some(content) = &plan.restore_to.content {
            needed = needed.saturating_add(content.len() as u64);
        }
    }
    if let Ok(meta) = std::fs::metadata(session_path) {
        needed = needed.saturating_add(meta.len());
    }
    let points = rewind_points_path(session_path);
    if let Ok(meta) = std::fs::metadata(points) {
        needed = needed.saturating_add(meta.len());
    }
    let history = persist::rewind_history_path(session_path);
    if let Ok(meta) = std::fs::metadata(history) {
        needed = needed.saturating_add(meta.len());
    }
    needed = needed.saturating_add(64 * 1024);
    for write_root in write_roots {
        if matches!(filesystem_available_bytes(write_root), Ok(available) if available < needed) {
            return Err(PrepareError::Other(
                "not enough disk space for rewind".into(),
            ));
        }
    }
    Ok(())
}

fn stage_file(
    write_root: &Path,
    txn_id: &str,
    plan: &RewindFilePlan,
) -> Result<FileOp, PrepareError> {
    let existed = plan.expected_now.content.is_some();
    let backup_path = if existed {
        let backup = sidecar_suffix(&plan.path, &format!(".rewind-bak-{txn_id}"));
        copy_nofollow(write_root, &plan.path, &backup)?;
        persist::tighten_file_mode(&backup)?;
        Some(backup)
    } else {
        None
    };
    let staged_path = if let Some(content) = &plan.restore_to.content {
        let staged = sidecar_suffix(&plan.path, &format!(".rewind-stg-{txn_id}"));
        write_nofollow(write_root, &staged, content.as_bytes())?;
        persist::tighten_file_mode(&staged)?;
        Some(staged)
    } else {
        None
    };
    Ok(FileOp {
        path: plan.path.clone(),
        write_root: write_root.to_path_buf(),
        backup_path,
        staged_path,
        existed,
        unix_mode: plan.restore_to.unix_mode,
        restore_to: plan.restore_to.clone(),
        expected_now: plan.expected_now.clone(),
        applied: false,
        phase: FileOpPhase::Prepared,
    })
}

impl RewindTransaction {
    pub fn persist_journal(&self) -> io::Result<()> {
        #[cfg(test)]
        if txn_fault::take_fail_persist(&self.journal.session_path) {
            return Err(io::Error::other("injected journal persist failure"));
        }
        let path = rewind_txn_path(&self.journal.session_path);
        let bytes = serde_json::to_vec_pretty(&self.journal).map_err(io::Error::other)?;
        persist::write_private_bytes_atomic(&path, &bytes)?;
        Ok(())
    }

    pub async fn set_phase(&mut self, phase: RewindPhase) -> Result<(), TxnError> {
        self.journal.phase = phase;
        self.persist_journal()?;
        Ok(())
    }

    pub async fn apply_files(&mut self) -> Result<ApplyFiles, TxnError> {
        let mut result = ApplyFiles::default();
        for index in 0..self.journal.file_backups.len() {
            self.journal.file_backups[index].phase = FileOpPhase::Applying;
            self.persist_journal()?;
            let root = file_op_root(&self.journal.write_root, &self.journal.file_backups[index]);
            apply_one(&root, &mut self.journal.file_backups[index]).await?;
            self.journal.file_backups[index].applied = true;
            self.journal.file_backups[index].phase = FileOpPhase::Applied;
            self.persist_journal()?;
            let op = &self.journal.file_backups[index];
            if op.restore_to.content.is_some() {
                result.restored.push(op.path.clone());
            } else {
                result.deleted.push(op.path.clone());
            }
        }
        Ok(result)
    }

    pub async fn apply_points(&mut self) -> Result<(), TxnError> {
        let dest = rewind_points_path(&self.journal.session_path);
        #[cfg(test)]
        if txn_fault::take_fail_points() {
            return Err(TxnError::Other("injected points rename failure".into()));
        }
        tokio::fs::rename(&self.journal.points_tmp, &dest).await?;
        #[cfg(test)]
        if txn_fault::take_fail_after_points() {
            return Err(TxnError::Other(
                "injected points failure after rename".into(),
            ));
        }
        self.journal.points_applied = true;
        self.persist_journal()?;
        persist::tighten_file_mode(&dest)?;
        persist::sync_parent_dir(&dest)?;
        Ok(())
    }

    pub fn mark_conversation_applied(&mut self) -> Result<(), TxnError> {
        persist_conversation_applied(&self.journal.session_path)?;
        self.journal.conversation_applied = true;
        Ok(())
    }

    pub fn mark_meta_applied(&mut self) -> Result<(), TxnError> {
        persist_meta_applied(&self.journal.session_path)?;
        self.journal.meta_applied = true;
        Ok(())
    }

    /// Copy actor-persisted session flags into this handle; do not rewrite disk.
    pub fn note_session_artifacts_applied(&mut self) {
        self.journal.conversation_applied = true;
        self.journal.meta_applied = true;
        if history_staged(&self.journal) {
            self.journal.history_applied = true;
        }
    }

    pub async fn rollback(&mut self) -> Result<(), TxnError> {
        self.rollback_impl(SessionArtifactRestore::Crash).await
    }

    pub async fn rollback_live(&mut self) -> Result<(), TxnError> {
        self.rollback_impl(SessionArtifactRestore::Live).await
    }

    async fn rollback_impl(&mut self, session: SessionArtifactRestore) -> Result<(), TxnError> {
        self.journal.phase = RewindPhase::RollingBack;
        self.persist_journal()?;
        for index in (0..self.journal.file_backups.len()).rev() {
            if file_op_phase(&self.journal.file_backups[index]) == FileOpPhase::Prepared {
                continue;
            }
            self.journal.file_backups[index].phase = FileOpPhase::RollingBack;
            self.persist_journal()?;
            let root = file_op_root(&self.journal.write_root, &self.journal.file_backups[index]);
            rollback_one(&root, &self.journal.file_backups[index])?;
            self.journal.file_backups[index].applied = false;
            self.journal.file_backups[index].phase = FileOpPhase::Prepared;
            self.persist_journal()?;
        }
        let points_path = rewind_points_path(&self.journal.session_path);
        if self.journal.points_applied
            || self.journal.points_backup.is_some()
            || session_artifact_already_replaced(
                &points_path,
                self.journal.points_backup.as_deref(),
                &self.journal.points_tmp,
            )
        {
            restore_session_artifact(points_path, self.journal.points_backup.as_deref())?;
            #[cfg(test)]
            if txn_fault::take_fail_after_points_restore() {
                return Err(TxnError::Other(
                    "injected failure after points restore".into(),
                ));
            }
            self.journal.points_applied = false;
            self.persist_journal()?;
        }
        if should_restore_session_artifact(
            session,
            self.journal.conversation_applied,
            &self.journal.session_path,
            self.journal.conversation_backup.as_deref(),
            &self.journal.conversation_tmp,
        ) {
            persist::recover_history_stage(&self.journal.session_path)?;
            restore_session_artifact(
                self.journal.session_path.clone(),
                self.journal.conversation_backup.as_deref(),
            )?;
            self.journal.conversation_applied = false;
            self.persist_journal()?;
        }
        if should_restore_session_artifact(
            session,
            self.journal.meta_applied,
            &usage::meta_path_for(&self.journal.session_path),
            self.journal.meta_backup.as_deref(),
            &self.journal.meta_tmp,
        ) {
            restore_session_artifact(
                usage::meta_path_for(&self.journal.session_path),
                self.journal.meta_backup.as_deref(),
            )?;
            self.journal.meta_applied = false;
            self.persist_journal()?;
        }
        if history_staged(&self.journal)
            && should_restore_session_artifact(
                session,
                self.journal.history_applied,
                &persist::rewind_history_path(&self.journal.session_path),
                self.journal.history_backup.as_deref(),
                &self.journal.history_tmp,
            )
        {
            restore_session_artifact(
                persist::rewind_history_path(&self.journal.session_path),
                self.journal.history_backup.as_deref(),
            )?;
            self.journal.history_applied = false;
            self.persist_journal()?;
        }
        self.journal.phase = RewindPhase::RolledBack;
        self.persist_journal()?;
        self.cleanup_staging().await?;
        remove_journal(&self.journal.session_path).await?;
        Ok(())
    }

    pub async fn abort_prepared(&mut self) -> Result<(), TxnError> {
        self.cleanup_staging().await?;
        remove_journal(&self.journal.session_path).await?;
        Ok(())
    }

    pub async fn cleanup_staging(&mut self) -> Result<(), TxnError> {
        for op in &self.journal.file_backups {
            if let Some(path) = &op.staged_path {
                let _ = std::fs::remove_file(path);
            }
            if let Some(path) = &op.backup_path {
                let _ = std::fs::remove_file(path);
            }
        }
        let _ = tokio::fs::remove_file(&self.journal.points_tmp).await;
        let _ = tokio::fs::remove_file(&self.journal.conversation_tmp).await;
        let _ = tokio::fs::remove_file(&self.journal.meta_tmp).await;
        if history_staged(&self.journal) {
            let _ = tokio::fs::remove_file(&self.journal.history_tmp).await;
        }
        if let Some(path) = &self.journal.conversation_backup {
            let _ = tokio::fs::remove_file(path).await;
        }
        if let Some(path) = &self.journal.meta_backup {
            let _ = tokio::fs::remove_file(path).await;
        }
        if let Some(path) = &self.journal.points_backup {
            let _ = tokio::fs::remove_file(path).await;
        }
        if let Some(path) = &self.journal.history_backup {
            let _ = tokio::fs::remove_file(path).await;
        }
        Ok(())
    }

    pub async fn finish_committed(&mut self) -> Result<(), TxnError> {
        self.journal.phase = RewindPhase::Committed;
        self.persist_journal()?;
        self.cleanup_staging().await?;
        remove_journal(&self.journal.session_path).await?;
        Ok(())
    }
}

async fn remove_journal(session_path: &Path) -> Result<(), TxnError> {
    let path = rewind_txn_path(session_path);
    match tokio::fs::remove_file(&path).await {
        Ok(()) => persist::sync_parent_dir(&path)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

async fn apply_one(root: &Path, op: &mut FileOp) -> Result<(), TxnError> {
    #[cfg(test)]
    if txn_fault::take_fail_apply(&op.path) {
        return Err(TxnError::Other("injected file apply failure".into()));
    }
    let plan = RewindFilePlan {
        path: op.path.clone(),
        restore_to: op.restore_to.clone(),
        expected_now: op.expected_now.clone(),
    };
    let conflicts = detect_conflicts(root, std::slice::from_ref(&plan)).await;
    if let Some(conflict) = conflicts.into_iter().next() {
        return Err(TxnError::RecoveryConflict {
            path: conflict.path,
            kind: conflict.kind,
        });
    }
    match &op.restore_to.content {
        Some(_) => {
            let staged = op
                .staged_path
                .as_ref()
                .ok_or_else(|| TxnError::Other("missing staged restore file".into()))?;
            rename_nofollow(root, staged, &op.path)?;
            apply_unix_mode(root, &op.path, op.unix_mode)?;
        }
        None => {
            if op.existed {
                let backup = op
                    .backup_path
                    .as_ref()
                    .ok_or_else(|| TxnError::Other("missing backup for delete".into()))?;
                rename_nofollow(root, &op.path, backup)?;
            }
        }
    }
    persist::sync_parent_dir(&op.path)?;
    #[cfg(test)]
    txn_fault::take_after_apply(&op.path);
    Ok(())
}

fn rollback_one(root: &Path, op: &FileOp) -> Result<(), TxnError> {
    let current = snapshot_file(root, &op.path);
    let SnapshotOutcome::Captured(current) = current else {
        return Err(TxnError::RecoveryConflict {
            path: op.path.clone(),
            kind: ConflictKind::ModifiedExternally,
        });
    };
    if current.content == op.expected_now.content {
        apply_unix_mode(root, &op.path, op.expected_now.unix_mode)?;
        persist::sync_parent_dir(&op.path)?;
        return Ok(());
    }
    if current.content != op.restore_to.content
        || (op.applied && !written_value_matches(&current, &op.restore_to))
    {
        let kind = match (&current.content, &op.restore_to.content) {
            (None, Some(_)) => ConflictKind::DeletedExternally,
            (Some(_), None) => ConflictKind::CreatedExternally,
            _ => ConflictKind::ModifiedExternally,
        };
        return Err(TxnError::RecoveryConflict {
            path: op.path.clone(),
            kind,
        });
    }
    match &op.restore_to.content {
        Some(_) => {
            if op.existed {
                let backup = op
                    .backup_path
                    .as_ref()
                    .ok_or_else(|| TxnError::Other("missing backup for rollback".into()))?;
                rename_nofollow(root, backup, &op.path)?;
                apply_unix_mode(root, &op.path, op.expected_now.unix_mode)?;
            } else {
                let trash = sidecar_suffix(&op.path, ".rewind-rollback-trash");
                rename_nofollow(root, &op.path, &trash)?;
                let _ = std::fs::remove_file(&trash);
            }
        }
        None => {
            if op.existed {
                let backup = op
                    .backup_path
                    .as_ref()
                    .ok_or_else(|| TxnError::Other("missing backup for rollback".into()))?;
                rename_nofollow(root, backup, &op.path)?;
                apply_unix_mode(root, &op.path, op.expected_now.unix_mode)?;
            }
        }
    }
    persist::sync_parent_dir(&op.path)?;
    Ok(())
}

fn effects_applied(journal: &RewindJournal) -> bool {
    journal.conversation_applied
        && journal.meta_applied
        && journal.points_applied
        && (!history_staged(journal) || journal.history_applied)
        && journal
            .file_backups
            .iter()
            .all(|op| op.applied || file_op_phase(op) == FileOpPhase::Applied)
}

fn history_staged(journal: &RewindJournal) -> bool {
    !journal.history_tmp.as_os_str().is_empty()
}

fn file_op_phase(op: &FileOp) -> FileOpPhase {
    if op.phase == FileOpPhase::Prepared && op.applied {
        FileOpPhase::Applied
    } else {
        op.phase
    }
}

fn file_op_root(journal_root: &Path, op: &FileOp) -> PathBuf {
    if op.write_root.as_os_str().is_empty() {
        journal_root.to_path_buf()
    } else {
        op.write_root.clone()
    }
}

fn written_value_matches(current: &FileSnapshot, written: &FileSnapshot) -> bool {
    current.content == written.content
        && (!cfg!(unix) || current.unix_mode == written.unix_mode || written.unix_mode.is_none())
}

fn apply_unix_mode(root: &Path, path: &Path, mode: Option<u32>) -> io::Result<()> {
    let Some(mode) = mode else {
        return Ok(());
    };
    let file = match open_snapshot_nofollow(root, path) {
        Ok(SnapshotOpen::File(file)) => file,
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "cannot chmod missing rewind target",
            ));
        }
        Err(error) => return Err(error),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = file.metadata()?.permissions();
        perms.set_mode(mode);
        file.set_permissions(perms)?;
    }
    Ok(())
}

pub(crate) fn persist_conversation_applied(session_path: &Path) -> Result<(), TxnError> {
    update_journal_on_disk(session_path, |journal| {
        journal.conversation_applied = true;
    })
}

pub(crate) fn persist_meta_applied(session_path: &Path) -> Result<(), TxnError> {
    update_journal_on_disk(session_path, |journal| {
        journal.meta_applied = true;
    })
}

pub(crate) fn persist_history_applied(session_path: &Path) -> Result<(), TxnError> {
    update_journal_on_disk(session_path, |journal| {
        journal.history_applied = true;
    })
}

fn update_journal_on_disk(
    session_path: &Path,
    update: impl FnOnce(&mut RewindJournal),
) -> Result<(), TxnError> {
    let path = rewind_txn_path(session_path);
    let raw = std::fs::read(&path)?;
    let mut journal: RewindJournal = serde_json::from_slice(&raw).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid rewind journal: {error}"),
        )
    })?;
    update(&mut journal);
    RewindTransaction { journal }.persist_journal()?;
    Ok(())
}

#[derive(Clone, Copy)]
enum SessionArtifactRestore {
    Crash,
    Live,
}

fn should_restore_session_artifact(
    mode: SessionArtifactRestore,
    applied: bool,
    dest: &Path,
    backup: Option<&Path>,
    tmp: &Path,
) -> bool {
    // Rename consumes the staged file. Until then this transaction
    // cannot own a change to the destination, even after a crash.
    applied
        || match mode {
            SessionArtifactRestore::Crash => backup.is_some() && !tmp.exists(),
            SessionArtifactRestore::Live => session_artifact_already_replaced(dest, backup, tmp),
        }
}

fn session_artifact_already_replaced(dest: &Path, backup: Option<&Path>, tmp: &Path) -> bool {
    if tmp.exists() {
        return false;
    }
    match backup {
        Some(backup) if backup.exists() => session_bytes_differ(dest, backup),
        None => dest.exists(),
        Some(_) => false,
    }
}

fn session_bytes_differ(dest: &Path, backup: &Path) -> bool {
    match (std::fs::read(dest), std::fs::read(backup)) {
        (Ok(dest_bytes), Ok(backup_bytes)) => dest_bytes != backup_bytes,
        (Err(_), Ok(_)) => true,
        _ => false,
    }
}

fn restore_session_artifact(dest: PathBuf, backup: Option<&Path>) -> Result<(), TxnError> {
    match backup {
        Some(backup) => {
            let bytes = std::fs::read(backup)?;
            persist::write_private_bytes_atomic(&dest, &bytes)?;
        }
        None => match std::fs::remove_file(&dest) {
            Ok(()) => persist::sync_parent_dir(&dest)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        },
    }
    Ok(())
}

pub async fn recover_incomplete_rewind(
    session_path: &Path,
) -> Result<RecoveredRewind, crate::ChatError> {
    let path = rewind_txn_path(session_path);
    let raw = match std::fs::read(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(RecoveredRewind { recovered: false });
        }
        Err(error) => {
            return Err(crate::ChatError::RewindRecovery(error.to_string()));
        }
    };
    let journal: RewindJournal = serde_json::from_slice(&raw).map_err(|error| {
        crate::ChatError::RewindRecovery(format!("invalid rewind journal: {error}"))
    })?;
    let mut txn = RewindTransaction { journal };
    match txn.journal.phase {
        RewindPhase::Prepared => {
            crate::lease::pause_recovery_repair(session_path).await;
            txn.abort_prepared()
                .await
                .map_err(|error| crate::ChatError::RewindRecovery(error.to_string()))?;
        }
        RewindPhase::Applying if effects_applied(&txn.journal) => {
            txn.finish_committed()
                .await
                .map_err(|error| crate::ChatError::RewindRecovery(error.to_string()))?;
        }
        RewindPhase::Applying | RewindPhase::RollingBack => {
            txn.rollback()
                .await
                .map_err(|error| crate::ChatError::RewindRecovery(error.to_string()))?;
        }
        RewindPhase::Committed | RewindPhase::RolledBack => {
            txn.cleanup_staging()
                .await
                .map_err(|error| crate::ChatError::RewindRecovery(error.to_string()))?;
            remove_journal(session_path)
                .await
                .map_err(|error| crate::ChatError::RewindRecovery(error.to_string()))?;
        }
    }
    Ok(RecoveredRewind { recovered: true })
}

#[cfg(test)]
#[allow(clippy::type_complexity)]
pub(crate) mod txn_fault {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    static FAULT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    static FAIL_APPLY: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    static AFTER_APPLY: Mutex<Option<Box<dyn FnOnce(PathBuf) + Send>>> = Mutex::new(None);
    static FAIL_POINTS: Mutex<bool> = Mutex::new(false);
    static FAIL_AFTER_POINTS: Mutex<bool> = Mutex::new(false);
    static FAIL_AFTER_POINTS_RESTORE: Mutex<bool> = Mutex::new(false);
    static FAIL_CONVERSATION: Mutex<bool> = Mutex::new(false);
    static FAIL_AFTER_CONVERSATION: Mutex<bool> = Mutex::new(false);
    static FAIL_META_RENAME: Mutex<bool> = Mutex::new(false);
    static FAIL_HISTORY_RENAME: Mutex<bool> = Mutex::new(false);
    static FAIL_PERSIST: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

    pub async fn lock() -> tokio::sync::MutexGuard<'static, ()> {
        FAULT_LOCK.lock().await
    }

    pub fn fail_apply_for(path: PathBuf) {
        FAIL_APPLY.lock().expect("txn fault").push(path);
    }

    pub fn take_fail_apply(path: &Path) -> bool {
        let mut pending = FAIL_APPLY.lock().expect("txn fault");
        if let Some(index) = pending.iter().position(|p| p == path) {
            pending.remove(index);
            true
        } else {
            false
        }
    }

    pub fn set_after_apply(hook: impl FnOnce(PathBuf) + Send + 'static) {
        *AFTER_APPLY.lock().expect("txn fault") = Some(Box::new(hook));
    }

    pub fn take_after_apply(path: &Path) {
        if let Some(hook) = AFTER_APPLY.lock().expect("txn fault").take() {
            hook(path.to_path_buf());
        }
    }

    pub fn fail_points_rename() {
        *FAIL_POINTS.lock().expect("txn fault") = true;
    }

    pub fn take_fail_points() -> bool {
        let mut flag = FAIL_POINTS.lock().expect("txn fault");
        let set = *flag;
        *flag = false;
        set
    }

    pub fn fail_after_points_rename() {
        *FAIL_AFTER_POINTS.lock().expect("txn fault") = true;
    }

    pub fn take_fail_after_points() -> bool {
        let mut flag = FAIL_AFTER_POINTS.lock().expect("txn fault");
        let set = *flag;
        *flag = false;
        set
    }

    pub fn fail_after_points_restore() {
        *FAIL_AFTER_POINTS_RESTORE.lock().expect("txn fault") = true;
    }

    pub fn take_fail_after_points_restore() -> bool {
        let mut flag = FAIL_AFTER_POINTS_RESTORE.lock().expect("txn fault");
        let set = *flag;
        *flag = false;
        set
    }

    pub fn fail_conversation_rename() {
        *FAIL_CONVERSATION.lock().expect("txn fault") = true;
    }

    pub fn take_fail_conversation() -> bool {
        let mut flag = FAIL_CONVERSATION.lock().expect("txn fault");
        let set = *flag;
        *flag = false;
        set
    }

    pub fn fail_after_conversation_rename() {
        *FAIL_AFTER_CONVERSATION.lock().expect("txn fault") = true;
    }

    pub fn take_fail_after_conversation() -> bool {
        let mut flag = FAIL_AFTER_CONVERSATION.lock().expect("txn fault");
        let set = *flag;
        *flag = false;
        set
    }

    pub fn fail_meta_rename() {
        *FAIL_META_RENAME.lock().expect("txn fault") = true;
    }

    pub fn take_fail_meta_rename() -> bool {
        let mut flag = FAIL_META_RENAME.lock().expect("txn fault");
        let set = *flag;
        *flag = false;
        set
    }

    pub fn fail_history_rename() {
        *FAIL_HISTORY_RENAME.lock().expect("txn fault") = true;
    }

    pub fn take_fail_history_rename() -> bool {
        let mut flag = FAIL_HISTORY_RENAME.lock().expect("txn fault");
        let set = *flag;
        *flag = false;
        set
    }

    pub fn fail_journal_persist_for(path: PathBuf) {
        FAIL_PERSIST.lock().expect("txn fault").push(path);
    }

    pub fn take_fail_persist(path: &Path) -> bool {
        let mut pending = FAIL_PERSIST.lock().expect("txn fault");
        if let Some(index) = pending.iter().position(|p| p == path) {
            pending.remove(index);
            true
        } else {
            false
        }
    }
}
