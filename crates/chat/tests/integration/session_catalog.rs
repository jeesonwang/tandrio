use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chat::{
    create_session, cwd_hash, ensure_private_session_dir, inspect_resume_log,
    session_manifest_path, sessions_dir, write_session_manifest, ChatError, ChatStateHandle,
    ResumeEligibility, SessionCatalog, SessionStorageLayout, SessionWriteLease, CATALOG_PAGE_SIZE,
    JSONL_SCHEMA_VERSION, MAX_JSONL_LINE_BYTES,
};
use protocol::{
    ConversationItem, ImageRef, SessionMetaItem, ToolCall, UserItem, WorkspaceIdentity,
    ENVIRONMENT_CONTEXT_CLOSE_TAG, ENVIRONMENT_CONTEXT_OPEN_TAG,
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
    assert!(!catalog
        .page(dir.to_str().unwrap(), 0)
        .unwrap_err()
        .to_string()
        .is_empty());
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
            .join(".tandrio")
            .join("sessions")
            .join(cwd_hash(&cwd).unwrap())
    );
    if let Some(process_home) = &home_before {
        assert_ne!(
            injected,
            PathBuf::from(process_home).join(".tandrio/sessions")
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
    let mystery = layout.root.join(".tandrio").join("sessions").join(hash);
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
    assert_eq!(verified_item.workspace.roots(), std::slice::from_ref(&cwd));
    assert_eq!(verified_item.title.as_deref(), Some("verified"));
    assert!(verified_item.updated_at.contains('T'));
    for id in [&stale_id, &mismatch_id] {
        let item = verified_page
            .items
            .iter()
            .find(|item| item.session_id == *id)
            .unwrap_or_else(|| panic!("proved directory hid {id}"));
        assert_eq!(item.workspace.roots(), std::slice::from_ref(&cwd));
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
    assert_eq!(env_item.workspace.roots(), std::slice::from_ref(&cwd));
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

#[tokio::test]
async fn long_first_prompt_and_late_user_turn_are_resumable() {
    let dir = tempfile::tempdir().unwrap();

    let path_70_kib = dir.path().join("long_70k.jsonl");
    let long_prompt = "p".repeat(70 * 1024);
    let mut lines_70k = vec![
        r#"{"schema_version":2}"#.to_string(),
        serde_json::to_string(&ConversationItem::system("sys")).unwrap(),
        serde_json::to_string(&ConversationItem::user(long_prompt.clone())).unwrap(),
    ];
    fs::write(&path_70_kib, lines_70k.join("\n") + "\n").unwrap();
    lines_70k.clear();

    let loaded_70k = ChatStateHandle::load(path_70_kib.clone(), "sys".into())
        .await
        .unwrap();
    let loaded_70k_items = loaded_70k.items().await.unwrap();
    assert!(loaded_70k_items.iter().any(|item| matches!(
        item,
        ConversationItem::User(user) if user.content == long_prompt
    )));
    loaded_70k.shutdown_history().await.unwrap();

    let path_line_66 = dir.path().join("late_line_66.jsonl");
    let mut lines_66 = vec![
        r#"{"schema_version":2}"#.to_string(),
        serde_json::to_string(&ConversationItem::system("sys")).unwrap(),
    ];
    for idx in 0..63 {
        lines_66.push(
            serde_json::to_string(&ConversationItem::assistant(
                format!("bootstrap-{idx}"),
                Vec::new(),
            ))
            .unwrap(),
        );
    }
    lines_66.push(serde_json::to_string(&ConversationItem::user("line 66 prompt")).unwrap());
    assert_eq!(lines_66.len(), 66);
    fs::write(&path_line_66, lines_66.join("\n") + "\n").unwrap();

    let loaded_66 = ChatStateHandle::load(path_line_66.clone(), "sys".into())
        .await
        .unwrap();
    let loaded_66_items = loaded_66.items().await.unwrap();
    assert!(loaded_66_items.iter().any(|item| matches!(
        item,
        ConversationItem::User(user) if user.content == "line 66 prompt"
    )));
    loaded_66.shutdown_history().await.unwrap();

    // Legacy lightweight preview helpers miss >64 KiB and line 66+.
    assert!(chat::session_picker_meta(&path_70_kib).is_none());
    assert!(chat::first_user_preview(&path_70_kib).is_none());
    assert!(chat::first_user_preview(&path_line_66).is_none());

    let scan_70_kib = inspect_resume_log(&path_70_kib);
    let scan_user_on_line_66 = inspect_resume_log(&path_line_66);
    assert!(matches!(scan_70_kib, ResumeEligibility::Resumable(_)));
    assert!(matches!(
        scan_user_on_line_66,
        ResumeEligibility::Resumable(_)
    ));
}

fn exact_size_user_line(content: &str, target_bytes: usize) -> Vec<u8> {
    let base = serde_json::to_vec(&serde_json::json!({
        "type": "user",
        "content": content,
        "padding": "",
    }))
    .unwrap();
    let pad_len = target_bytes
        .checked_sub(base.len())
        .expect("target_bytes smaller than base JSON");
    let padded = serde_json::to_vec(&serde_json::json!({
        "type": "user",
        "content": content,
        "padding": "p".repeat(pad_len),
    }))
    .unwrap();
    assert_eq!(padded.len(), target_bytes);
    padded
}

fn write_raw_lines(path: &Path, lines: &[&[u8]], eol: &[u8], trailing_eol: bool) {
    let mut out = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        out.extend_from_slice(line);
        if idx + 1 < lines.len() || trailing_eol {
            out.extend_from_slice(eol);
        }
    }
    fs::write(path, out).unwrap();
}

#[tokio::test]
async fn resume_eligibility_matches_loader_after_first_user_message() {
    let dir = tempfile::tempdir().unwrap();
    let line_limit = MAX_JSONL_LINE_BYTES;
    assert_eq!(line_limit, 16 * 1024 * 1024);

    let sys = serde_json::to_vec(&ConversationItem::system("sys")).unwrap();
    let first_user = serde_json::to_vec(&ConversationItem::user("first user")).unwrap();
    let exact_line = exact_size_user_line("after first user", line_limit);
    let over_line = exact_size_user_line("after first user", line_limit + 1);

    let path_lf = dir.path().join("exact_lf.jsonl");
    write_raw_lines(
        &path_lf,
        &[b"{\"schema_version\":2}", &sys, &first_user, &exact_line],
        b"\n",
        true,
    );
    let loaded_lf = ChatStateHandle::load(path_lf.clone(), "sys".into()).await;
    assert!(loaded_lf.is_ok(), "loader must accept exact 16 MiB LF");
    loaded_lf.unwrap().shutdown_history().await.unwrap();
    let exact_lf_is_resumable = matches!(
        inspect_resume_log(&path_lf),
        ResumeEligibility::Resumable(_)
    );

    let path_crlf = dir.path().join("exact_crlf.jsonl");
    write_raw_lines(
        &path_crlf,
        &[b"{\"schema_version\":2}", &sys, &first_user, &exact_line],
        b"\r\n",
        true,
    );
    let loaded_crlf = ChatStateHandle::load(path_crlf.clone(), "sys".into()).await;
    assert!(loaded_crlf.is_ok(), "loader must accept exact 16 MiB CRLF");
    loaded_crlf.unwrap().shutdown_history().await.unwrap();
    let exact_crlf_is_resumable = matches!(
        inspect_resume_log(&path_crlf),
        ResumeEligibility::Resumable(_)
    );
    assert!(exact_lf_is_resumable && exact_crlf_is_resumable);

    for (name, eol) in [
        ("extra_lf.jsonl", &b"\n"[..]),
        ("extra_crlf.jsonl", &b"\r\n"[..]),
    ] {
        let path_extra = dir.path().join(name);
        write_raw_lines(
            &path_extra,
            &[b"{\"schema_version\":2}", &sys, &first_user, &over_line],
            eol,
            true,
        );
        let load_err = ChatStateHandle::load(path_extra.clone(), "sys".into())
            .await
            .map(|_| ())
            .unwrap_err();
        assert!(matches!(load_err, ChatError::OversizedJsonlLine { .. }));
        let extra_byte = inspect_resume_log(&path_extra);
        assert!(matches!(
            extra_byte,
            ResumeEligibility::Unreadable(ChatError::OversizedJsonlLine { .. })
        ));
    }

    let wm = br#"{"type":"identity_watermark","version":1,"namespace":"0123456789abcdef0123456789abcdef","history_epoch":0,"next_sequence":2}"#;
    let corrupt_v4_path = dir.path().join("corrupt_after_user_v4.jsonl");
    write_raw_lines(
        &corrupt_v4_path,
        &[
            b"{\"schema_version\":4}",
            wm,
            &sys,
            &first_user,
            b"{\"broken\":",
        ],
        b"\n",
        true,
    );
    let load_corrupt = ChatStateHandle::load(corrupt_v4_path.clone(), "sys".into())
        .await
        .map(|_| ());
    assert!(matches!(load_corrupt, Err(ChatError::PersistenceFailed(_))));
    assert!(matches!(
        inspect_resume_log(&corrupt_v4_path),
        ResumeEligibility::Unreadable(ChatError::PersistenceFailed(_))
    ));

    let assistant = serde_json::to_vec(&ConversationItem::assistant(
        "",
        vec![ToolCall {
            id: "c1".into(),
            name: "read_file".into(),
            arguments: "{}".into(),
        }],
    ))
    .unwrap();
    let batch = br#"{"type":"tool_batch_identity","version":1,"batch_id":"b:0123456789abcdef0123456789abcdef:1","turn_id":"t1","executor_id":"e1","history_epoch":0,"mode":"normal","assistant_count":1,"entries":[{"assistant_offset":0,"raw_index":0,"provider_call_id":"c1","selected":true,"display_id":"tool:v4:0123456789abcdef0123456789abcdef:2:e1:0:1","sequence":1}]}"#;
    let misaligned_result = br#"{"type":"tool_result","tool_call_id":"c1","content":"ok","acp_identity":{"version":1,"batch_id":"b:0123456789abcdef0123456789abcdef:1","assistant_offset":0,"raw_index":0,"display_id":"tool:v4:0123456789abcdef0123456789abcdef:2:e1:0:1","provider_call_id":"wrong-call","source":"observed"}}"#;
    let invalid_v4_path = dir.path().join("invalid_v4_binding.jsonl");
    write_raw_lines(
        &invalid_v4_path,
        &[
            b"{\"schema_version\":4}",
            wm,
            &sys,
            &first_user,
            &assistant,
            batch,
            misaligned_result,
        ],
        b"\n",
        true,
    );
    let load_invalid = ChatStateHandle::load(invalid_v4_path.clone(), "sys".into())
        .await
        .map(|_| ());
    assert!(matches!(load_invalid, Err(ChatError::PersistenceFailed(_))));
    let invalid_v4_binding = inspect_resume_log(&invalid_v4_path);
    assert!(matches!(
        invalid_v4_binding,
        ResumeEligibility::Unreadable(ChatError::PersistenceFailed(_))
    ));

    let env = format!(
        "{ENVIRONMENT_CONTEXT_OPEN_TAG}\n<cwd>/repo</cwd>\n{ENVIRONMENT_CONTEXT_CLOSE_TAG}"
    );
    let env_line = serde_json::to_vec(&ConversationItem::user(env)).unwrap();
    let system_only_path = dir.path().join("system_only.jsonl");
    write_raw_lines(
        &system_only_path,
        &[b"{\"schema_version\":2}", &sys, &env_line],
        b"\n",
        true,
    );
    let loaded_sys = ChatStateHandle::load(system_only_path.clone(), "sys".into())
        .await
        .unwrap();
    loaded_sys.shutdown_history().await.unwrap();
    let system_only = inspect_resume_log(&system_only_path);
    assert!(matches!(system_only, ResumeEligibility::NoValidUserTurn));

    let whitespace_path = dir.path().join("whitespace_only.jsonl");
    let whitespace_user = serde_json::to_vec(&ConversationItem::user("   \n\t  ")).unwrap();
    write_raw_lines(
        &whitespace_path,
        &[b"{\"schema_version\":2}", &sys, &whitespace_user],
        b"\n",
        true,
    );
    let loaded_ws = ChatStateHandle::load(whitespace_path.clone(), "sys".into())
        .await
        .unwrap();
    loaded_ws.shutdown_history().await.unwrap();
    assert!(matches!(
        inspect_resume_log(&whitespace_path),
        ResumeEligibility::NoValidUserTurn
    ));

    let image_only_path = dir.path().join("image_only.jsonl");
    let image_user = serde_json::to_vec(&ConversationItem::User(UserItem {
        content: "  \n".into(),
        images: vec![ImageRef::path("shot.png")],
        prompt_index: None,
        skill_invocation: None,
        created_at: None,
        interjection: false,
        client_message: None,
        user_authored_text: None,
    }))
    .unwrap();
    write_raw_lines(
        &image_only_path,
        &[b"{\"schema_version\":2}", &sys, &image_user],
        b"\n",
        true,
    );
    let loaded_img = ChatStateHandle::load(image_only_path.clone(), "sys".into())
        .await
        .unwrap();
    loaded_img.shutdown_history().await.unwrap();
    let image_only_title = match inspect_resume_log(&image_only_path) {
        ResumeEligibility::Resumable(meta) => meta.title,
        other => panic!("image-only turn must be resumable, got {other:?}"),
    };
    assert_eq!(image_only_title, "Untitled session");
}

#[tokio::test]
async fn resume_eligibility_matches_loader_for_legacy_malformed_and_v4_defects() {
    let dir = tempfile::tempdir().unwrap();
    let sys = serde_json::to_vec(&ConversationItem::system("sys")).unwrap();
    let user = serde_json::to_vec(&ConversationItem::user("valid prompt")).unwrap();

    // 1. Legacy v2/v3 malformed middle line -> loader accepts, scan is Resumable.
    let mid_bad = dir.path().join("legacy_mid_bad.jsonl");
    write_raw_lines(
        &mid_bad,
        &[
            b"{\"schema_version\":2}",
            &sys,
            b"{\"type\":\"corrupt_middle\"}",
            &user,
        ],
        b"\n",
        true,
    );
    let loaded = ChatStateHandle::load(mid_bad.clone(), "sys".into())
        .await
        .unwrap();
    loaded.shutdown_history().await.unwrap();
    assert!(matches!(
        inspect_resume_log(&mid_bad),
        ResumeEligibility::Resumable(meta) if meta.title == "valid prompt"
    ));

    // 2. Legacy v2/v3 tolerable malformed tail -> loader accepts, scan is Resumable without mutating disk.
    let tail_bad = dir.path().join("legacy_tail_bad.jsonl");
    write_raw_lines(
        &tail_bad,
        &[
            b"{\"schema_version\":2}",
            &sys,
            &user,
            b"{\"type\":\"user\",\"content\":\"truncated",
        ],
        b"\n",
        false,
    );
    let before_bytes = fs::read(&tail_bad).unwrap();
    assert!(matches!(
        inspect_resume_log(&tail_bad),
        ResumeEligibility::Resumable(meta) if meta.title == "valid prompt"
    ));
    assert_eq!(fs::read(&tail_bad).unwrap(), before_bytes);
    let loaded = ChatStateHandle::load(tail_bad.clone(), "sys".into())
        .await
        .unwrap();
    loaded.shutdown_history().await.unwrap();

    // 3. An unterminated v4 fragment is recoverable. Only the writer seals it.
    let wm = br#"{"type":"identity_watermark","version":1,"namespace":"0123456789abcdef0123456789abcdef","history_epoch":0,"next_sequence":1}"#;
    let v4_tail_bad = dir.path().join("v4_tail_bad.jsonl");
    write_raw_lines(
        &v4_tail_bad,
        &[
            b"{\"schema_version\":4}",
            wm,
            &sys,
            &user,
            b"{\"type\":\"user\",\"content\":\"truncated",
        ],
        b"\n",
        false,
    );
    let before_bytes = fs::read(&v4_tail_bad).unwrap();
    assert!(matches!(
        inspect_resume_log(&v4_tail_bad),
        ResumeEligibility::Resumable(_)
    ));
    assert_eq!(fs::read(&v4_tail_bad).unwrap(), before_bytes);
    let loaded = ChatStateHandle::load(v4_tail_bad.clone(), "sys".into())
        .await
        .unwrap();
    loaded
        .push_user_message("after crash".into())
        .await
        .unwrap();
    loaded.shutdown_history().await.unwrap();
    assert!(matches!(
        inspect_resume_log(&v4_tail_bad),
        ResumeEligibility::Resumable(_)
    ));
    assert!(!fs::read_to_string(&v4_tail_bad)
        .unwrap()
        .contains("truncated"));

    // 4. Unsupported schema version -> loader fails with UnsupportedSchema, scan is Unreadable(UnsupportedSchema).
    let future_schema = dir.path().join("future.jsonl");
    let future_hdr = format!("{{\"schema_version\":{}}}", JSONL_SCHEMA_VERSION + 1);
    write_raw_lines(
        &future_schema,
        &[future_hdr.as_bytes(), &sys, &user],
        b"\n",
        true,
    );
    let err = ChatStateHandle::load(future_schema.clone(), "sys".into())
        .await
        .map(|_| ())
        .unwrap_err();
    assert!(matches!(err, ChatError::UnsupportedSchema { .. }));
    assert!(matches!(
        inspect_resume_log(&future_schema),
        ResumeEligibility::Unreadable(ChatError::UnsupportedSchema { .. })
    ));

    // 5. v4 missing watermark -> loader fails closed, scan is Unreadable.
    let v4_no_wm = dir.path().join("v4_no_wm.jsonl");
    write_raw_lines(
        &v4_no_wm,
        &[b"{\"schema_version\":4}", &sys, &user],
        b"\n",
        true,
    );
    assert!(ChatStateHandle::load(v4_no_wm.clone(), "sys".into())
        .await
        .is_err());
    assert!(matches!(
        inspect_resume_log(&v4_no_wm),
        ResumeEligibility::Unreadable(ChatError::PersistenceFailed(_))
    ));

    // 6. v4 invalid watermark -> loader fails closed, scan is Unreadable.
    let v4_bad_wm = dir.path().join("v4_bad_wm.jsonl");
    write_raw_lines(
        &v4_bad_wm,
        &[
            b"{\"schema_version\":4}",
            br#"{"type":"identity_watermark","version":99,"namespace":"bad","history_epoch":0,"next_sequence":1}"#,
            &sys,
            &user,
        ],
        b"\n",
        true,
    );
    assert!(ChatStateHandle::load(v4_bad_wm.clone(), "sys".into())
        .await
        .is_err());
    assert!(matches!(
        inspect_resume_log(&v4_bad_wm),
        ResumeEligibility::Unreadable(ChatError::PersistenceFailed(_))
    ));

    // 7. v4 batch identity defect (assistant_count mismatch) -> loader fails closed, scan is Unreadable.
    let assistant = serde_json::to_vec(&ConversationItem::assistant(
        "",
        vec![ToolCall {
            id: "c1".into(),
            name: "read_file".into(),
            arguments: "{}".into(),
        }],
    ))
    .unwrap();
    let bad_batch = br#"{"type":"tool_batch_identity","version":1,"batch_id":"b:0123456789abcdef0123456789abcdef:1","turn_id":"t1","executor_id":"e1","history_epoch":0,"mode":"normal","assistant_count":2,"entries":[{"assistant_offset":0,"raw_index":0,"provider_call_id":"c1","selected":true,"display_id":"tool:v4:0123456789abcdef0123456789abcdef:2:e1:0:1","sequence":1}]}"#;
    let v4_bad_batch = dir.path().join("v4_bad_batch.jsonl");
    write_raw_lines(
        &v4_bad_batch,
        &[
            b"{\"schema_version\":4}",
            wm,
            &sys,
            &user,
            &assistant,
            bad_batch,
        ],
        b"\n",
        true,
    );
    assert!(ChatStateHandle::load(v4_bad_batch.clone(), "sys".into())
        .await
        .is_err());
    assert!(matches!(
        inspect_resume_log(&v4_bad_batch),
        ResumeEligibility::Unreadable(ChatError::PersistenceFailed(_))
    ));

    // 8. Image-only turn with explicit rename uses the explicit rename.
    let img_renamed = dir.path().join("img_renamed.jsonl");
    let img_user = serde_json::to_vec(&ConversationItem::User(UserItem {
        content: "".into(),
        images: vec![ImageRef::path("img.png")],
        prompt_index: None,
        skill_invocation: None,
        created_at: None,
        interjection: false,
        client_message: None,
        user_authored_text: None,
    }))
    .unwrap();
    let meta_rename = serde_json::to_vec(&ConversationItem::SessionMeta(SessionMetaItem {
        title: Some("Screenshot review".into()),
        manual: true,
        creation_source: None,
    }))
    .unwrap();
    write_raw_lines(
        &img_renamed,
        &[b"{\"schema_version\":2}", &sys, &img_user, &meta_rename],
        b"\n",
        true,
    );
    assert!(matches!(
        inspect_resume_log(&img_renamed),
        ResumeEligibility::Resumable(meta) if meta.title == "Screenshot review"
    ));
}

#[test]
fn legacy_title_and_first_user_preview_keep_display_semantics() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy_vs_strict.jsonl");
    let wm = br#"{"type":"identity_watermark","version":1,"namespace":"0123456789abcdef0123456789abcdef","history_epoch":0,"next_sequence":1}"#;
    let sys = serde_json::to_vec(&ConversationItem::system("sys")).unwrap();
    let first_user = serde_json::to_vec(&ConversationItem::user("short prompt")).unwrap();
    let meta = serde_json::to_vec(&ConversationItem::SessionMeta(SessionMetaItem {
        title: Some("Explicit title".into()),
        manual: true,
        creation_source: None,
    }))
    .unwrap();
    let bad_v4 = br#"{"type":"tool_result","tool_call_id":"c1","content":"ok","acp_identity":123}"#;
    write_raw_lines(
        &path,
        &[
            b"{\"schema_version\":4}",
            wm,
            &sys,
            &first_user,
            &meta,
            bad_v4,
        ],
        b"\n",
        true,
    );

    assert!(matches!(
        inspect_resume_log(&path),
        ResumeEligibility::Unreadable(ChatError::PersistenceFailed(_))
    ));
    assert_eq!(
        chat::session_picker_title(&path).as_deref(),
        Some("Explicit title")
    );
    assert_eq!(
        chat::first_user_preview(&path).as_deref(),
        Some("short prompt")
    );
}

#[test]
fn inspect_resume_candidate_skips_headless_even_with_corrupt_trailing_records() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("headless_bad_tail.jsonl");
    let wm = br#"{"type":"identity_watermark","version":1,"namespace":"0123456789abcdef0123456789abcdef","history_epoch":0,"next_sequence":1}"#;
    let sys = serde_json::to_vec(&ConversationItem::system("sys")).unwrap();
    let meta = serde_json::to_vec(&ConversationItem::SessionMeta(SessionMetaItem {
        title: None,
        manual: false,
        creation_source: Some(protocol::SessionCreationSource::Headless),
    }))
    .unwrap();
    let bad_v4 = br#"{"type":"tool_result","tool_call_id":"c1","content":"ok","acp_identity":123}"#;
    write_raw_lines(
        &path,
        &[b"{\"schema_version\":4}", wm, &sys, &meta, bad_v4],
        b"\n",
        true,
    );

    assert!(
        chat::inspect_resume_candidate(&path, true).is_none(),
        "CLI exclusion must skip a valid leading headless marker even if trailing records are corrupt"
    );
    assert!(matches!(
        chat::inspect_resume_candidate(&path, false),
        Some(ResumeEligibility::Unreadable(ChatError::PersistenceFailed(
            _
        )))
    ));
}

