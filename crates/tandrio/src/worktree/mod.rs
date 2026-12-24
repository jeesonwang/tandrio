mod cow;
mod manage;

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;

pub(crate) use cow::WorktreeSetupReport;
pub(crate) const NO_MANAGED_WORKTREES: &str = "No managed worktrees found.";
pub(crate) use manage::{
    format_prune_report, format_worktree_list, list_managed_worktrees, prune_managed_worktrees,
    WorktreeVerifyStatus,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CreatedWorktree {
    pub(crate) root: PathBuf,
    pub(crate) cwd: PathBuf,
    pub(crate) source_root: PathBuf,
    pub(crate) head_sha: String,
    pub(crate) setup: WorktreeSetupReport,
}

tokio::task_local! {
    // Scoped to the exit cleanup worker. Other Git operations, including
    // explicit prune and worktree creation, keep their existing timeouts.
    static EXIT_DEADLINE: tokio::time::Instant;
}

pub(crate) fn cleanup_on_exit(
    session: &Path,
    cwd: &Path,
    deadline: tokio::time::Instant,
) -> ManagedWorktreeCleanup {
    EXIT_DEADLINE.sync_scope(deadline, || {
        cleanup_managed_worktree_for_deleted_session(session, cwd)
    })
}

async fn git_until(
    command: Command,
    deadline: tokio::time::Instant,
) -> std::io::Result<std::process::Output> {
    use std::process::Stdio;
    use tokio::io::AsyncReadExt;
    let timed_out = || std::io::Error::new(ErrorKind::TimedOut, "worktree cleanup timed out");
    if tokio::time::Instant::now() >= deadline {
        return Err(timed_out());
    }
    let mut command = tokio::process::Command::from(command);
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut out = child.stdout.take().expect("stdout was piped");
    let mut err = child.stderr.take().expect("stderr was piped");
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let result = tokio::time::timeout_at(deadline, async {
        // Keep the child unreaped while draining. A helper inheriting either
        // pipe must not outlive the deadline or let its process group be reused.
        tokio::try_join!(out.read_to_end(&mut stdout), err.read_to_end(&mut stderr))?;
        child.wait().await
    })
    .await;
    match result {
        Ok(status) => Ok(std::process::Output {
            status: status?,
            stdout,
            stderr,
        }),
        Err(_) => {
            #[cfg(unix)]
            if let Some(pid) = child.id() {
                // SAFETY: this unreaped child leads the private group created above.
                unsafe {
                    libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
                }
            }
            let _ = child.kill().await;
            Err(timed_out())
        }
    }
}

pub(super) fn git_stdout(dir: &Path, args: &[&str]) -> Result<String, String> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0");
    let output = match EXIT_DEADLINE.try_with(|deadline| *deadline) {
        Ok(deadline) => tokio::runtime::Handle::current().block_on(git_until(command, deadline)),
        Err(_) => command.output(),
    }
    .map_err(|err| format!("failed to run git: {err}. Check that Git is installed and on PATH."))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            format!("git exited with {}", output.status)
        };
        return Err(detail);
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

pub(crate) fn is_git_repo(cwd: &Path) -> bool {
    git_stdout(cwd, &["rev-parse", "--show-toplevel"]).is_ok()
}

pub(crate) fn is_git_dirty(cwd: &Path) -> bool {
    git_stdout(cwd, &["status", "--porcelain", "--untracked-files=normal"])
        .is_ok_and(|out| !out.is_empty())
}

pub(crate) fn shell_quote_path(path: &Path) -> String {
    let display = path.display().to_string();
    format!("'{}'", display.replace('\'', "'\\''"))
}

fn allocate_bucket(worktree_base: &Path) -> Result<PathBuf, String> {
    fs::create_dir_all(worktree_base).map_err(|err| {
        format!(
            "cannot create worktree base {}: {err}",
            worktree_base.display()
        )
    })?;
    for _ in 0..32 {
        let hex = uuid::Uuid::now_v7().simple().to_string();
        let short = &hex[hex.len().saturating_sub(8)..];
        let bucket = worktree_base.join(short);
        match fs::create_dir(&bucket) {
            Ok(()) => return Ok(bucket),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(format!(
                    "cannot create worktree bucket {}: {err}",
                    bucket.display()
                ))
            }
        }
    }
    Err(
        "could not allocate unique worktree directory. Check the worktree directory and retry."
            .to_string(),
    )
}

fn remove_empty_bucket(worktree_root: &Path) {
    if let Some(bucket) = worktree_root.parent() {
        let _ = fs::remove_dir(bucket);
    }
}

#[cfg(test)]
pub(crate) fn create_detached_worktree(
    worktree_base: &Path,
    source_cwd: &Path,
) -> Result<CreatedWorktree, String> {
    create_detached_worktree_with_options(worktree_base, source_cwd, true)
}

