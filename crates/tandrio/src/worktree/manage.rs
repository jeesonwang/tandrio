use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::Serialize;

use super::{
    canonicalize_root_variants, git_stdout, parse_gitdir_file, remove_clean_worktree,
    shell_quote_path, verify_linked_worktree_source_root,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum HeadRefStatus {
    Referenced { head_sha: String, refs: Vec<String> },
    Unreferenced { head_sha: String },
    Unknown { reason: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum WorktreeVerifyStatus {
    Verified {
        source_root: PathBuf,
        dirty: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        locked: Option<String>,
        head_ref: HeadRefStatus,
    },
    Unverifiable {
        source_root: Option<PathBuf>,
        reason: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct ManagedWorktreeInfo {
    pub(crate) id: String,
    pub(crate) root: PathBuf,
    pub(crate) owner_session_ids: Vec<String>,
    pub(crate) status: WorktreeVerifyStatus,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct PruneKeptItem {
    pub(crate) root: PathBuf,
    pub(crate) source_root: Option<PathBuf>,
    pub(crate) owner_session_ids: Vec<String>,
    pub(crate) reason: String,
    pub(crate) commands: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct PruneFailedItem {
    pub(crate) root: PathBuf,
    pub(crate) error: String,
    pub(crate) commands: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct PruneReport {
    pub(crate) dry_run: bool,
    pub(crate) would_remove: Vec<PathBuf>,
    pub(crate) removed: Vec<PathBuf>,
    pub(crate) retained: Vec<PruneKeptItem>,
    pub(crate) failed: Vec<PruneFailedItem>,
}

impl PruneReport {
    pub(crate) fn is_empty(&self) -> bool {
        self.would_remove.is_empty()
            && self.removed.is_empty()
            && self.retained.is_empty()
            && self.failed.is_empty()
    }
}

pub(super) struct VerifiedSafetyReport {
    pub(super) source_root: PathBuf,
    pub(super) dirty: bool,
    pub(super) locked: Option<String>,
    pub(super) head_ref: HeadRefStatus,
}

pub(super) struct WorktreeListEntry {
    pub(super) locked: Option<String>,
}

pub(super) fn is_8_hex_bucket(name: &str) -> bool {
    name.len() == 8 && name.chars().all(|ch| ch.is_ascii_hexdigit())
}

pub(super) fn lookup_worktree_list_entry(
    source_root: &Path,
    worktree_root: &Path,
) -> Result<Option<WorktreeListEntry>, String> {
    let raw = git_stdout(source_root, &["worktree", "list", "--porcelain"])?;
    let target_variants = canonicalize_root_variants(worktree_root);
    let mut current_path: Option<PathBuf> = None;
    let mut current_prunable = false;
    let mut current_locked: Option<String> = None;

    let matches_current = |path: &Option<PathBuf>, prunable: bool| -> bool {
        if prunable {
            return false;
        }
        let Some(path) = path else {
            return false;
        };
        canonicalize_root_variants(path)
            .iter()
            .any(|candidate| target_variants.contains(candidate))
    };

    for line in raw.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            if matches_current(&current_path, current_prunable) {
                return Ok(Some(WorktreeListEntry {
                    locked: current_locked,
                }));
            }
            current_path = None;
            current_prunable = false;
            current_locked = None;
            continue;
        }
        if let Some(path) = line.strip_prefix("worktree ") {
            current_path = Some(PathBuf::from(path));
        } else if line == "prunable" || line.starts_with("prunable ") {
            current_prunable = true;
        } else if line == "locked" {
            current_locked = Some(String::new());
        } else if let Some(reason) = line.strip_prefix("locked ") {
            current_locked = Some(reason.trim().to_string());
        }
    }
    if matches_current(&current_path, current_prunable) {
        Ok(Some(WorktreeListEntry {
            locked: current_locked,
        }))
    } else {
        Ok(None)
    }
}

pub(super) fn inspect_verified_worktree_safety(
    worktree_root: &Path,
) -> Result<VerifiedSafetyReport, String> {
    let Some(source_root) = verify_linked_worktree_source_root(worktree_root) else {
        return Err("cannot verify source repository registration".into());
    };
    let Some(entry) = lookup_worktree_list_entry(&source_root, worktree_root)? else {
        return Err("worktree is not registered in source repository `git worktree list`".into());
    };
    let status = git_stdout(
        worktree_root,
        &[
            "status",
            "--porcelain",
            "--ignored",
            "--untracked-files=normal",
        ],
    )?;
    let dirty = !status.is_empty();
    let head_ref = match git_stdout(
        worktree_root,
        &["rev-parse", "--verify", "--end-of-options", "HEAD^{commit}"],
    ) {
        Err(reason) => HeadRefStatus::Unknown { reason },
        Ok(head_sha) => match git_stdout(
            worktree_root,
            &[
                "for-each-ref",
                "--format=%(refname)",
                "--contains",
                &head_sha,
                "refs/heads",
                "refs/remotes",
                "refs/tags",
            ],
        ) {
            Err(reason) => HeadRefStatus::Unknown { reason },
            Ok(refs_out) => {
                let refs: Vec<String> = refs_out
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .map(str::to_string)
                    .collect();
                if refs.is_empty() {
                    HeadRefStatus::Unreferenced { head_sha }
                } else {
                    HeadRefStatus::Referenced { head_sha, refs }
                }
            }
        },
    };
    Ok(VerifiedSafetyReport {
        source_root,
        dirty,
        locked: entry.locked,
        head_ref,
    })
}

fn collect_catalog_sessions(tandrio_dir: &Path) -> Result<Vec<(String, PathBuf)>, String> {
    let catalog = chat::SessionCatalog::new_in_tandrio_dir(tandrio_dir.to_path_buf());
    let snap = catalog
        .snapshot(None)
        .map_err(|err| format!("scan session catalog: {err}"))?;
    let mut out = Vec::new();
    let mut offset = 0usize;
    loop {
        let page = catalog
            .page(&snap.snapshot_id, offset)
            .map_err(|err| format!("read session catalog page: {err}"))?;
        let count = page.items.len();
        for item in page.items {
            if let Some(root) = item.workspace.roots().first() {
                let canonical_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
                out.push((item.session_id, canonical_root));
            }
        }
        offset = offset.saturating_add(count);
        if count == 0 || offset >= page.total {
            break;
        }
    }
    Ok(out)
}

fn collect_direct_session_ids_in_dir(
    dir: &Path,
    exclude_id: Option<&str>,
    out: &mut BTreeSet<String>,
) -> Result<(), String> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(format!("read session directory {}: {err}", dir.display())),
    };
    for entry in entries {
        let entry =
            entry.map_err(|err| format!("read session directory {}: {err}", dir.display()))?;
        let path = entry.path();
        if !entry.file_type().is_ok_and(|ft| ft.is_file()) {
            continue;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if name.ends_with(".jsonl")
            && !name.ends_with(".rewind.jsonl")
            && !chat::session_deletion_pending(&path)
        {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                if exclude_id == Some(stem) {
                    continue;
                }
                out.insert(stem.to_string());
            }
        }
    }
    Ok(())
}

pub(super) fn find_owner_sessions_for_worktree(
    tandrio_dir: &Path,
    worktree_root: &Path,
    exclude_session_path: Option<&Path>,
    catalog_sessions: Option<&[(String, PathBuf)]>,
) -> Result<Vec<String>, String> {
    let canonical_wt =
        fs::canonicalize(worktree_root).unwrap_or_else(|_| worktree_root.to_path_buf());
    let exclude_id = exclude_session_path
        .and_then(|p| p.file_stem())
        .and_then(|s| s.to_str());

    let mut owners = BTreeSet::new();
    let owned_catalog;
    let catalog_items = match catalog_sessions {
        Some(items) => items,
        None => {
            owned_catalog = collect_catalog_sessions(tandrio_dir)?;
            &owned_catalog
        }
    };
    for (session_id, ws_root) in catalog_items {
        if exclude_id == Some(session_id.as_str()) {
            continue;
        }
        if ws_root.starts_with(&canonical_wt) {
            owners.insert(session_id.clone());
        }
    }

    // Also inspect the worktree root's direct session directory (and excluded session's
    // directory, if any) so newly created or manifest-less sessions are never missed.
    if let Some(parent) = exclude_session_path.and_then(Path::parent) {
        collect_direct_session_ids_in_dir(parent, exclude_id, &mut owners)?;
    }
    if let Ok(root_hash) = chat::cwd_hash(&canonical_wt) {
        let root_sessions_dir = tandrio_dir.join("sessions").join(root_hash);
        collect_direct_session_ids_in_dir(&root_sessions_dir, exclude_id, &mut owners)?;
    }
    if let Some(id) = exclude_id {
        owners.remove(id);
    }

    Ok(owners.into_iter().collect())
}

fn best_effort_source_root_hint(worktree_root: &Path) -> Option<PathBuf> {
    let admin = parse_gitdir_file(&worktree_root.join(".git"))?;
    let worktrees_dir = admin.parent()?;
    if worktrees_dir.file_name() != Some(std::ffi::OsStr::new("worktrees")) {
        return None;
    }
    let common_dir = worktrees_dir.parent()?;
    if common_dir.file_name() != Some(std::ffi::OsStr::new(".git")) {
        return None;
    }
    let source = common_dir.parent()?;
    Some(fs::canonicalize(source).unwrap_or_else(|_| source.to_path_buf()))
}

fn scan_managed_worktree_dirs(worktrees_base: &Path) -> Result<Vec<(String, PathBuf)>, String> {
    let entries = match fs::read_dir(worktrees_base) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(format!(
                "read managed worktrees directory {}: {err}",
                worktrees_base.display()
            ))
        }
    };
    let mut found = Vec::new();
    for bucket_entry in entries {
        let bucket_entry = bucket_entry.map_err(|err| {
            format!(
                "read managed worktrees directory {}: {err}",
                worktrees_base.display()
            )
        })?;
        let bucket_path = bucket_entry.path();
        if !bucket_entry.file_type().is_ok_and(|ft| ft.is_dir()) {
            continue;
        }
        let Some(bucket_name) = bucket_entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if !is_8_hex_bucket(&bucket_name) {
            continue;
        }
        let inner = match fs::read_dir(&bucket_path) {
            Ok(inner) => inner,
            Err(_) => {
                // Surface the bucket as an unverifiable entry rather than failing the
                // whole scan; prune always retains entries it cannot verify.
                found.push((bucket_name, bucket_path));
                continue;
            }
        };
        for repo_entry in inner {
            let repo_entry = repo_entry
                .map_err(|err| format!("read worktree bucket {}: {err}", bucket_path.display()))?;
            if !repo_entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                continue;
            }
            let wt_path = repo_entry.path();
            let canonical_wt = fs::canonicalize(&wt_path).unwrap_or(wt_path);
            let repo_name = repo_entry.file_name().to_string_lossy().into_owned();
            found.push((format!("{bucket_name}/{repo_name}"), canonical_wt));
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(found)
}

pub(crate) fn list_managed_worktrees(
    tandrio_dir: &Path,
) -> Result<Vec<ManagedWorktreeInfo>, String> {
    let worktrees_base = tandrio_dir.join("worktrees");
    let dirs = scan_managed_worktree_dirs(&worktrees_base)?;
    if dirs.is_empty() {
        return Ok(Vec::new());
    }
    let catalog_sessions = collect_catalog_sessions(tandrio_dir)?;
    let mut items = Vec::with_capacity(dirs.len());
    for (id, root) in dirs {
        let owner_session_ids =
            find_owner_sessions_for_worktree(tandrio_dir, &root, None, Some(&catalog_sessions))?;
        let status = match inspect_verified_worktree_safety(&root) {
            Ok(report) => WorktreeVerifyStatus::Verified {
                source_root: report.source_root,
                dirty: report.dirty,
                locked: report.locked,
                head_ref: report.head_ref,
            },
            Err(reason) => WorktreeVerifyStatus::Unverifiable {
                source_root: best_effort_source_root_hint(&root),
                reason,
            },
        };
        items.push(ManagedWorktreeInfo {
            id,
            root,
            owner_session_ids,
            status,
        });
    }
    Ok(items)
}

fn manual_remove_command(source_root: Option<&Path>, root: &Path) -> String {
    let quoted_root = shell_quote_path(root);
    match source_root {
        Some(src) => format!(
            "git -C {} worktree remove {quoted_root}",
            shell_quote_path(src)
        ),
        None => format!("git worktree remove {quoted_root}"),
    }
}

/// Re-verify a removal candidate immediately before deleting it, so a session
/// or lock that appeared after the initial scan is never pruned out from under.
fn recheck_prunable(tandrio_dir: &Path, root: &Path) -> Result<(), String> {
    let owners = find_owner_sessions_for_worktree(tandrio_dir, root, None, None)?;
    if !owners.is_empty() {
        return Err(format!("now owned by session(s): {}", owners.join(", ")));
    }
    let safety = inspect_verified_worktree_safety(root)?;
    if safety.locked.is_some() {
        return Err("worktree is now locked by git".into());
    }
    if safety.dirty {
        return Err("worktree now has uncommitted changes".into());
    }
    if !matches!(safety.head_ref, HeadRefStatus::Referenced { .. }) {
        return Err("HEAD is no longer referenced by a branch or tag".into());
    }
    Ok(())
}

pub(crate) fn prune_managed_worktrees(
    tandrio_dir: &Path,
    dry_run: bool,
) -> Result<PruneReport, String> {
    let entries = list_managed_worktrees(tandrio_dir)?;
    let mut report = PruneReport {
        dry_run,
        would_remove: Vec::new(),
        removed: Vec::new(),
        retained: Vec::new(),
        failed: Vec::new(),
    };

    for entry in entries {
        let source_root_opt = match &entry.status {
            WorktreeVerifyStatus::Verified { source_root, .. } => Some(source_root.as_path()),
            WorktreeVerifyStatus::Unverifiable { source_root, .. } => source_root.as_deref(),
        };
        if !entry.owner_session_ids.is_empty() {
            report.retained.push(PruneKeptItem {
                root: entry.root.clone(),
                source_root: source_root_opt.map(Path::to_path_buf),
                owner_session_ids: entry.owner_session_ids.clone(),
                reason: format!(
                    "still owned by session(s): {}",
                    entry.owner_session_ids.join(", ")
                ),
                commands: vec![
                    "delete or close the owning session(s) first, then re-run prune".into(),
                    manual_remove_command(source_root_opt, &entry.root),
                ],
            });
            continue;
        }
        match entry.status {
            WorktreeVerifyStatus::Unverifiable {
                source_root,
                reason,
            } => {
                let cmd = manual_remove_command(source_root.as_deref(), &entry.root);
                report.retained.push(PruneKeptItem {
                    root: entry.root,
                    source_root,
                    owner_session_ids: Vec::new(),
                    reason,
                    commands: vec![cmd],
                });
            }
            WorktreeVerifyStatus::Verified {
                source_root,
                dirty,
                locked,
                head_ref,
            } => {
                let mut reasons = Vec::new();
                let mut commands = Vec::new();
                let quoted_root = shell_quote_path(&entry.root);

                if let Some(lock_reason) = locked {
                    if lock_reason.is_empty() {
                        reasons.push("worktree is locked by git".to_string());
                    } else {
                        reasons.push(format!("worktree is locked by git ({lock_reason})"));
                    }
                    commands.push(format!(
                        "git -C {} worktree unlock {quoted_root}",
                        shell_quote_path(&source_root)
                    ));
                }
                if dirty {
                    reasons.push("has uncommitted changes (dirty working tree)".to_string());
                    commands.push(format!("git -C {quoted_root} status --ignored"));
                }
                match head_ref {
                    HeadRefStatus::Referenced { .. } => {}
                    HeadRefStatus::Unreferenced { head_sha } => {
                        let short_sha = &head_sha[..head_sha.len().min(12)];
                        reasons.push(format!(
                            "detached commit {short_sha} is not referenced by any branch or tag"
                        ));
                        commands.push(format!("git -C {quoted_root} branch rescue-{short_sha}"));
                    }
                    HeadRefStatus::Unknown { reason } => {
                        reasons.push(format!("cannot verify HEAD ref reachability: {reason}"));
                    }
                }

                if reasons.is_empty() {
                    if dry_run {
                        report.would_remove.push(entry.root);
                    } else if let Err(reason) = recheck_prunable(tandrio_dir, &entry.root) {
                        report.retained.push(PruneKeptItem {
                            commands: vec![manual_remove_command(Some(&source_root), &entry.root)],
                            root: entry.root,
                            source_root: Some(source_root),
                            owner_session_ids: Vec::new(),
                            reason: format!("state changed during prune: {reason}"),
                        });
                    } else {
                        match remove_clean_worktree(&source_root, &entry.root) {
                            Ok(super::CleanRemoval::Removed) => report.removed.push(entry.root),
                            Ok(super::CleanRemoval::RetainedDirty) => {
                                report.retained.push(PruneKeptItem {
                                    commands: vec![format!(
                                        "git -C {quoted_root} status --ignored"
                                    )],
                                    root: entry.root,
                                    source_root: Some(source_root),
                                    owner_session_ids: Vec::new(),
                                    reason: "state changed during prune: uncommitted changes"
                                        .to_owned(),
                                })
                            }
                            Err(error) => {
                                let cmd = manual_remove_command(Some(&source_root), &entry.root);
                                report.failed.push(PruneFailedItem {
                                    root: entry.root,
                                    error,
                                    commands: vec![cmd],
                                });
                            }
                        }
                    }
                } else {
                    commands.push(manual_remove_command(Some(&source_root), &entry.root));
                    report.retained.push(PruneKeptItem {
                        root: entry.root,
                        source_root: Some(source_root),
                        owner_session_ids: Vec::new(),
                        reason: reasons.join("; "),
                        commands,
                    });
                }
            }
        }
    }

    Ok(report)
}

pub(crate) fn format_worktree_list(entries: &[ManagedWorktreeInfo]) -> String {
    if entries.is_empty() {
        return super::NO_MANAGED_WORKTREES.to_string();
    }
    let mut lines = Vec::new();
    for entry in entries {
        let owners = if entry.owner_session_ids.is_empty() {
            "none (orphaned)".to_string()
        } else {
            entry.owner_session_ids.join(", ")
        };
        match &entry.status {
            WorktreeVerifyStatus::Verified {
                source_root,
                dirty,
                locked,
                head_ref,
            } => {
                let dirty_str = if *dirty { "dirty" } else { "clean" };
                let lock_str = match locked {
                    Some(reason) if reason.is_empty() => ", locked".to_string(),
                    Some(reason) => format!(", locked ({reason})"),
                    None => String::new(),
                };
                let head_str = match head_ref {
                    HeadRefStatus::Referenced { head_sha, refs } => {
                        let short = &head_sha[..head_sha.len().min(12)];
                        format!("referenced ({short} in {})", refs.join(", "))
                    }
                    HeadRefStatus::Unreferenced { head_sha } => {
                        let short = &head_sha[..head_sha.len().min(12)];
                        format!("unreferenced ({short} not on any branch or tag)")
                    }
                    HeadRefStatus::Unknown { reason } => format!("unknown ({reason})"),
                };
                lines.push(format!(
                    "{} [{}]\n  path: {}\n  source: {}\n  sessions: {}\n  status: {}{lock_str}, head: {}",
                    entry.id,
                    "verified",
                    entry.root.display(),
                    source_root.display(),
                    owners,
                    dirty_str,
                    head_str
                ));
            }
            WorktreeVerifyStatus::Unverifiable {
                source_root,
                reason,
            } => {
                let source_str = source_root
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "unknown".into());
                lines.push(format!(
                    "{} [unverifiable]\n  path: {}\n  source: {}\n  sessions: {}\n  reason: {}",
                    entry.id,
                    entry.root.display(),
                    source_str,
                    owners,
                    reason
                ));
            }
        }
    }
    lines.join("\n")
}

pub(crate) fn format_prune_report(report: &PruneReport) -> String {
    if report.is_empty() {
        return super::NO_MANAGED_WORKTREES.to_string();
    }
    let mut lines = Vec::new();
    if report.dry_run {
        lines.push(format!(
            "Dry run: {} would remove, {} retained.",
            report.would_remove.len(),
            report.retained.len()
        ));
        for path in &report.would_remove {
            lines.push(format!("  would remove: {}", path.display()));
        }
    } else {
        lines.push(format!(
            "Prune complete: {} removed, {} retained, {} failed.",
            report.removed.len(),
            report.retained.len(),
            report.failed.len()
        ));
        for path in &report.removed {
            lines.push(format!("  removed: {}", path.display()));
        }
    }
    for kept in &report.retained {
        lines.push(format!(
            "  retained: {} ({})",
            kept.root.display(),
            kept.reason
        ));
        for cmd in &kept.commands {
            lines.push(format!("    rescue/cleanup: `{cmd}`"));
        }
    }
    for fail in &report.failed {
        lines.push(format!(
            "  failed: {} ({})",
            fail.root.display(),
            fail.error
        ));
        for cmd in &fail.commands {
            lines.push(format!("    manual cleanup: `{cmd}`"));
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worktree::{create_detached_worktree_with_options, git_stdout};

    fn init_repo(dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        git_stdout(dir, &["init"]).unwrap();
        git_stdout(dir, &["config", "user.name", "Test User"]).unwrap();
        git_stdout(dir, &["config", "user.email", "test@example.com"]).unwrap();
        let sub = dir.join("crates").join("app");
        fs::create_dir_all(&sub).unwrap();
        fs::write(dir.join("README.md"), "v1\n").unwrap();
        fs::write(sub.join("lib.rs"), "pub fn ok() {}\n").unwrap();
        git_stdout(dir, &["add", "."]).unwrap();
        git_stdout(dir, &["commit", "-m", "init"]).unwrap();
    }

    #[test]
    fn list_and_prune_reconcile_owners_dirty_unreferenced_and_unverifiable() {
        let temp = tempfile::tempdir().unwrap();
        let storage_root = temp.path().join("home");
        let layout = chat::SessionStorageLayout {
            root: storage_root.clone(),
        };
        let tandrio_dir = storage_root.join(".tandrio");
        let wt_base = tandrio_dir.join("worktrees");
        let repo = temp.path().join("my-repo");
        init_repo(&repo);
        let canon_repo = fs::canonicalize(&repo).unwrap();

        // 1. Orphan clean worktree with referenced HEAD -> removable.
        let wt_clean = create_detached_worktree_with_options(&wt_base, &repo, false).unwrap();

        // 2. Worktree owned by a session in a subdirectory -> retained.
        let wt_owned =
            create_detached_worktree_with_options(&wt_base, &repo.join("crates/app"), false)
                .unwrap();
        let owned_ws =
            protocol::WorkspaceIdentity::new("native".into(), wt_owned.cwd.clone(), Vec::new())
                .unwrap();
        let (owned_sid, _owned_path) = chat::create_session(&layout, &owned_ws).unwrap();

        // 3. Orphan dirty worktree -> retained with status + remove command.
        let wt_dirty = create_detached_worktree_with_options(&wt_base, &repo, false).unwrap();
        fs::write(wt_dirty.root.join("wip.txt"), "dirty\n").unwrap();

        // 4. Orphan clean worktree with unreferenced detached commit -> retained with branch rescue command.
        let wt_unreferenced =
            create_detached_worktree_with_options(&wt_base, &repo, false).unwrap();
        fs::write(wt_unreferenced.root.join("README.md"), "v2\n").unwrap();
        git_stdout(&wt_unreferenced.root, &["add", "README.md"]).unwrap();
        git_stdout(&wt_unreferenced.root, &["commit", "-m", "detached"]).unwrap();

        // 5. Locked clean worktree -> retained with unlock command.
        let wt_locked = create_detached_worktree_with_options(&wt_base, &repo, false).unwrap();
        let locked_arg = wt_locked.root.to_str().unwrap().to_string();
        git_stdout(
            &repo,
            &["worktree", "lock", "--reason", "keep me", &locked_arg],
        )
        .unwrap();

        // 6. Combined dirty + unreferenced detached commit -> retained with both status & rescue commands.
        let wt_dirty_unref = create_detached_worktree_with_options(&wt_base, &repo, false).unwrap();
        fs::write(wt_dirty_unref.root.join("README.md"), "v2-committed\n").unwrap();
        git_stdout(&wt_dirty_unref.root, &["add", "README.md"]).unwrap();
        git_stdout(&wt_dirty_unref.root, &["commit", "-m", "detached-dirty"]).unwrap();
        fs::write(wt_dirty_unref.root.join("wip.txt"), "dirty\n").unwrap();

        // 7. Unverifiable directory inside managed worktrees -> retained.
        let wt_forged = wt_base.join("deadbeef").join("forged-repo");
        fs::create_dir_all(&wt_forged).unwrap();

        let listed = list_managed_worktrees(&tandrio_dir).unwrap();
        assert_eq!(listed.len(), 7, "{listed:?}");

        let find_info = |root: &Path| {
            let canon = fs::canonicalize(root).unwrap();
            listed
                .iter()
                .find(|item| item.root == canon)
                .unwrap()
                .clone()
        };

        let clean_info = find_info(&wt_clean.root);
        assert!(clean_info.owner_session_ids.is_empty());
        assert!(matches!(
            clean_info.status,
            WorktreeVerifyStatus::Verified {
                ref source_root,
                dirty: false,
                locked: None,
                head_ref: HeadRefStatus::Referenced { .. },
            } if source_root == &canon_repo
        ));

        let owned_info = find_info(&wt_owned.root);
        assert_eq!(owned_info.owner_session_ids, vec![owned_sid.clone()]);

        let dirty_info = find_info(&wt_dirty.root);
        assert!(matches!(
            dirty_info.status,
            WorktreeVerifyStatus::Verified { dirty: true, .. }
        ));

        let unref_info = find_info(&wt_unreferenced.root);
        assert!(matches!(
            unref_info.status,
            WorktreeVerifyStatus::Verified {
                dirty: false,
                head_ref: HeadRefStatus::Unreferenced { .. },
                ..
            }
        ));

        let locked_info = find_info(&wt_locked.root);
        assert!(matches!(
            locked_info.status,
            WorktreeVerifyStatus::Verified {
                dirty: false,
                locked: Some(ref r),
                ..
            } if r == "keep me"
        ));

        let forged_info = find_info(&wt_forged);
        assert!(matches!(
            forged_info.status,
            WorktreeVerifyStatus::Unverifiable { .. }
        ));

        let formatted = format_worktree_list(&listed);
        assert!(formatted.contains(&owned_sid), "{formatted}");
        assert!(formatted.contains("orphaned"), "{formatted}");
        assert!(formatted.contains("dirty"), "{formatted}");
        assert!(formatted.contains("locked (keep me)"), "{formatted}");
        assert!(formatted.contains("unreferenced"), "{formatted}");
        assert!(formatted.contains("unverifiable"), "{formatted}");

        // Dry run removes nothing.
        let dry = prune_managed_worktrees(&tandrio_dir, true).unwrap();
        assert_eq!(dry.would_remove, vec![wt_clean.root.clone()]);
        assert!(dry.removed.is_empty());
        assert_eq!(dry.retained.len(), 6);
        assert!(wt_clean.root.is_dir());

        // Real prune removes only wt_clean.
        let pruned = prune_managed_worktrees(&tandrio_dir, false).unwrap();
        assert_eq!(pruned.removed, vec![wt_clean.root.clone()]);
        assert!(!wt_clean.root.exists());
        assert!(wt_owned.root.is_dir());
        assert!(wt_dirty.root.is_dir());
        assert!(wt_unreferenced.root.is_dir());
        assert!(wt_locked.root.is_dir());
        assert!(wt_dirty_unref.root.is_dir());
        assert!(wt_forged.is_dir());
        let prune_text = format_prune_report(&pruned);
        assert!(
            prune_text.contains("1 removed, 6 retained, 0 failed"),
            "{prune_text}"
        );
        assert!(prune_text.contains("worktree unlock"), "{prune_text}");
        assert!(prune_text.contains("branch rescue-"), "{prune_text}");
        assert!(prune_text.contains("git worktree remove"), "{prune_text}");

        let dirty_unref_kept = pruned
            .retained
            .iter()
            .find(|item| item.root == wt_dirty_unref.root)
            .unwrap();
        assert!(
            dirty_unref_kept
                .commands
                .iter()
                .any(|c| c.contains(" status"))
                && dirty_unref_kept
                    .commands
                    .iter()
                    .any(|c| c.contains("branch rescue-")),
            "combined dirty+unreferenced must include both status and rescue commands: {:?}",
            dirty_unref_kept.commands
        );

        #[cfg(unix)]
        {
            // Non-canonical `exclude_session_path` (via symlinked storage root) still excludes self.
            let link_home = temp.path().join("home-link");
            std::os::unix::fs::symlink(&storage_root, &link_home).unwrap();
            let linked_exclude = link_home
                .join(".tandrio")
                .join("sessions")
                .join(chat::cwd_hash(&wt_owned.cwd).unwrap())
                .join(format!("{owned_sid}.jsonl"));
            let remaining = find_owner_sessions_for_worktree(
                &tandrio_dir,
                &wt_owned.root,
                Some(&linked_exclude),
                None,
            )
            .unwrap();
            assert!(
                remaining.is_empty(),
                "excluding session via symlinked path must still exclude self: {remaining:?}"
            );
        }

        git_stdout(&repo, &["worktree", "unlock", &locked_arg]).unwrap();
    }
}
