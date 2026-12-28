use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mcp::{
    role_from_config, McpClient, McpError, McpProtocolGeneration, McpRuntime, McpServerConfig,
    McpServerRole,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

fn server_bin() -> std::path::PathBuf {
    mcp::fixture_server_bin()
}

struct EnvGuard {
    _lock: tokio::sync::MutexGuard<'static, ()>,
    entries: Vec<(String, Option<String>)>,
}

impl EnvGuard {
    async fn set(key: &str, value: &str) -> Self {
        let lock = crate::ENV_LOCK.lock().await;
        let previous = std::env::var(key).ok();
        std::env::set_var(key, value);
        Self {
            _lock: lock,
            entries: vec![(key.to_string(), previous)],
        }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, previous) in self.entries.drain(..).rev() {
            match previous {
                Some(value) => std::env::set_var(&key, value),
                None => std::env::remove_var(&key),
            }
        }
    }
}

async fn cancel_hang(client: &McpClient) -> McpError {
    let cancel = CancellationToken::new();
    let hang = client.call("hang", serde_json::json!({}), cancel.clone());
    tokio::pin!(hang);
    tokio::select! {
        result = &mut hang => result.expect_err("hang should be cancelled"),
        _ = tokio::time::sleep(Duration::from_millis(150)) => {
            cancel.cancel();
            hang.await.expect_err("cancelled hang")
        }
    }
}

fn text_of(result: &rmcp::model::CallToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| block.as_text().map(|text| text.text.clone()))
        .collect()
}

#[derive(Clone)]
struct Hub {
    hits: Arc<AtomicUsize>,
    action: Arc<Mutex<Option<String>>>,
    action_ready: Arc<Notify>,
    cancelled: Arc<Notify>,
    cancel_seen: Arc<AtomicBool>,
    header_values: Arc<Mutex<Vec<String>>>,
    sse_tx: Arc<Mutex<Option<tokio::sync::mpsc::UnboundedSender<Vec<u8>>>>>,
}

impl Hub {
    fn new() -> Self {
        Self {
            hits: Arc::new(AtomicUsize::new(0)),
            action: Arc::new(Mutex::new(None)),
            action_ready: Arc::new(Notify::new()),
            cancelled: Arc::new(Notify::new()),
            cancel_seen: Arc::new(AtomicBool::new(false)),
            header_values: Arc::new(Mutex::new(Vec::new())),
            sse_tx: Arc::new(Mutex::new(None)),
        }
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

struct Running {
    url: String,
    hub: Hub,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[tokio::test]
async fn legacy_sse_cancellation_interrupts_response_headers() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/sse", listener.local_addr().unwrap());
    let cancel = CancellationToken::new();
    let connect = McpClient::connect(
        McpServerConfig::sse("docs", url),
        std::env::temp_dir(),
        cancel.clone(),
    );
    let stall = async {
        let (mut stream, _) = listener.accept().await.unwrap();
        assert_eq!(read_request(&mut stream).await.unwrap().method, "GET");
        cancel.cancel();
        let mut byte = [0];
        assert_eq!(stream.read(&mut byte).await.unwrap(), 0);
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(connect, stall)
    })
    .await
    .expect("cancellation must close the pending GET");
    assert!(matches!(result, Err(McpError::Cancelled)), "{result:?}");
}

#[tokio::test]
async fn legacy_sse_startup_timeout_includes_response_headers() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/sse", listener.local_addr().unwrap());
    let mut config = McpServerConfig::sse("docs", url);
    config.startup_timeout_sec = 1;
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        McpClient::connect(config, std::env::temp_dir(), CancellationToken::new()),
    )
    .await
    .expect("the startup deadline must bound a silent server");
    assert!(matches!(result, Err(McpError::Timeout)), "{result:?}");
}

