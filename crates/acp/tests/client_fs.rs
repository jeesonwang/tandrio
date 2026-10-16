//! Editor buffers stay off the agent disk. One backend serves before, preview, commit, and after.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use acp::{select_file_backend, ClientFileBackend, FsCaps, ProtocolFlavor};
use async_trait::async_trait;
use mcp::{McpMessageTransport, McpNotificationStream, McpRpcError, McpWorkspaceBinding};
use serde_json::{json, Value};
use shell::ChangesLedger;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tools::{
    workspace_mutations, BackendErrorKind, ExecutionOwner, FileBackend, FileChangeCall, FileIntent,
    PathIdentity, SessionPolicy, TextSnapshot, Tool, ToolContext, WritePathGuard,
    WritePrecondition,
};

mod common;

use common::runtime::AcpTestRig;

const EDITOR_BEFORE: &str = "unsaved original";
const EDITOR_AFTER: &str = "unsaved changed";
const DISK_ORIGINAL: &str = "disk original";
const UNICODE_CRLF: &str = "héllo\r\n世界";

struct Editor {
    files: Mutex<BTreeMap<String, String>>,
    answered: Mutex<HashSet<String>>,
    held: Mutex<Vec<Value>>,
}

impl Editor {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            files: Mutex::new(BTreeMap::new()),
            answered: Mutex::new(HashSet::new()),
            held: Mutex::new(Vec::new()),
        })
    }

    fn insert(self: &Arc<Self>, path: &Path, text: &str) -> Arc<Self> {
        self.files
            .lock()
            .expect("editor")
            .insert(path.display().to_string(), text.to_string());
        Arc::clone(self)
    }

    fn note_answered(&self, id: &Value) {
        self.answered
            .lock()
            .expect("answered")
            .insert(id.to_string());
    }

    fn text(&self, path: &Path) -> String {
        let files = self.files.lock().expect("editor");
        lookup(&files, &path.display().to_string()).unwrap_or_default()
    }
}

struct CountingTransport {
    calls: AtomicUsize,
}

#[async_trait]
impl McpMessageTransport for CountingTransport {
    async fn request(
        &self,
        _method: &str,
        _params: Option<Value>,
        _cancel: CancellationToken,
    ) -> Result<Value, McpRpcError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(json!({"text": "mcp", "revision": "r", "entries": [], "bytes": "YQ=="}))
    }

    async fn notify(&self, _method: &str, _params: Option<Value>) -> Result<(), McpRpcError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn notification_stream(&self) -> McpNotificationStream {
        Box::pin(futures::stream::pending())
    }
}

#[derive(Clone, Copy)]
enum Drive {
    All,
    HoldWrites,
}

