use chat::{
    assemble_compacted_history, create_session_file, cwd_hash, image_dir_for, inspect_resume_log,
    last_user_index, list_session_paths, remove_session_artifacts, session_manifest_path,
    ChatError, ChatStateHandle, ResumeEligibility,
};
use protocol::conversation::messages::encode_messages;
use protocol::{
    AgentMessageDraft, AgentMessageItem, AgentMessageKind, ApiBackend, AssistantItem,
    ConversationItem, ConversationRequest, ProviderScope, ReasoningItem, SessionMetaItem, ToolCall,
    ToolResultItem, ToolSpec, TurnAbortedItem, ENVIRONMENT_CONTEXT_CLOSE_TAG,
    ENVIRONMENT_CONTEXT_OPEN_TAG,
};
use sha2::{Digest, Sha256};

fn conversation_items_on_disk(path: &std::path::Path) -> Vec<ConversationItem> {
    let text = std::fs::read_to_string(path).unwrap();
    let mut lines = text.lines().filter(|line| !line.is_empty()).peekable();
    if lines
        .peek()
        .is_some_and(|line| line.starts_with(r#"{"schema_version""#))
    {
        lines.next();
    }
    lines
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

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
async fn spawn_with_environment_writes_user_prefix_after_system() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let env =
        format!("{ENVIRONMENT_CONTEXT_OPEN_TAG}\n<os>macos</os>\n{ENVIRONMENT_CONTEXT_CLOSE_TAG}");
    let chat =
        ChatStateHandle::spawn_with_environment(path.clone(), "sys".into(), Some(env.clone()))
            .await
            .unwrap();
    let items = chat.items().await.unwrap();
    assert!(matches!(&items[0], ConversationItem::System(s) if s.content == "sys"));
    assert!(items[1].is_environment_context());
    chat.push_user_message("hi".into()).await.unwrap();
    let items = conversation_items_on_disk(&path);
    assert_eq!(items.len(), 3);
    assert!(items[1].is_environment_context());
    match &items[2] {
        ConversationItem::User(user) => assert_eq!(user.content, "hi"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn load_refreshes_environment_context_after_system() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let old =
        format!("{ENVIRONMENT_CONTEXT_OPEN_TAG}\n<os>macos</os>\n{ENVIRONMENT_CONTEXT_CLOSE_TAG}");
    let previous =
        ChatStateHandle::spawn_with_environment(path.clone(), "old-sys".into(), Some(old))
            .await
            .unwrap();
    previous.shutdown_history().await.unwrap();
    let new_env =
        format!("{ENVIRONMENT_CONTEXT_OPEN_TAG}\n<os>linux</os>\n{ENVIRONMENT_CONTEXT_CLOSE_TAG}");
    let chat =
        ChatStateHandle::load_with_environment(path, "new-sys".into(), Some(new_env.clone()))
            .await
            .unwrap();
    let items = chat.items().await.unwrap();
    assert!(matches!(&items[0], ConversationItem::System(s) if s.content == "new-sys"));
    match &items[1] {
        ConversationItem::User(user) => assert_eq!(user.content, new_env),
        other => panic!("{other:?}"),
    }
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
        created_at: None,
        display: None,
        phase: None,
        responses_tool_ids_paired: None,
    })
    .await
    .unwrap();

    let text = std::fs::read_to_string(&path).unwrap();
    let lines: Vec<&str> = text.lines().filter(|line| !line.is_empty()).collect();
    assert_eq!(lines.len(), 4);
    assert_eq!(lines[0], r#"{"schema_version":2}"#);

    let items: Vec<ConversationItem> = lines[1..]
        .iter()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(items[0], ConversationItem::system("sys"));
    match &items[1] {
        ConversationItem::User(user) => {
            assert_eq!(user.content, "hi");
            assert!(
                user.created_at
                    .as_deref()
                    .is_some_and(|ts| ts.ends_with('Z')),
                "{:?}",
                user.created_at
            );
        }
        other => panic!("{other:?}"),
    }
    match &items[2] {
        ConversationItem::Assistant(assistant) => {
            assert_eq!(assistant.content, "ok");
            assert!(
                assistant
                    .created_at
                    .as_deref()
                    .is_some_and(|ts| ts.ends_with('Z')),
                "{:?}",
                assistant.created_at
            );
        }
        other => panic!("{other:?}"),
    }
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
async fn skips_malformed_jsonl_line_and_keeps_good_items() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let system = serde_json::to_string(&ConversationItem::system("sys")).unwrap();
    let user = serde_json::to_string(&ConversationItem::user("hi")).unwrap();
    const SENTINEL: &str = "SECRET_PAYLOAD_SHOULD_NOT_APPEAR";
    std::fs::write(
        &path,
        format!("{system}\n{{\"type\":\"{SENTINEL}\"}}\n{user}\n"),
    )
    .unwrap();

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
            assert_eq!(tr.content, protocol::INTERRUPTED_TOOL_RESULT);
        }
        other => panic!("{other:?}"),
    }

    let on_disk = conversation_items_on_disk(&path);
    match on_disk.last() {
        Some(ConversationItem::ToolResult(tr)) => {
            assert_eq!(tr.tool_call_id, "c2");
            assert_eq!(tr.content, protocol::INTERRUPTED_TOOL_RESULT);
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn resume_preserves_recorded_results_and_prompt_prefix() {
    for content in ["ok", "interrupted"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let original = vec![
            ConversationItem::system("sys"),
            ConversationItem::user("hi"),
            ConversationItem::assistant(
                "",
                vec![ToolCall {
                    id: "c1".into(),
                    name: "read_file".into(),
                    arguments: "{}".into(),
                }],
            ),
            ConversationItem::tool_result("c1", content),
        ];
        let mut bytes = Vec::new();
        for item in &original {
            serde_json::to_writer(&mut bytes, item).unwrap();
            bytes.push(b'\n');
        }
        std::fs::write(&path, &bytes).unwrap();
        let chat = ChatStateHandle::load(path.clone(), "sys".into())
            .await
            .unwrap();
        let built = chat
            .build_request(
                Vec::new(),
                ProviderScope::new(ApiBackend::ChatCompletions, "test", "gpt-5"),
            )
            .await
            .unwrap();
        assert_eq!(built.request.items, original);
        chat.shutdown_history().await.unwrap();
        assert_eq!(std::fs::read(path).unwrap(), bytes);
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
        created_at: None,
        display: None,
        phase: None,
        responses_tool_ids_paired: None,
    })
    .await
    .unwrap();
    chat.push_user_message("later".into()).await.unwrap();

    let req = chat
        .build_request(
            Vec::new(),
            ProviderScope::new(ApiBackend::ChatCompletions, "test", "gpt-5"),
        )
        .await
        .unwrap()
        .request;
    match req.items.get(3) {
        Some(ConversationItem::ToolResult(tr)) => {
            assert_eq!(tr.tool_call_id, "c1");
            assert_eq!(tr.content, protocol::INTERRUPTED_TOOL_RESULT);
        }
        other => panic!("{other:?}"),
    }
    match req.items.get(4) {
        Some(ConversationItem::User(user)) => assert_eq!(user.content, "later"),
        other => panic!("{other:?}"),
    }

    let on_disk = conversation_items_on_disk(&path);
    assert_eq!(on_disk, req.items, "disk order must match request order");
}

#[tokio::test]
async fn push_user_repairs_dangling_tool_calls_before_build_request() {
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
        created_at: None,
        display: None,
        phase: None,
        responses_tool_ids_paired: None,
    })
    .await
    .unwrap();
    chat.push_user_message("later".into()).await.unwrap();

    let items = chat.items().await.unwrap();
    match items.get(3) {
        Some(ConversationItem::ToolResult(tr)) => {
            assert_eq!(tr.tool_call_id, "c1");
            assert_eq!(tr.content, protocol::INTERRUPTED_TOOL_RESULT);
        }
        other => panic!(
            "turn-starting user must persist interrupted before build_request, got {other:?}"
        ),
    }
    match items.get(4) {
        Some(ConversationItem::User(user)) => assert_eq!(user.content, "later"),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        conversation_items_on_disk(&path),
        items,
        "disk must match live after push-user repair"
    );
}

#[tokio::test]
async fn environment_context_user_does_not_repair_dangling_tool_calls() {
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
        created_at: None,
        display: None,
        phase: None,
        responses_tool_ids_paired: None,
    })
    .await
    .unwrap();
    let env = format!(
        "{ENVIRONMENT_CONTEXT_OPEN_TAG}\n<cwd>/repo</cwd>\n{ENVIRONMENT_CONTEXT_CLOSE_TAG}"
    );
    chat.push_item(ConversationItem::user(env)).await.unwrap();

    let items = chat.items().await.unwrap();
    assert!(
        items
            .iter()
            .any(|item| matches!(item, ConversationItem::Assistant(a) if a.tool_calls.iter().any(|c| c.id == "c1"))),
        "environment context is not a new prompt and must not synthesize interrupted: {items:?}"
    );
    assert!(
        !items.iter().any(|item| {
            matches!(item, ConversationItem::ToolResult(tr) if tr.content == protocol::INTERRUPTED_TOOL_RESULT)
        }),
        "environment context push must leave dangling tool calls unrepaired: {items:?}"
    );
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
        created_at: None,
        display: None,
        phase: None,
        responses_tool_ids_paired: None,
    })
    .await
    .unwrap();
    chat.push_tool_result(ToolResultItem {
        ok: None,
        tool_call_id: "c1".into(),
        content: "data".into(),
        images: Vec::new(),
        display: None,
        outcome: None,
        control: None,
    })
    .await
    .unwrap();

    let tools = vec![ToolSpec {
        name: "read_file".into(),
        description: "r".into(),
        parameters: serde_json::json!({ "type": "object" }),
    }];
    let req = chat
        .build_request(
            tools.clone(),
            ProviderScope::new(ApiBackend::ChatCompletions, "test", "gpt-5"),
        )
        .await
        .unwrap()
        .request;
    assert_eq!(req.model, "gpt-5");
    assert!(req.prompt_cache_key.is_none());
    assert_eq!(req.tools, tools);
    assert_eq!(req.items.len(), 4);
    assert_eq!(req.items[0], ConversationItem::system("sys"));
    match &req.items[1] {
        ConversationItem::User(user) => assert_eq!(user.content, "hi"),
        other => panic!("{other:?}"),
    }
    match &req.items[2] {
        ConversationItem::Assistant(assistant) => {
            assert_eq!(assistant.content, "ok");
            assert_eq!(
                assistant.tool_calls,
                vec![ToolCall {
                    id: "c1".into(),
                    name: "read_file".into(),
                    arguments: "{}".into(),
                }]
            );
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(req.items[3], ConversationItem::tool_result("c1", "data"));
}

#[tokio::test]
async fn fill_missing_tool_results_skips_reasoning_between_assistant_and_result() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let scope = ProviderScope::new(ApiBackend::Messages, "anthropic", "claude-test");
    let system = serde_json::to_string(&ConversationItem::system("sys")).unwrap();
    let assistant = serde_json::to_string(&ConversationItem::assistant(
        "",
        vec![ToolCall {
            id: "c1".into(),
            name: "read_file".into(),
            arguments: "{}".into(),
        }],
    ))
    .unwrap();
    let reasoning = serde_json::to_string(&ConversationItem::Reasoning(ReasoningItem {
        scope,
        text: Some("t".into()),
        encrypted: Some("sig".into()),
        id: None,
        raw: None,
        duration_ms: None,
    }))
    .unwrap();
    let result = serde_json::to_string(&ConversationItem::tool_result("c1", "ok")).unwrap();
    std::fs::write(
        &path,
        format!("{system}\n{assistant}\n{reasoning}\n{result}\n"),
    )
    .unwrap();

    let chat = ChatStateHandle::load(path, "sys".into()).await.unwrap();
    let items = chat.items().await.unwrap();
    let interrupted = items
        .iter()
        .filter(|item| {
            matches!(
                item,
                ConversationItem::ToolResult(tr) if tr.content == protocol::INTERRUPTED_TOOL_RESULT
            )
        })
        .count();
    assert_eq!(interrupted, 0);
    assert_eq!(items.len(), 4);
    match items.get(3) {
        Some(ConversationItem::ToolResult(tr)) => {
            assert_eq!(tr.tool_call_id, "c1");
            assert_eq!(tr.content, "ok");
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn fill_missing_tool_results_skips_session_meta_between_assistant_and_result() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let system = serde_json::to_string(&ConversationItem::system("sys")).unwrap();
    let assistant = serde_json::to_string(&ConversationItem::assistant(
        "",
        vec![ToolCall {
            id: "c1".into(),
            name: "read_file".into(),
            arguments: "{}".into(),
        }],
    ))
    .unwrap();
    let meta = serde_json::to_string(&ConversationItem::SessionMeta(SessionMetaItem {
        title: Some("Busy rename".into()),
        manual: true,
        creation_source: None,
    }))
    .unwrap();
    let result = serde_json::to_string(&ConversationItem::tool_result("c1", "ok")).unwrap();
    std::fs::write(&path, format!("{system}\n{assistant}\n{meta}\n{result}\n")).unwrap();

    let chat = ChatStateHandle::load(path, "sys".into()).await.unwrap();
    let items = chat.items().await.unwrap();
    let interrupted = items
        .iter()
        .filter(|item| {
            matches!(
                item,
                ConversationItem::ToolResult(tr) if tr.content == protocol::INTERRUPTED_TOOL_RESULT
            )
        })
        .count();
    assert_eq!(interrupted, 0);
    assert_eq!(items.len(), 4);
    match items.get(3) {
        Some(ConversationItem::ToolResult(tr)) => {
            assert_eq!(tr.tool_call_id, "c1");
            assert_eq!(tr.content, "ok");
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn same_scope_build_request_replays_opaque_items_byte_stable() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let scope = ProviderScope::new(ApiBackend::Messages, "anthropic", "claude-test");
    let reasoning = ConversationItem::Reasoning(ReasoningItem {
        scope: scope.clone(),
        text: Some("t".into()),
        encrypted: Some("sig".into()),
        id: None,
        raw: None,
        duration_ms: None,
    });
    let system = serde_json::to_string(&ConversationItem::system("sys")).unwrap();
    let user = serde_json::to_string(&ConversationItem::user("hi")).unwrap();
    let reasoning_line = serde_json::to_string(&reasoning).unwrap();
    let assistant = serde_json::to_string(&ConversationItem::assistant("done", vec![])).unwrap();
    std::fs::write(
        &path,
        format!("{system}\n{user}\n{reasoning_line}\n{assistant}\n"),
    )
    .unwrap();

    let chat = ChatStateHandle::load(path, "sys".into()).await.unwrap();
    let req = chat
        .build_request(vec![], scope.clone())
        .await
        .unwrap()
        .request;
    assert_eq!(req.items.get(2), Some(&reasoning));
    let body = encode_messages(&req).unwrap();
    let rendered = body.to_string();
    assert!(rendered.contains("thinking"));
    assert!(rendered.contains("sig"));
    assert!(rendered.contains("hi"));
    assert!(rendered.contains("done"));
}

#[tokio::test]
async fn different_provider_scope_skips_opaque_but_keeps_history() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let original = ProviderScope::new(ApiBackend::Messages, "anthropic", "claude-test");
    let reasoning = ConversationItem::Reasoning(ReasoningItem {
        scope: original,
        text: Some("secret-thought".into()),
        encrypted: Some("secret-enc".into()),
        id: None,
        raw: None,
        duration_ms: None,
    });
    let system = serde_json::to_string(&ConversationItem::system("sys")).unwrap();
    let user = serde_json::to_string(&ConversationItem::user("hi")).unwrap();
    let reasoning_line = serde_json::to_string(&reasoning).unwrap();
    let assistant = serde_json::to_string(&ConversationItem::assistant("done", vec![])).unwrap();
    std::fs::write(
        &path,
        format!("{system}\n{user}\n{reasoning_line}\n{assistant}\n"),
    )
    .unwrap();

    let chat = ChatStateHandle::load(path, "sys".into()).await.unwrap();
    let switched = ProviderScope::new(ApiBackend::Messages, "other-provider", "claude-test");
    let items = chat.items().await.unwrap();
    assert_eq!(items.get(2), Some(&reasoning));
    let req = ConversationRequest::new(switched, items.to_vec(), vec![]);
    let body = encode_messages(&req).unwrap();
    let rendered = body.to_string();
    assert!(!rendered.contains("secret-thought"));
    assert!(!rendered.contains("secret-enc"));
    assert!(rendered.contains("hi"));
    assert!(rendered.contains("done"));
}

async fn load_unindexed_user_jsonl(header: Option<u32>) -> chat::HistorySnapshot {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let reminder = ConversationItem::system_reminder(
        "The user sent a message while you were working:\n\nMake sure to complete any unfinished tasks from previous turns.",
    );
    let mut body = String::new();
    if let Some(version) = header {
        body.push_str(&format!("{{\"schema_version\":{version}}}\n"));
    }
    body.push_str(&serde_json::to_string(&ConversationItem::system("sys")).unwrap());
    body.push('\n');
    body.push_str(r#"{"type":"user","content":"legacy-open"}"#);
    body.push('\n');
    body.push_str(&serde_json::to_string(&ConversationItem::assistant("work", vec![])).unwrap());
    body.push('\n');
    body.push_str(&serde_json::to_string(&reminder).unwrap());
    body.push('\n');
    body.push_str(&serde_json::to_string(&ConversationItem::interjection_user("steer")).unwrap());
    body.push('\n');
    std::fs::write(&path, body).unwrap();
    let chat = ChatStateHandle::load(path, "sys".into()).await.unwrap();
    chat.items().await.unwrap()
}

#[tokio::test]
async fn load_schema_v1_and_v2_jsonl_keeps_unindexed_user_as_compact_anchor() {
    for header in [None, Some(1), Some(2)] {
        let items = load_unindexed_user_jsonl(header).await;
        assert!(
            items.iter().all(|item| match item {
                ConversationItem::User(user) if user.content == "legacy-open" => {
                    !user.interjection && user.prompt_index.is_none()
                }
                _ => true,
            }),
            "load must not index the legacy user: {items:?}"
        );
        assert_eq!(last_user_index(&items), Some(1), "header={header:?}");
        let out = assemble_compacted_history(&items, "sum").unwrap();
        assert!(
            matches!(
                &out[1],
                ConversationItem::User(user)
                    if user.content == "legacy-open"
                        && !user.interjection
                        && user.prompt_index.is_none()
            ),
            "compact before a new indexed prompt must keep the loaded user: {out:?}"
        );
        assert!(out
            .iter()
            .any(|item| matches!(item, ConversationItem::User(user) if user.content == "steer")));
    }
}

#[tokio::test]
async fn remove_session_artifacts_deletes_image_directory() {
    let dir = tempfile::tempdir().unwrap();
    let session = dir.path().join("s.jsonl");
    std::fs::write(&session, b"").unwrap();
    let images = image_dir_for(&session);
    std::fs::create_dir(&images).unwrap();
    std::fs::write(images.join("a.png"), b"png").unwrap();

    remove_session_artifacts(&session).await.unwrap();

    assert!(!session.exists());
    assert!(!images.exists());
    remove_session_artifacts(&session).await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn remove_session_artifacts_unlinks_image_dir_symlink_without_following() {
    let dir = tempfile::tempdir().unwrap();
    let session = dir.path().join("s.jsonl");
    std::fs::write(&session, b"").unwrap();
    let target = dir.path().join("real-images");
    std::fs::create_dir(&target).unwrap();
    let kept = target.join("keep.png");
    std::fs::write(&kept, b"png").unwrap();
    let images = image_dir_for(&session);
    std::os::unix::fs::symlink(&target, &images).unwrap();

    remove_session_artifacts(&session).await.unwrap();

    assert!(std::fs::symlink_metadata(&images).is_err());
    assert_eq!(std::fs::read(&kept).unwrap(), b"png");
}

#[tokio::test]
async fn list_session_paths_excludes_subagents() {
    let dir = tempfile::tempdir().unwrap();
    let id = uuid::Uuid::now_v7();
    let session = dir.path().join(format!("{id}.jsonl"));
    std::fs::write(&session, b"").unwrap();
    let child_dir = dir.path().join("subagents").join(id.to_string());
    std::fs::create_dir_all(&child_dir).unwrap();
    std::fs::write(
        child_dir.join(format!("{}.jsonl", uuid::Uuid::now_v7())),
        b"child",
    )
    .unwrap();
    let nested = dir.path().join("nested.jsonl");
    std::fs::write(&nested, b"not-a-session-name").unwrap();

    let paths = list_session_paths(dir.path()).unwrap();

    assert_eq!(paths, vec![session]);
}

#[tokio::test]
async fn delete_parent_removes_child_artifacts() {
    let dir = tempfile::tempdir().unwrap();
    let id = uuid::Uuid::now_v7();
    let session = dir.path().join(format!("{id}.jsonl"));
    std::fs::write(&session, b"parent").unwrap();
    let child_dir = dir.path().join("subagents").join(id.to_string());
    std::fs::create_dir_all(&child_dir).unwrap();
    let child_meta = child_dir.join("child.meta.json");
    std::fs::write(&child_meta, b"meta").unwrap();
    std::fs::write(child_dir.join("transcript.jsonl"), b"child").unwrap();

    chat::persist_fault::fail_remove_for(child_dir.clone());
    let error = remove_session_artifacts(&session)
        .await
        .expect_err("partial delete");
    assert!(!error.to_string().is_empty());
    assert!(
        session.exists(),
        "parent jsonl must remain when child delete fails"
    );
    assert!(child_meta.exists());

    remove_session_artifacts(&session).await.expect("retry");
    assert!(!session.exists());
    assert!(!child_dir.exists());
    remove_session_artifacts(&session)
        .await
        .expect("idempotent");
}

#[cfg(unix)]
#[tokio::test]
async fn delete_child_symlink_does_not_follow_target() {
    let dir = tempfile::tempdir().unwrap();
    let id = uuid::Uuid::now_v7();
    let session = dir.path().join(format!("{id}.jsonl"));
    std::fs::write(&session, b"parent").unwrap();
    let outside = dir.path().join("outside.txt");
    std::fs::write(&outside, b"keep").unwrap();
    let link = dir.path().join("subagents").join(id.to_string());
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&outside, &link).unwrap();

    let nested_root = dir.path().join("real-children");
    std::fs::create_dir(&nested_root).unwrap();
    let nested_keep = nested_root.join("keep.txt");
    std::fs::write(&nested_keep, b"keep").unwrap();
    let real_id = uuid::Uuid::now_v7();
    let real_session = dir.path().join(format!("{real_id}.jsonl"));
    std::fs::write(&real_session, b"parent").unwrap();
    let real_dir = dir.path().join("subagents").join(real_id.to_string());
    std::fs::create_dir_all(&real_dir).unwrap();
    std::os::unix::fs::symlink(&nested_keep, real_dir.join("child-link")).unwrap();

    remove_session_artifacts(&session).await.unwrap();
    remove_session_artifacts(&real_session).await.unwrap();

    assert!(std::fs::symlink_metadata(&link).is_err());
    assert_eq!(std::fs::read(&outside).unwrap(), b"keep");
    assert_eq!(std::fs::read(&nested_keep).unwrap(), b"keep");
    assert!(!real_dir.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn delete_subagents_directory_symlink_does_not_follow_target() {
    let parent_dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let id = uuid::Uuid::now_v7();
    let session = parent_dir.path().join(format!("{id}.jsonl"));
    std::fs::write(&session, b"parent").unwrap();
    let outside_child = outside.path().join(id.to_string());
    std::fs::create_dir(&outside_child).unwrap();
    let sentinel = outside_child.join("must-stay.txt");
    std::fs::write(&sentinel, b"outside data").unwrap();
    let link = parent_dir.path().join("subagents");
    std::os::unix::fs::symlink(outside.path(), &link).unwrap();

    remove_session_artifacts(&session).await.unwrap();

    assert!(!session.exists());
    assert!(sentinel.exists(), "delete followed the subagents symlink");
    assert!(std::fs::symlink_metadata(&link)
        .unwrap()
        .file_type()
        .is_symlink());
}

#[tokio::test]
async fn spawn_forked_preserves_unclosed_tools_until_first_build_request_fills_interrupted_before_turn_aborted(
) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("child.jsonl");
    // Inherited prefix already contains notice_seq = 5 (e.g. an earlier parent AgentMessage);
    // spawn_forked does NOT hardcode notice_seq = 1 for the child's initial task.
    let forked = vec![
        ConversationItem::system("child sys"),
        ConversationItem::user("<environment_context>...</environment_context>"),
        ConversationItem::system_reminder("<fork_context>FORK_BOUNDARY</fork_context>"),
        ConversationItem::user("parent prompt"),
        ConversationItem::AgentMessage(AgentMessageItem {
            notice_seq: 5,
            message_id: "prior-parent-msg".into(),
            sender_session_id: "sess-peer".into(),
            sender_path: "/root/peer".into(),
            recipient_session_id: "sess-root".into(),
            recipient_path: "/root".into(),
            kind: AgentMessageKind::Message,
            turn_id: None,
            status: None,
            body: "inherited msg".into(),
            background_tasks: None,
            truncated: false,
        }),
        ConversationItem::assistant(
            "",
            vec![
                ToolCall {
                    id: "c_read".into(),
                    name: "read_file".into(),
                    arguments: "{}".into(),
                },
                ToolCall {
                    id: "c_spawn".into(),
                    name: "spawn_agent".into(),
                    arguments: "{}".into(),
                },
            ],
        ),
        ConversationItem::TurnAborted(TurnAbortedItem {
            reason: "fork_boundary".into(),
        }),
    ];
    let handle = ChatStateHandle::spawn_forked(path.clone(), forked)
        .await
        .unwrap();
    // Initial task is appended post-spawn via ChatActor, continuing strictly at high_water + 1 (seq = 6).
    let receipt = handle
        .append_agent_message(AgentMessageDraft {
            message_id: "init-1".into(),
            sender_session_id: "sess-root".into(),
            sender_path: "/root".into(),
            recipient_session_id: "sess-child".into(),
            recipient_path: "/root/build".into(),
            kind: AgentMessageKind::Followup,
            turn_id: None,
            status: None,
            body: "child initial task".into(),
            background_tasks: None,
            truncated: false,
        })
        .await
        .unwrap();
    assert_eq!(receipt.notice_seq, 6);
    // Raw JSONL retains unclosed calls without creating User prompt_index or parent rewind points.
    assert!(!chat::rewind::rewind_points_path(&path).exists());
    let raw = handle.items().await.unwrap();
    assert_eq!(
        raw.iter()
            .filter(|i| matches!(i, ConversationItem::ToolResult(_)))
            .count(),
        0
    );
    assert!(raw
        .iter()
        .filter_map(|i| match i {
            ConversationItem::User(u) => u.prompt_index,
            _ => None,
        })
        .collect::<Vec<_>>()
        .is_empty());
    // First build_request synthesizes "interrupted" results immediately before TurnAborted.
    let req = handle
        .build_request(
            vec![],
            ProviderScope::new(ApiBackend::ChatCompletions, "p", "m"),
        )
        .await
        .unwrap();
    let tr_positions: Vec<usize> = req
        .request
        .items
        .iter()
        .enumerate()
        .filter_map(|(idx, i)| {
            matches!(i, ConversationItem::ToolResult(r) if r.content == protocol::INTERRUPTED_TOOL_RESULT)
                .then_some(idx)
        })
        .collect();
    let aborted_pos = req
        .request
        .items
        .iter()
        .position(|i| matches!(i, ConversationItem::TurnAborted(_)))
        .unwrap();
    assert_eq!(tr_positions.len(), 2);
    assert!(tr_positions.into_iter().all(|p| p < aborted_pos));
}

#[tokio::test]
async fn resume_inspection_does_not_repair_or_modify_malformed_tail_before_formal_load() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tail.jsonl");
    let header = "{\"schema_version\":2}";
    let system = serde_json::to_string(&ConversationItem::system("sys")).unwrap();
    let user = serde_json::to_string(&ConversationItem::user("hi")).unwrap();
    let raw = format!("{header}\n{system}\n{user}\n{{ \"type\": \"user\"");
    std::fs::write(&path, &raw).unwrap();

    match inspect_resume_log(&path) {
        ResumeEligibility::Resumable(meta) => assert_eq!(meta.title, "hi"),
        other => panic!("expected Resumable, got {other:?}"),
    }
    assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
    assert!(!session_manifest_path(&path).exists());

    let chat = ChatStateHandle::load(path.clone(), "sys".into())
        .await
        .unwrap();
    let items = chat.items().await.unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0], ConversationItem::system("sys"));
    assert_eq!(items[1], ConversationItem::user("hi"));
    chat.shutdown_history().await.unwrap();
}

#[tokio::test]
async fn resume_inspection_matches_v4_load_failure_after_valid_user_turn() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v4_bad_binding.jsonl");
    let wm = r#"{"type":"identity_watermark","version":1,"namespace":"0123456789abcdef0123456789abcdef","history_epoch":0,"next_sequence":2}"#;
    let system = serde_json::to_string(&ConversationItem::system("sys")).unwrap();
    let user = serde_json::to_string(&ConversationItem::user("hi")).unwrap();
    let assistant = serde_json::to_string(&ConversationItem::assistant(
        "",
        vec![ToolCall {
            id: "c1".into(),
            name: "read_file".into(),
            arguments: "{}".into(),
        }],
    ))
    .unwrap();
    let batch = r#"{"type":"tool_batch_identity","version":1,"batch_id":"b:0123456789abcdef0123456789abcdef:1","turn_id":"t1","executor_id":"e1","history_epoch":0,"mode":"normal","assistant_count":1,"entries":[{"assistant_offset":0,"raw_index":0,"provider_call_id":"c1","selected":true,"display_id":"tool:v4:0123456789abcdef0123456789abcdef:2:e1:0:1","sequence":1}]}"#;
    let bad_result = r#"{"type":"tool_result","tool_call_id":"c1","content":"ok","acp_identity":{"version":1,"batch_id":"b:0123456789abcdef0123456789abcdef:1","assistant_offset":0,"raw_index":0,"display_id":"tool:v4:0123456789abcdef0123456789abcdef:2:e1:0:99","provider_call_id":"c1","source":"observed"}}"#;
    let raw = format!(
        "{{\"schema_version\":4}}\n{wm}\n{system}\n{user}\n{assistant}\n{batch}\n{bad_result}\n"
    );
    std::fs::write(&path, &raw).unwrap();

    assert!(matches!(
        inspect_resume_log(&path),
        ResumeEligibility::Unreadable(ChatError::PersistenceFailed(_))
    ));
    let load_err = ChatStateHandle::load(path.clone(), "sys".into())
        .await
        .map(|_| ())
        .unwrap_err();
    assert!(matches!(load_err, ChatError::PersistenceFailed(_)));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
}

#[cfg(unix)]
#[tokio::test]
async fn ordinary_append_rejects_unlinked_or_replaced_history() {
    for replace in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        chat.push_user_message("first".into()).await.unwrap();
        let held = std::fs::File::open(&path).unwrap();
        let before = held.metadata().unwrap().len();
        std::fs::remove_file(&path).unwrap();
        if replace {
            std::fs::write(&path, "replacement").unwrap();
        }
        let error = chat.push_user_message("second".into()).await.unwrap_err();
        assert!(error.to_string().contains("history path"), "{error}");
        assert_eq!(held.metadata().unwrap().len(), before);
        if replace {
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "replacement");
        } else {
            assert!(!path.exists());
        }
        chat.shutdown_history().await.unwrap();
    }
}

