//! A completed v1 foreground Bash update must not reference a released terminal.
//! The client is an in-memory peer: it never executes the requested command.

use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

use acp::{
    AcpServerOptions, Gateway, ServerLimits, SessionStorageLayout, ShellSessionFactory,
    WorkspaceProfile,
};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio_util::{
    compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt},
    sync::CancellationToken,
};

// Each bit has one fixed meaning. No frame data or identifiers are recorded.
const STAGES: [(&str, u64); 14] = [
    ("init_reply_valid", 1 << 0),
    ("session_open_valid", 1 << 1),
    ("prompt_sent", 1 << 2),
    ("permission_seen", 1 << 3),
    ("permission_replied", 1 << 4),
    ("create_valid", 1 << 5),
    ("create_replied", 1 << 6),
    ("first_reference_same_session_call_id", 1 << 7),
    ("wait_valid_received", 1 << 8),
    ("wait_reply_sent", 1 << 9),
    ("release_valid_received", 1 << 10),
    ("release_reply_sent", 1 << 11),
    ("completed_same_call_after_release", 1 << 12),
    ("prompt_result", 1 << 13),
];
fn mark(stages: &AtomicU64, bit: usize) {
    stages.fetch_or(1 << bit, Ordering::SeqCst);
}

fn scripted_bash() -> sampler::ScriptedResponse {
    let mut response = protocol::ConversationResponse::assistant(
        "",
        vec![protocol::ToolCall {
            id: "reference-call".into(),
            name: "bash".into(),
            arguments: r#"{"command":"fixture-command"}"#.into(),
        }],
    );
    response.stop_reason = Some(protocol::StopReason::ToolCalls);
    sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
        request_id: String::new(),
        response,
    }])
}

fn scripted_done() -> sampler::ScriptedResponse {
    let mut response = protocol::ConversationResponse::assistant("done", vec![]);
    response.stop_reason = Some(protocol::StopReason::Stop);
    sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
        request_id: String::new(),
        response,
    }])
}

async fn send(writer: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>, value: Value) {
    let mut encoded =
        serde_json::to_vec(&value).unwrap_or_else(|_| panic!("encode fixture frame failed"));
    encoded.push(b'\n');
    writer
        .write_all(&encoded)
        .await
        .unwrap_or_else(|_| panic!("write fixture frame failed"));
    writer
        .flush()
        .await
        .unwrap_or_else(|_| panic!("flush fixture frame failed"));
}

async fn receive(reader: &mut BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>) -> Value {
    let mut line = String::new();
    assert!(
        reader
            .read_line(&mut line)
            .await
            .unwrap_or_else(|_| panic!("read fixture frame failed"))
            != 0,
        "unexpected EOF"
    );
    serde_json::from_str(&line).unwrap_or_else(|_| panic!("invalid fixture frame"))
}

async fn call(
    reader: &mut BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    writer: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>,
    id: &str,
    method: &str,
    params: Value,
) -> Value {
    send(
        writer,
        json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
    )
    .await;
    loop {
        let frame = receive(reader).await;
        if frame["id"] == id {
            return frame;
        }
    }
}

#[tokio::test]
async fn foreground_v1_completed_update_does_not_reference_released_terminal() {
    foreground_v1_terminal(false).await;
}

#[tokio::test]
async fn foreground_v1_failed_output_snapshot_fails_call_after_release() {
    foreground_v1_terminal(true).await;
}

