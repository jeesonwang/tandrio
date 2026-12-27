//! Scoped permission decisions, denial memory, and child attribution.
//! The sampler is scripted and never dials the network.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use acp::{
    AcpResult, FactoryContext, ProtocolFlavor, RuntimeSession, ServerLimits, SessionBindings,
    SessionFactory, SessionStart, SessionStorageLayout, ShellSessionFactory,
};
use protocol::{ConversationResponse, ExecutionOwner, StopReason, ToolCall};
use sampler::{scripted_handle, EndpointUpdate, SamplingEvent, ScriptedResponse};
use serde_json::{json, Value};
use shell::{PermissionMode, RouteSnapshot};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tools::{
    DangerousShellKind, OnceApprovalBinding, OnceApprovalReason, OnceApprovalReply,
    OnceApprovalRequest, PermissionDecision, PermissionPreview, PermissionRequirement,
};

use crate::common;

use common::runtime::AcpTestRig;

const SECRET: &str = "scoped-secret-canary";

struct Scripts {
    queue: Arc<Mutex<VecDeque<Vec<ScriptedResponse>>>>,
}

impl Scripts {
    fn new(sessions: Vec<Vec<ScriptedResponse>>) -> Self {
        Self {
            queue: Arc::new(Mutex::new(VecDeque::from(sessions))),
        }
    }

    fn factory(&self, root: &Path) -> ShellSessionFactory {
        let queue = Arc::clone(&self.queue);
        ShellSessionFactory::new(SessionStorageLayout {
            root: root.to_path_buf(),
        })
        .with_sampler_factory(move || {
            let scripts = queue
                .lock()
                .expect("scripts")
                .pop_front()
                .unwrap_or_default();
            scripted_handle(scripts).0
        })
        .with_route(local_route())
    }
}

async fn start(version: ProtocolFlavor, scripts: Scripts) -> (AcpTestRig, PathBuf) {
    start_with(version, scripts, PermissionMode::Default, false).await
}

async fn start_with(
    version: ProtocolFlavor,
    scripts: Scripts,
    mode: PermissionMode,
    subagents: bool,
) -> (AcpTestRig, PathBuf) {
    let home = tempfile::tempdir().expect("temp home");
    let root = home.path().to_path_buf();
    let mut factory = scripts.factory(&root).with_permission_mode(mode);
    if subagents {
        factory = factory.with_subagents();
    }
    let mut gateway = AcpTestRig::start_with_factory(
        version,
        ServerLimits::default(),
        Arc::new(factory) as Arc<dyn SessionFactory>,
        home,
    )
    .await;
    let init = gateway.initialize().await;
    assert!(init.get("result").is_some(), "{init}");
    (gateway, root)
}

fn local_route() -> RouteSnapshot {
    RouteSnapshot {
        route_name: "local".into(),
        model_id: "tandrio".into(),
        endpoint: EndpointUpdate {
            base_url: "http://127.0.0.1:9/v1".into(),
            api_key: None,
            api_backend: protocol::ApiBackend::ChatCompletions,
            auth_scheme: protocol::AuthScheme::None,
            headers: Vec::new(),
            header_values: Default::default(),
            command_cwd: None,
            query_params: Vec::new(),
            model: "tandrio".into(),
            context_window: 8_192,
            max_completion_tokens: 1_024,
            context_window_overridden: true,
            max_completion_tokens_overridden: true,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: false,
            accepts_images: false,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
        },
        reasoning: false,
        parallel_tool_calls: None,
        startup_thinking: None,
        thinking_map: std::collections::BTreeMap::new(),
    }
}

fn bash(id: &str, command: &str) -> ScriptedResponse {
    let arguments = serde_json::json!({ "command": command }).to_string();
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(
            "",
            vec![ToolCall {
                id: id.into(),
                name: "bash".into(),
                arguments,
            }],
        ),
    }])
}

fn read_env() -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(
            "",
            vec![ToolCall {
                id: "read-env".into(),
                name: "read_file".into(),
                arguments: r#"{"file_path":".env"}"#.into(),
            }],
        ),
    }])
}

fn spawn_child(message: &str) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(
            "",
            vec![ToolCall {
                id: "spawn-1".into(),
                name: "spawn_agent".into(),
                arguments: serde_json::json!({ "task_name": "worker", "message": message })
                    .to_string(),
            }],
        ),
    }])
}

fn two_bash() -> ScriptedResponse {
    let first = serde_json::json!({ "command": "touch v2-one.ran" }).to_string();
    let second = serde_json::json!({ "command": "touch v2-two.ran" }).to_string();
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(
            "",
            vec![
                ToolCall {
                    id: "v2-1".into(),
                    name: "bash".into(),
                    arguments: first,
                },
                ToolCall {
                    id: "v2-2".into(),
                    name: "bash".into(),
                    arguments: second,
                },
            ],
        ),
    }])
}

