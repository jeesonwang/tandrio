use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::oneshot;
use tokio::time::timeout;

use chat::ChatStateHandle;
use protocol::{
    encode_chat_completions, ApiBackend, ConversationItem, ConversationRequest,
    ConversationResponse, ProviderScope, ToolCall,
};
use sampler::{scripted_handle, SamplingEvent, ScriptedResponse};
use shell::{
    AgentHost, FollowUpRoute, SessionCommand, SessionEvent, SessionHandle, SessionWiring,
    TurnOutcome,
};
use tools::{AtomicPermission, PermissionDecision, PermissionGrant, PermissionHandle};

fn test_wiring() -> SessionWiring {
    SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        "gpt-5",
    ))
}

fn test_sampler_config() -> sampler::SamplerConfig {
    sampler::SamplerConfig {
        base_url: "https://example.invalid/v1".into(),
        api_key: Some("k".into()),
        model: "gpt-5".into(),
        api_backend: ApiBackend::ChatCompletions,
        auth_scheme: protocol::AuthScheme::Bearer,
        headers: Vec::new(),
        header_values: Default::default(),
        command_cwd: None,
        query_params: Vec::new(),
        context_window: 256_000,
        context_window_overridden: true,
        max_completion_tokens: 8_192,
        max_completion_tokens_overridden: true,
        parallel_tool_calls: None,
        parallel_tool_calls_overridden: true,
        auto_compact_threshold_percent: 85,
        model_discovery: false,
        models_url: None,
        models_inherit_request_config: false,
        prompt_cache: Default::default(),
        prompt_cache_overrides: Default::default(),
        include_stream_options: true,
        accepts_images: true,
        generation: 0,
        provider_scope: ProviderScope::new(ApiBackend::ChatCompletions, "test", "gpt-5"),
    }
}

fn tool_call(id: &str, name: &str, arguments: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: arguments.into(),
    }
}

fn completed_with_calls(content: &str, tool_calls: Vec<ToolCall>) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(content, tool_calls),
    }])
}

fn completed_text(text: &str) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(text, vec![]),
    }])
}

fn write(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

struct HangAfterAllowPermission {
    bypass: AtomicBool,
    accept_edits: AtomicBool,
    grants: Mutex<Vec<PermissionGrant>>,
    remaining_allows: Mutex<VecDeque<()>>,
}

impl HangAfterAllowPermission {
    fn one_write_then_hang() -> Arc<Self> {
        Arc::new(Self {
            bypass: AtomicBool::new(false),
            accept_edits: AtomicBool::new(false),
            grants: Mutex::new(Vec::new()),
            remaining_allows: Mutex::new(VecDeque::new()),
        })
    }
}

#[async_trait]
impl PermissionHandle for HangAfterAllowPermission {
    async fn request(
        &self,
        _name: &str,
        _summary: &str,
        _grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        if self
            .remaining_allows
            .lock()
            .expect("hang permission")
            .pop_front()
            .is_some()
        {
            return PermissionDecision::Allow;
        }
        std::future::pending::<()>().await;
        PermissionDecision::Cancelled
    }

    fn set_bypass(&self, on: bool) {
        self.bypass.store(on, Ordering::SeqCst);
    }
    fn bypass(&self) -> bool {
        self.bypass.load(Ordering::SeqCst)
    }
    fn set_accept_edits(&self, on: bool) {
        self.accept_edits.store(on, Ordering::SeqCst);
    }
    fn accept_edits(&self) -> bool {
        self.accept_edits.load(Ordering::SeqCst)
    }
    fn grant(&self, grant: PermissionGrant) {
        self.grants.lock().expect("hang grants").push(grant);
    }
    fn is_granted(&self, grant: &PermissionGrant) -> bool {
        self.grants
            .lock()
            .expect("hang grants")
            .iter()
            .any(|stored| stored == grant)
    }
}

async fn spawn_in(
    cwd: std::path::PathBuf,
    scripts: Vec<ScriptedResponse>,
) -> (SessionHandle, ChatStateHandle) {
    spawn_in_with_permission(cwd, scripts, Arc::new(AtomicPermission::deny_by_default())).await
}

async fn spawn_in_with_permission(
    cwd: std::path::PathBuf,
    scripts: Vec<ScriptedResponse>,
    permission: Arc<dyn PermissionHandle>,
) -> (SessionHandle, ChatStateHandle) {
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(scripts);
    let handle =
        AgentHost::new_session_with_handles(cwd, sampler, chat.clone(), permission, test_wiring());
    (handle, chat)
}

async fn prompt_and_wait(h: &SessionHandle, text: &str) -> TurnOutcome {
    let (tx, rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "p1".into(),
        text: text.into(),
        route: FollowUpRoute::Queue,
        respond_to: tx,
        image_spans: Vec::new(),
    });
    timeout(Duration::from_secs(5), rx)
        .await
        .expect("prompt oneshot timed out")
        .unwrap()
}

