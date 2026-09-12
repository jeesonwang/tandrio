use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::mpsc::Sender;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::bridge::BashRegistry;
use crate::presentation::{clamp_display_text, ExecuteDisplay, ToolDisplayData, MAX_DISPLAY_BYTES};
use crate::shell_state::{private_state_file, ShellState};
use crate::tasks::{kill_pgid, BackgroundTask, TaskRegistry, TaskStatus};
use crate::tool::{Tool, ToolContext, ToolOutputDelta, ToolRunResult};

const OUTPUT_BUDGET: usize = 32 * 1024;
const STREAM_FLUSH: usize = 512;
const SIGTERM_GRACE: Duration = Duration::from_millis(200);
const REAP_TIMEOUT: Duration = Duration::from_millis(500);

fn schema_default_timeout_ms() -> Option<u64> {
    Some(120_000)
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BashArgs {
    #[schemars(description = "The bash command to run.")]
    pub command: String,
    #[serde(
        default,
        deserialize_with = "crate::serde_lenient::deserialize_lenient_option_u64"
    )]
    #[schemars(
        with = "crate::schema::IntegerSchema",
        default = "schema_default_timeout_ms",
        description = "Optional timeout in milliseconds (max 300000). Default: 120000 (2 minutes), enforced for foreground commands only."
    )]
    pub timeout: Option<u64>,
    #[schemars(
        description = "One sentence explanation as to why this command needs to be run and how it contributes to the goal."
    )]
    pub description: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "Set to true for long-running commands that should run in the background (e.g., dev servers, long builds). Returns a task id immediately while the command keeps running in the background. Check on it later with the get_task_output tool. You do not need to use '&' at the end of the command when using this parameter."
    )]
    pub background: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::serde_lenient::deserialize_lenient_option_u64"
    )]
    #[schemars(
        with = "crate::schema::IntegerSchema",
        description = "Wait this long then background if still running. 0 is the same as background=true."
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

struct CappedAcc {
    head: Vec<u8>,
    tail: Vec<u8>,
    total: usize,
    budget: usize,
}

impl CappedAcc {
    fn new(budget: usize) -> Self {
        Self {
            head: Vec::new(),
            tail: Vec::new(),
            total: 0,
            budget,
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        let keep = self.budget / 2;
        self.total += chunk.len();
        if self.head.len() < keep {
            let take = (keep - self.head.len()).min(chunk.len());
            self.head.extend_from_slice(&chunk[..take]);
            if take < chunk.len() {
                push_tail(&mut self.tail, keep, &chunk[take..]);
            }
        } else {
            push_tail(&mut self.tail, keep, chunk);
        }
    }

    fn text(&self) -> String {
        if self.total <= self.budget {
            let mut all = self.head.clone();
            all.extend_from_slice(&self.tail);
            String::from_utf8_lossy(&all).into_owned()
        } else {
            let head_s = String::from_utf8_lossy(&self.head);
            let tail_s = String::from_utf8_lossy(&self.tail);
            format!(
                "{head_s}\n\n[truncated {} bytes]\n\n{tail_s}",
                self.total.saturating_sub(self.budget)
            )
        }
    }
}

struct LiveParts {
    stdout: String,
    stderr: String,
}

struct LivePublish {
    combined: Arc<Mutex<String>>,
    parts: Arc<Mutex<LiveParts>>,
    is_stderr: bool,
}

impl LivePublish {
    fn set(&self, text: String) {
        let formatted = {
            let mut parts = self.parts.lock().expect("live parts");
            if self.is_stderr {
                parts.stderr = text;
            } else {
                parts.stdout = text;
            }
            combined_output(&parts.stdout, &parts.stderr)
        };
        *self.combined.lock().expect("task output") = formatted;
    }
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

fn complete_utf8_prefix(bytes: &[u8]) -> usize {
    let mut offset = 0;
    while offset < bytes.len() {
        match std::str::from_utf8(&bytes[offset..]) {
            Ok(_) => return bytes.len(),
            Err(error) => match error.error_len() {
                Some(invalid) => offset += error.valid_up_to() + invalid,
                None => return offset + error.valid_up_to(),
            },
        }
    }
    bytes.len()
}

fn flush_stream(pending: &mut Vec<u8>, emit_len: usize, output: Option<&Sender<ToolOutputDelta>>) {
    if emit_len == 0 {
        return;
    }
    if let Some(tx) = output {
        let text = String::from_utf8_lossy(&pending[..emit_len]).into_owned();
        let _ = tx.try_send(ToolOutputDelta { text });
    }
    pending.drain(..emit_len);
}

fn push_stream(pending: &mut Vec<u8>, chunk: &[u8], output: Option<&Sender<ToolOutputDelta>>) {
    if output.is_none() {
        return;
    }
    let mut start = 0;
    for (i, byte) in chunk.iter().copied().enumerate() {
        if byte == b'\n' {
            pending.extend_from_slice(&chunk[start..=i]);
            let emit_len = pending.len();
            flush_stream(pending, emit_len, output);
            start = i + 1;
        }
    }
    if start < chunk.len() {
        pending.extend_from_slice(&chunk[start..]);
    }
    while pending.len() >= STREAM_FLUSH {
        let emit_len = complete_utf8_prefix(&pending[..STREAM_FLUSH]);
        if emit_len == 0 {
            break;
        }
        flush_stream(pending, emit_len, output);
    }
}

async fn read_capped<R: AsyncRead + Unpin>(
    mut reader: R,
    budget: usize,
    live: Option<LivePublish>,
    output: Option<&Sender<ToolOutputDelta>>,
) -> Capped {
    let mut acc = CappedAcc::new(budget);
    let mut buf = vec![0u8; 8192];
    let mut pending = Vec::new();

    loop {
        match reader.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                acc.push(&buf[..n]);
                if let Some(ref live) = live {
                    live.set(acc.text());
                }
                push_stream(&mut pending, &buf[..n], output);
            }
            Err(_) => break,
        }
    }

