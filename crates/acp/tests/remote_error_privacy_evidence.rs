//! Privacy probe through the real ACP SDK, session actor, native tools, scripted
//! sampler and durable session. The MCP server is a controlled stdio child.
//! This does not assert external IDE/provider behavior or production CLI stderr.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use acp::{ProtocolFlavor, ServerLimits, SessionStorageLayout, ShellSessionFactory};
use mcp::{McpClient, McpServerConfig, McpServerRole, McpWorkspaceBinding};
use protocol::{ConversationItem, ConversationResponse, StopReason, ToolCall};
use sampler::{EndpointUpdate, SamplingEvent, ScriptedProbe, ScriptedResponse};
use serde_json::{json, Value};
use shell::RouteSnapshot;
use tokio_util::sync::CancellationToken;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

mod common;
use common::runtime::AcpTestRig;

const FILE: &str = "privacy.txt";
const PUBLIC_BEFORE: &str = "PUBLIC_EDITOR_BEFORE";
const PUBLIC_AFTER: &str = "PUBLIC_EDITOR_AFTER";
const DONE: &str = "PUBLIC_PRIVACY_TURN_DONE";

struct Capture {
    next: AtomicU64,
    events: Arc<Mutex<Vec<String>>>,
}
impl Subscriber for Capture {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }
    fn max_level_hint(&self) -> Option<tracing::metadata::LevelFilter> {
        Some(tracing::metadata::LevelFilter::TRACE)
    }
    fn new_span(&self, attrs: &Attributes<'_>) -> Id {
        let mut fields = Fields(String::new());
        attrs.record(&mut fields);
        self.events
            .lock()
            .unwrap()
            .push(format!("SPAN {}{}", attrs.metadata().target(), fields.0));
        Id::from_u64(self.next.fetch_add(1, Ordering::Relaxed))
    }
    fn record(&self, _: &Id, values: &Record<'_>) {
        let mut fields = Fields(String::new());
        values.record(&mut fields);
        self.events
            .lock()
            .unwrap()
            .push(format!("SPAN_RECORD{}", fields.0));
    }
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn event(&self, event: &Event<'_>) {
        let mut fields = Fields(String::new());
        event.record(&mut fields);
        self.events.lock().unwrap().push(format!(
            "{} {}{}",
            event.metadata().level(),
            event.metadata().target(),
            fields.0
        ));
    }
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}
struct Fields(String);
impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.0.push_str(&format!(" {}={value:?}", field.name()));
    }
}

#[derive(Clone, Copy, Debug)]
enum Case {
    ClientRead,
    ClientWrite,
    McpRead,
    McpWrite,
}
impl Case {
    fn client(self) -> bool {
        matches!(self, Self::ClientRead | Self::ClientWrite)
    }
    fn write(self) -> bool {
        matches!(self, Self::ClientWrite | Self::McpWrite)
    }
    fn flavor(self) -> ProtocolFlavor {
        if self.client() {
            ProtocolFlavor::V1
        } else {
            ProtocolFlavor::V2
        }
    }
    fn id(self) -> &'static str {
        match self {
            Self::ClientRead => "client-read-privacy",
            Self::ClientWrite => "client-write-privacy",
            Self::McpRead => "mcp-read-privacy",
            Self::McpWrite => "mcp-write-privacy",
        }
    }
    fn canaries(self) -> (&'static str, &'static str) {
        match self {
            Self::ClientRead => (
                "PRIVATE_CLIENT_READ_MESSAGE_8196",
                "PRIVATE_CLIENT_READ_DATA_2347",
            ),
            Self::ClientWrite => (
                "PRIVATE_CLIENT_WRITE_MESSAGE_5741",
                "PRIVATE_CLIENT_WRITE_DATA_6293",
            ),
            Self::McpRead => (
                "PRIVATE_MCP_READ_MESSAGE_7821",
                "PRIVATE_MCP_READ_DATA_1605",
            ),
            Self::McpWrite => (
                "PRIVATE_MCP_WRITE_MESSAGE_3948",
                "PRIVATE_MCP_WRITE_DATA_7256",
            ),
        }
    }
}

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

