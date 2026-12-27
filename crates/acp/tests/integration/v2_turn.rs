//! v2 insert failures, cancellation, and post-insert runtime errors.
//! The sampler is scripted and never dials the network.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chat::client_insert_fault::{self, InsertPoint};
use protocol::{ConversationResponse, StopReason};
use sampler::{SamplingError, SamplingEvent, ScriptedResponse};
use serde_json::{json, Value};
use tokio::sync::Notify;
use tokio::time::{timeout, Instant};

use crate::common;

use common::runtime::AcpTestRig;

struct Scripts {
    queue: Arc<std::sync::Mutex<std::collections::VecDeque<Vec<ScriptedResponse>>>>,
}

impl Scripts {
    fn new(sessions: Vec<Vec<ScriptedResponse>>) -> Self {
        Self {
            queue: Arc::new(std::sync::Mutex::new(sessions.into())),
        }
    }

    fn factory(&self, root: &Path) -> Arc<dyn acp::SessionFactory> {
        let queue = Arc::clone(&self.queue);
        let factory = acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: root.to_path_buf(),
        })
        .with_sampler_factory(move || {
            let scripts = queue
                .lock()
                .expect("scripts")
                .pop_front()
                .unwrap_or_default();
            sampler::scripted_handle(scripts).0
        });
        Arc::new(factory)
    }
}

async fn start(scripts: Scripts) -> AcpTestRig {
    start_with(scripts, acp::ServerLimits::default()).await
}

async fn start_with(scripts: Scripts, limits: acp::ServerLimits) -> AcpTestRig {
    let home = tempfile::tempdir().expect("temp home");
    let root = home.path().to_path_buf();
    let factory = scripts.factory(&root);
    let mut gateway =
        AcpTestRig::start_with_factory(acp::ProtocolFlavor::V2, limits, factory, home).await;
    let init = gateway.initialize().await;
    assert!(init.get("result").is_some(), "{init}");
    gateway
}

fn prompt(session: &str, text: &str) -> Value {
    json!({
        "sessionId": session,
        "prompt": [{"type": "text", "text": text}]
    })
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
    panic!("session file for {id} was not under {}", root.display());
}

fn updates(gateway: &AcpTestRig) -> Vec<Value> {
    gateway
        .trace()
        .frames
        .iter()
        .filter(|frame| frame["method"] == "session/update")
        .map(|frame| frame["params"]["update"].clone())
        .collect()
}

