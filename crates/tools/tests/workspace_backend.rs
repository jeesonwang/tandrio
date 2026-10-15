use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use tools::{
    default_sensitive_rules, BackendErrorKind, BackendOperationContext, BashEnforcement,
    DirectoryEntryKind, ExecutionOwner, FileBackend, FileIntent, FileOpLock, NativeFileBackend,
    PermissionPolicy, ReadGuardPhase, SessionPolicy, TextRevision, TextSnapshot, WorkspaceIdentity,
    WriteGuarantee, WritePrecondition,
};

fn owner() -> ExecutionOwner {
    ExecutionOwner {
        session_id: "session-1".into(),
        executor_id: Some("executor-1".into()),
        turn_id: Some("turn-1".into()),
    }
}

fn operation(cancel: CancellationToken) -> BackendOperationContext {
    BackendOperationContext {
        owner: owner(),
        cancel,
        phase: ReadGuardPhase::Preview,
    }
}

fn policy() -> SessionPolicy {
    SessionPolicy {
        policy: PermissionPolicy::compile(&default_sensitive_rules()).unwrap(),
        writable_roots: Vec::new(),
        enforce_workspace_boundary: false,
        bash_enforcement: BashEnforcement::Unrestricted,
        sandbox_available: false,
    }
}

fn backend_for(cwd: PathBuf, extra: PathBuf) -> (WorkspaceIdentity, NativeFileBackend) {
    let workspace = WorkspaceIdentity::new("shared".into(), cwd, vec![extra]).unwrap();
    let backend = NativeFileBackend::new(workspace.clone(), policy(), FileOpLock::new());
    (workspace, backend)
}

