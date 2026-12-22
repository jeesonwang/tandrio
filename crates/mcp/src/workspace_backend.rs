use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use base64::Engine as _;
use serde_json::{json, Value};
use tools::{
    workspace_mutations, BackendAuthorityId, BackendError, BackendOperationContext, BackendResult,
    DirectoryEntry, DirectoryEntryKind, FileBackend, FileIntent, PathIdentity, TextRevision,
    TextSnapshot, WriteGuarantee, WritePrecondition, WriteReceipt,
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
    disk_edit: bool,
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
            disk_edit: false,
        }
    }

    pub fn with_session_slot(mut self, slot: Arc<Mutex<String>>) -> Self {
        self.session_slot = Some(slot);
        self
    }

    pub fn with_disk_edit(mut self) -> Self {
        self.disk_edit = true;
        self
    }

    fn session_id(&self) -> Result<String, Box<BackendError>> {
        if let Some(slot) = &self.session_slot {
            let id = slot.lock().expect("session").clone();
            if !id.is_empty() && id != "pending" {
                return Ok(id);
            }
        }
        if !self.source.session_id.is_empty() && self.source.session_id != "pending" {
            return Ok(self.source.session_id.clone());
        }
        Err(BackendError::denied("workspace session id is not bound").into())
    }

    fn ensure_identity(&self, path: &PathIdentity) -> Result<(), Box<BackendError>> {
        if path.authority != self.authority() || path.namespace != self.binding.namespace {
            return Err(BackendError::denied("path identity is not from this backend").into());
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
    ) -> Result<Value, Box<BackendError>> {
        if method.is_empty() {
            return Err(BackendError::unsupported("workspace method is omitted").into());
        }
        if op.cancel.is_cancelled() {
            return Err(BackendError::cancelled_before_start().into());
        }
        let session_id = self.session_id()?;
        let value = self
            .transport
            .request(
                method,
                Some(self.request_params(&session_id, params)),
                op.cancel.clone(),
            )
            .await
            .map_err(|err| Box::new(backend_rpc(err)))?;
        if has_failure_indicator(&value) {
            return Err(BackendError::io("workspace response contains a failure indicator").into());
        }
        Ok(value)
    }
}

#[async_trait]
impl FileBackend for McpWorkspaceBackend {
    fn authority(&self) -> BackendAuthorityId {
        format!("mcp:{}", self.binding.namespace)
    }

    fn disk_edit(&self) -> bool {
        self.disk_edit
    }

