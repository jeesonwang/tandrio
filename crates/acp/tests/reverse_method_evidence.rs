//! Actual reverse permission requests, replies and update notifications.
//!
//! This adds a bidirectional capture to the existing real sampler/tool path. It
//! deliberately does not mark the method matrix complete: cancellation,
//! capability, security and all other reverse methods need separate evidence.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use acp::{
    ProtocolFlavor, ServerLimits, SessionFactory, SessionStorageLayout, ShellSessionFactory,
};
use agent_client_protocol::JsonRpcMessage;
use protocol::{ConversationResponse, StopReason, ToolCall};
use sampler::{scripted_handle, EndpointUpdate, SamplingEvent, ScriptedResponse};
use serde_json::{json, Value};
use shell::RouteSnapshot;

mod common;
#[path = "common/method_executor.rs"]
pub mod method_executor;

use common::runtime::AcpTestRig;
use method_executor::{Direction, RpcLedger};

fn route() -> RouteSnapshot {
    RouteSnapshot {
        route_name: "local".into(),
        model_id: "tandrio".into(),
        endpoint: EndpointUpdate {
            base_url: "http://127.0.0.1:9/v1".into(),
            api_key: None,
            api_backend: protocol::ApiBackend::ChatCompletions,
            auth_scheme: protocol::AuthScheme::None,
            headers: Vec::new(),
            header_values: Default::default(),
            command_cwd: None,
            query_params: Vec::new(),
            model: "tandrio".into(),
            context_window: 8_192,
            max_completion_tokens: 1_024,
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
        thinking_map: BTreeMap::new(),
    }
}

fn scripts() -> Vec<ScriptedResponse> {
    let call = ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(
            "",
            vec![ToolCall {
                id: "reverse-permission-tool".into(),
                name: "bash".into(),
                arguments: json!({"command":"touch reverse-permission-allowed.ran"}).to_string(),
            }],
        ),
    }]);
    let mut response = ConversationResponse::assistant("reverse-permission-done", vec![]);
    response.stop_reason = Some(StopReason::Stop);
    let done = ScriptedResponse::Events(vec![
        SamplingEvent::TextDelta {
            request_id: String::new(),
            text: "reverse-permission-done".into(),
        },
        SamplingEvent::Completed {
            request_id: String::new(),
            response,
        },
    ]);
    vec![call, done]
}

struct Capture {
    rig: AcpTestRig,
    ledger: RpcLedger,
    received: usize,
}

impl Capture {
    async fn start(flavor: ProtocolFlavor) -> Self {
        let home = tempfile::tempdir().expect("isolated home");
        let queue = Arc::new(Mutex::new(VecDeque::from([scripts()])));
        let factory = ShellSessionFactory::new(SessionStorageLayout {
            root: home.path().to_path_buf(),
        })
        .with_route(route())
        .with_sampler_factory(move || {
            let next = queue
                .lock()
                .expect("scripts")
                .pop_front()
                .unwrap_or_default();
            scripted_handle(next).0
        });
        let rig = AcpTestRig::start_with_factory(
            flavor,
            ServerLimits::default(),
            Arc::new(factory) as Arc<dyn SessionFactory>,
            home,
        )
        .await;
        Self {
            rig,
            ledger: RpcLedger::default(),
            received: 0,
        }
    }

    async fn send(&mut self, value: Value) {
        self.rig.send_value(value.clone()).await;
        self.ledger.observe(Direction::ClientToAgent, value);
    }

    fn ingest(&mut self) {
        let frames = &self.rig.trace().frames;
        for frame in &frames[self.received..] {
            self.ledger.observe(Direction::AgentToClient, frame.clone());
        }
        self.received = frames.len();
    }

    async fn call(&mut self, id: &str, method: &str, params: Value) -> Value {
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await;
        let response = self.rig.wait_id(id).await;
        self.ingest();
        assert!(
            self.rig
                .trace()
                .frames
                .iter()
                .any(|frame| frame == &response),
            "a synthetic EOF error is not evidence"
        );
        response
    }

