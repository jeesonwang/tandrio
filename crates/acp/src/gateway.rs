//! SDK gateway. Invalid connection state is -32600. Bad shapes stay -32602.

use std::collections::HashMap;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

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
use tools::{AtomicPermission, NativeCommandBackend, NativeFileBackend, SessionPolicy};

use crate::agent::build_router;
use crate::error::{AcpResult, ProtocolError};
use crate::factory::{
    execution_owner, FactoryContext, ProviderOverlaySnapshot, SessionBindings, SessionFactory,
    SessionStart,
};
use crate::limits::ServerLimits;
use crate::mcp::CancelResource;
use crate::protocol::ProtocolFlavor;
use crate::resources::ResourceRegistry;
use crate::sdk_transport::WriteTicket;
use crate::sdk_transport::{GatedWrite, SdkTransportControl};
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
    phase: Mutex<Phase>,
    pub generation: AtomicU64,
    pub pending_reverse: Arc<AtomicUsize>,
    pub cancels: AtomicUsize,
    pub capabilities: Mutex<Value>,
    pub inbound: Arc<Mutex<crate::transport::InboundBudget>>,
    pub peer_rx: Mutex<Option<mpsc::UnboundedReceiver<PeerCmd>>>,
    pub next_message: AtomicU64,
    pub peer: ClientPeer,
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
        let lifecycle =
            SessionLifecycleService::from_factory(factory, Arc::clone(&resources), options.limits);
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
        };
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
            phase: Mutex::new(Phase::New),
            generation: AtomicU64::new(0),
            pending_reverse,
            cancels: AtomicUsize::new(0),
            capabilities: Mutex::new(Value::Null),
            inbound,
            peer_rx: Mutex::new(Some(peer_rx)),
            next_message: AtomicU64::new(1),
            peer,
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
        build_router(Arc::clone(&self.inner))
            .connect_to(streams)
            .await
            .map_err(from_sdk)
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

    pub(crate) fn next_message_id(&self) -> String {
        let id = self.next_message.fetch_add(1, Ordering::Relaxed);
        format!("m-{id}")
    }

    pub(crate) fn note_cancel(&self) {
        self.cancels.fetch_add(1, Ordering::SeqCst);
    }

    pub(crate) fn take_peer_rx(&self) -> Option<mpsc::UnboundedReceiver<PeerCmd>> {
        self.peer_rx.lock().expect("peer").take()
    }

    pub(crate) fn bindings(&self, cwd: PathBuf) -> AcpResult<SessionBindings> {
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
        Ok(SessionBindings {
            workspace: workspace.clone(),
            backends: ToolBackends {
                files,
                commands: Arc::new(NativeCommandBackend::new()),
                discovery_files,
            },
            permission: Arc::new(AtomicPermission::deny_by_default()),
            mcp_interaction: Arc::new(DeclineInteraction),
            mcp_bindings: Vec::new(),
            delivery: EventDeliveryPolicy::Native,
            content_budget: Arc::clone(&self.content),
            cancel: self.shutdown.child_token(),
        })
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

    pub(crate) fn owner(&self, session_id: &str) -> ResourceOwner {
        ResourceOwner {
            connection: self.connection_id,
            execution: execution_owner(session_id),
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

pub(crate) fn from_sdk(error: Error) -> ProtocolError {
    ProtocolError::new(i32::from(error.code), error.message)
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
