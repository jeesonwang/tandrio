//! Consumer-side MCP transport. Provider identifiers are scoped to one ACP connection.
use crate::{AcpResult, ConnectionId, ProtocolError, ResourceOwner};
use agent_client_protocol::schema::v1::McpServerAcp;
use async_trait::async_trait;
use futures::stream;
use mcp::{McpMessageTransport, McpNotification, McpNotificationStream, McpRpcError};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// The connection task owns the SDK; transports carry only serializable work.
#[async_trait]
pub trait AcpMcpPeer: Send + Sync {
    async fn request(
        &self,
        message: Value,
        owner: ResourceOwner,
        cancel: CancellationToken,
    ) -> AcpResult<Value>;
    fn notify(&self, message: Value) -> AcpResult<()>;
}

struct Consumer {
    owner: ResourceOwner,
    cancel: CancellationToken,
    tx: broadcast::Sender<McpNotification>,
}
struct Request {
    consumer: u64,
}
struct Subscription {
    request_id: String,
    consumers: HashSet<u64>,
    result: Value,
    cleanup_consumer: u64,
    cleanup_owner: ResourceOwner,
}
struct Binding {
    // Tombstones remain until connection teardown: a provider may not repurpose an id.
    name: String,
    consumers: HashMap<u64, Consumer>,
    requests: HashMap<String, Request>,
    subscriptions: HashMap<String, Subscription>,
    subscription_gate: Arc<tokio::sync::Mutex<()>>,
}
struct State {
    bindings: HashMap<String, Binding>,
    closed: bool,
}
struct Inner {
    connection: ConnectionId,
    peer: Arc<dyn AcpMcpPeer>,
    next: AtomicU64,
    state: Mutex<State>,
}
#[derive(Clone)]
pub struct AcpMcpRegistry {
    inner: Arc<Inner>,
}
impl AcpMcpRegistry {
    pub fn new(connection: ConnectionId, peer: Arc<dyn AcpMcpPeer>) -> Self {
        Self {
            inner: Arc::new(Inner {
                connection,
                peer,
                next: AtomicU64::new(1),
                state: Mutex::new(State {
                    bindings: HashMap::new(),
                    closed: false,
                }),
            }),
        }
    }
    pub fn bind(&self, owner: ResourceOwner, config: McpServerAcp) -> AcpResult<TunnelLease> {
        if owner.connection != self.inner.connection {
            return Err(missing("MCP connection mismatch"));
        }
        let server = config.server_id.0.to_string();
        if server.is_empty() || config.name.is_empty() {
            return Err(ProtocolError::invalid_params("empty MCP server identity"));
        }
        let mut state = self.inner.state.lock().expect("MCP registry");
        if state.closed {
            return Err(missing("MCP connection closed"));
        }
        let binding = state
            .bindings
            .entry(server.clone())
            .or_insert_with(|| Binding {
                name: config.name.clone(),
                consumers: HashMap::new(),
                requests: HashMap::new(),
                subscriptions: HashMap::new(),
                subscription_gate: Arc::new(tokio::sync::Mutex::new(())),
            });
        if binding.name != config.name {
            return Err(ProtocolError::invalid_params(
                "MCP server id already declared for a different server",
            ));
        }
        let id = self.inner.next.fetch_add(1, Ordering::Relaxed);
        let cancel = CancellationToken::new();
        let (tx, _) = broadcast::channel(128);
        binding.consumers.insert(
            id,
            Consumer {
                owner: owner.clone(),
                cancel: cancel.clone(),
                tx: tx.clone(),
            },
        );
        Ok(TunnelLease {
            transport: Arc::new(AcpMcpTransport {
                registry: Arc::downgrade(&self.inner),
                server,
                consumer: id,
                owner: Mutex::new(owner),
                cancel,
                notifications: tx,
            }),
        })
    }
    /// Notifications never produce a JSON-RPC reply. Only active request/subscription ids route.
    pub fn receive_notification(&self, connection: ConnectionId, value: Value) -> AcpResult<()> {
        if connection != self.inner.connection {
            return Err(missing("MCP connection mismatch"));
        }
        let server = value
            .get("serverId")
            .and_then(Value::as_str)
            .ok_or_else(|| ProtocolError::invalid_params("missing MCP serverId"))?;
        let id = value
            .get("requestId")
            .and_then(Value::as_str)
            .ok_or_else(|| ProtocolError::invalid_params("missing MCP requestId"))?;
        let method = value
            .get("method")
            .and_then(Value::as_str)
            .ok_or_else(|| ProtocolError::invalid_params("missing MCP method"))?;
        let state = self.inner.state.lock().expect("MCP registry");
        let b = state
            .bindings
            .get(server)
            .ok_or_else(|| missing("unknown MCP server"))?;
        let notification = McpNotification {
            method: method.into(),
            params: value.get("params").filter(|v| !v.is_null()).cloned(),
        };
        // URI-level subscriptions have provider scope. Their canonical request id
        // remains valid when its original consumer closes or reconnects.
        let subscription = b.subscriptions.iter().find(|(_, sub)| sub.request_id == id);
        if method == "notifications/resources/updated" {
            let Some((uri, sub)) = subscription else {
                return Err(missing(
                    "MCP resource update requires an active subscription",
                ));
            };
            if value.pointer("/params/uri").and_then(Value::as_str) != Some(uri.as_str())
                || sub.consumers.is_empty()
            {
                return Err(missing("MCP subscription URI mismatch"));
            }
            for consumer in &sub.consumers {
                if let Some(consumer) = b.consumers.get(consumer) {
                    let _ = consumer.tx.send(notification.clone());
                }
            }
            return Ok(());
        }
        if let Some((_, sub)) = subscription {
            if sub.consumers.is_empty() {
                return Err(missing("expired MCP subscription"));
            }
            for consumer in &sub.consumers {
                if let Some(consumer) = b.consumers.get(consumer) {
                    let _ = consumer.tx.send(notification.clone());
                }
            }
            return Ok(());
        }
        let request = b
            .requests
            .get(id)
            .ok_or_else(|| missing("unknown or expired MCP request"))?;
        let consumer = b
            .consumers
            .get(&request.consumer)
            .ok_or_else(|| missing("closed MCP consumer"))?;
        // No listeners during a reconnect is legitimate; there is no unbounded backlog.
        let _ = consumer.tx.send(notification);
        Ok(())
    }
    pub fn consumer_count(&self, server: &str) -> usize {
        self.inner
            .state
            .lock()
            .expect("MCP registry")
            .bindings
            .get(server)
            .map_or(0, |b| b.consumers.len())
    }
    pub fn active_inner_requests(&self) -> usize {
        self.inner
            .state
            .lock()
            .expect("MCP registry")
            .bindings
            .values()
            .map(|b| {
                b.requests.len()
                    + b.subscriptions
                        .values()
                        .filter(|sub| !sub.consumers.is_empty())
                        .count()
            })
            .sum()
    }
    pub fn close_owner(&self, owner: &ResourceOwner) {
        let ids: Vec<_> = {
            let state = self.inner.state.lock().expect("MCP registry");
            state
                .bindings
                .iter()
                .flat_map(|(s, b)| {
                    b.consumers
                        .iter()
                        .filter(|(_, c)| {
                            c.owner.connection == owner.connection
                                && c.owner.execution.session_id == owner.execution.session_id
                        })
                        .map(|(id, _)| (s.clone(), *id))
                })
                .collect()
        };
        for (server, id) in ids {
            release(&self.inner, &server, id);
        }
    }
    pub fn close(&self) {
        let ids: Vec<_> = {
            let mut state = self.inner.state.lock().expect("MCP registry");
            state.closed = true;
            state
                .bindings
                .iter()
                .flat_map(|(s, b)| b.consumers.keys().map(|id| (s.clone(), *id)))
                .collect()
        };
        for (server, id) in ids {
            release(&self.inner, &server, id);
        }
    }
}
fn missing(message: &str) -> ProtocolError {
    ProtocolError::new(ProtocolError::RESOURCE_NOT_FOUND, message)
}
fn rpc(error: ProtocolError) -> McpRpcError {
    McpRpcError::new(error.code.into(), error.message, error.data)
}

