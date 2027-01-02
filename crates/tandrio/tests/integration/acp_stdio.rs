//! The real `tandrio` binary speaking ACP on stdio.

use std::collections::VecDeque;
use std::io::{Read as _, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stdio_binary_and_cli_conflicts() {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_tandrio"));
    assert_conflicts(&bin);

    let state = tempfile::tempdir().unwrap();
    let left = state.path().join("left");
    let right = state.path().join("right");
    std::fs::create_dir_all(&left).unwrap();
    std::fs::create_dir_all(&right).unwrap();
    std::fs::write(left.join("marker.txt"), b"marker").unwrap();
    let mock = Mock::spawn().await;
    let api_key = "nb-acp-secret-canary";
    write_config(state.path(), &mock.url, api_key);

    let mut agent = Agent::spawn(&bin, state.path());
    let before = mock.requests();
    let init = agent
        .call(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientInfo": {"name": "acp-stdio-test", "version": "0"},
                "clientCapabilities": {}
            }),
        )
        .await;
    let requests_during_initialize = mock.requests() - before;
    assert!(init.get("result").is_some(), "{init}");
    assert_eq!(init["result"]["protocolVersion"], 1, "{init}");

    let auth = agent
        .call(
            "authenticate",
            json!({"methodId": "configured_credentials"}),
        )
        .await;
    assert!(auth.get("result").is_some(), "{auth}");

    let first = open_session(&mut agent, &left).await;
    let second = open_session(&mut agent, &right).await;
    assert_ne!(first, second);
    let rejected = agent
        .call(
            "session/new",
            json!({
                "cwd": right.display().to_string(),
                "mcpServers": [],
                "_meta": {"namespace": "evil", "helper": "override", "workspaceProfile": "remote"}
            }),
        )
        .await;
    if rejected.get("result").is_some() {
        let id = rejected["result"]["sessionId"].as_str().unwrap_or("");
        assert!(!id.is_empty(), "{rejected}");
    } else {
        assert!(rejected.get("error").is_some(), "{rejected}");
    }

    let listed = agent
        .call(
            "session/prompt",
            json!({
                "sessionId": first,
                "prompt": [{"type": "text", "text": "list the workspace"}]
            }),
        )
        .await;
    assert_eq!(listed["result"]["stopReason"], "end_turn", "{listed}");
    assert!(
        agent
            .seen
            .iter()
            .any(|frame| frame.to_string().contains("tool_call")),
        "expected a tool call update: {}",
        agent
            .seen
            .iter()
            .filter_map(|frame| serde_json::to_string(frame).ok())
            .collect::<Vec<_>>()
            .join("\n")
    );

    let prompt_id = agent.begin_call(
        "session/prompt",
        json!({
            "sessionId": second,
            "prompt": [{"type": "text", "text": "hang"}]
        }),
    );
    mock.wait_until(3, Duration::from_secs(15)).await;
    agent.notify("session/cancel", json!({"sessionId": second}));
    let cancelled = agent.wait_id(&prompt_id, Duration::from_secs(20)).await;
    assert_eq!(
        cancelled["result"]["stopReason"], "cancelled",
        "{cancelled}"
    );

    let (stdout_lines, stderr, status) = agent.close().await;
    assert!(status.success(), "clean EOF status {status}");
    assert!(
        stdout_lines
            .iter()
            .all(|line| serde_json::from_str::<Value>(line).is_ok()),
        "stdout is not ACP JSON: {stdout_lines:?}"
    );
    let closed = shutdown_report(&stderr);
    assert_eq!(closed.live_owned_resources, 0, "{stderr}");
    assert!(!stderr.contains(api_key), "stderr leaked the credential");

    let mut again = Agent::spawn(&bin, state.path());
    let before = mock.requests();
    let init = again
        .call(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientInfo": {"name": "acp-stdio-test", "version": "0"},
                "clientCapabilities": {}
            }),
        )
        .await;
    assert_eq!(mock.requests() - before, 0);
    assert!(init.get("result").is_some(), "{init}");
    let resumed = again
        .call(
            "session/resume",
            json!({
                "sessionId": first,
                "cwd": left.display().to_string(),
                "mcpServers": []
            }),
        )
        .await;
    assert!(resumed.get("result").is_some(), "resume failed: {resumed}");
    let auth = again
        .call(
            "authenticate",
            json!({"methodId": "configured_credentials"}),
        )
        .await;
    assert!(auth.get("result").is_some(), "{auth}");
    let continued = again
        .call(
            "session/prompt",
            json!({
                "sessionId": first,
                "prompt": [{"type": "text", "text": "continue"}]
            }),
        )
        .await;
    assert_eq!(continued["result"]["stopReason"], "end_turn", "{continued}");
    let (_stdout, stderr, status) = again.close().await;
    assert!(status.success(), "resume EOF status {status}");
    assert!(!stderr.contains(api_key));
    assert_eq!(shutdown_report(&stderr).live_owned_resources, 0, "{stderr}");
    assert_eq!(requests_during_initialize, 0);
}

#[test]
fn retry_only_the_pending_setup_write_on_session_close() {
    let pending =
        json!({"error":{"code":-32603,"message":"response write unconfirmed; retry close"}});
    assert!(Agent::retryable("session/close", &pending));
    assert!(!Agent::retryable("session/new", &pending));
    assert!(!Agent::retryable("session/prompt", &pending));
    assert!(!Agent::retryable(
        "session/close",
        &json!({"error":{
            "code":-32603,"message":"session shutdown not confirmed; retry close"
        }})
    ));
    assert!(!Agent::retryable("session/close", &json!({"result":{}})));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_session_startup_needs_no_extra_input_to_finish() {
    let bin = Path::new(env!("CARGO_BIN_EXE_tandrio"));
    let server = serde_json::to_string(&mcp::fixture_server_bin()).unwrap();
    let mock = Mock::spawn().await;
    for version in [1, 2] {
        let state = tempfile::tempdir().unwrap();
        let cwd = state.path().join("workspace");
        let log = state.path().join("mcp.log");
        std::fs::create_dir(&cwd).unwrap();
        write_config(state.path(), &mock.url, "startup-test-secret");
        let mut config = std::fs::OpenOptions::new()
            .append(true)
            .open(state.path().join(".tandrio/config.toml"))
            .unwrap();
        writeln!(config, "\n[mcp_servers.docs]\ncommand = {server}").unwrap();
        writeln!(
            config,
            "env = {{ CALL_LOG = {} }}",
            serde_json::to_string(&log).unwrap()
        )
        .unwrap();

        let mut agent = Agent::spawn(bin, state.path());
        agent.login(version, "concurrent-startup").await;
        let requests: Vec<_> = (0..4)
            .map(|_| agent.begin_call("session/new", json!({"cwd":cwd,"mcpServers":[]})))
            .collect();
        // Sending another frame can mask a lost wake in the session driver.
        let mut sessions = std::collections::BTreeSet::new();
        for request in requests {
            let reply = agent.wait_id(&request, Duration::from_secs(20)).await;
            let id = reply["result"]["sessionId"].as_str().expect("session/new");
            assert!(sessions.insert(id.to_owned()), "{reply}");
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            while std::fs::read_to_string(&log)
                .unwrap_or_default()
                .lines()
                .filter(|l| *l == "spawn")
                .count()
                < sessions.len()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("all session MCP servers must start");
        for id in sessions {
            let reply = agent.call("session/close", json!({"sessionId":id})).await;
            assert!(reply.get("result").is_some(), "{reply}");
        }
        let (_, stderr, status) = agent.close().await;
        assert!(status.success(), "{stderr}");
        assert_eq!(shutdown_report(&stderr).live_owned_resources, 0, "{stderr}");
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sigterm_closes_idle_acp_input_even_with_the_client_pipe_open() {
    let state = tempfile::tempdir().unwrap();
    let mock = Mock::spawn().await;
    write_config(state.path(), &mock.url, "signal-test-secret");
    let mut agent = Agent::spawn(Path::new(env!("CARGO_BIN_EXE_tandrio")), state.path());
    agent.login(1, "shutdown-test").await;
    let _session = open_session(&mut agent, state.path()).await;
    let pid = agent.child.as_ref().unwrap().id();
    // SAFETY: this is our unreaped child. Keep its stdin open through exit.
    assert_eq!(unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) }, 0);
    let (_, stderr, status) = agent.wait_for_exit(Duration::from_secs(8)).await;
    assert!(status.success(), "{stderr}");
    assert_eq!(shutdown_report(&stderr).live_owned_resources, 0, "{stderr}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn responses_full_fork_reuses_parent_request_surface_and_delivers_structured_result() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock as HttpMock, MockServer, Request, ResponseTemplate};

    const PARENT_TASK: &str = "Delegate the ACP fork cache fixture.";
    const CHILD_DONE: &str = "ACP_FORK_CHILD_DONE";
    const SPAWN_CALL: &str = "call-fork-spawn";
    const ASK_CALL: &str = "call-fork-ask";
    const WAIT_CALL: &str = "call-fork-wait";
    let review = json!({
        "overall_correctness": "correct",
        "explanation": format!("{}{CHILD_DONE}", "Verified the review fixture. ".repeat(350)),
        "confidence": 0.95
    });
    let review_body = review.to_string();
    assert!(review_body.len() > 8192);

    let is_child = |request: &Value| {
        request["input"]
            .to_string()
            .contains("<fork_context agent_path=")
    };
    let is_parent = |request: &Value| {
        request["input"].to_string().contains(PARENT_TASK)
            && request["instructions"]
                .as_str()
                .is_some_and(|s| s.contains("# Agent Capabilities"))
    };
    let tool_output = |request: &Value, call_id: &str| {
        request["input"]
            .as_array()
            .and_then(|items| {
                items.iter().find(|item| {
                    item["type"] == "function_call_output" && item["call_id"] == call_id
                })
            })
            .and_then(|item| item.get("output"))
            .cloned()
    };
    let function = |call_id: &str, name: &str, arguments: Value| {
        json!({"type":"function_call", "id":format!("fc-{call_id}"), "call_id":call_id,
            "name":name, "arguments":arguments.to_string()})
    };
    let message = |text: &str| json!({"type":"message", "role":"assistant", "content":[{"type":"output_text","text":text}]});

    let server = MockServer::start().await;
    HttpMock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(move |request: &Request| {
            let request: Value = request.body_json().unwrap();
            let output = if is_child(&request) {
                if tool_output(&request, ASK_CALL).is_some() {
                    message(&review_body)
                } else {
                    function(ASK_CALL, "ask_user", json!({
                        "questions": [{
                            "header": "Color",
                            "question": "Choose a color.",
                            "options": [
                                {"label": "Red", "description": "Warm color"},
                                {"label": "Blue", "description": "Cool color"}
                            ]
                        }]
                    }))
                }
            } else if is_parent(&request) {
                if request["input"].to_string().contains(CHILD_DONE)
                    || tool_output(&request, WAIT_CALL).is_some()
                {
                    message("ACP_FORK_PARENT_DONE")
                } else if tool_output(&request, SPAWN_CALL).is_some() {
                    function(WAIT_CALL, "wait_agent", json!({"timeout_ms":5_000}))
                } else {
                    function(SPAWN_CALL, "spawn_agent", json!({
                        "task_name":"cache_probe", "agent_type":"structured_checker", "fork_turns":"all", "message":"Run the child cache fixture."
                    }))
                }
            } else {
                message("ACP Fork Cache Fixture")
            };
            let event = json!({"type":"response.completed", "response":{
                "id":"resp-acp-fork", "status":"completed", "output":[output],
                "usage":{"input_tokens":3000,"output_tokens":20}
            }});
            ResponseTemplate::new(200).set_body_raw(
                format!("event: response.completed\ndata: {event}\n\n"),
                "text/event-stream",
            )
        })
        .mount(&server)
        .await;

    let state = tempfile::tempdir().unwrap();
    let config = state.path().join(".tandrio");
    let agents_dir = config.join("agents");
    std::fs::create_dir_all(&agents_dir).unwrap();
    std::fs::write(
        agents_dir.join("structured_checker.md"),
        r#"---
name: structured_checker
description: Structured check
output:
  type: object
  required: [overall_correctness, explanation, confidence]
  additionalProperties: false
  properties:
    overall_correctness:
      type: string
      enum: [correct, incorrect]
    explanation:
      type: string
    confidence:
      type: number
      minimum: 0
      maximum: 1
---

Return structured JSON.
"#,
    )
    .unwrap();
    std::fs::write(
        config.join("config.toml"),
        format!(
            r#"
api = "responses"
base_url = "{}/v1"
api_key = "fixture"
auth = "api_key"
model = "stdio-model"
model_discovery = false
context_window = 64000
prompt_cache = true
supports_prompt_cache_key = true
"#,
            server.uri(),
        ),
    )
    .unwrap();

    let mut agent = Agent::spawn(Path::new(env!("CARGO_BIN_EXE_tandrio")), state.path());
    let init = agent
        .call(
            "initialize",
            json!({"protocolVersion":1,"clientCapabilities":{}}),
        )
        .await;
    assert_eq!(init["result"]["protocolVersion"], 1, "{init}");
    let auth = agent
        .call("authenticate", json!({"methodId":"configured_credentials"}))
        .await;
    assert!(auth.get("result").is_some(), "{auth}");
    let session = open_session(&mut agent, state.path()).await;
    let finished = agent
        .call(
            "session/prompt",
            json!({
                "sessionId":session, "prompt":[{"type":"text","text":PARENT_TASK}]
            }),
        )
        .await;
    let (_, stderr, exit) = agent.close().await;
    assert!(exit.success(), "{exit}: {stderr}");
    assert_eq!(
        finished["result"]["stopReason"], "end_turn",
        "{finished}: {stderr}"
    );

    let requests: Vec<Value> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|request| request.body_json().unwrap())
        .collect();
    let parent = requests
        .iter()
        .find(|request| is_parent(request) && !is_child(request))
        .expect("expected a parent Responses request");
    let child = requests
        .iter()
        .find(|request| is_child(request))
        .expect("expected a full-fork child Responses request");
    assert!(parent["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|tool| tool["name"] == "ask_user"));
    let tool_names = |request: &Value| -> Vec<Value> {
        request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].clone())
            .collect()
    };
    assert_eq!(
        tool_names(parent),
        tool_names(child),
        "full fork changed tool declarations"
    );
    assert_eq!(
        parent["tools"], child["tools"],
        "full fork changed tool schemas"
    );
    assert!(parent["prompt_cache_key"]
        .as_str()
        .is_some_and(|key| !key.is_empty()));
    assert_eq!(parent["prompt_cache_key"], child["prompt_cache_key"]);
    assert_eq!(parent["instructions"], child["instructions"]);
    assert!(child["input"]
        .as_array()
        .unwrap()
        .starts_with(parent["input"].as_array().unwrap()));

    let refusal = requests
        .iter()
        .filter(|request| is_child(request))
        .find_map(|request| tool_output(request, ASK_CALL))
        .expect("expected the child's denied ask_user tool result");
    assert!(
        refusal
            .to_string()
            .contains("tool 'ask_user' is not allowed in this agent session"),
        "{refusal}"
    );
    let result_message = requests
        .iter()
        .filter(|request| is_parent(request) && !is_child(request))
        .flat_map(|request| request["input"].as_array().unwrap())
        .filter_map(|item| item["content"].as_array())
        .flatten()
        .filter_map(|block| block["text"].as_str())
        .find(|text| text.contains("kind=\"turn_result\" from=\"/root/cache_probe\""))
        .expect("expected the child's turn result in the parent's model request");
    let (header, payload) = result_message.split_once(">\n").unwrap();
    assert!(header.contains("status=\"completed\""), "{header}");
    assert!(!header.contains("truncated=\"true\""), "{header}");
    let body: String = serde_json::from_str(payload.strip_suffix("\n</agent_message>").unwrap())
        .expect("expected a JSON-encoded result body");
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), review);
}

