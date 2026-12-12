//! Real IO/actor fixtures for IDE semantics; no DOM or external IDE claim.
use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use acp::{ProtocolFlavor, ServerLimits, SessionStorageLayout, ShellSessionFactory};
use protocol::{ConversationItem, ConversationResponse, StopReason, ToolCall};
use sampler::{EndpointUpdate, SamplingEvent, ScriptedProbe, ScriptedResponse};
use serde_json::{json, Value};

use crate::common::runtime::AcpTestRig;
use crate::method_executor::{await_response_written, Direction, RpcId, RpcLedger};

pub struct CapturedTerminal {
    pub reply: Value,
    pub terminal: Value,
    pub reason: Value,
}

pub struct Scene {
    pub rig: AcpTestRig,
    pub flavor: ProtocolFlavor,
    probes: Arc<Mutex<Vec<ScriptedProbe>>>,
    ledger: RpcLedger,
    received: usize,
    sequence: usize,
    sent: Vec<Value>,
}
impl Scene {
    pub async fn start(
        flavor: ProtocolFlavor,
        scripts: Vec<Vec<ScriptedResponse>>,
        children: bool,
    ) -> Self {
        let home = tempfile::tempdir().unwrap();
        let queue = Arc::new(Mutex::new(VecDeque::from(scripts)));
        let probes = Arc::new(Mutex::new(Vec::new()));
        let observed = probes.clone();
        let mut factory = ShellSessionFactory::new(SessionStorageLayout {
            root: home.path().into(),
        })
        .with_route(route())
        .with_sampler_factory(move || {
            let script = queue.lock().unwrap().pop_front().unwrap_or_default();
            let (sampler, probe) = sampler::scripted_handle(script);
            observed.lock().unwrap().push(probe);
            sampler
        });
        if children {
            factory = factory.with_subagents();
        }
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
        };
        let caps = if children {
            json!({"subagents":{}})
        } else {
            json!({})
        };
        let init = if flavor == ProtocolFlavor::V1 {
            json!({"protocolVersion":1,"clientInfo":{"name":"ide-semantics","version":"1"},"clientCapabilities":caps})
        } else {
            json!({"protocolVersion":2,"info":{"name":"ide-semantics","version":"1"},"capabilities":caps})
        };
        let reply = scene.call("initialize", init).await;
        assert_eq!(reply["result"]["protocolVersion"], flavor.version());
        scene
    }
    pub fn submits(&self) -> u32 {
        self.probes
            .lock()
            .unwrap()
            .iter()
            .map(|probe| probe.submits.load(Ordering::SeqCst))
            .sum()
    }
    pub fn ingest(&mut self) {
        for frame in &self.rig.trace().frames[self.received..] {
            self.ledger.observe(Direction::AgentToClient, frame.clone());
        }
        self.received = self.rig.trace().frames.len();
    }
    pub async fn send(&mut self, frame: Value) {
        self.rig.send_value(frame.clone()).await;
        self.ledger.observe(Direction::ClientToAgent, frame.clone());
        self.sent.push(frame);
    }
    pub async fn begin(&mut self, method: &str, params: Value) -> String {
        self.sequence += 1;
        let id = format!("ide-v{}-{}", self.flavor.version(), self.sequence);
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await;
        id
    }
    pub async fn response(&mut self, id: &str) -> Value {
        let reply = self.rig.wait_id(id).await;
        self.ingest();
        assert_eq!(reply.get("id"), Some(&json!(id)), "{reply}");
        assert!(
            contains(&self.rig.trace().frames, &reply),
            "not a synthetic EOF response"
        );
        await_response_written(&self.rig.gateway(), &RpcId::String(id.to_owned()))
            .await
            .unwrap();
        reply
    }
    pub async fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.begin(method, params).await;
        self.response(&id).await
    }
    pub async fn open(&mut self) -> String {
        self.call("session/new", json!({"cwd":self.rig.cwd(),"mcpServers":[]}))
            .await["result"]["sessionId"]
            .as_str()
            .unwrap()
            .to_owned()
    }
    pub async fn until(&mut self, predicate: impl Fn(&[Value]) -> bool) {
        self.until_named("SDK condition", predicate).await;
    }
    pub async fn until_named(&mut self, label: &str, predicate: impl Fn(&[Value]) -> bool) {
        let result = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if predicate(&self.rig.trace().frames) {
                    break;
                }
                self.rig.collect().await;
                self.ingest();
                assert!(!self.rig.trace().closed, "EOF before {label}");
            }
        })
        .await;
        assert!(
            result.is_ok(),
            "actual SDK event timeout stage={label} flavor={:?} capabilities={} trace={}",
            self.flavor,
            self.rig.observed_capabilities(),
            json!(self.rig.trace().frames)
        );
    }
    pub async fn prompt(&mut self, session: &str, text: &str) -> (Value, usize) {
        let start = self.rig.trace().frames.len();
        let id = self.begin("session/prompt", prompt(session, text)).await;
        let reply = self.settle(&id, session, start).await;
        (reply, start)
    }
    pub async fn settle(&mut self, id: &str, session: &str, start: usize) -> Value {
        let captured = self.capture_terminal(id, session, start).await;
        assert_eq!(captured.reason, "end_turn", "{}", captured.terminal);
        captured.reply
    }
    pub async fn capture_terminal(
        &mut self,
        id: &str,
        session: &str,
        start: usize,
    ) -> CapturedTerminal {
        let reply = self.response(id).await;
        assert!(reply.get("error").is_none(), "{reply}");
        let terminal = if self.flavor == ProtocolFlavor::V1 {
            reply.clone()
        } else {
            let message = reply["result"]["messageId"]
                .as_str()
                .expect("actual insertion receipt")
                .to_owned();
            assert!(!message.is_empty());
            self.until(|frames| {
                let user = frames[start..].iter().position(|frame| {
                    frame["params"]["sessionId"] == session
                        && frame["params"]["update"]["sessionUpdate"] == "user_message"
                        && frame["params"]["update"]["messageId"] == message
                });
                user.is_some_and(|user| {
                    frames[start + user + 1..].iter().any(|frame| {
                        frame["params"]["sessionId"] == session
                            && frame["params"]["update"]["sessionUpdate"] == "state_update"
                            && frame["params"]["update"]["state"] == "idle"
                    })
                })
            })
            .await;
            let frames = &self.rig.trace().frames;
            let user = frames[start..]
                .iter()
                .position(|frame| {
                    frame["params"]["sessionId"] == session
                        && frame["params"]["update"]["sessionUpdate"] == "user_message"
                        && frame["params"]["update"]["messageId"] == message
                })
                .unwrap();
            let terminal = frames[start + user + 1..]
                .iter()
                .find(|frame| {
                    frame["params"]["sessionId"] == session
                        && frame["params"]["update"]["sessionUpdate"] == "state_update"
                        && frame["params"]["update"]["state"] == "idle"
                })
                .unwrap();
            terminal.clone()
        };
        // This is an actual notification ticket, never an invented flush flag.
        if let Some(ticket) = self.rig.gateway().control().notification_ticket() {
            self.rig.written(ticket).await.unwrap();
        }
        let reason = if self.flavor == ProtocolFlavor::V1 {
            terminal["result"]["stopReason"].clone()
        } else {
            terminal["params"]["update"]["stopReason"].clone()
        };
        CapturedTerminal {
            reply,
            terminal,
            reason,
        }
    }
    pub async fn users(&self, session: &str) -> Vec<protocol::UserItem> {
        let cell = self.rig.gateway().lifecycle().session(session).unwrap();
        let snapshot = cell.handle().items().await.unwrap();
        snapshot
            .iter()
            .filter_map(|item| match item {
                ConversationItem::User(user) => Some(user.clone()),
                _ => None,
            })
            .collect()
    }
    pub fn path(&self, session: &str) -> PathBuf {
        self.rig
            .gateway()
            .lifecycle()
            .session(session)
            .unwrap()
            .handle()
            .session_path()
    }
    pub async fn finish(mut self, session: &str) -> Vec<Value> {
        let closed = self
            .call("session/close", json!({"sessionId":session}))
            .await;
        assert!(closed.get("result").is_some(), "{closed}");
        self.rig.close_client().await;
        tokio::time::timeout(Duration::from_secs(10), async {
            while !self.rig.trace().closed {
                self.rig.collect().await;
                self.ingest();
            }
        })
        .await
        .expect("real transport EOF");
        self.ledger.validate().unwrap();
        assert!(
            self.sent.iter().all(|frame| {
                frame["method"] != "session/cancel" && frame["method"] != "$/cancel_request"
            }),
            "fixture must not turn permission rejection into protocol cancellation"
        );
        self.rig.trace().frames.clone()
    }
}

