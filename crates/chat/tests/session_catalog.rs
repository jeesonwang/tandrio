use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chat::{
    create_session, cwd_hash, ensure_private_session_dir, session_manifest_path, sessions_dir,
    write_session_manifest, ChatStateHandle, SessionCatalog, SessionStorageLayout,
    SessionWriteLease, CATALOG_PAGE_SIZE,
};
use protocol::{
    ConversationItem, WorkspaceIdentity, ENVIRONMENT_CONTEXT_CLOSE_TAG,
    ENVIRONMENT_CONTEXT_OPEN_TAG,
};
use uuid::Uuid;

fn workspace_for(cwd: &Path) -> WorkspaceIdentity {
    WorkspaceIdentity::new("local".into(), cwd.to_path_buf(), Vec::new()).unwrap()
}

fn write_transcript(path: &Path, cwd: Option<&Path>, title: Option<&str>) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut lines = vec![
        r#"{"schema_version":2}"#.to_string(),
        serde_json::to_string(&ConversationItem::system("sys")).unwrap(),
    ];
    if let Some(cwd) = cwd {
        let env = format!(
            "{ENVIRONMENT_CONTEXT_OPEN_TAG}\n<cwd>{}</cwd>\n{ENVIRONMENT_CONTEXT_CLOSE_TAG}",
            cwd.display()
        );
        lines.push(serde_json::to_string(&ConversationItem::user(env)).unwrap());
    }
    if let Some(title) = title {
        lines.push(serde_json::to_string(&ConversationItem::user(title)).unwrap());
    }
    fs::write(path, lines.join("\n") + "\n").unwrap();
}

#[tokio::test]
async fn catalog_preserves_snapshot() {
    let home_before = std::env::var_os("HOME");
    let root = tempfile::tempdir().unwrap();
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().canonicalize().unwrap();
    let workspace = workspace_for(&cwd);
    let layout = SessionStorageLayout {
        root: root.path().join("injected-root"),
    };
    let mut created = Vec::new();
    for _ in 0..130 {
        created.push(create_session(&layout, &workspace).unwrap());
    }
    let dir = layout.session_dir(&workspace).unwrap();
    let child_id = Uuid::from_u128(10_000).to_string();
    let child_path = dir.join(format!("{child_id}.jsonl"));
    write_transcript(&child_path, Some(&cwd), Some("child hidden"));
    write_session_manifest(&child_path, &workspace, true).unwrap();
    let nested_id = Uuid::from_u128(10_001).to_string();
    let nested = dir
        .join("subagents")
        .join("parent")
        .join(format!("{nested_id}.jsonl"));
    write_transcript(&nested, Some(&cwd), Some("nested child"));

    let catalog = SessionCatalog::new(layout.clone());
    let snapshot = catalog.snapshot(Some(&cwd)).unwrap();
    let snapshot_ids = snapshot.session_ids.clone();
    assert_eq!(snapshot_ids.len(), 130);
    assert!(!snapshot.snapshot_id.contains('/'));
    assert!(!snapshot.snapshot_id.contains('\\'));
    assert!(!root.path().join(&snapshot.snapshot_id).exists());

    let first = catalog.page(&snapshot.snapshot_id, 0).unwrap();
    assert_eq!(first.items.len(), CATALOG_PAGE_SIZE);
    assert_eq!(CATALOG_PAGE_SIZE, 100);
    let renamed_id = snapshot_ids[0].clone();
    let deleted_id = snapshot_ids[1].clone();
    let renamed_path = dir.join(format!("{renamed_id}.jsonl"));
    let deleted_path = dir.join(format!("{deleted_id}.jsonl"));
    let parked = dir.join(format!("{renamed_id}.jsonl.parked"));
    fs::rename(&renamed_path, &parked).unwrap();
    fs::remove_file(&deleted_path).unwrap();
    let created_id = Uuid::from_u128(20_000).to_string();
    write_transcript(
        &dir.join(format!("{created_id}.jsonl")),
        Some(&cwd),
        Some("brand new"),
    );

    let first_again = catalog.page(&snapshot.snapshot_id, 0).unwrap();
    assert_eq!(
        first_again
            .items
            .iter()
            .map(|item| item.session_id.clone())
            .collect::<Vec<_>>(),
        snapshot_ids[..CATALOG_PAGE_SIZE]
    );
    let mut paged_ids = Vec::new();
    let mut offset = 0usize;
    loop {
        let page = catalog.page(&snapshot.snapshot_id, offset).unwrap();
        let count = page.items.len();
        paged_ids.extend(page.items.into_iter().map(|item| item.session_id));
        if count < CATALOG_PAGE_SIZE {
            break;
        }
        offset += count;
    }
    assert_eq!(paged_ids, snapshot_ids);
    assert!(!paged_ids.contains(&child_id));
    assert!(!paged_ids.contains(&nested_id));
    assert!(paged_ids.contains(&deleted_id));
    assert!(paged_ids.contains(&renamed_id));
    assert!(!paged_ids.contains(&created_id));
    assert!(
        catalog
            .page(dir.to_str().unwrap(), 0)
            .unwrap_err()
            .to_string()
            .len()
            > 0
    );
    assert_eq!(std::env::var_os("HOME"), home_before);
}

