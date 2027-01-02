use super::*;
use futures::FutureExt;
use serde_json::Value;

const WRITER_IDLE_BYTES: usize = std::mem::size_of::<tokio::time::Sleep>();

struct RouteTestReservations {
    outbox: crate::transport::OrderedOutbox,
    tickets: Vec<WriteTicket>,
}

impl RouteTestReservations {
    fn saturate(outbox: crate::transport::OrderedOutbox) -> Self {
        let mut guard = Self {
            outbox,
            tickets: Vec::new(),
        };
        for _ in 0..65536 {
            match guard.outbox.enqueue(crate::OutboundAction::notification(
                "session/update",
                serde_json::json!({"update":{"sessionUpdate":"agent_message_chunk"}}),
            )) {
                Ok(ticket) => guard.tickets.push(ticket),
                Err(_) => return guard,
            }
        }
        panic!("outbox did not reach its configured bound");
    }
}

impl Drop for RouteTestReservations {
    fn drop(&mut self) {
        for ticket in self.tickets.drain(..) {
            self.outbox.release_unsent(ticket);
        }
    }
}

struct RouteTestJournalFault(std::path::PathBuf);
impl Drop for RouteTestJournalFault {
    fn drop(&mut self) {
        crate::projection::fail_next_journal_appends(&self.0, 0);
    }
}

async fn route_test_cleanup(
    gateway: &crate::Gateway,
    cell: &SessionCell,
    mut driver: tokio::task::JoinHandle<crate::AcpResult<()>>,
    outcome: Result<Result<(), Box<dyn std::any::Any + Send>>, tokio::time::error::Elapsed>,
) {
    let close = tokio::time::timeout(
        Duration::from_secs(3),
        gateway.lifecycle().close(&cell.native_id()),
    )
    .await;
    driver.abort();
    let joined = tokio::time::timeout(Duration::from_secs(3), &mut driver).await;
    let close_ok = matches!(close, Ok(Ok(_)));
    let driver_ok = match joined {
        Ok(Ok(Ok(()))) => true,
        Ok(Err(error)) if error.is_cancelled() => true,
        _ => false,
    };
    // Report cleanup separately before resuming the original panic.  In
    // particular, a JoinError caused by a panic is not a successful abort.
    if !close_ok || !driver_ok {
        eprintln!("route test cleanup unconfirmed: close_ok={close_ok} driver_ok={driver_ok}");
    }
    match outcome {
        Ok(Ok(())) => {
            assert!(close_ok, "route test cleanup close failed");
            assert!(driver_ok, "route test driver termination unconfirmed");
        }
        Ok(Err(payload)) => std::panic::resume_unwind(payload),
        Err(_) => panic!("route test deadline"),
    }
}

#[cfg(feature = "test-local-accepted")]
pub(crate) struct LocalDropSpawn {
    pub wire_id: String,
    pub control: agent_client_protocol::TaskDropControl,
    pub sentinel: LocalDropSentinel,
}

#[cfg(feature = "test-local-accepted")]
pub(crate) struct LocalDropSentinel(pub Option<oneshot::Sender<()>>);
#[cfg(feature = "test-local-accepted")]
impl Drop for LocalDropSentinel {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(());
        }
    }
}

#[cfg(feature = "test-local-accepted")]
pub(super) struct LocalAcceptedGate {
    pub rpc: Option<RpcToken>,
    pub arrived: oneshot::Sender<(RpcToken, chat::PromptAccepted, String)>,
    pub resume: oneshot::Receiver<()>,
    pub continued: Arc<AtomicBool>,
}

#[derive(Default)]
struct V1WriterObservation {
    enabled: AtomicBool,
    accepted: AtomicUsize,
    pending_accepted: AtomicUsize,
    prefix_seen: AtomicBool,
    prefix_bytes: Mutex<Vec<u8>>,
    pending: Notify,
}

struct V1ObservedWriter<W> {
    inner: W,
    observation: Option<Arc<V1WriterObservation>>,
}

struct AbortTaskOnDrop(Option<tokio::task::AbortHandle>);

impl Drop for AbortTaskOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

impl<W: futures::io::AsyncWrite + Unpin> futures::io::AsyncWrite for V1ObservedWriter<W> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bytes: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let result = std::pin::Pin::new(&mut self.inner).poll_write(cx, bytes);
        if let Some(observation) = &self.observation {
            if observation.enabled.load(Ordering::SeqCst) {
                match &result {
                    std::task::Poll::Ready(Ok(n)) => {
                        observation.accepted.fetch_add(*n, Ordering::SeqCst);
                        if !observation.prefix_seen.load(Ordering::SeqCst) {
                            let mut prefix = observation.prefix_bytes.lock().unwrap();
                            prefix.extend_from_slice(&bytes[..*n]);
                            if prefix
                                .windows(b"held-prefix".len())
                                .any(|window| window == b"held-prefix")
                            {
                                observation.prefix_seen.store(true, Ordering::SeqCst);
                            }
                        }
                    }
                    std::task::Poll::Pending => {
                        let accepted = observation.accepted.load(Ordering::SeqCst);
                        if accepted > 0 && observation.prefix_seen.load(Ordering::SeqCst) {
                            observation
                                .pending_accepted
                                .store(accepted, Ordering::SeqCst);
                            observation.pending.notify_one();
                        }
                    }
                    _ => {}
                }
            }
        }
        result
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_close(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_close(cx)
    }
}

async fn fixture() -> (
    tempfile::TempDir,
    crate::Gateway,
    SessionCell,
    tokio::task::JoinHandle<crate::AcpResult<()>>,
    tokio::io::BufReader<tokio::io::DuplexStream>,
) {
    fixture_for(2).await
}

async fn fixture_for(
    version: u64,
) -> (
    tempfile::TempDir,
    crate::Gateway,
    SessionCell,
    tokio::task::JoinHandle<crate::AcpResult<()>>,
    tokio::io::BufReader<tokio::io::DuplexStream>,
) {
    fixture_for_capacity(version, 256 * 1024).await
}

async fn fixture_for_capacity(
    version: u64,
    capacity: usize,
) -> (
    tempfile::TempDir,
    crate::Gateway,
    SessionCell,
    tokio::task::JoinHandle<crate::AcpResult<()>>,
    tokio::io::BufReader<tokio::io::DuplexStream>,
) {
    let mut response = protocol::ConversationResponse::assistant("done", vec![]);
    response.stop_reason = Some(protocol::StopReason::Stop);
    let (sampler, _) = sampler::scripted_handle(vec![sampler::ScriptedResponse::Events(vec![
        sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response,
        },
    ])]);
    fixture_for_sampler_capacity(version, sampler, capacity).await
}

async fn fixture_for_sampler(
    version: u64,
    sampler: sampler::SamplerHandle,
) -> (
    tempfile::TempDir,
    crate::Gateway,
    SessionCell,
    tokio::task::JoinHandle<crate::AcpResult<()>>,
    tokio::io::BufReader<tokio::io::DuplexStream>,
) {
    fixture_for_sampler_capacity(version, sampler, 256 * 1024).await
}

async fn fixture_for_sampler_capacity(
    version: u64,
    sampler: sampler::SamplerHandle,
    capacity: usize,
) -> (
    tempfile::TempDir,
    crate::Gateway,
    SessionCell,
    tokio::task::JoinHandle<crate::AcpResult<()>>,
    tokio::io::BufReader<tokio::io::DuplexStream>,
) {
    fixture_for_sampler_capacity_and_id(version, sampler, capacity, None).await
}

// A custom factory is allowed to choose an ID independently of its history filename.
// Keep the handle, descriptor and real source owner identical; never rewrite an envelope.
struct LongSessionSource {
    sender: shell::SessionEventSender,
    admission: Arc<shell::EventProcessingAdmission>,
    shutdown_reports: mpsc::UnboundedSender<tools::ShutdownCleanupReport>,
}

struct LongSessionIdFactory {
    shell: crate::ShellSessionFactory,
    id: String,
    source: Arc<Mutex<Option<LongSessionSource>>>,
}

#[async_trait]
impl crate::SessionFactory for LongSessionIdFactory {
    async fn create(
        &self,
        start: crate::SessionStart,
        bindings: crate::SessionBindings,
    ) -> AcpResult<RuntimeSession> {
        let permission = bindings.permission.clone();
        let workspace = bindings.workspace.clone();
        let delivery = bindings.delivery.clone();
        // The backing actor serves config/lifecycle only. The custom source owns
        // the gateway admission exclusively; sharing it would invalidate ownership.
        let mut bindings = bindings;
        bindings.delivery = shell::EventDeliveryPolicy::Reliable(bindings.content_budget.clone());
        let runtime = crate::SessionFactory::create(&self.shell, start, bindings).await?;
        let path = runtime.handle.session_path();
        let (sender, receiver) = shell::session_event_channel();
        sender.bind_identity(&self.id, &self.id, &path, 0);
        let shell::EventDeliveryPolicy::ReliablePrepared(_, admission) = &delivery else {
            panic!("custom factory requires real gateway admission");
        };
        let (shutdown_reports, mut pending_reports) = mpsc::unbounded_channel();
        *self.source.lock().unwrap() = Some(LongSessionSource {
            admission: admission.clone(),
            sender: sender.with_policy(delivery),
            shutdown_reports,
        });
        let (commands, mut command_receiver) = mpsc::unbounded_channel();
        let backing_handle = runtime.handle;
        tokio::spawn(async move {
            while let Some(command) = command_receiver.recv().await {
                match command {
                    SessionCommand::ConfirmShutdown { respond_to } => {
                        let result = backing_handle.shutdown().await;
                        let history = backing_handle.shutdown_history().await;
                        let _ = respond_to.send(result.and(history));
                        return;
                    }
                    SessionCommand::ConfirmShutdownWithReport { respond_to } => {
                        // An incomplete receipt leaves the actor available for a retry.
                        if let Ok(report) = pending_reports.try_recv() {
                            let _ = respond_to.send(Ok(report));
                            continue;
                        }
                        let result = backing_handle.shutdown_with_report().await;
                        let history = backing_handle.shutdown_history().await;
                        let _ = respond_to.send(result.and_then(|report| history.map(|()| report)));
                        return;
                    }
                    other => backing_handle.send(other),
                }
            }
            let _ = backing_handle.shutdown().await;
            let _ = backing_handle.shutdown_history().await;
        });
        let handle = SessionHandle::from_parts(
            commands,
            receiver,
            self.id.clone(),
            workspace.roots()[0].clone(),
            path,
            permission,
        );
        Ok(RuntimeSession {
            handle: Arc::new(handle),
            descriptor: chat::SessionDescriptor {
                session_id: self.id.clone(),
                workspace,
                title: None,
                updated_at: "0".into(),
            },
            journal: runtime.journal,
        })
    }

    async fn catalog(
        &self,
        _context: &crate::FactoryContext,
    ) -> AcpResult<Vec<shell::RouteSnapshot>> {
        Ok(Vec::new())
    }
}

#[tokio::test]
async fn root_shutdown_incomplete_reports_keep_close_retryable() {
    let source = Arc::new(Mutex::new(None));
    let (_home, gateway, cell, driver, _client) = fixture_for_sampler_capacity_and_id(
        2,
        sampler::scripted_handle(vec![]).0,
        256 * 1024,
        Some(("root-receipt".into(), source.clone())),
    )
    .await;
    let _guard = AbortTaskOnDrop(Some(driver.abort_handle()));
    let source = source.lock().unwrap().take().unwrap();
    let id = cell.native_id();
    let incomplete = tools::ShutdownCleanupReport {
        cleanup_unconfirmed_task_ids: vec!["b-42".into()],
        timed_out: false,
    };
    let timeout = tools::ShutdownCleanupReport {
        timed_out: true,
        ..Default::default()
    };
    source.shutdown_reports.send(incomplete.clone()).unwrap();
    let error = gateway.lifecycle().close(&id).await.unwrap_err();
    assert_eq!(error.code, ProtocolError::INTERNAL_ERROR);
    let data = error.data.unwrap();
    assert_eq!(
        data["cleanupUnconfirmedTaskIds"],
        serde_json::json!(["b-42"])
    );
    assert_eq!(data["timedOut"], false);
    assert!(gateway.lifecycle().session(&id).is_some());

    source.shutdown_reports.send(timeout.clone()).unwrap();
    let error = cell.seal_transport_ended().await.unwrap_err();
    assert_eq!(error.data.unwrap()["timedOut"], true);

    for report in [incomplete, timeout] {
        source.shutdown_reports.send(report).unwrap();
        let mut resource = cell.clone();
        assert!(resource.cleanup().await.unwrap_err().unconfirmed);
        assert!(!cell.handle().is_root_shutdown_confirmed());
        assert!(!cell.consumer_shutdown_requested());
        assert!(gateway.lifecycle().session(&id).is_some());
    }

    gateway.lifecycle().close(&id).await.unwrap();
    assert!(cell.handle().is_root_shutdown_confirmed());
    assert!(cell.consumer_shutdown_requested());
    assert!(gateway.lifecycle().session(&id).is_none());
    assert_eq!(cell.close().await.unwrap().confirmed, 1);
}

#[tokio::test]
async fn root_shutdown_failure_keeps_delete_intent_until_clean_retry() {
    let (_home, gateway, cell, driver, _client) = fixture().await;
    let _guard = AbortTaskOnDrop(Some(driver.abort_handle()));
    let id = cell.native_id();
    let path = cell.handle().session_path();
    let release = Arc::new(Notify::new());
    release.notify_one();
    cell.handle()
        .set_shutdown_test_hold(Some(shell::session::ShutdownTestHold {
            started: Arc::new(Notify::new()),
            release,
            fail_with: Some("root cleanup failed".into()),
        }));
    let error = gateway.lifecycle().delete(&id).await.unwrap_err();
    assert_eq!(error.data.unwrap()["errors"][0][1], "root cleanup failed");
    assert!(path.exists() && chat::session_deletion_pending(&path));
    assert!(gateway.lifecycle().session(&id).is_some());
    assert!(!cell.consumer_shutdown_requested());

    cell.handle().set_shutdown_test_hold(None);
    gateway.lifecycle().delete(&id).await.unwrap();
    assert!(!path.exists() && !chat::session_deletion_pending(&path));
    assert!(gateway.lifecycle().session(&id).is_none());
}

async fn fixture_for_sampler_capacity_and_id(
    version: u64,
    sampler: sampler::SamplerHandle,
    capacity: usize,
    session_id: Option<(String, Arc<Mutex<Option<LongSessionSource>>>)>,
) -> (
    tempfile::TempDir,
    crate::Gateway,
    SessionCell,
    tokio::task::JoinHandle<crate::AcpResult<()>>,
    tokio::io::BufReader<tokio::io::DuplexStream>,
) {
    fixture_for_sampler_capacity_and_id_with_writer(
        version, sampler, capacity, session_id, None, false,
    )
    .await
}

async fn fixture_for_sampler_capacity_and_id_with_writer(
    version: u64,
    sampler: sampler::SamplerHandle,
    capacity: usize,
    session_id: Option<(String, Arc<Mutex<Option<LongSessionSource>>>)>,
    writer_observation: Option<Arc<V1WriterObservation>>,
    bounded_setup: bool,
) -> (
    tempfile::TempDir,
    crate::Gateway,
    SessionCell,
    tokio::task::JoinHandle<crate::AcpResult<()>>,
    tokio::io::BufReader<tokio::io::DuplexStream>,
) {
    fixture_for_terminal_sampler(
        version,
        sampler,
        capacity,
        session_id,
        writer_observation,
        bounded_setup,
        false,
    )
    .await
}

async fn fixture_for_terminal_sampler(
    version: u64,
    sampler: sampler::SamplerHandle,
    capacity: usize,
    session_id: Option<(String, Arc<Mutex<Option<LongSessionSource>>>)>,
    writer_observation: Option<Arc<V1WriterObservation>>,
    bounded_setup: bool,
    terminal: bool,
) -> (
    tempfile::TempDir,
    crate::Gateway,
    SessionCell,
    tokio::task::JoinHandle<crate::AcpResult<()>>,
    tokio::io::BufReader<tokio::io::DuplexStream>,
) {
    fixture_for_terminal_sampler_in_namespace(
        version,
        sampler,
        capacity,
        session_id,
        writer_observation,
        bounded_setup,
        terminal,
        "receipt-phases",
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn fixture_for_terminal_sampler_in_namespace(
    version: u64,
    sampler: sampler::SamplerHandle,
    capacity: usize,
    session_id: Option<(String, Arc<Mutex<Option<LongSessionSource>>>)>,
    writer_observation: Option<Arc<V1WriterObservation>>,
    bounded_setup: bool,
    terminal: bool,
    namespace: &str,
) -> (
    tempfile::TempDir,
    crate::Gateway,
    SessionCell,
    tokio::task::JoinHandle<crate::AcpResult<()>>,
    tokio::io::BufReader<tokio::io::DuplexStream>,
) {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
    use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
    let home = tempfile::tempdir().unwrap();
    let storage = crate::SessionStorageLayout {
        root: home.path().into(),
    };
    let factory = crate::ShellSessionFactory::new(storage.clone())
        .with_sampler_factory(move || sampler.clone());
    let factory: Arc<dyn crate::SessionFactory> = match session_id {
        Some((id, source)) => Arc::new(LongSessionIdFactory {
            shell: factory,
            id,
            source,
        }),
        None => Arc::new(factory),
    };
    let gateway = crate::Gateway::new(
        factory,
        crate::AcpServerOptions {
            limits: crate::ServerLimits::default(),
            storage,
            workspace: crate::WorkspaceProfile {
                namespace: namespace.into(),
                writable_roots: vec![],
            },
            shutdown: CancellationToken::new(),
        },
    );
    let (client, agent) = tokio::io::duplex(capacity);
    let (read, write) = tokio::io::split(agent);
    let serving = gateway.clone();
    let driver = tokio::spawn(async move {
        serving
            .serve_streams(
                read.compat(),
                V1ObservedWriter {
                    inner: write.compat_write(),
                    observation: writer_observation,
                },
            )
            .await
    });
    let mut fixture_cleanup = AbortTaskOnDrop(Some(driver.abort_handle()));
    let mut client = tokio::io::BufReader::new(client);
    let mut session = None;
    let mut setup_frames = 0usize;
    let mut setup_bytes = 0usize;
    // Allow a slow CI runner to stall during startup without renewing the budget per frame.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    for (id, method, params) in [
        (
            "init",
            "initialize",
            if version == 1 {
                if terminal {
                    serde_json::json!({"protocolVersion":1,"clientCapabilities":{"terminal":true}})
                } else {
                    serde_json::json!({"protocolVersion":1,"clientCapabilities":{}})
                }
            } else {
                serde_json::json!({"protocolVersion":2,"info":{"name":"receipt-phases","version":"1"},"capabilities":{}})
            },
        ),
        (
            "new",
            "session/new",
            serde_json::json!({"cwd":home.path(),"mcpServers":[]}),
        ),
    ] {
        let request = serde_json::json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        let request = format!("{request}\n");
        tokio::time::timeout_at(deadline, client.get_mut().write_all(request.as_bytes()))
            .await
            .unwrap_or_else(|_| panic!("ACP v{version} fixture timed out sending {method}"))
            .unwrap();
        let read_timeout = |_| {
            panic!(
                "ACP v{version} fixture timed out waiting for {method} (driver finished: {})",
                driver.is_finished()
            )
        };
        loop {
            let response: Value = if bounded_setup {
                setup_frames += 1;
                assert!(
                    setup_frames <= 128,
                    "local-owner inconclusive: setup frame count"
                );
                let mut bytes = Vec::new();
                let n = tokio::time::timeout_at(
                    deadline,
                    (&mut client).take(65537).read_until(b'\n', &mut bytes),
                )
                .await
                .unwrap_or_else(read_timeout)
                .unwrap();
                assert!(
                    n > 0 && bytes.len() <= 65536 && bytes.last() == Some(&b'\n'),
                    "local-owner inconclusive: setup frame"
                );
                setup_bytes += bytes.len();
                assert!(
                    setup_bytes <= 1024 * 1024,
                    "local-owner inconclusive: setup bytes"
                );
                serde_json::from_slice(&bytes).unwrap()
            } else {
                let mut line = String::new();
                let n = tokio::time::timeout_at(deadline, client.read_line(&mut line))
                    .await
                    .unwrap_or_else(read_timeout)
                    .unwrap();
                assert!(n > 0, "ACP v{version} fixture EOF waiting for {method}");
                serde_json::from_str(&line).unwrap()
            };
            if response["id"] == id {
                assert!(response["result"].is_object(), "fixture setup RPC failed");
                if id == "new" {
                    session = response["result"]["sessionId"].as_str().map(str::to_owned);
                }
                break;
            }
        }
    }
    let cell = gateway.lifecycle().session(&session.unwrap()).unwrap();
    tokio::time::timeout_at(deadline, async {
        while !cell.inner.live_ready.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("ACP v{version} fixture timed out waiting for live_ready"));
    let _ = fixture_cleanup.0.take();
    (home, gateway, cell, driver, client)
}

pub(super) struct V1DispatchLatch {
    used_tokens: u64,
    arrived: oneshot::Sender<Option<EventWriteToken>>,
    resume: oneshot::Receiver<()>,
}

pub(super) struct V1OutputBarrierProbe {
    selected: oneshot::Sender<Option<EventWriteToken>>,
    resume: oneshot::Receiver<()>,
    tracked: EventWriteToken,
    pending: oneshot::Sender<(bool, bool)>,
}

pub(super) struct V1OutputBarrierPending {
    tracked: EventWriteToken,
    pending: oneshot::Sender<(bool, bool)>,
}

pub(super) async fn pause_v1_output_barrier(
    inner: &SessionInner,
    packet: &DequeuedEvent,
) -> Option<V1OutputBarrierPending> {
    let probe = inner.v1_output_barrier_probe.lock().unwrap().take()?;
    let _ = probe.selected.send(packet.token);
    let _ = probe.resume.await;
    Some(V1OutputBarrierPending {
        tracked: probe.tracked,
        pending: probe.pending,
    })
}

impl V1OutputBarrierPending {
    pub(super) fn pending(self, rx: &SessionEventReceiver, packet: &DequeuedEvent) {
        let _ = self.pending.send((
            rx.processing_source(Some(self.tracked)).is_some(),
            rx.processing_source(packet.token).is_some(),
        ));
    }
}

#[tokio::test]
async fn v1_background_wake_confirms_output_while_client_reserves_foreground() {
    let call = protocol::ToolCall {
        id: "wake-todo".into(),
        name: "todo_write".into(),
        arguments:
            r#"{"todos":[{"id":"1","content":"Record the completed task","status":"completed"}]}"#
                .into(),
    };
    let mut first = protocol::ConversationResponse::assistant("", vec![call]);
    first.stop_reason = Some(protocol::StopReason::ToolCalls);
    let next_started = Arc::new(Notify::new());
    let next_release = Arc::new(Notify::new());
    let (sampler, _) = sampler::scripted_handle(vec![
        sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response: first,
        }]),
        sampler::ScriptedResponse::Gated {
            started: next_started.clone(),
            release: next_release.clone(),
            events: vec![sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant("done", vec![]),
            }],
        },
    ]);
    let (_home, gateway, cell, driver, _client) = fixture_for_sampler(1, sampler).await;
    let _driver_cleanup = AbortTaskOnDrop(Some(driver.abort_handle()));
    // This is the window before client normalization installs its event holder.
    let foreground = cell.try_begin().unwrap();
    let tasks = cell.handle().tasks().unwrap();
    // Use the live session's registration path, so a terminal receipt can
    // actually be delivered to the foreground reservation's owner.
    let task_id = tasks.register_reserved(
        tasks.reserve_capacity().unwrap(),
        "echo wake".into(),
        0,
        Default::default(),
        None,
    );
    tasks.append_log_chunk(&task_id, b"wake");
    tasks
        .commit_terminal(
            &task_id,
            tools::TerminationReason::Exited(0),
            false,
            false,
            None,
        )
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), next_started.notified())
        .await
        .expect("wake tool output should permit another sample during client reservation");
    let delivery = tasks.record_snapshot(&task_id).unwrap().delivery.unwrap();
    assert_eq!(delivery.owner_session_id, tasks.owner_session_id());
    assert_eq!(delivery.task_id, task_id);
    next_release.notify_one();
    drop(foreground);
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn v1_shell_sampling_waits_for_returned_prefix_write() {
    tokio::time::timeout(
        Duration::from_secs(20),
        v1_shell_sampling_barrier_scenario(),
    )
    .await
    .expect("output barrier scenario deadline");
}

async fn v1_shell_sampling_barrier_scenario() {
    use tokio::io::AsyncBufReadExt;

    let first_started = Arc::new(Notify::new());
    let release_first = Arc::new(Notify::new());
    let second_started = Arc::new(Notify::new());
    let release_second = Arc::new(Notify::new());
    let call = protocol::ToolCall {
        id: "barrier-todo".into(),
        name: "todo_write".into(),
        arguments: r#"{"todos":[{"id":"1","content":"barrier","status":"pending"}]}"#.into(),
    };
    let mut first = protocol::ConversationResponse::assistant("", vec![call]);
    first.stop_reason = Some(protocol::StopReason::ToolCalls);
    let mut second = protocol::ConversationResponse::assistant("done", vec![]);
    second.stop_reason = Some(protocol::StopReason::Stop);
    let (sampler, _sampling) = sampler::scripted_handle(vec![
        sampler::ScriptedResponse::Gated {
            started: first_started.clone(),
            release: release_first.clone(),
            events: vec![sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: first,
            }],
        },
        sampler::ScriptedResponse::Gated {
            started: second_started.clone(),
            release: release_second.clone(),
            events: vec![sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: second,
            }],
        },
    ]);
    let writer_observation = Arc::new(V1WriterObservation::default());
    let (_home, gateway, cell, driver, mut client) =
        fixture_for_sampler_capacity_and_id_with_writer(
            1,
            sampler.clone(),
            1024,
            None,
            Some(writer_observation.clone()),
            false,
        )
        .await;
    let _driver_cleanup = AbortTaskOnDrop(Some(driver.abort_handle()));
    writer_observation.enabled.store(true, Ordering::SeqCst);
    let id = cell.native_id();
    let sender = cell.handle().frozen_event_sender_for_test().unwrap();
    let mut hold = EventHold::take(&cell.inner).unwrap();
    let description = "held-prefix-".repeat(1024);
    let command =
        shell::slash_commands::AvailableCommand::from_fields(("held-prefix", &description, None));
    assert!(sender
        .send(SessionEvent::CommandsChanged {
            commands: vec![command]
        })
        .is_ok());
    let packet = tokio::time::timeout(Duration::from_secs(3), recv_event(&mut hold))
        .await
        .unwrap()
        .unwrap();
    let prefix_token = packet.token.unwrap();
    let workspace = packet.workspace.clone();
    protocol::with_content_workspace(workspace, admit_root_envelope(&cell.inner, packet))
        .await
        .unwrap();
    let tickets = packet.writes.clone();
    assert_eq!(
        tickets.len(),
        1,
        "the held prefix must own one real write ticket"
    );
    writer_observation.pending.notified().await;
    assert!(writer_observation.pending_accepted.load(Ordering::SeqCst) > 0);
    assert!(gateway.control().ticket_flush(tickets[0]).is_none());

    // The current-thread runtime cannot poll the writer between this hook and
    // the immediately following synchronous submit to the sampler channel.
    let submissions = Arc::new(Mutex::new(Vec::new()));
    let observed_submissions = submissions.clone();
    let control = gateway.control();
    let ticket = tickets[0];
    sampler.test_observe_turn_submit(Arc::new(move || {
        observed_submissions
            .lock()
            .unwrap()
            .push(control.ticket_flush(ticket).is_some());
    }));

    let (selected, at_barrier) = oneshot::channel();
    let (release_barrier, resume) = oneshot::channel();
    let (pending, at_pending) = oneshot::channel();
    *cell.inner.v1_output_barrier_probe.lock().unwrap() = Some(V1OutputBarrierProbe {
        selected,
        resume,
        tracked: prefix_token,
        pending,
    });
    let prepared = cell.prepare_follow_up("barrier regression").await.unwrap();
    let (accepted, _completion) = cell
        .handle()
        .prompt_client(
            "barrier-prompt".into(),
            prepared.text,
            prepared.client_submission,
        )
        .unwrap();
    accepted.await.unwrap().unwrap();
    tokio::time::timeout(Duration::from_secs(3), first_started.notified())
        .await
        .unwrap();
    release_first.notify_one();
    let barrier_token = v1_sender_signal(at_barrier, "real Shell output barrier selection")
        .await
        .unwrap();
    assert_ne!(prefix_token, barrier_token);
    drop(hold);
    assert!(cell.inner.v1_active.lock().pending_handoffs > 0);
    assert!(release_barrier.send(()).is_ok());
    assert_eq!(
        v1_sender_signal(at_pending, "barrier pending handoff").await,
        (true, true)
    );

    assert!(tickets
        .iter()
        .all(|ticket| gateway.control().ticket_flush(*ticket).is_none()));
    assert_eq!(*submissions.lock().unwrap(), [false]);

    let (observed, retired) = oneshot::channel();
    *cell.inner.v1_sender_probe.lock().unwrap() = Some(V1SenderProbe::EndMarker {
        marker: "barrier-prefix-end",
        held: prefix_token,
        later: barrier_token,
        observed,
    });
    let (marker_arrived, marker_observation) = oneshot::channel();
    cell.inner.v1_detach_probes.lock().unwrap().dispatch = Some(V1DetachDispatchProbe {
        marker: "barrier-prefix-end",
        tracked: vec![prefix_token, barrier_token],
        probe: V1DetachProbe {
            stage: "current-generation marker dispatch",
            arrived: marker_arrived,
            resume: None,
        },
    });
    // The original prefix sender was frozen before the prompt started. Its
    // source is stale after PromptStarted is replayed into the root cursor.
    let marker_sender = cell.handle().frozen_event_sender_for_test().unwrap();
    let reader_id = id.clone();
    v1_detach_marker(&marker_sender, "barrier-prefix-end");
    let reader = async move {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let mut prefix_seen = false;
        loop {
            let mut line = String::new();
            let read = match tokio::time::timeout_at(deadline, client.read_line(&mut line)).await {
                Ok(Ok(n)) => n,
                Ok(Err(_)) => panic!("barrier wire read failed"),
                Err(_) if prefix_seen => panic!("barrier marker deadline after prefix"),
                Err(_) => panic!("barrier prefix deadline"),
            };
            assert!(read > 0, "barrier wire closed");
            let frame: Value = serde_json::from_str(&line).unwrap();
            if frame["method"] != "session/update" || frame["params"]["sessionId"] != reader_id {
                continue;
            }
            let update = &frame["params"]["update"];
            if update["sessionUpdate"] != "available_commands_update" {
                continue;
            }
            let command = &update["availableCommands"][0];
            if command["name"] == "held-prefix" {
                assert!(
                    command["description"].as_str() == Some(description.as_str()),
                    "barrier prefix mismatch"
                );
                prefix_seen = true;
            }
            if command["name"] == "barrier-prefix-end" {
                return (prefix_seen, client);
            }
        }
    };
    tokio::pin!(reader);
    let mut completed_reader = tokio::select! {
        result = reader.as_mut() => Some(result),
        started = tokio::time::timeout(Duration::from_secs(3), second_started.notified()) => {
            started.expect("real Shell barrier must permit the next sample after the prefix write");
            None
        }
    };
    if completed_reader.is_some() {
        tokio::time::timeout(Duration::from_secs(3), second_started.notified())
            .await
            .expect("real Shell barrier must permit the next sample after the prefix write");
    }
    assert!(tickets
        .iter()
        .all(|ticket| gateway.control().ticket_flush(*ticket).is_some()));
    assert_eq!(
        *submissions.lock().unwrap(),
        [false, true],
        "the second submit must observe the original physical write receipt"
    );
    let marker = v1_detach_observed(marker_observation, "current-generation marker dispatch").await;
    assert!(
        marker.ready && marker.source_matches_current && marker.retained == [false, false],
        "marker must use the current source after both original tokens retire"
    );
    assert!(
        marker
            .token
            .is_some_and(|token| token != prefix_token && token != barrier_token),
        "marker must own its original distinct token"
    );
    assert_eq!(
        v1_sender_signal(retired, "barrier source retirement").await,
        (false, false)
    );
    let (prefix_seen, _client) = match completed_reader.take() {
        Some(result) => result,
        None => reader.await,
    };
    assert!(prefix_seen, "the held prefix must reach the physical wire");
    release_second.notify_one();
    drop(marker_sender);
    drop(sender);
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(3), gateway.lifecycle().close(&id)).await,
        Ok(Ok(_))
    ));
    driver.abort();
}

pub(super) fn pause_before_v1_dispatch(
    inner: &SessionInner,
    packet: &DequeuedEvent,
) -> Option<oneshot::Receiver<()>> {
    let SessionEvent::Usage { used_tokens, .. } = &packet.event else {
        return None;
    };
    let latch = inner
        .v1_dispatch_latch
        .lock()
        .expect("v1 dispatch latch")
        .take_if(|latch| latch.used_tokens == *used_tokens)?;
    let _ = latch.arrived.send(packet.token);
    Some(latch.resume)
}

async fn v1_handoff_usage_until_marker(
    sender: &shell::SessionEventSender,
    client: &mut tokio::io::BufReader<tokio::io::DuplexStream>,
    session_id: &str,
    marker: &str,
) -> Vec<(u64, u64)> {
    use tokio::io::AsyncBufReadExt;

    let command =
        shell::slash_commands::AvailableCommand::from_fields((marker, "Checkpoint", None));
    assert!(
        sender
            .send(SessionEvent::CommandsChanged {
                commands: vec![command]
            })
            .is_ok(),
        "handoff wire marker enqueue failed"
    );
    tokio::time::timeout(Duration::from_secs(3), async {
        let mut pairs = Vec::new();
        loop {
            let mut line = String::new();
            assert!(
                matches!(client.read_line(&mut line).await, Ok(n) if n > 0),
                "handoff wire closed before marker"
            );
            let frame: Value =
                serde_json::from_str(&line).unwrap_or_else(|_| panic!("handoff wire framing"));
            if frame["method"] != "session/update" || frame["params"]["sessionId"] != session_id {
                continue;
            }
            let update = &frame["params"]["update"];
            if update["sessionUpdate"] == "available_commands_update"
                && update["availableCommands"][0]["name"] == marker
            {
                return pairs;
            }
            if update["sessionUpdate"] == "usage_update" {
                pairs.push((
                    update["used"].as_u64().expect("handoff numeric usage"),
                    update["size"].as_u64().expect("handoff numeric window"),
                ));
            }
        }
    })
    .await
    .expect("handoff wire marker deadline")
}

fn pause_v1_usage(
    cell: &SessionCell,
    used_tokens: u64,
) -> (
    oneshot::Sender<()>,
    oneshot::Receiver<Option<EventWriteToken>>,
) {
    let (arrived, at_dispatch) = oneshot::channel();
    let (release, resume) = oneshot::channel();
    let old = cell
        .inner
        .v1_dispatch_latch
        .lock()
        .unwrap()
        .replace(V1DispatchLatch {
            used_tokens,
            arrived,
            resume,
        });
    assert!(old.is_none(), "overlapping v1 dispatch latch");
    (release, at_dispatch)
}

#[tokio::test]
async fn v1_returned_head_and_unread_prefix_precede_selected_packet_and_tail() {
    let (_home, gateway, cell, driver, mut client) = fixture_for(1).await;
    let id = cell.native_id();
    let sender = cell.handle().frozen_event_sender_for_test().unwrap();
    assert!(sender
        .send(SessionEvent::ModelWindows {
            context_window: 100,
            context_window_known: true,
            max_completion_tokens: 32,
        })
        .is_ok());
    assert!(sender
        .send(shell::CacheUsageSnapshot::default().event(40))
        .is_ok());
    let baseline =
        v1_handoff_usage_until_marker(&sender, &mut client, &id, "nested-handoff-start").await;
    assert_eq!(baseline.last(), Some(&(40, 100)));

    let mut first = EventHold::take(&cell.inner).unwrap();
    assert!(sender
        .send(shell::CacheUsageSnapshot::default().event(41))
        .is_ok());
    let head = tokio::time::timeout(Duration::from_secs(3), recv_event(&mut first))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        head.event,
        SessionEvent::Usage {
            used_tokens: 41,
            ..
        }
    ));
    let head_token = head.token.unwrap();

    let mut tracked = vec![head_token];
    for used_tokens in [42, 52, 53] {
        let (release, at_dispatch) = pause_v1_usage(&cell, used_tokens);
        assert!(sender
            .send(shell::CacheUsageSnapshot::default().event(used_tokens))
            .is_ok());
        let token = v1_sender_signal(at_dispatch, "first return FIFO packet")
            .await
            .unwrap();
        tracked.push(token);
        assert!(release.send(()).is_ok());
    }
    let (release_later, at_later) = pause_v1_usage(&cell, 54);
    assert!(sender
        .send(shell::CacheUsageSnapshot::default().event(54))
        .is_ok());
    let later = v1_sender_signal(at_later, "first return selected packet")
        .await
        .unwrap();
    tracked.push(later);
    for (index, token) in tracked.iter().enumerate() {
        assert!(!tracked[..index].contains(token));
    }
    assert_eq!(first.rx.as_ref().unwrap().len(), 3);
    drop(first);

    // Registration may proceed while the prior hold's prefix is pending.
    let mut second = EventHold::take(&cell.inner).unwrap();
    let (release_selected, at_selected) = pause_v1_usage(&cell, 52);
    assert!(release_later.send(()).is_ok());
    let original_selected = v1_sender_signal(at_selected, "second return selected packet")
        .await
        .unwrap();
    assert_eq!(original_selected, tracked[2]);
    let head = tokio::time::timeout(Duration::from_secs(3), recv_event(&mut second))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(head.token, Some(head_token));
    assert!(matches!(
        head.event,
        SessionEvent::Usage {
            used_tokens: 41,
            ..
        }
    ));
    assert_eq!(second.rx.as_ref().unwrap().len(), 1);
    drop(second);

    let (arrived, retired) = oneshot::channel();
    cell.inner.v1_detach_probes.lock().unwrap().dispatch = Some(V1DetachDispatchProbe {
        marker: "nested-handoff-end",
        tracked,
        probe: V1DetachProbe {
            stage: "nested handoff retirement",
            arrived,
            resume: None,
        },
    });
    assert!(release_selected.send(()).is_ok());
    let pairs =
        v1_handoff_usage_until_marker(&sender, &mut client, &id, "nested-handoff-end").await;
    let end = v1_detach_observed(retired, "nested handoff retirement").await;
    assert!(end.ready && end.retained == [false; 5]);
    assert_eq!(
        pairs,
        [(41, 100), (42, 100), (52, 100), (53, 100), (54, 100)]
    );

    drop(sender);
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(3), gateway.lifecycle().close(&id)).await,
        Ok(Ok(_))
    ));
    driver.abort();
}

#[tokio::test]
async fn v1_returned_window_precedes_later_idle_usage() {
    let (_home, gateway, cell, driver, mut client) = fixture_for(1).await;
    let id = cell.native_id();
    let sender = cell
        .handle()
        .frozen_event_sender_for_test()
        .expect("handoff shell producer");
    let window = |context_window| SessionEvent::ModelWindows {
        context_window,
        context_window_known: true,
        max_completion_tokens: 32,
    };
    assert!(
        sender.send(window(100)).is_ok(),
        "handoff baseline window enqueue"
    );
    assert!(
        sender
            .send(shell::CacheUsageSnapshot::default().event(40))
            .is_ok(),
        "handoff baseline usage enqueue"
    );
    let baseline = v1_handoff_usage_until_marker(&sender, &mut client, &id, "handoff-start").await;
    assert!(
        baseline.last() == Some(&(40, 100)),
        "handoff baseline missing"
    );

    let mut hold =
        EventHold::take(&cell.inner).unwrap_or_else(|_| panic!("handoff active consumer"));
    assert!(
        sender.send(window(200)).is_ok(),
        "handoff held window enqueue"
    );
    let held = tokio::time::timeout(Duration::from_secs(3), recv_event(&mut hold))
        .await
        .expect("handoff held window deadline")
        .expect("handoff active receiver closed");
    assert!(
        matches!(
            held.event,
            SessionEvent::ModelWindows {
                context_window: 200,
                ..
            }
        ) && !held.admitted
            && held.writes.is_empty(),
        "handoff expected unadmitted window"
    );
    let held_token = held.token.expect("handoff held source token");

    let (arrived, at_dispatch) = oneshot::channel();
    let (release, resume) = oneshot::channel();
    *cell
        .inner
        .v1_dispatch_latch
        .lock()
        .expect("v1 dispatch latch") = Some(V1DispatchLatch {
        used_tokens: 51,
        arrived,
        resume,
    });
    assert!(
        sender
            .send(shell::CacheUsageSnapshot::default().event(51))
            .is_ok(),
        "handoff later usage enqueue"
    );
    let usage_token = tokio::time::timeout(Duration::from_secs(3), at_dispatch)
        .await
        .expect("handoff later usage dispatch deadline")
        .expect("handoff pump closed before dispatch")
        .expect("handoff later source token");
    assert!(held_token != usage_token, "handoff distinct source tokens");

    // Drop synchronously queues the original packet while the pump owns the
    // later packet and remains the live receiver of the handoff command.
    drop(hold);
    assert!(release.send(()).is_ok(), "handoff pump closed at dispatch");
    let (observed, retained) = oneshot::channel();
    *cell.inner.v1_sender_probe.lock().expect("v1 sender probe") = Some(V1SenderProbe::EndMarker {
        marker: "handoff-end",
        held: held_token,
        later: usage_token,
        observed,
    });
    let pairs = v1_handoff_usage_until_marker(&sender, &mut client, &id, "handoff-end").await;
    assert_eq!(
        v1_sender_signal(retained, "window and usage retirement").await,
        (false, false),
    );
    drop(sender);
    assert!(
        matches!(
            tokio::time::timeout(Duration::from_secs(3), gateway.lifecycle().close(&id)).await,
            Ok(Ok(_))
        ),
        "handoff fixture close"
    );
    driver.abort();
    assert!(
        !pairs.contains(&(51, 100)),
        "later usage overtook returned window"
    );
    assert!(
        pairs.as_slice() == [(51, 200)],
        "handoff usage prefix mismatch"
    );
}

#[tokio::test]
async fn v1_returned_route_window_keeps_origin_across_new_holder() {
    let (_home, gateway, cell, driver, mut client) =
        tokio::time::timeout(Duration::from_secs(10), fixture_for(1))
            .await
            .expect("fixture deadline");
    let id = cell.native_id();
    let outcome = tokio::time::timeout(
        Duration::from_secs(20),
        std::panic::AssertUnwindSafe(async {
            let sender = cell.handle().frozen_event_sender_for_test().unwrap();
            let window = || SessionEvent::ModelWindows {
                context_window: 100,
                context_window_known: true,
                max_completion_tokens: 32,
            };
            sender.send(window()).unwrap();
            sender
                .send(shell::CacheUsageSnapshot::default().event(40))
                .unwrap();
            let baseline =
                v1_handoff_usage_until_marker(&sender, &mut client, &id, "route-handoff-start")
                    .await;
            assert_eq!(baseline.last(), Some(&(40, 100)));

            let mut first = EventHold::take(&cell.inner).unwrap();
            sender.send(window()).unwrap();
            let held = tokio::time::timeout(Duration::from_secs(3), recv_event(&mut first))
                .await
                .unwrap()
                .unwrap();
            // Inject at the ACP packet boundary: shell's private route send is covered
            // separately; this checks the identity and origin survive real handoff.
            held.set_usage_origin(Some(shell::session::RouteUsageOrigin::Window));
            let window_token = held.token.unwrap();
            let (release, dispatched) = pause_v1_usage(&cell, 51);
            sender
                .send(shell::CacheUsageSnapshot::default().event(51))
                .unwrap();
            let usage_token = v1_sender_signal(dispatched, "route handoff later usage")
                .await
                .unwrap();
            drop(first);
            let mut second = EventHold::take(&cell.inner).unwrap();
            assert!(release.send(()).is_ok());
            let returned = tokio::time::timeout(Duration::from_secs(3), recv_event(&mut second))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(returned.token, Some(window_token));
            assert_eq!(
                returned.usage_origin(),
                Some(shell::session::RouteUsageOrigin::Window)
            );
            drop(second);
            let (observed, retained) = oneshot::channel();
            *cell.inner.v1_sender_probe.lock().unwrap() = Some(V1SenderProbe::EndMarker {
                marker: "route-handoff-end",
                held: window_token,
                later: usage_token,
                observed,
            });
            let pairs =
                v1_handoff_usage_until_marker(&sender, &mut client, &id, "route-handoff-end").await;
            assert_eq!(
                v1_sender_signal(retained, "route handoff retirement").await,
                (false, false)
            );
            assert_eq!(
                pairs,
                [(51, 100)],
                "route handoff must not replay old usage"
            );
            drop(sender);
        })
        .catch_unwind(),
    )
    .await;
    route_test_cleanup(&gateway, &cell, driver, outcome).await;
}

#[tokio::test]
async fn v1_rejected_route_usage_returns_before_later_ordinary_usage() {
    let (_home, gateway, cell, driver, mut client) =
        tokio::time::timeout(Duration::from_secs(10), fixture_for(1))
            .await
            .expect("fixture deadline");
    let id = cell.native_id();
    let outcome = tokio::time::timeout(
        Duration::from_secs(20),
        std::panic::AssertUnwindSafe(async {
            let sender = cell.handle().frozen_event_sender_for_test().unwrap();
            sender
                .send(SessionEvent::ModelWindows {
                    context_window: 100,
                    context_window_known: true,
                    max_completion_tokens: 32,
                })
                .unwrap();
            sender
                .send(shell::CacheUsageSnapshot::default().event(40))
                .unwrap();
            let baseline =
                v1_handoff_usage_until_marker(&sender, &mut client, &id, "retry-handoff-start")
                    .await;
            assert_eq!(baseline.last(), Some(&(40, 100)));

            let mut first = EventHold::take(&cell.inner).unwrap();
            sender
                .send(shell::CacheUsageSnapshot::default().event(51))
                .unwrap();
            let held = tokio::time::timeout(Duration::from_secs(3), recv_event(&mut first))
                .await
                .unwrap()
                .unwrap();
            held.set_usage_origin(Some(shell::session::RouteUsageOrigin::Usage {
                context_window: 100,
            }));
            let held_token = held.token.unwrap();
            let reserved = RouteTestReservations::saturate(gateway.outbox());
            assert!(admit_actual_root(&cell, held).await.is_err());
            assert!(held.root_updates.is_some());
            assert!(held.writes.is_empty());

            let (release, at_dispatch) = pause_v1_usage(&cell, 52);
            sender
                .send(shell::CacheUsageSnapshot::default().event(52))
                .unwrap();
            let later_token = v1_sender_signal(at_dispatch, "retry handoff later usage")
                .await
                .unwrap();
            drop(first);
            let mut second = EventHold::take(&cell.inner).unwrap();
            drop(reserved);
            assert!(release.send(()).is_ok());
            let returned = tokio::time::timeout(Duration::from_secs(3), recv_event(&mut second))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(returned.token, Some(held_token));
            assert_eq!(
                returned.usage_origin(),
                Some(shell::session::RouteUsageOrigin::Usage {
                    context_window: 100
                })
            );
            admit_actual_root(&cell, returned).await.unwrap();
            assert_eq!(returned.writes.len(), 1);
            drop(second);
            let (observed, retained) = oneshot::channel();
            *cell.inner.v1_sender_probe.lock().unwrap() = Some(V1SenderProbe::EndMarker {
                marker: "retry-handoff-end",
                held: held_token,
                later: later_token,
                observed,
            });
            let pairs =
                v1_handoff_usage_until_marker(&sender, &mut client, &id, "retry-handoff-end").await;
            assert_eq!(
                v1_sender_signal(retained, "retry handoff retirement").await,
                (false, false)
            );
            assert_eq!(
                pairs,
                [(51, 100), (52, 100)],
                "ordinary usage overtook retry"
            );
            drop(sender);
        })
        .catch_unwind(),
    )
    .await;
    route_test_cleanup(&gateway, &cell, driver, outcome).await;
}

#[tokio::test]
async fn written_foreground_stays_owned_until_deferred_operation_finishes() {
    let (_home, gateway, cell, driver, _client) = fixture().await;
    let share = cell.share_foreground().unwrap();
    share.started.store(true, Ordering::SeqCst);
    let ticket = gateway.peer().notify("session/update", serde_json::json!({"sessionId":cell.native_id(),"update":{"sessionUpdate":"state_update","state":"idle"}})).unwrap();
    share.submitted(&[ticket]);
    gateway.outbox().written(ticket).await.unwrap();
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert!(
        cell.is_busy(),
        "Written cannot end a still-running deferred operation"
    );
    assert!(cell.share_foreground().is_err());
    share.finish();
    assert!(
        !cell.is_busy(),
        "the successful barrier and operation completion settle synchronously"
    );
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn dropping_submitted_operation_keeps_actual_turn_owner_until_close() {
    let (_home, gateway, cell, driver, _client) = fixture().await;
    let share = cell.share_foreground().unwrap();
    let prepared = cell.prepare_follow_up("hello").await.unwrap();
    let (accepted, _) = cell
        .handle()
        .prompt_client(
            "future-drop".into(),
            prepared.text,
            prepared.client_submission,
        )
        .unwrap();
    let handle = cell.handle().clone();
    share.hold_lease(TurnLease::hold(
        cell.inner.owner.clone(),
        "future-drop",
        1,
        move || {
            handle.send(SessionCommand::ReleaseTurn {
                prompt_id: "future-drop".into(),
            });
        },
    ));
    let (started, ready) = oneshot::channel();
    let operation = tokio::spawn(async move {
        let _share = share;
        accepted.await.unwrap().unwrap();
        let _ = started.send(());
        std::future::pending::<()>().await;
    });
    ready.await.unwrap();
    operation.abort();
    assert!(operation.await.unwrap_err().is_cancelled());
    assert!(
        cell.is_busy(),
        "future Drop is not a terminal response receipt"
    );
    assert!(cell.share_foreground().is_err());
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    assert!(
        !cell.is_busy(),
        "confirmed actor close can settle the retained real owner"
    );
    driver.abort();
}

#[tokio::test]
async fn admission_settles_exact_written_owner_before_watcher_runs() {
    let (_home, gateway, cell, driver, _client) = fixture().await;
    let ticket = gateway.peer().notify("session/update", serde_json::json!({"sessionId":cell.native_id(),"update":{"sessionUpdate":"state_update","state":"idle"}})).unwrap();
    gateway.outbox().written(ticket).await.unwrap();
    let share = cell.share_foreground().unwrap();
    share.started.store(true, Ordering::SeqCst);
    let rpc = share.rpc;
    drop(share);
    assert!(
        cell.is_busy(),
        "operation end without its terminal ticket stays pending"
    );
    gateway.lifecycle().submit_receipt(rpc, vec![ticket]);
    // No await: the physical receipt exists, but the weak watcher cannot run.
    let next = cell
        .share_foreground()
        .expect("exact Written admission must settle synchronously");
    drop(next);
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[path = "session_setup_receipt_tests.rs"]
mod setup_tests;

#[tokio::test]
async fn task3b_public_skip_survives_actual_notify_rejection() {
    for version in [1, 2] {
        let (_home, gateway, cell, driver, _client) = fixture_for(version).await;
        let mut reserved = Vec::new();
        while let Ok(ticket) = gateway
            .outbox()
            .enqueue(crate::OutboundAction::notification(
                "session/update",
                serde_json::json!({"update":{"sessionUpdate":"agent_message_chunk"}}),
            ))
        {
            reserved.push(ticket);
        }
        cell.inner.skip_agent_journal.store(true, Ordering::SeqCst);
        let send = || {
            if version == 1 {
                cell.emit(&v1::SessionId::new(cell.native_id()), serde_json::from_value(serde_json::json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"SKIP_RETRY"}})).unwrap())
            } else {
                emit_v2(&cell.inner, &cell.native_id(), serde_json::from_value(serde_json::json!({"sessionUpdate":"agent_message","messageId":"skip-retry","content":[]})).unwrap())
            }
        };
        assert!(send().is_err(), "real data outbox is full");
        assert!(
            cell.inner.skip_agent_journal.load(Ordering::SeqCst),
            "rejected notify consumed journal skip"
        );
        for ticket in reserved {
            gateway.outbox().release_unsent(ticket);
        }
        let ticket = send().unwrap().unwrap();
        gateway.outbox().written(ticket).await.unwrap();
        assert!(!cell.inner.skip_agent_journal.load(Ordering::SeqCst));
        assert!(flush_pending_journal(&cell.inner));
        let (rows, _hold) = chat::ProjectionJournal::snapshot_reserved(
            &cell.handle().session_path(),
            &cell.inner.links.content_budget,
        )
        .unwrap();
        assert!(!rows
            .iter()
            .any(|row| row.payload.to_string().contains("SKIP_RETRY")
                || row.payload.to_string().contains("skip-retry")));
        gateway.lifecycle().close(&cell.native_id()).await.unwrap();
        driver.abort();
    }
}

#[tokio::test]
async fn task3b_public_prepare_budget_and_rejected_notify_reclaim_hold() {
    for version in [1, 2] {
        let (_home, gateway, cell, driver, _client) = fixture_for(version).await;
        let send = || {
            if version == 1 {
                cell.emit(&v1::SessionId::new(cell.native_id()), serde_json::from_value(serde_json::json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"PREPARED_BUDGET"}})).unwrap())
            } else {
                emit_v2(&cell.inner, &cell.native_id(), serde_json::from_value(serde_json::json!({"sessionUpdate":"agent_message","messageId":"prepared-budget","content":[{"type":"text","text":"PREPARED_BUDGET"}]})).unwrap())
            }
        };
        let budget = Arc::clone(&cell.inner.links.content_budget);
        // Borrow the real existing scanner without preparing or warming any
        // candidate row. Its capacity and reservation survive rejected rows.
        let scanner = chat::ProjectionJournal::open(&cell.handle().session_path())
            .unwrap()
            .prepare_append_workspace(&budget)
            .unwrap();
        let initial_scanner = scanner.lock().unwrap().reserved_bytes();
        let initial_capacity = scanner.lock().unwrap().line_capacity();
        let snapshot = budget.snapshot();
        let pressure = budget
            .try_reserve(1, snapshot.max_bytes - snapshot.bytes - 128)
            .unwrap();
        let queued = gateway.outbox().queued_bytes();
        assert!(send().is_err(), "row reservation must reject before notify");
        assert_eq!(gateway.outbox().queued_bytes(), queued);
        drop(pressure);
        let before = budget.snapshot().bytes;
        let mut reserved = Vec::new();
        while let Ok(ticket) = gateway
            .outbox()
            .enqueue(crate::OutboundAction::notification(
                "session/update",
                serde_json::json!({"update":{"sessionUpdate":"agent_message_chunk"}}),
            ))
        {
            reserved.push(ticket);
        }
        assert!(
            send().is_err(),
            "actual notify admission rejects full outbox"
        );
        let scanner_growth = scanner.lock().unwrap().reserved_bytes() - initial_scanner;
        assert!(
            scanner.lock().unwrap().line_capacity() > initial_capacity,
            "first rejected candidate still leaves its actual raw scanner allocation"
        );
        assert_eq!(
            budget.snapshot().bytes,
            before + scanner_growth,
            "only the independently observed actual scanner survives rejection; row/encoding guards drop"
        );
        let retained = budget.snapshot().bytes;
        for _ in 0..100 {
            assert!(send().is_err());
            assert_eq!(
                budget.snapshot().bytes,
                retained,
                "repeated rejection must not accumulate phantom reservations"
            );
        }
        let smaller = if version == 1 {
            cell.emit(&v1::SessionId::new(cell.native_id()), serde_json::from_value(serde_json::json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"x"}})).unwrap())
        } else {
            emit_v2(&cell.inner, &cell.native_id(), serde_json::from_value(serde_json::json!({"sessionUpdate":"agent_message","messageId":"prepared-budget","content":[{"type":"text","text":"x"}]})).unwrap())
        };
        assert!(smaller.is_err());
        assert_eq!(
            budget.snapshot().bytes,
            retained,
            "smaller rejected row reuses the same capacity"
        );
        for ticket in reserved {
            gateway.outbox().release_unsent(ticket);
        }
        let ticket = send().unwrap().unwrap();
        assert!(
            budget.snapshot().bytes > before,
            "admitted row retains independent hold"
        );
        gateway.outbox().written(ticket).await.unwrap();
        assert!(flush_pending_journal(&cell.inner));
        gateway.lifecycle().close(&cell.native_id()).await.unwrap();
        let handle = Arc::clone(&cell.inner.handle);
        let previews = handle.queued_previews();
        assert!(previews.is_empty());
        let before_drop = budget.snapshot();
        drop(cell);
        assert_eq!(
            budget.snapshot(),
            before_drop,
            "external handle and preview reader retain the actual closed cache"
        );
        drop(handle);
        assert_eq!(
            budget.snapshot(),
            before_drop,
            "external preview reader still owns its actual cache allocation"
        );
        drop(previews);
        assert_eq!(
            budget.snapshot(),
            before_drop,
            "the shared immutable empty preview has no per-session allocation to refund"
        );
        assert_eq!(
            budget.snapshot().bytes,
            scanner.lock().unwrap().reserved_bytes() + WRITER_IDLE_BYTES,
            "after dropping cache readers only the scanner and live writer remain"
        );
        drop(scanner);
        assert_eq!(
            budget.snapshot().bytes,
            WRITER_IDLE_BYTES,
            "last actual scanner owner releases its buffer"
        );
        driver.abort();
    }
}

#[tokio::test]
async fn root_neutral_partial_append_resumes_exact_suffix() {
    let (_home, gateway, cell, driver, _client) = fixture_for(1).await;
    let path = cell.inner.handle.session_path();
    let source = protocol::DisplaySource {
        owner: crate::factory::execution_owner(cell.native_id()),
        history_epoch: 0,
    };
    prepare_root_event(
        &cell.inner,
        &SessionEvent::CompactionStarted {
            id: "recovery".into(),
            source,
            epoch: 0,
        },
    )
    .unwrap();
    for text in ["first retained summary", "second retained summary"] {
        prepare_root_event(
            &cell.inner,
            &SessionEvent::CompactionSummary {
                id: "recovery".into(),
                text: text.repeat(1024),
                op: shell::CompactionSummaryOp::Append,
                epoch: 0,
            },
        )
        .unwrap();
    }
    let end = SessionEvent::CompactionFinished {
        id: "recovery".into(),
        status: shell::CompactionTerminal::Completed,
        error: None,
        epoch: 0,
    };
    crate::projection::fail_neutral_append_after(&path, 1);
    assert!(prepare_root_event(&cell.inner, &end).is_err());
    let journal = chat::ProjectionJournal::open(&path).unwrap();
    let first = journal.snapshot().await.unwrap();
    let first: Vec<_> = first
        .iter()
        .filter(|row| row.payload.get("neutralCompaction").is_some())
        .collect();
    assert_eq!(first.len(), 1, "the first real append must be committed");
    let id = first[0].id.clone();
    assert!(
        cell.inner
            .pending_neutral
            .lock()
            .unwrap()
            .contains_key("recovery"),
        "a failed append must retain the actual unwritten suffix"
    );
    assert!(
        cell.inner.links.content_budget.snapshot().bytes >= 40_000,
        "the retained suffix must still own its actual allocation"
    );
    prepare_root_event(&cell.inner, &end).unwrap();
    let rows = journal.snapshot().await.unwrap();
    let rows: Vec<_> = rows
        .iter()
        .filter(|row| row.payload.get("neutralCompaction").is_some())
        .collect();
    assert_eq!(rows.len(), 4);
    assert_eq!(
        rows[0].id, id,
        "the committed prefix must not be appended again"
    );
    assert_eq!(
        rows.iter()
            .map(|row| row.payload["neutralCompaction"]["op"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["start", "chunk", "chunk", "finish"]
    );
    assert_eq!(
        rows[1].payload["neutralCompaction"]["text"],
        "first retained summary".repeat(1024)
    );
    assert_eq!(
        rows[2].payload["neutralCompaction"]["text"],
        "second retained summary".repeat(1024)
    );
    assert!(cell.inner.pending_neutral.lock().unwrap().is_empty());
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn root_fallback_precommit_failure_keeps_pending_text() {
    let (_home, gateway, cell, driver, _client) = fixture_for(1).await;
    queue_notice_fallback(&cell.inner, &SessionEvent::ImagesOmitted).unwrap();
    let path = cell.inner.handle.session_path();
    crate::projection::fail_next_fallback_commits(&path, 1);
    let mut tickets = Vec::new();
    assert!(commit_pending_fallbacks(&cell.inner, &mut tickets)
        .await
        .is_err());
    assert_eq!(
        cell.inner.pending_fallback.lock().unwrap().len(),
        1,
        "precommit failure may not discard the pending history/wire responsibility"
    );
    commit_pending_fallbacks(&cell.inner, &mut tickets)
        .await
        .unwrap();
    assert_eq!(tickets.len(), 1);
    assert!(cell.inner.pending_fallback.lock().unwrap().is_empty());
    gateway.outbox().barrier(&tickets).await.unwrap();
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

fn fallback_history_count(path: &std::path::Path) -> usize {
    std::fs::read_to_string(path)
        .unwrap()
        .matches("Images omitted for this model.")
        .count()
}

#[tokio::test]
async fn root_fallback_real_short_append_recovers_original_native_request() {
    let (_home, gateway, cell, driver, _client) = fixture_for(1).await;
    queue_notice_fallback(&cell.inner, &SessionEvent::ImagesOmitted).unwrap();
    let path = cell.handle().session_path();
    let prefix = std::fs::read(&path).unwrap();
    chat::persist_fault::fail_short_append_for(path.clone());
    let mut tickets = Vec::new();
    assert!(commit_pending_fallbacks(&cell.inner, &mut tickets)
        .await
        .is_err());
    let partial = std::fs::read(&path).unwrap();
    assert_eq!(&partial[..prefix.len()], &prefix);
    assert_eq!(
        partial.len(),
        prefix.len() + 4,
        "the real native writer left four bytes"
    );
    assert!(tickets.is_empty());
    let stable_id = cell
        .inner
        .pending_fallback
        .lock()
        .unwrap()
        .front()
        .unwrap()
        .id
        .clone();
    assert!(matches!(
        chat::SessionWriteLease::acquire(&path),
        Err(chat::ChatError::WriterActive)
    ));
    commit_pending_fallbacks(&cell.inner, &mut tickets)
        .await
        .expect("recover the retained original IO request");
    assert_eq!(fallback_history_count(&path), 1);
    assert_eq!(tickets.len(), 1);
    assert!(cell.inner.pending_fallback.lock().unwrap().is_empty());
    assert!(!stable_id.is_empty());
    cell.handle()
        .push_item(protocol::ConversationItem::assistant(
            "ordinary after recovery",
            vec![],
        ))
        .await
        .unwrap();
    gateway.outbox().barrier(&tickets).await.unwrap();
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn root_fallback_wire_rejection_does_not_repeat_native_history() {
    let (_home, gateway, cell, driver, mut client) = fixture_for(1).await;
    queue_notice_fallback(&cell.inner, &SessionEvent::ImagesOmitted).unwrap();
    let mut reserved = Vec::new();
    while let Ok(ticket) = gateway
        .outbox()
        .enqueue(crate::OutboundAction::notification(
            "session/update",
            serde_json::json!({"update":{"sessionUpdate":"agent_message_chunk"}}),
        ))
    {
        reserved.push(ticket);
    }
    let mut tickets = Vec::new();
    assert!(commit_pending_fallbacks(&cell.inner, &mut tickets)
        .await
        .is_err());
    let path = cell.handle().session_path();
    assert_eq!(
        fallback_history_count(&path),
        1,
        "history committed before the wire rejection"
    );
    assert_eq!(
        cell.inner.pending_fallback.lock().unwrap().len(),
        1,
        "wire failure must preserve the stable message and history committed state"
    );
    let stable_id = cell
        .inner
        .pending_fallback
        .lock()
        .unwrap()
        .front()
        .unwrap()
        .id
        .clone();
    for _ in 0..4 {
        assert!(commit_pending_fallbacks(&cell.inner, &mut tickets)
            .await
            .is_err());
        assert_eq!(
            cell.inner
                .pending_fallback
                .lock()
                .unwrap()
                .front()
                .unwrap()
                .id,
            stable_id
        );
        assert_eq!(fallback_history_count(&path), 1);
    }
    for ticket in reserved {
        gateway.outbox().release_unsent(ticket);
    }
    commit_pending_fallbacks(&cell.inner, &mut tickets)
        .await
        .unwrap();
    assert_eq!(fallback_history_count(&path), 1, "only wire may be retried");
    assert_eq!(tickets.len(), 1);
    gateway.outbox().barrier(&tickets).await.unwrap();
    use tokio::io::AsyncBufReadExt;
    let mut line = String::new();
    client.read_line(&mut line).await.unwrap();
    let frame: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(frame["params"]["update"]["messageId"], stable_id);
    assert_eq!(
        frame["params"]["update"]["content"]["text"],
        "Images omitted for this model."
    );
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn root_fallback_dropped_pending_append_resumes_original_request() {
    let (_home, gateway, cell, driver, _client) = fixture_for(1).await;
    for _ in 0..2 {
        queue_notice_fallback(&cell.inner, &SessionEvent::ImagesOmitted).unwrap();
    }
    let mut tickets = Vec::new();
    let path = cell.handle().session_path();
    // Hold the first reply so a fast writer cannot start the second append in the same poll.
    let gate = chat::arm_writer_pause_for_test(&path, chat::WriterPause::NativeAppendResult);
    {
        let mut operation = Box::pin(commit_pending_fallbacks(&cell.inner, &mut tickets));
        assert!(
            futures::poll!(operation.as_mut()).is_pending(),
            "real native history request awaits its actor"
        );
    }
    gate.wait_entered().await;
    gate.release();
    assert_eq!(fallback_history_count(&path), 1);
    assert_eq!(
        cell.inner.pending_fallback.lock().unwrap().len(),
        2,
        "dropping the caller cannot drop the original pending request or its suffix"
    );
    commit_pending_fallbacks(&cell.inner, &mut tickets)
        .await
        .unwrap();
    assert_eq!(fallback_history_count(&path), 2);
    assert_eq!(tickets.len(), 2);
    gateway.outbox().barrier(&tickets).await.unwrap();
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn root_history_identity_keeps_actual_reader_owner_after_replacement() {
    let (_home, gateway, cell, driver, _client) = fixture_for(1).await;
    let budget = Arc::clone(&cell.inner.links.content_budget);
    let before = budget.snapshot();
    let source = protocol::DisplaySource {
        owner: crate::factory::execution_owner(cell.native_id()),
        history_epoch: 0,
    };
    let first = SessionEvent::DisplayStarted {
        id: "a".repeat(128 * 1024),
        kind: protocol::DisplayKind::Assistant,
        source: source.clone(),
    };
    let mut tickets = Vec::new();
    let mut first = DequeuedEvent::new(first, None, None, None, None);
    assert!(admit_held_root(&cell, &cell.inner, &mut first).await);
    tickets.extend(std::mem::take(&mut first.writes));
    let first_event = std::mem::replace(&mut first.event, SessionEvent::StreamStarted);
    drop(first);
    let first = first_event;
    assert!(
        budget.snapshot().bytes >= before.bytes + 128 * 1024,
        "history_displays is an independent live copy after the envelope retires"
    );
    let reader = cell
        .inner
        .history_displays
        .lock()
        .unwrap()
        .0
        .clone()
        .unwrap();
    let second = SessionEvent::DisplayStarted {
        id: "b".repeat(64 * 1024),
        kind: protocol::DisplayKind::Assistant,
        source,
    };
    let mut second = DequeuedEvent::new(second, None, None, None, None);
    assert!(admit_held_root(&cell, &cell.inner, &mut second).await);
    tickets.extend(std::mem::take(&mut second.writes));
    drop(second);
    assert!(
        budget.snapshot().bytes >= before.bytes + 192 * 1024,
        "replacement cannot retire the actual previous reader"
    );
    drop(reader);
    assert!(budget.snapshot().bytes < before.bytes + 192 * 1024);
    let current = cell
        .inner
        .history_displays
        .lock()
        .unwrap()
        .0
        .clone()
        .unwrap();
    for (bytes_full, items_full) in [(true, false), (false, true), (true, true)] {
        let snapshot = budget.snapshot();
        let pressure = budget
            .try_reserve(
                if items_full {
                    snapshot.max_items - snapshot.items
                } else {
                    0
                },
                if bytes_full {
                    snapshot.max_bytes - snapshot.bytes
                } else {
                    0
                },
            )
            .unwrap();
        let full = budget.snapshot();
        assert!(
            retain_root_history(&cell.inner, &first).is_err(),
            "replacement preflight honors bytes/items"
        );
        assert_eq!(
            budget.snapshot(),
            full,
            "failed preflight leaves no unpaid copy or extra claim"
        );
        assert!(Arc::ptr_eq(
            cell.inner
                .history_displays
                .lock()
                .unwrap()
                .0
                .as_ref()
                .unwrap(),
            &current
        ));
        drop(pressure);
    }
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    // Isolate the actual owners rather than attributing a residual balance
    // merely because dropping the enclosing SessionCell happens to refund it.
    let handle = Arc::clone(&cell.inner.handle);
    let translator = std::mem::take(&mut *cell.inner.usage.lock().unwrap());
    let previews = handle.queued_previews();
    assert!(previews.is_empty());
    let with_owners = budget.snapshot();
    drop(cell);
    assert_eq!(
        budget.snapshot(),
        with_owners,
        "the separately retained handle, translator and identity reader keep their actual owners"
    );
    drop(translator);
    assert_eq!(
        budget.snapshot(),
        with_owners,
        "the unused v1 translator owns no independently charged storage"
    );
    drop(handle);
    assert_eq!(
        budget.snapshot(),
        with_owners,
        "the external preview reader retains the closed handle's cached snapshot"
    );
    drop(previews);
    assert_eq!(
        budget.snapshot(),
        with_owners,
        "the shared immutable empty preview has no per-session allocation to refund"
    );
    assert_eq!(
        budget.snapshot().items,
        1,
        "only the actual external identity reader remains"
    );
    assert!(budget.snapshot().bytes >= 64 * 1024);
    drop(current);
    assert_eq!(budget.snapshot().bytes, WRITER_IDLE_BYTES);
    assert_eq!(budget.snapshot().items, 0);
    driver.abort();
}

#[tokio::test]
async fn root_read_future_drop_returns_exact_dequeued_envelope() {
    let budget = protocol::ContentBudget::new(16, 64 * 1024);
    let (sender, mut source_rx) = shell::session_event_channel();
    let sender = sender.with_policy(shell::EventDeliveryPolicy::Reliable(budget.clone()));
    sender
        .send(SessionEvent::TextDelta {
            text: "READ_BUT_UNFINISHED".into(),
        })
        .unwrap();
    let event = source_rx.recv().await.unwrap();
    let token = source_rx.last_write_token();
    assert!(token.is_some());
    let packet = DequeuedEvent::new(
        event,
        token,
        source_rx.processing_workspace(token),
        source_rx.processing_presentation(token),
        source_rx.processing_source(token),
    );
    let (tx, rx) = mpsc::unbounded_channel();
    tx.send(packet).unwrap();
    let slot = V1Active::default();
    slot.lock().sender = Some(tx);
    let (pump, mut commands) = mpsc::unbounded_channel();
    let mut hold = EventHold {
        slot: &slot,
        rx: Some(rx),
        pump: Some(pump),
        reads: Vec::new(),
        packets: Vec::new(),
        workspace: None,
        source: None,
        failed: None,
        detached: false,
    };
    assert!(matches!(
        recv_event(&mut hold).await,
        Some(DequeuedEvent {
            event: SessionEvent::TextDelta { .. },
            ..
        })
    ));
    let charged = budget.snapshot().bytes;
    assert!(charged > 0);
    drop(hold);
    let returned = commands
        .try_recv()
        .expect("Drop must return the read, unfinished envelope");
    let packets = match returned {
        V1PumpCommand::Returned(packets)
        | V1PumpCommand::Unconfirmed {
            pending: packets, ..
        } => packets,
        V1PumpCommand::Finished { .. } => panic!("FutureDrop is not Written"),
        V1PumpCommand::Detach { .. } => panic!("FutureDrop must not detach without Written"),
    };
    assert_eq!(packets.len(), 1);
    assert_eq!(packets[0].token, token);
    assert!(
        matches!(&packets[0].event, SessionEvent::TextDelta { text } if text == "READ_BUT_UNFINISHED")
    );
    assert_eq!(
        budget.snapshot().bytes,
        charged,
        "the actual source remains charged"
    );
    drop(packets);
    drop(source_rx);
    assert_eq!(budget.snapshot().bytes, 0);
}

#[tokio::test]
async fn root_held_v2_preserves_stateful_update_suffix() {
    let (_home, gateway, cell, driver, mut client) = fixture_for(2).await;
    let event = SessionEvent::PromptStarted {
        prompt_id: "held-v2-start".into(),
        text: "ROOT_HELD_V2".into(),
        skill_name: None,
    };
    let mut reserved = Vec::new();
    while let Ok(ticket) = gateway
        .outbox()
        .enqueue(crate::OutboundAction::notification(
            "session/update",
            serde_json::json!({"update":{"sessionUpdate":"agent_message_chunk"}}),
        ))
    {
        reserved.push(ticket);
    }
    gateway.outbox().release_unsent(reserved.pop().unwrap());
    let mut packet = DequeuedEvent::new(event, None, None, None, None);
    assert!(
        !admit_held_root(&cell, &cell.inner, &mut packet).await,
        "one admitted update cannot complete the two-update start envelope"
    );
    assert_eq!(packet.writes.len(), 1);
    for ticket in reserved {
        gateway.outbox().release_unsent(ticket);
    }
    assert!(admit_held_root(&cell, &cell.inner, &mut packet).await);
    let tickets = &packet.writes;
    assert_eq!(
        tickets.len(),
        2,
        "resume only the original running-state suffix"
    );
    gateway.outbox().barrier(tickets).await.unwrap();
    use tokio::io::AsyncBufReadExt;
    let mut updates = Vec::new();
    while updates.len() < 2 {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(3), client.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let update = serde_json::from_str::<Value>(&line).unwrap()["params"]["update"].clone();
        if update["sessionUpdate"] == "user_message" || update["state"] == "running" {
            updates.push(update);
        }
    }
    assert_eq!(updates[0]["messageId"], "held-v2-start");
    assert_eq!(updates[0]["sessionUpdate"], "user_message");
    assert_eq!(updates[1]["sessionUpdate"], "state_update");
    assert_eq!(updates[1]["state"], "running");
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn root_read_drop_native_await_and_close_resume_same_packet_once() {
    let (_home, gateway, cell, driver, mut client) = fixture_for(1).await;
    // Transfer consumer ownership deterministically before installing the
    // exact returned packet; an unrelated startup pump must not replace it.
    cell.stop_event_pump().await;
    let budget = cell.inner.links.content_budget.clone();
    let (sender, mut source_rx) = shell::session_event_channel();
    sender.bind_identity(
        &cell.native_id(),
        &cell.native_id(),
        &cell.handle().session_path(),
        0,
    );
    let sender = sender.with_policy(shell::EventDeliveryPolicy::Reliable(budget.clone()));
    sender.send(SessionEvent::ImagesOmitted).unwrap();
    let event = source_rx.recv().await.unwrap();
    let token = source_rx.last_write_token();
    let packet = DequeuedEvent::new(
        event,
        token,
        source_rx.processing_workspace(token),
        source_rx.processing_presentation(token),
        source_rx.processing_source(token),
    );
    let (tx, rx) = mpsc::unbounded_channel();
    tx.send(packet).unwrap();
    let slot = V1Active::default();
    slot.lock().sender = Some(tx);
    let (pump, mut commands) = mpsc::unbounded_channel();
    let mut hold = EventHold {
        slot: &slot,
        rx: Some(rx),
        pump: Some(pump),
        reads: Vec::new(),
        packets: Vec::new(),
        workspace: None,
        source: None,
        failed: None,
        detached: false,
    };
    {
        let packet = recv_event(&mut hold).await.unwrap();
        let mut operation = Box::pin(admit_root_envelope(&cell.inner, packet));
        assert!(
            futures::poll!(operation.as_mut()).is_pending(),
            "the real native request awaits its actor"
        );
    }
    drop(hold);
    let V1PumpCommand::Returned(packets) = commands.try_recv().unwrap() else {
        panic!("Drop cannot finish an unwritten token")
    };
    assert_eq!(packets.len(), 1);
    assert_eq!(packets[0].token, token);
    assert!(packets[0].root_prepared);
    cell.handle().history_epoch().await.unwrap();
    let path = cell.handle().session_path();
    assert_eq!(fallback_history_count(&path), 1);
    let stable_id = cell
        .inner
        .pending_fallback
        .lock()
        .unwrap()
        .front()
        .unwrap()
        .id
        .clone();
    let mut reserved = Vec::new();
    while let Ok(ticket) = gateway
        .outbox()
        .enqueue(crate::OutboundAction::notification(
            "session/update",
            serde_json::json!({"update":{"sessionUpdate":"agent_message_chunk"}}),
        ))
    {
        reserved.push(ticket);
    }
    *cell.inner.failed_consumer.lock().await = Some((source_rx, Vec::new(), Some(packets.into())));
    cell.inner
        .consumer_transport_pending
        .store(true, Ordering::SeqCst);
    assert!(
        cell.close().await.is_err(),
        "a wire rejection cannot retire the original source"
    );
    let pending = budget.snapshot();
    for _ in 0..4 {
        assert!(cell.close().await.is_err());
        assert_eq!(fallback_history_count(&path), 1);
        assert_eq!(
            cell.inner
                .pending_fallback
                .lock()
                .unwrap()
                .front()
                .unwrap()
                .id,
            stable_id
        );
        assert_eq!(
            budget.snapshot(),
            pending,
            "persistent failure keeps the same paid suffix without new owners"
        );
        let failed = cell.inner.failed_consumer.lock().await;
        let held = failed.as_ref().unwrap().2.as_ref().unwrap();
        assert_eq!(held.front().unwrap().token, token);
        assert!(held.front().unwrap().root_prepared);
    }
    for ticket in reserved {
        gateway.outbox().release_unsent(ticket);
    }
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    assert_eq!(fallback_history_count(&path), 1);
    use tokio::io::AsyncBufReadExt;
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(3), client.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    let frame: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(frame["params"]["update"]["messageId"], stable_id);
    assert_eq!(
        frame["params"]["update"]["content"]["text"],
        "Images omitted for this model."
    );
    assert!(cell.inner.failed_consumer.lock().await.is_none());
    assert!(cell.inner.pending_fallback.lock().unwrap().is_empty());
    assert_eq!(
        budget.snapshot().bytes,
        WRITER_IDLE_BYTES,
        "all actual root/cache/source owners retire through close while Cell remains alive"
    );
    assert_eq!(budget.snapshot().items, 0);
    driver.abort();
}

#[tokio::test]
async fn root_real_native_fault_drop_wire_pressure_and_close_resume_same_packet_once() {
    let (_home, gateway, cell, driver, mut client) = fixture_for(1).await;
    // Transfer consumer ownership deterministically before installing the
    // exact returned packet; an unrelated startup pump must not replace it.
    cell.stop_event_pump().await;
    let budget = cell.inner.links.content_budget.clone();
    let (sender, mut source_rx) = shell::session_event_channel();
    sender.bind_identity(
        &cell.native_id(),
        &cell.native_id(),
        &cell.handle().session_path(),
        0,
    );
    let sender = sender.with_policy(shell::EventDeliveryPolicy::Reliable(budget.clone()));
    sender.send(SessionEvent::ImagesOmitted).unwrap();
    let event = source_rx.recv().await.unwrap();
    let token = source_rx.last_write_token();
    let packet = DequeuedEvent::new(
        event,
        token,
        source_rx.processing_workspace(token),
        source_rx.processing_presentation(token),
        source_rx.processing_source(token),
    );
    let (tx, rx) = mpsc::unbounded_channel();
    tx.send(packet).unwrap();
    let slot = V1Active::default();
    slot.lock().sender = Some(tx);
    let (pump, mut commands) = mpsc::unbounded_channel();
    let mut hold = EventHold {
        slot: &slot,
        rx: Some(rx),
        pump: Some(pump),
        reads: Vec::new(),
        packets: Vec::new(),
        workspace: None,
        source: None,
        failed: None,
        detached: false,
    };
    let path = cell.handle().session_path();
    let prefix = std::fs::read(&path).unwrap();
    chat::persist_fault::fail_short_append_for(path.clone());
    let before_io = chat::arm_writer_pause_for_test(&path, chat::WriterPause::NativeAppend);
    let after_io = chat::arm_writer_pause_for_test(&path, chat::WriterPause::NativeAppendResult);
    {
        let packet = recv_event(&mut hold).await.unwrap();
        let mut operation = Box::pin(admit_root_envelope(&cell.inner, packet));
        assert!(
            futures::poll!(operation.as_mut()).is_pending(),
            "the real native request awaits its actor"
        );
    }
    before_io.wait_entered().await;
    before_io.release();
    after_io.wait_entered().await;
    assert_eq!(std::fs::read(&path).unwrap().len(), prefix.len() + 4);
    assert!(matches!(
        chat::SessionWriteLease::acquire(&path),
        Err(chat::ChatError::WriterActive)
    ));
    drop(hold);
    let V1PumpCommand::Returned(packets) = commands.try_recv().unwrap() else {
        panic!("Drop cannot finish an unwritten token")
    };
    assert_eq!(packets.len(), 1);
    assert_eq!(packets[0].token, token);
    assert!(packets[0].root_prepared);
    after_io.release();
    assert_eq!(fallback_history_count(&path), 0);
    assert!(matches!(
        cell.inner
            .pending_fallback
            .lock()
            .unwrap()
            .front()
            .unwrap()
            .history,
        FallbackHistory::Pending(_)
    ));
    let stable_id = cell
        .inner
        .pending_fallback
        .lock()
        .unwrap()
        .front()
        .unwrap()
        .id
        .clone();
    let mut reserved = Vec::new();
    while let Ok(ticket) = gateway
        .outbox()
        .enqueue(crate::OutboundAction::notification(
            "session/update",
            serde_json::json!({"update":{"sessionUpdate":"agent_message_chunk"}}),
        ))
    {
        reserved.push(ticket);
    }
    *cell.inner.failed_consumer.lock().await = Some((source_rx, Vec::new(), Some(packets.into())));
    cell.inner
        .consumer_transport_pending
        .store(true, Ordering::SeqCst);
    assert!(
        cell.close().await.is_err(),
        "original native IO error cannot retire the source"
    );
    assert!(
        cell.close().await.is_err(),
        "recovered native row still needs its rejected wire suffix"
    );
    assert_eq!(fallback_history_count(&path), 1);
    assert_eq!(&std::fs::read(&path).unwrap()[..prefix.len()], &prefix);
    let pending = budget.snapshot();
    for _ in 0..4 {
        assert!(cell.close().await.is_err());
        assert_eq!(fallback_history_count(&path), 1);
        assert_eq!(
            cell.inner
                .pending_fallback
                .lock()
                .unwrap()
                .front()
                .unwrap()
                .id,
            stable_id
        );
        assert_eq!(
            budget.snapshot(),
            pending,
            "persistent failure keeps the same paid suffix without new owners"
        );
        let failed = cell.inner.failed_consumer.lock().await;
        let held = failed.as_ref().unwrap().2.as_ref().unwrap();
        assert_eq!(held.front().unwrap().token, token);
        assert!(held.front().unwrap().root_prepared);
    }
    for ticket in reserved {
        gateway.outbox().release_unsent(ticket);
    }
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    assert_eq!(fallback_history_count(&path), 1);
    use tokio::io::AsyncBufReadExt;
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(3), client.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    let frame: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(frame["params"]["update"]["messageId"], stable_id);
    assert_eq!(
        frame["params"]["update"]["content"]["text"],
        "Images omitted for this model."
    );
    assert!(cell.inner.failed_consumer.lock().await.is_none());
    assert!(cell.inner.pending_fallback.lock().unwrap().is_empty());
    assert_eq!(
        budget.snapshot().bytes,
        WRITER_IDLE_BYTES,
        "all actual root/cache/source owners retire through close while Cell remains alive"
    );
    assert_eq!(budget.snapshot().items, 0);
    driver.abort();
}

#[tokio::test]
async fn root_pure_control_does_not_contend_for_global_content_budget() {
    for version in [1, 2] {
        let (_home, gateway, cell, driver, _client) = fixture_for(version).await;
        cell.stop_event_pump().await;
        let budget = cell.inner.links.content_budget.clone();
        let mut packet = DequeuedEvent::new(
            SessionEvent::HistoryPosition {
                before_assistant_ordinal: 19,
            },
            None,
            None,
            None,
            None,
        );
        let snapshot = budget.snapshot();
        let pressure = budget
            .try_reserve(
                snapshot.max_items - snapshot.items,
                snapshot.max_bytes - snapshot.bytes,
            )
            .unwrap();
        assert!(
            admit_root_envelope(&cell.inner, &mut packet).await.is_ok(),
            "a scalar no-output control needs no new global content credit"
        );
        assert!(packet.writes.is_empty());
        assert_eq!(
            cell.inner.history_before_assistant.load(Ordering::SeqCst),
            19
        );
        drop(pressure);
        gateway.lifecycle().close(&cell.native_id()).await.unwrap();
        driver.abort();
    }
}

#[tokio::test]
async fn root_v2_cache_pays_retained_display_identity_before_copy() {
    let (_home, gateway, cell, driver, mut client) = fixture_for(2).await;
    let id = "large-root-display-".repeat(4096);
    let source = protocol::DisplaySource {
        owner: crate::factory::execution_owner(cell.native_id()),
        history_epoch: 0,
    };
    let mut display = DequeuedEvent::new(
        SessionEvent::DisplayStarted {
            id: id.clone(),
            kind: protocol::DisplayKind::Assistant,
            source,
        },
        None,
        None,
        None,
        None,
    );
    admit_root_envelope(&cell.inner, &mut display)
        .await
        .unwrap();
    let mut text = DequeuedEvent::new(
        SessionEvent::TextDelta {
            text: "RETAINED_ROOT_ID".into(),
        },
        None,
        None,
        None,
        None,
    );
    admit_root_envelope(&cell.inner, &mut text).await.unwrap();
    gateway.outbox().barrier(&text.writes).await.unwrap();
    use tokio::io::AsyncBufReadExt;
    loop {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(3), client.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let frame: Value = serde_json::from_str(&line).unwrap();
        if frame["params"]["update"]["messageId"] == id {
            assert_eq!(frame["params"]["update"]["sessionUpdate"], "agent_message");
            assert_eq!(
                frame["params"]["update"]["content"][0]["text"],
                "RETAINED_ROOT_ID"
            );
            break;
        }
    }
    drop((display, text));
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

fn actual_root_channel(
    cell: &SessionCell,
    epoch: u64,
) -> (shell::SessionEventSender, SessionEventReceiver) {
    let (sender, receiver) = shell::session_event_channel();
    let native = cell.native_id();
    sender.bind_identity(&native, &native, &cell.handle().session_path(), epoch);
    let budget = cell.inner.links.content_budget.clone();
    let limit = budget.snapshot().max_bytes;
    let flavor = if cell.inner.protocol_v2.load(Ordering::SeqCst) {
        crate::ProtocolFlavor::V2
    } else {
        crate::ProtocolFlavor::V1
    };
    let admission = shell::EventProcessingAdmission::new_with_presentation_source(
        budget.clone(),
        move |event, retained, presentation, source| {
            crate::processing::estimate_with_source(
                event,
                retained,
                crate::processing::EstimateDependencies {
                    presentation,
                    source,
                },
                flavor,
                false,
                0,
                limit,
            )
        },
    )
    .unwrap();
    let sender = sender.with_policy(shell::EventDeliveryPolicy::ReliablePrepared(
        budget, admission,
    ));
    (sender, receiver)
}
async fn actual_root_packet(receiver: &mut SessionEventReceiver) -> DequeuedEvent {
    let event = receiver.recv().await.unwrap();
    let token = receiver.last_write_token();
    assert!(token.is_some());
    DequeuedEvent::new(
        event,
        token,
        receiver.processing_workspace(token),
        receiver.processing_presentation(token),
        receiver.processing_source(token),
    )
}
async fn admit_actual_root(cell: &SessionCell, packet: &mut DequeuedEvent) -> AcpResult<()> {
    protocol::with_content_workspace(
        packet.workspace.clone(),
        admit_root_envelope(&cell.inner, packet),
    )
    .await
}

#[tokio::test]
async fn root_buffer_stays_funded_after_the_source_admission_closes() {
    let (_home, gateway, cell, driver, _client) = fixture_for(1).await;
    cell.stop_event_pump().await;
    tokio::time::timeout(Duration::from_secs(3), async {
        while cell.handle().processing_admission().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("actual source admission stopped");
    let budget = cell.inner.links.content_budget.clone();
    let baseline = budget.snapshot();
    let pressure = budget
        .try_reserve(0, baseline.max_bytes - baseline.bytes)
        .unwrap();
    assert!(
        root_buffer_owner(&cell.inner, 1024).is_err(),
        "a retained root buffer cannot be created without credit after source admission closes"
    );
    drop(pressure);
    let before = budget.snapshot().bytes;
    let mut owner = root_buffer_owner(&cell.inner, 1024).unwrap();
    owner.retained.replace(1024);
    assert_eq!(budget.snapshot().bytes, before + 1024);
    drop(owner);
    assert_eq!(budget.snapshot().bytes, before);
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn root_route_notice_uses_its_prepaid_source_workspace() {
    for version in [1, 2] {
        let (_home, gateway, cell, driver, _client) = fixture_for(version).await;
        let admission = cell
            .handle()
            .processing_admission()
            .expect("actual funded source admission");
        cell.stop_event_pump().await;
        let (sender, mut receiver) = actual_root_channel(&cell, 0);
        sender
            .send(SessionEvent::Notice {
                text: "route not in config: local/images".into(),
            })
            .unwrap();
        let mut packet = actual_root_packet(&mut receiver).await;
        assert!(
            admit_actual_root(&cell, &mut packet).await.is_ok(),
            "a real accepted notice must complete from its own prepaid workspace"
        );
        gateway.outbox().barrier(&packet.writes).await.unwrap();
        receiver.finish_write_token(packet.token.unwrap());
        drop((packet, sender, receiver));
        gateway.lifecycle().close(&cell.native_id()).await.unwrap();
        drop(admission);
        driver.abort();
    }
}

#[tokio::test]
async fn root_v2_terminal_snapshot_uses_prepaid_credit_under_global_pressure() {
    use base64::Engine;
    use tokio::io::AsyncBufReadExt;

    let (_home, gateway, cell, driver, mut client) = fixture_for(2).await;
    cell.stop_event_pump().await;
    let (sender, mut receiver) = actual_root_channel(&cell, 0);
    let admission = receiver.processing_admission().unwrap();
    let budget = cell.inner.links.content_budget.clone();
    let sender = sender.with_policy(shell::EventDeliveryPolicy::Reliable(budget.clone()));
    assert!(sender.set_turn_generation("terminal-pressure", 20));
    let sender = sender.with_policy(shell::EventDeliveryPolicy::ReliablePrepared(
        budget.clone(),
        admission.clone(),
    ));
    cell.inner
        .usage_v2
        .lock()
        .unwrap()
        .bind_processing(Some(admission));
    sender
        .send(SessionEvent::PromptStarted {
            prompt_id: "terminal-pressure".into(),
            text: "start".into(),
            skill_name: None,
        })
        .unwrap();
    let mut start = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut start).await.unwrap();
    assert!(
        !start.writes.is_empty(),
        "prompt start must reach the actual client"
    );
    gateway.outbox().barrier(&start.writes).await.unwrap();
    receiver.finish_write_token(start.token.unwrap());
    drop(start);

    let call_id = format!("terminal-{}", "\0".repeat(256));
    let first_bytes = vec![0xff; 8192];
    sender
        .send(SessionEvent::ToolOutputBytes {
            call_id: call_id.clone(),
            name: "bash".into(),
            text: "\u{fffd}".repeat(first_bytes.len()),
            bytes: first_bytes.clone(),
        })
        .unwrap();
    let mut first = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut first).await.unwrap();
    assert_eq!(
        first.writes.len(),
        3,
        "first terminal output must be published"
    );
    gateway.outbox().barrier(&first.writes).await.unwrap();
    receiver.finish_write_token(first.token.unwrap());
    drop(first);

    let before = budget.snapshot();
    let available = 1_000_000;
    let pressure = budget
        .try_reserve(0, before.max_bytes - before.bytes - available)
        .unwrap();
    let suffix = vec![0, b'\\', 0xff, b'\n'];
    sender
        .send(SessionEvent::ToolOutputBytes {
            call_id,
            name: "bash".into(),
            text: "\0\\\u{fffd}\n".into(),
            bytes: suffix.clone(),
        })
        .expect("a bounded terminal snapshot must fit its actual remaining allowance");
    let mut second = actual_root_packet(&mut receiver).await;
    let before_delivery = budget.snapshot();
    let full = budget
        .try_reserve(0, before_delivery.max_bytes - before_delivery.bytes)
        .unwrap();
    let result = admit_actual_root(&cell, &mut second).await;
    drop(full);
    drop(pressure);
    result.expect("the accepted event must finish using its own prepaid workspace");
    assert_eq!(
        second.writes.len(),
        3,
        "suffix terminal output must be published"
    );
    gateway.outbox().barrier(&second.writes).await.unwrap();
    receiver.finish_write_token(second.token.unwrap());

    let expected = [first_bytes.as_slice(), suffix.as_slice()].concat();
    let mut observed = Vec::new();
    let mut final_snapshot = None;
    while observed.len() < expected.len() || final_snapshot.is_none() {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(3), client.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let frame: Value = serde_json::from_str(&line).unwrap();
        let update = &frame["params"]["update"];
        if update["sessionUpdate"] == "terminal_output_chunk" {
            observed.extend(
                base64::engine::general_purpose::STANDARD
                    .decode(update["data"].as_str().unwrap())
                    .unwrap(),
            );
        }
        if update["sessionUpdate"] == "terminal_update" {
            if let Some(data) = update["output"]["data"].as_str() {
                let snapshot = base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .unwrap();
                if snapshot.len() == expected.len() {
                    final_snapshot = Some(snapshot);
                }
            }
        }
    }
    assert_eq!(observed, expected);
    assert_eq!(final_snapshot.unwrap(), expected);
    drop((second, sender, receiver));
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn root_v2_terminal_long_escaped_session_id_remains_prepaid() {
    use base64::Engine;
    use tokio::io::AsyncBufReadExt;

    let session_id = format!("custom-session-{}", "\0\"\\\n".repeat(1024));
    let source_slot = Arc::new(Mutex::new(None));
    let (sampler, _) = sampler::scripted_handle(vec![]);
    let (_home, gateway, cell, driver, mut client) = fixture_for_sampler_capacity_and_id(
        2,
        sampler,
        1024 * 1024,
        Some((session_id.clone(), source_slot.clone())),
    )
    .await;
    assert_eq!(cell.native_id(), session_id);
    let LongSessionSource {
        sender, admission, ..
    } = source_slot.lock().unwrap().take().unwrap();
    let budget = cell.inner.links.content_budget.clone();
    cell.inner
        .usage_v2
        .lock()
        .unwrap()
        .bind_processing(Some(admission.clone()));
    let sender = sender.with_policy(shell::EventDeliveryPolicy::Reliable(budget.clone()));
    assert!(sender.set_turn_generation("gateway-pressure", 20));
    let scoped = sender.scoped_turn("gateway-pressure", 20);
    let sender = sender.with_policy(shell::EventDeliveryPolicy::ReliablePrepared(
        budget.clone(),
        admission.clone(),
    ));
    scoped
        .send(SessionEvent::PromptStarted {
            prompt_id: "gateway-pressure".into(),
            text: "start".into(),
            skill_name: None,
        })
        .unwrap();
    // Both start notifications must fit the prompt's own workspace, before
    // any terminal output is admitted. Only the user message is journaled.
    let mut user = false;
    let mut running = false;
    tokio::time::timeout(Duration::from_secs(15), async {
        while !user || !running {
            let frame = read_acp_frame(&mut client).await;
            if frame["params"]["sessionId"] != session_id {
                continue;
            }
            let update = &frame["params"]["update"];
            user |= update["sessionUpdate"] == "user_message"
                && update["messageId"] == "gateway-pressure";
            running |= update["sessionUpdate"] == "state_update" && update["state"] == "running";
        }
        while admission.pending_claims_for_test() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "prompt start did not flush: user={user}, running={running}, consumer={:?}",
            cell.consumer_failure()
        )
    });
    let display = scoped.display_id(protocol::DisplayKind::Assistant).unwrap();
    assert_eq!(display.source.owner.session_id, session_id);
    assert_eq!(
        display.source.owner.executor_id.as_deref(),
        Some(session_id.as_str())
    );
    drop(display);
    let call_id = "short-terminal-call".to_owned();
    let first = vec![0xff; 8192];
    scoped
        .send(SessionEvent::ToolOutputBytes {
            call_id: call_id.clone(),
            name: "bash".into(),
            text: "\u{fffd}".repeat(first.len()),
            bytes: first.clone(),
        })
        .unwrap();
    let mut first_chunk = false;
    let mut first_snapshot = false;
    let mut first_content = false;
    while !first_chunk || !first_snapshot || !first_content {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(15), client.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let frame: Value = serde_json::from_str(&line).unwrap();
        let update = &frame["params"]["update"];
        if update["sessionUpdate"] == "terminal_output_chunk" {
            first_chunk |= update["data"].as_str().is_some_and(|data| {
                base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .is_ok_and(|bytes| bytes == first)
            });
        }
        if update["sessionUpdate"] == "terminal_update" {
            first_snapshot |= update["output"]["data"].as_str().is_some_and(|data| {
                base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .is_ok_and(|bytes| bytes == first)
            });
        }
        first_content |= update["sessionUpdate"] == "tool_call_content_chunk"
            && update["toolCallId"].as_str() == Some(call_id.as_str());
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        while admission.pending_claims_for_test() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("prior gateway events must retire");
    let written_before = gateway.outbox().control().snapshot().written_tickets;
    let state = budget.snapshot();
    let pressure = budget
        .try_reserve(0, state.max_bytes - state.bytes - 3_000_000)
        .unwrap();
    let suffix = vec![0, b'\\', 0xff, b'\n'];
    let all_pressure = {
        let cursor = cell.inner.root_cursor.lock().unwrap();
        scoped
            .send(SessionEvent::ToolOutputBytes {
                call_id: call_id.clone(),
                name: "bash".into(),
                text: "\0\\\u{fffd}\n".into(),
                bytes: suffix.clone(),
            })
            .expect("actual gateway admission must accept the bounded source");
        let state = budget.snapshot();
        let all_pressure = budget
            .try_reserve(0, state.max_bytes - state.bytes)
            .unwrap();
        assert_eq!(budget.snapshot().bytes, budget.snapshot().max_bytes);
        drop(cursor);
        all_pressure
    };
    let expected = [first.as_slice(), suffix.as_slice()].concat();
    let mut saw_suffix = false;
    let mut saw_snapshot = false;
    let mut saw_content = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !saw_suffix || !saw_snapshot || !saw_content {
            let mut line = String::new();
            client.read_line(&mut line).await.unwrap();
            let frame: Value = serde_json::from_str(&line).unwrap();
            if frame["method"] == "session/update" {
                assert_eq!(frame["params"]["sessionId"], session_id);
            }
            let update = &frame["params"]["update"];
            if update["sessionUpdate"] == "terminal_output_chunk" {
                saw_suffix |= update["data"].as_str().is_some_and(|data| {
                    base64::engine::general_purpose::STANDARD
                        .decode(data)
                        .is_ok_and(|bytes| bytes == suffix)
                });
            }
            if update["sessionUpdate"] == "terminal_update" {
                saw_snapshot |= update["output"]["data"].as_str().is_some_and(|data| {
                    base64::engine::general_purpose::STANDARD
                        .decode(data)
                        .is_ok_and(|bytes| bytes == expected)
                });
            }
            saw_content |= update["sessionUpdate"] == "tool_call_content_chunk"
                && update["toolCallId"].as_str() == Some(call_id.as_str());
        }
    })
    .await
    .expect("gateway event pump must physically deliver under full pressure");
    tokio::time::timeout(Duration::from_secs(5), async {
        while admission.pending_claims_for_test() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("physical output receipts must retire before pressure is released");
    let control = gateway.outbox().control();
    let written = control
        .snapshot()
        .written_tickets
        .into_iter()
        .filter(|ticket| !written_before.contains(ticket))
        .collect::<Vec<_>>();
    assert_eq!(
        written.len(),
        3,
        "suffix, snapshot and tool content each have a physical receipt"
    );
    for ticket in written {
        assert_eq!(
            control.wait_receipt(ticket).await,
            crate::sdk_transport::WriteReceipt::Written
        );
    }
    assert!(control.termination().is_none());
    drop((all_pressure, pressure, scoped, sender));
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn root_v2_terminal_snapshot_preserves_long_escaped_ids_under_pressure() {
    terminal_snapshot_under_pressure(4096, 3_000_000, false, false).await;
}

#[tokio::test]
async fn root_v2_text_terminal_snapshot_uses_prepaid_credit_under_pressure() {
    terminal_snapshot_under_pressure(256, 1_000_000, true, false).await;
}

#[tokio::test]
async fn root_v2_mapped_terminal_with_other_name_keeps_conservative_budget() {
    for text_output in [false, true] {
        terminal_snapshot_under_pressure(256, 3_000_000, text_output, true).await;
    }
}

#[tokio::test]
async fn root_v2_ordinary_tool_with_long_id_retains_admission_under_pressure() {
    use tokio::io::AsyncBufReadExt;
    let (_home, gateway, cell, driver, mut client) = fixture_for(2).await;
    cell.stop_event_pump().await;
    let (sender, mut receiver) = actual_root_channel(&cell, 0);
    let admission = receiver.processing_admission().unwrap();
    let budget = cell.inner.links.content_budget.clone();
    let sender = sender.with_policy(shell::EventDeliveryPolicy::Reliable(budget.clone()));
    assert!(sender.set_turn_generation("ordinary-pressure", 20));
    let sender = sender.with_policy(shell::EventDeliveryPolicy::ReliablePrepared(
        budget.clone(),
        admission.clone(),
    ));
    cell.inner
        .usage_v2
        .lock()
        .unwrap()
        .bind_processing(Some(admission));
    sender
        .send(SessionEvent::PromptStarted {
            prompt_id: "ordinary-pressure".into(),
            text: "start".into(),
            skill_name: None,
        })
        .unwrap();
    let mut start = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut start).await.unwrap();
    gateway.outbox().barrier(&start.writes).await.unwrap();
    receiver.finish_write_token(start.token.unwrap());
    drop(start);
    let call_id = format!("ordinary-{}", "\0".repeat(4096));
    let before = budget.snapshot();
    let pressure = budget
        .try_reserve(0, before.max_bytes - before.bytes - 1_000_000)
        .unwrap();
    sender
        .send(SessionEvent::ToolOutputDelta {
            call_id: call_id.clone(),
            name: "read_text_file".into(),
            text: "ordinary-data".into(),
        })
        .expect("ordinary tool output remains admissible");
    let mut packet = actual_root_packet(&mut receiver).await;
    let before_delivery = budget.snapshot();
    let full = budget
        .try_reserve(0, before_delivery.max_bytes - before_delivery.bytes)
        .unwrap();
    let result = admit_actual_root(&cell, &mut packet).await;
    drop(full);
    drop(pressure);
    result.expect("accepted ordinary output retains its prepaid workspace");
    assert_eq!(packet.writes.len(), 1);
    gateway.outbox().barrier(&packet.writes).await.unwrap();
    receiver.finish_write_token(packet.token.unwrap());
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let mut line = String::new();
            assert_ne!(client.read_line(&mut line).await.unwrap(), 0);
            let frame: Value = serde_json::from_str(&line).unwrap();
            let update = &frame["params"]["update"];
            if update["sessionUpdate"] == "tool_call_content_chunk" {
                assert_eq!(update["toolCallId"], call_id);
                break;
            }
        }
    })
    .await
    .expect("ordinary output must reach the real client");
    drop((packet, sender, receiver));
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

async fn terminal_snapshot_under_pressure(
    id_len: usize,
    available: usize,
    text_output: bool,
    mapped: bool,
) {
    use base64::Engine;
    use tokio::io::AsyncBufReadExt;

    let (_home, gateway, cell, driver, mut client) = fixture_for(2).await;
    cell.stop_event_pump().await;
    let (sender, mut receiver) = actual_root_channel(&cell, 0);
    let admission = receiver.processing_admission().unwrap();
    let budget = cell.inner.links.content_budget.clone();
    let sender = sender.with_policy(shell::EventDeliveryPolicy::Reliable(budget.clone()));
    assert!(sender.set_turn_generation("terminal-pressure", 20));
    let sender = sender.with_policy(shell::EventDeliveryPolicy::ReliablePrepared(
        budget.clone(),
        admission.clone(),
    ));
    cell.inner
        .usage_v2
        .lock()
        .unwrap()
        .bind_processing(Some(admission));
    sender
        .send(SessionEvent::PromptStarted {
            prompt_id: "terminal-pressure".into(),
            text: "start".into(),
            skill_name: None,
        })
        .unwrap();
    let mut start = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut start).await.unwrap();
    assert!(
        !start.writes.is_empty(),
        "prompt start must reach the actual client"
    );
    gateway.outbox().barrier(&start.writes).await.unwrap();
    receiver.finish_write_token(start.token.unwrap());
    drop(start);

    let call_id = format!("terminal-{}", "\0".repeat(id_len));
    let terminal_id = format!("agent-owned:{call_id}");
    let tool_name = if mapped { "custom-tool" } else { "bash" };
    if mapped {
        sender
            .send(SessionEvent::ToolStarted {
                call_id: call_id.clone(),
                name: tool_name.into(),
                summary: "custom execution".into(),
                display: Some(tools::ToolDisplayData::Execute(tools::ExecuteDisplay {
                    command: "test".into(),
                    task_id: None,
                    terminal_id: None,
                })),
            })
            .unwrap();
    }
    let first_bytes = if text_output {
        vec![b'A'; 8192]
    } else {
        vec![0xff; 8192]
    };
    let first_event = if text_output {
        SessionEvent::ToolOutputDelta {
            call_id: call_id.clone(),
            name: tool_name.into(),
            text: "A".repeat(8192),
        }
    } else {
        SessionEvent::ToolOutputBytes {
            call_id: call_id.clone(),
            name: tool_name.into(),
            text: "\u{fffd}".repeat(first_bytes.len()),
            bytes: first_bytes.clone(),
        }
    };
    sender.send(first_event).unwrap();
    if mapped {
        let mut registered = actual_root_packet(&mut receiver).await;
        admit_actual_root(&cell, &mut registered).await.unwrap();
        gateway.outbox().barrier(&registered.writes).await.unwrap();
        receiver.finish_write_token(registered.token.unwrap());
    }
    let mut first = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut first).await.unwrap();
    assert_eq!(
        first.writes.len(),
        3,
        "first terminal output must be published"
    );
    gateway.outbox().barrier(&first.writes).await.unwrap();
    receiver.finish_write_token(first.token.unwrap());
    drop(first);

    let before = budget.snapshot();
    let pressure = budget
        .try_reserve(0, before.max_bytes - before.bytes - available)
        .unwrap();
    let suffix = if text_output {
        b"Z\\\n".to_vec()
    } else {
        vec![0, b'\\', 0xff, b'\n']
    };
    let second_event = if text_output {
        SessionEvent::ToolOutputDelta {
            call_id: call_id.clone(),
            name: tool_name.into(),
            text: String::from_utf8(suffix.clone()).unwrap(),
        }
    } else {
        SessionEvent::ToolOutputBytes {
            call_id,
            name: tool_name.into(),
            text: "\0\\\u{fffd}\n".into(),
            bytes: suffix.clone(),
        }
    };
    sender
        .send(second_event)
        .expect("a bounded terminal snapshot must fit its actual remaining allowance");
    let mut second = actual_root_packet(&mut receiver).await;
    let before_delivery = budget.snapshot();
    let full = budget
        .try_reserve(0, before_delivery.max_bytes - before_delivery.bytes)
        .unwrap();
    let result = admit_actual_root(&cell, &mut second).await;
    drop(full);
    drop(pressure);
    result.expect("the accepted event must finish using its own prepaid workspace");
    assert_eq!(
        second.writes.len(),
        3,
        "suffix terminal output must be published"
    );
    gateway.outbox().barrier(&second.writes).await.unwrap();
    receiver.finish_write_token(second.token.unwrap());

    let expected = [first_bytes.as_slice(), suffix.as_slice()].concat();
    let mut observed = Vec::new();
    let mut final_snapshot = None;
    while observed.len() < expected.len() || final_snapshot.is_none() {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(3), client.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let frame: Value = serde_json::from_str(&line).unwrap();
        let update = &frame["params"]["update"];
        if update["sessionUpdate"] == "terminal_output_chunk" {
            assert_eq!(update["terminalId"], terminal_id);
            observed.extend(
                base64::engine::general_purpose::STANDARD
                    .decode(update["data"].as_str().unwrap())
                    .unwrap(),
            );
        }
        if update["sessionUpdate"] == "terminal_update" {
            assert_eq!(update["terminalId"], terminal_id);
            if let Some(data) = update["output"]["data"].as_str() {
                let snapshot = base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .unwrap();
                if snapshot.len() == expected.len() {
                    final_snapshot = Some(snapshot);
                }
            }
        }
    }
    assert_eq!(observed, expected);
    assert_eq!(final_snapshot.unwrap(), expected);
    drop((second, sender, receiver));
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn queued_root_terminal_prepays_long_turn_source_before_start_is_consumed() {
    let (_home, gateway, cell, driver, _client) = fixture_for(2).await;
    cell.stop_event_pump().await;
    let (sender, mut receiver) = actual_root_channel(&cell, 0);
    let budget = cell.inner.links.content_budget.clone();
    let admission = receiver.processing_admission().unwrap();
    cell.inner
        .usage_v2
        .lock()
        .unwrap()
        .bind_processing(Some(admission.clone()));
    let turn = format!("queued-long-{}", "\0".repeat(8192));
    let sender = sender.with_policy(shell::EventDeliveryPolicy::Reliable(budget.clone()));
    assert!(sender.set_turn_generation(&turn, 20));
    let scoped = sender.scoped_turn(&turn, 20);
    let sender = sender.with_policy(shell::EventDeliveryPolicy::ReliablePrepared(
        budget.clone(),
        admission,
    ));
    scoped
        .send(SessionEvent::PromptStarted {
            prompt_id: turn.clone(),
            text: "start".into(),
            skill_name: None,
        })
        .unwrap();
    scoped
        .send(SessionEvent::ToolOutputBytes {
            call_id: "call".into(),
            name: "bash".into(),
            text: "x".into(),
            bytes: vec![b'x'],
        })
        .unwrap();

    let state = budget.snapshot();
    let pressure = budget
        .try_reserve(0, state.max_bytes - state.bytes)
        .unwrap();
    let mut start = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut start)
        .await
        .expect("the accepted prompt has prepaid its own source");
    tokio::time::timeout(
        Duration::from_secs(5),
        gateway.outbox().barrier(&start.writes),
    )
    .await
    .expect("prompt frames must flush under full global pressure")
    .unwrap();
    receiver.finish_write_token(start.token.unwrap());
    drop(start);
    let state = budget.snapshot();
    let extra = budget
        .try_reserve(0, state.max_bytes - state.bytes)
        .unwrap();
    let mut terminal = actual_root_packet(&mut receiver).await;
    let result = admit_actual_root(&cell, &mut terminal).await;
    result.expect("an accepted terminal event must prepay the long frozen turn source");
    assert_eq!(terminal.writes.len(), 3);
    let written = tokio::time::timeout(
        Duration::from_secs(5),
        gateway.outbox().barrier(&terminal.writes),
    )
    .await;
    drop((extra, pressure));
    written
        .expect("terminal frames must flush under full global pressure")
        .unwrap();
    receiver.finish_write_token(terminal.token.unwrap());
    drop((terminal, scoped, sender, receiver));
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn background_root_terminal_prepays_its_old_long_turn_source() {
    let (_home, gateway, cell, driver, _client) = fixture_for(2).await;
    cell.stop_event_pump().await;
    let (sender, mut receiver) = actual_root_channel(&cell, 0);
    let budget = cell.inner.links.content_budget.clone();
    // The production root retains this scanner for the admission lifetime.
    let scanner = chat::ProjectionJournal::open(&cell.handle().session_path())
        .unwrap()
        .prepare_append_workspace(&budget)
        .unwrap();
    let admission = receiver.processing_admission().unwrap();
    cell.inner
        .usage_v2
        .lock()
        .unwrap()
        .bind_processing(Some(admission.clone()));
    let old_turn = format!("old-long-{}", "\0".repeat(8192));
    let sender = sender.with_policy(shell::EventDeliveryPolicy::Reliable(budget.clone()));
    assert!(sender.set_turn_generation(&old_turn, 20));
    let old = sender.scoped_turn(&old_turn, 20);
    let sender = sender.with_policy(shell::EventDeliveryPolicy::ReliablePrepared(
        budget.clone(),
        admission.clone(),
    ));
    old.send(SessionEvent::PromptStarted {
        prompt_id: old_turn.clone(),
        text: "start".into(),
        skill_name: None,
    })
    .unwrap();
    let mut start = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut start).await.unwrap();
    gateway.outbox().barrier(&start.writes).await.unwrap();
    let old_source = start.source.clone().unwrap();
    receiver.finish_write_token(start.token.unwrap());
    drop(start);
    let retained_scan_capacity = scanner.lock().unwrap().line_capacity();
    assert!(retained_scan_capacity >= old_turn.len());
    old.send(SessionEvent::ToolFinished {
        call_id: "background-call".into(),
        name: "bash".into(),
        ok: true,
        outcome: protocol::InvocationOutcome::Succeeded,
        summary: "background".into(),
        preview: String::new(),
        preview_truncated: false,
        display: Some(tools::ToolDisplayData::Execute(tools::ExecuteDisplay {
            command: "fixture".into(),
            task_id: Some("background-task".into()),
            terminal_id: None,
        })),
    })
    .unwrap();
    let mut finish = actual_root_packet(&mut receiver).await;
    let state = budget.snapshot();
    let finish_pressure = budget
        .try_reserve(0, state.max_bytes - state.bytes)
        .unwrap();
    let finish_result = admit_actual_root(&cell, &mut finish).await;
    finish_result.expect("the accepted background finish must prepay its frozen source");
    let finish_written = tokio::time::timeout(
        Duration::from_secs(5),
        gateway.outbox().barrier(&finish.writes),
    )
    .await;
    drop(finish_pressure);
    finish_written
        .expect("background finish must flush under full global pressure")
        .unwrap();
    receiver.finish_write_token(finish.token.unwrap());
    drop(finish);
    let sender = sender.with_policy(shell::EventDeliveryPolicy::Reliable(budget.clone()));
    old.send(SessionEvent::TurnEnded {
        report: None,
        prompt_id: old_turn.clone(),
        outcome: TurnOutcome::Completed {
            final_text: String::new(),
        },
    })
    .unwrap();
    let sender = sender.with_policy(shell::EventDeliveryPolicy::ReliablePrepared(
        budget.clone(),
        admission.clone(),
    ));
    let mut end = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut end).await.unwrap();
    gateway.outbox().barrier(&end.writes).await.unwrap();
    receiver.finish_write_token(end.token.unwrap());
    drop(end);

    let sender = sender.with_policy(shell::EventDeliveryPolicy::Reliable(budget.clone()));
    assert!(sender.set_turn_generation("new-turn", 21));
    let next = sender.scoped_turn("new-turn", 21);
    let sender = sender.with_policy(shell::EventDeliveryPolicy::ReliablePrepared(
        budget.clone(),
        admission,
    ));
    next.send(SessionEvent::PromptStarted {
        prompt_id: "new-turn".into(),
        text: "next".into(),
        skill_name: None,
    })
    .unwrap();
    let mut next_start = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut next_start).await.unwrap();
    gateway.outbox().barrier(&next_start.writes).await.unwrap();
    receiver.finish_write_token(next_start.token.unwrap());
    drop(next_start);
    assert!(scanner.lock().unwrap().line_capacity() >= retained_scan_capacity);
    assert_eq!(
        cell.inner
            .history_turn
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .value,
        "new-turn"
    );

    old.send(SessionEvent::ToolOutputBytes {
        call_id: "background-call".into(),
        name: "bash".into(),
        text: "x".into(),
        bytes: vec![b'x'],
    })
    .unwrap();
    let mut output = actual_root_packet(&mut receiver).await;
    assert_eq!(
        output
            .source
            .as_ref()
            .unwrap()
            .display_source()
            .owner
            .turn_id
            .as_deref(),
        Some(old_turn.as_str())
    );
    let state = budget.snapshot();
    let pressure = budget
        .try_reserve(0, state.max_bytes - state.bytes)
        .unwrap();
    let result = admit_actual_root(&cell, &mut output).await;
    result.expect("background output must prepay its original source, not the current turn");
    assert_eq!(output.writes.len(), 3);
    let written = tokio::time::timeout(
        Duration::from_secs(5),
        gateway.outbox().barrier(&output.writes),
    )
    .await;
    drop(pressure);
    written
        .expect("background output must flush under full global pressure")
        .unwrap();
    receiver.finish_write_token(output.token.unwrap());
    drop((output, old_source, old, next, sender, receiver, scanner));
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gateway_root_terminal_uses_its_admission_under_global_pressure() {
    use base64::Engine;
    use tokio::io::AsyncBufReadExt;

    let (_home, gateway, cell, driver, mut client) = fixture_for(2).await;
    let budget = cell.inner.links.content_budget.clone();
    let admission = cell
        .handle()
        .processing_admission()
        .expect("gateway source admission");
    let sender = cell
        .handle()
        .frozen_event_sender_for_test()
        .expect("actual actor sender");
    let sender = sender.with_policy(shell::EventDeliveryPolicy::Reliable(budget.clone()));
    assert!(sender.set_turn_generation("gateway-pressure", 20));
    let scoped = sender.scoped_turn("gateway-pressure", 20);
    let sender = sender.with_policy(shell::EventDeliveryPolicy::ReliablePrepared(
        budget.clone(),
        admission.clone(),
    ));
    scoped
        .send(SessionEvent::PromptStarted {
            prompt_id: "gateway-pressure".into(),
            text: "start".into(),
            skill_name: None,
        })
        .unwrap();
    let call_id = format!("gateway-terminal-{}", "\0".repeat(256));
    let first = vec![0xff; 8192];
    scoped
        .send(SessionEvent::ToolOutputBytes {
            call_id: call_id.clone(),
            name: "bash".into(),
            text: "\u{fffd}".repeat(first.len()),
            bytes: first.clone(),
        })
        .unwrap();
    let mut first_chunk = false;
    let mut first_snapshot = false;
    let mut first_content = false;
    while !first_chunk || !first_snapshot || !first_content {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(15), client.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let frame: Value = serde_json::from_str(&line).unwrap();
        let update = &frame["params"]["update"];
        if update["sessionUpdate"] == "terminal_output_chunk" {
            first_chunk |= update["data"].as_str().is_some_and(|data| {
                base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .is_ok_and(|bytes| bytes == first)
            });
        }
        if update["sessionUpdate"] == "terminal_update" {
            first_snapshot |= update["output"]["data"].as_str().is_some_and(|data| {
                base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .is_ok_and(|bytes| bytes == first)
            });
        }
        first_content |= update["sessionUpdate"] == "tool_call_content_chunk"
            && update["toolCallId"].as_str() == Some(call_id.as_str());
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        while admission.pending_claims_for_test() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("prior gateway events must retire");
    let state = budget.snapshot();
    let pressure = budget
        .try_reserve(0, state.max_bytes - state.bytes - 1_000_000)
        .unwrap();
    let suffix = vec![0, b'\\', 0xff, b'\n'];
    let all_pressure = {
        let cursor = cell.inner.root_cursor.lock().unwrap();
        scoped
            .send(SessionEvent::ToolOutputBytes {
                call_id: call_id.clone(),
                name: "bash".into(),
                text: "\0\\\u{fffd}\n".into(),
                bytes: suffix.clone(),
            })
            .expect("actual gateway admission must accept the bounded source");
        let state = budget.snapshot();
        let all_pressure = budget
            .try_reserve(0, state.max_bytes - state.bytes)
            .unwrap();
        drop(cursor);
        all_pressure
    };
    let expected = [first.as_slice(), suffix.as_slice()].concat();
    let mut saw_suffix = false;
    let mut saw_snapshot = false;
    let mut saw_content = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !saw_suffix || !saw_snapshot || !saw_content {
            let mut line = String::new();
            client.read_line(&mut line).await.unwrap();
            let frame: Value = serde_json::from_str(&line).unwrap();
            let update = &frame["params"]["update"];
            if update["sessionUpdate"] == "terminal_output_chunk" {
                saw_suffix |= update["data"].as_str().is_some_and(|data| {
                    base64::engine::general_purpose::STANDARD
                        .decode(data)
                        .is_ok_and(|bytes| bytes == suffix)
                });
            }
            if update["sessionUpdate"] == "terminal_update" {
                saw_snapshot |= update["output"]["data"].as_str().is_some_and(|data| {
                    base64::engine::general_purpose::STANDARD
                        .decode(data)
                        .is_ok_and(|bytes| bytes == expected)
                });
            }
            saw_content |= update["sessionUpdate"] == "tool_call_content_chunk"
                && update["toolCallId"].as_str() == Some(call_id.as_str());
        }
    })
    .await
    .expect("gateway event pump must physically deliver under full pressure");
    drop((all_pressure, pressure, scoped, sender));
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn root_actual_source_filters_late_and_mismatched_envelopes() {
    let (_home, gateway, cell, driver, _client) = fixture_for(2).await;
    let (sender, mut receiver) = actual_root_channel(&cell, 1);
    let sender = sender.with_policy(shell::EventDeliveryPolicy::Reliable(
        cell.inner.links.content_budget.clone(),
    ));
    assert!(sender.set_turn_generation("old", 10));
    let old = sender.scoped_turn("old", 10);
    sender.set_history_epoch(2);

    assert!(sender.set_turn_generation("current", 11));
    let current = sender.scoped_turn("current", 11);
    current
        .send(SessionEvent::PromptStarted {
            prompt_id: "current".into(),
            text: "CURRENT".into(),
            skill_name: None,
        })
        .unwrap();
    let mut start = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut start).await.unwrap();
    gateway.outbox().barrier(&start.writes).await.unwrap();
    receiver.finish_write_token(start.token.unwrap());
    drop(start);
    for event in [
        SessionEvent::PromptStarted {
            prompt_id: "old".into(),
            text: "LATE_START".into(),
            skill_name: None,
        },
        SessionEvent::TextDelta {
            text: "LATE_BODY".into(),
        },
        SessionEvent::ToolOutputDelta {
            call_id: "unregistered-background".into(),
            name: "bash".into(),
            text: "LATE_TOOL_OUTPUT".into(),
        },
        SessionEvent::TurnEnded {
            report: None,
            prompt_id: "old".into(),
            outcome: TurnOutcome::Cancelled,
        },
    ] {
        old.send(event).unwrap();
        let mut late = actual_root_packet(&mut receiver).await;
        admit_actual_root(&cell, &mut late).await.unwrap();
        assert!(
            late.writes.is_empty(),
            "late source cannot write or relabel the current foreground"
        );
        assert_eq!(
            cell.inner
                .history_turn
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .value,
            "current"
        );
        assert_eq!(cell.inner.history_epoch.load(Ordering::SeqCst), 2);
        receiver.finish_write_token(late.token.unwrap());
    }
    let mut forged = current
        .display_id(protocol::DisplayKind::Assistant)
        .unwrap();
    forged.source.owner.turn_id = Some("other-turn".into());
    forged
        .sender
        .send(SessionEvent::DisplayStarted {
            id: forged.id,
            kind: protocol::DisplayKind::Assistant,
            source: forged.source,
        })
        .unwrap();
    drop(forged.reservation);
    let mut forged = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut forged).await.unwrap();
    assert!(
        cell.inner.history_displays.lock().unwrap().0.is_none(),
        "DTO and actual token source must agree before history mutation"
    );
    receiver.finish_write_token(forged.token.unwrap());
    drop((forged, current, old, sender, receiver));
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn root_actual_prepare_retry_does_not_duplicate_neutral_summary() {
    let (_home, gateway, cell, driver, _client) = fixture_for(1).await;
    let (sender, mut receiver) = actual_root_channel(&cell, 0);
    let display = sender
        .display_id(protocol::DisplayKind::Compaction)
        .unwrap();
    let id = display.id.clone();
    display
        .sender
        .send(SessionEvent::CompactionStarted {
            id: display.id,
            source: display.source,
            epoch: 0,
        })
        .unwrap();
    drop(display.reservation);
    let mut start = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut start).await.unwrap();
    receiver.finish_write_token(start.token.unwrap());
    drop(start);
    sender
        .send(SessionEvent::CompactionSummary {
            id: id.clone(),
            text: "EXACT_SUMMARY".into(),
            op: shell::CompactionSummaryOp::Replace,
            epoch: 0,
        })
        .unwrap();
    let mut summary = actual_root_packet(&mut receiver).await;
    sender
        .send(SessionEvent::CompactionSummary {
            id: id.clone(),
            text: "NEXT_SUMMARY".into(),
            op: shell::CompactionSummaryOp::Replace,
            epoch: 0,
        })
        .unwrap();
    let mut second_summary = actual_root_packet(&mut receiver).await;
    let budget = cell.inner.links.content_budget.clone();
    let state = budget.snapshot();
    let pressure = budget
        .try_reserve(state.max_items - state.items - 1, 0)
        .unwrap();
    assert!(
        admit_actual_root(&cell, &mut summary).await.is_err(),
        "neutral body succeeds before independent fallback allocation fails"
    );
    assert_eq!(
        cell.inner.pending_neutral.lock().unwrap()[&id].parts.len(),
        1
    );
    drop(pressure);
    assert!(
        admit_actual_root(&cell, &mut second_summary).await.is_err(),
        "another actual token cannot mutate the group while the first prepare substage is pending"
    );
    assert_eq!(
        cell.inner.pending_neutral.lock().unwrap()[&id].parts.len(),
        1
    );
    admit_actual_root(&cell, &mut summary).await.unwrap();
    assert_eq!(
        cell.inner.pending_neutral.lock().unwrap()[&id].parts.len(),
        1,
        "same actual token retry must not push its neutral body a second time"
    );
    receiver.finish_write_token(summary.token.unwrap());
    admit_actual_root(&cell, &mut second_summary).await.unwrap();
    assert_eq!(
        cell.inner.pending_neutral.lock().unwrap()[&id].parts.len(),
        2
    );
    receiver.finish_write_token(second_summary.token.unwrap());
    // This private fixture has a separate admission from the root translator.
    // Use a reliable, globally funded finish; production uses one shared admission.
    let sender = sender.with_policy(shell::EventDeliveryPolicy::Reliable(budget.clone()));
    sender
        .send(SessionEvent::CompactionFinished {
            id: id.clone(),
            status: shell::CompactionTerminal::Completed,
            error: None,
            epoch: 0,
        })
        .unwrap();
    let mut finish = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut finish).await.unwrap();
    gateway.outbox().barrier(&finish.writes).await.unwrap();
    receiver.finish_write_token(finish.token.unwrap());
    let journal = chat::ProjectionJournal::open(&cell.handle().session_path()).unwrap();
    let rows = journal.snapshot().await.unwrap();
    assert_eq!(
        rows.iter()
            .filter(|row| row.payload["neutralCompaction"]["text"] == "EXACT_SUMMARY")
            .count(),
        1
    );
    assert_eq!(
        rows.iter()
            .filter(|row| row.payload["neutralCompaction"]["text"] == "NEXT_SUMMARY")
            .count(),
        1
    );
    drop((finish, summary, second_summary, sender, receiver));
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn root_actual_fallback_drain_is_bound_to_exact_token() {
    let (_home, gateway, cell, driver, _client) = fixture_for(1).await;
    let (sender, mut receiver) = actual_root_channel(&cell, 0);
    let sender = sender.with_policy(shell::EventDeliveryPolicy::Reliable(
        cell.inner.links.content_budget.clone(),
    ));
    let display = sender.display_id(protocol::DisplayKind::Assistant).unwrap();
    let sender = display.sender;
    drop(display.reservation);
    sender.send(SessionEvent::ImagesOmitted).unwrap();
    sender.send(SessionEvent::ImagesOmitted).unwrap();
    let mut first = actual_root_packet(&mut receiver).await;
    let mut second = actual_root_packet(&mut receiver).await;
    assert_ne!(first.token, second.token);
    assert_eq!(
        first.source.as_ref().unwrap().display_source(),
        second.source.as_ref().unwrap().display_source()
    );
    crate::projection::fail_next_fallback_commits(&cell.handle().session_path(), 1);
    assert!(admit_actual_root(&cell, &mut first).await.is_err());
    let first_id = cell
        .inner
        .pending_fallback
        .lock()
        .unwrap()
        .front()
        .unwrap()
        .id
        .clone();
    admit_actual_root(&cell, &mut second).await.unwrap();
    assert_eq!(
        second.writes.len(),
        1,
        "a second same-kind/source token owns only its own fallback"
    );
    assert_eq!(
        cell.inner
            .pending_fallback
            .lock()
            .unwrap()
            .front()
            .unwrap()
            .id,
        first_id
    );
    admit_actual_root(&cell, &mut first).await.unwrap();
    assert_eq!(first.writes.len(), 1);
    assert!(cell.inner.pending_fallback.lock().unwrap().is_empty());
    let mut writes = first.writes.clone();
    writes.extend_from_slice(&second.writes);
    gateway.outbox().barrier(&writes).await.unwrap();
    receiver.finish_write_token(first.token.unwrap());
    receiver.finish_write_token(second.token.unwrap());
    drop((first, second, sender, receiver));
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn root_actual_cursor_commits_only_after_complete_outbound_admission() {
    let (_home, gateway, cell, driver, _client) = fixture_for(2).await;
    let (sender, mut receiver) = actual_root_channel(&cell, 3);
    let sender = sender.with_policy(shell::EventDeliveryPolicy::Reliable(
        cell.inner.links.content_budget.clone(),
    ));
    assert!(sender.set_turn_generation("boundary", 20));
    let scoped = sender.scoped_turn("boundary", 20);
    scoped
        .send(SessionEvent::PromptStarted {
            prompt_id: "boundary".into(),
            text: "BOUNDARY".into(),
            skill_name: None,
        })
        .unwrap();
    let mut start = actual_root_packet(&mut receiver).await;
    let mut reserved = Vec::new();
    while let Ok(ticket) = gateway
        .outbox()
        .enqueue(crate::OutboundAction::notification(
            "session/update",
            serde_json::json!({"update":{"sessionUpdate":"agent_message_chunk"}}),
        ))
    {
        reserved.push(ticket);
    }
    gateway.outbox().release_unsent(reserved.pop().unwrap());
    assert!(admit_actual_root(&cell, &mut start).await.is_err());
    assert_eq!(start.writes.len(), 1);
    assert!(
        cell.inner.root_cursor.lock().unwrap().started.is_none(),
        "a written prefix cannot commit the source start"
    );
    scoped
        .send(SessionEvent::PromptStarted {
            prompt_id: "boundary".into(),
            text: "OTHER_TOKEN".into(),
            skill_name: None,
        })
        .unwrap();
    let mut other = actual_root_packet(&mut receiver).await;
    assert_ne!(start.token, other.token);
    assert!(
        admit_actual_root(&cell, &mut other).await.is_err(),
        "same source/kind cannot borrow an unfinished token's boundary"
    );
    assert!(other.writes.is_empty());
    for ticket in reserved {
        gateway.outbox().release_unsent(ticket);
    }
    admit_actual_root(&cell, &mut start).await.unwrap();
    assert_eq!(
        start.writes.len(),
        2,
        "only the original state-update suffix resumes"
    );
    gateway.outbox().barrier(&start.writes).await.unwrap();
    admit_actual_root(&cell, &mut other).await.unwrap();
    assert!(
        other.writes.is_empty(),
        "a new token cannot replay the committed start"
    );
    receiver.finish_write_token(start.token.unwrap());
    receiver.finish_write_token(other.token.unwrap());
    let mut reserved = Vec::new();
    while let Ok(ticket) = gateway
        .outbox()
        .enqueue(crate::OutboundAction::notification(
            "session/update",
            serde_json::json!({"update":{"sessionUpdate":"state_update","state":"idle"}}),
        ))
    {
        reserved.push(ticket);
    }
    scoped
        .send(SessionEvent::TurnEnded {
            report: None,
            prompt_id: "boundary".into(),
            outcome: TurnOutcome::Cancelled,
        })
        .unwrap();
    let mut terminal = actual_root_packet(&mut receiver).await;
    assert!(admit_actual_root(&cell, &mut terminal).await.is_err());
    assert!(
        !cell.inner.root_cursor.lock().unwrap().closed,
        "rejected terminal output cannot close its source"
    );
    for ticket in reserved {
        gateway.outbox().release_unsent(ticket);
    }
    admit_actual_root(&cell, &mut terminal).await.unwrap();
    assert_eq!(terminal.writes.len(), 1);
    gateway.outbox().barrier(&terminal.writes).await.unwrap();
    assert!(cell.inner.root_cursor.lock().unwrap().closed);
    scoped
        .send(SessionEvent::TextDelta {
            text: "AFTER_CLOSED".into(),
        })
        .unwrap();
    let mut late = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut late).await.unwrap();
    assert!(late.writes.is_empty());
    scoped
        .send(SessionEvent::HistoryPosition {
            before_assistant_ordinal: 999,
        })
        .unwrap();
    let mut position = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut position).await.unwrap();
    assert_eq!(
        cell.inner.history_before_assistant.load(Ordering::SeqCst),
        0,
        "a closed source cannot change the identity of a future history row"
    );
    receiver.finish_write_token(position.token.unwrap());
    receiver.finish_write_token(terminal.token.unwrap());
    receiver.finish_write_token(late.token.unwrap());
    drop((
        position, start, other, terminal, late, scoped, sender, receiver,
    ));
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn route_usage_outbound_rejection_preserves_state_and_original_packet_on_retry() {
    check_root_usage_outbound_rejection(true).await;
}

#[tokio::test]
async fn pc_observe_ordinary_usage_outbound_rejection() {
    check_root_usage_outbound_rejection(false).await;
}

async fn check_root_usage_outbound_rejection(routed: bool) {
    for version in [1, 2] {
        let (_home, gateway, cell, driver, mut client) =
            tokio::time::timeout(Duration::from_secs(10), fixture_for(version))
                .await
                .expect("fixture deadline");
        let outcome = tokio::time::timeout(Duration::from_secs(20), std::panic::AssertUnwindSafe(async {
        let (sender, mut receiver) = actual_root_channel(&cell, 0);
        let start = gateway.peer().notify("session/update", serde_json::json!({
            "sessionId": cell.native_id(),
            "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "route-test-start" } }
        })).unwrap();
        gateway.outbox().barrier(&[start]).await.unwrap();
        use tokio::io::AsyncBufReadExt;
        loop {
            let mut line = String::new();
            assert!(matches!(client.read_line(&mut line).await, Ok(n) if n > 0));
            let frame: Value = serde_json::from_str(&line).unwrap();
            if frame["method"] == "session/update"
                && frame["params"]["update"]["content"]["text"] == "route-test-start"
            { break; }
        }
        let window = || SessionEvent::ModelWindows {
            context_window: 100,
            context_window_known: true,
            max_completion_tokens: 32,
        };
        sender.send(window()).unwrap();
        let mut first = actual_root_packet(&mut receiver).await;
        admit_actual_root(&cell, &mut first).await.unwrap();
        receiver.finish_write_token(first.token.unwrap());
        let old_cache = shell::CacheUsageSnapshot {
            last_input_tokens: Some(40), last_cached_input_tokens: Some(10),
            total_input_tokens: 40, total_cached_input_tokens: 10,
            ..Default::default()
        };
        sender.send(old_cache.event(40)).unwrap();
        let mut old = actual_root_packet(&mut receiver).await;
        admit_actual_root(&cell, &mut old).await.unwrap();
        gateway.outbox().barrier(&old.writes).await.unwrap();
        receiver.finish_write_token(old.token.unwrap());

        if routed {
            sender.send(window()).unwrap();
            let mut route_window = actual_root_packet(&mut receiver).await;
            route_window.set_usage_origin(Some(shell::session::RouteUsageOrigin::Window));
            admit_actual_root(&cell, &mut route_window).await.unwrap();
            assert!(route_window.writes.is_empty());
            receiver.finish_write_token(route_window.token.unwrap());
        }
        let next_cache = shell::CacheUsageSnapshot {
            last_input_tokens: Some(51), last_cached_input_tokens: Some(7),
            total_input_tokens: 91, total_cached_input_tokens: 17,
            ..Default::default()
        };
        sender.send(next_cache.event(51)).unwrap();
        let mut route_usage = actual_root_packet(&mut receiver).await;
        if routed {
            route_usage.set_usage_origin(Some(shell::session::RouteUsageOrigin::Usage { context_window: 100 }));
        }
        let original_token = route_usage.token;
        let before = cell.observability();
        assert_eq!(before.cache_usage(), old_cache);
        let reserved = RouteTestReservations::saturate(gateway.outbox());
        assert!(admit_actual_root(&cell, &mut route_usage).await.is_err());
        assert_eq!(route_usage.token, original_token);
        assert!(route_usage.writes.is_empty());
        assert!(route_usage.root_updates.is_some(), "failure must follow route preparation");
        assert_eq!(cell.observability().cache_usage(), old_cache, "rejected ordinary or route usage must keep the last admitted cache reading");
        if routed {
            assert_eq!(cell.observability(), before, "rejected route usage must not commit pairing state");
        }
        drop(reserved);
        admit_actual_root(&cell, &mut route_usage).await.unwrap();
        assert_eq!(route_usage.token, original_token);
        assert_eq!(route_usage.writes.len(), 1);
        gateway.outbox().barrier(&route_usage.writes).await.unwrap();
        let end = gateway.peer().notify("session/update", serde_json::json!({
            "sessionId": cell.native_id(),
            "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "route-test-end" } }
        })).unwrap();
        gateway.outbox().barrier(&[end]).await.unwrap();
        let pairs = tokio::time::timeout(Duration::from_secs(3), async {
            let mut pairs = Vec::new();
            loop {
                let mut line = String::new();
                assert!(matches!(client.read_line(&mut line).await, Ok(n) if n > 0));
                let frame: Value = serde_json::from_str(&line).unwrap();
                if frame["method"] == "session/update"
                    && frame["params"]["update"]["content"]["text"] == "route-test-end"
                { return pairs; }
                let update = &frame["params"]["update"];
                if frame["method"] == "session/update"
                    && update["sessionUpdate"] == "usage_update"
                {
                    let pair = (update["used"].as_u64().unwrap(), update["size"].as_u64().unwrap());
                    pairs.push(pair);
                }
            }
        }).await.expect("route usage retry wire deadline");
        assert_eq!(pairs, [(40, 100), (51, 100)]);
        assert_eq!(cell.observability().cache_usage(), next_cache);
        assert_ne!(cell.observability(), before, "successful retry must commit fresh usage");
        receiver.finish_write_token(route_usage.token.unwrap());
        drop((first, old, route_usage, sender, receiver));
        }).catch_unwind()).await;
        route_test_cleanup(&gateway, &cell, driver, outcome).await;
    }
}

#[tokio::test]
async fn route_window_journal_failure_preserves_state_until_retry() {
    for version in [1, 2] {
        let (_home, gateway, cell, driver, _client) =
            tokio::time::timeout(Duration::from_secs(10), fixture_for(version))
                .await
                .expect("fixture deadline");
        let outcome = tokio::time::timeout(Duration::from_secs(20), std::panic::AssertUnwindSafe(async {
            let (sender, mut receiver) = actual_root_channel(&cell, 0);
            let window = || SessionEvent::ModelWindows {
                context_window: 100,
                context_window_known: true,
                max_completion_tokens: 32,
            };
            sender.send(window()).unwrap();
            let mut first = actual_root_packet(&mut receiver).await;
            admit_actual_root(&cell, &mut first).await.unwrap();
            receiver.finish_write_token(first.token.unwrap());
            sender.send(shell::CacheUsageSnapshot::default().event(40)).unwrap();
            let mut used = actual_root_packet(&mut receiver).await;
            admit_actual_root(&cell, &mut used).await.unwrap();
            gateway.outbox().barrier(&used.writes).await.unwrap();
            receiver.finish_write_token(used.token.unwrap());
            assert!(flush_pending_journal(&cell.inner));
            let flavor = if version == 1 { crate::ProtocolFlavor::V1 } else { crate::ProtocolFlavor::V2 };
            let prepared = prepare_public_journal(&cell.inner, flavor, None, &serde_json::json!({
                "sessionUpdate":"agent_message_chunk", "content":{"type":"text","text":"route journal fixture"}
            })).unwrap();
            prepared.commit(&cell.inner);
            let session_path = cell.handle().session_path();
            let _fault = RouteTestJournalFault(session_path.clone());
            crate::projection::fail_next_journal_appends(&session_path, 1);
            sender.send(window()).unwrap();
            let mut route = actual_root_packet(&mut receiver).await;
            route.set_usage_origin(Some(shell::session::RouteUsageOrigin::Window));
            let token = route.token;
            let before = cell.observability();
            assert!(admit_actual_root(&cell, &mut route).await.is_err());
            assert!(route.root_updates.is_some(), "journal fault must follow preparation");
            assert!(route.writes.is_empty());
            assert_eq!(cell.observability(), before);
            assert_eq!(route.token, token);
            admit_actual_root(&cell, &mut route).await.unwrap();
            assert_ne!(cell.observability(), before);
            assert!(route.writes.is_empty());
            receiver.finish_write_token(token.unwrap());
            drop((first, used, route, sender, receiver));
        }).catch_unwind()).await;
        route_test_cleanup(&gateway, &cell, driver, outcome).await;
    }
}

#[tokio::test]
async fn root_translation_preflight_failure_can_retry_without_retranslation() {
    let (_home, gateway, cell, driver, _client) = fixture_for(2).await;
    let source = protocol::DisplaySource {
        owner: crate::factory::execution_owner(cell.native_id()),
        history_epoch: 0,
    };
    let mut old = DequeuedEvent::new(
        SessionEvent::DisplayStarted {
            id: "p".repeat(128 * 1024),
            kind: protocol::DisplayKind::Assistant,
            source: source.clone(),
        },
        None,
        None,
        None,
        None,
    );
    admit_root_envelope(&cell.inner, &mut old).await.unwrap();
    drop(old);
    let mut next = DequeuedEvent::new(
        SessionEvent::DisplayStarted {
            id: "tiny-next".into(),
            kind: protocol::DisplayKind::Assistant,
            source,
        },
        None,
        None,
        None,
        None,
    );
    let budget = cell.inner.links.content_budget.clone();
    let state = budget.snapshot();
    let pressure = budget
        .try_reserve(0, state.max_bytes - state.bytes - 16 * 1024)
        .unwrap();
    let error = admit_root_envelope(&cell.inner, &mut next)
        .await
        .unwrap_err();
    assert_eq!(
        error.message, "retained projection budget exhausted",
        "target a preflight failure before translator mutation"
    );
    drop(pressure);
    admit_root_envelope(&cell.inner, &mut next)
        .await
        .expect("released quota must permit the original safe preflight to retry");
    let mut text = DequeuedEvent::new(
        SessionEvent::TextDelta {
            text: "AFTER_SAFE_PREFLIGHT".into(),
        },
        None,
        None,
        None,
        None,
    );
    admit_root_envelope(&cell.inner, &mut text).await.unwrap();
    assert_eq!(text.writes.len(), 1);
    gateway.outbox().barrier(&text.writes).await.unwrap();
    drop((next, text));
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn root_actual_operation_epoch_advance_keeps_original_completion_source() {
    let (_home, gateway, cell, driver, _client) = fixture_for(2).await;
    let (sender, mut receiver) = actual_root_channel(&cell, 0);
    let sender = sender.with_policy(shell::EventDeliveryPolicy::Reliable(
        cell.inner.links.content_budget.clone(),
    ));
    assert!(sender.set_turn_generation("rewrite", 30));
    let original = sender.scoped_turn("rewrite", 30);
    original
        .send(SessionEvent::PromptStarted {
            prompt_id: "rewrite".into(),
            text: "REWRITE".into(),
            skill_name: None,
        })
        .unwrap();
    let mut start = actual_root_packet(&mut receiver).await;
    let completion_source = start.source.clone().unwrap();
    admit_actual_root(&cell, &mut start).await.unwrap();
    gateway.outbox().barrier(&start.writes).await.unwrap();
    receiver.finish_write_token(start.token.unwrap());
    drop(start);
    let display = original
        .display_id(protocol::DisplayKind::Compaction)
        .unwrap();
    let id = display.id.clone();
    display
        .sender
        .send(SessionEvent::CompactionStarted {
            id: display.id,
            source: display.source,
            epoch: 0,
        })
        .unwrap();
    drop(display.reservation);
    let mut compact = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut compact).await.unwrap();
    receiver.finish_write_token(compact.token.unwrap());
    drop(compact);
    sender.set_history_epoch(1);
    for event in [
        SessionEvent::CompactionSummary {
            id: id.clone(),
            text: "AFTER_REWRITE".into(),
            op: shell::CompactionSummaryOp::Replace,
            epoch: 1,
        },
        SessionEvent::CompactionFinished {
            id,
            status: shell::CompactionTerminal::Completed,
            error: None,
            epoch: 1,
        },
    ] {
        original.send(event).unwrap();
        let mut packet = actual_root_packet(&mut receiver).await;
        assert_eq!(
            packet
                .source
                .as_ref()
                .unwrap()
                .display_source()
                .history_epoch,
            1
        );
        admit_actual_root(&cell, &mut packet).await.unwrap();
        assert!(
            !packet.root_rejected,
            "same operation compaction crosses its actual rewrite epoch"
        );
        gateway.outbox().barrier(&packet.writes).await.unwrap();
        receiver.finish_write_token(packet.token.unwrap());
    }
    let display = original
        .display_id(protocol::DisplayKind::Assistant)
        .unwrap();
    let display_id = display.id.clone();
    assert_eq!(display.source.history_epoch, 1);
    display
        .sender
        .send(SessionEvent::DisplayStarted {
            id: display.id,
            kind: protocol::DisplayKind::Assistant,
            source: display.source,
        })
        .unwrap();
    drop(display.reservation);
    let mut display = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut display).await.unwrap();
    receiver.finish_write_token(display.token.unwrap());
    drop(display);
    original
        .send(SessionEvent::TurnEnded {
            report: None,
            prompt_id: "rewrite".into(),
            outcome: TurnOutcome::Cancelled,
        })
        .unwrap();
    let mut terminal = actual_root_packet(&mut receiver).await;
    assert_eq!(
        terminal.source.as_ref().unwrap().display_source(),
        completion_source.display_source()
    );
    assert_eq!(
        terminal
            .source
            .as_ref()
            .unwrap()
            .display_source()
            .history_epoch,
        0
    );
    admit_actual_root(&cell, &mut terminal).await.unwrap();
    assert!(
        !terminal.root_rejected,
        "accepted completion retains its original slot epoch"
    );
    assert_eq!(terminal.writes.len(), 1);
    gateway.outbox().barrier(&terminal.writes).await.unwrap();
    assert!(cell.inner.root_cursor.lock().unwrap().closed);
    assert_eq!(cell.inner.history_epoch.load(Ordering::SeqCst), 1);
    assert_eq!(
        cell.inner
            .history_displays
            .lock()
            .unwrap()
            .0
            .as_ref()
            .unwrap()
            .value,
        display_id
    );
    receiver.finish_write_token(terminal.token.unwrap());
    drop(terminal);
    assert!(sender.set_turn_generation("new-running", 31));
    let current = sender.scoped_turn("new-running", 31);
    current
        .send(SessionEvent::PromptStarted {
            prompt_id: "new-running".into(),
            text: "NEW_RUNNING".into(),
            skill_name: None,
        })
        .unwrap();
    let mut new_start = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut new_start).await.unwrap();
    gateway.outbox().barrier(&new_start.writes).await.unwrap();
    receiver.finish_write_token(new_start.token.unwrap());
    original
        .send(SessionEvent::TurnEnded {
            report: None,
            prompt_id: "rewrite".into(),
            outcome: TurnOutcome::Cancelled,
        })
        .unwrap();
    let mut old_terminal = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut old_terminal).await.unwrap();
    assert!(old_terminal.writes.is_empty());
    assert!(!cell.inner.root_cursor.lock().unwrap().closed);
    assert_eq!(cell.inner.history_epoch.load(Ordering::SeqCst), 1);
    assert_eq!(
        cell.inner
            .history_turn
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .value,
        "new-running"
    );
    receiver.finish_write_token(old_terminal.token.unwrap());
    drop((
        completion_source,
        new_start,
        old_terminal,
        original,
        current,
        sender,
        receiver,
    ));
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn root_actual_before_start_and_controls_need_no_new_content_credit() {
    let (_home, gateway, cell, driver, _client) = fixture_for(2).await;
    let (sender, mut receiver) = actual_root_channel(&cell, 0);
    let budget = cell.inner.links.content_budget.clone();
    let sender = sender.with_policy(shell::EventDeliveryPolicy::Reliable(budget.clone()));
    assert!(sender.set_turn_generation("queued-before-start", 40));
    let queued = sender.scoped_turn("queued-before-start", 40);
    sender.set_history_epoch(1);
    assert!(sender.set_turn_generation("running", 41));
    let running = sender.scoped_turn("running", 41);
    running
        .send(SessionEvent::PromptStarted {
            prompt_id: "running".into(),
            text: "RUNNING".into(),
            skill_name: None,
        })
        .unwrap();
    let mut start = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut start).await.unwrap();
    gateway.outbox().barrier(&start.writes).await.unwrap();
    receiver.finish_write_token(start.token.unwrap());
    drop(start);
    for (bytes_full, items_full) in [(true, false), (false, true), (true, true)] {
        for outcome in [
            TurnOutcome::Error {
                message: "BEFORE_START_ERROR".into(),
            },
            TurnOutcome::Cancelled,
        ] {
            queued
                .send(SessionEvent::PromptCompletedBeforeStart {
                    prompt_id: "queued-before-start".into(),
                    outcome,
                    report_idle: false,
                })
                .unwrap();
            let mut packet = actual_root_packet(&mut receiver).await;
            let state = budget.snapshot();
            let pressure = budget
                .try_reserve(
                    if items_full {
                        state.max_items - state.items
                    } else {
                        0
                    },
                    if bytes_full {
                        state.max_bytes - state.bytes
                    } else {
                        0
                    },
                )
                .unwrap();
            let full = budget.snapshot();
            admit_actual_root(&cell, &mut packet).await.unwrap();
            assert!(
                !packet.root_rejected,
                "an accepted neutral before-start terminal still settles independently"
            );
            assert!(packet.writes.is_empty());
            assert_eq!(budget.snapshot(), full);
            assert_eq!(
                cell.inner
                    .history_turn
                    .lock()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .value,
                "running"
            );
            assert_eq!(cell.inner.history_epoch.load(Ordering::SeqCst), 1);
            assert!(!cell.inner.root_cursor.lock().unwrap().closed);
            drop(pressure);
            receiver.finish_write_token(packet.token.unwrap());
        }
        running
            .send(SessionEvent::HistoryPosition {
                before_assistant_ordinal: 17,
            })
            .unwrap();
        let mut packet = actual_root_packet(&mut receiver).await;
        let state = budget.snapshot();
        let pressure = budget
            .try_reserve(
                if items_full {
                    state.max_items - state.items
                } else {
                    0
                },
                if bytes_full {
                    state.max_bytes - state.bytes
                } else {
                    0
                },
            )
            .unwrap();
        let full = budget.snapshot();
        admit_actual_root(&cell, &mut packet).await.unwrap();
        assert_eq!(budget.snapshot(), full);
        assert_eq!(
            cell.inner.history_before_assistant.load(Ordering::SeqCst),
            17
        );
        drop(pressure);
        receiver.finish_write_token(packet.token.unwrap());
    }
    drop((queued, running, sender, receiver));
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn root_actual_body_transaction_prevents_new_turn_overtake() {
    let (_home, gateway, cell, driver, _client) = fixture_for(2).await;
    let (sender, mut receiver) = actual_root_channel(&cell, 0);
    let budget = cell.inner.links.content_budget.clone();
    let sender = sender.with_policy(shell::EventDeliveryPolicy::Reliable(budget.clone()));
    assert!(sender.set_turn_generation("first-body", 50));
    let first = sender.scoped_turn("first-body", 50);
    first
        .send(SessionEvent::PromptStarted {
            prompt_id: "first-body".into(),
            text: "FIRST_BODY".into(),
            skill_name: None,
        })
        .unwrap();
    let mut start = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut start).await.unwrap();
    gateway.outbox().barrier(&start.writes).await.unwrap();
    receiver.finish_write_token(start.token.unwrap());
    drop(start);
    first
        .send(SessionEvent::TextDelta {
            text: "ORIGINAL_BODY".into(),
        })
        .unwrap();
    let mut body = actual_root_packet(&mut receiver).await;
    let state = budget.snapshot();
    let pressure = budget
        .try_reserve(0, state.max_bytes - state.bytes)
        .unwrap();
    assert!(admit_actual_root(&cell, &mut body).await.is_err());
    assert!(
        body.root_updates.is_none(),
        "the stateful translator has not run yet"
    );
    drop(pressure);
    sender.set_history_epoch(1);
    assert!(sender.set_turn_generation("next-body", 51));
    let next = sender.scoped_turn("next-body", 51);
    next.send(SessionEvent::PromptStarted {
        prompt_id: "next-body".into(),
        text: "NEXT_BODY".into(),
        skill_name: None,
    })
    .unwrap();
    let mut next_start = actual_root_packet(&mut receiver).await;
    assert!(
        admit_actual_root(&cell, &mut next_start).await.is_err(),
        "a newer start cannot overtake an exact foreground token waiting before stateful translation"
    );
    assert!(next_start.writes.is_empty());
    admit_actual_root(&cell, &mut body).await.unwrap();
    assert_eq!(body.writes.len(), 1);
    gateway.outbox().barrier(&body.writes).await.unwrap();
    admit_actual_root(&cell, &mut next_start).await.unwrap();
    gateway.outbox().barrier(&next_start.writes).await.unwrap();
    receiver.finish_write_token(body.token.unwrap());
    receiver.finish_write_token(next_start.token.unwrap());
    drop((body, next_start, first, next, sender, receiver));
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn root_actual_allocated_source_does_not_roll_back_live_history_epoch() {
    let (_home, gateway, cell, driver, _client) = fixture_for(2).await;
    let (sender, mut receiver) = actual_root_channel(&cell, 0);
    let sender = sender.with_policy(shell::EventDeliveryPolicy::Reliable(
        cell.inner.links.content_budget.clone(),
    ));
    assert!(sender.set_turn_generation("allocated", 60));
    let original = sender.scoped_turn("allocated", 60);
    original
        .send(SessionEvent::PromptStarted {
            prompt_id: "allocated".into(),
            text: "ALLOCATED".into(),
            skill_name: None,
        })
        .unwrap();
    let mut start = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut start).await.unwrap();
    gateway.outbox().barrier(&start.writes).await.unwrap();
    receiver.finish_write_token(start.token.unwrap());
    drop(start);
    let display = original
        .display_id(protocol::DisplayKind::Assistant)
        .unwrap();
    let display_id = display.id.clone();
    display
        .sender
        .send(SessionEvent::DisplayStarted {
            id: display.id,
            kind: protocol::DisplayKind::Assistant,
            source: display.source,
        })
        .unwrap();
    drop(display.reservation);
    let mut display = actual_root_packet(&mut receiver).await;
    cell.set_history_epoch(1); // Real native rewrite completion publishes its newer epoch.
    admit_actual_root(&cell, &mut display).await.unwrap();
    assert!(
        !display.root_rejected,
        "the allocated DTO keeps its real source"
    );
    assert_eq!(
        cell.inner.history_epoch.load(Ordering::SeqCst),
        1,
        "accepting an original allocated source cannot roll back the live epoch"
    );
    receiver.finish_write_token(display.token.unwrap());
    original
        .send(SessionEvent::TextDelta {
            text: "FROZEN_EPOCH_BODY".into(),
        })
        .unwrap();
    let mut body = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut body).await.unwrap();
    gateway.outbox().barrier(&body.writes).await.unwrap();
    let rows = chat::ProjectionJournal::open(&cell.handle().session_path())
        .unwrap()
        .snapshot()
        .await
        .unwrap();
    let row = rows
        .iter()
        .find(|row| row.payload.to_string().contains("FROZEN_EPOCH_BODY"))
        .unwrap();
    assert_eq!(
        row.source.history_epoch, 0,
        "journal the exact token source, not the latest mutable session epoch"
    );
    assert_eq!(row.source.owner.turn_id.as_deref(), Some("allocated"));
    assert_eq!(row.payload["displayId"], display_id);
    receiver.finish_write_token(body.token.unwrap());
    drop((display, body, original, sender, receiver));
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn root_actual_sdk_local_commands_use_distinct_nonzero_generation() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let (_home, gateway, cell, driver, mut client) = fixture_for(2).await;
    let mut previous_generation = 0;
    for id in ["first-local", "second-local"] {
        let request = serde_json::json!({"jsonrpc":"2.0","id":id,"method":"session/prompt",
            "params":{"sessionId":cell.native_id(),"prompt":[{"type":"text","text":"/help"}]}});
        client
            .get_mut()
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let mut line = String::new();
                client.read_line(&mut line).await.unwrap();
                let frame: Value = serde_json::from_str(&line).unwrap();
                if frame["params"]["update"]["state"] == "idle" {
                    break;
                }
            }
        })
        .await
        .expect("actual local command must reach idle through its real token/source");
        let cursor = cell.inner.root_cursor.lock().unwrap();
        let started = cursor.started.as_ref().expect("actual started source");
        assert!(
            started.generation() > previous_generation,
            "local command has its own actual generation, never zero or a prior turn's generation"
        );
        assert!(cursor.closed);
        assert_eq!(started.display_source().owner.session_id, cell.native_id());
        previous_generation = started.generation();
    }
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn root_actual_idle_global_updates_survive_closed_foreground_source() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    for version in [1, 2] {
        let (_home, gateway, cell, driver, mut client) = fixture_for(version).await;
        let request = serde_json::json!({"jsonrpc":"2.0","id":"idle-source","method":"session/prompt",
            "params":{"sessionId":cell.native_id(),"prompt":[{"type":"text","text":"/help"}]}});
        client
            .get_mut()
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let mut line = String::new();
                client.read_line(&mut line).await.unwrap();
                let frame: Value = serde_json::from_str(&line).unwrap();
                if (version == 1 && frame["id"] == "idle-source")
                    || (version == 2 && frame["params"]["update"]["state"] == "idle")
                {
                    break;
                }
            }
        })
        .await
        .unwrap();
        assert!(cell.inner.root_cursor.lock().unwrap().closed);
        let sender = cell.handle().frozen_event_sender_for_test().unwrap();
        let turn = cell
            .inner
            .root_cursor
            .lock()
            .unwrap()
            .started
            .as_ref()
            .unwrap()
            .display_source()
            .owner
            .turn_id
            .clone()
            .unwrap();
        sender
            .send(SessionEvent::Notice {
                text: "IDLE_ROUTE_NOTICE".into(),
            })
            .unwrap();
        sender
            .send(SessionEvent::Error {
                message: "IDLE_ROUTE_ERROR".into(),
            })
            .unwrap();
        sender
            .send(SessionEvent::AgentMessageReceived {
                message_id: "child-result".into(),
                sender_path: "/root/build".into(),
                body: String::new(),
                truncated: false,
                is_result: true,
                background_tasks: Some(protocol::BackgroundTaskReport {
                    owner_agent_path: "/root/build".into(),
                    reason: Some(protocol::BackgroundReportReason::MissingReport),
                    ..Default::default()
                }),
            })
            .unwrap();
        sender
            .send(SessionEvent::TextDelta {
                text: "ILLEGAL_CLOSED_BODY".into(),
            })
            .unwrap();
        assert!(
            matches!(
                sender.send(SessionEvent::TurnEnded {
                    report: None,
                    prompt_id: turn.clone(),
                    outcome: TurnOutcome::Cancelled
                }),
                Err(shell::session::SessionSendError::Budget(_))
            ),
            "the real retired completion slot cannot publish another terminal"
        );
        // A last producer-ordered marker proves the earlier events were consumed.
        sender
            .send(shell::CacheUsageSnapshot::default().event(98765))
            .unwrap();
        let mut updates = Vec::new();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let mut line = String::new();
                client.read_line(&mut line).await.unwrap();
                let frame: Value = serde_json::from_str(&line).unwrap();
                let update = frame["params"]["update"].clone();
                let marker = update["sessionUpdate"] == "usage_update" && update["used"] == 98765;
                updates.push(update);
                if marker {
                    break;
                }
            }
        })
        .await
        .expect("actual idle Notice/Error/Usage must survive the last closed foreground source");
        let text = serde_json::to_string(&updates).unwrap();
        assert!(text.contains("IDLE_ROUTE_NOTICE"), "{text}");
        assert!(text.contains("IDLE_ROUTE_ERROR"), "{text}");
        assert_eq!(text.matches("missing_report").count(), 1, "{text}");
        assert!(text.contains("/root/build"), "{text}");
        assert!(
            !text.contains("ILLEGAL_CLOSED_BODY"),
            "an old foreground body remains rejected: {text}"
        );
        assert!(cell.inner.root_cursor.lock().unwrap().closed);
        assert_eq!(
            cell.inner
                .history_turn
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .value,
            turn
        );
        if version == 1 {
            let native = std::fs::read_to_string(cell.handle().session_path()).unwrap();
            assert_eq!(
                native.matches("IDLE_ROUTE_NOTICE").count(),
                1,
                "blind v1 notice fallback is committed once to native history"
            );
            assert_eq!(
                native.matches("IDLE_ROUTE_ERROR").count(),
                1,
                "blind v1 error fallback is committed once to native history"
            );
            let ids: Vec<_> = updates
                .iter()
                .filter(|update| update["sessionUpdate"] == "agent_message_chunk")
                .map(|update| update["messageId"].clone())
                .collect();
            assert_eq!(ids.len(), 3);
            assert_ne!(ids[0], ids[1]);
            assert_ne!(ids[2], ids[0]);
            assert_ne!(ids[2], ids[1]);
            assert!(!native.contains("missing_report"), "{native}");
        }
        drop(sender);
        gateway.lifecycle().close(&cell.native_id()).await.unwrap();
        driver.abort();
    }
}

#[tokio::test]
async fn root_actual_rejected_prepare_token_does_not_poison_original_group() {
    let (_home, gateway, cell, driver, _client) = fixture_for(1).await;
    let (sender, mut receiver) = actual_root_channel(&cell, 0);
    let display = sender
        .display_id(protocol::DisplayKind::Compaction)
        .unwrap();
    let id = display.id.clone();
    let event = SessionEvent::CompactionStarted {
        id: display.id,
        source: display.source,
        epoch: 0,
    };
    display.sender.send(event.clone()).unwrap();
    drop(display.reservation);
    let mut start = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut start).await.unwrap();
    receiver.finish_write_token(start.token.unwrap());
    sender.send(event).unwrap();
    let mut rejected = actual_root_packet(&mut receiver).await;
    assert!(
        admit_actual_root(&cell, &mut rejected).await.is_err(),
        "a different start token cannot reuse the same operation id"
    );
    let sender = sender.with_policy(shell::EventDeliveryPolicy::Reliable(
        cell.inner.links.content_budget.clone(),
    ));
    sender
        .send(SessionEvent::CompactionFinished {
            id,
            status: shell::CompactionTerminal::Completed,
            error: None,
            epoch: 0,
        })
        .unwrap();
    let mut terminal = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut terminal)
        .await
        .expect("rejecting another token cannot steal the original group's prepare ownership");
    gateway.outbox().barrier(&terminal.writes).await.unwrap();
    assert!(cell.inner.pending_neutral.lock().unwrap().is_empty());
    receiver.finish_write_token(rejected.token.unwrap());
    receiver.finish_write_token(terminal.token.unwrap());
    drop((start, rejected, terminal, sender, receiver));
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn root_actual_duplicate_compaction_finish_cannot_repeat_journal_or_fallback() {
    for version in [1, 2] {
        let (_home, gateway, cell, driver, _client) = fixture_for(version).await;
        let (sender, mut receiver) = actual_root_channel(&cell, 0);
        let sender = sender.with_policy(shell::EventDeliveryPolicy::Reliable(
            cell.inner.links.content_budget.clone(),
        ));
        assert!(sender.set_turn_generation("active-compactions", 70));
        let scoped = sender.scoped_turn("active-compactions", 70);
        scoped
            .send(SessionEvent::PromptStarted {
                prompt_id: "active-compactions".into(),
                text: "ACTIVE_COMPACTIONS".into(),
                skill_name: None,
            })
            .unwrap();
        let mut start = actual_root_packet(&mut receiver).await;
        admit_actual_root(&cell, &mut start).await.unwrap();
        gateway.outbox().barrier(&start.writes).await.unwrap();
        receiver.finish_write_token(start.token.unwrap());
        drop(start);
        for sequence in [1, 2] {
            let display = scoped
                .display_id(protocol::DisplayKind::Compaction)
                .unwrap();
            let id = display.id.clone();
            display
                .sender
                .send(SessionEvent::CompactionStarted {
                    id: display.id,
                    source: display.source,
                    epoch: 0,
                })
                .unwrap();
            drop(display.reservation);
            let mut begin = actual_root_packet(&mut receiver).await;
            admit_actual_root(&cell, &mut begin).await.unwrap();
            assert!(
                !begin.root_rejected,
                "a different legitimate compaction id remains admissible"
            );
            gateway.outbox().barrier(&begin.writes).await.unwrap();
            receiver.finish_write_token(begin.token.unwrap());
            drop(begin);
            let terminal = SessionEvent::CompactionFinished {
                id: id.clone(),
                status: shell::CompactionTerminal::Completed,
                error: None,
                epoch: 0,
            };
            scoped.send(terminal.clone()).unwrap();
            let mut finish = actual_root_packet(&mut receiver).await;
            if sequence == 1 {
                let mut reserved = Vec::new();
                while let Ok(ticket) =
                    gateway
                        .outbox()
                        .enqueue(crate::OutboundAction::notification(
                            "session/update",
                            serde_json::json!({"update":{"sessionUpdate":"agent_message_chunk"}}),
                        ))
                {
                    reserved.push(ticket);
                }
                assert!(
                    admit_actual_root(&cell, &mut finish).await.is_err(),
                    "save the same packet after its actual journal/history prefix and rejected wire suffix"
                );
                assert!(finish.root_prepared);
                assert!(
                    cell.inner.pending_neutral.lock().unwrap().contains_key(&id),
                    "the original sealed group remains bound until its full envelope admission"
                );
                for ticket in reserved {
                    gateway.outbox().release_unsent(ticket);
                }
            }
            admit_actual_root(&cell, &mut finish).await.unwrap();
            gateway.outbox().barrier(&finish.writes).await.unwrap();
            receiver.finish_write_token(finish.token.unwrap());
            assert!(
                !cell.inner.root_cursor.lock().unwrap().closed,
                "the enclosing operation is still running"
            );
            let path = cell.handle().session_path();
            let before_rows = chat::ProjectionJournal::open(&path)
                .unwrap()
                .snapshot()
                .await
                .unwrap()
                .len();
            let native_before = std::fs::read_to_string(&path)
                .unwrap()
                .matches("Compaction completed.")
                .count();
            if version == 1 {
                assert_eq!(native_before, sequence);
            }
            scoped.send(terminal).unwrap();
            let mut duplicate = actual_root_packet(&mut receiver).await;
            assert_ne!(finish.token, duplicate.token);
            admit_actual_root(&cell, &mut duplicate).await.unwrap();
            assert!(
                duplicate.writes.is_empty(),
                "another token for an already finished compaction cannot repeat fallback output"
            );
            assert_eq!(
                chat::ProjectionJournal::open(&path)
                    .unwrap()
                    .snapshot()
                    .await
                    .unwrap()
                    .len(),
                before_rows
            );
            assert_eq!(
                std::fs::read_to_string(&path)
                    .unwrap()
                    .matches("Compaction completed.")
                    .count(),
                native_before
            );
            assert!(!cell.inner.root_cursor.lock().unwrap().closed);
            assert!(cell.inner.pending_neutral.lock().unwrap().is_empty());
            receiver.finish_write_token(duplicate.token.unwrap());
            drop((finish, duplicate));
        }
        drop((scoped, sender, receiver));
        gateway.lifecycle().close(&cell.native_id()).await.unwrap();
        driver.abort();
    }
}

#[tokio::test]
async fn native_identity_fallback_live_replay_and_independent_equal_occurrences() {
    for version in [1, 2] {
        let (_home, gateway, cell, driver, _client) = fixture_for(1).await;
        let path = cell.handle().session_path();
        let source = protocol::DisplaySource {
            owner: protocol::ExecutionOwner {
                session_id: cell.native_id(),
                executor_id: Some(cell.native_id()),
                turn_id: Some(String::new()),
            },
            history_epoch: 0,
        };
        let item = protocol::ConversationItem::assistant("Images omitted for this model.", vec![]);
        let protocol::ConversationItem::Assistant(assistant) = item else {
            unreachable!()
        };
        chat::ProjectionJournal::open(&path).unwrap().append_public(protocol::DisplayKind::Assistant, source, serde_json::json!({"nativeProjection":{"kind":"assistant","ordinal":0,"displayId":"orphan-equal-body","digest":chat::assistant_projection_digest(&assistant)}})).unwrap();
        let mut ids = Vec::new();
        for _ in 0..2 {
            queue_notice_fallback(&cell.inner, &SessionEvent::ImagesOmitted).unwrap();
            ids.push(
                cell.inner
                    .pending_fallback
                    .lock()
                    .unwrap()
                    .front()
                    .unwrap()
                    .id
                    .clone(),
            );
            let mut tickets = Vec::new();
            commit_pending_fallbacks(&cell.inner, &mut tickets)
                .await
                .unwrap();
            gateway.outbox().barrier(&tickets).await.unwrap();
        }
        assert_ne!(ids[0], ids[1]);
        assert_eq!(fallback_history_count(&path), 2);
        let flavor = if version == 1 {
            crate::ProtocolFlavor::V1
        } else {
            crate::ProtocolFlavor::V2
        };
        let (snapshot, cap) = crate::history::HistoryProjector::reserve_snapshot(
            cell.handle(),
            &cell.inner.links.content_budget,
        )
        .await
        .unwrap();
        let (updates, _holds) = crate::history::HistoryProjector::project(
            cell.handle(),
            flavor,
            &cell.inner.links.content_budget,
            cap,
        )
        .await
        .unwrap();
        let replay: Vec<_> = updates
            .iter()
            .filter(|row| {
                matches!(
                    row["sessionUpdate"].as_str(),
                    Some("agent_message" | "agent_message_chunk")
                )
            })
            .map(|row| row["messageId"].clone())
            .collect();
        assert_eq!(
            replay,
            ids.iter()
                .map(|id| serde_json::json!(id))
                .collect::<Vec<_>>(),
            "replay must retain each original live fallback ID"
        );
        drop(snapshot);
        gateway.lifecycle().close(&cell.native_id()).await.unwrap();
        driver.abort();
    }
}

async fn identity_frames_until(
    client: &mut tokio::io::BufReader<tokio::io::DuplexStream>,
    id: &str,
) -> Vec<Value> {
    use tokio::io::AsyncBufReadExt;
    let mut frames = Vec::new();
    loop {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(15), client.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let frame: Value = serde_json::from_str(&line).unwrap();
        let done = frame["id"] == id;
        if done {
            assert!(frame.get("result").is_some(), "{frame}");
        }
        frames.push(frame);
        if done {
            return frames;
        }
    }
}

async fn identity_rpc(
    client: &mut tokio::io::BufReader<tokio::io::DuplexStream>,
    id: &str,
    method: &str,
    params: Value,
) -> Vec<Value> {
    use tokio::io::AsyncWriteExt;
    let row = serde_json::json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
    client
        .get_mut()
        .write_all(format!("{row}\n").as_bytes())
        .await
        .unwrap();
    identity_frames_until(client, id).await
}

#[tokio::test]
async fn native_identity_actual_provider_interleaving_preserves_wire_native_and_replay_ids() {
    use tokio::io::AsyncWriteExt;
    for version in [1, 2] {
        let started = [Arc::new(Notify::new()), Arc::new(Notify::new())];
        let release = [Arc::new(Notify::new()), Arc::new(Notify::new())];
        let body = "Images omitted for this model.";
        let scripts = (0..2)
            .map(|n| {
                let calls = if n == 0 {
                    vec![protocol::ToolCall {
                        id: "provider-call".into(),
                        name: "todo_write".into(),
                        arguments:
                            r#"{"todos":[{"id":"1","content":"identity","status":"pending"}]}"#
                                .into(),
                    }]
                } else {
                    vec![]
                };
                let mut response = protocol::ConversationResponse::assistant(body, calls);
                if n == 1 {
                    response.stop_reason = Some(protocol::StopReason::Stop);
                }
                sampler::ScriptedResponse::Gated {
                    started: started[n].clone(),
                    release: release[n].clone(),
                    events: vec![
                        sampler::SamplingEvent::ReasoningDelta {
                            request_id: String::new(),
                            text: format!("public-thought-{n}"),
                        },
                        sampler::SamplingEvent::TextDelta {
                            request_id: String::new(),
                            text: body.into(),
                        },
                        sampler::SamplingEvent::Completed {
                            request_id: String::new(),
                            response,
                        },
                    ],
                }
            })
            .collect();
        let (sampler, probe) = sampler::scripted_handle(scripts);
        let (home, gateway, cell, driver, mut client) = fixture_for_sampler(version, sampler).await;
        let prompt = serde_json::json!({"jsonrpc":"2.0","id":"identity-prompt","method":"session/prompt","params":{"sessionId":cell.native_id(),"prompt":[{"type":"text","text":"identity interleaving"}]}});
        client
            .get_mut()
            .write_all(format!("{prompt}\n").as_bytes())
            .await
            .unwrap();
        let mut fallback_ids = Vec::new();
        for n in 0..2 {
            tokio::time::timeout(Duration::from_secs(5), started[n].notified())
                .await
                .unwrap();
            let source = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Some(source) = cell.inner.root_cursor.lock().unwrap().current.clone() {
                        if source
                            .display_source()
                            .owner
                            .turn_id
                            .as_deref()
                            .is_some_and(|s| !s.is_empty())
                        {
                            break source;
                        }
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            let binding = RootBinding {
                token: None,
                source: Some(source),
            };
            let bytes = body.len() + root_buffer_slot();
            let owner = root_buffer_owner(&cell.inner, bytes).unwrap();
            queue_fallback_bound(
                &cell.inner,
                root_buffer(body.to_owned(), owner, bytes),
                &binding,
                protocol::NativeFallbackKind::Notice,
            )
            .unwrap();
            fallback_ids.push(
                cell.inner
                    .pending_fallback
                    .lock()
                    .unwrap()
                    .front()
                    .unwrap()
                    .id
                    .clone(),
            );
            let mut tickets = Vec::new();
            commit_root_fallbacks(&cell.inner, &binding, &mut tickets)
                .await
                .unwrap();
            gateway.outbox().barrier(&tickets).await.unwrap();
            release[n].notify_one();
        }
        let mut frames = identity_frames_until(&mut client, "identity-prompt").await;
        if version == 2 {
            use tokio::io::AsyncBufReadExt;
            loop {
                let mut line = String::new();
                tokio::time::timeout(Duration::from_secs(15), client.read_line(&mut line))
                    .await
                    .unwrap()
                    .unwrap();
                let frame: Value = serde_json::from_str(&line).unwrap();
                let idle = frame["params"]["update"]["sessionUpdate"] == "state_update"
                    && frame["params"]["update"]["state"] == "idle";
                frames.push(frame);
                if idle {
                    break;
                }
            }
        }
        assert_eq!(
            probe.submits.load(Ordering::SeqCst),
            2,
            "both ordinary scripted samples really ran"
        );
        let live: Vec<_> = frames
            .iter()
            .map(|frame| &frame["params"]["update"])
            .filter(|u| {
                matches!(
                    u["sessionUpdate"].as_str(),
                    Some("agent_message_chunk" | "agent_message")
                )
            })
            .map(|u| u["messageId"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(live.len(), 4, "{frames:?}");
        assert_eq!([&live[0], &live[2]], [&fallback_ids[0], &fallback_ids[1]]);
        assert_ne!(live[1], live[3]);
        let path = cell.handle().session_path();
        let native: Vec<Value> = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|row| row["type"] == "assistant")
            .collect();
        assert_eq!(
            native
                .iter()
                .map(|row| row["display"]["id"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>(),
            live
        );
        let turn = native[0]["display"]["source"]["owner"]["turn_id"].clone();
        assert!(native
            .iter()
            .all(|row| row["display"]["source"]["owner"]["turn_id"] == turn));
        assert_eq!(
            cell.inner.history_before_assistant.load(Ordering::SeqCst),
            4,
            "actual actor ordinal includes the two fallbacks"
        );
        for flavor in [crate::ProtocolFlavor::V1, crate::ProtocolFlavor::V2] {
            let (_snapshot, cap) = crate::history::HistoryProjector::reserve_snapshot(
                cell.handle(),
                &cell.inner.links.content_budget,
            )
            .await
            .unwrap();
            let (updates, _holds) = crate::history::HistoryProjector::project(
                cell.handle(),
                flavor,
                &cell.inner.links.content_budget,
                cap,
            )
            .await
            .unwrap();
            let replay: Vec<_> = updates
                .iter()
                .filter(|u| {
                    matches!(
                        u["sessionUpdate"].as_str(),
                        Some("agent_message" | "agent_message_chunk")
                    )
                })
                .map(|u| u["messageId"].as_str().unwrap().to_owned())
                .collect();
            assert_eq!(replay, live);
            let order = |rows: Vec<&Value>| {
                rows.into_iter()
                    .filter_map(|u| {
                        let kind = u["sessionUpdate"].as_str()?;
                        matches!(
                            kind,
                            "agent_message"
                                | "agent_message_chunk"
                                | "agent_thought"
                                | "agent_thought_chunk"
                        )
                        .then(|| (kind.contains("thought"), u["messageId"].clone()))
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                order(updates.iter().collect()),
                order(frames.iter().map(|f| &f["params"]["update"]).collect()),
                "public thoughts must keep their actual position after each native fallback"
            );
        }
        let forked = identity_rpc(
            &mut client,
            "identity-fork",
            "session/fork",
            serde_json::json!({"sessionId":cell.native_id(),"cwd":home.path(),"mcpServers":[]}),
        )
        .await;
        let fork_id = forked.last().unwrap()["result"]["sessionId"]
            .as_str()
            .unwrap();
        let fork = gateway.lifecycle().session(fork_id).unwrap();
        let manifest = chat::SessionTransactions::read_fork_identities(
            &fork.handle().session_path(),
            Some(cell.inner.links.content_budget.clone()),
        )
        .unwrap()
        .unwrap();
        let mapped: Vec<_> = live
            .iter()
            .map(|id| {
                manifest
                    .identity_map
                    .iter()
                    .find(|(key, _)| {
                        key.session == cell.native_id()
                            && key.executor.as_deref() == Some(cell.native_id().as_str())
                            && key.epoch == 0
                            && key.turn.as_deref() == turn.as_str()
                            && key.kind == chat::ForkIdentityKind::Display
                            && key.display_kind.as_deref() == Some("assistant")
                            && &key.id == id
                    })
                    .unwrap()
                    .1
                    .clone()
            })
            .collect();
        let branch_native: Vec<Value> = std::fs::read_to_string(fork.handle().session_path())
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|row| row["type"] == "assistant")
            .collect();
        assert_eq!(
            branch_native
                .iter()
                .map(|row| row["display"]["id"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>(),
            mapped,
            "native={branch_native:?}; manifest={:?}",
            manifest
                .identity_map
                .iter()
                .filter(|(key, _)| live.contains(&key.id))
                .collect::<Vec<_>>()
        );
        assert!(branch_native
            .iter()
            .all(
                |row| row["display"]["source"]["owner"]["session_id"] == fork_id
                    && row["display"]["source"]["owner"]["turn_id"] != turn
            ));
        let (_snapshot, cap) = crate::history::HistoryProjector::reserve_snapshot(
            fork.handle(),
            &cell.inner.links.content_budget,
        )
        .await
        .unwrap();
        let (updates, _holds) = crate::history::HistoryProjector::project(
            fork.handle(),
            crate::ProtocolFlavor::V2,
            &cell.inner.links.content_budget,
            cap,
        )
        .await
        .unwrap();
        let replay: Vec<_> = updates
            .iter()
            .filter(|u| {
                matches!(
                    u["sessionUpdate"].as_str(),
                    Some("agent_message" | "agent_message_chunk")
                )
            })
            .map(|u| u["messageId"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(replay, mapped);
        gateway.lifecycle().close(fork_id).await.unwrap();
        gateway.lifecycle().close(&cell.native_id()).await.unwrap();
        driver.abort();
    }
}

#[tokio::test]
async fn native_identity_durability_failure_then_real_load_resume_retains_id_and_allocates_new_id()
{
    let (home, gateway, cell, driver, mut client) = fixture_for(1).await;
    queue_notice_fallback(&cell.inner, &SessionEvent::ImagesOmitted).unwrap();
    let id = cell
        .inner
        .pending_fallback
        .lock()
        .unwrap()
        .front()
        .unwrap()
        .id
        .clone();
    let path = cell.handle().session_path();
    let mut tickets = Vec::new();
    for _ in 0..2 {
        chat::persist_fault::fail_parent_sync_for(path.clone());
        assert!(commit_pending_fallbacks(&cell.inner, &mut tickets)
            .await
            .is_err());
        assert!(
            tickets.is_empty(),
            "a complete but unconfirmed durable identity cannot become visible"
        );
        assert_eq!(
            cell.inner
                .pending_fallback
                .lock()
                .unwrap()
                .front()
                .unwrap()
                .id,
            id
        );
        let rows: Vec<Value> = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|row| row["type"] == "assistant")
            .collect();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0]["display"]["id"], id,
            "identity is part of this exact unconfirmed native occurrence"
        );
    }
    let gate = chat::arm_writer_pause_for_test(&path, chat::WriterPause::NativeAppend);
    let mut pending = Box::pin(commit_pending_fallbacks(&cell.inner, &mut tickets));
    assert!(futures::poll!(pending.as_mut()).is_pending());
    gate.wait_entered().await;
    drop(pending);
    gate.release();
    commit_pending_fallbacks(&cell.inner, &mut tickets)
        .await
        .unwrap();
    gateway.outbox().barrier(&tickets).await.unwrap();
    {
        use tokio::io::AsyncBufReadExt;
        loop {
            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(15), client.read_line(&mut line))
                .await
                .unwrap()
                .unwrap();
            let frame: Value = serde_json::from_str(&line).unwrap();
            if frame["params"]["update"]["sessionUpdate"] == "agent_message_chunk" {
                assert_eq!(frame["params"]["update"]["messageId"], id);
                break;
            }
        }
    }
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    let loaded = identity_rpc(
        &mut client,
        "identity-load",
        "session/load",
        serde_json::json!({"sessionId":cell.native_id(),"cwd":home.path(),"mcpServers":[]}),
    )
    .await;
    let replay: Vec<_> = loaded
        .iter()
        .map(|f| &f["params"]["update"])
        .filter(|u| u["sessionUpdate"] == "agent_message_chunk")
        .map(|u| u["messageId"].clone())
        .collect();
    assert_eq!(
        replay,
        [serde_json::json!(id)],
        "the real load must replay exactly the original visible occurrence ID"
    );
    let resumed = identity_rpc(
        &mut client,
        "identity-resume",
        "session/resume",
        serde_json::json!({"sessionId":cell.native_id(),"cwd":home.path(),"mcpServers":[]}),
    )
    .await;
    assert!(resumed
        .iter()
        .all(|f| f["params"]["update"]["sessionUpdate"] != "agent_message_chunk"));
    let restored = gateway.lifecycle().session(&cell.native_id()).unwrap();
    queue_notice_fallback(&restored.inner, &SessionEvent::ImagesOmitted).unwrap();
    let next = restored
        .inner
        .pending_fallback
        .lock()
        .unwrap()
        .front()
        .unwrap()
        .id
        .clone();
    assert_ne!(
        id, next,
        "reload must not restart fallback identity from user sequence"
    );
    let mut tickets = Vec::new();
    commit_pending_fallbacks(&restored.inner, &mut tickets)
        .await
        .unwrap();
    gateway.outbox().barrier(&tickets).await.unwrap();
    assert_eq!(fallback_history_count(&path), 2);
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn native_storage_actual_root_fallback_grows_at_full_byte_item_and_combined_budget() {
    for (bytes_full, items_full) in [(true, false), (false, true), (true, true)] {
        let (_home, gateway, cell, driver, mut client) = fixture_for(1).await;
        cell.stop_event_pump().await;
        let budget = cell.inner.links.content_budget.clone();
        let before = cell.handle().items_owned().await.unwrap();
        let mut len = before.len();
        let (capacity, owner_capacity) = before.origin_capacity();
        assert_eq!(capacity, owner_capacity);
        assert!(capacity > 0);
        drop(before);
        // Observe actual source capacity before applying quota pressure.
        while len < capacity {
            cell.handle()
                .push_item(protocol::ConversationItem::system_reminder(
                    "capacity boundary filler",
                ))
                .await
                .unwrap();
            len += 1;
        }
        let boundary = cell.handle().items_owned().await.unwrap();
        assert_eq!(
            (boundary.len(), boundary.origin_capacity()),
            (capacity, (capacity, capacity))
        );
        drop(boundary);
        let path = cell.handle().session_path();
        let prefix = std::fs::read(&path).unwrap();
        let (sender, mut receiver) = actual_root_channel(&cell, 0);
        sender.send(SessionEvent::ImagesOmitted).unwrap();
        let mut packet = actual_root_packet(&mut receiver).await;
        let source_token = packet.token.unwrap();
        let state = budget.snapshot();
        let pressure = budget
            .try_reserve(
                if items_full {
                    state.max_items - state.items
                } else {
                    0
                },
                if bytes_full {
                    state.max_bytes - state.bytes
                } else {
                    0
                },
            )
            .unwrap();
        admit_actual_root(&cell, &mut packet)
            .await
            .unwrap_or_else(|error| {
                panic!("bytes_full={bytes_full}, items_full={items_full}: {error:?}")
            });
        assert!(packet.root_prepared && !packet.root_rejected);
        assert_eq!(
            packet.writes.len(),
            1,
            "accepted original source emits its required fallback under quota pressure"
        );
        assert!(cell.inner.pending_fallback.lock().unwrap().is_empty());
        assert_eq!(fallback_history_count(&path), 1);
        assert_eq!(&std::fs::read(&path).unwrap()[..prefix.len()], &prefix);
        gateway.outbox().barrier(&packet.writes).await.unwrap();
        use tokio::io::AsyncBufReadExt;
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(3), client.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let frame: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(
            frame["params"]["update"]["content"]["text"],
            "Images omitted for this model."
        );
        receiver.finish_write_token(source_token);
        drop((packet, sender, receiver, pressure));
        let after = cell.handle().items_owned().await.unwrap();
        assert_eq!(after.len(), len + 1);
        assert_eq!(
            after.origin_capacity(),
            (2 * capacity, 2 * capacity),
            "the real source buffers crossed C -> 2C under full quota"
        );
        drop(after);
        gateway.lifecycle().close(&cell.native_id()).await.unwrap();
        assert_eq!(
            (budget.snapshot().items, budget.snapshot().bytes),
            (0, WRITER_IDLE_BYTES)
        );
        driver.abort();
    }
}

#[tokio::test]
async fn native_snapshots_actual_shell_get_items_reader_survives_close() {
    let (_home, gateway, cell, driver, _client) = fixture_for(1).await;
    cell.stop_event_pump().await;
    let budget = cell.inner.links.content_budget.clone();
    let body = "external shell reader".repeat(512);
    cell.handle()
        .push_item(protocol::ConversationItem::system_reminder(&body))
        .await
        .unwrap();
    let snapshot = cell.handle().items().await.unwrap();
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    assert!(
        matches!(snapshot.last(), Some(protocol::ConversationItem::SystemReminder(r)) if r.content == body)
    );
    assert!(
        budget.snapshot().bytes >= body.len(),
        "real GetItems reader escaped its actual claims: {:?}",
        budget.snapshot()
    );
    drop(snapshot);
    assert_eq!(
        (budget.snapshot().items, budget.snapshot().bytes),
        (0, WRITER_IDLE_BYTES)
    );
    driver.abort();
}

#[tokio::test]
async fn accepted_waiting_rewrite_failure_reports_idle_at_full_content_budget() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let question = protocol::ToolCall {
        id: "pending-call".into(),
        name: "ask_user".into(),
        arguments: serde_json::json!({"questions":[{
            "header":"Continue","question":"continue?",
            "options":[{"label":"Yes","description":"Proceed"},{"label":"No","description":"Stop"}]
        }]})
        .to_string(),
    };
    let (sampler, probe) = sampler::scripted_handle(vec![sampler::ScriptedResponse::Events(vec![
        sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response: protocol::ConversationResponse::assistant("", vec![question]),
        },
    ])]);
    let (_home, gateway, cell, driver, mut client) = fixture_for_sampler(2, sampler).await;
    let session = cell.native_id();
    let first = serde_json::json!({"jsonrpc":"2.0","id":"question","method":"session/prompt",
        "params":{"sessionId":session,"prompt":[{"type":"text","text":"ask first"}]}});
    client
        .get_mut()
        .write_all(format!("{first}\n").as_bytes())
        .await
        .unwrap();
    let mut first_reply = false;
    let mut first_idle = false;
    tokio::time::timeout(Duration::from_secs(8), async {
        while !(first_reply && first_idle) {
            let mut line = String::new();
            assert_ne!(client.read_line(&mut line).await.unwrap(), 0);
            let frame: Value = serde_json::from_str(&line).unwrap();
            if frame["id"] == "question" {
                first_reply = frame["result"]["messageId"].is_string();
            }
            if frame["params"]["update"]["state"] == "idle" {
                first_idle = true;
            }
        }
    })
    .await
    .expect("real waiting question must finish its first turn");
    tokio::time::timeout(Duration::from_secs(3), async {
        while gateway.pending_prompt_leases() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("first foreground receipt must retire");
    let history = cell.handle().items().await.unwrap();
    assert!(history.iter().any(
        |row| matches!(row, protocol::ConversationItem::ToolResult(result)
        if result.control.as_ref().is_some_and(|control| !control.consumed))
    ));
    drop(history);
    let path = cell.handle().session_path();
    let gate = chat::arm_writer_pause_for_test(&path, chat::WriterPause::Rewrite);
    struct ReleaseOnDrop<'a>(&'a chat::WriterPauseGate);
    impl Drop for ReleaseOnDrop<'_> {
        fn drop(&mut self) {
            self.0.release();
        }
    }
    let _release = ReleaseOnDrop(&gate);
    chat::persist_fault::fail_atomic_replace_for(path);
    let answer = serde_json::json!({"jsonrpc":"2.0","id":"answer","method":"session/prompt",
        "params":{"sessionId":session,"prompt":[{"type":"text","text":"actual answer"}]}});
    client
        .get_mut()
        .write_all(format!("{answer}\n").as_bytes())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), gate.wait_entered())
        .await
        .expect("actual question rewrite must reach the writer");
    let accepted_id = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let mut line = String::new();
            assert_ne!(client.read_line(&mut line).await.unwrap(), 0);
            let frame: Value = serde_json::from_str(&line).unwrap();
            if frame["id"] == "answer" {
                break frame["result"]["messageId"].as_str().unwrap().to_owned();
            }
        }
    })
    .await
    .expect("the accepted answer receipt must be physically written");
    let budget = cell.inner.links.content_budget.clone();
    let snapshot = budget.snapshot();
    let pressure = budget
        .try_reserve(
            snapshot.max_items - snapshot.items,
            snapshot.max_bytes - snapshot.bytes,
        )
        .unwrap();
    assert_eq!(budget.snapshot().bytes, snapshot.max_bytes);
    assert_eq!(budget.snapshot().items, snapshot.max_items);
    gate.release();
    let mut echo = false;
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let mut line = String::new();
            assert_ne!(client.read_line(&mut line).await.unwrap(), 0);
            let frame: Value = serde_json::from_str(&line).unwrap();
            let update = &frame["params"]["update"];
            if update["sessionUpdate"] == "user_message" && update["messageId"] == accepted_id { echo = true; }
            assert_ne!(update["state"], "running", "a failed rewrite did not start a turn");
            if update["state"] == "idle" {
                assert_eq!(update["stopReason"], "error");
                break;
            }
        }
    }).await.expect("prepaid completion must produce the accepted message and error idle at full content budget");
    assert!(
        echo,
        "the exact accepted message ID must be echoed before its error idle"
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
    tokio::time::timeout(Duration::from_secs(3), async {
        while gateway.pending_prompt_leases() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the physically written error idle must retire the actual foreground receipt");
    drop(pressure);
    let _ = cell.close().await;
    driver.abort();
}

// Rewritten from the retained 2026-11-03 failure logs. These tests catch
// reservation/admission order being substituted for actual frame identity.
async fn receipt_frame(
    client: &mut tokio::io::BufReader<tokio::io::DuplexStream>,
    method: &str,
) -> Value {
    use tokio::io::AsyncBufReadExt;
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let mut line = String::new();
            assert_ne!(client.read_line(&mut line).await.unwrap(), 0);
            let frame: Value = serde_json::from_str(&line).unwrap();
            if frame["method"] == method {
                return frame;
            }
        }
    })
    .await
    .expect("the expected physical frame must arrive")
}

async fn receipt_content_frame(
    client: &mut tokio::io::BufReader<tokio::io::DuplexStream>,
) -> Value {
    loop {
        let frame = receipt_frame(client, "session/update").await;
        if frame["params"]["update"]["content"]["text"].is_string() {
            return frame;
        }
    }
}

fn receipt_update(cell: &SessionCell, marker: &str) -> Value {
    serde_json::json!({"sessionId":cell.native_id(),"update":{
        "sessionUpdate":"agent_message_chunk","content":{"type":"text","text":marker}
    }})
}

async fn delayed_notification(
    peer: crate::ClientPeer,
    params: Value,
) -> (
    crate::WriteTicket,
    std::sync::mpsc::Sender<()>,
    std::thread::JoinHandle<crate::AcpResult<crate::WriteTicket>>,
) {
    let (reserved_tx, reserved_rx) = oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        crate::gateway::TEST_AFTER_NOTIFICATION_RESERVATION.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |ticket| {
                reserved_tx.send(ticket).unwrap();
                release_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            }));
        });
        peer.notify("session/update", params)
    });
    let ticket = tokio::time::timeout(Duration::from_secs(3), reserved_rx)
        .await
        .unwrap()
        .unwrap();
    (ticket, release_tx, thread)
}

#[tokio::test]
async fn concurrent_notification_ticket_waits_for_its_own_actual_frame() {
    let (_home, gateway, cell, driver, mut client) = fixture().await;
    let (a, release, delayed) =
        delayed_notification(gateway.peer(), receipt_update(&cell, "A")).await;
    let b = gateway
        .peer()
        .notify("session/update", receipt_update(&cell, "B"))
        .unwrap();
    let first = receipt_content_frame(&mut client).await;
    assert_eq!(first["params"]["update"]["content"]["text"], "B");
    let a_early = gateway.outbox().control().ticket_flush(a).is_some();
    let b_written = gateway.outbox().control().ticket_flush(b).is_some();
    // Always release the test thread before asserting so a RED leaves no gate.
    release.send(()).unwrap();
    assert_eq!(delayed.join().unwrap().unwrap(), a);
    let second = receipt_content_frame(&mut client).await;
    assert_eq!(second["params"]["update"]["content"]["text"], "A");
    let a_written = gateway.outbox().written(a).await.is_ok();
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
    assert!(
        !a_early,
        "A was not submitted when B arrived; A cannot be Written"
    );
    assert!(b_written, "B must be confirmed by its own actual frame");
    assert!(a_written, "A must finish when its actual frame arrives");
}

async fn pending_receipt_permission(
    gateway: &crate::Gateway,
    cell: &SessionCell,
    client: &mut tokio::io::BufReader<tokio::io::DuplexStream>,
) -> (
    CancellationToken,
    tokio::task::JoinHandle<crate::AcpResult<Value>>,
) {
    let peer = gateway.peer();
    let cancel = CancellationToken::new();
    let owner = crate::ResourceOwner::new(peer.connection_id(), cell.native_id());
    let params = serde_json::json!({"sessionId":cell.native_id()});
    let request_cancel = cancel.clone();
    let task = tokio::spawn(async move {
        peer.request(
            crate::ClientMethod::RequestPermission,
            params,
            owner,
            request_cancel,
        )
        .await
    });
    let request = receipt_frame(client, "session/request_permission").await;
    assert!(
        request.get("id").is_some(),
        "real reverse request must precede cancellation"
    );
    (cancel, task)
}

async fn cancel_cannot_confirm_unsubmitted(version: u64) {
    let (_home, gateway, cell, driver, mut client) = fixture_for(version).await;
    let (cancel, request) = pending_receipt_permission(&gateway, &cell, &mut client).await;
    let (business, release, delayed) =
        delayed_notification(gateway.peer(), receipt_update(&cell, "business")).await;
    cancel.cancel();
    receipt_frame(&mut client, "$/cancel_request").await;
    let early = gateway.outbox().control().ticket_flush(business).is_some();
    release.send(()).unwrap();
    assert_eq!(delayed.join().unwrap().unwrap(), business);
    let frame = receipt_content_frame(&mut client).await;
    assert_eq!(frame["params"]["update"]["content"]["text"], "business");
    let written = gateway.outbox().written(business).await.is_ok();
    assert!(request.await.unwrap().is_err());
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
    assert!(
        !early,
        "v{version}: cancellation cannot confirm an unsubmitted business frame"
    );
    assert!(written, "business must complete after its own actual frame");
}

#[tokio::test]
async fn cancel_frame_cannot_confirm_an_unsubmitted_notification() {
    cancel_cannot_confirm_unsubmitted(1).await;
}

#[tokio::test]
async fn cancel_frame_cannot_confirm_an_unsubmitted_notification_v2() {
    cancel_cannot_confirm_unsubmitted(2).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn business_notification_can_finish_before_delayed_cancel_enqueue() {
    business_before_cancel(1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn business_notification_can_finish_before_delayed_cancel_enqueue_v2() {
    business_before_cancel(2).await;
}

async fn business_before_cancel(version: u64) {
    let (_home, gateway, cell, driver, mut client) = fixture_for(version).await;
    let (cancel, request) = pending_receipt_permission(&gateway, &cell, &mut client).await;
    let (admitted_tx, admitted_rx) = oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    gateway.outbox().after_notification_admission(move || {
        admitted_tx.send(()).unwrap();
        release_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    });
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(3), admitted_rx)
        .await
        .unwrap()
        .unwrap();
    let business = gateway
        .peer()
        .notify("session/update", receipt_update(&cell, "business"))
        .unwrap();
    let frame = receipt_content_frame(&mut client).await;
    assert_eq!(frame["params"]["update"]["content"]["text"], "business");
    let written = tokio::time::timeout(
        Duration::from_millis(250),
        gateway.outbox().written(business),
    )
    .await;
    release_tx.send(()).unwrap();
    receipt_frame(&mut client, "$/cancel_request").await;
    assert!(request.await.unwrap().is_err());
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
    assert!(
        matches!(written, Ok(Ok(()))),
        "v{version}: physical business frame must finish before delayed cancellation enqueue"
    );
}

#[tokio::test]
async fn accepted_root_terminal_can_resume_a_slow_writer_at_full_content_budget() {
    use base64::Engine;
    use tokio::io::AsyncBufReadExt;

    let (_home, gateway, cell, driver, mut client) = fixture_for_capacity(2, 1024).await;
    cell.stop_event_pump().await;
    let (sender, mut receiver) = actual_root_channel(&cell, 0);
    let admission = receiver.processing_admission().unwrap();
    let budget = cell.inner.links.content_budget.clone();
    let sender = sender.with_policy(shell::EventDeliveryPolicy::Reliable(budget.clone()));
    assert!(sender.set_turn_generation("slow-full-budget", 20));
    let sender = sender.with_policy(shell::EventDeliveryPolicy::ReliablePrepared(
        budget.clone(),
        admission.clone(),
    ));
    cell.inner
        .usage_v2
        .lock()
        .unwrap()
        .bind_processing(Some(admission));
    sender
        .send(SessionEvent::PromptStarted {
            prompt_id: "slow-full-budget".into(),
            text: "start".into(),
            skill_name: None,
        })
        .unwrap();
    let mut start = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut start).await.unwrap();
    assert!(!start.writes.is_empty());
    tokio::time::timeout(
        Duration::from_secs(3),
        gateway.outbox().barrier(&start.writes),
    )
    .await
    .expect("initial small output fits the duplex")
    .unwrap();
    let mut start_frames = 0;
    tokio::time::timeout(Duration::from_secs(3), async {
        while start_frames < start.writes.len() {
            let mut line = String::new();
            assert_ne!(client.read_line(&mut line).await.unwrap(), 0);
            let frame: Value = serde_json::from_str(&line).unwrap();
            let update = &frame["params"]["update"];
            if update["messageId"] == "slow-full-budget" || update["state"] == "running" {
                start_frames += 1;
            }
        }
    })
    .await
    .expect("all initial source frames must be drained");
    receiver.finish_write_token(start.token.unwrap());
    drop(start);
    // No competing source or outstanding admission: same-kind FIFO attribution
    // is deterministic here. Task 2A concurrency/control regressions stay open.
    assert_eq!(gateway.control().snapshot().internal_queued_items, 0);
    let accepted_before = gateway.control().snapshot().wrapper_accepted_bytes;

    let bytes = vec![0xff; 8192];
    sender
        .send(SessionEvent::ToolOutputBytes {
            call_id: "slow-terminal".into(),
            name: "bash".into(),
            text: "x".repeat(bytes.len()),
            bytes: bytes.clone(),
        })
        .unwrap();
    let mut packet = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut packet)
        .await
        .expect("accepted terminal event must use its prepaid workspace");
    assert_eq!(packet.writes.len(), 3);
    // This current-thread test does not yield between admission returning and
    // filling the ledger. All three ticket-bearing notifications are accepted
    // before pressure; none has reached its physical flush.
    let before = budget.snapshot();
    let pressure = budget
        .try_reserve(0, before.max_bytes - before.bytes)
        .unwrap();
    assert_eq!(budget.snapshot().max_bytes, 512 * 1024 * 1024);
    assert_eq!(budget.snapshot().bytes, budget.snapshot().max_bytes);
    for ticket in &packet.writes {
        assert!(gateway.control().ticket_flush(*ticket).is_none());
    }
    eprintln!(
        "task2b accepted=3 budget_bytes={} max_bytes={} accepted_before={accepted_before}",
        budget.snapshot().bytes,
        budget.snapshot().max_bytes
    );

    let pending = tokio::time::timeout(
        Duration::from_secs(1),
        gateway.outbox().barrier(&packet.writes),
    )
    .await;
    assert!(
        pending.is_err(),
        "a full duplex must keep the receipt pending, not terminate the transport: {pending:?}; termination={:?}; accepted_before={accepted_before}, accepted_after={}",
        gateway.control().termination(),
        gateway.control().snapshot().wrapper_accepted_bytes,
    );
    assert!(
        gateway.control().snapshot().wrapper_accepted_bytes > accepted_before,
        "the writer must have accepted a real prefix into the bounded duplex"
    );
    let expected = bytes.clone();
    let reader = tokio::spawn(async move {
        let mut chunk = None;
        let mut snapshot = None;
        let mut content_seen = false;
        while chunk.is_none() || snapshot.is_none() || !content_seen {
            let mut line = String::new();
            assert_ne!(client.read_line(&mut line).await.unwrap(), 0);
            let frame: Value = serde_json::from_str(&line).unwrap();
            let update = &frame["params"]["update"];
            if update["sessionUpdate"] == "terminal_output_chunk" {
                chunk = Some(
                    base64::engine::general_purpose::STANDARD
                        .decode(update["data"].as_str().unwrap())
                        .unwrap(),
                );
            }
            if update["sessionUpdate"] == "terminal_update" {
                if let Some(data) = update["output"]["data"].as_str() {
                    snapshot = Some(
                        base64::engine::general_purpose::STANDARD
                            .decode(data)
                            .unwrap(),
                    );
                }
            }
            if update["sessionUpdate"] == "tool_call_content_chunk" {
                content_seen = true;
            }
        }
        (chunk.unwrap(), snapshot.unwrap(), expected, client)
    });
    tokio::time::timeout(
        Duration::from_secs(10),
        gateway.outbox().barrier(&packet.writes),
    )
    .await
    .expect("resumed output must reach the actual writer")
    .unwrap();
    let (chunk, snapshot, expected, client) = tokio::time::timeout(Duration::from_secs(10), reader)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(chunk, expected);
    assert_eq!(snapshot, expected);
    receiver.finish_write_token(packet.token.unwrap());
    drop((packet, pressure, sender, receiver));
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    drop(client);
    driver.abort();
}

// Exercises the actual generic writer deadline independently of the ten-second
// receipt observation timeout. The timer is already funded before pressure.
#[tokio::test(start_paused = true)]
async fn slow_writer_funded_timer_fails_after_thirty_seconds_without_written() {
    use futures::io::AsyncWriteExt;
    use tokio_util::compat::TokioAsyncWriteCompatExt;

    let budget = protocol::ContentBudget::new(1024, 512 * 1024 * 1024);
    let control = crate::SdkTransportControl::new(128 * 1024 * 1024);
    control.bind_content_budget(budget.clone());
    let hook = control.hook();
    hook.admit(agent_client_protocol::AdmitKind::Notification, 2048)
        .unwrap();
    let ticket = control.notification_ticket().unwrap();
    let (_client, writer) = tokio::io::duplex(1024);
    let mut writer = crate::GatedWrite::new(writer.compat_write(), control.clone())
        .with_output_idle(Duration::from_secs(30));
    let bytes = [0u8; 2048];
    let mut send = Box::pin(writer.write_all(&bytes));
    assert!(futures::poll!(send.as_mut()).is_pending());
    assert_eq!(control.snapshot().wrapper_accepted_bytes, 1024);
    let used = budget.snapshot();
    assert!(used.bytes > 0, "the live timer must already own credit");
    let pressure = budget.try_reserve(0, used.max_bytes - used.bytes).unwrap();
    tokio::time::advance(Duration::from_secs(29)).await;
    assert!(futures::poll!(send.as_mut()).is_pending());
    assert!(control.ticket_flush(ticket).is_none());
    tokio::time::advance(Duration::from_secs(1)).await;
    assert!(
        matches!(futures::poll!(send.as_mut()), std::task::Poll::Ready(Err(error))
        if error.kind() == std::io::ErrorKind::TimedOut)
    );
    assert!(
        control.ticket_flush(ticket).is_none(),
        "timeout is not Written"
    );
    assert_eq!(budget.snapshot().bytes, used.max_bytes);
    drop(send);
    drop(writer);
    assert_eq!(budget.snapshot().bytes, used.max_bytes - used.bytes);
    drop(pressure);
    assert_eq!(budget.snapshot().bytes, 0);
}

pub(super) enum V1SenderProbe {
    BeforeSend {
        held: EventWriteToken,
        arrived: oneshot::Sender<(Option<EventWriteToken>, bool)>,
        resume: oneshot::Receiver<()>,
        sent: oneshot::Sender<V1SenderOutcome>,
    },
    EndMarker {
        marker: &'static str,
        held: EventWriteToken,
        later: EventWriteToken,
        observed: oneshot::Sender<(bool, bool)>,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum V1SenderOutcome {
    Sent,
    Closed,
    NoActive,
    HandoffPending,
}

pub(super) fn observe_v1_sender(
    inner: &SessionInner,
    packet: &DequeuedEvent,
    rx: &SessionEventReceiver,
) -> Option<(oneshot::Receiver<()>, oneshot::Sender<V1SenderOutcome>)> {
    let probe = inner
        .v1_sender_probe
        .lock()
        .expect("v1 sender probe")
        .take_if(|probe| match (probe, &packet.event) {
            (
                V1SenderProbe::BeforeSend { .. },
                SessionEvent::Usage {
                    used_tokens: 52, ..
                },
            ) => true,
            (
                V1SenderProbe::EndMarker { marker, .. },
                SessionEvent::CommandsChanged { commands },
            ) => commands
                .first()
                .is_some_and(|command| command.name == *marker),
            _ => false,
        })?;
    match probe {
        V1SenderProbe::BeforeSend {
            held,
            arrived,
            resume,
            sent,
        } => {
            let ready = rx.processing_source(Some(held)).is_some()
                && rx.processing_source(packet.token).is_some();
            let _ = arrived.send((packet.token, ready));
            Some((resume, sent))
        }
        V1SenderProbe::EndMarker {
            held,
            later,
            observed,
            ..
        } => {
            let _ = observed.send((
                rx.processing_source(Some(held)).is_some(),
                rx.processing_source(Some(later)).is_some(),
            ));
            None
        }
    }
}

async fn v1_sender_signal<T>(signal: oneshot::Receiver<T>, stage: &'static str) -> T {
    tokio::time::timeout(Duration::from_secs(3), signal)
        .await
        .unwrap_or_else(|_| panic!("sender race deadline: {stage}"))
        .unwrap_or_else(|_| panic!("sender race channel closed: {stage}"))
}

enum V1SenderOrder {
    SendBeforeDrop,
    DropBeforeSend,
}

async fn v1_sender_race(order: V1SenderOrder) -> (Vec<(u64, u64)>, (bool, bool)) {
    let (_home, gateway, cell, driver, mut client) = fixture_for(1).await;
    let id = cell.native_id();
    let sender = cell
        .handle()
        .frozen_event_sender_for_test()
        .expect("sender race shell producer");
    assert!(
        sender
            .send(SessionEvent::ModelWindows {
                context_window: 100,
                context_window_known: true,
                max_completion_tokens: 32
            })
            .is_ok(),
        "sender race baseline window"
    );
    assert!(
        sender
            .send(shell::CacheUsageSnapshot::default().event(40))
            .is_ok(),
        "sender race baseline usage"
    );
    let baseline =
        v1_handoff_usage_until_marker(&sender, &mut client, &id, "sender-race-start").await;
    assert!(
        baseline.last() == Some(&(40, 100)),
        "sender race baseline missing"
    );

    let mut hold = EventHold::take(&cell.inner).expect("sender race active consumer");
    assert!(
        sender
            .send(shell::CacheUsageSnapshot::default().event(41))
            .is_ok(),
        "sender race held enqueue"
    );
    let packet = tokio::time::timeout(Duration::from_secs(3), recv_event(&mut hold))
        .await
        .expect("sender race held deadline")
        .expect("sender race active receiver closed");
    assert!(
        matches!(
            packet.event,
            SessionEvent::Usage {
                used_tokens: 41,
                ..
            }
        ) && !packet.admitted
            && packet.writes.is_empty(),
        "sender race held envelope"
    );
    let held = packet.token.expect("sender race held source token");

    let (at_send, before_send) = oneshot::channel();
    let (release_send, resume) = oneshot::channel();
    let (sent, send_result) = oneshot::channel();
    *cell.inner.v1_sender_probe.lock().expect("v1 sender probe") =
        Some(V1SenderProbe::BeforeSend {
            held,
            arrived: at_send,
            resume,
            sent,
        });
    assert!(
        sender
            .send(shell::CacheUsageSnapshot::default().event(52))
            .is_ok(),
        "sender race later enqueue"
    );
    let (later, ready) = v1_sender_signal(before_send, "before active sender lookup").await;
    let later = later.expect("sender race later source token");
    assert!(
        ready && held != later && cell.inner.v1_active.lock().sender.is_some(),
        "sender race requires a live sender and two retained source tokens"
    );

    match order {
        V1SenderOrder::SendBeforeDrop => {
            assert!(
                release_send.send(()).is_ok(),
                "sender race resume active send"
            );
            assert_eq!(
                v1_sender_signal(send_result, "active send result").await,
                V1SenderOutcome::Sent,
                "sender race expected a successful enqueue"
            );
            assert_eq!(
                hold.rx.as_ref().expect("sender race active receiver").len(),
                1,
                "sender race expected one unread envelope"
            );
            drop(hold);
        }
        V1SenderOrder::DropBeforeSend => {
            drop(hold);
            assert!(
                release_send.send(()).is_ok(),
                "sender race resume dispatch after Drop"
            );
            assert_eq!(
                v1_sender_signal(send_result, "inactive send result").await,
                V1SenderOutcome::HandoffPending,
                "sender race expected the original Q to wait for the handoff"
            );
        }
    }

    let (observed, retained) = oneshot::channel();
    *cell.inner.v1_sender_probe.lock().expect("v1 sender probe") = Some(V1SenderProbe::EndMarker {
        marker: "sender-race-end",
        held,
        later,
        observed,
    });
    let pairs = v1_handoff_usage_until_marker(&sender, &mut client, &id, "sender-race-end").await;
    let retained = v1_sender_signal(retained, "end marker source tokens").await;
    drop(sender);
    assert!(
        matches!(
            tokio::time::timeout(Duration::from_secs(3), gateway.lifecycle().close(&id)).await,
            Ok(Ok(_))
        ),
        "sender race fixture close"
    );
    driver.abort();
    (pairs, retained)
}

#[tokio::test]
async fn v1_successful_active_send_survives_receiver_drop() {
    let (pairs, retained) = v1_sender_race(V1SenderOrder::SendBeforeDrop).await;
    if pairs.as_slice() == [(41, 100)] && retained == (false, true) {
        panic!("successful active send lost its unread envelope");
    }
    assert!(
        pairs.as_slice() == [(41, 100), (52, 100)],
        "sender race successful-send wire prefix mismatch"
    );
    assert!(
        retained == (false, false),
        "sender race successful-send token retirement mismatch"
    );
}

#[tokio::test]
async fn v1_failed_active_send_follows_returned_prefix() {
    let (pairs, retained) = v1_sender_race(V1SenderOrder::DropBeforeSend).await;
    if pairs.as_slice() == [(52, 100), (41, 100)] && retained == (false, false) {
        panic!("failed active send overtook its returned prefix");
    }
    assert!(
        pairs.as_slice() == [(41, 100), (52, 100)],
        "sender race failed-send wire prefix mismatch"
    );
    assert!(
        retained == (false, false),
        "sender race failed-send token retirement mismatch"
    );
}

pub(super) struct V1IdleLatch {
    arrived: oneshot::Sender<bool>,
    resume: oneshot::Receiver<()>,
    entered: oneshot::Sender<()>,
}

impl V1IdleLatch {
    pub(super) async fn pause(self, can_stop: bool) -> Option<oneshot::Sender<()>> {
        self.arrived.send(can_stop).ok()?;
        self.resume.await.ok()?;
        Some(self.entered)
    }
}

pub(super) async fn observe_v1_idle_poll<F: std::future::Future>(
    command: F,
    entered: Option<oneshot::Sender<()>>,
) -> F::Output {
    let Some(entered) = entered else {
        return command.await;
    };
    let mut command = std::pin::pin!(command);
    let first_poll = futures::poll!(command.as_mut());
    let _ = entered.send(());
    match first_poll {
        std::task::Poll::Ready(command) => command,
        std::task::Poll::Pending => command.await,
    }
}

#[tokio::test]
async fn v1_empty_event_hold_drop_wakes_cancelled_pump() {
    let deadline = Duration::from_secs(3);
    let (_home, gateway, cell, driver, client) = fixture_for(1).await;
    let id = cell.native_id();
    let actor = cell.handle().actor_exit_probe();
    let sender = cell
        .handle()
        .frozen_event_sender_for_test()
        .expect("empty drop Shell event producer");
    cell.wait_consumer_idle().await;

    let mut hold = EventHold::take(&cell.inner).expect("empty drop active consumer");
    let (arrived, stop_snapshot) = oneshot::channel();
    let (release, resume) = oneshot::channel();
    let (entered, idle_select) = oneshot::channel();
    *cell.inner.v1_idle_latch.lock().expect("v1 idle latch") = Some(V1IdleLatch {
        arrived,
        resume,
        entered,
    });
    // Advance an already idle pump to a new select with the active slot set.
    hold.finish_all();
    let can_stop = tokio::time::timeout(deadline, stop_snapshot)
        .await
        .expect("empty drop stop snapshot deadline")
        .expect("empty drop latch closed before the stop snapshot");
    assert!(!can_stop, "empty drop requires a disabled stop branch");
    assert!(
        hold.rx.as_ref().is_some_and(|rx| rx.is_empty())
            && hold.packets.is_empty()
            && hold.reads.is_empty()
            && hold.failed.is_none(),
        "empty drop requires a consumer with no pending work"
    );
    assert!(
        !cell.inner.pump_stop.is_cancelled(),
        "empty drop requires a fresh pump cancellation"
    );

    drop(hold);
    assert!(
        cell.inner.v1_active.lock().sender.is_none(),
        "empty drop left an active consumer"
    );
    let mut stop = std::pin::pin!(cell.stop_event_pump());
    assert!(
        futures::poll!(stop.as_mut()).is_pending() && cell.inner.pump_stop.is_cancelled(),
        "empty drop requires cancellation while the pump is paused"
    );
    assert!(release.send(()).is_ok(), "empty drop latch release");
    tokio::time::timeout(deadline, idle_select)
        .await
        .expect("empty drop idle select deadline")
        .expect("empty drop idle select was never polled");

    let finished = tokio::time::timeout(deadline, stop.as_mut()).await.is_ok();
    assert!(
        !actor.exited() && !driver.is_finished(),
        "empty drop requires a live Shell and transport through the pump observation"
    );
    if !finished {
        // Let the baseline leave the stale select only after observing its timeout.
        if let Some(tx) = cell.inner.v1_pump_tx.lock().expect("v1 pump").as_ref() {
            let _ = tx.send(V1PumpCommand::Finished {
                tokens: Vec::new(),
                done: None,
            });
        }
        assert!(
            tokio::time::timeout(deadline, stop).await.is_ok(),
            "empty drop pump rescue deadline"
        );
    }
    drop(sender);
    assert!(
        matches!(
            tokio::time::timeout(deadline, gateway.lifecycle().close(&id)).await,
            Ok(Ok(_))
        ),
        "empty drop fixture close"
    );
    drop(client);
    driver.abort();
    assert!(
        finished,
        "empty EventHold Drop did not wake the cancelled v1 pump"
    );
}

#[tokio::test]
async fn v1_stop_rechecks_registration_after_idle_snapshot() {
    let deadline = Duration::from_secs(3);
    let (_home, gateway, cell, driver, mut client) = fixture_for(1).await;
    let id = cell.native_id();
    let sender = cell.handle().frozen_event_sender_for_test().unwrap();
    assert!(sender
        .send(SessionEvent::ModelWindows {
            context_window: 100,
            context_window_known: true,
            max_completion_tokens: 32,
        })
        .is_ok());
    let _ = v1_handoff_usage_until_marker(&sender, &mut client, &id, "stop-race-start").await;

    let (arrived, stop_snapshot) = oneshot::channel();
    let (release, resume) = oneshot::channel();
    let (entered, idle_select) = oneshot::channel();
    *cell.inner.v1_idle_latch.lock().unwrap() = Some(V1IdleLatch {
        arrived,
        resume,
        entered,
    });
    // Advance the real pump to a fresh idle select without registering a hold.
    cell.inner
        .v1_pump_tx
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .send(V1PumpCommand::Finished {
            tokens: Vec::new(),
            done: None,
        })
        .unwrap();
    assert!(v1_sender_signal(stop_snapshot, "stop race idle snapshot").await);

    let mut hold = EventHold::take(&cell.inner).expect("registration wins before stop seal");
    let mut stop = std::pin::pin!(cell.stop_event_pump());
    assert!(futures::poll!(stop.as_mut()).is_pending() && cell.inner.pump_stop.is_cancelled());
    assert!(sender
        .send(shell::CacheUsageSnapshot::default().event(51))
        .is_ok());
    assert!(release.send(()).is_ok());
    v1_sender_signal(idle_select, "stop race stale cancellation select").await;
    let packet = tokio::time::timeout(deadline, recv_event(&mut hold))
        .await
        .expect("live hold receive after stale stop decision")
        .expect("stop closed the winning hold");
    assert!(
        packet.token.is_some()
            && matches!(
                packet.event,
                SessionEvent::Usage {
                    used_tokens: 51,
                    ..
                }
            )
    );
    drop(hold);
    tokio::time::timeout(deadline, stop.as_mut())
        .await
        .expect("orderly pump stop");
    assert!(EventHold::take(&cell.inner).is_err());
    assert!(cell.inner.v1_active.lock().can_stop());

    assert_v1_written_usage(&mut client, &id, (51, 100)).await;

    drop(sender);
    assert!(matches!(
        tokio::time::timeout(deadline, gateway.lifecycle().close(&id)).await,
        Ok(Ok(_))
    ));
    driver.abort();
}

async fn assert_v1_written_usage(
    client: &mut tokio::io::BufReader<tokio::io::DuplexStream>,
    session_id: &str,
    expected: (u64, u64),
) {
    use tokio::io::AsyncBufReadExt;
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let mut line = String::new();
            assert!(client.read_line(&mut line).await.unwrap() > 0);
            let frame: Value = serde_json::from_str(&line).unwrap();
            let update = &frame["params"]["update"];
            if frame["method"] == "session/update"
                && frame["params"]["sessionId"] == session_id
                && update["sessionUpdate"] == "usage_update"
            {
                assert_eq!(update["used"], expected.0);
                assert_eq!(update["size"], expected.1);
                break;
            }
        }
    })
    .await
    .expect("returned packet physically written");
}

pub(super) struct V1BudgetLatch {
    arrived: oneshot::Sender<()>,
    resume: oneshot::Receiver<()>,
}

impl V1BudgetLatch {
    pub(super) async fn exhaust(self) {
        self.arrived.send(()).unwrap();
        self.resume.await.unwrap();
        // Tokio 1.53.1 starts each cooperative task poll with up to 128 units.
        for _ in 0..128 {
            if !tokio::task::coop::has_budget_remaining() {
                break;
            }
            tokio::task::coop::consume_budget().await;
        }
        assert!(!tokio::task::coop::has_budget_remaining());
    }
}

#[tokio::test]
async fn v1_finished_keeps_priority_when_tokio_budget_is_exhausted() {
    let (_home, gateway, cell, driver, mut client) = fixture_for(1).await;
    let id = cell.native_id();
    let sender = cell.handle().frozen_event_sender_for_test().unwrap();
    assert!(sender
        .send(SessionEvent::ModelWindows {
            context_window: 100,
            context_window_known: true,
            max_completion_tokens: 32,
        })
        .is_ok());
    let _ = v1_handoff_usage_until_marker(&sender, &mut client, &id, "budget-priority-start").await;

    let mut hold = EventHold::take(&cell.inner).unwrap();
    let (release_p, at_p) = pause_v1_usage(&cell, 41);
    assert!(sender
        .send(shell::CacheUsageSnapshot::default().event(41))
        .is_ok());
    let p_token = v1_sender_signal(at_p, "budget priority P selection")
        .await
        .unwrap();
    let (arrived, at_budget) = oneshot::channel();
    let (release_budget, resume) = oneshot::channel();
    *cell.inner.v1_budget_latch.lock().unwrap() = Some(V1BudgetLatch { arrived, resume });
    assert!(release_p.send(()).is_ok());
    v1_sender_signal(at_budget, "budget priority command poll").await;

    let packet = tokio::time::timeout(Duration::from_secs(3), recv_event(&mut hold))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(packet.token, Some(p_token));
    let workspace = packet.workspace.clone();
    protocol::with_content_workspace(workspace, admit_root_envelope(&cell.inner, packet))
        .await
        .unwrap();
    assert!(!packet.writes.is_empty());
    let control = gateway.control();
    for &ticket in &packet.writes {
        tokio::time::timeout(Duration::from_secs(3), gateway.outbox().written(ticket))
            .await
            .unwrap()
            .unwrap();
        assert!(control.ticket_flush(ticket).is_some());
    }

    let (release_q, at_q) = pause_v1_usage(&cell, 52);
    assert!(sender
        .send(shell::CacheUsageSnapshot::default().event(52))
        .is_ok());
    let q_token = {
        let mut finished = std::pin::pin!(hold.finish_all_confirmed());
        // Publish the real completion command while the pump is paused.
        assert!(futures::poll!(finished.as_mut()).is_pending());
        assert!(release_budget.send(()).is_ok());
        let q_token = v1_sender_signal(at_q, "budget priority Q selection")
            .await
            .unwrap();
        assert!(
            matches!(
                futures::poll!(finished.as_mut()),
                std::task::Poll::Ready(Ok(()))
            ),
            "an earlier Written completion lost priority at the Tokio budget boundary"
        );
        q_token
    };
    assert_ne!(p_token, q_token);
    drop(hold);
    let (observed, retained) = oneshot::channel();
    *cell.inner.v1_sender_probe.lock().unwrap() = Some(V1SenderProbe::EndMarker {
        marker: "budget-priority-end",
        held: p_token,
        later: q_token,
        observed,
    });
    assert!(release_q.send(()).is_ok());
    let pairs =
        v1_handoff_usage_until_marker(&sender, &mut client, &id, "budget-priority-end").await;
    assert_eq!(pairs, [(41, 100), (52, 100)]);
    assert_eq!(
        v1_sender_signal(retained, "budget priority retirements").await,
        (false, false)
    );

    drop(sender);
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(3), gateway.lifecycle().close(&id)).await,
        Ok(Ok(_))
    ));
    driver.abort();
}

#[tokio::test]
async fn v1_shell_eof_seals_registration_and_replays_original_hold() {
    let deadline = Duration::from_secs(3);
    let (_home, gateway, cell, driver, mut client) = fixture_for(1).await;
    let id = cell.native_id();
    let sender = cell.handle().frozen_event_sender_for_test().unwrap();
    assert!(sender
        .send(SessionEvent::ModelWindows {
            context_window: 100,
            context_window_known: true,
            max_completion_tokens: 32,
        })
        .is_ok());
    let _ = v1_handoff_usage_until_marker(&sender, &mut client, &id, "eof-handoff-start").await;

    let mut hold = EventHold::take(&cell.inner).unwrap();
    assert!(sender
        .send(shell::CacheUsageSnapshot::default().event(51))
        .is_ok());
    let packet = tokio::time::timeout(deadline, recv_event(&mut hold))
        .await
        .unwrap()
        .unwrap();
    assert!(
        packet.token.is_some()
            && matches!(
                packet.event,
                SessionEvent::Usage {
                    used_tokens: 51,
                    ..
                }
            )
    );
    drop(sender);
    tokio::time::timeout(deadline, cell.handle().shutdown())
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(deadline, async {
        while recv_event(&mut hold).await.is_some() {}
    })
    .await
    .expect("old hold sees actual Shell EOF");
    assert!(
        !driver.is_finished(),
        "EOF control requires live SDK transport"
    );
    assert!(
        EventHold::take(&cell.inner).is_err(),
        "Shell EOF must seal registration"
    );
    assert!(cell.inner.v1_active.lock().sender.is_none());
    drop(hold);
    assert_v1_written_usage(&mut client, &id, (51, 100)).await;
    tokio::time::timeout(deadline, cell.stop_event_pump())
        .await
        .unwrap();
    assert!(cell.inner.failed_consumer.lock().await.is_none());
    assert!(matches!(
        tokio::time::timeout(deadline, gateway.lifecycle().close(&id)).await,
        Ok(Ok(_))
    ));
    driver.abort();
}

const V1_DETACH_P: &str = "detach-race-p";
const V1_DETACH_Q: &str = "detach-race-q";
const V1_DETACH_END: &str = "detach-race-end";
const V1_DETACH_FIRST: &str = "detach-first";
const V1_DETACH_DEADLINE: Duration = Duration::from_secs(3);

#[derive(Default)]
pub(super) struct V1DetachProbes {
    prefix: Option<V1DetachProbe<V1DetachPrefix>>,
    dispatch: Option<V1DetachDispatchProbe>,
    handoff: Option<V1DetachHandoffProbe>,
    reply: Option<V1DetachProbe<WriteTicket>>,
}

pub(super) struct V1DetachProbe<T> {
    stage: &'static str,
    arrived: oneshot::Sender<T>,
    resume: Option<oneshot::Receiver<()>>,
}

impl<T> V1DetachProbe<T> {
    pub(super) async fn reach(self, observation: T) {
        if self.arrived.send(observation).is_ok() {
            if let Some(resume) = self.resume {
                assert!(
                    tokio::time::timeout(V1_DETACH_DEADLINE, resume)
                        .await
                        .is_ok(),
                    "normal detach release deadline: {}",
                    self.stage
                );
            }
        }
    }
}

fn v1_detach_pause<T>(
    stage: &'static str,
) -> (V1DetachProbe<T>, oneshot::Receiver<T>, oneshot::Sender<()>) {
    let (arrived, observation) = oneshot::channel();
    let (release, resume) = oneshot::channel();
    (
        V1DetachProbe {
            stage,
            arrived,
            resume: Some(resume),
        },
        observation,
        release,
    )
}

async fn v1_detach_observed<T>(rx: oneshot::Receiver<T>, stage: &'static str) -> T {
    tokio::time::timeout(V1_DETACH_DEADLINE, rx)
        .await
        .unwrap_or_else(|_| panic!("normal detach observation deadline: {stage}"))
        .unwrap_or_else(|_| panic!("normal detach observation cancelled: {stage}"))
}

pub(super) struct V1DetachPrefix {
    reads: Vec<EventWriteToken>,
    tickets: Vec<WriteTicket>,
    reply_key: Option<String>,
}

pub(super) fn observe_v1_detach_prefix(
    inner: &SessionInner,
    rpc: RpcToken,
    hold: &EventHold<'_>,
    tickets: &[WriteTicket],
) -> Option<(V1DetachProbe<V1DetachPrefix>, V1DetachPrefix)> {
    let probe = inner.v1_detach_probes.lock().unwrap().prefix.take()?;
    let reply_key = inner
        .replies
        .lock()
        .unwrap()
        .get(&rpc.raw())
        .map(|pending| pending.wire_id.clone());
    Some((
        probe,
        V1DetachPrefix {
            reads: hold.reads.clone(),
            tickets: tickets.to_vec(),
            reply_key,
        },
    ))
}

struct V1DetachDispatchProbe {
    marker: &'static str,
    tracked: Vec<EventWriteToken>,
    probe: V1DetachProbe<V1DetachDispatch>,
}

pub(super) struct V1DetachDispatch {
    token: Option<EventWriteToken>,
    ready: bool,
    retained: Vec<bool>,
    source_matches_current: bool,
}

fn v1_detach_retained(rx: &SessionEventReceiver, tokens: &[EventWriteToken]) -> Vec<bool> {
    tokens
        .iter()
        .map(|&token| rx.processing_source(Some(token)).is_some())
        .collect()
}

pub(super) fn observe_v1_detach_dispatch(
    inner: &SessionInner,
    packet: &DequeuedEvent,
    rx: &SessionEventReceiver,
) -> Option<(V1DetachProbe<V1DetachDispatch>, V1DetachDispatch)> {
    let SessionEvent::CommandsChanged { commands } = &packet.event else {
        return None;
    };
    let probe = inner
        .v1_detach_probes
        .lock()
        .unwrap()
        .dispatch
        .take_if(|probe| commands.len() == 1 && commands[0].name == probe.marker)?;
    let ready = !packet.admitted
        && packet.writes.is_empty()
        && rx.processing_source(packet.token).is_some_and(|source| {
            source.display_source().owner.session_id == inner.handle.session_id()
        });
    let source_matches_current = {
        let cursor = inner.root_cursor.lock().unwrap();
        packet.source.as_ref().is_some_and(|source| {
            cursor
                .current
                .as_ref()
                .is_some_and(|current| same_root_operation(current, source))
                && cursor.can_accept(&inner.handle.session_id(), source, &packet.event)
        })
    };
    Some((
        probe.probe,
        V1DetachDispatch {
            token: packet.token,
            ready,
            retained: v1_detach_retained(rx, &probe.tracked),
            source_matches_current,
        },
    ))
}

pub(super) struct V1DetachHandoffProbe {
    pub(super) committed: oneshot::Sender<usize>,
    pub(super) ack: V1DetachAckProbe,
}

pub(super) fn take_v1_detach_probe(inner: &SessionInner) -> Option<V1DetachHandoffProbe> {
    inner.v1_detach_probes.lock().unwrap().handoff.take()
}

pub(super) fn take_v1_detach_reply_probe(
    inner: &SessionInner,
) -> Option<V1DetachProbe<WriteTicket>> {
    inner.v1_detach_probes.lock().unwrap().reply.take()
}

pub(super) struct V1DetachAckProbe {
    tracked: Vec<EventWriteToken>,
    probe: V1DetachProbe<V1DetachAck>,
}

pub(super) struct V1DetachAck {
    drained: Vec<(&'static str, Option<EventWriteToken>)>,
    retained: Vec<bool>,
}

impl V1DetachAckProbe {
    pub(super) fn observe<'packet>(
        self,
        rx: &SessionEventReceiver,
        drained: impl Iterator<Item = &'packet DequeuedEvent>,
    ) -> (V1DetachProbe<V1DetachAck>, V1DetachAck) {
        let drained = drained
            .filter_map(|packet| match &packet.event {
                SessionEvent::CommandsChanged { commands } if commands.len() == 1 => {
                    match commands[0].name.as_str() {
                        V1_DETACH_P => Some((V1_DETACH_P, packet.token)),
                        V1_DETACH_Q => Some((V1_DETACH_Q, packet.token)),
                        _ => None,
                    }
                }
                _ => None,
            })
            .collect();
        (
            self.probe,
            V1DetachAck {
                drained,
                retained: v1_detach_retained(rx, &self.tracked),
            },
        )
    }
}

fn v1_detach_marker(sender: &shell::SessionEventSender, name: &'static str) {
    let command = shell::slash_commands::AvailableCommand::from_fields((name, "Checkpoint", None));
    assert!(
        sender
            .send(SessionEvent::CommandsChanged {
                commands: vec![command],
            })
            .is_ok(),
        "normal detach commands marker enqueue"
    );
}

struct V1DetachWire<'a> {
    client: &'a mut tokio::io::BufReader<tokio::io::DuplexStream>,
    session_id: &'a str,
    order: Vec<&'static str>,
}

impl V1DetachWire<'_> {
    async fn prompt(&mut self, id: &'static str) {
        use tokio::io::AsyncWriteExt;

        let request = serde_json::json!({"jsonrpc":"2.0","id":id,"method":"session/prompt",
            "params":{"sessionId":self.session_id,"prompt":[{"type":"text","text":"detach handoff"}]}});
        assert!(
            matches!(
                tokio::time::timeout(
                    V1_DETACH_DEADLINE,
                    self.client
                        .get_mut()
                        .write_all(format!("{request}\n").as_bytes()),
                )
                .await,
                Ok(Ok(()))
            ),
            "normal detach SDK write: {id}"
        );
    }

    async fn until(&mut self, stage: &'static str, response_id: Option<&str>) -> Value {
        use tokio::io::AsyncBufReadExt;

        tokio::time::timeout(V1_DETACH_DEADLINE, async {
            loop {
                let mut line = String::new();
                assert!(
                    matches!(self.client.read_line(&mut line).await, Ok(n) if n > 0),
                    "normal detach SDK wire closed: {stage}"
                );
                let frame: Value = serde_json::from_str(&line)
                    .unwrap_or_else(|_| panic!("normal detach SDK framing: {stage}"));
                if response_id.is_some_and(|id| frame["id"] == id) {
                    return frame;
                }
                if frame["method"] != "session/update"
                    || frame["params"]["sessionId"] != self.session_id
                {
                    continue;
                }
                let update = &frame["params"]["update"];
                if update["sessionUpdate"] == "available_commands_update" {
                    match update["availableCommands"][0]["name"].as_str() {
                        Some(V1_DETACH_P) => self.order.push(V1_DETACH_P),
                        Some(V1_DETACH_Q) => self.order.push(V1_DETACH_Q),
                        Some(V1_DETACH_END) if response_id.is_none() => return frame,
                        _ => {}
                    }
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("normal detach SDK wire deadline: {stage}"))
    }

    async fn expect_busy(&mut self, id: &'static str) {
        self.prompt(id).await;
        let frame = self.until(id, Some(id)).await;
        assert!(
            frame["error"]["code"] == ProtocolError::INVALID_REQUEST
                && frame["error"]["message"] == "session already has an active prompt",
            "normal detach SDK busy response: {id}"
        );
    }
}

#[tokio::test]
async fn v1_normal_detach_preserves_unread_prefix_and_sdk_turn_guard() {
    let started = Arc::new(Notify::new());
    let release_sample = Arc::new(Notify::new());
    let events = || {
        let mut response = protocol::ConversationResponse::assistant("handoff", vec![]);
        response.stop_reason = Some(protocol::StopReason::Stop);
        vec![
            sampler::SamplingEvent::TextDelta {
                request_id: String::new(),
                text: "handoff".into(),
            },
            sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response,
            },
        ]
    };
    let (sampler, sampling) = sampler::scripted_handle(vec![
        sampler::ScriptedResponse::Gated {
            started: started.clone(),
            release: release_sample.clone(),
            events: events(),
        },
        sampler::ScriptedResponse::Events(events()),
    ]);
    let (_home, gateway, cell, driver, mut client) = fixture_for_sampler(1, sampler).await;
    let session_id = cell.native_id();
    let mut wire = V1DetachWire {
        client: &mut client,
        session_id: &session_id,
        order: Vec::new(),
    };

    let probes = &cell.inner.v1_detach_probes;
    let (prefix, prefix_observation, release_prefix) = v1_detach_pause("written prefix");
    probes.lock().unwrap().prefix = Some(prefix);
    wire.prompt(V1_DETACH_FIRST).await;
    tokio::time::timeout(V1_DETACH_DEADLINE, started.notified())
        .await
        .expect("normal detach sampler start deadline");
    let sender = cell
        .handle()
        .frozen_event_sender_for_test()
        .expect("normal detach active Shell event source");
    release_sample.notify_one();

    let prefix = v1_detach_observed(prefix_observation, "written prefix").await;
    let reply_key = prefix
        .reply_key
        .expect("normal detach pending SDK response");
    let control = gateway.control();
    assert!(
        !prefix.reads.is_empty()
            && !prefix.tickets.is_empty()
            && prefix
                .tickets
                .iter()
                .all(|&ticket| control.ticket_flush(ticket).is_some()),
        "normal detach must start from real Written tickets and real read tokens"
    );
    assert!(
        cell.inner.busy.load(Ordering::SeqCst) && cell.inner.v1_active.lock().sender.is_some(),
        "normal detach must have the actual foreground and active event hold"
    );

    let (probe, p_observation, release_p) = v1_detach_pause("P dispatch");
    probes.lock().unwrap().dispatch = Some(V1DetachDispatchProbe {
        marker: V1_DETACH_P,
        tracked: Vec::new(),
        probe,
    });
    v1_detach_marker(&sender, V1_DETACH_P);
    let p = v1_detach_observed(p_observation, "P dispatch").await;
    let p_token = p.token.expect("normal detach original P token");
    assert!(p.ready, "normal detach P must be a valid unadmitted packet");

    let prefix_len = prefix.reads.len();
    let mut tracked = prefix.reads;
    tracked.push(p_token);
    let (probe, q_observation, release_q) = v1_detach_pause("Q dispatch");
    probes.lock().unwrap().dispatch = Some(V1DetachDispatchProbe {
        marker: V1_DETACH_Q,
        tracked: tracked.clone(),
        probe,
    });
    v1_detach_marker(&sender, V1_DETACH_Q);
    assert!(
        release_p.send(()).is_ok(),
        "normal detach release P to active hold"
    );
    let q = v1_detach_observed(q_observation, "Q dispatch").await;
    let q_token = q.token.expect("normal detach original Q token");
    assert!(
        q.ready
            && !tracked[..prefix_len].contains(&p_token)
            && !tracked.contains(&q_token)
            && q.retained.iter().all(|&retained| retained),
        "normal detach retains each original prefix and P/Q token at Q selection"
    );
    tracked.push(q_token);

    let (committed, commit_observation) = oneshot::channel();
    let (ack, ack_observation, release_ack) = v1_detach_pause("before detach ack");
    let (reply, written_observation, finish_operation) = v1_detach_pause("reply Written");
    {
        let mut probes = probes.lock().unwrap();
        probes.handoff = Some(V1DetachHandoffProbe {
            committed,
            ack: V1DetachAckProbe {
                tracked: tracked.clone(),
                probe: ack,
            },
        });
        probes.reply = Some(reply);
    }
    assert!(
        release_prefix.send(()).is_ok(),
        "normal detach release written prefix"
    );
    assert!(
        v1_detach_observed(commit_observation, "detach command committed").await > 0,
        "normal detach committed an empty old receiver"
    );
    assert!(
        cell.inner.v1_active.lock().sender.is_none(),
        "normal detach did not remove the old active sender at commit"
    );
    assert!(
        release_q.send(()).is_ok(),
        "normal detach release originally selected Q"
    );

    let ack = v1_detach_observed(ack_observation, "before detach ack").await;
    assert!(
        ack.drained.as_slice() == [(V1_DETACH_P, Some(p_token))],
        "normal detach old receiver must yield the original P exactly once and no Q"
    );
    assert!(
        ack.retained[..prefix_len].iter().all(|&retained| !retained)
            && ack.retained[prefix_len..] == [true, true],
        "normal detach ack must follow Finished retirement and leave P and Q for replay"
    );
    assert!(
        cell.inner.busy.load(Ordering::SeqCst) && control.admitted_response(&reply_key).is_none(),
        "normal detach keeps ownership before ack and response admission"
    );
    wire.expect_busy("detach-busy-before-ack").await;
    assert!(
        release_ack.send(()).is_ok(),
        "normal detach release actual ack"
    );

    let reply_ticket = v1_detach_observed(written_observation, "reply Written").await;
    let response = wire
        .until("first successful reply", Some(V1_DETACH_FIRST))
        .await;
    assert!(
        response["result"]["stopReason"] == "end_turn"
            && control.admitted_response(&reply_key) == Some(reply_ticket)
            && control.ticket_flush(reply_ticket).is_some()
            && cell.inner.busy.load(Ordering::SeqCst),
        "normal detach written SDK reply must retain its still-running operation"
    );
    wire.expect_busy("detach-busy-after-written").await;
    assert!(
        sampling.submits.load(Ordering::SeqCst) == 1,
        "normal detach busy prompts reached the sampler"
    );

    let (arrived, end_observation) = oneshot::channel();
    probes.lock().unwrap().dispatch = Some(V1DetachDispatchProbe {
        marker: V1_DETACH_END,
        tracked,
        probe: V1DetachProbe {
            stage: "end marker",
            arrived,
            resume: None,
        },
    });
    v1_detach_marker(&sender, V1_DETACH_END);
    wire.until("end marker", None).await;
    let order_before_end = std::mem::take(&mut wire.order);
    let end = v1_detach_observed(end_observation, "end marker token retirement").await;
    assert!(
        end.ready && end.retained.iter().all(|&retained| !retained),
        "normal detach end marker must follow retirement of the exact original prefix and P/Q"
    );

    assert!(
        finish_operation.send(()).is_ok(),
        "normal detach end original SDK operation"
    );
    tokio::time::timeout(V1_DETACH_DEADLINE, async {
        while cell.inner.busy.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("normal detach TurnGuard release deadline");
    wire.prompt("detach-retry").await;
    let retry = wire.until("SDK retry", Some("detach-retry")).await;
    assert!(
        retry["result"]["stopReason"] == "end_turn" && sampling.submits.load(Ordering::SeqCst) == 2,
        "normal detach SDK retry must succeed after Written and operation exit"
    );

    drop(sender);
    assert!(
        matches!(
            tokio::time::timeout(V1_DETACH_DEADLINE, gateway.lifecycle().close(&session_id)).await,
            Ok(Ok(_))
        ),
        "normal detach fixture close"
    );
    driver.abort();

    assert!(
        wire.order.is_empty(),
        "normal detach observed a P/Q update after the end marker"
    );
    if order_before_end.as_slice() == [V1_DETACH_Q, V1_DETACH_P] && !ack.retained[prefix_len + 1] {
        panic!("later pump packet overtook unread normal detach prefix");
    }
    assert!(
        order_before_end.as_slice() == [V1_DETACH_P, V1_DETACH_Q],
        "normal detach wire prefix mismatch"
    );
}

// Fill the control queue while the real SDK event consumer is paused.
#[cfg(feature = "test-local-accepted")]
#[tokio::test]
async fn v1_local_finish_reports_full_control_queue_without_hanging() {
    v1_local_finish_queue_observation(false).await;
}

#[cfg(feature = "test-local-accepted")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v1_local_finish_preserves_text_prefix_when_terminal_queue_is_full() {
    v1_local_finish_queue_observation(true).await;
}

#[cfg(feature = "test-local-accepted")]
async fn v1_local_finish_queue_observation(partial_text: bool) {
    use agent_client_protocol::{TaskDropControl, TaskDropOutcome};
    use tokio::io::AsyncWriteExt;

    let (sampler, _) = sampler::scripted_handle(vec![]);
    let setup = tokio::time::timeout(
        Duration::from_secs(15),
        std::panic::AssertUnwindSafe(fixture_for_sampler_capacity_and_id_with_writer(
            1,
            sampler,
            256 * 1024,
            None,
            None,
            true,
        ))
        .catch_unwind(),
    )
    .await;
    let (_home, gateway, cell, mut driver, mut client) = match setup {
        Ok(Ok(fixture)) => fixture,
        _ => panic!("local finish fixture setup unconfirmed"),
    };
    let mut cleanup_guard = AbortTaskOnDrop(Some(driver.abort_handle()));
    let sender = cell
        .handle()
        .frozen_event_sender_for_test()
        .expect("fixture sender");
    let (picked_up_tx, picked_up_rx) = futures::channel::oneshot::channel();
    let (drop_tx, drop_rx) = futures::channel::oneshot::channel();
    let (outcome_tx, outcome_rx) = futures::channel::oneshot::channel();
    let (sentinel_tx, sentinel_rx) = oneshot::channel();
    let (arrived_tx, arrived_rx) = oneshot::channel();
    let (resume_tx, resume_rx) = oneshot::channel();
    let (finished_tx, finished_rx) = oneshot::channel();
    let (drained_tx, drained_rx) = oneshot::channel();
    let end_observed = Arc::new(AtomicBool::new(false));
    let continued = Arc::new(AtomicBool::new(false));
    *cell.inner.v1_local_drop_spawn.lock().unwrap() = Some(LocalDropSpawn {
        wire_id: "s:local-finish-target".into(),
        control: TaskDropControl {
            picked_up: picked_up_tx,
            drop_request: drop_rx,
            outcome: outcome_tx,
        },
        sentinel: LocalDropSentinel(Some(sentinel_tx)),
    });
    *cell.inner.local_accepted_gate.lock().unwrap() = Some(LocalAcceptedGate {
        rpc: None,
        arrived: arrived_tx,
        resume: resume_rx,
        continued,
    });
    *cell.inner.v1_local_finished_probe.lock().unwrap() = Some(finished_tx);
    *cell.inner.v1_local_end_probe.lock().unwrap() = Some(end_observed.clone());
    let (release_dispatch, dispatch) = pause_v1_usage(&cell, 9001);
    let (budget_arrived, budget_ready) = oneshot::channel();
    let (budget_release, budget_resume) = oneshot::channel();
    let mut budget_release = Some(budget_release);
    let mut resume_tx = Some(resume_tx);
    let mut finish_resume = None;
    let observation = tokio::time::timeout(Duration::from_secs(20),
        std::panic::AssertUnwindSafe(async {
            assert!(sender.send(shell::CacheUsageSnapshot::default().event(9001)).is_ok(), "pump trigger");
            assert!(tokio::time::timeout(Duration::from_secs(3), dispatch).await.unwrap().unwrap().is_some(), "pump dispatch");
            *cell.inner.v1_budget_latch.lock().unwrap() = Some(V1BudgetLatch { arrived: budget_arrived, resume: budget_resume });
            assert!(release_dispatch.send(()).is_ok(), "dispatch resume");
            assert!(tokio::time::timeout(Duration::from_secs(3), budget_ready).await.unwrap().is_ok(), "pump paused");
            let request = serde_json::json!({"jsonrpc":"2.0","id":"local-finish-target","method":"session/prompt",
                "params":{"sessionId":cell.native_id(),"prompt":[{"type":"text","text":"/help"}]}});
            client.get_mut().write_all(format!("{request}\n").as_bytes()).await.unwrap();
            assert!(tokio::time::timeout(Duration::from_secs(3), picked_up_rx).await.unwrap().is_ok(), "task pickup");
            let (rpc, _accepted, prompt_id) = tokio::time::timeout(Duration::from_secs(3), arrived_rx).await.unwrap().unwrap();
            let actor = tokio::time::timeout(Duration::from_secs(3), cell.inner.handle.inspect_local_accepted()).await.unwrap().unwrap();
            assert!(actor.local_hold.as_deref() == Some(prompt_id.as_str()), "accepted actor hold");
            let reached = if partial_text {
                let (reached, release) = cell.inner.handle.pause_local_finish_for_test(prompt_id.clone(), false).await.unwrap();
                finish_resume = Some(release);
                assert!(resume_tx.take().unwrap().send(()).is_ok(), "prompt resume");
                assert!(tokio::time::timeout(Duration::from_secs(2), reached).await.unwrap().unwrap(), "text prefix was not accepted");
                true
            } else { false };
            let mut queued = 0usize;
            let mut reached_budget = false;
            for _ in 0..2048 {
                match sender.send(SessionEvent::HistoryPosition { before_assistant_ordinal: 9001 }) {
                    Ok(()) => queued += 1,
                    Err(shell::session::SessionSendError::Budget(_)) => { reached_budget = true; break; }
                    Err(_) => panic!("unexpected shell queue close"),
                }
            }
            assert!(queued > 0 && reached_budget, "control queue did not saturate");
            *cell.inner.v1_local_drained_probe.lock().unwrap() = Some((queued, drained_tx));
            if reached { assert!(finish_resume.take().unwrap().send(()).is_ok(), "finish resume"); }
            else { assert!(resume_tx.take().unwrap().send(()).is_ok(), "prompt resume"); }
            let actor_accepted_finish = tokio::time::timeout(Duration::from_secs(3), finished_rx).await.unwrap().unwrap();
            assert!(actor_accepted_finish, "shell did not acknowledge finish");
            let after_finish = tokio::time::timeout(Duration::from_secs(3), cell.inner.handle.inspect_local_accepted()).await.unwrap().unwrap();
            assert_eq!(after_finish.local_finish_sends, Some((partial_text, true)), "finish sends did not match target prefix");
            assert!(matches!(sender.send(SessionEvent::HistoryPosition { before_assistant_ordinal: 9001 }), Err(shell::session::SessionSendError::Budget(_))), "control queue unexpectedly drained during finish");
            assert!(budget_release.take().unwrap().send(()).is_ok(), "pump resume");
            let (barrier_tx, barrier_rx) = oneshot::channel();
            let mut barrier = Some(barrier_tx);
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let event = SessionEvent::ForkBarrier { done: Arc::new(Mutex::new(barrier.take())) };
                    match sender.send(event) {
                        Ok(()) => break,
                        Err(shell::session::SessionSendError::Budget(SessionEvent::ForkBarrier { done })) => {
                            barrier = done.lock().unwrap().take();
                            tokio::task::yield_now().await;
                        }
                        Err(_) => panic!("barrier enqueue failed"),
                    }
                }
            }).await.unwrap();
            assert!(tokio::time::timeout(Duration::from_secs(5), barrier_rx).await.unwrap().is_ok(), "queued prefix not drained");
            assert!(tokio::time::timeout(Duration::from_secs(5), drained_rx).await.unwrap().is_ok(), "local consumer did not admit queued prefix");
            let mut help_chunks = 0;
            loop {
                let frame = local_finish_frame(&mut client).await;
                if frame["id"] == "local-finish-target" {
                    if partial_text {
                        assert!(frame["result"]["stopReason"] == "end_turn", "local finish success response");
                    } else {
                        assert!(frame["error"]["message"] == "content budget exceeded", "local finish error response");
                    }
                    break;
                }
                help_chunks += usize::from(is_local_finish_help(&frame));
            }
            assert_eq!(help_chunks, usize::from(partial_text), "help frames before local reply");
            assert!(end_observed.load(Ordering::SeqCst), "local consumer did not receive the terminal event");
            wait_local_finish_released(&cell, &prompt_id).await;
            assert!(!gateway.lifecycle().local_receipt_snapshot(rpc).is_some_and(|snapshot| snapshot.0), "local receipt remained active");
            local_finish_follow_up(&cell, &mut client, 1).await;
        }).catch_unwind()).await;

    if let Some(resume) = resume_tx.take() {
        let _ = resume.send(());
    }
    if let Some(resume) = finish_resume.take() {
        let _ = resume.send(());
    }
    if let Some(release) = budget_release.take() {
        let _ = release.send(());
    }
    if !matches!(&observation, Ok(Ok(()))) {
        let _ = drop_tx.send(());
    }
    let outcome = tokio::time::timeout(Duration::from_secs(3), outcome_rx).await;
    let sentinel = tokio::time::timeout(Duration::from_secs(3), sentinel_rx).await;
    (cell.inner.links.close_connection)();
    drop(client);
    let joined = tokio::time::timeout(Duration::from_secs(3), &mut driver).await;
    let normal_driver = matches!(joined, Ok(Ok(Ok(()))));
    if !normal_driver {
        driver.abort();
        let _ = tokio::time::timeout(Duration::from_secs(3), &mut driver).await;
    } else {
        let _ = cleanup_guard.0.take();
    }
    let close = tokio::time::timeout(
        Duration::from_secs(3),
        gateway.lifecycle().close(&cell.native_id()),
    )
    .await;
    let close_ok = matches!(&close, Ok(Ok(report)) if report.failed.is_empty() && report.unconfirmed.is_empty());
    let task_completed =
        matches!(outcome, Ok(Ok(TaskDropOutcome::Completed))) && matches!(sentinel, Ok(Ok(())));
    let cleanup_ok = normal_driver && close_ok && task_completed;
    if !cleanup_ok {
        eprintln!("local finish fixture cleanup unconfirmed");
    }
    match observation {
        Ok(Ok(())) => {}
        Ok(Err(panic)) => std::panic::resume_unwind(panic),
        Err(_) => panic!("local finish observation timed out"),
    }
    assert!(cleanup_ok, "local finish fixture cleanup unconfirmed");
}

#[cfg(feature = "test-local-accepted")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v2_local_finish_preserves_text_prefix_when_terminal_queue_is_full() {
    v2_local_finish_queue_observation(true).await;
}

#[cfg(feature = "test-local-accepted")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v2_local_finish_reports_full_control_queue_without_hanging() {
    v2_local_finish_queue_observation(false).await;
}

#[cfg(feature = "test-local-accepted")]
async fn v2_local_finish_queue_observation(partial_text: bool) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    let (sampler, _) = sampler::scripted_handle(vec![]);
    let setup = tokio::time::timeout(
        Duration::from_secs(15),
        std::panic::AssertUnwindSafe(fixture_for_sampler_capacity_and_id_with_writer(
            2,
            sampler,
            256 * 1024,
            None,
            None,
            true,
        ))
        .catch_unwind(),
    )
    .await;
    let (_home, gateway, cell, mut driver, mut client) = match setup {
        Ok(Ok(fixture)) => fixture,
        _ => panic!("v2 local finish fixture setup unconfirmed"),
    };
    let mut cleanup_guard = AbortTaskOnDrop(Some(driver.abort_handle()));
    let sender = cell
        .handle()
        .frozen_event_sender_for_test()
        .expect("fixture sender");
    let (arrived, paused) = oneshot::channel();
    let (release, resume) = oneshot::channel();
    let mut release = Some(release);
    let mut finish_resume = None;
    *cell.inner.v2_local_budget_latch.lock().unwrap() = Some(V1BudgetLatch { arrived, resume });
    let observation = tokio::time::timeout(Duration::from_secs(20),
        std::panic::AssertUnwindSafe(async {
            cell.ensure_pump().await;
            assert!(sender.send(shell::CacheUsageSnapshot::default().event(9003)).is_ok(), "v2 pump trigger");
            assert!(tokio::time::timeout(Duration::from_secs(3), paused).await.unwrap().is_ok(), "v2 pump pause");
            let (reached, resume_finish) = cell.inner.handle.pause_local_finish_for_test(String::new(), !partial_text).await.unwrap();
            finish_resume = Some(resume_finish);
            let request = serde_json::json!({"jsonrpc":"2.0","id":"v2-local-finish", "method":"session/prompt",
                "params":{"sessionId":cell.native_id(),"prompt":[{"type":"text","text":"/help"}]}});
            client.get_mut().write_all(format!("{request}\n").as_bytes()).await.unwrap();
            let mut message_id = None;
            for _ in 0..128 {
                let mut line = Vec::new();
                let n = tokio::time::timeout(Duration::from_secs(3), client.read_until(b'\n', &mut line)).await.unwrap().unwrap();
                assert!(n > 0 && n <= 65536, "v2 response frame");
                let frame: Value = serde_json::from_slice(&line).unwrap();
                if frame["id"] == "v2-local-finish" {
                    message_id = frame["result"]["messageId"].as_str().map(str::to_owned);
                    break;
                }
            }
            let message_id = message_id.expect("v2 accepted response not observed");
            assert_eq!(tokio::time::timeout(Duration::from_secs(2), reached).await.unwrap().unwrap(), partial_text, "v2 text admission at pause");
            let mut queued = 0usize;
            let mut reached_budget = false;
            for _ in 0..2048 {
                match sender.send(SessionEvent::HistoryPosition { before_assistant_ordinal: 9002 }) {
                    Ok(()) => queued += 1,
                    Err(shell::session::SessionSendError::Budget(_)) => { reached_budget = true; break; }
                    Err(_) => panic!("v2 shell queue closed"),
                }
            }
            assert!(queued > 0 && reached_budget, "v2 control queue did not saturate");
            assert!(finish_resume.take().unwrap().send(()).is_ok(), "v2 finish resume");
            let actor = tokio::time::timeout(Duration::from_secs(3), cell.inner.handle.inspect_local_accepted()).await.unwrap().unwrap();
            assert_eq!(actor.local_finish_sends, Some((partial_text, true)), "v2 finish prefix did not match");
            assert!(release.take().unwrap().send(()).is_ok(), "v2 pump resume");
            let (done, completed) = oneshot::channel();
            let mut done = Some(done);
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let event = SessionEvent::ForkBarrier { done: Arc::new(Mutex::new(done.take())) };
                    match sender.send(event) {
                        Ok(()) => break,
                        Err(shell::session::SessionSendError::Budget(SessionEvent::ForkBarrier { done: returned })) => {
                            done = returned.lock().unwrap().take();
                            tokio::task::yield_now().await;
                        }
                        Err(_) => panic!("v2 barrier enqueue failed"),
                    }
                }
            }).await.unwrap();
            assert!(tokio::time::timeout(Duration::from_secs(5), completed).await.unwrap().is_ok(), "v2 queued prefix did not drain");
            let mut help_chunks = 0;
            loop {
                let frame = local_finish_frame(&mut client).await;
                let update = &frame["params"]["update"];
                if update["state"] == "idle" {
                    if partial_text {
                        assert!(update["stopReason"] == "end_turn", "v2 local finish success");
                    } else {
                        assert!(update["stopReason"] == "error" && update["error"]["message"] == "content budget exceeded", "v2 local finish error");
                    }
                    break;
                }
                help_chunks += usize::from(is_local_finish_help(&frame));
            }
            assert_eq!(help_chunks, usize::from(partial_text), "v2 help frames before idle");
            wait_local_finish_released(&cell, &message_id).await;
            local_finish_follow_up(&cell, &mut client, 2).await;
        }).catch_unwind()).await;
    if let Some(resume) = finish_resume.take() {
        let _ = resume.send(());
    }
    if let Some(release) = release.take() {
        let _ = release.send(());
    }
    (cell.inner.links.close_connection)();
    drop(client);
    let joined = tokio::time::timeout(Duration::from_secs(3), &mut driver).await;
    let normal_driver = matches!(joined, Ok(Ok(Ok(()))));
    if !normal_driver {
        driver.abort();
        let _ = tokio::time::timeout(Duration::from_secs(3), &mut driver).await;
    } else {
        let _ = cleanup_guard.0.take();
    }
    let close = tokio::time::timeout(
        Duration::from_secs(3),
        gateway.lifecycle().close(&cell.native_id()),
    )
    .await;
    let close_ok = matches!(&close, Ok(Ok(report)) if report.failed.is_empty() && report.unconfirmed.is_empty());
    if !normal_driver || !close_ok {
        eprintln!("v2 local finish fixture cleanup unconfirmed");
    }
    match observation {
        Ok(Ok(())) => {}
        Ok(Err(panic)) => std::panic::resume_unwind(panic),
        Err(_) => panic!("v2 local finish observation timed out"),
    }
    assert!(
        normal_driver && close_ok,
        "v2 local finish fixture cleanup unconfirmed"
    );
}

#[cfg(feature = "test-local-accepted")]
async fn local_finish_frame(client: &mut tokio::io::BufReader<tokio::io::DuplexStream>) -> Value {
    use tokio::io::AsyncBufReadExt;

    let mut line = Vec::new();
    let count = tokio::time::timeout(Duration::from_secs(3), client.read_until(b'\n', &mut line))
        .await
        .expect("local finish frame deadline")
        .expect("local finish frame read");
    assert!((1..=65536).contains(&count), "local finish frame size");
    serde_json::from_slice(&line).expect("local finish frame JSON")
}

#[cfg(feature = "test-local-accepted")]
#[tokio::test]
async fn v1_local_finish_settles_after_sdk_cancel() {
    local_finish_cancel_observation(1, false).await;
}

#[cfg(feature = "test-local-accepted")]
#[tokio::test]
async fn v2_local_finish_settles_after_sdk_cancel() {
    local_finish_cancel_observation(2, false).await;
}

#[cfg(feature = "test-local-accepted")]
#[tokio::test]
async fn v1_local_finish_settles_after_sdk_cancel_during_skills_reload() {
    local_finish_cancel_observation(1, true).await;
}

#[cfg(feature = "test-local-accepted")]
#[tokio::test]
async fn v2_local_finish_settles_after_sdk_cancel_during_skills_reload() {
    local_finish_cancel_observation(2, true).await;
}

#[cfg(feature = "test-local-accepted")]
async fn local_finish_cancel_observation(version: u64, in_reload: bool) {
    use tokio::io::AsyncWriteExt;

    let (sampler, _) = sampler::scripted_handle(vec![]);
    let (_home, gateway, cell, mut driver, mut client) = tokio::time::timeout(
        Duration::from_secs(15),
        fixture_for_sampler_capacity_and_id_with_writer(
            version,
            sampler,
            256 * 1024,
            None,
            None,
            true,
        ),
    )
    .await
    .expect("local cancel fixture setup deadline");
    let mut cleanup = AbortTaskOnDrop(Some(driver.abort_handle()));
    let extensions = cell.handle().extensions();
    let (command, reload_baseline) = if in_reload {
        // The gateway installs a discovery backend. This fixture gates the
        // native blocking reload worker so cancellation races its publication.
        extensions.set_discovery_source(None);
        assert!(
            extensions.discovery_source().is_none(),
            "local skills reload fixture requires native discovery"
        );
        extensions.pause_skills_reload_for_test();
        (
            "/skills reload",
            Some((
                extensions.skills_reload_started(),
                extensions.skills_published(),
            )),
        )
    } else {
        ("/help", None)
    };
    let (arrived, accepted) = oneshot::channel();
    let (resume, paused) = oneshot::channel();
    let mut resume = Some(resume);
    *cell.inner.local_accepted_gate.lock().unwrap() = Some(LocalAcceptedGate {
        rpc: None,
        arrived,
        resume: paused,
        continued: Arc::new(AtomicBool::new(false)),
    });
    let observed = tokio::time::timeout(Duration::from_secs(15), std::panic::AssertUnwindSafe(async {
        let request = serde_json::json!({
            "jsonrpc": "2.0", "id": "cancel-accepted-local", "method": "session/prompt",
            "params": {"sessionId": cell.native_id(), "prompt": [{"type": "text", "text": command}]},
        });
        client.get_mut().write_all(format!("{request}\n").as_bytes()).await.unwrap();
        let (_, receipt, prompt_id) = tokio::time::timeout(Duration::from_secs(3), accepted)
            .await.expect("local cancel acceptance deadline").expect("local cancel acceptance lost");
        let before = cell.handle().inspect_local_accepted().await.expect("local cancel actor snapshot");
        assert!(before.local_hold.as_deref() == Some(prompt_id.as_str()), "local cancel owner before notification");
        if version == 2 {
            loop {
                let frame = local_finish_frame(&mut client).await;
                if frame["id"] == "cancel-accepted-local" {
                    assert!(frame["result"]["messageId"].as_str() == Some(receipt.message_id.as_str()), "local cancel v2 Accepted response");
                    break;
                }
            }
        }
        if let Some((started, _)) = reload_baseline {
            assert!(resume.take().unwrap().send(()).is_ok(), "local reload start");
            tokio::time::timeout(Duration::from_secs(3), async {
                while extensions.skills_reload_started() == started {
                    tokio::task::yield_now().await;
                }
            }).await.expect("local skills reload worker did not start");
        }
        let prior_cancels = gateway.cancel_count();
        let cancel = serde_json::json!({
            "jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": cell.native_id()},
        });
        client.get_mut().write_all(format!("{cancel}\n").as_bytes()).await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while gateway.cancel_count() == prior_cancels
                || !cell.inner.turn_cancel.lock().unwrap().token().is_cancelled()
            {
                tokio::task::yield_now().await;
            }
        }).await.expect("local cancel SDK notification deadline");
        let cancelled = cell.handle().inspect_local_accepted().await.expect("local cancel actor snapshot");
        assert!(cancelled.local_hold.as_deref() == Some(prompt_id.as_str())
            && cancelled.generation == before.generation, "local cancel must preserve completion owner until FinishLocal");
        if let Some(resume) = resume.take() {
            assert!(resume.send(()).is_ok(), "local cancel resume");
        } else {
            extensions.release_skills_reload();
        }
        loop {
            let frame = local_finish_frame(&mut client).await;
            assert!(!matches!(frame["params"]["update"]["sessionUpdate"].as_str(),
                Some("agent_message" | "agent_message_chunk")),
                "cancelled local intake produced an assistant message");
            if version == 1 && frame["id"] == "cancel-accepted-local" {
                assert!(frame["result"]["stopReason"] == "cancelled", "local cancel v1 response");
                break;
            }
            let update = &frame["params"]["update"];
            if version == 2 && update["state"] == "idle" {
                assert!(update["stopReason"] == "cancelled", "local cancel v2 idle");
                break;
            }
        }
        if let Some((_, published)) = reload_baseline {
            assert_eq!(extensions.skills_published(), published, "cancelled reload published a catalog");
        }
        wait_local_finish_released(&cell, &prompt_id).await;
        local_finish_follow_up(&cell, &mut client, version).await;
    }).catch_unwind()).await;
    if let Some(resume) = resume.take() {
        let _ = resume.send(());
    }
    if in_reload {
        extensions.release_skills_reload();
    }
    (cell.inner.links.close_connection)();
    drop(client);
    let joined = tokio::time::timeout(Duration::from_secs(3), &mut driver).await;
    if matches!(joined, Ok(Ok(Ok(())))) {
        let _ = cleanup.0.take();
    } else {
        driver.abort();
    }
    let closed = tokio::time::timeout(
        Duration::from_secs(3),
        gateway.lifecycle().close(&cell.native_id()),
    )
    .await;
    match observed {
        Ok(Ok(())) => {}
        Ok(Err(panic)) => std::panic::resume_unwind(panic),
        Err(_) => panic!("local cancel observation timed out"),
    }
    assert!(
        matches!(closed, Ok(Ok(report)) if report.failed.is_empty() && report.unconfirmed.is_empty()),
        "local cancel lifecycle close"
    );
    assert!(
        matches!(joined, Ok(Ok(Ok(())))),
        "local cancel SDK driver close"
    );
}

#[cfg(feature = "test-local-accepted")]
fn is_local_finish_help(frame: &Value) -> bool {
    let update = &frame["params"]["update"];
    let text = match update["sessionUpdate"].as_str() {
        Some("agent_message_chunk") => &update["content"]["text"],
        Some("agent_message") => &update["content"][0]["text"],
        _ => return false,
    };
    text.as_str().is_some_and(|text| text.contains("/help"))
}

#[cfg(feature = "test-local-accepted")]
async fn wait_local_finish_released(cell: &SessionCell, message_id: &str) {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let actor = cell
                .inner
                .handle
                .inspect_local_accepted()
                .await
                .expect("local finish actor");
            if !cell.is_busy() && actor.local_hold.as_deref() != Some(message_id) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("local finish owners remained active");
}

#[cfg(feature = "test-local-accepted")]
async fn local_finish_follow_up(
    cell: &SessionCell,
    client: &mut tokio::io::BufReader<tokio::io::DuplexStream>,
    version: u64,
) {
    use tokio::io::AsyncWriteExt;

    let request = serde_json::json!({
        "jsonrpc": "2.0",
        "id": "local-finish-follow-up",
        "method": "session/prompt",
        "params": {"sessionId": cell.native_id(), "prompt": [{"type": "text", "text": "/help"}]},
    });
    client
        .get_mut()
        .write_all(format!("{request}\n").as_bytes())
        .await
        .expect("local finish follow-up write");
    loop {
        let frame = local_finish_frame(client).await;
        if frame["id"] == "local-finish-follow-up" {
            if version == 1 {
                assert!(
                    frame["result"]["stopReason"] == "end_turn",
                    "v1 follow-up response"
                );
                return;
            }
            let Some(message_id) = frame["result"]["messageId"].as_str() else {
                panic!("v2 follow-up acceptance");
            };
            loop {
                let update = local_finish_frame(client).await;
                if update["params"]["update"]["state"] == "idle" {
                    assert!(
                        update["params"]["update"]["stopReason"] == "end_turn",
                        "v2 follow-up completion"
                    );
                    wait_local_finish_released(cell, message_id).await;
                    return;
                }
            }
        }
    }
}

// Explicitly drop the SDK task and verify the lifecycle-owned receipt survives.
#[cfg(feature = "test-local-accepted")]
#[tokio::test]
async fn v1_local_accepted_sdk_task_drop_observes_real_owner() {
    use agent_client_protocol::{TaskDropControl, TaskDropOutcome};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

    async fn deadline<F: std::future::Future>(
        label: &'static str,
        future: F,
    ) -> Result<F::Output, String> {
        tokio::time::timeout(Duration::from_secs(3), future)
            .await
            .map_err(|_| format!("deadline:{label}"))
    }
    macro_rules! require {
        ($condition:expr, $message:literal) => {
            if !$condition {
                return Err($message.to_owned());
            }
        };
    }

    let (sampler, _sampling) = sampler::scripted_handle(vec![]);
    // This scripted handle is Native (access=None). The hook runs synchronously
    // immediately before submit_for_turn enqueues, unlike actor-side counts.
    let native_submissions = Arc::new(AtomicUsize::new(0));
    let observed_submissions = native_submissions.clone();
    sampler.test_observe_turn_submit(Arc::new(move || {
        observed_submissions.fetch_add(1, Ordering::SeqCst);
    }));
    let (_home, gateway, cell, mut driver, mut client) = tokio::time::timeout(
        Duration::from_secs(15),
        fixture_for_sampler_capacity_and_id_with_writer(1, sampler, 256 * 1024, None, None, true),
    )
    .await
    .expect("local-owner inconclusive: fixture setup deadline");
    let mut cleanup_guard = AbortTaskOnDrop(Some(driver.abort_handle()));
    let (picked_up_tx, picked_up_rx) = futures::channel::oneshot::channel();
    let (drop_tx, drop_rx) = futures::channel::oneshot::channel();
    let (outcome_tx, outcome_rx) = futures::channel::oneshot::channel();
    let (sentinel_tx, sentinel_rx) = oneshot::channel();
    let (arrived_tx, arrived_rx) = oneshot::channel();
    let (resume_tx, resume_rx) = oneshot::channel();
    let (actor_exit_tx, actor_exit_rx) = oneshot::channel();
    let continued = Arc::new(AtomicBool::new(false));
    *cell.inner.v1_local_drop_spawn.lock().unwrap() = Some(LocalDropSpawn {
        wire_id: "s:local-owner-target".into(),
        control: TaskDropControl {
            picked_up: picked_up_tx,
            drop_request: drop_rx,
            outcome: outcome_tx,
        },
        sentinel: LocalDropSentinel(Some(sentinel_tx)),
    });
    *cell.inner.local_accepted_gate.lock().unwrap() = Some(LocalAcceptedGate {
        rpc: None,
        arrived: arrived_tx,
        resume: resume_rx,
        continued: continued.clone(),
    });

    // All target observations are captured before any cleanup. Errors are returned
    // to the outer scope so cleanup runs before the test reports failure.
    let mut observed_rpc = None;
    let observation: Result<(), String> = async {
        let request = serde_json::json!({"jsonrpc":"2.0","id":"local-owner-target","method":"session/prompt",
            "params":{"sessionId":cell.native_id(),"prompt":[{"type":"text","text":"/help"}]}});
        deadline("first-write", client.get_mut().write_all(format!("{request}\n").as_bytes())).await?
            .map_err(|_| "first-write-failed".to_owned())?;
        deadline("sdk-pickup", picked_up_rx).await?.map_err(|_| "sdk-pickup-closed".to_owned())?;
        let (rpc, accepted, prompt_id) = deadline("accepted", arrived_rx).await?
            .map_err(|_| "accepted-gate-closed".to_owned())?;
        observed_rpc = Some(rpc);
        require!(accepted.prompt_id == prompt_id, "accepted-prompt-mismatch");
        require!(!continued.load(Ordering::SeqCst), "gate-continued-early");
        let before = deadline("actor-before", cell.inner.handle.inspect_local_accepted_with_exit(Some(actor_exit_tx))).await?
            .map_err(|_| "actor-before-failed".to_owned())?;
        require!(before.local_hold.as_deref() == Some(prompt_id.as_str()), "actor-hold-before");
        require!(before.active_turn == prompt_id && before.generation > 0, "actor-generation-before");
        require!(!before.running, "model-turn-running-before");
        let started = before.prompt_started.as_ref().filter(|(id, _)| id == &prompt_id)
            .map(|(_, sent)| *sent).ok_or_else(|| "prompt-start-attempt-not-observed".to_owned())?;
        require!(started, "prompt-start-was-not-enqueued");
        require!(gateway.lifecycle().local_receipt_snapshot(rpc) == Some((true, None, true)), "receipt-before");
        require!(cell.inner.busy.load(Ordering::SeqCst), "turn-not-busy-before");

        // The append completed before Accepted. Match the exact client message row
        // on the actual session JSONL; this is visibility, not a flush assertion.
        let path = cell.inner.handle.session_path();
        let history = deadline("history-read", async {
            let file = tokio::fs::File::open(path).await.map_err(|_| "history-open-failed".to_owned())?;
            let mut bytes = Vec::new();
            file.take(1024 * 1024 + 1).read_to_end(&mut bytes).await
                .map_err(|_| "history-read-failed".to_owned())?;
            if bytes.len() > 1024 * 1024 { return Err("history-too-large".to_owned()); }
            let text = String::from_utf8(bytes).map_err(|_| "history-utf8".to_owned())?;
            if !text.ends_with('\n') { return Err("history-incomplete-line".to_owned()); }
            Ok::<_, String>(text)
        }).await??;
        let mut matching = 0usize;
        for line in history.lines().filter(|line| !line.trim().is_empty()) {
            let row: Value = serde_json::from_str(line).map_err(|_| "history-json".to_owned())?;
            if row["type"] == "user" && row["content"] == "/help"
                && row["client_message"]["message_id"] == accepted.message_id { matching += 1; }
        }
        require!(matching == 1, "accepted-row-count");
        require!(native_submissions.load(Ordering::SeqCst) == 0, "unexpected-native-submit-before");

        drop_tx.send(()).map_err(|_| "sdk-drop-request-closed".to_owned())?;
        let outcome = deadline("sdk-destroy", outcome_rx).await?.map_err(|_| "sdk-outcome-closed".to_owned())?;
        match outcome {
            TaskDropOutcome::Dropped => {}
            TaskDropOutcome::Completed => return Err("sdk-task-completed-first".to_owned()),
            TaskDropOutcome::ControlClosed => return Err("sdk-drop-control-closed".to_owned()),
        }
        deadline("sentinel-drop", sentinel_rx).await?.map_err(|_| "sentinel-closed".to_owned())?;
        require!(!continued.load(Ordering::SeqCst), "gate-continued-after-drop");
        require!(resume_tx.send(()).is_err(), "sdk-operation-still-owns-gate");
        require!(gateway.lifecycle().local_receipt_snapshot(rpc) == Some((false, None, true)),
            "dropped-operation-lost-unsubmitted-receipt");
        require!(!driver.is_finished() && cell.inner.links.outbox.control().termination().is_none(), "transport-ended-after-drop");
        let after = deadline("actor-after", cell.inner.handle.inspect_local_accepted()).await?
            .map_err(|_| "actor-after-failed".to_owned())?;
        require!(after.local_hold.as_deref() == Some(prompt_id.as_str()), "actor-hold-after");
        require!(after.active_turn == prompt_id && after.generation == before.generation, "actor-generation-after");
        require!(!after.running, "model-turn-running-after");

        async fn read_response(
            client: &mut (impl AsyncBufReadExt + Unpin),
            id: &str,
        ) -> Result<Value, String> {
            let mut total_bytes = 0usize;
            for _ in 0..128 {
                let mut bytes = Vec::new();
                let read = (&mut *client).take(65537).read_until(b'\n', &mut bytes).await
                    .map_err(|_| "follow-read-failed".to_owned())?;
                if read == 0 || bytes.len() > 65536 || bytes.last() != Some(&b'\n') {
                    return Err("follow-frame-eof-or-too-large".to_owned());
                }
                total_bytes = total_bytes.checked_add(bytes.len()).ok_or_else(|| "follow-total-overflow".to_owned())?;
                if total_bytes > 1024 * 1024 { return Err("follow-total-too-large".to_owned()); }
                let frame: Value = serde_json::from_slice(&bytes).map_err(|_| "follow-json-failed".to_owned())?;
                if frame["id"] == id { return Ok(frame); }
                if frame["id"] == "local-owner-target" {
                    return Err("dropped-original-response-was-written".to_owned());
                }
            }
            Err("response-frame-count-exceeded".to_owned())
        }
        let follow = serde_json::json!({"jsonrpc":"2.0","id":"local-owner-followup","method":"session/prompt",
            "params":{"sessionId":cell.native_id(),"prompt":[{"type":"text","text":"/help"}]}});
        deadline("follow-write", client.get_mut().write_all(format!("{follow}\n").as_bytes())).await?
            .map_err(|_| "follow-write-failed".to_owned())?;
        let response = deadline("follow-response", read_response(&mut client, "local-owner-followup")).await??;
        require!(response["error"]["message"] == "session already has an active prompt", "immediate-followup-not-rejected-as-busy");
        require!(gateway.response_ticket("local-owner-target").is_none(), "dropped-original-response-was-admitted");
        require!(gateway.lifecycle().local_receipt_snapshot(rpc) == Some((false, None, true)),
            "followup-changed-retained-receipt");
        require!(!driver.is_finished() && cell.inner.links.outbox.control().termination().is_none(), "transport-ended-after-followup");
        let final_actor = deadline("actor-final", cell.inner.handle.inspect_local_accepted()).await?
            .map_err(|_| "actor-final-failed".to_owned())?;
        require!(final_actor.local_hold.as_deref() == Some(prompt_id.as_str())
            && final_actor.active_turn == prompt_id && final_actor.generation == before.generation
            && !final_actor.running, "followup-changed-retained-actor-owner");
        require!(native_submissions.load(Ordering::SeqCst) == 0, "unexpected-native-submit-after");
        Ok(())
    }.await;

    // Once observation is frozen, stop input admission and close the client.
    // A requested abort or a watcher that merely exits cannot prove cleanup.
    (cell.inner.links.close_connection)();
    drop(client);
    let control = gateway.control();
    let termination =
        tokio::time::timeout(Duration::from_secs(3), control.wait_termination()).await;
    let mut abort_requested = false;
    let joined = match tokio::time::timeout(Duration::from_secs(3), &mut driver).await {
        Ok(result) => Ok(result),
        Err(_) => {
            abort_requested = true;
            driver.abort();
            tokio::time::timeout(Duration::from_secs(3), &mut driver).await
        }
    };
    let normal_driver = matches!(&joined, Ok(Ok(Ok(())))) && !abort_requested;
    // A normal driver exit establishes admission stopped. Barrier only runs
    // after that fact and actual transport termination; verify entry removal too.
    let barrier = if normal_driver && termination.is_ok() {
        Some(
            tokio::time::timeout(
                Duration::from_secs(3),
                gateway.lifecycle().wait_receipt_tasks_for_test(),
            )
            .await,
        )
    } else {
        None
    };
    let receipt_gone =
        observed_rpc.map(|rpc| gateway.lifecycle().local_receipt_snapshot(rpc).is_none());
    let close = tokio::time::timeout(
        Duration::from_secs(3),
        gateway.lifecycle().close(&cell.native_id()),
    )
    .await;
    let actor_shutdown =
        tokio::time::timeout(Duration::from_secs(3), cell.inner.handle.shutdown()).await;
    let history_shutdown =
        tokio::time::timeout(Duration::from_secs(3), cell.inner.handle.shutdown_history()).await;
    let actor_run_end = tokio::time::timeout(Duration::from_secs(3), actor_exit_rx).await;
    let actor_probe = cell.inner.handle.actor_exit_probe();
    let actor_exited = tokio::time::timeout(Duration::from_secs(3), async {
        while !actor_probe.exited() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .is_ok();
    if joined.is_ok() {
        let _ = cleanup_guard.0.take();
    }
    drop(cleanup_guard);
    let close_ok = matches!(&close, Ok(Ok(report)) if report.failed.is_empty() && report.unconfirmed.is_empty());
    let actor_ok = matches!(&actor_shutdown, Ok(Ok(())))
        && matches!(&actor_run_end, Ok(Ok(())))
        && actor_exited;
    let history_ok = matches!(&history_shutdown, Ok(Ok(())));
    let barrier_ok = matches!(&barrier, Some(Ok(()))) && receipt_gone == Some(true);
    if !(termination.is_ok() && normal_driver && barrier_ok && close_ok && actor_ok && history_ok) {
        panic!("local-owner inconclusive: fixture cleanup unconfirmed");
    }
    if let Err(error) = observation {
        panic!("local-owner: {error}");
    }
}

// The peer supplies a synthetic snapshot. No real Bash process is started.
// The existing shell feature supplies an actor run-end probe; cleanup is checked
// before reporting the target assertion.
#[cfg(feature = "test-local-accepted")]
#[tokio::test(flavor = "current_thread")]
async fn v1_discarded_terminal_reference_completed_update_retains_output() {
    use futures::FutureExt;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

    const OUTPUT: &str = "distinct-snapshot-output-57";
    const TERMINAL: &str = "fixture-terminal";
    let call = protocol::ToolCall {
        id: "discard-call".into(),
        name: "bash".into(),
        arguments: r#"{"command":"fixture-command"}"#.into(),
    };
    let mut first = protocol::ConversationResponse::assistant("", vec![call]);
    first.stop_reason = Some(protocol::StopReason::ToolCalls);
    let mut second = protocol::ConversationResponse::assistant("done", vec![]);
    second.stop_reason = Some(protocol::StopReason::Stop);
    let (sampler, probe) = sampler::scripted_handle(
        vec![first, second]
            .into_iter()
            .map(|response| {
                sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response,
                }])
            })
            .collect(),
    );
    // If setup does not return the owned driver and cell, its internal abort
    // guard cannot prove cleanup; classify as UNKNOWN, never as target RED.
    let setup = tokio::time::timeout(
        Duration::from_secs(15),
        std::panic::AssertUnwindSafe(fixture_for_terminal_sampler(
            1,
            sampler,
            256 * 1024,
            None,
            None,
            true,
            true,
        ))
        .catch_unwind(),
    )
    .await;
    let (_home, gateway, cell, mut driver, mut client) = match setup {
        Ok(Ok(fixture)) => fixture,
        _ => panic!("discard fixture inconclusive: setup cleanup UNKNOWN"),
    };
    let mut cleanup_guard = AbortTaskOnDrop(Some(driver.abort_handle()));
    let shutdown = gateway.inner.shutdown.clone();
    let weak_gateway = Arc::downgrade(&gateway.inner);
    let mut watcher = gateway.take_shutdown_watcher_for_test();
    let mut watcher_guard = AbortTaskOnDrop(watcher.as_ref().map(|handle| handle.abort_handle()));
    let (discarded, mut discard_seen) = oneshot::channel();
    *cell.inner.v1_discard_terminal_once.lock().unwrap() = Some(discarded);
    let session = cell.native_id();
    let actor = cell.handle().actor_exit_probe();
    let (actor_exit_tx, actor_exit_rx) = oneshot::channel();

    // All preconditions, including the output reaching the actual follow-up
    // sampler, are captured before teardown. Panics or timeouts become
    // inconclusive observations and cannot bypass teardown to the target RED.
    let observation = tokio::time::timeout(Duration::from_secs(20),
        std::panic::AssertUnwindSafe(async {
            cell.inner.handle.inspect_local_accepted_with_exit(Some(actor_exit_tx)).await
                .expect("actor exit probe registration");
            let prompt = serde_json::json!({"jsonrpc":"2.0","id":"prompt", "method":"session/prompt",
                "params":{"sessionId":session,"prompt":[{"type":"text","text":"run"}]}});
            client.get_mut().write_all(format!("{prompt}\n").as_bytes()).await.unwrap();
            client.get_mut().flush().await.unwrap();
            let mut display_id = None::<String>;
            let mut discarded_ids = None;
            let mut output_seen = false;
            let mut released = false;
            let mut completed = None;
            let mut frame_count = 0usize;
            let mut total_bytes = 0usize;
            loop {
                frame_count += 1;
                assert!(frame_count <= 128, "peer frame count exceeded");
                let mut bytes = Vec::new();
                let n = (&mut client).take(65537).read_until(b'\n', &mut bytes).await.unwrap();
                assert!(n > 0 && bytes.len() <= 65536 && bytes.last() == Some(&b'\n'), "peer EOF or oversized frame");
                total_bytes = total_bytes.checked_add(bytes.len()).unwrap();
                assert!(total_bytes <= 1024 * 1024, "peer byte limit exceeded");
                let frame: Value = serde_json::from_slice(&bytes).unwrap();
                if frame["id"] == "prompt" {
                    assert!(frame.get("result").is_some(), "prompt failed");
                    break;
                }
                let id = frame.get("id").cloned().unwrap_or(Value::Null);
                let method = frame["method"].as_str().unwrap_or("");
                let result = match method {
                    "session/request_permission" => Some(serde_json::json!({"outcome":{"outcome":"selected","optionId":"allow-once"}})),
                    "terminal/create" => Some(serde_json::json!({"terminalId":TERMINAL})),
                    "terminal/wait_for_exit" => Some(serde_json::json!({"exitCode":0})),
                    "terminal/output" => {
                        assert_eq!(frame["params"]["terminalId"], TERMINAL);
                        output_seen = true;
                        Some(serde_json::json!({"output":OUTPUT,"truncated":false}))
                    }
                    "terminal/release" => {
                        assert_eq!(frame["params"]["terminalId"], TERMINAL);
                        assert!(!released, "duplicate release");
                        discarded_ids = Some(discard_seen.try_recv().expect("discard precedes release"));
                        released = true;
                        Some(serde_json::json!({}))
                    }
                    "session/update" => {
                        assert_eq!(frame["params"]["sessionId"].as_str(), Some(session.as_str()));
                        let update = &frame["params"]["update"];
                        if update["sessionUpdate"] == "tool_call" && update["name"] == "bash" {
                            assert!(display_id.is_none());
                            display_id = Some(update["toolCallId"].as_str().unwrap().to_owned());
                        }
                        if display_id.as_deref().is_some_and(|id| update["toolCallId"].as_str() == Some(id))
                            && update["status"] == "completed" {
                            assert!(released, "completion preceded release response");
                            assert!(completed.replace(update.clone()).is_none());
                        }
                        None
                    }
                    _ => {
                        assert!(id.is_null(), "unexpected reverse request");
                        None
                    }
                };
                if let Some(result) = result {
                    assert!(!id.is_null(), "reverse request has no id");
                    let response = serde_json::json!({"jsonrpc":"2.0","id":id,"result":result});
                    client.get_mut().write_all(format!("{response}\n").as_bytes()).await.unwrap();
                    client.get_mut().flush().await.unwrap();
                }
            }
            assert!(output_seen && released, "fixture did not supply output and complete release");
            let (call_id, terminal_id) = discarded_ids.expect("actual terminal event not discarded");
            assert_eq!(Some(call_id.as_str()), display_id.as_deref());
            assert_eq!(terminal_id, TERMINAL);
            let requests = probe.captured_requests();
            assert_eq!(requests.len(), 2, "expected the Bash follow-up sample");
            let results: Vec<_> = requests[1].items.iter().filter_map(|item| match item {
                protocol::ConversationItem::ToolResult(result) if result.tool_call_id == "discard-call" => Some(result),
                _ => None,
            }).collect();
            assert_eq!(results.len(), 1, "expected one result for the scripted call");
            assert!(results[0].content.contains(OUTPUT), "Bash did not deliver snapshot to follow-up sampler");
            let completed = completed.expect("same-call completed update absent");
            completed["content"].as_array().is_some_and(|items| items.iter().any(|item|
                item["type"] == "content" && item["content"]["type"] == "text"
                    && item["content"]["text"].as_str().is_some_and(|s| s.contains(OUTPUT))))
        }).catch_unwind()).await;

    // Stop admission and demand a real, bounded client EOF and normal driver
    // join. An abort, deadline or I/O error is UNKNOWN, never successful cleanup.
    (cell.inner.links.close_connection)();
    let sampler_idle = tokio::time::timeout(Duration::from_secs(3), probe.wait_until_idle()).await;
    drop(probe);
    let eof = tokio::time::timeout(Duration::from_secs(3), async {
        let mut bytes = Vec::new();
        let result = (&mut client)
            .take(1024 * 1024 + 1)
            .read_to_end(&mut bytes)
            .await;
        result.is_ok() && bytes.len() <= 1024 * 1024
    })
    .await;
    drop(client);
    let control = gateway.control();
    let termination =
        tokio::time::timeout(Duration::from_secs(3), control.wait_termination()).await;
    let mut abort_requested = false;
    let joined = match tokio::time::timeout(Duration::from_secs(3), &mut driver).await {
        Ok(result) => Ok(result),
        Err(_) => {
            abort_requested = true;
            driver.abort();
            tokio::time::timeout(Duration::from_secs(3), &mut driver).await
        }
    };
    let normal_driver = matches!(&joined, Ok(Ok(Ok(())))) && !abort_requested;
    let pre_barrier = if normal_driver && termination.is_ok() {
        Some(
            tokio::time::timeout(
                Duration::from_secs(3),
                gateway.lifecycle().wait_receipt_tasks_for_test(),
            )
            .await,
        )
    } else {
        None
    };
    let close =
        tokio::time::timeout(Duration::from_secs(3), gateway.lifecycle().close(&session)).await;
    let actor_shutdown =
        tokio::time::timeout(Duration::from_secs(3), cell.inner.handle.shutdown()).await;
    let history_shutdown =
        tokio::time::timeout(Duration::from_secs(3), cell.inner.handle.shutdown_history()).await;
    let actor_run_end = tokio::time::timeout(Duration::from_secs(3), actor_exit_rx).await;
    let actor_closed = tokio::time::timeout(Duration::from_secs(3), async {
        while !actor.exited() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .is_ok();
    let post_barrier = if normal_driver && termination.is_ok() {
        Some(
            tokio::time::timeout(
                Duration::from_secs(3),
                gateway.lifecycle().wait_receipt_tasks_for_test(),
            )
            .await,
        )
    } else {
        None
    };
    let receipts_empty = gateway.lifecycle().receipt_count_for_test() == 0;
    let session_gone = !gateway.lifecycle().contains(&session) && gateway.session_count() == 0;
    // The watcher owns a strong GatewayInner reference even after driver exit.
    // Cancel its actual token and wait for its real task join before dropping
    // the remaining fixture owners. A forced abort is always UNKNOWN.
    shutdown.cancel();
    let mut watcher_abort_requested = false;
    let watcher_joined = if let Some(handle) = watcher.as_mut() {
        Some(
            match tokio::time::timeout(Duration::from_secs(3), &mut *handle).await {
                Ok(result) => Ok(result),
                Err(_) => {
                    watcher_abort_requested = true;
                    handle.abort();
                    tokio::time::timeout(Duration::from_secs(3), &mut *handle).await
                }
            },
        )
    } else {
        None
    };
    let watcher_normal = matches!(&watcher_joined, Some(Ok(Ok(())))) && !watcher_abort_requested;
    if watcher_joined.as_ref().is_some_and(Result::is_ok) {
        let _ = watcher_guard.0.take();
    }
    drop(watcher_guard);
    if joined.is_ok() {
        let _ = cleanup_guard.0.take();
    }
    drop(cleanup_guard);
    drop(watcher);
    drop(driver);
    drop(control);
    drop(cell);
    drop(gateway);
    drop(shutdown);
    let gateway_released = tokio::time::timeout(Duration::from_secs(3), async {
        while weak_gateway.upgrade().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .is_ok();
    let close_ok = matches!(&close, Ok(Ok(report)) if report.failed.is_empty() && report.unconfirmed.is_empty());
    let clean = sampler_idle.is_ok()
        && matches!(eof, Ok(true))
        && termination.is_ok()
        && normal_driver
        && matches!(pre_barrier, Some(Ok(())))
        && matches!(post_barrier, Some(Ok(())))
        && receipts_empty
        && close_ok
        && session_gone
        && matches!(actor_shutdown, Ok(Ok(())))
        && matches!(history_shutdown, Ok(Ok(())))
        && matches!(actor_run_end, Ok(Ok(())))
        && actor_closed
        && watcher_normal
        && gateway_released;
    eprintln!(
        "discard cleanup sampler_idle={} eof={} termination={} normal_driver={} pre_barrier={} post_barrier={} receipts_empty={} close_ok={} session_gone={} actor_shutdown={} history_shutdown={} actor_run_end={} actor_closed={} watcher_normal={} gateway_released={}",
        sampler_idle.is_ok(),
        matches!(eof, Ok(true)),
        termination.is_ok(),
        normal_driver,
        matches!(pre_barrier, Some(Ok(()))),
        matches!(post_barrier, Some(Ok(()))),
        receipts_empty,
        close_ok,
        session_gone,
        matches!(actor_shutdown, Ok(Ok(()))),
        matches!(history_shutdown, Ok(Ok(()))),
        matches!(actor_run_end, Ok(Ok(()))),
        actor_closed,
        watcher_normal,
        gateway_released
    );
    if !clean {
        panic!("discard fixture inconclusive: cleanup UNKNOWN");
    }
    let output_visible = match observation {
        Ok(Ok(value)) => value,
        _ => panic!("discard fixture inconclusive: observation failed"),
    };
    assert!(
        output_visible,
        "discarded terminal: completed update omitted non-empty snapshot output"
    );
}

#[cfg(feature = "test-local-accepted")]
struct ReleaseShutdownOnDrop(Arc<Notify>);
#[cfg(feature = "test-local-accepted")]
impl Drop for ReleaseShutdownOnDrop {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

#[cfg(feature = "test-local-accepted")]
async fn bounded_close_fixture() -> (
    tempfile::TempDir,
    crate::Gateway,
    SessionCell,
    tokio::task::JoinHandle<crate::AcpResult<()>>,
    tokio::io::BufReader<tokio::io::DuplexStream>,
) {
    let (sampler, _) = sampler::scripted_handle(vec![]);
    fixture_for_sampler_capacity_and_id_with_writer(1, sampler, 256 * 1024, None, None, true).await
}

#[cfg(feature = "test-local-accepted")]
#[tokio::test]
async fn session_resource_soft_timeout_is_unconfirmed_and_retries() {
    use futures::FutureExt;
    use tokio::io::AsyncReadExt;
    let setup = tokio::time::timeout(
        Duration::from_secs(6),
        std::panic::AssertUnwindSafe(bounded_close_fixture()).catch_unwind(),
    )
    .await;
    let Ok(Ok((_home, gateway, cell, mut driver, mut client))) = setup else {
        panic!("soft-close setup failed; cleanup UNKNOWN");
    };
    let mut driver_guard = AbortTaskOnDrop(Some(driver.abort_handle()));
    let mut watcher = gateway.take_shutdown_watcher_for_test();
    let mut watcher_guard =
        AbortTaskOnDrop(watcher.as_ref().map(tokio::task::JoinHandle::abort_handle));
    let weak_gateway = Arc::downgrade(&gateway.inner);
    let id = cell.native_id();
    let path = cell.handle().session_path();
    let registry =
        crate::ResourceRegistry::new(crate::ConnectionId::fresh(), CancellationToken::new());
    let owner = crate::ResourceOwner::new(registry.connection(), "soft-close-test");
    let Ok(lease) = registry.register(owner.clone(), Box::new(cell.clone())) else {
        panic!("soft-close registration failed; cleanup UNKNOWN");
    };
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let release_guard = ReleaseShutdownOnDrop(release.clone());
    cell.handle()
        .set_shutdown_test_hold(Some(shell::session::ShutdownTestHold {
            started: started.clone(),
            release: release.clone(),
            fail_with: None,
        }));

    // These request futures are not spawned. If observation times out or
    // panics, drop them, release the actual actor gate, and observe the
    // independently owned close and registry work in the teardown below.
    let observed = tokio::time::timeout(
        Duration::from_secs(25),
        std::panic::AssertUnwindSafe(async {
            let mut public_close = Box::pin(cell.close());
            let initial = futures::poll!(public_close.as_mut());
            let started_actor = tokio::time::timeout(Duration::from_secs(3), started.notified())
                .await
                .is_ok();
            let public_result = match initial {
                std::task::Poll::Ready(result) => Some(result),
                std::task::Poll::Pending => {
                    tokio::time::timeout(Duration::from_secs(8), public_close)
                        .await
                        .ok()
                }
            };
            let begin = std::time::Instant::now();
            let first =
                tokio::time::timeout(Duration::from_secs(8), registry.cleanup(owner.clone())).await;
            let elapsed = begin.elapsed();
            let retained = registry.live_count();
            let running = cell.inner.close_state.lock().expect("close state").running;
            (
                started_actor,
                public_result,
                first,
                elapsed,
                retained,
                running,
            )
        })
        .catch_unwind(),
    )
    .await;

    // Do not assert on the observation until all available teardown evidence
    // has been collected; the actor gate is released even on timeout/panic.
    release.notify_one();
    let settled = tokio::time::timeout(Duration::from_secs(8), cell.close()).await;
    let retry = tokio::time::timeout(Duration::from_secs(8), registry.cleanup(owner)).await;
    let final_count = registry.live_count();
    let lifecycle_close =
        tokio::time::timeout(Duration::from_secs(8), gateway.lifecycle().close(&id)).await;
    let actor = cell.handle().actor_exit_probe();
    let actor_closed = tokio::time::timeout(Duration::from_secs(3), async {
        while !actor.exited() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .is_ok();
    let pump = tokio::time::timeout(Duration::from_secs(3), cell.stop_event_pump()).await;
    let history =
        tokio::time::timeout(Duration::from_secs(3), cell.handle().shutdown_history()).await;
    let writer_available = chat::SessionWriteLease::acquire(&path).is_ok();
    (cell.inner.links.close_connection)();
    let eof = tokio::time::timeout(Duration::from_secs(3), async {
        let mut bytes = Vec::new();
        let result = (&mut client)
            .take(1024 * 1024 + 1)
            .read_to_end(&mut bytes)
            .await;
        result.is_ok() && bytes.len() <= 1024 * 1024
    })
    .await;
    drop(client);
    let transport =
        tokio::time::timeout(Duration::from_secs(3), gateway.control().wait_termination()).await;
    let joined = tokio::time::timeout(Duration::from_secs(3), &mut driver).await;
    let normal_driver = matches!(&joined, Ok(Ok(Ok(()))));
    let driver_reaped = if joined.is_err() {
        driver.abort();
        tokio::time::timeout(Duration::from_secs(3), &mut driver)
            .await
            .is_ok()
    } else {
        true
    };
    if driver_reaped {
        let _ = driver_guard.0.take();
    }
    let receipts = if normal_driver && transport.is_ok() {
        Some(
            tokio::time::timeout(
                Duration::from_secs(3),
                gateway.lifecycle().wait_receipt_tasks_for_test(),
            )
            .await,
        )
    } else {
        None
    };
    let receipts_empty = gateway.lifecycle().receipt_count_for_test() == 0;
    gateway.inner.shutdown.cancel();
    let watcher_joined = match watcher.as_mut() {
        Some(handle) => Some(tokio::time::timeout(Duration::from_secs(3), &mut *handle).await),
        None => None,
    };
    let watcher_normal = matches!(&watcher_joined, Some(Ok(Ok(()))));
    if matches!(&watcher_joined, Some(Err(_))) {
        if let Some(handle) = watcher.as_mut() {
            handle.abort();
            let _ = tokio::time::timeout(Duration::from_secs(3), handle).await;
        }
    }
    if watcher_joined.as_ref().is_some_and(Result::is_ok) {
        let _ = watcher_guard.0.take();
    }
    drop(watcher_guard);
    drop(driver_guard);
    drop(watcher);
    drop(driver);
    drop(lease);
    drop(registry);
    drop(release_guard);
    drop(cell);
    drop(gateway);
    let gateway_released = tokio::time::timeout(Duration::from_secs(3), async {
        while weak_gateway.upgrade().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .is_ok();

    let teardown_ok = matches!(settled, Ok(Ok(_)))
        && matches!(retry, Ok(ref report) if report.confirmed == 1 && report.unconfirmed.is_empty() && report.failed.is_empty())
        && final_count == 0
        && matches!(lifecycle_close, Ok(Ok(_)))
        && actor_closed
        && pump.is_ok()
        && matches!(history, Ok(Ok(())))
        && writer_available
        && matches!(eof, Ok(true))
        && transport.is_ok()
        && normal_driver
        && driver_reaped
        && matches!(receipts, Some(Ok(())))
        && receipts_empty
        && watcher_normal
        && gateway_released;
    assert!(teardown_ok, "soft-close teardown UNKNOWN");
    let Ok(Ok((started_actor, public_result, first, elapsed, retained, running))) = observed else {
        panic!("soft-close observation inconclusive");
    };
    assert!(
        started_actor && running && elapsed >= Duration::from_secs(5),
        "soft-close owner/timer precondition"
    );
    assert!(
        matches!(public_result, Some(Err(ref error)) if *error == ProtocolError::internal("session shutdown not confirmed; retry close")),
        "public close result changed"
    );
    assert!(
        matches!(first, Ok(ref report) if report.confirmed == 0 && report.unconfirmed.len() == 1 && report.failed.is_empty()),
        "session cleanup deadline classification"
    );
    assert!(retained == 1, "unconfirmed resource was not retained");
}

#[cfg(feature = "test-local-accepted")]
struct RaceGate {
    entered: tokio::sync::Notify,
    open: std::sync::Mutex<bool>,
    wake: std::sync::Condvar,
    admitted: std::sync::Mutex<Option<(String, tools::TerminalPresentationAck)>>,
    calls: std::sync::atomic::AtomicUsize,
    timed_out: std::sync::atomic::AtomicBool,
}

#[cfg(feature = "test-local-accepted")]
impl RaceGate {
    fn new() -> Self {
        Self {
            entered: tokio::sync::Notify::new(),
            open: std::sync::Mutex::new(false),
            wake: std::sync::Condvar::new(),
            admitted: std::sync::Mutex::new(None),
            calls: std::sync::atomic::AtomicUsize::new(0),
            timed_out: std::sync::atomic::AtomicBool::new(false),
        }
    }

    // Poison cannot cause a second panic while releasing the gate on unwind.
    fn release(&self) {
        let mut open = self.open.lock().unwrap_or_else(|e| e.into_inner());
        *open = true;
        self.wake.notify_all();
    }

    fn confirm(&self, terminal_id: &str) {
        let (id, ack) = self
            .admitted
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .expect("expected the observer's terminal receipt");
        assert_eq!(id, terminal_id);
        ack.confirm(tools::TerminalPresentationStatus::Written);
    }
}

#[cfg(feature = "test-local-accepted")]
struct ReleaseRaceGate(std::sync::Arc<RaceGate>);
#[cfg(feature = "test-local-accepted")]
impl Drop for ReleaseRaceGate {
    fn drop(&mut self) {
        self.0.release();
    }
}

#[cfg(feature = "test-local-accepted")]
impl tools::TerminalObserver for RaceGate {
    fn created(&self, id: &str) -> Result<tools::TerminalPresentation, Box<tools::BackendError>> {
        use std::sync::atomic::Ordering;
        let (ack, receipt) = tools::TerminalPresentation::channel(None);
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call != 0 {
            return Err(Box::new(tools::BackendError::io(
                "duplicate fixture observer",
            )));
        }
        *self.admitted.lock().unwrap_or_else(|e| e.into_inner()) = Some((id.to_owned(), ack));
        self.entered.notify_one();
        let guard = self.open.lock().unwrap_or_else(|e| e.into_inner());
        let (guard, _) = self
            .wake
            .wait_timeout_while(guard, std::time::Duration::from_secs(25), |open| !*open)
            .unwrap_or_else(|e| e.into_inner());
        if !*guard {
            self.timed_out.store(true, Ordering::SeqCst);
            return Err(Box::new(tools::BackendError::io("fixture gate expired")));
        }
        Ok(receipt)
    }
}

#[cfg(feature = "test-local-accepted")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bounded_gateway_bash_announce_release_overtake() {
    use futures::FutureExt;
    use std::sync::atomic::Ordering;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
    use tools::Tool;

    const TERM: &str = "bounded-race-terminal";
    let (sampler, sampler_probe) = sampler::scripted_handle(Vec::new());
    let setup = tokio::time::timeout(
        Duration::from_secs(15),
        std::panic::AssertUnwindSafe(fixture_for_terminal_sampler(
            1,
            sampler,
            256 * 1024,
            None,
            None,
            true,
            true,
        ))
        .catch_unwind(),
    )
    .await;
    let (_home, gateway, cell, mut driver, mut client) = match setup {
        Ok(Ok(fixture)) => fixture,
        _ => panic!("race fixture inconclusive: setup UNKNOWN"),
    };
    let mut driver_guard = AbortTaskOnDrop(Some(driver.abort_handle()));
    let shutdown = gateway.inner.shutdown.clone();
    let weak_gateway = std::sync::Arc::downgrade(&gateway.inner);
    let mut watcher = gateway.take_shutdown_watcher_for_test();
    let mut watcher_guard = AbortTaskOnDrop(watcher.as_ref().map(|h| h.abort_handle()));
    let session = cell.native_id();
    let actor = cell.handle().actor_exit_probe();
    let (actor_tx, actor_rx) = tokio::sync::oneshot::channel();
    let registry = gateway.lifecycle().registry();
    // The fixture cleans up the terminal independently of the SessionCell,
    // which is normally registered under the same connection and session key.
    let terminal_registry =
        crate::ResourceRegistry::new(cell.connection_id(), CancellationToken::new());
    let owner = crate::ResourceOwner::new(cell.connection_id(), session.clone());
    let gate = std::sync::Arc::new(RaceGate::new());
    let gate_guard = ReleaseRaceGate(gate.clone());
    let probe = crate::client_terminal::TestAnnounceProbe::new(session.clone());
    let waiting_for_operations = Arc::clone(&probe.waiting_for_operations);
    let waiting_for_presentation = Arc::clone(&probe.waiting_for_presentation);
    *crate::client_terminal::TEST_ANNOUNCE_PROBE
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(probe);

    // These handles remain in the supervisor, including if observation panics.
    let mut cleanup_task: Option<tokio::task::JoinHandle<crate::CleanupReport>> = None;
    let mut bash_task: Option<tokio::task::JoinHandle<tools::ToolRunResult>> = None;
    // Protect against dropping the supervisor itself before bounded joins.
    let mut cleanup_guard = AbortTaskOnDrop(None);
    let mut bash_guard = AbortTaskOnDrop(None);
    let backend = std::sync::Arc::new(crate::ClientTerminalBackend::new(
        crate::TerminalCaps::new(true)
            .remote()
            .with_timeout(Duration::from_secs(8))
            .with_peer(gateway.peer(), session.clone()),
        terminal_registry.clone(),
    ));

    let observed = tokio::time::timeout(
        Duration::from_secs(20),
        std::panic::AssertUnwindSafe(async {
            cell.handle()
                .inspect_local_accepted_with_exit(Some(actor_tx))
                .await
                .unwrap_or_else(|_| panic!("fixture actor probe failed"));
            let dir = _home.path().to_path_buf();
            let tool = tools::implementations::bash::BashTool {
                registry: std::sync::Arc::new(tools::BashRegistry::new()),
                state: std::sync::Arc::new(std::sync::Mutex::new(tools::ShellState::new(
                    dir.clone(),
                ))),
                tasks: std::sync::Arc::new(tools::TaskRegistry::new()),
                backend: backend.clone() as std::sync::Arc<dyn tools::CommandBackend>,
                pipe_drain_timeout: tools::DEFAULT_PIPE_DRAIN,
                background_max_runtime:
                    tools::implementations::bash::DEFAULT_BACKGROUND_MAX_RUNTIME,
                can_background_bash: true,
                auto_wake: true,
                finish_policy: tools::FinishPolicy::InteractiveRoot,
                defaults_seeded: std::sync::atomic::AtomicBool::new(false),
            };
            let ctx = tools::ToolContext::new(dir, tokio_util::sync::CancellationToken::new())
                .with_execution(protocol::ExecutionOwner {
                    session_id: session.clone(),
                    executor_id: None,
                    turn_id: None,
                })
                .with_terminal_observer(gate.clone());
            let cleanup_done = Arc::new(Notify::new());
            let bash_done = Arc::new(Notify::new());
            cleanup_task = Some(tokio::spawn({
                let registry = Arc::clone(&terminal_registry);
                let owner = owner.clone();
                let gate = gate.clone();
                let cleanup_done = Arc::clone(&cleanup_done);
                async move {
                    gate.entered.notified().await;
                    let report = registry.cleanup(owner).await;
                    cleanup_done.notify_one();
                    report
                }
            }));
            cleanup_guard.0 = cleanup_task.as_ref().map(|h| h.abort_handle());
            let bash_finished = Arc::clone(&bash_done);
            bash_task = Some(tokio::spawn(async move {
                let result = tool.run(
                    &ctx,
                    tools::implementations::bash::BashArgs {
                        command: "true".into(),
                        timeout: Some(15_000),
                        description: None,
                        block_until_ms: None,
                    },
                )
                .await;
                bash_finished.notify_one();
                result
            }));

            bash_guard.0 = bash_task.as_ref().map(|h| h.abort_handle());

            let mut count = 0usize;
            let mut total = 0usize;
            let mut creates = 0usize;
            let mut kills = 0usize;
            let mut releases = 0usize;
            let mut observer_return_allowed = false;
            let mut receipt_confirmed = false;
            let mut premature_release = None;
            let mut ids = std::collections::HashSet::new();
            let mut bytes = Vec::new();
            let completed = async {
                cleanup_done.notified().await;
                bash_done.notified().await;
            };
            tokio::pin!(completed);
            loop {
                let mut reader = (&mut client).take((65_537 - bytes.len()) as u64);
                let n = tokio::select! {
                    biased;
                    n = reader.read_until(b'\n', &mut bytes) => n.expect("fixture read failed"),
                    _ = waiting_for_operations.notified(), if !observer_return_allowed => {
                        assert_eq!((creates, kills, releases), (1, 1, 0));
                        assert_eq!(terminal_registry.live_identities(), [owner.key()]);
                        assert_eq!(backend.live_terminal_ids(), [TERM]);
                        observer_return_allowed = true;
                        gate.release();
                        continue;
                    }
                    _ = waiting_for_presentation.notified(), if observer_return_allowed && !receipt_confirmed => {
                        assert_eq!(releases, 0);
                        assert_eq!(backend.live_terminal_ids(), [TERM]);
                        gate.confirm(TERM);
                        receipt_confirmed = true;
                        continue;
                    }
                    _ = &mut completed, if releases != 0 => break,
                };
                count += 1;
                assert!(count <= 128, "frame count");
                assert!(
                    (n > 0 || !bytes.is_empty())
                        && bytes.len() <= 65_536
                        && bytes.last() == Some(&b'\n'),
                    "frame size or EOF"
                );
                total = total.checked_add(bytes.len()).expect("bytes");
                assert!(total <= 1024 * 1024, "frame total");
                let frame: serde_json::Value = serde_json::from_slice(&bytes)
                    .unwrap_or_else(|_| panic!("fixture frame JSON failed"));
                bytes.clear();
                let Some(method) = frame["method"].as_str() else {
                    continue;
                };
                let Some(id) = frame.get("id").filter(|v| !v.is_null()).cloned() else {
                    continue;
                };
                assert!(ids.insert(id.to_string()), "duplicate reverse request id");
                assert!(
                    frame["params"]["sessionId"] == session,
                    "fixture session mismatch"
                );
                let response = match method {
                    "terminal/create" => {
                        creates += 1;
                        assert_eq!(creates, 1);
                        assert!(
                            frame["params"]["sessionId"] == session,
                            "fixture session mismatch"
                        );
                        serde_json::json!({"terminalId": TERM})
                    }
                    "terminal/kill" => {
                        kills += 1;
                        assert_eq!((creates, kills, releases), (1, 1, 0));
                        assert!(
                            frame["params"]["terminalId"] == TERM,
                            "fixture terminal mismatch"
                        );
                        serde_json::json!({})
                    }
                    "terminal/release" => {
                        releases += 1;
                        assert_eq!((creates, kills, releases), (1, 1, 1));
                        assert!(
                            frame["params"]["terminalId"] == TERM,
                            "fixture terminal mismatch"
                        );
                        assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
                        assert_eq!(backend.creates(), 1);
                        assert_eq!(backend.client_cleanups(), 1);
                        assert_eq!(terminal_registry.live_identities(), [owner.key()]);
                        assert_eq!(backend.live_terminal_ids(), [TERM]);
                        if !receipt_confirmed {
                            premature_release = Some(if observer_return_allowed {
                                "before its presentation receipt was confirmed"
                            } else {
                                "before the terminal observer returned"
                            });
                            // Finish the actual wire cleanup even when the race occurs.
                            gate.release();
                            gate.confirm(TERM);
                            observer_return_allowed = true;
                            receipt_confirmed = true;
                        }
                        serde_json::json!({})
                    }
                    "terminal/wait_for_exit" | "terminal/output" => {
                        panic!("terminal cleanup admitted a new {method} request")
                    }
                    _ => panic!("unexpected reverse method"),
                };
                let reply = serde_json::json!({"jsonrpc":"2.0", "id":id, "result":response});
                client
                    .get_mut()
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .unwrap_or_else(|_| panic!("fixture write failed"));
                client
                    .get_mut()
                    .flush()
                    .await
                    .unwrap_or_else(|_| panic!("fixture flush failed"));
            }
            assert_eq!((creates, kills, releases), (1, 1, 1));
            assert!(observer_return_allowed && receipt_confirmed);
            premature_release
        })
        .catch_unwind(),
    )
    .await;

    // Gate is always opened before any join or transport shutdown, including
    // panic, peer overflow, cancellation or timeout in the observation.
    drop(gate_guard);
    let connection_closed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        (cell.inner.links.close_connection)();
    }))
    .is_ok();
    macro_rules! bounded {
        ($future:expr) => {
            match tokio::time::timeout(
                Duration::from_secs(3),
                std::panic::AssertUnwindSafe($future).catch_unwind(),
            )
            .await
            {
                Ok(Ok(value)) => Some(value),
                _ => None,
            }
        };
    }
    let sampler_idle = bounded!(sampler_probe.wait_until_idle()).is_some();
    drop(sampler_probe);
    let eof = bounded!(async {
        let mut bytes = Vec::new();
        let done = (&mut client)
            .take(1024 * 1024 + 1)
            .read_to_end(&mut bytes)
            .await;
        done.is_ok() && bytes.len() <= 1024 * 1024
    }) == Some(true);
    drop(client);
    let control = gateway.control();
    let termination = bounded!(control.wait_termination()).is_some();

    // Read only whether a handle was created; leave cleanup and joins unchanged.
    let cleanup_task_present = cleanup_task.is_some();
    let cleanup_result = if let Some(mut task) = cleanup_task.take() {
        match tokio::time::timeout(Duration::from_secs(3), &mut task).await {
            Ok(result) => Some(result),
            Err(_) => {
                task.abort();
                let _ = tokio::time::timeout(Duration::from_secs(3), &mut task).await;
                None
            }
        }
    } else {
        None
    };
    let bash_result = if let Some(mut task) = bash_task.take() {
        match tokio::time::timeout(Duration::from_secs(3), &mut task).await {
            Ok(result) => Some(result),
            Err(_) => {
                task.abort();
                let _ = tokio::time::timeout(Duration::from_secs(3), &mut task).await;
                None
            }
        }
    } else {
        None
    };
    if cleanup_result.is_some() {
        let _ = cleanup_guard.0.take();
    }
    if bash_result.is_some() {
        let _ = bash_guard.0.take();
    }
    drop(cleanup_guard);
    drop(bash_guard);
    let probe_valid = {
        let mut slot = crate::client_terminal::TEST_ANNOUNCE_PROBE
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        slot.take()
            .is_some_and(|p| p.labels > 0 && p.releases == 1 && !p.conflict && p.snapshot == 2)
    };
    let terminal_empty = terminal_registry.live_count() == 0;
    let mut driver_aborted = false;
    let joined = match tokio::time::timeout(Duration::from_secs(3), &mut driver).await {
        Ok(result) => Some(result),
        Err(_) => {
            driver_aborted = true;
            driver.abort();
            let _ = tokio::time::timeout(Duration::from_secs(3), &mut driver).await;
            None
        }
    };
    let normal_driver = matches!(&joined, Some(Ok(Ok(())))) && !driver_aborted;
    let pre_barrier = if normal_driver && termination {
        bounded!(gateway.lifecycle().wait_receipt_tasks_for_test()).is_some()
    } else {
        false
    };
    let close = bounded!(gateway.lifecycle().close(&session));
    let actor_shutdown = bounded!(cell.handle().shutdown());
    let history_shutdown = bounded!(cell.handle().shutdown_history());
    let actor_end = bounded!(actor_rx);
    let actor_closed = bounded!(async {
        while !actor.exited() {
            tokio::task::yield_now().await;
        }
    })
    .is_some();
    let post_barrier = if normal_driver && termination {
        bounded!(gateway.lifecycle().wait_receipt_tasks_for_test()).is_some()
    } else {
        false
    };
    let snapshots = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        (
            gateway.lifecycle().receipt_count_for_test() == 0,
            !gateway.lifecycle().contains(&session) && gateway.session_count() == 0,
            registry.live_count() == 0,
        )
    }))
    .ok();
    let (receipts_empty, session_gone, registry_empty) = snapshots.unwrap_or((false, false, false));
    shutdown.cancel();
    let mut watcher_aborted = false;
    let watcher_joined = if let Some(task) = watcher.as_mut() {
        match tokio::time::timeout(Duration::from_secs(3), &mut *task).await {
            Ok(result) => Some(result),
            Err(_) => {
                watcher_aborted = true;
                task.abort();
                let _ = tokio::time::timeout(Duration::from_secs(3), &mut *task).await;
                None
            }
        }
    } else {
        None
    };
    let watcher_normal = matches!(&watcher_joined, Some(Ok(()))) && !watcher_aborted;
    if joined.is_some() {
        let _ = driver_guard.0.take();
    }
    if watcher_joined.is_some() {
        let _ = watcher_guard.0.take();
    }
    drop(driver_guard);
    drop(watcher_guard);
    drop(watcher);
    drop(driver);
    drop(control);
    drop(backend);
    drop(terminal_registry);
    drop(registry);
    drop(cell);
    drop(gateway);
    drop(shutdown);
    let gateway_released = tokio::time::timeout(Duration::from_secs(3), async {
        while weak_gateway.upgrade().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .is_ok();
    let close_ok = matches!(&close, Some(Ok(report)) if report.failed.is_empty() && report.unconfirmed.is_empty());
    let cleanup_ok = terminal_empty
        && matches!(&cleanup_result, Some(Ok(report)) if report.confirmed == 1 && report.failed.is_empty() && report.unconfirmed.is_empty());
    let bash_interrupted = matches!(&bash_result, Some(Ok(result))
        if result.outcome == protocol::InvocationOutcome::Failed
            && result.prompt_text.starts_with("failed to wait for command: backend I/O error")
            && result.prompt_text.contains("command completion unconfirmed"));
    let clean = connection_closed
        && sampler_idle
        && eof
        && termination
        && normal_driver
        && pre_barrier
        && post_barrier
        && receipts_empty
        && session_gone
        && registry_empty
        && close_ok
        && matches!(&actor_shutdown, Some(Ok(())))
        && matches!(&history_shutdown, Some(Ok(())))
        && matches!(&actor_end, Some(Ok(())))
        && actor_closed
        && watcher_normal
        && gateway_released
        && cleanup_ok
        && bash_interrupted;
    // Format fixed field names and booleans only, as part of the existing panic.
    assert!(
        clean,
        concat!(
            "race fixture inconclusive: cleanup UNKNOWN\n",
            "TASK5_CLEANUP_UNCONFIRMED connection_closed={},sampler_idle={},eof={},termination={},normal_driver={},pre_barrier={},post_barrier={},receipts_empty={},session_gone={},registry_empty={},close_ok={},actor_shutdown={},history_shutdown={},actor_end={},actor_closed={},watcher_normal={},gateway_released={},terminal_empty={},cleanup_ok={},bash_interrupted={}\n",
            "TASK5_CLEANUP_DETAIL task_missing={},join_timeout={},join_error={},join_cancelled={},join_panicked={},report_confirmed_zero={},report_confirmed_many={},report_failed_nonempty={},report_unconfirmed_nonempty={}"
        ),
        !connection_closed,
        !sampler_idle,
        !eof,
        !termination,
        !normal_driver,
        !pre_barrier,
        !post_barrier,
        !receipts_empty,
        !session_gone,
        !registry_empty,
        !close_ok,
        !matches!(&actor_shutdown, Some(Ok(()))),
        !matches!(&history_shutdown, Some(Ok(()))),
        !matches!(&actor_end, Some(Ok(()))),
        !actor_closed,
        !watcher_normal,
        !gateway_released,
        !terminal_empty,
        !cleanup_ok,
        !bash_interrupted,
        !cleanup_task_present,
        cleanup_task_present && cleanup_result.is_none(),
        matches!(&cleanup_result, Some(Err(_))),
        matches!(&cleanup_result, Some(Err(error)) if error.is_cancelled()),
        matches!(&cleanup_result, Some(Err(error)) if error.is_panic()),
        matches!(&cleanup_result, Some(Ok(report)) if report.confirmed == 0),
        matches!(&cleanup_result, Some(Ok(report)) if report.confirmed > 1),
        matches!(&cleanup_result, Some(Ok(report)) if !report.failed.is_empty()),
        matches!(&cleanup_result, Some(Ok(report)) if !report.unconfirmed.is_empty()),
    );
    let premature_release = match observed {
        Ok(Ok(result)) => result,
        _ => panic!("race fixture inconclusive: observation UNKNOWN"),
    };
    if let Some(stage) = premature_release {
        panic!("terminal/release sent {stage}");
    }
    assert!(
        probe_valid
            && gate.calls.load(Ordering::SeqCst) == 1
            && !gate.timed_out.load(Ordering::SeqCst),
        "release must wait for the receipt attached to the observed terminal"
    );
}

async fn run_v2_sample_and_resume(
    sampler: sampler::SamplerHandle,
    before_resume: impl FnOnce(&std::path::Path),
) -> (Vec<Value>, Vec<Value>) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    let (home, gateway, cell, driver, mut client) = fixture_for_sampler(2, sampler).await;
    let session_id = cell.native_id();
    let prompt = serde_json::json!({
        "jsonrpc": "2.0",
        "id": "pause-turn-prompt",
        "method": "session/prompt",
        "params": {
            "sessionId": session_id,
            "prompt": [{"type": "text", "text": "scan and finish"}]
        }
    });
    client
        .get_mut()
        .write_all(format!("{prompt}\n").as_bytes())
        .await
        .unwrap();

    let mut frames = Vec::new();
    let mut prompt_reply = false;
    let mut idle_stop_reason = None;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !(prompt_reply && idle_stop_reason.is_some()) {
            let mut line = String::new();
            assert_ne!(client.read_line(&mut line).await.unwrap(), 0);
            let frame: Value = serde_json::from_str(&line).unwrap();
            if frame["id"] == "pause-turn-prompt" {
                assert!(frame.get("result").is_some(), "{frame}");
                prompt_reply = true;
            }
            if frame["params"]["update"]["sessionUpdate"] == "state_update"
                && frame["params"]["update"]["state"] == "idle"
            {
                idle_stop_reason = frame["params"]["update"]["stopReason"]
                    .as_str()
                    .map(str::to_owned);
            }
            frames.push(frame);
        }
    })
    .await
    .expect("pause_turn continuation turn must reach idle");

    assert_eq!(idle_stop_reason.as_deref(), Some("end_turn"));

    gateway.lifecycle().close(&session_id).await.unwrap();
    before_resume(&cell.inner.handle.session_path());
    let resumed = identity_rpc(
        &mut client,
        "pause-turn-resume",
        "session/resume",
        serde_json::json!({
            "sessionId": session_id,
            "cwd": home.path(),
            "mcpServers": [],
            "replayFrom": {"type": "start"}
        }),
    )
    .await;
    gateway.lifecycle().close(&session_id).await.unwrap();
    driver.abort();
    (frames, resumed)
}

#[tokio::test]
async fn pause_turn_continuation_completes_as_end_turn_with_distinct_v2_messages() {
    let mut paused = protocol::ConversationResponse::assistant("Scanning...", vec![]);
    paused.stop_reason = Some(protocol::StopReason::PauseTurn);
    let mut completed = protocol::ConversationResponse::assistant("All done.", vec![]);
    completed.stop_reason = Some(protocol::StopReason::Stop);

    let (sampler, probe) = sampler::scripted_handle(vec![
        sampler::ScriptedResponse::Events(vec![
            sampler::SamplingEvent::TextDelta {
                request_id: String::new(),
                text: "Scanning...".into(),
            },
            sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: paused,
            },
        ]),
        sampler::ScriptedResponse::Events(vec![
            sampler::SamplingEvent::TextDelta {
                request_id: String::new(),
                text: "All done.".into(),
            },
            sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: completed,
            },
        ]),
    ]);
    let (frames, resumed) = run_v2_sample_and_resume(sampler, |_| {}).await;
    assert_eq!(probe.submits.load(Ordering::SeqCst), 2);

    let live = v2_agent_messages(&frames);
    assert_eq!(live.len(), 2);
    assert!(live
        .iter()
        .all(|row| row["sessionUpdate"] == "agent_message"));
    assert_ne!(live[0]["messageId"], live[1]["messageId"]);
    assert_eq!(live[0]["content"][0]["text"], "Scanning...");
    assert_eq!(live[1]["content"][0]["text"], "All done.");
    assert_eq!(v2_agent_messages(&resumed), live);
}

#[tokio::test]
async fn pause_turn_with_mid_turn_interjection_replays_post_steer_assistant_once() {
    let mut paused = protocol::ConversationResponse::assistant("Scanning...", vec![]);
    paused.stop_reason = Some(protocol::StopReason::PauseTurn);
    let (sampler, _) = sampler::scripted_handle(vec![
        sampler::ScriptedResponse::Events(vec![
            sampler::SamplingEvent::TextDelta {
                request_id: String::new(),
                text: "Scanning...".into(),
            },
            sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: paused,
            },
        ]),
        phased_sample("Checking.", "Ready.", "Ready.", protocol::StopReason::Stop),
    ]);
    let (live, resumed) = run_v2_sample_and_resume(sampler, |path| {
        let interjection = serde_json::to_string(&protocol::ConversationItem::interjection_user(
            "focus on lib.rs",
        ))
        .unwrap();
        let mut lines: Vec<String> = std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        let insert_at = lines
            .iter()
            .position(|line| {
                serde_json::from_str::<Value>(line)
                    .ok()
                    .is_some_and(|v| v["type"] == "assistant" && v["content"] == "Scanning...")
            })
            .expect("Scanning... assistant row must exist")
            + 1;
        lines.insert(insert_at, interjection);
        std::fs::write(path, lines.join("\n") + "\n").unwrap();
    })
    .await;

    let live_messages = v2_agent_messages(&live);
    assert_eq!(live_messages.len(), 2);
    let replay_messages = v2_agent_messages(&resumed);
    assert_eq!(replay_messages.len(), 2, "{replay_messages:?}");
    assert_eq!(replay_messages, live_messages);

    let timeline: Vec<(&str, &str)> = resumed
        .iter()
        .filter_map(|frame| {
            let update = &frame["params"]["update"];
            let kind = update["sessionUpdate"].as_str()?;
            let text = update["content"][0]["text"].as_str()?;
            Some((kind, text))
        })
        .collect();
    assert!(
        timeline.windows(4).any(|w| w
            == [
                ("user_message", "scan and finish"),
                ("agent_message", "Scanning..."),
                ("user_message", "focus on lib.rs"),
                ("agent_message", "Checking.Ready."),
            ]),
        "interjection and post-steer assistant must replay once in order: {timeline:?}"
    );
}

fn v2_agent_messages(frames: &[Value]) -> Vec<&Value> {
    frames
        .iter()
        .map(|frame| &frame["params"]["update"])
        .filter(|update| {
            matches!(
                update["sessionUpdate"].as_str(),
                Some("agent_message" | "agent_message_chunk")
            )
        })
        .collect()
}

fn phased_sample(
    first: &str,
    second: &str,
    final_delta: &str,
    stop_reason: protocol::StopReason,
) -> sampler::ScriptedResponse {
    let response = protocol::ConversationResponse {
        items: vec![
            protocol::ConversationItem::assistant_with_phase(
                first,
                vec![],
                Some(protocol::AssistantPhase::Commentary),
            ),
            protocol::ConversationItem::assistant_with_phase(
                second,
                vec![],
                Some(protocol::AssistantPhase::FinalAnswer),
            ),
        ],
        stop_reason: Some(stop_reason),
        ..Default::default()
    };
    sampler::ScriptedResponse::Events(vec![
        sampler::SamplingEvent::TextDelta {
            request_id: String::new(),
            text: first.into(),
        },
        sampler::SamplingEvent::TextDelta {
            request_id: String::new(),
            text: final_delta.into(),
        },
        sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response,
        },
    ])
}

#[tokio::test]
async fn multiphase_sample_replays_each_streamed_byte_once() {
    let (sampler, _) = sampler::scripted_handle(vec![phased_sample(
        "Checking.",
        "Ready.",
        "Ready.",
        protocol::StopReason::Stop,
    )]);
    let (live, replay) = run_v2_sample_and_resume(sampler, |_| {}).await;
    let live = v2_agent_messages(&live);
    assert_eq!(live.len(), 1);
    assert_eq!(live[0]["content"][0]["text"], "Checking.Ready.");
    assert_eq!(v2_agent_messages(&replay), live);
}

#[tokio::test]
async fn multiphase_sample_repairs_only_its_own_missing_suffix() {
    let mut next = protocol::ConversationResponse::assistant("就绪。", vec![]);
    next.stop_reason = Some(protocol::StopReason::Stop);
    let (sampler, _) = sampler::scripted_handle(vec![
        phased_sample("检查。", "就绪。", "就", protocol::StopReason::PauseTurn),
        sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response: next,
        }]),
    ]);
    let (live, replay) = run_v2_sample_and_resume(sampler, |_| {}).await;
    let live = v2_agent_messages(&live);
    let replay = v2_agent_messages(&replay);
    assert_eq!(replay.len(), 3, "{replay:?}");
    assert_eq!(replay[0], live[0]);
    assert_eq!(replay[0]["content"][0]["text"], "检查。就");
    assert_eq!(replay[1]["sessionUpdate"], "agent_message_chunk");
    assert_eq!(replay[1]["messageId"], replay[0]["messageId"]);
    assert_eq!(replay[1]["content"]["text"], "绪。");
    assert_ne!(replay[2]["messageId"], replay[0]["messageId"]);
    assert_eq!(replay[2]["content"][0]["text"], "就绪。");
}

#[tokio::test]
async fn multiphase_sample_without_stored_spans_preserves_each_native_body() {
    for missing_first_phase in [false, true] {
        let mut next = protocol::ConversationResponse::assistant("Ready.", vec![]);
        next.stop_reason = Some(protocol::StopReason::Stop);
        let (sampler, _) = sampler::scripted_handle(vec![
            phased_sample(
                "Checking.",
                "Ready.",
                "Ready.",
                protocol::StopReason::PauseTurn,
            ),
            sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: next,
            }]),
        ]);
        let (live, replay) = run_v2_sample_and_resume(sampler, |path| {
            let mut removed = 0;
            let mut history = String::new();
            for line in std::fs::read_to_string(path).unwrap().lines() {
                let mut row: Value = serde_json::from_str(line).unwrap();
                if missing_first_phase && row["phase"] == "commentary" {
                    row.as_object_mut().unwrap().remove("phase");
                }
                if let Some(display) = row.get_mut("display").and_then(Value::as_object_mut) {
                    removed += usize::from(display.remove("stream").is_some());
                }
                history.push_str(&row.to_string());
                history.push('\n');
            }
            assert_eq!(removed, 2);
            std::fs::write(path, history).unwrap();
        })
        .await;
        let live = v2_agent_messages(&live);
        let replay = v2_agent_messages(&replay);
        let texts: Vec<_> = replay
            .iter()
            .map(|update| update["content"][0]["text"].as_str())
            .collect();
        assert_eq!(texts, [Some("Checking."), Some("Ready."), Some("Ready.")]);
        assert_eq!(replay[0]["messageId"], live[0]["messageId"]);
        assert_ne!(replay[1]["messageId"], replay[2]["messageId"]);
    }
}

#[tokio::test]
async fn v2_clear_precedes_a_separate_terminal_answer_in_live_and_replay() {
    use sampler::SamplingEvent;
    let mut response = protocol::ConversationResponse::assistant("Ready.", vec![]);
    response.stop_reason = Some(protocol::StopReason::Stop);
    let events = vec![
        SamplingEvent::TextDelta {
            request_id: String::new(),
            text: "Checking.".into(),
        },
        SamplingEvent::ReasoningDelta {
            request_id: String::new(),
            text: "Progress.".into(),
        },
        SamplingEvent::TextDelta {
            request_id: String::new(),
            text: String::new(),
        },
        SamplingEvent::Completed {
            request_id: String::new(),
            response,
        },
    ];
    let (sampler, _) = sampler::scripted_handle(vec![sampler::ScriptedResponse::Events(events)]);
    let (live, replay) = run_v2_sample_and_resume(sampler, |_| {}).await;
    let messages = v2_agent_messages(&live);
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0]["content"][0]["text"], "Checking.");
    assert_eq!(messages[1]["sessionUpdate"], "agent_message");
    assert!(messages[1]["content"].is_null());
    assert_eq!(messages[1]["messageId"], messages[0]["messageId"]);
    assert_eq!(messages[2]["content"][0]["text"], "Ready.");
    assert_ne!(messages[2]["messageId"], messages[0]["messageId"]);
    assert_eq!(v2_agent_messages(&replay), messages);
}

#[tokio::test]
async fn multiphase_sample_does_not_claim_an_earlier_uncommitted_stream() {
    let previous = protocol::ConversationResponse {
        stop_reason: Some(protocol::StopReason::PauseTurn),
        ..Default::default()
    };
    let mut next = phased_sample("Checking.", "Ready.", "", protocol::StopReason::Stop);
    let sampler::ScriptedResponse::Events(events) = &mut next else {
        unreachable!()
    };
    events.retain(|event| matches!(event, sampler::SamplingEvent::Completed { .. }));
    let (sampler, _) = sampler::scripted_handle(vec![
        sampler::ScriptedResponse::Events(vec![
            sampler::SamplingEvent::TextDelta {
                request_id: String::new(),
                text: "Checking.Ready.".into(),
            },
            sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: previous,
            },
        ]),
        next,
    ]);
    let (live, replay) = run_v2_sample_and_resume(sampler, |_| {}).await;
    let live = v2_agent_messages(&live);
    let replay = v2_agent_messages(&replay);
    assert_eq!(replay.len(), 3, "{replay:?}");
    assert_eq!(replay, live);
    assert_eq!(replay[0]["content"][0]["text"], "Checking.Ready.");
    assert_eq!(replay[1]["content"][0]["text"], "Checking.");
    assert_eq!(replay[2]["content"][0]["text"], "Ready.");
    assert_ne!(replay[0]["messageId"], replay[1]["messageId"]);
    assert_ne!(replay[0]["messageId"], replay[2]["messageId"]);
    assert_ne!(replay[1]["messageId"], replay[2]["messageId"]);
}

#[tokio::test]
async fn multiphase_sample_repairs_a_truncated_journal_after_its_public_thought() {
    let mut sample = phased_sample("Checking.", "Ready.", "Ready.", protocol::StopReason::Stop);
    let sampler::ScriptedResponse::Events(events) = &mut sample else {
        unreachable!()
    };
    events.insert(
        1,
        sampler::SamplingEvent::ReasoningDelta {
            request_id: String::new(),
            text: "Progress.".into(),
        },
    );
    let (sampler, _) = sampler::scripted_handle(vec![sample]);
    let (live, replay) = run_v2_sample_and_resume(sampler, |path| {
        let path = chat::projection_path(path);
        let mut removed = 0;
        let kept = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .filter(|line| {
                let row: Value = serde_json::from_str(line).unwrap();
                let update = &row["payload"]["update"];
                let missing = update["sessionUpdate"] == "agent_message_chunk"
                    && update["content"]["text"] == "Ready.";
                removed += usize::from(missing);
                !missing
            })
            .map(str::to_owned)
            .collect::<Vec<_>>();
        assert_eq!(removed, 1);
        std::fs::write(path, kept.join("\n") + "\n").unwrap();
    })
    .await;
    let text_updates = |frames: Vec<Value>| -> Vec<Value> {
        frames
            .into_iter()
            .map(|mut frame| frame["params"]["update"].take())
            .filter(|update| {
                matches!(
                    update["sessionUpdate"].as_str(),
                    Some(
                        "agent_message"
                            | "agent_message_chunk"
                            | "agent_thought"
                            | "agent_thought_chunk"
                    )
                )
            })
            .collect()
    };
    let live = text_updates(live);
    assert_eq!(live.len(), 3);
    assert_eq!(live[1]["sessionUpdate"], "agent_thought");
    assert_eq!(text_updates(replay), live);
}

#[tokio::test]
async fn multiphase_sample_with_reordered_deltas_replays_the_native_bodies_once() {
    let mut sample = phased_sample("Checking.", "Ready.", "Ready.", protocol::StopReason::Stop);
    let sampler::ScriptedResponse::Events(events) = &mut sample else {
        unreachable!()
    };
    events.swap(0, 1);
    let (sampler, _) = sampler::scripted_handle(vec![sample]);
    let (live, replay) = run_v2_sample_and_resume(sampler, |_| {}).await;
    let live = v2_agent_messages(&live);
    let replay = v2_agent_messages(&replay);
    assert_eq!(live[0]["content"][0]["text"], "Ready.Checking.");
    let texts: Vec<_> = replay
        .iter()
        .map(|update| update["content"][0]["text"].as_str())
        .collect();
    assert_eq!(texts, [Some("Checking."), Some("Ready.")]);
    assert_eq!(replay[0]["messageId"], live[0]["messageId"]);
}

struct GatedSkillSource {
    entered: Arc<tokio::sync::Notify>,
}

impl shell::DiscoverySource for GatedSkillSource {
    fn read(
        &self,
        _path: std::path::PathBuf,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<u8>, shell::SkillSourceError>> + Send>,
    > {
        let entered = Arc::clone(&self.entered);
        Box::pin(async move {
            entered.notify_one();
            std::future::pending().await
        })
    }

    fn list(
        &self,
        _path: std::path::PathBuf,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<Vec<shell::SkillSourceEntry>, shell::SkillSourceError>,
                > + Send,
        >,
    > {
        let entered = Arc::clone(&self.entered);
        Box::pin(async move {
            entered.notify_one();
            std::future::pending().await
        })
    }
}

async fn read_acp_frame(client: &mut tokio::io::BufReader<tokio::io::DuplexStream>) -> Value {
    use tokio::io::AsyncBufReadExt;

    let mut line = Vec::new();
    let count = tokio::time::timeout(Duration::from_secs(15), client.read_until(b'\n', &mut line))
        .await
        .expect("acp frame deadline")
        .expect("acp frame read");
    assert!((1..=65536).contains(&count), "acp frame size");
    serde_json::from_slice(&line).expect("acp frame JSON")
}

async fn run_acp_dirty_skill_and_cancel_case(version: u64) {
    use tokio::io::AsyncWriteExt;

    let (sampler, probe) = sampler::scripted_handle(vec![sampler::ScriptedResponse::Events(vec![
        sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response: protocol::ConversationResponse::assistant("acp fresh skill ok", vec![]),
        },
    ])]);
    let (home, _gateway, cell, mut driver, mut client) = tokio::time::timeout(
        Duration::from_secs(15),
        fixture_for_terminal_sampler_in_namespace(
            version,
            sampler,
            256 * 1024,
            None,
            None,
            true,
            false,
            "local",
        ),
    )
    .await
    .expect("acp dirty skill fixture setup");
    let _cleanup = AbortTaskOnDrop(Some(driver.abort_handle()));

    // 1. Write new SKILL.md on disk & mark skills dirty before any idle refresh happens.
    let skill_path = home.path().join(".tandrio/skills/acp-fresh/SKILL.md");
    std::fs::create_dir_all(skill_path.parent().unwrap()).unwrap();
    std::fs::write(
        &skill_path,
        "---\nname: acp-fresh\ndescription: acp fresh\n---\nACP-FRESH-BODY\n",
    )
    .unwrap();
    cell.handle().extensions().mark_skills_dirty();

    let fresh_req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": "p-fresh",
        "method": "session/prompt",
        "params": {
            "sessionId": cell.native_id(),
            "prompt": [{"type": "text", "text": "/acp-fresh"}]
        }
    });
    client
        .get_mut()
        .write_all(format!("{fresh_req}\n").as_bytes())
        .await
        .unwrap();

    loop {
        let frame = read_acp_frame(&mut client).await;
        assert!(frame["error"].is_null(), "unexpected error frame: {frame}");
        if version == 1 && frame["id"] == "p-fresh" {
            assert_eq!(frame["result"]["stopReason"], "end_turn");
            break;
        }
        if version == 2
            && frame["method"] == "session/update"
            && frame["params"]["update"]["state"] == "idle"
        {
            assert_eq!(frame["params"]["update"]["stopReason"], "end_turn");
            break;
        }
    }
    assert!(
        probe
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|req| req.items.iter().any(|item| matches!(
                item,
                protocol::ConversationItem::User(u) if u.content.contains("ACP-FRESH-BODY")
            ))),
        "ACP v{version} dirty skill prompt must resolve ACP-FRESH-BODY"
    );

    // 2. Verify /reload command executes cleanly via ACP CommandExecutor:
    // under "local" namespace, /reload updates skills and AGENTS.md cleanly.
    std::fs::write(home.path().join("AGENTS.md"), "ACP-RELOAD-RULE\n").unwrap();
    std::fs::write(
        &skill_path,
        "---\nname: acp-fresh\ndescription: acp fresh v2\n---\nACP-FRESH-BODY\n",
    )
    .unwrap();
    let reload_req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": "p-reload",
        "method": "session/prompt",
        "params": {
            "sessionId": cell.native_id(),
            "prompt": [{"type": "text", "text": "/reload"}]
        }
    });
    client
        .get_mut()
        .write_all(format!("{reload_req}\n").as_bytes())
        .await
        .unwrap();
    loop {
        let frame = read_acp_frame(&mut client).await;
        assert!(frame["error"].is_null(), "unexpected reload error: {frame}");
        if version == 1 && frame["id"] == "p-reload" {
            assert_eq!(frame["result"]["stopReason"], "end_turn");
            break;
        }
        if version == 2
            && frame["method"] == "session/update"
            && frame["params"]["update"]["state"] == "idle"
        {
            break;
        }
    }
    assert!(
        cell.handle()
            .skills_status()
            .iter()
            .any(|s| s.name == "acp-fresh" && s.description == "acp fresh v2"),
        "/reload must update skill catalog under ACP"
    );
    let sys0 = match &cell.handle().items().await.unwrap()[0] {
        protocol::ConversationItem::System(s) => s.content.clone(),
        other => panic!("expected System[0], got {other:?}"),
    };
    assert!(
        sys0.contains("ACP-RELOAD-RULE"),
        "local ACP /reload must reload AGENTS.md"
    );

    // 3. Cancel during hanging preview_fresh_skills must return Cancelled cleanly (never Internal error).
    let entered = Arc::new(tokio::sync::Notify::new());
    cell.handle()
        .extensions()
        .set_discovery_source(Some(Arc::new(GatedSkillSource {
            entered: Arc::clone(&entered),
        })));
    cell.handle().extensions().mark_skills_dirty();

    let cancel_req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": "p-cancel",
        "method": "session/prompt",
        "params": {
            "sessionId": cell.native_id(),
            "prompt": [{"type": "text", "text": "/acp-cancel-skill"}]
        }
    });
    client
        .get_mut()
        .write_all(format!("{cancel_req}\n").as_bytes())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(15), entered.notified())
        .await
        .expect("preview_fresh_skills entered gated discovery source");

    let cancel_notif = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "session/cancel",
        "params": {"sessionId": cell.native_id()}
    });
    client
        .get_mut()
        .write_all(format!("{cancel_notif}\n").as_bytes())
        .await
        .unwrap();

    loop {
        let frame = read_acp_frame(&mut client).await;
        if frame["id"] == "p-cancel" {
            if version == 1 {
                assert_eq!(frame["result"]["stopReason"], "cancelled", "{frame}");
                assert!(frame["error"].is_null(), "{frame}");
            } else {
                // v2 either replies with REQUEST_CANCELLED (-32800) before idle OR settles cleanly; must NOT be -32603 Internal error.
                assert_ne!(frame["error"]["code"], -32603, "{frame}");
            }
            break;
        }
    }

    (cell.inner.links.close_connection)();
    drop(client);
    let _ = tokio::time::timeout(Duration::from_secs(3), &mut driver).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_agent_write_skill_md_allows_direct_slash_invocation_and_cancel_mid_turn() {
    run_acp_dirty_skill_and_cancel_case(1).await;
    run_acp_dirty_skill_and_cancel_case(2).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_deleted_dirty_skill_returns_unknown_command_instead_of_skill_turn_error() {
    use tokio::io::AsyncWriteExt;

    let (sampler, probe) = sampler::scripted_handle(vec![sampler::ScriptedResponse::Events(vec![
        sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response: protocol::ConversationResponse::assistant("acp fresh skill ok", vec![]),
        },
    ])]);
    let (home, _gateway, cell, mut driver, mut client) = tokio::time::timeout(
        Duration::from_secs(15),
        fixture_for_terminal_sampler_in_namespace(
            1,
            sampler,
            256 * 1024,
            None,
            None,
            true,
            false,
            "local",
        ),
    )
    .await
    .expect("acp deleted dirty skill fixture setup");
    let _cleanup = AbortTaskOnDrop(Some(driver.abort_handle()));

    let skill_path = home.path().join(".tandrio/skills/acp-fresh/SKILL.md");
    std::fs::create_dir_all(skill_path.parent().unwrap()).unwrap();
    std::fs::write(
        &skill_path,
        "---\nname: acp-fresh\ndescription: acp fresh\n---\nACP-FRESH-BODY\n",
    )
    .unwrap();
    cell.handle().extensions().mark_skills_dirty();

    let fresh_req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": "p-fresh",
        "method": "session/prompt",
        "params": {
            "sessionId": cell.native_id(),
            "prompt": [{"type": "text", "text": "/acp-fresh"}]
        }
    });
    client
        .get_mut()
        .write_all(format!("{fresh_req}\n").as_bytes())
        .await
        .unwrap();
    loop {
        let frame = read_acp_frame(&mut client).await;
        assert!(frame["error"].is_null(), "unexpected error frame: {frame}");
        if frame["id"] == "p-fresh" {
            assert_eq!(frame["result"]["stopReason"], "end_turn");
            break;
        }
    }

    // Delete the skill on disk and mark dirty; invoking `/acp-fresh` must refresh skills first,
    // treat `/acp-fresh` as an unknown command (local reply), and NOT return `-32600 skill prompts are turns`.
    std::fs::remove_file(&skill_path).unwrap();
    cell.handle().extensions().mark_skills_dirty();

    let deleted_req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": "p-deleted",
        "method": "session/prompt",
        "params": {
            "sessionId": cell.native_id(),
            "prompt": [{"type": "text", "text": "/acp-fresh"}]
        }
    });
    client
        .get_mut()
        .write_all(format!("{deleted_req}\n").as_bytes())
        .await
        .unwrap();
    let mut saw_unknown_text = false;
    loop {
        let frame = read_acp_frame(&mut client).await;
        assert!(
            frame["error"].is_null(),
            "deleted dirty skill must not fail with RPC error: {frame}"
        );
        if frame["method"] == "session/update" {
            let chunk = frame["params"]["update"]["content"]["text"]
                .as_str()
                .unwrap_or_default();
            if chunk.contains("unknown command: /acp-fresh") {
                saw_unknown_text = true;
            }
        }
        if frame["id"] == "p-deleted" {
            assert_eq!(frame["result"]["stopReason"], "end_turn");
            break;
        }
    }
    assert!(saw_unknown_text, "expected Unknown command update frame");
    assert_eq!(
        probe.requests.lock().unwrap().len(),
        1,
        "deleted skill must not reach the sampler"
    );

    (cell.inner.links.close_connection)();
    drop(client);
    let _ = tokio::time::timeout(Duration::from_secs(3), &mut driver).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_remote_namespace_blocks_host_disk_skill_and_agents_discovery() {
    use tokio::io::AsyncWriteExt;

    let (sampler, _probe) = sampler::scripted_handle(vec![]);
    let (home, _gateway, cell, mut driver, mut client) = tokio::time::timeout(
        Duration::from_secs(15),
        fixture_for_sampler_capacity_and_id_with_writer(1, sampler, 256 * 1024, None, None, true),
    )
    .await
    .expect("acp remote workspace fixture setup");
    let _cleanup = AbortTaskOnDrop(Some(driver.abort_handle()));

    let skill_path = home.path().join(".tandrio/skills/acp-fresh/SKILL.md");
    std::fs::create_dir_all(skill_path.parent().unwrap()).unwrap();
    std::fs::write(
        &skill_path,
        "---\nname: acp-fresh\ndescription: acp fresh\n---\nACP-FRESH-BODY\n",
    )
    .unwrap();
    std::fs::write(home.path().join("AGENTS.md"), "ACP-RELOAD-RULE\n").unwrap();
    cell.handle().extensions().mark_skills_dirty();

    let fresh_req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": "p-fresh",
        "method": "session/prompt",
        "params": {
            "sessionId": cell.native_id(),
            "prompt": [{"type": "text", "text": "/acp-fresh"}]
        }
    });
    client
        .get_mut()
        .write_all(format!("{fresh_req}\n").as_bytes())
        .await
        .unwrap();

    loop {
        let frame = read_acp_frame(&mut client).await;
        if frame["id"] == "p-fresh" {
            let msg = frame["error"]["message"].as_str().unwrap_or_default();
            assert!(
                msg.contains("no authorized workspace file source"),
                "expected remote discovery block, got: {frame}"
            );
            break;
        }
    }

    let sys0 = match &cell.handle().items().await.unwrap()[0] {
        protocol::ConversationItem::System(s) => s.content.clone(),
        other => panic!("expected System[0], got {other:?}"),
    };
    assert!(
        !sys0.contains("ACP-RELOAD-RULE"),
        "non-local ACP namespace without client FS must not read host disk AGENTS.md"
    );

    (cell.inner.links.close_connection)();
    drop(client);
    let _ = tokio::time::timeout(Duration::from_secs(3), &mut driver).await;
}
