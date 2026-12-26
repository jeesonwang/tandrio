//! Client content, stable message identity, and prompt insert receipts.

use chat::{
    client_insert_fault::InsertPoint, ChatStateHandle, ClientContentStore, ProjectionJournal,
};
use protocol::{
    ApiBackend, ConversationItem, ConversationRequest, DisplayKind, DisplayRecord, DisplaySource,
    ExecutionOwner, ProviderScope, TokenUsage, ToolChoice, UsageCompleteness, UserItem,
};
use serde_json::{json, Value};

fn user_item(content: &str) -> UserItem {
    UserItem {
        content: content.into(),
        images: Vec::new(),
        prompt_index: None,
        skill_invocation: None,
        created_at: None,
        interjection: false,
        client_message: None,
        user_authored_text: None,
    }
}

fn user_message_id(items: &[ConversationItem]) -> Option<String> {
    items.iter().find_map(|item| match item {
        ConversationItem::User(user) => user
            .client_message
            .as_ref()
            .map(|meta| meta.message_id.clone()),
        _ => None,
    })
}

fn blocks(text: &str) -> Vec<Value> {
    vec![json!({
        "type": "text",
        "text": text,
        "annotations": {"audience": ["user"], "note": "not-a-system-instruction"}
    })]
}

async fn spawn() -> (tempfile::TempDir, std::path::PathBuf, ChatStateHandle) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    (dir, path, chat)
}

async fn reload(path: &std::path::Path) -> ChatStateHandle {
    ChatStateHandle::load(path.to_path_buf(), "sys".into())
        .await
        .unwrap()
}

#[tokio::test]
async fn insufficient_prompt_command_budget_reclaims_uncommitted_sidecar() {
    let (_dir, path, chat) = spawn().await;
    let store = ClientContentStore::open(&path).unwrap();
    let staged = store.stage(blocks("budgeted")).await.unwrap();
    let budget = protocol::ContentBudget::new(1, 0);
    let reservation = budget.try_reserve(0, 0).unwrap();
    let prepared = store
        .publish_ready(staged)
        .await
        .unwrap()
        .with_content_reservation(reservation);
    let content_path = store.resolve(prepared.content_ref()).unwrap();
    let meta = protocol::ClientMessageMeta {
        message_id: "msg-budget".into(),
        content_ref: prepared.content_ref().clone(),
        history_epoch: 0,
    };
    let result = chat
        .append_client_user(user_item("budgeted"), prepared, meta)
        .await;
    assert_eq!(result.unwrap_err(), chat::PromptInsertError::NotInserted);
    assert!(!content_path.exists());
    assert!(user_message_id(&chat.items().await.unwrap()).is_none());
    assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
    chat.shutdown_history().await.unwrap();
}

#[tokio::test]
async fn queued_prompt_keeps_its_budget_after_waiter_is_aborted() {
    struct ReleaseOnDrop(chat::client_insert_fault::PrefixPause);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            self.0.release();
        }
    }

    let (_dir, path, chat) = spawn().await;
    let store = ClientContentStore::open(&path).unwrap();
    let first = store
        .publish_ready(store.stage(blocks("first")).await.unwrap())
        .await
        .unwrap();
    let first_meta = protocol::ClientMessageMeta {
        message_id: "msg-first".into(),
        content_ref: first.content_ref().clone(),
        history_epoch: 0,
    };
    let budget = protocol::ContentBudget::new(1, std::mem::size_of::<UserItem>());
    let second = store
        .publish_ready(store.stage(blocks("second")).await.unwrap())
        .await
        .unwrap()
        .with_content_reservation(budget.try_reserve(0, 0).unwrap());
    let second_meta = protocol::ClientMessageMeta {
        message_id: "msg-second".into(),
        content_ref: second.content_ref().clone(),
        history_epoch: 0,
    };
    let pause = ReleaseOnDrop(chat::client_insert_fault::arm_prefix_pause(&path));
    let first_writer = chat.clone();
    let first_task = tokio::spawn(async move {
        first_writer
            .append_client_user(user_item("first"), first, first_meta)
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), pause.0.wait_entered())
        .await
        .unwrap();
    let second_writer = chat.clone();
    let second_task = tokio::spawn(async move {
        second_writer
            .append_client_user(user_item("second"), second, second_meta)
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while budget.snapshot().bytes != std::mem::size_of::<UserItem>() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    second_task.abort();
    assert!(second_task.await.unwrap_err().is_cancelled());
    assert_eq!(budget.snapshot().bytes, std::mem::size_of::<UserItem>());
    pause.0.release();
    first_task.await.unwrap().unwrap();
    let items = chat.items().await.unwrap();
    assert!(items
        .iter()
        .any(|item| matches!(item, ConversationItem::User(user)
        if user.client_message.as_ref().is_some_and(|meta| meta.message_id == "msg-second"))));
    assert_eq!(budget.snapshot().bytes, 0);
    chat.shutdown_history().await.unwrap();
}

#[tokio::test]
async fn accepted_only_after_durable_user() {
    let (_dir, path, chat) = spawn().await;
    let store = ClientContentStore::open(&path).unwrap();

    chat::client_insert_fault::arm(&path, InsertPoint::Prepare);
    let staged = store.stage(blocks("prepare")).await.unwrap();
    assert!(store.publish_ready(staged).await.is_err());
    assert!(user_message_id(&chat.items().await.unwrap()).is_none());

    let staged = store.stage(blocks("append")).await.unwrap();
    let prepared = store.publish_ready(staged).await.unwrap();
    let content_path = store.resolve(prepared.content_ref()).unwrap();
    let meta = protocol::ClientMessageMeta {
        message_id: "msg-append".into(),
        content_ref: prepared.content_ref().clone(),
        history_epoch: 0,
    };
    chat::client_insert_fault::arm(&path, InsertPoint::Append);
    let rejected = chat
        .append_client_user(user_item("append"), prepared, meta)
        .await
        .unwrap_err();
    assert_eq!(rejected, chat::PromptInsertError::NotInserted);
    assert!(!content_path.exists());
    assert!(user_message_id(&chat.items().await.unwrap()).is_none());

    let staged = store.stage(blocks("durable")).await.unwrap();
    let prepared = store.publish_ready(staged).await.unwrap();
    let meta = protocol::ClientMessageMeta {
        message_id: "msg-durable".into(),
        content_ref: prepared.content_ref().clone(),
        history_epoch: 99,
    };
    let pause = chat::client_insert_fault::arm_prefix_pause(&path);
    let chat_for_append = chat.clone();
    let append = tokio::spawn(async move {
        chat_for_append
            .append_client_user(user_item("durable"), prepared, meta)
            .await
    });
    pause.wait_entered().await;
    pause.release();
    let accepted = append.await.unwrap().unwrap();
    assert_eq!(accepted.message_id, "msg-durable");
    chat.shutdown_history().await.unwrap();
    drop(chat);
    let reloaded = reload(&path).await;
    let items = reloaded.items().await.unwrap();
    assert_eq!(accepted.message_id, user_message_id(&items).unwrap());
    let ConversationItem::User(user) = items
        .iter()
        .find(|item| matches!(item, ConversationItem::User(user) if user.content == "durable"))
        .unwrap()
    else {
        unreachable!()
    };
    assert_eq!(user.content, "durable");
    assert!(!user.content.is_empty());
    let loaded = store
        .load(&user.client_message.as_ref().unwrap().content_ref)
        .await
        .unwrap();
    assert_eq!(loaded[0]["text"], "durable");
    assert!(loaded[0]["annotations"]["note"]
        .as_str()
        .unwrap()
        .contains("not-a-system-instruction"));
    let encoded = protocol::encode_chat_completions(&ConversationRequest::new(
        ProviderScope::new(ApiBackend::ChatCompletions, "test", "gpt-5"),
        items.to_vec(),
        Vec::new(),
    ))
    .unwrap();
    let rendered = encoded.to_string();
    assert!(!rendered.contains("msg-durable"));
    assert!(!rendered.contains("not-a-system-instruction"));
    assert_eq!(encoded["messages"][1]["content"], "durable");
}

#[tokio::test]
async fn uncertain_commit_never_reports_not_inserted() {
    for (point, message_id) in [
        (InsertPoint::Flush, "msg-flush"),
        (InsertPoint::Receipt, "msg-receipt"),
    ] {
        let (_dir, path, chat) = spawn().await;
        let store = ClientContentStore::open(&path).unwrap();
        let staged = store.stage(blocks(message_id)).await.unwrap();
        let budget = protocol::ContentBudget::new(1, 32 * 1024);
        let image_store = std::sync::Arc::new(chat::SessionImageStore::open(&path).unwrap());
        let mut images = chat::StagedImages::new(image_store).with_cleanup_budget(budget.clone());
        let image = images.store(&cleanup_image_fixture()).unwrap();
        let prepared = store
            .publish_ready(staged)
            .await
            .unwrap()
            .with_images(Some(images));
        let content_path = store.resolve(prepared.content_ref()).unwrap();
        let meta = protocol::ClientMessageMeta {
            message_id: message_id.into(),
            content_ref: prepared.content_ref().clone(),
            history_epoch: 0,
        };
        chat::client_insert_fault::arm(&path, point);
        let uncertain_error = chat
            .append_client_user(user_item(message_id), prepared, meta)
            .await
            .unwrap_err();
        assert_eq!(uncertain_error, chat::PromptInsertError::CommitUnknown);
        assert_ne!(uncertain_error, chat::PromptInsertError::NotInserted);
        assert!(content_path.exists(), "uncertain commit keeps the sidecar");
        assert!(image.exists(), "uncertain commit keeps the image");
        assert_eq!(budget.snapshot().bytes, 0);
        assert!(chat.items().await.is_err(), "session is failed closed");
        chat.shutdown_history().await.unwrap();
        drop(chat);
        let reloaded = reload(&path).await;
        assert_eq!(
            user_message_id(&reloaded.items().await.unwrap()).as_deref(),
            Some(message_id)
        );
        reloaded.shutdown_history().await.unwrap();
        drop(reloaded);
    }
}

#[tokio::test]
async fn publish_rejects_tampered_staged_bytes() {
    let (_dir, path, _chat) = spawn().await;
    let store = ClientContentStore::open(&path).unwrap();
    let staged = store.stage(blocks("intact")).await.unwrap();
    let temp = staged.temporary_path().to_owned();
    std::fs::write(&temp, b"{\"version\":1,\"blocks\":[]}").unwrap();
    let error = match store.publish_ready(staged).await {
        Err(error) => error,
        Ok(_) => panic!("tampered staged bytes were published"),
    };
    assert!(
        error.to_string().contains("hash"),
        "staged bytes must be checked before publish, got {error}"
    );
    assert!(!temp.try_exists().unwrap());
}

#[tokio::test]
async fn sidecar_publish_rejects_bytes_beyond_the_staged_length() {
    use std::io::Write;

    let dir = tempfile::tempdir().unwrap();
    let store = ClientContentStore::open(&dir.path().join("session.jsonl")).unwrap();
    let staged = store.stage(blocks("original sidecar")).await.unwrap();
    let temp = staged.temporary_path().to_owned();
    std::fs::OpenOptions::new()
        .append(true)
        .open(&temp)
        .unwrap()
        .write_all(b" ")
        .unwrap();

    let result = store.publish_ready(staged).await;
    assert!(matches!(
        result,
        Err(chat::ChatError::PersistenceFailed(message))
            if message == "client content hash mismatch"
    ));
    assert!(!temp.try_exists().unwrap());
    assert!(!temp.with_extension("json").try_exists().unwrap());
}

#[cfg(any(unix, windows))]
#[tokio::test]
async fn sidecar_publish_preserves_replacement_at_temporary_path() {
    for same_bytes in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let store = ClientContentStore::open(&dir.path().join("session.jsonl")).unwrap();
        let staged = store.stage(blocks("original sidecar")).await.unwrap();
        let temp = staged.temporary_path().to_owned();
        let original_path = temp.with_extension("original");
        let original = std::fs::read(&temp).unwrap();
        let replacement: &[u8] = if same_bytes {
            &original
        } else {
            b"replacement sidecar"
        };
        std::fs::rename(&temp, &original_path).unwrap();
        std::fs::write(&temp, replacement).unwrap();

        let result = store.publish_ready(staged).await;
        assert_eq!(std::fs::read(&temp).unwrap(), replacement);
        assert!(result.is_err(), "publication must reject the replacement");
        assert!(!temp.with_extension("json").try_exists().unwrap());
        assert_eq!(std::fs::read(&original_path).unwrap(), original);
    }
}

