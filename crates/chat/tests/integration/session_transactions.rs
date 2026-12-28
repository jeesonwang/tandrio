//! Transaction tests use actual session files and cross-process writer leases.
use chat::{ChatStateHandle, SessionDescriptor, SessionStorageLayout, SessionTransactions};
use protocol::WorkspaceIdentity;
use std::path::PathBuf;

async fn history(
    root: &std::path::Path,
) -> (SessionStorageLayout, WorkspaceIdentity, String, PathBuf) {
    let cwd = root.join("workspace");
    std::fs::create_dir_all(&cwd).unwrap();
    let workspace = WorkspaceIdentity::new("test".into(), cwd, vec![]).unwrap();
    let layout = SessionStorageLayout { root: root.into() };
    let (id, path) = chat::create_session(&layout, &workspace).unwrap();
    let writer = ChatStateHandle::spawn(path.clone(), "system".into())
        .await
        .unwrap();
    writer
        .push_user_message("durable input".into())
        .await
        .unwrap();
    writer.shutdown_history().await.unwrap();
    drop(writer);
    (layout, workspace, id, path)
}
fn target(workspace: WorkspaceIdentity) -> SessionDescriptor {
    SessionDescriptor {
        session_id: uuid::Uuid::now_v7().to_string(),
        workspace,
        title: Some("fork".into()),
        updated_at: "2026-10-20T00:00:00Z".into(),
    }
}
#[tokio::test]
async fn delete_and_fork_recover_partial_commit() {
    let home = tempfile::tempdir().unwrap();
    let (layout, workspace, id, path) = history(home.path()).await;
    let transactions = SessionTransactions::new(layout);
    let forked = transactions.fork(&id, target(workspace)).await.unwrap();
    assert_ne!(forked.id, id);
    let restored = ChatStateHandle::load(forked.path.clone(), "system".into())
        .await
        .unwrap();
    assert!(restored.items().await.unwrap().iter().any(|item|matches!(item,protocol::ConversationItem::User(user) if user.content=="durable input")));
    drop(restored);
    transactions.delete(&id).await.unwrap();
    assert!(!path.exists());
    assert!(forked.path.exists());
    assert!(transactions.delete("../../outside").await.is_err());
}
#[tokio::test]
async fn delete_does_not_remove_a_live_writer_anchor() {
    let home = tempfile::tempdir().unwrap();
    let (layout, _workspace, id, path) = history(home.path()).await;
    let writer = ChatStateHandle::load(path.clone(), "system".into())
        .await
        .unwrap();
    let transactions = SessionTransactions::new(layout);
    assert!(transactions.delete(&id).await.is_err());
    assert!(path.exists());
    assert!(chat::session_write_lock_path(&path).exists());
    writer.shutdown_history().await.unwrap();
    drop(writer);
    transactions.delete(&id).await.unwrap();
    assert!(
        chat::session_write_lock_path(&path).exists(),
        "never unlink the stable lock anchor"
    );
}

#[tokio::test]
async fn projection_fork_remaps_ids_and_historical_children() {
    let home = tempfile::tempdir().unwrap();
    let (layout, workspace, id, path) = history(home.path()).await;
    let journal = chat::ProjectionJournal::open(&path).unwrap();
    journal.append_public(protocol::DisplayKind::ChildSession,protocol::DisplaySource {owner:protocol::ExecutionOwner{session_id:id.clone(),executor_id:Some("child-original".into()),turn_id:Some("turn-original".into())},history_epoch:0},serde_json::json!({"acpPublic":1,"flavor":1,"displayId":null,"update":{"sessionUpdate":"subagent_update","sessionId":"child-original","state":{"state":"running"},"capabilities":{"cancel":{}}}})).unwrap();
    let forked = SessionTransactions::new(layout)
        .fork(&id, target(workspace))
        .await
        .unwrap();
    assert_ne!(
        forked.child_ids.get("child-original").unwrap(),
        "child-original"
    );
    let records = chat::ProjectionJournal::open(&forked.path)
        .unwrap()
        .snapshot()
        .await
        .unwrap();
    assert_ne!(records[0].id, "acp-public-0");
    assert_eq!(records[0].source.owner.session_id, forked.id);
    assert_ne!(
        records[0].source.owner.executor_id.as_deref(),
        Some("child-original")
    );
    assert_eq!(
        records[0].payload["update"]["state"],
        serde_json::json!({"state":"idle","stopReason":"cancelled"})
    );
    assert!(records[0].payload["update"]["capabilities"]
        .get("cancel")
        .is_none());
}
#[tokio::test]
async fn live_actor_fork_preserves_writer_and_consistent_prefix() {
    let home = tempfile::tempdir().unwrap();
    let (layout, workspace, _id, path) = history(home.path()).await;
    let writer = ChatStateHandle::load(path, "system".into()).await.unwrap();
    let forked = writer
        .fork_session(SessionTransactions::new(layout), target(workspace))
        .await
        .unwrap();
    writer
        .push_user_message("source after fork".into())
        .await
        .unwrap();
    let fork = ChatStateHandle::load(forked.path, "system".into())
        .await
        .unwrap();
    assert!(!fork.items().await.unwrap().iter().any(|item|matches!(item,protocol::ConversationItem::User(user) if user.content=="source after fork")));
}

