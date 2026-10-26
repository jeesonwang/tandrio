use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::oneshot;
use tokio::time::timeout;

use agent::AgentDefinition;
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
        "grok-4",
    ))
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
    let handle = AgentHost::new_session_with_handles(
        cwd,
        AgentDefinition::builtin(),
        sampler,
        chat.clone(),
        permission,
        test_wiring(),
    );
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
                    r#"{"target_file":"pkg/foo.rs"}"#,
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
                    r#"{"target_file":"pkg/foo.rs"}"#,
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
                    r#"{"target_file":"build/out.rs"}"#,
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
                    tool_call("c1", "read_file", r#"{"target_file":"pkg/foo.rs"}"#),
                    tool_call("c2", "read_file", r#"{"target_file":"pkg/bar.rs"}"#),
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
                    tool_call("c1", "read_file", r#"{"target_file":"pkg/foo.rs"}"#),
                    tool_call("c2", "read_file", r#"{"target_file":"pkg/bar.rs"}"#),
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
        ProviderScope::new(ApiBackend::ChatCompletions, "test", "grok-4"),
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
                tool_call("c1", "read_file", r#"{"target_file":"pkg/foo.rs"}"#),
                tool_call(
                    "c2",
                    "write_file",
                    r#"{"path":"pkg/out.rs","content":"nope"}"#,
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