#[tokio::test]
async fn unsaved_buffer_and_four_capability_combinations() {
    let mut rig = AcpTestRig::start(ProtocolFlavor::V1).await;
    let cwd = std::fs::canonicalize(rig.cwd()).unwrap();
    let note = cwd.join("note.txt");
    let unicode = cwd.join("unicode.txt");
    let timeout_path = cwd.join("timeout.txt");
    std::fs::write(&note, DISK_ORIGINAL).unwrap();
    std::fs::write(&unicode, "disk-unicode").unwrap();
    std::fs::write(&timeout_path, "timeout-disk").unwrap();
    let editor = Editor::new()
        .insert(&note, EDITOR_BEFORE)
        .insert(&unicode, UNICODE_CRLF)
        .insert(&timeout_path, "timeout-before");
    let workspace = tools::WorkspaceIdentity::new("editor-ns".into(), cwd.clone(), vec![]).unwrap();
    let peer = rig.gateway().peer();
    let client_caps = FsCaps::new(true, true)
        .with_peer(peer.clone(), "sess-editor")
        .with_timeout(Duration::from_secs(5));
    let transport = Arc::new(CountingTransport {
        calls: AtomicUsize::new(0),
    });
    let same_origin = McpWorkspaceBinding::new(
        "editor-ns",
        "workspace/read",
        "workspace/write",
        "workspace/list",
        "workspace/binary",
        "workspace/metadata",
        "workspace/revision",
    )
    .with_transport(transport.clone(), "sess-editor");
    let foreign = McpWorkspaceBinding::new(
        "other-ns",
        "workspace/read",
        "workspace/write",
        "",
        "",
        "workspace/metadata",
        "",
    )
    .with_transport(transport.clone(), "sess-editor");
    let omitted_write = McpWorkspaceBinding::new(
        "editor-ns",
        "workspace/read",
        "",
        "",
        "",
        "workspace/metadata",
        "",
    )
    .with_transport(transport.clone(), "sess-editor");

    let both = select_file_backend(client_caps.clone(), &workspace, Some(foreign.clone()))
        .expect("both caps use the client");
    assert_eq!(both.authority(), "client");
    assert!(!both.disk_edit());
    let read_only = select_file_backend(FsCaps::new(true, false), &workspace, Some(same_origin))
        .expect("read-only prefers same-origin mcp");
    assert_eq!(read_only.authority(), "mcp:editor-ns");
    let write_only = select_file_backend(FsCaps::new(false, true), &workspace, None)
        .expect("write-only without mcp is a disk edit");
    assert_eq!(write_only.authority(), "native");
    assert!(write_only.disk_edit());
    let omitted = select_file_backend(FsCaps::new(true, false), &workspace, Some(omitted_write))
        .expect("omitted mcp write falls back to one native disk edit");
    assert!(omitted.disk_edit());
    assert_eq!(omitted.authority(), "native");
    let v2 = select_file_backend(
        FsCaps::new(true, true)
            .v2()
            .with_peer(peer.clone(), "sess-editor"),
        &workspace,
        None,
    )
    .expect("v2 stays on native");
    assert_eq!(v2.authority(), "native");
    assert!(!v2.disk_edit());
    let inconsistent = select_file_backend(FsCaps::new(true, true), &workspace, Some(foreign));
    assert!(
        inconsistent.is_err(),
        "both caps without a client peer fail before a side effect"
    );
    assert_eq!(transport.calls.load(Ordering::SeqCst), 0);
    assert_eq!(std::fs::read_to_string(&note).unwrap(), DISK_ORIGINAL);

    let op = operation();
    match v2.read_text(&native_identity(&workspace, &note), &op).await {
        Ok(TextSnapshot::Present { text, .. }) => assert_eq!(text, DISK_ORIGINAL),
        other => panic!("v2 native read must see the disk, not the editor: {other:?}"),
    }
    let v2_client = ClientFileBackend::new(
        peer.clone(),
        "sess-editor".into(),
        workspace.clone(),
        FsCaps::new(true, true).v2(),
    );
    let v2_id = v2_client
        .resolve(&note, FileIntent::Read, &op)
        .await
        .expect("resolve does not call the client");
    assert!(v2_client.read_text(&v2_id, &op).await.is_err());
    assert!(v2_client
        .write_text(&v2_id, "nope", WritePrecondition::None, &op)
        .await
        .is_err());

    rig.set_client_capabilities(json!({"fs": {"readTextFile": true, "writeTextFile": true}}));
    let init = rig.initialize().await;
    assert!(init.get("result").is_some(), "{init}");
    assert_eq!(
        fs_count(&rig, "fs/read_text_file") + fs_count(&rig, "fs/write_text_file"),
        0
    );

    let backend = Arc::new(ClientFileBackend::new(
        peer,
        "sess-editor".into(),
        workspace.clone(),
        client_caps,
    ));
    let (mut ctx, ledger) = context(&cwd, backend.clone());
    let args = serde_json::json!({
        "file_path": "note.txt",
        "old_string": EDITOR_BEFORE,
        "new_string": EDITOR_AFTER,
    });
    let ctx_preview = ctx.clone();
    let preview_task = tokio::spawn(async move {
        tools::permission_preview(&ctx_preview, "edit-1", "search_replace", &args).await
    });
    let permission = drive(&mut rig, &editor, Drive::All, preview_task).await;
    let permission_before = deleted_line(&permission);
    assert_eq!(permission_before, EDITOR_BEFORE);
    assert!(
        permission
            .display
            .as_ref()
            .and_then(|display| match display {
                tools::ToolDisplayData::Edit(edit) => edit.hunks.first(),
                _ => None,
            })
            .and_then(|hunk| hunk
                .lines
                .iter()
                .find(|line| { matches!(line.kind, tools::DiffLineKind::Delete) }))
            .and_then(|line| line.old_line)
            == Some(1),
        "line numbers are one-based: {permission:?}"
    );
    let disk_preview = tools::permission_preview(
        &ToolContext::new(cwd.clone(), CancellationToken::new()).with_files(write_only),
        "disk-1",
        "search_replace",
        &serde_json::json!({
            "file_path": "note.txt",
            "old_string": DISK_ORIGINAL,
            "new_string": "disk changed",
        }),
    )
    .await;
    assert!(
        disk_preview.summary.contains("disk edit"),
        "shared-path native fallback is marked as a disk edit: {}",
        disk_preview.summary
    );
    assert_eq!(std::fs::read_to_string(&note).unwrap(), DISK_ORIGINAL);

    ctx.change_call = Some(FileChangeCall {
        executor_session_id: "sess-editor".into(),
        turn_id: "turn-1".into(),
        call_id: "edit-1".into(),
    });
    let ctx_tool = ctx.clone();
    let tool_task = tokio::spawn(async move {
        tools::implementations::search_replace::SearchReplaceTool
            .run(
                &ctx_tool,
                tools::implementations::search_replace::SearchReplaceArgs {
                    file_path: "note.txt".into(),
                    old_string: EDITOR_BEFORE.into(),
                    new_string: EDITOR_AFTER.into(),
                    replace_all: false,
                },
            )
            .await
    });
    let edited = drive(&mut rig, &editor, Drive::All, tool_task).await;
    assert!(edited.ok, "{}", edited.prompt_text);
    let pair = ledger.file_text("note.txt").expect("ledger text");
    let ledger_before = pair.0;
    let editor_buffer = editor.text(&note);
    let disk_buffer = std::fs::read_to_string(&note).unwrap();
    assert_eq!(editor_buffer, EDITOR_AFTER);
    assert_eq!(disk_buffer, DISK_ORIGINAL);
    assert_eq!(permission_before, ledger_before);
    assert_eq!(pair.1, EDITOR_AFTER);

    let uni_id = backend
        .resolve(&unicode, FileIntent::Read, &op)
        .await
        .unwrap();
    let read_task = {
        let backend = backend.clone();
        let uni_id = uni_id.clone();
        let op = op.clone();
        tokio::spawn(async move { backend.read_text(&uni_id, &op).await })
    };
    let read = drive(&mut rig, &editor, Drive::All, read_task)
        .await
        .unwrap();
    match read {
        TextSnapshot::Present { text, .. } => assert_eq!(text, UNICODE_CRLF),
        TextSnapshot::Missing => panic!("unicode read must not look missing"),
    }
    let written = format!("{UNICODE_CRLF}!");
    let write_task = {
        let backend = backend.clone();
        let uni_id = uni_id.clone();
        let op = op.clone();
        let written = written.clone();
        tokio::spawn(async move {
            backend
                .write_text(&uni_id, &written, WritePrecondition::None, &op)
                .await
        })
    };
    drive(&mut rig, &editor, Drive::All, write_task)
        .await
        .expect("unicode write");
    assert_eq!(editor.text(&unicode), written);
    assert_eq!(std::fs::read_to_string(&unicode).unwrap(), "disk-unicode");
    for frame in fs_frames(&rig, "fs/read_text_file") {
        assert!(
            frame["params"].get("line").is_none() || frame["params"]["line"].as_u64() != Some(0)
        );
        assert!(frame["params"]["sessionId"].as_str().unwrap_or("").len() > 0);
    }

    let frames_before_deny = rig.trace().frames.len();
    let foreign_id = PathIdentity {
        authority: "native".into(),
        namespace: "editor-ns".into(),
        logical_path: note.clone(),
        verified: "other".into(),
    };
    let denied = backend.read_text(&foreign_id, &op).await.unwrap_err();
    assert_eq!(denied.kind(), BackendErrorKind::Denied);
    rig.collect().await;
    assert_eq!(rig.trace().frames.len(), frames_before_deny);

    let binary_frames = fs_count(&rig, "fs/read_text_file");
    assert!(backend.read_binary(&uni_id, &op).await.is_err());
    assert!(backend.list_dir(&uni_id, &op).await.is_err());
    assert!(backend
        .write_text(
            &uni_id,
            "cas",
            WritePrecondition::AtomicRevision(tools::TextRevision {
                token: "nope".into()
            }),
            &op,
        )
        .await
        .is_err());
    rig.collect().await;
    assert_eq!(fs_count(&rig, "fs/read_text_file"), binary_frames);
    assert_eq!(std::fs::read_to_string(&unicode).unwrap(), "disk-unicode");

    let bad_task = {
        let backend = backend.clone();
        let uni_id = uni_id.clone();
        let op = op.clone();
        tokio::spawn(async move { backend.read_text(&uni_id, &op).await })
    };
    let bad = drive_with(&mut rig, &editor, Drive::All, bad_task, Some(json!({}))).await;
    assert!(
        matches!(bad, Err(ref err) if err.kind() == BackendErrorKind::Io),
        "unknown success body is not an absent file: {bad:?}"
    );

    let writes_before_reject = fs_count(&rig, "fs/write_text_file");
    let reject_task = {
        let backend = backend.clone();
        let uni_id = uni_id.clone();
        let op = op.clone();
        tokio::spawn(async move {
            backend
                .write_text(&uni_id, "rejected", WritePrecondition::None, &op)
                .await
        })
    };
    let rejected = drive_with(
        &mut rig,
        &editor,
        Drive::All,
        reject_task,
        Some(json!({"code": -32602, "message": "rejected"})),
    )
    .await
    .unwrap_err();
    assert_ne!(rejected.kind(), BackendErrorKind::CommitUnknown);
    assert_eq!(
        fs_count(&rig, "fs/write_text_file"),
        writes_before_reject + 1
    );
    assert_eq!(editor.text(&unicode), written);
    assert_eq!(std::fs::read_to_string(&note).unwrap(), DISK_ORIGINAL);

    let slow = Arc::new(ClientFileBackend::new(
        rig.gateway().peer(),
        "sess-editor".into(),
        workspace,
        FsCaps::new(true, true)
            .with_peer(rig.gateway().peer(), "sess-editor")
            .with_timeout(Duration::from_millis(300)),
    ));
    let (timeout_ctx, _) = context(&cwd, slow);
    let writes_before_timeout = fs_count(&rig, "fs/write_text_file");
    let timeout_file = timeout_path.clone();
    let timeout_task = tokio::spawn(async move {
        timeout_ctx
            .commit_text(&timeout_file, "should-not-retry", WritePrecondition::None)
            .await
    });
    let timed_out = drive(&mut rig, &editor, Drive::HoldWrites, timeout_task).await;
    let write_calls_after_timeout = fs_count(&rig, "fs/write_text_file") - writes_before_timeout;
    assert!(
        matches!(timed_out, Err(ref err) if err.kind() == BackendErrorKind::CommitUnknown && !err.proved_unstarted()),
        "timeout after send is commit_unknown: {timed_out:?}"
    );
    assert_eq!(write_calls_after_timeout, 1);
    assert!(rig.pending_reverse_requests() >= 1);
    let (retry, _) = context(
        &cwd,
        Arc::new(ClientFileBackend::new(
            rig.gateway().peer(),
            "sess-editor".into(),
            tools::WorkspaceIdentity::new("editor-ns".into(), cwd.clone(), vec![]).unwrap(),
            FsCaps::new(true, true).with_timeout(Duration::from_millis(300)),
        )),
    );
    let retry_task = tokio::spawn(async move {
        retry
            .commit_text(&timeout_path, "overwrite", WritePrecondition::None)
            .await
    });
    let retried = drive(&mut rig, &editor, Drive::HoldWrites, retry_task).await;
    assert!(
        matches!(retried, Err(ref err) if err.kind() == BackendErrorKind::Conflict),
        "unconfirmed path is not overwritten: {retried:?}"
    );
    assert_eq!(
        fs_count(&rig, "fs/write_text_file") - writes_before_timeout,
        1
    );
    answer_held_writes(&mut rig, &editor).await;
    assert_eq!(editor.text(&note), EDITOR_AFTER);
    assert_eq!(std::fs::read_to_string(&note).unwrap(), DISK_ORIGINAL);
}