async fn idle_with(gateway: &mut AcpTestRig, reason: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Some(update) = updates(gateway).into_iter().find(|update| {
            update["sessionUpdate"] == "state_update"
                && update["state"] == "idle"
                && update["stopReason"] == reason
        }) {
            return update;
        }
        assert!(
            Instant::now() < deadline,
            "idle {reason} was not sent: {}",
            serde_json::to_string(&gateway.trace().frames).unwrap_or_default()
        );
        gateway.collect().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_idle_background_completion_wakes_without_user_message() {
    let completed = |text: &str| {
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
    };
    let wake_text = "background task finished";
    let mut gateway = start(Scripts::new(vec![vec![
        completed("started"),
        completed(wake_text),
    ]]))
    .await;
    let session = gateway.open_session().await;
    let result = gateway
        .call("session/prompt", prompt(&session, "start the task"))
        .await;
    assert!(result["result"]["messageId"].is_string(), "{result}");
    idle_with(&mut gateway, "end_turn").await;
    let before = updates(&gateway).len();
    let cell = gateway.gateway().lifecycle().session(&session).unwrap();
    let tasks = cell.handle().tasks().unwrap();
    let task_id = tasks.insert_test_task(
        "echo background result",
        Arc::new(std::sync::Mutex::new("background result".into())),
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

    let wake_updates = timeout(Duration::from_secs(5), async {
        loop {
            let seen = updates(&gateway);
            if seen[before..].iter().any(|update| {
                update["sessionUpdate"] == "state_update"
                    && update["state"] == "idle"
                    && update["stopReason"] == "end_turn"
            }) {
                break seen;
            }
            gateway.collect().await;
        }
    })
    .await
    .expect("background wake reached the v2 idle state");
    let wake_updates = &wake_updates[before..];
    assert!(wake_updates.iter().any(|update| {
        update["sessionUpdate"] == "state_update" && update["state"] == "running"
    }));
    assert!(wake_updates.iter().any(|update| {
        update["sessionUpdate"] == "agent_message"
            && update["content"].to_string().contains(wake_text)
    }));
    assert!(wake_updates
        .iter()
        .all(|update| update["sessionUpdate"] != "user_message"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_inserted_failure_and_cancel() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let mut response = ConversationResponse::assistant("hidden", vec![]);
    response.stop_reason = Some(StopReason::Stop);
    let mut gateway = start(Scripts::new(vec![
        vec![ScriptedResponse::Events(vec![SamplingEvent::Error {
            request_id: String::new(),
            error: SamplingError::Config {
                message: "boom".into(),
            },
        }])],
        vec![ScriptedResponse::Events(vec![SamplingEvent::Error {
            request_id: String::new(),
            error: SamplingError::Config {
                message: "unreached".into(),
            },
        }])],
        vec![ScriptedResponse::Events(vec![SamplingEvent::Error {
            request_id: String::new(),
            error: SamplingError::Config {
                message: "unreached-commit".into(),
            },
        }])],
        vec![ScriptedResponse::Gated {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
            events: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: response.clone(),
            }],
        }],
        vec![ScriptedResponse::Events(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response,
        }])],
    ]))
    .await;

    let failed = gateway.open_session().await;
    let response = gateway
        .call("session/prompt", prompt(&failed, "inserted then failed"))
        .await;
    let idle_error = idle_with(&mut gateway, "error").await;
    assert_eq!(idle_error["stopReason"], "error");
    assert!(
        response["result"]["messageId"]
            .as_str()
            .is_some_and(|id| !id.is_empty()),
        "a runtime error after insert still returns the message id: {response}"
    );
    assert!(
        response.get("error").is_none(),
        "an inserted prompt must not become an RPC error: {response}"
    );
    let live_user = updates(&gateway)
        .into_iter()
        .find(|update| update["sessionUpdate"] == "user_message")
        .expect("failed turn still echoes the user message");
    assert_eq!(response["result"]["messageId"], live_user["messageId"]);

    let missing = gateway.open_session().await;
    let missing_path = session_file(gateway.cwd().parent().expect("home"), &missing);
    client_insert_fault::arm(&missing_path, InsertPoint::Append);
    let rejected = gateway
        .call("session/prompt", prompt(&missing, "not-inserted"))
        .await;
    assert!(rejected.get("result").is_none(), "{rejected}");
    assert_ne!(rejected["error"]["code"], -32800, "{rejected}");
    let rejected_message = rejected["error"]["message"].as_str().unwrap_or_default();
    assert!(rejected_message.contains("not inserted"), "{rejected}");
    assert!(
        !updates(&gateway).iter().any(|update| {
            update["sessionUpdate"] == "user_message" && update.to_string().contains("not-inserted")
        }),
        "a proved-uncommitted prompt has no live echo"
    );
    assert!(!gateway.trace().closed, "NotInserted keeps the connection");

    gateway
        .send_value(json!([
            {
                "jsonrpc": "2.0",
                "id": "pre-cancel",
                "method": "session/prompt",
                "params": prompt(&missing, "cancel-before-insert")
            },
            {
                "jsonrpc": "2.0",
                "method": "$/cancel_request",
                "params": {"requestId": "pre-cancel"}
            }
        ]))
        .await;
    let early = gateway.wait_id("pre-cancel").await;
    assert_eq!(early["error"]["code"], -32800, "{early}");
    assert!(
        !updates(&gateway)
            .iter()
            .any(|update| { update.to_string().contains("cancel-before-insert") }),
        "cancel before insert does not echo the user message: {early}"
    );

    let uncertain = gateway.open_session().await;
    let uncertain_path = session_file(gateway.cwd().parent().expect("home"), &uncertain);
    client_insert_fault::arm(&uncertain_path, InsertPoint::Receipt);
    gateway
        .begin_call_id(
            "commit-unknown",
            "session/prompt",
            prompt(&uncertain, "commit-unknown"),
        )
        .await;
    let ambiguous = gateway.wait_id("commit-unknown").await;
    assert!(
        ambiguous["result"]["messageId"].is_null() || ambiguous.get("result").is_none(),
        "CommitUnknown must not claim the prompt was inserted: {ambiguous}"
    );
    let ambiguous_message = ambiguous.to_string();
    assert!(
        !ambiguous_message.contains("not inserted"),
        "CommitUnknown must not claim the prompt was not inserted: {ambiguous}"
    );
    assert!(
        gateway.trace().closed || ambiguous_message.contains("connection closed"),
        "CommitUnknown closes the connection: {ambiguous}"
    );

    let mut gateway = start(Scripts::new(vec![vec![ScriptedResponse::Gated {
        started: Arc::clone(&started),
        release: Arc::clone(&release),
        events: vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: {
                let mut response = ConversationResponse::assistant("later", vec![]);
                response.stop_reason = Some(StopReason::Stop);
                response
            },
        }],
    }]]))
    .await;
    let running = gateway.open_session().await;
    let running_path = session_file(gateway.cwd().parent().expect("home"), &running);
    let pause = client_insert_fault::arm_prefix_pause(&running_path);
    gateway
        .begin_call_id(
            "after-insert",
            "session/prompt",
            prompt(&running, "keep-receipt"),
        )
        .await;
    timeout(Duration::from_secs(5), pause.wait_entered())
        .await
        .expect("insert did not pause before the receipt");
    gateway
        .notify("$/cancel_request", json!({"requestId": "after-insert"}))
        .await;
    pause.release();
    let kept = gateway.wait_id("after-insert").await;
    assert!(
        kept["result"]["messageId"]
            .as_str()
            .is_some_and(|id| !id.is_empty()),
        "a cancel after commit keeps the messageId receipt: {kept}"
    );
    assert!(kept.get("error").is_none(), "{kept}");
    timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("turn did not start after the receipt");
    gateway
        .notify("session/cancel", json!({"sessionId": running}))
        .await;
    let idle_cancelled = idle_with(&mut gateway, "cancelled").await;
    assert_eq!(idle_cancelled["stopReason"], "cancelled");
    release.notify_one();
    let again = gateway
        .trace()
        .frames
        .iter()
        .filter(|frame| frame["id"] == "after-insert" && frame.get("error").is_some());
    assert_eq!(
        again.count(),
        0,
        "session/cancel must not replace the messageId receipt"
    );
}

