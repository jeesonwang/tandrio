use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::stream::FusedStream;
use futures::{StreamExt, TryFutureExt};

use rmcp::model::{
    CallToolRequest, CallToolRequestParams, CancelledNotification, CancelledNotificationParam,
    ClientCapabilities, ClientInfo, ClientRequest, ElicitRequestParams, ElicitResult,
    ElicitationAction, ElicitationCapability, ErrorData as RmcpErrorData,
    FormElicitationCapability, GetExtensions, Implementation, JsonRpcMessage, NumberOrString,
    RequestId, ServerResult, UrlElicitationCapability,
};
use rmcp::service::{
    InboundStreamOrigin, NotificationContext, PeerRequestOptions, RequestContext, RequestHandle,
    RoleClient, RunningService, ServiceError,
};
use rmcp::{ClientHandler, ServiceExt};
use tokio::sync::{broadcast, watch, Mutex};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tools::{RegisteredTool, RegistrationAccess, ToolOrigin};

use crate::adapter::McpToolAdapter;
use crate::catalog::{list_server_tools, map_service_error, CatalogEntry, IngestedTools};
use crate::config::{
    config_fingerprint, resolve_env_vars, resolve_http_config, McpError, McpServerConfig,
    McpServerRole, ResolvedSecrets,
};
use crate::http::{classify_http_init, http_transport};
use crate::interaction::{
    record_elicitation_event, DeclineHandler, McpElicitation, McpElicitationEvent,
    McpElicitationReply, McpElicitationScope, McpInteractionError, McpInteractionHandler,
    McpSource,
};
use crate::names::qualified_name;
use crate::scope::{OutboundTurn, ReverseBindError, ReverseOrigin, ScopeBook};
use crate::sse::connect_legacy_sse;
use crate::stdio::{spawn_stdio, ProcessGuard};
use crate::transport::{
    McpMessageTransport, McpNotification, McpNotificationStream, McpReverseOrigin,
    McpReverseRequest, McpRpcError,
};

static NEXT_MCP_CONNECTION: AtomicU64 = AtomicU64::new(1);
const MAX_RESOURCE_UPDATES: usize = 256;

struct SessionEvents {
    // Only the connection handler publishes events. Holding a client or
    // transport after shutdown must not keep subscribers waiting for it.
    list_changed: watch::Receiver<u64>,
    resource_updates: std::sync::Mutex<VecDeque<String>>,
    notes: broadcast::WeakSender<McpNotification>,
    elicitations: std::sync::Mutex<Vec<McpElicitationEvent>>,
}

struct SessionHandler {
    connection: u64,
    interaction: Arc<dyn McpInteractionHandler>,
    source: McpSource,
    events: Arc<SessionEvents>,
    list_changed: watch::Sender<u64>,
    notes: broadcast::Sender<McpNotification>,
    book: Arc<ScopeBook>,
}

impl Drop for SessionHandler {
    fn drop(&mut self) {
        self.interaction
            .connection_closed(&self.source, self.connection);
    }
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
            Implementation::new("tandrio", env!("CARGO_PKG_VERSION")),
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
        {
            let mut updates = self
                .events
                .resource_updates
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            if updates.len() >= MAX_RESOURCE_UPDATES {
                updates.pop_front();
            }
            updates.push_back(params.uri.clone());
        }
        let _ = self.notes.send(McpNotification {
            method: "notifications/resources/updated".into(),
            params: Some(serde_json::json!({"uri": params.uri})),
        });
        std::future::ready(())
    }

    fn on_custom_notification(
        &self,
        notification: rmcp::model::CustomNotification,
        context: NotificationContext<RoleClient>,
    ) -> impl Future<Output = ()> + Send + '_ {
        if notification.method == "notifications/elicitation/complete" {
            if let Some(id) = notification
                .params
                .as_ref()
                .and_then(|params| params.get("elicitationId"))
                .and_then(serde_json::Value::as_str)
                .filter(|id| !id.is_empty())
            {
                let outbound = match context.extensions.get::<InboundStreamOrigin>() {
                    Some(InboundStreamOrigin::OutboundRequest(id)) => Some(request_id_key(id)),
                    Some(InboundStreamOrigin::Unassociated) | None => None,
                };
                let origin = outbound
                    .as_deref()
                    .map_or(ReverseOrigin::Unassociated, ReverseOrigin::Outbound);
                let _ = self.book.with_bound(origin, |scope| {
                    let mut source = self.source.clone();
                    source.session_id = scope.session_id;
                    self.interaction.url_completed(
                        &source,
                        McpElicitationScope {
                            connection: self.connection,
                            generation: scope.generation,
                        },
                        id,
                    )
                });
            }
        }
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
        let book = Arc::clone(&self.book);
        let connection = self.connection;
        async move {
            if !elicitation_supported(&request) {
                return Ok(ElicitResult::new(ElicitationAction::Decline));
            }
            let outbound_key = match context.extensions.get::<InboundStreamOrigin>() {
                Some(InboundStreamOrigin::OutboundRequest(id)) => Some(request_id_key(id)),
                Some(InboundStreamOrigin::Unassociated) | None => None,
            };
            let origin = match outbound_key.as_deref() {
                Some(key) => ReverseOrigin::Outbound(key),
                None => ReverseOrigin::Unassociated,
            };
            let (scope, cancel) = book.bind_request(origin).map_err(scope_error)?;
            let generation = scope.generation;
            let mut bound_source = source;
            bound_source.session_id = scope.session_id;
            let mapped = map_elicitation(&context.id, request);
            let outcome = tokio::select! {
                biased;
                _ = context.ct.cancelled() => {
                    cancel.cancel();
                    Err(McpInteractionError::Cancelled)
                }
                _ = cancel.cancelled() => Err(McpInteractionError::Cancelled),
                result = interaction.elicit_scoped(bound_source.clone(), McpElicitationScope { connection, generation }, mapped, cancel.clone()) => result,
            };
            if book.generation() != generation || cancel.is_cancelled() || context.ct.is_cancelled()
            {
                return Err(scope_error(ReverseBindError::Retired));
            }
            let reply = outcome.map_err(interaction_error)?;
            record_elicitation_event(
                &mut events
                    .elicitations
                    .lock()
                    .unwrap_or_else(|err| err.into_inner()),
                McpElicitationEvent {
                    source: bound_source,
                    request_id: request_id_key(&context.id),
                    action: reply.action.clone(),
                    generation,
                },
            );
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
    catalog: std::sync::Mutex<IngestedTools>,
    tool_timeout: Duration,
    startup_timeout: Duration,
    lifetime: CancellationToken,
    exceeded: Arc<AtomicBool>,
    guard: Option<Arc<ProcessGuard>>,
    transport_kind: &'static str,
    role: McpServerRole,
    session_id: String,
    events: Arc<SessionEvents>,
    book: Arc<ScopeBook>,
}