#[test]
fn native_directory_stays_sessions_dir_and_injection_skips_home() {
    let home_before = std::env::var_os("HOME");
    let home = tempfile::tempdir().unwrap();
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().canonicalize().unwrap();
    let workspace = workspace_for(&cwd);
    let layout = SessionStorageLayout {
        root: home.path().to_path_buf(),
    };
    let native = sessions_dir(home.path(), &cwd).unwrap();
    let injected = layout.session_dir(&workspace).unwrap();
    assert_eq!(injected, native);
    assert_eq!(
        injected,
        home.path()
            .join(".nanobuild")
            .join("sessions")
            .join(cwd_hash(&cwd).unwrap())
    );
    if let Some(process_home) = &home_before {
        assert_ne!(
            injected,
            PathBuf::from(process_home).join(".nanobuild/sessions")
        );
    }
    assert_eq!(std::env::var_os("HOME"), home_before);
}

#[tokio::test]
async fn new_session_writes_private_manifest() {
    let home_before = std::env::var_os("HOME");
    let root = tempfile::tempdir().unwrap();
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().canonicalize().unwrap();
    let workspace = workspace_for(&cwd);
    let layout = SessionStorageLayout {
        root: root.path().to_path_buf(),
    };
    let (id, path) = create_session(&layout, &workspace).unwrap();
    let manifest = session_manifest_path(&path);
    let mode = fs::metadata(&manifest).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let text = fs::read_to_string(&manifest).unwrap();
    assert!(text.contains(&id));
    assert!(text.contains(&cwd.display().to_string()));
    assert!(text.contains("\"child\":false") || text.contains("\"child\": false"));

    let spawned = layout
        .session_dir(&workspace)
        .unwrap()
        .join(format!("{}.jsonl", Uuid::now_v7()));
    ensure_private_session_dir(spawned.parent().unwrap()).unwrap();
    let env = format!(
        "{ENVIRONMENT_CONTEXT_OPEN_TAG}\n<cwd>{}</cwd>\n{ENVIRONMENT_CONTEXT_CLOSE_TAG}",
        cwd.display()
    );
    let chat = ChatStateHandle::spawn_with_environment(spawned.clone(), "sys".into(), Some(env))
        .await
        .unwrap();
    chat.shutdown_history().await.unwrap();
    drop(chat);
    let spawned_manifest = session_manifest_path(&spawned);
    let spawned_mode = fs::metadata(&spawned_manifest)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(spawned_mode, 0o600);
    let spawned_text = fs::read_to_string(&spawned_manifest).unwrap();
    assert!(spawned_text.contains(&cwd.display().to_string()));
    assert_eq!(std::env::var_os("HOME"), home_before);
}

