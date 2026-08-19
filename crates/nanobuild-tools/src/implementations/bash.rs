use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::bridge::BashRegistry;
use crate::shell_state::{private_state_file, ShellState};
use crate::tool::{Tool, ToolContext, ToolRunResult};

const OUTPUT_BUDGET: usize = 32 * 1024;
const SIGTERM_GRACE: Duration = Duration::from_millis(200);
const REAP_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Debug, Deserialize)]
pub struct BashArgs {
    pub command: String,
    #[serde(
        default,
        deserialize_with = "crate::serde_lenient::deserialize_lenient_option_u64"
    )]
    pub timeout: Option<u64>,
    pub description: Option<String>,
    #[serde(default)]
    pub background: Option<bool>,
    #[serde(default)]
    pub block_until_ms: Option<u64>,
}

pub struct BashTool {
    pub registry: Arc<BashRegistry>,
    pub state: Arc<Mutex<ShellState>>,
}

pub fn clamp_timeout(ms: Option<u64>) -> u64 {
    match ms {
        None | Some(0) => 120_000,
        Some(ms) => ms.min(300_000),
    }
}

pub fn truncate_head_tail(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let keep = max / 2;
    let head = crate::paths::floor_char_boundary(s, keep);
    let tail_start = crate::paths::ceil_char_boundary(s, s.len() - keep);
    format!(
        "{}\n\n[truncated {} bytes]\n\n{}",
        &s[..head],
        s.len() - max,
        &s[tail_start..]
    )
}

enum Termination {
    Exited(ExitStatus),
    Timeout,
    Cancelled,
}

struct Capped {
    text: String,
}

struct RegisteredPgid<'a> {
    registry: &'a BashRegistry,
    pgid: i32,
}

impl Drop for RegisteredPgid<'_> {
    fn drop(&mut self) {
        self.registry.clear(self.pgid);
    }
}

fn summary(args: &BashArgs) -> String {
    match args.description.as_deref() {
        Some(desc) if !desc.is_empty() => format!("{desc}\n$ {}", args.command),
        _ => args.command.clone(),
    }
}

fn kill_pgid(pgid: i32, sig: i32) {
    // Safety: `pgid` is the process group created for this bash child via
    // `process_group(0)`. Negating it addresses the group, not a single PID.
    let _ = unsafe { libc::kill(-pgid, sig) };
}

fn push_tail(tail: &mut Vec<u8>, keep: usize, data: &[u8]) {
    tail.extend_from_slice(data);
    if tail.len() > keep {
        let excess = tail.len() - keep;
        tail.drain(..excess);
    }
}

async fn read_capped<R: AsyncRead + Unpin>(mut reader: R, budget: usize) -> Capped {
    let keep = budget / 2;
    let mut head = Vec::new();
    let mut tail = Vec::new();
    let mut total = 0usize;
    let mut buf = vec![0u8; 8192];

    loop {
        match reader.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                total += n;
                let chunk = &buf[..n];
                if head.len() < keep {
                    let take = (keep - head.len()).min(chunk.len());
                    head.extend_from_slice(&chunk[..take]);
                    if take < chunk.len() {
                        push_tail(&mut tail, keep, &chunk[take..]);
                    }
                } else {
                    push_tail(&mut tail, keep, chunk);
                }
            }
            Err(_) => break,
        }
    }

    let text = if total <= budget {
        let mut all = head;
        all.extend_from_slice(&tail);
        String::from_utf8_lossy(&all).into_owned()
    } else {
        let head_s = String::from_utf8_lossy(&head);
        let tail_s = String::from_utf8_lossy(&tail);
        format!(
            "{head_s}\n\n[truncated {} bytes]\n\n{tail_s}",
            total.saturating_sub(budget)
        )
    };
    Capped { text }
}

async fn reap_after_signal(child: &mut tokio::process::Child, pgid: i32) -> Option<ExitStatus> {
    tokio::select! {
        status = child.wait() => status.ok(),
        _ = tokio::time::sleep(SIGTERM_GRACE) => {
            kill_pgid(pgid, libc::SIGKILL);
            match tokio::time::timeout(REAP_TIMEOUT, child.wait()).await {
                Ok(Ok(status)) => Some(status),
                _ => None,
            }
        }
    }
}

