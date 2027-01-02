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

// Private probe scoped to one unit-test session. It stores no terminal ID,
// payload, or printable address.
#[cfg(all(test, feature = "test-local-accepted"))]
pub(crate) struct TestAnnounceProbe {
    session: String,
    identity: usize,
    pub(crate) labels: usize,
    pub(crate) releases: usize,
    pub(crate) conflict: bool,
    pub(crate) snapshot: usize, // 1: same Shared/None; 2: same/Some; 3: mismatch
    pub(crate) waiting_for_operations: Arc<Notify>,
    pub(crate) waiting_for_presentation: Arc<Notify>,
}
#[cfg(all(test, feature = "test-local-accepted"))]
impl TestAnnounceProbe {
    pub(crate) fn new(session: String) -> Self {
        Self {
            session,
            identity: 0,
            labels: 0,
            releases: 0,
            conflict: false,
            snapshot: 0,
            waiting_for_operations: Arc::new(Notify::new()),
            waiting_for_presentation: Arc::new(Notify::new()),
        }
    }
}
#[cfg(all(test, feature = "test-local-accepted"))]
pub(crate) static TEST_ANNOUNCE_PROBE: Mutex<Option<TestAnnounceProbe>> = Mutex::new(None);

use agent_client_protocol::schema::v1;
use async_trait::async_trait;
use tokio::sync::{oneshot, watch, Notify};
use tokio_util::sync::CancellationToken;
use tools::{
    ensure_command_sandbox, BackendError, BackendErrorKind, BackendResult, BackendShell, ByteSpan,
    CommandBackend, CommandExit, CommandHandle, CommandOutput, CommandSpec, HelperJobId,
    HelperOutput, NativeCommandBackend, OutputCursor, OutputView, PreparedShellJob,
    ReadonlyEnvPolicy, ShellState, ShellStateSnapshot,
};

use crate::error::{AcpResult, ProtocolError};
use crate::gateway::{ClientPeer, PeerDispatchError};
use crate::resources::{ResourceCleanupError, ResourceId, ResourceLease, ResourceRegistry};
use crate::session::SessionPermit;
use crate::transport::{ClientMethod, ResourceOwner};

