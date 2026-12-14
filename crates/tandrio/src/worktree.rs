use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CreatedWorktree {
    pub(crate) root: PathBuf,
    pub(crate) cwd: PathBuf,
    pub(crate) source_root: PathBuf,
    pub(crate) head_sha: String,
}

fn git_stdout(dir: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .map_err(|err| format!("failed to run git: {err}"))?;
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
    Err("could not allocate unique worktree directory".to_string())
}

fn remove_empty_bucket(worktree_root: &Path) {
    if let Some(bucket) = worktree_root.parent() {
        let _ = fs::remove_dir(bucket);
    }
}

pub(crate) fn create_detached_worktree(
    worktree_base: &Path,
    source_cwd: &Path,
) -> Result<CreatedWorktree, String> {
    let source_cwd = fs::canonicalize(source_cwd)
        .map_err(|err| format!("cannot resolve {}: {err}", source_cwd.display()))?;
    let toplevel = git_stdout(&source_cwd, &["rev-parse", "--show-toplevel"])
        .map_err(|err| format!("cannot create worktree: not in a git repository ({err})"))?;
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
    .map_err(|err| format!("cannot create worktree: repository has no commits ({err})"))?;

    let bucket = allocate_bucket(worktree_base)?;
    let root = bucket.join(repo_name);
    let Some(root_arg) = root.to_str() else {
        let _ = fs::remove_dir(&bucket);
        return Err("worktree path is not valid UTF-8".to_string());
    };
    if let Err(err) = git_stdout(
        &source_root,
        &["worktree", "add", "--detach", root_arg, &head_sha],
    ) {
        return Err(append_cleanup_error(
            format!("cannot create git worktree: {err}"),
            remove_worktree(&source_root, &root),
        ));
    }

    let canonical_root = match fs::canonicalize(&root) {
        Ok(path) => path,
        Err(err) => {
            return Err(append_cleanup_error(
                format!("cannot resolve created worktree: {err}"),
                remove_worktree(&source_root, &root),
            ));
        }
    };
    let cwd = canonical_root.join(relative_cwd);
    let canonical_cwd = match fs::canonicalize(&cwd) {
        Ok(path) if path.is_dir() && path.starts_with(&canonical_root) => path,
        Ok(_) => {
            return Err(append_cleanup_error(
                format!(
                    "worktree subdirectory {} escapes checkout root",
                    relative_cwd.display()
                ),
                remove_worktree(&source_root, &canonical_root),
            ));
        }
        Err(err) => {
            return Err(append_cleanup_error(
                format!(
                    "worktree missing working directory {}: {err}",
                    relative_cwd.display()
                ),
                remove_worktree(&source_root, &canonical_root),
            ));
        }
    };

    Ok(CreatedWorktree {
        root: canonical_root,
        cwd: canonical_cwd,
        source_root,
        head_sha,
    })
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

pub(crate) fn remove_worktree(source_root: &Path, worktree_root: &Path) -> Result<(), String> {
    let git_remove_result = match worktree_root.to_str() {
        Some(root_arg) => {
            git_stdout(source_root, &["worktree", "remove", "--force", root_arg]).map(|_| ())
        }
        None => Err("worktree path is not valid UTF-8".to_string()),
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
        if let Err(err) = fs::remove_dir_all(worktree_root) {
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
    RetainedDirty { root: PathBuf },
    RetainedUnreferencedCommits { root: PathBuf, head_sha: String },
    RetainedUnverifiable { root: PathBuf, reason: String },
    RemoveFailed { root: PathBuf, error: String },
}

fn dir_has_other_session_files(
    dir: &Path,
    exclude_file_name: Option<&std::ffi::OsStr>,
) -> Result<bool, String> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(format!("read session directory {}: {err}", dir.display())),
    };
    for entry in entries {
        let entry =
            entry.map_err(|err| format!("read session directory {}: {err}", dir.display()))?;
        let path = entry.path();
        if exclude_file_name.is_some_and(|excluded| path.file_name() == Some(excluded)) {
            continue;
        }
        if !entry.file_type().is_ok_and(|ft| ft.is_file()) {
            continue;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if name.ends_with(".jsonl") && !name.ends_with(".rewind.jsonl") {
            return Ok(true);
        }
    }
    Ok(false)
}

fn has_other_session_files(
    session_path: &Path,
    tandrio_dir: &Path,
    loc: &ManagedWorktreeLocation,
) -> Result<bool, String> {
    if let Some(parent) = session_path.parent() {
        if dir_has_other_session_files(parent, session_path.file_name())? {
            return Ok(true);
        }
    }
    if !loc.relative_subdir.as_os_str().is_empty() {
        let root_hash = chat::cwd_hash(&loc.worktree_root)
            .map_err(|err| format!("compute worktree root hash: {err}"))?;
        let root_sessions_dir = tandrio_dir.join("sessions").join(root_hash);
        if dir_has_other_session_files(&root_sessions_dir, None)? {
            return Ok(true);
        }
    }
    Ok(false)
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
    let Some(source_root) = verify_linked_worktree_source_root(&loc.worktree_root) else {
        return ManagedWorktreeCleanup::RetainedUnverifiable {
            root: loc.worktree_root,
            reason: "cannot verify source repository registration".into(),
        };
    };
    match has_other_session_files(session_path, &tandrio_dir, &loc) {
        Ok(true) => return ManagedWorktreeCleanup::StillReferenced,
        Ok(false) => {}
        Err(reason) => {
            return ManagedWorktreeCleanup::RetainedUnverifiable {
                root: loc.worktree_root,
                reason,
            };
        }
    }
    match git_stdout(
        &loc.worktree_root,
        &["status", "--porcelain", "--untracked-files=normal"],
    ) {
        Ok(status) if !status.is_empty() => {
            return ManagedWorktreeCleanup::RetainedDirty {
                root: loc.worktree_root,
            };
        }
        Ok(_) => {}
        Err(reason) => {
            return ManagedWorktreeCleanup::RetainedUnverifiable {
                root: loc.worktree_root,
                reason,
            };
        }
    }
    let head_sha = match git_stdout(
        &loc.worktree_root,
        &["rev-parse", "--verify", "--end-of-options", "HEAD^{commit}"],
    ) {
        Ok(sha) => sha,
        Err(reason) => {
            return ManagedWorktreeCleanup::RetainedUnverifiable {
                root: loc.worktree_root,
                reason,
            };
        }
    };
    match git_stdout(
        &loc.worktree_root,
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
        Ok(refs) if refs.is_empty() => {
            return ManagedWorktreeCleanup::RetainedUnreferencedCommits {
                root: loc.worktree_root,
                head_sha,
            };
        }
        Ok(_) => {}
        Err(reason) => {
            return ManagedWorktreeCleanup::RetainedUnverifiable {
                root: loc.worktree_root,
                reason,
            };
        }
    }
    match remove_worktree(&source_root, &loc.worktree_root) {
        Ok(()) => ManagedWorktreeCleanup::Removed(loc.worktree_root),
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
        ManagedWorktreeCleanup::RetainedDirty { root } => Some(format!(
            "retained worktree {} (has uncommitted changes); remove manually with `git worktree remove {}`",
            root.display(),
            shell_quote_path(root)
        )),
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
                root: wt2.root.clone()
            }
        );
        let warning = format_managed_worktree_cleanup_warning(&outcome).unwrap();
        assert!(warning.contains("git worktree remove"), "{warning}");
        assert!(wt2.root.is_dir());
        remove_worktree(&wt2.source_root, &wt2.root).unwrap();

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
}
