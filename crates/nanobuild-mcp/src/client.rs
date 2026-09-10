use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use nanobuild_tools::{RegisteredTool, RegistrationAccess, ToolOrigin};
use rmcp::model::{
    CallToolRequest, CallToolRequestParams, CancelledNotification, CancelledNotificationParam,
    ClientInfo, ClientRequest, Implementation, ServerResult,
};
use rmcp::service::{NotificationContext, PeerRequestOptions, RoleClient, RunningService};
use rmcp::{ClientHandler, ServiceExt};
use tokio::sync::{watch, Mutex};
use tokio_util::sync::CancellationToken;

use crate::adapter::McpToolAdapter;
use crate::catalog::{list_server_tools, map_service_error, CatalogEntry, IngestedTools};
use crate::config::{
    config_fingerprint, resolve_env_vars, resolve_http_config, McpError, McpServerConfig,
    ResolvedHttpConfig, ResolvedSecrets,
};
use crate::http::{classify_http_init, http_transport};
use crate::names::qualified_name;
use crate::stdio::{classify_transport, spawn_stdio, ProcessGuard, StderrTail};

struct ListChangedHandler {
    tx: watch::Sender<u64>,
}

impl ClientHandler for ListChangedHandler {
    fn get_info(&self) -> ClientInfo {
        ClientInfo::new(
            Default::default(),
            Implementation::new("nanobuild", env!("CARGO_PKG_VERSION")),
        )
    }

    fn on_tool_list_changed(
        &self,
        _context: NotificationContext<RoleClient>,
    ) -> impl Future<Output = ()> + Send + '_ {
        self.tx
            .send_modify(|value| *value = value.saturating_add(1));
        std::future::ready(())
    }
}

pub struct McpClient {
    name: String,
    fingerprint: String,
    enabled: bool,
    peer: rmcp::service::Peer<RoleClient>,
    service: Mutex<Option<RunningService<RoleClient, ListChangedHandler>>>,
    list_changed: watch::Sender<u64>,
    tools: std::sync::Mutex<Vec<CatalogEntry>>,
    catalog_diagnostics: std::sync::Mutex<Vec<String>>,
    tool_timeout: Duration,
    startup_timeout: Duration,
    lifetime: CancellationToken,
    exceeded: Arc<AtomicBool>,
    stderr: Arc<StderrTail>,
    pid: u32,
    guard: Option<Arc<ProcessGuard>>,
    transport_kind: &'static str,
}

impl fmt::Debug for McpClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpClient")
            .field("name", &self.name)
            .field("enabled", &self.enabled)
            .field(
                "tool_count",
                &self
                    .tools
                    .lock()
                    .unwrap_or_else(|err| err.into_inner())
                    .len(),
            )
            .field("pid", &self.pid)
            .finish_non_exhaustive()
    }
}