#[tokio::test]
async fn review_fix_internal_error_after_sent_write_stays_quarantined() {
    let mut client = RunningClient::start(Duration::from_secs(5)).await;
    let path = client.touch("internal.txt");
    let editor = Editor::new().insert(&path, "before");
    let detail = "response to `fs/write_text_file` never received: Canceled";
    let (ctx, logical) = client.context_for(&path, CancellationToken::new());
    let task = tokio::spawn(async move {
        ctx.commit_text(&logical, "after", WritePrecondition::None)
            .await
    });
    let id = wait_method_id(&mut client.rig, "fs/write_text_file", 1).await;
    editor.note_answered(&id);
    client
        .rig
        .send_value(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32603, "message": "Internal error", "data": detail}
        }))
        .await;
    let err = task.await.expect("write task").unwrap_err();
    assert_eq!(
        err.kind(),
        BackendErrorKind::CommitUnknown,
        "internal error after send must stay commit_unknown, not clear the path: {err}"
    );
    assert!(
        err.to_string().contains("never received"),
        "sdk error data must stay visible so a channel drop is not a client rejection: {err}"
    );
    assert!(!err.proved_unstarted());
    assert!(!err.operation_id.as_deref().unwrap_or("").is_empty());
    assert!(
        client_quarantined(&path),
        "uncertain write must quarantine the path"
    );
    let writes = fs_count(&client.rig, "fs/write_text_file");
    let (retry_ctx, retry_path) = client.context_for(&path, CancellationToken::new());
    let retry = tokio::spawn(async move {
        retry_ctx
            .commit_text(&retry_path, "again", WritePrecondition::None)
            .await
    });
    let retried = tokio::time::timeout(Duration::from_secs(2), retry)
        .await
        .expect("retry must not wait on another client write")
        .expect("retry task");
    assert!(
        matches!(retried, Err(ref err) if err.kind() == BackendErrorKind::Conflict),
        "the same path must not be written again: {retried:?}"
    );
    client.rig.collect().await;
    assert_eq!(
        fs_count(&client.rig, "fs/write_text_file"),
        writes,
        "commit_unknown must not send a second write"
    );
}

