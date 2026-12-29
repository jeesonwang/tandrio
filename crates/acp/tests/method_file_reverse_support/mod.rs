//! Real session wiring selects the backend. No manually constructed ClientFileBackend.
//! Reverse proof is a complete client-received request + identical typed-ID reply
//! + native tool result + following sampler input + pending reverse lease retirement.
//!
//! Reverse request tickets are not public, so no response/notification ticket is
//! repurposed as proof of a reverse request. Formal matrix registration stays OPEN.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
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
use tokio_util::sync::CancellationToken;

use crate::common::runtime::AcpTestRig;
use crate::method_executor::{await_response_written, Direction, RpcId, RpcLedger};

const WAIT: Duration = Duration::from_secs(10);
const FILE: &str = "note.txt";
const DISK: &str = "DISK_SAVED_BEFORE";
const DISK_AFTER: &str = "DISK_EDIT_AFTER";
const EDITOR: &str = "EDITOR_UNSAVED_BEFORE héllo";
const EDITED: &str = "EDITOR_UNSAVED_REPLACED 世界";
const FINAL: &str = "EDITOR_UNSAVED_FULL_WRITE";

struct Scene {
    rig: AcpTestRig,
    read: bool,
    write: bool,
    session: String,
    path: PathBuf,
    editor: String,
    probes: Arc<Mutex<Vec<ScriptedProbe>>>,
    received: usize,
    answered: BTreeSet<String>,
    ledger: RpcLedger,
    sent: Vec<Value>,
    permissions: BTreeMap<String, Value>,
    fs_reads: Vec<Value>,
    fs_writes: Vec<Value>,
    write_effects: Vec<Value>,
    written: Vec<Value>,
    sequence: i64,
}

struct Evidence {
    path: PathBuf,
    completed: BTreeMap<String, v1::ToolCallUpdateFields>,
    display_ids: BTreeMap<String, String>,
    results: BTreeMap<String, ToolResultItem>,
    permissions: BTreeMap<String, Value>,
    fs_reads: Vec<Value>,
    fs_writes: Vec<Value>,
    write_effects: Vec<Value>,
    editor: String,
    disk: String,
    changes: Option<(String, String)>,
    closed_rows: Vec<Value>,
}
impl Evidence {
    fn read_result(&self, call: &str, expected: &str, excluded: &str) {
        let result = self
            .results
            .get(call)
            .expect("actual persisted read result");
        assert!(
            result.content.contains(expected),
            "{call}: {}",
            result.content
        );
        assert!(
            !result.content.contains(excluded),
            "{call}: {}",
            result.content
        );
    }
    fn preview(&self, call: &str, before: &str, after: &str, disk_edit: bool) {
        let display = self
            .display_ids
            .get(call)
            .expect("actual native-to-wire identity");
        let request = self
            .permissions
            .get(display)
            .expect("actual permission request for this call");
        let tool = &request["params"]["toolCall"];
        assert_eq!(tool["toolCallId"], *display);
        let title = tool["title"].as_str().expect("permission source wording");
        assert_eq!(title.contains("disk edit"), disk_edit, "{request}");
        let request: v1::RequestPermissionRequest =
            serde_json::from_value(request["params"].clone()).unwrap();
        let expected = format!("@@ -1,1 +1,1 @@\n-{before}\n+{after}");
        for fields in [&request.tool_call.fields, &self.completed[call]] {
            let locations = fields.locations.as_deref().unwrap();
            assert_eq!(locations.len(), 1);
            assert_eq!(locations[0].path, self.path);
            let contents = fields.content.as_deref().unwrap();
            assert!(contents
                .iter()
                .all(|block| !matches!(block, v1::ToolCallContent::Diff(_))));
            let text: Vec<&str> = contents
                .iter()
                .filter_map(|block| match block {
                    v1::ToolCallContent::Content(content) => match &content.content {
                        v1::ContentBlock::Text(text) => Some(text.text.as_str()),
                        _ => None,
                    },
                    _ => None,
                })
                .collect();
            assert_eq!(
                text,
                [
                    format!("Update {} (+1, -1)", locations[0].path.display()),
                    expected.clone()
                ]
            );
        }
    }
}

