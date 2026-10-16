//! Client editor files and the one backend chosen for a session.
//!
//! Read and write caps are independent. A sent write stays registered until the
//! client returns a receipt; cancel and timeout do not drop that call.

use std::path::Path;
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

    fn has_session(&self) -> bool {
        self.permit.is_some() || bound_session(&self.session_id).is_some()
    }
}

/// Editor buffer reached through `fs/read_text_file` and `fs/write_text_file`.
pub struct ClientFileBackend {
    peer: ClientPeer,
    session_id: String,
    workspace: tools::WorkspaceIdentity,
    caps: FsCaps,
    lock: tools::FileOpLock,
}

impl ClientFileBackend {
    pub fn new(
        peer: ClientPeer,
        session_id: String,
        workspace: tools::WorkspaceIdentity,
        caps: FsCaps,
    ) -> Self {
        let lock = workspace_mutations().lock_for(&CLIENT_AUTHORITY.to_string());
        Self {
            peer,
            session_id,
            workspace,
            caps,
            lock,
        }
    }

    fn session_id(&self) -> Option<String> {
        if let Some(permit) = &self.caps.permit {
            if let Some(id) = bound_session(&permit.id()) {
                return Some(id);
            }
        }
        if let Some(slot) = &self.caps.session_slot {
            let id = slot.lock().expect("session").clone();
            if let Some(id) = bound_session(&id) {
                return Some(id);
            }
        }
        bound_session(&self.session_id).or_else(|| bound_session(&self.caps.session_id))
    }

    fn ensure_identity(&self, path: &PathIdentity) -> BackendResult<()> {
        if path.authority != self.authority() || path.namespace != self.workspace.namespace() {
            return Err(BackendError::denied(
                "path identity is not from this backend",
            ));
        }
        Ok(())
    }

    fn authorize(&self, path: &Path) -> BackendResult<()> {
        if path_within_roots(path, self.workspace.roots()) {
            Ok(())
        } else {
            Err(BackendError::denied("path is outside workspace roots"))
        }
    }

    fn owner(&self, session_id: &str) -> ResourceOwner {
        ResourceOwner::new(self.peer.connection_id(), session_id)
    }
}

#[async_trait]
impl FileBackend for ClientFileBackend {
    fn authority(&self) -> tools::BackendAuthorityId {
        CLIENT_AUTHORITY.to_string()
    }