#[tokio::test]
async fn review_fix_peer_loop_dropped_reply_stays_quarantined() {
    let mut client = RunningClient::start(Duration::from_secs(5)).await;
    let path = client.touch("dropped-reply.txt");
    let (ctx, logical) = client.context_for(&path, CancellationToken::new());
    let task = tokio::spawn(async move {
        ctx.commit_text(&logical, "after", WritePrecondition::None)
            .await
    });
    let id = wait_method_id(&mut client.rig, "fs/write_text_file", 1).await;
    client
        .rig
        .send_value(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32603, "message": "peer loop dropped the reply"}
        }))
        .await;
    let err = task.await.expect("write task").unwrap_err();
    assert_eq!(
        err.kind(),
        BackendErrorKind::CommitUnknown,
        "peer loop dropped the reply after send must stay commit_unknown: {err}"
    );
    assert!(
        err.to_string().contains("peer loop dropped the reply"),
        "{err}"
    );
    assert!(client_quarantined(&path));
    let writes = fs_count(&client.rig, "fs/write_text_file");
    let (retry_ctx, retry_path) = client.context_for(&path, CancellationToken::new());
    let retry = tokio::time::timeout(Duration::from_secs(2), async move {
        retry_ctx
            .commit_text(&retry_path, "again", WritePrecondition::None)
            .await
    })
    .await
    .expect("retry must not send another write");
    assert!(
        matches!(retry, Err(ref err) if err.kind() == BackendErrorKind::Conflict),
        "dropped reply must not allow the same path to be written again: {retry:?}"
    );
    client.rig.collect().await;
    assert_eq!(fs_count(&client.rig, "fs/write_text_file"), writes);
}

