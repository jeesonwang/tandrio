//! Form, URL, and follow-up elicitation through the real ACP agent.
//! The sampler is scripted and never dials the network.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use acp::{
    ProtocolFlavor, ServerLimits, SessionFactory, SessionStorageLayout, ShellSessionFactory,
};
use protocol::{ConversationResponse, StopReason, ToolCall};
use sampler::{scripted_handle, EndpointUpdate, SamplingEvent, ScriptedResponse};
use serde_json::{json, Value};
use shell::RouteSnapshot;
use tokio::time::timeout;

use crate::common;

use common::runtime::AcpTestRig;

const TOKEN_SENTINEL: &str = "sekret-token-value";
const LATE_SENTINEL: &str = "LATE-ANSWER-SENTINEL";

struct Scripts {
    queue: Arc<Mutex<VecDeque<Vec<ScriptedResponse>>>>,
    probes: Arc<Mutex<Vec<Arc<std::sync::atomic::AtomicU32>>>>,
}

impl Scripts {
    fn new(sessions: Vec<Vec<ScriptedResponse>>) -> Self {
        Self {
            queue: Arc::new(Mutex::new(VecDeque::from(sessions))),
            probes: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn factory(&self, root: &Path) -> Arc<dyn SessionFactory> {
        let queue = Arc::clone(&self.queue);
        let probes = Arc::clone(&self.probes);
        Arc::new(
            ShellSessionFactory::new(SessionStorageLayout {
                root: root.to_path_buf(),
            })
            .with_sampler_factory(move || {
                let scripts = queue
                    .lock()
                    .expect("scripts")
                    .pop_front()
                    .unwrap_or_default();
                let (handle, probe) = scripted_handle(scripts);
                probes
                    .lock()
                    .expect("probes")
                    .push(Arc::clone(&probe.submits));
                handle
            })
            .with_route(local_route()),
        )
    }

    fn submits(&self) -> u32 {
        self.probes
            .lock()
            .expect("probes")
            .iter()
            .map(|probe| probe.load(Ordering::SeqCst))
            .sum()
    }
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

fn tool(id: &str, name: &str, arguments: Value) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(
            "",
            vec![ToolCall {
                id: id.into(),
                name: name.into(),
                arguments: arguments.to_string(),
            }],
        ),
    }])
}

