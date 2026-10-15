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
use sampler::{scripted_handle, SamplingError, SamplingEvent, ScriptedProbe, ScriptedResponse};
use serde_json::{json, Value};
use tokio::time::timeout;

mod common;

use common::runtime::AcpTestRig;
use common::trace::Trace;

struct Scripts {
    queue: Arc<Mutex<VecDeque<Vec<ScriptedResponse>>>>,
    probes: Arc<Mutex<Vec<ScriptedProbe>>>,
}

impl Scripts {
    fn new(sessions: Vec<Vec<ScriptedResponse>>) -> Self {
        Self {
            queue: Arc::new(Mutex::new(VecDeque::from(sessions))),
            probes: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn factory(&self, root: &Path, max_turns: Option<u32>) -> Arc<dyn SessionFactory> {
        let queue = Arc::clone(&self.queue);
        let probes = Arc::clone(&self.probes);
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
            handle
        });
        if let Some(max_turns) = max_turns {
            factory = factory.with_max_turns(max_turns);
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
                arguments: r#"{"path":"note.txt","content":"preview"}"#.into(),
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
    assert_eq!(gateway.trace().agent_text().contains("done"), true);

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
