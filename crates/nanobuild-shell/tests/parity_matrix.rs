use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use nanobuild_agent::AgentDefinition;
use nanobuild_chat::rewind::{load_points, rewind_points_path};
use nanobuild_chat::{list_session_paths, ChatStateHandle};
use nanobuild_sampler::{scripted_handle, MessagesAccumulator, SamplingEvent, ScriptedResponse};
use nanobuild_shell::{AgentHost, RewindReport, SessionCommand, SessionWiring, TurnOutcome};
use nanobuild_tools::{
    default_sensitive_rules, preview_summary, AtomicPermission, BashEnforcement, PermissionPolicy,
    PermissionRule, ReadGuardPhase, ReadPathGuard, RuleAction, RuleTool, SessionPolicy, ToolAccess,
    ToolContext, WritePathGuard,
};
use nanobuild_types::conversation::messages::encode_messages;
use nanobuild_types::{
    ApiBackend, ConversationItem, ConversationRequest, ConversationResponse, ProviderScope,
    ReasoningItem, TokenUsage, ToolCall, UsageCompleteness,
};
use tokio::sync::oneshot;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

fn messages_scope() -> ProviderScope {
    ProviderScope::new(ApiBackend::Messages, "anthropic", "claude-test")
}

fn cc_wiring() -> SessionWiring {
    SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        "grok-4",
    ))
}

fn sensitive_policy() -> SessionPolicy {
    SessionPolicy {
        policy: PermissionPolicy::compile(&default_sensitive_rules()).unwrap(),
        writable_roots: vec![],
        enforce_workspace_boundary: true,
        bash_enforcement: BashEnforcement::Unrestricted,
        sandbox_available: false,
    }
}

fn completed_text(text: &str) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(text, vec![]),
    }])
}

fn completed_items(items: Vec<ConversationItem>) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::with_items(items),
    }])
}

fn completed_with_calls(content: &str, tool_calls: Vec<ToolCall>) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(content, tool_calls),
    }])
}

fn completed_with_usage(text: &str, total: u64) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse {
            items: vec![ConversationItem::assistant(text, vec![])],
            usage: Some(TokenUsage {
                total_tokens: Some(total),
                completeness: UsageCompleteness::Complete,
                ..Default::default()
            }),
            stop_reason: None,
        },
    }])
}

fn tool_call(id: &str, name: &str, arguments: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: arguments.into(),
    }
}

struct Spawned {
    handle: nanobuild_shell::SessionHandle,
    chat: ChatStateHandle,
    cwd: PathBuf,
}

async fn spawn_session(
    scripts: Vec<ScriptedResponse>,
    wiring: SessionWiring,
    permission: Arc<dyn nanobuild_tools::PermissionHandle>,
) -> Spawned {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(scripts);
    let handle = AgentHost::new_session_with_handles(
        cwd.clone(),
        AgentDefinition::builtin(),
        sampler,
        chat.clone(),
        permission,
        wiring,
    );
    std::mem::forget(dir);
    Spawned { handle, chat, cwd }
}

async fn spawn_allowed(scripts: Vec<ScriptedResponse>) -> Spawned {
    spawn_session(
        scripts,
        cc_wiring(),
        Arc::new(AtomicPermission::allow_all()),
    )
    .await
}

async fn prompt_and_wait(
    handle: &nanobuild_shell::SessionHandle,
    prompt_id: &str,
    text: &str,
) -> TurnOutcome {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        prompt_id: prompt_id.into(),
        text: text.into(),
        respond_to: tx,
    });
    timeout(Duration::from_secs(8), rx)
        .await
        .expect("prompt oneshot timed out")
        .unwrap()
}

async fn compact_and_wait(handle: &nanobuild_shell::SessionHandle) -> Result<bool, String> {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Compact { respond_to: tx });
    timeout(Duration::from_secs(8), rx)
        .await
        .expect("compact oneshot timed out")
        .unwrap()
}

async fn rewind_and_wait(
    handle: &nanobuild_shell::SessionHandle,
    target: Option<u64>,
) -> RewindReport {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Rewind {
        target,
        respond_to: tx,
    });
    timeout(Duration::from_secs(8), rx)
        .await
        .expect("rewind oneshot timed out")
        .unwrap()
}