fn scripts(case: Case) -> Vec<ScriptedResponse> {
    let (name, args) = if case.write() {
        (
            "write_file",
            json!({"file_path":FILE,"content":PUBLIC_AFTER}),
        )
    } else {
        ("read_file", json!({"file_path":FILE}))
    };
    let call = ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(
            "",
            vec![ToolCall {
                id: case.id().into(),
                name: name.into(),
                arguments: args.to_string(),
            }],
        ),
    }]);
    let mut response = ConversationResponse::assistant(DONE, vec![]);
    response.stop_reason = Some(StopReason::Stop);
    let done = ScriptedResponse::Events(vec![
        SamplingEvent::TextDelta {
            request_id: String::new(),
            text: DONE.into(),
        },
        SamplingEvent::Completed {
            request_id: String::new(),
            response,
        },
    ]);
    let mut scripts = Vec::new();
    if case.write() {
        scripts.push(ScriptedResponse::Events(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant(
                "",
                vec![ToolCall {
                    id: "privacy-baseline".into(),
                    name: "read_file".into(),
                    arguments: json!({"file_path":FILE}).to_string(),
                }],
            ),
        }]));
    }
    scripts.extend([call, done]);
    scripts
}

async fn mcp_child(case: Case, cwd: &std::path::Path, marker: &std::path::Path) -> Arc<McpClient> {
    let (message, data) = case.canaries();
    let mut config = McpServerConfig::stdio("privacy-workspace", "python3");
    config.role = McpServerRole::WorkspaceHelper;
    config.args = vec![
        "-u".into(),
        "-c".into(),
        include_str!("remote_error_privacy_support/workspace_server.py").into(),
    ];
    config
        .env
        .insert("PRIVACY_MARKER".into(), marker.display().to_string());
    config.env.insert(
        "PRIVACY_SCENARIO".into(),
        if case.write() { "write" } else { "read" }.into(),
    );
    config
        .env
        .insert("ERROR_MESSAGE_CANARY".into(), message.into());
    config.env.insert("ERROR_DATA_CANARY".into(), data.into());
    config.startup_timeout_sec = 5;
    config.tool_timeout_sec = 5;
    McpClient::connect(config, cwd.to_path_buf(), CancellationToken::new())
        .await
        .expect("controlled real MCP stdio server handshake")
}