    async fn resolve(
        &self,
        path: &Path,
        _intent: FileIntent,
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
        Ok(PathIdentity {
            authority: self.authority(),
            namespace: self.workspace.namespace().to_string(),
            logical_path: logical.clone(),
            verified: logical.display().to_string(),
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
        if op.cancel.is_cancelled() {
            return Err(BackendError::cancelled_before_start());
        }
        let Some(session_id) = self.session_id() else {
            return Err(BackendError::denied("client session id is not bound"));
        };
        let params = serde_json::to_value(v1::ReadTextFileRequest::new(
            session_id.clone(),
            path.logical_path.clone(),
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
            Ok(value) => snapshot_from_read(&value),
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
        self.ensure_identity(path)?;
        if matches!(precondition, WritePrecondition::AtomicRevision(_)) {
            return Err(BackendError::unsupported(
                "client text file has no atomic compare-and-swap",
            ));
        }
        self.authorize(&path.logical_path)?;
        if op.cancel.is_cancelled() {
            return Err(BackendError::cancelled_before_start());
        }
        let Some(session_id) = self.session_id() else {
            return Err(BackendError::denied("client session id is not bound"));
        };
        if workspace_mutations().is_quarantined(&self.authority(), &path.logical_path) {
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
        if let WritePrecondition::CheckRevision(expected) = &precondition {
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
                        "revision changed; preview and authorize again before writing",
                    ));
                }
            }
            if op.cancel.is_cancelled() {
                return Err(BackendError::cancelled_before_start());
            }
        }
        let operation_id = next_write_id();
        let params = serde_json::to_value(v1::WriteTextFileRequest::new(
            session_id.clone(),
            path.logical_path.clone(),
            text,
        ))
        .map_err(|err| BackendError::io(err.to_string()))?;
        let peer = self.peer.clone();
        let owner = self.owner(&session_id);
        let rpc_cancel = CancellationToken::new();
        let authority = self.authority();
        let logical = path.logical_path.clone();
        let exec = op.owner.clone();
        let after_text = text.to_string();
        let sent_id = operation_id.clone();
        let (tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let _guard = guard;
            let result = peer
                .request(ClientMethod::WriteTextFile, params, owner, rpc_cancel)
                .await;
            let mapped = match result {
                Ok(_) => {
                    let receipt = receipt_for(&sent_id, &after_text);
                    workspace_mutations().clear_receipt(&authority, &logical, &receipt);
                    Ok(receipt)
                }
                Err(error) => {
                    let mapped = map_write_error(error, &exec, &sent_id);
                    // A late internal error must not clear a timeout quarantine.
                    // Only an explicit rejection proves the write did not happen.
                    if mapped.kind() != BackendErrorKind::CommitUnknown {
                        workspace_mutations().clear_rejected(&authority, &logical, &sent_id);
                    }
                    Err(mapped)
                }
            };
            let _ = tx.send(mapped);
        });
        let unknown = || {
            workspace_mutations().note_unconfirmed(
                &self.authority(),
                &path.logical_path,
                &operation_id,
                &op.owner,
            );
            BackendError::commit_unknown(
                operation_id.clone(),
                op.owner.clone(),
                "client write result is unknown",
            )
        };
        tokio::select! {
            biased;
            result = rx => match result {
                Ok(result) => result,
                Err(_) => Err(unknown()),
            },
            _ = op.cancel.cancelled() => Err(unknown()),
            _ = tokio::time::sleep(self.caps.timeout) => Err(unknown()),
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

/// Pick one file authority. Both caps use the client. A single cap prefers a
/// same-origin MCP backend that can read and write; otherwise the shared path
/// is one native disk edit. v2 never uses client fs callbacks.
pub fn select_file_backend(
    caps: FsCaps,
    workspace: &tools::WorkspaceIdentity,
    mcp: Option<McpWorkspaceBinding>,
) -> AcpResult<Arc<dyn FileBackend>> {
    if caps.v2 {
        if let Some(backend) = matching_mcp(&caps, workspace, mcp) {
            return Ok(backend);
        }
        return Ok(native_backend(workspace, false));
    }
    if caps.read && caps.write {
        let Some(peer) = caps.peer.clone() else {
            return Err(ProtocolError::invalid_params("no consistent file source"));
        };
        if !caps.has_session() {
            return Err(ProtocolError::invalid_params("no consistent file source"));
        }
        return Ok(Arc::new(ClientFileBackend::new(
            peer,
            caps.session_id.clone(),
            workspace.clone(),
            caps,
        )));
    }
    if caps.read || caps.write {
        if let Some(backend) = matching_mcp(&caps, workspace, mcp) {
            return Ok(backend);
        }
        return Ok(native_backend(workspace, true));
    }
    if let Some(backend) = matching_mcp(&caps, workspace, mcp) {
        return Ok(backend);
    }
    Ok(native_backend(workspace, false))
}

fn matching_mcp(
    caps: &FsCaps,
    workspace: &tools::WorkspaceIdentity,
    mcp: Option<McpWorkspaceBinding>,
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
    Some(Arc::new(backend))
}

fn native_backend(workspace: &tools::WorkspaceIdentity, disk_edit: bool) -> Arc<dyn FileBackend> {
    let lock = workspace_mutations().lock_for(&"native".to_string());
    let backend = NativeFileBackend::new(workspace.clone(), SessionPolicy::default(), lock);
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

fn snapshot_from_read(value: &Value) -> BackendResult<TextSnapshot> {
    let Some(text) = value.get("content").and_then(Value::as_str) else {
        return Err(BackendError::io("client read response is missing content"));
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
        BackendError::io(protocol_detail(&error))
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
    if error.code == ProtocolError::INVALID_PARAMS {
        BackendError::io(detail)
    } else if error.code == ProtocolError::RESOURCE_NOT_FOUND {
        BackendError::not_found(detail)
    } else {
        BackendError::commit_unknown(operation_id, owner.clone(), detail)
    }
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
