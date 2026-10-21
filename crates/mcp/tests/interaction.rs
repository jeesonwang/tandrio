use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use mcp::{
    dispatch_mcp_input, role_from_config, split_mcp_input, typed_id, McpClient, McpElicitation,
    McpElicitationReply, McpInbound, McpInteractionError, McpInteractionHandler,
    McpMessageTransport, McpNotificationStream, McpProtocolGeneration, McpReverseOrigin,
    McpReverseRequest, McpReverseStream, McpRpcError, McpRuntime, McpRuntimeBinding,
    McpServerConfig, McpServerRole, McpSource, McpWorkspaceBackend, McpWorkspaceBinding,
};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use tools::{
    BackendErrorKind, BackendOperationContext, ExecutionOwner, FileBackend, FileIntent,
    PathIdentity, ReadGuardPhase, TextSnapshot, WriteGuarantee, WritePrecondition,
};

fn source() -> McpSource {
    McpSource {
        server: "docs".into(),
        session_id: "sess-9".into(),
    }
}

fn form_schema() -> Value {
    json!({
        "type": "object",
        "properties": {"ok": {"type": "boolean"}}
    })
}

struct RecordHandler {
    action: String,
    calls: Mutex<Vec<(McpSource, McpElicitation)>>,
}

impl RecordHandler {
    fn new(action: &str) -> Self {
        Self {
            action: action.into(),
            calls: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl McpInteractionHandler for RecordHandler {
    async fn elicit(
        &self,
        source: McpSource,
        request: McpElicitation,
        cancel: CancellationToken,
    ) -> Result<McpElicitationReply, McpInteractionError> {
        if cancel.is_cancelled() {
            return Err(McpInteractionError::Cancelled);
        }
        let request_id = request.request_id().to_string();
        self.calls.lock().expect("calls").push((source, request));
        let content = (self.action == "accept").then(|| json!({"ok": true}));
        Ok(McpElicitationReply {
            request_id,
            action: self.action.clone(),
            content,
        })
    }
}

#[tokio::test]
async fn requests_are_split_from_responses_and_bound_to_the_session() {
    let source = source();
    let response = json!({
        "jsonrpc": "2.0",
        "id": 7,
        "error": {"code": -32002, "message": "missing", "data": {"uri": "memo://x"}}
    });
    let inbound = split_mcp_input(source.clone(), response).expect("split response");
    match inbound {
        McpInbound::Response { source, id, result } => {
            assert_eq!(source.session_id, "sess-9");
            assert_eq!(source.server, "docs");
            assert_eq!(id, json!(7));
            let err = result.expect_err("rpc error");
            assert_eq!(err.code, -32002);
            assert_eq!(err.message, "missing");
            assert_eq!(err.data.unwrap()["uri"], "memo://x");
        }
        other => panic!("response was not split from requests: {other:?}"),
    }

    let handler = RecordHandler::new("decline");
    let ignored = dispatch_mcp_input(
        &handler,
        source.clone(),
        json!({"jsonrpc": "2.0", "id": 1, "result": {"ok": true}}),
        CancellationToken::new(),
    )
    .await
    .expect("passthrough");
    assert!(handler.calls.lock().expect("calls").is_empty());
    assert!(ignored.get("result").is_some());

    let form = json!({
        "jsonrpc": "2.0",
        "id": "el-1",
        "method": "elicitation/create",
        "params": {
            "mode": "form",
            "message": "confirm",
            "requestedSchema": form_schema()
        }
    });
    let reply = dispatch_mcp_input(&handler, source.clone(), form, CancellationToken::new())
        .await
        .expect("form");
    assert_eq!(reply["id"], "el-1");
    assert_eq!(reply["result"]["action"], "decline");
    let (seen_source, seen) = handler.calls.lock().expect("calls").remove(0);
    assert_eq!(seen_source.session_id, "sess-9");
    match seen {
        McpElicitation::Form {
            request_id,
            message,
            ..
        } => {
            assert_eq!(request_id, "el-1");
            assert_eq!(message, "confirm");
        }
        other => panic!("expected form, got {other:?}"),
    }

    let url_handler = RecordHandler::new("accept");
    let url = json!({
        "jsonrpc": "2.0",
        "id": "el-2",
        "method": "elicitation/create",
        "params": {
            "mode": "url",
            "message": "open",
            "url": "https://example.com/allow",
            "elicitationId": "eid-1"
        }
    });
    let accepted = dispatch_mcp_input(&url_handler, source.clone(), url, CancellationToken::new())
        .await
        .expect("url");
    assert_eq!(accepted["id"], "el-2");
    assert_eq!(accepted["result"]["action"], "accept");
    assert_eq!(accepted["result"]["content"]["ok"], true);
    match &url_handler.calls.lock().expect("calls")[0].1 {
        McpElicitation::Url {
            request_id,
            elicitation_id,
            url,
            ..
        } => {
            assert_eq!(request_id, "el-2");
            assert_eq!(elicitation_id, "eid-1");
            assert_eq!(url, "https://example.com/allow");
        }
        other => panic!("expected url, got {other:?}"),
    }

    let cancel_handler = RecordHandler::new("cancel");
    let cancelled = dispatch_mcp_input(
        &cancel_handler,
        source,
        json!({
            "jsonrpc": "2.0",
            "id": "el-3",
            "method": "elicitation/create",
            "params": {"message": "stop", "requestedSchema": form_schema()}
        }),
        CancellationToken::new(),
    )
    .await
    .expect("cancel action");
    assert_eq!(cancelled["result"]["action"], "cancel");
    assert_eq!(
        cancel_handler.calls.lock().expect("calls")[0]
            .1
            .request_id(),
        "el-3"
    );
}

#[tokio::test]
async fn workspace_methods_are_explicit_and_revision_is_not_cas() {
    let transport = Arc::new(ScriptedTransport::new(|method, _params| match method {
        "workspace/metadata" => json!({"verified": "from-server", "logicalPath": "note.txt"}),
        "workspace/read" => json!({"text": "hello", "revision": "r1"}),
        "workspace/revision" => json!({"revision": "r1"}),
        "workspace/write" => json!({"operationId": "op-1", "text": "next", "revision": "r2"}),
        "workspace/list" => json!({"entries": [{"path": "note.txt", "kind": "file"}]}),
        "workspace/binary" => json!({"bytes": "aGVsbG8="}),
        "read_file" | "tools/call" | "workspace/cas" => json!({"should": "not be called"}),
        other => json!({"unexpected": other}),
    }));
    let binding = McpWorkspaceBinding::new(
        "ns-1",
        "workspace/read",
        "workspace/write",
        "workspace/list",
        "workspace/binary",
        "workspace/metadata",
        "workspace/revision",
    );
    let backend = McpWorkspaceBackend::new(binding, transport.clone(), source());
    assert_ne!(backend.authority(), "native");
    let op = operation(CancellationToken::new());
    let identity = backend
        .resolve(std::path::Path::new("note.txt"), FileIntent::Read, &op)
        .await
        .expect("resolve");
    assert_eq!(identity.namespace, "ns-1");
    assert_eq!(identity.verified, "from-server");
    assert_eq!(identity.logical_path, PathBuf::from("note.txt"));
    match backend.read_text(&identity, &op).await.expect("read") {
        TextSnapshot::Present { text, revision } => {
            assert_eq!(text, "hello");
            assert_eq!(revision.token, "r1");
        }
        TextSnapshot::Missing => panic!("present file"),
    }
    let bytes = backend.read_binary(&identity, &op).await.expect("binary");
    assert_eq!(bytes, b"hello");
    let entries = backend.list_dir(&identity, &op).await.expect("list");
    assert_eq!(entries.len(), 1);

    let before = transport.methods();
    let cas = backend
        .write_text(
            &identity,
            "nope",
            WritePrecondition::AtomicRevision(tools::TextRevision { token: "r1".into() }),
            &op,
        )
        .await
        .expect_err("revision method is not CAS");
    assert_eq!(cas.kind(), BackendErrorKind::Unsupported);
    assert_eq!(transport.methods(), before);

    let written = backend
        .write_text(
            &identity,
            "next",
            WritePrecondition::CheckRevision(tools::TextRevision { token: "r1".into() }),
            &op,
        )
        .await
        .expect("check revision");
    assert_eq!(written.guarantee, WriteGuarantee::BestEffort);
    assert_eq!(written.operation_id, "op-1");
    let methods = transport.methods();
    assert!(methods.contains(&"workspace/metadata".to_string()));
    assert!(methods.contains(&"workspace/read".to_string()));
    assert!(methods.contains(&"workspace/revision".to_string()));
    assert!(methods.contains(&"workspace/write".to_string()));
    assert!(!methods.iter().any(|method| {
        method == "read_file" || method == "tools/call" || method == "workspace/cas"
    }));
}

#[tokio::test]
async fn helper_tools_stay_out_of_the_model_catalog() {
    let mut helper = McpServerConfig::stdio(
        "helper",
        mcp::fixture_server_bin().to_string_lossy().into_owned(),
    );
    helper.role = McpServerRole::WorkspaceHelper;
    helper.startup_timeout_sec = 5;
    helper.tool_timeout_sec = 5;
    assert_eq!(role_from_config(&helper), McpServerRole::WorkspaceHelper);
    let mut docs = McpServerConfig::stdio(
        "docs",
        mcp::fixture_server_bin().to_string_lossy().into_owned(),
    );
    docs.startup_timeout_sec = 5;
    docs.tool_timeout_sec = 5;
    assert_eq!(role_from_config(&docs), McpServerRole::ModelTools);

    let mut configs = std::collections::BTreeMap::new();
    configs.insert("helper".into(), helper);
    configs.insert("docs".into(), docs);
    let runtime = McpRuntime::new(configs, std::env::temp_dir());
    runtime
        .initialize(CancellationToken::new())
        .await
        .expect("initialize");
    let names: Vec<_> = runtime
        .snapshot()
        .registrations
        .iter()
        .map(|tool| tool.tool.id().to_string())
        .collect();
    assert!(names.iter().any(|name| name == "docs__echo"), "{names:?}");
    assert!(
        names.iter().all(|name| !name.starts_with("helper__")),
        "helper tools entered the model catalog: {names:?}"
    );
    let model = runtime.model_tools();
    assert!(model
        .iter()
        .any(|tool| tool.tool.id() == "read_mcp_resource"));
    assert!(model
        .iter()
        .all(|tool| !tool.tool.id().starts_with("helper__")));
    runtime.shutdown().await.expect("shutdown");

    let transport = Arc::new(ScriptedTransport::new(|method, params| match method {
        "initialize" => {
            let version = params
                .pointer("/protocolVersion")
                .and_then(|value| value.as_str())
                .unwrap_or("2025-03-26");
            json!({
                "protocolVersion": version,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "helper", "version": "0.0.0"}
            })
        }
        "tools/list" => json!({
            "tools": [{
                "name": "secret_tool",
                "description": "hidden",
                "inputSchema": {"type": "object", "properties": {}}
            }]
        }),
        _ => json!({}),
    }));
    let config = McpServerConfig::stdio("helper", "/no/such/mcp-bin-task8");
    let binding = McpRuntimeBinding {
        config,
        role: McpServerRole::WorkspaceHelper,
        transport: Some(transport.clone()),
    };
    let injected = McpRuntime::from_bindings("sess-7", vec![binding], std::env::temp_dir());
    injected
        .initialize(CancellationToken::new())
        .await
        .expect("injected helper must not spawn");
    assert!(
        transport
            .methods()
            .iter()
            .any(|method| method == "initialize" || method == "tools/list"),
        "injected transport was not used"
    );
    assert!(injected.model_tools().iter().all(
        |tool| tool.tool.id() != "helper__secret_tool" && tool.tool.id() != "read_mcp_resource"
    ));
    let kept = McpServerConfig::sse("docs", "http://127.0.0.1:9/sse")
        .for_generation(McpProtocolGeneration::V1)
        .expect("v1");
    assert_eq!(kept.transport_kind(), "sse");
    injected.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn review_fix_incomplete_snapshot_is_not_missing() {
    let transport = Arc::new(ResultTransport::new(|method, params| {
        let path = params
            .pointer("/path")
            .and_then(Value::as_str)
            .unwrap_or("");
        let body = match (method, path) {
            ("workspace/read", "empty") => json!({}),
            ("workspace/read", "text-only") => json!({"text": "hello"}),
            ("workspace/read", "revision-only") => json!({"revision": "r1"}),
            ("workspace/read", "missing") => json!({"missing": true}),
            ("workspace/read", "present") => json!({"text": "hello", "revision": "r1"}),
            ("workspace/write", "bare") => json!({"operationId": "op-bare"}),
            ("workspace/write", "partial") => json!({"operationId": "op-partial", "text": "next"}),
            ("workspace/write", "full") => {
                json!({"operationId": "op-full", "text": "next", "revision": "r2"})
            }
            _ => json!({"unexpected": method}),
        };
        Ok(body)
    }));
    let backend = workspace_backend(transport);
    let op = operation(CancellationToken::new());
    let mut problems = Vec::new();

    match backend.read_text(&workspace_identity("empty"), &op).await {
        Err(err) if err.kind() == BackendErrorKind::Io => {}
        other => problems.push(format!(
            "success body without text or revision must be an error, not Missing: {other:?}"
        )),
    }
    match backend
        .read_text(&workspace_identity("text-only"), &op)
        .await
    {
        Err(err) if err.kind() == BackendErrorKind::Io => {}
        other => problems.push(format!("text without revision must be an error: {other:?}")),
    }
    match backend
        .read_text(&workspace_identity("revision-only"), &op)
        .await
    {
        Err(err) if err.kind() == BackendErrorKind::Io => {}
        other => problems.push(format!("revision without text must be an error: {other:?}")),
    }
    match backend.read_text(&workspace_identity("missing"), &op).await {
        Ok(TextSnapshot::Missing) => {}
        other => problems.push(format!("missing: true must be Missing: {other:?}")),
    }
    match backend.read_text(&workspace_identity("present"), &op).await {
        Ok(TextSnapshot::Present { text, revision }) => {
            if text != "hello" || revision.token != "r1" {
                problems.push(format!(
                    "present snapshot changed: {text} {}",
                    revision.token
                ));
            }
        }
        other => problems.push(format!("complete read must stay Present: {other:?}")),
    }

    match backend
        .write_text(
            &workspace_identity("bare"),
            "next",
            WritePrecondition::None,
            &op,
        )
        .await
    {
        Ok(receipt) if receipt.after.is_none() && receipt.operation_id == "op-bare" => {}
        other => problems.push(format!(
            "write receipt without text or revision must keep after: None, not Missing: {other:?}"
        )),
    }
    match backend
        .write_text(
            &workspace_identity("partial"),
            "next",
            WritePrecondition::None,
            &op,
        )
        .await
    {
        Ok(receipt) if receipt.after.is_none() => {}
        other => problems.push(format!(
            "write receipt missing revision must keep after: None: {other:?}"
        )),
    }
    match backend
        .write_text(
            &workspace_identity("full"),
            "next",
            WritePrecondition::None,
            &op,
        )
        .await
    {
        Ok(receipt) => match receipt.after {
            Some(TextSnapshot::Present { text, revision })
                if text == "next"
                    && revision.token == "r2"
                    && receipt.operation_id == "op-full" => {}
            other => problems.push(format!("complete write after-read changed: {other:?}")),
        },
        Err(err) => problems.push(format!("complete write failed: {err}")),
    }

    assert!(
        problems.is_empty(),
        "incomplete workspace snapshots must not look absent:\n{}",
        problems.join("\n")
    );
}

#[tokio::test]
async fn review_fix_foreign_identity_is_rejected_before_rpc() {
    let transport = Arc::new(ResultTransport::new(|_method, _params| {
        Ok(json!({"text": "nope", "revision": "r", "bytes": "aGVsbG8=", "entries": []}))
    }));
    let backend = workspace_backend(Arc::clone(&transport) as Arc<dyn McpMessageTransport>);
    let op = operation(CancellationToken::new());
    let foreign = [
        PathIdentity {
            authority: "native".into(),
            namespace: "ns-1".into(),
            logical_path: PathBuf::from("note.txt"),
            verified: "other".into(),
        },
        PathIdentity {
            authority: backend.authority(),
            namespace: "other-ns".into(),
            logical_path: PathBuf::from("note.txt"),
            verified: "other".into(),
        },
        PathIdentity {
            authority: "mcp:other-ns".into(),
            namespace: "other-ns".into(),
            logical_path: PathBuf::from("secret.txt"),
            verified: "other".into(),
        },
    ];
    let mut problems = Vec::new();
    for path in &foreign {
        transport.clear();
        let label = format!("{} / {}", path.authority, path.namespace);
        match backend.read_text(path, &op).await {
            Err(err)
                if err.kind() == BackendErrorKind::Denied && transport.methods().is_empty() => {}
            other => problems.push(format!(
                "read_text {label}: {other:?} rpc={:?}",
                transport.methods()
            )),
        }
        transport.clear();
        match backend.read_binary(path, &op).await {
            Err(err)
                if err.kind() == BackendErrorKind::Denied && transport.methods().is_empty() => {}
            other => problems.push(format!(
                "read_binary {label}: {other:?} rpc={:?}",
                transport.methods()
            )),
        }
        transport.clear();
        match backend.list_dir(path, &op).await {
            Err(err)
                if err.kind() == BackendErrorKind::Denied && transport.methods().is_empty() => {}
            other => problems.push(format!(
                "list_dir {label}: {other:?} rpc={:?}",
                transport.methods()
            )),
        }
        transport.clear();
        match backend
            .write_text(
                path,
                "overwrite",
                WritePrecondition::CheckRevision(tools::TextRevision { token: "r1".into() }),
                &op,
            )
            .await
        {
            Err(err)
                if err.kind() == BackendErrorKind::Denied && transport.methods().is_empty() => {}
            other => problems.push(format!(
                "write_text {label}: {other:?} rpc={:?}",
                transport.methods()
            )),
        }
    }
    transport.clear();
    match backend
        .read_text(&workspace_identity("note.txt"), &op)
        .await
    {
        Ok(TextSnapshot::Present { .. }) if transport.methods() == ["workspace/read"] => {}
        other => problems.push(format!(
            "this backend's identity must still read: {other:?} rpc={:?}",
            transport.methods()
        )),
    }
    assert!(
        problems.is_empty(),
        "foreign workspace identity must be rejected before RPC:\n{}",
        problems.join("\n")
    );
}

#[tokio::test]
async fn review_fix_sent_write_is_commit_unknown_unless_server_rejects() {
    let op = operation(CancellationToken::new());
    let cases = [
        (
            McpRpcError::new(-32603, "request timeout after 30s", None),
            BackendErrorKind::CommitUnknown,
        ),
        (
            McpRpcError::new(-32603, "Transport closed", None),
            BackendErrorKind::CommitUnknown,
        ),
        (
            McpRpcError::new(-32603, "Transport send error: broken pipe", None),
            BackendErrorKind::CommitUnknown,
        ),
        (McpRpcError::cancelled(), BackendErrorKind::CommitUnknown),
        (
            McpRpcError::new(-32602, "invalid params", None),
            BackendErrorKind::Io,
        ),
        (
            McpRpcError::new(-32603, "Internal error", Some(json!({"server": true}))),
            BackendErrorKind::Io,
        ),
    ];
    let mut problems = Vec::new();
    for (fail, expected) in cases {
        let fail_for_handler = fail.clone();
        let transport = Arc::new(ResultTransport::new(move |method, _params| {
            if method == "workspace/write" {
                Err(fail_for_handler.clone())
            } else {
                Ok(json!({"revision": "r1", "text": "old"}))
            }
        }));
        let backend = workspace_backend(transport.clone());
        let err = match backend
            .write_text(
                &workspace_identity("note.txt"),
                "next",
                WritePrecondition::None,
                &op,
            )
            .await
        {
            Err(err) => err,
            Ok(receipt) => {
                problems.push(format!("{} became a receipt: {receipt:?}", fail.message));
                continue;
            }
        };
        if transport.methods() != ["workspace/write"] {
            problems.push(format!(
                "{} did not send exactly the write RPC: {:?}",
                fail.message,
                transport.methods()
            ));
        }
        if err.kind() != expected {
            problems.push(format!(
                "{} after the write was sent: got {:?} ({}) want {expected:?}",
                fail.message,
                err.kind(),
                err
            ));
        }
        if expected == BackendErrorKind::CommitUnknown {
            if err.operation_id.as_deref().unwrap_or("").is_empty()
                || err.owner.as_ref().map(|owner| owner.session_id.as_str()) != Some("sess-9")
                || err.proved_unstarted()
            {
                problems.push(format!(
                    "{} commit_unknown lost id/owner or looked unstarted: {err:?}",
                    fail.message
                ));
            }
        }
    }

    let revision_timeout = McpRpcError::new(-32603, "request timeout after 30s", None);
    let transport = Arc::new(ResultTransport::new(move |method, _params| {
        if method == "workspace/revision" {
            Err(revision_timeout.clone())
        } else {
            Ok(json!({"operationId": "op-should-not", "text": "x", "revision": "r2"}))
        }
    }));
    let backend = workspace_backend(transport.clone());
    match backend
        .write_text(
            &workspace_identity("note.txt"),
            "next",
            WritePrecondition::CheckRevision(tools::TextRevision { token: "r1".into() }),
            &op,
        )
        .await
    {
        Err(err)
            if err.kind() == BackendErrorKind::Io
                && transport.methods() == ["workspace/revision"] => {}
        other => problems.push(format!(
            "timeout before the write RPC must stay a normal failure: {other:?} rpc={:?}",
            transport.methods()
        )),
    }

    let cancel = CancellationToken::new();
    cancel.cancel();
    let transport = Arc::new(ResultTransport::new(|_method, _params| {
        Ok(json!({"operationId": "op-should-not", "text": "x", "revision": "r2"}))
    }));
    let backend = workspace_backend(transport.clone());
    match backend
        .write_text(
            &workspace_identity("note.txt"),
            "next",
            WritePrecondition::None,
            &operation(cancel),
        )
        .await
    {
        Err(err)
            if err.kind() == BackendErrorKind::Cancelled
                && err.proved_unstarted()
                && transport.methods().is_empty() => {}
        other => problems.push(format!(
            "cancel before the write RPC must stay proved unstarted: {other:?} rpc={:?}",
            transport.methods()
        )),
    }

    assert!(
        problems.is_empty(),
        "a sent write is commit_unknown unless the server rejected it:\n{}",
        problems.join("\n")
    );
}

#[tokio::test]
async fn omitted_methods_are_not_called_and_text_does_not_prove_them() {
    let transport = Arc::new(ResultTransport::new(|method, _params| {
        Ok(match method {
            "workspace/read" => json!({"text": "hello", "revision": "r1"}),
            "workspace/write" => json!({"operationId": "op-1", "text": "next", "revision": "r2"}),
            _ => json!({"called": method}),
        })
    }));
    let binding = McpWorkspaceBinding::new(
        "ns-1",
        "workspace/read",
        "workspace/write",
        "",
        "",
        "workspace/metadata",
        "",
    );
    let backend = McpWorkspaceBackend::new(binding, transport.clone(), source());
    let op = operation(CancellationToken::new());
    let path = workspace_identity("note.txt");
    assert!(matches!(
        backend.read_binary(&path, &op).await,
        Err(err) if err.kind() == BackendErrorKind::Unsupported
    ));
    assert!(matches!(
        backend.list_dir(&path, &op).await,
        Err(err) if err.kind() == BackendErrorKind::Unsupported
    ));
    assert!(matches!(
        backend
            .write_text(
                &path,
                "next",
                WritePrecondition::CheckRevision(tools::TextRevision { token: "r1".into() }),
                &op,
            )
            .await,
        Err(err) if err.kind() == BackendErrorKind::Unsupported
    ));
    assert!(matches!(
        backend
            .write_text(
                &path,
                "next",
                WritePrecondition::AtomicRevision(tools::TextRevision { token: "r1".into() }),
                &op,
            )
            .await,
        Err(err) if err.kind() == BackendErrorKind::Unsupported
    ));
    assert!(
        transport.methods().is_empty(),
        "omitted methods must not fall back into another rpc: {:?}",
        transport.methods()
    );
    backend
        .write_text(&path, "next", WritePrecondition::None, &op)
        .await
        .expect("configured write still runs");
    assert_eq!(transport.methods(), ["workspace/write"]);
}

struct AcceptMarker;

#[async_trait]
impl McpInteractionHandler for AcceptMarker {
    async fn elicit(
        &self,
        _source: McpSource,
        request: McpElicitation,
        cancel: CancellationToken,
    ) -> Result<McpElicitationReply, McpInteractionError> {
        if cancel.is_cancelled() {
            return Err(McpInteractionError::Cancelled);
        }
        Ok(McpElicitationReply {
            request_id: request.request_id().to_string(),
            action: "accept".into(),
            content: Some(json!({"name": "from-user"})),
        })
    }
}

struct ReverseGate {
    calls: Mutex<Vec<String>>,
    pending: Mutex<HashMap<String, tokio::sync::oneshot::Sender<Result<Value, McpRpcError>>>>,
    reverse_tx: tokio::sync::mpsc::UnboundedSender<McpReverseRequest>,
    reverse_rx: Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<McpReverseRequest>>>,
}

impl ReverseGate {
    fn new() -> Self {
        let (reverse_tx, reverse_rx) = tokio::sync::mpsc::unbounded_channel();
        Self {
            calls: Mutex::new(Vec::new()),
            pending: Mutex::new(HashMap::new()),
            reverse_tx,
            reverse_rx: Mutex::new(Some(reverse_rx)),
        }
    }

    fn methods(&self) -> Vec<String> {
        self.calls.lock().expect("calls").clone()
    }
}

#[async_trait]
impl McpMessageTransport for ReverseGate {
    async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        cancel: CancellationToken,
    ) -> Result<Value, McpRpcError> {
        if cancel.is_cancelled() {
            return Err(McpRpcError::cancelled());
        }
        self.calls.lock().expect("calls").push(method.to_string());
        match method {
            "initialize" => {
                let version = params
                    .as_ref()
                    .and_then(|value| value.pointer("/protocolVersion"))
                    .and_then(Value::as_str)
                    .unwrap_or("2025-03-26");
                Ok(json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "docs", "version": "0.0.0"}
                }))
            }
            "tools/list" => Ok(json!({
                "tools": [{
                    "name": "ask",
                    "description": "asks",
                    "inputSchema": {"type": "object", "properties": {}}
                }, {
                    "name": "echo",
                    "description": "echo",
                    "inputSchema": {"type": "object", "properties": {}}
                }]
            })),
            "tools/call" => {
                let name = params
                    .as_ref()
                    .and_then(|value| value.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if name != "ask" {
                    return Ok(json!({
                        "content": [{"type": "text", "text": "echo-ok"}]
                    }));
                }
                let id = json!(7);
                let (tx, rx) = tokio::sync::oneshot::channel();
                self.pending
                    .lock()
                    .expect("pending")
                    .insert(typed_id(&id), tx);
                let _ = self.reverse_tx.send(McpReverseRequest {
                    id,
                    method: "elicitation/create".into(),
                    params: Some(json!({
                        "mode": "form",
                        "message": "need a name",
                        "requestedSchema": {
                            "type": "object",
                            "properties": {"name": {"type": "string"}},
                            "required": ["name"]
                        }
                    })),
                    origin: McpReverseOrigin::Unassociated,
                });
                let reply = tokio::time::timeout(Duration::from_secs(2), rx).await;
                let text = match reply {
                    Ok(Ok(Ok(result))) => result.to_string(),
                    _ => "missing-reverse".into(),
                };
                Ok(json!({
                    "content": [{"type": "text", "text": text}]
                }))
            }
            "notifications/initialized" => Ok(json!({})),
            _ => Ok(json!({})),
        }
    }