#[tokio::test]
async fn legacy_sse_handshake_and_first_list_share_one_budget() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = McpServerConfig::sse(
        "docs",
        format!("http://{}/sse", listener.local_addr().unwrap()),
    );
    config.startup_timeout_sec = 1;
    let connect = McpClient::connect(config, std::env::temp_dir(), CancellationToken::new());
    let server = async {
        let (mut get, _) = listener.accept().await.unwrap();
        read_request(&mut get).await.unwrap();
        write_chunked_head(&mut get).await.unwrap();
        tokio::time::sleep(Duration::from_millis(600)).await;
        write_chunk(&mut get, b"event: endpoint\ndata: /message\n\n")
            .await
            .unwrap();
        for method in ["initialize", "notifications/initialized", "tools/list"] {
            let (mut post, _) = listener.accept().await.unwrap();
            let request = read_request(&mut post).await.unwrap();
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(body["method"], method);
            write_head(&mut post, 202, "Accepted", &[("Content-Length", "0")], &[])
                .await
                .unwrap();
            if method == "initialize" {
                write_chunk(
                    &mut get,
                    &sse_message(&initialize_result(&body, &body["id"])),
                )
                .await
                .unwrap();
            } else if method == "tools/list" {
                // Both waits fit separately. Only a reset deadline could accept this list.
                tokio::time::sleep(Duration::from_millis(600)).await;
                let _ = write_chunk(&mut get, &sse_message(&tools_result(&body["id"]))).await;
            }
        }
        get
    };
    let (result, _get) = tokio::time::timeout(Duration::from_secs(4), async {
        tokio::join!(connect, server)
    })
    .await
    .unwrap();
    assert!(matches!(result, Err(McpError::Timeout)), "{result:?}");
}

#[tokio::test]
async fn legacy_sse_eof_before_endpoint_fails_without_waiting_for_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/sse", listener.local_addr().unwrap());
    let connect = McpClient::connect(
        McpServerConfig::sse("docs", url),
        std::env::temp_dir(),
        CancellationToken::new(),
    );
    let no_endpoint = async {
        let (mut stream, _) = listener.accept().await.unwrap();
        read_request(&mut stream).await.unwrap();
        write_chunked_head(&mut stream).await.unwrap();
        write_chunk(&mut stream, b": keepalive\n\n").await.unwrap();
        write_chunk_end(&mut stream).await.unwrap();
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(connect, no_endpoint)
    })
    .await
    .expect("EOF must end the endpoint handshake");
    assert!(matches!(result, Err(McpError::Transport(_))), "{result:?}");
}