#[test]
fn old_history_backfill_uses_verified_cwd_or_environment_not_hash() {
    let root = tempfile::tempdir().unwrap();
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().canonicalize().unwrap();
    let other_dir = tempfile::tempdir().unwrap();
    let other = other_dir.path().canonicalize().unwrap();
    let workspace = workspace_for(&cwd);
    let layout = SessionStorageLayout {
        root: root.path().to_path_buf(),
    };
    let dir = layout.session_dir(&workspace).unwrap();
    fs::create_dir_all(&dir).unwrap();

    let verified_id = Uuid::from_u128(7).to_string();
    write_transcript(
        &dir.join(format!("{verified_id}.jsonl")),
        None,
        Some("verified"),
    );

    let env_id = Uuid::from_u128(8).to_string();
    write_transcript(
        &dir.join(format!("{env_id}.jsonl")),
        Some(&cwd),
        Some("from env"),
    );

    let hash = "0123456789abcdef";
    assert_ne!(hash, cwd_hash(&cwd).unwrap());
    let mystery = layout.root.join(".nanobuild").join("sessions").join(hash);
    let mystery_id = Uuid::from_u128(9).to_string();
    write_transcript(
        &mystery.join(format!("{mystery_id}.jsonl")),
        None,
        Some("unknown"),
    );

    let mismatch_id = Uuid::from_u128(11).to_string();
    write_transcript(
        &dir.join(format!("{mismatch_id}.jsonl")),
        Some(&other),
        Some("wrong cwd"),
    );

    // Expired manifest: parses, but the stored roots do not prove this directory.
    let stale_id = Uuid::from_u128(12).to_string();
    let stale_path = dir.join(format!("{stale_id}.jsonl"));
    write_transcript(&stale_path, None, Some("stale manifest"));
    let stale_manifest = serde_json::json!({
        "schema_version": 0,
        "session_id": stale_id,
        "namespace": "local",
        "roots": [other.display().to_string()],
        "title": "stale manifest",
        "updated_at": "2020-01-01T00:00:00Z",
        "child": false,
        "directory_hash": "0000000000000000",
    });
    fs::write(
        session_manifest_path(&stale_path),
        serde_json::to_vec(&stale_manifest).unwrap(),
    )
    .unwrap();

    let catalog = SessionCatalog::new(layout);
    let verified = catalog.snapshot(Some(&cwd)).unwrap();
    assert!(verified.session_ids.contains(&verified_id));
    assert!(verified.session_ids.contains(&env_id));
    assert!(!verified.session_ids.contains(&mystery_id));
    assert!(
        verified.session_ids.contains(&stale_id),
        "stale manifest hid the session: ids={:?} diagnostics={:?}",
        verified.session_ids,
        verified.diagnostics
    );
    assert!(
        verified.session_ids.contains(&mismatch_id),
        "unproved environment cwd hid the session: ids={:?} diagnostics={:?}",
        verified.session_ids,
        verified.diagnostics
    );
    assert!(
        !verified
            .diagnostics
            .iter()
            .any(|line| { line.contains(&stale_id) || line.contains(&mismatch_id) }),
        "{:?}",
        verified.diagnostics
    );
    let verified_page = catalog.page(&verified.snapshot_id, 0).unwrap();
    let verified_item = verified_page
        .items
        .iter()
        .find(|item| item.session_id == verified_id)
        .unwrap();
    assert_eq!(verified_item.workspace.roots(), &[cwd.clone()]);
    assert_eq!(verified_item.title.as_deref(), Some("verified"));
    assert!(verified_item.updated_at.contains('T'));
    for id in [&stale_id, &mismatch_id] {
        let item = verified_page
            .items
            .iter()
            .find(|item| item.session_id == *id)
            .unwrap_or_else(|| panic!("proved directory hid {id}"));
        assert_eq!(item.workspace.roots(), &[cwd.clone()]);
    }

    let all = catalog.snapshot(None).unwrap();
    assert!(all.session_ids.contains(&env_id));
    assert!(!all.session_ids.contains(&mystery_id));
    assert!(!all.session_ids.contains(&mismatch_id));
    assert!(!all.session_ids.contains(&stale_id));
    let env_item = catalog
        .page(&all.snapshot_id, 0)
        .unwrap()
        .items
        .into_iter()
        .find(|item| item.session_id == env_id)
        .unwrap();
    assert_eq!(env_item.workspace.roots(), &[cwd.clone()]);
    assert_eq!(env_item.title.as_deref(), Some("from env"));
    assert!(
        all.diagnostics.iter().any(|line| {
            line.contains(&mystery_id)
                && line.contains(hash)
                && line.contains("cannot be proved")
                && !line.contains(&format!("/{hash}"))
        }),
        "{:?}",
        all.diagnostics
    );
    assert!(
        all.diagnostics
            .iter()
            .any(|line| line.contains(&mismatch_id) && line.contains("cannot be proved")),
        "{:?}",
        all.diagnostics
    );
    assert!(
        all.diagnostics
            .iter()
            .any(|line| line.contains(&stale_id) && line.contains("cannot be proved")),
        "{:?}",
        all.diagnostics
    );
}