type BoxedBackendResult<T> = Result<T, Box<BackendError>>;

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
    permit: Option<Arc<SessionPermit>>,
    placement: Placement,
    helper_lease: Option<PathBuf>,
    helper: Option<Arc<dyn TerminalHelper>>,
    remote_workspace: bool,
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
            permit: None,
            placement: Placement::Remote,
            helper_lease: None,
            helper: None,
            remote_workspace: false,
        }
    }

    pub fn create_timeout(&self) -> Duration {
        self.timeout
    }

    pub(crate) fn has_helper(&self) -> bool {
        self.helper.is_some()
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

    pub(crate) fn remote_workspace(mut self) -> Self {
        self.remote_workspace = true;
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
        self.permit = Some(permit);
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
    Agent {
        log: Vec<u8>,
        chunk_ends: Vec<usize>,
    },
    Authoritative {
        snapshot: Vec<u8>,
    },
}

/// Private shell channel from Task 13. Exports stay in the helper.
#[async_trait]
pub trait TerminalHelper: Send + Sync {
    async fn prepare(&self, spec: CommandSpec) -> BackendResult<PreparedShellJob>;
    async fn start(
        &self,
        _job: &HelperJobId,
        _cancel: CancellationToken,
        _admit: tools::CommandStartAdmission<'_>,
    ) -> BackendResult<()> {
        Err(BackendError::unsupported(
            "helper-owned execution is unavailable",
        ))
    }
    async fn status(&self, _job: &HelperJobId) -> BackendResult<tools::HelperJobStatus> {
        Err(BackendError::unsupported(
            "helper-owned execution is unavailable",
        ))
    }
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
                chunk_ends: Vec::new(),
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
            DisplayKind::Agent { log, chunk_ends } => log.capacity().saturating_add(
                chunk_ends
                    .capacity()
                    .saturating_mul(std::mem::size_of::<usize>()),
            ),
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
        self.record_private(bytes).then(|| bytes.to_vec())
    }

    pub(crate) fn record_private(&mut self, bytes: &[u8]) -> bool {
        if bytes.is_empty() {
            return false;
        }
        let DisplayKind::Agent { log, chunk_ends } = &mut self.kind else {
            return false;
        };
        log.extend_from_slice(bytes);
        chunk_ends.push(log.len());
        true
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
            DisplayKind::Agent { log, chunk_ends } => {
                let mut start = 0;
                let chunks = chunk_ends
                    .iter()
                    .map(|&end| {
                        let chunk = log[start..end].to_vec();
                        start = end;
                        chunk
                    })
                    .collect();
                (log.clone(), chunks)
            }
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

/// Client terminal IDs already claimed by this backend.
#[derive(Default)]
pub struct TerminalLeaseRegistry {
    claimed: Arc<Mutex<HashSet<String>>>,
}

/// A successful transfer consumes the pending create.
pub struct PendingTerminal {
    claimed: Arc<Mutex<HashSet<String>>>,
}

pub struct TransferredTerminal {
    id: String,
}

impl TerminalLeaseRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reserve(&self, _owner: ResourceOwner) -> PendingTerminal {
        PendingTerminal {
            claimed: Arc::clone(&self.claimed),
        }
    }
}

impl PendingTerminal {
    pub fn transfer(self, terminal_id: impl Into<String>) -> Result<TransferredTerminal, Self> {
        let terminal_id = terminal_id.into();
        if terminal_id.is_empty() {
            return Err(self);
        }
        if !self
            .claimed
            .lock()
            .expect("terminals")
            .insert(terminal_id.clone())
        {
            return Err(self);
        }
        Ok(TransferredTerminal { id: terminal_id })
    }
}

impl TransferredTerminal {
    pub fn terminal_id(&self) -> &str {
        &self.id
    }
}

struct JobPaths {
    // The last owner also cleans up a failed prepare or registration. A
    // confirmed release can retire the files while the handle is still live.
    dir: Mutex<Option<tempfile::TempDir>>,
    script: PathBuf,
    stdout: PathBuf,
    stderr: PathBuf,
    state: PathBuf,
}

#[derive(Clone, Copy)]
enum StopCause {
    Timeout,
    Cancelled,
    Killed,
}

#[derive(Default)]
struct TerminalCompletion {
    exit: Option<CommandExit>,
    stop_cause: Option<StopCause>,
}

struct Shared {
    live_ids: Arc<Mutex<Vec<String>>>,
    peer: ClientPeer,
    session_id: String,
    timeout: Duration,
    resource_owner: ResourceOwner,
    deadline: Mutex<Option<tokio::time::Instant>>,
    start: Mutex<TerminalStart>,
    prepared: watch::Sender<Option<BoxedBackendResult<Option<PreparedShellJob>>>>,
    helper_cleanup: tokio::sync::Mutex<()>,
    kill_task: tokio::sync::Mutex<Option<watch::Receiver<Option<BoxedBackendResult<()>>>>>,
    remote: bool,
    capture: bool,
    job: Option<JobPaths>,
    helper: Option<Arc<dyn TerminalHelper>>,
    helper_job: Mutex<Option<HelperJobId>>,
    helper_lease: Mutex<Option<PathBuf>>,
    id: Mutex<Option<String>>,
    completion: Mutex<TerminalCompletion>,
    notify: Notify,
    op_cancel: CancellationToken,
    kill: CancellationToken,
    kill_sent: AtomicBool,
    kill_unconfirmed: AtomicBool,
    release_sent: AtomicBool,
    release_capacity_rejected: AtomicBool,
    gate: Mutex<TerminalGate>,
    gate_changed: watch::Sender<u64>,
    terminal_rpc_lock: Arc<tokio::sync::Mutex<()>>,
    release_task: tokio::sync::Mutex<Option<watch::Receiver<Option<BoxedBackendResult<()>>>>>,
    presentation: Mutex<Option<tools::TerminalPresentation>>,
    unconfirmed: AtomicBool,
}

#[derive(Default)]
struct TerminalGate {
    closing: bool,
    in_flight: usize,
    seq: u64,
}

struct InFlightGuard {
    shared: Arc<Shared>,
}

impl InFlightGuard {
    fn clone_guard(&self) -> Self {
        let mut gate = self.shared.gate.lock().expect("terminal gate");
        gate.in_flight = gate.in_flight.saturating_add(1);
        gate.seq = gate.seq.wrapping_add(1);
        self.shared.gate_changed.send_replace(gate.seq);
        Self {
            shared: Arc::clone(&self.shared),
        }
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut gate = self.shared.gate.lock().expect("terminal gate");
        gate.in_flight = gate.in_flight.saturating_sub(1);
        gate.seq = gate.seq.wrapping_add(1);
        self.shared.gate_changed.send_replace(gate.seq);
    }
}

#[derive(Default)]
struct TerminalStart {
    stopping: bool,
    creating: bool,
}

struct Inner {
    caps_peer: Option<ClientPeer>,
    session_id: String,
    session_slot: Option<Arc<Mutex<String>>>,
    permit: Option<Arc<SessionPermit>>,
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
                permit: caps.permit,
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
        if caps.remote_workspace {
            return match caps.helper {
                Some(helper) => Ok(Arc::new(crate::remote_helper::RemoteHelperBackend::new(
                    helper,
                    registry,
                    caps.permit,
                    caps.timeout,
                ))),
                None => Ok(Arc::new(UnavailableRemoteCommand)),
            };
        }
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
    // The registry must report the cleanup once, even if the handle has
    // already released the terminal and its presentation credit.
    pending: Mutex<Option<Arc<Shared>>>,
    client_cleanups: Arc<AtomicUsize>,
}

#[async_trait]
impl crate::resources::OwnedResource for Arc<TerminalResource> {
    async fn cleanup(&mut self) -> Result<(), ResourceCleanupError> {
        self.client_cleanups.fetch_add(1, Ordering::SeqCst);
        let Some(shared) = self.pending.lock().expect("terminal owner").clone() else {
            return Ok(());
        };
        shared.close_admission();
        let creating = {
            let mut start = shared.start.lock().expect("terminal start");
            start.stopping = true;
            start.creating
        };
        match shared.wait_prepared().await {
            Ok(_) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    BackendErrorKind::Denied | BackendErrorKind::Unsupported
                ) && !creating =>
            {
                return Ok(())
            }
            Err(_) => {
                return Err(ResourceCleanupError::unconfirmed(
                    "terminal helper preparation was not confirmed",
                ))
            }
        }
        if creating {
            if let Err(error) = shared.finish_remote().await {
                // Local lease cleanup remains possible after a lost client RPC.
                // A remote helper job, however, stays owned until its client
                // terminal has actually settled. Capacity rejections and
                // unsettled in-flight operations also retain the local lease.
                if shared.helper.is_none()
                    && !shared.release_capacity_rejected.load(Ordering::SeqCst)
                    && !shared.has_unsettled_in_flight()
                {
                    shared.remove_local_lease();
                }
                if shared.release_capacity_rejected.load(Ordering::SeqCst)
                    || shared.unconfirmed.load(Ordering::SeqCst)
                    || shared.kill_unconfirmed.load(Ordering::SeqCst)
                    || shared.id.lock().expect("id").is_none()
                    || shared.has_unsettled_in_flight()
                {
                    return Err(ResourceCleanupError::unconfirmed(
                        "terminal cleanup was not confirmed",
                    ));
                }
                return Err(ResourceCleanupError::new(ResourceId::raw_zero(), error));
            }
        }
        shared.release_helper_job().await.map_err(|_| {
            ResourceCleanupError::unconfirmed("terminal helper cleanup was not confirmed")
        })?;
        shared.remove_local_lease();
        if shared.unconfirmed.load(Ordering::SeqCst) {
            return Err(ResourceCleanupError::unconfirmed(
                "terminal cleanup was not confirmed",
            ));
        }
        Ok(())
    }
}

struct UnavailableRemoteCommand;

#[async_trait]
impl CommandBackend for UnavailableRemoteCommand {
    async fn spawn(
        &self,
        spec: CommandSpec,
        _cancel: CancellationToken,
    ) -> BackendResult<Arc<dyn CommandHandle>> {
        ensure_command_sandbox(&spec, false)?;
        Err(BackendError::unsupported(
            "remote workspace has no remote command execution channel",
        ))
    }
}

struct ClientHandle {
    shared: Arc<Shared>,
    resource: Arc<TerminalResource>,
}

#[async_trait]
impl CommandBackend for ClientTerminalBackend {
    fn accepts_shell_wrapper(&self) -> bool {
        false
    }

    fn shell_capability(&self) -> BackendShell {
        BackendShell::Unknown
    }

    fn readonly_env_policy(&self) -> ReadonlyEnvPolicy {
        ReadonlyEnvPolicy::Untrusted
    }

    fn checks_shell_dispatch_at_start(&self) -> bool {
        true
    }

