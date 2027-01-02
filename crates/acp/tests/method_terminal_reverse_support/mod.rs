//! Client process fixture for the real Gateway terminal path, not direct peer.request.
//! Each reply uses an actual received typed ID and an actual OS child/output/status.
//! Client-owned process records are removed only after wait() reaps them; immutable
//! tombstones permit idempotent cleanup of that same already-exited terminal ID.
//! Remote standard terminal mode intentionally has no private state/helper claim.
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use acp::{ProtocolFlavor, ServerLimits, SessionStorageLayout, ShellSessionFactory};
use agent_client_protocol::JsonRpcMessage;
use agent_client_protocol_schema::v1;
use protocol::{
    ConversationItem, ConversationResponse, InvocationOutcome, StopReason, ToolCall, ToolResultItem,
};
use sampler::{EndpointUpdate, SamplingEvent, ScriptedProbe, ScriptedResponse};
use serde_json::{json, Value};
use tokio::process::{Child, Command};

use crate::common::runtime::AcpTestRig;
use crate::method_executor::{await_response_written, Direction, RpcId, RpcLedger};
const WAIT: Duration = Duration::from_secs(10);
const BLOCKED: &str = "printf BLOCKED_PROCESS_STARTED > terminal-started.ran; read -r blocked; printf SHOULD_NOT_RUN > forbidden-after-cancel.ran";

struct Process {
    child: Child,
    output: PathBuf,
    status: Option<ExitStatus>,
}
impl Process {
    fn poll(&mut self) {
        if self.status.is_none() {
            self.status = self.child.try_wait().expect("actual client try_wait");
        }
    }
    async fn stop(&mut self) {
        self.poll();
        if self.status.is_none() {
            self.child
                .start_kill()
                .expect("kill the actual owned child");
            self.status = Some(
                tokio::time::timeout(WAIT, self.child.wait())
                    .await
                    .expect("killed child stop confirmation")
                    .expect("actual child reaped"),
            );
        }
    }
    fn output(&self) -> String {
        std::fs::read_to_string(&self.output).expect("actual captured OS output")
    }
}

struct Scene {
    rig: AcpTestRig,
    enabled: bool,
    subagents: bool,
    session: String,
    probes: Arc<Mutex<Vec<ScriptedProbe>>>,
    output_home: tempfile::TempDir,
    active: BTreeMap<String, Process>,
    audits: BTreeMap<String, Value>,
    processed: BTreeSet<String>,
    held_create: Vec<(Value, String)>,
    pending_wait: Vec<Value>,
    hold_create: bool,
    sequence: i64,
    received: usize,
    ledger: RpcLedger,
    sent: Vec<Value>,
    response_written: Vec<Value>,
    method_counts: BTreeMap<String, usize>,
}
struct Evidence {
    result: ToolResultItem,
    audits: BTreeMap<String, Value>,
    methods: BTreeMap<String, usize>,
    files: BTreeMap<String, Option<String>>,
    terminal_refs: Vec<String>,
    first_reference_frame: Option<usize>,
    first_release_frame: Option<usize>,
}

