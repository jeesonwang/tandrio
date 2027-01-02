//! In-memory ACP v1/v2 rig. Frames become visible only when the SDK flushes.
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::task::{Context, Poll};

use acp::{GatedWrite, SdkTransportControl, TransportBudgetSnapshot, WriteTicket};
use agent_client_protocol::schema::{v1, v2, ProtocolVersion};
use agent_client_protocol::{Agent, ByteStreams, Client, ConnectTo, Error, Responder};
use futures::io::AsyncWrite;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::sync::Notify;
use tokio::time::{timeout, Duration};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
use tokio_util::task::AbortOnDropHandle;

const SESSION: &str = "sess-wire";
const DUPLEX_BYTES: usize = 256 * 1024;

type TokioWrite = tokio_util::compat::Compat<tokio::io::WriteHalf<tokio::io::DuplexStream>>;
type TokioRead = tokio_util::compat::Compat<tokio::io::ReadHalf<tokio::io::DuplexStream>>;
type RawDuplex = (
    tokio::io::ReadHalf<tokio::io::DuplexStream>,
    tokio::io::WriteHalf<tokio::io::DuplexStream>,
);
type FlushedAgent = ByteStreams<FlushGate<TokioWrite>, TokioRead>;
type GatedAgent = ByteStreams<GatedWrite<TokioWrite>, TokioRead>;
type SplitDuplex = (
    TokioRead,
    TokioWrite,
    TokioRead,
    TokioWrite,
    Arc<Mutex<Vec<Vec<u8>>>>,
);

#[derive(Debug, Clone, PartialEq)]
pub struct HandshakeTrace {
    pub version: u32,
    pub updates: Vec<Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BatchExchange {
    pub responses: Value,
    pub empty_batch: Value,
}

pub struct AdmissionBarrier {
    pub control: SdkTransportControl,
    pub snapshot: TransportBudgetSnapshot,
    pub paused_ticket: WriteTicket,
    pub overflow_rejected: bool,
    pub prompt_cancel_roundtrip: bool,
    agent: AbortOnDropHandle<Result<(), Error>>,
    client: AbortOnDropHandle<()>,
}

impl AdmissionBarrier {
    pub async fn finish(self) {
        timeout(Duration::from_secs(10), self.client)
            .await
            .expect("admission client did not finish after the writer resumed")
            .expect("admission client failed");
        finish_agent(self.agent.detach()).await;
    }
}

pub struct PromptCloseBatch {
    pub prompt_message_id: String,
    pub close_ok: bool,
    pub config_ok: bool,
    pub replaced_message_id: bool,
    pub prompt_flush: u64,
    pub close_flush: u64,
    pub config_flush: u64,
    pub auto_cancel_sent: bool,
}

pub struct NullIdFlush {
    pub null_tickets: Vec<WriteTicket>,
    pub both_written: bool,
    pub write_error: String,
    pub flush_a: u64,
    pub flush_b: u64,
    pub queued_bytes_while_paused: usize,
    pub queued_bytes_after: usize,
    pub response: Value,
}

pub struct SdkWireRig;

impl SdkWireRig {
    pub async fn handshake(version: u32) -> HandshakeTrace {
        match version {
            1 => handshake_v1().await,
            2 => handshake_v2().await,
            other => panic!("unsupported ACP protocol version {other}"),
        }
    }

    pub async fn admission_barrier() -> AdmissionBarrier {
        let control = SdkTransportControl::new(128 * 1024 * 1024);
        let overflow_rejected = Arc::new(AtomicBool::new(false));
        let prompt_cancel_done = Arc::new(AtomicBool::new(false));
        let (client_io, agent_io) = gated_pipe(control.clone());
        let shared = Shared::new();
        let mut agent_task = AbortOnDropHandle::new(tokio::spawn({
            let router =
                admission_router(shared.clone(), control.clone(), overflow_rejected.clone());
            async move { router.connect_to(agent_io).await }
        }));
        let client_task = AbortOnDropHandle::new(tokio::spawn({
            let control = control.clone();
            let shared = shared.clone();
            let prompt_cancel_done = prompt_cancel_done.clone();
            async move { run_admission_client(shared, control, prompt_cancel_done, client_io).await }
        }));
        tokio::select! {
            result = timeout(Duration::from_secs(10), control.wait_ready()) => {
                result.expect("admission handler did not reach the write barrier");
            }
            result = &mut agent_task => {
                panic!("admission agent ended before the barrier: {result:?}");
            }
        }
        let snapshot = control.snapshot();
        let paused_ticket = control
            .notification_ticket()
            .expect("paused notification was not admitted");
        let prompt_cancel_roundtrip = shared.saw_permission.load(Ordering::SeqCst)
            && prompt_cancel_done.load(Ordering::SeqCst);
        // The handler stays inside dispatch until the test resumes the writer.
        AdmissionBarrier {
            agent: agent_task,
            client: client_task,
            control,
            snapshot,
            paused_ticket,
            overflow_rejected: overflow_rejected.load(Ordering::SeqCst),
            prompt_cancel_roundtrip,
        }
    }

    pub async fn prompt_close_batch() -> PromptCloseBatch {
        let control = SdkTransportControl::new(128 * 1024 * 1024);
        let (client_io, agent_io) = gated_pipe(control.clone());
        let agent_task = tokio::spawn({
            let router = batch_router(control.clone());
            async move { router.connect_to(agent_io).await }
        });
        let exchange = timeout(Duration::from_secs(10), run_batch_client(client_io))
            .await
            .expect("prompt+close/config batch timed out");
        finish_agent(agent_task).await;
        let prompt_key = response_key("prompt-1");
        let close_key = response_key("close-1");
        let config_key = response_key("config-1");
        PromptCloseBatch {
            prompt_message_id: exchange.prompt_message_id,
            close_ok: exchange.close_ok,
            config_ok: exchange.config_ok,
            replaced_message_id: exchange.replaced_message_id,
            prompt_flush: control.response_flush(&prompt_key).unwrap_or(0),
            close_flush: control.response_flush(&close_key).unwrap_or(0),
            config_flush: control.response_flush(&config_key).unwrap_or(0),
            auto_cancel_sent: exchange.auto_cancel_sent,
        }
    }

