use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use chat::ChatStateHandle;
use protocol::{ApiBackend, ConversationItem, ImageRef, ProviderScope, ToolCall};
use sampler::scripted_handle;
use schemars::JsonSchema;
use serde::Deserialize;
use shell::session::tool_calls::{execute_tool_calls, ToolBatch};
use shell::{session_event_channel, TurnCtx};
use tokio_util::sync::CancellationToken;
use tools::{
    AtomicPermission, BashEnforcement, PermissionPolicy, SessionPolicy, Tool, ToolBridge,
    ToolContext, ToolRunResult,
};

#[derive(Debug, Deserialize, JsonSchema)]
struct EmptyArgs {}

struct FixedTool {
    id: &'static str,
    result: ToolRunResult,
}

#[async_trait]
impl Tool for FixedTool {
    type Args = EmptyArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        self.id
    }

    fn description(&self) -> &'static str {
        "image result fixture"
    }

    async fn run(&self, _ctx: &ToolContext, _args: Self::Args) -> Self::Output {
        self.result.clone()
    }
}

fn empty_policy() -> SessionPolicy {
    SessionPolicy {
        policy: PermissionPolicy::compile(&[]).unwrap(),
        writable_roots: vec![],
        enforce_workspace_boundary: true,
        bash_enforcement: BashEnforcement::Unrestricted,
        sandbox_available: false,
    }
}

async fn turn_ctx(cwd: PathBuf, bridge: Arc<ToolBridge>) -> (TurnCtx, ChatStateHandle) {
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(vec![]);
    let (events, _rx) = session_event_channel();
    *bridge.shell_state().lock().expect("shell cwd") = tools::ShellState::new(cwd.clone());
    let ctx = TurnCtx {
        workspace: None,
        sampler_events: Arc::new(tokio::sync::Mutex::new(sampler.subscribe())),
        sampler,
        current_request_id: Arc::new(std::sync::Mutex::new(None)),
        chat: chat.clone(),
        bridge,
        permission: Arc::new(AtomicPermission::allow_all()),
        provider_scope: ProviderScope::new(ApiBackend::ChatCompletions, "test", "gpt-5"),
        policy: empty_policy(),
        events,
        max_turns: None,
        rewind: Arc::new(shell::RewindState::new(cwd.join("session.jsonl"))),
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
        tasks_coordinator: TurnCtx::idle_tasks_coordinator(),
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
    (ctx, chat)
}

fn tool_results(items: &[ConversationItem]) -> Vec<&protocol::ToolResultItem> {
    items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::ToolResult(result) => Some(result),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn tool_result_keeps_image_ref_apart_from_text() {
    let dir = tempfile::tempdir().unwrap();
    let snap = ImageRef::path("/tmp/snap.png");
    let mut bridge = ToolBridge::new();
    bridge.register(FixedTool {
        id: "read_file",
        result: ToolRunResult::new(true, "note", "sum").with_images(vec![snap.clone()]),
    });
    bridge.register(FixedTool {
        id: "list_dir",
        result: ToolRunResult::new(true, "plain", "sum"),
    });
    let (ctx, chat) = turn_ctx(dir.path().to_path_buf(), Arc::new(bridge)).await;
    let tools = ctx.bridge.snapshot();
    let batch = execute_tool_calls(
        vec![
            ToolCall {
                id: "img".into(),
                name: "read_file".into(),
                arguments: r#"{"file_path":"a.png"}"#.into(),
            },
            ToolCall {
                id: "txt".into(),
                name: "list_dir".into(),
                arguments: r#"{"file_path":"."}"#.into(),
            },
        ],
        &ctx,
        &CancellationToken::new(),
        &tools,
    )
    .await;
    assert!(matches!(batch, ToolBatch::Continue), "{batch:?}");

    let items = chat.items().await.unwrap();
    let results = tool_results(&items);
    assert_eq!(results.len(), 2, "{items:?}");
    assert_eq!(results[0].tool_call_id, "img");
    assert_eq!(results[0].content, "note");
    assert!(!results[0].content.contains("/tmp/snap.png"));
    assert_eq!(results[0].images, vec![snap]);
    assert_eq!(results[1].tool_call_id, "txt");
    assert_eq!(results[1].content, "plain");
    assert!(results[1].images.is_empty());

    let with_images =
        serde_json::to_value(ConversationItem::ToolResult(results[0].clone())).unwrap();
    assert_eq!(with_images["content"], "note");
    assert_eq!(with_images["images"][0]["path"], "/tmp/snap.png");
    let without_images =
        serde_json::to_value(ConversationItem::ToolResult(results[1].clone())).unwrap();
    assert!(without_images.get("images").is_none(), "{without_images}");
}
