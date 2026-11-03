//! Private real duplex/SDK fixtures. No manual Observed/PASS or synthetic replies.
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use acp::{ProtocolFlavor, ServerLimits, SessionStorageLayout, ShellSessionFactory};
use protocol::{ConversationItem, ConversationResponse, StopReason};
use sampler::{EndpointUpdate, SamplingEvent, ScriptedProbe, ScriptedResponse};
use serde_json::{json, Value};
use tokio::sync::Notify;

use crate::common::runtime::AcpTestRig;
use crate::method_executor::{await_response_written, Direction, RpcId, RpcLedger};

const WAIT: Duration = Duration::from_secs(10);

struct Scene {
    rig: AcpTestRig,
    flavor: ProtocolFlavor,
    probes: Arc<Mutex<Vec<ScriptedProbe>>>,
    ledger: RpcLedger,
    received: usize,
    sequence: usize,
    sent: Vec<Value>,
    written: Vec<Value>,
}

impl Scene {
    async fn start(flavor: ProtocolFlavor, script: Vec<ScriptedResponse>) -> Self {
        let home = tempfile::tempdir().unwrap();
        let pending = Arc::new(Mutex::new(Some(script)));
        let probes = Arc::new(Mutex::new(Vec::new()));
        let observed = probes.clone();
        let factory = ShellSessionFactory::new(SessionStorageLayout {
            root: home.path().into(),
        })
        .with_route(route())
        .with_sampler_factory(move || {
            let (sampler, probe) = sampler::scripted_handle(
                pending.lock().unwrap().take().expect("one actual session"),
            );
            observed.lock().unwrap().push(probe);
            sampler
        });
        let rig = AcpTestRig::start_with_factory(
            flavor,
            ServerLimits::default(),
            Arc::new(factory),
            home,
        )
        .await;
        let mut scene = Self {
            rig,
            flavor,
            probes,
            ledger: RpcLedger::default(),
            received: 0,
            sequence: 0,
            sent: Vec::new(),
            written: Vec::new(),
        };
        let params = match flavor {
            ProtocolFlavor::V1 => {
                json!({"protocolVersion":1,"clientInfo":{"name":"prompt-cancel-evidence","version":"1"},"clientCapabilities":{}})
            }
            ProtocolFlavor::V2 => {
                json!({"protocolVersion":2,"info":{"name":"prompt-cancel-evidence","version":"1"},"capabilities":{}})
            }
        };
        let initialized = scene.call("initialize", params).await;
        assert_eq!(initialized["result"]["protocolVersion"], flavor.version());
        scene
    }
    fn ingest(&mut self) {
        let trace = self.rig.trace();
        for frame in &trace.frames[self.received..] {
            self.ledger.observe(Direction::AgentToClient, frame.clone());
        }
        self.received = trace.frames.len();
    }
    async fn send(&mut self, frame: Value) {
        self.rig.send_value(frame.clone()).await;
        self.ledger.observe(Direction::ClientToAgent, frame.clone());
        self.sent.push(frame);
    }
    async fn begin(&mut self, id: &RpcId, method: &str, params: Value) {
        self.send(json!({"jsonrpc":"2.0","id":id.value(),"method":method,"params":params}))
            .await;
    }
    async fn notify(&mut self, method: &str, params: Value) {
        self.send(json!({"jsonrpc":"2.0","method":method,"params":params}))
            .await;
    }
    async fn response(&mut self, id: &RpcId) -> Value {
        let result = tokio::time::timeout(WAIT, async {
            loop {
                if let Some(response) = frames(&self.rig.trace().frames).into_iter().find(|frame| {
                    frame.get("id") == Some(&id.value())
                        && (frame.get("result").is_some() || frame.get("error").is_some())
                }) {
                    break response.clone();
                }
                self.rig.collect().await;
                self.ingest();
                assert!(!self.rig.trace().closed, "EOF waiting for typed {id:?}");
            }
        })
        .await;
        assert!(
            result.is_ok(),
            "typed response timeout id={id:?} trace={}",
            json!(self.rig.trace().frames)
        );
        let response = result.unwrap();
        self.ingest();
        await_response_written(&self.rig.gateway(), id)
            .await
            .unwrap_or_else(|error| {
                panic!("actual SDK Written id={id:?} response={response} error={error:?}")
            });
        let typed: agent_client_protocol_schema::v1::RequestId =
            serde_json::from_value(id.value()).unwrap();
        let key = agent_client_protocol::response_admit_key(&typed);
        let control = self.rig.gateway().control();
        let ticket = control
            .admitted_response(&key)
            .expect("same real typed ticket");
        let flush = control.ticket_flush(ticket).expect("same physical flush");
        self.written
            .push(json!({"id":id.value(),"sdkKey":key,"ticket":ticket.id,"flush":flush}));
        response
    }
    async fn call(&mut self, method: &str, params: Value) -> Value {
        self.sequence += 1;
        let id = RpcId::String(format!("prompt-cancel-{}", self.sequence));
        self.begin(&id, method, params).await;
        self.response(&id).await
    }
    async fn input_barrier(&mut self) {
        // This locked SDK awaits dispatch_dispatch before reading the next frame
        // (incoming_actor.rs). A real following reply therefore confirms that
        // the preceding notification handler returned, not batch method order.
        let reply = self.call("session/list", json!({})).await;
        assert!(reply["result"]["sessions"].is_array(), "{reply}");
    }
    async fn open(&mut self) -> String {
        let reply = self
            .call("session/new", json!({"cwd":self.rig.cwd(),"mcpServers":[]}))
            .await;
        reply["result"]["sessionId"]
            .as_str()
            .expect("actual session")
            .into()
    }
    fn probe(&self) -> ScriptedProbe {
        let probes = self.probes.lock().unwrap();
        assert_eq!(probes.len(), 1);
        probes[0].clone()
    }
    fn path(&self, session: &str) -> PathBuf {
        self.rig
            .gateway()
            .lifecycle()
            .session(session)
            .unwrap()
            .handle()
            .session_path()
    }
    async fn users(&self, session: &str, text: &str) -> usize {
        let cell = self.rig.gateway().lifecycle().session(session).unwrap();
        cell.handle()
            .items()
            .await
            .unwrap()
            .iter()
            .filter(|row| matches!(row, ConversationItem::User(user) if user.content == text))
            .count()
    }
    async fn user_message_id(&self, session: &str, text: &str) -> String {
        let cell = self.rig.gateway().lifecycle().session(session).unwrap();
        let history = cell.handle().items().await.unwrap();
        let user = history
            .iter()
            .find_map(|row| match row {
                ConversationItem::User(user) if user.content == text => Some(user),
                _ => None,
            })
            .expect("actual inserted user");
        user.client_message
            .as_ref()
            .expect("durable client identity")
            .message_id
            .clone()
    }
    async fn idle(&mut self, session: &str, start: usize, reason: &str) -> Value {
        let found = tokio::time::timeout(WAIT, async {
            loop {
                if let Some(frame) =
                    frames(&self.rig.trace().frames[start..])
                        .into_iter()
                        .find(|frame| {
                            frame["method"] == "session/update"
                                && frame["params"]["sessionId"] == session
                                && frame["params"]["update"]["sessionUpdate"] == "state_update"
                                && frame["params"]["update"]["state"] == "idle"
                        })
                {
                    break frame.clone();
                }
                self.rig.collect().await;
                self.ingest();
                assert!(!self.rig.trace().closed, "EOF before idle");
            }
        })
        .await
        .expect("actual idle notification");
        assert_eq!(found["params"]["update"]["stopReason"], reason, "{found}");
        // The complete specific idle frame was read from the actual client
        // stream. notification_ticket() is only the global latest ticket; it
        // cannot attribute a flush to this frame. Exact idle flush remains OPEN.
        found
    }
    async fn owners_idle(&self, session: &str) {
        let probe = self.probe();
        tokio::time::timeout(WAIT, probe.wait_until_idle())
            .await
            .expect("actual sampler owner retired");
        tokio::time::timeout(WAIT, async {
            loop {
                let gateway = self.rig.gateway();
                let cell = gateway.lifecycle().session(session).unwrap();
                // pending_prompt_leases is derived from running_turn, not an independent join.
                if cell.handle().running_turn().is_none() && gateway.pending_prompt_leases() == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("foreground owner retired after observed terminal frame");
        assert_eq!(self.rig.gateway().pending_reverse_requests(), 0);
    }
    async fn successful_followup(&mut self, session: &str) {
        let start = self.rig.trace().frames.len();
        let result = self
            .call("session/prompt", prompt(session, "NEXT_REAL_TURN"))
            .await;
        assert!(result.get("error").is_none(), "{result}");
        if self.flavor == ProtocolFlavor::V1 {
            assert_eq!(result["result"]["stopReason"], "end_turn");
        } else {
            assert!(result["result"]["messageId"]
                .as_str()
                .is_some_and(|id| !id.is_empty()));
            self.idle(session, start, "end_turn").await;
        }
        self.owners_idle(session).await;
        assert_eq!(self.users(session, "NEXT_REAL_TURN").await, 1);
    }
    async fn finish(mut self, session: &str, persisted: &[(&str, usize)]) {
        let path = self.path(session);
        let closed = self
            .call("session/close", json!({"sessionId":session}))
            .await;
        assert!(closed.get("result").is_some(), "{closed}");
        assert_eq!(self.rig.session_count(), 0);
        let jsonl = std::fs::read_to_string(path).unwrap();
        let rows = jsonl
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        for (body, count) in persisted {
            assert_eq!(
                rows.iter()
                    .filter(|row| row["type"] == "user" && row["content"] == *body)
                    .count(),
                *count,
                "actual closed JSONL user body={body}"
            );
        }
        self.rig.close_client().await;
        tokio::time::timeout(WAIT, async {
            while !self.rig.trace().closed {
                self.rig.collect().await;
                self.ingest();
            }
        })
        .await
        .expect("actual peer EOF");
        self.ingest();
        let control = self.rig.gateway().control();
        let termination = tokio::time::timeout(WAIT, control.wait_termination())
            .await
            .expect("actual SDK termination");
        assert_eq!(
            termination,
            agent_client_protocol::TransportTermination::Closed
        );
        self.ledger.validate().unwrap();
        println!(
            "UNREGISTERED_PROMPT_CANCEL_EVIDENCE={}",
            json!({
                "version":self.flavor.version(),"connection":format!("{:?}",self.rig.gateway().connection_id()),
                "clientToAgent":self.sent,"agentToClient":self.rig.trace().frames,"responseWritten":self.written,
                "closedJsonlUsers":persisted,"samplerSubmits":self.probe().submits.load(Ordering::SeqCst),
                "pendingPromptLeases":self.rig.gateway().pending_prompt_leases(),
                "pendingReverseRequests":self.rig.gateway().pending_reverse_requests(),
                "matrixComplete":false
            })
        );
    }
}

fn frames(input: &[Value]) -> Vec<&Value> {
    let mut result = Vec::new();
    for frame in input {
        if let Some(batch) = frame.as_array() {
            result.extend(frames(batch));
        } else {
            result.push(frame);
        }
    }
    result
}
fn prompt(session: &str, body: &str) -> Value {
    json!({"sessionId":session,"prompt":[{"type":"text","text":body}]})
}
fn done(text: &str) -> ScriptedResponse {
    ScriptedResponse::Events(completed(text))
}
fn completed(text: &str) -> Vec<SamplingEvent> {
    let mut response = ConversationResponse::assistant(text, vec![]);
    response.stop_reason = Some(StopReason::Stop);
    vec![
        SamplingEvent::TextDelta {
            request_id: String::new(),
            text: text.into(),
        },
        SamplingEvent::Completed {
            request_id: String::new(),
            response,
        },
    ]
}
fn gated() -> (ScriptedResponse, Arc<Notify>, Arc<Notify>) {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    (
        ScriptedResponse::Gated {
            started: started.clone(),
            release: release.clone(),
            events: completed("GATED_REAL_REPLY"),
        },
        started,
        release,
    )
}
async fn entered(started: &Notify) {
    tokio::time::timeout(WAIT, started.notified())
        .await
        .expect("actual scripted sampler accepted turn");
}

pub async fn accepted_turn_cancel(flavor: ProtocolFlavor) {
    let (blocked, started, release) = gated();
    let mut scene = Scene::start(flavor, vec![blocked, done("NEXT_REAL_REPLY")]).await;
    let session = scene.open().await;
    let id = if flavor == ProtocolFlavor::V1 {
        RpcId::Null
    } else {
        RpcId::Number(-7)
    };
    let start = scene.rig.trace().frames.len();
    scene
        .begin(
            &id,
            "session/prompt",
            prompt(&session, "ACCEPTED_CANCEL_INPUT"),
        )
        .await;
    entered(&started).await;
    assert!(scene
        .rig
        .gateway()
        .lifecycle()
        .session(&session)
        .unwrap()
        .handle()
        .running_turn()
        .is_some());
    assert_eq!(scene.probe().active_requests.load(Ordering::SeqCst), 1);
    assert_eq!(scene.users(&session, "ACCEPTED_CANCEL_INPUT").await, 1);
    let receipt = if flavor == ProtocolFlavor::V2 {
        let receipt = scene.response(&id).await;
        assert!(
            receipt["result"]["messageId"]
                .as_str()
                .is_some_and(|id| !id.is_empty()),
            "{receipt}"
        );
        assert_eq!(
            receipt["result"]["messageId"],
            scene
                .user_message_id(&session, "ACCEPTED_CANCEL_INPUT")
                .await
        );
        Some(receipt)
    } else {
        None
    };
    scene
        .notify("session/cancel", json!({"sessionId":session}))
        .await;
    if flavor == ProtocolFlavor::V1 {
        let terminal = scene.response(&id).await;
        assert_eq!(terminal["result"]["stopReason"], "cancelled", "{terminal}");
    } else {
        scene.idle(&session, start, "cancelled").await;
        assert_eq!(
            scene.response(&id).await,
            receipt.unwrap(),
            "turn cancel cannot replace insertion receipt"
        );
    }
    scene.owners_idle(&session).await;
    release.notify_one();
    // Idle cancel cannot create a new turn or poison a later accepted generation.
    let cancels = scene.rig.cancel_count();
    scene
        .notify("session/cancel", json!({"sessionId":session}))
        .await;
    scene.input_barrier().await;
    assert_eq!(scene.rig.cancel_count(), cancels + 1);
    assert_eq!(scene.rig.gateway().pending_prompt_leases(), 0);
    scene.successful_followup(&session).await;
    assert_eq!(scene.probe().submits.load(Ordering::SeqCst), 2);
    scene
        .finish(
            &session,
            &[("ACCEPTED_CANCEL_INPUT", 1), ("NEXT_REAL_TURN", 1)],
        )
        .await;
}

pub async fn before_insert() {
    let mut scene = Scene::start(ProtocolFlavor::V2, vec![done("NEXT_REAL_REPLY")]).await;
    let session = scene.open().await;
    let id = RpcId::Number(i64::MIN);
    // Existing SDK batch cancellation seam; no claim of arbitrary batch method order.
    scene.send(json!([
        {"jsonrpc":"2.0","id":id.value(),"method":"session/prompt","params":prompt(&session,"MUST_NOT_BE_INSERTED")},
        {"jsonrpc":"2.0","method":"$/cancel_request","params":{"requestId":id.value()}}
    ])).await;
    let rejected = scene.response(&id).await;
    assert_eq!(rejected["error"]["code"], -32800, "{rejected}");
    assert_eq!(scene.users(&session, "MUST_NOT_BE_INSERTED").await, 0);
    assert_eq!(scene.probe().submits.load(Ordering::SeqCst), 0);
    scene.owners_idle(&session).await;
    scene.successful_followup(&session).await;
    scene
        .finish(
            &session,
            &[("MUST_NOT_BE_INSERTED", 0), ("NEXT_REAL_TURN", 1)],
        )
        .await;
}

struct ReleasePrefix(chat::client_insert_fault::PrefixPause);
impl Drop for ReleasePrefix {
    fn drop(&mut self) {
        self.0.release();
    }
}

pub async fn after_commit() {
    let (blocked, started, release) = gated();
    let mut scene = Scene::start(ProtocolFlavor::V2, vec![blocked, done("NEXT_REAL_REPLY")]).await;
    let session = scene.open().await;
    let pause = ReleasePrefix(chat::client_insert_fault::arm_prefix_pause(
        &scene.path(&session),
    ));
    let id = RpcId::Number(i64::MAX);
    let start = scene.rig.trace().frames.len();
    scene
        .begin(
            &id,
            "session/prompt",
            prompt(&session, "COMMITTED_RPC_CANCEL"),
        )
        .await;
    tokio::time::timeout(WAIT, pause.0.wait_entered())
        .await
        .expect("real persisted prefix before response");
    scene
        .notify("$/cancel_request", json!({"requestId":id.value()}))
        .await;
    scene.input_barrier().await;
    pause.0.release();
    let receipt = scene.response(&id).await;
    assert!(
        receipt["result"]["messageId"]
            .as_str()
            .is_some_and(|id| !id.is_empty()),
        "{receipt}"
    );
    entered(&started).await;
    assert_eq!(scene.probe().active_requests.load(Ordering::SeqCst), 1);
    assert_eq!(scene.users(&session, "COMMITTED_RPC_CANCEL").await, 1);
    assert_eq!(
        receipt["result"]["messageId"],
        scene
            .user_message_id(&session, "COMMITTED_RPC_CANCEL")
            .await
    );
    scene
        .notify("session/cancel", json!({"sessionId":session}))
        .await;
    scene.idle(&session, start, "cancelled").await;
    scene.owners_idle(&session).await;
    release.notify_one();
    scene.successful_followup(&session).await;
    scene
        .finish(
            &session,
            &[("COMMITTED_RPC_CANCEL", 1), ("NEXT_REAL_TURN", 1)],
        )
        .await;
}

pub async fn v1_rpc_cancel() {
    let (blocked, started, release) = gated();
    let mut scene = Scene::start(ProtocolFlavor::V1, vec![blocked, done("NEXT_REAL_REPLY")]).await;
    let session = scene.open().await;
    let id = RpcId::Number(-8);
    scene
        .begin(
            &id,
            "session/prompt",
            prompt(&session, "V1_RPC_CANCEL_PROBE"),
        )
        .await;
    entered(&started).await;
    scene
        .notify("$/cancel_request", json!({"requestId":id.value()}))
        .await;
    scene.input_barrier().await;
    release.notify_one();
    let reply = scene.response(&id).await;
    // Protocol CancelRequestNotification permits normal data OR RequestCancelled.
    // Completion is released after the real input barrier; normal data is still
    // explicitly legal. This does not prove forced turn cancellation.
    assert!(
        reply["error"]["code"] == -32800
            || (reply.get("error").is_none()
                && matches!(
                    reply["result"]["stopReason"].as_str(),
                    Some("end_turn" | "cancelled")
                )),
        "{reply}"
    );
    scene.owners_idle(&session).await;
    scene.successful_followup(&session).await;
    scene
        .finish(
            &session,
            &[("V1_RPC_CANCEL_PROBE", 1), ("NEXT_REAL_TURN", 1)],
        )
        .await;
}

fn route() -> shell::RouteSnapshot {
    shell::RouteSnapshot {
        route_name: "local".into(),
        model_id: "prompt-cancel-fixture".into(),
        endpoint: EndpointUpdate {
            base_url: "http://127.0.0.1:9/v1".into(),
            api_key: None,
            api_backend: protocol::ApiBackend::ChatCompletions,
            auth_scheme: protocol::AuthScheme::None,
            headers: vec![],
            query_params: vec![],
            model: "prompt-cancel-fixture".into(),
            context_window: 32_000,
            max_completion_tokens: 4_000,
            context_window_overridden: true,
            max_completion_tokens_overridden: true,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            include_stream_options: false,
            accepts_images: false,
        },
        reasoning: false,
        startup_thinking: None,
        thinking_map: Default::default(),
    }
}
