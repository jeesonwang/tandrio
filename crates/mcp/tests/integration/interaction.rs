use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use mcp::{
    dispatch_mcp_input, role_from_config, split_mcp_input, typed_id, McpElicitation,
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
        Ok(receipt)
            if receipt.after.is_none()
                && !receipt.after_invalid
                && receipt.operation_id == "op-bare" => {}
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
        Ok(receipt)
            if receipt.after.is_none()
                && receipt.after_invalid
                && receipt.operation_id == "op-partial" => {}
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
async fn workspace_rpc_errors_do_not_leak_into_tools_or_preview() {
    use tools::Tool;
    const CANARY: &str = "WORKSPACE_RPC_SECRET_CANARY_5517";
    let mut leaks = Vec::new();
    for (failed_method, action) in [
        ("workspace/metadata", "read_file"),
        ("workspace/metadata", "preview"),
        ("workspace/binary", "read_file"),
        ("workspace/read", "edit_file"),
        ("workspace/list", "list_dir"),
        ("workspace/list", "grep"),
        ("workspace/write", "write_file"),
        ("workspace/write", "edit_file"),
    ] {
        let transport = Arc::new(ResultTransport::new(move |method, params| {
            if method == failed_method {
                return Err(McpRpcError::new(
                    -32603,
                    format!("request timeout after 30s: {CANARY}"),
                    Some(json!({"private":[CANARY]})),
                ));
            }
            Ok(match method {
                "workspace/metadata" => {
                    json!({"verified":"verified", "logicalPath":params["path"]})
                }
                "workspace/read" if failed_method == "workspace/list" => json!({"missing":true}),
                "workspace/read" => json!({"text":"before", "revision":"r1"}),
                "workspace/revision" => json!({"revision":"r1"}),
                _ => json!({}),
            })
        }));
        let backend: Arc<dyn FileBackend> = Arc::new(workspace_backend(transport.clone()));
        let context =
            tools::ToolContext::new(PathBuf::from("/workspace"), CancellationToken::new())
                .with_files(backend)
                .with_execution(operation(CancellationToken::new()).owner);
        let path = format!("/workspace/{failed_method}-{action}").replace('/', "_");
        let logical = PathBuf::from("/workspace").join(&path);
        let shown = match action {
            "read_file" => {
                let result = tools::implementations::read_file::ReadFileTool
                    .run(
                        &context,
                        tools::implementations::read_file::ReadFileArgs {
                            file_path: path.clone(),
                            offset: None,
                            limit: None,
                        },
                    )
                    .await;
                assert!(!result.ok);
                result.prompt_text
            }
            "write_file" => {
                let result = tools::implementations::write_file::WriteFileTool
                    .run(
                        &context,
                        tools::implementations::write_file::WriteFileArgs {
                            file_path: path.clone(),
                            content: "after".into(),
                        },
                    )
                    .await;
                assert!(!result.ok);
                result.prompt_text
            }
            "edit_file" => {
                let result = tools::implementations::edit_file::EditFileTool
                    .run(
                        &context,
                        tools::implementations::edit_file::EditFileArgs {
                            file_path: path.clone(),
                            old_string: "before".into(),
                            new_string: "after".into(),
                            replace_all: false,
                        },
                    )
                    .await;
                assert!(!result.ok);
                result.prompt_text
            }
            "preview" => format!(
                "{:?}",
                tools::permission_preview(
                    &context,
                    "redact",
                    "edit_file",
                    &json!({"file_path":path,"old_string":"before","new_string":"after"})
                )
                .await
            ),
            "list_dir" => {
                let result = tools::implementations::list_dir::ListDirTool
                    .run(
                        &context,
                        tools::implementations::list_dir::ListDirArgs {
                            file_path: path.clone(),
                            limit: None,
                        },
                    )
                    .await;
                assert!(!result.ok);
                result.prompt_text
            }
            "grep" => {
                let result = tools::implementations::grep::GrepTool
                    .run(
                        &context,
                        serde_json::from_value(json!({"pattern":"before", "path":path})).unwrap(),
                    )
                    .await;
                assert!(!result.ok);
                result.prompt_text
            }
            _ => unreachable!(),
        };
        assert!(
            transport
                .methods()
                .iter()
                .any(|method| method == failed_method),
            "{action} did not reach {failed_method}"
        );
        if failed_method == "workspace/write" {
            assert!(
                shown.contains("commit unknown")
                    && shown.contains("write outcome is unconfirmed")
                    && shown.contains("mcp-write-")
                    && shown.contains("owned by sess-9"),
                "uncertain write identity must remain explicit: {shown}"
            );
            assert!(tools::workspace_mutations().is_quarantined(&"mcp:ns-1".to_string(), &logical));
            let retry = context
                .commit_text(&logical, "again", WritePrecondition::None)
                .await;
            assert!(matches!(retry, Err(ref error) if error.kind() == BackendErrorKind::Conflict));
            assert_eq!(
                transport
                    .methods()
                    .iter()
                    .filter(|method| method.as_str() == "workspace/write")
                    .count(),
                1,
                "quarantined write must not be sent again"
            );
        } else {
            assert!(
                shown.contains("file request failed"),
                "{action} must report the actual RPC error: {shown}"
            );
        }
        if shown.contains(CANARY) {
            leaks.push((failed_method, action));
        }
    }
    assert!(
        leaks.is_empty(),
        "workspace RPC secret reached model output or preview: {leaks:?}"
    );
}

#[tokio::test]
async fn workspace_grep_does_not_hide_failed_or_missing_files() {
    use tools::Tool;
    const CANARY: &str = "WORKSPACE_GREP_SECRET_CANARY_1037";
    let mut false_successes = Vec::new();
    for missing in [false, true] {
        let transport = Arc::new(ResultTransport::new(move |method, params| {
            let path = params["path"].as_str().unwrap_or("");
            Ok(match method {
                "workspace/metadata" => json!({"verified":"verified", "logicalPath":path}),
                "workspace/list" => json!({"entries":[
                    {"path":"/workspace/a.txt","kind":"file"},
                    {"path":"/workspace/b.txt","kind":"file"}]}),
                "workspace/read" if path.ends_with("/a.txt") => {
                    json!({"text":"unmatched", "revision":"r1"})
                }
                "workspace/read" if path.ends_with("/b.txt") && missing => json!({"missing":true}),
                "workspace/read" if path.ends_with("/b.txt") => {
                    return Err(McpRpcError::new(-32603, format!("private {CANARY}"), None))
                }
                "workspace/read" => json!({"missing":true}),
                _ => json!({}),
            })
        }));
        let backend: Arc<dyn FileBackend> = Arc::new(workspace_backend(transport.clone()));
        let context =
            tools::ToolContext::new(PathBuf::from("/workspace"), CancellationToken::new())
                .with_files(backend);
        let result = tools::implementations::grep::GrepTool
            .run(
                &context,
                serde_json::from_value(json!({"pattern":"target", "path":"/workspace"})).unwrap(),
            )
            .await;
        assert!(
            transport
                .methods()
                .iter()
                .filter(|method| method.as_str() == "workspace/read")
                .count()
                >= 3,
            "the listed files must actually be read"
        );
        if result.ok {
            false_successes.push(missing);
        }
        assert!(!result.prompt_text.contains(CANARY));
    }
    assert!(
        false_successes.is_empty(),
        "grep falsely succeeded after read error/missing: {false_successes:?}"
    );
}

#[tokio::test]
async fn workspace_list_rpc_error_does_not_claim_not_a_directory() {
    use tools::Tool;
    let transport = Arc::new(ResultTransport::new(|method, params| match method {
        "workspace/metadata" => Ok(json!({"verified":"verified", "logicalPath":params["path"]})),
        "workspace/list" => Err(McpRpcError::new(-32603, "private transport failure", None)),
        _ => Ok(json!({})),
    }));
    let backend: Arc<dyn FileBackend> = Arc::new(workspace_backend(transport.clone()));
    let context = tools::ToolContext::new(PathBuf::from("/workspace"), CancellationToken::new())
        .with_files(backend);
    let result = tools::implementations::list_dir::ListDirTool
        .run(
            &context,
            tools::implementations::list_dir::ListDirArgs {
                file_path: "/workspace".into(),
                limit: None,
            },
        )
        .await;
    assert!(transport
        .methods()
        .iter()
        .any(|method| method == "workspace/list"));
    assert!(!result.ok);
    assert!(
        result.prompt_text.contains("failed to list")
            && !result.prompt_text.contains("not a directory"),
        "an RPC failure does not establish path type: {}",
        result.prompt_text
    );
}

#[tokio::test]
async fn workspace_malformed_write_receipts_remain_unknown() {
    let cases = [
        json!(null),
        json!({}),
        json!({"error":{"message":"internal failure"}}),
        json!({"operationId":""}),
        json!({"operationId":7}),
        json!({"operationId":"op", "error":{"message":"internal failure"}}),
        json!({"operationId":"op", "isError":true}),
        json!({"operationId":"op1", "operation_id":"op2"}),
    ];
    for (index, response) in cases.into_iter().enumerate() {
        let contents = Arc::new(Mutex::new(String::from("before")));
        let written = contents.clone();
        let transport = Arc::new(ResultTransport::new(move |method, params| {
            Ok(match method {
                "workspace/metadata" => {
                    json!({"verified":"verified", "logicalPath":params["path"]})
                }
                "workspace/write" => {
                    *written.lock().unwrap() = params["text"].as_str().unwrap().to_string();
                    response.clone()
                }
                _ => json!({}),
            })
        }));
        let backend: Arc<dyn FileBackend> = Arc::new(workspace_backend(transport.clone()));
        let context =
            tools::ToolContext::new(PathBuf::from("/workspace"), CancellationToken::new())
                .with_files(backend)
                .with_execution(operation(CancellationToken::new()).owner);
        let path = PathBuf::from(format!("/workspace/malformed-write-{index}.txt"));
        let first = context
            .commit_text(&path, "first", WritePrecondition::None)
            .await;
        assert_eq!(
            &*contents.lock().unwrap(),
            "first",
            "the server side effect really happened"
        );
        let quarantined =
            tools::workspace_mutations().is_quarantined(&"mcp:ns-1".to_string(), &path);
        let second = context
            .commit_text(&path, "second", WritePrecondition::None)
            .await;
        let writes = transport
            .methods()
            .iter()
            .filter(|method| method.as_str() == "workspace/write")
            .count();
        assert!(matches!(first, Err(ref error) if error.kind() == BackendErrorKind::CommitUnknown
            && error.operation_id.as_deref().is_some_and(|id| !id.is_empty())
            && error.owner.as_ref().is_some_and(|owner| owner.session_id == "sess-9"))
            && quarantined && matches!(second, Err(ref error) if error.kind() == BackendErrorKind::Conflict)
            && writes == 1, "malformed write receipt case {index} must quarantine: first={first:?}, writes={writes}");
    }
}

#[tokio::test]
async fn workspace_malformed_directory_does_not_report_empty_success() {
    use tools::Tool;
    let cases = [
        json!({}),
        json!({"entries":null}),
        json!({"entries":{}}),
        json!({"entries":[null]}),
        json!({"entries":[{}]}),
        json!({"entries":[{"path":"", "kind":"file"}]}),
        json!({"entries":[{"path":"/workspace/a"}]}),
        json!({"entries":[{"path":"/workspace/a", "kind":"unknown"}]}),
        json!({"entries":[{"path":"/workspace/good", "kind":"file"}, {}]}),
        json!({"entries":[], "error":{"message":"unavailable"}}),
        json!({"entries":[], "isError":true}),
    ];
    let mut false_successes = Vec::new();
    for (index, response) in cases.into_iter().enumerate() {
        let transport = Arc::new(ResultTransport::new(move |method, params| {
            Ok(match method {
                "workspace/metadata" => {
                    json!({"verified":"verified", "logicalPath":params["path"]})
                }
                "workspace/read" => json!({"missing":true}),
                "workspace/list" => response.clone(),
                _ => json!({}),
            })
        }));
        let backend = Arc::new(workspace_backend(transport.clone()));
        let direct = backend
            .list_dir(
                &workspace_identity("/workspace"),
                &operation(CancellationToken::new()),
            )
            .await;
        let context =
            tools::ToolContext::new(PathBuf::from("/workspace"), CancellationToken::new())
                .with_files(backend);
        let list = tools::implementations::list_dir::ListDirTool
            .run(
                &context,
                tools::implementations::list_dir::ListDirArgs {
                    file_path: "/workspace".into(),
                    limit: None,
                },
            )
            .await;
        let grep = tools::implementations::grep::GrepTool
            .run(
                &context,
                serde_json::from_value(json!({"pattern":"target", "path":"/workspace"})).unwrap(),
            )
            .await;
        assert!(
            transport
                .methods()
                .iter()
                .filter(|method| method.as_str() == "workspace/list")
                .count()
                >= 3,
            "case {index}: direct, list and grep must reach the list RPC"
        );
        if direct.is_ok() || list.ok || grep.ok {
            false_successes.push((index, direct.is_ok(), list.ok, grep.ok));
        }
    }
    assert!(
        false_successes.is_empty(),
        "malformed directory responses were accepted: {false_successes:?}"
    );

    let transport = Arc::new(ResultTransport::new(|method, params| {
        Ok(match method {
            "workspace/metadata" => json!({"verified":"verified", "logicalPath":params["path"]}),
            "workspace/read" => json!({"missing":true}),
            "workspace/list" => json!({"entries":[]}),
            _ => json!({}),
        })
    }));
    let backend: Arc<dyn FileBackend> = Arc::new(workspace_backend(transport));
    let context = tools::ToolContext::new(PathBuf::from("/workspace"), CancellationToken::new())
        .with_files(backend);
    let list = tools::implementations::list_dir::ListDirTool
        .run(
            &context,
            tools::implementations::list_dir::ListDirArgs {
                file_path: "/workspace".into(),
                limit: None,
            },
        )
        .await;
    let grep = tools::implementations::grep::GrepTool
        .run(
            &context,
            serde_json::from_value(json!({"pattern":"target", "path":"/workspace"})).unwrap(),
        )
        .await;
    assert!(list.ok && grep.ok && grep.prompt_text.contains("No matches found"));
}

#[tokio::test]
async fn workspace_directory_entries_are_direct_children() {
    let cases = [
        json!({"entries":[{"path":"/workspace", "kind":"directory"}]}),
        json!({"entries":[{"path":"/workspace/../secret", "kind":"file"}]}),
        json!({"entries":[{"path":"../secret", "kind":"file"}]}),
        json!({"entries":[{"path":"/other/secret", "kind":"file"}]}),
        json!({"entries":[{"path":"/workspace/deep/file", "kind":"file"}]}),
        json!({"entries":[{"path":"/workspace/a", "kind":"file"}, {"path":"a", "kind":"file"}]}),
    ];
    let mut accepted = Vec::new();
    for (index, response) in cases.into_iter().enumerate() {
        let transport = Arc::new(ResultTransport::new(move |_, _| Ok(response.clone())));
        let backend = workspace_backend(transport.clone());
        let result = backend
            .list_dir(
                &workspace_identity("/workspace"),
                &operation(CancellationToken::new()),
            )
            .await;
        assert_eq!(transport.methods(), ["workspace/list"]);
        if result.is_ok() {
            accepted.push(index);
        }
    }
    assert!(
        accepted.is_empty(),
        "directory accepted non-child or duplicate entries: {accepted:?}"
    );

    let transport = Arc::new(ResultTransport::new(|_, _| {
        Ok(json!({"entries":[
            {"path":"note.txt", "kind":"file"},
            {"path":"/workspace/sub", "kind":"directory"},
            {"path":"link", "kind":"symlink"}
        ]}))
    }));
    let backend = workspace_backend(transport);
    let entries = backend
        .list_dir(
            &workspace_identity("/workspace"),
            &operation(CancellationToken::new()),
        )
        .await
        .unwrap();
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.path.clone())
            .collect::<Vec<_>>(),
        [
            PathBuf::from("/workspace/note.txt"),
            PathBuf::from("/workspace/sub"),
            PathBuf::from("/workspace/link")
        ]
    );
}

