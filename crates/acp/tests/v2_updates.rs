//! v2 acceptance, upserts, foreground state, and terminal bytes.
//! The sampler is scripted and never dials the network.

use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use protocol::{ConversationResponse, StopReason, ToolCall};
use sampler::{SamplingEvent, ScriptedResponse};
use serde_json::{json, Value};
use tokio::sync::Notify;
use tokio::time::{timeout, Instant};

mod common;

use common::runtime::AcpTestRig;
use common::trace::Trace;

struct Scripts {
    queue: Arc<std::sync::Mutex<std::collections::VecDeque<Vec<ScriptedResponse>>>>,
    probes: Arc<std::sync::Mutex<Vec<sampler::ScriptedProbe>>>,
}

impl Scripts {
    fn new(sessions: Vec<Vec<ScriptedResponse>>) -> Self {
        Self {
            queue: Arc::new(std::sync::Mutex::new(sessions.into())),
            probes: Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }

    fn factory(&self, root: &std::path::Path) -> Arc<dyn acp::SessionFactory> {
        let queue = Arc::clone(&self.queue);
        let probes = Arc::clone(&self.probes);
        let factory = acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: root.to_path_buf(),
        })
        .with_sampler_factory(move || {
            let scripts = queue
                .lock()
                .expect("scripts")
                .pop_front()
                .unwrap_or_default();
            let (handle, probe) = sampler::scripted_handle(scripts);
            probes.lock().expect("probes").push(probe);
            handle
        });
        Arc::new(factory)
    }

    fn submits(&self) -> u32 {
        self.probes
            .lock()
            .expect("probes")
            .iter()
            .map(|probe| probe.submits.load(std::sync::atomic::Ordering::SeqCst))
            .sum()
    }
}

async fn start(scripts: Scripts) -> (AcpTestRig, Scripts) {
    let home = tempfile::tempdir().expect("temp home");
    let root = home.path().to_path_buf();
    let factory = scripts.factory(&root);
    let mut gateway = AcpTestRig::start_with_factory(
        acp::ProtocolFlavor::V2,
        acp::ServerLimits::default(),
        factory,
        home,
    )
    .await;
    let init = gateway.initialize().await;
    assert!(init.get("result").is_some(), "{init}");
    (gateway, scripts)
}

fn text_block(text: &str) -> Value {
    json!({"type": "text", "text": text})
}

fn prompt(session: &str, text: &str) -> Value {
    json!({"sessionId": session, "prompt": [text_block(text)]})
}

fn finish(events: Vec<SamplingEvent>, text: &str, calls: Vec<ToolCall>) -> ScriptedResponse {
    let stop = if calls.is_empty() {
        StopReason::Stop
    } else {
        StopReason::ToolCalls
    };
    let mut response = ConversationResponse::assistant(text, calls);
    response.stop_reason = Some(stop);
    let mut events = events;
    events.push(SamplingEvent::Completed {
        request_id: String::new(),
        response,
    });
    ScriptedResponse::Events(events)
}

fn tool(id: &str, name: &str, arguments: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: arguments.into(),
    }
}

fn session_updates(trace: &Trace) -> Vec<Value> {
    trace
        .frames
        .iter()
        .filter(|frame| frame["method"] == "session/update")
        .map(|frame| frame["params"]["update"].clone())
        .collect()
}

fn permission_id(trace: &Trace, answered: &std::collections::HashSet<String>) -> Option<String> {
    trace.frames.iter().rev().find_map(|frame| {
        if frame["method"] != "session/request_permission" {
            return None;
        }
        let id = frame["id"].as_str()?.to_string();
        (!answered.contains(&id)).then_some(id)
    })
}

