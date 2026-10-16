//! Official router. Handlers validate, register, and spawn; they do not await a turn.

use std::sync::Arc;

use agent_client_protocol::schema::{v1, v2};
use agent_client_protocol::{Agent, Client, ConnectTo, Error, JsonRpcMessage, Responder};
use serde::Serialize;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::gateway::{from_sdk, to_sdk, GatewayInner, PeerCmd};
use crate::transport::{ClientMethod, OrderedOutbox};

pub(crate) fn build_router(inner: Arc<GatewayInner>) -> impl ConnectTo<Client> {
    let hook = inner.outbox.hook();
    Agent
        .protocol_router()
        .with_v1(v1_agent(Arc::clone(&inner), hook.clone()))
        .with_v2(v2_agent(inner, hook))
}

fn v1_agent(
    inner: Arc<GatewayInner>,
    hook: agent_client_protocol::SharedBudgetHook,
) -> impl ConnectTo<Client> {
    Agent
        .builder()
        .with_budget_hook(hook)
        .name("nanobuild-v1")
        .on_receive_request(
            {
                let inner = Arc::clone(&inner);
                async move |request: v1::InitializeRequest,
                            responder: Responder<v1::InitializeResponse>,
                            connection| {
                    let _guard = match inner.admit_inbound(message_bytes(&request)) {
                        Ok(guard) => guard,
                        Err(error) => return responder.respond_with_error(error),
                    };
                    if let Err(error) = inner.mark_ready(crate::ProtocolFlavor::V1) {
                        return responder.respond_with_error(error);
                    }
                    inner.store_capabilities(&request.client_capabilities);
                    if let Err(error) = start_v1_peer(Arc::clone(&inner), connection.clone()) {
                        return responder.respond_with_error(error);
                    }
                    responder.respond(
                        v1::InitializeResponse::new(request.protocol_version)
                            .agent_capabilities(v1::AgentCapabilities::new())
                            .agent_info(v1::Implementation::new("nanobuild", "0.1.0")),
                    )
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let inner = Arc::clone(&inner);
                async move |request: v1::NewSessionRequest,
                            responder: Responder<v1::NewSessionResponse>,
                            _connection| {
                    open_session(
                        &inner,
                        request.cwd.clone(),
                        message_bytes(&request),
                        |session_id| responder.respond(v1::NewSessionResponse::new(session_id)),
                    )
                    .await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let inner = Arc::clone(&inner);
                async move |request: v1::PromptRequest,
                            responder: Responder<v1::PromptResponse>,
                            connection| {
                    if let Err(error) = inner.ensure_ready() {
                        return responder.respond_with_error(error);
                    }
                    let guard = match inner.admit_inbound(message_bytes(&request)) {
                        Ok(guard) => guard,
                        Err(error) => return responder.respond_with_error(error),
                    };
                    let session_id = request.session_id.to_string();
                    if !inner.lifecycle.contains(&session_id) {
                        return responder
                            .respond_with_error(Error::invalid_params().data("unknown session"));
                    }
                    let Some(cell) = inner.lifecycle.session(&session_id) else {
                        return responder
                            .respond_with_error(Error::invalid_params().data("unknown session"));
                    };
                    let guard_turn = match cell.try_begin() {
                        Ok(guard_turn) => guard_turn,
                        Err(error) => return responder.respond_with_error(to_sdk(error)),
                    };
                    let rpc = crate::transport::RpcToken::fresh();
                    let wire_id = agent_client_protocol::response_admit_key(responder.id());
                    let task_cell = cell.clone();
                    cell.arm_reply(
                        rpc,
                        wire_id,
                        Box::new(move |result| match result {
                            Ok(response) => responder.respond(response),
                            Err(error) => responder.respond_with_error(to_sdk(error)),
                        }),
                    );
                    if connection
                        .spawn(async move {
                            let _turn = guard_turn;
                            if let Err(error) = task_cell.prompt_v1(request, rpc).await {
                                task_cell.fail_reply(rpc, error);
                            }
                            drop(guard);
                            Ok(())
                        })
                        .is_err()
                    {
                        cell.fail_reply(
                            rpc,
                            crate::ProtocolError::internal("prompt task did not start"),
                        );
                        return Err(Error::internal_error().data("prompt task did not start"));
                    }
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let inner = Arc::clone(&inner);
                async move |request: v1::SetSessionConfigOptionRequest,
                            responder: Responder<v1::SetSessionConfigOptionResponse>,
                            _connection| {
                    config_session(
                        &inner,
                        &request.session_id.to_string(),
                        message_bytes(&request),
                        || responder.respond(v1::SetSessionConfigOptionResponse::new(Vec::new())),
                    )
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let inner = Arc::clone(&inner);
                async move |request: v1::CloseSessionRequest,
                            responder: Responder<v1::CloseSessionResponse>,
                            connection| {
                    close_session(
                        &inner,
                        &request.session_id.to_string(),
                        message_bytes(&request),
                        connection,
                        || responder.respond(v1::CloseSessionResponse::new()),
                    )
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            {
                let inner = Arc::clone(&inner);
                async move |notification: v1::CancelNotification, _connection| {
                    inner.note_cancel();
                    if let Some(cell) = inner
                        .lifecycle
                        .session(&notification.session_id.to_string())
                    {
                        let _ = cell.cancel_current().await;
                    }
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
}

fn v2_agent(
    inner: Arc<GatewayInner>,
    hook: agent_client_protocol::SharedBudgetHook,
) -> impl ConnectTo<Client> {
    Agent
        .v2()
        .with_budget_hook(hook)
        .name("nanobuild-v2")
        .on_receive_request(
            {
                let inner = Arc::clone(&inner);
                async move |request: v2::InitializeRequest,
                            responder: Responder<v2::InitializeResponse>,
                            connection| {
                    let _guard = match inner.admit_inbound(message_bytes(&request)) {
                        Ok(guard) => guard,
                        Err(error) => return responder.respond_with_error(error),
                    };
                    if let Err(error) = inner.mark_ready(crate::ProtocolFlavor::V2) {
                        return responder.respond_with_error(error);
                    }
                    inner.store_capabilities(&request.capabilities);
                    if let Err(error) = start_v2_peer(Arc::clone(&inner), connection.clone()) {
                        return responder.respond_with_error(error);
                    }
                    responder.respond(
                        v2::InitializeResponse::new(
                            request.protocol_version,
                            v2::Implementation::new("nanobuild", "0.1.0"),
                        )
                        .capabilities(
                            v2::AgentCapabilities::new().session(v2::SessionCapabilities::new()),
                        ),
                    )
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let inner = Arc::clone(&inner);
                async move |request: v2::NewSessionRequest,
                            responder: Responder<v2::NewSessionResponse>,
                            _connection| {
                    open_session(
                        &inner,
                        request.cwd.0.clone(),
                        message_bytes(&request),
                        |session_id| responder.respond(v2::NewSessionResponse::new(session_id)),
                    )
                    .await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let inner = Arc::clone(&inner);
                async move |request: v2::PromptRequest,
                            responder: Responder<v2::PromptResponse>,
                            connection| {
                    if let Err(error) = inner.ensure_ready() {
                        return responder.respond_with_error(error);
                    }
                    let guard = match inner.admit_inbound(message_bytes(&request)) {
                        Ok(guard) => guard,
                        Err(error) => return responder.respond_with_error(error),
                    };
                    let session_id = request.session_id.to_string();
                    if !inner.lifecycle.contains(&session_id) {
                        return responder
                            .respond_with_error(Error::invalid_params().data("unknown session"));
                    }
                    let Some(cell) = inner.lifecycle.session(&session_id) else {
                        return responder
                            .respond_with_error(Error::invalid_params().data("unknown session"));
                    };
                    let rpc = crate::transport::RpcToken::fresh();
                    let task_cell = cell.clone();
                    let cancellation = responder.cancellation();
                    cell.arm_v2(rpc, cancellation, move |result| match result {
                        Ok(response) => responder.respond(response),
                        Err(error) => responder.respond_with_error(to_sdk(error)),
                    });
                    if connection
                        .spawn(async move {
                            if let Err(error) = task_cell.prompt_v2(request, rpc).await {
                                task_cell.fail_v2(rpc, error);
                            }
                            drop(guard);
                            Ok(())
                        })
                        .is_err()
                    {
                        cell.fail_v2(
                            rpc,
                            crate::ProtocolError::internal("prompt task did not start"),
                        );
                        return Err(Error::internal_error().data("prompt task did not start"));
                    }
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let inner = Arc::clone(&inner);
                async move |request: v2::SetSessionConfigOptionRequest,
                            responder: Responder<v2::SetSessionConfigOptionResponse>,
                            _connection| {
                    config_session(
                        &inner,
                        &request.session_id.to_string(),
                        message_bytes(&request),
                        || responder.respond(v2::SetSessionConfigOptionResponse::new(Vec::new())),
                    )
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let inner = Arc::clone(&inner);
                async move |request: v2::CloseSessionRequest,
                            responder: Responder<v2::CloseSessionResponse>,
                            connection| {
                    close_session(
                        &inner,
                        &request.session_id.to_string(),
                        message_bytes(&request),
                        connection,
                        || responder.respond(v2::CloseSessionResponse::new()),
                    )
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            {
                let inner = Arc::clone(&inner);
                async move |notification: v2::CancelSessionNotification, _connection| {
                    inner.note_cancel();
                    if let Some(cell) = inner
                        .lifecycle
                        .session(&notification.session_id.to_string())
                    {
                        let _ = cell.cancel_current().await;
                    }
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
}

async fn open_session<F>(
    inner: &GatewayInner,
    cwd: std::path::PathBuf,
    bytes: usize,
    respond: F,
) -> Result<(), Error>
where
    F: FnOnce(String) -> Result<(), Error>,
{
    if let Err(error) = inner.ensure_ready() {
        return Err(error);
    }
    let _guard = inner.admit_inbound(bytes)?;
    let bindings = inner.bindings(cwd).map_err(to_sdk)?;
    let workspace = bindings.workspace.clone();
    let start = inner.start_for(workspace);
    let setup = inner
        .lifecycle
        .create(start, bindings)
        .await
        .map_err(to_sdk)?;
    respond(setup.session.handle.session_id())
}

fn config_session<F>(
    inner: &GatewayInner,
    session_id: &str,
    bytes: usize,
    respond: F,
) -> Result<(), Error>
where
    F: FnOnce() -> Result<(), Error>,
{
    if let Err(error) = inner.ensure_ready() {
        return Err(error);
    }
    let _guard = inner.admit_inbound(bytes)?;
    if !inner.lifecycle.contains(session_id) {
        return Err(Error::invalid_params().data("unknown session"));
    }
    respond()
}

fn close_session<C, F>(
    inner: &GatewayInner,
    session_id: &str,
    bytes: usize,
    connection: C,
    respond: F,
) -> Result<(), Error>
where
    C: SpawnClose,
    F: FnOnce() -> Result<(), Error>,
{
    if let Err(error) = inner.ensure_ready() {
        return Err(error);
    }
    let _guard = inner.admit_inbound(bytes)?;
    if !inner.lifecycle.contains(session_id) {
        return Err(Error::invalid_params().data("unknown session"));
    }
    respond()?;
    let lifecycle = inner.lifecycle.clone();
    let session_id = session_id.to_string();
    connection.spawn_close(async move {
        let _ = lifecycle.close(&session_id).await;
        Ok(())
    })
}

fn start_v1_peer(
    inner: Arc<GatewayInner>,
    connection: agent_client_protocol::ConnectionTo<agent_client_protocol::Client>,
) -> Result<(), Error> {
    let Some(mut rx) = inner.take_peer_rx() else {
        return Ok(());
    };
    let task_connection = connection.clone();
    let outbox = inner.outbox.clone();
    connection.spawn(async move {
        while let Some(cmd) = rx.recv().await {
            match cmd {
                PeerCmd::Request(request) if is_client_fs(request.method) => {
                    drive_v1_fs(&task_connection, request);
                }
                PeerCmd::Request(request) if is_client_terminal(request.method) => {
                    drive_v1_terminal(&task_connection, request);
                }
                other => {
                    drive_peer(&task_connection, other, v1_permission, v1_notify, &outbox).await;
                }
            }
        }
        Ok(())
    })
}

fn start_v2_peer(
    inner: Arc<GatewayInner>,
    connection: agent_client_protocol::V2ConnectionTo<agent_client_protocol::Client>,
) -> Result<(), Error> {
    let Some(mut rx) = inner.take_peer_rx() else {
        return Ok(());
    };
    let task_connection = connection.clone();
    let outbox = inner.outbox.clone();
    connection.spawn(async move {
        while let Some(cmd) = rx.recv().await {
            match cmd {
                PeerCmd::Request(request) if is_client_fs(request.method) => {
                    let _ = request.reply.send(Err(crate::ProtocolError::invalid_params(
                        "client fs callbacks are not available on v2",
                    )));
                }
                PeerCmd::Request(request) if is_client_terminal(request.method) => {
                    let _ = request.reply.send(Err(crate::ProtocolError::invalid_params(
                        "client terminal callbacks are not available on v2",
                    )));
                }
                other => {
                    drive_peer(&task_connection, other, v2_permission, v2_notify, &outbox).await;
                }
            }
        }
        Ok(())
    })
}

fn is_client_fs(method: ClientMethod) -> bool {
    matches!(
        method,
        ClientMethod::ReadTextFile | ClientMethod::WriteTextFile
    )
}

fn is_client_terminal(method: ClientMethod) -> bool {
    matches!(
        method,
        ClientMethod::CreateTerminal
            | ClientMethod::TerminalOutput
            | ClientMethod::ReleaseTerminal
            | ClientMethod::WaitForTerminalExit
            | ClientMethod::KillTerminal
    )
}

fn drive_v1_terminal(
    connection: &agent_client_protocol::ConnectionTo<agent_client_protocol::Client>,
    request: crate::gateway::PeerRequest,
) {
    match request.method {
        ClientMethod::CreateTerminal => {
            send_terminal::<v1::CreateTerminalRequest, v1::CreateTerminalResponse>(
                connection,
                request,
                "terminal/create params are invalid",
            );
        }
        ClientMethod::TerminalOutput => {
            send_terminal::<v1::TerminalOutputRequest, v1::TerminalOutputResponse>(
                connection,
                request,
                "terminal/output params are invalid",
            );
        }
        ClientMethod::ReleaseTerminal => {
            send_terminal::<v1::ReleaseTerminalRequest, v1::ReleaseTerminalResponse>(
                connection,
                request,
                "terminal/release params are invalid",
            );
        }
        ClientMethod::WaitForTerminalExit => {
            send_terminal::<v1::WaitForTerminalExitRequest, v1::WaitForTerminalExitResponse>(
                connection,
                request,
                "terminal/wait_for_exit params are invalid",
            );
        }
        ClientMethod::KillTerminal => {
            send_terminal::<v1::KillTerminalRequest, v1::KillTerminalResponse>(
                connection,
                request,
                "terminal/kill params are invalid",
            );
        }
        _ => {}
    }
}

fn send_terminal<Req, Resp>(
    connection: &agent_client_protocol::ConnectionTo<agent_client_protocol::Client>,
    request: crate::gateway::PeerRequest,
    invalid: &'static str,
) where
    Req: serde::de::DeserializeOwned + agent_client_protocol::JsonRpcRequest<Response = Resp>,
    Resp: serde::Serialize + Send + 'static,
{
    let Ok(typed) = serde_json::from_value::<Req>(request.params) else {
        let _ = request
            .reply
            .send(Err(crate::ProtocolError::invalid_params(invalid)));
        return;
    };
    let sent = connection.send_request(typed);
    spawn_fs_reply(request.cancel, request.reply, sent);
}

fn drive_v1_fs(
    connection: &agent_client_protocol::ConnectionTo<agent_client_protocol::Client>,
    request: crate::gateway::PeerRequest,
) {
    match request.method {
        ClientMethod::ReadTextFile => {
            let Ok(typed) = serde_json::from_value::<v1::ReadTextFileRequest>(request.params)
            else {
                let _ = request.reply.send(Err(crate::ProtocolError::invalid_params(
                    "fs/read_text_file params are invalid",
                )));
                return;
            };
            let sent = connection.send_request(typed);
            spawn_fs_reply(request.cancel, request.reply, sent);
        }
        ClientMethod::WriteTextFile => {
            let Ok(typed) = serde_json::from_value::<v1::WriteTextFileRequest>(request.params)
            else {
                let _ = request.reply.send(Err(crate::ProtocolError::invalid_params(
                    "fs/write_text_file params are invalid",
                )));
                return;
            };
            let sent = connection.send_request(typed);
            spawn_fs_reply(request.cancel, request.reply, sent);
        }
        _ => {}
    }
}

fn spawn_fs_reply<T>(
    cancel: CancellationToken,
    reply: tokio::sync::oneshot::Sender<crate::AcpResult<Value>>,
    sent: agent_client_protocol::SentRequest<T>,
) where
    T: serde::Serialize + Send + 'static,
{
    tokio::spawn(async move {
        let result = tokio::select! {
            _ = cancel.cancelled() => Err(crate::ProtocolError::new(
                crate::ProtocolError::REQUEST_CANCELLED,
                "client request cancelled",
            )),
            result = sent.block_task() => result
                .map(|response| serde_json::to_value(&response).unwrap_or(Value::Null))
                .map_err(from_sdk),
        };
        let _ = reply.send(result);
    });
}

async fn drive_peer<C, T, F, N>(
    connection: &C,
    cmd: PeerCmd,
    permission: F,
    notify: N,
    outbox: &OrderedOutbox,
) where
    T: Serialize + Send + 'static,
    F: FnOnce(&C, &str, &Value) -> agent_client_protocol::SentRequest<T>,
    N: FnOnce(&C, &str, &Value) -> Result<(), Error>,
{
    match cmd {
        PeerCmd::Request(request) => {
            if request.method != ClientMethod::RequestPermission {
                let _ = request.reply.send(Err(crate::ProtocolError::invalid_params(
                    "client method is not available on this connection",
                )));
                return;
            }
            // Don't hold the peer loop inside the permission response. Tool
            // updates have to flush while the client is still deciding.
            let session_id = request.params["sessionId"]
                .as_str()
                .unwrap_or("")
                .to_string();
            let sent = permission(connection, &session_id, &request.params);
            tokio::spawn(async move {
                let result = tokio::select! {
                    _ = request.cancel.cancelled() => Err(crate::ProtocolError::new(
                        crate::ProtocolError::REQUEST_CANCELLED,
                        "client request cancelled",
                    )),
                    result = sent.block_task() => result
                        .map(|response| serde_json::to_value(&response).unwrap_or(Value::Null))
                        .map_err(from_sdk),
                };
                let _ = request.reply.send(result);
            });
        }
        PeerCmd::Notify {
            method,
            params,
            ticket,
        } => {
            if notify(connection, &method, &params).is_err() {
                outbox.release_unsent(ticket);
            }
        }
    }
}

fn v1_permission(
    connection: &agent_client_protocol::ConnectionTo<agent_client_protocol::Client>,
    session_id: &str,
    params: &Value,
) -> agent_client_protocol::SentRequest<v1::RequestPermissionResponse> {
    if let Ok(request) = serde_json::from_value::<v1::RequestPermissionRequest>(params.clone()) {
        if request
            .options
            .iter()
            .any(|option| option.option_id.0.as_ref() == "allow-once")
        {
            return connection.send_request(request);
        }
    }
    let mut fields = v1::ToolCallUpdateFields::default();
    fields.title = Some("Read file".to_string());
    let request = v1::RequestPermissionRequest::new(
        session_id.to_string(),
        v1::ToolCallUpdate::new("call-1", fields),
        vec![v1::PermissionOption::new(
            "allow-once",
            "Allow once",
            v1::PermissionOptionKind::AllowOnce,
        )],
    );
    connection.send_request(request)
}

fn v1_notify(
    connection: &agent_client_protocol::ConnectionTo<agent_client_protocol::Client>,
    method: &str,
    params: &Value,
) -> Result<(), Error> {
    let notification = v1::AgentNotification::parse_message(method, params)?;
    connection.send_notification(notification)
}

fn v2_notify(
    connection: &agent_client_protocol::V2ConnectionTo<agent_client_protocol::Client>,
    method: &str,
    params: &Value,
) -> Result<(), Error> {
    let notification = v2::AgentNotification::parse_message(method, params)?;
    connection.send_notification(notification)
}

fn v2_permission(
    connection: &agent_client_protocol::V2ConnectionTo<agent_client_protocol::Client>,
    session_id: &str,
    params: &Value,
) -> agent_client_protocol::SentRequest<v2::RequestPermissionResponse> {
    if let Ok(request) = serde_json::from_value::<v2::RequestPermissionRequest>(params.clone()) {
        if !request.title.is_empty() && !request.options.is_empty() {
            return connection.send_request(request);
        }
    }
    let title = params
        .pointer("/toolCall/title")
        .and_then(Value::as_str)
        .unwrap_or("Read file");
    let tool_call_id = params
        .pointer("/toolCall/toolCallId")
        .and_then(Value::as_str)
        .unwrap_or("call-1");
    let request = v2::RequestPermissionRequest::new(
        session_id.to_string(),
        title.to_string(),
        v2_permission_options(params),
    )
    .subject(v2::RequestPermissionSubject::from(
        v2::ToolCallUpdate::new(tool_call_id).title(title.to_string()),
    ));
    connection.send_request(request)
}

fn v2_permission_options(params: &Value) -> Vec<v2::PermissionOption> {
    let parsed = params
        .get("options")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let id = item.get("optionId")?.as_str()?;
                    let name = item.get("name").and_then(Value::as_str).unwrap_or(id);
                    let kind = match item.get("kind").and_then(Value::as_str) {
                        Some("allow_always") => v2::PermissionOptionKind::AllowAlways,
                        Some("reject_once") => v2::PermissionOptionKind::RejectOnce,
                        Some("reject_always") => v2::PermissionOptionKind::RejectAlways,
                        _ => v2::PermissionOptionKind::AllowOnce,
                    };
                    Some(v2::PermissionOption::new(id, name, kind))
                })
                .collect::<Vec<_>>()
        })
        .filter(|options| !options.is_empty());
    parsed.unwrap_or_else(|| {
        vec![v2::PermissionOption::new(
            "allow-once",
            "Allow once",
            v2::PermissionOptionKind::AllowOnce,
        )]
    })
}

trait SpawnClose {
    fn spawn_close<Fut>(&self, task: Fut) -> Result<(), Error>
    where
        Fut: std::future::Future<Output = Result<(), Error>> + Send + 'static;
}

impl SpawnClose for agent_client_protocol::ConnectionTo<agent_client_protocol::Client> {
    fn spawn_close<Fut>(&self, task: Fut) -> Result<(), Error>
    where
        Fut: std::future::Future<Output = Result<(), Error>> + Send + 'static,
    {
        self.spawn(task)
    }
}

impl SpawnClose for agent_client_protocol::V2ConnectionTo<agent_client_protocol::Client> {
    fn spawn_close<Fut>(&self, task: Fut) -> Result<(), Error>
    where
        Fut: std::future::Future<Output = Result<(), Error>> + Send + 'static,
    {
        self.spawn(task)
    }
}

fn message_bytes(message: &impl Serialize) -> usize {
    serde_json::to_vec(message)
        .map(|bytes| bytes.len().max(1))
        .unwrap_or(usize::MAX / 4)
}
