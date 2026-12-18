//! Real v1 prompt turns. The sampler is scripted and never dials the network.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use acp::{
    ProtocolFlavor, ServerLimits, SessionFactory, SessionStorageLayout, ShellSessionFactory,
};
use chat::client_insert_fault::{self, InsertPoint};
use protocol::{ConversationResponse, StopReason, ToolCall};
use sampler::EndpointUpdate;
use sampler::{
    scripted_handle, SamplerHandle, SamplingError, SamplingEvent, ScriptedProbe, ScriptedResponse,
};
use serde_json::{json, Value};
use shell::RouteSnapshot;
use tokio::time::timeout;

use crate::common;

use common::runtime::AcpTestRig;
use common::trace::Trace;

struct Scripts {
    queue: Arc<Mutex<VecDeque<Vec<ScriptedResponse>>>>,
    probes: Arc<Mutex<Vec<ScriptedProbe>>>,
    handles: Arc<Mutex<Vec<SamplerHandle>>>,
    route: Option<RouteSnapshot>,
}

impl Scripts {
    fn new(sessions: Vec<Vec<ScriptedResponse>>) -> Self {
        Self {
            queue: Arc::new(Mutex::new(VecDeque::from(sessions))),
            probes: Arc::new(Mutex::new(Vec::new())),
            handles: Arc::new(Mutex::new(Vec::new())),
            route: None,
        }
    }

    fn factory(&self, root: &Path, max_turns: Option<u32>) -> Arc<dyn SessionFactory> {
        let queue = Arc::clone(&self.queue);
        let probes = Arc::clone(&self.probes);
        let handles = Arc::clone(&self.handles);
        let mut factory = ShellSessionFactory::new(SessionStorageLayout {
            root: root.to_path_buf(),
        })
        .with_sampler_factory(move || {
            let scripts = queue
                .lock()
                .expect("scripts")
                .pop_front()
                .unwrap_or_default();
            let (handle, probe) = scripted_handle(scripts);
            probes.lock().expect("probes").push(probe);
            handles.lock().expect("handles").push(handle.clone());
            handle
        });
        if let Some(max_turns) = max_turns {
            factory = factory.with_max_turns(max_turns);
        }
        if let Some(route) = self.route.clone() {
            factory = factory.with_route(route);
        }
        Arc::new(factory)
    }

    fn submits(&self) -> u32 {
        self.probes
            .lock()
            .expect("probes")
            .iter()
            .map(|probe| probe.submits.load(Ordering::SeqCst))
            .sum()
    }
}

async fn start(scripts: Scripts, max_turns: Option<u32>) -> (AcpTestRig, PathBuf, Scripts) {
    let home = tempfile::tempdir().expect("temp home");
    let root = home.path().to_path_buf();
    let factory = scripts.factory(&root, max_turns);
    let mut gateway =
        AcpTestRig::start_with_factory(ProtocolFlavor::V1, ServerLimits::default(), factory, home)
            .await;
    let init = gateway.initialize().await;
    assert!(init.get("result").is_some(), "{init}");
    (gateway, root, scripts)
}

async fn open(gateway: &mut AcpTestRig) -> String {
    gateway.open_session().await
}

fn prompt(session: &str, blocks: Value) -> Value {
    json!({"sessionId": session, "prompt": blocks})
}

fn text_block(text: &str) -> Value {
    json!({"type": "text", "text": text})
}

fn done_turn() -> ScriptedResponse {
    let mut response = ConversationResponse::assistant("done", vec![]);
    response.stop_reason = Some(StopReason::Stop);
    ScriptedResponse::Events(vec![
        SamplingEvent::TextDelta {
            request_id: String::new(),
            text: "done".into(),
        },
        SamplingEvent::Completed {
            request_id: String::new(),
            response,
        },
    ])
}

fn thought_tool_then_done() -> Vec<ScriptedResponse> {
    vec![
        ScriptedResponse::Events(vec![
            SamplingEvent::ReasoningDelta {
                request_id: String::new(),
                text: "thinking".into(),
            },
            SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant(
                    "",
                    vec![ToolCall {
                        id: "todo-1".into(),
                        name: "todo_write".into(),
                        arguments: r#"{"merge":false,"todos":[{"id":"1","content":"Inspect the crate","status":"pending"}]}"#.into(),
                    }],
                ),
            },
        ]),
        done_turn(),
    ]
}

fn todo_repeat(count: usize) -> Vec<ScriptedResponse> {
    (0..count)
        .map(|index| {
            ScriptedResponse::Events(vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant(
                    "",
                    vec![ToolCall {
                        id: format!("todo-{index}"),
                        name: "todo_write".into(),
                        arguments:
                            r#"{"merge":false,"todos":[{"id":"same","content":"repeat","status":"pending"}]}"#
                                .into(),
                    }],
                ),
            }])
        })
        .collect()
}

fn bash(command: &str) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(
            "",
            vec![ToolCall {
                id: "bash-1".into(),
                name: "bash".into(),
                arguments: format!(r#"{{"command":"{command}"}}"#),
            }],
        ),
    }])
}

fn write_file() -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(
            "",
            vec![ToolCall {
                id: "write-1".into(),
                name: "write_file".into(),
                arguments: r#"{"file_path":"note.txt","content":"preview"}"#.into(),
            }],
        ),
    }])
}

async fn wait_until(gateway: &mut AcpTestRig, mut ready: impl FnMut(&Trace) -> bool) {
    let found = timeout(Duration::from_secs(8), async {
        loop {
            if ready(gateway.trace()) {
                return;
            }
            gateway.collect().await;
        }
    })
    .await;
    assert!(
        found.is_ok(),
        "condition was not observed: {}",
        trace_of(gateway)
    );
}

fn trace_of(gateway: &AcpTestRig) -> String {
    serde_json::to_string(&gateway.trace().frames).unwrap_or_default()
}

async fn allow_permission(gateway: &mut AcpTestRig, session: &str) -> String {
    let id = timeout(Duration::from_secs(8), async {
        loop {
            if let Some(id) = gateway.trace().frames.iter().find_map(|frame| {
                (frame["method"] == "session/request_permission"
                    && frame["params"]["sessionId"] == session)
                    .then(|| frame["id"].as_str().map(str::to_string))
                    .flatten()
            }) {
                return id;
            }
            gateway.collect().await;
        }
    })
    .await
    .expect("permission request was not sent");
    gateway
        .reply(
            &id,
            json!({"outcome": {"outcome": "selected", "optionId": "allow-once"}}),
        )
        .await;
    id
}

fn session_file(root: &Path, id: &str) -> PathBuf {
    let mut pending = vec![root.to_path_buf()];
    let name = format!("{id}.jsonl");
    while let Some(dir) = pending.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if path.file_name().and_then(|name| name.to_str()) == Some(name.as_str()) {
                return path;
            }
        }
    }
    panic!("session {id} was not stored under {}", root.display());
}