fn completed(text: &str) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: {
            let mut response = ConversationResponse::assistant(text, vec![]);
            response.stop_reason = Some(StopReason::Stop);
            response
        },
    }])
}

/// A running turn rejects further standard prompts, so they do not take
/// foreground slots and another session can still start.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_queued_prompts_do_not_fill_foreground_slots() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let mut gateway = start(Scripts::new(vec![
        vec![ScriptedResponse::Gated {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
            events: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: {
                    let mut response = ConversationResponse::assistant("held", vec![]);
                    response.stop_reason = Some(StopReason::Stop);
                    response
                },
            }],
        }],
        vec![completed("other-session")],
    ]))
    .await;
    let busy = gateway.open_session().await;
    let other = gateway.open_session().await;
    let accepted = gateway
        .call("session/prompt", prompt(&busy, "running-turn"))
        .await;
    assert!(
        accepted["result"]["messageId"].is_string(),
        "the running turn must be accepted: {accepted}"
    );
    timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("running turn did not reach the sampler");
    gateway.collect().await;
    for index in 1..=3 {
        let rejected = gateway
            .call(
                "session/prompt",
                prompt(&busy, &format!("queued-waiter-{index}")),
            )
            .await;
        let rejected_text = rejected.to_string();
        assert!(
            rejected.get("error").is_some(),
            "a second standard prompt must be rejected: {rejected}"
        );
        assert!(
            rejected_text.contains("active prompt"),
            "rejection must name the active prompt: {rejected}"
        );
        assert!(
            !rejected_text.contains("queued-waiter-"),
            "a rejected prompt must not be admitted: {rejected}"
        );
    }
    let started_other = gateway
        .call("session/prompt", prompt(&other, "other-session"))
        .await;
    assert!(
        started_other["result"]["messageId"]
            .as_str()
            .is_some_and(|id| !id.is_empty()),
        "a rejected follow-up must not fill the connection quota: {started_other}"
    );
    release.notify_one();
    gateway.close_session(&busy).await;
    gateway.close_session(&other).await;
    assert_eq!(gateway.session_count(), 0);
}

