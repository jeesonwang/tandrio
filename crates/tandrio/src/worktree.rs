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
    fs::create_dir_all(worktree_base)
        .map_err(|err| format!("cannot create worktree base {}: {err}", worktree_base.display()))?;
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
        let _ = remove_worktree(&source_root, &root);
        return Err(format!("cannot create git worktree: {err}"));
    }

    let canonical_root = match fs::canonicalize(&root) {
        Ok(path) => path,
        Err(err) => {
            let _ = remove_worktree(&source_root, &root);
            return Err(format!("cannot resolve created worktree: {err}"));
        }
    };
    let cwd = canonical_root.join(relative_cwd);
    let canonical_cwd = match fs::canonicalize(&cwd) {
        Ok(path) if path.is_dir() && path.starts_with(&canonical_root) => path,
        Ok(_) => {
            let _ = remove_worktree(&source_root, &canonical_root);
            return Err(format!(
                "worktree subdirectory {} escapes checkout root",
                relative_cwd.display()
            ));
        }
        Err(err) => {
            let _ = remove_worktree(&source_root, &canonical_root);
            return Err(format!(
                "worktree missing working directory {}: {err}",
                relative_cwd.display()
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

pub(crate) fn remove_worktree(source_root: &Path, worktree_root: &Path) -> Result<(), String> {
    let mut errors = Vec::new();
    let mut git_removed = false;
    if let Some(root_arg) = worktree_root.to_str() {
        match git_stdout(source_root, &["worktree", "remove", "--force", root_arg]) {
            Ok(_) => git_removed = true,
            Err(err) => errors.push(err),
        }
    }
    if worktree_root.exists() {
        if let Err(err) = fs::remove_dir_all(worktree_root) {
            errors.push(format!("remove {}: {err}", worktree_root.display()));
        }
    }
    if !git_removed {
        if let Err(err) = git_stdout(source_root, &["worktree", "prune"]) {
            errors.push(err);
        }
    }
    remove_empty_bucket(worktree_root);
    if errors.is_empty() || !worktree_root.exists() {
        Ok(())
    } else {
        Err(errors.join("; "))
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
        assert!(!list.contains(&created.root.display().to_string()), "{list}");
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
}
