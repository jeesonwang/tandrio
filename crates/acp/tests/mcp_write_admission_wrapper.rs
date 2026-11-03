use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use mcp::{
    McpMessageTransport, McpNotificationStream, McpRpcError, McpSource, McpWorkspaceBackend,
    McpWorkspaceBinding,
};
use serde_json::{json, Value};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tools::{ExecutionOwner, FileBackend, ToolContext, WritePrecondition};

struct PendingWrite {
    entered: Notify,
    release: Notify,
}

#[async_trait]
impl McpMessageTransport for PendingWrite {
    async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        _: CancellationToken,
    ) -> Result<Value, McpRpcError> {
        match method {
            "workspace/metadata" => Ok(json!({
                "verified":"verified", "logicalPath":params.unwrap()["path"]
            })),
            "workspace/write" => {
                self.entered.notify_one();
                self.release.notified().await;
                Ok(json!({"operationId":"other-unconfirmed"}))
            }
            _ => panic!("unexpected method {method}"),
        }
    }

    async fn notify(&self, _: &str, _: Option<Value>) -> Result<(), McpRpcError> {
        Ok(())
    }

    fn notification_stream(&self) -> McpNotificationStream {
        Box::pin(futures::stream::pending())
    }
}

fn owner(session_id: &str) -> ExecutionOwner {
    ExecutionOwner {
        session_id: session_id.into(),
        executor_id: None,
        turn_id: None,
    }
}

#[tokio::test]
async fn split_backend_preserves_write_owner_and_other_unknown() {
    let namespace = "admission-split-wrapper";
    let path = PathBuf::from("/workspace/split-receipt.txt");
    let transport = Arc::new(PendingWrite {
        entered: Notify::new(),
        release: Notify::new(),
    });
    let binding = McpWorkspaceBinding::new(
        namespace,
        "workspace/read",
        "workspace/write",
        "workspace/list",
        "workspace/binary",
        "workspace/metadata",
        "workspace/revision",
    );
    let edit: Arc<dyn FileBackend> = Arc::new(McpWorkspaceBackend::new(
        binding,
        transport.clone(),
        McpSource {
            server: "workspace-test".into(),
            session_id: "session-1".into(),
        },
    ));
    let files = acp::with_standalone_reader(edit.clone(), edit);
    let context = ToolContext::new(PathBuf::from("/workspace"), CancellationToken::new())
        .with_files(files)
        .with_execution(owner("first"));
    let target = path.clone();
    let task = tokio::spawn(async move {
        context
            .commit_text(&target, "first", WritePrecondition::None)
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), transport.entered.notified())
        .await
        .unwrap();
    let authority = format!("mcp:{namespace}");
    tools::workspace_mutations().note_unconfirmed(
        &authority,
        &path,
        "other-unconfirmed",
        &owner("other"),
    );
    transport.release.notify_one();
    let result = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap();
    assert!(result.is_ok(), "confirmed write should succeed: {result:?}");
    assert!(
        tools::workspace_mutations().is_quarantined(&authority, &path),
        "SplitReadBackend must not let this receipt clear another unknown operation"
    );
    assert!(tools::workspace_mutations().clear_rejected(&authority, &path, "other-unconfirmed"));
    assert!(!tools::workspace_mutations().is_quarantined(&authority, &path));
}
