use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::process_group::{
    group_is_gone, pgid_has_live_members, reap_leader, spawn_pgid_leader_with_pipes, stop_leader,
    terminate_controlled_pgid, wait_leader_unreaped, ChildOwnershipGuard, LeaderExit,
};
use async_trait::async_trait;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::shell_state::{append_shell_state_capture, OwnedStateDump, READONLY_STARTUP_ENV_KEYS};
use crate::ShellEnvironmentEvidence;

use super::command::{
    command_model_text, ensure_command_sandbox, ByteSpan, ByteStream, CommandBackend,
    CommandCompletion, CommandExit, CommandHandle, CommandOutput, CommandSpec, OutputCursor,
    OutputView, RawLogSink,
};
use super::{BackendError, BackendResult};

const OUTPUT_BUDGET: usize = 32 * 1024;
const STREAM_FLUSH: usize = 512;

pub struct NativeCommandBackend {
    creates: AtomicUsize,
    spawns: AtomicUsize,
}

impl Default for NativeCommandBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl NativeCommandBackend {
    pub fn new() -> Self {
        Self {
            creates: AtomicUsize::new(0),
            spawns: AtomicUsize::new(0),
        }
    }

    pub fn creates(&self) -> usize {
        self.creates.load(Ordering::SeqCst)
    }

    pub fn spawns(&self) -> usize {
        self.spawns.load(Ordering::SeqCst)
    }
}

struct CappedAcc {
    head: Vec<u8>,
    tail: Vec<u8>,
    total: usize,
    budget: usize,
    /// Absolute end of `head`. Retained head always starts at offset 0.
    head_end: u64,
    /// Absolute start of `tail` once `tail` is non-empty.
    tail_start: u64,
}

impl CappedAcc {
    fn new(budget: usize) -> Self {
        Self {
            head: Vec::new(),
            tail: Vec::new(),
            total: 0,
            budget,
            head_end: 0,
            tail_start: 0,
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        let keep = self.budget / 2;
        let mut at = self.total as u64;
        self.total += chunk.len();
        if self.head.len() < keep {
            let take = (keep - self.head.len()).min(chunk.len());
            self.head.extend_from_slice(&chunk[..take]);
            self.head_end = self.head.len() as u64;
            at += take as u64;
            if take < chunk.len() {
                self.append_tail(keep, &chunk[take..], at);
            }
        } else {
            self.append_tail(keep, chunk, at);
        }
    }

    fn append_tail(&mut self, keep: usize, data: &[u8], at: u64) {
        self.tail.extend_from_slice(data);
        let end = at + data.len() as u64;
        if self.tail.len() > keep {
            let excess = self.tail.len() - keep;
            self.tail.drain(..excess);
        }
        self.tail_start = end - self.tail.len() as u64;
    }

    fn gap(&self) -> Option<ByteSpan> {
        if self.tail.is_empty() || self.head_end >= self.tail_start {
            return None;
        }
        Some(ByteSpan {
            start: self.head_end,
            end: self.tail_start,
        })
    }
}

struct Shared {
    stdout: Mutex<CappedAcc>,
    stderr: Mutex<CappedAcc>,
    exit: Mutex<Option<CommandExit>>,
    notify: Notify,
    kill: CancellationToken,
    output_failure: CancellationToken,
    output_failed: AtomicBool,
    cleanup_unconfirmed: AtomicBool,
    drain_incomplete: AtomicBool,
    dump: Mutex<Option<OwnedStateDump>>,
    owner: protocol::ExecutionOwner,
    live: Option<Arc<Mutex<String>>>,
}

struct NativeHandle {
    started_at: tokio::time::Instant,
    reaped: CancellationToken,
    pgid: i32,
    shared: Arc<Shared>,
    supervisor: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for NativeHandle {
    fn drop(&mut self) {
        // The supervisor owns the child and pipe readers. Ask it to stop and
        // let it retain those resources until the actual child exit is reaped.
        self.shared.kill.cancel();
        self.supervisor.lock().expect("supervisor").take();
    }
}

#[async_trait]
impl CommandBackend for NativeCommandBackend {
    fn is_native(&self) -> bool {
        true
    }

