//! Genuine ask_user runtime path, not a client-originated elicitation request.
//! Complete client-received frames and exact typed replies prove wire transfer;
//! native results, actual next model inputs and disk effects prove consumption.
//! No actual secure URL source is configured: positive URL/completion, MCP source
//! integration and QuickJS worker execution remain OPEN, not N/A or fixture PASS.
mod causal_reply;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use acp::{ProtocolFlavor, ServerLimits, SessionStorageLayout, ShellSessionFactory};
use agent_client_protocol::JsonRpcMessage;
use agent_client_protocol_schema::{v1, v2};
use protocol::{
    ConversationItem, ConversationResponse, InvocationOutcome, StopReason, ToolCall, ToolResultItem,
};
use sampler::{EndpointUpdate, SamplingEvent, ScriptedProbe, ScriptedResponse};
use serde_json::{json, Value};

use crate::common::runtime::AcpTestRig;
use crate::method_executor::{await_response_written, Direction, RpcId, RpcLedger};
const WAIT: Duration = Duration::from_secs(10);
const ACCEPTED: &str = "ACTUAL_ACCEPTED_ANSWER";
const LATE: &str = "VALID_BUT_LATE_ANSWER_CANARY";

struct Terminal {
    reply: Value,
    idle: Option<Value>,
}
impl Terminal {
    fn reason(&self) -> &Value {
        match &self.idle {
            Some(idle) => &idle["params"]["update"]["stopReason"],
            None => &self.reply["result"]["stopReason"],
        }
    }
}
#[derive(Clone)]
struct ObservedElicitation {
    connection: acp::ConnectionId,
    version: u32,
    request: Value,
    sent_before_reply: usize,
}

impl ObservedElicitation {
    fn finished_reply(&self, rig: &AcpTestRig, expected_result: &Value) -> Option<usize> {
        if !crate::method_executor::has_locked_schema(include_str!("../../../../Cargo.lock"))
            || self.connection != rig.gateway().connection_id()
            || self.version != rig.protocol_flavor().version()
            || !rig.observed_clean_eof()
            || !rig.observed_complete_frames()
        {
            return None;
        }
        self.match_frames(
            &rig.captured_sent_frames()?,
            &rig.trace().frames,
            expected_result,
        )
    }

    fn match_frames(&self, sent: &[Value], received: &[Value], result: &Value) -> Option<usize> {
        // This proof handles single NDJSON messages only.
        if sent.iter().chain(received).any(|frame| !frame.is_object()) {
            return None;
        }
        let id = self.request.get("id")?;
        if !(id.is_i64() || id.is_string()) || self.request["method"] != "elicitation/create" {
            return None;
        }
        let mut requests = received
            .iter()
            .filter(|f| f.get("method").is_some() && f.get("id") == Some(id));
        if requests.next()? != &self.request || requests.next().is_some() {
            return None;
        }
        let mut replies = sent
            .iter()
            .enumerate()
            .filter(|(_, f)| f.get("method").is_none() && f.get("id") == Some(id));
        let (position, reply) = replies.next()?;
        if replies.next().is_some()
            || position < self.sent_before_reply
            || reply != &json!({"jsonrpc":"2.0","id":id,"result":result})
        {
            return None;
        }
        let mut initializes = sent.iter().filter(|f| f["method"] == "initialize");
        let init = initializes.next()?;
        let init_id = init.get("id")?;
        let mut initialized = received
            .iter()
            .filter(|f| f.get("method").is_none() && f.get("id") == Some(init_id));
        let caps = if self.version == 1 {
            "clientCapabilities"
        } else {
            "capabilities"
        };
        if initializes.next().is_some()
            || init["params"]["protocolVersion"] != self.version
            || !init["params"][caps]["elicitation"]["form"].is_object()
            || initialized.next()?["result"]["protocolVersion"] != self.version
            || initialized.next().is_some()
        {
            return None;
        }
        Some(position + 1)
    }
}

