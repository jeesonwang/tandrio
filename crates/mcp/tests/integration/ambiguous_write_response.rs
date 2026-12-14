use std::path::Path;
use std::time::Duration;

use mcp::{
    McpClient, McpServerConfig, McpServerRole, McpSource, McpWorkspaceBackend, McpWorkspaceBinding,
};
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use tools::{
    workspace_mutations, BackendErrorKind, BackendOperationContext, ExecutionOwner, FileBackend,
    FileIntent, ReadGuardPhase, WritePrecondition,
};

// A controlled child process speaks MCP over real stdio. It persists a real
// filesystem side effect and a journal before/after emitting each response.
const WORKSPACE_PEER: &str = r#"
import json
import os
import sys

mode = os.environ['WRITE_RESPONSE_MODE']
effects_path = os.environ['WRITE_EFFECTS']
journal_path = os.environ['WRITE_JOURNAL']
count = 0

def record(entry):
    with open(journal_path, 'a', encoding='utf-8') as journal:
        journal.write(json.dumps(entry, separators=(',', ':')) + '\n')
        journal.flush()
        os.fsync(journal.fileno())

def send(message):
    wire = json.dumps(message, separators=(',', ':'))
    sys.stdout.write(wire + '\n')
    sys.stdout.flush()
    return wire

for line in sys.stdin:
    request = json.loads(line)
    method = request.get('method', '')
    if 'id' not in request:
        continue
    ident = request['id']
    params = request.get('params') or {}
    if method == 'initialize':
        result = {'protocolVersion': params.get('protocolVersion', '2025-03-26'),
                  'capabilities': {'tools': {}},
                  'serverInfo': {'name': 'write-response-fixture', 'version': '1'}}
    elif method == 'tools/list':
        result = {'tools': []}
    elif method == 'workspace/metadata':
        result = {'verified': 'fixture-verified', 'logicalPath': params['path']}
    elif method == 'workspace/write':
        count += 1
        with open(effects_path, 'w', encoding='utf-8') as output:
            output.write(params['text'])
            output.flush()
            os.fsync(output.fileno())
        record({'event': 'effect', 'ordinal': count, 'request': request})
        response = {'jsonrpc': '2.0', 'id': ident}
        if mode != 'error':
            response['result'] = {'operationId': 'server-operation-' + str(count)}
        if mode != 'success':
            response['error'] = {'code': -32603, 'message': 'controlled write error'}
        if mode == 'deep_ambiguous_then_success':
            nested = 0
            for _ in range(160):
                nested = [nested]
            response['nested_extension'] = nested
        responses = [response]
        if mode in ('ambiguous_then_success', 'deep_ambiguous_then_success'):
            responses.append({'jsonrpc': '2.0', 'id': ident,
                              'result': {'operationId': 'server-operation-' + str(count)}})
        wires = [json.dumps(item, separators=(',', ':')) for item in responses]
        sys.stdout.write('\n'.join(wires) + '\n')
        sys.stdout.flush()
        for wire in wires:
            record({'event': 'sent', 'ordinal': count, 'wire': wire})
        continue
    else:
        send({'jsonrpc': '2.0', 'id': ident,
              'error': {'code': -32601, 'message': 'unexpected fixture method'}})
        continue
    send({'jsonrpc': '2.0', 'id': ident, 'result': result})
"#;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ResponseMode {
    Success,
    Error,
    Ambiguous,
    AmbiguousThenSuccess,
    DeepAmbiguousThenSuccess,
}

impl ResponseMode {
    fn name(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Error => "error",
            Self::Ambiguous => "ambiguous",
            Self::AmbiguousThenSuccess => "ambiguous_then_success",
            Self::DeepAmbiguousThenSuccess => "deep_ambiguous_then_success",
        }
    }
}

fn operation(session: &str) -> BackendOperationContext {
    BackendOperationContext {
        owner: ExecutionOwner {
            session_id: session.into(),
            executor_id: Some("executor".into()),
            turn_id: Some("turn".into()),
        },
        cancel: CancellationToken::new(),
        phase: ReadGuardPhase::Preview,
    }
}

fn read_journal(path: &Path) -> Option<Vec<Value>> {
    let text = std::fs::read_to_string(path).ok()?;
    text.lines()
        .map(|line| serde_json::from_str(line).ok())
        .collect()
}