fn ask_and_bash(arguments: Value) -> ScriptedResponse {
    let touch = serde_json::json!({ "command": "touch side-effect.txt" }).to_string();
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(
            "",
            vec![
                ToolCall {
                    id: "ask-1".into(),
                    name: "ask_user".into(),
                    arguments: arguments.to_string(),
                },
                ToolCall {
                    id: "bash-1".into(),
                    name: "bash".into(),
                    arguments: touch,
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

fn ask_questions_args() -> Value {
    json!({
        "questions": [
            {
                "header": "Color",
                "question": "Choose a color",
                "options": [
                    {"label": "红", "description": "Red color"},
                    {"label": "蓝", "description": "Blue color"}
                ],
                "multiSelect": false
            },
            {
                "header": "Tags",
                "question": "Choose tags",
                "options": [
                    {"label": "x", "description": "Tag X"},
                    {"label": "y", "description": "Tag Y"}
                ],
                "multiSelect": true
            }
        ]
    })
}

fn secret_question_args(text: &str) -> Value {
    json!({
        "questions": [{
            "header": "API key",
            "question": text,
            "options": [
                {"label": "Enter", "description": "Provide credential"},
                {"label": "Skip", "description": "Cancel"}
            ]
        }]
    })
}

async fn start(caps: Value, scripts: Scripts) -> (AcpTestRig, PathBuf, Scripts) {
    let home = tempfile::tempdir().expect("temp home");
    let root = home.path().to_path_buf();
    let mut gateway = AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        ServerLimits::default(),
        scripts.factory(&root),
        home,
    )
    .await;
    gateway.set_client_capabilities(caps);
    let init = gateway.initialize().await;
    assert!(init.get("result").is_some(), "{init}");
    (gateway, root, scripts)
}

fn elicitation_frames(gateway: &AcpTestRig) -> Vec<Value> {
    gateway
        .trace()
        .frames
        .iter()
        .filter(|frame| frame["method"] == "elicitation/create")
        .cloned()
        .collect()
}

fn agent_text(gateway: &AcpTestRig) -> String {
    gateway
        .trace()
        .frames
        .iter()
        .filter(|frame| frame["params"]["update"]["sessionUpdate"] == "agent_message_chunk")
        .filter_map(|frame| frame["params"]["update"]["content"]["text"].as_str())
        .collect()
}

async fn wait_elicitation(gateway: &mut AcpTestRig, seen: usize) -> Value {
    let found = timeout(Duration::from_secs(8), async {
        loop {
            let frames = elicitation_frames(gateway);
            if frames.len() > seen {
                return frames[seen].clone();
            }
            gateway.collect().await;
        }
    })
    .await;
    found.unwrap_or_else(|_| {
        panic!(
            "elicitation was not sent: {}",
            serde_json::to_string(&gateway.trace().frames).unwrap_or_default()
        )
    })
}

async fn leases_settled(gateway: &AcpTestRig) -> usize {
    let _ = timeout(Duration::from_secs(2), async {
        loop {
            if gateway.gateway().pending_prompt_leases() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    gateway.gateway().pending_prompt_leases()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn form_url_and_followup_lifecycle() {
    let empty_caps = empty_capability_followup().await;
    assert_eq!(empty_caps.elicitation_requests, 0);
    assert_eq!(empty_caps.pending_prompt_leases, 0);
    assert!(!empty_caps.side_effect);
    assert!(
        empty_caps.next_text.contains("continued"),
        "{}",
        empty_caps.next_text
    );

    let secret_form = secret_form_without_url().await;
    assert_eq!(secret_form.error_code, -32602);
    assert_eq!(secret_form.elicitation_requests, 0);

    let form = form_validation().await;
    assert!(form.accepted_valid, "{}", form.trace);
    assert!(form.rejected_invalid, "{}", form.trace);

    let url = url_consent_and_foreign_completion().await;
    assert!(url.consent_without_complete, "{}", url.trace);
    assert!(!url.token_leaked, "{}", url.trace);
    assert!(!url.foreign_completion.accepted);

    let late = late_reply_is_not_an_answer().await;
    assert_eq!(late.stop_reason, "cancelled");
    assert!(!late.trace.contains(LATE_SENTINEL), "{}", late.trace);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn configured_secure_entry_is_used_only_for_consent_and_original_completion() {
    let result = url_consent_and_foreign_completion().await;
    assert!(result.consent_without_complete, "{}", result.trace);
    assert!(!result.token_leaked, "{}", result.trace);
    assert!(!result.foreign_completion.accepted);
}

struct EmptyCaps {
    elicitation_requests: usize,
    pending_prompt_leases: usize,
    side_effect: bool,
    next_text: String,
}

async fn empty_capability_followup() -> EmptyCaps {
    let scripts = Scripts::new(vec![vec![
        ask_and_bash(ask_questions_args()),
        done("continued"),
    ]]);
    let (mut gateway, _, scripts) = start(json!({"elicitation": {}}), scripts).await;
    let session = gateway.open_session().await;
    let first = gateway
        .call(
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "text", "text": "ask"}]}),
        )
        .await;
    assert_eq!(first["result"]["stopReason"], "end_turn", "{first}");
    assert_eq!(scripts.submits(), 1, "fallback must not keep sampling");
    let leases = leases_settled(&gateway).await;
    let side_effect = gateway.cwd().join("side-effect.txt").exists();
    let requests = elicitation_frames(&gateway).len();
    let second = gateway
        .call(
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "text", "text": "next"}]}),
        )
        .await;
    assert_eq!(second["result"]["stopReason"], "end_turn", "{second}");
    gateway.collect().await;
    EmptyCaps {
        elicitation_requests: requests,
        pending_prompt_leases: leases,
        side_effect,
        next_text: agent_text(&gateway),
    }
}

struct SecretForm {
    error_code: i64,
    elicitation_requests: usize,
}

async fn secret_form_without_url() -> SecretForm {
    let scripts = Scripts::new(vec![vec![
        tool(
            "ask-secret",
            "ask_user",
            secret_question_args("Please enter your API key to store it."),
        ),
        done("should-not-run"),
    ]]);
    let (mut gateway, _, _) = start(json!({"elicitation": {"form": {}}}), scripts).await;
    let session = gateway.open_session().await;
    let response = gateway
        .call(
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "text", "text": "secret"}]}),
        )
        .await;
    gateway.collect().await;
    SecretForm {
        error_code: response["error"]["code"].as_i64().unwrap_or(0),
        elicitation_requests: elicitation_frames(&gateway).len(),
    }
}

