use std::path::PathBuf;
use std::sync::Arc;

use chat::ChatStateHandle;
use protocol::{ApiBackend, ConversationItem, ProviderScope, ToolCall};
use sampler::scripted_handle;
use shell::session::tool_calls::{execute_tool_calls, ToolBatch};
use shell::{session_event_channel, SessionEvent, TurnCtx};
use tokio_util::sync::CancellationToken;
use tools::{AtomicPermission, BashEnforcement, PermissionPolicy, SessionPolicy, ToolBridge};

fn empty_policy() -> SessionPolicy {
    SessionPolicy {
        policy: PermissionPolicy::compile(&[]).unwrap(),
        writable_roots: vec![],
        enforce_workspace_boundary: true,
        bash_enforcement: BashEnforcement::Unrestricted,
        sandbox_available: false,
    }
}

async fn turn_ctx(
    cwd: PathBuf,
    bridge: Arc<ToolBridge>,
) -> (TurnCtx, ChatStateHandle, shell::SessionEventReceiver) {
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(vec![]);
    let (events, rx) = session_event_channel();
    *bridge.shell_state().lock().expect("shell cwd") = tools::ShellState::new(cwd.clone());
    let ctx = TurnCtx {
        sampler_events: Arc::new(tokio::sync::Mutex::new(sampler.subscribe())),
        sampler,
        current_request_id: Arc::new(std::sync::Mutex::new(None)),
        chat: chat.clone(),
        bridge,
        permission: Arc::new(AtomicPermission::allow_all()),
        provider_scope: ProviderScope::new(ApiBackend::ChatCompletions, "test", "grok-4"),
        policy: empty_policy(),
        events,
        max_turns: None,
        rewind: Arc::new(shell::RewindState::new(cwd.join("session.jsonl"))),
        compact: shell::CompactPolicy::new(),
        cwd,
        extensions: shell::ExtensionOps::disabled(),
        cmd_tx: tokio::sync::mpsc::unbounded_channel().0,
        inject_pause: TurnCtx::idle_inject_pause(),
    };
    (ctx, chat, rx)
}

async fn run(arguments: &str, id: &str, ctx: &TurnCtx, cancel: &CancellationToken) -> ToolBatch {
    let tools = ctx.bridge.snapshot();
    execute_tool_calls(
        vec![ToolCall {
            id: id.into(),
            name: "todo_write".into(),
            arguments: arguments.into(),
        }],
        ctx,
        cancel,
        &tools,
    )
    .await
}