#[cfg(any(unix, windows))]
#[tokio::test]
async fn sidecar_prepare_failure_preserves_replacement_at_temporary_path() {
    use chat::client_insert_fault::{self, InsertPoint};

    let dir = tempfile::tempdir().unwrap();
    let session = dir.path().join("session.jsonl");
    let store = ClientContentStore::open(&session).unwrap();
    let staged = store.stage(blocks("original sidecar")).await.unwrap();
    let temp = staged.temporary_path().to_owned();
    let original_path = temp.with_extension("original");
    std::fs::rename(&temp, &original_path).unwrap();
    std::fs::write(&temp, b"replacement sidecar").unwrap();
    client_insert_fault::arm(&session, InsertPoint::Prepare);

    let result = store.publish_ready(staged).await;
    assert!(matches!(
        result,
        Err(chat::ChatError::PersistenceFailed(message))
            if message == "injected client content prepare failure"
    ));
    assert_eq!(std::fs::read(&temp).unwrap(), b"replacement sidecar");
    assert!(!temp.with_extension("json").try_exists().unwrap());
}

#[tokio::test]
async fn publishing_sidecar_does_not_replace_an_existing_file() {
    let dir = tempfile::tempdir().unwrap();
    let store = ClientContentStore::open(&dir.path().join("session.jsonl")).unwrap();
    let staged = store.stage(blocks("new sidecar")).await.unwrap();
    let temp = staged.temporary_path().to_owned();
    let final_path = temp.with_extension("json");
    std::fs::write(&final_path, b"existing sidecar").unwrap();

    let result = store.publish_ready(staged).await;
    assert!(
        matches!(result, Err(chat::ChatError::Io(ref error)) if error.kind() == std::io::ErrorKind::AlreadyExists),
        "publication must reject the existing destination"
    );
    assert_eq!(std::fs::read(&final_path).unwrap(), b"existing sidecar");
    assert!(!temp.try_exists().unwrap());
}

#[cfg(unix)]
#[tokio::test]
async fn publishing_sidecar_does_not_replace_a_dangling_symlink() {
    let dir = tempfile::tempdir().unwrap();
    let store = ClientContentStore::open(&dir.path().join("session.jsonl")).unwrap();
    let staged = store.stage(blocks("new sidecar")).await.unwrap();
    let temp = staged.temporary_path().to_owned();
    let final_path = temp.with_extension("json");
    let missing = dir.path().join("missing");
    std::os::unix::fs::symlink(&missing, &final_path).unwrap();

    let result = store.publish_ready(staged).await;
    assert!(
        matches!(result, Err(chat::ChatError::Io(ref error)) if error.kind() == std::io::ErrorKind::AlreadyExists),
        "publication must reject the existing destination link"
    );
    assert_eq!(std::fs::read_link(&final_path).unwrap(), missing);
    assert!(!missing.try_exists().unwrap());
    assert!(!temp.try_exists().unwrap());
}

#[tokio::test]
async fn sidecar_parent_sync_failure_rolls_back_publication() {
    let dir = tempfile::tempdir().unwrap();
    let store = ClientContentStore::open(&dir.path().join("session.jsonl")).unwrap();
    let staged = store.stage(blocks("uncommitted sidecar")).await.unwrap();
    let temp = staged.temporary_path().to_owned();
    let final_path = temp.with_extension("json");
    chat::persist_fault::fail_parent_sync_for(final_path.clone());

    let result = store.publish_ready(staged).await;
    assert!(
        matches!(result, Err(chat::ChatError::Io(ref error)) if error.to_string() == "injected parent directory sync failure"),
        "publication must report the injected directory sync failure"
    );
    for path in [temp, final_path] {
        assert!(
            std::fs::symlink_metadata(path)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound),
            "publication rollback must remove both temporary and final names"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn sidecar_reclaim_does_not_remove_a_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let store = ClientContentStore::open(&dir.path().join("session.jsonl")).unwrap();
    let staged = store.stage(blocks("uncommitted sidecar")).await.unwrap();
    let prepared = store.publish_ready(staged).await.unwrap();
    let path = store.resolve(prepared.content_ref()).unwrap();
    let moved = path.with_extension("moved");
    let original = std::fs::read(&path).unwrap();
    std::fs::rename(&path, &moved).unwrap();
    std::fs::write(&path, b"replacement sidecar").unwrap();

    assert!(prepared.reclaim().is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"replacement sidecar");
    assert_eq!(std::fs::read(&moved).unwrap(), original);
}

#[cfg(unix)]
#[tokio::test]
async fn sidecar_reclaim_distinguishes_missing_name_from_unlinked_file() {
    for moved_elsewhere in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let store = ClientContentStore::open(&dir.path().join("session.jsonl")).unwrap();
        let staged = store.stage(blocks("uncommitted sidecar")).await.unwrap();
        let prepared = store.publish_ready(staged).await.unwrap();
        let path = store.resolve(prepared.content_ref()).unwrap();
        let moved = path.with_extension("moved");
        let original = std::fs::read(&path).unwrap();
        if moved_elsewhere {
            std::fs::rename(&path, &moved).unwrap();
        } else {
            std::fs::remove_file(&path).unwrap();
        }

        let result = prepared.reclaim();
        assert_eq!(result.is_err(), moved_elsewhere);
        assert!(!path.try_exists().unwrap());
        if moved_elsewhere {
            assert_eq!(std::fs::read(&moved).unwrap(), original);
        }
    }
}

#[cfg(windows)]
#[tokio::test]
async fn sidecar_reclaim_keeps_missing_path_idempotent_on_windows() {
    let dir = tempfile::tempdir().unwrap();
    let store = ClientContentStore::open(&dir.path().join("session.jsonl")).unwrap();
    let staged = store.stage(blocks("uncommitted sidecar")).await.unwrap();
    let prepared = store.publish_ready(staged).await.unwrap();
    let path = store.resolve(prepared.content_ref()).unwrap();
    let moved = path.with_extension("moved");
    let original = std::fs::read(&path).unwrap();
    std::fs::rename(&path, &moved).unwrap();

    prepared.reclaim().unwrap();
    assert!(!path.try_exists().unwrap());
    assert_eq!(std::fs::read(&moved).unwrap(), original);
}