    let emit_len = pending.len();
    flush_stream(&mut pending, emit_len, output);

    let text = acc.text();
    if let Some(ref live) = live {
        live.set(text.clone());
    }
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

fn split_live(live: Option<Arc<Mutex<String>>>) -> (Option<LivePublish>, Option<LivePublish>) {
    let combined = match live {
        Some(combined) => combined,
        None => return (None, None),
    };
    let parts = Arc::new(Mutex::new(LiveParts {
        stdout: String::new(),
        stderr: String::new(),
    }));
    (
        Some(LivePublish {
            combined: combined.clone(),
            parts: parts.clone(),
            is_stderr: false,
        }),
        Some(LivePublish {
            combined,
            parts,
            is_stderr: true,
        }),
    )
}

fn take_readers(
    child: &mut tokio::process::Child,
    live: Option<Arc<Mutex<String>>>,
    output: Option<Sender<ToolOutputDelta>>,
) -> (JoinHandle<Capped>, JoinHandle<Capped>) {
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (stdout_live, stderr_live) = split_live(live);
    let stdout_output = output.clone();
    let stderr_output = output;
    let stdout_task = tokio::spawn(async move {
        match stdout {
            Some(pipe) => {
                read_capped(pipe, OUTPUT_BUDGET / 2, stdout_live, stdout_output.as_ref()).await
            }
            None => Capped {
                text: String::new(),
            },
        }
    });
    let stderr_task = tokio::spawn(async move {
        match stderr {
            Some(pipe) => {
                read_capped(pipe, OUTPUT_BUDGET / 2, stderr_live, stderr_output.as_ref()).await
            }
            None => Capped {
                text: String::new(),
            },
        }
    });
    (stdout_task, stderr_task)
}

fn spawn_failed(summary: String, err: impl std::fmt::Display) -> ToolRunResult {
    ToolRunResult::new(false, format!("failed to spawn command: {err}"), summary)
}

fn execute_display(command: &str, task_id: Option<String>) -> ToolDisplayData {
    ToolDisplayData::Execute(ExecuteDisplay {
        command: clamp_display_text(command, MAX_DISPLAY_BYTES),
        task_id,
    })
}

fn foreground_result(
    ok: bool,
    prompt_text: String,
    summary: String,
    command: &str,
) -> ToolRunResult {
    let result = ToolRunResult::new(ok, prompt_text, summary);
    if ok {
        result.with_display(execute_display(command, None))
    } else {
        result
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

struct BackgroundRun {
    child: tokio::process::Child,
    stdout_task: JoinHandle<Capped>,
    stderr_task: JoinHandle<Capped>,
    output: Arc<Mutex<String>>,
    pgid: i32,
    deadline_at: Option<tokio::time::Instant>,
    state_file: Option<tempfile::NamedTempFile>,
}

fn spawn_waiter(
    run: BackgroundRun,
    status: Arc<Mutex<TaskStatus>>,
    notify: Arc<Notify>,
    completed_seq: Arc<AtomicU64>,
    tasks: Arc<TaskRegistry>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let BackgroundRun {
            mut child,
            stdout_task,
            stderr_task,
            output,
            pgid,
            deadline_at,
            state_file,
        } = run;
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
        tasks.mark_completed(&completed_seq);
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
    if let Ok(dump) = std::fs::read(state_path) {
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
        run: BackgroundRun,
    ) -> ToolRunResult {
        let status = Arc::new(Mutex::new(TaskStatus::Running));
        let notify = Arc::new(Notify::new());
        let completed_seq = Arc::new(AtomicU64::new(0));
        let output = run.output.clone();
        let pgid = run.pgid;
        let waiter = spawn_waiter(
            run,
            status.clone(),
            notify.clone(),
            completed_seq.clone(),
            self.tasks.clone(),
        );
        let id = self.tasks.insert(BackgroundTask {
            command: args.command.clone(),
            pgid,
            output: output.clone(),
            status,
            notify,
            waiter: Mutex::new(Some(waiter)),
            pump: Mutex::new(None),
            completed_seq,
            active_waiters: Arc::new(AtomicUsize::new(0)),
        });
        let existing = output.lock().expect("task output").clone();
        ToolRunResult::new(true, background_prompt(&existing, &id), summary)
            .with_display(execute_display(&args.command, Some(id)))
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
        let output = Arc::new(Mutex::new(String::new()));
        let (stdout_task, stderr_task) =
            take_readers(&mut child, Some(output.clone()), ctx.output.clone());
        self.register_background(
            args,
            summary,
            BackgroundRun {
                child,
                stdout_task,
                stderr_task,
                output,
                pgid: pid as i32,
                deadline_at,
                state_file: None,
            },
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
        "Run a bash command and return its output.\n\n\
         Usage notes:\n\
         - You can specify an optional timeout in milliseconds (up to 300000ms). If not specified, foreground commands will timeout after 120000ms. Background tasks are not bounded by the default: with timeout omitted or 0 they run until they exit or are killed; a positive timeout still applies.\n\
         - Timeout enforcement: when the timeout fires, the wrapper kills the child process group (SIGTERM, escalated to SIGKILL after a ~200ms grace period). Descendants that did not detach via `setsid` / `nohup` will also be killed. `timeout: 0` in `background: true` mode disables the wrapper timeout entirely; the child's lifetime is owned by the model via kill_task.\n\
         - If the output exceeds 32768 bytes, the middle is truncated (you keep the beginning and end).\n\
         - You can use the background parameter to run the command in the background (e.g., dev servers, long builds): it returns a task id immediately and keeps running in the background. Check on it later with the get_task_output tool. You do not need to use '&' at the end of the command when using this parameter.\n\
         - block_until_ms waits this long then backgrounds the command if it is still running. 0 is the same as background=true."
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
                return ToolRunResult::new(
                    false,
                    format!("failed to create shell state file: {err}"),
                    summary,
                );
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
        let output = Arc::new(Mutex::new(String::new()));
        let live = if block_ms.is_some() {
            Some(output.clone())
        } else {
            None
        };
        let (stdout_task, stderr_task) = take_readers(&mut child, live, ctx.output.clone());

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
                    return foreground_result(
                        ok,
                        prompt_text(stdout, stderr, outcome),
                        summary,
                        &args.command,
                    );
                }
                BlockWait::Exited(Err(err)) => {
                    let _ = stdout_task.await;
                    let _ = stderr_task.await;
                    apply_state_dump(&self.state, &state_path);
                    drop(state_file);
                    return ToolRunResult::new(
                        false,
                        format!("failed to wait for command: {err}"),
                        summary,
                    );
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
                    return ToolRunResult::new(
                        false,
                        prompt_text(
                            stdout,
                            stderr,
                            format!("timeout after {}ms", timeout_ms.unwrap_or(0)),
                        ),
                        summary,
                    );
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
                    return ToolRunResult::new(
                        false,
                        prompt_text(stdout, stderr, "cancelled".into()),
                        summary,
                    );
                }
                BlockWait::Block => {
                    self.registry.clear(pgid);
                    return self.register_background(
                        &args,
                        summary,
                        BackgroundRun {
                            child,
                            stdout_task,
                            stderr_task,
                            output,
                            pgid,
                            deadline_at,
                            state_file: Some(state_file),
                        },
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
                    return ToolRunResult::new(
                        false,
                        format!("failed to wait for command: {err}"),
                        summary,
                    );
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

        foreground_result(
            ok,
            prompt_text(stdout, stderr, outcome),
            summary,
            &args.command,
        )
    }
}
