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
        .name("tandrio-v1")
        .on_receive_notification(
            {
                let inner=Arc::clone(&inner);
                async move |notification: v1::MessageMcpNotification, _connection| {
                    // Invalid/late notification is discarded; notifications have no response.
                    let _=inner.mcp_registry.receive_notification(inner.connection_id,serde_json::to_value(notification).expect("MCP notification"));
                    Ok(())
                }
            },agent_client_protocol::on_receive_notification!(),
        )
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
                    if let Err(error) = inner.mark_ready(crate::ProtocolFlavor::V1).await {
                        return responder.respond_with_error(error);
                    }
                    inner.store_capabilities(&request.client_capabilities);
                    if let Err(error) = start_v1_peer(Arc::clone(&inner), connection.clone()) {
                        return responder.respond_with_error(error);
                    }
                    responder.respond(
                        v1::InitializeResponse::new(request.protocol_version)
                            .agent_capabilities(v1::AgentCapabilities::new().load_session(true).session_capabilities(serde_json::from_value(serde_json::json!({"list":{},"resume":{},"close":{},"delete":{},"fork":{},"additionalDirectories":{}})).expect("session capabilities")).meta(serde_json::from_value::<serde_json::Map<String, Value>>(crate::extensions::advertise_meta(true)).expect("legacy capability")).mcp_capabilities(serde_json::from_value(crate::mcp::agent_mcp_capabilities(crate::ProtocolFlavor::V1)).expect("MCP capabilities")).prompt_capabilities(
                                serde_json::from_value(serde_json::json!({"image":inner.lifecycle.input_capabilities().images,"audio":false,"embeddedContext":true})).expect("prompt capabilities")
                            ))
                            .agent_info(v1::Implementation::new("tandrio", env!("CARGO_PKG_VERSION")))
                            .auth_methods(crate::auth_wire::v1_auth_methods(&inner, request.client_capabilities.auth.terminal)),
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
                            connection| {
                    inner.ensure_ready()?;
                    if let Err(error) = crate::auth_wire::prompt_authorized(&inner, None, crate::ProtocolFlavor::V1) {
                        return responder.respond_with_error(error);
                    }
                    let bytes = message_bytes(&request);
                    let inner = Arc::clone(&inner);
                    connection.spawn(async move {
                        let servers = request.mcp_servers.into_iter().map(|server| serde_json::to_value(server).expect("MCP declaration")).collect();
                        let setup_response = inner.lifecycle.setup_response(responder.batch_id());
                        match open_session(&inner,request.cwd,request.additional_directories,None,false,servers, SetupRequest { bytes, flavor: crate::ProtocolFlavor::V1, cancellation: responder.cancellation(), response: &setup_response }).await {
                            Ok(setup) => {
                                let cell = config_cell(&inner, &setup.session.handle.session_id())?;
                                let view = cell.config_view().await.map_err(to_sdk)?;
                                let mut response = v1::NewSessionResponse::new(setup.session.handle.session_id()).config_options(view.v1_options).modes(view.modes);
                                if crate::legacy_model_selection(&inner.capabilities.lock().expect("capabilities")) {
                                    response = response.meta(serde_json::from_value::<serde_json::Map<String,Value>>(serde_json::json!({"tandrio":{"version":1,"models":view.legacy_models}})).expect("legacy model metadata"));
                                }
                                let key=agent_client_protocol::response_admit_key(responder.id());publish_session_response(&inner,setup,key,move||responder.respond(response)).await
                            },
                            Err(error) => {
                                let key = agent_client_protocol::response_admit_key(responder.id());
                                publish_session_error(&inner, &setup_response, key, move || responder.respond_with_error(error)).await
                            },
                        }
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let inner = Arc::clone(&inner);
                async move |request: crate::content::RawV1PromptRequest,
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
                            .respond_with_error(unknown_session_error());
                    }
                    let Some(cell) = inner.lifecycle.session(&session_id) else {
                        return responder
                            .respond_with_error(unknown_session_error());
                    };
                    if let Err(error) = crate::auth_wire::prompt_authorized(
                        &inner,
                        cell.active_provider().as_deref(),
                        crate::ProtocolFlavor::V1,
                    ) {
                        return responder.respond_with_error(error);
                    }
                    let guard_turn = match cell.try_begin() {
                        Ok(guard_turn) => guard_turn,
                        Err(error) => return responder.respond_with_error(to_sdk(error)),
                    };
                    let rpc = crate::transport::RpcToken::fresh();
                    let wire_id = agent_client_protocol::response_admit_key(responder.id());
                    let task_cell = cell.clone();
                    inner.lifecycle.retain_receipt(rpc, &session_id, crate::session_lifecycle::ReceiptOwner::turn(guard_turn));
                    inner.lifecycle.bind_receipt_batch(rpc, responder.batch_id());
                    let operation = inner.lifecycle.receipt_operation(rpc);
                    #[cfg(all(test, feature = "test-local-accepted"))]
                    let local_probe = cell.take_local_drop_spawn(&wire_id, rpc);
                    cell.arm_reply(
                        rpc,
                        wire_id,
                        Box::new(move |result| match result {
                            Ok(response) => responder.respond(response),
                            Err(error) => responder.respond_with_error(to_sdk(error)),
                        }),
                    );
                    #[cfg(all(test, feature = "test-local-accepted"))]
                    let (test_control, test_sentinel) = match local_probe {
                        Some(probe) => (Some(probe.control), Some(probe.sentinel)),
                        None => (None, None),
                    };
                    let task = async move {
                        #[cfg(all(test, feature = "test-local-accepted"))]
                        let _test_sentinel = test_sentinel;
                        let _operation = operation;
                        if let Err(error) = task_cell.prompt_v1(request, rpc).await {
                            task_cell.fail_reply(rpc, error);
                        }
                        drop(guard);
                        Ok(())
                    };
                    #[cfg(all(test, feature = "test-local-accepted"))]
                    let spawned = match test_control {
                        Some(control) => connection.spawn_with_test_drop(task, control),
                        None => connection.spawn(task),
                    };
                    #[cfg(not(all(test, feature = "test-local-accepted")))]
                    let spawned = connection.spawn(task);
                    if spawned.is_err() {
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
                            connection| {
                    let guard = match inner.admit_inbound(message_bytes(&request)) { Ok(guard) => guard, Err(error) => return responder.respond_with_error(error) };
                    let cell = match config_cell(&inner, &request.session_id.to_string()) { Ok(cell) => cell, Err(error) => return responder.respond_with_error(error) };
                    let value = match request.value { v1::SessionConfigOptionValue::ValueId { value } => value.to_string(), _ => return responder.respond_with_error(Error::invalid_params().data("configuration requires an advertised select value")) };
                    let cancellation = responder.cancellation();
                    connection.spawn(async move {
                        let _guard = guard;
                        match cell.set_config(&request.config_id.to_string(), &value, cancellation, crate::ProtocolFlavor::V1).await {
                            Ok(view) => responder.respond(v1::SetSessionConfigOptionResponse::new(view.v1_options)),
                            Err(error) => responder.respond_with_error(to_sdk(error)),
                        }
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let inner = Arc::clone(&inner);
                async move |request: v1::SetSessionModeRequest, responder: Responder<v1::SetSessionModeResponse>, connection| {
                    let guard = match inner.admit_inbound(message_bytes(&request)) { Ok(guard) => guard, Err(error) => return responder.respond_with_error(error) };
                    let cell = match config_cell(&inner, &request.session_id.to_string()) { Ok(cell) => cell, Err(error) => return responder.respond_with_error(error) };
                    let cancellation = responder.cancellation();
                    connection.spawn(async move {
                        let _guard = guard;
                        match cell.set_config("mode", &request.mode_id.to_string(), cancellation, crate::ProtocolFlavor::V1).await {
                            Ok(_) => responder.respond(v1::SetSessionModeResponse::new()),
                            Err(error) => responder.respond_with_error(to_sdk(error)),
                        }
                    })
                }
            }, agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let inner = Arc::clone(&inner);
                async move |request: crate::LegacySetModelRequest, responder: Responder<crate::LegacySetModelResponse>, connection| {
                    if !crate::legacy_model_selection(&inner.capabilities.lock().expect("capabilities")) { return responder.respond_with_error(Error::method_not_found()); }
                    let guard = match inner.admit_inbound(message_bytes(&request)) { Ok(guard) => guard, Err(error) => return responder.respond_with_error(error) };
                    let cell = match config_cell(&inner, &request.session_id) { Ok(cell) => cell, Err(error) => return responder.respond_with_error(error) };
                    let cancellation = responder.cancellation();
                    connection.spawn(async move {
                        let _guard = guard;
                        match cell.set_legacy_model(&request.model_id, cancellation).await {
                            Ok(_) => responder.respond(crate::LegacySetModelResponse {}),
                            Err(error) => responder.respond_with_error(to_sdk(error)),
                        }
                    })
                }
            }, agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let inner = Arc::clone(&inner);
                async move |request: v1::LoadSessionRequest, responder: Responder<v1::LoadSessionResponse>, connection| {
                    let bytes = message_bytes(&request);
                    let inner = Arc::clone(&inner);
                    connection.spawn(async move {
                        let servers = request.mcp_servers.into_iter().map(|s|serde_json::to_value(s).expect("MCP declaration")).collect();
                        let setup_response = inner.lifecycle.setup_response(responder.batch_id());
                        match open_session(&inner, request.cwd, request.additional_directories, Some(request.session_id.to_string()), true, servers, SetupRequest { bytes, flavor: crate::ProtocolFlavor::V1, cancellation: responder.cancellation(), response: &setup_response }).await {
                            Ok(setup) => {
                                let view = config_cell(&inner,&setup.session.handle.session_id())?.config_view().await.map_err(to_sdk)?;
                                let key=agent_client_protocol::response_admit_key(responder.id());publish_session_response(&inner,setup,key,move||responder.respond(v1::LoadSessionResponse::new().config_options(view.v1_options).modes(view.modes))).await
                            },
                            Err(error) => {
                                let key = agent_client_protocol::response_admit_key(responder.id());
                                publish_session_error(&inner, &setup_response, key, move || responder.respond_with_error(error)).await
                            },
                        }
                    })
                }
            }, agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let inner = Arc::clone(&inner);
                async move |request: v1::ResumeSessionRequest, responder: Responder<v1::ResumeSessionResponse>, connection| {
                    let bytes = message_bytes(&request);
                    let inner = Arc::clone(&inner);
                    connection.spawn(async move {
                        let servers = request.mcp_servers.into_iter().map(|s|serde_json::to_value(s).expect("MCP declaration")).collect();
                        let setup_response = inner.lifecycle.setup_response(responder.batch_id());
                        match open_session(&inner, request.cwd, request.additional_directories, Some(request.session_id.to_string()), false, servers, SetupRequest { bytes, flavor: crate::ProtocolFlavor::V1, cancellation: responder.cancellation(), response: &setup_response }).await {
                            Ok(setup) => {
                                let view = config_cell(&inner,&setup.session.handle.session_id())?.config_view().await.map_err(to_sdk)?;
                                let key=agent_client_protocol::response_admit_key(responder.id());publish_session_response(&inner,setup,key,move||responder.respond(v1::ResumeSessionResponse::new().config_options(view.v1_options).modes(view.modes))).await
                            },
                            Err(error) => {
                                let key = agent_client_protocol::response_admit_key(responder.id());
                                publish_session_error(&inner, &setup_response, key, move || responder.respond_with_error(error)).await
                            },
                        }
                    })
                }
            }, agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let inner=Arc::clone(&inner);
                async move |request: v1::DeleteSessionRequest, responder: Responder<v1::DeleteSessionResponse>, connection| {
                    inner.ensure_ready()?;
                    let guard=inner.admit_inbound(message_bytes(&request))?;
                    let inner=Arc::clone(&inner);
                    connection.spawn(async move {
                        let _guard=guard;
                        if responder.cancellation().is_cancelled(){return responder.respond_with_error(to_sdk(crate::session_transactions::cancelled()));}
                        let cell=inner.lifecycle.session(&request.session_id.to_string());
                        match inner.lifecycle.delete(&request.session_id.to_string()).await {
                            Ok(())=>{if responder.cancellation().is_cancelled(){return responder.respond_with_error(to_sdk(crate::session_transactions::cancelled()));}let key=agent_client_protocol::response_admit_key(responder.id());publish_close_response(&inner,cell,key,move||responder.respond(v1::DeleteSessionResponse::new())).await},
                            Err(error)=>responder.respond_with_error(to_sdk(error)),
                        }
                    })
                }
            }, agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let inner=Arc::clone(&inner);
                async move |request: v1::ForkSessionRequest, responder: Responder<v1::ForkSessionResponse>, connection| {
                    let bytes=message_bytes(&request);
                    let inner=Arc::clone(&inner);
                    connection.spawn(async move {
                        let servers=request.mcp_servers.into_iter().map(|s|serde_json::to_value(s).expect("MCP declaration")).collect();
                        let setup_response = inner.lifecycle.setup_response(responder.batch_id());
                        match fork_session(&inner,request.session_id.to_string(),request.cwd,request.additional_directories,servers, SetupRequest { bytes, flavor: crate::ProtocolFlavor::V1, cancellation: responder.cancellation(), response: &setup_response }).await {
                            Ok(setup)=>{
                                let view=config_cell(&inner,&setup.session.handle.session_id())?.config_view().await.map_err(to_sdk)?;
                                let response=v1::ForkSessionResponse::new(setup.session.handle.session_id()).config_options(view.v1_options).modes(view.modes);
                                let key=agent_client_protocol::response_admit_key(responder.id());
                                publish_session_response(&inner,setup,key,move||responder.respond(response)).await
                            },
                            Err(error) => {
                                let key = agent_client_protocol::response_admit_key(responder.id());
                                publish_session_error(&inner, &setup_response, key, move || responder.respond_with_error(error)).await
                            },
                        }
                    })
                }
            }, agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let inner = Arc::clone(&inner);
                async move |request: v1::ListSessionsRequest, responder: Responder<v1::ListSessionsResponse>, connection| {
                    inner.ensure_ready()?;
                    if let Err(error) = crate::auth_wire::prompt_authorized(&inner, None, crate::ProtocolFlavor::V1) {
                        return responder.respond_with_error(error);
                    }
                    let guard=inner.admit_inbound(message_bytes(&request))?;
                    let inner=Arc::clone(&inner);
                    connection.spawn(async move {
                        let _guard=guard;
                        let result=tokio::task::spawn_blocking(move ||list_sessions(&inner,request.cwd.as_deref(),request.cursor.as_deref())).await.map_err(|_|Error::internal_error())?;
                        match result {Ok(value)=>responder.respond(serde_json::from_value(value).map_err(|_|Error::internal_error())?),Err(error)=>responder.respond_with_error(error)}
                    })
                }
            }, agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let inner = Arc::clone(&inner);
                async move |request: v1::CloseSessionRequest,
                            responder: Responder<v1::CloseSessionResponse>,
                            connection| {
                    inner.ensure_ready()?;
                    let guard=inner.admit_inbound(message_bytes(&request))?;
                    let inner=Arc::clone(&inner);
                    connection.spawn(async move {
                        let _guard=guard;
                        let cell=inner.lifecycle.session(&request.session_id.to_string());
                        match inner.lifecycle.close_request(&request.session_id.to_string(), responder.batch_id()).await {
                            Ok(_)=>{let key=agent_client_protocol::response_admit_key(responder.id());publish_close_response(&inner,cell,key,move||responder.respond(v1::CloseSessionResponse::new())).await},
                            Err(error)=>responder.respond_with_error(to_sdk(error)),
                        }
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request({
            let inner = Arc::clone(&inner);
            async move |request: crate::extensions::QueueRequest, responder: agent_client_protocol::Responder<crate::extensions::AcceptedResponse>, connection| {
                let inner = Arc::clone(&inner);
                connection.spawn(async move { match crate::extensions::queue(&inner, request, crate::ProtocolFlavor::V1).await { Ok(response)=>responder.respond(response), Err(error)=>responder.respond_with_error(error) } })
            }
        }, agent_client_protocol::on_receive_request!())
        .on_receive_request({
            let inner = Arc::clone(&inner);
            async move |request: crate::extensions::SteerRequest, responder: agent_client_protocol::Responder<crate::extensions::AcceptedResponse>, connection| {
                let inner = Arc::clone(&inner);
                connection.spawn(async move { match crate::extensions::steer(&inner, request, crate::ProtocolFlavor::V1).await { Ok(response)=>responder.respond(response), Err(error)=>responder.respond_with_error(error) } })
            }
        }, agent_client_protocol::on_receive_request!())
        .on_receive_request({
            let inner = Arc::clone(&inner);
            async move |request: crate::extensions::KillTaskRequest, responder: agent_client_protocol::Responder<crate::extensions::KillResponse>, connection| {
                let inner = Arc::clone(&inner);
                connection.spawn(async move { match crate::extensions::kill_task(&inner, request).await { Ok(response)=>responder.respond(response), Err(error)=>responder.respond_with_error(error) } })
            }
        }, agent_client_protocol::on_receive_request!())
        .on_receive_request(
            {
                let inner = Arc::clone(&inner);
                async move |request: v1::AuthenticateRequest,
                            responder: Responder<v1::AuthenticateResponse>,
                            connection| {
                    let inner = Arc::clone(&inner);
                    let cancel = responder.cancellation();
                    connection.spawn(async move {
                        match crate::auth_wire::login(&inner, request.method_id.0.as_ref(), cancel).await {
                            Ok(()) => responder.respond(v1::AuthenticateResponse::new()),
                            Err(error) => responder.respond_with_error(error),
                        }
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let inner = Arc::clone(&inner);
                async move |_request: v1::LogoutRequest,
                            responder: Responder<v1::LogoutResponse>,
                            connection| {
                    let inner = Arc::clone(&inner);
                    let cancel = responder.cancellation();
                    connection.spawn(async move {
                        match crate::auth_wire::logout(&inner, cancel).await {
                            Ok(()) => responder.respond(v1::LogoutResponse::new()),
                            Err(error) => responder.respond_with_error(error),
                        }
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let inner = Arc::clone(&inner);
                async move |_request: v1::ListProvidersRequest,
                            responder: Responder<v1::ListProvidersResponse>,
                            connection| {
                    let inner = Arc::clone(&inner);
                    connection.spawn(async move {
                        match crate::auth_wire::list_v1(&inner) {
                            Ok(response) => responder.respond(response),
                            Err(error) => responder.respond_with_error(error),
                        }
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let inner = Arc::clone(&inner);
                async move |request: v1::SetProviderRequest,
                            responder: Responder<v1::SetProviderResponse>,
                            connection| {
                    let inner = Arc::clone(&inner);
                    let cancel = responder.cancellation();
                    connection.spawn(async move {
                        match crate::auth_wire::set_v1(&inner, request, cancel).await {
                            Ok(()) => responder.respond(v1::SetProviderResponse::new()),
                            Err(error) => responder.respond_with_error(error),
                        }
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let inner = Arc::clone(&inner);
                async move |request: v1::DisableProviderRequest,
                            responder: Responder<v1::DisableProviderResponse>,
                            connection| {
                    let inner = Arc::clone(&inner);
                    let cancel = responder.cancellation();
                    connection.spawn(async move {
                        match crate::auth_wire::disable_provider(
                            &inner,
                            request.provider_id.0.as_ref(),
                            cancel,
                        )
                        .await
                        {
                            Ok(()) => responder.respond(v1::DisableProviderResponse::new()),
                            Err(error) => responder.respond_with_error(error),
                        }
                    })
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
                    } else { let _=inner.lifecycle.cancel_child(&notification.session_id.to_string()).await; }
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
        .name("tandrio-v2")
        .on_receive_notification(
            {
                let inner=Arc::clone(&inner);
                async move |notification: v2::MessageMcpNotification, _connection| {
                    // Invalid/late notification is discarded; notifications have no response.
                    let _=inner.mcp_registry.receive_notification(inner.connection_id,serde_json::to_value(notification).expect("MCP notification"));
                    Ok(())
                }
            },agent_client_protocol::on_receive_notification!(),
        )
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
                    if let Err(error) = inner.mark_ready(crate::ProtocolFlavor::V2).await {
                        return responder.respond_with_error(error);
                    }
                    inner.store_capabilities(&request.capabilities);
                    if let Err(error) = start_v2_peer(Arc::clone(&inner), connection.clone()) {
                        return responder.respond_with_error(error);
                    }
                    responder.respond(
                        v2::InitializeResponse::new(
                            request.protocol_version,
                            v2::Implementation::new("tandrio", env!("CARGO_PKG_VERSION")),
                        )
                        .capabilities(
                            v2::AgentCapabilities::new().session(v2::SessionCapabilities::new().delete(v2::SessionDeleteCapabilities::new()).fork(v2::SessionForkCapabilities::new()).mcp(serde_json::from_value::<v2::McpCapabilities>(crate::mcp::agent_mcp_capabilities(crate::ProtocolFlavor::V2)).expect("MCP capabilities")).prompt(
                                serde_json::from_value::<v2::PromptCapabilities>(serde_json::json!({"image":if inner.lifecycle.input_capabilities().images {Some(serde_json::json!({}))} else {None},"embeddedContext":{}})).expect("prompt capabilities")
                            )),
                        )
                        .auth_methods(crate::auth_wire::v2_auth_methods(&inner, request.capabilities.auth.as_ref().and_then(|auth| auth.terminal.as_ref()).is_some()))
                        .meta(serde_json::from_value::<serde_json::Map<String,Value>>(crate::extensions::advertise_meta(false)).expect("extension capability")),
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
                            connection| {
                    inner.ensure_ready()?;
                    if let Err(error) = crate::auth_wire::prompt_authorized(&inner, None, crate::ProtocolFlavor::V2) {
                        return responder.respond_with_error(error);
                    }
                    let bytes = message_bytes(&request);
                    let inner = Arc::clone(&inner);
                    connection.spawn(async move {
                        let servers=request.mcp_servers.into_iter().map(|server|serde_json::to_value(server).expect("MCP declaration")).collect();
                        let setup_response = inner.lifecycle.setup_response(responder.batch_id());
                        match open_session(&inner,request.cwd.0,request.additional_directories.into_iter().map(|p|p.0).collect(),None,false,servers, SetupRequest { bytes, flavor: crate::ProtocolFlavor::V2, cancellation: responder.cancellation(), response: &setup_response }).await {
                            Ok(setup) => {
                                let cell = config_cell(&inner, &setup.session.handle.session_id())?;
                                let view = cell.config_view().await.map_err(to_sdk)?;
                                let commands=crate::commands::v2_commands(&crate::commands::catalog_for_handle(&setup.session.handle));
                                let response=v2::NewSessionResponse::new(setup.session.handle.session_id()).config_options(view.v2_options).available_commands(commands);let key=agent_client_protocol::response_admit_key(responder.id());publish_session_response(&inner,setup,key,move||responder.respond(response)).await
                            },
                            Err(error) => {
                                let key = agent_client_protocol::response_admit_key(responder.id());
                                publish_session_error(&inner, &setup_response, key, move || responder.respond_with_error(error)).await
                            },
                        }
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let inner = Arc::clone(&inner);
                async move |request: crate::content::RawV2PromptRequest,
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
                            .respond_with_error(unknown_session_error());
                    }
                    let Some(cell) = inner.lifecycle.session(&session_id) else {
                        return responder
                            .respond_with_error(unknown_session_error());
                    };
                    if let Err(error) = crate::auth_wire::prompt_authorized(
                        &inner,
                        cell.active_provider().as_deref(),
                        crate::ProtocolFlavor::V2,
                    ) {
                        return responder.respond_with_error(error);
                    }
                    let rpc = crate::transport::RpcToken::fresh();
                    let task_cell = cell.clone();
                    let cancellation = responder.cancellation();
                    let batch = responder.batch_id();
                    let wire_id = agent_client_protocol::response_admit_key(responder.id());
                    cell.arm_v2(rpc, wire_id, cancellation, move |result| match result {
                        Ok(response) => responder.respond(response),
                        Err(error) => responder.respond_with_error(to_sdk(error)),
                    });
                    if connection
                        .spawn(async move {
                            if let Err(error) = task_cell.prompt_v2(request, rpc, batch).await {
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
                            connection| {
                    let guard = match inner.admit_inbound(message_bytes(&request)) { Ok(guard) => guard, Err(error) => return responder.respond_with_error(error) };
                    let cell = match config_cell(&inner, &request.session_id.to_string()) { Ok(cell) => cell, Err(error) => return responder.respond_with_error(error) };
                    let value = match request.value { v2::SessionConfigOptionValue::Id { value } => value.to_string(), _ => return responder.respond_with_error(Error::invalid_params().data("configuration requires an advertised select value")) };
                    let cancellation = responder.cancellation();
                    connection.spawn(async move {
                        let _guard = guard;
                        match cell.set_config(&request.config_id.to_string(), &value, cancellation, crate::ProtocolFlavor::V2).await {
                            Ok(view) => responder.respond(v2::SetSessionConfigOptionResponse::new(view.v2_options)),
                            Err(error) => responder.respond_with_error(to_sdk(error)),
                        }
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let inner = Arc::clone(&inner);
                async move |request: v2::ResumeSessionRequest, responder: Responder<v2::ResumeSessionResponse>, connection| {
                    let bytes = message_bytes(&request);
                    let replay=match &request.replay_from {None=>false,Some(v2::ReplayFrom::Start(_))=>true,_=>return responder.respond_with_error(Error::invalid_params().data("unsupported replay cursor"))};
                    let inner = Arc::clone(&inner);
                    connection.spawn(async move {
                        let servers = request.mcp_servers.into_iter().map(|s|serde_json::to_value(s).expect("MCP declaration")).collect();
                        let setup_response = inner.lifecycle.setup_response(responder.batch_id());
                        match open_session(&inner, request.cwd.0, request.additional_directories.into_iter().map(|p|p.0).collect(), Some(request.session_id.to_string()), replay, servers, SetupRequest { bytes, flavor: crate::ProtocolFlavor::V2, cancellation: responder.cancellation(), response: &setup_response }).await {
                            Ok(setup) => {
                                let view = config_cell(&inner,&setup.session.handle.session_id())?.config_view().await.map_err(to_sdk)?;
                                let commands=crate::commands::v2_commands(&crate::commands::catalog_for_handle(&setup.session.handle));
                                let key=agent_client_protocol::response_admit_key(responder.id());publish_session_response(&inner,setup,key,move||responder.respond(v2::ResumeSessionResponse::new().config_options(view.v2_options).available_commands(commands))).await
                            },
                            Err(error) => {
                                let key = agent_client_protocol::response_admit_key(responder.id());
                                publish_session_error(&inner, &setup_response, key, move || responder.respond_with_error(error)).await
                            },
                        }
                    })
                }
            }, agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let inner=Arc::clone(&inner);
                async move |request: v2::DeleteSessionRequest, responder: Responder<v2::DeleteSessionResponse>, connection| {
                    inner.ensure_ready()?;
                    let guard=inner.admit_inbound(message_bytes(&request))?;
                    let inner=Arc::clone(&inner);
                    connection.spawn(async move {
                        let _guard=guard;
                        if responder.cancellation().is_cancelled(){return responder.respond_with_error(to_sdk(crate::session_transactions::cancelled()));}
                        let cell=inner.lifecycle.session(&request.session_id.to_string());
                        match inner.lifecycle.delete(&request.session_id.to_string()).await {
                            Ok(())=>{if responder.cancellation().is_cancelled(){return responder.respond_with_error(to_sdk(crate::session_transactions::cancelled()));}let key=agent_client_protocol::response_admit_key(responder.id());publish_close_response(&inner,cell,key,move||responder.respond(v2::DeleteSessionResponse::new())).await},
                            Err(error)=>responder.respond_with_error(to_sdk(error)),
                        }
                    })
                }
            }, agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let inner=Arc::clone(&inner);
                async move |request: v2::ForkSessionRequest, responder: Responder<v2::ForkSessionResponse>, connection| {
                    let bytes=message_bytes(&request);
                    let inner=Arc::clone(&inner);
                    connection.spawn(async move {
                        let servers=request.mcp_servers.into_iter().map(|s|serde_json::to_value(s).expect("MCP declaration")).collect();
                        let setup_response = inner.lifecycle.setup_response(responder.batch_id());
                        match fork_session(&inner,request.session_id.to_string(),request.cwd.0,request.additional_directories.into_iter().map(|p|p.0).collect(),servers, SetupRequest { bytes, flavor: crate::ProtocolFlavor::V2, cancellation: responder.cancellation(), response: &setup_response }).await {
                            Ok(setup)=>{
                                let view=config_cell(&inner,&setup.session.handle.session_id())?.config_view().await.map_err(to_sdk)?;
                                let commands=crate::commands::v2_commands(&crate::commands::catalog_for_handle(&setup.session.handle));
                                let response=v2::ForkSessionResponse::new(setup.session.handle.session_id()).config_options(view.v2_options).available_commands(commands);
                                let key=agent_client_protocol::response_admit_key(responder.id());
                                publish_session_response(&inner,setup,key,move||responder.respond(response)).await
                            },
                            Err(error) => {
                                let key = agent_client_protocol::response_admit_key(responder.id());
                                publish_session_error(&inner, &setup_response, key, move || responder.respond_with_error(error)).await
                            },
                        }
                    })
                }
            }, agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let inner = Arc::clone(&inner);
                async move |request: v2::ListSessionsRequest, responder: Responder<v2::ListSessionsResponse>, connection| {
                    inner.ensure_ready()?;
                    if let Err(error) = crate::auth_wire::prompt_authorized(&inner, None, crate::ProtocolFlavor::V2) {
                        return responder.respond_with_error(error);
                    }
                    let guard=inner.admit_inbound(message_bytes(&request))?;
                    let inner=Arc::clone(&inner);
                    connection.spawn(async move {
                        let _guard=guard;
                        let result=tokio::task::spawn_blocking(move ||list_sessions(&inner,request.cwd.as_ref().map(|p|p.0.as_path()),request.cursor.as_ref().map(|c|c.0.as_ref()))).await.map_err(|_|Error::internal_error())?;
                        match result {Ok(value)=>responder.respond(serde_json::from_value(value).map_err(|_|Error::internal_error())?),Err(error)=>responder.respond_with_error(error)}
                    })
                }
            }, agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let inner = Arc::clone(&inner);
                async move |request: v2::CloseSessionRequest,
                            responder: Responder<v2::CloseSessionResponse>,
                            connection| {
                    inner.ensure_ready()?;
                    let guard=inner.admit_inbound(message_bytes(&request))?;
                    let inner=Arc::clone(&inner);
                    connection.spawn(async move {
                        let _guard=guard;
                        let cell=inner.lifecycle.session(&request.session_id.to_string());
                        match inner.lifecycle.close_request(&request.session_id.to_string(), responder.batch_id()).await {
                            Ok(_)=>{let key=agent_client_protocol::response_admit_key(responder.id());publish_close_response(&inner,cell,key,move||responder.respond(v2::CloseSessionResponse::new())).await},
                            Err(error)=>responder.respond_with_error(to_sdk(error)),
                        }
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request({
            let inner = Arc::clone(&inner);
            async move |request: crate::extensions::QueueRequest, responder: agent_client_protocol::Responder<crate::extensions::AcceptedResponse>, connection| {
                let inner = Arc::clone(&inner);
                connection.spawn(async move { match crate::extensions::queue(&inner, request, crate::ProtocolFlavor::V2).await { Ok(response)=>responder.respond(response), Err(error)=>responder.respond_with_error(error) } })
            }
        }, agent_client_protocol::on_receive_request!())
        .on_receive_request({
            let inner = Arc::clone(&inner);
            async move |request: crate::extensions::SteerRequest, responder: agent_client_protocol::Responder<crate::extensions::AcceptedResponse>, connection| {
                let inner = Arc::clone(&inner);
                connection.spawn(async move { match crate::extensions::steer(&inner, request, crate::ProtocolFlavor::V2).await { Ok(response)=>responder.respond(response), Err(error)=>responder.respond_with_error(error) } })
            }
        }, agent_client_protocol::on_receive_request!())
        .on_receive_request({
            let inner = Arc::clone(&inner);
            async move |request: crate::extensions::KillTaskRequest, responder: agent_client_protocol::Responder<crate::extensions::KillResponse>, connection| {
                let inner = Arc::clone(&inner);
                connection.spawn(async move { match crate::extensions::kill_task(&inner, request).await { Ok(response)=>responder.respond(response), Err(error)=>responder.respond_with_error(error) } })
            }
        }, agent_client_protocol::on_receive_request!())
        .on_receive_request(
            {
                let inner = Arc::clone(&inner);
                async move |request: v2::LoginAuthRequest,
                            responder: Responder<v2::LoginAuthResponse>,
                            connection| {
                    let inner = Arc::clone(&inner);
                    let cancel = responder.cancellation();
                    connection.spawn(async move {
                        match crate::auth_wire::login(&inner, request.method_id.0.as_ref(), cancel).await {
                            Ok(()) => responder.respond(v2::LoginAuthResponse::new()),
                            Err(error) => responder.respond_with_error(error),
                        }
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let inner = Arc::clone(&inner);
                async move |_request: v2::LogoutAuthRequest,
                            responder: Responder<v2::LogoutAuthResponse>,
                            connection| {
                    let inner = Arc::clone(&inner);
                    let cancel = responder.cancellation();
                    connection.spawn(async move {
                        match crate::auth_wire::logout(&inner, cancel).await {
                            Ok(()) => responder.respond(v2::LogoutAuthResponse::new()),
                            Err(error) => responder.respond_with_error(error),
                        }
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let inner = Arc::clone(&inner);
                async move |_request: v2::ListProvidersRequest,
                            responder: Responder<v2::ListProvidersResponse>,
                            connection| {
                    let inner = Arc::clone(&inner);
                    connection.spawn(async move {
                        match crate::auth_wire::list_v2(&inner) {
                            Ok(response) => responder.respond(response),
                            Err(error) => responder.respond_with_error(error),
                        }
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let inner = Arc::clone(&inner);
                async move |request: v2::SetProviderRequest,
                            responder: Responder<v2::SetProviderResponse>,
                            connection| {
                    let inner = Arc::clone(&inner);
                    let cancel = responder.cancellation();
                    connection.spawn(async move {
                        match crate::auth_wire::set_v2(&inner, request, cancel).await {
                            Ok(()) => responder.respond(v2::SetProviderResponse::new()),
                            Err(error) => responder.respond_with_error(error),
                        }
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let inner = Arc::clone(&inner);
                async move |request: v2::DisableProviderRequest,
                            responder: Responder<v2::DisableProviderResponse>,
                            connection| {
                    let inner = Arc::clone(&inner);
                    let cancel = responder.cancellation();
                    connection.spawn(async move {
                        match crate::auth_wire::disable_provider(
                            &inner,
                            request.provider_id.0.as_ref(),
                            cancel,
                        )
                        .await
                        {
                            Ok(()) => responder.respond(v2::DisableProviderResponse::new()),
                            Err(error) => responder.respond_with_error(error),
                        }
                    })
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
                    } else { let _=inner.lifecycle.cancel_child(&notification.session_id.to_string()).await; }
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
}

// Failed consumers keep the writer alive so retained tickets can really flush.
// Closing that writer must follow the close reply's own physical receipt.
async fn publish_close_response(
    inner: &GatewayInner,
    cell: Option<crate::SessionCell>,
    key: String,
    respond: impl FnOnce() -> Result<(), Error>,
) -> Result<(), Error> {
    let Some(cell) = cell.filter(|cell| cell.consumer_connection_cleanup_pending()) else {
        return respond();
    };
    let gate = inner.lifecycle.response_gate();
    let _gate = gate.lock().await;
    let ticket = inner
        .outbox
        .enqueue_reply(crate::RpcToken::fresh(), &key)
        .map_err(to_sdk)?;
    respond()?;
    drop(_gate);
    inner.outbox.written(ticket).await.map_err(to_sdk)?;
    cell.finish_consumer_connection_cleanup();
    Ok(())
}

async fn publish_session_error(
    inner: &GatewayInner,
    setup: &crate::session_lifecycle::SetupResponse,
    key: String,
    respond: impl FnOnce() -> Result<(), Error>,
) -> Result<(), Error> {
    let gate = inner.lifecycle.response_gate();
    let _gate = gate.lock().await;
    let ticket = inner
        .outbox
        .enqueue_reply(setup.rpc(), &key)
        .map_err(to_sdk)?;
    inner.lifecycle.submit_receipt(setup.rpc(), vec![ticket]);
    // All setup work has ended. The real ticket, not this task, now owns
    // the lifecycle guard until the response is written or transport ends.
    inner.lifecycle.finish_receipt_operation(setup.rpc());
    if let Err(error) = respond() {
        inner.outbox.release_unsent(ticket);
        return Err(error);
    }
    Ok(())
}

async fn publish_session_response(
    inner: &GatewayInner,
    setup: crate::SessionSetup,
    key: String,
    respond: impl FnOnce() -> Result<(), Error>,
) -> Result<(), Error> {
    let cell = config_cell(inner, &setup.session.handle.session_id())?;
    let rpc = setup
        .receipt
        .ok_or_else(|| Error::internal_error().data("setup response ownership missing"))?;
    drop(setup);
    if let Ok(ticket) = cell.publish_commands().await {
        let _ = inner.outbox.barrier(&[ticket]).await;
    }
    // Startup usage is already queued. Flush it before the new-session result,
    // so a caller that pauses the writer cannot pin that traffic in the only slot.
    cell.wait_consumer_idle().await;
    let gate = inner.lifecycle.response_gate();
    let _gate = gate.lock().await;
    let outbox = inner.outbox.clone();
    let ticket = outbox.enqueue_reply(rpc, &key).map_err(to_sdk)?;
    inner.lifecycle.submit_receipt(rpc, vec![ticket]);
    inner.lifecycle.finish_receipt_operation(rpc);
    if let Err(error) = respond() {
        outbox.release_unsent(ticket);
        return Err(error);
    }
    Ok(())
}

fn list_sessions(
    inner: &GatewayInner,
    cwd: Option<&std::path::Path>,
    cursor: Option<&str>,
) -> Result<Value, Error> {
    let workspace = cwd
        .map(|cwd| {
            protocol::WorkspaceIdentity::new(
                inner.workspace.namespace.clone(),
                cwd.to_path_buf(),
                Vec::new(),
            )
        })
        .transpose()
        .map_err(|_| {
            to_sdk(crate::ProtocolError::invalid_params(
                "invalid catalog workspace",
            ))
        })?;
    let page = inner
        .lifecycle
        .catalog()
        .map_err(to_sdk)?
        .list_in_namespace(
            cwd,
            workspace.as_ref(),
            &inner.workspace.namespace,
            cursor,
            inner.connection_id,
        )
        .map_err(to_sdk)?;
    let sessions:Vec<_>=page.items.into_iter().map(|item|serde_json::json!({"sessionId":item.session_id,"cwd":item.workspace.roots()[0],"additionalDirectories":&item.workspace.roots()[1..],"title":item.title,"updatedAt":item.updated_at})).collect();
    let mut result = serde_json::json!({"sessions":sessions,"nextCursor":page.next_cursor});
    if !page.diagnostics.is_empty() {
        result["_meta"] = serde_json::json!({"tandrio":{"diagnostics":page.diagnostics}});
    }
    Ok(result)
}

/// Inbound setup context belongs to one SDK request; the response scope keeps
/// its exact receipt identity and operation lifetime across every setup await.
struct SetupRequest<'a> {
    bytes: usize,
    flavor: crate::ProtocolFlavor,
    cancellation: agent_client_protocol::RequestCancellation,
    response: &'a crate::session_lifecycle::SetupResponse,
}

async fn open_session(
    inner: &GatewayInner,
    cwd: std::path::PathBuf,
    additional: Vec<std::path::PathBuf>,
    restore_id: Option<String>,
    replay: bool,
    servers: Vec<Value>,
    request: SetupRequest<'_>,
) -> Result<crate::SessionSetup, Error> {
    let SetupRequest {
        bytes,
        flavor,
        cancellation,
        response,
    } = request;
    inner.ensure_ready()?;
    let _guard = inner.admit_inbound(bytes)?;
    let origin = crate::session_lifecycle::SessionOrigin {
        cwd: cwd.clone(),
        additional: additional.clone(),
        mcp: servers.clone(),
    };
    let mut bindings = inner.bindings_with_roots(cwd, additional).map_err(to_sdk)?;
    let mut start = inner.start_for(bindings.workspace.clone());
    crate::mcp::attach_servers(inner, &mut start, &mut bindings, servers, flavor)
        .map_err(to_sdk)?;
    let cancel = bindings.cancel.clone();
    if cancellation.is_cancelled() {
        cancel.cancel();
    }
    let watcher = tokio::spawn(async move {
        cancellation.cancelled().await;
        cancel.cancel();
    });
    let result = if let Some(id) = restore_id {
        if replay && flavor == crate::ProtocolFlavor::V1 {
            inner
                .lifecycle
                .load_with_response(&id, start, bindings, Some(response))
                .await
        } else {
            inner
                .lifecycle
                .resume_with_response(&id, start, bindings, Some(response))
                .await
        }
    } else {
        inner
            .lifecycle
            .create_for_response(start, bindings, response)
            .await
    }
    .map_err(to_sdk);
    watcher.abort();
    if let Ok(setup) = &result {
        inner
            .lifecycle
            .remember_origin(&setup.session.handle.session_id(), origin);
        if replay && flavor == crate::ProtocolFlavor::V2 {
            let cell = config_cell(inner, &setup.session.handle.session_id())?;
            crate::HistoryProjector::new(flavor)
                .replay(&cell, crate::ReplayStart::Start)
                .await
                .map_err(to_sdk)?
                .written()
                .await
                .map_err(to_sdk)?;
            cell.publish_session_info().await.map_err(to_sdk)?;
        }
    }
    result
}

fn unknown_session_error() -> Error {
    to_sdk(crate::ProtocolError::new(
        crate::ProtocolError::RESOURCE_NOT_FOUND,
        "unknown session",
    ))
}

fn config_cell(
    inner: &GatewayInner,
    session_id: &str,
) -> Result<crate::session::SessionCell, Error> {
    inner.ensure_ready()?;
    inner
        .lifecycle
        .session(session_id)
        .ok_or_else(unknown_session_error)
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
                PeerCmd::Request(request) if request.method == ClientMethod::MessageMcp => {
                    send_terminal::<v1::MessageMcpRequest, v1::MessageMcpResponse>(
                        &task_connection,
                        request,
                        "invalid MCP message",
                    );
                }
                PeerCmd::Request(request) if is_client_fs(request.method) => {
                    drive_v1_fs(&task_connection, request);
                }
                PeerCmd::Request(request) if is_client_terminal(request.method) => {
                    drive_v1_terminal(&task_connection, request);
                }
                PeerCmd::Request(request) if request.method == ClientMethod::CreateElicitation => {
                    match serde_json::from_value::<v1::CreateElicitationRequest>(request.params) {
                        Ok(typed) => spawn_fs_reply(
                            request.cancel,
                            request.reply,
                            task_connection.send_request(typed),
                        ),
                        Err(_) => {
                            let _ = request.reply.send(Err(crate::ProtocolError::invalid_params(
                                "invalid elicitation",
                            )));
                        }
                    }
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
                PeerCmd::Request(request) if request.method == ClientMethod::MessageMcp => {
                    match serde_json::from_value::<v2::MessageMcpRequest>(request.params) {
                        Ok(typed) => spawn_fs_reply(
                            request.cancel,
                            request.reply,
                            task_connection.send_request(typed),
                        ),
                        Err(_) => {
                            let _ = request.reply.send(Err(crate::ProtocolError::invalid_params(
                                "invalid MCP message",
                            )));
                        }
                    }
                }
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
                PeerCmd::Request(request) if request.method == ClientMethod::CreateElicitation => {
                    match serde_json::from_value::<v2::CreateElicitationRequest>(request.params) {
                        Ok(typed) => spawn_fs_reply(
                            request.cancel,
                            request.reply,
                            task_connection.send_request(typed),
                        ),
                        Err(_) => {
                            let _ = request.reply.send(Err(crate::ProtocolError::invalid_params(
                                "invalid elicitation",
                            )));
                        }
                    }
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
    N: FnOnce(&C, &str, &Value, &crate::transport::NotificationTransfer) -> Result<(), Error>,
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
            workspace,
            content,
        } => {
            let sent = protocol::with_content_workspace_sync(workspace.as_ref(), || {
                notify(
                    connection,
                    &method,
                    &params,
                    &outbox.notification_transfer(ticket),
                )
            });
            drop(content);
            if sent.is_err() {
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
    transfer: &crate::transport::NotificationTransfer,
) -> Result<(), Error> {
    if method == "session/update" {
        return connection.send_notification_with_context(
            agent_client_protocol::UntypedMessage::new(method, params)?,
            transfer,
        );
    }
    if method == "mcp/message" {
        return connection.send_notification_with_context(
            serde_json::from_value::<v1::MessageMcpNotification>(params.clone())
                .map_err(|_| Error::invalid_params())?,
            transfer,
        );
    }

    let notification = v1::AgentNotification::parse_message(method, params)?;
    connection.send_notification_with_context(notification, transfer)
}

fn v2_notify(
    connection: &agent_client_protocol::V2ConnectionTo<agent_client_protocol::Client>,
    method: &str,
    params: &Value,
    transfer: &crate::transport::NotificationTransfer,
) -> Result<(), Error> {
    if method == "session/update" {
        return connection.send_notification_with_context(
            agent_client_protocol::UntypedMessage::new(method, params)?,
            transfer,
        );
    }
    if method == "mcp/message" {
        return connection.send_notification_with_context(
            serde_json::from_value::<v2::MessageMcpNotification>(params.clone())
                .map_err(|_| Error::invalid_params())?,
            transfer,
        );
    }

    let notification = v2::AgentNotification::parse_message(method, params)?;
    connection.send_notification_with_context(notification, transfer)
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

fn message_bytes(message: &impl Serialize) -> usize {
    serde_json::to_vec(message)
        .map(|bytes| bytes.len().max(1))
        .unwrap_or(usize::MAX / 4)
}

async fn fork_session(
    inner: &GatewayInner,
    source: String,
    cwd: std::path::PathBuf,
    additional: Vec<std::path::PathBuf>,
    servers: Vec<Value>,
    request: SetupRequest<'_>,
) -> Result<crate::SessionSetup, Error> {
    let SetupRequest {
        bytes,
        flavor,
        cancellation,
        response,
    } = request;
    inner.ensure_ready()?;
    let _guard = inner.admit_inbound(bytes)?;
    crate::session_transactions::validate_id(&source).map_err(to_sdk)?;
    let mut bindings = inner.bindings_with_roots(cwd, additional).map_err(to_sdk)?;
    let mut start = inner.start_for(bindings.workspace.clone());
    crate::mcp::attach_servers(inner, &mut start, &mut bindings, servers, flavor)
        .map_err(to_sdk)?;
    let cancel = bindings.cancel.clone();
    if cancellation.is_cancelled() {
        cancel.cancel();
    }
    let watcher = tokio::spawn(async move {
        cancellation.cancelled().await;
        cancel.cancel();
    });
    let result = inner
        .lifecycle
        .fork_for_response(&source, start, bindings, response)
        .await
        .map_err(to_sdk);
    watcher.abort();
    result
}