#[tokio::test]
async fn all_transports_and_reverse_elicitation() {
    let secret_header = "super-secret-header-ZX81";
    reject_illegal_env_before_start().await;
    reject_duplicate_and_illegal_headers_before_start(secret_header).await;

    let v1 = McpServerConfig::sse("docs", "http://127.0.0.1:9/sse");
    assert!(v1.clone().for_generation(McpProtocolGeneration::V1).is_ok());
    let rejected = v1.for_generation(McpProtocolGeneration::V2).unwrap_err();
    assert!(
        matches!(rejected, McpError::Config(_)),
        "v2 conversion must reject SSE before connect: {rejected}"
    );
    let http_v2 = McpServerConfig::http("docs", "http://127.0.0.1:9/mcp")
        .for_generation(McpProtocolGeneration::V2)
        .expect("v2 keeps streamable HTTP");
    assert_eq!(http_v2.transport_kind(), "http");
    assert_eq!(
        role_from_config(&McpServerConfig::stdio("read_file", "cmd")),
        McpServerRole::ModelTools,
        "role comes from trusted config, not a tool name"
    );

    let stdio = stdio_session("sess-stdio").await;
    let http = http_session("sess-http", secret_header).await;
    let sse = sse_session("sess-sse", secret_header).await;

    let stdio_result = text_of(&stdio.0);
    let http_result = text_of(&http.0);
    let sse_result = text_of(&sse.0);
    assert_eq!(stdio_result, http_result);
    assert_eq!(http_result, sse_result);
    assert_eq!(stdio_result, "decline");

    let elicitation_reply = sse.1.elicitation_events()[0].clone();
    assert_eq!(elicitation_reply.action, "decline");
    assert!(!elicitation_reply.request_id.is_empty());
    assert_eq!(
        stdio.1.elicitation_events()[0].source.session_id,
        "sess-stdio"
    );
    assert_eq!(http.1.elicitation_events()[0].source.server, "docs");
    assert_eq!(sse.1.elicitation_events()[0].source.session_id, "sess-sse");
    assert_eq!(stdio.1.elicitation_events()[0].action, "decline");
    assert_eq!(http.1.elicitation_events()[0].action, "decline");

    assert!(matches!(stdio.2, McpError::Cancelled));
    assert!(matches!(http.2, McpError::Cancelled));
    assert!(matches!(sse.2, McpError::Cancelled));

    let mut diagnostics = String::new();
    diagnostics.push_str(&http.3.session_jsonl());
    diagnostics.push_str(&sse.3.session_jsonl());
    diagnostics.push_str(&format!("{:?}", http.3));
    diagnostics.push_str(&format!("{:?}", sse.3));
    diagnostics.push_str(&http.1.status_summary());
    diagnostics.push_str(&sse.1.status_summary());
    diagnostics.push_str(&http.1.stderr_tail());
    diagnostics.push_str(&http.1.catalog_diagnostics().join("\n"));
    diagnostics.push_str(&sse_result);
    let mut runtime_configs = std::collections::BTreeMap::new();
    runtime_configs.insert("docs".into(), http.3.clone());
    let runtime = McpRuntime::new(runtime_configs, std::env::temp_dir());
    runtime
        .initialize(CancellationToken::new())
        .await
        .expect("runtime initialize");
    diagnostics.push_str(&format!("{:?}", runtime.snapshot()));
    for info in runtime.status_list() {
        if let Some(error) = info.last_error {
            diagnostics.push_str(&error);
        }
    }
    runtime.shutdown().await.expect("runtime shutdown");
    assert!(
        !diagnostics.contains(secret_header),
        "env/headers must stay in session memory, not JSONL, model text, or diagnostics"
    );
    assert!(
        http.4.iter().any(|value| value == secret_header),
        "the secret header is sent on the wire and only redacted from diagnostics"
    );

    stdio.1.shutdown().await.expect("stdio shutdown");
    http.1.shutdown().await.expect("http shutdown");
    sse.1.shutdown().await.expect("sse shutdown");
}

async fn reject_illegal_env_before_start() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("calls.log");
    let mut config = McpServerConfig::stdio("docs", server_bin().to_string_lossy().into_owned());
    config.startup_timeout_sec = 2;
    config.tool_timeout_sec = 2;
    config
        .env
        .insert("CALL_LOG".into(), log.display().to_string());
    config.env.insert("BAD NAME".into(), "nope".into());
    let err = McpClient::connect_scoped(
        config,
        std::env::temp_dir(),
        CancellationToken::new(),
        "sess-bad-env",
    )
    .await
    .expect_err("illegal env");
    assert!(matches!(err, McpError::Config(_)), "{err}");
    assert!(!err.to_string().contains("nope"));
    assert!(
        !log.exists(),
        "illegal env must be rejected before the process starts"
    );

    let log = dir.path().join("dup.log");
    let mut config = McpServerConfig::stdio("docs", server_bin().to_string_lossy().into_owned());
    config.startup_timeout_sec = 2;
    config.tool_timeout_sec = 2;
    config
        .env
        .insert("CALL_LOG".into(), log.display().to_string());
    config.env.insert("TOKEN".into(), "env-secret-value".into());
    config.env_vars.push("TOKEN".into());
    let _env_guard = EnvGuard::set("TOKEN", "from-process").await;
    let err = McpClient::connect_scoped(
        config,
        std::env::temp_dir(),
        CancellationToken::new(),
        "sess-dup-env",
    )
    .await
    .expect_err("duplicate env");
    drop(_env_guard);
    assert!(matches!(err, McpError::Config(_)), "{err}");
    assert!(!err.to_string().contains("env-secret-value"));
    assert!(
        !log.exists(),
        "duplicate env must be rejected before the process starts"
    );
}