#[tokio::test]
async fn damaged_manifest_recovers_only_with_a_proven_local_workspace() {
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().canonicalize().unwrap();
    let workspace = workspace_for(&cwd);
    let layout = SessionStorageLayout { root: cwd.clone() };
    let (id, path) = create_session(&layout, &workspace).unwrap();
    write_transcript(&path, Some(&cwd), Some("local transcript"));
    let manifest = session_manifest_path(&path);
    let catalog = SessionCatalog::new(layout);
    fs::write(&manifest, b"{broken").unwrap();
    let snapshot = catalog.snapshot_workspace(&workspace).unwrap();
    assert_eq!(snapshot.session_ids, [id.clone()]);
    assert_eq!(snapshot.diagnostics.len(), 1);
    assert_eq!(fs::read(&manifest).unwrap(), b"{broken");
    let handle = ChatStateHandle::load(path.clone(), "sys".into())
        .await
        .unwrap();
    handle.shutdown_history().await.unwrap();
    let healed = catalog.snapshot_workspace(&workspace).unwrap();
    assert_eq!(healed.session_ids, [id.clone()]);
    assert!(healed.diagnostics.is_empty());
    let json: serde_json::Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    assert_eq!(json["session_id"], id);
    assert_eq!(json["directory_hash"], cwd_hash(&cwd).unwrap());
    // An incomplete document with an explicit foreign namespace must stay hidden.
    let foreign = br#"{"namespace":"remote-1"}"#;
    fs::write(&manifest, foreign).unwrap();
    assert!(catalog
        .snapshot_workspace(&workspace)
        .unwrap()
        .session_ids
        .is_empty());
    let handle = ChatStateHandle::load(path, "sys".into()).await.unwrap();
    handle.shutdown_history().await.unwrap();
    assert_eq!(fs::read(manifest).unwrap(), foreign);
}