fn assert_conflicts(bin: &Path) {
    let cases = [
        vec!["--acp", "-p"],
        vec!["--acp", "hello"],
        vec!["--acp", "--resume"],
        vec![
            "--acp",
            "--acp-login",
            "--provider",
            "alpha",
            "--config",
            "/tmp/tandrio-acp-absent.toml",
        ],
        vec!["--acp-state-dir", "/tmp"],
    ];
    for args in cases {
        let output = Command::new(bin)
            .args(args.iter().copied())
            .env_remove("TANDRIO_API_KEY")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?} {output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("cannot be combined") || stderr.contains("requires --acp"),
            "{args:?}: {stderr}"
        );
        assert!(output.stdout.is_empty(), "{args:?} wrote stdout");
    }
}

fn write_config(state: &Path, base_url: &str, api_key: &str) {
    write_config_with_context_window(state, base_url, api_key, 64_000);
}

fn write_config_with_context_window(state: &Path, base_url: &str, api_key: &str, context: u32) {
    let encoded_api_key = serde_json::to_string(api_key).unwrap();
    let dir = state.join(".tandrio");
    std::fs::create_dir_all(&dir).unwrap();
    let text = format!(
        r#"
api = "chat_completions"
base_url = "{base_url}"
api_key = {encoded_api_key}
auth = "api_key"
model = "stdio-model"
model_discovery = false
context_window = {context}
max_completion_tokens = 512
include_stream_options = false
"#
    );
    std::fs::write(dir.join("config.toml"), text).unwrap();
}

async fn open_session(agent: &mut Agent, cwd: &Path) -> String {
    let opened = agent
        .call(
            "session/new",
            json!({
                "cwd": cwd.display().to_string(),
                "mcpServers": []
            }),
        )
        .await;
    opened["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("session/new failed: {opened}"))
        .to_string()
}

struct ShutdownReport {
    live_owned_resources: usize,
}

fn shutdown_report(stderr: &str) -> ShutdownReport {
    let line = stderr
        .lines()
        .rev()
        .find(|line| line.starts_with("acp_shutdown "))
        .unwrap_or_else(|| panic!("missing shutdown report in {stderr}"));
    let value = line
        .split("live_owned_resources=")
        .nth(1)
        .unwrap_or_else(|| panic!("bad shutdown report {line}"));
    let number = value.split_whitespace().next().unwrap_or(value);
    ShutdownReport {
        live_owned_resources: number.trim().parse().expect(value),
    }
}

// The full state scan includes randomly named workspace paths. A two-character
// key can occur in a path even when no provider credentials were persisted.
const PROVIDER_CANARY_KEY: &str = "fixture-key-private-K7";

/// The provider echoes the credentials it actually received, through the real
/// SDK-backed stdio agent, shell turn events, and on-disk session journals.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn provider_errors_never_publish_or_persist_request_secrets() {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_tandrio"));
    for version in [1, 2] {
        for mode in [
            "http",
            "stream",
            "retry",
            "json_escape",
            "form_encoding",
            "slash_trailing",
            "slash_leading",
            "slash_internal",
            "slash_unicode",
            "slash_nested",
            "numeric_scalar",
        ] {
            let state = tempfile::tempdir().unwrap();
            // Exercise the old false positive without excluding paths from the scan.
            let cwd = state.path().join("workspace-K7");
            std::fs::create_dir_all(&cwd).unwrap();
            let key = match mode {
                "slash_trailing" | "slash_nested" => r"boundary-private-903\",
                "slash_leading" => r"\boundary-private-903",
                "slash_internal" => r"boundary-\n-private-903",
                "slash_unicode" => r"boundary-\u0037-private-903\",
                "numeric_scalar" => "7312345678901234.00",
                _ => PROVIDER_CANARY_KEY,
            };
            let scripts = if mode == "numeric_scalar" {
                vec![Script::NumericProviderError { key: key.into() }]
            } else if mode.starts_with("slash_") {
                vec![Script::BoundaryProviderError {
                    key: key.into(),
                    nested: mode == "slash_nested",
                    unicode: mode == "slash_unicode",
                }]
            } else if mode == "json_escape" || mode == "form_encoding" {
                vec![Script::EncodedProviderError {
                    json_escape: mode == "json_escape",
                }]
            } else if mode == "retry" {
                vec![
                    Script::ProviderError {
                        stream: true,
                        retry: true,
                    },
                    Script::ProviderError {
                        stream: true,
                        retry: false,
                    },
                ]
            } else {
                vec![Script::ProviderError {
                    stream: mode == "stream",
                    retry: false,
                }]
            };
            let mock = Mock::spawn_with(scripts).await;
            let header = "fixture-header-private-731";
            let query = if mode == "form_encoding" {
                "private~*token+value"
            } else {
                "fixture-query-private-728"
            };
            write_config(state.path(), &mock.url, key);
            let config_file = state.path().join(".tandrio/config.toml");
            let mut config = std::fs::read_to_string(&config_file).unwrap();
            config.push_str(&format!("\n[headers]\nx-fixture-private = \"{header}\"\n[query_params]\ncredential = \"{query}\"\n"));
            std::fs::write(&config_file, config).unwrap();
            let mut agent = Agent::spawn(&bin, state.path());
            agent.login(version, "credential-canary").await;
            let session = open_session(&mut agent, &cwd).await;
            let prompt = agent
                .call(
                    "session/prompt",
                    json!({"sessionId": session,
                "prompt": [{"type": "text", "text": "provider failure canary"}]}),
                )
                .await;
            if version == 1 {
                assert_eq!(prompt["error"]["code"], -32603, "missing provider error");
                assert!(prompt["error"]["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("rejected")));
            } else {
                assert!(prompt.get("result").is_some());
                tokio::time::timeout(Duration::from_secs(20), async {
                    while !agent.seen.iter().any(|frame| {
                        frame["params"]["update"]["state"] == "idle"
                            && frame["params"]["update"].get("stopReason").is_some()
                    }) {
                        let frame = agent
                            .incoming
                            .recv()
                            .await
                            .expect("agent closed before idle");
                        agent.push(frame);
                    }
                })
                .await
                .expect("provider error never reached idle");
                assert!(
                    agent.seen.iter().any(|frame| {
                        frame["params"]["update"]["error"]["message"]
                            .as_str()
                            .is_some_and(|message| message.contains("rejected"))
                    }),
                    "missing v2 error stop diagnostic"
                );
            }
            let (stdout, stderr, status) = agent.close().await;
            assert!(status.success(), "agent did not close cleanly");
            assert_eq!(
                mock.chat.load(Ordering::SeqCst),
                if mode == "retry" { 2 } else { 1 }
            );
            let mut persisted = Vec::new();
            collect_canary_state(state.path(), &config_file, &mut persisted);
            assert!(
                persisted.iter().any(|(path, _)| path
                    .extension()
                    .is_some_and(|extension| extension == "jsonl")),
                "no durable session history was exercised"
            );
            for secret in [
                key,
                "fixture-key-private",
                header,
                query,
                r"K\u0037",
                r"K\\u0037",
                "private%7E*token%2Bvalue",
                "private-903",
                "7312345678901234",
            ] {
                assert!(
                    stdout.iter().all(|line| !line.contains(secret)),
                    "v{version}/{mode} stdout exposed credential"
                );
                assert!(
                    !stderr.contains(secret),
                    "v{version}/{mode} stderr exposed credential"
                );
                assert!(
                    persisted.iter().all(|(_, bytes)| !bytes
                        .windows(secret.len())
                        .any(|window| window == secret.as_bytes())),
                    "v{version}/{mode} persisted credential"
                );
            }
            println!("provider-error canary v{version}/{mode}: actual_http_requests={} wire+stderr+history safe", mock.chat.load(Ordering::SeqCst));
        }
    }
}

fn collect_canary_state(root: &Path, config_file: &Path, files: &mut Vec<(PathBuf, Vec<u8>)>) {
    for entry in std::fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect_canary_state(&path, config_file, files);
        } else if path != config_file {
            files.push((path.clone(), std::fs::read(path).unwrap()));
        }
    }
}

