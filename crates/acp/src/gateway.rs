//! SDK gateway. Invalid connection state is -32600. Bad shapes stay -32602.

use std::collections::HashMap;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use agent_client_protocol::schema::v1;
use agent_client_protocol::{ByteStreams, ConnectTo, Error};
use async_trait::async_trait;
use chat::SessionStorageLayout;
use futures::io::{AsyncRead, AsyncWrite};
use mcp::{
    McpElicitation, McpElicitationReply, McpInteractionError, McpInteractionHandler, McpSource,
};
use protocol::{ContentBudget, WorkspaceIdentity};
use serde_json::Value;
use shell::{EventDeliveryPolicy, ToolBackends};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tools::{
    NativeFileBackend, PermissionDecision, PermissionGrant, PermissionHandle, PermissionPreview,
    SessionPolicy,
};

use crate::agent::build_router;
use crate::error::{AcpResult, ProtocolError};
use crate::factory::{
    FactoryContext, ProviderOverlaySnapshot, SessionBindings, SessionFactory, SessionStart,
};
use crate::limits::ServerLimits;
use crate::mcp::CancelResource;
use crate::protocol::ProtocolFlavor;
use crate::resources::ResourceRegistry;
use crate::sdk_transport::WriteTicket;
use crate::sdk_transport::{GatedWrite, SdkTransportControl};
use crate::session::{SessionLinks, SessionPermit, TurnSlots};
use crate::session_lifecycle::SessionLifecycleService;
use crate::transport::{ClientMethod, ConnectionId, OrderedOutbox, OutboundAction, ResourceOwner};

pub struct WorkspaceProfile {
    pub namespace: String,
    pub writable_roots: Vec<PathBuf>,
}

pub struct AcpServerOptions {
    pub limits: ServerLimits,
    pub storage: SessionStorageLayout,
    pub workspace: WorkspaceProfile,
    pub shutdown: CancellationToken,
}

enum Phase {
    New,
    Ready {
        #[allow(dead_code)]
        flavor: ProtocolFlavor,
    },
    Closed,
}

pub(crate) struct PeerRequest {
    pub method: ClientMethod,
    pub params: Value,
    pub cancel: CancellationToken,
    pub reply: oneshot::Sender<AcpResult<Value>>,
}

pub(crate) enum PeerCmd {
    Request(PeerRequest),
    Notify {
        method: String,
        params: Value,
        ticket: WriteTicket,
    },
}

pub(crate) struct GatewayInner {
    pub connection_id: ConnectionId,
    pub limits: ServerLimits,
    pub control: SdkTransportControl,
    pub outbox: OrderedOutbox,
    pub lifecycle: SessionLifecycleService,
    pub content: Arc<ContentBudget>,
    #[allow(dead_code)]
    pub storage: SessionStorageLayout,
    pub workspace: WorkspaceProfile,
    pub shutdown: CancellationToken,
    shell_helper: Mutex<Option<Arc<dyn crate::client_terminal::TerminalHelper>>>,
    shared_helper_root: Mutex<Option<PathBuf>>,
    phase: Mutex<Phase>,
    pub generation: AtomicU64,
    pub pending_reverse: Arc<AtomicUsize>,
    pub cancels: AtomicUsize,
    pub capabilities: Mutex<Value>,
    pub inbound: Arc<Mutex<crate::transport::InboundBudget>>,
    pub peer_rx: Mutex<Option<mpsc::UnboundedReceiver<PeerCmd>>>,
    pub peer: ClientPeer,
    pub transport_stop: CancellationToken,
}

#[derive(Clone)]
pub struct Gateway {
    pub(crate) inner: Arc<GatewayInner>,
}

