use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::mpsc;

pub(crate) const COPY_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, thiserror::Error, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClipboardError {
    #[error("clipboard unavailable")]
    Unavailable,
    #[error("clipboard timeout")]
    Timeout,
}

#[async_trait::async_trait]
pub(crate) trait Clipboard: Send + Sync {
    async fn set_text(&self, text: String) -> Result<(), ClipboardError>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CopyKind {
    Selection,
    AssistantReply,
}

pub(crate) fn spawn_best_effort_copy(text: String) {
    tokio::spawn(async move {
        let clipboard = SystemClipboard::new();
        let _ = tokio::time::timeout(COPY_TIMEOUT, clipboard.set_text(text)).await;
    });
}

#[derive(Debug)]
pub(crate) struct CopyResult {
    pub kind: CopyKind,
    pub result: Result<(), ClipboardError>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClipboardCommand {
    pub program: String,
    pub args: Vec<String>,
}

impl ClipboardCommand {
    pub(crate) fn new(program: impl Into<String>, args: &[&str]) -> Self {
        Self {
            program: program.into(),
            args: args.iter().map(|arg| (*arg).to_string()).collect(),
        }
    }
}

pub(crate) fn platform_commands() -> Vec<ClipboardCommand> {
    #[cfg(target_os = "macos")]
    {
        vec![ClipboardCommand::new("pbcopy", &[])]
    }
    #[cfg(target_os = "linux")]
    {
        vec![
            ClipboardCommand::new("wl-copy", &[]),
            ClipboardCommand::new("xclip", &["-selection", "clipboard"]),
            ClipboardCommand::new("xsel", &["--clipboard", "--input"]),
        ]
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Vec::new()
    }
}

pub(crate) struct SystemClipboard {
    commands: Vec<ClipboardCommand>,
}

impl SystemClipboard {
    pub(crate) fn new() -> Self {
        Self {
            commands: platform_commands(),
        }
    }

    #[cfg(test)]
    pub(crate) fn from_commands(commands: Vec<ClipboardCommand>) -> Self {
        Self { commands }
    }
}

#[async_trait::async_trait]
impl Clipboard for SystemClipboard {
    async fn set_text(&self, text: String) -> Result<(), ClipboardError> {
        let mut last = ClipboardError::Unavailable;
        for command in &self.commands {
            match copy_with_command(command, &text).await {
                Ok(()) => return Ok(()),
                Err(err) => last = err,
            }
        }
        Err(last)
    }
}

async fn copy_with_command(command: &ClipboardCommand, text: &str) -> Result<(), ClipboardError> {
    let mut child = Command::new(&command.program)
        .args(&command.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| ClipboardError::Unavailable)?;
    let mut stdin = child.stdin.take().ok_or(ClipboardError::Unavailable)?;
    stdin
        .write_all(text.as_bytes())
        .await
        .map_err(|_| ClipboardError::Unavailable)?;
    stdin
        .shutdown()
        .await
        .map_err(|_| ClipboardError::Unavailable)?;
    drop(stdin);
    let status = child
        .wait()
        .await
        .map_err(|_| ClipboardError::Unavailable)?;
    if status.success() {
        Ok(())
    } else {
        Err(ClipboardError::Unavailable)
    }
}

pub(crate) fn spawn_copy(
    clipboard: Arc<dyn Clipboard>,
    kind: CopyKind,
    text: String,
    tx: mpsc::UnboundedSender<CopyResult>,
) {
    tokio::spawn(async move {
        let result = tokio::time::timeout(COPY_TIMEOUT, clipboard.set_text(text)).await;
        let _ = tx.send(CopyResult {
            kind,
            result: match result {
                Ok(inner) => inner,
                Err(_) => Err(ClipboardError::Timeout),
            },
        });
    });
}

#[cfg(test)]
pub(crate) struct MemoryClipboard {
    texts: std::sync::Mutex<Vec<String>>,
}

#[cfg(test)]
impl MemoryClipboard {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            texts: std::sync::Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn texts(&self) -> Vec<String> {
        self.texts.lock().expect("clipboard mutex").clone()
    }
}

#[cfg(test)]
#[async_trait::async_trait]
impl Clipboard for MemoryClipboard {
    async fn set_text(&self, text: String) -> Result<(), ClipboardError> {
        self.texts.lock().expect("clipboard mutex").push(text);
        Ok(())
    }
}

#[cfg(test)]
pub(crate) struct FailingClipboard;

#[cfg(test)]
#[async_trait::async_trait]
impl Clipboard for FailingClipboard {
    async fn set_text(&self, _text: String) -> Result<(), ClipboardError> {
        Err(ClipboardError::Unavailable)
    }
}

#[cfg(test)]
pub(crate) struct SlowClipboard {
    delay: Duration,
    dropped: Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(test)]
impl SlowClipboard {
    pub(crate) fn new(delay: Duration) -> (Arc<Self>, Arc<std::sync::atomic::AtomicBool>) {
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        (
            Arc::new(Self {
                delay,
                dropped: Arc::clone(&dropped),
            }),
            dropped,
        )
    }
}

#[cfg(test)]
#[async_trait::async_trait]
impl Clipboard for SlowClipboard {
    async fn set_text(&self, _text: String) -> Result<(), ClipboardError> {
        struct Guard(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for Guard {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let _guard = Guard(Arc::clone(&self.dropped));
        tokio::time::sleep(self.delay).await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;
    use std::time::Instant;

    #[test]
    fn platform_commands_match_host() {
        let commands = platform_commands();
        #[cfg(target_os = "macos")]
        {
            assert_eq!(commands, vec![ClipboardCommand::new("pbcopy", &[])]);
        }
        #[cfg(target_os = "linux")]
        {
            assert_eq!(
                commands,
                vec![
                    ClipboardCommand::new("wl-copy", &[]),
                    ClipboardCommand::new("xclip", &["-selection", "clipboard"]),
                    ClipboardCommand::new("xsel", &["--clipboard", "--input"]),
                ]
            );
        }
    }

    #[tokio::test]
    async fn system_clipboard_falls_back_and_writes_stdin() {
        let dir = tempfile::tempdir().expect("tempdir");
        let out = dir.path().join("copied.txt");
        let helper = dir.path().join("clip-helper");
        std::fs::write(&helper, format!("#!/bin/sh\ncat > {}\n", out.display()))
            .expect("write helper");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755))
                .expect("chmod");
        }
        let clipboard = SystemClipboard::from_commands(vec![
            ClipboardCommand::new(dir.path().join("missing-bin").to_string_lossy(), &[]),
            ClipboardCommand::new(helper.to_string_lossy(), &[]),
        ]);
        clipboard
            .set_text("hello clipboard".into())
            .await
            .expect("copy");
        assert_eq!(
            std::fs::read_to_string(out).expect("read copy"),
            "hello clipboard"
        );
    }

