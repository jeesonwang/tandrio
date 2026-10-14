//! In-memory ACP v1/v2 rig. Frames become visible only when the SDK flushes.
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use agent_client_protocol::schema::{v1, v2, ProtocolVersion};
use agent_client_protocol::{Agent, ByteStreams, Client, ConnectTo, Error, Responder};
use futures::io::AsyncWrite;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::sync::Notify;
use tokio::time::{timeout, Duration};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

const SESSION: &str = "sess-wire";
const DUPLEX_BYTES: usize = 256 * 1024;

type TokioWrite = tokio_util::compat::Compat<tokio::io::WriteHalf<tokio::io::DuplexStream>>;
type TokioRead = tokio_util::compat::Compat<tokio::io::ReadHalf<tokio::io::DuplexStream>>;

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

pub struct SdkWireRig;

impl SdkWireRig {
    pub async fn handshake(version: u32) -> HandshakeTrace {
        match version {
            1 => handshake_v1().await,
            2 => handshake_v2().await,
            other => panic!("unsupported ACP protocol version {other}"),
        }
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
                        "info": {"name": "nanobuild-client", "version": "0.1.0"},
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

fn raw_pipe() -> Pipe<
    (
        tokio::io::ReadHalf<tokio::io::DuplexStream>,
        tokio::io::WriteHalf<tokio::io::DuplexStream>,
    ),
    ByteStreams<FlushGate<TokioWrite>, TokioRead>,
> {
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

fn split_duplex() -> (
    TokioRead,
    TokioWrite,
    TokioRead,
    TokioWrite,
    Arc<Mutex<Vec<Vec<u8>>>>,
) {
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
        .with_v1(v1_agent(shared.clone()))
        .with_v2(v2_agent(shared))
}

fn v1_agent(shared: Shared) -> impl ConnectTo<Client> {
    let prompt_state = shared.clone();
    let cancel_state = shared;
    Agent
        .builder()
        .name("nanobuild-v1")
        .on_receive_request(
            async move |request: v1::InitializeRequest,
                        responder: Responder<v1::InitializeResponse>,
                        _connection| {
                responder.respond(
                    v1::InitializeResponse::new(request.protocol_version)
                        .agent_capabilities(v1::AgentCapabilities::new())
                        .agent_info(v1::Implementation::new("nanobuild", "0.1.0")),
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

fn v2_agent(shared: Shared) -> impl ConnectTo<Client> {
    let prompt_state = shared.clone();
    let cancel_state = shared;
    Agent
        .v2()
        .name("nanobuild-v2")
        .on_receive_request(
            async move |request: v2::InitializeRequest,
                        responder: Responder<v2::InitializeResponse>,
                        _connection| {
                responder.respond(
                    v2::InitializeResponse::new(
                        request.protocol_version,
                        v2::Implementation::new("nanobuild", "0.1.0"),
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
        .name("nanobuild-client")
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
                        .client_info(v1::Implementation::new("nanobuild-client", "0.1.0")),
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
        .name("nanobuild-client")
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
                    v2::Implementation::new("nanobuild-client", "0.1.0"),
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

async fn read_json(
    reader: &mut tokio::io::BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
) -> Value {
    let mut line = String::new();
    let n = timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("read timed out")
        .expect("read frame");
    assert_ne!(n, 0, "EOF before an ACP frame");
    serde_json::from_str(line.trim_end()).expect("parse frame")
}
