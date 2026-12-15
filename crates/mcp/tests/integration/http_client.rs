use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mcp::{resolve_http_config, McpClient, McpError, McpServerConfig, MAX_RPC_MESSAGE_BYTES};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

struct EnvGuard {
    _lock: tokio::sync::MutexGuard<'static, ()>,
    entries: Vec<(String, Option<String>)>,
}

impl EnvGuard {
    async fn set_all(pairs: &[(&str, &str)]) -> Self {
        let lock = crate::ENV_LOCK.lock().await;
        let mut entries = Vec::with_capacity(pairs.len());
        for &(key, value) in pairs {
            entries.push((key.to_string(), std::env::var(key).ok()));
            std::env::set_var(key, value);
        }
        Self {
            _lock: lock,
            entries,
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

#[test]
fn resolve_http_config_redacts_secrets_from_debug() {
    // tests/http_client.rs：不改宿主环境，lookup 显式注入。
    let raw: mcp::McpServerConfig = toml::from_str(
        "url='https://example.test/mcp?token=query-secret'\nheaders={ 'X-Api-Key' = 'header-secret' }\nbearer_token_env_var='DOCS_TOKEN'",
    )
    .unwrap();
    let resolved = mcp::resolve_http_config(&raw, |key| {
        (key == "DOCS_TOKEN").then(|| "fixture-secret".to_owned())
    })
    .unwrap();
    let debug = format!("{resolved:?}");
    assert!(!debug.contains("fixture-secret"));
    assert!(!debug.contains("query-secret"));
    assert!(!debug.contains("header-secret"));
    assert!(!debug.contains("example.test"));
    assert!(debug.contains("http"));
    assert!(debug.contains("credentials_configured"));
}

#[test]
fn resolve_http_config_rejects_non_loopback_http_and_userinfo() {
    let missing = resolve_http_config(
        &McpServerConfig::http("docs", "https://example.test/mcp"),
        |_| None,
    );
    assert!(missing.is_ok());

    let no_token = McpServerConfig::http("docs", "https://example.test/mcp");
    let mut needs_token = no_token.clone();
    needs_token.bearer_token_env_var = Some("DOCS_TOKEN".into());
    let err = resolve_http_config(&needs_token, |_| None).unwrap_err();
    assert!(matches!(err, McpError::Config(_)), "{err:?}");

    let err = resolve_http_config(
        &McpServerConfig::http("docs", "http://example.test/mcp"),
        |_| None,
    )
    .unwrap_err();
    assert!(matches!(err, McpError::Config(_)), "{err:?}");

    let loopback = resolve_http_config(
        &McpServerConfig::http("docs", "http://127.0.0.1:9/mcp"),
        |_| None,
    );
    assert!(loopback.is_ok(), "{loopback:?}");

    let err = resolve_http_config(
        &McpServerConfig::http("docs", "https://user:pass@example.test/mcp"),
        |_| None,
    )
    .unwrap_err();
    assert!(matches!(err, McpError::Config(_)), "{err:?}");
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FixtureMode {
    Json,
    Sse,
    Unauthorized,
    UnauthorizedList,
    Forbidden,
    Redirect,
    OversizedJson,
    OversizedSse,
    Disconnect,
    DyingGet,
}

#[derive(Clone, Debug)]
struct RecordedRequest {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

#[derive(Clone)]
struct FixtureState {
    mode: FixtureMode,
    location: Option<String>,
    recorded: Arc<Mutex<Vec<RecordedRequest>>>,
    hits: Arc<AtomicUsize>,
}

impl FixtureState {
    fn new(mode: FixtureMode) -> Self {
        Self {
            mode,
            location: None,
            recorded: Arc::new(Mutex::new(Vec::new())),
            hits: Arc::new(AtomicUsize::new(0)),
        }
    }
}

struct RunningFixture {
    url: String,
    state: FixtureState,
    task: tokio::task::JoinHandle<()>,
}

impl RunningFixture {
    async fn spawn(mode: FixtureMode) -> Self {
        spawn_fixture(FixtureState::new(mode)).await
    }

    fn recorded(&self) -> Vec<RecordedRequest> {
        self.state.recorded.lock().expect("recorded").clone()
    }

    fn hits(&self) -> usize {
        self.state.hits.load(Ordering::SeqCst)
    }
}

impl Drop for RunningFixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn spawn_fixture(state: FixtureState) -> RunningFixture {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let url = format!("http://{addr}/mcp");
    let serve_state = state.clone();
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let state = serve_state.clone();
            tokio::spawn(async move {
                let _ = handle_connection(stream, state).await;
            });
        }
    });
    RunningFixture { url, state, task }
}

async fn handle_connection(mut stream: TcpStream, state: FixtureState) -> io::Result<()> {
    let request = read_http_request(&mut stream).await?;
    state.hits.fetch_add(1, Ordering::SeqCst);
    state
        .recorded
        .lock()
        .expect("recorded")
        .push(request.clone());
    match state.mode {
        FixtureMode::Unauthorized => write_unauthorized(&mut stream).await,
        FixtureMode::UnauthorizedList => {
            if rpc_method(&request) == "tools/list" {
                write_unauthorized(&mut stream).await
            } else {
                write_mcp_response(&mut stream, &request, false, None).await
            }
        }
        FixtureMode::Forbidden => {
            write_response(
                &mut stream,
                403,
                "Forbidden",
                &[("Content-Length", "0")],
                b"",
            )
            .await
        }
        FixtureMode::Redirect => {
            let location = state.location.expect("redirect location");
            write_response(
                &mut stream,
                302,
                "Found",
                &[("Location", location.as_str()), ("Content-Length", "0")],
                b"",
            )
            .await
        }
        FixtureMode::Disconnect => {
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 512\r\nConnection: close\r\n\r\n{")
                .await?;
            stream.shutdown().await
        }
        FixtureMode::OversizedJson => write_oversized_json(&mut stream, &request).await,
        FixtureMode::OversizedSse => write_oversized_sse(&mut stream, &request).await,
        FixtureMode::DyingGet => {
            if request.method == "GET" {
                write_response(
                    &mut stream,
                    200,
                    "OK",
                    &[("Content-Type", "text/event-stream")],
                    b": ping\n\n",
                )
                .await?;
                stream.shutdown().await
            } else {
                write_mcp_response(&mut stream, &request, false, Some("dying-session")).await
            }
        }
        FixtureMode::Json => write_mcp_response(&mut stream, &request, false, None).await,
        FixtureMode::Sse => write_mcp_response(&mut stream, &request, true, None).await,
    }
}

async fn write_unauthorized(stream: &mut TcpStream) -> io::Result<()> {
    write_response(
        stream,
        401,
        "Unauthorized",
        &[
            ("WWW-Authenticate", r#"Bearer realm="mcp""#),
            ("Content-Length", "0"),
        ],
        b"",
    )
    .await
}

fn rpc_method(request: &RecordedRequest) -> String {
    serde_json::from_slice::<serde_json::Value>(&request.body)
        .ok()
        .and_then(|payload| {
            payload
                .get("method")
                .and_then(|value| value.as_str())
                .map(str::to_owned)
        })
        .unwrap_or_default()
}

async fn write_oversized_json(stream: &mut TcpStream, request: &RecordedRequest) -> io::Result<()> {
    if request.method == "GET" {
        return write_response(
            stream,
            405,
            "Method Not Allowed",
            &[("Content-Length", "0")],
            b"",
        )
        .await;
    }
    let pad = MAX_RPC_MESSAGE_BYTES.saturating_add(64);
    let mut body = Vec::with_capacity(pad + 64);
    body.extend_from_slice(br#"{"jsonrpc":"2.0","id":1,"result":{"pad":""#);
    body.resize(body.len() + pad, b'A');
    body.extend_from_slice(br#""}}"#);
    let length = body.len().to_string();
    write_response(
        stream,
        200,
        "OK",
        &[
            ("Content-Type", "application/json"),
            ("Content-Length", length.as_str()),
        ],
        &body,
    )
    .await
}

async fn write_oversized_sse(stream: &mut TcpStream, request: &RecordedRequest) -> io::Result<()> {
    if request.method == "GET" {
        return write_response(
            stream,
            405,
            "Method Not Allowed",
            &[("Content-Length", "0")],
            b"",
        )
        .await;
    }
    let pad = MAX_RPC_MESSAGE_BYTES.saturating_add(64);
    let mut event = Vec::with_capacity(pad + 96);
    event.extend_from_slice(b"data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"pad\":\"");
    event.resize(event.len() + pad, b'A');
    event.extend_from_slice(b"\"}}\n\n");
    write_response(
        stream,
        200,
        "OK",
        &[("Content-Type", "text/event-stream")],
        &event,
    )
    .await
}

async fn write_mcp_response(
    stream: &mut TcpStream,
    request: &RecordedRequest,
    sse: bool,
    session_id: Option<&str>,
) -> io::Result<()> {
    if request.method == "GET" || request.method == "DELETE" {
        return write_response(
            stream,
            405,
            "Method Not Allowed",
            &[("Content-Length", "0")],
            b"",
        )
        .await;
    }
    let payload: serde_json::Value =
        serde_json::from_slice(&request.body).unwrap_or(serde_json::json!({}));
    let method = payload
        .get("method")
        .and_then(|value| value.as_str())
        .unwrap_or("");
    if method == "notifications/initialized" {
        return write_response(stream, 202, "Accepted", &[("Content-Length", "0")], b"").await;
    }
    let id = payload.get("id").cloned().unwrap_or(serde_json::json!(1));
    let body = match method {
        "initialize" => {
            let version = payload
                .pointer("/params/protocolVersion")
                .and_then(|value| value.as_str())
                .unwrap_or("2025-11-25");
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": version,
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "fixture", "version": "0.1.0" }
                }
            })
        }
        "tools/list" => {
            let cursor = payload
                .pointer("/params/cursor")
                .and_then(|value| value.as_str());
            match cursor {
                None => serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "tools": [{
                            "name": "echo",
                            "description": "echo arguments",
                            "inputSchema": { "type": "object", "properties": {} }
                        }],
                        "nextCursor": "p2"
                    }
                }),
                Some("p2") => serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "tools": [{
                            "name": "fail",
                            "description": "return isError",
                            "inputSchema": { "type": "object", "properties": {} }
                        }]
                    }
                }),
                _ => serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "tools": [] }
                }),
            }
        }
        "tools/call" => {
            let name = payload
                .pointer("/params/name")
                .and_then(|value| value.as_str())
                .unwrap_or("");
            match name {
                "echo" => {
                    let args = payload
                        .pointer("/params/arguments")
                        .cloned()
                        .unwrap_or(serde_json::json!({}));
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{ "type": "text", "text": args.to_string() }]
                        }
                    })
                }
                "fail" => serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "isError": true,
                        "content": [{ "type": "text", "text": "fail" }]
                    }
                }),
                other => serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32601, "message": format!("unknown tool {other}") }
                }),
            }
        }
        _ => serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": format!("unknown method {method}") }
        }),
    };
    let encoded = serde_json::to_vec(&body).expect("json");
    if sse {
        let mut event = b"event: message\ndata: ".to_vec();
        event.extend_from_slice(&encoded);
        event.extend_from_slice(b"\n\n");
        write_response(
            stream,
            200,
            "OK",
            &[("Content-Type", "text/event-stream")],
            &event,
        )
        .await
    } else {
        let length = encoded.len().to_string();
        let mut headers = vec![
            ("Content-Type", "application/json"),
            ("Content-Length", length.as_str()),
        ];
        if let Some(session_id) = session_id {
            headers.push(("Mcp-Session-Id", session_id));
        }
        write_response(stream, 200, "OK", &headers, &encoded).await
    }
}