async fn drive_until_idle(gateway: &mut AcpTestRig, idles_needed: usize) {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut answered = std::collections::HashSet::new();
    loop {
        let trace = gateway.trace();
        if let Some(id) = permission_id(trace, &answered) {
            answered.insert(id.clone());
            gateway
                .reply(
                    &id,
                    json!({"outcome": {"outcome": "selected", "optionId": "allow-once"}}),
                )
                .await;
            continue;
        }
        let idle = session_updates(trace)
            .iter()
            .filter(|update| update["sessionUpdate"] == "state_update" && update["state"] == "idle")
            .count();
        if idle >= idles_needed {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "idle was not reached: {}",
            serde_json::to_string(&gateway.trace().frames).unwrap_or_default()
        );
        gateway.collect().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_acceptance_and_upserts() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let upsert = vec![
        finish(
            vec![
                SamplingEvent::ReasoningDelta {
                    request_id: String::new(),
                    text: "think-a".into(),
                },
                SamplingEvent::TextDelta {
                    request_id: String::new(),
                    text: "alpha".into(),
                },
                SamplingEvent::ReasoningDelta {
                    request_id: String::new(),
                    text: "mid".into(),
                },
                SamplingEvent::TextDelta {
                    request_id: String::new(),
                    text: String::new(),
                },
                SamplingEvent::StreamStarted {
                    request_id: String::new(),
                },
                SamplingEvent::TextDelta {
                    request_id: String::new(),
                    text: "alpha".into(),
                },
                SamplingEvent::StreamStarted {
                    request_id: String::new(),
                },
                SamplingEvent::TextDelta {
                    request_id: String::new(),
                    text: "alpha".into(),
                },
            ],
            "",
            vec![tool(
                "todo-1",
                "todo_write",
                r#"{"merge":false,"todos":[{"id":"1","content":"Inspect the crate","status":"pending"}]}"#,
            )],
        ),
        finish(
            vec![
                SamplingEvent::ReasoningDelta {
                    request_id: String::new(),
                    text: "think-b".into(),
                },
                SamplingEvent::TextDelta {
                    request_id: String::new(),
                    text: "beta".into(),
                },
            ],
            "",
            vec![
                tool("bash-1", "bash", r#"{"command":"printf '你'"}"#),
                tool(
                    "write-1",
                    "write_file",
                    r#"{"path":"note.txt","content":"preview"}"#,
                ),
            ],
        ),
        finish(vec![], "done", vec![]),
    ];
    let queued = vec![
        ScriptedResponse::Gated {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
            events: vec![
                SamplingEvent::TextDelta {
                    request_id: String::new(),
                    text: "first-turn".into(),
                },
                SamplingEvent::Completed {
                    request_id: String::new(),
                    response: {
                        let mut response = ConversationResponse::assistant("first-turn", vec![]);
                        response.stop_reason = Some(StopReason::Stop);
                        response
                    },
                },
            ],
        },
        ScriptedResponse::Events(vec![
            SamplingEvent::TextDelta {
                request_id: String::new(),
                text: "second-turn".into(),
            },
            SamplingEvent::Completed {
                request_id: String::new(),
                response: {
                    let mut response = ConversationResponse::assistant("second-turn", vec![]);
                    response.stop_reason = Some(StopReason::Stop);
                    response
                },
            },
        ]),
    ];
    let (mut gateway, scripts) = start(Scripts::new(vec![upsert, queued])).await;
    let session = gateway.open_session().await;
    let response = gateway
        .call("session/prompt", prompt(&session, "live echo"))
        .await;
    drive_until_idle(&mut gateway, 1).await;
    let trace = gateway.trace().clone();
    let updates = session_updates(&trace);
    let live_user = updates
        .iter()
        .find(|update| update["sessionUpdate"] == "user_message")
        .expect("user live echo was not sent");
    assert!(
        live_user["messageId"]
            .as_str()
            .is_some_and(|id| !id.is_empty()),
        "user live echo must have an id: {live_user}"
    );
    assert_eq!(response["result"]["messageId"], live_user["messageId"]);
    assert!(
        live_user["content"].to_string().contains("live echo"),
        "{live_user}"
    );

    let assistant_ids: Vec<&str> = updates
        .iter()
        .filter(|update| {
            matches!(
                update["sessionUpdate"].as_str(),
                Some("agent_message" | "agent_message_chunk")
            )
        })
        .filter_map(|update| update["messageId"].as_str())
        .collect();
    let mut distinct_assistants = assistant_ids.clone();
    distinct_assistants.sort_unstable();
    distinct_assistants.dedup();
    assert!(
        distinct_assistants.len() >= 2,
        "one turn needs multiple assistant messages: {assistant_ids:?}"
    );
    let thought_ids: Vec<&str> = updates
        .iter()
        .filter(|update| {
            matches!(
                update["sessionUpdate"].as_str(),
                Some("agent_thought" | "agent_thought_chunk")
            )
        })
        .filter_map(|update| update["messageId"].as_str())
        .collect();
    let mut distinct_thoughts = thought_ids.clone();
    distinct_thoughts.sort_unstable();
    distinct_thoughts.dedup();
    assert!(
        distinct_thoughts.len() >= 2,
        "one turn needs multiple thoughts: {thought_ids:?}"
    );

    let alpha_id = updates.iter().find_map(|update| {
        (update["sessionUpdate"] == "agent_message"
            && update["content"].to_string().contains("alpha"))
        .then(|| update["messageId"].as_str().unwrap().to_string())
    });
    let alpha_id = alpha_id.expect("replace upsert for alpha was not sent");
    let alpha_stream: Vec<&Value> = updates
        .iter()
        .filter(|update| update["messageId"] == alpha_id)
        .collect();
    assert!(
        alpha_stream.iter().any(|update| {
            update["sessionUpdate"] == "agent_message" && update["content"].is_null()
        }),
        "null clears message content: {alpha_stream:?}"
    );
    let chunks: Vec<&str> = alpha_stream
        .iter()
        .filter(|update| update["sessionUpdate"] == "agent_message_chunk")
        .filter_map(|update| update["content"]["text"].as_str())
        .collect();
    assert!(
        chunks.iter().filter(|text| **text == "alpha").count() >= 2,
        "repeated deltas append instead of collapsing: {chunks:?}"
    );
    let null_at = alpha_stream
        .iter()
        .position(|update| update["content"].is_null())
        .unwrap();
    let append_at = alpha_stream
        .iter()
        .rposition(|update| update["sessionUpdate"] == "agent_message_chunk")
        .unwrap();
    assert!(
        null_at < append_at,
        "a chunk must append after the null clear: {alpha_stream:?}"
    );

    assert!(
        updates.iter().any(|update| {
            update["sessionUpdate"] == "plan_update" && update["plan"]["type"] == "items"
        }),
        "plan updates use the v2 items shape: {updates:?}"
    );
    assert!(
        updates
            .iter()
            .any(|update| update["sessionUpdate"] == "tool_call_update"),
        "tools use tool_call_update"
    );
    assert!(
        updates
            .iter()
            .all(|update| update["sessionUpdate"] != "tool_call"),
        "v2 must not emit v1 tool_call"
    );
    let changes = updates.iter().find_map(|update| {
        update["content"].as_array().and_then(|items| {
            items
                .iter()
                .find(|item| item["type"] == "diff")
                .map(|item| {
                    assert!(
                        item["changes"]
                            .as_array()
                            .is_some_and(|rows| !rows.is_empty()),
                        "diff.changes is required: {item}"
                    );
                    item["changes"].clone()
                })
        })
    });
    assert!(
        changes.is_some(),
        "edit diff.changes was not sent: {updates:?}"
    );

    let mut terminal_bytes = Vec::new();
    for update in &updates {
        if update["sessionUpdate"] != "terminal_output_chunk" {
            continue;
        }
        let data = update["data"]
            .as_str()
            .unwrap_or_else(|| panic!("terminal data is not base64 text: {update}"));
        terminal_bytes.extend(
            base64::engine::general_purpose::STANDARD
                .decode(data)
                .unwrap_or_else(|error| panic!("terminal bytes did not decode: {error}: {update}")),
        );
    }
    assert_eq!(terminal_bytes, vec![0xe4, 0xbd, 0xa0]);

    let idle_positions: Vec<usize> = updates
        .iter()
        .enumerate()
        .filter(|(_, update)| {
            update["sessionUpdate"] == "state_update" && update["state"] == "idle"
        })
        .map(|(index, _)| index)
        .collect();
    assert_eq!(
        idle_positions.len(),
        1,
        "the terminal idle state is sent once: {updates:?}"
    );
    assert!(
        updates.iter().any(|update| {
            update["sessionUpdate"] == "state_update" && update["state"] == "requires_action"
        }),
        "a foreground permission blocks in requires_action"
    );
    let mut saw_action = false;
    let mut resumed = false;
    for update in &updates {
        if update["sessionUpdate"] != "state_update" {
            continue;
        }
        if update["state"] == "requires_action" {
            saw_action = true;
            resumed = false;
        }
        if saw_action && update["state"] == "running" {
            resumed = true;
        }
    }
    assert!(
        resumed,
        "running returns only after the pending interaction is released"
    );
    let wire = serde_json::to_string(&trace.frames).unwrap_or_default();
    for forbidden in [
        "fs/read_text_file",
        "fs/write_text_file",
        "terminal/create",
        "terminal/output",
        "text/event-stream",
        "\"sessionUpdate\":\"modes\"",
    ] {
        assert!(
            !wire.contains(forbidden),
            "v2 trace contains {forbidden}: {wire}"
        );
    }
    assert_eq!(
        scripts.submits(),
        3,
        "dropping or finishing the prompt response must not resubmit it"
    );

    let queued_session = gateway.open_session().await;
    let first = gateway
        .call("session/prompt", prompt(&queued_session, "queue-first"))
        .await;
    assert!(first["result"]["messageId"].is_string(), "{first}");
    timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("first turn did not reach the sampler");
    gateway
        .begin_call_id(
            "queued-prompt",
            "session/prompt",
            prompt(&queued_session, "queue-second"),
        )
        .await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        !serde_json::to_string(&gateway.trace().frames)
            .unwrap_or_default()
            .contains("second-turn"),
        "the queued turn must not emit content before it is released"
    );
    release.notify_one();
    let second = gateway.wait_id("queued-prompt").await;
    drive_until_idle(&mut gateway, 3).await;
    let queued_updates = session_updates(gateway.trace());
    let agent_text = |update: &Value, needle: &str| {
        matches!(
            update["sessionUpdate"].as_str(),
            Some("agent_message" | "agent_message_chunk")
        ) && update.to_string().contains(needle)
    };
    let first_content = queued_updates
        .iter()
        .position(|update| agent_text(update, "first-turn"))
        .expect("first queued turn did not stream");
    let idle_after = queued_updates
        .iter()
        .enumerate()
        .position(|(index, update)| {
            index > first_content
                && update["sessionUpdate"] == "state_update"
                && update["state"] == "idle"
        })
        .expect("first queued turn did not go idle");
    let running_after = queued_updates
        .iter()
        .enumerate()
        .position(|(index, update)| {
            index > idle_after
                && update["sessionUpdate"] == "state_update"
                && update["state"] == "running"
        })
        .expect("queued turn did not report running");
    let second_content = queued_updates
        .iter()
        .position(|update| agent_text(update, "second-turn"))
        .expect("queued turn did not stream");
    assert!(
        first_content < idle_after && idle_after < running_after && running_after < second_content,
        "queued turn keeps running before its content: {queued_updates:?}"
    );
    let second_user = queued_updates.iter().rev().find(|update| {
        update["sessionUpdate"] == "user_message"
            && update["content"].to_string().contains("queue-second")
    });
    assert_eq!(
        second["result"]["messageId"],
        second_user.expect("queued live echo")["messageId"]
    );
    let idles_after_second_running = queued_updates
        .iter()
        .skip(running_after)
        .filter(|update| update["sessionUpdate"] == "state_update" && update["state"] == "idle")
        .count();
    assert_eq!(idles_after_second_running, 1, "{queued_updates:?}");
}

async fn answer_permissions(
    gateway: &mut AcpTestRig,
    answered: &mut std::collections::HashSet<String>,
) {
    while let Some(id) = permission_id(gateway.trace(), answered) {
        answered.insert(id.clone());
        gateway
            .reply(
                &id,
                json!({"outcome": {"outcome": "selected", "optionId": "allow-once"}}),
            )
            .await;
    }
}

/// Schema 1.11.0 serializes a cancelled plan entry as "cancelled", not "pending".
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_cancelled_todo_is_plan_status_cancelled() {
    let (mut gateway, _) = start(Scripts::new(vec![vec![
        finish(
            vec![],
            "",
            vec![tool(
                "todo-1",
                "todo_write",
                r#"{"merge":false,"todos":[{"id":"1","content":"Drop this","status":"cancelled"}]}"#,
            )],
        ),
        finish(vec![], "done", vec![]),
    ]]))
    .await;
    let session = gateway.open_session().await;
    let response = gateway
        .call("session/prompt", prompt(&session, "cancel the plan"))
        .await;
    assert!(response["result"]["messageId"].is_string(), "{response}");
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut answered = std::collections::HashSet::new();
    loop {
        answer_permissions(&mut gateway, &mut answered).await;
        let updates = session_updates(gateway.trace());
        if let Some(entry) = updates.iter().find_map(|update| {
            let entries = update["plan"]["entries"].as_array()?;
            entries.iter().find(|entry| entry["content"] == "Drop this")
        }) {
            assert_eq!(
                entry["status"], "cancelled",
                "TodoStatus::Cancelled must be plan status cancelled: {entry}"
            );
            return;
        }
        assert!(
            Instant::now() < deadline,
            "cancelled plan entry was not sent: {}",
            serde_json::to_string(&gateway.trace().frames).unwrap_or_default()
        );
        gateway.collect().await;
    }
}

/// Background output written after idle must release its content reservation
/// without waiting for the next turn to end.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_background_output_releases_content_after_idle() {
    let command = "sleep 1.2; printf '%4096s' '' | tr ' ' 'Q'";
    let (mut gateway, _) = start(Scripts::new(vec![vec![
        finish(
            vec![],
            "",
            vec![tool(
                "bash-bg",
                "bash",
                &format!(r#"{{"command":"{command}","background":true}}"#),
            )],
        ),
        finish(
            vec![SamplingEvent::TextDelta {
                request_id: String::new(),
                text: "after-tool".into(),
            }],
            "after-tool",
            vec![],
        ),
    ]]))
    .await;
    let session = gateway.open_session().await;
    let response = gateway
        .call("session/prompt", prompt(&session, "background later"))
        .await;
    assert!(response["result"]["messageId"].is_string(), "{response}");
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut answered = std::collections::HashSet::new();
    loop {
        answer_permissions(&mut gateway, &mut answered).await;
        let idle = session_updates(gateway.trace())
            .iter()
            .any(|update| update["sessionUpdate"] == "state_update" && update["state"] == "idle");
        if idle {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "idle was not reached before background output: {}",
            serde_json::to_string(&gateway.trace().frames).unwrap_or_default()
        );
        gateway.collect().await;
    }
    gateway.collect().await;
    let baseline = gateway.content_bytes();
    let background_deadline = Instant::now() + Duration::from_secs(8);
    loop {
        answer_permissions(&mut gateway, &mut answered).await;
        let updates = session_updates(gateway.trace());
        let idle_at = updates
            .iter()
            .position(|update| {
                update["sessionUpdate"] == "state_update" && update["state"] == "idle"
            })
            .unwrap_or(0);
        let saw_background = updates.iter().skip(idle_at + 1).any(|update| {
            let raw = update.to_string();
            raw.contains("QQQQQQ") || raw.contains("UVFRUVFR")
        });
        if saw_background {
            break;
        }
        assert!(
            Instant::now() < background_deadline,
            "background output after idle was not written: {}",
            serde_json::to_string(&gateway.trace().frames).unwrap_or_default()
        );
        gateway.collect().await;
    }
    let release_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if gateway.content_bytes() <= baseline {
            return;
        }
        assert!(
            Instant::now() < release_deadline,
            "background output kept {} content bytes after the frame was written (baseline {baseline})",
            gateway.content_bytes()
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
        gateway.collect().await;
    }
}
