use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::bridge::BashRegistry;
use crate::shell_state::{private_state_file, ShellState};
use crate::tasks::{kill_pgid, BackgroundTask, TaskRegistry, TaskStatus};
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
    #[serde(
        default,
        deserialize_with = "crate::serde_lenient::deserialize_lenient_option_u64"
    )]
    pub block_until_ms: Option<u64>,
}

pub struct BashTool {
    pub registry: Arc<BashRegistry>,
    pub state: Arc<Mutex<ShellState>>,
    pub tasks: Arc<TaskRegistry>,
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

fn combined_output(stdout: &str, stderr: &str) -> String {
    let mut body = String::new();
    if !stdout.is_empty() {
        body.push_str(stdout);
        if !stdout.ends_with('\n') {
            body.push('\n');
        }
    }
    if !stderr.is_empty() {
        if !body.is_empty() {
            body.push('\n');
        }
        body.push_str(stderr);
        if !stderr.ends_with('\n') {
            body.push('\n');
        }
    }
    body
}

fn prompt_text(stdout: String, stderr: String, outcome: String) -> String {
    let mut body = combined_output(&stdout, &stderr);
    if !body.is_empty() {
        body.push('\n');
    }
    body.push_str(&outcome);
    body
}

fn background_prompt(output: &str, id: &str) -> String {
    let mut body = output.to_string();
    if !body.is_empty() && !body.ends_with('\n') {
        body.push('\n');
    }
    body.push_str("task_id: ");
    body.push_str(id);
    body.push('\n');
    body
}

fn spawn_bash(wrapped: &str, cwd: &Path) -> std::io::Result<tokio::process::Child> {
    tokio::process::Command::new("/bin/sh")
        .arg("-lc")
        .arg(wrapped)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
}

fn take_readers(child: &mut tokio::process::Child) -> (JoinHandle<Capped>, JoinHandle<Capped>) {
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
    (stdout_task, stderr_task)
}

fn spawn_failed(summary: String, err: impl std::fmt::Display) -> ToolRunResult {
    ToolRunResult {
        ok: false,
        prompt_text: format!("failed to spawn command: {err}"),
        summary,
    }
}

fn exit_status_to_task(status: ExitStatus) -> TaskStatus {
    if let Some(code) = status.code() {
        return TaskStatus::Exited(code);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return TaskStatus::Signaled(sig);
        }
    }
    TaskStatus::Signaled(0)
}