#[cfg(unix)]
#[tokio::test]
async fn sidecar_reclaim_reports_when_another_link_remains() {
    let dir = tempfile::tempdir().unwrap();
    let store = ClientContentStore::open(&dir.path().join("session.jsonl")).unwrap();
    let staged = store.stage(blocks("uncommitted sidecar")).await.unwrap();
    let prepared = store.publish_ready(staged).await.unwrap();
    let path = store.resolve(prepared.content_ref()).unwrap();
    let linked = path.with_extension("linked");
    let original = std::fs::read(&path).unwrap();
    std::fs::hard_link(&path, &linked).unwrap();

    assert!(prepared.reclaim().is_err());
    assert!(!path.try_exists().unwrap());
    assert_eq!(std::fs::read(&linked).unwrap(), original);
}

#[tokio::test]
async fn damaged_sidecar_is_not_empty_content() {
    let (dir, path, chat) = spawn().await;
    let store = ClientContentStore::open(&path).unwrap();
    let staged = store.stage(blocks("keep-me")).await.unwrap();
    let prepared = store.publish_ready(staged).await.unwrap();
    let content_path = store.resolve(prepared.content_ref()).unwrap();
    let meta = protocol::ClientMessageMeta {
        message_id: "msg-damage".into(),
        content_ref: prepared.content_ref().clone(),
        history_epoch: 0,
    };
    chat.append_client_user(user_item("keep-me"), prepared, meta)
        .await
        .unwrap();
    chat.shutdown_history().await.unwrap();
    drop(chat);
    std::fs::write(&content_path, b"not-json").unwrap();
    let error = match ChatStateHandle::load(path.clone(), "sys".into()).await {
        Err(error) => error,
        Ok(_) => panic!("damaged sidecar was loaded as empty or intact content"),
    };
    let rendered = error.to_string();
    assert!(
        rendered.contains("damaged") || rendered.contains("client content"),
        "damaged sidecar must fail closed, got {rendered}"
    );
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(raw.contains("keep-me"));
    assert!(!raw.contains("\"content\":\"\""));
    let load_error = ClientContentStore::open(&path)
        .unwrap()
        .load(&protocol::StoredContentRef {
            relative_path: content_path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            sha256: "deadbeef".into(),
            bytes: 8,
        })
        .await
        .unwrap_err();
    assert!(!load_error.to_string().is_empty());
    drop(dir);
}

#[tokio::test]
async fn orphan_sidecar_is_swept_without_dangling_reference() {
    let (_dir, path, chat) = spawn().await;
    let store = ClientContentStore::open(&path).unwrap();
    let staged = store.stage(blocks("orphan")).await.unwrap();
    let prepared = store.publish_ready(staged).await.unwrap();
    let content_path = store.resolve(prepared.content_ref()).unwrap();
    let reference = prepared.content_ref().clone();
    drop(prepared);
    assert!(content_path.exists());
    chat.shutdown_history().await.unwrap();
    drop(chat);
    let reloaded = reload(&path).await;
    let items = reloaded.items().await.unwrap();
    assert!(user_message_id(&items).is_none());
    assert!(!items.iter().any(|item| match item {
        ConversationItem::User(user) => user
            .client_message
            .as_ref()
            .is_some_and(|meta| meta.content_ref == reference),
        _ => false,
    }));
    assert!(!content_path.exists(), "unreferenced sidecar is swept");
}

#[tokio::test]
async fn projection_reserve_is_durable_and_versioned() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let source = DisplaySource {
        owner: ExecutionOwner {
            session_id: "sess".into(),
            executor_id: None,
            turn_id: None,
        },
        history_epoch: 3,
    };
    let journal = ProjectionJournal::open(&path).unwrap();
    let first = journal
        .reserve(DisplayKind::User, source.clone())
        .await
        .unwrap();
    drop(journal);
    let journal = ProjectionJournal::open(&path).unwrap();
    let second = journal
        .reserve(DisplayKind::Tool, source.clone())
        .await
        .unwrap();
    assert_ne!(first, second);
    journal
        .append(DisplayRecord {
            id: first.clone(),
            kind: DisplayKind::User,
            source: source.clone(),
            payload: json!({"text": "shown", "annotations": {"priority": 1}}),
        })
        .await
        .unwrap();
    drop(journal);
    let journal = ProjectionJournal::open(&path).unwrap();
    let snapshot = journal.snapshot().await.unwrap();
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0].id, first);
    assert_eq!(snapshot[0].kind, DisplayKind::User);
    assert_eq!(snapshot[0].payload["text"], "shown");
    let raw = std::fs::read_to_string(chat::projection_path(&path)).unwrap();
    assert!(raw.contains("schema_version"));
}

#[tokio::test]
async fn provider_encodings_omit_client_message_meta() {
    let mut user = user_item("visible");
    user.client_message = Some(protocol::ClientMessageMeta {
        message_id: "CLIENT_META_MUST_NOT_LEAK".into(),
        content_ref: protocol::StoredContentRef {
            relative_path: "secret/client.json".into(),
            sha256: "abc".into(),
            bytes: 4,
        },
        history_epoch: 7,
    });
    let request = ConversationRequest::new(
        ProviderScope::new(ApiBackend::ChatCompletions, "test", "gpt-5"),
        vec![ConversationItem::User(user)],
        Vec::new(),
    );
    for body in [
        protocol::encode_chat_completions(&request).unwrap(),
        protocol::conversation::messages::encode_messages(&request).unwrap(),
        protocol::conversation::responses::encode_responses(&request).unwrap(),
    ] {
        let rendered = body.to_string();
        assert!(!rendered.contains("CLIENT_META_MUST_NOT_LEAK"));
        assert!(!rendered.contains("secret/client.json"));
        assert!(!rendered.contains("history_epoch"));
    }
    assert_eq!(request.tool_choice, ToolChoice::Auto);
}

#[tokio::test]
async fn failed_session_reclaims_unwritten_client_user() {
    let (_dir, path, chat) = spawn().await;
    let store = ClientContentStore::open(&path).unwrap();
    let staged = store.stage(blocks("committed")).await.unwrap();
    let prepared = store.publish_ready(staged).await.unwrap();
    let meta = protocol::ClientMessageMeta {
        message_id: "msg-committed".into(),
        content_ref: prepared.content_ref().clone(),
        history_epoch: 0,
    };
    chat::client_insert_fault::arm(&path, InsertPoint::Flush);
    let uncertain = chat
        .append_client_user(user_item("committed"), prepared, meta)
        .await
        .unwrap_err();
    assert_eq!(uncertain, chat::PromptInsertError::CommitUnknown);

    let staged = store.stage(blocks("not-written")).await.unwrap();
    let prepared = store.publish_ready(staged).await.unwrap();
    let content_path = store.resolve(prepared.content_ref()).unwrap();
    let meta = protocol::ClientMessageMeta {
        message_id: "msg-not-written".into(),
        content_ref: prepared.content_ref().clone(),
        history_epoch: 0,
    };
    let rejected = chat
        .append_client_user(user_item("not-written"), prepared, meta)
        .await
        .unwrap_err();
    assert_eq!(
        rejected,
        chat::PromptInsertError::NotInserted,
        "CommitUnknown after a proved-unwritten user, got {rejected:?}"
    );
    assert!(
        !content_path.exists(),
        "unwritten sidecar must be reclaimed"
    );
    assert!(chat.items().await.is_err(), "session stays failed");
    chat.shutdown_history().await.unwrap();
    drop(chat);
    let reloaded = reload(&path).await;
    let items = reloaded.items().await.unwrap();
    assert_eq!(user_message_id(&items).as_deref(), Some("msg-committed"));
    assert!(!items.iter().any(|item| matches!(
        item,
        ConversationItem::User(user) if user.content == "not-written"
    )));
}

#[tokio::test]
async fn malformed_terminated_line_does_not_sweep_sidecar() {
    let (dir, path, chat) = spawn().await;
    let store = ClientContentStore::open(&path).unwrap();
    let staged = store.stage(blocks("only-copy")).await.unwrap();
    let prepared = store.publish_ready(staged).await.unwrap();
    let content_path = store.resolve(prepared.content_ref()).unwrap();
    let name = prepared.content_ref().relative_path.clone();
    drop(prepared);
    chat.shutdown_history().await.unwrap();
    drop(chat);

    let mut raw = std::fs::read(&path).unwrap();
    assert!(
        raw.ends_with(b"\n"),
        "fixture must be a newline-terminated transcript"
    );
    raw.extend_from_slice(format!("{{not-json {name}\n").as_bytes());
    std::fs::write(&path, &raw).unwrap();

    let load_error = ChatStateHandle::load(path.clone(), "sys".into())
        .await
        .err()
        .map(|error| error.to_string());
    assert!(
        content_path.exists(),
        "swept sidecar after read_jsonl skipped a newline-terminated line: {load_error:?}"
    );
    drop(dir);
}

