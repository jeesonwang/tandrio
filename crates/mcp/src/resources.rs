use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use base64::Engine as _;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::catalog::resource_names;
use crate::config::McpServerRole;
use crate::interaction::McpSource;
use crate::transport::{McpMessageTransport, McpNotification, McpRpcError};

pub struct ScopedResourceAccess {
    pub session_id: String,
    pub servers: BTreeMap<String, (McpServerRole, Arc<dyn McpMessageTransport>)>,
}

#[async_trait]
impl McpResourceAccess for ScopedResourceAccess {
    async fn read(
        &self,
        server: &str,
        uri: &str,
        cancel: CancellationToken,
    ) -> Result<Vec<McpResourceContent>, McpRpcError> {
        self.delegate(server)?.read(server, uri, cancel).await
    }

    async fn list(
        &self,
        server: &str,
        cursor: Option<String>,
        cancel: CancellationToken,
    ) -> Result<McpResourcePage, McpRpcError> {
        self.delegate(server)?.list(server, cursor, cancel).await
    }

    async fn subscribe(
        &self,
        server: &str,
        uri: &str,
        cancel: CancellationToken,
    ) -> Result<McpResourceSubscription, McpRpcError> {
        self.delegate(server)?.subscribe(server, uri, cancel).await
    }
}

impl ScopedResourceAccess {
    fn delegate(&self, server: &str) -> Result<McpResourceService, McpRpcError> {
        let Some((role, transport)) = self.servers.get(server) else {
            return Err(McpRpcError::new(-32002, "unknown MCP server", None));
        };
        if *role != McpServerRole::ModelTools {
            return Err(McpRpcError::new(
                -32000,
                "server is not available to read_mcp_resource",
                None,
            ));
        }
        Ok(McpResourceService::new(
            Arc::clone(transport),
            McpSource {
                server: server.to_string(),
                session_id: self.session_id.clone(),
            },
        ))
    }
}