#[tokio::test]
async fn review_fix_late_internal_error_keeps_timeout_quarantine() {
    let mut client = RunningClient::start(Duration::from_millis(300)).await;
    let path = client.touch("late-internal.txt");
    let (ctx, logical) = client.context_for(&path, CancellationToken::new());
    let task = tokio::spawn(async move {
        ctx.commit_text(&logical, "after", WritePrecondition::None)
            .await
    });
    let id = wait_method_id(&mut client.rig, "fs/write_text_file", 1).await;
    let err = task.await.expect("write task").unwrap_err();
    assert_eq!(err.kind(), BackendErrorKind::CommitUnknown, "{err}");
    assert!(
        client.rig.pending_reverse_requests() >= 1,
        "a sent write keeps its lease until the client answers"
    );
    client
        .rig
        .send_value(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32603,
                "message": "Internal error",
                "data": "response to `fs/write_text_file` never received: Canceled"
            }
        }))
        .await;
    wait_pending(&client.rig, 0).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        client_quarantined(&path),
        "a late internal error must not clear a quarantine the timeout already recorded"
    );
    let writes = fs_count(&client.rig, "fs/write_text_file");
    let (retry_ctx, retry_path) = client.context_for(&path, CancellationToken::new());
    let retry = tokio::time::timeout(Duration::from_secs(2), async move {
        retry_ctx
            .commit_text(&retry_path, "again", WritePrecondition::None)
            .await
    })
    .await
    .expect("retry must not wait to send another write");
    assert!(
        matches!(retry, Err(ref err) if err.kind() == BackendErrorKind::Conflict),
        "the same path must not be written again: {retry:?}"
    );
    client.rig.collect().await;
    assert_eq!(fs_count(&client.rig, "fs/write_text_file"), writes);
}

#[tokio::test]
async fn review_fix_dropped_response_channel_stays_quarantined() {
    let mut client = RunningClient::start(Duration::from_secs(5)).await;
    let path = client.touch("channel-drop.txt");
    let (ctx, logical) = client.context_for(&path, CancellationToken::new());
    let task = tokio::spawn(async move {
        ctx.commit_text(&logical, "after", WritePrecondition::None)
            .await
    });
    let _id = wait_method_id(&mut client.rig, "fs/write_text_file", 1).await;
    client.rig.close_client().await;
    let err = tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .expect("dropped response channel must finish the sent write")
        .expect("write task")
        .unwrap_err();
    assert_eq!(
        err.kind(),
        BackendErrorKind::CommitUnknown,
        "dropped sdk response channel after send must stay commit_unknown: {err}"
    );
    assert!(
        err.to_string().contains("incoming_transport_closed")
            || err.to_string().contains("never received")
            || err.to_string().contains("peer loop dropped the reply"),
        "sdk error data must stay on the uncertain write: {err}"
    );
    assert!(!err.operation_id.as_deref().unwrap_or("").is_empty());
    assert!(
        client_quarantined(&path),
        "dropped response channel must leave the path quarantined"
    );
    let (retry_ctx, retry_path) = client.context_for(&path, CancellationToken::new());
    let retry = tokio::time::timeout(Duration::from_secs(2), async move {
        retry_ctx
            .commit_text(&retry_path, "again", WritePrecondition::None)
            .await
    })
    .await
    .expect("quarantine must reject the retry without another receipt");
    assert!(
        matches!(retry, Err(ref err) if err.kind() == BackendErrorKind::Conflict),
        "the same path must not be written again: {retry:?}"
    );
}

#[tokio::test]
async fn review_fix_explicit_rejection_keeps_sdk_data_and_can_retry() {
    let mut client = RunningClient::start(Duration::from_secs(5)).await;
    let editor = Editor::new();
    let rejected = client.touch("rejected.txt");
    editor.insert(&rejected, "before");
    let (ctx, logical) = client.context_for(&rejected, CancellationToken::new());
    let task = tokio::spawn(async move {
        ctx.commit_text(&logical, "nope", WritePrecondition::None)
            .await
    });
    let id = wait_method_id(&mut client.rig, "fs/write_text_file", 1).await;
    editor.note_answered(&id);
    client
        .rig
        .send_value(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32602,
                "message": "rejected",
                "data": {"reason": "client refused"}
            }
        }))
        .await;
    let err = task.await.expect("write task").unwrap_err();
    assert_ne!(
        err.kind(),
        BackendErrorKind::CommitUnknown,
        "invalid params proves the write did not happen: {err}"
    );
    assert!(
        err.to_string().contains("client refused"),
        "rejection data must stay visible so it is not an internal channel loss: {err}"
    );
    assert!(
        !client_quarantined(&rejected),
        "an explicit rejection clears quarantine"
    );
    let writes = fs_count(&client.rig, "fs/write_text_file");
    let (retry_ctx, retry_path) = client.context_for(&rejected, CancellationToken::new());
    let retry_task = tokio::spawn(async move {
        retry_ctx
            .commit_text(&retry_path, "later", WritePrecondition::None)
            .await
    });
    drive(&mut client.rig, &editor, Drive::All, retry_task)
        .await
        .expect("explicit rejection allows another write");
    assert_eq!(fs_count(&client.rig, "fs/write_text_file"), writes + 1);

    let missing = client.touch("missing.txt");
    let (ctx, logical) = client.context_for(&missing, CancellationToken::new());
    let task = tokio::spawn(async move {
        ctx.commit_text(&logical, "nope", WritePrecondition::None)
            .await
    });
    let id = wait_method_id(&mut client.rig, "fs/write_text_file", writes + 2).await;
    client
        .rig
        .send_value(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32002, "message": "missing", "data": {"uri": "missing.txt"}}
        }))
        .await;
    let err = task.await.expect("write task").unwrap_err();
    assert_eq!(err.kind(), BackendErrorKind::NotFound, "{err}");
    assert!(
        err.to_string().contains("missing.txt"),
        "resource-not-found data must stay visible: {err}"
    );
    assert!(!client_quarantined(&missing));
}

