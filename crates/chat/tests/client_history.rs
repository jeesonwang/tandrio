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
        ProviderScope::new(ApiBackend::ChatCompletions, "test", "grok-4"),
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
        let prepared = store.publish_ready(staged).await.unwrap();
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
    std::fs::write(staged.temporary_path(), b"{\"version\":1,\"blocks\":[]}").unwrap();
    let error = match store.publish_ready(staged).await {
        Err(error) => error,
        Ok(_) => panic!("tampered staged bytes were published"),
    };
    assert!(
        error.to_string().contains("hash"),
        "staged bytes must be checked before publish, got {error}"
    );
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
        ProviderScope::new(ApiBackend::ChatCompletions, "test", "grok-4"),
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
                if result.tool_call_id == "call-1" && result.content == "interrupted"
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
            ProviderScope::new(ApiBackend::ChatCompletions, "test", "grok-4"),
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