fn prompt_text(stdout: String, stderr: String, outcome: String) -> String {
    let mut body = String::new();
    if !stdout.is_empty() {
        body.push_str(&stdout);
        if !stdout.ends_with('\n') {
            body.push('\n');
        }
    }
    if !stderr.is_empty() {
        if !body.is_empty() {
            body.push('\n');
        }
        body.push_str(&stderr);
        if !stderr.ends_with('\n') {
            body.push('\n');
        }
    }
    if !body.is_empty() {
        body.push('\n');
    }
    body.push_str(&outcome);
    // Readers already cap each stream; a second 32KB head/tail would drop
    // stdout's tail and stderr's head.
    body
}

#[async_trait]
impl Tool for BashTool {
    type Args = BashArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        "bash"
    }

    fn description(&self) -> &'static str {
        "Run a shell command. timeout is milliseconds (default 120000, max 300000)."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "command": { "type": "string" },
                "timeout": {
                    "type": "integer",
                    "description": "Timeout in milliseconds (default 120000, max 300000)"
                },
                "description": { "type": "string" }
            },
            "required": ["command"]
        })
    }

    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output {
        let summary = summary(&args);
        let timeout_ms = clamp_timeout(args.timeout);

        let state_file = match private_state_file() {
            Ok(file) => file,
            Err(err) => {
                return ToolRunResult {
                    ok: false,
                    prompt_text: format!("failed to create shell state file: {err}"),
                    summary,
                };
            }
        };
        let state_path = state_file.path().to_path_buf();

        let wrapped = {
            let mut guard = self.state.lock().expect("shell state");
            if guard.cwd.as_os_str().is_empty() {
                guard.cwd = ctx.cwd.clone();
            }
            guard.wrap_command(&args.command, &state_path)
        };

        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.arg("-lc")
            .arg(&wrapped)
            .current_dir(&ctx.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);

        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                return ToolRunResult {
                    ok: false,
                    prompt_text: format!("failed to spawn command: {err}"),
                    summary,
                };
            }
        };

        let Some(pid) = child.id() else {
            return ToolRunResult {
                ok: false,
                prompt_text: "failed to spawn command: no pid".into(),
                summary,
            };
        };
        let pgid = pid as i32;
        self.registry.register(pgid);
        let _guard = RegisteredPgid {
            registry: &self.registry,
            pgid,
        };

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let stdout_task = tokio::spawn(async move {
            match stdout {
                Some(pipe) => read_capped(pipe, OUTPUT_BUDGET / 2).await,
                None => Capped {
                    text: String::new(),
                },
            }
        });
        let stderr_task = tokio::spawn(async move {
            match stderr {
                Some(pipe) => read_capped(pipe, OUTPUT_BUDGET / 2).await,
                None => Capped {
                    text: String::new(),
                },
            }
        });

        let termination = tokio::select! {
            status = child.wait() => match status {
                Ok(status) => Termination::Exited(status),
                Err(err) => {
                    let _ = stdout_task.await;
                    let _ = stderr_task.await;
                    if let Ok(dump) = std::fs::read_to_string(&state_path) {
                        let _ = self.state.lock().expect("shell state").apply_dump(&dump);
                    }
                    drop(state_file);
                    return ToolRunResult {
                        ok: false,
                        prompt_text: format!("failed to wait for command: {err}"),
                        summary,
                    };
                }
            },
            _ = tokio::time::sleep(Duration::from_millis(timeout_ms)) => Termination::Timeout,
            _ = ctx.cancel.cancelled() => Termination::Cancelled,
        };

        let (ok, outcome) = match termination {
            Termination::Exited(status) => match status.code() {
                Some(0) => (true, "exit: 0".into()),
                Some(code) => (false, format!("exit: {code}")),
                None => (false, "exit: signal".into()),
            },
            term @ (Termination::Timeout | Termination::Cancelled) => {
                kill_pgid(pgid, libc::SIGTERM);
                let _status = reap_after_signal(&mut child, pgid).await;
                let outcome = match term {
                    Termination::Timeout => format!("timeout after {timeout_ms}ms"),
                    Termination::Cancelled => "cancelled".into(),
                    Termination::Exited(_) => unreachable!(),
                };
                (false, outcome)
            }
        };

        let stdout = stdout_task
            .await
            .map(|capped| capped.text)
            .unwrap_or_default();
        let stderr = stderr_task
            .await
            .map(|capped| capped.text)
            .unwrap_or_default();

        if let Ok(dump) = std::fs::read_to_string(&state_path) {
            let _ = self.state.lock().expect("shell state").apply_dump(&dump);
        }
        drop(state_file);

        ToolRunResult {
            ok,
            prompt_text: prompt_text(stdout, stderr, outcome),
            summary,
        }
    }
}