#[tokio::test]
async fn review_fix_revision_reread_cancel_is_before_start() {
    let mut client = RunningClient::start(Duration::from_secs(5)).await;
    let path = client.touch("reread-cancel.txt");
    let editor = Editor::new().insert(&path, "before");
    let (read_ctx, logical) = client.context_for(&path, CancellationToken::new());
    let read_task = tokio::spawn(async move { read_ctx.read_text_snapshot(&logical).await });
    let snapshot = drive(&mut client.rig, &editor, Drive::All, read_task)
        .await
        .expect("revision read");
    let revision = match snapshot {
        TextSnapshot::Present { revision, .. } => revision,
        TextSnapshot::Missing => panic!("revision read looked missing"),
    };
    let reads_before = fs_count(&client.rig, "fs/read_text_file");
    let writes_before = fs_count(&client.rig, "fs/write_text_file");
    let cancel = CancellationToken::new();
    let (ctx, logical) = client.context_for(&path, cancel.clone());
    let task = tokio::spawn(async move {
        ctx.commit_text(
            &logical,
            "after",
            WritePrecondition::CheckRevision(revision),
        )
        .await
    });
    wait_method_id(&mut client.rig, "fs/read_text_file", reads_before + 1).await;
    cancel.cancel();
    let err = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("cancel during the revision reread must finish")
        .expect("write task")
        .unwrap_err();
    assert!(
        err.proved_unstarted(),
        "cancel during CheckRevision reread, before the write is sent, must be cancelled_before_start: {err:?}"
    );
    assert_eq!(err.kind(), BackendErrorKind::Cancelled, "{err:?}");
    assert!(
        err.operation_id.as_deref().unwrap_or("").is_empty(),
        "pre-write cancel must not invent an operation id: {err:?}"
    );
    client.rig.collect().await;
    assert_eq!(fs_count(&client.rig, "fs/write_text_file"), writes_before);
    assert!(
        !client_quarantined(&path),
        "pre-write cancel must not quarantine the path"
    );
    let (retry_ctx, retry_path) = client.context_for(&path, CancellationToken::new());
    let retry_task = tokio::spawn(async move {
        retry_ctx
            .commit_text(&retry_path, "after", WritePrecondition::None)
            .await
    });
    drive(&mut client.rig, &editor, Drive::All, retry_task)
        .await
        .expect("path stays writable after a proved stop");
    assert_eq!(
        fs_count(&client.rig, "fs/write_text_file"),
        writes_before + 1
    );
}

#[tokio::test]
async fn review_fix_read_timeout_releases_lease_without_quarantine() {
    let mut client = RunningClient::start(Duration::from_millis(300)).await;
    let path = client.touch("read-timeout.txt");
    let editor = Editor::new().insert(&path, "before");
    let baseline = client.rig.pending_reverse_requests();
    let (ctx, logical) = client.context_for(&path, CancellationToken::new());
    let read = tokio::time::timeout(Duration::from_secs(2), async move {
        ctx.read_text_snapshot(&logical).await
    })
    .await;
    let err = read
        .expect("read hangs past the short RPC deadline")
        .unwrap_err();
    assert_ne!(
        err.kind(),
        BackendErrorKind::CommitUnknown,
        "a timed out read is not a commit quarantine: {err}"
    );
    assert!(
        err.to_string().contains("timed out"),
        "read must fail because caps.timeout was reached: {err}"
    );
    assert!(!client_quarantined(&path));
    wait_pending(&client.rig, baseline).await;

    let (read_ctx, logical) = client.context_for(&path, CancellationToken::new());
    let read_task = tokio::spawn(async move { read_ctx.read_text_snapshot(&logical).await });
    let snapshot = drive(&mut client.rig, &editor, Drive::All, read_task)
        .await
        .expect("read after the timed out lease was released");
    let revision = match snapshot {
        TextSnapshot::Present { revision, .. } => revision,
        TextSnapshot::Missing => panic!("file looked missing"),
    };
    let reads_before = fs_count(&client.rig, "fs/read_text_file");
    let writes_before = fs_count(&client.rig, "fs/write_text_file");
    let (ctx, logical) = client.context_for(&path, CancellationToken::new());
    let reread = tokio::time::timeout(Duration::from_secs(2), async move {
        ctx.commit_text(
            &logical,
            "after",
            WritePrecondition::CheckRevision(revision),
        )
        .await
    })
    .await;
    let err = reread
        .expect("revision reread hangs past the short RPC deadline")
        .unwrap_err();
    assert_ne!(
        err.kind(),
        BackendErrorKind::CommitUnknown,
        "a timed out revision reread must not record commit quarantine: {err}"
    );
    assert!(err.to_string().contains("timed out"), "{err}");
    client.rig.collect().await;
    assert_eq!(fs_count(&client.rig, "fs/write_text_file"), writes_before);
    assert!(reads_before < fs_count(&client.rig, "fs/read_text_file"));
    assert!(!client_quarantined(&path));
    wait_pending(&client.rig, baseline).await;

    let (retry_ctx, retry_path) = client.context_for(&path, CancellationToken::new());
    let retry_task = tokio::spawn(async move {
        retry_ctx
            .commit_text(&retry_path, "after", WritePrecondition::None)
            .await
    });
    drive(&mut client.rig, &editor, Drive::All, retry_task)
        .await
        .expect("read timeout must release the path lock");
    assert_eq!(
        fs_count(&client.rig, "fs/write_text_file"),
        writes_before + 1
    );
}