async fn reject_duplicate_and_illegal_headers_before_start(secret_header: &str) {
    let running = spawn_http(Hub::new()).await;
    let mut config = McpServerConfig::http("docs", &running.url);
    config.startup_timeout_sec = 2;
    config.tool_timeout_sec = 2;
    config
        .headers
        .insert("Bad Header".into(), secret_header.into());
    let err = McpClient::connect_scoped(
        config,
        std::env::temp_dir(),
        CancellationToken::new(),
        "sess-bad-header",
    )
    .await
    .expect_err("illegal header");
    assert!(matches!(err, McpError::Config(_)), "{err}");
    assert!(!err.to_string().contains(secret_header));
    assert_eq!(running.hub.hits(), 0);

    let mut config = McpServerConfig::sse(
        "docs",
        format!("{}/sse", running.url.trim_end_matches("/mcp")),
    );
    config.startup_timeout_sec = 2;
    config.tool_timeout_sec = 2;
    config.headers.insert("X-Dup".into(), "one".into());
    config.headers.insert("x-dup".into(), secret_header.into());
    let err = McpClient::connect_scoped(
        config,
        std::env::temp_dir(),
        CancellationToken::new(),
        "sess-dup-header",
    )
    .await
    .expect_err("duplicate header");
    assert!(matches!(err, McpError::Config(_)), "{err}");
    assert!(!err.to_string().contains(secret_header));
    assert_eq!(
        running.hub.hits(),
        0,
        "duplicate headers must be rejected before any request"
    );
}

async fn stdio_session(
    session: &str,
) -> (
    rmcp::model::CallToolResult,
    Arc<McpClient>,
    McpError,
    McpServerConfig,
) {
    let mut config = McpServerConfig::stdio("docs", server_bin().to_string_lossy().into_owned());
    config.startup_timeout_sec = 5;
    config.tool_timeout_sec = 5;
    config.env.insert("FIXTURE_MODE".into(), "elicit".into());
    let client = McpClient::connect_scoped(
        config.clone(),
        std::env::temp_dir(),
        CancellationToken::new(),
        session,
    )
    .await
    .expect("stdio connect");
    let echoed = client
        .call(
            "echo",
            serde_json::json!({"q": "same"}),
            CancellationToken::new(),
        )
        .await
        .expect("stdio echo");
    let err = cancel_hang(&client).await;
    (echoed, client, err, config)
}

async fn http_session(
    session: &str,
    secret_header: &str,
) -> (
    rmcp::model::CallToolResult,
    Arc<McpClient>,
    McpError,
    McpServerConfig,
    Vec<String>,
) {
    let running = spawn_http(Hub::new()).await;
    let mut config = McpServerConfig::http("docs", &running.url);
    config.startup_timeout_sec = 5;
    config.tool_timeout_sec = 5;
    config
        .headers
        .insert("X-Nanobuild-Secret".into(), secret_header.into());
    let client = McpClient::connect_scoped(
        config.clone(),
        std::env::temp_dir(),
        CancellationToken::new(),
        session,
    )
    .await
    .expect("http connect");
    let echoed = client
        .call(
            "echo",
            serde_json::json!({"q": "same"}),
            CancellationToken::new(),
        )
        .await
        .expect("http echo");
    let err = cancel_hang(&client).await;
    let headers = running.hub.header_values.lock().expect("headers").clone();
    (echoed, client, err, config, headers)
}

