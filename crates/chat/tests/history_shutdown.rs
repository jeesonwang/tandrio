use chat::{ChatStateHandle, SessionWriteLease};

#[test]
fn native_assistant_digest_uses_public_fields_and_ignores_timestamps() {
    let protocol::ConversationItem::Assistant(mut assistant) =
        protocol::ConversationItem::assistant(
            "same",
            vec![protocol::ToolCall {
                id: "call".into(),
                name: "read_file".into(),
                arguments: "{}".into(),
            }],
        )
    else {
        unreachable!()
    };
    let digest = chat::assistant_projection_digest(&assistant);
    assistant.created_at = Some("changed-at-load".into());
    assert_eq!(chat::assistant_projection_digest(&assistant), digest);
    assistant.tool_calls[0].id = "forked-call".into();
    assert_ne!(chat::assistant_projection_digest(&assistant), digest);
}

#[test]
fn legacy_identity_survives_reopen_and_rewind_epoch_prevents_identity_reuse() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("history.jsonl");
    let source = |epoch| protocol::DisplaySource {
        owner: protocol::ExecutionOwner {
            session_id: "legacy-session".into(),
            executor_id: None,
            turn_id: None,
        },
        history_epoch: epoch,
    };
    let first = chat::ProjectionJournal::open(&path)
        .unwrap()
        .legacy_id(
            "0:tool:repeated-provider-call",
            protocol::DisplayKind::Tool,
            source(0),
        )
        .unwrap();
    let reopened = chat::ProjectionJournal::open(&path).unwrap();
    assert_eq!(
        first,
        reopened
            .legacy_id(
                "0:tool:repeated-provider-call",
                protocol::DisplayKind::Tool,
                source(0)
            )
            .unwrap()
    );
    let after_rewind = reopened
        .legacy_id(
            "0:tool:repeated-provider-call",
            protocol::DisplayKind::Tool,
            source(1),
        )
        .unwrap();
    assert_ne!(first, after_rewind);
}

#[tokio::test]
async fn confirmed_shutdown_releases_writer_even_while_handle_clones_survive() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "system".into())
        .await
        .unwrap();
    let clone = chat.clone();
    chat.push_item(protocol::ConversationItem::user("durable-user"))
        .await
        .unwrap();
    assert!(SessionWriteLease::acquire(&path).is_err());
    chat.shutdown_history().await.unwrap();
    let lease = SessionWriteLease::acquire(&path)
        .expect("confirmed shutdown must release the joined writer lease");
    assert!(clone.items().await.is_err());
    assert!(std::fs::read_to_string(&path)
        .unwrap()
        .contains("durable-user"));
    clone.shutdown_history().await.unwrap();
    drop(lease);
    let reopened = ChatStateHandle::load(path, "system".into()).await.unwrap();
    assert!(reopened.items().await.unwrap().iter().any(
        |item| matches!(item,protocol::ConversationItem::User(user) if user.content=="durable-user")
    ));
    reopened.shutdown_history().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn journal_instances_serialize_reservations_and_public_records() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let mut workers = Vec::new();
    for index in 0..32 {
        let path = path.clone();
        workers.push(tokio::task::spawn_blocking(move || {
            let journal = chat::ProjectionJournal::open(&path).unwrap();
            let source = protocol::DisplaySource {
                owner: protocol::ExecutionOwner {
                    session_id: "same".into(),
                    executor_id: None,
                    turn_id: Some(format!("turn-{index}")),
                },
                history_epoch: 1,
            };
            journal
                .reserve_exact(
                    format!("display-{index}"),
                    protocol::DisplayKind::Tool,
                    source.clone(),
                )
                .unwrap();
            journal
                .append_public(
                    protocol::DisplayKind::Tool,
                    source,
                    serde_json::json!({"index":index}),
                )
                .unwrap();
        }));
    }
    for worker in workers {
        worker.await.unwrap();
    }
    let rows = chat::ProjectionJournal::open(&path)
        .unwrap()
        .snapshot()
        .await
        .unwrap();
    assert_eq!(rows.len(), 32);
    let ids: std::collections::BTreeSet<_> = rows.iter().map(|row| &row.id).collect();
    assert_eq!(ids.len(), 32);
    let values: std::collections::BTreeSet<_> = rows
        .iter()
        .map(|row| row.payload["index"].as_u64().unwrap())
        .collect();
    assert_eq!(values.len(), 32);
}

#[tokio::test]
async fn client_content_reserves_nodes_before_decode_and_caps_changed_file_reads() {
    let dir = tempfile::tempdir().unwrap();
    let session = dir.path().join("session.jsonl");
    let store = chat::ClientContentStore::open(&session).unwrap();
    let blocks = (0..256)
        .map(|_| serde_json::json!({"type":"_future","data":{}}))
        .collect();
    let staged = store.stage(blocks).await.unwrap();
    let prepared = store.publish_ready(staged).await.unwrap();
    let reference = prepared.content_ref().clone();
    let budget = protocol::ContentBudget::new(1024, 16 * 1024);
    assert!(matches!(
        store.load_budgeted(&reference, &budget).await,
        Err(chat::ChatError::ContentBudgetExceeded)
    ));
    assert_eq!(budget.snapshot().bytes, 0);
    let budget = protocol::ContentBudget::new(1024, 1024 * 1024);
    let (blocks, guards) = store.load_budgeted(&reference, &budget).await.unwrap();
    assert_eq!(blocks.len(), 256);
    assert!(budget.snapshot().bytes > 0);
    drop(blocks);
    drop(guards);
    assert_eq!(budget.snapshot().bytes, 0);
    let path = store.resolve(&reference).unwrap();
    use std::io::Write;
    std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"growth-after-reference")
        .unwrap();
    assert!(store.load_budgeted(&reference, &budget).await.is_err());
    assert_eq!(budget.snapshot().bytes, 0);
}