fn contains(frames: &[Value], expected: &Value) -> bool {
    frames.iter().any(|frame| {
        frame == expected
            || frame
                .as_array()
                .is_some_and(|batch| contains(batch, expected))
    })
}
pub fn prompt(session: &str, text: &str) -> Value {
    json!({"sessionId":session,"prompt":[{"type":"text","text":text}]})
}
pub fn text(update: &Value) -> String {
    let content = &update["content"];
    if let Some(text) = content.as_str().or_else(|| content["text"].as_str()) {
        return text.to_owned();
    }
    content
        .as_array()
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|block| block["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}
pub fn user_updates(frames: &[Value], session: &str, flavor: ProtocolFlavor) -> Vec<Value> {
    let kind = if flavor == ProtocolFlavor::V1 {
        "user_message_chunk"
    } else {
        "user_message"
    };
    frames
        .iter()
        .filter(|frame| {
            frame["method"] == "session/update"
                && frame["params"]["sessionId"] == session
                && frame["params"]["update"]["sessionUpdate"] == kind
        })
        .map(|frame| frame["params"]["update"].clone())
        .collect()
}
pub fn done(body: &str) -> ScriptedResponse {
    let mut response = ConversationResponse::assistant(body, vec![]);
    response.stop_reason = Some(StopReason::Stop);
    ScriptedResponse::Events(vec![
        SamplingEvent::TextDelta {
            request_id: String::new(),
            text: body.to_owned(),
        },
        SamplingEvent::Completed {
            request_id: String::new(),
            response,
        },
    ])
}
pub fn denied_batch(first: &str, second: &str) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(
            "",
            vec![
                ToolCall {
                    id: "ide-denied-call".into(),
                    name: "bash".into(),
                    arguments: json!({"command":format!("touch {first}")}).to_string(),
                },
                ToolCall {
                    id: "ide-skipped-call".into(),
                    name: "bash".into(),
                    arguments: json!({"command":format!("touch {second}")}).to_string(),
                },
            ],
        ),
    }])
}
fn route() -> shell::RouteSnapshot {
    shell::RouteSnapshot {
        route_name: "local".into(),
        model_id: "ide-fixture".into(),
        endpoint: EndpointUpdate {
            base_url: "http://127.0.0.1:9/v1".into(),
            api_key: None,
            api_backend: protocol::ApiBackend::ChatCompletions,
            auth_scheme: protocol::AuthScheme::None,
            headers: vec![],
            header_values: Default::default(),
            command_cwd: None,
            query_params: vec![],
            model: "ide-fixture".into(),
            context_window: 32_000,
            max_completion_tokens: 4_000,
            context_window_overridden: true,
            max_completion_tokens_overridden: true,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: false,
            accepts_images: false,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
        },
        reasoning: false,
        parallel_tool_calls: None,
        startup_thinking: None,
        thinking_map: Default::default(),
    }
}

