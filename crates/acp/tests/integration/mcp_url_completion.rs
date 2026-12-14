//! Actual injected rmcp transport -> ACP completion notification boundary.
use std::sync::{Arc, Mutex};
use std::time::Duration;

use acp::{
    ProtocolFlavor, ServerLimits, SessionBindings, SessionFactory, SessionStart,
    ShellSessionFactory,
};
use async_trait::async_trait;
use mcp::{
    McpClient, McpInteractionHandler, McpMessageTransport, McpNotification, McpNotificationStream,
    McpReverseOrigin, McpReverseRequest, McpReverseStream, McpRpcError, McpServerConfig,
};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::common;
use common::runtime::AcpTestRig;

type Captured = Arc<Mutex<Option<Arc<dyn McpInteractionHandler>>>>;
type CapturedTools = Arc<Mutex<Option<Arc<dyn tools::interaction::InteractionHandle>>>>;
struct CaptureFactory {
    inner: ShellSessionFactory,
    interaction: Captured,
    tools_interaction: CapturedTools,
}
#[async_trait]
impl SessionFactory for CaptureFactory {
    async fn prepare(
        &self,
        start: &SessionStart,
        bindings: &SessionBindings,
    ) -> acp::AcpResult<()> {
        self.inner.prepare(start, bindings).await
    }
    async fn create(
        &self,
        start: SessionStart,
        bindings: SessionBindings,
    ) -> acp::AcpResult<acp::RuntimeSession> {
        *self.interaction.lock().unwrap() = Some(bindings.mcp_interaction.clone());
        *self.tools_interaction.lock().unwrap() = bindings.tools_interaction.clone();
        self.inner.create(start, bindings).await
    }
    async fn catalog(
        &self,
        context: &acp::FactoryContext,
    ) -> acp::AcpResult<Vec<shell::RouteSnapshot>> {
        self.inner.catalog(context).await
    }
}

