//! Real startup 401 challenge: credentials returned by an untrusted MCP server
//! must not enter the public error or diagnostic subscriber.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mcp::{McpClient, McpError, McpServerConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

const BEARER: &str = "SYNTHETIC_HTTP_BEARER_7531";
const HEADER: &str = "SYNTHETIC_HTTP_HEADER_4628";
const QUERY: &str = "SYNTHETIC_HTTP_QUERY_9357";

struct Capture {
    next: AtomicU64,
    events: Arc<Mutex<Vec<String>>>,
}
impl Subscriber for Capture {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }
    fn max_level_hint(&self) -> Option<tracing::metadata::LevelFilter> {
        Some(tracing::metadata::LevelFilter::TRACE)
    }
    fn new_span(&self, attrs: &Attributes<'_>) -> Id {
        let mut fields = Fields(String::new());
        attrs.record(&mut fields);
        self.events
            .lock()
            .unwrap()
            .push(format!("SPAN {}{}", attrs.metadata().target(), fields.0));
        Id::from_u64(self.next.fetch_add(1, Ordering::Relaxed))
    }
    fn record(&self, _: &Id, values: &Record<'_>) {
        let mut fields = Fields(String::new());
        values.record(&mut fields);
        self.events
            .lock()
            .unwrap()
            .push(format!("SPAN_RECORD{}", fields.0));
    }
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn event(&self, event: &Event<'_>) {
        let mut fields = Fields(String::new());
        event.record(&mut fields);
        self.events.lock().unwrap().push(format!(
            "{} {}{}",
            event.metadata().level(),
            event.metadata().target(),
            fields.0
        ));
    }
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}
struct Fields(String);
impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.0.push_str(&format!(" {}={value:?}", field.name()));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn actual_http_startup_challenge_keeps_auth_category_without_exposing_credentials() {
    let events = Arc::new(Mutex::new(Vec::new()));
    tracing::subscriber::set_global_default(Capture {
        next: AtomicU64::new(1),
        events: Arc::clone(&events),
    })
    .expect("isolated test process subscriber");
    tracing::trace!(target: "mcp_http_auth_privacy", marker = "TRACE_PUBLIC_POSITIVE_CONTROL");
    assert!(events
        .lock()
        .unwrap()
        .iter()
        .any(|entry| entry.contains("TRACE_PUBLIC_POSITIVE_CONTROL")));

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("isolated loopback fixture");
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener
            .accept()
            .await
            .expect("real HTTP initialize request");
        let mut request = Vec::new();
        let header_end = loop {
            let mut chunk = [0_u8; 4096];
            let size = stream.read(&mut chunk).await.expect("request bytes");
            assert!(size > 0, "connection ended before headers");
            request.extend_from_slice(&chunk[..size]);
            assert!(request.len() <= 64 * 1024, "test request size bounded");
            if let Some(index) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                break index + 4;
            }
        };
        let headers =
            String::from_utf8(request[..header_end].to_vec()).expect("HTTP headers UTF-8");
        let mut lines = headers.lines();
        let request_line = lines.next().unwrap();
        let mut request_parts = request_line.split_whitespace();
        assert_eq!(request_parts.next(), Some("POST"));
        let path = request_parts.next().expect("request target");
        let query = path
            .split_once("credential=")
            .map(|(_, value)| value)
            .expect("actual query");
        let mut bearer = None;
        let mut private_header = None;
        let mut content_length = None;
        for line in lines {
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("authorization") {
                    bearer = value.trim().strip_prefix("Bearer ");
                }
                if name.eq_ignore_ascii_case("x-private-probe") {
                    private_header = Some(value.trim());
                }
                if name.eq_ignore_ascii_case("content-length") {
                    content_length = Some(value.trim().parse::<usize>().unwrap());
                }
            }
        }
        let bearer = bearer.expect("actual bearer header");
        let private_header = private_header.expect("actual private header");
        assert!(
            bearer == BEARER && private_header == HEADER && query == QUERY,
            "actual credentials must reach the fixture"
        );
        let content_length = content_length.expect("initialize content length");
        while request.len() < header_end + content_length {
            let mut chunk = [0_u8; 4096];
            let size = stream.read(&mut chunk).await.expect("request body");
            assert!(size > 0, "connection ended before complete initialize body");
            request.extend_from_slice(&chunk[..size]);
        }
        let body: serde_json::Value =
            serde_json::from_slice(&request[header_end..header_end + content_length])
                .expect("actual initialize JSON");
        assert_eq!(body["method"], "initialize");
        let challenge = format!("Bearer realm=\"{bearer}:{private_header}:{query}\"");
        let response = format!("HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: {challenge}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        stream
            .write_all(response.as_bytes())
            .await
            .expect("401 sent");
        stream.shutdown().await.expect("fixture closed");
    });

    let key = format!("NANOBUILD_TEST_MCP_PRIVATE_BEARER_{}", std::process::id());
    std::env::set_var(&key, BEARER);
    let mut config = McpServerConfig::http(
        "challenge-probe",
        format!("http://{addr}/mcp?credential={QUERY}"),
    );
    config.bearer_token_env_var = Some(key.clone());
    config
        .headers
        .insert("X-Private-Probe".into(), HEADER.into());
    config.startup_timeout_sec = 5;
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        McpClient::connect(config, std::env::temp_dir(), CancellationToken::new()),
    )
    .await
    .expect("bounded HTTP startup");
    std::env::remove_var(key);
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server completion")
        .expect("server task");
    let error = match result {
        Err(error @ McpError::AuthRequired(_)) => error,
        Err(_) => panic!("401 must retain its AuthRequired category"),
        Ok(client) => {
            client.shutdown().await.expect("unexpected client shutdown");
            panic!("401 must not initialize");
        }
    };
    let rendered = error.to_string();
    let error_leaks = [BEARER, HEADER, QUERY].map(|secret| rendered.contains(secret));
    let captured = events.lock().unwrap();
    let trace_leaks =
        [BEARER, HEADER, QUERY].map(|secret| captured.iter().any(|event| event.contains(secret)));
    let trace_sources = captured
        .iter()
        .filter_map(|event| {
            let leaks = [BEARER, HEADER, QUERY].map(|secret| event.contains(secret));
            if !leaks.iter().any(|leak| *leak) {
                return None;
            }
            let mut words = event.split_whitespace();
            let level = words.next().unwrap_or("unknown");
            let target = if level == "SPAN_RECORD" {
                "record"
            } else {
                words.next().unwrap_or("unknown")
            };
            Some((level, target, leaks))
        })
        .collect::<Vec<_>>();
    println!("mcp_http_auth_privacy_observation error_leaks={error_leaks:?} trace_leaks={trace_leaks:?} trace_sources={trace_sources:?} captured_events={}", captured.len());
    assert!(
        !error_leaks.into_iter().any(|leak| leak) && !trace_leaks.into_iter().any(|leak| leak),
        "MCP startup challenge exposed a credential"
    );
}