impl fmt::Debug for McpClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpClient")
            .field("name", &self.name)
            .field("enabled", &self.enabled)
            .field("tool_count", &self.catalog().entries.len())
            .field("pid", &self.child_pid())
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
        Self::connect_scoped_with_handler(
            config,
            cwd,
            lifetime,
            session_id,
            Arc::new(DeclineHandler),
        )
        .await
    }

    pub async fn connect_scoped_with_handler(
        config: McpServerConfig,
        cwd: PathBuf,
        lifetime: CancellationToken,
        session_id: &str,
        handler: Arc<dyn McpInteractionHandler>,
    ) -> Result<Arc<Self>, McpError> {
        config.validate()?;
        let start = ClientStartup::new(config, lifetime, session_id, handler, None);
        let config = &start.config;
        let book = Arc::clone(&start.book);
        let exceeded = Arc::clone(&start.exceeded);
        if config.url.is_some() {
            let resolved = resolve_http_config(config, |key| std::env::var(key).ok())?;
            let fingerprint = config_fingerprint(
                config,
                &ResolvedSecrets {
                    bearer_value: resolved.bearer_value().map(str::to_owned),
                    ..ResolvedSecrets::default()
                },
            );
            if config.legacy_sse {
                let connect = connect_legacy_sse(
                    &resolved,
                    exceeded,
                    Duration::from_secs(config.startup_timeout_sec),
                );
                let inner = tokio::select! {
                    biased;
                    _ = start.lifetime.cancelled() => return Err(McpError::Cancelled),
                    result = tokio::time::timeout_at(start.deadline.into(), connect) => result.map_err(|_| McpError::Timeout)??,
                };
                return start
                    .serve(ScopedTransport { inner, book }, fingerprint, None)
                    .await;
            }
            let inner = http_transport(&resolved, exceeded)?;
            return start
                .serve(ScopedTransport { inner, book }, fingerprint, None)
                .await;
        }
        let resolved = resolve_env_vars(config)?;
        if start.lifetime.is_cancelled() {
            return Err(McpError::Cancelled);
        }
        let fingerprint = config_fingerprint(config, &resolved);
        let inner = spawn_stdio(config, &cwd, &resolved, exceeded)?;
        let guard = Arc::clone(&inner.guard);
        start
            .serve(ScopedTransport { inner, book }, fingerprint, Some(guard))
            .await
    }

    pub async fn connect_injected(
        config: McpServerConfig,
        transport: Arc<dyn McpMessageTransport>,
        lifetime: CancellationToken,
        session_id: &str,
    ) -> Result<Arc<Self>, McpError> {
        Self::connect_injected_with_handler(
            config,
            transport,
            lifetime,
            session_id,
            Arc::new(DeclineHandler),
        )
        .await
    }

    pub async fn connect_injected_with_handler(
        config: McpServerConfig,
        transport: Arc<dyn McpMessageTransport>,
        lifetime: CancellationToken,
        session_id: &str,
        handler: Arc<dyn McpInteractionHandler>,
    ) -> Result<Arc<Self>, McpError> {
        config.validate_injected()?;
        let fingerprint = config_fingerprint(&config, &ResolvedSecrets::default());
        let start = ClientStartup::new(
            config,
            lifetime,
            session_id,
            handler,
            Some(Arc::clone(&transport)),
        );
        let injected = InjectedRmcpTransport::new(transport, Arc::clone(&start.book));
        start.serve(injected, fingerprint, None).await
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    fn catalog(&self) -> std::sync::MutexGuard<'_, IngestedTools> {
        self.catalog.lock().unwrap_or_else(|err| err.into_inner())
    }

    pub fn registrations(self: &Arc<Self>) -> Result<Vec<RegisteredTool>, McpError> {
        self.registrations_from(&self.catalog().entries)
    }

    pub fn catalog_diagnostics(&self) -> Vec<String> {
        self.catalog().diagnostics.clone()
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
                    entry.annotations,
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

    pub async fn refresh_tools_with_cancel(
        self: &Arc<Self>,
        cancel: &CancellationToken,
    ) -> Result<Vec<RegisteredTool>, McpError> {
        let (catalog, registrations) = self.prepare_refresh(cancel).await?;
        self.store_catalog(catalog);
        Ok(registrations)
    }

    /// Fetch and validate without publishing. A multi-server refresh can still
    /// be cancelled or lose ownership of this connection.
    pub(crate) async fn prepare_refresh(
        self: &Arc<Self>,
        cancel: &CancellationToken,
    ) -> Result<(IngestedTools, Vec<RegisteredTool>), McpError> {
        if self.lifetime.is_cancelled() || cancel.is_cancelled() {
            return Err(McpError::Cancelled);
        }
        let deadline = Instant::now() + self.startup_timeout;
        let catalog = tokio::select! {
            biased;
            _ = self.lifetime.cancelled() => return Err(McpError::Cancelled),
            result = list_server_tools(&self.name, &self.peer, deadline, cancel) => result,
        };
        let catalog = match catalog {
            Ok(catalog) => catalog,
            Err(_) if self.limit_exceeded() => {
                return Err(rpc_size_error());
            }
            Err(err) => return Err(err),
        };
        if self.lifetime.is_cancelled() || cancel.is_cancelled() {
            return Err(McpError::Cancelled);
        }
        let registrations = self.registrations_from(&catalog.entries)?;
        Ok((catalog, registrations))
    }

    pub async fn call(
        &self,
        raw_name: &str,
        args: serde_json::Value,
        cancel: CancellationToken,
    ) -> Result<rmcp::model::CallToolResult, McpError> {
        self.call_in_turn(raw_name, args, cancel, None).await
    }

    pub async fn call_in_turn(
        &self,
        raw_name: &str,
        args: serde_json::Value,
        cancel: CancellationToken,
        turn: Option<String>,
    ) -> Result<rmcp::model::CallToolResult, McpError> {
        self.call_with_admission(raw_name, args, cancel, turn, None)
            .await
    }

    pub(crate) async fn call_with_admission(
        &self,
        raw_name: &str,
        args: serde_json::Value,
        cancel: CancellationToken,
        turn: Option<String>,
        commit: Option<rmcp::service::RequestCommit<'_>>,
    ) -> Result<rmcp::model::CallToolResult, McpError> {
        if self.lifetime.is_cancelled() || cancel.is_cancelled() {
            return Err(McpError::Cancelled);
        }
        let arguments = match args {
            serde_json::Value::Null => None,
            serde_json::Value::Object(map) => Some(map),
            _ => {
                return Err(McpError::InvalidCatalog(
                    "MCP tool arguments must be a JSON object".into(),
                ));
            }
        };
        let mut params = CallToolRequestParams::new(raw_name.to_string());
        params.arguments = arguments;
        let mut request = CallToolRequest::new(params);
        request.extensions.insert(OutboundTurn(turn));
        let request = ClientRequest::CallToolRequest(request);
        let outcome = tokio::select! {
            biased;
            _ = self.lifetime.cancelled() => return Err(McpError::Cancelled),
            result = request_with_timeout(
                &self.peer, request, self.tool_timeout, &cancel, commit, Some(&self.book),
            ) => result,
        };
        match outcome.map_err(|err| map_service_error(self.limit_exceeded(), err))? {
            ServerResult::CallToolResult(value) => Ok(value),
            _ => Err(McpError::Transport("unexpected tools/call response".into())),
        }
    }

    pub fn list_changed(&self) -> watch::Receiver<u64> {
        let mut changes = self.events.list_changed.clone();
        changes.mark_unchanged();
        changes
    }

    pub fn list_changed_generation(&self) -> u64 {
        *self.events.list_changed.borrow()
    }

    pub(crate) fn request_shutdown(&self) {
        self.lifetime.cancel();
    }

    pub async fn shutdown(&self) -> Result<(), McpError> {
        self.request_shutdown();
        if let Some(mut service) = self.service.lock().await.take() {
            let _ = service
                .close_with_timeout(Duration::from_secs(crate::SHUTDOWN_GRACE_SECS))
                .await;
        }
        if let Some(guard) = &self.guard {
            guard
                .reap()
                .await
                .map_err(|err| McpError::Transport(err.to_string()))?;
        }
        Ok(())
    }

    pub fn child_pid(&self) -> u32 {
        self.guard.as_ref().map_or(0, |guard| guard.pid)
    }

    pub fn status_summary(&self) -> String {
        format!(
            "mcp {} {} tools={}",
            self.name,
            self.transport_kind,
            self.catalog().entries.len()
        )
    }

    pub fn stderr_tail(&self) -> String {
        self.guard
            .as_ref()
            .map(|guard| guard.stderr_tail())
            .unwrap_or_default()
    }

    pub fn elicitation_events(&self) -> Vec<McpElicitationEvent> {
        self.events
            .elicitations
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
        self.events
            .resource_updates
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    pub fn message_transport(self: &Arc<Self>) -> Arc<dyn McpMessageTransport> {
        Arc::new(PeerTransport {
            peer: self.peer.clone(),
            tool_timeout: self.tool_timeout,
            lifetime: self.lifetime.clone(),
            notes: self.events.notes.clone(),
        })
    }

    fn limit_exceeded(&self) -> bool {
        self.exceeded.load(Ordering::SeqCst)
    }

    pub(crate) fn store_catalog(&self, catalog: IngestedTools) {
        *self.catalog() = catalog;
    }
}

/// All transports share one deadline for handshake, initialization and catalog.
struct ClientStartup {
    config: McpServerConfig,
    lifetime: CancellationToken,
    session_id: String,
    interaction: Arc<dyn McpInteractionHandler>,
    book: Arc<ScopeBook>,
    exceeded: Arc<AtomicBool>,
    deadline: Instant,
    transport_kind: &'static str,
}

impl ClientStartup {
    fn new(
        config: McpServerConfig,
        lifetime: CancellationToken,
        session_id: &str,
        interaction: Arc<dyn McpInteractionHandler>,
        injected: Option<Arc<dyn McpMessageTransport>>,
    ) -> Self {
        let transport_kind = if injected.is_some() {
            "injected"
        } else {
            config.transport_kind()
        };
        let book = ScopeBook::shared(
            &config.name,
            session_id,
            Arc::new(move || {
                injected
                    .as_ref()
                    .map_or(1, |transport| transport.reverse_consumers())
            }),
        );
        Self {
            deadline: Instant::now() + Duration::from_secs(config.startup_timeout_sec),
            config,
            lifetime,
            session_id: session_id.to_owned(),
            interaction,
            book,
            exceeded: Arc::default(),
            transport_kind,
        }
    }

    async fn serve(
        self,
        transport: impl rmcp::transport::Transport<RoleClient> + 'static,
        fingerprint: String,
        guard: Option<Arc<ProcessGuard>>,
    ) -> Result<Arc<McpClient>, McpError> {
        let (list_changed, changes) = watch::channel(0);
        let (notes, _) = broadcast::channel(32);
        let events = Arc::new(SessionEvents {
            list_changed: changes,
            notes: notes.downgrade(),
            resource_updates: std::sync::Mutex::default(),
            elicitations: std::sync::Mutex::default(),
        });
        let handler = SessionHandler {
            connection: NEXT_MCP_CONNECTION.fetch_add(1, Ordering::Relaxed),
            interaction: self.interaction,
            source: McpSource {
                server: self.config.name.clone(),
                session_id: self.session_id.clone(),
            },
            events: Arc::clone(&events),
            list_changed,
            notes,
            book: Arc::clone(&self.book),
        };
        let serve = handler.serve_with_ct(transport, self.lifetime.clone());
        let outcome = tokio::select! {
            biased;
            _ = self.lifetime.cancelled() => Err(McpError::Cancelled),
            result = tokio::time::timeout_at(self.deadline.into(), serve) => match result {
                Ok(Ok(service)) => Ok(service),
                Ok(Err(err)) if self.transport_kind == "http" => {
                    Err(classify_http_init(self.exceeded.load(Ordering::SeqCst), err))
                }
                Ok(Err(_)) if self.exceeded.load(Ordering::SeqCst) => Err(rpc_size_error()),
                Ok(Err(err)) => Err(McpError::Transport(err.to_string())),
                Err(_) => Err(McpError::Timeout),
            },
        };
        let mut service = match outcome {
            Ok(service) => service,
            Err(err) => {
                if let Some(guard) = guard {
                    let _ = guard.reap().await;
                }
                return Err(err);
            }
        };
        let catalog = tokio::select! {
            biased;
            _ = self.lifetime.cancelled() => Err(McpError::Cancelled),
            result = list_server_tools(&self.config.name, service.peer(), self.deadline, &self.lifetime) => result,
        };
        let catalog = match catalog {
            Ok(catalog) => catalog,
            Err(err) => {
                let _ = service
                    .close_with_timeout(Duration::from_secs(crate::SHUTDOWN_GRACE_SECS))
                    .await;
                if let Some(guard) = guard {
                    let _ = guard.reap().await;
                }
                return Err(if self.exceeded.load(Ordering::SeqCst) {
                    rpc_size_error()
                } else {
                    err
                });
            }
        };
        Ok(Arc::new(McpClient {
            name: self.config.name,
            fingerprint,
            enabled: self.config.enabled,
            peer: service.peer().clone(),
            service: Mutex::new(Some(service)),
            catalog: std::sync::Mutex::new(catalog),
            tool_timeout: Duration::from_secs(self.config.tool_timeout_sec.max(1)),
            startup_timeout: Duration::from_secs(self.config.startup_timeout_sec),
            lifetime: self.lifetime,
            exceeded: self.exceeded,
            guard,
            transport_kind: self.transport_kind,
            role: self.config.role,
            session_id: self.session_id,
            events,
            book: self.book,
        }))
    }
}

fn rpc_size_error() -> McpError {
    McpError::CatalogLimit("RPC message exceeds 8 MiB before decode".into())
}

struct InjectedRmcpTransport {
    inner: Arc<dyn McpMessageTransport>,
    book: Arc<ScopeBook>,
    requests: JoinSet<(RequestId, Result<serde_json::Value, McpRpcError>)>,
    active: HashMap<RequestId, CancellationToken>,
    notifications: futures::stream::Fuse<McpNotificationStream>,
    reverses: futures::stream::Fuse<crate::transport::McpReverseStream>,
}

impl InjectedRmcpTransport {
    fn new(inner: Arc<dyn McpMessageTransport>, book: Arc<ScopeBook>) -> Self {
        Self {
            notifications: inner.notification_stream().fuse(),
            reverses: inner.reverse_requests().fuse(),
            inner,
            book,
            requests: JoinSet::new(),
            active: HashMap::new(),
        }
    }

    fn cancel_all(&mut self) {
        for (_, cancel) in self.active.drain() {
            cancel.cancel();
        }
    }

    fn start_request(&mut self, id: RequestId, request: ClientRequest) -> std::io::Result<()> {
        let method = request.method().to_owned();
        let mut value = serde_json::to_value(&request).map_err(std::io::Error::other)?;
        let params = value.get_mut("params").map(serde_json::Value::take);
        self.book
            .register_outbound(&request_id_value(&id), outbound_turn(&request));
        let cancel = CancellationToken::new();
        self.active.insert(id.clone(), cancel.clone());
        let inner = Arc::clone(&self.inner);
        // Keep the writer available for cancellation and reverse replies.
        // Own the tasks until receive joins them or the transport closes.
        self.requests.spawn(async move {
            let outcome = tokio::select! {
                biased;
                result = inner.request(&method, params, cancel.clone()) => result,
                _ = cancel.cancelled() => Err(McpRpcError::cancelled()),
            };
            (id, outcome)
        });
        Ok(())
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
        use futures::future::Either;
        use std::future::ready;

        // Register synchronously, before rmcp can dispatch a matching cancel.
        if let JsonRpcMessage::Request(request) = item {
            return Either::Left(ready(self.start_request(request.id, request.request)));
        }
        if handle_cancellation(&item, |id| {
            if let Some(cancel) = self.active.get(id) {
                cancel.cancel();
                self.book.finish_registered(&request_id_value(id), true);
            }
        }) {
            return Either::Left(ready(Ok(())));
        }
        let inner = Arc::clone(&self.inner);
        Either::Right(async move {
            let mut value = serde_json::to_value(item).map_err(std::io::Error::other)?;
            let params = value.get_mut("params").map(serde_json::Value::take);
            if let Some(method) = value.get("method").and_then(serde_json::Value::as_str) {
                inner
                    .notify(method, params)
                    .await
                    .map_err(std::io::Error::other)?;
            } else if let Some(id) = value.get_mut("id").map(serde_json::Value::take) {
                let outcome = if let Some(error) = value.get_mut("error") {
                    let data = error.get_mut("data").map(serde_json::Value::take);
                    Err(McpRpcError::new(
                        error
                            .get("code")
                            .and_then(serde_json::Value::as_i64)
                            .unwrap_or(-32603),
                        error
                            .get("message")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("mcp rpc error"),
                        data,
                    ))
                } else {
                    Ok(value["result"].take())
                };
                inner
                    .respond_reverse(id, outcome)
                    .await
                    .map_err(std::io::Error::other)?;
            }
            Ok(())
        })
    }

    async fn receive(&mut self) -> Option<rmcp::service::RxJsonRpcMessage<RoleClient>> {
        loop {
            tokio::select! {
                completed = self.requests.join_next(), if !self.requests.is_empty() => {
                    let (id, outcome) = completed?.ok()?;
                    self.active.remove(&id);
                    let id = request_id_value(&id);
                    self.book.finish_registered(&id, outcome.as_ref().is_err_and(rpc_uncertain));
                    let message = match outcome {
                        Ok(result) => serde_json::json!({"jsonrpc":"2.0","id":id,"result":result}),
                        Err(error) => serde_json::json!({"jsonrpc":"2.0","id":id,"error":{
                            "code":error.code,"message":error.message,"data":error.data
                        }}),
                    };
                    if let Ok(parsed) = serde_json::from_value(message) {
                        return Some(parsed);
                    }
                }
                reverse = self.reverses.next(), if !self.reverses.is_terminated() => {
                    if let Some(parsed) = reverse.and_then(reverse_to_message) {
                        return Some(parsed);
                    }
                }
                notification = self.notifications.next(), if !self.notifications.is_terminated() => {
                    if let Some(notification) = notification {
                        let mut message = serde_json::json!({"jsonrpc":"2.0","method":notification.method});
                        if let Some(params) = notification.params {
                            message["params"] = params;
                        }
                        if let Ok(parsed) = serde_json::from_value(message) {
                            return Some(parsed);
                        }
                    } else if self.inner.notification_eof_is_terminal() {
                        self.cancel_all();
                        return None;
                    }
                }
                else => std::future::pending::<()>().await,
            }
        }
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        self.cancel_all();
        self.requests.shutdown().await;
        Ok(())
    }
}

struct PeerTransport {
    peer: rmcp::service::Peer<RoleClient>,
    tool_timeout: Duration,
    lifetime: CancellationToken,
    notes: broadcast::WeakSender<McpNotification>,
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
        let result = tokio::select! {
            biased;
            _ = self.lifetime.cancelled() => return Err(McpRpcError::cancelled()),
            result = request_with_timeout(
                &self.peer, request, self.tool_timeout, &cancel, None, None,
            ) => result.map_err(map_rpc_error)?,
        };
        serde_json::to_value(result).map_err(|err| McpRpcError::new(-32603, err.to_string(), None))
    }

    async fn notify(
        &self,
        method: &str,
        params: Option<serde_json::Value>,
    ) -> Result<(), McpRpcError> {
        let notification = rmcp::model::ClientNotification::CustomNotification(
            rmcp::model::CustomNotification::new(method, params),
        );
        let send = self.peer.send_notification(notification);
        let timeout = self.tool_timeout;
        // A notification has no response id. A timed-out write can still
        // reach the peer, so do not retry it.
        tokio::select! {
            biased;
            _ = self.lifetime.cancelled() => Err(McpRpcError::cancelled()),
            result = tokio::time::timeout(timeout, send) => {
                result.unwrap_or(Err(ServiceError::Timeout { timeout })).map_err(map_rpc_error)
            }
        }
    }

    fn notification_stream(&self) -> McpNotificationStream {
        let Some(notes) = self.notes.upgrade() else {
            return Box::pin(futures::stream::empty());
        };
        let rx = notes.subscribe();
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
        rmcp::service::ServiceError::McpError(data) => McpRpcError::new(
            i64::from(data.code.0),
            crate::runtime::redact_status_error(data.message.as_ref()),
            data.data,
        ),
        rmcp::service::ServiceError::Cancelled { .. } => McpRpcError::cancelled(),
        rmcp::service::ServiceError::Timeout { .. } => {
            McpRpcError::new(-32001, "request timed out", None)
        }
        rmcp::service::ServiceError::TransportSend(_)
        | rmcp::service::ServiceError::TransportClosed => {
            McpRpcError::new(-32603, "mcp transport error", None)
        }
        other => McpRpcError::new(
            -32603,
            crate::runtime::redact_status_error(&other.to_string()),
            None,
        ),
    }
}