struct Scene {
    rig: AcpTestRig,
    flavor: ProtocolFlavor,
    session: String,
    probes: Arc<Mutex<Vec<ScriptedProbe>>>,
    ledger: RpcLedger,
    received: usize,
    sequence: i64,
    sent: Vec<Value>,
    written: Vec<Value>,
    processed: BTreeSet<String>,
    elicitation: Vec<Value>,
    observed_elicitation: Option<ObservedElicitation>,
    duplicate_at_eof: bool,
    hold: bool,
    action: String,
    lease_observations: Vec<Value>,
}
struct Evidence {
    client_form_accept_flush: Option<usize>,
    display_ids: BTreeMap<String, String>,
    after_close_completion: Option<Value>,
    results: BTreeMap<String, ToolResultItem>,
    requests: Vec<Value>,
    frames: Vec<Value>,
    client_frames: Vec<Value>,
    history: Vec<Value>,
    model_inputs: Vec<String>,
    side_effect: Option<String>,
    submits: u32,
}
impl Evidence {
    fn outcome(&self, call: &str, outcome: InvocationOutcome) {
        let result = self.results.get(call).expect("actual native tool result");
        assert_eq!(result.outcome, Some(outcome), "{result:?}");
        assert_eq!(
            result.ok,
            Some(outcome == InvocationOutcome::Succeeded),
            "{result:?}"
        );
    }
    fn contains_answer(&self, needle: &str) -> bool {
        self.frames
            .iter()
            .any(|frame| frame.to_string().contains(needle))
            || self
                .history
                .iter()
                .any(|row| row.to_string().contains(needle))
            || self
                .model_inputs
                .iter()
                .any(|request| request.contains(needle))
    }
    fn requires_action(&self, session: &str) -> bool {
        frames(&self.frames).iter().any(|frame| {
            frame["method"] == "session/update"
                && frame["params"]["sessionId"] == session
                && frame["params"]["update"]["sessionUpdate"] == "state_update"
                && frame["params"]["update"]["state"] == "requires_action"
        })
    }
}
impl Scene {
    async fn start(
        flavor: ProtocolFlavor,
        caps: Value,
        secret: bool,
        action: &str,
        hold: bool,
    ) -> Self {
        Self::start_with_entry(flavor, caps, secret, action, hold, None).await
    }
    async fn start_with_entry(
        flavor: ProtocolFlavor,
        caps: Value,
        secret: bool,
        action: &str,
        hold: bool,
        entry: Option<acp::SecureEntryUrl>,
    ) -> Self {
        let home = tempfile::tempdir().unwrap();
        let scripts = Arc::new(Mutex::new(Some(vec![ask_and_bash(secret), done(), done()])));
        let probes = Arc::new(Mutex::new(Vec::new()));
        let observed = probes.clone();
        let factory = ShellSessionFactory::new(SessionStorageLayout {
            root: home.path().into(),
        })
        .with_route(route())
        .with_sampler_factory(move || {
            let (sampler, probe) =
                sampler::scripted_handle(scripts.lock().unwrap().take().expect("one actual root"));
            observed.lock().unwrap().push(probe);
            sampler
        });
        let mut rig = AcpTestRig::start_with_factory(
            flavor,
            ServerLimits::default(),
            Arc::new(factory),
            home,
        )
        .await;
        if !secret && !hold && action == "accept" && caps.pointer("/elicitation/form").is_some() {
            rig.capture_sent_frames();
        }
        rig.gateway().set_secure_entry_url(entry);
        let mut scene = Self {
            rig,
            flavor,
            session: String::new(),
            probes,
            ledger: RpcLedger::default(),
            received: 0,
            sequence: 0,
            sent: Vec::new(),
            written: Vec::new(),
            processed: BTreeSet::new(),
            elicitation: Vec::new(),
            observed_elicitation: None,
            duplicate_at_eof: false,
            hold,
            action: action.into(),
            lease_observations: Vec::new(),
        };
        let init = match flavor {
            ProtocolFlavor::V1 => {
                json!({"protocolVersion":1,"clientInfo":{"name":"elicitation-method-evidence","version":"1"},"clientCapabilities":caps})
            }
            ProtocolFlavor::V2 => {
                json!({"protocolVersion":2,"info":{"name":"elicitation-method-evidence","version":"1"},"capabilities":caps})
            }
        };
        let initialized = scene.call("initialize", init).await;
        assert_eq!(initialized["result"]["protocolVersion"], flavor.version());
        let opened = scene
            .call(
                "session/new",
                json!({"cwd":scene.rig.cwd(),"mcpServers":[]}),
            )
            .await;
        scene.session = opened["result"]["sessionId"]
            .as_str()
            .expect("real session")
            .into();
        scene
    }
    fn probe(&self) -> ScriptedProbe {
        let probes = self.probes.lock().unwrap();
        assert_eq!(probes.len(), 1);
        probes[0].clone()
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
    async fn reply(&mut self, request: &Value, result: Value) {
        let _: v1::RequestId =
            serde_json::from_value(request["id"].clone()).expect("captured typed reverse ID");
        self.send(json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
            .await;
    }
    async fn service(&mut self) {
        let requests = frames(&self.rig.trace().frames)
            .into_iter()
            .filter(|frame| frame.get("method").is_some() && frame.get("id").is_some())
            .cloned()
            .collect::<Vec<_>>();
        for request in requests {
            let typed: v1::RequestId =
                serde_json::from_value(request["id"].clone()).expect("real request ID");
            if !self
                .processed
                .insert(serde_json::to_string(&typed).unwrap())
            {
                continue;
            }
            let method = request["method"].as_str().unwrap();
            let params = &request["params"];
            match self.flavor {
                ProtocolFlavor::V1 => {
                    v1::AgentRequest::parse_message(method, params)
                        .expect("official v1 reverse schema");
                }
                ProtocolFlavor::V2 => {
                    v2::AgentRequest::parse_message(method, params)
                        .expect("official v2 reverse schema");
                }
            }
            assert_eq!(
                params["sessionId"], self.session,
                "same runtime interaction session"
            );
            assert!(
                self.rig.pending_reverse_requests() >= 1,
                "actual received request has a live reverse lease"
            );
            self.lease_observations.push(json!({"method":method,"id":request["id"],"sessionId":self.session,"pendingReverse":self.rig.pending_reverse_requests(),"runningTurn":self.rig.gateway().lifecycle().session(&self.session).unwrap().handle().running_turn().is_some()}));
            match method {
                "elicitation/create" => {
                    self.elicitation.push(request.clone());
                    if params["mode"] == "form"
                        && self.action == "accept"
                        && !self.hold
                        && self.rig.captured_sent_frames().is_some()
                    {
                        assert!(self.observed_elicitation.is_none());
                        self.observed_elicitation = Some(ObservedElicitation {
                            connection: self.rig.gateway().connection_id(),
                            version: self.flavor.version(),
                            request: request.clone(),
                            sent_before_reply: self.rig.sent_frame_count(),
                        });
                    }
                    if !self.hold {
                        let result = if params["mode"] == "url" {
                            // Diagnostic cleanup for a forbidden placeholder URL.
                            // Never accept it or claim authentication/completion.
                            let elicitation =
                                params["elicitationId"].as_str().expect("actual URL ID");
                            let foreign = self.rig.gateway().host_connection();
                            assert!(!self
                                .rig
                                .gateway()
                                .complete_elicitation_as(foreign, elicitation));
                            assert!(!self.rig.gateway().complete_elicitation(elicitation));
                            json!({"action":"decline"})
                        } else if self.action == "accept" {
                            json!({"action":"accept","content":{"q1":ACCEPTED}})
                        } else {
                            json!({"action":self.action})
                        };
                        self.reply(&request, result).await;
                    }
                }
                "session/request_permission" => {
                    assert!(params["options"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|option| option["optionId"] == "allow-once"));
                    self.reply(
                        &request,
                        json!({"outcome":{"outcome":"selected","optionId":"allow-once"}}),
                    )
                    .await;
                }
                other => panic!("unexpected actual reverse method {other}: {request}"),
            }
        }
    }
    async fn pump(&mut self) {
        self.rig.collect().await;
        self.ingest();
        self.service().await;
    }
    // Only use this for predicates satisfied by a received frame. Owner
    // retirement and negative assertions still need the ordinary pump.
    async fn until_frame(&mut self, label: &str, ready: impl Fn(&[Value], &str) -> bool) {
        tokio::time::timeout(WAIT, async {
            while !ready(&self.rig.trace().frames, &self.session) {
                self.rig.receive_frames().await;
                self.ingest();
                self.service().await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "stage={label} flavor={:?} trace={}",
                self.flavor,
                json!(self.rig.trace().frames)
            )
        });
    }
    async fn until(&mut self, label: &str, ready: impl Fn(&Self) -> bool) {
        let result = tokio::time::timeout(WAIT, async {
            loop {
                if ready(self) {
                    break;
                }
                self.pump().await;
                assert!(!self.rig.trace().closed, "EOF before {label}");
            }
        })
        .await;
        assert!(
            result.is_ok(),
            "stage={label} flavor={:?} trace={}",
            self.flavor,
            json!(self.rig.trace().frames)
        );
    }
    async fn begin(&mut self, method: &str, params: Value) -> RpcId {
        self.sequence += 1;
        let id = RpcId::Number(self.sequence);
        self.send(json!({"jsonrpc":"2.0","id":id.value(),"method":method,"params":params}))
            .await;
        id
    }
    async fn response(&mut self, id: &RpcId) -> Value {
        self.until_frame("typed ordinary response", |trace, _| {
            frames(trace).iter().any(|frame| {
                frame.get("id") == Some(&id.value())
                    && (frame.get("result").is_some() || frame.get("error").is_some())
            })
        })
        .await;
        let response = frames(&self.rig.trace().frames)
            .into_iter()
            .find(|frame| {
                frame.get("id") == Some(&id.value())
                    && (frame.get("result").is_some() || frame.get("error").is_some())
            })
            .unwrap()
            .clone();
        await_response_written(&self.rig.gateway(), id)
            .await
            .unwrap_or_else(|error| panic!("typed={id:?} response={response} Written={error:?}"));
        let typed: v1::RequestId = serde_json::from_value(id.value()).unwrap();
        let key = agent_client_protocol::response_admit_key(&typed);
        let control = self.rig.gateway().control();
        let ticket = control.admitted_response(&key).unwrap();
        self.written.push(json!({"id":id.value(),"sdkKey":key,"ticket":ticket.id,"flush":control.ticket_flush(ticket).expect("real typed response flush")}));
        response
    }
    async fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.begin(method, params).await;
        self.response(&id).await
    }
    async fn prompt(&mut self, text: &str) -> (RpcId, usize) {
        let start = self.rig.trace().frames.len();
        let id = self
            .begin(
                "session/prompt",
                json!({"sessionId":self.session,"prompt":[{"type":"text","text":text}]}),
            )
            .await;
        (id, start)
    }
    async fn terminal(&mut self, id: &RpcId, start: usize) -> Terminal {
        let reply = self.response(id).await;
        let idle = if self.flavor == ProtocolFlavor::V2 {
            let message = reply["result"]["messageId"]
                .as_str()
                .filter(|id| !id.is_empty())
                .expect("real insertion receipt")
                .to_owned();
            self.until_frame(
                "specific inserted user identity followed by actual v2 idle",
                |trace, session| inserted_idle(&trace[start..], session, &message).is_some(),
            )
            .await;
            let cell = self
                .rig
                .gateway()
                .lifecycle()
                .session(&self.session)
                .unwrap();
            let history = cell.handle().items().await.unwrap();
            assert_eq!(history.iter().filter(|row| matches!(row, ConversationItem::User(user) if user.client_message.as_ref().is_some_and(|meta| meta.message_id == message))).count(), 1,
                "same actual insertion receipt, live user update and native row identity");
            Some(inserted_idle(&self.rig.trace().frames[start..], &self.session, &message).unwrap())
        } else {
            None
        };
        // The specific complete idle frame proves arrival at this client. The
        // SDK's global last-notification ticket cannot prove this frame's flush.
        self.until("actual reverse/foreground owner retirement", |scene| {
            scene.rig.pending_reverse_requests() == 0
                && scene.rig.gateway().pending_prompt_leases() == 0
        })
        .await;
        Terminal { reply, idle }
    }
    async fn followup(&mut self) -> Terminal {
        let (id, start) = self.prompt("ELICITATION_NEXT_REAL_TURN").await;
        self.terminal(&id, start).await
    }
    async fn finish(self, bodies: &[&str]) -> Evidence {
        self.finish_with_completion_attempt(bodies, None).await
    }
    async fn finish_with_completion_attempt(
        mut self,
        bodies: &[&str],
        completion_id: Option<&str>,
    ) -> Evidence {
        let cell = self
            .rig
            .gateway()
            .lifecycle()
            .session(&self.session)
            .unwrap();
        let history = cell.handle().items().await.unwrap();
        let results = history
            .iter()
            .filter_map(|row| match row {
                ConversationItem::ToolResult(result)
                    if ["elicit-ask", "elicit-after"].contains(&result.tool_call_id.as_str()) =>
                {
                    Some((result.tool_call_id.clone(), result.clone()))
                }
                _ => None,
            })
            .collect::<BTreeMap<_, _>>();
        assert_eq!(
            results.len(),
            2,
            "both actual ordered tool results retained"
        );
        let model_inputs = self
            .probe()
            .requests
            .lock()
            .unwrap()
            .iter()
            .map(|request| serde_json::to_string(&request.items).unwrap())
            .collect::<Vec<_>>();
        let path = cell.handle().session_path();
        let display_ids = ["elicit-ask", "elicit-after"]
            .into_iter()
            .map(|call| (call.to_owned(), actual_display_id(&path, call)))
            .collect::<BTreeMap<_, _>>();
        drop(history);
        drop(cell);
        let closed = self
            .call("session/close", json!({"sessionId":self.session}))
            .await;
        assert!(closed.get("result").is_some(), "{closed}");
        assert_eq!(self.rig.session_count(), 0);
        assert_eq!(self.rig.pending_reverse_requests(), 0);
        let after_close_completion = completion_id.map(|id| {
            let gateway = self.rig.gateway();
            let foreign = gateway.host_connection();
            json!({"elicitationId":id,"ownerAccepted":gateway.complete_elicitation(id),"foreignAccepted":gateway.complete_elicitation_as(foreign,id)})
        });
        if completion_id.is_some() {
            self.rig.collect().await;
            self.ingest();
        }
        let raw = std::fs::read_to_string(path).unwrap();
        let history = raw
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        for (call, result) in &results {
            let rows = history
                .iter()
                .filter(|row| row["type"] == "tool_result" && row["tool_call_id"] == *call)
                .collect::<Vec<_>>();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["content"], result.content);
            assert_eq!(
                rows[0]["outcome"],
                serde_json::to_value(result.outcome).unwrap()
            );
        }
        for body in bodies {
            assert_eq!(
                history
                    .iter()
                    .filter(|row| row["type"] == "user" && row["content"] == *body)
                    .count(),
                1
            );
        }
        let side_effect =
            match std::fs::read_to_string(self.rig.cwd().join("elicitation-side-effect.ran")) {
                Ok(text) => Some(text),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => panic!("actual side effect inspect: {error}"),
            };
        if self.duplicate_at_eof {
            let request = self.observed_elicitation.as_ref().unwrap().request.clone();
            self.reply(
                &request,
                json!({"action":"accept","content":{"q1":ACCEPTED}}),
            )
            .await;
        }
        self.rig
            .try_close_client()
            .await
            .expect("client write half shutdown");
        tokio::time::timeout(WAIT, async {
            while !self.rig.trace().closed {
                self.pump().await;
            }
        })
        .await
        .expect("real client EOF");
        self.ingest();
        let control = self.rig.gateway().control();
        let termination = tokio::time::timeout(WAIT, control.wait_termination())
            .await
            .expect("real SDK stop");
        assert_eq!(
            termination,
            agent_client_protocol::TransportTermination::Closed
        );
        if self.duplicate_at_eof {
            assert!(matches!(
                self.ledger.validate(),
                Err(crate::method_executor::LedgerError::DuplicateResponse { .. })
            ));
            assert!(causal_reply::observe(&self.rig).is_none());
            let observed = self.observed_elicitation.as_ref().unwrap();
            assert!(self.rig.observed_clean_eof() && self.rig.observed_complete_frames());
            let sent = self.rig.captured_sent_frames().unwrap();
            assert_eq!(
                sent.iter()
                    .filter(
                        |f| f.get("method").is_none() && f.get("id") == observed.request.get("id")
                    )
                    .count(),
                2
            );
            assert!(observed
                .finished_reply(
                    &self.rig,
                    &json!({"action":"accept","content":{"q1":ACCEPTED}})
                )
                .is_none());
        } else {
            self.ledger.validate().unwrap();
        }
        let mut client_form_accept_flush = None;
        if let Some(observed) = self
            .observed_elicitation
            .as_ref()
            .filter(|_| !self.duplicate_at_eof)
        {
            let result = json!({"action":"accept","content":{"q1":ACCEPTED}});
            let position = observed
                .finished_reply(&self.rig, &result)
                .expect("exact client reply flushed");
            let sent = self.rig.captured_sent_frames().unwrap();
            let received = &self.rig.trace().frames;
            let mut wrong = observed.clone();
            wrong.version = if wrong.version == 1 { 2 } else { 1 };
            assert!(wrong.finished_reply(&self.rig, &result).is_none());
            let mut wrong = observed.clone();
            wrong.connection = acp::ConnectionId::fresh();
            assert!(wrong.finished_reply(&self.rig, &result).is_none());
            let mut wrong = observed.clone();
            let id = &observed.request["id"];
            wrong.request["id"] = if id.is_string() {
                json!(7)
            } else {
                json!(id.to_string())
            };
            assert!(wrong.finished_reply(&self.rig, &result).is_none());
            let mut late_reply = sent.clone();
            late_reply.push(sent[position - 1].clone());
            assert!(observed
                .match_frames(&late_reply, received, &result)
                .is_none());
            let mut duplicate_requests = received.clone();
            duplicate_requests.push(observed.request.clone());
            assert!(observed
                .match_frames(&sent, &duplicate_requests, &result)
                .is_none());
            duplicate_requests.last_mut().unwrap()["method"] = json!("session/request_permission");
            assert!(observed
                .match_frames(&sent, &duplicate_requests, &result)
                .is_none());
            let mut forward = sent.clone();
            forward[position - 1] = observed.request.clone();
            let mut received_forward = received.clone();
            received_forward.push(sent[position - 1].clone());
            assert!(observed
                .match_frames(&forward, &received_forward, &result)
                .is_none());
            let mut same_number_request = observed.clone();
            same_number_request.request["id"] = json!(7);
            let mut numbered_received = received.clone();
            let target = numbered_received
                .iter_mut()
                .find(|f| **f == observed.request)
                .unwrap();
            target["id"] = json!(7);
            let mut quoted_id_reply = sent.clone();
            quoted_id_reply[position - 1]["id"] = json!("7");
            assert!(same_number_request
                .match_frames(&quoted_id_reply, &numbered_received, &result)
                .is_none());
            // A complete independent forward exchange using the same ID does not
            // erase or substitute for the observed reverse request and reply.
            let mut both_sent = sent.clone();
            both_sent.push(json!({"jsonrpc":"2.0","id":id,"method":"session/list","params":{}}));
            let mut both_received = received.clone();
            both_received.push(json!({"jsonrpc":"2.0","id":id,"result":{}}));
            assert_eq!(
                observed.match_frames(&both_sent, &both_received, &result),
                Some(position)
            );
            let mut wrong_order = observed.clone();
            wrong_order.sent_before_reply = position;
            assert!(wrong_order.finished_reply(&self.rig, &result).is_none());
            assert!(observed
                .finished_reply(&self.rig, &json!({"action":"decline"}))
                .is_none());
            let verified =
                causal_reply::observe(&self.rig).expect("independent sealed peer observation");
            causal_reply::check_rejections(&self.rig);
            client_form_accept_flush = verified.ordinal_on(&self.rig);
            assert_eq!(client_form_accept_flush, Some(position));
            let foreign = AcpTestRig::start_with(self.flavor, ServerLimits::default()).await;
            assert!(verified.ordinal_on(&foreign).is_none());
            println!(
                "CLIENT_REPLY_FLUSH version={} frame={} clean_eof=true",
                self.flavor.version(),
                position
            );
        }
        let submits = self
            .probe()
            .submits
            .load(std::sync::atomic::Ordering::SeqCst);
        println!(
            "UNREGISTERED_ELICITATION_REVERSE_EVIDENCE={}",
            json!({
                "version":self.flavor.version(),"sessionId":self.session,"connection":format!("{:?}",self.rig.gateway().connection_id()),
                "clientToAgent":self.sent,"agentToClient":self.rig.trace().frames,"ordinaryTypedWritten":self.written,"reverseOwnerObservations":self.lease_observations,
                "nativeToolResults":results,"nativeToWireToolIds":display_ids,"afterCloseCompletionAttempt":after_close_completion,"closedJsonl":history,"modelInputs":model_inputs,"fileEffect":side_effect,"samplerSubmits":submits,
                "pendingReverse":self.rig.pending_reverse_requests(),"pendingPrompt":self.rig.gateway().pending_prompt_leases(),"matrixComplete":false,
                "openDimensions":["formalObservedRegistration","exactIdleFlush","positiveRealSecureUrl","sameOwnerPositiveUrlCompletion","realMcpToAcpChain","actualQuickJsProcess","externalIde"]
            })
        );
        Evidence {
            client_form_accept_flush,
            display_ids,
            after_close_completion,
            results,
            requests: self.elicitation,
            frames: self.rig.trace().frames.clone(),
            client_frames: self.sent,
            history,
            model_inputs,
            side_effect,
            submits,
        }
    }
}

