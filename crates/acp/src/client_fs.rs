//! Client editor files and the one backend chosen for a session.
//!
//! Read and write caps are independent. A sent write stays registered until the
//! client returns a receipt; cancel and timeout do not drop that call.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_client_protocol::schema::v1;
use async_trait::async_trait;
use mcp::{McpSource, McpWorkspaceBackend, McpWorkspaceBinding};
use serde_json::Value;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tools::{
    logical_workspace_path, path_within_roots, workspace_mutations, BackendError, BackendErrorKind,
    BackendOperationContext, BackendResult, DirectoryEntry, FileBackend, FileIntent,
    NativeFileBackend, PathIdentity, SessionPolicy, TextRevision, TextSnapshot, WriteGuarantee,
    WritePrecondition, WriteReceipt,
};

use crate::error::{AcpResult, ProtocolError};
use crate::gateway::ClientPeer;
use crate::session::SessionPermit;
use crate::transport::{ClientMethod, ResourceOwner};

type BoxedBackendResult<T> = Result<T, Box<BackendError>>;

const CLIENT_AUTHORITY: &str = "client";

/// Independent client filesystem caps. v2 never calls client fs methods.
#[derive(Clone)]
pub struct FsCaps {
    read: bool,
    write: bool,
    v2: bool,
    peer: Option<ClientPeer>,
    session_id: String,
    timeout: Duration,
    permit: Option<Arc<SessionPermit>>,
    session_slot: Option<Arc<Mutex<String>>>,
    client_roots: Vec<(PathBuf, bool)>,
}

impl FsCaps {
    pub fn new(read: bool, write: bool) -> Self {
        Self {
            read,
            write,
            v2: false,
            peer: None,
            session_id: String::new(),
            timeout: Duration::from_secs(30),
            permit: None,
            session_slot: None,
            client_roots: Vec::new(),
        }
    }

    pub fn v2(mut self) -> Self {
        self.v2 = true;
        self
    }

    pub fn with_peer(mut self, peer: ClientPeer, session_id: impl Into<String>) -> Self {
        self.session_id = session_id.into();
        self.peer = Some(peer);
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub(crate) fn with_permit(mut self, permit: Arc<SessionPermit>) -> Self {
        self.session_slot = Some(permit.id_slot());
        self.permit = Some(permit);
        self
    }

    pub(crate) fn with_client_roots(mut self, roots: Vec<(PathBuf, bool)>) -> Self {
        self.client_roots = roots;
        self
    }

    fn has_session(&self) -> bool {
        self.permit.is_some() || bound_session(&self.session_id).is_some()
    }
}

#[derive(Clone)]
enum ClientAdmissionIdentity {
    Path(PathBuf),
    LocalFile(tools::LocalFilePin),
}

impl ClientAdmissionIdentity {
    fn is_quarantined(&self, authority: &tools::BackendAuthorityId) -> bool {
        match self {
            Self::Path(path) => workspace_mutations().is_quarantined(authority, path),
            Self::LocalFile(pin) => workspace_mutations().is_local_file_quarantined(
                authority,
                pin.device(),
                pin.inode(),
            ),
        }
    }

    fn try_begin(
        &self,
        authority: &tools::BackendAuthorityId,
        operation_id: &str,
        owner: &tools::ExecutionOwner,
    ) -> Option<tools::TrackedWorkspaceWrite> {
        match self {
            Self::Path(path) => {
                workspace_mutations().try_begin_tracked_write(authority, path, operation_id, owner)
            }
            Self::LocalFile(pin) => workspace_mutations().try_begin_tracked_local_file_pinned(
                authority,
                pin,
                operation_id,
                owner,
            ),
        }
    }