struct ScopedTransport<T> {
    inner: T,
    book: Arc<ScopeBook>,
}

impl<T> rmcp::transport::Transport<RoleClient> for ScopedTransport<T>
where
    T: rmcp::transport::Transport<RoleClient>,
{
    type Error = T::Error;

    fn send(
        &mut self,
        item: rmcp::service::TxJsonRpcMessage<RoleClient>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        let pending = if let JsonRpcMessage::Request(request) = &item {
            let id = request_id_value(&request.id);
            self.book
                .register_outbound(&id, outbound_turn(&request.request));
            Some((Arc::clone(&self.book), id))
        } else {
            handle_cancellation(&item, |id| {
                self.book.finish_registered(&request_id_value(id), true);
            });
            None
        };
        self.inner.send(item).inspect_err(move |_| {
            if let Some((book, id)) = pending {
                book.finish_registered(&id, true);
            }
        })
    }

    fn receive(
        &mut self,
    ) -> impl Future<Output = Option<rmcp::service::RxJsonRpcMessage<RoleClient>>> + Send {
        let book = Arc::clone(&self.book);
        let next = self.inner.receive();
        async move {
            let message = next.await;
            if let Some(id) = message.as_ref().and_then(inbound_response_id) {
                book.finish_response(&id);
            }
            message
        }
    }

    fn close(&mut self) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.inner.close()
    }
}