fn permission_subject(params: &Value) -> Option<&str> {
    params["toolCall"]["toolCallId"]
        .as_str()
        .or_else(|| params["subject"]["toolCall"]["toolCallId"].as_str())
        .or_else(|| params["subject"]["toolCallId"].as_str())
}
fn actual_display_id(session: &std::path::Path, provider_call: &str) -> String {
    let mut name = session.file_name().unwrap().to_os_string();
    name.push(".identity");
    let text =
        std::fs::read_to_string(session.with_file_name(name)).expect("actual identity sidecar");
    let found = text
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|row| row["kind"] == "tool" && row["provider_call_id"] == provider_call)
        .collect::<Vec<_>>();
    assert_eq!(found.len(), 1, "one actual native-to-wire tool occurrence");
    found[0]["display_id"].as_str().unwrap().to_owned()
}

fn inserted_idle(input: &[Value], session: &str, message: &str) -> Option<Value> {
    let ordered = frames(input);
    let user = ordered.iter().position(|frame| {
        frame["method"] == "session/update"
            && frame["params"]["sessionId"] == session
            && frame["params"]["update"]["sessionUpdate"] == "user_message"
            && frame["params"]["update"]["messageId"] == message
    })?;
    ordered[user + 1..]
        .iter()
        .find(|frame| {
            frame["method"] == "session/update"
                && frame["params"]["sessionId"] == session
                && frame["params"]["update"]["sessionUpdate"] == "state_update"
                && frame["params"]["update"]["state"] == "idle"
        })
        .map(|frame| (*frame).clone())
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
fn expected_projected_form_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "q1": {
                "type": "string",
                "title": "Choice",
                "description": "Choose an ordinary answer",
                "oneOf": [
                    {"const": ACCEPTED, "title": ACCEPTED, "description": "Primary option"},
                    {"const": "Alternate", "title": "Alternate", "description": "Secondary option"},
                    {"const": "__other__", "title": "Other", "description": "Type a custom answer below"}
                ]
            },
            "q1_other": {
                "type": "string",
                "title": "Choice (Other)",
                "description": "Required if you selected Other; optional note otherwise"
            }
        },
        "required": ["q1"]
    })
}
fn ask_user_questions(secret: bool) -> Value {
    if secret {
        json!({
            "questions": [{
                "header": "API key",
                "question": "Please enter your API key to continue",
                "options": [
                    {"label": "Enter", "description": "Enter credential"},
                    {"label": "Skip", "description": "Skip"}
                ]
            }]
        })
    } else {
        json!({
            "questions": [{
                "header": "Choice",
                "question": "Choose an ordinary answer",
                "options": [
                    {"label": ACCEPTED, "description": "Primary option"},
                    {"label": "Alternate", "description": "Secondary option"}
                ]
            }]
        })
    }
}
fn ask_and_bash(secret: bool) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {request_id:String::new(),response:ConversationResponse::assistant("",vec![
        ToolCall {id:"elicit-ask".into(),name:"ask_user".into(),arguments:ask_user_questions(secret).to_string()},
        ToolCall {id:"elicit-after".into(),name:"bash".into(),arguments:json!({"command":"printf ELICITATION_REAL_EFFECT > elicitation-side-effect.ran"}).to_string()},
    ])}])
}
fn done() -> ScriptedResponse {
    let mut response = ConversationResponse::assistant("ELICITATION_REAL_CONTINUED", vec![]);
    response.stop_reason = Some(StopReason::Stop);
    ScriptedResponse::Events(vec![
        SamplingEvent::TextDelta {
            request_id: String::new(),
            text: "ELICITATION_REAL_CONTINUED".into(),
        },
        SamplingEvent::Completed {
            request_id: String::new(),
            response,
        },
    ])
}
fn assert_form_request(evidence: &Evidence) {
    assert_eq!(evidence.requests.len(), 1, "one actual reverse request");
    let params = &evidence.requests[0]["params"];
    assert_eq!(params["mode"], "form");
    assert_eq!(params["requestedSchema"], expected_projected_form_schema());
    assert!(params.get("url").is_none() && params.get("elicitationId").is_none());
    assert!(
        frames(&evidence.frames)
            .iter()
            .all(|frame| frame["method"] != "elicitation/complete"),
        "a form has no URL completion event"
    );
}