    #[tokio::test]
    async fn system_clipboard_unavailable_hides_os_error_text() {
        let clipboard = SystemClipboard::from_commands(vec![ClipboardCommand::new(
            "definitely-not-a-clipboard-command",
            &[],
        )]);
        let err = clipboard
            .set_text("secret".into())
            .await
            .expect_err("missing command");
        assert_eq!(err, ClipboardError::Unavailable);
        assert_eq!(err.to_string(), "clipboard unavailable");
        assert!(!err.to_string().contains("secret"));
        assert!(!err.to_string().contains("No such file"));
    }

    #[tokio::test]
    async fn copy_worker_memory_clipboard_succeeds() {
        let clipboard = MemoryClipboard::new();
        let (tx, mut rx) = mpsc::unbounded_channel();
        spawn_copy(
            Arc::clone(&clipboard) as Arc<dyn Clipboard>,
            CopyKind::Selection,
            "raw reasoning".into(),
            tx,
        );
        let result = rx.recv().await.expect("copy result");
        assert_eq!(result.kind, CopyKind::Selection);
        assert_eq!(result.result, Ok(()));
        assert_eq!(clipboard.texts(), vec!["raw reasoning".to_string()]);
    }

    #[tokio::test]
    async fn copy_worker_immediate_failure() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        spawn_copy(
            Arc::new(FailingClipboard),
            CopyKind::Selection,
            "tool body".into(),
            tx,
        );
        let result = rx.recv().await.expect("copy result");
        assert_eq!(result.kind, CopyKind::Selection);
        assert_eq!(result.result, Err(ClipboardError::Unavailable));
    }

    #[tokio::test]
    async fn copy_worker_timeout_drops_slow_future() {
        let (clipboard, dropped) = SlowClipboard::new(Duration::from_secs(5));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let started = Instant::now();
        spawn_copy(clipboard, CopyKind::Selection, "slow".into(), tx);
        let result = tokio::time::timeout(Duration::from_millis(1500), rx.recv())
            .await
            .expect("worker should finish at the 1s timeout")
            .expect("copy result");
        assert!(
            started.elapsed() < Duration::from_millis(1500),
            "timeout must not wait for the 5s clipboard future"
        );
        assert_eq!(result.result, Err(ClipboardError::Timeout));
        assert!(
            dropped.load(Ordering::SeqCst),
            "timed-out set_text future must be dropped"
        );
    }
}