pub(crate) fn create_detached_worktree_with_options(
    worktree_base: &Path,
    source_cwd: &Path,
    clone_deps: bool,
) -> Result<CreatedWorktree, String> {
    let source_cwd = fs::canonicalize(source_cwd)
        .map_err(|err| format!("cannot resolve {}: {err}", source_cwd.display()))?;
    let toplevel = git_stdout(&source_cwd, &["rev-parse", "--show-toplevel"])
        .map_err(|err| format!("cannot create worktree: not in a git repository ({err}). Open a Git repository or omit --worktree."))?;
    let source_root = fs::canonicalize(&toplevel)
        .map_err(|err| format!("cannot resolve repository root {toplevel}: {err}"))?;
    let relative_cwd = source_cwd
        .strip_prefix(&source_root)
        .map_err(|_| "working directory is outside the repository root".to_string())?;
    let repo_name_os = source_root
        .file_name()
        .ok_or_else(|| "repository root has no directory name".to_string())?;
    let repo_name = repo_name_os
        .to_str()
        .ok_or_else(|| "repository directory name is not valid UTF-8".to_string())?;
    if repo_name.is_empty()
        || repo_name == "."
        || repo_name == ".."
        || repo_name.contains('/')
        || repo_name.contains('\\')
        || repo_name.chars().any(char::is_control)
    {
        return Err(format!("invalid repository directory name: {repo_name:?}"));
    }
    let head_sha = git_stdout(
        &source_root,
        &["rev-parse", "--verify", "--end-of-options", "HEAD^{commit}"],
    )
    .map_err(|err| format!("cannot create worktree: repository has no commits ({err}). Create an initial commit or omit --worktree."))?;

    let bucket = allocate_bucket(worktree_base)?;
    let root = bucket.join(repo_name);
    let Some(root_arg) = root.to_str() else {
        let _ = fs::remove_dir(&bucket);
        return Err(
            "worktree path is not valid UTF-8. Use a directory with a UTF-8 path.".to_string(),
        );
    };
    // Keep the checkout locked while dependencies are cloned so a concurrent
    // `worktree prune` cannot mistake a half-initialized, still-unowned
    // worktree for an abandoned one. A crash mid-setup leaves it locked, which
    // prune and session cleanup retain with an explicit unlock command.
    if let Err(err) = git_stdout(
        &source_root,
        &["worktree", "add", "--detach", "--lock", root_arg, &head_sha],
    ) {
        return Err(append_cleanup_error(
            format!("cannot create git worktree: {err}"),
            remove_worktree(&source_root, &root),
        ));
    }

    let finished = finish_created_worktree(&root, relative_cwd, &source_root, clone_deps);
    let unlock = git_stdout(&source_root, &["worktree", "unlock", root_arg]);
    match finished {
        Ok((canonical_root, canonical_cwd, mut setup)) => {
            if let Err(err) = unlock {
                setup.warnings.push(format!(
                    "failed to unlock worktree after setup ({err}); run `git -C {} worktree unlock {}`",
                    shell_quote_path(&source_root),
                    shell_quote_path(&canonical_root)
                ));
            }
            Ok(CreatedWorktree {
                root: canonical_root,
                cwd: canonical_cwd,
                source_root,
                head_sha,
                setup,
            })
        }
        Err((err, cleanup_root)) => Err(append_cleanup_error(
            err,
            remove_worktree(&source_root, &cleanup_root),
        )),
    }
}

fn finish_created_worktree(
    root: &Path,
    relative_cwd: &Path,
    source_root: &Path,
    clone_deps: bool,
) -> Result<(PathBuf, PathBuf, WorktreeSetupReport), (String, PathBuf)> {
    let canonical_root = fs::canonicalize(root).map_err(|err| {
        (
            format!("cannot resolve created worktree: {err}"),
            root.to_path_buf(),
        )
    })?;
    let cwd = canonical_root.join(relative_cwd);
    let canonical_cwd = match fs::canonicalize(&cwd) {
        Ok(path) if path.is_dir() && path.starts_with(&canonical_root) => path,
        Ok(_) => {
            return Err((
                format!(
                    "worktree subdirectory {} escapes checkout root",
                    relative_cwd.display()
                ),
                canonical_root,
            ));
        }
        Err(err) => {
            return Err((
                format!(
                    "worktree missing working directory {}: {err}",
                    relative_cwd.display()
                ),
                canonical_root,
            ));
        }
    };
    let setup = cow::populate_worktree_dependencies(source_root, &canonical_root, clone_deps);
    Ok((canonical_root, canonical_cwd, setup))
}

fn append_cleanup_error(err: String, cleanup: Result<(), String>) -> String {
    match cleanup {
        Ok(()) => err,
        Err(cleanup_err) => format!("{err} (worktree cleanup unconfirmed: {cleanup_err})"),
    }
}

fn git_common_dir(source_root: &Path) -> Result<PathBuf, String> {
    let raw = git_stdout(source_root, &["rev-parse", "--git-common-dir"])?;
    let path = PathBuf::from(&raw);
    let resolved = if path.is_absolute() {
        path
    } else {
        source_root.join(path)
    };
    Ok(fs::canonicalize(&resolved).unwrap_or(resolved))
}

fn parse_gitdir_file(path: &Path) -> Option<PathBuf> {
    let content = fs::read_to_string(path).ok()?;
    let trimmed = content.trim();
    let target_raw = trimmed
        .strip_prefix("gitdir:")
        .map(str::trim)
        .unwrap_or(trimmed);
    if target_raw.is_empty() {
        return None;
    }
    let target = PathBuf::from(target_raw);
    let resolved = if target.is_absolute() {
        target
    } else {
        path.parent()?.join(target)
    };
    Some(fs::canonicalize(&resolved).unwrap_or(resolved))
}

struct WorktreeAdminLookup {
    verified_dirs: Vec<PathBuf>,
    pointer_mismatch: Option<String>,
}

fn canonicalize_root_variants(path: &Path) -> Vec<PathBuf> {
    let mut variants = vec![path.to_path_buf()];
    if let Ok(canon) = fs::canonicalize(path) {
        if !variants.contains(&canon) {
            variants.push(canon);
        }
    } else if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        if let Ok(canon_parent) = fs::canonicalize(parent) {
            let joined = canon_parent.join(name);
            if !variants.contains(&joined) {
                variants.push(joined);
            }
        }
    }
    variants
}

fn admin_dir_points_to_target(admin_dir: &Path, target_roots: &[PathBuf]) -> bool {
    let Some(registered_dot_git) = parse_gitdir_file(&admin_dir.join("gitdir")) else {
        return false;
    };
    if registered_dot_git.file_name() != Some(std::ffi::OsStr::new(".git")) {
        return false;
    }
    let Some(parent) = registered_dot_git.parent() else {
        return false;
    };
    canonicalize_root_variants(parent)
        .iter()
        .any(|candidate| target_roots.contains(candidate))
}

fn find_worktree_admin_dirs(
    source_root: &Path,
    worktree_root: &Path,
) -> Result<WorktreeAdminLookup, String> {
    let common_dir = git_common_dir(source_root)?;
    let worktrees_dir = common_dir.join("worktrees");
    if !worktrees_dir.is_dir() {
        return Ok(WorktreeAdminLookup {
            verified_dirs: Vec::new(),
            pointer_mismatch: None,
        });
    }

    let target_roots = canonicalize_root_variants(worktree_root);
    let mut verified_dirs = Vec::new();
    let mut pointer_mismatch = None;

    let dot_git = worktree_root.join(".git");
    if dot_git.is_file() {
        if let Some(gitdir) = parse_gitdir_file(&dot_git) {
            let parent_matches = gitdir.parent().is_some_and(|parent| {
                parent == worktrees_dir
                    || fs::canonicalize(parent).ok().as_ref() == Some(&worktrees_dir)
            });
            if parent_matches {
                let normalized = fs::canonicalize(&gitdir).unwrap_or(gitdir);
                if admin_dir_points_to_target(&normalized, &target_roots) {
                    verified_dirs.push(normalized);
                } else {
                    pointer_mismatch = Some(format!(
                        "worktree .git pointer {} does not point back to {}",
                        normalized.display(),
                        worktree_root.display()
                    ));
                }
            }
        }
    }

    let entries = fs::read_dir(&worktrees_dir)
        .map_err(|err| format!("read {}: {err}", worktrees_dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|err| format!("read {}: {err}", worktrees_dir.display()))?;
        let admin_dir = entry.path();
        if !admin_dir.is_dir() {
            continue;
        }
        if admin_dir_points_to_target(&admin_dir, &target_roots) {
            let normalized = fs::canonicalize(&admin_dir).unwrap_or(admin_dir);
            if !verified_dirs.contains(&normalized) {
                verified_dirs.push(normalized);
            }
        }
    }

    Ok(WorktreeAdminLookup {
        verified_dirs,
        pointer_mismatch,
    })
}