#[tokio::test]
async fn partial_manifest_repair_keeps_lineage_title_and_valid_roots() {
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().canonicalize().unwrap();
    let extra = cwd.join("extra");
    fs::create_dir(&extra).unwrap();
    let workspace =
        WorkspaceIdentity::new("native".into(), cwd.clone(), vec![extra.clone()]).unwrap();
    let layout = SessionStorageLayout { root: cwd.clone() };
    let (id, path) = create_session(&layout, &workspace).unwrap();
    write_transcript(&path, Some(&cwd), None);
    let manifest = session_manifest_path(&path);
    let parent = Uuid::now_v7().to_string();
    chat::set_manifest_parent_session_id(&path, &parent).unwrap();
    let original: serde_json::Value =
        serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    for bad_title in [true, false] {
        let mut damaged = original.clone();
        damaged["title"] = if bad_title {
            serde_json::json!(42)
        } else {
            serde_json::json!("fork title")
        };
        damaged["updated_at"] = serde_json::json!(false);
        damaged["roots"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!("relative"));
        fs::write(&manifest, serde_json::to_vec(&damaged).unwrap()).unwrap();
        let handle = ChatStateHandle::load(path.clone(), "sys".into())
            .await
            .unwrap();
        handle.shutdown_history().await.unwrap();
        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
        assert_eq!(saved["session_id"], id);
        assert_eq!(saved["namespace"], "native");
        assert_eq!(saved["roots"], serde_json::json!([cwd, extra]));
        assert_eq!(
            saved["title"].as_str(),
            (!bad_title).then_some("fork title")
        );
        assert_eq!(
            chat::read_manifest_parent_session_id(&path).as_deref(),
            Some(parent.as_str())
        );
    }
}