    fn supports_conditional_create(&self) -> bool {
        !self.binding.write_method.is_empty()
            && (!self.binding.revision_method.is_empty() || !self.binding.read_method.is_empty())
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
        snapshot_from_value(&value).map_err(BackendError::from)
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
            WritePrecondition::CreateIfAbsent
                if self.binding.revision_method.is_empty()
                    && self.binding.read_method.is_empty() =>
            {
                return Err(BackendError::unsupported(
                    "workspace revision and read methods are omitted",
                ));
            }
            WritePrecondition::AtomicRevision(_) => {
                return Err(BackendError::unsupported(
                    "workspace revision method is not atomic CAS",
                ));
            }
            WritePrecondition::CheckRevision(_) if self.binding.revision_method.is_empty() => {
                return Err(BackendError::unsupported(
                    "workspace revision method is omitted",
                ));
            }
            _ => {}
        }
        let local_id = next_write_operation_id();
        let session_id = self.session_id()?;
        let authority = self.authority();
        let mut tracked = workspace_mutations()
            .try_begin_tracked_write(&authority, &path.logical_path, &local_id, &op.owner)
            .ok_or_else(|| {
                BackendError::conflict("workspace path has an active or unconfirmed write")
            })?;
        match &precondition {
            WritePrecondition::CreateIfAbsent => {
                if !self.binding.revision_method.is_empty() {
                    let current = self
                        .call(
                            &self.binding.revision_method,
                            json!({"path": path_string(&path.logical_path)}),
                            op,
                        )
                        .await
                        .map_err(|error| {
                            if error.kind() == tools::BackendErrorKind::Cancelled {
                                BackendError::cancelled_before_start()
                            } else {
                                *error
                            }
                        })?;
                    match current.get("missing") {
                        Some(Value::Bool(true)) => {
                            if !current.get("revision").is_none_or(Value::is_null) {
                                return Err(BackendError::io(
                                    "workspace revision response contradicts missing flag",
                                ));
                            }
                        }
                        None | Some(Value::Bool(false)) => {
                            return Err(BackendError::conflict(
                                "file already exists; read it before overwriting",
                            ));
                        }
                        Some(_) => {
                            return Err(BackendError::io(
                                "workspace revision missing flag is not boolean",
                            ))
                        }
                    }
                } else {
                    let current = self.read_text(path, op).await.map_err(|error| {
                        if error.kind() == tools::BackendErrorKind::Cancelled {
                            BackendError::cancelled_before_start()
                        } else {
                            error
                        }
                    })?;
                    match current {
                        TextSnapshot::Missing => {}
                        TextSnapshot::Present { .. } => {
                            return Err(BackendError::conflict(
                                "file already exists; read it before overwriting",
                            ));
                        }
                    }
                }
            }
            WritePrecondition::CheckRevision(expected) => {
                let current = self
                    .call(
                        &self.binding.revision_method,
                        json!({"path": path_string(&path.logical_path)}),
                        op,
                    )
                    .await
                    .map_err(|error| {
                        if error.kind() == tools::BackendErrorKind::Cancelled {
                            BackendError::cancelled_before_start()
                        } else {
                            *error
                        }
                    })?;
                match current.get("missing") {
                    None | Some(Value::Bool(false)) => {}
                    Some(Value::Bool(true)) => {
                        return Err(BackendError::io(
                            "workspace revision response reports a missing file",
                        ));
                    }
                    Some(_) => {
                        return Err(BackendError::io(
                            "workspace revision missing flag is not boolean",
                        ))
                    }
                }
                let token = current
                    .get("revision")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        BackendError::io("workspace revision response is missing revision")
                    })?;
                if token != expected.token {
                    return Err(BackendError::conflict(
                        "revision changed on disk; re-read with read_file and revise the change before retrying",
                    ));
                }
            }
            WritePrecondition::AtomicRevision(_) | WritePrecondition::None => {}
        }
        if op.cancel.is_cancelled() {
            return Err(BackendError::cancelled_before_start());
        }
        if !tracked.mark_sent() {
            return Err(BackendError::conflict("workspace write admission was lost"));
        }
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
        let camel_id = written.get("operationId");
        let snake_id = written.get("operation_id");
        let operation_id = match (camel_id, snake_id) {
            (Some(Value::String(id)), None) | (None, Some(Value::String(id)))
                if !id.trim().is_empty() =>
            {
                Some(id)
            }
            (Some(Value::String(first)), Some(Value::String(second)))
                if first == second && !first.trim().is_empty() =>
            {
                Some(first)
            }
            _ => None,
        };
        let operation_id = operation_id
            .filter(|_| !has_failure_indicator(&written))
            .ok_or_else(|| {
                BackendError::commit_unknown(
                    &local_id,
                    op.owner.clone(),
                    "workspace write returned an invalid receipt",
                )
                .with_untrusted_detail()
                .with_quarantine_recorded()
            })?
            .to_string();
        if !tracked.confirm() {
            workspace_mutations().note_unconfirmed(
                &authority,
                &path.logical_path,
                &local_id,
                &op.owner,
            );
            return Err(BackendError::commit_unknown(
                &local_id,
                op.owner.clone(),
                "workspace write receipt could not settle its admission",
            )
            .with_untrusted_detail()
            .with_quarantine_recorded());
        }
        let after = if written
            .get("missing")
            .is_some_and(|missing| !missing.is_boolean())
        {
            None
        } else {
            snapshot_from_value(&written).ok()
        };
        let after_invalid = after.is_none()
            && ["text", "revision", "missing"]
                .iter()
                .any(|key| written.get(key).is_some());
        Ok(WriteReceipt {
            operation_id,
            after,
            after_invalid,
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
        match value.get("missing") {
            Some(Value::Bool(true)) => {
                if value.get("bytes").is_some_and(|v| !v.is_null()) {
                    return Err(BackendError::io(
                        "workspace binary response contradicts missing flag",
                    ));
                }
                return Err(BackendError::not_found("binary resource is missing"));
            }
            None | Some(Value::Bool(false)) => {}
            Some(_) => {
                return Err(BackendError::io(
                    "workspace binary missing flag is not boolean",
                ));
            }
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
        directory_entries_from_value(&value, &path.logical_path).map_err(|err| *err)
    }
}

fn directory_entries_from_value(
    value: &Value,
    logical_path: &Path,
) -> Result<Vec<DirectoryEntry>, Box<BackendError>> {
    match value.get("missing") {
        Some(Value::Bool(true)) => {
            let valid_empty = match value.get("entries") {
                None | Some(Value::Null) => true,
                Some(Value::Array(arr)) => arr.is_empty(),
                Some(_) => false,
            };
            if !valid_empty {
                return Err(Box::new(BackendError::io(
                    "workspace directory response contradicts missing flag",
                )));
            }
            return Err(Box::new(BackendError::not_found(
                "directory resource is missing",
            )));
        }
        None | Some(Value::Bool(false)) => {}
        Some(_) => {
            return Err(Box::new(BackendError::io(
                "workspace directory missing flag is not boolean",
            )));
        }
    }
    let entries = value
        .get("entries")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            Box::new(BackendError::io(
                "workspace directory response is missing entries",
            ))
        })?;
    let parent = tools::logical_workspace_path(Path::new("."), logical_path);
    let mut seen = HashSet::new();
    entries
        .iter()
        .map(|entry| {
            let raw = entry
                .get("path")
                .and_then(Value::as_str)
                .filter(|path| !path.is_empty())
                .ok_or_else(|| {
                    Box::new(BackendError::io(
                        "workspace directory entry is missing a path",
                    ))
                })?;
            let raw = Path::new(raw);
            if raw
                .components()
                .any(|part| matches!(part, Component::ParentDir))
            {
                return Err(Box::new(BackendError::io(
                    "workspace directory entry is not a direct child",
                )));
            }
            let child = tools::logical_workspace_path(&parent, raw);
            if child.parent() != Some(parent.as_path()) || !seen.insert(child.clone()) {
                return Err(Box::new(BackendError::io(
                    "workspace directory entry is not a unique direct child",
                )));
            }
            let kind = match entry.get("kind").and_then(Value::as_str) {
                Some("file") => DirectoryEntryKind::File,
                Some("directory") => DirectoryEntryKind::Directory,
                Some("symlink") => DirectoryEntryKind::Symlink,
                _ => {
                    return Err(Box::new(BackendError::io(
                        "workspace directory entry has an unknown kind",
                    )))
                }
            };
            Ok(DirectoryEntry { path: child, kind })
        })
        .collect()
}

