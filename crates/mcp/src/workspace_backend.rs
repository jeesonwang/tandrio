use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use base64::Engine as _;
use serde_json::{json, Value};
use tools::{
    BackendAuthorityId, BackendError, BackendOperationContext, BackendResult, DirectoryEntry,
    DirectoryEntryKind, FileBackend, FileIntent, PathIdentity, TextRevision, TextSnapshot,
    WriteGuarantee, WritePrecondition, WriteReceipt,
};

use crate::config::{McpServerConfig, McpServerRole};
use crate::interaction::McpSource;
use crate::transport::{McpMessageTransport, McpRpcError};

#[derive(Clone)]
pub struct McpWorkspaceBinding {
    pub namespace: String,
    pub read_method: String,
    pub write_method: String,
    pub directory_method: String,
    pub binary_method: String,
    pub metadata_method: String,
    pub revision_method: String,
    transport: Option<Arc<dyn McpMessageTransport>>,
    session_id: String,
}

impl McpWorkspaceBinding {
    pub fn new(
        namespace: impl Into<String>,
        read_method: impl Into<String>,
        write_method: impl Into<String>,
        directory_method: impl Into<String>,
        binary_method: impl Into<String>,
        metadata_method: impl Into<String>,
        revision_method: impl Into<String>,
    ) -> Self {
        Self {
            namespace: namespace.into(),
            read_method: read_method.into(),
            write_method: write_method.into(),
            directory_method: directory_method.into(),
            binary_method: binary_method.into(),
            metadata_method: metadata_method.into(),
            revision_method: revision_method.into(),
            transport: None,
            session_id: String::new(),
        }
    }

    pub fn with_transport(
        mut self,
        transport: Arc<dyn McpMessageTransport>,
        session_id: impl Into<String>,
    ) -> Self {
        self.session_id = session_id.into();
        self.transport = Some(transport);
        self
    }

    pub fn transport(&self) -> Option<Arc<dyn McpMessageTransport>> {
        self.transport.clone()
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Text read and write are both configured. An empty method is omitted.
    pub fn serves_text(&self) -> bool {
        !self.read_method.is_empty() && !self.write_method.is_empty()
    }
}

impl std::fmt::Debug for McpWorkspaceBinding {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("McpWorkspaceBinding")
            .field("namespace", &self.namespace)
            .field("read_method", &self.read_method)
            .field("write_method", &self.write_method)
            .field("directory_method", &self.directory_method)
            .field("binary_method", &self.binary_method)
            .field("metadata_method", &self.metadata_method)
            .field("revision_method", &self.revision_method)
            .field("has_transport", &self.transport.is_some())
            .finish()
    }
}

#[derive(Clone)]
pub struct McpRuntimeBinding {
    pub config: McpServerConfig,
    pub role: McpServerRole,
    pub transport: Option<Arc<dyn McpMessageTransport>>,
}

pub struct McpWorkspaceBackend {
    binding: McpWorkspaceBinding,
    transport: Arc<dyn McpMessageTransport>,
    source: McpSource,
    session_slot: Option<Arc<Mutex<String>>>,
}

impl McpWorkspaceBackend {
    pub fn new(
        binding: McpWorkspaceBinding,
        transport: Arc<dyn McpMessageTransport>,
        source: McpSource,
    ) -> Self {
        Self {
            binding,
            transport,
            source,
            session_slot: None,
        }
    }

    pub fn with_session_slot(mut self, slot: Arc<Mutex<String>>) -> Self {
        self.session_slot = Some(slot);
        self
    }

    fn session_id(&self) -> BackendResult<String> {
        if let Some(slot) = &self.session_slot {
            let id = slot.lock().expect("session").clone();
            if !id.is_empty() && id != "pending" {
                return Ok(id);
            }
        }
        if !self.source.session_id.is_empty() && self.source.session_id != "pending" {
            return Ok(self.source.session_id.clone());
        }
        Err(BackendError::denied("workspace session id is not bound"))
    }

    fn ensure_identity(&self, path: &PathIdentity) -> BackendResult<()> {
        if path.authority != self.authority() || path.namespace != self.binding.namespace {
            return Err(BackendError::denied(
                "path identity is not from this backend",
            ));
        }
        Ok(())
    }