async fn wait_for_sent(path: &Path, count: usize) -> Vec<Value> {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some(events) = read_journal(path) {
                if events
                    .iter()
                    .filter(|event| event["event"] == "sent")
                    .count()
                    >= count
                {
                    return events;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("controlled stdio peer did not journal the flushed response")
}

fn verify_first_response(events: &[Value], mode: ResponseMode) {
    assert_eq!(
        events.len(),
        if matches!(
            mode,
            ResponseMode::AmbiguousThenSuccess | ResponseMode::DeepAmbiguousThenSuccess
        ) {
            3
        } else {
            2
        },
        "unexpected automatic write before caller retry: {events:?}"
    );
    assert_eq!(events[0]["event"], "effect");
    assert_eq!(events[0]["ordinal"], 1);
    assert_eq!(events[0]["request"]["method"], "workspace/write");
    assert_eq!(
        events[0]["request"]["params"]["path"],
        "/workspace/target.txt"
    );
    assert_eq!(events[0]["request"]["params"]["text"], "first mutation");
    assert_eq!(events[1]["event"], "sent");
    assert_eq!(events[1]["ordinal"], 1);
    let raw_wire = events[1]["wire"].as_str().unwrap();
    let reply: Value = if mode == ResponseMode::DeepAmbiguousThenSuccess {
        assert!(
            serde_json::from_str::<Value>(raw_wire).is_err(),
            "fixture must exceed serde's normal recursion limit"
        );
        let (prefix, extension) = raw_wire.split_once(",\"nested_extension\":").unwrap();
        let expected_extension = format!("{}0{}}}", "[".repeat(160), "]".repeat(160));
        assert_eq!(extension, expected_extension);
        serde_json::from_str(&format!("{prefix}}}")).unwrap()
    } else {
        serde_json::from_str(raw_wire).unwrap()
    };
    assert_eq!(reply["jsonrpc"], "2.0");
    assert_eq!(reply["id"], events[0]["request"]["id"]);
    assert_eq!(reply.get("result").is_some(), mode != ResponseMode::Error);
    assert_eq!(reply.get("error").is_some(), mode != ResponseMode::Success);
    if mode != ResponseMode::Error {
        assert_eq!(reply["result"]["operationId"], "server-operation-1");
    }
    if mode != ResponseMode::Success {
        assert_eq!(reply["error"]["code"], -32603);
    }
    if matches!(
        mode,
        ResponseMode::AmbiguousThenSuccess | ResponseMode::DeepAmbiguousThenSuccess
    ) {
        assert_eq!(events[2]["event"], "sent");
        let success: Value = serde_json::from_str(events[2]["wire"].as_str().unwrap()).unwrap();
        assert_eq!(success["id"], reply["id"]);
        assert_eq!(success["result"]["operationId"], "server-operation-1");
        assert!(success.get("error").is_none());
    }
}

async fn exercise(mode: ResponseMode) {
    let temp = tempfile::tempdir().expect("temporary fixture workspace");
    let effects = temp.path().join("effects.txt");
    let journal = temp.path().join("journal.jsonl");
    let namespace = format!("stdio-write-response-{}", mode.name());
    let mut config = McpServerConfig::stdio(&namespace, "python3");
    config.role = McpServerRole::WorkspaceHelper;
    config.args = vec!["-u".into(), "-c".into(), WORKSPACE_PEER.into()];
    config
        .env
        .insert("WRITE_RESPONSE_MODE".into(), mode.name().into());
    config
        .env
        .insert("WRITE_EFFECTS".into(), effects.display().to_string());
    config
        .env
        .insert("WRITE_JOURNAL".into(), journal.display().to_string());
    config.startup_timeout_sec = 5;
    config.tool_timeout_sec = 5;
    let client = McpClient::connect(config, temp.path().to_path_buf(), CancellationToken::new())
        .await
        .expect("connect real stdio child");
    let binding = McpWorkspaceBinding::new(
        &namespace,
        "workspace/read",
        "workspace/write",
        "workspace/list",
        "workspace/binary",
        "workspace/metadata",
        "workspace/revision",
    );
    let backend = McpWorkspaceBackend::new(
        binding,
        client.message_transport(),
        McpSource {
            server: namespace.clone(),
            session_id: "session".into(),
        },
    );
    let path = backend
        .resolve(
            Path::new("/workspace/target.txt"),
            FileIntent::Write,
            &operation("first"),
        )
        .await
        .expect("resolve path through the stdio peer");
    let first = tokio::time::timeout(
        Duration::from_secs(8),
        backend.write_text(
            &path,
            "first mutation",
            WritePrecondition::None,
            &operation("first"),
        ),
    )
    .await
    .expect("first write returned within deadline");
    let sent_per_write = if matches!(
        mode,
        ResponseMode::AmbiguousThenSuccess | ResponseMode::DeepAmbiguousThenSuccess
    ) {
        2
    } else {
        1
    };
    let first_events = wait_for_sent(&journal, sent_per_write).await;
    let first_content = std::fs::read_to_string(&effects).expect("server effect exists");
    let first_quarantined =
        workspace_mutations().is_quarantined(&backend.authority(), &path.logical_path);

    // This is an explicit second caller attempt, distinct from any implicit retry.
    let second = tokio::time::timeout(
        Duration::from_secs(8),
        backend.write_text(
            &path,
            "second mutation",
            WritePrecondition::None,
            &operation("second"),
        ),
    )
    .await
    .expect("second write returned within deadline");
    let final_events = if second.is_ok() {
        wait_for_sent(&journal, sent_per_write * 2).await
    } else {
        read_journal(&journal).expect("first response journal")
    };
    let final_content = std::fs::read_to_string(&effects).expect("server effect exists");
    client.shutdown().await.expect("shut down fixture peer");

    println!(
        "mode={} first={first:?} quarantine={first_quarantined} second={second:?} first_events={} final_events={} final_content={final_content:?}",
        mode.name(), first_events.len(), final_events.len(),
    );
    verify_first_response(&first_events, mode);
    assert_eq!(
        first_content, "first mutation",
        "side effect must precede the response"
    );
    match mode {
        ResponseMode::Success => {
            assert_eq!(
                first.expect("valid success must be accepted").operation_id,
                "server-operation-1"
            );
            assert!(!first_quarantined, "valid receipt must settle admission");
            assert_eq!(
                second
                    .expect("confirmed path accepts a subsequent write")
                    .operation_id,
                "server-operation-2"
            );
            assert_eq!(final_events.len(), 4);
            assert_eq!(final_content, "second mutation");
        }
        ResponseMode::Error
        | ResponseMode::Ambiguous
        | ResponseMode::AmbiguousThenSuccess
        | ResponseMode::DeepAmbiguousThenSuccess => {
            assert_eq!(first.as_ref().err().map(|error| error.kind()), Some(BackendErrorKind::CommitUnknown),
                "sent write with an error or ambiguous response must never report success: {first:?}");
            assert!(
                first_quarantined,
                "unconfirmed write must quarantine its path"
            );
            assert_eq!(
                second.as_ref().err().map(|error| error.kind()),
                Some(BackendErrorKind::Conflict),
                "a second write cannot pass unconfirmed admission: {second:?}"
            );
            assert_eq!(
                final_events.len(),
                1 + sent_per_write,
                "no subsequent workspace/write may be sent: {final_events:?}"
            );
            assert_eq!(
                final_content, "first mutation",
                "unconfirmed write cannot be overwritten"
            );
        }
    }
}

#[tokio::test]
async fn stdio_valid_success_accepts_the_receipt_and_subsequent_write() {
    exercise(ResponseMode::Success).await;
}

#[tokio::test]
async fn stdio_valid_error_keeps_the_sent_write_unconfirmed() {
    exercise(ResponseMode::Error).await;
}

#[tokio::test]
async fn stdio_result_and_error_cannot_confirm_a_write() {
    exercise(ResponseMode::Ambiguous).await;
}

#[tokio::test]
async fn stdio_ambiguous_then_same_id_success_cannot_confirm_a_write() {
    exercise(ResponseMode::AmbiguousThenSuccess).await;
}

#[tokio::test]
async fn stdio_deep_extension_cannot_hide_ambiguous_response() {
    exercise(ResponseMode::DeepAmbiguousThenSuccess).await;
}

#[test]
fn conflicting_envelope_detection_handles_serde_recursion_limit() {
    let nested = format!("{}0{}", "[".repeat(160), "]".repeat(160));
    let raw = format!(
        r#"{{"jsonrpc":"2.0","id":7,"result":{{"operationId":"ok"}},"error":{{"code":-32603,"message":"bad"}},"x":{nested}}}"#
    );
    assert!(
        serde_json::from_str::<Value>(&raw).is_err(),
        "control must hit serde's recursion limit"
    );
    assert!(rmcp::model::is_conflicting_json_rpc_envelope(
        raw.as_bytes()
    ));
}

#[test]
fn conflicting_envelope_detector_respects_field_boundaries_and_escapes() {
    for raw in [
        r#"{"result":{},"\u0065rror":null}"#,
        r#"{"error":null,"result":{},"result":1}"#,
        r#"{"x":"\\\"error\\\": [1,2]","result":{},"error":null}"#,
    ] {
        assert!(
            rmcp::model::is_conflicting_json_rpc_envelope(raw.as_bytes()),
            "missed: {raw}"
        );
    }
    for raw in [
        r#"{"result":{"error":1},"x":{"result":1,"error":2}}"#,
        r#"{"result":"fake: \\\"error\\\": null","x":[{"error":1}]}"#,
        r#"{"error":{"data":{"result":1}},"x":"result"}"#,
        r#"{"result":{},"errorish":null}"#,
    ] {
        assert!(
            !rmcp::model::is_conflicting_json_rpc_envelope(raw.as_bytes()),
            "false positive: {raw}"
        );
    }
}

#[derive(Debug, serde::Deserialize)]
struct GenericRequest {
    method: String,
}

#[derive(Debug, serde::Deserialize)]
struct GenericNotification {
    method: String,
}

#[derive(Debug, serde::Deserialize)]
struct BorrowedResult<'a> {
    #[serde(rename = "operationId")]
    operation_id: &'a str,
}

#[test]
fn json_rpc_rejects_both_top_level_result_and_error_including_nulls_and_duplicates() {
    type Message = rmcp::model::JsonRpcMessage<GenericRequest, Value, GenericNotification>;
    for raw in [
        r#"{"jsonrpc":"2.0","id":7,"result":{"operationId":"ok"},"error":{"code":-32603,"message":"failed"}}"#,
        r#"{"error":{"code":-32603,"message":"failed"},"id":7,"jsonrpc":"2.0","result":{"operationId":"ok"}}"#,
        r#"{"jsonrpc":"2.0","id":7,"result":null,"error":{"code":-32603,"message":"failed"}}"#,
        r#"{"jsonrpc":"2.0","id":7,"result":{"operationId":"ok"},"error":null}"#,
        r#"{"jsonrpc":"2.0","id":7,"result":null,"error":null}"#,
        r#"{"jsonrpc":"2.0","id":7,"result":{"operationId":"ok"},"error":null,"error":null}"#,
        r#"{"jsonrpc":"2.0","id":7,"error":null,"result":{"operationId":"ok"},"result":{"operationId":"ok"}}"#,
    ] {
        assert!(
            serde_json::from_str::<Message>(raw).is_err(),
            "accepted contradictory envelope: {raw}"
        );
    }
}

#[test]
fn json_rpc_generic_messages_accept_valid_envelopes_and_extension_fields() {
    type Message<'a> =
        rmcp::model::JsonRpcMessage<GenericRequest, BorrowedResult<'a>, GenericNotification>;
    let request: Message<'_> = serde_json::from_str(
        r#"{"jsonrpc":"2.0","id":7,"method":"custom/request","x-extension":{"value":1}}"#,
    )
    .unwrap();
    match request {
        rmcp::model::JsonRpcMessage::Request(value) => {
            assert_eq!(value.request.method, "custom/request")
        }
        other => panic!("expected generic request: {other:?}"),
    }
    let notification: Message<'_> = serde_json::from_str(
        r#"{"jsonrpc":"2.0","method":"custom/notification","x-extension":{"value":1}}"#,
    )
    .unwrap();
    match notification {
        rmcp::model::JsonRpcMessage::Notification(value) => {
            assert_eq!(value.notification.method, "custom/notification")
        }
        other => panic!("expected generic notification: {other:?}"),
    }
    let response: Message<'_> = serde_json::from_str(
        r#"{"jsonrpc":"2.0","id":7,"result":{"operationId":"valid","error":"nested application value"},"x-extension":{"result":1,"error":2}}"#,
    ).unwrap();
    match response {
        rmcp::model::JsonRpcMessage::Response(value) => {
            assert_eq!(value.result.operation_id, "valid")
        }
        other => panic!("expected borrowed generic response: {other:?}"),
    }
    let error: Message<'_> = serde_json::from_str(
        r#"{"jsonrpc":"2.0","id":7,"error":{"code":-32603,"message":"failed"},"x-extension":{"result":1}}"#,
    ).unwrap();
    assert!(matches!(error, rmcp::model::JsonRpcMessage::Error(_)));

    type NullableMessage =
        rmcp::model::JsonRpcMessage<GenericRequest, Option<String>, GenericNotification>;
    let null_result: NullableMessage =
        serde_json::from_str(r#"{"jsonrpc":"2.0","id":7,"result":null,"x-extension":true}"#)
            .unwrap();
    assert!(
        matches!(null_result, rmcp::model::JsonRpcMessage::Response(value) if value.result.is_none())
    );
}
