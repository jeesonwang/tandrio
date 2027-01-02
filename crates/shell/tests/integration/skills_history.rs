use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chat::ChatStateHandle;
use protocol::conversation::chat_completions::encode_chat_completions;
use protocol::conversation::messages::encode_messages;
use protocol::conversation::responses::encode_responses;
use protocol::{
    ApiBackend, AssistantItem, ConversationItem, ConversationRequest, ConversationResponse,
    InvocationOutcome, ProviderScope, SkillInvocationDisplay, ToolCall, ToolResultItem, UserItem,
};
use sampler::{scripted_handle, SamplingEvent, ScriptedResponse};
use shell::{
    session_event_channel, AgentHost, FollowUpRoute, SessionCommand, SessionWiring, TurnCtx,
    TurnOutcome,
};
use skills::{discover, DiscoveryRoots, SkillCatalog, SkillsConfig};
use tokio::sync::oneshot;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tools::{AtomicPermission, ToolBridge, ToolContext};

fn test_scope() -> ProviderScope {
    ProviderScope::new(ApiBackend::ChatCompletions, "test", "gpt-5")
}

fn write_skill(dir: &Path, name: &str, description: &str, body: &str) -> PathBuf {
    let skill_dir = dir.join(".tandrio").join("skills").join(name);
    fs::create_dir_all(&skill_dir).unwrap();
    let path = skill_dir.join("SKILL.md");
    fs::write(
        &path,
        format!("---\nname: {name}\ndescription: {description}\n---\n{body}\n"),
    )
    .unwrap();
    path
}

fn catalog_at(cwd: &Path) -> SkillCatalog {
    discover(
        &DiscoveryRoots {
            cwd: cwd.to_path_buf(),
            git_root: None,
            user_dir: None,
            home: None,
            config_dir: None,
        },
        &SkillsConfig::default(),
    )
    .unwrap()
}

#[test]
fn skill_catalog_requires_a_reachable_loader() {
    let dir = tempfile::tempdir().unwrap();
    write_skill(dir.path(), "audit", "Audit current diff", "workflow");
    let catalog = Arc::new(catalog_at(dir.path()));
    let mut bridge = ToolBridge::mvp()
        .with_tools_config(tools::ToolsConfig::default().with_eager(["read_file"]));
    let context = |bridge: &ToolBridge| {
        shell::build_turn_extension_context(&catalog, true, &bridge.snapshot())
    };
    assert!(!context(&bridge).contains("<skill_catalog>"));
    bridge.register_skill_loader(catalog.clone());
    assert!(bridge.snapshot().is_deferred_and_hidden("load_skill"));
    let rendered = context(&bridge);
    let (skills, deferred) = rendered.split_once("<deferred_tools>").unwrap();
    assert!(skills.contains("<skill_catalog>"));
    assert!(skills.contains("Use `load_skill`"));
    assert!(deferred.contains(
        "Load a requested or clearly applicable skill by exact catalog name before starting its workflow."
    ));
    let restricted = bridge.with_tool_scope(tools::ToolScope::AllowSet(
        ["read_file".into(), "load_skill".into()].into(),
    ));
    assert!(restricted.snapshot().is_deferred_and_hidden("load_skill"));
    assert!(!restricted.snapshot().is_bridge_available());
    assert!(context(&restricted).is_empty());
}

fn chmod_file(path: &Path, mode: u32) {
    let mut perms = fs::metadata(path).unwrap().permissions();
    perms.set_mode(mode);
    fs::set_permissions(path, perms).unwrap();
}

fn skill_display() -> serde_json::Value {
    serde_json::json!({
        "type": "skill",
        "data": {
            "version": 1,
            "name": "review",
            "source": "project",
            "base_directory": "/repo/.tandrio/skills/review",
            "args_preview": "src",
            "body_preview": "OLD_BODY preview",
            "body_truncated": false
        }
    })
}

