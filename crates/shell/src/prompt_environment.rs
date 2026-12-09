use std::fs;
use std::path::{Path, PathBuf};

use agent::{render_environment_context, PromptEnvironment};
use chrono::NaiveDate;
use tools::{BackendShell, ToolBridge};

const MAX_BRANCH_CHARS: usize = 200;

pub(crate) struct ResolvedPromptEnvironment {
    cwd: PathBuf,
    os: &'static str,
    git_branch: Option<String>,
}

impl ResolvedPromptEnvironment {
    pub(crate) fn collect(cwd: &Path, remote: bool) -> Self {
        if remote {
            return Self {
                cwd: protocol::workspace::normalize_lexically(cwd),
                os: "unknown",
                git_branch: None,
            };
        }
        Self {
            cwd: cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf()),
            os: std::env::consts::OS,
            // Read HEAD from the original cwd, independently of the system prompt's Git flag.
            git_branch: current_git_branch(cwd),
        }
    }

    pub(crate) fn input<'a>(
        &'a self,
        date: NaiveDate,
        shell: &'a BackendShell,
        is_git_repo: bool,
    ) -> PromptEnvironment<'a> {
        PromptEnvironment {
            cwd: &self.cwd,
            date,
            shell,
            os: self.os,
            git_branch: self.git_branch.as_deref(),
            is_git_repo,
        }
    }
}

pub(crate) fn resolve_prompt_environment(
    cwd: &Path,
    date: NaiveDate,
    shell: &BackendShell,
    is_git_repo: bool,
    remote: bool,
) -> String {
    let environment = ResolvedPromptEnvironment::collect(cwd, remote);
    render_environment_context(&environment.input(date, shell, is_git_repo))
}

pub(crate) fn environment_shell_for_bridge(
    bridge: &ToolBridge,
    remote_workspace: bool,
) -> BackendShell {
    if remote_workspace && bridge.commands().is_native() {
        BackendShell::Unknown
    } else {
        bridge.commands().shell_capability()
    }
}

pub(crate) fn tandrio_user_dir() -> Option<PathBuf> {
    match std::env::var_os("TANDRIO_HOME") {
        Some(p) if !p.is_empty() => Some(PathBuf::from(p)),
        _ => dirs::home_dir().map(|h| h.join(".tandrio")),
    }
}

fn git_dir(root: &Path) -> Option<PathBuf> {
    let git_path = root.join(".git");
    let meta = fs::symlink_metadata(&git_path).ok()?;
    if meta.is_dir() {
        return Some(git_path);
    }
    if !meta.is_file() {
        return None;
    }
    let text = fs::read_to_string(&git_path).ok()?;
    for line in text.lines() {
        let Some(dir) = line.trim().strip_prefix("gitdir:") else {
            continue;
        };
        let dir = dir.trim();
        if dir.is_empty() {
            continue;
        }
        let path = Path::new(dir);
        let resolved = if path.is_absolute() {
            path.to_path_buf()
        } else {
            root.join(path)
        };
        return Some(resolved);
    }
    None
}

fn branch_from_head(head: &str) -> String {
    let head = head.lines().next().unwrap_or("").trim();
    if let Some(name) = head.strip_prefix("ref: refs/heads/") {
        let name = name.trim();
        if !name.is_empty() && name.len() <= MAX_BRANCH_CHARS {
            return name.to_string();
        }
    }
    "detached".into()
}

fn current_git_branch(cwd: &Path) -> Option<String> {
    let root = tools::git_root(cwd)?;
    let git_dir = git_dir(&root)?;
    let head = fs::read_to_string(git_dir.join("HEAD")).ok()?;
    Some(branch_from_head(&head))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 9).unwrap()
    }

    #[test]
    fn worktree_environment_reads_absolute_gitdir_from_nested_cwd() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        let nested = root.join("pkg");
        let git_dir = tmp.path().join("actual-git");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir(&git_dir).unwrap();
        fs::write(
            root.join(".git"),
            format!("gitdir: {}\n", git_dir.display()),
        )
        .unwrap();
        fs::write(git_dir.join("HEAD"), "ref: refs/heads/worktree-branch\n").unwrap();

        let env = resolve_prompt_environment(&nested, date(), &BackendShell::Unknown, true, false);
        assert!(
            env.contains("<git_branch>worktree-branch</git_branch>"),
            "{env}"
        );
        let canonical = nested.canonicalize().unwrap();
        assert!(
            env.contains(&format!("<cwd>{}</cwd>", canonical.display())),
            "{env}"
        );
    }

    #[test]
    fn environment_omits_git_status_for_real_repo() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        fs::create_dir(&root).unwrap();
        let init = std::process::Command::new("git")
            .args(["init", "-b", "main"])
            .current_dir(&root)
            .output()
            .expect("git init");
        assert!(
            init.status.success(),
            "{}",
            String::from_utf8_lossy(&init.stderr)
        );
        fs::write(root.join("tracked.txt"), "hello\n").unwrap();
        let add = std::process::Command::new("git")
            .args(["add", "tracked.txt"])
            .current_dir(&root)
            .output()
            .expect("git add");
        assert!(
            add.status.success(),
            "{}",
            String::from_utf8_lossy(&add.stderr)
        );

        let env = resolve_prompt_environment(&root, date(), &BackendShell::Unknown, true, false);
        assert!(env.contains("<git_branch>main</git_branch>"), "{env}");
        assert!(!env.contains("<git_status>"), "{env}");
        assert!(!env.contains("tracked.txt"), "{env}");
    }

    #[cfg(unix)]
    #[test]
    fn remote_environment_keeps_logical_path_and_supplied_shell() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let host = base.join("host");
        let remote = base.join("remote");
        fs::create_dir_all(host.join(".git")).unwrap();
        fs::write(host.join(".git/HEAD"), "ref: refs/heads/HOST_ONLY_BRANCH\n").unwrap();
        std::os::unix::fs::symlink(&host, &remote).unwrap();
        let shell = BackendShell::PosixSh {
            program: "/remote/sh".into(),
        };

        let env = resolve_prompt_environment(&remote.join("."), date(), &shell, true, true);
        assert!(
            env.contains(&format!("<cwd>{}</cwd>", remote.display())),
            "{env}"
        );
        assert!(env.contains("<os>unknown</os>"), "{env}");
        assert!(env.contains("<shell>/remote/sh</shell>"), "{env}");
        assert!(!env.contains("<git_branch>"), "{env}");
    }
}
