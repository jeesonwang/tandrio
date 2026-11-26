use std::sync::atomic::{AtomicU64, AtomicUsize};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::backends::{
    combine_model_text, command_model_text, ByteStream, CommandBackend, CommandCompletion,
    CommandExit, CommandHandle, CommandOutput, CommandSpec,
};
use crate::bridge::BashRegistry;
use crate::presentation::{clamp_display_text, ExecuteDisplay, ToolDisplayData, MAX_DISPLAY_BYTES};
use crate::shell_state::ShellState;
use crate::tasks::{finished_status, BackgroundTask, TaskRegistry, TaskStatus};
use crate::tool::{Tool, ToolContext, ToolOutputDelta, ToolRunResult};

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
    pub backend: Arc<dyn CommandBackend>,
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

fn summary(args: &BashArgs) -> String {
    match args.description.as_deref() {
        Some(desc) if !desc.is_empty() => format!("{desc}\n$ {}", args.command),
        _ => args.command.clone(),
    }
}

fn prompt_text(stdout: String, stderr: String, outcome: String) -> String {
    let mut body = combine_model_text(&stdout, &stderr);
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

fn backend_failure(summary: String, phase: &str, err: crate::BackendError) -> ToolRunResult {
    use crate::BackendErrorKind;
    let outcome = if err.kind() == BackendErrorKind::Cancelled {
        protocol::InvocationOutcome::Cancelled
    } else {
        protocol::InvocationOutcome::Failed
    };
    // Backend messages can contain client responses, environment values or
    // command output. Only controlled categories reach model-visible history.
    let detail = match err.kind() {
        BackendErrorKind::NotFound => "resource not found",
        BackendErrorKind::Denied
            if err.message == "sandbox required but no OS sandbox is available" =>
        {
            "sandbox required but no OS sandbox is available"
        }
        BackendErrorKind::Denied => "permission denied",
        BackendErrorKind::Unsupported => "operation unsupported",
        BackendErrorKind::Conflict => "operation conflict",
        BackendErrorKind::CommitUnknown => "operation outcome unconfirmed",
        BackendErrorKind::Cancelled => "cancelled",
        BackendErrorKind::Io => "backend I/O error",
    };
    ToolRunResult::from_outcome(
        outcome,
        format!("failed to {phase} command: {detail}"),
        summary,
    )
}

fn spawn_failed(summary: String, err: crate::BackendError) -> ToolRunResult {
    backend_failure(summary, "spawn", err)
}

fn execute_display(
    command: &str,
    task_id: Option<String>,
    terminal_id: Option<String>,
) -> ToolDisplayData {
    ToolDisplayData::Execute(ExecuteDisplay {
        command: clamp_display_text(command, MAX_DISPLAY_BYTES),
        task_id,
        terminal_id,
    })
}

fn foreground_result(
    ok: bool,
    prompt_text: String,
    summary: String,
    command: &str,
    terminal_id: Option<String>,
) -> ToolRunResult {
    let result = ToolRunResult::new(ok, prompt_text, summary);
    if ok {
        result.with_display(execute_display(command, None, terminal_id))
    } else {
        result
    }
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

fn apply_snapshot(state: &Mutex<ShellState>, snapshot: &crate::ShellStateSnapshot) {
    let mut guard = state.lock().expect("shell state");
    guard.cwd = snapshot.cwd.clone();
    guard.exports = snapshot.exports.clone();
}

fn fg_result(exit: &CommandExit) -> (bool, String) {
    if exit.timed_out {
        return (false, String::new());
    }
    if exit.cancelled {
        return (false, "cancelled".into());
    }
    match exit.code {
        Some(0) => (true, "exit: 0".into()),
        Some(code) => (false, format!("exit: {code}")),
        None => (false, "exit: signal".into()),
    }
}

fn stream_sink(ctx: &ToolContext) -> Option<Arc<dyn Fn(String) + Send + Sync>> {
    let tx = ctx.output.clone()?;
    Some(Arc::new(move |text: String| {
        let _ = tx.try_send(ToolOutputDelta { text, bytes: None });
    }))
}

fn byte_stream_sink(ctx: &ToolContext) -> Option<ByteStream> {
    let tx = ctx.output.clone()?;
    Some(Arc::new(move |bytes: Vec<u8>, text: String| {
        let _ = tx.try_send(ToolOutputDelta {
            text,
            bytes: Some(bytes),
        });
    }))
}

struct ForegroundGuard {
    registry: Arc<BashRegistry>,
    generation: u64,
    link: JoinHandle<()>,
}

impl Drop for ForegroundGuard {
    fn drop(&mut self) {
        self.link.abort();
        self.registry.disarm(self.generation);
    }
}

fn spawn_waiter(
    handle: Arc<dyn CommandHandle>,
    output: Arc<Mutex<String>>,
    status: Arc<Mutex<TaskStatus>>,
    notify: Arc<Notify>,
    completed_seq: Arc<AtomicU64>,
    tasks: Arc<TaskRegistry>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let completion = match handle.wait_completion().await {
            Ok(completion) => completion,
            Err(_) => {
                let mut text = output.lock().expect("task output");
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str("command completion unconfirmed");
                drop(text);
                let mut slot = status.lock().expect("task status");
                if slot.is_running() {
                    *slot = TaskStatus::Unconfirmed;
                }
                drop(slot);
                notify.notify_waiters();
                return;
            }
        };
        {
            let mut slot = status.lock().expect("task status");
            if slot.is_running() {
                let exit = &completion.exit;
                *slot = TaskStatus::CleanupPending {
                    code: exit.code,
                    signal: exit.signal,
                    timed_out: exit.timed_out,
                    cancelled: exit.cancelled,
                    output_failed: completion.output_failed,
                };
            }
        }
        let mut text = match handle.output(None).await {
            Ok(output) => command_model_text(&output),
            Err(_) => String::new(),
        };
        if completion.output_failed {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str("command output delivery failed");
        }
        *output.lock().expect("task output") = text;
        if handle.release().await.is_err() {
            let mut text = output.lock().expect("task output");
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str("command cleanup unconfirmed");
            drop(text);
            let mut slot = status.lock().expect("task status");
            if slot.is_running() {
                let exit = &completion.exit;
                *slot = TaskStatus::CleanupUnconfirmed {
                    code: exit.code,
                    signal: exit.signal,
                    timed_out: exit.timed_out,
                    cancelled: exit.cancelled,
                    output_failed: completion.output_failed,
                };
            }
            drop(slot);
            notify.notify_waiters();
            return;
        }
        {
            let mut slot = status.lock().expect("task status");
            if slot.is_running() {
                let exit = &completion.exit;
                *slot = finished_status(
                    exit.code,
                    exit.signal,
                    exit.timed_out,
                    exit.cancelled,
                    completion.output_failed,
                );
            }
        }
        notify.notify_waiters();
        tasks.mark_completed(&completed_seq);
    })
}