    fn shell_capability(&self) -> super::BackendShell {
        crate::shell_state::resolve_posix_shell().clone()
    }

    fn readonly_env_policy(&self) -> super::ReadonlyEnvPolicy {
        super::ReadonlyEnvPolicy::InheritsHostProcess
    }

    fn native_shell_environment_backend(&self) -> Option<&Self> {
        Some(self)
    }

    async fn spawn(
        &self,
        spec: CommandSpec,
        cancel: CancellationToken,
    ) -> BackendResult<Arc<dyn CommandHandle>> {
        if let Some(approved) = &spec.approved_shell_environment {
            ensure_command_sandbox(&spec, false)?;
            if cancel.is_cancelled() {
                return Err(BackendError::cancelled());
            }
            let exports = spec
                .restored_shell
                .as_ref()
                .map_or("", |state| state.exports.as_str());
            let current = ShellEnvironmentEvidence::capture_for_exports(
                self,
                exports,
                spec.clean_readonly_env,
            );
            if **approved != current || !spec.env.is_empty() {
                return Err(BackendError::conflict("approved shell environment changed"));
            }
        }
        self.spawn_local(spec, cancel, || Ok::<(), Box<BackendError>>(()))
            .map_err(BackendError::from)
    }
}

impl NativeCommandBackend {
    /// Called synchronously by Bash while its approved state is locked. The
    /// only per-call environment overrides on this path are Bash's defaults.
    pub(crate) fn spawn_local<E: From<BackendError>>(
        &self,
        spec: CommandSpec,
        cancel: CancellationToken,
        before_spawn: impl FnOnce() -> Result<(), E>,
    ) -> Result<Arc<dyn CommandHandle>, E> {
        // No OS sandbox is implemented. Required fails before any file or process.
        ensure_command_sandbox(&spec, false).map_err(|err| *err)?;
        self.creates.fetch_add(1, Ordering::SeqCst);
        let dump = if spec.capture_shell_state {
            Some(
                OwnedStateDump::create(spec.owner.clone())
                    .map_err(|err| BackendError::io(err.to_string()))?,
            )
        } else {
            None
        };
        let command = match &dump {
            Some(dump) => append_shell_state_capture(&spec.command, dump.path()),
            None => spec.command.clone(),
        };
        let command = shell_command(
            &command,
            &spec.cwd,
            &spec.env,
            spec.clean_readonly_env,
            spec.approved_shell_environment.as_deref(),
        );
        if spec.approved_shell_environment.is_some() && cancel.is_cancelled() {
            return Err(BackendError::cancelled().into());
        }
        before_spawn()?;
        let (child, stdout, stderr) = spawn_pgid_leader_with_pipes(command)
            .map_err(|err| BackendError::io(err.to_string()))?;
        let started_at = tokio::time::Instant::now();
        self.spawns.fetch_add(1, Ordering::SeqCst);
        let deadline = if spec.deadline == Duration::MAX {
            None
        } else {
            Some(started_at + spec.deadline)
        };
        let shared = Arc::new(Shared {
            stdout: Mutex::new(CappedAcc::new(OUTPUT_BUDGET / 2)),
            stderr: Mutex::new(CappedAcc::new(OUTPUT_BUDGET / 2)),
            exit: Mutex::new(None),
            notify: Notify::new(),
            kill: CancellationToken::new(),
            output_failure: CancellationToken::new(),
            output_failed: AtomicBool::new(false),
            cleanup_unconfirmed: AtomicBool::new(false),
            drain_incomplete: AtomicBool::new(false),
            dump: Mutex::new(dump),
            owner: spec.owner,
            live: spec.live_output,
        });
        let drain_expired = CancellationToken::new();
        let sinks = StreamSinks {
            drain_expired: drain_expired.clone(),
            text: spec.stream,
            bytes: spec.byte_stream,
            raw_log_sink: spec.raw_log_sink,
            observer: spec.output_observer,
            cancel: cancel.clone(),
            stop: shared.kill.clone(),
            failure: shared.output_failure.clone(),
            deadline,
        };
        let stdout_task =
            tokio::spawn(read_pipe(stdout, Arc::clone(&shared), false, sinks.clone()));
        let stderr_task = tokio::spawn(read_pipe(stderr, Arc::clone(&shared), true, sinks));
        let pgid = child.pgid();
        let reaped = child.reap_notification();
        let supervisor = tokio::spawn(supervise(
            child,
            drain_expired,
            stdout_task,
            stderr_task,
            deadline,
            cancel,
            Arc::clone(&shared),
        ));
        Ok(Arc::new(NativeHandle {
            started_at,
            reaped,
            pgid,
            shared,
            supervisor: Mutex::new(Some(supervisor)),
        }))
    }
}

#[async_trait]
impl CommandHandle for NativeHandle {
    fn started_at(&self) -> Option<tokio::time::Instant> {
        Some(self.started_at)
    }