async fn write_response(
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

async fn read_http_request(stream: &mut TcpStream) -> io::Result<RecordedRequest> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 2048];
    let header_end = loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof"));
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_subsequence(&buf, b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > 1024 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "headers too large",
            ));
        }
    };
    let header_bytes = buf[..header_end].to_vec();
    let mut body = buf[header_end + 4..].to_vec();
    let header_text = String::from_utf8_lossy(&header_bytes);
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let path = parts.next().unwrap_or_default().to_string();
    let mut headers = Vec::new();
    let mut content_length = 0usize;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim().to_string();
            let value = value.trim().to_string();
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.parse().unwrap_or(0);
            }
            headers.push((name, value));
        }
    }
    while body.len() < content_length {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(content_length);
    Ok(RecordedRequest {
        method,
        path,
        headers,
        body,
    })
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn http_config(url: &str) -> McpServerConfig {
    let mut config = McpServerConfig::http("docs", url);
    config.startup_timeout_sec = 5;
    config.tool_timeout_sec = 5;
    config
}

async fn connect(config: McpServerConfig) -> Result<std::sync::Arc<McpClient>, McpError> {
    McpClient::connect(config, std::env::temp_dir(), CancellationToken::new()).await
}

fn header_value<'a>(request: &'a RecordedRequest, name: &str) -> Option<&'a str> {
    request
        .headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