pub async fn form_action(flavor: ProtocolFlavor, action: &str) {
    run_form_action(flavor, action, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn client_flush_capture_rejects_real_duplicate_before_eof() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        run_form_action(flavor, "accept", true).await;
    }
}

async fn run_form_action(flavor: ProtocolFlavor, action: &str, duplicate_at_eof: bool) {
    let mut scene = Scene::start(
        flavor,
        json!({"elicitation":{"form":{}}}),
        false,
        action,
        false,
    )
    .await;
    let session = scene.session.clone();
    scene.duplicate_at_eof = duplicate_at_eof;
    let (id, start) = scene.prompt("ELICITATION_REAL_FORM_ACTION").await;
    let terminal = scene.terminal(&id, start).await;
    let followup = if action != "accept" {
        Some(scene.followup().await)
    } else {
        None
    };
    let bodies = if action == "accept" {
        vec!["ELICITATION_REAL_FORM_ACTION"]
    } else {
        vec!["ELICITATION_REAL_FORM_ACTION", "ELICITATION_NEXT_REAL_TURN"]
    };
    let evidence = scene.finish(&bodies).await;
    assert_eq!(
        evidence.client_form_accept_flush.is_some(),
        action == "accept" && !duplicate_at_eof
    );
    assert_form_request(&evidence);
    assert!(
        frames(&evidence.client_frames)
            .iter()
            .all(|frame| frame["method"] != "session/cancel"
                && frame["method"] != "$/cancel_request"),
        "form action outcome must not be manufactured by an independent wire cancellation"
    );
    if flavor == ProtocolFlavor::V2 {
        assert!(
            evidence.requires_action(&session),
            "actual v2 interaction must require action before final idle"
        );
    }
    if let Some(next) = followup {
        assert_eq!(next.reason(), "end_turn");
    }
    let expected = match action {
        "accept" => InvocationOutcome::Succeeded,
        "decline" => InvocationOutcome::Denied,
        "cancel" => InvocationOutcome::Cancelled,
        _ => unreachable!(),
    };
    evidence.outcome("elicit-ask", expected);
    let ask_display = &evidence.display_ids["elicit-ask"];
    let expected_status = match (flavor, action) {
        (_, "accept") => "completed",
        (ProtocolFlavor::V2, "cancel") => "cancelled",
        _ => "failed",
    };
    assert!(
        frames(&evidence.frames)
            .iter()
            .any(|frame| frame["method"] == "session/update"
                && frame["params"]["sessionId"] == session
                && frame["params"]["update"]["toolCallId"] == *ask_display
                && frame["params"]["update"]["status"] == expected_status),
        "exact question tool terminal status"
    );
    let bash_display = &evidence.display_ids["elicit-after"];
    let permission = frames(&evidence.frames)
        .into_iter()
        .filter(|frame| {
            frame["method"] == "session/request_permission"
                && frame["params"]["sessionId"] == session
                && permission_subject(&frame["params"]) == Some(bash_display.as_str())
        })
        .collect::<Vec<_>>();
    assert_eq!(
        permission.len(),
        1,
        "the later Bash has its own exact permission request"
    );
    assert!(
        frames(&evidence.client_frames)
            .iter()
            .any(|frame| frame.get("id") == permission[0].get("id")
                && frame["result"]["outcome"]["outcome"] == "selected"
                && frame["result"]["outcome"]["optionId"] == "allow-once"),
        "actual same-ID independent Bash grant"
    );
    evidence.outcome("elicit-after", InvocationOutcome::Succeeded);
    assert_eq!(
        evidence.side_effect.as_deref(),
        Some("ELICITATION_REAL_EFFECT")
    );
    assert!(
        evidence
            .model_inputs
            .iter()
            .any(|input| input.contains(&evidence.results["elicit-after"].tool_call_id)),
        "actual following model input consumes command result"
    );
    if action == "accept" {
        let answer: Value = serde_json::from_str(&evidence.results["elicit-ask"].content).unwrap();
        assert_eq!(
            answer,
            json!({"answers": [{"header": "Choice", "question": "Choose an ordinary answer", "selected": [ACCEPTED]}]})
        );
        assert!(evidence
            .model_inputs
            .iter()
            .any(|request| request.contains(ACCEPTED)));
    } else if action == "decline" {
        assert_eq!(
            evidence.results["elicit-ask"].content,
            "user declined the question"
        );
    } else {
        assert_eq!(evidence.results["elicit-ask"].content, "cancelled");
    }
    assert_eq!(
        terminal.reason(),
        "end_turn",
        "question outcome is distinct from session/cancel"
    );
}

pub async fn late_reply(flavor: ProtocolFlavor) {
    let mut scene = Scene::start(
        flavor,
        json!({"elicitation":{"form":{}}}),
        false,
        "accept",
        true,
    )
    .await;
    let session = scene.session.clone();
    let (id, start) = scene.prompt("ELICITATION_REAL_LATE_REPLY").await;
    scene
        .until("real outstanding form", |scene| {
            scene.elicitation.len() == 1
        })
        .await;
    let request = scene.elicitation[0].clone();
    assert_eq!(request["params"]["mode"], "form");
    assert_eq!(scene.rig.pending_reverse_requests(), 1);
    assert!(
        !json!(scene.rig.trace().frames).to_string().contains(LATE),
        "late canary must not already exist in the request schema"
    );
    assert!(
        scene
            .probe()
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|request| !serde_json::to_string(&request.items)
                .unwrap()
                .contains(LATE)),
        "late canary is absent from earlier actual model inputs"
    );
    scene
        .send(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session}}))
        .await;
    let terminal = scene.terminal(&id, start).await;
    // The answer is schema-valid, but its exact real request belongs to a
    // cancelled generation. It cannot be borrowed by the following user turn.
    scene
        .reply(
            &request,
            json!({"action":"accept","content":{"q1":"__other__","q1_other":LATE}}),
        )
        .await;
    let next = scene.followup().await;
    let evidence = scene
        .finish(&["ELICITATION_REAL_LATE_REPLY", "ELICITATION_NEXT_REAL_TURN"])
        .await;
    assert_form_request(&evidence);
    assert_eq!(terminal.reason(), "cancelled");
    assert_eq!(next.reason(), "end_turn");
    evidence.outcome("elicit-ask", InvocationOutcome::Cancelled);
    evidence.outcome("elicit-after", InvocationOutcome::Cancelled);
    assert!(
        !evidence.contains_answer(LATE),
        "late answer cannot reach output/history/model input"
    );
    assert!(evidence.side_effect.is_none());
    if flavor == ProtocolFlavor::V2 {
        assert!(evidence.requires_action(&session));
    }
}

pub async fn fallback(flavor: ProtocolFlavor) {
    fallback_caps(flavor, json!({"elicitation":{}})).await;
}

pub async fn url_only_form_fallback(flavor: ProtocolFlavor) {
    fallback_caps(flavor, json!({"elicitation":{"url":{}}})).await;
}

