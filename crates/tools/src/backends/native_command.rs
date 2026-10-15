use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;
use std::process::ExitStatus;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::shell_state::{append_shell_state_capture, OwnedStateDump};

use super::command::{
    command_model_text, ensure_command_sandbox, CommandBackend, CommandExit, CommandHandle,
    CommandOutput, CommandSpec, OutputCursor, OutputView,
};
use super::{BackendError, BackendResult};

const OUTPUT_BUDGET: usize = 32 * 1024;
const STREAM_FLUSH: usize = 512;
const SIGTERM_GRACE: Duration = Duration::from_millis(200);
const REAP_TIMEOUT: Duration = Duration::from_millis(500);

pub struct NativeCommandBackend {
    creates: AtomicUsize,
    spawns: AtomicUsize,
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
}

fn push_tail(tail: &mut Vec<u8>, keep: usize, data: &[u8]) {
    tail.extend_from_slice(data);
    if tail.len() > keep {
        let excess = tail.len() - keep;
        tail.drain(..excess);
    }
}

struct Shared {
    stdout: Mutex<CappedAcc>,
    stderr: Mutex<CappedAcc>,
    exit: Mutex<Option<CommandExit>>,
    notify: Notify,
    kill: CancellationToken,
    dump: Mutex<Option<OwnedStateDump>>,
    owner: protocol::ExecutionOwner,
    released: AtomicBool,
    live: Option<Arc<Mutex<String>>>,
}

struct NativeHandle {
    shared: Arc<Shared>,
    supervisor: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for NativeHandle {
    fn drop(&mut self) {
        if let Some(task) = self.supervisor.lock().expect("supervisor").take() {
            task.abort();
        }
    }
}

#[async_trait]
impl CommandBackend for NativeCommandBackend {
    async fn spawn(
        &self,
        spec: CommandSpec,
        cancel: CancellationToken,
    ) -> BackendResult<Arc<dyn CommandHandle>> {
        // No OS sandbox is implemented. Required fails before any file or process.
        ensure_command_sandbox(&spec, false)?;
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
        let mut child = spawn_shell(&command, &spec.cwd, &spec.env)
            .map_err(|err| BackendError::io(err.to_string()))?;
        let Some(pid) = child.id() else {
            return Err(BackendError::io("no pid"));
        };
        self.spawns.fetch_add(1, Ordering::SeqCst);
        let pgid = pid as i32;
        let deadline = if spec.deadline == Duration::MAX {
            None
        } else {
            Some(tokio::time::Instant::now() + spec.deadline)
        };
        let shared = Arc::new(Shared {
            stdout: Mutex::new(CappedAcc::new(OUTPUT_BUDGET / 2)),
            stderr: Mutex::new(CappedAcc::new(OUTPUT_BUDGET / 2)),
            exit: Mutex::new(None),
            notify: Notify::new(),
            kill: CancellationToken::new(),
            dump: Mutex::new(dump),
            owner: spec.owner,
            released: AtomicBool::new(false),
            live: spec.live_output,
        });
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let stdout_task = tokio::spawn(read_pipe(
            stdout,
            Arc::clone(&shared),
            false,
            spec.stream.clone(),
        ));
        let stderr_task = tokio::spawn(read_pipe(stderr, Arc::clone(&shared), true, spec.stream));
        let supervisor = tokio::spawn(supervise(
            child,
            pgid,
            stdout_task,
            stderr_task,
            deadline,
            cancel,
            Arc::clone(&shared),
        ));
        Ok(Arc::new(NativeHandle {
            shared,
            supervisor: Mutex::new(Some(supervisor)),
        }))
    }
}

#[async_trait]
impl CommandHandle for NativeHandle {
    async fn output(&self, cursor: Option<OutputCursor>) -> BackendResult<CommandOutput> {
        Ok(snapshot_output(&self.shared, cursor))
    }

    async fn wait(&self) -> BackendResult<CommandExit> {
        loop {
            let notified = self.shared.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(exit) = self.shared.exit.lock().expect("exit").clone() {
                return Ok(exit);
            }
            notified.await;
        }
    }