#[tokio::test]
async fn initialize_lists_pages_and_calls_over_json() {
    let fixture = RunningFixture::spawn(FixtureMode::Json).await;
    let client = connect(http_config(&fixture.url))
        .await
        .expect("connect json");
    let tools = client.registrations().expect("registrations");
    let names: Vec<_> = tools
        .iter()
        .map(|tool| tool.tool.id().to_string())
        .collect();
    assert_eq!(names, vec!["docs__echo", "docs__fail"]);
    let echo = client
        .call(
            "echo",
            serde_json::json!({"q": "hi"}),
            CancellationToken::new(),
        )
        .await
        .expect("echo");
    let echo_text = echo
        .content
        .iter()
        .filter_map(|block| block.as_text().map(|text| text.text.as_str()))
        .collect::<String>();
    assert!(echo_text.contains("hi"));
    client.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn initialize_lists_pages_and_calls_over_sse() {
    let fixture = RunningFixture::spawn(FixtureMode::Sse).await;
    let client = connect(http_config(&fixture.url))
        .await
        .expect("connect sse");
    let tools = client.registrations().expect("registrations");
    assert_eq!(tools.len(), 2);
    let echo = client
        .call(
            "echo",
            serde_json::json!({"via": "sse"}),
            CancellationToken::new(),
        )
        .await
        .expect("echo");
    let echo_text = echo
        .content
        .iter()
        .filter_map(|block| block.as_text().map(|text| text.text.as_str()))
        .collect::<String>();
    assert!(echo_text.contains("sse"));
    client.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn token_reaches_target_and_host_secret_is_not_sent() {
    let fixture = RunningFixture::spawn(FixtureMode::Json).await;
    let token_key = format!("TANDRIO_MCP_HTTP_TOKEN_{}", std::process::id());
    let _env_guard = EnvGuard::set_all(&[
        (&token_key, "fixture-secret"),
        ("SAMPLER_SECRET", "sampler-secret-value"),
    ])
    .await;
    let mut config = http_config(&fixture.url);
    config.bearer_token_env_var = Some(token_key.clone());
    config.headers.insert("X-Tenant".into(), "acme".into());
    let client = connect(config).await.expect("connect with token");
    client.shutdown().await.expect("shutdown");
    drop(_env_guard);

    let recorded = fixture.recorded();
    assert!(!recorded.is_empty());
    assert!(recorded.iter().any(|request| {
        header_value(request, "authorization") == Some("Bearer fixture-secret")
    }));
    assert!(recorded
        .iter()
        .any(|request| header_value(request, "x-tenant") == Some("acme")));
    for request in &recorded {
        assert!(
            header_value(request, "authorization") != Some("Bearer sampler-secret-value"),
            "sampler secret must not be sent as authorization"
        );
        for (name, value) in &request.headers {
            assert!(
                !value.contains("sampler-secret-value"),
                "leaked sampler secret via {name}"
            );
        }
        assert!(!request.path.contains("sampler-secret-value"));
        assert!(!String::from_utf8_lossy(&request.body).contains("sampler-secret-value"));
    }
}

#[tokio::test]
async fn public_server_without_token_can_connect() {
    let fixture = RunningFixture::spawn(FixtureMode::Json).await;
    let client = connect(http_config(&fixture.url))
        .await
        .expect("public connect");
    for request in fixture.recorded() {
        assert!(header_value(&request, "authorization").is_none());
    }
    client.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn unauthorized_is_auth_required_without_retry() {
    let fixture = RunningFixture::spawn(FixtureMode::Unauthorized).await;
    let err = connect(http_config(&fixture.url)).await.expect_err("401");
    assert!(matches!(err, McpError::AuthRequired(_)), "{err:?}");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(fixture.hits(), 1, "401 must not be retried");
}

#[tokio::test]
async fn tools_list_401_is_auth_required() {
    let fixture = RunningFixture::spawn(FixtureMode::UnauthorizedList).await;
    let err = connect(http_config(&fixture.url))
        .await
        .expect_err("tools/list 401");
    assert!(
        matches!(err, McpError::AuthRequired(_)),
        "tools/list 401 must be AuthRequired, got {err:?}"
    );
}

#[tokio::test]
async fn forbidden_is_not_login_required() {
    let fixture = RunningFixture::spawn(FixtureMode::Forbidden).await;
    let err = connect(http_config(&fixture.url)).await.expect_err("403");
    assert!(
        matches!(err, McpError::Transport(_)),
        "403 must not be AuthRequired: {err:?}"
    );
    assert!(!err
        .to_string()
        .to_ascii_lowercase()
        .contains("auth required"));
}

#[tokio::test]
async fn redirect_is_not_followed_and_does_not_leak_cross_origin() {
    let target = RunningFixture::spawn(FixtureMode::Json).await;
    let mut origin_state = FixtureState::new(FixtureMode::Redirect);
    origin_state.location = Some(target.url.clone());
    let origin = spawn_fixture(origin_state).await;
    let mut config = http_config(&origin.url);
    let token_key = format!("TANDRIO_MCP_HTTP_REDIRECT_{}", std::process::id());
    let _env_guard = EnvGuard::set_all(&[(&token_key, "redirect-secret")]).await;
    config.bearer_token_env_var = Some(token_key.clone());
    let err = connect(config).await.expect_err("302");
    drop(_env_guard);
    assert!(
        matches!(err, McpError::Transport(_)),
        "302 must not be followed: {err:?}"
    );
    assert_eq!(
        target.hits(),
        0,
        "redirect target must not receive the request"
    );
    let origin_headers = origin.recorded();
    assert!(origin_headers.iter().any(|request| {
        header_value(request, "authorization") == Some("Bearer redirect-secret")
    }));
}

#[tokio::test]
async fn oversized_json_fails_before_decode() {
    let fixture = RunningFixture::spawn(FixtureMode::OversizedJson).await;
    let mut config = http_config(&fixture.url);
    config.startup_timeout_sec = 3;
    let err = connect(config).await.expect_err("oversized json");
    assert!(matches!(err, McpError::CatalogLimit(_)), "{err:?}");
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        fixture.hits() <= 2,
        "oversize must not start an SSE reconnect storm: {}",
        fixture.hits()
    );
}

#[tokio::test]
async fn oversized_sse_fails_before_decode() {
    let fixture = RunningFixture::spawn(FixtureMode::OversizedSse).await;
    let mut config = http_config(&fixture.url);
    // SSE has no Content-Length shortcut. The client must stream and scan
    // the entire 8 MiB event before it can report the size violation.
    config.startup_timeout_sec = 20;
    let err = connect(config).await.expect_err("oversized sse");
    assert!(matches!(err, McpError::CatalogLimit(_)), "{err:?}");
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        fixture.hits() <= 2,
        "oversize must not start an SSE reconnect storm: {}",
        fixture.hits()
    );
}

#[tokio::test]
async fn dying_get_stream_does_not_reconnect_at_two_hertz() {
    let fixture = RunningFixture::spawn(FixtureMode::DyingGet).await;
    let token_key = format!("TANDRIO_MCP_HTTP_DYING_{}", std::process::id());
    let _env_guard = EnvGuard::set_all(&[(&token_key, "dying-secret")]).await;
    let mut config = http_config(&fixture.url);
    config.bearer_token_env_var = Some(token_key.clone());
    let client = connect(config).await.expect("connect despite dying GET");
    tokio::time::sleep(Duration::from_secs(3)).await;
    let gets = fixture
        .recorded()
        .into_iter()
        .filter(|request| request.method == "GET")
        .count();
    client.shutdown().await.expect("shutdown");
    drop(_env_guard);
    assert!(
        gets <= 6,
        "exponential backoff must keep GET reconnects bounded over 3s, got {gets}"
    );
    assert!(gets >= 1, "the GET notification stream must be attempted");
}

#[tokio::test]
async fn disconnect_is_transport_error() {
    let fixture = RunningFixture::spawn(FixtureMode::Disconnect).await;
    let mut config = http_config(&fixture.url);
    config.startup_timeout_sec = 2;
    let err = connect(config).await.expect_err("disconnect");
    assert!(
        matches!(err, McpError::Transport(_) | McpError::Timeout),
        "{err:?}"
    );
}
