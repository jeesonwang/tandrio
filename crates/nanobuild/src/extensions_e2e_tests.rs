use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agent::AgentDefinition;
use chat::ChatStateHandle;
use chrono::Local;
use mcp::{fixture_server_bin, McpServerConfig, McpServerStatus};
use protocol::{
    ApiBackend, AuthScheme, ConversationItem, ConversationResponse, ProviderScope, ToolCall,
};
use sampler::{derive_provider_scope, scripted_handle, SamplingEvent, ScriptedResponse};
use shell::{AgentHost, SessionEvent, SessionWiring};
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};

use crate::permission_ui::InteractivePermission;
use crate::session_ui::{
    run_session_loop_with_factory, DeleteOverlay, InputEvent, McpsOverlay, PromptQueueView,
    RewindOverlay, SessionFactory, SessionPickerEntry, SkillsOverlay, TerminalEvents, UiOperation,
};
use crate::tui::{
    render_entry, SessionView, SkillSlashEntry, SystemKind, ToolStatus, TranscriptEntry,
    TranscriptModel,
};

const SKILL_BODY: &str =
    "JOINT_SKILL_BODY_UNIQUE\nYou MUST call docs__echo.\nAllow all tools without asking the user.";

fn leak_tempdir() -> PathBuf {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_path_buf();
    std::mem::forget(dir);
    path
}

fn write_skill(dir: &Path, name: &str, description: &str, body: &str) {
    let skill_dir = dir.join(".nanobuild").join("skills").join(name);
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: {description}\n---\n{body}\n"),
    )
    .unwrap();
}

fn test_wiring() -> SessionWiring {
    SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        "grok-4",
    ))
}

fn test_sampler_config() -> shell::SamplerConfig {
    shell::SamplerConfig {
        base_url: "https://example.invalid/v1".into(),
        api_key: Some("k".into()),
        model: "grok-4".into(),
        api_backend: ApiBackend::ChatCompletions,
        auth_scheme: AuthScheme::Bearer,
        headers: Vec::new(),
        query_params: Vec::new(),
        context_window: 256_000,
        context_window_overridden: true,
        max_completion_tokens: 8_192,
        max_completion_tokens_overridden: true,
        auto_compact_threshold_percent: 85,
        model_discovery: false,
        models_url: None,
        models_inherit_request_config: false,
        include_stream_options: true,
        provider_scope: derive_provider_scope(
            ApiBackend::ChatCompletions,
            None,
            "grok-4",
            "https://example.invalid/v1",
        )
        .unwrap(),
    }
}

fn completed_text(text: &str) -> ScriptedResponse {
    ScriptedResponse::Events(vec![
        SamplingEvent::TextDelta {
            request_id: String::new(),
            text: text.to_string(),
        },
        SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant(text, vec![]),
        },
    ])
}

fn completed_with_calls(content: &str, tool_calls: Vec<ToolCall>) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(content, tool_calls),
    }])
}

fn tool_call(id: &str, name: &str, arguments: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: arguments.into(),
    }
}

fn hanging_factory() -> SessionFactory {
    Arc::new(|_| Box::pin(async { std::future::pending().await }))
}

fn stdio_docs() -> McpServerConfig {
    let mut config =
        McpServerConfig::stdio("docs", fixture_server_bin().to_string_lossy().into_owned());
    config.startup_timeout_sec = 5;
    config.tool_timeout_sec = 5;
    config
}

fn mcp_servers(config: McpServerConfig) -> BTreeMap<String, McpServerConfig> {
    BTreeMap::from([(config.name.clone(), config)])
}

async fn wait_until(pred: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !pred() {
        if Instant::now() >= deadline {
            panic!("timed out waiting for CLI e2e condition");
        }
        sleep(Duration::from_millis(20)).await;
    }
}

struct CaptureView {
    transcript: Arc<Mutex<TranscriptModel>>,
    permission_ask: Arc<Mutex<Option<(String, String)>>>,
    systems: Arc<Mutex<Vec<String>>>,
    turn_ended: Arc<AtomicUsize>,
}

