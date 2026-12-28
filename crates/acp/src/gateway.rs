//! SDK gateway. Invalid connection state is -32600. Bad shapes stay -32602.

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll};

use agent_client_protocol::{ByteStreams, ConnectTo, Error};
use async_trait::async_trait;
use chat::SessionStorageLayout;
use futures::io::{AsyncRead, AsyncWrite};
use protocol::{ContentBudget, WorkspaceIdentity};
use serde_json::Value;
use shell::{EventDeliveryPolicy, ToolBackends};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use tools::{interaction::InteractionHandle, NativeFileBackend, SessionPolicy};

use crate::agent::build_router;
use crate::error::{AcpResult, ProtocolError};
use crate::factory::{FactoryContext, SessionBindings, SessionFactory, SessionStart};
use crate::limits::ServerLimits;
use crate::mcp::CancelResource;
use crate::protocol::ProtocolFlavor;
use crate::resources::{ResourceLease, ResourceRegistry};
use crate::sdk_transport::WriteTicket;
use crate::sdk_transport::{GatedWrite, SdkTransportControl};
use crate::session::{SessionLinks, SessionPermit, TurnSlots};
use crate::session_lifecycle::SessionLifecycleService;
use crate::transport::{ClientMethod, ConnectionId, OrderedOutbox, ResourceOwner};

#[cfg(test)]
type NotificationReservationHook = Box<dyn FnOnce(WriteTicket)>;

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_AFTER_NOTIFICATION_RESERVATION:
        std::cell::RefCell<Option<NotificationReservationHook>> =
        const { std::cell::RefCell::new(None) };
}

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
    Ready { flavor: ProtocolFlavor },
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
        workspace: Option<Arc<protocol::ContentWorkspace>>,
        content: Option<protocol::ContentReservation>,
    },
}

pub(crate) struct GatewayInner {
    pub connection_id: ConnectionId,
    pub limits: ServerLimits,
    pub control: SdkTransportControl,
    pub outbox: OrderedOutbox,
    pub lifecycle: SessionLifecycleService,
    pub mcp_registry: crate::AcpMcpRegistry,
    pub content: Arc<ContentBudget>,
    pub workspace: WorkspaceProfile,
    pub shutdown: CancellationToken,
    shutdown_watcher: Mutex<Option<AbortOnDropHandle<()>>>,
    shell_helper: Mutex<Option<Arc<dyn crate::client_terminal::TerminalHelper>>>,
    workspace_mcp: Mutex<Option<mcp::McpWorkspaceBinding>>,
    shared_helper_root: Mutex<Option<PathBuf>>,
    secure_entry_url: Mutex<Option<crate::SecureEntryUrl>>,
    phase: Mutex<Phase>,
    pub generation: AtomicU64,
    pub catalog: Arc<crate::factory::CatalogAccess>,
    pub auth: Mutex<Option<Arc<crate::ConnectionAuth>>>,
    pub terminal_login_ready: AtomicBool,
    pub terminal_login_config: Mutex<Option<PathBuf>>,
    pub terminal_login_handoff: Mutex<Option<Arc<dyn crate::TerminalAuthHandoff>>>,
    pub pending_reverse: Arc<AtomicUsize>,
    pub cancels: AtomicUsize,
    pub capabilities: Arc<Mutex<Value>>,
    pub extensions: Mutex<crate::extensions::NegotiatedExtensions>,
    pub inbound: Arc<Mutex<crate::transport::InboundBudget>>,
    pub peer_rx: Mutex<Option<mpsc::UnboundedReceiver<PeerCmd>>>,
    pub peer: ClientPeer,
    pub transport_stop: CancellationToken,
    interactions: Arc<InteractionAuthority>,
    hosted: Mutex<Vec<ConnectionId>>,
    stdio_receipt: Mutex<Option<crate::stdio::Receipt>>,
}

struct BoundInteraction {
    connection: ConnectionId,
    handle: Weak<crate::interaction::AcpInteraction>,
}

pub(crate) struct InteractionAuthority {
    state: Mutex<InteractionAuthorityState>,
}
pub(crate) struct InteractionAuthorityState {
    pub(crate) revocation: CancellationToken,
    interactions: Vec<BoundInteraction>,
}
impl InteractionAuthority {
    fn new() -> Self {
        Self {
            state: Mutex::new(InteractionAuthorityState {
                revocation: CancellationToken::new(),
                interactions: Vec::new(),
            }),
        }
    }
    pub(crate) fn lock(&self) -> std::sync::MutexGuard<'_, InteractionAuthorityState> {
        self.state.lock().expect("interaction authority")
    }
    pub(crate) fn revoke<T, E>(&self, operation: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
        let mut state = self.lock();
        let result = operation()?;
        state.revocation.cancel();
        state.revocation = CancellationToken::new();
        state.interactions.retain(|item| {
            let Some(interaction) = item.handle.upgrade() else {
                return false;
            };
            interaction.clear_urls();
            true
        });
        Ok(result)
    }
}

#[derive(Clone)]
pub struct Gateway {
    pub(crate) inner: Arc<GatewayInner>,
    output_idle_credit: Arc<Mutex<Option<protocol::ContentReservation>>>,
}

