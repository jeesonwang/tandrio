use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use rmcp::service::{RoleClient, RxJsonRpcMessage, TxJsonRpcMessage};
use rmcp::transport::async_rw::AsyncRwTransport;
use rmcp::transport::Transport;
use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};

use crate::config::{McpError, McpServerConfig, ResolvedSecrets};
use crate::{MAX_RPC_MESSAGE_BYTES, MAX_STDERR_TAIL_BYTES, SHUTDOWN_GRACE_SECS};

const INHERITED_ENV: &[&str] = &["PATH", "HOME", "USER", "TMPDIR", "LANG", "LC_ALL"];

pub(crate) struct BoundedLineReader<R> {
    inner: R,
    line_bytes: usize,
    exceeded: Arc<AtomicBool>,
}

impl<R> BoundedLineReader<R> {
    pub(crate) fn new(inner: R, exceeded: Arc<AtomicBool>) -> Self {
        Self {
            inner,
            line_bytes: 0,
            exceeded,
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for BoundedLineReader<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.exceeded.load(Ordering::SeqCst) {
            return Poll::Ready(Err(limit_error()));
        }
        let filled_before = buf.filled().len();
        match Pin::new(&mut self.inner).poll_read(cx, buf) {
            Poll::Ready(Ok(())) => {
                let newly = &buf.filled()[filled_before..];
                for &byte in newly {
                    if byte == b'\n' {
                        self.line_bytes = 0;
                    } else {
                        self.line_bytes = self.line_bytes.saturating_add(1);
                        if self.line_bytes > MAX_RPC_MESSAGE_BYTES {
                            self.exceeded.store(true, Ordering::SeqCst);
                            return Poll::Ready(Err(limit_error()));
                        }
                    }
                }
                Poll::Ready(Ok(()))
            }
            other => other,
        }
    }
}

fn limit_error() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "MCP JSON-RPC message exceeds 8 MiB",
    )
}

pub(crate) struct StderrTail {
    bytes: Mutex<VecDeque<u8>>,
}

impl StderrTail {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            bytes: Mutex::new(VecDeque::new()),
        })
    }

    fn push(&self, chunk: &[u8]) {
        let mut bytes = self.bytes.lock().unwrap_or_else(|err| err.into_inner());
        bytes.extend(chunk.iter().copied());
        while bytes.len() > MAX_STDERR_TAIL_BYTES {
            bytes.pop_front();
        }
    }

    pub(crate) fn snapshot(&self) -> String {
        let mut bytes = self.bytes.lock().unwrap_or_else(|err| err.into_inner());
        String::from_utf8_lossy(bytes.make_contiguous()).into_owned()
    }
}

pub(crate) fn spawn_stderr_drain(mut stderr: ChildStderr, tail: Arc<StderrTail>) {
    tokio::spawn(async move {
        let mut buf = [0u8; 4096];
        loop {
            match stderr.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => tail.push(&buf[..n]),
                Err(_) => break,
            }
        }
    });
}

pub(crate) struct ProcessGuard {
    child: Mutex<Option<Child>>,
    pid: u32,
    reaped: AtomicBool,
}

impl ProcessGuard {
    fn new(child: Child, pid: u32) -> Arc<Self> {
        Arc::new(Self {
            child: Mutex::new(Some(child)),
            pid,
            reaped: AtomicBool::new(false),
        })
    }

    pub(crate) async fn reap(&self) {
        let child = self
            .child
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .take();
        if let Some(mut child) = child {
            match tokio::time::timeout(Duration::from_secs(SHUTDOWN_GRACE_SECS), child.wait()).await
            {
                Ok(_) => {
                    // Leader exited. Kill leftovers now, while the group id is
                    // still reserved by any descendants, then mark reaped so
                    // Drop cannot killpg a later-reused pid.
                    kill_group(self.pid);
                    self.reaped.store(true, Ordering::SeqCst);
                    return;
                }
                Err(_) => {
                    kill_group(self.pid);
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    self.reaped.store(true, Ordering::SeqCst);
                    return;
                }
            }
        }
        if self.reaped.load(Ordering::SeqCst) {
            return;
        }
        kill_group(self.pid);
        wait_pid_gone(self.pid).await;
        self.reaped.store(true, Ordering::SeqCst);
    }
}

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self
            .child
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .take()
        {
            kill_group(self.pid);
            let _ = child.start_kill();
        }
    }
}

pub(crate) struct StdioTransport {
    guard: Arc<ProcessGuard>,
    transport: AsyncRwTransport<RoleClient, BoundedLineReader<ChildStdout>, ChildStdin>,
}