/// A budget rejection of the idle update must not ReleaseTurn. The messageId
/// receipt stays, and the next queued prompt must not start.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_rejected_idle_does_not_start_the_queued_turn() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let limits = acp::ServerLimits {
        outbound_items: 4,
        outbound_reserved_items: 1,
        ..acp::ServerLimits::default()
    };
    let mut gateway = start_with(
        Scripts::new(vec![vec![
            ScriptedResponse::Gated {
                started: Arc::clone(&started),
                release: Arc::clone(&release),
                events: vec![
                    SamplingEvent::TextDelta {
                        request_id: String::new(),
                        text: "FIRST-BODY".into(),
                    },
                    SamplingEvent::Completed {
                        request_id: String::new(),
                        response: {
                            let mut response =
                                ConversationResponse::assistant("FIRST-BODY", vec![]);
                            response.stop_reason = Some(StopReason::Stop);
                            response
                        },
                    },
                ],
            },
            completed("SECOND-BODY"),
        ]]),
        limits,
    )
    .await;
    let session = gateway.open_session().await;
    let cell = gateway
        .gateway()
        .lifecycle()
        .session(&session)
        .expect("opened session");
    let sender = cell
        .handle()
        .frozen_event_sender_for_test()
        .expect("session event sender");
    let (done, ack) = tokio::sync::oneshot::channel();
    sender
        .send(shell::SessionEvent::ForkBarrier {
            done: Arc::new(std::sync::Mutex::new(Some(done))),
        })
        .expect("enqueue startup barrier");
    timeout(Duration::from_secs(5), ack)
        .await
        .expect("startup events did not pass through v2 pump")
        .expect("startup barrier ack");
    timeout(Duration::from_secs(5), async {
        while gateway.outbox_queued_bytes() != 0 || gateway.queued_bytes() != 0 {
            let _ = gateway.collect().await;
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("startup notifications did not flush before pausing writer");
    gateway.gate().pause();
    gateway
        .begin_call_id(
            "held-prompt",
            "session/prompt",
            prompt(&session, "hold-idle"),
        )
        .await;
    timeout(Duration::from_secs(5), started.notified())
        .await
        .unwrap_or_else(|error| panic!("held turn did not reach the sampler: {error:?}; consumer={:?}; frames={:?}; outbox={}",
            gateway.gateway().lifecycle().session(&session).and_then(|cell| cell.consumer_failure()),
            gateway.trace().frames, gateway.outbox_queued_bytes()));
    gateway
        .begin_call_id(
            "queued-prompt",
            "session/prompt",
            prompt(&session, "queued-after-idle"),
        )
        .await;
    release.notify_one();
    tokio::time::sleep(Duration::from_millis(800)).await;
    gateway.gate().resume();
    let receipt = gateway.wait_id("held-prompt").await;
    assert!(
        receipt["result"]["messageId"]
            .as_str()
            .is_some_and(|id| !id.is_empty()),
        "the accepted messageId receipt must stay: {receipt}"
    );
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let frames = serde_json::to_string(&gateway.trace().frames).unwrap_or_default();
        assert!(
            !frames.contains("\"state\":\"idle\""),
            "idle was written, so the outbound budget did not reject the terminal update: {frames}"
        );
        assert!(
            !frames.contains("SECOND-BODY") && !frames.contains("queued-after-idle"),
            "the shell started the next queued turn without a delivered idle update: {frames}"
        );
        if Instant::now() >= deadline {
            break;
        }
        gateway.collect().await;
    }
}
