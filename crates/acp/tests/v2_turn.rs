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

mod common;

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