impl StdioTransport {
    async fn reap(&mut self) {
        let _ = self.transport.close().await;
        self.guard.reap().await;
    }
}

impl Transport<RoleClient> for StdioTransport {
    type Error = std::io::Error;

    fn send(
        &mut self,
        item: TxJsonRpcMessage<RoleClient>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        self.transport.send(item)
    }

    fn receive(&mut self) -> impl Future<Output = Option<RxJsonRpcMessage<RoleClient>>> + Send {
        self.transport.receive()
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        self.reap().await;
        Ok(())
    }
}

pub(crate) struct SpawnedStdio {
    pub transport: StdioTransport,
    pub guard: Arc<ProcessGuard>,
    pub exceeded: Arc<AtomicBool>,
    pub stderr: Arc<StderrTail>,
    pub pid: u32,
}

pub(crate) fn spawn_stdio(
    config: &McpServerConfig,
    session_cwd: &std::path::Path,
    resolved: &ResolvedSecrets,
) -> Result<SpawnedStdio, McpError> {
    let command = config
        .command
        .as_ref()
        .ok_or_else(|| McpError::Config(format!("server '{}' has no command", config.name)))?;
    let mut cmd = Command::new(command);
    cmd.args(&config.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .env_clear();

    let cwd = config.cwd.as_deref().unwrap_or(session_cwd);
    cmd.current_dir(cwd);

    for key in INHERITED_ENV {
        if let Ok(value) = std::env::var(key) {
            cmd.env(key, value);
        }
    }
    #[cfg(windows)]
    {
        for key in ["SystemRoot", "TEMP", "PATHEXT"] {
            if let Ok(value) = std::env::var(key) {
                cmd.env(key, value);
            }
        }
    }
    for (key, value) in &config.env {
        cmd.env(key, value);
    }
    for (key, value) in &resolved.env_vars_resolved {
        cmd.env(key, value);
    }

    #[cfg(unix)]
    {
        cmd.process_group(0);
    }

    let mut child = cmd
        .spawn()
        .map_err(|err| McpError::Transport(format!("failed to spawn '{}': {err}", config.name)))?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| McpError::Transport(format!("server '{}' stdin missing", config.name)))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| McpError::Transport(format!("server '{}' stdout missing", config.name)))?;
    let stderr = child.stderr.take();
    let pid = child
        .id()
        .ok_or_else(|| McpError::Transport(format!("server '{}' pid missing", config.name)))?;

    let exceeded = Arc::new(AtomicBool::new(false));
    let stderr_tail = StderrTail::new();
    if let Some(stderr) = stderr {
        spawn_stderr_drain(stderr, Arc::clone(&stderr_tail));
    }
    let stdout = BoundedLineReader::new(stdout, Arc::clone(&exceeded));
    let guard = ProcessGuard::new(child, pid);
    Ok(SpawnedStdio {
        transport: StdioTransport {
            guard: Arc::clone(&guard),
            transport: AsyncRwTransport::new(stdout, stdin),
        },
        guard,
        exceeded,
        stderr: stderr_tail,
        pid,
    })
}

pub(crate) fn classify_transport(exceeded: bool, err: impl ToString) -> McpError {
    if exceeded {
        McpError::CatalogLimit("RPC message exceeds 8 MiB before decode".into())
    } else {
        McpError::Transport(err.to_string())
    }
}

fn kill_group(pid: u32) {
    #[cfg(unix)]
    unsafe {
        libc::killpg(pid as i32, libc::SIGKILL);
    }
    #[cfg(not(unix))]
    let _ = pid;
}

fn pid_exists(pid: u32) -> bool {
    #[cfg(unix)]
    unsafe {
        if libc::kill(pid as i32, 0) == 0 {
            true
        } else {
            std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

async fn wait_pid_gone(pid: u32) {
    let deadline =
        tokio::time::Instant::now() + Duration::from_secs(SHUTDOWN_GRACE_SECS.saturating_add(1));
    while pid_exists(pid) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn oversized_stream_errors_before_8_mib_plus_chunk() {
        let exceeded = Arc::new(AtomicBool::new(false));
        let mut reader = BoundedLineReader::new(tokio::io::repeat(b'A'), Arc::clone(&exceeded));
        let mut buf = [0u8; 8192];
        let mut total = 0usize;
        let err = loop {
            match reader.read(&mut buf).await {
                Ok(0) => panic!("unexpected eof"),
                Ok(n) => total += n,
                Err(err) => break err,
            }
        };
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(exceeded.load(Ordering::SeqCst));
        assert!(total <= MAX_RPC_MESSAGE_BYTES + buf.len());
        assert!(total >= MAX_RPC_MESSAGE_BYTES);
    }
}