impl Gateway {
    pub fn new(factory: Arc<dyn SessionFactory>, options: AcpServerOptions) -> Self {
        let connection_id = ConnectionId::fresh();
        let outbox = OrderedOutbox::new(options.limits);
        let control = outbox.control();
        let resources = ResourceRegistry::new(connection_id, options.shutdown.clone());
        let (peer_tx, peer_rx) = mpsc::unbounded_channel();
        let pending_reverse = Arc::new(AtomicUsize::new(0));
        let inbound = Arc::new(Mutex::new(crate::transport::InboundBudget::from_limits(
            &options.limits,
        )));
        let content = ContentBudget::new(usize::MAX / 4, options.limits.content_resource_bytes);
        let peer = ClientPeer {
            tx: peer_tx.clone(),
            resources: Arc::clone(&resources),
            pending: Arc::clone(&pending_reverse),
            limit: options.limits.reverse_rpcs_per_connection,
            permissions_per_session: options.limits.permissions_per_session,
            session_permissions: Arc::new(Mutex::new(HashMap::new())),
            outbox: outbox.clone(),
            connection: connection_id,
        };
        let notify_peer = peer.clone();
        let transport_stop = CancellationToken::new();
        let close_connection = transport_stop.clone();
        let links = SessionLinks {
            notify: Arc::new(move |method, params| notify_peer.notify(method, params)),
            outbox: outbox.clone(),
            limits: options.limits,
            turns: Arc::new(TurnSlots::new(options.limits.parallel_foreground_turns)),
            connection: connection_id,
            response_gate: Arc::new(tokio::sync::Mutex::new(())),
            close_connection: Arc::new(move || close_connection.cancel()),
        };
        let lifecycle = SessionLifecycleService::from_factory(
            factory,
            Arc::clone(&resources),
            options.limits,
            links,
        );
        let inner = Arc::new(GatewayInner {
            connection_id,
            limits: options.limits,
            control,
            outbox,
            lifecycle,
            content,
            storage: options.storage,
            workspace: options.workspace,
            shutdown: options.shutdown.clone(),
            shell_helper: Mutex::new(None),
            shared_helper_root: Mutex::new(None),
            phase: Mutex::new(Phase::New),
            generation: AtomicU64::new(0),
            pending_reverse,
            cancels: AtomicUsize::new(0),
            capabilities: Mutex::new(Value::Null),
            inbound,
            peer_rx: Mutex::new(Some(peer_rx)),
            peer,
            transport_stop,
        });
        let watch = Arc::clone(&inner);
        let shutdown = options.shutdown.clone();
        tokio::spawn(async move {
            shutdown.cancelled().await;
            *watch.phase.lock().expect("phase") = Phase::Closed;
        });
        Self { inner }
    }

    pub fn control(&self) -> SdkTransportControl {
        self.inner.control.clone()
    }

    pub fn outbox(&self) -> OrderedOutbox {
        self.inner.outbox.clone()
    }

    pub fn peer(&self) -> ClientPeer {
        self.inner.peer.clone()
    }

    /// Use the Task 13 helper for client terminals. The client receives the
    /// helper program and opaque args, not an agent-local path.
    pub fn set_shell_helper(&self, helper: Arc<dyn crate::client_terminal::TerminalHelper>) {
        *self.inner.shell_helper.lock().expect("helper") = Some(helper);
    }

    /// Explicitly shared helper root. A path inside the workspace is ignored.
    pub fn set_shared_helper_root(&self, root: PathBuf) {
        *self.inner.shared_helper_root.lock().expect("root") = Some(root);
    }

    pub fn connection_id(&self) -> ConnectionId {
        self.inner.connection_id
    }

    pub fn lifecycle(&self) -> SessionLifecycleService {
        self.inner.lifecycle.clone()
    }

    /// Inputs for one `session/new`, including that call's cancel token.
    pub fn open_inputs(&self, cwd: PathBuf) -> AcpResult<(SessionStart, SessionBindings)> {
        let bindings = self.inner.bindings(cwd)?;
        let start = self.inner.start_for(bindings.workspace.clone());
        Ok((start, bindings))
    }