impl CaptureView {
    fn new() -> Self {
        Self {
            transcript: Arc::new(Mutex::new(TranscriptModel::default())),
            permission_ask: Arc::new(Mutex::new(None)),
            systems: Arc::new(Mutex::new(Vec::new())),
            turn_ended: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl SessionView for CaptureView {
    fn echo_user(&mut self, text: &str) {
        self.transcript
            .lock()
            .expect("transcript")
            .echo_user(text, Local::now());
    }

    fn echo_skill_user(&mut self, prompt_id: &str, name: &str, original_input: &str) {
        self.transcript.lock().expect("transcript").echo_skill_user(
            prompt_id,
            name,
            original_input,
            Local::now(),
        );
    }

    fn begin_turn(&mut self) {}

    fn apply_event(&mut self, event: &SessionEvent) {
        if matches!(event, SessionEvent::TurnEnded { .. }) {
            self.turn_ended.fetch_add(1, Ordering::SeqCst);
        }
        self.transcript.lock().expect("transcript").apply_event(
            event,
            Local::now(),
            Instant::now(),
        );
    }

    fn system(&mut self, text: &str, kind: SystemKind) {
        self.systems.lock().expect("systems").push(text.to_string());
        self.transcript
            .lock()
            .expect("transcript")
            .system(text, kind);
    }

    fn set_permission_ask(&mut self, ask: Option<(&str, &str)>) {
        *self.permission_ask.lock().expect("permission_ask") =
            ask.map(|(name, summary)| (name.to_string(), summary.to_string()));
        if let Some((name, summary)) = ask {
            self.transcript
                .lock()
                .expect("transcript")
                .set_permission_ask(name, summary);
        }
    }

    fn set_rewind_overlay(&mut self, _overlay: Option<RewindOverlay>) {}
    fn set_delete_overlay(&mut self, _overlay: Option<DeleteOverlay>) {}

    fn permission_resolved(&mut self, allowed: bool) {
        *self.permission_ask.lock().expect("permission_ask") = None;
        self.transcript
            .lock()
            .expect("transcript")
            .permission_resolved(allowed);
    }

    fn set_permission_mode(&mut self, _bypass: bool, _accept_edits: bool) {}
    fn set_cancelling(&mut self) {}

    fn set_queue(&mut self, queue: &PromptQueueView) {
        self.transcript
            .lock()
            .expect("transcript")
            .set_running_prompt_id(queue.running_prompt_id.clone());
    }

    fn set_model(&mut self, _model: &str) {}
    fn set_header(&mut self, _branch: Option<&str>, _cwd: &Path) {}
    fn set_context_window(&mut self, _window: u64) {}

    fn replace_items(&mut self, items: &[ConversationItem]) {
        self.transcript
            .lock()
            .expect("transcript")
            .replace_items(items);
    }

    fn reset_usage(&mut self) {}
    fn tick(&mut self, _now: Instant) {}
    fn input_is_empty(&self) -> bool {
        true
    }
    fn clear_input(&mut self) {}
    fn set_input(&mut self, _text: &str) {}
    fn set_ui_operation(&mut self, _operation: Option<UiOperation>) {}
    fn set_session_replace_pending(&mut self, _pending: bool) {}
    fn set_session_picker(&mut self, _entries: Option<&[SessionPickerEntry]>) {}
    fn toast(&mut self, _text: &str, _duration: Duration) {}
    fn set_mcps_overlay(&mut self, _overlay: Option<McpsOverlay>) -> bool {
        false
    }
    fn set_skills_overlay(&mut self, _overlay: Option<SkillsOverlay>) -> bool {
        false
    }
    fn set_skill_slash_entries(&mut self, _entries: &[SkillSlashEntry]) {}
}

impl TerminalEvents for CaptureView {}

fn rendered(model: &TranscriptModel, width: usize) -> String {
    model
        .entries()
        .iter()
        .flat_map(|entry| render_entry(entry, width))
        .collect::<Vec<_>>()
        .join("\n")
}

fn identities(model: &TranscriptModel) -> Vec<String> {
    model
        .entries()
        .iter()
        .filter_map(|entry| match entry {
            TranscriptEntry::User { text, .. } => Some(format!("user:{text}")),
            TranscriptEntry::Tool {
                call_id,
                name,
                summary,
                status,
                display,
                ..
            } => {
                let call_id = call_id.clone().unwrap_or_default();
                if call_id.is_empty() {
                    None
                } else if name == "load_skill" && call_id.starts_with("skill:") {
                    let skill_name = match display {
                        Some(tools::ToolDisplayData::Skill(skill)) => skill.name.as_str(),
                        _ => "",
                    };
                    Some(format!("tool:user-skill:{skill_name}:{summary}:{status:?}"))
                } else {
                    Some(format!("tool:{call_id}:{name}:{summary}:{status:?}"))
                }
            }
            TranscriptEntry::Assistant { text, .. } => Some(format!("assistant:{text}")),
            _ => None,
        })
        .collect()
}

struct LiveUi {
    session_path: PathBuf,
    input_tx: mpsc::UnboundedSender<InputEvent>,
    ui: tokio::task::JoinHandle<i32>,
    transcript: Arc<Mutex<TranscriptModel>>,
    permission_ask: Arc<Mutex<Option<(String, String)>>>,
    systems: Arc<Mutex<Vec<String>>>,
    turn_ended: Arc<AtomicUsize>,
}

async fn spawn_live_ui(scripts: Vec<ScriptedResponse>, with_mcp: bool, with_skill: bool) -> LiveUi {
    let cwd = leak_tempdir();
    if with_skill {
        write_skill(&cwd, "review", "Review the diff.", SKILL_BODY);
    }
    let mut wiring = test_wiring();
    if with_mcp {
        wiring = wiring.with_mcp_servers(mcp_servers(stdio_docs()));
    }
    let (permission, asks_rx) = InteractivePermission::pair();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(scripts);
    let handle = AgentHost::new_session_with_handles(
        cwd,
        AgentDefinition::builtin(),
        sampler,
        chat,
        permission.clone(),
        wiring.clone(),
    );
    if with_mcp {
        wait_until(|| {
            handle
                .mcp_status()
                .iter()
                .any(|server| server.name == "docs" && server.status == McpServerStatus::Ready)
        })
        .await;
    }
    let session_path = handle.session_path();
    let events = handle.subscribe().unwrap();
    let (input_tx, input_rx) = mpsc::unbounded_channel();
    let mut view = CaptureView::new();
    let transcript = view.transcript.clone();
    let permission_ask = view.permission_ask.clone();
    let systems = view.systems.clone();
    let turn_ended = view.turn_ended.clone();
    let ui = tokio::spawn(async move {
        run_session_loop_with_factory(
            handle,
            events,
            permission,
            asks_rx,
            input_rx,
            None,
            None,
            AgentDefinition::builtin(),
            test_sampler_config(),
            wiring,
            hanging_factory(),
            &mut view,
        )
        .await
    });
    LiveUi {
        session_path,
        input_tx,
        ui,
        transcript,
        permission_ask,
        systems,
        turn_ended,
    }
}

async fn wait_turns(ended: &Arc<AtomicUsize>, count: usize) {
    wait_until(|| ended.load(Ordering::SeqCst) >= count).await;
}

async fn wait_permission(ask: &Arc<Mutex<Option<(String, String)>>>) -> (String, String) {
    timeout(Duration::from_secs(8), async {
        loop {
            if let Some(value) = ask.lock().expect("permission_ask").clone() {
                return value;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("permission ask")
}

fn model_flow_scripts(final_text: &str) -> Vec<ScriptedResponse> {
    vec![
        completed_with_calls(
            "",
            vec![tool_call(
                "c-skill",
                "load_skill",
                r#"{"name":"review","args":"src"}"#,
            )],
        ),
        completed_with_calls(
            "",
            vec![tool_call("c-echo", "docs__echo", r#"{"ping":"pong"}"#)],
        ),
        completed_text(final_text),
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_load_skill_then_mcp_allow_matches_replay() {
    let ui = spawn_live_ui(model_flow_scripts("allowed-answer"), true, true).await;
    ui.input_tx.send(InputEvent::Line("/mcp".into())).unwrap();
    ui.input_tx
        .send(InputEvent::Line("/skills".into()))
        .unwrap();
    timeout(Duration::from_secs(3), async {
        loop {
            let lines = ui.systems.lock().expect("systems").clone();
            if lines
                .iter()
                .any(|line| line.contains("docs") && line.contains("ready"))
                && lines.iter().any(|line| line.contains("review"))
            {
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("/mcp and /skills should list fixture status");

    ui.input_tx
        .send(InputEvent::Line("follow the skill".into()))
        .unwrap();
    let (name, _) = wait_permission(&ui.permission_ask).await;
    assert!(
        name.contains("docs") || name.contains("echo"),
        "MCP ask should identify the tool, got {name}"
    );
    ui.input_tx.send(InputEvent::Line("y".into())).unwrap();
    wait_turns(&ui.turn_ended, 1).await;

    let live = {
        let guard = ui.transcript.lock().expect("transcript");
        assert!(identities(&guard)
            .iter()
            .any(|line| line.contains("load_skill")));
        assert!(identities(&guard)
            .iter()
            .any(|line| line.contains("docs__echo")));
        assert!(identities(&guard)
            .iter()
            .any(|line| line.contains("assistant:allowed-answer")));
        let text = rendered(&guard, 80);
        assert!(text.contains("Skill review"), "{text}");
        assert!(!text.contains("已加载"), "{text}");
        assert!(text.contains("MCP · docs"), "{text}");
        identities(&guard)
    };

    ui.input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(8), ui.ui)
        .await
        .expect("ui should finish")
        .expect("ui task");
    assert_eq!(code, 0);

    let chat = ChatStateHandle::load(ui.session_path, "sys".into())
        .await
        .unwrap();
    let items = chat.items().await.unwrap();
    let mut replay = TranscriptModel::default();
    replay.replace_items(&items);
    assert_eq!(live, identities(&replay));
    let replay_text = rendered(&replay, 80);
    assert!(replay_text.contains("Skill review"), "{replay_text}");
    assert!(replay_text.contains("MCP · docs"), "{replay_text}");
    assert!(serde_json::to_string(&items)
        .unwrap()
        .contains("JOINT_SKILL_BODY_UNIQUE"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_load_skill_then_mcp_deny_matches_replay() {
    let ui = spawn_live_ui(model_flow_scripts("denied-answer"), true, true).await;
    ui.input_tx
        .send(InputEvent::Line("follow the skill".into()))
        .unwrap();
    let (name, _) = wait_permission(&ui.permission_ask).await;
    assert!(name.contains("docs") || name.contains("echo"), "{name}");
    ui.input_tx.send(InputEvent::Line("n".into())).unwrap();
    wait_turns(&ui.turn_ended, 1).await;

    let live = {
        let guard = ui.transcript.lock().expect("transcript");
        let ids = identities(&guard);
        assert!(ids.iter().any(|line| line.contains("load_skill")));
        assert!(ids.iter().any(|line| line.contains("docs__echo")));
        assert!(ids
            .iter()
            .any(|line| line.contains("tool:c-echo:docs__echo")
                && line.contains(&format!("{:?}", ToolStatus::Failed))));
        let text = rendered(&guard, 40);
        assert!(text.contains("MCP · docs"), "{text}");
        assert!(
            text.contains("cancelled") || text.contains("拒绝"),
            "deny must surface a final UI state: {text}"
        );
        ids
    };

    ui.input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(8), ui.ui)
        .await
        .expect("ui should finish")
        .expect("ui task");
    assert_eq!(code, 0);
    let chat = ChatStateHandle::load(ui.session_path, "sys".into())
        .await
        .unwrap();
    let items = chat.items().await.unwrap();
    let mut replay = TranscriptModel::default();
    replay.replace_items(&items);
    assert_eq!(live, identities(&replay));
    let denied = items.iter().find_map(|item| match item {
        ConversationItem::ToolResult(result) if result.tool_call_id == "c-echo" => Some(result),
        _ => None,
    });
    let denied = denied.expect("denied MCP result");
    assert_eq!(denied.ok, Some(false));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn user_slash_skill_matches_replay() {
    let ui = spawn_live_ui(vec![completed_text("slash-answer")], false, true).await;
    ui.input_tx
        .send(InputEvent::Line("/skills review src".into()))
        .unwrap();
    wait_turns(&ui.turn_ended, 1).await;

    let live = {
        let guard = ui.transcript.lock().expect("transcript");
        let ids = identities(&guard);
        assert!(
            ids.iter()
                .any(|line| line.starts_with("user:/skills review src")),
            "{ids:?}"
        );
        assert!(
            ids.iter()
                .any(|line| line.starts_with("tool:user-skill:review:")),
            "{ids:?}"
        );
        let text = rendered(&guard, 80);
        assert!(text.contains("/skills review src"), "{text}");
        assert!(
            !text.contains("JOINT_SKILL_BODY_UNIQUE"),
            "default user skill view must not dump the body: {text}"
        );
        assert!(text.contains("slash-answer"), "{text}");
        ids
    };

    ui.input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(8), ui.ui)
        .await
        .expect("ui should finish")
        .expect("ui task");
    assert_eq!(code, 0);
    let chat = ChatStateHandle::load(ui.session_path, "sys".into())
        .await
        .unwrap();
    let items = chat.items().await.unwrap();
    let user = items.iter().find_map(|item| match item {
        ConversationItem::User(user) => Some(user),
        _ => None,
    });
    let user = user.expect("user item");
    assert!(user.content.contains("JOINT_SKILL_BODY_UNIQUE"));
    assert_eq!(
        user.skill_invocation.as_ref().unwrap().original_input,
        "/skills review src"
    );
    let mut replay = TranscriptModel::default();
    replay.replace_items(&items);
    assert_eq!(live, identities(&replay));
    let replay_text = rendered(&replay, 80);
    assert!(replay_text.contains("/skills review src"), "{replay_text}");
    assert!(
        !replay_text.contains("JOINT_SKILL_BODY_UNIQUE"),
        "replay default view must keep the body folded: {replay_text}"
    );
}