fn spawn_waiter(
    mut child: tokio::process::Child,
    stdout_task: JoinHandle<Capped>,
    stderr_task: JoinHandle<Capped>,
    output: Arc<Mutex<String>>,
    status: Arc<Mutex<TaskStatus>>,
    notify: Arc<Notify>,
    pgid: i32,
    deadline_at: Option<tokio::time::Instant>,
    state_file: Option<tempfile::NamedTempFile>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let termination = tokio::select! {
            waited = child.wait() => match waited {
                Ok(status) => exit_status_to_task(status),
                Err(_) => TaskStatus::Signaled(0),
            },
            _ = async {
                if let Some(at) = deadline_at {
                    tokio::time::sleep_until(at).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                kill_pgid(pgid, libc::SIGTERM);
                let _ = reap_after_signal(&mut child, pgid).await;
                TaskStatus::Killed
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
        *output.lock().expect("task output") = combined_output(&stdout, &stderr);
        {
            let mut slot = status.lock().expect("task status");
            if slot.is_running() {
                *slot = termination;
            }
        }
        notify.notify_waiters();
        drop(state_file);
    })
}

fn snapshot_state(state: &Mutex<ShellState>, ctx: &ToolContext) -> ShellState {
    let mut guard = state.lock().expect("shell state");
    if guard.cwd.as_os_str().is_empty() {
        guard.cwd = ctx.cwd.clone();
    }
    ShellState {
        cwd: guard.cwd.clone(),
        exports: guard.exports.clone(),
    }
}

fn apply_state_dump(state: &Mutex<ShellState>, state_path: &Path) {
    if let Ok(dump) = std::fs::read_to_string(state_path) {
        let _ = state.lock().expect("shell state").apply_dump(&dump);
    }
}

fn fg_result(status: ExitStatus) -> (bool, String) {
    match status.code() {
        Some(0) => (true, "exit: 0".into()),
        Some(code) => (false, format!("exit: {code}")),
        None => (false, "exit: signal".into()),
    }
}

impl BashTool {
    fn register_background(
        &self,
        args: &BashArgs,
        summary: String,
        child: tokio::process::Child,
        stdout_task: JoinHandle<Capped>,
        stderr_task: JoinHandle<Capped>,
        pgid: i32,
        deadline_at: Option<tokio::time::Instant>,
        state_file: Option<tempfile::NamedTempFile>,
    ) -> ToolRunResult {
        let output = Arc::new(Mutex::new(String::new()));
        let status = Arc::new(Mutex::new(TaskStatus::Running));
        let notify = Arc::new(Notify::new());
        let waiter = spawn_waiter(
            child,
            stdout_task,
            stderr_task,
            output.clone(),
            status.clone(),
            notify.clone(),
            pgid,
            deadline_at,
            state_file,
        );
        let id = self.tasks.insert(BackgroundTask {
            command: args.command.clone(),
            pgid,
            output: output.clone(),
            status,
            notify,
            waiter: Mutex::new(Some(waiter)),
        });
        let existing = output.lock().expect("task output").clone();
        ToolRunResult {
            ok: true,
            prompt_text: background_prompt(&existing, &id),
            summary,
        }
    }

    fn run_immediate_background(
        &self,
        ctx: &ToolContext,
        args: &BashArgs,
        summary: String,
        snapshot: &ShellState,
        timeout_ms: Option<u64>,
    ) -> ToolRunResult {
        let wrapped = snapshot.wrap_restore_only(&args.command);
        let mut child = match spawn_bash(&wrapped, &ctx.cwd) {
            Ok(child) => child,
            Err(err) => return spawn_failed(summary, err),
        };
        let Some(pid) = child.id() else {
            return spawn_failed(summary, "no pid");
        };
        let spawned_at = tokio::time::Instant::now();
        let deadline_at = timeout_ms.map(|ms| spawned_at + Duration::from_millis(ms));
        let (stdout_task, stderr_task) = take_readers(&mut child);
        self.register_background(
            args,
            summary,
            child,
            stdout_task,
            stderr_task,
            pid as i32,
            deadline_at,
            None,
        )
    }
}

#[async_trait]
impl Tool for BashTool {
    type Args = BashArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        "bash"
    }

    fn description(&self) -> &'static str {
        "Run a shell command. timeout is milliseconds (default 120000, max 300000). Use background or block_until_ms for long jobs."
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
                "description": { "type": "string" },
                "background": {
                    "type": "boolean",
                    "description": "Return immediately with a task_id"
                },
                "block_until_ms": {
                    "type": "integer",
                    "description": "Wait this long then background if still running"
                }
            },
            "required": ["command"]
        })
    }

    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output {
        let summary = summary(&args);
        let immediate_bg = args.background == Some(true) || args.block_until_ms == Some(0);
        let block_ms = args.block_until_ms.filter(|ms| *ms > 0);
        let timeout_ms = match (immediate_bg, args.timeout.unwrap_or(0)) {
            (true, 0) => None,
            (_, 0) => Some(120_000),
            (_, n) => Some(n.min(300_000)),
        };
        let snapshot = snapshot_state(&self.state, ctx);

        if immediate_bg {
            return self.run_immediate_background(ctx, &args, summary, &snapshot, timeout_ms);
        }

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
        let wrapped = snapshot.wrap_command(&args.command, &state_path);

        let mut child = match spawn_bash(&wrapped, &ctx.cwd) {
            Ok(child) => child,
            Err(err) => return spawn_failed(summary, err),
        };

        let Some(pid) = child.id() else {
            return spawn_failed(summary, "no pid");
        };
        let pgid = pid as i32;
        self.registry.register(pgid);
        let _guard = RegisteredPgid {
            registry: &self.registry,
            pgid,
        };
        let spawned_at = tokio::time::Instant::now();
        let deadline_at = timeout_ms.map(|ms| spawned_at + Duration::from_millis(ms));
        let (stdout_task, stderr_task) = take_readers(&mut child);

        let deadline_sleep = async {
            if let Some(at) = deadline_at {
                tokio::time::sleep_until(at).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        tokio::pin!(deadline_sleep);

        if let Some(block_ms) = block_ms {
            enum BlockWait {
                Exited(Result<ExitStatus, std::io::Error>),
                Deadline,
                Cancelled,
                Block,
            }
            let wait = tokio::select! {
                biased;
                status = child.wait() => BlockWait::Exited(status),
                _ = &mut deadline_sleep => BlockWait::Deadline,
                _ = ctx.cancel.cancelled() => BlockWait::Cancelled,
                _ = tokio::time::sleep(Duration::from_millis(block_ms)) => BlockWait::Block,
            };
            match wait {
                BlockWait::Exited(Ok(status)) => {
                    let stdout = stdout_task
                        .await
                        .map(|capped| capped.text)
                        .unwrap_or_default();
                    let stderr = stderr_task
                        .await
                        .map(|capped| capped.text)
                        .unwrap_or_default();
                    apply_state_dump(&self.state, &state_path);
                    drop(state_file);
                    let (ok, outcome) = fg_result(status);
                    return ToolRunResult {
                        ok,
                        prompt_text: prompt_text(stdout, stderr, outcome),
                        summary,
                    };
                }
                BlockWait::Exited(Err(err)) => {
                    let _ = stdout_task.await;
                    let _ = stderr_task.await;
                    apply_state_dump(&self.state, &state_path);
                    drop(state_file);
                    return ToolRunResult {
                        ok: false,
                        prompt_text: format!("failed to wait for command: {err}"),
                        summary,
                    };
                }
                BlockWait::Deadline => {
                    kill_pgid(pgid, libc::SIGTERM);
                    let _status = reap_after_signal(&mut child, pgid).await;
                    let stdout = stdout_task
                        .await
                        .map(|capped| capped.text)
                        .unwrap_or_default();
                    let stderr = stderr_task
                        .await
                        .map(|capped| capped.text)
                        .unwrap_or_default();
                    apply_state_dump(&self.state, &state_path);
                    drop(state_file);
                    return ToolRunResult {
                        ok: false,
                        prompt_text: prompt_text(
                            stdout,
                            stderr,
                            format!("timeout after {}ms", timeout_ms.unwrap_or(0)),
                        ),
                        summary,
                    };
                }
                BlockWait::Cancelled => {
                    kill_pgid(pgid, libc::SIGTERM);
                    let _status = reap_after_signal(&mut child, pgid).await;
                    let stdout = stdout_task
                        .await
                        .map(|capped| capped.text)
                        .unwrap_or_default();
                    let stderr = stderr_task
                        .await
                        .map(|capped| capped.text)
                        .unwrap_or_default();
                    apply_state_dump(&self.state, &state_path);
                    drop(state_file);
                    return ToolRunResult {
                        ok: false,
                        prompt_text: prompt_text(stdout, stderr, "cancelled".into()),
                        summary,
                    };
                }
                BlockWait::Block => {
                    self.registry.clear(pgid);
                    return self.register_background(
                        &args,
                        summary,
                        child,
                        stdout_task,
                        stderr_task,
                        pgid,
                        deadline_at,
                        Some(state_file),
                    );
                }
            }
        }

        let termination = tokio::select! {
            status = child.wait() => match status {
                Ok(status) => Termination::Exited(status),
                Err(err) => {
                    let _ = stdout_task.await;
                    let _ = stderr_task.await;
                    apply_state_dump(&self.state, &state_path);
                    drop(state_file);
                    return ToolRunResult {
                        ok: false,
                        prompt_text: format!("failed to wait for command: {err}"),
                        summary,
                    };
                }
            },
            _ = deadline_sleep => Termination::Timeout,
            _ = ctx.cancel.cancelled() => Termination::Cancelled,
        };

        let (ok, outcome) = match termination {
            Termination::Exited(status) => fg_result(status),
            term @ (Termination::Timeout | Termination::Cancelled) => {
                kill_pgid(pgid, libc::SIGTERM);
                let _status = reap_after_signal(&mut child, pgid).await;
                let outcome = match term {
                    Termination::Timeout => {
                        format!("timeout after {}ms", timeout_ms.unwrap_or(0))
                    }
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

        apply_state_dump(&self.state, &state_path);
        drop(state_file);

        ToolRunResult {
            ok,
            prompt_text: prompt_text(stdout, stderr, outcome),
            summary,
        }
    }
}