fn artifact(path: &std::path::Path, suffix: &str) -> PathBuf {
    path.with_file_name(format!(
        "{}{suffix}",
        path.file_name().unwrap().to_string_lossy()
    ))
}
#[tokio::test]
async fn failed_deletion_stays_hidden_and_retries_from_its_intent() {
    let home = tempfile::tempdir().unwrap();
    let (layout, _workspace, id, path) = history(home.path()).await;
    // A malformed sidecar causes a real filesystem cleanup failure after the
    // transcript has been removed, so the intent must remain the retry authority.
    let projection = artifact(&path, ".projection");
    std::fs::create_dir(&projection).unwrap();
    let transactions = SessionTransactions::new(layout.clone());
    assert!(transactions.delete(&id).await.is_err());
    assert!(chat::session_deletion_pending(&path));
    let catalog = chat::SessionCatalog::new(layout);
    let snap = catalog.snapshot(None).unwrap();
    assert!(catalog.page(&snap.snapshot_id, 0).unwrap().items.is_empty());
    assert!(!transactions
        .recover()
        .await
        .unwrap_err()
        .to_string()
        .is_empty());
    std::fs::remove_dir(projection).unwrap();
    transactions.delete(&id).await.unwrap();
    assert!(!chat::session_deletion_pending(&path));
    assert!(!path.exists());
}
#[tokio::test]
async fn recovery_discards_unpublished_copy_but_keeps_committed_branch() {
    for committed in [false, true] {
        let home = tempfile::tempdir().unwrap();
        let (layout, workspace, _id, source) = history(home.path()).await;
        let descriptor = target(workspace);
        let path = source.with_file_name(format!("{}.jsonl", descriptor.session_id));
        let stage = artifact(&path, ".fork-stage");
        std::fs::create_dir(&stage).unwrap();
        std::fs::write(stage.join("unfinished"), b"partial").unwrap();
        std::fs::write(
            artifact(&path, ".fork-intent"),
            serde_json::to_vec(
                &serde_json::json!({"version":1,"kind":"fork","session_id":descriptor.session_id}),
            )
            .unwrap(),
        )
        .unwrap();
        if committed {
            std::fs::copy(&source, &path).unwrap();
        }
        assert_eq!(SessionTransactions::new(layout).recover().await.unwrap(), 1);
        assert_eq!(path.exists(), committed);
        assert!(!stage.exists());
        assert!(!artifact(&path, ".fork-intent").exists());
        assert!(source.exists());
    }
}
#[tokio::test]
async fn fork_missing_attachment_reclaims_unpublished_copy_and_ignores_orphans() {
    let home = tempfile::tempdir().unwrap();
    let (layout, workspace, id, path) = history(home.path()).await;
    let images = artifact(&path, ".images");
    std::fs::create_dir(&images).unwrap();
    std::fs::write(images.join("orphan.png"), b"unreferenced").unwrap();
    let transactions = SessionTransactions::new(layout);
    let clean = transactions
        .fork(&id, target(workspace.clone()))
        .await
        .unwrap();
    assert!(!artifact(&clean.path, ".images").exists());
    let mut item = protocol::ConversationItem::user("missing image");
    if let protocol::ConversationItem::User(user) = &mut item {
        user.images.push(protocol::ImageRef::path(
            images.join("missing.png").to_string_lossy(),
        ));
    }
    let mut transcript = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    use std::io::Write;
    writeln!(transcript, "{}", serde_json::to_string(&item).unwrap()).unwrap();
    drop(transcript);
    let descriptor = target(workspace);
    let target_path = path.with_file_name(format!("{}.jsonl", descriptor.session_id));
    assert!(transactions.fork(&id, descriptor).await.is_err());
    assert!(!target_path.exists());
    assert!(!artifact(&target_path, ".fork-stage").exists());
    assert!(!artifact(&target_path, ".fork-intent").exists());
    assert!(path.exists());
}
#[tokio::test]
async fn deletion_intent_forbids_fork_and_catalog_admission_before_cleanup() {
    let home = tempfile::tempdir().unwrap();
    let (layout, workspace, id, path) = history(home.path()).await;
    let transactions = SessionTransactions::new(layout.clone());
    transactions.prepare_delete(&id).unwrap();
    assert!(ChatStateHandle::load(path.clone(), "system".into())
        .await
        .is_err());
    assert!(transactions.fork(&id, target(workspace)).await.is_err());
    let catalog = chat::SessionCatalog::new(layout);
    let snap = catalog.snapshot(None).unwrap();
    assert!(catalog.page(&snap.snapshot_id, 0).unwrap().items.is_empty());
    transactions.delete(&id).await.unwrap();
}

#[tokio::test]
async fn fork_rewrites_only_known_identity_positions_and_preserves_raw_content() {
    let home = tempfile::tempdir().unwrap();
    let (layout, workspace, id, path) = history(home.path()).await;
    let journal = chat::ProjectionJournal::open(&path).unwrap();
    let source = protocol::DisplaySource {
        owner: protocol::ExecutionOwner {
            session_id: id.clone(),
            executor_id: None,
            turn_id: None,
        },
        history_epoch: 0,
    };
    let content = serde_json::json!([
        {"type":"text","text":"old-message"},
        {"type":"resource_link","uri":"old-message","name":"old-message"},
        {"type":"future_block","messageId":"future-message","childSessionId":"future-child","text":"old-message"}
    ]);
    let metadata = serde_json::json!({"messageId":"future-meta-id","childId":"future-meta-child","text":"old-message"});
    let known = serde_json::json!({"acpPublic":1,"flavor":2,"displayId":"old-message","update":{"sessionUpdate":"agent_message","messageId":"old-message","content":content,"_meta":metadata}});
    let future = serde_json::json!({"acpPublic":1,"flavor":2,"displayId":"future-display","update":{"sessionUpdate":"future_update","messageId":"old-message","childSessionId":"future-child","content":content,"_meta":metadata}});
    let future_envelope = serde_json::json!({"acpPublic":2,"flavor":2,"displayId":"old-message","update":{"sessionUpdate":"agent_message","messageId":"old-message","content":content}});
    for payload in [known.clone(), future.clone(), future_envelope.clone()] {
        journal
            .append_public(protocol::DisplayKind::Assistant, source.clone(), payload)
            .unwrap();
    }
    let forked = SessionTransactions::new(layout)
        .fork(&id, target(workspace))
        .await
        .unwrap();
    let rows = chat::ProjectionJournal::open(&forked.path)
        .unwrap()
        .snapshot()
        .await
        .unwrap();
    assert_eq!(
        rows[0].payload["update"]["content"], content,
        "body/URI/future content must remain byte-equivalent JSON"
    );
    assert_eq!(rows[0].payload["update"]["_meta"], metadata);
    assert_ne!(rows[0].payload["update"]["messageId"], "old-message");
    assert_eq!(
        rows[0].payload["displayId"],
        rows[0].payload["update"]["messageId"]
    );
    assert_eq!(rows[1].payload, future, "future update is opaque");
    assert_eq!(
        rows[2].payload, future_envelope,
        "future private envelope is opaque"
    );
    assert!(!forked.child_ids.contains_key("future-child"));
    assert!(!forked.child_ids.contains_key("future-meta-child"));
    assert!(!forked.display_ids.contains_key("future-message"));
}

#[tokio::test]
async fn prepublish_cleanup_failure_keeps_intent_until_recovery_is_confirmed() {
    let home = tempfile::tempdir().unwrap();
    let (layout, workspace, id, path) = history(home.path()).await;
    let mut item = protocol::ConversationItem::user("missing image");
    if let protocol::ConversationItem::User(user) = &mut item {
        user.images.push(protocol::ImageRef::path(
            artifact(&path, ".images")
                .join("missing.png")
                .to_string_lossy(),
        ));
    }
    use std::io::Write;
    let mut transcript = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    writeln!(transcript, "{}", serde_json::to_string(&item).unwrap()).unwrap();
    drop(transcript);
    let descriptor = target(workspace);
    let target_path = path.with_file_name(format!("{}.jsonl", descriptor.session_id));
    // A real filesystem failure, not a pretend success result: cleanup's
    // projection unlink cannot remove a directory left in the target namespace.
    let obstruction = artifact(&target_path, ".projection");
    std::fs::create_dir(&obstruction).unwrap();
    let transactions = SessionTransactions::new(layout);
    let error = transactions.fork(&id, descriptor).await.err().unwrap();
    assert!(!error.to_string().is_empty());
    assert!(!target_path.exists());
    assert!(
        artifact(&target_path, ".fork-intent").exists(),
        "failed cleanup must remain recoverable"
    );
    assert!(transactions.recover().await.is_err());
    assert!(artifact(&target_path, ".fork-intent").exists());
    std::fs::remove_dir(obstruction).unwrap();
    assert_eq!(transactions.recover().await.unwrap(), 1);
    assert!(!artifact(&target_path, ".fork-intent").exists());
    assert!(path.exists());
}

