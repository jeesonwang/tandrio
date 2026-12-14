//! Real production stdio service and existing MCP workspace client, no network.
use mcp::{
    McpClient, McpServerConfig, McpServerRole, McpSource, McpWorkspaceBackend, McpWorkspaceBinding,
};
use serde_json::{json, Value};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio_util::sync::CancellationToken;
use tools::{
    BackendOperationContext, ExecutionOwner, FileBackend, FileIntent, ReadGuardPhase, TextSnapshot,
    WritePrecondition,
};

fn binary() -> PathBuf {
    option_env!("CARGO_BIN_EXE_tandrio-acp-workspace")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::current_exe()
                .unwrap()
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .join("tandrio-acp-workspace")
        })
}
async fn start(root: &Path, writable: &Path, limit: usize) -> Arc<McpClient> {
    let bin = binary();
    assert!(
        bin.is_file(),
        "production workspace stdio binary is missing: {}",
        bin.display()
    );
    let mut cfg = McpServerConfig::stdio("workspace", bin.to_string_lossy());
    cfg.role = McpServerRole::WorkspaceHelper;
    cfg.args = vec![
        "--namespace".into(),
        "test-remote".into(),
        "--root".into(),
        root.display().to_string(),
        "--write-root".into(),
        writable.display().to_string(),
        "--max-content-bytes".into(),
        limit.to_string(),
    ];
    McpClient::connect(cfg, root.to_path_buf(), CancellationToken::new())
        .await
        .expect("real stdio handshake")
}
fn operation() -> BackendOperationContext {
    BackendOperationContext {
        owner: ExecutionOwner {
            session_id: "arbitrary-client-label".into(),
            executor_id: None,
            turn_id: None,
        },
        cancel: CancellationToken::new(),
        phase: ReadGuardPhase::Preview,
    }
}
fn backend(client: &Arc<McpClient>) -> McpWorkspaceBackend {
    let binding = McpWorkspaceBinding::new(
        "test-remote",
        "tandrio_workspace/read",
        "tandrio_workspace/write",
        "tandrio_workspace/directory",
        "tandrio_workspace/binary",
        "tandrio_workspace/metadata",
        "tandrio_workspace/revision",
    );
    McpWorkspaceBackend::new(
        binding,
        client.message_transport(),
        McpSource {
            server: "workspace".into(),
            session_id: "arbitrary-client-label".into(),
        },
    )
}
async fn rpc(
    client: &Arc<McpClient>,
    method: &str,
    path: &Path,
    extra: Value,
) -> Result<Value, mcp::McpRpcError> {
    let mut params = json!({"namespace":"test-remote", "sessionId":"anything", "path":path});
    params
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    client
        .message_transport()
        .request(method, Some(params), CancellationToken::new())
        .await
}