#[tokio::test]
async fn receipt_with_malformed_post_write_proof_keeps_commit_without_edit_evidence() {
    use tools::implementations::write_file::{WriteFileArgs, WriteFileTool};
    use tools::{
        file_read_digest, FileReadEvidence, FileReadPathMode, FileReadState, Tool, ToolContext,
    };
    for (after, expected) in [
        (json!({}), true),
        (json!({"text":"private divergence"}), false),
        (json!({"text":"private divergence","revision":7}), false),
        (
            json!({"text":"submitted","revision":"r1","missing":"invalid"}),
            false,
        ),
    ] {
        let transport = Arc::new(ResultTransport::new(move |method, params| {
            let response = match method {
                "workspace/metadata" => json!({"verified":"ok","logicalPath":params["path"]}),
                "workspace/read" => json!({"text":"old","revision":"r1"}),
                "workspace/revision" => json!({"revision":"r1"}),
                "workspace/write" => {
                    let mut receipt = after.clone();
                    receipt["operationId"] = json!("confirmed");
                    receipt
                }
                _ => panic!("unexpected {method}"),
            };
            Ok(response)
        }));
        let backend = workspace_backend(transport);
        let ctx = ToolContext::new(PathBuf::from("/workspace"), CancellationToken::new())
            .with_files(Arc::new(backend))
            .with_file_reads(FileReadPathMode::Logical, FileReadState::default());
        let path = std::path::Path::new("/workspace/note");
        ctx.file_reads
            .as_ref()
            .unwrap()
            .apply(&FileReadEvidence::Read {
                key: ctx.file_read_key(path).unwrap(),
                digest: file_read_digest("old"),
                total_lines: 1,
                covered_range: Some(1..=1),
                truncated_for_context: false,
                raw_digest: None,
                raw_len: None,
                byte_range: None,
                display_digest: None,
            });
        let result = WriteFileTool
            .run(
                &ctx,
                WriteFileArgs {
                    file_path: "note".into(),
                    content: "submitted".into(),
                },
            )
            .await;
        assert!(result.ok, "{result:?}");
        assert_eq!(result.file_read_evidence.is_some(), expected);
        assert!(!result.prompt_text.contains("private divergence"));
    }
}

