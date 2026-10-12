use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::*;
use crate::input::{parse_input, ParsedInput, SlashCommand};
use crate::permission_ui::PermissionAsk;
use crate::session_ui::{
    apply_replaced_session_to_view, confirm_delete, current_agent_should_drop_permissions,
    drop_agent_permission_asks, install_prepared_session, queue_permission_ask,
    settle_idle_permissions,
};
use crate::tui::overlays::subagents::render_lines;
use crate::ui::{OverlayCommand, OverlayOpen, PromptQueueView};
use protocol::{ConversationItem, SubagentNoticeItem, SubagentNoticeStatus};
use shell::session::ShutdownTestHold;
use shell::{
    AgentHost, ChildConfigResolver, ChildSessionConfig, ConfigRef, ConfigSourceRef,
    PersistedAgentDefinition, PersistedChildConfig, PersistedRouteSettings, PersistedSessionPolicy,
    ReloadConfigError, RouteSnapshot, SessionEvent, SessionHandle, TurnOutcome,
};
use tokio::sync::{oneshot, Notify};
use tools::{PermissionDecision, PermissionPreview, SubagentSnapshot, SubagentStatus};

fn snapshot(id: &str, status: SubagentStatus) -> SubagentSnapshot {
    SubagentSnapshot {
        agent_id: id.to_string(),
        submission_id: Some("sub-1".into()),
        status,
        resident: true,
        reloadable: true,
        message: None,
        result_truncated: false,
        session_path: None,
        reload_failure: None,
        task_line: None,
        activity_name: None,
        activity_summary: None,
        segment_started_at: None,
        follow_up: None,
    }
}

fn notice(id: &str, status: SubagentNoticeStatus, message: &str) -> ConversationItem {
    ConversationItem::SubagentNotice(SubagentNoticeItem {
        notice_seq: 1,
        agent_id: id.to_string(),
        status,
        submission_id: "sub-a".into(),
        message: message.to_string(),
        result_truncated: false,
    })
}

fn child_ask(name: &str, agent_id: &str) -> (PermissionAsk, oneshot::Receiver<PermissionDecision>) {
    let (reply, rx) = oneshot::channel();
    let ask = PermissionAsk {
        name: name.to_string(),
        summary: format!("allow {name}"),
        preview: Some(PermissionPreview {
            call_id: format!("call-{name}"),
            summary: format!("allow {name}"),
            display: None,
            source_agent_id: Some(agent_id.to_string()),
        }),
        grant: None,
        reply,
    };
    (ask, rx)
}

fn tool_status(v: &TuiView, call_id: &str) -> Option<ToolStatus> {
    v.transcript.entries().iter().find_map(|entry| match entry {
        TranscriptEntry::Tool {
            call_id: Some(id),
            status,
            ..
        } if id == call_id => Some(*status),
        _ => None,
    })
}

fn notice_message(v: &TuiView) -> Option<String> {
    v.transcript.entries().iter().find_map(|entry| match entry {
        TranscriptEntry::SubagentNotice { message, .. } => Some(message.clone()),
        _ => None,
    })
}