fn outbound_turn(request: &ClientRequest) -> Option<String> {
    request
        .extensions()
        .get::<OutboundTurn>()
        .and_then(|turn| turn.0.clone())
}

fn reverse_to_message(
    request: McpReverseRequest,
) -> Option<rmcp::service::RxJsonRpcMessage<RoleClient>> {
    let mut message = serde_json::json!({
        "jsonrpc": "2.0",
        "id": request.id,
        "method": request.method,
    });
    if let Some(params) = request.params {
        message["params"] = params;
    }
    let mut parsed: rmcp::service::RxJsonRpcMessage<RoleClient> =
        serde_json::from_value(message).ok()?;
    if let JsonRpcMessage::Request(body) = &mut parsed {
        let origin = match &request.origin {
            McpReverseOrigin::Outbound(id) => value_to_request_id(id)
                .map(InboundStreamOrigin::OutboundRequest)
                .unwrap_or(InboundStreamOrigin::Unassociated),
            McpReverseOrigin::Unassociated => InboundStreamOrigin::Unassociated,
        };
        body.request.extensions_mut().insert(origin);
    }
    Some(parsed)
}

fn inbound_response_id(
    message: &rmcp::service::RxJsonRpcMessage<RoleClient>,
) -> Option<serde_json::Value> {
    match message {
        JsonRpcMessage::Response(response) => Some(request_id_value(&response.id)),
        JsonRpcMessage::Error(error) => error.id.as_ref().map(request_id_value),
        _ => None,
    }
}