#[tokio::test]
async fn workspace_valid_write_receipt_aliases_preserve_success_without_snapshot() {
    for response in [
        json!({"operationId":"op"}),
        json!({"operation_id":"op"}),
        json!({"operationId":"op", "operation_id":"op", "error":null, "isError":false}),
    ] {
        let transport = Arc::new(ResultTransport::new(move |_, _| Ok(response.clone())));
        let backend = workspace_backend(transport);
        let receipt = backend
            .write_text(
                &workspace_identity("/workspace/a"),
                "text",
                WritePrecondition::None,
                &operation(CancellationToken::new()),
            )
            .await
            .unwrap();
        assert_eq!(receipt.operation_id, "op");
        assert!(receipt.after.is_none());
    }
}

#[tokio::test]
async fn workspace_relative_directory_entries_obey_absolute_read_deny() {
    use tools::{
        PermissionPolicy, PermissionRule, ReadPathGuard, RuleAction, RuleTool, SessionPolicy, Tool,
    };
    let calls = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let recorded = calls.clone();
    let transport = Arc::new(ResultTransport::new(move |method, params| {
        let path = params["path"].as_str().unwrap_or("").to_string();
        recorded
            .lock()
            .unwrap()
            .push((method.to_string(), path.clone()));
        Ok(match method {
            "workspace/metadata" => json!({"verified":"verified", "logicalPath":path}),
            "workspace/list" => json!({"entries":[
                {"path":"secret.txt", "kind":"file"},
                {"path":"public.txt", "kind":"file"}]}),
            "workspace/read" if path == "/workspace" => json!({"missing":true}),
            "workspace/read" if path == "/workspace/public.txt" => {
                json!({"text":"needle public", "revision":"r1"})
            }
            "workspace/read" => json!({"text":"needle SECRET", "revision":"r1"}),
            _ => json!({}),
        })
    }));
    let policy = SessionPolicy {
        policy: PermissionPolicy::compile(&[PermissionRule {
            action: RuleAction::Deny,
            tool: RuleTool::Read,
            pattern: Some("/workspace/secret.txt".into()),
        }])
        .unwrap()
        .with_remote_paths(),
        ..Default::default()
    };
    let cwd = PathBuf::from("/workspace");
    let backend: Arc<dyn FileBackend> = Arc::new(workspace_backend(transport));
    let context = tools::ToolContext::new(cwd.clone(), CancellationToken::new())
        .with_files(backend)
        .with_guards(Some(ReadPathGuard::from_policy(&policy, cwd)), None);
    let list = tools::implementations::list_dir::ListDirTool
        .run(
            &context,
            tools::implementations::list_dir::ListDirArgs {
                file_path: "/workspace".into(),
                limit: None,
            },
        )
        .await;
    let grep = tools::implementations::grep::GrepTool
        .run(
            &context,
            serde_json::from_value(json!({"pattern":"needle", "path":"/workspace"})).unwrap(),
        )
        .await;
    assert!(
        list.ok
            && list.prompt_text.contains("public.txt")
            && !list.prompt_text.contains("secret.txt"),
        "list={list:?}"
    );
    assert!(
        grep.ok
            && grep.prompt_text.contains("needle public")
            && !grep.prompt_text.contains("SECRET"),
        "grep={grep:?}"
    );
    let calls = calls.lock().unwrap();
    assert!(calls
        .iter()
        .any(|(method, path)| method == "workspace/read" && path == "/workspace/public.txt"));
    assert!(
        !calls
            .iter()
            .any(|(method, path)| method == "workspace/read" && path == "/workspace/secret.txt"),
        "denied content was read: {calls:?}"
    );
}