fn stop_reason(frame: &Value) -> String {
    frame["result"]["stopReason"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_final_response_follows_updates() {
    let scripts = Scripts::new(vec![thought_tool_then_done()]);
    let (mut gateway, root, _) = start(scripts, None).await;
    let session = open(&mut gateway).await;
    let response = gateway
        .call(
            "session/prompt",
            prompt(
                &session,
                json!([
                    text_block("go"),
                    {"type": "resource_link", "name": "crate", "uri": "file:///tmp/crate"}
                ]),
            ),
        )
        .await;
    assert_eq!(stop_reason(&response), "end_turn", "{response}");
    assert!(
        !response["result"].to_string().contains("done"),
        "the final response must not repeat the body: {response}"
    );
    assert!(
        !response["result"].to_string().contains("file:///tmp/crate"),
        "a resource link is not copied into the final response: {response}"
    );
    let trace = gateway.trace().clone();
    assert!(
        trace.last_update_position() < trace.prompt_response_position(),
        "updates must be written before the prompt response: {}",
        trace_of(&gateway)
    );
    assert_eq!(trace.agent_text(), "done");
    assert!(
        trace.contains_text("agent_thought_chunk"),
        "{}",
        trace_of(&gateway)
    );
    assert!(trace.contains_text("thinking"), "{}", trace_of(&gateway));
    assert!(trace.contains_text("tool_call"), "{}", trace_of(&gateway));
    assert!(
        trace.contains_text("\"sessionUpdate\":\"plan\""),
        "{}",
        trace_of(&gateway)
    );
    assert!(
        trace.contains_text("Inspect the crate"),
        "{}",
        trace_of(&gateway)
    );

    let scripts_before = gateway.trace().frames.len();
    let image = gateway
        .call(
            "session/prompt",
            prompt(
                &session,
                json!([{"type": "image", "data": "aGVsbG8=", "mimeType": "image/png"}]),
            ),
        )
        .await;
    assert_eq!(image["error"]["code"], -32602, "{image}");
    assert!(image.get("result").is_none(), "{image}");
    assert_eq!(
        gateway.trace().frames.len(),
        scripts_before + 1,
        "an unsupported image must not start a turn"
    );

    let path = session_file(&root, &session);
    let before = std::fs::read(&path).expect("history");
    assert!(
        std::str::from_utf8(&before)
            .unwrap_or_default()
            .contains("done"),
        "normal completion is stored"
    );
    gateway
        .notify("session/cancel", json!({"sessionId": session}))
        .await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    let after = std::fs::read(&path).expect("history after idle cancel");
    assert_eq!(
        before, after,
        "idle cancel must not change a history terminal state"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_cancel_keeps_session_usable() {
    let scripts = Scripts::new(vec![
        vec![ScriptedResponse::HangUntilCancel, done_turn()],
        vec![bash("sleep 30"), done_turn()],
        vec![write_file(), done_turn()],
        vec![bash("echo waiting"), done_turn()],
    ]);
    let (mut gateway, _, probes) = start(scripts, None).await;

    let session = open(&mut gateway).await;
    gateway
        .begin_call_id(
            "model-cancel",
            "session/prompt",
            prompt(&session, json!([text_block("hang")])),
        )
        .await;
    timeout(Duration::from_secs(5), async {
        while probes.submits() == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the model turn did not start");
    let submits = probes.submits();
    gateway
        .begin_call_id(
            "second",
            "session/prompt",
            prompt(&session, json!([text_block("nope")])),
        )
        .await;
    let rejected = gateway.wait_id("second").await;
    assert!(rejected.get("error").is_some(), "{rejected}");
    assert!(rejected.get("result").is_none(), "{rejected}");
    assert_eq!(
        probes.submits(),
        submits,
        "a rejected prompt has no side effect"
    );
    gateway
        .notify("session/cancel", json!({"sessionId": session}))
        .await;
    let cancelled = gateway.wait_id("model-cancel").await;
    assert_eq!(
        cancelled["result"]["stopReason"], "cancelled",
        "{cancelled}"
    );
    let again = gateway
        .call(
            "session/prompt",
            prompt(&session, json!([text_block("next")])),
        )
        .await;
    assert_eq!(stop_reason(&again), "end_turn", "{again}");
    assert!(gateway.trace().agent_text().contains("done"));

    let tool_session = open(&mut gateway).await;
    gateway
        .begin_call_id(
            "tool-cancel",
            "session/prompt",
            prompt(&tool_session, json!([text_block("sleep")])),
        )
        .await;
    allow_permission(&mut gateway, &tool_session).await;
    wait_until(&mut gateway, |trace| {
        trace.frames.iter().any(|frame| {
            let update = &frame["params"]["update"];
            update["status"] == "in_progress"
                || update["sessionUpdate"] == "tool_call" && update["kind"] == "execute"
        })
    })
    .await;
    gateway
        .notify("session/cancel", json!({"sessionId": tool_session}))
        .await;
    let tool_cancelled = gateway.wait_id("tool-cancel").await;
    assert_eq!(
        tool_cancelled["result"]["stopReason"], "cancelled",
        "{tool_cancelled}"
    );

    let preview_session = open(&mut gateway).await;
    gateway
        .begin_call_id(
            "preview-cancel",
            "session/prompt",
            prompt(&preview_session, json!([text_block("write")])),
        )
        .await;
    wait_until(&mut gateway, |trace| {
        trace.frames.iter().any(|frame| {
            let update = &frame["params"]["update"];
            update["sessionUpdate"] == "tool_call" && update["kind"] == "edit"
        })
    })
    .await;
    gateway
        .notify("session/cancel", json!({"sessionId": preview_session}))
        .await;
    let preview_cancelled = gateway.wait_id("preview-cancel").await;
    assert_eq!(
        preview_cancelled["result"]["stopReason"], "cancelled",
        "{preview_cancelled}"
    );

    let permission_session = open(&mut gateway).await;
    gateway
        .begin_call_id(
            "permission-cancel",
            "session/prompt",
            prompt(&permission_session, json!([text_block("ask")])),
        )
        .await;
    wait_until(&mut gateway, |trace| {
        trace.frames.iter().any(|frame| {
            frame["method"] == "session/request_permission"
                && frame["params"]["sessionId"] == permission_session
        })
    })
    .await;
    gateway
        .notify("session/cancel", json!({"sessionId": permission_session}))
        .await;
    let permission_cancelled = gateway.wait_id("permission-cancel").await;
    assert_eq!(
        permission_cancelled["result"]["stopReason"], "cancelled",
        "{permission_cancelled}"
    );
    let usable = gateway
        .call(
            "session/prompt",
            prompt(&permission_session, json!([text_block("after")])),
        )
        .await;
    assert_eq!(usable["result"]["stopReason"], "end_turn", "{usable}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_stop_reasons_stay_distinct() {
    let mut empty = ConversationResponse::with_items(vec![]);
    empty.stop_reason = Some(StopReason::Stop);
    let mut limited = ConversationResponse::assistant("partial", vec![]);
    limited.stop_reason = Some(StopReason::MaxTokens);
    let scripts = Scripts::new(vec![
        vec![ScriptedResponse::Events(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: empty,
        }])],
        vec![ScriptedResponse::Events(vec![
            SamplingEvent::TextDelta {
                request_id: String::new(),
                text: "partial".into(),
            },
            SamplingEvent::Completed {
                request_id: String::new(),
                response: limited,
            },
        ])],
        vec![ScriptedResponse::Events(vec![SamplingEvent::Error {
            request_id: String::new(),
            error: SamplingError::ProviderRefusal {
                message: "policy refusal".into(),
            },
        }])],
        todo_repeat(16),
        vec![
            ScriptedResponse::Events(vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant(
                    "",
                    vec![ToolCall {
                        id: "todo-limit".into(),
                        name: "todo_write".into(),
                        arguments: r#"{"merge":false,"todos":[{"id":"1","content":"once","status":"pending"}]}"#.into(),
                    }],
                ),
            }]),
            done_turn(),
        ],
    ]);
    let (mut gateway, root, _) = start(scripts, None).await;

    let empty_session = open(&mut gateway).await;
    let empty_turn = gateway
        .call(
            "session/prompt",
            prompt(&empty_session, json!([text_block("empty")])),
        )
        .await;
    assert_eq!(stop_reason(&empty_turn), "end_turn", "{empty_turn}");
    assert_eq!(gateway.trace().agent_text(), "");
    assert!(
        !empty_turn["result"].to_string().contains("empty"),
        "{empty_turn}"
    );

    let token_session = open(&mut gateway).await;
    let before = gateway.trace().frames.len();
    let tokens = gateway
        .call(
            "session/prompt",
            prompt(&token_session, json!([text_block("limit")])),
        )
        .await;
    assert_eq!(stop_reason(&tokens), "max_tokens", "{tokens}");
    assert!(
        !tokens["result"].to_string().contains("partial"),
        "{tokens}"
    );
    let token_trace = Trace {
        frames: gateway.trace().frames[before..].to_vec(),
        closed: false,
    };
    assert_eq!(token_trace.agent_text(), "partial");

    let refusal_session = open(&mut gateway).await;
    let refusal = gateway
        .call(
            "session/prompt",
            prompt(&refusal_session, json!([text_block("refuse")])),
        )
        .await;
    assert_eq!(stop_reason(&refusal), "refusal", "{refusal}");
    assert_ne!(stop_reason(&refusal), "cancelled");
    assert_ne!(stop_reason(&refusal), "end_turn");

    let station_session = open(&mut gateway).await;
    let station = gateway
        .call(
            "session/prompt",
            prompt(&station_session, json!([text_block("stuck")])),
        )
        .await;
    assert!(station.get("result").is_none(), "{station}");
    assert_eq!(station["error"]["code"], -32603, "{station}");
    let message = station["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("stationarity"), "{station}");
    assert!(!message.contains("cancelled"), "{station}");

    let limit_scripts_root = root.clone();
    drop(gateway);
    let limited_scripts = Scripts::new(vec![vec![
        ScriptedResponse::Events(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant(
                "",
                vec![ToolCall {
                    id: "todo-limit".into(),
                    name: "todo_write".into(),
                    arguments: r#"{"merge":false,"todos":[{"id":"1","content":"once","status":"pending"}]}"#.into(),
                }],
            ),
        }]),
        done_turn(),
    ]]);
    let home = tempfile::tempdir().expect("limit home");
    let factory = limited_scripts.factory(home.path(), Some(1));
    let mut gateway =
        AcpTestRig::start_with_factory(ProtocolFlavor::V1, ServerLimits::default(), factory, home)
            .await;
    let init = gateway.initialize().await;
    assert!(init.get("result").is_some(), "{init}");
    let limited_session = open(&mut gateway).await;
    let limited = gateway
        .call(
            "session/prompt",
            prompt(&limited_session, json!([text_block("cap")])),
        )
        .await;
    assert_eq!(stop_reason(&limited), "max_turn_requests", "{limited}");
    assert_ne!(stop_reason(&limited), "max_tokens");
    assert_ne!(stop_reason(&limited), "end_turn");
    let _ = limit_scripts_root;

    let receipt_home = tempfile::tempdir().expect("receipt home");
    let receipt_scripts = Scripts::new(vec![vec![done_turn()]]);
    let factory = receipt_scripts.factory(receipt_home.path(), None);
    let mut gateway = AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        ServerLimits::default(),
        factory,
        receipt_home,
    )
    .await;
    let init = gateway.initialize().await;
    assert!(init.get("result").is_some(), "{init}");
    let receipt_session = open(&mut gateway).await;
    let path = session_file(gateway_root_hint(&gateway), &receipt_session);
    client_insert_fault::arm(&path, InsertPoint::Receipt);
    let closed = gateway
        .call(
            "session/prompt",
            prompt(&receipt_session, json!([text_block("receipt")])),
        )
        .await;
    assert!(closed.get("result").is_none(), "{closed}");
    assert_ne!(closed["result"]["stopReason"], "cancelled");
    assert_ne!(closed["result"]["stopReason"], "end_turn");
    assert_eq!(closed["error"]["code"], -32603, "{closed}");
}

fn gateway_root_hint(gateway: &AcpTestRig) -> &Path {
    gateway.cwd().parent().unwrap_or_else(|| gateway.cwd())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_two_workspaces_prompt_in_parallel() {
    let scripts = Scripts::new(vec![
        vec![done_turn_with("alpha")],
        vec![done_turn_with("beta")],
    ]);
    let (mut gateway, root, _) = start(scripts, None).await;
    let first = open(&mut gateway).await;
    let other = root.join("other-cwd");
    std::fs::create_dir_all(&other).expect("other cwd");
    let opened = gateway
        .call(
            "session/new",
            json!({"cwd": other.display().to_string(), "mcpServers": []}),
        )
        .await;
    let second = opened["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("{opened}"))
        .to_string();
    gateway
        .begin_call_id(
            "alpha",
            "session/prompt",
            prompt(&first, json!([text_block("one")])),
        )
        .await;
    gateway
        .begin_call_id(
            "beta",
            "session/prompt",
            prompt(&second, json!([text_block("two")])),
        )
        .await;
    let alpha = gateway.wait_id("alpha").await;
    let beta = gateway.wait_id("beta").await;
    assert_eq!(stop_reason(&alpha), "end_turn", "{alpha}");
    assert_eq!(stop_reason(&beta), "end_turn", "{beta}");
    let text = gateway.trace().agent_text();
    assert!(text.contains("alpha"), "{text}");
    assert!(text.contains("beta"), "{text}");
}

fn live_route(context_window: u64) -> RouteSnapshot {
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
            context_window,
            max_completion_tokens: 4_096,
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
        thinking_map: std::collections::BTreeMap::new(),
    }
}

fn done_turn_with(text: &str) -> ScriptedResponse {
    let mut response = ConversationResponse::assistant(text, vec![]);
    response.stop_reason = Some(StopReason::Stop);
    ScriptedResponse::Events(vec![
        SamplingEvent::TextDelta {
            request_id: String::new(),
            text: text.into(),
        },
        SamplingEvent::Completed {
            request_id: String::new(),
            response,
        },
    ])
}

fn witness_turn() -> ScriptedResponse {
    let mut events = Vec::new();
    for index in 0..6 {
        events.push(SamplingEvent::ReasoningDelta {
            request_id: String::new(),
            text: format!("WITNESS-{index}"),
        });
    }
    let mut response = ConversationResponse::assistant("WITNESS", vec![]);
    response.stop_reason = Some(StopReason::Stop);
    events.push(SamplingEvent::Completed {
        request_id: String::new(),
        response,
    });
    ScriptedResponse::Events(events)
}

fn usage_updates(trace: &Trace) -> Vec<Value> {
    trace
        .frames
        .iter()
        .filter(|frame| frame["method"] == "session/update")
        .filter(|frame| frame["params"]["update"]["sessionUpdate"] == "usage_update")
        .map(|frame| frame["params"]["update"].clone())
        .collect()
}

fn frame_position(trace: &Trace, id: &str) -> Option<usize> {
    trace.frames.iter().position(|frame| {
        frame["id"].as_str() == Some(id)
            && (frame.get("result").is_some() || frame.get("error").is_some())
    })
}

/// Context window is `size`. A later window event must not publish `used: 0`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_usage_reports_window_not_used_count() {
    const WINDOW: u64 = 777_777;
    let mut scripts = Scripts::new(vec![vec![done_turn()]]);
    scripts.route = Some(live_route(256_000));
    let (mut gateway, _, scripts) = start(scripts, None).await;
    let session = open(&mut gateway).await;
    let initial = usage_updates(gateway.trace());
    assert!(
        !initial.is_empty(),
        "expected initial usage: {}",
        trace_of(&gateway)
    );
    assert!(
        initial
            .iter()
            .all(|update| update["size"].as_u64() == Some(256_000)),
        "initial route window: {initial:?}"
    );
    let baseline = gateway.trace().frames.len();
    {
        let handles = scripts.handles.lock().expect("handles");
        handles[0].test_set_runtime_windows(WINDOW, 4_096);
    }
    let changed = timeout(Duration::from_secs(3), async {
        loop {
            if let Some(index) = gateway
                .trace()
                .frames
                .iter()
                .enumerate()
                .skip(baseline)
                .find_map(|(index, frame)| {
                    (frame["method"] == "session/update"
                        && frame["params"]["sessionId"] == session
                        && frame["params"]["update"]["sessionUpdate"] == "usage_update"
                        && frame["params"]["update"]["size"].as_u64() == Some(WINDOW))
                    .then_some(index)
                })
            {
                break index;
            }
            gateway.collect().await;
        }
    })
    .await
    .expect("this session must publish its new context window");
    let response = gateway
        .call(
            "session/prompt",
            prompt(&session, json!([text_block("usage")])),
        )
        .await;
    assert_eq!(stop_reason(&response), "end_turn", "{response}");
    let updates: Vec<_> = gateway.trace().frames[changed..]
        .iter()
        .filter(|frame| {
            frame["method"] == "session/update"
                && frame["params"]["sessionId"] == session
                && frame["params"]["update"]["sessionUpdate"] == "usage_update"
        })
        .map(|frame| frame["params"]["update"].clone())
        .collect();
    assert!(
        !updates.is_empty(),
        "expected usage_update frames: {}",
        trace_of(&gateway)
    );
    for update in &updates {
        assert_eq!(
            update["size"].as_u64(),
            Some(WINDOW),
            "size is the context window, not used: {update} in {}",
            trace_of(&gateway)
        );
        assert_ne!(
            update["used"].as_u64(),
            Some(0),
            "a window event must not clear used: {updates:?}"
        );
    }
}

/// Exhausting the outbox must still finish this turn before a queued successor.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_exhausted_outbox_keeps_terminal_ahead_of_next_turn() {
    let scripts = Scripts::new(vec![vec![witness_turn(), done_turn_with("NEXT-TURN")]]);
    let limits = ServerLimits {
        outbound_items: 2,
        outbound_reserved_items: 0,
        outbound_bytes: 1024 * 1024,
        outbound_reserved_bytes: 0,
        ..ServerLimits::default()
    };
    let home = tempfile::tempdir().expect("budget home");
    let factory = scripts.factory(home.path(), None);
    let mut gateway =
        AcpTestRig::start_with_factory(ProtocolFlavor::V1, limits, factory, home).await;
    let init = gateway.initialize().await;
    assert!(init.get("result").is_some(), "{init}");
    let session = open(&mut gateway).await;

    gateway.gate().pause();
    gateway
        .begin_call_id(
            "budget",
            "session/prompt",
            prompt(&session, json!([text_block("fill")])),
        )
        .await;
    let filled = timeout(Duration::from_secs(3), async {
        loop {
            if gateway.outbox_queued_bytes() > 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(filled.is_ok(), "the turn never reserved an outbound slot");
    tokio::time::sleep(Duration::from_millis(400)).await;
    gateway.gate().resume();

    let found = timeout(Duration::from_secs(4), async {
        loop {
            if frame_position(gateway.trace(), "budget").is_some() {
                return;
            }
            gateway.collect().await;
        }
    })
    .await;
    assert!(
        found.is_ok(),
        "exhausted outbox dropped this turn's terminal response, so the next turn can pass it: {}; consumer failure: {:?}; queued bytes: {}",
        trace_of(&gateway),
        gateway.gateway().lifecycle().session(&session).and_then(|cell| cell.consumer_failure()),
        gateway.outbox_queued_bytes()
    );
    let trace = gateway.trace().clone();
    let budget_at = frame_position(&trace, "budget").expect("budget frame");
    let witness: Vec<_> = trace.frames[..budget_at]
        .iter()
        .filter_map(|frame| {
            (frame["method"] == "session/update"
                && frame["params"]["update"]["sessionUpdate"] == "agent_thought_chunk")
                .then(|| frame["params"]["update"]["content"]["text"].as_str())
                .flatten()
                .filter(|text| text.starts_with("WITNESS-"))
                .map(str::to_owned)
        })
        .collect();
    assert_eq!(
        witness,
        (0..6).map(|i| format!("WITNESS-{i}")).collect::<Vec<_>>(),
        "all original output must precede the terminal response exactly once"
    );
    assert_eq!(
        stop_reason(&trace.frames[budget_at]),
        "end_turn",
        "successful output cannot become a resource error"
    );
    gateway
        .begin_call_id(
            "next",
            "session/prompt",
            prompt(&session, json!([text_block("queued-next")])),
        )
        .await;
    let next = gateway.wait_id("next").await;
    let next_at = frame_position(gateway.trace(), "next").expect("next frame");
    assert!(
        budget_at < next_at,
        "next queued turn passed this turn's terminal state: {next} {}",
        trace_of(&gateway)
    );
}

/// The prompt reply ticket has to flush with that request's wire id.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_prompt_reply_waits_for_its_wire_id() {
    let scripts = Scripts::new(vec![vec![done_turn(), done_turn_with("after-wire")]]);
    let (mut gateway, _, _) = start(scripts, None).await;
    let session = open(&mut gateway).await;
    let decoy = gateway
        .outbox()
        .enqueue(acp::OutboundAction::Reply(AcpTestRig::fresh_token()))
        .expect("decoy reply reservation");
    gateway
        .begin_call_id(
            "prompt-wire",
            "session/prompt",
            prompt(&session, json!([text_block("wire")])),
        )
        .await;
    let admitted = gateway.response_ticket("prompt-wire").await;
    assert_ne!(
        admitted, decoy,
        "prompt reply ticket must be bound to prompt-wire, not an earlier response reservation"
    );
    let response = gateway.wait_id("prompt-wire").await;
    assert_eq!(stop_reason(&response), "end_turn", "{response}");
    let next = gateway
        .call(
            "session/prompt",
            prompt(&session, json!([text_block("after-wire")])),
        )
        .await;
    assert_eq!(stop_reason(&next), "end_turn", "{next}");
    let trace = gateway.trace();
    let first = frame_position(trace, "prompt-wire").expect("prompt frame");
    let second = trace
        .frames
        .iter()
        .position(|frame| frame["result"]["stopReason"].is_string() && frame["id"] != "prompt-wire")
        .expect("second prompt frame");
    assert!(
        first < second,
        "ReleaseTurn ran before the bound prompt response flushed: {}",
        trace_of(&gateway)
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_bash_burst_drains_written_events_under_a_small_budget() {
    let args = json!({
        "command": "python3 -c 'import sys; sys.stdout.write(\"\".join(\"%04d\\n\" % i for i in range(300)))'",
        "timeout": 30_000,
    });
    let script = ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(
            "",
            vec![ToolCall {
                id: "bash-burst".into(),
                name: "bash".into(),
                arguments: args.to_string(),
            }],
        ),
    }]);
    let scripts = Scripts::new(vec![vec![script, done_turn()]]);
    let home = tempfile::tempdir().unwrap();
    let factory = scripts.factory(home.path(), None);
    let limits = ServerLimits {
        content_resource_bytes: 4 * 1024 * 1024,
        ..ServerLimits::default()
    };
    let mut gateway =
        AcpTestRig::start_with_factory(ProtocolFlavor::V1, limits, factory, home).await;
    assert!(gateway.initialize().await.get("result").is_some());
    let session = open(&mut gateway).await;
    let id = gateway
        .begin_call(
            "session/prompt",
            prompt(&session, json!([text_block("run burst")])),
        )
        .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut answered = std::collections::HashSet::new();
    let response = loop {
        let request = gateway.trace().frames.iter().rev().find_map(|frame| {
            if frame["method"] != "session/request_permission" {
                return None;
            }
            let request_id = frame["id"].as_str()?.to_owned();
            (!answered.contains(&request_id)).then_some(request_id)
        });
        if let Some(request_id) = request {
            answered.insert(request_id.clone());
            gateway
                .reply(
                    &request_id,
                    json!({"outcome":{"outcome":"selected","optionId":"allow-once"}}),
                )
                .await;
        }
        if let Some(response) = gateway.take_matching(&id) {
            break response;
        }
        let chunks = gateway
            .trace()
            .frames
            .iter()
            .filter(|frame| {
                frame["params"]["update"]["sessionUpdate"] == "tool_call_update"
                    && frame["params"]["update"]["content"].is_array()
            })
            .count();
        assert!(
            tokio::time::Instant::now() < deadline,
            "v1 burst did not finish; output updates={chunks}, content={}, queued={}",
            gateway.content_bytes(),
            gateway.outbox_queued_bytes()
        );
        gateway.collect().await;
    };
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    let expected: String = (0..300).map(|i| format!("{i:04}\n")).collect();
    assert_v1_strict_cumulative_bash_output(&gateway.trace().frames, &expected, 300);
    gateway
        .gateway()
        .lifecycle()
        .close(&session)
        .await
        .expect("close burst session");
}

fn assert_v1_strict_cumulative_bash_output(
    frames: &[Value],
    expected: &str,
    expected_chunks: usize,
) {
    let call_id = frames
        .iter()
        .find_map(|frame| {
            let update = &frame["params"]["update"];
            (update["sessionUpdate"] == "tool_call" && update["name"] == "bash")
                .then(|| update["toolCallId"].as_str())
                .flatten()
        })
        .expect("bash tool_call frame")
        .to_owned();
    let mut visible: Vec<Value> = Vec::new();
    let mut prev_output = String::new();
    let mut output_chunks = 0usize;
    let mut completed_seen = false;
    for frame in frames {
        let update = &frame["params"]["update"];
        if update["toolCallId"].as_str() != Some(call_id.as_str()) {
            continue;
        }
        let kind = update["sessionUpdate"].as_str().unwrap_or("");
        if !matches!(kind, "tool_call" | "tool_call_update") {
            continue;
        }
        if let Some(content) = update["content"].as_array() {
            visible = content.clone();
        }
        let status = update["status"].as_str();
        if kind == "tool_call_update" && status.is_none() && update["content"].is_array() {
            assert!(
                !completed_seen,
                "foreground output update arrived after completion frame"
            );
            let texts: Vec<&str> = visible
                .iter()
                .filter_map(|item| item["content"]["text"].as_str())
                .collect();
            assert_eq!(
                texts.len(),
                1,
                "each v1 output update must carry the single cumulative text block: {visible:?}"
            );
            let cur = texts[0];
            assert!(
                cur.len() > prev_output.len()
                    && cur.starts_with(&prev_output)
                    && expected.starts_with(cur),
                "output did not grow as a strict monotonic prefix of expected: prev={prev_output:?}, cur={cur:?}"
            );
            prev_output = cur.to_owned();
            output_chunks += 1;
        }
        if matches!(status, Some("completed" | "failed")) {
            assert_eq!(
                output_chunks, expected_chunks,
                "completion frame must follow all {expected_chunks} output updates"
            );
            completed_seen = true;
        }
    }
    assert!(completed_seen, "missing completed tool_call_update");
    assert_eq!(output_chunks, expected_chunks);
    assert_eq!(prev_output, expected);
    assert!(
        visible
            .iter()
            .any(|item| item["content"]["text"].as_str() == Some(expected)),
        "final visible client content must equal full expected text byte-for-byte: {visible:?}"
    );
}

/// A following sample must not overtake a terminal output frame that the
/// physical writer has not yet accepted.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_next_sample_waits_for_bash_output_to_be_written() {
    use std::sync::atomic::AtomicBool;

    let args = json!({
        "command": "python3 -c 'import sys; sys.stdout.write(\"\".join(\"%04d\\n\" % i for i in range(300)))'",
        "timeout": 30_000,
    });
    let first = ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(
            "",
            vec![ToolCall {
                id: "barrier-bash".into(),
                name: "bash".into(),
                arguments: args.to_string(),
            }],
        ),
    }]);
    let scripts = Scripts::new(vec![vec![first, done_turn()]]);
    let home = tempfile::tempdir().unwrap();
    let factory = scripts.factory(home.path(), None);
    let writer = Arc::new(common::write_gate::FinalGate {
        idle: false,
        text: Some("0299"),
        update: Some("tool_call_update"),
        blocked: AtomicBool::new(true),
        failed: AtomicBool::new(false),
        entered: tokio::sync::Notify::new(),
        waker: futures::task::AtomicWaker::new(),
    });
    let mut gateway = AcpTestRig::start_with_write_gate(
        ProtocolFlavor::V1,
        ServerLimits::default(),
        factory,
        home,
        "native",
        Some(writer.clone()),
    )
    .await;
    assert!(gateway.initialize().await.get("result").is_some());
    let session = open(&mut gateway).await;
    let id = gateway
        .begin_call(
            "session/prompt",
            prompt(&session, json!([text_block("run burst")])),
        )
        .await;
    let entered = writer.entered.notified();
    tokio::pin!(entered);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let mut answered = std::collections::HashSet::new();
    loop {
        let request = gateway.trace().frames.iter().rev().find_map(|frame| {
            if frame["method"] != "session/request_permission" {
                return None;
            }
            let request_id = frame["id"].as_str()?.to_owned();
            (!answered.contains(&request_id)).then_some(request_id)
        });
        if let Some(request_id) = request {
            answered.insert(request_id.clone());
            gateway
                .reply(
                    &request_id,
                    json!({"outcome":{"outcome":"selected","optionId":"allow-once"}}),
                )
                .await;
        }
        tokio::select! {
            _ = &mut entered => break,
            _ = gateway.collect() => {},
            _ = tokio::time::sleep_until(deadline) => panic!("last output did not reach the physical writer"),
        }
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        scripts.submits(),
        1,
        "a second sample overtook an unwritten Bash output frame"
    );
    writer.blocked.store(false, Ordering::SeqCst);
    writer.waker.wake();
    let response = gateway.wait_id(&id).await;
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    assert_eq!(scripts.submits(), 2);
    let expected: String = (0..300).map(|i| format!("{i:04}\n")).collect();
    assert_v1_strict_cumulative_bash_output(&gateway.trace().frames, &expected, 300);
    gateway
        .gateway()
        .lifecycle()
        .close(&session)
        .await
        .expect("close barrier session");
}

