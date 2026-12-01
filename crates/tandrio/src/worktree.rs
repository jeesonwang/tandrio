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
    let repo_name = source_root
        .file_name()
        .ok_or_else(|| "repository root has no directory name".to_string())?;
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
}