#[tokio::test]
async fn six_production_methods_preserve_existing_backend_contract() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let writable = root.join("write");
    std::fs::create_dir(&writable).unwrap();
    let note = writable.join("note.txt");
    std::fs::write(&note, "before\r\n中文").unwrap();
    std::fs::write(root.join("image.bin"), [0u8, 255, 1]).unwrap();
    let client = start(&root, &writable, 1024 * 1024).await;
    assert!(
        client.registrations().unwrap().is_empty(),
        "private RPC methods entered tools/list"
    );
    let files = backend(&client);
    let op = operation();
    let id = files.resolve(&note, FileIntent::Read, &op).await.unwrap();
    assert!(id.verified.starts_with("native:"));
    let TextSnapshot::Present { text, revision } = files.read_text(&id, &op).await.unwrap() else {
        panic!("missing")
    };
    assert_eq!(text, "before\r\n中文");
    assert_eq!(
        rpc(&client, "tandrio_workspace/revision", &note, json!({}))
            .await
            .unwrap()["revision"],
        revision.token
    );
    let receipt = files
        .write_text(
            &id,
            "after",
            WritePrecondition::CheckRevision(revision.clone()),
            &op,
        )
        .await
        .unwrap();
    assert!(!receipt.operation_id.is_empty());
    assert_eq!(std::fs::read_to_string(&note).unwrap(), "after");
    assert!(files
        .write_text(
            &id,
            "stale",
            WritePrecondition::CheckRevision(revision),
            &op
        )
        .await
        .is_err());
    let image = files
        .resolve(&root.join("image.bin"), FileIntent::Read, &op)
        .await
        .unwrap();
    assert_eq!(files.read_binary(&image, &op).await.unwrap(), [0u8, 255, 1]);
    let dir = files.resolve(&root, FileIntent::Read, &op).await.unwrap();
    assert!(files
        .list_dir(&dir, &op)
        .await
        .unwrap()
        .iter()
        .any(|entry| entry.path == writable));
    let missing = files
        .resolve(&root.join("missing"), FileIntent::Read, &op)
        .await
        .unwrap();
    assert_eq!(
        files.read_text(&missing, &op).await.unwrap(),
        TextSnapshot::Missing
    );
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn authority_is_trusted_roots_and_namespace_not_session_label() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    std::fs::create_dir(&root).unwrap();
    let root = root.canonicalize().unwrap();
    let writable = root.join("write");
    std::fs::create_dir(&writable).unwrap();
    let outside = temp.path().join("outside.txt");
    std::fs::write(&outside, "outside-canary").unwrap();
    let readonly = root.join("read-only.txt");
    std::fs::write(&readonly, "keep").unwrap();
    std::fs::write(root.join(".env"), "secret-canary").unwrap();
    let client = start(&root, &writable, 4096).await;
    for path in [&outside, &root.join("../outside.txt"), &root.join(".env")] {
        let error = rpc(&client, "tandrio_workspace/read", path, json!({}))
            .await
            .unwrap_err();
        assert!(!error.to_string().contains("canary"));
    }
    assert!(rpc(
        &client,
        "tandrio_workspace/write",
        &readonly,
        json!({"text":"no"})
    )
    .await
    .is_err());
    assert_eq!(std::fs::read_to_string(&readonly).unwrap(), "keep");
    assert!(rpc(
        &client,
        "tandrio_workspace/read",
        &readonly,
        json!({"namespace":"foreign", "sessionId":"admin"})
    )
    .await
    .is_err());
    assert_eq!(
        rpc(
            &client,
            "tandrio_workspace/read",
            &readonly,
            json!({"sessionId":"admin"})
        )
        .await
        .unwrap()["text"],
        "keep"
    );
    assert!(rpc(
        &client,
        "tandrio_workspace/metadata",
        &readonly,
        json!({"intent":"destroy"})
    )
    .await
    .is_err());
    assert!(
        rpc(&client, "tandrio_workspace/not-real", &readonly, json!({}))
            .await
            .is_err()
    );
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&readonly, writable.join("readonly-link")).unwrap();
        assert!(rpc(
            &client,
            "tandrio_workspace/write",
            &writable.join("readonly-link"),
            json!({"text":"no"})
        )
        .await
        .is_err());
        std::os::unix::fs::symlink(&outside, writable.join("link")).unwrap();
        assert!(rpc(
            &client,
            "tandrio_workspace/read",
            &writable.join("link"),
            json!({})
        )
        .await
        .is_err());
        assert!(rpc(
            &client,
            "tandrio_workspace/write",
            &writable.join("link"),
            json!({"text":"no"})
        )
        .await
        .is_err());
        std::os::unix::fs::symlink(temp.path(), writable.join("escape")).unwrap();
        assert!(rpc(
            &client,
            "tandrio_workspace/write",
            &writable.join("escape/new"),
            json!({"text":"no"})
        )
        .await
        .is_err());
        assert!(!temp.path().join("new").exists());
    }
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "outside-canary");
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn bounded_content_cancel_and_eof_leave_no_write_or_resource() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    std::fs::write(root.join("big"), vec![b'x'; 8192]).unwrap();
    let client = start(&root, &root, 4096).await;
    assert!(rpc(
        &client,
        "tandrio_workspace/read",
        &root.join("big"),
        json!({})
    )
    .await
    .is_err());
    assert!(rpc(
        &client,
        "tandrio_workspace/binary",
        &root.join("big"),
        json!({})
    )
    .await
    .is_err());
    assert!(rpc(
        &client,
        "tandrio_workspace/write",
        &root.join("new"),
        json!({"text":"x".repeat(8192)})
    )
    .await
    .is_err());
    let cancelled = operation();
    cancelled.cancel.cancel();
    assert!(backend(&client)
        .resolve(&root.join("new"), FileIntent::Write, &cancelled)
        .await
        .is_err());
    assert!(!root.join("new").exists());
    tokio::time::timeout(Duration::from_secs(5), client.shutdown())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        std::fs::read_dir(&root).unwrap().count(),
        1,
        "service left state or temp files after EOF"
    );
}