#[test]
#[ignore = "launched by the parent transaction test with a live foreign writer"]
fn transaction_foreign_lease_process() {
    let Some(path) = std::env::var_os("CHAT_TRANSACTION_FOREIGN_PATH") else {
        return;
    };
    let ready = PathBuf::from(std::env::var_os("CHAT_TRANSACTION_FOREIGN_READY").unwrap());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let writer = ChatStateHandle::load(PathBuf::from(path), "system".into())
            .await
            .unwrap();
        writer
            .push_user_message("foreign committed before lease probe".into())
            .await
            .unwrap();
        std::fs::write(&ready, b"ready").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while !ready.with_extension("release").exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "parent failed to release helper"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        writer
            .push_user_message("foreign committed after lease probe".into())
            .await
            .unwrap();
    });
}

#[tokio::test]
async fn foreign_live_writer_rejects_delete_prepare_and_fork_without_intent_side_effects() {
    let home = tempfile::tempdir().unwrap();
    let (layout, workspace, id, path) = history(home.path()).await;
    let ready = home.path().join("foreign.ready");
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
        .kill_on_drop(true)
        .args([
            "--exact",
            "--ignored",
            "session_transactions::transaction_foreign_lease_process",
            "--test-threads=1",
        ])
        .env("CHAT_TRANSACTION_FOREIGN_PATH", &path)
        .env("CHAT_TRANSACTION_FOREIGN_READY", &ready)
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !ready.exists() {
        assert!(
            child.try_wait().unwrap().is_none(),
            "foreign writer exited early"
        );
        assert!(std::time::Instant::now() < deadline);
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let transactions = SessionTransactions::new(layout.clone());
    let descriptor = target(workspace);
    let target_path = path.with_file_name(format!("{}.jsonl", descriptor.session_id));
    let prepare = transactions.prepare_delete(&id);
    let deletion = transactions.delete(&id).await;
    let fork = transactions.fork(&id, descriptor.clone()).await;
    // Release even when one assertion fails; never leave a helper holding a lease.
    std::fs::write(ready.with_extension("release"), b"release").unwrap();
    assert!(child.wait().await.unwrap().success());
    assert!(
        matches!(prepare, Err(chat::ChatError::WriterActive)),
        "prepare must prove exclusive writer ownership: {prepare:?}"
    );
    assert!(matches!(deletion, Err(chat::ChatError::WriterActive)));
    assert!(matches!(fork, Err(chat::ChatError::WriterActive)));
    assert!(!chat::session_deletion_pending(&path));
    assert!(!artifact(&target_path, ".fork-intent").exists());
    let catalog = chat::SessionCatalog::new(layout);
    let snapshot = catalog.snapshot(None).unwrap();
    assert_eq!(
        catalog.page(&snapshot.snapshot_id, 0).unwrap().items.len(),
        1
    );
    transactions.fork(&id, descriptor).await.unwrap();
}

#[tokio::test]
async fn known_child_links_change_but_user_and_assistant_text_equal_to_child_id_do_not() {
    let home = tempfile::tempdir().unwrap();
    let (layout, workspace, id, path) = history(home.path()).await;
    let journal = chat::ProjectionJournal::open(&path).unwrap();
    let source = protocol::DisplaySource {
        owner: protocol::ExecutionOwner {
            session_id: id.clone(),
            executor_id: None,
            turn_id: Some("turn-equal-body".into()),
        },
        history_epoch: 0,
    };
    let updates = [
        serde_json::json!({"sessionUpdate":"subagent_update","sessionId":"child-equal-body","title":"child-equal-body","state":{"state":"future_state","messageId":"turn-equal-body"}}),
        serde_json::json!({"sessionUpdate":"session_message","messageId":"turn-equal-body","senderSessionId":"child-equal-body","recipientSessionId":id,"content":[{"type":"text","text":"child-equal-body"},{"type":"future_block","senderSessionId":"child-equal-body"}]}),
        serde_json::json!({"sessionUpdate":"user_message","messageId":"user-id","content":[{"type":"text","text":"child-equal-body"}]}),
        serde_json::json!({"sessionUpdate":"agent_message","messageId":"assistant-id","content":[{"type":"text","text":"turn-equal-body"}]}),
    ];
    for update in &updates {
        journal
            .append_public(
                protocol::DisplayKind::Assistant,
                source.clone(),
                serde_json::json!({"acpPublic":1,"flavor":2,"displayId":null,"update":update}),
            )
            .unwrap();
    }
    let branch = SessionTransactions::new(layout)
        .fork(&id, target(workspace))
        .await
        .unwrap();
    let rows = chat::ProjectionJournal::open(&branch.path)
        .unwrap()
        .snapshot()
        .await
        .unwrap();
    assert_eq!(rows[0].payload["update"]["title"], "child-equal-body");
    assert_eq!(rows[0].payload["update"]["state"], updates[0]["state"]);
    assert_ne!(rows[0].payload["update"]["sessionId"], "child-equal-body");
    assert_eq!(
        rows[1].payload["update"]["senderSessionId"],
        rows[0].payload["update"]["sessionId"]
    );
    assert_eq!(rows[1].payload["update"]["recipientSessionId"], branch.id);
    assert!(
        !branch.child_ids.contains_key(&id),
        "the source root is not a child executor"
    );
    assert_eq!(
        rows[1].payload["update"]["messageId"].as_str(),
        rows[1].source.owner.turn_id.as_deref()
    );
    for (row, update) in rows.iter().zip(&updates).skip(1) {
        assert_eq!(row.payload["update"]["content"], update["content"]);
    }
}

#[tokio::test]
async fn delete_intent_rejects_raw_load_and_cleans_identity_sidecar() {
    let home = tempfile::tempdir().unwrap();
    let (layout, _, id, path) = history(home.path()).await;
    let identity = artifact(&path, ".identity");
    std::fs::write(&identity, b"{\"kind\":\"header\",\"version\":1}\n").unwrap();
    let transactions = SessionTransactions::new(layout);
    transactions.prepare_delete(&id).unwrap();
    let loaded = ChatStateHandle::load(path.clone(), "system".into()).await;
    assert!(
        loaded.is_err(),
        "a durable deletion intent must block raw load"
    );
    transactions.delete(&id).await.unwrap();
    assert!(!identity.exists(), "identity is an owned session artifact");
}

#[tokio::test]
async fn fork_keeps_reserve_only_identity_and_root_executor_domain() {
    let home = tempfile::tempdir().unwrap();
    let (layout, workspace, id, path) = history(home.path()).await;
    let source = protocol::DisplaySource {
        owner: protocol::ExecutionOwner {
            session_id: id.clone(),
            executor_id: Some(id.clone()),
            turn_id: Some("turn-only".into()),
        },
        history_epoch: 4,
    };
    let journal = chat::ProjectionJournal::open(&path).unwrap();
    journal
        .reserve_exact("reserve-only", protocol::DisplayKind::Assistant, source)
        .unwrap();
    let fork = SessionTransactions::new(layout)
        .fork(&id, target(workspace))
        .await
        .unwrap();
    assert!(
        fork.display_ids.contains_key("reserve-only"),
        "reserve-only identity must survive fork"
    );
    assert!(
        !fork.child_ids.contains_key(&id),
        "root executor is not a child"
    );
}

#[tokio::test]
async fn writer_owned_delete_rejects_clones_until_confirmed_shutdown() {
    let home = tempfile::tempdir().unwrap();
    let (layout, workspace, id, path) = history(home.path()).await;
    let writer = ChatStateHandle::load(path.clone(), "system".into())
        .await
        .unwrap();
    writer.prepare_delete().await.unwrap();
    assert!(chat::session_deletion_pending(&path));
    assert!(writer
        .push_user_message("must not land".into())
        .await
        .is_err());
    assert!(writer
        .fork_session(SessionTransactions::new(layout.clone()), target(workspace))
        .await
        .is_err());
    assert!(matches!(
        chat::SessionWriteLease::acquire(&path),
        Err(chat::ChatError::WriterActive)
    ));
    writer.shutdown_history().await.unwrap();
    SessionTransactions::new(layout).delete(&id).await.unwrap();
    assert!(!path.exists());
}

#[tokio::test]
async fn fork_preserves_unknown_projection_rows_and_rekeys_legacy_image_identity() {
    let home = tempfile::tempdir().unwrap();
    let (layout, workspace, id, path) = history(home.path()).await;
    let writer = ChatStateHandle::load(path.clone(), "system".into())
        .await
        .unwrap();
    // Use the actual image-store naming convention exposed by the public helper.
    let image_dir = chat::image_dir_for(&path);
    std::fs::create_dir_all(&image_dir).unwrap();
    let image = image_dir.join("kept.png");
    std::fs::write(&image, b"owned bytes").unwrap();
    let mut item = protocol::ConversationItem::user("image");
    if let protocol::ConversationItem::User(user) = &mut item {
        user.images.push(protocol::ImageRef::Path {
            path: image.to_string_lossy().into_owned(),
        });
    }
    writer.push_item(item.clone()).await.unwrap();
    let index = writer.items().await.unwrap().len() - 1;
    let item = writer.items().await.unwrap()[index].clone();
    writer.shutdown_history().await.unwrap();
    let source = protocol::DisplaySource {
        owner: protocol::ExecutionOwner {
            session_id: id.clone(),
            executor_id: None,
            turn_id: None,
        },
        history_epoch: 0,
    };
    let journal = chat::ProjectionJournal::open(&path).unwrap();
    let old = journal
        .legacy_id(
            &format!("{index}:user:{}", serde_json::to_string(&item).unwrap()),
            protocol::DisplayKind::User,
            source,
        )
        .unwrap();
    let unknown = serde_json::json!({"type":"future_projection","payload":{"displayId":"opaque"}});
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(chat::projection_path(&path))
        .unwrap();
    writeln!(file, "{unknown}").unwrap();
    drop(file);
    let fork = SessionTransactions::new(layout)
        .fork(&id, target(workspace))
        .await
        .expect("unknown projection data is preserved");
    let raw = std::fs::read_to_string(chat::projection_path(&fork.path)).unwrap();
    assert!(raw
        .lines()
        .any(|line| serde_json::from_str::<serde_json::Value>(line).is_ok_and(|v| v == unknown)));
    let loaded = ChatStateHandle::load(fork.path.clone(), "system".into())
        .await
        .unwrap();
    let item = loaded.items().await.unwrap()[index].clone();
    let source = protocol::DisplaySource {
        owner: protocol::ExecutionOwner {
            session_id: fork.id.clone(),
            executor_id: None,
            turn_id: None,
        },
        history_epoch: 0,
    };
    // Lookup must reuse the independently remapped row, not mint a second ID.
    let target_journal = chat::ProjectionJournal::open(&fork.path).unwrap();
    let new = target_journal
        .legacy_id(
            &format!("{index}:user:{}", serde_json::to_string(&item).unwrap()),
            protocol::DisplayKind::User,
            source,
        )
        .unwrap();
    assert_eq!(Some(&new), fork.display_ids.get(&old));
}

#[tokio::test]
async fn fork_remaps_only_the_versioned_terminal_envelope() {
    use serde_json::{json, Value};

    let home = tempfile::tempdir().unwrap();
    let (layout, workspace, id, path) = history(home.path()).await;
    let journal = chat::ProjectionJournal::open(&path).unwrap();
    let projection = chat::projection_path(&path);
    let source = protocol::DisplaySource {
        owner: protocol::ExecutionOwner {
            session_id: id.clone(),
            executor_id: None,
            turn_id: None,
        },
        history_epoch: 0,
    };
    let kind = protocol::DisplayKind::Tool;
    let packed = json!({
        "acpPublic": 2, "flavor": 2,
        "update": {"sessionUpdate":"terminal_update", "terminalId":"shared-terminal",
            "output":{"data":{"codec":chat::PACKED_TERMINAL_CODEC,
                "size":96, "data":"eJxLTKQtAADk6iRh"}}}
    });
    let legacy = json!({
        "type":"record", "id":"legacy-opaque", "kind":kind, "source":source, "payload":packed,
    });
    // Legacy header fields are opaque, including numbers outside Value's range.
    let old_header = r#"{ "schema_version": 1, "acp_packed_legacy_rows":{"opaque":1e400} }"#;
    let old_rows = format!("{legacy}\n\n");
    std::fs::write(&projection, format!("{old_header}\n{old_rows}")).unwrap();
    let cap = std::fs::metadata(&projection).unwrap().len();
    let before = journal.snapshot_bounded_with_packing(cap).await.unwrap();
    assert_eq!(before.len(), 1);
    assert!(!before[0].1 && before[0].0.payload == packed);
    let budget = protocol::ContentBudget::new(32, 2 * 1024 * 1024);
    let prepared = journal
        .prepare_packed_terminal_append("packed-new", kind, &source, &packed, &budget, None)
        .unwrap();
    journal
        .append_packed_terminal_once_prepared("packed-new", kind, &source, &packed, &prepared)
        .unwrap();
    drop(prepared);

    let fork = SessionTransactions::new(layout)
        .with_budget(budget.clone())
        .fork(&id, target(workspace))
        .await
        .unwrap();
    let fork_projection = chat::projection_path(&fork.path);
    let bytes = std::fs::read_to_string(&fork_projection).unwrap();
    let header = bytes.lines().next().unwrap();
    assert!(header.contains(old_header));
    let copied = chat::ProjectionJournal::open(&fork.path)
        .unwrap()
        .snapshot_bounded_with_packing(bytes.len() as u64)
        .await
        .unwrap();
    assert_eq!(copied.len(), 2);
    assert!(!copied[0].1);
    assert_eq!(copied[0].0.payload, packed);
    assert!(copied[1].1);
    assert_ne!(
        copied[1].0.payload["update"]["terminalId"],
        "shared-terminal"
    );
    assert_eq!(
        copied[1].0.payload["update"]["output"]["data"],
        packed["update"]["output"]["data"]
    );
    assert_eq!(
        copied[1].0.payload["update"]["terminalId"],
        Value::String(fork.display_ids["shared-terminal"].clone())
    );
    journal
        .append_public(
            kind,
            source,
            json!({"acpChildAssociation":1,"parentPath":path,"agentId":"fixture-child","wireId":"fixture-wire"}),
        )
        .unwrap();
    let (identity, hold) =
        chat::ProjectionJournal::association_identity(&path, &path, "fixture-child", &budget)
            .unwrap();
    assert_eq!(identity.as_deref(), Some("fixture-wire"));
    drop(hold);
    drop(fork);
    assert_eq!(budget.snapshot().bytes, 0);
}

#[tokio::test]
async fn delete_cannot_unlink_an_independent_child_writer_anchor() {
    let home = tempfile::tempdir().unwrap();
    let (layout, _, id, path) = history(home.path()).await;
    let children = path.parent().unwrap().join("subagents").join(&id);
    std::fs::create_dir_all(&children).unwrap();
    let (_, child) = chat::create_session_file(&children).unwrap();
    let writer = ChatStateHandle::spawn(child.clone(), "system".into())
        .await
        .unwrap();
    let tx = SessionTransactions::new(layout);
    assert!(
        matches!(tx.delete(&id).await, Err(chat::ChatError::WriterActive)),
        "a root lease cannot prove a foreign child writer stopped"
    );
    assert!(!chat::session_deletion_pending(&path));
    assert!(child.exists());
    writer.shutdown_history().await.unwrap();
    tx.delete(&id).await.unwrap();
    assert!(!child.exists());
    assert!(chat::session_write_lock_path(&child).exists());
}

#[tokio::test]
async fn fork_reserves_shared_connection_budget_before_allocating_or_publishing() {
    let home = tempfile::tempdir().unwrap();
    let (layout, workspace, id, path) = history(home.path()).await;
    let budget = protocol::ContentBudget::new(100, 64);
    let transactions = SessionTransactions::new(layout.clone()).with_budget(budget.clone());
    let target = target(workspace);
    let target_path = layout
        .session_dir(&target.workspace)
        .unwrap()
        .join(format!("{}.jsonl", target.session_id));
    assert!(
        transactions.fork(&id, target).await.is_err(),
        "fork must share the connection cap"
    );
    assert!(!target_path.exists());
    assert!(!target_path
        .with_file_name(format!(
            "{}.fork-intent",
            target_path.file_name().unwrap().to_str().unwrap()
        ))
        .exists());
    assert!(path.exists());
    assert_eq!(budget.snapshot().bytes, 0);
}

#[tokio::test]
async fn fork_preserves_unknown_fields_inside_known_private_rows() {
    let home = tempfile::tempdir().unwrap();
    let (layout, workspace, id, path) = history(home.path()).await;
    let raw = serde_json::json!({"type":"reserve","id":"kept","kind":"tool","source":{"owner":{"session_id":id,"executor_id":null,"turn_id":"turn","futureOwner":{"id":"literal"}},"history_epoch":4,"futureSource":true},"futureRow":{"sessionId":"literal"}});
    std::fs::write(
        chat::projection_path(&path),
        format!("{{\"schema_version\":1,\"futureHeader\":true}}\n{raw}\n"),
    )
    .unwrap();
    let fork = SessionTransactions::new(layout)
        .fork(&id, target(workspace))
        .await
        .unwrap();
    let bytes = std::fs::read_to_string(chat::projection_path(&fork.path)).unwrap();
    let rows = bytes
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(rows[0]["futureHeader"], true);
    assert_eq!(rows[1]["futureRow"], raw["futureRow"]);
    assert_eq!(rows[1]["source"]["futureSource"], true);
    assert_eq!(
        rows[1]["source"]["owner"]["futureOwner"],
        raw["source"]["owner"]["futureOwner"]
    );
    assert_eq!(rows[1]["source"]["owner"]["session_id"], fork.id);
}

#[tokio::test]
async fn fork_copies_full_rewind_archive_and_keeps_native_ordinal_bindings() {
    let home = tempfile::tempdir().unwrap();
    let (layout, workspace, id, path) = history(home.path()).await;
    let writer = ChatStateHandle::load(path.clone(), "system".into())
        .await
        .unwrap();
    for (index, text) in [(2, "older"), (3, "latest")] {
        writer
            .push_item(protocol::ConversationItem::indexed_user(text, index))
            .await
            .unwrap();
        writer
            .push_assistant(protocol::AssistantItem {
                content: format!("answer {text}"),
                tool_calls: vec![],
                created_at: None,
                display: None,
                phase: None,
                responses_tool_ids_paired: None,
            })
            .await
            .unwrap();
    }
    let full = writer.items().await.unwrap();
    writer.capture_rewind_history(&full).await.unwrap();
    writer
        .replace_items(chat::assemble_compacted_history(&full, "summary").unwrap())
        .await
        .unwrap();
    let before = writer.rewind_history().await.unwrap();
    writer.shutdown_history().await.unwrap();
    let branch = SessionTransactions::new(layout)
        .fork(&id, target(workspace))
        .await
        .unwrap();
    let restored = ChatStateHandle::load(branch.path, "system".into())
        .await
        .unwrap();
    assert_eq!(
        restored.rewind_history().await.unwrap(),
        before,
        "fork must retain replay history removed from current model context"
    );
}

#[tokio::test]
async fn v1_chunk_ids_follow_the_display_through_two_forks_without_rewriting_content() {
    let home = tempfile::tempdir().unwrap();
    let (layout, workspace, id, path) = history(home.path()).await;
    let journal = chat::ProjectionJournal::open(&path).unwrap();
    let source = protocol::DisplaySource {
        owner: protocol::ExecutionOwner {
            session_id: id.clone(),
            executor_id: Some(id.clone()),
            turn_id: Some("user-turn".into()),
        },
        history_epoch: 0,
    };
    let content = serde_json::json!({"type":"text","text":"same","messageId":"same"});
    let metadata = serde_json::json!({"messageId":"same","displayId":"same"});
    for (kind, update) in [
        (protocol::DisplayKind::User, "user_message_chunk"),
        (protocol::DisplayKind::Assistant, "agent_message_chunk"),
        (protocol::DisplayKind::Assistant, "agent_message_chunk"),
        (protocol::DisplayKind::Thought, "agent_thought_chunk"),
    ] {
        journal.append_public(kind,source.clone(),serde_json::json!({
            "acpPublic":1,"flavor":1,"displayId":"same",
            "update":{"sessionUpdate":update,"messageId":"same","content":content,"_meta":metadata}
        })).unwrap();
    }
    let transactions = SessionTransactions::new(layout);
    let mut parent = id;
    let mut seen = std::collections::BTreeSet::from(["same".to_string()]);
    for _ in 0..2 {
        let fork = transactions
            .fork(&parent, target(workspace.clone()))
            .await
            .unwrap();
        let rows = chat::ProjectionJournal::open(&fork.path)
            .unwrap()
            .snapshot()
            .await
            .unwrap();
        assert_eq!(rows.len(), 4);
        for row in &rows {
            let message = &row.payload["update"];
            assert_eq!(row.source.owner.session_id, fork.id);
            assert_eq!(message["messageId"], row.payload["displayId"]);
            assert_eq!(message["content"], content);
            assert_eq!(message["_meta"], metadata);
        }
        assert_eq!(rows[1].payload["displayId"], rows[2].payload["displayId"]);
        for idx in [0, 1, 3] {
            assert!(seen.insert(rows[idx].payload["displayId"].as_str().unwrap().to_owned()));
        }
        parent = fork.id;
    }
}

#[tokio::test]
async fn old_v1_fork_chunk_reconciles_on_replay_and_refork_without_touching_source() {
    let home = tempfile::tempdir().unwrap();
    let (layout, workspace, id, path) = history(home.path()).await;
    let journal = chat::ProjectionJournal::open(&path).unwrap();
    let fork_id = || format!("fork-{}", uuid::Uuid::now_v7());
    let display = fork_id();
    let chunk = serde_json::json!({
        "type":"record","id":fork_id(),"kind":"assistant",
        "source":{"owner":{"session_id":id,"executor_id":id,"turn_id":"turn"},"history_epoch":0},
        "payload":{"acpPublic":1,"flavor":1,"displayId":display,
            "update":{"sessionUpdate":"agent_message_chunk","messageId":"parent",
                "content":{"type":"text","text":"parent"},"_meta":{"messageId":"parent"}}}
    });
    let mut ordinary = chunk.clone();
    ordinary["id"] = "ordinary".into();
    let mut unknown = chunk.clone();
    unknown["id"] = fork_id().into();
    unknown["payload"]["update"]["sessionUpdate"] = "future_message".into();
    let bytes = format!("{{\"schema_version\":1}}\n{chunk}\n{ordinary}\n{unknown}\n");
    let projection = chat::projection_path(&path);
    std::fs::write(&projection, &bytes).unwrap();
    let replay = journal
        .snapshot_bounded_with_packing(bytes.len() as u64)
        .await
        .unwrap();
    assert_eq!(replay[0].0.payload["update"]["messageId"], display);
    assert_eq!(replay[0].0.payload["update"]["content"]["text"], "parent");
    assert_eq!(
        replay[0].0.payload["update"]["_meta"]["messageId"],
        "parent"
    );
    assert_eq!(replay[1].0.payload, ordinary["payload"]);
    assert_eq!(replay[2].0.payload, unknown["payload"]);
    let fork = SessionTransactions::new(layout)
        .fork(&id, target(workspace))
        .await
        .unwrap();
    let copied = chat::ProjectionJournal::open(&fork.path)
        .unwrap()
        .snapshot()
        .await
        .unwrap();
    assert_ne!(copied[0].payload["displayId"], display);
    assert_eq!(
        copied[0].payload["displayId"],
        copied[0].payload["update"]["messageId"]
    );
    assert_eq!(copied[2].payload, unknown["payload"]);
    assert_eq!(std::fs::read_to_string(projection).unwrap(), bytes);
}

#[tokio::test]
async fn fork_separates_same_literal_display_ids_by_kind_and_keeps_identity_provider_pairing() {
    let home = tempfile::tempdir().unwrap();
    let (layout, workspace, id, path) = history(home.path()).await;
    let source = serde_json::json!({"owner":{"session_id":id,"executor_id":id,"turn_id":"turn"},"history_epoch":0});
    let tool = serde_json::json!({"type":"record","id":"same","kind":"tool","source":source,"payload":{"acpPublic":1,"flavor":2,"displayId":"same","update":{"sessionUpdate":"tool_call_update","toolCallId":"same","title":"same"}}});
    let assistant = serde_json::json!({"type":"record","id":"same","kind":"assistant","source":source,"payload":{"acpPublic":1,"flavor":2,"displayId":"same","update":{"sessionUpdate":"agent_message_chunk","messageId":"same","content":{"type":"text","text":"same"}}}});
    std::fs::write(
        chat::projection_path(&path),
        format!("{{\"schema_version\":1}}\n{tool}\n{assistant}\n"),
    )
    .unwrap();
    std::fs::write(path.with_file_name(format!("{}.identity",path.file_name().unwrap().to_str().unwrap())),"{\"kind\":\"tool\",\"turn_id\":\"turn\",\"display_id\":\"same\",\"provider_call_id\":\"same\",\"ordinal\":0}\n{\"kind\":\"assistant\",\"turn_id\":\"turn\",\"display_id\":\"same\",\"ordinal\":0}\n").unwrap();
    let fork = SessionTransactions::new(layout)
        .fork(&id, target(workspace))
        .await
        .unwrap();
    let rows = chat::ProjectionJournal::open(&fork.path)
        .unwrap()
        .snapshot()
        .await
        .unwrap();
    assert_ne!(
        rows[0].id, rows[1].id,
        "tool and assistant are separate identity domains"
    );
    let bytes = std::fs::read_to_string(fork.path.with_file_name(format!(
        "{}.identity",
        fork.path.file_name().unwrap().to_str().unwrap()
    )))
    .unwrap();
    let identity = bytes
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(identity[0]["display_id"], rows[0].id);
    assert_eq!(identity[1]["display_id"], rows[1].id);
    assert_eq!(identity[0]["provider_call_id"], "same");
    assert_eq!(rows[0].payload["update"]["title"], "same");
    assert_eq!(rows[1].payload["update"]["content"]["text"], "same");
}

#[tokio::test]
async fn raw_fork_requires_complete_child_proof_before_creating_target_artifacts() {
    let home = tempfile::tempdir().unwrap();
    let (layout, workspace, id, path) = history(home.path()).await;
    let child_dir = path.parent().unwrap().join("subagents").join(&id);
    std::fs::create_dir_all(&child_dir).unwrap();
    let (_, child) = chat::create_session_file(&child_dir).unwrap();
    let writer = ChatStateHandle::spawn(child.clone(), "sys".into())
        .await
        .unwrap();
    writer
        .push_user_message("unregistered native child".into())
        .await
        .unwrap();
    writer.shutdown_history().await.unwrap();
    let before = std::fs::read(&child).unwrap();
    let transactions = SessionTransactions::new(layout);
    let descriptor = target(workspace.clone());
    let destination = path.with_file_name(format!("{}.jsonl", descriptor.session_id));
    let error = transactions.fork(&id, descriptor).await.err().unwrap();
    assert!(
        error
            .to_string()
            .contains("complete child tree snapshot required"),
        "{error}"
    );
    assert!(!destination.exists());
    assert!(
        !chat::session_write_lock_path(&destination).exists(),
        "reject before target ownership or intent"
    );
    let root = ChatStateHandle::load(path.clone(), "sys".into())
        .await
        .unwrap();
    let error = root
        .fork_session(transactions.clone(), target(workspace))
        .await
        .err()
        .unwrap();
    assert!(
        error
            .to_string()
            .contains("complete child tree snapshot required"),
        "{error}"
    );
    assert_eq!(std::fs::read(&child).unwrap(), before);
    root.shutdown_history().await.unwrap();
}

#[tokio::test]
async fn raw_fork_rejects_orphan_descendant_directory_without_direct_child_history() {
    let home = tempfile::tempdir().unwrap();
    let (layout, workspace, id, path) = history(home.path()).await;
    let orphan_parent = uuid::Uuid::now_v7().to_string();
    let grandchildren = path
        .parent()
        .unwrap()
        .join("subagents")
        .join(&id)
        .join("subagents")
        .join(orphan_parent);
    std::fs::create_dir_all(&grandchildren).unwrap();
    let (_, orphan) = chat::create_session_file(&grandchildren).unwrap();
    let writer = ChatStateHandle::spawn(orphan.clone(), "sys".into())
        .await
        .unwrap();
    writer
        .push_user_message("must not silently lose orphan history".into())
        .await
        .unwrap();
    writer.shutdown_history().await.unwrap();
    let result = SessionTransactions::new(layout)
        .fork(&id, target(workspace))
        .await;
    assert!(
        result.is_err(),
        "orphan grandchildren require complete direct-parent authority"
    );
    assert!(orphan.exists());
}

#[tokio::test]
async fn fork_does_not_turn_an_uncommitted_native_binding_into_verified_history() {
    let home = tempfile::tempdir().unwrap();
    let (layout, workspace, id, path) = history(home.path()).await;
    let writer = ChatStateHandle::load(path.clone(), "sys".into())
        .await
        .unwrap();
    writer
        .push_assistant(protocol::AssistantItem {
            content: "actual committed answer".into(),
            tool_calls: vec![],
            created_at: None,
            display: None,
            phase: None,
            responses_tool_ids_paired: None,
        })
        .await
        .unwrap();
    writer.shutdown_history().await.unwrap();
    let source = protocol::DisplaySource {
        owner: protocol::ExecutionOwner {
            session_id: id.clone(),
            executor_id: Some(id.clone()),
            turn_id: Some("uncommitted-turn".into()),
        },
        history_epoch: 0,
    };
    chat::ProjectionJournal::open(&path).unwrap().append_public(protocol::DisplayKind::Assistant,source,serde_json::json!({"nativeProjection":{"kind":"assistant","ordinal":0,"displayId":"uncommitted-display","digest":"invalid-source-digest"}})).unwrap();
    let fork = SessionTransactions::new(layout)
        .fork(&id, target(workspace))
        .await
        .unwrap();
    let rows = chat::ProjectionJournal::open(&fork.path)
        .unwrap()
        .snapshot()
        .await
        .unwrap();
    assert_eq!(
        rows[0].payload["nativeProjection"]["digest"], "invalid-source-digest",
        "fork cannot manufacture evidence of a native commit"
    );
}

#[tokio::test]
async fn fork_plan_entity_remains_stable_across_turns() {
    let home = tempfile::tempdir().unwrap();
    let (layout, workspace, id, path) = history(home.path()).await;
    let journal = chat::ProjectionJournal::open(&path).unwrap();
    let source = |session: &str, turn: Option<&str>, root_executor: bool| protocol::DisplaySource {
        owner: protocol::ExecutionOwner {
            session_id: session.into(),
            executor_id: root_executor.then(|| session.into()),
            turn_id: turn.map(str::to_string),
        },
        history_epoch: 0,
    };
    // Actual producer lookup has None; public rows have Some(root).
    let plan = journal
        .legacy_id(
            "active-plan",
            protocol::DisplayKind::Plan,
            source(&id, None, false),
        )
        .unwrap();
    let other = journal
        .legacy_id(
            "other-plan",
            protocol::DisplayKind::Plan,
            source(&id, None, false),
        )
        .unwrap();
    for turn in ["turn-a", "turn-b"] {
        for plan in [&plan, &other] {
            journal.append_public(protocol::DisplayKind::Plan, source(&id, Some(turn), true), serde_json::json!({"acpPublic":1,"flavor":2,"update":{"sessionUpdate":"plan_update","plan":{"type":"items","planId":plan,"items":[]}}})).unwrap();
        }
    }
    let tx = SessionTransactions::new(layout);
    let mut branch_ids = Vec::new();
    for _ in 0..2 {
        let branch = tx.fork(&id, target(workspace.clone())).await.unwrap();
        let journal = chat::ProjectionJournal::open(&branch.path).unwrap();
        let rows = journal.snapshot().await.unwrap();
        let ids: Vec<_> = rows
            .iter()
            .filter_map(|row| row.payload["update"]["plan"]["planId"].as_str())
            .collect();
        assert_eq!(ids.len(), 4);
        assert_eq!(ids[0], ids[2]);
        assert_eq!(ids[1], ids[3]);
        assert_ne!(ids[0], ids[1]);
        let continued = journal
            .legacy_id(
                "active-plan",
                protocol::DisplayKind::Plan,
                source(&branch.id, None, false),
            )
            .unwrap();
        assert_eq!(continued, ids[0]);
        assert_ne!(continued, plan);
        journal
            .append_public(
                protocol::DisplayKind::Plan,
                source(&branch.id, Some("continued-turn"), true),
                serde_json::json!({"update":{"plan":{"planId":continued}}}),
            )
            .unwrap();
        let first = journal.snapshot().await.unwrap();
        let second = journal.snapshot().await.unwrap();
        assert_eq!(
            serde_json::to_value(first).unwrap(),
            serde_json::to_value(second).unwrap()
        );
        branch_ids.push(continued);
    }
    assert_ne!(branch_ids[0], branch_ids[1]);
    assert_eq!(
        journal
            .legacy_id(
                "active-plan",
                protocol::DisplayKind::Plan,
                source(&id, None, false)
            )
            .unwrap(),
        plan
    );
}

#[tokio::test]
async fn delete_guard_fences_descendants_before_and_after_writer_join() {
    let home = tempfile::tempdir().unwrap();
    let (layout, _, id, root) = history(home.path()).await;
    let root_writer = ChatStateHandle::load(root.clone(), "sys".into())
        .await
        .unwrap();
    let child_dir = root.parent().unwrap().join("subagents").join(&id);
    std::fs::create_dir_all(&child_dir).unwrap();
    let (child_id, child) = chat::create_session_file(&child_dir).unwrap();
    let grand_dir = child_dir.join("subagents").join(&child_id);
    std::fs::create_dir_all(&grand_dir).unwrap();
    let (_, grand) = chat::create_session_file(&grand_dir).unwrap();
    let child_writer = ChatStateHandle::spawn(child.clone(), "sys".into())
        .await
        .unwrap();
    let grand_writer = ChatStateHandle::spawn(grand.clone(), "sys".into())
        .await
        .unwrap();
    let mut guard = root_writer.prepare_delete().await.unwrap();
    child_writer.shutdown_history().await.unwrap();
    grand_writer.shutdown_history().await.unwrap();
    // Descendant locks are deliberately not collected yet: the root intent
    // must close this admission window while resident children join.
    for path in [&child, &grand] {
        let lease = chat::SessionWriteLease::acquire(path).unwrap();
        drop(lease);
        assert!(
            ChatStateHandle::load(path.clone(), "sys".into())
                .await
                .is_err(),
            "raw child load escaped root delete fence"
        );
        assert!(
            ChatStateHandle::spawn(path.clone(), "sys".into())
                .await
                .is_err(),
            "raw child spawn escaped root delete fence"
        );
    }
    #[cfg(unix)]
    {
        let alias = home.path().join("child-alias");
        std::os::unix::fs::symlink(&grand_dir, &alias).unwrap();
        assert!(
            ChatStateHandle::load(alias.join(grand.file_name().unwrap()), "sys".into())
                .await
                .is_err()
        );
    }
    root_writer.shutdown_history().await.unwrap();
    guard.lock_descendants().unwrap();
    for path in [&root, &child, &grand] {
        assert!(matches!(
            chat::SessionWriteLease::acquire(path),
            Err(chat::ChatError::WriterActive)
        ));
    }
    assert_eq!(SessionTransactions::new(layout).recover().await.unwrap(), 0);
    guard.finish().await.unwrap();
    for path in [&root, &child, &grand] {
        assert!(!path.exists());
    }
}

#[tokio::test]
async fn plan_entity_normalization_preserves_source_executor_epoch_and_kind_domains() {
    let home = tempfile::tempdir().unwrap();
    let (layout, workspace, id, path) = history(home.path()).await;
    let journal = chat::ProjectionJournal::open(&path).unwrap();
    let domains = [
        (id.clone(), None, 0, protocol::DisplayKind::Plan),
        (id.clone(), Some(id.clone()), 0, protocol::DisplayKind::Plan),
        (
            id.clone(),
            Some("child-executor".into()),
            0,
            protocol::DisplayKind::Plan,
        ),
        (
            "another-source".into(),
            None,
            0,
            protocol::DisplayKind::Plan,
        ),
        (id.clone(), None, 1, protocol::DisplayKind::Plan),
        (id.clone(), None, 0, protocol::DisplayKind::Tool),
    ];
    for (index, (session_id, executor_id, history_epoch, kind)) in domains.into_iter().enumerate() {
        journal.append_public(kind, protocol::DisplaySource {
            owner: protocol::ExecutionOwner { session_id, executor_id, turn_id: Some(format!("turn-{index}")) }, history_epoch,
        }, serde_json::json!({"acpPublic":1,"flavor":2,"displayId":"same-literal","update":{"sessionUpdate":"plan_update","plan":{"type":"items","planId":"same-literal","items":[]}}})).unwrap();
    }
    let branch = SessionTransactions::new(layout)
        .fork(&id, target(workspace))
        .await
        .unwrap();
    let rows = chat::ProjectionJournal::open(&branch.path)
        .unwrap()
        .snapshot()
        .await
        .unwrap();
    let ids: Vec<_> = rows
        .iter()
        .map(|r| r.payload["displayId"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids[0], ids[1],
        "None and Some(root) name one root plan owner"
    );
    let distinct: std::collections::BTreeSet<_> = ids[1..].iter().collect();
    assert_eq!(
        distinct.len(),
        5,
        "child/source/epoch/kind must not share the root entity mapping"
    );
}

#[tokio::test]
async fn native_identity_fork_maps_exact_native_occurrences_and_preserves_unknown_journals() {
    use std::io::Write;
    let home = tempfile::tempdir().unwrap();
    let (layout, workspace, id, path) = history(home.path()).await;
    let unknown_native = b"{\"type\":\"future_native_identity\",\"opaque\":\" keep raw order \"}\n";
    std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(unknown_native)
        .unwrap();
    let unknown_identity = b"{\"kind\":\"future_identity\", \"opaque\": [ 3, 1 ]}\n";
    std::fs::write(artifact(&path, ".identity"), unknown_identity).unwrap();
    let writer = ChatStateHandle::load(path.clone(), "sys".into())
        .await
        .unwrap();
    let budget = protocol::ContentBudget::new(256, 1024 * 1024);
    let source = protocol::DisplaySource {
        owner: protocol::ExecutionOwner {
            session_id: id.clone(),
            executor_id: Some(id.clone()),
            turn_id: None,
        },
        history_epoch: 0,
    };
    let mut originals = Vec::new();
    for n in 0..2 {
        let display = protocol::NativeAssistantDisplay {
            fallback: None,
            stream: None,
            id: format!("native-original-{n}"),
            source: source.clone(),
        };
        let mut request = writer
            .prepare_native_assistant_display("equal independent body", &display, &budget)
            .unwrap();
        originals.push((display, request.resume().await.unwrap()));
    }
    assert_ne!(originals[0].1.item_index, originals[1].1.item_index);
    let fork = writer
        .fork_session(SessionTransactions::new(layout), target(workspace))
        .await
        .unwrap();
    let fork_writer = ChatStateHandle::load(fork.path.clone(), "sys".into())
        .await
        .unwrap();
    let rows = fork_writer.items().await.unwrap();
    let displays: Vec<_> = rows
        .iter()
        .filter_map(|item| match item {
            protocol::ConversationItem::Assistant(a) => a.display.as_ref(),
            _ => None,
        })
        .collect();
    assert_eq!(displays.len(), 2);
    assert_ne!(displays[0].id, displays[1].id);
    for (display, (original, _)) in displays.iter().zip(&originals) {
        let key = chat::ForkIdentityKey {
            history_path: path.clone(),
            session: id.clone(),
            executor: Some(id.clone()),
            epoch: 0,
            turn: None,
            kind: chat::ForkIdentityKind::Display,
            display_kind: Some("assistant".into()),
            id: original.id.clone(),
        };
        assert_eq!(&display.id, fork.identity_map.get(&key).unwrap());
        assert_ne!(display.id, original.id);
        assert_eq!(display.source.owner.session_id, fork.id);
        assert_eq!(
            display.source.owner.executor_id.as_deref(),
            Some(fork.id.as_str())
        );
    }
    assert!(std::fs::read(&path)
        .unwrap()
        .windows(unknown_native.len())
        .any(|row| row == unknown_native));
    assert!(std::fs::read(&fork.path)
        .unwrap()
        .windows(unknown_native.len())
        .any(|row| row == unknown_native));
    assert_eq!(
        std::fs::read(artifact(&fork.path, ".identity")).unwrap(),
        unknown_identity
    );
    fork_writer.shutdown_history().await.unwrap();
    writer.shutdown_history().await.unwrap();
}