struct FormCheck {
    accepted_valid: bool,
    rejected_invalid: bool,
    trace: String,
}

async fn form_validation() -> FormCheck {
    let scripts = Scripts::new(vec![
        vec![
            tool("ask-valid", "ask_user", ask_questions_args()),
            done("form-ok"),
        ],
        vec![
            tool("ask-bad", "ask_user", ask_questions_args()),
            done("invalid-handled"),
        ],
    ]);
    let (mut gateway, _, _) = start(json!({"elicitation": {"form": {}}}), scripts).await;
    let valid_session = gateway.open_session().await;
    gateway
        .begin_call_id(
            "valid",
            "session/prompt",
            json!({"sessionId": valid_session, "prompt": [{"type": "text", "text": "form"}]}),
        )
        .await;
    let asked = wait_elicitation(&mut gateway, 0).await;
    assert_eq!(asked["params"]["mode"], "form");
    assert_eq!(
        asked["params"]["requestedSchema"]["properties"]["q1"]["oneOf"][0]["const"],
        "红"
    );
    gateway
        .reply(
            asked["id"].as_str().unwrap(),
            json!({"action": "accept", "content": {"q1": "红", "q2": ["x", "y"]}}),
        )
        .await;
    let valid_done = gateway.wait_id("valid").await;
    gateway.collect().await;
    let accepted_valid = valid_done["result"]["stopReason"] == "end_turn"
        && agent_text(&gateway).contains("form-ok");

    let invalid_session = gateway.open_session().await;
    gateway
        .begin_call_id(
            "invalid",
            "session/prompt",
            json!({"sessionId": invalid_session, "prompt": [{"type": "text", "text": "bad"}]}),
        )
        .await;
    let bad = wait_elicitation(&mut gateway, 1).await;
    gateway
        .reply(
            bad["id"].as_str().unwrap(),
            json!({"action": "accept", "content": {"q1": "绿", "q2": []}}),
        )
        .await;
    let invalid_done = gateway.wait_id("invalid").await;
    gateway.collect().await;
    let text = serde_json::to_string(&gateway.trace().frames).unwrap_or_default();
    let rejected_invalid = invalid_done["result"]["stopReason"] == "end_turn"
        && text.contains("invalid-handled")
        && text.contains("invalid interaction answer");
    FormCheck {
        accepted_valid,
        rejected_invalid,
        trace: text,
    }
}

struct UrlCheck {
    consent_without_complete: bool,
    token_leaked: bool,
    foreign_completion: ForeignCompletion,
    trace: String,
}

struct ForeignCompletion {
    accepted: bool,
}

async fn url_consent_and_foreign_completion() -> UrlCheck {
    let scripts = Scripts::new(vec![vec![
        tool(
            "ask-url",
            "ask_user",
            secret_question_args("Please enter your API key to sign in."),
        ),
        done("url-consent"),
    ]]);
    let (mut gateway, _, _) = start(json!({"elicitation": {"url": {}}}), scripts).await;
    gateway.gateway().set_secure_entry_url(Some(
        acp::SecureEntryUrl::parse("https://auth.example.test/sign-in").unwrap(),
    ));
    let session = gateway.open_session().await;
    gateway
        .begin_call_id(
            "url",
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "text", "text": "url"}]}),
        )
        .await;
    let asked = wait_elicitation(&mut gateway, 0).await;
    let elicitation_id = asked["params"]["elicitationId"]
        .as_str()
        .unwrap_or("")
        .to_string();
    assert_eq!(asked["params"]["mode"], "url");
    assert_eq!(asked["params"]["url"], "https://auth.example.test/sign-in");
    assert!(!elicitation_id.is_empty());
    gateway
        .reply(
            asked["id"].as_str().unwrap(),
            json!({"action": "accept", "content": {"token": TOKEN_SENTINEL}}),
        )
        .await;
    let done = gateway.wait_id("url").await;
    gateway.collect().await;
    let before_complete = serde_json::to_string(&gateway.trace().frames).unwrap_or_default();
    let consent_without_complete = done["result"]["stopReason"] == "end_turn"
        && !before_complete.contains("elicitation/complete")
        && agent_text(&gateway).contains("url-consent");
    let foreign = AcpTestRig::start(ProtocolFlavor::V1).await;
    let foreign_accepted = foreign.gateway().complete_elicitation(&elicitation_id);
    let original_accepted = gateway.gateway().complete_elicitation(&elicitation_id);
    gateway.collect().await;
    let trace = serde_json::to_string(&gateway.trace().frames).unwrap_or_default();
    let completed = gateway.trace().frames.iter().any(|frame| {
        frame["method"] == "elicitation/complete"
            && frame["params"]["elicitationId"] == elicitation_id
    });
    assert!(
        original_accepted && completed,
        "original completion was not delivered: {trace}"
    );
    UrlCheck {
        consent_without_complete,
        token_leaked: trace.contains(TOKEN_SENTINEL),
        foreign_completion: ForeignCompletion {
            accepted: foreign_accepted,
        },
        trace,
    }
}