    async fn spawn(
        &self,
        mut spec: CommandSpec,
        cancel: CancellationToken,
    ) -> BackendResult<Arc<dyn CommandHandle>> {
        // Client terminal capability and ACP confirmation are not a sandbox.
        ensure_command_sandbox(&spec, false)?;
        let session_id = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(BackendError::cancelled()),
            result = self.session_id(&spec) => result?,
        };
        let peer = self
            .inner
            .caps_peer
            .clone()
            .ok_or_else(|| BackendError::denied("client terminal peer is not bound"))?;
        let job = if self.inner.helper.is_some() {
            None
        } else {
            match &self.inner.placement {
                Placement::Shared(root) => Some(
                    prepare_job(root, &spec)
                        .map_err(|error| BackendError::io(error.to_string()))?,
                ),
                Placement::Remote => None,
            }
        };
        let helper_lease = self.inner.helper_lease.lock().expect("lease").clone();
        let resource_session = self
            .inner
            .permit
            .as_ref()
            .map(|permit| permit.id())
            .filter(|id| bound_session(id).is_some())
            .unwrap_or_else(|| spec.owner.session_id.clone());
        let resource_owner = ResourceOwner::new(peer.connection_id(), resource_session);
        let (prepared, _) = watch::channel(None);
        let (gate_changed, _) = watch::channel(0);
        let shared = Arc::new(Shared {
            live_ids: Arc::clone(&self.inner.live_ids),
            peer: peer.clone(),
            session_id: session_id.clone(),
            timeout: self.inner.timeout,
            resource_owner: resource_owner.clone(),
            deadline: Mutex::new(None),
            start: Mutex::new(TerminalStart::default()),
            prepared,
            helper_cleanup: tokio::sync::Mutex::new(()),
            kill_task: tokio::sync::Mutex::new(None),
            remote: matches!(self.inner.placement, Placement::Remote),
            capture: spec.capture_shell_state
                && (self.inner.helper.is_some()
                    || !matches!(self.inner.placement, Placement::Remote)),
            job,
            helper: self.inner.helper.clone(),
            helper_job: Mutex::new(None),
            helper_lease: Mutex::new(helper_lease),
            id: Mutex::new(None),
            completion: Mutex::new(TerminalCompletion::default()),
            notify: Notify::new(),
            op_cancel: cancel.clone(),
            kill: CancellationToken::new(),
            kill_sent: AtomicBool::new(false),
            kill_unconfirmed: AtomicBool::new(false),
            release_sent: AtomicBool::new(false),
            release_capacity_rejected: AtomicBool::new(false),
            gate: Mutex::new(TerminalGate::default()),
            gate_changed,
            terminal_rpc_lock: Arc::new(tokio::sync::Mutex::new(())),
            release_task: tokio::sync::Mutex::new(None),
            presentation: Mutex::new(None),
            unconfirmed: AtomicBool::new(false),
        });
        let resource = Arc::new(TerminalResource {
            pending: Mutex::new(Some(Arc::clone(&shared))),
            client_cleanups: Arc::clone(&self.inner.client_cleanups),
        });
        let register = || {
            self.inner
                .registry
                .register(resource_owner.clone(), Box::new(Arc::clone(&resource)))
        };
        let lease = match &self.inner.permit {
            Some(permit) => permit
                .while_live(register)
                .ok_or_else(BackendError::cancelled)?,
            None => register(),
        }
        .map_err(|error| BackendError::io(error.to_string()))?;
        if let Some(helper) = shared.helper.clone() {
            let worker = Arc::clone(&shared);
            let mut helper_spec = spec.clone();
            helper_spec.shell_dispatch_check = None;
            tokio::spawn(async move {
                let result = helper
                    .prepare(helper_spec)
                    .await
                    .map(Some)
                    .map_err(Box::new);
                if let Ok(Some(job)) = &result {
                    *worker.helper_job.lock().expect("helper job") = Some(job.job.clone());
                }
                worker.prepared.send_replace(Some(result));
            });
        } else {
            shared.prepared.send_replace(Some(Ok(None)));
        }
        let prepared = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(BackendError::cancelled()),
            result = tokio::time::timeout(self.inner.timeout, shared.wait_prepared()) => {
                result.map_err(|_| BackendError::io("terminal helper preparation timed out"))?
            }
        }?;
        let (command, args) = if let Some(prepared) = &prepared {
            (prepared.program.clone(), prepared.args.clone())
        } else if let Some(job) = &shared.job {
            (
                "/bin/bash".to_string(),
                vec![job.script.display().to_string()],
            )
        } else {
            (
                "/bin/bash".to_string(),
                vec!["-c".to_string(), spec.command.clone()],
            )
        };
        let pending = self.inner.terminals.reserve(resource_owner.clone());
        let params = serde_json::to_value(terminal_request(&session_id, &command, &args, &spec))
            .map_err(|error| BackendError::io(error.to_string()))?;
        let dispatch_error = |error: crate::gateway::PeerDispatchError| {
            terminal_rpc_error(ClientMethod::CreateTerminal, &error.into_protocol())
        };
        let request = peer
            .prepare_terminal_create(
                params,
                shared.resource_owner.clone(),
                CancellationToken::new(),
            )
            .map_err(dispatch_error)?;
        let commit = || -> BoxedBackendResult<_> {
            let mut start = shared.start.lock().expect("terminal start");
            if start.stopping || cancel.is_cancelled() {
                return Err(Box::new(BackendError::cancelled()));
            }
            spec.check_shell_dispatch()?;
            let reply = request.enqueue().map_err(dispatch_error)?;
            *shared.deadline.lock().expect("terminal deadline") = if spec.deadline == Duration::MAX
            {
                None
            } else {
                Some(tokio::time::Instant::now() + spec.deadline)
            };
            start.creating = true;
            self.inner.leases.lock().expect("leases").push(lease);
            self.inner
                .sessions
                .lock()
                .expect("sessions")
                .push(spec.owner.session_id.clone());
            self.inner.creates.fetch_add(1, Ordering::SeqCst);
            Ok(reply)
        };
        let reply = match &self.inner.permit {
            Some(permit) => permit
                .while_live(commit)
                .ok_or_else(BackendError::cancelled)?,
            None => commit(),
        }?;
        let handle = Arc::new(ClientHandle { shared, resource });
        let owner = Arc::clone(&handle);
        let (created, response) = oneshot::channel();
        tokio::spawn(async move {
            let result = reply.await.map_err(PeerDispatchError::into_protocol);
            if let Err(error) = owner.adopt_create(pending, result) {
                let _ = created.send(Err(error));
                return;
            }
            // Sending a reply is not proof that the caller took the handle.
            // The waiter may time out, cancel, or be aborted after we send it.
            let (accept, accepted) = oneshot::channel();
            let _ = created.send(Ok(accept));
            if accepted.await.is_err() {
                owner.shared.close_admission();
                let _ = owner.shared.send_kill().await;
                let _ = owner.release().await;
            }
        });
        tokio::select! {
            biased;
            result = response => {
                let accept = result.map_err(|_| {
                    handle.shared.unconfirmed.store(true, Ordering::SeqCst);
                    BackendError::io("terminal create reply was dropped")
                })?.map_err(BackendError::from)?;
                let _ = accept.send(());
                Ok(handle as Arc<dyn CommandHandle>)
            }
            _ = cancel.cancelled() => Err(BackendError::cancelled()),
            _ = tokio::time::sleep(self.inner.timeout) => Err(BackendError::io("terminal create timed out")),
        }
    }
}

