//! The real `nanobuild` binary speaking ACP on stdio.

use std::collections::VecDeque;
use std::io::{Read as _, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stdio_binary_and_cli_conflicts() {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_nanobuild"));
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
            "/tmp/nanobuild-acp-absent.toml",
        ],
        vec!["--acp-state-dir", "/tmp"],
    ];
    for args in cases {
        let output = Command::new(bin)
            .args(args.iter().copied())
            .env_remove("NANOBUILD_API_KEY")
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
    let encoded_api_key = serde_json::to_string(api_key).unwrap();
    let dir = state.join(".nanobuild");
    std::fs::create_dir_all(&dir).unwrap();
    let text = format!(
        r#"
api = "chat_completions"
base_url = "{base_url}"
api_key = {encoded_api_key}
auth_scheme = "bearer"
model = "stdio-model"
model_discovery = false
context_window = 8000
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

/// The provider echoes the credentials it actually received, through the real
/// SDK-backed stdio agent, shell turn events, and on-disk session journals.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn provider_errors_never_publish_or_persist_request_secrets() {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_nanobuild"));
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
            let cwd = state.path().join("workspace");
            std::fs::create_dir_all(&cwd).unwrap();
            let key = match mode {
                "slash_trailing" | "slash_nested" => r"boundary-private-903\",
                "slash_leading" => r"\boundary-private-903",
                "slash_internal" => r"boundary-\n-private-903",
                "slash_unicode" => r"boundary-\u0037-private-903\",
                "numeric_scalar" => "7312345678901234.00",
                _ => "K7",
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
            let config_file = state.path().join(".nanobuild/config.toml");
            let mut config = std::fs::read_to_string(&config_file).unwrap();
            config.push_str(&format!("\n[extra_headers]\nx-fixture-private = \"{header}\"\n[query_params]\ncredential = \"{query}\"\n"));
            std::fs::write(&config_file, config).unwrap();
            let mut agent = Agent::spawn(&bin, state.path());
            let params = if version == 1 {
                json!({"protocolVersion": 1, "clientCapabilities": {}})
            } else {
                json!({"protocolVersion": 2, "info": {"name": "credential-canary", "version": "0"}, "capabilities": {}})
            };
            assert!(agent
                .call("initialize", params)
                .await
                .get("result")
                .is_some());
            let login = if version == 1 {
                "authenticate"
            } else {
                "auth/login"
            };
            assert!(agent
                .call(login, json!({"methodId": "configured_credentials"}))
                .await
                .get("result")
                .is_some());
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
}

impl Agent {
    fn spawn(bin: &Path, state: &Path) -> Self {
        let mut child = Command::new(bin)
            .args(["--acp", "--acp-state-dir"])
            .arg(state)
            .env_remove("NANOBUILD_API_KEY")
            .env_remove("NANOBUILD_BASE_URL")
            .env_remove("NANOBUILD_MODEL")
            .env_remove("NANOBUILD_CONTEXT_WINDOW")
            .env_remove("NANOBUILD_MAX_COMPLETION_TOKENS")
            .env_remove("NANOBUILD_AUTO_COMPACT_THRESHOLD")
            .env_remove("NANOBUILD_HOME")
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

    async fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.begin_call(method, params);
        self.wait_id(&id, Duration::from_secs(20)).await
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
        let result = match method {
            "session/request_permission" => {
                json!({"outcome": {"outcome": "selected", "optionId": "allow-once"}})
            }
            "elicitation/create" => json!({"action": "decline"}),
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
        let status = tokio::time::timeout(Duration::from_secs(20), async {
            let mut child = self.child.take().unwrap();
            tokio::task::spawn_blocking(move || child.wait())
                .await
                .unwrap()
                .unwrap()
        })
        .await
        .expect("agent did not exit after stdin EOF");
        let stdout = self.stdout_task.take().unwrap().await.unwrap();
        let stderr = self.stderr_task.take().unwrap().await.unwrap();
        (stdout, stderr, status)
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill();
        }
    }
}

enum Script {
    Tool,
    Raw(String),
    Text(String),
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
    if length > 0 {
        let mut body = vec![0; length];
        tokio::io::AsyncReadExt::read_exact(&mut socket, &mut body).await?;
    }
    if request.contains("/models") {
        mock.models.fetch_add(1, Ordering::SeqCst);
        return write_bytes(&mut socket, &json_response(br#"{"data":[]}"#)).await;
    }
    if !request.contains("/chat/completions") {
        return write_bytes(&mut socket, &json_response(br#"{"error":"not found"}"#)).await;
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
            assert!(headers
                .iter()
                .any(|line| line.trim() == "authorization: Bearer K7"));
            let body = if json_escape {
                r#"{"error":{"message":"rejected K\u0037"}}"#.to_string()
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
                auth, "Bearer K7",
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
                r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_list","type":"function","function":{"name":"list_dir","arguments":"{\"target_directory\":\".\"}"}}]},"finish_reason":"tool_calls"}]}"#,
            ]);
            write_bytes(&mut socket, &sse_response(&body)).await
        }
        Some(Script::Raw(chunk)) => {
            let body = sse(&[&chunk]);
            write_bytes(&mut socket, &sse_response(&body)).await
        }
        Some(Script::Text(text)) => write_text(&mut socket, &text).await,
        None => write_text(&mut socket, "ok").await,
    }
}

async fn write_text<W: tokio::io::AsyncWrite + Unpin>(
    socket: &mut W,
    text: &str,
) -> std::io::Result<()> {
    let first = format!(
        r#"{{"choices":[{{"index":0,"delta":{{"content":"{text}"}},"finish_reason":null}}]}}"#
    );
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
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_nanobuild"));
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
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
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
    let arguments = serde_json::to_string(&json!({"path": path, "content": content})).unwrap();
    let chunk = json!({
        "choices": [{
            "index": 0,
            "delta": {
                "tool_calls": [{
                    "index": 0,
                    "id": "call_w",
                    "type": "function",
                    "function": {"name": "write_file", "arguments": arguments}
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
    let dir = state.join(".nanobuild");
    std::fs::create_dir_all(&dir).unwrap();
    let text = format!(
        r#"
api = "chat_completions"
base_url = "{base_url}"
api_key = "{api_key}"
auth_scheme = "bearer"
model = "stdio-model"
model_discovery = false
context_window = 8000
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
    let wanted = format!("{session_id}.jsonl.manifest.json");
    let mut pending = vec![state.join(".nanobuild")];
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
                let value: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                return value["roots"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|root| PathBuf::from(root.as_str().unwrap()))
                    .collect();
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
impl nanobuild::AcpCleanupClock for ManualClock {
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
    let cfg = nanobuild::load_acp_config(None, state.path(), None).unwrap();
    assert_eq!(cfg.limits.cleanup_hard, Duration::from_secs(30));
    let clock = ManualClock::new();
    let unconfirmed = nanobuild::wait_for_acp_cleanup(cfg.limits.cleanup_hard, &clock, || {
        vec!["stuck-session".into()]
    })
    .await;
    assert_eq!(*clock.slept.lock().unwrap(), Duration::from_secs(30));
    assert_eq!(unconfirmed, vec!["stuck-session".to_string()]);
    let line = nanobuild::format_acp_shutdown(unconfirmed.len(), &unconfirmed);
    assert!(line.contains("unconfirmed=stuck-session"), "{line}");
    assert!(line.contains("live_owned_resources=1"), "{line}");
}