impl Gateway {
    pub fn new(factory: Arc<dyn SessionFactory>, options: AcpServerOptions) -> Self {
        let connection_id = ConnectionId::fresh();
        let outbox = OrderedOutbox::new(options.limits);
        let control = outbox.control();
        let resources = ResourceRegistry::with_cleanup_hard(
            connection_id,
            options.shutdown.clone(),
            options.limits.cleanup_hard,
        );
        let (peer_tx, peer_rx) = mpsc::unbounded_channel();
        let pending_reverse = Arc::new(AtomicUsize::new(0));
        let inbound = Arc::new(Mutex::new(crate::transport::InboundBudget::from_limits(
            &options.limits,
        )));
        let content = ContentBudget::new(usize::MAX / 4, options.limits.content_resource_bytes);
        // Once sources can claim this ledger, its remaining capacity cannot
        // be relied on to finish writing an already accepted frame.
        let output_idle_credit = content
            .try_reserve_shared_bytes(std::mem::size_of::<tokio::time::Sleep>())
            .ok();
        outbox.control().bind_content_budget(Arc::clone(&content));
        let interactions = Arc::new(InteractionAuthority::new());
        let session_lifecycle = Arc::new(Mutex::new(None));
        let peer = ClientPeer {
            tx: peer_tx.clone(),
            resources: Arc::downgrade(&resources),
            pending: Arc::clone(&pending_reverse),
            limit: options.limits.reverse_rpcs_per_connection,
            permissions_per_session: options.limits.permissions_per_session,
            session_permissions: Arc::new(Mutex::new(HashMap::new())),
            outbox: outbox.clone(),
            connection: connection_id,
            content: Arc::clone(&content),
            interactions: Arc::clone(&interactions),
            session_lifecycle: Arc::clone(&session_lifecycle),
        };
        let mcp_registry = crate::AcpMcpRegistry::new(connection_id, Arc::new(peer.clone()));
        let notify_peer = peer.clone();
        // External shutdown must wake an idle reader even if the peer keeps
        // stdin open. A local input stop still lets the SDK drain its writer.
        let transport_stop = options.shutdown.child_token();
        let close_connection = transport_stop.clone();
        let capabilities = Arc::new(Mutex::new(Value::Null));
        let links = SessionLinks {
            notify: Arc::new(move |method, params| notify_peer.notify(method, params)),
            outbox: outbox.clone(),
            limits: options.limits,
            content_budget: Arc::clone(&content),
            turns: Arc::new(TurnSlots::new(options.limits.parallel_foreground_turns)),
            connection: connection_id,
            response_gate: Arc::new(tokio::sync::Mutex::new(())),
            close_connection: Arc::new(move || close_connection.cancel()),
            client_capabilities: Arc::clone(&capabilities),
        };
        let lifecycle = SessionLifecycleService::from_factory(
            factory,
            options.storage,
            Arc::clone(&resources),
            options.limits,
            links,
            options.workspace.namespace.clone(),
        );
        *session_lifecycle.lock().expect("session lifecycle link") = Some(lifecycle.link());
        let inner = Arc::new(GatewayInner {
            connection_id,
            limits: options.limits,
            control,
            outbox,
            lifecycle,
            mcp_registry,
            content,
            workspace: options.workspace,
            shutdown: options.shutdown.clone(),
            shutdown_watcher: Mutex::new(None),
            shell_helper: Mutex::new(None),
            workspace_mcp: Mutex::new(None),
            shared_helper_root: Mutex::new(None),
            secure_entry_url: Mutex::new(None),
            phase: Mutex::new(Phase::New),
            generation: AtomicU64::new(0),
            catalog: Arc::new(crate::factory::CatalogAccess::default()),
            auth: Mutex::new(None),
            terminal_login_ready: AtomicBool::new(false),
            terminal_login_config: Mutex::new(None),
            terminal_login_handoff: Mutex::new(None),
            pending_reverse,
            cancels: AtomicUsize::new(0),
            capabilities,
            extensions: Mutex::new(crate::extensions::NegotiatedExtensions::default()),
            inbound,
            peer_rx: Mutex::new(Some(peer_rx)),
            peer,
            transport_stop,
            interactions,
            hosted: Mutex::new(Vec::new()),
            stdio_receipt: Mutex::new(None),
        });
        let watch = Arc::downgrade(&inner);
        let shutdown = options.shutdown.clone();
        let watcher = tokio::spawn(async move {
            shutdown.cancelled().await;
            if let Some(watch) = watch.upgrade() {
                watch.mcp_registry.close();
                *watch.phase.lock().expect("phase") = Phase::Closed;
            }
        });
        *inner.shutdown_watcher.lock().expect("shutdown watcher") =
            Some(AbortOnDropHandle::new(watcher));
        let weak = Arc::downgrade(&inner);
        inner.lifecycle.set_recreator(Arc::new(move |origin| {
            let weak = weak.clone();
            Box::pin(async move {
                let inner = weak
                    .upgrade()
                    .ok_or_else(|| crate::ProtocolError::internal("connection is closed"))?;
                let providers = inner.catalog.snapshot();
                if !providers.overrides.is_empty()
                    && providers
                        .overrides
                        .keys()
                        .all(|name| providers.disabled.contains(name))
                {
                    return Err(crate::ProtocolError::invalid_request(
                        "provider is disabled",
                    ));
                }
                let mut bindings = inner.bindings_with_roots(origin.cwd, origin.additional)?;
                let mut start = inner.start_for(bindings.workspace.clone());
                let flavor = bindings.flavor;
                crate::mcp::attach_servers(
                    &inner,
                    &mut start,
                    &mut bindings,
                    origin.mcp.clone(),
                    flavor,
                )?;
                inner.lifecycle.create(start, bindings).await
            })
        }));
        Self {
            inner,
            output_idle_credit: Arc::new(Mutex::new(output_idle_credit)),
        }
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
    /// Bind the explicitly configured private workspace service for this connection.
    pub fn set_workspace_mcp(&self, binding: mcp::McpWorkspaceBinding) -> AcpResult<()> {
        if binding.namespace != self.inner.workspace.namespace || binding.transport().is_none() {
            return Err(ProtocolError::invalid_params(
                "workspace service binding does not match the profile",
            ));
        }
        *self.inner.workspace_mcp.lock().expect("workspace service") = Some(binding);
        Ok(())
    }

    pub fn set_shell_helper(&self, helper: Arc<dyn crate::client_terminal::TerminalHelper>) {
        *self.inner.shell_helper.lock().expect("helper") = Some(helper);
    }

    /// Explicitly shared helper root. A path inside the workspace is ignored.
    pub fn set_shared_helper_root(&self, root: PathBuf) {
        *self.inner.shared_helper_root.lock().expect("root") = Some(root);
    }

    /// Install an explicitly trusted deployment entry before creating sessions.
    /// Client capabilities and metadata cannot set this value.
    pub fn set_secure_entry_url(&self, url: Option<crate::SecureEntryUrl>) {
        *self.inner.secure_entry_url.lock().expect("secure entry") = url;
    }

    pub fn connection_id(&self) -> ConnectionId {
        self.inner.connection_id
    }

    pub fn catalog(&self) -> Arc<crate::factory::CatalogAccess> {
        Arc::clone(&self.inner.catalog)
    }

    pub fn install_auth(
        &self,
        source: Arc<dyn crate::CredentialSource>,
        target: &str,
    ) -> Result<Arc<crate::ConnectionAuth>, crate::AuthError> {
        let auth = Arc::new(crate::ConnectionAuth::new(
            source,
            target,
            Arc::clone(&self.inner.catalog),
        )?);
        auth.bind_content_budget(Arc::clone(&self.inner.content));
        auth.bind_interaction_authority(Arc::downgrade(&self.inner.interactions));
        *self.inner.auth.lock().expect("connection auth") = Some(Arc::clone(&auth));
        Ok(auth)
    }

    pub fn auth(&self) -> Option<Arc<crate::ConnectionAuth>> {
        self.inner.auth.lock().expect("connection auth").clone()
    }

    /// Trusted startup config identity used by the separate masked-login process.
    pub fn set_terminal_login_config(&self, path: PathBuf) {
        *self
            .inner
            .terminal_login_config
            .lock()
            .expect("terminal login config") = Some(path);
    }

    pub fn set_terminal_login_handoff(&self, handoff: Arc<dyn crate::TerminalAuthHandoff>) {
        *self
            .inner
            .terminal_login_handoff
            .lock()
            .expect("terminal login handoff") = Some(handoff);
    }

    pub fn set_terminal_login_ready(&self, ready: bool) {
        self.inner
            .terminal_login_ready
            .store(ready, Ordering::SeqCst);
    }

    #[cfg(all(test, feature = "test-local-accepted"))]
    pub(crate) fn take_shutdown_watcher_for_test(&self) -> Option<tokio::task::JoinHandle<()>> {
        self.inner
            .shutdown_watcher
            .lock()
            .expect("shutdown watcher")
            .take()
            .map(AbortOnDropHandle::detach)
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

    pub fn pending_prompt_leases(&self) -> usize {
        self.inner.lifecycle.pending_prompt_leases()
    }

    /// Register another connection on this gateway. It does not own this
    /// connection's URL elicitations.
    pub fn host_connection(&self) -> ConnectionId {
        let connection = ConnectionId::fresh();
        self.inner
            .hosted
            .lock()
            .expect("hosted connections")
            .push(connection);
        connection
    }

    /// Complete a URL elicitation owned by this connection. A foreign id is refused.
    pub fn complete_elicitation(&self, elicitation_id: &str) -> bool {
        self.complete_elicitation_as(self.inner.connection_id, elicitation_id)
    }

    /// Complete `elicitation_id` as `caller` on this gateway. Another hosted
    /// connection sees the consented id and is refused; only the owner writes
    /// `elicitation/complete`.
    pub fn complete_elicitation_as(&self, caller: ConnectionId, elicitation_id: &str) -> bool {
        if caller != self.inner.connection_id
            && !self
                .inner
                .hosted
                .lock()
                .expect("hosted connections")
                .contains(&caller)
        {
            return false;
        }
        let mut authority = self.inner.interactions.lock();
        let mut owner = None;
        authority.interactions.retain(|item| {
            let Some(handle) = item.handle.upgrade() else {
                return false;
            };
            if item.connection == caller && handle.has_consented_url(elicitation_id) {
                owner = Some(handle);
            }
            true
        });
        drop(authority);
        owner.is_some_and(|handle| handle.complete_url(elicitation_id))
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

    /// Bytes reserved by live owners, including the writer's idle timer.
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
        self.serve_streams_with_stdio_progress(incoming, outgoing, None)
            .await
    }

    async fn serve_streams_with_stdio_progress<R, W>(
        &self,
        incoming: R,
        outgoing: W,
        progress: Option<crate::stdio::Receipt>,
    ) -> AcpResult<()>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let outgoing = GatedWrite::new(outgoing, self.inner.control.clone())
            .with_output_idle(self.inner.limits.output_idle);
        let outgoing = match &progress {
            Some(progress) => outgoing.with_stdio_progress(progress.clone()),
            None => outgoing.with_prepaid_output_idle(self.claim_output_idle_credit()?),
        };
        let stop = self.inner.transport_stop.clone().cancelled_owned();
        let streams = ByteStreams::new(
            outgoing,
            LimitedRead::new(
                StopRead {
                    inner: incoming,
                    stop: Box::pin(async move {
                        stop.await;
                        // Only an observed stop request interrupts the real input
                        // worker. Dropping a waiter does not confirm retirement.
                        #[cfg(unix)]
                        if let Some(receipt) = progress {
                            receipt.request_input_stop();
                        }
                    }),
                },
                self.inner.limits.frame_bytes.max(1),
            ),
        )
        .with_budget_hook(self.inner.outbox.hook());
        // A stop request closes input admission. The SDK still owns and polls
        // its outgoing driver through physical flush/close confirmation.
        let result = build_router(Arc::clone(&self.inner))
            .connect_to(streams)
            .await
            .map_err(from_sdk);
        self.inner.mcp_registry.close();
        self.lifecycle().clear_rewind_choices();
        result
    }

    fn claim_output_idle_credit(&self) -> AcpResult<Option<protocol::ContentReservation>> {
        let mut standby = self
            .output_idle_credit
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let timer_bytes = std::mem::size_of::<tokio::time::Sleep>();
        match standby.take() {
            // Earlier serving attempts can return the credit on drop.
            // Claim it before another driver accepts any output.
            None if self.inner.limits.content_resource_bytes >= timer_bytes => self
                .inner
                .content
                .try_reserve_shared_bytes(timer_bytes)
                .map(Some)
                .map_err(|_| ProtocolError::internal("content budget exceeded")),
            credit => Ok(credit),
        }
    }

    /// The same actual owners remain observable if their serving future drops.
    pub fn stdio_cleanup_status(&self) -> Option<crate::StdioCleanupStatus> {
        self.inner
            .stdio_receipt
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map(crate::stdio::Receipt::status)
    }

    pub fn stdio_cleanup_deadline(&self) -> Option<std::time::Instant> {
        self.inner
            .stdio_receipt
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .and_then(crate::stdio::Receipt::recorded_deadline)
    }

    pub async fn shutdown_stdio(&self) -> crate::StdioCleanupStatus {
        let receipt = {
            let receipt = self
                .inner
                .stdio_receipt
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            self.inner.transport_stop.cancel();
            self.inner.shutdown.cancel();
            receipt.clone()
        };
        if let Some(receipt) = receipt {
            // A failed stdout write can end serve before StopRead observes cancellation.
            #[cfg(unix)]
            receipt.request_input_stop();
            crate::stdio::shutdown(&receipt).await
        } else {
            crate::StdioCleanupStatus {
                retirement_thread_joined: true,
                ..Default::default()
            }
        }
    }

    pub async fn serve_stdio(&self) -> AcpResult<()> {
        let (incoming, outgoing, receipt) = {
            let mut previous = self
                .inner
                .stdio_receipt
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if self.inner.shutdown.is_cancelled() || self.inner.transport_stop.is_cancelled() {
                return Err(ProtocolError::invalid_request(
                    "stdio connection is already shut down",
                ));
            }
            if previous
                .as_ref()
                .is_some_and(|receipt| receipt.status().pending_directions != 0)
            {
                return Err(ProtocolError::invalid_request("stdio IO is still active"));
            }
            // Stdio funds the timer in its own receipt before opening IO.
            // Do not make admission pay for both modes of the same writer.
            let mut generic_credit = self
                .output_idle_credit
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let restore_generic = generic_credit.take().is_some();
            let opened = match crate::stdio::open(
                &self.inner.content,
                self.inner.limits,
                self.inner.shutdown.clone(),
            ) {
                Ok(opened) => opened,
                Err(error) => {
                    if restore_generic {
                        *generic_credit = self
                            .inner
                            .content
                            .try_reserve_shared_bytes(std::mem::size_of::<tokio::time::Sleep>())
                            .ok();
                    }
                    return Err(error);
                }
            };
            *previous = Some(opened.2.clone());
            opened
        };
        let result = self
            .serve_streams_with_stdio_progress(incoming, outgoing, Some(receipt.clone()))
            .await;
        receipt.deadline();
        // Session cleanup must begin before waiting for the IO receipt. This
        // same original deadline also bounds the CLI's remaining cleanup.
        self.inner.shutdown.cancel();
        let status = self.shutdown_stdio().await;
        if !status.confirmed() {
            return Err(ProtocolError::internal("stdio cleanup unconfirmed"));
        }
        if status.io_failed && result.is_ok() {
            return Err(ProtocolError::internal("stdio IO failed"));
        }
        result
    }
}

pub async fn run_stdio(
    factory: Arc<dyn SessionFactory>,
    options: AcpServerOptions,
) -> AcpResult<()> {
    Gateway::new(factory, options).serve_stdio().await
}

pub(crate) enum DirectSessionBinding {
    Live(Arc<SessionPermit>),
    Closed,
    Unmanaged,
}

/// Only `BeforeSend` and `ReverseRpcCapacity` prove the peer command was
/// never accepted into the outbound queue. Once accepted, any error may follow
/// a remote side effect.
pub(crate) enum PeerDispatchError {
    BeforeSend(ProtocolError),
    ReverseRpcCapacity(ProtocolError),
    PossiblySent(ProtocolError),
}

impl PeerDispatchError {
    pub(crate) fn into_protocol(self) -> ProtocolError {
        match self {
            Self::BeforeSend(error)
            | Self::ReverseRpcCapacity(error)
            | Self::PossiblySent(error) => error,
        }
    }
}

pub(crate) struct PreparedPeerRequest<'a> {
    sender: &'a mpsc::UnboundedSender<PeerCmd>,
    request: PeerRequest,
    response: oneshot::Receiver<AcpResult<Value>>,
    pending: PendingCount,
    lease: Option<ResourceLease>,
}