impl ClientTerminalBackend {
    async fn session_id(&self, spec: &CommandSpec) -> BoxedBackendResult<String> {
        if let Some(permit) = &self.inner.permit {
            let root = bound_session(&permit.id())
                .ok_or_else(|| BackendError::denied("client session id is not bound"))?;
            if spec.owner.session_id == root {
                return Ok(root);
            }
            let projection = permit
                .subagents
                .lock()
                .expect("subagents")
                .clone()
                .ok_or_else(|| BackendError::denied("child session is not bound"))?;
            return projection
                .execution_session(&spec.owner)
                .await
                .map_err(|_| Box::new(BackendError::denied("child session is not available")));
        }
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
            .ok_or_else(|| Box::new(BackendError::denied("client session id is not bound")))
    }
}

impl ClientHandle {
    fn adopt_create(
        &self,
        pending: PendingTerminal,
        result: AcpResult<serde_json::Value>,
    ) -> BoxedBackendResult<()> {
        let value = result.map_err(|error| {
            if missing_receipt(&error) {
                self.shared.unconfirmed.store(true, Ordering::SeqCst);
            }
            terminal_rpc_error(ClientMethod::CreateTerminal, &error)
        })?;
        let id = terminal_id_of(&value)
            .ok_or_else(|| BackendError::io("terminal create response has no id"))?;
        // A late response must claim its own ID before it can kill or release it.
        let transferred = pending
            .transfer(id)
            .map_err(|_| BackendError::io("terminal id was already transferred"))?;
        self.shared.remember_id(transferred.id);
        Ok(())
    }
}

#[async_trait]
impl CommandHandle for ClientHandle {
    fn output_monitoring(&self) -> tools::OutputMonitoring {
        tools::OutputMonitoring::Snapshot
    }

    fn terminal_label(&self) -> Option<String> {
        #[cfg(all(test, feature = "test-local-accepted"))]
        if let Some(probe) = TEST_ANNOUNCE_PROBE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
        {
            if self.shared.session_id == probe.session {
                let identity = Arc::as_ptr(&self.shared) as usize;
                probe.labels += 1;
                if probe.identity == 0 {
                    probe.identity = identity;
                } else if probe.identity != identity {
                    probe.conflict = true;
                }
            }
        }
        self.shared.id.lock().expect("id").clone()
    }

    async fn output(&self, cursor: Option<OutputCursor>) -> BackendResult<CommandOutput> {
        let guard = self
            .shared
            .try_admit_in_flight()
            .ok_or_else(|| BackendError::io("terminal is closing"))?;
        if let Some(output) = self.shared.helper_output(cursor, &guard).await? {
            return Ok(output);
        }
        if let Some(job) = &self.shared.job {
            return Ok(output_from_logs(job, cursor));
        }
        let params = output_params(&self.shared).map_err(BackendError::io)?;
        let value = self
            .shared
            .owned_rpc(ClientMethod::TerminalOutput, params, &guard)
            .await?;
        let response: v1::TerminalOutputResponse = serde_json::from_value(value)
            .map_err(|_| BackendError::io("terminal output response is invalid"))?;
        let _ = cursor;
        Ok(authoritative_output(response))
    }

    async fn wait(&self) -> BackendResult<CommandExit> {
        if let Some(exit) = self
            .shared
            .completion
            .lock()
            .expect("terminal completion")
            .exit
            .clone()
        {
            return Ok(exit);
        }
        let guard = self
            .shared
            .try_admit_in_flight()
            .ok_or_else(|| BackendError::io("terminal is closing"))?;
        let deadline = *self.shared.deadline.lock().expect("terminal deadline");
        let params = id_params(&self.shared).map_err(BackendError::io)?;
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
            result = self.shared.owned_rpc_unbounded(ClientMethod::WaitForTerminalExit, params, &guard) => {
                WaitStop::Rpc(result)
            }
        };
        let mut exit = match outcome {
            stop @ (WaitStop::Timeout | WaitStop::Cancelled | WaitStop::Killed) => {
                let cause = match stop {
                    WaitStop::Timeout => StopCause::Timeout,
                    WaitStop::Cancelled => StopCause::Cancelled,
                    WaitStop::Killed => StopCause::Killed,
                    WaitStop::Rpc(_) => unreachable!(),
                };
                if let Some(exit) = self.shared.start_stop(cause) {
                    return Ok(exit);
                }
                self.shared.stop_and_confirm_exit(&guard).await?
            }
            WaitStop::Rpc(result) => {
                exit_from_response(&self.shared, result?).map_err(BackendError::io)?
            }
        };
        if let Some(shell) = self.shared.helper_shell(&guard).await? {
            exit.shell = Some(shell);
        }
        {
            let mut completion = self.shared.completion.lock().expect("terminal completion");
            if let Some(existing) = &completion.exit {
                return Ok(existing.clone());
            }
            match completion.stop_cause {
                Some(StopCause::Timeout) => exit.timed_out = true,
                Some(StopCause::Cancelled | StopCause::Killed) => exit.cancelled = true,
                None => {}
            }
            completion.exit = Some(exit.clone());
        }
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

    fn announce_terminal(
        &self,
        observer: &dyn tools::TerminalObserver,
    ) -> Result<(), Box<BackendError>> {
        // The callback can publish the reference before it returns the receipt.
        let _admission = self
            .shared
            .try_admit_in_flight()
            .ok_or_else(|| BackendError::io("terminal is closing"))?;
        if let Some(id) = self.terminal_label() {
            self.attach_presentation(observer.created(&id)?);
        }
        Ok(())
    }

    fn attach_presentation(&self, receipt: tools::TerminalPresentation) {
        *self.shared.presentation.lock().expect("presentation") = Some(receipt);
    }

    async fn release(&self) -> BackendResult<()> {
        self.shared.close_admission();
        self.shared.send_release().await?;
        self.shared.release_helper_job().await?;
        self.shared.remove_local_lease();
        self.resource.pending.lock().expect("terminal owner").take();
        Ok(())
    }
}

