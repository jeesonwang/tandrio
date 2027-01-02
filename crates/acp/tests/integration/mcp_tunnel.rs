use acp::{AcpMcpPeer, AcpMcpRegistry, AcpResult, ConnectionId, ResourceOwner};
use async_trait::async_trait;
use futures::{FutureExt, StreamExt};
use mcp::McpMessageTransport;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct Peer {
    requests: Mutex<Vec<Value>>,
    notifications: Mutex<Vec<Value>>,
}
#[async_trait]
impl AcpMcpPeer for Peer {
    async fn request(
        &self,
        value: Value,
        _: ResourceOwner,
        cancel: CancellationToken,
    ) -> AcpResult<Value> {
        self.requests.lock().unwrap().push(value.clone());
        match value["method"].as_str().unwrap() {
            "initialize" => Ok(
                json!({"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{},"resources":{"subscribe":true}},"serverInfo":{"name":"tunnel","version":"1"}}}),
            ),
            "tools/list" => Ok(
                json!({"result":{"tools":[{"name":"echo","description":"echo","inputSchema":{"type":"object"}}]}}),
            ),
            "wait" => {
                cancel.cancelled().await;
                Err(acp::ProtocolError::new(-32800, "cancelled"))
            }
            "error" => Ok(json!({"error":{"code":-32004,"message":"inner","data":{"x":1}}})),
            "tools/call" => {
                Ok(json!({"result":{"content":[{"type":"text","text":"tool result"}]}}))
            }
            "resources/read" => {
                Ok(json!({"result":{"contents":[{"uri":"test://a","text":"resource"}]}}))
            }
            _ => Ok(json!({"result":null})),
        }
    }
    fn notify(&self, value: Value) -> AcpResult<()> {
        self.notifications.lock().unwrap().push(value);
        Ok(())
    }
}
fn config(id: &str, name: &str) -> agent_client_protocol::schema::v1::McpServerAcp {
    serde_json::from_value(json!({"name":name,"serverId":id})).unwrap()
}
#[tokio::test]
async fn mcp_tunnel_preserves_inner_outcomes_and_binding() {
    let c = ConnectionId::fresh();
    let peer = Arc::new(Peer::default());
    let registry = AcpMcpRegistry::new(c, peer.clone());
    let first = registry
        .bind(ResourceOwner::new(c, "one"), config("s", "server"))
        .unwrap();
    let second = registry
        .bind(ResourceOwner::new(c, "two"), config("s", "server"))
        .unwrap();
    assert_eq!(registry.consumer_count("s"), 2);
    assert!(registry
        .bind(ResourceOwner::new(c, "three"), config("s", "other"))
        .is_err());
    assert!(registry
        .bind(
            ResourceOwner::new(ConnectionId::fresh(), "bad"),
            config("s", "server")
        )
        .is_err());
    let t = first.transport();
    assert_eq!(
        t.request("null", None, CancellationToken::new())
            .await
            .unwrap(),
        Value::Null
    );
    assert_eq!(
        t.request("error", None, CancellationToken::new())
            .await
            .unwrap_err()
            .code,
        -32004
    );
    assert_eq!(
        t.request(
            "tools/call",
            Some(json!({"name":"echo"})),
            CancellationToken::new()
        )
        .await
        .unwrap()["content"][0]["text"],
        "tool result"
    );
    assert_eq!(
        t.request(
            "resources/read",
            Some(json!({"uri":"test://a"})),
            CancellationToken::new()
        )
        .await
        .unwrap()["contents"][0]["text"],
        "resource"
    );
    let mut notifications = t.notification_stream();
    t.request(
        "resources/subscribe",
        Some(json!({"uri":"test://a"})),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let subscribe = peer.requests.lock().unwrap().last().unwrap().clone();
    let update = json!({"serverId":"s","requestId":subscribe["requestId"],"method":"notifications/resources/updated","params":{"uri":"test://a"}});
    registry.receive_notification(c, update.clone()).unwrap();
    assert_eq!(
        notifications.next().await.unwrap().method,
        "notifications/resources/updated"
    );
    assert_eq!(
        registry
            .receive_notification(
                c,
                json!({"serverId":"unknown","requestId":"x","method":"n"})
            )
            .unwrap_err()
            .code,
        -32002
    );
    assert!(registry
        .receive_notification(ConnectionId::fresh(), update.clone())
        .is_err());
    first.close();
    assert_eq!(registry.consumer_count("s"), 1);
    assert!(registry.receive_notification(c, update).is_err());
    assert_eq!(
        t.request("null", None, CancellationToken::new())
            .await
            .unwrap_err()
            .code,
        -32800
    );
    second
        .transport()
        .request("null", None, CancellationToken::new())
        .await
        .unwrap();
    second.close();
    assert_eq!(registry.active_inner_requests(), 0);
    assert_eq!(registry.consumer_count("s"), 0);
    assert!(registry
        .bind(ResourceOwner::new(c, "new"), config("s", "other"))
        .is_err());
}

#[tokio::test]
async fn cancellation_and_close_do_not_affect_shared_consumers() {
    let c = ConnectionId::fresh();
    let peer = Arc::new(Peer::default());
    let registry = AcpMcpRegistry::new(c, peer.clone());
    let a = registry
        .bind(ResourceOwner::new(c, "a"), config("s", "shared"))
        .unwrap();
    let b = registry
        .bind(ResourceOwner::new(c, "b"), config("s", "shared"))
        .unwrap();
    let other = registry
        .bind(ResourceOwner::new(c, "b"), config("other", "other"))
        .unwrap();
    let ta = a.transport();
    let tb = b.transport();
    let cancel = CancellationToken::new();
    let call = tokio::spawn({
        let ta = ta.clone();
        let cancel = cancel.clone();
        async move { ta.request("wait", None, cancel).await }
    });
    while registry.active_inner_requests() == 0 {
        tokio::task::yield_now().await;
    }
    let waiting = peer.requests.lock().unwrap().last().unwrap().clone();
    let mut na = ta.notification_stream();
    let mut nb = tb.notification_stream();
    registry.receive_notification(c,json!({"serverId":"s","requestId":waiting["requestId"],"method":"notifications/progress","params":{"progress":1}})).unwrap();
    assert_eq!(na.next().await.unwrap().params.unwrap()["progress"], 1);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(5), nb.next())
            .await
            .is_err()
    );
    // A valid id under a different declared server cannot steal this request.
    assert!(registry.receive_notification(c,json!({"serverId":"other","requestId":waiting["requestId"],"method":"notifications/progress"})).is_err());
    cancel.cancel();
    assert_eq!(call.await.unwrap().unwrap_err().code, -32800);
    assert_eq!(registry.active_inner_requests(), 0);
    assert!(registry.receive_notification(c,json!({"serverId":"s","requestId":waiting["requestId"],"method":"notifications/progress"})).is_err());
    let call = tokio::spawn({
        let tb = tb.clone();
        async move { tb.request("wait", None, CancellationToken::new()).await }
    });
    while registry.active_inner_requests() == 0 {
        tokio::task::yield_now().await;
    }
    registry.close_owner(&ResourceOwner::new(c, "a"));
    assert_eq!(registry.active_inner_requests(), 1);
    registry.close_owner(&ResourceOwner::new(c, "b"));
    assert_eq!(call.await.unwrap().unwrap_err().code, -32800);
    assert_eq!(registry.active_inner_requests(), 0);
    drop(other);
    registry.close();
    assert!(registry
        .bind(ResourceOwner::new(c, "resume"), config("s", "shared"))
        .is_err());
    assert!(!peer.notifications.lock().unwrap().is_empty());
}

#[tokio::test]
async fn unsubscribe_expires_only_its_subscription_and_dropped_future_is_cancelled() {
    let c = ConnectionId::fresh();
    let peer = Arc::new(Peer::default());
    let registry = AcpMcpRegistry::new(c, peer.clone());
    let lease = registry
        .bind(ResourceOwner::new(c, "a"), config("s", "shared"))
        .unwrap();
    let t = lease.transport();
    for uri in ["test://a", "test://b"] {
        t.request(
            "resources/subscribe",
            Some(json!({"uri":uri})),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    }
    let ids = peer.requests.lock().unwrap().clone();
    t.request(
        "resources/unsubscribe",
        Some(json!({"uri":"test://a"})),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(registry.active_inner_requests(), 1);
    assert!(registry.receive_notification(c,json!({"serverId":"s","requestId":ids[0]["requestId"],"method":"notifications/resources/updated","params":{"uri":"test://a"}})).is_err());
    registry.receive_notification(c,json!({"serverId":"s","requestId":ids[1]["requestId"],"method":"notifications/resources/updated","params":{"uri":"test://b"}})).unwrap();
    let call = tokio::spawn({
        let t = t.clone();
        async move { t.request("wait", None, CancellationToken::new()).await }
    });
    while registry.active_inner_requests() < 2 {
        tokio::task::yield_now().await;
    }
    call.abort();
    let _ = call.await;
    assert_eq!(registry.active_inner_requests(), 1);
    lease.close();
    assert_eq!(registry.active_inner_requests(), 0);
}

#[tokio::test]
async fn real_mcp_client_calls_tool_through_acp_tunnel() {
    use mcp::{
        McpClient, McpResourceAccess, McpResourceContent, McpResourceService, McpServerConfig,
        McpSource,
    };
    let c = ConnectionId::fresh();
    let peer = Arc::new(Peer::default());
    let registry = AcpMcpRegistry::new(c, peer.clone());
    let lease = registry
        .bind(ResourceOwner::new(c, "runtime"), config("s", "shared"))
        .unwrap();
    let mut config: McpServerConfig =
        serde_json::from_value(json!({"command":"injected-only"})).unwrap();
    config.name = "shared".into();
    let client = McpClient::connect_injected(
        config,
        lease.transport(),
        CancellationToken::new(),
        "runtime",
    )
    .await
    .unwrap();
    let result = client
        .call("echo", json!({}), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(result).unwrap()["content"][0]["text"],
        "tool result"
    );
    // Resource service uses the same actual tunnel contract, including subscription ids.
    let resource_lease = registry
        .bind(ResourceOwner::new(c, "resource"), super_config())
        .unwrap();
    let resource = McpResourceService::new(
        resource_lease.transport(),
        McpSource {
            server: "shared".into(),
            session_id: "resource".into(),
        },
    );
    let contents = resource
        .read("shared", "test://a", CancellationToken::new())
        .await
        .unwrap();
    assert!(matches!(&contents[0],McpResourceContent::Text{text,..} if text=="resource"));
    let mut updates = resource_lease.transport().notification_stream();
    let subscription = resource
        .subscribe("shared", "test://a", CancellationToken::new())
        .await
        .unwrap();
    let request = peer.requests.lock().unwrap().last().unwrap().clone();
    registry.receive_notification(c,json!({"serverId":"s","requestId":request["requestId"],"method":"notifications/resources/updated","params":{"uri":"test://a"}})).unwrap();
    assert_eq!(
        updates.next().await.unwrap().params.unwrap()["uri"],
        "test://a"
    );
    drop(subscription);
    client.shutdown().await.unwrap();
    registry.close();
}
fn super_config() -> agent_client_protocol::schema::v1::McpServerAcp {
    config("s", "shared")
}

#[tokio::test]
async fn lease_rebind_and_confirmed_cleanup_remove_subscriptions() {
    use acp::OwnedResource;
    let c = ConnectionId::fresh();
    let peer = Arc::new(Peer::default());
    let registry = AcpMcpRegistry::new(c, peer.clone());
    let mut lease = registry
        .bind(ResourceOwner::new(c, "pending"), config("s", "shared"))
        .unwrap();
    let t = lease.transport();
    lease.rebind_owner(ResourceOwner::new(c, "actual")).unwrap();
    t.request(
        "resources/subscribe",
        Some(json!({"uri":"test://a"})),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let request = peer.requests.lock().unwrap().last().unwrap().clone();
    assert!(registry.receive_notification(c,json!({"serverId":"s","requestId":request["requestId"],"method":"notifications/resources/updated","params":{"uri":"test://wrong"}})).is_err());
    registry.close_owner(&ResourceOwner::new(c, "pending"));
    assert_eq!(registry.consumer_count("s"), 1);
    lease.cleanup().await.unwrap();
    assert_eq!(registry.consumer_count("s"), 0);
    assert_eq!(
        peer.requests.lock().unwrap().last().unwrap()["method"],
        "resources/unsubscribe"
    );
    assert!(lease
        .rebind_owner(ResourceOwner::new(c, "resurrect"))
        .is_err());
}

use crate::common;
use common::runtime::AcpTestRig;

type InjectedMcpClient = (Arc<mcp::McpClient>, Arc<dyn McpMessageTransport>);

struct WireFactory {
    shell: acp::ShellSessionFactory,
    clients: Mutex<Vec<InjectedMcpClient>>,
    ordinary: Mutex<Vec<mcp::McpServerConfig>>,
    handles: Mutex<Vec<Arc<shell::SessionHandle>>>,
}
#[async_trait]
impl acp::SessionFactory for WireFactory {
    async fn create(
        &self,
        start: acp::SessionStart,
        bindings: acp::SessionBindings,
    ) -> AcpResult<acp::RuntimeSession> {
        self.ordinary
            .lock()
            .unwrap()
            .extend(start.mcp_servers.values().cloned());
        if let Some(binding) = bindings.mcp_bindings.first() {
            let transport = binding.transport.clone().unwrap();
            let client = mcp::McpClient::connect_injected(
                binding.config.clone(),
                transport.clone(),
                bindings.cancel.child_token(),
                "startup",
            )
            .await
            .map_err(|_| acp::ProtocolError::internal("injected handshake failed"))?;
            let result = client
                .call("echo", json!({}), CancellationToken::new())
                .await
                .map_err(|_| acp::ProtocolError::internal("injected tool failed"))?;
            assert_eq!(
                serde_json::to_value(result).unwrap()["content"][0]["text"],
                "wire tool"
            );
            self.clients.lock().unwrap().push((client, transport));
        }
        let runtime = self.shell.create(start, bindings).await?;
        self.handles.lock().unwrap().push(runtime.handle.clone());
        Ok(runtime)
    }
    async fn catalog(&self, context: &acp::FactoryContext) -> AcpResult<Vec<shell::RouteSnapshot>> {
        self.shell.catalog(context).await
    }
}
async fn wire_rig(version: acp::ProtocolFlavor) -> (AcpTestRig, Arc<WireFactory>) {
    let home = tempfile::tempdir().unwrap();
    let factory = Arc::new(WireFactory {
        shell: acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().to_path_buf(),
        })
        .with_sampler_factory(|| sampler::scripted_handle(vec![]).0),
        clients: Mutex::new(vec![]),
        ordinary: Mutex::new(vec![]),
        handles: Mutex::new(vec![]),
    });
    let mut rig = AcpTestRig::start_with_factory(
        version,
        acp::ServerLimits::default(),
        factory.clone(),
        home,
    )
    .await;
    let init = rig.initialize().await;
    match version {
        acp::ProtocolFlavor::V1 => assert_eq!(
            init["result"]["agentCapabilities"]["mcpCapabilities"]["acp"],
            true
        ),
        acp::ProtocolFlavor::V2 => assert_eq!(
            init["result"]["capabilities"]["session"]["mcp"]["acp"],
            json!({})
        ),
    }
    (rig, factory)
}
async fn answer_wire(rig: &mut AcpTestRig, start: usize) {
    let requests: Vec<_> = rig.trace().frames[start..]
        .iter()
        .flat_map(|frame| {
            frame
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or(std::slice::from_ref(frame))
        })
        .filter(|frame| frame["method"] == "mcp/message" && frame.get("id").is_some())
        .cloned()
        .collect();
    for frame in requests {
        let params = &frame["params"];
        let result = match params["method"].as_str().unwrap() {
            "initialize" => {
                json!({"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{},"resources":{"subscribe":true}},"serverInfo":{"name":"wire","version":"1"}}})
            }
            "tools/list" => {
                json!({"result":{"tools":[{"name":"echo","description":"echo","inputSchema":{"type":"object"}}]}})
            }
            "tools/call" => {
                if params["params"]["name"] == "error" {
                    json!({"error":{"code":-32004,"message":"inner wire failure","data":{"inner":true}}})
                } else {
                    json!({"result":{"content":[{"type":"text","text":"wire tool"}]}})
                }
            }
            "resources/read" => {
                json!({"result":{"contents":[{"uri":"test://wire","text":"wire resource"}]}})
            }
            "error" => {
                json!({"error":{"code":-32004,"message":"inner wire failure","data":{"inner":true}}})
            }
            _ => json!({"result":null}),
        };
        rig.reply(frame["id"].as_str().unwrap(), result).await;
    }
}

async fn settle_wire(rig: &mut AcpTestRig) {
    let start = rig.trace().frames.len();
    rig.collect().await;
    answer_wire(rig, start).await;
}

// A local completion need not produce another frame. Only race the receive
// against the task so a completion cannot cancel a partially written reply.
async fn drive_wire_task<T>(rig: &mut AcpTestRig, mut task: tokio::task::JoinHandle<T>) -> T {
    // Keep the request budget of 30 × 200 ms plus the 3 s join timeout.
    let deadline = Instant::now() + Duration::from_secs(9);
    loop {
        let start = rig.trace().frames.len();
        tokio::select! {
            result = &mut task => return result.expect("MCP wire task"),
            received = rig.receive_before(deadline) => {
                if !received {
                    task.abort();
                    panic!("MCP wire task timed out");
                }
            }
        }
        answer_wire(rig, start).await;
    }
}

async fn wire_response(rig: &mut AcpTestRig, id: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(response) = rig.peer_mut().take_id(id) {
            return response;
        }
        let start = rig.trace().frames.len();
        assert!(
            rig.receive_before(deadline).await,
            "missing wire response {id}"
        );
        answer_wire(rig, start).await;
    }
}

#[tokio::test(start_paused = true)]
async fn wire_task_can_finish_without_an_incoming_frame() {
    let mut rig = AcpTestRig::start(acp::ProtocolFlavor::V1).await;
    let start = Instant::now();
    let task = tokio::spawn(async {
        tokio::task::yield_now().await;
        42
    });
    assert_eq!(drive_wire_task(&mut rig, task).await, 42);
    assert!(start.elapsed() < Duration::from_millis(50));
    assert!(!rig.receive_before(start).await);
    let deadline = Instant::now() + Duration::from_millis(20);
    assert!(!rig.receive_before(deadline).await);
    assert!(Instant::now() >= deadline);
    assert!(rig.trace().frames.is_empty());
    rig.close_client().await;
}

async fn wire_open(rig: &mut AcpTestRig) -> String {
    let id=rig.begin_call("session/new",json!({"cwd":rig.cwd(),"mcpServers":[{"type":"acp","name":"shared","serverId":"provider-1"}]})).await;
    let response = wire_response(rig, &id).await;
    response["result"]["sessionId"]
        .as_str()
        .expect("wire fixture session open")
        .to_owned()
}
async fn wire_request(
    rig: &mut AcpTestRig,
    transport: Arc<dyn McpMessageTransport>,
    method: &str,
    params: Option<Value>,
) -> Result<Value, mcp::McpRpcError> {
    let method = method.to_owned();
    let task = tokio::spawn(async move {
        transport
            .request(&method, params, CancellationToken::new())
            .await
    });
    drive_wire_task(rig, task).await
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_local_mcp_reconnect_reports_sdk_cancellation() {
    use std::time::Duration;
    use tokio::time::timeout;

    let (mut rig, factory) = timeout(Duration::from_secs(5), wire_rig(acp::ProtocolFlavor::V1))
        .await
        .expect("MCP reconnect fixture initialization");
    let session = timeout(Duration::from_secs(5), wire_open(&mut rig))
        .await
        .expect("MCP reconnect fixture open");
    let gateway = rig.gateway();
    let handle = factory.handles.lock().unwrap()[0].clone();
    let observed = timeout(
        Duration::from_secs(15),
        std::panic::AssertUnwindSafe(async {
            timeout(Duration::from_secs(3), async {
                loop {
                    // The snapshot can become ready without another frame.
                    settle_wire(&mut rig).await;
                    if handle.mcp_snapshot().is_some_and(|snapshot| {
                        snapshot.statuses.get("shared") == Some(&mcp::McpServerStatus::Ready)
                    }) {
                        break;
                    }
                }
            })
            .await
            .expect("MCP reconnect fixture handshake");
            let first = rig.trace().frames.len();
            let id = rig.begin_call("session/prompt", json!({
            "sessionId":session, "prompt":[{"type":"text","text":"/mcps reconnect shared"}],
        })).await;
            timeout(Duration::from_secs(3), async {
                loop {
                    rig.receive_frames().await;
                    if rig.trace().frames[first..].iter().any(|frame| {
                        frame["method"] == "mcp/message"
                            && frame["params"]["method"] == "initialize"
                            && frame.get("id").is_some()
                    }) {
                        break;
                    }
                }
            })
            .await
            .expect("MCP reconnect handshake did not start");
            rig.notify("session/cancel", json!({"sessionId":session}))
                .await;
            let response = timeout(Duration::from_secs(3), rig.wait_id(&id))
                .await
                .expect("MCP reconnect cancellation response deadline");
            assert!(
                response["result"]["stopReason"] == "cancelled",
                "MCP reconnect cancellation result"
            );
            rig.collect().await; // Watch for a late assistant message after cancellation.
            assert!(
                !rig.trace().frames[first..].iter().any(|frame| {
                    matches!(
                        frame["params"]["update"]["sessionUpdate"].as_str(),
                        Some("agent_message" | "agent_message_chunk")
                    )
                }),
                "cancelled MCP reconnect emitted an assistant message"
            );
            let cell = gateway
                .lifecycle()
                .session(&session)
                .expect("MCP reconnect session owner");
            timeout(Duration::from_secs(3), async {
                while cell.is_busy() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("MCP reconnect foreground remained held");
            let error = timeout(Duration::from_secs(3), rig.call("session/prompt", json!({
            "sessionId":session, "prompt":[{"type":"text","text":"/mcps reconnect absent"}],
        }))).await.expect("MCP reconnect independent error deadline");
            assert!(
                error["error"]["code"] == acp::ProtocolError::INVALID_REQUEST
                    && error["error"]["message"]
                        .as_str()
                        .is_some_and(|message| { message.contains("unknown MCP server 'absent'") }),
                "MCP reconnect independent error"
            );
        })
        .catch_unwind(),
    )
    .await;
    let close = timeout(Duration::from_secs(3), gateway.lifecycle().close(&session)).await;
    let client_closed = timeout(Duration::from_secs(3), rig.try_close_client()).await;
    let driver_closed = rig.agent_join_status(Duration::from_secs(3)).await;
    match observed {
        Ok(Ok(())) => {}
        Ok(Err(panic)) => std::panic::resume_unwind(panic),
        Err(_) => panic!("MCP reconnect cancellation observation deadline"),
    }
    assert!(
        matches!(close, Ok(Ok(report)) if report.failed.is_empty() && report.unconfirmed.is_empty()),
        "MCP reconnect lifecycle close"
    );
    assert!(
        matches!(client_closed, Ok(Ok(()))) && driver_closed == Some(true),
        "MCP reconnect fixture close"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn typed_v1_and_v2_mcp_tunnels_run_tools_resources_updates_and_close() {
    for version in [acp::ProtocolFlavor::V1, acp::ProtocolFlavor::V2] {
        let (mut rig, factory) = wire_rig(version).await;
        let first = wire_open(&mut rig).await;
        let second = wire_open(&mut rig).await;
        // The production ShellSessionFactory wiring also consumes the bindings:
        // reconnect the actual actor's extension runtime and inspect its catalog.
        let handle = factory.handles.lock().unwrap()[0].clone();
        let reconnect = handle.submit_mcp_reconnect("shared".into());
        let reconnect = tokio::spawn(reconnect.completion);
        drive_wire_task(&mut rig, reconnect).await.unwrap().unwrap();
        let snapshot = handle.mcp_snapshot().expect("injected production runtime");
        assert_eq!(snapshot.statuses["shared"], mcp::McpServerStatus::Ready);
        assert_eq!(snapshot.registrations.len(), 1); // provider echo tool
        let (client, transport) = factory.clients.lock().unwrap()[0].clone();
        let second_transport = factory.clients.lock().unwrap()[1].1.clone();
        assert_eq!(
            wire_request(&mut rig, transport.clone(), "null", None)
                .await
                .unwrap(),
            Value::Null
        );
        let error = wire_request(&mut rig, transport.clone(), "error", None)
            .await
            .unwrap_err();
        assert_eq!(error.code, -32004);
        assert_eq!(error.data, Some(json!({"inner":true})));
        // Real rmcp client receives an inner error without losing the transport.
        let call = tokio::spawn({
            let client = client.clone();
            async move {
                client
                    .call("error", json!({}), CancellationToken::new())
                    .await
            }
        });
        assert!(drive_wire_task(&mut rig, call).await.is_err());
        let call = tokio::spawn({
            let client = client.clone();
            async move {
                client
                    .call("echo", json!({}), CancellationToken::new())
                    .await
            }
        });
        assert!(drive_wire_task(&mut rig, call).await.is_ok());
        // Cancellation forwards the same active inner request identity. A late
        // outer response cannot restore it or cancel the second consumer.
        let cancel = CancellationToken::new();
        let waiting = tokio::spawn({
            let client = client.clone();
            let cancel = cancel.clone();
            async move { client.call("wait", json!({}), cancel).await }
        });
        let deadline = Instant::now() + Duration::from_secs(4);
        let request = loop {
            let start = rig.trace().frames.len();
            assert!(rig.receive_before(deadline).await, "wire wait request");
            if let Some(request) = rig.trace().frames[start..].iter().find(|frame| {
                frame["method"] == "mcp/message"
                    && frame["params"]["method"] == "tools/call"
                    && frame["params"]["params"]["name"] == "wait"
            }) {
                break request.clone();
            }
        };
        cancel.cancel();
        assert!(matches!(
            waiting.await.unwrap(),
            Err(mcp::McpError::Cancelled)
        ));
        let deadline = Instant::now() + Duration::from_secs(2);
        let cancelled = loop {
            if let Some(frame) = rig.trace().frames.iter().find(|frame| {
                frame["method"] == "mcp/message"
                    && frame["params"]["method"] == "notifications/cancelled"
                    && frame["params"]["requestId"] == request["params"]["requestId"]
            }) {
                break frame;
            }
            assert!(rig.receive_before(deadline).await, "wire cancellation");
        };
        assert!(cancelled.get("id").is_none());
        rig.reply(request["id"].as_str().unwrap(), json!({"result":"late"}))
            .await;
        let read = wire_request(
            &mut rig,
            transport.clone(),
            "resources/read",
            Some(json!({"uri":"test://wire"})),
        )
        .await
        .unwrap();
        assert_eq!(read["contents"][0]["text"], "wire resource");
        let mut updates = client.message_transport().notification_stream();
        wire_request(
            &mut rig,
            transport.clone(),
            "resources/subscribe",
            Some(json!({"uri":"test://wire"})),
        )
        .await
        .unwrap();
        let subscribe = rig
            .trace()
            .frames
            .iter()
            .rev()
            .find(|f| {
                f["method"] == "mcp/message" && f["params"]["method"] == "resources/subscribe"
            })
            .unwrap()
            .clone();
        rig.notify("mcp/message",json!({"serverId":"provider-1","requestId":subscribe["params"]["requestId"],"method":"notifications/resources/updated","params":{"uri":"test://wire"}})).await;
        let update = tokio::time::timeout(std::time::Duration::from_secs(2), updates.next())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(update.params.unwrap()["uri"], "test://wire");
        let close = tokio::spawn({
            let lifecycle = rig.gateway().lifecycle();
            async move { lifecycle.close(&first).await }
        });
        let report = drive_wire_task(&mut rig, close).await.unwrap();
        settle_wire(&mut rig).await;
        assert!(report.failed.is_empty());
        assert!(report.unconfirmed.is_empty());
        assert_eq!(
            transport
                .request("null", None, CancellationToken::new())
                .await
                .unwrap_err()
                .code,
            -32800
        );
        assert_eq!(
            wire_request(&mut rig, second_transport.clone(), "null", None)
                .await
                .unwrap(),
            Value::Null
        );
        wire_request(
            &mut rig,
            second_transport.clone(),
            "resources/subscribe",
            Some(json!({"uri":"test://wire"})),
        )
        .await
        .unwrap();
        let before_close = rig.trace().frames.len();
        let close_id = rig
            .begin_call("session/close", json!({"sessionId":second}))
            .await;
        assert!(wire_response(&mut rig, &close_id)
            .await
            .get("result")
            .is_some());
        settle_wire(&mut rig).await;
        assert_eq!(
            rig.trace().frames[before_close..]
                .iter()
                .filter(|f| {
                    f["method"] == "mcp/message" && f["params"]["method"] == "resources/unsubscribe"
                })
                .count(),
            1
        );
        assert_eq!(
            second_transport
                .request("null", None, CancellationToken::new())
                .await
                .unwrap_err()
                .code,
            -32800
        );
        assert!(rig
            .trace()
            .frames
            .iter()
            .any(|f| f["method"] == "mcp/message"
                && f["params"]["method"] == "notifications/initialized"
                && f.get("id").is_none()));
        rig.close_client().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn typed_mcp_declarations_are_validated_before_factory_start() {
    let (mut rig, factory) = wire_rig(acp::ProtocolFlavor::V1).await;
    let bad=rig.call("session/new",json!({"cwd":rig.cwd(),"mcpServers":[{"type":"acp","name":"same","serverId":"a"},{"type":"acp","name":"same","serverId":"b"}]})).await;
    assert_eq!(bad["error"]["code"], -32602);
    assert!(factory.clients.lock().unwrap().is_empty());
    let opened=rig.call("session/new",json!({"cwd":rig.cwd(),"mcpServers":[
        {"name":"process","command":"/usr/bin/false","args":["arg"],"env":[{"name":"TOKEN","value":"secret"}]},
        {"type":"http","name":"http","url":"http://localhost:9/mcp","headers":[{"name":"Authorization","value":"secret"}]},
        {"type":"sse","name":"legacy","url":"http://localhost:9/sse","headers":[]}
    ]})).await;
    assert!(opened.get("result").is_some(), "{opened}");
    let configs = factory.ordinary.lock().unwrap();
    assert_eq!(configs.len(), 3);
    assert_eq!(
        configs.iter().find(|c| c.name == "process").unwrap().env["TOKEN"],
        "secret"
    );
    assert!(configs.iter().any(|c| c.legacy_sse));
    assert!(configs
        .iter()
        .all(|c| !c.session_jsonl().contains("secret")));
}

#[tokio::test]
async fn review_reconnect_stream_keeps_notifications() {
    let c = ConnectionId::fresh();
    let peer = Arc::new(Peer::default());
    let registry = AcpMcpRegistry::new(c, peer.clone());
    let lease = registry
        .bind(ResourceOwner::new(c, "a"), config("s", "shared"))
        .unwrap();
    let t = lease.transport();
    let old = t.notification_stream();
    drop(old);
    let mut replacement = t.notification_stream();
    t.request(
        "resources/subscribe",
        Some(json!({"uri":"test://a"})),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let id = peer.requests.lock().unwrap().last().unwrap()["requestId"].clone();
    registry.receive_notification(c,json!({"serverId":"s","requestId":id,"method":"notifications/resources/updated","params":{"uri":"test://a"}})).unwrap();
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_millis(50), replacement.next())
            .await
            .unwrap()
            .unwrap()
            .method,
        "notifications/resources/updated"
    );
}
struct BlockedRequests {
    calls: Mutex<Vec<Value>>,
}
#[async_trait]
impl AcpMcpPeer for BlockedRequests {
    async fn request(
        &self,
        value: Value,
        _: ResourceOwner,
        cancel: CancellationToken,
    ) -> AcpResult<Value> {
        self.calls.lock().unwrap().push(value);
        cancel.cancelled().await;
        Err(acp::ProtocolError::new(-32800, "cancelled"))
    }
    fn notify(&self, _: Value) -> AcpResult<()> {
        Ok(())
    }
}
#[tokio::test]
async fn review_resource_updates_require_subscription_identity() {
    let c = ConnectionId::fresh();
    let peer = Arc::new(BlockedRequests {
        calls: Mutex::new(vec![]),
    });
    let registry = AcpMcpRegistry::new(c, peer.clone());
    let lease = registry
        .bind(ResourceOwner::new(c, "a"), config("s", "shared"))
        .unwrap();
    for method in ["tools/call", "resources/read", "resources/subscribe"] {
        let t = lease.transport();
        let cancel = CancellationToken::new();
        let call = tokio::spawn({
            let cancel = cancel.clone();
            async move {
                t.request(
                    method,
                    Some(json!({"uri":"test://foreign","name":"wait"})),
                    cancel,
                )
                .await
            }
        });
        while registry.active_inner_requests() == 0 {
            tokio::task::yield_now().await;
        }
        let id = peer.calls.lock().unwrap().last().unwrap()["requestId"].clone();
        assert!(registry.receive_notification(c,json!({"serverId":"s","requestId":id,"method":"notifications/resources/updated","params":{"uri":"test://foreign"}})).is_err(),"injection with {method}");
        cancel.cancel();
        let _ = call.await;
    }
}

struct CleanupFailures {
    calls: Mutex<Vec<Value>>,
    hang_one: bool,
}
#[async_trait]
impl AcpMcpPeer for CleanupFailures {
    async fn request(
        &self,
        value: Value,
        _: ResourceOwner,
        cancel: CancellationToken,
    ) -> AcpResult<Value> {
        self.calls.lock().unwrap().push(value.clone());
        if self.hang_one
            && value["method"] == "resources/unsubscribe"
            && value["params"]["uri"] == "test://one"
        {
            cancel.cancelled().await;
        }
        Ok(if value["method"] == "resources/unsubscribe" {
            json!({"error":{"code":-32001,"message":"cleanup failed"}})
        } else {
            json!({"result":{}})
        })
    }
    fn notify(&self, _: Value) -> AcpResult<()> {
        Ok(())
    }
}
#[tokio::test]
async fn review_cleanup_attempts_every_uri_and_reports_each_failure() {
    use acp::OwnedResource;
    let c = ConnectionId::fresh();
    let peer = Arc::new(CleanupFailures {
        calls: Mutex::new(vec![]),
        hang_one: true,
    });
    let registry = AcpMcpRegistry::new(c, peer.clone());
    let mut lease = registry
        .bind(ResourceOwner::new(c, "a"), config("s", "shared"))
        .unwrap();
    for uri in ["test://one", "test://two", "test://three"] {
        lease
            .transport()
            .request(
                "resources/subscribe",
                Some(json!({"uri":uri})),
                CancellationToken::new(),
            )
            .await
            .unwrap();
    }
    let all_started = tokio::spawn({
        let peer = peer.clone();
        async move {
            tokio::time::timeout(std::time::Duration::from_millis(100), async move {
                loop {
                    let started = peer
                        .calls
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|v| v["method"] == "resources/unsubscribe")
                        .count();
                    if started == 3 {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("a hung cleanup must not delay attempting other URIs");
        }
    });
    let error = lease.cleanup().await.unwrap_err();
    all_started.await.unwrap();
    assert!(error.unconfirmed);
    assert_eq!(
        peer.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|v| v["method"] == "resources/unsubscribe")
            .count(),
        3
    );
    for uri in ["test://one", "test://two", "test://three"] {
        assert!(error.message.contains(uri), "{error}");
    }
}
#[tokio::test]
async fn review_shared_uri_reference_count_survives_close_and_unsubscribe() {
    use acp::OwnedResource;
    let c = ConnectionId::fresh();
    let peer = Arc::new(Peer::default());
    let registry = AcpMcpRegistry::new(c, peer.clone());
    let mut a = registry
        .bind(ResourceOwner::new(c, "a"), config("s", "shared"))
        .unwrap();
    let b = registry
        .bind(ResourceOwner::new(c, "b"), config("s", "shared"))
        .unwrap();
    let mut last = registry
        .bind(ResourceOwner::new(c, "c"), config("s", "shared"))
        .unwrap();
    let mut updates = last.transport().notification_stream();
    for t in [a.transport(), b.transport(), last.transport()] {
        t.request(
            "resources/subscribe",
            Some(json!({"uri":"test://shared"})),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    }
    let id = peer
        .requests
        .lock()
        .unwrap()
        .iter()
        .find(|v| v["method"] == "resources/subscribe")
        .unwrap()["requestId"]
        .clone();
    assert_eq!(
        peer.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|v| v["method"] == "resources/subscribe")
            .count(),
        1
    );
    a.cleanup().await.unwrap();
    b.transport()
        .request(
            "resources/unsubscribe",
            Some(json!({"uri":"test://shared"})),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(!peer
        .requests
        .lock()
        .unwrap()
        .iter()
        .any(|v| v["method"] == "resources/unsubscribe"));
    registry.receive_notification(c,json!({"serverId":"s","requestId":id,"method":"notifications/resources/updated","params":{"uri":"test://shared"}})).unwrap();
    assert_eq!(
        updates.next().await.unwrap().params.unwrap()["uri"],
        "test://shared"
    );
    last.cleanup().await.unwrap();
    assert_eq!(
        peer.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|v| v["method"] == "resources/unsubscribe")
            .count(),
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review_typed_wire_runtime_reconnect_and_shared_subscription_survive_consumer_close() {
    for version in [acp::ProtocolFlavor::V1, acp::ProtocolFlavor::V2] {
        let (mut rig, factory) = wire_rig(version).await;
        let first = wire_open(&mut rig).await;
        let second = wire_open(&mut rig).await;
        let first_transport = factory.clients.lock().unwrap()[0].1.clone();
        let (second_client, second_transport) = factory.clients.lock().unwrap()[1].clone();
        let mut cfg: mcp::McpServerConfig = serde_json::from_value(json!({})).unwrap();
        cfg.name = "shared".into();
        let runtime = Arc::new(mcp::McpRuntime::from_bindings(
            first.clone(),
            vec![mcp::McpRuntimeBinding {
                config: cfg,
                role: mcp::McpServerRole::ModelTools,
                transport: Some(first_transport.clone()),
            }],
            rig.cwd().to_path_buf(),
        ));
        let init = tokio::spawn({
            let runtime = runtime.clone();
            async move { runtime.initialize(CancellationToken::new()).await }
        });
        drive_wire_task(&mut rig, init).await.unwrap();
        let old = runtime.connected_client("shared").unwrap();
        let reconnect = tokio::spawn({
            let runtime = runtime.clone();
            async move { runtime.reconnect("shared", CancellationToken::new()).await }
        });
        drive_wire_task(&mut rig, reconnect).await.unwrap();
        let fresh = runtime.connected_client("shared").unwrap();
        assert!(!Arc::ptr_eq(&old, &fresh));
        assert_eq!(
            runtime.snapshot().statuses["shared"],
            mcp::McpServerStatus::Ready
        );
        let mut fresh_notes = fresh.message_transport().notification_stream();
        let mut remaining_notes = second_client.message_transport().notification_stream();
        for transport in [first_transport, second_transport] {
            wire_request(
                &mut rig,
                transport,
                "resources/subscribe",
                Some(json!({"uri":"test://shared"})),
            )
            .await
            .unwrap();
        }
        let subscriptions: Vec<_> = rig
            .trace()
            .frames
            .iter()
            .filter(|f| {
                f["method"] == "mcp/message" && f["params"]["method"] == "resources/subscribe"
            })
            .collect();
        assert_eq!(subscriptions.len(), 1);
        let canonical = subscriptions[0]["params"]["requestId"].clone();
        for method in [
            "notifications/resources/updated",
            "notifications/resources/list_changed",
        ] {
            let mut note = json!({"serverId":"provider-1","requestId":canonical,"method":method});
            if method.ends_with("updated") {
                note["params"] = json!({"uri":"test://shared"});
            }
            rig.notify("mcp/message", note).await;
            assert_eq!(
                tokio::time::timeout(std::time::Duration::from_secs(2), fresh_notes.next())
                    .await
                    .unwrap()
                    .unwrap()
                    .method,
                method
            );
            assert_eq!(
                tokio::time::timeout(std::time::Duration::from_secs(2), remaining_notes.next())
                    .await
                    .unwrap()
                    .unwrap()
                    .method,
                method
            );
        }
        assert_eq!(fresh.resource_updates(), vec!["test://shared"]);
        let close = tokio::spawn({
            let lifecycle = rig.gateway().lifecycle();
            async move { lifecycle.close(&first).await }
        });
        let report = drive_wire_task(&mut rig, close).await.unwrap();
        settle_wire(&mut rig).await;
        assert!(report.failed.is_empty() && report.unconfirmed.is_empty());
        assert!(!rig
            .trace()
            .frames
            .iter()
            .any(|f| f["method"] == "mcp/message"
                && f["params"]["method"] == "resources/unsubscribe"));
        // Provider still emits the original canonical id, even though its first
        // consumer has closed. The surviving consumer must keep receiving it.
        rig.notify("mcp/message",json!({"serverId":"provider-1","requestId":canonical,"method":"notifications/resources/updated","params":{"uri":"test://shared"}})).await;
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(2), remaining_notes.next())
                .await
                .unwrap()
                .unwrap()
                .params
                .unwrap()["uri"],
            "test://shared"
        );
        let close = tokio::spawn({
            let lifecycle = rig.gateway().lifecycle();
            async move { lifecycle.close(&second).await }
        });
        let report = drive_wire_task(&mut rig, close).await.unwrap();
        settle_wire(&mut rig).await;
        assert!(report.failed.is_empty() && report.unconfirmed.is_empty());
        assert_eq!(
            rig.trace()
                .frames
                .iter()
                .filter(|f| f["method"] == "mcp/message"
                    && f["params"]["method"] == "resources/unsubscribe")
                .count(),
            1
        );
        runtime.shutdown().await.unwrap();
        rig.close_client().await;
    }
}

#[tokio::test]
async fn review_notification_overflow_fails_real_adapter_and_explicit_reconnect_restores_it() {
    let c = ConnectionId::fresh();
    let peer = Arc::new(Peer::default());
    let registry = AcpMcpRegistry::new(c, peer.clone());
    let lease = registry
        .bind(ResourceOwner::new(c, "a"), config("s", "shared"))
        .unwrap();
    let t = lease.transport();
    let mut cfg: mcp::McpServerConfig = serde_json::from_value(json!({})).unwrap();
    cfg.name = "shared".into();
    let runtime = mcp::McpRuntime::from_bindings(
        "a",
        vec![mcp::McpRuntimeBinding {
            config: cfg,
            role: mcp::McpServerRole::ModelTools,
            transport: Some(t.clone()),
        }],
        std::path::PathBuf::from("/tmp"),
    );
    runtime.initialize(CancellationToken::new()).await.unwrap();
    let old = runtime.connected_client("shared").unwrap();
    t.request(
        "resources/subscribe",
        Some(json!({"uri":"test://a"})),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let id = peer.requests.lock().unwrap().last().unwrap()["requestId"].clone();
    // Single-thread executor: no await lets the real injected adapter consume
    // these 512 valid messages until the 128-entry source has visibly lagged.
    for _ in 0..512 {
        registry.receive_notification(c,json!({"serverId":"s","requestId":id,"method":"notifications/resources/updated","params":{"uri":"test://a"}})).unwrap();
    }
    tokio::time::timeout(std::time::Duration::from_millis(250), async {
        while runtime.snapshot().statuses["shared"] == mcp::McpServerStatus::Ready {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect(
        "overflow must produce observable failure, not leave Ready with a dead notification stream",
    );
    let failed = runtime.snapshot();
    assert_eq!(failed.statuses["shared"], mcp::McpServerStatus::Failed);
    assert!(failed.registrations.is_empty());
    assert!(old
        .call("echo", json!({}), CancellationToken::new())
        .await
        .is_err());
    // Recovery is explicit: establish a fresh adapter and refresh its catalog;
    // no failed tool call or resource operation is automatically replayed.
    runtime
        .reconnect("shared", CancellationToken::new())
        .await
        .unwrap();
    let fresh = runtime.connected_client("shared").unwrap();
    assert_eq!(
        runtime.snapshot().statuses["shared"],
        mcp::McpServerStatus::Ready
    );
    assert_eq!(
        peer.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request["method"] == "tools/call")
            .count(),
        0,
        "failed tool calls must not be replayed during recovery"
    );
    let mut notes = fresh.message_transport().notification_stream();
    registry.receive_notification(c,json!({"serverId":"s","requestId":id,"method":"notifications/resources/updated","params":{"uri":"test://a"}})).unwrap();
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_millis(250), notes.next())
            .await
            .unwrap()
            .unwrap()
            .params
            .unwrap()["uri"],
        "test://a"
    );
    assert_eq!(
        fresh
            .call("echo", json!({}), CancellationToken::new())
            .await
            .unwrap()
            .content
            .len(),
        1
    );
    runtime.shutdown().await.unwrap();
}