struct Agent {
    child: Option<Child>,
    stdin: Option<std::process::ChildStdin>,
    incoming: tokio::sync::mpsc::UnboundedReceiver<Value>,
    stdout_task: Option<tokio::task::JoinHandle<Vec<String>>>,
    stderr_task: Option<tokio::task::JoinHandle<String>>,
    buffer: VecDeque<Value>,
    seen: Vec<Value>,
    next_id: u64,
    editor: Option<String>,
    editor_reads: usize,
    editor_writes: usize,
    docker_terminal: Option<DockerTerminalClient>,
}

struct DockerTerminalClient {
    docker: PathBuf,
    container: String,
    helper_root: String,
    next_id: usize,
    processes: std::collections::HashMap<String, DockerTerminalProcess>,
    created: usize,
    released: usize,
}
struct DockerTerminalProcess {
    child: Child,
    status: Option<std::process::ExitStatus>,
}
impl DockerTerminalClient {
    fn respond(&mut self, method: &str, params: &Value) -> Value {
        match method {
            "terminal/create" => {
                let command = params["command"].as_str().expect("terminal command");
                let args = params["args"].as_array().expect("terminal args");
                assert_eq!(command, "/opt/acp-bins/tandrio-acp-helper");
                assert_eq!(args.len(), 1);
                assert!(args[0].as_str().unwrap().starts_with("nbjob1_"));
                let mut child = Command::new(&self.docker);
                child
                    .args(["--context", "desktop-linux", "exec", "-i", "--workdir"])
                    .arg(params["cwd"].as_str().expect("terminal cwd"))
                    .arg("--env")
                    .arg(format!("TANDRIO_HELPER_ROOT={}", self.helper_root))
                    .arg(&self.container)
                    .arg(command);
                for arg in args {
                    child.arg(arg.as_str().unwrap());
                }
                let child = child
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .expect("start helper through container terminal");
                let id = format!("docker-terminal-{}", self.next_id);
                self.next_id += 1;
                self.created += 1;
                assert!(self
                    .processes
                    .insert(
                        id.clone(),
                        DockerTerminalProcess {
                            child,
                            status: None
                        }
                    )
                    .is_none());
                json!({"terminalId":id})
            }
            "terminal/wait_for_exit" => {
                let process = self
                    .processes
                    .get_mut(params["terminalId"].as_str().unwrap())
                    .expect("live terminal");
                if process.status.is_none() {
                    process.status = Some(process.child.wait().expect("wait terminal process"));
                }
                let status = process.status.unwrap();
                json!({"exitCode":status.code().expect("normal helper process exit")})
            }
            "terminal/output" => {
                let process = self
                    .processes
                    .get(params["terminalId"].as_str().unwrap())
                    .expect("live terminal");
                let mut output = json!({"output":"", "truncated":false});
                if let Some(status) = process.status {
                    output["exitStatus"] = json!({"exitCode":status.code()});
                }
                output
            }
            "terminal/release" => {
                let process = self
                    .processes
                    .remove(params["terminalId"].as_str().unwrap())
                    .expect("release exactly once");
                assert!(
                    process.status.is_some(),
                    "terminal must be reaped before release"
                );
                self.released += 1;
                json!({})
            }
            other => panic!("unexpected Docker terminal request: {other}"),
        }
    }
}
impl Drop for DockerTerminalClient {
    fn drop(&mut self) {
        for process in self.processes.values_mut() {
            if process.status.is_none() {
                let _ = process.child.kill();
                let _ = process.child.wait();
            }
        }
    }
}

impl Agent {
    async fn login(&mut self, version: u64, name: &str) {
        let (params, login) = if version == 1 {
            (
                json!({"protocolVersion": 1, "clientCapabilities": {}}),
                "authenticate",
            )
        } else {
            (
                json!({"protocolVersion": 2, "info": {"name": name, "version": "0"}, "capabilities": {}}),
                "auth/login",
            )
        };
        let init = self.call("initialize", params).await;
        assert_eq!(init["result"]["protocolVersion"], version, "{init}");
        let auth = self
            .call(login, json!({"methodId": "configured_credentials"}))
            .await;
        assert!(auth.get("result").is_some(), "{auth}");
    }