#[tokio::test]
async fn roots_and_anchored_paths() {
    let dir = tempfile::tempdir().unwrap();
    let extra_dir = tempfile::tempdir().unwrap();
    let outside_dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let extra = extra_dir.path().to_path_buf();
    let outside = outside_dir.path().to_path_buf();

    let ws = WorkspaceIdentity::new("shared".into(), cwd.clone(), vec![extra.clone()]).unwrap();
    assert_eq!(ws.roots(), &[cwd.clone(), extra.clone()]);
    assert!(WorkspaceIdentity::new("shared".into(), "relative".into(), vec![]).is_err());
    assert!(WorkspaceIdentity::new("shared".into(), cwd.clone(), vec!["relative".into()]).is_err());

    let deduped = WorkspaceIdentity::new(
        "shared".into(),
        cwd.join("child/.."),
        vec![cwd.clone(), extra.clone()],
    )
    .unwrap();
    assert_eq!(deduped.roots(), &[cwd.clone(), extra.clone()]);
    if let Ok(canonical_cwd) = cwd.canonicalize() {
        if canonical_cwd != cwd {
            assert_eq!(ws.roots()[0], cwd);
            assert_ne!(
                ws.roots()[0],
                canonical_cwd,
                "workspace identity must not be proved by local canonicalize"
            );
        }
    }

    let note = cwd.join("note.txt");
    fs::write(&note, "hello").unwrap();
    fs::create_dir(cwd.join("sub")).unwrap();
    let alias = cwd.join("alias.txt");
    std::os::unix::fs::symlink(&note, &alias).unwrap();
    let extra_file = extra.join("from-extra.txt");
    fs::write(&extra_file, "extra").unwrap();
    let env_file = extra.join(".env");
    fs::write(&env_file, "TOKEN=1").unwrap();
    fs::write(outside.join("secret.txt"), "OUTSIDE").unwrap();
    let escape = cwd.join("escape");
    std::os::unix::fs::symlink(&outside, &escape).unwrap();
    let unreadable = cwd.join("unreadable.txt");
    fs::write(&unreadable, "hidden").unwrap();
    let mut perms = fs::metadata(&unreadable).unwrap().permissions();
    perms.set_mode(0o000);
    fs::set_permissions(&unreadable, perms).unwrap();

    let (_ws, backend) = backend_for(cwd.clone(), extra.clone());
    let op = operation(CancellationToken::new());

    let extra_id = backend
        .resolve(&extra_file, FileIntent::Read, &op)
        .await
        .expect("additional root is inside the workspace");
    assert_eq!(extra_id.namespace, "shared");
    assert_eq!(extra_id.authority, "native");
    assert_eq!(extra_id.logical_path, extra_file);
    if let Ok(canonical_file) = extra_file.canonicalize() {
        assert_eq!(extra_id.verified, canonical_file.to_string_lossy());
        if canonical_file != extra_file {
            assert_ne!(extra_id.logical_path, canonical_file);
        }
    }
    match backend.read_text(&extra_id, &op).await.unwrap() {
        TextSnapshot::Present { text, revision } => {
            assert_eq!(text, "extra");
            assert!(!revision.token.is_empty());
        }
        TextSnapshot::Missing => panic!("additional root file is present"),
    }
    let bytes = backend.read_binary(&extra_id, &op).await.unwrap();
    assert_eq!(bytes, b"extra");

    let env_read = backend
        .resolve(&env_file, FileIntent::Read, &op)
        .await
        .expect_err("sensitive file in an additional root stays denied");
    assert_eq!(env_read.kind(), BackendErrorKind::Denied);
    let env_write = backend
        .resolve(&env_file, FileIntent::Write, &op)
        .await
        .expect_err("sensitive write in an additional root stays denied");
    assert_eq!(env_write.kind(), BackendErrorKind::Denied);

    let traversal = backend
        .resolve(&cwd.join("../outside-traversal.txt"), FileIntent::Read, &op)
        .await
        .expect_err("directory traversal leaves the workspace");
    assert_eq!(traversal.kind(), BackendErrorKind::Denied);
    let escaped = backend
        .resolve(&escape.join("secret.txt"), FileIntent::Read, &op)
        .await
        .expect_err("symlink must not escape the workspace");
    assert_eq!(escaped.kind(), BackendErrorKind::Denied);
    assert_eq!(
        fs::read_to_string(outside.join("secret.txt")).unwrap(),
        "OUTSIDE"
    );

    let alias_id = backend
        .resolve(&alias, FileIntent::Read, &op)
        .await
        .expect("in-root symlink path is lexically inside");
    let alias_read = backend.read_text(&alias_id, &op).await;
    assert!(
        alias_read.is_err(),
        "no-follow read must not return the symlink target: {alias_read:?}"
    );
    assert!(!matches!(alias_read, Ok(TextSnapshot::Missing)));

    let missing = cwd.join("missing.txt");
    let missing_id = backend
        .resolve(&missing, FileIntent::Read, &op)
        .await
        .expect("a missing file inside a root still has an identity");
    assert!(matches!(
        backend.read_text(&missing_id, &op).await.unwrap(),
        TextSnapshot::Missing
    ));
    assert_eq!(
        backend
            .read_binary(&missing_id, &op)
            .await
            .expect_err("binary not-found is not a text snapshot")
            .kind(),
        BackendErrorKind::NotFound
    );

    let unreadable_id = backend
        .resolve(&unreadable, FileIntent::Read, &op)
        .await
        .expect("unreadable file is still inside the workspace");
    match backend.read_text(&unreadable_id, &op).await {
        Ok(TextSnapshot::Missing) => panic!("unreadable must not look like Missing"),
        Ok(TextSnapshot::Present { .. }) => panic!("unreadable file must not be read"),
        Err(err) => assert_ne!(
            err.kind(),
            BackendErrorKind::NotFound,
            "unreadable is not NotFound: {err}"
        ),
    }
    let _ = fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o644));

    let root_id = backend.resolve(&cwd, FileIntent::Read, &op).await.unwrap();
    let entries = backend.list_dir(&root_id, &op).await.unwrap();
    let alias_entry = entries
        .iter()
        .find(|entry| entry.path == alias)
        .expect("symlink is listed");
    assert_eq!(alias_entry.kind, DirectoryEntryKind::Symlink);
    let note_entry = entries
        .iter()
        .find(|entry| entry.path == note)
        .expect("file is listed");
    assert_eq!(note_entry.kind, DirectoryEntryKind::File);
    let sub_entry = entries
        .iter()
        .find(|entry| entry.path == cwd.join("sub"))
        .expect("directory is listed");
    assert_eq!(sub_entry.kind, DirectoryEntryKind::Directory);
    assert!(entries.iter().all(|entry| entry.path != env_file));
}

