use crate::temp_session::retire_test_session;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chat::ChatStateHandle;
use mcp::{fixture_server_bin, McpServerConfig, McpServerStatus};
use protocol::{
    ApiBackend, ConversationItem, ConversationRequest, ConversationResponse, ProviderScope,
    ToolCall,
};
use sampler::{scripted_handle, SamplerHandle, SamplingEvent, ScriptedResponse};
use serde_json::{json, Value};
use shell::{AgentHost, FollowUpRoute, SessionCommand, SessionHandle, SessionWiring, TurnOutcome};
use tokio::sync::oneshot;
use tokio::time::timeout;
use tools::{
    AtomicPermission, PermissionDecision, PermissionGrant, PermissionHandle, ToolsConfig,
    ToolsLoadMode, TOOL_DOCS_TOTAL_BUDGET_BYTES,
};

static MARKER_SEQ: AtomicU64 = AtomicU64::new(0);

fn unique_marker() -> String {
    format!(
        "ts-e2e-{}-{}",
        std::process::id(),
        MARKER_SEQ.fetch_add(1, Ordering::Relaxed)
    )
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
        sampler::scripted::summary_body(520)
    ))
}

fn completed_with_calls(content: &str, tool_calls: Vec<ToolCall>) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(content, tool_calls),
    }])
}

fn call(id: &str, name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: arguments.to_string(),
    }
}

fn stdio_server(
    name: &str,
    marker: &str,
    log: Option<&Path>,
    extra_env: &[(&str, &str)],
) -> McpServerConfig {
    let mut config =
        McpServerConfig::stdio(name, fixture_server_bin().to_string_lossy().into_owned());
    config.startup_timeout_sec = 15;
    config.tool_timeout_sec = 15;
    config.args.push(marker.to_string());
    if let Some(log) = log {
        config
            .env
            .insert("CALL_LOG".into(), log.to_string_lossy().into_owned());
    }
    for (k, v) in extra_env {
        config.env.insert((*k).to_string(), (*v).to_string());
    }
    config
}

fn count_log(path: &Path, name: &str) -> usize {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|line| *line == name)
        .count()
}