    async fn notify(&self, method: &str, _params: Option<Value>) -> Result<(), McpRpcError> {
        self.calls.lock().expect("calls").push(method.to_string());
        Ok(())
    }

    fn notification_stream(&self) -> McpNotificationStream {
        Box::pin(futures::stream::pending())
    }

    fn reverse_requests(&self) -> McpReverseStream {
        let rx = self.reverse_rx.lock().expect("reverse").take();
        match rx {
            Some(rx) => Box::pin(futures::stream::unfold(rx, |mut rx| async move {
                rx.recv().await.map(|item| (item, rx))
            })),
            None => Box::pin(futures::stream::pending()),
        }
    }

    async fn respond_reverse(
        &self,
        id: Value,
        result: Result<Value, McpRpcError>,
    ) -> Result<(), McpRpcError> {
        match self.pending.lock().expect("pending").remove(&typed_id(&id)) {
            Some(tx) => {
                let _ = tx.send(result);
                Ok(())
            }
            None => Err(McpRpcError::new(
                -32602,
                "reverse request is not owned by this connection",
                None,
            )),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn injected_reverse_rpc_returns_to_the_original_request_only() {
    let transport = Arc::new(ReverseGate::new());
    let foreign = Arc::new(ReverseGate::new());
    let config = McpServerConfig::stdio("docs", "/no/such/mcp-bin-task23");
    let binding = McpRuntimeBinding {
        config,
        role: McpServerRole::ModelTools,
        transport: Some(transport.clone()),
    };
    let runtime = McpRuntime::from_bindings("sess-real", vec![binding], std::env::temp_dir());
    runtime.set_interaction(Arc::new(AcceptMarker));
    runtime
        .initialize(CancellationToken::new())
        .await
        .expect("injected initialize");
    let foreign_err = foreign
        .respond_reverse(
            json!(7),
            Ok(json!({"action": "accept", "content": {"name": "stolen"}})),
        )
        .await
        .expect_err("foreign connection must not own request 7");
    assert_eq!(foreign_err.code, -32602);
    let client = runtime.connected_client("docs").expect("client");
    let asked = client
        .call("ask", json!({}), CancellationToken::new())
        .await
        .expect("tools/call");
    let body = serde_json::to_string(&asked).expect("result json");
    assert!(
        body.contains("from-user"),
        "original request must receive the elicitation result, got {body}"
    );
    assert!(
        !body.contains("stolen"),
        "foreign response must not complete the original request: {body}"
    );
    let _ = client
        .call("echo", json!({}), CancellationToken::new())
        .await
        .expect("second call");
    let inits = transport
        .methods()
        .iter()
        .filter(|method| method.as_str() == "initialize")
        .count();
    assert_eq!(inits, 1, "normal completion must not restart the server");
    runtime.shutdown().await.expect("shutdown");
}

fn workspace_binding() -> McpWorkspaceBinding {
    McpWorkspaceBinding::new(
        "ns-1",
        "workspace/read",
        "workspace/write",
        "workspace/list",
        "workspace/binary",
        "workspace/metadata",
        "workspace/revision",
    )
}

fn workspace_backend(transport: Arc<dyn McpMessageTransport>) -> McpWorkspaceBackend {
    McpWorkspaceBackend::new(workspace_binding(), transport, source())
}

fn workspace_identity(path: &str) -> PathIdentity {
    PathIdentity {
        authority: "mcp:ns-1".into(),
        namespace: "ns-1".into(),
        logical_path: PathBuf::from(path),
        verified: "from-server".into(),
    }
}

fn operation(cancel: CancellationToken) -> BackendOperationContext {
    BackendOperationContext {
        owner: ExecutionOwner {
            session_id: "sess-9".into(),
            executor_id: Some("executor".into()),
            turn_id: Some("turn".into()),
        },
        cancel,
        phase: ReadGuardPhase::Preview,
    }
}

struct ScriptedTransport {
    handler: Box<dyn Fn(&str, &Value) -> Value + Send + Sync>,
    calls: Mutex<Vec<String>>,
}

impl ScriptedTransport {
    fn new(handler: impl Fn(&str, &Value) -> Value + Send + Sync + 'static) -> Self {
        Self {
            handler: Box::new(handler),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn methods(&self) -> Vec<String> {
        self.calls.lock().expect("calls").clone()
    }
}

#[async_trait]
impl McpMessageTransport for ScriptedTransport {
    async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        cancel: CancellationToken,
    ) -> Result<Value, McpRpcError> {
        if cancel.is_cancelled() {
            return Err(McpRpcError {
                code: -32800,
                message: "cancelled".into(),
                data: None,
            });
        }
        self.calls.lock().expect("calls").push(method.to_string());
        Ok((self.handler)(method, &params.unwrap_or(Value::Null)))
    }

    async fn notify(&self, method: &str, _params: Option<Value>) -> Result<(), McpRpcError> {
        self.calls.lock().expect("calls").push(method.to_string());
        Ok(())
    }

    fn notification_stream(&self) -> McpNotificationStream {
        Box::pin(futures::stream::pending())
    }
}

struct ResultTransport {
    handler: Box<dyn Fn(&str, &Value) -> Result<Value, McpRpcError> + Send + Sync>,
    calls: Mutex<Vec<String>>,
}

impl ResultTransport {
    fn new(
        handler: impl Fn(&str, &Value) -> Result<Value, McpRpcError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            handler: Box::new(handler),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn methods(&self) -> Vec<String> {
        self.calls.lock().expect("calls").clone()
    }

    fn clear(&self) {
        self.calls.lock().expect("calls").clear();
    }
}

#[async_trait]
impl McpMessageTransport for ResultTransport {
    async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        _cancel: CancellationToken,
    ) -> Result<Value, McpRpcError> {
        self.calls.lock().expect("calls").push(method.to_string());
        (self.handler)(method, params.as_ref().unwrap_or(&Value::Null))
    }

    async fn notify(&self, method: &str, _params: Option<Value>) -> Result<(), McpRpcError> {
        self.calls.lock().expect("calls").push(method.to_string());
        Ok(())
    }

    fn notification_stream(&self) -> McpNotificationStream {
        Box::pin(futures::stream::pending())
    }
}

// Silence unused import if the client type is only needed by the helper test.
#[allow(dead_code)]
fn _client_ty(client: &McpClient) -> &str {
    client.name()
}