    fn spawn(bin: &Path, state: &Path) -> Self {
        let mut child = Command::new(bin)
            .args(["--acp", "--acp-state-dir"])
            .arg(state)
            .env_remove("TANDRIO_API_KEY")
            .env_remove("TANDRIO_BASE_URL")
            .env_remove("TANDRIO_MODEL")
            .env_remove("TANDRIO_CONTEXT_WINDOW")
            .env_remove("TANDRIO_MAX_COMPLETION_TOKENS")
            .env_remove("TANDRIO_AUTO_COMPACT_THRESHOLD")
            .env_remove("TANDRIO_HOME")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let (tx, incoming) = tokio::sync::mpsc::unbounded_channel();
        let stdout_task = tokio::task::spawn_blocking(move || {
            let mut lines = Vec::new();
            let mut reader = std::io::BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match std::io::BufRead::read_line(&mut reader, &mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        let trimmed = line.trim_end_matches(['\n', '\r']).to_string();
                        if trimmed.is_empty() {
                            continue;
                        }
                        lines.push(trimmed.clone());
                        match serde_json::from_str::<Value>(&trimmed) {
                            Ok(value) => {
                                if tx.send(value).is_err() {
                                    break;
                                }
                            }
                            Err(_) => {
                                let _ = tx.send(json!({"error": {"code": -32700, "message": "stdout was not JSON"}}));
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            lines
        });
        let stderr_task = tokio::task::spawn_blocking(move || {
            let mut buffer = String::new();
            let mut reader = stderr;
            let _ = reader.read_to_string(&mut buffer);
            buffer
        });
        Self {
            child: Some(child),
            stdin: Some(stdin),
            incoming,
            stdout_task: Some(stdout_task),
            stderr_task: Some(stderr_task),
            buffer: VecDeque::new(),
            seen: Vec::new(),
            next_id: 1,
            editor: None,
            editor_reads: 0,
            editor_writes: 0,
            docker_terminal: None,
        }
    }

    fn write_value(&mut self, value: &Value) {
        let mut stdin = self.stdin.as_mut().unwrap();
        serde_json::to_writer(&mut stdin, value).unwrap();
        stdin.write_all(b"\n").unwrap();
        stdin.flush().unwrap();
    }

    fn begin_call(&mut self, method: &str, params: Value) -> String {
        let id = self.next_id.to_string();
        self.next_id += 1;
        self.write_value(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        id
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.write_value(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }));
    }

    fn retryable(method: &str, reply: &Value) -> bool {
        // The client can read session/new before the writer records its flush.
        // Only retry the explicit receipt race, never a shutdown failure.
        let error = &reply["error"];
        matches!(
            (method, error["code"].as_i64(), error["message"].as_str()),
            (
                "session/close",
                Some(-32603),
                Some("response write unconfirmed; retry close")
            ) | (
                "session/prompt",
                Some(-32600),
                Some(
                    "session already has an active prompt"
                        | "session lifecycle operation in progress"
                )
            )
        )
    }

    async fn call(&mut self, method: &str, params: Value) -> Value {
        let mut attempts = 0usize;
        loop {
            let id = self.begin_call(method, params.clone());
            let reply = self.wait_id(&id, Duration::from_secs(20)).await;
            if !Self::retryable(method, &reply) || attempts >= 20 {
                return reply;
            }
            attempts += 1;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn wait_id(&mut self, id: &str, budget: Duration) -> Value {
        let deadline = tokio::time::Instant::now() + budget;
        loop {
            if let Some(found) = self.take_id(id) {
                return found;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                panic!("timed out waiting for {id}; seen={}", self.seen.len());
            }
            match tokio::time::timeout(remaining, self.incoming.recv()).await {
                Ok(Some(frame)) => self.push(frame),
                Ok(None) => {
                    return json!({"error": {"code": -32603, "message": "stdout closed"}});
                }
                Err(_) => panic!("timed out waiting for {id}; seen={}", self.seen.len()),
            }
        }
    }

    fn push(&mut self, frame: Value) {
        if frame.get("method").is_some() && frame.get("id").is_some() {
            self.reply_client(&frame);
        }
        self.seen.push(frame.clone());
        self.buffer.push_back(frame);
    }

    fn reply_client(&mut self, frame: &Value) {
        let Some(id) = frame.get("id") else {
            return;
        };
        let method = frame["method"].as_str().unwrap_or("");
        if method.starts_with("terminal/") {
            if let Some(terminal) = self.docker_terminal.as_mut() {
                let result = terminal.respond(method, &frame["params"]);
                self.write_value(&json!({"jsonrpc":"2.0", "id":id, "result":result}));
                return;
            }
        }
        let result = match method {
            "session/request_permission" => {
                json!({"outcome": {"outcome": "selected", "optionId": "allow-once"}})
            }
            "elicitation/create" => json!({"action": "decline"}),
            "fs/read_text_file" => {
                self.editor_reads += 1;
                json!({"content":self.editor.as_ref().expect("editor fixture is configured")})
            }
            "fs/write_text_file" => {
                self.editor_writes += 1;
                self.editor = Some(frame["params"]["content"].as_str().unwrap().to_string());
                json!({})
            }
            _ => json!({}),
        };
        self.write_value(&json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }

    fn take_id(&mut self, id: &str) -> Option<Value> {
        let index = self.buffer.iter().position(|frame| {
            frame.get("method").is_none() && frame.get("id").is_some_and(|found| found == id)
        })?;
        self.buffer.remove(index)
    }

    async fn close(mut self) -> (Vec<String>, String, std::process::ExitStatus) {
        drop(self.stdin.take());
        self.wait_for_exit(Duration::from_secs(20)).await
    }

    async fn wait_for_exit(
        mut self,
        budget: Duration,
    ) -> (Vec<String>, String, std::process::ExitStatus) {
        // Keep the child in the guard across cancellation and timeout.
        let child = self.child.as_mut().unwrap();
        let status = tokio::time::timeout(budget, async {
            loop {
                if let Some(status) = child.try_wait().unwrap() {
                    return status;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("agent did not exit before the deadline");
        self.child.take();
        let stdout = self.stdout_task.take().unwrap().await.unwrap();
        let stderr = self.stderr_task.take().unwrap().await.unwrap();
        (stdout, stderr, status)
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

enum Script {
    Tool,
    Raw(String),
    Text(String),
    RetainBackground,
    Hang,
    ProviderError {
        stream: bool,
        retry: bool,
    },
    EncodedProviderError {
        json_escape: bool,
    },
    BoundaryProviderError {
        key: String,
        nested: bool,
        unicode: bool,
    },
    NumericProviderError {
        key: String,
    },
}

struct Mock {
    url: String,
    chat: AtomicUsize,
    models: AtomicUsize,
    saw_remote_marker: AtomicBool,
    saw_remote_agents: AtomicBool,
    saw_remote_skill: AtomicBool,
    saw_remote_agents_order: AtomicBool,
    saw_remote_command_output: AtomicBool,
    saw_host_decoy: AtomicBool,
    scripts: Mutex<VecDeque<Script>>,
}

impl Mock {
    async fn spawn() -> Arc<Self> {
        Self::spawn_with([
            Script::Tool,
            Script::Text("listed".into()),
            Script::Hang,
            Script::Text("resumed".into()),
        ])
        .await
    }

    async fn spawn_with(scripts: impl IntoIterator<Item = Script>) -> Arc<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mock = Arc::new(Self {
            url: format!("http://127.0.0.1:{port}/v1"),
            chat: AtomicUsize::new(0),
            models: AtomicUsize::new(0),
            saw_remote_marker: AtomicBool::new(false),
            saw_remote_agents: AtomicBool::new(false),
            saw_remote_skill: AtomicBool::new(false),
            saw_remote_agents_order: AtomicBool::new(false),
            saw_remote_command_output: AtomicBool::new(false),
            saw_host_decoy: AtomicBool::new(false),
            scripts: Mutex::new(scripts.into_iter().collect()),
        });
        let serve = Arc::clone(&mock);
        tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                let mock = Arc::clone(&serve);
                tokio::spawn(async move {
                    let _ = handle_http(socket, mock).await;
                });
            }
        });
        mock
    }

    fn requests(&self) -> usize {
        self.chat.load(Ordering::SeqCst) + self.models.load(Ordering::SeqCst)
    }

    async fn wait_until(&self, chat_requests: usize, budget: Duration) {
        let deadline = tokio::time::Instant::now() + budget;
        while self.chat.load(Ordering::SeqCst) < chat_requests {
            if tokio::time::Instant::now() >= deadline {
                panic!(
                    "model requests stayed at {}",
                    self.chat.load(Ordering::SeqCst)
                );
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

async fn handle_http(socket: tokio::net::TcpStream, mock: Arc<Mock>) -> std::io::Result<()> {
    let mut socket = tokio::io::BufReader::new(socket);
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        let read = tokio::io::AsyncBufReadExt::read_line(&mut socket, &mut line).await?;
        if read == 0 {
            return Ok(());
        }
        if line == "\r\n" || line == "\n" {
            break;
        }
        headers.push(line);
    }
    let request = headers.first().cloned().unwrap_or_default();
    let length = headers
        .iter()
        .find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .and_then(|value| value.trim().parse::<usize>().ok())
        })
        .unwrap_or(0);
    let mut is_auto_title = false;
    let mut background_id = None;
    if length > 0 {
        let mut body = vec![0; length];
        tokio::io::AsyncReadExt::read_exact(&mut socket, &mut body).await?;
        if body
            .windows(b"remote-marker.txt".len())
            .any(|part| part == b"remote-marker.txt")
        {
            mock.saw_remote_marker.store(true, Ordering::SeqCst);
        }
        if body
            .windows(b"REMOTE_AGENTS_SENTINEL".len())
            .any(|part| part == b"REMOTE_AGENTS_SENTINEL")
        {
            mock.saw_remote_agents.store(true, Ordering::SeqCst);
        }
        if body
            .windows(b"remote-demo-skill".len())
            .any(|part| part == b"remote-demo-skill")
        {
            mock.saw_remote_skill.store(true, Ordering::SeqCst);
        }
        let position = |needle: &[u8]| body.windows(needle.len()).position(|part| part == needle);
        if matches!((position(b"REMOTE_AGENTS_SENTINEL"), position(b"REMOTE_MIDDLE_RULES"), position(b"REMOTE_LEAF_RULES")),
            (Some(root), Some(middle), Some(leaf)) if root < middle && middle < leaf)
        {
            mock.saw_remote_agents_order.store(true, Ordering::SeqCst);
        }
        if let Ok(value) = serde_json::from_slice::<Value>(&body) {
            if let Some(messages) = value.get("messages").and_then(Value::as_array) {
                background_id = messages
                    .iter()
                    .rev()
                    .find(|message| message["role"] == "tool")
                    .and_then(|message| message["content"].as_str())
                    .and_then(|text| {
                        text.lines()
                            .rev()
                            .find_map(|line| line.strip_prefix("task_id: "))
                    })
                    .map(str::to_owned);
                if messages.iter().any(|message| {
                    message.get("role").and_then(Value::as_str) == Some("system")
                        && message
                            .get("content")
                            .and_then(Value::as_str)
                            .is_some_and(|text| {
                                text.contains("Generate a concise title that captures")
                            })
                }) {
                    is_auto_title = true;
                }
                if messages.iter().any(|message| {
                    message.get("role").and_then(Value::as_str) == Some("tool")
                        && message
                            .get("content")
                            .and_then(Value::as_str)
                            .is_some_and(|text| text.contains("ACTUAL_REMOTE_STDOUT"))
                }) {
                    mock.saw_remote_command_output.store(true, Ordering::SeqCst);
                }
            }
        }
        if body
            .windows(b"HOST_ONLY_DECOY".len())
            .any(|part| part == b"HOST_ONLY_DECOY")
        {
            mock.saw_host_decoy.store(true, Ordering::SeqCst);
        }
    }
    if request.contains("/models") {
        mock.models.fetch_add(1, Ordering::SeqCst);
        return write_bytes(&mut socket, &json_response(br#"{"data":[]}"#)).await;
    }
    if !request.contains("/chat/completions") {
        return write_bytes(&mut socket, &json_response(br#"{"error":"not found"}"#)).await;
    }
    if is_auto_title {
        let title_chunk = json!({
            "choices": [{
                "index": 0,
                "delta": {"content": r#"{"title":"Test session"}"#},
                "finish_reason": Value::Null
            }]
        })
        .to_string();
        let body = sse(&[
            &title_chunk,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
        ]);
        return write_bytes(&mut socket, &sse_response(&body)).await;
    }
    mock.chat.fetch_add(1, Ordering::SeqCst);
    let script = mock.scripts.lock().unwrap().pop_front();
    match script {
        Some(Script::NumericProviderError { key }) => {
            let auth = headers
                .iter()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("authorization")
                        .then(|| value.trim())
                })
                .expect("actual authorization");
            assert_eq!(auth, format!("Bearer {key}"));
            let received = auth.strip_prefix("Bearer ").unwrap();
            let body = format!(r#"{{"error":{{"message":"rejected","credential":{received}}}}}"#);
            let response = format!("HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            write_bytes(&mut socket, response.as_bytes()).await
        }
        Some(Script::BoundaryProviderError {
            key,
            nested,
            unicode,
        }) => {
            let auth = headers
                .iter()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("authorization")
                        .then(|| value.trim())
                })
                .expect("actual authorization");
            assert_eq!(auth, format!("Bearer {key}"));
            let received = auth.strip_prefix("Bearer ").unwrap();
            let mut body =
                json!({"error": {"message": format!("rejected {received}")}}).to_string();
            if unicode {
                body = body.replace("boundary", r"\u0062oundary");
            }
            if nested {
                body = json!({"error": body}).to_string();
            }
            let response = format!("HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            write_bytes(&mut socket, response.as_bytes()).await
        }
        Some(Script::EncodedProviderError { json_escape }) => {
            let expected = format!("authorization: Bearer {PROVIDER_CANARY_KEY}");
            assert!(headers.iter().any(|line| line.trim() == expected));
            let body = if json_escape {
                let escaped = PROVIDER_CANARY_KEY.replace('7', r"\u0037");
                format!(r#"{{"error":{{"message":"rejected {escaped}"}}}}"#)
            } else {
                let target = request.split_whitespace().nth(1).expect("request target");
                let encoded = target
                    .split("credential=")
                    .nth(1)
                    .unwrap()
                    .split('&')
                    .next()
                    .unwrap();
                assert_eq!(encoded, "private%7E*token%2Bvalue");
                assert_eq!(
                    url::form_urlencoded::parse(format!("credential={encoded}").as_bytes())
                        .next()
                        .unwrap()
                        .1,
                    "private~*token+value"
                );
                json!({"error": {"message": format!("rejected {encoded}")}}).to_string()
            };
            let response = format!("HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            write_bytes(&mut socket, response.as_bytes()).await
        }
        Some(Script::ProviderError { stream, retry }) => {
            let credential = |name: &str| {
                headers
                    .iter()
                    .find_map(|line| {
                        let (key, value) = line.split_once(':')?;
                        key.eq_ignore_ascii_case(name)
                            .then(|| value.trim().to_string())
                    })
                    .unwrap_or_default()
            };
            let auth = credential("authorization");
            let private = credential("x-fixture-private");
            assert_eq!(
                auth,
                format!("Bearer {PROVIDER_CANARY_KEY}"),
                "fixture must echo the actual request key"
            );
            assert_eq!(private, "fixture-header-private-731");
            assert!(request.contains("credential=fixture-query-private-728"));
            let error = json!({"error": {
                "code": if retry { "server_error" } else { "authentication_error" },
                "message": format!("rejected {auth} {private} {request}")
            }});
            if stream {
                write_bytes(&mut socket, &sse_response(&sse(&[&error.to_string()]))).await
            } else {
                let body = error.to_string();
                let response = format!("HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                write_bytes(&mut socket, response.as_bytes()).await
            }
        }
        Some(Script::Hang) => {
            let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut [0; 16]).await;
            Ok(())
        }
        Some(Script::Tool) => {
            let body = sse(&[
                r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_list","type":"function","function":{"name":"list_dir","arguments":"{\"file_path\":\".\"}"}}]},"finish_reason":"tool_calls"}]}"#,
            ]);
            write_bytes(&mut socket, &sse_response(&body)).await
        }
        Some(Script::Raw(chunk)) => {
            let body = sse(&[&chunk]);
            write_bytes(&mut socket, &sse_response(&body)).await
        }
        Some(Script::Text(text)) => write_text(&mut socket, &text).await,
        Some(Script::RetainBackground) => {
            let id = background_id.expect("background bash receipt must include a task_id");
            let reply = json!({"answer":"background started","retain_task_ids":[id]});
            write_text(&mut socket, &reply.to_string()).await
        }
        None => write_text(&mut socket, "ok").await,
    }
}

async fn write_text<W: tokio::io::AsyncWrite + Unpin>(
    socket: &mut W,
    text: &str,
) -> std::io::Result<()> {
    let first = json!({
        "choices": [{"index": 0, "delta": {"content": text}, "finish_reason": null}]
    })
    .to_string();
    let body = sse(&[
        &first,
        r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
    ]);
    write_bytes(socket, &sse_response(&body)).await
}

fn sse(chunks: &[&str]) -> String {
    let mut body = String::new();
    for chunk in chunks {
        body.push_str("data: ");
        body.push_str(chunk);
        body.push_str("\n\n");
    }
    body.push_str("data: [DONE]\n\n");
    body
}

fn sse_response(body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

fn json_response(body: &[u8]) -> Vec<u8> {
    let mut out = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    out.extend_from_slice(body);
    out
}

async fn write_bytes<W: tokio::io::AsyncWrite + Unpin>(
    socket: &mut W,
    bytes: &[u8],
) -> std::io::Result<()> {
    tokio::io::AsyncWriteExt::write_all(socket, bytes).await?;
    tokio::io::AsyncWriteExt::shutdown(socket).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn configured_writable_root_is_writable_and_outside_root_is_rejected() {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_tandrio"));
    let state = tempfile::tempdir().unwrap();
    let cwd = state.path().join("session");
    let from_file = state.path().join("from-file");
    let from_profile = state.path().join("from-profile");
    let outside = state.path().join("outside");
    for dir in [&cwd, &from_file, &from_profile, &outside] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let mock = Mock::spawn_with([
        write_script(&from_file.join("ok.txt"), "alpha"),
        Script::Text("wrote-file".into()),
        write_script(&from_profile.join("ok.txt"), "beta"),
        Script::Text("wrote-profile".into()),
        write_script(&outside.join("no.txt"), "nope"),
        Script::Text("rejected".into()),
    ])
    .await;
    write_rooted_config(
        state.path(),
        &mock.url,
        "nb-acp-secret-canary",
        &from_file,
        &from_profile,
    );
    let mut agent = Agent::spawn(&bin, state.path());
    let init = agent
        .call(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientInfo": {"name": "acp-stdio-test", "version": "0"},
                "clientCapabilities": {}
            }),
        )
        .await;
    assert!(init.get("result").is_some(), "{init}");
    let auth = agent
        .call(
            "authenticate",
            json!({"methodId": "configured_credentials"}),
        )
        .await;
    assert!(auth.get("result").is_some(), "{auth}");
    let session = open_session(&mut agent, &cwd).await;
    let roots = manifest_roots(state.path(), &session);
    assert_eq!(roots, vec![cwd.canonicalize().unwrap()]);

    for (path, text) in [
        (from_file.join("ok.txt"), "alpha"),
        (from_profile.join("ok.txt"), "beta"),
    ] {
        let response = agent
            .call(
                "session/prompt",
                json!({
                    "sessionId": session,
                    "prompt": [{"type": "text", "text": format!("write {}", path.display())}]
                }),
            )
            .await;
        assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap_or_else(|error| {
                let history = manifest_path(state.path(), &session)
                    .with_file_name(format!("{session}.jsonl"));
                let results = std::fs::read_to_string(history).unwrap_or_default();
                let tool_results = results
                    .lines()
                    .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                    .filter(|row| row["type"] == "tool_result")
                    .collect::<Vec<_>>();
                panic!(
                    "{}: {error}; persisted tool results: {tool_results:?}",
                    path.display()
                );
            }),
            text
        );
    }
    let rejected = agent
        .call(
            "session/prompt",
            json!({
                "sessionId": session,
                "prompt": [{"type": "text", "text": "write outside"}]
            }),
        )
        .await;
    assert_eq!(rejected["result"]["stopReason"], "end_turn", "{rejected}");
    assert!(!outside.join("no.txt").exists());
    let (_stdout, stderr, status) = agent.close().await;
    assert!(status.success(), "{status} {stderr}");
    assert!(!stderr.contains("nb-acp-secret-canary"));
}

fn write_script(path: &Path, content: &str) -> Script {
    file_tool_script(
        "call_w",
        "write_file",
        json!({"file_path": path, "content": content}),
    )
}

fn read_script(path: &Path) -> Script {
    file_tool_script("call_r", "read_file", json!({"file_path": path}))
}

fn file_tool_script(id: &str, name: &str, arguments: Value) -> Script {
    let chunk = json!({
        "choices": [{
            "index": 0,
            "delta": {
                "tool_calls": [{
                    "index": 0,
                    "id": id,
                    "type": "function",
                    "function": {"name": name, "arguments": arguments.to_string()}
                }]
            },
            "finish_reason": "tool_calls"
        }]
    });
    Script::Raw(chunk.to_string())
}

fn write_rooted_config(
    state: &Path,
    base_url: &str,
    api_key: &str,
    from_file: &Path,
    from_profile: &Path,
) {
    let dir = state.join(".tandrio");
    std::fs::create_dir_all(&dir).unwrap();
    let text = format!(
        r#"
api = "chat_completions"
base_url = "{base_url}"
api_key = "{api_key}"
auth = "api_key"
model = "stdio-model"
model_discovery = false
context_window = 64000
max_completion_tokens = 512
include_stream_options = false

[workspace]
writable_roots = ["{file}"]
enforce_boundary = true

[acp]
active_profile = "local"

[[acp.workspace_profiles]]
name = "local"
namespace = "native"
writable_roots = ["{profile}"]
"#,
        file = from_file.display(),
        profile = from_profile.display(),
    );
    std::fs::write(dir.join("config.toml"), text).unwrap();
}

fn manifest_roots(state: &Path, session_id: &str) -> Vec<PathBuf> {
    let value: Value =
        serde_json::from_slice(&std::fs::read(manifest_path(state, session_id)).unwrap()).unwrap();
    value["roots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|root| PathBuf::from(root.as_str().unwrap()))
        .collect()
}

fn manifest_path(state: &Path, session_id: &str) -> PathBuf {
    let wanted = format!("{session_id}.jsonl.manifest.json");
    let mut pending = vec![state.join(".tandrio")];
    while let Some(dir) = pending.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if path.file_name().and_then(|got| got.to_str()) == Some(wanted.as_str()) {
                return path;
            }
        }
    }
    panic!("manifest for {session_id} was not stored");
}

struct ManualClock {
    now: Mutex<std::time::Instant>,
    slept: Mutex<std::time::Duration>,
}

impl ManualClock {
    fn new() -> Self {
        Self {
            now: Mutex::new(std::time::Instant::now()),
            slept: Mutex::new(std::time::Duration::ZERO),
        }
    }
}

#[async_trait::async_trait]
impl tandrio::AcpCleanupClock for ManualClock {
    fn now(&self) -> std::time::Instant {
        *self.now.lock().unwrap()
    }

    async fn sleep(&self, duration: std::time::Duration) {
        *self.slept.lock().unwrap() += duration;
        *self.now.lock().unwrap() += duration;
    }
}

#[tokio::test]
async fn shutdown_waits_cleanup_hard_and_names_unconfirmed_resource() {
    let state = tempfile::tempdir().unwrap();
    let cfg = tandrio::load_acp_config(None, state.path(), None).unwrap();
    assert_eq!(cfg.limits.cleanup_hard, Duration::from_secs(30));
    let clock = ManualClock::new();
    let unconfirmed = tandrio::wait_for_acp_cleanup(cfg.limits.cleanup_hard, &clock, || {
        vec!["stuck-session".into()]
    })
    .await;
    assert_eq!(*clock.slept.lock().unwrap(), Duration::from_secs(30));
    assert_eq!(unconfirmed, vec!["stuck-session".to_string()]);
    let line = tandrio::format_acp_shutdown(unconfirmed.len(), &unconfirmed);
    assert!(line.contains("unconfirmed=stuck-session"), "{line}");
    assert!(line.contains("live_owned_resources=1"), "{line}");
}

#[test]
fn acp_secure_entry_configuration_is_explicit_and_redacted() {
    let state = tempfile::tempdir().unwrap();
    let defaults = tandrio::load_acp_config(None, state.path(), None).unwrap();
    assert!(defaults.secure_entry_url.is_none());
    let configured = tandrio::load_acp_config(
        Some("[acp]\nsecure_entry_url = 'https://auth.example.test/login?state=PRIVATE_CANARY'\n"),
        state.path(),
        None,
    )
    .unwrap();
    assert_eq!(
        configured.secure_entry_url.as_ref().unwrap().as_str(),
        "https://auth.example.test/login?state=PRIVATE_CANARY"
    );
    assert!(!format!("{configured:?}").contains("PRIVATE_CANARY"));
    for invalid in [
        "http://auth.example.test/login",
        "https://user:password@auth.example.test/login",
        "https://[",
    ] {
        let text = format!("[acp]\nsecure_entry_url = '{invalid}'\n");
        let error = tandrio::load_acp_config(Some(&text), state.path(), None).unwrap_err();
        assert!(!error.to_string().contains("password"));
    }
}

/// Production ACP process, configured private workspace service, and real tools.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn configured_remote_workspace_is_used_by_real_acp_tools() {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_tandrio"));
    let service = PathBuf::from(env!("CARGO_BIN_EXE_tandrio-acp-workspace"));
    let state = tempfile::tempdir().unwrap();
    let remote = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(remote.path()).unwrap();
    let forbidden = outside.path().join("must-not-run");
    std::fs::write(root.join("remote-marker.txt"), "remote source").unwrap();
    let written_path = root.join("written.txt");
    std::fs::write(&written_path, "remote original").unwrap();
    let created_path = root.join("created.txt");
    std::fs::write(root.join("AGENTS.md"), "REMOTE_AGENTS_SENTINEL\n").unwrap();
    let skill = root.join(".agents/skills/remote-demo-skill");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: remote-demo-skill\ndescription: Remote workspace skill\n---\nRemote body.\n",
    )
    .unwrap();
    let bash_args =
        serde_json::to_string(&json!({"command":format!("printf bad > {}", forbidden.display())}))
            .unwrap();
    let bash = Script::Raw(json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"remote-bash","type":"function","function":{"name":"bash","arguments":bash_args}}]},"finish_reason":"tool_calls"}]}).to_string());
    let mock = Mock::spawn_with([
        Script::Tool,
        Script::Text("listed".into()),
        read_script(&written_path),
        write_script(&written_path, "remote write"),
        Script::Text("wrote".into()),
        write_script(&created_path, "remote create"),
        Script::Text("created".into()),
        bash,
        Script::Text("done".into()),
    ])
    .await;
    // Size the context for all scripted tool turns without auto-compaction.
    write_config_with_context_window(state.path(), &mock.url, "remote-test-secret", 64_000);
    let args = json!([
        "--namespace",
        "container",
        "--root",
        root,
        "--write-root",
        root
    ]);
    let config_path = state.path().join(".tandrio/config.toml");
    let mut config = std::fs::OpenOptions::new()
        .append(true)
        .open(config_path)
        .unwrap();
    write!(config, "\n[acp]\nactive_profile = 'remote'\n[[acp.workspace_profiles]]\nname = 'remote'\nnamespace = 'container'\nservice = {}\nservice_args = {}\ntrusted_roots = [{}]\nwritable_roots = [{}]\n",
        json!(service), args, json!(root), json!(root)).unwrap();
    drop(config);
    let mut agent = Agent::spawn(&bin, state.path());
    let init = agent
        .call(
            "initialize",
            json!({"protocolVersion":1,
        "clientInfo":{"name":"remote-workspace-test","version":"1"},"clientCapabilities":{}}),
        )
        .await;
    assert!(init.get("result").is_some(), "{init}");
    let auth = agent
        .call("authenticate", json!({"methodId":"configured_credentials"}))
        .await;
    assert!(auth.get("result").is_some(), "{auth}");
    let rejected = agent
        .call(
            "session/new",
            json!({"cwd":outside.path(),"mcpServers":[],
        "_meta":{"workspaceProfile":"local"}}),
        )
        .await;
    assert_eq!(
        rejected["error"]["code"], -32602,
        "untrusted cwd is rejected: {rejected}"
    );
    let session = open_session(&mut agent, &root).await;
    let listed = agent
        .call(
            "session/prompt",
            json!({"sessionId":session,"prompt":[{"type":"text","text":"list remote"}]}),
        )
        .await;
    assert_eq!(listed["result"]["stopReason"], "end_turn", "{listed}");
    assert!(
        mock.saw_remote_marker.load(Ordering::SeqCst),
        "the next actual model request must contain the remote directory listing"
    );
    assert!(
        mock.saw_remote_agents.load(Ordering::SeqCst),
        "the model must receive remote AGENTS content"
    );
    assert!(
        mock.saw_remote_skill.load(Ordering::SeqCst),
        "the model must receive the remote skill catalog"
    );
    let written = agent
        .call(
            "session/prompt",
            json!({"sessionId":session,"prompt":[{"type":"text","text":"write remote"}]}),
        )
        .await;
    assert_eq!(written["result"]["stopReason"], "end_turn", "{written}");
    assert_eq!(
        std::fs::read_to_string(root.join("written.txt")).unwrap(),
        "remote write"
    );
    let created = agent
        .call(
            "session/prompt",
            json!({"sessionId":session,"prompt":[{"type":"text","text":"create remote"}]}),
        )
        .await;
    assert_eq!(created["result"]["stopReason"], "end_turn", "{created}");
    assert_eq!(
        std::fs::read_to_string(root.join("created.txt")).unwrap(),
        "remote create"
    );
    let attempted = agent
        .call(
            "session/prompt",
            json!({"sessionId":session,"prompt":[{"type":"text","text":"run remote command"}]}),
        )
        .await;
    assert_eq!(attempted["result"]["stopReason"], "end_turn", "{attempted}");
    assert!(
        !forbidden.exists(),
        "missing remote terminal must not fall back to a local process"
    );
    let (_stdout, stderr, status) = agent.close().await;
    assert!(status.success(), "{status} {stderr}");
    assert_eq!(shutdown_report(&stderr).live_owned_resources, 0, "{stderr}");
    assert!(!stderr.contains("remote-test-secret"));
}