    async fn kill(&self) -> BackendResult<()> {
        self.shared.kill.cancel();
        let _ = self.wait().await?;
        Ok(())
    }

    async fn release(&self) -> BackendResult<()> {
        if self.shared.released.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        if let Some(mut dump) = self.shared.dump.lock().expect("state dump").take() {
            dump.cleanup(&self.shared.owner)
                .map_err(|err| BackendError::io(err.to_string()))?;
        }
        Ok(())
    }
}

fn spawn_shell(
    command: &str,
    cwd: &Path,
    env: &BTreeMap<OsString, OsString>,
) -> std::io::Result<Child> {
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-lc")
        .arg(command)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    for (key, value) in env {
        cmd.env(key, value);
    }
    cmd.spawn()
}

async fn supervise(
    mut child: Child,
    pgid: i32,
    stdout_task: JoinHandle<()>,
    stderr_task: JoinHandle<()>,
    deadline: Option<tokio::time::Instant>,
    cancel: CancellationToken,
    shared: Arc<Shared>,
) {
    enum Stop {
        Exited(Option<ExitStatus>),
        Timeout,
        Cancelled,
        Killed,
    }
    let stop = tokio::select! {
        waited = child.wait() => Stop::Exited(waited.ok()),
        _ = async {
            if let Some(at) = deadline {
                tokio::time::sleep_until(at).await;
            } else {
                std::future::pending::<()>().await;
            }
        } => {
            signal_group(pgid, libc::SIGTERM);
            let _ = reap_after_signal(&mut child, pgid).await;
            Stop::Timeout
        }
        _ = cancel.cancelled() => {
            signal_group(pgid, libc::SIGTERM);
            let _ = reap_after_signal(&mut child, pgid).await;
            Stop::Cancelled
        }
        _ = shared.kill.cancelled() => {
            signal_group(pgid, libc::SIGTERM);
            let _ = reap_after_signal(&mut child, pgid).await;
            Stop::Killed
        }
    };
    let _ = stdout_task.await;
    let _ = stderr_task.await;
    publish_live(&shared);
    let shell = {
        let dump = shared.dump.lock().expect("state dump");
        dump.as_ref().and_then(OwnedStateDump::read_snapshot)
    };
    let mut exit = match stop {
        Stop::Exited(status) => status.map(exit_from_status).unwrap_or(CommandExit {
            code: None,
            signal: Some(0),
            timed_out: false,
            cancelled: false,
            shell: None,
        }),
        Stop::Timeout => CommandExit {
            code: None,
            signal: None,
            timed_out: true,
            cancelled: false,
            shell: None,
        },
        Stop::Cancelled => CommandExit {
            code: None,
            signal: None,
            timed_out: false,
            cancelled: true,
            shell: None,
        },
        Stop::Killed => CommandExit {
            code: None,
            signal: Some(libc::SIGKILL),
            timed_out: false,
            cancelled: false,
            shell: None,
        },
    };
    exit.shell = shell;
    *shared.exit.lock().expect("exit") = Some(exit);
    shared.notify.notify_waiters();
}

fn exit_from_status(status: ExitStatus) -> CommandExit {
    if let Some(code) = status.code() {
        return CommandExit {
            code: Some(code),
            signal: None,
            timed_out: false,
            cancelled: false,
            shell: None,
        };
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return CommandExit {
                code: None,
                signal: Some(signal),
                timed_out: false,
                cancelled: false,
                shell: None,
            };
        }
    }
    CommandExit {
        code: None,
        signal: Some(0),
        timed_out: false,
        cancelled: false,
        shell: None,
    }
}

async fn reap_after_signal(child: &mut Child, pgid: i32) -> Option<ExitStatus> {
    tokio::select! {
        status = child.wait() => status.ok(),
        _ = tokio::time::sleep(SIGTERM_GRACE) => {
            signal_group(pgid, libc::SIGKILL);
            match tokio::time::timeout(REAP_TIMEOUT, child.wait()).await {
                Ok(Ok(status)) => Some(status),
                _ => None,
            }
        }
    }
}

fn signal_group(pgid: i32, sig: i32) {
    let _ = unsafe { libc::kill(-pgid, sig) };
}

