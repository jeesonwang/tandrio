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
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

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

#[derive(Default)]
struct StderrTail {
    bytes: Mutex<VecDeque<u8>>,
}

impl StderrTail {
    fn push(&self, chunk: &[u8]) {
        let mut bytes = self.bytes.lock().unwrap_or_else(|err| err.into_inner());
        let chunk = &chunk[chunk.len().saturating_sub(MAX_STDERR_TAIL_BYTES)..];
        let discard = (bytes.len() + chunk.len()).saturating_sub(MAX_STDERR_TAIL_BYTES);
        bytes.drain(..discard);
        bytes.extend(chunk);
    }

    fn snapshot(&self) -> String {
        let mut bytes = self.bytes.lock().unwrap_or_else(|err| err.into_inner());
        String::from_utf8_lossy(bytes.make_contiguous()).into_owned()
    }
}

fn spawn_stderr_drain(mut stderr: ChildStderr, tail: Arc<StderrTail>) -> AbortOnDropHandle<()> {
    AbortOnDropHandle::new(tokio::spawn(async move {
        let mut buf = [0u8; 4096];
        loop {
            match stderr.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => tail.push(&buf[..n]),
                Err(_) => break,
            }
        }
    }))
}

pub(crate) struct ProcessGuard {
    child: tokio::sync::Mutex<Option<Child>>,
    pub(crate) pid: u32,
    stderr: Arc<StderrTail>,
    drain: Option<AbortOnDropHandle<()>>,
}

impl ProcessGuard {
    fn new(mut child: Child, pid: u32) -> Arc<Self> {
        let stderr = Arc::new(StderrTail::default());
        let drain = child
            .stderr
            .take()
            .map(|pipe| spawn_stderr_drain(pipe, Arc::clone(&stderr)));
        Arc::new(Self {
            child: tokio::sync::Mutex::new(Some(child)),
            pid,
            stderr,
            drain,
        })
    }

    pub(crate) fn stderr_tail(&self) -> String {
        self.stderr.snapshot()
    }

    pub(crate) async fn reap(&self) -> std::io::Result<()> {
        // One budget covers queueing behind another closer, graceful exit and
        // final wait after SIGKILL. A timed-out wait leaves the child retryable.
        tokio::time::timeout(
            Duration::from_secs(2 * SHUTDOWN_GRACE_SECS),
            self.reap_inner(),
        )
        .await
        .map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::TimedOut, "MCP child exit unconfirmed")
        })?
    }

    async fn reap_inner(&self) -> std::io::Result<()> {
        // Transport close and client shutdown can race. Borrow the child until
        // wait completes so cancellation leaves it owned by this guard.
        let mut slot = self.child.lock().await;
        let Some(child) = slot.as_mut() else {
            return Ok(());
        };
        let status =
            tokio::time::timeout(Duration::from_secs(SHUTDOWN_GRACE_SECS), child.wait()).await;
        // Descendants can outlive even a gracefully exiting leader.
        kill_group(self.pid);
        if !matches!(status, Ok(Ok(_))) {
            let _ = child.start_kill();
            child.wait().await?;
        }
        *slot = None;
        if let Some(drain) = &self.drain {
            drain.abort();
        }
        Ok(())
    }
}

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.get_mut().take() {
            kill_group(self.pid);
            let _ = child.start_kill();
        }
    }
}

pub(crate) struct StdioTransport {
    pub(crate) guard: Arc<ProcessGuard>,
    transport: AsyncRwTransport<RoleClient, BoundedLineReader<ChildStdout>, ChildStdin>,
    closing: CancellationToken,
}

impl Transport<RoleClient> for StdioTransport {
    type Error = std::io::Error;

    fn send(
        &mut self,
        item: TxJsonRpcMessage<RoleClient>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        let closing = self.closing.clone();
        let write = self.transport.send(item);
        async move {
            closing
                .run_until_cancelled(write)
                .await
                .unwrap_or_else(|| Err(std::io::ErrorKind::NotConnected.into()))
        }
    }

    fn receive(&mut self) -> impl Future<Output = Option<RxJsonRpcMessage<RoleClient>>> + Send {
        self.transport.receive()
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        // A full pipe can hold the SDK writer lock indefinitely. Only interrupt
        // a partial frame when no subsequent request can reuse this connection.
        self.closing.cancel();
        let _ = self.transport.close().await;
        self.guard.reap().await
    }
}

pub(crate) fn spawn_stdio(
    config: &McpServerConfig,
    session_cwd: &std::path::Path,
    resolved: &ResolvedSecrets,
    exceeded: Arc<AtomicBool>,
) -> Result<StdioTransport, McpError> {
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
    let pid = child
        .id()
        .ok_or_else(|| McpError::Transport(format!("server '{}' pid missing", config.name)))?;

    Ok(StdioTransport {
        guard: ProcessGuard::new(child, pid),
        transport: AsyncRwTransport::new(BoundedLineReader::new(stdout, exceeded), stdin),
        closing: CancellationToken::new(),
    })
}