#[derive(Debug, PartialEq, Eq)]
enum CleanRemoval {
    Removed,
    RetainedDirty,
}

// Automatic cleanup must respect a last-minute Git refusal. Force and the
// recursive fallback are reserved for rolling back newly created worktrees.
fn remove_clean_worktree(source_root: &Path, root: &Path) -> Result<CleanRemoval, String> {
    let arg = root.to_str().ok_or("worktree path is not valid UTF-8")?;
    let base = root
        .parent()
        .and_then(Path::parent)
        .ok_or("invalid worktree bucket")?;
    // Move within the same storage volume, outside the managed bucket scan.
    // Git moves the registration too. Never use a TempDir here: on any error
    // the checkout must survive, even if the original path has been reused.
    let isolated = base.join(format!(".tandrio-removing-{}", uuid::Uuid::now_v7()));
    let isolated_arg = isolated
        .to_str()
        .ok_or("worktree path is not valid UTF-8")?;
    git_stdout(source_root, &["worktree", "move", "--", arg, isolated_arg])
        .map_err(|error| format!("failed to isolate worktree at {isolated_arg}: {error}"))?;
    let removal = (|| {
        let safety = manage::inspect_verified_worktree_safety(&isolated)?;
        if safety.source_root != source_root
            || safety.locked.is_some()
            || !matches!(safety.head_ref, manage::HeadRefStatus::Referenced { .. })
        {
            return Err("worktree changed during cleanup".to_owned());
        }
        // Without exclusion flags ls-files reports ignored files as well.
        // Git's own worktree remove check only protects ordinary changes.
        if safety.dirty
            || !git_stdout(&isolated, &["ls-files", "--others", "--directory", "-z"])?.is_empty()
        {
            return Ok(CleanRemoval::RetainedDirty);
        }
        git_stdout(source_root, &["worktree", "remove", "--", isolated_arg])?;
        Ok(CleanRemoval::Removed)
    })();
    if matches!(removal, Ok(CleanRemoval::Removed)) {
        remove_empty_bucket(root);
        return removal;
    }
    // Git interprets an existing destination directory as a parent.
    if matches!(fs::symlink_metadata(root), Err(e) if e.kind() == ErrorKind::NotFound)
        && git_stdout(source_root, &["worktree", "move", "--", isolated_arg, arg]).is_ok()
    {
        return removal;
    }
    let reason = removal
        .err()
        .unwrap_or_else(|| "worktree changed during cleanup".into());
    Err(format!(
        "{reason}. Could not restore worktree from {isolated_arg}"
    ))
}

pub(crate) fn remove_worktree(source_root: &Path, worktree_root: &Path) -> Result<(), String> {
    let git_remove_result = match worktree_root.to_str() {
        Some(root_arg) => {
            git_stdout(source_root, &["worktree", "remove", "--force", root_arg]).map(|_| ())
        }
        None => {
            Err("worktree path is not valid UTF-8. Use a directory with a UTF-8 path.".to_string())
        }
    };

    if git_remove_result.is_ok() {
        remove_empty_bucket(worktree_root);
        if worktree_root.exists() {
            return Err(format!(
                "worktree directory still exists after git worktree remove: {}",
                worktree_root.display()
            ));
        }
        return Ok(());
    }

    let admin_lookup = find_worktree_admin_dirs(source_root, worktree_root);
    let mut fallback_errors = Vec::new();
    if worktree_root.exists() {
        // CoW-cloned dependency trees may contain read-only directories.
        if let Err(err) = cow::make_tree_writable_and_remove(worktree_root) {
            fallback_errors.push(format!("remove {}: {err}", worktree_root.display()));
        }
    }
    match admin_lookup {
        Ok(lookup) => {
            for admin_dir in lookup.verified_dirs {
                if admin_dir.exists() {
                    if let Err(err) = fs::remove_dir_all(&admin_dir) {
                        fallback_errors.push(format!("remove {}: {err}", admin_dir.display()));
                    }
                }
            }
            if let Some(mismatch) = lookup.pointer_mismatch {
                fallback_errors.push(mismatch);
            }
        }
        Err(err) => {
            fallback_errors.push(format!("cannot locate worktree registration: {err}"));
        }
    }
    if worktree_root.exists() {
        fallback_errors.push(format!(
            "worktree directory still exists: {}",
            worktree_root.display()
        ));
    }
    remove_empty_bucket(worktree_root);
    if fallback_errors.is_empty() {
        Ok(())
    } else {
        Err(fallback_errors.join("; "))
    }
}

struct ManagedWorktreeLocation {
    worktree_root: PathBuf,
    relative_subdir: PathBuf,
}

fn parse_managed_worktree_path(
    worktrees_base: &Path,
    candidate: &Path,
) -> Option<ManagedWorktreeLocation> {
    let canon_base = fs::canonicalize(worktrees_base).ok()?;
    let canon_candidate = fs::canonicalize(candidate).ok()?;
    let rel = canon_candidate.strip_prefix(&canon_base).ok()?;
    let mut comps = rel.components();
    let bucket = match comps.next()? {
        std::path::Component::Normal(s) => s.to_str()?,
        _ => return None,
    };
    if bucket.len() != 8 || !bucket.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return None;
    }
    let repo_name = match comps.next()? {
        std::path::Component::Normal(s) => s,
        _ => return None,
    };
    let worktree_root = canon_base.join(bucket).join(repo_name);
    let relative_subdir: PathBuf = comps.collect();
    Some(ManagedWorktreeLocation {
        worktree_root,
        relative_subdir,
    })
}

