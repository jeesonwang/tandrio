use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use tree_sitter::Node;

use super::{
    collect_descendants, get_argument_nodes, get_command_name, unquote_argument, GitConfigProbe,
};

const MAX_GIT_CONFIG_OUTPUT_BYTES: usize = 64 * 1024;
const GIT_CONFIG_PROBE_TIMEOUT: Duration = Duration::from_millis(1000);
const PROBE_CLEANUP_RESERVE: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, Copy)]
struct LocalGitConfigRisk {
    diff_external: bool,
    diff_command: bool,
    diff_textconv: bool,
    fsmonitor: bool,
}

const NO_RISK: LocalGitConfigRisk = LocalGitConfigRisk {
    diff_external: false,
    diff_command: false,
    diff_textconv: false,
    fsmonitor: false,
};

const PROBE_FAILED: LocalGitConfigRisk = LocalGitConfigRisk {
    diff_external: true,
    diff_command: true,
    diff_textconv: true,
    fsmonitor: true,
};

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn resolve_executable_in_path(
    name: &str,
    path_var: &OsStr,
    reject_relative: bool,
) -> Option<PathBuf> {
    for dir in std::env::split_paths(path_var) {
        if dir.as_os_str().is_empty() || !dir.is_absolute() {
            if reject_relative {
                return None;
            }
            continue;
        }
        let candidate = dir.join(name);
        if is_executable_file(&candidate) {
            return fs::canonicalize(&candidate).ok();
        }
    }
    None
}

#[cfg(unix)]
const TRUSTED_SYSTEM_GIT_CANDIDATES: &[&str] = &["/usr/bin/git", "/bin/git", "/usr/local/bin/git"];

#[cfg(unix)]
fn is_root_owned_unwritable_path(path: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    if !path.is_absolute() {
        return None;
    }
    for ancestor in path.ancestors() {
        let meta = fs::symlink_metadata(ancestor).ok()?;
        if meta.uid() != 0 {
            return None;
        }
        if !meta.file_type().is_symlink() && (meta.permissions().mode() & 0o022) != 0 {
            return None;
        }
    }
    let canonical = fs::canonicalize(path).ok()?;
    if !is_executable_file(&canonical) {
        return None;
    }
    for ancestor in canonical.ancestors() {
        let meta = fs::symlink_metadata(ancestor).ok()?;
        if meta.uid() != 0 || (meta.permissions().mode() & 0o022) != 0 {
            return None;
        }
    }
    Some(canonical)
}

#[cfg(unix)]
fn is_trusted_system_git(candidate: &Path, cwd: &Path) -> Option<PathBuf> {
    let canonical = is_root_owned_unwritable_path(candidate)?;
    if let Ok(canon_cwd) = fs::canonicalize(cwd) {
        if canonical.starts_with(&canon_cwd) {
            return None;
        }
    }
    Some(canonical)
}

#[cfg(unix)]
fn resolve_trusted_git_from(candidates: &[&Path], cwd: &Path) -> Option<PathBuf> {
    for candidate in candidates {
        if let Some(canonical) = is_trusted_system_git(candidate, cwd) {
            return Some(canonical);
        }
    }
    None
}

fn resolve_trusted_git(cwd: &Path) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        let candidates: Vec<&Path> = TRUSTED_SYSTEM_GIT_CANDIDATES
            .iter()
            .map(Path::new)
            .collect();
        resolve_trusted_git_from(&candidates, cwd)
    }
    #[cfg(not(unix))]
    {
        let _ = cwd;
        None
    }
}

#[cfg(unix)]
fn probe_login_shell_path() -> Option<OsString> {
    use std::os::unix::ffi::OsStringExt;

    type CachedLoginPath = Option<(Option<OsString>, Option<OsString>, OsString)>;
    static LOGIN_PATH_CACHE: OnceLock<Mutex<CachedLoginPath>> = OnceLock::new();

    let host_path = std::env::var_os("PATH");
    let host_home = std::env::var_os("HOME");
    let cache = LOGIN_PATH_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache.lock() {
        if let Some((cached_path, cached_home, value)) = guard.as_ref() {
            if *cached_path == host_path && *cached_home == host_home {
                return Some(value.clone());
            }
        }
    }

    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-lc", "printf '%s' \"$PATH\""])
        .current_dir("/")
        .env_remove("ENV")
        .env_remove("BASH_ENV")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let (status, bytes) =
        run_command_bounded(&mut cmd, GIT_CONFIG_PROBE_TIMEOUT, MAX_GIT_CONFIG_OUTPUT_BYTES)?;
    if !status.success() || bytes.is_empty() {
        return None;
    }
    let resolved = OsString::from_vec(bytes);
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((host_path, host_home, resolved.clone()));
    }
    Some(resolved)
}