    async fn collect_until(&mut self, predicate: impl Fn(&AcpTestRig) -> bool) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if predicate(&self.rig) {
                    break;
                }
                self.rig.collect().await;
                self.ingest();
                assert!(!self.rig.trace().closed, "EOF before observed operation");
            }
        })
        .await
        .expect("actual reverse operation did not settle");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn real_reverse_permission_exchange_and_notification_ledger() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let mut capture = Capture::start(flavor).await;
        let init = if flavor == ProtocolFlavor::V1 {
            json!({"protocolVersion":1,"clientInfo":{"name":"reverse-evidence","version":"1"},"clientCapabilities":{}})
        } else {
            json!({"protocolVersion":2,"info":{"name":"reverse-evidence","version":"1"},"capabilities":{}})
        };
        let initialized = capture.call("init", "initialize", init).await;
        assert_eq!(initialized["result"]["protocolVersion"], flavor.version());
        let opened = capture
            .call(
                "new",
                "session/new",
                json!({
                    "cwd":capture.rig.cwd(), "mcpServers":[]
                }),
            )
            .await;
        let session = opened["result"]["sessionId"]
            .as_str()
            .expect("session id")
            .to_owned();
        capture.send(json!({"jsonrpc":"2.0","id":"prompt","method":"session/prompt",
            "params":{"sessionId":session,"prompt":[{"type":"text","text":"run reverse permission"}]}
        })).await;
        capture
            .collect_until(|rig| {
                rig.trace()
                    .frames
                    .iter()
                    .any(|frame| frame["method"] == "session/request_permission")
            })
            .await;
        let requests = capture
            .rig
            .trace()
            .frames
            .iter()
            .filter(|frame| frame["method"] == "session/request_permission")
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(request["params"]["sessionId"], session);
        let reverse_id = request.get("id").expect("reverse request id").clone();
        let tool_id = request["params"]["toolCall"]["toolCallId"]
            .as_str()
            .or_else(|| request["params"]["subject"]["toolCall"]["toolCallId"].as_str())
            .or_else(|| request["params"]["subject"]["toolCallId"].as_str())
            .expect("permission subject identifies the actual tool call")
            .to_owned();
        let _: agent_client_protocol_schema::v1::RequestId =
            serde_json::from_value(reverse_id.clone()).expect("valid typed id");
        let params = &request["params"];
        if flavor == ProtocolFlavor::V1 {
            agent_client_protocol_schema::v1::AgentRequest::parse_message(
                "session/request_permission",
                params,
            )
            .expect("typed v1 request");
        } else {
            agent_client_protocol_schema::v2::AgentRequest::parse_message(
                "session/request_permission",
                params,
            )
            .expect("typed v2 request");
        }
        assert!(params["options"]
            .as_array()
            .expect("permission options")
            .iter()
            .any(|option| option["optionId"] == "allow-once"));
        assert_eq!(capture.rig.pending_reverse_requests(), 1);
        assert!(!capture
            .rig
            .cwd()
            .join("reverse-permission-allowed.ran")
            .exists());
        let before_reply = capture.rig.trace().frames.len();
        capture
            .send(json!({"jsonrpc":"2.0","id":reverse_id,
            "result":{"outcome":{"outcome":"selected","optionId":"allow-once"}}}))
            .await;
        capture
            .collect_until(|rig| {
                let turn_done = if flavor == ProtocolFlavor::V1 {
                    rig.trace().frames.iter().any(|frame| {
                        frame["id"] == "prompt" && frame["result"]["stopReason"] == "end_turn"
                    })
                } else {
                    let inserted = rig.trace().frames.iter().any(|frame| {
                        frame["id"] == "prompt" && frame["result"]["messageId"].is_string()
                    });
                    let idle = rig.trace().frames[before_reply..].iter().any(|frame| {
                        frame["method"] == "session/update"
                            && frame["params"]["sessionId"] == session
                            && frame["params"]["update"]["sessionUpdate"] == "state_update"
                            && frame["params"]["update"]["state"] == "idle"
                            && frame["params"]["update"]["stopReason"] == "end_turn"
                    });
                    inserted && idle
                };
                let tool_completed = rig.trace().frames[before_reply..].iter().any(|frame| {
                    frame["method"] == "session/update"
                        && frame["params"]["sessionId"] == session
                        && frame["params"]["update"]["sessionUpdate"] == "tool_call_update"
                        && frame["params"]["update"]["toolCallId"] == tool_id
                        && frame["params"]["update"]["status"] == "completed"
                });
                turn_done
                    && tool_completed
                    && rig.pending_reverse_requests() == 0
                    && rig.cwd().join("reverse-permission-allowed.ran").exists()
            })
            .await;
        assert!(capture
            .rig
            .trace()
            .frames
            .iter()
            .any(|frame| frame["method"] == "session/update"));
        let close = capture
            .call("close", "session/close", json!({"sessionId":session}))
            .await;
        assert!(close.get("result").is_some(), "{close}");
        capture.rig.close_client().await;
        tokio::time::timeout(Duration::from_secs(10), async {
            while !capture.rig.trace().closed {
                capture.rig.collect().await;
                capture.ingest();
            }
        })
        .await
        .expect("actual EOF");
        let summary = capture
            .ledger
            .validate()
            .expect("all observed typed IDs and responses match");
        assert!(summary.notifications > 0);
        assert_eq!(summary.requests, summary.responses);
    }
}