#[test]
fn snapshot_cursor_is_not_a_path_and_pages_are_connection_local() {
    let root = tempfile::tempdir().unwrap();
    let layout = SessionStorageLayout {
        root: root.path().to_path_buf(),
    };
    let left = SessionCatalog::new(layout.clone());
    let right = SessionCatalog::new(layout);
    let snap = left.snapshot(None).unwrap();
    assert!(left.page(&snap.snapshot_id, 0).is_ok());
    assert!(right.page(&snap.snapshot_id, 0).is_err());
    assert!(left.page(root.path().to_str().unwrap(), 0).is_err());
    assert!(!snap.snapshot_id.contains('/'));
}

#[test]
fn connection_keeps_eight_snapshots_for_five_minutes() {
    let root = tempfile::tempdir().unwrap();
    let layout = SessionStorageLayout {
        root: root.path().to_path_buf(),
    };
    let now = Arc::new(Mutex::new(Instant::now()));
    let clock = Arc::clone(&now);
    let catalog = SessionCatalog::with_clock(layout, move || *clock.lock().unwrap());
    let mut ids = Vec::new();
    for _ in 0..8 {
        ids.push(catalog.snapshot(None).unwrap().snapshot_id);
    }
    assert!(catalog.page(&ids[0], 0).is_ok());
    let ninth = catalog.snapshot(None).unwrap().snapshot_id;
    assert!(catalog.page(&ids[0], 0).is_err());
    assert!(catalog.page(&ids[1], 0).is_ok());
    assert!(catalog.page(&ninth, 0).is_ok());
    *now.lock().unwrap() += Duration::from_secs(5 * 60);
    assert!(catalog.page(&ninth, 0).is_err());
    assert!(catalog.page(&ids[1], 0).is_err());
}

#[tokio::test]
async fn read_only_catalog_does_not_take_write_lease() {
    let root = tempfile::tempdir().unwrap();
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().canonicalize().unwrap();
    let workspace = workspace_for(&cwd);
    let layout = SessionStorageLayout {
        root: root.path().to_path_buf(),
    };
    let (id, path) = create_session(&layout, &workspace).unwrap();
    let catalog = SessionCatalog::new(layout);
    let held = SessionWriteLease::acquire(&path).unwrap();
    let snap = catalog.snapshot(Some(&cwd)).unwrap();
    assert!(snap.session_ids.contains(&id));
    drop(held);
    let after = SessionWriteLease::acquire(&path);
    assert!(after.is_ok());
}

