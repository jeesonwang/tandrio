use tokio_util::sync::CancellationToken;
use tools::{
    BackendOperationContext, ExecutionOwner, FileBackend, FileIntent, FileOpLock,
    NativeFileBackend, ReadGuardPhase, SessionPolicy, WorkspaceIdentity,
};
#[tokio::test]
async fn bounded_backend_rejects_content_and_directory_over_limit() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    std::fs::write(root.join("file"), vec![b'a'; 1025]).unwrap();
    let workspace = WorkspaceIdentity::new("limited".into(), root.clone(), vec![]).unwrap();
    let backend = NativeFileBackend::new(workspace, SessionPolicy::default(), FileOpLock::new())
        .with_read_limits(1024, 1);
    let op = BackendOperationContext {
        owner: ExecutionOwner {
            session_id: "test".into(),
            executor_id: None,
            turn_id: None,
        },
        cancel: CancellationToken::new(),
        phase: ReadGuardPhase::Preview,
    };
    let file = backend
        .resolve(&root.join("file"), FileIntent::Read, &op)
        .await
        .unwrap();
    assert!(backend.read_text(&file, &op).await.is_err());
    assert!(backend.read_binary(&file, &op).await.is_err());
    std::fs::write(root.join("second"), "").unwrap();
    let dir = backend.resolve(&root, FileIntent::Read, &op).await.unwrap();
    assert!(backend.list_dir(&dir, &op).await.is_err());
}

#[tokio::test]
async fn directory_limit_is_exact_and_never_returns_partial_success() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let workspace = WorkspaceIdentity::new("limited".into(), root.clone(), vec![]).unwrap();
    let backend = NativeFileBackend::new(workspace, SessionPolicy::default(), FileOpLock::new())
        .with_read_limits(1024, 1);
    let op = BackendOperationContext {
        owner: ExecutionOwner {
            session_id: "test".into(),
            executor_id: None,
            turn_id: None,
        },
        cancel: CancellationToken::new(),
        phase: ReadGuardPhase::Preview,
    };
    let dir = backend.resolve(&root, FileIntent::Read, &op).await.unwrap();
    assert!(backend.list_dir(&dir, &op).await.unwrap().is_empty());
    std::fs::write(root.join("one"), "ok").unwrap();
    assert_eq!(backend.list_dir(&dir, &op).await.unwrap().len(), 1);
    std::fs::write(root.join("two"), "ok").unwrap();
    assert!(backend.list_dir(&dir, &op).await.is_err());
}

#[tokio::test]
async fn pinned_directory_clones_and_limit_retries_have_independent_cursors() {
    let temp = tempfile::tempdir().unwrap();
    let parent = temp.path().canonicalize().unwrap();
    let a = parent.join("a");
    let b = parent.join("b");
    std::fs::create_dir(&a).unwrap();
    std::fs::create_dir(&b).unwrap();
    std::fs::write(a.join("one"), "").unwrap();
    std::fs::write(a.join("two"), "").unwrap();
    std::fs::write(b.join("one"), "").unwrap();
    let workspace = WorkspaceIdentity::new("pinned".into(), a.clone(), vec![b.clone()]).unwrap();
    let files = NativeFileBackend::new(workspace, SessionPolicy::default(), FileOpLock::new())
        .with_read_limits(1024, 1)
        .with_pinned_roots()
        .unwrap();
    let op = BackendOperationContext {
        owner: ExecutionOwner {
            session_id: "test".into(),
            executor_id: None,
            turn_id: None,
        },
        cancel: CancellationToken::new(),
        phase: ReadGuardPhase::Preview,
    };
    let aid = files.resolve(&a, FileIntent::Read, &op).await.unwrap();
    let bid = files.resolve(&b, FileIntent::Read, &op).await.unwrap();
    for _ in 0..3 {
        assert!(
            files.list_dir(&aid, &op).await.is_err(),
            "entry-limit failure changed the pinned cursor"
        );
    }
    std::fs::remove_file(a.join("two")).unwrap();
    let clone = files.clone();
    for _ in 0..3 {
        let (left, right) = tokio::join!(files.list_dir(&aid, &op), clone.list_dir(&bid, &op));
        assert_eq!(left.unwrap().len(), 1);
        assert_eq!(right.unwrap().len(), 1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pinned_directory_threads_do_not_share_offsets_across_roots_or_clones() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let b = root.join("b");
    std::fs::create_dir(&b).unwrap();
    std::fs::write(root.join("one"), "").unwrap();
    std::fs::write(b.join("two"), "").unwrap();
    let workspace = WorkspaceIdentity::new("pinned".into(), root.clone(), vec![b.clone()]).unwrap();
    let files = NativeFileBackend::new(workspace, SessionPolicy::default(), FileOpLock::new())
        .with_read_limits(1024, 8)
        .with_pinned_roots()
        .unwrap();
    let op = BackendOperationContext {
        owner: ExecutionOwner {
            session_id: "threads".into(),
            executor_id: None,
            turn_id: None,
        },
        cancel: CancellationToken::new(),
        phase: ReadGuardPhase::Preview,
    };
    let ids = [
        files.resolve(&root, FileIntent::Read, &op).await.unwrap(),
        files.resolve(&b, FileIntent::Read, &op).await.unwrap(),
    ];
    let mut tasks = Vec::new();
    for (index, id) in ids.into_iter().enumerate() {
        let files = files.clone();
        let op = op.clone();
        tasks.push(tokio::task::spawn_blocking(move || {
            let handle = tokio::runtime::Handle::current();
            for _ in 0..20 {
                assert_eq!(
                    handle.block_on(files.list_dir(&id, &op)).unwrap().len(),
                    if index == 0 { 2 } else { 1 }
                );
            }
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
}