#[tokio::test]
async fn todo_write_success_emits_snapshot_before_finish() {
    let dir = tempfile::tempdir().unwrap();
    let bridge = Arc::new(ToolBridge::mvp());
    let (ctx, chat, mut rx) = turn_ctx(dir.path().to_path_buf(), bridge).await;
    let cancel = CancellationToken::new();
    let batch = run(
        r#"{"todos":[{"id":"a","content":"read"},{"id":"b","content":"paint"}]}"#,
        "c1",
        &ctx,
        &cancel,
    )
    .await;
    assert!(matches!(batch, ToolBatch::Continue));
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    let update = events.iter().find_map(|event| match event {
        SessionEvent::TodosUpdated {
            items, prompt_text, ..
        } => Some((items, prompt_text)),
        _ => None,
    });
    assert!(events.iter().any(|event| matches!(
        event,
        SessionEvent::ToolStarted { name, summary, .. }
            if name == "todo_write" && summary == "todos"
    )));
    let (items, prompt_text) = update.expect("TodosUpdated");
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].id, "a");
    assert_eq!(prompt_text, "- [pending] a: read\n- [pending] b: paint\n");
    let update_at = events
        .iter()
        .position(|event| matches!(event, SessionEvent::TodosUpdated { .. }))
        .unwrap();
    let finish_at = events
        .iter()
        .position(
            |event| matches!(event, SessionEvent::ToolFinished { call_id, .. } if call_id == "c1"),
        )
        .unwrap();
    assert!(update_at < finish_at);

    let second = run(
        r#"{"todos":[{"id":"a","status":"in_progress"}]}"#,
        "c2",
        &ctx,
        &cancel,
    )
    .await;
    assert!(matches!(second, ToolBatch::Continue));
    assert_eq!(
        ctx.bridge.todo_items()[0].status,
        tools::TodoStatus::InProgress
    );
    assert_eq!(ctx.bridge.todo_items()[0].content, "read");

    let stored = chat.items().await.unwrap();
    let bodies: Vec<_> = stored
        .iter()
        .filter_map(|item| match item {
            ConversationItem::ToolResult(result) => Some(result.content.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(bodies[0], "- [pending] a: read\n- [pending] b: paint\n");
}

#[tokio::test]
async fn todo_write_duplicate_does_not_emit_or_change_state() {
    let dir = tempfile::tempdir().unwrap();
    let bridge = Arc::new(ToolBridge::mvp());
    let (ctx, _chat, mut rx) = turn_ctx(dir.path().to_path_buf(), bridge).await;
    let cancel = CancellationToken::new();
    run(
        r#"{"todos":[{"id":"a","content":"read"}]}"#,
        "c1",
        &ctx,
        &cancel,
    )
    .await;
    while rx.try_recv().is_ok() {}
    let batch = run(
        r#"{"todos":[{"id":"b","content":"one"},{"id":"b","content":"two"}]}"#,
        "c2",
        &ctx,
        &cancel,
    )
    .await;
    assert!(matches!(batch, ToolBatch::Continue));
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    assert!(!events
        .iter()
        .any(|event| matches!(event, SessionEvent::TodosUpdated { .. })));
    assert_eq!(ctx.bridge.todo_items().len(), 1);
    assert!(events.iter().any(|event| matches!(
        event,
        SessionEvent::ToolFinished { ok: false, preview, .. }
            if preview.contains("Duplicate todo ID")
    )));
}

fn rendered(items: &[tools::TodoItem]) -> String {
    let mut out = String::new();
    for item in items {
        out.push_str(&format!(
            "- [{}] {}: {}\n",
            item.status.as_str(),
            item.id,
            item.content
        ));
    }
    if out.is_empty() {
        "No tasks currently tracked.".to_string()
    } else {
        out
    }
}

#[tokio::test]
async fn todo_write_batch_keeps_each_snapshot_with_its_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let bridge = Arc::new(ToolBridge::mvp());
    let (ctx, chat, mut rx) = turn_ctx(dir.path().to_path_buf(), bridge).await;
    let cancel = CancellationToken::new();
    let tools = ctx.bridge.snapshot();
    let batch = execute_tool_calls(
        vec![
            ToolCall {
                id: "c1".into(),
                name: "todo_write".into(),
                arguments: r#"{"todos":[{"id":"a","content":"one"}]}"#.into(),
            },
            ToolCall {
                id: "c2".into(),
                name: "todo_write".into(),
                arguments: r#"{"merge":false,"todos":[{"id":"b","content":"two"}]}"#.into(),
            },
        ],
        &ctx,
        &cancel,
        &tools,
    )
    .await;
    assert!(matches!(batch, ToolBatch::Continue));
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    let updates: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            SessionEvent::TodosUpdated {
                items,
                prompt_text,
                generation,
            } => Some((items, prompt_text, *generation)),
            _ => None,
        })
        .collect();
    assert_eq!(updates.len(), 2);
    for (items, prompt_text, _) in &updates {
        assert_eq!(prompt_text.as_str(), rendered(items));
    }
    let (_, _, newest) = updates
        .iter()
        .max_by_key(|(_, _, generation)| *generation)
        .unwrap();
    let latest = updates
        .iter()
        .find(|(_, _, generation)| generation == newest)
        .unwrap();
    assert_eq!(latest.0.as_slice(), ctx.bridge.todo_items().as_slice());
    let stored = chat.items().await.unwrap();
    let bodies: Vec<_> = stored
        .iter()
        .filter_map(|item| match item {
            ConversationItem::ToolResult(result) => Some(result.content.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(bodies.len(), 2);
    assert!(bodies.iter().any(|body| body.contains("one")));
    assert!(bodies.iter().any(|body| body.contains("two")));
    assert!(bodies.iter().all(|body| !body.contains("[truncated")));
}

#[tokio::test]
async fn todo_write_keeps_the_middle_of_a_long_list() {
    let dir = tempfile::tempdir().unwrap();
    let bridge = Arc::new(ToolBridge::mvp());
    let (ctx, chat, mut rx) = turn_ctx(dir.path().to_path_buf(), bridge).await;
    let cancel = CancellationToken::new();
    let mut body = "x".repeat(20_000);
    body.replace_range(10_000..10_006, "MIDDLE");
    let arguments = serde_json::json!({
        "todos": [{"id": "a", "content": body.clone()}]
    })
    .to_string();
    let batch = run(&arguments, "c1", &ctx, &cancel).await;
    assert!(matches!(batch, ToolBatch::Continue));
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    let (items, prompt_text) = events
        .iter()
        .find_map(|event| match event {
            SessionEvent::TodosUpdated {
                items, prompt_text, ..
            } => Some((items, prompt_text)),
            _ => None,
        })
        .expect("TodosUpdated");
    assert!(prompt_text.contains("MIDDLE"), "{prompt_text}");
    assert!(!prompt_text.contains("[truncated"));
    assert_eq!(items[0].content, body);
    let stored = chat.items().await.unwrap();
    let persisted = stored.iter().find_map(|item| match item {
        ConversationItem::ToolResult(result) => Some(result.content.as_str()),
        _ => None,
    });
    let persisted = persisted.expect("tool result");
    assert!(persisted.contains("MIDDLE"));
    assert!(!persisted.contains("[truncated"));
}