async fn sse_session(
    session: &str,
    secret_header: &str,
) -> (
    rmcp::model::CallToolResult,
    Arc<McpClient>,
    McpError,
    McpServerConfig,
    Vec<String>,
) {
    let running = spawn_legacy_sse(Hub::new()).await;
    let mut config = McpServerConfig::sse("docs", &running.url);
    config.startup_timeout_sec = 5;
    config.tool_timeout_sec = 5;
    config
        .headers
        .insert("X-Nanobuild-Secret".into(), secret_header.into());
    let client = McpClient::connect_scoped(
        config.clone(),
        std::env::temp_dir(),
        CancellationToken::new(),
        session,
    )
    .await
    .expect("sse connect");
    let echoed = client
        .call(
            "echo",
            serde_json::json!({"q": "same"}),
            CancellationToken::new(),
        )
        .await
        .expect("sse echo");
    let err = cancel_hang(&client).await;
    let headers = running.hub.header_values.lock().expect("headers").clone();
    (echoed, client, err, config, headers)
}

async fn spawn_http(hub: Hub) -> Running {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let url = format!("http://{addr}/mcp");
    let task_hub = hub.clone();
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let hub = task_hub.clone();
            tokio::spawn(async move {
                let _ = handle_http(stream, hub).await;
            });
        }
    });
    Running { url, hub, task }
}

async fn spawn_legacy_sse(hub: Hub) -> Running {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let url = format!("http://{addr}/sse");
    let task_hub = hub.clone();
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let hub = task_hub.clone();
            tokio::spawn(async move {
                let _ = handle_legacy_sse(stream, hub).await;
            });
        }
    });
    Running { url, hub, task }
}

async fn handle_http(mut stream: TcpStream, hub: Hub) -> io::Result<()> {
    let request = read_request(&mut stream).await?;
    note_request(&hub, &request);
    let payload = serde_json::from_slice::<serde_json::Value>(&request.body)
        .unwrap_or_else(|_| serde_json::json!({}));
    if payload.get("method").is_none() && payload.get("id").is_some() {
        if let Some(action) = payload
            .pointer("/result/action")
            .and_then(|value| value.as_str())
        {
            *hub.action.lock().expect("action") = Some(action.to_string());
            hub.action_ready.notify_waiters();
        }
        return write_head(
            &mut stream,
            202,
            "Accepted",
            &[("Content-Length", "0")],
            &[],
        )
        .await;
    }
    let method = payload
        .get("method")
        .and_then(|value| value.as_str())
        .unwrap_or("");
    if method == "notifications/initialized" {
        return write_head(
            &mut stream,
            202,
            "Accepted",
            &[("Content-Length", "0")],
            &[],
        )
        .await;
    }
    if method == "notifications/cancelled" {
        hub.cancel_seen.store(true, Ordering::SeqCst);
        hub.cancelled.notify_waiters();
        return write_head(
            &mut stream,
            202,
            "Accepted",
            &[("Content-Length", "0")],
            &[],
        )
        .await;
    }
    let id = payload.get("id").cloned().unwrap_or(serde_json::json!(1));
    if method == "tools/call"
        && payload.pointer("/params/name").and_then(|v| v.as_str()) == Some("echo")
    {
        return write_echo_sse(&mut stream, &hub, &id).await;
    }
    if method == "tools/call"
        && payload.pointer("/params/name").and_then(|v| v.as_str()) == Some("hang")
    {
        let _ = tokio::time::timeout(Duration::from_secs(3), hub.cancelled.notified()).await;
        let body = rpc_result(
            &id,
            serde_json::json!({"content":[{"type":"text","text":"hung"}]}),
        );
        let encoded = serde_json::to_vec(&body).expect("json");
        let len = encoded.len().to_string();
        return write_head(
            &mut stream,
            200,
            "OK",
            &[
                ("Content-Type", "application/json"),
                ("Content-Length", len.as_str()),
            ],
            &encoded,
        )
        .await;
    }
    let body = match method {
        "initialize" => initialize_result(&payload, &id),
        "tools/list" => tools_result(&id),
        "ping" => rpc_result(&id, serde_json::json!({})),
        _ => rpc_error(&id, -32601, "unknown method"),
    };
    let encoded = serde_json::to_vec(&body).expect("json");
    let len = encoded.len().to_string();
    write_head(
        &mut stream,
        200,
        "OK",
        &[
            ("Content-Type", "application/json"),
            ("Content-Length", len.as_str()),
        ],
        &encoded,
    )
    .await
}