fn announce_terminal(
    ctx: &ToolContext,
    handle: &Arc<dyn CommandHandle>,
) -> Result<(), Box<crate::BackendError>> {
    if let (Some(observer), Some(id)) = (&ctx.terminal_observer, handle.terminal_label()) {
        handle.attach_presentation(observer.created(&id)?);
    }
    Ok(())
}

impl BashTool {
    fn retain_task(
        &self,
        handle: Arc<dyn CommandHandle>,
        output: Arc<Mutex<String>>,
        command: &str,
        status: TaskStatus,
    ) -> String {
        self.tasks.insert(BackgroundTask {
            command: command.to_string(),
            handle,
            output,
            status: Arc::new(Mutex::new(status)),
            notify: Arc::new(Notify::new()),
            waiter: Mutex::new(None),
            pump: Mutex::new(None),
            completed_seq: Arc::new(AtomicU64::new(0)),
            active_waiters: Arc::new(AtomicUsize::new(0)),
        })
    }

    fn retain_unconfirmed(
        &self,
        handle: Arc<dyn CommandHandle>,
        output: Option<Arc<Mutex<String>>>,
        command: &str,
        summary: String,
        error: crate::BackendError,
    ) -> ToolRunResult {
        let output = output.unwrap_or_else(|| Arc::new(Mutex::new(String::new())));
        {
            let mut text = output.lock().expect("task output");
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str("command completion unconfirmed");
        }
        let id = self.retain_task(handle, output, command, TaskStatus::Unconfirmed);
        let mut result = backend_failure(summary, "wait for", error);
        result
            .prompt_text
            .push_str(&format!("\ncommand completion unconfirmed\ntask_id: {id}"));
        result
    }