    fn output_monitoring(&self) -> crate::OutputMonitoring {
        crate::OutputMonitoring::Stream
    }

    fn local_process_group(&self) -> Option<i32> {
        Some(self.pgid)
    }

    async fn output(&self, cursor: Option<OutputCursor>) -> BackendResult<CommandOutput> {
        Ok(snapshot_output(&self.shared, cursor))
    }

    async fn wait(&self) -> BackendResult<CommandExit> {
        let completion = self.wait_completion().await?;
        if completion.output_failed {
            return Err(BackendError::io("command output delivery failed"));
        }
        Ok(completion.exit)
    }

    async fn wait_completion(&self) -> BackendResult<CommandCompletion> {
        loop {
            let notified = self.shared.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(exit) = self.shared.exit.lock().expect("exit").clone() {
                return Ok(CommandCompletion {
                    exit,
                    output_failed: self.shared.output_failed.load(Ordering::Acquire),
                });
            }
            notified.await;
        }
    }

    fn request_kill(&self) {
        self.shared.kill.cancel();
    }

    async fn kill(&self) -> BackendResult<()> {
        self.request_kill();
        let _ = self.wait_completion().await?;
        Ok(())
    }

    async fn release(&self) -> BackendResult<()> {
        let finished = self.shared.exit.lock().expect("exit").is_some();
        if !finished {
            return Err(BackendError::io("command completion is not confirmed"));
        }
        if self.shared.cleanup_unconfirmed.load(Ordering::Acquire) {
            // A delayed reaper may have finished since the previous attempt.
            // Never send a terminating signal after releasing ownership.
            if !self.reaped.is_cancelled() || !group_is_gone(self.pgid) {
                return Err(BackendError::io("process group cleanup unconfirmed"));
            }
            self.shared
                .cleanup_unconfirmed
                .store(false, Ordering::Release);
        }
        let mut slot = self.shared.dump.lock().expect("state dump");
        if let Some(dump) = slot.as_mut() {
            dump.cleanup(&self.shared.owner)
                .map_err(|err| BackendError::io(err.to_string()))?;
            slot.take();
        }
        Ok(())
    }
}

fn shell_command(
    command: &str,
    cwd: &Path,
    env: &BTreeMap<OsString, OsString>,
    clean_readonly_env: bool,
    approved_environment: Option<&ShellEnvironmentEvidence>,
) -> Command {
    let shell = crate::shell_state::resolve_posix_shell();
    let mut cmd = Command::new(shell.binary_path());
    cmd.arg("-c")
        .arg(command)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null());
    if let Some(inherited) =
        approved_environment.and_then(ShellEnvironmentEvidence::native_inherited)
    {
        cmd.env_clear().envs(
            inherited
                .iter()
                .filter(|(k, _)| !crate::shell_state::is_internal_env_key(k)),
        );
    } else {
        for (key, _) in std::env::vars_os() {
            if crate::shell_state::is_internal_env_key(&key) {
                cmd.env_remove(key);
            }
        }
    }
    cmd.envs(env);
    if clean_readonly_env {
        for key in READONLY_STARTUP_ENV_KEYS {
            cmd.env_remove(key);
        }
    }
    cmd
}

async fn supervise(
    mut child: ChildOwnershipGuard,
    drain_expired: CancellationToken,
    stdout_task: JoinHandle<Option<StreamStop>>,
    stderr_task: JoinHandle<Option<StreamStop>>,
    deadline: Option<tokio::time::Instant>,
    cancel: CancellationToken,
    shared: Arc<Shared>,
) {
    let stop = tokio::select! {
        biased;
        status = wait_leader_unreaped(&mut child, None) => Ok(status),
        _ = async {
            if let Some(at) = deadline { tokio::time::sleep_until(at).await; }
            else { std::future::pending::<()>().await; }
        } => Err(StreamStop::TimedOut),
        _ = cancel.cancelled() => Err(StreamStop::Cancelled),
        _ = shared.kill.cancelled() => Err(StreamStop::Killed),
        _ = shared.output_failure.cancelled() => Err(StreamStop::PeerFailed),
    };
    let timed_out = matches!(stop, Err(StreamStop::TimedOut));
    let cancelled = matches!(stop, Err(StreamStop::Cancelled));
    let stopping = stop.is_err();
    let status = match stop {
        Ok(status) => status,
        Err(_) => stop_leader(&mut child).await,
    };

    // Pin the PGID with the unreaped leader while descendants can still
    // inherit pipes. Never signal a group after releasing its leader PID.
    let cleanup = child.ownership_valid()
        && !matches!(
            pgid_has_live_members(child.pgid(), child.leader_pid()),
            Ok(false)
        );
    let mut unconfirmed = !matches!(status, LeaderExit::Exited(_) | LeaderExit::Signaled(_));
    if !cleanup {
        unconfirmed |= reap_leader(&mut child).is_err();
    }
    let readers = async { tokio::join!(stdout_task, stderr_task) };
    tokio::pin!(readers);
    // Bound inherited pipe reads, not admission of bytes already read. A
    // reliable output observer has its own budget and cancellation deadline.
    let drained = tokio::select! {
        result = &mut readers => Some(result),
        _ = tokio::time::sleep(crate::tasks::DEFAULT_PIPE_DRAIN) => {
            drain_expired.cancel();
            None
        }
    };
    if cleanup {
        let urgent = stopping
            || cancel.is_cancelled()
            || shared.kill.is_cancelled()
            || deadline.is_some_and(|at| tokio::time::Instant::now() >= at);
        unconfirmed |= terminate_controlled_pgid(&mut child, urgent)
            .await
            .cleanup_unconfirmed;
        unconfirmed |= reap_leader(&mut child).is_err();
    }
    let (stdout, stderr) = match drained {
        Some(result) => result,
        None => readers.await,
    };
    let stdout_stop = stdout.ok().flatten();
    let stderr_stop = stderr.ok().flatten();
    shared
        .cleanup_unconfirmed
        .store(unconfirmed, Ordering::Release);
    publish_live(&shared);
    let shell = {
        let dump = shared.dump.lock().expect("state dump");
        dump.as_ref().and_then(OwnedStateDump::read_snapshot)
    };
    let (code, signal) = match status {
        LeaderExit::Exited(code) => (Some(code), None),
        LeaderExit::Signaled(sig) => (None, Some(sig)),
        LeaderExit::OwnershipLost | LeaderExit::WaitError(_) => (None, None),
    };
    let mut exit = CommandExit {
        code,
        signal,
        timed_out,
        cancelled,
        shell,
    };
    let stream_stops = [stdout_stop, stderr_stop];
    if !exit.timed_out && !exit.cancelled && !shared.output_failed.load(Ordering::Acquire) {
        if stream_stops.contains(&Some(StreamStop::TimedOut)) {
            exit.timed_out = true;
        } else if stream_stops
            .iter()
            .any(|stop| matches!(stop, Some(StreamStop::Cancelled | StreamStop::Killed)))
        {
            exit.cancelled = true;
        }
    }
    *shared.exit.lock().expect("exit") = Some(exit);
    shared.notify.notify_waiters();
}

struct ProjectedStream {
    head: Vec<u8>,
    tail: Vec<u8>,
    head_span: Option<ByteSpan>,
    tail_span: Option<ByteSpan>,
    gap: Option<ByteSpan>,
    total: usize,
    budget: usize,
    end: u64,
}

fn project_stream(acc: &CappedAcc, from: Option<u64>) -> ProjectedStream {
    debug_assert_eq!(acc.head_end, acc.head.len() as u64);
    debug_assert!(
        acc.tail.is_empty() || acc.tail_start + acc.tail.len() as u64 == acc.total as u64
    );
    let total = acc.total as u64;
    let head_end = acc.head_end;
    let tail_start = if acc.tail.is_empty() {
        total
    } else {
        acc.tail_start
    };
    let tail_end = total;
    let retained_gap = acc.gap();
    match from {
        None => ProjectedStream {
            head: acc.head.clone(),
            tail: acc.tail.clone(),
            head_span: (!acc.head.is_empty()).then_some(ByteSpan {
                start: 0,
                end: head_end,
            }),
            tail_span: (!acc.tail.is_empty()).then_some(ByteSpan {
                start: tail_start,
                end: tail_end,
            }),
            gap: retained_gap,
            total: acc.total,
            budget: acc.budget,
            end: total,
        },
        Some(from) => {
            let head = if from < head_end {
                let start = usize::try_from(from)
                    .unwrap_or(usize::MAX)
                    .min(acc.head.len());
                acc.head[start..].to_vec()
            } else {
                Vec::new()
            };
            let head_span = (!head.is_empty()).then_some(ByteSpan {
                start: from,
                end: head_end,
            });
            let tail = if !acc.tail.is_empty() && from < tail_end {
                let start_at = from.max(tail_start);
                let idx =
                    usize::try_from(start_at.saturating_sub(tail_start)).unwrap_or(acc.tail.len());
                if start_at < tail_end && idx < acc.tail.len() {
                    acc.tail[idx..].to_vec()
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };
            let tail_span = (!tail.is_empty()).then_some(ByteSpan {
                start: from.max(tail_start),
                end: tail_end,
            });
            let gap = retained_gap.and_then(|gap| {
                let start = from.max(gap.start);
                let end = total.min(gap.end);
                (start < end).then_some(ByteSpan { start, end })
            });
            let end = if from > total { from } else { total };
            ProjectedStream {
                head,
                tail,
                head_span,
                tail_span,
                gap,
                total: acc.total,
                budget: acc.budget,
                end,
            }
        }
    }
}

fn snapshot_output(shared: &Shared, cursor: Option<OutputCursor>) -> CommandOutput {
    let stdout = {
        let acc = shared.stdout.lock().expect("stdout");
        project_stream(&acc, cursor.map(|cursor| cursor.stdout))
    };
    let stderr = {
        let acc = shared.stderr.lock().expect("stderr");
        project_stream(&acc, cursor.map(|cursor| cursor.stderr))
    };
    let truncated = shared.drain_incomplete.load(Ordering::Acquire)
        || stdout.total > stdout.budget
        || stderr.total > stderr.budget;
    CommandOutput {
        stdout: stdout.head,
        stderr: stderr.head,
        stdout_tail: stdout.tail,
        stderr_tail: stderr.tail,
        stdout_total: stdout.total,
        stderr_total: stderr.total,
        budget: stdout.budget,
        truncated,
        view: if cursor.is_some() {
            OutputView::Chunk
        } else {
            OutputView::Snapshot
        },
        cursor: OutputCursor {
            stdout: stdout.end,
            stderr: stderr.end,
        },
        stdout_head_span: stdout.head_span,
        stdout_tail_span: stdout.tail_span,
        stderr_head_span: stderr.head_span,
        stderr_tail_span: stderr.tail_span,
        stdout_gap: stdout.gap,
        stderr_gap: stderr.gap,
    }
}

fn publish_live(shared: &Shared) {
    let Some(live) = &shared.live else {
        return;
    };
    let output = snapshot_output(shared, None);
    *live.lock().expect("live output") = command_model_text(&output);
}

#[derive(Clone)]
struct StreamSinks {
    drain_expired: CancellationToken,
    text: Option<Arc<dyn Fn(String) + Send + Sync>>,
    bytes: Option<ByteStream>,
    raw_log_sink: Option<RawLogSink>,
    observer: Option<Arc<dyn crate::tool::ToolOutputObserver>>,
    cancel: CancellationToken,
    stop: CancellationToken,
    failure: CancellationToken,
    deadline: Option<tokio::time::Instant>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StreamStop {
    Rejected,
    Cancelled,
    Killed,
    TimedOut,
    PeerFailed,
    ReadFailed,
}

async fn stream_interrupted(sinks: &StreamSinks) -> StreamStop {
    tokio::select! {
        biased;
        _ = async {
            if let Some(at) = sinks.deadline {
                tokio::time::sleep_until(at).await;
            } else {
                std::future::pending::<()>().await;
            }
        } => StreamStop::TimedOut,
        _ = sinks.cancel.cancelled() => StreamStop::Cancelled,
        _ = sinks.stop.cancelled() => StreamStop::Killed,
        _ = sinks.failure.cancelled() => StreamStop::PeerFailed,
    }
}

impl Shared {
    fn fail_output(&self) {
        self.output_failed.store(true, Ordering::Release);
        self.output_failure.cancel();
    }
}

struct ReaderGuard {
    shared: Arc<Shared>,
    finished: bool,
}

impl Drop for ReaderGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.shared.fail_output();
        }
    }
}