    pub fn pending_reverse_requests(&self) -> usize {
        self.inner.pending_reverse.load(Ordering::SeqCst)
    }

    pub fn session_count(&self) -> usize {
        self.inner.lifecycle.session_count()
    }

    pub fn generation(&self) -> u64 {
        self.inner.generation.load(Ordering::SeqCst)
    }

    pub fn cancel_count(&self) -> usize {
        self.inner.cancels.load(Ordering::SeqCst)
    }

    pub fn observed_capabilities(&self) -> Value {
        self.inner
            .capabilities
            .lock()
            .expect("capabilities")
            .clone()
    }

    pub fn content_bytes(&self) -> usize {
        self.inner.content.snapshot().bytes
    }

    pub fn response_ticket(&self, id: &str) -> Option<WriteTicket> {
        let key = crate::protocol::response_flush_key(id);
        self.inner
            .outbox
            .remembered_response(&key)
            .or_else(|| self.inner.control.admitted_response(&key))
    }

    pub async fn serve_streams<R, W>(&self, incoming: R, outgoing: W) -> AcpResult<()>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let streams = ByteStreams::new(
            GatedWrite::new(outgoing, self.inner.control.clone()),
            LimitedRead::new(incoming, self.inner.limits.frame_bytes.max(1)),
        )
        .with_budget_hook(self.inner.outbox.hook());
        let stop = self.inner.transport_stop.clone();
        tokio::select! {
            result = build_router(Arc::clone(&self.inner)).connect_to(streams) => {
                result.map_err(from_sdk)
            }
            _ = stop.cancelled() => Ok(()),
        }
    }

    pub async fn serve_stdio(&self) -> AcpResult<()> {
        // Same adapter as the SDK stdio transport. AllowStdIo would read on a worker.
        let incoming = blocking::Unblock::new(std::io::stdin());
        let outgoing = blocking::Unblock::new(std::io::stdout());
        self.serve_streams(incoming, outgoing).await
    }
}

pub async fn run_stdio(
    factory: Arc<dyn SessionFactory>,
    options: AcpServerOptions,
) -> AcpResult<()> {
    Gateway::new(factory, options).serve_stdio().await
}

#[derive(Clone)]
pub struct ClientPeer {
    tx: mpsc::UnboundedSender<PeerCmd>,
    resources: Arc<ResourceRegistry>,
    pending: Arc<AtomicUsize>,
    limit: usize,
    permissions_per_session: usize,
    session_permissions: Arc<Mutex<HashMap<String, usize>>>,
    outbox: OrderedOutbox,
    connection: ConnectionId,
}

impl ClientPeer {
    /// Register the reverse-request resource before the connection task sends it.
    pub async fn request(
        &self,
        method: ClientMethod,
        params: Value,
        owner: ResourceOwner,
        cancel: CancellationToken,
    ) -> AcpResult<Value> {
        let session_limited = matches!(
            method,
            ClientMethod::RequestPermission | ClientMethod::CreateElicitation
        );
        let session_id = owner.execution.session_id.clone();
        let _pending = {
            let mut sessions = self
                .session_permissions
                .lock()
                .expect("session permissions");
            if session_limited {
                let count = sessions.get(&session_id).copied().unwrap_or(0);
                if count >= self.permissions_per_session {
                    return Err(ProtocolError::internal("session permission limit"));
                }
            }
            if self.pending.load(Ordering::SeqCst) >= self.limit {
                return Err(ProtocolError::internal("reverse rpc limit"));
            }
            if session_limited {
                *sessions.entry(session_id.clone()).or_insert(0) += 1;
            }
            self.pending.fetch_add(1, Ordering::SeqCst);
            PendingCount {
                pending: Arc::clone(&self.pending),
                session: session_limited
                    .then(|| (Arc::clone(&self.session_permissions), session_id)),
            }
        };
        let lease = self
            .resources
            .register(owner, Box::new(CancelResource::new(cancel.clone())))?;
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(PeerCmd::Request(PeerRequest {
                method,
                params,
                cancel,
                reply,
            }))
            .map_err(|_| ProtocolError::internal("peer loop closed"))?;
        let result = rx
            .await
            .map_err(|_| ProtocolError::internal("peer loop dropped the reply"))?;
        drop(lease);
        result
    }

