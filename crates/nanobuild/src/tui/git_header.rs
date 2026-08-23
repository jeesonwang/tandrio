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
}