struct RunningClient {
    rig: AcpTestRig,
    cwd: PathBuf,
    files: Arc<dyn FileBackend>,
}

impl RunningClient {
    async fn start(timeout: Duration) -> Self {
        let mut rig = AcpTestRig::start(ProtocolFlavor::V1).await;
        let cwd = std::fs::canonicalize(rig.cwd()).unwrap();
        rig.set_client_capabilities(json!({"fs": {"readTextFile": true, "writeTextFile": true}}));
        let init = rig.initialize().await;
        assert!(init.get("result").is_some(), "{init}");
        let workspace =
            tools::WorkspaceIdentity::new("editor-ns".into(), cwd.clone(), vec![]).unwrap();
        let files: Arc<dyn FileBackend> = Arc::new(ClientFileBackend::new(
            rig.gateway().peer(),
            "sess-editor".into(),
            workspace,
            FsCaps::new(true, true)
                .with_peer(rig.gateway().peer(), "sess-editor")
                .with_timeout(timeout),
        ));
        Self { rig, cwd, files }
    }

    fn touch(&self, name: &str) -> PathBuf {
        let path = self.cwd.join(name);
        std::fs::write(&path, DISK_ORIGINAL).unwrap();
        path
    }

    fn context_for(&self, path: &Path, cancel: CancellationToken) -> (ToolContext, PathBuf) {
        let (mut ctx, _) = context(&self.cwd, Arc::clone(&self.files));
        ctx.cancel = cancel;
        (ctx, path.to_path_buf())
    }
}

fn client_quarantined(path: &Path) -> bool {
    workspace_mutations().is_quarantined(&"client".to_string(), path)
}

async fn wait_method_id(rig: &mut AcpTestRig, method: &str, count: usize) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        rig.collect().await;
        let frames = fs_frames(rig, method);
        if frames.len() >= count {
            return frames[count - 1]["id"].clone();
        }
        if tokio::time::Instant::now() > deadline {
            panic!(
                "did not see {count} {method} frames; trace={}",
                trace_text(rig)
            );
        }
    }
}

async fn wait_pending(rig: &AcpTestRig, target: usize) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if rig.pending_reverse_requests() == target {
            return;
        }
        if tokio::time::Instant::now() > deadline {
            panic!(
                "pending reverse requests stayed at {}, want {target}",
                rig.pending_reverse_requests()
            );
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn context(cwd: &Path, files: Arc<dyn FileBackend>) -> (ToolContext, Arc<ChangesLedger>) {
    let mut session = SessionPolicy::default();
    session.enforce_workspace_boundary = true;
    let ledger = ChangesLedger::new("sess-editor".into(), cwd.to_path_buf());
    let mut ctx = ToolContext::new(cwd.to_path_buf(), CancellationToken::new())
        .with_files(files)
        .with_changes(Arc::clone(&ledger) as Arc<dyn tools::FileChangeObserver>)
        .with_execution(ExecutionOwner {
            session_id: "sess-editor".into(),
            executor_id: None,
            turn_id: Some("turn-1".into()),
        });
    ctx.write_guard = Some(WritePathGuard::from_policy(&session, cwd.to_path_buf()));
    (ctx, ledger)
}

fn operation() -> tools::BackendOperationContext {
    tools::BackendOperationContext {
        owner: ExecutionOwner {
            session_id: "sess-editor".into(),
            executor_id: None,
            turn_id: None,
        },
        cancel: CancellationToken::new(),
        phase: tools::ReadGuardPhase::Preview,
    }
}

fn native_identity(workspace: &tools::WorkspaceIdentity, path: &Path) -> PathIdentity {
    PathIdentity {
        authority: "native".into(),
        namespace: workspace.namespace().to_string(),
        logical_path: path.to_path_buf(),
        verified: path.display().to_string(),
    }
}

fn deleted_line(preview: &tools::PermissionPreview) -> String {
    let Some(tools::ToolDisplayData::Edit(edit)) = &preview.display else {
        return preview.summary.clone();
    };
    edit.hunks
        .iter()
        .flat_map(|hunk| &hunk.lines)
        .find(|line| line.kind == tools::DiffLineKind::Delete)
        .map(|line| line.text.clone())
        .unwrap_or_else(|| preview.summary.clone())
}

fn fs_frames(rig: &AcpTestRig, method: &str) -> Vec<Value> {
    let mut found = Vec::new();
    for frame in &rig.trace().frames {
        push_method(frame, method, &mut found);
    }
    found
}

fn fs_count(rig: &AcpTestRig, method: &str) -> usize {
    fs_frames(rig, method).len()
}

fn push_method(frame: &Value, method: &str, found: &mut Vec<Value>) {
    if let Some(entries) = frame.as_array() {
        for entry in entries {
            push_method(entry, method, found);
        }
        return;
    }
    if frame["method"] == method {
        found.push(frame.clone());
    }
}

fn lookup(files: &BTreeMap<String, String>, path: &str) -> Option<String> {
    if let Some(text) = files.get(path) {
        return Some(text.clone());
    }
    let name = Path::new(path).file_name()?.to_string_lossy().to_string();
    files.iter().find_map(|(key, text)| {
        Path::new(key)
            .file_name()
            .is_some_and(|file| file.to_string_lossy() == name)
            .then(|| text.clone())
    })
}

async fn drive<T: Send + 'static>(
    rig: &mut AcpTestRig,
    editor: &Editor,
    mode: Drive,
    task: JoinHandle<T>,
) -> T {
    drive_with(rig, editor, mode, task, None).await
}