    fn request_params(&self, session_id: &str, params: Value) -> Value {
        let mut body = match params {
            Value::Object(map) => map,
            _ => serde_json::Map::new(),
        };
        body.insert("namespace".into(), json!(self.binding.namespace));
        body.insert("sessionId".into(), json!(session_id));
        Value::Object(body)
    }

    async fn call(
        &self,
        method: &str,
        params: Value,
        op: &BackendOperationContext,
    ) -> BackendResult<Value> {
        if method.is_empty() {
            return Err(BackendError::unsupported("workspace method is omitted"));
        }
        if op.cancel.is_cancelled() {
            return Err(BackendError::cancelled_before_start());
        }
        let session_id = self.session_id()?;
        self.transport
            .request(
                method,
                Some(self.request_params(&session_id, params)),
                op.cancel.clone(),
            )
            .await
            .map_err(backend_rpc)
    }
}

#[async_trait]
impl FileBackend for McpWorkspaceBackend {
    fn authority(&self) -> BackendAuthorityId {
        format!("mcp:{}", self.binding.namespace)
    }

    async fn resolve(
        &self,
        path: &Path,
        intent: FileIntent,
        op: &BackendOperationContext,
    ) -> BackendResult<PathIdentity> {
        let value = self
            .call(
                &self.binding.metadata_method,
                json!({
                    "path": path_string(path),
                    "intent": match intent {
                        FileIntent::Read => "read",
                        FileIntent::Write => "write",
                    }
                }),
                op,
            )
            .await?;
        let verified = value
            .get("verified")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| BackendError::io("workspace metadata did not verify the path"))?
            .to_string();
        let logical = value
            .get("logicalPath")
            .or_else(|| value.get("logical_path"))
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .unwrap_or_else(|| path.to_path_buf());
        Ok(PathIdentity {
            authority: self.authority(),
            namespace: self.binding.namespace.clone(),
            logical_path: logical,
            verified,
        })
    }

    async fn read_text(
        &self,
        path: &PathIdentity,
        op: &BackendOperationContext,
    ) -> BackendResult<TextSnapshot> {
        self.ensure_identity(path)?;
        let value = self
            .call(
                &self.binding.read_method,
                json!({"path": path_string(&path.logical_path)}),
                op,
            )
            .await?;
        snapshot_from_value(&value)
    }

    async fn write_text(
        &self,
        path: &PathIdentity,
        text: &str,
        precondition: WritePrecondition,
        op: &BackendOperationContext,
    ) -> BackendResult<WriteReceipt> {
        if op.cancel.is_cancelled() {
            return Err(BackendError::cancelled_before_start());
        }
        self.ensure_identity(path)?;
        if self.binding.write_method.is_empty() {
            return Err(BackendError::unsupported(
                "workspace write method is omitted",
            ));
        }
        match &precondition {
            WritePrecondition::AtomicRevision(_) => {
                return Err(BackendError::unsupported(
                    "workspace revision method is not atomic CAS",
                ));
            }
            WritePrecondition::CheckRevision(expected) => {
                if self.binding.revision_method.is_empty() {
                    return Err(BackendError::unsupported(
                        "workspace revision method is omitted",
                    ));
                }
                let current = self
                    .call(
                        &self.binding.revision_method,
                        json!({"path": path_string(&path.logical_path)}),
                        op,
                    )
                    .await?;
                let token = current
                    .get("revision")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if token != expected.token {
                    return Err(BackendError::conflict(
                        "revision changed; preview and authorize again before writing",
                    ));
                }
            }
            WritePrecondition::None => {}
        }
        if op.cancel.is_cancelled() {
            return Err(BackendError::cancelled_before_start());
        }
        let local_id = next_write_operation_id();
        let session_id = self.session_id()?;
        let written = self
            .transport
            .request(
                &self.binding.write_method,
                Some(self.request_params(
                    &session_id,
                    json!({"path": path_string(&path.logical_path), "text": text}),
                )),
                op.cancel.clone(),
            )
            .await
            .map_err(|err| write_sent_error(err, op, &local_id))?;
        let operation_id = written
            .get("operationId")
            .or_else(|| written.get("operation_id"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .unwrap_or(local_id.as_str())
            .to_string();
        Ok(WriteReceipt {
            operation_id,
            after: snapshot_from_value(&written).ok(),
            guarantee: WriteGuarantee::BestEffort,
        })
    }

    async fn read_binary(
        &self,
        path: &PathIdentity,
        op: &BackendOperationContext,
    ) -> BackendResult<Vec<u8>> {
        self.ensure_identity(path)?;
        if self.binding.binary_method.is_empty() {
            return Err(BackendError::unsupported(
                "text read does not prove binary content",
            ));
        }
        let value = self
            .call(
                &self.binding.binary_method,
                json!({"path": path_string(&path.logical_path)}),
                op,
            )
            .await?;
        if value.get("missing").and_then(Value::as_bool) == Some(true) {
            return Err(BackendError::not_found("binary resource is missing"));
        }
        let encoded = value
            .get("bytes")
            .and_then(Value::as_str)
            .ok_or_else(|| BackendError::io("workspace binary response is missing bytes"))?;
        base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|_| BackendError::io("workspace binary response is not base64"))
    }

    async fn list_dir(
        &self,
        path: &PathIdentity,
        op: &BackendOperationContext,
    ) -> BackendResult<Vec<DirectoryEntry>> {
        self.ensure_identity(path)?;
        if self.binding.directory_method.is_empty() {
            return Err(BackendError::unsupported(
                "text read does not prove a directory",
            ));
        }
        let value = self
            .call(
                &self.binding.directory_method,
                json!({"path": path_string(&path.logical_path)}),
                op,
            )
            .await?;
        let entries = value
            .get("entries")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(entries
            .iter()
            .filter_map(|entry| {
                let path = entry.get("path").and_then(Value::as_str)?;
                let kind = match entry.get("kind").and_then(Value::as_str).unwrap_or("file") {
                    "directory" => DirectoryEntryKind::Directory,
                    "symlink" => DirectoryEntryKind::Symlink,
                    _ => DirectoryEntryKind::File,
                };
                Some(DirectoryEntry {
                    path: PathBuf::from(path),
                    kind,
                })
            })
            .collect())
    }
}