    fn register_background(
        &self,
        command: &str,
        summary: String,
        handle: Arc<dyn CommandHandle>,
        output: Arc<Mutex<String>>,
    ) -> ToolRunResult {
        let status = Arc::new(Mutex::new(TaskStatus::Running));
        let notify = Arc::new(Notify::new());
        let completed_seq = Arc::new(AtomicU64::new(0));
        let terminal_id = handle.terminal_label();
        let waiter = spawn_waiter(
            Arc::clone(&handle),
            output.clone(),
            status.clone(),
            notify.clone(),
            completed_seq.clone(),
            self.tasks.clone(),
        );
        let id = self.tasks.insert(BackgroundTask {
            command: command.to_string(),
            handle,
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
            .with_display(execute_display(command, Some(id), terminal_id))
    }

    async fn finish_foreground(
        &self,
        handle: Arc<dyn CommandHandle>,
        completion: CommandCompletion,
        summary: String,
        command: &str,
        timeout_ms: Option<u64>,
    ) -> ToolRunResult {
        let exit = completion.exit;
        if let Some(shell) = &exit.shell {
            apply_snapshot(&self.state, shell);
        }
        let output = handle.output(None).await;
        let snapshot_failed = output.is_err();
        let output = output.unwrap_or_else(|_| CommandOutput::empty(crate::OutputView::Snapshot));
        let cleanup_id = if handle.release().await.is_err() {
            Some(self.retain_task(
                handle,
                Arc::new(Mutex::new(command_model_text(&output))),
                command,
                TaskStatus::CleanupUnconfirmed {
                    code: exit.code,
                    signal: exit.signal,
                    timed_out: exit.timed_out,
                    cancelled: exit.cancelled,
                    output_failed: completion.output_failed || snapshot_failed,
                },
            ))
        } else {
            None
        };
        let (mut ok, mut outcome) = if exit.timed_out {
            (
                false,
                format!("timeout after {}ms", timeout_ms.unwrap_or(0)),
            )
        } else {
            fg_result(&exit)
        };
        if completion.output_failed {
            ok = false;
            if !outcome.is_empty() {
                outcome.push_str("; ");
            }
            outcome.push_str("command output delivery failed");
        }
        let mut summary = summary;
        if snapshot_failed {
            ok = false;
            let detail = "command output snapshot unavailable";
            if !outcome.is_empty() {
                outcome.push_str("; ");
            }
            outcome.push_str(detail);
            // The V1 failure content takes its reason from the tool summary.
            summary.push('\n');
            summary.push_str(detail);
        }
        if let Some(id) = cleanup_id {
            ok = false;
            if !outcome.is_empty() {
                outcome.push_str("; ");
            }
            outcome.push_str(&format!("command cleanup unconfirmed\ntask_id: {id}"));
        }
        let mut result = foreground_result(
            ok,
            prompt_text(output.stdout_text(), output.stderr_text(), outcome),
            summary,
            command,
            // A successful foreground result follows a confirmed release.
            // Reusing the released reference would publish a stale terminal.
            None,
        );
        if exit.cancelled && !exit.timed_out {
            result.outcome = protocol::InvocationOutcome::Cancelled;
        }
        result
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
        let live = if immediate_bg || block_ms.is_some() {
            Some(Arc::new(Mutex::new(String::new())))
        } else {
            None
        };
        let command = if self.backend.accepts_shell_wrapper() {
            snapshot.wrap_restore_only(&args.command)
        } else {
            args.command.clone()
        };
        let mut spec = CommandSpec::new(
            command,
            ctx.cwd.clone(),
            Default::default(),
            timeout_ms
                .map(Duration::from_millis)
                .unwrap_or(Duration::MAX),
            ctx.execution_owner.clone(),
            ctx.sandbox,
        );
        spec.restored_shell = Some(snapshot.snapshot());
        // ACP confirmation must not downgrade RequireSandbox.
        spec.acp_confirmed = ctx.acp_confirmed;
        spec.capture_shell_state = !immediate_bg;
        spec.stream = stream_sink(ctx);
        spec.byte_stream = byte_stream_sink(ctx);
        spec.output_observer = ctx.output_observer.clone();
        spec.live_output = live.clone();

        let cancel = if immediate_bg {
            CancellationToken::new()
        } else {
            let (generation, bash_cancel) = self.registry.arm();
            let parent = ctx.cancel.clone();
            let linked = bash_cancel.clone();
            // Same token the supervisor selects on. The link task can lag a poll.
            let supervisor_cancel = bash_cancel.clone();
            let link = tokio::spawn(async move {
                parent.cancelled().await;
                linked.cancel();
            });
            let _guard = ForegroundGuard {
                registry: Arc::clone(&self.registry),
                generation,
                link,
            };
            let spawned = match self.backend.spawn(spec, bash_cancel).await {
                Ok(handle) => handle,
                Err(err) => return spawn_failed(summary, err),
            };
            if let Err(err) = announce_terminal(ctx, &spawned) {
                spawned.request_kill();
                let _ = spawned.kill().await;
                let _ = spawned.release().await;
                return spawn_failed(summary, *err);
            }
            if let Some(block_ms) = block_ms {
                // Grace keeps wait() pending after cancel or timeout; those arms
                // stay ahead of block_until.
                let deadline_at =
                    timeout_ms.map(|ms| tokio::time::Instant::now() + Duration::from_millis(ms));
                let step = tokio::select! {
                    biased;
                    exit = spawned.wait_completion() => BlockStep::Exited(exit),
                    _ = ctx.cancel.cancelled() => BlockStep::Cancelled,
                    _ = async {
                        if let Some(at) = deadline_at {
                            tokio::time::sleep_until(at).await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => BlockStep::Deadline,
                    _ = tokio::time::sleep(Duration::from_millis(block_ms)) => {
                        BlockStep::Background
                    }
                };
                let exit_result = match step {
                    BlockStep::Exited(result) => result,
                    BlockStep::Cancelled => {
                        supervisor_cancel.cancel();
                        spawned.wait_completion().await
                    }
                    BlockStep::Deadline => spawned.wait_completion().await,
                    BlockStep::Background => {
                        let output = live.unwrap_or_else(|| Arc::new(Mutex::new(String::new())));
                        return self.register_background(&args.command, summary, spawned, output);
                    }
                };
                match exit_result {
                    Ok(exit) => {
                        return self
                            .finish_foreground(spawned, exit, summary, &args.command, timeout_ms)
                            .await;
                    }
                    Err(err) => {
                        return self.retain_unconfirmed(
                            spawned,
                            live.clone(),
                            &args.command,
                            summary,
                            err,
                        );
                    }
                }
            }
            let exit = match spawned.wait_completion().await {
                Ok(exit) => exit,
                Err(err) => {
                    return self.retain_unconfirmed(
                        spawned,
                        live.clone(),
                        &args.command,
                        summary,
                        err,
                    );
                }
            };
            return self
                .finish_foreground(spawned, exit, summary, &args.command, timeout_ms)
                .await;
        };

        let handle = match self.backend.spawn(spec, cancel).await {
            Ok(handle) => handle,
            Err(err) => return spawn_failed(summary, err),
        };
        if let Err(err) = announce_terminal(ctx, &handle) {
            handle.request_kill();
            let _ = handle.kill().await;
            let _ = handle.release().await;
            return spawn_failed(summary, *err);
        }
        let output = live.unwrap_or_else(|| Arc::new(Mutex::new(String::new())));
        self.register_background(&args.command, summary, handle, output)
    }
}

enum BlockStep {
    Exited(crate::BackendResult<CommandCompletion>),
    Cancelled,
    Deadline,
    Background,
}