#[tokio::test]
async fn workspace_failure_indicators_never_count_as_success() {
    let mut accepted = Vec::new();
    for failed_method in [
        "workspace/metadata",
        "workspace/read",
        "workspace/binary",
        "workspace/revision",
    ] {
        for indicator in ["error", "isError"] {
            let transport = Arc::new(ResultTransport::new(move |method, params| {
                let mut response = match method {
                    "workspace/metadata" => json!({"verified":"ok", "logicalPath":params["path"]}),
                    "workspace/read" => json!({"text":"private", "revision":"r1"}),
                    "workspace/binary" => json!({"bytes":"cHJpdmF0ZQ=="}),
                    "workspace/revision" => json!({"revision":"r1"}),
                    "workspace/write" => json!({"operationId":"should-not-write"}),
                    _ => json!({}),
                };
                if method == failed_method {
                    response[indicator] = if indicator == "error" {
                        json!({"message":"failure"})
                    } else {
                        json!(true)
                    };
                }
                Ok(response)
            }));
            let backend = workspace_backend(transport.clone());
            let op = operation(CancellationToken::new());
            let identity = workspace_identity("/workspace/a.txt");
            let result = match failed_method {
                "workspace/metadata" => backend
                    .resolve(&identity.logical_path, FileIntent::Read, &op)
                    .await
                    .map(|_| ()),
                "workspace/read" => backend.read_text(&identity, &op).await.map(|_| ()),
                "workspace/binary" => backend.read_binary(&identity, &op).await.map(|_| ()),
                "workspace/revision" => backend
                    .write_text(
                        &identity,
                        "replacement",
                        WritePrecondition::CheckRevision(tools::TextRevision {
                            token: "r1".into(),
                        }),
                        &op,
                    )
                    .await
                    .map(|_| ()),
                _ => unreachable!(),
            };
            let methods = transport.methods();
            assert!(methods.iter().any(|method| method == failed_method));
            if result.is_ok() || methods.iter().any(|method| method == "workspace/write") {
                accepted.push((failed_method, indicator, methods));
            }
        }
    }
    assert!(
        accepted.is_empty(),
        "workspace failure indicators became success or allowed a write: {accepted:?}"
    );
}