/// The editor buffer and the trusted remote path verifier share one operation.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remote_editor_write_uses_real_service_with_distinct_read_and_write_roots() {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_tandrio"));
    let service = PathBuf::from(env!("CARGO_BIN_EXE_tandrio-acp-workspace"));
    let state = tempfile::tempdir().unwrap();
    let remote = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(remote.path()).unwrap();
    let writable = root.join("writable");
    std::fs::create_dir(&writable).unwrap();
    let note = writable.join("note.txt");
    let denied = root.join("outside-write-root.txt");
    std::fs::write(&note, "REMOTE_DISK_BEFORE").unwrap();
    std::fs::write(&denied, "REMOTE_OUTSIDE_BEFORE").unwrap();
    let mock = Mock::spawn_with([
        read_script(&note),
        write_script(&note, "REMOTE_EDITOR_AFTER"),
        Script::Text("written".into()),
        write_script(&denied, "MUST_NOT_WRITE"),
        Script::Text("rejected".into()),
    ])
    .await;
    // Leave room for both scripted prompts without a compaction request.
    write_config_with_context_window(state.path(), &mock.url, "remote-editor-secret", 64_000);
    let args = json!([
        "--namespace",
        "container",
        "--root",
        root,
        "--write-root",
        writable
    ]);
    let mut config = std::fs::OpenOptions::new()
        .append(true)
        .open(state.path().join(".tandrio/config.toml"))
        .unwrap();
    write!(config, "\n[acp]\nactive_profile = 'remote'\n[[acp.workspace_profiles]]\nname = 'remote'\nnamespace = 'container'\nservice = {}\nservice_args = {}\ntrusted_roots = [{}]\nwritable_roots = [{}]\n",
        json!(service), args, json!(root), json!(writable)).unwrap();
    drop(config);
    let mut agent = Agent::spawn(&bin, state.path());
    agent.editor = Some("REMOTE_EDITOR_BEFORE".into());
    let init = agent
        .call(
            "initialize",
            json!({"protocolVersion":1,
        "clientInfo":{"name":"remote-editor-test","version":"1"},
        "clientCapabilities":{"fs":{"readTextFile":true,"writeTextFile":true}}}),
        )
        .await;
    assert!(init.get("result").is_some(), "{init}");
    let auth = agent
        .call("authenticate", json!({"methodId":"configured_credentials"}))
        .await;
    assert!(auth.get("result").is_some(), "{auth}");
    let session = open_session(&mut agent, &root).await;
    let written = agent
        .call(
            "session/prompt",
            json!({"sessionId":session,"prompt":[{"type":"text","text":"write editor"}]}),
        )
        .await;
    assert_eq!(written["result"]["stopReason"], "end_turn", "{written}");
    assert_eq!(agent.editor.as_deref(), Some("REMOTE_EDITOR_AFTER"));
    assert!(agent.editor_reads > 0);
    assert_eq!(agent.editor_writes, 1);
    assert_eq!(
        std::fs::read_to_string(&note).unwrap(),
        "REMOTE_DISK_BEFORE",
        "client write changes the buffer only"
    );
    let rejected = agent.call("session/prompt", json!({"sessionId":session,"prompt":[{"type":"text","text":"write outside service root"}]})).await;
    assert_eq!(rejected["result"]["stopReason"], "end_turn", "{rejected}");
    assert_eq!(
        agent.editor_writes, 1,
        "service write boundary rejects before editor callback"
    );
    assert_eq!(
        std::fs::read_to_string(&denied).unwrap(),
        "REMOTE_OUTSIDE_BEFORE"
    );
    let (_stdout, stderr, status) = agent.close().await;
    assert!(status.success(), "{status} {stderr}");
    assert_eq!(shutdown_report(&stderr).live_owned_resources, 0, "{stderr}");
    assert!(!stderr.contains("remote-editor-secret"));
}