async fn fallback_caps(flavor: ProtocolFlavor, capabilities: Value) {
    let mut scene = Scene::start(flavor, capabilities, false, "accept", false).await;
    let (id, start) = scene.prompt("ELICITATION_NO_FORM_CAPABILITY").await;
    let terminal = scene.terminal(&id, start).await;
    let submits_before = scene
        .probe()
        .submits
        .load(std::sync::atomic::Ordering::SeqCst);
    let next = scene.followup().await;
    println!(
        "ELICITATION_FALLBACK_PRE_CLEANUP={}",
        json!({"version":flavor.version(),"firstReply":terminal.reply,"firstIdle":terminal.idle,"followupReply":next.reply,"followupIdle":next.idle,"pendingReverse":scene.rig.pending_reverse_requests(),"pendingPrompt":scene.rig.gateway().pending_prompt_leases()})
    );
    let evidence = scene
        .finish(&[
            "ELICITATION_NO_FORM_CAPABILITY",
            "ELICITATION_NEXT_REAL_TURN",
        ])
        .await;
    assert!(
        evidence.requests.is_empty(),
        "form was not declared: neither an empty elicitation object nor URL-only support may enable it"
    );
    assert_eq!(terminal.reason(), "end_turn");
    assert_eq!(next.reason(), "end_turn");
    assert_eq!(
        submits_before, 1,
        "fallback ends foreground instead of sampling while waiting"
    );
    assert_eq!(evidence.submits, 2);
    assert!(
        evidence
            .model_inputs
            .last()
            .is_some_and(|input| input.contains("ELICITATION_NEXT_REAL_TURN")),
        "the real answer must reach the next model request"
    );
    assert!(frames(&evidence.frames).iter().any(|frame|
        frame["method"] == "session/update"
            && frame["params"]["update"].to_string().contains("ELICITATION_REAL_CONTINUED")),
        "the next assistant output must reach the actual client stream after the history epoch changes");
    assert!(evidence.history.iter().any(|row|
        row["type"] == "assistant" && row["content"] == "ELICITATION_REAL_CONTINUED"),
        "the actual next assistant output must remain in durable history");
    assert!(evidence.side_effect.is_none());
    evidence.outcome("elicit-after", InvocationOutcome::Skipped);
    let waiting = evidence.results["elicit-ask"]
        .control
        .as_ref()
        .expect("durable waiting-user context");
    assert!(!waiting.question_id.is_empty());
    assert!(!waiting.message.is_empty());
    assert!(
        evidence
            .history
            .iter()
            .any(|row| row["type"] == "tool_result"
                && row["tool_call_id"] == "elicit-ask"
                && row["control"]["consumed"] == true),
        "actual next user turn consumes saved waiting context"
    );
}

pub async fn missing_secure_entry(flavor: ProtocolFlavor) {
    let mut scene = Scene::start(
        flavor,
        json!({"elicitation":{"form":{},"url":{}}}),
        true,
        "decline",
        false,
    )
    .await;
    let (id, start) = scene.prompt("ELICITATION_NO_REAL_SECURE_ENTRY").await;
    let terminal = scene.terminal(&id, start).await;
    let evidence = scene.finish(&["ELICITATION_NO_REAL_SECURE_ENTRY"]).await;
    assert!(frames(&evidence.frames)
        .iter()
        .all(|frame| frame["method"] != "elicitation/complete"));
    // A declared URL capability is not an implementation of a secure entry.
    // Diagnostic decline above never grants consent to any placeholder URL.
    assert!(evidence.requests.is_empty(),"no configured secure entry: must reject without a form, chat secret request or fabricated authorization URL; actual={}",json!(evidence.requests));
    assert!(evidence.side_effect.is_none());
    evidence.outcome("elicit-after", InvocationOutcome::Skipped);
    evidence.outcome("elicit-ask", InvocationOutcome::Failed);
    if flavor == ProtocolFlavor::V1 {
        assert_eq!(terminal.reply["error"]["code"], -32602);
    } else {
        let update = &terminal.idle.as_ref().unwrap()["params"]["update"];
        assert_eq!(update["stopReason"], "error");
        assert_eq!(update["error"]["code"], -32602);
    }
}

struct HttpsEntry {
    home: tempfile::TempDir,
    process: tokio::process::Child,
    url: String,
}
impl HttpsEntry {
    async fn start() -> Self {
        use std::process::Stdio;
        use tokio::io::AsyncBufReadExt;
        let home = tempfile::tempdir().unwrap();
        let key = home.path().join("key.pem");
        let cert = home.path().join("cert.pem");
        let cnf = home.path().join("openssl.cnf");
        std::fs::write(
            &cnf,
            "[req]\ndistinguished_name = dn\nx509_extensions = v3_req\nprompt = no\n\n[dn]\nCN = localhost\n\n[v3_req]\nsubjectAltName = DNS:localhost,IP:127.0.0.1\n",
        )
        .unwrap();
        let mut generate = tokio::process::Command::new("openssl");
        generate
            .args([
                "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1", "-config",
            ])
            .arg(&cnf)
            .arg("-keyout")
            .arg(&key)
            .arg("-out")
            .arg(&cert)
            .kill_on_drop(true);
        let generated = tokio::time::timeout(WAIT, generate.output())
            .await
            .expect("test HTTPS certificate generation deadline")
            .expect("openssl is required for this real HTTPS fixture");
        assert!(
            generated.status.success(),
            "test certificate generation failed: {}",
            String::from_utf8_lossy(&generated.stderr)
        );
        let mut process = tokio::process::Command::new("python3")
            .arg("-u")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/method_elicitation_reverse_support/https_entry.py"
            ))
            .arg("server")
            .arg(&cert)
            .arg(&key)
            .arg(home.path().join("requests.log"))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("Python3 is required for this real HTTPS fixture");
        let mut output = tokio::io::BufReader::new(process.stdout.take().unwrap());
        let mut line = String::new();
        tokio::time::timeout(WAIT, output.read_line(&mut line))
            .await
            .expect("HTTPS listener ready deadline")
            .unwrap();
        let port: u16 = line.trim().parse().expect("actual bound HTTPS port");
        Self {
            home,
            process,
            url: format!("https://localhost:{port}/consent"),
        }
    }
    async fn consent(&self) {
        assert!(
            !self.home.path().join("requests.log").exists(),
            "agent must not prefetch a consent URL"
        );
        let mut client = tokio::process::Command::new("python3");
        client
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/method_elicitation_reverse_support/https_entry.py"
            ))
            .arg("client")
            .arg(&self.url)
            .arg(self.home.path().join("cert.pem"))
            .kill_on_drop(true);
        let output = tokio::time::timeout(WAIT, client.output())
            .await
            .expect("real TLS client consent deadline")
            .expect("real TLS client");
        assert!(
            output.status.success(),
            "TLS consent failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(self.home.path().join("requests.log")).unwrap(),
            "GET\nPOST consent\n"
        );
    }
    async fn stop(mut self) {
        self.process
            .start_kill()
            .expect("stop actual HTTPS process");
        tokio::time::timeout(WAIT, self.process.wait())
            .await
            .expect("HTTPS process stop confirmation")
            .unwrap();
    }
}

pub async fn consent_then_close(flavor: ProtocolFlavor) {
    let entry = HttpsEntry::start().await;
    let secure = acp::SecureEntryUrl::parse(&entry.url).unwrap();
    let mut scene = Scene::start_with_entry(
        flavor,
        json!({"elicitation":{"form":{},"url":{}}}),
        true,
        "accept",
        true,
        Some(secure),
    )
    .await;
    let (id, start) = scene.prompt("REAL_HTTPS_CONSENT_THEN_CLOSE").await;
    scene
        .until("actual secure URL request", |scene| {
            scene.elicitation.len() == 1
        })
        .await;
    let request = scene.elicitation[0].clone();
    assert_eq!(request["params"]["mode"], "url");
    assert_eq!(request["params"]["url"], entry.url);
    let elicitation = request["params"]["elicitationId"]
        .as_str()
        .filter(|id| !id.is_empty())
        .unwrap()
        .to_owned();
    assert!(
        !scene.rig.gateway().complete_elicitation(&elicitation),
        "not consented yet"
    );
    entry.consent().await;
    scene.reply(&request, json!({"action":"accept"})).await;
    let terminal = scene.terminal(&id, start).await;
    let evidence = scene
        .finish_with_completion_attempt(&["REAL_HTTPS_CONSENT_THEN_CLOSE"], Some(&elicitation))
        .await;
    entry.stop().await;
    assert_eq!(terminal.reason(), "end_turn");
    assert_eq!(evidence.results["elicit-ask"].content,"The user consented to the secure prompt. No credential was returned and authentication is not complete.","actual UrlAccepted branch, not an authorization grant");
    let attempt = evidence.after_close_completion.as_ref().unwrap();
    assert_eq!(
        attempt["ownerAccepted"], false,
        "closed session cannot accept completion of its consented URL"
    );
    assert_eq!(attempt["foreignAccepted"], false);
    assert!(
        frames(&evidence.frames)
            .iter()
            .all(|frame| !(frame["method"] == "elicitation/complete"
                && frame["params"]["elicitationId"] == elicitation)),
        "no completion notification after actual close, through full EOF"
    );
}