async fn wait_ready(handle: &SessionHandle, server_name: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !handle
        .mcp_status()
        .iter()
        .any(|server| server.name == server_name && server.status == McpServerStatus::Ready)
    {
        if Instant::now() >= deadline {
            panic!(
                "timed out waiting for MCP server `{server_name}` ready: {:?}",
                handle.mcp_status()
            );
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn prompt(handle: &SessionHandle, prompt_id: &str, text: &str) -> TurnOutcome {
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
    timeout(Duration::from_secs(15), rx)
        .await
        .expect("prompt timeout")
        .expect("prompt dropped")
}

struct RecordingPermission {
    inner: AtomicPermission,
    asked_tools: Mutex<Vec<String>>,
    decisions: Mutex<VecDeque<PermissionDecision>>,
    requests: AtomicUsize,
}

impl RecordingPermission {
    fn scripted(decisions: impl IntoIterator<Item = PermissionDecision>) -> Self {
        Self {
            inner: AtomicPermission::deny_by_default(),
            asked_tools: Mutex::new(Vec::new()),
            decisions: Mutex::new(decisions.into_iter().collect()),
            requests: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl PermissionHandle for RecordingPermission {
    async fn request(
        &self,
        name: &str,
        summary: &str,
        grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        self.requests.fetch_add(1, Ordering::SeqCst);
        self.asked_tools.lock().unwrap().push(name.to_string());
        if let Some(decision) = self.decisions.lock().unwrap().pop_front() {
            return decision;
        }
        self.inner.request(name, summary, grant).await
    }

    fn set_bypass(&self, on: bool) {
        self.inner.set_bypass(on);
    }

    fn bypass(&self) -> bool {
        self.inner.bypass()
    }

    fn set_accept_edits(&self, on: bool) {
        self.inner.set_accept_edits(on);
    }

    fn accept_edits(&self) -> bool {
        self.inner.accept_edits()
    }

    fn grant(&self, grant: PermissionGrant) {
        self.inner.grant(grant);
    }

    fn is_granted(&self, grant: &PermissionGrant) -> bool {
        self.inner.is_granted(grant)
    }
}

fn spawn_session(
    cwd: PathBuf,
    mcp_servers: BTreeMap<String, McpServerConfig>,
    tools_config: ToolsConfig,
    sampler: SamplerHandle,
    permission: Arc<dyn PermissionHandle>,
    chat: ChatStateHandle,
) -> SessionHandle {
    let wiring = SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        "gpt-5",
    ))
    .with_mcp_servers(mcp_servers)
    .with_tools_config(tools_config);
    AgentHost::new_session_with_handles(cwd, sampler, chat, permission, wiring)
}

fn request_tool_names(req: &ConversationRequest) -> BTreeSet<String> {
    req.tools.iter().map(|spec| spec.name.clone()).collect()
}

fn request_system_content(req: &ConversationRequest) -> &str {
    req.items
        .iter()
        .find_map(|item| match item {
            ConversationItem::System(system) => Some(system.content.as_str()),
            _ => None,
        })
        .expect("missing system item in request")
}

fn tool_result_for<'a>(
    items: &'a [ConversationItem],
    call_id: &str,
) -> &'a protocol::ToolResultItem {
    items
        .iter()
        .find_map(|item| match item {
            ConversationItem::ToolResult(res) if res.tool_call_id == call_id => Some(res),
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing tool result for {call_id}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catalog_two_turn_discovery_unwraps_mcp_permissions_kill_task_and_ask_user() {
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path().to_path_buf();
    let marker = unique_marker();
    let log = cwd.join("call.log");
    let docs_cfg = stdio_server("docs", &marker, Some(&log), &[]);
    let mcp_servers = BTreeMap::from([("docs".to_string(), docs_cfg)]);

    let permission = Arc::new(RecordingPermission::scripted([PermissionDecision::Allow]));
    let (sampler, probe) = scripted_handle(vec![
        // Step 1: direct call to hidden deferred tool must be refused.
        completed_with_calls(
            "",
            vec![call("c-direct", "docs__echo", json!({"text": "sneaky"}))],
        ),
        // Step 2: tool_search loads declarations for MCP (via mcp__ alias), kill_task, and ask_user.
        completed_with_calls(
            "",
            vec![call(
                "c-search",
                "tool_search",
                json!({"query": "select:mcp__docs__echo, kill_task, ask_user"}),
            )],
        ),
        // Step 3: call MCP via tool_call with `mcp__` alias + call kill_task via tool_call.
        completed_with_calls(
            "",
            vec![
                call(
                    "c-mcp",
                    "tool_call",
                    json!({"name": "mcp__docs__echo", "arguments": {"text": "via-bridge"}}),
                ),
                call(
                    "c-kill",
                    "tool_call",
                    json!({"name": "kill_task", "arguments": {"task_id": "t-missing"}}),
                ),
            ],
        ),
        // Step 4: call ask_user via tool_call -> pauses turn with WaitingUser.
        completed_with_calls(
            "",
            vec![call(
                "c-ask",
                "tool_call",
                json!({
                    "name": "ask_user",
                    "arguments": {
                        "questions": [{
                            "header": "Deploy",
                            "question": "Continue deploy?",
                            "options": [
                                {"label": "Yes", "description": "Proceed with deploy"},
                                {"label": "No", "description": "Abort deploy"}
                            ]
                        }]
                    }
                }),
            )],
        ),
    ]);

    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let handle = spawn_session(
        cwd.clone(),
        mcp_servers,
        ToolsConfig::default().with_mode(ToolsLoadMode::Catalog),
        sampler,
        Arc::clone(&permission) as Arc<dyn PermissionHandle>,
        chat.clone(),
    );
    wait_ready(&handle, "docs").await;

    let outcome = prompt(&handle, "p1", "use deferred tools").await;
    assert!(
        matches!(outcome, TurnOutcome::WaitingUser { .. }),
        "ask_user called via tool_call must pause turn: {outcome:?}"
    );

    let requests = probe.captured_requests();
    assert_eq!(requests.len(), 4);
    let first_tools = request_tool_names(&requests[0]);
    assert!(first_tools.contains("tool_search"));
    assert!(first_tools.contains("tool_call"));
    assert!(first_tools.contains("read_file"));
    assert!(!first_tools.contains("docs__echo"));
    assert!(!first_tools.contains("ask_user"));
    assert!(!first_tools.contains("kill_task"));
    assert!(request_system_content(&requests[0]).contains("<deferred_tools>"));
    assert!(request_system_content(&requests[0]).contains("docs__echo"));
    assert!(request_system_content(&requests[0]).contains("ask_user"));
    assert!(request_system_content(&requests[0]).contains("kill_task"));

    // Permission was requested for unwrapped `docs__echo`, NOT `"tool_call"`.
    assert_eq!(permission.requests.load(Ordering::SeqCst), 1);
    assert_eq!(
        permission.asked_tools.lock().unwrap().as_slice(),
        ["docs__echo"]
    );
    assert_eq!(count_log(&log, "echo"), 1);

    let items = chat.items().await.unwrap();
    let direct_res = tool_result_for(&items, "c-direct");
    assert_eq!(direct_res.ok, Some(false));
    assert!(direct_res
        .content
        .contains("[direct deferred tool call refused]"));

    let search_res = tool_result_for(&items, "c-search");
    assert_eq!(search_res.ok, Some(true));
    assert!(search_res.content.contains("<functions>"));
    assert!(search_res.content.contains("\"name\":\"docs__echo\""));

    let mcp_res = tool_result_for(&items, "c-mcp");
    assert_eq!(mcp_res.ok, Some(true));
    assert!(mcp_res.content.contains("via-bridge"));

    let kill_res = tool_result_for(&items, "c-kill");
    assert_eq!(kill_res.ok, Some(false));
    assert!(
        !kill_res.content.contains("[tool_call bridge refused]"),
        "kill_task should reach KillTaskTool: {}",
        kill_res.content
    );
    assert!(kill_res.content.contains("t-missing"));

    retire_test_session(&handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_mode_defers_bulk_mcp_and_preserves_over_16kb_search_output() {
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path().to_path_buf();
    let marker_docs = unique_marker();
    let marker_a = unique_marker();
    let marker_b = unique_marker();
    let log = cwd.join("call.log");
    let docs = stdio_server("docs", &marker_docs, Some(&log), &[]);
    let bulk_a = stdio_server(
        "bulk_a",
        &marker_a,
        None,
        &[("FIXTURE_MODE", "bulk"), ("TOOL_COUNT", "250")],
    );
    let bulk_b = stdio_server(
        "bulk_b",
        &marker_b,
        None,
        &[("FIXTURE_MODE", "bulk"), ("TOOL_COUNT", "250")],
    );
    let mcp_servers = BTreeMap::from([
        ("docs".to_string(), docs),
        ("bulk_a".to_string(), bulk_a),
        ("bulk_b".to_string(), bulk_b),
    ]);

    // Search with `max_results: 20` on 30 candidates to verify hard clamping, then `select:mcp__docs__echo`.
    let select_list: Vec<String> = (0..30).map(|i| format!("bulk_b__t{i:03}")).collect();
    let select_query = format!("select:{}", select_list.join(","));

    let (sampler, probe) = scripted_handle(vec![
        completed_with_calls(
            "",
            vec![call(
                "c-big-search",
                "tool_search",
                json!({"query": select_query, "max_results": 20}),
            )],
        ),
        completed_with_calls(
            "",
            vec![call(
                "c-select-echo",
                "tool_search",
                json!({"query": "select:mcp__docs__echo"}),
            )],
        ),
        completed_with_calls(
            "",
            vec![call(
                "c-call-echo",
                "docs__echo",
                json!({"text": "auto-catalog-ok"}),
            )],
        ),
        completed_text("done"),
    ]);

    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let handle = spawn_session(
        cwd.clone(),
        mcp_servers,
        ToolsConfig::default(), // Default Auto mode!
        sampler,
        Arc::new(AtomicPermission::allow_all()),
        chat.clone(),
    );
    wait_ready(&handle, "docs").await;
    wait_ready(&handle, "bulk_a").await;
    wait_ready(&handle, "bulk_b").await;

    let outcome = prompt(&handle, "p1", "run echo under bulk auto catalog").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "done".into()
        }
    );

    let requests = probe.captured_requests();
    let req0_tools = request_tool_names(&requests[0]);
    assert!(req0_tools.contains("docs__echo"));
    assert!(req0_tools.contains("bulk_a__t000"));
    assert!(!req0_tools.contains("bulk_b__t000"));
    assert!(request_system_content(&requests[0]).contains("<deferred_tools>"));
    let wire_bytes: usize = requests[0]
        .tools
        .iter()
        .map(|s| serde_json::to_vec(s).unwrap().len())
        .sum();
    assert!(wire_bytes <= TOOL_DOCS_TOTAL_BUDGET_BYTES);

    let items = chat.items().await.unwrap();
    let search_res = tool_result_for(&items, "c-big-search");
    assert_eq!(search_res.ok, Some(true));
    assert_eq!(search_res.content.matches("<function>").count(), 20);
    assert!(search_res.content.contains("Truncated"));

    let echo_search = tool_result_for(&items, "c-select-echo");
    assert_eq!(echo_search.ok, Some(true));
    assert!(echo_search.content.contains("\"name\":\"docs__echo\""));

    let echo_res = tool_result_for(&items, "c-call-echo");
    assert_eq!(echo_res.ok, Some(true), "{}", echo_res.content);
    assert!(echo_res.content.contains("auto-catalog-ok"));
    assert_eq!(count_log(&log, "echo"), 1);

    retire_test_session(&handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_restores_and_rewind_or_compact_invalidates_reviewed_declarations() {
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path().to_path_buf();
    let session_path = cwd.join("session.jsonl");
    let catalog_cfg = ToolsConfig::default().with_mode(ToolsLoadMode::Catalog);

    // Part A: Run prompt 1 (`tool_search`), verify `--resume` restores it, then `/rewind` invalidates it.
    {
        let (sampler, _) = scripted_handle(vec![
            completed_with_calls(
                "",
                vec![call(
                    "s-search-1",
                    "tool_search",
                    json!({"query": "select:kill_task"}),
                )],
            ),
            completed_text("searched"),
        ]);
        let chat = ChatStateHandle::spawn(session_path.clone(), "sys".into())
            .await
            .unwrap();
        let handle = spawn_session(
            cwd.clone(),
            BTreeMap::new(),
            catalog_cfg.clone(),
            sampler,
            Arc::new(AtomicPermission::allow_all()),
            chat.clone(),
        );
        assert_eq!(
            prompt(&handle, "p1", "search kill_task").await,
            TurnOutcome::Completed {
                final_text: "searched".into()
            }
        );
        handle.shutdown().await.unwrap();
        chat.shutdown_history().await.unwrap();
    }

    // Resume from disk -> prompt 2 calls `tool_call(kill_task)` without calling `tool_search` again.
    {
        let chat = ChatStateHandle::load(session_path.clone(), "sys".into())
            .await
            .unwrap();
        let (sampler, _) = scripted_handle(vec![
            completed_with_calls(
                "",
                vec![call(
                    "s-kill-resumed",
                    "tool_call",
                    json!({"name": "kill_task", "arguments": {"task_id": "t-resumed"}}),
                )],
            ),
            completed_text("called after resume"),
            // Prompt 3 (after Rewind past prompt 1): must refuse unreviewed `tool_call(kill_task)`!
            completed_with_calls(
                "",
                vec![call(
                    "s-kill-rewound",
                    "tool_call",
                    json!({"name": "kill_task", "arguments": {"task_id": "t-rewound"}}),
                )],
            ),
            completed_text("refused after rewind"),
        ]);
        let handle = spawn_session(
            cwd.clone(),
            BTreeMap::new(),
            catalog_cfg.clone(),
            sampler,
            Arc::new(AtomicPermission::allow_all()),
            chat.clone(),
        );
        assert_eq!(
            prompt(&handle, "p2", "use restored review").await,
            TurnOutcome::Completed {
                final_text: "called after resume".into()
            }
        );
        let items = chat.items().await.unwrap();
        let resumed_res = tool_result_for(&items, "s-kill-resumed");
        assert!(!resumed_res.content.contains("[tool_call bridge refused]"));
        assert!(resumed_res.content.contains("t-resumed"));

        // Rewind back to prompt 1 (hides prompt 1 & its tool_search!)
        let (tx, rx) = oneshot::channel();
        handle.send(SessionCommand::Rewind {
            target: Some(1),
            respond_to: tx,
        });
        assert_eq!(rx.await.unwrap().message, "rewound");

        assert_eq!(
            prompt(&handle, "p3", "try after rewind").await,
            TurnOutcome::Completed {
                final_text: "refused after rewind".into()
            }
        );
        let items_after_rewind = chat.items().await.unwrap();
        let rewound_res = tool_result_for(&items_after_rewind, "s-kill-rewound");
        assert!(rewound_res.content.contains("[tool_call bridge refused]"));
        assert!(rewound_res.content.contains("tool_search"));

        handle.shutdown().await.unwrap();
        chat.shutdown_history().await.unwrap();
    }

    // Part B: `/compact` drops `tool_search` history -> next `tool_call` is refused until re-searched.
    let compact_path = cwd.join("compact.jsonl");
    let chat = ChatStateHandle::spawn(compact_path, "sys".into())
        .await
        .unwrap();
    let mut compact_scripts = vec![
        completed_with_calls(
            "",
            vec![call(
                "c-search",
                "tool_search",
                json!({"query": "select:kill_task"}),
            )],
        ),
        completed_text(&"searched ".repeat(80)),
    ];
    for _ in 0..6 {
        compact_scripts.push(completed_text(&"padding ".repeat(80)));
    }
    compact_scripts.extend([
        completed_compact_summary("COMPACT_MARKER"),
        completed_with_calls(
            "",
            vec![call(
                "c-after-compact",
                "tool_call",
                json!({"name": "kill_task", "arguments": {"task_id": "t-compact"}}),
            )],
        ),
        completed_text("refused after compact"),
    ]);
    let (sampler, _) = scripted_handle(compact_scripts);
    let handle = spawn_session(
        cwd.clone(),
        BTreeMap::new(),
        catalog_cfg,
        sampler,
        Arc::new(AtomicPermission::allow_all()),
        chat.clone(),
    );
    prompt(&handle, "cp1", &"p1 ".repeat(60)).await;
    for idx in 2..=7 {
        prompt(&handle, &format!("cp{idx}"), &"filler ".repeat(60)).await;
    }

    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Compact {
        focus: None,
        respond_to: tx,
    });
    assert_eq!(
        timeout(Duration::from_secs(8), rx)
            .await
            .expect("compact timeout")
            .unwrap(),
        Ok(true)
    );

    assert_eq!(
        prompt(&handle, "cp4", "call without re-search").await,
        TurnOutcome::Completed {
            final_text: "refused after compact".into()
        }
    );
    let compact_items = chat.items().await.unwrap();
    let after_compact_res = tool_result_for(&compact_items, "c-after-compact");
    assert!(after_compact_res
        .content
        .contains("[tool_call bridge refused]"));
    handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn eager_deferred_edit_file_allows_first_edit_and_replay() {
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path().to_path_buf();
    let file_path = cwd.join("foo.txt");
    std::fs::write(&file_path, "before\n").unwrap();
    let session_path = cwd.join("session.jsonl");
    let eager_cfg = ToolsConfig::default()
        .with_mode(ToolsLoadMode::Catalog)
        .with_eager(["read_file"]);

    {
        let chat = ChatStateHandle::spawn(session_path.clone(), "sys".into())
            .await
            .unwrap();
        let (sampler, _) = scripted_handle(vec![
            // The bridge allows the same first exact edit as the builtin.
            completed_with_calls(
                "",
                vec![call(
                    "e-search",
                    "tool_search",
                    json!({"query": "select:edit_file"}),
                )],
            ),
            completed_with_calls(
                "",
                vec![call(
                    "e-unread",
                    "tool_call",
                    json!({
                        "name": "edit_file",
                        "arguments": {
                            "file_path": "foo.txt",
                            "old_string": "before",
                            "new_string": "middle"
                        }
                    }),
                )],
            ),
            completed_text("first edit complete"),
            // Prompt 2: read_file, then edit_file via tool_call -> succeeds!
            completed_with_calls(
                "",
                vec![call("e-read", "read_file", json!({"file_path": "foo.txt"}))],
            ),
            completed_with_calls(
                "",
                vec![call(
                    "e-edit-ok",
                    "tool_call",
                    json!({
                        "name": "edit_file",
                        "arguments": {
                            "file_path": "foo.txt",
                            "old_string": "middle",
                            "new_string": "after"
                        }
                    }),
                )],
            ),
            completed_text("edited"),
        ]);
        let handle = spawn_session(
            cwd.clone(),
            BTreeMap::new(),
            eager_cfg.clone(),
            sampler,
            Arc::new(AtomicPermission::allow_all()),
            chat.clone(),
        );

        prompt(&handle, "p1", "try edit without read").await;
        let items1 = chat.items().await.unwrap();
        let unread_res = tool_result_for(&items1, "e-unread");
        assert_eq!(unread_res.ok, Some(true), "{}", unread_res.content);
        assert_eq!(std::fs::read_to_string(&file_path).unwrap(), "middle\n");

        prompt(&handle, "p2", "read then edit").await;
        let items2 = chat.items().await.unwrap();
        let edit_ok_res = tool_result_for(&items2, "e-edit-ok");
        assert_eq!(edit_ok_res.ok, Some(true), "{}", edit_ok_res.content);
        assert_eq!(std::fs::read_to_string(&file_path).unwrap(), "after\n");

        handle.shutdown().await.unwrap();
        chat.shutdown_history().await.unwrap();
    }

    // Resume on disk: both reviewed_declarations (`edit_file`) AND FileReadState (`foo.txt` after edit) replay!
    let chat = ChatStateHandle::load(session_path, "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(vec![
        completed_with_calls(
            "",
            vec![call(
                "e-edit-resumed",
                "tool_call",
                json!({
                    "name": "edit_file",
                    "arguments": {
                        "file_path": "foo.txt",
                        "old_string": "after",
                        "new_string": "final"
                    }
                }),
            )],
        ),
        completed_text("edited on resume"),
    ]);
    let handle = spawn_session(
        cwd.clone(),
        BTreeMap::new(),
        eager_cfg,
        sampler,
        Arc::new(AtomicPermission::allow_all()),
        chat.clone(),
    );
    assert_eq!(
        prompt(&handle, "p3", "follow-up edit on resume").await,
        TurnOutcome::Completed {
            final_text: "edited on resume".into()
        }
    );
    let items3 = chat.items().await.unwrap();
    let resumed_edit = tool_result_for(&items3, "e-edit-resumed");
    assert_eq!(resumed_edit.ok, Some(true), "{}", resumed_edit.content);
    assert_eq!(std::fs::read_to_string(&file_path).unwrap(), "final\n");
    handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_batch_tool_search_and_tool_call_is_deterministically_refused() {
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path().to_path_buf();
    let marker = unique_marker();
    let log = cwd.join("call.log");
    let mcp_servers = BTreeMap::from([(
        "docs".to_string(),
        stdio_server("docs", &marker, Some(&log), &[]),
    )]);

    let (sampler, _) = scripted_handle(vec![
        // Same assistant response attempts both `tool_search` and `tool_call` in one batch.
        completed_with_calls(
            "",
            vec![
                call(
                    "same-search",
                    "tool_search",
                    json!({"query": "select:docs__echo"}),
                ),
                call(
                    "same-call-raced",
                    "tool_call",
                    json!({"name": "docs__echo", "arguments": {"text": "raced"}}),
                ),
            ],
        ),
        // Next turn after seeing the <functions> result succeeds.
        completed_with_calls(
            "",
            vec![call(
                "next-call-ok",
                "tool_call",
                json!({"name": "docs__echo", "arguments": {"text": "after-search"}}),
            )],
        ),
        completed_text("done"),
    ]);

    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let handle = spawn_session(
        cwd.clone(),
        mcp_servers,
        ToolsConfig::default().with_mode(ToolsLoadMode::Catalog),
        sampler,
        Arc::new(AtomicPermission::allow_all()),
        chat.clone(),
    );
    wait_ready(&handle, "docs").await;

    assert_eq!(
        prompt(&handle, "p1", "search and call").await,
        TurnOutcome::Completed {
            final_text: "done".into()
        }
    );

    let items = chat.items().await.unwrap();
    let search_res = tool_result_for(&items, "same-search");
    assert_eq!(search_res.ok, Some(true), "{}", search_res.content);
    let raced_res = tool_result_for(&items, "same-call-raced");
    assert_eq!(raced_res.ok, Some(false), "{}", raced_res.content);
    assert!(raced_res.content.contains("[tool_call bridge refused]"));
    let next_res = tool_result_for(&items, "next-call-ok");
    assert_eq!(next_res.ok, Some(true), "{}", next_res.content);
    assert_eq!(count_log(&log, "echo"), 1);

    handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v4_session_reused_call_ids_preserve_reviewed_declarations() {
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path().to_path_buf();
    let session_path = cwd.join("session.jsonl");
    let cfg = ToolsConfig::default().with_mode(ToolsLoadMode::Catalog);

    let chat = ChatStateHandle::spawn(session_path, "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(vec![
        // Prompt 1: tool_search uses `call_id = "dup"`.
        completed_with_calls(
            "",
            vec![call(
                "dup",
                "tool_search",
                json!({"query": "select:kill_task"}),
            )],
        ),
        completed_text("searched"),
        // Prompt 2: bash reuses `call_id = "dup"` and fails cleanly; next sample must keep kill_task reviewed!
        completed_with_calls(
            "",
            vec![call(
                "dup",
                "tool_call",
                json!({"name": "bash", "arguments": {"command": "echo hi"}}),
            )],
        ),
        completed_text("ran bash"),
        // Prompt 3: `tool_call(kill_task)` succeeds without re-searching.
        completed_with_calls(
            "",
            vec![call(
                "call-kill",
                "tool_call",
                json!({"name": "kill_task", "arguments": {"task_id": "missing-id"}}),
            )],
        ),
        completed_text("done"),
    ]);
    let handle = spawn_session(
        cwd.clone(),
        BTreeMap::new(),
        cfg,
        sampler,
        Arc::new(AtomicPermission::allow_all()),
        chat.clone(),
    );

    assert_eq!(
        prompt(&handle, "p1", "search").await,
        TurnOutcome::Completed {
            final_text: "searched".into()
        }
    );
    assert_eq!(
        prompt(&handle, "p2", "reuse id").await,
        TurnOutcome::Completed {
            final_text: "ran bash".into()
        }
    );
    assert_eq!(
        prompt(&handle, "p3", "call kill_task").await,
        TurnOutcome::Completed {
            final_text: "done".into()
        }
    );

    let items = chat.items().await.unwrap();
    let kill_res = tool_result_for(&items, "call-kill");
    assert!(
        !kill_res.content.contains("[tool_call bridge refused]"),
        "reused call_id in another turn must not drop reviewed schema: {}",
        kill_res.content
    );
    assert!(kill_res.content.contains("missing-id"));

    handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deferred_spawn_keeps_policy_and_exposes_only_configured_grades() {
    struct DummyResolver;
    #[async_trait]
    impl shell::ChildConfigResolver for DummyResolver {
        async fn resolve(
            &self,
            _: &shell::PersistedChildConfig,
        ) -> Result<shell::ChildSessionConfig, shell::ReloadConfigError> {
            Err(shell::ReloadConfigError::ConfigChanged)
        }
    }

    let workspace = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(workspace.path()).unwrap();
    let cfg = ToolsConfig::default()
        .with_mode(ToolsLoadMode::Auto)
        .with_eager(["read_file"]);
    let (sampler, probe) = scripted_handle(vec![
        completed_with_calls(
            "",
            vec![call(
                "search-spawn",
                "tool_search",
                json!({"query": "select:spawn_agent"}),
            )],
        ),
        completed_text("ok"),
    ]);
    let route = shell::RouteSnapshot {
        route_name: "default".into(),
        model_id: "gpt-5".into(),
        endpoint: sampler::EndpointUpdate {
            base_url: "https://example.invalid/v1".into(),
            api_key: None,
            api_backend: ApiBackend::ChatCompletions,
            auth_scheme: protocol::AuthScheme::None,
            headers: Vec::new(),
            header_values: Default::default(),
            command_cwd: None,
            query_params: Vec::new(),
            model: "gpt-5".into(),
            context_window: 128_000,
            max_completion_tokens: 4096,
            context_window_overridden: true,
            max_completion_tokens_overridden: true,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: true,
            accepts_images: true,
        },
        parallel_tool_calls: None,
        reasoning: true,
        startup_thinking: None,
        thinking_map: BTreeMap::from([(protocol::ThinkingLevel::High, "high".to_string())]),
    };
    let sampler_config = sampler::SamplerConfig {
        base_url: "https://example.invalid/v1".into(),
        api_key: Some("k".into()),
        model: "gpt-5".into(),
        api_backend: ApiBackend::ChatCompletions,
        auth_scheme: protocol::AuthScheme::Bearer,
        headers: Vec::new(),
        header_values: Default::default(),
        command_cwd: None,
        query_params: Vec::new(),
        context_window: 128_000,
        context_window_overridden: true,
        max_completion_tokens: 4096,
        max_completion_tokens_overridden: true,
        auto_compact_threshold_percent: 85,
        model_discovery: false,
        models_url: None,
        models_inherit_request_config: false,
        prompt_cache: Default::default(),
        prompt_cache_overrides: Default::default(),
        include_stream_options: true,
        accepts_images: true,
        parallel_tool_calls: None,
        parallel_tool_calls_overridden: false,
        generation: 0,
        provider_scope: ProviderScope::new(ApiBackend::ChatCompletions, "test", "gpt-5"),
    };
    let wiring = SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        "gpt-5",
    ))
    .with_small_model(shell::SmallModelRoute::Available(route.clone()))
    .with_active_route(route)
    .with_child_config_resolver(Arc::new(DummyResolver))
    .with_storage(chat::SessionStorageLayout {
        root: cwd.join("storage"),
    })
    .with_sampler_override(sampler)
    .with_tools_config(cfg);
    let handle = AgentHost::new_session(
        cwd.clone(),
        sampler_config,
        Arc::new(AtomicPermission::allow_all()),
        None,
        wiring,
    )
    .await
    .unwrap();

    assert_eq!(
        prompt(&handle, "p1", "hello").await,
        TurnOutcome::Completed {
            final_text: "ok".into()
        }
    );
    let reqs = probe.captured_requests();
    let tools = request_tool_names(&reqs[0]);
    assert!(tools.contains("read_file"));
    assert!(tools.contains("tool_search"));
    assert!(tools.contains("tool_call"));
    assert!(!tools.contains("spawn_agent"));
    assert!(!tools.contains("list_dir"));
    assert!(!tools.contains("grep"));

    let sys = request_system_content(&reqs[0]);
    assert!(sys.contains("- Available roles:"), "{sys}");
    assert!(!sys.contains("- Available models:"), "{sys}");
    assert!(
        sys.contains("# Multi-Agent Coordination\n\nDelegation policy:\n"),
        "{sys}"
    );
    assert!(!sys.contains("gpt-5"), "{sys}");
    assert!(sys.contains("- `spawn_agent` (deferred):"), "{sys}");
    let policy = tools::SpawnAgentTool::DELEGATION_POLICY.trim_end();
    assert!(sys.contains(policy));
    let (_, deferred) = sys.split_once("<deferred_tools>\n").unwrap();
    assert!(deferred.contains("- \"grep\":"));
    assert!(deferred.contains("- \"list_dir\":"));
    let result = &tool_result_for(&reqs[1].items, "search-spawn").content;
    assert!(
        !result.contains("Do the work yourself by default."),
        "{result}"
    );
    assert!(!result.contains("gpt-5"), "{result}");
    let declaration: Value = serde_json::from_str(
        result
            .split_once("<function>")
            .unwrap()
            .1
            .split_once("</function>")
            .unwrap()
            .0,
    )
    .unwrap();
    assert_eq!(
        declaration["description"],
        tools::SpawnAgentTool::DESCRIPTION
    );
    assert_eq!(sys.matches(policy).count(), 1);
    assert_eq!(sys.matches("select:<name>").count(), 1);
    assert_eq!(
        declaration["parameters"]["properties"]["model"]["enum"],
        json!(["small", "default"])
    );

    handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explorer_role_uses_bridge_under_eager_and_keeps_read_only_scope() {
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path().to_path_buf();
    std::fs::write(cwd.join("needle.txt"), "find_me_here\n").unwrap();
    let explorer = agent::RoleCatalog::builtin()
        .get("explorer")
        .expect("builtin explorer role")
        .clone();

    for eager in [vec!["read_file", "bash"], vec![]] {
        let cfg = ToolsConfig::default()
            .with_mode(ToolsLoadMode::Auto)
            .with_eager(eager.clone());
        let (sampler, probe) = scripted_handle(vec![
            completed_with_calls(
                "",
                vec![call(
                    "ex-search",
                    "tool_search",
                    json!({"query": "select:grep,list_dir"}),
                )],
            ),
            completed_with_calls(
                "",
                vec![
                    call(
                        "ex-grep",
                        "tool_call",
                        json!({"name": "grep", "arguments": {"pattern": "find_me_here"}}),
                    ),
                    call(
                        "ex-ls",
                        "tool_call",
                        json!({"name": "list_dir", "arguments": {"file_path": "."}}),
                    ),
                    call(
                        "ex-bash-denied",
                        "tool_call",
                        json!({"name": "bash", "arguments": {"command": "echo no"}}),
                    ),
                ],
            ),
            completed_text("explored"),
        ]);
        let chat = ChatStateHandle::spawn(
            cwd.join(format!("explorer-{}.jsonl", eager.len())),
            "sys".into(),
        )
        .await
        .unwrap();
        let wiring = SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "gpt-5",
        ))
        .with_tool_scope(explorer.tool_scope())
        .with_tools_config(cfg);
        let handle = AgentHost::new_session_with_handles(
            cwd.clone(),
            sampler,
            chat.clone(),
            Arc::new(AtomicPermission::allow_all()),
            wiring,
        );

        assert_eq!(
            prompt(&handle, "p1", "explore").await,
            TurnOutcome::Completed {
                final_text: "explored".into()
            }
        );

        let reqs = probe.captured_requests();
        let active = request_tool_names(&reqs[0]);
        assert!(active.contains("tool_search"));
        assert!(active.contains("tool_call"));
        assert!(!active.contains("bash"));
        assert!(!active.contains("write_file"));
        assert_eq!(active.contains("read_file"), !eager.is_empty());
        assert!(!active.contains("grep"));

        let items = chat.items().await.unwrap();
        let grep_res = tool_result_for(&items, "ex-grep");
        assert_eq!(grep_res.ok, Some(true), "{}", grep_res.content);
        assert!(grep_res.content.contains("find_me_here"));
        let ls_res = tool_result_for(&items, "ex-ls");
        assert_eq!(ls_res.ok, Some(true), "{}", ls_res.content);
        assert!(ls_res.content.contains("needle.txt"));
        let bash_res = tool_result_for(&items, "ex-bash-denied");
        assert_eq!(bash_res.ok, Some(false));
        assert!(
            bash_res.content.contains("not allowed"),
            "{}",
            bash_res.content
        );

        handle.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bridged_bash_true_stops_after_four_noops() {
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path().to_path_buf();
    let cfg = ToolsConfig::default()
        .with_mode(ToolsLoadMode::Catalog)
        .with_eager(["read_file"]);
    let mut responses = vec![completed_with_calls(
        "",
        vec![call(
            "noop-search",
            "tool_search",
            json!({"query": "select:bash"}),
        )],
    )];
    for idx in 1..=6 {
        responses.push(completed_with_calls(
            "",
            vec![call(
                &format!("noop-{idx}"),
                "tool_call",
                json!({"name": "bash", "arguments": {"command": "true"}}),
            )],
        ));
    }
    responses.push(completed_text("should not reach"));

    let (sampler, _) = scripted_handle(responses);
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let handle = spawn_session(
        cwd,
        BTreeMap::new(),
        cfg,
        sampler,
        Arc::new(AtomicPermission::allow_all()),
        chat.clone(),
    );

    let outcome = prompt(&handle, "p1", "loop bash true").await;
    assert_eq!(outcome, TurnOutcome::StationarityEnded);

    let items = chat.items().await.unwrap();
    let bash_calls = items
        .iter()
        .filter(|item| {
            matches!(
                item,
                ConversationItem::Assistant(a)
                    if a.tool_calls.iter().any(|c| c.name == "tool_call")
            )
        })
        .count();
    assert_eq!(
        bash_calls, 4,
        "bridged `bash true` must halt at 4 consecutive steps, got {bash_calls}"
    );
    handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bridged_uppercase_read_file_replays_evidence_on_resume() {
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path().to_path_buf();
    let target = cwd.join("upper.txt");
    std::fs::write(&target, "alpha\n").unwrap();
    let session_path = cwd.join("session.jsonl");
    let cfg = ToolsConfig::default()
        .with_mode(ToolsLoadMode::Catalog)
        .with_eager(Vec::<&str>::new());

    {
        let chat = ChatStateHandle::spawn(session_path.clone(), "sys".into())
            .await
            .unwrap();
        let (sampler, _) = scripted_handle(vec![
            completed_with_calls(
                "",
                vec![call(
                    "u-search",
                    "tool_search",
                    json!({"query": "select:read_file,edit_file"}),
                )],
            ),
            completed_with_calls(
                "",
                vec![call(
                    "u-read",
                    "tool_call",
                    json!({"name": "READ_FILE", "arguments": {"file_path": "upper.txt"}}),
                )],
            ),
            completed_text("read upper"),
        ]);
        let handle = spawn_session(
            cwd.clone(),
            BTreeMap::new(),
            cfg.clone(),
            sampler,
            Arc::new(AtomicPermission::allow_all()),
            chat.clone(),
        );
        assert_eq!(
            prompt(&handle, "p1", "read file uppercase").await,
            TurnOutcome::Completed {
                final_text: "read upper".into()
            }
        );
        handle.shutdown().await.unwrap();
        chat.shutdown_history().await.unwrap();
    }

    let chat = ChatStateHandle::load(session_path, "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(vec![
        completed_with_calls(
            "",
            vec![call(
                "u-edit",
                "tool_call",
                json!({
                    "name": "edit_file",
                    "arguments": {"file_path": "upper.txt", "old_string": "alpha", "new_string": "beta"}
                }),
            )],
        ),
        completed_text("edited after uppercase read"),
    ]);
    let handle = spawn_session(
        cwd,
        BTreeMap::new(),
        cfg,
        sampler,
        Arc::new(AtomicPermission::allow_all()),
        chat.clone(),
    );
    assert_eq!(
        prompt(&handle, "p2", "edit on resume").await,
        TurnOutcome::Completed {
            final_text: "edited after uppercase read".into()
        }
    );
    let items = chat.items().await.unwrap();
    let edit_res = tool_result_for(&items, "u-edit");
    assert_eq!(edit_res.ok, Some(true), "{}", edit_res.content);
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "beta\n");
    handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unreviewed_bridged_todo_write_and_load_skill_arg_errors_keep_correct_events_and_hints() {
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path().to_path_buf();
    std::fs::create_dir_all(cwd.join(".tandrio/skills/hello")).unwrap();
    std::fs::write(
        cwd.join(".tandrio/skills/hello/SKILL.md"),
        "---\nname: hello\ndescription: say hi\n---\nbody\n",
    )
    .unwrap();

    let (sampler, _) = scripted_handle(vec![
        // 1. Unreviewed `tool_call(todo_write)` -> must fail and NOT emit target name `todo_write`.
        completed_with_calls(
            "",
            vec![call(
                "refused-todo",
                "tool_call",
                json!({"name": "todo_write", "arguments": {"todos": []}}),
            )],
        ),
        // 2. Search `load_skill` so we test bridged `PrepareError::InvalidArguments`.
        completed_with_calls(
            "",
            vec![call(
                "search-skill",
                "tool_search",
                json!({"query": "select:load_skill"}),
            )],
        ),
        completed_with_calls(
            "",
            vec![call(
                "bad-skill-args",
                "tool_call",
                json!({"name": "load_skill", "arguments": {"name": "hello", "args": 123}}),
            )],
        ),
        completed_text("done"),
    ]);

    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let cfg = ToolsConfig::default().with_eager(["read_file"]);
    let handle = spawn_session(
        cwd,
        BTreeMap::new(),
        cfg,
        sampler,
        Arc::new(AtomicPermission::allow_all()),
        chat.clone(),
    );
    let mut rx = handle.subscribe().unwrap();

    assert_eq!(
        prompt(&handle, "p1", "test refusal and load_skill").await,
        TurnOutcome::Completed {
            final_text: "done".into()
        }
    );

    let mut events = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        events.push(ev);
    }
    assert!(
        !events.iter().any(|ev| matches!(
            ev,
            shell::SessionEvent::ToolCallPrepared { name, .. }
            | shell::SessionEvent::ToolFinished { name, .. } if name == "todo_write"
        )),
        "unreviewed todo_write refusal must never emit ToolCallPrepared/ToolFinished with name=todo_write: {events:?}"
    );

    let items = chat.items().await.unwrap();
    let todo_res = tool_result_for(&items, "refused-todo");
    assert_eq!(todo_res.ok, Some(false));
    assert!(
        todo_res.content.contains("[tool_call bridge refused]")
            && todo_res.content.contains("has no verified schema review"),
        "{}",
        todo_res.content
    );
    let meta = tools::parse_executed_tool_metadata(todo_res.display.as_ref())
        .expect("unbridged refusal must record executed_tool metadata");
    assert_eq!(meta.name, "tool_call");
    assert!(!meta.bridged);

    let skill_res = tool_result_for(&items, "bad-skill-args");
    assert_eq!(skill_res.ok, Some(false));
    assert!(
        skill_res.content.contains("called through tool_call"),
        "{}",
        skill_res.content
    );

    handle.shutdown().await.unwrap();
}