async fn drive_with<T: Send + 'static>(
    rig: &mut AcpTestRig,
    editor: &Editor,
    mode: Drive,
    task: JoinHandle<T>,
    forced: Option<Value>,
) -> T {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        rig.collect().await;
        answer(rig, editor, mode, forced.as_ref()).await;
        if task.is_finished() {
            rig.collect().await;
            answer(rig, editor, mode, forced.as_ref()).await;
            break;
        }
        if tokio::time::Instant::now() > deadline {
            panic!("file rpc was not answered; trace={}", trace_text(rig));
        }
    }
    task.await.expect("file task")
}

async fn answer(rig: &mut AcpTestRig, editor: &Editor, mode: Drive, forced: Option<&Value>) {
    let frames = rig.trace().frames.clone();
    for frame in &frames {
        reply_frame(rig, editor, mode, forced, frame).await;
    }
}

async fn reply_frame(
    rig: &mut AcpTestRig,
    editor: &Editor,
    mode: Drive,
    forced: Option<&Value>,
    frame: &Value,
) {
    if let Some(entries) = frame.as_array() {
        for entry in entries {
            Box::pin(reply_frame(rig, editor, mode, forced, entry)).await;
        }
        return;
    }
    let method = frame["method"].as_str().unwrap_or("");
    if method != "fs/read_text_file" && method != "fs/write_text_file" {
        return;
    }
    let Some(id) = frame.get("id").filter(|id| !id.is_null()) else {
        return;
    };
    let key = id.to_string();
    if !editor.answered.lock().expect("answered").insert(key) {
        return;
    }
    if method == "fs/write_text_file" && matches!(mode, Drive::HoldWrites) {
        editor.held.lock().expect("held").push(frame.clone());
        return;
    }
    if method == "fs/read_text_file" {
        assert_ne!(frame["params"]["line"].as_u64(), Some(0));
        let path = frame["params"]["path"].as_str().unwrap_or("");
        let content = {
            let files = editor.files.lock().expect("editor");
            lookup(&files, path).unwrap_or_default()
        };
        let body = match forced {
            Some(body) if body.get("code").is_none() => body.clone(),
            _ => json!({"content": content}),
        };
        if forced.and_then(|body| body.get("code")).is_some() {
            rig.send_value(json!({"jsonrpc": "2.0", "id": id, "error": forced.unwrap()}))
                .await;
        } else {
            rig.send_value(json!({"jsonrpc": "2.0", "id": id, "result": body}))
                .await;
        }
        return;
    }
    let path = frame["params"]["path"].as_str().unwrap_or("").to_string();
    let content = frame["params"]["content"]
        .as_str()
        .unwrap_or("")
        .to_string();
    if let Some(error) = forced.and_then(|body| body.get("code").map(|_| body)) {
        rig.send_value(json!({"jsonrpc": "2.0", "id": id, "error": error}))
            .await;
        return;
    }
    {
        let mut files = editor.files.lock().expect("editor");
        if let Some(name) = Path::new(&path).file_name() {
            let name = name.to_string_lossy().to_string();
            let keys = files
                .keys()
                .filter(|key| {
                    Path::new(key)
                        .file_name()
                        .is_some_and(|file| file.to_string_lossy() == name)
                })
                .cloned()
                .collect::<Vec<_>>();
            for key in keys {
                files.insert(key, content.clone());
            }
        }
        files.insert(path, content);
    }
    rig.send_value(json!({"jsonrpc": "2.0", "id": id, "result": {}}))
        .await;
}

async fn answer_held_writes(rig: &mut AcpTestRig, editor: &Editor) {
    let held = std::mem::take(&mut *editor.held.lock().expect("held"));
    for frame in held {
        let id = frame["id"].clone();
        let path = frame["params"]["path"].as_str().unwrap_or("").to_string();
        let content = frame["params"]["content"]
            .as_str()
            .unwrap_or("")
            .to_string();
        editor.files.lock().expect("editor").insert(path, content);
        rig.send_value(json!({"jsonrpc": "2.0", "id": id, "result": {}}))
            .await;
    }
}

fn trace_text(rig: &AcpTestRig) -> String {
    rig.trace()
        .frames
        .iter()
        .filter_map(|frame| serde_json::to_string(frame).ok())
        .collect::<Vec<_>>()
        .join("\n")
}

#[allow(dead_code)]
fn _path(path: &Path) -> PathBuf {
    path.to_path_buf()
}