fn route() -> shell::RouteSnapshot {
    shell::RouteSnapshot {
        route_name: "local".into(),
        model_id: "elicitation-method-fixture".into(),
        endpoint: EndpointUpdate {
            base_url: "http://127.0.0.1:9/v1".into(),
            api_key: None,
            api_backend: protocol::ApiBackend::ChatCompletions,
            auth_scheme: protocol::AuthScheme::None,
            headers: vec![],
            header_values: Default::default(),
            command_cwd: None,
            query_params: vec![],
            model: "elicitation-method-fixture".into(),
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

pub async fn failed_waiting_rewrite_preserves_v2_accepted_message() {
    let mut scene = Scene::start(
        ProtocolFlavor::V2,
        json!({"elicitation":{}}),
        false,
        "accept",
        false,
    )
    .await;
    let (first_id, first_start) = scene.prompt("ELICITATION_FAILED_REWRITE_FIRST").await;
    let first = scene.terminal(&first_id, first_start).await;
    assert_eq!(first.reason(), "end_turn");
    let cell = scene
        .rig
        .gateway()
        .lifecycle()
        .session(&scene.session)
        .unwrap();
    let path = cell.handle().session_path();
    let before = cell.handle().items().await.unwrap();
    assert!(before
        .iter()
        .any(|item| matches!(item, ConversationItem::ToolResult(result)
        if result.control.as_ref().is_some_and(|control| !control.consumed))));
    drop(before);
    chat::persist_fault::fail_atomic_replace_for(path.clone());
    let (answer_id, answer_start) = scene.prompt("ELICITATION_REWRITE_FAILURE_ANSWER").await;
    let reply = scene.response(&answer_id).await;
    let message_id = reply["result"]["messageId"]
        .as_str()
        .expect("the accepted user insertion keeps its real receipt")
        .to_owned();
    assert!(!message_id.is_empty());
    scene
        .until_frame("accepted answer error idle", |trace, session| {
            inserted_idle(&trace[answer_start..], session, &message_id).is_some()
        })
        .await;
    let idle = inserted_idle(
        &scene.rig.trace().frames[answer_start..],
        &scene.session,
        &message_id,
    )
    .unwrap();
    scene
        .until(
            "failed answer foreground and reverse owners retire",
            |scene| {
                scene.rig.pending_reverse_requests() == 0
                    && scene.rig.gateway().pending_prompt_leases() == 0
            },
        )
        .await;
    assert_eq!(
        idle["params"]["update"]["stopReason"], "error",
        "failed question consumption must terminate the accepted turn with an error"
    );
    assert_eq!(
        scene
            .probe()
            .submits
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the accepted answer must not start a new model request when question consumption fails"
    );
    let persisted = tokio::fs::read_to_string(&path).await.unwrap();
    let mut lines = persisted.lines();
    let header: Value = serde_json::from_str(lines.next().expect("history header"))
        .expect("history header remains valid JSON");
    let schema_version = header["schema_version"].as_u64();
    assert!(
        header.as_object().is_some_and(|map| map.len() == 1)
            && matches!(schema_version, Some(2..=4)),
        "unexpected history header: {header}"
    );
    let history: Vec<ConversationItem> = lines
        .filter_map(|line| {
            let row: Value =
                serde_json::from_str(line).expect("every persisted history row remains valid JSON");
            if schema_version == Some(4)
                && matches!(
                    row["type"].as_str(),
                    Some("identity_watermark" | "tool_batch_identity")
                )
            {
                return None;
            }
            Some(serde_json::from_value(row).expect("every persisted history row remains valid"))
        })
        .collect();
    assert_eq!(
        history
            .iter()
            .filter(|item| matches!(item, ConversationItem::User(user)
        if user.client_message.as_ref().is_some_and(|meta| meta.message_id == message_id)))
            .count(),
        1,
        "the real v2 inserted answer remains durable exactly once"
    );
    assert!(
        history
            .iter()
            .any(|item| matches!(item, ConversationItem::ToolResult(result)
        if result.control.as_ref().is_some_and(|control| !control.consumed))),
        "failed rewrite must keep the pending question unconsumed"
    );
    let started = frames(&scene.rig.trace().frames[answer_start..])
        .iter()
        .any(|frame| {
            frame["method"] == "session/update"
                && frame["params"]["update"]["sessionUpdate"] == "state_update"
                && frame["params"]["update"]["state"] == "running"
        });
    drop(history);
    drop(cell);
    let _ = scene
        .call("session/close", json!({"sessionId":scene.session}))
        .await;
    assert!(
        !started,
        "the failed rewrite must not falsely report a running turn"
    );
}

pub async fn v2_revocation_during_waiting_rewrite_keeps_the_question_retryable() {
    let mut scene = Scene::start(
        ProtocolFlavor::V2,
        json!({"elicitation":{}}),
        false,
        "accept",
        false,
    )
    .await;
    let (first_id, first_start) = scene.prompt("ELICITATION_REVOKE_FIRST").await;
    assert_eq!(
        scene.terminal(&first_id, first_start).await.reason(),
        "end_turn"
    );
    let cell = scene
        .rig
        .gateway()
        .lifecycle()
        .session(&scene.session)
        .unwrap();
    let path = cell.handle().session_path();
    let gate = chat::arm_writer_pause_for_test(&path, chat::WriterPause::Rewrite);
    struct ReleaseOnDrop<'a>(&'a chat::WriterPauseGate);
    impl Drop for ReleaseOnDrop<'_> {
        fn drop(&mut self) {
            self.0.release();
        }
    }
    let _release = ReleaseOnDrop(&gate);
    let (answer_id, answer_start) = scene.prompt("ELICITATION_REVOKED_ANSWER").await;
    tokio::time::timeout(WAIT, gate.wait_entered())
        .await
        .expect("actual answer rewrite reaches the commit gate");
    scene
        .rig
        .gateway()
        .catalog()
        .set_provider_disabled("local", true);
    gate.release();
    let refused = scene.terminal(&answer_id, answer_start).await;
    assert_eq!(refused.reason(), "error");
    assert_eq!(
        scene
            .probe()
            .submits
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    let pending = cell.handle().items().await.unwrap();
    assert!(
        pending
            .iter()
            .any(|item| matches!(item, ConversationItem::ToolResult(result)
        if result.control.as_ref().is_some_and(|control| !control.consumed))),
        "a revoked answer must not consume the pending question"
    );
    let rejected_id = refused.reply["result"]["messageId"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        pending
            .iter()
            .filter(|item| matches!(item, ConversationItem::User(user)
        if user.client_message.as_ref().is_some_and(|meta| meta.message_id == rejected_id)))
            .count(),
        1,
        "the actual accepted user message remains durable once"
    );
    drop(pending);
    assert!(!frames(&scene.rig.trace().frames[answer_start..])
        .iter()
        .any(|frame| frame["method"] == "session/update"
            && frame["params"]["update"]["sessionUpdate"] == "state_update"
            && frame["params"]["update"]["state"] == "running"));
    scene
        .rig
        .gateway()
        .catalog()
        .set_provider_disabled("local", false);
    let (retry_id, retry_start) = scene.prompt("ELICITATION_RETRY_AFTER_REVOKE").await;
    let retried = scene.terminal(&retry_id, retry_start).await;
    assert_eq!(retried.reason(), "end_turn");
    assert_eq!(
        scene
            .probe()
            .submits
            .load(std::sync::atomic::Ordering::SeqCst),
        2
    );
    let after = cell.handle().items().await.unwrap();
    assert!(after
        .iter()
        .any(|item| matches!(item, ConversationItem::ToolResult(result)
        if result.control.as_ref().is_some_and(|control| control.consumed))));
    drop(after);
    drop(cell);
    let evidence = scene
        .finish(&[
            "ELICITATION_REVOKE_FIRST",
            "ELICITATION_REVOKED_ANSWER",
            "ELICITATION_RETRY_AFTER_REVOKE",
        ])
        .await;
    assert!(evidence
        .model_inputs
        .last()
        .is_some_and(|input| input.contains("ELICITATION_RETRY_AFTER_REVOKE")));
}

pub async fn v2_revocation_after_guard_before_rename_keeps_the_question_retryable() {
    let mut scene = Scene::start(
        ProtocolFlavor::V2,
        json!({"elicitation":{}}),
        false,
        "accept",
        false,
    )
    .await;
    let (first_id, first_start) = scene.prompt("ELICITATION_REVOKE_FIRST").await;
    assert_eq!(
        scene.terminal(&first_id, first_start).await.reason(),
        "end_turn"
    );
    let cell = scene
        .rig
        .gateway()
        .lifecycle()
        .session(&scene.session)
        .unwrap();
    let path = cell.handle().session_path();
    let gate = chat::arm_writer_pause_for_test(&path, chat::WriterPause::RewriteAfterPrecondition);
    struct ReleaseOnDrop<'a>(&'a chat::WriterPauseGate);
    impl Drop for ReleaseOnDrop<'_> {
        fn drop(&mut self) {
            self.0.release();
        }
    }
    let _release = ReleaseOnDrop(&gate);
    let (answer_id, answer_start) = scene.prompt("ELICITATION_REVOKED_ANSWER").await;
    tokio::time::timeout(WAIT, gate.wait_entered())
        .await
        .expect("actual answer rewrite reaches the commit gate");
    scene
        .rig
        .gateway()
        .catalog()
        .set_provider_disabled("local", true);
    gate.release();
    let refused = scene.terminal(&answer_id, answer_start).await;
    assert_eq!(refused.reason(), "error");
    assert_eq!(
        scene
            .probe()
            .submits
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    let pending = cell.handle().items().await.unwrap();
    assert!(
        pending
            .iter()
            .any(|item| matches!(item, ConversationItem::ToolResult(result)
        if result.control.as_ref().is_some_and(|control| !control.consumed))),
        "a revoked answer must not consume the pending question"
    );
    let rejected_id = refused.reply["result"]["messageId"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        pending
            .iter()
            .filter(|item| matches!(item, ConversationItem::User(user)
        if user.client_message.as_ref().is_some_and(|meta| meta.message_id == rejected_id)))
            .count(),
        1,
        "the actual accepted user message remains durable once"
    );
    drop(pending);
    assert!(!frames(&scene.rig.trace().frames[answer_start..])
        .iter()
        .any(|frame| frame["method"] == "session/update"
            && frame["params"]["update"]["sessionUpdate"] == "state_update"
            && frame["params"]["update"]["state"] == "running"));
    scene
        .rig
        .gateway()
        .catalog()
        .set_provider_disabled("local", false);
    let (retry_id, retry_start) = scene.prompt("ELICITATION_RETRY_AFTER_REVOKE").await;
    let retried = scene.terminal(&retry_id, retry_start).await;
    assert_eq!(retried.reason(), "end_turn");
    assert_eq!(
        scene
            .probe()
            .submits
            .load(std::sync::atomic::Ordering::SeqCst),
        2
    );
    let after = cell.handle().items().await.unwrap();
    assert!(after
        .iter()
        .any(|item| matches!(item, ConversationItem::ToolResult(result)
        if result.control.as_ref().is_some_and(|control| control.consumed))));
    drop(after);
    drop(cell);
    let evidence = scene
        .finish(&[
            "ELICITATION_REVOKE_FIRST",
            "ELICITATION_REVOKED_ANSWER",
            "ELICITATION_RETRY_AFTER_REVOKE",
        ])
        .await;
    assert!(evidence
        .model_inputs
        .last()
        .is_some_and(|input| input.contains("ELICITATION_RETRY_AFTER_REVOKE")));
}

pub async fn v2_revocation_after_turn_admission_keeps_the_started_turn() {
    let mut scene = Scene::start(
        ProtocolFlavor::V2,
        json!({"elicitation":{}}),
        false,
        "accept",
        false,
    )
    .await;
    let (first_id, first_start) = scene.prompt("ELICITATION_CLAIM_FIRST").await;
    assert_eq!(
        scene.terminal(&first_id, first_start).await.reason(),
        "end_turn"
    );
    let cell = scene
        .rig
        .gateway()
        .lifecycle()
        .session(&scene.session)
        .unwrap();
    let path = cell.handle().session_path();
    let gate = chat::arm_writer_pause_for_test(&path, chat::WriterPause::RewriteAfterAdmission);
    struct ReleaseOnDrop<'a>(&'a chat::WriterPauseGate);
    impl Drop for ReleaseOnDrop<'_> {
        fn drop(&mut self) {
            self.0.release();
        }
    }
    let _release = ReleaseOnDrop(&gate);
    let (answer_id, answer_start) = scene.prompt("ELICITATION_ALREADY_ADMITTED").await;
    tokio::time::timeout(WAIT, gate.wait_entered())
        .await
        .expect("actual turn admission before rewrite");
    scene
        .rig
        .gateway()
        .catalog()
        .set_provider_disabled("local", true);
    gate.release();
    let completed = scene.terminal(&answer_id, answer_start).await;
    assert_eq!(
        completed.reason(),
        "end_turn",
        "a turn admitted before revocation may finish"
    );
    assert_eq!(
        scene
            .probe()
            .submits
            .load(std::sync::atomic::Ordering::SeqCst),
        2
    );
    let history = cell.handle().items().await.unwrap();
    assert!(history
        .iter()
        .any(|item| matches!(item, ConversationItem::ToolResult(result)
        if result.control.as_ref().is_some_and(|control| control.consumed))));
    drop(history);
    drop(cell);
    scene
        .rig
        .gateway()
        .catalog()
        .set_provider_disabled("local", false);
    let evidence = scene
        .finish(&["ELICITATION_CLAIM_FIRST", "ELICITATION_ALREADY_ADMITTED"])
        .await;
    assert!(evidence
        .model_inputs
        .last()
        .is_some_and(|input| input.contains("ELICITATION_ALREADY_ADMITTED")));
}