#[tokio::test]
async fn dropped_inflight_workspace_write_stays_quarantined() {
    struct PendingWriteTransport {
        writes: std::sync::atomic::AtomicUsize,
        sent: tokio::sync::Notify,
        reply: tokio::sync::Notify,
    }
    #[async_trait]
    impl McpMessageTransport for PendingWriteTransport {
        async fn request(
            &self,
            method: &str,
            params: Option<Value>,
            _: CancellationToken,
        ) -> Result<Value, McpRpcError> {
            match method {
                "workspace/metadata" => {
                    Ok(json!({"verified":"verified", "logicalPath":params.unwrap()["path"]}))
                }
                "workspace/write" => {
                    self.writes
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    self.sent.notify_one();
                    self.reply.notified().await;
                    Ok(json!({"operationId":"late-receipt"}))
                }
                _ => Ok(json!({})),
            }
        }
        async fn notify(&self, _: &str, _: Option<Value>) -> Result<(), McpRpcError> {
            Ok(())
        }
        fn notification_stream(&self) -> McpNotificationStream {
            Box::pin(futures::stream::pending())
        }
    }
    let transport = Arc::new(PendingWriteTransport {
        writes: std::sync::atomic::AtomicUsize::new(0),
        sent: tokio::sync::Notify::new(),
        reply: tokio::sync::Notify::new(),
    });
    let backend: Arc<dyn FileBackend> = Arc::new(workspace_backend(transport.clone()));
    let context = tools::ToolContext::new(PathBuf::from("/workspace"), CancellationToken::new())
        .with_files(backend)
        .with_execution(operation(CancellationToken::new()).owner);
    let path = PathBuf::from("/workspace/dropped-inflight-write.txt");
    let first_context = context.clone();
    let first_path = path.clone();
    let first = tokio::spawn(async move {
        first_context
            .commit_text(&first_path, "first", WritePrecondition::None)
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), transport.sent.notified())
        .await
        .expect("first write was not sent");
    first.abort();
    let _ = first.await;
    let quarantined = tools::workspace_mutations().is_quarantined(&"mcp:ns-1".to_string(), &path);
    let second_path = path.clone();
    let mut second = tokio::spawn(async move {
        context
            .commit_text(&second_path, "second", WritePrecondition::None)
            .await
    });
    let second_result = tokio::time::timeout(Duration::from_millis(100), &mut second).await;
    let rejected = matches!(second_result, Ok(Ok(Err(ref error))) if error.kind() == BackendErrorKind::Conflict);
    if !second.is_finished() {
        second.abort();
        let _ = second.await;
    }
    let writes = transport.writes.load(std::sync::atomic::Ordering::SeqCst);
    assert!(quarantined && rejected && writes == 1,
        "dropping a sent write must preserve isolation: quarantined={quarantined}, rejected={rejected}, writes={writes}");
}