fn assistant_text(v: &TuiView) -> String {
    v.transcript
        .entries()
        .iter()
        .filter_map(|entry| match entry {
            TranscriptEntry::Assistant { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn system_text(v: &TuiView) -> String {
    v.transcript
        .entries()
        .iter()
        .filter_map(|entry| match entry {
            TranscriptEntry::System { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn turn_idle(v: &TuiView) -> bool {
    v.turn_status
        .line(Instant::now(), 40, v.used_tokens)
        .is_none()
}

#[test]
fn subagent_view_isolated_from_parent() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.begin_turn();
    v.used_tokens = Some(11);
    v.echo_user("parent ask");
    v.apply_event(&SessionEvent::TextDelta {
        text: "PARENT-VISIBLE".into(),
    });
    let mut child = snapshot("aa11", SubagentStatus::Completed);
    child.message = Some("CHILD-STREAM".into());
    v.apply_event(&SessionEvent::SubagentUpdated { snapshot: child });
    v.sync_subagent_notices(&[notice(
        "aa11",
        SubagentNoticeStatus::Completed,
        "CHILD-RESULT",
    )]);

    assert_eq!(v.used_tokens, Some(11));
    assert!(
        v.turn_status
            .line(Instant::now(), 40, v.used_tokens)
            .is_some(),
        "child completion ended the parent turn"
    );
    let parent = assistant_text(&v);
    assert!(parent.contains("PARENT-VISIBLE"), "{parent}");
    assert!(!parent.contains("CHILD-RESULT"), "{parent}");
    assert!(!parent.contains("CHILD-STREAM"), "{parent}");
    assert_eq!(notice_message(&v).as_deref(), Some("CHILD-RESULT"));
    v.draw().expect("draw");
    let painted = buffer_text(&v);
    assert!(painted.contains("CHILD-RESULT"), "{painted}");
    assert!(painted.contains("Subagent"), "{painted}");
    assert!(
        painted.contains("aa11"),
        "notice card dropped the id\n{painted}"
    );
}

#[test]
fn subagent_view_idle_completion_stays_idle() {
    let mut v = TuiView::headless_for_test(80, 24);
    assert!(turn_idle(&v));
    assert_eq!(v.used_tokens, None);
    v.sync_subagent_notices(&[notice(
        "aa11",
        SubagentNoticeStatus::Completed,
        "IDLE-CHILD-RESULT",
    )]);
    assert!(turn_idle(&v), "idle completion started a parent turn");
    assert_eq!(v.used_tokens, None);
    assert!(assistant_text(&v).is_empty());
    assert_eq!(notice_message(&v).as_deref(), Some("IDLE-CHILD-RESULT"));
    v.draw().expect("draw");
    let painted = buffer_text(&v);
    assert!(painted.contains("IDLE-CHILD-RESULT"), "{painted}");
    assert!(painted.contains("Subagent"), "{painted}");
}

#[test]
fn subagent_view_replace_items_paints_notice_card() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.replace_items(&[
        ConversationItem::user("parent ask"),
        ConversationItem::assistant("PARENT-ONLY", Vec::new()),
        notice("aa11", SubagentNoticeStatus::Failed, "SEGMENT-BODY"),
    ]);
    assert_eq!(notice_message(&v).as_deref(), Some("SEGMENT-BODY"));
    assert!(!assistant_text(&v).contains("SEGMENT-BODY"));
    v.draw().expect("draw");
    assert!(buffer_has(&v, "SEGMENT-BODY"));
    assert!(buffer_has(&v, "Subagent"));
}

#[test]
fn subagent_view_session_switch_clears_list() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_subagents(&[snapshot("cached-not-from-manager", SubagentStatus::Running)]);
    apply_replaced_session_to_view(&mut v, &PromptQueueView::default(), &[]);
    assert!(
        v.subagent_rows().is_empty(),
        "session switch kept {:?}",
        v.subagent_rows()
            .iter()
            .map(|row| row.agent_id.clone())
            .collect::<Vec<_>>()
    );
}

#[test]
fn subagent_view_segment_notice_keeps_running_list() {
    let mut running = snapshot("aa11", SubagentStatus::Running);
    running.message = Some("segment A summary".into());
    running.submission_id = Some("sub-b".into());
    let lines = render_lines(std::slice::from_ref(&running), 80);
    let blob = lines.join("\n");
    assert!(blob.contains("aa11"), "{blob}");
    assert!(blob.contains("Running"), "{blob}");
    assert!(blob.contains("sub-b"), "{blob}");
    assert!(blob.contains("segment A summary"), "{blob}");
    assert!(
        !blob.contains("Completed"),
        "list followed the segment notice\n{blob}"
    );
    assert!(blob.contains("resident"), "{blob}");
    assert!(blob.contains("reloadable"), "{blob}");

    let mut v = TuiView::headless_for_test(80, 24);
    v.set_subagents(&[running]);
    v.sync_subagent_notices(&[notice(
        "aa11",
        SubagentNoticeStatus::Completed,
        "segment A summary",
    )]);
    assert_eq!(v.subagent_rows()[0].status, SubagentStatus::Running);
    match v.transcript.entries().iter().find_map(|entry| match entry {
        TranscriptEntry::SubagentNotice { status, .. } => Some(status.clone()),
        _ => None,
    }) {
        Some(status) => assert_eq!(status, "completed"),
        None => panic!("segment notice was not a card"),
    }
    v.overlay(OverlayCommand::Open(OverlayOpen::Agents));
    v.draw().expect("draw");
    assert!(buffer_has(&v, "Running"), "{}", buffer_text(&v));
    assert!(buffer_has(&v, "aa11"), "{}", buffer_text(&v));
}

#[test]
fn subagent_view_reload_failure_keeps_summary_and_hides_secret() {
    let mut changed = snapshot("aa11", SubagentStatus::Completed);
    changed.resident = false;
    changed.reloadable = false;
    changed.message = Some("previous summary".into());
    changed.reload_failure = Some("config_changed".into());
    changed.session_path = Some("/tmp/agent-aa11.jsonl".into());
    let mut secret = snapshot("bb22", SubagentStatus::Completed);
    secret.resident = false;
    secret.reloadable = false;
    secret.message = Some("kept secret summary".into());
    secret.reload_failure = Some("api_key=sk-live-SECRET".into());
    secret.session_path = Some("/tmp/agent-bb22.jsonl".into());

    let lines = render_lines(&[changed.clone(), secret.clone()], 100);
    let blob = lines.join("\n");
    assert!(blob.contains("config changed"), "{blob}");
    assert!(blob.contains("previous summary"), "{blob}");
    assert!(blob.contains("kept secret summary"), "{blob}");
    assert!(blob.contains("config reload failed"), "{blob}");
    assert!(!blob.contains("sk-live"), "{blob}");
    assert!(!blob.contains("api_key"), "{blob}");
    assert!(!blob.contains("config_changed"), "{blob}");
    assert!(blob.contains("/tmp/agent-aa11.jsonl"), "{blob}");

    let mut v = TuiView::headless_for_test(100, 24);
    v.set_subagents(&[changed, secret]);
    v.sync_subagent_notices(&[notice(
        "aa11",
        SubagentNoticeStatus::Completed,
        "previous summary",
    )]);
    v.draw().expect("draw");
    let painted = buffer_text(&v);
    assert!(painted.contains("previous summary"), "{painted}");
    assert!(painted.contains("config changed"), "{painted}");
    assert!(!painted.contains("sk-live"), "{painted}");
    assert!(!painted.contains("api_key"), "{painted}");
}

#[test]
fn subagent_view_narrow_width_truncates_long_id_and_summary() {
    let mut row = snapshot(&"abcd".repeat(16), SubagentStatus::Running);
    let summary = "S".repeat(500);
    row.message = Some(summary.clone());
    row.submission_id = Some("sub-1".into());
    let lines = render_lines(std::slice::from_ref(&row), 18);
    let blob = lines.join("\n");
    assert!(lines.iter().any(|line| line.contains("Running")), "{blob}");
    assert!(lines.iter().any(|line| line.contains('…')), "{blob}");
    assert!(blob.contains("abcd"), "{blob}");
    assert!(!blob.contains(&row.agent_id), "{blob}");
    assert!(!blob.contains(&summary[..40]), "{blob}");
    assert!(blob.contains("resident"), "{blob}");
    assert!(blob.contains("reloadable"), "{blob}");
    assert!(
        lines.iter().all(|line| line.chars().count() <= 18),
        "{blob}"
    );

    let mut v = TuiView::headless_for_test(24, 30);
    v.set_subagents(&[row]);
    v.overlay(OverlayCommand::Open(OverlayOpen::Agents));
    v.draw().expect("draw");
    assert!(buffer_has(&v, "Running"), "{}", buffer_text(&v));
    assert!(buffer_has(&v, "…"), "{}", buffer_text(&v));
    assert!(!buffer_has(&v, &"S".repeat(40)));
}

#[test]
fn stale_cancelled_row_does_not_drop_a_live_permission() {
    let mut stale = snapshot("aa11", SubagentStatus::Cancelled);
    stale.resident = false;
    let mut live = snapshot("aa11", SubagentStatus::Running);
    live.resident = true;
    assert!(current_agent_should_drop_permissions(
        &[stale.clone()],
        "aa11"
    ));
    assert!(!current_agent_should_drop_permissions(&[live], "aa11"));
    assert!(!current_agent_should_drop_permissions(&[], "aa11"));
}

#[test]
fn subagent_view_permission_queue_keeps_both_and_survives_parent_turn() {
    let mut rt = crate::session_ui_tests::test_runtime();
    let mut v = TuiView::headless_for_test(80, 24);
    assert!(turn_idle(&v));
    let (first, mut first_rx) = child_ask("bash", "aa11");
    let (second, mut second_rx) = child_ask("read_file", "bb22");
    queue_permission_ask(&mut rt, &mut v, first);
    queue_permission_ask(&mut rt, &mut v, second);
    assert_eq!(rt.active_ask.as_ref().expect("active").name, "bash");
    assert_eq!(rt.queued_asks.len(), 1);
    assert_eq!(v.permission.as_ref().expect("card").tool_name, "bash");
    assert_eq!(
        v.permission
            .as_ref()
            .and_then(|card| card.source_agent_id.clone())
            .as_deref(),
        Some("aa11")
    );

    v.apply_event(&SessionEvent::TurnEnded {
        prompt_id: "parent".into(),
        outcome: TurnOutcome::Completed {
            final_text: "parent done".into(),
        },
    });
    assert!(
        v.permission.is_some(),
        "parent turn end cleared the child permission card"
    );
    assert!(turn_idle(&v));

    assert!(drop_agent_permission_asks(&mut rt, &mut v, "aa11"));
    assert_eq!(
        first_rx.try_recv().expect("first decision"),
        PermissionDecision::Cancelled
    );
    assert!(second_rx.try_recv().is_err(), "queued ask was denied");
    assert_eq!(
        v.permission.as_ref().expect("promoted card").tool_name,
        "read_file"
    );
    assert_eq!(
        v.permission
            .as_ref()
            .and_then(|card| card.source_agent_id.clone())
            .as_deref(),
        Some("bb22")
    );
    assert_ne!(tool_status(&v, "call-bash"), Some(ToolStatus::Failed));
    assert!(turn_idle(&v), "promoting the queue started a parent turn");
}

#[test]
fn subagent_view_drop_only_child_ask_clears_card() {
    let mut rt = crate::session_ui_tests::test_runtime();
    let mut v = TuiView::headless_for_test(80, 24);
    let (only, mut only_rx) = child_ask("bash", "aa11");
    queue_permission_ask(&mut rt, &mut v, only);
    assert_eq!(v.permission.as_ref().expect("card").tool_name, "bash");
    assert!(drop_agent_permission_asks(&mut rt, &mut v, "aa11"));
    assert_eq!(
        only_rx.try_recv().expect("only decision"),
        PermissionDecision::Cancelled
    );
    assert!(
        v.permission.is_none(),
        "dropping the only child ask left the card"
    );
    assert!(rt.active_ask.is_none());
    assert!(rt.queued_asks.is_empty());
    assert_ne!(tool_status(&v, "call-bash"), Some(ToolStatus::Failed));
}

#[test]
fn subagent_view_unload_drops_child_asks_without_deny() {
    let mut rt = crate::session_ui_tests::test_runtime();
    let mut v = TuiView::headless_for_test(80, 24);
    let (active, mut active_rx) = child_ask("bash", "aa11");
    let (queued, mut queued_rx) = child_ask("read_file", "aa11");
    let (other, mut other_rx) = child_ask("grep", "bb22");
    queue_permission_ask(&mut rt, &mut v, active);
    queue_permission_ask(&mut rt, &mut v, queued);
    queue_permission_ask(&mut rt, &mut v, other);
    assert!(drop_agent_permission_asks(&mut rt, &mut v, "aa11"));
    assert_eq!(
        active_rx.try_recv().expect("active cancel"),
        PermissionDecision::Cancelled
    );
    assert_eq!(
        queued_rx.try_recv().expect("queued cancel"),
        PermissionDecision::Cancelled
    );
    assert!(other_rx.try_recv().is_err(), "kept ask was denied");
    assert_eq!(rt.active_ask.as_ref().expect("kept").name, "grep");
    assert_eq!(v.permission.as_ref().expect("promoted").tool_name, "grep");
    assert_ne!(tool_status(&v, "call-bash"), Some(ToolStatus::Failed));
    assert_ne!(tool_status(&v, "call-read_file"), Some(ToolStatus::Failed));

    let (closed, closed_rx) = child_ask("bash", "aa11");
    let (kept, mut kept_rx) = child_ask("grep", "bb22");
    drop(closed_rx);
    let mut rt = crate::session_ui_tests::test_runtime();
    let mut v = TuiView::headless_for_test(80, 24);
    queue_permission_ask(&mut rt, &mut v, closed);
    queue_permission_ask(&mut rt, &mut v, kept);
    settle_idle_permissions(&mut rt, &mut v);
    assert_eq!(v.permission.as_ref().expect("promoted").tool_name, "grep");
    assert!(kept_rx.try_recv().is_err());
    assert_ne!(tool_status(&v, "call-bash"), Some(ToolStatus::Failed));
}

#[test]
fn subagent_view_parent_permission_still_clears_on_turn_end() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_permission_preview(
        "bash",
        &PermissionPreview {
            call_id: "parent-call".into(),
            summary: "parent bash".into(),
            display: None,
            source_agent_id: None,
        },
    );
    v.apply_event(&SessionEvent::TurnEnded {
        prompt_id: "parent".into(),
        outcome: TurnOutcome::Completed {
            final_text: "done".into(),
        },
    });
    assert!(v.permission.is_none());
}

#[test]
fn subagent_view_existing_notice_picks_up_reload_reason() {
    let mut v = TuiView::headless_for_test(100, 24);
    v.sync_subagent_notices(&[notice(
        "aa11",
        SubagentNoticeStatus::Completed,
        "previous summary",
    )]);
    v.draw().expect("draw");
    let painted = buffer_text(&v);
    assert!(painted.contains("previous summary"), "{painted}");
    assert!(!painted.contains("config changed"), "{painted}");

    let mut changed = snapshot("aa11", SubagentStatus::Completed);
    changed.resident = false;
    changed.reloadable = false;
    changed.message = Some("SNAPSHOT-SUMMARY-SHOULD-NOT-REPLACE".into());
    changed.reload_failure = Some("config_changed".into());
    v.set_subagents(std::slice::from_ref(&changed));
    v.sync_subagent_notices(&[notice(
        "aa11",
        SubagentNoticeStatus::Completed,
        "previous summary",
    )]);
    v.draw().expect("draw");
    let painted = buffer_text(&v);
    assert!(painted.contains("previous summary"), "{painted}");
    assert!(painted.contains("config changed"), "{painted}");
    assert!(!painted.contains("SNAPSHOT-SUMMARY"), "{painted}");
    assert!(!painted.contains("config_changed"), "{painted}");

    v.set_subagents(&[]);
    v.replace_items(&[notice(
        "aa11",
        SubagentNoticeStatus::Completed,
        "previous summary",
    )]);
    v.draw().expect("draw");
    assert!(
        !buffer_text(&v).contains("config changed"),
        "replace rebuilt the reason before the snapshot arrived\n{}",
        buffer_text(&v)
    );
    changed.reload_failure = Some("source_missing".into());
    v.set_subagents(std::slice::from_ref(&changed));
    v.draw().expect("draw");
    let painted = buffer_text(&v);
    assert!(painted.contains("previous summary"), "{painted}");
    assert!(painted.contains("config source missing"), "{painted}");
    assert!(!painted.contains("source_missing"), "{painted}");

    changed.reload_failure = Some("api_key=sk-live-SECRET".into());
    v.set_subagents(std::slice::from_ref(&changed));
    v.draw().expect("draw");
    let painted = buffer_text(&v);
    assert!(painted.contains("config reload failed"), "{painted}");
    assert!(painted.contains("previous summary"), "{painted}");
    assert!(!painted.contains("sk-live"), "{painted}");
    assert!(!painted.contains("api_key"), "{painted}");
}

#[test]
fn subagent_view_agents_list_scrolls_to_later_id() {
    let rows = vec![
        snapshot("aa11", SubagentStatus::Running),
        snapshot("bb22", SubagentStatus::Running),
        snapshot("cc33", SubagentStatus::Running),
    ];
    let mut v = TuiView::headless_for_test(80, 24);
    let width = v.content_cols().saturating_sub(2).max(1);
    let lines = render_lines(&rows, width);
    let target = lines
        .iter()
        .position(|line| line == "cc33")
        .expect("later id line");
    assert!(
        target >= crate::tui::card::MAX_BODY_ROWS,
        "fixture fits on one screen: {target} of {}",
        lines.len()
    );

    v.set_subagents(&rows);
    v.overlay(OverlayCommand::Open(OverlayOpen::Agents));
    v.draw().expect("draw");
    assert!(buffer_has(&v, "aa11"), "{}", buffer_text(&v));
    assert!(
        !buffer_has(&v, "cc33"),
        "later id was visible before scrolling\n{}",
        buffer_text(&v)
    );

    for _ in 0..target {
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    }
    assert_eq!(v.overlays.agents.as_ref().expect("agents").selected, target);
    v.draw().expect("draw");
    assert!(buffer_has(&v, "cc33"), "{}", buffer_text(&v));
    let y = find_row(&v, "cc33").expect("later id row");
    let selected_bg = rgb(crate::tui::SLASH_SEL);
    let buf = v.test_backend().buffer();
    assert!(
        (0..buf.area().width).any(|x| buf[(x, y)].bg == selected_bg),
        "later id is not the selected row\n{}",
        buffer_text(&v)
    );

    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(v.overlays.agents.is_none());
}

#[test]
fn subagent_view_agents_command_is_read_only() {
    assert!(matches!(
        parse_input("/agents"),
        ParsedInput::Slash(SlashCommand::Agents)
    ));
    match parse_input("/agents close") {
        ParsedInput::Slash(SlashCommand::InvalidUsage { command, usage }) => {
            assert_eq!(command, "/agents");
            assert_eq!(usage, "/agents");
        }
        other => panic!("close became a command: {other:?}"),
    }
    let entry = crate::tui::slash_commands()
        .iter()
        .find(|entry| entry.command == "/agents")
        .expect("/agents");
    assert_eq!(entry.help, "List subagents");
    assert!(!entry.help.to_lowercase().contains("close"));
}

fn route() -> RouteSnapshot {
    RouteSnapshot {
        route_name: "startup".into(),
        model_id: "startup-model".into(),
        endpoint: sampler::EndpointUpdate {
            base_url: "https://example.invalid/v1".into(),
            api_key: None,
            api_backend: protocol::ApiBackend::ChatCompletions,
            auth_scheme: protocol::AuthScheme::None,
            headers: Vec::new(),
            query_params: Vec::new(),
            model: "startup-model".into(),
            context_window: 32_000,
            max_completion_tokens: 1_024,
            context_window_overridden: true,
            max_completion_tokens_overridden: true,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            include_stream_options: true,
            accepts_images: true,
        },
        reasoning: false,
        startup_thinking: None,
        thinking_map: BTreeMap::new(),
    }
}

struct DenyResolver;

#[async_trait::async_trait]
impl ChildConfigResolver for DenyResolver {
    async fn resolve(
        &self,
        _saved: &PersistedChildConfig,
    ) -> Result<ChildSessionConfig, ReloadConfigError> {
        Err(ReloadConfigError::ConfigChanged)
    }
}

fn seed_config(cwd: &Path) -> PersistedChildConfig {
    let definition = agent::AgentDefinition::builtin();
    let route = route();
    PersistedChildConfig {
        version: 1,
        cwd: cwd.to_path_buf(),
        definition: PersistedAgentDefinition::from_definition(&definition),
        policy: PersistedSessionPolicy::from_policy(&tools::SessionPolicy::default()),
        skills: skills::SkillsConfig::default(),
        discovery_roots: skills::DiscoveryRoots {
            cwd: cwd.to_path_buf(),
            ..skills::DiscoveryRoots::default()
        },
        auto_compact_threshold_percent: 85,
        max_turns: 100,
        route: PersistedRouteSettings::from_route(&route, None),
        provider: ConfigRef {
            source: ConfigSourceRef::File {
                path: cwd.join("origin.txt"),
            },
            selector: "provider:startup".into(),
            revision: "rev".into(),
        },
        mcp: BTreeMap::new(),
        credential_refs: Vec::new(),
    }
}

fn write_parent(path: &Path, user: Option<&str>) {
    let mut body = format!(
        "{}\n",
        serde_json::to_string(&ConversationItem::system("sys")).unwrap()
    );
    if let Some(user) = user {
        body.push_str(&serde_json::to_string(&ConversationItem::user(user)).unwrap());
        body.push('\n');
    }
    std::fs::write(path, body).unwrap();
}

fn wiring_with(
    parent: sampler::ScriptedResponse,
    child_plan: Vec<sampler::ScriptedResponse>,
    observer: impl Fn(&SessionHandle) + Send + Sync + 'static,
) -> (shell::SessionWiring, sampler::ScriptedProbe) {
    let (sampler, probe) = sampler::scripted_handle(vec![parent]);
    let plans = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from([
        child_plan,
    ])));
    let active = route();
    let wiring = shell::SessionWiring::new(protocol::ProviderScope::new(
        protocol::ApiBackend::ChatCompletions,
        "startup",
        "startup-model",
    ))
    .with_active_route(active)
    .with_file_op_lock(tools::FileOpLock::new())
    .with_child_config_resolver(Arc::new(DenyResolver))
    .with_child_sampler_factory(move |_config| {
        let plan = plans
            .lock()
            .expect("plans")
            .pop_front()
            .unwrap_or_else(|| vec![sampler::ScriptedResponse::HangUntilCancel]);
        sampler::scripted_handle(plan).0
    })
    .with_child_observer(observer)
    .with_sampler_override(sampler);
    (wiring, probe)
}

fn begin_prompt(handle: &SessionHandle) -> oneshot::Receiver<TurnOutcome> {
    let (tx, rx) = oneshot::channel();
    handle.send(shell::SessionCommand::Prompt {
        prompt_id: "prompt-parent".into(),
        text: "parent-turn".into(),
        image_spans: Vec::new(),
        route: shell::FollowUpRoute::Queue,
        respond_to: tx,
    });
    rx
}

async fn wait_submits(submits: &std::sync::atomic::AtomicU32) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while submits.load(std::sync::atomic::Ordering::SeqCst) < 1 {
        if Instant::now() > deadline {
            panic!("parent prompt did not sample");
        }
        tokio::task::yield_now().await;
    }
}

fn gated_parent(release: Arc<Notify>) -> sampler::ScriptedResponse {
    sampler::ScriptedResponse::Gated {
        started: Arc::new(Notify::new()),
        release,
        events: vec![sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response: protocol::ConversationResponse::assistant("parent done", Vec::new()),
        }],
    }
}