fn user_indices(items: &[ConversationItem]) -> Vec<u64> {
    items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::User(user) => user.prompt_index,
            _ => None,
        })
        .collect()
}

fn apply_messages(acc: &mut MessagesAccumulator, event: &str, data: &str) {
    let value: serde_json::Value = serde_json::from_str(data).unwrap();
    acc.apply(event, &value).unwrap();
}

fn thinking_signature(body: &serde_json::Value) -> Option<String> {
    body["messages"].as_array()?.iter().find_map(|message| {
        message["content"].as_array()?.iter().find_map(|part| {
            (part["type"] == "thinking")
                .then(|| part["signature"].as_str().map(str::to_string))
                .flatten()
        })
    })
}

#[tokio::test]
async fn messages_thinking_roundtrips_jsonl_and_encoder() {
    let signature = "sig-9";
    let mut acc = MessagesAccumulator::new(messages_scope());
    apply_messages(
        &mut acc,
        "content_block_start",
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking"}}"#,
    );
    apply_messages(
        &mut acc,
        "content_block_delta",
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"deep"}}"#,
    );
    apply_messages(
        &mut acc,
        "content_block_delta",
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig-9"}}"#,
    );
    apply_messages(
        &mut acc,
        "content_block_stop",
        r#"{"type":"content_block_stop","index":0}"#,
    );
    apply_messages(
        &mut acc,
        "content_block_start",
        r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#,
    );
    apply_messages(
        &mut acc,
        "content_block_delta",
        r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"answer"}}"#,
    );
    apply_messages(
        &mut acc,
        "message_delta",
        r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#,
    );
    let response = acc.into_response().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    chat.push_indexed_user_message("hi".into(), 1)
        .await
        .unwrap();
    for item in &response.items {
        chat.push_item(item.clone()).await.unwrap();
    }
    drop(chat);

    let loaded = ChatStateHandle::load(path, "sys".into()).await.unwrap();
    let items = loaded.items().await.unwrap();
    let stored = items
        .iter()
        .find_map(|item| match item {
            ConversationItem::Reasoning(reasoning) => Some(reasoning),
            _ => None,
        })
        .expect("reasoning persisted");
    assert_eq!(stored.encrypted.as_deref(), Some(signature));
    let req = loaded
        .build_request(vec![], messages_scope())
        .await
        .unwrap()
        .request;
    let body = encode_messages(&req).unwrap();
    let encoded = thinking_signature(&body).expect("thinking signature on wire");
    assert_eq!(encoded.as_bytes(), signature.as_bytes());
    assert_eq!(
        stored.encrypted.as_deref().unwrap().as_bytes(),
        signature.as_bytes()
    );
}

#[tokio::test]
async fn foreign_provider_scope_is_not_replayed() {
    let original = messages_scope();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    chat.push_indexed_user_message("hi".into(), 1)
        .await
        .unwrap();
    chat.push_item(ConversationItem::Reasoning(ReasoningItem {
        scope: original,
        text: Some("secret-thought".into()),
        encrypted: Some("secret-sig".into()),
        id: None,
        raw: None,
    }))
    .await
    .unwrap();
    chat.push_item(ConversationItem::assistant("done", vec![]))
        .await
        .unwrap();
    drop(chat);

    let loaded = ChatStateHandle::load(path, "sys".into()).await.unwrap();
    let items = loaded.items().await.unwrap();
    assert!(items.iter().any(|item| matches!(
        item,
        ConversationItem::Reasoning(r) if r.encrypted.as_deref() == Some("secret-sig")
    )));

    for switched in [
        ProviderScope::new(ApiBackend::Messages, "other-provider", "claude-test"),
        ProviderScope::new(ApiBackend::Messages, "anthropic", "other-model"),
    ] {
        let body = encode_messages(&ConversationRequest::new(
            switched.clone(),
            items.clone(),
            vec![],
        ))
        .unwrap();
        let rendered = body.to_string();
        assert!(
            thinking_signature(&body).is_none(),
            "foreign scope {switched:?} must not replay thinking"
        );
        assert!(!rendered.contains("secret-thought"), "{switched:?}");
        assert!(!rendered.contains("secret-sig"), "{switched:?}");
        assert!(rendered.contains("hi"), "{switched:?}");
        assert!(rendered.contains("done"), "{switched:?}");
    }
}