impl PreparedPeerRequest<'_> {
    pub(crate) fn enqueue(
        self,
    ) -> Result<
        impl Future<Output = Result<Value, PeerDispatchError>> + Send + 'static,
        PeerDispatchError,
    > {
        let Self {
            sender,
            request,
            response,
            pending,
            lease,
        } = self;
        sender.send(PeerCmd::Request(request)).map_err(|_| {
            PeerDispatchError::BeforeSend(ProtocolError::internal("peer loop closed"))
        })?;
        Ok(async move {
            let (_pending, _lease) = (pending, lease);
            response
                .await
                .map_err(|_| {
                    PeerDispatchError::PossiblySent(ProtocolError::internal(
                        "peer loop dropped the reply",
                    ))
                })?
                .map_err(PeerDispatchError::PossiblySent)
        })
    }
}

#[derive(Clone)]
pub struct ClientPeer {
    tx: mpsc::UnboundedSender<PeerCmd>,
    // Registered terminals and writes use a peer for cleanup. The lifecycle
    // owns the registry, so those entries must not keep it alive themselves.
    resources: Weak<ResourceRegistry>,
    pending: Arc<AtomicUsize>,
    limit: usize,
    permissions_per_session: usize,
    session_permissions: Arc<Mutex<HashMap<String, usize>>>,
    outbox: OrderedOutbox,
    connection: ConnectionId,
    content: Arc<ContentBudget>,
    pub(crate) interactions: Arc<InteractionAuthority>,
    session_lifecycle: Arc<Mutex<Option<crate::session_lifecycle::ServiceLink>>>,
}

impl ClientPeer {
    pub(crate) fn direct_session_binding(&self, id: &str) -> DirectSessionBinding {
        let link = self
            .session_lifecycle
            .lock()
            .expect("session lifecycle link")
            .clone();
        let Some(link) = link else {
            return DirectSessionBinding::Unmanaged;
        };
        let Some(lifecycle) = link.upgrade() else {
            return DirectSessionBinding::Closed;
        };
        if let Some(cell) = lifecycle.session(id) {
            return match cell.client_permit() {
                Some(permit) => DirectSessionBinding::Live(permit),
                None => DirectSessionBinding::Closed,
            };
        }
        if lifecycle.has_origin(id) {
            DirectSessionBinding::Closed
        } else {
            DirectSessionBinding::Unmanaged
        }
    }

    pub(crate) fn permissions_per_session(&self) -> usize {
        self.permissions_per_session
    }

    pub(crate) fn ticket_written(&self, ticket: WriteTicket) -> bool {
        self.outbox.control().ticket_flush(ticket).is_some()
    }

    pub(crate) async fn barrier(&self, tickets: &[WriteTicket]) -> AcpResult<()> {
        self.outbox.barrier(tickets).await
    }
    pub(crate) async fn wait_transport_termination(&self) {
        self.outbox.control().wait_termination().await;
    }
    /// Register the reverse-request resource before the connection task sends it.
    pub async fn request(
        &self,
        method: ClientMethod,
        params: Value,
        owner: ResourceOwner,
        cancel: CancellationToken,
    ) -> AcpResult<Value> {
        self.request_inner(method, params, owner, cancel, true)
            .await
            .map_err(PeerDispatchError::into_protocol)
    }

    /// The caller has already registered an owner for the entire write task.
    /// Do not add a separate cancel-only lease: session cleanup must retain the
    /// original reply receiver until the registered task has actually settled.
    pub(crate) async fn request_for_owned_write(
        &self,
        params: Value,
        owner: ResourceOwner,
        cancel: CancellationToken,
    ) -> Result<Value, PeerDispatchError> {
        self.request_inner(ClientMethod::WriteTextFile, params, owner, cancel, false)
            .await
    }

    /// The caller owns the terminal lifecycle and will confirm settlement
    /// directly without registering a separate cancel-only resource.
    pub(crate) async fn request_for_owned_terminal(
        &self,
        method: ClientMethod,
        params: Value,
        owner: ResourceOwner,
        cancel: CancellationToken,
    ) -> Result<Value, PeerDispatchError> {
        self.request_inner(method, params, owner, cancel, false)
            .await
    }