fn done(text: &str) -> ScriptedResponse {
    let mut response = ConversationResponse::assistant(text, vec![]);
    response.stop_reason = Some(StopReason::Stop);
    ScriptedResponse::Events(vec![
        SamplingEvent::TextDelta {
            request_id: String::new(),
            text: text.into(),
        },
        SamplingEvent::Completed {
            request_id: String::new(),
            response,
        },
    ])
}

fn prompt(session: &str, text: &str) -> Value {
    json!({
        "sessionId": session,
        "prompt": [{"type": "text", "text": text}]
    })
}

fn permission_frames(gateway: &AcpTestRig) -> Vec<Value> {
    gateway
        .trace()
        .frames
        .iter()
        .filter(|frame| frame["method"] == "session/request_permission")
        .cloned()
        .collect()
}

fn option_names(frame: &Value) -> Vec<String> {
    frame["params"]["options"]
        .as_array()
        .unwrap_or(&Vec::new())
        .iter()
        .filter_map(|option| option["name"].as_str().map(str::to_string))
        .collect()
}

fn option_kinds(frame: &Value) -> Vec<String> {
    frame["params"]["options"]
        .as_array()
        .unwrap_or(&Vec::new())
        .iter()
        .filter_map(|option| option["kind"].as_str().map(str::to_string))
        .collect()
}

fn wire_id(frame: &Value) -> String {
    frame["params"]["toolCall"]["toolCallId"]
        .as_str()
        .or_else(|| frame["params"]["subject"]["toolCall"]["toolCallId"].as_str())
        .or_else(|| frame["params"]["subject"]["toolCallId"].as_str())
        .unwrap_or_default()
        .to_string()
}

fn frame_text(frame: &Value) -> String {
    frame.to_string()
}

async fn wait_permission(gateway: &mut AcpTestRig, seen: usize) -> Value {
    let found = timeout(Duration::from_secs(8), async {
        loop {
            let frames = permission_frames(gateway);
            if frames.len() > seen {
                return frames[seen].clone();
            }
            gateway.collect().await;
        }
    })
    .await;
    found.unwrap_or_else(|_| panic!("permission request was not sent: {}", trace_of(gateway)))
}

async fn settle(gateway: &mut AcpTestRig, id: &str) -> Value {
    gateway.wait_id(id).await
}

fn trace_of(gateway: &AcpTestRig) -> String {
    serde_json::to_string(&gateway.trace().frames).unwrap_or_default()
}

fn scope_wording(names: &[String]) -> String {
    let tails: Vec<&str> = names
        .iter()
        .map(|name| name.split_once(": ").map(|(_, tail)| tail).unwrap_or(""))
        .collect();
    assert!(
        tails.len() >= 2
            && tails
                .iter()
                .all(|tail| *tail == tails[0] && !tail.is_empty()),
        "option names do not share one scope wording: {names:?}"
    );
    tails[0].to_string()
}

struct CaptureRuntime {
    inner: ShellSessionFactory,
    handle: Arc<Mutex<Option<Arc<shell::SessionHandle>>>>,
}

#[async_trait::async_trait]
impl SessionFactory for CaptureRuntime {
    fn storage(&self) -> Option<SessionStorageLayout> {
        self.inner.storage()
    }

    async fn create(
        &self,
        start: SessionStart,
        bindings: SessionBindings,
    ) -> AcpResult<RuntimeSession> {
        let runtime = self.inner.create(start, bindings).await?;
        *self.handle.lock().unwrap() = Some(Arc::clone(&runtime.handle));
        Ok(runtime)
    }

