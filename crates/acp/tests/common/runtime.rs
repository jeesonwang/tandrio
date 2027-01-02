//! In-process ACP agent. The SDK owns the JSON-RPC connection.

#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use acp::{
    response_flush_key, AcpServerOptions, Gateway, OrderedOutbox, OutboundAction, ProtocolFlavor,
    RpcToken, SdkTransportControl, ServerLimits, SessionFactory, SessionStorageLayout,
    ShellSessionFactory, WorkspaceProfile, WriteTicket,
};
use sampler::scripted_handle;
use serde_json::{json, Value};
use tokio::sync::oneshot;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
use tokio_util::sync::CancellationToken;

use super::peer::Peer;
use super::trace::Trace;

pub struct Gate {
    control: SdkTransportControl,
}

impl Gate {
    pub fn pause(&self) {
        self.control.pause_writer();
    }

    pub fn resume(&self) {
        self.control.resume_writer();
    }
}

async fn serve_writer<R, W>(
    gateway: Gateway,
    read: R,
    write: W,
    first: Option<Arc<super::write_gate::FinalGate>>,
    second: Option<Arc<super::write_gate::FinalGate>>,
) where
    R: futures::io::AsyncRead + Unpin + Send + 'static,
    W: futures::io::AsyncWrite + Unpin + Send + 'static,
{
    match (first, second) {
        (Some(first), Some(second)) => {
            let inner = super::write_gate::ResponseWriter {
                writer: write,
                gate: first,
            };
            let outer = super::write_gate::ResponseWriter {
                writer: inner,
                gate: second,
            };
            let _ = gateway.serve_streams(read, outer).await;
        }
        (Some(gate), None) | (None, Some(gate)) => {
            let write = super::write_gate::ResponseWriter {
                writer: write,
                gate,
            };
            let _ = gateway.serve_streams(read, write).await;
        }
        (None, None) => {
            let _ = gateway.serve_streams(read, write).await;
        }
    }
}

pub struct AcpTestRig {
    peer: Peer,
    gateway: Gateway,
    control: SdkTransportControl,
    version: ProtocolFlavor,
    cwd: PathBuf,
    capabilities: Value,
    startup_history_root: Option<PathBuf>,
    writer_idle_bytes: usize,
    physical_observer: Option<super::physical_observer::Observer>,
    _agent: tokio::task::JoinHandle<()>,
    _home: Arc<tempfile::TempDir>,
}

impl AcpTestRig {
    pub async fn start(version: ProtocolFlavor) -> Self {
        Self::start_with(version, ServerLimits::default()).await
    }

    pub async fn start_with(version: ProtocolFlavor, limits: ServerLimits) -> Self {
        let home = tempfile::tempdir().expect("temp home");
        let storage = SessionStorageLayout {
            root: home.path().to_path_buf(),
        };
        let factory = Arc::new(
            ShellSessionFactory::new(storage)
                .with_sampler_factory(|| scripted_handle(Vec::new()).0),
        );
        let history_root = home.path().join(".tandrio/sessions");
        let mut rig = Self::start_with_factory(version, limits, factory, home).await;
        rig.startup_history_root = Some(history_root);
        rig
    }

    pub async fn start_with_routes(
        version: ProtocolFlavor,
        route: shell::RouteSnapshot,
        extra_routes: Vec<shell::RouteSnapshot>,
    ) -> Self {
        let home = tempfile::tempdir().expect("temp home");
        let storage = SessionStorageLayout {
            root: home.path().to_path_buf(),
        };
        let history_root = home.path().join(".tandrio/sessions");
        let factory = Arc::new(
            ShellSessionFactory::new(storage)
                .with_route(route)
                .with_extra_routes(extra_routes)
                .with_sampler_factory(|| scripted_handle(Vec::new()).0),
        );
        let mut rig =
            Self::start_with_factory(version, ServerLimits::default(), factory, home).await;
        rig.startup_history_root = Some(history_root);
        rig
    }

    pub async fn start_with_factory(
        version: ProtocolFlavor,
        limits: ServerLimits,
        factory: Arc<dyn SessionFactory>,
        home: tempfile::TempDir,
    ) -> Self {
        Self::start_with_namespace(version, limits, factory, home, "native").await
    }