#[cfg(not(unix))]
fn probe_login_shell_path() -> Option<OsString> {
    None
}

fn session_git_matches_trusted_with_login_path(
    env_pairs: &[(String, String)],
    trusted_git: &Path,
    probe_login_path: impl FnOnce() -> Option<OsString>,
) -> bool {
    let effective_path = env_pairs
        .iter()
        .rev()
        .find(|(key, _)| key == "PATH")
        .map(|(_, value)| OsStr::new(value.as_str()).to_os_string())
        .or_else(probe_login_path);
    let Some(effective_path) = effective_path else {
        return false;
    };
    if effective_path.is_empty() {
        return false;
    }
    resolve_executable_in_path("git", &effective_path, true).as_deref() == Some(trusted_git)
}

fn session_git_matches_trusted(env_pairs: &[(String, String)], trusted_git: &Path) -> bool {
    session_git_matches_trusted_with_login_path(env_pairs, trusted_git, probe_login_shell_path)
}

fn is_allowed_git_probe_env(key: &str) -> bool {
    matches!(
        key,
        "HOME"
            | "XDG_CONFIG_HOME"
            | "GIT_CONFIG_GLOBAL"
            | "GIT_CONFIG_SYSTEM"
            | "GIT_CONFIG_NOSYSTEM"
            | "GIT_CONFIG_COUNT"
            | "GIT_CONFIG_PARAMETERS"
            | "GIT_DIR"
            | "GIT_WORK_TREE"
            | "GIT_COMMON_DIR"
            | "GIT_CEILING_DIRECTORIES"
            | "GIT_DISCOVERY_ACROSS_FILESYSTEM"
    ) || key.starts_with("GIT_CONFIG_KEY_")
        || key.starts_with("GIT_CONFIG_VALUE_")
}

#[cfg(unix)]
fn set_nonblocking(fd: std::os::unix::io::RawFd) -> bool {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 {
            return false;
        }
        libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) == 0
    }
}

#[cfg(unix)]
fn kill_process_group_and_reap(child: &mut std::process::Child, total_deadline: Instant) {
    let pid = child.id() as libc::pid_t;
    if pid > 0 {
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    while Instant::now() < total_deadline {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) => std::thread::sleep(Duration::from_millis(2)),
        }
    }
    let _ = child.try_wait();
}

#[cfg(unix)]
fn run_command_bounded(
    cmd: &mut Command,
    timeout: Duration,
    max_bytes: usize,
) -> Option<(ExitStatus, Vec<u8>)> {
    use std::os::unix::io::AsRawFd;
    use std::os::unix::process::CommandExt;

    cmd.process_group(0);
    let mut child = cmd.spawn().ok()?;
    let total_deadline = Instant::now() + timeout;
    let read_deadline = total_deadline
        .checked_sub(PROBE_CLEANUP_RESERVE)
        .unwrap_or(total_deadline);

    let Some(mut stdout) = child.stdout.take() else {
        kill_process_group_and_reap(&mut child, total_deadline);
        return None;
    };

    let fd = stdout.as_raw_fd();
    if !set_nonblocking(fd) {
        drop(stdout);
        kill_process_group_and_reap(&mut child, total_deadline);
        return None;
    }

    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    let mut read_ok = false;

    loop {
        match stdout.read(&mut buf) {
            Ok(0) => {
                read_ok = true;
                break;
            }
            Ok(n) => {
                if out.len().saturating_add(n) > max_bytes {
                    break;
                }
                out.extend_from_slice(&buf[..n]);
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                let now = Instant::now();
                if now >= read_deadline {
                    break;
                }
                let remaining_ms = (read_deadline - now).as_millis().clamp(1, i32::MAX as u128)
                    as libc::c_int;
                let mut pfd = libc::pollfd {
                    fd,
                    events: libc::POLLIN | libc::POLLHUP,
                    revents: 0,
                };
                let polled = unsafe { libc::poll(&mut pfd, 1, remaining_ms) };
                if polled < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }
                if polled == 0 {
                    break;
                }
            }
            Err(_) => break,
        }
    }

    drop(stdout);
    if !read_ok {
        kill_process_group_and_reap(&mut child, total_deadline);
        return None;
    }

    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                let now = Instant::now();
                if now >= read_deadline {
                    kill_process_group_and_reap(&mut child, total_deadline);
                    return None;
                }
                std::thread::sleep(std::cmp::min(Duration::from_millis(2), read_deadline - now));
            }
            Err(_) => {
                kill_process_group_and_reap(&mut child, total_deadline);
                return None;
            }
        }
    };

    Some((status, out))
}

#[cfg(not(unix))]
fn read_bounded_stdout(mut stdout: std::process::ChildStdout, limit: usize) -> Result<Vec<u8>, ()> {
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match stdout.read(&mut buf) {
            Ok(0) => return Ok(out),
            Ok(n) => {
                if out.len().saturating_add(n) > limit {
                    return Err(());
                }
                out.extend_from_slice(&buf[..n]);
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(()),
        }
    }
}