enum WaitStop {
    Timeout,
    Cancelled,
    Killed,
    Rpc(BoxedBackendResult<serde_json::Value>),
}

impl Shared {
    fn start_stop(&self, cause: StopCause) -> Option<CommandExit> {
        let mut completion = self.completion.lock().expect("terminal completion");
        if let Some(exit) = &completion.exit {
            return Some(exit.clone());
        }
        completion.stop_cause.get_or_insert(cause);
        None
    }

    fn try_admit_in_flight(self: &Arc<Self>) -> Option<InFlightGuard> {
        let mut gate = self.gate.lock().expect("terminal gate");
        if gate.closing {
            return None;
        }
        gate.in_flight = gate.in_flight.saturating_add(1);
        gate.seq = gate.seq.wrapping_add(1);
        self.gate_changed.send_replace(gate.seq);
        Some(InFlightGuard {
            shared: Arc::clone(self),
        })
    }

    fn close_admission(&self) {
        let mut gate = self.gate.lock().expect("terminal gate");
        if !gate.closing {
            gate.closing = true;
            gate.seq = gate.seq.wrapping_add(1);
            self.gate_changed.send_replace(gate.seq);
        }
    }

    fn has_unsettled_in_flight(&self) -> bool {
        self.gate.lock().expect("terminal gate").in_flight > 0
    }

    async fn stop_and_confirm_exit(
        self: &Arc<Self>,
        guard: &InFlightGuard,
    ) -> BoxedBackendResult<CommandExit> {
        self.send_kill().await?;
        let params = id_params(self).map_err(terminal_io_error)?;
        let response = self
            .owned_rpc(ClientMethod::WaitForTerminalExit, params, guard)
            .await?;
        exit_from_response(self, response).map_err(terminal_io_error)
    }

    fn remember_id(&self, id: String) {
        self.live_ids.lock().expect("ids").push(id.clone());
        *self.id.lock().expect("id") = Some(id);
    }

