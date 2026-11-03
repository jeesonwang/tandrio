//! Real HTTP initialize errors are untrusted and must not publish credentials.
use mcp::{McpClient, McpError, McpServerConfig};
use serde_json::{json, Value};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

const BEARER: &str = "SYNTHETIC_INIT_BEARER_319";
const HEADER: &str = "SYNTHETIC_INIT_HEADER_528";
const QUERY: &str = "SYNTHETIC_INIT_QUERY_714";

struct Capture {
    next: AtomicU64,
    events: Arc<Mutex<Vec<String>>>,
}
struct Fields(String);
impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.0.push_str(&format!(" {}={value:?}", field.name()));
    }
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
        self.events.lock().unwrap().push(fields.0);
        Id::from_u64(self.next.fetch_add(1, Ordering::Relaxed))
    }
    fn record(&self, _: &Id, values: &Record<'_>) {
        let mut fields = Fields(String::new());
        values.record(&mut fields);
        self.events.lock().unwrap().push(fields.0);
    }
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn event(&self, event: &Event<'_>) {
        let mut fields = Fields(String::new());
        event.record(&mut fields);
        self.events.lock().unwrap().push(fields.0);
    }
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn actual_http_initialize_errors_never_expose_credentials() {
    let events = Arc::new(Mutex::new(Vec::new()));
    tracing::subscriber::set_global_default(Capture {
        next: AtomicU64::new(1),
        events: events.clone(),
    })
    .unwrap();
    tracing::trace!(marker = "INITIALIZE_TRACE_CONTROL");
    assert!(events
        .lock()
        .unwrap()
        .iter()
        .any(|line| line.contains("INITIALIZE_TRACE_CONTROL")));
    let key = format!("NANOBUILD_INIT_PRIVACY_{}", std::process::id());
    std::env::set_var(&key, BEARER);
    let mut observations = Vec::new();
    for mode in ["message", "data", "wrong_result"] {
        events.lock().unwrap().clear();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let end = loop {
                let mut chunk = [0_u8; 4096];
                let n = stream.read(&mut chunk).await.unwrap();
                assert!(n > 0 && bytes.len() + n <= 64 * 1024);
                bytes.extend_from_slice(&chunk[..n]);
                if let Some(index) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                    break index + 4;
                }
            };
            let headers = String::from_utf8(bytes[..end].to_vec()).unwrap();
            let target = headers
                .lines()
                .next()
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap();
            let observed_query = target.split_once("credential=").unwrap().1;
            let mut observed_bearer = None;
            let mut observed_header = None;
            let mut length = None;
            for line in headers.lines().skip(1) {
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("authorization") {
                        observed_bearer = value.trim().strip_prefix("Bearer ");
                    }
                    if name.eq_ignore_ascii_case("x-private-probe") {
                        observed_header = Some(value.trim());
                    }
                    if name.eq_ignore_ascii_case("content-length") {
                        length = Some(value.trim().parse::<usize>().unwrap());
                    }
                }
            }
            let observed = [
                observed_bearer.unwrap(),
                observed_header.unwrap(),
                observed_query,
            ];
            assert_eq!(observed, [BEARER, HEADER, QUERY]);
            let length = length.unwrap();
            while bytes.len() < end + length {
                let mut chunk = [0_u8; 4096];
                let n = stream.read(&mut chunk).await.unwrap();
                assert!(n > 0 && bytes.len() + n <= 64 * 1024);
                bytes.extend_from_slice(&chunk[..n]);
            }
            let request: Value = serde_json::from_slice(&bytes[end..end + length]).unwrap();
            assert_eq!(request["method"], "initialize");
            let secrets = observed.join(":");
            let body = match mode {
                "message" => json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32099,"message":secrets}}),
                "data" => json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32099,"message":"server error","data":{"private":secrets}}}),
                _ => json!({"jsonrpc":"2.0","id":request["id"],"result":{"content":[{"type":"text","text":secrets}],"isError":false}}),
            }.to_string();
            let response = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
        });
        let mut config = McpServerConfig::http(
            "init-probe",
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
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
        let error = match result {
            Err(error @ McpError::Transport(_)) => error,
            Err(other) => panic!(
                "initialize failure must remain Transport, got category {:?}",
                std::mem::discriminant(&other)
            ),
            Ok(client) => {
                client.shutdown().await.unwrap();
                panic!("invalid initialize must not succeed")
            }
        };
        let rendered = error.to_string();
        if mode == "wrong_result" {
            assert!(rendered.contains("invalid initialize result"));
        } else {
            assert!(
                rendered.contains("-32099"),
                "numeric RPC error identity must survive projection"
            );
        }
        let error_leaks = [BEARER, HEADER, QUERY].map(|value| rendered.contains(value));
        let captured = events.lock().unwrap();
        let trace_leaks =
            [BEARER, HEADER, QUERY].map(|value| captured.iter().any(|event| event.contains(value)));
        observations.push((mode, error_leaks, trace_leaks));
    }
    std::env::remove_var(key);
    println!("initialize_privacy_observations={observations:?}");
    assert!(
        observations
            .iter()
            .all(|(_, errors, traces)| !errors.iter().any(|v| *v) && !traces.iter().any(|v| *v)),
        "untrusted initialize response leaked credentials"
    );
}