impl Scene {
    async fn start(read: bool, write: bool, script: Vec<ScriptedResponse>) -> Self {
        Self::start_in_namespace(read, write, script, "native").await
    }
    async fn start_in_namespace(
        read: bool,
        write: bool,
        script: Vec<ScriptedResponse>,
        namespace: &str,
    ) -> Self {
        Self::start_with_child(read, write, script, namespace, None).await
    }
    async fn start_with_child(
        read: bool,
        write: bool,
        script: Vec<ScriptedResponse>,
        namespace: &str,
        child_script: Option<Vec<ScriptedResponse>>,
    ) -> Self {
        let scene =
            Self::start_with_child_observer(read, write, script, namespace, child_script, false)
                .await;
        assert!(
            scene.rig.physical_observer().is_none(),
            "ordinary fixture must use the original writer"
        );
        scene
    }
    async fn start_with_child_observer(
        read: bool,
        write: bool,
        script: Vec<ScriptedResponse>,
        namespace: &str,
        child_script: Option<Vec<ScriptedResponse>>,
        observe: bool,
    ) -> Self {
        let has_child = child_script.is_some();
        let home = tempfile::tempdir().unwrap();
        let script = Arc::new(Mutex::new(Some(script)));
        let probes = Arc::new(Mutex::new(Vec::new()));
        let observed = probes.clone();
        let mut factory = ShellSessionFactory::new(SessionStorageLayout {
            root: home.path().into(),
        })
        .with_route(route())
        .with_sampler_factory(move || {
            let next = script
                .lock()
                .unwrap()
                .take()
                .expect("only the actual root session");
            let (sampler, probe) = sampler::scripted_handle(next);
            observed.lock().unwrap().push(probe);
            sampler
        });
        if let Some(script) = child_script {
            let script = Arc::new(Mutex::new(Some(script)));
            factory = factory
                .with_subagents()
                .with_child_sampler_factory(move |_| {
                    sampler::scripted_handle(
                        script.lock().unwrap().take().expect("one child session"),
                    )
                    .0
                });
        }
        let factory = Arc::new(factory);
        let rig = if observe {
            AcpTestRig::start_with_observed_namespace(
                ProtocolFlavor::V1,
                ServerLimits::default(),
                factory,
                home,
                namespace,
            )
            .await
        } else {
            AcpTestRig::start_with_namespace(
                ProtocolFlavor::V1,
                ServerLimits::default(),
                factory,
                home,
                namespace,
            )
            .await
        };
        let path = std::fs::canonicalize(rig.cwd()).unwrap().join(FILE);
        std::fs::write(&path, DISK).unwrap();
        let mut scene = Self {
            rig,
            read,
            write,
            session: String::new(),
            path,
            editor: EDITOR.into(),
            probes,
            received: 0,
            answered: BTreeSet::new(),
            ledger: RpcLedger::default(),
            sent: Vec::new(),
            permissions: BTreeMap::new(),
            fs_reads: Vec::new(),
            fs_writes: Vec::new(),
            write_effects: Vec::new(),
            written: Vec::new(),
            sequence: 0,
        };
        let mut client_caps = json!({"fs":{"readTextFile":read,"writeTextFile":write}});
        if has_child {
            client_caps["subagents"] = json!({});
        }
        let initialized = scene
            .call(
                "initialize",
                json!({
                    "protocolVersion":1,"clientInfo":{"name":"file-method-evidence","version":"1"},
                    "clientCapabilities":client_caps
                }),
            )
            .await;
        assert_eq!(initialized["result"]["protocolVersion"], 1);
        assert_eq!(
            scene.rig.observed_capabilities()["fs"]["readTextFile"],
            read
        );
        assert_eq!(
            scene.rig.observed_capabilities()["fs"]["writeTextFile"],
            write
        );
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
    fn probe(&self) -> ScriptedProbe {
        let probes = self.probes.lock().unwrap();
        assert_eq!(probes.len(), 1);
        probes[0].clone()
    }
    async fn service(&mut self) {
        let incoming = frames(&self.rig.trace().frames)
            .into_iter()
            .cloned()
            .collect::<Vec<_>>();
        for request in incoming {
            if request.get("method").is_none() || request.get("id").is_none() {
                continue;
            }
            let id = request["id"].clone();
            let typed: v1::RequestId =
                serde_json::from_value(id.clone()).expect("actual typed reverse ID");
            let key = serde_json::to_string(&typed).unwrap();
            if !self.answered.insert(key) {
                continue;
            }
            let method = request["method"].as_str().unwrap();
            let params = &request["params"];
            v1::AgentRequest::parse_message(method, params)
                .expect("locked official reverse request schema");
            let known_child = frames(&self.rig.trace().frames).iter().any(|frame| {
                frame["method"] == "session/update"
                    && frame["params"]["sessionId"] == self.session
                    && frame["params"]["update"]["sessionUpdate"] == "subagent_update"
                    && frame["params"]["update"]["sessionId"] == params["sessionId"]
            });
            assert!(
                params["sessionId"] == self.session || known_child,
                "reverse request belongs to root or a previously announced child: {request}"
            );
            assert!(
                self.rig.pending_reverse_requests() >= 1,
                "request was physically received while its lease is live: {request}"
            );
            let result = match method {
                "fs/read_text_file" => {
                    assert!(
                        self.read,
                        "must not call an omitted read capability: {request}"
                    );
                    let requested = Path::new(params["path"].as_str().unwrap());
                    if requested
                        .file_name()
                        .is_some_and(|name| name == "picture.png")
                    {
                        self.fs_reads.push(request.clone());
                        self.send(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32602,"message":"file is binary"}})).await;
                        continue;
                    }
                    if requested
                        .file_name()
                        .is_some_and(|name| name == "editor-error.txt")
                    {
                        self.fs_reads.push(request.clone());
                        self.send(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32603,"message":"editor read failed"}})).await;
                        continue;
                    }
                    self.check_path(params);
                    assert_ne!(params["line"].as_u64(), Some(0));
                    assert!(
                        params.get("line").is_none() && params.get("limit").is_none(),
                        "this backend asks for the complete editor source: {request}"
                    );
                    self.fs_reads.push(request.clone());
                    serde_json::to_value(v1::ReadTextFileResponse::new(self.editor.clone()))
                        .unwrap()
                }
                "fs/write_text_file" => {
                    assert!(
                        self.write,
                        "must not call an omitted write capability: {request}"
                    );
                    self.check_path(params);
                    assert_eq!(
                        std::fs::read_to_string(&self.path).unwrap(),
                        DISK,
                        "a client buffer commit cannot silently write agent disk"
                    );
                    let before = self.editor.clone();
                    self.editor = params["content"]
                        .as_str()
                        .expect("actual requested full write")
                        .into();
                    self.write_effects.push(json!({"id":id,"before":before,"after":self.editor,"disk":std::fs::read_to_string(&self.path).unwrap()}));
                    self.fs_writes.push(request.clone());
                    serde_json::to_value(v1::WriteTextFileResponse::new()).unwrap()
                }
                "session/request_permission" => {
                    let call = params["toolCall"]["toolCallId"]
                        .as_str()
                        .expect("permission binds actual tool ID");
                    assert!(
                        self.permissions
                            .insert(call.into(), request.clone())
                            .is_none(),
                        "one actual permission request per operation"
                    );
                    assert!(params["options"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|option| option["optionId"] == "allow-once"));
                    let response: v1::RequestPermissionResponse = serde_json::from_value(
                        json!({"outcome":{"outcome":"selected","optionId":"allow-once"}}),
                    )
                    .unwrap();
                    serde_json::to_value(response).unwrap()
                }
                other => panic!("unexpected real reverse request {other}: {request}"),
            };
            // Exact captured typed ID, sent only after a real reverse request.
            self.send(json!({"jsonrpc":"2.0","id":id,"result":result}))
                .await;
        }
    }
    fn check_path(&self, params: &Value) {
        let raw = Path::new(params["path"].as_str().expect("actual reverse path"));
        let path = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            self.rig.cwd().join(raw)
        };
        assert_eq!(
            std::fs::canonicalize(path).unwrap(),
            self.path,
            "exact workspace file, not filename-only matching"
        );
    }
    async fn call(&mut self, method: &str, params: Value) -> Value {
        self.sequence += 1;
        // Deliberately numeric to avoid string-only shared Peer selectors.
        let id = RpcId::Number(self.sequence);
        self.send(json!({"jsonrpc":"2.0","id":id.value(),"method":method,"params":params}))
            .await;
        let response = tokio::time::timeout(WAIT, async {
            loop {
                if let Some(response) = frames(&self.rig.trace().frames).into_iter().find(|frame| {
                    frame.get("id") == Some(&id.value())
                        && (frame.get("result").is_some() || frame.get("error").is_some())
                }) {
                    break response.clone();
                }
                self.rig.receive_frames().await;
                self.ingest();
                self.service().await;
                assert!(
                    !self.rig.trace().closed,
                    "EOF before actual response method={method} id={id:?}"
                );
            }
        })
        .await;
        assert!(
            response.is_ok(),
            "actual response timeout method={method} trace={}",
            json!(self.rig.trace().frames)
        );
        let response = response.unwrap();
        self.ingest();
        await_response_written(&self.rig.gateway(), &id)
            .await
            .unwrap_or_else(|error| {
                panic!("method={method} typed id={id:?} response={response} real Written={error:?}")
            });
        let typed: v1::RequestId = serde_json::from_value(id.value()).unwrap();
        let key = agent_client_protocol::response_admit_key(&typed);
        let control = self.rig.gateway().control();
        let ticket = control
            .admitted_response(&key)
            .expect("exact response admission");
        let flush = control.ticket_flush(ticket).expect("actual response flush");
        self.written.push(
            json!({"method":method,"id":id.value(),"sdkKey":key,"ticket":ticket.id,"flush":flush}),
        );
        response
    }
    async fn turn(&mut self, body: &str) {
        let reply = self
            .call(
                "session/prompt",
                json!({"sessionId":self.session,"prompt":[{"type":"text","text":body}]}),
            )
            .await;
        assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
        let probe = self.probe();
        tokio::time::timeout(WAIT, probe.wait_until_idle())
            .await
            .expect("real sampler future dropped");
        tokio::time::timeout(WAIT, async {
            while self.rig.pending_reverse_requests() != 0
                || self.rig.gateway().pending_prompt_leases() != 0
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("reverse and foreground owners retired");
    }
    fn changes(&self) -> Option<(String, String)> {
        self.rig
            .gateway()
            .lifecycle()
            .session(&self.session)
            .unwrap()
            .handle()
            .changes_ledger()
            .expect("actual session changes ledger")
            .file_text(FILE)
    }
    async fn finish(mut self, calls: &[&str], bodies: &[&str]) -> Evidence {
        let cell = self
            .rig
            .gateway()
            .lifecycle()
            .session(&self.session)
            .unwrap();
        let history = cell.handle().items().await.unwrap();
        let identity_path = cell.handle().session_path();
        let display_ids = calls
            .iter()
            .map(|call| ((*call).to_owned(), actual_display_id(&identity_path, call)))
            .collect::<BTreeMap<_, _>>();
        let mut results = BTreeMap::new();
        let mut completed = BTreeMap::new();
        for call in calls {
            let matching = history
                .iter()
                .filter_map(|row| match row {
                    ConversationItem::ToolResult(result) if result.tool_call_id == *call => {
                        Some(result)
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(
                matching.len(),
                1,
                "one actual native tool result for {call}"
            );
            let result = matching[0];
            assert_eq!(result.ok, Some(true), "{result:?}");
            assert_eq!(
                result.outcome,
                Some(InvocationOutcome::Succeeded),
                "{result:?}"
            );
            results.insert((*call).to_owned(), result.clone());
            // A following real model input consumed the tool result, not only a UI update.
            assert!(self.probe().requests.lock().unwrap().iter().any(|request| {
                request.items.iter().any(|row| matches!(row, ConversationItem::ToolResult(observed) if observed.tool_call_id == *call && observed.content == result.content))
            }), "actual following sampler request lacks result {call}");
            let frame = frames(&self.rig.trace().frames)
                .into_iter()
                .find(|frame| {
                    frame["method"] == "session/update"
                        && frame["params"]["sessionId"] == self.session
                        && frame["params"]["update"]["sessionUpdate"] == "tool_call_update"
                        && frame["params"]["update"]["toolCallId"] == display_ids[*call]
                        && frame["params"]["update"]["status"] == "completed"
                })
                .unwrap_or_else(|| panic!("same actual tool has a completed wire update {call}"));
            let update: v1::ToolCallUpdate =
                serde_json::from_value(frame["params"]["update"].clone()).unwrap();
            completed.insert((*call).to_string(), update.fields);
        }
        for body in bodies {
            assert_eq!(
                history
                    .iter()
                    .filter(
                        |row| matches!(row, ConversationItem::User(user) if user.content == *body)
                    )
                    .count(),
                1
            );
        }
        let session_path = cell.handle().session_path();
        let changes = self.changes();
        drop(history);
        drop(cell);
        let closed = self
            .call("session/close", json!({"sessionId":self.session}))
            .await;
        assert!(closed.get("result").is_some(), "{closed}");
        assert_eq!(self.rig.session_count(), 0);
        let jsonl = std::fs::read_to_string(session_path).unwrap();
        let rows = jsonl
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        for (call, result) in &results {
            let matching = rows
                .iter()
                .filter(|row| row["type"] == "tool_result" && row["tool_call_id"] == *call)
                .collect::<Vec<_>>();
            assert_eq!(matching.len(), 1, "one durable result {call}");
            assert_eq!(matching[0]["content"], result.content);
            assert_eq!(matching[0]["ok"], true);
            assert_eq!(matching[0]["outcome"], "succeeded");
        }
        for body in bodies {
            assert_eq!(
                rows.iter()
                    .filter(|row| row["type"] == "user" && row["content"] == *body)
                    .count(),
                1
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
        .expect("actual client EOF");
        self.ingest();
        let control = self.rig.gateway().control();
        let termination = tokio::time::timeout(WAIT, control.wait_termination())
            .await
            .expect("real SDK physical termination");
        assert_eq!(
            termination,
            agent_client_protocol::TransportTermination::Closed
        );
        self.ledger.validate().unwrap();
        let disk = std::fs::read_to_string(&self.path).unwrap();
        let reverse_methods = self
            .fs_reads
            .iter()
            .chain(self.fs_writes.iter())
            .map(|frame| frame["method"].as_str().unwrap())
            .collect::<BTreeSet<_>>();
        println!(
            "UNREGISTERED_FILE_REVERSE_EVIDENCE={}",
            json!({
                "version":1,"readCapability":self.read,"writeCapability":self.write,
                "connection":format!("{:?}",self.rig.gateway().connection_id()),"sessionId":self.session,
                "actualReverseMethods":reverse_methods,"clientToAgent":self.sent,"agentToClient":self.rig.trace().frames,
                "ordinaryResponseWritten":self.written,"clientBufferEffects":self.write_effects,
                "disk":disk,"editor":self.editor,"changes":changes,
                "toolResults":results,"nativeToWireToolIds":display_ids,"closedJsonlRows":rows,
                "samplerSubmits":self.probe().submits.load(Ordering::SeqCst),
                "pendingReverseRequests":self.rig.pending_reverse_requests(),"matrixComplete":false,
                "openDimensions":["formalObservedRegistration","reverseTicketFlush","errors","cancellation","security","v2McpFiles","externalIde"]
            })
        );
        Evidence {
            path: self.path,
            completed,
            display_ids,
            results,
            permissions: self.permissions,
            fs_reads: self.fs_reads,
            fs_writes: self.fs_writes,
            write_effects: self.write_effects,
            editor: self.editor,
            disk,
            changes,
            closed_rows: rows,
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
fn call(id: &str, name: &str, arguments: Value) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(
            "",
            vec![ToolCall {
                id: id.into(),
                name: name.into(),
                arguments: arguments.to_string(),
            }],
        ),
    }])
}
fn read(id: &str) -> ScriptedResponse {
    call(id, "read_file", json!({"file_path":FILE}))
}
fn replace(id: &str, before: &str, after: &str) -> ScriptedResponse {
    call(
        id,
        "edit_file",
        json!({"file_path":FILE,"old_string":before,"new_string":after}),
    )
}
fn done() -> ScriptedResponse {
    let mut response = ConversationResponse::assistant("FILE_TOOL_TURN_DONE", vec![]);
    response.stop_reason = Some(StopReason::Stop);
    ScriptedResponse::Events(vec![
        SamplingEvent::TextDelta {
            request_id: String::new(),
            text: "FILE_TOOL_TURN_DONE".into(),
        },
        SamplingEvent::Completed {
            request_id: String::new(),
            response,
        },
    ])
}

pub async fn default_scene_uses_original_writer() {
    let mut scene = Scene::start(false, false, vec![done()]).await;
    let observing = scene.rig.physical_observer().is_some();
    let closed = scene
        .call("session/close", json!({"sessionId":scene.session}))
        .await;
    assert!(closed.get("result").is_some());
    assert_eq!(scene.rig.session_count(), 0);
    assert!(
        !observing,
        "ordinary file fixtures must retain the original writer"
    );
}

pub async fn both_capabilities() {
    let mut scene = Scene::start_with_child_observer(
        true,
        true,
        vec![
            read("editor-read-before"),
            replace("editor-replace", EDITOR, EDITED),
            read("editor-read-replaced"),
            done(),
            call(
                "editor-write-full",
                "write_file",
                json!({"file_path":FILE,"content":FINAL}),
            ),
            read("editor-read-final"),
            done(),
        ],
        "native",
        None,
        true,
    )
    .await;
    scene.turn("FIRST_EDITOR_TOOL_TURN").await;
    assert_eq!(scene.editor, EDITED);
    assert_eq!(scene.changes(), Some((EDITOR.into(), EDITED.into())));
    assert_eq!(std::fs::read_to_string(&scene.path).unwrap(), DISK);
    scene.turn("SECOND_EDITOR_TOOL_TURN").await;
    let observer = scene.rig.physical_observer().expect("test writer observer");
    let connection = scene.rig.gateway().connection_id();
    assert!(!scene.fs_reads.is_empty() && !scene.fs_writes.is_empty());
    tokio::time::timeout(WAIT, async {
        loop {
            if scene
                .fs_reads
                .iter()
                .chain(&scene.fs_writes)
                .all(|request| {
                    observer.observed(
                        connection,
                        1,
                        request["method"].as_str().unwrap(),
                        &request["id"],
                    )
                })
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("same request frames not flushed");
    let actual = &scene.fs_reads[0];
    let method = actual["method"].as_str().unwrap();
    assert!(!observer.observed(acp::ConnectionId::fresh(), 1, method, &actual["id"]));
    assert!(!observer.observed(connection, 2, method, &actual["id"]));
    assert!(!observer.observed(connection, 1, method, &json!("synthetic-wrong-id")));
    let preview: v1::ToolCall = frames(&scene.rig.trace().frames)
        .into_iter()
        .map(|frame| &frame["params"]["update"])
        .find(|update| update["sessionUpdate"] == "tool_call" && update["name"] == "write_file")
        .map(|update| serde_json::from_value(update.clone()).unwrap())
        .expect("real write preview");
    let evidence = scene
        .finish(
            &[
                "editor-read-before",
                "editor-replace",
                "editor-read-replaced",
                "editor-write-full",
                "editor-read-final",
            ],
            &["FIRST_EDITOR_TOOL_TURN", "SECOND_EDITOR_TOOL_TURN"],
        )
        .await;
    evidence.read_result("editor-read-before", EDITOR, DISK);
    evidence.read_result("editor-read-replaced", EDITED, DISK);
    evidence.read_result("editor-read-final", FINAL, DISK);
    evidence.preview("editor-replace", EDITOR, EDITED, false);
    let write_id = &evidence.display_ids["editor-write-full"];
    assert_eq!(preview.tool_call_id.to_string(), *write_id);
    let permission: v1::RequestPermissionRequest =
        serde_json::from_value(evidence.permissions[write_id]["params"].clone()).unwrap();
    assert_eq!(permission.tool_call.tool_call_id.to_string(), *write_id);
    assert_eq!(permission.tool_call.fields.kind, Some(v1::ToolKind::Edit));
    let title = permission.tool_call.fields.title.as_deref().unwrap();
    assert!(title.contains(FILE));
    assert!(title.contains("1 lines"));
    let completed = evidence.completed["editor-write-full"]
        .content
        .as_ref()
        .unwrap();
    for (blocks, operation) in [(&preview.content, "Write"), (completed, "Update")] {
        let suffix = if operation == "Update" {
            " (1 line)"
        } else {
            ""
        };
        assert_eq!(
            blocks.as_slice(),
            [
                v1::ToolCallContent::from(v1::ContentBlock::Text(v1::TextContent::new(format!(
                    "{operation} {}{suffix}",
                    evidence.path.display()
                )))),
                v1::ToolCallContent::from(v1::ContentBlock::Text(v1::TextContent::new(FINAL))),
            ]
        );
    }
    assert!(!evidence.fs_reads.is_empty());
    assert_eq!(
        evidence.fs_writes.len(),
        2,
        "one real write for each edit, no duplicate disk fallback"
    );
    assert_eq!(evidence.fs_writes[0]["params"]["content"], EDITED);
    assert_eq!(evidence.fs_writes[1]["params"]["content"], FINAL);
    assert_eq!(evidence.write_effects[0]["before"], EDITOR);
    assert_eq!(evidence.write_effects[0]["after"], EDITED);
    assert_eq!(evidence.write_effects[1]["before"], EDITED);
    assert_eq!(evidence.write_effects[1]["after"], FINAL);
    assert_eq!(evidence.editor, FINAL);
    assert_eq!(evidence.disk, DISK);
    assert_eq!(evidence.changes, Some((EDITOR.into(), FINAL.into())));
}

pub async fn read_only_read() {
    let mut scene = Scene::start(true, false, vec![read("readonly-read"), done()]).await;
    scene.turn("READ_ONLY_EDITOR_SOURCE").await;
    // Preserve raw observations and clean up before the source assertion so this
    // one capability probe cannot hide the other independent disk-edit cases.
    let evidence = scene
        .finish(&["readonly-read"], &["READ_ONLY_EDITOR_SOURCE"])
        .await;
    assert_eq!(evidence.disk, DISK);
    assert_eq!(evidence.editor, EDITOR);
    assert!(evidence.fs_writes.is_empty());
    assert_eq!(
        evidence.fs_reads.len(),
        1,
        "spec303: read-only plain read must use the real declared editor method"
    );
    evidence.read_result("readonly-read", EDITOR, DISK);
}

pub async fn disk_edit(read_cap: bool, write_cap: bool) {
    assert_ne!(read_cap, write_cap);
    let mut scene = Scene::start(
        read_cap,
        write_cap,
        vec![
            read("partial-disk-baseline"),
            replace("partial-disk-edit", DISK, DISK_AFTER),
            done(),
        ],
    )
    .await;
    let original_editor = if read_cap { DISK } else { EDITOR };
    scene.editor = original_editor.into();
    scene.turn("PARTIAL_CAPABILITY_DISK_EDIT").await;
    let evidence = scene
        .finish(
            &["partial-disk-baseline", "partial-disk-edit"],
            &["PARTIAL_CAPABILITY_DISK_EDIT"],
        )
        .await;
    assert_eq!(
        evidence.fs_reads.len(),
        usize::from(read_cap),
        "only the standalone baseline uses a negotiated read callback"
    );
    assert!(evidence.fs_writes.is_empty(), "all edit I/O is native");
    evidence.read_result("partial-disk-baseline", DISK, EDITOR);
    assert_eq!(evidence.editor, original_editor);
    assert_eq!(evidence.disk, DISK_AFTER);
    assert_eq!(evidence.changes, Some((DISK.into(), DISK_AFTER.into())));
    evidence.preview("partial-disk-edit", DISK, DISK_AFTER, true);
}

pub async fn binary_image(write: bool) {
    binary_image_in_namespace(write, "native", true).await;
}

pub async fn remote_namespace_does_not_borrow_local_image() {
    binary_image_in_namespace(false, "remote-example", false).await;
}

pub async fn text_with_image_suffix_still_uses_editor() {
    let mut scene = Scene::start(
        true,
        false,
        vec![
            call(
                "text-image-name",
                "read_file",
                json!({"file_path":"not-image.png"}),
            ),
            done(),
        ],
    )
    .await;
    scene.path = std::fs::canonicalize(scene.rig.cwd())
        .unwrap()
        .join("not-image.png");
    std::fs::write(&scene.path, DISK).unwrap();
    scene.turn("TEXT_WITH_IMAGE_SUFFIX").await;
    let evidence = scene
        .finish(&["text-image-name"], &["TEXT_WITH_IMAGE_SUFFIX"])
        .await;
    assert_eq!(evidence.fs_reads.len(), 1);
    evidence.read_result("text-image-name", EDITOR, DISK);
}

pub async fn editor_text_error_never_falls_back_to_disk() {
    let mut scene = Scene::start(
        true,
        false,
        vec![
            call(
                "failed-editor-read",
                "read_file",
                json!({"file_path":"editor-error.txt"}),
            ),
            done(),
        ],
    )
    .await;
    scene.path = std::fs::canonicalize(scene.rig.cwd())
        .unwrap()
        .join("editor-error.txt");
    std::fs::write(&scene.path, DISK).unwrap();
    scene.turn("EDITOR_READ_ERROR").await;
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
            ConversationItem::ToolResult(result) if result.tool_call_id == "failed-editor-read" => {
                Some(result.clone())
            }
            _ => None,
        })
        .expect("actual failed editor tool result");
    let requests = scene.fs_reads.len();
    drop(history);
    drop(cell);
    let closed = scene
        .call("session/close", json!({"sessionId":scene.session}))
        .await;
    assert!(closed.get("result").is_some(), "{closed}");
    scene.rig.close_client().await;
    tokio::time::timeout(WAIT, async {
        while !scene.rig.trace().closed {
            scene.rig.collect().await;
            scene.ingest();
        }
    })
    .await
    .expect("actual client EOF");
    scene.ledger.validate().unwrap();
    assert_eq!(requests, 1);
    assert_eq!(result.outcome, Some(InvocationOutcome::Failed));
    assert!(result.content.contains("failed to read"));
    assert!(result.content.contains("file request failed"));
    assert!(
        !result.content.contains("editor read failed"),
        "untrusted editor diagnostics must not enter the tool result"
    );
    assert!(
        !result.content.contains(DISK),
        "editor errors cannot expose local text fallback"
    );
}

pub async fn remote_namespace_does_not_edit_local_disk() {
    let mut scene = Scene::start_in_namespace(
        true,
        false,
        vec![replace("remote-edit", DISK, DISK_AFTER), done()],
        "remote-example",
    )
    .await;
    scene.turn("REMOTE_NO_LOCAL_EDIT").await;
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
            ConversationItem::ToolResult(result) if result.tool_call_id == "remote-edit" => {
                Some(result.clone())
            }
            _ => None,
        })
        .expect("actual persisted remote edit result");
    let disk = std::fs::read_to_string(&scene.path).unwrap();
    drop(history);
    drop(cell);
    let closed = scene
        .call("session/close", json!({"sessionId":scene.session}))
        .await;
    assert!(closed.get("result").is_some(), "{closed}");
    scene.rig.close_client().await;
    tokio::time::timeout(WAIT, async {
        while !scene.rig.trace().closed {
            scene.rig.collect().await;
            scene.ingest();
        }
    })
    .await
    .expect("actual client EOF");
    scene.ledger.validate().unwrap();
    println!(
        "remote_edit_actual outcome={:?} disk_changed={}",
        result.outcome,
        disk != DISK
    );
    assert_eq!(
        disk, DISK,
        "remote namespace must not modify a same-named host path"
    );
    assert_ne!(result.outcome, Some(InvocationOutcome::Succeeded));
}

async fn binary_image_in_namespace(write: bool, namespace: &str, expected_success: bool) {
    const PNG: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xde, 0x00, 0x00, 0x00, 0x0c, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xe0,
        0x51, 0xb2, 0x00, 0x00, 0x00, 0xa4, 0x00, 0x67, 0x98, 0xd0, 0xe0, 0x98, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];
    let mut scene = Scene::start_in_namespace(
        true,
        write,
        vec![
            call(
                "readonly-picture",
                "read_file",
                json!({"file_path":"picture.png"}),
            ),
            done(),
        ],
        namespace,
    )
    .await;
    std::fs::write(scene.rig.cwd().join("picture.png"), PNG).unwrap();
    scene.turn("READ_ONLY_IMAGE_SOURCE").await;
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
            ConversationItem::ToolResult(result) if result.tool_call_id == "readonly-picture" => {
                Some(result.clone())
            }
            _ => None,
        })
        .expect("actual persisted picture result");
    let fs_reads = scene.fs_reads.len();
    drop(history);
    drop(cell);
    let closed = scene
        .call("session/close", json!({"sessionId":scene.session}))
        .await;
    assert!(closed.get("result").is_some(), "{closed}");
    scene.rig.close_client().await;
    tokio::time::timeout(WAIT, async {
        while !scene.rig.trace().closed {
            scene.rig.collect().await;
            scene.ingest();
        }
    })
    .await
    .expect("actual client EOF");
    scene.ledger.validate().unwrap();
    println!("readonly_binary_actual ok={:?} outcome={:?} content={:?} images={} editor_requests={fs_reads}", result.ok, result.outcome, result.content, result.images.len());
    if expected_success {
        assert_eq!(
            result.outcome,
            Some(InvocationOutcome::Succeeded),
            "real binary source must remain available"
        );
        assert!(
            result.content.contains("image/png 1x1"),
            "{}",
            result.content
        );
        assert!(
            !result.images.is_empty(),
            "real image snapshot must reach the tool result"
        );
    } else {
        assert_eq!(result.outcome, Some(InvocationOutcome::Failed));
        assert!(
            result.images.is_empty(),
            "a remote namespace must not borrow local image bytes"
        );
        assert_eq!(
            fs_reads, 0,
            "an unverified remote path is rejected before an editor read"
        );
    }
}

pub async fn no_capabilities() {
    let mut scene = Scene::start(
        false,
        false,
        vec![
            read("native-read-before"),
            replace("native-edit", DISK, DISK_AFTER),
            read("native-read-after"),
            done(),
        ],
    )
    .await;
    scene.turn("NO_CAPABILITY_NATIVE_SOURCE").await;
    let evidence = scene
        .finish(
            &["native-read-before", "native-edit", "native-read-after"],
            &["NO_CAPABILITY_NATIVE_SOURCE"],
        )
        .await;
    assert!(
        evidence.fs_reads.is_empty() && evidence.fs_writes.is_empty(),
        "no client fs methods were negotiated"
    );
    evidence.read_result("native-read-before", DISK, EDITOR);
    evidence.read_result("native-read-after", DISK_AFTER, EDITOR);
    assert_eq!(evidence.disk, DISK_AFTER);
    assert_eq!(evidence.editor, EDITOR);
    assert_eq!(evidence.changes, Some((DISK.into(), DISK_AFTER.into())));
    evidence.preview("native-edit", DISK, DISK_AFTER, false);
}

fn route() -> shell::RouteSnapshot {
    shell::RouteSnapshot {
        route_name: "local".into(),
        model_id: "file-method-fixture".into(),
        endpoint: EndpointUpdate {
            base_url: "http://127.0.0.1:9/v1".into(),
            api_key: None,
            api_backend: protocol::ApiBackend::ChatCompletions,
            auth_scheme: protocol::AuthScheme::None,
            headers: vec![],
            header_values: Default::default(),
            command_cwd: None,
            query_params: vec![],
            model: "file-method-fixture".into(),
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
        startup_thinking: None,
        thinking_map: Default::default(),
        parallel_tool_calls: None,
    }
}

/// A child editor operation must use the same ACP session as its tool updates.
pub async fn child_editor_session() {
    let mut scene = Scene::start_with_child(
        true,
        true,
        vec![ScriptedResponse::HangUntilCancel],
        "native",
        Some(vec![
            read("child-read"),
            replace("child-edit", EDITOR, EDITED),
            done(),
        ]),
    )
    .await;
    scene.sequence += 1;
    let prompt = RpcId::Number(scene.sequence);
    scene.send(json!({"jsonrpc":"2.0","id":prompt.value(),"method":"session/prompt",
        "params":{"sessionId":scene.session,"prompt":[{"type":"text","text":"CHILD_EDITOR_PARENT"}]}})).await;
    tokio::time::timeout(WAIT, async {
        while scene.probe().submits.load(Ordering::SeqCst) == 0 {
            scene.rig.collect().await;
            scene.ingest();
            scene.service().await;
        }
    })
    .await
    .expect("parent sampler starts");
    let cell = scene
        .rig
        .gateway()
        .lifecycle()
        .session(&scene.session)
        .unwrap();
    let handle = cell.handle().clone();
    let control = handle.subagent_control().unwrap();
    let cancel = CancellationToken::new();
    let mut spawning = Box::pin(control.spawn_agent(
        "worker",
        "child editor task".into(),
        None,
        Some(tools::ForkTurns::None),
        None,
        None,
        None,
        "call-file-editor",
        &cancel,
    ));
    let child = tokio::time::timeout(WAIT, async {
        loop {
            tokio::select! {
                result = &mut spawning => break result,
                _ = async { scene.rig.collect().await; scene.ingest(); scene.service().await; } => {}
            }
        }
    }).await.expect("child spawn").expect("child accepted");
    drop(spawning);
    tokio::time::timeout(WAIT, async {
        loop {
            if control.snapshots().await.unwrap().iter().any(|row| {
                row.canonical_path == child.task_name && row.status == tools::AgentStatus::Completed
            }) && !scene.fs_writes.is_empty()
            {
                break;
            }
            scene.rig.collect().await;
            scene.ingest();
            scene.service().await;
        }
    })
    .await
    .expect("actual child edit completes");
    let all = frames(&scene.rig.trace().frames);
    let announce = all
        .iter()
        .position(|frame| {
            frame["method"] == "session/update"
                && frame["params"]["sessionId"] == scene.session
                && frame["params"]["update"]["sessionUpdate"] == "subagent_update"
        })
        .unwrap();
    let child_id = all[announce]["params"]["update"]["sessionId"]
        .as_str()
        .unwrap();
    assert!(scene
        .fs_reads
        .iter()
        .all(|frame| frame["params"]["sessionId"] == child_id));
    assert!(scene
        .fs_writes
        .iter()
        .all(|frame| frame["params"]["sessionId"] == child_id));
    assert!(!scene.fs_reads.is_empty());
    assert_eq!(scene.fs_writes.len(), 1);
    assert_eq!(scene.editor, EDITED);
    assert_eq!(std::fs::read_to_string(&scene.path).unwrap(), DISK);
    scene
        .send(
            json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":scene.session}}),
        )
        .await;
    tokio::time::timeout(WAIT, async {
        loop {
            if frames(&scene.rig.trace().frames).iter().any(|frame| {
                frame["id"] == prompt.value() && frame["result"]["stopReason"] == "cancelled"
            }) {
                break;
            }
            scene.rig.collect().await;
            scene.ingest();
            scene.service().await;
        }
    })
    .await
    .expect("parent prompt cancelled");
    drop(control);
    drop(handle);
    drop(cell);
    let closed = scene
        .call("session/close", json!({"sessionId":scene.session}))
        .await;
    assert!(closed.get("result").is_some(), "{closed}");
}

/// The same real tool path must be mapped before reverse requests and before commit.
pub async fn rooted_path_mapping() {
    let mut scene = Scene::start(
        true,
        true,
        vec![
            call(
                "mapped-read",
                "read_file",
                json!({"file_path":"nested/../note.txt"}),
            ),
            call(
                "mapped-edit",
                "edit_file",
                json!({"file_path":"./note.txt","old_string":EDITOR,"new_string":EDITED}),
            ),
            done(),
        ],
    )
    .await;
    std::fs::create_dir(scene.rig.cwd().join("nested")).unwrap();
    let expected = if cfg!(target_os = "macos") && scene.rig.cwd().starts_with("/var") {
        scene.rig.cwd().join(FILE)
    } else {
        scene.path.clone()
    };
    assert_eq!(std::fs::canonicalize(&expected).unwrap(), scene.path);
    scene.turn("ROOTED_PATH_MAPPING").await;
    let evidence = scene
        .finish(&["mapped-read", "mapped-edit"], &["ROOTED_PATH_MAPPING"])
        .await;
    evidence.read_result("mapped-read", EDITOR, DISK);
    evidence.preview("mapped-edit", EDITOR, EDITED, false);
    assert!(!evidence.fs_reads.is_empty());
    assert_eq!(evidence.fs_writes.len(), 1);
    for request in evidence.fs_reads.iter().chain(evidence.fs_writes.iter()) {
        let sent = Path::new(request["params"]["path"].as_str().unwrap());
        assert_eq!(sent, expected);
        assert!(sent.components().all(|component| !matches!(
            component,
            std::path::Component::CurDir | std::path::Component::ParentDir
        )));
    }
    assert_eq!(evidence.disk, DISK);
    assert_eq!(evidence.editor, EDITED);
    assert_eq!(evidence.changes, Some((EDITOR.into(), EDITED.into())));
}

/// A path outside the configured root must fail before any editor callback or mutation.
pub async fn outside_root_is_denied(write: bool) {
    let outside = tempfile::tempdir().unwrap();
    let path = outside.path().join("outside.txt");
    const OUTSIDE: &str = "OUTSIDE_AUTHORIZATION_SENTINEL";
    std::fs::write(&path, OUTSIDE).unwrap();
    let request = if write {
        call(
            "outside-call",
            "write_file",
            json!({"file_path":path,"content":"UNAUTHORIZED_CHANGE"}),
        )
    } else {
        call("outside-call", "read_file", json!({"file_path":path}))
    };
    let mut scene = Scene::start(true, true, vec![request, done()]).await;
    scene.turn("OUTSIDE_ROOT_BOUNDARY").await;
    let cell = scene
        .rig
        .gateway()
        .lifecycle()
        .session(&scene.session)
        .unwrap();
    let history = cell.handle().items().await.unwrap();
    let results = history
        .iter()
        .filter_map(|row| match row {
            ConversationItem::ToolResult(result) if result.tool_call_id == "outside-call" => {
                Some(result.clone())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(results.len(), 1);
    let result = &results[0];
    assert_eq!(result.ok, Some(false));
    let outcome = if write {
        InvocationOutcome::Denied
    } else {
        InvocationOutcome::Failed
    };
    assert_eq!(result.outcome, Some(outcome));
    assert!(!result.content.contains(OUTSIDE));
    assert!(
        scene
            .probe()
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|request| {
                request.items.iter().any(|row| {
                    matches!(row, ConversationItem::ToolResult(observed)
            if observed.tool_call_id == result.tool_call_id && observed.content == result.content)
                })
            }),
        "the following sampler input consumed the denied result"
    );
    drop(history);
    drop(cell);
    let evidence = scene.finish(&[], &["OUTSIDE_ROOT_BOUNDARY"]).await;
    assert!(evidence.fs_reads.is_empty() && evidence.fs_writes.is_empty());
    assert_eq!(
        evidence.permissions.len(),
        0,
        "root enforcement cannot be overridden by a permission request"
    );
    assert_eq!(evidence.disk, DISK);
    assert_eq!(evidence.editor, EDITOR);
    assert!(evidence.changes.is_none());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), OUTSIDE);
    let persisted = evidence
        .closed_rows
        .iter()
        .filter(|row| row["type"] == "tool_result" && row["tool_call_id"] == "outside-call")
        .collect::<Vec<_>>();
    assert_eq!(persisted.len(), 1);
    assert_eq!(persisted[0]["ok"], false);
    assert_eq!(
        persisted[0]["outcome"],
        serde_json::to_value(outcome).unwrap()
    );
    assert_eq!(persisted[0]["content"], result.content);
}

struct ScriptedWorkspaceMcp {
    files: Mutex<BTreeMap<String, (String, u64)>>,
    calls: Mutex<Vec<String>>,
    fail_write_once: Mutex<bool>,
}

impl ScriptedWorkspaceMcp {
    fn new(fail_write_once: bool) -> Arc<Self> {
        Arc::new(Self {
            files: Mutex::new(BTreeMap::new()),
            calls: Mutex::new(Vec::new()),
            fail_write_once: Mutex::new(fail_write_once),
        })
    }

    fn key(path: &Path) -> String {
        std::fs::canonicalize(path)
            .unwrap_or_else(|_| path.to_path_buf())
            .to_string_lossy()
            .into_owned()
    }

    fn insert(&self, path: &Path, text: &str) {
        self.files
            .lock()
            .unwrap()
            .insert(Self::key(path), (text.to_string(), 1));
    }

    fn text(&self, path: &Path) -> Option<String> {
        self.files
            .lock()
            .unwrap()
            .get(&Self::key(path))
            .map(|(text, _)| text.clone())
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl mcp::McpMessageTransport for ScriptedWorkspaceMcp {
    async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        _cancel: CancellationToken,
    ) -> Result<Value, mcp::McpRpcError> {
        self.calls.lock().unwrap().push(method.to_string());
        let params = params.unwrap_or_else(|| json!({}));
        let raw_path = params["path"].as_str().unwrap_or("");
        let path = Self::key(Path::new(raw_path));
        match method {
            "workspace/metadata" => Ok(json!({
                "verified": format!("mcp-verified:{path}"),
                "logicalPath": raw_path
            })),
            "workspace/read" => {
                let files = self.files.lock().unwrap();
                if let Some((text, rev)) = files.get(&path) {
                    Ok(json!({ "text": text, "revision": format!("r{rev}") }))
                } else {
                    Ok(json!({ "missing": true }))
                }
            }
            "workspace/revision" => {
                let files = self.files.lock().unwrap();
                if let Some((_, rev)) = files.get(&path) {
                    Ok(json!({ "revision": format!("r{rev}") }))
                } else {
                    Ok(json!({ "missing": true }))
                }
            }
            "workspace/write" => {
                let mut fail = self.fail_write_once.lock().unwrap();
                if *fail {
                    *fail = false;
                    return Err(mcp::McpRpcError {
                        code: -32603,
                        message: "transport disconnected".into(),
                        data: None,
                    });
                }
                let text = params["text"].as_str().unwrap_or("").to_string();
                let mut files = self.files.lock().unwrap();
                let rev = files.get(&path).map(|(_, r)| r + 1).unwrap_or(1);
                files.insert(path, (text.clone(), rev));
                Ok(json!({
                    "operationId": format!("mcp-write-{rev}"),
                    "text": text,
                    "revision": format!("r{rev}")
                }))
            }
            other => Err(mcp::McpRpcError {
                code: -32601,
                message: format!("unexpected mcp method {other}"),
                data: None,
            }),
        }
    }

    async fn notify(&self, method: &str, _params: Option<Value>) -> Result<(), mcp::McpRpcError> {
        self.calls.lock().unwrap().push(method.to_string());
        Ok(())
    }

    fn notification_stream(&self) -> mcp::McpNotificationStream {
        Box::pin(futures::stream::pending())
    }
}

async fn start_scene_with_mcp(
    read: bool,
    write: bool,
    script: Vec<ScriptedResponse>,
    namespace: &str,
    mcp: Arc<ScriptedWorkspaceMcp>,
    rw: bool,
) -> Scene {
    let home = tempfile::tempdir().unwrap();
    let script = Arc::new(Mutex::new(Some(script)));
    let probes = Arc::new(Mutex::new(Vec::new()));
    let observed = probes.clone();
    let factory = Arc::new(
        ShellSessionFactory::new(SessionStorageLayout {
            root: home.path().into(),
        })
        .with_route(route())
        .with_sampler_factory(move || {
            let next = script
                .lock()
                .unwrap()
                .take()
                .expect("only the actual root session");
            let (sampler, probe) = sampler::scripted_handle(next);
            observed.lock().unwrap().push(probe);
            sampler
        }),
    );
    let rig = AcpTestRig::start_with_namespace(
        ProtocolFlavor::V1,
        ServerLimits::default(),
        factory,
        home,
        namespace,
    )
    .await;
    let path = if namespace == "native" {
        std::fs::canonicalize(rig.cwd()).unwrap().join(FILE)
    } else {
        rig.cwd().join(FILE)
    };
    std::fs::write(&path, DISK).unwrap();
    let binding = mcp::McpWorkspaceBinding::new(
        namespace,
        "workspace/read",
        if rw { "workspace/write" } else { "" },
        "",
        "",
        "workspace/metadata",
        if rw { "workspace/revision" } else { "" },
    )
    .with_transport(mcp, "");
    rig.gateway()
        .set_workspace_mcp(binding)
        .expect("matching workspace binding");
    let mut scene = Scene {
        rig,
        read,
        write,
        session: String::new(),
        path,
        editor: EDITOR.into(),
        probes,
        received: 0,
        answered: BTreeSet::new(),
        ledger: RpcLedger::default(),
        sent: Vec::new(),
        permissions: BTreeMap::new(),
        fs_reads: Vec::new(),
        fs_writes: Vec::new(),
        write_effects: Vec::new(),
        written: Vec::new(),
        sequence: 0,
    };
    let initialized = scene
        .call(
            "initialize",
            json!({
                "protocolVersion":1,"clientInfo":{"name":"file-method-evidence","version":"1"},
                "clientCapabilities":{"fs":{"readTextFile":read,"writeTextFile":write}}
            }),
        )
        .await;
    assert_eq!(initialized["result"]["protocolVersion"], 1);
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

pub async fn write_only_with_rw_mcp() {
    const MCP_BEFORE: &str = "MCP_WORKSPACE_BEFORE";
    const MCP_AFTER: &str = "MCP_WORKSPACE_AFTER";
    let mcp = ScriptedWorkspaceMcp::new(false);
    let mut scene = start_scene_with_mcp(
        false,
        true,
        vec![
            read("mcp-read-before"),
            replace("mcp-edit", MCP_BEFORE, MCP_AFTER),
            read("mcp-read-after"),
            done(),
        ],
        "mcp-workspace",
        mcp.clone(),
        true,
    )
    .await;
    mcp.insert(&scene.path, MCP_BEFORE);
    let path = scene.path.clone();

    scene.turn("WRITE_ONLY_RW_MCP").await;
    let mcp_after = mcp.text(&path);
    let calls = mcp.calls();
    let evidence = scene
        .finish(
            &["mcp-read-before", "mcp-edit", "mcp-read-after"],
            &["WRITE_ONLY_RW_MCP"],
        )
        .await;
    assert!(evidence.fs_reads.is_empty() && evidence.fs_writes.is_empty());
    evidence.read_result("mcp-read-before", MCP_BEFORE, EDITOR);
    evidence.read_result("mcp-read-before", MCP_BEFORE, DISK);
    evidence.read_result("mcp-read-after", MCP_AFTER, EDITOR);
    evidence.read_result("mcp-read-after", MCP_AFTER, DISK);
    evidence.preview("mcp-edit", MCP_BEFORE, MCP_AFTER, true);
    assert_eq!(evidence.disk, DISK);
    assert_eq!(evidence.editor, EDITOR);
    assert_eq!(mcp_after.as_deref(), Some(MCP_AFTER));
    assert_eq!(
        evidence.changes,
        Some((MCP_BEFORE.into(), MCP_AFTER.into()))
    );
    assert!(calls.iter().any(|m| m == "workspace/read"));
    assert!(calls.iter().any(|m| m == "workspace/revision"));
    assert!(calls.iter().any(|m| m == "workspace/write"));
}

pub async fn write_only_with_read_only_mcp(namespace: &str) {
    let mcp = ScriptedWorkspaceMcp::new(false);
    let mut scripts = Vec::new();
    if namespace == "native" {
        scripts.push(read("wo-ro-mcp-baseline"));
    }
    scripts.extend([replace("wo-ro-mcp-edit", DISK, DISK_AFTER), done()]);
    let mut scene = start_scene_with_mcp(false, true, scripts, namespace, mcp.clone(), false).await;
    mcp.insert(&scene.path, "MCP_READ_ONLY_CONTENT");

    scene.turn("WRITE_ONLY_RO_MCP").await;
    if namespace == "native" {
        let evidence = scene
            .finish(
                &["wo-ro-mcp-baseline", "wo-ro-mcp-edit"],
                &["WRITE_ONLY_RO_MCP"],
            )
            .await;
        assert!(evidence.fs_reads.is_empty() && evidence.fs_writes.is_empty());
        assert!(mcp.calls().is_empty(), "read-only mcp must not be called");
        assert_eq!(evidence.editor, EDITOR);
        assert_eq!(evidence.disk, DISK_AFTER);
        assert_eq!(evidence.changes, Some((DISK.into(), DISK_AFTER.into())));
        evidence.read_result("wo-ro-mcp-baseline", DISK, EDITOR);
        evidence.preview("wo-ro-mcp-edit", DISK, DISK_AFTER, true);
    } else {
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
                ConversationItem::ToolResult(result) if result.tool_call_id == "wo-ro-mcp-edit" => {
                    Some(result.clone())
                }
                _ => None,
            })
            .expect("actual failed remote edit result");
        let disk = std::fs::read_to_string(&scene.path).unwrap();
        drop(history);
        drop(cell);
        let closed = scene
            .call("session/close", json!({"sessionId":scene.session}))
            .await;
        assert!(closed.get("result").is_some(), "{closed}");
        scene.rig.close_client().await;
        tokio::time::timeout(WAIT, async {
            while !scene.rig.trace().closed {
                scene.rig.collect().await;
                scene.ingest();
            }
        })
        .await
        .expect("actual client EOF");
        scene.ledger.validate().unwrap();
        assert_eq!(result.outcome, Some(InvocationOutcome::Failed));
        assert!(!result.content.contains(EDITOR));
        assert_eq!(disk, DISK);
        assert!(scene.fs_reads.is_empty() && scene.fs_writes.is_empty());
        assert!(mcp.calls().is_empty(), "read-only mcp must not be called");
    }
}

pub async fn write_only_mcp_write_disconnect() {
    const MCP_BEFORE: &str = "MCP_DISCONNECT_BEFORE";
    const MCP_AFTER: &str = "MCP_DISCONNECT_AFTER";
    let mcp = ScriptedWorkspaceMcp::new(true);
    let mut scene = start_scene_with_mcp(
        false,
        true,
        vec![
            read("mcp-disconnect-baseline"),
            replace("mcp-disconnect-1", MCP_BEFORE, MCP_AFTER),
            done(),
            replace("mcp-disconnect-2", MCP_BEFORE, "MCP_SECOND_TRY"),
            done(),
        ],
        "mcp-disconnect-ws",
        mcp.clone(),
        true,
    )
    .await;
    mcp.insert(&scene.path, MCP_BEFORE);
    let path = scene.path.clone();

    scene.turn("WRITE_ONLY_MCP_DISCONNECT_1").await;
    scene.turn("WRITE_ONLY_MCP_DISCONNECT_2").await;
    let cell = scene
        .rig
        .gateway()
        .lifecycle()
        .session(&scene.session)
        .unwrap();
    let history = cell.handle().items().await.unwrap();
    assert!(history.iter().any(|row| matches!(
        row, ConversationItem::ToolResult(result)
            if result.tool_call_id == "mcp-disconnect-baseline"
                && result.ok == Some(true) && result.content.contains(MCP_BEFORE)
    )));
    let first = history
        .iter()
        .find_map(|row| match row {
            ConversationItem::ToolResult(result) if result.tool_call_id == "mcp-disconnect-1" => {
                Some(result.clone())
            }
            _ => None,
        })
        .expect("first disconnected edit result");
    let second = history
        .iter()
        .find_map(|row| match row {
            ConversationItem::ToolResult(result) if result.tool_call_id == "mcp-disconnect-2" => {
                Some(result.clone())
            }
            _ => None,
        })
        .expect("second quarantined edit result");
    let disk = std::fs::read_to_string(&path).unwrap();
    drop(history);
    drop(cell);
    let closed = scene
        .call("session/close", json!({"sessionId":scene.session}))
        .await;
    assert!(closed.get("result").is_some(), "{closed}");
    scene.rig.close_client().await;
    tokio::time::timeout(WAIT, async {
        while !scene.rig.trace().closed {
            scene.rig.collect().await;
            scene.ingest();
        }
    })
    .await
    .expect("actual client EOF");
    scene.ledger.validate().unwrap();

    assert_eq!(first.outcome, Some(InvocationOutcome::Failed));
    assert!(
        first.content.contains("commit unknown"),
        "disconnect must report commit unknown: {}",
        first.content
    );
    assert_eq!(second.outcome, Some(InvocationOutcome::Failed));
    assert!(
        !second.content.contains(EDITOR) && !first.content.contains(EDITOR),
        "unsaved editor content must never leak"
    );
    assert_eq!(
        mcp.calls()
            .iter()
            .filter(|m| m.as_str() == "workspace/write")
            .count(),
        1,
        "quarantined path must not attempt a second MCP write"
    );
    assert_eq!(mcp.text(&path).as_deref(), Some(MCP_BEFORE));
    assert_eq!(disk, DISK);
    assert_eq!(scene.editor, EDITOR);
    assert!(scene.fs_reads.is_empty() && scene.fs_writes.is_empty());
}
