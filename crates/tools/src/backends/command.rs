use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use protocol::ExecutionOwner;

use crate::rules::BashEnforcement;
use crate::shell_state::ShellStateSnapshot;
use crate::{ShellDispatchCheck, ShellEnvironmentEvidence};

use super::{BackendError, BackendResult};

/// Produced from the tool policy. Backends decide whether they can satisfy it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxRequirement {
    NotRequired,
    Required,
}

impl SandboxRequirement {
    pub fn from_enforcement(enforcement: BashEnforcement) -> Self {
        match enforcement {
            BashEnforcement::Unrestricted => Self::NotRequired,
            BashEnforcement::RequireSandbox => Self::Required,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputView {
    Snapshot,
    Chunk,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputCursor {
    pub stdout: u64,
    pub stderr: u64,
}

/// Half-open `[start, end)` byte range in the original stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteSpan {
    pub start: u64,
    pub end: u64,
}

pub type ByteStream = Arc<dyn Fn(Vec<u8>, String) + Send + Sync>;
pub type RawLogSink = Arc<dyn Fn(&[u8]) + Send + Sync>;

#[derive(Clone)]
pub struct CommandSpec {
    pub command: String,
    pub cwd: PathBuf,
    pub env: BTreeMap<OsString, OsString>,
    pub deadline: Duration,
    pub owner: ExecutionOwner,
    pub sandbox: SandboxRequirement,
    /// Ignored by every backend. An ACP allow must not satisfy [`SandboxRequirement::Required`].
    pub acp_confirmed: bool,
    /// Ignored by every backend. A client terminal does not prove an OS sandbox.
    pub client_terminal: bool,
    pub capture_shell_state: bool,
    /// Private cwd and exports. Client terminals must not copy this onto the wire.
    pub restored_shell: Option<ShellStateSnapshot>,
    /// Local approval evidence for launch. This stays off transport wires.
    /// Direct native callers with evidence must leave `env` empty.
    pub approved_shell_environment: Option<Arc<ShellEnvironmentEvidence>>,
    /// Process-local admission check for an opted-in backend's actual start.
    pub shell_dispatch_check: Option<Arc<dyn Fn() -> ShellDispatchCheck + Send + Sync>>,
    pub stream: Option<Arc<dyn Fn(String) + Send + Sync>>,
    pub byte_stream: Option<ByteStream>,
    /// Optional raw stdout/stderr tap for foreground log persistence.
    pub raw_log_sink: Option<RawLogSink>,
    /// Optional reliable output path; native preview callbacks remain best effort.
    pub output_observer: Option<Arc<dyn crate::tool::ToolOutputObserver>>,
    pub live_output: Option<Arc<std::sync::Mutex<String>>>,
    pub clean_readonly_env: bool,
}

impl CommandSpec {
    pub fn new(
        command: String,
        cwd: PathBuf,
        env: BTreeMap<OsString, OsString>,
        deadline: Duration,
        owner: ExecutionOwner,
        sandbox: SandboxRequirement,
    ) -> Self {
        Self {
            command,
            cwd,
            env,
            deadline,
            owner,
            sandbox,
            acp_confirmed: false,
            client_terminal: false,
            capture_shell_state: false,
            restored_shell: None,
            approved_shell_environment: None,
            shell_dispatch_check: None,
            stream: None,
            byte_stream: None,
            raw_log_sink: None,
            output_observer: None,
            live_output: None,
            clean_readonly_env: false,
        }
    }

    /// Consume the local admission check immediately before committing to start.
    pub fn check_shell_dispatch(&mut self) -> Result<(), Box<BackendError>> {
        match self.shell_dispatch_check.take().map(|check| check()) {
            None | Some(ShellDispatchCheck::Proceed) => Ok(()),
            Some(ShellDispatchCheck::Recheck) => {
                Err(Box::new(BackendError::shell_dispatch_recheck()))
            }
            Some(ShellDispatchCheck::Cancelled) => Err(Box::new(BackendError::cancelled())),
        }
    }
}

/// The helper calls this after reserving capacity for its startup request.
/// The caller validates the approval and invokes enqueue in the same operation.
pub type CommandStartAdmission<'a> =
    &'a mut (dyn FnMut(&mut dyn FnMut()) -> Result<(), Box<BackendError>> + Send);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub stdout_tail: Vec<u8>,
    pub stderr_tail: Vec<u8>,
    pub stdout_total: usize,
    pub stderr_total: usize,
    pub budget: usize,
    /// Includes both local display projection and upstream loss. Only report
    /// absolute spans and gaps when the original stream offsets are known.
    pub truncated: bool,
    pub view: OutputView,
    pub cursor: OutputCursor,
    /// Absolute range of `stdout` in the original stream.
    pub stdout_head_span: Option<ByteSpan>,
    /// Absolute range of `stdout_tail` in the original stream.
    pub stdout_tail_span: Option<ByteSpan>,
    pub stderr_head_span: Option<ByteSpan>,
    pub stderr_tail_span: Option<ByteSpan>,
    /// Discarded stdout bytes this read crossed or landed in.
    pub stdout_gap: Option<ByteSpan>,
    /// Discarded stderr bytes this read crossed or landed in.
    pub stderr_gap: Option<ByteSpan>,
}

impl CommandOutput {
    /// A local head/tail projection can still prove cumulative progress.
    /// Require a complete accounting for both streams, including the final
    /// byte. A clipped upstream buffer has no absolute positions.
    pub fn has_reliable_progress(&self) -> bool {
        if self.view != OutputView::Snapshot {
            return false;
        }
        if !self.truncated {
            return true;
        }
        let exact = |total: usize,
                     head: &[u8],
                     tail: &[u8],
                     head_span: Option<ByteSpan>,
                     tail_span: Option<ByteSpan>,
                     gap: Option<ByteSpan>| {
            if total <= self.budget {
                return head.len() == total
                    && tail.is_empty()
                    && gap.is_none()
                    && tail_span.is_none()
                    && head_span
                        == (total > 0).then_some(ByteSpan {
                            start: 0,
                            end: total as u64,
                        });
            }
            let Some(start) = total.checked_sub(tail.len()) else {
                return false;
            };
            let start = start as u64;
            let end = head.len() as u64;
            !head.is_empty()
                && !tail.is_empty()
                && end < start
                && head_span == Some(ByteSpan { start: 0, end })
                && gap
                    == Some(ByteSpan {
                        start: end,
                        end: start,
                    })
                && tail_span
                    == Some(ByteSpan {
                        start,
                        end: total as u64,
                    })
        };
        (self.stdout_total > self.budget || self.stderr_total > self.budget)
            && exact(
                self.stdout_total,
                &self.stdout,
                &self.stdout_tail,
                self.stdout_head_span,
                self.stdout_tail_span,
                self.stdout_gap,
            )
            && exact(
                self.stderr_total,
                &self.stderr,
                &self.stderr_tail,
                self.stderr_head_span,
                self.stderr_tail_span,
                self.stderr_gap,
            )
    }

    pub fn empty(view: OutputView) -> Self {
        Self {
            stdout: Vec::new(),
            stderr: Vec::new(),
            stdout_tail: Vec::new(),
            stderr_tail: Vec::new(),
            stdout_total: 0,
            stderr_total: 0,
            budget: 0,
            truncated: false,
            view,
            cursor: OutputCursor {
                stdout: 0,
                stderr: 0,
            },
            stdout_head_span: None,
            stdout_tail_span: None,
            stderr_head_span: None,
            stderr_tail_span: None,
            stdout_gap: None,
            stderr_gap: None,
        }
    }

    pub fn stdout_text(&self) -> String {
        stream_text(
            &self.stdout,
            &self.stdout_tail,
            self.stdout_total,
            self.budget,
        )
    }

    pub fn stderr_text(&self) -> String {
        stream_text(
            &self.stderr,
            &self.stderr_tail,
            self.stderr_total,
            self.budget,
        )
    }
}

pub fn command_model_text(output: &CommandOutput) -> String {
    combine_model_text(&output.stdout_text(), &output.stderr_text())
}

pub fn combine_model_text(stdout: &str, stderr: &str) -> String {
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

fn stream_text(head: &[u8], tail: &[u8], total: usize, budget: usize) -> String {
    if budget == 0 || total <= budget {
        let mut all = head.to_vec();
        all.extend_from_slice(tail);
        return String::from_utf8_lossy(&all).into_owned();
    }
    let head_s = String::from_utf8_lossy(head);
    let tail_s = String::from_utf8_lossy(tail);
    format!(
        "{head_s}\n\n[truncated {} bytes]\n\n{tail_s}",
        total.saturating_sub(budget)
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandExit {
    pub code: Option<i32>,
    pub signal: Option<i32>,
    pub timed_out: bool,
    pub cancelled: bool,
    pub shell: Option<ShellStateSnapshot>,
}

/// A backend-reported process result and any failure observed by the output source.
/// `output_failed == false` does not confirm physical delivery to a client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandCompletion {
    pub exit: CommandExit,
    pub output_failed: bool,
}

/// How the task registry can observe output while a command is still running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputMonitoring {
    /// Every new chunk reaches the registry's raw log sink.
    Stream,
    /// A bounded call to output(None) can obtain the current terminal snapshot.
    Snapshot,
    /// No reliable source of live progress.
    Unavailable,
}

#[async_trait]
pub trait CommandHandle: Send + Sync {
    /// Confirmed process start in the host's monotonic clock domain.
    /// Leave unknown for opaque RPCs. Dispatch time includes transport and queueing.
    fn started_at(&self) -> Option<tokio::time::Instant> {
        None
    }

    fn output_monitoring(&self) -> OutputMonitoring {
        OutputMonitoring::Unavailable
    }

    /// Local group for a read-only liveness check after a supervisor restart.
    /// Remote backends must never return a remote PID here.
    fn local_process_group(&self) -> Option<i32> {
        None
    }

    async fn output(&self, cursor: Option<OutputCursor>) -> BackendResult<CommandOutput>;
    async fn wait(&self) -> BackendResult<CommandExit>;
    async fn wait_completion(&self) -> BackendResult<CommandCompletion> {
        self.wait().await.map(|exit| CommandCompletion {
            exit,
            output_failed: false,
        })
    }
    /// Cancel the kill token without waiting for grace or exit.
    fn request_kill(&self);
    async fn kill(&self) -> BackendResult<()>;
    async fn release(&self) -> BackendResult<()>;
    /// Publish the client terminal reference and bind its write receipt.
    fn announce_terminal(
        &self,
        observer: &dyn crate::TerminalObserver,
    ) -> Result<(), Box<crate::BackendError>> {
        if let Some(id) = self.terminal_label() {
            self.attach_presentation(observer.created(&id)?);
        }
        Ok(())
    }
    /// Bind the actual terminal reference receipt before the handle can release.
    fn attach_presentation(&self, _receipt: crate::TerminalPresentation) {}
    /// Client terminal id, when this handle is a v1 client terminal.
    fn terminal_label(&self) -> Option<String> {
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendShell {
    Bash { program: String },
    PosixSh { program: String },
    Unknown,
}

impl BackendShell {
    pub fn binary_path(&self) -> &str {
        match self {
            Self::Bash { program } | Self::PosixSh { program } => program.as_str(),
            Self::Unknown => "/bin/sh",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadonlyEnvPolicy {
    Untrusted,
    CleanIsolated,
    InheritsHostProcess,
}

#[async_trait]
pub trait CommandBackend: Send + Sync {
    async fn spawn(
        &self,
        spec: CommandSpec,
        cancel: CancellationToken,
    ) -> BackendResult<Arc<dyn CommandHandle>>;

    /// Native and helper backends run the wrapped command locally. A client
    /// terminal must not receive exports inside the RPC command.
    fn accepts_shell_wrapper(&self) -> bool {
        true
    }

    fn is_native(&self) -> bool {
        false
    }

    fn shell_capability(&self) -> BackendShell {
        BackendShell::Unknown
    }

    fn readonly_env_policy(&self) -> ReadonlyEnvPolicy {
        ReadonlyEnvPolicy::Untrusted
    }

    /// The backend consumes `CommandSpec::shell_dispatch_check` after preparation
    /// and immediately before committing to start the command.
    fn checks_shell_dispatch_at_start(&self) -> bool {
        false
    }

    /// The concrete local launcher for calls that bind captured shell environments.
    #[doc(hidden)]
    fn native_shell_environment_backend(&self) -> Option<&super::NativeCommandBackend> {
        None
    }
}

/// Client terminal capability and ACP confirmation are not an OS sandbox.
pub fn ensure_command_sandbox(
    spec: &CommandSpec,
    os_sandbox: bool,
) -> Result<(), Box<BackendError>> {
    let _ignored = (spec.acp_confirmed, spec.client_terminal);
    if spec.sandbox == SandboxRequirement::Required && !os_sandbox {
        Err(Box::new(BackendError::denied(
            "sandbox required but no OS sandbox is available",
        )))
    } else {
        Ok(())
    }
}

pub struct IdleCommandHandle;

#[async_trait]
impl CommandHandle for IdleCommandHandle {
    async fn output(&self, cursor: Option<OutputCursor>) -> BackendResult<CommandOutput> {
        let view = if cursor.is_some() {
            OutputView::Chunk
        } else {
            OutputView::Snapshot
        };
        Ok(CommandOutput::empty(view))
    }

    async fn wait(&self) -> BackendResult<CommandExit> {
        Ok(CommandExit {
            code: Some(0),
            signal: None,
            timed_out: false,
            cancelled: false,
            shell: None,
        })
    }

    fn request_kill(&self) {}

    async fn kill(&self) -> BackendResult<()> {
        Ok(())
    }

    async fn release(&self) -> BackendResult<()> {
        Ok(())
    }
}

struct GateCounts {
    creates: AtomicUsize,
    spawns: AtomicUsize,
    client_terminal: bool,
    acp_confirmed: bool,
    supported: AtomicBool,
}

impl GateCounts {
    fn new(client_terminal: bool, acp_confirmed: bool) -> Self {
        Self {
            creates: AtomicUsize::new(0),
            spawns: AtomicUsize::new(0),
            client_terminal,
            acp_confirmed,
            supported: AtomicBool::new(false),
        }
    }

    fn os_sandbox(&self) -> bool {
        let _ = (self.client_terminal, self.acp_confirmed);
        self.supported.load(Ordering::SeqCst)
    }
}

pub struct HelperCommandBackend {
    counts: GateCounts,
}

pub struct ClientCommandBackend {
    counts: GateCounts,
}

impl Default for HelperCommandBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl Default for ClientCommandBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl HelperCommandBackend {
    pub fn new() -> Self {
        Self::with_client_claims(false, false)
    }

    pub fn with_client_claims(client_terminal: bool, acp_confirmed: bool) -> Self {
        Self {
            counts: GateCounts::new(client_terminal, acp_confirmed),
        }
    }

    pub fn creates(&self) -> usize {
        self.counts.creates.load(Ordering::SeqCst)
    }

    pub fn spawns(&self) -> usize {
        self.counts.spawns.load(Ordering::SeqCst)
    }
}

impl ClientCommandBackend {
    pub fn new() -> Self {
        Self::with_client_claims(false, false)
    }

    pub fn with_client_claims(client_terminal: bool, acp_confirmed: bool) -> Self {
        Self {
            counts: GateCounts::new(client_terminal, acp_confirmed),
        }
    }

    pub fn creates(&self) -> usize {
        self.counts.creates.load(Ordering::SeqCst)
    }

    pub fn spawns(&self) -> usize {
        self.counts.spawns.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl CommandBackend for HelperCommandBackend {
    async fn spawn(
        &self,
        spec: CommandSpec,
        _cancel: CancellationToken,
    ) -> BackendResult<Arc<dyn CommandHandle>> {
        ensure_command_sandbox(&spec, self.counts.os_sandbox())?;
        self.counts.creates.fetch_add(1, Ordering::SeqCst);
        Err(BackendError::unsupported(
            "helper command backend has no process supervisor",
        ))
    }
}

#[async_trait]
impl CommandBackend for ClientCommandBackend {
    async fn spawn(
        &self,
        spec: CommandSpec,
        _cancel: CancellationToken,
    ) -> BackendResult<Arc<dyn CommandHandle>> {
        ensure_command_sandbox(&spec, self.counts.os_sandbox())?;
        self.counts.creates.fetch_add(1, Ordering::SeqCst);
        Err(BackendError::unsupported(
            "client terminal capability is not an OS sandbox and does not spawn",
        ))
    }
}