impl Scene {
    async fn start(enabled: bool, command: &str, hold_create: bool) -> Self {
        Self::start_with_gate(enabled, command, hold_create, None).await
    }
    async fn start_with_gate(
        enabled: bool,
        command: &str,
        hold_create: bool,
        gate: Option<Arc<crate::common::write_gate::FinalGate>>,
    ) -> Self {
        Self::start_with_script(enabled, vec![bash(command), done()], hold_create, gate).await
    }
    async fn start_with_script(
        enabled: bool,
        responses: Vec<ScriptedResponse>,
        hold_create: bool,
        gate: Option<Arc<crate::common::write_gate::FinalGate>>,
    ) -> Self {
        Self::start_with_child_script(enabled, responses, None, hold_create, gate).await
    }
    async fn start_with_child_script(
        enabled: bool,
        responses: Vec<ScriptedResponse>,
        child_responses: Option<Vec<ScriptedResponse>>,
        hold_create: bool,
        gate: Option<Arc<crate::common::write_gate::FinalGate>>,
    ) -> Self {
        Self::start_with_child_options(enabled, responses, child_responses, hold_create, gate, true)
            .await
    }
    async fn start_with_child_options(
        enabled: bool,
        responses: Vec<ScriptedResponse>,
        child_responses: Option<Vec<ScriptedResponse>>,
        hold_create: bool,
        gate: Option<Arc<crate::common::write_gate::FinalGate>>,
        advertise_subagents: bool,
    ) -> Self {
        Self::start_with_limits(
            enabled,
            responses,
            child_responses,
            hold_create,
            gate,
            advertise_subagents,
            ServerLimits::default(),
        )
        .await
    }
    async fn start_with_limits(
        enabled: bool,
        responses: Vec<ScriptedResponse>,
        child_responses: Option<Vec<ScriptedResponse>>,
        hold_create: bool,
        gate: Option<Arc<crate::common::write_gate::FinalGate>>,
        advertise_subagents: bool,
        limits: ServerLimits,
    ) -> Self {
        let subagents = child_responses.is_some() && advertise_subagents;
        let home = tempfile::tempdir().unwrap();
        let script = Arc::new(Mutex::new(Some(responses)));
        let probes = Arc::new(Mutex::new(Vec::new()));
        let observed = probes.clone();
        let mut factory = ShellSessionFactory::new(SessionStorageLayout {
            root: home.path().into(),
        })
        .with_route(route())
        .with_sampler_factory(move || {
            let (sampler, probe) =
                sampler::scripted_handle(script.lock().unwrap().take().expect("one root session"));
            observed.lock().unwrap().push(probe);
            sampler
        });
        if let Some(responses) = child_responses {
            let child_script = Arc::new(Mutex::new(Some(responses)));
            factory = factory
                .with_subagents()
                .with_child_sampler_factory(move |_| {
                    sampler::scripted_handle(
                        child_script.lock().unwrap().take().expect("one real child"),
                    )
                    .0
                });
        }
        // Client-terminal cases exercise the remote standard argv path. The
        // omitted-capability case instead tests a shared native workspace.
        let namespace = if enabled { "remote" } else { "native" };
        let rig = AcpTestRig::start_with_write_gate(
            ProtocolFlavor::V1,
            limits,
            Arc::new(factory),
            home,
            namespace,
            gate,
        )
        .await;
        let mut scene = Self {
            rig,
            enabled,
            subagents,
            session: String::new(),
            probes,
            output_home: tempfile::tempdir().unwrap(),
            active: BTreeMap::new(),
            audits: BTreeMap::new(),
            processed: BTreeSet::new(),
            held_create: Vec::new(),
            pending_wait: Vec::new(),
            hold_create,
            sequence: 0,
            received: 0,
            ledger: RpcLedger::default(),
            sent: Vec::new(),
            response_written: Vec::new(),
            method_counts: BTreeMap::new(),
        };
        let mut capabilities = json!({"terminal":enabled});
        if subagents {
            capabilities["subagents"] = json!({});
        }
        let init = scene.call("initialize",json!({"protocolVersion":1,"clientInfo":{"name":"real-terminal-methods","version":"1"},"clientCapabilities":capabilities})).await;
        assert_eq!(init["result"]["protocolVersion"], 1);
        assert_eq!(scene.rig.observed_capabilities()["terminal"], enabled);
        let opened = scene
            .call(
                "session/new",
                json!({"cwd":scene.rig.cwd(),"mcpServers":[]}),
            )
            .await;
        scene.session = opened["result"]["sessionId"]
            .as_str()
            .expect("actual session ID")
            .into();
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
    async fn reply(&mut self, request: &Value, result: Value) {
        self.send(json!({"jsonrpc":"2.0","id":request.get("id").expect("captured typed ID"),"result":result})).await;
    }
    fn probe(&self) -> ScriptedProbe {
        let probes = self.probes.lock().unwrap();
        assert_eq!(probes.len(), 1);
        probes[0].clone()
    }
    async fn create(&mut self, request: &Value) {
        let params = &request["params"];
        let terminal = format!("actual-client-process-{}", self.audits.len() + 1);
        let output = self.output_home.path().join(format!("{terminal}.output"));
        let file = std::fs::File::create(&output).unwrap();
        let mut command = Command::new(params["command"].as_str().expect("actual command"));
        let args = params["args"]
            .as_array()
            .expect("actual argv")
            .iter()
            .map(|arg| arg.as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(params["command"], "/bin/bash");
        assert_eq!(
            args.first().map(String::as_str),
            Some("-c"),
            "remote standard argv, not an agent-local script"
        );
        assert_eq!(args.len(), 2);
        let cwd = PathBuf::from(params["cwd"].as_str().expect("actual client cwd"));
        assert_eq!(
            std::fs::canonicalize(&cwd).unwrap(),
            std::fs::canonicalize(self.rig.cwd()).unwrap()
        );
        command
            .args(&args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::from(file.try_clone().unwrap()))
            .stderr(Stdio::from(file))
            .kill_on_drop(true);
        // All fixture commands use shell builtins only. stdin remains open and
        // unwritten, so the cancellation command blocks in read, without a sleep
        // descendant or fabricated process-running flag.
        let child = command.spawn().expect("actual client OS process spawn");
        let pid = child.id().expect("actual child PID");
        self.audits.insert(terminal.clone(),json!({"terminalId":terminal,"pid":pid,"createRequest":request,"killRequests":0,"releaseRequests":0,"reaped":false}));
        self.active.insert(
            terminal.clone(),
            Process {
                child,
                output,
                status: None,
            },
        );
        if self.hold_create {
            self.held_create.push((request.clone(), terminal));
        } else {
            self.reply(
                request,
                serde_json::to_value(v1::CreateTerminalResponse::new(terminal)).unwrap(),
            )
            .await;
        }
    }
    fn poll_children(&mut self) {
        for process in self.active.values_mut() {
            process.poll();
        }
    }
    async fn service(&mut self) {
        self.poll_children();
        let requests = frames(&self.rig.trace().frames)
            .into_iter()
            .filter(|frame| frame.get("method").is_some() && frame.get("id").is_some())
            .cloned()
            .collect::<Vec<_>>();
        for request in requests {
            let typed: v1::RequestId =
                serde_json::from_value(request["id"].clone()).expect("real SDK request ID");
            if !self
                .processed
                .insert(serde_json::to_string(&typed).unwrap())
            {
                continue;
            }
            let method = request["method"].as_str().unwrap();
            let params = &request["params"];
            v1::AgentRequest::parse_message(method, params)
                .expect("official v1 client method schema");
            let known_child = self.subagents
                && frames(&self.rig.trace().frames).iter().any(|frame| {
                    frame["method"] == "session/update"
                        && frame["params"]["sessionId"] == self.session
                        && frame["params"]["update"]["sessionUpdate"] == "subagent_update"
                        && frame["params"]["update"]["sessionId"] == params["sessionId"]
                });
            assert!(
                params["sessionId"] == self.session || known_child,
                "reverse request must belong to root or a previously announced child: {request}"
            );
            assert!(
                self.rig.pending_reverse_requests() >= 1,
                "actual physical request retains a reverse owner: {request}"
            );
            *self.method_counts.entry(method.into()).or_default() += 1;
            if method == "session/request_permission" {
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
                continue;
            }
            assert!(
                self.enabled,
                "omitted terminal capability must never call {method}"
            );
            if method.starts_with("terminal/") && method != "terminal/create" {
                let terminal = params["terminalId"].as_str().unwrap();
                let audit = self
                    .audits
                    .get(terminal)
                    .expect("terminal belongs to a created process");
                assert_eq!(params["sessionId"], audit["createRequest"]["params"]["sessionId"],
                    "terminal operations must use the same client session that created the terminal");
            }
            match method {
                "terminal/create" => self.create(&request).await,
                "terminal/wait_for_exit" => {
                    self.pending_wait.push(request);
                }
                "terminal/output" => {
                    let terminal = params["terminalId"].as_str().unwrap();
                    let process = self
                        .active
                        .get(terminal)
                        .expect("output belongs to an unreleased real terminal");
                    let mut result = json!({"output":process.output(),"truncated":false});
                    if let Some(status) = process.status {
                        result["exitStatus"] = exit_status(status);
                    }
                    let parsed: v1::TerminalOutputResponse =
                        serde_json::from_value(result).unwrap();
                    self.reply(&request, serde_json::to_value(parsed).unwrap())
                        .await;
                }
                "terminal/kill" => {
                    let terminal = params["terminalId"].as_str().unwrap();
                    let audit = self
                        .audits
                        .get_mut(terminal)
                        .expect("same created terminal ID");
                    audit["killRequests"] = json!(audit["killRequests"].as_u64().unwrap() + 1);
                    if let Some(process) = self.active.get_mut(terminal) {
                        process.stop().await;
                        audit["reaped"] = true.into();
                        audit["exit"] = exit_status(process.status.unwrap());
                    } else {
                        panic!("terminal/kill must not target a released terminal");
                    }
                    self.reply(
                        &request,
                        serde_json::to_value(v1::KillTerminalResponse::new()).unwrap(),
                    )
                    .await;
                }
                "terminal/release" => {
                    let terminal = params["terminalId"].as_str().unwrap();
                    let mut process = self
                        .active
                        .remove(terminal)
                        .expect("release actual owner exactly once");
                    process.poll();
                    let was_running = process.status.is_none();
                    process.stop().await;
                    let audit = self.audits.get_mut(terminal).unwrap();
                    audit["releaseRequests"] =
                        json!(audit["releaseRequests"].as_u64().unwrap() + 1);
                    audit["releaseWhileRunning"] = was_running.into();
                    audit["reaped"] = true.into();
                    audit["exit"] = exit_status(process.status.unwrap());
                    audit["cachedOutputBeforeRelease"] = process.output().into();
                    drop(process); // OS status confirmed before actual client owner drops.
                    self.reply(
                        &request,
                        serde_json::to_value(v1::ReleaseTerminalResponse::new()).unwrap(),
                    )
                    .await;
                }
                other => panic!("unexpected reverse method {other}: {request}"),
            }
        }
        if !self.hold_create {
            for (request, terminal) in std::mem::take(&mut self.held_create) {
                self.reply(
                    &request,
                    serde_json::to_value(v1::CreateTerminalResponse::new(terminal)).unwrap(),
                )
                .await;
            }
        }
        self.poll_children();
        let mut waiting = Vec::new();
        for request in std::mem::take(&mut self.pending_wait) {
            let terminal = request["params"]["terminalId"].as_str().unwrap();
            let status = self
                .active
                .get(terminal)
                .and_then(|process| process.status)
                .map(exit_status)
                .or_else(|| {
                    self.audits
                        .get(terminal)
                        .filter(|audit| audit["reaped"] == true)
                        .map(|audit| audit["exit"].clone())
                });
            if let Some(status) = status {
                let parsed: v1::WaitForTerminalExitResponse =
                    serde_json::from_value(status).unwrap();
                self.reply(&request, serde_json::to_value(parsed).unwrap())
                    .await;
            } else {
                waiting.push(request);
            }
        }
        self.pending_wait = waiting;
    }
    async fn pump(&mut self) {
        // Serve reverse requests even while notifications keep arriving. The
        // shared collect helper waits for 200 ms of silence, which can starve
        // a real terminal/create behind an active child event stream.
        // Collected frames are retained in the trace if this poll expires.
        let _ = tokio::time::timeout(Duration::from_millis(10), self.rig.collect()).await;
        self.ingest();
        self.service().await;
    }
    async fn pump_until_reference_blocked(&mut self, entered: &tokio::sync::Notify) {
        use futures::FutureExt;
        // service() claims each reverse request once. The test peer yields
        // between halves of a reply, so racing pump() against the writer
        // notification can discard the second half of terminal/wait_for_exit.
        // Check the notification only between complete service passes.
        let blocked = entered.notified();
        tokio::pin!(blocked);
        tokio::time::timeout(WAIT, async {
            while blocked.as_mut().now_or_never().is_none() {
                self.pump().await;
            }
        })
        .await
        .expect("actual terminal reference reaches the paused physical writer");
    }

    async fn until(&mut self, label: &str, predicate: impl Fn(&Self) -> bool) {
        let result = tokio::time::timeout(WAIT, async {
            loop {
                if predicate(self) {
                    break;
                }
                self.pump().await;
                if self.rig.trace().closed && !predicate(self) {
                    let trace = self.rig.trace();
                    let summary: Vec<_> = frames(&trace.frames).iter().map(|frame| json!({
                        "method":frame.get("method"),"id":frame.get("id"),"error":frame.get("error")
                    })).collect();
                    panic!(
                        "EOF before {label}; frames={summary:?}; terminalAudits={:?}",
                        self.audits
                    );
                }
            }
        })
        .await;
        assert!(
            result.is_ok(),
            "stage={label} trace={} audits={}",
            json!(self.rig.trace().frames),
            json!(self.audits)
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
        self.until("actual typed response", |scene| {
            frames(&scene.rig.trace().frames).iter().any(|frame| {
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
            .unwrap_or_else(|error| {
                panic!("typed={id:?} response={response} actual SDK Written={error:?}")
            });
        let typed: v1::RequestId = serde_json::from_value(id.value()).unwrap();
        let key = agent_client_protocol::response_admit_key(&typed);
        let control = self.rig.gateway().control();
        let ticket = control.admitted_response(&key).unwrap();
        self.response_written.push(json!({"id":id.value(),"sdkKey":key,"ticket":ticket.id,"flush":control.ticket_flush(ticket).expect("real response flush")}));
        response
    }
    async fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.begin(method, params).await;
        self.response(&id).await
    }
    async fn begin_prompt(&mut self, text: &str) -> RpcId {
        self.begin(
            "session/prompt",
            json!({"sessionId":self.session,"prompt":[{"type":"text","text":text}]}),
        )
        .await
    }
    async fn cancel(&mut self) {
        self.send(
            json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":self.session}}),
        )
        .await;
    }
    async fn finish(mut self, expected_bodies: &[&str]) -> Evidence {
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
                ConversationItem::ToolResult(result) if result.tool_call_id == "terminal-bash" => {
                    Some(result.clone())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(results.len(), 1, "actual native tool result");
        let result = results[0].clone();
        let consumed = self.probe().requests.lock().unwrap().iter().any(|request|request.items.iter().any(|row|matches!(row,ConversationItem::ToolResult(observed) if observed.tool_call_id==result.tool_call_id && observed.content==result.content)));
        let path = cell.handle().session_path();
        let display_id = actual_display_id(&path, "terminal-bash");
        drop(history);
        drop(cell);
        let closed = self
            .call("session/close", json!({"sessionId":self.session}))
            .await;
        assert!(closed.get("result").is_some(), "{closed}");
        self.until(
            "actual child, resource and pending reverse retirement",
            |scene| {
                scene.active.is_empty()
                    && scene.rig.pending_reverse_requests() == 0
                    && scene.rig.gateway().lifecycle().registry().live_count() == 0
            },
        )
        .await;
        assert!(self.held_create.is_empty() && self.pending_wait.is_empty());
        assert_eq!(self.rig.session_count(), 0);
        let jsonl = std::fs::read_to_string(path).unwrap();
        let rows = jsonl
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        let stored = rows
            .iter()
            .filter(|row| row["type"] == "tool_result" && row["tool_call_id"] == "terminal-bash")
            .collect::<Vec<_>>();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0]["content"], result.content);
        assert_eq!(stored[0]["ok"], serde_json::to_value(result.ok).unwrap());
        assert_eq!(
            stored[0]["outcome"],
            serde_json::to_value(result.outcome).unwrap()
        );
        for body in expected_bodies {
            assert_eq!(
                rows.iter()
                    .filter(|row| row["type"] == "user" && row["content"] == *body)
                    .count(),
                1
            );
        }
        let terminal_refs = frames(&self.rig.trace().frames)
            .into_iter()
            .filter(|frame| {
                frame["method"] == "session/update" && frame["params"]["sessionId"] == self.session
            })
            .flat_map(|frame| {
                frame["params"]["update"]["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
            })
            .filter(|content| content["type"] == "terminal")
            .map(|content| content["terminalId"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        let first_release_frame = frames(&self.rig.trace().frames).iter().position(|frame| {
            frame["method"] == "terminal/release"
                && frame["params"]["sessionId"] == self.session
                && frame["params"]["terminalId"]
                    .as_str()
                    .is_some_and(|id| self.audits.contains_key(id))
        });
        let first_reference_frame = frames(&self.rig.trace().frames).iter().position(|frame| {
            frame["method"] == "session/update"
                && frame["params"]["sessionId"] == self.session
                && frame["params"]["update"]["toolCallId"] == display_id
                && frame["params"]["update"]["content"]
                    .as_array()
                    .is_some_and(|content| {
                        content.iter().any(|item| {
                            item["type"] == "terminal"
                                && item["terminalId"]
                                    .as_str()
                                    .is_some_and(|id| self.audits.contains_key(id))
                        })
                    })
        });
        let files = [
            "terminal-success.ran",
            "terminal-failure.ran",
            "terminal-started.ran",
            "forbidden-after-cancel.ran",
            "native-terminal.ran",
        ]
        .into_iter()
        .map(|name| {
            (
                name.into(),
                match std::fs::read_to_string(self.rig.cwd().join(name)) {
                    Ok(content) => Some(content),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                    Err(error) => panic!("cannot inspect real side effect {name}: {error}"),
                },
            )
        })
        .collect::<BTreeMap<String, Option<String>>>();
        self.rig.close_client().await;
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
            .expect("SDK transport stop");
        assert_eq!(
            termination,
            agent_client_protocol::TransportTermination::Closed
        );
        self.ledger.validate().unwrap();
        println!(
            "UNREGISTERED_TERMINAL_REVERSE_EVIDENCE={}",
            json!({
                "version":1,"terminalCapability":self.enabled,"connection":format!("{:?}",self.rig.gateway().connection_id()),"sessionId":self.session,
                "clientToAgent":self.sent,"agentToClient":self.rig.trace().frames,"ordinaryResponseWritten":self.response_written,
                "actualMethods":self.method_counts,"processAudits":self.audits,
            "nativeToolCallId":"terminal-bash","wireToolDisplayId":display_id,"firstSameTerminalReferenceFrame":first_reference_frame,"firstTerminalReleaseFrame":first_release_frame,"fileEffects":files,"nativeResult":result,"consumedByFollowingSampler":consumed,"jsonlRows":rows,
                "liveClientChildren":self.active.len(),"liveRegistryResources":self.rig.gateway().lifecycle().registry().live_count(),"pendingReverseRequests":self.rig.pending_reverse_requests(),
                "matrixComplete":false,"openDimensions":["formalObservedRegistration","reverseExactFlush","protocolRpcErrors","commandTimeout","background","sharedWrapper","remoteHelper","v2McpTerminal","externalIde"]
            })
        );
        assert!(
            consumed,
            "following actual model request must consume the real tool result"
        );
        Evidence {
            result,
            audits: self.audits,
            methods: self.method_counts,
            files,
            terminal_refs,
            first_reference_frame,
            first_release_frame,
        }
    }
}

fn actual_display_id(session: &std::path::Path, provider_call: &str) -> String {
    let mut name = session.file_name().unwrap().to_os_string();
    name.push(".identity");
    let path = session.with_file_name(name);
    let text = std::fs::read_to_string(&path).expect("actual persisted event identity sidecar");
    let matching = text
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|row| row["kind"] == "tool" && row["provider_call_id"] == provider_call)
        .collect::<Vec<_>>();
    assert_eq!(
        matching.len(),
        1,
        "one actual tool occurrence for native call {provider_call} in {}",
        path.display()
    );
    matching[0]["display_id"]
        .as_str()
        .expect("persisted wire display ID")
        .to_owned()
}

fn exit_status(status: ExitStatus) -> Value {
    let mut value = json!({});
    if let Some(code) = status.code() {
        value["exitCode"] = code.into();
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            value["signal"] = signal.to_string().into();
        }
    }
    let parsed: v1::TerminalExitStatus =
        serde_json::from_value(value).expect("actual OS terminal status schema");
    serde_json::to_value(parsed).unwrap()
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
fn bash(command: &str) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(
            "",
            vec![ToolCall {
                id: "terminal-bash".into(),
                name: "bash".into(),
                arguments: json!({"command":command}).to_string(),
            }],
        ),
    }])
}
fn bash_background(command: &str) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(
            "",
            vec![ToolCall {
                id: "terminal-bash".into(),
                name: "bash".into(),
                arguments: json!({"command":command,"block_until_ms":0}).to_string(),
            }],
        ),
    }])
}

