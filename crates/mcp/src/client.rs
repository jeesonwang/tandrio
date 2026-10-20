use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;

use rmcp::model::{
    CallToolRequest, CallToolRequestParams, CancelledNotification, CancelledNotificationParam,
    ClientCapabilities, ClientInfo, ClientRequest, ElicitRequestParams, ElicitResult,
    ElicitationAction, ElicitationCapability, ErrorData as RmcpErrorData,
    FormElicitationCapability, Implementation, NumberOrString, RequestId, ServerResult,
    UrlElicitationCapability,
};
use rmcp::service::{
    NotificationContext, PeerRequestOptions, RequestContext, RoleClient, RunningService,
};
use rmcp::{ClientHandler, ServiceExt};
use tokio::sync::{broadcast, watch, Mutex};
use tokio_util::sync::CancellationToken;
use tools::{RegisteredTool, RegistrationAccess, ToolOrigin};

use crate::adapter::McpToolAdapter;
use crate::catalog::{list_server_tools, map_service_error, CatalogEntry, IngestedTools};
use crate::config::{
    config_fingerprint, resolve_env_vars, resolve_http_config, McpError, McpServerConfig,
    McpServerRole, ResolvedHttpConfig, ResolvedSecrets,
};
use crate::http::{classify_http_init, http_transport};
use crate::interaction::{
    DeclineHandler, McpElicitation, McpElicitationEvent, McpElicitationReply, McpInteractionError,
    McpInteractionHandler, McpSource,
};
use crate::names::qualified_name;
use crate::sse::connect_legacy_sse;
use crate::stdio::{classify_transport, spawn_stdio, ProcessGuard, StderrTail};
use crate::transport::{McpMessageTransport, McpNotification, McpNotificationStream, McpRpcError};

struct SessionHandler {
    list_changed: watch::Sender<u64>,
    resources_changed: watch::Sender<u64>,
    resource_updates: Arc<std::sync::Mutex<Vec<String>>>,
    notes: broadcast::Sender<McpNotification>,
    interaction: Arc<dyn McpInteractionHandler>,
    source: McpSource,
    events: Arc<std::sync::Mutex<Vec<McpElicitationEvent>>>,
}

impl ClientHandler for SessionHandler {
    fn get_info(&self) -> ClientInfo {
        let mut capabilities = ClientCapabilities::default();
        capabilities.elicitation = Some(
            ElicitationCapability::new()
                .with_form(FormElicitationCapability::new())
                .with_url(UrlElicitationCapability::new()),
        );
        ClientInfo::new(
            capabilities,
            Implementation::new("nanobuild", env!("CARGO_PKG_VERSION")),
        )
    }

    fn on_tool_list_changed(
        &self,
        _context: NotificationContext<RoleClient>,
    ) -> impl Future<Output = ()> + Send + '_ {
        self.list_changed
            .send_modify(|value| *value = value.saturating_add(1));
        std::future::ready(())
    }

    fn on_resource_list_changed(
        &self,
        _context: NotificationContext<RoleClient>,
    ) -> impl Future<Output = ()> + Send + '_ {
        self.resources_changed
            .send_modify(|value| *value = value.saturating_add(1));
        let _ = self.notes.send(McpNotification {
            method: "notifications/resources/list_changed".into(),
            params: None,
        });
        std::future::ready(())
    }

    fn on_resource_updated(
        &self,
        params: rmcp::model::ResourceUpdatedNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) -> impl Future<Output = ()> + Send + '_ {
        self.resource_updates
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .push(params.uri.clone());
        let _ = self.notes.send(McpNotification {
            method: "notifications/resources/updated".into(),
            params: Some(serde_json::json!({"uri": params.uri})),
        });
        std::future::ready(())
    }

    fn create_elicitation(
        &self,
        request: ElicitRequestParams,
        context: RequestContext<RoleClient>,
    ) -> impl Future<Output = Result<ElicitResult, RmcpErrorData>> + Send + '_ {
        let interaction = Arc::clone(&self.interaction);
        let source = self.source.clone();
        let events = Arc::clone(&self.events);
        async move {
            let mapped = map_elicitation(&context.id, request);
            let reply = interaction
                .elicit(source.clone(), mapped, context.ct)
                .await
                .map_err(interaction_error)?;
            events
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .push(McpElicitationEvent {
                    source,
                    reply: reply.clone(),
                });
            Ok(reply_to_result(reply))
        }
    }
}