#[cfg(not(unix))]
fn kill_and_reap_bounded(child: &mut std::process::Child, total_deadline: Instant) {
    let _ = child.kill();
    while Instant::now() < total_deadline {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) => std::thread::sleep(Duration::from_millis(2)),
        }
    }
    let _ = child.try_wait();
}

#[cfg(not(unix))]
fn run_command_bounded(
    cmd: &mut Command,
    timeout: Duration,
    max_bytes: usize,
) -> Option<(ExitStatus, Vec<u8>)> {
    let mut child = cmd.spawn().ok()?;
    let total_deadline = Instant::now() + timeout;
    let read_deadline = total_deadline
        .checked_sub(PROBE_CLEANUP_RESERVE)
        .unwrap_or(total_deadline);
    let Some(stdout) = child.stdout.take() else {
        kill_and_reap_bounded(&mut child, total_deadline);
        return None;
    };

    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let _reader = std::thread::spawn(move || {
        let _ = tx.send(read_bounded_stdout(stdout, max_bytes));
    });

    let wait_for = read_deadline.saturating_duration_since(Instant::now());
    let bytes = match rx.recv_timeout(wait_for) {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(())) | Err(_) => {
            kill_and_reap_bounded(&mut child, total_deadline);
            return None;
        }
    };

    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                let now = Instant::now();
                if now >= read_deadline {
                    kill_and_reap_bounded(&mut child, total_deadline);
                    return None;
                }
                std::thread::sleep(std::cmp::min(Duration::from_millis(2), read_deadline - now));
            }
            Err(_) => {
                kill_and_reap_bounded(&mut child, total_deadline);
                return None;
            }
        }
    };

    Some((status, bytes))
}

fn is_diff_driver_key(key: &str, suffix: &str) -> bool {
    key.starts_with("diff.")
        && key.ends_with(suffix)
        && key.len() > "diff.".len() + suffix.len()
}