fn done() -> ScriptedResponse {
    let mut response = ConversationResponse::assistant("TERMINAL_FOLLOWUP_DONE", vec![]);
    response.stop_reason = Some(StopReason::Stop);
    ScriptedResponse::Events(vec![
        SamplingEvent::TextDelta {
            request_id: String::new(),
            text: "TERMINAL_FOLLOWUP_DONE".into(),
        },
        SamplingEvent::Completed {
            request_id: String::new(),
            response,
        },
    ])
}
fn assert_reaped(evidence: &Evidence, expected_kills: usize) {
    assert_eq!(
        evidence.audits.len(),
        1,
        "one actual client process, no native retry"
    );
    let audit = evidence.audits.values().next().unwrap();
    assert_eq!(audit["reaped"], true);
    assert_eq!(
        audit["killRequests"], expected_kills,
        "kill count must match whether the real process needed cancellation"
    );
    assert_eq!(audit["releaseRequests"], 1);
    assert_eq!(
        audit["releaseWhileRunning"], false,
        "process exit confirmed before release"
    );
    assert_eq!(evidence.methods.get("terminal/create"), Some(&1));
    assert_eq!(evidence.methods.get("terminal/release"), Some(&1));
}

pub async fn completed_process(failed: bool) {
    let command = if failed {
        "printf REAL_FAILURE_FILE > terminal-failure.ran; printf REAL_FAILURE_OUTPUT; exit 7"
    } else {
        "printf REAL_SUCCESS_FILE > terminal-success.ran; printf REAL_STDOUT; printf REAL_STDERR >&2"
    };
    let mut scene = Scene::start(true, command, false).await;
    let id = scene.begin_prompt("REAL_CLIENT_TERMINAL_COMPLETION").await;
    let reply = scene.response(&id).await;
    let evidence = scene.finish(&["REAL_CLIENT_TERMINAL_COMPLETION"]).await;
    assert_eq!(reply["result"]["stopReason"], "end_turn");
    assert_reaped(&evidence, 0);
    assert!(
        evidence
            .methods
            .get("terminal/output")
            .copied()
            .unwrap_or(0)
            >= 1
    );
    assert!(
        evidence
            .methods
            .get("terminal/wait_for_exit")
            .copied()
            .unwrap_or(0)
            >= 1
    );
    let audit = evidence.audits.values().next().unwrap();
    assert_eq!(audit["exit"]["exitCode"], if failed { 7 } else { 0 });
    assert_eq!(evidence.result.ok, Some(!failed));
    assert_eq!(
        evidence.result.outcome,
        Some(if failed {
            InvocationOutcome::Failed
        } else {
            InvocationOutcome::Succeeded
        })
    );
    if failed {
        assert_eq!(
            evidence.files["terminal-failure.ran"].as_deref(),
            Some("REAL_FAILURE_FILE")
        );
        assert!(evidence.result.content.contains("REAL_FAILURE_OUTPUT"));
    } else {
        assert_eq!(
            evidence.files["terminal-success.ran"].as_deref(),
            Some("REAL_SUCCESS_FILE")
        );
        assert!(
            evidence.result.content.contains("REAL_STDOUT")
                && evidence.result.content.contains("REAL_STDERR")
        );
        assert!(
            !evidence.terminal_refs.is_empty(),
            "completed v1 tool retains client terminal reference"
        );
        assert!(evidence
            .terminal_refs
            .iter()
            .all(|id| evidence.audits.contains_key(id)));
        // Locked v1/tool_call.rs requires embedding the actual client terminal
        // before release. Compare complete frames received on this one v1 stream.
        assert!(matches!((evidence.first_reference_frame, evidence.first_release_frame), (Some(reference), Some(release)) if reference < release),
            "same terminal reference must precede physical release request: reference={:?} release={:?}",
            evidence.first_reference_frame, evidence.first_release_frame);
    }
}