async fn raw_service(
    root: &Path,
    limit: usize,
) -> (
    tokio::process::Child,
    tokio::process::ChildStdin,
    tokio::io::BufReader<tokio::process::ChildStdout>,
) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let mut child = tokio::process::Command::new(binary())
        .args(["--namespace", "test-remote", "--root"])
        .arg(root)
        .arg("--output-no-progress-ms")
        .arg("200")
        .arg("--max-content-bytes")
        .arg(limit.to_string())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = tokio::io::BufReader::new(child.stdout.take().unwrap());
    input.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":0,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{},\"clientInfo\":{\"name\":\"workspace-real-probe\",\"version\":\"1\"}}}\n").await.unwrap();
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(3), output.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    assert!(serde_json::from_str::<Value>(&line)
        .unwrap()
        .get("result")
        .is_some());
    input
        .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
        .await
        .unwrap();
    (child, input, output)
}

#[cfg(unix)]
#[tokio::test]
async fn special_files_cannot_block_private_service_or_eof() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let fifo = root.join("pipe");
    assert!(std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap()
        .success());
    let (mut child, mut input, mut output) = raw_service(&root, 4096).await;
    let request = json!({"jsonrpc":"2.0", "id":1, "method":"tandrio_workspace/read", "params":{"namespace":"test-remote", "sessionId":"untrusted", "path":fifo}});
    input
        .write_all(format!("{request}\n").as_bytes())
        .await
        .unwrap();
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(1), output.read_line(&mut line))
        .await
        .expect("FIFO read blocked the real service")
        .unwrap();
    assert!(serde_json::from_str::<Value>(&line)
        .unwrap()
        .get("error")
        .is_some());
    drop(input);
    tokio::time::timeout(Duration::from_secs(3), child.wait())
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn oversized_frame_closes_without_echoing_raw_payload() {
    use tokio::io::AsyncWriteExt;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let (child, mut input, _output) = raw_service(&root, 1).await;
    let payload = format!("{{\"private-canary\":\"{}\"", "private-canary".repeat(2000));
    let _ = input.write_all(payload.as_bytes()).await;
    drop(input);
    let result = tokio::time::timeout(Duration::from_secs(3), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(!String::from_utf8_lossy(&result.stderr).contains("private-canary"));
}

#[tokio::test]
async fn stalled_output_and_eof_release_the_real_process() {
    use tokio::io::AsyncWriteExt;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    std::fs::write(root.join("large"), "x".repeat(128 * 1024)).unwrap();
    let (mut child, mut input, _unread) = raw_service(&root, 256 * 1024).await;
    for id in 1..=16 {
        let request = json!({"jsonrpc":"2.0", "id":id, "method":"tandrio_workspace/read", "params":{"namespace":"test-remote", "sessionId":"untrusted", "path":root.join("large")}});
        input
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
    }
    drop(input);
    tokio::time::timeout(Duration::from_secs(4), child.wait())
        .await
        .expect("stalled stdout kept service alive after EOF")
        .unwrap();
}

#[tokio::test]
async fn ongoing_stdout_progress_resets_the_no_progress_deadline() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    std::fs::write(root.join("large"), "x".repeat(256 * 1024)).unwrap();
    let (mut child, mut input, mut output) = raw_service(&root, 512 * 1024).await;
    let request = json!({"jsonrpc":"2.0", "id":1, "method":"tandrio_workspace/read", "params":{"namespace":"test-remote", "sessionId":"untrusted", "path":root.join("large")}});
    input
        .write_all(format!("{request}\n").as_bytes())
        .await
        .unwrap();
    let started = std::time::Instant::now();
    let mut result = Vec::new();
    let mut chunk = [0; 4096];
    loop {
        let count = tokio::time::timeout(Duration::from_secs(2), output.read(&mut chunk))
            .await
            .unwrap()
            .unwrap();
        assert_ne!(count, 0, "service closed despite real output progress");
        result.extend_from_slice(&chunk[..count]);
        if result.last() == Some(&b'\n') {
            break;
        }
        // This is deliberate slow consumption, not a timing guess about a race.
        // Each successful OS read releases pipe capacity for measured write progress.
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        started.elapsed() > Duration::from_millis(200),
        "probe did not exceed the whole-frame timeout"
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&result).unwrap()["result"]["text"]
            .as_str()
            .unwrap()
            .len(),
        256 * 1024
    );
    drop(input);
    tokio::time::timeout(Duration::from_secs(3), child.wait())
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn writable_subroot_replacement_keeps_metadata_revision_and_commit_on_one_inode() {
    for nested_first in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let writable = root.join("write");
        let nested = writable.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        let note = nested.join("note");
        std::fs::write(&note, "original").unwrap();
        let mut cfg = McpServerConfig::stdio("workspace", binary().to_string_lossy());
        cfg.role = McpServerRole::WorkspaceHelper;
        cfg.args = vec![
            "--namespace".into(),
            "test-remote".into(),
            "--root".into(),
            root.display().to_string(),
            "--root".into(),
            nested.display().to_string(),
        ];
        for path in if nested_first {
            [&nested, &writable]
        } else {
            [&writable, &nested]
        } {
            cfg.args
                .extend(["--write-root".into(), path.display().to_string()]);
        }
        let client = McpClient::connect(cfg, root.clone(), CancellationToken::new())
            .await
            .unwrap();
        let files = backend(&client);
        let op = operation();
        let read_before = files.resolve(&note, FileIntent::Read, &op).await.unwrap();
        let write_before = files.resolve(&note, FileIntent::Write, &op).await.unwrap();

        let old = root.join("old-write");
        std::fs::rename(&writable, &old).unwrap();
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(&note, "replacement").unwrap();
        let TextSnapshot::Present { text, revision } =
            files.read_text(&read_before, &op).await.unwrap()
        else {
            panic!("missing")
        };
        assert_eq!(text, "original");
        assert_eq!(
            read_before.verified, write_before.verified,
            "intent changed authority"
        );
        let receipt = files
            .write_text(
                &write_before,
                "changed",
                WritePrecondition::CheckRevision(revision),
                &op,
            )
            .await
            .unwrap();
        assert!(
            matches!(receipt.after, Some(TextSnapshot::Present { ref text, .. }) if text == "changed")
        );
        assert!(
            matches!(files.read_text(&read_before, &op).await.unwrap(), TextSnapshot::Present { text, .. } if text == "changed")
        );
        assert_eq!(
            std::fs::read_to_string(old.join("nested/note")).unwrap(),
            "changed"
        );
        assert_eq!(std::fs::read_to_string(&note).unwrap(), "replacement");
        client.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn repeated_pinned_root_directory_reads_never_become_fake_empty() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    std::fs::write(root.join("visible"), "ok").unwrap();
    let client = start(&root, &root, 4096).await;
    for _ in 0..3 {
        assert_eq!(
            rpc(&client, "tandrio_workspace/directory", &root, json!({}))
                .await
                .unwrap()["entries"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn sdk_invalid_request_output_is_subject_to_the_same_stall_deadline() {
    use tokio::io::AsyncWriteExt;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let (mut child, mut input, _unread) = raw_service(&root, 4096).await;
    let invalid = b"{\"jsonrpc\":\"1.0\",\"id\":1,\"method\":\"ping\"}\n".repeat(20000);
    let _ = tokio::time::timeout(Duration::from_secs(2), input.write_all(&invalid)).await;
    drop(input);
    tokio::time::timeout(Duration::from_secs(3), child.wait())
        .await
        .expect("SDK-internal Invalid Request output bypassed the writer deadline")
        .unwrap();
}

#[tokio::test]
async fn more_than_sixteen_cancelled_reads_keep_the_connection_usable() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    std::fs::write(root.join("big"), "x".repeat(1024 * 1024)).unwrap();
    let (mut child, mut input, mut output) = raw_service(&root, 2 * 1024 * 1024).await;
    for round in 0..40 {
        let rid = 100 + round * 2;
        let barrier = rid + 1;
        let read = json!({"jsonrpc":"2.0","id":rid,"method":"tandrio_workspace/read","params":{"namespace":"test-remote","sessionId":"cancel-label","path":root.join("big")}});
        let cancel =
            json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":rid}});
        let ping = json!({"jsonrpc":"2.0","id":barrier,"method":"ping"});
        input
            .write_all(format!("{read}\n{cancel}\n{ping}\n").as_bytes())
            .await
            .unwrap();
        loop {
            let mut line = String::new();
            let count = tokio::time::timeout(Duration::from_secs(3), output.read_line(&mut line))
                .await
                .unwrap()
                .unwrap();
            assert_ne!(count, 0, "cancelled slots exhausted at round {round}");
            if serde_json::from_str::<Value>(&line).unwrap()["id"] == barrier {
                break;
            }
        }
    }
    drop(input);
    tokio::time::timeout(Duration::from_secs(3), child.wait())
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn missing_directory_rpc_returns_missing_sentinel() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let client = start(&root, &root, 4096).await;
    let res = rpc(
        &client,
        "tandrio_workspace/directory",
        &root.join("does-not-exist"),
        json!({}),
    )
    .await
    .unwrap();
    assert_eq!(res, json!({ "missing": true }));
    client.shutdown().await.unwrap();
}