impl McpClient {
    pub async fn connect(
        config: McpServerConfig,
        cwd: PathBuf,
        lifetime: CancellationToken,
    ) -> Result<Arc<Self>, McpError> {
        config.validate()?;
        if config.url.is_some() {
            let resolved = resolve_http_config(&config, |key| std::env::var(key).ok())?;
            let secrets = ResolvedSecrets {
                env_vars_resolved: BTreeMap::new(),
                bearer_value: resolved.bearer_value().map(str::to_owned),
            };
            let fingerprint = config_fingerprint(&config, &secrets);
            return connect_http(config, lifetime, resolved, fingerprint).await;
        }
        let resolved = resolve_env_vars(&config)?;
        let fingerprint = config_fingerprint(&config, &resolved);
        connect_stdio(config, cwd, lifetime, resolved, fingerprint).await
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn registrations(self: &Arc<Self>) -> Result<Vec<RegisteredTool>, McpError> {
        let tools = self.tools.lock().unwrap_or_else(|err| err.into_inner());
        self.registrations_from(&tools)
    }

    pub fn catalog_diagnostics(&self) -> Vec<String> {
        self.catalog_diagnostics
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    fn registrations_from(
        self: &Arc<Self>,
        tools: &[CatalogEntry],
    ) -> Result<Vec<RegisteredTool>, McpError> {
        let mut out = Vec::with_capacity(tools.len());
        for entry in tools {
            let qualified = qualified_name(&self.name, &entry.raw_name)?;
            out.push(RegisteredTool {
                tool: Arc::new(McpToolAdapter::new(
                    qualified,
                    self.name.clone(),
                    entry.raw_name.clone(),
                    entry.description.clone(),
                    entry.schema.clone(),
                    Arc::clone(self),
                )),
                origin: ToolOrigin::Mcp {
                    server: self.name.clone(),
                    tool: entry.raw_name.clone(),
                    config_fingerprint: self.fingerprint.clone(),
                },
                access: RegistrationAccess::Mcp,
            });
        }
        Ok(out)
    }

    pub async fn refresh_tools(self: &Arc<Self>) -> Result<Vec<RegisteredTool>, McpError> {
        self.refresh_tools_with_cancel(&self.lifetime).await
    }

    pub async fn refresh_tools_with_cancel(
        self: &Arc<Self>,
        cancel: &CancellationToken,
    ) -> Result<Vec<RegisteredTool>, McpError> {
        if self.lifetime.is_cancelled() || cancel.is_cancelled() {
            return Err(McpError::Cancelled);
        }
        let deadline = Instant::now() + self.startup_timeout;
        let catalog = list_server_tools(&self.name, &self.peer, deadline, cancel).await;
        let catalog = match catalog {
            Ok(catalog) => catalog,
            Err(_) if self.limit_exceeded() => {
                return Err(McpError::CatalogLimit(
                    "RPC message exceeds 8 MiB before decode".into(),
                ));
            }
            Err(err) => return Err(err),
        };
        self.store_catalog(catalog);
        self.registrations()
    }

    pub async fn call(
        &self,
        raw_name: &str,
        args: serde_json::Value,
        cancel: CancellationToken,
    ) -> Result<rmcp::model::CallToolResult, McpError> {
        if self.lifetime.is_cancelled() || cancel.is_cancelled() {
            return Err(McpError::Cancelled);
        }
        let arguments = match args {
            serde_json::Value::Null => None,
            serde_json::Value::Object(map) => Some(map),
            other => {
                return Err(McpError::InvalidCatalog(format!(
                    "MCP tool arguments must be a JSON object, got {other}"
                )));
            }
        };
        let mut params = CallToolRequestParams::new(raw_name.to_string());
        params.arguments = arguments;
        let handle = self
            .peer
            .send_cancellable_request(
                ClientRequest::CallToolRequest(CallToolRequest::new(params)),
                PeerRequestOptions::with_timeout(self.tool_timeout),
            )
            .await
            .map_err(|err| map_service_error(self.limit_exceeded(), err))?;
        let peer = handle.peer.clone();
        let request_id = handle.id.clone();
        let outcome = tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            _ = self.lifetime.cancelled() => None,
            result = handle.await_response() => Some(result),
        };
        match outcome {
            Some(Ok(ServerResult::CallToolResult(value))) => Ok(value),
            Some(Ok(_)) => Err(McpError::Transport("unexpected tools/call response".into())),
            Some(Err(err)) => Err(map_service_error(self.limit_exceeded(), err)),
            None => {
                tokio::spawn(async move {
                    notify_request_cancelled(&peer, request_id, "cancelled").await;
                });
                Err(McpError::Cancelled)
            }
        }
    }

    pub fn list_changed(&self) -> watch::Receiver<u64> {
        self.list_changed.subscribe()
    }

    pub fn list_changed_generation(&self) -> u64 {
        *self.list_changed.borrow()
    }

    pub async fn shutdown(&self) -> Result<(), McpError> {
        self.lifetime.cancel();
        if let Some(mut service) = self.service.lock().await.take() {
            let _ = service
                .close_with_timeout(Duration::from_secs(crate::SHUTDOWN_GRACE_SECS))
                .await;
        }
        if let Some(guard) = &self.guard {
            guard.reap().await;
        }
        Ok(())
    }

    pub fn child_pid(&self) -> u32 {
        self.pid
    }

    pub fn status_summary(&self) -> String {
        format!(
            "mcp {} {} tools={}",
            self.name,
            self.transport_kind,
            self.tools
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .len()
        )
    }

    pub fn stderr_tail(&self) -> String {
        self.stderr.snapshot()
    }

    fn limit_exceeded(&self) -> bool {
        self.exceeded.load(Ordering::SeqCst)
    }

    fn store_catalog(&self, catalog: IngestedTools) {
        *self.tools.lock().unwrap_or_else(|err| err.into_inner()) = catalog.entries;
        *self
            .catalog_diagnostics
            .lock()
            .unwrap_or_else(|err| err.into_inner()) = catalog.diagnostics;
    }
}

async fn connect_stdio(
    config: McpServerConfig,
    cwd: PathBuf,
    lifetime: CancellationToken,
    resolved: ResolvedSecrets,
    fingerprint: String,
) -> Result<Arc<McpClient>, McpError> {
    let spawned = spawn_stdio(&config, &cwd, &resolved)?;
    let exceeded_flag = spawned.exceeded;
    let stderr = spawned.stderr;
    let pid = spawned.pid;
    let guard = spawned.guard;
    let (list_changed, _) = watch::channel(0u64);
    let handler = ListChangedHandler {
        tx: list_changed.clone(),
    };
    let startup = Duration::from_secs(config.startup_timeout_sec);
    let deadline = Instant::now() + startup;
    let serve = handler.serve_with_ct(spawned.transport, lifetime.clone());
    let outcome = tokio::select! {
        biased;
        _ = lifetime.cancelled() => Err(McpError::Cancelled),
        result = tokio::time::timeout(startup, serve) => {
            match result {
                Ok(Ok(service)) => Ok(service),
                Ok(Err(err)) => Err(classify_transport(
                    exceeded_flag.load(Ordering::SeqCst),
                    err,
                )),
                Err(_) => Err(McpError::Timeout),
            }
        }
    };
    let service = match outcome {
        Ok(service) => service,
        Err(err) => {
            guard.reap().await;
            return Err(err);
        }
    };

    let catalog = tokio::select! {
        biased;
        _ = lifetime.cancelled() => Err(McpError::Cancelled),
        result = list_server_tools(&config.name, service.peer(), deadline, &lifetime) => result,
    };
    let catalog = match catalog {
        Ok(catalog) => catalog,
        Err(err) => {
            let mut service = service;
            let _ = service
                .close_with_timeout(Duration::from_secs(crate::SHUTDOWN_GRACE_SECS))
                .await;
            guard.reap().await;
            return Err(if exceeded_flag.load(Ordering::SeqCst) {
                McpError::CatalogLimit("RPC message exceeds 8 MiB before decode".into())
            } else {
                err
            });
        }
    };

    Ok(Arc::new(McpClient {
        name: config.name,
        fingerprint,
        enabled: config.enabled,
        peer: service.peer().clone(),
        service: Mutex::new(Some(service)),
        list_changed,
        tools: std::sync::Mutex::new(catalog.entries),
        catalog_diagnostics: std::sync::Mutex::new(catalog.diagnostics),
        tool_timeout: Duration::from_secs(config.tool_timeout_sec),
        startup_timeout: startup,
        lifetime,
        exceeded: exceeded_flag,
        stderr,
        pid,
        guard: Some(guard),
        transport_kind: "stdio",
    }))
}

async fn connect_http(
    config: McpServerConfig,
    lifetime: CancellationToken,
    resolved: ResolvedHttpConfig,
    fingerprint: String,
) -> Result<Arc<McpClient>, McpError> {
    let exceeded_flag = Arc::new(AtomicBool::new(false));
    let transport = http_transport(&resolved, Arc::clone(&exceeded_flag))?;
    let (list_changed, _) = watch::channel(0u64);
    let handler = ListChangedHandler {
        tx: list_changed.clone(),
    };
    let startup = Duration::from_secs(resolved.startup_timeout_sec());
    let deadline = Instant::now() + startup;
    let serve = handler.serve_with_ct(transport, lifetime.clone());
    let service = tokio::select! {
        biased;
        _ = lifetime.cancelled() => return Err(McpError::Cancelled),
        result = tokio::time::timeout(startup, serve) => {
            match result {
                Ok(Ok(service)) => service,
                Ok(Err(err)) => {
                    return Err(classify_http_init(
                        exceeded_flag.load(Ordering::SeqCst),
                        err,
                    ));
                }
                Err(_) => return Err(McpError::Timeout),
            }
        }
    };

    let catalog = tokio::select! {
        biased;
        _ = lifetime.cancelled() => Err(McpError::Cancelled),
        result = list_server_tools(&config.name, service.peer(), deadline, &lifetime) => result,
    };
    let catalog = match catalog {
        Ok(catalog) => catalog,
        Err(err) => {
            let mut service = service;
            let _ = service
                .close_with_timeout(Duration::from_secs(crate::SHUTDOWN_GRACE_SECS))
                .await;
            return Err(if exceeded_flag.load(Ordering::SeqCst) {
                McpError::CatalogLimit("RPC message exceeds 8 MiB before decode".into())
            } else {
                err
            });
        }
    };

    Ok(Arc::new(McpClient {
        name: config.name,
        fingerprint,
        enabled: config.enabled,
        peer: service.peer().clone(),
        service: Mutex::new(Some(service)),
        list_changed,
        tools: std::sync::Mutex::new(catalog.entries),
        catalog_diagnostics: std::sync::Mutex::new(catalog.diagnostics),
        tool_timeout: Duration::from_secs(resolved.tool_timeout_sec()),
        startup_timeout: startup,
        lifetime,
        exceeded: exceeded_flag,
        stderr: StderrTail::new(),
        pid: 0,
        guard: None,
        transport_kind: "http",
    }))
}

pub(crate) async fn notify_request_cancelled(
    peer: &rmcp::service::Peer<RoleClient>,
    request_id: rmcp::model::RequestId,
    reason: &str,
) {
    let notification = CancelledNotification::new(CancelledNotificationParam::new(
        Some(request_id),
        Some(reason.to_string()),
    ));
    let _ = peer.send_notification(notification.into()).await;
}
