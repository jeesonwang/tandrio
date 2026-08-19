use nanobuild_chat::{create_session_file, cwd_hash, ChatStateHandle};
use nanobuild_types::{AssistantItem, ConversationItem, ToolCall, ToolResultItem, ToolSpec};
use sha2::{Digest, Sha256};

#[test]
fn cwd_hash_is_16_hex_of_canonical_sha256() {
    let dir = tempfile::tempdir().unwrap();
    let hash = cwd_hash(dir.path()).unwrap();
    assert_eq!(hash.len(), 16);
    assert!(hash.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')));

    let canon = dir.path().canonicalize().unwrap();
    let digest = Sha256::digest(canon.to_str().unwrap().as_bytes());
    let expected: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    assert_eq!(hash, expected);
}

#[tokio::test]
async fn appends_one_json_object_per_item_and_flushes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    chat.push_user_message("hi".into()).await.unwrap();
    chat.push_assistant(AssistantItem {
        content: "ok".into(),
        tool_calls: vec![],
    })
    .await
    .unwrap();

    let text = std::fs::read_to_string(&path).unwrap();
    let lines: Vec<&str> = text.lines().filter(|line| !line.is_empty()).collect();
    assert_eq!(lines.len(), 3);

    let items: Vec<ConversationItem> = lines
        .iter()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(items[0], ConversationItem::system("sys"));
    assert_eq!(items[1], ConversationItem::user("hi"));
    assert_eq!(items[2], ConversationItem::assistant("ok", Vec::new()));
}

#[tokio::test]
async fn drops_truncated_last_line() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let system = serde_json::to_string(&ConversationItem::system("sys")).unwrap();
    let user = serde_json::to_string(&ConversationItem::user("hi")).unwrap();
    std::fs::write(&path, format!("{system}\n{user}\n{{ \"type\": \"user\"")).unwrap();

    let chat = ChatStateHandle::load(path, "sys".into()).await.unwrap();
    let items = chat.items().await.unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0], ConversationItem::system("sys"));
    assert_eq!(items[1], ConversationItem::user("hi"));
}

#[tokio::test]
async fn replaces_first_system_on_load() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let system = serde_json::to_string(&ConversationItem::system("old")).unwrap();
    let user = serde_json::to_string(&ConversationItem::user("hi")).unwrap();
    std::fs::write(&path, format!("{system}\n{user}\n")).unwrap();

    let chat = ChatStateHandle::load(path, "new".into()).await.unwrap();
    let items = chat.items().await.unwrap();
    assert_eq!(items[0], ConversationItem::system("new"));
    assert_eq!(items[1], ConversationItem::user("hi"));
}

#[tokio::test]
async fn fills_missing_tool_results_with_interrupted() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let system = serde_json::to_string(&ConversationItem::system("sys")).unwrap();
    let assistant = serde_json::to_string(&ConversationItem::assistant(
        "",
        vec![
            ToolCall {
                id: "c1".into(),
                name: "read_file".into(),
                arguments: "{}".into(),
            },
            ToolCall {
                id: "c2".into(),
                name: "read_file".into(),
                arguments: "{}".into(),
            },
        ],
    ))
    .unwrap();
    let result = serde_json::to_string(&ConversationItem::tool_result("c1", "ok")).unwrap();
    std::fs::write(&path, format!("{system}\n{assistant}\n{result}\n")).unwrap();

    let chat = ChatStateHandle::load(path.clone(), "sys".into())
        .await
        .unwrap();
    let items = chat.items().await.unwrap();
    match items.last() {
        Some(ConversationItem::ToolResult(tr)) => {
            assert_eq!(tr.tool_call_id, "c2");
            assert_eq!(tr.content, "interrupted");
        }
        other => panic!("{other:?}"),
    }

    let on_disk: Vec<ConversationItem> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    match on_disk.last() {
        Some(ConversationItem::ToolResult(tr)) => {
            assert_eq!(tr.tool_call_id, "c2");
            assert_eq!(tr.content, "interrupted");
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn build_request_repairs_dangling_tool_calls_and_persists() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    chat.push_user_message("hi".into()).await.unwrap();
    chat.push_assistant(AssistantItem {
        content: "".into(),
        tool_calls: vec![ToolCall {
            id: "c1".into(),
            name: "read_file".into(),
            arguments: "{}".into(),
        }],
    })
    .await
    .unwrap();
    chat.push_user_message("later".into()).await.unwrap();

    let req = chat.build_request(Vec::new(), "grok".into()).await.unwrap();
    match req.items.get(3) {
        Some(ConversationItem::ToolResult(tr)) => {
            assert_eq!(tr.tool_call_id, "c1");
            assert_eq!(tr.content, "interrupted");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(req.items.get(4), Some(&ConversationItem::user("later")));

    let on_disk: Vec<ConversationItem> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(on_disk, req.items, "disk order must match request order");
}

#[tokio::test]
async fn consecutive_uuid_v7_sessions_use_distinct_paths() {
    let dir = tempfile::tempdir().unwrap();
    let (id1, p1) = create_session_file(dir.path()).unwrap();
    let (id2, p2) = create_session_file(dir.path()).unwrap();
    assert_ne!(id1, id2);
    assert_ne!(p1, p2);
    assert!(p1.exists() && p2.exists());
}

#[tokio::test]
async fn build_request_order_is_system_then_history() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let chat = ChatStateHandle::spawn(path, "sys".into()).await.unwrap();
    chat.push_user_message("hi".into()).await.unwrap();
    chat.push_assistant(AssistantItem {
        content: "ok".into(),
        tool_calls: vec![ToolCall {
            id: "c1".into(),
            name: "read_file".into(),
            arguments: "{}".into(),
        }],
    })
    .await
    .unwrap();
    chat.push_tool_result(ToolResultItem {
        tool_call_id: "c1".into(),
        content: "data".into(),
    })
    .await
    .unwrap();

    let tools = vec![ToolSpec {
        name: "read_file".into(),
        description: "r".into(),
        parameters: serde_json::json!({ "type": "object" }),
    }];
    let req = chat
        .build_request(tools.clone(), "grok".into())
        .await
        .unwrap();
    assert_eq!(req.model, "grok");
    assert_eq!(req.tools, tools);
    assert_eq!(
        req.items,
        vec![
            ConversationItem::system("sys"),
            ConversationItem::user("hi"),
            ConversationItem::assistant(
                "ok",
                vec![ToolCall {
                    id: "c1".into(),
                    name: "read_file".into(),
                    arguments: "{}".into(),
                }],
            ),
            ConversationItem::tool_result("c1", "data"),
        ]
    );
}