fn verify_linked_worktree_source_root(worktree_root: &Path) -> Option<PathBuf> {
    let dot_git = worktree_root.join(".git");
    let dot_git_meta = fs::symlink_metadata(&dot_git).ok()?;
    if !dot_git_meta.is_file() || dot_git_meta.file_type().is_symlink() {
        return None;
    }
    let admin_dir = parse_gitdir_file(&dot_git)?;
    if !fs::symlink_metadata(&admin_dir)
        .ok()
        .is_some_and(|meta| meta.is_dir())
    {
        return None;
    }
    let worktrees_dir = admin_dir.parent()?;
    if worktrees_dir.file_name() != Some(std::ffi::OsStr::new("worktrees")) {
        return None;
    }
    let common_dir = fs::canonicalize(worktrees_dir.parent()?).ok()?;
    if common_dir.file_name() != Some(std::ffi::OsStr::new(".git")) {
        return None;
    }
    if !admin_dir_points_to_target(&admin_dir, &canonicalize_root_variants(worktree_root)) {
        return None;
    }
    let source_root = fs::canonicalize(common_dir.parent()?).ok()?;
    if fs::canonicalize(source_root.join(".git")).ok().as_ref() != Some(&common_dir) {
        return None;
    }
    Some(source_root)
}

pub(crate) fn resolve_managed_worktree_origin(
    worktrees_base: &Path,
    candidate: &Path,
) -> Option<PathBuf> {
    let loc = parse_managed_worktree_path(worktrees_base, candidate)?;
    let source_root = verify_linked_worktree_source_root(&loc.worktree_root)?;
    let origin = if loc.relative_subdir.as_os_str().is_empty() {
        source_root.clone()
    } else {
        source_root.join(loc.relative_subdir)
    };
    let canonical_origin = fs::canonicalize(origin).ok()?;
    if !canonical_origin.starts_with(&source_root) {
        return None;
    }
    Some(canonical_origin)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ManagedWorktreeCleanup {
    NotManaged,
    StillReferenced,
    Removed(PathBuf),
    RetainedLocked {
        root: PathBuf,
        reason: Option<String>,
    },
    RetainedDirty {
        root: PathBuf,
        unreferenced_head_sha: Option<String>,
    },
    RetainedUnreferencedCommits {
        root: PathBuf,
        head_sha: String,
    },
    RetainedUnverifiable {
        root: PathBuf,
        reason: String,
    },
    RemoveFailed {
        root: PathBuf,
        error: String,
    },
}

pub(crate) fn cleanup_managed_worktree_for_deleted_session(
    session_path: &Path,
    session_cwd: &Path,
) -> ManagedWorktreeCleanup {
    let Ok(tandrio_dir) = crate::session_ui::tandrio_dir_for_session_path(session_path) else {
        return ManagedWorktreeCleanup::NotManaged;
    };
    let worktrees_base = tandrio_dir.join("worktrees");
    let Some(loc) = parse_managed_worktree_path(&worktrees_base, session_cwd) else {
        return ManagedWorktreeCleanup::NotManaged;
    };
    let safety = match manage::inspect_verified_worktree_safety(&loc.worktree_root) {
        Ok(safety) => safety,
        Err(reason) => {
            return ManagedWorktreeCleanup::RetainedUnverifiable {
                root: loc.worktree_root,
                reason,
            };
        }
    };
    match manage::find_owner_sessions_for_worktree(
        &tandrio_dir,
        &loc.worktree_root,
        Some(session_path),
        None,
    ) {
        Ok(owners) if !owners.is_empty() => return ManagedWorktreeCleanup::StillReferenced,
        Ok(_) => {}
        Err(reason) => {
            return ManagedWorktreeCleanup::RetainedUnverifiable {
                root: loc.worktree_root,
                reason,
            };
        }
    }
    if let Some(reason) = safety.locked {
        return ManagedWorktreeCleanup::RetainedLocked {
            root: loc.worktree_root,
            reason: (!reason.is_empty()).then_some(reason),
        };
    }
    let unreferenced_head_sha = match &safety.head_ref {
        manage::HeadRefStatus::Unreferenced { head_sha } => Some(head_sha.clone()),
        _ => None,
    };
    if safety.dirty {
        return ManagedWorktreeCleanup::RetainedDirty {
            root: loc.worktree_root,
            unreferenced_head_sha,
        };
    }
    match safety.head_ref {
        manage::HeadRefStatus::Referenced { .. } => {}
        manage::HeadRefStatus::Unreferenced { head_sha } => {
            return ManagedWorktreeCleanup::RetainedUnreferencedCommits {
                root: loc.worktree_root,
                head_sha,
            };
        }
        manage::HeadRefStatus::Unknown { reason } => {
            return ManagedWorktreeCleanup::RetainedUnverifiable {
                root: loc.worktree_root,
                reason,
            };
        }
    }
    match remove_clean_worktree(&safety.source_root, &loc.worktree_root) {
        Ok(CleanRemoval::Removed) => ManagedWorktreeCleanup::Removed(loc.worktree_root),
        Ok(CleanRemoval::RetainedDirty) => ManagedWorktreeCleanup::RetainedDirty {
            root: loc.worktree_root,
            unreferenced_head_sha: None,
        },
        Err(error) => ManagedWorktreeCleanup::RemoveFailed {
            root: loc.worktree_root,
            error,
        },
    }
}

pub(crate) fn format_managed_worktree_cleanup_warning(
    outcome: &ManagedWorktreeCleanup,
) -> Option<String> {
    match outcome {
        ManagedWorktreeCleanup::NotManaged
        | ManagedWorktreeCleanup::StillReferenced
        | ManagedWorktreeCleanup::Removed(_) => None,
        ManagedWorktreeCleanup::RetainedLocked { root, reason } => {
            let quoted = shell_quote_path(root);
            let reason_note = match reason {
                Some(r) => format!("worktree is locked by git: {r}"),
                None => "worktree is locked by git".to_string(),
            };
            Some(format!(
                "retained worktree {} ({reason_note}); unlock with `git worktree unlock {quoted}` or remove with `git worktree remove {quoted}`",
                root.display()
            ))
        }
        ManagedWorktreeCleanup::RetainedDirty {
            root,
            unreferenced_head_sha,
        } => {
            let quoted = shell_quote_path(root);
            if let Some(head_sha) = unreferenced_head_sha {
                let short = &head_sha[..head_sha.len().min(12)];
                Some(format!(
                    "retained worktree {} (has uncommitted changes and detached commit {short} is not on any branch); rescue with `git -C {quoted} branch rescue-{short}` or remove with `git worktree remove {quoted}`",
                    root.display()
                ))
            } else {
                Some(format!(
                    "retained worktree {} (has uncommitted changes); remove manually with `git worktree remove {quoted}`",
                    root.display()
                ))
            }
        }
        ManagedWorktreeCleanup::RetainedUnreferencedCommits { root, head_sha } => Some(format!(
            "retained worktree {} (detached commit {} is not on any branch); rescue with `git -C {} branch <name>` or remove with `git worktree remove {}`",
            root.display(),
            &head_sha[..head_sha.len().min(12)],
            shell_quote_path(root),
            shell_quote_path(root)
        )),
        ManagedWorktreeCleanup::RetainedUnverifiable { root, reason } => Some(format!(
            "retained worktree {} ({reason}); remove manually with `git worktree remove {}`",
            root.display(),
            shell_quote_path(root)
        )),
        ManagedWorktreeCleanup::RemoveFailed { root, error } => Some(format!(
            "failed to remove worktree {}: {error}; remove manually with `git worktree remove {}`",
            root.display(),
            shell_quote_path(root)
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_git_repo(dir: &Path) {
        git_stdout(dir, &["init"]).expect("git init");
        git_stdout(dir, &["config", "user.name", "Test User"]).expect("git user.name");
        git_stdout(dir, &["config", "user.email", "test@example.com"]).expect("git user.email");
    }

    #[test]
    fn is_git_repo_detects_plain_vs_git_dir() {
        let temp = tempfile::tempdir().unwrap();
        assert!(!is_git_repo(temp.path()));
        init_git_repo(temp.path());
        assert!(is_git_repo(temp.path()));
    }

    #[test]
    fn create_detached_worktree_creates_clean_checkout_and_preserves_subdir() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("my-repo");
        let sub = repo.join("crates").join("app");
        fs::create_dir_all(&sub).unwrap();
        init_git_repo(&repo);
        fs::write(repo.join("tracked.txt"), "committed\n").unwrap();
        fs::write(sub.join("lib.rs"), "pub fn ok() {}\n").unwrap();
        git_stdout(&repo, &["add", "."]).unwrap();
        git_stdout(&repo, &["commit", "-m", "initial"]).unwrap();
        let expected_head = git_stdout(&repo, &["rev-parse", "HEAD"]).unwrap();

        // Dirty tracked + untracked files must NOT be carried over.
        fs::write(repo.join("tracked.txt"), "dirty\n").unwrap();
        fs::write(repo.join("untracked.txt"), "scratch\n").unwrap();

        let base = temp.path().join("worktrees");
        let created = create_detached_worktree(&base, &sub).expect("create worktree");
        assert_eq!(created.head_sha, expected_head);
        assert!(created.root.starts_with(fs::canonicalize(&base).unwrap()));
        assert_eq!(created.root.file_name().unwrap(), "my-repo");
        assert_eq!(created.cwd, created.root.join("crates").join("app"));
        assert_eq!(
            fs::read_to_string(created.root.join("tracked.txt")).unwrap(),
            "committed\n"
        );
        assert!(!created.root.join("untracked.txt").exists());
        assert_eq!(
            fs::read_to_string(repo.join("tracked.txt")).unwrap(),
            "dirty\n"
        );
        assert!(repo.join("untracked.txt").exists());
        assert_eq!(
            git_stdout(&created.root, &["rev-parse", "HEAD"]).unwrap(),
            expected_head
        );

        let bucket = created.root.parent().unwrap().to_path_buf();
        remove_worktree(&created.source_root, &created.root).expect("remove worktree");
        assert!(!created.root.exists());
        assert!(!bucket.exists(), "empty bucket should be removed");
        let list = git_stdout(&repo, &["worktree", "list", "--porcelain"]).unwrap();
        assert!(
            !list.contains(&created.root.display().to_string()),
            "{list}"
        );
    }

    #[test]
    fn create_detached_worktree_fails_on_unborn_repo_without_leaving_bucket() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("empty-repo");
        fs::create_dir_all(&repo).unwrap();
        init_git_repo(&repo);
        let base = temp.path().join("worktrees");
        let err = create_detached_worktree(&base, &repo).expect_err("unborn repo must fail");
        assert!(err.contains("no commits"), "{err}");
        if base.exists() {
            assert_eq!(fs::read_dir(&base).unwrap().count(), 0);
        }
    }

    #[test]
    fn create_detached_worktree_fails_on_untracked_subdir_without_leaving_bucket() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let untracked_sub = repo.join("scratch-dir");
        fs::create_dir_all(&untracked_sub).unwrap();
        init_git_repo(&repo);
        fs::write(repo.join("tracked.txt"), "committed\n").unwrap();
        git_stdout(&repo, &["add", "tracked.txt"]).unwrap();
        git_stdout(&repo, &["commit", "-m", "initial"]).unwrap();

        let base = temp.path().join("worktrees");
        let err = create_detached_worktree(&base, &untracked_sub)
            .expect_err("untracked subdir must fail");
        assert!(err.contains("worktree missing working directory"), "{err}");
        if base.exists() {
            assert_eq!(fs::read_dir(&base).unwrap().count(), 0);
        }
        let list = git_stdout(&repo, &["worktree", "list", "--porcelain"]).unwrap();
        assert!(!list.contains(&base.display().to_string()), "{list}");
    }

    #[test]
    fn remove_worktree_fallback_removes_only_target_and_preserves_other_missing_worktrees() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        init_git_repo(&repo);
        fs::write(repo.join("tracked.txt"), "committed\n").unwrap();
        git_stdout(&repo, &["add", "tracked.txt"]).unwrap();
        git_stdout(&repo, &["commit", "-m", "initial"]).unwrap();

        // Create an unrelated worktree whose checkout directory goes missing (simulating unmounted disk).
        let other_base = temp.path().join("other-worktrees");
        let other = create_detached_worktree(&other_base, &repo).expect("create other worktree");
        fs::remove_dir_all(&other.root).unwrap();
        let other_admin_dirs = find_worktree_admin_dirs(&repo, &other.root)
            .expect("locate other admin dir")
            .verified_dirs;
        assert_eq!(other_admin_dirs.len(), 1);
        assert!(other_admin_dirs[0].is_dir());

        // Create target worktree and corrupt its .git link so `git worktree remove` fails and hits fallback.
        let target_base = temp.path().join("target-worktrees");
        let target = create_detached_worktree(&target_base, &repo).expect("create target worktree");
        let target_admin_dirs = find_worktree_admin_dirs(&repo, &target.root)
            .expect("locate target admin dir")
            .verified_dirs;
        assert_eq!(target_admin_dirs.len(), 1);
        fs::write(target.root.join(".git"), "broken gitdir\n").unwrap();

        remove_worktree(&repo, &target.root).expect("targeted fallback cleanup should succeed");
        assert!(!target.root.exists());
        assert!(
            !target_admin_dirs[0].exists(),
            "target admin dir must be removed"
        );
        assert!(
            other_admin_dirs[0].is_dir(),
            "unrelated missing worktree admin dir must NOT be pruned"
        );
    }

    #[test]
    fn remove_worktree_fallback_preserves_other_worktree_when_dot_git_points_to_it() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        init_git_repo(&repo);
        fs::write(repo.join("tracked.txt"), "committed\n").unwrap();
        git_stdout(&repo, &["add", "tracked.txt"]).unwrap();
        git_stdout(&repo, &["commit", "-m", "initial"]).unwrap();

        let other_base = temp.path().join("other-worktrees");
        let other = create_detached_worktree(&other_base, &repo).expect("create other worktree");
        let other_admin_dirs = find_worktree_admin_dirs(&repo, &other.root)
            .expect("locate other admin dir")
            .verified_dirs;
        assert_eq!(other_admin_dirs.len(), 1);
        let other_admin_dir = &other_admin_dirs[0];

        let target_base = temp.path().join("target-worktrees");
        let target = create_detached_worktree(&target_base, &repo).expect("create target worktree");
        let target_admin_dirs = find_worktree_admin_dirs(&repo, &target.root)
            .expect("locate target admin dir")
            .verified_dirs;
        assert_eq!(target_admin_dirs.len(), 1);

        // Point target/.git at other's admin dir (make it malformed for `git worktree remove`
        // or point directly to a valid foreign admin dir so git worktree remove or fallback triggers).
        // Even if `git worktree remove` refuses because the gitdir file points elsewhere or is unremovable:
        // first ensure `git worktree remove` fails by removing target's gitdir or pointing to foreign admin dir + invalidating something?
        // Actually `git worktree remove` fails if target/.git points to another worktree whose gitdir doesn't match! Let's assert directly.
        fs::write(
            target.root.join(".git"),
            format!("gitdir: {}\n", other_admin_dir.display()),
        )
        .unwrap();

        let err = remove_worktree(&repo, &target.root)
            .expect_err("pointer mismatch must be reported as unconfirmed cleanup");
        assert!(
            err.contains("does not point back"),
            "unexpected error: {err}"
        );
        assert!(!target.root.exists(), "target checkout should be deleted");
        assert!(
            !target_admin_dirs[0].exists(),
            "target's own verified admin dir should be removed"
        );
        assert!(
            other_admin_dir.is_dir(),
            "foreign worktree admin dir referenced by corrupted .git MUST be preserved"
        );
        assert!(other.root.is_dir(), "foreign worktree checkout must remain");
        git_stdout(&other.root, &["status", "--short"])
            .expect("foreign worktree must remain functional");
    }

    #[test]
    fn remove_worktree_reports_error_when_registration_cleanup_is_unconfirmed() {
        let temp = tempfile::tempdir().unwrap();
        let missing_repo = temp.path().join("not-a-repo");
        fs::create_dir_all(&missing_repo).unwrap();
        let wt_dir = temp.path().join("bucket").join("wt");
        fs::create_dir_all(&wt_dir).unwrap();

        let err = remove_worktree(&missing_repo, &wt_dir)
            .expect_err("unconfirmed git registration cleanup must return Err");
        assert!(
            err.contains("cannot locate worktree registration"),
            "unexpected error: {err}"
        );
        assert!(!wt_dir.exists());
    }

    #[test]
    fn is_git_dirty_detects_tracked_and_untracked_changes() {
        let temp = tempfile::tempdir().unwrap();
        assert!(!is_git_dirty(temp.path()));

        let repo = temp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        init_git_repo(&repo);
        fs::write(repo.join("tracked.txt"), "v1\n").unwrap();
        git_stdout(&repo, &["add", "tracked.txt"]).unwrap();
        git_stdout(&repo, &["commit", "-m", "initial"]).unwrap();
        assert!(!is_git_dirty(&repo));

        fs::write(repo.join("tracked.txt"), "v2\n").unwrap();
        assert!(is_git_dirty(&repo));
        git_stdout(&repo, &["checkout", "--", "tracked.txt"]).unwrap();
        assert!(!is_git_dirty(&repo));

        fs::write(repo.join("untracked.txt"), "hi\n").unwrap();
        assert!(is_git_dirty(&repo));
    }

    #[test]
    fn resolve_managed_worktree_origin_verifies_bidirectional_link_and_subdirs() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let sub = repo.join("crates").join("app");
        fs::create_dir_all(&sub).unwrap();
        init_git_repo(&repo);
        fs::write(sub.join("lib.rs"), "pub fn a() {}\n").unwrap();
        git_stdout(&repo, &["add", "."]).unwrap();
        git_stdout(&repo, &["commit", "-m", "init"]).unwrap();

        let base = temp.path().join("worktrees");
        let created = create_detached_worktree(&base, &sub).expect("create worktree");
        let canon_repo = fs::canonicalize(&repo).unwrap();
        let canon_sub = fs::canonicalize(&sub).unwrap();

        assert_eq!(
            resolve_managed_worktree_origin(&base, &created.root),
            Some(canon_repo.clone())
        );
        assert_eq!(
            resolve_managed_worktree_origin(&base, &created.cwd),
            Some(canon_sub)
        );
        assert_eq!(resolve_managed_worktree_origin(&base, &canon_repo), None);

        // Wrong bucket length is ignored even with valid worktree.
        assert_eq!(
            resolve_managed_worktree_origin(&temp.path().join("other"), &created.root),
            None
        );

        // Forged .git pointer to real repo admin dir without reverse link is rejected.
        let forged_root = base.join("1234abcd").join("forged");
        fs::create_dir_all(&forged_root).unwrap();
        let real_admin_dirs = find_worktree_admin_dirs(&repo, &created.root)
            .unwrap()
            .verified_dirs;
        fs::write(
            forged_root.join(".git"),
            format!("gitdir: {}\n", real_admin_dirs[0].display()),
        )
        .unwrap();
        assert_eq!(resolve_managed_worktree_origin(&base, &forged_root), None);

        #[cfg(unix)]
        {
            let outside_trusted = temp.path().join("outside-trusted");
            fs::create_dir_all(&outside_trusted).unwrap();
            std::os::unix::fs::symlink(&outside_trusted, repo.join("escape-link")).unwrap();
            fs::create_dir_all(created.root.join("escape-link")).unwrap();
            assert_eq!(
                resolve_managed_worktree_origin(&base, &created.root.join("escape-link")),
                None
            );
        }

        remove_worktree(&created.source_root, &created.root).unwrap();
    }

    #[test]
    fn cleanup_managed_worktree_respects_siblings_dirty_and_detached_commits() {
        let temp = tempfile::tempdir().unwrap();
        let storage_root = temp.path().join("storage");
        let repo = temp.path().join("my-repo");
        fs::create_dir_all(&repo).unwrap();
        init_git_repo(&repo);
        fs::write(repo.join("a.txt"), "v1\n").unwrap();
        git_stdout(&repo, &["add", "."]).unwrap();
        git_stdout(&repo, &["commit", "-m", "init"]).unwrap();

        let worktrees_base = storage_root.join(".tandrio").join("worktrees");
        let wt1 = create_detached_worktree(&worktrees_base, &repo).unwrap();
        let session_dir = storage_root.join(".tandrio").join("sessions").join("hash1");
        fs::create_dir_all(&session_dir).unwrap();
        let s1 = session_dir.join("s1.jsonl");
        let s2 = session_dir.join("s2.jsonl");
        fs::write(&s2, "{}\n").unwrap();

        // Still referenced by sibling s2.jsonl -> retained quietly.
        assert_eq!(
            cleanup_managed_worktree_for_deleted_session(&s1, &wt1.cwd),
            ManagedWorktreeCleanup::StillReferenced
        );
        assert!(wt1.root.is_dir());

        // Remove sibling -> only rewind sidecar left -> clean worktree is removed.
        fs::remove_file(&s2).unwrap();
        fs::write(session_dir.join("s1.rewind.jsonl"), "{}\n").unwrap();
        assert_eq!(
            cleanup_managed_worktree_for_deleted_session(&s1, &wt1.cwd),
            ManagedWorktreeCleanup::Removed(wt1.root.clone())
        );
        assert!(!wt1.root.exists());

        // Dirty worktree is retained with warning.
        let wt2 = create_detached_worktree(&worktrees_base, &repo).unwrap();
        let session_dir2 = storage_root.join(".tandrio").join("sessions").join("hash2");
        fs::create_dir_all(&session_dir2).unwrap();
        let s3 = session_dir2.join("s3.jsonl");
        fs::write(wt2.root.join("untracked.txt"), "wip\n").unwrap();
        let outcome = cleanup_managed_worktree_for_deleted_session(&s3, &wt2.cwd);
        assert_eq!(
            outcome,
            ManagedWorktreeCleanup::RetainedDirty {
                root: wt2.root.clone(),
                unreferenced_head_sha: None,
            }
        );
        let warning = format_managed_worktree_cleanup_warning(&outcome).unwrap();
        assert!(warning.contains("git worktree remove"), "{warning}");
        assert!(wt2.root.is_dir());
        remove_worktree(&wt2.source_root, &wt2.root).unwrap();

        // Locked worktree is retained with unlock warning.
        let wt_locked = create_detached_worktree(&worktrees_base, &repo).unwrap();
        let locked_arg = wt_locked.root.to_str().unwrap().to_string();
        git_stdout(
            &repo,
            &["worktree", "lock", "--reason", "hold", &locked_arg],
        )
        .unwrap();
        let session_dir_lock = storage_root
            .join(".tandrio")
            .join("sessions")
            .join("hash_lock");
        fs::create_dir_all(&session_dir_lock).unwrap();
        let s_lock = session_dir_lock.join("s_lock.jsonl");
        let lock_outcome = cleanup_managed_worktree_for_deleted_session(&s_lock, &wt_locked.cwd);
        assert_eq!(
            lock_outcome,
            ManagedWorktreeCleanup::RetainedLocked {
                root: wt_locked.root.clone(),
                reason: Some("hold".into()),
            }
        );
        let lock_warning = format_managed_worktree_cleanup_warning(&lock_outcome).unwrap();
        assert!(
            lock_warning.contains("git worktree unlock"),
            "{lock_warning}"
        );
        assert!(wt_locked.root.is_dir());
        git_stdout(&repo, &["worktree", "unlock", &locked_arg]).unwrap();
        remove_worktree(&wt_locked.source_root, &wt_locked.root).unwrap();

        // Combined dirty + unreferenced detached commit surfaces rescue branch command too.
        let wt_combo = create_detached_worktree(&worktrees_base, &repo).unwrap();
        fs::write(wt_combo.root.join("a.txt"), "v2-combo\n").unwrap();
        git_stdout(&wt_combo.root, &["add", "a.txt"]).unwrap();
        git_stdout(&wt_combo.root, &["commit", "-m", "combo"]).unwrap();
        let combo_sha = git_stdout(&wt_combo.root, &["rev-parse", "HEAD"]).unwrap();
        fs::write(wt_combo.root.join("wip.txt"), "dirty\n").unwrap();
        let session_dir_combo = storage_root
            .join(".tandrio")
            .join("sessions")
            .join("hash_combo");
        fs::create_dir_all(&session_dir_combo).unwrap();
        let s_combo = session_dir_combo.join("s_combo.jsonl");
        let combo_outcome = cleanup_managed_worktree_for_deleted_session(&s_combo, &wt_combo.cwd);
        assert_eq!(
            combo_outcome,
            ManagedWorktreeCleanup::RetainedDirty {
                root: wt_combo.root.clone(),
                unreferenced_head_sha: Some(combo_sha),
            }
        );
        let combo_warning = format_managed_worktree_cleanup_warning(&combo_outcome).unwrap();
        assert!(combo_warning.contains("branch rescue-"), "{combo_warning}");
        assert!(
            combo_warning.contains("git worktree remove"),
            "{combo_warning}"
        );
        remove_worktree(&wt_combo.source_root, &wt_combo.root).unwrap();

        // Unreferenced detached commit is retained until pointed to by a branch.
        let wt3 = create_detached_worktree(&worktrees_base, &repo).unwrap();
        let session_dir3 = storage_root.join(".tandrio").join("sessions").join("hash3");
        fs::create_dir_all(&session_dir3).unwrap();
        let s4 = session_dir3.join("s4.jsonl");
        fs::write(wt3.root.join("a.txt"), "v2\n").unwrap();
        git_stdout(&wt3.root, &["add", "a.txt"]).unwrap();
        git_stdout(&wt3.root, &["commit", "-m", "detached"]).unwrap();
        let detached_sha = git_stdout(&wt3.root, &["rev-parse", "HEAD"]).unwrap();

        let outcome = cleanup_managed_worktree_for_deleted_session(&s4, &wt3.cwd);
        assert_eq!(
            outcome,
            ManagedWorktreeCleanup::RetainedUnreferencedCommits {
                root: wt3.root.clone(),
                head_sha: detached_sha,
            }
        );
        let warning = format_managed_worktree_cleanup_warning(&outcome).unwrap();
        assert!(warning.contains("detached commit"), "{warning}");
        assert!(warning.contains("branch"), "{warning}");
        assert!(wt3.root.is_dir());

        // Creating a branch on that commit makes it safe to clean up.
        git_stdout(&wt3.root, &["branch", "save-work"]).unwrap();
        assert_eq!(
            cleanup_managed_worktree_for_deleted_session(&s4, &wt3.cwd),
            ManagedWorktreeCleanup::Removed(wt3.root.clone())
        );
        assert!(!wt3.root.exists());

        // Deleting a subdir session retains the worktree while a root-level session remains.
        let sub_dir = repo.join("nested");
        fs::create_dir_all(&sub_dir).unwrap();
        fs::write(sub_dir.join("s.txt"), "sub\n").unwrap();
        git_stdout(&repo, &["add", "nested"]).unwrap();
        git_stdout(&repo, &["commit", "-m", "add nested"]).unwrap();
        let wt4 = create_detached_worktree(&worktrees_base, &sub_dir).unwrap();
        let root_hash = chat::cwd_hash(&wt4.root).unwrap();
        let sub_hash = chat::cwd_hash(&wt4.cwd).unwrap();
        let root_sessions_dir = storage_root
            .join(".tandrio")
            .join("sessions")
            .join(root_hash);
        let sub_sessions_dir = storage_root
            .join(".tandrio")
            .join("sessions")
            .join(sub_hash);
        fs::create_dir_all(&root_sessions_dir).unwrap();
        fs::create_dir_all(&sub_sessions_dir).unwrap();
        let root_session = root_sessions_dir.join("root.jsonl");
        let sub_session = sub_sessions_dir.join("sub.jsonl");
        fs::write(&root_session, "{}\n").unwrap();
        assert_eq!(
            cleanup_managed_worktree_for_deleted_session(&sub_session, &wt4.cwd),
            ManagedWorktreeCleanup::StillReferenced
        );
        assert!(wt4.root.is_dir());
        fs::remove_file(&root_session).unwrap();
        assert_eq!(
            cleanup_managed_worktree_for_deleted_session(&sub_session, &wt4.cwd),
            ManagedWorktreeCleanup::Removed(wt4.root.clone())
        );
        assert!(!wt4.root.exists());
    }

    #[test]
    fn cleanup_rechecks_ignored_files_after_isolating_the_worktree() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("source");
        fs::create_dir(&repo).unwrap();
        init_git_repo(&repo);
        fs::write(repo.join(".gitignore"), ".env.local\n").unwrap();
        git_stdout(&repo, &["add", ".gitignore"]).unwrap();
        git_stdout(&repo, &["commit", "-m", "init"]).unwrap();
        let wt = create_detached_worktree(&temp.path().join("worktrees"), &repo).unwrap();
        assert!(
            !manage::inspect_verified_worktree_safety(&wt.root)
                .unwrap()
                .dirty
        );
        // A writer finishes after the caller's last safety check.
        fs::write(wt.root.join(".env.local"), "late").unwrap();
        assert_eq!(
            remove_clean_worktree(&wt.source_root, &wt.root).unwrap(),
            CleanRemoval::RetainedDirty
        );
        assert_eq!(fs::read(wt.root.join(".env.local")).unwrap(), b"late");
        assert!(
            manage::inspect_verified_worktree_safety(&wt.root)
                .unwrap()
                .dirty
        );
        fs::remove_file(wt.root.join(".env.local")).unwrap();
        remove_clean_worktree(&wt.source_root, &wt.root).unwrap();
        assert!(!wt.root.exists());
    }

    #[test]
    fn cleanup_managed_worktree_retains_ignored_local_files() {
        let temp = tempfile::tempdir().unwrap();
        let storage_root = temp.path().join("storage");
        let repo = temp.path().join("my-repo");
        fs::create_dir_all(&repo).unwrap();
        init_git_repo(&repo);
        fs::write(repo.join(".gitignore"), ".env.local\ndata/\n").unwrap();
        fs::write(repo.join("tracked.txt"), "tracked\n").unwrap();
        git_stdout(&repo, &["add", "."]).unwrap();
        git_stdout(&repo, &["commit", "-m", "init"]).unwrap();

        let worktrees_base = storage_root.join(".tandrio").join("worktrees");
        let worktree = create_detached_worktree(&worktrees_base, &repo).unwrap();
        fs::write(worktree.root.join(".env.local"), "secret\n").unwrap();
        fs::create_dir_all(worktree.root.join("data")).unwrap();
        fs::write(worktree.root.join("data/local.db"), "database\n").unwrap();
        let session_dir = storage_root.join(".tandrio").join("sessions").join("hash");
        fs::create_dir_all(&session_dir).unwrap();
        let session = session_dir.join("session.jsonl");

        let outcome = cleanup_managed_worktree_for_deleted_session(&session, &worktree.cwd);

        assert_eq!(
            outcome,
            ManagedWorktreeCleanup::RetainedDirty {
                root: worktree.root.clone(),
                unreferenced_head_sha: None,
            }
        );
        assert!(worktree.root.join(".env.local").is_file());
        assert!(worktree.root.join("data/local.db").is_file());
        fs::remove_file(worktree.root.join(".env.local")).unwrap();
        for dry_run in [true, false] {
            let report = prune_managed_worktrees(&storage_root.join(".tandrio"), dry_run).unwrap();
            assert_eq!(report.retained.len(), 1);
            assert!(report.would_remove.is_empty() && report.removed.is_empty());
            assert_eq!(
                fs::read(worktree.root.join("data/local.db")).unwrap(),
                b"database\n"
            );
        }
        remove_worktree(&worktree.source_root, &worktree.root).unwrap();
    }
}
