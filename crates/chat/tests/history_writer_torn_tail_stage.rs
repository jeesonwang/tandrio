//! Ordinary append, stage ownership and committed rewrite recovery.
#![cfg(unix)]

use chat::ChatStateHandle;
use protocol::ConversationItem;
use std::{
    fs::OpenOptions,
    io::Write,
    path::{Path, PathBuf},
};

async fn fixture(tail: &[u8]) -> (tempfile::TempDir, PathBuf, ChatStateHandle) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("test.jsonl");
    let mut bytes = b"{\"schema_version\":2}\n".to_vec();
    serde_json::to_writer(&mut bytes, &ConversationItem::system("system")).unwrap();
    bytes.push(b'\n');
    bytes.extend_from_slice(tail);
    std::fs::write(&path, bytes).unwrap();
    let writer = ChatStateHandle::load(path.clone(), "system".into())
        .await
        .unwrap();
    (directory, path, writer)
}
async fn users(path: &Path) -> Vec<String> {
    let reader = ChatStateHandle::load(path.into(), "system".into())
        .await
        .unwrap();
    let rows = reader.items().await.unwrap();
    reader.shutdown_history().await.unwrap();
    rows.iter()
        .filter_map(|r| match r {
            ConversationItem::User(u) => Some(u.content.clone()),
            _ => None,
        })
        .collect()
}
#[tokio::test]
async fn accepted_append_replays() {
    for tail in [b"{".as_slice(), &[255]] {
        let (_dir, path, writer) = fixture(tail).await;
        writer.push_user_message("accepted".into()).await.unwrap();
        writer.shutdown_history().await.unwrap();
        assert_eq!(users(&path).await, ["accepted"]);
    }
}
#[tokio::test]
async fn sealed_bad_row_survives_rewrite_in_live_actor() {
    let raw = b"{broken-original";
    let (_dir, path, writer) = fixture(raw).await;
    writer.push_user_message("single".into()).await.unwrap();
    writer
        .push_items_batch(vec![ConversationItem::user("batch")])
        .await
        .unwrap();
    writer.shutdown_history().await.unwrap();
    assert!(std::fs::read(&path)
        .unwrap()
        .windows(raw.len() + 1)
        .any(|row| row.starts_with(raw) && row.ends_with(b"\n")));
    assert_eq!(users(&path).await, ["single", "batch"]);
}
#[tokio::test]
async fn external_seal_and_ordinary_append_fit_the_original_item_budget() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fixture.jsonl");
    let mut bytes = b"{\"schema_version\":2}\n".to_vec();
    for row in std::iter::once(ConversationItem::system("system"))
        .chain((0..4).map(|_| ConversationItem::user("base")))
    {
        serde_json::to_writer(&mut bytes, &row).unwrap();
        bytes.push(b'\n');
    }
    bytes.push(b'{');
    std::fs::write(&path, bytes).unwrap();
    let budget = protocol::ContentBudget::new(8, 128 * 1024);
    let writer = ChatStateHandle::load_with_environment_budget(
        path.clone(),
        "system".into(),
        None,
        Some(budget.clone()),
    )
    .await
    .unwrap();
    let mut external = OpenOptions::new().append(true).open(&path).unwrap();
    external.write_all(b"\n").unwrap();
    serde_json::to_writer(&mut external, &ConversationItem::user("external")).unwrap();
    external.write_all(b"\n").unwrap();
    external.sync_all().unwrap();
    writer.push_user_message("actor".into()).await.unwrap();
    writer.shutdown_history().await.unwrap();
    assert_eq!(budget.snapshot().bytes, 0);
    let rows = users(&path).await;
    assert!(rows.contains(&"external".to_owned()));
    assert!(rows.contains(&"actor".to_owned()));
}

