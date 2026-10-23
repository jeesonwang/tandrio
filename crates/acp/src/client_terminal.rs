//! v1 client terminals and v2 agent-owned terminal bytes.
//!
//! A client that advertises `terminal` is not an OS sandbox. Create stays
//! alive across cancel so a late id is killed and released once. Background
//! output is cached before release. `terminal/output` is an authoritative
//! snapshot: repeated text is not turned into a guessed delta.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_client_protocol::schema::v1;
use async_trait::async_trait;
use tokio::sync::{oneshot, Notify};
use tokio_util::sync::CancellationToken;
use tools::{
    ensure_command_sandbox, BackendError, BackendResult, ByteSpan, CommandBackend, CommandExit,
    CommandHandle, CommandOutput, CommandSpec, HelperJobId, HelperOutput, NativeCommandBackend,
    OutputCursor, OutputView, PreparedShellJob, ShellState, ShellStateSnapshot,
};

use crate::error::{AcpResult, ProtocolError};
use crate::gateway::ClientPeer;
use crate::resources::{ResourceCleanupError, ResourceId, ResourceLease, ResourceRegistry};
use crate::session::SessionPermit;
use crate::transport::{ClientMethod, ResourceOwner};

const STREAM_BUDGET: usize = 16 * 1024;
const DEFAULT_CREATE_TIMEOUT: Duration = Duration::from_secs(30);

enum Placement {
    Remote,
    Shared(PathBuf),
}

/// How a session reaches a shell. v2 never uses client terminal callbacks.
pub struct TerminalCaps {
    enabled: bool,
    v2: bool,
    timeout: Duration,
    peer: Option<ClientPeer>,
    session_id: String,
    session_slot: Option<Arc<Mutex<String>>>,
    placement: Placement,
    helper_lease: Option<PathBuf>,
    helper: Option<Arc<dyn TerminalHelper>>,
}

impl TerminalCaps {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            v2: false,
            timeout: DEFAULT_CREATE_TIMEOUT,
            peer: None,
            session_id: String::new(),
            session_slot: None,
            placement: Placement::Remote,
            helper_lease: None,
            helper: None,
        }
    }

    pub fn create_timeout(&self) -> Duration {
        self.timeout
    }

    pub fn v2(mut self) -> Self {
        self.v2 = true;
        self
    }

    pub fn remote(mut self) -> Self {
        self.placement = Placement::Remote;
        self
    }

    pub fn shared(mut self, root: PathBuf) -> Self {
        self.placement = Placement::Shared(root);
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn with_peer(mut self, peer: ClientPeer, session_id: impl Into<String>) -> Self {
        self.session_id = session_id.into();
        self.peer = Some(peer);
        self
    }

    pub fn with_helper_lease(mut self, path: PathBuf) -> Self {
        self.helper_lease = Some(path);
        self
    }

    /// Task 13 helper. The client executes `program`/`args` from prepare, never
    /// an agent-local script path.
    pub fn with_helper(mut self, helper: Arc<dyn TerminalHelper>) -> Self {
        self.helper = Some(helper);
        self
    }

    pub(crate) fn with_permit(mut self, permit: Arc<SessionPermit>) -> Self {
        self.session_slot = Some(permit.id_slot());
        self
    }
}

/// v1 references the client terminal. v2 replays agent-owned bytes.
#[derive(Debug)]
pub struct TerminalDisplay {
    id: String,
    kind: DisplayKind,
}

#[derive(Debug)]
enum DisplayKind {
    Client,
    Agent { log: Vec<u8>, chunks: Vec<Vec<u8>> },
    Authoritative { snapshot: Vec<u8> },
}

/// Private shell channel from Task 13. Exports stay in the helper.
#[async_trait]
pub trait TerminalHelper: Send + Sync {
    async fn prepare(&self, spec: CommandSpec) -> BackendResult<PreparedShellJob>;
    async fn output(&self, job: &HelperJobId, cursor: OutputCursor) -> BackendResult<HelperOutput>;
    async fn state(&self, job: &HelperJobId) -> BackendResult<ShellStateSnapshot>;
    async fn kill(&self, job: &HelperJobId) -> BackendResult<()>;
    async fn release(&self, job: &HelperJobId) -> BackendResult<()>;
}

pub struct TerminalReplay {
    pub reference_id: String,
    pub snapshot: Vec<u8>,
    pub chunks: Vec<Vec<u8>>,
}