#[tokio::test]
async fn remote_namespaces_persist_without_local_cwd() {
    let root = tempfile::tempdir().unwrap();
    let logical = PathBuf::from(format!("/remote-only-{}/project", Uuid::now_v7()));
    assert!(!logical.exists());
    let layout = SessionStorageLayout {
        root: root.path().to_path_buf(),
    };
    let catalog = SessionCatalog::new(layout.clone());
    let mut paths = Vec::new();
    for namespace in ["ssh:alpha", "ssh:beta"] {
        let workspace = WorkspaceIdentity::new(namespace.into(), logical.clone(), vec![]).unwrap();
        let (id, path) = create_session(&layout, &workspace).unwrap();
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        chat.push_user_message(namespace.into()).await.unwrap();
        chat.shutdown_history().await.unwrap();
        paths.push((id, path, workspace));
    }
    assert_ne!(paths[0].1.parent(), paths[1].1.parent());
    for (id, path, workspace) in &paths {
        let selected = catalog.snapshot_workspace(workspace).unwrap();
        assert_eq!(selected.session_ids, vec![id.clone()]);
        let page = catalog.page(&selected.snapshot_id, 0).unwrap();
        assert_eq!(&page.items[0].workspace, workspace);
        assert_eq!(
            layout
                .session_dir(&page.items[0].workspace)
                .unwrap()
                .join(format!("{id}.jsonl")),
            *path
        );
        let expanded = WorkspaceIdentity::new(
            workspace.namespace().into(),
            logical.clone(),
            vec![PathBuf::from("/another-root")],
        )
        .unwrap();
        assert_eq!(
            catalog.snapshot_workspace(&expanded).unwrap().session_ids,
            vec![id.clone()]
        );
    }
    let normalized =
        WorkspaceIdentity::new("ssh:alpha".into(), logical.join("child/.."), vec![]).unwrap();
    assert_eq!(
        chat::workspace_hash(&normalized).unwrap(),
        chat::workspace_hash(&paths[0].2).unwrap()
    );
    let other = WorkspaceIdentity::new("ssh:wrong".into(), logical.clone(), vec![]).unwrap();
    assert!(catalog
        .snapshot_workspace(&other)
        .unwrap()
        .session_ids
        .is_empty());
    let all = catalog.snapshot(None).unwrap();
    assert_eq!(all.session_ids.len(), 2);
    fs::remove_file(session_manifest_path(&paths[0].1)).unwrap();
    assert!(catalog
        .snapshot_workspace(&paths[0].2)
        .unwrap()
        .session_ids
        .is_empty());
    assert_eq!(
        catalog.snapshot(None).unwrap().session_ids,
        vec![paths[1].0.clone()]
    );
}

#[test]
fn local_native_hash_and_manifest_validation() {
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let local = workspace_for(cwd.path());
    let native = WorkspaceIdentity::new("native".into(), cwd.path().into(), vec![]).unwrap();
    assert_eq!(
        chat::workspace_hash(&local).unwrap(),
        cwd_hash(cwd.path()).unwrap()
    );
    assert_eq!(
        chat::workspace_hash(&native).unwrap(),
        chat::workspace_hash(&local).unwrap()
    );
    let layout = SessionStorageLayout {
        root: root.path().into(),
    };
    let (id, path) = create_session(&layout, &native).unwrap();
    let catalog = SessionCatalog::new(layout);
    assert_eq!(
        catalog.snapshot_workspace(&local).unwrap().session_ids,
        vec![id.clone()]
    );
    let manifest_path = session_manifest_path(&path);
    let original: serde_json::Value =
        serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    for (key, value) in [
        ("namespace", ""),
        ("namespace", "ssh:wrong"),
        ("directory_hash", "0000000000000000"),
    ] {
        let mut corrupted = original.clone();
        corrupted[key] = value.into();
        fs::write(&manifest_path, serde_json::to_vec(&corrupted).unwrap()).unwrap();
        assert!(catalog
            .snapshot_workspace(&local)
            .unwrap()
            .session_ids
            .is_empty());
        assert!(catalog.snapshot(None).unwrap().session_ids.is_empty());
    }
    // Older v1 local manifests lacked the optional directory_hash.
    let mut old = original;
    old.as_object_mut().unwrap().remove("directory_hash");
    fs::write(&manifest_path, serde_json::to_vec(&old).unwrap()).unwrap();
    assert_eq!(
        catalog.snapshot(Some(cwd.path())).unwrap().session_ids,
        vec![id]
    );
}