#[tokio::test]
async fn cold_freeze_keeps_only_terminated_raw_rows() {
    let (_dir, path, writer) = fixture(b"{old\n{torn").await;
    writer.shutdown_history().await.unwrap();
    let frozen = chat::SessionTransactions::freeze_disk_history(&path, None).unwrap();
    assert!(frozen.raw_lines.len() == 1 && frozen.raw_lines[0] == b"{old\n");
}
#[tokio::test]
async fn completed_user_and_external_row_survive_ordinary_append() {
    let first = ConversationItem::user("completed after open");
    let bytes = serde_json::to_vec(&first).unwrap();
    let last = bytes.len() - 1;
    let (_dir, path, writer) = fixture(&bytes[..last]).await;
    let mut file = OpenOptions::new().append(true).open(&path).unwrap();
    file.write_all(&bytes[last..]).unwrap();
    file.write_all(b"\r\n").unwrap();
    serde_json::to_writer(
        &mut file,
        &ConversationItem::user("external after completion"),
    )
    .unwrap();
    file.write_all(b"\n").unwrap();
    file.sync_all().unwrap();
    let prefix = std::fs::read(&path).unwrap();
    writer.push_user_message("ordinary".into()).await.unwrap();
    writer.shutdown_history().await.unwrap();
    let bytes = std::fs::read(&path).unwrap();
    assert!(bytes.starts_with(&prefix));
    assert_eq!(bytes.get(prefix.len()), Some(&b'{'));
    assert_eq!(
        users(&path).await,
        [
            "completed after open",
            "external after completion",
            "ordinary"
        ]
    );
}
#[tokio::test]
async fn rewrite_reopen_retries_once_then_fences_the_writer() {
    for failures in [1, 2] {
        let (_dir, path, writer) = fixture(b"{incomplete").await;
        writer.push_user_message("sealed".into()).await.unwrap();
        for _ in 0..failures {
            chat::persist_fault::fail_reopen_after_rewrite_for(path.clone());
        }
        let replaced = writer
            .replace_items(vec![
                ConversationItem::system("system"),
                ConversationItem::user("committed"),
            ])
            .await;
        assert_eq!(replaced.is_ok(), failures == 1);
        let later = writer.push_user_message("after retry".into()).await;
        assert_eq!(later.is_ok(), failures == 1);
        writer.shutdown_history().await.unwrap();
        let stored = users(&path).await;
        assert!(stored.contains(&"committed".to_owned()));
        assert_eq!(stored.contains(&"after retry".to_owned()), failures == 1);
        assert!(std::fs::read(&path)
            .unwrap()
            .windows(12)
            .any(|s| s == b"{incomplete\n"));
    }
}
#[tokio::test]
async fn canonical_stage_snapshot_recovers_under_its_owner() {
    let (dir, path, writer) = fixture(b"{incomplete").await;
    let gate = chat::arm_writer_pause_for_test(&path, chat::WriterPause::Rewrite);
    let actor = writer.clone();
    let pending = tokio::spawn(async move {
        actor
            .replace_items(vec![
                ConversationItem::system("system"),
                ConversationItem::user("staged"),
            ])
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(3), gate.wait_entered())
        .await
        .unwrap();
    let namespace = "test.jsonl.history-stage-v1";
    let candidate = dir.path().join(namespace).join("candidate.tmp");
    let optional_live_delete = if candidate.is_file() {
        Some(chat::remove_session_artifacts(&path).await)
    } else {
        None
    };
    let snapshot = tempfile::tempdir().unwrap();
    let delete_snapshot = tempfile::tempdir().unwrap();
    let canonical = candidate.is_file();
    if canonical {
        for dest in [&snapshot, &delete_snapshot] {
            std::fs::copy(&path, dest.path().join("test.jsonl")).unwrap();
            std::fs::create_dir_all(dest.path().join(namespace)).unwrap();
            std::fs::copy(&candidate, dest.path().join(namespace).join("owner")).unwrap();
            std::fs::hard_link(
                dest.path().join(namespace).join("owner"),
                dest.path().join(namespace).join("candidate.tmp"),
            )
            .unwrap();
            let anchor = chat::session_write_lock_path(&path);
            std::fs::hard_link(
                &anchor,
                chat::session_write_lock_path(&dest.path().join("test.jsonl")),
            )
            .unwrap();
            use std::os::unix::fs::MetadataExt;
            let anchor = std::fs::metadata(&anchor).unwrap();
            std::fs::create_dir(dest.path().join(namespace).join(format!(
                "admitted-{}-{}",
                anchor.dev(),
                anchor.ino()
            )))
            .unwrap();
            std::fs::write(
                dest.path().join("test.jsonl.tmp"),
                b"legacy independent stage",
            )
            .unwrap();
        }
    }
    gate.release();
    pending.await.unwrap().unwrap();
    writer.shutdown_history().await.unwrap();
    assert!(canonical);
    assert_eq!(
        optional_live_delete.unwrap().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert!(!candidate.exists());
    let cold = snapshot.path().join("test.jsonl");
    let reader = ChatStateHandle::load(cold.clone(), "system".into())
        .await
        .unwrap();
    reader.shutdown_history().await.unwrap();
    assert!(!snapshot.path().join(namespace).exists());
    assert_eq!(
        std::fs::read(snapshot.path().join("test.jsonl.tmp")).unwrap(),
        b"legacy independent stage"
    );
    assert!(users(&cold).await.is_empty());
    chat::remove_session_artifacts(&delete_snapshot.path().join("test.jsonl"))
        .await
        .unwrap();
    assert!(!delete_snapshot.path().join(namespace).exists());
    assert_eq!(
        std::fs::read(delete_snapshot.path().join("test.jsonl.tmp")).unwrap(),
        b"legacy independent stage"
    );
}
#[tokio::test]
async fn unowned_regular_collision_is_preserved_across_load_delete() {
    let (dir, path, writer) = fixture(b"{malformed").await;
    writer.shutdown_history().await.unwrap();
    let scope = dir.path().join("test.jsonl.history-stage-v1");
    std::fs::create_dir_all(&scope).unwrap();
    let foreign = scope.join("candidate.tmp");
    std::fs::write(&foreign, b"unowned local fixture").unwrap();
    let writer = ChatStateHandle::load(path.clone(), "system".into())
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(&foreign).ok().as_deref(),
        Some(&b"unowned local fixture"[..])
    );
    assert!(writer
        .replace_items(vec![ConversationItem::system("system")])
        .await
        .is_err());
    writer.shutdown_history().await.unwrap();
    chat::remove_session_artifacts(&path).await.unwrap();
    assert_eq!(std::fs::read(foreign).unwrap(), b"unowned local fixture");
}

#[tokio::test]
async fn interrupted_cleanup_retires_the_original_owned_stage_on_reopen() {
    let (dir, path, writer) = fixture(b"{torn").await;
    let stage = dir.path().join("test.jsonl.history-stage-v1/candidate.tmp");
    let original = std::fs::read(&path).unwrap();
    chat::persist_fault::fail_atomic_replace_for(path.clone());
    chat::persist_fault::fail_remove_for(stage.clone());
    assert!(writer
        .replace_items(vec![
            ConversationItem::system("system"),
            ConversationItem::user("uncommitted")
        ])
        .await
        .is_err());
    writer.shutdown_history().await.unwrap();
    assert!(stage.is_file());
    let reopened = ChatStateHandle::load(path.clone(), "system".into())
        .await
        .unwrap();
    reopened.shutdown_history().await.unwrap();
    assert!(!stage.exists());
    assert_eq!(std::fs::read(&path).unwrap(), original);
}
#[tokio::test]
async fn ordinary_append_preserves_external_lf_or_crlf_seal_and_next_row() {
    for seal in [b"\n".as_slice(), b"\r\n".as_slice()] {
        let (dir, path, writer) = fixture(&[0xff]).await;
        let mut external = OpenOptions::new().append(true).open(&path).unwrap();
        external.write_all(seal).unwrap();
        serde_json::to_writer(&mut external, &ConversationItem::user("external")).unwrap();
        external.write_all(b"\n").unwrap();
        external.sync_data().unwrap();
        let prefix = std::fs::read(&path).unwrap();
        writer.push_user_message("ordinary".into()).await.unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert!(bytes.starts_with(&prefix));
        assert_eq!(bytes.get(prefix.len()), Some(&b'{'));
        writer.shutdown_history().await.unwrap();
        assert_eq!(users(&path).await, ["external", "ordinary"]);
        drop(dir);
    }
}
#[tokio::test]
async fn postrename_parent_sync_fault_keeps_committed_history() {
    let (_dir, path, writer) = fixture(b"{incomplete").await;
    chat::persist_fault::fail_parent_sync_for(path.clone());
    writer
        .replace_items(vec![
            ConversationItem::system("system"),
            ConversationItem::user("committed"),
        ])
        .await
        .unwrap();
    writer.push_user_message("next".into()).await.unwrap();
    writer.shutdown_history().await.unwrap();
    assert_eq!(users(&path).await, ["committed", "next"]);
}

async fn legacy_empty_singleton() -> (tempfile::TempDir, PathBuf, PathBuf) {
    use std::os::unix::fs::MetadataExt;
    let (dir, path, writer) = fixture(b"{torn").await;
    writer.shutdown_history().await.unwrap();
    let root = dir.path().join("test.jsonl.history-stage-v1");
    let anchor = std::fs::metadata(chat::session_write_lock_path(&path)).unwrap();
    std::fs::create_dir_all(root.join(format!("admitted-{}-{}", anchor.dev(), anchor.ino())))
        .unwrap();
    let witness = root.join("owner");
    std::fs::write(&witness, []).unwrap();
    (dir, path, witness)
}

#[tokio::test]
async fn legacy_empty_singleton_survives_successful_recovered_rewrite() {
    use std::os::unix::fs::MetadataExt;
    let (_dir, path, witness) = legacy_empty_singleton().await;
    let initial = std::fs::metadata(&witness).unwrap();
    let cold = ChatStateHandle::load(path.clone(), "system".into())
        .await
        .unwrap();
    cold.push_user_message("ordinary after recovery".into())
        .await
        .unwrap();
    cold.replace_items(vec![
        ConversationItem::system("system"),
        ConversationItem::user("rewrite after recovery"),
    ])
    .await
    .unwrap();
    cold.shutdown_history().await.unwrap();
    assert_eq!(users(&path).await, ["rewrite after recovery"]);
    assert!(std::fs::read(&path)
        .unwrap()
        .windows(6)
        .any(|s| s == b"{torn\n"));
    chat::remove_session_artifacts(&path).await.unwrap();
    let final_meta = std::fs::metadata(&witness).unwrap();
    assert_eq!(
        (initial.dev(), initial.ino()),
        (final_meta.dev(), final_meta.ino())
    );
    assert!(std::fs::read(&witness).unwrap().is_empty());
}

#[tokio::test]
async fn fallback_receipt_recovers_repeated_interruptions_without_another_slot() {
    let (dir, path, legacy) = legacy_empty_singleton().await;
    let fallback = dir.path().join("test.jsonl.history-stage-v2");
    for _ in 0..2 {
        let cold = ChatStateHandle::load(path.clone(), "system".into())
            .await
            .unwrap();
        assert!(!fallback.exists());
        let gate = chat::arm_writer_pause_for_test(&path, chat::WriterPause::Rewrite);
        let actor = cold.clone();
        chat::persist_fault::fail_atomic_replace_for(path.clone());
        chat::persist_fault::fail_remove_for(fallback.join("owner"));
        let replacing = tokio::spawn(async move {
            actor
                .replace_items(vec![
                    ConversationItem::system("system"),
                    ConversationItem::user("uncommitted"),
                ])
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(3), gate.wait_entered())
            .await
            .unwrap();
        let deletion = chat::remove_session_artifacts(&path).await;
        gate.release();
        assert_eq!(deletion.unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
        assert!(replacing.await.unwrap().is_err());
        cold.shutdown_history().await.unwrap();
        assert!(!fallback.join("candidate.tmp").exists());
        assert!(fallback.join("owner").is_file());
    }
    let cold = ChatStateHandle::load(path.clone(), "system".into())
        .await
        .unwrap();
    cold.replace_items(vec![
        ConversationItem::system("system"),
        ConversationItem::user("recovered"),
    ])
    .await
    .unwrap();
    cold.shutdown_history().await.unwrap();
    assert_eq!(users(&path).await, ["recovered"]);
    assert!(std::fs::read(legacy).unwrap().is_empty());
    assert!(!fallback.exists());
}

#[tokio::test]
async fn interrupted_witness_unlink_allows_retry_in_the_same_stage_slot() {
    let (dir, path, writer) = fixture(b"{torn").await;
    let root = dir.path().join("test.jsonl.history-stage-v1");
    let witness = root.join("owner");
    let original = std::fs::read(&path).unwrap();
    chat::persist_fault::fail_atomic_replace_for(path.clone());
    chat::persist_fault::fail_remove_for(witness.clone());
    assert!(writer
        .replace_items(vec![
            ConversationItem::system("system"),
            ConversationItem::user("uncommitted")
        ])
        .await
        .is_err());
    writer.shutdown_history().await.unwrap();
    assert!(!root.join("candidate.tmp").exists());
    assert!(witness.is_file());
    let cold = ChatStateHandle::load(path.clone(), "system".into())
        .await
        .unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert!(!root.exists());
    cold.replace_items(vec![
        ConversationItem::system("system"),
        ConversationItem::user("rewrite after interruption"),
    ])
    .await
    .unwrap();
    cold.shutdown_history().await.unwrap();
    assert_eq!(users(&path).await, ["rewrite after interruption"]);
}

#[tokio::test]
async fn waiting_commit_rechecks_the_live_extent_after_admission() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("waiting.jsonl");
    let mut bytes = b"{\"schema_version\":3}\n".to_vec();
    let mut question = ConversationItem::tool_result("call", "waiting for an answer");
    if let ConversationItem::ToolResult(data) = &mut question {
        data.control = Some(protocol::WaitingUserControl {
            version: 1,
            question_id: "q".into(),
            call_id: "call".into(),
            message: "answer?".into(),
            consumed: false,
        });
    }
    for row in [ConversationItem::system("system"), question] {
        serde_json::to_writer(&mut bytes, &row).unwrap();
        bytes.push(b'\n');
    }
    bytes.extend_from_slice(b"{torn");
    std::fs::write(&path, bytes).unwrap();
    let writer = ChatStateHandle::load(path.clone(), "system".into())
        .await
        .unwrap();
    let gate = chat::arm_writer_pause_for_test(&path, chat::WriterPause::RewriteAfterAdmission);
    let committed = Arc::new(AtomicUsize::new(0));
    let commits = committed.clone();
    let caller = writer.clone();
    let waiting = tokio::spawn(async move {
        caller
            .consume_waiting_questions_with_admission(
                || true,
                || true,
                move |a, b| {
                    commits.fetch_add(1, Ordering::SeqCst);
                    std::fs::rename(a, b)?;
                    Ok(())
                },
            )
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(3), gate.wait_entered())
        .await
        .unwrap();
    let append = chat::append_route_item(
        &path,
        protocol::RouteItem {
            provider: "example".into(),
            model: "example".into(),
            thinking: None,
        },
    )
    .await;
    let before = std::fs::read(&path).unwrap();
    gate.release();
    append.unwrap();
    assert!(waiting.await.unwrap().is_err());
    assert_eq!(committed.load(Ordering::SeqCst), 0);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    writer.shutdown_history().await.unwrap();
    let cold = ChatStateHandle::load(path, "system".into()).await.unwrap();
    let rows = cold.items().await.unwrap();
    assert!(rows.iter().any(|r| matches!(r, ConversationItem::Route(_))));
    assert!(rows.iter().any(|r|matches!(r,ConversationItem::ToolResult(t) if t.control.as_ref().is_some_and(|q|!q.consumed))));
    cold.shutdown_history().await.unwrap();
}

#[tokio::test]
async fn legacy_upgrade_retires_the_committed_witness_before_replacement() {
    use std::os::unix::fs::MetadataExt;
    let (dir, path, writer) = fixture(b"{torn").await;
    let stage = dir.path().join("test.jsonl.history-stage-v1");
    let witness = stage.join("owner");
    chat::persist_fault::fail_remove_for(witness.clone());
    writer
        .replace_items(vec![
            ConversationItem::system("system"),
            ConversationItem::user("committed"),
        ])
        .await
        .unwrap();
    writer.shutdown_history().await.unwrap();
    assert!(!stage.join("candidate.tmp").exists());
    assert_eq!(
        std::fs::metadata(&path).unwrap().ino(),
        std::fs::metadata(&witness).unwrap().ino()
    );
    chat::append_route_item(
        &path,
        protocol::RouteItem {
            provider: "example".into(),
            model: "example".into(),
            thinking: None,
        },
    )
    .await
    .unwrap();
    assert!(!stage.exists());
    let reloaded = ChatStateHandle::load(path.clone(), "system".into())
        .await
        .unwrap();
    assert!(reloaded
        .items()
        .await
        .unwrap()
        .iter()
        .any(|r| matches!(r, ConversationItem::Route(_))));
    reloaded.shutdown_history().await.unwrap();
    chat::remove_session_artifacts(&path).await.unwrap();
    assert!(!witness.exists());
}

#[tokio::test]
async fn legacy_route_upgrade_waits_for_the_resident_writer_to_release_its_inode() {
    let (_dir, path, writer) = fixture(b"").await;
    let before = std::fs::read(&path).unwrap();
    let route = protocol::RouteItem {
        provider: "example".into(),
        model: "example".into(),
        thinking: None,
    };
    assert!(matches!(
        chat::append_route_item(&path, route.clone()).await,
        Err(chat::ChatError::WriterActive)
    ));
    assert_eq!(std::fs::read(&path).unwrap(), before);
    writer
        .push_user_message("resident append".into())
        .await
        .unwrap();
    writer.shutdown_history().await.unwrap();
    chat::append_route_item(&path, route).await.unwrap();
    assert_eq!(users(&path).await, ["resident append"]);
}

#[tokio::test]
async fn existing_empty_stage_container_is_reused_without_changing_its_inode() {
    use std::os::unix::fs::MetadataExt;
    for fallback in [false, true] {
        let (dir, path, legacy) = if fallback {
            let (dir, path, old) = legacy_empty_singleton().await;
            (dir, path, Some(old))
        } else {
            let (dir, path, handle) = fixture(b"{torn").await;
            handle.shutdown_history().await.unwrap();
            (dir, path, None)
        };
        let slot = if fallback {
            "test.jsonl.history-stage-v2"
        } else {
            "test.jsonl.history-stage-v1"
        };
        let stage = dir.path().join(slot);
        // Stop after the failed candidate and its admission are durably retired.
        let before = std::fs::read(&path).unwrap();
        let interrupted = ChatStateHandle::load(path.clone(), "system".into())
            .await
            .unwrap();
        chat::persist_fault::fail_atomic_replace_for(path.clone());
        chat::persist_fault::fail_remove_for(stage.clone());
        assert!(interrupted
            .replace_items(vec![
                ConversationItem::system("system"),
                ConversationItem::user("uncommitted")
            ])
            .await
            .is_err());
        interrupted.shutdown_history().await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert!(std::fs::read_dir(&stage).unwrap().next().is_none());
        let inode = std::fs::metadata(&stage).unwrap().ino();
        let cold = ChatStateHandle::load(path.clone(), "system".into())
            .await
            .unwrap();
        cold.replace_items(vec![
            ConversationItem::system("system"),
            ConversationItem::user("recovered"),
        ])
        .await
        .unwrap();
        cold.shutdown_history().await.unwrap();
        assert_eq!(users(&path).await, ["recovered"]);
        chat::remove_session_artifacts(&path).await.unwrap();
        assert_eq!(std::fs::metadata(&stage).unwrap().ino(), inode);
        assert!(std::fs::read_dir(stage).unwrap().next().is_none());
        if let Some(old) = legacy {
            assert!(std::fs::read(old).unwrap().is_empty());
        }
    }
}