struct LateReply {
    stop_reason: String,
    trace: String,
}

async fn late_reply_is_not_an_answer() -> LateReply {
    let scripts = Scripts::new(vec![vec![tool(
        "ask-late",
        "ask_user",
        ask_questions_args(),
    )]]);
    let (mut gateway, _, _) = start(json!({"elicitation": {"form": {}}}), scripts).await;
    let session = gateway.open_session().await;
    gateway
        .begin_call_id(
            "late",
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "text", "text": "late"}]}),
        )
        .await;
    let asked = wait_elicitation(&mut gateway, 0).await;
    gateway
        .notify("session/cancel", json!({"sessionId": session}))
        .await;
    let cancelled = gateway.wait_id("late").await;
    gateway.reply(asked["id"].as_str().unwrap(), json!({"action": "accept", "content": {"q1": "__other__", "q1_other": LATE_SENTINEL, "q2": ["x"]}})).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    gateway.collect().await;
    LateReply {
        stop_reason: cancelled["result"]["stopReason"]
            .as_str()
            .unwrap_or("")
            .to_string(),
        trace: serde_json::to_string(&gateway.trace().frames).unwrap_or_default(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn incomplete_form_re_elicits_only_missing_questions_and_preserves_partial_answers() {
    let scripts = Scripts::new(vec![vec![
        tool("ask-partial", "ask_user", ask_questions_args()),
        done("partial-merged-ok"),
    ]]);
    let (mut gateway, _, _) = start(json!({"elicitation": {"form": {}}}), scripts).await;
    let session = gateway.open_session().await;
    gateway
        .begin_call_id(
            "partial",
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "text", "text": "partial"}]}),
        )
        .await;
    let first = wait_elicitation(&mut gateway, 0).await;
    assert_eq!(
        first["params"]["requestedSchema"]["properties"]["q1"]["title"],
        "Color"
    );
    assert_eq!(
        first["params"]["requestedSchema"]["properties"]["q2"]["title"],
        "Tags"
    );
    // Answer Q1 completely, leave Q2 multiSelect empty.
    gateway
        .reply(
            first["id"].as_str().unwrap(),
            json!({"action": "accept", "content": {"q1": "红", "q2": []}}),
        )
        .await;

    // Second elicitation asks ONLY for the missing question (Tags).
    let second = wait_elicitation(&mut gateway, 1).await;
    assert_eq!(
        second["params"]["requestedSchema"]["properties"]["q1"]["title"],
        "Tags"
    );
    assert!(
        second["params"]["requestedSchema"]["properties"]
            .get("q2")
            .is_none(),
        "already answered question must not be asked again: {second}"
    );
    gateway
        .reply(
            second["id"].as_str().unwrap(),
            json!({"action": "accept", "content": {"q1": ["x"]}}),
        )
        .await;

    let done_resp = gateway.wait_id("partial").await;
    gateway.collect().await;
    assert_eq!(done_resp["result"]["stopReason"], "end_turn");
    assert!(agent_text(&gateway).contains("partial-merged-ok"));
    let trace = serde_json::to_string(&gateway.trace().frames).unwrap_or_default();
    assert!(trace.contains("红"), "{trace}");
    assert!(trace.contains('x'), "{trace}");
}