async fn open_parent(
    dir: &Path,
    user: Option<&str>,
    wiring: shell::SessionWiring,
) -> SessionHandle {
    let path = dir.join("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1.jsonl");
    write_parent(&path, user);
    let sampler = shell::sampler_config_from_route(&route(), 85).expect("sampler");
    AgentHost::new_session_with_max_turns(
        dir.to_path_buf(),
        agent::AgentDefinition::builtin(),
        sampler,
        Arc::new(tools::AtomicPermission::deny_by_default()),
        Some(path),
        None,
        wiring,
    )
    .await
    .expect("parent")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_view_resume_snapshot_comes_from_manager() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir
        .path()
        .join("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1.jsonl");
    write_parent(&path, Some("resumed parent"));
    let store = shell::SubagentStore::open(&path).expect("store");
    let mut record = shell::SubagentRecord {
        version: 1,
        parent_session_id: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1".into(),
        depth: 1,
        created_at: "2026-10-08T00:00:00Z".into(),
        updated_at: "2026-10-08T00:00:00Z".into(),
        resident: false,
        reloadable: false,
        creation_config: seed_config(dir.path()),
        reload_failure: None,
        snapshot: snapshot("aa11", SubagentStatus::Completed),
    };
    record.snapshot.resident = false;
    record.snapshot.reloadable = false;
    record.snapshot.message = Some("from manager".into());
    record.snapshot.session_path = Some(dir.path().join("child.jsonl").display().to_string());
    std::fs::write(
        store.directory().join("aa11.meta.json"),
        serde_json::to_vec(&record).unwrap(),
    )
    .unwrap();

    let sampler = shell::sampler_config_from_route(&route(), 85).expect("sampler");
    let (parent_sampler, _probe) =
        sampler::scripted_handle(vec![sampler::ScriptedResponse::HangUntilCancel]);
    let wiring = shell::SessionWiring::new(protocol::ProviderScope::new(
        protocol::ApiBackend::ChatCompletions,
        "startup",
        "startup-model",
    ))
    .with_active_route(route())
    .with_file_op_lock(tools::FileOpLock::new())
    .with_child_config_resolver(Arc::new(DenyResolver))
    .with_sampler_override(parent_sampler);
    let seeded = AgentHost::new_session_with_max_turns(
        dir.path().to_path_buf(),
        agent::AgentDefinition::builtin(),
        sampler,
        Arc::new(tools::AtomicPermission::deny_by_default()),
        Some(path),
        None,
        wiring,
    )
    .await
    .expect("resume");
    let prepared = crate::session_ui::PreparedSession::from_handle(seeded)
        .await
        .expect("prepared");

    let (cmd_tx, _cmd_rx) = tokio::sync::mpsc::unbounded_channel();
    let (_event_tx, event_rx) = shell::session_event_channel();
    let mut handle = SessionHandle::from_parts(
        cmd_tx,
        event_rx,
        "old".into(),
        dir.path().to_path_buf(),
        dir.path().join("old.jsonl"),
        Arc::new(tools::AtomicPermission::deny_by_default()),
    );
    let mut events = handle.subscribe().expect("subscribe");
    let (_permission, mut asks_rx) = crate::permission_ui::InteractivePermission::pair();
    let mut queue = PromptQueueView::default();
    let mut active_ask = None;
    let mut cancel_wait = None;
    let mut compact_rx = None;
    let mut rewind_rx = None;
    let mut mcp_rx = None;
    let mut mcp_cache = Vec::new();
    let mut skills_rx = None;
    let mut skill_toggle_rx = None;
    let mut skills_cache = Vec::new();
    let mut delete_rx = None;
    let mut pending_line = None;
    let mut pending_rewind = None;
    let mut after_cancel = crate::session_ui::AfterCancel::None;
    let mut view = TuiView::headless_for_test(80, 24);
    view.set_subagents(&[snapshot("cached-not-from-manager", SubagentStatus::Running)]);
    install_prepared_session(
        &mut handle,
        &mut events,
        &mut asks_rx,
        &mut queue,
        &mut active_ask,
        &mut cancel_wait,
        &mut compact_rx,
        &mut rewind_rx,
        &mut mcp_rx,
        &mut mcp_cache,
        &mut skills_rx,
        &mut skill_toggle_rx,
        &mut skills_cache,
        &mut delete_rx,
        &mut pending_line,
        &mut pending_rewind,
        &mut after_cancel,
        &mut view,
        prepared,
        None,
    )
    .await;

    let manager = handle.subagents().await.expect("snapshots");
    assert!(
        manager.iter().any(|row| row.agent_id == "aa11"),
        "{manager:?}"
    );
    assert_eq!(view.subagent_rows(), manager.as_slice());
    assert!(view
        .subagent_rows()
        .iter()
        .any(|row| row.agent_id == "aa11" && row.message.as_deref() == Some("from manager")));
    assert!(view
        .subagent_rows()
        .iter()
        .all(|row| row.agent_id != "cached-not-from-manager"));
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_view_delete_keeps_artifacts_when_shutdown_fails() {
    let dir = tempfile::tempdir().expect("dir");
    let release = Arc::new(Notify::new());
    release.notify_one();
    let started = Arc::new(Notify::new());
    let fail = Some("cleanup failed".to_string());
    let parent_release = Arc::new(Notify::new());
    let (wiring, probe) = wiring_with(
        gated_parent(Arc::clone(&parent_release)),
        vec![sampler::ScriptedResponse::HangUntilCancel],
        {
            let started = Arc::clone(&started);
            let release = Arc::clone(&release);
            let fail = fail.clone();
            move |child| {
                child.set_shutdown_test_hold(Some(ShutdownTestHold {
                    started: Arc::clone(&started),
                    release: Arc::clone(&release),
                    fail_with: fail.clone(),
                }));
            }
        },
    );
    let handle = open_parent(dir.path(), Some("keep me"), wiring).await;
    let prompt = begin_prompt(&handle);
    wait_submits(&probe.submits).await;
    let control = handle.subagent_control().expect("control");
    let spawned = control
        .spawn(
            "child task".into(),
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("spawn");
    let path = handle.session_path();
    let meta = shell::SubagentStore::open(&path)
        .expect("store")
        .directory()
        .join(format!("{}.meta.json", spawned.agent_id));
    assert!(meta.exists(), "missing {meta:?}");
    let mut view = TuiView::headless_for_test(80, 24);
    let mut delete_rx = None;
    confirm_delete(&handle, &mut delete_rx, &mut view).await;
    assert!(delete_rx.is_none(), "delete started after shutdown failure");
    assert!(path.exists(), "parent artifact deleted");
    assert!(meta.exists(), "child record deleted");
    let text = system_text(&view);
    assert!(text.contains(&spawned.agent_id), "{text}");
    assert!(!text.contains("sk-"), "{text}");
    parent_release.notify_one();
    let _ = prompt.await;
    let _ = handle.shutdown_subagents().await;
    let _ = handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_view_delete_removes_artifacts_after_shutdown() {
    let dir = tempfile::tempdir().expect("dir");
    let release = Arc::new(Notify::new());
    release.notify_one();
    let parent_release = Arc::new(Notify::new());
    let (wiring, probe) = wiring_with(
        gated_parent(Arc::clone(&parent_release)),
        vec![sampler::ScriptedResponse::HangUntilCancel],
        {
            let release = Arc::clone(&release);
            move |child| {
                child.set_shutdown_test_hold(Some(ShutdownTestHold {
                    started: Arc::new(Notify::new()),
                    release: Arc::clone(&release),
                    fail_with: None,
                }));
            }
        },
    );
    let handle = open_parent(dir.path(), Some("delete me"), wiring).await;
    let prompt = begin_prompt(&handle);
    wait_submits(&probe.submits).await;
    let control = handle.subagent_control().expect("control");
    let spawned = control
        .spawn(
            "child task".into(),
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("spawn");
    let path = handle.session_path();
    let meta = shell::SubagentStore::open(&path)
        .expect("store")
        .directory()
        .join(format!("{}.meta.json", spawned.agent_id));
    parent_release.notify_one();
    prompt.await.expect("parent turn");
    let mut view = TuiView::headless_for_test(80, 24);
    let mut delete_rx = None;
    confirm_delete(&handle, &mut delete_rx, &mut view).await;
    let deleted = delete_rx
        .expect("delete started")
        .await
        .expect("delete reply");
    assert!(deleted.is_ok(), "{deleted:?}");
    assert!(!path.exists(), "parent artifact remains");
    assert!(!meta.exists(), "child record remains");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_view_exit_waits_for_resident_stop() {
    let dir = tempfile::tempdir().expect("dir");
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (wiring, probe) = wiring_with(
        sampler::ScriptedResponse::HangUntilCancel,
        vec![sampler::ScriptedResponse::HangUntilCancel],
        {
            let started = Arc::clone(&started);
            let release = Arc::clone(&release);
            move |child| {
                child.set_shutdown_test_hold(Some(ShutdownTestHold {
                    started: Arc::clone(&started),
                    release: Arc::clone(&release),
                    fail_with: None,
                }));
            }
        },
    );
    let handle = open_parent(dir.path(), Some("do not delete"), wiring).await;
    let prompt = begin_prompt(&handle);
    wait_submits(&probe.submits).await;
    let control = handle.subagent_control().expect("control");
    control
        .spawn(
            "child task".into(),
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("spawn");
    drop(prompt);
    let exit = tokio::spawn(async move {
        crate::session_ui::handle_exit(&handle, false).await;
    });
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("parent exit did not stop the resident child");
    tokio::task::yield_now().await;
    assert!(
        !exit.is_finished(),
        "parent exit returned before the child stop finished"
    );
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(5), exit)
        .await
        .expect("exit join")
        .expect("exit task");
}