impl TerminalDisplay {
    pub fn client_reference(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            kind: DisplayKind::Client,
        }
    }

    pub fn agent_owned(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            kind: DisplayKind::Agent {
                log: Vec::new(),
                chunks: Vec::new(),
            },
        }
    }

    pub fn authoritative(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            kind: DisplayKind::Authoritative {
                snapshot: Vec::new(),
            },
        }
    }

    pub fn reference_id(&self) -> &str {
        &self.id
    }

    pub fn v1_terminal_id(&self) -> Option<&str> {
        matches!(self.kind, DisplayKind::Client).then_some(self.id.as_str())
    }

    pub fn cursor(&self) -> OutputCursor {
        match &self.kind {
            DisplayKind::Agent { log, .. } => OutputCursor {
                stdout: log.len() as u64,
                stderr: 0,
            },
            DisplayKind::Client | DisplayKind::Authoritative { .. } => OutputCursor {
                stdout: 0,
                stderr: 0,
            },
        }
    }

    pub(crate) fn retained_bytes(&self) -> usize {
        let payload = match &self.kind {
            DisplayKind::Client => 0,
            DisplayKind::Authoritative { snapshot } => snapshot.capacity(),
            DisplayKind::Agent { log, chunks } => log
                .capacity()
                .saturating_add(
                    chunks
                        .capacity()
                        .saturating_mul(std::mem::size_of::<Vec<u8>>()),
                )
                .saturating_add(chunks.iter().map(Vec::capacity).sum::<usize>()),
        };
        self.id
            .capacity()
            .saturating_add(payload)
            .saturating_add(std::mem::size_of::<Self>())
    }

    pub fn snapshot_bytes(&self) -> &[u8] {
        match &self.kind {
            DisplayKind::Agent { log, .. } => log,
            DisplayKind::Authoritative { snapshot } => snapshot,
            DisplayKind::Client => &[],
        }
    }

    /// Append real private-log bytes. The returned chunk is that suffix only.
    pub fn append_private(&mut self, bytes: &[u8]) -> Option<Vec<u8>> {
        if bytes.is_empty() {
            return None;
        }
        let DisplayKind::Agent { log, chunks } = &mut self.kind else {
            return None;
        };
        log.extend_from_slice(bytes);
        chunks.push(bytes.to_vec());
        Some(bytes.to_vec())
    }

    /// Replace the terminal/output snapshot. Never synthesizes a delta.
    pub fn observe_terminal_output(&mut self, output: &str) -> Option<Vec<u8>> {
        if let DisplayKind::Authoritative { snapshot } = &mut self.kind {
            *snapshot = output.as_bytes().to_vec();
        }
        None
    }

    pub fn v2_replay(&self) -> TerminalReplay {
        let (snapshot, chunks) = match &self.kind {
            DisplayKind::Agent { log, chunks } => (log.clone(), chunks.clone()),
            DisplayKind::Authoritative { snapshot } => (snapshot.clone(), Vec::new()),
            DisplayKind::Client => (Vec::new(), Vec::new()),
        };
        TerminalReplay {
            reference_id: self.id.clone(),
            snapshot,
            chunks,
        }
    }
}

struct LeaseInner {
    live: Mutex<HashSet<String>>,
}

/// One pending create. The id can be transferred once.
pub struct TerminalLeaseRegistry {
    inner: Arc<LeaseInner>,
}

pub struct PendingTerminal {
    registry: Arc<LeaseInner>,
    open: bool,
}

pub struct TransferredTerminal {
    id: String,
}

impl TerminalLeaseRegistry {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(LeaseInner {
                live: Mutex::new(HashSet::new()),
            }),
        }
    }

    pub fn reserve(&self, owner: ResourceOwner) -> PendingTerminal {
        let _ = owner;
        PendingTerminal {
            registry: Arc::clone(&self.inner),
            open: true,
        }
    }
}

impl PendingTerminal {
    pub fn transfer(mut self, terminal_id: impl Into<String>) -> Result<TransferredTerminal, Self> {
        let terminal_id = terminal_id.into();
        if terminal_id.is_empty() || !self.open {
            return Err(self);
        }
        let claimed = {
            let mut live = self.registry.live.lock().expect("terminals");
            live.insert(terminal_id.clone())
        };
        if !claimed {
            return Err(self);
        }
        self.open = false;
        Ok(TransferredTerminal { id: terminal_id })
    }
}

impl TransferredTerminal {
    pub fn terminal_id(&self) -> &str {
        &self.id
    }
}

struct JobPaths {
    dir: PathBuf,
    script: PathBuf,
    stdout: PathBuf,
    stderr: PathBuf,
    state: PathBuf,
}

struct Shared {
    peer: ClientPeer,
    session_id: String,
    timeout: Duration,
    resource_owner: ResourceOwner,
    deadline: Option<tokio::time::Instant>,
    remote: bool,
    capture: bool,
    job: Option<JobPaths>,
    helper: Option<Arc<dyn TerminalHelper>>,
    helper_job: Mutex<Option<HelperJobId>>,
    helper_lease: Mutex<Option<PathBuf>>,
    id: Mutex<Option<String>>,
    live_ids: Arc<Mutex<Vec<String>>>,
    exit: Mutex<Option<CommandExit>>,
    notify: Notify,
    op_cancel: CancellationToken,
    kill: CancellationToken,
    kill_sent: AtomicBool,
    release_sent: AtomicBool,
    unconfirmed: AtomicBool,
    client_cleanups: Arc<AtomicUsize>,
}

struct Inner {
    caps_peer: Option<ClientPeer>,
    session_id: String,
    session_slot: Option<Arc<Mutex<String>>>,
    registry: Arc<ResourceRegistry>,
    leases: Mutex<Vec<ResourceLease>>,
    sessions: Mutex<Vec<String>>,
    live_ids: Arc<Mutex<Vec<String>>>,
    creates: AtomicUsize,
    client_cleanups: Arc<AtomicUsize>,
    timeout: Duration,
    placement: Placement,
    helper_lease: Mutex<Option<PathBuf>>,
    helper: Option<Arc<dyn TerminalHelper>>,
    terminals: TerminalLeaseRegistry,
}

pub struct ClientTerminalBackend {
    inner: Arc<Inner>,
}

