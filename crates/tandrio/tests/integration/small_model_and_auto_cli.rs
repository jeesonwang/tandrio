use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use clap::Parser;
use serde_json::{json, Value};
use tandrio::{
    load_config, permission_conflict, permission_mode_from_cli, run,
    session_wiring_from_app_config, AuthScheme, Cli, EnvSnapshot,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

fn empty_cli() -> Cli {
    Cli::try_parse_from(["tandrio"]).unwrap()
}

fn key_env() -> EnvSnapshot {
    EnvSnapshot {
        api_key: Some("test-key".into()),
        ..Default::default()
    }
}

#[derive(Clone)]
enum MockReply {
    Text(String),
    ToolCall {
        id: String,
        name: String,
        arguments: String,
    },
}

fn approval_reply(arguments: &str) -> MockReply {
    MockReply::ToolCall {
        id: "call_approval".into(),
        name: "respond_approval".into(),
        arguments: arguments.into(),
    }
}

struct MockLlmServer {
    url: String,
    hits: AtomicUsize,
    replies: Mutex<VecDeque<MockReply>>,
    requests: Mutex<Vec<Value>>,
}

impl MockLlmServer {
    async fn spawn(replies: impl IntoIterator<Item = MockReply>) -> Arc<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = Arc::new(Self {
            url: format!("http://127.0.0.1:{port}/v1"),
            hits: AtomicUsize::new(0),
            replies: Mutex::new(replies.into_iter().collect()),
            requests: Mutex::new(Vec::new()),
        });
        let serve = Arc::clone(&server);
        tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                let srv = Arc::clone(&serve);
                tokio::spawn(async move {
                    let _ = handle_mock_http(socket, srv).await;
                });
            }
        });
        server
    }

    fn hit_count(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

async fn handle_mock_http(socket: TcpStream, server: Arc<MockLlmServer>) -> std::io::Result<()> {
    let mut reader = BufReader::new(socket);
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            return Ok(());
        }
        if line == "\r\n" || line == "\n" {
            break;
        }
        headers.push(line);
    }
    let request_line = headers.first().cloned().unwrap_or_default();
    let path = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("")
        .to_string();
    let content_length = headers
        .iter()
        .find_map(|h| {
            h.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .and_then(|v| v.trim().parse::<usize>().ok())
        })
        .unwrap_or(0);
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body).await?;
    }
    let mut socket = reader.into_inner();
    if path.ends_with("/models") {
        let payload = br#"{"data":[]}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        );
        socket.write_all(response.as_bytes()).await?;
        socket.write_all(payload).await?;
        return socket.shutdown().await;
    }

    server.hits.fetch_add(1, Ordering::SeqCst);
    if let Ok(request) = serde_json::from_slice(&body) {
        server.requests.lock().unwrap().push(request);
    }
    let reply = server
        .replies
        .lock()
        .unwrap()
        .pop_front()
        .unwrap_or_else(|| MockReply::Text("ok".into()));
    let sse = match reply {
        MockReply::Text(text) => {
            let chunk = json!({
                "choices": [{
                    "index": 0,
                    "delta": {"content": text},
                    "finish_reason": Value::Null
                }]
            });
            format!(
                "data: {chunk}\n\ndata: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n"
            )
        }
        MockReply::ToolCall {
            id,
            name,
            arguments,
        } => {
            let chunk = json!({
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": id,
                            "type": "function",
                            "function": {
                                "name": name,
                                "arguments": arguments
                            }
                        }]
                    },
                    "finish_reason": Value::Null
                }]
            });
            format!(
                "data: {chunk}\n\ndata: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\ndata: [DONE]\n\n"
            )
        }
    };
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
        sse.len()
    );
    socket.write_all(response.as_bytes()).await?;
    socket.shutdown().await
}

