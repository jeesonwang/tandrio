use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

pub fn shorten_cwd(cwd: &Path, home: Option<&Path>) -> String {
    if let Some(home) = home {
        if let Ok(rest) = cwd.strip_prefix(home) {
            if rest.as_os_str().is_empty() {
                return "~".to_string();
            }
            return format!("~/{}", rest.display());
        }
    }
    cwd.display().to_string()
}

pub fn git_branch(cwd: &Path) -> Option<String> {
    let cwd = cwd.to_path_buf();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let output = Command::new("git")
            .arg("-C")
            .arg(&cwd)
            .args(["rev-parse", "--abbrev-ref", "HEAD"])
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output();
        let _ = tx.send(output);
    });
    match rx.recv_timeout(Duration::from_millis(500)) {
        Ok(Ok(out)) if out.status.success() => {
            let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if name.is_empty() {
                None
            } else {
                Some(name)
            }
        }
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GitProbe {
    pub in_progress: bool,
    pub conflicted: bool,
    pub unstaged: bool,
    pub staged: bool,
    pub untracked: bool,
    pub stashed: bool,
    pub ahead: Option<u32>,
    pub behind: Option<u32>,
}

impl GitProbe {
    pub(crate) fn clean() -> Self {
        Self {
            in_progress: false,
            conflicted: false,
            unstaged: false,
            staged: false,
            untracked: false,
            stashed: false,
            ahead: None,
            behind: None,
        }
    }
}

pub(crate) fn branch_glyphs(probe: &GitProbe) -> String {
    let mut glyphs = String::new();
    if probe.in_progress {
        glyphs.push('|');
    }
    if probe.conflicted {
        glyphs.push('!');
    }
    if probe.unstaged {
        glyphs.push('*');
    }
    if probe.staged {
        glyphs.push('+');
    }
    if probe.untracked {
        glyphs.push('?');
    }
    if probe.stashed {
        glyphs.push('$');
    }
    match (probe.ahead, probe.behind) {
        (Some(ahead), Some(behind)) if ahead > 0 && behind > 0 => glyphs.push('⇕'),
        (Some(ahead), _) if ahead > 0 => glyphs.push('⇡'),
        (_, Some(behind)) if behind > 0 => glyphs.push('⇣'),
        _ => {}
    }
    glyphs
}

pub(crate) fn branch_text(name: &str, glyphs: &str) -> String {
    format!("⎇ {name}{glyphs}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_branch_none_outside_repo() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(git_branch(dir.path()), None);
    }

    #[test]
    fn shorten_cwd_replaces_home_prefix() {
        let home = Path::new("/Users/me");
        assert_eq!(
            shorten_cwd(Path::new("/Users/me/work"), Some(home)),
            "~/work"
        );
        assert_eq!(shorten_cwd(Path::new("/Users/me"), Some(home)), "~");
        assert_eq!(shorten_cwd(Path::new("/tmp/x"), Some(home)), "/tmp/x");
        assert_eq!(shorten_cwd(Path::new("/tmp/x"), None), "/tmp/x");
    }

    #[test]
    fn branch_glyphs_follow_the_spec_order() {
        let mut probe = GitProbe::clean();
        assert_eq!(branch_glyphs(&probe), "");
        assert_eq!(branch_text("main", ""), "⎇ main");

        probe.in_progress = true;
        probe.conflicted = true;
        probe.unstaged = true;
        probe.staged = true;
        probe.untracked = true;
        probe.stashed = true;
        probe.ahead = Some(2);
        probe.behind = Some(1);
        assert_eq!(branch_glyphs(&probe), "|!*+?$⇕");
        assert_eq!(branch_text("main", &branch_glyphs(&probe)), "⎇ main|!*+?$⇕");

        probe.ahead = Some(0);
        probe.behind = Some(3);
        assert_eq!(branch_glyphs(&probe), "|!*+?$⇣");
        probe.ahead = Some(4);
        probe.behind = Some(0);
        assert_eq!(branch_glyphs(&probe), "|!*+?$⇡");
        probe.ahead = None;
        probe.behind = None;
        assert_eq!(branch_glyphs(&probe), "|!*+?$");
    }

    #[test]
    fn branch_glyphs_ignore_zero_counts_and_missing_upstream() {
        let probe = GitProbe {
            in_progress: false,
            conflicted: false,
            unstaged: false,
            staged: false,
            untracked: false,
            stashed: false,
            ahead: Some(0),
            behind: Some(0),
        };
        assert_eq!(branch_glyphs(&probe), "");
    }
}