fn snapshot_output(shared: &Shared, cursor: Option<OutputCursor>) -> CommandOutput {
    let (stdout_head, stdout_tail, stdout_total, budget) = {
        let acc = shared.stdout.lock().expect("stdout");
        (acc.head.clone(), acc.tail.clone(), acc.total, acc.budget)
    };
    let (stderr_head, stderr_tail, stderr_total, _) = {
        let acc = shared.stderr.lock().expect("stderr");
        (acc.head.clone(), acc.tail.clone(), acc.total, acc.budget)
    };
    let truncated = stdout_total > budget || stderr_total > budget;
    if let Some(cursor) = cursor {
        let stdout = slice_retained(&stdout_head, &stdout_tail, cursor.stdout);
        let stderr = slice_retained(&stderr_head, &stderr_tail, cursor.stderr);
        let stdout_len = stdout.len();
        let stderr_len = stderr.len();
        return CommandOutput {
            stdout,
            stderr,
            stdout_tail: Vec::new(),
            stderr_tail: Vec::new(),
            stdout_total: stdout_len,
            stderr_total: stderr_len,
            budget: stdout_len.max(stderr_len).max(1),
            truncated,
            view: OutputView::Chunk,
            cursor: OutputCursor {
                stdout: cursor.stdout.saturating_add(stdout_len as u64),
                stderr: cursor.stderr.saturating_add(stderr_len as u64),
            },
        };
    }
    CommandOutput {
        stdout: stdout_head,
        stderr: stderr_head,
        stdout_tail,
        stderr_tail,
        stdout_total,
        stderr_total,
        budget,
        truncated,
        view: OutputView::Snapshot,
        cursor: OutputCursor {
            stdout: stdout_total as u64,
            stderr: stderr_total as u64,
        },
    }
}

fn slice_retained(head: &[u8], tail: &[u8], offset: u64) -> Vec<u8> {
    let mut all = head.to_vec();
    all.extend_from_slice(tail);
    let start = usize::try_from(offset).unwrap_or(usize::MAX).min(all.len());
    all.split_off(start)
}

fn publish_live(shared: &Shared) {
    let Some(live) = &shared.live else {
        return;
    };
    let output = snapshot_output(shared, None);
    *live.lock().expect("live output") = command_model_text(&output);
}

async fn read_pipe(
    pipe: Option<impl AsyncRead + Unpin>,
    shared: Arc<Shared>,
    is_stderr: bool,
    stream: Option<Arc<dyn Fn(String) + Send + Sync>>,
) {
    let Some(mut reader) = pipe else {
        return;
    };
    let mut buf = vec![0u8; 8192];
    let mut pending = Vec::new();
    loop {
        match reader.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                {
                    let mut acc = if is_stderr {
                        shared.stderr.lock().expect("stderr")
                    } else {
                        shared.stdout.lock().expect("stdout")
                    };
                    acc.push(&buf[..n]);
                }
                publish_live(&shared);
                if stream.is_some() {
                    push_stream(&mut pending, &buf[..n], stream.as_ref());
                }
            }
            Err(_) => break,
        }
    }
    let emit_len = pending.len();
    flush_stream(&mut pending, emit_len, stream.as_ref());
    publish_live(&shared);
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

fn flush_stream(
    pending: &mut Vec<u8>,
    emit_len: usize,
    stream: Option<&Arc<dyn Fn(String) + Send + Sync>>,
) {
    if emit_len == 0 {
        return;
    }
    if let Some(stream) = stream {
        let text = String::from_utf8_lossy(&pending[..emit_len]).into_owned();
        stream(text);
    }
    pending.drain(..emit_len);
}

fn push_stream(
    pending: &mut Vec<u8>,
    chunk: &[u8],
    stream: Option<&Arc<dyn Fn(String) + Send + Sync>>,
) {
    if stream.is_none() {
        return;
    }
    let mut start = 0;
    for (index, byte) in chunk.iter().copied().enumerate() {
        if byte == b'\n' {
            pending.extend_from_slice(&chunk[start..=index]);
            let emit_len = pending.len();
            flush_stream(pending, emit_len, stream);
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
        flush_stream(pending, emit_len, stream);
    }
}