    pub fn connection_id(&self) -> ConnectionId {
        self.connection
    }

    pub fn notify(&self, method: &str, params: Value) -> AcpResult<WriteTicket> {
        let ticket = self
            .outbox
            .enqueue(OutboundAction::notification(method, params.clone()))?;
        if self
            .tx
            .send(PeerCmd::Notify {
                method: method.to_string(),
                params,
                ticket,
            })
            .is_err()
        {
            self.outbox.release_unsent(ticket);
            return Err(ProtocolError::internal("peer loop closed"));
        }
        Ok(ticket)
    }
}

struct PendingCount {
    pending: Arc<AtomicUsize>,
    session: Option<(Arc<Mutex<HashMap<String, usize>>>, String)>,
}

impl Drop for PendingCount {
    fn drop(&mut self) {
        self.pending.fetch_sub(1, Ordering::SeqCst);
        let Some((sessions, session_id)) = &self.session else {
            return;
        };
        let mut sessions = sessions.lock().expect("session permissions");
        if let Some(count) = sessions.get_mut(session_id) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                sessions.remove(session_id);
            }
        }
    }
}

pub(crate) struct InboundGuard {
    budget: Arc<Mutex<crate::transport::InboundBudget>>,
    items: usize,
    bytes: usize,
}

impl Drop for InboundGuard {
    fn drop(&mut self) {
        self.budget
            .lock()
            .expect("inbound")
            .release(self.items, self.bytes);
    }
}

impl GatewayInner {
    pub(crate) fn ensure_ready(&self) -> Result<(), Error> {
        match *self.phase.lock().expect("phase") {
            Phase::Ready { .. } => Ok(()),
            Phase::New => Err(Error::invalid_request().data("connection is not initialized")),
            Phase::Closed => Err(Error::invalid_request().data("connection is closed")),
        }
    }

    pub(crate) fn mark_ready(&self, flavor: ProtocolFlavor) -> Result<(), Error> {
        let mut phase = self.phase.lock().expect("phase");
        if !matches!(*phase, Phase::New) {
            return Err(Error::invalid_request().data("connection is already initialized"));
        }
        *phase = Phase::Ready { flavor };
        self.generation.store(1, Ordering::SeqCst);
        Ok(())
    }

    pub(crate) fn store_capabilities(&self, capabilities: impl serde::Serialize) {
        if let Ok(value) = serde_json::to_value(capabilities) {
            *self.capabilities.lock().expect("capabilities") = value;
        }
    }

    pub(crate) fn admit_inbound(&self, bytes: usize) -> Result<InboundGuard, Error> {
        let bytes = bytes.max(1);
        let mut inbound = self.inbound.lock().expect("inbound");
        inbound.try_admit(1, bytes).map_err(to_sdk)?;
        Ok(InboundGuard {
            budget: Arc::clone(&self.inbound),
            items: 1,
            bytes,
        })
    }

    pub(crate) fn note_cancel(&self) {
        self.cancels.fetch_add(1, Ordering::SeqCst);
    }

    pub(crate) fn take_peer_rx(&self) -> Option<mpsc::UnboundedReceiver<PeerCmd>> {
        self.peer_rx.lock().expect("peer").take()
    }