#[tokio::test]
async fn revision_checks_are_not_atomic_cas() {
    let dir = tempfile::tempdir().unwrap();
    let extra_dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let file = cwd.join("note.txt");
    fs::write(&file, "one").unwrap();
    let (_ws, backend) = backend_for(cwd, extra_dir.path().to_path_buf());
    let op = operation(CancellationToken::new());
    let identity = backend
        .resolve(&file, FileIntent::Write, &op)
        .await
        .unwrap();
    let TextSnapshot::Present { revision, .. } = backend.read_text(&identity, &op).await.unwrap()
    else {
        panic!("file exists");
    };

    fs::write(&file, "two").unwrap();
    let conflict = backend
        .write_text(
            &identity,
            "three",
            WritePrecondition::CheckRevision(revision.clone()),
            &op,
        )
        .await
        .expect_err("stale revision conflicts");
    assert_eq!(conflict.kind(), BackendErrorKind::Conflict);
    assert_eq!(fs::read_to_string(&file).unwrap(), "two");

    let TextSnapshot::Present { revision, .. } = backend.read_text(&identity, &op).await.unwrap()
    else {
        panic!("file exists after conflict");
    };
    let checked = backend
        .write_text(
            &identity,
            "four",
            WritePrecondition::CheckRevision(revision.clone()),
            &op,
        )
        .await
        .unwrap();
    assert_eq!(checked.guarantee, WriteGuarantee::BestEffort);
    assert_ne!(checked.guarantee, WriteGuarantee::Atomic);
    assert!(!checked.operation_id.is_empty());
    assert_eq!(fs::read_to_string(&file).unwrap(), "four");
    match checked.after {
        Some(TextSnapshot::Present { text, .. }) => assert_eq!(text, "four"),
        other => panic!("after snapshot missing: {other:?}"),
    }

    let unchanged = fs::read_to_string(&file).unwrap();
    let unsupported = backend
        .write_text(
            &identity,
            "five",
            WritePrecondition::AtomicRevision(revision),
            &op,
        )
        .await
        .expect_err("native backend has no atomic CAS");
    assert_eq!(unsupported.kind(), BackendErrorKind::Unsupported);
    assert_eq!(fs::read_to_string(&file).unwrap(), unchanged);

    let plain = backend
        .write_text(&identity, "plain", WritePrecondition::None, &op)
        .await
        .unwrap();
    assert_eq!(plain.guarantee, WriteGuarantee::BestEffort);
    assert_eq!(fs::read_to_string(&file).unwrap(), "plain");
}