pub async fn v2_waiting_writer_preparation_failure_preserves_accepted_message_and_retry() {
    let mut scene = Scene::start(
        ProtocolFlavor::V2,
        json!({"elicitation":{}}),
        false,
        "accept",
        false,
    )
    .await;
    let (first_id, first_start) = scene.prompt("ELICITATION_PREOPEN_FIRST").await;
    assert_eq!(
        scene.terminal(&first_id, first_start).await.reason(),
        "end_turn"
    );
    let cell = scene
        .rig
        .gateway()
        .lifecycle()
        .session(&scene.session)
        .unwrap();
    let path = cell.handle().session_path();
    chat::persist_fault::fail_waiting_preopen_for(path);
    let (answer_id, answer_start) = scene.prompt("ELICITATION_PREOPEN_FAILED").await;
    let failed = scene.terminal(&answer_id, answer_start).await;
    assert_eq!(failed.reason(), "error");
    assert_eq!(
        scene
            .probe()
            .submits
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    let accepted_id = failed.reply["result"]["messageId"]
        .as_str()
        .unwrap()
        .to_owned();
    let history = cell.handle().items().await.unwrap();
    assert!(history
        .iter()
        .any(|item| matches!(item, ConversationItem::ToolResult(result)
        if result.control.as_ref().is_some_and(|control| !control.consumed))));
    assert_eq!(
        history
            .iter()
            .filter(|item| matches!(item, ConversationItem::User(user)
        if user.client_message.as_ref().is_some_and(|meta| meta.message_id == accepted_id)))
            .count(),
        1
    );
    drop(history);
    assert!(!frames(&scene.rig.trace().frames[answer_start..])
        .iter()
        .any(|frame| frame["method"] == "session/update"
            && frame["params"]["update"]["sessionUpdate"] == "state_update"
            && frame["params"]["update"]["state"] == "running"));
    let (retry_id, retry_start) = scene.prompt("ELICITATION_PREOPEN_RETRY").await;
    assert_eq!(
        scene.terminal(&retry_id, retry_start).await.reason(),
        "end_turn"
    );
    assert_eq!(
        scene
            .probe()
            .submits
            .load(std::sync::atomic::Ordering::SeqCst),
        2
    );
    drop(cell);
    let evidence = scene
        .finish(&[
            "ELICITATION_PREOPEN_FIRST",
            "ELICITATION_PREOPEN_FAILED",
            "ELICITATION_PREOPEN_RETRY",
        ])
        .await;
    assert!(evidence
        .model_inputs
        .last()
        .is_some_and(|input| input.contains("ELICITATION_PREOPEN_RETRY")));
}

pub async fn v2_cancel_during_waiting_answer_commit_keeps_question_retryable() {
    let mut scene = Scene::start(
        ProtocolFlavor::V2,
        json!({"elicitation":{}}),
        false,
        "accept",
        false,
    )
    .await;
    let (first_id, first_start) = scene.prompt("ELICITATION_CANCEL_FIRST").await;
    assert_eq!(
        scene.terminal(&first_id, first_start).await.reason(),
        "end_turn"
    );
    let cell = scene
        .rig
        .gateway()
        .lifecycle()
        .session(&scene.session)
        .unwrap();
    let gate = chat::arm_writer_pause_for_test(
        &cell.handle().session_path(),
        chat::WriterPause::RewriteAfterAdmission,
    );
    struct ReleaseOnDrop<'a>(&'a chat::WriterPauseGate);
    impl Drop for ReleaseOnDrop<'_> {
        fn drop(&mut self) {
            self.0.release();
        }
    }
    let _release = ReleaseOnDrop(&gate);
    let (answer_id, answer_start) = scene.prompt("ELICITATION_CANCELLED_ANSWER").await;
    tokio::time::timeout(WAIT, gate.wait_entered())
        .await
        .expect("waiting answer reaches real commit gate");
    let before = scene.rig.cancel_count();
    scene
        .send(
            json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":scene.session}}),
        )
        .await;
    tokio::time::timeout(WAIT, async {
        while scene.rig.cancel_count() == before
            || !cell.handle().immediate_turn_cancelled_for_test()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("agent cancellation reaches the actual waiting turn before the writer continues");
    gate.release();
    let cancelled = scene.terminal(&answer_id, answer_start).await;
    assert_eq!(
        cancelled.reason(),
        "cancelled",
        "cancellation must settle the accepted message"
    );
    assert_eq!(
        scene
            .probe()
            .submits
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a cancelled answer must not begin another model request"
    );
    let pending = cell.handle().items().await.unwrap();
    assert!(
        pending
            .iter()
            .any(|item| matches!(item, ConversationItem::ToolResult(result)
        if result.control.as_ref().is_some_and(|control| !control.consumed))),
        "a cancellation before durable continuation must leave the question retryable"
    );
    drop(pending);
    let (retry_id, retry_start) = scene.prompt("ELICITATION_CANCEL_RETRY").await;
    assert_eq!(
        scene.terminal(&retry_id, retry_start).await.reason(),
        "end_turn"
    );
    assert_eq!(
        scene
            .probe()
            .submits
            .load(std::sync::atomic::Ordering::SeqCst),
        2
    );
    drop(cell);
    let _ = scene
        .finish(&[
            "ELICITATION_CANCEL_FIRST",
            "ELICITATION_CANCELLED_ANSWER",
            "ELICITATION_CANCEL_RETRY",
        ])
        .await;
}

pub async fn v1_cancel_during_waiting_answer_commit_keeps_question_retryable() {
    let mut scene = Scene::start(
        ProtocolFlavor::V1,
        json!({"elicitation":{}}),
        false,
        "accept",
        false,
    )
    .await;
    let (first_id, first_start) = scene.prompt("ELICITATION_V1_CANCEL_FIRST").await;
    assert_eq!(
        scene.terminal(&first_id, first_start).await.reason(),
        "end_turn"
    );
    let cell = scene
        .rig
        .gateway()
        .lifecycle()
        .session(&scene.session)
        .unwrap();
    let gate = chat::arm_writer_pause_for_test(
        &cell.handle().session_path(),
        chat::WriterPause::RewriteAfterAdmission,
    );
    struct ReleaseOnDrop<'a>(&'a chat::WriterPauseGate);
    impl Drop for ReleaseOnDrop<'_> {
        fn drop(&mut self) {
            self.0.release();
        }
    }
    let _release = ReleaseOnDrop(&gate);
    let (answer_id, answer_start) = scene.prompt("ELICITATION_V1_CANCELLED_ANSWER").await;
    tokio::time::timeout(WAIT, gate.wait_entered())
        .await
        .expect("v1 waiting answer reaches real commit gate");
    let before = scene.rig.cancel_count();
    scene
        .send(
            json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":scene.session}}),
        )
        .await;
    tokio::time::timeout(WAIT, async {
        while scene.rig.cancel_count() == before
            || !cell.handle().immediate_turn_cancelled_for_test()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("v1 cancellation reaches the waiting turn");
    gate.release();
    let cancelled = scene.terminal(&answer_id, answer_start).await;
    assert_eq!(cancelled.reason(), "cancelled");
    assert_eq!(
        scene
            .probe()
            .submits
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    let pending = cell.handle().items().await.unwrap();
    assert!(pending
        .iter()
        .any(|item| matches!(item, ConversationItem::ToolResult(result)
        if result.control.as_ref().is_some_and(|control| !control.consumed))));
    drop(pending);
    let (retry_id, retry_start) = scene.prompt("ELICITATION_V1_CANCEL_RETRY").await;
    assert_eq!(
        scene.terminal(&retry_id, retry_start).await.reason(),
        "end_turn"
    );
    assert_eq!(
        scene
            .probe()
            .submits
            .load(std::sync::atomic::Ordering::SeqCst),
        2
    );
    drop(cell);
    let _ = scene
        .finish(&[
            "ELICITATION_V1_CANCEL_FIRST",
            "ELICITATION_V1_CANCELLED_ANSWER",
            "ELICITATION_V1_CANCEL_RETRY",
        ])
        .await;
}

#[cfg(test)]
mod client_flush_cases {
    use crate::common::peer::Peer;
    use futures::FutureExt;
    use serde_json::json;
    use std::io;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::{AsyncReadExt, AsyncWrite};

    #[tokio::test]
    async fn client_flush_capture_rejects_abandoned_write_and_limits() {
        let (client, _server) = tokio::io::duplex(4096);
        let (r, w) = tokio::io::split(client);
        let mut peer = Peer::spawn(r, w);
        peer.send_value(json!({"jsonrpc":"2.0","id":1,"result":{}}))
            .await;
        assert!(peer.strict_sent_frames().is_none());
        let (client, mut server) = tokio::io::duplex(4096);
        let (r, w) = tokio::io::split(client);
        let mut peer = Peer::spawn(r, w);
        peer.capture_sent_frames();
        let frame = json!({"jsonrpc":"2.0","id":77,"result":{}});
        assert!(peer.send_value(frame.clone()).now_or_never().is_none());
        let mut byte = [0; 1];
        server.read_exact(&mut byte).await.unwrap();
        assert_eq!(byte[0], b'{');
        assert!(peer.strict_sent_frames().is_none());
        peer.send_value(frame).await;
        assert!(peer.strict_sent_frames().is_none());

        let (client, _server) = tokio::io::duplex(2 * 1024 * 1024);
        let (r, w) = tokio::io::split(client);
        let mut peer = Peer::spawn(r, w);
        peer.capture_sent_frames();
        peer.write_raw(&vec![b'x'; 1_048_577]).await;
        assert!(peer.strict_sent_frames().is_none());
    }

    #[tokio::test]
    async fn client_flush_capture_requires_one_physical_ndjson_line() {
        let cases: &[(&str, &[u8], bool)] = &[
            ("split object", b"{\n}\n", false),
            ("leading blank line", b"\n{}\n", false),
            ("trailing blank line", b"{}\n\n", false),
            ("two records", b"{}\n{}\n", false),
            ("embedded CR", b"{\r}\n", false),
            ("blank line", b" \t\r\n", false),
            ("missing LF", b"{}", false),
            ("LF", b"{}\n", true),
            ("CRLF", b"{}\r\n", true),
            ("escaped payload newline", b"{\"s\":\"\\n\"}\n", true),
        ];
        let mut mismatches = Vec::new();
        for &(label, bytes, accepted) in cases {
            let (client, _server) = tokio::io::duplex(256);
            let (r, w) = tokio::io::split(client);
            let mut peer = Peer::spawn(r, w);
            peer.capture_sent_frames();
            peer.write_raw(bytes).await;
            let captured = peer.strict_sent_frames().is_some();
            if captured != accepted {
                mismatches.push((label, captured));
            }
            peer.send_value(json!({"id":2,"result":{}})).await;
            if peer.strict_sent_frames().is_some() != accepted {
                mismatches.push((label, !accepted));
            }
        }
        assert!(mismatches.is_empty(), "{mismatches:?}");
    }

    #[tokio::test]
    async fn client_flush_capture_retains_observed_reply_order() {
        use tokio::io::AsyncWriteExt;
        async fn exchange(
            preemptive: bool,
        ) -> (
            Vec<serde_json::Value>,
            Vec<serde_json::Value>,
            Option<usize>,
        ) {
            let (client, mut server) = tokio::io::duplex(4096);
            let (r, w) = tokio::io::split(client);
            let mut peer = Peer::spawn(r, w);
            peer.capture_sent_frames();
            let reply = json!({"jsonrpc":"2.0","id":7,"result":{"action":"accept"}});
            server.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"elicitation/create\",\"params\":{}}\n").await.unwrap();
            if preemptive {
                peer.send_value(reply.clone()).await;
            }
            peer.collect().await;
            if !preemptive {
                peer.send_value(reply).await;
            }
            peer.try_shutdown().await.unwrap();
            assert!(peer.sealed_dispatch_counts().is_none());
            server.shutdown().await.unwrap();
            peer.collect().await;
            assert!(peer.observed_clean_eof());
            (
                peer.strict_sent_frames().unwrap(),
                peer.trace().frames.clone(),
                peer.sealed_dispatch_counts()
                    .and_then(|v| v.first())
                    .copied(),
            )
        }
        let after_receive = exchange(false).await;
        let before_dispatch = exchange(true).await;
        assert_eq!(after_receive.0, before_dispatch.0);
        assert_eq!(after_receive.1, before_dispatch.1);
        assert_eq!((after_receive.2, before_dispatch.2), (Some(0), Some(1)));
    }

    #[tokio::test]
    async fn client_flush_capture_rejects_write_failure_or_incomplete_eof() {
        use tokio::io::AsyncWriteExt;
        let (client, server) = tokio::io::duplex(64);
        let (r, w) = tokio::io::split(client);
        let mut peer = Peer::spawn(r, w);
        peer.capture_sent_frames();
        drop(server);
        let failed = std::panic::AssertUnwindSafe(peer.write_raw(b"{}\n"))
            .catch_unwind()
            .await;
        assert!(failed.is_err());
        let _ = peer.try_shutdown().await;
        peer.collect().await;
        assert!(peer.sealed_dispatch_counts().is_none());
        for bytes in [b"{}".as_slice(), b"\n{}\n".as_slice(), b"{\r}\n".as_slice()] {
            let (client, mut server) = tokio::io::duplex(64);
            let (r, w) = tokio::io::split(client);
            let mut peer = Peer::spawn(r, w);
            peer.capture_sent_frames();
            peer.try_shutdown().await.unwrap();
            server.write_all(bytes).await.unwrap();
            server.shutdown().await.unwrap();
            peer.collect().await;
            assert!(peer.sealed_dispatch_counts().is_none());
        }
    }

    #[tokio::test]
    async fn client_flush_capture_preserves_legacy_blank_and_raw_observations() {
        use tokio::io::AsyncWriteExt;
        for capture in [false, true] {
            let (client, mut server) = tokio::io::duplex(256);
            let (r, w) = tokio::io::split(client);
            let mut peer = Peer::spawn(r, w);
            if capture {
                peer.capture_sent_frames();
            }
            peer.write_raw(b"{\n}\n").await;
            peer.try_shutdown().await.unwrap();
            server.write_all(b"\n{}\n").await.unwrap();
            server.shutdown().await.unwrap();
            peer.collect().await;
            assert_eq!(peer.sole_sent_frame(), Some(b"{\n}\n".as_slice()));
            assert_eq!(
                peer.captured_sent_frames(),
                capture.then(|| vec![json!({})])
            );
            assert!(peer.observed_complete_frames());
            assert!(peer.strict_sent_frames().is_none());
            assert!(peer.sealed_dispatch_counts().is_none());
        }
    }

    struct FailedFlush;
    impl AsyncWrite for FailedFlush {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Err(io::Error::other("controlled client flush failure")))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn client_flush_capture_rejects_failed_flush() {
        let (client, _server) = tokio::io::duplex(128);
        let (r, _) = tokio::io::split(client);
        let mut peer = Peer::spawn(r, FailedFlush);
        peer.capture_sent_frames();
        let result = std::panic::AssertUnwindSafe(peer.write_raw(b"{}\n"))
            .catch_unwind()
            .await;
        assert!(result.is_err());
        assert!(peer.strict_sent_frames().is_none());
    }
}