#[cfg(unix)]
async fn v1_output_barrier_cancels_or_fails(fail: bool) {
    use std::sync::atomic::AtomicBool;
    let args = json!({
        "command": "python3 -c 'import sys; sys.stdout.write(\"\".join(\"%04d\\n\" % i for i in range(4)))'",
        "timeout": 30_000,
    });
    let first = ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(
            "",
            vec![ToolCall {
                id: "cancel-barrier-bash".into(),
                name: "bash".into(),
                arguments: args.to_string(),
            }],
        ),
    }]);
    let scripts = Scripts::new(vec![vec![first, done_turn()]]);
    let home = tempfile::tempdir().unwrap();
    let factory = scripts.factory(home.path(), None);
    let writer = Arc::new(common::write_gate::FinalGate {
        idle: false,
        text: Some("0003"),
        update: Some("tool_call_update"),
        blocked: AtomicBool::new(true),
        failed: AtomicBool::new(false),
        entered: tokio::sync::Notify::new(),
        waker: futures::task::AtomicWaker::new(),
    });
    let mut gateway = AcpTestRig::start_with_write_gate(
        ProtocolFlavor::V1,
        ServerLimits::default(),
        factory,
        home,
        "native",
        Some(writer.clone()),
    )
    .await;
    assert!(gateway.initialize().await.get("result").is_some());
    let session = open(&mut gateway).await;
    let id = gateway
        .begin_call(
            "session/prompt",
            prompt(&session, json!([text_block("run burst")])),
        )
        .await;
    let entered = writer.entered.notified();
    tokio::pin!(entered);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut answered = std::collections::HashSet::new();
    loop {
        let request = gateway.trace().frames.iter().rev().find_map(|frame| {
            if frame["method"] != "session/request_permission" {
                return None;
            }
            let request_id = frame["id"].as_str()?.to_owned();
            (!answered.contains(&request_id)).then_some(request_id)
        });
        if let Some(request_id) = request {
            answered.insert(request_id.clone());
            gateway
                .reply(
                    &request_id,
                    json!({"outcome":{"outcome":"selected","optionId":"allow-once"}}),
                )
                .await;
        }
        tokio::select! {
            _ = &mut entered => break,
            _ = gateway.collect() => {},
            _ = tokio::time::sleep_until(deadline) => panic!("last output did not reach the physical writer"),
        }
    }
    if fail {
        let cell = gateway
            .gateway()
            .lifecycle()
            .session(&session)
            .expect("barrier session");
        assert!(
            gateway.content_bytes() > gateway.writer_idle_bytes(),
            "unwritten output must remain charged"
        );
        writer.failed.store(true, Ordering::SeqCst);
        writer.waker.wake();
        timeout(Duration::from_secs(10), async {
            while cell.consumer_failure().is_none()
                || gateway.outbox().control().termination()
                    != Some(agent_client_protocol::TransportTermination::Failed)
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("actual writer failure must reach the session");
        assert_eq!(
            scripts.submits(),
            1,
            "failed writes cannot release the next sample"
        );
        timeout(
            Duration::from_secs(10),
            gateway.gateway().lifecycle().close(&session),
        )
        .await
        .expect("failed writer close must be bounded")
        .expect("failed writer owner must close");
        drop(cell);
        let probes = scripts.probes.lock().expect("probes").clone();
        for probe in probes {
            probe.wait_until_idle().await;
            probe.requests.lock().expect("scripted requests").clear();
        }
        gateway.close_client().await;
        gateway.join_agent().await;
        timeout(Duration::from_secs(3), async {
            while gateway.content_bytes() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("failed barrier owners must be released after actual shutdown");
        return;
    }
    let previous = gateway.cancel_count();
    gateway
        .notify("session/cancel", json!({"sessionId":session}))
        .await;
    timeout(Duration::from_secs(3), async {
        while gateway.cancel_count() == previous {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("cancel must reach the session while its writer is blocked");
    assert_eq!(
        scripts.submits(),
        1,
        "cancellation must not start another sample"
    );
    writer.blocked.store(false, Ordering::SeqCst);
    writer.waker.wake();
    let response = gateway.wait_id(&id).await;
    assert_eq!(response["result"]["stopReason"], "cancelled", "{response}");
    let expected = (0..4).map(|i| format!("{i:04}\n")).collect::<String>();
    let mut visible: Vec<Value> = Vec::new();
    for frame in &gateway.trace().frames {
        let update = &frame["params"]["update"];
        if matches!(
            update["sessionUpdate"].as_str(),
            Some("tool_call" | "tool_call_update")
        ) {
            if let Some(content) = update["content"].as_array() {
                visible = content.clone();
            }
        }
    }
    assert!(
        visible
            .iter()
            .any(|item| item["content"]["text"].as_str() == Some(expected.as_str())),
        "cancelled barrier session must retain accumulated output: {visible:?}"
    );
    gateway
        .gateway()
        .lifecycle()
        .close(&session)
        .await
        .expect("close cancelled barrier session");
    let probes = scripts.probes.lock().expect("probes").clone();
    for probe in probes {
        probe.wait_until_idle().await;
        probe.requests.lock().expect("scripted requests").clear();
    }
    timeout(Duration::from_secs(3), async {
        while gateway.content_bytes() != gateway.writer_idle_bytes() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("barrier and output reservations must be released");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_cancel_interrupts_the_output_barrier() {
    v1_output_barrier_cancels_or_fails(false).await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_writer_failure_does_not_confirm_the_output_barrier() {
    v1_output_barrier_cancels_or_fails(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_idle_background_completion_wakes_model() {
    let wake_text = "background task finished";
    let mut response = ConversationResponse::assistant(wake_text, vec![]);
    response.stop_reason = Some(StopReason::Stop);
    let wake = ScriptedResponse::Events(vec![
        SamplingEvent::TextDelta {
            request_id: String::new(),
            text: wake_text.into(),
        },
        SamplingEvent::Completed {
            request_id: String::new(),
            response,
        },
    ]);
    let wake_started = Arc::new(tokio::sync::Notify::new());
    let wake_release = Arc::new(tokio::sync::Notify::new());
    let wake = ScriptedResponse::AtRequestStart {
        started: Arc::clone(&wake_started),
        release: Arc::clone(&wake_release),
        response: Box::new(wake),
    };
    let (mut gateway, _, scripts) = start(
        Scripts::new(vec![vec![done_turn(), wake, done_turn()]]),
        None,
    )
    .await;
    let session = open(&mut gateway).await;
    let result = gateway
        .call(
            "session/prompt",
            prompt(&session, json!([text_block("start the task")])),
        )
        .await;
    assert_eq!(stop_reason(&result), "end_turn", "{result}");

    let cell = gateway.gateway().lifecycle().session(&session).unwrap();
    timeout(Duration::from_secs(3), async {
        while cell.is_busy() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("foreground turn released");
    let tasks = cell.handle().tasks().unwrap();
    let task_id = tasks.insert_test_task(
        "echo background result",
        Arc::new(Mutex::new("background result".into())),
        tools::TaskStatus::Running,
    );
    tasks
        .commit_terminal(
            &task_id,
            tools::TerminationReason::Exited(0),
            false,
            false,
            None,
        )
        .unwrap();
    timeout(Duration::from_secs(3), wake_started.notified())
        .await
        .expect("background wake reached the model without a new client prompt");
    let next_id = gateway
        .begin_call(
            "session/prompt",
            prompt(&session, json!([text_block("continue after wake")])),
        )
        .await;
    timeout(Duration::from_secs(3), async {
        while cell.handle().queued_previews().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("next prompt queued behind the active wake");
    let requests = scripts.probes.lock().unwrap()[0].captured_requests();
    assert_eq!(requests.len(), 2);
    let notices: Vec<_> = requests[1]
        .items
        .iter()
        .filter_map(|item| match item {
            protocol::ConversationItem::BackgroundTaskNotice(notice) => Some(notice),
            _ => None,
        })
        .collect();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].entries[0].task_id, task_id);

    wake_release.notify_one();
    let result = gateway.wait_id(&next_id).await;
    assert_eq!(stop_reason(&result), "end_turn", "{result}");
    assert_eq!(scripts.submits(), 3);
    assert!(gateway.trace().frames.iter().any(|frame| {
        let update = &frame["params"]["update"];
        frame["method"] == "session/update"
            && frame["params"]["sessionId"] == session
            && update["sessionUpdate"] == "agent_message_chunk"
            && update["content"]["text"] == wake_text
    }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_background_wake_rejects_queued_prompt_when_it_needs_an_answer() {
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut question = ConversationResponse::assistant(
        "",
        vec![ToolCall {
            id: "wake-question".into(),
            name: "ask_user".into(),
            arguments: json!({
                "questions": [{
                    "header": "Continue",
                    "question": "continue?",
                    "options": [
                        {"label": "Yes", "description": "Continue"},
                        {"label": "No", "description": "Stop"}
                    ]
                }]
            })
            .to_string(),
        }],
    );
    question.stop_reason = Some(StopReason::ToolCalls);
    let wake = ScriptedResponse::Gated {
        started: started.clone(),
        release: release.clone(),
        events: vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: question,
        }],
    };
    let (mut gateway, _, scripts) = start(Scripts::new(vec![vec![wake, done_turn()]]), None).await;
    let session = open(&mut gateway).await;
    let cell = gateway.gateway().lifecycle().session(&session).unwrap();
    let tasks = cell.handle().tasks().unwrap();
    let task_id = tasks.insert_test_task(
        "echo wake",
        Arc::new(Mutex::new("wake".into())),
        tools::TaskStatus::Running,
    );
    tasks
        .commit_terminal(
            &task_id,
            tools::TerminationReason::Exited(0),
            false,
            false,
            None,
        )
        .unwrap();
    timeout(Duration::from_secs(3), started.notified())
        .await
        .unwrap();

    let queued = "unrelated prompt queued before the question";
    let queued_id = gateway
        .begin_call(
            "session/prompt",
            prompt(&session, json!([text_block(queued)])),
        )
        .await;
    timeout(Duration::from_secs(3), async {
        while !cell
            .handle()
            .queued_previews()
            .iter()
            .any(|row| row == queued)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("unrelated prompt queued behind the wake");
    release.notify_one();
    let result = gateway.wait_id(&queued_id).await;
    assert!(result.get("error").is_some(), "{result}");
    assert_eq!(scripts.submits(), 1);
    timeout(Duration::from_secs(3), async {
        while cell.is_busy() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("rejected foreground prompt releases its slot");

    let result = gateway
        .call(
            "session/prompt",
            prompt(&session, json!([text_block("actual answer")])),
        )
        .await;
    assert_eq!(stop_reason(&result), "end_turn", "{result}");
    assert_eq!(scripts.submits(), 2);
    let items = cell.handle().items().await.unwrap();
    assert!(items.iter().all(|item| {
        !matches!(item, protocol::ConversationItem::User(user) if user.content == queued)
    }));
}

/// Waiting for a live background task must not let the next model request
/// overtake that task's output at the physical ACP writer.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_get_task_output_waits_for_background_output_to_be_written() {
    use std::sync::atomic::AtomicBool;
    use tokio::sync::{oneshot, Notify};

    let args = json!({
        "command": "while [ ! -f acp-release-wait-task ]; do sleep 0.02; done; printf 'BG-BARRIER-%s\\n' 'WITNESS'; sleep 0.1",
        "block_until_ms": 0,
        "timeout_ms": 30_000,
    });
    let first = ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(
            "",
            vec![ToolCall {
                id: "barrier-bg".into(),
                name: "bash".into(),
                arguments: args.to_string(),
            }],
        ),
    }]);
    let started = Arc::new(Notify::new());
    let (events_tx, events_rx) = oneshot::channel();
    let second = ScriptedResponse::DeferredEvents {
        started: started.clone(),
        events: events_rx,
    };
    let scripts = Scripts::new(vec![vec![first, second, done_turn()]]);
    let home = tempfile::tempdir().unwrap();
    let factory = scripts.factory(home.path(), None);
    let writer = Arc::new(common::write_gate::FinalGate {
        idle: false,
        text: Some("BG-BARRIER-WITNESS"),
        update: Some("tool_call_update"),
        blocked: AtomicBool::new(true),
        failed: AtomicBool::new(false),
        entered: Notify::new(),
        waker: futures::task::AtomicWaker::new(),
    });
    let mut gateway = AcpTestRig::start_with_write_gate(
        ProtocolFlavor::V1,
        ServerLimits::default(),
        factory,
        home,
        "native",
        Some(writer.clone()),
    )
    .await;
    assert!(gateway.initialize().await.get("result").is_some());
    let session = open(&mut gateway).await;
    let prompt_id = gateway
        .begin_call(
            "session/prompt",
            prompt(&session, json!([text_block("wait for task")])),
        )
        .await;
    let started_wait = started.notified();
    tokio::pin!(started_wait);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let mut answered = std::collections::HashSet::new();
    loop {
        let request = gateway.trace().frames.iter().rev().find_map(|frame| {
            if frame["method"] != "session/request_permission" {
                return None;
            }
            let request_id = frame["id"].as_str()?.to_owned();
            (!answered.contains(&request_id)).then_some(request_id)
        });
        if let Some(request_id) = request {
            answered.insert(request_id.clone());
            gateway
                .reply(
                    &request_id,
                    json!({"outcome":{"outcome":"selected","optionId":"allow-once"}}),
                )
                .await;
        }
        tokio::select! {
            _ = &mut started_wait => break,
            _ = gateway.collect() => {},
            _ = tokio::time::sleep_until(deadline) => panic!("second sample did not start"),
        }
    }
    let cell = gateway
        .gateway()
        .lifecycle()
        .session(&session)
        .expect("resident session");
    let tasks = cell
        .handle()
        .tool_bridge()
        .expect("tool bridge")
        .tasks
        .clone();
    let ids = tasks.known_ids();
    assert_eq!(
        ids.len(),
        1,
        "the background command must have an actual registered task"
    );
    let task_id = ids[0].clone();
    assert!(tasks.snapshot(&task_id).unwrap().status.is_running());
    events_tx
        .send(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant(
                "",
                vec![ToolCall {
                    id: "wait-task".into(),
                    name: "get_task_output".into(),
                    arguments: json!({"task_ids":[task_id], "timeout":20_000}).to_string(),
                }],
            ),
        }])
        .expect("provide response");
    wait_until(&mut gateway, |trace| {
        let wait_call = trace.frames.iter().find_map(|frame| {
            let update = &frame["params"]["update"];
            (update["sessionUpdate"] == "tool_call" && update["name"] == "get_task_output")
                .then(|| update["toolCallId"].as_str())
                .flatten()
        });
        trace.frames.iter().any(|frame| {
            let update = &frame["params"]["update"];
            update["sessionUpdate"] == "tool_call_update"
                && update["toolCallId"].as_str() == wait_call
                && update["status"] == "in_progress"
        })
    })
    .await;
    let bash_call_id = gateway
        .trace()
        .frames
        .iter()
        .find_map(|frame| {
            let update = &frame["params"]["update"];
            (update["sessionUpdate"] == "tool_call" && update["name"] == "bash")
                .then(|| update["toolCallId"].as_str())
                .flatten()
        })
        .expect("bash call id")
        .to_owned();
    assert!(
        tasks.snapshot(&task_id).unwrap().status.is_running(),
        "the wait must start while the task is live"
    );
    let entered = writer.entered.notified();
    tokio::pin!(entered);
    std::fs::write(gateway.cwd().join("acp-release-wait-task"), b"").expect("release command");
    timeout(Duration::from_secs(20), async {
        loop {
            tokio::select! {
                _ = &mut entered => break,
                _ = gateway.collect() => {},
            }
        }
    })
    .await
    .expect("background output did not reach the physical writer");
    timeout(Duration::from_secs(5), async {
        while tasks.snapshot(&task_id).unwrap().status.is_running() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("background task did not finish");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        scripts.submits(),
        2,
        "a sample overtook unwritten background task output"
    );
    writer.blocked.store(false, Ordering::SeqCst);
    writer.waker.wake();
    let response = gateway.wait_id(&prompt_id).await;
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    assert_eq!(scripts.submits(), 3);
    let actual: String = gateway
        .trace()
        .frames
        .iter()
        .filter_map(|frame| {
            let update = &frame["params"]["update"];
            (update["sessionUpdate"] == "tool_call_update" && update["toolCallId"] == bash_call_id)
                .then_some(update["content"].as_array())
                .flatten()
        })
        .flatten()
        .filter_map(|content| content["content"]["text"].as_str())
        .filter(|text| text.contains("BG-BARRIER-WITNESS"))
        .collect();
    assert_eq!(
        actual, "BG-BARRIER-WITNESS\n",
        "background bytes must arrive exactly once"
    );
    gateway
        .gateway()
        .lifecycle()
        .close(&session)
        .await
        .expect("close session");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_client_terminal_reference_survives_output_and_omits_after_release_gate() {
    use std::sync::atomic::AtomicBool;
    use tokio::sync::Notify;

    struct BudgetCaptureFactory {
        inner: Arc<dyn SessionFactory>,
        budgets: Arc<Mutex<Vec<Arc<protocol::ContentBudget>>>>,
    }

    #[async_trait::async_trait]
    impl SessionFactory for BudgetCaptureFactory {
        fn storage(&self) -> Option<SessionStorageLayout> {
            self.inner.storage()
        }
        fn input_capabilities(&self) -> acp::InputCapabilities {
            self.inner.input_capabilities()
        }
        async fn prepare(
            &self,
            start: &acp::SessionStart,
            bindings: &acp::SessionBindings,
        ) -> acp::AcpResult<()> {
            self.inner.prepare(start, bindings).await
        }
        async fn create(
            &self,
            start: acp::SessionStart,
            bindings: acp::SessionBindings,
        ) -> acp::AcpResult<acp::RuntimeSession> {
            self.budgets
                .lock()
                .expect("budgets")
                .push(bindings.content_budget.clone());
            self.inner.create(start, bindings).await
        }
        async fn catalog(
            &self,
            context: &acp::FactoryContext,
        ) -> acp::AcpResult<Vec<shell::RouteSnapshot>> {
            self.inner.catalog(context).await
        }
    }

    let scripts = Scripts::new(vec![vec![ScriptedResponse::HangUntilCancel, done_turn()]]);
    let home = tempfile::tempdir().unwrap();
    let budgets = Arc::new(Mutex::new(Vec::new()));
    let factory = Arc::new(BudgetCaptureFactory {
        inner: scripts.factory(home.path(), None),
        budgets: budgets.clone(),
    });
    let writer = Arc::new(common::write_gate::FinalGate {
        idle: false,
        text: Some("CHUNK-1"),
        update: Some("tool_call_update"),
        blocked: AtomicBool::new(false),
        failed: AtomicBool::new(false),
        entered: Notify::new(),
        waker: futures::task::AtomicWaker::new(),
    });
    let mut gateway = AcpTestRig::start_with_write_gate(
        ProtocolFlavor::V1,
        ServerLimits::default(),
        factory,
        home,
        "native",
        Some(writer.clone()),
    )
    .await;
    gateway.set_client_capabilities(json!({"terminal": true}));
    assert!(gateway.initialize().await.get("result").is_some());
    let session = open(&mut gateway).await;
    let prompt_id = gateway
        .begin_call(
            "session/prompt",
            prompt(&session, json!([text_block("gated terminal")])),
        )
        .await;
    timeout(Duration::from_secs(5), async {
        while scripts.submits() == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("turn did not reach sampler");

    let cell = gateway
        .gateway()
        .lifecycle()
        .session(&session)
        .expect("live session");
    let sender = cell
        .handle()
        .frozen_event_sender_for_test()
        .expect("frozen sender");
    let budget = budgets
        .lock()
        .expect("budgets")
        .last()
        .expect("session budget")
        .clone();
    let hold = budget
        .try_reserve(0, tools::terminal_presentation_metadata_bytes())
        .expect("presentation metadata");
    let (written, presentation) =
        tools::TerminalPresentation::gated_channel(hold).expect("gated presentation");

    let call_id = sender.alloc_tool_display_id("gated-call").unwrap();
    sender
        .send(shell::SessionEvent::ToolCallPrepared {
            call_id: call_id.clone(),
            name: "bash".into(),
            summary: "echo gated".into(),
            display: Some(tools::ToolDisplayData::Execute(tools::ExecuteDisplay {
                command: "echo gated".into(),
                task_id: None,
                terminal_id: None,
            })),
        })
        .unwrap();
    sender
        .send(shell::SessionEvent::ToolTerminalAvailable {
            call_id: call_id.clone(),
            terminal_id: "term-gated".into(),
            written,
        })
        .unwrap();

    wait_until(&mut gateway, |trace| {
        trace.frames.iter().any(|frame| {
            let update = &frame["params"]["update"];
            update["sessionUpdate"] == "tool_call_update"
                && update["toolCallId"] == call_id
                && update["content"].as_array().is_some_and(|items| {
                    items.iter().any(|item| {
                        item["type"] == "terminal" && item["terminalId"] == "term-gated"
                    })
                })
        })
    })
    .await;

    writer.blocked.store(true, Ordering::SeqCst);
    let entered = writer.entered.notified();
    tokio::pin!(entered);
    sender
        .send(shell::SessionEvent::ToolOutputDelta {
            call_id: call_id.clone(),
            name: "bash".into(),
            text: "CHUNK-1\n".into(),
        })
        .unwrap();
    timeout(Duration::from_secs(5), async {
        loop {
            tokio::select! {
                _ = &mut entered => break,
                _ = gateway.collect() => {},
            }
        }
    })
    .await
    .expect("CHUNK-1 did not reach writer gate");

    let settled_task = tokio::spawn(async move { presentation.close_and_settled().await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !settled_task.is_finished(),
        "close_and_settled must wait for the extra TerminalReferenceAck to be physically Written"
    );

    writer.blocked.store(false, Ordering::SeqCst);
    writer.waker.wake();
    let settled = timeout(Duration::from_secs(5), settled_task)
        .await
        .expect("settled_task timed out")
        .expect("settled_task join");
    assert_eq!(settled, Some(tools::TerminalPresentationStatus::Written));

    wait_until(&mut gateway, |trace| {
        trace.frames.iter().any(|frame| {
            let update = &frame["params"]["update"];
            update["sessionUpdate"] == "tool_call_update"
                && update["toolCallId"] == call_id
                && update["content"].as_array().is_some_and(|items| {
                    items
                        .iter()
                        .any(|item| item["content"]["text"] == "CHUNK-1\n")
                })
        })
    })
    .await;

    // After close_admission(), subsequent output and completion must omit the released terminal.
    sender
        .send(shell::SessionEvent::ToolOutputDelta {
            call_id: call_id.clone(),
            name: "bash".into(),
            text: "CHUNK-2\n".into(),
        })
        .unwrap();
    sender
        .send(shell::SessionEvent::tool_finished(
            call_id.clone(),
            "bash",
            protocol::InvocationOutcome::Succeeded,
            "exit: 0",
            String::new(),
            false,
            Some(tools::ToolDisplayData::Execute(tools::ExecuteDisplay {
                command: "echo gated".into(),
                task_id: None,
                terminal_id: None,
            })),
        ))
        .unwrap();

    wait_until(&mut gateway, |trace| {
        trace.frames.iter().any(|frame| {
            let update = &frame["params"]["update"];
            update["sessionUpdate"] == "tool_call_update"
                && update["toolCallId"] == call_id
                && update["status"] == "completed"
        })
    })
    .await;

    let tool_updates: Vec<_> = gateway
        .trace()
        .frames
        .iter()
        .filter_map(|frame| {
            let update = &frame["params"]["update"];
            (update["sessionUpdate"] == "tool_call_update" && update["toolCallId"] == call_id)
                .then(|| update.clone())
        })
        .collect();
    let chunk1_update = tool_updates
        .iter()
        .find(|u| {
            u["content"]
                .as_array()
                .is_some_and(|c| c.iter().any(|i| i["content"]["text"] == "CHUNK-1\n"))
        })
        .expect("CHUNK-1 update");
    assert!(
        chunk1_update["content"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["type"] == "terminal" && i["terminalId"] == "term-gated"),
        "pre-release output update must keep terminal reference: {chunk1_update}"
    );
    let chunk2_update = tool_updates
        .iter()
        .find(|u| {
            u["content"].as_array().is_some_and(|c| {
                c.iter()
                    .any(|i| i["content"]["text"] == "CHUNK-1\nCHUNK-2\n")
            }) && u["status"].is_null()
        })
        .expect("CHUNK-2 cumulative update");
    assert!(
        !chunk2_update["content"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["type"] == "terminal"),
        "post-release output update must omit released terminal reference: {chunk2_update}"
    );
    let completed_update = tool_updates
        .iter()
        .find(|u| u["status"] == "completed")
        .expect("completed update");
    assert!(
        !completed_update["content"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["type"] == "terminal"),
        "completed update must not reference released terminal: {completed_update}"
    );
    assert!(
        completed_update["content"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["content"]["text"] == "CHUNK-1\nCHUNK-2\n"),
        "completed update must preserve full accumulated text: {completed_update}"
    );

    gateway
        .notify("session/cancel", json!({"sessionId": session}))
        .await;
    let cancelled = gateway.wait_id(&prompt_id).await;
    assert_eq!(
        cancelled["result"]["stopReason"], "cancelled",
        "{cancelled}"
    );
    gateway
        .gateway()
        .lifecycle()
        .close(&session)
        .await
        .expect("close session");
}