async fn foreground_v1_terminal(fail_output: bool) {
    let expected_status = if fail_output { "failed" } else { "completed" };
    let stages = Arc::new(AtomicU64::new(0));
    let observed = stages.clone();
    let result = tokio::time::timeout(Duration::from_secs(45), async {
        let home = tempfile::tempdir().unwrap_or_else(|_| panic!("home setup failed"));
        let cwd = home.path().join("workspace");
        std::fs::create_dir_all(&cwd).unwrap_or_else(|_| panic!("workspace setup failed"));
        let storage = SessionStorageLayout {
            root: home.path().to_path_buf(),
        };
        let factory = Arc::new(
            ShellSessionFactory::new(storage.clone()).with_sampler_factory(|| {
                sampler::scripted_handle(vec![scripted_bash(), scripted_done()]).0
            }),
        );
        let gateway = Gateway::new(
            factory,
            AcpServerOptions {
                limits: ServerLimits::default(),
                storage,
                workspace: WorkspaceProfile {
                    namespace: "remote".into(),
                    writable_roots: Vec::new(),
                },
                shutdown: CancellationToken::new(),
            },
        );
        let (client, agent) = tokio::io::duplex(256 * 1024);
        let (client_read, mut client_write) = tokio::io::split(client);
        let (agent_read, agent_write) = tokio::io::split(agent);
        let serving = tokio::spawn(async move {
            gateway
                .serve_streams(agent_read.compat(), agent_write.compat_write())
                .await
        });
        let mut reader = BufReader::new(client_read);
        let init = call(
            &mut reader,
            &mut client_write,
            "init",
            "initialize",
            json!({
                "protocolVersion":1,"clientInfo":{"name":"fixture","version":"1"},
                "clientCapabilities":{"terminal":true}
            }),
        )
        .await;
        assert!(init.get("result").is_some(), "initialize failed");
        mark(&stages, 0);
        let opened = call(
            &mut reader,
            &mut client_write,
            "new",
            "session/new",
            json!({
                "cwd":cwd.to_string_lossy(),"mcpServers":[]
            }),
        )
        .await;
        let session = opened["result"]["sessionId"]
            .as_str()
            .unwrap_or_else(|| panic!("missing session id"))
            .to_owned();
        mark(&stages, 1);
        send(
            &mut client_write,
            json!({"jsonrpc":"2.0","id":"prompt","method":"session/prompt",
            "params":{"sessionId":session,"prompt":[{"type":"text","text":"run"}]}}),
        )
        .await;
        mark(&stages, 2);

        let mut display_id: Option<String> = None;
        let mut created = false;
        let mut first_reference = false;
        let mut pending_wait: Option<Value> = None;
        let mut output_requested = false;
        let mut released = false;
        let mut post_release_reference = false;
        let mut completed = false;
        loop {
            let frame = receive(&mut reader).await;
            if frame["id"] == "prompt" {
                assert!(frame.get("result").is_some(), "prompt failed");
                mark(&stages, 13);
                break;
            }
            let method = frame["method"].as_str().unwrap_or("");
            let id = frame.get("id").cloned().unwrap_or(Value::Null);
            if method.starts_with("terminal/") || method == "session/request_permission" {
                assert!(!id.is_null(), "reverse request missing id");
            }
            match method {
                "session/request_permission" => {
                    mark(&stages, 3);
                    send(
                        &mut client_write,
                        json!({"jsonrpc":"2.0","id":id,
                        "result":{"outcome":{"outcome":"selected","optionId":"allow-once"}}}),
                    )
                    .await;
                    mark(&stages, 4);
                }
                "terminal/create" => {
                    assert!(
                        frame["params"]["sessionId"].as_str() == Some(session.as_str()),
                        "create session mismatch"
                    );
                    assert!(!created, "duplicate create");
                    created = true;
                    mark(&stages, 5);
                    send(
                        &mut client_write,
                        json!({"jsonrpc":"2.0","id":id,
                        "result":{"terminalId":"fixture-terminal"}}),
                    )
                    .await;
                    mark(&stages, 6);
                }
                "terminal/wait_for_exit" => {
                    assert!(created, "wait preceded create");
                    assert!(
                        frame["params"]["sessionId"].as_str() == Some(session.as_str()),
                        "wait session mismatch"
                    );
                    assert!(
                        frame["params"]["terminalId"].as_str() == Some("fixture-terminal"),
                        "wait terminal mismatch"
                    );
                    assert!(pending_wait.is_none(), "duplicate wait");
                    pending_wait = Some(id);
                    mark(&stages, 8);
                }
                "terminal/output" => {
                    assert!(created, "output preceded create");
                    assert!(
                        frame["params"]["sessionId"].as_str() == Some(session.as_str()),
                        "output session mismatch"
                    );
                    assert!(
                        frame["params"]["terminalId"].as_str() == Some("fixture-terminal"),
                        "output terminal mismatch"
                    );
                    output_requested = true;
                    let reply = if fail_output {
                        json!({"jsonrpc":"2.0","id":id,
                            "error":{"code":-32603,"message":"fixture output unavailable"}})
                    } else {
                        json!({"jsonrpc":"2.0","id":id,
                            "result":{"output":"","truncated":false}})
                    };
                    send(&mut client_write, reply).await;
                }
                "terminal/release" => {
                    assert!(
                        created && first_reference,
                        "release preceded create or first reference"
                    );
                    assert!(!released, "duplicate release");
                    assert!(
                        frame["params"]["sessionId"].as_str() == Some(session.as_str()),
                        "release session mismatch"
                    );
                    assert!(
                        frame["params"]["terminalId"].as_str() == Some("fixture-terminal"),
                        "release terminal mismatch"
                    );
                    mark(&stages, 10);
                    send(
                        &mut client_write,
                        json!({"jsonrpc":"2.0","id":id,"result":{}}),
                    )
                    .await;
                    released = true;
                    mark(&stages, 11);
                }
                "session/update" => {
                    assert!(
                        frame["params"]["sessionId"].as_str() == Some(session.as_str()),
                        "update session mismatch"
                    );
                    let update = &frame["params"]["update"];
                    if update["sessionUpdate"] == "tool_call" {
                        assert!(
                            update["name"] == "bash" && update["kind"] == "execute",
                            "unexpected tool call"
                        );
                        assert!(display_id.is_none(), "multiple tool calls");
                        display_id = Some(
                            update["toolCallId"]
                                .as_str()
                                .filter(|id| !id.is_empty())
                                .unwrap_or_else(|| panic!("missing display id"))
                                .to_owned(),
                        );
                    }
                    let is_call = display_id
                        .as_deref()
                        .is_some_and(|id| update["toolCallId"].as_str() == Some(id));
                    let reference = update["content"].as_array().is_some_and(|items| {
                        items.iter().any(|item| {
                            item["type"] == "terminal" && item["terminalId"] == "fixture-terminal"
                        })
                    });
                    if is_call && reference {
                        if released && update["status"] == expected_status {
                            post_release_reference = true;
                        }
                        if !released {
                            first_reference = true;
                            mark(&stages, 7);
                        }
                    }
                    if is_call && matches!(update["status"].as_str(), Some("failed" | "completed"))
                    {
                        assert_eq!(update["status"], expected_status);
                        if fail_output {
                            assert!(update["content"].as_array().unwrap().iter().any(|item| {
                                item["content"]["text"].as_str().is_some_and(|text| {
                                    text.contains("command output snapshot unavailable")
                                })
                            }));
                        }
                        assert!(released, "completed update preceded release response");
                        completed = true;
                        mark(&stages, 12);
                    }
                }
                _ if !id.is_null() => panic!("unexpected reverse request"),
                _ => {}
            }
            // The held wait is the latch: the client cannot complete until it has
            // actually received the first terminal reference.
            if first_reference {
                if let Some(id) = pending_wait.take() {
                    send(
                        &mut client_write,
                        json!({"jsonrpc":"2.0","id":id,"result":{"exitCode":0}}),
                    )
                    .await;
                    mark(&stages, 9);
                }
            }
        }
        assert!(
            first_reference && output_requested && released && completed,
            "fixture did not reach successful foreground release and completion"
        );
        assert!(
            !post_release_reference,
            "completed tool update referenced the released client terminal"
        );
        drop(client_write);
        serving.abort();
    })
    .await;
    if result.is_err() {
        let bits = observed.load(Ordering::SeqCst);
        let mut line = String::from("fixture_timeout_stages");
        for (name, bit) in STAGES {
            line.push(' ');
            line.push_str(name);
            line.push_str(if bits & bit != 0 { "=1" } else { "=0" });
        }
        eprintln!("{line}");
        panic!("fixture exceeded hard deadline");
    }
}