#[test]
fn small_model_config_resolves_provider_and_tolerates_invalid_toml_shape() {
    // 1. Legacy config without [small_model] -> 0 warnings, small_model is None
    let legacy = r#"
api = "chat_completions"
base_url = "https://api.example.com/v1"
api_key = "test-key"
model = "gpt-5"
"#;
    let legacy_cfg = load_config(&empty_cli(), &key_env(), Some(legacy)).unwrap();
    assert!(
        legacy_cfg.small_model.is_none(),
        "omitted [small_model] must stay None"
    );
    assert!(
        legacy_cfg.catalog.warnings.is_empty(),
        "omitted [small_model] must emit 0 warnings: {:?}",
        legacy_cfg.catalog.warnings
    );

    // 2. Local Ollama with auth = "none" and [[providers.models]] id only
    let ollama_toml = r#"
provider = "main"
model = "gpt-5"

[[providers]]
id = "main"
api = "chat_completions"
base_url = "https://api.example.com/v1"
api_key = "main-key"
[[providers.models]]
id = "gpt-5"

[[providers]]
id = "ollama"
api = "chat_completions"
base_url = "http://127.0.0.1:11434/v1"
auth = "none"
[[providers.models]]
id = "qwen3:8b"

[small_model]
provider = "ollama"
model = "qwen3:8b"
"#;
    let ollama_cfg = load_config(&empty_cli(), &EnvSnapshot::default(), Some(ollama_toml)).unwrap();
    assert!(
        ollama_cfg.catalog.warnings.is_empty(),
        "valid Ollama [small_model] must emit 0 warnings: {:?}",
        ollama_cfg.catalog.warnings
    );
    let small = ollama_cfg
        .small_model
        .as_ref()
        .expect("[small_model] must resolve to RouteSnapshot");
    assert_eq!(small.route_name, "ollama");
    assert_eq!(small.model_id, "qwen3:8b");
    assert_eq!(small.endpoint.auth_scheme, AuthScheme::None);
    assert_eq!(small.endpoint.base_url, "http://127.0.0.1:11434/v1");
    let work_dir = tempfile::tempdir().unwrap();
    let scope = protocol::ProviderScope::new(ollama_cfg.api, "main", "gpt-5");
    let wiring = session_wiring_from_app_config(&ollama_cfg, work_dir.path(), scope).unwrap();
    assert!(matches!(
        wiring.small_model(),
        shell::SmallModelRoute::Available(route)
            if route.route_name == "ollama" && route.model_id == "qwen3:8b"
    ));

    // 3. Implicit provider = "default" without [[providers]]
    let implicit_toml = r#"
api = "chat_completions"
base_url = "https://api.example.com/v1"
api_key = "test-key"
model = "gpt-5"

[[models]]
id = "gpt-5"

[[models]]
id = "gpt-5-mini"

[small_model]
provider = "default"
model = "gpt-5-mini"
"#;
    let implicit_cfg =
        load_config(&empty_cli(), &EnvSnapshot::default(), Some(implicit_toml)).unwrap();
    assert!(
        implicit_cfg.catalog.warnings.is_empty(),
        "implicit default [small_model] must emit 0 warnings: {:?}",
        implicit_cfg.catalog.warnings
    );
    let implicit_small = implicit_cfg
        .small_model
        .as_ref()
        .expect("implicit [small_model] must resolve");
    assert_eq!(implicit_small.route_name, "default");
    assert_eq!(implicit_small.model_id, "gpt-5-mini");

    // 4. Invalid TOML shapes / unknown fields / wrong types / unknown provider/model
    let invalid_cases = [
        (
            "unknown_field",
            r#"
api_key = "test-key"
model = "gpt-5"
[small_model]
provider = "default"
model = "gpt-5"
extra = 1
"#,
        ),
        (
            "wrong_type",
            r#"
api_key = "test-key"
model = "gpt-5"
[small_model]
provider = "default"
model = 123
"#,
        ),
        (
            "non_table",
            r#"
api_key = "test-key"
model = "gpt-5"
small_model = "bad"
"#,
        ),
        (
            "unknown_provider",
            r#"
api_key = "test-key"
model = "gpt-5"
[small_model]
provider = "does-not-exist"
model = "gpt-5"
"#,
        ),
        (
            "unknown_model",
            r#"
api_key = "test-key"
model = "gpt-5"
[small_model]
provider = "default"
model = "does-not-exist"
"#,
        ),
        (
            "empty_provider",
            r#"
api_key = "test-key"
model = "gpt-5"
[small_model]
provider = ""
model = "gpt-5"
"#,
        ),
    ];
    for (name, raw) in invalid_cases {
        let cfg = load_config(&empty_cli(), &EnvSnapshot::default(), Some(raw))
            .unwrap_or_else(|err| panic!("{name} must not abort main config load: {err}"));
        assert_eq!(cfg.model, "gpt-5", "{name} must keep main model");
        assert!(
            cfg.small_model.is_none(),
            "{name} must fall back to None (Unconfigured)"
        );
        assert!(
            !cfg.catalog.warnings.is_empty(),
            "{name} must emit non-fatal warning in ProviderCatalog.warnings"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cli_permission_conflict_rejects_any_two_or_three_flags_with_exit_2_and_wires_tui_plus_headless_auto(
) {
    let single_auto = Cli::try_parse_from(["tandrio", "--auto"]).unwrap();
    assert!(single_auto.auto);
    assert!(permission_conflict(&single_auto).is_none());
    assert_eq!(
        permission_mode_from_cli(&single_auto),
        shell::PermissionMode::Auto
    );

    let conflict_cases = [
        vec!["tandrio", "--auto", "--bypass"],
        vec!["tandrio", "--auto", "--accept-edits"],
        vec!["tandrio", "--bypass", "--accept-edits"],
        vec!["tandrio", "--auto", "--bypass", "--accept-edits"],
        vec!["tandrio", "--acp", "--auto", "--bypass"],
    ];
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_tandrio"));
    for argv in &conflict_cases {
        let cli = Cli::try_parse_from(argv).unwrap();
        assert!(
            permission_conflict(&cli).is_some(),
            "permission_conflict must reject {argv:?}"
        );
        let home = tempfile::tempdir().unwrap();
        let exit = run(cli, EnvSnapshot::default(), Some(home.path().to_path_buf())).await;
        assert_eq!(exit, 2, "tandrio::run must exit 2 for {argv:?}");

        let output = Command::new(&bin)
            .args(&argv[1..])
            .env("HOME", home.path())
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(2),
            "binary must exit 2 for {argv:?}"
        );
        assert!(
            !String::from_utf8_lossy(&output.stderr).trim().is_empty(),
            "binary must explain conflict on stderr for {argv:?}"
        );
    }

    // Verify headless `-p --auto` wires PermissionMode::Auto + HeadlessPermission::auto_approve
    // allowing Layer 1 workspace write_file while denying Layer 3 bash when classifier blocks.
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let safe_path = work.path().join("safe.txt");
    let bash_marker = work.path().join("bash_ran.txt");

    let small_mock = MockLlmServer::spawn([
        approval_reply(r#"{"verdict":"block","reason":"shell write requires approval"}"#),
        approval_reply(
            r#"{"verdict":"block","reason":"shell write requires approval","thinking":"The command writes a file."}"#,
        ),
    ])
    .await;
    let main_mock = MockLlmServer::spawn([
        MockReply::ToolCall {
            id: "call_write".into(),
            name: "write_file".into(),
            arguments: json!({
                "file_path": safe_path.to_string_lossy(),
                "content": "layer1-ok"
            })
            .to_string(),
        },
        MockReply::ToolCall {
            id: "call_bash".into(),
            name: "bash".into(),
            arguments: json!({
                "command": "echo ran > bash_ran.txt"
            })
            .to_string(),
        },
        MockReply::Text("finished".into()),
    ])
    .await;

    let tandrio_dir = home.path().join(".tandrio");
    std::fs::create_dir_all(&tandrio_dir).unwrap();
    std::fs::write(
        tandrio_dir.join("config.toml"),
        format!(
            r#"
provider = "main"
model = "main-model"

[[providers]]
id = "main"
api = "chat_completions"
base_url = "{main_url}"
auth = "none"
model_discovery = false
[[providers.models]]
id = "main-model"

[[providers]]
id = "ollama"
api = "chat_completions"
base_url = "{small_url}"
auth = "none"
model_discovery = false
[[providers.models]]
id = "qwen3:8b"

[small_model]
provider = "ollama"
model = "qwen3:8b"

[workspace]
trusted_roots = [{work_root:?}]
"#,
            main_url = main_mock.url,
            small_url = small_mock.url,
            work_root = work.path().canonicalize().unwrap().to_string_lossy(),
        ),
    )
    .unwrap();

    let output = Command::new(&bin)
        .current_dir(work.path())
        .env("HOME", home.path())
        .args(["-p", "--auto", "write safe.txt then run bash"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(1),
        "headless --auto must fail closed on Layer 3 block: stdout={}, stderr={stderr}",
        String::from_utf8_lossy(&output.stdout),
    );
    assert!(
        stderr.contains("permission denied"),
        "headless --auto must report permission denied on stderr: {stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(&safe_path).unwrap(),
        "layer1-ok",
        "Layer 1 workspace write_file must be auto-approved under -p --auto"
    );
    assert!(
        !bash_marker.exists(),
        "Layer 3 blocked bash must NOT execute under -p --auto"
    );
    assert_eq!(
        small_mock.hit_count(),
        2,
        "small_model must classify and review the bash command only"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headless_print_surfaces_invalid_small_model_warning_on_stderr_and_falls_back() {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_tandrio"));
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let bash_marker = work.path().join("bash_allowed.txt");

    let main_mock = MockLlmServer::spawn([
        MockReply::ToolCall {
            id: "call_bash".into(),
            name: "bash".into(),
            arguments: json!({
                "command": "echo ok > bash_allowed.txt"
            })
            .to_string(),
        },
        approval_reply(r#"{"verdict":"allow","reason":""}"#),
        MockReply::Text("finished".into()),
    ])
    .await;

    let tandrio_dir = home.path().join(".tandrio");
    std::fs::create_dir_all(&tandrio_dir).unwrap();
    std::fs::write(
        tandrio_dir.join("config.toml"),
        format!(
            r#"
provider = "main"
model = "main-model"

[[providers]]
id = "main"
api = "chat_completions"
base_url = "{main_url}"
auth = "none"
model_discovery = false
[[providers.models]]
id = "main-model"

[small_model]
provider = "nonexistent-provider"
model = "qwen3:8b"

[workspace]
trusted_roots = [{work_root:?}]
"#,
            main_url = main_mock.url,
            work_root = work.path().canonicalize().unwrap().to_string_lossy(),
        ),
    )
    .unwrap();

    let output = Command::new(&bin)
        .current_dir(work.path())
        .env("HOME", home.path())
        .args(["-p", "--auto", "run echo ok"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(0),
        "headless -p --auto with invalid [small_model] must fall back cleanly: stdout={stdout}, stderr={stderr}"
    );
    assert!(
        stdout.contains("finished"),
        "headless -p --auto must print assistant reply: {stdout}"
    );
    assert!(
        stderr.contains("warning:") && stderr.contains("[small_model]"),
        "headless -p must surface invalid [small_model] warning on stderr: {stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(&bash_marker).unwrap().trim(),
        "ok",
        "fallback main_mock classifier allow must let bash run"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headless_quoted_mention_exits_successfully() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let docs = work.path().join("docs");
    std::fs::create_dir(&docs).unwrap();
    std::fs::write(docs.join("design"), "WRONG_PREFIX_FILE").unwrap();
    std::fs::write(
        docs.join("design notes.md"),
        "skip-1\nskip-2\npicked-3\npicked-4\npicked-5\npicked-6\npicked-7\npicked-8\nskip-9",
    )
    .unwrap();
    let server = MockLlmServer::spawn([MockReply::Text("finished".into())]).await;
    let config = home.path().join(".tandrio");
    std::fs::create_dir(&config).unwrap();
    std::fs::write(
        config.join("config.toml"),
        format!(
            r#"
provider = "main"
model = "main-model"

[[providers]]
id = "main"
api = "chat_completions"
base_url = "{}"
auth = "none"
model_discovery = false
[[providers.models]]
id = "main-model"
"#,
            server.url
        ),
    )
    .unwrap();

    let prompt = r#"@"docs/design notes.md":L3-L8"#;
    let headless_output = Command::new(env!("CARGO_BIN_EXE_tandrio"))
        .current_dir(work.path())
        .env("HOME", home.path())
        .args(["-p", prompt])
        .output()
        .unwrap();
    assert_eq!(headless_output.status.code(), Some(0));
    for bytes in [&headless_output.stdout, &headless_output.stderr] {
        assert!(!String::from_utf8_lossy(bytes).contains("Resume this session with:"));
    }
    let requests = server.requests.lock().unwrap();
    let headless_provider_text = requests[0]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "user")
        .filter_map(|message| message["content"].as_str())
        .find(|content| content.contains(prompt))
        .expect("authored prompt in provider request");
    assert!(headless_provider_text.contains("picked-3"));
    assert!(!headless_provider_text.contains("WRONG_PREFIX_FILE"));
    assert!(headless_provider_text.contains("<attached_file path=\"docs/design notes.md\" lines=\"3-8\">\npicked-3\npicked-4\npicked-5\npicked-6\npicked-7\npicked-8\n</attached_file>"));
    assert!(
        !headless_provider_text.contains("skip-2") && !headless_provider_text.contains("skip-9")
    );
}

#[test]
fn headless_wiring_disables_sidecar_auto_restore_and_invalid_small_model_redacts_secrets() {
    // P1-2: session_wiring_from_app_config disables persisted permission-mode auto-restore
    let work = tempfile::tempdir().unwrap();
    let cfg = load_config(
        &empty_cli(),
        &EnvSnapshot::default(),
        Some(
            r#"
api_key = "test-key"
model = "gpt-5"
"#,
        ),
    )
    .unwrap();
    let scope = protocol::ProviderScope::new(cfg.api, "default", "gpt-5");
    let wiring = session_wiring_from_app_config(&cfg, work.path(), scope).unwrap();
    assert!(
        !wiring.prompt().restore_persisted_permission_mode,
        "CLI/headless wiring must not silently restore persisted auto permission mode from sidecars"
    );

    // P2-5: Invalid [small_model] warnings never leak embedded secret values
    let secret = "sk-super-secret-value-must-not-leak";
    for toml_raw in [
        format!(
            "api_key = \"test-key\"\nmodel = \"gpt-5\"\n[small_model]\nprovider = \"default\"\nmodel = 123\napi_key = \"{secret}\"\n"
        ),
        format!(
            "api_key = \"test-key\"\nmodel = \"gpt-5\"\nsmall_model = \"{secret}\"\n"
        ),
        format!(
            "api_key = \"test-key\"\nmodel = \"gpt-5\"\n[small_model]\nprovider = \"default\"\nmodel = {{ leak = \"{secret}\" }}\n"
        ),
    ] {
        let loaded = load_config(&empty_cli(), &EnvSnapshot::default(), Some(&toml_raw)).unwrap();
        assert!(loaded.small_model.is_none());
        assert!(!loaded.catalog.warnings.is_empty());
        for w in &loaded.catalog.warnings {
            assert!(
                !w.contains(secret),
                "warning leaked secret value: {w}"
            );
        }
    }

    // Also ensure unknown key names and secret-like/control-char provider/model ids never leak.
    let secret_key_toml = format!(
        "api_key = \"test-key\"\nmodel = \"gpt-5\"\n[small_model]\nprovider = \"default\"\nmodel = \"gpt-5\"\n\"{secret}\" = \"1\"\n"
    );
    let loaded_key = load_config(
        &empty_cli(),
        &EnvSnapshot::default(),
        Some(&secret_key_toml),
    )
    .unwrap();
    assert!(loaded_key
        .catalog
        .warnings
        .iter()
        .all(|w| !w.contains(secret)));

    let dirty_val_toml = format!(
        "api_key = \"test-key\"\nmodel = \"gpt-5\"\n[small_model]\nprovider = \"https://u:{secret}@host/v1\"\nmodel = \"m\\u001b[31m\"\n"
    );
    let loaded_val =
        load_config(&empty_cli(), &EnvSnapshot::default(), Some(&dirty_val_toml)).unwrap();
    for w in &loaded_val.catalog.warnings {
        assert!(!w.contains(secret));
        assert!(!w.contains('\x1b'));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headless_bypass_cannot_approve_an_untrusted_workspace() {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_tandrio"));
    let home = tempfile::tempdir().unwrap();
    let parent = tempfile::tempdir().unwrap();
    let untrusted_work = parent.path().join("project");
    std::fs::create_dir_all(&untrusted_work).unwrap();
    let write_marker = untrusted_work.join("write_ran.txt");
    let bash_marker = untrusted_work.join("bash_ran.txt");

    // Attempt workspace-local trust escalation inside project `.tandrio/config.toml`.
    // Only user `~/.tandrio/config.toml` may grant trust.
    std::fs::create_dir_all(untrusted_work.join(".tandrio")).unwrap();
    std::fs::write(
        untrusted_work.join(".tandrio").join("config.toml"),
        format!(
            "[workspace]\ntrusted_roots = [{:?}]\n",
            untrusted_work.canonicalize().unwrap().to_string_lossy()
        ),
    )
    .unwrap();

    let write_mock = MockLlmServer::spawn([
        MockReply::ToolCall {
            id: "call_write".into(),
            name: "write_file".into(),
            arguments: json!({
                "file_path": write_marker.to_string_lossy(),
                "content": "untrusted-write",
            })
            .to_string(),
        },
        MockReply::Text("denied in untrusted workspace".into()),
    ])
    .await;
    let bash_mock = MockLlmServer::spawn([
        MockReply::ToolCall {
            id: "call_bash".into(),
            name: "bash".into(),
            arguments: json!({
                "command": "echo ran > bash_ran.txt",
            })
            .to_string(),
        },
        MockReply::Text("denied in untrusted workspace".into()),
    ])
    .await;

    // Listing only the parent directory or relative path must NOT match `untrusted_work`.
    let tandrio_dir = home.path().join(".tandrio");
    std::fs::create_dir_all(&tandrio_dir).unwrap();
    let write_cfg = |url: &str| {
        std::fs::write(
            tandrio_dir.join("config.toml"),
            format!(
                r#"
provider = "main"
model = "main-model"

[workspace]
trusted_roots = [{parent:?}, "project"]

[[providers]]
id = "main"
api = "chat_completions"
base_url = "{url}"
auth = "none"
model_discovery = false
[[providers.models]]
id = "main-model"
"#,
                parent = parent.path().canonicalize().unwrap().to_string_lossy(),
            ),
        )
        .unwrap();
    };

    write_cfg(&write_mock.url);
    let output_write = Command::new(&bin)
        .current_dir(&untrusted_work)
        .env("HOME", home.path())
        .args(["-p", "--bypass", "edit file"])
        .output()
        .unwrap();
    let stderr_write = String::from_utf8_lossy(&output_write.stderr);
    assert_eq!(
        output_write.status.code(),
        Some(1),
        "headless -p --bypass in untrusted workspace must fail closed on write_file: {stderr_write}",
    );
    assert!(
        stderr_write.contains("permission denied"),
        "expected permission denied on stderr: {stderr_write}"
    );
    assert!(
        !write_marker.exists(),
        "untrusted workspace must block write_file under -p --bypass"
    );

    write_cfg(&bash_mock.url);
    let output_bash = Command::new(&bin)
        .current_dir(&untrusted_work)
        .env("HOME", home.path())
        .args(["-p", "--bypass", "run bash"])
        .output()
        .unwrap();
    let stderr_bash = String::from_utf8_lossy(&output_bash.stderr);
    assert_eq!(
        output_bash.status.code(),
        Some(1),
        "headless -p --bypass in untrusted workspace must fail closed on bash: {stderr_bash}",
    );
    assert!(
        stderr_bash.contains("permission denied"),
        "expected permission denied on stderr: {stderr_bash}"
    );
    assert!(
        !bash_marker.exists(),
        "untrusted workspace must block bash under -p --bypass"
    );

    // Once the exact canonical project root is listed in user config, `--bypass` works.
    let trusted_mock = MockLlmServer::spawn([
        MockReply::ToolCall {
            id: "call_bash_trusted".into(),
            name: "bash".into(),
            arguments: json!({
                "command": "echo ok > bash_ran.txt",
            })
            .to_string(),
        },
        MockReply::Text("trusted complete".into()),
    ])
    .await;
    std::fs::write(
        tandrio_dir.join("config.toml"),
        format!(
            r#"
provider = "main"
model = "main-model"

[workspace]
trusted_roots = [{trusted:?}]

[[providers]]
id = "main"
api = "chat_completions"
base_url = "{main_url}"
auth = "none"
model_discovery = false
[[providers.models]]
id = "main-model"
"#,
            trusted = untrusted_work.canonicalize().unwrap().to_string_lossy(),
            main_url = trusted_mock.url,
        ),
    )
    .unwrap();

    let trusted_output = Command::new(&bin)
        .current_dir(&untrusted_work)
        .env("HOME", home.path())
        .args(["-p", "--bypass", "run bash"])
        .output()
        .unwrap();
    assert_eq!(trusted_output.status.code(), Some(0));
    assert!(
        bash_marker.exists(),
        "exact trusted_roots entry should permit -p --bypass execution"
    );

    // Missing/unknown home config (`env -u HOME`) must also deny `-p --bypass`.
    let unknown_marker = untrusted_work.join("unknown_ran.txt");
    let unknown_mock = MockLlmServer::spawn([
        MockReply::ToolCall {
            id: "call_unknown".into(),
            name: "write_file".into(),
            arguments: json!({
                "file_path": unknown_marker.to_string_lossy(),
                "content": "should-not-write",
            })
            .to_string(),
        },
        MockReply::Text("denied unknown".into()),
    ])
    .await;
    let output_unknown = Command::new(&bin)
        .current_dir(&untrusted_work)
        .env_remove("HOME")
        .env("TANDRIO_API_KEY", "test-key")
        .args([
            "-p",
            "--bypass",
            "--api",
            "chat_completions",
            "--base-url",
            &unknown_mock.url,
            "--model",
            "main-model",
            "write unknown",
        ])
        .output()
        .unwrap();
    let stderr_unknown = String::from_utf8_lossy(&output_unknown.stderr);
    assert_eq!(
        output_unknown.status.code(),
        Some(1),
        "unknown/unconfigured user trust source must fail closed under -p --bypass: {stderr_unknown}"
    );
    assert!(
        stderr_unknown.contains("permission denied"),
        "expected permission denied on stderr: {stderr_unknown}"
    );
    assert!(
        !unknown_marker.exists(),
        "unknown/unconfigured user trust source must block -p --bypass"
    );
}