    pub(crate) fn bindings(&self, cwd: PathBuf) -> AcpResult<SessionBindings> {
        let terminal_cwd = cwd.clone();
        let workspace = WorkspaceIdentity::new(
            self.workspace.namespace.clone(),
            cwd,
            self.workspace.writable_roots.clone(),
        )
        .map_err(|error| ProtocolError::invalid_params(error.to_string()))?;
        let policy = SessionPolicy::default();
        let authority = "native".to_string();
        let files_lock = tools::workspace_mutations().lock_for(&authority);
        let discovery_lock = tools::workspace_mutations().lock_for(&authority);
        let files = Arc::new(NativeFileBackend::new(
            workspace.clone(),
            policy.clone(),
            files_lock,
        ));
        let discovery_files = Arc::new(NativeFileBackend::new(
            workspace.clone(),
            policy,
            discovery_lock,
        ));
        let permit = Arc::new(SessionPermit::default());
        let fs_caps = self.fs_caps(Arc::clone(&permit));
        let commands = crate::client_terminal::select_command_backend(
            self.terminal_caps(Arc::clone(&permit), &terminal_cwd),
            self.lifecycle.registry(),
        )?;
        let permission = Arc::new(AcpPermission::new(
            Arc::clone(&permit),
            self.peer.clone(),
            self.connection_id,
        ));
        Ok(SessionBindings {
            workspace: workspace.clone(),
            backends: ToolBackends {
                files,
                commands,
                discovery_files,
            },
            permission,
            permission_slot: Some(permit),
            mcp_interaction: Arc::new(DeclineInteraction),
            mcp_bindings: Vec::new(),
            delivery: EventDeliveryPolicy::Reliable(Arc::clone(&self.content)),
            content_budget: Arc::clone(&self.content),
            cancel: self.shutdown.child_token(),
            fs_caps,
            workspace_mcp: None,
        })
    }

    fn fs_caps(&self, permit: Arc<SessionPermit>) -> crate::client_fs::FsCaps {
        let v2 = matches!(
            *self.phase.lock().expect("phase"),
            Phase::Ready {
                flavor: ProtocolFlavor::V2
            }
        );
        let stored = self.capabilities.lock().expect("capabilities").clone();
        let read = stored
            .pointer("/fs/readTextFile")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let write = stored
            .pointer("/fs/writeTextFile")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut caps =
            crate::client_fs::FsCaps::new(read, write).with_timeout(self.limits.short_rpc);
        if v2 {
            caps = caps.v2();
        }
        caps.with_peer(self.peer.clone(), "").with_permit(permit)
    }

    fn terminal_caps(
        &self,
        permit: Arc<SessionPermit>,
        cwd: &std::path::Path,
    ) -> crate::client_terminal::TerminalCaps {
        let v2 = matches!(
            *self.phase.lock().expect("phase"),
            Phase::Ready {
                flavor: ProtocolFlavor::V2
            }
        );
        let stored = self.capabilities.lock().expect("capabilities").clone();
        let terminal = stored
            .pointer("/terminal")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let caps = crate::client_terminal::TerminalCaps::new(terminal)
            .with_timeout(self.limits.short_rpc)
            .with_peer(self.peer.clone(), "")
            .with_permit(permit);
        if v2 {
            return caps.v2();
        }
        if !terminal {
            return caps;
        }
        if let Some(helper) = self.shell_helper.lock().expect("helper").clone() {
            return caps.with_helper(helper);
        }
        if let Some(root) = self.shared_helper_root.lock().expect("root").clone() {
            if root.is_absolute() && !root.starts_with(cwd) && !cwd.starts_with(&root) {
                return caps.shared(root);
            }
        }
        if shares_local_filesystem(&self.workspace.namespace) {
            return caps.shared(crate::client_terminal::private_terminal_root(cwd));
        }
        caps.remote()
    }

    pub(crate) fn start_for(&self, workspace: WorkspaceIdentity) -> SessionStart {
        SessionStart {
            context: FactoryContext {
                connection: self.connection_id,
                providers: ProviderOverlaySnapshot::default(),
                auth_generation: self.generation.load(Ordering::SeqCst),
            },
            workspace,
            resume_path: None,
            mcp_servers: Default::default(),
            max_turns: None,
        }
    }
}