pub async fn long_waiting_process_outlives_control_rpc_timeout() {
    use tokio::io::AsyncWriteExt;

    let limits = ServerLimits {
        short_rpc: Duration::from_millis(250),
        ..ServerLimits::default()
    };
    let mut scene = Scene::start_with_limits(
        true,
        vec![
            bash("printf ACTUAL_WAIT_STARTED; read -r ready; printf ACTUAL_WAIT_FINISHED"),
            done(),
        ],
        None,
        false,
        None,
        true,
        limits,
    )
    .await;
    let id = scene.begin_prompt("REAL_LONG_TERMINAL_WAIT").await;
    scene
        .until("real child and terminal wait", |scene| {
            scene.active.len() == 1 && !scene.pending_wait.is_empty()
        })
        .await;
    let until = tokio::time::Instant::now() + Duration::from_millis(500);
    while tokio::time::Instant::now() < until {
        scene.pump().await;
    }
    let process = scene.active.values_mut().next().unwrap();
    process.poll();
    assert!(
        process.status.is_none(),
        "the actual client child is still running"
    );
    assert_eq!(scene.method_counts.get("terminal/kill"), None);
    assert_eq!(scene.method_counts.get("terminal/release"), None);
    process
        .child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"continue\n")
        .await
        .unwrap();
    let response = scene.response(&id).await;
    assert_eq!(response["result"]["stopReason"], "end_turn");
    let evidence = scene.finish(&["REAL_LONG_TERMINAL_WAIT"]).await;
    assert_reaped(&evidence, 0);
    assert_eq!(evidence.result.ok, Some(true));
    assert!(evidence.result.content.contains("ACTUAL_WAIT_FINISHED"));
}