async fn startup_system(cwd: &Path, wiring: SessionWiring) -> String {
    let (sampler, _) = scripted_handle(vec![]);
    let handle = AgentHost::new_session(
        cwd.to_path_buf(),
        test_sampler_config(),
        Arc::new(AtomicPermission::allow_all()),
        None,
        wiring.with_subagents(false).with_sampler_override(sampler),
    )
    .await
    .unwrap();
    let items = handle.items().await.unwrap();
    let Some(ConversationItem::System(system)) = items.first() else {
        panic!("missing startup system prompt");
    };
    handle.shutdown().await.unwrap();
    handle.shutdown_history().await.unwrap();
    system.content.clone()
}

#[tokio::test]
async fn startup_loads_only_agents_md_in_user_root_leaf_order() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let user_dir = home.join(".tandrio");
    let repo = home.join("repo");
    let leaf = repo.join("pkg");
    fs::create_dir_all(repo.join(".git")).unwrap();
    write(&user_dir.join("AGENTS.md"), "user-home-rule");
    write(&repo.join("AGENTS.md"), "repo-root-rule");
    write(&leaf.join("AGENTS.md"), "leaf-rule");
    write(&home.join("AGENTS.md"), "above-repo-rule");
    write(&repo.join("AGENT.md"), "singular-filename-rule");
    write(&repo.join("Claude.md"), "claude-file-rule");
    write(&repo.join(".cursor/rules/x.md"), "cursor-file-rule");

    let wiring = test_wiring()
        .with_storage(chat::SessionStorageLayout {
            root: tmp.path().join("sessions"),
        })
        .with_skill_roots(Some(user_dir), Some(home), None);
    let system = startup_system(&leaf, wiring).await;
    let user = system.find("user-home-rule").unwrap();
    let root = system.find("repo-root-rule").unwrap();
    let leaf = system.find("leaf-rule").unwrap();
    assert!(user < root && root < leaf, "{system}");
    for path in [
        "$HOME/.tandrio/AGENTS.md",
        "$HOME/repo/AGENTS.md",
        "AGENTS.md",
    ] {
        assert!(system.contains(&format!("<project_instructions path=\"{path}\">")));
    }
    for rule in [
        "above-repo-rule",
        "singular-filename-rule",
        "claude-file-rule",
        "cursor-file-rule",
    ] {
        assert!(!system.contains(rule), "{system}");
    }
}

#[tokio::test]
async fn non_git_startup_loads_cwd_agents_md_only() {
    let tmp = tempfile::tempdir().unwrap();
    let parent = tmp.path().join("parent");
    let cwd = parent.join("cwd");
    write(&parent.join("AGENTS.md"), "parent-only-rule");
    write(&cwd.join("AGENTS.md"), "cwd-only-rule");

    let wiring = test_wiring()
        .with_storage(chat::SessionStorageLayout {
            root: tmp.path().join("sessions"),
        })
        .with_skill_roots(None, None, None);
    let system = startup_system(&cwd, wiring).await;
    assert!(system.contains("cwd-only-rule"), "{system}");
    assert!(!system.contains("parent-only-rule"), "{system}");
}

