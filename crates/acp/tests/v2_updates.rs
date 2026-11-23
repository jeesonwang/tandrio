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

    async fn release_recorded_requests(&self) -> usize {
        let probes = self.probes.lock().expect("probes").clone();
        let mut count = 0;
        for probe in probes {
            probe.wait_until_idle().await;
            let mut requests = probe.requests.lock().expect("scripted requests");
            count += requests.len();
            requests.clear();
        }
        count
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
    // The burst case runs alongside this test and journals every output frame.
    // Keep a hard deadline without assuming an idle local disk or scheduler.
    let deadline = Instant::now() + Duration::from_secs(90);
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
    let rejected = gateway.wait_id("queued-prompt").await;
    assert_eq!(rejected["error"]["code"], -32600, "{rejected}");
    assert!(rejected.to_string().contains("active prompt"), "{rejected}");
    assert!(
        !serde_json::to_string(&gateway.trace().frames)
            .unwrap_or_default()
            .contains("second-turn"),
        "a concurrent standard prompt must not start a second turn"
    );
    release.notify_one();
    drive_until_idle(&mut gateway, 2).await;
    let second = gateway
        .call("session/prompt", prompt(&queued_session, "queue-second"))
        .await;
    assert!(second["result"]["messageId"].is_string(), "{second}");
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
    background_output_releases_content(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_background_output_keeps_its_original_source_after_another_turn() {
    background_output_releases_content(true).await;
}

async fn background_output_releases_content(start_next_turn: bool) {
    // The real command cannot emit until the test observes the desired idle
    // boundary; this also avoids treating a slow machine as a protocol error.
    let command = "while [ ! -f acp-background-release ]; do sleep 0.02; done; printf '%4096s' '' | tr ' ' 'Q'";
    let (mut gateway, scripts) = start(Scripts::new(vec![vec![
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
        finish(vec![], "next-turn", vec![]),
    ]]))
    .await;
    let session = gateway.open_session().await;
    let response = gateway
        .call("session/prompt", prompt(&session, "background later"))
        .await;
    assert!(response["result"]["messageId"].is_string(), "{response}");
    let deadline = Instant::now() + Duration::from_secs(30);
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
    if start_next_turn {
        let response = gateway
            .call("session/prompt", prompt(&session, "next turn"))
            .await;
        assert!(response["result"]["messageId"].is_string(), "{response}");
        drive_until_idle(&mut gateway, 2).await;
    }
    gateway.collect().await;
    let lifecycle = gateway.gateway().lifecycle();
    let cell = lifecycle.session(&session).expect("resident session");
    let baseline_pending = cell.handle().pending_event_content_bytes();
    let baseline_projection = cell.v2_projection_retained_bytes_for_test();
    std::fs::write(gateway.cwd().join("acp-background-release"), b"")
        .expect("release background command");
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
        let bytes = updates
            .iter()
            .skip(idle_at + 1)
            .filter(|update| update["sessionUpdate"] == "terminal_output_chunk")
            .filter_map(|update| update["data"].as_str())
            .flat_map(|data| {
                base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .expect("terminal chunk is base64")
            })
            .collect::<Vec<_>>();
        if bytes.iter().filter(|byte| **byte == b'Q').count() >= 4096 {
            assert_eq!(
                bytes.iter().filter(|byte| **byte == b'Q').count(),
                4096,
                "background output must not be duplicated"
            );
            break;
        }
        assert!(
            Instant::now() < background_deadline,
            "background output after idle was not written: {}; task snapshots: {:?}",
            serde_json::to_string(&gateway.trace().frames).unwrap_or_default(),
            gateway
                .gateway()
                .lifecycle()
                .session(&session)
                .unwrap()
                .handle()
                .tool_bridge()
                .unwrap()
                .tasks
                .snapshots()
                .iter()
                .map(|task| (task.status, task.output.len()))
                .collect::<Vec<_>>()
        );
        gateway.collect().await;
    }
    let release_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let pending = cell.handle().pending_event_content_bytes();
        if pending <= baseline_pending && gateway.outbox_queued_bytes() == 0 {
            break;
        }
        assert!(Instant::now() < release_deadline,
            "background source or outbox is still pending: event={pending}, baseline={baseline_pending}, outbox={}",
            gateway.outbox_queued_bytes());
        tokio::time::sleep(Duration::from_millis(30)).await;
        gateway.collect().await;
    }
    let retained = cell.v2_projection_retained_bytes_for_test();
    assert!(
        retained > baseline_projection,
        "the real terminal snapshot and chunks stay in the replay projection"
    );
    assert!(
        gateway.content_bytes() >= retained,
        "the retained projection must stay charged"
    );
    let updates = session_updates(gateway.trace());
    let last_idle = updates
        .iter()
        .rposition(|update| update["sessionUpdate"] == "state_update" && update["state"] == "idle")
        .expect("idle before background output");
    assert!(
        updates
            .iter()
            .skip(last_idle + 1)
            .all(|update| update["sessionUpdate"] != "state_update"),
        "background output must not reactivate the foreground"
    );
    let rows = chat::ProjectionJournal::open(&cell.handle().session_path())
        .unwrap()
        .snapshot()
        .await
        .unwrap();
    let creation = rows
        .iter()
        .find(|row| {
            row.payload["update"]["sessionUpdate"] == "terminal_update"
                && row.payload["update"]["command"].as_str() == Some(command)
        })
        .expect("original terminal creation journal row");
    let output = rows
        .iter()
        .find(|row| {
            row.payload["update"]["sessionUpdate"] == "terminal_output_chunk"
                && row.payload["update"]["data"]
                    .as_str()
                    .is_some_and(|data| data.contains("UVFR"))
        })
        .expect("background output journal row");
    assert_eq!(
        output.source.owner.turn_id, creation.source.owner.turn_id,
        "output after a later turn keeps its original journal source"
    );
    drop(rows);
    lifecycle
        .close(&session)
        .await
        .expect("close background session");
    drop(cell);
    assert!(
        gateway.content_bytes() > gateway.writer_idle_bytes(),
        "the test sampler still owns its recorded requests"
    );
    assert_eq!(
        scripts.release_recorded_requests().await,
        if start_next_turn { 3 } else { 2 }
    );
    let closed = tokio::time::timeout(Duration::from_secs(3), async {
        while gateway.content_bytes() != gateway.writer_idle_bytes() {
            tokio::task::yield_now().await;
        }
    })
    .await;
    if closed.is_err() {
        let after_close = gateway.content_bytes();
        gateway.close_client().await;
        gateway.join_agent().await;
        panic!(
            "closed session still owns {after_close} content bytes; after client disconnect: {}",
            gateway.content_bytes()
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_completed_prompt_releases_session_content_on_close() {
    let (mut gateway, scripts) =
        start(Scripts::new(vec![vec![finish(vec![], "plain", vec![])]])).await;
    let session = gateway.open_session().await;
    let response = gateway
        .call("session/prompt", prompt(&session, "plain turn"))
        .await;
    assert!(response["result"]["messageId"].is_string(), "{response}");
    drive_until_idle(&mut gateway, 1).await;
    gateway
        .gateway()
        .lifecycle()
        .close(&session)
        .await
        .expect("close session");
    assert!(
        gateway.content_bytes() > gateway.writer_idle_bytes(),
        "the test sampler still owns its recorded request"
    );
    assert_eq!(scripts.release_recorded_requests().await, 1);
    let closed = tokio::time::timeout(Duration::from_secs(3), async {
        while gateway.content_bytes() != gateway.writer_idle_bytes() {
            tokio::task::yield_now().await;
        }
    })
    .await;
    if closed.is_err() {
        let after_close = gateway.content_bytes();
        gateway.close_client().await;
        gateway.join_agent().await;
        panic!("closed plain session still owns {after_close} content bytes; after client disconnect: {}", gateway.content_bytes());
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_bash_burst_preserves_every_terminal_byte() {
    let args = json!({
        "command": "python3 -c 'import sys; sys.stdout.write(\"\".join(\"%04d\\n\" % i for i in range(300)))'",
        "timeout": 30_000,
    });
    let (mut gateway, scripts) = start(Scripts::new(vec![vec![
        finish(
            vec![],
            "",
            vec![tool("bash-burst", "bash", &args.to_string())],
        ),
        finish(vec![], "done", vec![]),
    ]]))
    .await;
    let session = gateway.open_session().await;
    let response = gateway
        .call("session/prompt", prompt(&session, "run burst"))
        .await;
    assert!(response["result"]["messageId"].is_string(), "{response}");
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut answered = std::collections::HashSet::new();
    loop {
        answer_permissions(&mut gateway, &mut answered).await;
        let updates = session_updates(gateway.trace());
        if updates
            .iter()
            .any(|update| update["sessionUpdate"] == "state_update" && update["state"] == "idle")
        {
            break;
        }
        let chunks = updates
            .iter()
            .filter(|update| update["sessionUpdate"] == "terminal_output_chunk")
            .count();
        assert!(
            Instant::now() < deadline,
            "burst did not finish; delivered {chunks} chunks, content={}, queued={}",
            gateway.content_bytes(),
            gateway.outbox_queued_bytes()
        );
        gateway.collect().await;
    }
    let updates = session_updates(gateway.trace());
    let mut bytes = Vec::new();
    let mut chunks = 0;
    for update in &updates {
        if update["sessionUpdate"] == "terminal_output_chunk" {
            let data = update["data"]
                .as_str()
                .expect("terminal bytes must be base64");
            bytes.extend(
                base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .unwrap(),
            );
            chunks += 1;
        }
    }
    let expected: String = (0..300).map(|i| format!("{i:04}\n")).collect();
    let cell = gateway
        .gateway()
        .lifecycle()
        .session(&session)
        .expect("burst session");
    let status: Vec<_> = updates
        .iter()
        .filter(|update| {
            matches!(
                update["sessionUpdate"].as_str(),
                Some("state_update" | "tool_call_update")
            )
        })
        .map(|update| {
            (
                update["sessionUpdate"].clone(),
                update["state"].clone(),
                update["status"].clone(),
            )
        })
        .collect();
    assert_eq!(chunks, 300, "every line must reach the ACP client exactly once; bytes={}, queued={}, content={}, consumer={:?}, failure_event={:?}, status={status:?}",
        bytes.len(), gateway.outbox_queued_bytes(), gateway.content_bytes(), cell.consumer_failure(), cell.consumer_failure_event_for_test());
    assert_eq!(bytes, expected.as_bytes());
    drop(cell);
    gateway
        .gateway()
        .lifecycle()
        .close(&session)
        .await
        .expect("close burst session");
    assert_eq!(scripts.release_recorded_requests().await, 2);
    timeout(Duration::from_secs(3), async {
        while gateway.content_bytes() != gateway.writer_idle_bytes() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("close must release the burst output owners");
}

// Exercise the real v2 estimator and terminal retained state under a small
// connection budget. An incomplete stream must terminate with an explicit
// resource error; a successful turn must deliver the full byte sequence.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_retained_bash_output_finishes_or_reports_budget_error() {
    use tokio::io::AsyncReadExt;

    const CHILD: &str = "ACP_V2_RETAINED_OUTPUT_TEST_CHILD";
    const STDERR_LIMIT: usize = 16 * 1024;
    if std::env::var_os(CHILD).as_deref() == Some(std::ffi::OsStr::new("1")) {
        retained_bash_output_in_this_process().await;
        return;
    }

    // Native Bash holds the process-wide mutation grant for the full command.
    // Isolate this long fixture so parallel background tests can start Bash.
    let mut child =
        tokio::process::Command::new(std::env::current_exe().expect("locate v2 test executable"))
            .args([
                "--exact",
                stringify!(v2_retained_bash_output_finishes_or_reports_budget_error),
                "--nocapture",
            ])
            .env(CHILD, "1")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("start isolated v2 retained-output fixture");
    let stderr = child
        .stderr
        .take()
        .expect("capture isolated fixture diagnostics");
    let capture = async move {
        let mut bytes = Vec::new();
        stderr
            .take((STDERR_LIMIT + 1) as u64)
            .read_to_end(&mut bytes)
            .await?;
        Ok::<_, std::io::Error>(bytes)
    };
    // Allow time for test setup and close in addition to the original 60s gate.
    let (status, captured) = match timeout(Duration::from_secs(90), async {
        tokio::join!(child.wait(), capture)
    })
    .await
    {
        Ok(results) => results,
        Err(_) => {
            // Tokio's async kill waits for this owned direct child to exit.
            assert!(
                child.kill().await.is_ok(),
                "isolated fixture termination was not confirmed"
            );
            panic!("isolated v2 retained-output fixture exceeded its outer deadline");
        }
    };
    assert!(
        status.is_ok_and(|status| status.success()),
        "isolated v2 retained-output fixture failed"
    );
    let captured = captured.unwrap_or_else(|_| panic!("read isolated fixture diagnostics failed"));
    assert!(
        captured.len() <= STDERR_LIMIT,
        "isolated fixture diagnostics exceeded their size limit"
    );

    let stderr = String::from_utf8_lossy(&captured);
    let (completed, chunks, bytes, elapsed_ms) = stderr
        .lines()
        .find_map(|line| {
            let mut fields = line
                .strip_prefix("v2 retained output: ")?
                .split_whitespace();
            let completed = fields
                .next()?
                .strip_prefix("completed=")?
                .parse::<bool>()
                .ok()?;
            let chunks = fields
                .next()?
                .strip_prefix("chunks=")?
                .parse::<usize>()
                .ok()?;
            let bytes = fields
                .next()?
                .strip_prefix("bytes=")?
                .parse::<usize>()
                .ok()?;
            let elapsed_ms = fields
                .next()?
                .strip_prefix("elapsed_ms=")?
                .parse::<u128>()
                .ok()?;
            fields
                .next()
                .is_none()
                .then_some((completed, chunks, bytes, elapsed_ms))
        })
        .expect("isolated v2 retained-output fixture must report its result");
    eprintln!("v2 retained output: completed={completed} chunks={chunks} bytes={bytes} elapsed_ms={elapsed_ms}");
}

#[cfg(unix)]
async fn retained_bash_output_in_this_process() {
    let lines = 1_500usize;
    let args = json!({
        "command": "python3 -c 'import sys; sys.stdout.write(\"\".join(\"%04d\\n\" % i for i in range(1500)))'",
        "timeout": 60_000,
    });
    let scripts = Scripts::new(vec![vec![
        finish(
            vec![],
            "",
            vec![tool("retained-bash", "bash", &args.to_string())],
        ),
        finish(vec![], "done", vec![]),
    ]]);
    let home = tempfile::tempdir().unwrap();
    let factory = scripts.factory(home.path());
    let limits = acp::ServerLimits {
        content_resource_bytes: 4 * 1024 * 1024,
        ..acp::ServerLimits::default()
    };
    let mut gateway =
        AcpTestRig::start_with_factory(acp::ProtocolFlavor::V2, limits, factory, home).await;
    assert!(gateway.initialize().await.get("result").is_some());
    let session = gateway.open_session().await;
    let response = gateway
        .call("session/prompt", prompt(&session, "run retained output"))
        .await;
    assert!(response["result"]["messageId"].is_string(), "{response}");
    let started = Instant::now();
    let deadline = started + Duration::from_secs(60);
    let mut last_progress = started;
    let mut seen = 0usize;
    let mut answered = std::collections::HashSet::new();
    let idle = loop {
        answer_permissions(&mut gateway, &mut answered).await;
        let updates = session_updates(gateway.trace());
        let chunks = updates
            .iter()
            .filter(|update| update["sessionUpdate"] == "terminal_output_chunk")
            .count();
        if chunks > seen {
            seen = chunks;
            last_progress = Instant::now();
        }
        if let Some(idle) = updates
            .iter()
            .find(|update| update["sessionUpdate"] == "state_update" && update["state"] == "idle")
        {
            break Some(idle.clone());
        }
        if Instant::now() >= deadline
            || (seen > 0 && last_progress.elapsed() >= Duration::from_secs(35))
        {
            break None;
        }
        gateway.collect().await;
    };
    let updates = session_updates(gateway.trace());
    let mut actual = Vec::new();
    for update in &updates {
        if update["sessionUpdate"] == "terminal_output_chunk" {
            actual.extend(
                base64::engine::general_purpose::STANDARD
                    .decode(
                        update["data"]
                            .as_str()
                            .expect("terminal output must be base64"),
                    )
                    .unwrap(),
            );
        }
    }
    let expected: String = (0..lines).map(|i| format!("{i:04}\n")).collect();
    let queued = gateway.outbox_queued_bytes();
    let content = gateway.content_bytes();
    let elapsed = started.elapsed();
    let since_progress = last_progress.elapsed();
    let transport = gateway.gateway().control().termination();
    let consumer_failure = gateway
        .gateway()
        .lifecycle()
        .session(&session)
        .and_then(|cell| cell.consumer_failure());
    let session_state = gateway.gateway().lifecycle().session(&session).map(|cell| {
        let handle = cell.handle();
        let budget_failed = handle
            .frozen_event_sender_for_test()
            .map(|sender| sender.budget_failed());
        (
            cell.is_busy(),
            handle.pending_event_content_bytes(),
            budget_failed,
        )
    });
    if idle.is_none() && !gateway.trace().closed {
        gateway
            .notify("session/cancel", json!({"sessionId": session}))
            .await;
    }
    let closed = timeout(
        Duration::from_secs(10),
        gateway.gateway().lifecycle().close(&session),
    )
    .await;
    if closed.is_err() {
        gateway.close_client().await;
    }
    assert!(
        actual.len() <= expected.len() && expected.as_bytes().starts_with(&actual),
        "delivered bytes must remain an exact prefix"
    );
    let idle = idle.unwrap_or_else(|| panic!(
        "v2 output neither finished nor reported an explicit error before the deadline or progress limit; chunks={seen}, bytes={}, queued={queued}, content={content}, elapsed={elapsed:?}, since_progress={since_progress:?}, transport={transport:?}, consumer_failure={consumer_failure:?}, session_state={session_state:?}, close={closed:?}",
        actual.len(),
    ));
    let ended_normally = idle["stopReason"] == "end_turn";
    if ended_normally {
        assert_eq!(seen, lines);
        assert_eq!(actual, expected.as_bytes());
    } else {
        assert!(
            idle.to_string().contains("content budget"),
            "incomplete output must report its resource error: {idle}"
        );
    }
    closed
        .expect("session close must not hang")
        .expect("session close must succeed");
    eprintln!(
        "v2 retained output: completed={ended_normally} chunks={seen} bytes={} elapsed_ms={}",
        actual.len(),
        elapsed.as_millis()
    );
}

#[cfg(unix)]
async fn v2_output_barrier_waits_for_writer(cancel: bool, fail: bool) {
    use std::sync::atomic::{AtomicBool, Ordering};
    // The separate burst test checks all 300 lines; this case isolates the write gate.
    let args = json!({
        "command": "python3 -c 'import sys; sys.stdout.write(\"\".join(\"%04d\\n\" % i for i in range(4)))'",
        "timeout": 30_000,
    });
    let scripts = Scripts::new(vec![vec![
        finish(
            vec![],
            "",
            vec![tool("barrier-bash", "bash", &args.to_string())],
        ),
        finish(vec![], "done", vec![]),
    ]]);
    let home = tempfile::tempdir().unwrap();
    let factory = scripts.factory(home.path());
    let writer = Arc::new(common::write_gate::FinalGate {
        idle: false,
        text: Some("MDAwMwo="), // base64 of the last line: 0003\n
        update: Some("terminal_output_chunk"),
        blocked: AtomicBool::new(true),
        failed: AtomicBool::new(false),
        entered: tokio::sync::Notify::new(),
        waker: futures::task::AtomicWaker::new(),
    });
    let mut gateway = AcpTestRig::start_with_write_gate(
        acp::ProtocolFlavor::V2,
        acp::ServerLimits::default(),
        factory,
        home,
        "native",
        Some(writer.clone()),
    )
    .await;
    assert!(gateway.initialize().await.get("result").is_some());
    let session = gateway.open_session().await;
    let response = gateway
        .call("session/prompt", prompt(&session, "run burst"))
        .await;
    assert!(response["result"]["messageId"].is_string(), "{response}");
    let entered = writer.entered.notified();
    tokio::pin!(entered);
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut answered = std::collections::HashSet::new();
    loop {
        answer_permissions(&mut gateway, &mut answered).await;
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
        "a second sample overtook unwritten output"
    );
    if fail {
        let cell = gateway
            .gateway()
            .lifecycle()
            .session(&session)
            .expect("barrier session");
        assert!(cell.is_busy());
        assert!(
            gateway.content_bytes() > gateway.writer_idle_bytes(),
            "unwritten output must remain charged"
        );
        writer.failed.store(true, Ordering::SeqCst);
        writer.waker.wake();
        timeout(Duration::from_secs(10), async {
            while cell.is_busy()
                || gateway.outbox().control().termination()
                    != Some(agent_client_protocol::TransportTermination::Failed)
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("actual writer failure must settle the foreground");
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
        assert_eq!(scripts.release_recorded_requests().await, 1);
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
    if cancel {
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
    }
    writer.blocked.store(false, Ordering::SeqCst);
    writer.waker.wake();
    drive_until_idle(&mut gateway, 1).await;
    let updates = session_updates(gateway.trace());
    let idle = updates
        .iter()
        .find(|update| update["sessionUpdate"] == "state_update" && update["state"] == "idle")
        .expect("idle");
    assert_eq!(
        idle["stopReason"],
        if cancel { "cancelled" } else { "end_turn" }
    );
    assert_eq!(scripts.submits(), if cancel { 1 } else { 2 });
    let mut bytes = Vec::new();
    let mut chunks = 0;
    for update in &updates {
        if update["sessionUpdate"] == "terminal_output_chunk" {
            bytes.extend(
                base64::engine::general_purpose::STANDARD
                    .decode(update["data"].as_str().unwrap())
                    .unwrap(),
            );
            chunks += 1;
        }
    }
    let expected: String = (0..4).map(|i| format!("{i:04}\n")).collect();
    assert_eq!(chunks, 4);
    assert_eq!(bytes, expected.as_bytes());
    gateway
        .gateway()
        .lifecycle()
        .close(&session)
        .await
        .expect("close barrier session");
    assert_eq!(
        scripts.release_recorded_requests().await,
        if cancel { 1 } else { 2 }
    );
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
async fn v2_output_barrier_waits_for_writer_and_allows_cancel() {
    v2_output_barrier_waits_for_writer(false, false).await;
    v2_output_barrier_waits_for_writer(true, false).await;
    v2_output_barrier_waits_for_writer(false, true).await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_get_task_output_waits_for_background_output_to_be_written() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::oneshot;

    let args = json!({
        "command": "while [ ! -f acp-release-wait-task ]; do sleep 0.02; done; printf 'BG-BARRIER-%s\\n' 'WITNESS'; sleep 0.1",
        "background": true,
        "timeout": 30_000,
    });
    let started = Arc::new(Notify::new());
    let (events_tx, events_rx) = oneshot::channel();
    let scripts = Scripts::new(vec![vec![
        finish(
            vec![],
            "",
            vec![tool("barrier-bg", "bash", &args.to_string())],
        ),
        ScriptedResponse::DeferredEvents {
            started: started.clone(),
            events: events_rx,
        },
        finish(vec![], "done", vec![]),
    ]]);
    let home = tempfile::tempdir().unwrap();
    let factory = scripts.factory(home.path());
    let writer = Arc::new(common::write_gate::FinalGate {
        idle: false,
        text: Some("QkctQkFSUklFUi1XSVRORVNTCg=="),
        update: Some("terminal_output_chunk"),
        blocked: AtomicBool::new(true),
        failed: AtomicBool::new(false),
        entered: Notify::new(),
        waker: futures::task::AtomicWaker::new(),
    });
    let mut gateway = AcpTestRig::start_with_write_gate(
        acp::ProtocolFlavor::V2,
        acp::ServerLimits::default(),
        factory,
        home,
        "native",
        Some(writer.clone()),
    )
    .await;
    assert!(gateway.initialize().await.get("result").is_some());
    let session = gateway.open_session().await;
    let response = gateway
        .call("session/prompt", prompt(&session, "wait for task"))
        .await;
    assert!(response["result"]["messageId"].is_string(), "{response}");
    let started_wait = started.notified();
    tokio::pin!(started_wait);
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut answered = std::collections::HashSet::new();
    loop {
        answer_permissions(&mut gateway, &mut answered).await;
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
                vec![tool(
                    "wait-task",
                    "get_task_output",
                    &json!({"task_ids":[task_id], "timeout":20_000}).to_string(),
                )],
            ),
        }])
        .expect("provide response");
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        answer_permissions(&mut gateway, &mut answered).await;
        if session_updates(gateway.trace()).iter().any(|update| {
            update["sessionUpdate"] == "tool_call_update"
                && update["name"] == "get_task_output"
                && update["status"] == "in_progress"
        }) {
            break;
        }
        assert!(Instant::now() < deadline, "get_task_output did not start");
        gateway.collect().await;
    }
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
    drive_until_idle(&mut gateway, 1).await;
    assert_eq!(scripts.submits(), 3);
    let bytes = session_updates(gateway.trace())
        .iter()
        .filter(|update| update["sessionUpdate"] == "terminal_output_chunk")
        .filter_map(|update| update["data"].as_str())
        .flat_map(|data| {
            base64::engine::general_purpose::STANDARD
                .decode(data)
                .expect("terminal base64")
        })
        .collect::<Vec<_>>();
    assert_eq!(
        bytes, b"BG-BARRIER-WITNESS\n",
        "background bytes must arrive exactly once"
    );
    gateway
        .gateway()
        .lifecycle()
        .close(&session)
        .await
        .expect("close session");
    drop((tasks, cell));
    assert_eq!(scripts.release_recorded_requests().await, 3);
    timeout(Duration::from_secs(3), async {
        while gateway.content_bytes() != gateway.writer_idle_bytes() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("background and barrier owners must be released");
}