fn sample_invocation() -> SkillInvocationDisplay {
    SkillInvocationDisplay {
        version: 1,
        name: "review".into(),
        source: "project".into(),
        base_directory: "/repo/.tandrio/skills/review".into(),
        original_input: "/review src".into(),
        args_preview: "src".into(),
        body_preview: "OLD_BODY preview".into(),
        body_truncated: false,
    }
}

async fn loader_ctx(
    cwd: PathBuf,
    catalog: Arc<SkillCatalog>,
) -> (
    TurnCtx,
    ChatStateHandle,
    PathBuf,
    shell::SessionEventReceiver,
) {
    let mut bridge = ToolBridge::mvp();
    bridge.register_skill_loader(catalog);
    let bridge = Arc::new(bridge);
    *bridge.shell_state().lock().expect("shell cwd") = tools::ShellState::new(cwd.clone());
    let session_path = cwd.join("session.jsonl");
    let chat = ChatStateHandle::spawn(session_path.clone(), "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(vec![]);
    let (events, rx) = session_event_channel();
    let ctx = TurnCtx {
        workspace: None,
        sampler_events: Arc::new(tokio::sync::Mutex::new(sampler.subscribe())),
        sampler,
        current_request_id: Arc::new(std::sync::Mutex::new(None)),
        chat: chat.clone(),
        bridge,
        permission: Arc::new(AtomicPermission::allow_all()),
        provider_scope: test_scope(),
        policy: tools::SessionPolicy {
            policy: Default::default(),
            writable_roots: vec![],
            enforce_workspace_boundary: true,
            bash_enforcement: tools::BashEnforcement::Unrestricted,
            sandbox_available: false,
        },
        events,
        max_turns: None,
        rewind: Arc::new(shell::RewindState::new(session_path.clone())),
        compact: shell::CompactPolicy::new(),
        cwd,
        extensions: shell::ExtensionOps::disabled(),
        cmd_tx: tokio::sync::mpsc::unbounded_channel().0,
        test_hooks: Default::default(),
        accepts_images: true,
        routes: Vec::new(),
        default_thinking_level: protocol::ThinkingLevel::Medium,
        route_name: String::new(),
        reasoning: false,
        thinking_level: TurnCtx::idle_thinking_level(),
        thinking_map: std::collections::BTreeMap::new(),
        sampling_blocked: false,
        startup_route: None,
        live_route: None,
        steer_note: shell::INTERJECTION_NOTE,
        resume_queue_after_cancel: false,
        changes: None,
        executor_session_id: String::new(),
        change_turn: shell::TurnCtx::idle_change_turn(),
        background_task_auto_wake: true,
        finish_policy: tools::FinishPolicy::InteractiveRoot,
        tasks_coordinator: shell::TurnCtx::idle_tasks_coordinator(),
        inbox_drainer: None,
        turn_key: None,
        current_turn_id: TurnCtx::idle_current_turn_id(),
        live_root_policy: None,
        caller_taint: None,
        event_correlation: None,
        tandrio_home: None,
        protected_skill_roots: Vec::new(),
        repo_root: None,
        auto_title_enabled: false,
        aux_model: TurnCtx::idle_aux_model(),
        effort_auto: TurnCtx::idle_effort_auto(),
        agents_md_enabled: true,
        discovery_files: None,
        role_catalog: TurnCtx::idle_role_catalog(),
        system_prompt_spec: None,
        agents_md_dirty: TurnCtx::idle_agents_md_dirty(),
        agents_md_dirty_epoch: TurnCtx::idle_agents_md_dirty_epoch(),
        request_surfaces: TurnCtx::idle_request_surfaces(),
        inherited_fork_surface: None,
        workspace_trust_source: None,
        pending_approval_guidance: TurnCtx::idle_pending_approval_guidance(),
        context_state: Default::default(),
    };
    (ctx, chat, session_path, rx)
}

async fn call_load_skill(ctx: &TurnCtx, call_id: &str, args: &str) {
    let result = ctx
        .bridge
        .call(
            ToolContext::new(ctx.cwd.clone(), CancellationToken::new()),
            "load_skill",
            serde_json::json!({"name": "review", "args": args}),
            call_id,
        )
        .await;
    ctx.chat
        .push_tool_result(ToolResultItem {
            tool_call_id: call_id.into(),
            content: result.prompt_text,
            images: Vec::new(),
            ok: Some(result.ok),
            display: result
                .display
                .as_ref()
                .map(serde_json::to_value)
                .transpose()
                .unwrap(),
            outcome: Some(result.outcome),
            control: None,
        })
        .await
        .unwrap();
}

#[allow(clippy::type_complexity)]
fn tool_contents(
    items: &[ConversationItem],
) -> Vec<(
    String,
    bool,
    Option<InvocationOutcome>,
    String,
    Option<serde_json::Value>,
)> {
    items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::ToolResult(result) => Some((
                result.tool_call_id.clone(),
                result.ok.unwrap_or(false),
                result.outcome,
                result.content.clone(),
                result.display.clone(),
            )),
            _ => None,
        })
        .collect()
}