#[tokio::test]
async fn reasoning_only_turn_is_completed_not_empty() {
    let reasoning = ConversationItem::Reasoning(ReasoningItem {
        scope: messages_scope(),
        text: Some("t".into()),
        encrypted: Some("sig".into()),
        id: None,
        raw: None,
    });
    let spawned = spawn_session(
        vec![completed_items(vec![reasoning])],
        SessionWiring::new(messages_scope()),
        Arc::new(AtomicPermission::deny_by_default()),
    )
    .await;
    let outcome = prompt_and_wait(&spawned.handle, "p1", "hi").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: String::new()
        }
    );
    let items = spawned.chat.items().await.unwrap();
    assert!(items
        .iter()
        .any(|item| matches!(item, ConversationItem::Reasoning(_))));
    assert!(!items
        .iter()
        .any(|item| matches!(item, ConversationItem::Assistant(_))));
    let raw = std::fs::read_to_string(spawned.chat.path()).unwrap();
    assert!(raw.contains("\"type\":\"reasoning\""));
}

#[tokio::test]
async fn empty_chat_completions_is_turn_empty() {
    let spawned = spawn_session(
        vec![completed_items(vec![])],
        cc_wiring(),
        Arc::new(AtomicPermission::deny_by_default()),
    )
    .await;
    let outcome = prompt_and_wait(&spawned.handle, "p-empty", "hi").await;
    assert_eq!(outcome, TurnOutcome::Empty);
    let items = spawned.chat.items().await.unwrap();
    assert!(!items
        .iter()
        .any(|item| matches!(item, ConversationItem::Assistant(_))));
}

#[tokio::test]
async fn search_replace_preview_does_not_read_denied_env() {
    let dir = tempfile::tempdir().unwrap();
    let env_path = dir.path().join(".env");
    let marker = "preview-must-not-see-this-body";
    std::fs::write(&env_path, marker).unwrap();
    let policy = SessionPolicy {
        policy: PermissionPolicy::compile(&[PermissionRule {
            action: RuleAction::Deny,
            tool: RuleTool::Read,
            pattern: Some("**/.env".into()),
        }])
        .unwrap(),
        writable_roots: vec![],
        enforce_workspace_boundary: true,
        bash_enforcement: BashEnforcement::Unrestricted,
        sandbox_available: false,
    };
    let cwd = dir.path().to_path_buf();
    let ctx = ToolContext::new(cwd.clone(), CancellationToken::new())
        .with_guards(
            Some(ReadPathGuard::from_policy(&policy, cwd.clone())),
            Some(WritePathGuard::from_policy(&policy, cwd)),
        )
        .with_read_phase(ReadGuardPhase::Preview);
    let args = serde_json::json!({
        "file_path": ".env",
        "old_string": marker,
        "new_string": "replacement",
        "replace_all": false
    });
    let summary = preview_summary(&ctx, "search_replace", &args).await;
    assert!(
        summary.contains("permission denied"),
        "denied preview must not read: {summary}"
    );
    assert!(
        !summary.contains(marker),
        "preview open count must stay 0; body leaked: {summary}"
    );
    assert_eq!(std::fs::read_to_string(&env_path).unwrap(), marker);
}