#[tokio::test]
async fn rewind_rollback_rewrite_preserves_the_restored_raw_lines() {
    let (_dir, path, initial) = spawn().await;
    let store = ClientContentStore::open(&path).unwrap();
    let prepared = store
        .publish_ready(store.stage(blocks("opaque content")).await.unwrap())
        .await
        .unwrap();
    let sidecar = store.resolve(prepared.content_ref()).unwrap();
    let sidecar_bytes = std::fs::read(&sidecar).unwrap();
    let mut restored_raw =
        format!("{{restored raw {}\n", prepared.content_ref().relative_path).into_bytes();
    restored_raw.extend_from_slice(b"\xffrestored invalid utf8\n");
    drop(prepared);
    initial.shutdown_history().await.unwrap();

    let prefix = std::fs::read(&path).unwrap();
    let stale_raw = b"{stale raw line\n";
    let mut before_restore = prefix.clone();
    before_restore.extend_from_slice(stale_raw);
    std::fs::write(&path, before_restore).unwrap();
    let writer = reload(&path).await;
    let mut restored = prefix;
    restored.extend_from_slice(&restored_raw);
    let rollback = path.with_extension("rollback-fixture");
    std::fs::write(&rollback, &restored).unwrap();
    std::fs::rename(&rollback, &path).unwrap();
    chat::persist_fault::fail_reopen_after_rewrite_for(path.clone());
    assert!(matches!(
        writer.restore_after_rewind_rollback().await,
        Err(chat::ChatError::PersistenceFailed(_))
    ));
    assert!(writer.items().await.is_err());
    assert!(std::fs::read(&path).unwrap() == restored);
    writer.restore_after_rewind_rollback().await.unwrap();

    chat::persist_fault::fail_atomic_replace_for(path.clone());
    assert!(writer
        .replace_items(vec![ConversationItem::system("sys")])
        .await
        .is_err());
    assert!(std::fs::read(&path).unwrap() == restored);
    writer.restore_after_rewind_rollback().await.unwrap();
    writer
        .replace_items(vec![ConversationItem::system("sys")])
        .await
        .unwrap();
    writer.shutdown_history().await.unwrap();

    let rewritten = std::fs::read(&path).unwrap();
    assert!(
        rewritten.ends_with(&restored_raw),
        "rewrite dropped or reordered unknown lines from the restored transcript"
    );
    assert!(!rewritten
        .windows(stale_raw.len())
        .any(|bytes| bytes == stale_raw));
    let reopened = reload(&path).await;
    assert!(std::fs::read(&sidecar).unwrap() == sidecar_bytes);
    reopened.shutdown_history().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn rollback_admission_failure_blocks_writes_to_the_old_inode() {
    use std::io::Write;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let budget = protocol::ContentBudget::new(8, 128 * 1024);
    let writer = ChatStateHandle::spawn_with_environment_budget(
        path.clone(),
        "sys".into(),
        None,
        Some(budget.clone()),
    )
    .await
    .unwrap();
    writer
        .push_user_message("original user".into())
        .await
        .unwrap();
    let detached = path.with_extension("before-rollback");
    std::fs::hard_link(&path, &detached).unwrap();
    let old_bytes = std::fs::read(&detached).unwrap();
    let replacement = path.with_extension("rollback-fixture");
    let mut rows = Vec::new();
    for _ in 0..9 {
        serde_json::to_writer(&mut rows, &ConversationItem::user("rollback user")).unwrap();
        rows.write_all(b"\n").unwrap();
    }
    std::fs::write(&replacement, &rows).unwrap();
    std::fs::rename(&replacement, &path).unwrap();
    let paid = budget.snapshot();

    assert!(matches!(
        writer.restore_after_rewind_rollback().await,
        Err(chat::ChatError::ContentBudgetExceeded)
    ));
    assert_eq!(budget.snapshot(), paid);
    let attempted = writer
        .push_user_message("must not reach old inode".into())
        .await;
    assert!(
        matches!(attempted, Err(chat::ChatError::PersistenceFailed(_))),
        "an unsuccessful rollback restore left the previous writer available"
    );
    assert!(std::fs::read(&detached).unwrap() == old_bytes);
    assert!(std::fs::read(&path).unwrap() == rows);

    std::fs::write(&replacement, &old_bytes).unwrap();
    std::fs::rename(&replacement, &path).unwrap();
    writer.restore_after_rewind_rollback().await.unwrap();
    writer
        .push_user_message("after actual restore".into())
        .await
        .unwrap();
    writer.shutdown_history().await.unwrap();
    assert!(std::fs::read(&detached).unwrap() == old_bytes);
    let reopened = reload(&path).await;
    assert!(reopened
        .items()
        .await
        .unwrap()
        .iter()
        .any(|item| matches!(item,
        ConversationItem::User(user) if user.content == "after actual restore")));
    reopened.shutdown_history().await.unwrap();
}

async fn valid_unterminated_tail() -> (tempfile::TempDir, std::path::PathBuf, Vec<u8>) {
    valid_unterminated_tail_impl(false).await
}

async fn valid_unterminated_tail_impl(
    seed_v4: bool,
) -> (tempfile::TempDir, std::path::PathBuf, Vec<u8>) {
    let (dir, path, chat) = spawn().await;
    chat.push_user_message("existing row".into()).await.unwrap();
    if seed_v4 {
        chat.append_agent_message(protocol::AgentMessageDraft {
            message_id: "seed-msg".into(),
            sender_session_id: "sess-seed".into(),
            sender_path: "/root/seed".into(),
            recipient_session_id: "sess-root".into(),
            recipient_path: "/root".into(),
            kind: protocol::AgentMessageKind::TurnResult,
            turn_id: Some("seed-turn".into()),
            status: Some(protocol::AgentTurnStatus::Completed),
            body: "seed".into(),
            background_tasks: None,
            truncated: false,
        })
        .await
        .unwrap();
    }
    chat.shutdown_history().await.unwrap();
    let mut history = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    serde_json::to_writer(&mut history, &ConversationItem::user("unterminated row")).unwrap();
    history.sync_all().unwrap();
    drop(history);
    let prefix = std::fs::read(&path).unwrap();
    (dir, path, prefix)
}

#[tokio::test]
async fn client_append_after_a_complete_row_without_newline_replays_both_rows() {
    let (_dir, path, prefix) = valid_unterminated_tail().await;
    let writer = reload(&path).await;
    let store = ClientContentStore::open(&path).unwrap();
    let prepared = store
        .publish_ready(store.stage(blocks("new client row")).await.unwrap())
        .await
        .unwrap();
    let meta = protocol::ClientMessageMeta {
        message_id: "tail-replay-probe".into(),
        content_ref: prepared.content_ref().clone(),
        history_epoch: 0,
    };
    let receipt = writer
        .append_client_user(user_item("new client row"), prepared, meta)
        .await;
    assert!(
        receipt.is_ok(),
        "client append did not return a successful receipt"
    );
    writer.shutdown_history().await.unwrap();
    let reloaded = reload(&path).await;
    let items = reloaded.items().await.unwrap();
    assert!(
        items
            .iter()
            .any(|item| matches!(item, ConversationItem::User(user) if
                user.content == "new client row" && user.client_message.is_some())),
        "the accepted user did not replay"
    );
    assert!(items
        .iter()
        .any(|item| matches!(item, ConversationItem::User(user) if
                user.content == "unterminated row")));
    let raw = std::fs::read(&path).unwrap();
    assert!(raw.starts_with(&prefix));
    assert_eq!(raw.get(prefix.len()), Some(&b'\n'));
    reloaded.shutdown_history().await.unwrap();
}

#[tokio::test]
async fn short_client_append_does_not_damage_the_preceding_complete_row() {
    let (_dir, path, prefix) = valid_unterminated_tail().await;
    let writer = reload(&path).await;
    let store = ClientContentStore::open(&path).unwrap();
    let prepared = store
        .publish_ready(store.stage(blocks("interrupted client row")).await.unwrap())
        .await
        .unwrap();
    let meta = protocol::ClientMessageMeta {
        message_id: "short-tail-probe".into(),
        content_ref: prepared.content_ref().clone(),
        history_epoch: 0,
    };
    chat::persist_fault::fail_short_append_for(path.clone());
    assert_eq!(
        writer
            .append_client_user(user_item("interrupted client row"), prepared, meta)
            .await
            .map(|_| ()),
        Err(chat::PromptInsertError::CommitUnknown),
    );
    writer.shutdown_history().await.unwrap();
    let raw = std::fs::read(&path).unwrap();
    assert!(raw.starts_with(&prefix));
    assert_eq!(raw.get(prefix.len()), Some(&b'\n'));
    let reopened = reload(&path).await;
    let items = reopened.items().await.unwrap();
    assert!(items.iter().any(|item| matches!(item,
        ConversationItem::User(user) if user.content == "unterminated row")));
    assert!(!items.iter().any(|item| matches!(item,
        ConversationItem::User(user) if user.content == "interrupted client row")));
    reopened.shutdown_history().await.unwrap();
}

#[tokio::test]
async fn paid_and_native_appends_keep_a_complete_unterminated_row() {
    for native in [false, true] {
        let (_dir, path, prefix) = valid_unterminated_tail_impl(!native).await;
        let budget = protocol::ContentBudget::new(32, 256 * 1024);
        let writer = ChatStateHandle::load_with_environment_budget(
            path.clone(),
            "sys".into(),
            None,
            Some(budget.clone()),
        )
        .await
        .unwrap();
        if native {
            let mut request = writer
                .prepare_native_assistant("native append after tail", &budget)
                .unwrap();
            let receipt = request.resume().await.unwrap();
            assert_eq!(receipt.byte_offset, prefix.len() as u64);
        } else {
            let workspace =
                protocol::ContentWorkspace::reserve_with_items(&budget, 1, 16 * 1024).unwrap();
            let message = "paid append after tail";
            let content = workspace.take(1, 512).unwrap();
            writer
                .append_agent_message_owned(protocol::AgentMessagePayload {
                    draft: protocol::AgentMessageDraft {
                        message_id: "msg-probe".into(),
                        sender_session_id: "sess-probe".into(),
                        sender_path: "/root/agent-probe".into(),
                        recipient_session_id: "sess-root".into(),
                        recipient_path: "/root".into(),
                        kind: protocol::AgentMessageKind::TurnResult,
                        turn_id: Some("submission-probe".into()),
                        status: Some(protocol::AgentTurnStatus::Completed),
                        body: message.into(),
                        background_tasks: None,
                        truncated: false,
                    },
                    content: Some(content),
                    workspace: Some(workspace),
                })
                .await
                .unwrap();
        }
        writer
            .push_user_message("ordinary append after owned append".into())
            .await
            .unwrap();
        writer.shutdown_history().await.unwrap();
        drop(writer);
        assert_eq!(budget.snapshot().bytes, 0);
        let raw = std::fs::read(&path).unwrap();
        assert!(raw.starts_with(&prefix));
        let suffix = &raw[prefix.len()..];
        assert_eq!(suffix.first(), Some(&b'\n'));
        assert!(!suffix.windows(2).any(|bytes| bytes == b"\n\n"));

        let reopened = reload(&path).await;
        let items = reopened.items().await.unwrap();
        assert!(items.iter().any(|item| matches!(item,
            ConversationItem::User(user) if user.content == "unterminated row")));
        let appended = items.iter().any(|item| match item {
            ConversationItem::Assistant(item) if native => {
                item.content == "native append after tail"
            }
            ConversationItem::AgentMessage(item) if !native => {
                item.body == "paid append after tail"
            }
            _ => false,
        });
        assert!(appended, "an owned row was lost on replay");
        reopened.shutdown_history().await.unwrap();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn sweep_does_not_follow_symlinked_client_dir() {
    let (dir, path, chat) = spawn().await;
    let store = ClientContentStore::open(&path).unwrap();
    let staged = store.stage(blocks("outside")).await.unwrap();
    let prepared = store.publish_ready(staged).await.unwrap();
    let content_path = store.resolve(prepared.content_ref()).unwrap();
    let client_dir = content_path.parent().unwrap().to_path_buf();
    let file_name = content_path.file_name().unwrap().to_os_string();
    drop(prepared);
    chat.shutdown_history().await.unwrap();
    drop(chat);

    let outside = dir.path().join("outside-client");
    std::fs::create_dir(&outside).unwrap();
    let secret = outside.join(file_name);
    std::fs::rename(&content_path, &secret).unwrap();
    std::fs::remove_dir(&client_dir).unwrap();
    std::os::unix::fs::symlink(&outside, &client_dir).unwrap();

    let load_error = ChatStateHandle::load(path.clone(), "sys".into())
        .await
        .err()
        .map(|error| error.to_string());
    assert!(
        secret.exists(),
        "swept sidecar by following a symlinked client directory: {load_error:?}"
    );
    assert!(std::fs::symlink_metadata(&client_dir)
        .unwrap()
        .file_type()
        .is_symlink());
}

#[tokio::test]
async fn client_user_repairs_open_tool_call_before_append() {
    let (_dir, path, chat) = spawn().await;
    chat.push_item(ConversationItem::assistant(
        "calling",
        vec![protocol::ToolCall {
            id: "call-1".into(),
            name: "demo".into(),
            arguments: "{}".into(),
        }],
    ))
    .await
    .unwrap();
    let store = ClientContentStore::open(&path).unwrap();
    let staged = store.stage(blocks("after-tool")).await.unwrap();
    let prepared = store.publish_ready(staged).await.unwrap();
    let meta = protocol::ClientMessageMeta {
        message_id: "msg-after-tool".into(),
        content_ref: prepared.content_ref().clone(),
        history_epoch: 0,
    };
    chat.append_client_user(user_item("after-tool"), prepared, meta)
        .await
        .unwrap();
    let items = chat.items().await.unwrap();
    assert!(
        !open_tool_call_followed_by_user(&items),
        "client user appended onto an open tool call: {items:?}"
    );
    let repaired = items.iter().position(|item| {
        matches!(
            item,
            ConversationItem::ToolResult(result)
                if result.tool_call_id == "call-1" && result.content == protocol::INTERRUPTED_TOOL_RESULT
        )
    });
    let user_at = items.iter().position(|item| {
        matches!(
            item,
            ConversationItem::User(user)
                if user.content == "after-tool"
                    && user
                        .client_message
                        .as_ref()
                        .is_some_and(|meta| meta.message_id == "msg-after-tool")
        )
    });
    let (Some(repaired), Some(user_at)) = (repaired, user_at) else {
        panic!("missing repair or client user: {items:?}");
    };
    assert!(repaired < user_at, "repair must precede the client user");
}

#[tokio::test]
async fn uncommitted_tool_repair_does_not_append_client_user() {
    let (_dir, path, chat) = spawn().await;
    chat.push_item(ConversationItem::assistant(
        "calling",
        vec![protocol::ToolCall {
            id: "call-2".into(),
            name: "demo".into(),
            arguments: "{}".into(),
        }],
    ))
    .await
    .unwrap();
    let store = ClientContentStore::open(&path).unwrap();
    let staged = store.stage(blocks("should-not-land")).await.unwrap();
    let prepared = store.publish_ready(staged).await.unwrap();
    let content_path = store.resolve(prepared.content_ref()).unwrap();
    let meta = protocol::ClientMessageMeta {
        message_id: "msg-repair-uncommitted".into(),
        content_ref: prepared.content_ref().clone(),
        history_epoch: 0,
    };
    chat::persist_fault::fail_atomic_replace_for(path.clone());
    let rejected = chat
        .append_client_user(user_item("should-not-land"), prepared, meta)
        .await
        .unwrap_err();
    assert_eq!(rejected, chat::PromptInsertError::NotInserted);
    assert!(
        !content_path.exists(),
        "proved-uncommitted repair must reclaim the unreferenced sidecar"
    );
    assert!(chat.items().await.is_err(), "session stays failed");
    chat.shutdown_history().await.unwrap();
    drop(chat);
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(
        !raw.contains("should-not-land"),
        "client user appended onto an open tool call: {raw}"
    );
    assert!(!raw.contains("msg-repair-uncommitted"));
}

#[tokio::test]
async fn reopen_after_rewrite_failure_reports_unwritten_client_user() {
    let (_dir, path, chat) = spawn().await;
    chat.push_item(ConversationItem::assistant(
        "calling",
        vec![protocol::ToolCall {
            id: "call-3".into(),
            name: "demo".into(),
            arguments: "{}".into(),
        }],
    ))
    .await
    .unwrap();
    let store = ClientContentStore::open(&path).unwrap();
    let staged = store.stage(blocks("reopen-unwritten")).await.unwrap();
    let prepared = store.publish_ready(staged).await.unwrap();
    let content_path = store.resolve(prepared.content_ref()).unwrap();
    let meta = protocol::ClientMessageMeta {
        message_id: "msg-reopen-unwritten".into(),
        content_ref: prepared.content_ref().clone(),
        history_epoch: 0,
    };
    // rewrite() consumes the first fault after the replace commits.
    // The second makes recover's reopen_file_writer fail before the user append.
    chat::persist_fault::fail_reopen_after_rewrite_for(path.clone());
    chat::persist_fault::fail_reopen_after_rewrite_for(path.clone());
    let rejected = chat
        .append_client_user(user_item("reopen-unwritten"), prepared, meta)
        .await
        .unwrap_err();
    assert_eq!(
        rejected,
        chat::PromptInsertError::NotInserted,
        "CommitUnknown after a proved-unwritten user when reopen fails, got {rejected:?}"
    );
    assert!(
        !content_path.exists(),
        "unreferenced sidecar must be reclaimed when reopen fails after a committed repair"
    );
    assert!(chat.items().await.is_err(), "session stays failed");
    chat.shutdown_history().await.unwrap();
    drop(chat);
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(!raw.contains("reopen-unwritten"), "{raw}");
    assert!(!raw.contains("msg-reopen-unwritten"), "{raw}");
    assert!(
        raw.contains("interrupted"),
        "committed tool repair must remain after reopen fails, got {raw}"
    );
}

#[tokio::test]
async fn load_rewrite_keeps_unparsed_terminated_line() {
    let (dir, path, chat) = spawn().await;
    let store = ClientContentStore::open(&path).unwrap();
    let staged = store.stage(blocks("only-on-bad-line")).await.unwrap();
    let prepared = store.publish_ready(staged).await.unwrap();
    let content_path = store.resolve(prepared.content_ref()).unwrap();
    let name = prepared.content_ref().relative_path.clone();
    drop(prepared);
    chat.shutdown_history().await.unwrap();
    drop(chat);

    let mut raw = std::fs::read(&path).unwrap();
    assert!(
        raw.ends_with(b"\n"),
        "fixture must be a newline-terminated transcript"
    );
    let marker = format!("{{not-json {name}");
    raw.extend_from_slice(format!("{marker}\n").as_bytes());
    std::fs::write(&path, &raw).unwrap();

    let first = ChatStateHandle::load(path.clone(), "sys-rewritten".into())
        .await
        .unwrap();
    assert!(
        content_path.exists(),
        "first load swept a sidecar that only a skipped line references"
    );
    drop(first);

    let load_error = ChatStateHandle::load(path.clone(), "sys-rewritten".into())
        .await
        .err()
        .map(|error| error.to_string());
    assert!(
        content_path.exists(),
        "next load sweeps a sidecar after a rewrite dropped the bad line: {load_error:?}"
    );
    let kept = std::fs::read_to_string(&path).unwrap();
    assert!(
        kept.contains(&marker),
        "next load no longer sees the skipped line: {kept}"
    );
    drop(dir);
}

#[tokio::test]
async fn sample_commit_keeps_unparsed_terminated_line() {
    let (dir, path, chat) = spawn().await;
    chat.push_user_message("ask".into()).await.unwrap();
    chat.shutdown_history().await.unwrap();
    drop(chat);

    let store = ClientContentStore::open(&path).unwrap();
    let staged = store.stage(blocks("only-on-bad-line")).await.unwrap();
    let prepared = store.publish_ready(staged).await.unwrap();
    let content_path = store.resolve(prepared.content_ref()).unwrap();
    let name = prepared.content_ref().relative_path.clone();
    drop(prepared);

    let mut raw = std::fs::read(&path).unwrap();
    assert!(
        raw.ends_with(b"\n"),
        "fixture must be a newline-terminated transcript"
    );
    let marker = format!("{{not-json {name}");
    raw.extend_from_slice(format!("{marker}\n").as_bytes());
    std::fs::write(&path, &raw).unwrap();

    let loaded = ChatStateHandle::load(path.clone(), "sys".into())
        .await
        .unwrap();
    assert!(
        content_path.exists(),
        "load swept a sidecar that only a skipped line references"
    );
    let after_load = std::fs::read_to_string(&path).unwrap();
    assert!(
        after_load.contains(&marker),
        "load dropped the skipped line: {after_load}"
    );

    let built = loaded
        .build_request(
            Vec::new(),
            ProviderScope::new(ApiBackend::ChatCompletions, "test", "gpt-5"),
        )
        .await
        .unwrap();
    loaded
        .commit_sample(
            built.anchor,
            vec![ConversationItem::assistant("reply", Vec::new())],
            TokenUsage {
                total_tokens: Some(10),
                completeness: UsageCompleteness::Complete,
                ..TokenUsage::default()
            },
            "",
        )
        .await
        .unwrap();
    loaded.shutdown_history().await.unwrap();
    drop(loaded);

    let load_error = ChatStateHandle::load(path.clone(), "sys".into())
        .await
        .err()
        .map(|error| error.to_string());
    assert!(
        content_path.exists(),
        "next load sweeps a sidecar after a rewrite dropped the bad line: {load_error:?}"
    );
    let kept = std::fs::read_to_string(&path).unwrap();
    assert!(
        kept.contains(&marker),
        "next load no longer sees the skipped line: {kept}"
    );
    assert!(kept.contains("reply"), "sample commit did not land: {kept}");
    drop(dir);
}

fn open_tool_call_followed_by_user(items: &[ConversationItem]) -> bool {
    items.windows(2).any(|pair| {
        matches!(pair[0], ConversationItem::Assistant(ref assistant) if !assistant.tool_calls.is_empty())
            && matches!(pair[1], ConversationItem::User(_))
    })
}

// This fixture exercises a real actor rejection and real unlink failure. The
// directory substitution is confined to this test's temporary session.
#[cfg(unix)]
#[tokio::test]
async fn rejected_prompt_reports_image_cleanup_failure() {
    for fail_image_cleanup in [false, true] {
        let (_dir, path, chat) = spawn().await;
        let content_store = ClientContentStore::open(&path).unwrap();
        let staged_content = content_store.stage(blocks("cleanup-probe")).await.unwrap();
        let image_store = std::sync::Arc::new(chat::SessionImageStore::open(&path).unwrap());
        let cleanup_budget = protocol::ContentBudget::new(1, 32 * 1024);
        let mut images =
            chat::StagedImages::new(image_store).with_cleanup_budget(cleanup_budget.clone());
        // SessionImageStore persists a fitted image; the bytes are not decoded by it.
        let fitted = protocol::FittedImage {
            bytes: b"isolated-image-content".to_vec(),
            mime: "image/png",
            width: 1,
            height: 1,
            decoded_width: 1,
            decoded_height: 1,
        };
        let before = images.store(&fitted).unwrap();
        let image_path = images.store(&fitted).unwrap();
        let after = images.store(&fitted).unwrap();
        assert_eq!(std::fs::read(&image_path).unwrap(), fitted.bytes);
        let prepared = content_store
            .publish_ready(staged_content)
            .await
            .unwrap()
            .with_images(Some(images));
        let sidecar = content_store.resolve(prepared.content_ref()).unwrap();
        assert!(sidecar.is_file());
        let original_sidecar = std::fs::read(&sidecar).unwrap();
        let meta = protocol::ClientMessageMeta {
            message_id: "cleanup-probe".into(),
            content_ref: prepared.content_ref().clone(),
            history_epoch: 0,
        };
        let retained = path.with_extension("retained-image");
        if fail_image_cleanup {
            // unlinkat(..., 0) cannot unlink this directory, even as root. Keep
            // the real bytes nearby so the error cannot be dismissed as cleanup.
            std::fs::rename(&image_path, &retained).unwrap();
            std::fs::create_dir(&image_path).unwrap();
            std::fs::write(image_path.join("sentinel"), b"not-removed").unwrap();
        }
        chat::client_insert_fault::arm(&path, InsertPoint::Append);
        let result = chat
            .append_client_user(user_item("cleanup-probe"), prepared, meta)
            .await
            .unwrap_err();
        assert!(!chat
            .items()
            .await
            .unwrap()
            .iter()
            .any(|item| matches!(item, ConversationItem::User(_))));
        assert!(!before.exists());
        assert!(!after.exists());
        if fail_image_cleanup {
            assert_eq!(std::fs::read(&retained).unwrap(), fitted.bytes);
            assert_eq!(
                std::fs::read(image_path.join("sentinel")).unwrap(),
                b"not-removed"
            );
            // Cleanup may remove the unreferenced sidecar or retain it intact
            // for recovery; neither state proves that the image was removed.
            match std::fs::read(&sidecar) {
                Ok(bytes) => assert_eq!(bytes, original_sidecar),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => panic!("cannot determine sidecar state: {error}"),
            }
            assert_eq!(
                result,
                chat::PromptInsertError::NotInsertedCleanupUnconfirmed,
                "unconfirmed image cleanup must not be reported as NotInserted"
            );
        } else {
            assert_eq!(result, chat::PromptInsertError::NotInserted);
            assert!(!image_path.exists());
            assert!(!sidecar.exists());
        }
        assert_eq!(cleanup_budget.snapshot().bytes != 0, fail_image_cleanup);
        chat.shutdown_history().await.unwrap();
        drop(chat);
        if fail_image_cleanup {
            assert!(matches!(
                ChatStateHandle::load(path.clone(), "sys".into()).await,
                Err(chat::ChatError::Io(ref error))
                    if error.to_string() == "image cleanup unconfirmed"
            ));
            assert_eq!(
                std::fs::read(image_path.join("sentinel")).unwrap(),
                b"not-removed"
            );
            assert_ne!(cleanup_budget.snapshot().bytes, 0);
            std::fs::remove_file(image_path.join("sentinel")).unwrap();
            std::fs::remove_dir(&image_path).unwrap();
            std::fs::rename(&retained, &image_path).unwrap();
            let reloaded = reload(&path).await;
            assert!(!image_path.exists());
            assert_eq!(cleanup_budget.snapshot().bytes, 0);
            reloaded.shutdown_history().await.unwrap();
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn rejected_image_owner_survives_lost_receipt_and_writer_shutdown() {
    use std::{future::Future, task::Poll, time::Duration};

    struct ReleaseOnDrop(chat::client_insert_fault::PrefixPause);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            self.0.release();
        }
    }

    let (_dir, path, chat) = spawn().await;
    let content = ClientContentStore::open(&path).unwrap();
    let first = content
        .publish_ready(content.stage(blocks("first")).await.unwrap())
        .await
        .unwrap();
    let first_meta = protocol::ClientMessageMeta {
        message_id: "first".into(),
        content_ref: first.content_ref().clone(),
        history_epoch: 0,
    };
    let budget = protocol::ContentBudget::new(1, 32 * 1024);
    let image_store = std::sync::Arc::new(chat::SessionImageStore::open(&path).unwrap());
    let mut images = chat::StagedImages::new(image_store).with_cleanup_budget(budget.clone());
    let image = images.store(&cleanup_image_fixture()).unwrap();
    let remaining_link = path.with_extension("retained-image");
    std::fs::hard_link(&image, &remaining_link).unwrap();
    let rejected = content
        .publish_ready(content.stage(blocks("rejected")).await.unwrap())
        .await
        .unwrap()
        .with_images(Some(images));
    let rejected_meta = protocol::ClientMessageMeta {
        message_id: "rejected".into(),
        content_ref: rejected.content_ref().clone(),
        history_epoch: 0,
    };
    let pause = ReleaseOnDrop(chat::client_insert_fault::arm_prefix_pause(&path));
    let writer = chat.clone();
    let first = tokio::spawn(async move {
        writer
            .append_client_user(user_item("first"), first, first_meta)
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), pause.0.wait_entered())
        .await
        .unwrap();
    chat::client_insert_fault::arm(&path, InsertPoint::Append);
    {
        let mut attempt =
            std::pin::pin!(chat.append_client_user(user_item("rejected"), rejected, rejected_meta));
        std::future::poll_fn(|cx| {
            // The first poll sends the command to the paused writer.
            assert!(attempt.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
    }
    pause.0.release();
    first.await.unwrap().unwrap();
    chat.shutdown_history().await.unwrap();
    drop(chat);

    assert!(!image.exists());
    assert!(remaining_link.is_file());
    assert_ne!(budget.snapshot().bytes, 0);
    let budget_lifetime = std::sync::Arc::downgrade(&budget);
    drop(budget);
    assert!(budget_lifetime.upgrade().is_some());
    assert!(matches!(
        ChatStateHandle::load(path.clone(), "sys".into()).await,
        Err(chat::ChatError::Io(ref error)) if error.to_string() == "image cleanup unconfirmed"
    ));
    std::fs::remove_file(remaining_link).unwrap();
    let reloaded = reload(&path).await;
    assert_eq!(
        user_message_id(&reloaded.items().await.unwrap()).as_deref(),
        Some("first")
    );
    assert!(budget_lifetime.upgrade().is_none());
    reloaded.shutdown_history().await.unwrap();
}

fn cleanup_image_fixture() -> protocol::FittedImage {
    protocol::FittedImage {
        bytes: b"retained-image-fixture".to_vec(),
        mime: "image/png",
        width: 1,
        height: 1,
        decoded_width: 1,
        decoded_height: 1,
    }
}

#[cfg(unix)]
#[tokio::test]
async fn stale_image_preparation_cannot_stage_after_successful_reload() {
    let (_dir, path, chat) = spawn().await;
    let old_store = chat.image_store().unwrap();
    let budget = protocol::ContentBudget::new(1, 4096);
    let mut old_images = chat::StagedImages::new(old_store).with_cleanup_budget(budget.clone());
    chat.shutdown_history().await.unwrap();

    let reloaded = reload(&path).await;
    assert!(old_images.store(&cleanup_image_fixture()).is_err());
    assert_eq!(budget.snapshot().bytes, 0);
    assert!(std::fs::read_dir(chat::image_dir_for(&path))
        .unwrap()
        .next()
        .is_none());
    reloaded.shutdown_history().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn staged_image_hands_off_recovery_before_reopen_gets_the_writer_lease() {
    let (dir, path, chat) = spawn().await;
    let store = chat.image_store().unwrap();
    let budget = protocol::ContentBudget::new(1, 4096);
    let mut images = chat::StagedImages::new(store).with_cleanup_budget(budget.clone());
    let image = images.store(&cleanup_image_fixture()).unwrap();
    let retained = dir.path().join("retained-image");
    std::fs::hard_link(&image, &retained).unwrap();

    chat.shutdown_history().await.unwrap();
    assert!(matches!(
        ChatStateHandle::load(path.clone(), "sys".into()).await,
        Err(chat::ChatError::WriterActive)
    ));
    assert!(images.store(&cleanup_image_fixture()).is_err());
    assert!(images.reclaim().is_err());
    assert!(!image.exists());
    assert_ne!(budget.snapshot().bytes, 0);
    assert!(matches!(
        ChatStateHandle::load(path.clone(), "sys".into()).await,
        Err(chat::ChatError::Io(error)) if error.to_string() == "image cleanup unconfirmed"
    ));
    std::fs::remove_file(retained).unwrap();
    let reloaded = reload(&path).await;
    assert_eq!(budget.snapshot().bytes, 0);
    reloaded.shutdown_history().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn committed_image_does_not_keep_a_closed_writer_lease() {
    let (_dir, path, chat) = spawn().await;
    let image_store = chat.image_store().unwrap();
    let budget = protocol::ContentBudget::new(1, 4096);
    let mut images =
        chat::StagedImages::new(image_store.clone()).with_cleanup_budget(budget.clone());
    let image = images.store(&cleanup_image_fixture()).unwrap();
    let sidecars = ClientContentStore::open(&path).unwrap();
    let prepared = sidecars
        .publish_ready(sidecars.stage(blocks("committed")).await.unwrap())
        .await
        .unwrap()
        .with_images(Some(images));
    let meta = protocol::ClientMessageMeta {
        message_id: "committed".into(),
        content_ref: prepared.content_ref().clone(),
        history_epoch: 0,
    };
    chat.append_client_user(user_item("committed"), prepared, meta)
        .await
        .unwrap();
    assert_eq!(budget.snapshot().bytes, 0);
    chat.shutdown_history().await.unwrap();

    let reloaded = reload(&path).await;
    assert!(image.is_file());
    assert_eq!(
        user_message_id(&reloaded.items().await.unwrap()).as_deref(),
        Some("committed")
    );
    drop(image_store);
    reloaded.shutdown_history().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn live_delete_leaves_a_staged_image_and_transcript_untouched() {
    let (_dir, path, chat) = spawn().await;
    let budget = protocol::ContentBudget::new(1, 4096);
    let mut images =
        chat::StagedImages::new(chat.image_store().unwrap()).with_cleanup_budget(budget.clone());
    let image = images.store(&cleanup_image_fixture()).unwrap();

    assert!(matches!(
        chat.delete().await,
        Err(chat::ChatError::ConcurrentMutation)
    ));
    assert!(path.is_file());
    assert_eq!(
        std::fs::read(&image).unwrap(),
        cleanup_image_fixture().bytes
    );
    assert!(chat.items().await.is_ok());
    images.reclaim().unwrap();
    assert_eq!(budget.snapshot().bytes, 0);
    chat.delete().await.unwrap();
    assert!(!path.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn prepared_delete_orders_image_admission_and_rejects_stale_staging() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(format!("{}.jsonl", uuid::Uuid::now_v7()));
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    let store = chat.image_store().unwrap();
    let budget = protocol::ContentBudget::new(1, 4096);
    let mut images = chat::StagedImages::new(store.clone()).with_cleanup_budget(budget.clone());
    let image = images.store(&cleanup_image_fixture()).unwrap();

    assert!(matches!(
        chat.prepare_delete().await,
        Err(chat::ChatError::ConcurrentMutation)
    ));
    assert!(!chat::session_deletion_pending(&path));
    assert!(image.is_file());
    images.reclaim().unwrap();
    let mut delete = chat.prepare_delete().await.unwrap();
    assert!(chat::session_deletion_pending(&path));
    drop(chat.prepare_delete().await.unwrap());
    let mut old_images = chat::StagedImages::new(store).with_cleanup_budget(budget.clone());
    assert!(old_images.store(&cleanup_image_fixture()).is_err());
    assert_eq!(budget.snapshot().bytes, 0);
    chat.shutdown_history().await.unwrap();
    delete.finish().await.unwrap();
    assert!(!path.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn failed_delete_preparation_reopens_image_admission() {
    // The normal history fixture has no UUID. The durable delete intent must
    // reject it after taking admission, and that failure must reopen staging.
    let (_dir, path, chat) = spawn().await;
    let store = chat.image_store().unwrap();

    assert!(matches!(
        chat.prepare_delete().await,
        Err(chat::ChatError::PersistenceFailed(_))
    ));
    assert!(!chat::session_deletion_pending(&path));
    let budget = protocol::ContentBudget::new(1, 4096);
    let mut images = chat::StagedImages::new(store).with_cleanup_budget(budget);
    let image = images.store(&cleanup_image_fixture()).unwrap();
    assert!(image.is_file());
    images.reclaim().unwrap();
    chat.shutdown_history().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn rewind_blocked_live_delete_leaves_history_for_a_new_writer() {
    use std::time::Duration;

    let (_dir, path, chat) = spawn().await;
    let old_store = chat.image_store().unwrap();
    let content = std::fs::read(&path).unwrap();
    let rewind = chat
        .prepare_rewind(chat.items().await.unwrap().to_vec(), "rewind".into())
        .await
        .unwrap();

    assert!(matches!(
        chat.delete().await,
        Err(chat::ChatError::PersistenceFailed(ref message)) if message == "rewind in progress"
    ));
    assert_eq!(std::fs::read(&path).unwrap(), content);
    assert!(matches!(
        chat.items().await,
        Err(chat::ChatError::ActorClosed)
    ));
    drop(rewind);
    drop(chat);
    let reopened = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match ChatStateHandle::load(path.clone(), "sys".into()).await {
                Err(chat::ChatError::WriterActive) => tokio::task::yield_now().await,
                result => break result,
            }
        }
    })
    .await
    .unwrap()
    .unwrap();
    let budget = protocol::ContentBudget::new(1, 4096);
    let mut stale = chat::StagedImages::new(old_store).with_cleanup_budget(budget.clone());
    assert!(stale.store(&cleanup_image_fixture()).is_err());
    let mut images =
        chat::StagedImages::new(reopened.image_store().unwrap()).with_cleanup_budget(budget);
    assert!(images.store(&cleanup_image_fixture()).unwrap().is_file());
    images.reclaim().unwrap();
    reopened.delete().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn dropping_unpolled_append_keeps_a_failed_image_cleanup_funded() {
    let (_dir, path, chat) = spawn().await;
    let content = ClientContentStore::open(&path).unwrap();
    let budget = protocol::ContentBudget::new(1, 32 * 1024);
    let image_store = std::sync::Arc::new(chat::SessionImageStore::open(&path).unwrap());
    let mut images = chat::StagedImages::new(image_store).with_cleanup_budget(budget.clone());
    let image = images.store(&cleanup_image_fixture()).unwrap();
    let original_link = path.with_extension("retained-image");
    std::fs::hard_link(&image, &original_link).unwrap();
    let prepared = content
        .publish_ready(content.stage(blocks("unsubmitted")).await.unwrap())
        .await
        .unwrap()
        .with_images(Some(images));
    let meta = protocol::ClientMessageMeta {
        message_id: "unsubmitted".into(),
        content_ref: prepared.content_ref().clone(),
        history_epoch: 0,
    };

    drop(chat.append_client_user(user_item("unsubmitted"), prepared, meta));
    assert!(!image.exists());
    assert!(original_link.exists());
    assert_ne!(budget.snapshot().bytes, 0);
    chat.shutdown_history().await.unwrap();
    drop(chat);

    std::fs::remove_file(original_link).unwrap();
    let reopened = reload(&path).await;
    assert!(user_message_id(&reopened.items().await.unwrap()).is_none());
    assert_eq!(budget.snapshot().bytes, 0);
    reopened.shutdown_history().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn deleting_a_session_settles_only_unlinked_image_owners() {
    let (dir, path, chat) = spawn().await;
    let image_store = std::sync::Arc::new(chat::SessionImageStore::open(&path).unwrap());
    let local_budget = protocol::ContentBudget::new(1, 32 * 1024);
    let outside_budget = protocol::ContentBudget::new(1, 32 * 1024);
    let mut local =
        chat::StagedImages::new(image_store.clone()).with_cleanup_budget(local_budget.clone());
    let mut outside =
        chat::StagedImages::new(image_store).with_cleanup_budget(outside_budget.clone());
    let fixture = cleanup_image_fixture();
    let local_path = local.store(&fixture).unwrap();
    let outside_path = outside.store(&fixture).unwrap();
    let local_alias = local_path.with_extension("retained");
    let outside_alias = dir.path().join("outside-image");
    std::fs::hard_link(&local_path, &local_alias).unwrap();
    std::fs::hard_link(&outside_path, &outside_alias).unwrap();
    assert!(local.reclaim().is_err());
    assert!(outside.reclaim().is_err());
    assert_ne!(local_budget.snapshot().bytes, 0);
    assert_ne!(outside_budget.snapshot().bytes, 0);

    chat.delete().await.unwrap();
    drop(chat);
    assert!(!path.exists());
    assert!(!local_alias.exists());
    assert_eq!(local_budget.snapshot().bytes, 0);
    assert_eq!(std::fs::read(&outside_alias).unwrap(), fixture.bytes);
    assert_ne!(outside_budget.snapshot().bytes, 0);

    std::fs::remove_file(outside_alias).unwrap();
    chat::remove_session_artifacts(&path).await.unwrap();
    assert_eq!(outside_budget.snapshot().bytes, 0);
}

#[cfg(unix)]
#[tokio::test]
async fn deleting_a_session_settles_unlinked_descendant_image_owners() {
    let (dir, path, chat) = spawn().await;
    let child_dir = dir.path().join("subagents").join(path.file_stem().unwrap());
    std::fs::create_dir_all(&child_dir).unwrap();
    let child_session = child_dir.join("child.jsonl");
    let child_store = std::sync::Arc::new(chat::SessionImageStore::open(&child_session).unwrap());
    let child_budget = protocol::ContentBudget::new(1, 32 * 1024);
    let mut child = chat::StagedImages::new(child_store).with_cleanup_budget(child_budget.clone());
    let image = child.store(&cleanup_image_fixture()).unwrap();
    let alias = image.with_extension("retained");
    std::fs::hard_link(&image, &alias).unwrap();
    assert!(child.reclaim().is_err());
    assert_ne!(child_budget.snapshot().bytes, 0);

    chat.delete().await.unwrap();
    assert!(!alias.exists());
    assert_eq!(child_budget.snapshot().bytes, 0);
}

#[cfg(unix)]
#[tokio::test]
async fn root_delete_error_settles_child_images_already_unlinked() {
    let (dir, path, chat) = spawn().await;
    let child_dir = dir.path().join("subagents").join(path.file_stem().unwrap());
    std::fs::create_dir_all(&child_dir).unwrap();
    let child_session = child_dir.join("child.jsonl");
    let child_store = std::sync::Arc::new(chat::SessionImageStore::open(&child_session).unwrap());
    let child_budget = protocol::ContentBudget::new(1, 32 * 1024);
    let mut child = chat::StagedImages::new(child_store).with_cleanup_budget(child_budget.clone());
    let image = child.store(&cleanup_image_fixture()).unwrap();
    let alias = image.with_extension("retained");
    std::fs::hard_link(&image, &alias).unwrap();
    assert!(child.reclaim().is_err());
    assert_ne!(child_budget.snapshot().bytes, 0);
    let invalid_root_image_dir = chat::image_dir_for(&path);
    std::fs::write(&invalid_root_image_dir, b"not an image directory").unwrap();

    assert!(matches!(
        chat.delete().await,
        Err(chat::ChatError::Io(error)) if error.kind() == std::io::ErrorKind::InvalidInput
    ));
    assert_eq!(
        std::fs::read(invalid_root_image_dir).unwrap(),
        b"not an image directory"
    );
    assert!(!alias.exists());
    assert_eq!(child_budget.snapshot().bytes, 0);
}

#[cfg(unix)]
#[tokio::test]
async fn later_sidecar_delete_error_settles_root_images_already_unlinked() {
    let (_dir, path, chat) = spawn().await;
    let image_store = std::sync::Arc::new(chat::SessionImageStore::open(&path).unwrap());
    let budget = protocol::ContentBudget::new(1, 32 * 1024);
    let mut images = chat::StagedImages::new(image_store).with_cleanup_budget(budget.clone());
    let image = images.store(&cleanup_image_fixture()).unwrap();
    let alias = image.with_extension("retained");
    std::fs::hard_link(&image, &alias).unwrap();
    assert!(images.reclaim().is_err());
    assert_ne!(budget.snapshot().bytes, 0);
    let content = ClientContentStore::open(&path).unwrap();
    let prepared = content
        .publish_ready(content.stage(blocks("unreferenced")).await.unwrap())
        .await
        .unwrap();
    let sidecar = content.resolve(prepared.content_ref()).unwrap();
    drop(prepared);
    chat::persist_fault::fail_remove_for(sidecar.clone());

    assert!(matches!(
        chat.delete().await,
        Err(chat::ChatError::Io(error)) if error.to_string() == "injected remove failure"
    ));
    assert!(sidecar.is_file());
    assert!(!alias.exists());
    assert_eq!(budget.snapshot().bytes, 0);
}

/// Child process for the sidecar publication crash-window regression.
#[test]
#[ignore = "launched by the parent crash-window test"]
fn sidecar_publication_crash_child() {
    let session = std::path::PathBuf::from(
        std::env::var_os("ACP_SIDECAR_CRASH_SESSION").expect("child session path"),
    );
    let ready = std::path::PathBuf::from(
        std::env::var_os("ACP_SIDECAR_CRASH_READY").expect("child readiness path"),
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let chat = ChatStateHandle::spawn(session.clone(), "sys".into())
            .await
            .unwrap();
        let store = ClientContentStore::open(&session).unwrap();

        let committed = store
            .publish_ready(store.stage(blocks("committed")).await.unwrap())
            .await
            .unwrap();
        let meta = protocol::ClientMessageMeta {
            message_id: "committed-message".into(),
            content_ref: committed.content_ref().clone(),
            history_epoch: 0,
        };
        chat.append_client_user(user_item("committed"), committed, meta)
            .await
            .unwrap();

        let orphan = store
            .publish_ready(store.stage(blocks("uncommitted")).await.unwrap())
            .await
            .unwrap();
        assert!(store.resolve(orphan.content_ref()).unwrap().is_file());
        // Keep the live writer and the published owner until the parent ends
        // this process. The orphan has never been passed to append_client_user.
        std::fs::write(&ready, b"ready").unwrap();
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    });
}

#[tokio::test]
async fn published_sidecar_is_recovered_after_owner_process_dies() {
    struct ChildGuard(std::process::Child);

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if matches!(self.0.try_wait(), Ok(None)) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let session = directory.path().join("session.jsonl");
    let ready = directory.path().join("ready");
    let mut child = ChildGuard(
        std::process::Command::new(std::env::current_exe().unwrap())
            .arg("client_history::sidecar_publication_crash_child")
            .arg("--exact")
            .arg("--ignored")
            .env("ACP_SIDECAR_CRASH_SESSION", &session)
            .env("ACP_SIDECAR_CRASH_READY", &ready)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !ready.is_file() {
            assert!(
                child.0.try_wait().unwrap().is_none(),
                "child exited before publishing"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("child did not publish the sidecar");

    let store = ClientContentStore::open(&session).unwrap();
    let sidecar_dir = directory.path().join("session.jsonl.client");
    assert_eq!(std::fs::read_dir(&sidecar_dir).unwrap().count(), 2);
    child.0.kill().unwrap();
    let status = child.0.wait().unwrap();
    assert!(!status.success());
    drop(child);

    let chat = tokio::time::timeout(std::time::Duration::from_secs(10), reload(&session))
        .await
        .expect("session did not reload after the child exited");
    let items = chat.items().await.unwrap();
    let users: Vec<_> = items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::User(user) => Some(user),
            _ => None,
        })
        .collect();
    assert_eq!(users.len(), 1);
    let committed = users[0].client_message.as_ref().unwrap();
    assert_eq!(committed.message_id, "committed-message");
    assert_eq!(
        store.load(&committed.content_ref).await.unwrap(),
        blocks("committed")
    );
    assert_eq!(std::fs::read_dir(&sidecar_dir).unwrap().count(), 1);
    chat.shutdown_history().await.unwrap();
}