/// Explicitly run against the task's isolated Linux container, not a host-path mock.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires an explicitly prepared local Docker runtime container"]
async fn remote_workspace_service_runs_in_isolated_linux_namespace() {
    let docker = std::env::var_os("TANDRIO_ACP_TEST_DOCKER").expect("Docker executable");
    let container = std::env::var("TANDRIO_ACP_TEST_CONTAINER").expect("task-owned container");
    let host_root = tempfile::Builder::new()
        .prefix("acp-docker-proof-")
        .tempdir_in("/private/tmp")
        .unwrap();
    let root = std::fs::canonicalize(host_root.path()).unwrap();
    std::fs::write(root.join("HOST_ONLY_DECOY.txt"), "HOST_ONLY_DECOY").unwrap();
    std::fs::write(root.join("AGENTS.md"), "HOST_ONLY_DECOY\n").unwrap();
    std::fs::create_dir(root.join(".git")).unwrap();
    std::fs::write(root.join(".git/HEAD"), "ref: refs/heads/HOST_ONLY_DECOY\n").unwrap();
    let cwd = root.join("src/project");
    std::fs::create_dir_all(&cwd).unwrap();
    let provision = r#"set -eu
root=$1
mkdir -p "$root/.git" "$root/src/project" "$root/.agents/skills/remote-demo-skill"
printf 'ref: refs/heads/remote\n' > "$root/.git/HEAD"
printf 'linux remote source\n' > "$root/src/project/remote-marker.txt"
printf 'REMOTE_AGENTS_SENTINEL\n' > "$root/AGENTS.md"
printf 'REMOTE_MIDDLE_RULES\n' > "$root/src/AGENTS.md"
printf 'REMOTE_LEAF_RULES\n' > "$root/src/project/AGENTS.md"
printf '%s\n' '---' 'name: remote-demo-skill' 'description: Remote workspace skill' '---' 'Remote body.' > "$root/.agents/skills/remote-demo-skill/SKILL.md"
"#;
    let setup = std::process::Command::new(&docker)
        .args([
            "--context",
            "desktop-linux",
            "exec",
            &container,
            "sh",
            "-c",
            provision,
            "sh",
        ])
        .arg(&root)
        .output()
        .expect("provision isolated Linux workspace");
    assert!(
        setup.status.success(),
        "container workspace provisioning failed"
    );

    let state = tempfile::tempdir().unwrap();
    let mock = Mock::spawn_with([
        Script::Tool,
        Script::Text("listed".into()),
        write_script(&root.join("written.txt"), "linux remote write"),
        Script::Text("wrote".into()),
    ])
    .await;
    write_config(state.path(), &mock.url, "docker-remote-test-secret");
    let args = json!([
        "--context",
        "desktop-linux",
        "exec",
        "-i",
        container,
        "/opt/acp-bins/tandrio-acp-workspace",
        "--namespace",
        "linux-container",
        "--root",
        root,
        "--write-root",
        root
    ]);
    let mut config = std::fs::OpenOptions::new()
        .append(true)
        .open(state.path().join(".tandrio/config.toml"))
        .unwrap();
    write!(config, "\n[acp]\nactive_profile = 'remote'\n[[acp.workspace_profiles]]\nname = 'remote'\nnamespace = 'linux-container'\nservice = {}\nservice_args = {}\ntrusted_roots = [{}]\nwritable_roots = [{}]\n",
        json!(PathBuf::from(&docker)), args, json!(root), json!(root)).unwrap();
    drop(config);

    let mut agent = Agent::spawn(&PathBuf::from(env!("CARGO_BIN_EXE_tandrio")), state.path());
    let init = agent
        .call(
            "initialize",
            json!({"protocolVersion":1,
        "clientInfo":{"name":"docker-workspace-test","version":"1"},"clientCapabilities":{}}),
        )
        .await;
    assert!(init.get("result").is_some(), "{init}");
    let auth = agent
        .call("authenticate", json!({"methodId":"configured_credentials"}))
        .await;
    assert!(auth.get("result").is_some(), "{auth}");
    let outside = root.parent().unwrap().join("acp-untrusted-outside");
    let rejected = agent
        .call(
            "session/new",
            json!({"cwd":outside,"mcpServers":[],
        "_meta":{"workspaceProfile":"local"}}),
        )
        .await;
    assert_eq!(rejected["error"]["code"], -32602, "{rejected}");
    let opened = agent
        .call(
            "session/new",
            json!({"cwd":cwd,"additionalDirectories":[root],"mcpServers":[]}),
        )
        .await;
    let session = opened["result"]["sessionId"]
        .as_str()
        .expect("remote session opened")
        .to_string();
    let listed = agent
        .call(
            "session/prompt",
            json!({"sessionId":session,
        "prompt":[{"type":"text","text":"list isolated workspace"}]}),
        )
        .await;
    assert_eq!(listed["result"]["stopReason"], "end_turn", "{listed}");
    assert!(
        mock.saw_remote_marker.load(Ordering::SeqCst),
        "remote listing reached the model"
    );
    assert!(
        mock.saw_remote_agents.load(Ordering::SeqCst),
        "remote AGENTS reached the model"
    );
    assert!(
        mock.saw_remote_agents_order.load(Ordering::SeqCst),
        "remote instructions reached the model from root to leaf"
    );
    assert!(
        mock.saw_remote_skill.load(Ordering::SeqCst),
        "remote ancestor skill reached the model"
    );
    assert!(
        !mock.saw_host_decoy.load(Ordering::SeqCst),
        "host decoy must not reach the model"
    );
    let written = agent
        .call(
            "session/prompt",
            json!({"sessionId":session,
        "prompt":[{"type":"text","text":"write isolated workspace"}]}),
        )
        .await;
    assert_eq!(written["result"]["stopReason"], "end_turn", "{written}");
    let remote_file = std::process::Command::new(&docker)
        .args(["--context", "desktop-linux", "exec", &container, "cat"])
        .arg(root.join("written.txt"))
        .output()
        .expect("read isolated file");
    assert!(
        remote_file.status.success(),
        "remote write was not available in container"
    );
    assert_eq!(remote_file.stdout, b"linux remote write");
    assert!(
        !root.join("written.txt").exists(),
        "host same-path decoy remains unchanged"
    );
    let (_stdout, stderr, status) = agent.close().await;
    assert!(status.success(), "{status} {stderr}");
    assert_eq!(shutdown_report(&stderr).live_owned_resources, 0, "{stderr}");
    assert!(!stderr.contains("docker-remote-test-secret"));
}