    async fn finish_remote(self: &Arc<Self>) -> Result<(), String> {
        if self.release_sent.load(Ordering::SeqCst) {
            // send_release waits for an in-flight response and does not invent
            // confirmation after a lost or failed release.
            return self.send_release().await.map_err(|error| error.to_string());
        }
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
        self: &Arc<Self>,
        cursor: Option<OutputCursor>,
        guard: &InFlightGuard,
    ) -> BoxedBackendResult<Option<CommandOutput>> {
        let Some(helper) = self.helper.clone() else {
            return Ok(None);
        };
        let Some(job) = self.helper_job.lock().expect("job").clone() else {
            return Ok(None);
        };
        let requested = cursor.unwrap_or(OutputCursor {
            stdout: 0,
            stderr: 0,
        });
        let task_guard = guard.clone_guard();
        let (tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let _guard = task_guard;
            let result = helper.output(&job, requested).await;
            let _ = tx.send(result);
        });
        let got = rx
            .await
            .map_err(|_| terminal_io_error("terminal helper output stopped"))??;
        output_from_helper(got, cursor)
            .map(Some)
            .map_err(terminal_io_error)
    }

    async fn helper_shell(
        self: &Arc<Self>,
        guard: &InFlightGuard,
    ) -> BoxedBackendResult<Option<ShellStateSnapshot>> {
        if !self.capture {
            return Ok(None);
        }
        let Some(helper) = self.helper.clone() else {
            return Ok(None);
        };
        let Some(job) = self.helper_job.lock().expect("job").clone() else {
            return Ok(None);
        };
        let task_guard = guard.clone_guard();
        let (tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let _guard = task_guard;
            let result = helper.state(&job).await.map(Some);
            let _ = tx.send(result);
        });
        rx.await
            .map_err(|_| terminal_io_error("terminal helper state stopped"))?
            .map_err(Box::new)
    }

    async fn wait_prepared(&self) -> BoxedBackendResult<Option<PreparedShellJob>> {
        let mut receiver = self.prepared.subscribe();
        loop {
            if let Some(result) = receiver.borrow_and_update().clone() {
                return result;
            }
            if receiver.changed().await.is_err() {
                return Err(terminal_io_error("terminal helper preparation stopped"));
            }
        }
    }

    async fn release_helper_job(&self) -> BoxedBackendResult<()> {
        // Bound both the lock wait and the helper RPCs. A timeout does not
        // establish that the remote job was released, so leave it registered
        // for a later idempotent cleanup attempt.
        tokio::time::timeout(self.timeout, async {
            let _guard = self.helper_cleanup.lock().await;
            let Some(helper) = &self.helper else {
                return Ok(());
            };
            let Some(job) = self.helper_job.lock().expect("job").clone() else {
                return Ok(());
            };
            let _ = helper.kill(&job).await;
            helper.release(&job).await?;
            self.helper_job.lock().expect("job").take();
            Ok(())
        })
        .await
        .map_err(|_| terminal_io_error("terminal helper cleanup timed out"))?
    }

    async fn send_kill(self: &Arc<Self>) -> BoxedBackendResult<()> {
        tokio::time::timeout(self.timeout, self.wait_kill_receipt())
            .await
            .map_err(|_| terminal_io_error("terminal kill timed out"))?
    }

    async fn wait_kill_receipt(self: &Arc<Self>) -> BoxedBackendResult<()> {
        let mut receiver = {
            let mut task = self.kill_task.lock().await;
            if let Some(pending) = task.as_ref().filter(|receiver| receiver.borrow().is_none()) {
                pending.clone()
            } else {
                if self.kill_sent.load(Ordering::SeqCst) {
                    return Ok(());
                }
                // Claim the RPC order before starting the independent owner. A
                // dropped caller cannot cancel an already issued kill or let a
                // release overtake its physical response.
                let rpc = self.terminal_rpc_lock.clone().lock_owned().await;
                if self.kill_sent.load(Ordering::SeqCst) {
                    return Ok(());
                }
                let (sender, receiver) = watch::channel(None);
                *task = Some(receiver.clone());
                let shared = Arc::clone(self);
                tokio::spawn(async move {
                    let _rpc = rpc;
                    let result = shared.kill_under_lock().await;
                    sender.send_replace(Some(result));
                });
                receiver
            }
        };
        loop {
            if let Some(result) = receiver.borrow_and_update().clone() {
                return result;
            }
            if receiver.changed().await.is_err() {
                self.kill_unconfirmed.store(true, Ordering::SeqCst);
                return Err(terminal_io_error("terminal kill owner stopped"));
            }
        }
    }

    async fn kill_under_lock(&self) -> BoxedBackendResult<()> {
        if self.id.lock().expect("id").is_none() {
            return Err(terminal_io_error("terminal kill was not confirmed"));
        }
        if self.release_sent.load(Ordering::SeqCst) {
            return if self.unconfirmed.load(Ordering::SeqCst) {
                Err(terminal_io_error("terminal release was not confirmed"))
            } else {
                Ok(())
            };
        }
        if self.kill_sent.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.kill_unconfirmed.store(true, Ordering::SeqCst);
        let params = id_params(self).map_err(terminal_io_error)?;
        let cancel = CancellationToken::new();
        match self
            .peer
            .request_for_owned_terminal(
                ClientMethod::KillTerminal,
                params,
                self.resource_owner.clone(),
                cancel,
            )
            .await
        {
            Ok(_) => {
                self.kill_sent.store(true, Ordering::SeqCst);
                self.kill_unconfirmed.store(false, Ordering::SeqCst);
                Ok(())
            }
            Err(PeerDispatchError::PossiblySent(error)) => {
                if missing_receipt(&error) {
                    self.unconfirmed.store(true, Ordering::SeqCst);
                }
                self.kill_unconfirmed.store(true, Ordering::SeqCst);
                Err(terminal_rpc_error(ClientMethod::KillTerminal, &error))
            }
            Err(PeerDispatchError::BeforeSend(error))
            | Err(PeerDispatchError::ReverseRpcCapacity(error)) => {
                self.kill_unconfirmed.store(true, Ordering::SeqCst);
                Err(terminal_rpc_error(ClientMethod::KillTerminal, &error))
            }
        }
    }

    async fn send_release(self: &Arc<Self>) -> BoxedBackendResult<()> {
        tokio::time::timeout(self.timeout, self.wait_release_receipt())
            .await
            .map_err(|_| terminal_io_error("terminal release timed out"))?
    }

    async fn wait_release_receipt(self: &Arc<Self>) -> BoxedBackendResult<()> {
        let mut receiver = {
            let mut task = self.release_task.lock().await;
            if let Some(pending) = task.as_ref().filter(|receiver| receiver.borrow().is_none()) {
                pending.clone()
            } else {
                if self.release_sent.load(Ordering::SeqCst) {
                    return if self.unconfirmed.load(Ordering::SeqCst) {
                        Err(terminal_io_error("terminal release was not confirmed"))
                    } else {
                        Ok(())
                    };
                }
                let (sender, receiver) = watch::channel(None);
                *task = Some(receiver.clone());
                let shared = Arc::clone(self);
                tokio::spawn(async move {
                    let result = shared.release_under_owner().await;
                    sender.send_replace(Some(result));
                });
                receiver
            }
        };
        loop {
            if let Some(result) = receiver.borrow_and_update().clone() {
                return result;
            }
            if receiver.changed().await.is_err() {
                self.unconfirmed.store(true, Ordering::SeqCst);
                return Err(terminal_io_error("terminal release owner stopped"));
            }
        }
    }

    async fn release_under_owner(&self) -> BoxedBackendResult<()> {
        if self.id.lock().expect("id").is_none() {
            return Err(terminal_io_error("terminal release was not confirmed"));
        }
        if let Some(presentation) = self.presentation.lock().expect("presentation").as_ref() {
            presentation.close_admission();
        }
        // Release callers have closed operation admission. Drain any observer
        // still publishing its reference before accepting an empty snapshot.
        self.wait_for_admitted_operations().await?;
        let presentation = self.presentation.lock().expect("presentation").clone();
        #[cfg(all(test, feature = "test-local-accepted"))]
        if let Some(probe) = TEST_ANNOUNCE_PROBE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
        {
            if self.session_id == probe.session {
                probe.releases += 1;
                let same = probe.identity != 0 && probe.identity == self as *const Self as usize;
                if !same {
                    probe.conflict = true;
                }
                probe.snapshot = if !same {
                    3
                } else if presentation.is_none() {
                    1
                } else {
                    2
                };
            }
        }
        if let Some(presentation) = presentation {
            // Close before selecting: an already terminated transport can win
            // without polling the receipt waiter at all.
            presentation.close_admission();
            #[cfg(all(test, feature = "test-local-accepted"))]
            if let Some(probe) = TEST_ANNOUNCE_PROBE
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .filter(|probe| self.session_id == probe.session)
            {
                probe.waiting_for_presentation.notify_one();
            }
            let settled = tokio::select! {
                status = presentation.close_and_settled() => status,
                _ = self.peer.wait_transport_termination() => None,
            };
            if settled.is_none() {
                // A dropped source receipt can still have an admitted frame.
                // Keep the terminal and helper until the transport actually
                // ends; a close timeout must not pretend the reference vanished.
                self.peer.wait_transport_termination().await;
                self.unconfirmed.store(true, Ordering::SeqCst);
                return Err(terminal_io_error(
                    "terminal reference write was not confirmed",
                ));
            }
        }
        if self.unconfirmed.load(Ordering::SeqCst) {
            return Err(terminal_io_error("terminal operations were not confirmed"));
        }
        // Waiting for the visible reference must not block cancellation. Only
        // serialize the actual RPC after that wait, so an in-flight kill is
        // confirmed before a release can make the terminal ID unavailable.
        let _rpc = self.terminal_rpc_lock.lock().await;
        if self.kill_unconfirmed.load(Ordering::SeqCst) {
            return Err(terminal_io_error("terminal kill was not confirmed"));
        }
        if self.unconfirmed.load(Ordering::SeqCst) {
            return Err(terminal_io_error("terminal release was not confirmed"));
        }
        if self.release_sent.swap(true, Ordering::SeqCst) {
            return if self.unconfirmed.load(Ordering::SeqCst) {
                Err(terminal_io_error("terminal release was not confirmed"))
            } else {
                Ok(())
            };
        }
        self.release_capacity_rejected
            .store(false, Ordering::SeqCst);
        let params = match id_params(self) {
            Ok(params) => params,
            Err(error) => {
                self.unconfirmed.store(true, Ordering::SeqCst);
                return Err(terminal_io_error(error));
            }
        };
        let cancel = CancellationToken::new();
        match self
            .peer
            .request_for_owned_terminal(
                ClientMethod::ReleaseTerminal,
                params,
                self.resource_owner.clone(),
                cancel,
            )
            .await
        {
            Ok(_) => Ok(()),
            Err(PeerDispatchError::ReverseRpcCapacity(error)) => {
                self.release_sent.store(false, Ordering::SeqCst);
                self.release_capacity_rejected.store(true, Ordering::SeqCst);
                Err(terminal_rpc_error(ClientMethod::ReleaseTerminal, &error))
            }
            Err(PeerDispatchError::BeforeSend(error))
            | Err(PeerDispatchError::PossiblySent(error)) => {
                self.unconfirmed.store(true, Ordering::SeqCst);
                Err(terminal_rpc_error(ClientMethod::ReleaseTerminal, &error))
            }
        }
    }

    async fn wait_for_admitted_operations(&self) -> BoxedBackendResult<()> {
        let mut gate_rx = self.gate_changed.subscribe();
        loop {
            let _ = gate_rx.borrow_and_update();
            if !self.has_unsettled_in_flight() {
                return Ok(());
            }
            #[cfg(all(test, feature = "test-local-accepted"))]
            if let Some(probe) = TEST_ANNOUNCE_PROBE
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .filter(|probe| self.session_id == probe.session)
            {
                probe.waiting_for_operations.notify_one();
            }
            tokio::select! {
                biased;
                changed = gate_rx.changed() => {
                    if changed.is_err() {
                        self.unconfirmed.store(true, Ordering::SeqCst);
                        return Err(terminal_io_error("terminal operations did not settle"));
                    }
                }
                _ = self.peer.wait_transport_termination() => {
                    if self.has_unsettled_in_flight() {
                        self.unconfirmed.store(true, Ordering::SeqCst);
                        return Err(terminal_io_error(
                            "terminal operations did not settle before transport termination",
                        ));
                    }
                    return Ok(());
                }
            }
        }
    }

    fn remove_local_lease(&self) {
        if let Some(path) = self.helper_lease.lock().expect("lease").take() {
            let _ = std::fs::remove_dir_all(&path);
        }
        if let Some(job) = &self.job {
            let dir = job.dir.lock().expect("terminal job").take();
            drop(dir);
        }
    }

    async fn owned_rpc(
        self: &Arc<Self>,
        method: ClientMethod,
        params: serde_json::Value,
        guard: &InFlightGuard,
    ) -> BoxedBackendResult<serde_json::Value> {
        tokio::time::timeout(
            self.timeout,
            self.owned_rpc_unbounded(method, params, guard),
        )
        .await
        .map_err(|_| terminal_io_error("terminal rpc timed out"))?
    }

    async fn owned_rpc_unbounded(
        self: &Arc<Self>,
        method: ClientMethod,
        params: serde_json::Value,
        guard: &InFlightGuard,
    ) -> BoxedBackendResult<serde_json::Value> {
        let shared = Arc::clone(self);
        let task_guard = guard.clone_guard();
        let (tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let _guard = task_guard;
            let cancel = CancellationToken::new();
            let result = match shared
                .peer
                .request_for_owned_terminal(method, params, shared.resource_owner.clone(), cancel)
                .await
            {
                Ok(value) => Ok(value),
                Err(PeerDispatchError::PossiblySent(error)) => {
                    if missing_receipt(&error) {
                        shared.unconfirmed.store(true, Ordering::SeqCst);
                    }
                    Err(terminal_rpc_error(method, &error))
                }
                Err(PeerDispatchError::BeforeSend(error))
                | Err(PeerDispatchError::ReverseRpcCapacity(error)) => {
                    Err(terminal_rpc_error(method, &error))
                }
            };
            let _ = tx.send(result);
        });
        match rx.await {
            Ok(result) => result,
            Err(_) => {
                self.unconfirmed.store(true, Ordering::SeqCst);
                Err(terminal_io_error("terminal rpc reply was dropped"))
            }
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

fn id_params(shared: &Shared) -> Result<serde_json::Value, String> {
    let id = shared
        .id
        .lock()
        .expect("id")
        .clone()
        .ok_or_else(|| "terminal id is missing".to_string())?;
    Ok(serde_json::json!({
        "sessionId": shared.session_id,
        "terminalId": id,
    }))
}

fn output_params(shared: &Shared) -> Result<serde_json::Value, String> {
    id_params(shared)
}

fn terminal_id_of(value: &serde_json::Value) -> Option<String> {
    value
        .get("terminalId")
        .and_then(|id| id.as_str())
        .map(str::to_string)
}

fn terminal_io_error(message: impl Into<String>) -> Box<BackendError> {
    Box::new(BackendError::io(message))
}

// Client-supplied error text and data are untrusted and can contain secrets.
// Keep the method and numeric code for diagnosis without exposing that payload.
fn terminal_rpc_error(method: ClientMethod, error: &ProtocolError) -> Box<BackendError> {
    terminal_io_error(format!(
        "{} failed (JSON-RPC code {})",
        method.as_str(),
        error.code
    ))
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

fn exit_from_response(shared: &Shared, value: serde_json::Value) -> Result<CommandExit, String> {
    let response: v1::WaitForTerminalExitResponse = serde_json::from_value(value)
        .map_err(|_| "terminal wait response is invalid".to_string())?;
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

fn authoritative_output(response: v1::TerminalOutputResponse) -> CommandOutput {
    let stdout = response.output.into_bytes();
    let projected = project_stream(&stdout, STREAM_BUDGET, !response.truncated);
    CommandOutput {
        stdout: projected.head,
        stderr: Vec::new(),
        stdout_tail: projected.tail,
        stderr_tail: Vec::new(),
        stdout_total: stdout.len(),
        stderr_total: 0,
        budget: STREAM_BUDGET,
        truncated: projected.truncated || response.truncated,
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
    let stdout = std::fs::read(&job.stdout);
    let stderr = std::fs::read(&job.stderr);
    let complete = stdout.is_ok() && stderr.is_ok();
    let stdout = stdout.unwrap_or_default();
    let stderr = stderr.unwrap_or_default();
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
    let out = project_stream(&stdout, STREAM_BUDGET, complete);
    let err = project_stream(&stderr, STREAM_BUDGET, complete);
    CommandOutput {
        stdout: out.head,
        stderr: err.head,
        stdout_tail: out.tail,
        stderr_tail: err.tail,
        stdout_total: stdout.len(),
        stderr_total: stderr.len(),
        budget: STREAM_BUDGET,
        truncated: !complete || out.truncated || err.truncated,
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

fn project_stream(bytes: &[u8], budget: usize, absolute: bool) -> Projected {
    // Offsets into a rolling client buffer are not original stream offsets.
    if bytes.len() <= budget {
        let head_span = (absolute && !bytes.is_empty()).then_some(ByteSpan {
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
        head_span: absolute.then_some(ByteSpan {
            start: 0,
            end: keep as u64,
        }),
        tail_span: absolute.then_some(ByteSpan {
            start: tail_start as u64,
            end: bytes.len() as u64,
        }),
        gap: absolute.then_some(ByteSpan {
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

fn prepare_job(root: &Path, spec: &CommandSpec) -> std::io::Result<JobPaths> {
    let dir = if root.starts_with(&spec.cwd) {
        private_job_dir(&std::env::temp_dir())?
    } else {
        private_job_dir(root)?
    };
    let job = JobPaths {
        script: dir.path().join("script.sh"),
        stdout: dir.path().join("stdout.log"),
        stderr: dir.path().join("stderr.log"),
        state: dir.path().join("state"),
        dir: Mutex::new(Some(dir)),
    };
    let body = shared_script(spec, &job);
    write_private(&job.script, body.as_bytes())?;
    write_private(&job.stdout, b"")?;
    write_private(&job.stderr, b"")?;
    write_private(&job.state, b"")?;
    Ok(job)
}

pub(crate) fn output_from_helper(
    got: HelperOutput,
    cursor: Option<OutputCursor>,
) -> Result<CommandOutput, String> {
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
        .ok_or_else(|| "helper snapshot unavailable".to_string())?;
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
) -> Result<(Projected, usize), String> {
    let total =
        usize::try_from(stream.total).map_err(|_| "helper snapshot too large".to_string())?;
    let truncated = total > STREAM_BUDGET;
    let expected = if truncated {
        (STREAM_BUDGET / 2, STREAM_BUDGET / 2)
    } else {
        (total, 0)
    };
    if (stream.head.len(), stream.tail.len()) != expected {
        return Err("invalid helper snapshot ranges".to_string());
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

fn private_job_dir(root: &Path) -> std::io::Result<tempfile::TempDir> {
    // Only create missing parents. The caller may share the root with
    // another process, so never chmod or remove an existing parent.
    let mut parent = std::fs::DirBuilder::new();
    let mut job = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        parent.mode(0o700);
        job.permissions(std::fs::Permissions::from_mode(0o700));
    }
    parent.recursive(true).create(root)?;
    job.prefix("tandrio-terminal-").tempdir_in(root)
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

#[cfg(test)]
mod helper_snapshot_fix_tests {
    use super::*;

    #[test]
    fn agent_terminal_retains_one_log_and_replays_each_original_chunk() {
        let mut display = TerminalDisplay::agent_owned("fixture");
        let empty = display.retained_bytes();
        let chunks: Vec<_> = (0..128).map(|n| vec![n as u8; 1 + n % 7]).collect();
        assert_eq!(display.append_private(&[]), None);
        for chunk in &chunks {
            assert_eq!(
                display.append_private(chunk).as_deref(),
                Some(chunk.as_slice())
            );
        }
        let replay = display.v2_replay();
        assert_eq!(replay.chunks, chunks);
        assert_eq!(replay.snapshot, chunks.concat());
        assert_eq!(display.cursor().stdout, replay.snapshot.len() as u64);

        let DisplayKind::Agent { log, .. } = &display.kind else {
            unreachable!("agent-owned terminal")
        };
        let boundary_bytes = chunks.len() * 2 * std::mem::size_of::<usize>();
        assert!(
            display.retained_bytes() <= empty + log.capacity() + boundary_bytes,
            "chunk boundaries should fit without retaining duplicate payloads"
        );
    }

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
        assert!(out.has_reliable_progress());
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

    #[tokio::test]
    async fn client_terminal_backend_reports_unknown_shell_and_untrusted_readonly_env() {
        let registry = ResourceRegistry::new(
            crate::transport::ConnectionId::fresh(),
            CancellationToken::new(),
        );
        let backend = ClientTerminalBackend::new(TerminalCaps::new(true), registry);
        assert_eq!(backend.shell_capability(), tools::BackendShell::Unknown);
        assert_eq!(
            backend.readonly_env_policy(),
            tools::ReadonlyEnvPolicy::Untrusted
        );
        let native = NativeCommandBackend::new();
        assert_eq!(
            native.readonly_env_policy(),
            tools::ReadonlyEnvPolicy::InheritsHostProcess
        );
    }

    #[test]
    fn bg_p1_local_projection_requires_both_logs_even_below_budget() {
        let dir = tempfile::tempdir().unwrap();
        let job = JobPaths {
            script: dir.path().join("script.sh"),
            stdout: dir.path().join("stdout"),
            stderr: dir.path().join("stderr"),
            state: dir.path().join("state"),
            dir: Mutex::new(Some(dir)),
        };
        std::fs::write(&job.stdout, b"ok").unwrap();
        assert!(!output_from_logs(&job, None).has_reliable_progress());
        std::fs::write(&job.stderr, b"").unwrap();
        assert!(output_from_logs(&job, None).has_reliable_progress());
        std::fs::write(&job.stdout, vec![b'x'; 20 * 1024]).unwrap();
        let snapshot = output_from_logs(&job, None);
        assert!(snapshot.truncated && snapshot.has_reliable_progress());
        assert_eq!(snapshot.stdout_total, 20 * 1024);
        assert_eq!(snapshot.stdout_tail.len(), STREAM_BUDGET / 2);
    }

    #[test]
    fn projected_snapshot_requires_exact_ranges_on_both_streams() {
        let mut out = authoritative_output(
            serde_json::from_value(serde_json::json!({
                "output": "x".repeat(STREAM_BUDGET + 8),
                "truncated": false
            }))
            .unwrap(),
        );
        out.stderr = b"ok".to_vec();
        out.stderr_total = 2;
        out.stderr_head_span = Some(ByteSpan { start: 0, end: 2 });
        assert!(out.has_reliable_progress());
        out.stderr_total += 1;
        assert!(!out.has_reliable_progress());
        out.stderr_total -= 1;
        out.view = OutputView::Chunk;
        assert!(!out.has_reliable_progress());
        out.view = OutputView::Snapshot;
        out.stdout_tail_span.as_mut().unwrap().end -= 1;
        assert!(!out.has_reliable_progress());
        out.stdout_tail_span.as_mut().unwrap().end += 1;
        out.stdout_gap.as_mut().unwrap().start += 1;
        assert!(!out.has_reliable_progress());
    }

    #[test]
    fn authoritative_output_preserves_remote_truncated_flag_when_combined() {
        for len in [5, STREAM_BUDGET, STREAM_BUDGET + 1] {
            let read = |truncated: bool| {
                authoritative_output(
                    serde_json::from_value(serde_json::json!({
                        "output": "x".repeat(len),
                        "truncated": truncated
                    }))
                    .unwrap(),
                )
            };
            let exact = read(false);
            assert_eq!(exact.truncated, len > STREAM_BUDGET);
            assert_eq!(exact.stdout_total, len);
            assert!(exact.has_reliable_progress());
            let lost = read(true);
            assert!(lost.truncated);
            assert!(!lost.has_reliable_progress());
            assert_eq!(lost.stdout_text(), exact.stdout_text());
            assert_eq!(lost.stdout_tail_span, None);
            assert_eq!(lost.stdout_gap, None);
        }
    }
}