    async fn catalog(&self, context: &FactoryContext) -> AcpResult<Vec<RouteSnapshot>> {
        self.inner.catalog(context).await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trusted_once_has_two_wire_choices_and_rejects_stale_replies_in_both_versions() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let home = tempfile::tempdir().unwrap();
        let captured = Arc::new(Mutex::new(None));
        let factory = CaptureRuntime {
            inner: Scripts::new(Vec::new())
                .factory(home.path())
                .with_permission_mode(PermissionMode::Auto),
            handle: Arc::clone(&captured),
        };
        let mut gateway = AcpTestRig::start_with_factory(
            flavor,
            ServerLimits::default(),
            Arc::new(factory),
            home,
        )
        .await;
        assert!(gateway.initialize().await.get("result").is_some());
        let session = gateway.open_session().await;
        let handle = captured.lock().unwrap().take().unwrap();
        let permission = handle.permission();
        let owner = ExecutionOwner {
            session_id: handle.session_id(),
            executor_id: Some(handle.session_id()),
            turn_id: Some("once-transport-test".into()),
        };
        let turn_cancel = CancellationToken::new();
        permission.bind_turn(&owner, 1, &turn_cancel);

        for (seen, option) in ["allow-always", "unknown", "allow-once", "allow-once"]
            .into_iter()
            .enumerate()
        {
            let call_id = format!("once-{seen}");
            let binding = OnceApprovalBinding::new(owner.clone(), call_id.clone(), [250; 32]);
            let mut preview = PermissionPreview::new(&call_id, "Confirm the pending Shell action");
            preview.execution_owner = Some(owner.clone());
            preview.requirement = PermissionRequirement::Once;
            let request = OnceApprovalRequest {
                tool_name: "bash".into(),
                binding: binding.clone(),
                preview,
                reason: OnceApprovalReason::Dangerous(DangerousShellKind::GitDiscard),
            };
            let scoped = Arc::clone(&permission);
            let pending = tokio::spawn(async move { scoped.request_once(&request).await });
            let frame = wait_permission(&mut gateway, seen).await;
            assert_eq!(frame["params"]["sessionId"], session);
            let options = frame["params"]["options"].as_array().unwrap();
            let ids: Vec<_> = options
                .iter()
                .map(|option| option["optionId"].as_str().unwrap())
                .collect();
            assert_eq!(ids, ["allow-once", "reject-once"]);
            let kinds = option_kinds(&frame);
            assert_eq!(kinds, ["allow_once", "reject_once"]);
            let wire = frame_text(&frame);
            assert!(!wire.contains("fingerprint"));
            if seen == 3 {
                permission.bind_turn(&owner, 2, &turn_cancel);
            }
            gateway
                .reply(
                    frame["id"].as_str().unwrap(),
                    json!({"outcome": {"outcome": "selected", "optionId": option}}),
                )
                .await;
            let reply = timeout(Duration::from_secs(5), pending)
                .await
                .expect("once reply must settle")
                .unwrap();
            match (seen, reply) {
                (2, OnceApprovalReply::Confirmed(receipt)) => assert!(receipt.consume(&binding)),
                (2, _) => panic!("live allow-once did not confirm"),
                (_, OnceApprovalReply::Confirmed(_)) => {
                    panic!("invalid choice or stale generation produced a receipt")
                }
                _ => {}
            }
        }
        permission.clear_turn(&owner, 2);
    }
}

struct LateReply {
    executions: u64,
}