impl ClientTerminalBackend {
    pub fn new(caps: TerminalCaps, registry: Arc<ResourceRegistry>) -> Self {
        Self {
            inner: Arc::new(Inner {
                caps_peer: caps.peer,
                session_id: caps.session_id,
                session_slot: caps.session_slot,
                registry,
                leases: Mutex::new(Vec::new()),
                sessions: Mutex::new(Vec::new()),
                live_ids: Arc::new(Mutex::new(Vec::new())),
                creates: AtomicUsize::new(0),
                client_cleanups: Arc::new(AtomicUsize::new(0)),
                timeout: caps.timeout,
                placement: caps.placement,
                helper_lease: Mutex::new(caps.helper_lease),
                helper: caps.helper,
                terminals: TerminalLeaseRegistry::new(),
            }),
        }
    }

    pub fn creates(&self) -> usize {
        self.inner.creates.load(Ordering::SeqCst)
    }

    pub fn client_cleanups(&self) -> usize {
        self.inner.client_cleanups.load(Ordering::SeqCst)
    }

    pub fn claims_private_state(&self) -> bool {
        matches!(self.inner.placement, Placement::Shared(_))
    }

    pub fn registered_sessions(&self) -> Vec<String> {
        self.inner.sessions.lock().expect("sessions").clone()
    }

    pub fn live_terminal_ids(&self) -> Vec<String> {
        self.inner.live_ids.lock().expect("ids").clone()
    }

    pub async fn release_all(&self) {
        let leases = std::mem::take(&mut *self.inner.leases.lock().expect("leases"));
        drop(leases);
    }
}

/// No terminal capability, and every v2 session, uses the native backend.
pub fn select_command_backend(
    caps: TerminalCaps,
    registry: Arc<ResourceRegistry>,
) -> AcpResult<Arc<dyn CommandBackend>> {
    if caps.v2 || !caps.enabled {
        return Ok(Arc::new(NativeCommandBackend::new()));
    }
    if caps.peer.is_none() {
        return Err(ProtocolError::invalid_params(
            "client terminal requires a peer",
        ));
    }
    Ok(Arc::new(ClientTerminalBackend::new(caps, registry)))
}

struct TerminalResource {
    shared: Arc<Shared>,
}

#[async_trait]
impl crate::resources::OwnedResource for TerminalResource {
    async fn cleanup(&mut self) -> Result<(), ResourceCleanupError> {
        self.shared.client_cleanups.fetch_add(1, Ordering::SeqCst);
        let rpc = self.shared.finish_remote().await;
        self.shared.release_helper_job().await;
        self.shared.remove_local_lease();
        if self.shared.unconfirmed.load(Ordering::SeqCst) {
            return Err(ResourceCleanupError::unconfirmed(
                "terminal cleanup was not confirmed",
            ));
        }
        match rpc {
            Ok(()) => Ok(()),
            Err(error) => Err(ResourceCleanupError::new(ResourceId::raw_zero(), error)),
        }
    }
}

struct ClientHandle {
    shared: Arc<Shared>,
}

#[async_trait]
impl CommandBackend for ClientTerminalBackend {
    fn accepts_shell_wrapper(&self) -> bool {
        false
    }

