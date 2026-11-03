//! MCP payloads must not reach arbitrary diagnostic subscribers, including
//! TRACE. Tool results remain ordinary content and are not globally redacted.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use mcp::{
    HelperClient, McpClient, McpMessageTransport, McpNotification, McpNotificationStream,
    McpRpcError, McpServerConfig,
};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tools::{
    BackendErrorKind, CommandSpec, ExecutionOwner, HelperJobId, SandboxRequirement, TOOL_HEARTBEAT,
    TOOL_PREPARE, TOOL_STATE,
};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

const NOTIFICATION_CANARY: &str = "SYNTHETIC_MCP_NOTIFICATION_PRIVATE_0943";
const TOOL_CANARY: &str = "SYNTHETIC_MCP_TOOL_PRIVATE_5861";
const RPC_ERROR_CANARY: &str = "SYNTHETIC_MCP_RPC_ERROR_PRIVATE_3642";
const INVALID_ARG_CANARY: &str = "SYNTHETIC_MCP_INVALID_ARG_PRIVATE_2749";
const HELPER_CANARY: &str = "SYNTHETIC_HELPER_EXPORT_PRIVATE_1298";
#[cfg(unix)]
const MALFORMED_CANARY: &str = "SYNTHETIC_MCP_STDIO_PRIVATE_2874";

struct TraceCapture {
    next: AtomicU64,
    events: Arc<Mutex<Vec<String>>>,
}
impl Subscriber for TraceCapture {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }
    fn max_level_hint(&self) -> Option<tracing::metadata::LevelFilter> {
        Some(tracing::metadata::LevelFilter::TRACE)
    }
    fn new_span(&self, attrs: &Attributes<'_>) -> Id {
        let mut visitor = RenderFields(String::new());
        attrs.record(&mut visitor);
        self.events.lock().unwrap().push(format!(
            "SPAN {}{}",
            attrs.metadata().target(),
            visitor.0
        ));
        Id::from_u64(self.next.fetch_add(1, Ordering::Relaxed).max(1))
    }
    fn record(&self, _: &Id, values: &Record<'_>) {
        let mut visitor = RenderFields(String::new());
        values.record(&mut visitor);
        self.events
            .lock()
            .unwrap()
            .push(format!("SPAN_RECORD{}", visitor.0));
    }
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn event(&self, event: &Event<'_>) {
        let mut visitor = RenderFields(String::new());
        event.record(&mut visitor);
        self.events.lock().unwrap().push(format!(
            "{} {}{}",
            event.metadata().level(),
            event.metadata().target(),
            visitor.0
        ));
    }
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}
struct RenderFields(String);
impl Visit for RenderFields {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.0.push_str(&format!(" {}={value:?}", field.name()));
    }
}

struct Injected {
    notifications: Mutex<Option<mpsc::UnboundedReceiver<McpNotification>>>,
    tool_arguments: Mutex<Vec<Value>>,
}
#[async_trait]
impl McpMessageTransport for Injected {
    async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        _: CancellationToken,
    ) -> Result<Value, McpRpcError> {
        let params = params.unwrap_or(Value::Null);
        match method {
            "initialize" => Ok(json!({
                "protocolVersion":params["protocolVersion"].as_str().unwrap_or("2025-03-26"),
                "capabilities":{"tools":{"listChanged":true},"logging":{}}, "serverInfo":{"name":"privacyfixture","version":"1"}
            })),
            "tools/list" => Ok(json!({"tools":[{
                "name":"echo", "description":"echo a normal result",
                "inputSchema":{"type":"object","properties":{}}
            },{
                "name":"private_failure", "description":"controlled error response",
                "inputSchema":{"type":"object","properties":{}}
            }]})),
            "tools/call" => {
                let name = params["name"].as_str().expect("real tool name").to_owned();
                self.tool_arguments.lock().unwrap().push(params.clone());
                if name == "private_failure" {
                    let private = params["arguments"]["private"]
                        .as_str()
                        .expect("actual private argument");
                    return Err(McpRpcError::new(
                        -32099,
                        format!("controlled RPC error: {private}"),
                        Some(json!({"detail":private})),
                    ));
                }
                Ok(json!({"content":[{"type":"text","text":TOOL_CANARY}],"isError":false}))
            }
            _ => Err(McpRpcError::new(-32601, "unexpected fixture request", None)),
        }
    }
    async fn notify(&self, _: &str, _: Option<Value>) -> Result<(), McpRpcError> {
        Ok(())
    }
    fn notification_stream(&self) -> McpNotificationStream {
        let rx = self
            .notifications
            .lock()
            .unwrap()
            .take()
            .expect("one actual injected consumer");
        Box::pin(futures::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|message| (message, rx))
        }))
    }
}