/// Render exact assistant content with the locked protocol's semantics. V2
/// upserts replace complete content; only later chunks append to that message.
pub fn assistant_bodies(frames: &[Value], session: &str, flavor: ProtocolFlavor) -> Vec<String> {
    if flavor == ProtocolFlavor::V1 {
        let body = frames
            .iter()
            .filter(|frame| {
                frame["params"]["sessionId"] == session
                    && frame["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
            })
            .map(|frame| text(&frame["params"]["update"]))
            .collect::<String>();
        return if body.is_empty() {
            Vec::new()
        } else {
            vec![body]
        };
    }
    let mut messages = BTreeMap::<String, String>::new();
    for frame in frames {
        if frame["params"]["sessionId"] != session {
            continue;
        }
        let update = &frame["params"]["update"];
        let kind = update["sessionUpdate"].as_str().unwrap_or("");
        if !matches!(kind, "agent_message" | "agent_message_chunk") {
            continue;
        }
        let id = update["messageId"]
            .as_str()
            .expect("actual v2 assistant message ID")
            .to_owned();
        if kind == "agent_message" {
            if update.get("content").is_some() {
                messages.insert(id, text(update));
            }
        } else {
            messages.entry(id).or_default().push_str(&text(update));
        }
    }
    messages
        .into_values()
        .filter(|body| !body.is_empty())
        .collect()
}