    async fn spawn(
        &self,
        spec: CommandSpec,
        cancel: CancellationToken,
    ) -> BackendResult<Arc<dyn CommandHandle>> {
        // Client terminal capability and ACP confirmation are not a sandbox.
        ensure_command_sandbox(&spec, false)?;
        let session_id = self.session_id(&spec)?;
        let peer = self
            .inner
            .caps_peer
            .clone()
            .ok_or_else(|| BackendError::denied("client terminal peer is not bound"))?;
        let prepared = match &self.inner.helper {
            Some(helper) => Some(helper.prepare(spec.clone()).await?),
            None => None,
        };
        let job = if prepared.is_some() {
            None
        } else {
            match &self.inner.placement {
                Placement::Shared(root) => Some(prepare_job(root, &spec)?),
                Placement::Remote => None,
            }
        };
        let (command, args) = if let Some(prepared) = &prepared {
            (prepared.program.clone(), prepared.args.clone())
        } else if let Some(job) = &job {
            (
                "/bin/bash".to_string(),
                vec![job.script.display().to_string()],
            )
        } else {
            // Remote clients exec argv. The user command is one `-c` argument.
            // restored_shell exports stay out of terminal/create.
            (
                "/bin/bash".to_string(),
                vec!["-c".to_string(), spec.command.clone()],
            )
        };
        self.inner.creates.fetch_add(1, Ordering::SeqCst);
        let deadline = if spec.deadline == Duration::MAX {
            None
        } else {
            Some(tokio::time::Instant::now() + spec.deadline)
        };
        let helper_lease = self.inner.helper_lease.lock().expect("lease").clone();
        let resource_owner =
            ResourceOwner::new(peer.connection_id(), spec.owner.session_id.clone());
        let shared = Arc::new(Shared {
            peer: peer.clone(),
            session_id: session_id.clone(),
            timeout: self.inner.timeout,
            resource_owner: resource_owner.clone(),
            deadline,
            remote: matches!(self.inner.placement, Placement::Remote),
            capture: spec.capture_shell_state
                && (self.inner.helper.is_some()
                    || !matches!(self.inner.placement, Placement::Remote)),
            job,
            helper: self.inner.helper.clone(),
            helper_job: Mutex::new(prepared.as_ref().map(|job| job.job.clone())),
            helper_lease: Mutex::new(helper_lease),
            id: Mutex::new(None),
            live_ids: Arc::clone(&self.inner.live_ids),
            exit: Mutex::new(None),
            notify: Notify::new(),
            op_cancel: cancel.clone(),
            kill: CancellationToken::new(),
            kill_sent: AtomicBool::new(false),
            release_sent: AtomicBool::new(false),
            unconfirmed: AtomicBool::new(false),
            client_cleanups: Arc::clone(&self.inner.client_cleanups),
        });
        let pending = self.inner.terminals.reserve(resource_owner.clone());
        let lease = self
            .inner
            .registry
            .register(
                resource_owner,
                Box::new(TerminalResource {
                    shared: Arc::clone(&shared),
                }),
            )
            .map_err(|error| BackendError::io(error.to_string()))?;
        self.inner.leases.lock().expect("leases").push(lease);
        self.inner
            .sessions
            .lock()
            .expect("sessions")
            .push(spec.owner.session_id.clone());
        let params = serde_json::to_value(terminal_request(&session_id, &command, &args, &spec))
            .map_err(|error| BackendError::io(error.to_string()))?;
        let rpc_cancel = CancellationToken::new();
        let (tx, mut rx) = oneshot::channel();
        let request_peer = peer.clone();
        let request_owner = shared.resource_owner.clone();
        tokio::spawn(async move {
            let result = request_peer
                .request(
                    ClientMethod::CreateTerminal,
                    params,
                    request_owner,
                    rpc_cancel,
                )
                .await;
            let _ = tx.send(result);
        });
        tokio::select! {
            biased;
            result = &mut rx => self.finish_create(result, pending, Arc::clone(&shared)).await,
            _ = cancel.cancelled() => {
                let shared = Arc::clone(&shared);
                tokio::spawn(async move {
                    let _ = finish_late(rx, pending, shared, true).await;
                });
                Err(BackendError::cancelled())
            }
            _ = tokio::time::sleep(self.inner.timeout) => {
                let shared = Arc::clone(&shared);
                tokio::spawn(async move {
                    let _ = finish_late(rx, pending, shared, false).await;
                });
                Err(BackendError::io("terminal create timed out"))
            }
        }
    }
}

impl ClientTerminalBackend {
    fn session_id(&self, spec: &CommandSpec) -> BackendResult<String> {
        if let Some(slot) = &self.inner.session_slot {
            let id = slot.lock().expect("session").clone();
            if let Some(id) = bound_session(&id) {
                return Ok(id);
            }
        }
        if let Some(id) = bound_session(&spec.owner.session_id) {
            return Ok(id);
        }
        bound_session(&self.inner.session_id)
            .ok_or_else(|| BackendError::denied("client session id is not bound"))
    }

    async fn finish_create(
        &self,
        result: Result<AcpResult<serde_json::Value>, oneshot::error::RecvError>,
        pending: PendingTerminal,
        shared: Arc<Shared>,
    ) -> BackendResult<Arc<dyn CommandHandle>> {
        adopt_create(result, pending, shared).await
    }
}

async fn finish_late(
    rx: oneshot::Receiver<AcpResult<serde_json::Value>>,
    pending: PendingTerminal,
    shared: Arc<Shared>,
    cancelled: bool,
) -> BackendResult<Arc<dyn CommandHandle>> {
    let result = rx.await;
    if let Ok(Ok(value)) = &result {
        if let Some(id) = terminal_id_of(value) {
            let _ = pending.transfer(id.clone());
            shared.remember_id(id);
            let _ = shared.send_kill().await;
            let _ = shared.send_release().await;
        }
    } else if let Ok(Err(error)) = &result {
        if missing_receipt(error) {
            shared.unconfirmed.store(true, Ordering::SeqCst);
        }
    }
    if cancelled {
        Err(BackendError::cancelled())
    } else {
        Err(BackendError::io("terminal create timed out"))
    }
}

async fn adopt_create(
    result: Result<AcpResult<serde_json::Value>, oneshot::error::RecvError>,
    pending: PendingTerminal,
    shared: Arc<Shared>,
) -> BackendResult<Arc<dyn CommandHandle>> {
    let value = match result {
        Ok(Ok(value)) => value,
        Ok(Err(error)) if missing_receipt(&error) => {
            shared.unconfirmed.store(true, Ordering::SeqCst);
            return Err(BackendError::io(error.to_string()));
        }
        Ok(Err(error)) => return Err(BackendError::io(error.to_string())),
        Err(_) => {
            shared.unconfirmed.store(true, Ordering::SeqCst);
            return Err(BackendError::io("terminal create reply was dropped"));
        }
    };
    let id = terminal_id_of(&value)
        .ok_or_else(|| BackendError::io("terminal create response has no id"))?;
    let transferred = pending
        .transfer(id.clone())
        .map_err(|_| BackendError::io("terminal id was already transferred"))?;
    shared.remember_id(transferred.terminal_id().to_string());
    Ok(Arc::new(ClientHandle { shared }))
}

#[async_trait]
impl CommandHandle for ClientHandle {
    fn terminal_label(&self) -> Option<String> {
        self.shared.id.lock().expect("id").clone()
    }