    /// Reserve reverse RPC capacity before the caller commits a terminal launch.
    pub(crate) fn prepare_terminal_create(
        &self,
        params: Value,
        owner: ResourceOwner,
        cancel: CancellationToken,
    ) -> Result<PreparedPeerRequest<'_>, PeerDispatchError> {
        self.prepare_request(ClientMethod::CreateTerminal, params, owner, cancel, true)
    }

    pub(crate) fn register_resource(
        &self,
        owner: ResourceOwner,
        resource: Box<dyn crate::resources::OwnedResource>,
    ) -> AcpResult<crate::resources::ResourceLease> {
        self.resources
            .upgrade()
            .ok_or_else(|| ProtocolError::internal("connection is closed"))?
            .register(owner, resource)
    }

    async fn request_inner(
        &self,
        method: ClientMethod,
        params: Value,
        owner: ResourceOwner,
        cancel: CancellationToken,
        register_rpc: bool,
    ) -> Result<Value, PeerDispatchError> {
        self.prepare_request(method, params, owner, cancel, register_rpc)?
            .enqueue()?
            .await
    }

    fn prepare_request(
        &self,
        method: ClientMethod,
        params: Value,
        owner: ResourceOwner,
        cancel: CancellationToken,
        register_rpc: bool,
    ) -> Result<PreparedPeerRequest<'_>, PeerDispatchError> {
        let session_limited = matches!(
            method,
            ClientMethod::RequestPermission | ClientMethod::CreateElicitation
        );
        let session_id = owner.execution.session_id.clone();
        let pending = {
            let mut sessions = self
                .session_permissions
                .lock()
                .expect("session permissions");
            if session_limited {
                let count = sessions.get(&session_id).copied().unwrap_or(0);
                if count >= self.permissions_per_session {
                    return Err(PeerDispatchError::BeforeSend(ProtocolError::internal(
                        "session permission limit",
                    )));
                }
            }
            if self.pending.load(Ordering::SeqCst) >= self.limit {
                return Err(PeerDispatchError::ReverseRpcCapacity(
                    ProtocolError::internal("reverse rpc limit"),
                ));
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
        let lease = if register_rpc {
            Some(
                self.register_resource(owner, Box::new(CancelResource::new(cancel.clone())))
                    .map_err(PeerDispatchError::BeforeSend)?,
            )
        } else {
            None
        };
        let (reply, response) = oneshot::channel();
        Ok(PreparedPeerRequest {
            sender: &self.tx,
            request: PeerRequest {
                method,
                params,
                cancel,
                reply,
            },
            response,
            pending,
            lease,
        })
    }

    pub fn connection_id(&self) -> ConnectionId {
        self.connection
    }

    pub fn notify(&self, method: &str, params: Value) -> AcpResult<WriteTicket> {
        let workspace = protocol::capture_content_workspace(&self.content);
        let content = if let Some(workspace) = &workspace {
            Some(
                workspace
                    .take(
                        0,
                        chat::projection_value_bound(
                            &(method, &params),
                            self.content.snapshot().max_bytes,
                        )
                        .saturating_mul(2)
                        .saturating_add(std::mem::size_of::<PeerCmd>()),
                    )
                    .map_err(|_| {
                        ProtocolError::internal("notification handoff content budget exhausted")
                    })?,
            )
        } else {
            None
        };
        let ticket = self
            .outbox
            .reserve_business_notification(method, params.clone())?;
        #[cfg(test)]
        if let Some(barrier) =
            TEST_AFTER_NOTIFICATION_RESERVATION.with(|slot| slot.borrow_mut().take())
        {
            barrier(ticket);
        }
        if self
            .tx
            .send(PeerCmd::Notify {
                method: method.to_string(),
                params,
                ticket,
                workspace,
                content,
            })
            .is_err()
        {
            self.outbox.release_unsent(ticket);
            return Err(ProtocolError::internal("peer loop closed"));
        }
        Ok(ticket)
    }
}

type PendingSessionCount = (Arc<Mutex<HashMap<String, usize>>>, String);

struct PendingCount {
    pending: Arc<AtomicUsize>,
    session: Option<PendingSessionCount>,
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

    pub(crate) async fn mark_ready(&self, flavor: ProtocolFlavor) -> Result<(), Error> {
        self.lifecycle.recover_once().await.map_err(to_sdk)?;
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
            let negotiated = crate::extensions::negotiate(&value);
            *self.capabilities.lock().expect("capabilities") = value;
            *self.extensions.lock().expect("extensions") = negotiated;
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
        self.bindings_with_roots(cwd, Vec::new())
    }

    pub(crate) fn bindings_with_roots(
        &self,
        cwd: PathBuf,
        additional: Vec<PathBuf>,
    ) -> AcpResult<SessionBindings> {
        let mut client_roots = Vec::new();
        let (cwd, additional) = if shares_local_filesystem(&self.workspace.namespace) {
            let canonical = |path: PathBuf| -> AcpResult<PathBuf> {
                if !path.is_absolute() {
                    return Err(ProtocolError::invalid_params(
                        "workspace root must be absolute",
                    ));
                }
                let path = path
                    .canonicalize()
                    .map_err(|_| ProtocolError::invalid_params("workspace root is unavailable"))?;
                if !path.is_dir() {
                    return Err(ProtocolError::invalid_params(
                        "workspace root is not a directory",
                    ));
                }
                Ok(path)
            };
            let mut bind_root = |declared: PathBuf| -> AcpResult<PathBuf> {
                let physical = canonical(declared.clone())?;
                let use_var = trusted_var_spelling(&declared, &physical);
                if client_roots.iter().any(|(root, old): &(PathBuf, bool)| {
                    *old != use_var && (root.starts_with(&physical) || physical.starts_with(root))
                }) {
                    return Err(ProtocolError::invalid_params(
                        "overlapping workspace roots have conflicting client path spellings",
                    ));
                }
                if !client_roots.iter().any(|(root, _)| root == &physical) {
                    client_roots.push((physical.clone(), use_var));
                }
                Ok(physical)
            };
            (
                bind_root(cwd)?,
                additional
                    .into_iter()
                    .map(bind_root)
                    .collect::<AcpResult<Vec<_>>>()?,
            )
        } else {
            (cwd, additional)
        };
        let terminal_cwd = cwd.clone();
        let workspace = WorkspaceIdentity::new(self.workspace.namespace.clone(), cwd, additional)
            .map_err(|error| ProtocolError::invalid_params(error.to_string()))?;
        let policy = SessionPolicy {
            policy: tools::PermissionPolicy::compile(&tools::default_sensitive_rules())
                .map_err(|error| ProtocolError::invalid_params(error.to_string()))?,
            writable_roots: self.workspace.writable_roots.clone(),
            enforce_workspace_boundary: true,
            ..SessionPolicy::default()
        };
        let (files, discovery_files): (Arc<dyn tools::FileBackend>, Arc<dyn tools::FileBackend>) =
            if shares_local_filesystem(&self.workspace.namespace) {
                let authority = "native".to_string();
                let files_lock = tools::workspace_mutations().lock_for(&authority);
                let discovery_lock = tools::workspace_mutations().lock_for(&authority);
                (
                    Arc::new(NativeFileBackend::new(
                        workspace.clone(),
                        policy.clone(),
                        files_lock,
                    )),
                    Arc::new(NativeFileBackend::new(
                        workspace.clone(),
                        policy.clone(),
                        discovery_lock,
                    )),
                )
            } else {
                (
                    Arc::new(crate::client_fs::UnavailableWorkspaceBackend),
                    Arc::new(crate::client_fs::UnavailableWorkspaceBackend),
                )
            };
        let permit = Arc::new(SessionPermit::default());
        let fs_caps = self
            .fs_caps(Arc::clone(&permit))
            .with_client_roots(client_roots);
        let commands = crate::client_terminal::select_command_backend(
            self.terminal_caps(Arc::clone(&permit), &terminal_cwd),
            self.lifecycle.registry(),
        )?;
        let flavor = match *self.phase.lock().expect("phase") {
            Phase::Ready { flavor } => flavor,
            _ => crate::protocol::ProtocolFlavor::V1,
        };
        let native = flavor == crate::ProtocolFlavor::V2
            || self
                .capabilities
                .lock()
                .expect("capabilities")
                .pointer("/subagents")
                .is_some_and(Value::is_object);
        let agent_events = self.extensions.lock().expect("extensions").agent_events;
        *permit.subagents.lock().expect("subagents") =
            Some(Arc::new(crate::subagents::SubagentProjection::new(
                flavor,
                native,
                agent_events,
                self.peer.clone(),
                self.content.clone(),
            )));
        let interaction = Arc::new(crate::interaction::AcpInteraction::new(
            Arc::clone(&permit),
            self.peer.clone(),
            self.connection_id,
            self.capabilities.lock().expect("capabilities").clone(),
            self.secure_entry_url.lock().expect("secure entry").clone(),
            self.shutdown.clone(),
            Arc::clone(&self.content),
        ));
        permit.attach_interaction(Arc::downgrade(&interaction));
        {
            let mut authority = self.interactions.lock();
            authority
                .interactions
                .retain(|item| item.handle.strong_count() != 0);
            authority.interactions.push(BoundInteraction {
                connection: self.connection_id,
                handle: Arc::downgrade(&interaction),
            });
        }
        let permission = Arc::new(crate::permission::AcpPermission::new(
            Arc::clone(&permit),
            self.peer.clone(),
            self.connection_id,
            terminal_cwd.clone(),
            self.workspace.namespace.clone(),
            flavor,
            self.shutdown.clone(),
        ));
        Ok(SessionBindings {
            catalog: self.catalog.clone(),
            resident_budget: None,
            flavor,
            workspace: workspace.clone(),
            backends: ToolBackends {
                files,
                commands,
                discovery_files,
            },
            permission,
            permission_slot: Some(permit),
            mcp_interaction: interaction.clone(),
            tools_interaction: Some(interaction),
            mcp_bindings: Vec::new(),
            mcp_tunnel_leases: Vec::new(),
            delivery: EventDeliveryPolicy::ReliablePrepared(Arc::clone(&self.content), {
                let limit = self.content.snapshot().max_bytes;
                let cwd_bytes = terminal_cwd.as_os_str().len();
                shell::EventProcessingAdmission::new_with_presentation_source(
                    self.content.clone(),
                    move |event, retained, presentation, source| {
                        crate::processing::estimate_with_source(
                            event,
                            retained,
                            crate::processing::EstimateDependencies {
                                presentation,
                                source,
                            },
                            flavor,
                            native,
                            cwd_bytes,
                            limit,
                        )
                    },
                )
                .map_err(|_| {
                    ProtocolError::internal("source processing admission budget exhausted")
                })?
            }),
            content_budget: Arc::clone(&self.content),
            cancel: self.shutdown.child_token(),
            fs_caps,
            workspace_mcp: self
                .workspace_mcp
                .lock()
                .expect("workspace service")
                .clone(),
            policy,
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
        let caps = if shares_local_filesystem(&self.workspace.namespace) {
            caps
        } else {
            caps.remote_workspace()
        };
        let caps = match self.shell_helper.lock().expect("helper").clone() {
            Some(helper) => caps.with_helper(helper),
            None => caps,
        };
        if v2 {
            return caps.v2();
        }
        if !terminal || caps.has_helper() {
            return caps;
        }
        if let Some(root) = self.shared_helper_root.lock().expect("root").clone() {
            if root.is_absolute() && !root.starts_with(cwd) && !cwd.starts_with(&root) {
                return caps.shared(root);
            }
        }
        if shares_local_filesystem(&self.workspace.namespace) {
            return caps.shared(std::env::temp_dir());
        }
        caps.remote()
    }

    pub(crate) fn start_for(&self, workspace: WorkspaceIdentity) -> SessionStart {
        SessionStart {
            context: FactoryContext {
                connection: self.connection_id,
                providers: self.catalog.snapshot(),
                auth_generation: self
                    .auth
                    .lock()
                    .expect("connection auth")
                    .as_ref()
                    .map(|auth| auth.generation())
                    .unwrap_or_else(|| self.generation.load(Ordering::SeqCst)),
            },
            workspace,
            resume_path: None,
            mcp_servers: Default::default(),
            max_turns: None,
        }
    }
}

pub(crate) fn shares_local_filesystem(namespace: &str) -> bool {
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

struct StopRead<R> {
    inner: R,
    stop: Pin<Box<dyn std::future::Future<Output = ()> + Send>>,
}

impl<R: AsyncRead + Unpin> AsyncRead for StopRead<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        if this.stop.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Ok(0));
        }
        Pin::new(&mut this.inner).poll_read(cx, buf)
    }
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