pub struct TunnelLease {
    transport: Arc<AcpMcpTransport>,
}
impl TunnelLease {
    pub fn transport(&self) -> Arc<AcpMcpTransport> {
        self.transport.clone()
    }
    /// The session's durable id is known only after factory startup.
    pub fn rebind_owner(&self, owner: ResourceOwner) -> AcpResult<()> {
        let inner = self
            .transport
            .registry
            .upgrade()
            .ok_or_else(|| missing("MCP connection closed"))?;
        if owner.connection != inner.connection {
            return Err(missing("MCP connection mismatch"));
        }
        let mut state = inner.state.lock().expect("MCP registry");
        let consumer = state
            .bindings
            .get_mut(&self.transport.server)
            .and_then(|binding| binding.consumers.get_mut(&self.transport.consumer))
            .ok_or_else(|| missing("MCP consumer closed"))?;
        consumer.owner = owner.clone();
        *self.transport.owner.lock().expect("MCP owner") = owner;
        Ok(())
    }
    pub fn close(&self) {
        if let Some(inner) = self.transport.registry.upgrade() {
            release(&inner, &self.transport.server, self.transport.consumer);
        }
    }
}
impl Drop for TunnelLease {
    fn drop(&mut self) {
        self.close();
    }
}
#[async_trait]
impl crate::OwnedResource for TunnelLease {
    async fn cleanup(&mut self) -> Result<(), crate::ResourceCleanupError> {
        let Some(inner) = self.transport.registry.upgrade() else {
            return Ok(());
        };
        let subscriptions = detach(&inner, &self.transport.server, self.transport.consumer);
        unsubscribe(inner, self.transport.server.clone(), subscriptions).await
    }
}
fn detach(inner: &Inner, server: &str, id: u64) -> Vec<(String, ResourceOwner)> {
    let mut state = inner.state.lock().expect("MCP registry");
    let Some(binding) = state.bindings.get_mut(server) else {
        return Vec::new();
    };
    if let Some(consumer) = binding.consumers.remove(&id) {
        consumer.cancel.cancel();
        let ids: Vec<_> = binding
            .requests
            .iter()
            .filter(|(_, r)| r.consumer == id)
            .map(|(id, _)| id.clone())
            .collect();
        for request in ids {
            binding.requests.remove(&request);
            let _=inner.peer.notify(json!({"serverId":server,"requestId":request,"method":"notifications/cancelled","params":{"requestId":request}}));
        }
        for sub in binding.subscriptions.values_mut() {
            if sub.consumers.remove(&id) && sub.consumers.is_empty() {
                sub.cleanup_consumer = id;
                sub.cleanup_owner = consumer.owner.clone();
            }
        }
    }
    // Keep failed cleanup records, including owner and canonical id, for diagnosis
    // and a subsequent cleanup attempt. Only confirmed unsubscriptions erase them.
    binding
        .subscriptions
        .iter()
        .filter(|(_, sub)| sub.consumers.is_empty() && sub.cleanup_consumer == id)
        .map(|(uri, sub)| (uri.clone(), sub.cleanup_owner.clone()))
        .collect()
}
async fn unsubscribe(
    inner: Arc<Inner>,
    server: String,
    subscriptions: Vec<(String, ResourceOwner)>,
) -> Result<(), crate::ResourceCleanupError> {
    let gate = {
        let state = inner.state.lock().expect("MCP registry");
        state
            .bindings
            .get(&server)
            .map(|b| b.subscription_gate.clone())
    };
    let Some(gate) = gate else {
        return Ok(());
    };
    let _guard = gate.lock().await;
    // Attempt every URI concurrently, so one timeout cannot prevent later work
    // from starting within the resource registry's cleanup deadline.
    let results=futures::future::join_all(subscriptions.into_iter().map(|(uri,owner)| {
        let inner=inner.clone();let server=server.clone();
        async move {
            let pending={let state=inner.state.lock().expect("MCP registry");state.bindings.get(&server).and_then(|b|b.subscriptions.get(&uri)).is_some_and(|s|s.consumers.is_empty())};
            if !pending {return None;}
            let id=format!("acp-mcp-{}",inner.next.fetch_add(1,Ordering::Relaxed));
            let cancel=CancellationToken::new();
            let result=tokio::time::timeout(std::time::Duration::from_secs(5),inner.peer.request(
                json!({"serverId":server,"requestId":id,"method":"resources/unsubscribe","params":{"uri":uri}}),owner,cancel.clone())).await;
            cancel.cancel();
            if matches!(result,Ok(Ok(ref outcome)) if outcome.get("error").is_none() && outcome.get("result").is_some()) {
                if let Some(binding)=inner.state.lock().expect("MCP registry").bindings.get_mut(&server) {binding.subscriptions.remove(&uri);}
                None
            } else {Some(uri)}
        }
    })).await;
    let failed: Vec<_> = results.into_iter().flatten().collect();
    if failed.is_empty() {
        Ok(())
    } else {
        Err(crate::ResourceCleanupError::unconfirmed(format!(
            "MCP unsubscribe unconfirmed for: {}",
            failed.join(", ")
        )))
    }
}