#[tokio::test]
async fn globstar_env_matches_cwd_and_nested() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    std::fs::create_dir_all(cwd.join("src")).unwrap();
    std::fs::write(cwd.join(".env"), "ROOT=1").unwrap();
    std::fs::write(cwd.join("src/.env"), "NESTED=1").unwrap();
    let policy = sensitive_policy();
    for path in [cwd.join(".env"), cwd.join("src/.env"), cwd.join("./.env")] {
        assert!(
            matches!(
                policy
                    .policy
                    .evaluate(&ToolAccess::Read(Some(path.clone())), cwd),
                Some(nanobuild_tools::PolicyVerdict::Deny(_))
            ),
            "**/.env must match {}",
            path.display()
        );
    }

    let spawned = spawn_session(
        vec![
            completed_with_calls(
                "",
                vec![
                    tool_call("c1", "read_file", r#"{"target_file":".env"}"#),
                    tool_call("c2", "read_file", r#"{"target_file":"src/.env"}"#),
                ],
            ),
            completed_text("denied"),
        ],
        cc_wiring().with_policy(policy),
        Arc::new(AtomicPermission::allow_all()),
    )
    .await;
    std::fs::create_dir_all(spawned.cwd.join("src")).unwrap();
    std::fs::write(spawned.cwd.join(".env"), "ROOT=1").unwrap();
    std::fs::write(spawned.cwd.join("src/.env"), "NESTED=1").unwrap();
    let outcome = prompt_and_wait(&spawned.handle, "p1", "read env").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "denied".into()
        }
    );
    let results: Vec<String> = spawned
        .chat
        .items()
        .await
        .unwrap()
        .iter()
        .filter_map(|item| match item {
            ConversationItem::ToolResult(result) => Some(result.content.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 2, "{results:?}");
    assert!(
        results
            .iter()
            .all(|content| content.starts_with("permission denied")),
        "{results:?}"
    );
    assert!(!results.iter().any(|content| content.contains("ROOT=1")));
    assert!(!results.iter().any(|content| content.contains("NESTED=1")));
}

#[tokio::test]
async fn session_list_excludes_rewind_sidecar() {
    let dir = tempfile::tempdir().unwrap();
    let id = Uuid::now_v7();
    let session = dir.path().join(format!("{id}.jsonl"));
    std::fs::write(&session, "{\"type\":\"system\",\"content\":\"sys\"}\n").unwrap();
    let sidecar = rewind_points_path(&session);
    std::fs::write(&sidecar, "{\"prompt_index\":1}\n").unwrap();
    assert!(sidecar
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(".rewind_points")));
    let listed = list_session_paths(dir.path()).unwrap();
    assert_eq!(listed, vec![session]);
    assert!(!listed.iter().any(|path| path == &sidecar));
}