fn request_id_value(id: &RequestId) -> serde_json::Value {
    match id {
        NumberOrString::Number(number) => serde_json::Value::Number((*number).into()),
        NumberOrString::String(text) => serde_json::Value::String(text.to_string()),
    }
}

fn request_id_key(id: &RequestId) -> String {
    crate::scope::typed_id(&request_id_value(id))
}

fn value_to_request_id(id: &serde_json::Value) -> Option<RequestId> {
    match id {
        serde_json::Value::Number(number) => number.as_i64().map(NumberOrString::Number),
        serde_json::Value::String(text) => Some(NumberOrString::String(
            std::sync::Arc::<str>::from(text.as_str()),
        )),
        _ => None,
    }
}

fn elicitation_supported(request: &ElicitRequestParams) -> bool {
    matches!(
        request,
        ElicitRequestParams::FormElicitationParams { .. }
            | ElicitRequestParams::UrlElicitationParams { .. }
    )
}

fn scope_error(err: ReverseBindError) -> RmcpErrorData {
    let message = match err {
        ReverseBindError::AmbiguousConsumer => "shared MCP tunnel has no unambiguous consumer",
        ReverseBindError::Retired => "MCP source generation retired",
        ReverseBindError::UnboundOrigin => "reverse request origin is not an open outbound request",
    };
    RmcpErrorData::invalid_params(message, None)
}