fn kill_group(pid: u32) {
    #[cfg(unix)]
    // SAFETY: the guarded child was spawned as leader of its own process group.
    unsafe {
        libc::killpg(pid as i32, libc::SIGKILL);
    }
    #[cfg(not(unix))]
    let _ = pid;
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    #[cfg(unix)]
    fn start_group(script: &str) -> (Arc<ProcessGuard>, ChildStdin, ChildStdout) {
        let mut child = Command::new("/bin/sh")
            .args(["-c", script])
            .process_group(0)
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id().unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        (ProcessGuard::new(child, pid), stdin, stdout)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_stderr_drain_releases_the_tail_even_with_a_live_writer() {
        let mut writer = Command::new("/bin/sh")
            .args(["-c", "read line"])
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let tail = Arc::new(StderrTail::default());
        let weak = Arc::downgrade(&tail);
        {
            let _drain = spawn_stderr_drain(writer.stderr.take().unwrap(), tail);
            tokio::task::yield_now().await;
            assert!(weak.upgrade().is_some());
        }
        tokio::task::yield_now().await;
        let retained = weak.upgrade().is_some();
        writer.kill().await.unwrap();
        assert!(!retained, "a detached reader still owns the stderr tail");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelled_reap_still_cleans_up_descendants_on_drop() {
        // The sleeper inherits stdout. EOF proves that the whole group exited.
        let (guard, _stdin, mut stdout) = start_group("sleep 20 & printf x; wait");
        assert_eq!(stdout.read_u8().await.unwrap(), b'x');
        let pid = guard.pid;
        let mut reap = Box::pin(guard.reap());
        assert!(futures::poll!(&mut reap).is_pending());
        drop(reap);
        drop(guard);
        let mut buf = [0];
        let eof = tokio::time::timeout(Duration::from_secs(2), stdout.read(&mut buf)).await;
        if eof.is_err() {
            kill_group(pid);
        }
        assert_eq!(eof.expect("descendant still holds stdout").unwrap(), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn close_reaps_a_child_that_never_drains_its_input() {
        use rmcp::model::{ClientRequest, CustomRequest, JsonRpcMessage, RequestId};
        let mut config = McpServerConfig::stdio("blocked", "/bin/sh");
        config.args = vec!["-c".into(), "exec sleep 20".into()];
        let mut transport = spawn_stdio(
            &config,
            &std::env::temp_dir(),
            &ResolvedSecrets::default(),
            Arc::default(),
        )
        .unwrap();
        let request = ClientRequest::CustomRequest(CustomRequest::new(
            "write",
            Some(serde_json::json!({"data": "x".repeat(2 * 1024 * 1024)})),
        ));
        let mut send =
            Box::pin(transport.send(JsonRpcMessage::request(request, RequestId::Number(1))));
        assert!(futures::poll!(&mut send).is_pending());
        let closed = tokio::time::timeout(Duration::from_secs(SHUTDOWN_GRACE_SECS + 2), async {
            tokio::join!(transport.close(), send)
        })
        .await;
        if closed.is_err() {
            kill_group(transport.guard.pid);
            transport.guard.reap().await.unwrap();
        }
        let (close, write) = closed.expect("blocked send prevented process cleanup");
        close.unwrap();
        assert!(write.is_err());
        assert!(transport.guard.child.lock().await.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reap_times_out_behind_a_stalled_closer_and_can_retry() {
        let (guard, stdin, _stdout) = start_group("read line");
        let stalled = guard.child.lock().await;
        let result = tokio::time::timeout(
            Duration::from_secs(2 * SHUTDOWN_GRACE_SECS + 1),
            guard.reap(),
        )
        .await
        .expect("reap blocked indefinitely on the other closer");
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
        assert!(stalled.is_some());
        drop(stalled);
        drop(stdin);
        guard.reap().await.unwrap();
        assert!(guard.child.lock().await.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn concurrent_reap_preserves_the_grace_period() {
        use tokio::io::AsyncWriteExt;

        let (guard, mut stdin, mut stdout) = start_group("read line && printf %s \"$line\"");
        let mut first = Box::pin(guard.reap());
        let mut second = Box::pin(guard.reap());
        assert!(futures::poll!(&mut first).is_pending());
        assert!(futures::poll!(&mut second).is_pending());
        stdin.write_all(b"finished\n").await.unwrap();
        tokio::try_join!(first, second).unwrap();
        let mut output = String::new();
        stdout.read_to_string(&mut output).await.unwrap();
        assert_eq!(output, "finished");
    }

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