fn reminder_texts(items: &[ConversationItem]) -> Vec<String> {
    items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::SystemReminder(r) => Some(r.content.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn first_access_outside_cwd_chain_reminds_agents_md_path_only() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join(".git")).unwrap();
    write(&root.join("AGENTS.md"), "root-secret-body");
    write(&root.join("pkg/AGENTS.md"), "pkg-secret-body");
    write(&root.join("pkg/foo.rs"), "fn foo() {}");

    let (h, chat) = spawn_in(
        root.to_path_buf(),
        vec![
            completed_with_calls(
                "",
                vec![tool_call(
                    "c1",
                    "read_file",
                    r#"{"file_path":"pkg/foo.rs"}"#,
                )],
            ),
            completed_text("done"),
        ],
    )
    .await;
    let outcome = prompt_and_wait(&h, "read pkg").await;
    assert!(matches!(outcome, TurnOutcome::Completed { .. }));
    let reminders = reminder_texts(&chat.items().await.unwrap());
    assert!(
        reminders
            .iter()
            .any(|r| r.contains("pkg") && r.contains("AGENTS.md")),
        "{reminders:?}"
    );
    assert!(
        !reminders.iter().any(|r| r.contains("pkg-secret-body")),
        "must be path-only: {reminders:?}"
    );
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn inlined_guidance_does_not_replace_read_evidence_for_an_authorized_overwrite() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("AGENTS.md");
    write(&path, "Original rule");
    let overwrite = |id| {
        tool_call(
            id,
            "write_file",
            r#"{"file_path":"AGENTS.md","content":"New rule"}"#,
        )
    };
    let (sampler, probe) = scripted_handle(vec![
        completed_with_calls("", vec![overwrite("before")]),
        completed_with_calls(
            "",
            vec![tool_call(
                "read",
                "read_file",
                r#"{"file_path":"AGENTS.md"}"#,
            )],
        ),
        completed_with_calls("", vec![overwrite("after")]),
        completed_text("done"),
    ]);
    let wiring = test_wiring()
        .with_storage(chat::SessionStorageLayout {
            root: dir.path().join("sessions"),
        })
        .with_skill_roots(None, None, None)
        .with_subagents(false)
        .with_sampler_override(sampler);
    let handle = AgentHost::new_session(
        dir.path().to_path_buf(),
        test_sampler_config(),
        Arc::new(AtomicPermission::allow_all()),
        None,
        wiring,
    )
    .await
    .unwrap();
    let outcome = prompt_and_wait(&handle, "Replace AGENTS.md with New rule").await;
    assert!(matches!(outcome, TurnOutcome::Completed { .. }));
    let requests = probe.captured_requests();
    assert!(
        matches!(requests[0].items.first(), Some(ConversationItem::System(s))
        if s.content.contains("Original rule") && s.content.contains("for guidance") && s.content.contains("Before overwriting"))
    );
    assert!(requests[1]
        .items
        .iter()
        .any(|item| matches!(item, ConversationItem::ToolResult(r)
        if r.ok == Some(false) && r.content.contains("before overwriting"))));
    assert_eq!(fs::read_to_string(&path).unwrap(), "New rule");
    handle.shutdown().await.unwrap();
    handle.shutdown_history().await.unwrap();
}