#[tokio::test]
async fn workspace_error_after_write_keeps_path_quarantined() {
    for (index, code) in [-32603, -32602, -32000].into_iter().enumerate() {
        let contents = Arc::new(Mutex::new(String::from("before")));
        let written = contents.clone();
        let transport = Arc::new(ResultTransport::new(move |method, params| match method {
            "workspace/metadata" => {
                Ok(json!({"verified":"verified", "logicalPath":params["path"]}))
            }
            "workspace/write" => {
                *written.lock().unwrap() = params["text"].as_str().unwrap().to_string();
                Err(McpRpcError::new(
                    code,
                    "server error",
                    Some(json!({"server":true})),
                ))
            }
            _ => Ok(json!({})),
        }));
        let backend: Arc<dyn FileBackend> = Arc::new(workspace_backend(transport.clone()));
        let context =
            tools::ToolContext::new(PathBuf::from("/workspace"), CancellationToken::new())
                .with_files(backend)
                .with_execution(operation(CancellationToken::new()).owner);
        let path = PathBuf::from(format!("/workspace/uncertain-write-{index}.txt"));
        let first = context
            .commit_text(&path, "first", WritePrecondition::None)
            .await
            .unwrap_err();
        assert_eq!(
            &*contents.lock().unwrap(),
            "first",
            "the server side effect really happened"
        );
        let quarantined =
            tools::workspace_mutations().is_quarantined(&"mcp:ns-1".to_string(), &path);
        let second = context
            .commit_text(&path, "second", WritePrecondition::None)
            .await;
        let write_count = transport
            .methods()
            .iter()
            .filter(|method| method.as_str() == "workspace/write")
            .count();
        assert!(first.kind() == BackendErrorKind::CommitUnknown && quarantined
            && matches!(second, Err(ref error) if error.kind() == BackendErrorKind::Conflict)
            && write_count == 1,
            "post-write error {code} must remain unknown and prevent retry: first={:?}, quarantined={quarantined}, writes={write_count}", first.kind());
    }
}

