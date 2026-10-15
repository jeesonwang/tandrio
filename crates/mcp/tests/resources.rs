use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use mcp::{
    insert_controlled_tool, read_mcp_resource_tool, McpMessageTransport, McpNotification,
    McpNotificationStream, McpResourceAccess, McpResourceCatalog, McpResourceContent,
    McpResourceService, McpRpcError, McpServerRole, McpSource, ResourceToolConfig,
    MAX_RESOURCE_CONTENT_BYTES,
};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tools::{RegistrationAccess, ToolContext, ToolOrigin};

fn source() -> McpSource {
    McpSource {
        server: "docs".into(),
        session_id: "sess-1".into(),
    }
}

struct Scripted {
    calls: Mutex<Vec<(String, bool)>>,
    list_pages: AtomicUsize,
    body: Mutex<Value>,
}

impl Scripted {
    fn new(body: Value) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            list_pages: AtomicUsize::new(0),
            body: Mutex::new(body),
        }
    }

    fn methods(&self) -> Vec<String> {
        self.calls
            .lock()
            .expect("calls")
            .iter()
            .map(|(method, _)| method.clone())
            .collect()
    }

    fn set_body(&self, body: Value) {
        *self.body.lock().expect("body") = body;
    }
}

#[async_trait]
impl McpMessageTransport for Scripted {
    async fn request(
        &self,
        method: &str,
        _params: Option<Value>,
        cancel: CancellationToken,
    ) -> Result<Value, McpRpcError> {
        self.calls
            .lock()
            .expect("calls")
            .push((method.to_string(), cancel.is_cancelled()));
        if cancel.is_cancelled() {
            return Err(McpRpcError {
                code: -32800,
                message: "cancelled".into(),
                data: None,
            });
        }
        if method == "resources/list" {
            let page = self.list_pages.fetch_add(1, Ordering::SeqCst);
            if page == 0 {
                return Ok(json!({
                    "resources": [{"uri": "memo://note", "name": "note"}],
                    "nextCursor": "p2"
                }));
            }
            return Ok(json!({
                "resources": [
                    {"uri": "memo://note", "name": "note"},
                    {"uri": "memo://next", "name": "next"}
                ]
            }));
        }
        Ok(self.body.lock().expect("body").clone())
    }

    async fn notify(&self, method: &str, _params: Option<Value>) -> Result<(), McpRpcError> {
        self.calls
            .lock()
            .expect("calls")
            .push((method.to_string(), false));
        Ok(())
    }

    fn notification_stream(&self) -> McpNotificationStream {
        Box::pin(futures::stream::pending())
    }
}

fn roles(helper: bool) -> Arc<dyn Fn(&str) -> McpServerRole + Send + Sync> {
    Arc::new(move |server: &str| {
        if helper || server == "helper" {
            McpServerRole::WorkspaceHelper
        } else {
            McpServerRole::ModelTools
        }
    })
}

fn allow() -> Arc<dyn Fn(&str, &str) -> bool + Send + Sync> {
    Arc::new(|_, _| true)
}

fn text_body() -> Value {
    json!({
        "contents": [{
            "uri": "memo://note",
            "mimeType": "text/plain",
            "text": "hello-resource"
        }]
    })
}

#[tokio::test]
async fn resource_methods_share_transport_source_and_cancel() {
    let transport = Arc::new(Scripted::new(text_body()));
    let service = McpResourceService::new(transport.clone(), source()).with_blob_budget(32);
    assert_eq!(service.source().server, "docs");
    assert_eq!(service.source().session_id, "sess-1");
    assert_eq!(MAX_RESOURCE_CONTENT_BYTES, 512 * 1024 * 1024);

    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let err = service
        .read("docs", "memo://note", cancelled.clone())
        .await
        .expect_err("cancelled read");
    assert_eq!(err.code, -32800);
    assert!(transport.methods().is_empty());

    let page = service
        .list("docs", None, CancellationToken::new())
        .await
        .expect("list");
    assert_eq!(page.resources.len(), 1);
    assert_eq!(page.next_cursor.as_deref(), Some("p2"));
    let again = service
        .list("docs", Some("p2".into()), CancellationToken::new())
        .await
        .expect("list cursor");
    assert_eq!(again.resources.len(), 2);

    let contents = service
        .read("docs", "memo://note", CancellationToken::new())
        .await
        .expect("read");
    match &contents[0] {
        McpResourceContent::Text { text, .. } => assert_eq!(text, "hello-resource"),
        other => panic!("expected text, got {other:?}"),
    }
    let sub = service
        .subscribe("docs", "memo://note", CancellationToken::new())
        .await
        .expect("subscribe");
    let methods = transport.methods();
    assert_eq!(
        methods,
        vec![
            "resources/list".to_string(),
            "resources/list".to_string(),
            "resources/read".to_string(),
            "resources/subscribe".to_string(),
        ]
    );
    assert!(methods
        .iter()
        .all(|method| { method.starts_with("resources/") }));
    drop(sub);
}