fn outer_operation_uncertain(err: &ServiceError) -> bool {
    matches!(
        err,
        ServiceError::Cancelled { .. }
            | ServiceError::Timeout { .. }
            | ServiceError::TransportSend(_)
            | ServiceError::TransportClosed
    )
}

fn rpc_uncertain(err: &McpRpcError) -> bool {
    err.code == -32800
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

// PeerTransport also accepts raw notifications. Both forms use rmcp's local
// ids, which must never be forwarded to an injected provider's own id space.
fn handle_cancellation(
    item: &rmcp::service::TxJsonRpcMessage<RoleClient>,
    cancel: impl FnOnce(&RequestId),
) -> bool {
    use rmcp::model::ClientNotification;

    let JsonRpcMessage::Notification(notification) = item else {
        return false;
    };
    let id = match &notification.notification {
        ClientNotification::CancelledNotification(note) => note.params.request_id.clone(),
        ClientNotification::CustomNotification(note)
            if note.method == "notifications/cancelled" =>
        {
            note.params
                .as_ref()
                .and_then(|p| p.get("requestId"))
                .and_then(value_to_request_id)
        }
        _ => return false,
    };
    if let Some(id) = id {
        cancel(&id);
    }
    true
}

/// One deadline covers admission and the reply. The SDK's built-in timeout
/// waits for the cancellation write, which can itself be blocked by the peer.
pub(crate) async fn request_with_timeout(
    peer: &rmcp::service::Peer<RoleClient>,
    request: ClientRequest,
    timeout: Duration,
    cancel: &CancellationToken,
    commit: Option<rmcp::service::RequestCommit<'_>>,
    book: Option<&ScopeBook>,
) -> Result<ServerResult, ServiceError> {
    struct CancelOnDrop<'a> {
        peer: &'a rmcp::service::Peer<RoleClient>,
        book: Option<&'a ScopeBook>,
        id: Option<RequestId>,
        reason: &'static str,
    }

    impl Drop for CancelOnDrop<'_> {
        fn drop(&mut self) {
            let Some(id) = self.id.take() else { return };
            if let Some(book) = self.book {
                book.finish_registered(&request_id_value(&id), true);
            }
            let Ok(runtime) = tokio::runtime::Handle::try_current() else {
                return;
            };
            let peer = self.peer.clone();
            let reason = self.reason;
            runtime.spawn(async move {
                let notification = CancelledNotification::new(CancelledNotificationParam::new(
                    Some(id),
                    Some(reason.into()),
                ));
                let _ = tokio::time::timeout(
                    Duration::from_secs(crate::SHUTDOWN_GRACE_SECS),
                    peer.send_notification(notification.into()),
                )
                .await;
            });
        }
    }

    let mut pending = CancelOnDrop {
        peer,
        book,
        id: None,
        reason: "cancelled",
    };
    let operation = async {
        let guarded = commit.is_some();
        let send = async {
            let options = PeerRequestOptions::no_options();
            match commit {
                Some(commit) => {
                    peer.send_cancellable_request_guarded(request, options, commit)
                        .await
                }
                None => peer.send_cancellable_request(request, options).await,
            }
        };
        let handle = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ServiceError::Cancelled { reason: None }),
            result = send => result?,
        };
        // Arm before yielding again. A guarded helper start still owes the
        // caller its cleanup receipt after the request is committed.
        pending.id = Some(handle.id.clone());
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled(), if !guarded => return Err(ServiceError::Cancelled { reason: None }),
            result = handle.await_response() => result,
        };
        let completed = pending.id.take();
        if let (Some(id), Some(book), Err(err)) = (completed, book, &result) {
            let id = request_id_value(&id);
            if matches!(err, ServiceError::TransportClosed) {
                book.cancel_outer(&id);
            } else {
                book.finish_registered(&id, outer_operation_uncertain(err));
            }
        }
        result
    };
    match tokio::time::timeout(timeout, operation).await {
        Ok(result) => result,
        Err(_) => {
            pending.reason = RequestHandle::<RoleClient>::REQUEST_TIMEOUT_REASON;
            Err(ServiceError::Timeout { timeout })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::transport::{async_rw::AsyncRwTransport, Transport};

    fn ping() -> rmcp::model::ClientJsonRpcMessage {
        JsonRpcMessage::request(
            ClientRequest::PingRequest(Default::default()),
            RequestId::Number(7),
        )
    }

    fn test_transport(peer: &rmcp::service::Peer<RoleClient>) -> PeerTransport {
        PeerTransport {
            peer: peer.clone(),
            tool_timeout: Duration::from_millis(30),
            lifetime: CancellationToken::new(),
            notes: broadcast::channel(1).0.downgrade(),
        }
    }

    #[tokio::test]
    async fn blocked_notifications_respect_timeout_and_shutdown() {
        let (client, server) = tokio::io::duplex(1);
        let (reader, writer) = tokio::io::split(client);
        let mut service =
            rmcp::service::serve_directly((), AsyncRwTransport::new_client(reader, writer), None);
        let transport = test_transport(service.peer());
        let deadline = Duration::from_secs(2);
        let first =
            tokio::time::timeout(deadline, transport.notify("notifications/test", None)).await;
        let mut second = transport.notify("notifications/test", None);
        assert!(futures::poll!(&mut second).is_pending());
        transport.lifetime.cancel();
        let stopped = futures::poll!(&mut second);
        drop(server);
        service.close_with_timeout(deadline).await.unwrap().unwrap();
        assert!(matches!(first, Ok(Err(err)) if err.code == -32001));
        assert!(matches!(stopped, std::task::Poll::Ready(Err(err)) if err.code == -32800));
    }

    #[tokio::test]
    async fn cancellation_interrupts_a_request_waiting_for_peer_capacity() {
        use futures::FutureExt;

        let (input, _server) = tokio::io::duplex(1);
        let mut service = rmcp::service::serve_directly(
            (),
            AsyncRwTransport::new_client(input, tokio::io::sink()),
            None,
        );
        let transport = test_transport(service.peer());
        // Fill the SDK channel without yielding to its reader. Only the
        // channel's actual capacity should stop us, not Tokio's poll budget.
        let full = (0..4096).any(|_| {
            let send = transport.peer.send_cancellable_request(
                ClientRequest::PingRequest(Default::default()),
                PeerRequestOptions::no_options(),
            );
            tokio::task::unconstrained(send)
                .now_or_never()
                .transpose()
                .unwrap()
                .is_none()
        });
        assert!(full);
        let cancel = CancellationToken::new();
        let mut call = transport.request("test", None, cancel.clone());
        assert!(futures::poll!(&mut call).is_pending());
        cancel.cancel();
        let result = futures::poll!(&mut call);
        drop(call);
        service
            .close_with_timeout(Duration::from_secs(2))
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(result, std::task::Poll::Ready(Err(err)) if err.code == -32800));
    }

    #[tokio::test]
    async fn request_timeout_does_not_wait_for_a_blocked_cancel_write() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let (transport, server) = tokio::io::duplex(1);
        let (reader, writer) = tokio::io::split(transport);
        let mut service =
            rmcp::service::serve_directly((), AsyncRwTransport::new_client(reader, writer), None);
        let limit = Duration::from_millis(30);
        let mut lines = BufReader::new(server).lines();
        let deadline = Duration::from_secs(2);
        let token = CancellationToken::new();
        let call = request_with_timeout(
            service.peer(),
            ClientRequest::PingRequest(Default::default()),
            limit,
            &token,
            None,
            None,
        );
        // Stop draining the pipe after the request until the timeout reaches the caller.
        let (result, request) = tokio::join!(
            tokio::time::timeout(deadline, call),
            tokio::time::timeout(deadline, lines.next_line()),
        );
        let request = request
            .unwrap()
            .unwrap()
            .expect("peer receives the request");
        let request: serde_json::Value = serde_json::from_str(&request).unwrap();
        let notification = tokio::time::timeout(deadline, lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .expect("pending cancellation is delivered when the pipe drains");
        let cancel: serde_json::Value = serde_json::from_str(&notification).unwrap();
        assert_eq!(cancel["method"], "notifications/cancelled");
        assert_eq!(cancel["params"]["requestId"], request["id"]);
        assert_eq!(
            cancel["params"]["reason"],
            RequestHandle::<RoleClient>::REQUEST_TIMEOUT_REASON
        );
        drop(lines);
        service.close_with_timeout(deadline).await.unwrap().unwrap();
        assert!(matches!(result, Ok(Err(ServiceError::Timeout { timeout })) if timeout == limit));
    }

    #[tokio::test]
    async fn failed_send_releases_the_outbound_scope() {
        let mut transport = ScopedTransport {
            inner: AsyncRwTransport::new_client(tokio::io::empty(), tokio::io::sink()),
            book: ScopeBook::shared("docs", "sess", Arc::new(|| 1)),
        };
        transport.close().await.unwrap();
        assert!(transport.send(ping()).await.is_err());
        assert_eq!(
            transport
                .book
                .bind_request(ReverseOrigin::Outbound("n:7"))
                .unwrap_err(),
            ReverseBindError::UnboundOrigin
        );
    }

    #[tokio::test]
    async fn stringified_response_id_releases_the_numeric_scope() {
        let reply = b"{\"jsonrpc\":\"2.0\",\"id\":\"7\",\"result\":{}}\n";
        let mut transport = ScopedTransport {
            inner: AsyncRwTransport::new_client(&reply[..], tokio::io::sink()),
            book: ScopeBook::shared("docs", "sess", Arc::new(|| 1)),
        };
        transport.send(ping()).await.unwrap();
        assert!(transport
            .book
            .bind_request(ReverseOrigin::Outbound("s:7"))
            .is_err());
        transport.receive().await.unwrap();
        assert_eq!(
            transport
                .book
                .bind_request(ReverseOrigin::Outbound("n:7"))
                .unwrap_err(),
            ReverseBindError::UnboundOrigin
        );
    }
}