    fn note_unconfirmed(
        &self,
        authority: &tools::BackendAuthorityId,
        operation_id: &str,
        owner: &tools::ExecutionOwner,
    ) {
        match self {
            Self::Path(path) => {
                workspace_mutations().note_unconfirmed(authority, path, operation_id, owner)
            }
            Self::LocalFile(pin) => workspace_mutations().note_unconfirmed_local_file_pinned(
                authority,
                pin,
                operation_id,
                owner,
            ),
        }
    }
}

// Synchronous checks only produce these plain errors. Construct the public
// BackendError at the existing backend boundary, without another allocation.
#[derive(Debug)]
enum ClientFileError {
    Denied(&'static str),
    Io(&'static str),
}

impl From<ClientFileError> for BackendError {
    fn from(error: ClientFileError) -> Self {
        match error {
            ClientFileError::Denied(message) => Self::denied(message),
            ClientFileError::Io(message) => Self::io(message),
        }
    }
}

fn local_file_identity(path: &Path) -> Result<Option<tools::LocalFilePin>, ClientFileError> {
    tools::LocalFilePin::capture(path)
        .map_err(|_| ClientFileError::Denied("client file identity could not be verified"))
}

// The task result and its cleanup status share one gate. A caller can take its
// result without removing the independent evidence required by session close.
struct ClientWriteCompletion {
    result: Option<BackendResult<WriteReceipt>>,
    confirmed: bool,
}

// Owns the actual task rather than treating a sent cancellation as completion.
// A timed-out cleanup keeps the handle and the original reverse-RPC receiver.
struct ClientWriteTaskResource {
    launch: Option<oneshot::Receiver<tokio::task::JoinHandle<()>>>,
    handle: Option<tokio::task::JoinHandle<()>>,
    completion: Arc<Mutex<ClientWriteCompletion>>,
    stop_before_send: CancellationToken,
    finished: Option<bool>,
}

#[async_trait]
impl crate::resources::OwnedResource for ClientWriteTaskResource {
    async fn cleanup(&mut self) -> Result<(), crate::resources::ResourceCleanupError> {
        self.stop_before_send.cancel();
        if let Some(launch) = self.launch.as_mut() {
            let handle = launch.await;
            self.launch = None;
            match handle {
                Ok(handle) => self.handle = Some(handle),
                Err(_) => self.finished = Some(false),
            }
        }
        if self.finished.is_none() {
            // Borrow the handle across await: if the registry deadline fires,
            // dropping this cleanup future must not detach the actual task.
            let joined = self.handle.as_mut().expect("write task handle").await;
            self.handle = None;
            self.finished = Some(
                joined.is_ok()
                    && self
                        .completion
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .confirmed,
            );
        }
        if self.finished == Some(true) {
            Ok(())
        } else {
            Err(crate::resources::ResourceCleanupError::unconfirmed(
                "client write outcome is unconfirmed",
            ))
        }
    }
}

/// Editor buffer reached through `fs/read_text_file` and `fs/write_text_file`.
pub struct ClientFileBackend {
    peer: ClientPeer,
    session_id: String,
    workspace: tools::WorkspaceIdentity,
    caps: FsCaps,
    lock: tools::FileOpLock,
    remote_verifier: Option<Arc<dyn FileBackend>>,
    direct_session_closed: bool,
}

impl ClientFileBackend {
    pub fn new(
        peer: ClientPeer,
        session_id: String,
        workspace: tools::WorkspaceIdentity,
        mut caps: FsCaps,
    ) -> Self {
        // Publicly constructed backends for a real live session must carry
        // the same generation-specific permit as the session's tool backend.
        let mut direct_session_closed = false;
        if caps.permit.is_none() {
            if let Some(id) = bound_session(&session_id).or_else(|| bound_session(&caps.session_id))
            {
                match peer.direct_session_binding(&id) {
                    crate::gateway::DirectSessionBinding::Live(permit) => {
                        caps = caps.with_permit(permit)
                    }
                    crate::gateway::DirectSessionBinding::Closed => direct_session_closed = true,
                    crate::gateway::DirectSessionBinding::Unmanaged => {}
                }
            }
        }
        let lock = workspace_mutations().lock_for(&CLIENT_AUTHORITY.to_string());
        Self {
            peer,
            session_id,
            workspace,
            caps,
            lock,
            remote_verifier: None,
            direct_session_closed,
        }
    }

    fn with_remote_verifier(mut self, verifier: Option<Arc<dyn FileBackend>>) -> Self {
        self.remote_verifier = verifier;
        self
    }

    fn remote(&self) -> bool {
        !matches!(self.workspace.namespace(), "native" | "local")
    }

    fn resolve_local_verified(&self, logical: &Path) -> Result<String, ClientFileError> {
        let resolved = tools::resolve_local_target(logical)
            .map_err(|_| ClientFileError::Denied("client path identity could not be verified"))?;
        // Preserve the logical workspace root alias (e.g. macOS `/var` vs `/private/var`)
        // when the physical target stays inside that workspace root, so normal edits pass
        // `evaluate_remote_fast_path` while symlinks into protected dirs or outside escape.
        for root in self.workspace.roots() {
            if let Ok(real_root) = tools::resolve_local_target(root) {
                if let Ok(rel) = resolved.strip_prefix(&real_root) {
                    return Ok(root.join(rel).display().to_string());
                }
            }
        }
        Ok(resolved.display().to_string())
    }

    async fn verify_remote(
        &self,
        path: &PathIdentity,
        intent: FileIntent,
        op: &BackendOperationContext,
    ) -> BoxedBackendResult<()> {
        if !self.remote() {
            return Ok(());
        }
        let verifier = self
            .remote_verifier
            .as_ref()
            .ok_or_else(|| BackendError::denied("remote workspace path verifier is unavailable"))?;
        if intent == FileIntent::Write {
            let writable = verifier
                .resolve(&path.logical_path, FileIntent::Write, op)
                .await?;
            if writable.logical_path != path.logical_path {
                return Err(Box::new(BackendError::denied(
                    "remote workspace write identity mismatch",
                )));
            }
        }
        let current = verifier
            .resolve(&path.logical_path, FileIntent::Read, op)
            .await?;
        if current.logical_path != path.logical_path || current.verified != path.verified {
            return Err(Box::new(BackendError::conflict(
                "remote workspace path identity changed",
            )));
        }
        Ok(())
    }

    async fn session_id(&self, op: &BackendOperationContext) -> BoxedBackendResult<String> {
        if self.direct_session_closed {
            return Err(Box::new(BackendError::denied("client session is closed")));
        }
        if let Some(permit) = &self.caps.permit {
            if let Some(root) = bound_session(&permit.id()) {
                let owner = &op.owner;
                if owner.executor_id.as_deref() == Some(owner.session_id.as_str())
                    && !owner.session_id.is_empty()
                    && owner.session_id != root
                {
                    let projection = permit
                        .subagents
                        .lock()
                        .expect("subagents")
                        .clone()
                        .ok_or_else(|| BackendError::denied("child session is not bound"))?;
                    return projection.execution_session(owner).await.map_err(|_| {
                        Box::new(BackendError::denied("child session is not available"))
                    });
                }
                return Ok(root);
            }
        }
        if let Some(slot) = &self.caps.session_slot {
            let id = slot.lock().expect("session").clone();
            if let Some(id) = bound_session(&id) {
                return Ok(id);
            }
        }
        bound_session(&self.session_id)
            .or_else(|| bound_session(&self.caps.session_id))
            .ok_or_else(|| Box::new(BackendError::denied("client session id is not bound")))
    }

    fn ensure_identity(&self, path: &PathIdentity) -> Result<(), ClientFileError> {
        if path.authority != self.authority() || path.namespace != self.workspace.namespace() {
            return Err(ClientFileError::Denied(
                "path identity is not from this backend",
            ));
        }
        Ok(())
    }

    fn authorize(&self, path: &Path) -> Result<(), ClientFileError> {
        let allowed = if self.remote() {
            let path = protocol::workspace::normalize_lexically(path);
            self.workspace
                .roots()
                .iter()
                .any(|root| path.starts_with(root))
        } else {
            path_within_roots(path, self.workspace.roots())
        };
        if allowed {
            Ok(())
        } else {
            Err(ClientFileError::Denied("path is outside workspace roots"))
        }
    }

    // The only rewritten prefix is the system-owned macOS /var link. The
    // remainder is byte-for-byte identical, including any symlinks below it.
    // Root mapping is selected by the most specific declared workspace root.
    fn client_path(&self, path: &Path) -> PathBuf {
        let use_var = !self.remote()
            && self
                .caps
                .client_roots
                .iter()
                .filter(|(root, _)| path.starts_with(root))
                .max_by_key(|(root, _)| root.components().count())
                .is_some_and(|(_, use_var)| *use_var);
        if use_var {
            if let Ok(suffix) = path.strip_prefix("/private/var") {
                return Path::new("/var").join(suffix);
            }
        }
        path.to_path_buf()
    }

    fn owner(&self, session_id: &str) -> ResourceOwner {
        let root = self
            .caps
            .permit
            .as_ref()
            .map(|permit| permit.id())
            .filter(|id| bound_session(id).is_some())
            .unwrap_or_else(|| session_id.to_string());
        ResourceOwner::new(self.peer.connection_id(), root)
    }
}

#[async_trait]
impl FileBackend for ClientFileBackend {
    fn authority(&self) -> tools::BackendAuthorityId {
        CLIENT_AUTHORITY.to_string()
    }

    fn supports_conditional_create(&self) -> bool {
        !self.caps.v2 && self.caps.read && self.caps.write
    }

    async fn resolve(
        &self,
        path: &Path,
        intent: FileIntent,
        op: &BackendOperationContext,
    ) -> BackendResult<PathIdentity> {
        if op.cancel.is_cancelled() {
            return Err(BackendError::cancelled());
        }
        let root = self
            .workspace
            .roots()
            .first()
            .ok_or_else(|| BackendError::denied("workspace has no roots"))?;
        let logical = logical_workspace_path(root, path);
        self.authorize(&logical)?;
        let verified = if self.remote() {
            let verifier = self.remote_verifier.as_ref().ok_or_else(|| {
                BackendError::denied("remote workspace path verifier is unavailable")
            })?;
            if intent == FileIntent::Write {
                let writable = verifier.resolve(&logical, FileIntent::Write, op).await?;
                if writable.logical_path != logical {
                    return Err(BackendError::denied(
                        "remote workspace write identity mismatch",
                    ));
                }
            }
            // The service may pin different read and write roots. Use its read
            // proof as the common identity, and independently require write
            // authority before each write.
            let proof = verifier.resolve(&logical, FileIntent::Read, op).await?;
            if proof.logical_path != logical {
                return Err(BackendError::denied(
                    "remote workspace path identity mismatch",
                ));
            }
            proof.verified
        } else {
            self.resolve_local_verified(&logical)?
        };
        Ok(PathIdentity {
            authority: self.authority(),
            namespace: self.workspace.namespace().to_string(),
            logical_path: logical,
            verified,
        })
    }

    async fn read_text(
        &self,
        path: &PathIdentity,
        op: &BackendOperationContext,
    ) -> BackendResult<TextSnapshot> {
        if self.caps.v2 || !self.caps.read {
            return Err(BackendError::unsupported("client read method is omitted"));
        }
        self.ensure_identity(path)?;
        self.authorize(&path.logical_path)?;
        self.verify_remote(path, FileIntent::Read, op).await?;
        if op.cancel.is_cancelled() {
            return Err(BackendError::cancelled_before_start());
        }
        let session_id = tokio::select! {
            biased;
            _ = op.cancel.cancelled() => return Err(BackendError::cancelled_before_start()),
            result = self.session_id(op) => result?,
        };
        let params = serde_json::to_value(v1::ReadTextFileRequest::new(
            session_id.clone(),
            self.client_path(&path.logical_path),
        ))
        .map_err(|err| BackendError::io(err.to_string()))?;
        // A read is not a mutation. The short RPC deadline fails it and drops
        // the reverse-request lease. Cancelling the child does not cancel the
        // caller's token, and a sent write does not use this deadline.
        let cancel = op.cancel.child_token();
        let result = tokio::select! {
            biased;
            result = self.peer.request(
                ClientMethod::ReadTextFile,
                params,
                self.owner(&session_id),
                cancel.clone(),
            ) => result,
            _ = op.cancel.cancelled() => {
                cancel.cancel();
                return Err(BackendError::cancelled_before_start());
            }
            _ = tokio::time::sleep(self.caps.timeout) => {
                cancel.cancel();
                return Err(BackendError::io(format!(
                    "client read timed out after {}ms",
                    self.caps.timeout.as_millis()
                )));
            }
        };
        match result {
            Ok(value) => snapshot_from_read(&value).map_err(Into::into),
            Err(error) if error.code == ProtocolError::RESOURCE_NOT_FOUND => {
                Ok(TextSnapshot::Missing)
            }
            Err(error) if error.code == ProtocolError::REQUEST_CANCELLED => {
                Err(BackendError::cancelled_before_start())
            }
            Err(error) => Err(map_read_error(error)),
        }
    }

    async fn write_text(
        &self,
        path: &PathIdentity,
        text: &str,
        precondition: WritePrecondition,
        op: &BackendOperationContext,
    ) -> BackendResult<WriteReceipt> {
        if self.caps.v2 || !self.caps.write {
            return Err(BackendError::unsupported("client write method is omitted"));
        }
        if matches!(
            precondition,
            WritePrecondition::CreateIfAbsent | WritePrecondition::CheckRevision(_)
        ) && !self.caps.read
        {
            return Err(BackendError::unsupported("client read method is omitted"));
        }
        self.ensure_identity(path)?;
        // Only accept identities produced by resolve: alternate lexical
        // spellings would otherwise acquire a different lock and ticket.
        if protocol::workspace::normalize_lexically(&path.logical_path).as_os_str()
            != path.logical_path.as_os_str()
        {
            return Err(BackendError::denied(
                "client path identity is not normalized",
            ));
        }
        if matches!(precondition, WritePrecondition::AtomicRevision(_)) {
            return Err(BackendError::unsupported(
                "client text file has no atomic compare-and-swap",
            ));
        }
        self.authorize(&path.logical_path)?;
        self.verify_remote(path, FileIntent::Write, op).await?;
        if op.cancel.is_cancelled() {
            return Err(BackendError::cancelled_before_start());
        }
        let session_id = tokio::select! {
            biased;
            _ = op.cancel.cancelled() => return Err(BackendError::cancelled_before_start()),
            result = self.session_id(op) => result?,
        };
        // For a shared local filesystem retain both identities: the logical
        // editor path and its currently verified physical path. A symlink may
        // be retargeted while the editor request is outstanding, so replacing
        // the logical key with the physical one would permit a same-path retry.
        // Remote identities must never be derived from this machine's paths.
        let expected_verified = if self.remote() {
            None
        } else {
            let current = self.resolve_local_verified(&path.logical_path)?;
            if current != path.verified {
                return Err(BackendError::conflict(
                    "client path identity changed before writing",
                ));
            }
            Some(current)
        };
        let physical_identity = if self.remote() {
            None
        } else {
            Some(
                tools::canonicalize_nearest_existing(&path.logical_path).map_err(|_| {
                    BackendError::denied("client path identity could not be verified")
                })?,
            )
        };
        let local_identity = if self.remote() {
            None
        } else {
            local_file_identity(&path.logical_path)?
        };
        let mut admission_keys = vec![ClientAdmissionIdentity::Path(path.logical_path.clone())];
        if let Some(physical) = &physical_identity {
            if physical.as_os_str() != path.logical_path.as_os_str() {
                admission_keys.push(ClientAdmissionIdentity::Path(physical.clone()));
            }
        }
        if let Some(pin) = &local_identity {
            admission_keys.push(ClientAdmissionIdentity::LocalFile(pin.clone()));
        }
        let authority = self.authority();
        if admission_keys
            .iter()
            .any(|identity| identity.is_quarantined(&authority))
        {
            return Err(BackendError::conflict(
                "path is quarantined after an unconfirmed write",
            ));
        }
        let lock_key = path.logical_path.display().to_string();
        let guard = tokio::select! {
            biased;
            _ = op.cancel.cancelled() => return Err(BackendError::cancelled_before_start()),
            guard = self.lock.wait_for_path(&lock_key) => guard,
        };
        if op.cancel.is_cancelled() {
            return Err(BackendError::cancelled_before_start());
        }
        // Admission follows lock acquisition: another queued writer may have
        // become unknown while this call was waiting for its path lock.
        // Unlike the task-reentrant lock, the ticket also distinguishes two
        // independent writes polled by the same Tokio task.
        let operation_id = next_write_id();
        let mut tracked = Vec::with_capacity(admission_keys.len());
        for identity in &admission_keys {
            tracked.push(
                identity
                    .try_begin(&authority, &operation_id, &op.owner)
                    .ok_or_else(|| {
                        BackendError::conflict("path has an active or unconfirmed write")
                    })?,
            );
        }
        match &precondition {
            WritePrecondition::CreateIfAbsent => {
                let current = match self.read_text(path, op).await {
                    Ok(snapshot) => snapshot,
                    Err(error) if error.kind() == BackendErrorKind::Cancelled => {
                        return Err(BackendError::cancelled_before_start());
                    }
                    Err(error) => return Err(error),
                };
                match current {
                    TextSnapshot::Missing => {}
                    TextSnapshot::Present { .. } => {
                        return Err(BackendError::conflict(
                            "file already exists; read it before overwriting",
                        ));
                    }
                }
                if op.cancel.is_cancelled() {
                    return Err(BackendError::cancelled_before_start());
                }
            }
            WritePrecondition::CheckRevision(expected) => {
                let current = match self.read_text(path, op).await {
                    Ok(snapshot) => snapshot,
                    Err(error) if error.kind() == BackendErrorKind::Cancelled => {
                        return Err(BackendError::cancelled_before_start());
                    }
                    Err(error) => return Err(error),
                };
                match current {
                    TextSnapshot::Present { revision, .. } if revision.token == expected.token => {}
                    _ => {
                        return Err(BackendError::conflict(
                            "revision changed on disk; re-read with read_file and revise the change before retrying",
                        ));
                    }
                }
                if op.cancel.is_cancelled() {
                    return Err(BackendError::cancelled_before_start());
                }
            }
            WritePrecondition::AtomicRevision(_) | WritePrecondition::None => {}
        }
        self.verify_remote(path, FileIntent::Write, op).await?;
        if let Some(expected_verified) = &expected_verified {
            let current_verified = self.resolve_local_verified(&path.logical_path)?;
            if &current_verified != expected_verified {
                return Err(BackendError::conflict(
                    "client path identity changed before writing",
                ));
            }
        }
        if let Some(expected) = &physical_identity {
            let current = tools::canonicalize_nearest_existing(&path.logical_path)
                .map_err(|_| BackendError::denied("client path identity could not be verified"))?;
            let current_local = local_file_identity(&path.logical_path)?;
            let local_matches = match (&local_identity, &current_local) {
                (Some(expected), Some(current)) => expected.same_file(current),
                (None, None) => true,
                _ => false,
            };
            if &current != expected || !local_matches {
                return Err(BackendError::conflict(
                    "client path identity changed before writing",
                ));
            }
        }
        if op.cancel.is_cancelled() {
            return Err(BackendError::cancelled_before_start());
        }
        let params = serde_json::to_value(v1::WriteTextFileRequest::new(
            session_id.clone(),
            self.client_path(&path.logical_path),
            text,
        ))
        .map_err(|err| BackendError::io(err.to_string()))?;
        let peer = self.peer.clone();
        let owner = self.owner(&session_id);
        let rpc_cancel = CancellationToken::new();
        let stop_before_send = CancellationToken::new();
        // Dropping the caller before this task starts must not initiate a new
        // side effect. Once sent, the task still owns the reply independently.
        let caller_dropped = CancellationToken::new();
        let _caller_lifetime = caller_dropped.clone().drop_guard();
        let caller_cancel = op.cancel.clone();
        let exec = op.owner.clone();
        let after_text = text.to_string();
        let sent_id = operation_id.clone();
        let completion = Arc::new(Mutex::new(ClientWriteCompletion {
            result: None,
            confirmed: false,
        }));
        let worker_completion = Arc::clone(&completion);
        let (tx, rx) = oneshot::channel();
        let (handle_tx, handle_rx) = oneshot::channel();
        let resource = ClientWriteTaskResource {
            launch: Some(handle_rx),
            handle: None,
            completion: Arc::clone(&completion),
            stop_before_send: stop_before_send.clone(),
            finished: None,
        };
        // The permit gate orders task registration against session close.
        // Registration precedes spawning, and cleanup waits for the launch
        // handshake if it races the spawn on another runtime worker.
        let launch = move || -> BoxedBackendResult<()> {
            let lease = peer
                .register_write_task(owner.clone(), Box::new(resource))
                .map_err(|_| BackendError::io("could not register client write owner"))?;
            let fallback_authority = authority.clone();
            let fallback_keys = admission_keys.clone();
            let fallback_id = sent_id.clone();
            let fallback_exec = exec.clone();
            let handle = tokio::spawn(async move {
                let _lease = lease;
                let _guard = guard;
                let mut tracked = tracked;
                let mut admission_lost = false;
                let result = if stop_before_send.is_cancelled()
                    || caller_cancel.is_cancelled()
                    || caller_dropped.is_cancelled()
                {
                    None
                } else {
                    for admission in &mut tracked {
                        if !admission.mark_sent() {
                            admission_lost = true;
                            break;
                        }
                    }
                    if admission_lost {
                        None
                    } else {
                        let response = peer
                            .request_for_owned_write(params, owner, rpc_cancel)
                            .await;
                        Some(match response {
                            Ok(_) => Ok(receipt_for(&sent_id, &after_text)),
                            Err(crate::gateway::PeerDispatchError::BeforeSend(error))
                            | Err(crate::gateway::PeerDispatchError::ReverseRpcCapacity(error)) => {
                                Err(BackendError::io(protocol_detail(&error))
                                    .with_untrusted_detail())
                            }
                            Err(crate::gateway::PeerDispatchError::PossiblySent(error)) => {
                                Err(map_write_error(error, &exec, &sent_id))
                            }
                        })
                    }
                };
                let mut completion = worker_completion
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let (mapped, confirmed) = match result {
                    None if admission_lost => {
                        // Conservatively keep all identities protected if ownership
                        // was lost while marking the admissions.
                        for identity in &admission_keys {
                            identity.note_unconfirmed(&authority, &sent_id, &exec);
                        }
                        drop(tracked);
                        (
                            Err(BackendError::commit_unknown(
                                &sent_id,
                                exec.clone(),
                                "client write admission was lost",
                            )
                            .with_quarantine_recorded()),
                            false,
                        )
                    }
                    None => {
                        // Nothing side-effecting was polled: both admissions
                        // are still preflight and their drop releases them.
                        drop(tracked);
                        (Err(BackendError::cancelled_before_start()), true)
                    }
                    Some(Err(error)) if error.kind() == BackendErrorKind::CommitUnknown => {
                        drop(tracked);
                        (Err(error.with_quarantine_recorded()), false)
                    }
                    Some(mapped) => {
                        let mut settled = true;
                        for admission in tracked {
                            settled = admission.confirm() && settled;
                        }
                        if settled {
                            (mapped, true)
                        } else {
                            for identity in &admission_keys {
                                identity.note_unconfirmed(&authority, &sent_id, &exec);
                            }
                            (
                                Err(BackendError::commit_unknown(
                                    &sent_id,
                                    exec.clone(),
                                    "client write receipt could not settle its admission",
                                )
                                .with_quarantine_recorded()),
                                false,
                            )
                        }
                    }
                };
                completion.result = Some(mapped);
                completion.confirmed = confirmed;
                drop(completion);
                let _ = tx.send(());
            });
            if let Err(handle) = handle_tx.send(handle) {
                // The owner vanished during launch. Stop the unowned local
                // task, but never infer that an already-issued RPC stopped.
                handle.abort();
                for identity in &fallback_keys {
                    identity.note_unconfirmed(&fallback_authority, &fallback_id, &fallback_exec);
                }
                return Err(Box::new(
                    BackendError::commit_unknown(
                        fallback_id,
                        fallback_exec,
                        "client write task owner disappeared",
                    )
                    .with_quarantine_recorded(),
                ));
            }
            Ok(())
        };
        if let Some(permit) = &self.caps.permit {
            permit
                .while_live(launch)
                .ok_or_else(BackendError::cancelled_before_start)??;
        } else {
            launch()?;
        }
        tokio::select! {
            biased;
            _ = rx => {},
            _ = op.cancel.cancelled() => {},
            _ = tokio::time::sleep(self.caps.timeout) => {},
        }
        let completed = completion
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .result
            .take();
        match completed {
            Some(result) => result,
            None => Err(BackendError::commit_unknown(
                operation_id,
                op.owner.clone(),
                "client write result is unknown",
            )
            .with_quarantine_recorded()),
        }
    }

    async fn read_binary(
        &self,
        path: &PathIdentity,
        _op: &BackendOperationContext,
    ) -> BackendResult<Vec<u8>> {
        self.ensure_identity(path)?;
        Err(BackendError::unsupported(
            "client text read does not prove binary content",
        ))
    }

    async fn list_dir(
        &self,
        path: &PathIdentity,
        _op: &BackendOperationContext,
    ) -> BackendResult<Vec<DirectoryEntry>> {
        self.ensure_identity(path)?;
        Err(BackendError::unsupported(
            "client text read does not prove a directory",
        ))
    }
}

/// Pick an edit authority. A standalone read may use the editor separately;
/// every phase of one edit still uses this backend. v2 never uses client fs.
pub fn select_file_backend(
    caps: FsCaps,
    workspace: &tools::WorkspaceIdentity,
    mcp: Option<McpWorkspaceBinding>,
) -> AcpResult<Arc<dyn FileBackend>> {
    select_file_backend_with_policy(caps, workspace, mcp, None)
}

/// Like [`select_file_backend`], preserving an explicit [`SessionPolicy`] when falling back to
/// native filesystem access.
pub fn select_file_backend_with_policy(
    caps: FsCaps,
    workspace: &tools::WorkspaceIdentity,
    mcp: Option<McpWorkspaceBinding>,
    policy: Option<&SessionPolicy>,
) -> AcpResult<Arc<dyn FileBackend>> {
    if caps.v2 {
        if let Some(backend) = matching_mcp(&caps, workspace, mcp, false) {
            return Ok(backend);
        }
        return Ok(fallback_backend(workspace, false, policy));
    }
    if caps.read && caps.write {
        let Some(peer) = caps.peer.clone() else {
            return Err(ProtocolError::invalid_params("no consistent file source"));
        };
        if !caps.has_session() {
            return Err(ProtocolError::invalid_params("no consistent file source"));
        }
        let remote = !matches!(workspace.namespace(), "native" | "local");
        let verification = matching_mcp(&caps, workspace, mcp, false);
        let editor: Arc<dyn FileBackend> = Arc::new(
            ClientFileBackend::new(
                peer,
                caps.session_id.clone(),
                workspace.clone(),
                caps.clone(),
            )
            .with_remote_verifier(if remote { verification.clone() } else { None }),
        );
        let image_source =
            verification.or_else(|| (!remote).then(|| native_backend(workspace, false, policy)));
        return Ok(match image_source {
            Some(image) => with_standalone_reader_and_images(Arc::clone(&editor), editor, image),
            None => editor,
        });
    }
    if caps.read || caps.write {
        let remote = !matches!(workspace.namespace(), "native" | "local");
        let verification = matching_mcp(&caps, workspace, mcp, true);
        let edit = verification
            .clone()
            .unwrap_or_else(|| fallback_backend(workspace, true, policy));
        if caps.read && !caps.write && caps.has_session() {
            if let Some(peer) = caps.peer.clone() {
                let reader = Arc::new(
                    ClientFileBackend::new(peer, caps.session_id.clone(), workspace.clone(), caps)
                        .with_remote_verifier(if remote { verification } else { None }),
                );
                return Ok(with_standalone_reader(edit, reader));
            }
        }
        return Ok(edit);
    }
    if let Some(backend) = matching_mcp(&caps, workspace, mcp, false) {
        return Ok(backend);
    }
    Ok(fallback_backend(workspace, false, policy))
}

fn fallback_backend(
    workspace: &tools::WorkspaceIdentity,
    disk_edit: bool,
    policy: Option<&SessionPolicy>,
) -> Arc<dyn FileBackend> {
    if matches!(workspace.namespace(), "native" | "local") {
        native_backend(workspace, disk_edit, policy)
    } else {
        Arc::new(UnavailableWorkspaceBackend)
    }
}

pub(crate) struct UnavailableWorkspaceBackend;

#[async_trait]
impl FileBackend for UnavailableWorkspaceBackend {
    fn authority(&self) -> tools::BackendAuthorityId {
        "workspace-unavailable".into()
    }
    async fn resolve(
        &self,
        _path: &Path,
        _intent: FileIntent,
        _op: &BackendOperationContext,
    ) -> BackendResult<PathIdentity> {
        Err(BackendError::unsupported(
            "no authorized workspace file source",
        ))
    }
    async fn read_text(
        &self,
        _path: &PathIdentity,
        _op: &BackendOperationContext,
    ) -> BackendResult<TextSnapshot> {
        Err(BackendError::unsupported(
            "no authorized workspace file source",
        ))
    }
    async fn write_text(
        &self,
        _path: &PathIdentity,
        _text: &str,
        _precondition: WritePrecondition,
        _op: &BackendOperationContext,
    ) -> BackendResult<WriteReceipt> {
        Err(BackendError::unsupported(
            "no authorized workspace file source",
        ))
    }
    async fn read_binary(
        &self,
        _path: &PathIdentity,
        _op: &BackendOperationContext,
    ) -> BackendResult<Vec<u8>> {
        Err(BackendError::unsupported(
            "no authorized workspace file source",
        ))
    }
    async fn list_dir(
        &self,
        _path: &PathIdentity,
        _op: &BackendOperationContext,
    ) -> BackendResult<Vec<DirectoryEntry>> {
        Err(BackendError::unsupported(
            "no authorized workspace file source",
        ))
    }
}

/// Preserve a distinct standalone reader when replacing the edit backend with
/// a policy-bound native instance. No operation changes authority mid-edit.
pub fn with_standalone_reader(
    edit: Arc<dyn FileBackend>,
    reader: Arc<dyn FileBackend>,
) -> Arc<dyn FileBackend> {
    let image_source = Arc::clone(&edit);
    with_standalone_reader_and_images(edit, reader, image_source)
}

/// The image source must be the same workspace, independently authorized.
pub fn with_standalone_reader_and_images(
    edit: Arc<dyn FileBackend>,
    reader: Arc<dyn FileBackend>,
    image_source: Arc<dyn FileBackend>,
) -> Arc<dyn FileBackend> {
    let standalone = Arc::new(StandaloneImageReader {
        text: Arc::clone(&reader),
        images: Arc::clone(&image_source),
    });
    Arc::new(SplitReadBackend {
        edit,
        reader,
        image_source: Some(image_source),
        standalone,
    })
}

struct SplitReadBackend {
    edit: Arc<dyn FileBackend>,
    reader: Arc<dyn FileBackend>,
    image_source: Option<Arc<dyn FileBackend>>,
    standalone: Arc<dyn FileBackend>,
}

struct StandaloneImageReader {
    text: Arc<dyn FileBackend>,
    images: Arc<dyn FileBackend>,
}

#[async_trait]
impl FileBackend for StandaloneImageReader {
    fn authority(&self) -> tools::BackendAuthorityId {
        self.text.authority()
    }

    async fn resolve(
        &self,
        path: &Path,
        intent: FileIntent,
        op: &BackendOperationContext,
    ) -> BackendResult<PathIdentity> {
        self.text.resolve(path, intent, op).await
    }
    async fn read_text(
        &self,
        path: &PathIdentity,
        op: &BackendOperationContext,
    ) -> BackendResult<TextSnapshot> {
        self.text.read_text(path, op).await
    }
    async fn write_text(
        &self,
        _path: &PathIdentity,
        _text: &str,
        _precondition: WritePrecondition,
        _op: &BackendOperationContext,
    ) -> BackendResult<WriteReceipt> {
        Err(BackendError::unsupported("standalone reader cannot write"))
    }
    async fn read_binary(
        &self,
        path: &PathIdentity,
        op: &BackendOperationContext,
    ) -> BackendResult<Vec<u8>> {
        if path.authority != self.text.authority() {
            return Err(BackendError::denied(
                "path identity is not from the text reader",
            ));
        }
        let identity = match self
            .images
            .resolve(&path.logical_path, FileIntent::Read, op)
            .await
        {
            Ok(identity) => identity,
            Err(error)
                if matches!(
                    error.kind(),
                    BackendErrorKind::Unsupported
                        | BackendErrorKind::NotFound
                        | BackendErrorKind::Io
                ) =>
            {
                return Err(BackendError::unsupported("no supplemental image"));
            }
            Err(error) => return Err(error),
        };
        if identity.namespace != path.namespace || identity.logical_path != path.logical_path {
            return Err(BackendError::denied(
                "supplemental image identity does not match",
            ));
        }
        match self.images.read_image(&identity, op).await {
            Ok(Some(bytes)) => Ok(bytes),
            Ok(None) => Err(BackendError::unsupported("not an image")),
            Err(error)
                if matches!(
                    error.kind(),
                    BackendErrorKind::Unsupported
                        | BackendErrorKind::NotFound
                        | BackendErrorKind::Io
                ) =>
            {
                Err(BackendError::unsupported("no supplemental image"))
            }
            Err(error) => Err(error),
        }
    }
    async fn list_dir(
        &self,
        path: &PathIdentity,
        op: &BackendOperationContext,
    ) -> BackendResult<Vec<DirectoryEntry>> {
        self.text.list_dir(path, op).await
    }
}

#[async_trait]
impl FileBackend for SplitReadBackend {
    fn supports_conditional_create(&self) -> bool {
        self.edit.supports_conditional_create()
    }

    fn matches_approved_create(&self, resolved: &PathIdentity, approved: &Path) -> bool {
        self.edit.matches_approved_create(resolved, approved)
    }

    fn matches_approved_identity(&self, resolved: &PathIdentity, approved: &PathIdentity) -> bool {
        self.edit.matches_approved_identity(resolved, approved)
    }

    async fn resolve_for_create(
        &self,
        path: &Path,
        op: &BackendOperationContext,
    ) -> BackendResult<PathIdentity> {
        self.edit.resolve_for_create(path, op).await
    }

    async fn is_absent_for_write(
        &self,
        path: &PathIdentity,
        op: &BackendOperationContext,
    ) -> BackendResult<bool> {
        self.edit.is_absent_for_write(path, op).await
    }

    fn authority(&self) -> tools::BackendAuthorityId {
        self.edit.authority()
    }

    fn standalone_reader(&self) -> Option<Arc<dyn FileBackend>> {
        Some(Arc::clone(&self.standalone))
    }

    fn standalone_source_reader(&self) -> Option<Arc<dyn FileBackend>> {
        Some(Arc::clone(&self.reader))
    }

    fn standalone_image_source(&self) -> Option<Arc<dyn FileBackend>> {
        self.image_source.clone()
    }

    fn disk_edit(&self) -> bool {
        self.edit.disk_edit()
    }

    async fn resolve(
        &self,
        path: &Path,
        intent: FileIntent,
        op: &BackendOperationContext,
    ) -> BackendResult<PathIdentity> {
        self.edit.resolve(path, intent, op).await
    }

    async fn read_text(
        &self,
        path: &PathIdentity,
        op: &BackendOperationContext,
    ) -> BackendResult<TextSnapshot> {
        self.edit.read_text(path, op).await
    }

    async fn write_text(
        &self,
        path: &PathIdentity,
        text: &str,
        precondition: WritePrecondition,
        op: &BackendOperationContext,
    ) -> BackendResult<WriteReceipt> {
        self.edit.write_text(path, text, precondition, op).await
    }

    async fn read_binary(
        &self,
        path: &PathIdentity,
        op: &BackendOperationContext,
    ) -> BackendResult<Vec<u8>> {
        self.edit.read_binary(path, op).await
    }

    async fn list_dir(
        &self,
        path: &PathIdentity,
        op: &BackendOperationContext,
    ) -> BackendResult<Vec<DirectoryEntry>> {
        self.edit.list_dir(path, op).await
    }
}

fn matching_mcp(
    caps: &FsCaps,
    workspace: &tools::WorkspaceIdentity,
    mcp: Option<McpWorkspaceBinding>,
    disk_edit: bool,
) -> Option<Arc<dyn FileBackend>> {
    let binding = mcp?;
    if binding.namespace != workspace.namespace() || !binding.serves_text() {
        return None;
    }
    let transport = binding.transport()?;
    let session_id = if binding.session_id().is_empty() {
        caps.session_id.clone()
    } else {
        binding.session_id().to_string()
    };
    let source = McpSource {
        server: binding.namespace.clone(),
        session_id,
    };
    let mut backend = McpWorkspaceBackend::new(binding, transport, source);
    if let Some(slot) = &caps.session_slot {
        backend = backend.with_session_slot(Arc::clone(slot));
    }
    if disk_edit {
        backend = backend.with_disk_edit();
    }
    Some(Arc::new(backend))
}

fn native_backend(
    workspace: &tools::WorkspaceIdentity,
    disk_edit: bool,
    policy: Option<&SessionPolicy>,
) -> Arc<dyn FileBackend> {
    let lock = workspace_mutations().lock_for(&"native".to_string());
    let policy = policy.cloned().unwrap_or_else(|| SessionPolicy {
        policy: tools::PermissionPolicy::compile(&tools::default_sensitive_rules())
            .expect("default sensitive rules must compile"),
        enforce_workspace_boundary: true,
        ..SessionPolicy::default()
    });
    let backend = NativeFileBackend::new(workspace.clone(), policy, lock);
    if disk_edit {
        Arc::new(backend.with_disk_edit())
    } else {
        Arc::new(backend)
    }
}

fn bound_session(id: &str) -> Option<String> {
    if id.is_empty() || id == "pending" {
        None
    } else {
        Some(id.to_string())
    }
}

fn snapshot_from_read(value: &Value) -> Result<TextSnapshot, ClientFileError> {
    let Some(text) = value.get("content").and_then(Value::as_str) else {
        return Err(ClientFileError::Io(
            "client read response is missing content",
        ));
    };
    Ok(TextSnapshot::Present {
        text: text.to_string(),
        revision: TextRevision {
            token: revision_token(text.as_bytes()),
        },
    })
}

fn receipt_for(operation_id: &str, text: &str) -> WriteReceipt {
    WriteReceipt {
        after_invalid: false,
        operation_id: operation_id.to_string(),
        after: Some(TextSnapshot::Present {
            text: text.to_string(),
            revision: TextRevision {
                token: revision_token(text.as_bytes()),
            },
        }),
        guarantee: WriteGuarantee::BestEffort,
    }
}

fn map_read_error(error: ProtocolError) -> BackendError {
    if error.code == ProtocolError::REQUEST_CANCELLED {
        BackendError::cancelled_before_start()
    } else {
        BackendError::io(protocol_detail(&error)).with_untrusted_detail()
    }
}

/// After `fs/write_text_file` is sent, only `-32602` and `-32002` prove the
/// write did not happen. Channel loss, "Internal error", and a dropped peer
/// reply stay `commit_unknown` and must not clear quarantine.
fn map_write_error(
    error: ProtocolError,
    owner: &tools::ExecutionOwner,
    operation_id: &str,
) -> BackendError {
    let detail = protocol_detail(&error);
    let mapped = if error.code == ProtocolError::INVALID_PARAMS {
        BackendError::io(detail)
    } else if error.code == ProtocolError::RESOURCE_NOT_FOUND {
        BackendError::not_found(detail)
    } else {
        BackendError::commit_unknown(operation_id, owner.clone(), detail)
    };
    mapped.with_untrusted_detail()
}

fn protocol_detail(error: &ProtocolError) -> String {
    match &error.data {
        Some(data) => format!("{error} {data}"),
        None => error.to_string(),
    }
}

fn revision_token(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}:{}", bytes.len())
}

fn next_write_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    format!("client-write-{}", NEXT.fetch_add(1, Ordering::Relaxed))
}

#[cfg(test)]
mod read_response_tests {
    use super::*;

    #[test]
    fn missing_content_is_plain_io_not_an_absent_file() {
        let error: BackendError = snapshot_from_read(&serde_json::json!({}))
            .unwrap_err()
            .into();
        assert_eq!(
            error,
            BackendError::io("client read response is missing content")
        );
    }

    #[tokio::test]
    async fn native_backend_fallback_blocks_sensitive_files() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join(".env"), "SECRET=1\n").unwrap();
        let identity =
            tools::WorkspaceIdentity::new("local".into(), ws.path().to_path_buf(), vec![]).unwrap();
        let backend = select_file_backend(FsCaps::new(false, false), &identity, None).unwrap();
        assert_eq!(backend.authority(), "native");
        let err = backend
            .resolve(
                &ws.path().join(".env"),
                FileIntent::Read,
                &BackendOperationContext {
                    owner: tools::ExecutionOwner {
                        session_id: "test".into(),
                        executor_id: None,
                        turn_id: None,
                    },
                    cancel: CancellationToken::new(),
                    phase: tools::ReadGuardPhase::Preview,
                },
            )
            .await
            .unwrap_err();
        assert_eq!(err.kind, BackendErrorKind::Denied);
    }
}