fn release(inner: &Arc<Inner>, server: &str, id: u64) {
    let subscriptions = detach(inner, server, id);
    if subscriptions.is_empty() {
        return;
    }
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        runtime.spawn(unsubscribe(
            inner.clone(),
            server.to_string(),
            subscriptions,
        ));
    }
}

pub struct AcpMcpTransport {
    registry: Weak<Inner>,
    server: String,
    consumer: u64,
    owner: Mutex<ResourceOwner>,
    cancel: CancellationToken,
    notifications: broadcast::Sender<McpNotification>,
}
// A guard also removes entries when the caller drops its future, without a response.
struct InFlight {
    inner: Arc<Inner>,
    server: String,
    id: String,
    finished: bool,
    cancel: CancellationToken,
}
impl Drop for InFlight {
    fn drop(&mut self) {
        self.cancel.cancel();
        if !self.finished {
            let removed = self
                .inner
                .state
                .lock()
                .expect("MCP registry")
                .bindings
                .get_mut(&self.server)
                .and_then(|b| b.requests.remove(&self.id))
                .is_some();
            if removed {
                let _=self.inner.peer.notify(json!({"serverId":self.server,"requestId":self.id,"method":"notifications/cancelled","params":{"requestId":self.id}}));
            }
        }
    }
}
#[async_trait]
impl McpMessageTransport for AcpMcpTransport {
    async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        cancel: CancellationToken,
    ) -> Result<Value, McpRpcError> {
        let inner = self.registry.upgrade().ok_or_else(McpRpcError::cancelled)?;
        if self.cancel.is_cancelled() || cancel.is_cancelled() {
            return Err(McpRpcError::cancelled());
        }
        if params
            .as_ref()
            .is_some_and(|p| !p.is_object() && !p.is_null())
        {
            return Err(McpRpcError::new(
                -32602,
                "MCP params must be an object",
                None,
            ));
        }
        let id = format!("acp-mcp-{}", inner.next.fetch_add(1, Ordering::Relaxed));
        let subscription_uri =
            if method == "resources/subscribe" || method == "resources/unsubscribe" {
                Some(
                    params
                        .as_ref()
                        .and_then(|p| p.get("uri"))
                        .and_then(Value::as_str)
                        .filter(|uri| !uri.is_empty())
                        .ok_or_else(|| {
                            McpRpcError::new(-32602, "resource subscription URI is required", None)
                        })?
                        .to_owned(),
                )
            } else {
                None
            };
        let gate = if subscription_uri.is_some() {
            let gate = {
                let state = inner.state.lock().expect("MCP registry");
                state
                    .bindings
                    .get(&self.server)
                    .map(|b| b.subscription_gate.clone())
                    .ok_or_else(|| rpc(missing("unknown MCP server")))?
            };
            Some(tokio::select! {
                biased;
                _=self.cancel.cancelled()=>return Err(McpRpcError::cancelled()),
                _=cancel.cancelled()=>return Err(McpRpcError::cancelled()),
                guard=gate.lock_owned()=>guard,
            })
        } else {
            None
        };
        // Hold the URI mutation gate until its network outcome is committed.
        let _subscription_guard = gate;
        {
            let mut state = inner.state.lock().expect("MCP registry");
            let b = state
                .bindings
                .get_mut(&self.server)
                .ok_or_else(|| rpc(missing("unknown MCP server")))?;
            if !b.consumers.contains_key(&self.consumer) {
                return Err(McpRpcError::cancelled());
            }
            if let Some(uri) = subscription_uri.as_deref() {
                if method == "resources/subscribe" {
                    if let Some(sub) = b.subscriptions.get_mut(uri) {
                        if !sub.consumers.is_empty() {
                            sub.consumers.insert(self.consumer);
                            return Ok(sub.result.clone());
                        }
                        // A detached/failed cleanup is not evidence that the
                        // provider still has an active subscription.
                    }
                } else {
                    match b.subscriptions.get_mut(uri) {
                        Some(sub)
                            if sub.consumers.contains(&self.consumer)
                                && sub.consumers.len() > 1 =>
                        {
                            sub.consumers.remove(&self.consumer);
                            return Ok(json!({}));
                        }
                        Some(sub) if sub.consumers.contains(&self.consumer) => {}
                        _ => return Ok(json!({})),
                    }
                }
            }
            b.requests.insert(
                id.clone(),
                Request {
                    consumer: self.consumer,
                },
            );
        }
        let request_cancel = cancel.child_token();
        let mut flight = InFlight {
            inner: inner.clone(),
            server: self.server.clone(),
            id: id.clone(),
            finished: false,
            cancel: request_cancel.clone(),
        };
        let mut message = json!({"serverId":self.server,"requestId":id,"method":method});
        if let Some(p) = params.clone() {
            message["params"] = p;
        }
        let owner = self.owner.lock().expect("MCP owner").clone();
        let result = tokio::select! {
            biased;
            _=self.cancel.cancelled()=>Err(McpRpcError::cancelled()),
            _=cancel.cancelled()=>Err(McpRpcError::cancelled()),
            value=inner.peer.request(message,owner,request_cancel.clone())=>value.map_err(rpc),
        };
        request_cancel.cancel();
        let result = result.and_then(|value| {
            if let Some(error) = value.get("error") {
                return Err(McpRpcError::new(
                    error.get("code").and_then(Value::as_i64).unwrap_or(-32603),
                    error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("invalid MCP error"),
                    error.get("data").cloned(),
                ));
            }
            value
                .get("result")
                .cloned()
                .ok_or_else(|| McpRpcError::new(-32603, "MCP response missing inner outcome", None))
        });
        if self.cancel.is_cancelled() || cancel.is_cancelled() {
            return Err(McpRpcError::cancelled());
        }
        {
            let mut state = inner.state.lock().expect("MCP registry");
            if let Some(b) = state.bindings.get_mut(&self.server) {
                b.requests.remove(&id);
                if let (Ok(value), Some(uri)) = (&result, subscription_uri) {
                    if method == "resources/subscribe" {
                        b.subscriptions.insert(
                            uri,
                            Subscription {
                                request_id: id.clone(),
                                consumers: HashSet::from([self.consumer]),
                                result: value.clone(),
                                cleanup_consumer: self.consumer,
                                cleanup_owner: self.owner.lock().expect("MCP owner").clone(),
                            },
                        );
                    } else if method == "resources/unsubscribe" {
                        b.subscriptions.remove(&uri);
                    }
                }
            }
        }
        flight.finished = true;
        result
    }
    async fn notify(&self, method: &str, params: Option<Value>) -> Result<(), McpRpcError> {
        if self.cancel.is_cancelled() {
            return Err(McpRpcError::cancelled());
        }
        let inner = self.registry.upgrade().ok_or_else(McpRpcError::cancelled)?;
        // ACP requires a request id even for inner notifications; allocate an identity,
        // but do not register a waiter or emit an outer request/response.
        let id = format!("acp-mcp-{}", inner.next.fetch_add(1, Ordering::Relaxed));
        let mut value = json!({"serverId":self.server,"requestId":id,"method":method});
        if let Some(params) = params {
            value["params"] = params;
        }
        inner.peer.notify(value).map_err(rpc)
    }
    fn notification_eof_is_terminal(&self) -> bool {
        true
    }
    fn reverse_consumers(&self) -> usize {
        self.registry
            .upgrade()
            .and_then(|inner| {
                inner.state.lock().ok().and_then(|state| {
                    state
                        .bindings
                        .get(&self.server)
                        .map(|binding| binding.consumers.len())
                })
            })
            .unwrap_or(0)
    }

    fn notification_stream(&self) -> McpNotificationStream {
        let rx = self.notifications.subscribe();
        let cancel = self.cancel.clone();
        Box::pin(stream::unfold(
            (rx, cancel),
            |(mut rx, cancel)| async move {
                tokio::select! {
                    biased;
                    _=cancel.cancelled()=>None,
                    notification=rx.recv()=>match notification {
                        Ok(notification)=>Some((notification,(rx,cancel))),
                        // EOF is terminal for the injected adapter. Overflow
                        // closes that actual rmcp service; explicit runtime
                        // reconnect obtains a fresh receiver and catalog.
                        Err(_)=>None,
                    }
                }
            },
        ))
    }
}