#[tokio::test]
async fn check_revision_waits_inside_same_origin_lock() {
    let dir = tempfile::tempdir().unwrap();
    let extra_dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let file = cwd.join("note.txt");
    fs::write(&file, "one").unwrap();
    let workspace = WorkspaceIdentity::new(
        "shared".into(),
        cwd.clone(),
        vec![extra_dir.path().to_path_buf()],
    )
    .unwrap();
    let lock = FileOpLock::new();
    let backend = NativeFileBackend::new(workspace, policy(), lock.clone());
    let op = operation(CancellationToken::new());
    let identity = backend
        .resolve(&file, FileIntent::Write, &op)
        .await
        .unwrap();
    let TextSnapshot::Present { revision, .. } = backend.read_text(&identity, &op).await.unwrap()
    else {
        panic!("file exists");
    };

    let held = lock.wait_for_path(&identity.verified).await;
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let writer = backend.clone();
    let write_op = operation(CancellationToken::new());
    let handle = tokio::spawn(async move {
        let _ = started_tx.send(());
        writer
            .write_text(
                &identity,
                "two",
                WritePrecondition::CheckRevision(revision),
                &write_op,
            )
            .await
    });
    started_rx.await.expect("writer started");
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "one",
        "CheckRevision must wait on the same-origin lock"
    );
    drop(held);
    let receipt = tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("write unblocked")
        .expect("join")
        .expect("write");
    assert_eq!(receipt.guarantee, WriteGuarantee::BestEffort);
    assert_eq!(fs::read_to_string(&file).unwrap(), "two");
}

#[tokio::test]
async fn cancelled_operation_does_not_touch_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let extra_dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let file = cwd.join("note.txt");
    fs::write(&file, "keep").unwrap();
    let (_ws, backend) = backend_for(cwd, extra_dir.path().to_path_buf());
    let cancel = CancellationToken::new();
    cancel.cancel();
    let op = operation(cancel);
    let err = backend
        .resolve(&file, FileIntent::Read, &op)
        .await
        .expect_err("cancelled");
    assert_eq!(err.kind(), BackendErrorKind::Cancelled);
    assert_eq!(fs::read_to_string(&file).unwrap(), "keep");
}

#[tokio::test]
async fn disk_edit_is_a_full_native_operation_on_the_shared_lock() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let note = cwd.join("note.txt");
    let text = "héllo\r\n世界";
    fs::write(&note, text).unwrap();
    fs::create_dir(cwd.join("sub")).unwrap();
    let shared = tools::workspace_mutations().lock_for(&"native".into());
    let again = tools::workspace_mutations().lock_for(&"native".into());
    assert!(FileOpLock::ptr_eq(&shared, &again));
    let workspace = WorkspaceIdentity::new("shared".into(), cwd.clone(), vec![]).unwrap();
    let backend = NativeFileBackend::new(workspace, policy(), again).with_disk_edit();
    assert!(backend.disk_edit());
    let op = operation(CancellationToken::new());
    let id = backend.resolve(&note, FileIntent::Read, &op).await.unwrap();
    match backend.read_text(&id, &op).await.unwrap() {
        TextSnapshot::Present { text: got, .. } => assert_eq!(got, text),
        TextSnapshot::Missing => panic!("unicode file is present"),
    }
    assert_eq!(
        backend.read_binary(&id, &op).await.unwrap(),
        text.as_bytes()
    );
    let root = backend.resolve(&cwd, FileIntent::Read, &op).await.unwrap();
    let listed = backend.list_dir(&root, &op).await.unwrap();
    assert!(listed.iter().any(|entry| entry.path.ends_with("note.txt")));
    assert!(listed.iter().any(|entry| entry.path.ends_with("sub")));
    let unchanged = backend
        .write_text(
            &id,
            "x",
            WritePrecondition::AtomicRevision(TextRevision { token: "no".into() }),
            &op,
        )
        .await
        .expect_err("text read is not compare-and-swap");
    assert_eq!(unchanged.kind(), BackendErrorKind::Unsupported);
    assert_eq!(fs::read_to_string(&note).unwrap(), text);
    let held = shared.wait_for_path(&id.verified).await;
    let pending = tokio::spawn(async move {
        backend
            .write_text(&id, "next", WritePrecondition::None, &op)
            .await
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        !pending.is_finished(),
        "disk edit must take the shared path lock"
    );
    drop(held);
    let receipt = tokio::time::timeout(Duration::from_secs(2), pending)
        .await
        .expect("write unblocked")
        .expect("join")
        .expect("write");
    assert_eq!(receipt.guarantee, WriteGuarantee::BestEffort);
    assert_eq!(fs::read_to_string(&note).unwrap(), "next");
}