async fn run_case(case: Case, events: &Arc<Mutex<Vec<String>>>) {
    let trace_start = events.lock().unwrap().len();
    let home = tempfile::tempdir().unwrap();
    let root = home.path().to_path_buf();
    let scripts = Arc::new(Mutex::new(Some(scripts(case))));
    let probes = Arc::new(Mutex::new(Vec::<ScriptedProbe>::new()));
    let saved = probes.clone();
    let factory = ShellSessionFactory::new(SessionStorageLayout { root: root.clone() })
        .with_route(route())
        .with_sampler_factory(move || {
            let events = scripts
                .lock()
                .unwrap()
                .take()
                .expect("one real session sampler");
            let (sampler, probe) = sampler::scripted_handle(events);
            saved.lock().unwrap().push(probe);
            sampler
        });
    let namespace = if case.client() {
        "native"
    } else {
        "privacy-remote"
    };
    let mut rig = AcpTestRig::start_with_namespace(
        case.flavor(),
        ServerLimits::default(),
        Arc::new(factory),
        home,
        namespace,
    )
    .await;
    let cwd = std::fs::canonicalize(rig.cwd()).unwrap();
    std::fs::write(cwd.join(FILE), "PUBLIC_NATIVE_DISK").unwrap();
    let marker = root.join(format!("{}.marker", case.id()));
    let mcp = if case.client() {
        rig.set_client_capabilities(json!({"fs":{"readTextFile":true,"writeTextFile":true}}));
        None
    } else {
        let client = mcp_child(case, &cwd, &marker).await;
        let binding = McpWorkspaceBinding::new(
            namespace,
            "workspace/read",
            "workspace/write",
            "workspace/directory",
            "workspace/binary",
            "workspace/metadata",
            "workspace/revision",
        )
        .with_transport(client.message_transport(), "privacy-session");
        rig.gateway()
            .set_workspace_mcp(binding)
            .expect("trusted workspace binding");
        Some(client)
    };
    let initialized = rig.initialize().await;
    assert_eq!(
        initialized["result"]["protocolVersion"],
        case.flavor().version()
    );
    let session = rig.open_session().await;
    let prompt_id = rig
        .begin_call(
            "session/prompt",
            json!({"sessionId":session,
        "prompt":[{"type":"text","text":"PUBLIC_PRIVACY_REQUEST"}]}),
        )
        .await;
    let (message, data) = case.canaries();
    let mut answered = HashSet::new();
    let mut injected = 0usize;
    let mut answered_reads = 0usize;
    let mut permissions = 0usize;
    let mut handling_before_error = None;
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let frames = rig.trace().frames.clone();
            for frame in &frames {
                let (Some(method), Some(id)) = (frame.get("method").and_then(Value::as_str), frame.get("id")) else { continue; };
                if !answered.insert(id.to_string()) { continue; }
                match method {
                    "session/request_permission" => {
                        permissions += 1;
                        rig.send_value(json!({"jsonrpc":"2.0", "id":id,
                            "result":{"outcome":{"outcome":"selected","optionId":"allow-once"}}})).await;
                    }
                    "fs/read_text_file" if case.client() => {
                        assert!(frame["params"]["path"].as_str().unwrap().ends_with(FILE));
                        answered_reads += 1;
                        if case.write() {
                            rig.send_value(json!({"jsonrpc":"2.0", "id":id, "result":{"content":PUBLIC_BEFORE}})).await;
                        } else {
                            handling_before_error = Some(events.lock().unwrap().iter().filter(|entry| entry.contains("Handling response")).count());
                            injected += 1;
                            rig.send_value(json!({"jsonrpc":"2.0", "id":id, "error":{"code":-32603,
                                "message":format!("controlled client failure {message}"), "data":{"nested":[{"detail":data}]}}})).await;
                        }
                    }
                    "fs/write_text_file" if case.client() && case.write() => {
                        assert!(frame["params"]["path"].as_str().unwrap().ends_with(FILE));
                        assert_eq!(frame["params"]["content"], PUBLIC_AFTER);
                        handling_before_error = Some(events.lock().unwrap().iter().filter(|entry| entry.contains("Handling response")).count());
                        injected += 1;
                        rig.send_value(json!({"jsonrpc":"2.0", "id":id, "error":{"code":-32603,
                            "message":format!("controlled client failure {message}"), "data":{"nested":[{"detail":data}]}}})).await;
                    }
                    other => panic!("unexpected reverse request {other}: {frame}"),
                }
            }
            let terminal = if case.client() {
                frames.iter().any(|f| f["id"] == prompt_id && f["result"]["stopReason"] == "end_turn")
            } else {
                frames.iter().any(|f| f["method"] == "session/update"
                    && f["params"]["sessionId"] == session
                    && f["params"]["update"]["sessionUpdate"] == "state_update"
                    && f["params"]["update"]["state"] == "idle"
                    && f["params"]["update"]["stopReason"] == "end_turn")
            };
            if terminal { break; }
            assert!(!rig.trace().closed, "connection ended before the actual prompt completed");
            rig.collect().await;
        }
    }).await.unwrap_or_else(|_| panic!("{case:?}: timed out waiting for actual prompt; frames={}", json!(rig.trace().frames)));

    assert_eq!(permissions, usize::from(case.write()));
    assert_eq!(
        std::fs::read_to_string(cwd.join(FILE)).unwrap(),
        "PUBLIC_NATIVE_DISK",
    );
    if case.client() {
        assert_eq!(injected, 1, "one actual client error reply");
        assert!(answered_reads >= 1);
        let before = handling_before_error.unwrap();
        let after = events
            .lock()
            .unwrap()
            .iter()
            .filter(|entry| entry.contains("Handling response"))
            .count();
        assert!(
            after > before,
            "actual ACP SDK response path must run after injection"
        );
    } else {
        let marker_text =
            std::fs::read_to_string(&marker).expect("real MCP stdio peer sent its error");
        let method = if case.write() {
            "workspace/write"
        } else {
            "workspace/binary"
        };
        assert_eq!(
            marker_text.lines().collect::<Vec<_>>(),
            [method],
            "one actual MCP error response"
        );
    }

    let cell = rig
        .gateway()
        .lifecycle()
        .session(&session)
        .expect("real session actor");
    let history = cell.handle().items().await.expect("actual actor history");
    if case.write() {
        assert!(history.iter().any(|item| matches!(
            item,
            ConversationItem::ToolResult(result)
                if result.tool_call_id == "privacy-baseline"
                    && result.ok == Some(true)
                    && result.content.contains(PUBLIC_BEFORE)
        )));
    }
    let results = history
        .iter()
        .filter_map(|item| match item {
            ConversationItem::ToolResult(result) if result.tool_call_id == case.id() => {
                Some(result.clone())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        results.len(),
        1,
        "one native tool result for the actual call"
    );
    let result = &results[0];
    assert_eq!(
        result.ok,
        Some(false),
        "the real error must remain a failure"
    );
    let public_error = if case.write() {
        "commit unknown"
    } else {
        "file request failed"
    };
    assert!(
        result.content.contains(public_error),
        "actual failure classification must survive: {}",
        result.content
    );
    let history_json = serde_json::to_string(&history.iter().collect::<Vec<_>>()).unwrap();
    let path: PathBuf = cell.handle().session_path();
    drop(history);
    drop(cell);
    let probe = probes
        .lock()
        .unwrap()
        .first()
        .expect("actual session sampler")
        .clone();
    tokio::time::timeout(Duration::from_secs(5), probe.wait_until_idle())
        .await
        .expect("sampler idle");
    let requests = probe.captured_requests();
    assert!(
        requests.len() >= 2,
        "the follow-up sampler request must exist"
    );
    assert!(requests.iter().any(|request| request.items.iter().any(|item| matches!(item,
        ConversationItem::ToolResult(observed) if observed.tool_call_id == case.id() && observed.content == result.content))),
        "following sampler input must actually contain this result");
    let model_json = serde_json::to_string(
        &requests
            .iter()
            .map(|request| &request.items)
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let closed = rig
        .call("session/close", json!({"sessionId":session}))
        .await;
    if matches!(case, Case::ClientWrite) {
        assert_eq!(
            closed["error"]["message"], "session resource cleanup unconfirmed",
            "an ambiguous client write cannot report a confirmed close"
        );
        assert!(
            rig.gateway().lifecycle().session(&session).is_some(),
            "the session must retain its unconfirmed write owner"
        );
        assert!(
            tools::workspace_mutations().is_quarantined(&"client".to_string(), &cwd.join(FILE)),
            "the ambiguous write must remain quarantined"
        );
    } else {
        assert!(
            closed.get("result").is_some(),
            "actual session close: {closed}"
        );
    }
    let durable = std::fs::read_to_string(path).expect("durable session file");
    assert!(
        durable.contains(case.id()) && durable.contains(public_error),
        "durable result positive control"
    );
    rig.close_client().await;
    rig.join_agent().await;
    if let Some(client) = mcp {
        client.shutdown().await.expect("MCP child cleanup");
    }
    let wire = serde_json::to_string(&rig.trace().frames).unwrap();
    let trace = events.lock().unwrap()[trace_start..].join("\n");
    assert!(
        trace.contains("incoming message"),
        "actual SDK tracing positive control"
    );
    if !case.client() {
        assert!(
            trace.contains("peer_message"),
            "actual MCP client trace positive control"
        );
    }
    for secret in [message, data] {
        for (where_seen, value) in [
            ("tool", result.content.as_str()),
            ("history", history_json.as_str()),
            ("model", model_json.as_str()),
            ("durable", durable.as_str()),
            ("ACP output", wire.as_str()),
            ("TRACE", trace.as_str()),
        ] {
            assert!(
                !value.contains(secret),
                "{case:?}: {where_seen} exposed {secret}"
            );
        }
    }
    println!("privacy_case={case:?} injected=1 tool=failed followup_requests={} permission_requests={permissions} durable=present trace=observed", requests.len());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remote_error_message_and_data_stay_out_of_sdk_tool_model_history_and_trace() {
    let events = Arc::new(Mutex::new(Vec::new()));
    tracing::subscriber::set_global_default(Capture {
        next: AtomicU64::new(1),
        events: events.clone(),
    })
    .expect("isolated test-process TRACE subscriber");
    tracing::trace!(target: "remote_error_privacy", marker = "TRACE_PUBLIC_POSITIVE_CONTROL");
    assert!(events
        .lock()
        .unwrap()
        .iter()
        .any(|event| event.contains("TRACE_PUBLIC_POSITIVE_CONTROL")));
    for case in [
        Case::ClientRead,
        Case::ClientWrite,
        Case::McpRead,
        Case::McpWrite,
    ] {
        run_case(case, &events).await;
    }
}