#[tokio::test]
async fn grep_does_not_taint_checkpoint() {
    let spawned = spawn_allowed(vec![
        completed_with_calls(
            "",
            vec![tool_call(
                "c1",
                "write_file",
                r#"{"path":"note.txt","content":"v1"}"#,
            )],
        ),
        completed_text("wrote v1"),
        completed_with_calls(
            "",
            vec![
                tool_call("c2", "grep", r#"{"pattern":"x"}"#),
                tool_call("c3", "write_file", r#"{"path":"note.txt","content":"v2"}"#),
            ],
        ),
        completed_text("grepped"),
    ])
    .await;
    for i in 0..300 {
        std::fs::write(spawned.cwd.join(format!("f{i}.txt")), "x").unwrap();
    }
    assert_eq!(
        prompt_and_wait(&spawned.handle, "p1", "create").await,
        TurnOutcome::Completed {
            final_text: "wrote v1".into()
        }
    );
    assert_eq!(
        prompt_and_wait(&spawned.handle, "p2", "grep then edit").await,
        TurnOutcome::Completed {
            final_text: "grepped".into()
        }
    );
    let loaded = load_points(&rewind_points_path(&spawned.chat.path()))
        .await
        .unwrap();
    let grep_point = loaded
        .iter()
        .find(|point| point.prompt_index == 2)
        .expect("prompt 2 checkpoint");
    assert!(
        grep_point.taints.is_empty(),
        "grep must not taint checkpoint: {:?}",
        grep_point.taints
    );
    assert_eq!(
        std::fs::read_to_string(spawned.cwd.join("note.txt")).unwrap(),
        "v2"
    );
    let report = rewind_and_wait(&spawned.handle, Some(2)).await;
    assert!(
        report.conflicts.is_empty() && report.taints.is_empty(),
        "{report:?}"
    );
    assert_eq!(
        std::fs::read_to_string(spawned.cwd.join("note.txt")).unwrap(),
        "v1"
    );
}

#[tokio::test]
async fn compact_keeps_scaled_authoritative_total() {
    let spawned = spawn_allowed(vec![
        completed_with_usage("a1", 10_000),
        completed_with_usage("a2", 10_000),
        completed_with_usage("a3", 10_000),
        completed_text("summary"),
    ])
    .await;
    for (id, text) in [("p1", "u1"), ("p2", "u2"), ("p3", "u3")] {
        assert_eq!(
            prompt_and_wait(&spawned.handle, id, text).await,
            TurnOutcome::Completed {
                final_text: format!("a{}", id.chars().last().unwrap())
            }
        );
    }
    let before = spawned.chat.usage_snapshot().await.unwrap();
    assert_eq!(before.authoritative_total, Some(10_000));
    assert_eq!(compact_and_wait(&spawned.handle).await, Ok(true));
    let after = spawned.chat.usage_snapshot().await.unwrap();
    assert!(
        after.authoritative_total.is_some(),
        "compact must keep scaled Complete baseline: {after:?}"
    );
    assert!(after.authoritative_total.unwrap() <= 10_000, "{after:?}");
}

#[tokio::test]
async fn rewind_target_uses_prompt_index_not_user_ordinal() {
    let spawned = spawn_allowed(vec![
        completed_text("a1"),
        completed_text("a2"),
        completed_text("a3"),
        completed_text("summary"),
    ])
    .await;
    for (id, text) in [("p1", "u1"), ("p2", "u2"), ("p3", "u3")] {
        assert_eq!(
            prompt_and_wait(&spawned.handle, id, text).await,
            TurnOutcome::Completed {
                final_text: format!("a{}", id.chars().last().unwrap())
            }
        );
    }
    assert_eq!(
        user_indices(&spawned.chat.items().await.unwrap()),
        vec![1, 2, 3]
    );
    assert_eq!(compact_and_wait(&spawned.handle).await, Ok(true));
    let compacted = spawned.chat.items().await.unwrap();
    assert_eq!(user_indices(&compacted), vec![2, 3]);
    let report = rewind_and_wait(&spawned.handle, Some(3)).await;
    assert!(
        report.conflicts.is_empty() && report.taints.is_empty(),
        "{report:?}"
    );
    assert_eq!(report.target, Some(3));
    let rewound = spawned.chat.items().await.unwrap();
    assert_eq!(user_indices(&rewound), vec![2]);
    assert!(!rewound.iter().any(|item| {
        matches!(item, ConversationItem::User(user) if user.prompt_index == Some(3))
    }));
}

#[tokio::test]
async fn delete_file_roundtrips_through_checkpoint_and_rewind() {
    let spawned = spawn_allowed(vec![
        completed_with_calls(
            "",
            vec![tool_call("c1", "delete_file", r#"{"path":"keep.txt"}"#)],
        ),
        completed_text("deleted"),
    ])
    .await;
    let path = spawned.cwd.join("keep.txt");
    std::fs::write(&path, "restorable-bytes").unwrap();
    #[cfg(unix)]
    let original_mode = {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o640);
        std::fs::set_permissions(&path, perms).unwrap();
        std::fs::metadata(&path).unwrap().permissions().mode()
    };
    assert_eq!(
        prompt_and_wait(&spawned.handle, "p1", "delete").await,
        TurnOutcome::Completed {
            final_text: "deleted".into()
        }
    );
    assert!(!path.exists());
    let loaded = load_points(&rewind_points_path(&spawned.chat.path()))
        .await
        .unwrap();
    let before = loaded[0]
        .before
        .values()
        .find(|snap| snap.path.file_name() == path.file_name())
        .expect("delete before");
    assert_eq!(before.content.as_deref(), Some("restorable-bytes"));
    let after = loaded[0]
        .after
        .values()
        .find(|snap| snap.path.file_name() == path.file_name())
        .expect("delete after");
    assert!(after.content.is_none());
    let report = rewind_and_wait(&spawned.handle, Some(1)).await;
    assert!(
        report.conflicts.is_empty() && report.taints.is_empty(),
        "{report:?}"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "restorable-bytes");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode(),
            original_mode
        );
    }
}
