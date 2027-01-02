use crate::temp_session::TempSession;
use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::{oneshot, Notify};
use tokio::time::timeout;

use chat::{ChatStateHandle, CONTINUATION_PREFIX};
use protocol::{
    ApiBackend, AssistantItem, AssistantPhase, AuthScheme, ConversationItem, ConversationRequest,
    ConversationResponse, InvocationOutcome, ProviderScope, ReasoningItem, StopReason,
    ThinkingLevel, TokenUsage, ToolCall, ToolChoice, UsageCompleteness, MAX_PROVIDER_ITEM_BYTES,
};
use sampler::{
    scripted_handle, scripted_handle_with_limits, EndpointUpdate, SamplingError, SamplingEvent,
    ScriptedProbe, ScriptedResponse,
};
use shell::{
    merge_pending_transition, AgentHost, ContextSnapshotReadHold, FollowUpRoute, InjectTestPause,
    PendingTurnTransition, QueuedKind, QueuedPromptView, RestoredQueueItem, RewindReport,
    RouteSnapshot, SessionCommand, SessionEvent, SessionEventReceiver, SessionHandle,
    SessionWiring, SteerResolveReason, TurnKey, TurnOutcome, TurnPreparation, INTERJECTION_NOTE,
};
use tools::{
    AtomicPermission, PermissionDecision, PermissionGrant, PermissionHandle, ToolDisplayData,
};

fn test_wiring() -> SessionWiring {
    SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        "gpt-5",
    ))
}

struct ScriptedPermission {
    bypass: AtomicBool,
    accept_edits: AtomicBool,
    grants: Mutex<Vec<PermissionGrant>>,
    decisions: Mutex<VecDeque<PermissionDecision>>,
    seen: Mutex<Vec<(String, String)>>,
}

impl ScriptedPermission {
    fn new(decisions: impl IntoIterator<Item = PermissionDecision>) -> Self {
        Self {
            bypass: AtomicBool::new(false),
            accept_edits: AtomicBool::new(false),
            grants: Mutex::new(Vec::new()),
            decisions: Mutex::new(decisions.into_iter().collect()),
            seen: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl PermissionHandle for ScriptedPermission {
    async fn request(
        &self,
        name: &str,
        summary: &str,
        _grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        self.seen
            .lock()
            .expect("scripted permission seen")
            .push((name.to_string(), summary.to_string()));
        self.decisions
            .lock()
            .expect("scripted permission decisions")
            .pop_front()
            .unwrap_or(PermissionDecision::Deny)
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
        self.grants.lock().expect("scripted grants").push(grant);
    }

    fn is_granted(&self, grant: &PermissionGrant) -> bool {
        self.grants
            .lock()
            .expect("scripted grants")
            .iter()
            .any(|stored| stored == grant)
    }
}

struct RecordingPermission {
    inner: AtomicPermission,
    seen: Mutex<Vec<String>>,
}

impl RecordingPermission {
    fn deny_by_default() -> Self {
        Self {
            inner: AtomicPermission::deny_by_default(),
            seen: Mutex::new(Vec::new()),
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
        self.seen.lock().unwrap().push(name.to_string());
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
    fn grant(&self, g: PermissionGrant) {
        self.inner.grant(g);
    }
    fn is_granted(&self, g: &PermissionGrant) -> bool {
        self.inner.is_granted(g)
    }
}

fn completed_text(text: &str) -> ScriptedResponse {
    ScriptedResponse::Events(vec![completed_event(text)])
}

fn completed_text_with_usage(text: &str, total: u64) -> ScriptedResponse {
    let mut response = ConversationResponse::assistant(text, vec![]);
    response.usage = Some(protocol::TokenUsage {
        total_tokens: Some(total),
        completeness: protocol::UsageCompleteness::Complete,
        ..Default::default()
    });
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response,
    }])
}

fn compacted_summary(marker: &str) -> String {
    format!(
        "<summary>\n{marker}\n{}\n</summary>",
        sampler::scripted::summary_body(500)
    )
}

fn completed_compact_summary(marker: &str) -> ScriptedResponse {
    completed_text(&compacted_summary(marker))
}

fn bulky_compact_summary(marker: &str) -> ScriptedResponse {
    completed_text(&format!(
        "<summary>\n{marker}\n{}\n</summary>",
        sampler::scripted::summary_body(8_000)
    ))
}

#[tokio::test]
async fn empty_chat_completions_is_turn_empty() {
    let (h, _, chat) = spawn_session_with_chat(vec![ScriptedResponse::Events(vec![
        SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::with_items(vec![]),
        },
    ])])
    .await;
    let outcome = prompt_and_wait(&h, "p-empty", "hi").await;
    assert_eq!(outcome, TurnOutcome::Empty);
    let items = chat.items().await.unwrap();
    assert!(!items
        .iter()
        .any(|item| matches!(item, ConversationItem::Assistant(_))));
}

fn completed_event(text: &str) -> SamplingEvent {
    SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(text, vec![]),
    }
}

fn completed_with_calls(content: &str, tool_calls: Vec<ToolCall>) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(content, tool_calls),
    }])
}

fn completed_with_stop_usage(
    content: &str,
    calls: Vec<ToolCall>,
    stop: Option<StopReason>,
    input: Option<u64>,
    output: Option<u64>,
    cached: Option<u64>,
    total: Option<u64>,
) -> ScriptedResponse {
    let mut response = if content.is_empty() && calls.is_empty() {
        ConversationResponse::with_items(Vec::new())
    } else {
        ConversationResponse::assistant(content, calls)
    };
    response.stop_reason = stop;
    response.usage = Some(TokenUsage {
        input_tokens: input,
        output_tokens: output,
        total_tokens: total,
        cached_input_tokens: cached,
        cache_creation_input_tokens: None,
        reasoning_tokens: None,
        input_tokens_synthesized: false,
        completeness: UsageCompleteness::Complete,
    });
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response,
    }])
}

/// Builtin tool schemas are a few thousand tokens. Stay above that estimate and
/// its 85% auto-compact line so only the scripted usage can trigger compaction.
const USAGE_WINDOW: u64 = 16_000;

fn context_overflow_error() -> SamplingError {
    SamplingError::Api {
        status: 400,
        message: "prompt is too long for this model".into(),
        error_code: Some("context_length_exceeded".into()),
        should_retry: Some(false),
    }
}

fn tool_call(id: &str, name: &str, arguments: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: arguments.into(),
    }
}

async fn spawn_session_with(
    scripts: Vec<ScriptedResponse>,
    permission: Arc<dyn PermissionHandle>,
) -> (TempSession, ScriptedProbe, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    std::fs::write(cwd.join("README"), "readme body\n").unwrap();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, probe) = scripted_handle(scripts);
    let handle =
        AgentHost::new_session_with_handles(cwd.clone(), sampler, chat, permission, test_wiring());
    (TempSession::new(handle, dir), probe, cwd)
}

async fn spawn_session(scripts: Vec<ScriptedResponse>) -> (TempSession, ScriptedProbe, PathBuf) {
    spawn_session_with(scripts, Arc::new(AtomicPermission::deny_by_default())).await
}

async fn prompt_and_wait(h: &SessionHandle, prompt_id: &str, text: &str) -> TurnOutcome {
    let (tx, rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: prompt_id.into(),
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

fn gated_until_cancel(started: Arc<Notify>) -> ScriptedResponse {
    ScriptedResponse::Gated {
        started,
        release: Arc::new(Notify::new()),
        events: vec![completed_event("unused")],
    }
}

async fn wait_queue_state(
    ev: &mut SessionEventReceiver,
    pred: impl Fn(&Option<String>, &[QueuedPromptView]) -> bool,
) -> (Option<String>, Vec<QueuedPromptView>) {
    loop {
        let event = timeout(Duration::from_secs(2), ev.recv())
            .await
            .expect("queue state timed out")
            .expect("event channel closed");
        if let SessionEvent::PromptQueueState {
            running_prompt_id,
            queued,
            ..
        } = event
        {
            if pred(&running_prompt_id, &queued) {
                return (running_prompt_id, queued);
            }
        }
    }
}

async fn recv_until_ended(ev: &mut SessionEventReceiver) -> Vec<SessionEvent> {
    let mut out = Vec::new();
    while let Ok(Some(event)) = timeout(Duration::from_secs(2), ev.recv()).await {
        let ended = matches!(event, SessionEvent::TurnEnded { .. });
        out.push(event);
        if ended {
            break;
        }
    }
    out
}

fn compaction_completed_count(events: &[SessionEvent]) -> usize {
    events
        .iter()
        .filter(|event| matches!(event, SessionEvent::CompactionCompleted { .. }))
        .count()
}

fn overflow_response() -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Error {
        request_id: String::new(),
        error: context_overflow_error(),
    }])
}

fn overflow_ladder(count: usize) -> Vec<ScriptedResponse> {
    (0..count).map(|_| overflow_response()).collect()
}

fn compact_requests(probe: &ScriptedProbe) -> Vec<protocol::RequestPayload> {
    probe
        .captured_requests()
        .into_iter()
        .filter(|request| request.tool_choice == ToolChoice::None)
        .collect()
}

fn summarizer_submit_count(probe: &ScriptedProbe) -> usize {
    compact_requests(probe).len()
}

fn assert_verbatim_compact_request(request: &ConversationRequest) {
    assert_eq!(request.tool_choice, ToolChoice::None);
    assert!(
        !request.tools.is_empty(),
        "Verbatim compact must send session tool defs, not tools: []"
    );
    match request.items.first() {
        Some(ConversationItem::System(system)) => {
            assert!(
                !system.content.contains("1. Primary Request and Intent"),
                "5-section summarizer text must not be the System item: {}",
                system.content
            );
        }
        other => panic!("compact request must start with session System, got {other:?}"),
    }
    match request.items.last() {
        Some(ConversationItem::User(user)) => {
            assert!(
                user.content.contains("1. Primary Request and Intent")
                    && user.content.contains("5. Current Work and Next Step"),
                "trailing user must be the 5-section summarizer prompt"
            );
        }
        other => panic!("compact request must end with summarizer User, got {other:?}"),
    }
    assert!(
        request
            .items
            .iter()
            .any(|item| matches!(item, ConversationItem::ToolResult(_)))
            || request
                .items
                .iter()
                .any(|item| matches!(item, ConversationItem::Assistant(_))),
        "Verbatim compact request must stay a structured conversation: {:?}",
        request.items
    );
}

fn assert_degraded_compact_request(request: &ConversationRequest) {
    assert_eq!(request.tool_choice, ToolChoice::None);
    assert!(
        request.tools.is_empty(),
        "Fitted/Lossy compact must drop tool schemas (tools = [])"
    );
    match request.items.first() {
        Some(ConversationItem::System(system)) => {
            assert!(
                system.content.contains("summarizing conversations"),
                "Fitted/Lossy compact must use COMPACT_SYSTEM_PROMPT: {}",
                system.content
            );
        }
        other => panic!("compact request must start with System, got {other:?}"),
    }
    match request.items.last() {
        Some(ConversationItem::User(user)) => {
            assert!(
                user.content.contains("1. Primary Request and Intent")
                    && user.content.contains("5. Current Work and Next Step"),
                "trailing user must be the 5-section summarizer prompt"
            );
        }
        other => panic!("compact request must end with summarizer User, got {other:?}"),
    }
    assert!(
        !request
            .items
            .iter()
            .any(|item| matches!(item, ConversationItem::ToolResult(_))),
        "Fitted/Lossy compact request must project ToolResult to plain text: {:?}",
        request.items
    );
}

async fn rewind_and_wait(handle: &SessionHandle, target: Option<u64>) -> RewindReport {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Rewind {
        target,
        respond_to: tx,
    });
    timeout(Duration::from_secs(5), rx)
        .await
        .expect("rewind oneshot timed out")
        .unwrap()
}

async fn compact_and_wait(handle: &SessionHandle) -> Result<bool, String> {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Compact {
        focus: None,
        respond_to: tx,
    });
    timeout(Duration::from_secs(5), rx)
        .await
        .expect("compact oneshot timed out")
        .unwrap()
}

#[tokio::test]
async fn plain_text_returns_full_final_text() {
    let (h, _, _) = spawn_session(vec![ScriptedResponse::Events(vec![
        SamplingEvent::TextDelta {
            request_id: String::new(),
            text: "Hel".into(),
        },
        SamplingEvent::TextDelta {
            request_id: String::new(),
            text: "lo".into(),
        },
        SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant("Hello", vec![]),
        },
    ])])
    .await;
    let mut ev = h.subscribe().unwrap();
    let outcome = prompt_and_wait(&h, "p1", "say hello").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "Hello".into()
        }
    );
    let events = recv_until_ended(&mut ev).await;
    let deltas: Vec<&str> = events
        .iter()
        .filter_map(|event| match event {
            SessionEvent::TextDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(deltas, ["Hel", "lo"]);
    assert!(events.iter().any(|event| matches!(
        event,
        SessionEvent::TurnEnded {
            prompt_id,
            outcome: TurnOutcome::Completed { final_text },
            ..
        } if prompt_id == "p1" && final_text == "Hello"
    )));
}

#[tokio::test]
async fn sampling_phases_are_forwarded_for_the_tui_status() {
    let (h, _, _) = spawn_session(vec![ScriptedResponse::Events(vec![
        SamplingEvent::StreamStarted {
            request_id: String::new(),
        },
        SamplingEvent::ReasoningDelta {
            request_id: String::new(),
            text: "thinking".into(),
        },
        SamplingEvent::TextDelta {
            request_id: String::new(),
            text: "answer".into(),
        },
        SamplingEvent::ToolCallDelta {
            request_id: String::new(),
            tool_index: 0,
            id: Some("call-1".into()),
            name: Some("edit_file".into()),
            arguments_delta: Some("{}".into()),
        },
        SamplingEvent::Retrying {
            request_id: String::new(),
            attempt: 2,
            max_retries: 2,
            delay: Duration::from_secs(4),
            reason: sampler::RetryReasonKind::RateLimited,
        },
        SamplingEvent::RetryAttemptStarted {
            request_id: String::new(),
            attempt: 2,
        },
        SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant("answer", vec![]),
        },
    ])])
    .await;
    let mut ev = h.subscribe().unwrap();
    let _ = prompt_and_wait(&h, "p1", "go").await;
    let events = recv_until_ended(&mut ev).await;
    assert!(events
        .iter()
        .any(|event| matches!(event, SessionEvent::StreamStarted)));
    assert!(events.iter().any(|event| matches!(
        event,
        SessionEvent::ToolCallWriting {
            tool_index: 0,
            name: Some(name),
        } if name == "edit_file"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        SessionEvent::Retrying {
            attempt: 2,
            max_retries: 2,
            delay,
            reason: sampler::RetryReasonKind::RateLimited,
            ..
        } if *delay == Duration::from_secs(4)
    )));
    assert!(events
        .iter()
        .any(|event| matches!(event, SessionEvent::RetryAttemptStarted { attempt: 2, .. })));
}

#[tokio::test]
async fn one_tool_then_final_text() {
    let (h, _, _) = spawn_session(vec![
        completed_with_calls(
            "",
            vec![tool_call("c1", "read_file", r#"{"file_path":"README"}"#)],
        ),
        completed_text("done"),
    ])
    .await;
    let mut ev = h.subscribe().unwrap();
    let outcome = prompt_and_wait(&h, "p1", "read it").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "done".into()
        }
    );
    let events = recv_until_ended(&mut ev).await;
    assert!(events.iter().any(|event| matches!(
        event,
        SessionEvent::ToolFinished {
            call_id,
            name,
            ok: true,
            summary,
            preview,
            preview_truncated: false,
            ..
        } if call_id == "c1"
            && name == "read_file"
            && summary == "README (1-1 of 1)"
            && preview.is_empty()
    )));
}

#[tokio::test]
async fn illegal_json_arguments_do_not_panic_and_continue() {
    let (h, probe, _) = spawn_session(vec![
        completed_with_calls("", vec![tool_call("c1", "read_file", "not-json")]),
        completed_text("recovered"),
    ])
    .await;
    let _ev = h.subscribe().unwrap();
    let outcome = prompt_and_wait(&h, "p1", "bad args").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "recovered".into()
        }
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn user_deny_ends_turn_without_second_sample() {
    let perm = Arc::new(ScriptedPermission::new([PermissionDecision::Deny]));
    let (h, probe, cwd) = spawn_session_with(
        vec![
            completed_with_calls(
                "",
                vec![tool_call(
                    "c1",
                    "write_file",
                    r#"{"file_path":"tmp/x","content":"secret"}"#,
                )],
            ),
            completed_text("should-not-run"),
        ],
        perm.clone(),
    )
    .await;
    let _ev = h.subscribe().unwrap();
    let outcome = prompt_and_wait(&h, "p1", "write").await;
    assert_eq!(outcome, TurnOutcome::PermissionDenied);
    assert!(!cwd.join("tmp/x").exists());
    assert_eq!(
        probe.submits.load(Ordering::SeqCst),
        1,
        "user deny must not sample again"
    );
    let seen = perm.seen.lock().expect("seen");
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, "write_file");
}

#[tokio::test]
async fn permission_cancelled_ends_turn_not_deny() {
    let perm = Arc::new(ScriptedPermission::new([PermissionDecision::Cancelled]));
    let (h, _, cwd) = spawn_session_with(
        vec![
            completed_with_calls(
                "",
                vec![tool_call(
                    "c1",
                    "write_file",
                    r#"{"file_path":"tmp/x","content":"secret"}"#,
                )],
            ),
            completed_text("should-not-run"),
        ],
        perm,
    )
    .await;
    let _ev = h.subscribe().unwrap();
    let outcome = prompt_and_wait(&h, "p1", "write").await;
    assert_eq!(outcome, TurnOutcome::Cancelled);
    assert!(!cwd.join("tmp/x").exists());
}

#[tokio::test]
async fn readonly_tools_skip_request() {
    let perm = Arc::new(ScriptedPermission::new([]));
    let (h, _, _) = spawn_session_with(
        vec![
            completed_with_calls(
                "",
                vec![
                    tool_call("c1", "list_dir", r#"{"file_path":"."}"#),
                    tool_call("c2", "grep", r#"{"pattern":"readme"}"#),
                    tool_call("c3", "read_file", r#"{"file_path":"README"}"#),
                ],
            ),
            completed_text("readonly-ok"),
        ],
        perm.clone(),
    )
    .await;
    let _ev = h.subscribe().unwrap();
    let outcome = prompt_and_wait(&h, "p1", "look around").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "readonly-ok".into()
        }
    );
    assert!(perm.seen.lock().expect("seen").is_empty());
}

fn identical_read(id: &str) -> ScriptedResponse {
    completed_with_calls(
        "",
        vec![tool_call(id, "read_file", r#"{"file_path":"README"}"#)],
    )
}

fn bash_true(id: &str, command: &str) -> ScriptedResponse {
    completed_with_calls(
        "",
        vec![tool_call(
            id,
            "bash",
            &format!(r#"{{"command":"{command}"}}"#),
        )],
    )
}

async fn spawn_session_with_max_turns(
    scripts: Vec<ScriptedResponse>,
    permission: Arc<dyn PermissionHandle>,
    max_turns: Option<u32>,
) -> (TempSession, ScriptedProbe, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    std::fs::write(cwd.join("README"), "readme body\n").unwrap();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, probe) = scripted_handle(scripts);
    let handle = AgentHost::new_session_with_handles_and_max_turns(
        cwd.clone(),
        sampler,
        chat,
        permission,
        test_wiring(),
        max_turns,
    );
    (TempSession::new(handle, dir), probe, cwd)
}

#[tokio::test]
async fn sixteenth_identical_tool_call_stops_without_seventeenth_sample() {
    let mut scripts: Vec<_> = (0..16).map(|i| identical_read(&format!("c{i}"))).collect();
    scripts.push(completed_text("should-not-run"));
    let (h, probe, _) = spawn_session(scripts).await;
    let mut ev = h.subscribe().unwrap();
    let outcome = prompt_and_wait(&h, "p1", "loop").await;
    assert_eq!(outcome, TurnOutcome::StationarityEnded);
    assert_eq!(probe.submits.load(Ordering::SeqCst), 16);
    let events = recv_until_ended(&mut ev).await;
    assert!(events.iter().any(|event| matches!(
        event,
        SessionEvent::TurnEnded {
            prompt_id,
            outcome: TurnOutcome::StationarityEnded,
            ..
        } if prompt_id == "p1"
    )));
}

#[tokio::test]
async fn eighth_identical_tool_call_injects_nudge_before_next_sample() {
    let mut scripts: Vec<_> = (0..8).map(|i| identical_read(&format!("c{i}"))).collect();
    scripts.push(completed_text("broke-out"));
    let (h, probe, _) = spawn_session(scripts).await;
    let outcome = prompt_and_wait(&h, "p1", "loop").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "broke-out".into()
        }
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 9);
    let jsonl = std::fs::read_to_string(h.session_path()).unwrap();
    assert!(
        jsonl.contains("read_file") && jsonl.contains("8"),
        "{jsonl}"
    );
    // The live session still holds the writer lease. Read the JSONL; do not open another writer.
    let items = jsonl_conversation_items(&h.session_path());
    assert!(items
        .iter()
        .any(|i| matches!(i, ConversationItem::SystemReminder(_))));
    assert!(!items
        .iter()
        .any(|i| matches!(i, ConversationItem::User(u) if u.content.contains("system-reminder"))));
}

#[tokio::test]
async fn four_true_noops_stop_without_fifth_sample() {
    let scripts = vec![
        bash_true("c1", "true"),
        bash_true("c2", " TRUE "),
        bash_true("c3", "true"),
        bash_true("c4", "True"),
        completed_text("should-not-run"),
    ];
    let (h, probe, _) = spawn_session_with(scripts, Arc::new(AtomicPermission::allow_all())).await;
    let outcome = prompt_and_wait(&h, "p1", "noop").await;
    assert_eq!(outcome, TurnOutcome::StationarityEnded);
    assert_eq!(probe.submits.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn max_turns_stops_after_first_tool_batch() {
    let (h, probe, _) = spawn_session_with_max_turns(
        vec![identical_read("c1"), completed_text("should-not-run")],
        Arc::new(AtomicPermission::deny_by_default()),
        Some(1),
    )
    .await;
    let outcome = prompt_and_wait(&h, "p1", "once").await;
    assert_eq!(outcome, TurnOutcome::MaxTurnsReached { limit: 1 });
    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn stale_request_id_is_ignored() {
    let (h, _, _) = spawn_session(vec![ScriptedResponse::Events(vec![
        SamplingEvent::TextDelta {
            request_id: "old".into(),
            text: "NO".into(),
        },
        SamplingEvent::TextDelta {
            request_id: String::new(),
            text: "YES".into(),
        },
        SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant("YES", vec![]),
        },
    ])])
    .await;
    let mut ev = h.subscribe().unwrap();
    let outcome = prompt_and_wait(&h, "p1", "stale").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "YES".into()
        }
    );
    let events = recv_until_ended(&mut ev).await;
    assert!(!events.iter().any(|event| match event {
        SessionEvent::TextDelta { text } => text.contains("NO"),
        _ => false,
    }));
    assert!(events
        .iter()
        .any(|event| matches!(event, SessionEvent::TextDelta { text } if text == "YES")));
}

#[tokio::test]
async fn accept_edits_skips_write_but_asks_bash() {
    let perm = Arc::new(RecordingPermission::deny_by_default());
    perm.set_accept_edits(true);
    let (h, _, cwd) = spawn_session_with(
        vec![
            completed_with_calls(
                "",
                vec![
                    tool_call(
                        "c1",
                        "write_file",
                        r#"{"file_path":"tmp/x","content":"ok"}"#,
                    ),
                    tool_call("c2", "bash", r#"{"command":"true"}"#),
                ],
            ),
            completed_text("done"),
        ],
        perm.clone(),
    )
    .await;
    let _ev = h.subscribe().unwrap();
    let outcome = prompt_and_wait(&h, "p1", "write then bash").await;
    assert_eq!(outcome, TurnOutcome::PermissionDenied);
    assert!(cwd.join("tmp/x").exists(), "write_file should execute");
    assert_eq!(
        perm.seen.lock().expect("seen").as_slice(),
        ["bash".to_string()].as_slice()
    );
}

#[tokio::test]
async fn granted_path_is_not_asked_again() {
    let perm = Arc::new(RecordingPermission::deny_by_default());
    let (h, _, cwd) = spawn_session_with(
        vec![
            completed_with_calls(
                "",
                vec![tool_call(
                    "read-seed",
                    "read_file",
                    r#"{"file_path":"out.txt"}"#,
                )],
            ),
            completed_with_calls(
                "",
                vec![
                    tool_call(
                        "c1",
                        "write_file",
                        r#"{"file_path":"out.txt","content":"one"}"#,
                    ),
                    tool_call(
                        "c2",
                        "write_file",
                        r#"{"file_path":"out.txt","content":"two"}"#,
                    ),
                ],
            ),
            completed_text("wrote"),
        ],
        perm.clone(),
    )
    .await;
    std::fs::write(cwd.join("out.txt"), "seed").unwrap();
    let dest = cwd
        .join("out.txt")
        .canonicalize()
        .unwrap_or_else(|_| cwd.join("out.txt"));
    perm.grant(PermissionGrant::Path {
        tool: "write_file".into(),
        path: dest.to_string_lossy().into_owned(),
    });
    let _ev = h.subscribe().unwrap();
    let outcome = prompt_and_wait(&h, "p1", "write twice").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "wrote".into()
        }
    );
    assert_eq!(std::fs::read_to_string(cwd.join("out.txt")).unwrap(), "two");
    assert!(perm.seen.lock().expect("seen").is_empty());
}

#[tokio::test]
async fn accept_edits_mode_sets_flag_on_session_start() {
    let perm = Arc::new(AtomicPermission::deny_by_default());
    assert!(!perm.accept_edits());
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(vec![completed_text("ok")]);
    let _handle = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat,
        perm.clone(),
        test_wiring().with_permission_mode(shell::PermissionMode::AcceptEdits),
    );
    assert!(perm.accept_edits());
}

async fn seed_user_turns(chat: &ChatStateHandle, n: usize) {
    for i in 1..=n {
        chat.push_user_message(format!("u{i}")).await.unwrap();
        chat.push_assistant(AssistantItem {
            content: format!("a{i}"),
            tool_calls: vec![],
            created_at: None,
            display: None,
            phase: None,
            responses_tool_ids_paired: None,
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn context_snapshot_is_local() {
    let (handle, probe, chat) = spawn_session_with_chat(vec![]).await;
    seed_user_turns(&chat, 2).await;
    let before = chat.model_context_usage_snapshot().await.unwrap();
    let items_before = chat.items().await.unwrap();

    let report = handle.context_snapshot().await.unwrap();
    assert!(report.available());
    let sources: u64 = report
        .breakdown
        .sources
        .iter()
        .map(|source| source.tokens)
        .sum();
    assert_eq!(Some(sources), report.estimate);
    assert_eq!(chat.model_context_usage_snapshot().await.unwrap(), before);
    assert_eq!(chat.items().await.unwrap(), items_before);
    assert_eq!(probe.submits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn context_snapshot_rejects_window_change_during_async_read() {
    let (handle, _probe, chat, sampler) = spawn_session_with_chat_and_sampler(vec![]).await;
    seed_user_turns(&chat, 2).await;
    sampler.test_set_runtime_windows(64_000, 8);

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    handle.set_context_snapshot_read_hold(Some(ContextSnapshotReadHold {
        started: Arc::clone(&started),
        release: Arc::clone(&release),
    }));
    let snapshot = handle.context_snapshot();
    tokio::pin!(snapshot);
    let result = timeout(Duration::from_secs(2), async {
        tokio::select! {
            _ = started.notified() => {
                sampler.test_set_runtime_windows(128_000, 8);
                release.notify_one();
                snapshot.await
            }
            result = &mut snapshot => panic!("context snapshot finished before the read barrier: {result:?}"),
        }
    })
    .await
    .expect("context snapshot did not finish");
    assert_eq!(result, Err("context changed while reading snapshot".into()));
    handle.set_context_snapshot_read_hold(None);
}

async fn spawn_session_with_chat(
    scripts: Vec<ScriptedResponse>,
) -> (TempSession, ScriptedProbe, ChatStateHandle) {
    let (handle, probe, chat, _sampler) = spawn_session_with_chat_and_sampler(scripts).await;
    (handle, probe, chat)
}

async fn spawn_session_with_chat_and_sampler(
    scripts: Vec<ScriptedResponse>,
) -> (
    TempSession,
    ScriptedProbe,
    ChatStateHandle,
    sampler::SamplerHandle,
) {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    std::fs::write(cwd.join("README"), "readme body\n").unwrap();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, probe) = scripted_handle(scripts);
    let sampler_for_test = sampler.clone();
    let handle = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat.clone(),
        Arc::new(AtomicPermission::deny_by_default()),
        test_wiring(),
    );
    (TempSession::new(handle, dir), probe, chat, sampler_for_test)
}

async fn spawn_session_with_chat_context(
    scripts: Vec<ScriptedResponse>,
    context_window: u64,
) -> (TempSession, ScriptedProbe, ChatStateHandle) {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    std::fs::write(cwd.join("README"), "readme body\n").unwrap();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, probe) = scripted_handle_with_limits(scripts, context_window, 8);
    let handle = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat.clone(),
        Arc::new(AtomicPermission::deny_by_default()),
        test_wiring(),
    );
    (TempSession::new(handle, dir), probe, chat)
}

async fn spawn_session_with_chat_context_perm(
    scripts: Vec<ScriptedResponse>,
    context_window: u64,
    permission: Arc<dyn PermissionHandle>,
) -> (TempSession, ScriptedProbe, ChatStateHandle, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    std::fs::write(cwd.join("README"), "readme body\n").unwrap();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, probe) = scripted_handle_with_limits(scripts, context_window, 8);
    let handle = AgentHost::new_session_with_handles(
        cwd.clone(),
        sampler,
        chat.clone(),
        permission,
        test_wiring(),
    );
    (TempSession::new(handle, dir), probe, chat, cwd)
}

async fn seed_user_turns_with(chat: &ChatStateHandle, n: usize, assistant_content: &str) {
    for i in 1..=n {
        chat.push_user_message(format!("u{i}")).await.unwrap();
        chat.push_assistant(AssistantItem {
            content: assistant_content.to_string(),
            tool_calls: vec![],
            created_at: None,
            display: None,
            phase: None,
            responses_tool_ids_paired: None,
        })
        .await
        .unwrap();
    }
}

// The replacement needs room for the tools, system, summary and the
// sampler's output reserve. Seed enough input to still cross the trigger.
const COMPACT_TEST_WINDOW: u64 = 5_600;

#[tokio::test]
async fn preflight_budget_compacts_before_first_user_sample() {
    let (handle, probe, chat) = spawn_session_with_chat_context(
        vec![
            completed_compact_summary("summary"),
            completed_text("after compact"),
        ],
        COMPACT_TEST_WINDOW,
    )
    .await;
    seed_user_turns_with(&chat, 5, &"x".repeat(1200)).await;
    let outcome = prompt_and_wait(&handle, "preflight", "go").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "after compact".into()
        }
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 2);
    let items = chat.items().await.unwrap();
    assert!(items.iter().any(|item| matches!(
        item,
        ConversationItem::SystemReminder(reminder)
            if reminder.content.contains(CONTINUATION_PREFIX) && reminder.content.contains("summary")
    )));
    let users: Vec<_> = items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::User(user) => Some(user.content.as_str()),
            _ => None,
        })
        .collect();
    assert!(users.contains(&"go"));
    assert!(!users.contains(&"u1"));
}

#[tokio::test]
async fn auto_then_tool_overflow_compacts_second_time() {
    // The compacted tool envelope fits until the read pushes it over the window.
    let (handle, probe, chat, cwd) = spawn_session_with_chat_context_perm(
        vec![
            completed_compact_summary("auto"),
            completed_with_calls(
                "",
                vec![tool_call("c1", "read_file", r#"{"file_path":"README"}"#)],
            ),
            completed_compact_summary("hard"),
            completed_text("after two compacts"),
        ],
        COMPACT_TEST_WINDOW,
        Arc::new(AtomicPermission::allow_all()),
    )
    .await;
    std::fs::write(cwd.join("README"), "x".repeat(8000)).unwrap();
    seed_user_turns_with(&chat, 5, &"x".repeat(1200)).await;
    let mut ev = handle.subscribe().unwrap();
    let outcome = prompt_and_wait(&handle, "two-compacts", "go").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "after two compacts".into()
        }
    );
    let events = recv_until_ended(&mut ev).await;
    assert_eq!(
        compaction_completed_count(&events),
        2,
        "auto then tool-grown Hard compact must both succeed: {events:?}"
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 4);
    let items = chat.items().await.unwrap();
    assert!(items.iter().any(|item| matches!(
        item,
        ConversationItem::SystemReminder(reminder)
            if reminder.content.contains(CONTINUATION_PREFIX) && reminder.content.contains("hard")
    )));
}

#[tokio::test]
async fn auto_then_tool_refill_past_threshold_compacts_second_time() {
    let (handle, probe, chat, cwd) = spawn_session_with_chat_context_perm(
        vec![
            completed_compact_summary("auto"),
            completed_with_calls(
                "",
                vec![tool_call("c1", "read_file", r#"{"file_path":"README"}"#)],
            ),
            completed_compact_summary("refill-auto"),
            completed_text("after refill auto"),
        ],
        COMPACT_TEST_WINDOW,
        Arc::new(AtomicPermission::allow_all()),
    )
    .await;
    // Keep the refill between the 85% trigger and the hard window.
    std::fs::write(cwd.join("README"), "x".repeat(6_000)).unwrap();
    seed_user_turns_with(&chat, 5, &"x".repeat(1200)).await;
    let mut ev = handle.subscribe().unwrap();
    let outcome = prompt_and_wait(&handle, "refill-auto", "go").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "after refill auto".into()
        }
    );
    let events = recv_until_ended(&mut ev).await;
    assert_eq!(
        compaction_completed_count(&events),
        2,
        "tool refill past 85% must Auto-compact again under window: {events:?}"
    );
    let refill = events
        .iter()
        .filter_map(|event| match event {
            SessionEvent::CompactionCompleted { before_tokens, .. } => Some(*before_tokens),
            _ => None,
        })
        .nth(1)
        .unwrap();
    assert!(
        ((COMPACT_TEST_WINDOW * 85).div_ceil(100)..COMPACT_TEST_WINDOW).contains(&refill),
        "refill must trigger auto compaction without overflowing: {refill}"
    );
    let items = chat.items().await.unwrap();
    assert!(items.iter().any(|item| matches!(
        item,
        ConversationItem::SystemReminder(reminder)
            if reminder.content.contains(CONTINUATION_PREFIX)
                && reminder.content.contains("refill-auto")
    )));
    assert_eq!(summarizer_submit_count(&probe), 2);
}

#[tokio::test]
async fn hard_preflight_without_413_when_estimate_exceeds_window() {
    let (handle, probe, chat) = spawn_session_with_chat_context(
        vec![
            completed_compact_summary("hard-preflight"),
            completed_text("after hard preflight"),
        ],
        COMPACT_TEST_WINDOW,
    )
    .await;
    seed_user_turns_with(&chat, 5, &"x".repeat(2200)).await;
    let mut ev = handle.subscribe().unwrap();
    let outcome = prompt_and_wait(&handle, "hard-preflight", "go").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "after hard preflight".into()
        }
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 2);
    let events = recv_until_ended(&mut ev).await;
    assert_eq!(compaction_completed_count(&events), 1);
}

#[tokio::test]
async fn over_window_compaction_does_not_publish_a_summary() {
    let (handle, probe, chat) = spawn_session_with_chat_context(
        vec![
            bulky_compact_summary("sum"),
            ScriptedResponse::Events(vec![SamplingEvent::Error {
                request_id: String::new(),
                error: context_overflow_error(),
            }]),
            completed_compact_summary("blocked"),
            completed_text("should not sample"),
        ],
        4500,
    )
    .await;
    seed_user_turns_with(&chat, 5, &"x".repeat(1200)).await;
    let mut ev = handle.subscribe().unwrap();
    let outcome = prompt_and_wait(&handle, "sticky", "go").await;
    assert!(
        matches!(outcome, TurnOutcome::Error { .. }),
        "413 after a still-over-window compact must return the original overflow, got {outcome:?}"
    );
    let events = recv_until_ended(&mut ev).await;
    assert_eq!(
        compaction_completed_count(&events),
        0,
        "oversized compact must never commit: {events:?}"
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn auto_compact_does_not_reenter_while_still_over_threshold() {
    let (handle, probe, chat) = spawn_session_with_chat_context(
        vec![
            completed_compact_summary("summary"),
            completed_text("user completion"),
        ],
        COMPACT_TEST_WINDOW,
    )
    .await;
    // Keep the post-compact skeleton above the threshold even with the reserve.
    handle.set_auto_compact_threshold(60);
    assert_eq!(handle.auto_compact_threshold_percent().await.unwrap(), 60);
    seed_user_turns_with(&chat, 5, &"x".repeat(1200)).await;
    let mut ev = handle.subscribe().unwrap();
    let outcome = prompt_and_wait(&handle, "no-reenter", "go").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "user completion".into()
        }
    );
    let events = recv_until_ended(&mut ev).await;
    assert_eq!(
        compaction_completed_count(&events),
        1,
        "Auto must not re-enter while still over threshold: {events:?}"
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 2);
}

// The first two requests retain assistant evidence. The final, smaller
// request can still carry the real user prompt before the instruction.
const STICKY_OVERFLOWS: usize = 3;

fn assert_sticky_overflows(probe: &ScriptedProbe) {
    let requests = compact_requests(probe);
    let sizes = requests
        .iter()
        .map(|r| sampler::estimate_request_token_budget(r).input_tokens())
        .collect::<Vec<_>>();
    assert_eq!(sizes.len(), STICKY_OVERFLOWS, "{sizes:?}");
    assert!(sizes.windows(2).all(|p| p[0] > p[1]), "{sizes:?}");
    assert!(requests.iter().all(|r| r.tools.is_empty()));
    let evidence = "x".repeat(64);
    for (idx, request) in requests.iter().enumerate() {
        assert!(request.items.iter().any(|item| matches!(
            item, ConversationItem::User(u) if u.content.lines().any(|line| line.trim() == "go")
        )));
        if idx < 2 {
            assert!(request.items.iter().any(
                |item| matches!(item, ConversationItem::Assistant(a) if a.content.contains(&evidence))
            ));
        }
    }
}

async fn seed_sticky_history(chat: &ChatStateHandle) {
    seed_user_turns_with(chat, 5, &"x".repeat(2_200)).await;
}

#[tokio::test]
async fn sticky_size_failure_skips_auto_on_next_prompt() {
    let mut scripts = overflow_ladder(STICKY_OVERFLOWS);
    scripts.extend([
        completed_text("p1 after size fail"),
        completed_text("p2 skipped auto"),
        completed_compact_summary("rewound"),
        completed_text("p3 after compact"),
    ]);
    let (handle, probe, chat) = spawn_session_with_chat_context(scripts, 6_300).await;
    seed_sticky_history(&chat).await;
    let mut ev = handle.subscribe().unwrap();

    let p1 = prompt_and_wait(&handle, "p1", "go").await;
    assert!(
        matches!(
            p1,
            TurnOutcome::Completed { .. } | TurnOutcome::Error { .. }
        ),
        "size-fail Auto may complete or error as long as sticky is set, got {p1:?}"
    );
    let p1_events = recv_until_ended(&mut ev).await;
    assert_eq!(
        compaction_completed_count(&p1_events),
        0,
        "overflow Size fail must not emit CompactionCompleted: {p1_events:?}"
    );
    assert_sticky_overflows(&probe);
    while ev.try_recv().is_ok() {}

    let p2 = prompt_and_wait(&handle, "p2", "again").await;
    assert_eq!(
        p2,
        TurnOutcome::Completed {
            final_text: "p2 skipped auto".into()
        }
    );
    let p2_events = recv_until_ended(&mut ev).await;
    assert_eq!(
        compaction_completed_count(&p2_events),
        0,
        "sticky Size fail must skip Auto on the next prompt: {p2_events:?}"
    );
    assert_sticky_overflows(&probe);
    while ev.try_recv().is_ok() {}

    let report = rewind_and_wait(&handle, None).await;
    assert_eq!(report.message, "rewound");

    let p3 = prompt_and_wait(&handle, "p3", "resume").await;
    assert_eq!(
        p3,
        TurnOutcome::Completed {
            final_text: "p3 after compact".into()
        }
    );
    let p3_events = recv_until_ended(&mut ev).await;
    assert_eq!(
        compaction_completed_count(&p3_events),
        1,
        "successful rewind must clear sticky so Auto can run: {p3_events:?}"
    );
    assert_eq!(summarizer_submit_count(&probe), STICKY_OVERFLOWS + 1);
}

#[tokio::test]
async fn manual_compact_ignores_suppression_and_rejects_oversized_summary() {
    // Manual /compact still runs after Auto Size-fail sticky.
    let mut sticky_scripts = overflow_ladder(STICKY_OVERFLOWS);
    sticky_scripts.extend([
        completed_text("after size fail"),
        completed_compact_summary("manual-while-sticky"),
    ]);
    let (handle, probe, chat) =
        spawn_session_with_chat_context(sticky_scripts, COMPACT_TEST_WINDOW).await;
    seed_sticky_history(&chat).await;
    let _ = prompt_and_wait(&handle, "p1", "go").await;
    assert_sticky_overflows(&probe);
    assert_eq!(compact_and_wait(&handle).await, Ok(true));
    assert_eq!(summarizer_submit_count(&probe), STICKY_OVERFLOWS + 1);

    // An oversized summary must not replace recoverable history.
    let (handle, probe, chat) = spawn_session_with_chat_context(
        vec![
            bulky_compact_summary("manual"),
            completed_compact_summary("should-not-auto"),
            completed_text("after restick"),
        ],
        4500,
    )
    .await;
    seed_user_turns_with(&chat, 5, &"x".repeat(1200)).await;
    let before = chat.items().await.unwrap();
    let error = compact_and_wait(&handle).await.unwrap_err();
    assert!(error.contains("exceeds working budget"), "{error}");
    assert_eq!(summarizer_submit_count(&probe), 1);
    assert_eq!(chat.items().await.unwrap(), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_model_clears_compact_sticky() {
    let mut scripts = overflow_ladder(STICKY_OVERFLOWS);
    scripts.extend([
        completed_text("p1 after size fail"),
        completed_compact_summary("after-set-model"),
        completed_text("p2 after compact"),
    ]);
    let (handle, probe, chat) = spawn_session_with_chat_context(scripts, COMPACT_TEST_WINDOW).await;
    seed_sticky_history(&chat).await;
    let mut ev = handle.subscribe().unwrap();
    let _ = prompt_and_wait(&handle, "p1", "go").await;
    let _ = recv_until_ended(&mut ev).await;
    assert_sticky_overflows(&probe);
    handle
        .replace_routes(
            vec![route_snapshot("gpt-5-mini", COMPACT_TEST_WINDOW, 8)],
            ThinkingLevel::Medium,
        )
        .await
        .expect("replace routes");
    handle
        .set_route("switched".into(), "gpt-5-mini".into())
        .await
        .expect("idle set_route");
    while ev.try_recv().is_ok() {}
    let p2 = prompt_and_wait(&handle, "p2", "again").await;
    assert_eq!(
        p2,
        TurnOutcome::Completed {
            final_text: "p2 after compact".into()
        }
    );
    let p2_events = recv_until_ended(&mut ev).await;
    assert_eq!(
        compaction_completed_count(&p2_events),
        1,
        "set_model must clear sticky so Auto can run: {p2_events:?}"
    );
    assert_eq!(summarizer_submit_count(&probe), STICKY_OVERFLOWS + 1);
}

#[tokio::test]
async fn context_error_without_compactable_history_returns_original_error() {
    let error = SamplingError::Api {
        status: 400,
        message: "prompt is too long for this model".into(),
        error_code: Some("context_length_exceeded".into()),
        should_retry: Some(false),
    };
    assert!(error.is_context_overflow_hint());
    let (handle, probe, _) =
        spawn_session_with_chat(vec![ScriptedResponse::Events(vec![SamplingEvent::Error {
            request_id: String::new(),
            error,
        }])])
        .await;
    assert!(matches!(
        prompt_and_wait(&handle, "not-overflow", "go").await,
        TurnOutcome::Error { .. }
    ));
    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn compacted_responses_history_leaves_room_for_the_next_sample() {
    let dir = tempfile::tempdir().unwrap();
    let scope = ProviderScope::new(ApiBackend::Responses, "test", "gpt-5");
    let chat = ChatStateHandle::spawn(dir.path().join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, probe) = scripted_handle_with_limits(
        vec![
            completed_text("seeded"),
            overflow_response(),
            completed_compact_summary("fits"),
        ],
        8192,
        4096,
    );
    let h = AgentHost::new_session_with_handles(
        dir.path().to_path_buf(),
        sampler,
        chat.clone(),
        Arc::new(AtomicPermission::deny_by_default()),
        SessionWiring::new(scope.clone()),
    );
    // Capture the actual main declarations before filling the window. The
    // first summary must skip Verbatim when it leaves no useful output room.
    assert!(matches!(
        prompt_and_wait(&h, "seed", "first").await,
        TurnOutcome::Completed { .. }
    ));
    let tools = probe.captured_requests()[0].tools.clone();
    assert!(!tools.is_empty());
    chat.push_user_message("z".repeat(16_000)).await.unwrap();
    assert_eq!(compact_and_wait(&h).await, Ok(true));
    let sent = probe.captured_requests();
    assert_eq!(sent.len(), 3);
    assert!(sent[1].tools.is_empty());
    for summary in &sent[1..] {
        let estimate = sampler::estimate_request_token_budget(summary);
        assert!(sampler::resolve_output_budget(estimate, 8192, 4096, 16).unwrap() >= 512);
    }
    let next = chat.build_request(tools, scope).await.unwrap();
    let estimate = sampler::estimate_request_token_budget(&next.request);
    assert!(
        sampler::resolve_output_budget(estimate, 8192, 4096, 16).is_ok(),
        "{estimate:?}"
    );
    assert!(next.request.items.iter().any(|item| matches!(item,
        ConversationItem::User(user) if user.content.contains("truncated"))));
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn underestimated_history_recovers_after_all_three_summary_stages_overflow() {
    // First the main request, then Verbatim, Fitted and Lossy overflow.
    let mut scripts = overflow_ladder(4);
    scripts.extend([
        completed_compact_summary("recovered"),
        completed_text("continued"),
    ]);
    let (handle, probe, chat) = spawn_session_with_chat_context(scripts, 128_000).await;
    seed_user_turns_with(&chat, 40, &"x".repeat(10_000)).await;
    assert_eq!(
        prompt_and_wait(&handle, "p1", "go").await,
        TurnOutcome::Completed {
            final_text: "continued".into()
        }
    );
    let compact = compact_requests(&probe);
    assert_eq!(compact.len(), 4);
    let sizes = compact
        .iter()
        .map(|req| sampler::estimate_request_token_budget(req).input_tokens())
        .collect::<Vec<_>>();
    assert!(sizes.windows(2).all(|pair| pair[0] > pair[1]), "{sizes:?}");
    assert!(sizes[3] <= sizes[2] / 2 + 4, "{sizes:?}");
    assert!(chat.items().await.unwrap().iter().any(|item| matches!(item,
        ConversationItem::SystemReminder(r) if r.compaction_summary && r.content.contains("recovered"))));
}

#[tokio::test]
async fn context_overflow_compacts_once_then_resamples() {
    let (h, _, chat) = spawn_session_with_chat(vec![
        ScriptedResponse::Events(vec![SamplingEvent::Error {
            request_id: String::new(),
            error: context_overflow_error(),
        }]),
        completed_compact_summary("sum"),
        ScriptedResponse::Events(vec![
            SamplingEvent::TextDelta {
                request_id: String::new(),
                text: "after compact".into(),
            },
            SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("after compact", vec![]),
            },
        ]),
    ])
    .await;
    seed_user_turns(&chat, 5).await;
    let mut ev = h.subscribe().unwrap();
    let outcome = prompt_and_wait(&h, "p1", "go").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "after compact".into()
        }
    );
    let events = recv_until_ended(&mut ev).await;
    assert!(
        !events.iter().any(|event| match event {
            SessionEvent::TextDelta { text } => text.contains("sum"),
            SessionEvent::ReasoningDelta { text } => text.contains("compact-think"),
            _ => false,
        }),
        "compact sampling must not emit session deltas: {events:?}"
    );
    assert!(events
        .iter()
        .any(|event| matches!(event, SessionEvent::TextDelta { text } if text == "after compact")));
    assert!(
        events.iter().any(|event| matches!(
            event,
            SessionEvent::CompactionCompleted {
                before_tokens,
                after_tokens,
                ..
            } if *before_tokens > 0 && *after_tokens > 0
        )),
        "automatic compaction must emit its completion summary: {events:?}"
    );
    let items = chat.items().await.unwrap();
    assert!(matches!(items.first(), Some(ConversationItem::System(_))));
    assert!(
        items
            .get(1)
            .is_some_and(ConversationItem::is_environment_context),
        "compact must re-apply env immediately after system: {items:?}"
    );
    assert!(matches!(
        items.get(2),
        Some(ConversationItem::User(u)) if u.content == "go"
    ));
    assert!(matches!(
        items.get(3),
        Some(ConversationItem::SystemReminder(r))
            if r.content.contains(CONTINUATION_PREFIX) && r.content.contains("sum")
    ));
    let users: Vec<_> = items
        .iter()
        .filter_map(|i| match i {
            ConversationItem::User(u) if !i.is_environment_context() => Some(u.content.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(users, ["go"]);
    assert!(items
        .iter()
        .any(|i| matches!(i, ConversationItem::Assistant(a) if a.content == "after compact")));
    assert!(!items
        .iter()
        .any(|i| matches!(i, ConversationItem::User(u) if u.content == "u1")));
    assert!(!items
        .iter()
        .any(|i| matches!(i, ConversationItem::Assistant(a) if a.content == "a1")));
}

#[tokio::test]
async fn max_tokens_truncation_does_not_hard_compact() {
    let (handle, probe, chat) = spawn_session_with_chat(vec![
        ScriptedResponse::Events(vec![SamplingEvent::Error {
            request_id: String::new(),
            error: SamplingError::MaxTokensTruncation,
        }]),
        completed_compact_summary("trunc"),
        completed_text("after truncation compact"),
    ])
    .await;
    seed_user_turns(&chat, 5).await;
    let outcome = prompt_and_wait(&handle, "trunc", "go").await;
    assert!(
        matches!(outcome, TurnOutcome::Error { ref message } if message.contains("truncated")),
        "{outcome:?}"
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn max_tokens_completion_persists_text_without_hard_compact() {
    let (handle, probe, chat) = spawn_session_with_chat(vec![completed_with_stop_usage(
        "partial answer",
        vec![],
        Some(StopReason::MaxTokens),
        Some(10),
        Some(4),
        None,
        Some(14),
    )])
    .await;
    let outcome = prompt_and_wait(&handle, "len", "go").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "partial answer".into()
        }
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
    let items = chat.items().await.unwrap();
    assert!(items.iter().any(|item| matches!(
        item,
        ConversationItem::Assistant(assistant) if assistant.content == "partial answer"
    )));
}

#[tokio::test]
async fn truncated_tool_batch_does_not_execute_valid_calls() {
    let (handle, probe, chat) = spawn_session_with_chat(vec![
        completed_with_stop_usage(
            "",
            vec![
                tool_call("c1", "read_file", r#"{"file_path":"README"}"#),
                tool_call("c2", "read_file", r#"{"target"#),
            ],
            Some(StopReason::MaxTokens),
            Some(20),
            Some(8),
            None,
            Some(28),
        ),
        completed_text("after tools"),
    ])
    .await;
    let outcome = prompt_and_wait(&handle, "trunc-tools", "go").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "after tools".into()
        }
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 2);
    let items = chat.items().await.unwrap();
    let results: Vec<_> = items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::ToolResult(result) => Some(result),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 2);
    assert!(results
        .iter()
        .all(|result| result.content.contains("was not executed")));
    assert!(results
        .iter()
        .all(|result| !result.content.contains("readme body")));
}

#[tokio::test]
async fn refusal_over_window_does_not_compact_or_replace_the_terminal_outcome() {
    // The default automatic-wake route does not run the background checker.
    // Both the empty-input recovery and the post-sample estimate must still
    // respect a provider refusal. A previous pause is not a fallback for it.
    for (paused, text) in [
        (false, String::new()),
        (true, String::new()),
        (false, "declined".repeat(12_000)),
    ] {
        let mut scripts = Vec::new();
        if paused {
            scripts.push(paused_text(
                "unfinished draft",
                Some(AssistantPhase::PartialAnswer),
            ));
        }
        scripts.extend([
            completed_with_stop_usage(
                &text,
                vec![],
                Some(StopReason::ProviderRefusal),
                Some(USAGE_WINDOW + 1),
                Some(0),
                None,
                Some(USAGE_WINDOW + 1),
            ),
            completed_compact_summary("unexpected compact"),
            completed_text("unexpected replacement"),
        ]);
        let (handle, probe, chat) = spawn_session_with_chat_context(scripts, USAGE_WINDOW).await;
        seed_user_turns(&chat, 1).await;
        let outcome = prompt_and_wait(&handle, "declined", "go").await;
        assert_eq!(summarizer_submit_count(&probe), 0);
        assert_eq!(probe.captured_requests().len(), 1 + usize::from(paused));
        if text.is_empty() {
            assert_eq!(outcome, TurnOutcome::Empty);
        } else {
            assert!(matches!(outcome, TurnOutcome::Completed { final_text } if final_text == text));
        }
        assert!(chat
            .usage_snapshot()
            .await
            .unwrap()
            .deferred_overflow
            .is_none());
        handle.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn empty_input_over_window_hard_compacts() {
    let (handle, probe, chat) = spawn_session_with_chat_context(
        vec![
            completed_with_stop_usage(
                "",
                vec![],
                None,
                Some(USAGE_WINDOW + 1),
                Some(0),
                Some(10),
                Some(USAGE_WINDOW + 1),
            ),
            completed_compact_summary("empty-over"),
            completed_text("recovered"),
        ],
        USAGE_WINDOW,
    )
    .await;
    seed_user_turns(&chat, 1).await;
    let outcome = prompt_and_wait(&handle, "empty-over", "go").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "recovered".into()
        }
    );
    assert!(probe.submits.load(Ordering::SeqCst) > 1);
    let items = chat.items().await.unwrap();
    assert!(items.iter().any(|item| matches!(
        item,
        ConversationItem::SystemReminder(reminder) if reminder.content.contains("empty-over")
    )));
    assert!(!items.iter().any(|item| matches!(
        item,
        ConversationItem::Assistant(assistant) if assistant.content.is_empty() && assistant.tool_calls.is_empty()
    )));
}

#[tokio::test]
async fn empty_input_under_window_stays_empty_when_cache_would_cross() {
    let (handle, probe, chat) = spawn_session_with_chat_context(
        vec![
            completed_with_stop_usage(
                "",
                vec![],
                None,
                Some(6_400),
                Some(0),
                Some(12_800),
                Some(19_200),
            ),
            completed_compact_summary("should-not"),
            completed_text("recovered"),
        ],
        USAGE_WINDOW,
    )
    .await;
    seed_user_turns(&chat, 1).await;
    let outcome = prompt_and_wait(&handle, "empty-under", "go").await;
    assert_eq!(outcome, TurnOutcome::Empty);
    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn empty_total_tokens_without_input_does_not_compact() {
    let (handle, probe, chat) = spawn_session_with_chat_context(
        vec![
            completed_with_stop_usage("", vec![], None, None, None, None, Some(99_999)),
            completed_compact_summary("should-not"),
            completed_text("recovered"),
        ],
        USAGE_WINDOW,
    )
    .await;
    seed_user_turns(&chat, 1).await;
    let outcome = prompt_and_wait(&handle, "empty-total", "go").await;
    assert_eq!(outcome, TurnOutcome::Empty);
    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn length_zero_output_at_ninety_nine_percent_compacts_before_tools() {
    let boundary = USAGE_WINDOW.saturating_mul(99) / 100;
    let (handle, probe, chat) = spawn_session_with_chat_context(
        vec![
            completed_with_stop_usage(
                "",
                vec![tool_call("c1", "read_file", r#"{"file_path":"README"}"#)],
                Some(StopReason::MaxTokens),
                Some(boundary),
                Some(0),
                Some(500),
                Some(boundary),
            ),
            completed_compact_summary("length-full"),
            completed_text("recovered"),
        ],
        USAGE_WINDOW,
    )
    .await;
    seed_user_turns(&chat, 1).await;
    let outcome = prompt_and_wait(&handle, "length-full", "go").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "recovered".into()
        }
    );
    assert!(probe.submits.load(Ordering::SeqCst) > 1);
    let items = chat.items().await.unwrap();
    assert!(items.iter().any(|item| matches!(
        item,
        ConversationItem::SystemReminder(reminder) if reminder.content.contains("length-full")
    )));
    assert!(!items
        .iter()
        .any(|item| matches!(item, ConversationItem::ToolResult(_))));
    assert!(!items
        .iter()
        .any(|item| item_text_contains(item, "readme body")));
}

#[tokio::test]
async fn length_zero_output_below_ninety_nine_percent_keeps_cache_out() {
    // Stay under the 85% auto-compact line after this usage is recorded.
    // input + cached crosses both the window and the 99% line.
    let input = 10_000;
    let (handle, probe, chat) = spawn_session_with_chat_context(
        vec![
            completed_with_stop_usage(
                "",
                vec![tool_call("c1", "read_file", r#"{"file_path":"README"}"#)],
                Some(StopReason::MaxTokens),
                Some(input),
                Some(0),
                Some(7_000),
                Some(input),
            ),
            completed_text("after tools"),
            completed_compact_summary("should-not"),
        ],
        USAGE_WINDOW,
    )
    .await;
    seed_user_turns(&chat, 1).await;
    let outcome = prompt_and_wait(&handle, "length-under", "go").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "after tools".into()
        }
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 2);
    let items = chat.items().await.unwrap();
    assert!(items.iter().any(|item| matches!(
        item,
        ConversationItem::ToolResult(result)
            if result.content.contains("was not executed") && !result.content.contains("readme body")
    )));
    assert!(!items.iter().any(|item| matches!(
        item,
        ConversationItem::SystemReminder(reminder) if reminder.content.contains("should-not")
    )));
}

fn item_text_contains(item: &ConversationItem, needle: &str) -> bool {
    match item {
        ConversationItem::Assistant(assistant) => assistant.content.contains(needle),
        ConversationItem::ToolResult(result) => result.content.contains(needle),
        ConversationItem::User(user) => user.content.contains(needle),
        _ => false,
    }
}

#[tokio::test]
async fn context_window_exceeded_hard_compacts_and_resamples() {
    let (handle, probe, chat) = spawn_session_with_chat(vec![
        ScriptedResponse::Events(vec![SamplingEvent::Error {
            request_id: String::new(),
            error: SamplingError::ContextWindowExceeded,
        }]),
        completed_compact_summary("trunc"),
        completed_text("after truncation compact"),
    ])
    .await;
    seed_user_turns(&chat, 5).await;
    let outcome = prompt_and_wait(&handle, "trunc", "go").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "after truncation compact".into()
        }
    );
    assert!(probe.submits.load(Ordering::SeqCst) >= 3);
}

#[tokio::test]
async fn output_budget_shortfall_hard_compacts_and_resamples() {
    let (handle, probe, chat) = spawn_session_with_chat(vec![
        ScriptedResponse::Events(vec![SamplingEvent::Error {
            request_id: String::new(),
            error: SamplingError::OutputBudget {
                available: 7,
                minimum: 16,
                backend: ApiBackend::Responses,
            },
        }]),
        completed_compact_summary("budget"),
        completed_text("after budget compact"),
    ])
    .await;
    seed_user_turns(&chat, 5).await;
    let outcome = prompt_and_wait(&handle, "budget", "go").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "after budget compact".into()
        }
    );
    assert!(probe.submits.load(Ordering::SeqCst) >= 3);
}

#[tokio::test]
async fn output_budget_shortfall_is_reported_when_history_cannot_compact() {
    let (handle, probe, _cwd) =
        spawn_session(vec![ScriptedResponse::Events(vec![SamplingEvent::Error {
            request_id: String::new(),
            error: SamplingError::OutputBudget {
                available: 7,
                minimum: 16,
                backend: ApiBackend::Responses,
            },
        }])])
        .await;
    let outcome = prompt_and_wait(&handle, "budget", "hi").await;
    match outcome {
        TurnOutcome::Error { message } => {
            assert!(message.contains('7'), "{message}");
            assert!(message.contains("16"), "{message}");
            assert!(message.contains("responses"), "{message}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn capped_provider_overflow_hard_compacts_and_resamples() {
    let error = SamplingError::ContextOverflow(Box::new(SamplingError::Api {
        status: 400,
        message: "echo ... [truncated 1000 chars]".into(),
        error_code: Some("invalid_request_error".into()),
        should_retry: None,
    }));
    let (handle, probe, chat) = spawn_session_with_chat(vec![
        ScriptedResponse::Events(vec![SamplingEvent::Error {
            request_id: String::new(),
            error,
        }]),
        completed_compact_summary("capped-overflow"),
        completed_text("recovered"),
    ])
    .await;
    seed_user_turns(&chat, 5).await;
    let outcome = prompt_and_wait(&handle, "capped-overflow", "go").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "recovered".into()
        }
    );
    assert!(probe.submits.load(Ordering::SeqCst) >= 3);
    let items = chat.items().await.unwrap();
    assert!(items.iter().any(|item| matches!(
        item,
        ConversationItem::SystemReminder(reminder) if reminder.content.contains("capped-overflow")
    )));
}

fn over_window_stop(phase: Option<AssistantPhase>, text: &str) -> ScriptedResponse {
    let mut answer =
        ConversationResponse::with_items(vec![ConversationItem::assistant_with_phase(
            text,
            vec![],
            phase,
        )]);
    answer.stop_reason = Some(StopReason::Stop);
    answer.usage = Some(TokenUsage {
        input_tokens: Some(71_359),
        output_tokens: Some(105),
        total_tokens: Some(71_464),
        cached_input_tokens: Some(57_664),
        completeness: UsageCompleteness::Complete,
        ..Default::default()
    });
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: answer,
    }])
}

#[tokio::test]
async fn final_stop_over_window_waits_for_the_next_real_request() {
    for (phase, implicit, streamed) in [
        (None, false, false),
        (Some(AssistantPhase::FinalAnswer), false, false),
        (None, true, true),
        (None, true, false),
        (Some(AssistantPhase::FinalAnswer), true, false),
    ] {
        let mut first = over_window_stop(phase, "Tulip-729, 37 seconds");
        if implicit {
            // A clean [DONE] or message_stop need not include a finish reason.
            let ScriptedResponse::Events(events) = &mut first else {
                unreachable!()
            };
            let [SamplingEvent::Completed { response, .. }] = events.as_mut_slice() else {
                unreachable!()
            };
            response.stop_reason = None;
            if streamed {
                events.insert(
                    0,
                    SamplingEvent::StreamStarted {
                        request_id: String::new(),
                    },
                );
            }
        }
        let (handle, probe, chat) = spawn_session_with_chat_context(
            vec![
                first,
                completed_compact_summary("deferred compact"),
                completed_text("next answer"),
            ],
            56_000,
        )
        .await;
        seed_user_turns(&chat, 3).await;
        let outcome = prompt_and_wait(&handle, "answer", "recall").await;
        assert_eq!(
            outcome,
            TurnOutcome::Completed {
                final_text: "Tulip-729, 37 seconds".into()
            }
        );
        assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
        assert_eq!(summarizer_submit_count(&probe), 0);
        let items = chat.items().await.unwrap();
        assert!(items.iter().any(
            |item| matches!(item, ConversationItem::Assistant(a) if a.content.contains("Tulip-729"))
        ));
        assert!(chat::retained_compaction_summary(&items).is_none());
        assert_eq!(
            prompt_and_wait(&handle, "next", "go on").await,
            TurnOutcome::Completed {
                final_text: "next answer".into()
            }
        );
        assert_eq!(summarizer_submit_count(&probe), 1);
        assert_eq!(probe.submits.load(Ordering::SeqCst), 3);
        let requests = probe.captured_requests();
        assert!(requests[1].tools.is_empty());
        assert!(requests[1]
            .items
            .iter()
            .any(|i| matches!(i, ConversationItem::User(u) if u.content.starts_with("go on\n"))));
        handle.shutdown().await.unwrap();
    }
}

fn deferred_session(
    chat: &ChatStateHandle,
    provider: &str,
    images: bool,
    window: u64,
    scripts: Vec<ScriptedResponse>,
) -> (SessionHandle, ScriptedProbe) {
    deferred_session_with_limit(chat, provider, images, window, scripts, None)
}

fn deferred_session_with_limit(
    chat: &ChatStateHandle,
    provider: &str,
    images: bool,
    window: u64,
    scripts: Vec<ScriptedResponse>,
    max_turns: Option<u32>,
) -> (SessionHandle, ScriptedProbe) {
    let (sampler, probe) = scripted_handle_with_limits(scripts, window, 8192);
    let scope = ProviderScope::new(ApiBackend::Responses, provider, "model");
    let mut endpoint = sampler.current_endpoint();
    endpoint.api_backend = scope.backend;
    endpoint.model.clone_from(&scope.model);
    endpoint.accepts_images = images;
    sampler
        .update_endpoint_scoped(endpoint, scope.clone())
        .unwrap();
    let handle = AgentHost::new_session_with_handles_and_max_turns(
        chat.path().parent().unwrap().to_path_buf(),
        sampler,
        chat.clone(),
        Arc::new(AtomicPermission::deny_by_default()),
        SessionWiring::new(scope),
        max_turns,
    );
    (handle, probe)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn measured_tool_input_overflow_fits_before_continuing_the_same_turn() {
    for (api, images, stop) in [
        (ApiBackend::Responses, true, Some(StopReason::ToolCalls)),
        (ApiBackend::ChatCompletions, false, Some(StopReason::Stop)),
        (ApiBackend::Messages, false, None),
    ] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("README"),
            "evidence after the oversized request",
        )
        .unwrap();
        let chat = ChatStateHandle::spawn(dir.path().join("tool.jsonl"), "sys".into())
            .await
            .unwrap();
        seed_user_turns(&chat, 3).await;
        let scripts = vec![
            completed_with_stop_usage(
                "",
                vec![tool_call("read", "read_file", r#"{"file_path":"README"}"#)],
                stop,
                Some(58_154),
                Some(58),
                Some(44_608),
                Some(58_212),
            ),
            completed_compact_summary("fitted handoff"),
            completed_text("answer"),
        ];
        let (sampler, probe) = scripted_handle_with_limits(scripts, 56_000, 8192);
        let scope = ProviderScope::new(api, "local", "model");
        let mut ep = sampler.current_endpoint();
        ep.api_backend = api;
        ep.model.clone_from(&scope.model);
        ep.accepts_images = images;
        sampler.update_endpoint_scoped(ep, scope.clone()).unwrap();
        let h = AgentHost::new_session_with_handles(
            dir.path().into(),
            sampler,
            chat.clone(),
            Arc::new(AtomicPermission::deny_by_default()),
            SessionWiring::new(scope),
        );
        assert_eq!(
            prompt_and_wait(&h, "task", "read the file").await,
            TurnOutcome::Completed {
                final_text: "answer".into()
            }
        );
        let sent = probe.captured_requests();
        assert_eq!(sent.len(), 3, "{api:?}");
        assert!(sent[1].tools.is_empty());
        assert_eq!(sent[1].tool_choice, ToolChoice::None);
        assert!(sent[1].items.iter().any(|r| matches!(r,ConversationItem::User(u) if u.content.contains("evidence after the oversized request"))));
        assert!(!sent[0].tools.is_empty());
        assert_eq!(sent[0].tools, sent[2].tools);
        assert!(chat
            .usage_snapshot()
            .await
            .unwrap()
            .deferred_overflow
            .is_none());
        h.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deferred_overflow_after_last_permitted_tool_waits_for_the_next_prompt() {
    for (images, input, total, expect) in [
        (false, Some(84_332), 84_397, true),
        (true, Some(84_332), 84_397, true),
        (false, Some(55_999), 56_064, false),
        (false, None, 84_397, false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        std::fs::write(dir.path().join("README"), "last read").unwrap();
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        seed_user_turns(&chat, 3).await;
        let tool = completed_with_stop_usage(
            "",
            vec![tool_call("last", "read_file", r#"{"file_path":"README"}"#)],
            Some(StopReason::ToolCalls),
            input,
            Some(65),
            None,
            Some(total),
        );
        let (h, probe) =
            deferred_session_with_limit(&chat, "local", images, 56_000, vec![tool], Some(1));
        assert_eq!(
            prompt_and_wait(&h, "last", "read").await,
            TurnOutcome::MaxTurnsReached { limit: 1 }
        );
        assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
        assert!(chat.items().await.unwrap().iter().any(|r| matches!(r,
            ConversationItem::ToolResult(t) if t.ok == Some(true) && t.content.contains("last read"))));
        h.shutdown().await.unwrap();
        chat.shutdown_history().await.unwrap();

        let restored = ChatStateHandle::load(path, "sys".into()).await.unwrap();
        let mut scripts = vec![];
        if expect {
            scripts.push(completed_compact_summary("after tool limit"));
        }
        scripts.push(completed_text("answer"));
        let (h, p) = deferred_session(&restored, "local", images, 56_000, scripts);
        assert_eq!(
            prompt_and_wait(&h, "next", "recall").await,
            TurnOutcome::Completed {
                final_text: "answer".into()
            }
        );
        assert_eq!(summarizer_submit_count(&p), usize::from(expect));
        let sent = p.captured_requests();
        if expect {
            assert!(sent[0].tools.is_empty());
            assert!(sent[0].items.iter().any(
                |r| matches!(r, ConversationItem::User(u) if u.content.contains("last read"))
            ));
        }
        assert!(!sent.last().unwrap().tools.is_empty());
        h.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deferred_overflow_text_only_checks_before_the_next_sample() {
    let dir = tempfile::tempdir().unwrap();
    let chat = ChatStateHandle::spawn(dir.path().join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    seed_user_turns(&chat, 3).await;
    let (h, p) = deferred_session(
        &chat,
        "local",
        false,
        56_000,
        vec![
            over_window_stop(None, "finished"),
            completed_compact_summary("at next prompt"),
            completed_text("second"),
            completed_text("third"),
        ],
    );
    assert_eq!(
        prompt_and_wait(&h, "a", "one").await,
        TurnOutcome::Completed {
            final_text: "finished".into()
        }
    );
    assert_eq!(p.submits.load(Ordering::SeqCst), 1);
    assert_eq!(
        prompt_and_wait(&h, "b", "two").await,
        TurnOutcome::Completed {
            final_text: "second".into()
        }
    );
    assert_eq!(summarizer_submit_count(&p), 1);
    assert_eq!(
        prompt_and_wait(&h, "c", "three").await,
        TurnOutcome::Completed {
            final_text: "third".into()
        }
    );
    assert_eq!(summarizer_submit_count(&p), 1);
    h.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deferred_overflow_is_scoped_to_the_actual_system_and_tool_schemas() {
    let dir = tempfile::tempdir().unwrap();
    let chat = ChatStateHandle::spawn(dir.path().join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    seed_user_turns(&chat, 3).await;
    let (h, p) = deferred_session(
        &chat,
        "local",
        false,
        56_000,
        vec![over_window_stop(None, "finished"), completed_text("next")],
    );
    assert_eq!(
        prompt_and_wait(&h, "a", "one").await,
        TurnOutcome::Completed {
            final_text: "finished".into()
        }
    );
    let first = p.captured_requests().remove(0);
    let scope = first.provider_scope.clone();
    let mut changed = first.tools.clone();
    changed[0].description.push_str("different schema");
    let projected = chat.build_request(changed, scope.clone()).await.unwrap();
    assert!(projected.ledger.deferred_overflow.is_none());
    assert!(projected.ledger.authoritative_total.is_none());
    let unchanged = chat
        .build_request(first.tools.clone(), scope)
        .await
        .unwrap();
    assert!(unchanged.ledger.deferred_overflow.is_some());
    assert_eq!(unchanged.ledger.authoritative_total, Some(71_464));
    assert!(chat.update_system_prompt("new".into()).await.unwrap());
    assert_eq!(
        prompt_and_wait(&h, "b", "two").await,
        TurnOutcome::Completed {
            final_text: "next".into()
        }
    );
    assert_eq!(summarizer_submit_count(&p), 0);
    assert_eq!(p.submits.load(Ordering::SeqCst), 2);
    h.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deferred_summary_fits_only_a_confirmed_oversized_input() {
    for (input, fitted) in [(Some(71_359), true), (Some(55_990), false), (None, false)] {
        let dir = tempfile::tempdir().unwrap();
        let chat = ChatStateHandle::spawn(dir.path().join("session.jsonl"), "sys".into())
            .await
            .unwrap();
        chat.push_user_message("read the logs".into())
            .await
            .unwrap();
        for n in 1..=7 {
            let id = format!("k{n}");
            chat.push_item(ConversationItem::assistant(
                "",
                vec![ToolCall {
                    id: id.clone(),
                    name: "read_file".into(),
                    arguments: format!(r#"{{"file_path":"case{n}.txt"}}"#),
                }],
            ))
            .await
            .unwrap();
            let body = format!(
                "HEAD-{n} {} MIDDLE-{n} {} TAIL-{n}",
                "1".repeat(5500),
                "2".repeat(5500)
            );
            chat.push_item(ConversationItem::tool_result(id, body))
                .await
                .unwrap();
        }
        let mut answer = ConversationResponse::assistant("correct answer", vec![]);
        answer.stop_reason = Some(StopReason::Stop);
        answer.usage = Some(TokenUsage {
            input_tokens: input,
            output_tokens: Some(105),
            total_tokens: Some(input.unwrap_or(71_359) + 105),
            completeness: UsageCompleteness::Complete,
            ..Default::default()
        });
        let (h, p) = deferred_session(
            &chat,
            "local",
            false,
            56_000,
            vec![
                ScriptedResponse::Events(vec![SamplingEvent::Completed {
                    request_id: String::new(),
                    response: answer,
                }]),
                completed_compact_summary("next prompt"),
                completed_text("next"),
            ],
        );
        assert_eq!(
            prompt_and_wait(&h, "a", "one").await,
            TurnOutcome::Completed {
                final_text: "correct answer".into()
            }
        );
        assert_eq!(p.submits.load(Ordering::SeqCst), 1);
        assert_eq!(
            prompt_and_wait(&h, "b", "two").await,
            TurnOutcome::Completed {
                final_text: "next".into()
            }
        );
        let requests = p.captured_requests();
        assert_eq!(requests.len(), 3);
        let summary = &requests[1];
        assert_eq!(summary.tool_choice, ToolChoice::None);
        assert_eq!(summary.tools.is_empty(), fitted, "reported input {input:?}");
        let text = summary
            .items
            .iter()
            .filter_map(|item| match item {
                ConversationItem::User(u) => Some(u.content.as_str()),
                ConversationItem::ToolResult(t) => Some(t.content.as_str()),
                _ => None,
            })
            .collect::<String>();
        for n in 1..=7 {
            assert!(text.contains(&format!("HEAD-{n}")));
            assert!(text.contains(&format!("TAIL-{n}")));
            assert_eq!(text.contains(&format!("MIDDLE-{n}")), !fitted);
        }
        assert!(!requests[2].tools.is_empty());
        h.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_compact_honors_deferred_pressure_even_with_short_plain_history() {
    let dir = tempfile::tempdir().unwrap();
    let chat = ChatStateHandle::spawn(dir.path().join("sample.jsonl"), "sys".into())
        .await
        .unwrap();
    let (h, probe) = deferred_session(
        &chat,
        "local",
        false,
        56_000,
        vec![
            over_window_stop(None, "finished"),
            completed_compact_summary("under pressure"),
        ],
    );
    assert_eq!(
        prompt_and_wait(&h, "a", "one").await,
        TurnOutcome::Completed {
            final_text: "finished".into()
        }
    );
    assert!(chat
        .usage_snapshot()
        .await
        .unwrap()
        .deferred_overflow
        .is_some());
    assert_eq!(compact_and_wait(&h).await, Ok(true));
    assert_eq!(summarizer_submit_count(&probe), 1);
    assert!(chat
        .usage_snapshot()
        .await
        .unwrap()
        .deferred_overflow
        .is_none());
    h.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deferred_overflow_without_eligible_history_does_not_recommend_compacting_again() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("empty.jsonl");
    let empty = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    let count = empty.items().await.unwrap().len() as u64;
    empty.shutdown_history().await.unwrap();

    // Exercise the defensive branch with a matching usage sidecar but no
    // prior assistant row. A normal completion persists both atomically.
    let source = ChatStateHandle::spawn(dir.path().join("source.jsonl"), "sys".into())
        .await
        .unwrap();
    let (h, _) = deferred_session(
        &source,
        "local",
        false,
        56_000,
        vec![over_window_stop(None, "finished")],
    );
    assert!(matches!(
        prompt_and_wait(&h, "a", "one").await,
        TurnOutcome::Completed { .. }
    ));
    let mut ledger = source.usage_snapshot().await.unwrap();
    h.shutdown().await.unwrap();
    ledger.usage_anchor_item_count = count;
    chat::usage::write_meta_atomic(
        &chat::usage::meta_path_for(&path),
        &chat::usage::SessionMeta::new(1, count, ledger),
    )
    .unwrap();
    let chat = ChatStateHandle::load(path, "sys".into()).await.unwrap();
    let (h, probe) = deferred_session(&chat, "local", false, 56_000, vec![]);
    let outcome = prompt_and_wait(&h, "b", "next").await;
    assert!(
        matches!(&outcome, TurnOutcome::Error { message }
        if message.contains("no eligible history") && !message.contains("Compact the session")),
        "{outcome:?}"
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 0);
    assert!(chat
        .usage_snapshot()
        .await
        .unwrap()
        .deferred_overflow
        .is_some());
    h.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_deferred_compaction_does_not_send_known_oversize_history() {
    let dir = tempfile::tempdir().unwrap();
    let chat = ChatStateHandle::spawn(dir.path().join("sample.jsonl"), "sys".into())
        .await
        .unwrap();
    seed_user_turns(&chat, 3).await;
    let (h, p) = deferred_session(
        &chat,
        "local",
        false,
        56_000,
        vec![
            over_window_stop(None, "finished"),
            completed_text("short"),
            completed_text("short"),
            completed_text("short"),
            completed_compact_summary("next retry"),
            completed_text("next"),
        ],
    );
    assert!(matches!(
        prompt_and_wait(&h, "a", "one").await,
        TurnOutcome::Completed { .. }
    ));
    // This integration target uses two real three-second retry delays.
    let failure = timeout(
        Duration::from_secs(15),
        send_prompt(&h, "b", "two", FollowUpRoute::Queue),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        matches!(failure, TurnOutcome::Error { ref message }
        if message.contains("invalid or insufficient summary")),
        "{failure:?}"
    );
    assert_eq!(summarizer_submit_count(&p), 3);
    assert_eq!(p.submits.load(Ordering::SeqCst), 4);
    let items = chat.items().await.unwrap();
    assert!(items
        .iter()
        .any(|item| matches!(item,ConversationItem::Assistant(a) if a.content=="finished")));
    assert!(chat
        .usage_snapshot()
        .await
        .unwrap()
        .deferred_overflow
        .is_some());
    assert_eq!(
        prompt_and_wait(&h, "c", "retry").await,
        TurnOutcome::Completed {
            final_text: "next".into()
        }
    );
    assert!(chat
        .usage_snapshot()
        .await
        .unwrap()
        .deferred_overflow
        .is_none());
    h.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_deferred_compaction_retries_on_restart_without_losing_the_answer() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    seed_user_turns(&chat, 3).await;
    let started = Arc::new(Notify::new());
    let (h, p) = deferred_session(
        &chat,
        "local",
        false,
        56_000,
        vec![
            over_window_stop(None, "keep me"),
            gated_until_cancel(started.clone()),
        ],
    );
    assert_eq!(
        prompt_and_wait(&h, "a", "first").await,
        TurnOutcome::Completed {
            final_text: "keep me".into()
        }
    );
    let pending = chat
        .usage_snapshot()
        .await
        .unwrap()
        .deferred_overflow
        .unwrap();
    let reply = send_prompt(&h, "b", "interrupt", FollowUpRoute::Queue);
    timeout(Duration::from_secs(5), started.notified())
        .await
        .unwrap();
    let (respond_to, ack) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: false,
        respond_to,
    });
    assert_eq!(
        timeout(Duration::from_secs(5), reply)
            .await
            .unwrap()
            .unwrap(),
        TurnOutcome::Cancelled
    );
    timeout(Duration::from_secs(5), ack).await.unwrap().unwrap();
    assert_eq!(p.submits.load(Ordering::SeqCst), 2);
    assert_eq!(summarizer_submit_count(&p), 1);
    h.shutdown().await.unwrap();
    chat.shutdown_history().await.unwrap();
    let restored = ChatStateHandle::load(path, "sys".into()).await.unwrap();
    assert_eq!(
        restored.usage_snapshot().await.unwrap().deferred_overflow,
        Some(pending)
    );
    let items = restored.items().await.unwrap();
    assert!(items
        .iter()
        .any(|r| matches!(r,ConversationItem::Assistant(a) if a.content=="keep me")));
    assert!(items
        .iter()
        .any(|r| matches!(r, ConversationItem::TurnAborted(_))));
    assert!(chat::retained_compaction_summary(&items).is_none());
    let (h, p) = deferred_session(
        &restored,
        "local",
        false,
        56_000,
        vec![
            completed_compact_summary("after cancellation"),
            completed_text("next"),
        ],
    );
    assert_eq!(
        prompt_and_wait(&h, "c", "retry").await,
        TurnOutcome::Completed {
            final_text: "next".into()
        }
    );
    assert_eq!(p.captured_requests()[0].tool_choice, ToolChoice::None);
    assert_eq!(p.submits.load(Ordering::SeqCst), 2);
    assert!(restored
        .usage_snapshot()
        .await
        .unwrap()
        .deferred_overflow
        .is_none());
    h.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deferred_overflow_survives_restart_only_under_matching_projection() {
    for (first_images, provider, images, window, expected) in [
        (false, "local", false, 56_000, 1),
        (true, "local", true, 56_000, 1),
        (true, "local", false, 56_000, 0),
        (false, "other", false, 56_000, 0),
        (true, "local", true, 128_000, 0),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        seed_user_turns(&chat, 3).await;
        let (h, p) = deferred_session(
            &chat,
            "local",
            first_images,
            56_000,
            vec![over_window_stop(None, "finished")],
        );
        assert_eq!(
            prompt_and_wait(&h, "a", "one").await,
            TurnOutcome::Completed {
                final_text: "finished".into()
            }
        );
        assert_eq!(p.submits.load(Ordering::SeqCst), 1);
        h.shutdown().await.unwrap();
        chat.shutdown_history().await.unwrap();
        let restored = ChatStateHandle::load(path, "sys".into()).await.unwrap();
        let mut scripts = vec![];
        if expected == 1 {
            scripts.push(completed_compact_summary("after reload"));
        }
        scripts.push(completed_text("next"));
        let (h, p) = deferred_session(&restored, provider, images, window, scripts);
        let result = prompt_and_wait(&h, "b", "two").await;
        assert_eq!(
            summarizer_submit_count(&p),
            expected,
            "{first_images} {provider} {images} {window}"
        );
        assert_eq!(
            result,
            TurnOutcome::Completed {
                final_text: "next".into()
            }
        );
        h.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn incomplete_stop_over_window_still_recovers() {
    for (phase, text) in [
        (Some(AssistantPhase::Commentary), "working"),
        (Some(AssistantPhase::PartialAnswer), "partial"),
        (Some(AssistantPhase::FinalAnswer), "  "),
    ] {
        let (handle, probe, chat) = spawn_session_with_chat_context(
            vec![
                over_window_stop(phase, text),
                completed_compact_summary("recover incomplete answer"),
                completed_text("recovered"),
            ],
            56_000,
        )
        .await;
        seed_user_turns(&chat, 3).await;
        assert_eq!(
            prompt_and_wait(&handle, "incomplete", "recall").await,
            TurnOutcome::Completed {
                final_text: "recovered".into()
            }
        );
        assert_eq!(summarizer_submit_count(&probe), 1);
        assert_eq!(probe.submits.load(Ordering::SeqCst), 3);
        handle.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_only_non_final_stop_over_window_recovers_before_ending_the_turn() {
    for (phase, text) in [
        (Some(AssistantPhase::Commentary), "working"),
        (Some(AssistantPhase::PartialAnswer), "partial"),
        (Some(AssistantPhase::FinalAnswer), "  "),
        (None, "<tool_call>"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let chat = ChatStateHandle::spawn(dir.path().join("session.jsonl"), "sys".into())
            .await
            .unwrap();
        seed_user_turns(&chat, 3).await;
        let (h, p) = deferred_session(
            &chat,
            "local",
            false,
            56_000,
            vec![
                over_window_stop(phase, text),
                completed_compact_summary("recover in this turn"),
                completed_text("recovered"),
            ],
        );
        assert_eq!(
            prompt_and_wait(&h, "incomplete", "question").await,
            TurnOutcome::Completed {
                final_text: "recovered".into()
            }
        );
        let requests = p.captured_requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[1].tool_choice, ToolChoice::None);
        assert!(requests[1].tools.is_empty());
        assert!(chat
            .usage_snapshot()
            .await
            .unwrap()
            .deferred_overflow
            .is_none());
        h.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn mixed_phase_over_window_uses_only_a_finished_answer() {
    let row = |text: &str, phase| ConversationItem::assistant_with_phase(text, vec![], phase);
    for (items, expected, submissions) in [
        (
            vec![
                row("draft", Some(AssistantPhase::PartialAnswer)),
                row("only final", Some(AssistantPhase::FinalAnswer)),
            ],
            "only final",
            1,
        ),
        (
            vec![
                row("working", None),
                row("unfinished", Some(AssistantPhase::PartialAnswer)),
            ],
            "recovered",
            3,
        ),
        (
            vec![
                row("working", None),
                row("unfinished", Some(AssistantPhase::Other("planning".into()))),
            ],
            "recovered",
            3,
        ),
        (
            vec![
                row("preview", None),
                row("only final", Some(AssistantPhase::FinalAnswer)),
            ],
            "only final",
            1,
        ),
        (
            vec![row(
                "only final",
                Some(AssistantPhase::Other("future".into())),
            )],
            "only final",
            1,
        ),
        (
            vec![
                row("draft", Some(AssistantPhase::Other("planning".into()))),
                row("only final", None),
            ],
            "only final",
            1,
        ),
        (
            vec![
                row("only final", Some(AssistantPhase::FinalAnswer)),
                row("side channel", Some(AssistantPhase::Other("extra".into()))),
            ],
            "only final",
            1,
        ),
        (
            vec![
                row("   ", None),
                row(
                    "unknown answer",
                    Some(AssistantPhase::Other("future".into())),
                ),
            ],
            "unknown answer",
            1,
        ),
        (vec![row("<tool_call>", None)], "recovered", 3),
        (
            vec![row(r#"<tool_call>{"name":"read_file""#, None)],
            "recovered",
            3,
        ),
        (
            vec![row("<tool_call> is an opening tag.", None)],
            "<tool_call> is an opening tag.",
            1,
        ),
        (
            vec![row("A literal `<tool_call>` in documentation.", None)],
            "A literal `<tool_call>` in documentation.",
            1,
        ),
    ] {
        let mut first = over_window_stop(None, "ignored");
        let ScriptedResponse::Events(ref mut events) = first else {
            unreachable!()
        };
        let SamplingEvent::Completed { response, .. } = &mut events[0] else {
            unreachable!()
        };
        response.items = items;
        let (handle, probe, chat) = spawn_session_with_chat_context(
            vec![
                first,
                completed_compact_summary("retry"),
                completed_text("recovered"),
            ],
            56_000,
        )
        .await;
        seed_user_turns(&chat, 3).await;
        assert_eq!(
            prompt_and_wait(&handle, "mixed", "go").await,
            TurnOutcome::Completed {
                final_text: expected.into()
            }
        );
        assert_eq!(probe.submits.load(Ordering::SeqCst), submissions);
        handle.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn complete_over_window_without_tools_hard_compacts_and_resamples() {
    let (handle, _probe, chat) = spawn_session_with_chat_context(
        vec![
            completed_text_with_usage("<tool_call>", 6000),
            completed_compact_summary("over-complete"),
            completed_text("recovered"),
        ],
        COMPACT_TEST_WINDOW,
    )
    .await;
    // Only the reported usage should overflow, not the first request.
    seed_user_turns_with(&chat, 2, &"x".repeat(400)).await;
    let outcome = prompt_and_wait(&handle, "over-complete", "go").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "recovered".into()
        }
    );
    let items = chat.items().await.unwrap();
    assert!(items.iter().any(|item| matches!(
        item,
        ConversationItem::SystemReminder(reminder)
            if reminder.content.contains("over-complete")
    )));
}

#[tokio::test]
async fn complete_conservative_over_window_keeps_valid_text() {
    let text = "完".repeat(700);
    // Pre-response occupancy includes tool schemas + seed turns; auto-compact is
    // 85% of the window, and the post-response check uses the ledger, not the
    // conservative CJK estimate (about 4800+). Keep ledger under 85% while the
    // conservative estimate stays above the window so a valid completion is kept.
    let (handle, probe, chat) = spawn_session_with_chat_context(
        vec![
            completed_text(&text),
            completed_compact_summary("should-not-compact"),
            completed_text("resampled"),
        ],
        5000,
    )
    .await;
    seed_user_turns_with(&chat, 2, &"x".repeat(400)).await;
    let outcome = prompt_and_wait(&handle, "keep-complete", "go").await;
    assert_eq!(outcome, TurnOutcome::Completed { final_text: text });
    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn compact_sample_failure_leaves_history_and_fails_overflow() {
    let (h, _, chat) = spawn_session_with_chat(
        (0..6)
            .map(|_| {
                ScriptedResponse::Events(vec![SamplingEvent::Error {
                    request_id: String::new(),
                    error: context_overflow_error(),
                }])
            })
            .collect(),
    )
    .await;
    seed_user_turns(&chat, 5).await;
    let outcome = prompt_and_wait(&h, "p1", "go").await;
    assert!(
        matches!(outcome, TurnOutcome::Error { .. }),
        "overflow compact failure must return the original error, got {outcome:?}"
    );
    let items = chat.items().await.unwrap();
    assert!(!items.iter().any(|item| matches!(
        item,
        ConversationItem::SystemReminder(r)
            if r.content == "Earlier turns were dropped after a context overflow."
    )));
    assert!(!items.iter().any(|item| matches!(
        item,
        ConversationItem::SystemReminder(r) if r.content.starts_with(CONTINUATION_PREFIX)
    )));
}

#[tokio::test]
async fn manual_compact_serializes_prompt_behind_history_rewrite() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (h, probe, chat) = spawn_session_with_chat(vec![
        ScriptedResponse::Gated {
            started: started.clone(),
            release: release.clone(),
            events: vec![
                SamplingEvent::TextDelta {
                    request_id: String::new(),
                    text: "sum".into(),
                },
                SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::assistant(compacted_summary("sum"), vec![]),
                },
            ],
        },
        completed_text("after compact"),
    ])
    .await;
    chat.push_user_message("prior discussion ".repeat(40))
        .await
        .unwrap();
    seed_user_turns(&chat, 5).await;
    let mut ev = h.subscribe().unwrap();

    let (compact_tx, mut compact_rx) = oneshot::channel();
    h.send(SessionCommand::Compact {
        focus: None,
        respond_to: compact_tx,
    });
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("compact sampling should start");

    let (prompt_tx, mut prompt_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "after-compact".into(),
        text: "go".into(),
        route: FollowUpRoute::Queue,
        respond_to: prompt_tx,
        image_spans: Vec::new(),
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
    assert!(matches!(
        compact_rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert!(matches!(
        prompt_rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));

    release.notify_one();
    let compacted = timeout(Duration::from_secs(2), compact_rx)
        .await
        .expect("compact oneshot timed out")
        .unwrap();
    assert_eq!(compacted, Ok(true));
    let skeleton = chat.items().await.unwrap();
    assert!(skeleton
        .iter()
        .any(|i| matches!(i, ConversationItem::User(u) if u.content == "u5")));
    assert!(skeleton.iter().any(|i| matches!(
        i,
        ConversationItem::SystemReminder(r)
            if r.content.contains(CONTINUATION_PREFIX) && r.content.contains("sum")
    )));
    assert!(skeleton
        .iter()
        .any(|i| matches!(i, ConversationItem::Assistant(a) if a.content == "a5")));
    assert!(!skeleton
        .iter()
        .any(|i| matches!(i, ConversationItem::Assistant(a) if a.content == "a1")));
    assert!(!skeleton
        .iter()
        .any(|i| matches!(i, ConversationItem::ToolResult(_))));
    let outcome = timeout(Duration::from_secs(5), prompt_rx)
        .await
        .expect("prompt oneshot timed out")
        .unwrap();
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "after compact".into()
        }
    );
    let events = recv_until_ended(&mut ev).await;
    assert!(
        !events.iter().any(|event| match event {
            SessionEvent::TextDelta { text } => text.contains("sum"),
            _ => false,
        }),
        "manual compact sampling must not emit session deltas: {events:?}"
    );
    let items = chat.items().await.unwrap();
    assert!(items.iter().any(|i| matches!(
        i,
        ConversationItem::SystemReminder(r)
            if r.content.contains(CONTINUATION_PREFIX) && r.content.contains("sum")
    )));
    assert!(items
        .iter()
        .any(|i| matches!(i, ConversationItem::User(u) if u.content == "go")));
    assert!(items
        .iter()
        .any(|i| matches!(i, ConversationItem::Assistant(a) if a.content == "after compact")));
}

#[tokio::test]
async fn manual_compact_one_user_with_tools_replaces_history() {
    let (h, _, chat) = spawn_session_with_chat(vec![completed_compact_summary("sum")]).await;
    chat.push_indexed_user_message("only".into(), 1)
        .await
        .unwrap();
    chat.push_assistant(AssistantItem {
        content: String::new(),
        tool_calls: vec![tool_call("c1", "bash", "{}")],
        created_at: None,
        display: None,
        phase: None,
        responses_tool_ids_paired: None,
    })
    .await
    .unwrap();
    chat.push_item(ConversationItem::tool_result("c1", "out"))
        .await
        .unwrap();
    let (tx, rx) = oneshot::channel();
    h.send(SessionCommand::Compact {
        focus: None,
        respond_to: tx,
    });
    let compacted = timeout(Duration::from_secs(2), rx)
        .await
        .expect("compact oneshot timed out")
        .unwrap();
    assert_eq!(compacted, Ok(true));
    let items = chat.items().await.unwrap();
    assert!(items[1].is_environment_context());
    assert!(matches!(
        &items[2],
        ConversationItem::User(u) if u.content == "only" && u.prompt_index == Some(1)
    ));
    assert!(items.iter().any(|item| matches!(
        item,
        ConversationItem::Assistant(a) if a.tool_calls.iter().any(|call| call.id == "c1")
    )));
    assert!(items.iter().any(|item| matches!(
        item,
        ConversationItem::ToolResult(result) if result.tool_call_id == "c1"
    )));
}

#[tokio::test]
async fn fit_shrinks_working_tail_when_assembled_exceeds_window() {
    const TOOL_PAYLOAD: usize = 20_000;
    let (h, _, chat) = spawn_session_with_chat_context(
        vec![completed_compact_summary("sum")],
        COMPACT_TEST_WINDOW,
    )
    .await;
    chat.push_indexed_user_message("only".into(), 1)
        .await
        .unwrap();
    chat.push_assistant(AssistantItem {
        content: String::new(),
        tool_calls: vec![tool_call("c1", "bash", "{}")],
        created_at: None,
        display: None,
        phase: None,
        responses_tool_ids_paired: None,
    })
    .await
    .unwrap();
    chat.push_item(ConversationItem::tool_result(
        "c1",
        "x".repeat(TOOL_PAYLOAD),
    ))
    .await
    .unwrap();
    let (tx, rx) = oneshot::channel();
    h.send(SessionCommand::Compact {
        focus: None,
        respond_to: tx,
    });
    let compacted = timeout(Duration::from_secs(2), rx)
        .await
        .expect("compact oneshot timed out")
        .unwrap();
    assert_eq!(compacted, Ok(true));

    let items = chat.items().await.unwrap();
    assert!(items.iter().any(|item| matches!(
        item,
        ConversationItem::User(u) if u.content == "only" && u.prompt_index == Some(1)
    )));
    assert!(items.iter().any(|item| matches!(
        item,
        ConversationItem::SystemReminder(r)
            if r.content.contains(CONTINUATION_PREFIX) && r.content.contains("sum")
    )));
    let live_tool = items.iter().find_map(|item| match item {
        ConversationItem::ToolResult(result) if result.tool_call_id == "c1" => {
            Some(result.content.as_str())
        }
        _ => None,
    });
    let has_truncated_marker = items.iter().any(|item| {
        let text = match item {
            ConversationItem::ToolResult(result) => result.content.as_str(),
            ConversationItem::Assistant(assistant) => assistant.content.as_str(),
            _ => return false,
        };
        text.contains("[... truncated ") && text.contains(" bytes ...]")
    });
    assert!(
        has_truncated_marker || live_tool.is_some_and(|content| content.len() < TOOL_PAYLOAD),
        "fitted tail must be thinner than the 16k assembled tail: {items:?}"
    );

    let rewind = chat.rewind_history().await.unwrap();
    let originals = rewind
        .iter()
        .filter_map(|item| match item {
            ConversationItem::ToolResult(r) if r.tool_call_id == "c1" => Some(r.content.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(originals, ["x".repeat(TOOL_PAYLOAD)]);
    assert!(
        rewind.iter().any(|item| matches!(
            item,
            ConversationItem::Assistant(a) if a.tool_calls.iter().any(|call| call.id == "c1")
        )),
        "fit must not rewrite rewind sidecar Assistant: {rewind:?}"
    );
    assert!(
        rewind.iter().any(|item| matches!(
            item,
            ConversationItem::ToolResult(result) if result.tool_call_id == "c1"
        )),
        "fit must not rewrite rewind sidecar ToolResult: {rewind:?}"
    );
}

#[tokio::test]
async fn compact_skips_verbatim_sample_when_estimate_exceeds_window() {
    let (handle, probe, chat) =
        spawn_session_with_chat_context(vec![completed_compact_summary("should-not-need-413")], 64)
            .await;
    chat.push_indexed_user_message("only".into(), 1)
        .await
        .unwrap();
    chat.push_assistant(AssistantItem {
        content: String::new(),
        tool_calls: vec![tool_call("c1", "bash", "{}")],
        created_at: None,
        display: None,
        phase: None,
        responses_tool_ids_paired: None,
    })
    .await
    .unwrap();
    chat.push_item(ConversationItem::tool_result("c1", "out"))
        .await
        .unwrap();
    let live_len = chat.items().await.unwrap().len();

    let result = compact_and_wait(&handle).await;
    let compact = compact_requests(&probe);
    match compact.first() {
        None => {
            assert!(
                result.is_err(),
                "skip-all Size must fail compact, got {result:?}"
            );
            assert_eq!(
                probe.submits.load(Ordering::SeqCst),
                0,
                "do not sample Verbatim when the whole compact request exceeds the window"
            );
        }
        Some(first) => {
            assert_degraded_compact_request(first);
            assert!(
                first.items.len() < live_len,
                "first compact submit must already be fitted or lossy (item count {} vs live {}), not full Verbatim",
                first.items.len(),
                live_len
            );
        }
    }
}

#[tokio::test]
async fn compact_overflow_steps_verbatim_to_fitted() {
    let (handle, probe, chat) = spawn_session_with_chat_context(
        vec![overflow_response(), completed_compact_summary("fitted")],
        40_000,
    )
    .await;
    chat.push_user_message("first".into()).await.unwrap();
    chat.push_assistant(AssistantItem {
        content: String::new(),
        tool_calls: vec![tool_call("c-old", "bash", "{}")],
        created_at: None,
        display: None,
        phase: None,
        responses_tool_ids_paired: None,
    })
    .await
    .unwrap();
    chat.push_item(ConversationItem::tool_result("c-old", "OLD".repeat(10_000)))
        .await
        .unwrap();
    chat.push_user_message("second".into()).await.unwrap();
    chat.push_assistant(AssistantItem {
        content: String::new(),
        tool_calls: vec![tool_call("c-keep", "bash", "{}")],
        created_at: None,
        display: None,
        phase: None,
        responses_tool_ids_paired: None,
    })
    .await
    .unwrap();
    chat.push_item(ConversationItem::tool_result("c-keep", "KEEP_RESULT"))
        .await
        .unwrap();

    assert_eq!(compact_and_wait(&handle).await, Ok(true));
    let compact = compact_requests(&probe);
    assert!(
        compact.len() >= 2,
        "413 on Verbatim must demote and sample Fitted, got {} compact submits",
        compact.len()
    );
    assert_verbatim_compact_request(&compact[0]);
    assert_degraded_compact_request(&compact[1]);
    assert!(
        compact[0]
            .items
            .iter()
            .any(|item| matches!(item, ConversationItem::ToolResult(_))),
        "Verbatim compact request must keep a standalone ToolResult item: {:?}",
        compact[0].items
    );
    assert!(
        compact[1].items.len() < compact[0].items.len(),
        "Fitted compact request must be shorter ({} vs {} items)",
        compact[1].items.len(),
        compact[0].items.len()
    );
    assert!(
        !compact[1]
            .items
            .iter()
            .any(|item| matches!(item, ConversationItem::ToolResult(_))),
        "Fitted compact request must project ToolResult to plain text: {:?}",
        compact[1].items
    );
    assert!(
        compact[1].items.iter().any(|item| match item {
            ConversationItem::User(u) => u.content.contains("KEEP_RESULT"),
            _ => false,
        }),
        "Fitted compact request must preserve KEEP_RESULT text in a plain user message: {:?}",
        compact[1].items
    );
}

#[tokio::test]
async fn compact_response_with_tool_calls_is_not_executed() {
    let marker = "compact-should-not-run";
    let (handle, probe, chat, cwd) = spawn_session_with_chat_context_perm(
        vec![
            completed_with_calls(
                "",
                vec![tool_call(
                    "c-bash",
                    "bash",
                    &format!(
                        r#"{{"command":"touch {marker}","description":"must not run during compact"}}"#
                    ),
                )],
            ),
            completed_compact_summary("sum"),
        ],
        256_000,
        Arc::new(AtomicPermission::allow_all()),
    )
    .await;
    chat.push_indexed_user_message("only".into(), 1)
        .await
        .unwrap();
    chat.push_assistant(AssistantItem {
        content: String::new(),
        tool_calls: vec![tool_call("c1", "bash", "{}")],
        created_at: None,
        display: None,
        phase: None,
        responses_tool_ids_paired: None,
    })
    .await
    .unwrap();
    chat.push_item(ConversationItem::tool_result("c1", "out"))
        .await
        .unwrap();

    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Compact {
        focus: None,
        respond_to: tx,
    });
    let compacted = timeout(Duration::from_secs(10), rx)
        .await
        .expect("compact oneshot timed out")
        .unwrap();
    assert_eq!(compacted, Ok(true));
    assert!(
        !cwd.join(marker).exists(),
        "summarizer tool_calls must not be executed"
    );
    let items = chat.items().await.unwrap();
    assert!(
        !items.iter().any(|item| matches!(
            item,
            ConversationItem::ToolResult(result) if result.tool_call_id == "c-bash"
        )),
        "tool_calls compact response must not write a history stub: {items:?}"
    );
    let compact = compact_requests(&probe);
    assert!(
        compact.len() >= 2,
        "tool_calls-only response must be a transient retry, got {} compact submits",
        compact.len()
    );
    for request in &compact {
        assert_verbatim_compact_request(request);
    }
}

#[tokio::test]
async fn manual_compact_with_focus_succeeds_and_writes_continuation() {
    let (h, _, chat) = spawn_session_with_chat(vec![completed_compact_summary("sum")]).await;
    seed_user_turns(&chat, 1).await;
    let (compact_tx, compact_rx) = oneshot::channel();
    h.send(SessionCommand::Compact {
        focus: Some("关注 auth".into()),
        respond_to: compact_tx,
    });
    let compacted = timeout(Duration::from_secs(2), compact_rx)
        .await
        .expect("compact oneshot timed out")
        .unwrap();
    assert_eq!(compacted, Ok(true));
    let items = chat.items().await.unwrap();
    assert!(items.iter().any(|i| matches!(
        i,
        ConversationItem::SystemReminder(r) if r.content.contains(CONTINUATION_PREFIX)
    )));
}

#[tokio::test]
async fn manual_compact_skips_short_plain_history_without_sampling_or_rewriting() {
    let (h, probe, chat) =
        spawn_session_with_chat(vec![completed_compact_summary("boundary")]).await;
    chat.push_user_message("问".into()).await.unwrap();
    chat.push_item(ConversationItem::assistant("答".repeat(498), vec![]))
        .await
        .unwrap();
    let before = chat.items().await.unwrap();
    let mut events = h.subscribe().unwrap();
    assert_eq!(compact_and_wait(&h).await, Ok(false));
    assert_eq!(probe.submits.load(Ordering::SeqCst), 0);
    assert_eq!(chat.items().await.unwrap(), before);
    while let Ok(event) = events.try_recv() {
        assert!(!matches!(
            event,
            SessionEvent::CompactionStarted { .. } | SessionEvent::CompactionCompleted { .. }
        ));
    }
    chat.push_user_message("追".into()).await.unwrap();
    assert_eq!(compact_and_wait(&h).await, Ok(true));
    assert_eq!(summarizer_submit_count(&probe), 1);
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn manual_compact_user_without_assistant_is_nothing_to_compact() {
    let (h, _, chat) = spawn_session_with_chat(vec![completed_text("unused")]).await;
    chat.push_user_message("u1".into()).await.unwrap();
    let (tx, rx) = oneshot::channel();
    h.send(SessionCommand::Compact {
        focus: None,
        respond_to: tx,
    });
    let compacted = timeout(Duration::from_secs(2), rx)
        .await
        .expect("compact oneshot timed out")
        .unwrap();
    assert_eq!(compacted, Ok(false));
}

#[tokio::test]
async fn cancel_interrupts_manual_compact_and_actor_remains_usable() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (h, probe, chat) = spawn_session_with_chat(vec![
        ScriptedResponse::Gated {
            started: started.clone(),
            release,
            events: vec![completed_event("unused")],
        },
        completed_text("after cancel"),
    ])
    .await;
    seed_user_turns_with(&chat, 5, &"answer ".repeat(20)).await;
    let before = chat.items().await.unwrap();

    let (compact_tx, compact_rx) = oneshot::channel();
    h.send(SessionCommand::Compact {
        focus: None,
        respond_to: compact_tx,
    });
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("compact sampling should start");

    let (cancel_tx, cancel_rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: false,
        respond_to: cancel_tx,
    });
    timeout(Duration::from_secs(2), cancel_rx)
        .await
        .expect("compact cancel ack timed out")
        .unwrap();
    let compacted = timeout(Duration::from_secs(2), compact_rx)
        .await
        .expect("compact reply timed out")
        .unwrap();
    assert_eq!(compacted, Err("compact cancelled".into()));
    assert_eq!(chat.items().await.unwrap(), before);
    assert_eq!(probe.active_requests.load(Ordering::SeqCst), 0);

    let outcome = prompt_and_wait(&h, "after-cancel", "continue").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "after cancel".into()
        }
    );
}

#[tokio::test]
async fn delete_during_compact_cancels_queued_prompt() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (h, probe, chat) = spawn_session_with_chat(vec![ScriptedResponse::Gated {
        started: started.clone(),
        release,
        events: vec![completed_event("unused")],
    }])
    .await;
    seed_user_turns_with(&chat, 5, &"answer ".repeat(20)).await;
    let mut ev = h.subscribe().unwrap();

    let (compact_tx, compact_rx) = oneshot::channel();
    h.send(SessionCommand::Compact {
        focus: None,
        respond_to: compact_tx,
    });
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("compact sampling should start");

    let (prompt_tx, prompt_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "queued-during-compact".into(),
        text: "go".into(),
        route: FollowUpRoute::Queue,
        respond_to: prompt_tx,
        image_spans: Vec::new(),
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);

    let (delete_tx, delete_rx) = oneshot::channel();
    h.send(SessionCommand::Delete {
        respond_to: delete_tx,
    });
    let outcome = timeout(Duration::from_secs(2), prompt_rx)
        .await
        .expect("queued prompt oneshot must not be dropped");
    assert_eq!(outcome, Ok(TurnOutcome::Cancelled));
    timeout(Duration::from_secs(2), delete_rx)
        .await
        .expect("delete oneshot timed out")
        .expect("delete reply closed")
        .expect("delete should succeed");
    let _ = timeout(Duration::from_secs(2), compact_rx)
        .await
        .expect("compact oneshot timed out")
        .unwrap();

    let mut events = Vec::new();
    while let Ok(Some(event)) = timeout(Duration::from_millis(50), ev.recv()).await {
        events.push(event);
    }
    assert!(
        events.iter().any(|event| matches!(
            event,
            SessionEvent::PromptQueueState {
                queued,
                ..
            } if queued.is_empty()
        )),
        "delete during compact must publish an empty queue: {events:?}"
    );
}

#[tokio::test]
async fn cancel_during_overflow_compact_keeps_history() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (h, _, chat) = spawn_session_with_chat(vec![
        ScriptedResponse::Events(vec![SamplingEvent::Error {
            request_id: String::new(),
            error: context_overflow_error(),
        }]),
        ScriptedResponse::Gated {
            started: started.clone(),
            release: release.clone(),
            events: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("sum", vec![]),
            }],
        },
    ])
    .await;
    seed_user_turns(&chat, 5).await;
    let (prompt_tx, prompt_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "p1".into(),
        text: "go".into(),
        route: FollowUpRoute::Queue,
        respond_to: prompt_tx,
        image_spans: Vec::new(),
    });
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("compact sampling should start");
    let (cancel_tx, cancel_rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: false,
        respond_to: cancel_tx,
    });
    let outcome = timeout(Duration::from_secs(5), prompt_rx)
        .await
        .expect("prompt oneshot timed out")
        .unwrap();
    assert_eq!(outcome, TurnOutcome::Cancelled);
    timeout(Duration::from_secs(2), cancel_rx)
        .await
        .expect("cancel ack timed out")
        .unwrap();
    let items = chat.items().await.unwrap();
    let users: Vec<_> = items
        .iter()
        .filter_map(|i| match i {
            ConversationItem::User(u) => Some(u.content.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(users, ["u1", "u2", "u3", "u4", "u5", "go"]);
    assert!(!items.iter().any(|i| matches!(
        i,
        ConversationItem::SystemReminder(r)
            if r.content == "Earlier turns were dropped after a context overflow."
                || r.content == "sum"
    )));
}

#[tokio::test]
async fn unsplittable_overflow_errors_without_retry() {
    let (h, probe, _) =
        spawn_session_with_chat(vec![ScriptedResponse::Events(vec![SamplingEvent::Error {
            request_id: String::new(),
            error: context_overflow_error(),
        }])])
        .await;
    let outcome = prompt_and_wait(&h, "p1", "go").await;
    match outcome {
        TurnOutcome::Error { message } => {
            assert!(
                message.contains("context window") && message.contains("Shorten the prompt"),
                "expected overflow error, got {message}"
            );
        }
        other => panic!("expected overflow Error, got {other:?}"),
    }
    assert_eq!(
        probe.submits.load(Ordering::SeqCst),
        1,
        "unsplittable overflow must not sample a compact summary or resample the user turn"
    );
}

#[tokio::test]
async fn second_prompt_queues_and_runs_after_first() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![
        ScriptedResponse::Gated {
            started: started.clone(),
            release: release.clone(),
            events: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("one", vec![]),
            }],
        },
        completed_text("two"),
    ])
    .await;
    let mut ev = h.subscribe().unwrap();

    let (a_tx, a_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "A".into(),
        text: "first".into(),
        route: FollowUpRoute::Queue,
        respond_to: a_tx,
        image_spans: Vec::new(),
    });
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("first sample should start");

    let (b_tx, mut b_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "B".into(),
        text: "second".into(),
        route: FollowUpRoute::Queue,
        respond_to: b_tx,
        image_spans: Vec::new(),
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        matches!(b_rx.try_recv(), Err(oneshot::error::TryRecvError::Empty)),
        "B must stay queued while A is gated"
    );

    release.notify_one();
    let a_outcome = timeout(Duration::from_secs(5), a_rx)
        .await
        .expect("A oneshot timed out")
        .unwrap();
    assert_eq!(
        a_outcome,
        TurnOutcome::Completed {
            final_text: "one".into()
        }
    );
    let b_outcome = timeout(Duration::from_secs(5), b_rx)
        .await
        .expect("B oneshot timed out")
        .unwrap();
    assert_eq!(
        b_outcome,
        TurnOutcome::Completed {
            final_text: "two".into()
        }
    );

    let mut events = Vec::new();
    let mut saw_queued_b = false;
    let mut queue_states = Vec::new();
    while let Ok(Some(event)) = timeout(Duration::from_secs(1), ev.recv()).await {
        if let SessionEvent::PromptQueued { prompt_id, preview } = &event {
            if prompt_id == "B" && preview == "second" {
                saw_queued_b = true;
            }
        }
        if let SessionEvent::PromptQueueState {
            running_prompt_id,
            queued,
            ..
        } = &event
        {
            queue_states.push((running_prompt_id.clone(), queued.len()));
        }
        let ended_b = matches!(
            &event,
            SessionEvent::TurnEnded {
                prompt_id,
                outcome: TurnOutcome::Completed { final_text },
                ..
            } if prompt_id == "B" && final_text == "two"
        );
        events.push(event);
        if ended_b {
            break;
        }
    }
    assert!(saw_queued_b, "expected PromptQueued for B in {events:?}");
    let mut saw_running_a_queued = false;
    let mut saw_idle_between = false;
    let mut saw_running_b = false;
    for (running, queued) in &queue_states {
        if running.as_deref() == Some("A") && *queued == 1 {
            saw_running_a_queued = true;
        } else if saw_running_a_queued && !saw_running_b && running.is_none() && *queued == 0 {
            saw_idle_between = true;
        } else if running.as_deref() == Some("B") {
            saw_running_b = true;
        }
    }
    assert!(
        saw_running_a_queued,
        "expected running=A queued=1: {queue_states:?}"
    );
    assert!(
        saw_running_b,
        "expected running=B after dequeue: {queue_states:?}"
    );
    assert!(
        !saw_idle_between,
        "must not publish idle between A and B: {queue_states:?}"
    );
}

#[tokio::test]
async fn publish_queue_state_after_enqueue_includes_text_and_fifo_order() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![
        ScriptedResponse::Gated {
            started: started.clone(),
            release: release.clone(),
            events: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("one", vec![]),
            }],
        },
        completed_text("two"),
        completed_text("three"),
    ])
    .await;
    let mut ev = h.subscribe().unwrap();

    let (a_tx, a_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "A".into(),
        text: "first".into(),
        route: FollowUpRoute::Queue,
        respond_to: a_tx,
        image_spans: Vec::new(),
    });
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("first sample should start");

    let (b_tx, b_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "B".into(),
        text: "second".into(),
        route: FollowUpRoute::Queue,
        respond_to: b_tx,
        image_spans: Vec::new(),
    });
    let (c_tx, c_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "C".into(),
        text: "third".into(),
        route: FollowUpRoute::Queue,
        respond_to: c_tx,
        image_spans: Vec::new(),
    });

    let mut found = None;
    while let Ok(Some(event)) = timeout(Duration::from_secs(1), ev.recv()).await {
        if let SessionEvent::PromptQueueState {
            running_prompt_id,
            queued,
            ..
        } = &event
        {
            if running_prompt_id.as_deref() == Some("A") && queued.len() == 2 {
                found = Some(queued.clone());
                break;
            }
        }
    }
    let queued = found.expect("expected FIFO queued views while A is running");
    assert_eq!(queued[0].prompt_id, "B");
    assert_eq!(queued[0].text, "second");
    assert_eq!(queued[0].preview, "second");
    assert_eq!(queued[0].kind, QueuedKind::Prompt);
    assert_eq!(queued[1].prompt_id, "C");
    assert_eq!(queued[1].text, "third");
    assert_eq!(queued[1].preview, "third");
    assert_eq!(queued[1].kind, QueuedKind::Prompt);

    release.notify_one();
    let _ = timeout(Duration::from_secs(5), a_rx).await;
    let _ = timeout(Duration::from_secs(5), b_rx).await;
    let _ = timeout(Duration::from_secs(5), c_rx).await;
}

#[tokio::test]
async fn send_now_cancels_running_and_starts_selected_keeping_rest() {
    let started_c = Arc::new(Notify::new());
    let started_b = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![
        gated_until_cancel(started_c.clone()),
        ScriptedResponse::Gated {
            started: started_b.clone(),
            release: Arc::new(Notify::new()),
            events: vec![completed_event("from-b")],
        },
        completed_text("from-a"),
    ])
    .await;
    let mut ev = h.subscribe().unwrap();

    let (c_tx, c_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "C".into(),
        text: "running".into(),
        route: FollowUpRoute::Queue,
        respond_to: c_tx,
        image_spans: Vec::new(),
    });
    timeout(Duration::from_secs(2), started_c.notified())
        .await
        .expect("C should start");

    let (a_tx, mut a_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "A".into(),
        text: "first-queued".into(),
        route: FollowUpRoute::Queue,
        respond_to: a_tx,
        image_spans: Vec::new(),
    });
    let (b_tx, mut b_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "B".into(),
        text: "second-queued".into(),
        route: FollowUpRoute::Queue,
        respond_to: b_tx,
        image_spans: Vec::new(),
    });
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("C")
            && queued.len() == 2
            && queued[0].prompt_id == "A"
            && queued[1].prompt_id == "B"
    })
    .await;

    h.send(SessionCommand::QueueSendNow {
        prompt_id: "B".into(),
    });

    let c_outcome = timeout(Duration::from_secs(5), c_rx)
        .await
        .expect("C oneshot timed out")
        .unwrap();
    assert_eq!(c_outcome, TurnOutcome::Cancelled);
    timeout(Duration::from_secs(2), started_b.notified())
        .await
        .expect("B should start after send-now");
    let (running, queued) = wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("B") && queued.len() == 1
    })
    .await;
    assert_eq!(running.as_deref(), Some("B"));
    assert_eq!(queued[0].prompt_id, "A");
    assert_eq!(queued[0].text, "first-queued");
    assert!(matches!(
        a_rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert!(matches!(
        b_rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn queue_interrupt_rejects_stale_generation_and_wrong_prompt_id() {
    let started = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![gated_until_cancel(started.clone())]).await;
    let mut ev = h.subscribe().unwrap();
    let _a_rx = send_prompt(&h, "A", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("A should start");
    let key = wait_running_key(&mut ev, "A").await;
    let _b_rx = send_prompt(&h, "B", "selected", FollowUpRoute::Queue);

    for expected_target in [
        TurnKey {
            generation: key.generation - 1,
            ..key.clone()
        },
        TurnKey {
            prompt_id: "other".into(),
            generation: key.generation,
        },
    ] {
        h.send(SessionCommand::QueueInterrupt {
            prompt_id: "B".into(),
            expected_target,
        });
    }

    // A later enqueue publishes the state after both confirmations were handled.
    let _c_rx = send_prompt(&h, "C", "next", FollowUpRoute::Queue);
    let (running, queued) = wait_queue_snapshot(&mut ev, |_, queued| {
        queued.iter().any(|row| row.prompt_id == "C")
    })
    .await;
    assert_eq!(running, Some(key));
    assert_eq!(queued.len(), 2);
    assert_eq!(queued[0].prompt_id, "B");
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn queue_interrupt_starts_selected_and_ignores_late_confirmation_for_previous_turn() {
    let started_a = Arc::new(Notify::new());
    let started_c = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![
        gated_until_cancel(started_a.clone()),
        gated_until_cancel(started_c.clone()),
    ])
    .await;
    let mut ev = h.subscribe().unwrap();
    let a_rx = send_prompt(&h, "A", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started_a.notified())
        .await
        .expect("A should start");
    let a_key = wait_running_key(&mut ev, "A").await;
    let _b_rx = send_prompt(&h, "B", "first queued", FollowUpRoute::Queue);
    let _c_rx = send_prompt(&h, "C", "selected", FollowUpRoute::Queue);
    h.send(SessionCommand::QueueInterrupt {
        prompt_id: "C".into(),
        expected_target: a_key.clone(),
    });
    assert_eq!(
        timeout(Duration::from_secs(5), a_rx)
            .await
            .expect("A should be cancelled")
            .unwrap(),
        TurnOutcome::Cancelled
    );
    timeout(Duration::from_secs(2), started_c.notified())
        .await
        .expect("C should start");
    let c_key = wait_running_key(&mut ev, "C").await;

    h.send(SessionCommand::QueueInterrupt {
        prompt_id: "B".into(),
        expected_target: a_key,
    });
    let _d_rx = send_prompt(&h, "D", "next", FollowUpRoute::Queue);
    let (running, queued) = wait_queue_snapshot(&mut ev, |_, queued| {
        queued.iter().any(|row| row.prompt_id == "D")
    })
    .await;
    assert_eq!(running, Some(c_key));
    assert_eq!(queued.len(), 2);
    assert_eq!(queued[0].prompt_id, "B");
    assert_eq!(queued[1].prompt_id, "D");
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn queue_interrupt_rejects_strict_steer_before_lease() {
    let started = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![gated_until_cancel(started.clone())]).await;
    let mut ev = h.subscribe().unwrap();
    let _a_rx = send_prompt(&h, "A", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("A should start");
    let key = wait_running_key(&mut ev, "A").await;
    let _s_rx = send_prompt(
        &h,
        "S",
        "strict",
        FollowUpRoute::StrictSteer {
            expected_target: key.clone(),
        },
    );
    h.send(SessionCommand::QueueInterrupt {
        prompt_id: "S".into(),
        expected_target: key.clone(),
    });
    let _b_rx = send_prompt(&h, "B", "next", FollowUpRoute::Queue);
    let (running, queued) = wait_queue_snapshot(&mut ev, |_, queued| {
        queued.iter().any(|row| row.prompt_id == "B")
    })
    .await;
    assert_eq!(running, Some(key));
    assert_eq!(queued[0].prompt_id, "S");
    assert!(queued[0].inject && !queued[0].leased);
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn cancel_drop_queue_true_cancels_running_and_queued() {
    let started_c = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![gated_until_cancel(started_c.clone())]).await;
    let mut ev = h.subscribe().unwrap();

    let (c_tx, c_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "C".into(),
        text: "running".into(),
        route: FollowUpRoute::Queue,
        respond_to: c_tx,
        image_spans: Vec::new(),
    });
    timeout(Duration::from_secs(2), started_c.notified())
        .await
        .expect("C should start");

    let (a_tx, a_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "A".into(),
        text: "first-queued".into(),
        route: FollowUpRoute::Queue,
        respond_to: a_tx,
        image_spans: Vec::new(),
    });
    let (b_tx, b_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "B".into(),
        text: "second-queued".into(),
        route: FollowUpRoute::Queue,
        respond_to: b_tx,
        image_spans: Vec::new(),
    });
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("C") && queued.len() == 2
    })
    .await;

    let (cancel_tx, cancel_rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: false,
        respond_to: cancel_tx,
    });
    assert_eq!(
        timeout(Duration::from_secs(2), a_rx)
            .await
            .expect("A oneshot timed out")
            .unwrap(),
        TurnOutcome::Cancelled
    );
    assert_eq!(
        timeout(Duration::from_secs(2), b_rx)
            .await
            .expect("B oneshot timed out")
            .unwrap(),
        TurnOutcome::Cancelled
    );
    assert_eq!(
        timeout(Duration::from_secs(5), c_rx)
            .await
            .expect("C oneshot timed out")
            .unwrap(),
        TurnOutcome::Cancelled
    );
    timeout(Duration::from_secs(2), cancel_rx)
        .await
        .expect("cancel ack timed out")
        .unwrap();
    wait_queue_state(&mut ev, |running, queued| {
        running.is_none() && queued.is_empty()
    })
    .await;
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn keep_queued_on_cancel_false_without_starting() {
    let started_c = Arc::new(Notify::new());
    let started_a = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![
        gated_until_cancel(started_c.clone()),
        ScriptedResponse::Gated {
            started: started_a.clone(),
            release: Arc::new(Notify::new()),
            events: vec![completed_event("from-a")],
        },
    ])
    .await;
    let mut ev = h.subscribe().unwrap();

    let c_rx = send_prompt(&h, "C", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started_c.notified())
        .await
        .expect("C should start");
    let mut a_rx = send_prompt(&h, "A", "first-queued", FollowUpRoute::Queue);
    let mut b_rx = send_prompt(&h, "B", "second-queued", FollowUpRoute::Queue);
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("C") && queued.len() == 2
    })
    .await;

    let (cancel_tx, cancel_rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: false,
        quiet_drop: false,
        respond_to: cancel_tx,
    });
    assert_eq!(
        timeout(Duration::from_secs(5), c_rx)
            .await
            .unwrap()
            .unwrap(),
        TurnOutcome::Cancelled
    );
    timeout(Duration::from_secs(2), cancel_rx)
        .await
        .unwrap()
        .unwrap();
    let (running, queued) = wait_queue_state(&mut ev, |running, queued| {
        running.is_none() && queued.len() == 2
    })
    .await;
    assert!(running.is_none());
    assert_eq!(queued[0].prompt_id, "A");
    assert_eq!(queued[1].prompt_id, "B");
    assert!(matches!(
        a_rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert!(matches!(
        b_rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert!(
        timeout(Duration::from_millis(200), started_a.notified())
            .await
            .is_err(),
        "Cancel(false) must not drip-feed A"
    );
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn keep_queued_finish_after_cancel_starts_head() {
    let started_c = Arc::new(Notify::new());
    let started_d = Arc::new(Notify::new());
    let release_d = Arc::new(Notify::new());
    let started_a = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![
        gated_until_cancel(started_c.clone()),
        ScriptedResponse::Gated {
            started: started_d.clone(),
            release: release_d.clone(),
            events: vec![completed_event("from-d")],
        },
        ScriptedResponse::Gated {
            started: started_a.clone(),
            release: Arc::new(Notify::new()),
            events: vec![completed_event("from-a")],
        },
    ])
    .await;
    let mut ev = h.subscribe().unwrap();
    let _c_rx = send_prompt(&h, "C", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started_c.notified())
        .await
        .unwrap();
    let _a_rx = send_prompt(&h, "A", "first-queued", FollowUpRoute::Queue);
    let _b_rx = send_prompt(&h, "B", "second-queued", FollowUpRoute::Queue);
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("C") && queued.len() == 2
    })
    .await;
    let (tx, rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: false,
        quiet_drop: false,
        respond_to: tx,
    });
    timeout(Duration::from_secs(2), rx).await.unwrap().unwrap();
    wait_queue_state(&mut ev, |running, queued| {
        running.is_none() && queued.len() == 2
    })
    .await;

    let _d_rx = send_prompt(&h, "D", "new-turn", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started_d.notified())
        .await
        .expect("idle D should start immediately");
    release_d.notify_one();
    timeout(Duration::from_secs(2), started_a.notified())
        .await
        .expect("Completed D must drip-feed A");
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn keep_queued_clears_inject_keeps_row() {
    let started = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![gated_until_cancel(started.clone())]).await;
    let mut ev = h.subscribe().unwrap();
    let _a_rx = send_prompt(&h, "A", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started.notified())
        .await
        .unwrap();
    let a_key = wait_running_key(&mut ev, "A").await;
    let mut b_rx = send_prompt(
        &h,
        "B",
        "steer-me",
        FollowUpRoute::SteerCurrent {
            expected_target: a_key.clone(),
        },
    );
    wait_queue_snapshot(&mut ev, |_, queued| queued.len() == 1 && queued[0].inject).await;
    let (tx, rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: false,
        quiet_drop: false,
        respond_to: tx,
    });
    timeout(Duration::from_secs(2), rx).await.unwrap().unwrap();
    let (_, queued) = wait_queue_state(&mut ev, |running, queued| {
        running.is_none()
            && queued.len() == 1
            && queued[0].prompt_id == "B"
            && !queued[0].inject
            && !queued[0].leased
    })
    .await;
    assert_eq!(queued[0].text, "steer-me");
    assert!(matches!(
        b_rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn keep_queued_clears_edit_hold_while_running() {
    let started_c = Arc::new(Notify::new());
    let started_d = Arc::new(Notify::new());
    let release_d = Arc::new(Notify::new());
    let started_a = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![
        gated_until_cancel(started_c.clone()),
        ScriptedResponse::Gated {
            started: started_d.clone(),
            release: release_d.clone(),
            events: vec![completed_event("from-d")],
        },
        ScriptedResponse::Gated {
            started: started_a.clone(),
            release: Arc::new(Notify::new()),
            events: vec![completed_event("from-a")],
        },
    ])
    .await;
    let mut ev = h.subscribe().unwrap();
    let _c_rx = send_prompt(&h, "C", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started_c.notified())
        .await
        .unwrap();
    let _a_rx = send_prompt(&h, "A", "first-queued", FollowUpRoute::Queue);
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("C") && queued.len() == 1
    })
    .await;
    h.send(SessionCommand::QueueBeginEdit {
        prompt_id: "A".into(),
    });
    let (tx, rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: false,
        quiet_drop: false,
        respond_to: tx,
    });
    timeout(Duration::from_secs(2), rx).await.unwrap().unwrap();
    wait_queue_state(&mut ev, |running, queued| {
        running.is_none() && queued.len() == 1 && queued[0].prompt_id == "A"
    })
    .await;
    assert!(
        timeout(Duration::from_millis(200), started_a.notified())
            .await
            .is_err(),
        "clearing hold on Cancel(false) must not drip-feed"
    );

    let _d_rx = send_prompt(&h, "D", "new-turn", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started_d.notified())
        .await
        .expect("idle D should start immediately");
    release_d.notify_one();
    timeout(Duration::from_secs(2), started_a.notified())
        .await
        .expect("Completed D must drip-feed A once hold is cleared");
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn keep_queued_idle_cancel_false_clears_hold_without_starting() {
    let started_c = Arc::new(Notify::new());
    let release_c = Arc::new(Notify::new());
    let started_d = Arc::new(Notify::new());
    let release_d = Arc::new(Notify::new());
    let started_a = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![
        ScriptedResponse::Gated {
            started: started_c.clone(),
            release: release_c.clone(),
            events: vec![completed_event("from-c")],
        },
        ScriptedResponse::Gated {
            started: started_d.clone(),
            release: release_d.clone(),
            events: vec![completed_event("from-d")],
        },
        ScriptedResponse::Gated {
            started: started_a.clone(),
            release: Arc::new(Notify::new()),
            events: vec![completed_event("from-a")],
        },
    ])
    .await;
    let mut ev = h.subscribe().unwrap();
    let _c_rx = send_prompt(&h, "C", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started_c.notified())
        .await
        .unwrap();
    let _a_rx = send_prompt(&h, "A", "first-queued", FollowUpRoute::Queue);
    h.send(SessionCommand::QueueBeginEdit {
        prompt_id: "A".into(),
    });
    release_c.notify_one();
    wait_queue_state(&mut ev, |running, queued| {
        running.is_none() && queued.len() == 1 && queued[0].prompt_id == "A"
    })
    .await;
    let (tx, rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: false,
        quiet_drop: false,
        respond_to: tx,
    });
    timeout(Duration::from_secs(2), rx).await.unwrap().unwrap();
    wait_queue_state(&mut ev, |running, queued| {
        running.is_none() && queued.len() == 1 && queued[0].prompt_id == "A"
    })
    .await;
    assert!(
        timeout(Duration::from_millis(200), started_a.notified())
            .await
            .is_err(),
        "idle Cancel(false) must clear hold without drip-feed"
    );

    let _d_rx = send_prompt(&h, "D", "new-turn", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started_d.notified())
        .await
        .expect("idle D should start immediately");
    release_d.notify_one();
    timeout(Duration::from_secs(2), started_a.notified())
        .await
        .expect("Completed D must drip-feed A once hold is cleared");
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn keep_queued_send_now_still_starts_selected() {
    let started_c = Arc::new(Notify::new());
    let started_b = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![
        gated_until_cancel(started_c.clone()),
        ScriptedResponse::Gated {
            started: started_b.clone(),
            release: Arc::new(Notify::new()),
            events: vec![completed_event("from-b")],
        },
    ])
    .await;
    let mut ev = h.subscribe().unwrap();
    let c_rx = send_prompt(&h, "C", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started_c.notified())
        .await
        .unwrap();
    let _a_rx = send_prompt(&h, "A", "first-queued", FollowUpRoute::Queue);
    let _b_rx = send_prompt(&h, "B", "selected", FollowUpRoute::Queue);
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("C") && queued.len() == 2
    })
    .await;
    h.send(SessionCommand::QueueSendNow {
        prompt_id: "B".into(),
    });
    assert_eq!(
        timeout(Duration::from_secs(5), c_rx)
            .await
            .unwrap()
            .unwrap(),
        TurnOutcome::Cancelled
    );
    timeout(Duration::from_secs(2), started_b.notified())
        .await
        .expect("Send now must start selected B");
    let (running, queued) = wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("B") && queued.len() == 1
    })
    .await;
    assert_eq!(running.as_deref(), Some("B"));
    assert_eq!(queued[0].prompt_id, "A");
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn keep_queued_manual_compact_cancel_true_drops_rows() {
    let started = Arc::new(Notify::new());
    let started_a = Arc::new(Notify::new());
    let (h, _, chat) = spawn_session_with_chat(vec![
        ScriptedResponse::Gated {
            started: started.clone(),
            release: Arc::new(Notify::new()),
            events: vec![completed_event("compact-sum")],
        },
        ScriptedResponse::Gated {
            started: started_a.clone(),
            release: Arc::new(Notify::new()),
            events: vec![completed_event("from-a")],
        },
    ])
    .await;
    seed_user_turns_with(&chat, 5, &"answer ".repeat(20)).await;
    let mut ev = h.subscribe().unwrap();
    let (compact_tx, compact_rx) = oneshot::channel();
    h.send(SessionCommand::Compact {
        focus: None,
        respond_to: compact_tx,
    });
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("compact sampling should start");
    let a_rx = send_prompt(&h, "A", "first-queued", FollowUpRoute::Queue);
    let b_rx = send_prompt(&h, "B", "second-queued", FollowUpRoute::Queue);
    wait_queue_state(&mut ev, |running, queued| {
        running.is_none() && queued.len() == 2
    })
    .await;
    let (tx, rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: false,
        respond_to: tx,
    });
    timeout(Duration::from_secs(2), rx).await.unwrap().unwrap();
    assert_eq!(
        timeout(Duration::from_secs(2), a_rx)
            .await
            .unwrap()
            .unwrap(),
        TurnOutcome::Cancelled
    );
    assert_eq!(
        timeout(Duration::from_secs(2), b_rx)
            .await
            .unwrap()
            .unwrap(),
        TurnOutcome::Cancelled
    );
    wait_queue_state(&mut ev, |running, queued| {
        running.is_none() && queued.is_empty()
    })
    .await;
    let compact_result = timeout(Duration::from_secs(2), compact_rx)
        .await
        .unwrap()
        .unwrap();
    assert!(compact_result.is_err(), "compact must report cancelled");
    assert!(
        timeout(Duration::from_millis(200), started_a.notified())
            .await
            .is_err(),
        "empty queue after compact cancel must not start A"
    );
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn queue_take_returns_text_and_decrements_count() {
    let started_c = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![gated_until_cancel(started_c.clone())]).await;
    let mut ev = h.subscribe().unwrap();

    let (c_tx, mut c_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "C".into(),
        text: "running".into(),
        route: FollowUpRoute::Queue,
        respond_to: c_tx,
        image_spans: Vec::new(),
    });
    timeout(Duration::from_secs(2), started_c.notified())
        .await
        .expect("C should start");

    let (a_tx, a_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "A".into(),
        text: "first-queued".into(),
        route: FollowUpRoute::Queue,
        respond_to: a_tx,
        image_spans: Vec::new(),
    });
    let (b_tx, mut b_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "B".into(),
        text: "second-queued".into(),
        route: FollowUpRoute::Queue,
        respond_to: b_tx,
        image_spans: Vec::new(),
    });
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("C") && queued.len() == 2
    })
    .await;

    let (take_tx, take_rx) = oneshot::channel();
    h.send(SessionCommand::QueueTake {
        prompt_id: "A".into(),
        respond_to: take_tx,
    });
    let taken = timeout(Duration::from_secs(2), take_rx)
        .await
        .expect("take oneshot timed out")
        .unwrap();
    assert_eq!(taken, Some("first-queued".into()));
    assert_eq!(
        timeout(Duration::from_secs(2), a_rx)
            .await
            .expect("A oneshot timed out")
            .unwrap(),
        TurnOutcome::Cancelled
    );
    let (running, queued) = wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("C") && queued.len() == 1
    })
    .await;
    assert_eq!(running.as_deref(), Some("C"));
    assert_eq!(queued[0].prompt_id, "B");
    assert!(matches!(
        c_rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert!(matches!(
        b_rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn queue_edit_hold_blocks_drip_feed_until_abort() {
    let started_c = Arc::new(Notify::new());
    let release_c = Arc::new(Notify::new());
    let started_a = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![
        ScriptedResponse::Gated {
            started: started_c.clone(),
            release: release_c.clone(),
            events: vec![completed_event("from-c")],
        },
        ScriptedResponse::Gated {
            started: started_a.clone(),
            release: Arc::new(Notify::new()),
            events: vec![completed_event("from-a")],
        },
    ])
    .await;
    let mut ev = h.subscribe().unwrap();

    let (c_tx, _c_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "C".into(),
        text: "running".into(),
        route: FollowUpRoute::Queue,
        respond_to: c_tx,
        image_spans: Vec::new(),
    });
    timeout(Duration::from_secs(2), started_c.notified())
        .await
        .expect("C should start");
    let (a_tx, _a_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "A".into(),
        text: "first-queued".into(),
        route: FollowUpRoute::Queue,
        respond_to: a_tx,
        image_spans: Vec::new(),
    });
    let (b_tx, _b_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "B".into(),
        text: "second-queued".into(),
        route: FollowUpRoute::Queue,
        respond_to: b_tx,
        image_spans: Vec::new(),
    });
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("C") && queued.len() == 2
    })
    .await;

    h.send(SessionCommand::QueueBeginEdit {
        prompt_id: "A".into(),
    });
    release_c.notify_one();
    let (running, queued) = wait_queue_state(&mut ev, |running, queued| {
        running.is_none() && queued.len() == 2
    })
    .await;
    assert!(running.is_none(), "hold must skip start_next_queued");
    assert_eq!(queued[0].prompt_id, "A");
    assert_eq!(queued[0].text, "first-queued");

    h.send(SessionCommand::QueueAbortEdit { drain: true });
    timeout(Duration::from_secs(2), started_a.notified())
        .await
        .expect("abort while idle must start original head A");
}

async fn abort_edit_without_drain(
    intervening_turn: Option<ScriptedResponse>,
) -> (
    TempSession,
    SessionEventReceiver,
    Arc<Notify>,
    oneshot::Receiver<TurnOutcome>,
) {
    let started_c = Arc::new(Notify::new());
    let release_c = Arc::new(Notify::new());
    let started_a = Arc::new(Notify::new());
    let mut scripts = vec![ScriptedResponse::Gated {
        started: started_c.clone(),
        release: release_c.clone(),
        events: vec![completed_event("from-c")],
    }];
    scripts.extend(intervening_turn);
    scripts.push(gated_until_cancel(started_a.clone()));
    let (h, _, _) = spawn_session(scripts).await;
    let mut ev = h.subscribe().unwrap();
    let c_rx = send_prompt(&h, "C", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started_c.notified())
        .await
        .unwrap();
    let mut a_rx = send_prompt(&h, "A", "first-queued", FollowUpRoute::Queue);
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("C") && queued.len() == 1 && queued[0].prompt_id == "A"
    })
    .await;
    h.queue_begin_edit("A".into());
    release_c.notify_one();
    wait_queue_state(&mut ev, |running, queued| {
        running.is_none() && queued.len() == 1 && queued[0].prompt_id == "A"
    })
    .await;
    assert_eq!(
        timeout(Duration::from_secs(2), c_rx)
            .await
            .unwrap()
            .unwrap(),
        TurnOutcome::Completed {
            final_text: "from-c".into()
        }
    );
    h.queue_abort_edit(false);
    // ReadConfig uses the same mailbox. Start the observation after Abort(false).
    timeout(Duration::from_secs(2), h.config_snapshot())
        .await
        .unwrap()
        .unwrap();
    assert!(timeout(Duration::from_millis(200), started_a.notified())
        .await
        .is_err());
    assert!(h.running_turn().is_none());
    assert_eq!(&h.queued_previews()[..], ["first-queued"]);
    assert!(matches!(
        a_rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    // New prompts need a live subscriber until the session is retired.
    (h, ev, started_a, a_rx)
}

async fn assert_head_started(
    h: TempSession,
    started: Arc<Notify>,
    mut reply: oneshot::Receiver<TurnOutcome>,
) {
    let sampled = timeout(Duration::from_secs(2), started.notified()).await;
    let running = h.running_turn();
    let outcome = reply.try_recv();
    h.close().await;
    assert!(
        sampled.is_ok() && running.as_ref().is_some_and(|key| key.prompt_id == "A"),
        "expected queued A to start sampling, running={running:?}, outcome={outcome:?}"
    );
}

#[tokio::test]
async fn abort_edit_drain_false_clears_hold_without_starting() {
    let (h, _events, started_a, a_rx) = abort_edit_without_drain(None).await;
    h.queue_abort_edit(true);
    assert_head_started(h, started_a, a_rx).await;
}

#[tokio::test]
async fn abort_edit_drain_false_then_completed_turn_starts_head() {
    let started_d = Arc::new(Notify::new());
    let release_d = Arc::new(Notify::new());
    let (h, _events, started_a, a_rx) = abort_edit_without_drain(Some(ScriptedResponse::Gated {
        started: started_d.clone(),
        release: release_d.clone(),
        events: vec![completed_event("from-d")],
    }))
    .await;
    let _d_rx = send_prompt(&h, "D", "new-turn", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started_d.notified())
        .await
        .expect("idle D starts");
    release_d.notify_one();
    assert_head_started(h, started_a, a_rx).await;
}

#[tokio::test]
async fn queue_edit_saves_in_place_then_starts_head_when_idle() {
    let started_c = Arc::new(Notify::new());
    let release_c = Arc::new(Notify::new());
    let started_a = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![
        ScriptedResponse::Gated {
            started: started_c.clone(),
            release: release_c.clone(),
            events: vec![completed_event("from-c")],
        },
        ScriptedResponse::Gated {
            started: started_a.clone(),
            release: Arc::new(Notify::new()),
            events: vec![completed_event("from-a")],
        },
    ])
    .await;
    let mut ev = h.subscribe().unwrap();
    let (c_tx, _c_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "C".into(),
        text: "running".into(),
        route: FollowUpRoute::Queue,
        respond_to: c_tx,
        image_spans: Vec::new(),
    });
    timeout(Duration::from_secs(2), started_c.notified())
        .await
        .expect("C should start");
    let (a_tx, _a_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "A".into(),
        text: "first-queued".into(),
        route: FollowUpRoute::Queue,
        respond_to: a_tx,
        image_spans: Vec::new(),
    });
    let (b_tx, _b_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "B".into(),
        text: "second-queued".into(),
        route: FollowUpRoute::Queue,
        respond_to: b_tx,
        image_spans: Vec::new(),
    });
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("C") && queued.len() == 2
    })
    .await;
    h.send(SessionCommand::QueueBeginEdit {
        prompt_id: "A".into(),
    });
    release_c.notify_one();
    wait_queue_state(&mut ev, |running, queued| {
        running.is_none() && queued.len() == 2
    })
    .await;
    h.send(SessionCommand::QueueEdit {
        prompt_id: "A".into(),
        text: "edited-a".into(),
        image_spans: Vec::new(),
        drain: true,
    });
    timeout(Duration::from_secs(2), started_a.notified())
        .await
        .expect("save while idle must start edited head");
    let (running, queued) = wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("A") && queued.len() == 1
    })
    .await;
    assert_eq!(running.as_deref(), Some("A"));
    assert_eq!(queued[0].prompt_id, "B");
}

#[tokio::test]
async fn queue_edit_while_running_then_turn_end_starts_edited_head() {
    let started_c = Arc::new(Notify::new());
    let release_c = Arc::new(Notify::new());
    let started_a = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![
        ScriptedResponse::Gated {
            started: started_c.clone(),
            release: release_c.clone(),
            events: vec![completed_event("from-c")],
        },
        ScriptedResponse::Gated {
            started: started_a.clone(),
            release: Arc::new(Notify::new()),
            events: vec![completed_event("from-a")],
        },
    ])
    .await;
    let mut ev = h.subscribe().unwrap();
    let (c_tx, _c_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "C".into(),
        text: "running".into(),
        route: FollowUpRoute::Queue,
        respond_to: c_tx,
        image_spans: Vec::new(),
    });
    timeout(Duration::from_secs(2), started_c.notified())
        .await
        .expect("C should start");
    let (a_tx, _a_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "A".into(),
        text: "first-queued".into(),
        route: FollowUpRoute::Queue,
        respond_to: a_tx,
        image_spans: Vec::new(),
    });
    let (b_tx, _b_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "B".into(),
        text: "second-queued".into(),
        route: FollowUpRoute::Queue,
        respond_to: b_tx,
        image_spans: Vec::new(),
    });
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("C") && queued.len() == 2
    })
    .await;
    h.send(SessionCommand::QueueBeginEdit {
        prompt_id: "A".into(),
    });
    h.send(SessionCommand::QueueEdit {
        prompt_id: "A".into(),
        text: "edited-a".into(),
        image_spans: Vec::new(),
        drain: true,
    });
    let (running, _queued) = wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("C") && queued.len() == 2 && queued[0].text == "edited-a"
    })
    .await;
    assert_eq!(running.as_deref(), Some("C"));
    release_c.notify_one();
    timeout(Duration::from_secs(2), started_a.notified())
        .await
        .expect("turn end after drained edit must start A");
}

#[tokio::test]
async fn queue_edit_non_head_starts_original_head() {
    let started_c = Arc::new(Notify::new());
    let release_c = Arc::new(Notify::new());
    let started_a = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![
        ScriptedResponse::Gated {
            started: started_c.clone(),
            release: release_c.clone(),
            events: vec![completed_event("from-c")],
        },
        ScriptedResponse::Gated {
            started: started_a.clone(),
            release: Arc::new(Notify::new()),
            events: vec![completed_event("from-a")],
        },
    ])
    .await;
    let mut ev = h.subscribe().unwrap();
    let (c_tx, _c_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "C".into(),
        text: "running".into(),
        route: FollowUpRoute::Queue,
        respond_to: c_tx,
        image_spans: Vec::new(),
    });
    timeout(Duration::from_secs(2), started_c.notified())
        .await
        .expect("C should start");
    let (a_tx, _a_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "A".into(),
        text: "first-queued".into(),
        route: FollowUpRoute::Queue,
        respond_to: a_tx,
        image_spans: Vec::new(),
    });
    let (b_tx, _b_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "B".into(),
        text: "second-queued".into(),
        route: FollowUpRoute::Queue,
        respond_to: b_tx,
        image_spans: Vec::new(),
    });
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("C") && queued.len() == 2
    })
    .await;
    h.send(SessionCommand::QueueBeginEdit {
        prompt_id: "B".into(),
    });
    release_c.notify_one();
    wait_queue_state(&mut ev, |running, queued| {
        running.is_none() && queued.len() == 2
    })
    .await;
    h.send(SessionCommand::QueueEdit {
        prompt_id: "B".into(),
        text: "edited-b".into(),
        image_spans: Vec::new(),
        drain: true,
    });
    timeout(Duration::from_secs(2), started_a.notified())
        .await
        .expect("drain edit of B must start head A");
    let (_, queued) = wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("A")
            && queued
                .iter()
                .any(|row| row.prompt_id == "B" && row.text == "edited-b")
    })
    .await;
    assert_eq!(queued[0].prompt_id, "B");
}

#[tokio::test]
async fn queue_edit_skill_keeps_name() {
    let started_c = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![gated_until_cancel(started_c.clone())]).await;
    let mut ev = h.subscribe().unwrap();
    let (c_tx, _c_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "C".into(),
        text: "running".into(),
        route: FollowUpRoute::Queue,
        respond_to: c_tx,
        image_spans: Vec::new(),
    });
    timeout(Duration::from_secs(2), started_c.notified())
        .await
        .expect("C should start");
    let (s_tx, _s_rx) = oneshot::channel();
    h.send(SessionCommand::SkillPrompt {
        prompt_id: "S".into(),
        name: "review".into(),
        args: "src".into(),
        original_input: "/skill review src".into(),
        respond_to: s_tx,
        image_spans: Vec::new(),
    });
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("C") && queued.len() == 1 && queued[0].kind == QueuedKind::Skill
    })
    .await;
    h.send(SessionCommand::QueueBeginEdit {
        prompt_id: "S".into(),
    });
    h.send(SessionCommand::QueueEdit {
        prompt_id: "S".into(),
        text: "edited skill text".into(),
        image_spans: Vec::new(),
        drain: false,
    });
    let (_, queued) = wait_queue_state(&mut ev, |_, queued| {
        queued.len() == 1 && queued[0].text == "edited skill text"
    })
    .await;
    assert_eq!(queued[0].kind, QueuedKind::Skill);
    assert_eq!(queued[0].text, "edited skill text");
}

#[tokio::test]
async fn queue_edit_empty_text_keeps_hold() {
    let started_c = Arc::new(Notify::new());
    let release_c = Arc::new(Notify::new());
    let started_a = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![
        ScriptedResponse::Gated {
            started: started_c.clone(),
            release: release_c.clone(),
            events: vec![completed_event("from-c")],
        },
        ScriptedResponse::Gated {
            started: started_a.clone(),
            release: Arc::new(Notify::new()),
            events: vec![completed_event("from-a")],
        },
    ])
    .await;
    let mut ev = h.subscribe().unwrap();
    let (c_tx, _c_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "C".into(),
        text: "running".into(),
        route: FollowUpRoute::Queue,
        respond_to: c_tx,
        image_spans: Vec::new(),
    });
    timeout(Duration::from_secs(2), started_c.notified())
        .await
        .expect("C should start");
    let (a_tx, _a_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "A".into(),
        text: "first-queued".into(),
        route: FollowUpRoute::Queue,
        respond_to: a_tx,
        image_spans: Vec::new(),
    });
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("C") && queued.len() == 1
    })
    .await;
    h.send(SessionCommand::QueueBeginEdit {
        prompt_id: "A".into(),
    });
    h.send(SessionCommand::QueueEdit {
        prompt_id: "A".into(),
        text: "   ".into(),
        image_spans: Vec::new(),
        drain: true,
    });
    release_c.notify_one();
    let (running, queued) = wait_queue_state(&mut ev, |running, queued| {
        running.is_none() && queued.len() == 1
    })
    .await;
    assert!(running.is_none(), "whitespace edit must keep hold");
    assert_eq!(queued[0].text, "first-queued");
}

#[tokio::test]
async fn queue_edit_hold_defers_steer_lease_until_saved() {
    let started_c = Arc::new(Notify::new());
    let release_c = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![
        ScriptedResponse::Gated {
            started: started_c.clone(),
            release: release_c.clone(),
            events: vec![completed_event("from-c")],
        },
        completed_text("from-a"),
    ])
    .await;
    let mut ev = h.subscribe().unwrap();
    let (c_tx, _c_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "C".into(),
        text: "running".into(),
        route: FollowUpRoute::Queue,
        respond_to: c_tx,
        image_spans: Vec::new(),
    });
    timeout(Duration::from_secs(2), started_c.notified())
        .await
        .expect("C should start");
    let c_key = wait_running_key(&mut ev, "C").await;
    let (a_tx, a_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "A".into(),
        text: "first-queued".into(),
        route: FollowUpRoute::Queue,
        respond_to: a_tx,
        image_spans: Vec::new(),
    });
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("C") && queued.len() == 1
    })
    .await;
    h.send(SessionCommand::QueueBeginEdit {
        prompt_id: "A".into(),
    });
    h.send(SessionCommand::QueueSteer {
        prompt_id: "A".into(),
        expected_target: c_key.clone(),
    });
    wait_queue_snapshot(&mut ev, |_, queued| queued.len() == 1 && queued[0].inject).await;
    let lease = lease_pending(&h, c_key).await.expect("lease");
    assert!(lease.items.is_empty(), "held row must not be leased");
    h.send(SessionCommand::QueueEdit {
        prompt_id: "A".into(),
        text: "edited-a".into(),
        image_spans: Vec::new(),
        drain: true,
    });
    let (_, queued) = wait_queue_state(&mut ev, |_, queued| {
        queued.len() == 1 && queued[0].text == "edited-a"
    })
    .await;
    assert!(!queued[0].leased);
    release_c.notify_one();
    assert_eq!(
        timeout(Duration::from_secs(2), a_rx)
            .await
            .expect("edited row was not steered")
            .unwrap(),
        TurnOutcome::Steered {
            target_prompt_id: "C".into()
        }
    );
    loop {
        let event = timeout(Duration::from_secs(2), ev.recv())
            .await
            .expect("steered event timed out")
            .expect("event channel closed");
        if let SessionEvent::PromptSteered { prompt_id, text } = event {
            if prompt_id == "A" {
                assert_eq!(text, "edited-a");
                break;
            }
        }
    }
}

#[tokio::test]
async fn strict_steer_target_ending_releases_edit_hold_for_next_prompt() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![
        ScriptedResponse::Gated {
            started: started.clone(),
            release: release.clone(),
            events: vec![completed_event("from-a")],
        },
        completed_text("from-b"),
    ])
    .await;
    let mut ev = h.subscribe().unwrap();
    let _a_rx = send_prompt(&h, "A", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("A should start");
    let key = wait_running_key(&mut ev, "A").await;
    let s_rx = send_prompt(
        &h,
        "S",
        "strict",
        FollowUpRoute::StrictSteer {
            expected_target: key.clone(),
        },
    );
    h.send(SessionCommand::QueueBeginEdit {
        prompt_id: "S".into(),
    });
    let b_rx = send_prompt(&h, "B", "next", FollowUpRoute::Queue);
    let lease = lease_pending(&h, key).await.expect("open target");
    assert!(lease.items.is_empty(), "editing must prevent injection");
    release.notify_one();

    let outcome = timeout(Duration::from_secs(5), s_rx)
        .await
        .expect("strict row should be dropped")
        .unwrap();
    assert!(matches!(outcome, TurnOutcome::Error { .. }));
    let next = timeout(Duration::from_secs(5), b_rx)
        .await
        .expect("the removed row must not block B")
        .unwrap();
    assert!(matches!(next, TurnOutcome::Completed { .. }));
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn queue_edit_deferred_saves_and_clears_injection_in_one_snapshot() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![
        ScriptedResponse::Gated {
            started: started.clone(),
            release: release.clone(),
            events: vec![completed_event("from-a")],
        },
        completed_text("from-b"),
    ])
    .await;
    let mut ev = h.subscribe().unwrap();
    let _a_rx = send_prompt(&h, "A", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("A should start");
    let key = wait_running_key(&mut ev, "A").await;
    let b_rx = send_prompt(
        &h,
        "B",
        "original",
        FollowUpRoute::SteerCurrent {
            expected_target: key.clone(),
        },
    );
    wait_queue_snapshot(&mut ev, |_, queued| queued.len() == 1 && queued[0].inject).await;
    h.send(SessionCommand::QueueBeginEdit {
        prompt_id: "B".into(),
    });
    h.send(SessionCommand::QueueEditDeferred {
        prompt_id: "B".into(),
        text: "edited".into(),
        image_spans: Vec::new(),
    });
    let (running, queued) = wait_queue_snapshot(&mut ev, |_, queued| {
        queued.len() == 1 && (queued[0].text == "edited" || !queued[0].inject)
    })
    .await;
    assert_eq!(running.as_ref(), Some(&key));
    assert_eq!(queued[0].text, "edited");
    assert!(!queued[0].inject && !queued[0].leased);
    let lease = lease_pending(&h, key).await.expect("open target");
    assert!(lease.items.is_empty());
    release.notify_one();
    let next = timeout(Duration::from_secs(5), b_rx)
        .await
        .expect("B should run as a separate turn")
        .unwrap();
    assert!(matches!(next, TurnOutcome::Completed { .. }));
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn queue_edit_deferred_rejects_strict_steer_and_releases_edit_hold() {
    let started = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![gated_until_cancel(started.clone())]).await;
    let mut ev = h.subscribe().unwrap();
    let _a_rx = send_prompt(&h, "A", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("A should start");
    let key = wait_running_key(&mut ev, "A").await;
    let _s_rx = send_prompt(
        &h,
        "S",
        "strict",
        FollowUpRoute::StrictSteer {
            expected_target: key.clone(),
        },
    );
    h.send(SessionCommand::QueueBeginEdit {
        prompt_id: "S".into(),
    });
    let held = lease_pending(&h, key.clone()).await.expect("open target");
    assert!(held.items.is_empty());
    h.send(SessionCommand::QueueEditDeferred {
        prompt_id: "S".into(),
        text: "must not replace strict".into(),
        image_spans: Vec::new(),
    });
    let lease = lease_pending(&h, key).await.expect("open target");
    assert_eq!(lease.items.len(), 1);
    assert_eq!(lease.items[0].prompt_id, "S");
    assert_eq!(lease.items[0].text, "strict");
    resolve_lease(
        &h,
        lease.lease_id,
        Vec::new(),
        SteerResolveReason::Cancelled,
    );
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn queue_edit_with_stale_steer_target_drains_when_idle() {
    let started_c = Arc::new(Notify::new());
    let release_c = Arc::new(Notify::new());
    let started_a = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![
        ScriptedResponse::Gated {
            started: started_c.clone(),
            release: release_c.clone(),
            events: vec![completed_event("from-c")],
        },
        gated_until_cancel(started_a.clone()),
    ])
    .await;
    let mut ev = h.subscribe().unwrap();
    let (c_tx, _c_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "C".into(),
        text: "running".into(),
        route: FollowUpRoute::Queue,
        respond_to: c_tx,
        image_spans: Vec::new(),
    });
    timeout(Duration::from_secs(2), started_c.notified())
        .await
        .expect("C should start");
    let stale_target = wait_running_key(&mut ev, "C").await;
    let (a_tx, _a_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "A".into(),
        text: "old".into(),
        route: FollowUpRoute::Queue,
        respond_to: a_tx,
        image_spans: Vec::new(),
    });
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("C") && queued.len() == 1
    })
    .await;
    h.send(SessionCommand::QueueBeginEdit {
        prompt_id: "A".into(),
    });
    release_c.notify_one();
    wait_queue_state(&mut ev, |running, queued| {
        running.is_none() && queued.len() == 1
    })
    .await;
    h.send(SessionCommand::QueueEdit {
        prompt_id: "A".into(),
        text: "edited".into(),
        image_spans: Vec::new(),
        drain: true,
    });
    h.send(SessionCommand::QueueSteer {
        prompt_id: "A".into(),
        expected_target: stale_target,
    });
    timeout(Duration::from_secs(2), started_a.notified())
        .await
        .expect("stale steer must not strand the edited row");
}

#[tokio::test]
async fn queue_remove_held_id_clears_hold_and_starts_head() {
    let started_c = Arc::new(Notify::new());
    let release_c = Arc::new(Notify::new());
    let started_a = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![
        ScriptedResponse::Gated {
            started: started_c.clone(),
            release: release_c.clone(),
            events: vec![completed_event("from-c")],
        },
        ScriptedResponse::Gated {
            started: started_a.clone(),
            release: Arc::new(Notify::new()),
            events: vec![completed_event("from-a")],
        },
    ])
    .await;
    let mut ev = h.subscribe().unwrap();
    let (c_tx, _c_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "C".into(),
        text: "running".into(),
        route: FollowUpRoute::Queue,
        respond_to: c_tx,
        image_spans: Vec::new(),
    });
    timeout(Duration::from_secs(2), started_c.notified())
        .await
        .expect("C should start");
    let (a_tx, _a_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "A".into(),
        text: "first-queued".into(),
        route: FollowUpRoute::Queue,
        respond_to: a_tx,
        image_spans: Vec::new(),
    });
    let (b_tx, _b_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "B".into(),
        text: "second-queued".into(),
        route: FollowUpRoute::Queue,
        respond_to: b_tx,
        image_spans: Vec::new(),
    });
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("C") && queued.len() == 2
    })
    .await;
    h.send(SessionCommand::QueueBeginEdit {
        prompt_id: "B".into(),
    });
    release_c.notify_one();
    wait_queue_state(&mut ev, |running, queued| {
        running.is_none() && queued.len() == 2
    })
    .await;
    h.send(SessionCommand::QueueRemove {
        prompt_id: "B".into(),
    });
    timeout(Duration::from_secs(2), started_a.notified())
        .await
        .expect("removing the held row must start head A");
}

#[tokio::test]
async fn queue_take_non_held_row_does_not_start_head() {
    let started_c = Arc::new(Notify::new());
    let release_c = Arc::new(Notify::new());
    let started_a = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![
        ScriptedResponse::Gated {
            started: started_c.clone(),
            release: release_c.clone(),
            events: vec![completed_event("from-c")],
        },
        ScriptedResponse::Gated {
            started: started_a.clone(),
            release: Arc::new(Notify::new()),
            events: vec![completed_event("from-a")],
        },
    ])
    .await;
    let mut ev = h.subscribe().unwrap();
    let (c_tx, _c_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "C".into(),
        text: "running".into(),
        route: FollowUpRoute::Queue,
        respond_to: c_tx,
        image_spans: Vec::new(),
    });
    timeout(Duration::from_secs(2), started_c.notified())
        .await
        .expect("C should start");
    let (a_tx, _a_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "A".into(),
        text: "first-queued".into(),
        route: FollowUpRoute::Queue,
        respond_to: a_tx,
        image_spans: Vec::new(),
    });
    let (b_tx, _b_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "B".into(),
        text: "second-queued".into(),
        route: FollowUpRoute::Queue,
        respond_to: b_tx,
        image_spans: Vec::new(),
    });
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("C") && queued.len() == 2
    })
    .await;
    // Hold A so C ending does not start the head.
    h.send(SessionCommand::QueueBeginEdit {
        prompt_id: "A".into(),
    });
    release_c.notify_one();
    wait_queue_state(&mut ev, |running, queued| {
        running.is_none() && queued.len() == 2
    })
    .await;
    // Drop hold without drip-feed so Take runs idle with an empty hold.
    h.send(SessionCommand::QueueEdit {
        prompt_id: "A".into(),
        text: "first-queued".into(),
        image_spans: Vec::new(),
        drain: false,
    });
    // Take B (not the held id). Head A must stay queued.
    let (take_tx, take_rx) = oneshot::channel();
    h.send(SessionCommand::QueueTake {
        prompt_id: "B".into(),
        respond_to: take_tx,
    });
    assert_eq!(
        timeout(Duration::from_secs(2), take_rx)
            .await
            .unwrap()
            .unwrap(),
        Some("second-queued".into())
    );
    assert!(
        timeout(Duration::from_millis(150), started_a.notified())
            .await
            .is_err(),
        "Take of a non-held row must not start the head"
    );
    let (running, queued) = wait_queue_state(&mut ev, |running, queued| {
        running.is_none() && queued.len() == 1 && queued[0].prompt_id == "A"
    })
    .await;
    assert!(
        running.is_none(),
        "Take of a non-held row must not start the head"
    );
    assert_eq!(queued[0].prompt_id, "A");
}

#[tokio::test]
async fn queue_edit_send_now_non_head_does_not_start_head_first() {
    let started_c = Arc::new(Notify::new());
    let release_c = Arc::new(Notify::new());
    let started_b = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![
        ScriptedResponse::Gated {
            started: started_c.clone(),
            release: release_c.clone(),
            events: vec![completed_event("from-c")],
        },
        ScriptedResponse::Gated {
            started: started_b.clone(),
            release: Arc::new(Notify::new()),
            events: vec![completed_event("from-b")],
        },
    ])
    .await;
    let mut ev = h.subscribe().unwrap();
    let (c_tx, _c_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "C".into(),
        text: "running".into(),
        route: FollowUpRoute::Queue,
        respond_to: c_tx,
        image_spans: Vec::new(),
    });
    timeout(Duration::from_secs(2), started_c.notified())
        .await
        .expect("C should start");
    let (a_tx, _a_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "A".into(),
        text: "first-queued".into(),
        route: FollowUpRoute::Queue,
        respond_to: a_tx,
        image_spans: Vec::new(),
    });
    let (b_tx, _b_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "B".into(),
        text: "second-queued".into(),
        route: FollowUpRoute::Queue,
        respond_to: b_tx,
        image_spans: Vec::new(),
    });
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("C") && queued.len() == 2
    })
    .await;
    h.send(SessionCommand::QueueBeginEdit {
        prompt_id: "B".into(),
    });
    release_c.notify_one();
    wait_queue_state(&mut ev, |running, queued| {
        running.is_none() && queued.len() == 2
    })
    .await;
    h.send(SessionCommand::QueueEdit {
        prompt_id: "B".into(),
        text: "edited-b".into(),
        image_spans: Vec::new(),
        drain: false,
    });
    h.send(SessionCommand::QueueSendNow {
        prompt_id: "B".into(),
    });
    timeout(Duration::from_secs(2), started_b.notified())
        .await
        .expect("Send now of edited B must start B, not A");
    let (running, queued) = wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("B") && queued.len() == 1
    })
    .await;
    assert_eq!(running.as_deref(), Some("B"));
    assert_eq!(queued[0].prompt_id, "A");
}

#[tokio::test]
async fn queue_send_now_other_row_while_held_starts_that_row() {
    let started_c = Arc::new(Notify::new());
    let started_b = Arc::new(Notify::new());
    let (h, probe, _) = spawn_session(vec![
        ScriptedResponse::Gated {
            started: started_c.clone(),
            release: Arc::new(Notify::new()),
            events: vec![completed_event("from-c")],
        },
        ScriptedResponse::Gated {
            started: started_b.clone(),
            release: Arc::new(Notify::new()),
            events: vec![completed_event("from-b")],
        },
    ])
    .await;
    let mut ev = h.subscribe().unwrap();
    let (c_tx, _c_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "C".into(),
        text: "running".into(),
        route: FollowUpRoute::Queue,
        respond_to: c_tx,
        image_spans: Vec::new(),
    });
    timeout(Duration::from_secs(2), started_c.notified())
        .await
        .expect("C should start");
    let (a_tx, _a_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "A".into(),
        text: "first-queued".into(),
        route: FollowUpRoute::Queue,
        respond_to: a_tx,
        image_spans: Vec::new(),
    });
    let (b_tx, _b_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "B".into(),
        text: "second-queued".into(),
        route: FollowUpRoute::Queue,
        respond_to: b_tx,
        image_spans: Vec::new(),
    });
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("C") && queued.len() == 2
    })
    .await;
    h.send(SessionCommand::QueueBeginEdit {
        prompt_id: "A".into(),
    });
    h.send(SessionCommand::QueueSendNow {
        prompt_id: "B".into(),
    });
    timeout(Duration::from_secs(2), started_b.notified())
        .await
        .expect("Send now B while holding A must start B after cancelling C");
    let (running, queued) = wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("B") && queued.iter().any(|row| row.prompt_id == "A")
    })
    .await;
    assert_eq!(running.as_deref(), Some("B"));
    assert!(queued.iter().any(|row| row.prompt_id == "A"));
    let (cancel_tx, cancel_rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: false,
        quiet_drop: false,
        respond_to: cancel_tx,
    });
    timeout(Duration::from_secs(2), cancel_rx)
        .await
        .unwrap()
        .unwrap();
    drop(h.config_snapshot().await.unwrap());
    assert!(h.running_turn().is_none());
    assert_eq!(
        probe.submits.load(Ordering::SeqCst),
        2,
        "SendNow bypasses A's edit hold only for B; A must not auto-start afterward"
    );
    assert_eq!(
        h.queued_previews()
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        vec!["first-queued"]
    );
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn skill_queued_items_keep_skill_except_take_returns_original_input() {
    let started_c = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![gated_until_cancel(started_c.clone())]).await;
    let mut ev = h.subscribe().unwrap();

    let (c_tx, c_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "C".into(),
        text: "running".into(),
        route: FollowUpRoute::Queue,
        respond_to: c_tx,
        image_spans: Vec::new(),
    });
    timeout(Duration::from_secs(2), started_c.notified())
        .await
        .expect("C should start");

    let (s_tx, s_rx) = oneshot::channel();
    h.send(SessionCommand::SkillPrompt {
        prompt_id: "S".into(),
        name: "review".into(),
        args: "src".into(),
        original_input: "/skill review src".into(),
        respond_to: s_tx,
        image_spans: Vec::new(),
    });
    let (a_tx, a_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "A".into(),
        text: "plain".into(),
        route: FollowUpRoute::Queue,
        respond_to: a_tx,
        image_spans: Vec::new(),
    });
    let (_, queued) = wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("C")
            && queued.len() == 2
            && queued[0].prompt_id == "S"
            && queued[1].prompt_id == "A"
    })
    .await;
    assert_eq!(queued[0].kind, QueuedKind::Skill);
    assert_eq!(queued[0].text, "/skill review src");

    h.send(SessionCommand::QueueReorder {
        prompt_id: "S".into(),
        delta: 1,
    });
    let (_, queued) = wait_queue_state(&mut ev, |_, queued| {
        queued.len() == 2 && queued[0].prompt_id == "A" && queued[1].prompt_id == "S"
    })
    .await;
    assert_eq!(queued[1].kind, QueuedKind::Skill);
    assert_eq!(queued[1].text, "/skill review src");

    h.send(SessionCommand::QueueReorder {
        prompt_id: "S".into(),
        delta: 1,
    });
    h.send(SessionCommand::QueueReorder {
        prompt_id: "S".into(),
        delta: -1,
    });
    let (_, queued) = wait_queue_state(&mut ev, |_, queued| {
        queued.len() == 2 && queued[0].prompt_id == "S" && queued[1].prompt_id == "A"
    })
    .await;
    assert_eq!(queued[0].kind, QueuedKind::Skill);

    h.send(SessionCommand::QueueRemove {
        prompt_id: "A".into(),
    });
    assert_eq!(
        timeout(Duration::from_secs(2), a_rx)
            .await
            .expect("A oneshot timed out")
            .unwrap(),
        TurnOutcome::Cancelled
    );
    let (_, queued) = wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("C") && queued.len() == 1
    })
    .await;
    assert_eq!(queued[0].prompt_id, "S");
    assert_eq!(queued[0].kind, QueuedKind::Skill);

    let (take_tx, take_rx) = oneshot::channel();
    h.send(SessionCommand::QueueTake {
        prompt_id: "S".into(),
        respond_to: take_tx,
    });
    let taken = timeout(Duration::from_secs(2), take_rx)
        .await
        .expect("take oneshot timed out")
        .unwrap();
    assert_eq!(taken, Some("/skill review src".into()));
    assert_eq!(
        timeout(Duration::from_secs(2), s_rx)
            .await
            .expect("S oneshot timed out")
            .unwrap(),
        TurnOutcome::Cancelled
    );
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("C") && queued.is_empty()
    })
    .await;

    let (s2_tx, s2_rx) = oneshot::channel();
    h.send(SessionCommand::SkillPrompt {
        prompt_id: "S2".into(),
        name: "review".into(),
        args: "src".into(),
        original_input: "/skill review src".into(),
        respond_to: s2_tx,
        image_spans: Vec::new(),
    });
    let (a2_tx, mut a2_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "A2".into(),
        text: "after-skill".into(),
        route: FollowUpRoute::Queue,
        respond_to: a2_tx,
        image_spans: Vec::new(),
    });
    wait_queue_state(&mut ev, |_, queued| {
        queued.len() == 2
            && queued[0].prompt_id == "S2"
            && queued[0].kind == QueuedKind::Skill
            && queued[1].prompt_id == "A2"
    })
    .await;

    h.send(SessionCommand::QueueSendNow {
        prompt_id: "S2".into(),
    });
    assert_eq!(
        timeout(Duration::from_secs(5), c_rx)
            .await
            .expect("C oneshot timed out")
            .unwrap(),
        TurnOutcome::Cancelled
    );
    let mut saw_skill_prepare = false;
    let mut a2_still_queued = false;
    while let Ok(Some(event)) = timeout(Duration::from_secs(2), ev.recv()).await {
        match &event {
            SessionEvent::TurnPreparing {
                prompt_id,
                step: TurnPreparation::LoadUserSkill,
            } if prompt_id == "S2" => {
                saw_skill_prepare = true;
            }
            SessionEvent::PromptQueueState {
                running_prompt_id,
                queued,
                ..
            } if running_prompt_id.as_deref() == Some("S2") => {
                a2_still_queued = queued.iter().any(|item| item.prompt_id == "A2");
            }
            _ => {}
        }
        if saw_skill_prepare && a2_still_queued {
            break;
        }
    }
    assert!(
        saw_skill_prepare,
        "send-now must start the queued skill request"
    );
    assert!(a2_still_queued, "remaining prompt must stay queued");
    assert!(matches!(
        a2_rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    let _ = timeout(Duration::from_secs(2), s2_rx).await;
    h.close().await;
}

#[tokio::test]
async fn background_bash_deltas_keep_name_bash_after_task_id() {
    let sampled = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (h, probe, cwd) = spawn_session_with(
        vec![
            completed_with_calls(
                "",
                vec![tool_call(
                    "c1",
                    "bash",
                    r#"{"command":"printf 'first-chunk\n'; until test -f release-output; do sleep 0.05; done; printf 'later-chunk\n'","block_until_ms":0}"#,
                )],
            ),
            ScriptedResponse::Gated {
                started: sampled.clone(),
                release: release.clone(),
                events: vec![completed_event("before delivery")],
            },
            completed_text("done"),
        ],
        Arc::new(AtomicPermission::allow_all()),
    )
    .await;
    let mut ev = h.subscribe().unwrap();
    let turn = send_prompt(&h, "p1", "run", FollowUpRoute::Queue);
    timeout(Duration::from_secs(5), sampled.notified())
        .await
        .expect("background launch result must reach the next sample");
    let tasks = h.tasks().unwrap();
    let id = tasks.running_snapshots().pop().unwrap().id;
    std::fs::write(cwd.join("release-output"), b"").unwrap();
    tasks.wait(&id, 5000).await.unwrap();
    assert_eq!(
        tasks.record_snapshot(&id).unwrap().termination,
        Some(tools::TerminationReason::Exited(0))
    );
    release.notify_one();
    assert_eq!(
        timeout(Duration::from_secs(5), turn)
            .await
            .unwrap()
            .unwrap(),
        TurnOutcome::Completed {
            final_text: "done".into()
        }
    );
    assert!(tasks.record_snapshot(&id).unwrap().delivery.is_some());
    assert!(probe.captured_requests()[2]
        .items
        .iter()
        .any(|item| matches!(
            item, ConversationItem::BackgroundTaskNotice(n)
                if n.entries.iter().any(|e| e.task_id == id && e.exit_code == Some(0))
        )));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut saw_later = false;
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(
            SessionEvent::ToolOutputDelta { name, text, .. }
            | SessionEvent::ToolOutputBytes { name, text, .. },
        )) = timeout(Duration::from_millis(50), ev.recv()).await
        {
            if text.contains("later-chunk") {
                assert_eq!(name, "bash");
                saw_later = true;
                break;
            }
        }
    }
    assert!(saw_later, "later chunk should stream as name=bash");
    h.close().await;
}

#[tokio::test]
async fn structured_display_on_bash_tool_started() {
    let (h, _, _) = spawn_session_with(
        vec![
            completed_with_calls(
                "",
                vec![tool_call("c1", "bash", r#"{"command":"printf hello"}"#)],
            ),
            completed_text("done"),
        ],
        Arc::new(AtomicPermission::allow_all()),
    )
    .await;
    let mut ev = h.subscribe().unwrap();
    let outcome = prompt_and_wait(&h, "p1", "run").await;
    assert!(matches!(outcome, TurnOutcome::Completed { .. }));
    let events = recv_until_ended(&mut ev).await;
    assert!(events.iter().any(|event| matches!(
        event,
        SessionEvent::ToolStarted {
            name,
            display: Some(ToolDisplayData::Execute(display)),
            ..
        } if name == "bash" && display.command == "printf hello" && display.task_id.is_none()
    )));
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn structured_display_on_background_bash_tool_finished() {
    let offered = Arc::new(Notify::new());
    let (reply, events) = oneshot::channel();
    let (h, probe, _) = spawn_session_with(
        vec![
            completed_with_calls(
                "",
                vec![tool_call(
                    "c1",
                    "bash",
                    r#"{"command":"sleep 30","block_until_ms":0}"#,
                )],
            ),
            ScriptedResponse::DeferredEvents {
                started: offered.clone(),
                events,
            },
        ],
        Arc::new(AtomicPermission::allow_all()),
    )
    .await;
    let mut ev = h.subscribe().unwrap();
    let turn = send_prompt(&h, "p1", "run", FollowUpRoute::Queue);
    timeout(Duration::from_secs(5), offered.notified())
        .await
        .expect("root must receive the running task offer");
    let tasks = h.tasks().unwrap();
    let running_id = tasks.running_snapshots().pop().unwrap().id;
    assert!(probe.captured_requests()[1]
        .items
        .iter()
        .any(|item| matches!(
            item, ConversationItem::SystemReminder(r)
                if r.content.contains("retain_task_ids") && r.content.contains(&running_id)
        )));
    let answer = serde_json::json!({"answer":"done","retain_task_ids":[running_id]});
    reply
        .send(vec![completed_event(&answer.to_string())])
        .unwrap();
    assert_eq!(
        timeout(Duration::from_secs(5), turn)
            .await
            .unwrap()
            .unwrap(),
        TurnOutcome::Completed {
            final_text: "done".into()
        }
    );
    assert!(tasks.is_retained(&running_id));
    let events = recv_until_ended(&mut ev).await;
    // The live session still holds the writer lease. Read the JSONL; do not open another writer.
    let items = jsonl_conversation_items(&h.session_path());
    let prompt_text = items
        .iter()
        .find_map(|item| match item {
            ConversationItem::ToolResult(result) => Some(result.content.as_str()),
            _ => None,
        })
        .expect("tool result prompt_text");
    let id = prompt_text
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("task_id: "))
        .map(str::trim)
        .expect("task_id line still present in prompt_text");
    assert!(events.iter().any(|event| matches!(
        event,
        SessionEvent::ToolFinished {
            display: Some(ToolDisplayData::Execute(display)),
            ..
        } if display.task_id.as_deref() == Some(id)
    )));
    assert_eq!(id, running_id);
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_model_updates_next_prompt_model_id() {
    let (h, probe, _) = spawn_session(vec![completed_text("ok")]).await;
    h.replace_routes(
        vec![route_snapshot(
            "gpt-5-mini",
            sampler::DEFAULT_CONTEXT_WINDOW,
            sampler::DEFAULT_MAX_COMPLETION_TOKENS,
        )],
        ThinkingLevel::Medium,
    )
    .await
    .expect("replace routes");
    h.set_route("switched".into(), "gpt-5-mini".into())
        .await
        .expect("idle set_route");
    let outcome = prompt_and_wait(&h, "p-model", "hi").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "ok".into()
        }
    );
    let requests = probe.captured_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].model, "gpt-5-mini");
    assert_eq!(requests[0].provider_scope.model, "gpt-5-mini");
    let expected = sampler::derive_provider_scope(
        ApiBackend::ChatCompletions,
        None,
        "gpt-5-mini",
        "https://example.invalid/v1",
    )
    .unwrap();
    assert_eq!(requests[0].provider_scope.provider_id, expected.provider_id);
    assert_ne!(requests[0].provider_scope.provider_id, "test");
    assert_ne!(requests[0].provider_scope.provider_id, "switched");
    assert_eq!(
        requests[0].provider_scope.backend,
        ApiBackend::ChatCompletions
    );
}

#[tokio::test]
async fn set_model_returns_busy_while_turn_is_running() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (h, probe, _) = spawn_session(vec![
        ScriptedResponse::Gated {
            started: started.clone(),
            release: release.clone(),
            events: vec![completed_event("ok")],
        },
        completed_text("after"),
    ])
    .await;
    let (tx, rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "p-busy".into(),
        text: "hi".into(),
        route: FollowUpRoute::Queue,
        respond_to: tx,
        image_spans: Vec::new(),
    });
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("turn should start");
    assert_eq!(
        h.set_model("gpt-5-mini".into(), None, None).await,
        Err("busy".into())
    );
    release.notify_one();
    timeout(Duration::from_secs(5), rx)
        .await
        .expect("prompt oneshot timed out")
        .unwrap();
    assert_eq!(
        h.set_model("gpt-5-mini".into(), None, None).await,
        Err("unknown model".into())
    );
    let outcome = prompt_and_wait(&h, "p-after", "again").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "after".into()
        }
    );
    let requests = probe.captured_requests();
    assert_eq!(requests.len(), 2);
    assert!(requests
        .iter()
        .all(|request| request.model == "gpt-5" && request.provider_scope.model == "gpt-5"));
}

fn route_snapshot(model: &str, context_window: u64, max_completion_tokens: u32) -> RouteSnapshot {
    RouteSnapshot {
        route_name: "switched".into(),
        model_id: model.into(),
        endpoint: EndpointUpdate {
            base_url: "https://example.invalid/v1".into(),
            api_key: None,
            api_backend: ApiBackend::ChatCompletions,
            auth_scheme: AuthScheme::None,
            headers: Vec::new(),
            header_values: Default::default(),
            command_cwd: None,
            query_params: Vec::new(),
            model: model.into(),
            context_window,
            max_completion_tokens,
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
        reasoning: false,
        startup_thinking: None,
        thinking_map: BTreeMap::new(),
    }
}

fn send_prompt(
    h: &SessionHandle,
    prompt_id: &str,
    text: &str,
    route: FollowUpRoute,
) -> oneshot::Receiver<TurnOutcome> {
    let (tx, rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: prompt_id.into(),
        text: text.into(),
        route,
        respond_to: tx,
        image_spans: Vec::new(),
    });
    rx
}

async fn wait_running_key(ev: &mut SessionEventReceiver, prompt_id: &str) -> TurnKey {
    loop {
        let event = timeout(Duration::from_secs(2), ev.recv())
            .await
            .expect("running key timed out")
            .expect("event channel closed");
        if let SessionEvent::PromptQueueState {
            running_key: Some(key),
            ..
        } = event
        {
            if key.prompt_id == prompt_id {
                return key;
            }
        }
    }
}

async fn wait_queue_snapshot(
    ev: &mut SessionEventReceiver,
    pred: impl Fn(&Option<TurnKey>, &[QueuedPromptView]) -> bool,
) -> (Option<TurnKey>, Vec<QueuedPromptView>) {
    let (_, running_key, queued) =
        wait_queue_full(ev, |_, running_key, queued| pred(running_key, queued)).await;
    (running_key, queued)
}

async fn wait_queue_full(
    ev: &mut SessionEventReceiver,
    pred: impl Fn(&Option<String>, &Option<TurnKey>, &[QueuedPromptView]) -> bool,
) -> (Option<String>, Option<TurnKey>, Vec<QueuedPromptView>) {
    loop {
        let event = timeout(Duration::from_secs(2), ev.recv())
            .await
            .expect("queue snapshot timed out")
            .expect("event channel closed");
        if let SessionEvent::PromptQueueState {
            running_prompt_id,
            running_key,
            queued,
        } = event
        {
            if pred(&running_prompt_id, &running_key, &queued) {
                return (running_prompt_id, running_key, queued);
            }
        }
    }
}

async fn lease_pending(h: &SessionHandle, target: TurnKey) -> Option<shell::SteerLease> {
    let (tx, rx) = oneshot::channel();
    h.send(SessionCommand::LeasePendingSteers {
        target,
        close_if_empty: false,
        respond_to: tx,
    });
    timeout(Duration::from_secs(2), rx)
        .await
        .expect("lease oneshot timed out")
        .expect("lease oneshot dropped")
}

fn resolve_lease(
    h: &SessionHandle,
    lease_id: u64,
    persisted_prompt_ids: Vec<String>,
    reason: SteerResolveReason,
) {
    h.send(SessionCommand::ResolveSteerLease {
        lease_id,
        persisted_prompt_ids,
        reason,
    });
}

fn item_has_text(item: &ConversationItem, needle: &str) -> bool {
    match item {
        ConversationItem::User(user) => user.content.contains(needle),
        ConversationItem::SystemReminder(reminder) => reminder.content.contains(needle),
        ConversationItem::Assistant(assistant) => assistant.content.contains(needle),
        ConversationItem::System(system) => system.content.contains(needle),
        ConversationItem::ToolResult(result) => result.content.contains(needle),
        _ => false,
    }
}

fn request_has_text(request: &ConversationRequest, needle: &str) -> bool {
    request.items.iter().any(|item| item_has_text(item, needle))
}

fn find_user<'a>(items: &'a [ConversationItem], content: &str) -> Option<&'a protocol::UserItem> {
    items.iter().find_map(|item| match item {
        ConversationItem::User(user) if user.content == content => Some(user),
        _ => None,
    })
}

fn jsonl_conversation_items(path: &std::path::Path) -> Vec<ConversationItem> {
    let text = std::fs::read_to_string(path).unwrap();
    text.lines()
        .filter(|line| !line.is_empty() && !line.starts_with(r#"{"schema_version""#))
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn has_interjection_reminder(items: &[ConversationItem]) -> bool {
    items.iter().any(|item| matches!(
        item,
        ConversationItem::SystemReminder(reminder) if reminder.content.starts_with(INTERJECTION_NOTE)
    ))
}

fn assert_steer_absent_from_turn(probe: &ScriptedProbe, turn_text: &str, steer_text: &str) {
    let requests: Vec<_> = probe
        .captured_requests()
        .into_iter()
        .filter(|request| request_has_text(request, turn_text))
        .collect();
    assert!(
        !requests.is_empty(),
        "{turn_text:?} must sample as a new turn"
    );
    assert!(
        requests.iter().all(|request| {
            !request_has_text(request, steer_text) && !has_interjection_reminder(&request.items)
        }),
        "steer {steer_text:?} must be absent from {turn_text:?}'s first sample: {requests:?}"
    );
}

fn oversized_provider_state_completed() -> SamplingEvent {
    SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::with_items(vec![ConversationItem::Reasoning(
            ReasoningItem {
                scope: ProviderScope::new(ApiBackend::ChatCompletions, "test", "gpt-5"),
                text: Some("visible".into()),
                encrypted: Some("x".repeat(MAX_PROVIDER_ITEM_BYTES + 1)),
                id: Some("r-oversize".into()),
                raw: None,
                duration_ms: None,
            },
        )]),
    }
}

async fn assert_terminal_error_downgrades_steer(
    h: TempSession,
    started: Arc<Notify>,
    release: Arc<Notify>,
    a_rx: oneshot::Receiver<TurnOutcome>,
    check_error: impl FnOnce(&str),
) {
    let mut ev = h.subscribe().unwrap();
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("A should start");
    let a_key = wait_running_key(&mut ev, "A").await;
    let s_rx = send_prompt(
        &h,
        "S",
        "keep-me",
        FollowUpRoute::SteerCurrent {
            expected_target: a_key,
        },
    );
    let w_rx = send_prompt(&h, "W", "wait", FollowUpRoute::Queue);
    wait_queue_snapshot(&mut ev, |_, queued| {
        queued.len() == 2
            && queued[0].prompt_id == "S"
            && queued[0].inject
            && queued[1].prompt_id == "W"
            && !queued[1].inject
    })
    .await;
    release.notify_one();
    let a_outcome = timeout(Duration::from_secs(5), a_rx)
        .await
        .expect("A oneshot timed out")
        .unwrap();
    match &a_outcome {
        TurnOutcome::Error { message } => check_error(message),
        other => panic!("{other:?}"),
    }
    let (running, queued) = wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("S")
            && queued
                .iter()
                .any(|row| row.prompt_id == "W" && !row.inject && !row.leased)
            && queued.iter().all(|row| !row.inject && !row.leased)
    })
    .await;
    assert_eq!(running.as_deref(), Some("S"));
    assert_eq!(queued[0].prompt_id, "W");
    assert!(!queued[0].inject && !queued[0].leased);
    let s_outcome = timeout(Duration::from_secs(5), s_rx)
        .await
        .expect("S oneshot timed out")
        .unwrap();
    assert_eq!(
        s_outcome,
        TurnOutcome::Completed {
            final_text: "from-s".into()
        }
    );
    drop(w_rx);
    h.close().await;
}

#[tokio::test]
async fn steer_insert_before_first_plain_row() {
    let started = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![gated_until_cancel(started.clone())]).await;
    let mut ev = h.subscribe().unwrap();

    let _r_rx = send_prompt(&h, "R", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("R sample should start");
    let key = wait_running_key(&mut ev, "R").await;

    let _a_rx = send_prompt(
        &h,
        "A",
        "steer-a",
        FollowUpRoute::SteerCurrent {
            expected_target: key.clone(),
        },
    );
    let _b_rx = send_prompt(&h, "B", "plain-b", FollowUpRoute::Queue);
    let _c_rx = send_prompt(&h, "C", "plain-c", FollowUpRoute::Queue);
    wait_queue_snapshot(&mut ev, |running, queued| {
        running.as_ref() == Some(&key)
            && queued.len() == 3
            && queued[0].prompt_id == "A"
            && queued[0].inject
            && queued[1].prompt_id == "B"
            && !queued[1].inject
            && queued[2].prompt_id == "C"
            && !queued[2].inject
    })
    .await;

    let _d_rx = send_prompt(
        &h,
        "D",
        "steer-d",
        FollowUpRoute::SteerCurrent {
            expected_target: key.clone(),
        },
    );
    let (_, queued) = wait_queue_snapshot(&mut ev, |running, queued| {
        running.as_ref() == Some(&key) && queued.len() == 4
    })
    .await;
    assert_eq!(
        queued
            .iter()
            .map(|row| row.prompt_id.as_str())
            .collect::<Vec<_>>(),
        ["A", "D", "B", "C"]
    );
    assert!(queued[0].inject && !queued[0].leased);
    assert!(queued[1].inject && !queued[1].leased);
    assert!(!queued[2].inject && !queued[2].leased);
    assert!(!queued[3].inject && !queued[3].leased);
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn steer_insert_after_leased_row() {
    let started = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![gated_until_cancel(started.clone())]).await;
    let mut ev = h.subscribe().unwrap();

    let _r_rx = send_prompt(&h, "R", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("R sample should start");
    let key = wait_running_key(&mut ev, "R").await;

    let _b_rx = send_prompt(&h, "B", "plain-b", FollowUpRoute::Queue);
    let _a_rx = send_prompt(&h, "A", "plain-a", FollowUpRoute::Queue);
    wait_queue_snapshot(&mut ev, |running, queued| {
        running.as_ref() == Some(&key)
            && queued.len() == 2
            && queued[0].prompt_id == "B"
            && !queued[0].inject
            && queued[1].prompt_id == "A"
            && !queued[1].inject
    })
    .await;
    h.send(SessionCommand::QueueSteer {
        prompt_id: "A".into(),
        expected_target: key.clone(),
    });
    wait_queue_snapshot(&mut ev, |_, queued| {
        queued.len() == 2
            && queued[0].prompt_id == "B"
            && !queued[0].inject
            && queued[1].prompt_id == "A"
            && queued[1].inject
            && !queued[1].leased
    })
    .await;
    let lease = lease_pending(&h, key.clone())
        .await
        .expect("A should lease");
    assert_eq!(
        lease
            .items
            .iter()
            .map(|item| item.prompt_id.as_str())
            .collect::<Vec<_>>(),
        ["A"]
    );
    wait_queue_snapshot(&mut ev, |_, queued| {
        queued.len() == 2 && queued[1].prompt_id == "A" && queued[1].leased
    })
    .await;

    let _d_rx = send_prompt(
        &h,
        "D",
        "steer-d",
        FollowUpRoute::SteerCurrent {
            expected_target: key.clone(),
        },
    );
    let (_, queued) = wait_queue_snapshot(&mut ev, |running, queued| {
        running.as_ref() == Some(&key) && queued.len() == 3
    })
    .await;
    assert_eq!(
        queued
            .iter()
            .map(|row| row.prompt_id.as_str())
            .collect::<Vec<_>>(),
        ["B", "A", "D"]
    );
    assert!(!queued[0].inject && !queued[0].leased);
    assert!(queued[1].inject && queued[1].leased);
    assert!(queued[2].inject && !queued[2].leased);
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn steer_insert_before_plain_among_unleased_inject_rows() {
    let started = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![gated_until_cancel(started.clone())]).await;
    let mut ev = h.subscribe().unwrap();

    let _r_rx = send_prompt(&h, "R", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("R sample should start");
    let key = wait_running_key(&mut ev, "R").await;

    let _a_rx = send_prompt(
        &h,
        "A",
        "steer-a",
        FollowUpRoute::SteerCurrent {
            expected_target: key.clone(),
        },
    );
    let _b_rx = send_prompt(&h, "B", "plain-b", FollowUpRoute::Queue);
    let _c_rx = send_prompt(&h, "C", "plain-c", FollowUpRoute::Queue);
    wait_queue_snapshot(&mut ev, |_, queued| {
        queued.len() == 3
            && queued[0].prompt_id == "A"
            && queued[1].prompt_id == "B"
            && queued[2].prompt_id == "C"
            && !queued[2].inject
    })
    .await;
    h.send(SessionCommand::QueueSteer {
        prompt_id: "C".into(),
        expected_target: key.clone(),
    });
    wait_queue_snapshot(&mut ev, |_, queued| {
        queued.len() == 3
            && queued[0].prompt_id == "A"
            && queued[0].inject
            && !queued[0].leased
            && queued[1].prompt_id == "B"
            && !queued[1].inject
            && queued[2].prompt_id == "C"
            && queued[2].inject
            && !queued[2].leased
    })
    .await;

    let _d_rx = send_prompt(
        &h,
        "D",
        "steer-d",
        FollowUpRoute::SteerCurrent {
            expected_target: key.clone(),
        },
    );
    let (_, queued) = wait_queue_snapshot(&mut ev, |running, queued| {
        running.as_ref() == Some(&key) && queued.len() == 4
    })
    .await;
    assert_eq!(
        queued
            .iter()
            .map(|row| row.prompt_id.as_str())
            .collect::<Vec<_>>(),
        ["A", "D", "B", "C"]
    );
    assert!(queued[0].inject && !queued[0].leased);
    assert!(queued[1].inject && !queued[1].leased);
    assert!(!queued[2].inject && !queued[2].leased);
    assert!(queued[3].inject && !queued[3].leased);
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn steer_insert_skill_prompt_stays_tail_without_inject() {
    let started = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![gated_until_cancel(started.clone())]).await;
    let mut ev = h.subscribe().unwrap();

    let _r_rx = send_prompt(&h, "R", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("R sample should start");
    let key = wait_running_key(&mut ev, "R").await;

    let _a_rx = send_prompt(
        &h,
        "A",
        "steer-a",
        FollowUpRoute::SteerCurrent {
            expected_target: key.clone(),
        },
    );
    let _b_rx = send_prompt(&h, "B", "plain-b", FollowUpRoute::Queue);
    wait_queue_snapshot(&mut ev, |running, queued| {
        running.as_ref() == Some(&key)
            && queued.len() == 2
            && queued[0].prompt_id == "A"
            && queued[0].inject
            && queued[1].prompt_id == "B"
            && !queued[1].inject
    })
    .await;

    let (s_tx, _s_rx) = oneshot::channel();
    h.send(SessionCommand::SkillPrompt {
        prompt_id: "S".into(),
        name: "review".into(),
        args: "src".into(),
        original_input: "/skill review src".into(),
        respond_to: s_tx,
        image_spans: Vec::new(),
    });
    let (_, queued) = wait_queue_snapshot(&mut ev, |running, queued| {
        running.as_ref() == Some(&key) && queued.len() == 3
    })
    .await;
    assert_eq!(
        queued
            .iter()
            .map(|row| row.prompt_id.as_str())
            .collect::<Vec<_>>(),
        ["A", "B", "S"]
    );
    assert!(queued[0].inject);
    assert!(!queued[1].inject);
    assert_eq!(queued[2].kind, QueuedKind::Skill);
    assert!(!queued[2].inject);
    assert!(!queued[2].leased);
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn queue_steer_binds_to_running_turn_without_starting() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![ScriptedResponse::Gated {
        started: started.clone(),
        release: release.clone(),
        events: vec![completed_event("one")],
    }])
    .await;
    let mut ev = h.subscribe().unwrap();

    let a_rx = send_prompt(&h, "A", "first", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("A sample should start");
    let a_key = wait_running_key(&mut ev, "A").await;

    let mut b_rx = send_prompt(&h, "B", "second", FollowUpRoute::Queue);
    wait_queue_snapshot(&mut ev, |running, queued| {
        running.as_ref() == Some(&a_key)
            && queued.len() == 1
            && queued[0].prompt_id == "B"
            && !queued[0].inject
    })
    .await;

    h.send(SessionCommand::QueueSteer {
        prompt_id: "B".into(),
        expected_target: a_key.clone(),
    });
    let (running_key, queued) = wait_queue_snapshot(&mut ev, |running, queued| {
        running.as_ref() == Some(&a_key)
            && queued.len() == 1
            && queued[0].prompt_id == "B"
            && queued[0].inject
    })
    .await;
    assert_eq!(running_key, Some(a_key));
    assert!(queued[0].inject);
    assert!(!queued[0].leased);
    assert!(matches!(
        b_rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    drop(a_rx);
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn lease_pending_steers_marks_rows_and_preserves_arrival_order() {
    let started = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![gated_until_cancel(started.clone())]).await;
    let mut ev = h.subscribe().unwrap();

    let _a_rx = send_prompt(&h, "A", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("A sample should start");
    let a_key = wait_running_key(&mut ev, "A").await;

    let _w_rx = send_prompt(&h, "W", "wait-1", FollowUpRoute::Queue);
    let _s1_rx = send_prompt(
        &h,
        "S1",
        "steer-1",
        FollowUpRoute::SteerCurrent {
            expected_target: a_key.clone(),
        },
    );
    let _w2_rx = send_prompt(&h, "W2", "wait-2", FollowUpRoute::Queue);
    let _s2_rx = send_prompt(&h, "S2", "steer-2", FollowUpRoute::Queue);
    wait_queue_snapshot(&mut ev, |_, queued| {
        queued.len() == 4
            && queued[0].prompt_id == "S1"
            && queued[1].prompt_id == "W"
            && queued[2].prompt_id == "W2"
            && queued[3].prompt_id == "S2"
    })
    .await;
    h.send(SessionCommand::QueueSteer {
        prompt_id: "S2".into(),
        expected_target: a_key.clone(),
    });
    wait_queue_snapshot(&mut ev, |_, queued| {
        queued.len() == 4
            && queued[0].inject
            && queued[3].inject
            && !queued[1].inject
            && !queued[2].inject
    })
    .await;

    let lease = lease_pending(&h, a_key.clone())
        .await
        .expect("open target should return a lease");
    assert_eq!(
        lease
            .items
            .iter()
            .map(|item| item.prompt_id.as_str())
            .collect::<Vec<_>>(),
        ["S1", "S2"]
    );

    let (_, queued) = wait_queue_snapshot(&mut ev, |_, queued| {
        queued.len() == 4 && queued[0].leased && queued[3].leased
    })
    .await;
    assert_eq!(
        queued
            .iter()
            .map(|row| row.prompt_id.as_str())
            .collect::<Vec<_>>(),
        ["S1", "W", "W2", "S2"]
    );
    assert!(queued[0].inject && queued[0].leased);
    assert!(!queued[1].inject && !queued[1].leased);
    assert!(!queued[2].inject && !queued[2].leased);
    assert!(queued[3].inject && queued[3].leased);
    resolve_lease(
        &h,
        lease.lease_id,
        Vec::new(),
        SteerResolveReason::Cancelled,
    );
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn late_steer_during_lease_stays_bound_after_resolve() {
    let started = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![gated_until_cancel(started.clone())]).await;
    let mut ev = h.subscribe().unwrap();

    let mut a_rx = send_prompt(&h, "A", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("A should start");
    let a_key = wait_running_key(&mut ev, "A").await;

    let s1_rx = send_prompt(
        &h,
        "S1",
        "steer-1",
        FollowUpRoute::SteerCurrent {
            expected_target: a_key.clone(),
        },
    );
    wait_queue_snapshot(&mut ev, |_, queued| {
        queued.len() == 1 && queued[0].prompt_id == "S1" && queued[0].inject
    })
    .await;
    let lease = lease_pending(&h, a_key.clone())
        .await
        .expect("S1 should lease");
    wait_queue_snapshot(&mut ev, |_, queued| queued.len() == 1 && queued[0].leased).await;

    let mut s3_rx = send_prompt(
        &h,
        "S3",
        "late-steer",
        FollowUpRoute::SteerCurrent {
            expected_target: a_key.clone(),
        },
    );
    wait_queue_snapshot(&mut ev, |running, queued| {
        running.as_ref() == Some(&a_key)
            && queued.len() == 2
            && queued[0].prompt_id == "S1"
            && queued[0].leased
            && queued[1].prompt_id == "S3"
            && queued[1].inject
            && !queued[1].leased
    })
    .await;

    resolve_lease(
        &h,
        lease.lease_id,
        vec!["S1".into()],
        SteerResolveReason::Completed,
    );
    let s1_outcome = timeout(Duration::from_secs(2), s1_rx)
        .await
        .expect("S1 oneshot timed out")
        .unwrap();
    assert_eq!(
        s1_outcome,
        TurnOutcome::Steered {
            target_prompt_id: "A".into()
        }
    );
    let (running_key, queued) = wait_queue_snapshot(&mut ev, |running, queued| {
        running.as_ref() == Some(&a_key)
            && queued.len() == 1
            && queued[0].prompt_id == "S3"
            && queued[0].inject
            && !queued[0].leased
    })
    .await;
    assert_eq!(running_key, Some(a_key));
    assert!(queued[0].inject && !queued[0].leased);
    assert!(matches!(
        a_rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert!(matches!(
        s3_rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn send_now_clears_inject_on_remaining_rows() {
    let started_a = Arc::new(Notify::new());
    let started_w = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![
        gated_until_cancel(started_a.clone()),
        ScriptedResponse::Gated {
            started: started_w.clone(),
            release: Arc::new(Notify::new()),
            events: vec![completed_event("from-w")],
        },
    ])
    .await;
    let mut ev = h.subscribe().unwrap();

    let a_rx = send_prompt(&h, "A", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started_a.notified())
        .await
        .expect("A should start");
    let a_key = wait_running_key(&mut ev, "A").await;

    let w_rx = send_prompt(&h, "W", "send-now", FollowUpRoute::Queue);
    let mut s_rx = send_prompt(
        &h,
        "S",
        "steer-me",
        FollowUpRoute::SteerCurrent {
            expected_target: a_key.clone(),
        },
    );
    wait_queue_snapshot(&mut ev, |_, queued| {
        queued.len() == 2
            && queued[0].prompt_id == "S"
            && queued[0].inject
            && queued[1].prompt_id == "W"
            && !queued[1].inject
    })
    .await;

    let lease = lease_pending(&h, a_key.clone())
        .await
        .expect("S should lease");
    wait_queue_snapshot(&mut ev, |_, queued| queued.len() == 2 && queued[0].leased).await;

    h.send(SessionCommand::QueueSendNow {
        prompt_id: "W".into(),
    });
    resolve_lease(
        &h,
        lease.lease_id,
        Vec::new(),
        SteerResolveReason::Cancelled,
    );

    let a_outcome = timeout(Duration::from_secs(5), a_rx)
        .await
        .expect("A oneshot timed out")
        .unwrap();
    assert_eq!(a_outcome, TurnOutcome::Cancelled);
    timeout(Duration::from_secs(2), started_w.notified())
        .await
        .expect("W should start after send-now");
    let (running_key, queued) = wait_queue_snapshot(&mut ev, |running, queued| {
        running.as_ref().is_some_and(|key| key.prompt_id == "W")
            && queued.len() == 1
            && queued[0].prompt_id == "S"
            && !queued[0].inject
            && !queued[0].leased
    })
    .await;
    assert_eq!(
        running_key.as_ref().map(|key| key.prompt_id.as_str()),
        Some("W")
    );
    assert_eq!(queued[0].prompt_id, "S");
    assert!(!queued[0].inject);
    assert!(!queued[0].leased);
    assert!(matches!(
        s_rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    drop(w_rx);
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn second_send_now_keeps_first_selected_prompt() {
    let started_a = Arc::new(Notify::new());
    let started_b = Arc::new(Notify::new());
    let started_c = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![
        gated_until_cancel(started_a.clone()),
        ScriptedResponse::Gated {
            started: started_b.clone(),
            release: Arc::new(Notify::new()),
            events: vec![completed_event("from-b")],
        },
        ScriptedResponse::Gated {
            started: started_c.clone(),
            release: Arc::new(Notify::new()),
            events: vec![completed_event("from-c")],
        },
    ])
    .await;
    let mut ev = h.subscribe().unwrap();

    let a_rx = send_prompt(&h, "A", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started_a.notified())
        .await
        .expect("A should start");
    let a_key = wait_running_key(&mut ev, "A").await;

    let b_rx = send_prompt(&h, "B", "first-send-now", FollowUpRoute::Queue);
    let c_rx = send_prompt(&h, "C", "second-send-now", FollowUpRoute::Queue);
    let mut s_rx = send_prompt(
        &h,
        "S",
        "steer-me",
        FollowUpRoute::SteerCurrent {
            expected_target: a_key.clone(),
        },
    );
    wait_queue_snapshot(&mut ev, |_, queued| {
        queued.len() == 3
            && queued[0].prompt_id == "S"
            && queued[0].inject
            && queued[1].prompt_id == "B"
            && queued[2].prompt_id == "C"
    })
    .await;

    let lease = lease_pending(&h, a_key.clone())
        .await
        .expect("S should lease");
    wait_queue_snapshot(&mut ev, |_, queued| queued[0].leased).await;

    h.send(SessionCommand::QueueSendNow {
        prompt_id: "B".into(),
    });
    h.send(SessionCommand::QueueSendNow {
        prompt_id: "C".into(),
    });
    resolve_lease(
        &h,
        lease.lease_id,
        Vec::new(),
        SteerResolveReason::Cancelled,
    );

    let a_outcome = timeout(Duration::from_secs(5), a_rx)
        .await
        .expect("A oneshot timed out")
        .unwrap();
    assert_eq!(a_outcome, TurnOutcome::Cancelled);
    timeout(Duration::from_secs(2), started_b.notified())
        .await
        .expect("first Send now selection B must start");
    let (_, queued) = wait_queue_snapshot(&mut ev, |running, queued| {
        running.as_ref().is_some_and(|key| key.prompt_id == "B")
            && queued.iter().any(|row| row.prompt_id == "C")
            && !queued.iter().any(|row| row.prompt_id == "B")
    })
    .await;
    assert!(
        timeout(Duration::from_millis(150), started_c.notified())
            .await
            .is_err(),
        "second Send now must not start C over the first selection"
    );
    assert!(queued.iter().any(|row| row.prompt_id == "C"));
    assert!(matches!(
        s_rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    drop(b_rx);
    drop(c_rx);
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn queue_steer_ignored_when_idle() {
    let (h, _, _) = spawn_session(vec![]).await;
    let mut ev = h.subscribe().unwrap();
    h.send(SessionCommand::QueueSteer {
        prompt_id: "missing".into(),
        expected_target: TurnKey {
            prompt_id: "stale".into(),
            generation: 1,
        },
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    while let Ok(event) = ev.try_recv() {
        if let SessionEvent::PromptQueueState { queued, .. } = event {
            assert!(queued.is_empty(), "idle QueueSteer must not enqueue");
        }
    }
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn late_steer_after_final_lease_queues_in_fifo_order() {
    let started_a = Arc::new(Notify::new());
    let release_a = Arc::new(Notify::new());
    let started_b = Arc::new(Notify::new());
    let release_b = Arc::new(Notify::new());
    let (h, probe, _) = spawn_session(vec![
        ScriptedResponse::Gated {
            started: started_a.clone(),
            release: release_a.clone(),
            events: vec![completed_event("from-a")],
        },
        ScriptedResponse::Gated {
            started: started_b.clone(),
            release: release_b.clone(),
            events: vec![completed_event("from-b")],
        },
        completed_text("from-s"),
    ])
    .await;
    let mut ev = h.subscribe().unwrap();

    let a_rx = send_prompt(&h, "A", "first", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started_a.notified())
        .await
        .expect("A should start");
    let a_key = wait_running_key(&mut ev, "A").await;

    let b_rx = send_prompt(&h, "B", "next", FollowUpRoute::Queue);
    wait_queue_snapshot(&mut ev, |_, queued| {
        queued.len() == 1 && queued[0].prompt_id == "B"
    })
    .await;

    // A final answer now closes admission atomically. Exercise the explicit
    // final empty lease while A is gated, before B can leave the queue.
    let (respond_to, lease) = oneshot::channel();
    h.send(SessionCommand::LeasePendingSteers {
        target: a_key.clone(),
        close_if_empty: true,
        respond_to,
    });
    let lease = timeout(Duration::from_secs(2), lease)
        .await
        .unwrap()
        .unwrap()
        .expect("A must grant the final lease");
    assert!(lease.items.is_empty());
    assert!(lease_pending(&h, a_key.clone()).await.is_none());

    let s_rx = send_prompt(
        &h,
        "S",
        "late-steer",
        FollowUpRoute::SteerCurrent {
            expected_target: a_key.clone(),
        },
    );
    wait_queue_snapshot(&mut ev, |running, queued| {
        running.as_ref() == Some(&a_key)
            && queued.len() == 2
            && queued[0].prompt_id == "B"
            && !queued[0].inject
            && queued[1].prompt_id == "S"
            && !queued[1].inject
    })
    .await;

    release_a.notify_one();
    let a_outcome = timeout(Duration::from_secs(5), a_rx)
        .await
        .expect("A oneshot timed out")
        .unwrap();
    assert_eq!(
        a_outcome,
        TurnOutcome::Completed {
            final_text: "from-a".into()
        }
    );
    timeout(Duration::from_secs(2), started_b.notified())
        .await
        .expect("B should retain its FIFO position");
    let (_, queued) = wait_queue_snapshot(&mut ev, |running, queued| {
        running.as_ref().is_some_and(|key| key.prompt_id == "B")
            && queued.len() == 1
            && queued[0].prompt_id == "S"
            && !queued[0].inject
            && !queued[0].leased
    })
    .await;
    assert_eq!(queued[0].prompt_id, "S");
    assert!(!queued[0].inject);
    let requests = probe.captured_requests();
    assert!(requests
        .iter()
        .all(|request| !request_has_text(request, "late-steer")));
    release_b.notify_one();
    assert_eq!(
        timeout(Duration::from_secs(5), b_rx)
            .await
            .unwrap()
            .unwrap(),
        TurnOutcome::Completed {
            final_text: "from-b".into()
        }
    );
    assert_eq!(
        timeout(Duration::from_secs(5), s_rx)
            .await
            .unwrap()
            .unwrap(),
        TurnOutcome::Completed {
            final_text: "from-s".into()
        }
    );
    let requests = probe.captured_requests();
    assert!(
        requests.iter().all(|request| {
            !request.items.iter().any(|item| {
                matches!(
                    item,
                    ConversationItem::User(user)
                        if user.content == "late-steer" && user.interjection
                )
            })
        }),
        "S must not be injected into A: {requests:?}"
    );
    assert!(
        requests
            .iter()
            .any(|request| request.items.iter().any(|item| {
                matches!(
                    item,
                    ConversationItem::User(user)
                        if user.content == "late-steer" && !user.interjection
                )
            })),
        "downgraded S must sample as its own turn: {requests:?}"
    );

    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn stale_expected_target_never_rebinds_to_next_turn() {
    let started_a = Arc::new(Notify::new());
    let release_a = Arc::new(Notify::new());
    let started_b = Arc::new(Notify::new());
    let (h, probe, _) = spawn_session(vec![
        ScriptedResponse::Gated {
            started: started_a.clone(),
            release: release_a.clone(),
            events: vec![completed_event("from-a")],
        },
        ScriptedResponse::Gated {
            started: started_b.clone(),
            release: Arc::new(Notify::new()),
            events: vec![completed_event("from-b")],
        },
    ])
    .await;
    let mut ev = h.subscribe().unwrap();

    let a_rx = send_prompt(&h, "A", "first", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started_a.notified())
        .await
        .expect("A should start");
    let a_key = wait_running_key(&mut ev, "A").await;

    let b_rx = send_prompt(&h, "B", "next", FollowUpRoute::Queue);
    wait_queue_snapshot(&mut ev, |_, queued| {
        queued.len() == 1 && queued[0].prompt_id == "B"
    })
    .await;
    release_a.notify_one();
    timeout(Duration::from_secs(5), a_rx)
        .await
        .expect("A oneshot timed out")
        .unwrap();
    timeout(Duration::from_secs(2), started_b.notified())
        .await
        .expect("B should start before stale S is handled");
    let b_key = wait_running_key(&mut ev, "B").await;
    assert_ne!(a_key, b_key);

    let mut s_rx = send_prompt(
        &h,
        "S",
        "stale-steer",
        FollowUpRoute::SteerCurrent {
            expected_target: a_key.clone(),
        },
    );
    let (_, queued) = wait_queue_snapshot(&mut ev, |running, queued| {
        running.as_ref() == Some(&b_key)
            && queued.len() == 1
            && queued[0].prompt_id == "S"
            && !queued[0].inject
    })
    .await;
    assert!(!queued[0].inject);

    h.send(SessionCommand::QueueSteer {
        prompt_id: "S".into(),
        expected_target: a_key,
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    while let Ok(event) = ev.try_recv() {
        if let SessionEvent::PromptQueueState { queued, .. } = event {
            assert!(
                queued.iter().all(|row| row.prompt_id != "S" || !row.inject),
                "QueueSteer with stale A must not bind B: {queued:?}"
            );
        }
    }
    assert!(matches!(
        s_rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert_steer_absent_from_turn(&probe, "next", "stale-steer");
    drop(b_rx);
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn closing_admission_publishes_no_running_key_while_still_busy() {
    let started = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![gated_until_cancel(started.clone())]).await;
    let mut ev = h.subscribe().unwrap();

    let a_rx = send_prompt(&h, "A", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("A should start");
    let a_key = wait_running_key(&mut ev, "A").await;

    let s_rx = send_prompt(
        &h,
        "S",
        "steer-me",
        FollowUpRoute::SteerCurrent {
            expected_target: a_key.clone(),
        },
    );
    wait_queue_snapshot(&mut ev, |_, queued| queued.len() == 1 && queued[0].inject).await;
    let lease = lease_pending(&h, a_key)
        .await
        .expect("active steer should lease");
    wait_queue_snapshot(&mut ev, |_, queued| queued.len() == 1 && queued[0].leased).await;

    let (cancel_tx, cancel_rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: false,
        quiet_drop: false,
        respond_to: cancel_tx,
    });
    let (running_prompt_id, running_key, queued) = wait_queue_full(&mut ev, |_, key, queued| {
        key.is_none() && queued.len() == 1 && queued[0].prompt_id == "S" && queued[0].leased
    })
    .await;
    assert!(running_key.is_none());
    assert_eq!(
        running_prompt_id.as_deref(),
        Some("A"),
        "running_prompt_id stays on the actual running turn while admission is closed"
    );
    assert!(!queued.is_empty(), "busy remains true via queued rows");

    let mut e_rx = send_prompt(&h, "E", "enter-while-closing", FollowUpRoute::Queue);
    let (running_prompt_id, running_key, queued) = wait_queue_full(&mut ev, |_, key, queued| {
        key.is_none()
            && queued.iter().any(|row| row.prompt_id == "E")
            && queued.iter().any(|row| row.prompt_id == "S" && row.leased)
    })
    .await;
    assert!(running_key.is_none());
    assert_eq!(running_prompt_id.as_deref(), Some("A"));
    assert!(queued.iter().any(|row| row.prompt_id == "E"));
    assert!(matches!(
        e_rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));

    resolve_lease(
        &h,
        lease.lease_id,
        Vec::new(),
        SteerResolveReason::Cancelled,
    );
    timeout(Duration::from_secs(5), a_rx)
        .await
        .expect("A oneshot timed out")
        .unwrap();
    timeout(Duration::from_secs(2), cancel_rx)
        .await
        .expect("cancel ack timed out")
        .unwrap();
    drop(s_rx);
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn terminal_error_preserves_targeted_steer_as_waiting() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![
        ScriptedResponse::Gated {
            started: started.clone(),
            release: release.clone(),
            events: vec![SamplingEvent::Error {
                request_id: String::new(),
                error: SamplingError::Api {
                    status: 500,
                    message: "provider exploded".into(),
                    error_code: None,
                    should_retry: Some(false),
                },
            }],
        },
        completed_text("from-s"),
    ])
    .await;
    let a_rx = send_prompt(&h, "A", "boom", FollowUpRoute::Queue);
    assert_terminal_error_downgrades_steer(h, started, release, a_rx, |message| {
        assert!(
            message.contains("HTTP 500") && message.contains("Retry later"),
            "{message}"
        );
        assert!(!message.contains("provider exploded"), "{message}");
    })
    .await;
}

#[tokio::test]
async fn terminal_error_provider_state_preserves_targeted_steer_as_waiting() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![
        ScriptedResponse::Gated {
            started: started.clone(),
            release: release.clone(),
            events: vec![oversized_provider_state_completed()],
        },
        completed_text("from-s"),
    ])
    .await;
    let a_rx = send_prompt(&h, "A", "boom", FollowUpRoute::Queue);
    assert_terminal_error_downgrades_steer(h, started, release, a_rx, |message| {
        assert!(message.contains("provider item too large"), "{message}");
    })
    .await;
}

#[tokio::test]
async fn terminal_error_tool_stop_preserves_targeted_steer_as_waiting() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (h, _, cwd) = spawn_session(vec![ScriptedResponse::Gated {
        started: started.clone(),
        release: release.clone(),
        events: vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant(
                "",
                vec![tool_call("c1", "read_file", r#"{"file_path":"README"}"#)],
            ),
        }],
    }])
    .await;
    let mut ev = h.subscribe().unwrap();
    let a_rx = send_prompt(&h, "A", "boom", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("A should start");
    let a_key = wait_running_key(&mut ev, "A").await;
    let s_rx = send_prompt(
        &h,
        "S",
        "keep-me",
        FollowUpRoute::SteerCurrent {
            expected_target: a_key,
        },
    );
    let w_rx = send_prompt(&h, "W", "wait", FollowUpRoute::Queue);
    wait_queue_snapshot(&mut ev, |_, queued| {
        queued.len() == 2
            && queued[0].prompt_id == "S"
            && queued[0].inject
            && queued[1].prompt_id == "W"
            && !queued[1].inject
    })
    .await;
    // Atomic model output must succeed; only the following tool result append fails.
    chat::persist_fault::fail_short_append_for(cwd.join("session.jsonl"));
    release.notify_one();
    let a_outcome = timeout(Duration::from_secs(5), a_rx)
        .await
        .expect("A oneshot timed out")
        .unwrap();
    match &a_outcome {
        TurnOutcome::Error { message } => {
            assert!(message.contains("injected"), "{a_outcome:?}");
        }
        other => panic!("{other:?}"),
    }
    let (running, queued) = wait_queue_state(&mut ev, |running, queued| {
        queued.iter().all(|row| !row.inject && !row.leased)
            && ((running.as_deref() == Some("S") && queued.iter().any(|row| row.prompt_id == "W"))
                || queued
                    .windows(2)
                    .any(|pair| pair[0].prompt_id == "S" && pair[1].prompt_id == "W"))
    })
    .await;
    assert!(
        running.as_deref() == Some("S") || queued.iter().any(|row| row.prompt_id == "S"),
        "S must keep its deque slot after tool-stop error, running={running:?} queued={queued:?}"
    );
    assert!(
        queued.iter().any(|row| row.prompt_id == "W") || running.as_deref() == Some("W"),
        "W must remain after S: running={running:?} queued={queued:?}"
    );
    let s_outcome = timeout(Duration::from_secs(5), s_rx)
        .await
        .expect("S oneshot timed out")
        .unwrap();
    assert!(
        !matches!(s_outcome, TurnOutcome::Steered { .. }),
        "tool-stop must not consume S as Steered: {s_outcome:?}"
    );
    drop(w_rx);
    h.close().await;
}

#[tokio::test]
async fn finish_waits_for_active_lease_resolution() {
    let started_a = Arc::new(Notify::new());
    let release_a = Arc::new(Notify::new());
    let started_b = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![
        ScriptedResponse::Gated {
            started: started_a.clone(),
            release: release_a.clone(),
            events: vec![completed_event("from-a")],
        },
        ScriptedResponse::Gated {
            started: started_b.clone(),
            release: Arc::new(Notify::new()),
            events: vec![completed_event("from-b")],
        },
    ])
    .await;
    let mut ev = h.subscribe().unwrap();

    let mut a_rx = send_prompt(&h, "A", "first", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started_a.notified())
        .await
        .expect("A should start");
    let a_key = wait_running_key(&mut ev, "A").await;

    let mut s_rx = send_prompt(
        &h,
        "S",
        "steer-me",
        FollowUpRoute::SteerCurrent {
            expected_target: a_key.clone(),
        },
    );
    let mut b_rx = send_prompt(&h, "B", "next", FollowUpRoute::Queue);
    wait_queue_snapshot(&mut ev, |_, queued| {
        queued.len() == 2 && queued[0].prompt_id == "S" && queued[1].prompt_id == "B"
    })
    .await;
    let lease = lease_pending(&h, a_key.clone())
        .await
        .expect("S should lease");
    wait_queue_snapshot(&mut ev, |running, queued| {
        running.as_ref() == Some(&a_key)
            && queued.iter().any(|row| row.prompt_id == "S" && row.leased)
            && queued.iter().any(|row| row.prompt_id == "B")
    })
    .await;

    release_a.notify_one();
    // The actor defers the finish check itself while S is leased. The
    // persisted answer precedes that check, but admission is still open.
    timeout(Duration::from_secs(2), async {
        loop {
            if h.items()
                .await
                .unwrap()
                .iter()
                .any(|item| matches!(item, ConversationItem::Assistant(a) if a.content == "from-a"))
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("A should persist its answer while S is leased");
    assert_eq!(h.running_turn().as_ref(), Some(&a_key));
    assert!(matches!(
        b_rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert!(matches!(
        a_rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert!(matches!(
        s_rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));

    resolve_lease(
        &h,
        lease.lease_id,
        vec!["S".into()],
        SteerResolveReason::Completed,
    );
    wait_queue_full(&mut ev, |prompt, running, queued| {
        prompt.as_deref() == Some("A")
            && running.is_none()
            && queued.len() == 1
            && queued[0].prompt_id == "B"
    })
    .await;
    let s_outcome = timeout(Duration::from_secs(5), s_rx)
        .await
        .expect("S oneshot timed out")
        .unwrap();
    assert_eq!(
        s_outcome,
        TurnOutcome::Steered {
            target_prompt_id: "A".into()
        }
    );
    let a_outcome = timeout(Duration::from_secs(5), a_rx)
        .await
        .expect("A oneshot timed out")
        .unwrap();
    assert_eq!(
        a_outcome,
        TurnOutcome::Completed {
            final_text: "from-a".into()
        }
    );
    timeout(Duration::from_secs(2), started_b.notified())
        .await
        .expect("B must start only after lease resolve");
    drop(b_rx);
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn actor_rejects_stale_mutation_of_leased_row() {
    let started = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![gated_until_cancel(started.clone())]).await;
    let mut ev = h.subscribe().unwrap();

    let _a_rx = send_prompt(&h, "A", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("A should start");
    let a_key = wait_running_key(&mut ev, "A").await;

    let _w_rx = send_prompt(&h, "W", "waiting", FollowUpRoute::Queue);
    let mut s_rx = send_prompt(
        &h,
        "S",
        "steer-me",
        FollowUpRoute::SteerCurrent {
            expected_target: a_key.clone(),
        },
    );
    wait_queue_snapshot(&mut ev, |_, queued| {
        queued.len() == 2 && queued[0].prompt_id == "S" && queued[1].prompt_id == "W"
    })
    .await;
    let lease = lease_pending(&h, a_key.clone())
        .await
        .expect("S should lease");
    wait_queue_snapshot(&mut ev, |_, queued| queued[0].leased).await;

    h.send(SessionCommand::QueueEditDeferred {
        prompt_id: "S".into(),
        text: "must not replace leased".into(),
        image_spans: Vec::new(),
    });
    h.send(SessionCommand::QueueRemove {
        prompt_id: "S".into(),
    });
    let (take_tx, take_rx) = oneshot::channel();
    h.send(SessionCommand::QueueTake {
        prompt_id: "S".into(),
        respond_to: take_tx,
    });
    let taken = timeout(Duration::from_secs(2), take_rx)
        .await
        .expect("take oneshot timed out")
        .unwrap();
    assert_eq!(taken, None);
    h.send(SessionCommand::QueueReorder {
        prompt_id: "S".into(),
        delta: -1,
    });
    h.send(SessionCommand::QueueReorder {
        prompt_id: "W".into(),
        delta: 1,
    });
    h.send(SessionCommand::QueueSendNow {
        prompt_id: "S".into(),
    });
    h.send(SessionCommand::QueueInterrupt {
        prompt_id: "S".into(),
        expected_target: a_key.clone(),
    });
    h.send(SessionCommand::QueueSteer {
        prompt_id: "S".into(),
        expected_target: a_key,
    });

    let _z_rx = send_prompt(&h, "Z", "force-publish", FollowUpRoute::Queue);
    let (_, queued) = wait_queue_snapshot(&mut ev, |running, queued| {
        running.as_ref().is_some_and(|key| key.prompt_id == "A")
            && queued.len() == 3
            && queued[0].prompt_id == "S"
            && queued[1].prompt_id == "W"
            && queued[2].prompt_id == "Z"
            && queued[0].inject
            && queued[0].leased
    })
    .await;
    assert_eq!(
        queued
            .iter()
            .map(|row| row.prompt_id.as_str())
            .collect::<Vec<_>>(),
        ["S", "W", "Z"]
    );
    assert_eq!(queued[0].text, "steer-me");
    assert!(queued[0].inject && queued[0].leased);
    assert!(matches!(
        s_rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    resolve_lease(
        &h,
        lease.lease_id,
        Vec::new(),
        SteerResolveReason::Cancelled,
    );
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn steer_injects_after_tool_batch_not_during_sample() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (h, probe, _) = spawn_session_with(
        vec![
            ScriptedResponse::Gated {
                started: started.clone(),
                release: release.clone(),
                events: vec![SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::assistant(
                        "",
                        vec![tool_call("c1", "bash", r#"{"command":"true"}"#)],
                    ),
                }],
            },
            completed_text("after-steer"),
        ],
        Arc::new(AtomicPermission::allow_all()),
    )
    .await;
    let mut ev = h.subscribe().unwrap();
    let a_rx = send_prompt(&h, "A", "first", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("A sample should start");
    let a_key = wait_running_key(&mut ev, "A").await;
    let first = probe.captured_requests();
    assert_eq!(first.len(), 1);
    assert!(
        !request_has_text(&first[0], "steer-me"),
        "first sample must not include the steer"
    );

    let s_rx = send_prompt(
        &h,
        "S",
        "steer-me",
        FollowUpRoute::SteerCurrent {
            expected_target: a_key.clone(),
        },
    );
    wait_queue_snapshot(&mut ev, |running, queued| {
        running.as_ref() == Some(&a_key)
            && queued.len() == 1
            && queued[0].prompt_id == "S"
            && queued[0].inject
    })
    .await;

    release.notify_one();
    let a_outcome = timeout(Duration::from_secs(5), a_rx)
        .await
        .expect("A oneshot timed out")
        .unwrap();
    assert_eq!(
        a_outcome,
        TurnOutcome::Completed {
            final_text: "after-steer".into()
        }
    );
    let s_outcome = timeout(Duration::from_secs(2), s_rx)
        .await
        .expect("S oneshot timed out")
        .unwrap();
    assert_eq!(
        s_outcome,
        TurnOutcome::Steered {
            target_prompt_id: "A".into()
        }
    );

    let requests = probe.captured_requests();
    assert!(
        requests.len() >= 2,
        "expected a second sample after inject, got {}",
        requests.len()
    );
    let second = &requests[1];
    assert!(
        has_interjection_reminder(&second.items),
        "second sample must include the interjection reminder: {:?}",
        second.items
    );
    let steer_user = find_user(&second.items, "steer-me").expect("User steer-me");
    assert_eq!(steer_user.prompt_index, None);
    assert!(steer_user.interjection);

    while let Ok(Some(event)) = timeout(Duration::from_millis(50), ev.recv()).await {
        if let SessionEvent::TurnEnded { prompt_id, .. } = &event {
            assert_ne!(prompt_id, "S", "S must not TurnEnded");
        }
    }
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn opening_mention_stays_on_indexed_user_steer_mention_on_interjection() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (h, probe, chat, cwd) = spawn_session_with_chat_context_perm(
        vec![
            ScriptedResponse::Gated {
                started: started.clone(),
                release: release.clone(),
                events: vec![SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::assistant(
                        "",
                        vec![tool_call("c1", "bash", r#"{"command":"true"}"#)],
                    ),
                }],
            },
            completed_text("after-steer"),
            completed_compact_summary("sum"),
        ],
        128_000,
        Arc::new(AtomicPermission::allow_all()),
    )
    .await;
    std::fs::write(cwd.join("open.txt"), "open-body\n").unwrap();
    std::fs::write(cwd.join("steer.txt"), "steer-body\n").unwrap();

    let mut ev = h.subscribe().unwrap();
    let a_rx = send_prompt(&h, "A", "see @open.txt", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("A sample should start");
    let a_key = wait_running_key(&mut ev, "A").await;

    let first = probe.captured_requests();
    assert_eq!(first.len(), 1);
    let first_open = first[0]
        .items
        .iter()
        .find_map(|item| match item {
            ConversationItem::User(user) if user.prompt_index.is_some() && !user.interjection => {
                Some(user)
            }
            _ => None,
        })
        .expect("indexed opening user on first sample");
    assert!(
        first_open
            .content
            .contains("<attached_file path=\"open.txt\">")
            && first_open.content.contains("open-body"),
        "opening @ must attach on the indexed user: {}",
        first_open.content
    );
    assert!(
        !first_open.content.contains("steer.txt"),
        "first sample must not include the steer file"
    );

    let s_rx = send_prompt(
        &h,
        "S",
        "also @steer.txt",
        FollowUpRoute::SteerCurrent {
            expected_target: a_key.clone(),
        },
    );
    wait_queue_snapshot(&mut ev, |running, queued| {
        running.as_ref() == Some(&a_key)
            && queued.len() == 1
            && queued[0].prompt_id == "S"
            && queued[0].inject
    })
    .await;

    release.notify_one();
    let a_outcome = timeout(Duration::from_secs(5), a_rx)
        .await
        .expect("A oneshot timed out")
        .unwrap();
    assert_eq!(
        a_outcome,
        TurnOutcome::Completed {
            final_text: "after-steer".into()
        }
    );
    let s_outcome = timeout(Duration::from_secs(2), s_rx)
        .await
        .expect("S oneshot timed out")
        .unwrap();
    assert_eq!(
        s_outcome,
        TurnOutcome::Steered {
            target_prompt_id: "A".into()
        }
    );

    let requests = probe.captured_requests();
    assert!(
        requests.len() >= 2,
        "expected a second sample after inject, got {}",
        requests.len()
    );
    let second = &requests[1];
    let opening = second
        .items
        .iter()
        .find_map(|item| match item {
            ConversationItem::User(user) if user.prompt_index.is_some() && !user.interjection => {
                Some(user)
            }
            _ => None,
        })
        .expect("indexed opening user on second sample");
    assert!(
        opening.content.contains("see @open.txt")
            && opening
                .content
                .contains("<attached_file path=\"open.txt\">")
            && opening.content.contains("open-body"),
        "opening @ must stay on the indexed user: {}",
        opening.content
    );
    assert!(
        !opening.content.contains("steer.txt"),
        "opening user must not receive the steer attach: {}",
        opening.content
    );
    let steer_user = second
        .items
        .iter()
        .find_map(|item| match item {
            ConversationItem::User(user) if user.interjection => Some(user),
            _ => None,
        })
        .expect("explicit interjection user");
    assert_eq!(steer_user.prompt_index, None);
    assert!(
        steer_user.content.contains("@steer.txt")
            && steer_user
                .content
                .contains("<attached_file path=\"steer.txt\">")
            && steer_user.content.contains("steer-body"),
        "steer @ must bind to the interjection user: {}",
        steer_user.content
    );
    assert!(
        !steer_user.content.contains("open.txt"),
        "steer user must not receive the opening attach: {}",
        steer_user.content
    );

    assert_eq!(compact_and_wait(&h).await, Ok(true));
    let items = chat.items().await.unwrap();
    let opening_idx = items
        .iter()
        .position(|item| {
            matches!(
                item,
                ConversationItem::User(user)
                    if user.prompt_index.is_some() && !user.interjection && !item.is_environment_context()
            )
        })
        .expect("compact must keep the indexed opening user");
    match &items[opening_idx] {
        ConversationItem::User(user) => {
            assert!(
                user.content.contains("see @open.txt"),
                "compacted opening user must keep the @ token: {}",
                user.content
            );
            assert!(
                !user.content.contains("<attached_file"),
                "opening attach is sample-only: {}",
                user.content
            );
        }
        other => panic!("{other:?}"),
    }
    assert!(items.iter().any(|item| matches!(
        item,
        ConversationItem::User(user)
            if user.interjection
                && user.prompt_index.is_none()
                && user.content.contains("<attached_file path=\"steer.txt\">")
    )));
    assert!(has_interjection_reminder(&items));
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn steer_before_completed_continues_turn() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (h, probe, _) = spawn_session(vec![
        ScriptedResponse::Gated {
            started: started.clone(),
            release: release.clone(),
            events: vec![completed_event("draft")],
        },
        completed_text("done"),
    ])
    .await;
    let mut ev = h.subscribe().unwrap();
    let a_rx = send_prompt(&h, "A", "first", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("A sample should start");
    let a_key = wait_running_key(&mut ev, "A").await;
    let s_rx = send_prompt(
        &h,
        "S",
        "steer-me",
        FollowUpRoute::SteerCurrent {
            expected_target: a_key.clone(),
        },
    );
    wait_queue_snapshot(&mut ev, |_, queued| {
        queued.len() == 1 && queued[0].prompt_id == "S" && queued[0].inject
    })
    .await;

    release.notify_one();
    let a_outcome = timeout(Duration::from_secs(5), a_rx)
        .await
        .expect("A oneshot timed out")
        .unwrap();
    assert_eq!(
        a_outcome,
        TurnOutcome::Completed {
            final_text: "done".into()
        }
    );
    assert_eq!(
        timeout(Duration::from_secs(2), s_rx)
            .await
            .expect("S oneshot timed out")
            .unwrap(),
        TurnOutcome::Steered {
            target_prompt_id: "A".into()
        }
    );
    let requests = probe.captured_requests();
    assert_eq!(requests.len(), 2, "must sample a second time after inject");
    assert!(find_user(&requests[1].items, "steer-me").is_some());
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn stationarity_hard_stop_injects_first() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (h, probe, _) = spawn_session_with(
        vec![
            bash_true("c1", "true"),
            bash_true("c2", "true"),
            bash_true("c3", "true"),
            ScriptedResponse::Gated {
                started: started.clone(),
                release: release.clone(),
                events: vec![SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::assistant(
                        "",
                        vec![tool_call("c4", "bash", r#"{"command":"true"}"#)],
                    ),
                }],
            },
            completed_text("stopped"),
        ],
        Arc::new(AtomicPermission::allow_all()),
    )
    .await;
    let mut ev = h.subscribe().unwrap();
    let a_rx = send_prompt(&h, "A", "loop", FollowUpRoute::Queue);
    timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("fourth identical sample should start");
    let a_key = wait_running_key(&mut ev, "A").await;
    let s_rx = send_prompt(
        &h,
        "S",
        "stop",
        FollowUpRoute::SteerCurrent {
            expected_target: a_key.clone(),
        },
    );
    wait_queue_snapshot(&mut ev, |_, queued| {
        queued.len() == 1 && queued[0].prompt_id == "S" && queued[0].inject
    })
    .await;
    release.notify_one();
    let a_outcome = timeout(Duration::from_secs(5), a_rx)
        .await
        .expect("A oneshot timed out")
        .unwrap();
    assert_ne!(a_outcome, TurnOutcome::StationarityEnded);
    assert_eq!(
        a_outcome,
        TurnOutcome::Completed {
            final_text: "stopped".into()
        }
    );
    assert_eq!(
        timeout(Duration::from_secs(2), s_rx)
            .await
            .expect("S oneshot timed out")
            .unwrap(),
        TurnOutcome::Steered {
            target_prompt_id: "A".into()
        }
    );
    let requests = probe.captured_requests();
    let last = requests.last().expect("sample after inject");
    let stop_user = find_user(&last.items, "stop").expect("model must see User stop");
    assert_eq!(stop_user.prompt_index, None);
    assert!(stop_user.interjection);
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn inject_persist_failure_preserves_unwritten_in_place() {
    let after_persist = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (h, _, chat) = spawn_session_with_chat(vec![
        ScriptedResponse::Gated {
            started: started.clone(),
            release: release.clone(),
            events: vec![completed_event("draft")],
        },
        completed_text("should-not-run"),
    ])
    .await;
    h.set_inject_test_pause(Some(InjectTestPause {
        after_lease: None,
        after_persist: Some(after_persist.clone()),
        after_empty_lease: None,
        after_usage: None,
        after_config_commit: None,
        resume: resume.clone(),
    }));
    let mut ev = h.subscribe().unwrap();
    let a_rx = send_prompt(&h, "A", "first", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("A sample should start");
    let a_key = wait_running_key(&mut ev, "A").await;
    let s1_rx = send_prompt(
        &h,
        "S1",
        "steer-one",
        FollowUpRoute::SteerCurrent {
            expected_target: a_key.clone(),
        },
    );
    let mut s2_rx = send_prompt(
        &h,
        "S2",
        "steer-two",
        FollowUpRoute::SteerCurrent {
            expected_target: a_key.clone(),
        },
    );
    let mut w_rx = send_prompt(&h, "W", "wait", FollowUpRoute::Queue);
    wait_queue_snapshot(&mut ev, |_, queued| {
        queued.len() == 3
            && queued[0].prompt_id == "S1"
            && queued[1].prompt_id == "S2"
            && queued[2].prompt_id == "W"
            && queued[0].inject
            && queued[1].inject
            && !queued[2].inject
    })
    .await;
    release.notify_one();
    timeout(Duration::from_secs(2), after_persist.notified())
        .await
        .expect("S1 batch should persist");
    chat::persist_fault::fail_atomic_replace_for(h.session_path());
    resume.notify_one();

    let a_outcome = timeout(Duration::from_secs(5), a_rx)
        .await
        .expect("A oneshot timed out")
        .unwrap();
    assert!(
        matches!(a_outcome, TurnOutcome::Error { .. }),
        "{a_outcome:?}"
    );
    assert_eq!(
        timeout(Duration::from_secs(2), s1_rx)
            .await
            .expect("S1 oneshot timed out")
            .unwrap(),
        TurnOutcome::Steered {
            target_prompt_id: "A".into()
        }
    );
    assert!(
        !matches!(s2_rx.try_recv(), Ok(TurnOutcome::Steered { .. })),
        "S2 must not be Steered after a failed batch"
    );
    assert!(matches!(
        w_rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));

    let items = chat.items().await.unwrap();
    assert!(find_user(&items, "steer-one").is_some());
    assert!(has_interjection_reminder(&items));
    assert!(
        !items.iter().any(|item| matches!(
            item,
            ConversationItem::User(user) if user.content == "steer-two" && user.interjection
        )),
        "S2 inject User must not be visible: {items:?}"
    );
    let reminder_count = items
        .iter()
        .filter(|item| {
            matches!(
                item,
                ConversationItem::SystemReminder(reminder)
                    if reminder.content.starts_with(INTERJECTION_NOTE)
            )
        })
        .count();
    assert_eq!(reminder_count, 1, "S2 reminder must not be visible");
    let disk = jsonl_conversation_items(&h.session_path());
    assert!(find_user(&disk, "steer-one").is_some());
    assert!(
        !disk.iter().any(|item| matches!(
            item,
            ConversationItem::User(user) if user.content == "steer-two" && user.interjection
        )),
        "S2 inject User must not appear in JSONL"
    );

    let (running_id, queued) = wait_queue_state(&mut ev, |running, queued| {
        queued.iter().any(|row| row.prompt_id == "W" && !row.inject)
            && (running.as_deref() == Some("S2")
                || queued
                    .iter()
                    .any(|row| row.prompt_id == "S2" && !row.inject))
    })
    .await;
    assert!(
        queued.iter().all(|row| !row.inject && !row.leased),
        "failed/unwritten rows must be ordinary waiting: {queued:?}"
    );
    assert!(
        running_id.as_deref() == Some("S2") || queued.iter().any(|row| row.prompt_id == "S2"),
        "S2 must stay in place as waiting or start as a normal turn, running={running_id:?} queued={queued:?}"
    );
    h.close().await;
}

#[tokio::test]
async fn atomic_batch_never_leaves_orphan_reminder() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (h, _, chat) = spawn_session_with_chat(vec![ScriptedResponse::Gated {
        started: started.clone(),
        release: release.clone(),
        events: vec![completed_event("draft")],
    }])
    .await;
    let mut ev = h.subscribe().unwrap();
    let a_rx = send_prompt(&h, "A", "first", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("A sample should start");
    let a_key = wait_running_key(&mut ev, "A").await;
    let mut s_rx = send_prompt(
        &h,
        "S",
        "orphan-me",
        FollowUpRoute::SteerCurrent {
            expected_target: a_key.clone(),
        },
    );
    wait_queue_snapshot(&mut ev, |_, queued| {
        queued.len() == 1 && queued[0].prompt_id == "S" && queued[0].inject
    })
    .await;
    chat::persist_fault::fail_atomic_replace_for(h.session_path());
    release.notify_one();
    let a_outcome = timeout(Duration::from_secs(5), a_rx)
        .await
        .expect("A oneshot timed out")
        .unwrap();
    assert!(
        matches!(a_outcome, TurnOutcome::Error { .. }),
        "{a_outcome:?}"
    );
    assert!(matches!(
        s_rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    let items = chat.items().await.unwrap();
    assert!(!has_interjection_reminder(&items), "{items:?}");
    assert!(
        !items.iter().any(|item| matches!(
            item,
            ConversationItem::User(user) if user.content == "orphan-me" && user.interjection
        )),
        "batch must not expose an interjection User: {items:?}"
    );
    let disk = jsonl_conversation_items(&h.session_path());
    assert!(!has_interjection_reminder(&disk));
    assert!(!disk.iter().any(|item| matches!(
        item,
        ConversationItem::User(user) if user.content == "orphan-me" && user.interjection
    )));
    h.close().await;
}

#[tokio::test]
async fn cancel_after_lease_before_batch_rolls_back_or_cancels() {
    let after_lease = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (h, _, chat) = spawn_session_with_chat(vec![ScriptedResponse::Gated {
        started: started.clone(),
        release: release.clone(),
        events: vec![completed_event("draft")],
    }])
    .await;
    h.set_inject_test_pause(Some(InjectTestPause {
        after_lease: Some(after_lease.clone()),
        after_persist: None,
        after_empty_lease: None,
        after_usage: None,
        after_config_commit: None,
        resume: resume.clone(),
    }));
    let mut ev = h.subscribe().unwrap();
    let a_rx = send_prompt(&h, "A", "first", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("A sample should start");
    let a_key = wait_running_key(&mut ev, "A").await;
    let s_rx = send_prompt(
        &h,
        "S",
        "steer-me",
        FollowUpRoute::SteerCurrent {
            expected_target: a_key.clone(),
        },
    );
    wait_queue_snapshot(&mut ev, |_, queued| {
        queued.len() == 1 && queued[0].prompt_id == "S" && queued[0].inject
    })
    .await;
    release.notify_one();
    timeout(Duration::from_secs(2), after_lease.notified())
        .await
        .expect("lease should pause before batch");
    let (cancel_tx, _cancel_rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: false,
        respond_to: cancel_tx,
    });
    wait_queue_full(&mut ev, |_, running_key, queued| {
        running_key.is_none() && queued.len() == 1 && queued[0].prompt_id == "S" && queued[0].leased
    })
    .await;
    resume.notify_one();
    assert_eq!(
        timeout(Duration::from_secs(5), s_rx)
            .await
            .expect("S oneshot timed out")
            .unwrap(),
        TurnOutcome::Cancelled
    );
    let a_outcome = timeout(Duration::from_secs(5), a_rx)
        .await
        .expect("A oneshot timed out")
        .unwrap();
    assert_eq!(a_outcome, TurnOutcome::Cancelled);
    let items = chat.items().await.unwrap();
    assert!(!has_interjection_reminder(&items));
    assert!(find_user(&items, "steer-me").is_none());
    let disk = jsonl_conversation_items(&h.session_path());
    assert!(find_user(&disk, "steer-me").is_none());
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn send_now_after_lease_does_not_inject_old_turn() {
    let after_lease = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let started_a = Arc::new(Notify::new());
    let release_a = Arc::new(Notify::new());
    let started_w = Arc::new(Notify::new());
    let release_w = Arc::new(Notify::new());
    let (h, probe, _) = spawn_session(vec![
        ScriptedResponse::Gated {
            started: started_a.clone(),
            release: release_a.clone(),
            events: vec![completed_event("draft")],
        },
        ScriptedResponse::Gated {
            started: started_w.clone(),
            release: release_w.clone(),
            events: vec![completed_event("from-w")],
        },
    ])
    .await;
    h.set_inject_test_pause(Some(InjectTestPause {
        after_lease: Some(after_lease.clone()),
        after_persist: None,
        after_empty_lease: None,
        after_usage: None,
        after_config_commit: None,
        resume: resume.clone(),
    }));
    let mut ev = h.subscribe().unwrap();
    let a_rx = send_prompt(&h, "A", "first", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started_a.notified())
        .await
        .expect("A sample should start");
    let a_key = wait_running_key(&mut ev, "A").await;
    let w_rx = send_prompt(&h, "W", "send-now", FollowUpRoute::Queue);
    let mut s_rx = send_prompt(
        &h,
        "S",
        "steer-me",
        FollowUpRoute::SteerCurrent {
            expected_target: a_key.clone(),
        },
    );
    wait_queue_snapshot(&mut ev, |_, queued| {
        queued.len() == 2
            && queued[0].prompt_id == "S"
            && queued[0].inject
            && queued[1].prompt_id == "W"
            && !queued[1].inject
    })
    .await;
    release_a.notify_one();
    timeout(Duration::from_secs(2), after_lease.notified())
        .await
        .expect("lease should pause before batch");
    h.send(SessionCommand::QueueSendNow {
        prompt_id: "W".into(),
    });
    wait_queue_full(&mut ev, |_, running_key, queued| {
        running_key.is_none()
            && queued.len() == 2
            && queued[0].prompt_id == "S"
            && queued[0].leased
            && queued[1].prompt_id == "W"
    })
    .await;
    resume.notify_one();
    assert_eq!(
        timeout(Duration::from_secs(5), a_rx)
            .await
            .expect("A oneshot timed out")
            .unwrap(),
        TurnOutcome::Cancelled
    );
    timeout(Duration::from_secs(2), started_w.notified())
        .await
        .expect("W should start");
    let w_requests: Vec<_> = probe
        .captured_requests()
        .into_iter()
        .filter(|request| request_has_text(request, "send-now"))
        .collect();
    assert!(!w_requests.is_empty(), "W must sample as a new turn");
    assert!(
        w_requests
            .iter()
            .all(|request| !request_has_text(request, "steer-me")
                && !has_interjection_reminder(&request.items)),
        "S must be absent from W's first request"
    );
    let (_, queued) = wait_queue_snapshot(&mut ev, |running, queued| {
        running.as_ref().is_some_and(|key| key.prompt_id == "W")
            && queued.len() == 1
            && queued[0].prompt_id == "S"
            && !queued[0].inject
    })
    .await;
    assert!(!queued[0].inject && !queued[0].leased);
    assert!(matches!(
        s_rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    release_w.notify_one();
    assert_eq!(
        timeout(Duration::from_secs(5), w_rx)
            .await
            .expect("W oneshot timed out")
            .unwrap(),
        TurnOutcome::Completed {
            final_text: "from-w".into()
        }
    );
    h.close().await;
}

#[tokio::test]
async fn cancel_after_batch_commit_before_resolve_keeps_steered_once() {
    let after_persist = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (h, _, chat) = spawn_session_with_chat(vec![ScriptedResponse::Gated {
        started: started.clone(),
        release: release.clone(),
        events: vec![completed_event("draft")],
    }])
    .await;
    h.set_inject_test_pause(Some(InjectTestPause {
        after_lease: None,
        after_persist: Some(after_persist.clone()),
        after_empty_lease: None,
        after_usage: None,
        after_config_commit: None,
        resume: resume.clone(),
    }));
    let mut ev = h.subscribe().unwrap();
    let a_rx = send_prompt(&h, "A", "first", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("A sample should start");
    let a_key = wait_running_key(&mut ev, "A").await;
    let s_rx = send_prompt(
        &h,
        "S",
        "steer-me",
        FollowUpRoute::SteerCurrent {
            expected_target: a_key.clone(),
        },
    );
    wait_queue_snapshot(&mut ev, |_, queued| {
        queued.len() == 1 && queued[0].prompt_id == "S" && queued[0].inject
    })
    .await;
    release.notify_one();
    timeout(Duration::from_secs(2), after_persist.notified())
        .await
        .expect("batch should persist before resolve");
    let (cancel_tx, _cancel_rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: false,
        respond_to: cancel_tx,
    });
    wait_queue_full(&mut ev, |_, running_key, queued| {
        running_key.is_none() && queued.len() == 1 && queued[0].prompt_id == "S" && queued[0].leased
    })
    .await;
    resume.notify_one();
    let s_outcome = timeout(Duration::from_secs(5), s_rx)
        .await
        .expect("S oneshot timed out")
        .unwrap();
    assert_eq!(
        s_outcome,
        TurnOutcome::Steered {
            target_prompt_id: "A".into()
        }
    );
    timeout(Duration::from_secs(5), a_rx)
        .await
        .expect("A oneshot timed out")
        .unwrap();
    let items = chat.items().await.unwrap();
    assert!(find_user(&items, "steer-me").is_some());
    wait_queue_snapshot(&mut ev, |_, queued| queued.is_empty()).await;
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn send_now_after_batch_commit_before_resolve_keeps_steered_once() {
    let after_persist = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let started_a = Arc::new(Notify::new());
    let release_a = Arc::new(Notify::new());
    let started_w = Arc::new(Notify::new());
    let release_w = Arc::new(Notify::new());
    let (h, probe, chat) = spawn_session_with_chat(vec![
        ScriptedResponse::Gated {
            started: started_a.clone(),
            release: release_a.clone(),
            events: vec![completed_event("draft")],
        },
        ScriptedResponse::Gated {
            started: started_w.clone(),
            release: release_w.clone(),
            events: vec![completed_event("from-w")],
        },
    ])
    .await;
    h.set_inject_test_pause(Some(InjectTestPause {
        after_lease: None,
        after_persist: Some(after_persist.clone()),
        after_empty_lease: None,
        after_usage: None,
        after_config_commit: None,
        resume: resume.clone(),
    }));
    let mut ev = h.subscribe().unwrap();
    let a_rx = send_prompt(&h, "A", "first", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started_a.notified())
        .await
        .expect("A sample should start");
    let a_key = wait_running_key(&mut ev, "A").await;
    let w_rx = send_prompt(&h, "W", "send-now", FollowUpRoute::Queue);
    let s_rx = send_prompt(
        &h,
        "S",
        "steer-me",
        FollowUpRoute::SteerCurrent {
            expected_target: a_key.clone(),
        },
    );
    wait_queue_snapshot(&mut ev, |_, queued| {
        queued.len() == 2
            && queued[0].prompt_id == "S"
            && queued[0].inject
            && queued[1].prompt_id == "W"
            && !queued[1].inject
    })
    .await;
    release_a.notify_one();
    timeout(Duration::from_secs(2), after_persist.notified())
        .await
        .expect("batch should persist before resolve");
    h.send(SessionCommand::QueueSendNow {
        prompt_id: "W".into(),
    });
    wait_queue_full(&mut ev, |_, running_key, queued| {
        running_key.is_none()
            && queued.len() == 2
            && queued[0].prompt_id == "S"
            && queued[0].leased
            && queued[1].prompt_id == "W"
    })
    .await;
    resume.notify_one();
    let s_outcome = timeout(Duration::from_secs(5), s_rx)
        .await
        .expect("S oneshot timed out")
        .unwrap();
    assert_eq!(
        s_outcome,
        TurnOutcome::Steered {
            target_prompt_id: "A".into()
        }
    );
    assert_eq!(
        timeout(Duration::from_secs(5), a_rx)
            .await
            .expect("A oneshot timed out")
            .unwrap(),
        TurnOutcome::Cancelled
    );
    timeout(Duration::from_secs(2), started_w.notified())
        .await
        .expect("W should start after send-now");
    let w_requests: Vec<_> = probe
        .captured_requests()
        .into_iter()
        .filter(|request| request_has_text(request, "send-now"))
        .collect();
    assert!(!w_requests.is_empty(), "W must sample as a new turn");
    assert!(
        w_requests.iter().any(|request| {
            request.items.iter().any(|item| {
                matches!(
                    item,
                    ConversationItem::User(user)
                        if user.content == "steer-me" && user.interjection
                )
            })
        }),
        "persisted S must remain in history for W: {w_requests:?}"
    );
    let (_, queued) = wait_queue_snapshot(&mut ev, |running, queued| {
        running.as_ref().is_some_and(|key| key.prompt_id == "W")
            && queued.iter().all(|row| row.prompt_id != "S")
    })
    .await;
    assert!(
        queued.iter().all(|row| row.prompt_id != "S"),
        "persisted S must not be requeued: {queued:?}"
    );
    let items = chat.items().await.unwrap();
    assert!(find_user(&items, "steer-me").is_some());
    let disk = jsonl_conversation_items(&h.session_path());
    assert!(find_user(&disk, "steer-me").is_some());
    release_w.notify_one();
    assert_eq!(
        timeout(Duration::from_secs(5), w_rx)
            .await
            .expect("W oneshot timed out")
            .unwrap(),
        TurnOutcome::Completed {
            final_text: "from-w".into()
        }
    );
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn inject_pause_is_session_local() {
    let after_lease = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let started_a = Arc::new(Notify::new());
    let release_a = Arc::new(Notify::new());
    let started_b = Arc::new(Notify::new());
    let release_b = Arc::new(Notify::new());
    let (a, _, _) = spawn_session(vec![ScriptedResponse::Gated {
        started: started_a.clone(),
        release: release_a.clone(),
        events: vec![completed_event("draft")],
    }])
    .await;
    let (b, _, _) = spawn_session(vec![
        ScriptedResponse::Gated {
            started: started_b.clone(),
            release: release_b.clone(),
            events: vec![completed_event("draft")],
        },
        completed_text("b-done"),
    ])
    .await;
    a.set_inject_test_pause(Some(InjectTestPause {
        after_lease: Some(after_lease.clone()),
        after_persist: None,
        after_empty_lease: None,
        after_usage: None,
        after_config_commit: None,
        resume: resume.clone(),
    }));

    let mut ev_a = a.subscribe().unwrap();
    let mut ev_b = b.subscribe().unwrap();
    let mut a_rx = send_prompt(&a, "A", "first", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started_a.notified())
        .await
        .expect("A sample should start");
    let a_key = wait_running_key(&mut ev_a, "A").await;
    let _sa_rx = send_prompt(
        &a,
        "SA",
        "steer-a",
        FollowUpRoute::SteerCurrent {
            expected_target: a_key.clone(),
        },
    );
    wait_queue_snapshot(&mut ev_a, |_, queued| {
        queued.len() == 1 && queued[0].prompt_id == "SA" && queued[0].inject
    })
    .await;
    release_a.notify_one();
    timeout(Duration::from_secs(2), after_lease.notified())
        .await
        .expect("A should pause after lease");

    let b_rx = send_prompt(&b, "B", "first", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started_b.notified())
        .await
        .expect("B sample should start");
    let b_key = wait_running_key(&mut ev_b, "B").await;
    let sb_rx = send_prompt(
        &b,
        "SB",
        "steer-b",
        FollowUpRoute::SteerCurrent {
            expected_target: b_key.clone(),
        },
    );
    wait_queue_snapshot(&mut ev_b, |_, queued| {
        queued.len() == 1 && queued[0].prompt_id == "SB" && queued[0].inject
    })
    .await;
    release_b.notify_one();
    assert_eq!(
        timeout(Duration::from_secs(5), b_rx)
            .await
            .expect("B must not wait for A's inject pause")
            .unwrap(),
        TurnOutcome::Completed {
            final_text: "b-done".into()
        }
    );
    assert_eq!(
        timeout(Duration::from_secs(2), sb_rx)
            .await
            .expect("SB oneshot timed out")
            .unwrap(),
        TurnOutcome::Steered {
            target_prompt_id: "B".into()
        }
    );
    assert!(matches!(
        a_rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    resume.notify_one();
    a.send(SessionCommand::Shutdown);
    b.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn skill_row_inject_does_not_emit_skill_failed() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (h, probe, _) = spawn_session(vec![
        ScriptedResponse::Gated {
            started: started.clone(),
            release: release.clone(),
            events: vec![completed_event("draft")],
        },
        completed_text("after-skill-steer"),
    ])
    .await;
    let mut ev = h.subscribe().unwrap();
    let a_rx = send_prompt(&h, "A", "first", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("A sample should start");
    let a_key = wait_running_key(&mut ev, "A").await;
    let (s_tx, s_rx) = oneshot::channel();
    h.send(SessionCommand::SkillPrompt {
        prompt_id: "S".into(),
        name: "review".into(),
        args: "src".into(),
        original_input: "/skill review src".into(),
        respond_to: s_tx,
        image_spans: Vec::new(),
    });
    wait_queue_snapshot(&mut ev, |_, queued| {
        queued.len() == 1 && queued[0].prompt_id == "S" && queued[0].kind == QueuedKind::Skill
    })
    .await;
    h.send(SessionCommand::QueueSteer {
        prompt_id: "S".into(),
        expected_target: a_key.clone(),
    });
    wait_queue_snapshot(&mut ev, |_, queued| {
        queued.len() == 1 && queued[0].prompt_id == "S" && queued[0].inject
    })
    .await;
    release.notify_one();
    let mut skill_events = Vec::new();
    let s_outcome = loop {
        let event = timeout(Duration::from_secs(5), ev.recv())
            .await
            .expect("event timed out")
            .expect("event channel closed");
        if let SessionEvent::SkillInvocationUpdated { prompt_id, .. } = &event {
            if prompt_id == "S" {
                skill_events.push(event.clone());
            }
        }
        if let SessionEvent::TurnEnded { prompt_id, .. } = &event {
            if prompt_id == "A" {
                break timeout(Duration::from_secs(2), s_rx)
                    .await
                    .expect("S oneshot timed out")
                    .unwrap();
            }
        }
    };
    assert_eq!(
        timeout(Duration::from_secs(2), a_rx)
            .await
            .expect("A oneshot timed out")
            .unwrap(),
        TurnOutcome::Completed {
            final_text: "after-skill-steer".into()
        }
    );
    assert_eq!(
        s_outcome,
        TurnOutcome::Steered {
            target_prompt_id: "A".into()
        }
    );
    assert!(
        !skill_events.iter().any(|event| matches!(
            event,
            SessionEvent::SkillInvocationUpdated {
                prompt_id,
                outcome: Some(InvocationOutcome::Failed | InvocationOutcome::Cancelled),
                ..
            } if prompt_id == "S"
        )),
        "skill inject must not emit Failed/Cancelled: {skill_events:?}"
    );
    let last = probe
        .captured_requests()
        .pop()
        .expect("sample after inject");
    assert!(find_user(&last.items, "/skill review src").is_some());
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn quiet_drop_returns_mailbox_prompt_not_yet_observed() {
    let started = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![gated_until_cancel(started.clone())]).await;
    let mut ev = h.subscribe().unwrap();
    let running_rx = send_prompt(&h, "R", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("R should start");
    let _ = wait_running_key(&mut ev, "R").await;

    let queued_rx = send_prompt(&h, "A", "alpha\nbeta-tail", FollowUpRoute::Queue);
    let (cancel_tx, cancel_rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: true,
        respond_to: cancel_tx,
    });
    let batch = timeout(Duration::from_secs(2), cancel_rx)
        .await
        .expect("quiet ack")
        .unwrap();
    assert_eq!(
        batch,
        vec![RestoredQueueItem {
            prompt_id: "A".into(),
            text: "alpha\nbeta-tail".into(),
            image_spans: Vec::new(),
        }]
    );
    assert_eq!(
        timeout(Duration::from_secs(2), queued_rx)
            .await
            .unwrap()
            .unwrap(),
        TurnOutcome::Cancelled
    );
    assert_eq!(
        timeout(Duration::from_secs(5), running_rx)
            .await
            .unwrap()
            .unwrap(),
        TurnOutcome::Cancelled
    );
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn quiet_drop_skill_omits_invocation_event() {
    let started = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![gated_until_cancel(started.clone())]).await;
    let mut ev = h.subscribe().unwrap();
    let _running = send_prompt(&h, "R", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("R should start");
    let _ = wait_running_key(&mut ev, "R").await;

    let (skill_tx, skill_rx) = oneshot::channel();
    h.send(SessionCommand::SkillPrompt {
        prompt_id: "S".into(),
        name: "review".into(),
        args: "src".into(),
        original_input: "/skill review src\nmore".into(),
        respond_to: skill_tx,
        image_spans: Vec::new(),
    });
    let (cancel_tx, cancel_rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: true,
        respond_to: cancel_tx,
    });
    let batch = timeout(Duration::from_secs(2), cancel_rx)
        .await
        .expect("quiet ack")
        .unwrap();
    assert_eq!(
        batch,
        vec![RestoredQueueItem {
            prompt_id: "S".into(),
            text: "/skill review src\nmore".into(),
            image_spans: Vec::new(),
        }]
    );
    assert_eq!(
        timeout(Duration::from_secs(2), skill_rx)
            .await
            .unwrap()
            .unwrap(),
        TurnOutcome::Cancelled
    );
    let mut saw_skill = false;
    while let Ok(Some(event)) = timeout(Duration::from_millis(100), ev.recv()).await {
        if matches!(event, SessionEvent::SkillInvocationUpdated { .. }) {
            saw_skill = true;
        }
    }
    assert!(
        !saw_skill,
        "quiet drop must not emit SkillInvocationUpdated"
    );
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn quiet_drop_loud_still_emits_skill_cancelled_and_empty_ack() {
    let started = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![gated_until_cancel(started.clone())]).await;
    let mut ev = h.subscribe().unwrap();
    let _running = send_prompt(&h, "R", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("R should start");
    let _ = wait_running_key(&mut ev, "R").await;
    let (skill_tx, skill_rx) = oneshot::channel();
    h.send(SessionCommand::SkillPrompt {
        prompt_id: "S".into(),
        name: "review".into(),
        args: "src".into(),
        original_input: "/skill review".into(),
        respond_to: skill_tx,
        image_spans: Vec::new(),
    });
    let (cancel_tx, cancel_rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: false,
        respond_to: cancel_tx,
    });
    let batch = timeout(Duration::from_secs(2), cancel_rx)
        .await
        .expect("loud ack")
        .unwrap();
    assert!(batch.is_empty());
    assert_eq!(
        timeout(Duration::from_secs(2), skill_rx)
            .await
            .unwrap()
            .unwrap(),
        TurnOutcome::Cancelled
    );
    let mut saw_skill = false;
    while let Ok(Some(event)) = timeout(Duration::from_millis(200), ev.recv()).await {
        if matches!(
            event,
            SessionEvent::SkillInvocationUpdated { prompt_id, .. } if prompt_id == "S"
        ) {
            saw_skill = true;
        }
    }
    assert!(saw_skill, "loud drop must keep the skill cancelled event");
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn quiet_drop_omits_steered_row_and_prompt_sent_after_cancel() {
    let started = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![gated_until_cancel(started.clone())]).await;
    let mut ev = h.subscribe().unwrap();
    let _running = send_prompt(&h, "R", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("R should start");
    let key = wait_running_key(&mut ev, "R").await;
    let a_rx = send_prompt(&h, "A", "wait-a", FollowUpRoute::Queue);
    let b_rx = send_prompt(
        &h,
        "B",
        "steer-b",
        FollowUpRoute::SteerCurrent {
            expected_target: key.clone(),
        },
    );
    wait_queue_snapshot(&mut ev, |_, queued| {
        queued.len() == 2
            && queued[0].prompt_id == "B"
            && queued[0].inject
            && queued[1].prompt_id == "A"
            && !queued[1].inject
    })
    .await;
    let lease = lease_pending(&h, key.clone())
        .await
        .expect("B should lease");
    wait_queue_full(&mut ev, |_, _, queued| {
        queued.iter().any(|row| row.prompt_id == "B" && row.leased)
    })
    .await;

    let (cancel_tx, cancel_rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: true,
        respond_to: cancel_tx,
    });
    wait_queue_full(&mut ev, |_, running_key, queued| {
        running_key.is_none()
            && queued.iter().any(|row| row.prompt_id == "A")
            && queued.iter().any(|row| row.prompt_id == "B" && row.leased)
    })
    .await;

    let (late_tx, late_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "L".into(),
        text: "late".into(),
        route: FollowUpRoute::Queue,
        respond_to: late_tx,
        image_spans: Vec::new(),
    });
    assert_eq!(
        timeout(Duration::from_secs(2), late_rx)
            .await
            .unwrap()
            .unwrap(),
        TurnOutcome::Cancelled,
        "a prompt sent after Cancel must not stay queued"
    );

    resolve_lease(
        &h,
        lease.lease_id,
        vec!["B".into()],
        SteerResolveReason::Cancelled,
    );
    let batch = timeout(Duration::from_secs(2), cancel_rx)
        .await
        .expect("quiet ack after lease resolve")
        .unwrap();
    assert_eq!(
        batch,
        vec![
            RestoredQueueItem {
                prompt_id: "A".into(),
                text: "wait-a".into(),
                image_spans: Vec::new(),
            },
            RestoredQueueItem {
                prompt_id: "L".into(),
                text: "late".into(),
                image_spans: Vec::new(),
            },
        ]
    );
    assert_eq!(
        timeout(Duration::from_secs(2), a_rx)
            .await
            .unwrap()
            .unwrap(),
        TurnOutcome::Cancelled
    );
    assert_eq!(
        timeout(Duration::from_secs(2), b_rx)
            .await
            .unwrap()
            .unwrap(),
        TurnOutcome::Steered {
            target_prompt_id: "R".into(),
        }
    );
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn quiet_drop_submit_while_worker_still_running_restores_text() {
    let started_r = Arc::new(Notify::new());
    let pause_at = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let started_n = Arc::new(Notify::new());
    let release_n = Arc::new(Notify::new());
    // A pre-sample cancel does not submit, so it does not consume a scripted response.
    let (h, _, _) = spawn_session(vec![
        ScriptedResponse::Gated {
            started: started_n.clone(),
            release: release_n.clone(),
            events: vec![completed_event("from-n")],
        },
        gated_until_cancel(started_r.clone()),
    ])
    .await;
    h.set_inject_test_pause(Some(InjectTestPause {
        after_lease: None,
        after_persist: None,
        after_empty_lease: Some(pause_at.clone()),
        after_usage: None,
        after_config_commit: None,
        resume: resume.clone(),
    }));
    let mut ev = h.subscribe().unwrap();
    let _running = send_prompt(&h, "R", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), pause_at.notified())
        .await
        .expect("worker should pause before the sampler, with no active lease");
    let _ = wait_running_key(&mut ev, "R").await;
    let _a = send_prompt(&h, "A", "wait-a", FollowUpRoute::Queue);
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("R") && queued.len() == 1
    })
    .await;

    let (cancel_tx, cancel_rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: true,
        respond_to: cancel_tx,
    });
    let (late_tx, late_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "L".into(),
        text: "late-text".into(),
        route: FollowUpRoute::Queue,
        respond_to: late_tx,
        image_spans: Vec::new(),
    });
    assert_eq!(
        timeout(Duration::from_secs(2), late_rx)
            .await
            .unwrap()
            .unwrap(),
        TurnOutcome::Cancelled,
        "L must be finished while the worker is still paused"
    );
    resume.notify_one();
    let batch = timeout(Duration::from_secs(2), cancel_rx)
        .await
        .expect("quiet ack")
        .unwrap();
    assert_eq!(
        batch,
        vec![
            RestoredQueueItem {
                prompt_id: "A".into(),
                text: "wait-a".into(),
                image_spans: Vec::new(),
            },
            RestoredQueueItem {
                prompt_id: "L".into(),
                text: "late-text".into(),
                image_spans: Vec::new(),
            },
        ]
    );
    wait_queue_state(&mut ev, |running, queued| {
        running.is_none() && queued.is_empty()
    })
    .await;
    h.set_inject_test_pause(None);

    let n_rx = send_prompt(&h, "N", "next", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started_n.notified())
        .await
        .expect("the episode must be clear so N can start");
    release_n.notify_one();
    assert!(matches!(
        timeout(Duration::from_secs(2), n_rx)
            .await
            .unwrap()
            .unwrap(),
        TurnOutcome::Completed { .. }
    ));
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn quiet_drop_second_cancel_clears_cutoff_with_the_episode() {
    let started_r = Arc::new(Notify::new());
    let pause_at = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let started_n = Arc::new(Notify::new());
    let release_n = Arc::new(Notify::new());
    // A pre-sample cancel does not submit, so it does not consume a scripted response.
    let (h, _, _) = spawn_session(vec![
        ScriptedResponse::Gated {
            started: started_n.clone(),
            release: release_n.clone(),
            events: vec![completed_event("from-n")],
        },
        gated_until_cancel(started_r.clone()),
    ])
    .await;
    h.set_inject_test_pause(Some(InjectTestPause {
        after_lease: None,
        after_persist: None,
        after_empty_lease: Some(pause_at.clone()),
        after_usage: None,
        after_config_commit: None,
        resume: resume.clone(),
    }));
    let mut ev = h.subscribe().unwrap();
    let _running = send_prompt(&h, "R", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), pause_at.notified())
        .await
        .expect("worker should pause with no active lease");
    let _ = wait_running_key(&mut ev, "R").await;
    let _a = send_prompt(&h, "A", "wait-a", FollowUpRoute::Queue);
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("R") && queued.len() == 1
    })
    .await;

    let (first_tx, first_rx) = oneshot::channel();
    let (second_tx, second_rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: true,
        respond_to: first_tx,
    });
    h.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: true,
        respond_to: second_tx,
    });
    resume.notify_one();
    let want = vec![RestoredQueueItem {
        prompt_id: "A".into(),
        text: "wait-a".into(),
        image_spans: Vec::new(),
    }];
    assert_eq!(
        timeout(Duration::from_secs(2), first_rx)
            .await
            .unwrap()
            .unwrap(),
        want
    );
    assert_eq!(
        timeout(Duration::from_secs(2), second_rx)
            .await
            .unwrap()
            .unwrap(),
        want,
        "the second Cancel must not replace the episode with an empty drain"
    );
    wait_queue_state(&mut ev, |running, queued| {
        running.is_none() && queued.is_empty()
    })
    .await;
    h.set_inject_test_pause(None);
    let n_rx = send_prompt(&h, "N", "next", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started_n.notified())
        .await
        .expect("cutoff must not stay set after the episode completes");
    release_n.notify_one();
    assert!(matches!(
        timeout(Duration::from_secs(2), n_rx)
            .await
            .unwrap()
            .unwrap(),
        TurnOutcome::Completed { .. }
    ));
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn quiet_drop_submit_during_completion_joins_batch() {
    let started = Arc::new(Notify::new());
    let after_usage = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![gated_until_cancel(started.clone())]).await;
    let mut ev = h.subscribe().unwrap();
    let running_rx = send_prompt(&h, "R", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("R should start");
    let _ = wait_running_key(&mut ev, "R").await;
    let a_rx = send_prompt(&h, "A", "A", FollowUpRoute::Queue);
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("R") && queued.len() == 1 && queued[0].prompt_id == "A"
    })
    .await;
    h.set_inject_test_pause(Some(InjectTestPause {
        after_lease: None,
        after_persist: None,
        after_empty_lease: None,
        after_usage: Some(after_usage.clone()),
        after_config_commit: None,
        resume: resume.clone(),
    }));

    let (cancel_tx, cancel_rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: true,
        respond_to: cancel_tx,
    });
    timeout(Duration::from_secs(2), after_usage.notified())
        .await
        .expect("completion should pause after usage, with the queue already drained");
    assert_eq!(
        timeout(Duration::from_secs(2), a_rx)
            .await
            .expect("queued A must be cancelled before the usage pause")
            .unwrap(),
        TurnOutcome::Cancelled
    );

    let late_rx = send_prompt(&h, "L", "late", FollowUpRoute::Queue);
    resume.notify_one();
    let batch = timeout(Duration::from_secs(2), cancel_rx)
        .await
        .expect("quiet ack")
        .unwrap();
    assert_eq!(
        batch,
        vec![
            RestoredQueueItem {
                prompt_id: "A".into(),
                text: "A".into(),
                image_spans: Vec::new(),
            },
            RestoredQueueItem {
                prompt_id: "L".into(),
                text: "late".into(),
                image_spans: Vec::new(),
            },
        ]
    );
    assert_eq!(
        timeout(Duration::from_secs(2), late_rx)
            .await
            .expect("L oneshot")
            .unwrap(),
        TurnOutcome::Cancelled
    );
    assert_eq!(
        timeout(Duration::from_secs(2), running_rx)
            .await
            .expect("R oneshot")
            .unwrap(),
        TurnOutcome::Cancelled
    );

    let mut saw_started_l = false;
    timeout(Duration::from_secs(2), async {
        loop {
            let event = ev.recv().await.expect("event channel closed");
            if let SessionEvent::PromptStarted { prompt_id, .. } = &event {
                if prompt_id == "L" {
                    saw_started_l = true;
                }
            }
            if let SessionEvent::PromptQueueState {
                running_prompt_id,
                queued,
                ..
            } = &event
            {
                if running_prompt_id.is_none() && queued.is_empty() {
                    assert!(
                        queued.iter().all(|row| row.prompt_id != "L"),
                        "L must not be queued"
                    );
                    break;
                }
            }
        }
    })
    .await
    .expect("queue should be idle after the quiet ack");
    while let Ok(event) = ev.try_recv() {
        if let SessionEvent::PromptStarted { prompt_id, .. } = event {
            if prompt_id == "L" {
                saw_started_l = true;
            }
        }
    }
    assert!(!saw_started_l, "L must not start");
    h.set_inject_test_pause(None);
    h.send(SessionCommand::Shutdown);
}

#[test]
fn pending_transition_merge_is_monotonic() {
    let all = [
        PendingTurnTransition::Shutdown,
        PendingTurnTransition::Delete,
        PendingTurnTransition::Cancel {
            drop_queue: true,
            quiet_drop: false,
        },
        PendingTurnTransition::QueueSendNow {
            prompt_id: "x".into(),
        },
        PendingTurnTransition::Cancel {
            drop_queue: false,
            quiet_drop: false,
        },
        PendingTurnTransition::TerminalError,
        PendingTurnTransition::Finish,
    ];
    fn rank(kind: &PendingTurnTransition) -> u8 {
        match kind {
            PendingTurnTransition::Shutdown | PendingTurnTransition::Delete => 0,
            PendingTurnTransition::Cancel {
                drop_queue: true, ..
            } => 1,
            PendingTurnTransition::QueueSendNow { .. } => 2,
            PendingTurnTransition::Cancel {
                drop_queue: false, ..
            } => 3,
            PendingTurnTransition::TerminalError => 4,
            PendingTurnTransition::Finish => 5,
        }
    }
    for incoming in all.clone() {
        assert_eq!(merge_pending_transition(None, incoming.clone()), incoming);
    }
    for existing in all.clone() {
        for incoming in all.clone() {
            let merged = merge_pending_transition(Some(existing.clone()), incoming.clone());
            if rank(&incoming) < rank(&existing) {
                assert_eq!(
                    merged, incoming,
                    "higher-priority {incoming:?} must replace {existing:?}"
                );
            } else {
                assert_eq!(
                    merged, existing,
                    "lower-or-equal {incoming:?} must not replace {existing:?}"
                );
            }
        }
    }
    assert_eq!(
        merge_pending_transition(
            Some(PendingTurnTransition::QueueSendNow {
                prompt_id: "B".into()
            }),
            PendingTurnTransition::QueueSendNow {
                prompt_id: "C".into()
            },
        ),
        PendingTurnTransition::QueueSendNow {
            prompt_id: "B".into()
        },
        "equal-priority Send now must keep the first selected prompt"
    );
    assert_eq!(
        merge_pending_transition(
            Some(PendingTurnTransition::Cancel {
                drop_queue: true,
                quiet_drop: true,
            }),
            PendingTurnTransition::Cancel {
                drop_queue: true,
                quiet_drop: false,
            },
        ),
        PendingTurnTransition::Cancel {
            drop_queue: true,
            quiet_drop: true,
        }
    );
}

async fn spawn_session_with_sampler_perm(
    sampler: sampler::SamplerHandle,
    probe: ScriptedProbe,
    permission: Arc<dyn PermissionHandle>,
) -> (TempSession, ScriptedProbe, ChatStateHandle, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    std::fs::write(cwd.join("README"), "readme body\n").unwrap();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let handle = AgentHost::new_session_with_handles(
        cwd.clone(),
        sampler,
        chat.clone(),
        permission,
        test_wiring(),
    );
    (TempSession::new(handle, dir), probe, chat, cwd)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stream_time_read_only_tool_runs_before_response_completed() {
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let c1 = tool_call("c1", "read_file", r#"{"file_path":"README"}"#);
    let (sampler, probe) = scripted_handle(vec![
        ScriptedResponse::PrefixGated {
            prefix: vec![
                SamplingEvent::StreamStarted {
                    request_id: String::new(),
                },
                SamplingEvent::ToolCallReady {
                    request_id: String::new(),
                    tool_index: 0,
                    call: c1.clone(),
                },
            ],
            started: started.clone(),
            release: release.clone(),
            suffix: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("", vec![c1.clone()]),
            }],
        },
        completed_text("done"),
    ]);
    sampler.set_parallel_tool_calls(Some(true));
    let (h, _probe, chat, _cwd) = spawn_session_with_sampler_perm(
        sampler,
        probe.clone(),
        Arc::new(AtomicPermission::allow_all()),
    )
    .await;
    let mut ev = h.subscribe().unwrap();
    let prompt_rx = send_prompt(&h, "p1", "read", FollowUpRoute::Queue);

    started.notified().await;

    let mut tool_started = false;
    let start_wait = std::time::Instant::now();
    while start_wait.elapsed() < Duration::from_secs(2) {
        if let Ok(Some(event)) = timeout(Duration::from_millis(100), ev.recv()).await {
            if matches!(event, SessionEvent::ToolStarted { ref call_id, .. } if call_id == "c1") {
                tool_started = true;
                break;
            }
        }
    }
    assert!(
        tool_started,
        "ToolStarted for c1 should arrive before stream Completed"
    );

    release.notify_one();
    let outcome = prompt_rx.await.unwrap();
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "done".into(),
        }
    );

    let requests = probe.captured_requests();
    assert!(!requests.is_empty());
    assert_eq!(requests[0].parallel_tool_calls, Some(true));

    let items = chat.items().await.unwrap();
    let tool_results: Vec<_> = items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::ToolResult(result) => Some(result),
            _ => None,
        })
        .collect();
    assert_eq!(tool_results.len(), 1);
    assert_eq!(tool_results[0].tool_call_id, "c1");
    assert!(tool_results[0].content.contains("readme body"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stream_time_mutating_tool_is_held_until_stream_completes() {
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let c1 = tool_call("c1", "bash", r#"{"command":"printf X > early.txt"}"#);
    let (sampler, probe) = scripted_handle(vec![
        ScriptedResponse::PrefixGated {
            prefix: vec![
                SamplingEvent::StreamStarted {
                    request_id: String::new(),
                },
                SamplingEvent::ToolCallReady {
                    request_id: String::new(),
                    tool_index: 0,
                    call: c1.clone(),
                },
            ],
            started: started.clone(),
            release: release.clone(),
            suffix: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("", vec![c1.clone()]),
            }],
        },
        completed_text("done"),
    ]);
    let (h, _probe, _chat, cwd) =
        spawn_session_with_sampler_perm(sampler, probe, Arc::new(AtomicPermission::allow_all()))
            .await;
    let prompt_rx = send_prompt(&h, "p1", "write early", FollowUpRoute::Queue);

    started.notified().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !cwd.join("early.txt").exists(),
        "mutating tool must be held while stream is open"
    );

    release.notify_one();
    let outcome = prompt_rx.await.unwrap();
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "done".into(),
        }
    );
    assert!(
        cwd.join("early.txt").exists(),
        "mutating tool must run after stream completes"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stream_time_tool_call_aborts_cleanly_on_max_tokens_truncation() {
    let c1 = tool_call("c1", "read_file", r#"{"file_path":"README"}"#);
    let c2 = tool_call("c2", "read_file", r#"{"target"#);
    let mut response = ConversationResponse::assistant("", vec![c1.clone(), c2.clone()]);
    response.stop_reason = Some(StopReason::MaxTokens);
    let (h, probe, chat) = spawn_session_with_chat(vec![
        ScriptedResponse::Events(vec![
            SamplingEvent::StreamStarted {
                request_id: String::new(),
            },
            SamplingEvent::ToolCallReady {
                request_id: String::new(),
                tool_index: 0,
                call: c1.clone(),
            },
            SamplingEvent::Completed {
                request_id: String::new(),
                response,
            },
        ]),
        completed_text("recovered"),
    ])
    .await;
    let outcome = prompt_and_wait(&h, "p1", "test truncation").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "recovered".into(),
        }
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 2);
    let items = chat.items().await.unwrap();
    let results: Vec<_> = items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::ToolResult(result) => Some(result),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 2);
    assert!(results
        .iter()
        .all(|result| result.content.contains("was not executed")));
    assert!(results
        .iter()
        .all(|result| !result.content.contains("readme body")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stream_time_cancel_after_tool_call_ready_persists_no_orphan_result() {
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let c1 = tool_call("c1", "read_file", r#"{"file_path":"README"}"#);
    let (h, _probe, chat) = spawn_session_with_chat(vec![ScriptedResponse::PrefixGated {
        prefix: vec![
            SamplingEvent::StreamStarted {
                request_id: String::new(),
            },
            SamplingEvent::ToolCallReady {
                request_id: String::new(),
                tool_index: 0,
                call: c1.clone(),
            },
        ],
        started: started.clone(),
        release: release.clone(),
        suffix: vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant("", vec![c1.clone()]),
        }],
    }])
    .await;
    let prompt_rx = send_prompt(&h, "p1", "read", FollowUpRoute::Queue);
    started.notified().await;

    tokio::time::sleep(Duration::from_millis(100)).await;

    let (cancel_tx, _cancel_rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: false,
        quiet_drop: false,
        respond_to: cancel_tx,
    });
    let outcome = prompt_rx.await.unwrap();
    assert_eq!(outcome, TurnOutcome::Cancelled);

    let items = chat.items().await.unwrap();
    let results: Vec<_> = items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::ToolResult(result) => Some(result),
            _ => None,
        })
        .collect();
    assert!(
        results.is_empty(),
        "cancelled stream must not persist orphan ToolResults"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stream_time_reconcile_by_id_does_not_double_execute() {
    let c1 = tool_call("c1", "read_file", r#"{"file_path":"README"}"#);
    let c2 = tool_call("c2", "read_file", r#"{"file_path":"README"}"#);
    let (h, _probe, chat) = spawn_session_with_chat(vec![
        ScriptedResponse::Events(vec![
            SamplingEvent::StreamStarted {
                request_id: String::new(),
            },
            SamplingEvent::ToolCallReady {
                request_id: String::new(),
                tool_index: 0,
                call: c1.clone(),
            },
            SamplingEvent::ToolCallReady {
                request_id: String::new(),
                tool_index: 0,
                call: c1.clone(),
            },
            SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("", vec![c1.clone(), c2.clone()]),
            },
        ]),
        completed_text("done"),
    ])
    .await;
    let mut ev = h.subscribe().unwrap();
    let outcome = prompt_and_wait(&h, "p1", "test reconcile").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "done".into(),
        }
    );

    let events = recv_until_ended(&mut ev).await;
    let c1_starts = events
        .iter()
        .filter(
            |event| matches!(event, SessionEvent::ToolStarted { call_id, .. } if call_id == "c1"),
        )
        .count();
    assert_eq!(c1_starts, 1, "c1 must be started exactly once");

    let items = chat.items().await.unwrap();
    let results: Vec<_> = items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::ToolResult(result) => Some(result),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].tool_call_id, "c1");
    assert_eq!(results[1].tool_call_id, "c2");
}

struct DelayedPermission {
    release: Arc<Notify>,
}

#[async_trait]
impl PermissionHandle for DelayedPermission {
    async fn request(
        &self,
        _name: &str,
        _summary: &str,
        _grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        self.release.notified().await;
        PermissionDecision::Allow
    }
    fn set_bypass(&self, _on: bool) {}
    fn bypass(&self) -> bool {
        false
    }
    fn set_accept_edits(&self, _on: bool) {}
    fn accept_edits(&self) -> bool {
        false
    }
    fn grant(&self, _grant: PermissionGrant) {}
    fn is_granted(&self, _grant: &PermissionGrant) -> bool {
        false
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stream_time_permission_prompt_does_not_stall_draining() {
    let perm_release = Arc::new(tokio::sync::Notify::new());
    let perm = Arc::new(DelayedPermission {
        release: perm_release.clone(),
    });
    let c1 = tool_call("c1", "bash", r#"{"command":"true"}"#);

    let mut deltas = Vec::new();
    for i in 0..1500 {
        deltas.push(SamplingEvent::ToolCallDelta {
            request_id: String::new(),
            tool_index: 0,
            id: None,
            name: None,
            arguments_delta: Some(format!(" {i}")),
        });
    }

    let mut events = vec![
        SamplingEvent::StreamStarted {
            request_id: String::new(),
        },
        SamplingEvent::ToolCallReady {
            request_id: String::new(),
            tool_index: 0,
            call: c1.clone(),
        },
    ];
    events.extend(deltas);
    events.push(SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant("", vec![c1.clone()]),
    });

    let (sampler, probe) = scripted_handle(vec![
        ScriptedResponse::Events(events),
        completed_text("done"),
    ]);
    let (h, _probe, chat, _cwd) = spawn_session_with_sampler_perm(sampler, probe, perm).await;

    let prompt_rx = send_prompt(&h, "p1", "test stall", FollowUpRoute::Queue);

    tokio::time::sleep(Duration::from_millis(200)).await;

    perm_release.notify_one();

    let outcome = prompt_rx.await.unwrap();
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "done".into(),
        }
    );

    let items = chat.items().await.unwrap();
    let results: Vec<_> = items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::ToolResult(result) => Some(result),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].tool_call_id, "c1");
}

#[tokio::test]
async fn synthetic_wake_writes_background_task_notice_with_no_user_item_or_prompt_index() {
    let (h, _probe, _cwd) = spawn_session(vec![
        ScriptedResponse::Events(vec![completed_event("Turn 1")]),
        ScriptedResponse::Events(vec![completed_event("Wake response")]),
    ])
    .await;

    let mut ev = h.subscribe().unwrap();

    let outcome = prompt_and_wait(&h, "p1", "hello").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "Turn 1".into()
        }
    );
    recv_until_ended(&mut ev).await;

    let tasks = h.tasks().unwrap();
    let id = tasks.insert_test_task(
        "echo 1",
        Arc::new(Mutex::new("out 1".to_string())),
        tools::TaskStatus::Running,
    );
    tasks.commit_terminal(&id, tools::TerminationReason::Exited(0), false, false, None);

    let wake_started = timeout(Duration::from_secs(5), async {
        loop {
            match ev.recv().await {
                Some(SessionEvent::BackgroundWakeStarted { turn_id, task_ids }) => {
                    break (turn_id, task_ids);
                }
                Some(SessionEvent::PromptStarted { prompt_id, .. }) => {
                    panic!("PromptStarted emitted during synthetic wake! prompt_id={prompt_id}");
                }
                Some(_) => {}
                None => panic!("events closed"),
            }
        }
    })
    .await
    .expect("wake did not start in time");

    assert_eq!(wake_started.1, vec![id.clone()]);

    let wake_ended = timeout(Duration::from_secs(5), async {
        loop {
            match ev.recv().await {
                Some(SessionEvent::TurnEnded {
                    prompt_id, outcome, ..
                }) if prompt_id == wake_started.0 => {
                    break outcome;
                }
                Some(_) => {}
                None => panic!("events closed"),
            }
        }
    })
    .await
    .expect("wake did not end in time");

    assert_eq!(
        wake_ended,
        TurnOutcome::Completed {
            final_text: "Wake response".into()
        }
    );

    let items = h.items().await.unwrap();
    let user_items: Vec<_> = items
        .iter()
        .filter(|i| matches!(i, ConversationItem::User(_)))
        .collect();
    assert_eq!(user_items.len(), 1, "Only initial user item should exist");

    let notice_items: Vec<_> = items
        .iter()
        .filter(|i| matches!(i, ConversationItem::BackgroundTaskNotice(_)))
        .collect();
    assert_eq!(
        notice_items.len(),
        1,
        "One background task notice should exist"
    );
}

#[tokio::test]
async fn model_busy_defers_wake_and_real_user_prompt_preempts_with_batch_injection() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let release_gate = Arc::new(tokio::sync::Notify::new());

    let (h, probe, _cwd) = spawn_session(vec![
        ScriptedResponse::Gated {
            started: gate.clone(),
            release: release_gate.clone(),
            events: vec![completed_event("Turn 1 gated")],
        },
        completed_text("Turn 1 verified"),
        completed_text("Turn 2 preemption"),
    ])
    .await;

    let mut ev = h.subscribe().unwrap();
    let rx1 = send_prompt(&h, "p1", "first prompt", FollowUpRoute::Queue);
    timeout(Duration::from_secs(5), gate.notified())
        .await
        .expect("first sample must start");

    // While model is busy with prompt 1, complete 2 tasks
    let tasks = h.tasks().unwrap();
    let id1 = tasks.insert_test_task(
        "task-1",
        Arc::new(Mutex::new("out 1".to_string())),
        tools::TaskStatus::Running,
    );
    let id2 = tasks.insert_test_task(
        "task-2",
        Arc::new(Mutex::new("out 2".to_string())),
        tools::TaskStatus::Running,
    );
    for id in [&id1, &id2] {
        tasks
            .commit_terminal(id, tools::TerminationReason::Exited(0), false, false, None)
            .unwrap();
    }

    let rx2 = send_prompt(&h, "p2", "second prompt", FollowUpRoute::Queue);
    wait_queue_snapshot(&mut ev, |running, queued| {
        running.as_ref().is_some_and(|key| key.prompt_id == "p1")
            && queued.len() == 1
            && queued[0].prompt_id == "p2"
            && !queued[0].inject
    })
    .await;

    // Both exits invalidate the first draft. Deliver one batch and retry
    // in p1 before serving the queued user, without a synthetic turn.
    release_gate.notify_one();
    let (first, second) = timeout(Duration::from_secs(8), async { tokio::join!(rx1, rx2) })
        .await
        .expect("original and queued prompts must both settle");
    assert_eq!(
        first.unwrap(),
        TurnOutcome::Completed {
            final_text: "Turn 1 verified".into()
        }
    );

    assert_eq!(
        second.unwrap(),
        TurnOutcome::Completed {
            final_text: "Turn 2 preemption".into()
        }
    );

    let requests = probe.captured_requests();
    assert_eq!(requests.len(), 3);
    assert!(find_user(&requests[1].items, "second prompt").is_none());
    assert!(find_user(&requests[2].items, "second prompt").is_some());
    while let Ok(event) = ev.try_recv() {
        assert!(!matches!(event, SessionEvent::BackgroundWakeStarted { .. }));
    }

    let items = h.items().await.unwrap();
    let mut notices = items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| match item {
            ConversationItem::BackgroundTaskNotice(notice) => Some((index, notice)),
            _ => None,
        });
    let (notice_idx, notice) = notices
        .next()
        .expect("BackgroundTaskNotice must be persisted");
    assert!(
        notices.next().is_none(),
        "a batch must be delivered only once"
    );
    assert_eq!(notice.entries.len(), 2);
    assert!(requests[1]
        .items
        .iter()
        .any(|item| matches!(item, ConversationItem::BackgroundTaskNotice(row) if row == notice)));
    let owner = tasks.owner_session_id().expect("session owns both tasks");
    let first_prompt = find_user(&items, "first prompt")
        .unwrap()
        .prompt_index
        .unwrap();
    for id in [&id1, &id2] {
        assert!(notice
            .entries
            .iter()
            .any(|entry| entry.task_id == *id && entry.exit_code == Some(0)));
        let receipt = tasks.record_snapshot(id).unwrap().delivery.unwrap();
        assert_eq!(receipt.owner_session_id.as_ref(), Some(&owner));
        assert_eq!(receipt.task_id, *id);
        assert_eq!(receipt.prompt_index, Some(first_prompt));
        assert_eq!(
            receipt.kind,
            tools::DeliverySource::Notice {
                delivery_id: notice.delivery_id.clone(),
                notice_seq: notice.notice_seq,
            }
        );
    }
    let user2_idx = items
        .iter()
        .position(|i| match i {
            ConversationItem::User(u) => u.content == "second prompt",
            _ => false,
        })
        .expect("user prompt 2 must exist");

    // The notice is committed before prompt 2
    assert!(
        notice_idx < user2_idx,
        "Notice must be persisted before prompt 2"
    );
}

#[tokio::test]
async fn batch_overflow_marks_only_included_subset_delivered_and_keeps_remainder_pending() {
    let (h, probe, _cwd) =
        spawn_session(vec![completed_text("Turn 1 gated"), completed_text("Wake")]).await;
    let mut ev = h.subscribe().unwrap();
    assert_eq!(
        prompt_and_wait(&h, "p1", "hello").await,
        TurnOutcome::Completed {
            final_text: "Turn 1 gated".into()
        }
    );
    recv_until_ended(&mut ev).await;

    // Complete all 18 while idle, without yielding on this current-thread
    // runtime. Exits during p1 would instead invalidate its final answer.
    let tasks = h.tasks().unwrap();
    let mut task_ids = Vec::new();
    for i in 0..18 {
        let id = tasks.insert_test_task(
            &format!("task-{i}"),
            Arc::new(Mutex::new(format!("out {i}"))),
            tools::TaskStatus::Running,
        );
        tasks
            .commit_terminal(&id, tools::TerminationReason::Exited(0), false, false, None)
            .unwrap();
        task_ids.push(id);
    }

    // The idle scheduler drains successive notice batches into one wake.
    let events = recv_until_ended(&mut ev).await;
    let mut wakes = events.iter().filter_map(|event| match event {
        SessionEvent::BackgroundWakeStarted { turn_id, task_ids } => Some((turn_id, task_ids)),
        _ => None,
    });
    let (wake, delivered) = wakes.next().expect("missing terminal wake");
    assert!(wakes.next().is_none());
    assert!(matches!(
        events.last(),
        Some(SessionEvent::TurnEnded {
            prompt_id,
            outcome: TurnOutcome::Completed { final_text },
            ..
        }) if prompt_id == wake && final_text == "Wake"
    ));
    let mut delivered = delivered.clone();
    delivered.sort();
    task_ids.sort();
    assert_eq!(delivered, task_ids);

    let items = h.items().await.unwrap();
    let notices: Vec<_> = items
        .iter()
        .filter_map(|i| match i {
            ConversationItem::BackgroundTaskNotice(n) => Some(n),
            _ => None,
        })
        .collect();
    assert_eq!(notices.len(), 2);
    assert_eq!(notices[0].entries.len(), 16);
    assert_eq!(notices[0].remaining_pending, 2);
    assert_eq!(notices[1].entries.len(), 2);
    assert_eq!(notices[1].remaining_pending, 0);
    let requests = probe.captured_requests();
    assert_eq!(requests.len(), 2);
    let mut included = Vec::new();
    for notice in notices {
        assert!(requests[1].items.iter().any(|item| matches!(
            item, ConversationItem::BackgroundTaskNotice(row) if row == notice
        )));
        for entry in &notice.entries {
            included.push(entry.task_id.clone());
            let receipt = tasks
                .record_snapshot(&entry.task_id)
                .unwrap()
                .delivery
                .unwrap();
            assert_eq!(receipt.task_id, entry.task_id);
            assert_eq!(
                receipt.kind,
                tools::DeliverySource::Notice {
                    delivery_id: notice.delivery_id.clone(),
                    notice_seq: notice.notice_seq,
                }
            );
        }
    }
    included.sort();
    assert_eq!(included, task_ids);
    h.close().await;
}

#[tokio::test]
async fn terminal_get_task_output_or_kill_task_dedupes_only_after_tool_result_persists_and_cancel_suppresses_auto_wake(
) {
    let gate = Arc::new(tokio::sync::Notify::new());
    let release_gate = Arc::new(tokio::sync::Notify::new());

    let (h, _probe, _cwd) = spawn_session(vec![
        ScriptedResponse::Gated {
            started: gate.clone(),
            release: release_gate.clone(),
            events: vec![completed_event("Gated turn")],
        },
        ScriptedResponse::Events(vec![completed_event("Second turn")]),
    ])
    .await;

    let mut ev = h.subscribe().unwrap();

    // Start prompt 1
    let (tx1, rx1) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        prompt_id: "p1".into(),
        text: "first".into(),
        route: FollowUpRoute::Queue,
        respond_to: tx1,
        image_spans: Vec::new(),
        accepted_to: None,
        client_submission: None,
    });

    gate.notified().await;

    // User cancels the in-flight turn
    let (cancel_tx, cancel_rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: false,
        respond_to: cancel_tx,
    });

    let _ = cancel_rx.await;
    let _ = rx1.await;

    // Drain events up to cancellation
    while let Ok(Some(e)) = timeout(Duration::from_millis(100), ev.recv()).await {
        if matches!(e, SessionEvent::TurnEnded { .. }) {
            break;
        }
    }

    // Now session is idle, but Cancel suppressed auto wake.
    // Complete a task:
    let tasks = h.tasks().unwrap();
    let id = tasks.insert_test_task(
        "task-after-cancel",
        Arc::new(Mutex::new("output".to_string())),
        tools::TaskStatus::Running,
    );
    tasks.commit_terminal(&id, tools::TerminationReason::Exited(0), false, false, None);

    // Verify UI TaskCompleted is emitted
    let mut saw_task_completed = false;
    let timeout_wake = timeout(Duration::from_millis(500), async {
        loop {
            match ev.recv().await {
                Some(SessionEvent::TaskCompleted { .. }) => {
                    saw_task_completed = true;
                }
                Some(SessionEvent::BackgroundWakeStarted { .. }) => {
                    panic!("Background wake started when auto-wake was suppressed by Cancel!");
                }
                Some(_) => {}
                None => break,
            }
        }
    })
    .await;
    assert!(
        timeout_wake.is_err(),
        "Should time out without starting wake"
    );
    assert!(
        saw_task_completed,
        "TaskCompleted event should still be emitted to UI"
    );

    // Real user prompt now clears suppression and receives the pending task notice
    let outcome2 = prompt_and_wait(&h, "p2", "resuming after cancel").await;
    assert_eq!(
        outcome2,
        TurnOutcome::Completed {
            final_text: "Second turn".into()
        }
    );

    let items = h.items().await.unwrap();
    let notice = items
        .iter()
        .find(|i| matches!(i, ConversationItem::BackgroundTaskNotice(_)))
        .expect("Notice should be delivered with user turn");
    if let ConversationItem::BackgroundTaskNotice(n) = notice {
        assert_eq!(n.entries.len(), 1);
        assert_eq!(n.entries[0].task_id, id);
    }
}

fn paused_event(text: &str, phase: Option<AssistantPhase>) -> SamplingEvent {
    let mut response =
        ConversationResponse::with_items(vec![ConversationItem::assistant_with_phase(
            text,
            vec![],
            phase,
        )]);
    response.stop_reason = Some(StopReason::PauseTurn);
    SamplingEvent::Completed {
        request_id: String::new(),
        response,
    }
}

fn paused_text(text: &str, phase: Option<AssistantPhase>) -> ScriptedResponse {
    ScriptedResponse::Events(vec![paused_event(text, phase)])
}

fn completed_with_stop_and_phase(
    text: &str,
    phase: Option<AssistantPhase>,
    stop_reason: StopReason,
) -> ScriptedResponse {
    let mut response =
        ConversationResponse::with_items(vec![ConversationItem::assistant_with_phase(
            text,
            vec![],
            phase,
        )]);
    response.stop_reason = Some(stop_reason);
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response,
    }])
}

#[tokio::test]
async fn pause_turn_replays_assistant_with_phase_and_resamples_until_stop() {
    let (h, probe, _) = spawn_session(vec![
        paused_text("Scanning...", Some(AssistantPhase::Commentary)),
        completed_with_stop_and_phase(
            "All done.",
            Some(AssistantPhase::FinalAnswer),
            StopReason::Stop,
        ),
    ])
    .await;
    let mut ev = h.subscribe().unwrap();

    let outcome = prompt_and_wait(&h, "p-pause-replay", "scan repo").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "All done.".into(),
        }
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 2);

    let mut events = recv_until_ended(&mut ev).await;
    while let Ok(Some(extra)) = timeout(Duration::from_millis(50), ev.recv()).await {
        events.push(extra);
    }
    let ended_count = events
        .iter()
        .filter(|e| matches!(e, SessionEvent::TurnEnded { .. }))
        .count();
    assert_eq!(ended_count, 1);
    let started_count = events
        .iter()
        .filter(|e| matches!(e, SessionEvent::PromptStarted { .. }))
        .count();
    assert_eq!(started_count, 1);

    let reqs = probe.captured_requests();
    assert_eq!(reqs.len(), 2);
    match reqs[1].items.last() {
        Some(ConversationItem::Assistant(a)) => {
            assert_eq!(a.content, "Scanning...");
            assert_eq!(a.phase, Some(AssistantPhase::Commentary));
        }
        other => panic!("expected trailing Assistant item, got {other:?}"),
    }
    assert_eq!(
        reqs[1]
            .items
            .iter()
            .filter(|i| matches!(i, ConversationItem::User(_)) && !i.is_environment_context())
            .count(),
        1,
        "must not inject synthetic user message between PauseTurn continuations"
    );
    assert!(!reqs[1]
        .items
        .iter()
        .any(|i| matches!(i, ConversationItem::ToolResult(_))));
}

#[tokio::test]
async fn pause_turn_caps_at_eight_continuations_and_ends_cleanly() {
    let scripts: Vec<_> = (0..12)
        .map(|_| paused_text("still working", None))
        .collect();
    let (h, probe, _) = spawn_session(scripts).await;

    let outcome = prompt_and_wait(&h, "p-pause-cap", "keep going").await;
    assert_eq!(probe.submits.load(Ordering::SeqCst), 9);
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "still working".into(),
        }
    );
}

#[tokio::test]
async fn pause_turn_cap_skips_over_window_recompact_tenth_sample() {
    let mut scripts: Vec<_> = (1..=8)
        .map(|i| paused_text(&format!("step {i}"), None))
        .collect();
    scripts.push(completed_with_stop_usage(
        "step 9",
        vec![],
        Some(StopReason::PauseTurn),
        Some(USAGE_WINDOW - 1_000),
        Some(2_000),
        None,
        Some(USAGE_WINDOW + 1_000),
    ));
    scripts.push(completed_compact_summary("should-not-compact"));
    scripts.push(completed_text("should-not-tenth"));

    let (h, probe, chat) = spawn_session_with_chat_context(scripts, USAGE_WINDOW).await;
    seed_user_turns(&chat, 2).await;

    let outcome = prompt_and_wait(&h, "p-pause-over-window", "go").await;
    assert_eq!(probe.submits.load(Ordering::SeqCst), 9);
    assert_eq!(summarizer_submit_count(&probe), 0);
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "step 9".into(),
        }
    );
}

#[tokio::test]
async fn pause_turn_cap_skips_empty_reported_overflow_recompact_tenth_sample() {
    let mut scripts: Vec<_> = (1..=8)
        .map(|i| paused_text(&format!("step {i}"), None))
        .collect();
    scripts.push(completed_with_stop_usage(
        "",
        vec![],
        Some(StopReason::PauseTurn),
        Some(USAGE_WINDOW + 1_000),
        Some(0),
        None,
        Some(USAGE_WINDOW + 1_000),
    ));
    scripts.push(completed_compact_summary("should-not-compact"));
    scripts.push(completed_text("should-not-tenth"));

    let (h, probe, chat) = spawn_session_with_chat_context(scripts, USAGE_WINDOW).await;
    seed_user_turns(&chat, 2).await;

    let outcome = prompt_and_wait(&h, "p-pause-empty-reported-overflow", "go").await;
    assert_eq!(probe.submits.load(Ordering::SeqCst), 9);
    assert_eq!(summarizer_submit_count(&probe), 0);
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "step 8".into(),
        }
    );
}

#[tokio::test]
async fn pause_turn_under_cap_empty_reported_overflow_compacts_without_burning_cap() {
    // Subcase A: hard compact on Continue clears last_paused_text.
    let (h_a, probe_a, chat_a) = spawn_session_with_chat_context(
        vec![
            paused_text("step 1", None),
            completed_with_stop_usage(
                "",
                vec![],
                Some(StopReason::PauseTurn),
                Some(USAGE_WINDOW + 1_000),
                Some(0),
                None,
                Some(USAGE_WINDOW + 1_000),
            ),
            completed_compact_summary("under-cap-clear"),
            completed_with_stop_usage(
                "",
                vec![],
                Some(StopReason::Stop),
                Some(100),
                Some(10),
                None,
                Some(110),
            ),
        ],
        USAGE_WINDOW,
    )
    .await;
    seed_user_turns(&chat_a, 2).await;

    let out_a = prompt_and_wait(&h_a, "p-pause-under-cap-clear", "go").await;
    assert_eq!(probe_a.submits.load(Ordering::SeqCst), 4);
    assert_eq!(summarizer_submit_count(&probe_a), 1);
    assert_eq!(out_a, TurnOutcome::Empty);

    // Subcase B: hard compact retry does not burn pause_turn_continuations.
    let mut scripts_b = vec![
        paused_text("step 1", None),
        completed_with_stop_usage(
            "",
            vec![],
            Some(StopReason::PauseTurn),
            Some(USAGE_WINDOW + 1_000),
            Some(0),
            None,
            Some(USAGE_WINDOW + 1_000),
        ),
        completed_compact_summary("under-cap-count"),
    ];
    scripts_b.extend((2..=8).map(|i| paused_text(&format!("resumed {i}"), None)));
    scripts_b.push(paused_text("final paused 10", None));
    scripts_b.push(completed_text("should-not-eleventh"));

    let (h_b, probe_b, chat_b) = spawn_session_with_chat_context(scripts_b, USAGE_WINDOW).await;
    seed_user_turns(&chat_b, 2).await;

    let out_b = prompt_and_wait(&h_b, "p-pause-under-cap-count", "go").await;
    assert_eq!(probe_b.submits.load(Ordering::SeqCst), 11);
    assert_eq!(summarizer_submit_count(&probe_b), 1);
    assert_eq!(
        out_b,
        TurnOutcome::Completed {
            final_text: "final paused 10".into(),
        }
    );
}

#[tokio::test]
async fn pause_turn_counter_resets_when_intervening_tool_call_runs() {
    let mut scripts: Vec<_> = (0..5).map(|_| paused_text("phase1", None)).collect();
    scripts.push(completed_with_calls(
        "",
        vec![tool_call("c1", "list_dir", r#"{"file_path":"."}"#)],
    ));
    scripts.extend((0..8).map(|_| paused_text("phase2", None)));
    scripts.push(completed_with_stop_and_phase(
        "done",
        Some(AssistantPhase::FinalAnswer),
        StopReason::Stop,
    ));

    let (h, probe, _) = spawn_session(scripts).await;
    let outcome = prompt_and_wait(&h, "p-pause-reset", "go").await;
    assert_eq!(probe.submits.load(Ordering::SeqCst), 15);
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "done".into(),
        }
    );
}

#[tokio::test]
async fn pause_turn_preserves_last_paused_text_only_when_terminal_has_no_text() {
    // Subcase A: Sample 1 PauseTurn("First answer.") -> Sample 2 Stop([Reasoning("done")])
    let mut reasoning_stop =
        ConversationResponse::with_items(vec![ConversationItem::Reasoning(ReasoningItem {
            scope: ProviderScope::new(ApiBackend::ChatCompletions, "test", "gpt-5"),
            text: Some("done".into()),
            encrypted: None,
            id: Some("r1".into()),
            raw: None,
            duration_ms: None,
        })]);
    reasoning_stop.stop_reason = Some(StopReason::Stop);
    let (h_a, _, _) = spawn_session(vec![
        paused_text("First answer.", None),
        ScriptedResponse::Events(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: reasoning_stop,
        }]),
    ])
    .await;
    let out_a = prompt_and_wait(&h_a, "p-a", "hi").await;
    assert_eq!(
        out_a,
        TurnOutcome::Completed {
            final_text: "First answer.".into(),
        }
    );

    // Subcase B: Sample 1 PauseTurn("First answer.") -> Sample 2 Stop(items=[])
    let mut empty_stop = ConversationResponse::with_items(vec![]);
    empty_stop.stop_reason = Some(StopReason::Stop);
    let (h_b, _, _) = spawn_session(vec![
        paused_text("First answer.", None),
        ScriptedResponse::Events(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: empty_stop,
        }]),
    ])
    .await;
    let out_b = prompt_and_wait(&h_b, "p-b", "hi").await;
    assert_eq!(
        out_b,
        TurnOutcome::Completed {
            final_text: "First answer.".into(),
        }
    );

    // Subcase C: Sample 1 PauseTurn("Progress...") -> Sample 2 Stop("Final answer.")
    let (h_c, _, _) = spawn_session(vec![
        paused_text("Progress...", Some(AssistantPhase::Commentary)),
        completed_with_stop_and_phase(
            "Final answer.",
            Some(AssistantPhase::FinalAnswer),
            StopReason::Stop,
        ),
    ])
    .await;
    let out_c = prompt_and_wait(&h_c, "p-c", "hi").await;
    assert_eq!(
        out_c,
        TurnOutcome::Completed {
            final_text: "Final answer.".into(),
        }
    );
}

#[tokio::test]
async fn pause_turn_whitespace_preserves_visible_answer_and_its_formatting() {
    let answer = "  First answer.\n";
    for terminal in ["", " \t"] {
        let (handle, _, _) = spawn_session(vec![
            paused_text(answer, Some(AssistantPhase::PartialAnswer)),
            paused_text(" \n", None),
            completed_with_stop_and_phase(terminal, None, StopReason::Stop),
        ])
        .await;

        assert_eq!(
            prompt_and_wait(&handle, "p-whitespace", "hi").await,
            TurnOutcome::Completed {
                final_text: answer.into()
            }
        );
    }
}

#[tokio::test]
async fn pause_turn_respects_max_turns_limit() {
    let scripts: Vec<_> = (0..5).map(|_| paused_text("step", None)).collect();
    let (h, probe, _) = spawn_session_with_max_turns(
        scripts,
        Arc::new(AtomicPermission::deny_by_default()),
        Some(3),
    )
    .await;

    let outcome = prompt_and_wait(&h, "p-pause-max-turns", "go").await;
    assert_eq!(probe.submits.load(Ordering::SeqCst), 3);
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "step".into(),
        }
    );
}

#[tokio::test]
async fn pause_turn_mid_turn_user_steer_resets_continuation_cap_and_clears_last_paused_text() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let mut scripts = vec![ScriptedResponse::Gated {
        started: started.clone(),
        release: release.clone(),
        events: vec![paused_event(
            "Partial answer before steer",
            Some(AssistantPhase::PartialAnswer),
        )],
    }];
    // After user steer resets the 8-continuation cap: 1 initial + 8 continuations = 9 post-steer
    // samples (10 submits total). Using Commentary-only post-steer also proves user steer cleared
    // last_paused_text so the pre-steer partial answer is not returned.
    scripts.extend(
        (0..12).map(|_| paused_text("still scanning...", Some(AssistantPhase::Commentary))),
    );

    let (h, probe, _) = spawn_session(scripts).await;
    let mut ev = h.subscribe().unwrap();

    let p1_rx = send_prompt(&h, "p1", "initial", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("p1 sample 1 should start");
    let key = wait_running_key(&mut ev, "p1").await;

    let steer_rx = send_prompt(
        &h,
        "s1",
        "focus on lib.rs",
        FollowUpRoute::SteerCurrent {
            expected_target: key,
        },
    );
    wait_queue_snapshot(&mut ev, |_, queued| {
        queued.len() == 1 && queued[0].prompt_id == "s1" && queued[0].inject
    })
    .await;
    release.notify_one();

    let p1_outcome = timeout(Duration::from_secs(5), p1_rx)
        .await
        .expect("p1 oneshot timed out")
        .unwrap();
    assert_eq!(p1_outcome, TurnOutcome::Empty);
    assert_eq!(
        timeout(Duration::from_secs(2), steer_rx)
            .await
            .expect("steer oneshot timed out")
            .unwrap(),
        TurnOutcome::Steered {
            target_prompt_id: "p1".into(),
        }
    );

    assert_eq!(probe.submits.load(Ordering::SeqCst), 10);
    let mut events = recv_until_ended(&mut ev).await;
    while let Ok(Some(extra)) = timeout(Duration::from_millis(50), ev.recv()).await {
        events.push(extra);
    }
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, SessionEvent::TurnEnded { .. }))
            .count(),
        1
    );
    assert!(
        events.iter().any(|e| matches!(
            e,
            SessionEvent::Notice { text } if text.contains("paused-turn continuation limit")
        )),
        "hitting pause cap must emit a user-visible notice"
    );
    assert!(
        !events.iter().any(
            |e| matches!(e, SessionEvent::PromptStarted { prompt_id, .. } if prompt_id == "s1")
        ),
        "steer must not trigger a second independent turn"
    );

    let reqs = probe.captured_requests();
    assert_eq!(reqs.len(), 10);
    assert!(request_has_text(&reqs[1], "focus on lib.rs"));
    assert!(has_interjection_reminder(&reqs[1].items));
}

#[tokio::test]
async fn pause_turn_commentary_only_cap_returns_empty_and_emits_notice() {
    let scripts: Vec<_> = (0..12)
        .map(|_| paused_text("Scanning repo...", Some(AssistantPhase::Commentary)))
        .collect();
    let (h, probe, _) = spawn_session(scripts).await;
    let mut ev = h.subscribe().unwrap();

    let outcome = prompt_and_wait(&h, "p-commentary-cap", "go").await;
    assert_eq!(probe.submits.load(Ordering::SeqCst), 9);
    assert_eq!(outcome, TurnOutcome::Empty);

    let events = recv_until_ended(&mut ev).await;
    assert!(events.iter().any(|e| matches!(
        e,
        SessionEvent::Notice { text } if text.contains("paused-turn continuation limit")
    )));
}

#[tokio::test]
async fn pause_turn_commentary_does_not_overwrite_prior_partial_answer_on_cap() {
    let mut scripts = vec![paused_text(
        "Partial answer.",
        Some(AssistantPhase::PartialAnswer),
    )];
    scripts.extend(
        (0..10).map(|_| paused_text("Still checking...", Some(AssistantPhase::Commentary))),
    );
    let (h, probe, _) = spawn_session(scripts).await;
    let mut ev = h.subscribe().unwrap();

    let outcome = prompt_and_wait(&h, "p-partial-commentary-cap", "go").await;
    assert_eq!(probe.submits.load(Ordering::SeqCst), 9);
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "Partial answer.".into(),
        }
    );
    let events = recv_until_ended(&mut ev).await;
    assert!(events.iter().any(|e| matches!(
        e,
        SessionEvent::Notice { text } if text.contains("paused-turn continuation limit")
    )));
}

#[tokio::test]
async fn pause_turn_truncated_or_failed_tool_does_not_reset_consecutive_cap() {
    // Subcase A: MaxTokens truncated tool call never executes and must not reset the 8-cap.
    let mut scripts_a: Vec<_> = (0..5).map(|_| paused_text("phase1", None)).collect();
    let mut truncated_resp = ConversationResponse::with_items(vec![ConversationItem::assistant(
        "",
        vec![tool_call("c-trunc", "list_dir", r#"{"file_path":"."#)],
    )]);
    truncated_resp.stop_reason = Some(StopReason::MaxTokens);
    scripts_a.push(ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: truncated_resp,
    }]));
    // Remaining consecutive budget is 3 (5 + 3 = 8), so 4th post-tool PauseTurn stops cleanly.
    scripts_a.extend((0..6).map(|_| paused_text("phase2", None)));

    let (h_a, probe_a, _) = spawn_session(scripts_a).await;
    let out_a = prompt_and_wait(&h_a, "p-trunc-no-reset", "go").await;
    // 5 pauses + 1 truncated tool + 3 pauses + 1 capped pause = 10 submits.
    assert_eq!(probe_a.submits.load(Ordering::SeqCst), 10);
    assert_eq!(
        out_a,
        TurnOutcome::Completed {
            final_text: "phase2".into(),
        }
    );

    // Subcase B: Unknown/failed tool call (ok == false) must not reset the 8-cap.
    let mut scripts_b: Vec<_> = (0..5).map(|_| paused_text("phase1", None)).collect();
    scripts_b.push(completed_with_calls(
        "",
        vec![tool_call("c-bad", "nonexistent_tool", r#"{}"#)],
    ));
    scripts_b.extend((0..6).map(|_| paused_text("phase2", None)));

    let (h_b, probe_b, _) = spawn_session(scripts_b).await;
    let out_b = prompt_and_wait(&h_b, "p-failed-tool-no-reset", "go").await;
    assert_eq!(probe_b.submits.load(Ordering::SeqCst), 10);
    assert_eq!(
        out_b,
        TurnOutcome::Completed {
            final_text: "phase2".into(),
        }
    );
}

#[tokio::test]
async fn pause_turn_total_cap_stops_alternating_pause_and_tool_loop() {
    // 4 cycles of (7 PauseTurn + 1 succeeded list_dir) = 28 pauses requested.
    // Total pause cap is 24: 7 + 7 + 7 + 3 = 24 continuations; the 25th PauseTurn stops cleanly.
    let mut scripts = Vec::new();
    for round in 0..4 {
        for step in 0..7 {
            scripts.push(paused_text(
                &format!("r{round}-s{step}"),
                Some(AssistantPhase::Commentary),
            ));
        }
        scripts.push(completed_with_calls(
            "",
            vec![tool_call(
                &format!("c-{round}"),
                "list_dir",
                r#"{"file_path":"."}"#,
            )],
        ));
    }
    scripts.push(completed_text("should-not-run"));

    let (h, probe, _) = spawn_session(scripts).await;
    let mut ev = h.subscribe().unwrap();
    let outcome = prompt_and_wait(&h, "p-total-pause-cap", "go").await;
    // 3 full cycles * (7 pauses + 1 tool) = 24 submits (21 pauses)
    // + 3 more pause continuations + 1 capped pause = 28 submits total.
    assert_eq!(probe.submits.load(Ordering::SeqCst), 28);
    assert_eq!(outcome, TurnOutcome::Empty);
    let events = recv_until_ended(&mut ev).await;
    assert!(events.iter().any(|e| matches!(
        e,
        SessionEvent::Notice { text } if text.contains("paused-turn continuation limit")
    )));
}

#[tokio::test]
async fn pause_turn_top_auto_compact_clears_last_paused_text() {
    let mut empty_stop = ConversationResponse::with_items(vec![]);
    empty_stop.stop_reason = Some(StopReason::Stop);

    // Context window 6000; seed history well below auto-compact threshold so Sample 1 runs first,
    // persists a large PartialAnswer that pushes estimated tokens over the auto-compact threshold,
    // triggering top-of-loop auto-compact before Sample 2.
    let (h, probe, chat) = spawn_session_with_chat_context(
        vec![
            paused_text(&"A".repeat(18_000), Some(AssistantPhase::PartialAnswer)),
            completed_compact_summary("auto-compacted-after-pause"),
            ScriptedResponse::Events(vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: empty_stop,
            }]),
        ],
        6000,
    )
    .await;
    seed_user_turns_with(&chat, 2, &"x".repeat(800)).await;

    let outcome = prompt_and_wait(&h, "p-top-compact-clears", "go").await;
    assert_eq!(probe.submits.load(Ordering::SeqCst), 3);
    assert_eq!(summarizer_submit_count(&probe), 1);
    assert_eq!(outcome, TurnOutcome::Empty);
}

#[tokio::test]
async fn pause_turn_cancel_between_resamples_returns_cancelled_not_completed() {
    let sample2_started = Arc::new(Notify::new());
    let sample2_release = Arc::new(Notify::new());
    let (h, probe, _) = spawn_session(vec![
        paused_text("Partial answer.", Some(AssistantPhase::PartialAnswer)),
        ScriptedResponse::Gated {
            started: sample2_started.clone(),
            release: sample2_release.clone(),
            events: vec![completed_event("should not finish")],
        },
    ])
    .await;

    let rx = send_prompt(&h, "p-cancel-pause", "go", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), sample2_started.notified())
        .await
        .expect("second sample should start after PauseTurn");
    let (cancel_tx, _cancel_rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: false,
        quiet_drop: false,
        respond_to: cancel_tx,
    });
    sample2_release.notify_one();

    let outcome = timeout(Duration::from_secs(5), rx)
        .await
        .expect("cancelled turn timed out")
        .unwrap();
    assert_eq!(probe.submits.load(Ordering::SeqCst), 2);
    assert_eq!(outcome, TurnOutcome::Cancelled);
}

#[tokio::test]
async fn empty_pause_turn_retries_up_to_cap_then_returns_empty() {
    let scripts: Vec<_> = (0..10)
        .map(|_| {
            let mut response = ConversationResponse::with_items(vec![]);
            response.stop_reason = Some(StopReason::PauseTurn);
            ScriptedResponse::Events(vec![SamplingEvent::Completed {
                request_id: String::new(),
                response,
            }])
        })
        .collect();
    let (h, probe, _) = spawn_session(scripts).await;

    let outcome = prompt_and_wait(&h, "p-empty-pause", "go").await;
    assert_eq!(probe.submits.load(Ordering::SeqCst), 9);
    assert_eq!(outcome, TurnOutcome::Empty);
}

#[tokio::test]
async fn send_now_preserves_in_flight_auto_compact_and_skips_recompact() {
    let compact_started = Arc::new(Notify::new());
    let compact_release = Arc::new(Notify::new());
    let (h, probe, chat) = spawn_session_with_chat_context(
        vec![
            ScriptedResponse::Gated {
                started: compact_started.clone(),
                release: compact_release.clone(),
                events: vec![completed_event(&compacted_summary("auto-preserved"))],
            },
            completed_text("from-selected"),
            completed_text("from-remaining"),
        ],
        6000,
    )
    .await;
    seed_user_turns_with(&chat, 5, &"x".repeat(2000)).await;
    let mut ev = h.subscribe().unwrap();

    let mut a_rx = send_prompt(&h, "A", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), compact_started.notified())
        .await
        .expect("A should enter auto-compact");

    let q_rx = send_prompt(&h, "Q", "keep-queued", FollowUpRoute::Queue);
    let w_rx = send_prompt(&h, "W", "send-now", FollowUpRoute::Queue);
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("A")
            && queued.len() == 2
            && queued[0].prompt_id == "Q"
            && queued[1].prompt_id == "W"
    })
    .await;

    h.send(SessionCommand::QueueSendNow {
        prompt_id: "W".into(),
    });
    assert!(
        timeout(Duration::from_millis(80), &mut a_rx).await.is_err(),
        "Send now must not abort in-flight auto-compact"
    );

    compact_release.notify_one();

    let a_outcome = timeout(Duration::from_secs(5), a_rx)
        .await
        .expect("A oneshot timed out")
        .unwrap();
    assert_eq!(a_outcome, TurnOutcome::Cancelled);

    let w_outcome = timeout(Duration::from_secs(5), w_rx)
        .await
        .expect("W oneshot timed out")
        .unwrap();
    assert_eq!(
        w_outcome,
        TurnOutcome::Completed {
            final_text: "from-selected".into(),
        }
    );

    let q_outcome = timeout(Duration::from_secs(5), q_rx)
        .await
        .expect("Q oneshot timed out")
        .unwrap();
    assert_eq!(
        q_outcome,
        TurnOutcome::Completed {
            final_text: "from-remaining".into(),
        }
    );

    assert_eq!(
        summarizer_submit_count(&probe),
        1,
        "selected prompt must reuse committed auto-compact without re-compacting"
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 3);

    let items = chat.items().await.unwrap();
    assert!(items.iter().any(|item| matches!(
        item,
        ConversationItem::SystemReminder(r)
            if r.content.contains(CONTINUATION_PREFIX) && r.content.contains("auto-preserved")
    )));
    assert!(!items
        .iter()
        .any(|item| matches!(item, ConversationItem::User(u) if u.content == "u1")));
    assert!(items
        .iter()
        .any(|item| matches!(item, ConversationItem::User(u) if u.content == "send-now")));
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn send_now_preserves_in_flight_hard_compact_after_overflow() {
    let compact_started = Arc::new(Notify::new());
    let compact_release = Arc::new(Notify::new());
    let (h, probe, chat) = spawn_session_with_chat(vec![
        overflow_response(),
        ScriptedResponse::Gated {
            started: compact_started.clone(),
            release: compact_release.clone(),
            events: vec![completed_event(&compacted_summary("hard-preserved"))],
        },
        completed_text("from-w"),
    ])
    .await;
    seed_user_turns(&chat, 5).await;
    let mut ev = h.subscribe().unwrap();

    let mut a_rx = send_prompt(&h, "A", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), compact_started.notified())
        .await
        .expect("A should enter overflow hard-compact");

    let w_rx = send_prompt(&h, "W", "send-now", FollowUpRoute::Queue);
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("A") && queued.len() == 1 && queued[0].prompt_id == "W"
    })
    .await;

    h.send(SessionCommand::QueueSendNow {
        prompt_id: "W".into(),
    });
    assert!(
        timeout(Duration::from_millis(80), &mut a_rx).await.is_err(),
        "Send now must not abort in-flight hard-compact"
    );

    compact_release.notify_one();

    let a_outcome = timeout(Duration::from_secs(5), a_rx)
        .await
        .expect("A oneshot timed out")
        .unwrap();
    assert_eq!(a_outcome, TurnOutcome::Cancelled);

    let w_outcome = timeout(Duration::from_secs(5), w_rx)
        .await
        .expect("W oneshot timed out")
        .unwrap();
    assert_eq!(
        w_outcome,
        TurnOutcome::Completed {
            final_text: "from-w".into(),
        }
    );

    assert_eq!(summarizer_submit_count(&probe), 1);
    assert_eq!(probe.submits.load(Ordering::SeqCst), 3);

    let items = chat.items().await.unwrap();
    assert!(items.iter().any(|item| matches!(
        item,
        ConversationItem::SystemReminder(r)
            if r.content.contains(CONTINUATION_PREFIX) && r.content.contains("hard-preserved")
    )));
    assert!(!items
        .iter()
        .any(|item| matches!(item, ConversationItem::User(u) if u.content == "u1")));
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn hard_cancel_after_send_now_aborts_in_flight_auto_compact() {
    let compact_started = Arc::new(Notify::new());
    let (h, probe, chat) = spawn_session_with_chat_context(
        vec![
            gated_until_cancel(compact_started.clone()),
            completed_text("unused"),
        ],
        3600,
    )
    .await;
    seed_user_turns_with(&chat, 5, &"x".repeat(1200)).await;
    let mut ev = h.subscribe().unwrap();

    let mut a_rx = send_prompt(&h, "A", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), compact_started.notified())
        .await
        .expect("A should enter auto-compact");

    let w_rx = send_prompt(&h, "W", "send-now", FollowUpRoute::Queue);
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("A") && queued.len() == 1 && queued[0].prompt_id == "W"
    })
    .await;

    h.send(SessionCommand::QueueSendNow {
        prompt_id: "W".into(),
    });
    assert!(
        timeout(Duration::from_millis(80), &mut a_rx).await.is_err(),
        "Send now must leave auto-compact running until hard cancel"
    );

    let (cancel_tx, cancel_rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: false,
        respond_to: cancel_tx,
    });

    assert_eq!(
        timeout(Duration::from_secs(5), a_rx)
            .await
            .expect("A cancel timed out")
            .unwrap(),
        TurnOutcome::Cancelled
    );
    assert_eq!(
        timeout(Duration::from_secs(5), w_rx)
            .await
            .expect("W cancel timed out")
            .unwrap(),
        TurnOutcome::Cancelled
    );
    timeout(Duration::from_secs(5), cancel_rx)
        .await
        .expect("cancel ack timed out")
        .unwrap();

    assert_eq!(summarizer_submit_count(&probe), 1);
    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
    let items = chat.items().await.unwrap();
    assert!(
        items
            .iter()
            .any(|item| matches!(item, ConversationItem::User(u) if u.content == "u1")),
        "hard cancel must abort compaction without committing"
    );
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn send_now_edit_hold_on_selected_row_during_preserved_compact_waits_for_save() {
    let compact_started = Arc::new(Notify::new());
    let compact_release = Arc::new(Notify::new());
    let (h, probe, chat) = spawn_session_with_chat_context(
        vec![
            ScriptedResponse::Gated {
                started: compact_started.clone(),
                release: compact_release.clone(),
                events: vec![completed_event(&compacted_summary("edit-preserved"))],
            },
            completed_text("from-edited-w"),
            completed_text("from-q"),
        ],
        6000,
    )
    .await;
    seed_user_turns_with(&chat, 5, &"x".repeat(2000)).await;
    let mut ev = h.subscribe().unwrap();

    let a_rx = send_prompt(&h, "A", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), compact_started.notified())
        .await
        .expect("A should enter auto-compact");

    let q_rx = send_prompt(&h, "Q", "keep-queued", FollowUpRoute::Queue);
    let mut w_rx = send_prompt(&h, "W", "stale-draft", FollowUpRoute::Queue);
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("A")
            && queued.len() == 2
            && queued[0].prompt_id == "Q"
            && queued[1].prompt_id == "W"
    })
    .await;

    h.send(SessionCommand::QueueSendNow {
        prompt_id: "W".into(),
    });
    h.send(SessionCommand::QueueBeginEdit {
        prompt_id: "W".into(),
    });
    compact_release.notify_one();

    let a_outcome = timeout(Duration::from_secs(5), a_rx)
        .await
        .expect("A oneshot timed out")
        .unwrap();
    assert_eq!(a_outcome, TurnOutcome::Cancelled);

    wait_queue_state(&mut ev, |running, queued| {
        running.is_none() && queued.len() == 2 && queued[0].prompt_id == "W"
    })
    .await;
    assert!(
        timeout(Duration::from_millis(80), &mut w_rx).await.is_err(),
        "W must not start with stale draft while held for edit"
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);

    h.send(SessionCommand::QueueEdit {
        prompt_id: "W".into(),
        text: "edited-draft".into(),
        image_spans: Vec::new(),
        drain: true,
    });

    let w_outcome = timeout(Duration::from_secs(5), w_rx)
        .await
        .expect("W oneshot timed out")
        .unwrap();
    assert_eq!(
        w_outcome,
        TurnOutcome::Completed {
            final_text: "from-edited-w".into(),
        }
    );

    let q_outcome = timeout(Duration::from_secs(5), q_rx)
        .await
        .expect("Q oneshot timed out")
        .unwrap();
    assert_eq!(
        q_outcome,
        TurnOutcome::Completed {
            final_text: "from-q".into(),
        }
    );

    assert_eq!(summarizer_submit_count(&probe), 1);
    let items = chat.items().await.unwrap();
    assert!(items
        .iter()
        .any(|item| matches!(item, ConversationItem::User(u) if u.content == "edited-draft")));
    assert!(!items
        .iter()
        .any(|item| matches!(item, ConversationItem::User(u) if u.content == "stale-draft")));
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn hard_cancel_during_compact_retry_backoff_aborts_promptly() {
    let (h, probe, chat) = spawn_session_with_chat_context(
        vec![
            completed_text(""),
            gated_until_cancel(Arc::new(Notify::new())),
        ],
        3600,
    )
    .await;
    seed_user_turns_with(&chat, 5, &"x".repeat(1200)).await;

    let a_rx = send_prompt(&h, "A", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), async {
        while probe.submits.load(Ordering::SeqCst) < 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("summarizer should submit attempt 1");
    tokio::time::sleep(Duration::from_millis(50)).await;

    let (cancel_tx, cancel_rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: false,
        respond_to: cancel_tx,
    });

    let a_outcome = timeout(Duration::from_millis(500), a_rx)
        .await
        .expect("hard cancel during compact retry backoff must abort promptly")
        .unwrap();
    assert_eq!(a_outcome, TurnOutcome::Cancelled);
    timeout(Duration::from_millis(500), cancel_rx)
        .await
        .expect("cancel ack during compact retry backoff must resolve promptly")
        .unwrap();
    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn send_now_during_toolless_over_window_hard_compact_at_max_turns_returns_cancelled() {
    let compact_started = Arc::new(Notify::new());
    let compact_release = Arc::new(Notify::new());
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    std::fs::write(cwd.join("README"), "readme body\n").unwrap();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, probe) = scripted_handle_with_limits(
        vec![
            completed_text_with_usage("<tool_call>", 17_000),
            ScriptedResponse::Gated {
                started: compact_started.clone(),
                release: compact_release.clone(),
                events: vec![completed_event(&compacted_summary(
                    "over-complete-send-now",
                ))],
            },
            completed_text("from-w"),
        ],
        USAGE_WINDOW,
        8,
    );
    let h = AgentHost::new_session_with_handles_and_max_turns(
        cwd,
        sampler,
        chat.clone(),
        Arc::new(AtomicPermission::deny_by_default()),
        test_wiring(),
        Some(1),
    );
    seed_user_turns_with(&chat, 5, &"x".repeat(2000)).await;
    let mut ev = h.subscribe().unwrap();

    let mut a_rx = send_prompt(&h, "A", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), compact_started.notified())
        .await
        .expect("A should enter post-response hard-compact");

    let w_rx = send_prompt(&h, "W", "send-now", FollowUpRoute::Queue);
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("A") && queued.len() == 1 && queued[0].prompt_id == "W"
    })
    .await;

    h.send(SessionCommand::QueueSendNow {
        prompt_id: "W".into(),
    });
    assert!(
        timeout(Duration::from_millis(80), &mut a_rx).await.is_err(),
        "Send now must not abort in-flight post-response hard-compact"
    );
    compact_release.notify_one();

    let a_outcome = timeout(Duration::from_secs(5), a_rx)
        .await
        .expect("A oneshot timed out")
        .unwrap();
    assert_eq!(a_outcome, TurnOutcome::Cancelled);

    let w_outcome = timeout(Duration::from_secs(5), w_rx)
        .await
        .expect("W oneshot timed out")
        .unwrap();
    assert_eq!(
        w_outcome,
        TurnOutcome::Completed {
            final_text: "from-w".into(),
        }
    );
    assert_eq!(summarizer_submit_count(&probe), 1);
    assert_eq!(probe.submits.load(Ordering::SeqCst), 3);
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn send_now_during_overflow_hard_compact_fallthrough_returns_cancelled() {
    let compact_started = Arc::new(Notify::new());
    let compact_release = Arc::new(Notify::new());
    let (h, probe, chat) = spawn_session_with_chat(vec![
        overflow_response(),
        ScriptedResponse::Gated {
            started: compact_started.clone(),
            release: compact_release.clone(),
            events: vec![SamplingEvent::Error {
                request_id: String::new(),
                error: context_overflow_error(),
            }],
        },
        // This tiny text-only history cannot shrink again after Fitted.
        overflow_response(),
        completed_text("from-w"),
    ])
    .await;
    seed_user_turns(&chat, 5).await;
    let mut ev = h.subscribe().unwrap();

    let a_rx = send_prompt(&h, "A", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), compact_started.notified())
        .await
        .expect("A should enter overflow hard-compact");

    let w_rx = send_prompt(&h, "W", "send-now", FollowUpRoute::Queue);
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("A") && queued.len() == 1 && queued[0].prompt_id == "W"
    })
    .await;

    h.send(SessionCommand::QueueSendNow {
        prompt_id: "W".into(),
    });
    compact_release.notify_one();

    let a_outcome = timeout(Duration::from_secs(5), a_rx)
        .await
        .expect("A oneshot timed out")
        .unwrap();
    assert_eq!(a_outcome, TurnOutcome::Cancelled);

    let w_outcome = timeout(Duration::from_secs(5), w_rx)
        .await
        .expect("W oneshot timed out")
        .unwrap();
    assert_eq!(
        w_outcome,
        TurnOutcome::Completed {
            final_text: "from-w".into(),
        }
    );
    let compact = compact_requests(&probe);
    assert_eq!(compact.len(), 2);
    assert!(
        sampler::estimate_request_token_budget(&compact[1]).input_tokens()
            < sampler::estimate_request_token_budget(&compact[0]).input_tokens()
    );
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn send_now_remove_selected_then_reselect_during_preserved_compact_starts_new_selection() {
    let compact_started = Arc::new(Notify::new());
    let compact_release = Arc::new(Notify::new());
    let (h, probe, chat) = spawn_session_with_chat_context(
        vec![
            ScriptedResponse::Gated {
                started: compact_started.clone(),
                release: compact_release.clone(),
                events: vec![completed_event(&compacted_summary("reselect-preserved"))],
            },
            completed_text("from-w"),
        ],
        6000,
    )
    .await;
    seed_user_turns_with(&chat, 5, &"x".repeat(2000)).await;
    let mut ev = h.subscribe().unwrap();

    let a_rx = send_prompt(&h, "A", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), compact_started.notified())
        .await
        .expect("A should enter auto-compact");

    let q_rx = send_prompt(&h, "Q", "first-queued", FollowUpRoute::Queue);
    let w_rx = send_prompt(&h, "W", "second-queued", FollowUpRoute::Queue);
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("A")
            && queued.len() == 2
            && queued[0].prompt_id == "Q"
            && queued[1].prompt_id == "W"
    })
    .await;

    h.send(SessionCommand::QueueSendNow {
        prompt_id: "Q".into(),
    });
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("A")
            && queued.len() == 2
            && queued[0].prompt_id == "Q"
            && queued[1].prompt_id == "W"
    })
    .await;

    h.send(SessionCommand::QueueRemove {
        prompt_id: "Q".into(),
    });
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("A") && queued.len() == 1 && queued[0].prompt_id == "W"
    })
    .await;
    assert_eq!(
        timeout(Duration::from_secs(2), q_rx)
            .await
            .expect("Q removal should cancel Q oneshot")
            .unwrap(),
        TurnOutcome::Cancelled
    );

    h.send(SessionCommand::QueueSendNow {
        prompt_id: "W".into(),
    });
    compact_release.notify_one();

    let a_outcome = timeout(Duration::from_secs(5), a_rx)
        .await
        .expect("A oneshot timed out")
        .unwrap();
    assert_eq!(a_outcome, TurnOutcome::Cancelled);

    let w_outcome = timeout(Duration::from_secs(2), w_rx)
        .await
        .expect("W oneshot timed out")
        .unwrap();
    assert_eq!(
        w_outcome,
        TurnOutcome::Completed {
            final_text: "from-w".into(),
        }
    );
    assert_eq!(summarizer_submit_count(&probe), 1);
    assert_eq!(probe.submits.load(Ordering::SeqCst), 2);
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn manual_compact_blocks_concurrent_turn_start_from_queue_edit_and_remove() {
    let compact_started = Arc::new(Notify::new());
    let compact_release = Arc::new(Notify::new());
    let (h, probe, chat) = spawn_session_with_chat(vec![
        ScriptedResponse::Gated {
            started: compact_started.clone(),
            release: compact_release.clone(),
            events: vec![completed_event(&compacted_summary("manual-nested"))],
        },
        completed_text("from-q1"),
    ])
    .await;
    seed_user_turns_with(&chat, 3, &"answer ".repeat(30)).await;
    let mut ev = h.subscribe().unwrap();

    let (compact_tx, compact_rx) = oneshot::channel();
    h.send(SessionCommand::Compact {
        focus: None,
        respond_to: compact_tx,
    });
    timeout(Duration::from_secs(2), compact_started.notified())
        .await
        .expect("manual compact should start");

    let q1_rx = send_prompt(&h, "Q1", "draft-1", FollowUpRoute::Queue);
    let q2_rx = send_prompt(&h, "Q2", "draft-2", FollowUpRoute::Queue);
    wait_queue_state(&mut ev, |running, queued| {
        running.is_none() && queued.len() == 2
    })
    .await;

    h.send(SessionCommand::QueueBeginEdit {
        prompt_id: "Q1".into(),
    });
    h.send(SessionCommand::QueueEdit {
        prompt_id: "Q1".into(),
        text: "edited-1".into(),
        image_spans: Vec::new(),
        drain: true,
    });
    h.send(SessionCommand::QueueBeginEdit {
        prompt_id: "Q2".into(),
    });
    h.send(SessionCommand::QueueRemove {
        prompt_id: "Q2".into(),
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        probe.submits.load(Ordering::SeqCst),
        1,
        "queue edits/removals must not start turns while manual compact is active"
    );

    compact_release.notify_one();
    assert_eq!(
        timeout(Duration::from_secs(5), compact_rx)
            .await
            .expect("compact result timed out")
            .unwrap(),
        Ok(true)
    );
    assert_eq!(
        timeout(Duration::from_secs(2), q2_rx)
            .await
            .expect("Q2 cancel timed out")
            .unwrap(),
        TurnOutcome::Cancelled
    );
    assert_eq!(
        timeout(Duration::from_secs(5), q1_rx)
            .await
            .expect("Q1 should run after manual compact completes")
            .unwrap(),
        TurnOutcome::Completed {
            final_text: "from-q1".into(),
        }
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 2);
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn manual_compact_send_now_promotes_and_starts_selected_after_compact() {
    let compact_started = Arc::new(Notify::new());
    let compact_release = Arc::new(Notify::new());
    let (h, probe, chat) = spawn_session_with_chat(vec![
        ScriptedResponse::Gated {
            started: compact_started.clone(),
            release: compact_release.clone(),
            events: vec![completed_event(&compacted_summary("manual-send-now"))],
        },
        completed_text("from-q2"),
        completed_text("from-q1"),
    ])
    .await;
    seed_user_turns_with(&chat, 3, &"answer ".repeat(30)).await;
    let mut ev = h.subscribe().unwrap();

    let (compact_tx, compact_rx) = oneshot::channel();
    h.send(SessionCommand::Compact {
        focus: None,
        respond_to: compact_tx,
    });
    timeout(Duration::from_secs(2), compact_started.notified())
        .await
        .expect("manual compact should start");

    let q1_rx = send_prompt(&h, "Q1", "first-queued", FollowUpRoute::Queue);
    let q2_rx = send_prompt(&h, "Q2", "second-queued", FollowUpRoute::Queue);
    wait_queue_state(&mut ev, |running, queued| {
        running.is_none()
            && queued.len() == 2
            && queued[0].prompt_id == "Q1"
            && queued[1].prompt_id == "Q2"
    })
    .await;

    h.send(SessionCommand::QueueBeginEdit {
        prompt_id: "Q1".into(),
    });
    h.send(SessionCommand::QueueSendNow {
        prompt_id: "Q2".into(),
    });
    wait_queue_state(&mut ev, |running, queued| {
        running.is_none()
            && queued.len() == 2
            && queued[0].prompt_id == "Q2"
            && queued[1].prompt_id == "Q1"
    })
    .await;

    compact_release.notify_one();
    assert_eq!(
        timeout(Duration::from_secs(5), compact_rx)
            .await
            .expect("compact result timed out")
            .unwrap(),
        Ok(true)
    );
    assert_eq!(
        timeout(Duration::from_secs(5), q2_rx)
            .await
            .expect("Q2 should start first after manual compact")
            .unwrap(),
        TurnOutcome::Completed {
            final_text: "from-q2".into(),
        }
    );

    h.send(SessionCommand::QueueAbortEdit { drain: true });
    assert_eq!(
        timeout(Duration::from_secs(5), q1_rx)
            .await
            .expect("Q1 should run after edit abort")
            .unwrap(),
        TurnOutcome::Completed {
            final_text: "from-q1".into(),
        }
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 3);
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn manual_compact_cancel_keep_queue_does_not_auto_start_queued() {
    let compact_started = Arc::new(Notify::new());
    let (h, probe, chat) = spawn_session_with_chat(vec![
        gated_until_cancel(compact_started.clone()),
        completed_text("should-not-run"),
    ])
    .await;
    seed_user_turns_with(&chat, 3, &"answer ".repeat(30)).await;
    let mut ev = h.subscribe().unwrap();

    let (compact_tx, compact_rx) = oneshot::channel();
    h.send(SessionCommand::Compact {
        focus: None,
        respond_to: compact_tx,
    });
    timeout(Duration::from_secs(2), compact_started.notified())
        .await
        .expect("manual compact should start");

    let mut q_rx = send_prompt(&h, "Q1", "stay-queued", FollowUpRoute::Queue);
    wait_queue_state(&mut ev, |running, queued| {
        running.is_none() && queued.len() == 1 && queued[0].prompt_id == "Q1"
    })
    .await;

    let (cancel_tx, cancel_rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: false,
        quiet_drop: false,
        respond_to: cancel_tx,
    });
    timeout(Duration::from_secs(2), cancel_rx)
        .await
        .expect("cancel ack timed out")
        .unwrap();
    assert_eq!(
        timeout(Duration::from_secs(2), compact_rx)
            .await
            .expect("compact reply timed out")
            .unwrap(),
        Err("compact cancelled".into())
    );
    assert!(
        timeout(Duration::from_millis(120), &mut q_rx)
            .await
            .is_err(),
        "Cancel(drop_queue=false) during manual compact must keep Q1 queued without starting"
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn send_now_then_cancel_keep_queue_during_preserved_compact_aborts_compact_without_starting_selected(
) {
    let compact_started = Arc::new(Notify::new());
    let (h, probe, chat) = spawn_session_with_chat_context(
        vec![
            gated_until_cancel(compact_started.clone()),
            completed_text("should-not-run"),
        ],
        6000,
    )
    .await;
    seed_user_turns_with(&chat, 5, &"x".repeat(2000)).await;
    let mut ev = h.subscribe().unwrap();

    let a_rx = send_prompt(&h, "A", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), compact_started.notified())
        .await
        .expect("A should enter auto-compact");

    let mut w_rx = send_prompt(&h, "W", "stay-queued", FollowUpRoute::Queue);
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("A") && queued.len() == 1 && queued[0].prompt_id == "W"
    })
    .await;

    h.send(SessionCommand::QueueSendNow {
        prompt_id: "W".into(),
    });
    let (cancel_tx, cancel_rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: false,
        quiet_drop: false,
        respond_to: cancel_tx,
    });

    assert_eq!(
        timeout(Duration::from_secs(2), a_rx)
            .await
            .expect("A should cancel")
            .unwrap(),
        TurnOutcome::Cancelled
    );
    timeout(Duration::from_secs(2), cancel_rx)
        .await
        .expect("cancel ack timed out")
        .unwrap();
    assert!(
        timeout(Duration::from_millis(120), &mut w_rx)
            .await
            .is_err(),
        "Cancel(drop_queue=false) after Send now must abort compact without starting W"
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
    let items = chat.items().await.unwrap();
    assert!(
        items
            .iter()
            .any(|item| matches!(item, ConversationItem::User(u) if u.content == "u1")),
        "aborted compaction must preserve original history"
    );
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn rewind_cancel_send_now_then_remove_does_not_auto_start_remaining() {
    let (h, probe, _) = spawn_session(vec![completed_text("should-not-run")]).await;
    let mut ev = h.subscribe().unwrap();

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    h.set_rewind_test_hold(Some(shell::session::RewindTestHold {
        started: Arc::clone(&started),
        release: Arc::clone(&release),
    }));
    let (rw_tx, rw_rx) = oneshot::channel();
    h.send(SessionCommand::Rewind {
        target: None,
        respond_to: rw_tx,
    });
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("rewind hold should start");

    let mut q1_rx = send_prompt(&h, "Q1", "stay-queued", FollowUpRoute::Queue);
    let q2_rx = send_prompt(&h, "Q2", "selected-then-removed", FollowUpRoute::Queue);
    wait_queue_state(&mut ev, |running, queued| {
        running.is_none()
            && queued.len() == 2
            && queued[0].prompt_id == "Q1"
            && queued[1].prompt_id == "Q2"
    })
    .await;

    let (cancel_tx, cancel_rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: false,
        quiet_drop: false,
        respond_to: cancel_tx,
    });
    h.send(SessionCommand::QueueSendNow {
        prompt_id: "Q2".into(),
    });
    wait_queue_state(&mut ev, |running, queued| {
        running.is_none()
            && queued.len() == 2
            && queued[0].prompt_id == "Q2"
            && queued[1].prompt_id == "Q1"
    })
    .await;
    h.send(SessionCommand::QueueRemove {
        prompt_id: "Q2".into(),
    });
    assert_eq!(
        timeout(Duration::from_secs(2), q2_rx)
            .await
            .expect("removed Q2 should cancel")
            .unwrap(),
        TurnOutcome::Cancelled
    );

    release.notify_one();
    timeout(Duration::from_secs(2), rw_rx)
        .await
        .expect("rewind reply timed out")
        .unwrap();
    timeout(Duration::from_secs(2), cancel_rx)
        .await
        .expect("cancel ack timed out")
        .unwrap();
    assert!(
        timeout(Duration::from_millis(120), &mut q1_rx)
            .await
            .is_err(),
        "removing Q2 after Cancel + Send now must not auto-start remaining Q1"
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 0);
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn rewind_repeated_quiet_drop_cancel_preserves_first_batch() {
    let (h, probe, _) = spawn_session(Vec::new()).await;
    let mut ev = h.subscribe().unwrap();

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    h.set_rewind_test_hold(Some(shell::session::RewindTestHold {
        started: Arc::clone(&started),
        release: Arc::clone(&release),
    }));
    let (rw_tx, rw_rx) = oneshot::channel();
    h.send(SessionCommand::Rewind {
        target: None,
        respond_to: rw_tx,
    });
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("rewind hold should start");

    let q1_rx = send_prompt(&h, "Q1", "restored-draft", FollowUpRoute::Queue);
    wait_queue_state(&mut ev, |running, queued| {
        running.is_none() && queued.len() == 1 && queued[0].prompt_id == "Q1"
    })
    .await;

    let (cancel_tx_1, cancel_rx_1) = oneshot::channel();
    let (cancel_tx_2, cancel_rx_2) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: true,
        respond_to: cancel_tx_1,
    });
    assert_eq!(
        timeout(Duration::from_secs(2), q1_rx)
            .await
            .expect("Q1 should cancel")
            .unwrap(),
        TurnOutcome::Cancelled
    );
    h.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: true,
        respond_to: cancel_tx_2,
    });
    // SnapshotForSubagent executes inside poll_rewind, serving as a FIFO barrier after cancel #2.
    let _ = timeout(Duration::from_secs(2), h.snapshot_for_subagent())
        .await
        .expect("snapshot barrier during rewind");

    release.notify_one();
    timeout(Duration::from_secs(2), rw_rx)
        .await
        .expect("rewind reply timed out")
        .unwrap();
    let batch1 = timeout(Duration::from_secs(2), cancel_rx_1)
        .await
        .expect("first cancel ack")
        .unwrap();
    let batch2 = timeout(Duration::from_secs(2), cancel_rx_2)
        .await
        .expect("second cancel ack")
        .unwrap();
    assert_eq!(batch1.len(), 1, "first cancel ack lost batch: {batch1:?}");
    assert_eq!(batch1[0].text, "restored-draft");
    assert_eq!(batch2.len(), 1, "second cancel ack lost batch: {batch2:?}");
    assert_eq!(batch2[0].text, "restored-draft");
    assert_eq!(probe.submits.load(Ordering::SeqCst), 0);
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn unknown_window_large_input_and_high_usage_send_once_without_compacting() {
    let scripts = vec![completed_with_stop_usage(
        "ok",
        vec![],
        Some(StopReason::Stop),
        Some(300_000),
        Some(1),
        None,
        Some(300_001),
    )];
    let (h, probe, _) = spawn_session_with_chat_context(scripts, 0).await;
    let mut ev = h.subscribe().unwrap();
    let outcome = prompt_and_wait(&h, "unknown-large", &"x".repeat(1_040_000)).await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "ok".into(),
        }
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
    while let Ok(event) = ev.try_recv() {
        assert!(
            !matches!(event, SessionEvent::CompactionStarted { .. }),
            "unknown window must not compact: {event:?}"
        );
    }
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn unknown_overflow_recovers_once() {
    let (h, probe, chat) = spawn_session_with_chat_context(
        vec![
            ScriptedResponse::Events(vec![SamplingEvent::Error {
                request_id: String::new(),
                error: SamplingError::ContextWindowExceeded,
            }]),
            completed_compact_summary("bounded"),
            completed_text("ok"),
        ],
        0,
    )
    .await;
    seed_user_turns(&chat, 5).await;
    assert!(h
        .config_snapshot()
        .await
        .unwrap()
        .known_context_window()
        .is_none());
    assert_eq!(
        prompt_and_wait(&h, "x", "go").await,
        TurnOutcome::Completed {
            final_text: "ok".into(),
        }
    );
    assert_eq!(summarizer_submit_count(&probe), 1);
    assert_eq!(probe.submits.load(Ordering::SeqCst), 3);
    h.send(SessionCommand::Shutdown);
}

fn unoverridden_256k_config(base_url: String) -> sampler::SamplerConfig {
    let scope = ProviderScope::new(ApiBackend::ChatCompletions, "test", "gpt-5");
    sampler::SamplerConfig {
        base_url,
        api_key: None,
        model: "gpt-5".into(),
        api_backend: ApiBackend::ChatCompletions,
        auth_scheme: AuthScheme::None,
        headers: Vec::new(),
        header_values: Default::default(),
        command_cwd: None,
        query_params: Vec::new(),
        context_window: 256_000,
        context_window_overridden: false,
        max_completion_tokens: 4_096,
        max_completion_tokens_overridden: false,
        parallel_tool_calls: None,
        parallel_tool_calls_overridden: false,
        auto_compact_threshold_percent: 85,
        model_discovery: false,
        models_url: None,
        models_inherit_request_config: false,
        prompt_cache: Default::default(),
        prompt_cache_overrides: Default::default(),
        include_stream_options: false,
        accepts_images: true,
        generation: 0,
        provider_scope: scope,
    }
}

struct UnknownWindowGuardedAccess {
    authority: sampler::SamplingAuthority,
    config: sampler::SamplerConfig,
}

impl sampler::SamplingAccess for UnknownWindowGuardedAccess {
    fn owner(&self) -> sampler::SamplingOwner {
        self.authority.owner()
    }

    fn begin_turn(
        &self,
        _scope: &ProviderScope,
    ) -> Result<sampler::SamplingPermit, sampler::SamplingAccessError> {
        self.authority.issue_for_endpoint(1, self.config.clone())
    }

    fn is_current(&self, _permit: &sampler::SamplingPermit) -> bool {
        true
    }
}

fn sse_chat_completion(text: &str) -> String {
    let chunk = serde_json::json!({
        "id": "chatcmpl-1",
        "choices": [{
            "index": 0,
            "delta": { "content": text },
            "finish_reason": serde_json::Value::Null,
        }]
    });
    let done = serde_json::json!({
        "id": "chatcmpl-1",
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": "stop",
        }]
    });
    format!("data: {chunk}\n\ndata: {done}\n\ndata: [DONE]\n\n")
}

async fn run_unknown_256k_overflow_case(guarded: bool) {
    use std::sync::atomic::AtomicUsize;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    let server = MockServer::builder().start().await;
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = calls.clone();
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            move |_req: &Request| match calls_ref.fetch_add(1, Ordering::SeqCst) {
                0 => ResponseTemplate::new(400).set_body_json(serde_json::json!({
                    "error": {
                        "message": "prompt is too long for this model",
                        "code": "context_length_exceeded"
                    }
                })),
                1 => ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse_chat_completion(&compacted_summary("bounded"))),
                _ => ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse_chat_completion("ok")),
            },
        )
        .expect(3)
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    std::fs::write(cwd.join("README"), "readme body\n").unwrap();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let config = unoverridden_256k_config(format!("{}/v1", server.uri()));
    let sampler = if guarded {
        let access = Arc::new(UnknownWindowGuardedAccess {
            authority: sampler::SamplingAuthority::new(),
            config: config.clone(),
        });
        sampler::SamplerHandle::spawn_with_access(config, access)
    } else {
        sampler::SamplerHandle::spawn(config)
    };
    let h = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat.clone(),
        Arc::new(AtomicPermission::deny_by_default()),
        test_wiring(),
    );
    seed_user_turns(&chat, 5).await;
    let snap = h.config_snapshot().await.unwrap();
    assert_eq!(snap.context_window, 256_000);
    assert!(snap.known_context_window().is_none());

    assert_eq!(
        prompt_and_wait(&h, "x", "go").await,
        TurnOutcome::Completed {
            final_text: "ok".into(),
        }
    );
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 3);
    let summary_body: serde_json::Value = serde_json::from_slice(&requests[1].body).unwrap();
    assert!(summary_body["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .to_string()
        .contains("<summary_request>"));
    if guarded {
        // The permit uses an endpoint-derived replay scope, distinct from
        // this fixture's named context. Fitted sends neither tools nor choice.
        assert!(summary_body["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("summarizing conversations"));
        assert!(summary_body.get("tools").is_none());
        assert!(summary_body.get("tool_choice").is_none());
    } else {
        let main: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert!(!main["tools"].as_array().unwrap().is_empty());
        assert_eq!(summary_body["tools"], main["tools"]);
        assert_eq!(summary_body["tool_choice"], "none");
    }
    h.send(SessionCommand::Shutdown);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_unoverridden_256k_native_and_guarded_recover_once() {
    run_unknown_256k_overflow_case(false).await;
    run_unknown_256k_overflow_case(true).await;
}

#[tokio::test]
async fn unknown_manual_compact_cancel_keeps_history_unchanged() {
    let started = Arc::new(Notify::new());
    let (h, probe, chat) =
        spawn_session_with_chat_context(vec![gated_until_cancel(started.clone())], 0).await;
    seed_user_turns_with(&chat, 5, &"answer ".repeat(20)).await;
    assert!(h
        .config_snapshot()
        .await
        .unwrap()
        .known_context_window()
        .is_none());
    let before = chat.items().await.unwrap();

    let (tx, rx) = oneshot::channel();
    h.send(SessionCommand::Compact {
        focus: None,
        respond_to: tx,
    });
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("manual compact should start sampling");

    let (cancel_tx, cancel_rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: false,
        respond_to: cancel_tx,
    });
    timeout(Duration::from_secs(5), cancel_rx)
        .await
        .expect("cancel ack")
        .unwrap();
    let result = timeout(Duration::from_secs(5), rx)
        .await
        .expect("compact result")
        .unwrap();
    assert_eq!(result, Err("compact cancelled".into()));
    assert_eq!(summarizer_submit_count(&probe), 1);
    assert_eq!(chat.items().await.unwrap(), before);
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn unknown_overflow_ladder_shrinks_tool_previews_then_recovers_on_next_prompt() {
    // Verbatim, Fitted previews from 4096 down to 128 bytes, then Lossy.
    const PREVIEWS: usize = 6;
    const SUMMARIES: usize = 1 + PREVIEWS + 1;
    let mut scripts = overflow_ladder(1 + SUMMARIES);
    scripts.extend([
        overflow_response(),
        completed_compact_summary("recovered"),
        completed_text("ok p2"),
    ]);
    let (h, probe, chat) = spawn_session_with_chat_context(scripts, 0).await;
    chat.push_user_message("first".into()).await.unwrap();
    chat.push_assistant(AssistantItem {
        content: String::new(),
        tool_calls: vec![tool_call("c-old", "bash", "{}")],
        created_at: None,
        display: None,
        phase: None,
        responses_tool_ids_paired: None,
    })
    .await
    .unwrap();
    chat.push_item(ConversationItem::tool_result("c-old", "OLD".repeat(10_000)))
        .await
        .unwrap();
    seed_user_turns(&chat, 2).await;
    assert!(h
        .config_snapshot()
        .await
        .unwrap()
        .known_context_window()
        .is_none());

    let p1 = prompt_and_wait(&h, "p1", "go").await;
    assert!(
        matches!(p1, TurnOutcome::Error { .. }),
        "exhausted overflow ladder must return error, got {p1:?}"
    );
    let p1_compacts = compact_requests(&probe);
    assert_eq!(p1_compacts.len(), SUMMARIES);
    assert_verbatim_compact_request(&p1_compacts[0]);
    for request in &p1_compacts[1..] {
        assert_degraded_compact_request(request);
    }
    let sizes: Vec<u64> = p1_compacts
        .iter()
        .map(|req| sampler::estimate_request_token_budget(req).input_tokens())
        .collect();
    assert!(
        sizes.windows(2).all(|pair| pair[0] > pair[1]),
        "consecutive unknown compact submits must strictly shrink: {sizes:?}"
    );
    let evidence: Vec<_> = p1_compacts
        .iter()
        .map(|request| {
            request
                .items
                .iter()
                .map(|item| match item {
                    ConversationItem::User(u) => u.content.matches("OLD").count(),
                    ConversationItem::ToolResult(t) => t.content.matches("OLD").count(),
                    _ => 0,
                })
                .sum::<usize>()
        })
        .collect();
    assert_eq!(evidence[0], 10_000);
    assert_eq!(evidence[SUMMARIES - 1], 0);
    assert!(
        evidence.windows(2).all(|pair| pair[0] > pair[1]),
        "{evidence:?}"
    );

    let p2 = prompt_and_wait(&h, "p2", "again").await;
    assert_eq!(
        p2,
        TurnOutcome::Completed {
            final_text: "ok p2".into(),
        }
    );
    assert_eq!(summarizer_submit_count(&probe), SUMMARIES + 1);
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn unknown_overflow_halves_a_lossy_stage_identical_to_fitted() {
    for len in [2_000, 4_000] {
        let (handle, probe, chat) = spawn_session_with_chat_context(
            vec![
                overflow_response(),
                overflow_response(),
                completed_compact_summary("recovered"),
            ],
            0,
        )
        .await;
        seed_user_turns_with(&chat, 5, &"a".repeat(len)).await;
        assert_eq!(compact_and_wait(&handle).await, Ok(true));
        let sizes: Vec<_> = compact_requests(&probe)
            .iter()
            .map(|req| sampler::estimate_request_token_budget(req).input_tokens())
            .collect();
        assert_eq!(sizes.len(), 3);
        assert!(
            sizes[0] > sizes[1] && sizes[2] <= sizes[1] / 2 + 4,
            "{sizes:?}"
        );
        handle.send(SessionCommand::Shutdown);
    }
}

#[tokio::test]
async fn unknown_overflow_stops_when_next_stage_cannot_shrink_and_next_prompt_recovers() {
    let mut scripts = vec![overflow_response()];
    scripts.extend(overflow_ladder(2));
    scripts.extend([
        overflow_response(),
        completed_compact_summary("recovered"),
        completed_text("ok p2"),
    ]);
    let (h, probe, chat) = spawn_session_with_chat_context(scripts, 0).await;
    seed_user_turns(&chat, 5).await;
    assert!(h
        .config_snapshot()
        .await
        .unwrap()
        .known_context_window()
        .is_none());

    let p1 = prompt_and_wait(&h, "p1", "go").await;
    assert!(
        matches!(p1, TurnOutcome::Error { .. }),
        "non-shrinking unknown overflow must return visible error, got {p1:?}"
    );
    let p1_compacts = compact_requests(&probe);
    assert_eq!(
        p1_compacts.len(),
        2,
        "Lossy with the same token count as Fitted must not be sent"
    );
    let s0 = sampler::estimate_request_token_budget(&p1_compacts[0]).input_tokens();
    let s1 = sampler::estimate_request_token_budget(&p1_compacts[1]).input_tokens();
    assert!(
        s0 > s1,
        "sent unknown compact inputs must strictly shrink: [{s0}, {s1}]"
    );

    let p2 = prompt_and_wait(&h, "p2", "again").await;
    assert_eq!(
        p2,
        TurnOutcome::Completed {
            final_text: "ok p2".into(),
        }
    );
    assert_eq!(summarizer_submit_count(&probe), 3);
    h.send(SessionCommand::Shutdown);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_bare_http_413_posts_once() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::builder().start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(413).set_body_string("payload too large"))
        .expect(1)
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    std::fs::write(cwd.join("README"), "readme body\n").unwrap();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let sampler =
        sampler::SamplerHandle::spawn(unoverridden_256k_config(format!("{}/v1", server.uri())));
    let h = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat.clone(),
        Arc::new(AtomicPermission::deny_by_default()),
        test_wiring(),
    );
    seed_user_turns(&chat, 5).await;
    assert!(h
        .config_snapshot()
        .await
        .unwrap()
        .known_context_window()
        .is_none());

    let outcome = prompt_and_wait(&h, "bare-413", "go").await;
    assert!(
        matches!(outcome, TurnOutcome::Error { .. }),
        "bare HTTP 413 must return error directly, got {outcome:?}"
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn bg_contract_end_paths_hard_limits() {
    use protocol::BackgroundReportReason::{MaxTurns, Stationarity};
    for (steps, scripts, reason) in [
        (1, vec![identical_read("once")], MaxTurns),
        (1, vec![completed_text("已修复")], MaxTurns),
        (
            2,
            vec![
                paused_text("已修复", Some(AssistantPhase::PartialAnswer)),
                ScriptedResponse::Events(vec![SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::with_items(vec![]),
                }]),
            ],
            MaxTurns,
        ),
        (
            9,
            (0..9)
                .map(|_| paused_text("已修复", Some(AssistantPhase::PartialAnswer)))
                .collect(),
            MaxTurns,
        ),
        (
            16,
            (0..16)
                .map(|i| identical_read(&format!("read{i}")))
                .collect(),
            Stationarity,
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_path_buf();
        std::fs::write(cwd.join("README"), "readme body\n").unwrap();
        let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
            .await
            .unwrap();
        let (sampler, probe) = scripted_handle(scripts);
        let h = AgentHost::new_session_with_handles_and_max_turns(
            cwd,
            sampler,
            chat,
            Arc::new(AtomicPermission::allow_all()),
            test_wiring()
                .with_interaction_mode(agent::InteractionMode::Headless)
                .with_background_task_auto_wake(false),
            Some(if reason == Stationarity { 20 } else { steps }),
        );
        let tasks = h.tasks().unwrap();
        let id = tasks.register_reserved(
            tasks.reserve_capacity().unwrap(),
            "verify".into(),
            1,
            Default::default(),
            None,
        );
        let receipt = h.subscribe_turn_report("limit");
        let out = prompt_and_wait(&h, "limit", "test").await;
        assert!(
            matches!(&out,TurnOutcome::Error{message} if message.contains("Background task verification incomplete.")),
            "{out:?}"
        );
        let report = h.receive_turn_report(receipt).await.unwrap().unwrap();
        assert_eq!(report.reason, Some(reason));
        assert_eq!(report.unresolved[0].task_id, id);
        assert_eq!(probe.captured_requests().len(), steps as usize);
    }
}

#[tokio::test]
async fn bg_contract_end_paths_steer_precedes_first_reminder() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let mut scripts = vec![ScriptedResponse::Gated {
        started: started.clone(),
        release: release.clone(),
        events: vec![completed_event("early")],
    }];
    scripts.extend((0..4).map(|_| completed_text("again")));
    let dir = tempfile::tempdir().unwrap();
    let chat = ChatStateHandle::spawn(dir.path().join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, probe) = scripted_handle(scripts);
    let h = AgentHost::new_session_with_handles_and_max_turns(
        dir.path().into(),
        sampler,
        chat,
        Arc::new(AtomicPermission::allow_all()),
        test_wiring()
            .with_interaction_mode(agent::InteractionMode::Headless)
            .with_background_task_auto_wake(false),
        Some(5),
    );
    let tasks = h.tasks().unwrap();
    tasks.register_reserved(
        tasks.reserve_capacity().unwrap(),
        "verify".into(),
        1,
        Default::default(),
        None,
    );
    let mut ev = h.subscribe().unwrap();
    let original = send_prompt(&h, "original", "verify", FollowUpRoute::Queue);
    timeout(Duration::from_secs(5), started.notified())
        .await
        .unwrap();
    let key = wait_running_key(&mut ev, "original").await;
    let steer = send_prompt(
        &h,
        "s1",
        "focus",
        FollowUpRoute::SteerCurrent {
            expected_target: key,
        },
    );
    wait_queue_snapshot(&mut ev, |_, queued| queued.len() == 1 && queued[0].inject).await;
    release.notify_one();
    assert!(matches!(
        timeout(Duration::from_secs(5), original)
            .await
            .unwrap()
            .unwrap(),
        TurnOutcome::Error { .. }
    ));
    assert_eq!(
        steer.await.unwrap(),
        TurnOutcome::Steered {
            target_prompt_id: "original".into()
        }
    );
    let requests = probe.captured_requests();
    assert_eq!(requests.len(), 5);
    assert!(!requests[1].items.iter().any(
        |i| matches!(i,ConversationItem::SystemReminder(r) if r.content.contains("Reminder 1."))
    ));
    assert!(requests[2].items.iter().any(
        |i| matches!(i,ConversationItem::SystemReminder(r) if r.content.contains("Reminder 1."))
    ));
}

#[tokio::test]
async fn cancel_during_steer_attachment_restores_input_and_omits_it_from_next_request() {
    check_cancel_before_steer_commit(false).await;
}

#[tokio::test]
async fn cancel_during_steer_rewrite_restores_input_before_rename() {
    check_cancel_before_steer_commit(true).await;
}

async fn check_cancel_before_steer_commit(during_rewrite: bool) {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (h, probe, chat) = spawn_session_with_chat(vec![
        ScriptedResponse::Gated {
            started: started.clone(),
            release: release.clone(),
            events: vec![completed_event("draft")],
        },
        completed_text("next"),
    ])
    .await;
    let attached = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    h.set_steer_attachment_hold(ContextSnapshotReadHold {
        started: attached.clone(),
        release: resume.clone(),
    });
    let mut ev = h.subscribe().unwrap();
    let first = send_prompt(&h, "A", "first", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started.notified())
        .await
        .unwrap();
    let key = wait_running_key(&mut ev, "A").await;
    let text = "steer-check @README";
    let steer = send_prompt(
        &h,
        "S",
        text,
        FollowUpRoute::SteerCurrent {
            expected_target: key,
        },
    );
    wait_queue_snapshot(&mut ev, |_, q| q.len() == 1 && q[0].inject).await;
    release.notify_one();
    timeout(Duration::from_secs(2), attached.notified())
        .await
        .unwrap();
    let rewrite = if during_rewrite {
        let gate = chat::arm_writer_pause_for_test(&h.session_path(), chat::WriterPause::Rewrite);
        resume.notify_one();
        timeout(Duration::from_secs(3), gate.wait_entered())
            .await
            .unwrap();
        Some(gate)
    } else {
        None
    };
    let (respond_to, ack) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: true,
        respond_to,
    });
    wait_queue_full(&mut ev, |_, key, q| {
        key.is_none() && q.len() == 1 && q[0].leased
    })
    .await;
    assert!(!std::fs::read_to_string(h.session_path())
        .unwrap()
        .contains("steer-check"));
    if let Some(gate) = rewrite {
        gate.release();
    } else {
        resume.notify_one();
    }
    let rows = timeout(Duration::from_secs(5), ack).await.unwrap().unwrap();
    assert_eq!(
        rows,
        vec![RestoredQueueItem {
            prompt_id: "S".into(),
            text: text.into(),
            image_spans: vec![]
        }]
    );
    assert_eq!(steer.await.unwrap(), TurnOutcome::Cancelled);
    assert_eq!(first.await.unwrap(), TurnOutcome::Cancelled);
    assert!(!has_interjection_reminder(&chat.items().await.unwrap()));
    assert!(!std::fs::read_to_string(h.session_path())
        .unwrap()
        .contains("steer-check"));
    assert!(matches!(
        prompt_and_wait(&h, "N", "next").await,
        TurnOutcome::Completed { .. }
    ));
    let requests = probe.captured_requests();
    assert_eq!(requests.len(), 2);
    assert!(!requests[1]
        .items
        .iter()
        .any(|i| matches!(i,ConversationItem::User(u) if u.content.contains("steer-check"))));
    h.send(SessionCommand::Shutdown);
}

fn deploy_question() -> ToolCall {
    tool_call(
        "ask1",
        "ask_user",
        r#"{"questions":[{"header":"Deploy","question":"Continue deploy?","options":[{"label":"Yes","description":"Proceed with deploy"},{"label":"No","description":"Abort deploy"}]}]}"#,
    )
}

#[tokio::test]
async fn waiting_question_does_not_depend_on_a_writable_mirror() {
    let (h, _, chat) = spawn_session_with_chat(vec![
        completed_with_calls("", vec![deploy_question()]),
        completed_text("answered"),
    ])
    .await;
    let path = h.session_path();
    let obsolete = path.with_file_name("waiting-user.json");
    std::fs::create_dir(&obsolete).unwrap();
    let outcome = prompt_and_wait(&h, "ask", "question").await;
    assert!(
        matches!(outcome, TurnOutcome::WaitingUser { .. }),
        "{outcome:?}"
    );
    let consumed = || {
        jsonl_conversation_items(&path)
            .into_iter()
            .find_map(|item| match item {
                ConversationItem::ToolResult(r) => r.control.map(|q| q.consumed),
                _ => None,
            })
    };
    assert_eq!(consumed(), Some(false));
    assert!(matches!(
        prompt_and_wait(&h, "reply", "no").await,
        TurnOutcome::Completed { .. }
    ));
    assert_eq!(consumed(), Some(true));
    assert!(obsolete.is_dir());
    assert!(!path.with_file_name("waiting-user.json.tmp").exists());
    h.send(SessionCommand::Shutdown);
    drop(chat);
}

struct PendingInteraction {
    started: Notify,
    release: Notify,
    decision: PermissionDecision,
}

impl PendingInteraction {
    fn new(decision: PermissionDecision) -> Self {
        Self {
            started: Notify::new(),
            release: Notify::new(),
            decision,
        }
    }
}

#[async_trait]
impl PermissionHandle for PendingInteraction {
    async fn request(&self, _: &str, _: &str, _: Option<PermissionGrant>) -> PermissionDecision {
        self.started.notify_one();
        self.release.notified().await;
        self.decision
    }
    fn set_bypass(&self, _: bool) {}
    fn bypass(&self) -> bool {
        false
    }
    fn set_accept_edits(&self, _: bool) {}
    fn accept_edits(&self) -> bool {
        false
    }
    fn grant(&self, _: PermissionGrant) {}
    fn is_granted(&self, _: &PermissionGrant) -> bool {
        false
    }
}

#[async_trait]
impl tools::interaction::InteractionHandle for PendingInteraction {
    async fn ask(
        &self,
        _: tools::interaction::UserQuestion,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<tools::interaction::UserAnswer, tools::interaction::InteractionError> {
        self.started.notify_one();
        cancel.cancelled().await;
        Err(tools::interaction::InteractionError::Cancelled)
    }
}

#[tokio::test]
async fn restart_during_approval_or_question_uses_the_pending_call_only() {
    for (call, expected) in [
        (
            tool_call(
                "write",
                "write_file",
                r#"{"file_path":"tmp/x","content":"secret"}"#,
            ),
            protocol::INTERRUPTED_APPROVAL_RESULT,
        ),
        (deploy_question(), protocol::INTERRUPTED_QUESTION_RESULT),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        let (sampler, _) = scripted_handle(vec![completed_with_calls("", vec![call.clone()])]);
        let pending = Arc::new(PendingInteraction::new(PermissionDecision::Deny));
        let h = AgentHost::new_session_with_handles(
            dir.path().into(),
            sampler,
            chat,
            pending.clone(),
            test_wiring().with_interaction(pending.clone()),
        );
        let _events = h.subscribe().unwrap();
        let _outcome = send_prompt(&h, "p", "go", FollowUpRoute::Queue);
        timeout(Duration::from_secs(3), pending.started.notified())
            .await
            .unwrap();
        assert!(!dir.path().join("tmp/x").exists());

        // Snapshot the durable files while the actual prompt is still blocked.
        let copy = tempfile::tempdir().unwrap();
        let dest = copy.path().join("session.jsonl");
        std::fs::copy(&path, &dest).unwrap();
        std::fs::copy(
            chat::usage::meta_path_for(&path),
            chat::usage::meta_path_for(&dest),
        )
        .unwrap();
        h.send(SessionCommand::Shutdown);
        let restored = ChatStateHandle::load(dest, "sys".into()).await.unwrap();
        let items = restored.items().await.unwrap();
        let Some(ConversationItem::ToolResult(result)) = items.last() else {
            panic!("missing repair")
        };
        assert_eq!(result.tool_call_id, call.id);
        assert_eq!(result.content, expected);
        assert!(protocol::is_interrupted_tool_result(&result.content));
        assert!(result.control.is_none());
    }
}

#[tokio::test]
async fn exceed_context_size_error_compacts_and_resamples_without_a_matching_message() {
    let (h, probe, chat) = spawn_session_with_chat(vec![
        ScriptedResponse::Events(vec![SamplingEvent::Error {
            request_id: String::new(),
            error: SamplingError::Api {
                status: 400,
                message: "too many tokens".into(),
                error_code: Some("exceed_context_size_error".into()),
                should_retry: None,
            },
        }]),
        completed_compact_summary("summary"),
        completed_text("recovered"),
    ])
    .await;
    seed_user_turns(&chat, 5).await;
    assert_eq!(
        prompt_and_wait(&h, "p", "go").await,
        TurnOutcome::Completed {
            final_text: "recovered".into()
        }
    );
    assert_eq!(summarizer_submit_count(&probe), 1);
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn restart_during_streamed_read_approval_binds_the_committed_sample() {
    check_streamed_approval(ApiBackend::ChatCompletions, "read-wait", true).await;
}

#[tokio::test]
async fn restart_during_streamed_approval_with_late_responses_item_id() {
    check_streamed_approval(ApiBackend::Responses, "read-wait|fc_123", true).await;
}

#[tokio::test]
async fn chat_completions_does_not_treat_pipe_suffix_as_responses_item_id() {
    check_streamed_approval(ApiBackend::ChatCompletions, "read-wait|fc_123", false).await;
}

async fn check_streamed_approval(backend: ApiBackend, final_id: &str, bound: bool) {
    use tools::{PermissionPolicy, PermissionRule, RuleAction, RuleTool, SessionPolicy};
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let path = cwd.join("session.jsonl");
    std::fs::write(cwd.join("ask_read.txt"), "file").unwrap();
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    let pending = Arc::new(PendingInteraction::new(PermissionDecision::Deny));
    let call = tool_call("read-wait", "read_file", r#"{"file_path":"ask_read.txt"}"#);
    let release = Arc::new(Notify::new());
    let (sampler, _) = scripted_handle(vec![ScriptedResponse::PreludeGate(sampler::PreludeGate {
        started: Arc::new(Notify::new()),
        release: release.clone(),
        prelude: vec![SamplingEvent::ToolCallReady {
            request_id: String::new(),
            tool_index: 0,
            call: call.clone(),
        }],
        events: vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant(
                "",
                vec![ToolCall {
                    id: final_id.into(),
                    ..call
                }],
            ),
        }],
    })]);
    let policy = SessionPolicy {
        policy: PermissionPolicy::compile(&[PermissionRule {
            action: RuleAction::Ask,
            tool: RuleTool::Read,
            pattern: Some("ask_read.txt".into()),
        }])
        .unwrap(),
        writable_roots: vec![],
        enforce_workspace_boundary: true,
        bash_enforcement: tools::BashEnforcement::Unrestricted,
        sandbox_available: false,
    };
    let h = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat.clone(),
        pending.clone(),
        SessionWiring::new(ProviderScope::new(backend, "test", "gpt-5")).with_policy(policy),
    );
    let _ev = h.subscribe().unwrap();
    let mut rx = send_prompt(&h, "p", "go", FollowUpRoute::Queue);
    timeout(Duration::from_secs(3), pending.started.notified())
        .await
        .expect("read approval must precede sample commit");
    assert!(!std::fs::read_to_string(&path)
        .unwrap()
        .contains("read-wait"));
    release.notify_one();
    timeout(Duration::from_secs(3), async {
        while !chat
            .items()
            .await
            .unwrap()
            .iter()
            .any(|i| matches!(i,ConversationItem::Assistant(a) if !a.tool_calls.is_empty()))
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(matches!(
        rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    let copy = tempfile::tempdir().unwrap();
    let dest = copy.path().join("session.jsonl");
    std::fs::copy(&path, &dest).unwrap();
    std::fs::copy(
        chat::usage::meta_path_for(&path),
        chat::usage::meta_path_for(&dest),
    )
    .unwrap();
    let restored = ChatStateHandle::load(dest, "sys".into()).await.unwrap();
    let expected = if bound {
        protocol::INTERRUPTED_APPROVAL_RESULT
    } else {
        protocol::INTERRUPTED_TOOL_RESULT
    };
    let items = restored.items().await.unwrap();
    let repaired = items.iter().find_map(|item| match item {
        ConversationItem::ToolResult(r) if r.tool_call_id == final_id => Some(r.content.as_str()),
        _ => None,
    });
    assert_eq!(repaired, Some(expected));
    let outcome = if bound {
        pending.release.notify_one();
        TurnOutcome::PermissionDenied
    } else {
        // The early prompt belongs to a discarded call. Cancel the live turn
        // without answering it on behalf of the distinct final call.
        h.send(SessionCommand::Cancel {
            drop_queue: true,
            quiet_drop: false,
            respond_to: oneshot::channel().0,
        });
        TurnOutcome::Cancelled
    };
    assert_eq!(
        timeout(Duration::from_secs(3), rx).await.unwrap().unwrap(),
        outcome
    );
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn approval_cleanup_error_preserves_refusal_and_reports_blocked_dispatch() {
    for decision in [
        PermissionDecision::Deny,
        PermissionDecision::Allow,
        PermissionDecision::AllowSession,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        let call = tool_call(
            "write",
            "write_file",
            r#"{"file_path":"tmp/x","content":"secret"}"#,
        );
        let (sampler, probe) = scripted_handle(vec![completed_with_calls("", vec![call])]);
        let pending = Arc::new(PendingInteraction::new(decision));
        let h = AgentHost::new_session_with_handles(
            dir.path().into(),
            sampler,
            chat.clone(),
            pending.clone(),
            test_wiring(),
        );
        let _ev = h.subscribe().unwrap();
        let rx = send_prompt(&h, "p", "write", FollowUpRoute::Queue);
        timeout(Duration::from_secs(3), pending.started.notified())
            .await
            .unwrap();
        let mut tmp = chat::usage::meta_path_for(&path).into_os_string();
        tmp.push(".tmp");
        std::fs::create_dir(tmp).unwrap();
        pending.release.notify_one();
        let out = timeout(Duration::from_secs(3), rx).await.unwrap().unwrap();
        if decision == PermissionDecision::Deny {
            assert_eq!(out, TurnOutcome::PermissionDenied);
        } else {
            assert!(
                matches!(&out,TurnOutcome::Error{message} if message.contains("persist the approval decision")),
                "{out:?}"
            );
            assert!(chat.items().await.unwrap().iter().any(|i|matches!(i,ConversationItem::ToolResult(r) if r.outcome==Some(InvocationOutcome::Failed))));
        }
        assert!(!dir.path().join("tmp/x").exists());
        assert_eq!(probe.captured_requests().len(), 1);
        h.send(SessionCommand::Shutdown);
    }
}