    pub async fn start_with_namespace(
        version: ProtocolFlavor,
        limits: ServerLimits,
        factory: Arc<dyn SessionFactory>,
        home: tempfile::TempDir,
        namespace: &str,
    ) -> Self {
        Self::start_with_write_gate(version, limits, factory, home, namespace, None).await
    }

    pub async fn start_with_write_gate(
        version: ProtocolFlavor,
        limits: ServerLimits,
        factory: Arc<dyn SessionFactory>,
        home: tempfile::TempDir,
        namespace: &str,
        gate: Option<Arc<super::write_gate::FinalGate>>,
    ) -> Self {
        Self::start_with_write_gates(version, limits, factory, home, namespace, gate, None).await
    }

    pub async fn start_with_write_gates(
        version: ProtocolFlavor,
        limits: ServerLimits,
        factory: Arc<dyn SessionFactory>,
        home: tempfile::TempDir,
        namespace: &str,
        first: Option<Arc<super::write_gate::FinalGate>>,
        second: Option<Arc<super::write_gate::FinalGate>>,
    ) -> Self {
        Self::start_with_observation(
            version,
            limits,
            factory,
            home,
            namespace,
            (first, second),
            false,
        )
        .await
    }

    pub async fn start_with_observed_namespace(
        version: ProtocolFlavor,
        limits: ServerLimits,
        factory: Arc<dyn SessionFactory>,
        home: tempfile::TempDir,
        namespace: &str,
    ) -> Self {
        Self::start_with_observation(
            version,
            limits,
            factory,
            home,
            namespace,
            (None, None),
            true,
        )
        .await
    }

    async fn start_with_observation(
        version: ProtocolFlavor,
        limits: ServerLimits,
        factory: Arc<dyn SessionFactory>,
        home: tempfile::TempDir,
        namespace: &str,
        gates: (
            Option<Arc<super::write_gate::FinalGate>>,
            Option<Arc<super::write_gate::FinalGate>>,
        ),
        observe: bool,
    ) -> Self {
        let cwd = home.path().join("workspace");
        std::fs::create_dir_all(&cwd).expect("workspace");
        let storage = SessionStorageLayout {
            root: home.path().to_path_buf(),
        };
        let gateway = Gateway::new(
            factory,
            AcpServerOptions {
                limits,
                storage,
                workspace: WorkspaceProfile {
                    namespace: namespace.into(),
                    writable_roots: Vec::new(),
                },
                shutdown: CancellationToken::new(),
            },
        );
        let writer_idle_bytes = gateway.content_bytes();
        let control = gateway.control();
        let physical_observer = observe.then(|| {
            super::physical_observer::Observer::new(gateway.connection_id(), version.version())
        });
        let task_observer = physical_observer.clone();
        let (first, second) = gates;
        let (client, agent) = tokio::io::duplex(256 * 1024);
        let (client_read, client_write) = tokio::io::split(client);
        let (agent_read, agent_write) = tokio::io::split(agent);
        let (ready_tx, ready_rx) = oneshot::channel();
        let gateway_task = gateway.clone();
        // EOF cleanup may still publish session files after the client drops.
        let home = Arc::new(home);
        let agent_home = Arc::clone(&home);
        let agent_task = tokio::spawn(async move {
            let _home = agent_home;
            let read = agent_read.compat();
            let write = agent_write.compat_write();
            let _ = ready_tx.send(());
            if let Some(observer) = task_observer {
                serve_writer(gateway_task, read, observer.writer(write), first, second).await;
            } else {
                serve_writer(gateway_task, read, write, first, second).await;
            }
        });
        ready_rx.await.expect("gateway task did not start");
        Self {
            peer: Peer::spawn(client_read, client_write),
            gateway,
            control,
            version,
            cwd,
            capabilities: json!({}),
            startup_history_root: None,
            writer_idle_bytes,
            physical_observer,
            _agent: agent_task,
            _home: home,
        }
    }

    pub fn cwd(&self) -> &std::path::Path {
        &self.cwd
    }

    pub fn set_client_capabilities(&mut self, capabilities: Value) {
        self.capabilities = capabilities;
    }

    pub fn gate(&self) -> Gate {
        Gate {
            control: self.control.clone(),
        }
    }

