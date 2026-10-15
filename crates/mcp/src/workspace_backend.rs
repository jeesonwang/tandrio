use std::path::{Path, PathBuf};
use std::sync::Arc;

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpWorkspaceBinding {
    pub namespace: String,
    pub read_method: String,
    pub write_method: String,
    pub directory_method: String,
    pub binary_method: String,
    pub metadata_method: String,
    pub revision_method: String,
}

pub struct McpRuntimeBinding {
    pub config: McpServerConfig,
    pub role: McpServerRole,
    pub transport: Option<Arc<dyn McpMessageTransport>>,
}

pub struct McpWorkspaceBackend {
    binding: McpWorkspaceBinding,
    transport: Arc<dyn McpMessageTransport>,
    source: McpSource,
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
        }
    }

    async fn call(
        &self,
        method: &str,
        params: Value,
        op: &BackendOperationContext,
    ) -> BackendResult<Value> {
        if op.cancel.is_cancelled() {
            return Err(BackendError::cancelled_before_start());
        }
        let mut body = match params {
            Value::Object(map) => map,
            _ => serde_json::Map::new(),
        };
        body.insert("namespace".into(), json!(self.binding.namespace));
        body.insert("sessionId".into(), json!(self.source.session_id));
        self.transport
            .request(method, Some(Value::Object(body)), op.cancel.clone())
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
        let value = self
            .call(
                &self.binding.read_method,
                json!({"path": path_string(&path.logical_path)}),
                op,
            )
            .await?;
        Ok(snapshot_from_value(&value))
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
        match &precondition {
            WritePrecondition::AtomicRevision(_) => {
                return Err(BackendError::unsupported(
                    "workspace revision method is not atomic CAS",
                ));
            }
            WritePrecondition::CheckRevision(expected) => {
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
        let written = self
            .call(
                &self.binding.write_method,
                json!({"path": path_string(&path.logical_path), "text": text}),
                op,
            )
            .await?;
        let operation_id = written
            .get("operationId")
            .or_else(|| written.get("operation_id"))
            .and_then(Value::as_str)
            .unwrap_or("mcp-write")
            .to_string();
        Ok(WriteReceipt {
            operation_id,
            after: Some(snapshot_from_value(&written)),
            guarantee: WriteGuarantee::BestEffort,
        })
    }

    async fn read_binary(
        &self,
        path: &PathIdentity,
        op: &BackendOperationContext,
    ) -> BackendResult<Vec<u8>> {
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

fn snapshot_from_value(value: &Value) -> TextSnapshot {
    if value.get("missing").and_then(Value::as_bool) == Some(true) {
        return TextSnapshot::Missing;
    }
    if value.get("text").is_none() && value.get("revision").is_none() {
        return TextSnapshot::Missing;
    }
    TextSnapshot::Present {
        text: value
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        revision: TextRevision {
            token: value
                .get("revision")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        },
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