struct HardDenied {
    client_requests: usize,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn permission_scope_and_late_reply() {
    remembered_rejection_blocks_the_same_scope().await;
    four_options_share_scope_wording().await;
    decisions_and_new_connection().await;
    let unknown_outcome = unknown_and_illegal().await;
    assert_eq!(unknown_outcome, PermissionDecision::Deny);
    let late_reply = late_reply_executes_nothing(ProtocolFlavor::V1).await;
    assert_eq!(late_reply.executions, 0);
    let hard_denied = hard_deny_beats_bypass().await;
    assert_eq!(hard_denied.client_requests, 0);
    let (parent_wire_id, child_wire_id) = parent_and_child_wire_ids().await;
    assert_ne!(parent_wire_id, child_wire_id);
    v2_title_is_not_the_subject().await;
}

async fn remembered_rejection_blocks_the_same_scope() {
    let scripts = Scripts::new(vec![vec![
        bash("reject-1", "touch reject-always.ran"),
        bash("reject-2", "touch reject-always.ran"),
        done("still-rejected"),
        bash("other-1", "touch other.ran"),
    ]]);
    let (mut gateway, _) = start(ProtocolFlavor::V1, scripts).await;
    let session = gateway.open_session().await;
    gateway
        .begin_call_id("reject-a", "session/prompt", prompt(&session, "reject"))
        .await;
    let asked = wait_permission(&mut gateway, 0).await;
    let names = option_names(&asked);
    assert!(
        names.iter().any(|name| name.contains("Reject always")),
        "proved scope must offer reject always: {names:?}"
    );
    gateway
        .reply(
            asked["id"].as_str().unwrap(),
            json!({"outcome": {"outcome": "selected", "optionId": "reject-always"}}),
        )
        .await;
    let first = settle(&mut gateway, "reject-a").await;
    assert_eq!(first["result"]["stopReason"], "end_turn", "{first}");
    assert!(
        !gateway.cwd().join("reject-always.ran").exists(),
        "reject always must not execute"
    );
    let before = permission_frames(&gateway).len();
    gateway
        .begin_call_id("reject-b", "session/prompt", prompt(&session, "again"))
        .await;
    let second = timeout(Duration::from_secs(4), async {
        loop {
            if gateway
                .trace()
                .frames
                .iter()
                .any(|frame| frame["id"] == "reject-b" && frame.get("result").is_some())
            {
                return "done";
            }
            if permission_frames(&gateway).len() > before {
                return "asked";
            }
            gateway.collect().await;
        }
    })
    .await;
    assert_eq!(
        second.unwrap_or("timed out"),
        "done",
        "remembered rejection was not applied before auto-allow: {}",
        trace_of(&gateway)
    );
    assert!(
        !gateway.cwd().join("reject-always.ran").exists(),
        "remembered denial executed"
    );
    gateway
        .begin_call_id("reject-c", "session/prompt", prompt(&session, "other"))
        .await;
    let other = wait_permission(&mut gateway, before).await;
    assert!(
        frame_text(&other).contains("touch other.ran"),
        "a different command must not reuse the denied range: {other}"
    );
    gateway
        .reply(
            other["id"].as_str().unwrap(),
            json!({"outcome": {"outcome": "selected", "optionId": "reject-once"}}),
        )
        .await;
    let _ = settle(&mut gateway, "reject-c").await;
}

async fn four_options_share_scope_wording() {
    let scripts = Scripts::new(vec![vec![
        bash("once-1", "touch once.ran"),
        done("once-done"),
    ]]);
    let (mut gateway, _) = start(ProtocolFlavor::V1, scripts).await;
    let session = gateway.open_session().await;
    gateway
        .begin_call_id("once", "session/prompt", prompt(&session, "once"))
        .await;
    let asked = wait_permission(&mut gateway, 0).await;
    let names = option_names(&asked);
    let kinds = option_kinds(&asked);
    assert_eq!(
        kinds,
        vec![
            "allow_once".to_string(),
            "allow_always".to_string(),
            "reject_once".to_string(),
            "reject_always".to_string(),
        ],
        "proved scope offers four option kinds: {asked}"
    );
    let wording = scope_wording(&names);
    assert!(
        wording.contains("touch once.ran"),
        "scope wording must name the access range: {names:?}"
    );
    assert!(
        wording.contains("bash"),
        "scope wording must name the tool: {names:?}"
    );
    gateway
        .reply(
            asked["id"].as_str().unwrap(),
            json!({"outcome": {"outcome": "selected", "optionId": "allow-once"}}),
        )
        .await;
    let done = settle(&mut gateway, "once").await;
    assert_eq!(done["result"]["stopReason"], "end_turn", "{done}");
    assert!(
        gateway.cwd().join("once.ran").exists(),
        "allow once must execute"
    );
}

async fn decisions_and_new_connection() {
    let scripts = Scripts::new(vec![vec![
        bash("always-1", "echo a >> always.log"),
        done("always-a"),
        bash("always-2", "echo a >> always.log"),
        done("always-b"),
        bash("once-reject", "touch reject-once.ran"),
        bash("once-reject-2", "touch reject-once.ran"),
    ]]);
    let (mut gateway, _) = start(ProtocolFlavor::V1, scripts).await;
    let session = gateway.open_session().await;
    gateway
        .begin_call_id("always-a", "session/prompt", prompt(&session, "always"))
        .await;
    let asked = wait_permission(&mut gateway, 0).await;
    gateway
        .reply(
            asked["id"].as_str().unwrap(),
            json!({"outcome": {"outcome": "selected", "optionId": "allow-always"}}),
        )
        .await;
    let _ = settle(&mut gateway, "always-a").await;
    let before = permission_frames(&gateway).len();
    gateway
        .begin_call_id("always-b", "session/prompt", prompt(&session, "repeat"))
        .await;
    let repeated = timeout(Duration::from_secs(4), async {
        loop {
            if gateway
                .trace()
                .frames
                .iter()
                .any(|frame| frame["id"] == "always-b" && frame.get("result").is_some())
            {
                return "done";
            }
            if permission_frames(&gateway).len() > before {
                return "asked";
            }
            gateway.collect().await;
        }
    })
    .await;
    assert_eq!(
        repeated.unwrap_or("timed out"),
        "done",
        "allow always did not cover the same scope"
    );
    let logged = std::fs::read_to_string(gateway.cwd().join("always.log")).unwrap_or_default();
    assert_eq!(
        logged.lines().filter(|line| *line == "a").count(),
        2,
        "allow always must execute both times: {logged:?}"
    );

    gateway
        .begin_call_id("rej-once", "session/prompt", prompt(&session, "rej"))
        .await;
    let reject = wait_permission(&mut gateway, before).await;
    gateway
        .reply(
            reject["id"].as_str().unwrap(),
            json!({"outcome": {"outcome": "selected", "optionId": "reject-once"}}),
        )
        .await;
    let _ = settle(&mut gateway, "rej-once").await;
    assert!(!gateway.cwd().join("reject-once.ran").exists());
    let after_once = permission_frames(&gateway).len();
    gateway
        .begin_call_id(
            "rej-once-2",
            "session/prompt",
            prompt(&session, "rej-again"),
        )
        .await;
    let again = wait_permission(&mut gateway, after_once).await;
    assert!(
        frame_text(&again).contains("touch reject-once.ran"),
        "reject once must not be remembered"
    );
    gateway
        .reply(
            again["id"].as_str().unwrap(),
            json!({"outcome": {"outcome": "selected", "optionId": "reject-once"}}),
        )
        .await;
    let _ = settle(&mut gateway, "rej-once-2").await;

    let fresh = Scripts::new(vec![vec![
        bash("fresh-1", "echo a >> always.log"),
        done("fresh-done"),
    ]]);
    let (mut other, _) = start(ProtocolFlavor::V1, fresh).await;
    let other_session = other.open_session().await;
    other
        .begin_call_id(
            "fresh",
            "session/prompt",
            prompt(&other_session, "new-connection"),
        )
        .await;
    let inherited = wait_permission(&mut other, 0).await;
    assert!(
        frame_text(&inherited).contains("always.log"),
        "a new connection must not inherit remembered allows"
    );
    other
        .reply(
            inherited["id"].as_str().unwrap(),
            json!({"outcome": {"outcome": "selected", "optionId": "reject-once"}}),
        )
        .await;
    let _ = settle(&mut other, "fresh").await;

    let sibling = Scripts::new(vec![
        vec![bash("sib-1", "echo a >> always.log"), done("sib-a")],
        vec![bash("sib-2", "echo a >> always.log"), done("sib-b")],
    ]);
    let (mut same, _) = start(ProtocolFlavor::V1, sibling).await;
    let first = same.open_session().await;
    let second = same.open_session().await;
    same.begin_call_id("sib-a", "session/prompt", prompt(&first, "a"))
        .await;
    let allow = wait_permission(&mut same, 0).await;
    same.reply(
        allow["id"].as_str().unwrap(),
        json!({"outcome": {"outcome": "selected", "optionId": "allow-always"}}),
    )
    .await;
    let _ = settle(&mut same, "sib-a").await;
    same.begin_call_id("sib-b", "session/prompt", prompt(&second, "b"))
        .await;
    let separate = wait_permission(&mut same, 1).await;
    assert_ne!(first, second);
    assert!(
        frame_text(&separate).contains("always.log"),
        "another session must not inherit remembered allows"
    );
    same.reply(
        separate["id"].as_str().unwrap(),
        json!({"outcome": {"outcome": "selected", "optionId": "reject-once"}}),
    )
    .await;
    let _ = settle(&mut same, "sib-b").await;
}

async fn unknown_and_illegal() -> PermissionDecision {
    let scripts = Scripts::new(vec![vec![
        bash("bad-1", "touch illegal.ran"),
        bash("unk-1", "touch unknown.ran"),
    ]]);
    let (mut gateway, _) = start(ProtocolFlavor::V1, scripts).await;
    let session = gateway.open_session().await;
    gateway
        .begin_call_id("illegal", "session/prompt", prompt(&session, "illegal"))
        .await;
    let illegal = wait_permission(&mut gateway, 0).await;
    gateway
        .reply(
            illegal["id"].as_str().unwrap(),
            json!({"outcome": {"outcome": "selected", "optionId": "not-a-real-option"}}),
        )
        .await;
    let illegal_done = settle(&mut gateway, "illegal").await;
    assert_eq!(
        illegal_done["result"]["stopReason"], "end_turn",
        "{illegal_done}"
    );
    assert!(
        !gateway.cwd().join("illegal.ran").exists(),
        "an unknown option id must not allow"
    );
    gateway
        .begin_call_id("unknown", "session/prompt", prompt(&session, "unknown"))
        .await;
    let unknown = wait_permission(&mut gateway, 1).await;
    gateway
        .reply(
            unknown["id"].as_str().unwrap(),
            json!({"outcome": {"outcome": "shrug"}}),
        )
        .await;
    let unknown_done = settle(&mut gateway, "unknown").await;
    assert_eq!(
        unknown_done["result"]["stopReason"], "end_turn",
        "{unknown_done}"
    );
    if gateway.cwd().join("unknown.ran").exists() {
        PermissionDecision::Allow
    } else {
        PermissionDecision::Deny
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_late_permission_reply_preserves_same_session_followup() {
    let late_reply = late_reply_executes_nothing(ProtocolFlavor::V2).await;
    assert_eq!(late_reply.executions, 0);
}

// A regression that lets a retired permission owner resume would create late.ran;
// a stuck session after cancellation would prevent the ordinary follow-up turn.
async fn late_reply_executes_nothing(flavor: ProtocolFlavor) -> LateReply {
    let scripts = Scripts::new(vec![vec![
        bash("late-1", "touch late.ran"),
        done("late-done"),
    ]]);
    let (mut gateway, _) = start(flavor, scripts).await;
    let session = gateway.open_session().await;
    let output = gateway.cwd().join("late.ran");
    gateway
        .begin_call_id("late", "session/prompt", prompt(&session, "late"))
        .await;
    let asked = wait_permission(&mut gateway, 0).await;
    assert_eq!(asked["params"]["sessionId"], session);
    assert!(!wire_id(&asked).is_empty());
    assert!(asked["params"]["options"]
        .as_array()
        .unwrap()
        .iter()
        .any(|option| option["optionId"] == "allow-once"));
    assert_eq!(gateway.pending_reverse_requests(), 1);
    assert!(!output.exists());
    let cancel_start = gateway.trace().frames.len();
    gateway
        .notify("session/cancel", json!({"sessionId": session}))
        .await;
    let cancelled = settle(&mut gateway, "late").await;
    if flavor == ProtocolFlavor::V1 {
        assert_eq!(
            cancelled["result"]["stopReason"], "cancelled",
            "{cancelled}"
        );
    } else {
        assert!(cancelled["result"]["messageId"].is_string());
        wait_late_permission_idle(&mut gateway, &session, cancel_start, "cancelled").await;
    }
    let cancelled_ticket = gateway.response_ticket("late").await;
    gateway
        .written(cancelled_ticket)
        .await
        .expect("prompt response Written");
    assert_eq!(gateway.pending_reverse_requests(), 0);
    assert!(!output.exists());
    gateway
        .reply(
            asked["id"].as_str().unwrap(),
            json!({"outcome": {"outcome": "selected", "optionId": "allow-once"}}),
        )
        .await;
    // The follow-up travels after the matching late reply on the same ordered
    // input stream. Its real completion is the processing barrier, not a sleep.
    let followup_start = gateway.trace().frames.len();
    gateway
        .begin_call_id(
            "late-followup",
            "session/prompt",
            prompt(&session, "ordinary followup"),
        )
        .await;
    let followup = settle(&mut gateway, "late-followup").await;
    if flavor == ProtocolFlavor::V1 {
        assert_eq!(followup["result"]["stopReason"], "end_turn", "{followup}");
    } else {
        assert!(followup["result"]["messageId"].is_string());
        wait_late_permission_idle(&mut gateway, &session, followup_start, "end_turn").await;
    }
    let followup_ticket = gateway.response_ticket("late-followup").await;
    gateway
        .written(followup_ticket)
        .await
        .expect("followup response Written");
    assert!(
        gateway.trace().frames[followup_start..]
            .iter()
            .any(|frame| {
                frame["method"] == "session/update"
                    && frame["params"]["sessionId"] == session
                    && if flavor == ProtocolFlavor::V1 {
                        frame["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
                            && frame["params"]["update"]["content"]["text"] == "late-done"
                    } else {
                        frame["params"]["update"]["sessionUpdate"] == "agent_message"
                            && frame["params"]["update"]["content"].as_array().is_some_and(
                                |blocks| {
                                    blocks.iter().any(|block| {
                                        block["type"] == "text" && block["text"] == "late-done"
                                    })
                                },
                            )
                    }
            }),
        "the ordinary followup must consume the remaining sampler response"
    );
    assert_eq!(gateway.pending_reverse_requests(), 0);
    assert_eq!(permission_frames(&gateway).len(), 1);
    let executions = u64::from(output.exists());
    LateReply { executions }
}

// Receipt attribution for this v2 notification stays OPEN (Task 2A). This
// checks only the actual decoded event for the same session and turn slice.
async fn wait_late_permission_idle(
    gateway: &mut AcpTestRig,
    session: &str,
    start: usize,
    reason: &str,
) {
    timeout(Duration::from_secs(10), async {
        loop {
            if gateway.trace().frames[start..].iter().any(|frame| {
                frame["method"] == "session/update"
                    && frame["params"]["sessionId"] == session
                    && frame["params"]["update"]["sessionUpdate"] == "state_update"
                    && frame["params"]["update"]["state"] == "idle"
                    && frame["params"]["update"]["stopReason"] == reason
            }) {
                break;
            }
            gateway.collect().await;
            assert!(!gateway.trace().closed, "EOF before v2 idle");
        }
    })
    .await
    .expect("same-session v2 idle event");
}

async fn hard_deny_beats_bypass() -> HardDenied {
    let scripts = Scripts::new(vec![vec![read_env(), done("env-done")]]);
    let (mut gateway, _) =
        start_with(ProtocolFlavor::V1, scripts, PermissionMode::Bypass, false).await;
    let session = gateway.open_session().await;
    std::fs::write(gateway.cwd().join(".env"), format!("TOKEN={SECRET}")).unwrap();
    let before = permission_frames(&gateway).len();
    gateway
        .begin_call_id("env", "session/prompt", prompt(&session, "env"))
        .await;
    let done = settle(&mut gateway, "env").await;
    assert_eq!(done["result"]["stopReason"], "end_turn", "{done}");
    let body = trace_of(&gateway);
    assert!(
        body.contains("permission denied"),
        "hard deny must survive bypass: {body}"
    );
    assert!(
        !body.contains(SECRET),
        "hard deny must not return the secret: {body}"
    );
    HardDenied {
        client_requests: permission_frames(&gateway).len() - before,
    }
}

async fn parent_and_child_wire_ids() -> (String, String) {
    let scripts = Scripts::new(vec![
        vec![
            spawn_child("run the shared call"),
            bash("shared-call", "touch parent.ran"),
        ],
        vec![bash("shared-call", "touch child.ran"), done("child-done")],
    ]);
    let (mut gateway, _) =
        start_with(ProtocolFlavor::V1, scripts, PermissionMode::Default, true).await;
    let session = gateway.open_session().await;
    gateway
        .begin_call_id("family", "session/prompt", prompt(&session, "family"))
        .await;
    let parent = timeout(Duration::from_secs(8), async {
        loop {
            if let Some(frame) = permission_frames(&gateway)
                .into_iter()
                .find(|frame| frame_text(frame).contains("touch parent.ran"))
            {
                return frame;
            }
            gateway.collect().await;
        }
    })
    .await
    .expect("parent permission was not sent");
    let child = timeout(Duration::from_secs(8), async {
        loop {
            if let Some(frame) = permission_frames(&gateway)
                .into_iter()
                .find(|frame| frame_text(frame).contains("touch child.ran"))
            {
                return frame;
            }
            gateway.collect().await;
        }
    })
    .await
    .expect("child permission was not sent");
    let parent_wire_id = wire_id(&parent);
    let child_wire_id = wire_id(&child);
    assert_ne!(parent_wire_id, "shared-call", "{parent}");
    assert_ne!(child_wire_id, "shared-call", "{child}");
    assert!(
        frame_text(&child).contains("subagent") || frame_text(&child).contains("source"),
        "child attribution must keep its source: {child}"
    );
    gateway
        .reply(
            child["id"].as_str().unwrap(),
            json!({"outcome": {"outcome": "selected", "optionId": "allow-once"}}),
        )
        .await;
    let child_file = gateway.cwd().join("child.ran");
    let _ = timeout(Duration::from_secs(3), async {
        loop {
            if child_file.exists() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    gateway
        .reply(
            parent["id"].as_str().unwrap(),
            json!({"outcome": {"outcome": "selected", "optionId": "reject-once"}}),
        )
        .await;
    let _ = settle(&mut gateway, "family").await;
    let listing = std::fs::read_dir(gateway.cwd())
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(",")
        })
        .unwrap_or_else(|error| error.to_string());
    assert!(
        gateway.cwd().join("child.ran").exists(),
        "child allow must execute on the child turn, not a guessed parent turn; cwd={listing}"
    );
    gateway.close_session(&session).await;
    (parent_wire_id, child_wire_id)
}

async fn v2_title_is_not_the_subject() {
    let scripts = Scripts::new(vec![vec![two_bash()]]);
    let (mut gateway, _) = start(ProtocolFlavor::V2, scripts).await;
    let session = gateway.open_session().await;
    let accepted = gateway.call("session/prompt", prompt(&session, "v2")).await;
    assert!(accepted["result"]["messageId"].is_string(), "{accepted}");
    let first = wait_permission(&mut gateway, 0).await;
    let title = first["params"]["title"].as_str().unwrap_or("");
    let description = first["params"]["description"].as_str().unwrap_or("");
    let subject = first["params"]["subject"]["toolCall"]["title"]
        .as_str()
        .or_else(|| first["params"]["subject"]["command"].as_str())
        .unwrap_or("");
    assert!(
        !title.is_empty(),
        "v2 permission title is required: {first}"
    );
    assert!(
        !description.is_empty(),
        "v2 permission description is separate from the subject: {first}"
    );
    assert_ne!(
        title, subject,
        "title must not replace the subject: {first}"
    );
    assert_ne!(
        description, subject,
        "description must not replace the subject: {first}"
    );
    assert!(
        serde_json::to_string(&gateway.trace().frames)
            .unwrap_or_default()
            .contains("requires_action"),
        "the first pending permission holds requires_action"
    );
    gateway
        .reply(
            first["id"].as_str().unwrap(),
            json!({"outcome": {"outcome": "selected", "optionId": "allow-once"}}),
        )
        .await;
    let second = wait_permission(&mut gateway, 1).await;
    let held = gateway.trace().frames.iter().rev().find(|frame| {
        frame["method"] == "session/update"
            && frame["params"]["update"]["sessionUpdate"] == "state_update"
    });
    assert!(
        held.is_some_and(|frame| frame["params"]["update"]["state"] == "requires_action"),
        "a second pending permission keeps requires_action: {}",
        trace_of(&gateway)
    );
    gateway
        .reply(
            second["id"].as_str().unwrap(),
            json!({"outcome": {"outcome": "selected", "optionId": "reject-once"}}),
        )
        .await;
    timeout(Duration::from_secs(8), async {
        loop {
            if gateway.trace().frames.iter().any(|frame| {
                frame["method"] == "session/update" && frame["params"]["update"]["state"] == "idle"
            }) {
                return;
            }
            gateway.collect().await;
        }
    })
    .await
    .expect("v2 turn did not go idle");
    gateway.close_session(&session).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_permission_contains_edit_preview() {
    permission_contains_edit_preview(ProtocolFlavor::V1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_permission_contains_edit_preview() {
    permission_contains_edit_preview(ProtocolFlavor::V2).await;
}

async fn permission_contains_edit_preview(version: ProtocolFlavor) {
    let read = ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(
            "",
            vec![ToolCall {
                id: "read-preview".into(),
                name: "read_file".into(),
                arguments: json!({"file_path": "preview.txt"}).to_string(),
            }],
        ),
    }]);
    let edit = ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant("", vec![ToolCall {
            id: "edit-preview".into(), name: "edit_file".into(),
            arguments: json!({"file_path": "preview.txt", "old_string": "before approval", "new_string": "after approval"}).to_string(),
        }]),
    }]);
    let (mut gateway, _) = start(
        version,
        Scripts::new(vec![vec![read, edit, done("edited")]]),
    )
    .await;
    let session = gateway.open_session().await;
    let path = gateway
        .gateway()
        .lifecycle()
        .session(&session)
        .unwrap()
        .handle()
        .cwd()
        .join("preview.txt");
    std::fs::write(&path, "before approval\n").unwrap();
    if version == ProtocolFlavor::V1 {
        gateway
            .begin_call_id("edit", "session/prompt", prompt(&session, "edit"))
            .await;
    } else {
        let accepted = gateway
            .call("session/prompt", prompt(&session, "edit"))
            .await;
        assert!(accepted["result"]["messageId"].is_string(), "{accepted}");
    }
    let asked = wait_permission(&mut gateway, 0).await;
    let subject = if version == ProtocolFlavor::V1 {
        &asked["params"]["toolCall"]
    } else {
        &asked["params"]["subject"]["toolCall"]
    };
    let content = subject["content"]
        .as_array()
        .expect("permission must include actual edit content");
    let patch = content
        .iter()
        .filter_map(|block| block.pointer("/content/text")?.as_str())
        .find(|text| text.starts_with("@@"))
        .expect("observed hunk");
    assert_eq!(patch, "@@ -1,1 +1,1 @@\n-before approval\n+after approval");
    if version == ProtocolFlavor::V2 {
        let changes = &content
            .iter()
            .find(|block| block["type"] == "diff")
            .unwrap()["changes"];
        assert_eq!(changes[0]["operation"], "modify");
        assert_eq!(changes[0]["path"], path.to_str().unwrap());
    } else {
        assert!(content.iter().all(|block| block["type"] != "diff"));
    }
    assert_eq!(subject["locations"][0]["path"], path.to_str().unwrap());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "before approval\n");
    gateway
        .reply(
            asked["id"].as_str().unwrap(),
            json!({"outcome": {"outcome": "selected", "optionId": "reject-once"}}),
        )
        .await;
    if version == ProtocolFlavor::V1 {
        let result = settle(&mut gateway, "edit").await;
        assert_eq!(result["result"]["stopReason"], "end_turn", "{result}");
    }
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "before approval\n");
    gateway.close_session(&session).await;
}