async fn read_pipe(
    pipe: impl AsyncRead + Unpin,
    shared: Arc<Shared>,
    is_stderr: bool,
    sinks: StreamSinks,
) -> Option<StreamStop> {
    let mut guard = ReaderGuard {
        shared: shared.clone(),
        finished: false,
    };
    let result = read_pipe_inner(pipe, shared.clone(), is_stderr, sinks).await;
    if matches!(result, Some(StreamStop::Rejected | StreamStop::ReadFailed)) {
        shared.fail_output();
    }
    guard.finished = true;
    result
}

async fn read_pipe_inner(
    pipe: impl AsyncRead + Unpin,
    shared: Arc<Shared>,
    is_stderr: bool,
    sinks: StreamSinks,
) -> Option<StreamStop> {
    let mut reader = pipe;
    let mut buf = vec![0u8; 8192];
    let mut pending = Vec::new();
    // A slow observer can hold the reader past the drain deadline while
    // the command has already written its last bytes and closed the pipe.
    // Prefer immediately available data and EOF, with a finite allowance
    // for escaped writers that keep a pipe continuously readable.
    let mut after_deadline = 0;
    loop {
        let read = tokio::select! {
            biased;
            reason = stream_interrupted(&sinks) => return Some(reason),
            read = reader.read(&mut buf), if after_deadline < 1024 * 1024 => read,
            _ = sinks.drain_expired.cancelled() => {
                shared.drain_incomplete.store(true, Ordering::Release);
                break;
            },
        };
        match read {
            Ok(0) => break,
            Ok(n) => {
                if sinks.drain_expired.is_cancelled() {
                    after_deadline += n;
                }
                {
                    let mut acc = if is_stderr {
                        shared.stderr.lock().expect("stderr")
                    } else {
                        shared.stdout.lock().expect("stdout")
                    };
                    acc.push(&buf[..n]);
                }
                if let Some(sink) = &sinks.raw_log_sink {
                    sink(&buf[..n]);
                }
                publish_live(&shared);
                if let Err(reason) = push_stream(&mut pending, &buf[..n], &sinks).await {
                    return Some(reason);
                }
            }
            Err(_) => return Some(StreamStop::ReadFailed),
        }
    }
    let emit_len = pending.len();
    if let Err(reason) = flush_stream(&mut pending, emit_len, &sinks).await {
        return Some(reason);
    }
    publish_live(&shared);
    None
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

async fn flush_stream(
    pending: &mut Vec<u8>,
    emit_len: usize,
    sinks: &StreamSinks,
) -> Result<(), StreamStop> {
    if emit_len == 0 {
        return Ok(());
    }
    let text = String::from_utf8_lossy(&pending[..emit_len]).into_owned();
    if let Some(observer) = &sinks.observer {
        let delta = crate::tool::ToolOutputDelta {
            text,
            bytes: Some(pending[..emit_len].to_vec()),
        };
        tokio::select! {
            biased;
            reason = stream_interrupted(sinks) => return Err(reason),
            admitted = observer.send(delta) => {
                if !admitted {
                    return Err(StreamStop::Rejected);
                }
            }
        };
    } else if let Some(stream) = &sinks.bytes {
        stream(pending[..emit_len].to_vec(), text);
    } else if let Some(stream) = &sinks.text {
        stream(text);
    }
    pending.drain(..emit_len);
    Ok(())
}

async fn push_stream(
    pending: &mut Vec<u8>,
    chunk: &[u8],
    sinks: &StreamSinks,
) -> Result<(), StreamStop> {
    if sinks.text.is_none() && sinks.bytes.is_none() && sinks.observer.is_none() {
        return Ok(());
    }
    let mut start = 0;
    for (index, byte) in chunk.iter().copied().enumerate() {
        if byte == b'\n' {
            pending.extend_from_slice(&chunk[start..=index]);
            let emit_len = pending.len();
            flush_stream(pending, emit_len, sinks).await?;
            start = index + 1;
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
        flush_stream(pending, emit_len, sinks).await?;
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod release_tests {
    use super::*;

    fn finished_handle(
        pgid: i32,
        owner: protocol::ExecutionOwner,
        dump: Option<OwnedStateDump>,
    ) -> Arc<NativeHandle> {
        Arc::new(NativeHandle {
            started_at: tokio::time::Instant::now(),
            reaped: CancellationToken::new(),
            pgid,
            shared: Arc::new(Shared {
                stdout: Mutex::new(CappedAcc::new(0)),
                stderr: Mutex::new(CappedAcc::new(0)),
                exit: Mutex::new(Some(CommandExit {
                    code: Some(0),
                    signal: None,
                    timed_out: false,
                    cancelled: false,
                    shell: None,
                })),
                notify: Notify::new(),
                kill: CancellationToken::new(),
                output_failure: CancellationToken::new(),
                output_failed: AtomicBool::new(false),
                cleanup_unconfirmed: AtomicBool::new(false),
                drain_incomplete: AtomicBool::new(false),
                dump: Mutex::new(dump),
                owner,
                live: None,
            }),
            supervisor: Mutex::new(None),
        })
    }

    #[tokio::test]
    async fn native_release_retries_only_after_reap_and_group_exit() {
        use std::os::unix::process::CommandExt;
        let mut child = Command::new("sleep")
            .arg("5")
            .process_group(0)
            .spawn()
            .unwrap();
        let handle = finished_handle(
            child.id() as i32,
            protocol::ExecutionOwner {
                session_id: "reap-test".into(),
                executor_id: None,
                turn_id: None,
            },
            None,
        );
        handle
            .shared
            .cleanup_unconfirmed
            .store(true, Ordering::Release);
        assert!(handle.release().await.is_err());
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(handle.release().await.is_err());
        handle.reaped.cancel();
        handle.release().await.unwrap();
        handle.release().await.unwrap();
    }

    #[tokio::test]
    async fn native_release_does_not_confirm_failed_state_file_cleanup() {
        struct RemoveBlocker(std::path::PathBuf);
        impl Drop for RemoveBlocker {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir(&self.0);
            }
        }

        let owner = protocol::ExecutionOwner {
            session_id: "cleanup-test".into(),
            executor_id: None,
            turn_id: None,
        };
        let dump = OwnedStateDump::create(owner.clone()).unwrap();
        let path = dump.path().to_path_buf();
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let _blocker = RemoveBlocker(path.clone());
        let handle = finished_handle(0, owner, Some(dump));
        assert!(handle.release().await.is_err());
        assert!(
            handle.release().await.is_err(),
            "a failed release must remain unconfirmed"
        );
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let runtime = tokio::runtime::Handle::current();
        let threads: Vec<_> = (0..2)
            .map(|_| {
                let handle = handle.clone();
                let barrier = barrier.clone();
                let runtime = runtime.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    runtime.block_on(handle.release()).is_err()
                })
            })
            .collect();
        barrier.wait();
        for thread in threads {
            assert!(
                thread.join().unwrap(),
                "concurrent failed release remains unconfirmed"
            );
        }
        assert!(path.is_dir());
        std::fs::remove_dir(&path).unwrap();
        assert!(handle.release().await.is_ok());
        assert!(handle.release().await.is_ok());
    }
}