struct DeclineInteraction;

#[async_trait]
impl McpInteractionHandler for DeclineInteraction {
    async fn elicit(
        &self,
        _source: McpSource,
        request: McpElicitation,
        cancel: CancellationToken,
    ) -> Result<McpElicitationReply, McpInteractionError> {
        if cancel.is_cancelled() {
            return Err(McpInteractionError::Cancelled);
        }
        Ok(McpElicitationReply {
            request_id: request.request_id().to_string(),
            action: "decline".into(),
            content: None,
        })
    }
}

fn shares_local_filesystem(namespace: &str) -> bool {
    matches!(namespace, "local" | "native")
}

pub(crate) fn from_sdk(error: Error) -> ProtocolError {
    // SDK channel loss is `-32603` "Internal error" with the real cause in `data`.
    let mut mapped = ProtocolError::new(i32::from(error.code), error.message);
    if let Some(data) = error.data {
        mapped = mapped.with_data(data);
    }
    mapped
}

pub(crate) fn to_sdk(error: ProtocolError) -> Error {
    let mut sdk = Error::new(error.code, error.message);
    if let Some(data) = error.data {
        sdk = sdk.data(data);
    }
    sdk
}

struct LimitedRead<R> {
    inner: R,
    max_line: usize,
    line_len: usize,
    failed: bool,
}

impl<R> LimitedRead<R> {
    fn new(inner: R, max_line: usize) -> Self {
        Self {
            inner,
            max_line,
            line_len: 0,
            failed: false,
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for LimitedRead<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        if this.failed {
            return Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "frame exceeds limit",
            )));
        }
        match Pin::new(&mut this.inner).poll_read(cx, buf) {
            Poll::Ready(Ok(0)) => Poll::Ready(Ok(0)),
            Poll::Ready(Ok(read)) => {
                for byte in &buf[..read] {
                    if *byte == b'\n' {
                        this.line_len = 0;
                    } else {
                        this.line_len = this.line_len.saturating_add(1);
                        if this.line_len > this.max_line {
                            this.failed = true;
                            return Poll::Ready(Err(std::io::Error::new(
                                std::io::ErrorKind::InvalidData,
                                "frame exceeds limit",
                            )));
                        }
                    }
                }
                Poll::Ready(Ok(read))
            }
            other => other,
        }
    }
}

struct AcpPermission {
    permit: Arc<SessionPermit>,
    peer: ClientPeer,
    connection: ConnectionId,
    bypass: std::sync::atomic::AtomicBool,
    accept_edits: std::sync::atomic::AtomicBool,
    grants: Mutex<std::collections::HashSet<PermissionGrant>>,
}

impl AcpPermission {
    fn new(permit: Arc<SessionPermit>, peer: ClientPeer, connection: ConnectionId) -> Self {
        Self {
            permit,
            peer,
            connection,
            bypass: std::sync::atomic::AtomicBool::new(false),
            accept_edits: std::sync::atomic::AtomicBool::new(false),
            grants: Mutex::new(std::collections::HashSet::new()),
        }
    }
}

struct CancelOnDrop(Option<CancellationToken>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(token) = self.0.take() {
            token.cancel();
        }
    }
}

#[async_trait]
impl PermissionHandle for AcpPermission {
    async fn request(
        &self,
        name: &str,
        summary: &str,
        grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        let preview = PermissionPreview {
            call_id: String::new(),
            summary: summary.to_string(),
            display: None,
            source_agent_id: None,
        };
        self.request_preview(name, &preview, grant).await
    }