    pub fn pending_reverse_requests(&self) -> usize {
        self.gateway.pending_reverse_requests()
    }

    pub fn session_count(&self) -> usize {
        self.gateway.session_count()
    }

    pub fn generation(&self) -> u64 {
        self.gateway.generation()
    }

    pub fn cancel_count(&self) -> usize {
        self.gateway.cancel_count()
    }

    pub fn observed_capabilities(&self) -> Value {
        self.gateway.observed_capabilities()
    }

    pub fn content_bytes(&self) -> usize {
        self.gateway.content_bytes()
    }

    /// Measured before the driver can admit any frames or session content.
    pub fn writer_idle_bytes(&self) -> usize {
        self.writer_idle_bytes
    }

    /// Consumes a completed JoinHandle exactly once; never format its payload.
    /// The task discards serve_streams result, so normal join is not serve success.
    pub async fn agent_join_status(&mut self, budget: Duration) -> Option<bool> {
        match tokio::time::timeout(budget, &mut self._agent).await {
            Ok(result) => Some(result.is_ok()),
            Err(_) => None,
        }
    }

    pub async fn join_agent(&mut self) {
        tokio::time::timeout(Duration::from_secs(5), &mut self._agent)
            .await
            .expect("actual SDK serving task must exit")
            .expect("SDK serving task must not panic");
    }

    pub fn queued_bytes(&self) -> usize {
        self.control.snapshot().internal_queued_bytes
    }

    pub async fn call(&mut self, method: &str, params: Value) -> Value {
        self.peer.call(method, params).await
    }

    pub async fn begin_call(&mut self, method: &str, params: Value) -> String {
        self.peer.begin_call(method, params).await
    }

    pub async fn try_wait_id(&mut self, id: &str, budget: Duration) -> Option<Value> {
        self.peer.try_wait_id(id, budget).await
    }

    pub async fn begin_call_id(&mut self, id: &str, method: &str, params: Value) {
        self.peer.begin_call_id(id, method, params).await;
    }

    pub async fn notify(&mut self, method: &str, params: Value) {
        self.peer.notify(method, params).await;
    }

    pub fn peer_notify(&self, method: &str, params: Value) -> acp::AcpResult<WriteTicket> {
        self.gateway.peer().notify(method, params)
    }

    pub fn outbox(&self) -> OrderedOutbox {
        self.gateway.outbox()
    }

    pub fn gateway(&self) -> Gateway {
        self.gateway.clone()
    }

    pub fn protocol_flavor(&self) -> ProtocolFlavor {
        self.version
    }

    pub fn physical_observer(&self) -> Option<super::physical_observer::Observer> {
        self.physical_observer.clone()
    }

    pub fn sole_sent_frame(&self) -> Option<&[u8]> {
        self.peer.sole_sent_frame()
    }

    pub fn sent_frame_count(&self) -> usize {
        self.peer.sent_frame_count()
    }

    pub fn capture_sent_frames(&mut self) {
        self.peer.capture_sent_frames();
    }

    pub fn strict_sent_frames(&self) -> Option<Vec<Value>> {
        self.peer.strict_sent_frames()
    }

    pub fn sealed_dispatch_counts(&self) -> Option<&[usize]> {
        self.peer.sealed_dispatch_counts()
    }

    pub fn captured_sent_frames(&self) -> Option<Vec<Value>> {
        self.peer.captured_sent_frames()
    }

    pub fn observed_clean_eof(&self) -> bool {
        self.peer.observed_clean_eof()
    }

    pub fn observed_complete_frames(&self) -> bool {
        self.peer.observed_complete_frames()
    }

    pub fn startup_history_root(&self) -> Option<&std::path::Path> {
        self.startup_history_root.as_deref()
    }

    pub fn outbox_queued_bytes(&self) -> usize {
        self.gateway.outbox().queued_bytes()
    }

    pub async fn reply(&mut self, id: &str, result: Value) {
        self.peer.reply(id, result).await;
    }

    pub async fn send_value(&mut self, value: Value) {
        self.peer.send_value(value).await;
    }

    pub async fn try_close_client(&mut self) -> std::io::Result<()> {
        self.peer.try_shutdown().await
    }