fn completed_text(text: &str) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(text, vec![]),
    }])
}

fn completed_compact_summary(marker: &str) -> ScriptedResponse {
    completed_text(&format!(
        "<summary>\n{marker}\n{}\n</summary>",
        sampler::scripted::summary_body(500)
    ))
}

async fn compact_and_wait(handle: &shell::SessionHandle) -> Result<bool, String> {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Compact {
        focus: None,
        respond_to: tx,
    });
    timeout(Duration::from_secs(8), rx)
        .await
        .expect("compact oneshot timed out")
        .unwrap()
}

async fn rewind_and_wait(
    handle: &shell::SessionHandle,
    target: Option<u64>,
) -> shell::RewindReport {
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

async fn prompt_and_wait(
    handle: &shell::SessionHandle,
    prompt_id: &str,
    text: &str,
) -> TurnOutcome {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: prompt_id.into(),
        text: text.into(),
        route: FollowUpRoute::Queue,
        respond_to: tx,
        image_spans: Vec::new(),
    });
    timeout(Duration::from_secs(8), rx)
        .await
        .expect("prompt oneshot timed out")
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_keeps_saved_load_skill_body_after_disk_change() {
    let tmp = tempfile::tempdir().unwrap();
    let skill_path = write_skill(tmp.path(), "review", "Review the diff.", "OLD_BODY keep me");
    let catalog = Arc::new(catalog_at(tmp.path()));
    let (ctx, chat, session_path, _rx) = loader_ctx(tmp.path().to_path_buf(), catalog).await;
    call_load_skill(&ctx, "c1", "HEAD").await;

    let saved = tool_contents(&chat.items().await.unwrap());
    assert_eq!(saved.len(), 1);
    assert!(saved[0].1, "{}", saved[0].3);
    assert_eq!(saved[0].2, Some(InvocationOutcome::Succeeded));
    assert!(saved[0].3.contains("OLD_BODY keep me"));
    assert!(saved[0].4.is_some());
    drop(ctx);
    chat.shutdown_history().await.unwrap();
    drop(chat);

    fs::write(
        &skill_path,
        "---\nname: review\ndescription: Review the diff.\n---\nNEW_BODY should not leak\n",
    )
    .unwrap();
    chmod_file(&skill_path, 0o000);

    let loaded = ChatStateHandle::load(session_path, "sys".into())
        .await
        .unwrap();
    let resumed = tool_contents(&loaded.items().await.unwrap());
    assert_eq!(resumed[0].3, saved[0].3);
    assert!(resumed[0].3.contains("OLD_BODY keep me"));
    assert!(!resumed[0].3.contains("NEW_BODY"));
    assert_eq!(resumed[0].4, saved[0].4);
    chmod_file(&skill_path, 0o644);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_load_after_change_is_changed_until_reload() {
    let tmp = tempfile::tempdir().unwrap();
    let skill_path = write_skill(tmp.path(), "review", "Review the diff.", "OLD_BODY");
    let catalog = Arc::new(catalog_at(tmp.path()));
    let (ctx, chat, _, _rx) = loader_ctx(tmp.path().to_path_buf(), Arc::clone(&catalog)).await;
    call_load_skill(&ctx, "c1", "").await;
    assert!(tool_contents(&chat.items().await.unwrap())[0]
        .3
        .contains("OLD_BODY"));

    fs::write(
        &skill_path,
        "---\nname: review\ndescription: Review the diff.\n---\nNEW_BODY after reload\n",
    )
    .unwrap();

    call_load_skill(&ctx, "c2", "").await;
    let contents = tool_contents(&chat.items().await.unwrap());
    assert!(!contents[1].1, "{}", contents[1].3);
    assert!(
        contents[1].3.to_lowercase().contains("changed") || contents[1].3.contains("Skill changed"),
        "expected Changed, got {}",
        contents[1].3
    );
    assert!(!contents[1].3.contains("NEW_BODY after reload"));

    ctx.bridge
        .replace_skill_loader(Arc::new(catalog_at(tmp.path())));
    call_load_skill(&ctx, "c3", "").await;
    let contents = tool_contents(&chat.items().await.unwrap());
    assert!(contents[2].1, "{}", contents[2].3);
    assert!(contents[2].3.contains("NEW_BODY after reload"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compact_dropping_old_body_can_load_again() {
    let tmp = tempfile::tempdir().unwrap();
    let skill_path = write_skill(
        tmp.path(),
        "review",
        "Review the diff.",
        "OLD_BODY compact me",
    );
    let catalog = Arc::new(catalog_at(tmp.path()));
    let (ctx, chat, _, _rx) = loader_ctx(tmp.path().to_path_buf(), Arc::clone(&catalog)).await;
    chat.push_indexed_user_message("first".into(), 1)
        .await
        .unwrap();
    chat.push_assistant(AssistantItem {
        content: String::new(),
        tool_calls: vec![ToolCall {
            id: "c1".into(),
            name: "load_skill".into(),
            arguments: r#"{"name":"review"}"#.into(),
        }],
        created_at: None,
        display: None,
        phase: None,
        responses_tool_ids_paired: None,
    })
    .await
    .unwrap();
    call_load_skill(&ctx, "c1", "").await;
    chat.push_indexed_user_message("second".into(), 2)
        .await
        .unwrap();
    chat.push_assistant(AssistantItem {
        content: "a2".into(),
        tool_calls: vec![],
        created_at: None,
        display: None,
        phase: None,
        responses_tool_ids_paired: None,
    })
    .await
    .unwrap();
    chat.push_indexed_user_message("third".into(), 3)
        .await
        .unwrap();
    chat.push_assistant(AssistantItem {
        content: "a3".into(),
        tool_calls: vec![],
        created_at: None,
        display: None,
        phase: None,
        responses_tool_ids_paired: None,
    })
    .await
    .unwrap();
    assert!(chat
        .items()
        .await
        .unwrap()
        .iter()
        .any(|item| matches!(item, ConversationItem::ToolResult(r) if r.content.contains("OLD_BODY compact me"))));

    let (sampler, _) = scripted_handle(vec![completed_compact_summary("summary")]);
    let handle = AgentHost::new_session_with_handles(
        tmp.path().to_path_buf(),
        sampler,
        chat.clone(),
        Arc::new(AtomicPermission::allow_all()),
        SessionWiring::new(test_scope()),
    );
    assert_eq!(compact_and_wait(&handle).await, Ok(true));
    let compacted = chat.items().await.unwrap();
    assert!(
        compacted.iter().all(|item| match item {
            ConversationItem::ToolResult(result) => !result.content.contains("OLD_BODY compact me"),
            ConversationItem::User(user) => !user.content.contains("OLD_BODY compact me"),
            _ => true,
        }),
        "compact must drop the old skill body: {compacted:?}"
    );

    fs::write(
        &skill_path,
        "---\nname: review\ndescription: Review the diff.\n---\nNEW_BODY after compact\n",
    )
    .unwrap();
    ctx.bridge
        .replace_skill_loader(Arc::new(catalog_at(tmp.path())));
    call_load_skill(&ctx, "c-after", "").await;
    let loaded = tool_contents(&chat.items().await.unwrap());
    let last = loaded.last().unwrap();
    assert!(last.1, "{}", last.3);
    assert!(last.3.contains("NEW_BODY after compact"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rewind_does_not_load_skill_files() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().to_path_buf();
    let skill_path = write_skill(&cwd, "review", "Review the diff.", "OLD_BODY rewind");
    let catalog = Arc::new(catalog_at(&cwd));
    let (ctx, chat, _, _rx) = loader_ctx(cwd.clone(), catalog).await;
    let first_index = chat.reserve_prompt_index().await.unwrap();
    chat.push_indexed_user_message("before".into(), first_index)
        .await
        .unwrap();
    chat.push_assistant(AssistantItem {
        content: String::new(),
        tool_calls: vec![ToolCall {
            id: "c1".into(),
            name: "load_skill".into(),
            arguments: r#"{"name":"review"}"#.into(),
        }],
        created_at: None,
        display: None,
        phase: None,
        responses_tool_ids_paired: None,
    })
    .await
    .unwrap();
    call_load_skill(&ctx, "c1", "").await;
    drop(ctx);

    let (sampler, _) = scripted_handle(vec![completed_text("later")]);
    let handle = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat.clone(),
        Arc::new(AtomicPermission::allow_all()),
        SessionWiring::new(test_scope()),
    );
    assert_eq!(
        prompt_and_wait(&handle, "p2", "next").await,
        TurnOutcome::Completed {
            final_text: "later".into()
        }
    );
    chmod_file(&skill_path, 0o000);
    let report = rewind_and_wait(&handle, Some(2)).await;
    assert_eq!(report.message, "rewound", "{report:?}");
    let items = chat.items().await.unwrap();
    assert!(items
        .iter()
        .any(|item| matches!(item, ConversationItem::ToolResult(r) if r.content.contains("OLD_BODY rewind"))));
    chmod_file(&skill_path, 0o644);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_jsonl_without_extension_fields_still_loads() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let system = serde_json::to_string(&ConversationItem::system("sys")).unwrap();
    let user = serde_json::to_string(&ConversationItem::user("hi")).unwrap();
    let assistant = serde_json::to_string(&ConversationItem::assistant("ok", vec![])).unwrap();
    let tool = r#"{"type":"tool_result","tool_call_id":"c1","content":"old result"}"#;
    std::fs::write(&path, format!("{system}\n{user}\n{assistant}\n{tool}\n")).unwrap();

    let chat = ChatStateHandle::load(path, "sys".into()).await.unwrap();
    let items = chat.items().await.unwrap();
    assert_eq!(items.len(), 4);
    match &items[3] {
        ConversationItem::ToolResult(result) => {
            assert_eq!(result.content, "old result");
            assert!(result.outcome.is_none());
            assert!(result.display.is_none());
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn skill_invocation_outcome_display_round_trip_and_provider_omits_ui() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    let user = ConversationItem::User(UserItem {
        client_message: None,
        content: "FULL_CONTENT loaded skill body".into(),
        images: Vec::new(),
        prompt_index: Some(1),
        skill_invocation: Some(sample_invocation()),
        created_at: None,
        interjection: false,
        user_authored_text: None,
    });
    chat.push_item(user.clone()).await.unwrap();
    chat.push_assistant(AssistantItem {
        content: String::new(),
        tool_calls: vec![ToolCall {
            id: "c1".into(),
            name: "load_skill".into(),
            arguments: r#"{"name":"review","args":"src"}"#.into(),
        }],
        created_at: None,
        display: None,
        phase: None,
        responses_tool_ids_paired: None,
    })
    .await
    .unwrap();
    chat.push_tool_result(ToolResultItem {
        tool_call_id: "c1".into(),
        content: "FULL_CONTENT loaded skill body".into(),
        images: Vec::new(),
        ok: Some(true),
        display: Some(skill_display()),
        outcome: Some(InvocationOutcome::Succeeded),
        control: None,
    })
    .await
    .unwrap();
    chat.shutdown_history().await.unwrap();
    drop(chat);

    let loaded = ChatStateHandle::load(path, "sys".into()).await.unwrap();
    let items = loaded.items().await.unwrap();
    match &items[1] {
        ConversationItem::User(item) => {
            assert_eq!(item.content, "FULL_CONTENT loaded skill body");
            assert_eq!(
                item.skill_invocation.as_ref().unwrap().original_input,
                "/review src"
            );
            assert_eq!(
                item.skill_invocation.as_ref().unwrap().body_preview,
                "OLD_BODY preview"
            );
        }
        other => panic!("{other:?}"),
    }
    match &items[3] {
        ConversationItem::ToolResult(item) => {
            assert_eq!(item.outcome, Some(InvocationOutcome::Succeeded));
            assert_eq!(item.display, Some(skill_display()));
        }
        other => panic!("{other:?}"),
    }

    let req = loaded
        .build_request(vec![], test_scope())
        .await
        .unwrap()
        .request;
    let bodies = [
        encode_chat_completions(&req).unwrap().to_string(),
        encode_responses(&ConversationRequest {
            provider_scope: ProviderScope::new(ApiBackend::Responses, "openai", "gpt-test"),
            model: "gpt-test".into(),
            ..(*req).clone()
        })
        .unwrap()
        .to_string(),
        encode_messages(&ConversationRequest {
            provider_scope: ProviderScope::new(ApiBackend::Messages, "anthropic", "claude-test"),
            model: "claude-test".into(),
            ..(*req).clone()
        })
        .unwrap()
        .to_string(),
    ];
    for encoded in bodies {
        assert!(
            !encoded.contains("skill_invocation"),
            "encoder leaked skill_invocation: {encoded}"
        );
        assert!(!encoded.contains("original_input"), "{encoded}");
        assert!(!encoded.contains("body_preview"), "{encoded}");
        assert!(!encoded.contains("\"display\""), "{encoded}");
        assert!(
            encoded.contains("FULL_CONTENT loaded skill body"),
            "model still needs the saved body: {encoded}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn user_slash_keeps_full_content_and_uses_saved_snapshot() {
    let tmp = tempfile::tempdir().unwrap();
    let skill_path = write_skill(tmp.path(), "review", "Review the diff.", "LIVE_FILE_BODY");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    chat.push_item(ConversationItem::User(UserItem {
        client_message: None,
        content: "FULL_SLASH_BODY from load".into(),
        images: Vec::new(),
        prompt_index: Some(1),
        skill_invocation: Some(sample_invocation()),
        created_at: None,
        interjection: false,
        user_authored_text: None,
    }))
    .await
    .unwrap();
    chat.shutdown_history().await.unwrap();
    drop(chat);

    fs::write(
        &skill_path,
        "---\nname: review\ndescription: Review the diff.\n---\nSHOULD_NOT_BE_READ\n",
    )
    .unwrap();
    chmod_file(&skill_path, 0o000);

    let loaded = ChatStateHandle::load(path, "sys".into()).await.unwrap();
    let items = loaded.items().await.unwrap();
    match &items[1] {
        ConversationItem::User(item) => {
            assert_eq!(item.content, "FULL_SLASH_BODY from load");
            assert!(!item.content.contains("SHOULD_NOT_BE_READ"));
            let invocation = item.skill_invocation.as_ref().unwrap();
            assert_eq!(invocation.original_input, "/review src");
            assert_eq!(invocation.body_preview, "OLD_BODY preview");
            assert_ne!(item.content, invocation.original_input);
        }
        other => panic!("slash must stay a user item, not a tool bubble: {other:?}"),
    }
    chmod_file(&skill_path, 0o644);
}