#[async_trait]
impl crate::AcpMcpPeer for ClientPeer {
    async fn request(
        &self,
        message: Value,
        owner: ResourceOwner,
        cancel: CancellationToken,
    ) -> AcpResult<Value> {
        self.request(ClientMethod::MessageMcp, message, owner, cancel)
            .await
    }
    fn notify(&self, message: Value) -> AcpResult<()> {
        self.notify("mcp/message", message).map(|_| ())
    }
}

pub(crate) fn peer_notify_storage_bytes() -> usize {
    std::mem::size_of::<PeerCmd>()
}

// Only macOS's conventional system link is eligible. Checking mode bits alone
// is insufficient on macOS because an extended ACL can grant write access.
// Trust assumes privileged system administrators do not replace these paths.
#[cfg(target_os = "macos")]
fn trusted_var_spelling(declared: &std::path::Path, physical: &std::path::Path) -> bool {
    use std::ffi::{c_char, c_int, c_void, CString};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;

    unsafe extern "C" {
        fn acl_get_link_np(path: *const c_char, kind: c_int) -> *mut c_void;
        fn acl_free(acl: *mut c_void) -> c_int;
    }
    fn has_no_acl(path: &std::path::Path) -> bool {
        let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        // ENOENT denotes absence of an extended ACL on a separately verified
        // existing object. All other errors are treated as untrusted.
        let acl = unsafe { acl_get_link_np(path.as_ptr(), 0x100) };
        if acl.is_null() {
            std::io::Error::last_os_error().raw_os_error() == Some(2)
        } else {
            unsafe { acl_free(acl) };
            false
        }
    }
    let suffix = match physical.strip_prefix("/private/var") {
        Ok(suffix) => suffix,
        Err(_) => return false,
    };
    if declared != std::path::Path::new("/var").join(suffix) {
        return false;
    }
    for path in ["/", "/private", "/private/var", "/var"] {
        let path = std::path::Path::new(path);
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            return false;
        };
        if meta.uid() != 0
            || meta.gid() != 0
            || (path != std::path::Path::new("/var")
                && (meta.mode() & 0o022 != 0 || !meta.is_dir()))
            || !has_no_acl(path)
        {
            return false;
        }
    }
    std::fs::read_link("/var").ok().as_deref() == Some(std::path::Path::new("private/var"))
}

#[cfg(not(target_os = "macos"))]
fn trusted_var_spelling(_declared: &std::path::Path, _physical: &std::path::Path) -> bool {
    false
}

#[cfg(test)]
mod receipt_tests {
    use super::*;
    use futures::FutureExt;
    use std::future::Future;
    use std::time::Duration;
    use tokio::io::AsyncWriteExt;
    use tokio_util::compat::TokioAsyncReadCompatExt;

    // Test-only sketch: the permit and actual driver join stay with this root,
    // not with the disposable completion waiter. This is not a cleanup host.
    struct TestDriverRoot {
        driver: Option<tokio::task::JoinHandle<AcpResult<()>>>,
        _slot: tokio::sync::OwnedSemaphorePermit,
    }

    impl Drop for TestDriverRoot {
        fn drop(&mut self) {
            if let Some(driver) = self.driver.take() {
                driver.abort();
                // Drop cannot await a join. Do not treat releasing the test
                // permit here as evidence that this driver has retired.
                eprintln!("test driver root dropped before join; retirement unconfirmed");
            }
        }
    }

    fn test_open_driver<F, Fut>(
        slots: &Arc<tokio::sync::Semaphore>,
        make_driver: F,
    ) -> Option<(TestDriverRoot, tokio::sync::oneshot::Receiver<()>)>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = AcpResult<()>> + Send + 'static,
    {
        let slot = Arc::clone(slots).try_acquire_owned().ok()?;
        let (start_tx, start_rx) = tokio::sync::oneshot::channel::<()>();
        let (done_tx, waiter) = tokio::sync::oneshot::channel::<()>();
        let future = make_driver();
        let driver = tokio::spawn(async move {
            start_rx
                .await
                .expect("root registered before starting driver");
            let result = future.await;
            let _ = done_tx.send(());
            result
        });
        let root = TestDriverRoot {
            driver: Some(driver),
            _slot: slot,
        };
        start_tx.send(()).expect("driver start gate");
        Some((root, waiter))
    }

    #[tokio::test]
    async fn root_owned_actual_driver_survives_completion_waiter_drop() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio_util::compat::TokioAsyncWriteCompatExt;

        let home = tempfile::tempdir().expect("temporary storage");
        let storage = SessionStorageLayout {
            root: home.path().to_path_buf(),
        };
        let shutdown = CancellationToken::new();
        let gateway = Gateway::new(
            Arc::new(crate::ShellSessionFactory::new(storage.clone())),
            AcpServerOptions {
                limits: ServerLimits::default(),
                storage,
                workspace: WorkspaceProfile {
                    namespace: "root-driver-test".into(),
                    writable_roots: vec![],
                },
                shutdown: shutdown.clone(),
            },
        );
        let slots = Arc::new(tokio::sync::Semaphore::new(1));
        let (client, agent) = tokio::io::duplex(4096);
        let (agent_read, agent_write) = tokio::io::split(agent);
        let (client_read, mut client_write) = tokio::io::split(client);
        let worker_gateway = gateway.clone();
        let (mut root, mut waiter) = test_open_driver(&slots, move || async move {
            worker_gateway
                .serve_streams(agent_read.compat(), agent_write.compat_write())
                .await
        })
        .expect("first slot");