fn snapshot_from_value(value: &Value) -> BackendResult<TextSnapshot> {
    if value.get("missing").and_then(Value::as_bool) == Some(true) {
        return Ok(TextSnapshot::Missing);
    }
    let Some(text) = value.get("text").and_then(Value::as_str) else {
        return Err(BackendError::io("workspace snapshot is missing text"));
    };
    let Some(revision) = value.get("revision").and_then(Value::as_str) else {
        return Err(BackendError::io("workspace snapshot is missing revision"));
    };
    Ok(TextSnapshot::Present {
        text: text.to_string(),
        revision: TextRevision {
            token: revision.to_string(),
        },
    })
}

fn next_write_operation_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    format!("mcp-write-{}", NEXT.fetch_add(1, Ordering::Relaxed))
}

/// Local timeout, transport loss, and cancel after `request` returns do not
/// prove the server rejected the write. rmcp stringifies those as `-32603`
/// Display text or the local cancel code; a JSON-RPC error keeps its own
/// code and message.
fn rpc_outcome_unknown(err: &McpRpcError) -> bool {
    if err.code == -32800 {
        return true;
    }
    if err.code != -32603 {
        return false;
    }
    let message = err.message.as_str();
    message.starts_with("request timeout after ")
        || message.starts_with("Transport send error")
        || message == "Transport closed"
}

fn write_sent_error(
    err: McpRpcError,
    op: &BackendOperationContext,
    operation_id: &str,
) -> BackendError {
    if rpc_outcome_unknown(&err) {
        BackendError::commit_unknown(operation_id, op.owner.clone(), err.to_string())
    } else {
        backend_rpc(err)
    }
}

fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn backend_rpc(err: McpRpcError) -> BackendError {
    if err.code == -32800 {
        BackendError::cancelled()
    } else {
        BackendError::io(err.to_string())
    }
}
