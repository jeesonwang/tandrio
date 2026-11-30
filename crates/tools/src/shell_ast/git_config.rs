use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use tree_sitter::Node;

use super::{
    collect_descendants, get_argument_nodes, get_command_name, unquote_argument, GitConfigProbe,
};

const MAX_GIT_CONFIG_OUTPUT_BYTES: usize = 64 * 1024;
const GIT_CONFIG_PROBE_TIMEOUT: Duration = Duration::from_millis(1000);

#[derive(Debug, Clone, Copy)]
struct LocalGitConfigRisk {
    diff_external: bool,
    fsmonitor: bool,
}

const NO_RISK: LocalGitConfigRisk = LocalGitConfigRisk {
    diff_external: false,
    fsmonitor: false,
};

const PROBE_FAILED: LocalGitConfigRisk = LocalGitConfigRisk {
    diff_external: true,
    fsmonitor: true,
};

fn read_bounded_stdout(mut stdout: std::process::ChildStdout, limit: usize) -> Result<Vec<u8>, ()> {
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match stdout.read(&mut buf) {
            Ok(0) => return Ok(out),
            Ok(n) => {
                if out.len() + n > limit {
                    return Err(());
                }
                out.extend_from_slice(&buf[..n]);
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(()),
        }
    }
}

fn get_local_git_config_risk(cwd: &Path, env_pairs: &[(String, String)]) -> LocalGitConfigRisk {
    if !cwd.is_dir() {
        return NO_RISK;
    }

    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(cwd)
        .args([
            "config",
            "--includes",
            "--show-scope",
            "--null",
            "--get-regexp",
            r"^diff\.external$|^core\.fsmonitor$",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    if !env_pairs.is_empty() {
        cmd.envs(env_pairs.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    }
    cmd.env_remove("GIT_CONFIG");

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(_) => return PROBE_FAILED,
    };

    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return PROBE_FAILED;
    };

    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let reader = std::thread::spawn(move || {
        let _ = tx.send(read_bounded_stdout(stdout, MAX_GIT_CONFIG_OUTPUT_BYTES));
    });

    let deadline = Instant::now() + GIT_CONFIG_PROBE_TIMEOUT;
    let bytes = match rx.recv_timeout(GIT_CONFIG_PROBE_TIMEOUT) {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(())) | Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            return PROBE_FAILED;
        }
    };

    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader.join();
                    return PROBE_FAILED;
                }
                std::thread::sleep(std::cmp::min(Duration::from_millis(5), deadline - now));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return PROBE_FAILED;
            }
        }
    };
    let _ = reader.join();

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

    let local_value = |key: &str| -> Option<&str> {
        effective.get(key).and_then(|(scope, value)| {
            (*scope == "local" || *scope == "worktree").then(|| value.trim())
        })
    };

    let diff_external = local_value("diff.external").is_some_and(|v| !v.is_empty());
    let fsmonitor = local_value("core.fsmonitor").is_some_and(|v| {
        !v.is_empty()
            && !matches!(
                v.to_ascii_lowercase().as_str(),
                "true" | "false" | "yes" | "no" | "on" | "off" | "0" | "1"
            )
    });

    LocalGitConfigRisk {
        diff_external,
        fsmonitor,
    }
}

pub(crate) fn local_git_config_makes_command_unsafe(
    root: Node<'_>,
    source: &str,
    probe: GitConfigProbe<'_>,
) -> bool {
    let mut changed_directory = false;
    let mut uses_diff = false;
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
        let arg_nodes = get_argument_nodes(command);
        let subcommand = arg_nodes
            .first()
            .map(|n| unquote_argument(*n, source).to_lowercase())
            .unwrap_or_default();
        if !matches!(subcommand.as_str(), "diff" | "status" | "grep" | "describe") {
            continue;
        }
        if changed_directory {
            return true;
        }
        if subcommand == "diff" {
            uses_diff = true;
        }
        uses_fsmonitor = true;
    }

    if !uses_diff && !uses_fsmonitor {
        return false;
    }

    match probe {
        GitConfigProbe::Skip => false,
        GitConfigProbe::UnavailableFailClosed => true,
        GitConfigProbe::LocalDir { cwd, env } => {
            let Some(env_pairs) = env else {
                return true;
            };
            let risk = get_local_git_config_risk(cwd, &env_pairs);
            (uses_diff && risk.diff_external) || (uses_fsmonitor && risk.fsmonitor)
        }
    }
}