fn get_local_git_config_risk(
    cwd: &Path,
    env_pairs: &[(String, String)],
    trusted_git: &Path,
) -> LocalGitConfigRisk {
    if !cwd.is_dir() {
        return NO_RISK;
    }

    let mut cmd = Command::new(trusted_git);
    cmd.arg("-C")
        .arg(cwd)
        .args([
            "config",
            "--includes",
            "--show-scope",
            "--null",
            "--get-regexp",
            r"^(diff\.external|diff\..+\.(command|textconv)|core\.fsmonitor)$",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    for (key, value) in env_pairs {
        if is_allowed_git_probe_env(key) {
            cmd.env(key, value);
        }
    }
    cmd.env_remove("GIT_CONFIG");
    cmd.env("GIT_TERMINAL_PROMPT", "0");

    let Some((status, bytes)) =
        run_command_bounded(&mut cmd, GIT_CONFIG_PROBE_TIMEOUT, MAX_GIT_CONFIG_OUTPUT_BYTES)
    else {
        return PROBE_FAILED;
    };

    match status.code() {
        Some(1) => return NO_RISK,
        Some(0) => {}
        _ => return PROBE_FAILED,
    }

    let Ok(stdout_str) = String::from_utf8(bytes) else {
        return PROBE_FAILED;
    };
    if stdout_str.is_empty() {
        return NO_RISK;
    }
    let Some(stripped) = stdout_str.strip_suffix('\0') else {
        return PROBE_FAILED;
    };

    let mut effective: HashMap<&str, (&str, &str)> = HashMap::new();
    let fields: Vec<&str> = stripped.split('\0').collect();
    if fields.len() % 2 != 0 {
        return PROBE_FAILED;
    }
    for pair in fields.chunks_exact(2) {
        let scope = pair[0];
        let entry = pair[1];
        let Some((key, value)) = entry.split_once('\n') else {
            return PROBE_FAILED;
        };
        effective.insert(key, (scope, value));
    }

    let effective_value = |key: &str| -> Option<&str> {
        effective.get(key).map(|(_, value)| value.trim())
    };

    let diff_external = effective_value("diff.external").is_some_and(|v| !v.is_empty());
    let diff_command = effective.iter().any(|(key, (_, value))| {
        is_diff_driver_key(key, ".command") && !value.trim().is_empty()
    });
    let diff_textconv = effective.iter().any(|(key, (_, value))| {
        is_diff_driver_key(key, ".textconv") && !value.trim().is_empty()
    });
    let fsmonitor = effective_value("core.fsmonitor").is_some_and(|v| {
        !v.is_empty()
            && !matches!(
                v.to_ascii_lowercase().as_str(),
                "true" | "false" | "yes" | "no" | "on" | "off" | "0" | "1"
            )
    });

    LocalGitConfigRisk {
        diff_external,
        diff_command,
        diff_textconv,
        fsmonitor,
    }
}

pub(crate) fn local_git_config_makes_command_unsafe(
    root: Node<'_>,
    source: &str,
    probe: GitConfigProbe<'_>,
) -> bool {
    let mut changed_directory = false;
    let mut has_any_git = false;
    let mut uses_diff = false;
    let mut uses_textconv = false;
    let mut uses_fsmonitor = false;

    for command in collect_descendants(root, &["command"], false) {
        let Some(name) = get_command_name(command, source) else {
            continue;
        };
        if name == "cd" || name == "pushd" {
            changed_directory = true;
            continue;
        }
        if name != "git" {
            continue;
        }
        has_any_git = true;
        let arg_nodes = get_argument_nodes(command);
        let mut idx = 0;
        while idx < arg_nodes.len()
            && unquote_argument(arg_nodes[idx], source) == "--no-optional-locks"
        {
            idx += 1;
        }
        let subcommand = arg_nodes
            .get(idx)
            .map(|n| unquote_argument(*n, source).to_lowercase())
            .unwrap_or_default();
        match subcommand.as_str() {
            "diff" => {
                if changed_directory {
                    return true;
                }
                uses_diff = true;
                uses_textconv = true;
                uses_fsmonitor = true;
            }
            "log" | "show" | "blame" => {
                if changed_directory {
                    return true;
                }
                uses_textconv = true;
            }
            "status" | "grep" | "describe" | "ls-files" => {
                if changed_directory {
                    return true;
                }
                uses_fsmonitor = true;
            }
            _ => {}
        }
    }

    if !has_any_git {
        return false;
    }

    match probe {
        GitConfigProbe::Skip => false,
        GitConfigProbe::UnavailableFailClosed => uses_diff || uses_textconv || uses_fsmonitor,
        GitConfigProbe::LocalDir { cwd, env } => {
            let Some(env_pairs) = env else {
                return true;
            };
            let Some(trusted_git) = resolve_trusted_git(cwd) else {
                return true;
            };
            if !session_git_matches_trusted(&env_pairs, &trusted_git) {
                return true;
            }
            if !uses_diff && !uses_textconv && !uses_fsmonitor {
                return false;
            }
            let risk = get_local_git_config_risk(cwd, &env_pairs, &trusted_git);
            (uses_diff && (risk.diff_external || risk.diff_command))
                || (uses_textconv && risk.diff_textconv)
                || (uses_fsmonitor && risk.fsmonitor)
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn bounded_probe_kills_grandchild_holding_stdout_within_deadline() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "(sleep 30) & exec sleep 30"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        let started = Instant::now();
        let result = run_command_bounded(&mut cmd, Duration::from_millis(200), 64 * 1024);
        let elapsed = started.elapsed();

        assert!(result.is_none(), "expected timeout to abort probe");
        assert!(
            elapsed < Duration::from_millis(1000),
            "probe waited too long on descendant holding stdout: {elapsed:?}"
        );
    }

    #[test]
    fn resolve_trusted_git_rejects_user_owned_or_workspace_git() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let fake_bin = cwd.join("bin");
        fs::create_dir_all(&fake_bin).unwrap();
        let marker = cwd.join("invoked.marker");
        let fake_git = fake_bin.join("git");
        fs::write(
            &fake_git,
            format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display()),
        )
        .unwrap();
        let mut perms = fs::metadata(&fake_git).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake_git, perms).unwrap();

        assert_eq!(resolve_trusted_git_from(&[&fake_git], &cwd), None);
        assert!(!marker.exists(), "untrusted candidate must never be run");
    }

    #[test]
    fn session_git_identity_uses_login_shell_path_when_session_path_absent() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let trusted_dir = root.join("trusted");
        let login_dir = root.join("login");
        fs::create_dir_all(&trusted_dir).unwrap();
        fs::create_dir_all(&login_dir).unwrap();

        let trusted_git = trusted_dir.join("git");
        let login_git = login_dir.join("git");
        for path in [&trusted_git, &login_git] {
            fs::write(path, "#!/bin/sh\nexit 0\n").unwrap();
            let mut perms = fs::metadata(path).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(path, perms).unwrap();
        }

        assert!(
            !session_git_matches_trusted_with_login_path(
                &[],
                &trusted_git,
                || Some(login_dir.as_os_str().to_os_string()),
            ),
            "mismatching login shell PATH must fail closed"
        );
        assert!(
            session_git_matches_trusted_with_login_path(
                &[],
                &trusted_git,
                || Some(trusted_dir.as_os_str().to_os_string()),
            ),
            "matching login shell PATH must be accepted"
        );
    }
}