// This uses the actual HelperClient and actual rmcp injected transport. The
// server is controlled, so it is not evidence of a real helper process failure.
struct InjectedHelper {
    received_exports: Mutex<Option<String>>,
    cwd: std::path::PathBuf,
}
#[async_trait]
impl McpMessageTransport for InjectedHelper {
    async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        _: CancellationToken,
    ) -> Result<Value, McpRpcError> {
        let params = params.unwrap_or(Value::Null);
        match method {
            "initialize" => Ok(json!({
                "protocolVersion":params["protocolVersion"].as_str().unwrap_or("2025-03-26"),
                "capabilities":{}, "serverInfo":{"name":"private-helper-fixture","version":"1"}
            })),
            "tools/list" => {
                let tools = [TOOL_STATE, TOOL_PREPARE, TOOL_HEARTBEAT]
                    .into_iter()
                    .map(
                        |name| json!({"name":name,"inputSchema":{"type":"object","properties":{}}}),
                    )
                    .collect::<Vec<_>>();
                Ok(json!({"tools":tools}))
            }
            "tools/call" => match params["name"].as_str() {
                Some(TOOL_STATE) => Ok(
                    json!({"content":[{"type":"text","text":json!({"cwd":&self.cwd,"exports":format!("export PRIVATE={HELPER_CANARY}\n")}).to_string()}]}),
                ),
                Some(TOOL_HEARTBEAT) => Ok(json!({"content":[{"type":"text","text":"{}"}]})),
                Some(TOOL_PREPARE) => {
                    let exports = params["arguments"]["exports"]
                        .as_str()
                        .expect("real private helper exports")
                        .to_owned();
                    *self.received_exports.lock().unwrap() = Some(exports.clone());
                    Err(McpRpcError::new(
                        -32001,
                        format!("helper RPC failed: {exports}"),
                        Some(json!({"private":exports})),
                    ))
                }
                _ => Err(McpRpcError::new(-32601, "unexpected helper call", None)),
            },
            _ => Err(McpRpcError::new(-32601, "unexpected helper request", None)),
        }
    }
    async fn notify(&self, _: &str, _: Option<Value>) -> Result<(), McpRpcError> {
        Ok(())
    }
    fn notification_stream(&self) -> McpNotificationStream {
        Box::pin(futures::stream::pending())
    }
}

async fn helper_rpc_error_does_not_publish_exports(
    events: &Arc<Mutex<Vec<String>>>,
) -> (bool, bool) {
    let directory = tempfile::tempdir().unwrap();
    let transport = Arc::new(InjectedHelper {
        received_exports: Mutex::new(None),
        cwd: directory.path().to_owned(),
    });
    let client = McpClient::connect_injected(
        McpServerConfig::stdio("private-helper-fixture", "/not-used-injected"),
        transport.clone(),
        CancellationToken::new(),
        "helper-private-session",
    )
    .await
    .expect("real injected rmcp helper client");
    let helper = HelperClient::from_connected(client.clone(), "private-namespace");
    helper.suspend_heartbeat();
    let owner = ExecutionOwner {
        session_id: "private-session".into(),
        executor_id: None,
        turn_id: None,
    };
    let job = HelperJobId {
        lease_id: "fixture-lease".into(),
        owner: owner.clone(),
        namespace: "private-namespace".into(),
        token: "fixture-token".into(),
    };
    let state = helper
        .state(&job)
        .await
        .expect("actual helper state response");
    assert_eq!(state.exports, format!("export PRIVATE={HELPER_CANARY}\n"));
    let spec = CommandSpec::new(
        "printf safe".into(),
        directory.path().to_owned(),
        BTreeMap::new(),
        Duration::from_secs(5),
        owner,
        SandboxRequirement::NotRequired,
    );
    let result = helper.prepare(spec, state).await;
    let error = match result {
        Ok(_) => panic!("controlled helper RPC must fail"),
        Err(error) => error,
    };
    assert_eq!(
        error.kind(),
        BackendErrorKind::Io,
        "preserve backend error classification"
    );
    assert_eq!(
        transport.received_exports.lock().unwrap().as_deref(),
        Some(format!("export PRIVATE={HELPER_CANARY}\n").as_str())
    );
    drop(helper);
    client.shutdown().await.expect("helper client shutdown");
    let error_leaked = error.message.contains(HELPER_CANARY);
    let trace_leaked = events
        .lock()
        .unwrap()
        .iter()
        .any(|event| event.contains(HELPER_CANARY));
    (error_leaked, trace_leaked)
}