pub async fn cancel_process(late_create: bool) {
    let mut scene = Scene::start(true, BLOCKED, late_create).await;
    let id = scene.begin_prompt("REAL_CLIENT_TERMINAL_CANCEL").await;
    scene
        .until("actual client process is blocked", |scene| {
            scene.active.len() == 1
                && scene
                    .active
                    .values()
                    .all(|process| process.status.is_none())
                && scene.rig.cwd().join("terminal-started.ran").is_file()
                && if late_create {
                    !scene.held_create.is_empty()
                } else {
                    !scene.pending_wait.is_empty()
                }
        })
        .await;
    assert!(
        scene.rig.gateway().lifecycle().registry().live_count() >= 1,
        "actual pending/create resource registered"
    );
    assert!(scene.rig.pending_reverse_requests() >= 1);
    scene.cancel().await;
    let reply = scene.response(&id).await;
    if late_create {
        // The user RPC can end while actual create ownership and the OS child
        // are retained. Release only the genuine captured create response.
        assert_eq!(scene.active.len(), 1);
        assert!(!scene.held_create.is_empty());
        assert!(scene.rig.pending_reverse_requests() >= 1);
        scene.hold_create = false;
        scene.service().await;
    }
    scene
        .until("cancelled child reaped and terminal released", |scene| {
            scene.active.is_empty() && scene.rig.pending_reverse_requests() == 0
        })
        .await;
    let next=scene.call("session/prompt",json!({"sessionId":scene.session,"prompt":[{"type":"text","text":"TERMINAL_NEXT_REAL_TURN"}]})).await;
    let evidence = scene
        .finish(&["REAL_CLIENT_TERMINAL_CANCEL", "TERMINAL_NEXT_REAL_TURN"])
        .await;
    assert_eq!(reply["result"]["stopReason"], "cancelled");
    assert_eq!(next["result"]["stopReason"], "end_turn");
    assert_reaped(&evidence, 1);
    assert_eq!(
        evidence.audits.values().next().unwrap()["exit"]["signal"],
        "9",
        "actual blocked child must be killed and reaped"
    );
    assert_eq!(
        evidence.files["terminal-started.ran"].as_deref(),
        Some("BLOCKED_PROCESS_STARTED")
    );
    assert!(evidence.files["forbidden-after-cancel.ran"].is_none());
    assert_eq!(evidence.result.ok, Some(false));
    assert_eq!(evidence.result.outcome, Some(InvocationOutcome::Cancelled));
}

pub async fn no_capability() {
    let mut scene = Scene::start(
        false,
        "printf ACTUAL_NATIVE_FILE > native-terminal.ran; printf ACTUAL_NATIVE_OUTPUT",
        false,
    )
    .await;
    let id = scene.begin_prompt("NO_CLIENT_TERMINAL_CAPABILITY").await;
    let reply = scene.response(&id).await;
    let evidence = scene.finish(&["NO_CLIENT_TERMINAL_CAPABILITY"]).await;
    assert_eq!(reply["result"]["stopReason"], "end_turn");
    assert!(evidence.audits.is_empty());
    assert!(
        evidence
            .methods
            .keys()
            .all(|method| !method.starts_with("terminal/")),
        "no omitted terminal method may be sent"
    );
    assert_eq!(
        evidence.files["native-terminal.ran"].as_deref(),
        Some("ACTUAL_NATIVE_FILE")
    );
    assert!(evidence.result.content.contains("ACTUAL_NATIVE_OUTPUT"));
    assert_eq!(evidence.result.ok, Some(true));
    assert_eq!(evidence.result.outcome, Some(InvocationOutcome::Succeeded));
}