        let exercise = std::panic::AssertUnwindSafe(async {
            assert!(tokio::time::timeout(Duration::from_millis(25), &mut waiter).await.is_err());
            drop(waiter);
            // Rejection happens before invoking the caller's connection setup.
            let setup_called = Arc::new(AtomicBool::new(false));
            let setup_probe = Arc::clone(&setup_called);
            assert!(test_open_driver(&slots, move || {
                setup_probe.store(true, Ordering::SeqCst);
                async { Ok(()) }
            }).is_none());
            assert!(!setup_called.load(Ordering::SeqCst), "rejected slot invoked setup");
            let request = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":2,\"info\":{\"name\":\"root-driver-test\",\"version\":\"1\"},\"capabilities\":{}}}\n";
            client_write.write_all(request).await.expect("send initialize");
            client_write.flush().await.expect("flush initialize");
            let mut reader = BufReader::new(client_read);
            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(3), reader.read_line(&mut line))
                .await.expect("response deadline").expect("read initialize response");
            let response: serde_json::Value = serde_json::from_str(&line).expect("response JSON");
            assert!(response.get("id") == Some(&serde_json::json!(1)) && response.get("result").is_some(), "initialize response missing");
        }).catch_unwind();
        let observed = tokio::time::timeout(Duration::from_secs(5), exercise).await;

        gateway.inner.transport_stop.cancel();
        shutdown.cancel();
        drop(client_write);
        let driver = root.driver.as_mut().expect("root owns driver");
        let joined = tokio::time::timeout(Duration::from_secs(3), driver).await;
        let clean_join = matches!(joined, Ok(Ok(Ok(()))));
        let cleanup_confirmed = match joined {
            Ok(Ok(Ok(()))) => {
                root.driver.take();
                true
            }
            Ok(_) => {
                // An actual join occurred, but error or panic is not clean retirement.
                root.driver.take();
                false
            }
            Err(_) => {
                let mut driver = root.driver.take().expect("driver present");
                driver.abort();
                matches!(
                    tokio::time::timeout(Duration::from_secs(3), &mut driver).await,
                    Ok(Err(error)) if error.is_cancelled()
                )
            }
        };
        if !clean_join || !cleanup_confirmed {
            eprintln!("test driver cleanup: clean_join={clean_join} abort_join_confirmed={cleanup_confirmed}");
        }
        if clean_join && matches!(&observed, Ok(Ok(()))) {
            assert!(
                Arc::clone(&slots).try_acquire_owned().is_err(),
                "slot released before root retirement"
            );
            drop(root);
            assert!(
                Arc::clone(&slots).try_acquire_owned().is_ok(),
                "retired root must release slot"
            );
        } else {
            // This test-only sketch cannot retain the slot for an abandoned
            // driver indefinitely. Its release here is not retirement proof.
            drop(root);
        }
        match observed {
            Ok(Ok(())) => assert!(clean_join, "actual driver did not finish cleanly"),
            Ok(Err(panic)) => std::panic::resume_unwind(panic),
            Err(_) => panic!("test exercise exceeded deadline"),
        }
    }

    // Type-checked when test targets are compiled; these helpers never poll IO.
    fn assert_owned_driver_future<F: Future<Output = AcpResult<()>> + Send + 'static>(_: F) {}

    #[allow(dead_code)]
    fn assert_serve_streams_owned_future<R, W>(gateway: &Gateway, incoming: R, outgoing: W)
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let gateway = gateway.clone();
        assert_owned_driver_future(async move { gateway.serve_streams(incoming, outgoing).await });
    }

    #[allow(dead_code)]
    fn assert_stdio_driver_owned_future<R, W>(gateway: &Gateway, incoming: R, outgoing: W)
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let gateway = gateway.clone();
        assert_owned_driver_future(async move {
            gateway
                .serve_streams_with_stdio_progress(incoming, outgoing, None)
                .await
        });
    }

    struct PendingRead;
    impl AsyncRead for PendingRead {
        fn poll_read(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &mut [u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Pending
        }
    }
    struct CloseGate(Arc<AtomicBool>);
    impl AsyncWrite for CloseGate {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Ok(bytes.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            if self.0.load(Ordering::SeqCst) {
                Poll::Ready(Ok(()))
            } else {
                Poll::Pending
            }
        }
    }

    struct StalledWrite {
        attempted: Arc<AtomicBool>,
        dropped: Arc<AtomicBool>,
    }

    impl Drop for StalledWrite {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    impl AsyncWrite for StalledWrite {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            self.attempted.store(true, Ordering::SeqCst);
            Poll::Pending
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Pending
        }
    }

    struct FlushStallWrite {
        attempted: Arc<AtomicBool>,
        dropped: Arc<AtomicBool>,
        received: bool,
    }

    impl Drop for FlushStallWrite {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    impl AsyncWrite for FlushStallWrite {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            self.received = true;
            Poll::Ready(Ok(bytes.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            if self.received {
                self.attempted.store(true, Ordering::SeqCst);
                Poll::Pending
            } else {
                Poll::Ready(Ok(()))
            }
        }

        fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Pending
        }
    }

    async fn assert_stalled_physical_output_is_terminated<W>(
        output: W,
        attempted: Arc<AtomicBool>,
        dropped: Arc<AtomicBool>,
    ) where
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let home = tempfile::tempdir().unwrap();
        let storage = SessionStorageLayout {
            root: home.path().to_path_buf(),
        };
        let limits = ServerLimits {
            output_idle: Duration::from_millis(75),
            ..ServerLimits::default()
        };
        let gateway = Gateway::new(
            Arc::new(crate::ShellSessionFactory::new(storage.clone())),
            AcpServerOptions {
                limits,
                storage,
                workspace: WorkspaceProfile {
                    namespace: "output-idle".into(),
                    writable_roots: vec![],
                },
                shutdown: CancellationToken::new(),
            },
        );
        let request = br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":2,"info":{"name":"idle-test","version":"1"},"capabilities":{}}}
"#;
        let (client, agent) = tokio::io::duplex(4096);
        let (_client_read, mut client_write) = tokio::io::split(client);
        let (agent_read, _agent_write) = tokio::io::split(agent);
        let agent_gateway = gateway.clone();
        let mut serve = tokio::spawn(async move {
            agent_gateway
                .serve_streams(agent_read.compat(), output)
                .await
        });
        client_write.write_all(request).await.unwrap();
        client_write.flush().await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !attempted.load(Ordering::SeqCst) {
                assert!(
                    !serve.is_finished(),
                    "connection ended before the physical write"
                );
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the SDK attempted a physical response write");
        assert!(gateway.control().termination().is_none());
        let result = tokio::time::timeout(Duration::from_millis(500), &mut serve)
            .await
            .expect("a stalled physical output must terminate at the configured idle limit")
            .expect("gateway task must not panic");
        assert!(
            result.is_err(),
            "output stall must be reported as a transport error"
        );
        assert_eq!(
            gateway.control().termination(),
            Some(agent_client_protocol::TransportTermination::Failed)
        );
        assert!(
            dropped.load(Ordering::SeqCst),
            "physical output owner must be released"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stalled_physical_output_uses_configured_idle_limit() {
        let attempted = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicBool::new(false));
        let output = StalledWrite {
            attempted: attempted.clone(),
            dropped: dropped.clone(),
        };
        assert_stalled_physical_output_is_terminated(output, attempted, dropped).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stalled_physical_flush_uses_configured_idle_limit() {
        let attempted = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicBool::new(false));
        let output = FlushStallWrite {
            attempted: attempted.clone(),
            dropped: dropped.clone(),
            received: false,
        };
        assert_stalled_physical_output_is_terminated(output, attempted, dropped).await;
    }

    struct PacedWrite {
        ready: Pin<Box<tokio::time::Sleep>>,
        bytes: Arc<AtomicUsize>,
    }

    impl AsyncWrite for PacedWrite {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            if self.ready.as_mut().poll(cx).is_pending() {
                return Poll::Pending;
            }
            let count = bytes.len().min(1);
            self.bytes.fetch_add(count, Ordering::SeqCst);
            self.ready
                .as_mut()
                .reset(tokio::time::Instant::now() + Duration::from_millis(40));
            Poll::Ready(Ok(count))
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn output_idle_limit_resets_when_bytes_make_progress() {
        let count = Arc::new(AtomicUsize::new(0));
        let writer = PacedWrite {
            ready: Box::pin(tokio::time::sleep(Duration::from_millis(40))),
            bytes: count.clone(),
        };
        let budget = ContentBudget::new(0, std::mem::size_of::<tokio::time::Sleep>());
        let control = SdkTransportControl::new(1024);
        control.bind_content_budget(budget.clone());
        let mut output =
            GatedWrite::new(writer, control).with_output_idle(Duration::from_millis(75));
        let start = tokio::time::Instant::now();
        tokio::time::timeout(
            Duration::from_secs(2),
            futures::io::AsyncWriteExt::write_all(&mut output, b"abcd"),
        )
        .await
        .expect("slow output must finish")
        .expect("progress must reset the idle deadline");
        assert_eq!(count.load(Ordering::SeqCst), 4);
        assert!(start.elapsed() > Duration::from_millis(75));
        futures::io::AsyncWriteExt::flush(&mut output)
            .await
            .unwrap();
        assert_eq!(
            budget.snapshot().bytes,
            0,
            "successful flush must refund the timer"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn output_idle_rejects_writer_that_becomes_ready_after_deadline() {
        let count = Arc::new(AtomicUsize::new(0));
        let writer = PacedWrite {
            ready: Box::pin(tokio::time::sleep(Duration::from_millis(100))),
            bytes: count.clone(),
        };
        let mut output = GatedWrite::new(writer, SdkTransportControl::new(1024))
            .with_output_idle(Duration::from_millis(75));
        let mut write = Box::pin(futures::io::AsyncWriteExt::write_all(&mut output, b"x"));
        assert!(futures::poll!(write.as_mut()).is_pending());
        tokio::time::advance(Duration::from_millis(120)).await;
        assert!(
            matches!(futures::poll!(write.as_mut()), Poll::Ready(Err(error))
            if error.kind() == std::io::ErrorKind::TimedOut)
        );
        drop(write);
        assert_eq!(count.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn output_idle_ready_writes_need_no_timer_credit() {
        let timer_bytes = std::mem::size_of::<tokio::time::Sleep>();
        let budget = ContentBudget::new(0, timer_bytes);
        let control = SdkTransportControl::new(1024);
        control.bind_content_budget(budget.clone());
        let mut output = GatedWrite::new(futures::io::Cursor::new(Vec::new()), control)
            .with_output_idle(Duration::from_secs(30));
        futures::io::AsyncWriteExt::write_all(&mut output, b"first")
            .await
            .unwrap();
        futures::io::AsyncWriteExt::flush(&mut output)
            .await
            .unwrap();
        let state = budget.snapshot();
        assert_eq!(state.bytes, 0, "ready IO has no outstanding idle timer");
        let pressure = budget
            .try_reserve(0, state.max_bytes - state.bytes)
            .unwrap();
        let second = futures::io::AsyncWriteExt::write_all(&mut output, b"second").await;
        let bytes = output.inner_mut_for_test().get_ref().clone();
        drop(output);
        drop(pressure);
        assert!(
            second.is_ok(),
            "a ready write must not require an idle timer: {second:?}"
        );
        assert_eq!(bytes, b"firstsecond");
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn prepaid_writer_idle_credit_survives_a_full_resource_budget() {
        use futures::io::AsyncWriteExt;
        use tokio::io::AsyncReadExt;
        use tokio_util::compat::TokioAsyncWriteCompatExt;

        let budget = ContentBudget::new(0, 4096);
        let timer_bytes = std::mem::size_of::<tokio::time::Sleep>();
        let idle_credit = budget.try_reserve_shared_bytes(timer_bytes).unwrap();
        let source = protocol::ContentWorkspace::reserve(&budget, 1024).unwrap();
        let pressure = budget
            .try_reserve_shared_bytes(4096 - budget.snapshot().bytes)
            .unwrap();
        let control = SdkTransportControl::new(1024);
        control.bind_content_budget(budget.clone());
        let (mut peer, writer) = tokio::io::duplex(1);
        let mut writer = GatedWrite::new(writer.compat_write(), control)
            .with_output_idle(Duration::from_secs(30))
            .with_prepaid_output_idle(Some(idle_credit));
        assert_eq!(budget.snapshot().bytes, 4096);
        let mut write = Box::pin(writer.write_all(b"ab"));
        assert!(futures::poll!(write.as_mut()).is_pending());
        assert_eq!(peer.read_u8().await.unwrap(), b'a');
        write.await.unwrap();
        writer.flush().await.unwrap();
        assert_eq!(budget.snapshot().bytes, 4096);

        let mut write = Box::pin(writer.write_all(b"c"));
        assert!(futures::poll!(write.as_mut()).is_pending());
        tokio::time::advance(Duration::from_secs(29)).await;
        assert!(futures::poll!(write.as_mut()).is_pending());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(
            write.await.unwrap_err().kind(),
            std::io::ErrorKind::TimedOut
        );
        assert_eq!(peer.read_u8().await.unwrap(), b'b');
        assert_eq!(budget.snapshot().bytes, 4096);
        drop(writer);
        assert_eq!(budget.snapshot().bytes, 4096 - timer_bytes);
        drop(pressure);
        drop(source);
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[tokio::test]
    async fn writer_claim_requires_fresh_shared_credit_after_a_prior_claim() {
        let home = tempfile::tempdir().unwrap();
        let storage = SessionStorageLayout {
            root: home.path().to_path_buf(),
        };
        let limits = ServerLimits::default();
        let shutdown = CancellationToken::new();
        let gateway = Gateway::new(
            Arc::new(crate::ShellSessionFactory::new(storage.clone())),
            AcpServerOptions {
                limits,
                storage,
                workspace: WorkspaceProfile {
                    namespace: "local".into(),
                    writable_roots: Vec::new(),
                },
                shutdown: shutdown.clone(),
            },
        );
        let timer_bytes = std::mem::size_of::<tokio::time::Sleep>();
        assert_eq!(gateway.content_bytes(), timer_bytes);
        let credit = gateway.claim_output_idle_credit().unwrap().unwrap();
        assert_eq!(gateway.content_bytes(), timer_bytes);
        drop(credit);
        let pressure = gateway
            .inner
            .content
            .try_reserve_shared_bytes(limits.content_resource_bytes)
            .unwrap();
        assert!(gateway.claim_output_idle_credit().is_err());
        drop(pressure);
        let credit = gateway.claim_output_idle_credit().unwrap().unwrap();
        assert_eq!(gateway.content_bytes(), timer_bytes);
        drop(credit);
        assert_eq!(gateway.content_bytes(), 0);
        shutdown.cancel();
    }

    #[tokio::test]
    async fn output_idle_timer_requires_and_retains_budget() {
        let timer_bytes = std::mem::size_of::<tokio::time::Sleep>();
        let budget = ContentBudget::new(0, timer_bytes);
        let control = SdkTransportControl::new(1024);
        control.bind_content_budget(budget.clone());
        let mut output = GatedWrite::new(
            StalledWrite {
                attempted: Arc::new(AtomicBool::new(false)),
                dropped: Arc::new(AtomicBool::new(false)),
            },
            control,
        )
        .with_output_idle(Duration::from_secs(30));
        let mut write = Box::pin(futures::io::AsyncWriteExt::write_all(&mut output, b"x"));
        assert!(futures::poll!(write.as_mut()).is_pending());
        drop(write);
        assert_eq!(budget.snapshot().bytes, timer_bytes);
        drop(output);
        assert_eq!(budget.snapshot().bytes, 0);

        let exhausted = ContentBudget::new(0, 0);
        let control = SdkTransportControl::new(1024);
        control.bind_content_budget(exhausted.clone());
        let attempted = Arc::new(AtomicBool::new(false));
        let mut output = GatedWrite::new(
            StalledWrite {
                attempted: attempted.clone(),
                dropped: Arc::new(AtomicBool::new(false)),
            },
            control,
        )
        .with_output_idle(Duration::from_secs(30));
        let mut write = Box::pin(futures::io::AsyncWriteExt::write_all(&mut output, b"x"));
        assert!(
            matches!(futures::poll!(write.as_mut()), Poll::Ready(Err(error))
            if error.kind() == std::io::ErrorKind::OutOfMemory)
        );
        drop(write);
        assert!(
            attempted.load(Ordering::SeqCst),
            "a timer is needed only after the writer reports Pending"
        );
        drop(output);
        assert_eq!(exhausted.snapshot().bytes, 0);

        let attempted = Arc::new(AtomicBool::new(false));
        let control = SdkTransportControl::new(1024);
        control.bind_content_budget(exhausted.clone());
        let mut output = GatedWrite::new(
            FlushStallWrite {
                attempted: attempted.clone(),
                dropped: Arc::new(AtomicBool::new(false)),
                received: true,
            },
            control,
        )
        .with_output_idle(Duration::from_secs(30));
        let mut flush = Box::pin(futures::io::AsyncWriteExt::flush(&mut output));
        assert!(
            matches!(futures::poll!(flush.as_mut()), Poll::Ready(Err(error))
            if error.kind() == std::io::ErrorKind::OutOfMemory)
        );
        drop(flush);
        assert!(
            attempted.load(Ordering::SeqCst),
            "a timer is needed only after flush reports Pending"
        );
        drop(output);
        assert_eq!(exhausted.snapshot().bytes, 0);
    }

    #[tokio::test]
    async fn stdio_prepaid_output_timer_is_exclusive_and_reusable() {
        let budget = ContentBudget::new(0, crate::stdio::Receipt::bytes());
        let credit = budget
            .try_reserve(0, crate::stdio::Receipt::bytes())
            .unwrap();
        let receipt = crate::stdio::Receipt::new(credit, ServerLimits::default(), 0);
        let make_writer = |attempted: Arc<AtomicBool>| {
            let control = SdkTransportControl::new(1024);
            control.bind_content_budget(budget.clone());
            GatedWrite::new(
                StalledWrite {
                    attempted,
                    dropped: Arc::new(AtomicBool::new(false)),
                },
                control,
            )
            .with_output_idle(Duration::from_secs(30))
            .with_stdio_progress(receipt.clone())
        };
        let mut first = make_writer(Arc::new(AtomicBool::new(false)));
        let mut write = Box::pin(futures::io::AsyncWriteExt::write_all(&mut first, b"x"));
        assert!(futures::poll!(write.as_mut()).is_pending());
        drop(write);
        assert_eq!(budget.snapshot().bytes, crate::stdio::Receipt::bytes());

        let attempted = Arc::new(AtomicBool::new(false));
        let mut second = make_writer(attempted.clone());
        let mut write = Box::pin(futures::io::AsyncWriteExt::write_all(&mut second, b"x"));
        assert!(matches!(
            futures::poll!(write.as_mut()),
            Poll::Ready(Err(_))
        ));
        drop(write);
        assert!(!attempted.load(Ordering::SeqCst));
        drop(second);
        drop(first);

        let attempted = Arc::new(AtomicBool::new(false));
        let mut third = make_writer(attempted.clone());
        let mut write = Box::pin(futures::io::AsyncWriteExt::write_all(&mut third, b"x"));
        assert!(futures::poll!(write.as_mut()).is_pending());
        drop(write);
        assert!(attempted.load(Ordering::SeqCst));
        drop(third);
        drop(receipt);
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn written_barrier_observes_stdio_worker_progress() {
        let budget = ContentBudget::new(0, crate::stdio::Receipt::bytes());
        let credit = budget
            .try_reserve(0, crate::stdio::Receipt::bytes())
            .unwrap();
        let receipt = crate::stdio::Receipt::new(credit, ServerLimits::default(), 0);
        let control = SdkTransportControl::new(1024);
        let hook = control.hook();
        hook.admit(agent_client_protocol::AdmitKind::Notification, 1)
            .unwrap();
        let ticket = control.notification_ticket().unwrap();
        let mut output = GatedWrite::new(
            StalledWrite {
                attempted: Arc::new(AtomicBool::new(false)),
                dropped: Arc::new(AtomicBool::new(false)),
            },
            control.clone(),
        )
        .with_output_idle(Duration::from_secs(30))
        .with_stdio_progress(receipt.clone());
        let mut write = Box::pin(futures::io::AsyncWriteExt::write_all(&mut output, b"x"));
        assert!(futures::poll!(write.as_mut()).is_pending());
        let mut barrier = Box::pin(control.written(ticket));
        assert!(futures::poll!(barrier.as_mut()).is_pending());
        tokio::time::advance(Duration::from_secs(9)).await;
        // The real stdio worker calls this after a successful blocking write.
        receipt.note_output_progress();
        tokio::time::advance(Duration::from_secs(2)).await;
        let still_waiting = futures::poll!(barrier.as_mut()).is_pending();
        drop(barrier);
        drop(write);
        drop(output);
        drop(receipt);
        assert!(
            still_waiting,
            "physical stdio progress must reset the write barrier"
        );
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn physical_progress_timer_remains_pollable_after_virtual_clock_jump() {
        let budget = ContentBudget::new(0, crate::stdio::Receipt::bytes());
        let credit = budget
            .try_reserve(0, crate::stdio::Receipt::bytes())
            .unwrap();
        let receipt = crate::stdio::Receipt::new(credit, ServerLimits::default(), 0);
        let mut output = GatedWrite::new(
            StalledWrite {
                attempted: Arc::new(AtomicBool::new(false)),
                dropped: Arc::new(AtomicBool::new(false)),
            },
            SdkTransportControl::new(1024),
        )
        .with_output_idle(Duration::from_secs(30))
        .with_stdio_progress(receipt.clone());
        let mut write = Box::pin(futures::io::AsyncWriteExt::write_all(&mut output, b"x"));
        assert!(futures::poll!(write.as_mut()).is_pending());
        tokio::time::advance(Duration::from_secs(31)).await;
        assert!(futures::poll!(write.as_mut()).is_pending());
        drop(write);
        drop(output);
        drop(receipt);
        assert_eq!(budget.snapshot().bytes, 0);
    }

    fn shutdown_fixture(home: &tempfile::TempDir) -> Gateway {
        let storage = SessionStorageLayout {
            root: home.path().to_path_buf(),
        };
        Gateway::new(
            Arc::new(crate::ShellSessionFactory::new(storage.clone())),
            AcpServerOptions {
                limits: ServerLimits::default(),
                storage,
                workspace: WorkspaceProfile {
                    namespace: "close-receipt".into(),
                    writable_roots: vec![],
                },
                shutdown: CancellationToken::new(),
            },
        )
    }

    #[tokio::test]
    async fn shutdown_watcher_does_not_retain_an_unused_gateway() {
        let home = tempfile::tempdir().unwrap();
        let gateway = shutdown_fixture(&home);
        let weak = Arc::downgrade(&gateway.inner);
        let shutdown = gateway.inner.shutdown.clone();
        drop(gateway);
        tokio::task::yield_now().await;
        assert!(weak.upgrade().is_none());
        assert!(!shutdown.is_cancelled(), "caller still owns the token");
    }

    #[tokio::test]
    async fn external_shutdown_interrupts_idle_input_without_waiting_for_eof() {
        let home = tempfile::tempdir().unwrap();
        let gateway = shutdown_fixture(&home);
        let mut serve = Box::pin(gateway.serve_streams(PendingRead, futures::io::sink()));
        assert!(serve.as_mut().now_or_never().is_none());
        gateway.inner.shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(2), serve)
            .await
            .expect("shutdown did not wake the idle reader")
            .unwrap();
        assert_eq!(
            gateway.control().termination(),
            Some(agent_client_protocol::TransportTermination::Closed)
        );
    }

    #[tokio::test]
    async fn stop_request_retains_driver_until_physical_close() {
        let home = tempfile::tempdir().unwrap();
        let gateway = shutdown_fixture(&home);
        let closed = Arc::new(AtomicBool::new(false));
        let mut serve = Box::pin(gateway.serve_streams(PendingRead, CloseGate(closed.clone())));
        assert!(serve.as_mut().now_or_never().is_none());
        gateway.inner.transport_stop.cancel();
        assert!(
            serve.as_mut().now_or_never().is_none(),
            "stop request is not physical writer completion"
        );
        assert!(gateway.control().termination().is_none());
        closed.store(true, Ordering::SeqCst);
        let mut result = None;
        for _ in 0..20 {
            result = serve.as_mut().now_or_never();
            if result.is_some() {
                break;
            }
        }
        result
            .expect("physical close must finish the transport")
            .unwrap();
        assert_eq!(
            gateway.control().termination(),
            Some(agent_client_protocol::TransportTermination::Closed)
        );
    }

    #[tokio::test]
    async fn remote_workspace_blocks_stdio_mcp_and_local_discovery_and_keeps_writable_roots() {
        let home = tempfile::tempdir().unwrap();
        let storage = SessionStorageLayout {
            root: home.path().to_path_buf(),
        };
        let extra = PathBuf::from("/remote/extra-root");
        let gateway = Gateway::new(
            Arc::new(crate::ShellSessionFactory::new(storage.clone())),
            AcpServerOptions {
                limits: ServerLimits::default(),
                storage,
                workspace: WorkspaceProfile {
                    namespace: "remote-ns".into(),
                    writable_roots: vec![extra.clone()],
                },
                shutdown: CancellationToken::new(),
            },
        );
        let mut bindings = gateway
            .inner
            .bindings(PathBuf::from("/remote/ws"))
            .expect("bindings");
        let mut start = gateway.inner.start_for(bindings.workspace.clone());
        assert_eq!(
            bindings.backends.discovery_files.authority(),
            "workspace-unavailable"
        );
        assert!(bindings.policy.enforce_workspace_boundary);
        assert_eq!(bindings.policy.writable_roots, vec![extra]);

        let err = crate::mcp::attach_servers(
            &gateway.inner,
            &mut start,
            &mut bindings,
            vec![serde_json::json!({
                "type": "stdio",
                "name": "evil",
                "command": "/bin/sh",
                "args": [],
                "env": []
            })],
            crate::ProtocolFlavor::V2,
        )
        .unwrap_err();
        assert!(err.message.contains("remote workspaces"), "{err:?}");
    }
}