    pub async fn malformed_secret(canary: &str) -> String {
        install_canary_subscriber(canary);
        CANARY_HIT.store(false, Ordering::SeqCst);
        let pipe = raw_pipe();
        let agent_task = tokio::spawn({
            let agent = router(Shared::new());
            async move { agent.connect_to(pipe.agent).await }
        });
        let wire = timeout(Duration::from_secs(10), async move {
            let mut reader = tokio::io::BufReader::new(pipe.client.0);
            let mut writer = pipe.client.1;
            write_json(
                &mut writer,
                &serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {
                        "protocolVersion": 2,
                        "info": {"name": "tandrio-client", "version": "0.1.0"},
                        "capabilities": {}
                    }
                }),
            )
            .await;
            let _init = read_json(&mut reader).await;
            let malformed = format!("{{{canary}");
            writer
                .write_all(format!("{malformed}\n").as_bytes())
                .await
                .expect("write malformed frame");
            writer.flush().await.expect("flush malformed frame");
            let error = read_json(&mut reader).await;
            serde_json::to_string(&error).expect("serialize parse error")
        })
        .await
        .unwrap_or_else(|_| panic!("malformed secret exchange timed out"));
        finish_agent(agent_task).await;
        let mut diagnostics_or_parse_error = wire;
        diagnostics_or_parse_error.push_str(&leaked_suffix(canary));
        diagnostics_or_parse_error
    }

    pub async fn logged_payload(canary: &str) -> String {
        install_canary_subscriber(canary);
        let shared = Shared::new();
        let pipe = raw_pipe();
        let flushed = pipe.flushed.clone();
        let agent_task = tokio::spawn({
            let agent = canary_router(shared.clone());
            async move { agent.connect_to(pipe.agent).await }
        });
        let wire = timeout(Duration::from_secs(10), async move {
            let mut reader = tokio::io::BufReader::new(pipe.client.0);
            let mut writer = pipe.client.1;
            write_json(&mut writer, &initialize_request()).await;
            let init = read_json(&mut reader).await;
            assert_eq!(init["result"]["protocolVersion"], 2, "{init}");
            write_json(&mut writer, &session_new_request("new-secret")).await;
            let opened = read_json(&mut reader).await;
            assert_eq!(opened["result"]["sessionId"], SESSION, "{opened}");
            write_json(
                &mut writer,
                &session_prompt_request_text("prompt-secret", canary),
            )
            .await;
            let prompt = read_json(&mut reader).await;
            write_json(&mut writer, &session_cancel_with_secret(canary)).await;
            timeout(Duration::from_secs(2), shared.cancelled.notified())
                .await
                .expect("secret notification was not delivered");
            let mut collected = serde_json::to_string(&prompt).expect("serialize prompt response");
            if let Some(extra) = try_read_json(&mut reader).await {
                collected.push_str(&serde_json::to_string(&extra).expect("serialize extra frame"));
            }
            collected
        })
        .await
        .unwrap_or_else(|_| panic!("secret prompt exchange timed out"));
        finish_agent(agent_task).await;
        let mut payload = wire;
        for frame in decode_flushes(&flushed.lock().expect("flush log")) {
            payload.push_str(&serde_json::to_string(&frame).expect("serialize flushed frame"));
        }
        payload.push_str(&leaked_suffix(canary));
        payload
    }

    pub async fn null_error_batch() -> NullIdFlush {
        let control = SdkTransportControl::new(128 * 1024 * 1024);
        let (client_io, agent_io) = gated_pipe(control.clone());
        let agent_task = tokio::spawn({
            let router = batch_router(control.clone());
            async move { router.connect_to(agent_io).await }
        });
        let (read, mut write) = client_io;
        let mut reader = tokio::io::BufReader::new(read);
        write_json(&mut write, &initialize_request()).await;
        let init = read_json(&mut reader).await;
        assert_eq!(init["result"]["protocolVersion"], 2, "{init}");
        control.pause_writer();
        let before = control.snapshot().internal_queued_items;
        write_json(
            &mut write,
            &serde_json::json!([
                17,
                {"jsonrpc": "2.0", "id": "dup-null"}
            ]),
        )
        .await;
        let null_key = null_response_key();
        let admitted = timeout(Duration::from_secs(5), async {
            loop {
                if control.snapshot().internal_queued_items >= before + 2 {
                    return control.response_tickets(&null_key);
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("automatic errors were not admitted");
        let queued_bytes_while_paused = control.snapshot().internal_queued_bytes;
        let mut observed = NullIdFlush {
            null_tickets: admitted,
            both_written: false,
            write_error: String::new(),
            flush_a: 0,
            flush_b: 0,
            queued_bytes_while_paused,
            queued_bytes_after: queued_bytes_while_paused,
            response: Value::Null,
        };
        if observed.null_tickets.len() == 2 {
            let left_ticket = observed.null_tickets[0];
            let right_ticket = observed.null_tickets[1];
            let left_control = control.clone();
            let right_control = control.clone();
            let left = tokio::spawn(async move { left_control.written(left_ticket).await });
            let right = tokio::spawn(async move { right_control.written(right_ticket).await });
            tokio::time::sleep(Duration::from_millis(100)).await;
            control.resume_writer();
            observed.response = read_json(&mut reader).await;
            match (
                left.await.expect("left written task"),
                right.await.expect("right written task"),
            ) {
                (Ok(()), Ok(())) => observed.both_written = true,
                (Err(err), _) | (_, Err(err)) => observed.write_error = err.to_string(),
            }
            observed.flush_a = control.ticket_flush(left_ticket).unwrap_or(0);
            observed.flush_b = control.ticket_flush(right_ticket).unwrap_or(0);
            observed.queued_bytes_after = control.snapshot().internal_queued_bytes;
        } else {
            control.resume_writer();
            if let Ok(response) = timeout(Duration::from_secs(5), read_json(&mut reader)).await {
                observed.response = response;
            }
        }
        drop(reader);
        drop(write);
        finish_agent(agent_task).await;
        observed
    }

    pub async fn v2_batch(batch: Value) -> BatchExchange {
        let shared = Shared::new();
        let pipe = raw_pipe();
        let agent_task = tokio::spawn({
            let agent = router(shared);
            async move { agent.connect_to(pipe.agent).await }
        });
        let flushed = pipe.flushed.clone();
        let exchange = timeout(Duration::from_secs(10), async move {
            let mut reader = tokio::io::BufReader::new(pipe.client.0);
            let mut writer = pipe.client.1;
            write_json(
                &mut writer,
                &serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {
                        "protocolVersion": 2,
                        "info": {"name": "tandrio-client", "version": "0.1.0"},
                        "capabilities": {}
                    }
                }),
            )
            .await;
            let init = read_json(&mut reader).await;
            assert_eq!(init["result"]["protocolVersion"], 2, "wire init: {init}");
            write_json(&mut writer, &batch).await;
            let responses = read_json(&mut reader).await;
            write_json(&mut writer, &serde_json::json!([])).await;
            let empty_batch = read_json(&mut reader).await;
            (responses, empty_batch)
        })
        .await
        .unwrap_or_else(|_| panic!("v2 batch timed out"));
        finish_agent(agent_task).await;
        let frames = decode_flushes(&flushed.lock().expect("flush log"));
        assert!(
            frames.iter().any(|frame| frame.as_array().is_some()),
            "batch response was not one flushed frame: {frames:?}"
        );
        BatchExchange {
            responses: exchange.0,
            empty_batch: exchange.1,
        }
    }
}

#[derive(Clone)]
struct Shared {
    updates: Arc<Mutex<Vec<Value>>>,
    ready: Arc<Notify>,
    saw_permission: Arc<AtomicBool>,
    cancelled: Arc<Notify>,
}

impl Shared {
    fn new() -> Self {
        Self {
            updates: Arc::new(Mutex::new(Vec::new())),
            ready: Arc::new(Notify::new()),
            saw_permission: Arc::new(AtomicBool::new(false)),
            cancelled: Arc::new(Notify::new()),
        }
    }
}

struct Pipe<C, A> {
    client: C,
    agent: A,
    flushed: Arc<Mutex<Vec<Vec<u8>>>>,
}

/// Holds bytes until `poll_flush`, so a passing test observed a real SDK flush.
struct FlushGate<W> {
    inner: W,
    pending: Vec<u8>,
    outgoing: Vec<u8>,
    log: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl<W> FlushGate<W> {
    fn new(inner: W, log: Arc<Mutex<Vec<Vec<u8>>>>) -> Self {
        Self {
            inner,
            pending: Vec::new(),
            outgoing: Vec::new(),
            log,
        }
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for FlushGate<W> {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.get_mut().pending.extend_from_slice(buf);
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.outgoing.is_empty() && !this.pending.is_empty() {
            this.outgoing = std::mem::take(&mut this.pending);
            this.log
                .lock()
                .expect("flush log")
                .push(this.outgoing.clone());
        }
        while !this.outgoing.is_empty() {
            match Pin::new(&mut this.inner).poll_write(cx, &this.outgoing) {
                Poll::Ready(Ok(0)) => {
                    return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
                }
                Poll::Ready(Ok(n)) => {
                    this.outgoing.drain(..n);
                }
                Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                Poll::Pending => return Poll::Pending,
            }
        }
        Pin::new(&mut this.inner).poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.as_mut().poll_flush(cx) {
            Poll::Ready(Ok(())) => {}
            other => return other,
        }
        Pin::new(&mut self.get_mut().inner).poll_close(cx)
    }
}

fn byte_pipe(
) -> Pipe<ByteStreams<TokioWrite, TokioRead>, ByteStreams<FlushGate<TokioWrite>, TokioRead>> {
    let (client_read, client_write, agent_read, agent_write, flushed) = split_duplex();
    Pipe {
        client: ByteStreams::new(client_write, client_read),
        agent: ByteStreams::new(FlushGate::new(agent_write, flushed.clone()), agent_read),
        flushed,
    }
}

fn raw_pipe() -> Pipe<RawDuplex, FlushedAgent> {
    let (client_io, agent_io) = tokio::io::duplex(DUPLEX_BYTES);
    let (client_read, client_write) = tokio::io::split(client_io);
    let (agent_read, agent_write) = tokio::io::split(agent_io);
    let flushed = Arc::new(Mutex::new(Vec::new()));
    Pipe {
        client: (client_read, client_write),
        agent: ByteStreams::new(
            FlushGate::new(agent_write.compat_write(), flushed.clone()),
            agent_read.compat(),
        ),
        flushed,
    }
}

fn split_duplex() -> SplitDuplex {
    let (client_io, agent_io) = tokio::io::duplex(DUPLEX_BYTES);
    let (client_read, client_write) = tokio::io::split(client_io);
    let (agent_read, agent_write) = tokio::io::split(agent_io);
    let flushed = Arc::new(Mutex::new(Vec::new()));
    (
        client_read.compat(),
        client_write.compat_write(),
        agent_read.compat(),
        agent_write.compat_write(),
        flushed,
    )
}

fn router(shared: Shared) -> impl ConnectTo<Client> {
    Agent
        .protocol_router()
        .with_v1(v1_agent(shared.clone(), None))
        .with_v2(v2_agent(shared, None))
}

fn gated_pipe(control: SdkTransportControl) -> (RawDuplex, GatedAgent) {
    let (client_io, agent_io) = tokio::io::duplex(DUPLEX_BYTES);
    let (client_read, client_write) = tokio::io::split(client_io);
    let (agent_read, agent_write) = tokio::io::split(agent_io);
    let agent = ByteStreams::new(
        GatedWrite::new(agent_write.compat_write(), control.clone()),
        agent_read.compat(),
    )
    .with_budget_hook(control.hook());
    ((client_read, client_write), agent)
}

fn admission_router(
    shared: Shared,
    control: SdkTransportControl,
    overflow_rejected: Arc<AtomicBool>,
) -> impl ConnectTo<Client> {
    let hook = control.hook();
    Agent
        .protocol_router()
        .with_v1(v1_agent(shared.clone(), Some(hook.clone())))
        .with_v2(admission_v2(shared, control, overflow_rejected, hook))
}

fn batch_router(control: SdkTransportControl) -> impl ConnectTo<Client> {
    let hook = control.hook();
    Agent
        .protocol_router()
        .with_v1(v1_agent(Shared::new(), Some(hook.clone())))
        .with_v2(batch_v2(hook))
}

fn v1_agent(
    shared: Shared,
    hook: Option<agent_client_protocol::SharedBudgetHook>,
) -> impl ConnectTo<Client> {
    let prompt_state = shared.clone();
    let cancel_state = shared;
    let agent = Agent.builder().name("tandrio-v1");
    let agent = if let Some(hook) = hook {
        agent.with_budget_hook(hook)
    } else {
        agent
    };
    agent
        .on_receive_request(
            async move |request: v1::InitializeRequest,
                        responder: Responder<v1::InitializeResponse>,
                        _connection| {
                responder.respond(
                    v1::InitializeResponse::new(request.protocol_version)
                        .agent_capabilities(v1::AgentCapabilities::new())
                        .agent_info(v1::Implementation::new("tandrio", "0.1.0")),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |_request: v1::NewSessionRequest,
                        responder: Responder<v1::NewSessionResponse>,
                        _connection| {
                responder.respond(v1::NewSessionResponse::new(SESSION))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let shared = prompt_state;
                async move |request: v1::PromptRequest,
                            responder: Responder<v1::PromptResponse>,
                            connection| {
                    if request.session_id.to_string() != SESSION {
                        return responder
                            .respond_with_error(Error::invalid_params().data("unknown session"));
                    }
                    let shared = shared.clone();
                    let task_connection = connection.clone();
                    connection.spawn(async move {
                        task_connection.send_notification(v1::SessionNotification::new(
                            request.session_id.clone(),
                            v1::SessionUpdate::UserMessageChunk(
                                v1::ContentChunk::new("hello".into())
                                    .message_id(v1::MessageId::new("user-1")),
                            ),
                        ))?;
                        let permission = task_connection
                            .send_request(v1_permission(&request.session_id))
                            .block_task()
                            .await?;
                        match permission.outcome {
                            v1::RequestPermissionOutcome::Selected(selected)
                                if selected.option_id.0.as_ref() == "allow-once" =>
                            {
                                shared.saw_permission.store(true, Ordering::SeqCst);
                            }
                            other => {
                                return Err(Error::invalid_params()
                                    .data(format!("unexpected permission outcome: {other:?}")));
                            }
                        }
                        task_connection.send_notification(v1::SessionNotification::new(
                            request.session_id.clone(),
                            v1::SessionUpdate::AgentMessageChunk(
                                v1::ContentChunk::new("ok".into())
                                    .message_id(v1::MessageId::new("agent-1")),
                            ),
                        ))?;
                        responder.respond(v1::PromptResponse::new(v1::StopReason::EndTurn))?;
                        Ok(())
                    })?;
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            {
                let shared = cancel_state;
                async move |notification: v1::CancelNotification, _connection| {
                    if notification.session_id.to_string() == SESSION {
                        shared.cancelled.notify_one();
                    }
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
}

fn v2_agent(
    shared: Shared,
    hook: Option<agent_client_protocol::SharedBudgetHook>,
) -> impl ConnectTo<Client> {
    let prompt_state = shared.clone();
    let cancel_state = shared;
    let agent = Agent.v2().name("tandrio-v2");
    let agent = if let Some(hook) = hook {
        agent.with_budget_hook(hook)
    } else {
        agent
    };
    agent
        .on_receive_request(
            async move |request: v2::InitializeRequest,
                        responder: Responder<v2::InitializeResponse>,
                        _connection| {
                responder.respond(
                    v2::InitializeResponse::new(
                        request.protocol_version,
                        v2::Implementation::new("tandrio", "0.1.0"),
                    )
                    .capabilities(
                        v2::AgentCapabilities::new().session(v2::SessionCapabilities::new()),
                    ),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |_request: v2::NewSessionRequest,
                        responder: Responder<v2::NewSessionResponse>,
                        _connection| {
                responder.respond(v2::NewSessionResponse::new(SESSION))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let shared = prompt_state;
                async move |request: v2::PromptRequest,
                            responder: Responder<v2::PromptResponse>,
                            connection| {
                    if request.session_id.to_string() != SESSION {
                        return responder
                            .respond_with_error(Error::invalid_params().data("unknown session"));
                    }
                    responder.respond(v2::PromptResponse::new("user-1"))?;
                    let shared = shared.clone();
                    let task_connection = connection.clone();
                    let session_id = request.session_id.clone();
                    let prompt = request.prompt.clone();
                    connection.spawn(async move {
                        task_connection.send_notification(v2::UpdateSessionNotification::new(
                            session_id.clone(),
                            v2::SessionUpdate::UserMessage(
                                v2::UserMessage::new("user-1").content(prompt),
                            ),
                        ))?;
                        task_connection.send_notification(v2::UpdateSessionNotification::new(
                            session_id.clone(),
                            v2::SessionUpdate::StateUpdate(v2::StateUpdate::Running(
                                v2::RunningStateUpdate::new(),
                            )),
                        ))?;
                        let permission = task_connection
                            .send_request(v2_permission(&session_id))
                            .block_task()
                            .await?;
                        match permission.outcome {
                            v2::RequestPermissionOutcome::Selected(selected)
                                if selected.option_id.0.as_ref() == "allow-once" =>
                            {
                                shared.saw_permission.store(true, Ordering::SeqCst);
                            }
                            other => {
                                return Err(Error::invalid_params()
                                    .data(format!("unexpected permission outcome: {other:?}")));
                            }
                        }
                        task_connection.send_notification(v2::UpdateSessionNotification::new(
                            session_id.clone(),
                            v2::SessionUpdate::AgentMessageChunk(v2::ContentChunk::new(
                                "ok".into(),
                                "agent-1",
                            )),
                        ))?;
                        task_connection.send_notification(v2::UpdateSessionNotification::new(
                            session_id,
                            v2::SessionUpdate::StateUpdate(v2::StateUpdate::Idle(
                                v2::IdleStateUpdate::new().stop_reason(v2::StopReason::EndTurn),
                            )),
                        ))?;
                        Ok(())
                    })?;
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            {
                let shared = cancel_state;
                async move |notification: v2::CancelSessionNotification, _connection| {
                    if notification.session_id.to_string() == SESSION {
                        shared.cancelled.notify_one();
                    }
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
}

fn canary_router(shared: Shared) -> impl ConnectTo<Client> {
    Agent
        .protocol_router()
        .with_v1(v1_agent(Shared::new(), None))
        .with_v2(canary_v2(shared))
}

fn canary_v2(shared: Shared) -> impl ConnectTo<Client> {
    Agent
        .v2()
        .name("tandrio-v2-canary")
        .on_receive_request(
            async move |request: v2::InitializeRequest,
                        responder: Responder<v2::InitializeResponse>,
                        _connection| {
                responder.respond(
                    v2::InitializeResponse::new(
                        request.protocol_version,
                        v2::Implementation::new("tandrio", "0.1.0"),
                    )
                    .capabilities(
                        v2::AgentCapabilities::new().session(v2::SessionCapabilities::new()),
                    ),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |_request: v2::NewSessionRequest,
                        responder: Responder<v2::NewSessionResponse>,
                        _connection| {
                responder.respond(v2::NewSessionResponse::new(SESSION))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |_request: v2::PromptRequest,
                        responder: Responder<v2::PromptResponse>,
                        _connection| {
                responder.respond(v2::PromptResponse::new("user-1"))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            async move |_notification: v2::CancelSessionNotification, _connection| {
                shared.cancelled.notify_one();
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
}

fn admission_v2(
    shared: Shared,
    control: SdkTransportControl,
    overflow_rejected: Arc<AtomicBool>,
    hook: agent_client_protocol::SharedBudgetHook,
) -> impl ConnectTo<Client> {
    let prompt_state = shared.clone();
    let cancel_state = shared;
    let barrier = control.clone();
    let overflow = overflow_rejected;
    Agent
        .v2()
        .with_budget_hook(hook)
        .name("tandrio-v2")
        .on_receive_request(
            async move |request: v2::InitializeRequest,
                        responder: Responder<v2::InitializeResponse>,
                        _connection| {
                responder.respond(
                    v2::InitializeResponse::new(
                        request.protocol_version,
                        v2::Implementation::new("tandrio", "0.1.0"),
                    )
                    .capabilities(
                        v2::AgentCapabilities::new().session(v2::SessionCapabilities::new()),
                    ),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |_request: v2::NewSessionRequest,
                        responder: Responder<v2::NewSessionResponse>,
                        _connection| {
                responder.respond(v2::NewSessionResponse::new(SESSION))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let shared = prompt_state;
                async move |request: v2::PromptRequest,
                            responder: Responder<v2::PromptResponse>,
                            connection| {
                    responder.respond(v2::PromptResponse::new("user-1"))?;
                    let shared = shared.clone();
                    let task_connection = connection.clone();
                    let session_id = request.session_id.clone();
                    connection.spawn(async move {
                        let permission = task_connection
                            .send_request(v2_permission(&session_id))
                            .block_task()
                            .await?;
                        if matches!(
                            permission.outcome,
                            v2::RequestPermissionOutcome::Selected(selected)
                                if selected.option_id.0.as_ref() == "allow-once"
                        ) {
                            shared.saw_permission.store(true, Ordering::SeqCst);
                        }
                        task_connection.send_notification(v2::UpdateSessionNotification::new(
                            session_id,
                            v2::SessionUpdate::StateUpdate(v2::StateUpdate::Idle(
                                v2::IdleStateUpdate::new().stop_reason(v2::StopReason::EndTurn),
                            )),
                        ))?;
                        Ok(())
                    })?;
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let control = barrier;
                let overflow_rejected = overflow;
                async move |request: v2::SetSessionConfigOptionRequest,
                            responder: Responder<v2::SetSessionConfigOptionResponse>,
                            connection| {
                    let session_id = request.session_id.clone();
                    connection.send_notification(v2::UpdateSessionNotification::new(
                        session_id.clone(),
                        v2::SessionUpdate::AgentMessageChunk(v2::ContentChunk::new(
                            "paused".into(),
                            "note-1",
                        )),
                    ))?;
                    let huge = "x".repeat(128 * 1024 * 1024);
                    let overflow =
                        connection.send_notification(v2::UpdateSessionNotification::new(
                            session_id,
                            v2::SessionUpdate::AgentMessageChunk(v2::ContentChunk::new(
                                huge.into(),
                                "note-huge",
                            )),
                        ));
                    overflow_rejected.store(overflow.is_err(), Ordering::SeqCst);
                    control.mark_ready();
                    control.wait_resumed().await;
                    responder.respond(v2::SetSessionConfigOptionResponse::new(Vec::new()))
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            {
                let shared = cancel_state;
                async move |notification: v2::CancelSessionNotification, _connection| {
                    if notification.session_id.to_string() == SESSION {
                        shared.cancelled.notify_one();
                    }
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
}

fn batch_v2(hook: agent_client_protocol::SharedBudgetHook) -> impl ConnectTo<Client> {
    Agent
        .v2()
        .with_budget_hook(hook)
        .name("tandrio-v2-batch")
        .on_receive_request(
            async move |request: v2::InitializeRequest,
                        responder: Responder<v2::InitializeResponse>,
                        _connection| {
                responder.respond(
                    v2::InitializeResponse::new(
                        request.protocol_version,
                        v2::Implementation::new("tandrio", "0.1.0"),
                    )
                    .capabilities(
                        v2::AgentCapabilities::new().session(v2::SessionCapabilities::new()),
                    ),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |_request: v2::NewSessionRequest,
                        responder: Responder<v2::NewSessionResponse>,
                        _connection| {
                responder.respond(v2::NewSessionResponse::new(SESSION))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: v2::PromptRequest,
                        responder: Responder<v2::PromptResponse>,
                        connection| {
                // Insert first. A later SDK auto-cancel must not replace this receipt.
                responder.respond(v2::PromptResponse::new("user-1"))?;
                let sent = connection.send_request(v2_permission(&request.session_id));
                drop(sent);
                Ok(())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |_request: v2::CloseSessionRequest,
                        responder: Responder<v2::CloseSessionResponse>,
                        _connection| {
                responder.respond(v2::CloseSessionResponse::new())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |_request: v2::SetSessionConfigOptionRequest,
                        responder: Responder<v2::SetSessionConfigOptionResponse>,
                        _connection| {
                responder.respond(v2::SetSessionConfigOptionResponse::new(Vec::new()))
            },
            agent_client_protocol::on_receive_request!(),
        )
}

struct BatchRead {
    prompt_message_id: String,
    close_ok: bool,
    config_ok: bool,
    replaced_message_id: bool,
    auto_cancel_sent: bool,
}

async fn run_admission_client(
    shared: Shared,
    control: SdkTransportControl,
    prompt_cancel_done: Arc<AtomicBool>,
    streams: (
        tokio::io::ReadHalf<tokio::io::DuplexStream>,
        tokio::io::WriteHalf<tokio::io::DuplexStream>,
    ),
) {
    let (read, mut write) = streams;
    let mut reader = tokio::io::BufReader::new(read);
    write_json(&mut write, &initialize_request()).await;
    let init = read_json(&mut reader).await;
    assert_eq!(init["result"]["protocolVersion"], 2, "{init}");
    write_json(&mut write, &session_new_request("new-1")).await;
    let opened = read_json(&mut reader).await;
    assert_eq!(opened["result"]["sessionId"], SESSION, "{opened}");
    write_json(&mut write, &session_prompt_request("prompt-1")).await;
    let mut saw_prompt = false;
    for _ in 0..8 {
        let frame = read_json(&mut reader).await;
        if frame["id"] == "prompt-1" {
            assert_eq!(frame["result"]["messageId"], "user-1", "{frame}");
            saw_prompt = true;
        }
        if frame["method"] == "session/request_permission" {
            write_json(&mut write, &allow_permission(&frame["id"])).await;
        }
        if saw_prompt && shared.saw_permission.load(Ordering::SeqCst) {
            break;
        }
    }
    assert!(saw_prompt, "prompt messageId was not flushed");
    assert!(
        shared.saw_permission.load(Ordering::SeqCst),
        "permission roundtrip did not finish"
    );
    write_json(&mut write, &session_cancel_notification()).await;
    timeout(Duration::from_secs(2), shared.cancelled.notified())
        .await
        .expect("session/cancel was not delivered");
    prompt_cancel_done.store(true, Ordering::SeqCst);
    control.pause_writer();
    write_json(&mut write, &session_config_request("config-1", "paused")).await;
    // The paused notification precedes the reply. Keep both ends of the
    // duplex pipe open until the actual configuration request has completed.
    loop {
        let frame = read_json_timeout(&mut reader, Duration::from_secs(30)).await;
        if frame["id"] == "config-1" {
            assert!(frame.get("result").is_some(), "{frame}");
            break;
        }
    }
}

async fn run_batch_client(
    streams: (
        tokio::io::ReadHalf<tokio::io::DuplexStream>,
        tokio::io::WriteHalf<tokio::io::DuplexStream>,
    ),
) -> BatchRead {
    let (read, mut write) = streams;
    let mut reader = tokio::io::BufReader::new(read);
    write_json(&mut write, &initialize_request()).await;
    let init = read_json(&mut reader).await;
    assert_eq!(init["result"]["protocolVersion"], 2, "{init}");
    write_json(&mut write, &session_new_request("new-1")).await;
    let opened = read_json(&mut reader).await;
    assert_eq!(opened["result"]["sessionId"], SESSION, "{opened}");
    write_json(
        &mut write,
        &serde_json::json!([
            {
                "jsonrpc": "2.0",
                "id": "prompt-1",
                "method": "session/prompt",
                "params": {
                    "sessionId": SESSION,
                    "prompt": [{"type": "text", "text": "hello"}]
                }
            },
            {
                "jsonrpc": "2.0",
                "id": "close-1",
                "method": "session/close",
                "params": {"sessionId": SESSION}
            },
            {
                "jsonrpc": "2.0",
                "id": "config-1",
                "method": "session/set_config_option",
                "params": {
                    "sessionId": SESSION,
                    "configId": "model",
                    "type": "id",
                    "value": "model-1"
                }
            }
        ]),
    )
    .await;

    let mut prompt_message_id = String::new();
    let mut close_ok = false;
    let mut config_ok = false;
    let mut auto_cancel_sent = false;
    let mut batch_seen = false;
    for _ in 0..12 {
        let frame = read_json(&mut reader).await;
        if frame["method"] == "$/cancel_request" {
            auto_cancel_sent = true;
        }
        if let Some(entries) = frame.as_array() {
            batch_seen = true;
            for entry in entries {
                if entry["id"] == "prompt-1" {
                    if let Some(message_id) = entry["result"]["messageId"].as_str() {
                        prompt_message_id = message_id.to_string();
                    }
                }
                if entry["id"] == "close-1" {
                    close_ok = entry.get("result").is_some() && entry.get("error").is_none();
                }
                if entry["id"] == "config-1" {
                    config_ok = entry.get("result").is_some() && entry.get("error").is_none();
                }
            }
        }
        if batch_seen && auto_cancel_sent && !prompt_message_id.is_empty() && close_ok && config_ok
        {
            break;
        }
    }

    write_json(
        &mut write,
        &serde_json::json!({
            "jsonrpc": "2.0",
            "method": "$/cancel_request",
            "params": {"requestId": "prompt-1"}
        }),
    )
    .await;
    let replaced_message_id =
        match timeout(Duration::from_millis(300), read_json(&mut reader)).await {
            Ok(frame) => frame_replaces_prompt(&frame),
            Err(_) => false,
        };
    BatchRead {
        prompt_message_id,
        close_ok,
        config_ok,
        replaced_message_id,
        auto_cancel_sent,
    }
}

fn frame_replaces_prompt(frame: &Value) -> bool {
    let replaces = |entry: &Value| entry["id"] == "prompt-1" && entry.get("error").is_some();
    if let Some(entries) = frame.as_array() {
        entries.iter().any(replaces)
    } else {
        replaces(frame)
    }
}

fn initialize_request() -> Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": 2,
            "info": {"name": "tandrio-client", "version": "0.1.0"},
            "capabilities": {}
        }
    })
}

fn session_new_request(id: &str) -> Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "session/new",
        "params": {"cwd": "/tmp"}
    })
}

fn session_prompt_request(id: &str) -> Value {
    session_prompt_request_text(id, "hello")
}

fn session_prompt_request_text(id: &str, text: &str) -> Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "session/prompt",
        "params": {
            "sessionId": SESSION,
            "prompt": [{"type": "text", "text": text}]
        }
    })
}

fn session_cancel_with_secret(secret: &str) -> Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "method": "session/cancel",
        "params": {"sessionId": secret}
    })
}

fn null_response_key() -> String {
    agent_client_protocol::response_admit_key(&agent_client_protocol::schema::v1::RequestId::Null)
}

fn session_cancel_notification() -> Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "method": "session/cancel",
        "params": {"sessionId": SESSION}
    })
}

fn session_config_request(id: &str, value: &str) -> Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "session/set_config_option",
        "params": {
            "sessionId": SESSION,
            "configId": "model",
            "type": "id",
            "value": value
        }
    })
}

fn allow_permission(id: &Value) -> Value {
    let response = v2::RequestPermissionResponse::new(v2::RequestPermissionOutcome::Selected(
        v2::SelectedPermissionOutcome::new("allow-once"),
    ));
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": response,
    })
}

fn response_key(id: &str) -> String {
    agent_client_protocol::response_admit_key(&agent_client_protocol::schema::v1::RequestId::from(
        id.to_string(),
    ))
}

fn v1_permission(session_id: &v1::SessionId) -> v1::RequestPermissionRequest {
    let mut fields = v1::ToolCallUpdateFields::default();
    fields.title = Some("Read file".to_string());
    v1::RequestPermissionRequest::new(
        session_id.clone(),
        v1::ToolCallUpdate::new("call-1", fields),
        vec![v1::PermissionOption::new(
            "allow-once",
            "Allow once",
            v1::PermissionOptionKind::AllowOnce,
        )],
    )
}

fn v2_permission(session_id: &v2::SessionId) -> v2::RequestPermissionRequest {
    v2::RequestPermissionRequest::new(
        session_id.clone(),
        "Read file",
        vec![v2::PermissionOption::new(
            "allow-once",
            "Allow once",
            v2::PermissionOptionKind::AllowOnce,
        )],
    )
    .subject(v2::RequestPermissionSubject::from(
        v2::ToolCallUpdate::new("call-1").title("Read file"),
    ))
}

async fn handshake_v1() -> HandshakeTrace {
    let shared = Shared::new();
    let pipe = byte_pipe();
    let flushed = pipe.flushed.clone();
    let agent_task = tokio::spawn({
        let agent = router(shared.clone());
        async move { agent.connect_to(pipe.agent).await }
    });
    let client = run_v1_client(shared.clone(), pipe.client);
    drive(agent_task, client).await;
    finish_trace(&shared, &flushed, 1)
}

async fn handshake_v2() -> HandshakeTrace {
    let shared = Shared::new();
    let pipe = byte_pipe();
    let flushed = pipe.flushed.clone();
    let agent_task = tokio::spawn({
        let agent = router(shared.clone());
        async move { agent.connect_to(pipe.agent).await }
    });
    let client = run_v2_client(shared.clone(), pipe.client);
    drive(agent_task, client).await;
    finish_trace(&shared, &flushed, 2)
}

async fn drive(
    agent: tokio::task::JoinHandle<Result<(), Error>>,
    client: impl std::future::Future<Output = Result<(), Error>>,
) {
    let client_result = timeout(Duration::from_secs(10), client).await;
    let client_result = match client_result {
        Ok(result) => result,
        Err(_) => {
            agent.abort();
            panic!("ACP handshake timed out");
        }
    };
    if let Err(err) = client_result {
        agent.abort();
        panic!("ACP client failed: {err:?}");
    }
    finish_agent(agent).await;
}

async fn finish_agent(mut agent: tokio::task::JoinHandle<Result<(), Error>>) {
    tokio::select! {
        result = &mut agent => match result {
            Ok(Ok(())) => {}
            Ok(Err(err)) => panic!("ACP agent failed: {err:?}"),
            Err(err) => panic!("ACP agent panicked: {err}"),
        },
        () = tokio::time::sleep(Duration::from_secs(2)) => {
            agent.abort();
            panic!("ACP agent did not finish after the client closed");
        }
    }
}

fn finish_trace(shared: &Shared, flushed: &Mutex<Vec<Vec<u8>>>, version: u32) -> HandshakeTrace {
    assert!(
        shared.saw_permission.load(Ordering::SeqCst),
        "permission roundtrip did not complete"
    );
    let frames = decode_flushes(&flushed.lock().expect("flush log"));
    let wire_version = frames
        .iter()
        .find_map(|frame| frame["result"]["protocolVersion"].as_u64())
        .expect("initialize response was not flushed") as u32;
    assert_eq!(wire_version, version);
    let updates = session_updates(&frames);
    let handler_updates = shared.updates.lock().expect("updates").clone();
    assert_eq!(
        updates, handler_updates,
        "typed handler and flushed frames diverged"
    );
    assert_update_order(&frames, version);
    let permission = frames
        .iter()
        .find(|frame| frame["method"] == "session/request_permission")
        .expect("permission request was not flushed");
    if version == 1 {
        let request: v1::RequestPermissionRequest =
            serde_json::from_value(permission["params"].clone()).expect("v1 permission shape");
        assert_eq!(request.tool_call.tool_call_id.0.as_ref(), "call-1");
    } else {
        let request: v2::RequestPermissionRequest =
            serde_json::from_value(permission["params"].clone()).expect("v2 permission shape");
        assert_eq!(request.title, "Read file");
    }
    HandshakeTrace { version, updates }
}

fn decode_flushes(log: &[Vec<u8>]) -> Vec<Value> {
    log.iter()
        .filter(|chunk| !chunk.is_empty())
        .map(|chunk| {
            let text = std::str::from_utf8(chunk).expect("flushed frame is utf-8");
            assert!(
                text.ends_with('\n') && !text[..text.len() - 1].contains('\n'),
                "ACP frame was not flushed as one NDJSON line: {text:?}"
            );
            serde_json::from_str(text.trim_end()).expect("flushed frame is JSON")
        })
        .collect()
}

fn session_updates(frames: &[Value]) -> Vec<Value> {
    frames
        .iter()
        .filter(|frame| frame["method"] == "session/update")
        .map(|frame| frame["params"]["update"].clone())
        .collect()
}

fn assert_update_order(frames: &[Value], version: u32) {
    let updates: Vec<usize> = frames
        .iter()
        .enumerate()
        .filter(|(_, frame)| frame["method"] == "session/update")
        .map(|(index, _)| index)
        .collect();
    let permission = frames
        .iter()
        .position(|frame| frame["method"] == "session/request_permission")
        .expect("permission request");
    let prompt = frames
        .iter()
        .position(|frame| {
            let Some(result) = frame.get("result") else {
                return false;
            };
            if version == 1 {
                result.get("stopReason").is_some()
            } else {
                result.get("messageId").is_some()
            }
        })
        .expect("prompt response");
    if version == 1 {
        assert_eq!(updates.len(), 2, "{frames:?}");
        assert!(updates[0] < permission && permission < updates[1] && updates[1] < prompt);
    } else {
        assert_eq!(updates.len(), 4, "{frames:?}");
        assert!(prompt < updates[0]);
        assert!(updates[0] < updates[1] && updates[1] < permission);
        assert!(permission < updates[2] && updates[2] < updates[3]);
    }
}

async fn run_v1_client(
    shared: Shared,
    streams: ByteStreams<TokioWrite, TokioRead>,
) -> Result<(), Error> {
    let updates = shared.updates.clone();
    let ready = shared.ready.clone();
    let cancelled = shared.cancelled.clone();
    Client
        .builder()
        .name("tandrio-client")
        .on_receive_notification(
            {
                let updates = updates.clone();
                let ready = ready.clone();
                async move |notification: v1::SessionNotification, _connection| {
                    updates.lock().expect("updates").push(
                        serde_json::to_value(&notification.update).expect("serialize update"),
                    );
                    ready.notify_one();
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |request: v1::RequestPermissionRequest,
                        responder: Responder<v1::RequestPermissionResponse>,
                        _connection| {
                if !request
                    .options
                    .iter()
                    .any(|option| option.option_id.0.as_ref() == "allow-once")
                {
                    return responder.respond_with_error(
                        Error::invalid_params().data("missing allow-once option"),
                    );
                }
                responder.respond(v1::RequestPermissionResponse::new(
                    v1::RequestPermissionOutcome::Selected(v1::SelectedPermissionOutcome::new(
                        "allow-once",
                    )),
                ))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(streams, async move |connection| {
            let init = connection
                .send_request(
                    v1::InitializeRequest::new(ProtocolVersion::V1)
                        .client_info(v1::Implementation::new("tandrio-client", "0.1.0")),
                )
                .block_task()
                .await?;
            if init.protocol_version != ProtocolVersion::V1 {
                return Err(Error::invalid_params().data("negotiated a version other than 1"));
            }
            let opened = connection
                .send_request(v1::NewSessionRequest::new("/tmp"))
                .block_task()
                .await?;
            if opened.session_id.to_string() != SESSION {
                return Err(Error::invalid_params().data("unexpected session id"));
            }
            let prompt = connection
                .send_request(v1::PromptRequest::new(
                    opened.session_id.clone(),
                    vec!["hello".into()],
                ))
                .block_task()
                .await?;
            if prompt.stop_reason != v1::StopReason::EndTurn {
                return Err(Error::internal_error().data("prompt did not end the turn"));
            }
            wait_for_updates(&updates, &ready, 2).await?;
            connection.send_notification(v1::CancelNotification::new(opened.session_id))?;
            timeout(Duration::from_secs(2), cancelled.notified())
                .await
                .map_err(|_| Error::internal_error().data("session/cancel was not delivered"))?;
            Ok(())
        })
        .await
}

async fn run_v2_client(
    shared: Shared,
    streams: ByteStreams<TokioWrite, TokioRead>,
) -> Result<(), Error> {
    let updates = shared.updates.clone();
    let ready = shared.ready.clone();
    let cancelled = shared.cancelled.clone();
    Client
        .v2()
        .name("tandrio-client")
        .on_receive_notification(
            {
                let updates = updates.clone();
                let ready = ready.clone();
                async move |notification: v2::UpdateSessionNotification, _connection| {
                    updates.lock().expect("updates").push(
                        serde_json::to_value(&notification.update).expect("serialize update"),
                    );
                    ready.notify_one();
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |request: v2::RequestPermissionRequest,
                        responder: Responder<v2::RequestPermissionResponse>,
                        _connection| {
                if !request
                    .options
                    .iter()
                    .any(|option| option.option_id.0.as_ref() == "allow-once")
                {
                    return responder.respond_with_error(
                        Error::invalid_params().data("missing allow-once option"),
                    );
                }
                responder.respond(v2::RequestPermissionResponse::new(
                    v2::RequestPermissionOutcome::Selected(v2::SelectedPermissionOutcome::new(
                        "allow-once",
                    )),
                ))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(streams, async move |connection| {
            let init = connection
                .send_request(v2::InitializeRequest::new(
                    ProtocolVersion::V2,
                    v2::Implementation::new("tandrio-client", "0.1.0"),
                ))
                .block_task()
                .await?;
            if init.protocol_version != ProtocolVersion::V2 {
                return Err(Error::invalid_params().data("negotiated a version other than 2"));
            }
            let opened = connection
                .send_request(v2::NewSessionRequest::new("/tmp"))
                .block_task()
                .await?;
            if opened.session_id.to_string() != SESSION {
                return Err(Error::invalid_params().data("unexpected session id"));
            }
            let prompt = connection
                .send_request(v2::PromptRequest::new(
                    opened.session_id.clone(),
                    vec!["hello".into()],
                ))
                .block_task()
                .await?;
            if prompt.message_id.to_string() != "user-1" {
                return Err(Error::internal_error().data("prompt did not return messageId"));
            }
            wait_for_updates(&updates, &ready, 4).await?;
            connection.send_notification(v2::CancelSessionNotification::new(opened.session_id))?;
            timeout(Duration::from_secs(2), cancelled.notified())
                .await
                .map_err(|_| Error::internal_error().data("session/cancel was not delivered"))?;
            Ok(())
        })
        .await
}

async fn wait_for_updates(
    updates: &Mutex<Vec<Value>>,
    ready: &Notify,
    expected: usize,
) -> Result<(), Error> {
    timeout(Duration::from_secs(5), async {
        loop {
            if updates.lock().expect("updates").len() >= expected {
                return;
            }
            ready.notified().await;
        }
    })
    .await
    .map_err(|_| Error::internal_error().data("timed out waiting for session updates"))
}

async fn write_json(writer: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>, value: &Value) {
    let mut bytes = serde_json::to_vec(value).expect("serialize");
    bytes.push(b'\n');
    writer.write_all(&bytes).await.expect("write frame");
    writer.flush().await.expect("flush frame");
}

static CANARY_HIT: AtomicBool = AtomicBool::new(false);
static CANARY_TEXT: Mutex<String> = Mutex::new(String::new());
static CANARY_LEAK: Mutex<String> = Mutex::new(String::new());

pub(crate) fn canary_subscriber_active() -> bool {
    tracing::dispatcher::get_default(|dispatch| dispatch.is::<CanarySubscriber>())
}

pub(crate) async fn assert_worker_trace_captured() {
    // Positive control after each privacy check, using a non-secret marker.
    const PROBE: &str = "sdk-worker-trace-probe";
    *CANARY_TEXT.lock().expect("canary") = PROBE.to_owned();
    tokio::spawn(async { tracing::trace!(probe = PROBE) })
        .await
        .expect("worker trace probe");
    assert!(
        CANARY_LEAK.lock().expect("leak").contains(PROBE),
        "missing worker TRACE capture"
    );
}

fn install_canary_subscriber(canary: &str) {
    static INSTALL: Once = Once::new();
    *CANARY_TEXT.lock().expect("canary") = canary.to_string();
    CANARY_HIT.store(false, Ordering::SeqCst);
    CANARY_LEAK.lock().expect("leak").clear();
    INSTALL.call_once(|| {
        tracing::subscriber::set_global_default(CanarySubscriber).expect("canary subscriber");
    });
    tracing::callsite::rebuild_interest_cache();
}

fn leaked_suffix(canary: &str) -> String {
    if !CANARY_HIT.load(Ordering::SeqCst) {
        return String::new();
    }
    CANARY_LEAK.lock().expect("leak").clone() + canary
}

struct CanarySubscriber;

struct CanaryVisit;

impl tracing::field::Visit for CanaryVisit {
    fn record_debug(&mut self, _field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        note_canary(&format!("{value:?}"));
    }

    fn record_str(&mut self, _field: &tracing::field::Field, value: &str) {
        note_canary(value);
    }
}

fn note_canary(text: &str) {
    let canary = CANARY_TEXT.lock().expect("canary");
    if canary.is_empty() {
        return;
    }
    let Some(index) = text.find(canary.as_str()) else {
        return;
    };
    CANARY_HIT.store(true, Ordering::SeqCst);
    let mut leak = CANARY_LEAK.lock().expect("leak");
    if leak.is_empty() {
        let start = index.saturating_sub(80);
        let end = (index + canary.len() + 80).min(text.len());
        let window = text
            .get(start..end)
            .unwrap_or(&text[index..index + canary.len()]);
        *leak = window.to_string();
    }
}

impl tracing::Subscriber for CanarySubscriber {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn max_level_hint(&self) -> Option<tracing::level_filters::LevelFilter> {
        Some(tracing::level_filters::LevelFilter::TRACE)
    }

    fn register_callsite(
        &self,
        _metadata: &'static tracing::Metadata<'static>,
    ) -> tracing::subscriber::Interest {
        tracing::subscriber::Interest::always()
    }

    fn new_span(&self, span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        span.record(&mut CanaryVisit);
        next_span_id()
    }

    fn record(&self, _span: &tracing::span::Id, values: &tracing::span::Record<'_>) {
        values.record(&mut CanaryVisit);
    }

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        event.record(&mut CanaryVisit);
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

fn next_span_id() -> tracing::span::Id {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    tracing::span::Id::from_u64(NEXT.fetch_add(1, Ordering::Relaxed))
}

async fn read_json(
    reader: &mut tokio::io::BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
) -> Value {
    read_json_timeout(reader, Duration::from_secs(15)).await
}

async fn read_json_timeout(
    reader: &mut tokio::io::BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    budget: Duration,
) -> Value {
    let mut line = String::new();
    let n = timeout(budget, reader.read_line(&mut line))
        .await
        .expect("read timed out")
        .expect("read frame");
    assert_ne!(n, 0, "EOF before an ACP frame");
    serde_json::from_str(line.trim_end()).expect("parse frame")
}

async fn try_read_json(
    reader: &mut tokio::io::BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
) -> Option<Value> {
    let mut line = String::new();
    let read = timeout(Duration::from_millis(400), reader.read_line(&mut line)).await;
    let Ok(Ok(n)) = read else {
        return None;
    };
    if n == 0 {
        return None;
    }
    Some(serde_json::from_str(line.trim_end()).expect("parse extra frame"))
}