// Custom workspace results must not claim success and failure at once.
fn has_failure_indicator(value: &Value) -> bool {
    value.get("error").is_some_and(|error| !error.is_null())
        || value
            .get("isError")
            .is_some_and(|error| error.as_bool() != Some(false))
}

fn snapshot_from_value(value: &Value) -> Result<TextSnapshot, Box<BackendError>> {
    match value.get("missing") {
        Some(Value::Bool(true)) => {
            if value.get("text").is_some_and(|v| !v.is_null())
                || value.get("revision").is_some_and(|v| !v.is_null())
            {
                return Err(Box::new(BackendError::io(
                    "workspace snapshot response contradicts missing flag",
                )));
            }
            return Ok(TextSnapshot::Missing);
        }
        None | Some(Value::Bool(false)) => {}
        Some(_) => {
            return Err(Box::new(BackendError::io(
                "workspace snapshot missing flag is not boolean",
            )));
        }
    }
    let Some(text) = value.get("text").and_then(Value::as_str) else {
        return Err(BackendError::io("workspace snapshot is missing text").into());
    };
    let Some(revision) = value.get("revision").and_then(Value::as_str) else {
        return Err(BackendError::io("workspace snapshot is missing revision").into());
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

/// Once the write transport is called, neither the generic RPC code nor
/// free-form message proves that the server did not already change the file.
fn write_sent_error(
    err: McpRpcError,
    op: &BackendOperationContext,
    operation_id: &str,
) -> BackendError {
    BackendError::commit_unknown(operation_id, op.owner.clone(), err.to_string())
        .with_untrusted_detail()
        .with_quarantine_recorded()
}

fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn backend_rpc(err: McpRpcError) -> BackendError {
    if err.code == -32800 {
        BackendError::cancelled()
    } else {
        BackendError::io(err.to_string()).with_untrusted_detail()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_entries_from_value_maps_missing_sentinel_to_not_found() {
        let err = directory_entries_from_value(
            &json!({"missing": true}),
            Path::new("/remote/ws/.agents/skills"),
        )
        .unwrap_err();
        assert_eq!(err.kind(), tools::BackendErrorKind::NotFound);
    }

    #[test]
    fn missing_sentinel_rejects_non_bool_and_contradictory_payloads() {
        let path = Path::new("/remote/ws/file.txt");
        let empty_missing =
            directory_entries_from_value(&json!({"missing": true, "entries": []}), path)
                .unwrap_err();
        assert_eq!(empty_missing.kind(), tools::BackendErrorKind::NotFound);

        for bad in [
            json!({"missing": "true", "entries": []}),
            json!({"missing": 1, "entries": []}),
            json!({"missing": true, "entries": [{"path": "/remote/ws/a", "kind": "file"}]}),
        ] {
            let err = directory_entries_from_value(&bad, path).unwrap_err();
            assert_ne!(err.kind(), tools::BackendErrorKind::NotFound, "{bad}");
        }

        for bad in [
            json!({"missing": "true", "text": "ok", "revision": "r1"}),
            json!({"missing": 1, "text": "ok", "revision": "r1"}),
            json!({"missing": true, "text": "ok"}),
            json!({"missing": true, "revision": "r1"}),
        ] {
            let err = snapshot_from_value(&bad).unwrap_err();
            assert_ne!(err.kind(), tools::BackendErrorKind::NotFound, "{bad}");
        }
    }
}