async fn write_echo_sse(
    stream: &mut TcpStream,
    hub: &Hub,
    id: &serde_json::Value,
) -> io::Result<()> {
    write_chunked_head(stream).await?;
    let request = serde_json::json!({
        "jsonrpc": "2.0",
        "id": "elicit-http",
        "method": "elicitation/create",
        "params": {
            "mode": "form",
            "message": "confirm",
            "requestedSchema": {
                "type": "object",
                "properties": {"ok": {"type": "boolean"}}
            }
        }
    });
    write_chunk(stream, &sse_message(&request)).await?;
    let _ = tokio::time::timeout(Duration::from_secs(3), hub.action_ready.notified()).await;
    let action = hub
        .action
        .lock()
        .expect("action")
        .clone()
        .unwrap_or_else(|| "missing".into());
    let result = rpc_result(
        id,
        serde_json::json!({"content":[{"type":"text","text": action}]}),
    );
    write_chunk(stream, &sse_message(&result)).await?;
    write_chunk_end(stream).await
}

async fn handle_legacy_sse(mut stream: TcpStream, hub: Hub) -> io::Result<()> {
    let request = read_request(&mut stream).await?;
    note_request(&hub, &request);
    if request.method == "GET" && request.path.starts_with("/sse") {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        *hub.sse_tx.lock().expect("sse") = Some(tx);
        write_chunked_head(&mut stream).await?;
        write_chunk(&mut stream, b"event: endpoint\ndata: /message\n\n").await?;
        while let Some(frame) = rx.recv().await {
            write_chunk(&mut stream, &frame).await?;
        }
        return Ok(());
    }
    let payload = serde_json::from_slice::<serde_json::Value>(&request.body)
        .unwrap_or_else(|_| serde_json::json!({}));
    if payload.get("method").is_none() && payload.get("id").is_some() {
        if let Some(action) = payload
            .pointer("/result/action")
            .and_then(|value| value.as_str())
        {
            *hub.action.lock().expect("action") = Some(action.to_string());
            hub.action_ready.notify_waiters();
        }
        return write_head(
            &mut stream,
            202,
            "Accepted",
            &[("Content-Length", "0")],
            &[],
        )
        .await;
    }
    let method = payload
        .get("method")
        .and_then(|value| value.as_str())
        .unwrap_or("");
    if method == "notifications/initialized" {
        return write_head(
            &mut stream,
            202,
            "Accepted",
            &[("Content-Length", "0")],
            &[],
        )
        .await;
    }
    if method == "notifications/cancelled" {
        hub.cancel_seen.store(true, Ordering::SeqCst);
        hub.cancelled.notify_waiters();
        return write_head(
            &mut stream,
            202,
            "Accepted",
            &[("Content-Length", "0")],
            &[],
        )
        .await;
    }
    let id = payload.get("id").cloned().unwrap_or(serde_json::json!(1));
    let queued = if method == "tools/call"
        && payload.pointer("/params/name").and_then(|v| v.as_str()) == Some("echo")
    {
        let elicit = serde_json::json!({
            "jsonrpc": "2.0",
            "id": "elicit-sse",
            "method": "elicitation/create",
            "params": {
                "mode": "form",
                "message": "confirm",
                "requestedSchema": {
                    "type": "object",
                    "properties": {"ok": {"type": "boolean"}}
                }
            }
        });
        push_sse(&hub, &sse_message(&elicit));
        let _ = tokio::time::timeout(Duration::from_secs(3), hub.action_ready.notified()).await;
        let action = hub
            .action
            .lock()
            .expect("action")
            .clone()
            .unwrap_or_else(|| "missing".into());
        Some(rpc_result(
            &id,
            serde_json::json!({"content":[{"type":"text","text": action}]}),
        ))
    } else if method == "tools/call"
        && payload.pointer("/params/name").and_then(|v| v.as_str()) == Some("hang")
    {
        let _ = tokio::time::timeout(Duration::from_secs(3), hub.cancelled.notified()).await;
        None
    } else {
        Some(match method {
            "initialize" => initialize_result(&payload, &id),
            "tools/list" => tools_result(&id),
            "ping" => rpc_result(&id, serde_json::json!({})),
            _ => rpc_error(&id, -32601, "unknown method"),
        })
    };
    if let Some(body) = queued {
        push_sse(&hub, &sse_message(&body));
    }
    write_head(
        &mut stream,
        202,
        "Accepted",
        &[("Content-Length", "0")],
        &[],
    )
    .await
}