#[tokio::test]
async fn review_fix_sent_write_errors_are_commit_unknown() {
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
            BackendErrorKind::CommitUnknown,
        ),
        (
            McpRpcError::new(-32603, "Internal error", Some(json!({"server": true}))),
            BackendErrorKind::CommitUnknown,
        ),
    ];
    let mut problems = Vec::new();
    for (case_index, (fail, expected)) in cases.into_iter().enumerate() {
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
                &workspace_identity(&format!("note-sent-error-{case_index}.txt")),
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
        if expected == BackendErrorKind::CommitUnknown
            && (err.operation_id.as_deref().unwrap_or("").is_empty()
                || err.owner.as_ref().map(|owner| owner.session_id.as_str()) != Some("sess-9")
                || err.proved_unstarted())
        {
            problems.push(format!(
                "{} commit_unknown lost id/owner or looked unstarted: {err:?}",
                fail.message
            ));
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
        "a sent write error is commit_unknown without proof of no side effect:\n{}",
        problems.join("\n")
    );
}

#[tokio::test]
async fn create_if_absent_rejects_contradictory_missing_true_with_revision() {
    let transport = Arc::new(ResultTransport::new(|method, _params| {
        Ok(match method {
            "workspace/revision" => json!({"missing": true, "revision": "rev-1"}),
            other => json!({"unexpected": other}),
        })
    }));
    let backend = workspace_backend(transport.clone());
    let err = backend
        .write_text(
            &workspace_identity("create-if-absent-contradictory.txt"),
            "new body",
            WritePrecondition::CreateIfAbsent,
            &operation(CancellationToken::new()),
        )
        .await
        .unwrap_err();
    assert_eq!(err.kind(), BackendErrorKind::Io);
    assert_eq!(transport.methods(), vec!["workspace/revision"]);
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
    no_notifications: bool,
    stalled: Option<tokio::sync::mpsc::UnboundedSender<CancellationToken>>,
}