/// A remote workspace with a configured helper must execute without v1 terminal callbacks.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remote_helper_executes_without_client_terminal_and_keeps_shell_state() {
    let state = tempfile::tempdir().unwrap();
    let remote = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(remote.path()).unwrap();
    let helper_root = state.path().join("helper-private");
    let bash_script = |id: &str, command: &str| {
        let arguments = serde_json::to_string(&json!({"command":command})).unwrap();
        Script::Raw(
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{
            "index":0,"id":id,"type":"function","function":{"name":"bash","arguments":arguments}
        }]},"finish_reason":"tool_calls"}]})
            .to_string(),
        )
    };
    let mock = Mock::spawn_with([
        bash_script("remote-first", "printf REMOTE_PROCESS > command.txt; mkdir next; cd next; export ACP_STATE=REMOTE_STATE_VALUE; printf ACTUAL_REMOTE_STDOUT"),
        Script::Text("first completed".into()),
        bash_script("remote-second", "printf '%s' \"$ACP_STATE\" > state-proof.txt"),
        Script::Text("second completed".into()),
    ]).await;
    write_config_with_context_window(state.path(), &mock.url, "helper-test-secret", 64_000);
    let args = json!([
        "--namespace",
        "helper-remote",
        "--root",
        root,
        "--write-root",
        root
    ]);
    let mut config = std::fs::OpenOptions::new()
        .append(true)
        .open(state.path().join(".tandrio/config.toml"))
        .unwrap();
    write!(config, "\n[acp]\nactive_profile = 'remote'\n[[acp.workspace_profiles]]\nname = 'remote'\nnamespace = 'helper-remote'\nservice = {}\nservice_args = {}\ntrusted_roots = [{}]\nwritable_roots = [{}]\n[acp.helper]\nprogram = {}\nshared_root = {}\n",
        json!(PathBuf::from(env!("CARGO_BIN_EXE_tandrio-acp-workspace"))), args,
        json!(root), json!(root), json!(PathBuf::from(env!("CARGO_BIN_EXE_tandrio-acp-helper"))),
        json!(helper_root)).unwrap();
    drop(config);
    let mut agent = Agent::spawn(&PathBuf::from(env!("CARGO_BIN_EXE_tandrio")), state.path());
    let init = agent
        .call(
            "initialize",
            json!({"protocolVersion":1,
        "clientInfo":{"name":"remote-helper-test","version":"1"},"clientCapabilities":{}}),
        )
        .await;
    assert!(init.get("result").is_some(), "{init}");
    let auth = agent
        .call("authenticate", json!({"methodId":"configured_credentials"}))
        .await;
    assert!(auth.get("result").is_some(), "{auth}");
    let session = open_session(&mut agent, &root).await;
    for prompt in ["run first command", "run next command"] {
        let reply = agent
            .call(
                "session/prompt",
                json!({"sessionId":session,
            "prompt":[{"type":"text","text":prompt}]}),
            )
            .await;
        assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
    }
    let first = std::fs::read_to_string(root.join("command.txt")).ok();
    let second = std::fs::read_to_string(root.join("next/state-proof.txt")).ok();
    let (_stdout, stderr, status) = agent.close().await;
    assert!(status.success(), "{status} {stderr}");
    assert!(!stderr.contains("helper-test-secret"));
    assert_eq!(
        first.as_deref(),
        Some("REMOTE_PROCESS"),
        "helper must start the command"
    );
    assert_eq!(
        second.as_deref(),
        Some("REMOTE_STATE_VALUE"),
        "cwd and exports must survive a foreground command"
    );
    assert!(
        mock.saw_remote_command_output.load(Ordering::SeqCst),
        "actual tool output must reach the next model request"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remote_helper_background_process_is_reaped_on_session_close() {
    let state = tempfile::tempdir().unwrap();
    let remote = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(remote.path()).unwrap();
    let helper_root = state.path().join("helper-private");
    let arguments = serde_json::to_string(&json!({"command":"printf '%s' $$ > running.pid; while :; do sleep 1; done", "block_until_ms":0})).unwrap();
    let bash = Script::Raw(json!({"choices":[{"index":0,"delta":{"tool_calls":[{
        "index":0,"id":"remote-background","type":"function","function":{"name":"bash","arguments":arguments}
    }]},"finish_reason":"tool_calls"}]}).to_string());
    let mock = Mock::spawn_with([bash, Script::RetainBackground]).await;
    write_config(state.path(), &mock.url, "helper-test-secret");
    let args = json!([
        "--namespace",
        "helper-remote",
        "--root",
        root,
        "--write-root",
        root
    ]);
    let mut config = std::fs::OpenOptions::new()
        .append(true)
        .open(state.path().join(".tandrio/config.toml"))
        .unwrap();
    write!(config, "\n[acp]\nactive_profile = 'remote'\n[[acp.workspace_profiles]]\nname = 'remote'\nnamespace = 'helper-remote'\nservice = {}\nservice_args = {}\ntrusted_roots = [{}]\nwritable_roots = [{}]\n[acp.helper]\nprogram = {}\nshared_root = {}\n",
        json!(PathBuf::from(env!("CARGO_BIN_EXE_tandrio-acp-workspace"))), args,
        json!(root), json!(root), json!(PathBuf::from(env!("CARGO_BIN_EXE_tandrio-acp-helper"))),
        json!(helper_root)).unwrap();
    drop(config);
    let mut agent = Agent::spawn(&PathBuf::from(env!("CARGO_BIN_EXE_tandrio")), state.path());
    let init = agent
        .call(
            "initialize",
            json!({"protocolVersion":1,
        "clientInfo":{"name":"remote-background-test","version":"1"},"clientCapabilities":{}}),
        )
        .await;
    assert!(init.get("result").is_some(), "{init}");
    assert!(agent
        .call("authenticate", json!({"methodId":"configured_credentials"}))
        .await
        .get("result")
        .is_some());
    let session = open_session(&mut agent, &root).await;
    let prompt = agent
        .call(
            "session/prompt",
            json!({"sessionId":session,
        "prompt":[{"type":"text","text":"run background command"}]}),
        )
        .await;
    assert_eq!(prompt["result"]["stopReason"], "end_turn", "{prompt}");
    let pid = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(pid) = std::fs::read_to_string(root.join("running.pid")) {
                break pid.parse::<i32>().unwrap();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("real remote background command started");
    assert!(pid > 1);
    assert_eq!(
        unsafe { libc::kill(pid, 0) },
        0,
        "background process is actually alive"
    );
    let close = agent
        .call("session/close", json!({"sessionId":session}))
        .await;
    assert!(close.get("result").is_some(), "{close}");
    assert_eq!(
        unsafe { libc::kill(pid, 0) },
        -1,
        "close must reap the actual shell process"
    );
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
    let remaining = std::fs::read_dir(helper_root.join("jobs")).unwrap().count();
    assert_eq!(remaining, 0, "private helper job must be removed");
    let listed = agent.call("session/list", json!({})).await;
    assert!(
        listed.get("result").is_some(),
        "same connection must remain usable: {listed}"
    );
    let (_stdout, stderr, status) = agent.close().await;
    assert!(status.success(), "{status} {stderr}");
    assert_eq!(shutdown_report(&stderr).live_owned_resources, 0, "{stderr}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remote_helper_v2_streams_terminal_and_completes() {
    use base64::Engine;
    let state = tempfile::tempdir().unwrap();
    let remote = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(remote.path()).unwrap();
    let helper_root = state.path().join("helper-private");
    let arguments = serde_json::to_string(&json!({"command":"printf V2_PROCESS > v2.txt; printf 'A\\344'; sleep 0.2; printf '\\275\\240B\\377'"})).unwrap();
    let bash = Script::Raw(json!({"choices":[{"index":0,"delta":{"tool_calls":[{
        "index":0,"id":"remote-v2","type":"function","function":{"name":"bash","arguments":arguments}
    }]},"finish_reason":"tool_calls"}]}).to_string());
    let mock = Mock::spawn_with([bash, Script::Text("v2 completed".into())]).await;
    write_config(state.path(), &mock.url, "helper-test-secret");
    let args = json!([
        "--namespace",
        "helper-remote",
        "--root",
        root,
        "--write-root",
        root
    ]);
    let mut config = std::fs::OpenOptions::new()
        .append(true)
        .open(state.path().join(".tandrio/config.toml"))
        .unwrap();
    write!(config, "\n[acp]\nactive_profile = 'remote'\n[[acp.workspace_profiles]]\nname = 'remote'\nnamespace = 'helper-remote'\nservice = {}\nservice_args = {}\ntrusted_roots = [{}]\nwritable_roots = [{}]\n[acp.helper]\nprogram = {}\nshared_root = {}\n",
        json!(PathBuf::from(env!("CARGO_BIN_EXE_tandrio-acp-workspace"))), args,
        json!(root), json!(root), json!(PathBuf::from(env!("CARGO_BIN_EXE_tandrio-acp-helper"))),
        json!(helper_root)).unwrap();
    drop(config);
    let mut agent = Agent::spawn(&PathBuf::from(env!("CARGO_BIN_EXE_tandrio")), state.path());
    let init = agent
        .call(
            "initialize",
            json!({"protocolVersion":2,
        "info":{"name":"remote-v2-test","version":"1"},"capabilities":{}}),
        )
        .await;
    assert!(init.get("result").is_some(), "{init}");
    assert!(agent
        .call("auth/login", json!({"methodId":"configured_credentials"}))
        .await
        .get("result")
        .is_some());
    let session = open_session(&mut agent, &root).await;
    let prompt = agent
        .call(
            "session/prompt",
            json!({"sessionId":session,
        "prompt":[{"type":"text","text":"run remote v2"}]}),
        )
        .await;
    assert!(prompt.get("result").is_some(), "{prompt}");
    tokio::time::timeout(Duration::from_secs(20), async {
        while !agent.seen.iter().any(|frame| {
            frame["params"]["update"]["sessionUpdate"] == "state_update"
                && frame["params"]["update"]["state"] == "idle"
                && frame["params"]["update"].get("stopReason").is_some()
        }) {
            let frame = agent
                .incoming
                .recv()
                .await
                .expect("agent closed before v2 idle");
            agent.push(frame);
        }
    })
    .await
    .expect("v2 command never completed");
    assert_eq!(
        std::fs::read_to_string(root.join("v2.txt")).unwrap(),
        "V2_PROCESS"
    );
    let mut bytes = Vec::new();
    for frame in &agent.seen {
        let update = &frame["params"]["update"];
        if update["sessionUpdate"] == "terminal_output_chunk" {
            bytes.extend(
                base64::engine::general_purpose::STANDARD
                    .decode(update["data"].as_str().unwrap())
                    .unwrap(),
            );
        }
    }
    assert_eq!(
        bytes, b"A\xe4\xbd\xa0B\xff",
        "v2 terminal chunks must preserve raw bytes across split UTF-8"
    );
    let snapshot = agent
        .seen
        .iter()
        .rev()
        .find_map(|frame| {
            let update = &frame["params"]["update"];
            (update["sessionUpdate"] == "terminal_update")
                .then(|| update["output"]["data"].as_str())
                .flatten()
        })
        .expect("terminal snapshot");
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(snapshot)
            .unwrap(),
        bytes
    );
    let before = agent.seen.len();
    let resumed = agent
        .call(
            "session/resume",
            json!({"sessionId":session,"cwd":root,
        "mcpServers":[],"replayFrom":{"type":"start"}}),
        )
        .await;
    assert!(resumed.get("result").is_some(), "{resumed}");
    let replayed: Vec<u8> = agent.seen[before..]
        .iter()
        .filter_map(|frame| {
            let update = &frame["params"]["update"];
            (update["sessionUpdate"] == "terminal_output_chunk")
                .then(|| update["data"].as_str().unwrap())
        })
        .flat_map(|data| {
            base64::engine::general_purpose::STANDARD
                .decode(data)
                .unwrap()
        })
        .collect();
    assert_eq!(
        replayed, bytes,
        "v2 replay must preserve the exact original terminal bytes"
    );
    assert!(agent.seen.iter().all(|frame| !frame["method"]
        .as_str()
        .is_some_and(|name| name.starts_with("terminal/"))));
    let (_stdout, stderr, status) = agent.close().await;
    assert!(status.success(), "{status} {stderr}");
    assert_eq!(shutdown_report(&stderr).live_owned_resources, 0, "{stderr}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn native_v2_terminal_stream_preserves_binary_bytes() {
    use base64::Engine;
    let state = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(workspace.path()).unwrap();
    let arguments = serde_json::to_string(
        &json!({"command":"printf 'A\\344'; sleep 0.2; printf '\\275\\240B\\377'"}),
    )
    .unwrap();
    let bash = Script::Raw(json!({"choices":[{"index":0,"delta":{"tool_calls":[{
        "index":0,"id":"native-v2","type":"function","function":{"name":"bash","arguments":arguments}
    }]},"finish_reason":"tool_calls"}]}).to_string());
    let mock = Mock::spawn_with([bash, Script::Text("native completed".into())]).await;
    write_config(state.path(), &mock.url, "native-test-secret");
    let mut agent = Agent::spawn(&PathBuf::from(env!("CARGO_BIN_EXE_tandrio")), state.path());
    let init = agent
        .call(
            "initialize",
            json!({"protocolVersion":2,
        "info":{"name":"native-v2-test","version":"1"},"capabilities":{}}),
        )
        .await;
    assert!(init.get("result").is_some(), "{init}");
    let auth = agent
        .call("auth/login", json!({"methodId":"configured_credentials"}))
        .await;
    assert!(auth.get("result").is_some(), "{auth}");
    let session = open_session(&mut agent, &root).await;
    let prompt = agent
        .call(
            "session/prompt",
            json!({"sessionId":session,
        "prompt":[{"type":"text","text":"run native v2"}]}),
        )
        .await;
    assert!(prompt.get("result").is_some(), "{prompt}");
    tokio::time::timeout(Duration::from_secs(20), async {
        while !agent.seen.iter().any(|frame| {
            frame["params"]["update"]["sessionUpdate"] == "state_update"
                && frame["params"]["update"]["state"] == "idle"
                && frame["params"]["update"].get("stopReason").is_some()
        }) {
            let frame = agent
                .incoming
                .recv()
                .await
                .expect("agent closed before v2 idle");
            agent.push(frame);
        }
    })
    .await
    .expect("native command never completed");
    let bytes: Vec<u8> = agent
        .seen
        .iter()
        .filter_map(|frame| {
            let update = &frame["params"]["update"];
            (update["sessionUpdate"] == "terminal_output_chunk")
                .then(|| update["data"].as_str().unwrap())
        })
        .flat_map(|data| {
            base64::engine::general_purpose::STANDARD
                .decode(data)
                .unwrap()
        })
        .collect();
    assert_eq!(bytes, b"A\xe4\xbd\xa0B\xff");
    let (_stdout, stderr, status) = agent.close().await;
    assert!(status.success(), "{status} {stderr}");
    assert_eq!(shutdown_report(&stderr).live_owned_resources, 0, "{stderr}");
}

/// The ACP process is on the host; workspace and helper run in a separate Linux namespace.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires an explicitly prepared local Docker runtime container"]
async fn remote_helper_runs_and_reaps_commands_in_isolated_linux_namespace() {
    let docker = std::env::var_os("TANDRIO_ACP_TEST_DOCKER").expect("Docker executable");
    let container = std::env::var("TANDRIO_ACP_TEST_CONTAINER").expect("task-owned container");
    let host_root = tempfile::Builder::new()
        .prefix("acp-docker-helper-")
        .tempdir_in("/private/tmp")
        .unwrap();
    let root = std::fs::canonicalize(host_root.path()).unwrap();
    std::fs::write(root.join("host-decoy.txt"), "HOST_DECOY").unwrap();
    let helper_root = "/tmp/acp-docker-helper-private";
    let setup = std::process::Command::new(&docker)
        .args([
            "--context",
            "desktop-linux",
            "exec",
            &container,
            "mkdir",
            "-p",
        ])
        .arg(&root)
        .output()
        .expect("provision Linux workspace");
    assert!(
        setup.status.success(),
        "container workspace provisioning failed"
    );
    let bash_script = |id: &str, command: &str, background: bool| {
        let arguments = if background {
            serde_json::to_string(&json!({"command":command,"block_until_ms":0})).unwrap()
        } else {
            serde_json::to_string(&json!({"command":command})).unwrap()
        };
        Script::Raw(
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{
            "index":0,"id":id,"type":"function","function":{"name":"bash","arguments":arguments}
        }]},"finish_reason":"tool_calls"}]})
            .to_string(),
        )
    };
    let mock = Mock::spawn_with([
        bash_script("docker-first", "printf CONTAINER_ONLY > command.txt; mkdir next; cd next; export ACP_DOCKER_STATE=linux-state; printf ACTUAL_REMOTE_STDOUT", false),
        Script::Text("first done".into()),
        bash_script("docker-second", "printf '%s' \"$ACP_DOCKER_STATE\" > state.txt", false),
        Script::Text("second done".into()),
        bash_script("docker-background", "printf '%s' $$ > running.pid; sleep 300 & printf '%s' $! > child.pid; wait", true),
        Script::RetainBackground,
    ]).await;
    let state = tempfile::tempdir().unwrap();
    write_config(state.path(), &mock.url, "docker-helper-test-secret");
    let service_args = json!([
        "--context",
        "desktop-linux",
        "exec",
        "-i",
        container,
        "/opt/acp-bins/tandrio-acp-workspace",
        "--namespace",
        "linux-helper",
        "--root",
        root,
        "--write-root",
        root
    ]);
    let helper_env = format!("TANDRIO_HELPER_ROOT={helper_root}");
    let helper_args = json!([
        "--context",
        "desktop-linux",
        "exec",
        "-i",
        "--env",
        helper_env,
        container,
        "/opt/acp-bins/tandrio-acp-helper"
    ]);
    let mut config = std::fs::OpenOptions::new()
        .append(true)
        .open(state.path().join(".tandrio/config.toml"))
        .unwrap();
    write!(config, "\n[acp]\nactive_profile = 'remote'\n[[acp.workspace_profiles]]\nname = 'remote'\nnamespace = 'linux-helper'\nservice = {}\nservice_args = {}\ntrusted_roots = [{}]\nwritable_roots = [{}]\n[acp.helper]\nprogram = {}\nargs = {}\n",
        json!(PathBuf::from(&docker)), service_args, json!(root), json!(root),
        json!(PathBuf::from(&docker)), helper_args).unwrap();
    drop(config);
    let mut agent = Agent::spawn(&PathBuf::from(env!("CARGO_BIN_EXE_tandrio")), state.path());
    let init = agent
        .call(
            "initialize",
            json!({"protocolVersion":1,
        "clientInfo":{"name":"docker-helper-test","version":"1"},"clientCapabilities":{}}),
        )
        .await;
    assert!(init.get("result").is_some(), "{init}");
    let auth = agent
        .call("authenticate", json!({"methodId":"configured_credentials"}))
        .await;
    assert!(auth.get("result").is_some(), "{auth}");
    let session = open_session(&mut agent, &root).await;
    for text in ["first command", "second command", "background command"] {
        let prompt = agent
            .call(
                "session/prompt",
                json!({"sessionId":session,
            "prompt":[{"type":"text","text":text}]}),
            )
            .await;
        assert_eq!(prompt["result"]["stopReason"], "end_turn", "{prompt}");
    }
    let read = |path: &Path| {
        std::process::Command::new(&docker)
            .args(["--context", "desktop-linux", "exec", &container, "cat"])
            .arg(path)
            .output()
            .expect("read remote workspace file")
    };
    assert_eq!(read(&root.join("command.txt")).stdout, b"CONTAINER_ONLY");
    assert_eq!(read(&root.join("next/state.txt")).stdout, b"linux-state");
    assert!(
        !root.join("command.txt").exists(),
        "host path must not be used"
    );
    assert!(
        !root.join("next/state.txt").exists(),
        "shell state must stay in Linux"
    );
    assert!(
        mock.saw_remote_command_output.load(Ordering::SeqCst),
        "remote stdout must reach the next model request"
    );
    let pid = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let output = read(&root.join("next/running.pid"));
            if output.status.success() {
                break String::from_utf8(output.stdout)
                    .unwrap()
                    .parse::<u32>()
                    .unwrap();
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("background command started in container");
    let child_pid = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let output = read(&root.join("next/child.pid"));
            if output.status.success() {
                break String::from_utf8(output.stdout)
                    .unwrap()
                    .parse::<u32>()
                    .unwrap();
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("background child started in container");
    assert!(pid > 1 && child_pid > 1 && pid != child_pid);
    let alive = |pid: u32| {
        std::process::Command::new(&docker)
            .args([
                "--context",
                "desktop-linux",
                "exec",
                &container,
                "sh",
                "-c",
                "kill -0 \"$1\"",
                "sh",
                &pid.to_string(),
            ])
            .output()
            .expect("check Linux process")
            .status
            .success()
    };
    assert!(
        alive(pid) && alive(child_pid),
        "shell and child must actually be alive before close"
    );
    let close = agent
        .call("session/close", json!({"sessionId":session}))
        .await;
    assert!(close.get("result").is_some(), "{close}");
    let gone = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if !alive(pid) && !alive(child_pid) {
                break true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or(false);
    assert!(
        gone,
        "session close must leave neither the Linux shell nor its child, including zombies"
    );
    let jobs = std::process::Command::new(&docker)
        .args([
            "--context",
            "desktop-linux",
            "exec",
            &container,
            "sh",
            "-c",
            "test -d \"$1\" && test -z \"$(ls -A \"$1\")\"",
            "sh",
            &format!("{helper_root}/jobs"),
        ])
        .status()
        .expect("inspect helper job directory");
    assert!(jobs.success(), "private helper jobs must be removed");
    let (_stdout, stderr, status) = agent.close().await;
    assert!(status.success(), "{status} {stderr}");
    assert_eq!(shutdown_report(&stderr).live_owned_resources, 0, "{stderr}");
    assert!(!stderr.contains("docker-helper-test-secret"));
}

/// A real v1 client terminal runs the opaque helper job in the helper's Linux namespace.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires an explicitly prepared local Docker runtime container"]
async fn v1_client_terminal_uses_remote_helper_in_isolated_linux_namespace() {
    let docker = std::env::var_os("TANDRIO_ACP_TEST_DOCKER").expect("Docker executable");
    let container = std::env::var("TANDRIO_ACP_TEST_CONTAINER").expect("task-owned container");
    let host_root = tempfile::Builder::new()
        .prefix("acp-docker-v1-terminal-")
        .tempdir_in("/private/tmp")
        .unwrap();
    let root = std::fs::canonicalize(host_root.path()).unwrap();
    std::fs::write(root.join("host-decoy"), b"HOST_ONLY").unwrap();
    let setup = Command::new(&docker)
        .args([
            "--context",
            "desktop-linux",
            "exec",
            &container,
            "mkdir",
            "-p",
        ])
        .arg(&root)
        .output()
        .unwrap();
    assert!(setup.status.success());
    let script = |id: &str, command: &str| {
        let arguments = serde_json::to_string(&json!({"command":command})).unwrap();
        Script::Raw(
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{
            "index":0,"id":id,"type":"function","function":{"name":"bash","arguments":arguments}
        }]},"finish_reason":"tool_calls"}]})
            .to_string(),
        )
    };
    let mock = Mock::spawn_with([
        script("v1-first", "printf V1_CONTAINER > marker.txt; mkdir next; cd next; export V1_STATE=FROM_HELPER; printf ACTUAL_REMOTE_STDOUT"),
        Script::Text("first complete".into()),
        script("v1-second", "printf '%s' \"$V1_STATE\" > state.txt"), Script::Text("second complete".into()),
    ]).await;
    let state = tempfile::tempdir().unwrap();
    write_config(state.path(), &mock.url, "docker-v1-helper-secret");
    let helper_root = "/tmp/acp-docker-v1-private";
    let service_args = json!([
        "--context",
        "desktop-linux",
        "exec",
        "-i",
        container,
        "/opt/acp-bins/tandrio-acp-workspace",
        "--namespace",
        "linux-v1",
        "--root",
        root,
        "--write-root",
        root
    ]);
    let helper_args = json!([
        "--context",
        "desktop-linux",
        "exec",
        "-i",
        "--env",
        format!("TANDRIO_HELPER_ROOT={helper_root}"),
        container,
        "/opt/acp-bins/tandrio-acp-helper"
    ]);
    let mut config = std::fs::OpenOptions::new()
        .append(true)
        .open(state.path().join(".tandrio/config.toml"))
        .unwrap();
    write!(config, "\n[acp]\nactive_profile = 'remote'\n[[acp.workspace_profiles]]\nname = 'remote'\nnamespace = 'linux-v1'\nservice = {}\nservice_args = {}\ntrusted_roots = [{}]\nwritable_roots = [{}]\n[acp.helper]\nprogram = {}\nargs = {}\n",
        json!(PathBuf::from(&docker)), service_args, json!(root), json!(root), json!(PathBuf::from(&docker)), helper_args).unwrap();
    drop(config);
    let mut agent = Agent::spawn(&PathBuf::from(env!("CARGO_BIN_EXE_tandrio")), state.path());
    agent.docker_terminal = Some(DockerTerminalClient {
        docker: docker.into(),
        container: container.clone(),
        helper_root: helper_root.into(),
        next_id: 1,
        processes: Default::default(),
        created: 0,
        released: 0,
    });
    let init = agent.call("initialize", json!({"protocolVersion":1,
        "clientInfo":{"name":"docker-v1-terminal","version":"1"},"clientCapabilities":{"terminal":true}})).await;
    assert!(init.get("result").is_some(), "{init}");
    assert!(agent
        .call("authenticate", json!({"methodId":"configured_credentials"}))
        .await
        .get("result")
        .is_some());
    let session = open_session(&mut agent, &root).await;
    for text in ["first terminal command", "second terminal command"] {
        let result = agent
            .call(
                "session/prompt",
                json!({"sessionId":session,
            "prompt":[{"type":"text","text":text}]}),
            )
            .await;
        assert_eq!(result["result"]["stopReason"], "end_turn", "{result}");
    }
    let read = |path: &Path| {
        Command::new(&agent.docker_terminal.as_ref().unwrap().docker)
            .args(["--context", "desktop-linux", "exec", &container, "cat"])
            .arg(path)
            .output()
            .unwrap()
    };
    assert_eq!(read(&root.join("marker.txt")).stdout, b"V1_CONTAINER");
    assert_eq!(read(&root.join("next/state.txt")).stdout, b"FROM_HELPER");
    assert!(!root.join("marker.txt").exists() && !root.join("next/state.txt").exists());
    assert!(mock.saw_remote_command_output.load(Ordering::SeqCst));
    let client = agent.docker_terminal.as_ref().unwrap();
    assert_eq!(
        (client.created, client.released, client.processes.len()),
        (2, 2, 0)
    );
    let close = agent
        .call("session/close", json!({"sessionId":session}))
        .await;
    assert!(close.get("result").is_some(), "{close}");
    let (_stdout, stderr, status) = agent.close().await;
    assert!(status.success(), "{status} {stderr}");
    assert_eq!(shutdown_report(&stderr).live_owned_resources, 0, "{stderr}");
    assert!(!stderr.contains("docker-v1-helper-secret"));
}