// Use the real process-backed stdio transport and its real codec. The helper
// sends a malformed line containing an environment secret, then exits. The
// marker and codec diagnostic independently establish that the child wrote the
// line and that the client actually parsed it, even after the raw line is hidden.
#[cfg(unix)]
async fn malformed_stdio_is_not_logged(events: &Arc<Mutex<Vec<String>>>) -> (bool, bool) {
    let directory = tempfile::tempdir().expect("private test directory");
    let marker = directory.path().join("line-written");
    let mut config = McpServerConfig::stdio("malformed-privacy", "/bin/sh");
    config.args = vec![
        "-c".into(),
        "if IFS= read -r ignored; then printf 'not-json:%s\\n' \"$PROBE_VALUE\"; printf delivered > \"$PROBE_FILE\"; fi".into(),
    ];
    config
        .env
        .insert("PROBE_VALUE".into(), MALFORMED_CANARY.into());
    config
        .env
        .insert("PROBE_FILE".into(), marker.to_string_lossy().into_owned());
    config.startup_timeout_sec = 3;
    let error = match tokio::time::timeout(
        Duration::from_secs(8),
        McpClient::connect(
            config,
            directory.path().to_path_buf(),
            CancellationToken::new(),
        ),
    )
    .await
    .expect("real stdio startup and process reaping")
    {
        Ok(client) => {
            client.shutdown().await.expect("unexpected client shutdown");
            panic!("malformed startup must not initialize");
        }
        Err(error) => error,
    };
    assert!(
        matches!(&error, mcp::McpError::Transport(_)),
        "malformed closed startup must retain its transport error category"
    );
    assert_eq!(
        std::fs::read(&marker).expect("child wrote malformed line"),
        b"delivered"
    );
    let captured = events.lock().unwrap();
    let parsed = captured
        .iter()
        .any(|event| event.contains("Ignoring unparsable incoming message"));
    assert!(parsed, "real stdio codec must parse the malformed line");
    let logged = captured
        .iter()
        .any(|event| event.contains(MALFORMED_CANARY));
    (logged, error.to_string().contains(MALFORMED_CANARY))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_trace_and_stdio_diagnostics_never_publish_private_payloads() {
    let events = Arc::new(Mutex::new(Vec::new()));
    tracing::subscriber::set_global_default(TraceCapture {
        next: AtomicU64::new(1),
        events: events.clone(),
    })
    .expect("isolated test process subscriber");
    tracing::trace!(target: "mcp_privacy_test", marker = "TRACE_PUBLIC_POSITIVE_CONTROL");
    assert!(
        events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event.contains("TRACE_PUBLIC_POSITIVE_CONTROL")),
        "the independent subscriber must actually observe TRACE"
    );
    let (tx, rx) = mpsc::unbounded_channel();
    let transport = Arc::new(Injected {
        notifications: Mutex::new(Some(rx)),
        tool_arguments: Mutex::new(Vec::new()),
    });
    let client = McpClient::connect_injected(
        McpServerConfig::stdio("privacyfixture", "/not-used-injected"),
        transport.clone(),
        CancellationToken::new(),
        "privacy-session",
    )
    .await
    .expect("actual rmcp initialized through injected transport");
    let mut changed = client.list_changed();
    tx.send(McpNotification {
        method: "notifications/message".into(),
        params: Some(json!({"level":"error","logger":"privacyfixture","data":NOTIFICATION_CANARY})),
    })
    .unwrap();
    tx.send(McpNotification {
        method: "notifications/tools/list_changed".into(),
        params: None,
    })
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), changed.changed())
        .await
        .expect("actual notification handling barrier")
        .expect("watch open");
    assert!(*changed.borrow() > 0);
    let result = client
        .call(
            "echo",
            json!({"privateExport":TOOL_CANARY}),
            CancellationToken::new(),
        )
        .await
        .expect("real tools/call");
    let result = serde_json::to_value(&result).unwrap();
    let content = result["content"].as_array().expect("normal tool content");
    assert_eq!(content.len(), 1);
    assert_eq!(content[0]["type"], "text");
    assert_eq!(
        content[0]["text"], TOOL_CANARY,
        "normal tool result must retain the exact original text"
    );
    {
        let arguments = transport.tool_arguments.lock().unwrap();
        assert_eq!(arguments.len(), 1);
        assert_eq!(arguments[0]["name"], "echo");
        assert_eq!(
            arguments[0]["arguments"],
            json!({"privateExport":TOOL_CANARY}),
            "fixture received the exact actual private argument"
        );
    }
    let error = match client
        .call(
            "private_failure",
            json!({"private":RPC_ERROR_CANARY}),
            CancellationToken::new(),
        )
        .await
    {
        Ok(_) => panic!("controlled MCP RPC must fail"),
        Err(error) => error,
    };
    assert!(
        matches!(&error, mcp::McpError::Transport(_)),
        "preserve RPC transport error category"
    );
    let rpc_error_leaked = error.to_string().contains(RPC_ERROR_CANARY);
    {
        let arguments = transport.tool_arguments.lock().unwrap();
        assert_eq!(arguments.len(), 2);
        assert_eq!(arguments[1]["name"], "private_failure");
        assert_eq!(
            arguments[1]["arguments"],
            json!({"private":RPC_ERROR_CANARY})
        );
    }
    let invalid = match client
        .call("echo", json!(INVALID_ARG_CANARY), CancellationToken::new())
        .await
    {
        Ok(_) => panic!("non-object tool argument must fail before sending"),
        Err(error) => error,
    };
    assert!(
        matches!(&invalid, mcp::McpError::InvalidCatalog(_)),
        "preserve invalid argument category"
    );
    let invalid_error_leaked = invalid.to_string().contains(INVALID_ARG_CANARY);
    assert_eq!(
        transport.tool_arguments.lock().unwrap().len(),
        2,
        "invalid arguments must not send another RPC"
    );
    client.shutdown().await.expect("actual client shutdown");
    drop(tx);
    let (helper_error_leaked, helper_trace_leaked) =
        helper_rpc_error_does_not_publish_exports(&events).await;
    #[cfg(unix)]
    let (malformed_logged, malformed_error_leaked) = malformed_stdio_is_not_logged(&events).await;
    #[cfg(not(unix))]
    let (malformed_logged, malformed_error_leaked) = (false, false);
    let captured = events.lock().unwrap();
    let saw_notification = captured
        .iter()
        .any(|event| event.contains(NOTIFICATION_CANARY));
    let saw_tool_payload = captured.iter().any(|event| event.contains(TOOL_CANARY));
    let rpc_trace_leaked = captured
        .iter()
        .any(|event| event.contains(RPC_ERROR_CANARY));
    println!("private_diagnostic_observation notification_leaked={saw_notification} tool_payload_leaked={saw_tool_payload} malformed_logged={malformed_logged} malformed_error_leaked={malformed_error_leaked} helper_error_leaked={helper_error_leaked} helper_trace_leaked={helper_trace_leaked} rpc_error_leaked={rpc_error_leaked} rpc_trace_leaked={rpc_trace_leaked} invalid_error_leaked={invalid_error_leaked} captured_events={}", captured.len());
    assert!(
        !saw_notification
            && !saw_tool_payload
            && !malformed_logged
            && !malformed_error_leaked
            && !helper_error_leaked
            && !helper_trace_leaked
            && !rpc_error_leaked
            && !rpc_trace_leaked
            && !invalid_error_leaked,
        "a private MCP payload reached diagnostics or a startup error"
    );
}