    async fn request_preview(
        &self,
        name: &str,
        preview: &PermissionPreview,
        grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        let session_id = self.permit.id();
        if session_id.is_empty() {
            return PermissionDecision::Deny;
        }
        let mut fields = v1::ToolCallUpdateFields::new().title(preview.summary.clone());
        if let Some(display) = &preview.display {
            let kind = match display {
                tools::ToolDisplayData::Execute(_) | tools::ToolDisplayData::Task(_) => {
                    v1::ToolKind::Execute
                }
                tools::ToolDisplayData::Edit(edit)
                    if matches!(edit.kind, tools::EditKind::Delete) =>
                {
                    v1::ToolKind::Delete
                }
                tools::ToolDisplayData::Edit(_) => v1::ToolKind::Edit,
                tools::ToolDisplayData::Read(_) | tools::ToolDisplayData::List(_) => {
                    v1::ToolKind::Read
                }
                tools::ToolDisplayData::Search(_) => v1::ToolKind::Search,
                tools::ToolDisplayData::Mcp(_) => v1::ToolKind::Fetch,
                tools::ToolDisplayData::Skill(_) => v1::ToolKind::Other,
            };
            fields = fields.kind(kind);
        }
        let call_id = if preview.call_id.is_empty() {
            name.to_string()
        } else {
            preview.call_id.clone()
        };
        let request = v1::RequestPermissionRequest::new(
            session_id.clone(),
            v1::ToolCallUpdate::new(call_id, fields),
            vec![
                v1::PermissionOption::new(
                    "allow-once",
                    "Allow once",
                    v1::PermissionOptionKind::AllowOnce,
                ),
                v1::PermissionOption::new(
                    "allow-always",
                    "Allow always",
                    v1::PermissionOptionKind::AllowAlways,
                ),
                v1::PermissionOption::new(
                    "reject-once",
                    "Reject once",
                    v1::PermissionOptionKind::RejectOnce,
                ),
            ],
        );
        let params = match serde_json::to_value(&request) {
            Ok(params) => params,
            Err(_) => return PermissionDecision::Deny,
        };
        let cancel = CancellationToken::new();
        let mut cancel_on_drop = CancelOnDrop(Some(cancel.clone()));
        let owner = ResourceOwner::new(self.connection, session_id);
        let result = self
            .peer
            .request(
                ClientMethod::RequestPermission,
                params,
                owner,
                cancel.clone(),
            )
            .await;
        cancel_on_drop.0.take();
        let Ok(value) = result else {
            return if cancel.is_cancelled() {
                PermissionDecision::Cancelled
            } else {
                PermissionDecision::Deny
            };
        };
        let Ok(response) = serde_json::from_value::<v1::RequestPermissionResponse>(value) else {
            return PermissionDecision::Deny;
        };
        match response.outcome {
            v1::RequestPermissionOutcome::Cancelled => PermissionDecision::Cancelled,
            v1::RequestPermissionOutcome::Selected(selected) => {
                match selected.option_id.0.as_ref() {
                    "allow-once" => PermissionDecision::Allow,
                    "allow-always" => {
                        if let Some(grant) = grant {
                            self.grant(grant);
                        }
                        PermissionDecision::Allow
                    }
                    _ => PermissionDecision::Deny,
                }
            }
            _ => PermissionDecision::Deny,
        }
    }

    fn set_bypass(&self, on: bool) {
        self.bypass.store(on, Ordering::SeqCst);
    }

    fn bypass(&self) -> bool {
        self.bypass.load(Ordering::SeqCst)
    }

    fn set_accept_edits(&self, on: bool) {
        self.accept_edits.store(on, Ordering::SeqCst);
    }

    fn accept_edits(&self) -> bool {
        self.accept_edits.load(Ordering::SeqCst)
    }

    fn grant(&self, grant: PermissionGrant) {
        self.grants.lock().expect("permission grants").insert(grant);
    }

    fn is_granted(&self, grant: &PermissionGrant) -> bool {
        self.grants
            .lock()
            .expect("permission grants")
            .contains(grant)
    }
}