    async fn output(&self, cursor: Option<OutputCursor>) -> BackendResult<CommandOutput> {
        if let Some(output) = self.shared.helper_output(cursor).await? {
            return Ok(output);
        }
        if let Some(job) = &self.shared.job {
            return Ok(output_from_logs(job, cursor));
        }
        let value = self
            .shared
            .rpc(ClientMethod::TerminalOutput, output_params(&self.shared)?)
            .await?;
        let response: v1::TerminalOutputResponse = serde_json::from_value(value)
            .map_err(|_| BackendError::io("terminal output response is invalid"))?;
        let _ = cursor;
        Ok(authoritative_output(response.output.into_bytes()))
    }

    async fn wait(&self) -> BackendResult<CommandExit> {
        if let Some(exit) = self.shared.exit.lock().expect("exit").clone() {
            return Ok(exit);
        }
        let deadline = self.shared.deadline;
        let outcome = tokio::select! {
            biased;
            _ = self.shared.kill.cancelled() => WaitStop::Killed,
            _ = self.shared.op_cancel.cancelled() => WaitStop::Cancelled,
            _ = async {
                if let Some(at) = deadline {
                    tokio::time::sleep_until(at).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => WaitStop::Timeout,
            result = self.shared.rpc(ClientMethod::WaitForTerminalExit, id_params(&self.shared)?) => {
                WaitStop::Rpc(result)
            }
        };
        let mut exit = match outcome {
            WaitStop::Timeout => {
                let _ = self.shared.send_kill().await;
                CommandExit {
                    code: None,
                    signal: None,
                    timed_out: true,
                    cancelled: false,
                    shell: None,
                }
            }
            WaitStop::Cancelled => {
                let _ = self.shared.send_kill().await;
                CommandExit {
                    code: None,
                    signal: None,
                    timed_out: false,
                    cancelled: true,
                    shell: None,
                }
            }
            WaitStop::Killed => {
                let _ = self.shared.send_kill().await;
                match self
                    .shared
                    .rpc(ClientMethod::WaitForTerminalExit, id_params(&self.shared)?)
                    .await
                {
                    Ok(value) => exit_from_response(&self.shared, value)?,
                    Err(_) => CommandExit {
                        code: None,
                        signal: None,
                        timed_out: false,
                        cancelled: false,
                        shell: None,
                    },
                }
            }
            WaitStop::Rpc(result) => exit_from_response(&self.shared, result?)?,
        };
        if let Some(shell) = self.shared.helper_shell().await? {
            exit.shell = Some(shell);
        }
        *self.shared.exit.lock().expect("exit") = Some(exit.clone());
        self.shared.notify.notify_waiters();
        Ok(exit)
    }

    fn request_kill(&self) {
        self.shared.kill.cancel();
    }

    async fn kill(&self) -> BackendResult<()> {
        self.request_kill();
        let _ = self.wait().await?;
        Ok(())
    }

    async fn release(&self) -> BackendResult<()> {
        self.shared.send_release().await?;
        self.shared.release_helper_job().await;
        self.shared.remove_local_lease();
        Ok(())
    }
}

enum WaitStop {
    Timeout,
    Cancelled,
    Killed,
    Rpc(BackendResult<serde_json::Value>),
}

impl Shared {
    fn remember_id(&self, id: String) {
        self.live_ids.lock().expect("ids").push(id.clone());
        *self.id.lock().expect("id") = Some(id);
    }

    async fn finish_remote(&self) -> Result<(), String> {
        let kill = self.send_kill().await;
        let release = self.send_release().await;
        if self.unconfirmed.load(Ordering::SeqCst) || self.id.lock().expect("id").is_none() {
            return Err("terminal cleanup was not confirmed".into());
        }
        if let Err(error) = kill {
            return Err(error.to_string());
        }
        match release {
            Ok(()) => Ok(()),
            Err(error) => Err(error.to_string()),
        }
    }

    async fn helper_output(
        &self,
        cursor: Option<OutputCursor>,
    ) -> BackendResult<Option<CommandOutput>> {
        let Some(helper) = &self.helper else {
            return Ok(None);
        };
        let Some(job) = self.helper_job.lock().expect("job").clone() else {
            return Ok(None);
        };
        let requested = cursor.unwrap_or(OutputCursor {
            stdout: 0,
            stderr: 0,
        });
        let got = helper.output(&job, requested).await?;
        output_from_helper(got, cursor).map(Some)
    }

    async fn helper_shell(&self) -> BackendResult<Option<ShellStateSnapshot>> {
        if !self.capture {
            return Ok(None);
        }
        let Some(helper) = &self.helper else {
            return Ok(None);
        };
        let Some(job) = self.helper_job.lock().expect("job").clone() else {
            return Ok(None);
        };
        helper.state(&job).await.map(Some)
    }

    async fn release_helper_job(&self) {
        let Some(helper) = &self.helper else {
            return;
        };
        let Some(job) = self.helper_job.lock().expect("job").take() else {
            return;
        };
        let _ = helper.kill(&job).await;
        let _ = helper.release(&job).await;
    }

    async fn send_kill(&self) -> BackendResult<()> {
        if self.id.lock().expect("id").is_none() {
            return Err(BackendError::io("terminal kill was not confirmed"));
        }
        if self.kill_sent.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        self.rpc(ClientMethod::KillTerminal, id_params(self)?)
            .await
            .map(|_| ())
    }

    async fn send_release(&self) -> BackendResult<()> {
        if self.id.lock().expect("id").is_none() {
            return Err(BackendError::io("terminal release was not confirmed"));
        }
        if self.release_sent.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        self.rpc(ClientMethod::ReleaseTerminal, id_params(self)?)
            .await
            .map(|_| ())
    }

    fn remove_local_lease(&self) {
        if let Some(path) = self.helper_lease.lock().expect("lease").take() {
            let _ = std::fs::remove_dir_all(&path);
        }
        if let Some(job) = &self.job {
            let _ = std::fs::remove_dir_all(&job.dir);
        }
    }

    async fn rpc(
        &self,
        method: ClientMethod,
        params: serde_json::Value,
    ) -> BackendResult<serde_json::Value> {
        let cancel = CancellationToken::new();
        let result = tokio::time::timeout(
            self.timeout,
            self.peer
                .request(method, params, self.resource_owner.clone(), cancel),
        )
        .await;
        match result {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) if missing_receipt(&error) => {
                self.unconfirmed.store(true, Ordering::SeqCst);
                Err(BackendError::io(error.to_string()))
            }
            Ok(Err(error)) => Err(BackendError::io(error.to_string())),
            Err(_) => Err(BackendError::io("terminal rpc timed out")),
        }
    }
}

fn terminal_request(
    session_id: &str,
    command: &str,
    args: &[String],
    spec: &CommandSpec,
) -> v1::CreateTerminalRequest {
    v1::CreateTerminalRequest::new(session_id.to_string(), command.to_string())
        .args(args.to_vec())
        .cwd(spec.cwd.clone())
}

fn id_params(shared: &Shared) -> BackendResult<serde_json::Value> {
    let id = shared
        .id
        .lock()
        .expect("id")
        .clone()
        .ok_or_else(|| BackendError::io("terminal id is missing"))?;
    Ok(serde_json::json!({
        "sessionId": shared.session_id,
        "terminalId": id,
    }))
}

fn output_params(shared: &Shared) -> BackendResult<serde_json::Value> {
    id_params(shared)
}

fn terminal_id_of(value: &serde_json::Value) -> Option<String> {
    value
        .get("terminalId")
        .and_then(|id| id.as_str())
        .map(str::to_string)
}

fn missing_receipt(error: &ProtocolError) -> bool {
    let detail = match &error.data {
        Some(data) => format!("{} {data}", error.message),
        None => error.message.clone(),
    };
    detail.contains("never received")
        || detail.contains("transport closed")
        || detail.contains("peer loop closed")
        || detail.contains("peer loop dropped")
        || detail.contains("reply was dropped")
}

fn exit_from_response(shared: &Shared, value: serde_json::Value) -> BackendResult<CommandExit> {
    let response: v1::WaitForTerminalExitResponse = serde_json::from_value(value)
        .map_err(|_| BackendError::io("terminal wait response is invalid"))?;
    let code = response
        .exit_status
        .exit_code
        .and_then(|code| i32::try_from(code).ok());
    let signal = parse_signal(response.exit_status.signal.as_deref());
    let shell = if shared.remote {
        None
    } else if shared.capture {
        shared.job.as_ref().and_then(|job| read_shell(&job.state))
    } else {
        None
    };
    Ok(CommandExit {
        code,
        signal,
        timed_out: false,
        cancelled: false,
        shell,
    })
}

fn parse_signal(signal: Option<&str>) -> Option<i32> {
    let signal = signal?.trim();
    if signal.is_empty() {
        return None;
    }
    match signal {
        "SIGTERM" => Some(15),
        "SIGKILL" => Some(9),
        "SIGINT" => Some(2),
        other => other.parse::<i32>().ok().filter(|value| *value > 0),
    }
}

fn read_shell(path: &Path) -> Option<ShellStateSnapshot> {
    let bytes = std::fs::read(path).ok()?;
    if bytes.is_empty() {
        return None;
    }
    let mut state = ShellState::new(PathBuf::new());
    state.apply_dump(&bytes).then(|| state.snapshot())
}

fn authoritative_output(stdout: Vec<u8>) -> CommandOutput {
    let projected = project_stream(&stdout, STREAM_BUDGET);
    CommandOutput {
        stdout: projected.head,
        stderr: Vec::new(),
        stdout_tail: projected.tail,
        stderr_tail: Vec::new(),
        stdout_total: stdout.len(),
        stderr_total: 0,
        budget: STREAM_BUDGET,
        truncated: projected.truncated,
        view: OutputView::Snapshot,
        cursor: OutputCursor {
            stdout: 0,
            stderr: 0,
        },
        stdout_head_span: projected.head_span,
        stdout_tail_span: projected.tail_span,
        stderr_head_span: None,
        stderr_tail_span: None,
        stdout_gap: projected.gap,
        stderr_gap: None,
    }
}

fn output_from_logs(job: &JobPaths, cursor: Option<OutputCursor>) -> CommandOutput {
    let stdout = std::fs::read(&job.stdout).unwrap_or_default();
    let stderr = std::fs::read(&job.stderr).unwrap_or_default();
    let cursor_out = OutputCursor {
        stdout: stdout.len() as u64,
        stderr: stderr.len() as u64,
    };
    if let Some(cursor) = cursor {
        return CommandOutput {
            stdout: slice_from(&stdout, cursor.stdout),
            stderr: slice_from(&stderr, cursor.stderr),
            stdout_tail: Vec::new(),
            stderr_tail: Vec::new(),
            stdout_total: stdout.len(),
            stderr_total: stderr.len(),
            budget: STREAM_BUDGET,
            truncated: stdout.len() > STREAM_BUDGET || stderr.len() > STREAM_BUDGET,
            view: OutputView::Chunk,
            cursor: cursor_out,
            stdout_head_span: None,
            stdout_tail_span: None,
            stderr_head_span: None,
            stderr_tail_span: None,
            stdout_gap: None,
            stderr_gap: None,
        };
    }
    let out = project_stream(&stdout, STREAM_BUDGET);
    let err = project_stream(&stderr, STREAM_BUDGET);
    CommandOutput {
        stdout: out.head,
        stderr: err.head,
        stdout_tail: out.tail,
        stderr_tail: err.tail,
        stdout_total: stdout.len(),
        stderr_total: stderr.len(),
        budget: STREAM_BUDGET,
        truncated: out.truncated || err.truncated,
        view: OutputView::Snapshot,
        cursor: cursor_out,
        stdout_head_span: out.head_span,
        stdout_tail_span: out.tail_span,
        stderr_head_span: err.head_span,
        stderr_tail_span: err.tail_span,
        stdout_gap: out.gap,
        stderr_gap: err.gap,
    }
}

struct Projected {
    head: Vec<u8>,
    tail: Vec<u8>,
    head_span: Option<ByteSpan>,
    tail_span: Option<ByteSpan>,
    gap: Option<ByteSpan>,
    truncated: bool,
}

fn project_stream(bytes: &[u8], budget: usize) -> Projected {
    if bytes.len() <= budget {
        let head_span = (!bytes.is_empty()).then_some(ByteSpan {
            start: 0,
            end: bytes.len() as u64,
        });
        return Projected {
            head: bytes.to_vec(),
            tail: Vec::new(),
            head_span,
            tail_span: None,
            gap: None,
            truncated: false,
        };
    }
    let keep = budget / 2;
    let tail_start = bytes.len() - keep;
    Projected {
        head: bytes[..keep].to_vec(),
        tail: bytes[tail_start..].to_vec(),
        head_span: Some(ByteSpan {
            start: 0,
            end: keep as u64,
        }),
        tail_span: Some(ByteSpan {
            start: tail_start as u64,
            end: bytes.len() as u64,
        }),
        gap: Some(ByteSpan {
            start: keep as u64,
            end: tail_start as u64,
        }),
        truncated: true,
    }
}

fn slice_from(bytes: &[u8], from: u64) -> Vec<u8> {
    let from = usize::try_from(from).unwrap_or(bytes.len());
    if from >= bytes.len() {
        Vec::new()
    } else {
        bytes[from..].to_vec()
    }
}

fn prepare_job(root: &Path, spec: &CommandSpec) -> BackendResult<JobPaths> {
    let root = if root.starts_with(&spec.cwd) {
        private_terminal_root(&spec.cwd)
    } else {
        root.to_path_buf()
    };
    make_private_dir(&root).map_err(|error| BackendError::io(error.to_string()))?;
    let dir = root.join(format!("job-{}", unique_id()));
    make_private_dir(&dir).map_err(|error| BackendError::io(error.to_string()))?;
    let job = JobPaths {
        script: dir.join("script.sh"),
        stdout: dir.join("stdout.log"),
        stderr: dir.join("stderr.log"),
        state: dir.join("state"),
        dir,
    };
    let body = shared_script(spec, &job);
    write_private(&job.script, body.as_bytes())
        .map_err(|error| BackendError::io(error.to_string()))?;
    write_private(&job.stdout, b"").map_err(|error| BackendError::io(error.to_string()))?;
    write_private(&job.stderr, b"").map_err(|error| BackendError::io(error.to_string()))?;
    write_private(&job.state, b"").map_err(|error| BackendError::io(error.to_string()))?;
    Ok(job)
}

pub(crate) fn private_terminal_root(cwd: &Path) -> PathBuf {
    let base = std::env::temp_dir().join(format!("nanobuild-terminals-{}", std::process::id()));
    if base.starts_with(cwd) {
        std::env::temp_dir().join(format!("nanobuild-terminals-out-{}", std::process::id()))
    } else {
        base
    }
}

fn output_from_helper(
    got: HelperOutput,
    cursor: Option<OutputCursor>,
) -> BackendResult<CommandOutput> {
    if cursor.is_some() {
        return Ok(CommandOutput {
            stdout: got.stdout,
            stderr: got.stderr,
            stdout_tail: Vec::new(),
            stderr_tail: Vec::new(),
            stdout_total: got.cursor.stdout as usize,
            stderr_total: got.cursor.stderr as usize,
            budget: STREAM_BUDGET,
            truncated: false,
            view: OutputView::Chunk,
            cursor: got.cursor,
            stdout_head_span: None,
            stdout_tail_span: None,
            stderr_head_span: None,
            stderr_tail_span: None,
            stdout_gap: None,
            stderr_gap: None,
        });
    }
    let snapshot = got
        .snapshot
        .ok_or_else(|| BackendError::io("helper snapshot unavailable"))?;
    let (out, stdout_total) = helper_snapshot_projection(snapshot.stdout)?;
    let (err, stderr_total) = helper_snapshot_projection(snapshot.stderr)?;
    Ok(CommandOutput {
        stdout: out.head,
        stderr: err.head,
        stdout_tail: out.tail,
        stderr_tail: err.tail,
        stdout_total,
        stderr_total,
        budget: STREAM_BUDGET,
        truncated: out.truncated || err.truncated,
        view: OutputView::Snapshot,
        cursor: OutputCursor {
            stdout: stdout_total as u64,
            stderr: stderr_total as u64,
        },
        stdout_head_span: out.head_span,
        stdout_tail_span: out.tail_span,
        stderr_head_span: err.head_span,
        stderr_tail_span: err.tail_span,
        stdout_gap: out.gap,
        stderr_gap: err.gap,
    })
}

fn helper_snapshot_projection(
    stream: tools::HelperStreamSnapshot,
) -> BackendResult<(Projected, usize)> {
    let total =
        usize::try_from(stream.total).map_err(|_| BackendError::io("helper snapshot too large"))?;
    let truncated = total > STREAM_BUDGET;
    let expected = if truncated {
        (STREAM_BUDGET / 2, STREAM_BUDGET / 2)
    } else {
        (total, 0)
    };
    if (stream.head.len(), stream.tail.len()) != expected {
        return Err(BackendError::io("invalid helper snapshot ranges"));
    }
    let head_end = stream.head.len() as u64;
    let tail_start = stream.total - stream.tail.len() as u64;
    Ok((
        Projected {
            head: stream.head,
            tail: stream.tail,
            truncated,
            head_span: (head_end > 0).then_some(ByteSpan {
                start: 0,
                end: head_end,
            }),
            tail_span: truncated.then_some(ByteSpan {
                start: tail_start,
                end: stream.total,
            }),
            gap: truncated.then_some(ByteSpan {
                start: head_end,
                end: tail_start,
            }),
        },
        total,
    ))
}

fn shared_script(spec: &CommandSpec, job: &JobPaths) -> String {
    let command = if let Some(shell) = &spec.restored_shell {
        let mut state = ShellState::new(shell.cwd.clone());
        state.exports = shell.exports.clone();
        if spec.capture_shell_state {
            state.wrap_command(&spec.command, &job.state)
        } else {
            state.wrap_restore_only(&spec.command)
        }
    } else {
        spec.command.clone()
    };
    format!(
        "exec > {} 2> {}\n{command}\n",
        shell_quote(&job.stdout),
        shell_quote(&job.stderr)
    )
}

fn make_private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    Ok(())
}

fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

fn bound_session(id: &str) -> Option<String> {
    if id.is_empty() || id == "pending" {
        None
    } else {
        Some(id.to_string())
    }
}

fn unique_id() -> u64 {
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed) as u64
}

#[cfg(test)]
mod helper_snapshot_fix_tests {
    use super::*;
    fn stream(total: u64, head: u8, tail: u8) -> tools::HelperStreamSnapshot {
        tools::HelperStreamSnapshot {
            head: vec![head; 8192],
            tail: vec![tail; 8192],
            total,
        }
    }
    #[test]
    fn single_post_exit_snapshot_preserves_total_tail_and_gap() {
        let got = HelperOutput {
            stdout: vec![1; 65536],
            stderr: vec![2; 65536],
            cursor: OutputCursor {
                stdout: 65536,
                stderr: 65536,
            },
            eof: false,
            snapshot: Some(tools::HelperSnapshot {
                stdout: stream(170123, 1, 3),
                stderr: stream(210321, 2, 4),
            }),
        };
        let out = output_from_helper(got, None).unwrap();
        assert_eq!(out.stdout_total, 170123);
        assert_eq!(out.stderr_total, 210321);
        assert_eq!(out.stdout_tail, vec![3; 8192]);
        assert_eq!(out.stderr_tail, vec![4; 8192]);
        assert!(out.truncated);
        assert_eq!(out.view, OutputView::Snapshot);
        assert_eq!(
            out.stdout_gap,
            Some(ByteSpan {
                start: 8192,
                end: 170123 - 8192
            })
        );
        assert_eq!(
            out.stderr_gap,
            Some(ByteSpan {
                start: 8192,
                end: 210321 - 8192
            })
        );
        assert_eq!(
            out.cursor,
            OutputCursor {
                stdout: 170123,
                stderr: 210321
            }
        );
    }
    #[test]
    fn old_snapshot_is_error_but_chunk_cursor_stays_actual() {
        let got = HelperOutput {
            stdout: vec![1; 65536],
            stderr: Vec::new(),
            cursor: OutputCursor {
                stdout: 65536,
                stderr: 0,
            },
            eof: false,
            snapshot: None,
        };
        assert!(output_from_helper(got.clone(), None).is_err());
        let out = output_from_helper(
            got,
            Some(OutputCursor {
                stdout: 0,
                stderr: 0,
            }),
        )
        .unwrap();
        assert_eq!(out.stdout.len(), 65536);
        assert_eq!(out.cursor.stdout, 65536);
        assert_eq!(out.view, OutputView::Chunk);
    }
}