#[tokio::test]
async fn no_git_does_not_discover_runtime_agents_md() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    write(&cwd.join("pkg/AGENTS.md"), "pkg-secret-body");
    write(&cwd.join("pkg/foo.rs"), "fn foo() {}");

    let (h, chat) = spawn_in(
        cwd.to_path_buf(),
        vec![
            completed_with_calls(
                "",
                vec![tool_call(
                    "c1",
                    "read_file",
                    r#"{"file_path":"pkg/foo.rs"}"#,
                )],
            ),
            completed_text("done"),
        ],
    )
    .await;
    let _ = prompt_and_wait(&h, "read pkg").await;
    let reminders = reminder_texts(&chat.items().await.unwrap());
    assert!(
        !reminders.iter().any(|r| r.contains("AGENTS.md")),
        "runtime discovery requires git: {reminders:?}"
    );
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn gitignored_agents_md_is_not_reminded() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join(".git")).unwrap();
    write(&root.join(".gitignore"), "build/\n");
    write(&root.join("build/AGENTS.md"), "build-secret-body");
    write(&root.join("build/out.rs"), "fn out() {}");

    let (h, chat) = spawn_in(
        root.to_path_buf(),
        vec![
            completed_with_calls(
                "",
                vec![tool_call(
                    "c1",
                    "read_file",
                    r#"{"file_path":"build/out.rs"}"#,
                )],
            ),
            completed_text("done"),
        ],
    )
    .await;
    let _ = prompt_and_wait(&h, "read build").await;
    let reminders = reminder_texts(&chat.items().await.unwrap());
    assert!(
        !reminders.iter().any(|r| r.contains("AGENTS.md")),
        "gitignored AGENTS.md must be skipped: {reminders:?}"
    );
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn repeat_access_does_not_re_remind() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join(".git")).unwrap();
    write(&root.join("pkg/AGENTS.md"), "pkg-rules");
    write(&root.join("pkg/foo.rs"), "fn foo() {}");
    write(&root.join("pkg/bar.rs"), "fn bar() {}");

    let (h, chat) = spawn_in(
        root.to_path_buf(),
        vec![
            completed_with_calls(
                "",
                vec![
                    tool_call("c1", "read_file", r#"{"file_path":"pkg/foo.rs"}"#),
                    tool_call("c2", "read_file", r#"{"file_path":"pkg/bar.rs"}"#),
                ],
            ),
            completed_text("done"),
        ],
    )
    .await;
    let _ = prompt_and_wait(&h, "read both").await;
    let reminders = reminder_texts(&chat.items().await.unwrap());
    let agents = reminders.iter().filter(|r| r.contains("AGENTS.md")).count();
    assert_eq!(agents, 1, "{reminders:?}");
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn multi_tool_batch_keeps_tool_results_contiguous_before_agents_md_reminder() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join(".git")).unwrap();
    write(&root.join("pkg/AGENTS.md"), "pkg-rules");
    write(&root.join("pkg/foo.rs"), "fn foo() {}");
    write(&root.join("pkg/bar.rs"), "fn bar() {}");

    let (h, chat) = spawn_in(
        root.to_path_buf(),
        vec![
            completed_with_calls(
                "",
                vec![
                    tool_call("c1", "read_file", r#"{"file_path":"pkg/foo.rs"}"#),
                    tool_call("c2", "read_file", r#"{"file_path":"pkg/bar.rs"}"#),
                ],
            ),
            completed_text("done"),
        ],
    )
    .await;
    let _ = prompt_and_wait(&h, "read both").await;
    let items = chat.items().await.unwrap();

    let assistant_at = items
        .iter()
        .position(|item| matches!(item, ConversationItem::Assistant(a) if a.tool_calls.len() == 2))
        .expect("assistant with two tool calls");
    let after = &items[assistant_at + 1..];
    let batch_results: Vec<&protocol::ToolResultItem> = after
        .iter()
        .take_while(|item| matches!(item, ConversationItem::ToolResult(_)))
        .map(|item| match item {
            ConversationItem::ToolResult(r) => r,
            _ => unreachable!(),
        })
        .collect();
    assert_eq!(
        batch_results
            .iter()
            .map(|r| r.tool_call_id.as_str())
            .collect::<Vec<_>>(),
        ["c1", "c2"],
        "both real tool results must precede any reminder: {after:?}"
    );
    assert!(
        batch_results
            .iter()
            .all(|r| !r.content.contains("interrupted")),
        "fill_missing must not synthesize interrupted around the reminder: {after:?}"
    );
    assert!(
        matches!(after.get(2), Some(ConversationItem::SystemReminder(r)) if r.content.contains("AGENTS.md")),
        "path-only reminder must follow the batch: {after:?}"
    );
    assert!(
        !after[3..]
            .iter()
            .any(|item| matches!(item, ConversationItem::ToolResult(r) if r.tool_call_id == "c1" || r.tool_call_id == "c2")),
        "no extra tool results after the reminder: {after:?}"
    );

    let encoded = encode_chat_completions(&ConversationRequest::new(
        ProviderScope::new(ApiBackend::ChatCompletions, "test", "gpt-5"),
        items.to_vec(),
        vec![],
    ))
    .unwrap();
    let messages = encoded["messages"].as_array().unwrap();
    let assistant_msg = messages
        .iter()
        .position(|m| m["role"] == "assistant" && m.get("tool_calls").is_some())
        .expect("encoded assistant tool_calls");
    assert_eq!(messages[assistant_msg + 1]["role"], "tool");
    assert_eq!(messages[assistant_msg + 1]["tool_call_id"], "c1");
    assert!(!messages[assistant_msg + 1]["content"]
        .as_str()
        .unwrap()
        .contains("interrupted"));
    assert_eq!(messages[assistant_msg + 2]["role"], "tool");
    assert_eq!(messages[assistant_msg + 2]["tool_call_id"], "c2");
    assert!(!messages[assistant_msg + 2]["content"]
        .as_str()
        .unwrap()
        .contains("interrupted"));
    assert_eq!(messages[assistant_msg + 3]["role"], "user");
    assert!(messages[assistant_msg + 3]["content"]
        .as_str()
        .unwrap()
        .contains("AGENTS.md"));
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn cancel_after_discovering_allow_still_persists_path_only_reminder() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join(".git")).unwrap();
    write(&root.join("pkg/AGENTS.md"), "pkg-secret-body");
    write(&root.join("pkg/foo.rs"), "fn foo() {}");

    let (h, chat) = spawn_in_with_permission(
        root.to_path_buf(),
        vec![completed_with_calls(
            "",
            vec![
                tool_call("c1", "read_file", r#"{"file_path":"pkg/foo.rs"}"#),
                tool_call(
                    "c2",
                    "write_file",
                    r#"{"file_path":"pkg/out.rs","content":"nope"}"#,
                ),
            ],
        )],
        HangAfterAllowPermission::one_write_then_hang(),
    )
    .await;
    let mut ev = h.subscribe().unwrap();
    let (ptx, prx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "p1".into(),
        text: "read then write".into(),
        route: FollowUpRoute::Queue,
        respond_to: ptx,
        image_spans: Vec::new(),
    });
    timeout(Duration::from_secs(2), async {
        while let Some(event) = ev.recv().await {
            if matches!(
                event,
                SessionEvent::ToolFinished {
                    name,
                    ok: true,
                    ..
                } if name == "read_file"
            ) {
                return;
            }
        }
        panic!("session closed before read_file finished");
    })
    .await
    .expect("read_file should finish before hang");

    let (ctx, crx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: false,
        respond_to: ctx,
    });
    let outcome = timeout(Duration::from_secs(5), prx)
        .await
        .expect("prompt oneshot timed out")
        .unwrap();
    assert_eq!(outcome, TurnOutcome::Cancelled);
    timeout(Duration::from_secs(2), crx)
        .await
        .expect("cancel ack timed out")
        .unwrap();

    let items = chat.items().await.unwrap();
    let assistant_at = items
        .iter()
        .position(|item| matches!(item, ConversationItem::Assistant(a) if a.tool_calls.len() == 2))
        .expect("assistant with two tool calls");
    let after = &items[assistant_at + 1..];
    let batch_results: Vec<&protocol::ToolResultItem> = after
        .iter()
        .take_while(|item| matches!(item, ConversationItem::ToolResult(_)))
        .map(|item| match item {
            ConversationItem::ToolResult(r) => r,
            _ => unreachable!(),
        })
        .collect();
    assert_eq!(
        batch_results
            .iter()
            .map(|r| (r.tool_call_id.as_str(), r.content.contains("cancelled")))
            .collect::<Vec<_>>(),
        [("c1", false), ("c2", true)],
        "real discovering result then cancelled tool must be contiguous: {after:?}"
    );
    assert!(
        matches!(after.get(2), Some(ConversationItem::SystemReminder(r))
            if r.content.contains("pkg") && r.content.contains("AGENTS.md") && !r.content.contains("pkg-secret-body")),
        "cancel must still persist the path-only reminder: {after:?}"
    );
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn disabled_agents_md_omits_section_skips_seeding_and_suppresses_runtime_reminders() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let ws = root.join("ws");
    fs::create_dir_all(ws.join(".git")).unwrap();
    write(&ws.join("AGENTS.md"), "STARTUP-DISABLED-SECRET\n");
    write(&ws.join("pkg/AGENTS.md"), "PKG-DISABLED-SECRET\n");
    write(&ws.join("pkg/foo.rs"), "fn foo() {}\n");

    let (sampler, probe) = scripted_handle(vec![
        completed_with_calls(
            "",
            vec![tool_call(
                "c1",
                "read_file",
                &format!(r#"{{"file_path":"{}"}}"#, ws.join("pkg/foo.rs").display()),
            )],
        ),
        completed_with_calls(
            "",
            vec![tool_call(
                "c2",
                "read_file",
                &format!(r#"{{"file_path":"{}"}}"#, ws.join("pkg/foo.rs").display()),
            )],
        ),
        completed_text("done"),
    ]);
    let wiring = test_wiring()
        .with_storage(chat::SessionStorageLayout {
            root: root.join("sessions"),
        })
        .with_skill_roots(None, None, None)
        .with_agents_md(false)
        .with_subagents(false)
        .with_sampler_override(sampler);

    let handle = AgentHost::new_session(
        ws.clone(),
        test_sampler_config(),
        Arc::new(AtomicPermission::allow_all()),
        None,
        wiring,
    )
    .await
    .unwrap();

    let outcome = prompt_and_wait(&handle, "read disabled").await;
    assert!(matches!(outcome, TurnOutcome::Completed { .. }));
    assert_eq!(
        handle.tool_bridge().unwrap().initial_agents_md_paths(),
        None
    );

    let reqs = probe.captured_requests();
    let sys = match reqs[0].items.first() {
        Some(ConversationItem::System(s)) => s.content.as_str(),
        other => panic!("expected system item, got {other:?}"),
    };
    assert!(!sys.contains("# Instruction files"), "{sys}");
    assert!(!sys.contains("STARTUP-DISABLED-SECRET"), "{sys}");

    let reminders = reminder_texts(&handle.items().await.unwrap());
    assert!(
        !reminders.iter().any(|r| r.contains("AGENTS.md")),
        "disabled agents_md must suppress all AGENTS.md reminders: {reminders:?}"
    );
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn overflow_startup_agents_md_paths_are_seeded_and_never_re_reminded() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let ws = root.join("ws");
    let sub = ws.join("sub");
    let deep = sub.join("deep");
    fs::create_dir_all(ws.join(".git")).unwrap();
    fs::create_dir_all(&deep).unwrap();
    let root_agents = ws.join("AGENTS.md");
    let sub_agents = sub.join("AGENTS.md");
    let deep_agents = deep.join("AGENTS.md");
    write(&root_agents, "SMALL-ROOT-RULE\n");
    write(
        &sub_agents,
        &format!("{}OVERFLOW-TAIL\n", "X".repeat(40 * 1024)),
    );
    write(&deep_agents, "DEEP-SECRET-RULE\n");
    write(&sub.join("file.rs"), "pub fn sub_fn() {}\n");
    write(&deep.join("leaf.rs"), "pub fn leaf_fn() {}\n");

    let (sampler, probe) = scripted_handle(vec![
        completed_with_calls(
            "",
            vec![tool_call(
                "c1",
                "read_file",
                &format!(r#"{{"file_path":"{}"}}"#, sub.join("file.rs").display()),
            )],
        ),
        completed_with_calls(
            "",
            vec![tool_call(
                "c2",
                "read_file",
                &format!(r#"{{"file_path":"{}"}}"#, deep.join("leaf.rs").display()),
            )],
        ),
        completed_with_calls(
            "",
            vec![tool_call(
                "c3",
                "read_file",
                &format!(r#"{{"file_path":"{}"}}"#, deep.join("leaf.rs").display()),
            )],
        ),
        completed_text("done"),
    ]);
    let wiring = test_wiring()
        .with_storage(chat::SessionStorageLayout {
            root: root.join("sessions"),
        })
        .with_skill_roots(None, None, None)
        .with_subagents(false)
        .with_sampler_override(sampler);

    let handle = AgentHost::new_session(
        sub.clone(),
        test_sampler_config(),
        Arc::new(AtomicPermission::allow_all()),
        None,
        wiring,
    )
    .await
    .unwrap();

    let outcome = prompt_and_wait(&handle, "read overflow and deep").await;
    assert!(matches!(outcome, TurnOutcome::Completed { .. }));

    assert_eq!(
        handle.tool_bridge().unwrap().initial_agents_md_paths(),
        Some(std::collections::HashSet::from([
            root_agents.clone(),
            sub_agents.clone(),
        ]))
    );

    let reqs = probe.captured_requests();
    let sys = match reqs[0].items.first() {
        Some(ConversationItem::System(s)) => s.content.as_str(),
        other => panic!("expected system item, got {other:?}"),
    };
    assert!(sys.contains("SMALL-ROOT-RULE"), "{sys}");
    assert!(!sys.contains("OVERFLOW-TAIL"), "{sys}");
    assert!(
        sys.contains("exceeded the startup inline budget"),
        "expected overflow listing in system prompt: {sys}"
    );

    let items = handle.items().await.unwrap();
    let mut deep_count = 0usize;
    let mut startup_count = 0usize;
    for item in &items {
        if let ConversationItem::SystemReminder(r) = item {
            assert!(!r.content.contains("DEEP-SECRET-RULE"));
            if let Some(paths) = tools::parse_agents_md_discovery_reminder(&r.content) {
                for p in paths {
                    if p == deep_agents {
                        deep_count += 1;
                    }
                    if p == root_agents || p == sub_agents {
                        startup_count += 1;
                    }
                }
            }
        }
    }
    assert_eq!(deep_count, 1);
    assert_eq!(startup_count, 0);
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn empty_local_scan_seeds_empty_startup_set_and_discovers_nested_once() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let ws = root.join("ws");
    fs::create_dir_all(ws.join(".git")).unwrap();
    let nested_agents = ws.join("pkg/AGENTS.md");
    write(&nested_agents, "PKG-ONLY-RULE\n");
    write(&ws.join("pkg/foo.rs"), "fn foo() {}\n");

    let (sampler, _) = scripted_handle(vec![
        completed_with_calls(
            "",
            vec![tool_call(
                "c1",
                "read_file",
                &format!(r#"{{"file_path":"{}"}}"#, ws.join("pkg/foo.rs").display()),
            )],
        ),
        completed_with_calls(
            "",
            vec![tool_call(
                "c2",
                "read_file",
                &format!(r#"{{"file_path":"{}"}}"#, ws.join("pkg/foo.rs").display()),
            )],
        ),
        completed_text("done"),
    ]);
    let wiring = test_wiring()
        .with_storage(chat::SessionStorageLayout {
            root: root.join("sessions"),
        })
        .with_skill_roots(None, None, None)
        .with_subagents(false)
        .with_sampler_override(sampler);

    let handle = AgentHost::new_session(
        ws.clone(),
        test_sampler_config(),
        Arc::new(AtomicPermission::allow_all()),
        None,
        wiring,
    )
    .await
    .unwrap();

    assert_eq!(
        handle.tool_bridge().unwrap().initial_agents_md_paths(),
        Some(std::collections::HashSet::new())
    );
    let outcome = prompt_and_wait(&handle, "read nested").await;
    assert!(matches!(outcome, TurnOutcome::Completed { .. }));

    let reminders = reminder_texts(&handle.items().await.unwrap());
    let nested_hits = reminders
        .iter()
        .filter_map(|r| tools::parse_agents_md_discovery_reminder(r))
        .flatten()
        .filter(|p| p == &nested_agents)
        .count();
    assert_eq!(nested_hits, 1, "{reminders:?}");
    handle.shutdown().await.unwrap();
}