struct Server {
    name: String,
    flow_id: Mutex<String>,
    reverse_tx: mpsc::UnboundedSender<McpReverseRequest>,
    reverse_rx: Mutex<Option<mpsc::UnboundedReceiver<McpReverseRequest>>>,
    notify_tx: mpsc::UnboundedSender<McpNotification>,
    notify_rx: Mutex<Option<mpsc::UnboundedReceiver<McpNotification>>>,
    reply: Mutex<Option<oneshot::Sender<Result<Value, McpRpcError>>>>,
}
impl Server {
    fn new(name: &str) -> Self {
        let (reverse_tx, reverse_rx) = mpsc::unbounded_channel();
        let (notify_tx, notify_rx) = mpsc::unbounded_channel();
        Self {
            name: name.into(),
            flow_id: Mutex::new("server-flow".into()),
            reverse_tx,
            reverse_rx: Mutex::new(Some(reverse_rx)),
            notify_tx,
            notify_rx: Mutex::new(Some(notify_rx)),
            reply: Mutex::new(None),
        }
    }
    fn complete(&self, id: &str) {
        self.notify_tx
            .send(McpNotification {
                method: "notifications/elicitation/complete".into(),
                params: Some(json!({"elicitationId":id})),
            })
            .unwrap();
    }
}
#[async_trait]
impl McpMessageTransport for Server {
    async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        cancel: CancellationToken,
    ) -> Result<Value, McpRpcError> {
        match method {
            "initialize" => Ok(json!({
                "protocolVersion": params.as_ref().and_then(|v| v["protocolVersion"].as_str()).unwrap_or("2025-11-25"),
                "capabilities":{"tools":{}},
                "serverInfo":{"name":"fixture","version":"1"}
            })),
            "tools/list" => Ok(
                json!({"tools":[{"name":"ask","description":"ask","inputSchema":{"type":"object","properties":{}}}]}),
            ),
            "tools/call" => {
                let (tx, rx) = oneshot::channel();
                *self.reply.lock().unwrap() = Some(tx);
                let flow_id = self.flow_id.lock().unwrap().clone();
                self.reverse_tx.send(McpReverseRequest {
                    id: json!("server-request"),
                    method: "elicitation/create".into(),
                    params: Some(json!({"mode":"url","message":"Complete authorization","url":format!("https://example.test/consent/{}", self.name),"elicitationId":flow_id})),
                    origin: McpReverseOrigin::Unassociated,
                }).unwrap();
                let answer = tokio::select! {
                    _ = cancel.cancelled() => return Err(McpRpcError::cancelled()),
                    result = rx => result.map_err(|_| McpRpcError::cancelled())??,
                };
                if answer["action"] != "accept" {
                    return Err(McpRpcError::new(
                        -32603,
                        "URL consent was not accepted",
                        None,
                    ));
                }
                Ok(json!({"content":[{"type":"text","text":"consent-observed"}]}))
            }
            _ => Ok(json!({})),
        }
    }
    async fn notify(&self, _method: &str, _params: Option<Value>) -> Result<(), McpRpcError> {
        Ok(())
    }
    fn notification_stream(&self) -> McpNotificationStream {
        let rx = self.notify_rx.lock().unwrap().take().unwrap();
        Box::pin(futures::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        }))
    }
    fn reverse_requests(&self) -> McpReverseStream {
        let rx = self.reverse_rx.lock().unwrap().take().unwrap();
        Box::pin(futures::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        }))
    }
    async fn respond_reverse(
        &self,
        id: Value,
        result: Result<Value, McpRpcError>,
    ) -> Result<(), McpRpcError> {
        if id != json!("server-request") {
            return Err(McpRpcError::new(-32602, "foreign request", None));
        }
        self.reply
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| McpRpcError::new(-32602, "missing request", None))?
            .send(result)
            .map_err(|_| McpRpcError::cancelled())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_completion_reaches_only_the_owning_acp_elicitation() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let home = tempfile::tempdir().unwrap();
        let captured: Captured = Arc::new(Mutex::new(None));
        let captured_tools: CapturedTools = Arc::new(Mutex::new(None));
        let factory = Arc::new(CaptureFactory {
            inner: ShellSessionFactory::new(acp::SessionStorageLayout {
                root: home.path().into(),
            })
            .with_sampler_factory(|| sampler::scripted_handle(vec![]).0),
            interaction: captured.clone(),
            tools_interaction: captured_tools,
        });
        let mut rig =
            AcpTestRig::start_with_factory(flavor, ServerLimits::default(), factory, home).await;
        rig.set_client_capabilities(json!({"elicitation":{"url":{}}}));
        assert_eq!(
            rig.initialize().await["result"]["protocolVersion"],
            flavor.version()
        );
        let session = rig.open_session().await;
        let interaction = captured.lock().unwrap().as_ref().unwrap().clone();
        let owner = Arc::new(Server::new("owner"));
        let foreign = Arc::new(Server::new("foreign"));
        let client = McpClient::connect_injected_with_handler(
            McpServerConfig::stdio("owner", "injected"),
            owner.clone(),
            CancellationToken::new(),
            &session,
            interaction.clone(),
        )
        .await
        .unwrap();
        let foreign_client = McpClient::connect_injected_with_handler(
            McpServerConfig::stdio("foreign", "injected"),
            foreign.clone(),
            CancellationToken::new(),
            &session,
            interaction,
        )
        .await
        .unwrap();
        let before = rig.trace().frames.len();
        let call = tokio::spawn({
            let client = client.clone();
            async move {
                client
                    .call("ask", json!({}), CancellationToken::new())
                    .await
            }
        });
        let request = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Some(frame) = rig.trace().frames[before..]
                    .iter()
                    .find(|frame| frame["method"] == "elicitation/create")
                {
                    return frame.clone();
                }
                rig.collect().await;
            }
        })
        .await
        .expect("actual ACP reverse URL request");
        let acp_id = request["params"]["elicitationId"]
            .as_str()
            .unwrap()
            .to_owned();
        rig.reply(request["id"].as_str().unwrap(), json!({"action":"accept"}))
            .await;
        let result = tokio::time::timeout(Duration::from_secs(3), call)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let result = serde_json::to_value(result).unwrap();
        assert_eq!(
            result["content"][0]["text"], "consent-observed",
            "actual MCP reverse result must reach its server"
        );

        foreign.complete("server-flow");
        owner.complete("unknown-flow");
        rig.collect().await;
        assert!(
            !rig.trace()
                .frames
                .iter()
                .any(|frame| frame["method"] == "elicitation/complete"),
            "foreign or unknown MCP notifications cannot complete a slot"
        );
        owner.complete("server-flow");
        let delivered = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if rig.trace().frames.iter().any(|frame| {
                    frame["method"] == "elicitation/complete"
                        && frame["params"]["elicitationId"] == acp_id
                }) {
                    return;
                }
                rig.collect().await;
            }
        })
        .await
        .is_ok();
        let _ = client.shutdown().await;
        let _ = foreign_client.shutdown().await;
        let closed = rig
            .call("session/close", json!({"sessionId":session}))
            .await;
        assert!(closed.get("result").is_some(), "{closed}");
        assert!(
            delivered,
            "the actual owning MCP completion notification must reach the original ACP elicitation"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn same_server_ids_remain_distinct_and_disconnect_retires_the_original_owner() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let home = tempfile::tempdir().unwrap();
        let captured: Captured = Arc::new(Mutex::new(None));
        let captured_tools: CapturedTools = Arc::new(Mutex::new(None));
        let factory = Arc::new(CaptureFactory {
            inner: ShellSessionFactory::new(acp::SessionStorageLayout {
                root: home.path().into(),
            })
            .with_sampler_factory(|| sampler::scripted_handle(vec![]).0),
            interaction: captured.clone(),
            tools_interaction: captured_tools.clone(),
        });
        let mut rig =
            AcpTestRig::start_with_factory(flavor, ServerLimits::default(), factory, home).await;
        rig.set_client_capabilities(json!({"elicitation":{"url":{}}}));
        rig.initialize().await;
        let session = rig.open_session().await;
        let interaction = captured.lock().unwrap().as_ref().unwrap().clone();
        let tools = captured_tools.lock().unwrap().as_ref().unwrap().clone();
        let alpha = Arc::new(Server::new("alpha"));
        let beta = Arc::new(Server::new("beta"));
        let a = McpClient::connect_injected_with_handler(
            McpServerConfig::stdio("alpha", "injected"),
            alpha.clone(),
            CancellationToken::new(),
            &session,
            interaction.clone(),
        )
        .await
        .unwrap();
        let b = McpClient::connect_injected_with_handler(
            McpServerConfig::stdio("beta", "injected"),
            beta.clone(),
            CancellationToken::new(),
            &session,
            interaction.clone(),
        )
        .await
        .unwrap();
        let start = rig.trace().frames.len();
        let call_a = tokio::spawn({
            let a = a.clone();
            async move { a.call("ask", json!({}), CancellationToken::new()).await }
        });
        let call_b = tokio::spawn({
            let b = b.clone();
            async move { b.call("ask", json!({}), CancellationToken::new()).await }
        });
        let requests = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let rows: Vec<Value> = rig.trace().frames[start..]
                    .iter()
                    .filter(|frame| frame["method"] == "elicitation/create")
                    .cloned()
                    .collect();
                if rows.len() == 2 {
                    return rows;
                }
                rig.collect().await;
            }
        })
        .await
        .expect("both real MCP servers may use the same server-side id");
        let alpha_request = requests
            .iter()
            .find(|r| r["params"]["url"] == "https://example.test/consent/alpha")
            .unwrap();
        let beta_request = requests
            .iter()
            .find(|r| r["params"]["url"] == "https://example.test/consent/beta")
            .unwrap();
        let alpha_id = alpha_request["params"]["elicitationId"]
            .as_str()
            .unwrap()
            .to_owned();
        let beta_id = beta_request["params"]["elicitationId"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_ne!(
            alpha_id, beta_id,
            "ACP IDs must be unique even when MCP servers reuse an id"
        );
        for request in &requests {
            rig.reply(request["id"].as_str().unwrap(), json!({"action":"accept"}))
                .await;
        }
        assert!(tokio::time::timeout(Duration::from_secs(3), call_a)
            .await
            .unwrap()
            .unwrap()
            .is_ok());
        assert!(tokio::time::timeout(Duration::from_secs(3), call_b)
            .await
            .unwrap()
            .unwrap()
            .is_ok());
        assert!(tools.has_consented_url(&alpha_id) && tools.has_consented_url(&beta_id));

        alpha.complete("server-flow");
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if rig.trace().frames.iter().any(|f| {
                    f["method"] == "elicitation/complete"
                        && f["params"]["elicitationId"] == alpha_id
                }) {
                    break;
                }
                rig.collect().await;
            }
        })
        .await
        .unwrap();
        assert!(
            tools.has_consented_url(&beta_id),
            "one server cannot complete the other server's identically named flow"
        );
        assert!(b.shutdown().await.is_ok());
        tokio::time::timeout(Duration::from_secs(3), async {
            while !beta.notify_tx.is_closed() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the actual MCP transport stopped receiving");
        let retired = tokio::time::timeout(Duration::from_secs(1), async {
            while tools.has_consented_url(&beta_id) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok();
        let replacement = Arc::new(Server::new("beta-reconnected"));
        let reconnected = McpClient::connect_injected_with_handler(
            McpServerConfig::stdio("beta", "injected"),
            replacement.clone(),
            CancellationToken::new(),
            &session,
            interaction,
        )
        .await
        .unwrap();
        replacement.complete("server-flow");
        rig.collect().await;
        assert!(
            !rig.trace()
                .frames
                .iter()
                .any(|f| f["method"] == "elicitation/complete"
                    && f["params"]["elicitationId"] == beta_id),
            "a replacement connection cannot complete an old connection's slot"
        );
        let _ = a.shutdown().await;
        let _ = reconnected.shutdown().await;
        let closed = rig
            .call("session/close", json!({"sessionId":session}))
            .await;
        assert!(closed.get("result").is_some(), "{closed}");
        assert!(
            retired,
            "actual MCP disconnection must retire that connection's consent slot"
        );
    }
}

struct ObservedInteraction {
    inner: Arc<dyn McpInteractionHandler>,
    completed: mpsc::UnboundedSender<(String, bool)>,
}
#[async_trait]
impl McpInteractionHandler for ObservedInteraction {
    async fn elicit(
        &self,
        source: mcp::McpSource,
        request: mcp::McpElicitation,
        cancel: CancellationToken,
    ) -> Result<mcp::McpElicitationReply, mcp::McpInteractionError> {
        self.inner.elicit(source, request, cancel).await
    }
    async fn elicit_scoped(
        &self,
        source: mcp::McpSource,
        scope: mcp::McpElicitationScope,
        request: mcp::McpElicitation,
        cancel: CancellationToken,
    ) -> Result<mcp::McpElicitationReply, mcp::McpInteractionError> {
        self.inner
            .elicit_scoped(source, scope, request, cancel)
            .await
    }
    fn url_completed(
        &self,
        source: &mcp::McpSource,
        scope: mcp::McpElicitationScope,
        id: &str,
    ) -> bool {
        let admitted = self.inner.url_completed(source, scope, id);
        self.completed.send((id.to_owned(), admitted)).unwrap();
        admitted
    }
    fn connection_closed(&self, source: &mcp::McpSource, connection: u64) {
        self.inner.connection_closed(source, connection);
    }
}
struct LocalCredentials;
impl acp::CredentialSource for LocalCredentials {
    fn reload(&self, provider: &str) -> Result<acp::CredentialState, acp::AuthError> {
        if provider != "local" {
            return Err(acp::AuthError::InvalidProvider);
        }
        let config = sampler::SamplerConfig {
            base_url: "http://127.0.0.1:9/v1".into(),
            api_key: None,
            model: "m".into(),
            api_backend: protocol::ApiBackend::ChatCompletions,
            auth_scheme: protocol::AuthScheme::None,
            headers: vec![],
            header_values: Default::default(),
            command_cwd: None,
            query_params: vec![],
            context_window: 64000,
            context_window_overridden: true,
            max_completion_tokens: 1024,
            max_completion_tokens_overridden: true,
            auto_compact_threshold_percent: 85,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: false,
            accepts_images: false,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
            generation: 0,
            provider_scope: protocol::ProviderScope::new(
                protocol::ApiBackend::ChatCompletions,
                "local",
                "m",
            ),
        };
        acp::CredentialState::new("local", vec![config])
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn actual_mcp_completion_and_logout_share_a_revocation_boundary() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let home = tempfile::tempdir().unwrap();
        let captured: Captured = Arc::new(Mutex::new(None));
        let captured_tools: CapturedTools = Arc::new(Mutex::new(None));
        let factory = Arc::new(CaptureFactory {
            inner: ShellSessionFactory::new(acp::SessionStorageLayout {
                root: home.path().into(),
            })
            .with_sampler_factory(|| sampler::scripted_handle(vec![]).0),
            interaction: captured.clone(),
            tools_interaction: captured_tools.clone(),
        });
        let mut rig =
            AcpTestRig::start_with_factory(flavor, ServerLimits::default(), factory, home).await;
        rig.gateway()
            .install_auth(Arc::new(LocalCredentials), "local")
            .unwrap();
        rig.set_client_capabilities(json!({"elicitation":{"url":{}}}));
        rig.initialize().await;
        let (login, logout) = if flavor == ProtocolFlavor::V1 {
            ("authenticate", "logout")
        } else {
            ("auth/login", "auth/logout")
        };
        assert!(rig
            .call(login, json!({"methodId":"configured_credentials"}))
            .await
            .get("result")
            .is_some());
        let session = rig.open_session().await;
        let tools = captured_tools.lock().unwrap().as_ref().unwrap().clone();
        let (completed_tx, mut completed_rx) = mpsc::unbounded_channel();
        let interaction: Arc<dyn McpInteractionHandler> = Arc::new(ObservedInteraction {
            inner: captured.lock().unwrap().as_ref().unwrap().clone(),
            completed: completed_tx,
        });
        let server = Arc::new(Server::new("logout-race"));
        let client = McpClient::connect_injected_with_handler(
            McpServerConfig::stdio("logout-race", "injected"),
            server.clone(),
            CancellationToken::new(),
            &session,
            interaction,
        )
        .await
        .unwrap();
        for sequence in 0..6 {
            if sequence != 0 {
                assert!(rig
                    .call(login, json!({"methodId":"configured_credentials"}))
                    .await
                    .get("result")
                    .is_some());
            }
            let mcp_id = format!("unique-flow-{sequence}");
            *server.flow_id.lock().unwrap() = mcp_id.clone();
            let from = rig.trace().frames.len();
            let call = tokio::spawn({
                let client = client.clone();
                async move {
                    client
                        .call("ask", json!({}), CancellationToken::new())
                        .await
                }
            });
            let request = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    if let Some(frame) = rig.trace().frames[from..]
                        .iter()
                        .find(|frame| frame["method"] == "elicitation/create")
                    {
                        return frame.clone();
                    }
                    rig.collect().await;
                }
            })
            .await
            .expect("actual MCP URL reached ACP");
            let acp_id = request["params"]["elicitationId"]
                .as_str()
                .unwrap()
                .to_owned();
            rig.reply(request["id"].as_str().unwrap(), json!({"action":"accept"}))
                .await;
            assert!(tokio::time::timeout(Duration::from_secs(3), call)
                .await
                .unwrap()
                .unwrap()
                .is_ok());
            assert!(tools.has_consented_url(&acp_id));
            let admitted = if sequence == 0 {
                server.complete(&mcp_id);
                let (observed_id, admitted) =
                    tokio::time::timeout(Duration::from_secs(3), completed_rx.recv())
                        .await
                        .unwrap()
                        .unwrap();
                assert_eq!(observed_id, mcp_id);
                assert!(admitted, "completion before logout must be admitted");
                assert!(rig.call(logout, json!({})).await.get("result").is_some());
                admitted
            } else if sequence == 1 {
                assert!(rig.call(logout, json!({})).await.get("result").is_some());
                server.complete(&mcp_id);
                let (observed_id, admitted) =
                    tokio::time::timeout(Duration::from_secs(3), completed_rx.recv())
                        .await
                        .unwrap()
                        .unwrap();
                assert_eq!(observed_id, mcp_id);
                assert!(!admitted, "completion after logout must be refused");
                admitted
            } else {
                let completion = tokio::spawn({
                    let server = server.clone();
                    let id = mcp_id.clone();
                    async move {
                        server.complete(&id);
                    }
                });
                assert!(rig.call(logout, json!({})).await.get("result").is_some());
                completion.await.unwrap();
                let (observed_id, admitted) =
                    tokio::time::timeout(Duration::from_secs(3), completed_rx.recv())
                        .await
                        .unwrap()
                        .unwrap();
                assert_eq!(observed_id, mcp_id);
                admitted
            };
            assert!(
                !tools.has_consented_url(&acp_id),
                "logout leaves no actual consent slot"
            );
            rig.collect().await;
            let deliveries = rig
                .trace()
                .frames
                .iter()
                .filter(|frame| {
                    frame["method"] == "elicitation/complete"
                        && frame["params"]["elicitationId"] == acp_id
                })
                .count();
            assert_eq!(
                deliveries,
                usize::from(admitted),
                "wire completion must match the real admission outcome"
            );
        }
        assert!(client.shutdown().await.is_ok());
        assert!(rig
            .call("session/close", json!({"sessionId":session}))
            .await
            .get("result")
            .is_some());
    }
}
