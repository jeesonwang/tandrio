//! Client content, stable message identity, and prompt insert receipts.

use chat::{
    client_insert_fault::InsertPoint, ChatStateHandle, ClientContentStore, ProjectionJournal,
};
use protocol::{
    ApiBackend, ConversationItem, ConversationRequest, DisplayKind, DisplayRecord, DisplaySource,
    ExecutionOwner, ProviderScope, ToolChoice, UserItem,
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
        items.clone(),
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
        drop(chat);
        let reloaded = reload(&path).await;
        assert_eq!(
            user_message_id(&reloaded.items().await.unwrap()).as_deref(),
            Some(message_id)
        );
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