pub const MAX_RESOURCE_CONTENT_BYTES: usize = 512 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpResourceDescriptor {
    pub uri: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpResourcePage {
    pub resources: Vec<McpResourceDescriptor>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpResourceContent {
    Text {
        uri: String,
        mime: Option<String>,
        text: String,
    },
    Blob {
        uri: String,
        mime: Option<String>,
        bytes: Vec<u8>,
    },
}

pub struct McpResourceSubscription {
    pub server: String,
    pub uri: String,
    stop: CancellationToken,
}

impl McpResourceSubscription {
    pub fn is_stopped(&self) -> bool {
        self.stop.is_cancelled()
    }
}

#[async_trait]
pub trait McpResourceAccess: Send + Sync {
    async fn read(
        &self,
        server: &str,
        uri: &str,
        cancel: CancellationToken,
    ) -> Result<Vec<McpResourceContent>, McpRpcError>;

    async fn list(
        &self,
        server: &str,
        cursor: Option<String>,
        cancel: CancellationToken,
    ) -> Result<McpResourcePage, McpRpcError>;

    async fn subscribe(
        &self,
        server: &str,
        uri: &str,
        cancel: CancellationToken,
    ) -> Result<McpResourceSubscription, McpRpcError>;
}

pub struct McpResourceService {
    transport: Arc<dyn McpMessageTransport>,
    source: McpSource,
    blob_budget: usize,
}

impl McpResourceService {
    pub fn new(transport: Arc<dyn McpMessageTransport>, source: McpSource) -> Self {
        Self {
            transport,
            source,
            blob_budget: MAX_RESOURCE_CONTENT_BYTES,
        }
    }

    pub fn with_blob_budget(mut self, blob_budget: usize) -> Self {
        self.blob_budget = blob_budget;
        self
    }

    pub fn source(&self) -> &McpSource {
        &self.source
    }

    fn bound(&self, server: &str, cancel: &CancellationToken) -> Result<(), McpRpcError> {
        if cancel.is_cancelled() {
            return Err(McpRpcError::cancelled());
        }
        if server != self.source.server {
            return Err(McpRpcError::new(
                -32602,
                "resource server does not match the bound source",
                None,
            ));
        }
        Ok(())
    }
}

#[async_trait]
impl McpResourceAccess for McpResourceService {
    async fn read(
        &self,
        server: &str,
        uri: &str,
        cancel: CancellationToken,
    ) -> Result<Vec<McpResourceContent>, McpRpcError> {
        self.bound(server, &cancel)?;
        // The URI is an MCP resource identifier, never a URL to download.
        let value = self
            .transport
            .request(
                "resources/read",
                Some(serde_json::json!({"uri": uri})),
                cancel,
            )
            .await?;
        decode_contents(&value, self.blob_budget)
    }

    async fn list(
        &self,
        server: &str,
        cursor: Option<String>,
        cancel: CancellationToken,
    ) -> Result<McpResourcePage, McpRpcError> {
        self.bound(server, &cancel)?;
        let mut params = serde_json::Map::new();
        if let Some(cursor) = cursor {
            params.insert("cursor".into(), Value::String(cursor));
        }
        let value = self
            .transport
            .request("resources/list", Some(Value::Object(params)), cancel)
            .await?;
        Ok(page_from_value(&value))
    }

    async fn subscribe(
        &self,
        server: &str,
        uri: &str,
        cancel: CancellationToken,
    ) -> Result<McpResourceSubscription, McpRpcError> {
        self.bound(server, &cancel)?;
        self.transport
            .request(
                "resources/subscribe",
                Some(serde_json::json!({"uri": uri})),
                cancel.clone(),
            )
            .await?;
        let stop = cancel.child_token();
        let transport = Arc::clone(&self.transport);
        let uri_owned = uri.to_string();
        let watch = stop.clone();
        tokio::spawn(async move {
            watch.cancelled().await;
            let _ = transport
                .request(
                    "resources/unsubscribe",
                    Some(serde_json::json!({"uri": uri_owned})),
                    CancellationToken::new(),
                )
                .await;
        });
        Ok(McpResourceSubscription {
            server: server.to_string(),
            uri: uri.to_string(),
            stop,
        })
    }
}

const MAX_CATALOG_RESOURCE_UPDATES: usize = 256;

pub struct McpResourceCatalog {
    access: Arc<dyn McpResourceAccess>,
    resources: Mutex<Vec<McpResourceDescriptor>>,
    dirty: AtomicBool,
    updates: Mutex<VecDeque<String>>,
}

impl McpResourceCatalog {
    pub fn new(access: Arc<dyn McpResourceAccess>) -> Self {
        Self {
            access,
            resources: Mutex::new(Vec::new()),
            dirty: AtomicBool::new(false),
            updates: Mutex::new(VecDeque::new()),
        }
    }

    pub async fn refresh(
        &self,
        server: &str,
        cancel: CancellationToken,
    ) -> Result<(), McpRpcError> {
        let page = self.access.list(server, None, cancel).await?;
        *self.resources.lock().unwrap_or_else(|err| err.into_inner()) = page.resources;
        self.dirty.store(false, Ordering::SeqCst);
        Ok(())
    }

    pub fn resources(&self) -> Vec<McpResourceDescriptor> {
        self.resources
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::SeqCst)
    }

    pub fn updates(&self) -> Vec<String> {
        self.updates
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    pub fn apply_notification(&self, note: &McpNotification) {
        match note.method.as_str() {
            "notifications/resources/list_changed" => {
                self.dirty.store(true, Ordering::SeqCst);
            }
            "notifications/resources/updated" => {
                if let Some(uri) = note
                    .params
                    .as_ref()
                    .and_then(|params| params.get("uri"))
                    .and_then(Value::as_str)
                {
                    let mut updates = self.updates.lock().unwrap_or_else(|err| err.into_inner());
                    if updates.len() >= MAX_CATALOG_RESOURCE_UPDATES {
                        updates.pop_front();
                    }
                    updates.push_back(uri.to_string());
                }
            }
            _ => {}
        }
    }
}

fn page_from_value(value: &Value) -> McpResourcePage {
    let resources = value
        .get("resources")
        .and_then(Value::as_array)
        .map(|items| {
            resource_names(items)
                .into_iter()
                .map(|(uri, name)| McpResourceDescriptor { uri, name })
                .collect()
        })
        .unwrap_or_default();
    let next_cursor = value
        .get("nextCursor")
        .or_else(|| value.get("next_cursor"))
        .and_then(Value::as_str)
        .map(str::to_string);
    McpResourcePage {
        resources,
        next_cursor,
    }
}

fn decode_contents(value: &Value, budget: usize) -> Result<Vec<McpResourceContent>, McpRpcError> {
    let Some(items) = value.get("contents").and_then(Value::as_array) else {
        return Err(McpRpcError::new(
            -32602,
            "resources/read response is missing contents",
            None,
        ));
    };
    let mut out = Vec::new();
    for item in items {
        let uri = item
            .get("uri")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let mime = item
            .get("mimeType")
            .or_else(|| item.get("mime_type"))
            .and_then(Value::as_str)
            .map(str::to_string);
        if let Some(text) = item.get("text").and_then(Value::as_str) {
            out.push(McpResourceContent::Text {
                uri,
                mime,
                text: text.to_string(),
            });
            continue;
        }
        if let Some(blob) = item.get("blob").and_then(Value::as_str) {
            let bytes = decode_blob(blob, budget)?;
            out.push(McpResourceContent::Blob { uri, mime, bytes });
        }
    }
    Ok(out)
}

fn decode_blob(blob: &str, budget: usize) -> Result<Vec<u8>, McpRpcError> {
    if base64::decoded_len_estimate(blob.len()) > budget {
        return Err(McpRpcError::new(
            -32602,
            format!("blob exceeds content budget of {budget} bytes"),
            None,
        ));
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(blob)
        .map_err(|_| McpRpcError::new(-32602, "resource blob is not base64", None))?;
    if bytes.len() > budget {
        return Err(McpRpcError::new(
            -32602,
            format!("blob exceeds content budget of {budget} bytes"),
            None,
        ));
    }
    Ok(bytes)
}