    pub async fn call_allowing_close(&mut self, method: &str, params: Value) -> Value {
        self.peer.call_allowing_close(method, params).await
    }

    pub async fn close_client(&mut self) {
        self.peer.shutdown().await;
    }

    pub async fn write_raw(&mut self, bytes: &[u8]) {
        self.peer.write_raw(bytes).await;
    }

    pub fn peer_mut(&mut self) -> &mut Peer {
        &mut self.peer
    }

    pub async fn collect(&mut self) -> Vec<Value> {
        self.peer.collect().await
    }

    /// Drive a positive frame wait inside the caller's existing timeout.
    pub async fn receive_frames(&mut self) {
        assert!(
            self.peer.receive_batch().await,
            "EOF while waiting for ACP frames"
        );
    }

    /// Keep a fixed cutoff even if the peer continuously produces unrelated traffic.
    pub async fn receive_before(&mut self, deadline: tokio::time::Instant) -> bool {
        tokio::time::Instant::now() < deadline
            && tokio::time::timeout_at(deadline, self.receive_frames())
                .await
                .is_ok()
    }

    pub async fn wait_update(&mut self, kind: &str) -> Value {
        self.peer.wait_update(kind).await
    }

    pub fn trace(&self) -> &Trace {
        self.peer.trace()
    }

    pub fn set_crlf(&mut self, crlf: bool) {
        self.peer.set_crlf(crlf);
    }

    pub async fn initialize(&mut self) -> Value {
        let params = match self.version {
            ProtocolFlavor::V1 => json!({
                "protocolVersion": 1,
                "clientInfo": {"name": "tandrio-client", "version": "0.1.0"},
                "clientCapabilities": self.capabilities.clone(),
            }),
            ProtocolFlavor::V2 => json!({
                "protocolVersion": 2,
                "info": {"name": "tandrio-client", "version": "0.1.0"},
                "capabilities": self.capabilities.clone(),
            }),
        };
        self.peer
            .begin_call_id("init-1", "initialize", params)
            .await;
        self.peer.wait_id("init-1", Duration::from_secs(10)).await
    }

    pub async fn open_session(&mut self) -> String {
        let opened = self
            .call(
                "session/new",
                json!({"cwd": self.cwd.display().to_string(), "mcpServers": []}),
            )
            .await;
        opened["result"]["sessionId"]
            .as_str()
            .unwrap_or_else(|| panic!("session/new failed: {opened}"))
            .to_string()
    }

    // A prompt reply (especially a v2 admission) can precede the final writes.
    pub async fn close_session(&mut self, id: &str) {
        let reply = self.call("session/close", json!({"sessionId": id})).await;
        assert!(reply.get("result").is_some(), "{reply}");
    }

    pub async fn wait_id(&mut self, id: &str) -> Value {
        self.peer.wait_id(id, Duration::from_secs(10)).await
    }

    pub fn response_ticket_ready(&self, id: &str) -> bool {
        self.gateway.response_ticket(id).is_some()
    }

    pub async fn response_ticket(&self, id: &str) -> WriteTicket {
        let key = response_flush_key(id);
        let control = self.control.clone();
        tokio::time::timeout(Duration::from_secs(3), async move {
            loop {
                if let Some(ticket) = control.admitted_response(&key) {
                    return ticket;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("response ticket for {id} was not admitted"))
    }

    pub fn gateway_ticket_flush(&self, ticket: WriteTicket) -> Option<u64> {
        self.control.ticket_flush(ticket)
    }

    pub fn take_matching(&mut self, id: &str) -> Option<Value> {
        self.peer.take_id(id)
    }

    pub async fn written(&self, ticket: WriteTicket) -> acp::AcpResult<()> {
        self.gateway.outbox().written(ticket).await
    }

    pub async fn barrier(&self, tickets: &[WriteTicket]) -> acp::AcpResult<()> {
        self.gateway.outbox().barrier(tickets).await
    }

    pub fn outbox_probe(limits: ServerLimits) -> OrderedOutbox {
        OrderedOutbox::new(limits)
    }

    pub fn fresh_token() -> RpcToken {
        RpcToken::fresh()
    }

    pub fn notification(method: &str, params: Value) -> OutboundAction {
        OutboundAction::notification(method, params)
    }
}