#[tokio::test]
async fn model_tool_reads_resource_unless_permission_role_or_budget_blocks_it() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let uri = format!("http://{addr}/secret-body");
    let transport = Arc::new(Scripted::new(text_body()));
    let access = Arc::new(McpResourceService::new(transport.clone(), source()).with_blob_budget(8));
    let tool = read_mcp_resource_tool(ResourceToolConfig {
        access: access.clone(),
        role_of: roles(false),
        permit: allow(),
    });
    assert_eq!(tool.tool.id(), "read_mcp_resource");
    assert!(matches!(tool.origin, ToolOrigin::Builtin));
    assert!(matches!(tool.access, RegistrationAccess::Builtin));
    let parameters = tool.tool.definition().parameters;
    assert!(parameters["properties"]["server"].is_object());
    assert!(parameters["properties"]["uri"].is_object());
    let required = parameters["required"].as_array().expect("required");
    assert!(required.iter().any(|item| item == "server"));
    assert!(required.iter().any(|item| item == "uri"));

    let mut existing = vec![tool.clone()];
    let conflict = insert_controlled_tool(
        &mut existing,
        read_mcp_resource_tool(ResourceToolConfig {
            access: access.clone(),
            role_of: roles(false),
            permit: allow(),
        }),
    );
    assert!(
        conflict
            .unwrap_err()
            .to_string()
            .contains("duplicate tool name"),
        "name conflicts keep the existing tool"
    );
    assert_eq!(existing.len(), 1);
    assert_eq!(existing[0].tool.id(), "read_mcp_resource");

    let ctx = ToolContext::new(std::path::PathBuf::from("."), CancellationToken::new());
    let read = tool
        .tool
        .call(ctx.clone(), json!({"server": "docs", "uri": uri}))
        .await;
    assert!(read.ok, "{}", read.prompt_text);
    assert!(read.prompt_text.contains("hello-resource"));
    assert_eq!(
        transport
            .methods()
            .iter()
            .filter(|method| method.as_str() == "resources/read")
            .count(),
        1
    );
    let downloaded = tokio::time::timeout(Duration::from_millis(200), listener.accept()).await;
    assert!(
        downloaded.is_err(),
        "resource body fetch must not download the uri"
    );

    transport.calls.lock().expect("calls").clear();
    let denied = read_mcp_resource_tool(ResourceToolConfig {
        access: access.clone(),
        role_of: roles(false),
        permit: Arc::new(|_, _| false),
    });
    let blocked = denied
        .tool
        .call(ctx.clone(), json!({"server": "docs", "uri": uri}))
        .await;
    assert!(!blocked.ok);
    assert!(blocked.prompt_text.contains("permission denied"));
    assert!(
        transport.methods().is_empty(),
        "permission denial performs zero reads"
    );

    let helper = read_mcp_resource_tool(ResourceToolConfig {
        access: access.clone(),
        role_of: roles(true),
        permit: allow(),
    });
    let hidden = helper
        .tool
        .call(
            ctx.clone(),
            json!({"server": "helper", "uri": "memo://note"}),
        )
        .await;
    assert!(!hidden.ok, "{}", hidden.prompt_text);
    assert!(
        transport.methods().is_empty(),
        "WorkspaceHelper servers are not reachable from read_mcp_resource"
    );

    let blob = base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        b"0123456789abcdef",
    );
    transport.set_body(json!({
        "contents": [{
            "uri": "memo://bin",
            "mimeType": "application/octet-stream",
            "blob": blob
        }]
    }));
    let over = access
        .read("docs", "memo://bin", CancellationToken::new())
        .await
        .expect_err("blob over the content budget");
    assert!(!over.message.contains("0123456789abcdef"));
    transport.set_body(json!({
        "contents": [{
            "uri": "memo://bin",
            "mimeType": "application/octet-stream",
            "blob": base64::Engine::encode(&base64::engine::general_purpose::STANDARD, b"ok")
        }]
    }));
    let under = access
        .read("docs", "memo://bin", CancellationToken::new())
        .await
        .expect("blob under budget");
    match &under[0] {
        McpResourceContent::Blob { bytes, .. } => assert_eq!(bytes, b"ok"),
        other => panic!("expected blob, got {other:?}"),
    }
}

#[tokio::test]
async fn catalog_refreshes_and_cancelling_a_subscription_stops_it() {
    let transport = Arc::new(Scripted::new(text_body()));
    let access = Arc::new(McpResourceService::new(transport.clone(), source()));
    let catalog = McpResourceCatalog::new(access.clone());
    catalog
        .refresh("docs", CancellationToken::new())
        .await
        .expect("refresh");
    assert_eq!(catalog.resources().len(), 1);
    catalog.apply_notification(&McpNotification {
        method: "notifications/resources/list_changed".into(),
        params: None,
    });
    assert!(catalog.is_dirty());
    catalog
        .refresh("docs", CancellationToken::new())
        .await
        .expect("refresh after list changed");
    assert!(!catalog.is_dirty());
    assert_eq!(catalog.resources().len(), 2);
    catalog.apply_notification(&McpNotification {
        method: "notifications/resources/updated".into(),
        params: Some(json!({"uri": "memo://note"})),
    });
    assert_eq!(catalog.updates(), vec!["memo://note".to_string()]);

    let cancel = CancellationToken::new();
    let subscription = access
        .subscribe("docs", "memo://note", cancel.clone())
        .await
        .expect("subscribe");
    assert!(!subscription.is_stopped());
    cancel.cancel();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if transport
            .methods()
            .iter()
            .any(|method| method == "resources/unsubscribe")
            && subscription.is_stopped()
        {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!(
                "cancelling a subscription did not stop it: {:?}",
                transport.methods()
            );
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