#[tokio::test]
async fn pending_approval_is_scoped_to_one_v4_call_and_cleared_before_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    chat.push_user_message("first".into()).await.unwrap();
    let snap = chat.snapshot_for_compact().await.unwrap();
    let calls = ["a", "b"]
        .into_iter()
        .map(|id| ToolCall {
            id: id.into(),
            name: "write_file".into(),
            arguments: "{}".into(),
        })
        .collect();
    let batch = chat
        .commit_sample_with_batch(
            chat::RequestAnchor {
                history_epoch: snap.history_epoch,
                item_count: snap.items.len() as u64,
                notice_seq: snap.notice_seq,
            },
            vec![ConversationItem::assistant("", calls)],
            protocol::TokenUsage::default(),
            "",
            None,
            Some(chat::ToolBatchRequest {
                mode: chat::ToolBatchMode::Normal,
                turn_id: "p1".into(),
                executor_id: "exec".into(),
                session_id: "sess".into(),
            }),
        )
        .await
        .unwrap()
        .tool_batch
        .unwrap();
    let display = batch.entries[1].display_id.as_deref().unwrap();
    let copy = tempfile::tempdir().unwrap();
    let dest = copy.path().join("session.jsonl");
    chat.during_tool_wait(display, true, chat::ToolWait::Approval, async {
        std::fs::copy(&path, &dest).unwrap();
        std::fs::copy(
            chat::usage::meta_path_for(&path),
            chat::usage::meta_path_for(&dest),
        )
        .unwrap();
    })
    .await
    .unwrap();
    chat.shutdown_history().await.unwrap();
    for (file, expected) in [
        (dest, protocol::INTERRUPTED_APPROVAL_RESULT),
        (path, protocol::INTERRUPTED_TOOL_RESULT),
    ] {
        let restored = ChatStateHandle::load(file, "sys".into()).await.unwrap();
        let items = restored.items().await.unwrap();
        let results: Vec<_> = items
            .iter()
            .filter_map(|item| match item {
                ConversationItem::ToolResult(r) => {
                    Some((r.tool_call_id.as_str(), r.content.as_str()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            results,
            [("a", protocol::INTERRUPTED_TOOL_RESULT), ("b", expected)]
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn ordinary_append_detects_unlink_between_write_and_acknowledgement() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    let gate = chat::arm_writer_pause_for_test(&path, chat::WriterPause::HistoryStreamWrite);
    let writing = tokio::spawn(async move { chat.push_user_message("racing".into()).await });
    tokio::time::timeout(std::time::Duration::from_secs(5), gate.wait_entered())
        .await
        .unwrap();
    std::fs::remove_file(&path).unwrap();
    gate.release();
    let error = writing.await.unwrap().unwrap_err();
    assert!(error.to_string().contains("history path"), "{error}");
}

#[tokio::test]
async fn pending_approval_cannot_authorize_dispatch_if_clearing_the_record_fails() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    chat.push_item(ConversationItem::assistant(
        "",
        vec![ToolCall {
            id: "a".into(),
            name: "write_file".into(),
            arguments: "{}".into(),
        }],
    ))
    .await
    .unwrap();
    let meta = chat::usage::meta_path_for(&path);
    let result = chat
        .during_tool_wait("a", false, chat::ToolWait::Approval, async {
            assert!(meta.is_file());
            let mut tmp = meta.as_os_str().to_owned();
            tmp.push(".tmp");
            std::fs::create_dir(tmp).unwrap();
            tools::PermissionDecision::Allow
        })
        .await;
    assert!(result.is_err());
}

#[cfg(unix)]
#[tokio::test]
async fn rewrite_rechecks_the_original_history_at_publication() {
    for replace in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        let original = chat.items().await.unwrap();
        let gate = chat::arm_writer_pause_for_test(&path, chat::WriterPause::Rewrite);
        let writing = tokio::spawn({
            let chat = chat.clone();
            async move {
                chat.push_items_batch(vec![ConversationItem::user("new")])
                    .await
            }
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), gate.wait_entered())
            .await
            .unwrap();
        std::fs::remove_file(&path).unwrap();
        if replace {
            std::fs::write(&path, "external replacement").unwrap();
        }
        gate.release();
        assert!(writing.await.unwrap().is_err());
        assert_eq!(chat.items().await.unwrap(), original);
        if replace {
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                "external replacement"
            );
        } else {
            assert!(!path.exists());
        }
        chat.shutdown_history().await.unwrap();
    }
}

#[tokio::test]
async fn discarded_stream_approval_does_not_bind_to_a_reused_id() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    chat.push_user_message("read".into()).await.unwrap();
    // Drop the permission future while it is open, as on stream retry.
    let (started, ready) = tokio::sync::oneshot::channel();
    {
        let wait = chat.during_tool_wait("reused", false, chat::ToolWait::Approval, async {
            started.send(()).unwrap();
            std::future::pending::<()>().await
        });
        tokio::select! {
            _ = ready => {}
            _ = wait => panic!("permission should still be pending"),
        }
    }
    let snap = chat.snapshot_for_compact().await.unwrap();
    chat.commit_sample(
        chat::RequestAnchor {
            history_epoch: snap.history_epoch,
            item_count: snap.items.len() as u64,
            notice_seq: snap.notice_seq,
        },
        vec![ConversationItem::assistant(
            "",
            vec![ToolCall {
                id: "reused".into(),
                name: "read_file".into(),
                arguments: "{}".into(),
            }],
        )],
        protocol::TokenUsage::default(),
        "",
    )
    .await
    .unwrap();
    chat.shutdown_history().await.unwrap();
    let restored = ChatStateHandle::load(path, "sys".into()).await.unwrap();
    assert!(
        matches!(restored.items().await.unwrap().last(),Some(ConversationItem::ToolResult(r))
        if r.content == protocol::INTERRUPTED_TOOL_RESULT)
    );
}