pub struct McpClient {
    name: String,
    fingerprint: String,
    enabled: bool,
    peer: rmcp::service::Peer<RoleClient>,
    service: Mutex<Option<RunningService<RoleClient, SessionHandler>>>,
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
    role: McpServerRole,
    session_id: String,
    events: Arc<std::sync::Mutex<Vec<McpElicitationEvent>>>,
    notes: broadcast::Sender<McpNotification>,
    resource_updates: Arc<std::sync::Mutex<Vec<String>>>,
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
        Self::connect_scoped(config, cwd, lifetime, "session").await
    }

    pub async fn connect_scoped(
        config: McpServerConfig,
        cwd: PathBuf,
        lifetime: CancellationToken,
        session_id: &str,
    ) -> Result<Arc<Self>, McpError> {
        config.validate()?;
        let session_id = session_id.to_string();
        if config.legacy_sse {
            let resolved = resolve_http_config(&config, |key| std::env::var(key).ok())?;
            let secrets = ResolvedSecrets {
                env_vars_resolved: BTreeMap::new(),
                bearer_value: resolved.bearer_value().map(str::to_owned),
            };
            let fingerprint = config_fingerprint(&config, &secrets);
            return connect_sse(config, lifetime, resolved, fingerprint, session_id).await;
        }
        if config.url.is_some() {
            let resolved = resolve_http_config(&config, |key| std::env::var(key).ok())?;
            let secrets = ResolvedSecrets {
                env_vars_resolved: BTreeMap::new(),
                bearer_value: resolved.bearer_value().map(str::to_owned),
            };
            let fingerprint = config_fingerprint(&config, &secrets);
            return connect_http(config, lifetime, resolved, fingerprint, session_id).await;
        }
        let resolved = resolve_env_vars(&config)?;
        let fingerprint = config_fingerprint(&config, &resolved);
        connect_stdio(config, cwd, lifetime, resolved, fingerprint, session_id).await
    }

    pub async fn connect_injected(
        config: McpServerConfig,
        transport: Arc<dyn McpMessageTransport>,
        lifetime: CancellationToken,
        session_id: &str,
    ) -> Result<Arc<Self>, McpError> {
        config.validate_injected()?;
        let fingerprint = config_fingerprint(&config, &ResolvedSecrets::default());
        let session_id = session_id.to_string();
        let injected = InjectedRmcpTransport::new(transport);
        let parts = session_parts(&config.name, &session_id);
        let startup = Duration::from_secs(config.startup_timeout_sec);
        let deadline = Instant::now() + startup;
        let kept = parts.keep();
        let serve = parts.handler.serve_with_ct(injected, lifetime.clone());
        let service = tokio::select! {
            biased;
            _ = lifetime.cancelled() => return Err(McpError::Cancelled),
            result = tokio::time::timeout(startup, serve) => {
                match result {
                    Ok(Ok(service)) => service,
                    Ok(Err(err)) => return Err(McpError::Transport(err.to_string())),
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
                return Err(err);
            }
        };
        Ok(assemble_client(
            config,
            fingerprint,
            startup,
            lifetime,
            Arc::new(AtomicBool::new(false)),
            StderrTail::new(),
            0,
            None,
            "injected",
            session_id,
            kept,
            service,
            catalog,
        ))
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

    pub fn elicitation_events(&self) -> Vec<McpElicitationEvent> {
        self.events
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    pub fn role(&self) -> McpServerRole {
        self.role
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub(crate) fn is_transport_closed(&self) -> bool {
        self.peer.is_transport_closed() || self.lifetime.is_cancelled()
    }

    pub fn resource_updates(&self) -> Vec<String> {
        self.resource_updates
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    pub fn message_transport(self: &Arc<Self>) -> Arc<dyn McpMessageTransport> {
        Arc::new(PeerTransport {
            peer: self.peer.clone(),
            tool_timeout: self.tool_timeout,
            lifetime: self.lifetime.clone(),
            notes: self.notes.clone(),
        })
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
    session_id: String,
) -> Result<Arc<McpClient>, McpError> {
    let spawned = spawn_stdio(&config, &cwd, &resolved)?;
    let exceeded_flag = spawned.exceeded;
    let stderr = spawned.stderr;
    let pid = spawned.pid;
    let guard = spawned.guard;
    let parts = session_parts(&config.name, &session_id);
    let startup = Duration::from_secs(config.startup_timeout_sec);
    let deadline = Instant::now() + startup;
    let kept = parts.keep();
    let serve = parts
        .handler
        .serve_with_ct(spawned.transport, lifetime.clone());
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

    Ok(assemble_client(
        config,
        fingerprint,
        startup,
        lifetime,
        exceeded_flag,
        stderr,
        pid,
        Some(guard),
        "stdio",
        session_id,
        kept,
        service,
        catalog,
    ))
}

async fn connect_http(
    config: McpServerConfig,
    lifetime: CancellationToken,
    resolved: ResolvedHttpConfig,
    fingerprint: String,
    session_id: String,
) -> Result<Arc<McpClient>, McpError> {
    let exceeded_flag = Arc::new(AtomicBool::new(false));
    let transport = http_transport(&resolved, Arc::clone(&exceeded_flag))?;
    let parts = session_parts(&config.name, &session_id);
    let startup = Duration::from_secs(resolved.startup_timeout_sec());
    let deadline = Instant::now() + startup;
    let kept = parts.keep();
    let serve = parts.handler.serve_with_ct(transport, lifetime.clone());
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

    Ok(assemble_client(
        config,
        fingerprint,
        startup,
        lifetime,
        exceeded_flag,
        StderrTail::new(),
        0,
        None,
        "http",
        session_id,
        kept,
        service,
        catalog,
    ))
}

async fn connect_sse(
    config: McpServerConfig,
    lifetime: CancellationToken,
    resolved: ResolvedHttpConfig,
    fingerprint: String,
    session_id: String,
) -> Result<Arc<McpClient>, McpError> {
    let exceeded_flag = Arc::new(AtomicBool::new(false));
    let startup = Duration::from_secs(resolved.startup_timeout_sec());
    let transport = connect_legacy_sse(&resolved, Arc::clone(&exceeded_flag), startup).await?;
    let parts = session_parts(&config.name, &session_id);
    let deadline = Instant::now() + startup;
    let kept = parts.keep();
    let serve = parts.handler.serve_with_ct(transport, lifetime.clone());
    let service = tokio::select! {
        biased;
        _ = lifetime.cancelled() => return Err(McpError::Cancelled),
        result = tokio::time::timeout(startup, serve) => {
            match result {
                Ok(Ok(service)) => service,
                Ok(Err(err)) => {
                    return Err(if exceeded_flag.load(Ordering::SeqCst) {
                        McpError::CatalogLimit("RPC message exceeds 8 MiB before decode".into())
                    } else {
                        McpError::Transport(err.to_string())
                    });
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
    Ok(assemble_client(
        config,
        fingerprint,
        startup,
        lifetime,
        exceeded_flag,
        StderrTail::new(),
        0,
        None,
        "sse",
        session_id,
        kept,
        service,
        catalog,
    ))
}

struct KeptSession {
    list_changed: watch::Sender<u64>,
    events: Arc<std::sync::Mutex<Vec<McpElicitationEvent>>>,
    notes: broadcast::Sender<McpNotification>,
    resource_updates: Arc<std::sync::Mutex<Vec<String>>>,
}

struct SessionParts {
    handler: SessionHandler,
    list_changed: watch::Sender<u64>,
    events: Arc<std::sync::Mutex<Vec<McpElicitationEvent>>>,
    notes: broadcast::Sender<McpNotification>,
    resource_updates: Arc<std::sync::Mutex<Vec<String>>>,
}

impl SessionParts {
    fn keep(&self) -> KeptSession {
        KeptSession {
            list_changed: self.list_changed.clone(),
            events: Arc::clone(&self.events),
            notes: self.notes.clone(),
            resource_updates: Arc::clone(&self.resource_updates),
        }
    }
}

fn session_parts(server: &str, session_id: &str) -> SessionParts {
    let (list_changed, _) = watch::channel(0u64);
    let (resources_changed, _) = watch::channel(0u64);
    let resource_updates = Arc::new(std::sync::Mutex::new(Vec::new()));
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (notes, _) = broadcast::channel(32);
    let handler = SessionHandler {
        list_changed: list_changed.clone(),
        resources_changed,
        resource_updates: Arc::clone(&resource_updates),
        notes: notes.clone(),
        interaction: Arc::new(DeclineHandler),
        source: McpSource {
            server: server.to_string(),
            session_id: session_id.to_string(),
        },
        events: Arc::clone(&events),
    };
    SessionParts {
        handler,
        list_changed,
        events,
        notes,
        resource_updates,
    }
}

fn assemble_client(
    config: McpServerConfig,
    fingerprint: String,
    startup: Duration,
    lifetime: CancellationToken,
    exceeded: Arc<AtomicBool>,
    stderr: Arc<StderrTail>,
    pid: u32,
    guard: Option<Arc<ProcessGuard>>,
    transport_kind: &'static str,
    session_id: String,
    parts: KeptSession,
    service: RunningService<RoleClient, SessionHandler>,
    catalog: IngestedTools,
) -> Arc<McpClient> {
    Arc::new(McpClient {
        name: config.name,
        fingerprint,
        enabled: config.enabled,
        peer: service.peer().clone(),
        service: Mutex::new(Some(service)),
        list_changed: parts.list_changed,
        tools: std::sync::Mutex::new(catalog.entries),
        catalog_diagnostics: std::sync::Mutex::new(catalog.diagnostics),
        tool_timeout: Duration::from_secs(config.tool_timeout_sec.max(1)),
        startup_timeout: startup,
        lifetime,
        exceeded,
        stderr,
        pid,
        guard,
        transport_kind,
        role: config.role,
        session_id,
        events: parts.events,
        notes: parts.notes,
        resource_updates: parts.resource_updates,
    })
}

struct InjectedRmcpTransport {
    inner: Arc<dyn McpMessageTransport>,
    tx: tokio::sync::mpsc::UnboundedSender<rmcp::model::ServerJsonRpcMessage>,
    rx: tokio::sync::mpsc::UnboundedReceiver<rmcp::model::ServerJsonRpcMessage>,
    notifications: futures::stream::Fuse<McpNotificationStream>,
    active: Arc<std::sync::Mutex<BTreeMap<String, CancellationToken>>>,
}
impl InjectedRmcpTransport {
    fn new(inner: Arc<dyn McpMessageTransport>) -> Self {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        use futures::StreamExt;
        let notifications = inner.notification_stream().fuse();
        Self {
            inner,
            tx,
            rx,
            notifications,
            active: Arc::new(std::sync::Mutex::new(BTreeMap::new())),
        }
    }
    fn cancel_all(&self) {
        for cancel in self.active.lock().expect("injected MCP requests").values() {
            cancel.cancel();
        }
    }
}
impl Drop for InjectedRmcpTransport {
    fn drop(&mut self) {
        self.cancel_all();
    }
}
impl rmcp::transport::Transport<RoleClient> for InjectedRmcpTransport {
    type Error = std::io::Error;
    fn send(
        &mut self,
        item: rmcp::service::TxJsonRpcMessage<RoleClient>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        let inner = self.inner.clone();
        let tx = self.tx.clone();
        let active = self.active.clone();
        async move {
            let value = serde_json::to_value(&item).map_err(std::io::Error::other)?;
            let method = value
                .get("method")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned();
            let params = value.get("params").cloned();
            if let Some(id) = value.get("id").filter(|_| !method.is_empty()).cloned() {
                let key = id.to_string();
                let cancel = CancellationToken::new();
                active
                    .lock()
                    .expect("injected MCP requests")
                    .insert(key.clone(), cancel.clone());
                // Sending a request must not hold the rmcp writer until its reply.
                // Its cancellation notification and independent calls share this writer.
                tokio::spawn(async move {
                    let outcome = inner.request(&method, params, cancel).await;
                    active.lock().expect("injected MCP requests").remove(&key);
                    let message = match outcome {
                        Ok(result) => serde_json::json!({"jsonrpc":"2.0","id":id,"result":result}),
                        Err(error) => {
                            serde_json::json!({"jsonrpc":"2.0","id":id,"error":{"code":error.code,"message":error.message,"data":error.data}})
                        }
                    };
                    if let Ok(message) = serde_json::from_value(message) {
                        let _ = tx.send(message);
                    }
                });
                return Ok(());
            }
            if method == "notifications/cancelled" {
                if let Some(id) = params.as_ref().and_then(|p| p.get("requestId")) {
                    if let Some(cancel) = active
                        .lock()
                        .expect("injected MCP requests")
                        .get(&id.to_string())
                    {
                        cancel.cancel();
                    }
                }
                return Ok(());
            }
            if !method.is_empty() {
                inner
                    .notify(&method, params)
                    .await
                    .map_err(|e| std::io::Error::other(e.to_string()))?;
            }
            Ok(())
        }
    }
    fn receive(
        &mut self,
    ) -> impl Future<Output = Option<rmcp::service::RxJsonRpcMessage<RoleClient>>> + Send {
        use futures::StreamExt;
        async move {
            loop {
                tokio::select! {
                    response=self.rx.recv()=>return response,
                    notification=self.notifications.next()=> {
                        match notification {
                            Some(notification)=> {
                                let mut message=serde_json::json!({"jsonrpc":"2.0","method":notification.method});
                                if let Some(params)=notification.params {message["params"]=params;}
                                if let Ok(parsed)=serde_json::from_value(message) {return Some(parsed);}
                            }
                            None=> {
                                if self.inner.notification_eof_is_terminal() {
                                    self.cancel_all();
                                    return None;
                                }
                                // Optional/unsupported notification sources do
                                // not close an otherwise working RPC connection.
                                return self.rx.recv().await;
                            },
                        }
                    }
                }
            }
        }
    }
    async fn close(&mut self) -> Result<(), Self::Error> {
        self.cancel_all();
        Ok(())
    }
}

struct PeerTransport {
    peer: rmcp::service::Peer<RoleClient>,
    tool_timeout: Duration,
    lifetime: CancellationToken,
    notes: broadcast::Sender<McpNotification>,
}

#[async_trait]
impl McpMessageTransport for PeerTransport {
    async fn request(
        &self,
        method: &str,
        params: Option<serde_json::Value>,
        cancel: CancellationToken,
    ) -> Result<serde_json::Value, McpRpcError> {
        if cancel.is_cancelled() || self.lifetime.is_cancelled() {
            return Err(McpRpcError::cancelled());
        }
        let request = rmcp::model::ClientRequest::CustomRequest(rmcp::model::CustomRequest::new(
            method, params,
        ));
        let handle = self
            .peer
            .send_cancellable_request(request, PeerRequestOptions::with_timeout(self.tool_timeout))
            .await
            .map_err(map_rpc_error)?;
        let peer = handle.peer.clone();
        let request_id = handle.id.clone();
        let outcome = tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            _ = self.lifetime.cancelled() => None,
            result = handle.await_response() => Some(result),
        };
        match outcome {
            Some(Ok(result)) => serde_json::to_value(&result)
                .map_err(|err| McpRpcError::new(-32603, err.to_string(), None)),
            Some(Err(err)) => Err(map_rpc_error(err)),
            None => {
                tokio::spawn(async move {
                    notify_request_cancelled(&peer, request_id, "cancelled").await;
                });
                Err(McpRpcError::cancelled())
            }
        }
    }

    async fn notify(
        &self,
        method: &str,
        params: Option<serde_json::Value>,
    ) -> Result<(), McpRpcError> {
        let notification = rmcp::model::ClientNotification::CustomNotification(
            rmcp::model::CustomNotification::new(method, params),
        );
        self.peer
            .send_notification(notification)
            .await
            .map_err(map_rpc_error)
    }

    fn notification_stream(&self) -> McpNotificationStream {
        let rx = self.notes.subscribe();
        Box::pin(futures::stream::unfold(rx, |mut rx| async move {
            match rx.recv().await {
                Ok(note) => Some((note, rx)),
                Err(_) => None,
            }
        }))
    }
}

fn map_rpc_error(err: rmcp::service::ServiceError) -> McpRpcError {
    match err {
        rmcp::service::ServiceError::McpError(data) => {
            McpRpcError::new(i64::from(data.code.0), data.message.to_string(), data.data)
        }
        rmcp::service::ServiceError::Cancelled { .. } => McpRpcError::cancelled(),
        other => McpRpcError::new(-32603, other.to_string(), None),
    }
}

fn map_elicitation(id: &RequestId, request: ElicitRequestParams) -> McpElicitation {
    let request_id = match id {
        NumberOrString::Number(number) => number.to_string(),
        NumberOrString::String(value) => value.to_string(),
    };
    match request {
        ElicitRequestParams::UrlElicitationParams {
            message,
            url,
            elicitation_id,
            ..
        } => McpElicitation::Url {
            request_id,
            message,
            url,
            elicitation_id,
        },
        ElicitRequestParams::FormElicitationParams {
            message,
            requested_schema,
            ..
        } => McpElicitation::Form {
            request_id,
            message,
            requested_schema: serde_json::to_value(requested_schema)
                .unwrap_or(serde_json::Value::Null),
        },
        _ => McpElicitation::Form {
            request_id,
            message: String::new(),
            requested_schema: serde_json::Value::Null,
        },
    }
}

fn reply_to_result(reply: McpElicitationReply) -> ElicitResult {
    let action = match reply.action.as_str() {
        "accept" => ElicitationAction::Accept,
        "cancel" => ElicitationAction::Cancel,
        _ => ElicitationAction::Decline,
    };
    let mut result = ElicitResult::new(action);
    if let Some(content) = reply.content {
        result = result.with_content(content);
    }
    result
}

fn interaction_error(err: McpInteractionError) -> RmcpErrorData {
    RmcpErrorData::internal_error(err.to_string(), None)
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