fn route() -> shell::RouteSnapshot {
    shell::RouteSnapshot {
        route_name: "local".into(),
        model_id: "terminal-method-fixture".into(),
        endpoint: EndpointUpdate {
            base_url: "http://127.0.0.1:9/v1".into(),
            api_key: None,
            api_backend: protocol::ApiBackend::ChatCompletions,
            auth_scheme: protocol::AuthScheme::None,
            headers: vec![],
            header_values: Default::default(),
            command_cwd: None,
            query_params: vec![],
            model: "terminal-method-fixture".into(),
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

/// A reference admitted to the transport is not yet a physical write receipt.
pub async fn paused_reference_retains_the_real_client_terminal() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let gate = Arc::new(crate::common::write_gate::FinalGate {
        idle: false,
        text: Some("actual-client-process-1"),
        update: Some("tool_call_update"),
        blocked: AtomicBool::new(true),
        failed: AtomicBool::new(false),
        entered: tokio::sync::Notify::new(),
        waker: futures::task::AtomicWaker::new(),
    });
    struct Resume(Arc<crate::common::write_gate::FinalGate>);
    impl Drop for Resume {
        fn drop(&mut self) {
            self.0.blocked.store(false, Ordering::SeqCst);
            self.0.waker.wake();
        }
    }
    let _resume = Resume(gate.clone());
    let mut scene =
        Scene::start_with_gate(true, "printf GATED_REAL_OUTPUT", false, Some(gate.clone())).await;
    let id = scene.begin_prompt("TERMINAL_REFERENCE_WRITE_GATE").await;
    scene.pump_until_reference_blocked(&gate.entered).await;
    scene.pump().await;
    assert_eq!(
        scene
            .method_counts
            .get("terminal/release")
            .copied()
            .unwrap_or(0),
        0,
        "client terminal cannot be released before its reference is actually written; trace={}",
        json!(scene.rig.trace().frames)
    );
    assert_eq!(
        scene.active.len(),
        1,
        "the real client process remains owned"
    );
    gate.blocked.store(false, Ordering::SeqCst);
    gate.waker.wake();
    let reply = scene.response(&id).await;
    assert_eq!(reply["result"]["stopReason"], "end_turn");
    let evidence = scene.finish(&["TERMINAL_REFERENCE_WRITE_GATE"]).await;
    assert_reaped(&evidence, 0);
    assert!(evidence.result.content.contains("GATED_REAL_OUTPUT"));
    assert!(
        matches!((evidence.first_reference_frame, evidence.first_release_frame),
        (Some(reference), Some(release)) if reference < release)
    );
}

/// Cancellation cannot release a real client terminal while its reference is
/// still held by the physical writer.
pub async fn cancel_while_reference_is_unwritten() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let gate = Arc::new(crate::common::write_gate::FinalGate {
        idle: false,
        text: Some("actual-client-process-1"),
        update: Some("tool_call_update"),
        blocked: AtomicBool::new(true),
        failed: AtomicBool::new(false),
        entered: tokio::sync::Notify::new(),
        waker: futures::task::AtomicWaker::new(),
    });
    struct Resume(Arc<crate::common::write_gate::FinalGate>);
    impl Drop for Resume {
        fn drop(&mut self) {
            self.0.blocked.store(false, Ordering::SeqCst);
            self.0.waker.wake();
        }
    }
    let _resume = Resume(gate.clone());
    let mut scene = Scene::start_with_gate(true, BLOCKED, false, Some(gate.clone())).await;
    let id = scene.begin_prompt("CANCEL_PAUSED_TERMINAL_REFERENCE").await;
    scene.pump_until_reference_blocked(&gate.entered).await;
    scene
        .until("actual blocked client process started", |scene| {
            scene.active.len() == 1 && scene.rig.cwd().join("terminal-started.ran").is_file()
        })
        .await;
    let before_cancel = scene.rig.cancel_count();
    scene.cancel().await;
    tokio::time::timeout(WAIT, async {
        while scene.rig.cancel_count() == before_cancel {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the actual agent must receive the cancel notification");
    scene.pump().await;
    assert_eq!(
        scene
            .method_counts
            .get("terminal/release")
            .copied()
            .unwrap_or(0),
        0,
        "cancellation cannot release a terminal before the writer confirms its reference"
    );
    assert_eq!(
        scene.active.len(),
        1,
        "the actual client process is still owned"
    );
    assert!(
        scene.rig.gateway().lifecycle().registry().live_count() >= 1,
        "the actual terminal resource remains registered"
    );
    gate.blocked.store(false, Ordering::SeqCst);
    gate.waker.wake();
    let reply = scene.response(&id).await;
    scene
        .until("cancelled process killed, reaped and released", |scene| {
            scene.active.is_empty() && scene.rig.pending_reverse_requests() == 0
        })
        .await;
    let next = scene
        .call(
            "session/prompt",
            json!({"sessionId":scene.session,
        "prompt":[{"type":"text","text":"TERMINAL_NEXT_REAL_TURN"}]}),
        )
        .await;
    let evidence = scene
        .finish(&[
            "CANCEL_PAUSED_TERMINAL_REFERENCE",
            "TERMINAL_NEXT_REAL_TURN",
        ])
        .await;
    assert_eq!(reply["result"]["stopReason"], "cancelled");
    assert_eq!(next["result"]["stopReason"], "end_turn");
    assert_reaped(&evidence, 1);
    assert_eq!(evidence.result.outcome, Some(InvocationOutcome::Cancelled));
    assert!(evidence.files["forbidden-after-cancel.ran"].is_none());
    assert!(
        matches!((evidence.first_reference_frame, evidence.first_release_frame),
        (Some(reference), Some(release)) if reference < release)
    );
}

/// Exercise the real client's background process across the prompt boundary,
/// including its existing task-output and kill tools on the session's bridge.
pub async fn background_process() {
    let started = Arc::new(tokio::sync::Notify::new());
    let (reply_tx, events) = tokio::sync::oneshot::channel();
    let answer = ScriptedResponse::DeferredEvents {
        started: started.clone(),
        events,
    };
    let mut scene =
        Scene::start_with_script(true, vec![bash_background(BLOCKED), answer], false, None).await;
    let id = scene.begin_prompt("REAL_CLIENT_TERMINAL_BACKGROUND").await;
    tokio::time::timeout(WAIT, async {
        let ready = started.notified();
        tokio::pin!(ready);
        loop {
            tokio::select! {
                _=&mut ready=>break,
                _=scene.pump()=>{},
            }
        }
    })
    .await
    .expect("host offered the live client terminal");
    let tasks = scene
        .rig
        .gateway()
        .lifecycle()
        .session(&scene.session)
        .unwrap()
        .handle()
        .tasks()
        .unwrap();
    let active = tasks.running_snapshots();
    assert_eq!(active.len(), 1);
    let retained = active[0].id.clone();
    let mut answer = ConversationResponse::assistant(
        json!({"answer":"TERMINAL_FOLLOWUP_DONE","retain_task_ids":[retained]}).to_string(),
        vec![],
    );
    answer.stop_reason = Some(StopReason::Stop);
    reply_tx
        .send(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: answer,
        }])
        .unwrap();
    let reply = scene.response(&id).await;
    assert_eq!(reply["result"]["stopReason"], "end_turn");
    scene
        .until("background process is actually blocked", |scene| {
            scene.active.len() == 1
                && scene
                    .active
                    .values()
                    .all(|process| process.status.is_none())
                && scene.rig.cwd().join("terminal-started.ran").is_file()
        })
        .await;
    assert_eq!(
        scene
            .method_counts
            .get("terminal/release")
            .copied()
            .unwrap_or(0),
        0,
        "finishing the prompt must not release its still-running background terminal"
    );
    assert!(scene.rig.gateway().lifecycle().registry().live_count() >= 1);
    let cell = scene
        .rig
        .gateway()
        .lifecycle()
        .session(&scene.session)
        .unwrap();
    let history = cell.handle().items().await.unwrap();
    let result = history
        .iter()
        .find_map(|row| match row {
            ConversationItem::ToolResult(result) if result.tool_call_id == "terminal-bash" => {
                Some(result)
            }
            _ => None,
        })
        .expect("background bash result is durable");
    let task_id = result
        .content
        .lines()
        .find_map(|line| line.strip_prefix("task_id: "))
        .expect("real bash result exposes its background task ID")
        .to_owned();
    assert!(task_id.starts_with("b-"), "actual task ID: {task_id}");
    let bridge = cell
        .handle()
        .tool_bridge()
        .expect("actual session tool bridge");
    let owner = cell.handle().session_id();
    drop(history);
    drop(cell);
    let mut context = tools::ToolContext::new(
        scene.rig.cwd().into(),
        tokio_util::sync::CancellationToken::new(),
    );
    let refused = bridge
        .call(
            context.clone(),
            "kill_task",
            json!({"task_id":task_id}),
            "kill-without-owner",
        )
        .await;
    assert!(!refused.ok);
    assert!(refused.prompt_text.contains("Only the owning session"));
    assert_eq!(scene.method_counts.get("terminal/kill"), None);

    assert_eq!(task_id, retained);
    assert!(tasks.is_retained(&task_id));
    context.execution_owner.session_id = owner;
    let running = bridge
        .call(
            context.clone(),
            "get_task_output",
            json!({"task_ids":[task_id]}),
            "observe-background",
        )
        .await;
    assert!(
        running.ok,
        "actual background task output: {}",
        running.prompt_text
    );
    assert!(
        running.prompt_text.to_ascii_lowercase().contains("running"),
        "{}",
        running.prompt_text
    );
    context.sampling_request_id = Some("parent-close".into());
    tasks.bind_stop_request("parent-close", &context.stall_view);
    tasks.bind_stop_call("parent-close", &task_id);
    let mut kill = Box::pin(bridge.call(
        context,
        "kill_task",
        json!({"task_id":task_id}),
        "kill-background",
    ));
    let killed = tokio::time::timeout(WAIT, async {
        loop {
            tokio::select! {
                result = &mut kill => break result,
                _ = scene.pump() => {},
            }
        }
    })
    .await
    .expect("actual kill_task and client reverse RPCs complete");
    assert!(killed.ok, "actual kill_task result: {}", killed.prompt_text);
    drop(kill);
    scene
        .until(
            "background client process is killed, reaped and released",
            |scene| scene.active.is_empty() && scene.rig.pending_reverse_requests() == 0,
        )
        .await;
    let after = bridge
        .call(
            tools::ToolContext::new(
                scene.rig.cwd().into(),
                tokio_util::sync::CancellationToken::new(),
            ),
            "get_task_output",
            json!({"task_ids":[task_id],"timeout":1000}),
            "observe-killed",
        )
        .await;
    assert!(
        after.ok,
        "completed background result remains available: {}",
        after.prompt_text
    );
    assert!(
        !after
            .prompt_text
            .to_ascii_lowercase()
            .contains("status: running"),
        "{}",
        after.prompt_text
    );
    drop(bridge);
    let evidence = scene.finish(&["REAL_CLIENT_TERMINAL_BACKGROUND"]).await;
    assert_reaped(&evidence, 1);
    assert_eq!(evidence.result.ok, Some(true));
    assert_eq!(
        evidence.files["terminal-started.ran"].as_deref(),
        Some("BLOCKED_PROCESS_STARTED")
    );
    assert!(evidence.files["forbidden-after-cancel.ran"].is_none());
    assert!(
        matches!((evidence.first_reference_frame, evidence.first_release_frame),
        (Some(reference), Some(release)) if reference < release)
    );
}

/// A failed physical writer cannot confirm a terminal reference or a remote
/// kill/release. The client then reaps its own process on connection teardown.
pub async fn failed_reference_writer() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let gate = Arc::new(crate::common::write_gate::FinalGate {
        idle: false,
        text: Some("actual-client-process-1"),
        update: Some("tool_call_update"),
        blocked: AtomicBool::new(true),
        failed: AtomicBool::new(false),
        entered: tokio::sync::Notify::new(),
        waker: futures::task::AtomicWaker::new(),
    });
    let mut scene = Scene::start_with_gate(true, BLOCKED, false, Some(gate.clone())).await;
    let _prompt = scene.begin_prompt("FAILED_TERMINAL_REFERENCE_WRITER").await;
    scene.pump_until_reference_blocked(&gate.entered).await;
    scene
        .until("real client process is running", |scene| {
            scene.active.len() == 1 && scene.rig.cwd().join("terminal-started.ran").is_file()
        })
        .await;
    assert_eq!(
        scene
            .method_counts
            .get("terminal/release")
            .copied()
            .unwrap_or(0),
        0
    );
    let gateway = scene.rig.gateway();
    let cell = gateway.lifecycle().session(&scene.session).unwrap();
    let owner = acp::ResourceOwner::new(gateway.connection_id(), cell.handle().session_id());
    let registry = gateway.lifecycle().registry();
    assert!(
        registry.live_count() >= 1,
        "real client terminal is registered"
    );
    gate.failed.store(true, Ordering::SeqCst);
    gate.waker.wake();
    let termination = tokio::time::timeout(WAIT, gateway.control().wait_termination())
        .await
        .expect("the actual physical writer failure terminates transport");
    assert_ne!(
        termination,
        agent_client_protocol::TransportTermination::Closed
    );
    scene.rig.join_agent().await;
    let report = tokio::time::timeout(WAIT, registry.cleanup(owner))
        .await
        .expect("actual terminal cleanup reaches a result");
    assert!(
        !report.unconfirmed.is_empty(),
        "a reference never physically written cannot have confirmed remote cleanup: {report:?}"
    );
    assert!(
        registry.live_count() >= 1,
        "unconfirmed remote cleanup remains registered"
    );
    assert_eq!(
        scene
            .method_counts
            .get("terminal/release")
            .copied()
            .unwrap_or(0),
        0,
        "no physical release was received by the client"
    );
    assert!(
        scene
            .active
            .values()
            .all(|process| process.status.is_none()),
        "the remote process cannot be claimed killed merely from local transport failure"
    );
    let mut process = scene
        .active
        .remove("actual-client-process-1")
        .expect("actual client process");
    process.stop().await;
    assert!(
        process.status.is_some(),
        "the client teardown really reaps its own child"
    );
    assert!(!scene.rig.cwd().join("forbidden-after-cancel.ran").exists());
    drop(process);
    drop(cell);
    println!(
        "UNREGISTERED_TERMINAL_WRITER_FAILURE_EVIDENCE={}",
        json!({
            "transportTermination":format!("{termination:?}"),
            "unconfirmedResources":report.unconfirmed.len(),
            "failedResources":report.failed.len(),
            "physicalReleasesReceived":scene.method_counts.get("terminal/release").copied().unwrap_or(0),
            "clientTeardownActuallyReaped":true,
        })
    );
}

/// A real child executes bash through the ACP client terminal while its parent
/// remains active. Capture the actual announcement, permission and reference.
pub async fn child_terminal_process() {
    let mut scene = Scene::start_with_child_script(
        true,
        vec![ScriptedResponse::HangUntilCancel],
        Some(vec![
            bash("printf CHILD_TERMINAL_FILE > child-terminal.ran; printf CHILD_TERMINAL_OUTPUT"),
            done(),
        ]),
        false,
        None,
    )
    .await;
    let prompt = scene.begin_prompt("CHILD_TERMINAL_PARENT").await;
    scene
        .until("real parent sampler begins", |scene| {
            scene
                .probe()
                .submits
                .load(std::sync::atomic::Ordering::SeqCst)
                == 1
        })
        .await;
    let cell = scene
        .rig
        .gateway()
        .lifecycle()
        .session(&scene.session)
        .unwrap();
    let handle = cell.handle().clone();
    let control = handle.subagent_control().expect("real child manager");
    let cancel = tokio_util::sync::CancellationToken::new();
    let mut spawning = Box::pin(control.spawn_agent(
        "worker",
        "child terminal task".into(),
        None,
        Some(tools::ForkTurns::None),
        None,
        None,
        None,
        "call-term-1",
        &cancel,
    ));
    let spawned = tokio::time::timeout(WAIT, async {
        loop {
            tokio::select! {
                result = &mut spawning => break result,
                _ = scene.pump() => {},
            }
        }
    })
    .await
    .expect("actual child spawn")
    .expect("child accepted");
    drop(spawning);
    tokio::time::timeout(WAIT, async {
        loop {
            let completed = control.snapshots().await.unwrap().iter().any(|child| {
                child.canonical_path == spawned.task_name
                    && child.status == tools::AgentStatus::Completed
            });
            if completed
                && scene.active.is_empty()
                && scene.audits.len() == 1
                && scene.audits.values().next().unwrap()["releaseRequests"] == 1
            {
                break;
            }
            scene.pump().await;
        }
    })
    .await
    .expect("child actual terminal and process must complete");
    assert_eq!(
        std::fs::read_to_string(scene.rig.cwd().join("child-terminal.ran")).unwrap(),
        "CHILD_TERMINAL_FILE"
    );
    let all = frames(&scene.rig.trace().frames);
    let announcement = all
        .iter()
        .position(|frame| {
            frame["method"] == "session/update"
                && frame["params"]["sessionId"] == scene.session
                && frame["params"]["update"]["sessionUpdate"] == "subagent_update"
        })
        .expect("actual direct-parent announcement");
    let child_wire = all[announcement]["params"]["update"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    let permission = all
        .iter()
        .position(|frame| {
            frame["method"] == "session/request_permission"
                && frame["params"]["sessionId"] == child_wire
        })
        .expect("actual permission is routed to the announced child");
    let create = all
        .iter()
        .position(|frame| {
            frame["method"] == "terminal/create" && frame["params"]["sessionId"] == child_wire
        })
        .expect(
            "the terminal must be created in the same announced child session that references it",
        );
    let reference = all
        .iter()
        .position(|frame| {
            frame["method"] == "session/update"
                && frame["params"]["sessionId"] == child_wire
                && frame["params"]["update"]["content"]
                    .as_array()
                    .is_some_and(|items| {
                        items.iter().any(|item| {
                            item["type"] == "terminal"
                                && item["terminalId"] == "actual-client-process-1"
                        })
                    })
        })
        .expect("child tool actually references its terminal");
    let release = all
        .iter()
        .position(|frame| {
            frame["method"] == "terminal/release"
                && frame["params"]["terminalId"] == "actual-client-process-1"
        })
        .expect("actual terminal release");
    assert!(announcement < permission && announcement < create && announcement < reference && reference < release,
        "announce child before permission/create/reference and physically write reference before release");
    let audit = scene.audits.get("actual-client-process-1").unwrap().clone();
    assert_eq!(audit["reaped"], true);
    assert_eq!(audit["releaseWhileRunning"], false);
    assert_eq!(audit["cachedOutputBeforeRelease"], "CHILD_TERMINAL_OUTPUT");
    scene.cancel().await;
    let reply = scene.response(&prompt).await;
    assert_eq!(reply["result"]["stopReason"], "cancelled");
    drop(control);
    drop(handle);
    drop(cell);
    let closed = scene
        .call("session/close", json!({"sessionId":scene.session}))
        .await;
    assert!(
        closed.get("result").is_some(),
        "actual session close: {closed}"
    );
    scene
        .until("child terminal resources retire", |scene| {
            scene.active.is_empty()
                && scene.rig.pending_reverse_requests() == 0
                && scene.rig.gateway().lifecycle().registry().live_count() == 0
        })
        .await;
    println!(
        "UNREGISTERED_CHILD_TERMINAL_EVIDENCE={}",
        json!({
            "announcedChild":child_wire, "announcementFrame":announcement,
            "permissionFrame":permission,"terminalCreateFrame":create,"terminalReferenceFrame":reference,"releaseFrame":release,
            "clientProcess":audit,"liveResources":0,"pendingReverse":0,
        })
    );
}

/// Closing the real root must retire a still-running child-owned client process.
pub async fn close_root_with_running_child_terminal() {
    let mut scene = Scene::start_with_child_script(
        true,
        vec![ScriptedResponse::HangUntilCancel],
        Some(vec![bash(BLOCKED), done()]),
        false,
        None,
    )
    .await;
    let prompt = scene.begin_prompt("CHILD_TERMINAL_CLOSE_PARENT").await;
    scene
        .until("real parent sampler begins", |scene| {
            scene
                .probe()
                .submits
                .load(std::sync::atomic::Ordering::SeqCst)
                == 1
        })
        .await;
    let cell = scene
        .rig
        .gateway()
        .lifecycle()
        .session(&scene.session)
        .unwrap();
    let handle = cell.handle().clone();
    let control = handle.subagent_control().expect("real child manager");
    let cancel = tokio_util::sync::CancellationToken::new();
    let mut spawning = Box::pin(control.spawn_agent(
        "worker",
        "child terminal close".into(),
        None,
        Some(tools::ForkTurns::None),
        None,
        None,
        None,
        "call-term-close",
        &cancel,
    ));
    tokio::time::timeout(WAIT, async {
        loop {
            tokio::select! {
                result = &mut spawning => break result,
                _ = scene.pump() => {},
            }
        }
    })
    .await
    .expect("actual child spawn")
    .expect("child accepted");
    drop(spawning);
    scene
        .until("child client terminal actually running", |scene| {
            scene.active.len() == 1
                && scene
                    .active
                    .values()
                    .all(|process| process.status.is_none())
                && scene.rig.cwd().join("terminal-started.ran").is_file()
        })
        .await;
    let root_key = format!(":{}", scene.session);
    let live_resources = scene.rig.gateway().lifecycle().registry().live_identities();
    assert!(
        !live_resources.is_empty() && live_resources.iter().all(|key| key.ends_with(&root_key)),
        "root owns all pending child terminal and reverse request resources: {live_resources:?}"
    );
    drop(control);
    drop(handle);
    let closed = scene
        .call("session/close", json!({"sessionId":scene.session}))
        .await;
    assert!(
        closed.get("result").is_some(),
        "actual root close: {closed}"
    );
    assert!(
        cell.consumer_failure().is_none(),
        "normal shutdown has no consumer fault"
    );
    assert!(
        scene.rig.gateway().control().termination().is_none(),
        "closing one session must not close the connection"
    );
    drop(cell);
    let listed = scene.call("session/list", json!({})).await;
    assert!(
        listed.get("result").is_some(),
        "the same connection remains usable: {listed}"
    );
    scene
        .until("root close retires child client process", |scene| {
            scene.active.is_empty()
                && scene.rig.pending_reverse_requests() == 0
                && scene.rig.gateway().lifecycle().registry().live_count() == 0
        })
        .await;
    let audit = scene
        .audits
        .get("actual-client-process-1")
        .expect("actual child terminal");
    assert_eq!(audit["reaped"], true);
    assert_eq!(audit["releaseRequests"], 1);
    assert!(!scene.rig.cwd().join("forbidden-after-cancel.ran").exists());
    let reply = scene.response(&prompt).await;
    assert_eq!(reply["result"]["stopReason"], "cancelled");
}

/// A client without native subagent support sees the same real terminal in the root session.
pub async fn generic_child_terminal_process() {
    let mut scene = Scene::start_with_child_options(
        true,
        vec![ScriptedResponse::HangUntilCancel],
        Some(vec![bash("printf GENERIC_CHILD_OUTPUT"), done()]),
        false,
        None,
        false,
    )
    .await;
    let prompt = scene.begin_prompt("GENERIC_CHILD_TERMINAL_PARENT").await;
    scene
        .until("generic parent sampler begins", |scene| {
            scene
                .probe()
                .submits
                .load(std::sync::atomic::Ordering::SeqCst)
                == 1
        })
        .await;
    let cell = scene
        .rig
        .gateway()
        .lifecycle()
        .session(&scene.session)
        .unwrap();
    let handle = cell.handle().clone();
    let control = handle.subagent_control().expect("real child manager");
    let cancel = tokio_util::sync::CancellationToken::new();
    let mut spawning = Box::pin(control.spawn_agent(
        "worker",
        "generic child terminal".into(),
        None,
        Some(tools::ForkTurns::None),
        None,
        None,
        None,
        "call-term-gen",
        &cancel,
    ));
    let spawned = tokio::time::timeout(WAIT, async {
        loop {
            tokio::select! {
                result = &mut spawning => break result,
                _ = scene.pump() => {},
            }
        }
    })
    .await
    .expect("actual child spawn")
    .expect("child accepted");
    drop(spawning);
    tokio::time::timeout(WAIT, async {
        loop {
            let completed = control.snapshots().await.unwrap().iter().any(|child| {
                child.canonical_path == spawned.task_name
                    && child.status == tools::AgentStatus::Completed
            });
            if completed
                && scene.active.is_empty()
                && scene.audits.len() == 1
                && scene.audits.values().next().unwrap()["releaseRequests"] == 1
            {
                break;
            }
            scene.pump().await;
        }
    })
    .await
    .expect("generic child terminal completes");
    let all = frames(&scene.rig.trace().frames);
    let create = all
        .iter()
        .position(|frame| {
            frame["method"] == "terminal/create" && frame["params"]["sessionId"] == scene.session
        })
        .expect("generic create uses root session");
    let permission = all
        .iter()
        .position(|frame| {
            frame["method"] == "session/request_permission"
                && frame["params"]["sessionId"] == scene.session
        })
        .expect("generic permission uses root session");
    let reference = all
        .iter()
        .position(|frame| {
            frame["method"] == "session/update"
                && frame["params"]["sessionId"] == scene.session
                && frame["params"]["update"]["content"]
                    .as_array()
                    .is_some_and(|items| {
                        items.iter().any(|item| {
                            item["type"] == "terminal"
                                && item["terminalId"] == "actual-client-process-1"
                        })
                    })
        })
        .expect("generic root tool references the same terminal");
    let release = all
        .iter()
        .position(|frame| {
            frame["method"] == "terminal/release"
                && frame["params"]["sessionId"] == scene.session
                && frame["params"]["terminalId"] == "actual-client-process-1"
        })
        .expect("generic release uses root session");
    assert!(permission < create && reference < release);
    let audit = scene.audits.get("actual-client-process-1").unwrap();
    assert_eq!(audit["reaped"], true);
    assert_eq!(audit["cachedOutputBeforeRelease"], "GENERIC_CHILD_OUTPUT");
    scene.cancel().await;
    let reply = scene.response(&prompt).await;
    assert_eq!(reply["result"]["stopReason"], "cancelled");
    drop(control);
    drop(handle);
    drop(cell);
    let closed = scene
        .call("session/close", json!({"sessionId":scene.session}))
        .await;
    assert!(
        closed.get("result").is_some(),
        "actual session close: {closed}"
    );
    scene
        .until("generic child resources retire", |scene| {
            scene.active.is_empty()
                && scene.rig.pending_reverse_requests() == 0
                && scene.rig.gateway().lifecycle().registry().live_count() == 0
        })
        .await;
}
