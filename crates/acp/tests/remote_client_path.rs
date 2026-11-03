#![cfg(unix)]
//! A remote editor path is checked by the configured workspace authority.
mod common;
use acp::{select_file_backend, FsCaps, ProtocolFlavor};
use async_trait::async_trait;
use mcp::{McpMessageTransport, McpNotificationStream, McpRpcError, McpWorkspaceBinding};
use serde_json::{json, Value};
use std::{
    os::unix::fs::symlink,
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};
use tokio_util::sync::CancellationToken;
use tools::{FileIntent, ToolContext, WorkspaceIdentity};

struct Verify {
    calls: AtomicUsize,
    version: AtomicUsize,
}
#[async_trait]
impl McpMessageTransport for Verify {
    async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        _cancel: CancellationToken,
    ) -> Result<Value, McpRpcError> {
        assert_eq!(method, "workspace/metadata");
        self.calls.fetch_add(1, Ordering::SeqCst);
        let params = params.unwrap();
        Ok(
            json!({"verified":format!("remote:{}:{}:{}", params["path"].as_str().unwrap(), params["intent"].as_str().unwrap(), self.version.load(Ordering::SeqCst)), "logicalPath":params["path"]}),
        )
    }
    async fn notify(&self, _method: &str, _params: Option<Value>) -> Result<(), McpRpcError> {
        Ok(())
    }
    fn notification_stream(&self) -> McpNotificationStream {
        Box::pin(futures::stream::pending())
    }
}

#[tokio::test]
async fn remote_editor_paths_need_remote_proof_and_ignore_local_symlinks() {
    let rig = common::runtime::AcpTestRig::start(ProtocolFlavor::V1).await;
    let home = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let root = home.path().join("workspace");
    std::fs::create_dir(&root).unwrap();
    symlink(outside.path(), root.join("project")).unwrap();
    let workspace = WorkspaceIdentity::new("remote".into(), root.clone(), vec![]).unwrap();
    let caps = FsCaps::new(true, true).with_peer(rig.gateway().peer(), "session");
    let verifier = Arc::new(Verify {
        calls: AtomicUsize::new(0),
        version: AtomicUsize::new(0),
    });
    let binding = McpWorkspaceBinding::new(
        "remote",
        "workspace/read",
        "workspace/write",
        "workspace/list",
        "workspace/binary",
        "workspace/metadata",
        "workspace/revision",
    )
    .with_transport(verifier.clone(), "session");
    let files = select_file_backend(caps.clone(), &workspace, Some(binding)).unwrap();
    let op = ToolContext::new(root.clone(), CancellationToken::new()).backend_operation();
    let path: PathBuf = root.join("project/note.txt");
    let identity = files
        .resolve(&path, FileIntent::Read, &op)
        .await
        .expect("remote service proves logical editor path");
    assert_eq!(identity.logical_path, path);
    assert!(identity.verified.starts_with("remote:"));
    assert!(
        verifier.calls.load(Ordering::SeqCst) > 0,
        "remote service actually checked identity"
    );
    let write_identity = files
        .resolve(&path, FileIntent::Write, &op)
        .await
        .expect("write authority proves path");
    assert_eq!(identity.verified, write_identity.verified, "read and write must share one stable path identity even if the service uses different roots");
    verifier.version.store(1, Ordering::SeqCst);
    let changed = files
        .read_text(&identity, &op)
        .await
        .expect_err("changed remote proof must reject before editor read");
    assert_eq!(changed.kind(), tools::BackendErrorKind::Conflict);
    assert_eq!(
        rig.pending_reverse_requests(),
        0,
        "unverified editor read is not sent"
    );
    assert!(files
        .resolve(
            &home.path().join("workspace-other/note"),
            FileIntent::Read,
            &op
        )
        .await
        .is_err());
    assert!(files
        .resolve(&root.join("../outside/note"), FileIntent::Read, &op)
        .await
        .is_err());
    let unverified = select_file_backend(caps, &workspace, None).unwrap();
    assert!(
        unverified
            .resolve(&path, FileIntent::Read, &op)
            .await
            .is_err(),
        "remote editor cannot invent path proof"
    );
}