impl ReverseGate {
    fn new() -> Self {
        let (reverse_tx, reverse_rx) = tokio::sync::mpsc::unbounded_channel();
        Self {
            calls: Mutex::new(Vec::new()),
            pending: Mutex::new(HashMap::new()),
            reverse_tx,
            reverse_rx: Mutex::new(Some(reverse_rx)),
            no_notifications: false,
            stalled: None,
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
                if name == "stall" {
                    // An injected provider can ignore its cancellation token.
                    let dropped = CancellationToken::new();
                    self.stalled
                        .as_ref()
                        .unwrap()
                        .send(dropped.clone())
                        .unwrap();
                    let _guard = dropped.drop_guard();
                    return std::future::pending().await;
                }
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
        if self.no_notifications {
            Box::pin(futures::stream::empty())
        } else {
            Box::pin(futures::stream::pending())
        }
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

#[tokio::test]
async fn injected_cancellation_stays_in_the_local_request_id_space() {
    let transport = Arc::new(ReverseGate::new());
    let client = mcp::McpClient::connect_injected_with_handler(
        McpServerConfig::stdio("docs", "unused"),
        transport.clone(),
        CancellationToken::new(),
        "sess",
        Arc::new(AcceptMarker),
    )
    .await
    .unwrap();
    let peer = client.message_transport();
    for id in [json!(42), json!("42")] {
        peer.notify("notifications/cancelled", Some(json!({"requestId":id})))
            .await
            .unwrap();
    }
    peer.notify("notifications/custom", None).await.unwrap();
    client.shutdown().await.unwrap();
    let methods = transport.methods();
    assert!(methods.iter().any(|name| name == "notifications/custom"));
    assert!(!methods.iter().any(|name| name == "notifications/cancelled"));
}

#[tokio::test]
async fn injected_reverse_requests_survive_optional_notification_eof() {
    let transport = ReverseGate {
        no_notifications: true,
        ..ReverseGate::new()
    };
    let client = mcp::McpClient::connect_injected_with_handler(
        McpServerConfig::stdio("docs", "unused"),
        Arc::new(transport),
        CancellationToken::new(),
        "sess",
        Arc::new(AcceptMarker),
    )
    .await
    .unwrap();
    let reply = client
        .call("ask", json!({}), CancellationToken::new())
        .await
        .unwrap();
    client.shutdown().await.unwrap();
    assert!(serde_json::to_string(&reply).unwrap().contains("from-user"));
}

async fn stalled_client() -> (
    Arc<mcp::McpClient>,
    tokio::sync::mpsc::UnboundedReceiver<CancellationToken>,
) {
    let (tx, started) = tokio::sync::mpsc::unbounded_channel();
    let transport = ReverseGate {
        stalled: Some(tx),
        ..ReverseGate::new()
    };
    let client = mcp::McpClient::connect_injected_with_handler(
        McpServerConfig::stdio("docs", "unused"),
        Arc::new(transport),
        CancellationToken::new(),
        "sess",
        Arc::new(AcceptMarker),
    )
    .await
    .unwrap();
    (client, started)
}

#[tokio::test]
async fn shutdown_ends_live_and_late_subscriptions_with_client_handles_retained() {
    use futures::StreamExt;

    let (client, _) = stalled_client().await;
    let peer = client.message_transport();
    let mut notifications = peer.notification_stream();
    let mut changed = client.list_changed();
    assert!(futures::poll!(notifications.next()).is_pending());
    assert!(!changed.has_changed().unwrap());
    client.shutdown().await.unwrap();

    tokio::time::timeout(Duration::from_secs(2), async {
        assert_eq!(notifications.next().await, None);
        assert!(changed.changed().await.is_err());
        assert_eq!(peer.notification_stream().next().await, None);
        assert!(client.list_changed().changed().await.is_err());
    })
    .await
    .expect("client handles kept the closed connection's subscriptions alive");
}

#[tokio::test]
async fn dropped_tool_call_releases_the_injected_request() {
    let (client, mut started) = stalled_client().await;
    let mut call = Box::pin(client.call("stall", json!({}), CancellationToken::new()));
    let dropped = tokio::select! {
        result = &mut call => panic!("unexpected response: {result:?}"),
        request = started.recv() => request.unwrap(),
    };
    drop(call);
    tokio::time::timeout(Duration::from_secs(2), dropped.cancelled())
        .await
        .expect("dropping the caller must cancel the pending RPC");
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn injected_cancellation_reply_does_not_retire_unrelated_scopes() {
    let (client, mut started) = stalled_client().await;
    client
        .call("ask", json!({}), CancellationToken::new())
        .await
        .unwrap();
    let cancel = CancellationToken::new();
    let mut call = Box::pin(client.call("stall", json!({}), cancel.clone()));
    let dropped = tokio::select! {
        result = &mut call => panic!("unexpected response: {result:?}"),
        request = started.recv() => request.unwrap(),
    };
    cancel.cancel();
    assert!(matches!(call.await, Err(mcp::McpError::Cancelled)));
    tokio::time::timeout(Duration::from_secs(2), dropped.cancelled())
        .await
        .unwrap();
    client
        .call("ask", json!({}), CancellationToken::new())
        .await
        .unwrap();
    let events = client.elicitation_events();
    client.shutdown().await.unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].generation, events[1].generation);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn injected_cancel_and_shutdown_release_stalled_requests_under_load() {
    let (client, mut started) = stalled_client().await;
    for shutdown in [false, true] {
        let cancel = CancellationToken::new();
        let mut calls = tokio::task::JoinSet::new();
        for _ in 0..64 {
            let client = Arc::clone(&client);
            let cancel = cancel.clone();
            calls.spawn(async move { client.call("stall", json!({}), cancel).await });
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut dropped = Vec::new();
            for _ in 0..64 {
                dropped.push(started.recv().await.unwrap());
            }
            if shutdown {
                client.shutdown().await.unwrap();
            } else {
                cancel.cancel();
            }
            while let Some(call) = calls.join_next().await {
                assert!(matches!(call.unwrap(), Err(mcp::McpError::Cancelled)));
            }
            for request in dropped {
                request.cancelled().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("stalled requests retained after shutdown={shutdown}"));
        if !shutdown {
            client
                .call("echo", json!({}), CancellationToken::new())
                .await
                .unwrap();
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

type ScriptedHandler = Box<dyn Fn(&str, &Value) -> Value + Send + Sync>;
type ResultHandler = Box<dyn Fn(&str, &Value) -> Result<Value, McpRpcError> + Send + Sync>;

struct ScriptedTransport {
    handler: ScriptedHandler,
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
    handler: ResultHandler,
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