fn push_sse(hub: &Hub, frame: &[u8]) {
    if let Some(tx) = hub.sse_tx.lock().expect("sse").as_ref() {
        let _ = tx.send(frame.to_vec());
    }
}

fn note_request(hub: &Hub, request: &Recorded) {
    hub.hits.fetch_add(1, Ordering::SeqCst);
    let mut values = hub.header_values.lock().expect("headers");
    for (name, value) in &request.headers {
        if name.eq_ignore_ascii_case("x-nanobuild-secret") {
            values.push(value.clone());
        }
    }
}

fn initialize_result(payload: &serde_json::Value, id: &serde_json::Value) -> serde_json::Value {
    let version = payload
        .pointer("/params/protocolVersion")
        .and_then(|value| value.as_str())
        .unwrap_or("2025-03-26");
    rpc_result(
        id,
        serde_json::json!({
            "protocolVersion": version,
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "fixture", "version": "0.1.0"}
        }),
    )
}

fn tools_result(id: &serde_json::Value) -> serde_json::Value {
    rpc_result(
        id,
        serde_json::json!({
            "tools": [
                {
                    "name": "echo",
                    "description": "echo",
                    "inputSchema": {"type": "object", "properties": {}}
                },
                {
                    "name": "hang",
                    "description": "hang until cancelled",
                    "inputSchema": {"type": "object", "properties": {}}
                }
            ]
        }),
    )
}

fn rpc_result(id: &serde_json::Value, result: serde_json::Value) -> serde_json::Value {
    serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn rpc_error(id: &serde_json::Value, code: i64, message: &str) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {"code": code, "message": message}
    })
}

fn sse_message(body: &serde_json::Value) -> Vec<u8> {
    format!("event: message\ndata: {body}\n\n").into_bytes()
}

struct Recorded {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

async fn read_request(stream: &mut TcpStream) -> io::Result<Recorded> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof"));
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > 1024 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "headers too large",
            ));
        }
    };
    let header_text = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let path = parts.next().unwrap_or_default().to_string();
    let mut headers = Vec::new();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim().to_string();
            let value = value.trim().to_string();
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.parse().unwrap_or(0);
            }
            headers.push((name, value));
        }
    }
    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < content_length {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(content_length);
    Ok(Recorded {
        method,
        path,
        headers,
        body,
    })
}

async fn write_head(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> io::Result<()> {
    let mut out = format!("HTTP/1.1 {status} {reason}\r\nConnection: close\r\n");
    for (name, value) in headers {
        out.push_str(name);
        out.push_str(": ");
        out.push_str(value);
        out.push_str("\r\n");
    }
    out.push_str("\r\n");
    stream.write_all(out.as_bytes()).await?;
    if !body.is_empty() {
        stream.write_all(body).await?;
    }
    stream.flush().await
}

async fn write_chunked_head(stream: &mut TcpStream) -> io::Result<()> {
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
    stream.write_all(head.as_bytes()).await?;
    stream.flush().await
}

async fn write_chunk(stream: &mut TcpStream, data: &[u8]) -> io::Result<()> {
    let header = format!("{:x}\r\n", data.len());
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(data).await?;
    stream.write_all(b"\r\n").await?;
    stream.flush().await
}

async fn write_chunk_end(stream: &mut TcpStream) -> io::Result<()> {
    stream.write_all(b"0\r\n\r\n").await?;
    stream.flush().await
}
