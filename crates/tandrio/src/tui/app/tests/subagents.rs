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
use protocol::{AgentMessageItem, AgentMessageKind, AgentTurnStatus, ConversationItem};
use shell::session::ShutdownTestHold;
use shell::{
    AgentEventCorrelation, AgentHost, AgentRecord, ChildConfigResolver, ChildSessionConfig,
    ConfigRef, ConfigSourceRef, PersistedAgentDefinition, PersistedChildConfig,
    PersistedRouteSettings, PersistedSessionPolicy, ReloadConfigError, RouteSnapshot, SessionEvent,
    SessionHandle, TurnOutcome, AGENT_RECORD_VERSION,
};
use tokio::sync::{oneshot, Notify};
use tools::{AgentSnapshot, AgentStatus, ForkTurns, PermissionDecision, PermissionPreview};

fn canonical_agent_path(id: &str) -> String {
    if id.starts_with('/') {
        id.to_string()
    } else {
        format!("/root/{id}")
    }
}

fn deterministic_uuid(key: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in key.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    let mid = ((hash >> 48) & 0x0fff) | 0x8000;
    let tail = hash & 0xffff_ffff_ffff;
    format!("00000000-0000-4000-{mid:04x}-{tail:012x}")
}

pub(super) fn snapshot(id: &str, status: AgentStatus) -> AgentSnapshot {
    let canonical_path = canonical_agent_path(id);
    let task_name = canonical_path.rsplit('/').next().unwrap_or(id).to_string();
    AgentSnapshot {
        root_session_id: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1".into(),
        session_id: deterministic_uuid(&canonical_path),
        parent_session_id: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1".into(),
        canonical_path,
        task_name,
        role_name: "default".into(),
        status,
        resident: true,
        resumable: true,
        last_turn_id: Some("turn-1".into()),
        active_turn_id: None,
        message: None,
        result_truncated: false,
        session_path: None,
        reload_failure: None,
        task_line: None,
        activity_name: None,
        activity_summary: None,
        segment_started_at: None,
        segment_elapsed_ms: None,
        waiting_for_approval: false,
    }
}

fn agent_message(id: &str, status: AgentTurnStatus, message: &str) -> ConversationItem {
    let sender_path = canonical_agent_path(id);
    ConversationItem::AgentMessage(AgentMessageItem {
        notice_seq: 1,
        message_id: "msg-a".into(),
        sender_session_id: deterministic_uuid(&sender_path),
        sender_path,
        recipient_session_id: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1".into(),
        recipient_path: "/root".into(),
        kind: AgentMessageKind::TurnResult,
        turn_id: Some("turn-a".into()),
        status: Some(status),
        body: message.to_string(),
        background_tasks: None,
        truncated: false,
    })
}

fn child_ask(
    name: &str,
    agent_id: &str,
) -> (
    PermissionAsk,
    oneshot::Receiver<tools::ApprovalReply<PermissionDecision>>,
) {
    let path = canonical_agent_path(agent_id);
    let (reply, rx) = oneshot::channel();
    let ask = PermissionAsk {
        prompt_id: uuid::Uuid::now_v7(),
        name: name.to_string(),
        summary: format!("allow {name}"),
        preview: Some(PermissionPreview {
            requirement: Default::default(),
            call_id: format!("call-{name}"),
            summary: format!("allow {name}"),
            display: None,
            source_agent_id: None,
            execution_owner: None,
            source_agent_path: Some(path.clone()),
            source_session_id: Some(deterministic_uuid(&path)),
            classifier_reason: None,
        }),
        grant: None,
        reply: crate::permission_ui::PermissionAskReply::Standard(reply),
    };
    (ask, rx)
}

fn tool_summary(v: &TuiView, call_id: &str) -> Option<String> {
    v.transcript.entries().iter().find_map(|entry| match entry {
        TranscriptEntry::Tool {
            call_id: Some(id),
            summary,
            ..
        } if id == call_id => Some(summary.clone()),
        _ => None,
    })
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

fn turn_idle(v: &TuiView) -> bool {
    v.turn_status
        .line(Instant::now(), 40, v.used_tokens)
        .is_none()
}

fn prepared(call_id: &str, name: &str, summary: &str) -> SessionEvent {
    SessionEvent::ToolCallPrepared {
        call_id: call_id.to_string(),
        name: name.to_string(),
        summary: summary.to_string(),
        display: None,
    }
}

fn finished(call_id: &str, name: &str, ok: bool, preview: &str) -> SessionEvent {
    SessionEvent::tool_finished(
        call_id,
        name,
        if ok {
            protocol::InvocationOutcome::Succeeded
        } else {
            protocol::InvocationOutcome::Failed
        },
        name,
        preview,
        false,
        None,
    )
}

fn row_text(v: &TuiView, needle: &str) -> String {
    let area = v.geometry.transcript_area;
    let y = find_row_in(v, area, needle)
        .unwrap_or_else(|| panic!("missing {needle}\n{}", buffer_text(v)));
    buffer_row_in(v, area, y)
}

fn spawn_preview(agent_path: &str, status: &str, message_id: &str) -> String {
    serde_json::json!({
        "task_name": canonical_agent_path(agent_path),
        "message_id": message_id,
        "status": status,
        "resident": true,
        "resumable": true,
    })
    .to_string()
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
    v.apply_event(&prepared("spawn-1", "spawn_agent", "spawn_agent"));
    v.apply_event(&finished(
        "spawn-1",
        "spawn_agent",
        true,
        &spawn_preview("/root/aa11", "running", "msg-1"),
    ));
    let mut child = snapshot("/root/aa11", AgentStatus::Completed);
    child.message = Some("CHILD-STREAM".into());
    v.apply_event(&SessionEvent::SubagentUpdated { snapshot: child });
    let items = [agent_message(
        "/root/aa11",
        AgentTurnStatus::Completed,
        "CHILD-RESULT",
    )];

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
    assert!(matches!(
        &items[0],
        ConversationItem::AgentMessage(item) if item.body == "CHILD-RESULT"
    ));
    let mut running = snapshot("/root/aa11", AgentStatus::Running);
    running.message = Some("CHILD-STREAM".into());
    running.task_line = Some("Inspect auth middleware".into());
    v.apply_event(&SessionEvent::SubagentUpdated { snapshot: running });
    v.draw().expect("draw");
    let painted = buffer_text(&v);
    assert!(painted.contains(r#"Agent "aa11" running"#), "{painted}");
    assert!(painted.contains("running"), "{painted}");
    assert!(!painted.contains("CHILD-RESULT"), "{painted}");
    assert!(!painted.contains("CHILD-STREAM"), "{painted}");
}

#[test]
fn subagent_view_idle_completion_stays_idle() {
    let mut v = TuiView::headless_for_test(80, 24);
    assert!(turn_idle(&v));
    assert_eq!(v.used_tokens, None);
    let mut done = snapshot("/root/aa11", AgentStatus::Completed);
    done.message = Some("IDLE-CHILD-RESULT".into());
    v.apply_event(&SessionEvent::SubagentUpdated { snapshot: done });
    v.replace_items(&[agent_message(
        "/root/aa11",
        AgentTurnStatus::Completed,
        "IDLE-CHILD-RESULT",
    )]);
    assert!(turn_idle(&v), "idle completion started a parent turn");
    assert_eq!(v.used_tokens, None);
    assert!(assistant_text(&v).is_empty());
    v.draw().expect("draw");
    let painted = buffer_text(&v);
    assert!(
        !painted.contains("IDLE-CHILD-RESULT"),
        "idle message became a card\n{painted}"
    );
}

#[test]
fn subagent_view_replace_items_paints_notice_card() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.replace_items(&[
        ConversationItem::user("parent ask"),
        ConversationItem::assistant("PARENT-ONLY", Vec::new()),
        agent_message("/root/aa11", AgentTurnStatus::Errored, "SEGMENT-BODY"),
    ]);
    assert!(!assistant_text(&v).contains("SEGMENT-BODY"));
    v.draw().expect("draw");
    assert!(
        !buffer_has(&v, "SEGMENT-BODY"),
        "agent message body was painted\n{}",
        buffer_text(&v)
    );
}

#[test]
fn subagent_view_session_switch_clears_list() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_subagents(&[snapshot(
        "/root/cached-not-from-manager",
        AgentStatus::Running,
    )]);
    apply_replaced_session_to_view(&mut v, &PromptQueueView::default(), &[]);
    assert!(
        v.subagent_rows().is_empty(),
        "session switch kept {:?}",
        v.subagent_rows()
            .iter()
            .map(|row| row.canonical_path.clone())
            .collect::<Vec<_>>()
    );
}

#[test]
fn subagent_view_segment_notice_keeps_running_list() {
    let mut running = snapshot("/root/aa11", AgentStatus::Running);
    running.message = Some("segment A summary".into());
    running.last_turn_id = Some("turn-b".into());
    running.task_line = Some("Segment task".into());
    running.session_path = Some("/tmp/aa11.jsonl".into());
    let lines = render_lines(ThemePreference::Oscura, std::slice::from_ref(&running), 80);
    assert_eq!(lines.len(), 1, "{lines:?}");
    let blob = lines.join("\n");
    assert!(blob.contains("/root/aa11"), "{blob}");
    assert!(blob.contains("running"), "{blob}");
    assert!(blob.contains("“Segment task”"), "{blob}");
    assert!(blob.contains("resident"), "{blob}");
    assert!(!blob.contains("turn-b"), "{blob}");
    assert!(!blob.contains("segment A summary"), "{blob}");
    assert!(!blob.contains("resumable"), "{blob}");
    assert!(!blob.contains("/tmp/"), "{blob}");
    assert!(
        !blob.contains("completed"),
        "list followed the segment message\n{blob}"
    );

    let mut v = TuiView::headless_for_test(80, 24);
    v.set_subagents(&[running]);
    assert_eq!(v.subagent_rows()[0].status, AgentStatus::Running);
    v.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
    v.draw().expect("draw");
    let painted = buffer_text(&v);
    assert!(painted.contains("/root/aa11"), "{painted}");
    assert!(painted.contains("running"), "{painted}");
    assert!(painted.contains("“Segment task”"), "{painted}");
    assert!(!painted.contains("segment A summary"), "{painted}");
    assert!(!painted.contains("completed"), "{painted}");
}

#[test]
fn subagent_view_reload_failure_keeps_summary_and_hides_secret() {
    let mut changed = snapshot("/root/aa11", AgentStatus::Completed);
    changed.resident = false;
    changed.resumable = false;
    changed.message = Some("previous summary".into());
    changed.reload_failure = Some("config_changed".into());
    changed.session_path = Some("/tmp/agent-aa11.jsonl".into());
    let mut secret = snapshot("/root/bb22", AgentStatus::Completed);
    secret.resident = false;
    secret.resumable = false;
    secret.message = Some("kept secret summary".into());
    secret.reload_failure = Some("api_key=sk-live-SECRET".into());
    secret.session_path = Some("/tmp/agent-bb22.jsonl".into());

    let lines = render_lines(
        ThemePreference::Oscura,
        &[changed.clone(), secret.clone()],
        100,
    );
    assert_eq!(lines.len(), 2, "{lines:?}");
    let blob = lines.join("\n");
    assert!(blob.contains("/root/aa11"), "{blob}");
    assert!(blob.contains("/root/bb22"), "{blob}");
    assert!(blob.contains("unloaded"), "{blob}");
    assert!(blob.contains("config changed"), "{blob}");
    assert!(blob.contains("config reload failed"), "{blob}");
    assert!(!blob.contains("previous summary"), "{blob}");
    assert!(!blob.contains("kept secret summary"), "{blob}");
    assert!(!blob.contains("sk-live"), "{blob}");
    assert!(!blob.contains("api_key"), "{blob}");
    assert!(!blob.contains("config_changed"), "{blob}");
    assert!(!blob.contains("/tmp/"), "{blob}");
    assert!(!blob.contains("resident"), "{blob}");

    let mut v = TuiView::headless_for_test(100, 24);
    v.set_subagents(&[changed, secret]);
    v.replace_items(&[agent_message(
        "/root/aa11",
        AgentTurnStatus::Completed,
        "previous summary",
    )]);
    v.draw().expect("draw");
    let painted = buffer_text(&v);
    assert!(!painted.contains("sk-live"), "{painted}");
    assert!(!painted.contains("api_key"), "{painted}");
    assert!(
        !painted.contains("previous summary"),
        "agent message body painted\n{painted}"
    );
}

#[test]
fn subagent_view_narrow_width_truncates_long_id_and_summary() {
    let mut row = snapshot(&"abcd".repeat(16), AgentStatus::Running);
    let summary = "S".repeat(500);
    let task = "T".repeat(500);
    row.message = Some(summary.clone());
    row.task_line = Some(task.clone());
    row.last_turn_id = Some("turn-1".into());
    row.session_path = Some("/tmp/long-session.jsonl".into());
    let lines = render_lines(ThemePreference::Oscura, std::slice::from_ref(&row), 18);
    assert_eq!(lines.len(), 1, "{lines:?}");
    let blob = lines.join("\n");
    assert!(blob.contains("running"), "{blob}");
    assert!(blob.contains('…'), "{blob}");
    assert!(!blob.contains(&row.canonical_path), "{blob}");
    assert!(!blob.contains("abcdabcd"), "{blob}");
    assert!(!blob.contains(&task[..40]), "{blob}");
    assert!(!blob.contains(&summary[..40]), "{blob}");
    assert!(!blob.contains("resumable"), "{blob}");
    assert!(!blob.contains("turn-1"), "{blob}");
    assert!(!blob.contains("/tmp/"), "{blob}");
    assert!(
        lines.iter().all(|line| line.chars().count() <= 18),
        "{blob}"
    );

    let mut v = TuiView::headless_for_test(24, 30);
    v.set_subagents(&[row]);
    v.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
    v.draw().expect("draw");
    let painted = buffer_text(&v);
    assert!(painted.contains("running"), "{painted}");
    assert!(painted.contains('…'), "{painted}");
    assert!(!painted.contains(&"T".repeat(40)), "{painted}");
    assert!(!painted.contains(&"S".repeat(40)), "{painted}");
    assert!(!painted.contains("abcdabcd"), "{painted}");
}

#[test]
fn stale_cancelled_row_does_not_drop_a_live_permission() {
    let mut stale = snapshot("/root/aa11", AgentStatus::Shutdown);
    stale.resident = false;
    let mut live = snapshot("/root/aa11", AgentStatus::Running);
    live.resident = true;
    assert!(current_agent_should_drop_permissions(
        &[stale.clone()],
        "/root/aa11"
    ));
    assert!(!current_agent_should_drop_permissions(
        &[live],
        "/root/aa11"
    ));
    assert!(!current_agent_should_drop_permissions(&[], "/root/aa11"));
}

#[test]
fn rail7b1_marker_and_card_order() {
    fn check(v: &mut TuiView, waiting: bool, live: bool) {
        v.draw().unwrap();
        let rail = v.geometry.rail_area;
        let buf = v.test_backend().buffer();
        let row = (rail.y..rail.bottom())
            .map(|y| {
                (rail.x..rail.right())
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    .replace(' ', "")
            })
            .find(|s| s.contains("验证重试"))
            .expect("reviewer in rail");
        assert_eq!(row.contains("◆验证重试"), waiting, "{row}");
        assert_eq!(row.contains("approval"), waiting, "{row}");
        assert_eq!(v.permission.is_some(), live);
    }

    for marker_first in [false, true] {
        let mut rt = crate::session_ui_tests::test_runtime();
        let mut v = TuiView::headless_for_test(80, 36);
        let mut agent = snapshot("/root/reviewer", AgentStatus::Running);
        agent.task_line = Some("验证重试策略".into());
        let (ask, mut rx) = child_ask("bash", "/root/reviewer");
        let id = ask.prompt_id;
        v.set_subagents(std::slice::from_ref(&agent));
        check(&mut v, false, false);
        agent.waiting_for_approval = true;
        if marker_first {
            v.set_subagents(std::slice::from_ref(&agent));
            check(&mut v, true, false);
            rt.answer_permission_action(id, crate::ui::PermissionAction::AllowOnce, &mut v);
            assert!(matches!(
                rx.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
        }
        queue_permission_ask(&mut rt, &mut v, ask);
        check(&mut v, marker_first, true);
        if !marker_first {
            v.set_subagents(std::slice::from_ref(&agent));
            check(&mut v, true, true);
        }
        rt.publish_presented_permission(&v);
        rt.answer_permission_action(id, crate::ui::PermissionAction::AllowOnce, &mut v);
        assert_eq!(
            rx.try_recv().unwrap(),
            tools::ApprovalReply::Decision(PermissionDecision::Allow)
        );
        check(&mut v, true, false);
        agent.waiting_for_approval = false;
        v.set_subagents(std::slice::from_ref(&agent));
        check(&mut v, false, false);
        agent.status = AgentStatus::Completed;
        agent.waiting_for_approval = true;
        v.rail_subagent_group.toggle_filter(false);
        v.set_subagents(&[agent]);
        check(&mut v, false, false);
    }
}

#[test]
fn subagent_view_permission_queue_keeps_both_and_survives_parent_turn() {
    let mut rt = crate::session_ui_tests::test_runtime();
    let mut v = TuiView::headless_for_test(80, 24);
    assert!(turn_idle(&v));
    let (first, mut first_rx) = child_ask("bash", "/root/aa11");
    let (second, mut second_rx) = child_ask("read_file", "/root/bb22");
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
        Some("/root/aa11")
    );

    v.apply_event(&SessionEvent::TurnEnded {
        report: None,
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

    assert!(drop_agent_permission_asks(&mut rt, &mut v, "/root/aa11"));
    assert_eq!(
        first_rx.try_recv().expect("first decision"),
        tools::ApprovalReply::Decision(PermissionDecision::Cancelled)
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
        Some("/root/bb22")
    );
    assert_ne!(tool_status(&v, "call-bash"), Some(ToolStatus::Failed));
    assert!(turn_idle(&v), "promoting the queue started a parent turn");
}

#[test]
fn subagent_view_drop_only_child_ask_clears_card() {
    let mut rt = crate::session_ui_tests::test_runtime();
    let mut v = TuiView::headless_for_test(80, 24);
    let (only, mut only_rx) = child_ask("bash", "/root/aa11");
    queue_permission_ask(&mut rt, &mut v, only);
    assert_eq!(v.permission.as_ref().expect("card").tool_name, "bash");
    assert!(drop_agent_permission_asks(&mut rt, &mut v, "/root/aa11"));
    assert_eq!(
        only_rx.try_recv().expect("only decision"),
        tools::ApprovalReply::Decision(PermissionDecision::Cancelled)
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
    let (active, mut active_rx) = child_ask("bash", "/root/aa11");
    let (queued, mut queued_rx) = child_ask("read_file", "/root/aa11");
    let (other, mut other_rx) = child_ask("grep", "/root/bb22");
    queue_permission_ask(&mut rt, &mut v, active);
    queue_permission_ask(&mut rt, &mut v, queued);
    queue_permission_ask(&mut rt, &mut v, other);
    assert!(drop_agent_permission_asks(&mut rt, &mut v, "/root/aa11"));
    assert_eq!(
        active_rx.try_recv().expect("active cancel"),
        tools::ApprovalReply::Decision(PermissionDecision::Cancelled)
    );
    assert_eq!(
        queued_rx.try_recv().expect("queued cancel"),
        tools::ApprovalReply::Decision(PermissionDecision::Cancelled)
    );
    assert!(other_rx.try_recv().is_err(), "kept ask was denied");
    assert_eq!(rt.active_ask.as_ref().expect("kept").name, "grep");
    assert_eq!(v.permission.as_ref().expect("promoted").tool_name, "grep");
    assert_ne!(tool_status(&v, "call-bash"), Some(ToolStatus::Failed));
    assert_ne!(tool_status(&v, "call-read_file"), Some(ToolStatus::Failed));

    let (closed, closed_rx) = child_ask("bash", "/root/aa11");
    let (kept, mut kept_rx) = child_ask("grep", "/root/bb22");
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
            requirement: Default::default(),
            call_id: "parent-call".into(),
            summary: "parent bash".into(),
            display: None,
            source_agent_id: None,
            execution_owner: None,
            source_agent_path: None,
            source_session_id: None,
            classifier_reason: None,
        },
    );
    v.apply_event(&SessionEvent::TurnEnded {
        report: None,
        prompt_id: "parent".into(),
        outcome: TurnOutcome::Completed {
            final_text: "done".into(),
        },
    });
    assert!(v.permission.is_none());
}

#[test]
fn child_permission_stays_off_the_parent_transcript() {
    let mut v = TuiView::headless_for_test(90, 24);
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "call-1".into(),
        name: "read_file".into(),
        summary: "src/lib.rs".into(),
        display: None,
    });
    v.set_permission_preview(
        "bash",
        &PermissionPreview {
            requirement: Default::default(),
            call_id: "call-1".into(),
            summary: "child bash".into(),
            display: None,
            source_agent_id: None,
            execution_owner: None,
            source_agent_path: Some("/root/aa11".into()),
            source_session_id: Some(deterministic_uuid("/root/aa11")),
            classifier_reason: None,
        },
    );
    assert_eq!(tool_summary(&v, "call-1").as_deref(), Some("src/lib.rs"));
    assert_eq!(tool_status(&v, "call-1"), Some(ToolStatus::Running));
    assert_eq!(
        v.permission
            .as_ref()
            .and_then(|card| card.source_agent_id.as_deref()),
        Some("/root/aa11")
    );
    v.permission_resolved(false);
    assert_eq!(tool_status(&v, "call-1"), Some(ToolStatus::Running));
    assert_eq!(tool_summary(&v, "call-1").as_deref(), Some("src/lib.rs"));
    assert!(v.permission.is_none());

    v.set_permission_preview(
        "bash",
        &PermissionPreview {
            requirement: Default::default(),
            call_id: "child-only".into(),
            summary: "child only".into(),
            display: None,
            source_agent_id: None,
            execution_owner: None,
            source_agent_path: Some("/root/aa11".into()),
            source_session_id: Some(deterministic_uuid("/root/aa11")),
            classifier_reason: None,
        },
    );
    v.permission_resolved(true);
    v.apply_event(&SessionEvent::SubagentTranscript {
        written: None,
        source: None,
        generation: 0,
        agent_id: deterministic_uuid("/root/aa11"),
        correlation: AgentEventCorrelation {
            root_session_id: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1".into(),
            parent_session_id: Some("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1".into()),
            session_id: deterministic_uuid("/root/aa11"),
            agent_path: "/root/aa11".into(),
            turn_id: None,
            tool_call_id: None,
        },
        event: Box::new(SessionEvent::ToolFinished {
            call_id: "child-only".into(),
            name: "bash".into(),
            ok: true,
            outcome: protocol::InvocationOutcome::Succeeded,
            summary: "child only".into(),
            preview: "ok".into(),
            preview_truncated: false,
            display: None,
        }),
    });
    v.draw().expect("draw");
    assert_eq!(tool_status(&v, "child-only"), None);
    assert!(!buffer_text(&v).contains("child only"));
}

#[test]
fn subagent_view_existing_notice_picks_up_reload_reason() {
    let mut v = TuiView::headless_for_test(100, 24);
    let items = [agent_message(
        "/root/aa11",
        AgentTurnStatus::Completed,
        "previous summary",
    )];
    v.replace_items(&items);
    v.draw().expect("draw");
    let painted = buffer_text(&v);
    assert!(
        !painted.contains("previous summary"),
        "agent message card painted\n{painted}"
    );
    assert!(matches!(
        &items[0],
        ConversationItem::AgentMessage(item) if item.body == "previous summary"
    ));

    let mut changed = snapshot("/root/aa11", AgentStatus::Completed);
    changed.resident = false;
    changed.resumable = false;
    changed.message = Some("SNAPSHOT-SUMMARY-SHOULD-NOT-REPLACE".into());
    changed.reload_failure = Some("config_changed".into());
    v.set_subagents(std::slice::from_ref(&changed));
    v.replace_items(&items);
    v.draw().expect("draw");
    let painted = buffer_text(&v);
    assert!(!painted.contains("previous summary"), "{painted}");
    assert!(!painted.contains("config changed"), "{painted}");
    assert!(!painted.contains("SNAPSHOT-SUMMARY"), "{painted}");
    assert!(!painted.contains("config_changed"), "{painted}");

    v.set_subagents(&[]);
    v.replace_items(&items);
    v.draw().expect("draw");
    assert!(
        !buffer_text(&v).contains("previous summary"),
        "replace painted the message body\n{}",
        buffer_text(&v)
    );
    changed.reload_failure = Some("source_missing".into());
    v.set_subagents(std::slice::from_ref(&changed));
    v.draw().expect("draw");
    let painted = buffer_text(&v);
    assert!(!painted.contains("previous summary"), "{painted}");
    assert!(!painted.contains("source_missing"), "{painted}");

    changed.reload_failure = Some("api_key=sk-live-SECRET".into());
    v.set_subagents(std::slice::from_ref(&changed));
    v.draw().expect("draw");
    let painted = buffer_text(&v);
    assert!(!painted.contains("sk-live"), "{painted}");
    assert!(!painted.contains("api_key"), "{painted}");
}

#[test]
fn subagent_agents_list_is_one_row() {
    let mut running = snapshot("agent-run", AgentStatus::Running);
    running.task_line = Some("Inspect auth middleware".into());
    running.activity_name = Some("read_file".into());
    running.activity_summary = Some("src/auth.rs".into());
    running.reload_failure = Some("source_missing".into());
    running.session_path = Some("/tmp/agent-run.jsonl".into());
    running.last_turn_id = Some("turn-run".into());
    running.message = Some("should not show the summary".into());
    running.resident = true;

    let mut pending = snapshot("agent-pending", AgentStatus::PendingInit);
    pending.task_line = Some("Wait for the review".into());
    pending.resident = false;
    pending.activity_name = None;
    pending.activity_summary = None;
    pending.reload_failure = None;
    pending.session_path = Some("/tmp/pending.jsonl".into());
    pending.last_turn_id = Some("turn-pending".into());

    let mut label_only = snapshot("agent-label", AgentStatus::Running);
    label_only.task_line = None;
    label_only.activity_name = Some("bash".into());
    label_only.activity_summary = Some(String::new());
    label_only.resident = true;
    label_only.session_path = Some("/tmp/label.jsonl".into());

    let mut completed = snapshot("agent-done", AgentStatus::Completed);
    completed.task_line = Some("Add the missing tests".into());
    completed.resident = true;
    completed.activity_name = None;
    completed.activity_summary = None;
    completed.session_path = Some("/tmp/done.jsonl".into());

    let mut failed = snapshot("agent-fail", AgentStatus::Errored);
    failed.task_line = Some("Check the config".into());
    failed.resident = true;
    failed.reload_failure = Some("config_changed".into());
    failed.session_path = Some("/tmp/fail.jsonl".into());

    let mut cancelled = snapshot("agent-cancel", AgentStatus::Shutdown);
    cancelled.task_line = None;
    cancelled.resident = false;
    cancelled.reload_failure = Some("credential_missing".into());
    cancelled.session_path = Some("/tmp/cancel.jsonl".into());

    let mut interrupted = snapshot("agent-stop", AgentStatus::Interrupted);
    interrupted.task_line = Some("   \nsecond line secret".into());
    interrupted.resident = false;
    interrupted.session_path = Some("/tmp/stop.jsonl".into());

    let rows = vec![
        running,
        pending,
        label_only,
        completed,
        failed,
        cancelled,
        interrupted,
    ];
    let lines = render_lines(ThemePreference::Oscura, &rows, 100);
    assert_eq!(
        lines,
        vec![
            "/root/agent-cancel  [default]  shutdown  unloaded  credential missing".to_string(),
            "/root/agent-done  [default]  completed  “Add the missing tests”  resident".to_string(),
            "/root/agent-fail  [default]  failed  “Check the config”  resident  config changed"
                .to_string(),
            "/root/agent-label  [default]  running  · Run  resident".to_string(),
            "/root/agent-pending  [default]  starting  “Wait for the review”  unloaded  resumable"
                .to_string(),
            "/root/agent-run  [default]  running  “Inspect auth middleware”  · Read src/auth.rs  resident"
                .to_string(),
            "/root/agent-stop  [default]  interrupted  unloaded  resumable".to_string(),
        ]
    );
    let blob = lines.join("\n");
    assert!(!blob.contains("/tmp/"), "{blob}");
    assert!(!blob.contains("turn-run"), "{blob}");
    assert!(!blob.contains("turn-pending"), "{blob}");
    assert!(!blob.contains("turn-1"), "{blob}");
    assert!(!blob.contains("should not show"), "{blob}");
    assert!(!blob.contains("steer"), "{blob}");
    assert!(!blob.contains("queue"), "{blob}");
    assert!(!blob.contains("source_missing"), "{blob}");
    assert!(!blob.contains("second line"), "{blob}");
    assert!(!blob.contains("Pending"), "{blob}");
    assert_eq!(
        render_lines(ThemePreference::Oscura, &[], 40),
        vec!["No subagents".to_string()]
    );
    assert!(render_lines(ThemePreference::Oscura, &rows, 0).is_empty());

    let mut v = TuiView::headless_for_test(120, 24);
    v.set_subagents(&rows);
    v.input.insert_str("parent next");
    v.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
    v.draw().expect("draw");
    let painted = buffer_text(&v);
    assert!(painted.contains("Subagents"), "{painted}");
    assert!(painted.contains("/root/agent-run"), "{painted}");
    assert!(painted.contains("“Inspect auth middleware”"), "{painted}");
    assert!(painted.contains("· Read src/auth.rs"), "{painted}");
    assert!(painted.contains("resident"), "{painted}");
    assert!(!painted.contains("/tmp/"), "{painted}");
    assert!(!painted.contains("steer"), "{painted}");
    assert!(!painted.contains("queue"), "{painted}");
    assert_eq!(v.subagent_open_request(), None);

    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    let event = v.handle_crossterm(key_code(KeyCode::Enter));
    assert!(
        event.is_none(),
        "enter submitted the parent composer: {event:?}"
    );
    assert!(v.overlays.subagents.is_none(), "enter left the card open");
    assert_eq!(v.subagent_open_request(), Some("/root/agent-done"));
    assert_eq!(v.input.buffer(), "parent next");
}

#[test]
fn subagent_view_agents_list_scrolls_to_later_id() {
    let count = crate::tui::card::MAX_BODY_ROWS + 1;
    let rows: Vec<_> = (0..count)
        .map(|index| {
            let mut row = snapshot(&format!("agent-{index}"), AgentStatus::Running);
            row.resident = false;
            row.task_line = Some(if index + 1 == count {
                "Omega target".into()
            } else if index == 0 {
                "Alpha first".into()
            } else {
                format!("Middle {index}")
            });
            row
        })
        .collect();
    let mut v = TuiView::headless_for_test(80, 24);
    let width = v.content_cols().saturating_sub(2).max(1);
    let lines = render_lines(ThemePreference::Oscura, &rows, width);
    let target = lines
        .iter()
        .position(|line| line.contains("“Omega target”"))
        .expect("later row");
    assert_eq!(lines.len(), rows.len(), "{lines:?}");
    assert!(
        target >= crate::tui::card::MAX_BODY_ROWS,
        "fixture fits on one screen: {target} of {}",
        lines.len()
    );

    v.set_subagents(&rows);
    v.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
    v.draw().expect("draw");
    let body = v.geometry.card_layout.as_ref().unwrap().body;
    assert!(
        find_row_in(&v, body, "Alpha first").is_some(),
        "{}",
        buffer_text(&v)
    );
    assert!(
        find_row_in(&v, body, "Omega target").is_none(),
        "later row was visible before scrolling\n{}",
        buffer_text(&v)
    );

    for _ in 0..target {
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    }
    assert_eq!(
        v.overlays.subagents.as_ref().expect("subagents").selected,
        target
    );
    v.draw().expect("draw");
    let body = v.geometry.card_layout.as_ref().unwrap().body;
    let y = find_row_in(&v, body, "Omega target").expect("later row in the card");
    let selected_bg = rgb(crate::tui::SLASH_SEL);
    let buf = v.test_backend().buffer();
    assert!(
        (body.x..body.right()).any(|x| buf[(x, y)].bg == selected_bg),
        "later row is not the selected row\n{}",
        buffer_text(&v)
    );

    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(v.overlays.subagents.is_none());
}

#[test]
fn subagent_view_agents_command_is_read_only() {
    assert!(matches!(
        parse_input("/subagents"),
        ParsedInput::Slash(SlashCommand::Subagents)
    ));
    match parse_input("/subagents close") {
        ParsedInput::Slash(SlashCommand::InvalidUsage { command, usage }) => {
            assert_eq!(command, "/subagents");
            assert_eq!(usage, "/subagents");
        }
        other => panic!("close became a command: {other:?}"),
    }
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
    let child_commands = crate::tui::slash::slash_matches_for_scope("/", &[], true);
    let subagents_entry = child_commands
        .iter()
        .find(|entry| entry.command == "/subagents")
        .expect("/subagents");
    assert_eq!(subagents_entry.help, "List subagents");
    assert!(!subagents_entry.help.to_lowercase().contains("close"));
    let agents_entry = crate::tui::slash_commands()
        .iter()
        .find(|entry| entry.command == "/agents")
        .expect("/agents");
    assert_eq!(agents_entry.help, "Browse agent roles");
    assert!(!agents_entry.help.to_lowercase().contains("close"));
}

#[test]
fn bg_p1_subagent_close_only_from_bound_root_composer() {
    let mut v = TuiView::headless_for_test(150, 32);
    let child = snapshot("/root/worker", AgentStatus::Completed);
    let id = &child.session_id;
    let command = format!("/subagents close {id}");
    v.bind_rail_tasks(&child.root_session_id, 1);
    v.set_subagents(std::slice::from_ref(&child));
    v.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
    v.draw().expect("draw selected child ID");
    assert!(buffer_text(&v).contains(id.as_str()));
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    for invalid in [
        "/subagents close",
        "/subagents close /root/worker",
        "/subagents close worker",
        &format!("{command} extra"),
        &format!(" /subagents close {id}"),
    ] {
        v.set_input(invalid);
        assert_eq!(v.handle_crossterm(key_code(KeyCode::Enter)), None);
        assert!(v
            .toast
            .as_ref()
            .is_some_and(|t| t.text.contains("Usage: /subagents close")));
    }
    v.set_input(&command);
    assert_eq!(
        v.handle_crossterm(key_code(KeyCode::Enter)),
        Some(InputEvent::CloseCompletedSubagent {
            root_session_id: child.root_session_id.clone(),
            session_id: id.clone(),
        })
    );
}

#[test]
fn subagent_row_replaces_the_tool_card() {
    let mut v = TuiView::headless_for_test(100, 24);
    v.apply_event(&prepared("spawn-1", "spawn_agent", "spawn_agent"));
    v.apply_event(&SessionEvent::TextDelta {
        text: "PARENT-AFTER-SLOT".into(),
    });
    v.apply_event(&finished(
        "spawn-1",
        "spawn_agent",
        true,
        &spawn_preview("/root/reviewer_correctness", "pending_init", "msg-1"),
    ));
    v.draw().expect("draw");
    let painted = buffer_text(&v);
    let row = row_text(&v, "reviewer_correctness");
    assert!(row.contains("starting"), "{row}");
    assert!(!row.contains("Inspect auth middleware"), "{row}");
    assert!(
        !painted.contains("spawn_agent"),
        "tool name leaked\n{painted}"
    );
    assert!(
        !painted.contains("/root/reviewer_correctness"),
        "agent id leaked\n{painted}"
    );
    assert!(!painted.contains("agent_id"), "{painted}");
    let row_y = find_row(&v, "reviewer_correctness").expect("row");
    let after_y = find_row(&v, "PARENT-AFTER-SLOT").expect("later parent text");
    assert!(
        row_y < after_y,
        "reserved slot fell to the end: row {row_y} text {after_y}\n{painted}"
    );
    let mut accepted = snapshot("/root/reviewer_correctness", AgentStatus::PendingInit);
    accepted.task_line = Some("Inspect auth middleware".into());
    v.apply_event(&SessionEvent::SubagentUpdated { snapshot: accepted });
    v.draw().expect("draw");
    let painted = buffer_text(&v);
    let row = row_text(&v, "reviewer_correctness");
    assert!(row.contains(r#"◇ Agent "reviewer_correctness""#), "{row}");
    assert!(row.contains("starting"), "{row}");
    assert!(!row.contains("Inspect auth middleware"), "{row}");
    assert!(!row.contains("then the session store"), "{row}");
    assert!(
        !painted.contains("spawn_agent"),
        "tool name leaked\n{painted}"
    );
    assert!(
        !painted.contains("/root/reviewer_correctness"),
        "agent id leaked\n{painted}"
    );
    assert!(!painted.contains("agent_id"), "{painted}");
    let row_y = find_row(&v, "reviewer_correctness").expect("row");
    let after_y = find_row(&v, "PARENT-AFTER-SLOT").expect("later parent text");
    assert!(
        row_y < after_y,
        "reserved slot fell to the end: row {row_y} text {after_y}\n{painted}"
    );

    let spawn_args = serde_json::json!({
        "task_name": "hist_agent",
        "message": "Restore the task line\nmore"
    })
    .to_string();
    let result = spawn_preview("/root/hist_agent", "running", "msg-h");
    let mut history = TuiView::headless_for_test(80, 24);
    history.replace_items(&[
        ConversationItem::user("ask"),
        ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                id: "spawn-h".into(),
                name: "spawn_agent".into(),
                arguments: spawn_args,
            }],
        ),
        ConversationItem::tool_result("spawn-h", result),
        ConversationItem::assistant("AFTER-HISTORY", Vec::new()),
        agent_message(
            "/root/hist_agent",
            AgentTurnStatus::Completed,
            "NOTICE-BODY-NOT-QUOTE",
        ),
    ]);
    history.draw().expect("draw");
    let painted = buffer_text(&history);
    let row = row_text(&history, "Agent ");
    assert!(row.contains("running"), "{row}");
    assert!(row.contains(r#"Agent "hist_agent""#), "{row}");
    assert!(!row.contains("Restore the task line"), "{row}");
    assert!(!painted.contains("NOTICE-BODY-NOT-QUOTE"), "{painted}");
    assert!(!painted.contains("spawn_agent"), "{painted}");
    assert!(!painted.contains("/root/hist_agent"), "{painted}");
    assert!(
        find_row(&history, "Agent ").unwrap() < find_row(&history, "AFTER-HISTORY").unwrap(),
        "history row left the spawn call\n{painted}"
    );

    let mut snap = snapshot("/root/only_notice", AgentStatus::Running);
    snap.task_line = Some("Snapshot task".into());
    let mut compacted = TuiView::headless_for_test(80, 24);
    compacted.set_subagents(std::slice::from_ref(&snap));
    compacted.replace_items(&[agent_message(
        "/root/only_notice",
        AgentTurnStatus::Completed,
        "NOTICE-BODY-NOT-QUOTE",
    )]);
    compacted.draw().expect("draw");
    let painted = buffer_text(&compacted);
    assert!(!painted.contains("NOTICE-BODY-NOT-QUOTE"), "{painted}");
    assert!(!painted.contains("completed"), "{painted}");

    let spawn_notice_args = serde_json::json!({
        "task_name": "notice_agent",
        "message": "Initial spawn line"
    })
    .to_string();
    let send_args = serde_json::json!({
        "target": "/root/notice_agent",
        "message": "Send quote line\nmore",
        "mode": "steer"
    })
    .to_string();
    let send_items = [
        ConversationItem::user("ask"),
        ConversationItem::assistant("BEFORE-NOTICE", Vec::new()),
        ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                id: "spawn-n".into(),
                name: "spawn_agent".into(),
                arguments: spawn_notice_args,
            }],
        ),
        ConversationItem::tool_result(
            "spawn-n",
            spawn_preview("/root/notice_agent", "running", "msg-n"),
        ),
        agent_message(
            "/root/notice_agent",
            AgentTurnStatus::Completed,
            "NOTICE-BODY-NOT-QUOTE",
        ),
        ConversationItem::assistant("BETWEEN-NOTICE-AND-SEND", Vec::new()),
        ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                id: "send-h".into(),
                name: "send_agent_message".into(),
                arguments: send_args,
            }],
        ),
        ConversationItem::tool_result(
            "send-h",
            serde_json::json!({ "message_id": "msg-s" }).to_string(),
        ),
        ConversationItem::assistant("AFTER-SEND", Vec::new()),
    ];
    let mut anchored = TuiView::headless_for_test(80, 24);
    anchored.replace_items(&send_items);
    anchored.draw().expect("draw");
    let painted = buffer_text(&anchored);
    let row = row_text(&anchored, "Agent ");
    assert!(row.contains(r#"Agent "notice_agent""#), "{row}");
    assert!(!row.contains("more"), "{row}");
    assert!(!painted.contains("NOTICE-BODY-NOT-QUOTE"), "{painted}");
    assert!(
        find_row(&anchored, "Agent ").unwrap()
            < find_row(&anchored, "BETWEEN-NOTICE-AND-SEND").unwrap(),
        "send call moved the spawn row position\n{painted}"
    );

    let mut snap = snapshot("/root/notice_agent", AgentStatus::Running);
    snap.task_line = Some("Snapshot wins".into());
    let mut with_snap = TuiView::headless_for_test(80, 24);
    with_snap.set_subagents(std::slice::from_ref(&snap));
    with_snap.replace_items(&send_items);
    with_snap.draw().expect("draw");
    let painted = buffer_text(&with_snap);
    let row = row_text(&with_snap, "Agent ");
    assert!(row.contains(r#"Agent "notice_agent""#), "{row}");
    assert!(!painted.contains("Send quote line"), "{painted}");
    assert!(!painted.contains("NOTICE-BODY-NOT-QUOTE"), "{painted}");
    assert!(
        find_row_in(&with_snap, with_snap.geometry.transcript_area, "Agent ").unwrap()
            < find_row_in(
                &with_snap,
                with_snap.geometry.transcript_area,
                "BETWEEN-NOTICE-AND-SEND"
            )
            .unwrap(),
        "snapshot row left the spawn row\n{painted}"
    );
}

#[test]
fn subagent_footer_names_the_action_without_exposing_tool_summaries() {
    for (tool, args, expected) in [
        (
            "spawn_agent",
            serde_json::json!({"task_name":"reviewer-tests","message":"PRIVATE"}),
            r#"Starting agent "reviewer-tests"…"#,
        ),
        (
            "send_agent_message",
            serde_json::json!({"target":"/root/build/reviewer-tests","mode":"steer","message":"PRIVATE"}),
            r#"Sending message to "reviewer-tests"…"#,
        ),
        (
            "interrupt_agent",
            serde_json::json!({"target":"reviewer-tests"}),
            r#"Interrupting agent "reviewer-tests"…"#,
        ),
        (
            "wait_agent",
            serde_json::json!({"timeout_ms":30000}),
            "Waiting for agents…",
        ),
        ("list_agents", serde_json::json!({}), "Listing agents…"),
    ] {
        let mut v = TuiView::headless_for_test(110, 24);
        v.begin_turn();
        let summary =
            tools::history_summary(Path::new("."), tool, &args).unwrap_or_else(|| tool.to_string());
        v.apply_event(&prepared("c1", tool, &summary));
        v.draw().unwrap();
        let (_, line) = row_above_input(&v);
        assert!(line.contains(expected), "{line}");
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: "c1".into(),
            name: tool.into(),
            summary,
            display: None,
        });
        v.draw().unwrap();
        let (_, line) = row_above_input(&v);
        assert!(line.contains(expected), "{line}");
        assert!(
            !line.contains(tool) && !line.contains('{') && !line.contains("PRIVATE"),
            "{line}"
        );
    }
}

#[test]
fn subagent_footer_falls_back_to_the_action_while_arguments_are_incomplete() {
    let mut v = TuiView::headless_for_test(100, 24);
    v.begin_turn();
    v.apply_event(&SessionEvent::ToolCallWriting {
        tool_index: 0,
        name: Some("spawn_agent".into()),
    });
    v.draw().unwrap();
    assert!(row_above_input(&v).1.contains("Starting agent…"));
    for summary in [
        "spawn_agent",
        r#"{"task_name":"unfinished"#,
        r#"{"message":"PRIVATE"}"#,
        r#"{"task_name":"bad\nname"}"#,
        r#"{"task_name":"build/tests"}"#,
        r#"{"task_name":"22222222-2222-4222-8222-222222222222"}"#,
    ] {
        v.apply_event(&prepared("spawn", "spawn_agent", summary));
        v.draw().unwrap();
        let (_, line) = row_above_input(&v);
        assert!(line.contains("Starting agent…"), "{line}");
        assert!(
            !line.contains(summary) && !line.contains("PRIVATE"),
            "{line}"
        );
    }
}

#[test]
fn live_tool_descriptions_are_not_prefixed_twice_in_any_agent_view() {
    for (name, summary, expected) in [
        ("bash", "Run the daemon.", "Run the daemon."),
        (
            "load_skill",
            "Skill review  loading",
            "Skill review loading",
        ),
        ("todo_write", "todos", "Updating todos…"),
    ] {
        let mut child = running_snapshot(AgentStatus::Running);
        child.activity_name = Some(name.into());
        child.activity_summary = Some(summary.into());
        let mut v = TuiView::headless_for_test(150, 24);
        push_parent_row(&mut v);
        v.apply_event(&SessionEvent::SubagentUpdated {
            snapshot: child.clone(),
        });
        v.draw().unwrap();
        let row = row_text(&v, "Agent ");
        let list = render_lines(ThemePreference::Oscura, &[child], 150);
        open_selected_row(&mut v, OPEN_AGENT);
        let header = row_text(&v, "aa11fd156033");
        for text in [&row, &list[0], &header] {
            assert!(text.contains(&format!("· {expected}")), "{text}");
        }
    }
}

#[test]
fn subagent_coordination_activity_shows_the_same_action_in_all_three_views() {
    let mut child = snapshot("worker", AgentStatus::Running);
    child.activity_name = Some("send_agent_message".into());
    child.activity_summary =
        Some(r#"{"target":"/root/worker/tests","mode":"steer","message":"PRIVATE"}"#.into());
    let mut v = TuiView::headless_for_test(140, 24);
    v.apply_event(&prepared("spawn", "spawn_agent", "spawn_agent"));
    v.apply_event(&finished(
        "spawn",
        "spawn_agent",
        true,
        &spawn_preview("worker", "running", "msg"),
    ));
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: child.clone(),
    });
    v.draw().unwrap();
    let parent = row_text(&v, "worker");
    let list = render_lines(ThemePreference::Oscura, std::slice::from_ref(&child), 140);
    v.open_live_subagent(child.canonical_path);
    v.draw().unwrap();
    let header = row_text(&v, "worker");
    for line in [&parent, &list[0], &header] {
        assert!(line.contains(r#"Sending message to "tests""#), "{line}");
        assert!(!line.contains('{') && !line.contains("PRIVATE"), "{line}");
    }
}

#[test]
fn subagent_compact_titles_keep_different_tasks_identifiable() {
    let mut v = TuiView::headless_for_test(22, 24);
    for (name, state) in [
        ("reviewer-tests", "completed"),
        ("reviewer-architecture", "interrupted"),
        ("reviewer-correctness", "errored"),
    ] {
        v.apply_event(&prepared(name, "spawn_agent", "spawn_agent"));
        v.apply_event(&finished(
            name,
            "spawn_agent",
            true,
            &spawn_preview(name, state, name),
        ));
    }
    v.draw().unwrap();
    for (tail, state) in [
        ("tests", "completed"),
        ("ure", "interrupted"),
        ("ness", "failed"),
    ] {
        let line = row_text(&v, state);
        assert!(line.contains(tail) && !line.contains("Agent"), "{line}");
    }
}

#[test]
fn subagent_short_failure_keeps_the_reason_accessible_when_clipped() {
    let target = "reviewer-architecture";
    let args = serde_json::json!({"target":target});
    let summary = tools::history_summary(Path::new("."), "interrupt_agent", &args).unwrap();
    let message = "No subagent with that id exists in this session.";
    let preview = serde_json::json!({"error":"not_found","message":message}).to_string();
    for width in [42, 68, 80] {
        let mut v = TuiView::headless_for_test(width, 24);
        v.apply_event(&prepared("agent", "spawn_agent", "spawn_agent"));
        v.apply_event(&finished(
            "agent",
            "spawn_agent",
            true,
            &spawn_preview(target, "running", "t1"),
        ));
        v.apply_event(&SessionEvent::SubagentUpdated {
            snapshot: snapshot(target, AgentStatus::Running),
        });
        v.apply_event(&prepared("int", "interrupt_agent", &summary));
        v.apply_event(&finished("int", "interrupt_agent", false, &preview));
        v.draw().unwrap();
        let line = row_text(&v, "failed");
        assert!(line.contains("ure") && line.contains("No sub"), "{line}");
        v.handle_crossterm(key_code(KeyCode::Tab));
        v.handle_crossterm(key_code(KeyCode::Enter));
        v.draw().unwrap();
        let area = v.geometry.transcript_area;
        let body = (area.y..area.bottom())
            .map(|y| buffer_row_in(&v, area, y))
            .filter(|s| s.contains('│'))
            .map(|s| s.trim().trim_start_matches('│').trim().to_string())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            body.contains(message),
            "{width}: {body}\n{}",
            buffer_text(&v)
        );
        assert!(row_text(&v, "running").contains("ure"));
        v.handle_crossterm(key_code(KeyCode::Enter));
        v.draw().unwrap();
        assert_eq!(row_text(&v, "failed"), line);
        assert!(!buffer_has(&v, "this session."));
    }
}

#[test]
fn subagent_short_failure_replays_and_expands_after_narrowing_the_terminal() {
    let message = "No such agent";
    let mut failure = ConversationItem::tool_result("send", message);
    if let ConversationItem::ToolResult(result) = &mut failure {
        result.ok = Some(false);
        result.outcome = Some(protocol::InvocationOutcome::Failed);
    }
    let mut v = TuiView::headless_for_test(120, 24);
    v.replace_items(&[
        ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                id: "send".into(),
                name: "send_agent_message".into(),
                arguments:
                    r#"{"target":"reviewer-architecture","mode":"queue","message":"PRIVATE"}"#
                        .into(),
            }],
        ),
        failure,
    ]);
    v.draw().unwrap();
    assert!(row_text(&v, "failed").contains(message));
    v.test_backend_mut().resize(22, 24);
    v.handle_crossterm(crossterm::event::Event::Resize(22, 24));
    v.draw().unwrap();
    let compact = row_text(&v, "failed");
    assert!(
        compact.contains("cture") && !compact.contains(message),
        "{compact}"
    );
    v.handle_crossterm(key_code(KeyCode::Tab));
    v.handle_crossterm(key_code(KeyCode::Enter));
    v.draw().unwrap();
    assert!(row_text(&v, message).contains('│'));
    assert!(!buffer_has(&v, "PRIVATE"));
}

#[test]
fn subagent_spinner_uses_ten_frames_and_freezes_on_persisted_completion() {
    let mut v = TuiView::headless_for_test(120, 24);
    let title = "reviewer-tests";
    let args = serde_json::json!({"task_name":title, "message":"PRIVATE-INSTRUCTIONS"});
    let summary = tools::history_summary(Path::new("."), "spawn_agent", &args).unwrap();
    assert!(!summary.contains("PRIVATE-INSTRUCTIONS"));
    v.apply_event(&prepared("c1", "spawn_agent", &summary));
    v.apply_event(&finished(
        "c1",
        "spawn_agent",
        true,
        r#"{"task_name":"/root/reviewer-tests"}"#,
    ));
    let mut child = snapshot("/root/reviewer-tests", AgentStatus::Running);
    child.task_line = Some("PRIVATE-INSTRUCTIONS".into());
    child.segment_started_at =
        Some((chrono::Utc::now() - chrono::Duration::seconds(121)).to_rfc3339());
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: child.clone(),
    });
    v.draw().unwrap();
    let mut icons = std::collections::HashSet::new();
    let start = v.agent_animation_epoch;
    for n in 0..10 {
        v.tick(start + Duration::from_millis(100 * n));
        let row = row_text(&v, title);
        assert!(
            row.contains(r#"Agent "reviewer-tests" running · 2m "#),
            "{row}"
        );
        icons.insert(row.trim_start().chars().next().unwrap());
    }
    assert_eq!(icons.len(), 10);
    child.status = AgentStatus::Completed;
    child.segment_elapsed_ms = Some(446_250);
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: child.clone(),
    });
    v.draw().unwrap();
    let done = row_text(&v, title);
    assert!(
        done.contains(r#"◈ Agent "reviewer-tests" completed · 7m 26s"#),
        "{done}"
    );
    assert!(!v.visible_running_agent);
    let mut replay = TuiView::headless_for_test(120, 24);
    replay.set_subagents(&[child]);
    replay.replace_items(&[
        ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                id: "c1".into(),
                name: "spawn_agent".into(),
                arguments: args.to_string(),
            }],
        ),
        ConversationItem::tool_result("c1", r#"{"task_name":"/root/reviewer-tests"}"#),
    ]);
    replay.draw().unwrap();
    assert_eq!(row_text(&replay, title), done);
}

#[test]
fn offscreen_selection_no_longer_activates_a_hidden_agent() {
    let mut v = TuiView::headless_for_test(80, 16);
    push_parent_row(&mut v);
    v.draw().unwrap();
    v.handle_crossterm(key_code(KeyCode::Tab));
    assert_eq!(selected_subagent(&v), Some(OPEN_AGENT));
    for i in 0..25 {
        v.echo_user(&format!("later {i}"));
    }
    v.draw().unwrap();
    v.handle_crossterm(key_code(KeyCode::End));
    v.draw().unwrap();
    assert!(!buffer_has(&v, "Enter open agent"));
    assert!(v.handle_crossterm(key_enter()).is_none());
    assert!(v.subagent_open_request().is_none());
}

#[test]
fn spawn_approval_and_denial_have_exactly_one_outcome() {
    for allowed in [true, false] {
        let mut v = TuiView::headless_for_test(100, 24);
        v.begin_turn();
        let name = "spawn_agent";
        v.apply_event(&prepared("c", name, "reviewer-tests"));
        v.set_permission_ask(Some((name, "reviewer-tests")));
        v.permission_resolved(allowed);
        v.apply_event(&finished(
            "c",
            name,
            allowed,
            if allowed {
                r#"{"task_name":"/root/reviewer-tests"}"#
            } else {
                "permission denied"
            },
        ));
        v.apply_event(&SessionEvent::TurnEnded {
            report: None,
            prompt_id: "p".into(),
            outcome: if allowed {
                TurnOutcome::Empty
            } else {
                TurnOutcome::PermissionDenied
            },
        });
        v.draw().unwrap();
        let text = buffer_text(&v);
        assert!(!text.contains("Spawn"), "{text}");
        assert!(!text.contains("spawn_agent"), "{text}");
        assert!(!text.contains("Subagent"), "{text}");
        if allowed {
            assert_eq!(
                text.matches(r#"Agent "reviewer-tests""#).count(),
                1,
                "{text}"
            );
            assert!(!text.contains("failed"), "{text}");
        } else {
            assert_eq!(
                text.matches(r#"Agent "reviewer-tests" failed"#).count(),
                1,
                "{text}"
            );
            assert!(text.contains("permission denied"), "{text}");
        }
    }
}

fn child_background_report() -> protocol::BackgroundTaskReport {
    serde_json::from_value(serde_json::json!({
        "owner_agent_path": OPEN_AGENT,
        "reason": "max_turns",
        "unresolved": [{"task_id":"b-check", "status":"running",
            "command_summary":"cargo test --token SECRET"}],
        "detached_running": [{"task_id":"b-service", "status":"running"}],
        "detached_finished": [{"task_id":"b-done", "status":"failed", "exit_code":7}]
    }))
    .unwrap()
}

fn assert_background_report_once(v: &TuiView) {
    let text = buffer_text(v);
    for expected in [
        "max_turns",
        "b-check",
        "cargo test",
        "b-service",
        "b-done",
        "exit 7",
    ] {
        assert_eq!(text.matches(expected).count(), 1, "{expected}: {text}");
    }
    assert!(!text.contains("SECRET"), "{text}");
}

#[test]
fn bg_contract_parent_report_survives_folded_reply_and_empty_turn_result_replay() {
    for body in ["", "HIDDEN-REPLY"] {
        let mut v = TuiView::headless_for_test(100, 30);
        push_parent_row(&mut v);
        let reply = SessionEvent::AgentMessageReceived {
            message_id: "msg-a".into(),
            sender_path: OPEN_AGENT.into(),
            background_tasks: Some(child_background_report()),
            body: body.into(),
            truncated: false,
            is_result: true,
        };
        v.apply_event(&reply);
        v.apply_event(&reply);
        v.draw().unwrap();
        assert_background_report_once(&v);
        assert!(!buffer_has(&v, "HIDDEN-REPLY"));

        let mut result = agent_message(OPEN_AGENT, AgentTurnStatus::Errored, body);
        let ConversationItem::AgentMessage(msg) = &mut result else {
            unreachable!()
        };
        msg.background_tasks = Some(child_background_report());
        v.replace_items(&[result.clone(), result]);
        v.apply_event(&reply);
        v.draw().unwrap();
        assert_background_report_once(&v);
        assert_eq!(buffer_text(&v).matches("Message from @").count(), 1);
        assert!(!buffer_has(&v, "HIDDEN-REPLY"));
    }
}

#[test]
fn bg_contract_child_reports_keep_one_redacted_failure_and_survive_disk_match() {
    let mut v = TuiView::headless_for_test(100, 30);
    v.set_subagents(&[running_snapshot(AgentStatus::Running)]);
    v.open_live_subagent(OPEN_AGENT.into());
    let failure = child_stream_event(SessionEvent::TurnEnded {
        prompt_id: "failed".into(),
        outcome: TurnOutcome::Error {
            message: CHILD_FAILURE.into(),
        },
        report: Some(Arc::new(child_background_report())),
    });
    v.apply_event(&failure);
    v.apply_event(&failure);
    v.draw().unwrap();
    assert_child_failures(&v, 1);
    assert_background_report_once(&v);

    let mut reopened = reloaded_child_at_stream_start(vec![
        ConversationItem::user("go"),
        ConversationItem::assistant("saved", vec![]),
    ]);
    reopened.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: "saved".into(),
    }));
    let completion = child_stream_event(SessionEvent::TurnEnded {
        prompt_id: "p-dup-live".into(),
        outcome: TurnOutcome::Completed {
            final_text: "saved".into(),
        },
        report: Some(Arc::new(child_background_report())),
    });
    reopened.apply_event(&completion);
    reopened.apply_event(&completion);
    reopened.draw().unwrap();
    open_selected_row(&mut reopened, OPEN_AGENT);
    assert_background_report_once(&reopened);
    assert_eq!(buffer_text(&reopened).matches("saved").count(), 1);
}

#[test]
fn offscreen_agent_replies_are_deduplicated_and_tab_reveals_markdown() {
    let mut v = TuiView::headless_for_test(80, 18);
    push_parent_row(&mut v);
    for i in 0..25 {
        v.echo_user(&format!("later prompt {i}"));
    }
    v.draw().unwrap();
    let reply = SessionEvent::AgentMessageReceived {
        background_tasks: None,
        message_id: "m".into(),
        sender_path: OPEN_AGENT.into(),
        body: "**Review result** and `example.txt`".into(),
        truncated: false,
        is_result: true,
    };
    v.apply_event(&reply);
    v.apply_event(&reply);
    v.set_running_tasks(&[tools::RunningTaskSnapshot {
        id: "build".into(),
        command: "cargo test".into(),
        started_at_ms: 0,
    }]);
    v.draw().unwrap();
    assert!(
        row_above_input(&v).1.contains("· 1 task"),
        "{}",
        buffer_text(&v)
    );
    assert!(
        buffer_row(&v, footer_row(&v)).contains("Tab view 1 agent reply"),
        "{}",
        buffer_text(&v)
    );
    assert!(v.follow);
    v.set_running_tasks(&[]);
    v.handle_crossterm(key_code(KeyCode::Tab));
    v.draw().unwrap();
    assert!(buffer_has(&v, "Message from"), "{}", buffer_text(&v));
    assert!(v.transcript.unseen_agent_replies.is_empty());
    v.handle_crossterm(key_enter());
    v.draw().unwrap();
    assert!(
        buffer_has(&v, "Review result and example.txt"),
        "{}",
        buffer_text(&v)
    );
    v.handle_crossterm(key_code(KeyCode::Down));
    v.draw().unwrap();
    assert!(buffer_has(&v, "Enter open agent"));
}

#[test]
fn discarded_or_failed_frame_keeps_unread_agent_replies() {
    let mut v = TuiView::headless_for_test(80, 18);
    push_parent_row(&mut v);
    for i in 0..25 {
        v.echo_user(&format!("later prompt {i}"));
    }
    v.draw().unwrap();
    v.apply_event(&SessionEvent::AgentMessageReceived {
        background_tasks: None,
        message_id: "m".into(),
        sender_path: OPEN_AGENT.into(),
        body: "Review result".into(),
        truncated: false,
        is_result: true,
    });
    let unread = v.transcript.unseen_agent_replies.clone();
    assert_eq!(unread.len(), 1);

    // A taller candidate would include the reply, but never reaches the screen.
    let tall = Rect::new(0, 0, 80, 150);
    v.draw_for_area(Instant::now(), None, tall).unwrap();
    assert_eq!(v.transcript.unseen_agent_replies, unread);
    v.draw().unwrap();
    assert!(!buffer_has(&v, "Message from"));
    assert!(buffer_has(&v, "Tab view 1 agent reply"));

    v.test_backend_mut().resize(tall.width, tall.height);
    match &mut v.terminal {
        TuiTerminal::Test(_, fail) => *fail = true,
        _ => unreachable!(),
    }
    assert!(v.draw().is_err());
    assert_eq!(v.transcript.unseen_agent_replies, unread);
    v.draw().unwrap();
    assert!(buffer_has(&v, "Message from"));
    assert!(v.transcript.unseen_agent_replies.is_empty());
    assert!(!buffer_has(&v, "Tab view 1 agent reply"));
}

#[test]
fn stale_unseen_agent_reply_id_is_pruned_on_tab() {
    let mut v = TuiView::headless_for_test(80, 18);
    push_parent_row(&mut v);
    v.echo_user("visible prompt");
    v.draw().unwrap();
    let mut other = crate::tui::transcript::TranscriptModel::default();
    for i in 0..10 {
        other.echo_user(&format!("other-{i}"), chrono::Local::now());
    }
    let stale_id = other.entries().last().expect("entry id").id();
    v.transcript.unseen_agent_replies.push(stale_id);
    v.handle_crossterm(key_code(KeyCode::Tab));
    assert!(v.transcript.unseen_agent_replies.is_empty());
    assert_eq!(v.focus, Focus::Scrollback);
    assert!(v.selection.is_some());
}

#[test]
fn subagent_reply_has_independent_fold_target_before_the_agent() {
    let mut v = TuiView::headless_for_test(120, 24);
    push_parent_row(&mut v);
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: running_snapshot(AgentStatus::Completed),
    });
    let reply = SessionEvent::AgentMessageReceived {
        background_tasks: None,
        message_id: "m1".into(),
        sender_path: OPEN_AGENT.into(),
        body: "Reply first line\nReply second line".into(),
        truncated: false,
        is_result: true,
    };
    v.apply_event(&reply);
    v.apply_event(&reply);
    v.draw().unwrap();
    let text = buffer_text(&v);
    assert_eq!(
        text.matches("› Message from @aa11fd156033").count(),
        1,
        "{text}"
    );
    assert!(!text.contains("Reply first line"));
    assert!(!text.contains("Enter expand"));
    assert!(find_row(&v, "Message from").unwrap() < find_row(&v, "Agent ").unwrap());
    v.handle_crossterm(key_code(KeyCode::Tab));
    v.handle_crossterm(key_code(KeyCode::Up));
    v.draw().unwrap();
    assert!(buffer_has(&v, "Message from @aa11fd156033 · Enter expand"));
    v.handle_crossterm(key_code(KeyCode::Enter));
    v.draw().unwrap();
    let text = buffer_text(&v);
    assert!(
        text.contains("⌄ Message from @aa11fd156033 · Enter collapse"),
        "{text}"
    );
    assert!(
        text.contains("Reply first line") && text.contains("Reply second line"),
        "{text}"
    );
    assert!(v.subagent_open_request().is_none());
    v.handle_crossterm(key_code(KeyCode::Enter));
    v.draw().unwrap();
    assert!(!buffer_has(&v, "Reply first line"));
    v.handle_crossterm(key_code(KeyCode::Down));
    v.handle_crossterm(key_code(KeyCode::Enter));
    assert_eq!(v.subagent_open_request(), Some(OPEN_AGENT));
}

#[test]
fn subagent_parallel_tasks_use_consecutive_rows_with_distinct_names() {
    let mut v = TuiView::headless_for_test(80, 24);
    let tasks = [
        "reviewer-correctness",
        "reviewer-tests",
        "reviewer-architecture",
    ];
    for name in tasks {
        v.apply_event(&prepared(name, "spawn_agent", "spawn_agent"));
    }
    for name in tasks.into_iter().rev() {
        v.apply_event(&finished(
            name,
            "spawn_agent",
            true,
            &spawn_preview(name, "running", name),
        ));
    }
    v.apply_event(&prepared("wait", "wait_agent", "{}"));
    v.draw().expect("draw");
    let first = find_row(&v, tasks[0]).unwrap();
    let icons: std::collections::HashSet<_> = tasks
        .iter()
        .map(|task| row_text(&v, task).trim_start().chars().next().unwrap())
        .collect();
    assert_eq!(
        icons.len(),
        tasks.len(),
        "parallel spinners should be staggered"
    );
    for (offset, task) in tasks.iter().enumerate() {
        assert_eq!(
            find_row(&v, task),
            Some(first + offset as u16),
            "{}",
            buffer_text(&v)
        );
        assert!(row_text(&v, task).contains(&format!(r#"Agent "{task}" running"#)));
    }
    assert_eq!(find_row(&v, "Waiting for agents"), Some(first + 3));
}

#[test]
fn subagent_failures_identify_the_task_and_cancelled_wait_is_not_a_failure() {
    let args = serde_json::json!({"task_name": "review--tests", "message": "PRIVATE-TASK"});
    let preview = r#"{"error":"invalid_arguments","message":"invalid agent path: invalid segment 'review--tests'; expected [a-z0-9_]+(-[a-z0-9_]+)*"}"#;
    let summary = tools::history_summary(Path::new("."), "spawn_agent", &args).unwrap();
    assert!(!summary.contains("PRIVATE-TASK"));
    let mut v = TuiView::headless_for_test(100, 24);
    v.apply_event(&prepared("spawn", "spawn_agent", &summary));
    v.apply_event(&finished("spawn", "spawn_agent", false, preview));
    v.apply_event(&prepared("wait", "wait_agent", "{}"));
    v.apply_event(&SessionEvent::tool_finished(
        "wait",
        "wait_agent",
        protocol::InvocationOutcome::Cancelled,
        "wait_agent",
        "cancelled",
        false,
        None,
    ));
    v.draw().expect("draw");
    let live = row_text(&v, "review--tests");
    assert!(
        live.contains(r#"◈ Agent "review--tests" failed · task name rejected"#),
        "{live}"
    );
    assert!(!buffer_has(&v, "Spawn"), "{}", buffer_text(&v));
    assert!(!buffer_has(&v, "spawn_agent"), "{}", buffer_text(&v));
    assert!(!buffer_has(&v, "Subagent"), "{}", buffer_text(&v));
    assert!(!buffer_has(&v, "invalid agent path"));
    assert!(v.transcript.entries().iter().any(|entry| matches!(
        entry,
        TranscriptEntry::SubagentFailure { detail, .. }
            if detail.contains("invalid segment 'review--tests'")
    )));
    assert!(row_text(&v, "Wait interrupted").contains("◆ Wait interrupted"));

    let mut failure = ConversationItem::tool_result("spawn", preview);
    let mut cancel = ConversationItem::tool_result("wait", "cancelled");
    if let ConversationItem::ToolResult(result) = &mut failure {
        result.ok = Some(false);
    }
    if let ConversationItem::ToolResult(result) = &mut cancel {
        result.outcome = Some(protocol::InvocationOutcome::Cancelled);
    }
    v.replace_items(&[
        ConversationItem::assistant(
            "",
            vec![
                protocol::ToolCall {
                    id: "spawn".into(),
                    name: "spawn_agent".into(),
                    arguments: args.to_string(),
                },
                protocol::ToolCall {
                    id: "wait".into(),
                    name: "wait_agent".into(),
                    arguments: "{}".into(),
                },
            ],
        ),
        failure,
        cancel,
    ]);
    v.draw().expect("draw");
    assert_eq!(row_text(&v, "review--tests"), live);
    assert!(!row_text(&v, "Wait interrupted").contains("failed"));

    for bad_name in ["ReviewerTests", "agent-123"] {
        let mut rejected = TuiView::headless_for_test(100, 24);
        let bad_args = serde_json::json!({"task_name": bad_name, "message": "PRIVATE-TASK"});
        let bad_summary = tools::history_summary(Path::new("."), "spawn_agent", &bad_args).unwrap();
        let bad_preview = format!(
            r#"{{"error":"invalid_arguments","message":"invalid agent path: rejected '{bad_name}'"}}"#
        );
        rejected.apply_event(&prepared("spawn", "spawn_agent", &bad_summary));
        rejected.apply_event(&finished("spawn", "spawn_agent", false, &bad_preview));
        rejected.draw().expect("draw");
        let row = row_text(&rejected, bad_name);
        assert!(
            row.contains(&format!(
                r#"◈ Agent "{bad_name}" failed · task name rejected"#
            )),
            "{row}"
        );
        assert!(
            !buffer_has(&rejected, "Spawn"),
            "{}",
            buffer_text(&rejected)
        );
        assert!(
            !buffer_has(&rejected, "spawn_agent"),
            "{}",
            buffer_text(&rejected)
        );
    }
}

#[test]
fn subagent_history_uses_task_names_and_never_times_a_restored_terminal_snapshot() {
    let mut child = snapshot("/root/reviewer_correctness", AgentStatus::Interrupted);
    child.resident = false;
    child.segment_started_at = Some("2026-12-07T02:41:03.369Z".into());
    child.task_line = Some("Please continue your review. ".repeat(8));
    let items = [
        ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                id: "spawn".into(),
                name: "spawn_agent".into(),
                arguments: r#"{"task_name":"reviewer_correctness","message":"Check changes"}"#
                    .into(),
            }],
        ),
        ConversationItem::tool_result("spawn", r#"{"task_name":"/root/reviewer_correctness"}"#),
    ];
    for snapshot_first in [true, false] {
        let mut v = TuiView::headless_for_test(160, 24);
        if snapshot_first {
            v.set_subagents(std::slice::from_ref(&child));
        }
        v.replace_items(&items);
        v.set_subagents(std::slice::from_ref(&child));
        v.apply_event(&SessionEvent::SubagentUpdated {
            snapshot: child.clone(),
        });
        v.draw().expect("draw");
        let row = row_text(&v, "reviewer_correctness");
        assert!(
            row.contains(r#"◇ Agent "reviewer_correctness" interrupted"#),
            "{row}"
        );
        assert!(!row.contains(" in ") && !row.contains("/root/"), "{row}");
        assert!(!row.contains("Please continue"), "{row}");
        assert!(v
            .transcript
            .entries()
            .iter()
            .any(|entry| matches!(entry, TranscriptEntry::SubagentRow { elapsed: None, .. })));
    }
}

#[test]
fn subagent_live_elapsed_freezes_at_completion_and_resets_on_restart() {
    let mut v = TuiView::headless_for_test(96, 24);
    push_parent_row(&mut v);
    let mut child = running_snapshot(AgentStatus::Running);
    let start = chrono::DateTime::parse_from_rfc3339("2026-12-07T02:41:03.369Z")
        .unwrap()
        .with_timezone(&chrono::Local);
    child.segment_started_at = Some(start.to_rfc3339());
    let update = |v: &mut TuiView, child: &AgentSnapshot, seconds| {
        v.transcript.apply_event(
            &SessionEvent::SubagentUpdated {
                snapshot: child.clone(),
            },
            start + chrono::Duration::seconds(seconds),
            Instant::now(),
        );
    };
    update(&mut v, &child, 0);
    child.status = AgentStatus::Completed;
    update(&mut v, &child, 125);
    update(&mut v, &child, 526_336);
    v.set_subagents(std::slice::from_ref(&child));
    v.draw().expect("draw");
    let row = row_text(&v, "aa11fd156033");
    assert!(row.contains("completed · 2m 05s"), "{row}");
    child.status = AgentStatus::Running;
    child.segment_started_at = Some((start + chrono::Duration::seconds(526_337)).to_rfc3339());
    update(&mut v, &child, 526_337);
    child.status = AgentStatus::Interrupted;
    update(&mut v, &child, 526_340);
    v.draw().expect("draw");
    let row = row_text(&v, "aa11fd156033");
    assert!(row.contains("interrupted · 3s"), "{row}");
}

#[test]
fn subagent_row_updates_in_place() {
    let mut v = TuiView::headless_for_test(120, 24);
    v.apply_event(&prepared("spawn-1", "spawn_agent", "spawn_agent"));
    v.apply_event(&SessionEvent::TextDelta {
        text: "PARENT-VISIBLE".into(),
    });
    v.apply_event(&finished(
        "spawn-1",
        "spawn_agent",
        true,
        &spawn_preview("/root/aa11", "running", "msg-1"),
    ));
    let mut child = snapshot("/root/aa11", AgentStatus::Running);
    child.task_line = Some("Inspect auth middleware".into());
    child.message = Some("CHILD-STREAM-BODY".into());
    child.activity_name = Some("read_file".into());
    child.activity_summary = Some("src/auth.rs".into());
    child.last_turn_id = Some("turn-1".into());
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: child.clone(),
    });
    v.apply_event(&SessionEvent::SubagentTranscript {
        written: None,
        source: None,
        generation: 0,
        agent_id: deterministic_uuid("/root/aa11"),
        correlation: AgentEventCorrelation {
            root_session_id: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1".into(),
            parent_session_id: Some("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1".into()),
            session_id: deterministic_uuid("/root/aa11"),
            agent_path: "/root/aa11".into(),
            turn_id: None,
            tool_call_id: None,
        },
        event: Box::new(SessionEvent::TextDelta {
            text: "CHILD-TRANSCRIPT-BODY".into(),
        }),
    });
    v.draw().expect("draw");
    let painted = buffer_text(&v);
    let row = row_text(&v, "Agent ");
    assert!(row.contains("· Read"), "{row}");
    assert!(row.contains("src/auth.rs"), "{row}");
    assert!(!painted.contains("CHILD-STREAM-BODY"), "{painted}");
    assert!(!painted.contains("CHILD-TRANSCRIPT-BODY"), "{painted}");
    assert!(!assistant_text(&v).contains("CHILD-STREAM-BODY"));
    let row_y = find_row_in(&v, v.geometry.transcript_area, "Agent ").expect("row");

    child.status = AgentStatus::Completed;
    child.segment_started_at = Some("2020-01-01T00:00:00.000Z".into());
    child.activity_name = None;
    child.activity_summary = None;
    child.message = Some("CHILD-STREAM-BODY".into());
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: child.clone(),
    });
    v.draw().expect("draw");
    let painted = buffer_text(&v);
    let row = row_text(&v, "Agent ");
    assert!(row.contains("completed ·"), "{row}");
    assert!(!row.contains("steer"), "{row}");
    assert!(!row.contains("· Read"), "{row}");
    assert_eq!(
        find_row_in(&v, v.geometry.transcript_area, "Agent "),
        Some(row_y),
        "completed row moved\n{painted}"
    );
    assert!(!painted.contains("/root/aa11"), "{painted}");

    v.apply_event(&prepared(
        "send-1",
        "send_agent_message",
        "send_agent_message",
    ));
    v.apply_event(&SessionEvent::TextDelta {
        text: "PARENT-AFTER-SEND".into(),
    });
    v.apply_event(&finished(
        "send-1",
        "send_agent_message",
        true,
        &serde_json::json!({ "message_id": "msg-2" }).to_string(),
    ));
    v.draw().expect("draw");
    let held = row_text(&v, "Agent ");
    assert!(
        held.contains(r#"Agent "aa11""#),
        "send success changed the task title\n{held}"
    );
    assert!(!held.contains("Add the missing tests"), "{held}");
    assert!(
        find_row(&v, "Agent ").unwrap() < find_row(&v, "PARENT-AFTER-SEND").unwrap(),
        "send placeholder stayed visible\n{}",
        buffer_text(&v)
    );
    let mut running = child.clone();
    running.status = AgentStatus::Running;
    running.task_line = Some("Add the missing tests".into());
    running.activity_name = Some("read_file".into());
    running.activity_summary = Some("src/auth.rs".into());
    running.last_turn_id = Some("turn-2".into());
    running.segment_started_at = Some("2026-10-12T00:00:00.000Z".into());
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: running.clone(),
    });
    v.draw().expect("draw");
    let painted = buffer_text(&v);
    let row = row_text(&v, "Agent ");
    assert!(row.contains("running"), "{row}");
    assert!(row.contains(r#"Agent "aa11""#), "{row}");
    assert!(!row.contains("Inspect auth middleware"), "{row}");
    assert!(!row.contains("second line"), "{row}");
    assert!(
        find_row(&v, "Agent ").unwrap() < find_row(&v, "PARENT-AFTER-SEND").unwrap(),
        "send slot fell to the end\n{painted}"
    );

    v.apply_event(&prepared(
        "send-2",
        "send_agent_message",
        "send_agent_message",
    ));
    v.apply_event(&finished(
        "send-2",
        "send_agent_message",
        true,
        &serde_json::json!({ "message_id": "msg-2" }).to_string(),
    ));
    v.apply_event(&SessionEvent::SubagentUpdated { snapshot: running });
    v.draw().expect("draw");
    let row = row_text(&v, "Agent ");
    assert!(row.contains(r#"Agent "aa11""#), "{row}");
    assert!(!row.contains("Also check logs"), "{row}");
    assert!(row.contains("· Read"), "{row}");
    assert!(row.contains("src/auth.rs"), "{row}");

    v.apply_event(&prepared(
        "int-1",
        "interrupt_agent",
        &serde_json::json!({ "target": "/root/aa11" }).to_string(),
    ));
    v.apply_event(&finished(
        "int-1",
        "interrupt_agent",
        true,
        &serde_json::json!({
            "target": "/root/aa11",
            "previous_status": "running",
            "status": "interrupted"
        })
        .to_string(),
    ));
    v.draw().expect("draw");
    let row = row_text(&v, "Agent ");
    assert!(
        row.contains("running"),
        "interrupt success must wait for the snapshot\n{row}"
    );
    let mut cancelled = snapshot("/root/aa11", AgentStatus::Shutdown);
    cancelled.task_line = Some("Add the missing tests".into());
    cancelled.segment_started_at = Some("2020-01-01T00:00:00.000Z".into());
    cancelled.last_turn_id = Some("turn-2".into());
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: cancelled,
    });
    v.draw().expect("draw");
    let row = row_text(&v, "Agent ");
    assert!(row.contains("shutdown ·"), "{row}");
    assert!(!row.contains("steer"), "{row}");
    assert!(!row.contains("· Read"), "{row}");

    let mut interrupted = snapshot("/root/aa11", AgentStatus::Interrupted);
    interrupted.task_line = Some("Add the missing tests".into());
    interrupted.segment_started_at = None;
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: interrupted,
    });
    v.draw().expect("draw");
    let row = row_text(&v, "Agent ");
    assert!(row.contains("interrupted"), "{row}");
    assert!(!row.contains(" in "), "{row}");
}

#[test]
fn subagent_row_keeps_task_name_when_the_task_line_is_blank() {
    let mut v = TuiView::headless_for_test(90, 24);
    v.apply_event(&prepared("spawn-1", "spawn_agent", "spawn_agent"));
    v.apply_event(&finished(
        "spawn-1",
        "spawn_agent",
        true,
        &spawn_preview("/root/aa11", "running", "msg-1"),
    ));
    let mut child = snapshot("/root/aa11", AgentStatus::Running);
    child.task_line = Some("Inspect auth middleware".into());
    child.segment_started_at = Some("2026-10-12T00:00:00.000Z".into());
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: child.clone(),
    });
    v.draw().expect("draw");
    assert!(
        row_text(&v, "Agent ").contains(r#"Agent "aa11""#),
        "{}",
        buffer_text(&v)
    );

    child.task_line = None;
    child.segment_started_at = Some("2026-10-12T00:00:01.000Z".into());
    v.apply_event(&SessionEvent::SubagentUpdated { snapshot: child });
    v.draw().expect("draw");
    let painted = buffer_text(&v);
    assert!(
        !painted.contains("Inspect auth middleware"),
        "blank task line kept the previous quote\n{painted}"
    );
    assert!(painted.contains("running"), "{painted}");
}

#[test]
fn subagent_row_activity_summary_uses_the_first_line() {
    let mut child = snapshot("/root/aa11", AgentStatus::Running);
    child.task_line = Some("Inspect auth middleware".into());
    child.activity_name = Some("bash".into());
    child.activity_summary = Some("list files\n$ ls -la".into());
    let lines = render_lines(ThemePreference::Oscura, std::slice::from_ref(&child), 100);
    assert_eq!(
        lines,
        vec![
            "/root/aa11  [default]  running  “Inspect auth middleware”  · Run list files  resident"
                .to_string()
        ]
    );
    assert!(!lines[0].contains('\n'));
    assert!(!lines[0].contains("$ ls"));
    assert_eq!(
        child.activity_summary.as_deref(),
        Some("list files\n$ ls -la"),
        "painting must not rewrite the snapshot"
    );

    let mut command_only = child.clone();
    command_only.activity_summary = Some("\n$ ls -la".into());
    let blank = render_lines(
        ThemePreference::Oscura,
        std::slice::from_ref(&command_only),
        100,
    );
    assert_eq!(
        blank,
        vec![
            "/root/aa11  [default]  running  “Inspect auth middleware”  · Run  resident"
                .to_string()
        ],
        "{blank:?}"
    );

    let mut v = TuiView::headless_for_test(100, 24);
    v.apply_event(&prepared("spawn-1", "spawn_agent", "spawn_agent"));
    v.apply_event(&finished(
        "spawn-1",
        "spawn_agent",
        true,
        &spawn_preview("/root/aa11", "running", "msg-1"),
    ));
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: child.clone(),
    });
    v.draw().expect("draw");
    let row = row_text(&v, "Agent ");
    assert!(row.contains("· Run list files"), "{row}");
    assert!(!row.contains("$ ls"), "{row}");
    let painted = buffer_text(&v);
    assert!(!painted.contains("$ ls"), "{painted}");
    assert_eq!(
        v.subagent_rows()[0].activity_summary.as_deref(),
        Some("list files\n$ ls -la")
    );
}

#[test]
fn subagent_row_wait_does_not_open() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.apply_event(&prepared("spawn-1", "spawn_agent", "spawn_agent"));
    v.apply_event(&finished(
        "spawn-1",
        "spawn_agent",
        true,
        &spawn_preview("/root/aa11", "running", "msg-1"),
    ));
    let mut spawned = snapshot("/root/aa11", AgentStatus::Running);
    spawned.task_line = Some("Inspect auth middleware".into());
    v.apply_event(&SessionEvent::SubagentUpdated { snapshot: spawned });
    v.apply_event(&prepared("wait-1", "wait_agent", "{}"));
    v.draw().expect("draw");
    let waiting = row_text(&v, "Waiting for agents");
    assert!(waiting.contains("◆ Waiting for agents"), "{waiting}");

    v.input.insert_str("parent next");
    let submitted = v.handle_crossterm(key_code(KeyCode::Enter));
    assert_eq!(
        submitted,
        Some(crate::ui::InputEvent::Line("parent next".into()))
    );
    assert_eq!(v.subagent_open_request(), None);

    v.draw().expect("draw");
    let quote_y = find_row_in(&v, v.geometry.transcript_area, "Agent ").expect("row");
    assert!(v.handle_crossterm(mouse_down(2, quote_y)).is_none());
    assert!(v.handle_crossterm(mouse_up(2, quote_y)).is_none());
    assert_eq!(v.focus, Focus::Scrollback);
    assert_eq!(v.subagent_open_request(), None, "first click opened");

    assert!(v.handle_crossterm(key_code(KeyCode::Tab)).is_none());
    assert_eq!(v.focus, Focus::Input);
    v.input.insert_str("still parent");
    let submitted = v.handle_crossterm(key_code(KeyCode::Enter));
    assert_eq!(
        submitted,
        Some(crate::ui::InputEvent::Line("still parent".into()))
    );
    assert_eq!(v.subagent_open_request(), None);

    assert!(v.handle_crossterm(key_code(KeyCode::Tab)).is_none());
    assert_eq!(v.focus, Focus::Scrollback);
    assert!(v.handle_crossterm(key_code(KeyCode::Left)).is_none());
    assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
    assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());
    assert_eq!(v.subagent_open_request(), None, "wait row opened a record");

    assert!(v.handle_crossterm(key_code(KeyCode::Up)).is_none());
    assert!(v.handle_crossterm(key_code(KeyCode::Left)).is_none());
    assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
    assert_eq!(v.subagent_open_request(), None, "arrows opened a record");
    assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());
    assert_eq!(v.subagent_open_request(), Some("/root/aa11"));

    v.subagent_open_request = None;
    v.draw().expect("draw");
    let quote_y = find_row_in(&v, v.geometry.transcript_area, "Agent ").expect("row");
    assert!(v.handle_crossterm(mouse_down(2, quote_y)).is_none());
    assert!(v.handle_crossterm(mouse_up(2, quote_y)).is_none());
    assert_eq!(v.subagent_open_request(), Some("/root/aa11"));
    // The next draw would open the child and cover the parent wait row.
    v.subagent_open_request = None;

    v.apply_event(&finished(
        "wait-1",
        "wait_agent",
        true,
        &serde_json::to_string(&tools::AgentWaitResult {
            message: "[/root/aa11 turn_result] turn t1 (completed)".into(),
            timed_out: false,
        })
        .unwrap(),
    ));
    v.draw().expect("draw");
    assert!(!buffer_has(&v, "Wait finished"));
    assert!(!buffer_has(&v, "Waiting for agents"));

    v.apply_event(&prepared("wait-2", "wait_agent", "{}"));
    v.apply_event(&finished(
        "wait-2",
        "wait_agent",
        true,
        &serde_json::to_string(&tools::AgentWaitResult {
            message: "Timed out after 10000 ms with no new agent activity.".into(),
            timed_out: true,
        })
        .unwrap(),
    ));
    v.draw().expect("draw");
    assert!(!buffer_has(&v, "Wait timed out"), "{}", buffer_text(&v));

    v.apply_event(&prepared("wait-3", "wait_agent", "{}"));
    v.apply_event(&finished(
        "wait-3",
        "wait_agent",
        true,
        &serde_json::to_string(&tools::AgentWaitResult {
            message: "Wait interrupted by new input.".into(),
            timed_out: false,
        })
        .unwrap(),
    ));
    v.draw().expect("draw");
    assert!(buffer_has(&v, "Wait interrupted"), "{}", buffer_text(&v));

    v.apply_event(&prepared("wait-4", "wait_agent", "{}"));
    v.apply_event(&finished(
        "wait-4",
        "wait_agent",
        true,
        &serde_json::to_string(&tools::AgentWaitResult {
            message: "Wait timeout clamped to minimum 10000 ms. Wait interrupted by new input."
                .into(),
            timed_out: false,
        })
        .unwrap(),
    ));
    v.draw().expect("draw");
    assert!(
        buffer_text(&v).matches("Wait interrupted").count() >= 2,
        "{}",
        buffer_text(&v)
    );
}

#[test]
fn subagent_row_list_adds_no_row() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.apply_event(&prepared("list-1", "list_agents", "{}"));
    v.apply_event(&SessionEvent::TextDelta {
        text: "AFTER-LIST".into(),
    });
    v.apply_event(&finished(
        "list-1",
        "list_agents",
        true,
        &serde_json::json!({ "agents": [], "truncated": false }).to_string(),
    ));
    v.draw().expect("draw");
    let painted = buffer_text(&v);
    assert!(painted.contains("AFTER-LIST"), "{painted}");
    assert!(!painted.contains("Subagent"), "{painted}");
    assert!(!painted.contains("list_agents"), "{painted}");
    assert!(!painted.contains("agent_id"), "{painted}");

    v.apply_event(&prepared("list-2", "list_agents", "{}"));
    v.apply_event(&finished(
        "list-2",
        "list_agents",
        false,
        &serde_json::json!({
            "error": "capacity_exceeded",
            "message": "The subagent limit has been reached."
        })
        .to_string(),
    ));
    v.draw().expect("draw");
    let painted = buffer_text(&v);
    assert!(painted.contains("◈ Agent failed"), "{painted}");
    assert!(
        painted.contains("The subagent limit has been reached."),
        "{painted}"
    );
    assert!(!painted.contains("capacity_exceeded"), "{painted}");
    assert!(!painted.contains("\"error\""), "{painted}");
    assert!(!painted.contains("List agents"), "{painted}");
    assert!(!painted.contains("list_agents"), "{painted}");
    assert!(!painted.contains("Subagent"), "{painted}");

    v.apply_event(&prepared(
        "send-1",
        "send_agent_message",
        "send_agent_message",
    ));
    v.apply_event(&finished(
        "send-1",
        "send_agent_message",
        false,
        &serde_json::json!({
            "error": "not_resumable",
            "message": "That subagent cannot be resumed."
        })
        .to_string(),
    ));
    v.draw().expect("draw");
    let painted = buffer_text(&v);
    assert!(painted.contains("not resumable"), "{painted}");
    assert!(
        !painted.contains("That subagent cannot be resumed."),
        "{painted}"
    );
    assert!(!painted.contains("not_resumable"), "{painted}");
    assert!(!painted.contains("send_agent_message"), "{painted}");
    assert!(!painted.contains("Message failed"), "{painted}");
    assert!(!painted.contains("List agents"), "{painted}");
    assert!(!painted.contains("Subagent"), "{painted}");
}

const OPEN_AGENT: &str = "/root/aa11fd156033";
const OPEN_AGENT_SID: &str = "22222222-2222-4222-8222-222222222222";

#[test]
fn live_subagent_steer_suffix_survives_activity_updates() {
    let mut v = TuiView::headless_for_test(120, 24);
    push_parent_row(&mut v);
    let mut child = running_snapshot(AgentStatus::Running);
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: child.clone(),
    });
    let args = serde_json::json!({
        "target": "aa11fd156033", "mode": "steer", "message": "Check logs too"
    });
    let summary = tools::history_summary(Path::new("."), "send_agent_message", &args)
        .unwrap_or_else(|| "send_agent_message".into());
    v.apply_event(&prepared("send-1", "send_agent_message", &summary));
    v.apply_event(&finished(
        "send-1",
        "send_agent_message",
        true,
        r#"{"accepted":true,"message_id":"message-2"}"#,
    ));
    v.draw().expect("draw");
    let row = row_text(&v, "Agent ");
    assert!(row.contains("· steer"), "{row}");
    assert!(!buffer_has(&v, "Check logs too"));

    child.activity_name = Some("read_file".into());
    child.activity_summary = Some("logs.txt".into());
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: child.clone(),
    });
    v.draw().expect("draw");
    let row = row_text(&v, "Agent ");
    assert!(row.contains("· Read logs.txt  · steer"), "{row}");

    child.status = AgentStatus::Completed;
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: child.clone(),
    });
    v.draw().expect("draw");
    let row = row_text(&v, "Agent ");
    assert!(!row.contains("· steer"), "{row}");

    child.status = AgentStatus::Running;
    child.last_turn_id = Some("turn-2".into());
    v.apply_event(&SessionEvent::SubagentUpdated { snapshot: child });
    v.draw().expect("draw");
    let row = row_text(&v, "Agent ");
    assert!(!row.contains("· steer"), "{row}");
}

#[test]
fn live_subagent_queue_suffix_follows_the_next_turn() {
    let mut v = TuiView::headless_for_test(120, 24);
    push_parent_row(&mut v);
    let mut child = running_snapshot(AgentStatus::Running);
    child.segment_started_at = Some("2026-10-12T00:00:00.000Z".into());
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: child.clone(),
    });
    let args = serde_json::json!({
        "target": OPEN_AGENT, "mode": "queue", "message": "Add regression tests"
    });
    let summary = tools::history_summary(Path::new("."), "send_agent_message", &args)
        .unwrap_or_else(|| "send_agent_message".into());
    v.apply_event(&prepared("send-1", "send_agent_message", &summary));
    v.apply_event(&finished(
        "send-1",
        "send_agent_message",
        true,
        r#"{"accepted":true,"message_id":"message-2"}"#,
    ));
    v.draw().expect("draw");
    let row = row_text(&v, "Agent ");
    assert!(row.contains("· queue"), "{row}");
    assert!(!buffer_has(&v, "Add regression tests"));

    child.status = AgentStatus::Completed;
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: child.clone(),
    });
    v.draw().expect("draw");
    let row = row_text(&v, "Agent ");
    assert!(!row.contains("· queue"), "{row}");

    child.status = AgentStatus::Running;
    child.task_line = Some("Add regression tests".into());
    child.segment_started_at = Some("2026-10-12T00:01:00.000Z".into());
    v.apply_event(&SessionEvent::SubagentUpdated { snapshot: child });
    v.draw().expect("draw");
    let row = row_text(&v, "Agent ");
    assert!(row.contains("· queue"), "{row}");
}

#[test]
fn live_subagent_idle_wake_keeps_suffix_across_the_start_snapshot() {
    for mode in ["steer", "queue"] {
        for snapshot_first in [false, true] {
            let mut v = TuiView::headless_for_test(120, 24);
            push_parent_row(&mut v);
            let mut child = running_snapshot(AgentStatus::Completed);
            child.segment_started_at = Some("2026-10-12T00:00:00.000Z".into());
            v.apply_event(&SessionEvent::SubagentUpdated {
                snapshot: child.clone(),
            });
            let args = serde_json::json!({
                "target": OPEN_AGENT, "mode": mode, "message": "Check the follow-up"
            });
            v.apply_event(&prepared("send-1", "send_agent_message", &args.to_string()));
            let receipt = finished(
                "send-1",
                "send_agent_message",
                true,
                r#"{"accepted":true,"message_id":"message-2"}"#,
            );
            if !snapshot_first {
                v.apply_event(&receipt);
                v.draw().expect("draw");
                let row = row_text(&v, "Agent ");
                assert!(row.contains("completed ·"), "{row}");
                assert!(!row.contains(&format!("· {mode}")), "{row}");
            }

            child.status = AgentStatus::Running;
            child.task_line = Some("Check the follow-up".into());
            v.apply_event(&SessionEvent::SubagentUpdated {
                snapshot: child.clone(),
            });
            if snapshot_first {
                v.apply_event(&receipt);
            }
            child.segment_started_at = Some("2026-10-12T00:01:00.000Z".into());
            v.apply_event(&SessionEvent::SubagentUpdated { snapshot: child });
            v.draw().expect("draw");
            let row = row_text(&v, "Agent ");
            assert!(row.contains(&format!("· {mode}")), "{row}");
        }
    }
}

#[test]
fn subagent_row_and_transcript_header_show_v2_statuses() {
    for (status, label) in [
        (AgentStatus::PendingInit, "starting"),
        (AgentStatus::Running, "running"),
        (AgentStatus::Running, "waiting for approval"),
        (AgentStatus::Completed, "completed"),
        (AgentStatus::Errored, "failed"),
        (AgentStatus::Interrupted, "interrupted"),
        (AgentStatus::Shutdown, "shutdown"),
    ] {
        let mut v = TuiView::headless_for_test(100, 24);
        push_parent_row(&mut v);
        let mut child = running_snapshot(status);
        child.waiting_for_approval = label == "waiting for approval";
        let overlay = subagents_overlay::render_lines(
            ThemePreference::Oscura,
            std::slice::from_ref(&child),
            120,
        );
        assert!(overlay[0].contains(label), "{overlay:?}");
        v.apply_event(&SessionEvent::SubagentUpdated { snapshot: child });
        v.draw().expect("draw");
        let row = row_text(&v, "Agent ");
        assert!(
            row.contains(&format!(r#"Agent "aa11fd156033" {label}"#)),
            "{row}"
        );

        let marker = match status {
            AgentStatus::PendingInit | AgentStatus::Interrupted => "◇",
            AgentStatus::Completed | AgentStatus::Errored | AgentStatus::Shutdown => "◈",
            AgentStatus::Running => "⠋",
        };
        let color = match status {
            AgentStatus::PendingInit | AgentStatus::Running => RUNNING,
            AgentStatus::Completed => ACCENT_SUCCESS,
            AgentStatus::Interrupted => MUTED,
            AgentStatus::Errored | AgentStatus::Shutdown => ACCENT_ERROR,
        };
        let area = v.geometry.transcript_area;
        let y = find_row_in(&v, area, "Agent ").unwrap();
        let cell = &v.test_backend().buffer()[(area.x, y)];
        if label == "waiting for approval" {
            assert_eq!(cell.symbol(), "◆");
        } else if status == AgentStatus::Running {
            assert!(crate::tui::turn_status::STATUS_SPINNER_FRAMES.contains(&cell.symbol()));
        } else {
            assert_eq!(cell.symbol(), marker);
        }
        assert_eq!(cell.fg, rgb(color));

        open_selected_row(&mut v, OPEN_AGENT);
        let header = row_text(&v, "aa11fd156033");
        assert!(header.contains(&format!("· {label}")), "{header}");
    }
}

fn running_snapshot(status: AgentStatus) -> AgentSnapshot {
    let mut child = snapshot(OPEN_AGENT, status);
    child.session_id = OPEN_AGENT_SID.into();
    child.task_line = Some("Inspect auth middleware".into());
    child.resident = true;
    child
}

fn push_parent_row(v: &mut TuiView) {
    v.apply_event(&prepared("spawn-1", "spawn_agent", "spawn_agent"));
    v.apply_event(&finished(
        "spawn-1",
        "spawn_agent",
        true,
        &spawn_preview(OPEN_AGENT, "pending_init", "msg-1"),
    ));
}

fn child_stream_event(event: SessionEvent) -> SessionEvent {
    SessionEvent::SubagentTranscript {
        written: None,
        source: None,
        generation: 0,
        agent_id: OPEN_AGENT_SID.into(),
        correlation: AgentEventCorrelation {
            root_session_id: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1".into(),
            parent_session_id: Some("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1".into()),
            session_id: OPEN_AGENT_SID.into(),
            agent_path: OPEN_AGENT.into(),
            turn_id: None,
            tool_call_id: None,
        },
        event: Box::new(event),
    }
}

fn push_live_child_stream(v: &mut TuiView) {
    v.apply_event(&child_stream_event(SessionEvent::PromptStarted {
        prompt_id: "child-prompt".into(),
        text: "CHILD-TASK".into(),
        skill_name: None,
    }));
    let mut filler = String::from("SCROLL-HEAD\n");
    for index in 0..80 {
        filler.push_str(&format!("filler-{index}\n"));
    }
    v.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: filler,
    }));
    v.apply_event(&child_stream_event(SessionEvent::ToolStarted {
        call_id: "read-1".into(),
        name: "read_file".into(),
        summary: "src/auth.rs".into(),
        display: None,
    }));
    v.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: "CHILD-BODY\nSCROLL-TAIL".into(),
    }));
}

fn selected_subagent(v: &TuiView) -> Option<&str> {
    let id = v.selection?.entry_id();
    v.transcript.entries().iter().find_map(|entry| match entry {
        TranscriptEntry::SubagentRow {
            id: entry_id,
            agent_id,
            ..
        } if *entry_id == id => Some(agent_id.as_str()),
        _ => None,
    })
}

fn open_selected_row(v: &mut TuiView, agent_id: &str) {
    assert!(v.handle_crossterm(key_code(KeyCode::Tab)).is_none());
    assert_eq!(v.focus, Focus::Scrollback);
    for _ in 0..8 {
        if selected_subagent(v) == Some(agent_id) {
            break;
        }
        assert!(v.handle_crossterm(key_code(KeyCode::Up)).is_none());
    }
    assert_eq!(selected_subagent(v), Some(agent_id), "{}", buffer_text(v));
    assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());
    v.draw().expect("draw");
}

#[test]
fn kitty_pink_keeps_the_subagent_target_in_place_of_the_bow() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_theme(ThemePreference::KittyPink);
    push_parent_row(&mut v);
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: running_snapshot(AgentStatus::Running),
    });
    push_live_child_stream(&mut v);
    v.draw().unwrap();
    assert!(buffer_row(&v, v.geometry.input_area.y).contains('🎀'));
    open_selected_row(&mut v, OPEN_AGENT);
    let top = buffer_row(&v, v.geometry.input_area.y);
    assert!(top.contains("Message @aa11fd156033"), "{top:?}");
    assert!(!top.contains('🎀'));
}

#[test]
fn root_history_retry_hint_and_shortcut_stay_in_the_root_view() {
    let mut v = TuiView::headless_for_test(100, 24);
    push_parent_row(&mut v);
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: running_snapshot(AgentStatus::Running),
    });
    push_live_child_stream(&mut v);
    v.set_history_notice(Some(crate::ui::HistoryNotice::Outdated(
        "History outdated".into(),
    )));
    v.draw().unwrap();
    assert!(buffer_has(&v, "F5 retry"));

    open_selected_row(&mut v, OPEN_AGENT);
    assert_eq!(v.active_subagent_path(), Some(OPEN_AGENT));
    assert!(buffer_has(&v, "Esc back"));
    assert!(!buffer_has(&v, "F5 retry"));
    assert!(v.handle_crossterm(key_code(KeyCode::F(5))).is_none());

    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(matches!(
        v.handle_crossterm(key_code(KeyCode::F(5))),
        Some(InputEvent::Line(line)) if line == "/rewind retry"
    ));
}

#[test]
fn child_task_activity_is_scoped_by_owner_and_outlives_the_agent_turn() {
    let mut v = TuiView::headless_for_test(66, 24);
    let child = running_snapshot(AgentStatus::Running);
    let grandchild = snapshot("/root/build/check", AgentStatus::Running);
    v.bind_rail_tasks(&child.root_session_id, 1);
    v.set_subagents(&[child.clone(), grandchild.clone()]);
    let event = |owner: &AgentSnapshot, started: bool| {
        let inner = if started {
            SessionEvent::TaskStarted {
                origin: tools::TaskOrigin::Background,
                detached: false,
                session_id: owner.session_id.clone(),
                task_id: "same-id".into(),
                tool_call_id: None,
                command: "sleep 30".into(),
                description: None,
                cwd: None,
                started_at_ms: 1,
                correlation: None,
            }
        } else {
            SessionEvent::TaskCompleted {
                session_id: owner.session_id.clone(),
                task_id: "same-id".into(),
                tool_call_id: None,
                label: "sleep".into(),
                duration_ms: 5,
                termination: tools::TerminationReason::Exited(0),
                output_drain_incomplete: false,
                cleanup_unconfirmed: false,
                log_availability: tools::LogAvailability::Available,
                summary: "done".into(),
                correlation: None,
            }
        };
        let mut wrapper = child_stream_event(inner);
        if let SessionEvent::SubagentTranscript {
            agent_id,
            correlation,
            ..
        } = &mut wrapper
        {
            *agent_id = owner.session_id.clone();
            correlation.session_id = owner.session_id.clone();
            correlation.agent_path = owner.canonical_path.clone();
            correlation.parent_session_id = Some(owner.parent_session_id.clone());
        }
        wrapper
    };
    v.set_running_tasks(&[tools::RunningTaskSnapshot {
        id: "same-id".into(),
        command: "root command".into(),
        started_at_ms: 1,
    }]);
    v.apply_event(&event(&child, true));
    v.apply_event(&event(&child, true));
    v.apply_event(&event(&grandchild, true));
    v.draw().unwrap();
    assert!(
        row_above_input(&v).1.contains("3 tasks"),
        "{}",
        v.test_backend()
    );
    v.set_running_tasks(&[]);
    let mut done = child.clone();
    done.status = AgentStatus::Completed;
    let mut nested_done = grandchild.clone();
    nested_done.status = AgentStatus::Completed;
    v.set_subagents(&[done, nested_done]);
    v.draw().unwrap();
    assert!(row_above_input(&v).1.contains("2 background tasks running"));
    assert!(!v.needs_running_task_poll());
    v.apply_event(&event(&child, false));
    v.apply_event(&event(&child, false));
    v.tick(Instant::now());
    assert!(row_above_input(&v).1.contains("1 background task running"));
    v.apply_event(&event(&grandchild, false));
    v.tick(Instant::now());
    assert!(!buffer_has(&v, "/tasks"));
    v.apply_event(&event(&child, true));
    v.bind_rail_tasks("different-root", 2);
    v.apply_event(&event(&child, true));
    v.draw().unwrap();
    assert!(!buffer_has(&v, "/tasks"));
}

#[test]
fn bg_p1_review_handoff_removes_old_task_from_rail() {
    let mut v = TuiView::headless_for_test(90, 24);
    let child = running_snapshot(AgentStatus::Running);
    v.bind_rail_tasks(&child.root_session_id, 1);
    v.set_subagents(std::slice::from_ref(&child));
    v.seed_child_tasks(HashSet::from([
        (OPEN_AGENT_SID.into(), "b-service".into()),
        ("sibling".into(), "b-service".into()),
    ]));
    let report = serde_json::from_value(serde_json::json!({
        "owner_agent_path":OPEN_AGENT,
        "handoffs":[{"commit_id":"handoff","previous_session_id":OPEN_AGENT_SID,
        "owner_session_id":child.root_session_id,"task":{"task_id":"b-service","status":"running"}}]
    }))
    .unwrap();
    v.apply_event(&child_stream_event(SessionEvent::TurnEnded {
        prompt_id: "end".into(),
        outcome: TurnOutcome::Completed {
            final_text: "ok".into(),
        },
        report: Some(Arc::new(report)),
    }));
    assert_eq!(
        v.child_tasks,
        HashSet::from([("sibling".into(), "b-service".into())])
    );
}

#[test]
fn child_task_activity_unload_clears_old_owner_even_after_fast_reload() {
    let mut v = TuiView::headless_for_test(90, 24);
    let mut child = running_snapshot(AgentStatus::Completed);
    let sibling = snapshot("sibling", AgentStatus::Completed);
    v.bind_rail_tasks(&child.root_session_id, 1);
    v.set_subagents(&[child.clone(), sibling.clone()]);
    v.seed_child_tasks(HashSet::from([
        (child.session_id.clone(), "one".into()),
        (sibling.session_id.clone(), "one".into()),
    ]));
    v.draw().unwrap();
    assert!(row_above_input(&v).1.contains("2 background tasks running"));
    // The owner stopped before its completion event was forwarded. By the
    // time the UI fetches snapshots, the same session is already resident.
    child.resident = false;
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: child.clone(),
    });
    child.resident = true;
    v.set_subagents(&[child.clone(), sibling]);
    v.draw().unwrap();
    assert!(row_above_input(&v).1.contains("1 background task running"));
    assert!(!v.child_tasks.iter().any(|(id, _)| id == &child.session_id));
    v.apply_event(&child_stream_event(SessionEvent::TaskStarted {
        origin: tools::TaskOrigin::Background,
        detached: false,
        session_id: child.session_id,
        task_id: "two".into(),
        tool_call_id: None,
        command: "cargo test".into(),
        description: None,
        cwd: None,
        started_at_ms: 2,
        correlation: None,
    }));
    v.draw().unwrap();
    assert!(row_above_input(&v).1.contains("2 background tasks running"));
}

#[test]
fn subagent_pending_hints_follow_the_command_enter_will_submit() {
    for (command, tab, local) in [
        (" /tasks", false, true),
        (" /help", false, true),
        ("/help \\ ", false, true),
        (" /agents", false, true),
        (" /subagents", false, true),
        (" /mcps", false, true),
        (" /mcp", false, true),
        (" /skills", false, true),
        ("/tasks", true, true),
        ("/copy last", false, true),
        (" /copy last", false, true),
        ("/changes", true, true),
        (" /changes", false, true),
        ("/review", false, false),
        ("/review", true, false),
        ("/skills review", false, false),
    ] {
        let mut v = TuiView::headless_for_test(120, 24);
        push_parent_row(&mut v);
        v.apply_event(&SessionEvent::SubagentUpdated {
            snapshot: running_snapshot(AgentStatus::PendingInit),
        });
        push_live_child_stream(&mut v);
        v.draw().unwrap();
        open_selected_row(&mut v, OPEN_AGENT);
        v.set_skill_slash_entries(&[SkillSlashEntry {
            command: "/review".into(),
            help: "Review changes".into(),
            tab: "/review ".into(),
        }]);
        for ch in command.chars() {
            v.handle_crossterm(key(ch));
        }
        if tab {
            v.handle_crossterm(key_code(KeyCode::Tab));
        }
        v.draw().unwrap();
        let footer = buffer_row(&v, footer_row(&v));
        assert_eq!(
            footer.contains("Enter run"),
            local,
            "{command} {tab} {footer}"
        );
        assert_eq!(
            footer.contains("starting"),
            !local,
            "{command} {tab} {footer}"
        );
        let draft = v.input_draft();
        let result = v.handle_crossterm(key_enter());
        assert_eq!(result.is_some(), local, "{command} {result:?}");
        match command.trim() {
            // Trimming this to a trailing backslash would start a continuation
            // in the root session and swallow the next command.
            "/help \\" => assert_eq!(result, Some(InputEvent::Line("/help".into()))),
            "/changes" => assert_eq!(result, Some(InputEvent::OpenChanges)),
            "/copy last" => assert!(matches!(
                result,
                Some(InputEvent::SubagentCopy {
                    last_only: true,
                    ..
                })
            )),
            // These commands are parsed again by the root session. Leading
            // whitespace there would turn the command into a regular prompt.
            cmd if local => assert_eq!(result, Some(InputEvent::Line(cmd.into()))),
            _ => {}
        }
        if !local {
            assert_eq!(v.input_draft(), draft);
        }
    }
}

#[test]
fn subagent_send_hint_tracks_readiness_and_preserves_local_commands() {
    let mut v = TuiView::headless_for_test(100, 24);
    push_parent_row(&mut v);
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: running_snapshot(AgentStatus::PendingInit),
    });
    push_live_child_stream(&mut v);
    v.draw().unwrap();
    open_selected_row(&mut v, OPEN_AGENT);
    v.set_input("hello");
    v.draw().unwrap();
    let footer = buffer_row(&v, footer_row(&v));
    assert!(
        !footer.contains("Enter send") && footer.contains("starting"),
        "{footer}"
    );
    assert!(v.handle_crossterm(key_enter()).is_none());
    assert_eq!(v.input.buffer(), "hello");
    v.set_input("/tasks");
    assert_eq!(
        v.submit_subagent_composer(),
        Some(InputEvent::Line("/tasks".into()))
    );
    v.set_input("hello");
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: running_snapshot(AgentStatus::Running),
    });
    v.draw().unwrap();
    assert!(buffer_row(&v, footer_row(&v)).contains("Enter send"));
    let mut stopped = running_snapshot(AgentStatus::Shutdown);
    stopped.resident = false;
    stopped.resumable = false;
    v.apply_event(&SessionEvent::SubagentUpdated { snapshot: stopped });
    v.draw().unwrap();
    assert!(!buffer_row(&v, footer_row(&v)).contains("Enter send"));
}

#[test]
fn subagent_transcript_opens_and_returns() {
    let mut v = TuiView::headless_for_test(100, 24);
    push_parent_row(&mut v);
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: running_snapshot(AgentStatus::PendingInit),
    });
    push_live_child_stream(&mut v);
    v.draw().expect("draw");
    let parent = buffer_text(&v);
    assert!(parent.contains(r#"◇ Agent "aa11fd156033""#), "{parent}");
    assert!(parent.contains("starting"), "{parent}");
    assert!(parent.contains(r#"Agent "aa11fd156033""#), "{parent}");
    assert!(!parent.contains("CHILD-BODY"), "{parent}");
    assert!(!parent.contains("CHILD-TASK"), "{parent}");
    assert!(!parent.contains("SCROLL-HEAD"), "{parent}");
    assert!(
        !parent.contains(OPEN_AGENT) && !parent.contains(OPEN_AGENT_SID),
        "{parent}"
    );
    assert!(!parent.contains("Pending"), "{parent}");

    open_selected_row(&mut v, OPEN_AGENT);
    assert_eq!(v.subagent_open_request(), None);
    let painted = buffer_text(&v);
    let header = row_text(&v, "aa11fd156033");
    assert!(header.contains("· starting"), "{header}");
    assert!(header.contains("fd156033"), "{header}");
    assert!(
        header.find("aa11fd156033").unwrap() < header.find("starting").unwrap(),
        "{header}"
    );
    assert!(!header.contains('“'), "{header}");
    assert!(!header.contains('"'), "{header}");
    assert!(!painted.contains("Pending"), "{painted}");
    assert!(painted.contains("CHILD-BODY"), "{painted}");
    assert!(painted.contains("SCROLL-TAIL"), "{painted}");
    assert!(painted.contains("Read"), "{painted}");
    assert!(painted.contains("auth.rs"), "{painted}");
    assert!(!painted.contains("SCROLL-HEAD"), "{painted}");
    assert!(!painted.contains("CHILD-TASK"), "{painted}");

    assert!(v.handle_crossterm(key_code(KeyCode::Home)).is_none());
    v.draw().expect("draw");
    let top = buffer_text(&v);
    assert!(top.contains("SCROLL-HEAD"), "{top}");
    assert!(top.contains("CHILD-TASK"), "{top}");
    assert!(!top.contains("SCROLL-TAIL"), "{top}");
    assert!(v.handle_crossterm(key_code(KeyCode::End)).is_none());
    v.draw().expect("draw");
    assert!(buffer_has(&v, "SCROLL-TAIL"), "{}", buffer_text(&v));

    let ctrl_c = v.handle_crossterm(crate::tui::test_support::key_mod(
        KeyCode::Char('c'),
        crossterm::event::KeyModifiers::CONTROL,
    ));
    assert_eq!(
        ctrl_c, None,
        "Ctrl+C on pending_init child must not cancel root"
    );
    v.draw().expect("draw");
    assert!(buffer_has(&v, "SCROLL-TAIL"), "{}", buffer_text(&v));

    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: running_snapshot(AgentStatus::Running),
    });
    assert!(v.handle_crossterm(key_code(KeyCode::Char('p'))).is_none());
    assert_eq!(v.focus, Focus::Input);
    assert_eq!(v.input.buffer(), "p");
    v.input.insert_str("arent next");
    let submitted = v.handle_crossterm(key_code(KeyCode::Enter));
    let draft_generation = match submitted {
        Some(crate::ui::InputEvent::SubagentSubmit {
            ref session_id,
            ref agent_path,
            draft_generation,
            ref submission,
            ..
        }) if session_id == OPEN_AGENT_SID
            && agent_path == OPEN_AGENT
            && submission.text == "parent next" =>
        {
            draft_generation
        }
        other => panic!("expected SubagentSubmit, got {other:?}"),
    };
    v.subagent_submit_settled(OPEN_AGENT_SID, draft_generation, Ok(()));
    v.draw().expect("draw");
    let painted = buffer_text(&v);
    assert!(painted.contains("SCROLL-TAIL"), "{painted}");
    assert!(!painted.contains("parent next"), "{painted}");

    v.set_permission_ask(Some(("read_file", "allow child read")));
    v.draw().expect("draw");
    assert!(buffer_has(&v, "allow child read"), "{}", buffer_text(&v));
    v.permission_resolved(true);
    v.draw().expect("draw");
    let painted = buffer_text(&v);
    assert!(!painted.contains("allow child read"), "{painted}");
    assert!(painted.contains("Inspect auth middleware"), "{painted}");
    assert!(painted.contains("SCROLL-TAIL"), "{painted}");

    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    v.draw().expect("draw");
    assert_eq!(v.focus, Focus::Scrollback);
    assert_eq!(selected_subagent(&v), Some(OPEN_AGENT));
    let parent = buffer_text(&v);
    assert!(parent.contains(r#"Agent "aa11fd156033""#), "{parent}");
    assert!(!parent.contains("SCROLL-TAIL"), "{parent}");
    assert!(!parent.contains("CHILD-BODY"), "{parent}");
    assert!(
        !parent.contains(OPEN_AGENT) && !parent.contains(OPEN_AGENT_SID),
        "{parent}"
    );

    v.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
    assert!(v.overlays.subagents.is_some());
    assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());
    assert!(v.overlays.subagents.is_none());
    v.draw().expect("draw");
    let painted = buffer_text(&v);
    assert!(painted.contains("· running"), "{painted}");
    assert!(painted.contains("SCROLL-TAIL"), "{painted}");
    assert!(!painted.contains("No subagents"), "{painted}");

    let mut narrow = TuiView::headless_for_test(24, 24);
    push_parent_row(&mut narrow);
    narrow.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: running_snapshot(AgentStatus::Running),
    });
    open_selected_row(&mut narrow, OPEN_AGENT);
    let painted = buffer_text(&narrow);
    assert!(painted.contains("running"), "{painted}");
    assert!(painted.contains('·'), "{painted}");
    assert!(!painted.contains("middleware"), "{painted}");
    assert!(painted.contains("aa11fd156033"), "{painted}");
}

#[test]
fn subagent_transcript_keeps_prompt_before_first_resident_snapshot() {
    let mut v = TuiView::headless_for_test(80, 24);
    push_parent_row(&mut v);

    let mut pending = running_snapshot(AgentStatus::PendingInit);
    pending.resident = false;
    pending.task_line = Some("Inspect auth middleware".into());
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: pending.clone(),
    });
    v.set_subagents(std::slice::from_ref(&pending));
    v.apply_event(&child_stream_event(SessionEvent::PromptStarted {
        prompt_id: "child-prompt".into(),
        text: "USER-TASK".into(),
        skill_name: None,
    }));

    let mut resident = running_snapshot(AgentStatus::Running);
    resident.resident = true;
    resident.task_line = Some("Inspect auth middleware".into());
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: resident.clone(),
    });
    v.set_subagents(std::slice::from_ref(&resident));

    open_selected_row(&mut v, OPEN_AGENT);
    let painted = buffer_text(&v);
    assert!(
        painted.contains("USER-TASK"),
        "prompt dropped before the first resident snapshot\n{painted}"
    );

    v.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: "LIVE-DELTA".into(),
    }));
    v.draw().expect("draw");
    let painted = buffer_text(&v);
    assert!(painted.contains("USER-TASK"), "{painted}");
    assert!(painted.contains("LIVE-DELTA"), "{painted}");
}

#[test]
fn subagent_transcript_keeps_parent_composer_keys() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.input.remember("earlier parent".into());
    push_parent_row(&mut v);
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: running_snapshot(AgentStatus::Running),
    });
    push_live_child_stream(&mut v);
    open_selected_row(&mut v, OPEN_AGENT);
    assert!(buffer_has(&v, "SCROLL-TAIL"), "{}", buffer_text(&v));
    assert_eq!(v.focus, Focus::Scrollback);

    assert!(v.handle_crossterm(key_code(KeyCode::Home)).is_none());
    v.draw().expect("draw");
    assert!(buffer_has(&v, "SCROLL-HEAD"), "{}", buffer_text(&v));
    assert!(!buffer_has(&v, "SCROLL-TAIL"), "{}", buffer_text(&v));
    assert!(v.handle_crossterm(key_code(KeyCode::End)).is_none());
    v.draw().expect("draw");
    assert!(buffer_has(&v, "SCROLL-TAIL"), "{}", buffer_text(&v));
    assert!(!buffer_has(&v, "SCROLL-HEAD"), "{}", buffer_text(&v));

    assert!(v.handle_crossterm(key_code(KeyCode::Char('d'))).is_none());
    assert_eq!(v.focus, Focus::Input);
    assert_eq!(v.input.buffer(), "d");
    assert!(v.handle_crossterm(key_code(KeyCode::Up)).is_none());
    assert_eq!(v.input.buffer(), "earlier parent");
    assert_eq!(v.focus, Focus::Input);
    v.draw().expect("draw");
    assert!(
        buffer_has(&v, "SCROLL-TAIL"),
        "composer Up scrolled the child\n{}",
        buffer_text(&v)
    );
    assert!(!buffer_has(&v, "SCROLL-HEAD"), "{}", buffer_text(&v));

    let end = v.input.cursor();
    assert!(end > 0);
    assert!(v.handle_crossterm(key_code(KeyCode::Home)).is_none());
    assert_eq!(v.input.cursor(), 0);
    assert!(v.handle_crossterm(key_code(KeyCode::End)).is_none());
    assert_eq!(v.input.cursor(), end);
    v.draw().expect("draw");
    assert!(buffer_has(&v, "SCROLL-TAIL"), "{}", buffer_text(&v));

    let before_slash_area = v.geometry.transcript_area;
    let before_slash_top = buffer_row(&v, before_slash_area.y + 1);
    v.input.clear();
    assert!(v.handle_crossterm(key_code(KeyCode::Char('/'))).is_none());
    assert!(v.slash_card_open());
    let first = v
        .input
        .selected_slash()
        .expect("slash")
        .command()
        .to_string();
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    let second = v
        .input
        .selected_slash()
        .expect("slash")
        .command()
        .to_string();
    assert_ne!(first, second, "slash Down did not move the card");
    assert!(v.handle_crossterm(key_code(KeyCode::Up)).is_none());
    assert_eq!(
        v.input.selected_slash().expect("slash").command(),
        first.as_str()
    );
    v.draw().expect("draw");
    assert_eq!(v.geometry.transcript_area, before_slash_area);
    assert_eq!(
        buffer_row(&v, before_slash_area.y + 1),
        before_slash_top,
        "slash Up/Down scrolled the child"
    );

    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(!v.slash_card_open());
    v.draw().expect("draw");
    assert!(buffer_has(&v, "SCROLL-TAIL"), "{}", buffer_text(&v));
    assert!(
        buffer_has(&v, "Inspect auth middleware"),
        "slash Esc closed the child view\n{}",
        buffer_text(&v)
    );

    v.stub_mention_listing(vec!["src/a.rs".into(), "src/b.rs".into()], false);
    v.input.clear();
    assert!(v.handle_crossterm(key_code(KeyCode::Char('@'))).is_none());
    assert!(v.mention_card_open(), "{}", v.input.buffer());
    assert_eq!(v.input.mention_index(2), 0);
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert_eq!(v.input.mention_index(2), 1);
    assert!(v.handle_crossterm(key_code(KeyCode::Up)).is_none());
    assert_eq!(v.input.mention_index(2), 0);

    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(!v.mention_card_open());
    assert!(v.handle_crossterm(key_code(KeyCode::Tab)).is_none());
    assert_eq!(v.focus, Focus::Scrollback);
    assert!(v.handle_crossterm(key_code(KeyCode::Home)).is_none());
    v.draw().expect("draw");
    assert!(buffer_has(&v, "SCROLL-HEAD"), "{}", buffer_text(&v));
    assert!(!buffer_has(&v, "SCROLL-TAIL"), "{}", buffer_text(&v));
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
            header_values: Default::default(),
            command_cwd: None,
            query_params: Vec::new(),
            model: "startup-model".into(),
            context_window: 32_000,
            max_completion_tokens: 1_024,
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
    let definition = agent::PromptProfile::default();
    let route = route();
    let role = shell::default_child_role();
    PersistedChildConfig {
        version: AGENT_RECORD_VERSION,
        cwd: cwd.to_path_buf(),
        definition: PersistedAgentDefinition::from_prompt_profile(&definition),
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
        role_name: role.name,
        role_instructions: role.instructions,
        effective_tool_scope: tools::ToolScope::All,
        tools_config: tools::ToolsConfig::default(),
        can_delegate: role.can_delegate,
        can_background_bash: role.can_background_bash,
        fork_turns: tools::ForkTurns::None,
        output: None,
        fork_surface_path: None,
        wait_bounds: tools::WaitBounds::default(),
        max_resident_subagents: shell::DEFAULT_MAX_RESIDENT_SUBAGENTS,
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
        accepted_to: None,
        client_submission: None,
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
    let child_sid = "11111111-1111-4111-8111-111111111111";
    let child_path = store.directory().join(format!("{child_sid}.jsonl"));
    std::fs::write(&child_path, "").unwrap();
    let mut snap = snapshot("/root/aa11", AgentStatus::Completed);
    snap.session_id = child_sid.into();
    snap.resident = false;
    snap.resumable = false;
    snap.message = Some("from manager".into());
    snap.segment_elapsed_ms = Some(446_123);
    snap.session_path = Some(child_path.display().to_string());
    let record = AgentRecord {
        history_only: false,
        version: AGENT_RECORD_VERSION,
        root_session_id: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1".into(),
        session_id: child_sid.into(),
        parent_session_id: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1".into(),
        canonical_path: "/root/aa11".into(),
        task_name: "aa11".into(),
        role_name: shell::default_child_role().name,
        fork_turns: ForkTurns::None,
        last_turn_id: snap.last_turn_id.clone(),
        turn_effects: Vec::new(),
        status: AgentStatus::Completed,
        resumable: false,
        reload_failure: None,
        creation_config: seed_config(dir.path()),
        snapshot: snap,
        created_at: "2026-10-08T00:00:00Z".into(),
        updated_at: "2026-10-08T00:00:00Z".into(),
        last_used_seq: 0,
        persist_seq: 0,
        uninitialized_tombstone: false,
        undelivered_result_reason: None,
        last_turn_full_message: None,
        last_turn_background_report: None,
        last_turn_full_truncated: false,
    };
    store.write_record(&record).unwrap();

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
    drop(_cmd_rx);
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
    let mut reload_rx = None;
    let mut delete_rx = None;
    let mut pending_model_switch = None;
    let mut route_input_queue = std::collections::VecDeque::new();
    let mut replaying_route_inputs = false;
    let mut route_input_replay_cancelled = false;
    let mut pending_line = None;
    let mut pending_rewind = None;
    let mut after_cancel = crate::session_ui::AfterCancel::None;
    let mut view = TuiView::headless_for_test(80, 24);
    view.set_subagents(&[snapshot(
        "/root/cached-not-from-manager",
        AgentStatus::Running,
    )]);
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
        &mut reload_rx,
        &mut delete_rx,
        &mut pending_model_switch,
        &mut route_input_queue,
        &mut replaying_route_inputs,
        &mut route_input_replay_cancelled,
        &mut pending_line,
        &mut pending_rewind,
        &mut after_cancel,
        &mut view,
        prepared,
        None,
    )
    .await;

    let mut manager = handle.agent_snapshots().await.expect("snapshots");
    manager.retain(|row| row.canonical_path != "/root");
    assert!(
        manager.iter().any(|row| row.canonical_path == "/root/aa11"),
        "{manager:?}"
    );
    assert_eq!(view.subagent_rows(), manager.as_slice());
    assert!(view.subagent_rows().iter().any(|row| {
        row.canonical_path == "/root/aa11"
            && row.message.as_deref() == Some("from manager")
            && row.segment_elapsed_ms == Some(446_123)
    }));
    assert!(view
        .subagent_rows()
        .iter()
        .all(|row| row.canonical_path != "/root/cached-not-from-manager"));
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
    let control = handle.agent_control().expect("control");
    let spawned = control
        .spawn_agent(
            "child",
            "child task".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "call-1",
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("spawn");
    let child_sid = handle
        .agent_snapshots()
        .await
        .expect("snapshots")
        .into_iter()
        .find(|row| row.canonical_path == spawned.task_name)
        .expect("child snapshot")
        .session_id;
    let path = handle.session_path();
    let meta = shell::SubagentStore::open(&path)
        .expect("store")
        .directory()
        .join(format!("{child_sid}.meta.json"));
    assert!(meta.exists(), "missing {meta:?}");
    let mut view = TuiView::headless_for_test(80, 24);
    let mut delete_rx = None;
    confirm_delete(&handle, &mut delete_rx, &mut view).await;
    let err = delete_rx
        .expect("delete task started")
        .await
        .expect("delete reply")
        .expect_err("delete must fail when child shutdown fails");
    assert!(
        !err.actor_exited,
        "root actor must remain alive on descendant failure"
    );
    assert!(path.exists(), "parent artifact deleted");
    assert!(meta.exists(), "child record deleted");
    assert!(err.message.contains(&spawned.task_name), "{}", err.message);
    assert!(!err.message.contains("sk-"), "{}", err.message);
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
    let control = handle.agent_control().expect("control");
    let spawned = control
        .spawn_agent(
            "child",
            "child task".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "call-1",
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("spawn");
    let child_sid = handle
        .agent_snapshots()
        .await
        .expect("snapshots")
        .into_iter()
        .find(|row| row.canonical_path == spawned.task_name)
        .expect("child snapshot")
        .session_id;
    let path = handle.session_path();
    let meta = shell::SubagentStore::open(&path)
        .expect("store")
        .directory()
        .join(format!("{child_sid}.meta.json"));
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
    let control = handle.agent_control().expect("control");
    control
        .spawn_agent(
            "child",
            "child task".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "call-1",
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_transcript_replays_file() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir
        .path()
        .join("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1.jsonl");
    write_parent(&path, Some("resumed parent"));
    let store = shell::SubagentStore::open(&path).expect("store");
    let transcript_path = store.directory().join(format!("{OPEN_AGENT_SID}.jsonl"));
    let user = ConversationItem::user("FILE-REPLAY");
    let assistant = ConversationItem::assistant(
        "FILE-ASSIST",
        vec![protocol::ToolCall {
            id: "call-read".into(),
            name: "read_file".into(),
            arguments: "{\"file_path\":\"src/auth.rs\"}".into(),
        }],
    );
    let body = format!(
        "{}\n{}\n{}\n",
        "{\"schema_version\":2}",
        serde_json::to_string(&user).unwrap(),
        serde_json::to_string(&assistant).unwrap(),
    );
    std::fs::write(&transcript_path, body).expect("jsonl");
    assert!(
        store.directory().starts_with(dir.path().join("subagents")),
        "replay file must live under the subagent store"
    );
    let mut snap = snapshot(OPEN_AGENT, AgentStatus::Completed);
    snap.session_id = OPEN_AGENT_SID.into();
    snap.resident = false;
    snap.resumable = false;
    snap.task_line = Some("Inspect auth middleware".into());
    snap.session_path = Some(transcript_path.display().to_string());
    let record = AgentRecord {
        history_only: false,
        version: AGENT_RECORD_VERSION,
        root_session_id: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1".into(),
        session_id: OPEN_AGENT_SID.into(),
        parent_session_id: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1".into(),
        canonical_path: OPEN_AGENT.into(),
        task_name: "aa11fd156033".into(),
        role_name: shell::default_child_role().name,
        fork_turns: ForkTurns::None,
        last_turn_id: snap.last_turn_id.clone(),
        turn_effects: Vec::new(),
        status: AgentStatus::Completed,
        resumable: false,
        reload_failure: None,
        creation_config: seed_config(dir.path()),
        snapshot: snap,
        created_at: "2026-10-12T00:00:00Z".into(),
        updated_at: "2026-10-12T00:00:00Z".into(),
        last_used_seq: 0,
        persist_seq: 0,
        uninitialized_tombstone: false,
        undelivered_result_reason: None,
        last_turn_full_message: None,
        last_turn_background_report: Some(child_background_report()),
        last_turn_full_truncated: false,
    };
    store.write_record(&record).unwrap();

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
    let handle = AgentHost::new_session_with_max_turns(
        dir.path().to_path_buf(),
        sampler,
        Arc::new(tools::AtomicPermission::deny_by_default()),
        Some(path),
        None,
        wiring,
    )
    .await
    .expect("parent");
    let control = handle.agent_control().expect("control");
    let loaded = control.read_transcript(OPEN_AGENT).expect("file replay");
    assert!(
        loaded.iter().any(|item| {
            matches!(item, ConversationItem::User(user) if user.content == "FILE-REPLAY")
        }),
        "{loaded:?}"
    );

    assert!(control
        .last_turn_background_report(OPEN_AGENT, OPEN_AGENT_SID, "turn-1")
        .is_some());
    // A parent follow-up can reload the child before the user opens it.
    // Neither direct entry nor upgrading an open frozen view may lose T1.
    let original = std::fs::read(&transcript_path).unwrap();
    for (upgrade, persisted) in [(false, false), (false, true), (true, true)] {
        std::fs::write(&transcript_path, &original).unwrap();
        let mut live = TuiView::headless_for_test(100, 36);
        live.bind_subagent_reader(Some(Arc::clone(&control)));
        let mut unloaded = running_snapshot(AgentStatus::Completed);
        unloaded.resident = false;
        live.set_subagents(&[unloaded]);
        if upgrade {
            live.subagent_open_request = Some(OPEN_AGENT.into());
            live.draw().unwrap();
            assert_background_report_once(&live);
        }
        if persisted {
            let mut disk = original.clone();
            disk.extend(serde_json::to_vec(&ConversationItem::user("FOLLOWUP")).unwrap());
            disk.push(b'\n');
            std::fs::write(&transcript_path, disk).unwrap();
        }
        let mut running = running_snapshot(AgentStatus::Running);
        running.active_turn_id = Some("turn-2".into());
        live.apply_event(&SessionEvent::SubagentUpdated { snapshot: running });
        live.apply_event(&child_stream_event(SessionEvent::PromptStarted {
            prompt_id: "turn-2".into(),
            text: "FOLLOWUP".into(),
            skill_name: None,
        }));
        if upgrade {
            live.upgrade_replayed_subagent_view_to_live(OPEN_AGENT_SID, OPEN_AGENT);
        } else {
            live.subagent_open_request = Some(OPEN_AGENT.into());
        }
        live.draw().unwrap();
        assert_background_report_once(&live);
        let screen = buffer_text(&live);
        assert_eq!(screen.matches("FILE-ASSIST").count(), 1, "{screen}");
        assert_eq!(screen.matches("FOLLOWUP").count(), 1, "{screen}");
        assert!(
            screen.find("b-service").unwrap() < screen.find("FOLLOWUP").unwrap(),
            "{screen}"
        );
    }

    std::fs::write(&transcript_path, original).unwrap();
    // Freeze a failed live view, then upgrade it without closing it first.
    let mut frozen = TuiView::headless_for_test(100, 36);
    frozen.bind_subagent_reader(Some(Arc::clone(&control)));
    frozen.set_subagents(&[running_snapshot(AgentStatus::Running)]);
    frozen.open_live_subagent(OPEN_AGENT.into());
    frozen.apply_event(&child_stream_event(SessionEvent::TurnEnded {
        prompt_id: "turn-1".into(),
        outcome: TurnOutcome::Error {
            message: "Verification failed".into(),
        },
        report: Some(Arc::new(child_background_report())),
    }));
    let mut unloaded = running_snapshot(AgentStatus::Errored);
    unloaded.resident = false;
    frozen.apply_event(&SessionEvent::SubagentUpdated { snapshot: unloaded });
    frozen.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: running_snapshot(AgentStatus::Running),
    });
    frozen.upgrade_replayed_subagent_view_to_live(OPEN_AGENT_SID, OPEN_AGENT);
    frozen.draw().unwrap();
    assert_background_report_once(&frozen);
    assert_eq!(
        buffer_text(&frozen).matches("Verification failed").count(),
        1
    );

    // A cold file view has no child stream or prior in-memory mirror. An
    // error diagnostic must coexist with the independent host report.
    let mut cold = TuiView::headless_for_test(100, 36);
    cold.bind_subagent_reader(Some(Arc::clone(&control)));
    let mut failed = running_snapshot(AgentStatus::Errored);
    failed.resident = false;
    failed.message = Some("Verification failed".into());
    cold.set_subagents(&[failed]);
    for _ in 0..2 {
        cold.subagent_open_request = Some(OPEN_AGENT.into());
        cold.draw().unwrap();
        assert_background_report_once(&cold);
        assert_eq!(buffer_text(&cold).matches("Verification failed").count(), 1);
        assert!(cold.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    }

    let mut v = TuiView::headless_for_test(80, 24);
    v.bind_subagent_reader(Some(Arc::clone(&control)));
    push_parent_row(&mut v);
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: running_snapshot(AgentStatus::Running),
    });
    v.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: "CHILD-LIVE".into(),
    }));
    open_selected_row(&mut v, OPEN_AGENT);
    let painted = buffer_text(&v);
    assert!(painted.contains("CHILD-LIVE"), "{painted}");
    assert!(painted.contains("· running"), "{painted}");
    assert!(!painted.contains("FILE-REPLAY"), "{painted}");

    let mut unloaded = running_snapshot(AgentStatus::Completed);
    unloaded.resident = false;
    v.apply_event(&SessionEvent::SubagentUpdated { snapshot: unloaded });
    v.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: "CHILD-AFTER".into(),
    }));
    v.draw().expect("draw");
    let frozen = buffer_text(&v);
    assert!(frozen.contains("CHILD-LIVE"), "{frozen}");
    assert!(frozen.contains("· completed"), "{frozen}");
    assert!(!frozen.contains("CHILD-AFTER"), "{frozen}");
    assert!(!frozen.contains("FILE-REPLAY"), "{frozen}");

    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    v.draw().expect("draw");
    assert_eq!(selected_subagent(&v), Some(OPEN_AGENT));
    assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());
    v.draw().expect("draw");
    let replayed = buffer_text(&v);
    assert_background_report_once(&v);
    assert!(control
        .last_turn_background_report(OPEN_AGENT, OPEN_AGENT_SID, "wrong-turn")
        .is_none());
    assert!(control
        .last_turn_background_report(OPEN_AGENT, "wrong-session", "turn-1")
        .is_none());
    assert!(replayed.contains("FILE-REPLAY"), "{replayed}");
    assert!(replayed.contains("FILE-ASSIST"), "{replayed}");
    assert!(replayed.contains("Read"), "{replayed}");
    assert!(replayed.contains("auth.rs"), "{replayed}");
    assert!(!replayed.contains("CHILD-LIVE"), "{replayed}");
    assert!(!replayed.contains("CHILD-AFTER"), "{replayed}");
    assert!(
        !replayed.contains(&transcript_path.display().to_string()),
        "{replayed}"
    );

    v.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: "CHILD-GROW".into(),
    }));
    v.draw().expect("draw");
    let held = buffer_text(&v);
    assert!(held.contains("FILE-REPLAY"), "{held}");
    assert!(!held.contains("CHILD-GROW"), "{held}");

    let mut missing = snapshot("/root/bb22", AgentStatus::Errored);
    missing.resident = false;
    missing.task_line = Some("Missing file".into());
    v.apply_event(&SessionEvent::SubagentUpdated { snapshot: missing });
    v.subagent_open_request = Some("/root/bb22".into());
    v.draw().expect("draw");
    let missing_paint = buffer_text(&v);
    assert!(missing_paint.contains("No transcript"), "{missing_paint}");
    assert!(missing_paint.contains("bb22"), "{missing_paint}");
    assert!(missing_paint.contains("bb22 · failed"), "{missing_paint}");
    assert!(!missing_paint.contains("FILE-REPLAY"), "{missing_paint}");
    assert!(!missing_paint.contains("not found"), "{missing_paint}");
    assert!(!missing_paint.contains(".jsonl"), "{missing_paint}");

    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    v.draw().expect("draw");
    let closed = buffer_text(&v);
    assert!(!closed.contains("No transcript"), "{closed}");
    assert_ne!(selected_subagent(&v), Some("/root/bb22"));
    assert!(
        closed.contains(r#"◈ Agent "aa11fd156033" completed"#),
        "{closed}"
    );
    assert!(v.geometry.rail_area.is_empty(), "{closed}");
    assert_eq!(v.subagents.len(), 2);
    handle.shutdown().await.expect("shutdown");
}

fn completed_snap(session_id: &str, canonical_path: &str) -> AgentSnapshot {
    let mut snap = snapshot(canonical_path, AgentStatus::Completed);
    snap.session_id = session_id.to_string();
    snap.task_line = Some("Run build checks".into());
    snap.resident = true;
    snap
}

#[test]
fn tui_note_message_does_not_mark_idle_agent_running() {
    let mut v = TuiView::headless_for_test(100, 24);
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: completed_snap("sess-build", "/root/build"),
    });
    v.apply_event(&SessionEvent::ToolFinished {
        call_id: "c1".into(),
        name: "send_agent_message".into(),
        ok: true,
        outcome: protocol::InvocationOutcome::Succeeded,
        summary: r#"send_agent_message /root/build note"#.into(),
        preview: String::new(),
        preview_truncated: false,
        display: None,
    });
    assert_eq!(
        v.subagent_row_status_label("/root/build"),
        Some("completed")
    );

    // Also verify when a SubagentRow already exists in transcript and note is sent live and on restore.
    let mut row_view = TuiView::headless_for_test(100, 24);
    row_view.apply_event(&prepared("spawn-b", "spawn_agent", "spawn_agent"));
    row_view.apply_event(&finished(
        "spawn-b",
        "spawn_agent",
        true,
        &serde_json::json!({ "task_name": "/root/build" }).to_string(),
    ));
    row_view.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: completed_snap("sess-build", "/root/build"),
    });
    row_view.apply_event(&prepared(
        "send-note",
        "send_agent_message",
        "send_agent_message /root/build note",
    ));
    row_view.apply_event(&finished(
        "send-note",
        "send_agent_message",
        true,
        &serde_json::json!({ "accepted": true, "message_id": "msg-note-1" }).to_string(),
    ));
    assert_eq!(
        row_view.subagent_row_status_label("/root/build"),
        Some("completed")
    );
    row_view.draw().expect("draw");
    let painted = buffer_text(&row_view);
    assert!(painted.contains("completed"), "{painted}");
    assert!(!painted.contains("running"), "{painted}");

    // History restore: spawn_agent -> TurnResult(Completed) -> send_agent_message(mode="note")
    let mut restored = TuiView::headless_for_test(100, 24);
    restored.replace_items(&[
        ConversationItem::user("check build"),
        ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                id: "spawn-1".into(),
                name: "spawn_agent".into(),
                arguments: serde_json::json!({
                    "task_name": "build",
                    "message": "Run build checks"
                })
                .to_string(),
            }],
        ),
        ConversationItem::tool_result(
            "spawn-1",
            serde_json::json!({ "task_name": "/root/build" }).to_string(),
        ),
        agent_message("/root/build", AgentTurnStatus::Completed, "build ok"),
        ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                id: "send-n1".into(),
                name: "send_agent_message".into(),
                arguments: serde_json::json!({
                    "target": "/root/build",
                    "mode": "note",
                    "message": "Also watch recovery tests"
                })
                .to_string(),
            }],
        ),
        ConversationItem::tool_result(
            "send-n1",
            serde_json::json!({ "accepted": true, "message_id": "msg-note-2" }).to_string(),
        ),
    ]);
    assert_eq!(
        restored.subagent_row_status_label("/root/build"),
        Some("completed")
    );
    restored.draw().expect("draw restored");
    let restored_buf = buffer_text(&restored);
    assert!(restored_buf.contains("completed"), "{restored_buf}");
    assert!(!restored_buf.contains("running"), "{restored_buf}");
    assert!(
        !restored_buf.contains("Also watch recovery tests"),
        "{restored_buf}"
    );
}

#[test]
fn tui_multilevel_transcript_stack_drills_to_grandchild_and_returns_to_child_with_root_input() {
    let mut v = TuiView::headless_for_test(100, 24);

    // Parent spawns /root/build (sess-build)
    v.apply_event(&prepared("spawn-build", "spawn_agent", "spawn_agent"));
    v.apply_event(&finished(
        "spawn-build",
        "spawn_agent",
        true,
        &serde_json::json!({ "task_name": "/root/build" }).to_string(),
    ));
    let mut build_snap = snapshot("/root/build", AgentStatus::Running);
    build_snap.session_id = "sess-build".into();
    build_snap.task_line = Some("Build and test".into());
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: build_snap.clone(),
    });

    // /root/build spawns /root/build/recovery (sess-rec)
    let build_corr = AgentEventCorrelation {
        root_session_id: "root-1".into(),
        parent_session_id: Some("root-1".into()),
        session_id: "sess-build".into(),
        agent_path: "/root/build".into(),
        turn_id: Some("t-build".into()),
        tool_call_id: None,
    };
    v.apply_event(&SessionEvent::SubagentTranscript {
        written: None,
        source: None,
        generation: 0,
        agent_id: "sess-build".into(),
        correlation: build_corr.clone(),
        event: Box::new(SessionEvent::TextDelta {
            text: "BUILD-ANALYZING".into(),
        }),
    });
    v.apply_event(&SessionEvent::SubagentTranscript {
        written: None,
        source: None,
        generation: 0,
        agent_id: "sess-build".into(),
        correlation: build_corr.clone(),
        event: Box::new(prepared("spawn-rec", "spawn_agent", "spawn_agent")),
    });
    v.apply_event(&SessionEvent::SubagentTranscript {
        written: None,
        source: None,
        generation: 0,
        agent_id: "sess-build".into(),
        correlation: build_corr.clone(),
        event: Box::new(finished(
            "spawn-rec",
            "spawn_agent",
            true,
            &serde_json::json!({ "task_name": "/root/build/recovery" }).to_string(),
        )),
    });
    let mut rec_snap = snapshot("/root/build/recovery", AgentStatus::Running);
    rec_snap.session_id = "sess-rec".into();
    rec_snap.active_turn_id = Some("turn-rec".into());
    rec_snap.parent_session_id = "sess-build".into();
    rec_snap.task_line = Some("Investigate crash recovery".into());
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: rec_snap.clone(),
    });

    // /root/build/recovery emits its own transcript stream routed by correlation.session_id
    let rec_corr = AgentEventCorrelation {
        root_session_id: "root-1".into(),
        parent_session_id: Some("sess-build".into()),
        session_id: "sess-rec".into(),
        agent_path: "/root/build/recovery".into(),
        turn_id: Some("t-rec".into()),
        tool_call_id: None,
    };
    v.apply_event(&SessionEvent::SubagentTranscript {
        written: None,
        source: None,
        generation: 0,
        agent_id: "sess-rec".into(),
        correlation: rec_corr.clone(),
        event: Box::new(SessionEvent::TextDelta {
            text: "GRANDCHILD-RECOVERY-STREAM".into(),
        }),
    });

    v.draw().expect("draw root");
    // Open /root/build from /root scrollback
    open_selected_row(&mut v, "/root/build");
    assert_eq!(v.subagent_view_stack.len(), 1);
    assert_eq!(v.active_subagent_path(), Some("/root/build"));
    let child_buf = buffer_text(&v);
    assert!(child_buf.contains("BUILD-ANALYZING"), "{child_buf}");
    assert!(
        child_buf.contains(r#"Agent "recovery" running"#),
        "{child_buf}"
    );
    assert!(
        !child_buf.contains("GRANDCHILD-RECOVERY-STREAM"),
        "{child_buf}"
    );

    // Drill down from /root/build into nested /root/build/recovery row using Up/Enter
    assert!(v.handle_crossterm(key_code(KeyCode::Up)).is_none());
    assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());
    v.draw().expect("draw grandchild");
    assert_eq!(v.subagent_view_stack.len(), 2);
    assert_eq!(v.active_subagent_path(), Some("/root/build/recovery"));
    let grand_buf = buffer_text(&v);
    assert!(
        grand_buf.contains("GRANDCHILD-RECOVERY-STREAM"),
        "{grand_buf}"
    );
    assert!(!grand_buf.contains("BUILD-ANALYZING"), "{grand_buf}");

    // While viewing grandchild, live events for /root/build (stack[0]) AND /root/build/recovery (stack[1]) still route!
    v.apply_event(&SessionEvent::SubagentTranscript {
        written: None,
        source: None,
        generation: 0,
        agent_id: "sess-build".into(),
        correlation: build_corr,
        event: Box::new(SessionEvent::TextDelta {
            text: "\nBUILD-UPDATED-WHILE-DRILLED".into(),
        }),
    });
    v.apply_event(&SessionEvent::SubagentTranscript {
        written: None,
        source: None,
        generation: 0,
        agent_id: "sess-rec".into(),
        correlation: rec_corr,
        event: Box::new(SessionEvent::TextDelta {
            text: "\nGRANDCHILD-LIVE-2".into(),
        }),
    });
    v.draw().expect("draw updated grandchild");
    assert!(buffer_has(&v, "GRANDCHILD-LIVE-2"), "{}", buffer_text(&v));

    // Typing text & Enter while at depth 2 submits to active grandchild and preserves stack!
    assert!(v.handle_crossterm(key_code(KeyCode::Char('h'))).is_none());
    assert_eq!(v.focus, Focus::Input);
    v.input.insert_str("i root");
    let submit = v.handle_crossterm(key_code(KeyCode::Enter));
    assert!(
        matches!(
            submit,
            Some(crate::ui::InputEvent::SubagentSubmit {
                ref session_id,
                ref agent_path,
                ref submission,
                ..
            }) if session_id == "sess-rec"
                && agent_path == "/root/build/recovery"
                && submission.text == "hi root"
        ),
        "{submit:?}"
    );
    assert_eq!(v.subagent_view_stack.len(), 2);

    // Ctrl+C while at depth 2 targets active grandchild and preserves stack!
    let ctrl_c = v.handle_crossterm(crate::tui::test_support::key_mod(
        KeyCode::Char('c'),
        crossterm::event::KeyModifiers::CONTROL,
    ));
    assert!(
        matches!(
            ctrl_c,
            Some(crate::ui::InputEvent::SubagentCancel {
                ref session_id,
                ref agent_path,
                ..
            }) if session_id == "sess-rec" && agent_path == "/root/build/recovery"
        ),
        "{ctrl_c:?}"
    );
    assert_eq!(v.subagent_view_stack.len(), 2);

    // Esc pops back to /root/build (len == 1) and shows updates received while drilled down
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    v.draw().expect("draw popped child");
    assert_eq!(v.subagent_view_stack.len(), 1);
    assert_eq!(v.active_subagent_path(), Some("/root/build"));
    let popped_buf = buffer_text(&v);
    assert!(
        popped_buf.contains("BUILD-UPDATED-WHILE-DRILLED"),
        "{popped_buf}"
    );
    assert!(
        !popped_buf.contains("GRANDCHILD-RECOVERY-STREAM"),
        "{popped_buf}"
    );

    // Esc pops back to /root (stack empty) with /root/build selected
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    v.draw().expect("draw root again");
    assert!(v.subagent_view_stack.is_empty());
    assert_eq!(v.active_subagent_path(), None);
    assert_eq!(selected_subagent(&v), Some("/root/build"));
}

#[test]
fn tui_agents_overlay_renders_tree_indentation_and_6_states() {
    let mut zeta = snapshot("/root/zeta", AgentStatus::Interrupted);
    zeta.role_name = "reviewer".into();
    zeta.resident = false;
    zeta.resumable = true;

    let mut leaf = snapshot("/root/build/recovery/leaf", AgentStatus::PendingInit);
    leaf.role_name = "explorer".into();
    leaf.resident = true;
    leaf.task_line = Some("Inspect leaf logs".into());

    let mut recovery = snapshot("/root/build/recovery", AgentStatus::Completed);
    recovery.role_name = "default".into();
    recovery.resident = false;
    recovery.resumable = true;
    recovery.task_line = Some("Recover failing fixture".into());

    let mut build = snapshot("/root/build", AgentStatus::Running);
    build.role_name = "builder".into();
    build.resident = true;
    build.task_line = Some("Build workspace".into());
    build.activity_name = Some("bash".into());
    build.activity_summary = Some("cargo test\nsecret line".into());

    let mut alpha_err = snapshot("/root/alpha_err", AgentStatus::Errored);
    alpha_err.role_name = "default".into();
    alpha_err.resident = false;
    alpha_err.resumable = false;
    alpha_err.reload_failure = Some("config_changed".into());
    alpha_err.session_path = Some("/tmp/alpha_err.jsonl".into());

    let mut alpha_shut = snapshot("/root/alpha_shut", AgentStatus::Shutdown);
    alpha_shut.role_name = "default".into();
    alpha_shut.resident = false;
    alpha_shut.resumable = false;
    alpha_shut.reload_failure = Some("credential_missing".into());

    // Intentionally unsorted input
    let unsorted = vec![zeta, leaf, recovery, build, alpha_err, alpha_shut];
    let lines = render_lines(ThemePreference::Oscura, &unsorted, 140);
    assert_eq!(lines.len(), 6, "{lines:?}");

    // DFS canonical order: alpha_err, alpha_shut, build, build/recovery, build/recovery/leaf, zeta
    assert!(lines[0].contains("/root/alpha_err"), "{}", lines[0]);
    assert!(lines[1].contains("/root/alpha_shut"), "{}", lines[1]);
    assert!(lines[2].contains("/root/build "), "{}", lines[2]);
    assert!(lines[3].contains("/root/build/recovery "), "{}", lines[3]);
    assert!(
        lines[4].contains("/root/build/recovery/leaf"),
        "{}",
        lines[4]
    );
    assert!(lines[5].contains("/root/zeta"), "{}", lines[5]);

    // Depth-based visual indentation
    let indent_of = |line: &str| line.chars().take_while(|c| *c == ' ').count();
    assert_eq!(indent_of(&lines[2]), 0, "{:?}", lines[2]);
    assert!(
        indent_of(&lines[3]) > indent_of(&lines[2]),
        "child indent {} <= parent indent {}",
        indent_of(&lines[3]),
        indent_of(&lines[2])
    );
    assert!(
        indent_of(&lines[4]) > indent_of(&lines[3]),
        "grandchild indent {} <= child indent {}",
        indent_of(&lines[4]),
        indent_of(&lines[3])
    );

    // All 6 AgentStatus labels, roles, residency, resumability / reload_failure, activity
    assert!(lines[0].contains("failed"), "{}", lines[0]);
    assert!(lines[0].contains("unloaded"), "{}", lines[0]);
    assert!(lines[0].contains("config changed"), "{}", lines[0]);
    assert!(lines[1].contains("shutdown"), "{}", lines[1]);
    assert!(lines[1].contains("unloaded"), "{}", lines[1]);
    assert!(lines[1].contains("credential missing"), "{}", lines[1]);
    assert!(lines[2].contains("running"), "{}", lines[2]);
    assert!(lines[2].contains("builder"), "{}", lines[2]);
    assert!(lines[2].contains("resident"), "{}", lines[2]);
    assert!(lines[2].contains("· Run cargo test"), "{}", lines[2]);
    assert!(lines[3].contains("completed"), "{}", lines[3]);
    assert!(lines[3].contains("unloaded"), "{}", lines[3]);
    assert!(lines[3].contains("resumable"), "{}", lines[3]);
    assert!(lines[4].contains("starting"), "{}", lines[4]);
    assert!(lines[4].contains("explorer"), "{}", lines[4]);
    assert!(lines[4].contains("resident"), "{}", lines[4]);
    assert!(lines[5].contains("interrupted"), "{}", lines[5]);
    assert!(lines[5].contains("reviewer"), "{}", lines[5]);
    assert!(lines[5].contains("unloaded"), "{}", lines[5]);
    assert!(lines[5].contains("resumable"), "{}", lines[5]);

    let blob = lines.join("\n");
    assert!(!blob.contains("/tmp/"), "{blob}");
    assert!(!blob.contains("secret line"), "{blob}");

    // Opening /subagents selects in the same DFS sorted order
    let mut v = TuiView::headless_for_test(120, 24);
    v.set_subagents(&unsorted);
    v.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
    v.draw().expect("draw subagents");
    // Index 3 is /root/build/recovery
    for _ in 0..3 {
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    }
    assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());
    assert_eq!(v.subagent_open_request(), Some("/root/build/recovery"));
}

#[test]
fn tui_history_restore_renders_agent_message_and_turn_aborted_without_duplicates() {
    let mut parent = TuiView::headless_for_test(100, 24);
    let items = vec![
        ConversationItem::user("deploy checks"),
        ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                id: "spawn-1".into(),
                name: "spawn_agent".into(),
                arguments: serde_json::json!({
                    "task_name": "build",
                    "message": "Run tests"
                })
                .to_string(),
            }],
        ),
        ConversationItem::tool_result(
            "spawn-1",
            serde_json::json!({ "task_name": "/root/build" }).to_string(),
        ),
        agent_message("/root/build", AgentTurnStatus::Completed, "HIDDEN-BODY-1"),
        // Duplicate message_id / second TurnResult for same agent must not add a second SubagentRow
        agent_message("/root/build", AgentTurnStatus::Completed, "HIDDEN-BODY-2"),
        ConversationItem::AgentMessage(AgentMessageItem {
            notice_seq: 3,
            message_id: "note-to-root".into(),
            sender_session_id: deterministic_uuid("/root/build"),
            sender_path: "/root/build".into(),
            recipient_session_id: "root-1".into(),
            recipient_path: "/root".into(),
            kind: AgentMessageKind::Message,
            turn_id: None,
            status: None,
            body: "NOTE-TO-ROOT".into(),
            background_tasks: None,
            truncated: false,
        }),
        ConversationItem::TurnAborted(protocol::TurnAbortedItem {
            reason: "interrupted".into(),
        }),
    ];

    parent.replace_items(&items);
    // Calling replace_items again (UI reconnect) must never duplicate rows
    parent.replace_items(&items);
    parent.draw().expect("draw parent");

    let row_count = parent
        .transcript
        .entries()
        .iter()
        .filter(|e| matches!(e, TranscriptEntry::SubagentRow { agent_id, .. } if agent_id == "/root/build"))
        .count();
    assert_eq!(row_count, 1, "must render exactly one row per child");
    assert_eq!(
        parent.subagent_row_status_label("/root/build"),
        Some("completed")
    );

    let note_count = parent
        .transcript
        .entries()
        .iter()
        .filter(
            |e| matches!(e, TranscriptEntry::AgentMessage { body, .. } if body.contains("NOTE-TO-ROOT")),
        )
        .count();
    assert_eq!(note_count, 1);

    let aborted_count = parent
        .transcript
        .entries()
        .iter()
        .filter(|e| matches!(e, TranscriptEntry::System { text, .. } if text.contains("Turn interrupted")))
        .count();
    assert_eq!(aborted_count, 1);

    let painted = buffer_text(&parent);
    assert!(!painted.contains("HIDDEN-BODY-1"), "{painted}");
    assert!(!painted.contains("HIDDEN-BODY-2"), "{painted}");
    assert!(!painted.contains("NOTE-TO-ROOT"), "{painted}");
    assert_eq!(
        painted.matches("Message from @build").count(),
        2,
        "{painted}"
    );
    assert!(painted.contains("Turn interrupted"), "{painted}");
}

#[test]
fn tui_agents_overlay_keeps_role_at_80_cols_with_long_task_line() {
    let mut build = snapshot("/root/build", AgentStatus::Running);
    build.role_name = "builder".into();
    build.task_line = Some("Build workspace".into());

    let mut recovery = snapshot("/root/build/recovery", AgentStatus::Running);
    recovery.role_name = "explorer".into();
    recovery.task_line =
        Some("Investigate persistent recovery failures across multi-agent child spawns".into());

    let lines = render_lines(ThemePreference::Oscura, &[build, recovery], 80);
    assert_eq!(lines.len(), 2, "{lines:?}");
    let rec_line = &lines[1];
    assert!(rec_line.contains("/root/build/recovery"), "{rec_line}");
    assert!(rec_line.contains("[explorer]"), "{rec_line}");
    assert!(rec_line.contains("running"), "{rec_line}");
    assert!(rec_line.contains('…'), "{rec_line}");
    assert!(!rec_line.contains("child spawns"), "{rec_line}");
}

#[test]
fn tui_leaf_subagent_tab_selects_activity_group_toggles_and_renders_child_hints() {
    let mut v = TuiView::headless_for_test(100, 24);
    v.apply_event(&prepared("spawn-leaf", "spawn_agent", "spawn_agent"));
    v.apply_event(&finished(
        "spawn-leaf",
        "spawn_agent",
        true,
        &serde_json::json!({ "task_name": "/root/leaf" }).to_string(),
    ));
    let mut leaf_snap = snapshot("/root/leaf", AgentStatus::Running);
    leaf_snap.session_id = "sess-leaf".into();
    leaf_snap.task_line = Some("Inspect leaf files".into());
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: leaf_snap,
    });

    let corr = AgentEventCorrelation {
        root_session_id: "root-1".into(),
        parent_session_id: Some("root-1".into()),
        session_id: "sess-leaf".into(),
        agent_path: "/root/leaf".into(),
        turn_id: Some("t-leaf".into()),
        tool_call_id: None,
    };
    v.apply_event(&SessionEvent::SubagentTranscript {
        written: None,
        source: None,
        generation: 0,
        agent_id: "sess-leaf".into(),
        correlation: corr.clone(),
        event: Box::new(SessionEvent::tool_finished(
            "r1",
            "read_file",
            protocol::InvocationOutcome::Succeeded,
            "src/alpha.rs",
            "alpha content",
            false,
            None,
        )),
    });
    v.apply_event(&SessionEvent::SubagentTranscript {
        written: None,
        source: None,
        generation: 0,
        agent_id: "sess-leaf".into(),
        correlation: corr,
        event: Box::new(SessionEvent::tool_finished(
            "r2",
            "read_file",
            protocol::InvocationOutcome::Succeeded,
            "src/beta.rs",
            "beta content",
            false,
            None,
        )),
    });

    v.subagent_open_request = Some("/root/leaf".into());
    v.draw().expect("draw leaf");
    assert_eq!(v.active_subagent_path(), Some("/root/leaf"));
    assert_eq!(v.focus, Focus::Input);
    assert!(!v.dirty, "draw should clear dirty before Tab");

    // Tab enters child scrollback, sets dirty, and selects the grouped activity header.
    assert!(v.handle_subagent_view_key(&crossterm::event::KeyEvent::new(
        KeyCode::Tab,
        crossterm::event::KeyModifiers::NONE
    )));
    assert_eq!(v.focus, Focus::Scrollback);
    assert!(
        v.dirty,
        "Tab into leaf child scrollback must mark view dirty"
    );
    assert!(
        matches!(
            v.active_subagent_selection(),
            Some(InteractionTarget::GroupHeader(_))
        ),
        "expected GroupHeader selection, got {:?}",
        v.active_subagent_selection()
    );

    v.draw().expect("draw leaf scrollback");
    let collapsed_buf = buffer_text(&v);
    assert!(
        collapsed_buf.contains("→ expand"),
        "expected child expand hint in footer:\n{collapsed_buf}"
    );
    assert!(
        collapsed_buf.contains("Esc back"),
        "expected child Esc back hint in footer:\n{collapsed_buf}"
    );
    assert!(!collapsed_buf.contains("alpha.rs"), "{collapsed_buf}");

    // Enter expands the ActivityGroup inside the leaf child view.
    assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());
    v.draw().expect("draw expanded child group");
    let expanded_buf = buffer_text(&v);
    assert!(
        expanded_buf.contains("alpha.rs") && expanded_buf.contains("beta.rs"),
        "Enter should expand child ActivityGroup:\n{expanded_buf}"
    );
    assert!(
        expanded_buf.contains("← collapse"),
        "footer hint should reflect expanded group:\n{expanded_buf}"
    );
    assert!(expanded_buf.contains("Esc back"), "{expanded_buf}");

    // Left collapses the ActivityGroup back cleanly.
    assert!(v.handle_crossterm(key_code(KeyCode::Left)).is_none());
    v.draw().expect("draw re-collapsed child group");
    let recollapsed_buf = buffer_text(&v);
    assert!(!recollapsed_buf.contains("alpha.rs"), "{recollapsed_buf}");
    assert!(recollapsed_buf.contains("→ expand"), "{recollapsed_buf}");
}

#[test]
fn subagent_view_page_up_down_with_input_focus_scrolls_child_not_parent() {
    let mut v = TuiView::headless_for_test(100, 24);
    for i in 0..50 {
        v.echo_user(&format!("PARENT-LINE-{i}"));
    }
    push_parent_row(&mut v);
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: running_snapshot(AgentStatus::Running),
    });
    push_live_child_stream(&mut v);
    v.draw().expect("draw parent");
    assert!(v.follow);
    let parent_scroll_before = v.scroll;

    v.subagent_open_request = Some(OPEN_AGENT.into());
    v.draw().expect("draw child");
    assert_eq!(v.active_subagent_path(), Some(OPEN_AGENT));
    assert_eq!(v.focus, Focus::Input);
    assert!(
        buffer_has(&v, "SCROLL-TAIL"),
        "child view should start at bottom showing SCROLL-TAIL:\n{}",
        buffer_text(&v)
    );

    assert!(v.handle_crossterm(key_code(KeyCode::PageUp)).is_none());
    v.draw().expect("draw child after PageUp");
    assert!(
        !buffer_has(&v, "SCROLL-TAIL"),
        "PageUp with Focus::Input must scroll open subagent view off bottom:\n{}",
        buffer_text(&v)
    );
    assert!(
        v.follow,
        "PageUp in open subagent view must not scroll parent"
    );
    assert_eq!(v.scroll, parent_scroll_before);

    let before = buffer_text(&v);
    v.draw_for_area(Instant::now(), None, Rect::new(0, 0, 100, 220))
        .unwrap();
    v.draw().unwrap();
    assert_eq!(buffer_text(&v), before);

    assert!(v.handle_crossterm(key_code(KeyCode::PageDown)).is_none());
    v.draw().expect("draw child after PageDown");
    assert!(
        buffer_has(&v, "SCROLL-TAIL"),
        "PageDown with Focus::Input must scroll open subagent view back to bottom:\n{}",
        buffer_text(&v)
    );
    assert!(v.follow);
    assert_eq!(v.scroll, parent_scroll_before);
}

#[test]
fn closed_permission_ask_does_not_dismiss_agents_overlay_or_enter_queue() {
    let mut rt = crate::session_ui_tests::test_runtime();
    let mut v = TuiView::headless_for_test(100, 24);
    let _ = v.overlay(OverlayCommand::Open(OverlayOpen::Agents {
        roles: Vec::new(),
    }));
    assert!(v.overlay_open(OverlayKind::Agents));

    let (closed_ask, rx) = child_ask("bash", "/root/dead");
    drop(rx);
    queue_permission_ask(&mut rt, &mut v, closed_ask);

    assert!(rt.active_ask.is_none(), "closed ask must not become active");
    assert!(
        rt.queued_asks.is_empty(),
        "closed ask must not enter queued_asks"
    );
    assert!(
        v.permission.is_none(),
        "closed ask must not paint permission card"
    );
    assert!(
        v.overlay_open(OverlayKind::Agents),
        "closed ask must not clobber open /agents overlay"
    );
}

#[test]
fn subagent_view_shift_page_up_down_scrolls_child_not_parent() {
    let mut v = TuiView::headless_for_test(100, 24);
    for i in 0..50 {
        v.echo_user(&format!("PARENT-LINE-{i}"));
    }
    push_parent_row(&mut v);
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: running_snapshot(AgentStatus::Running),
    });
    push_live_child_stream(&mut v);
    v.draw().expect("draw parent");
    assert!(v.follow);
    let parent_scroll_before = v.scroll;

    v.subagent_open_request = Some(OPEN_AGENT.into());
    v.draw().expect("draw child");
    assert!(buffer_has(&v, "SCROLL-TAIL"));

    let shift_pgup =
        crossterm::event::Event::Key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::SHIFT));
    let shift_pgdn =
        crossterm::event::Event::Key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::SHIFT));
    assert!(v.handle_crossterm(shift_pgup).is_none());
    v.draw().expect("draw child after Shift+PageUp");
    assert!(
        !buffer_has(&v, "SCROLL-TAIL"),
        "Shift+PageUp must scroll child view off bottom:\n{}",
        buffer_text(&v)
    );
    assert!(v.follow, "Shift+PageUp must not scroll parent");
    assert_eq!(v.scroll, parent_scroll_before);

    assert!(v.handle_crossterm(shift_pgdn).is_none());
    v.draw().expect("draw child after Shift+PageDown");
    assert!(buffer_has(&v, "SCROLL-TAIL"));
    assert!(v.follow);
    assert_eq!(v.scroll, parent_scroll_before);
}

struct MockReloadTranscriptReader {
    items: std::sync::Mutex<Vec<ConversationItem>>,
}

#[async_trait::async_trait]
impl tools::AgentControl for MockReloadTranscriptReader {
    async fn spawn_agent(
        &self,
        _: &str,
        _: String,
        _: Option<&str>,
        _: Option<tools::ForkTurns>,
        _: Option<&str>,
        _: Option<&str>,
        _: Option<&str>,
        _: &str,
        _: &tokio_util::sync::CancellationToken,
    ) -> Result<tools::AgentSpawnResult, tools::SubagentError> {
        Err(tools::SubagentError::Runtime("unused".into()))
    }
    async fn send_agent_message(
        &self,
        _: &str,
        _: String,
        _: tools::AgentMessageMode,
        _: Option<&str>,
        _: &str,
        _: &tokio_util::sync::CancellationToken,
    ) -> Result<tools::AgentSendResult, tools::SubagentError> {
        Err(tools::SubagentError::Runtime("unused".into()))
    }
    async fn interrupt_agent(
        &self,
        _: &str,
        _: Option<&str>,
        _: &str,
        _: &tokio_util::sync::CancellationToken,
    ) -> Result<tools::AgentInterruptResult, tools::SubagentError> {
        Err(tools::SubagentError::Runtime("unused".into()))
    }
    async fn list_agents(
        &self,
        _: Option<&str>,
    ) -> Result<tools::AgentListResult, tools::SubagentError> {
        Ok(tools::AgentListResult::default())
    }
    async fn wait_agent(
        &self,
        _: u64,
        _: &tokio_util::sync::CancellationToken,
    ) -> Result<tools::AgentWaitResult, tools::SubagentError> {
        Err(tools::SubagentError::Runtime("unused".into()))
    }
    async fn terminate_agent(
        &self,
        _: &str,
    ) -> Result<tools::TreeCleanupReport, tools::SubagentError> {
        Ok(tools::TreeCleanupReport::default())
    }
    async fn shutdown_descendants(&self) -> Result<tools::TreeCleanupReport, tools::SubagentError> {
        Ok(tools::TreeCleanupReport::default())
    }
    async fn snapshots(&self) -> Result<Vec<AgentSnapshot>, tools::SubagentError> {
        Ok(Vec::new())
    }
    fn has_open_agents(&self) -> bool {
        false
    }
    fn read_transcript(&self, target: &str) -> Result<Vec<ConversationItem>, tools::SubagentError> {
        if target == OPEN_AGENT {
            Ok(self.items.lock().unwrap().clone())
        } else {
            Err(tools::SubagentError::NotFound)
        }
    }
    async fn list_tree_tasks(
        &self,
    ) -> Result<Vec<tools::TaskRecordSnapshot>, tools::SubagentError> {
        Ok(Vec::new())
    }
    async fn read_tree_task_log_page(
        &self,
        _: Option<&str>,
        _: &str,
        _: u64,
        _: usize,
    ) -> Result<tools::TaskLogPage, tools::SubagentError> {
        Err(tools::SubagentError::NotFound)
    }
    async fn kill_tree_task(
        &self,
        _: Option<&str>,
        _: &str,
    ) -> Result<tools::KillOutcome, tools::SubagentError> {
        Err(tools::SubagentError::NotFound)
    }
}

#[test]
fn reloaded_subagent_view_keeps_disk_history_and_decouples_frozen_view() {
    let reader = Arc::new(MockReloadTranscriptReader {
        items: std::sync::Mutex::new(vec![
            ConversationItem::user("PRE-UNLOAD-PROMPT"),
            ConversationItem::assistant("PRE-UNLOAD-REPLY", vec![]),
        ]),
    });
    let mut v = TuiView::headless_for_test(100, 24);
    v.bind_subagent_reader(Some(Arc::clone(&reader) as Arc<dyn tools::AgentControl>));
    push_parent_row(&mut v);

    // 1. Initial resident run & open view -> sees INITIAL-LIVE
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: running_snapshot(AgentStatus::Running),
    });
    v.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: "INITIAL-LIVE".into(),
    }));
    v.draw().expect("draw");
    open_selected_row(&mut v, OPEN_AGENT);
    let initial_buf = buffer_text(&v);
    assert!(initial_buf.contains("INITIAL-LIVE"), "{initial_buf}");

    // 2. Unload freezes open view.
    let mut unloaded = running_snapshot(AgentStatus::Completed);
    unloaded.resident = false;
    v.apply_event(&SessionEvent::SubagentUpdated { snapshot: unloaded });

    // 3. Reload happens while frozen view is STILL open -> completed persisted turn + in-progress turn arrive.
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: running_snapshot(AgentStatus::Running),
    });
    *reader.items.lock().unwrap() = vec![
        ConversationItem::user("PRE-UNLOAD-PROMPT"),
        ConversationItem::assistant("PRE-UNLOAD-REPLY", vec![]),
        ConversationItem::user("RELOADED-DONE-PROMPT"),
        ConversationItem::assistant("RELOADED-DONE-REPLY", vec![]),
    ];
    v.apply_event(&child_stream_event(SessionEvent::PromptStarted {
        prompt_id: "turn-done".into(),
        text: "RELOADED-DONE-PROMPT".into(),
        skill_name: None,
    }));
    v.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: "RELOADED-DONE-REPLY".into(),
    }));
    v.apply_event(&child_stream_event(SessionEvent::TurnEnded {
        report: None,
        prompt_id: "turn-done".into(),
        outcome: TurnOutcome::Completed {
            final_text: "RELOADED-DONE-REPLY".into(),
        },
    }));
    v.apply_event(&child_stream_event(SessionEvent::PromptStarted {
        prompt_id: "turn-live".into(),
        text: "RELOADED-LIVE-PROMPT".into(),
        skill_name: None,
    }));
    v.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: "RELOADED-LIVE-STREAM".into(),
    }));

    // Frozen open view MUST remain unchanged (no live events leaked into it).
    v.draw().expect("draw frozen");
    let frozen_buf = buffer_text(&v);
    assert!(frozen_buf.contains("INITIAL-LIVE"), "{frozen_buf}");
    assert!(!frozen_buf.contains("RELOADED-LIVE-STREAM"), "{frozen_buf}");
    assert!(!frozen_buf.contains("PRE-UNLOAD-PROMPT"), "{frozen_buf}");

    // 4. Close frozen view & reopen reloaded resident view -> shows disk history + non-duplicated post-reload live stream!
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    v.draw().expect("draw parent after Esc");
    assert_eq!(selected_subagent(&v), Some(OPEN_AGENT));
    assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());
    v.draw().expect("draw reopened");
    let reopened = buffer_text(&v);
    assert!(reopened.contains("PRE-UNLOAD-PROMPT"), "{reopened}");
    assert!(reopened.contains("PRE-UNLOAD-REPLY"), "{reopened}");
    assert!(reopened.contains("RELOADED-DONE-PROMPT"), "{reopened}");
    assert!(reopened.contains("RELOADED-DONE-REPLY"), "{reopened}");
    assert!(reopened.contains("RELOADED-LIVE-PROMPT"), "{reopened}");
    assert!(reopened.contains("RELOADED-LIVE-STREAM"), "{reopened}");
    assert_eq!(
        reopened.matches("RELOADED-DONE-PROMPT").count(),
        1,
        "persisted completed turn must not be duplicated:\n{reopened}"
    );
}

#[test]
fn reloaded_subagent_view_dedups_real_agent_wake_and_in_progress_tool_calls() {
    let reader = Arc::new(MockReloadTranscriptReader {
        items: std::sync::Mutex::new(vec![
            ConversationItem::AgentMessage(AgentMessageItem {
                notice_seq: 1,
                message_id: "m-wake-1".into(),
                sender_session_id: "root-1".into(),
                sender_path: "/root".into(),
                recipient_session_id: "child-1".into(),
                recipient_path: OPEN_AGENT.into(),
                kind: AgentMessageKind::Followup,
                turn_id: Some("wake-1".into()),
                status: None,
                body: "WAKE-PROMPT-1".into(),
                background_tasks: None,
                truncated: false,
            }),
            ConversationItem::assistant(
                "WAKE-DONE-REPLY",
                vec![protocol::ToolCall {
                    id: "c-wake-1".into(),
                    name: "read_file".into(),
                    arguments: "{}".into(),
                }],
            ),
            ConversationItem::tool_result("c-wake-1", "wake1-tool-res"),
            ConversationItem::AgentMessage(AgentMessageItem {
                notice_seq: 2,
                message_id: "m-wake-2".into(),
                sender_session_id: "root-1".into(),
                sender_path: "/root".into(),
                recipient_session_id: "child-2".into(),
                recipient_path: OPEN_AGENT.into(),
                kind: AgentMessageKind::Followup,
                turn_id: Some("wake-2".into()),
                status: None,
                body: "WAKE-PROMPT-2".into(),
                background_tasks: None,
                truncated: false,
            }),
            ConversationItem::assistant(
                "step1-done",
                vec![protocol::ToolCall {
                    id: "c-live-1".into(),
                    name: "bash".into(),
                    arguments: "{}".into(),
                }],
            ),
            ConversationItem::tool_result("c-live-1", "step1-out"),
        ]),
    });
    let mut v = TuiView::headless_for_test(100, 28);
    v.bind_subagent_reader(Some(Arc::clone(&reader) as Arc<dyn tools::AgentControl>));
    push_parent_row(&mut v);
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: running_snapshot(AgentStatus::Running),
    });

    // Real AgentWake turns emit NO PromptStarted events.
    v.apply_event(&child_stream_event(prepared(
        "c-wake-1",
        "read_file",
        "read_a",
    )));
    v.apply_event(&child_stream_event(finished(
        "c-wake-1",
        "read_file",
        true,
        "wake1-tool-res",
    )));
    v.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: "WAKE-DONE-REPLY".into(),
    }));
    v.apply_event(&child_stream_event(SessionEvent::TurnEnded {
        report: None,
        prompt_id: "wake-1".into(),
        outcome: TurnOutcome::Completed {
            final_text: "WAKE-DONE-REPLY".into(),
        },
    }));
    // Active in-progress wake-2 has step-1 tool c-live-1 already persisted + step-2 tool c-live-2 live.
    v.apply_event(&child_stream_event(prepared(
        "c-live-1",
        "bash",
        "step1-cmd",
    )));
    v.apply_event(&child_stream_event(finished(
        "c-live-1",
        "bash",
        true,
        "step1-out",
    )));
    v.apply_event(&child_stream_event(prepared(
        "c-live-2",
        "read_file",
        "step2-cmd",
    )));
    v.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: "LIVE-STEP-2".into(),
    }));

    open_selected_row(&mut v, OPEN_AGENT);
    let view = v.subagent_view_stack.last().expect("open child view");
    let tool_calls: Vec<&str> = view
        .transcript
        .entries()
        .iter()
        .filter_map(|e| match e {
            TranscriptEntry::Tool {
                call_id: Some(id), ..
            } => Some(id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        tool_calls.iter().filter(|&&id| id == "c-wake-1").count(),
        1,
        "completed AgentWake tool call must not duplicate: {tool_calls:?}"
    );
    assert_eq!(
        tool_calls.iter().filter(|&&id| id == "c-live-1").count(),
        1,
        "already-persisted active-turn tool call must not duplicate: {tool_calls:?}"
    );
    assert_eq!(
        tool_calls.iter().filter(|&&id| id == "c-live-2").count(),
        1,
        "new post-persisted tool call must still appear: {tool_calls:?}"
    );
    let painted = buffer_text(&v);
    assert_eq!(painted.matches("WAKE-DONE-REPLY").count(), 1, "{painted}");
    assert!(painted.contains("LIVE-STEP-2"), "{painted}");
}

#[test]
fn frozen_subagent_view_does_not_pin_dead_mirror_and_blocks_parent_scrollback_or_drag() {
    let mut v = TuiView::headless_for_test(100, 24);
    for i in 0..40 {
        v.echo_user(&format!("parent-line-{i}"));
    }
    push_parent_row(&mut v);
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: running_snapshot(AgentStatus::Running),
    });
    v.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: "child-body".into(),
    }));
    v.draw().expect("draw");
    open_selected_row(&mut v, OPEN_AGENT);

    // Minor #6: Focus::Scrollback nav keys must not mutate hidden parent scroll/follow.
    v.follow = true;
    let parent_scroll_before = v.scroll;
    v.focus = Focus::Scrollback;
    assert!(v.handle_crossterm(key_code(KeyCode::Home)).is_none());
    assert!(v.handle_crossterm(key_code(KeyCode::Up)).is_none());
    assert_eq!(v.scroll, parent_scroll_before);
    assert!(v.follow);

    // Minor #8: edit_preview permission card in subagent view must not start parent scrollback drag above card.
    v.set_permission_preview(
        "edit_file",
        &PermissionPreview {
            requirement: Default::default(),
            call_id: "c-edit".into(),
            summary: "src/main.rs".into(),
            display: Some(tools::ToolDisplayData::Edit(tools::EditDisplay {
                path: "src/main.rs".into(),
                kind: tools::EditKind::Update,
                prior_existence_unknown: false,
                additions: 1,
                deletions: 1,
                line_count: None,
                preview: None,
                hunks: vec![tools::DiffHunk {
                    header: "@@ -1 +1 @@".into(),
                    lines: vec![
                        tools::DiffLine {
                            old_line: Some(1),
                            new_line: None,
                            kind: tools::DiffLineKind::Delete,
                            text: "old".into(),
                        },
                        tools::DiffLine {
                            old_line: None,
                            new_line: Some(1),
                            kind: tools::DiffLineKind::Insert,
                            text: "new".into(),
                        },
                    ],
                }],
            })),
            source_agent_id: None,
            execution_owner: None,
            source_agent_path: None,
            source_session_id: None,
            classifier_reason: None,
        },
    );
    v.draw().expect("draw with edit preview");
    let _ = v.handle_crossterm(crossterm::event::Event::Mouse(
        crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: 2,
            row: 1,
            modifiers: crossterm::event::KeyModifiers::NONE,
        },
    ));
    assert!(
        v.text_selection.is_none(),
        "click above edit_preview in subagent view must not select hidden parent scrollback"
    );
    v.permission_resolved(false);

    // Minor #7: Freezing view on unload & removing dead snapshot drops dead mirror entry.
    let mut unloaded = running_snapshot(AgentStatus::Completed);
    unloaded.resident = false;
    v.apply_event(&SessionEvent::SubagentUpdated { snapshot: unloaded });
    assert!(!v.subagent_view_stack.last().unwrap().is_live());
    v.set_subagents(&[]);
    assert!(
        v.subagent_mirrors.is_empty(),
        "frozen !live view must not pin dead mirror after row leaves snapshots"
    );
}

#[test]
fn inflight_subagent_tool_call_without_tool_result_stays_running_and_completed_skips_output_delta()
{
    let reader = Arc::new(MockReloadTranscriptReader {
        items: std::sync::Mutex::new(vec![
            ConversationItem::user("DONE-PROMPT"),
            ConversationItem::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "c-done".into(),
                    name: "bash".into(),
                    arguments: r#"{"command":"echo ok"}"#.into(),
                }],
            ),
            ConversationItem::tool_result("c-done", "DONE-OUTPUT"),
            ConversationItem::assistant("DONE-SUMMARY", vec![]),
            ConversationItem::user("LIVE-PROMPT"),
            ConversationItem::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "c-live".into(),
                    name: "bash".into(),
                    arguments: r#"{"command":"sleep 1"}"#.into(),
                }],
            ),
        ]),
    });
    let mut v = TuiView::headless_for_test(100, 24);
    v.bind_subagent_reader(Some(Arc::clone(&reader) as Arc<dyn tools::AgentControl>));
    push_parent_row(&mut v);
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: running_snapshot(AgentStatus::Running),
    });

    // Live stream saw completed turn + active step 2 (c-live still running without ToolResult).
    v.apply_event(&child_stream_event(SessionEvent::PromptStarted {
        prompt_id: "p1".into(),
        text: "DONE-PROMPT".into(),
        skill_name: None,
    }));
    v.apply_event(&child_stream_event(prepared("c-done", "bash", "echo ok")));
    v.apply_event(&child_stream_event(SessionEvent::ToolStarted {
        call_id: "c-done".into(),
        name: "bash".into(),
        summary: "echo ok".into(),
        display: None,
    }));
    v.apply_event(&child_stream_event(SessionEvent::ToolOutputDelta {
        call_id: "c-done".into(),
        name: "bash".into(),
        text: "DUP-DONE-DELTA\n".into(),
    }));
    v.apply_event(&child_stream_event(finished(
        "c-done",
        "bash",
        true,
        "DONE-OUTPUT",
    )));
    v.apply_event(&child_stream_event(SessionEvent::TurnEnded {
        report: None,
        prompt_id: "p1".into(),
        outcome: TurnOutcome::Completed {
            final_text: "DONE-SUMMARY".into(),
        },
    }));

    v.apply_event(&child_stream_event(SessionEvent::PromptStarted {
        prompt_id: "p2".into(),
        text: "LIVE-PROMPT".into(),
        skill_name: None,
    }));
    v.apply_event(&child_stream_event(prepared("c-live", "bash", "sleep 1")));
    v.apply_event(&child_stream_event(SessionEvent::ToolStarted {
        call_id: "c-live".into(),
        name: "bash".into(),
        summary: "sleep 1".into(),
        display: None,
    }));
    v.apply_event(&child_stream_event(SessionEvent::ToolOutputDelta {
        call_id: "c-live".into(),
        name: "bash".into(),
        text: "LIVE-STREAM-LINE\n".into(),
    }));

    v.draw().expect("draw");
    open_selected_row(&mut v, OPEN_AGENT);

    let open_view = v.subagent_view_stack.last().expect("open child view");
    let mut done_count = 0usize;
    let mut done_output_has_dup = false;
    let mut live_status = None;
    for entry in open_view.transcript.entries() {
        if let TranscriptEntry::Tool {
            call_id: Some(id),
            status,
            output,
            ..
        } = entry
        {
            if id == "c-done" {
                done_count += 1;
                if output.contains("DUP-DONE-DELTA") {
                    done_output_has_dup = true;
                }
            }
            if id == "c-live" {
                live_status = Some(*status);
            }
        }
    }
    assert_eq!(done_count, 1, "completed tool call must not duplicate");
    assert!(
        !done_output_has_dup,
        "completed tool call must suppress replayed ToolOutputDelta"
    );
    assert_eq!(
        live_status,
        Some(ToolStatus::Running),
        "inflight tool call without ToolResult must resume to ToolStatus::Running on ToolStarted/ToolOutputDelta"
    );

    let rendered = buffer_text(&v);
    assert!(rendered.contains("LIVE-STREAM-LINE"), "{rendered}");
    assert_eq!(
        rendered.matches("DONE-PROMPT").count(),
        1,
        "persisted completed turn must not replay duplicate prompt:\n{rendered}"
    );
    assert_eq!(
        rendered.matches("LIVE-PROMPT").count(),
        1,
        "persisted active-turn prompt must not duplicate:\n{rendered}"
    );
}

#[test]
fn multi_turn_prefix_replays_unpersisted_agent_wake_after_persisted_first_turn() {
    let reader = Arc::new(MockReloadTranscriptReader {
        items: std::sync::Mutex::new(vec![
            ConversationItem::user("TURN-1-PROMPT"),
            ConversationItem::assistant("TURN-1-REPLY", vec![]),
        ]),
    });
    let mut v = TuiView::headless_for_test(100, 24);
    v.bind_subagent_reader(Some(Arc::clone(&reader) as Arc<dyn tools::AgentControl>));
    push_parent_row(&mut v);
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: running_snapshot(AgentStatus::Running),
    });

    // Turn 1 persisted + completed; Turn 2 completed in live buffer (not yet on disk / snapshot missed it).
    v.apply_event(&child_stream_event(SessionEvent::PromptStarted {
        prompt_id: "t1".into(),
        text: "TURN-1-PROMPT".into(),
        skill_name: None,
    }));
    v.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: "TURN-1-REPLY".into(),
    }));
    v.apply_event(&child_stream_event(SessionEvent::TurnEnded {
        report: None,
        prompt_id: "t1".into(),
        outcome: TurnOutcome::Completed {
            final_text: "TURN-1-REPLY".into(),
        },
    }));
    v.apply_event(&child_stream_event(SessionEvent::PromptStarted {
        prompt_id: "t2".into(),
        text: "TURN-2-WAKE".into(),
        skill_name: None,
    }));
    v.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: "TURN-2-LIVE".into(),
    }));
    v.apply_event(&child_stream_event(SessionEvent::TurnEnded {
        report: None,
        prompt_id: "t2".into(),
        outcome: TurnOutcome::Completed {
            final_text: "TURN-2-LIVE".into(),
        },
    }));

    v.draw().expect("draw");
    open_selected_row(&mut v, OPEN_AGENT);
    let rendered = buffer_text(&v);
    assert_eq!(rendered.matches("TURN-1-PROMPT").count(), 1, "{rendered}");
    assert!(
        rendered.contains("TURN-2-WAKE") && rendered.contains("TURN-2-LIVE"),
        "second unpersisted completed turn must still replay after persisted first turn:\n{rendered}"
    );
}

#[test]
fn delegated_edit_review_shows_its_own_diff_without_touching_parent_calls() {
    let mut v = TuiView::headless_for_test(100, 30);
    let mut preview = edit_permission_preview("child.rs");
    preview.source_agent_path = Some(OPEN_AGENT.into());
    preview.source_session_id = Some(OPEN_AGENT_SID.into());
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: preview.call_id.clone(),
        name: "read_file".into(),
        summary: "parent.rs".into(),
        display: None,
    });
    v.set_permission_preview("edit_file", &preview);
    v.draw().unwrap();
    assert_eq!(
        tool_summary(&v, &preview.call_id).as_deref(),
        Some("parent.rs")
    );
    for needle in ["1 - old_value", "1 + new_value", "Allow Edit to child.rs?"] {
        assert!(
            buffer_has(&v, needle),
            "missing {needle}: {}",
            v.test_backend()
        );
    }
    v.permission_resolved(false);
    v.draw().unwrap();
    assert!(!buffer_has(&v, "new_value"));
    assert_eq!(tool_status(&v, &preview.call_id), Some(ToolStatus::Running));
}

#[test]
fn edit_page_keys_use_the_visible_child_rows_without_skipping_lines() {
    let mut v = TuiView::headless_for_test(80, 24);
    push_parent_row(&mut v);
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: running_snapshot(AgentStatus::Running),
    });
    push_live_child_stream(&mut v);
    v.draw().unwrap();
    v.subagent_open_request = Some(OPEN_AGENT.into());
    v.draw().unwrap();
    let mut preview = edit_permission_preview("src/main.rs");
    preview.source_agent_path = Some(OPEN_AGENT.into());
    preview.source_session_id = Some(OPEN_AGENT_SID.into());
    v.set_permission_preview("edit_file", &preview);
    v.draw().unwrap();
    v.scroll_subagent_view(-15);
    v.draw().unwrap();
    let parent = (v.scroll, v.follow);
    let visible = |v: &TuiView| {
        (0..v.height)
            .filter_map(|y| {
                let row = visual_buffer_row(v, y);
                let (_, n) = row.split_once("filler-")?;
                n.split_whitespace().next()?.parse::<usize>().ok()
            })
            .collect::<Vec<_>>()
    };
    for guiding in [false, true] {
        permission_overlay::set_guidance_active(&mut v, guiding);
        v.draw().unwrap();
        let after = visible(&v);
        assert!(after.len() > 1, "{}", v.test_backend());
        v.handle_crossterm(key_code(KeyCode::PageUp));
        v.draw().unwrap();
        let before = visible(&v);
        assert_eq!(
            before.last().unwrap() + 1,
            after[0],
            "{before:?} -> {after:?}"
        );
        assert_eq!((v.scroll, v.follow), parent);
        v.handle_crossterm(key_code(KeyCode::PageDown));
        v.draw().unwrap();
        assert_eq!(visible(&v), after);
        assert_eq!((v.scroll, v.follow), parent);
    }
}

#[test]
fn edit_preview_wheel_and_key_scroll_inside_subagent_view_do_not_scroll_parent() {
    let mut v = TuiView::headless_for_test(100, 24);
    for i in 0..50 {
        v.echo_user(&format!("PARENT-LINE-{i}"));
    }
    push_parent_row(&mut v);
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: running_snapshot(AgentStatus::Running),
    });
    push_live_child_stream(&mut v);
    v.draw().expect("draw parent");
    let parent_scroll_before = v.scroll;
    let parent_follow_before = v.follow;

    v.subagent_open_request = Some(OPEN_AGENT.into());
    v.draw().expect("draw child");

    v.set_permission_preview(
        "edit_file",
        &PermissionPreview {
            requirement: Default::default(),
            call_id: "perm-edit-1".into(),
            summary: "edit src/lib.rs".into(),
            display: Some(tools::ToolDisplayData::Edit(tools::EditDisplay {
                path: "src/lib.rs".into(),
                kind: tools::EditKind::Update,
                prior_existence_unknown: false,
                hunks: Vec::new(),
                additions: 1,
                deletions: 0,
                line_count: None,
                preview: None,
            })),
            source_agent_id: None,
            execution_owner: None,
            source_agent_path: Some(OPEN_AGENT.into()),
            source_session_id: Some(OPEN_AGENT_SID.into()),
            classifier_reason: None,
        },
    );
    assert!(v.permission.as_ref().is_some_and(|p| p.edit_preview));

    let _ = v.handle_crossterm(crossterm::event::Event::Mouse(
        crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::ScrollUp,
            column: 10,
            row: 5,
            modifiers: KeyModifiers::NONE,
        },
    ));
    let _ = v.handle_crossterm(key_code(KeyCode::PageUp));
    assert_eq!(
        v.scroll, parent_scroll_before,
        "edit_preview scroll inside subagent view must not move parent scroll"
    );
    assert_eq!(
        v.follow, parent_follow_before,
        "edit_preview scroll inside subagent view must not mutate parent follow"
    );
}

#[tokio::test]
async fn install_prepared_session_retains_shutdown_warnings_on_tui_view() {
    use crate::session_ui::{
        install_prepared_session, AfterCancel, PreparedSession, UninstalledHandleGuard,
    };
    use shell::session::session_event_channel;
    use shell::SessionCommand;

    let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel();
    let (_event_tx, event_rx) = session_event_channel();
    let mut old_handle = SessionHandle::from_parts(
        cmd_tx,
        event_rx,
        "old-tui-replace".into(),
        std::path::PathBuf::from("/tmp"),
        std::path::PathBuf::from("/tmp/old-tui-replace.jsonl"),
        Arc::new(tools::AtomicPermission::deny_by_default()),
    );
    let (new_cmd_tx, _new_cmd_rx) = tokio::sync::mpsc::unbounded_channel();
    let (_new_event_tx, new_event_rx) = session_event_channel();
    let new_handle = SessionHandle::from_parts(
        new_cmd_tx,
        new_event_rx,
        "new-tui-replace".into(),
        std::path::PathBuf::from("/tmp"),
        std::path::PathBuf::from("/tmp/new-tui-replace.jsonl"),
        Arc::new(tools::AtomicPermission::deny_by_default()),
    );
    let snap_dir = tempfile::tempdir().expect("snap dir");
    let snap_chat = chat::ChatStateHandle::spawn(snap_dir.path().join("snap.jsonl"), "sys".into())
        .await
        .expect("spawn chat");
    snap_chat
        .replace_items(vec![ConversationItem::user("NEW-SESSION-PROMPT")])
        .await
        .expect("replace items");
    let snap_items = snap_chat.items().await.expect("items");
    snap_chat.shutdown_history().await.expect("shutdown chat");
    let (_dummy_tx, dummy_rx) = session_event_channel();
    let prepared = PreparedSession {
        guard: UninstalledHandleGuard::capture(new_handle),
        events: dummy_rx,
        items: snap_items,
        worktree_root: None,
        worktree_warnings: Vec::new(),
    };

    let mut view = TuiView::headless_for_test(100, 24);
    let (_asks_tx, mut asks_rx) = tokio::sync::mpsc::unbounded_channel();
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
    let mut reload_rx = None;
    let mut delete_rx = None;
    let mut pending_model_switch = None;
    let mut route_input_queue = std::collections::VecDeque::new();
    let mut replaying_route_inputs = false;
    let mut route_input_replay_cancelled = false;
    let mut pending_line = None;
    let mut pending_rewind = None;
    let mut after_cancel = AfterCancel::None;
    let (_ev_tx, mut events) = session_event_channel();

    let install_task = tokio::spawn(async move {
        install_prepared_session(
            &mut old_handle,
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
            &mut reload_rx,
            &mut delete_rx,
            &mut pending_model_switch,
            &mut route_input_queue,
            &mut replaying_route_inputs,
            &mut route_input_replay_cancelled,
            &mut pending_line,
            &mut pending_rewind,
            &mut after_cancel,
            &mut view,
            prepared,
            None,
        )
        .await;
        view
    });

    while let Some(cmd) = cmd_rx.recv().await {
        if let SessionCommand::ConfirmShutdownWithReport { respond_to } = cmd {
            let _ = respond_to.send(Ok(tools::ShutdownCleanupReport {
                cleanup_unconfirmed_task_ids: vec!["orphan-tui-task".into()],
                timed_out: false,
            }));
            break;
        }
    }

    let mut view = tokio::time::timeout(Duration::from_secs(2), install_task)
        .await
        .expect("install timeout")
        .expect("install join");
    view.draw().expect("draw replaced TuiView");
    let rendered = buffer_text(&view);
    assert!(
        rendered.contains("orphan-tui-task"),
        "shutdown warnings must survive TuiView replacement:\n{rendered}"
    );
}

#[test]
fn early_dispatch_permission_block_and_out_of_order_finish_replay_without_stuck_failed() {
    let reader = Arc::new(MockReloadTranscriptReader {
        items: std::sync::Mutex::new(vec![
            ConversationItem::user("CONCURRENT-STEP"),
            ConversationItem::assistant(
                "",
                vec![
                    protocol::ToolCall {
                        id: "c-early".into(),
                        name: "bash".into(),
                        arguments: r#"{"command":"echo early"}"#.into(),
                    },
                    protocol::ToolCall {
                        id: "c-perm".into(),
                        name: "bash".into(),
                        arguments: r#"{"command":"echo perm"}"#.into(),
                    },
                    protocol::ToolCall {
                        id: "c-fast-finish".into(),
                        name: "bash".into(),
                        arguments: r#"{"command":"echo fast"}"#.into(),
                    },
                    protocol::ToolCall {
                        id: "c-slot1-done".into(),
                        name: "bash".into(),
                        arguments: r#"{"command":"echo slot1"}"#.into(),
                    },
                    protocol::ToolCall {
                        id: "c-nested-sub".into(),
                        name: "spawn_agent".into(),
                        arguments: r#"{"task_name":"nested","message":"hi"}"#.into(),
                    },
                ],
            ),
            ConversationItem::tool_result("c-slot1-done", "SLOT1-DISK-OUT"),
        ]),
    });
    let mut v = TuiView::headless_for_test(100, 24);
    v.bind_subagent_reader(Some(Arc::clone(&reader) as Arc<dyn tools::AgentControl>));
    push_parent_row(&mut v);
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: running_snapshot(AgentStatus::Running),
    });

    v.apply_event(&child_stream_event(SessionEvent::PromptStarted {
        prompt_id: "p-conc".into(),
        text: "CONCURRENT-STEP".into(),
        skill_name: None,
    }));
    // Early-dispatched c-early started BEFORE later calls were prepared.
    v.apply_event(&child_stream_event(prepared(
        "c-early",
        "bash",
        "echo early",
    )));
    v.apply_event(&child_stream_event(SessionEvent::ToolStarted {
        call_id: "c-early".into(),
        name: "bash".into(),
        summary: "echo early".into(),
        display: None,
    }));
    v.apply_event(&child_stream_event(prepared("c-perm", "bash", "echo perm")));
    v.apply_event(&child_stream_event(prepared(
        "c-fast-finish",
        "bash",
        "echo fast",
    )));
    v.apply_event(&child_stream_event(prepared(
        "c-nested-sub",
        "spawn_agent",
        "spawn_agent",
    )));
    v.apply_event(&child_stream_event(SessionEvent::ToolStarted {
        call_id: "c-nested-sub".into(),
        name: "spawn_agent".into(),
        summary: "spawn_agent".into(),
        display: None,
    }));
    // Out-of-order finish: c-fast-finish finished BEFORE c-slot1-done, though disk only wrote c-slot1-done first.
    v.apply_event(&child_stream_event(finished(
        "c-fast-finish",
        "bash",
        true,
        "FAST-OK-OUT",
    )));
    v.apply_event(&child_stream_event(prepared(
        "c-slot1-done",
        "bash",
        "echo slot1",
    )));
    v.apply_event(&child_stream_event(finished(
        "c-slot1-done",
        "bash",
        true,
        "SLOT1-DISK-OUT",
    )));

    v.draw().expect("draw");
    open_selected_row(&mut v, OPEN_AGENT);
    let open_view = v.subagent_view_stack.last().expect("open child view");

    let status_of = |id: &str| {
        open_view.transcript.entries().iter().find_map(|e| match e {
            TranscriptEntry::Tool {
                call_id: Some(cid),
                status,
                ..
            } if cid == id => Some(*status),
            _ => None,
        })
    };
    assert_eq!(status_of("c-early"), Some(ToolStatus::Running));
    assert_eq!(status_of("c-perm"), Some(ToolStatus::Running));
    assert_eq!(status_of("c-fast-finish"), Some(ToolStatus::Ok));
    assert_eq!(status_of("c-slot1-done"), Some(ToolStatus::Ok));

    let nested_slot_count = open_view
        .transcript
        .entries()
        .iter()
        .filter(|e| matches!(e, TranscriptEntry::SubagentSlot { call_id, .. } if call_id == "c-nested-sub"))
        .count();
    let nested_failed_count = open_view
        .transcript
        .entries()
        .iter()
        .filter(|e| {
            matches!(
                e,
                TranscriptEntry::Tool { call_id: Some(cid), .. }
                    | TranscriptEntry::SubagentFailure { call_id: Some(cid), .. }
                    if cid == "c-nested-sub"
            )
        })
        .count();
    assert_eq!(
        nested_slot_count, 1,
        "inflight nested subagent tool must replay to SubagentSlot"
    );
    assert_eq!(
        nested_failed_count, 0,
        "placeholder Failed entry for inflight subagent tool must be removed"
    );
}

#[test]
fn duplicate_prompt_short_final_text_and_cancelled_multistep_turn_still_replay() {
    let reader = Arc::new(MockReloadTranscriptReader {
        items: std::sync::Mutex::new(vec![
            ConversationItem::user("continue"),
            ConversationItem::assistant("Done.", vec![]),
            // Latest turn started on disk with step 1 completed (tool_result only), later cancelled unpersisted:
            ConversationItem::user("CANCEL-TURN"),
            ConversationItem::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "c-step1".into(),
                    name: "bash".into(),
                    arguments: r#"{"command":"echo step1"}"#.into(),
                }],
            ),
            ConversationItem::tool_result("c-step1", "STEP1-DONE"),
        ]),
    });
    let mut v = TuiView::headless_for_test(100, 48);
    v.bind_subagent_reader(Some(Arc::clone(&reader) as Arc<dyn tools::AgentControl>));
    push_parent_row(&mut v);
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: running_snapshot(AgentStatus::Running),
    });

    // 1. Old persisted turn matching "continue" -> "Done."
    v.apply_event(&child_stream_event(SessionEvent::PromptStarted {
        prompt_id: "p-old".into(),
        text: "continue".into(),
        skill_name: None,
    }));
    v.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: "Done.".into(),
    }));
    v.apply_event(&child_stream_event(SessionEvent::TurnEnded {
        report: None,
        prompt_id: "p-old".into(),
        outcome: TurnOutcome::Completed {
            final_text: "Done.".into(),
        },
    }));

    // 2. Unpersisted turn reusing same prompt "continue" with DIFFERENT reply!
    v.apply_event(&child_stream_event(SessionEvent::PromptStarted {
        prompt_id: "p-dup-prompt".into(),
        text: "continue".into(),
        skill_name: None,
    }));
    v.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: "SECOND-CONTINUE-REPLY".into(),
    }));
    v.apply_event(&child_stream_event(SessionEvent::TurnEnded {
        report: None,
        prompt_id: "p-dup-prompt".into(),
        outcome: TurnOutcome::Completed {
            final_text: "SECOND-CONTINUE-REPLY".into(),
        },
    }));

    // 3. Unpersisted turn with new prompt reusing same short final_text "Done."
    v.apply_event(&child_stream_event(SessionEvent::PromptStarted {
        prompt_id: "p-dup-final".into(),
        text: "UNIQUE-SHORT-FINAL-PROMPT".into(),
        skill_name: None,
    }));
    v.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: "Done.".into(),
    }));
    v.apply_event(&child_stream_event(SessionEvent::TurnEnded {
        report: None,
        prompt_id: "p-dup-final".into(),
        outcome: TurnOutcome::Completed {
            final_text: "Done.".into(),
        },
    }));

    // 4. Multi-step turn with step 1 persisted on disk, step 2 + Cancelled unpersisted.
    v.apply_event(&child_stream_event(SessionEvent::PromptStarted {
        prompt_id: "p-cancel".into(),
        text: "CANCEL-TURN".into(),
        skill_name: None,
    }));
    v.apply_event(&child_stream_event(prepared(
        "c-step1",
        "bash",
        "echo step1",
    )));
    v.apply_event(&child_stream_event(finished(
        "c-step1",
        "bash",
        true,
        "STEP1-DONE",
    )));
    v.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: "STEP2-UNPERSISTED-TEXT".into(),
    }));
    v.apply_event(&child_stream_event(SessionEvent::TurnEnded {
        report: None,
        prompt_id: "p-cancel".into(),
        outcome: TurnOutcome::Cancelled,
    }));

    v.draw().expect("draw");
    open_selected_row(&mut v, OPEN_AGENT);
    let rendered = buffer_text(&v);
    assert!(rendered.contains("SECOND-CONTINUE-REPLY"), "{rendered}");
    assert!(rendered.contains("UNIQUE-SHORT-FINAL-PROMPT"), "{rendered}");
    assert!(rendered.contains("STEP2-UNPERSISTED-TEXT"), "{rendered}");
}

#[test]
fn fork_context_all_unclosed_parent_tools_stay_failed_not_running_on_reload_replay() {
    let reader = Arc::new(MockReloadTranscriptReader {
        items: std::sync::Mutex::new(vec![
            ConversationItem::user("parent-ask"),
            ConversationItem::assistant(
                "",
                vec![
                    protocol::ToolCall {
                        id: "c-parent-bash".into(),
                        name: "bash".into(),
                        arguments: r#"{"command":"sleep 5"}"#.into(),
                    },
                    protocol::ToolCall {
                        id: "c-parent-spawn".into(),
                        name: "spawn_agent".into(),
                        arguments: r#"{"task_name":"fork_child","message":"hi"}"#.into(),
                    },
                ],
            ),
            ConversationItem::TurnAborted(protocol::TurnAbortedItem {
                reason: "fork_boundary".into(),
            }),
            ConversationItem::user("child-wakeup"),
        ]),
    });
    let mut v = TuiView::headless_for_test(100, 32);
    v.bind_subagent_reader(Some(Arc::clone(&reader) as Arc<dyn tools::AgentControl>));
    push_parent_row(&mut v);
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: running_snapshot(AgentStatus::Running),
    });
    let mut unloaded = running_snapshot(AgentStatus::Completed);
    unloaded.resident = false;
    v.apply_event(&SessionEvent::SubagentUpdated { snapshot: unloaded });
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: running_snapshot(AgentStatus::Running),
    });
    v.apply_event(&child_stream_event(SessionEvent::PromptStarted {
        prompt_id: "p-wake".into(),
        text: "child-wakeup".into(),
        skill_name: None,
    }));
    v.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: "CHILD-REPLY".into(),
    }));

    v.draw().expect("draw");
    open_selected_row(&mut v, OPEN_AGENT);
    let open_view = v.subagent_view_stack.last().expect("open child view");

    assert!(
        open_view.transcript.entries().iter().any(|e| matches!(
            e,
            TranscriptEntry::Tool { call_id: Some(cid), status: ToolStatus::Failed, .. }
                if cid == "c-parent-bash"
        )),
        "inherited parent bash call before fork_boundary must remain Failed, not Running"
    );
    assert!(
        open_view.transcript.entries().iter().any(|e| matches!(
            e,
            TranscriptEntry::SubagentFailure { call_id: Some(cid), .. }
                if cid == "c-parent-spawn"
        )),
        "inherited parent spawn_agent call before fork_boundary must not be removed"
    );
    assert!(
        open_view.transcript.entries().iter().any(|e| matches!(
            e,
            TranscriptEntry::Assistant { text, .. } if text.contains("CHILD-REPLY")
        )),
        "active child reply must still replay"
    );
}

#[test]
fn mid_turn_interjection_cancelled_turn_duplicate_and_persist_sample_replay_align() {
    // 1. Mid-turn interjection + AgentMessage inside multi-step turn must not split turn_window_end;
    //    preceding Cancelled turn followed by next turn on disk must align cleanly;
    //    duplicate prompt ("continue" -> "Done.") already on disk must not eat an unpersisted second "continue" -> "Done."!
    let reader = Arc::new(MockReloadTranscriptReader {
        items: std::sync::Mutex::new(vec![
            // Persisted Turn 1: continue -> Done.
            ConversationItem::user("continue"),
            ConversationItem::assistant("Done.", vec![]),
            // Persisted Cancelled Turn 2 (superseded by Turn 3 on disk; no TurnAborted written on cancel).
            ConversationItem::user("cancelled-old"),
            ConversationItem::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "c-canc-1".into(),
                    name: "bash".into(),
                    arguments: r#"{"command":"echo canc"}"#.into(),
                }],
            ),
            ConversationItem::tool_result("c-canc-1", "CANC-OUT"),
            // Persisted Turn 3: mid-turn AgentMessage + interjection between step1 & final text.
            ConversationItem::user("multi-step"),
            ConversationItem::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "c-ms-1".into(),
                    name: "bash".into(),
                    arguments: r#"{"command":"echo ms"}"#.into(),
                }],
            ),
            ConversationItem::tool_result("c-ms-1", "MS-OUT"),
            ConversationItem::AgentMessage(protocol::AgentMessageItem {
                notice_seq: 1,
                message_id: "m-mid".into(),
                sender_session_id: "gc".into(),
                sender_path: "/root/child/gc".into(),
                recipient_session_id: "s".into(),
                recipient_path: "/root/child".into(),
                kind: protocol::AgentMessageKind::TurnResult,
                turn_id: Some("t-gc".into()),
                status: Some(protocol::AgentTurnStatus::Completed),
                body: "gc-done".into(),
                background_tasks: None,
                truncated: false,
            }),
            ConversationItem::interjection_user("mid-steer"),
            ConversationItem::assistant("FINAL-MULTISTEP-ONCE", vec![]),
        ]),
    });
    let mut v = TuiView::headless_for_test(100, 48);
    v.bind_subagent_reader(Some(Arc::clone(&reader) as Arc<dyn tools::AgentControl>));
    push_parent_row(&mut v);
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: running_snapshot(AgentStatus::Running),
    });
    let mut unloaded = running_snapshot(AgentStatus::Completed);
    unloaded.resident = false;
    v.apply_event(&SessionEvent::SubagentUpdated { snapshot: unloaded });
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: running_snapshot(AgentStatus::Running),
    });

    // Turn 1: persisted
    v.apply_event(&child_stream_event(SessionEvent::PromptStarted {
        prompt_id: "p1".into(),
        text: "continue".into(),
        skill_name: None,
    }));
    v.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: "Done.".into(),
    }));
    v.apply_event(&child_stream_event(SessionEvent::TurnEnded {
        report: None,
        prompt_id: "p1".into(),
        outcome: TurnOutcome::Completed {
            final_text: "Done.".into(),
        },
    }));
    // Turn 2: cancelled before Turn 3 started
    v.apply_event(&child_stream_event(SessionEvent::PromptStarted {
        prompt_id: "p2".into(),
        text: "cancelled-old".into(),
        skill_name: None,
    }));
    v.apply_event(&child_stream_event(prepared(
        "c-canc-1",
        "bash",
        "echo canc",
    )));
    v.apply_event(&child_stream_event(finished(
        "c-canc-1", "bash", true, "CANC-OUT",
    )));
    v.apply_event(&child_stream_event(SessionEvent::TurnEnded {
        report: None,
        prompt_id: "p2".into(),
        outcome: TurnOutcome::Cancelled,
    }));
    // Turn 3: multi-step persisted
    v.apply_event(&child_stream_event(SessionEvent::PromptStarted {
        prompt_id: "p3".into(),
        text: "multi-step".into(),
        skill_name: None,
    }));
    v.apply_event(&child_stream_event(prepared("c-ms-1", "bash", "echo ms")));
    v.apply_event(&child_stream_event(finished(
        "c-ms-1", "bash", true, "MS-OUT",
    )));
    v.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: "FINAL-MULTISTEP-ONCE".into(),
    }));
    v.apply_event(&child_stream_event(SessionEvent::TurnEnded {
        report: None,
        prompt_id: "p3".into(),
        outcome: TurnOutcome::Completed {
            final_text: "FINAL-MULTISTEP-ONCE".into(),
        },
    }));
    // Turn 4 (unpersisted): same prompt & same short final_text "Done.", PLUS unpersisted promptless Empty wake
    v.apply_event(&child_stream_event(SessionEvent::PromptStarted {
        prompt_id: "p4-dup".into(),
        text: "continue".into(),
        skill_name: None,
    }));
    v.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: "Done.".into(),
    }));
    v.apply_event(&child_stream_event(SessionEvent::TurnEnded {
        report: None,
        prompt_id: "p4-dup".into(),
        outcome: TurnOutcome::Completed {
            final_text: "Done.".into(),
        },
    }));
    v.apply_event(&child_stream_event(SessionEvent::TurnEnded {
        report: None,
        prompt_id: "p5-empty-wake".into(),
        outcome: TurnOutcome::Empty,
    }));

    v.draw().expect("draw");
    open_selected_row(&mut v, OPEN_AGENT);
    let open_view = v.subagent_view_stack.last().expect("open child view");

    let final_ms_count = open_view
        .transcript
        .entries()
        .iter()
        .filter(|e| matches!(e, TranscriptEntry::Assistant { text, .. } if text == "FINAL-MULTISTEP-ONCE"))
        .count();
    assert_eq!(
        final_ms_count, 1,
        "already-persisted multi-step turn with mid-turn AgentMessage/interjection must not duplicate final text"
    );
    let multi_step_prompt_count = open_view
        .transcript
        .entries()
        .iter()
        .filter(|e| matches!(e, TranscriptEntry::User { text, .. } if text == "multi-step"))
        .count();
    assert_eq!(multi_step_prompt_count, 1, "Turn 3 prompt must appear once");
    let done_count = open_view
        .transcript
        .entries()
        .iter()
        .filter(|e| matches!(e, TranscriptEntry::Assistant { text, .. } if text == "Done."))
        .count();
    assert_eq!(
        done_count, 2,
        "unpersisted duplicate Turn 4 (continue -> Done.) must replay instead of matching Turn 1"
    );

    // 2. persist_sample_response window before TurnEnded/ToolCallPrepared must not duplicate prompt or reply.
    let reader2 = Arc::new(MockReloadTranscriptReader {
        items: std::sync::Mutex::new(vec![
            ConversationItem::user("sample-window"),
            ConversationItem::assistant("PERSISTED-BEFORE-END", vec![]),
        ]),
    });
    let mut v2 = TuiView::headless_for_test(100, 32);
    v2.bind_subagent_reader(Some(Arc::clone(&reader2) as Arc<dyn tools::AgentControl>));
    push_parent_row(&mut v2);
    v2.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: running_snapshot(AgentStatus::Running),
    });
    let mut unloaded2 = running_snapshot(AgentStatus::Completed);
    unloaded2.resident = false;
    v2.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: unloaded2,
    });
    v2.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: running_snapshot(AgentStatus::Running),
    });
    v2.apply_event(&child_stream_event(SessionEvent::PromptStarted {
        prompt_id: "p-win".into(),
        text: "sample-window".into(),
        skill_name: None,
    }));
    v2.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: "PERSISTED-BEFORE-END".into(),
    }));
    v2.draw().expect("draw");
    open_selected_row(&mut v2, OPEN_AGENT);
    let open2 = v2.subagent_view_stack.last().expect("open child view");
    let win_user_count = open2
        .transcript
        .entries()
        .iter()
        .filter(|e| matches!(e, TranscriptEntry::User { text, .. } if text == "sample-window"))
        .count();
    let win_asst_count = open2
        .transcript
        .entries()
        .iter()
        .filter(|e| matches!(e, TranscriptEntry::Assistant { text, .. } if text == "PERSISTED-BEFORE-END"))
        .count();
    assert_eq!(
        win_user_count, 1,
        "prompt already on disk before TurnEnded must not duplicate"
    );
    assert_eq!(
        win_asst_count, 1,
        "reply already on disk before TurnEnded must not duplicate"
    );
}

fn reloaded_child_at_stream_start(items: Vec<ConversationItem>) -> TuiView {
    let reader = Arc::new(MockReloadTranscriptReader {
        items: std::sync::Mutex::new(items),
    });
    let mut v = TuiView::headless_for_test(100, 32);
    v.bind_subagent_reader(Some(reader));
    push_parent_row(&mut v);
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: running_snapshot(AgentStatus::Running),
    });
    let mut unloaded = running_snapshot(AgentStatus::Completed);
    unloaded.resident = false;
    v.apply_event(&SessionEvent::SubagentUpdated { snapshot: unloaded });
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: running_snapshot(AgentStatus::Running),
    });

    v.apply_event(&child_stream_event(SessionEvent::PromptStarted {
        prompt_id: "p-dup-live".into(),
        text: "go".into(),
        skill_name: None,
    }));
    v.apply_event(&child_stream_event(SessionEvent::StreamStarted));
    v
}

const CHILD_FAILURE: &str =
    "\x1b[31mrequest timed out\x1b[0m api_key=sk-live-SECRET\nAuthorization: Bearer PRIVATE-TOKEN\n\
     -----BEGIN PRIVATE KEY-----\r\nQUJDREVGQUJDREVGQUJDREVGQUJDREVG\r\n-----END PRIVATE KEY-----";

fn child_failure_event(prompt_id: &str) -> SessionEvent {
    child_stream_event(SessionEvent::TurnEnded {
        report: None,
        prompt_id: prompt_id.into(),
        outcome: TurnOutcome::Error {
            message: CHILD_FAILURE.into(),
        },
    })
}

fn assert_child_failures(v: &TuiView, count: usize) {
    let detail = buffer_text(v);
    assert!(!detail.contains("QUJDREVG"));
    assert_eq!(
        detail.matches("request timed out").count(),
        count,
        "{detail}"
    );
    assert!(!detail.contains("SECRET") && !detail.contains("PRIVATE-TOKEN"));
    let errors: Vec<_> = v
        .active_subagent_view()
        .unwrap()
        .transcript
        .entries()
        .iter()
        .filter_map(|entry| match entry {
            TranscriptEntry::System {
                text,
                kind: SystemKind::Error,
                ..
            } => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(errors.len(), count);
    for text in errors {
        assert!(text.contains("request timed out"));
        assert!(!text.contains("QUJDREVG"));
        assert!(!text.contains("SECRET") && !text.contains("PRIVATE-TOKEN"));
        assert!(!text.contains("[31m") && !text.chars().any(char::is_control));
    }
}

#[test]
fn subagent_detail_shows_one_redacted_failure_per_turn_live_and_on_reopen() {
    let mut v = TuiView::headless_for_test(100, 24);
    v.set_subagents(&[running_snapshot(AgentStatus::Running)]);
    v.open_live_subagent(OPEN_AGENT.into());
    for (index, prompt_id) in ["turn-1", "turn-2"].into_iter().enumerate() {
        v.apply_event(&child_stream_event(SessionEvent::PromptStarted {
            prompt_id: prompt_id.into(),
            text: "try again".into(),
            skill_name: None,
        }));
        let failure = child_failure_event(prompt_id);
        v.apply_event(&failure);
        v.apply_event(&failure);
        v.draw().unwrap();
        assert_child_failures(&v, index + 1);
    }
    let mut failed = running_snapshot(AgentStatus::Errored);
    failed.last_turn_id = Some("turn-2".into());
    failed.message = Some(CHILD_FAILURE.into());
    v.apply_event(&SessionEvent::SubagentUpdated { snapshot: failed });
    v.close_subagent_view();
    v.draw().unwrap();
    assert!(!buffer_has(&v, "request timed out"));
    v.open_live_subagent(OPEN_AGENT.into());
    v.draw().unwrap();
    assert_child_failures(&v, 2);
}

#[test]
fn subagent_detail_replays_consecutive_failures_once_after_each_persisted_prompt() {
    let mut v = reloaded_child_at_stream_start(vec![
        ConversationItem::user("go"),
        ConversationItem::user("retry"),
    ]);
    v.apply_event(&child_failure_event("p-dup-live"));
    v.apply_event(&child_stream_event(SessionEvent::PromptStarted {
        prompt_id: "next".into(),
        text: "retry".into(),
        skill_name: None,
    }));
    v.apply_event(&child_failure_event("next"));
    v.draw().unwrap();
    open_selected_row(&mut v, OPEN_AGENT);
    assert_child_failures(&v, 2);
    assert_eq!(
        child_replay_parts(&v),
        ["go", "<failure>", "retry", "<failure>"]
    );
}

fn child_replay_parts(v: &TuiView) -> Vec<&str> {
    v.active_subagent_view()
        .unwrap()
        .transcript
        .entries()
        .iter()
        .filter_map(|entry| match entry {
            TranscriptEntry::User { text, .. } | TranscriptEntry::Assistant { text, .. } => {
                Some(text.as_str())
            }
            TranscriptEntry::System {
                kind: SystemKind::Error,
                ..
            } => Some("<failure>"),
            _ => None,
        })
        .collect()
}

#[test]
fn subagent_detail_keeps_the_error_before_an_identical_live_retry() {
    for retry_persisted in [false, true] {
        let mut items = vec![ConversationItem::user("go")];
        if retry_persisted {
            items.push(ConversationItem::user("go"));
        }
        let mut v = reloaded_child_at_stream_start(items);
        v.apply_event(&child_failure_event("p-dup-live"));
        v.apply_event(&child_stream_event(SessionEvent::PromptStarted {
            prompt_id: "next".into(),
            text: "go".into(),
            skill_name: None,
        }));
        v.apply_event(&child_stream_event(SessionEvent::TextDelta {
            text: "two".into(),
        }));
        v.draw().unwrap();
        open_selected_row(&mut v, OPEN_AGENT);
        assert_child_failures(&v, 1);
        assert_eq!(child_replay_parts(&v), ["go", "<failure>", "go", "two"]);
    }
}

#[test]
fn subagent_detail_merges_each_failed_stream_with_its_own_persisted_prompt() {
    for retry_output in [false, true] {
        let mut v = reloaded_child_at_stream_start(vec![
            ConversationItem::user("go"),
            ConversationItem::user("retry"),
        ]);
        v.apply_event(&child_stream_event(SessionEvent::TextDelta {
            text: "one".into(),
        }));
        v.apply_event(&child_failure_event("p-dup-live"));
        v.apply_event(&child_stream_event(SessionEvent::PromptStarted {
            prompt_id: "next".into(),
            text: "retry".into(),
            skill_name: None,
        }));
        let mut expected = vec!["go", "one", "<failure>", "retry"];
        if retry_output {
            v.apply_event(&child_stream_event(SessionEvent::TextDelta {
                text: "two".into(),
            }));
            expected.push("two");
        }
        v.apply_event(&child_failure_event("next"));
        expected.push("<failure>");
        v.draw().unwrap();
        open_selected_row(&mut v, OPEN_AGENT);
        assert_child_failures(&v, 2);
        assert_eq!(child_replay_parts(&v), expected);
    }
}

#[test]
fn subagent_detail_keeps_an_interrupted_sample_after_a_persisted_sample() {
    let mut v = reloaded_child_at_stream_start(vec![
        ConversationItem::user("go"),
        ConversationItem::assistant("saved", vec![]),
        ConversationItem::user("retry"),
    ]);
    for text in ["saved", "partial"] {
        v.apply_event(&child_stream_event(SessionEvent::StreamStarted));
        v.apply_event(&child_stream_event(SessionEvent::TextDelta {
            text: text.into(),
        }));
    }
    v.apply_event(&child_failure_event("p-dup-live"));
    v.apply_event(&child_stream_event(SessionEvent::PromptStarted {
        prompt_id: "next".into(),
        text: "retry".into(),
        skill_name: None,
    }));
    v.apply_event(&child_failure_event("next"));
    v.draw().unwrap();
    open_selected_row(&mut v, OPEN_AGENT);
    assert_eq!(
        child_replay_parts(&v),
        ["go", "saved", "partial", "<failure>", "retry", "<failure>"]
    );
}

#[test]
fn subagent_detail_keeps_the_interruption_after_a_saved_tool_result() {
    let mut v = reloaded_child_at_stream_start(vec![
        ConversationItem::user("go"),
        ConversationItem::assistant(
            "checking",
            vec![protocol::ToolCall {
                id: "check".into(),
                name: "bash".into(),
                arguments: r#"{"command":"echo saved"}"#.into(),
            }],
        ),
        ConversationItem::tool_result("check", "saved"),
        ConversationItem::user("retry"),
    ]);
    v.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: "checking".into(),
    }));
    v.apply_event(&child_stream_event(prepared("check", "bash", "echo saved")));
    v.apply_event(&child_stream_event(finished(
        "check", "bash", true, "saved",
    )));
    v.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: "interrupted".into(),
    }));
    v.apply_event(&child_failure_event("p-dup-live"));
    v.apply_event(&child_stream_event(SessionEvent::PromptStarted {
        prompt_id: "next".into(),
        text: "retry".into(),
        skill_name: None,
    }));
    v.apply_event(&child_failure_event("next"));
    v.draw().unwrap();
    open_selected_row(&mut v, OPEN_AGENT);
    assert_eq!(
        child_replay_parts(&v),
        [
            "go",
            "checking",
            "interrupted",
            "<failure>",
            "retry",
            "<failure>"
        ]
    );
    let entries = v.active_subagent_view().unwrap().transcript.entries();
    assert!(matches!(
        entries.get(2),
        Some(TranscriptEntry::Tool { output, .. }) if output == "saved"
    ));
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(entry, TranscriptEntry::Tool { .. }))
            .count(),
        1
    );
}

#[test]
fn subagent_detail_keeps_the_failure_when_partial_output_is_already_on_disk() {
    let mut v = reloaded_child_at_stream_start(vec![
        ConversationItem::user("go"),
        ConversationItem::assistant("partial output", vec![]),
    ]);
    v.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: "partial output".into(),
    }));
    v.apply_event(&child_failure_event("p-dup-live"));
    v.draw().unwrap();
    open_selected_row(&mut v, OPEN_AGENT);
    assert_child_failures(&v, 1);
    let detail = buffer_text(&v);
    assert_eq!(detail.matches("partial output").count(), 1, "{detail}");
    assert!(detail.find("partial output").unwrap() < detail.find("request timed out").unwrap());
}

#[test]
fn subagent_detail_replays_a_failure_before_the_next_persisted_reply() {
    check_replayed_failure_order(false);
}

#[test]
fn subagent_detail_preserves_failure_order_across_a_persisted_tool_call() {
    check_replayed_failure_order(true);
}

fn check_replayed_failure_order(with_tool: bool) {
    let mut items = vec![
        ConversationItem::user("go"),
        ConversationItem::assistant("partial output", vec![]),
        ConversationItem::user("retry"),
    ];
    if with_tool {
        items.push(ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                id: "check".into(),
                name: "read_file".into(),
                arguments: r#"{"path":"notes.txt"}"#.into(),
            }],
        ));
        items.push(ConversationItem::tool_result("check", "saved contents"));
    }
    items.push(ConversationItem::assistant("recovered", vec![]));
    let mut v = reloaded_child_at_stream_start(items);
    v.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: "partial output".into(),
    }));
    v.apply_event(&child_failure_event("p-dup-live"));
    v.apply_event(&child_stream_event(SessionEvent::PromptStarted {
        prompt_id: "next".into(),
        text: "retry".into(),
        skill_name: None,
    }));
    v.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: "recovered".into(),
    }));
    v.apply_event(&child_stream_event(SessionEvent::TurnEnded {
        report: None,
        prompt_id: "next".into(),
        outcome: TurnOutcome::Completed {
            final_text: "recovered".into(),
        },
    }));
    v.draw().unwrap();
    open_selected_row(&mut v, OPEN_AGENT);
    assert_child_failures(&v, 1);
    let detail = buffer_text(&v);
    assert_eq!(detail.matches("recovered").count(), 1, "{detail}");
    let failure = detail.find("request timed out").unwrap();
    assert!(detail.find("partial output").unwrap() < failure, "{detail}");
    assert!(failure < detail.find("retry").unwrap(), "{detail}");
    if with_tool {
        assert_eq!(detail.matches("notes.txt").count(), 1, "{detail}");
    }
}

#[test]
fn subagent_detail_restores_a_redacted_failure_from_an_unloaded_snapshot() {
    let mut v = TuiView::headless_for_test(100, 24);
    v.bind_subagent_reader(Some(Arc::new(MockReloadTranscriptReader {
        items: std::sync::Mutex::new(vec![ConversationItem::user("check the build")]),
    })));
    push_parent_row(&mut v);
    let mut failed = running_snapshot(AgentStatus::Errored);
    failed.resident = false;
    failed.message = Some(CHILD_FAILURE.into());
    v.apply_event(&SessionEvent::SubagentUpdated { snapshot: failed });
    v.draw().unwrap();
    open_selected_row(&mut v, OPEN_AGENT);
    assert!(!v.active_subagent_view().unwrap().is_live());
    assert!(buffer_has(&v, "check the build"));
    assert_child_failures(&v, 1);
}

#[test]
fn subagent_detail_keeps_a_live_failure_when_frozen_and_upgraded_in_place() {
    for via_list in [false, true] {
        let reader = Arc::new(MockReloadTranscriptReader {
            items: std::sync::Mutex::new(vec![ConversationItem::user("check the build")]),
        });
        let mut v = TuiView::headless_for_test(100, 32);
        v.bind_subagent_reader(Some(Arc::clone(&reader) as Arc<dyn tools::AgentControl>));
        push_parent_row(&mut v);
        v.set_subagents(&[running_snapshot(AgentStatus::Running)]);
        v.draw().unwrap();
        open_selected_row(&mut v, OPEN_AGENT);
        v.apply_event(&child_failure_event("turn-1"));
        v.draw().unwrap();
        assert_child_failures(&v, 1);

        let mut failed = running_snapshot(AgentStatus::Errored);
        failed.resident = false;
        failed.message = Some(CHILD_FAILURE.into());
        if via_list {
            v.set_subagents(std::slice::from_ref(&failed));
        } else {
            v.apply_event(&SessionEvent::SubagentUpdated {
                snapshot: failed.clone(),
            });
        }
        v.apply_event(&SessionEvent::SubagentUpdated { snapshot: failed });
        v.draw().unwrap();
        assert!(!v.active_subagent_view().unwrap().is_live());
        assert_child_failures(&v, 1);

        reader
            .items
            .lock()
            .unwrap()
            .push(ConversationItem::user("retry"));
        let mut running = running_snapshot(AgentStatus::Running);
        running.active_turn_id = Some("turn-2".into());
        v.apply_event(&SessionEvent::SubagentUpdated { snapshot: running });
        v.upgrade_replayed_subagent_view_to_live(OPEN_AGENT_SID, OPEN_AGENT);
        v.draw().unwrap();
        assert!(v.active_subagent_view().unwrap().is_live());
        assert_child_failures(&v, 1);
        let expected = ["check the build", "<failure>", "retry"];
        assert_eq!(child_replay_parts(&v), expected);
        v.apply_event(&child_failure_event("turn-1"));
        assert_eq!(child_replay_parts(&v), expected);
        v.close_subagent_view();
        v.open_live_subagent(OPEN_AGENT.into());
        v.draw().unwrap();
        assert_child_failures(&v, 1);
        assert_eq!(child_replay_parts(&v), expected);
    }
}

#[test]
fn subagent_detail_does_not_reuse_a_frozen_prompt_for_a_live_retry() {
    let mut v = TuiView::headless_for_test(100, 32);
    v.bind_subagent_reader(Some(Arc::new(MockReloadTranscriptReader {
        items: std::sync::Mutex::new(vec![ConversationItem::user("go")]),
    })));
    v.set_subagents(&[running_snapshot(AgentStatus::Running)]);
    v.open_live_subagent(OPEN_AGENT.into());
    v.apply_event(&child_stream_event(SessionEvent::PromptStarted {
        prompt_id: "turn-1".into(),
        text: "go".into(),
        skill_name: None,
    }));
    v.apply_event(&child_failure_event("turn-1"));
    let mut failed = running_snapshot(AgentStatus::Errored);
    failed.resident = false;
    v.apply_event(&SessionEvent::SubagentUpdated { snapshot: failed });
    let mut running = running_snapshot(AgentStatus::Running);
    running.active_turn_id = Some("turn-2".into());
    v.apply_event(&SessionEvent::SubagentUpdated { snapshot: running });
    v.apply_event(&child_stream_event(SessionEvent::PromptStarted {
        prompt_id: "turn-2".into(),
        text: "go".into(),
        skill_name: None,
    }));
    v.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: "two".into(),
    }));
    v.upgrade_replayed_subagent_view_to_live(OPEN_AGENT_SID, OPEN_AGENT);
    assert_eq!(child_replay_parts(&v), ["go", "<failure>", "go", "two"]);
}

#[test]
fn subagent_detail_keeps_snapshot_failure_through_upgrade_retry_and_reopen() {
    let reader = Arc::new(MockReloadTranscriptReader {
        items: std::sync::Mutex::new(vec![ConversationItem::user("check the build")]),
    });
    let mut v = TuiView::headless_for_test(100, 32);
    v.bind_subagent_reader(Some(Arc::clone(&reader) as Arc<dyn tools::AgentControl>));
    push_parent_row(&mut v);
    v.set_subagents(&[running_snapshot(AgentStatus::Running)]);
    let mut failed = running_snapshot(AgentStatus::Errored);
    failed.resident = false;
    failed.message = Some(CHILD_FAILURE.into());
    let unloaded = SessionEvent::SubagentUpdated {
        snapshot: failed.clone(),
    };
    v.apply_event(&unloaded);
    v.draw().unwrap();
    open_selected_row(&mut v, OPEN_AGENT);
    assert_child_failures(&v, 1);

    v.apply_event(&unloaded);
    v.set_subagents(&[failed]);
    let mut running = running_snapshot(AgentStatus::Running);
    running.active_turn_id = Some("turn-2".into());
    v.apply_event(&SessionEvent::SubagentUpdated { snapshot: running });
    v.upgrade_replayed_subagent_view_to_live(OPEN_AGENT_SID, OPEN_AGENT);
    v.draw().unwrap();
    assert!(v.active_subagent_view().unwrap().is_live());
    assert_child_failures(&v, 1);

    v.apply_event(&child_failure_event("turn-1"));
    v.apply_event(&child_stream_event(SessionEvent::PromptStarted {
        prompt_id: "turn-2".into(),
        text: "try again".into(),
        skill_name: None,
    }));
    v.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: "recovered".into(),
    }));
    v.apply_event(&child_stream_event(SessionEvent::TurnEnded {
        report: None,
        prompt_id: "turn-2".into(),
        outcome: TurnOutcome::Completed {
            final_text: "recovered".into(),
        },
    }));
    reader.items.lock().unwrap().extend([
        ConversationItem::user("try again"),
        ConversationItem::assistant("recovered", vec![]),
    ]);
    v.draw().unwrap();
    assert_child_failures(&v, 1);
    v.close_subagent_view();
    v.open_live_subagent(OPEN_AGENT.into());
    v.draw().unwrap();
    assert_child_failures(&v, 1);
    let detail = buffer_text(&v);
    for text in ["check the build", "try again", "recovered"] {
        assert_eq!(detail.matches(text).count(), 1, "{detail}");
    }
    let failure = detail.find("request timed out").unwrap();
    assert!(
        detail.find("check the build").unwrap() < failure,
        "{detail}"
    );
    assert!(failure < detail.find("try again").unwrap(), "{detail}");

    v.close_subagent_view();
    let mut replacement = running_snapshot(AgentStatus::Running);
    replacement.session_id = deterministic_uuid("replacement");
    v.set_subagents(&[replacement]);
    v.open_live_subagent(OPEN_AGENT.into());
    v.draw().unwrap();
    assert_child_failures(&v, 0);
}

#[test]
fn subagent_detail_shows_validation_failure_once_without_repeating_raw_output() {
    for snapshot_first in [true, false] {
        let mut v = TuiView::headless_for_test(140, 24);
        let mut running = running_snapshot(AgentStatus::Running);
        running.active_turn_id = Some("invalid-json".into());
        v.set_subagents(&[running]);
        v.open_live_subagent(OPEN_AGENT.into());
        v.apply_event(&child_stream_event(SessionEvent::PromptStarted {
            prompt_id: "invalid-json".into(),
            text: "review".into(),
            skill_name: None,
        }));
        v.apply_event(&child_stream_event(SessionEvent::TextDelta {
            text: "not-json".into(),
        }));
        let mut failed = running_snapshot(AgentStatus::Errored);
        failed.last_turn_id = Some("invalid-json".into());
        failed.message = Some(
            "Structured output validation failed for role 'reviewer': expected object \
             api_key=sk-live-SECRET\nRaw output:\nnot-json"
                .into(),
        );
        let update = SessionEvent::SubagentUpdated { snapshot: failed };
        let completed = child_stream_event(SessionEvent::TurnEnded {
            report: None,
            prompt_id: "invalid-json".into(),
            outcome: TurnOutcome::Completed {
                final_text: "not-json".into(),
            },
        });
        if snapshot_first {
            v.apply_event(&update);
            v.apply_event(&completed);
        } else {
            v.apply_event(&completed);
            let mut stale = running_snapshot(AgentStatus::Errored);
            stale.last_turn_id = Some("other-turn".into());
            stale.message = Some("unrelated error".into());
            v.apply_event(&SessionEvent::SubagentUpdated { snapshot: stale });
            v.apply_event(&update);
        }
        for reopen in [false, true] {
            if reopen {
                v.apply_event(&update);
                v.close_subagent_view();
                v.open_live_subagent(OPEN_AGENT.into());
            }
            v.draw().unwrap();
            let detail = buffer_text(&v);
            assert_eq!(detail.matches("not-json").count(), 1, "{detail}");
            assert_eq!(detail.matches("expected object").count(), 1, "{detail}");
            assert!(!detail.contains("SECRET") && !detail.contains("Raw output"));
            let entries = v.active_subagent_view().unwrap().transcript.entries();
            let errors: Vec<_> = entries
                .iter()
                .filter_map(|entry| match entry {
                    TranscriptEntry::System {
                        kind: SystemKind::Error,
                        text,
                        ..
                    } => Some(text),
                    _ => None,
                })
                .collect();
            assert_eq!(errors.len(), 1);
            assert!(errors[0].contains("validation failed"));
            assert!(errors[0].contains("expected object"));
            for excluded in ["not-json", "Raw output", "SECRET"] {
                assert!(!errors[0].contains(excluded), "{errors:?}");
            }
        }
    }
}

#[test]
fn subagent_replay_forward_cursor_does_not_swallow_duplicate_live_progress() {
    let mut v = reloaded_child_at_stream_start(vec![
        ConversationItem::user("go"),
        ConversationItem::assistant("still working", vec![]),
    ]);
    v.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: "still working".into(),
    }));
    v.apply_event(&child_stream_event(SessionEvent::StreamStarted));
    v.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: "still working".into(),
    }));

    v.draw().expect("draw");
    open_selected_row(&mut v, OPEN_AGENT);
    let open_view = v.subagent_view_stack.last().expect("open child view");
    let assistants: Vec<(&str, bool)> = open_view
        .transcript
        .entries()
        .iter()
        .filter_map(|e| match e {
            TranscriptEntry::Assistant { text, live, .. } => Some((text.as_str(), *live)),
            _ => None,
        })
        .collect();
    assert_eq!(
        assistants,
        vec![("still working", false), ("still working", true)],
        "first persisted stream must be skipped while duplicate live progress stream replays"
    );
}

#[test]
fn subagent_replay_restores_encrypted_thought_before_answer_and_keeps_repeated_stream() {
    for include_hosted_tool in [false, true] {
        let scope = protocol::ProviderScope::new(protocol::ApiBackend::Responses, "test", "model");
        let mut items = vec![
            ConversationItem::user("go"),
            ConversationItem::Reasoning(protocol::ReasoningItem {
                scope: scope.clone(),
                encrypted: Some("opaque".into()),
                text: None,
                raw: None,
                id: None,
                duration_ms: Some(42),
            }),
        ];
        if include_hosted_tool {
            items.push(ConversationItem::BackendToolCall(
                protocol::BackendToolCallItem {
                    scope,
                    id: "ws_1".into(),
                    name: "web_search_call".into(),
                    raw: protocol::ProviderRawItem::new(
                        r#"{"type":"web_search_call","id":"ws_1"}"#.into(),
                    )
                    .unwrap(),
                    summary: None,
                },
            ));
        }
        items.push(ConversationItem::assistant("answer", vec![]));
        let mut v = reloaded_child_at_stream_start(items);
        v.apply_event(&child_stream_event(SessionEvent::ReasoningDelta {
            text: "thinking".into(),
        }));
        v.apply_event(&child_stream_event(SessionEvent::TextDelta {
            text: "answer".into(),
        }));
        v.apply_event(&child_stream_event(SessionEvent::StreamStarted));

        v.draw().expect("draw");
        open_selected_row(&mut v, OPEN_AGENT);
        let entries = v.active_subagent_view().unwrap().transcript.entries();
        assert!(
            matches!(entries, [
            TranscriptEntry::User { text: prompt, .. },
            TranscriptEntry::Thought { text: Some(reason), duration: Some(duration), live: false, .. },
            TranscriptEntry::Assistant { text: answer, live: false, .. },
        ] if prompt == "go" && reason == "thinking" && duration.as_millis() == 42 && answer == "answer"),
            "{entries:?}"
        );

        v.apply_event(&child_stream_event(SessionEvent::TextDelta {
            text: "answer".into(),
        }));
        v.open_live_subagent(OPEN_AGENT.to_string());
        let entries = v.active_subagent_view().unwrap().transcript.entries();
        assert!(
            matches!(entries, [
            TranscriptEntry::User { .. }, TranscriptEntry::Thought { .. },
            TranscriptEntry::Assistant { text: first, live: false, .. },
            TranscriptEntry::Assistant { text: second, live: true, .. },
        ] if first == "answer" && second == "answer"),
            "{entries:?}"
        );
    }
}

#[test]
fn subagent_window_matches_turn_accepts_multi_phase_split_assistant_items() {
    let items = vec![
        ConversationItem::user("go"),
        ConversationItem::assistant_with_phase(
            "Checking.",
            vec![],
            Some(protocol::AssistantPhase::Commentary),
        ),
        ConversationItem::assistant_with_phase(
            "Ready.",
            vec![],
            Some(protocol::AssistantPhase::FinalAnswer),
        ),
    ];
    let reader = Arc::new(MockReloadTranscriptReader {
        items: std::sync::Mutex::new(items),
    });
    let mut v = TuiView::headless_for_test(100, 32);
    v.bind_subagent_reader(Some(Arc::clone(&reader) as Arc<dyn tools::AgentControl>));
    push_parent_row(&mut v);
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: running_snapshot(AgentStatus::Running),
    });
    let mut unloaded = running_snapshot(AgentStatus::Completed);
    unloaded.resident = false;
    v.apply_event(&SessionEvent::SubagentUpdated { snapshot: unloaded });
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: running_snapshot(AgentStatus::Running),
    });

    let turn_events = vec![
        SessionEvent::PromptStarted {
            prompt_id: "p-phase".into(),
            text: "go".into(),
            skill_name: None,
        },
        SessionEvent::StreamStarted,
        SessionEvent::TextDelta {
            text: "Checking.".into(),
        },
        SessionEvent::TextDelta {
            text: "Ready.".into(),
        },
        SessionEvent::TurnEnded {
            report: None,
            prompt_id: "p-phase".into(),
            outcome: TurnOutcome::Completed {
                final_text: "Checking.Ready.".into(),
            },
        },
    ];
    for ev in &turn_events {
        v.apply_event(&child_stream_event(ev.clone()));
    }
    assert!(matches!(
        super::subagent_transcript::check_turn_slice_persisted(
            &reader.items.lock().unwrap(),
            &turn_events,
            1,
        ),
        super::subagent_transcript::TurnPersistMatch::Persisted
    ));

    v.draw().expect("draw");
    open_selected_row(&mut v, OPEN_AGENT);
    let open_view = v.subagent_view_stack.last().expect("open child view");
    let user_count = open_view
        .transcript
        .entries()
        .iter()
        .filter(|e| matches!(e, TranscriptEntry::User { text, .. } if text == "go"))
        .count();
    let assistants: Vec<(&str, bool)> = open_view
        .transcript
        .entries()
        .iter()
        .filter_map(|e| match e {
            TranscriptEntry::Assistant { text, live, .. } => Some((text.as_str(), *live)),
            _ => None,
        })
        .collect();
    assert_eq!(user_count, 1, "persisted user prompt must appear once");
    assert_eq!(
        assistants,
        vec![("Checking.", false), ("Ready.", false)],
        "multi-phase split assistant items must match Completed final_text as Persisted without replaying text"
    );
}

#[test]
fn switching_between_root_and_two_subagents_preserves_independent_drafts_without_queue() {
    let mut v = TuiView::headless_for_test(90, 24);
    v.set_follow_up_behavior(crate::config::FollowUpBehavior::Queue);
    v.set_queue(&PromptQueueView {
        unconfirmed: Vec::new(),
        running_prompt_id: Some("root-turn-1".into()),
        queued: vec![shell::QueuedPromptView {
            prompt_id: "q-1".into(),
            kind: shell::QueuedKind::Prompt,
            preview: "queued root item".into(),
            text: "queued root item".into(),
            inject: false,
            image_spans: Vec::new(),
            leased: false,
        }],
    });
    v.input.set_text("root draft");
    assert!(v.input.insert_image(protocol::ImageRef::path("root.png")));
    let root_draft_before = v.input_draft();

    let mut snap_a = snapshot("/root/a", AgentStatus::Running);
    snap_a.session_id = "sid-a".into();
    snap_a.active_turn_id = Some("turn-a".into());
    snap_a.task_line = Some("Task A".into());
    let mut snap_b = snapshot("/root/b", AgentStatus::Completed);
    snap_b.session_id = "sid-b".into();
    snap_b.task_line = Some("Task B".into());
    v.set_subagents(&[snap_a.clone(), snap_b.clone()]);
    v.draw().expect("draw root");

    // Open /root/a via /subagents
    v.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
    assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());
    v.draw().expect("draw subagent A");
    assert_eq!(v.active_subagent_path(), Some("/root/a"));
    assert!(
        v.input.is_empty(),
        "subagent A composer must start empty without root draft"
    );
    assert_eq!(v.subagent_cancel_status_line(), Some("Ctrl+C stop"));

    // Type draft + image in /root/a, check no Queue/Steer/queued root mode text
    v.input.set_text("draft a");
    assert!(v.input.insert_image(protocol::ImageRef::path("a.png")));
    v.draw().expect("draw subagent A with draft");
    let painted_a = buffer_text(&v);
    assert!(painted_a.contains("Message @a"), "{painted_a}");
    assert!(painted_a.contains("Ctrl+C stop"), "{painted_a}");
    let root_hints = [
        "Enter queue",
        "Ctrl+Q queue",
        "Enter steer",
        "Ctrl+O steer",
        "x interrupt",
    ];
    for hint in root_hints {
        assert!(!painted_a.contains(hint), "{painted_a}");
    }
    assert!(!painted_a.contains("queued root item"), "{painted_a}");

    // Switch to /root/b via /subagents
    v.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());
    v.draw().expect("draw subagent B");
    assert_eq!(v.active_subagent_path(), Some("/root/b"));
    assert!(v.input.is_empty(), "subagent B composer must start empty");
    assert_eq!(v.subagent_cancel_status_line(), None);

    v.input.set_text("draft b");
    assert!(v.input.insert_image(protocol::ImageRef::path("b.png")));
    let draft_b = v.input_draft();

    // Switch back to /root/a via /subagents -> restores A draft + image
    v.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
    assert!(v.handle_crossterm(key_code(KeyCode::Up)).is_none());
    assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());
    v.draw().expect("draw subagent A restored");
    assert_eq!(v.active_subagent_path(), Some("/root/a"));
    assert_eq!(v.input.buffer(), "draft a[Image #1]");
    assert_eq!(v.input.image_spans().len(), 1);
    assert_eq!(
        v.input.image_spans()[0].image,
        protocol::ImageRef::path("a.png")
    );

    // Narrow 40-col terminal still identifies target path without Queue/Steer
    v.test_backend_mut().resize(40, 24);
    v.handle_crossterm(crossterm::event::Event::Resize(40, 24));
    v.draw().expect("draw narrow subagent A");
    let narrow_painted = buffer_text(&v);
    assert!(narrow_painted.contains("Message @a"), "{narrow_painted}");
    for hint in root_hints {
        assert!(!narrow_painted.contains(hint), "{narrow_painted}");
    }

    // Cancelling shows Stopping… instead of Ctrl+C stop
    v.set_subagent_cancelling("sid-a", true);
    assert_eq!(v.subagent_cancel_status_line(), Some("Stopping…"));
    v.draw().expect("draw stopping");
    assert!(buffer_has(&v, "Stopping…"), "{}", buffer_text(&v));

    // Esc returns to root and restores root draft + image and root queue
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    v.draw().expect("draw root restored");
    assert_eq!(v.active_subagent_path(), None);
    assert_eq!(v.input_draft(), root_draft_before);
    assert_eq!(v.queued.len(), 1);
    assert_eq!(
        v.session_drafts.get("sid-b").map(|d| &d.draft),
        Some(&draft_b)
    );
}

#[test]
fn unloaded_subagent_replay_upgrades_in_place_on_reload_without_duplicate_history() {
    let reader = Arc::new(MockReloadTranscriptReader {
        items: std::sync::Mutex::new(vec![
            ConversationItem::user("initial prompt"),
            ConversationItem::interjection_user("persisted steer"),
            ConversationItem::assistant("initial reply", vec![]),
        ]),
    });
    let mut v = TuiView::headless_for_test(100, 24);
    v.bind_subagent_reader(Some(Arc::clone(&reader) as Arc<dyn tools::AgentControl>));
    push_parent_row(&mut v);
    let mut unloaded = running_snapshot(AgentStatus::Completed);
    unloaded.resident = false;
    unloaded.resumable = true;
    v.apply_event(&SessionEvent::SubagentUpdated { snapshot: unloaded });
    v.draw().expect("draw parent");

    // Open unloaded subagent replay view
    open_selected_row(&mut v, OPEN_AGENT);
    let view = v.active_subagent_view().expect("open replayed view");
    assert!(!view.is_live(), "replayed view must start non-live");
    assert_eq!(
        view.transcript
            .entries()
            .iter()
            .filter(
                |e| matches!(e, TranscriptEntry::User { text, .. } if text == "persisted steer")
            )
            .count(),
        1
    );

    // Simulate reload + duplicate PromptSteered mirror + new turn stream
    let mut reloaded = running_snapshot(AgentStatus::Running);
    reloaded.resident = true;
    reloaded.active_turn_id = Some("turn-reloaded".into());
    v.apply_event(&SessionEvent::SubagentUpdated { snapshot: reloaded });
    v.apply_event(&child_stream_event(SessionEvent::PromptStarted {
        prompt_id: "p-old".into(),
        text: "initial prompt".into(),
        skill_name: None,
    }));
    v.apply_event(&child_stream_event(SessionEvent::PromptSteered {
        prompt_id: "p-old".into(),
        text: "persisted steer".into(),
    }));
    v.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: "initial reply".into(),
    }));
    v.apply_event(&child_stream_event(SessionEvent::PromptSteered {
        prompt_id: "p-old".into(),
        text: "fresh reload steer".into(),
    }));

    // Upgrade open replay view in place
    v.upgrade_replayed_subagent_view_to_live(OPEN_AGENT_SID, OPEN_AGENT);
    assert!(
        v.active_subagent_view().expect("view still open").is_live(),
        "replayed view must upgrade to live in place"
    );

    // Subsequent live stream events append immediately
    v.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: "LIVE-STREAM-DELTA".into(),
    }));
    v.draw().expect("draw upgraded live view");

    let entries = v.active_subagent_view().unwrap().transcript.entries();
    assert_eq!(
        entries
            .iter()
            .filter(|e| matches!(e, TranscriptEntry::User { text, .. } if text == "initial prompt"))
            .count(),
        1,
        "initial prompt must not duplicate: {entries:?}"
    );
    assert_eq!(
        entries
            .iter()
            .filter(
                |e| matches!(e, TranscriptEntry::User { text, .. } if text == "persisted steer")
            )
            .count(),
        1,
        "persisted interjection must not duplicate: {entries:?}"
    );
    assert_eq!(
        entries
            .iter()
            .filter(
                |e| matches!(e, TranscriptEntry::User { text, .. } if text == "fresh reload steer")
            )
            .count(),
        1,
        "new PromptSteered must appear once: {entries:?}"
    );
    assert_eq!(
        entries
            .iter()
            .filter(
                |e| matches!(e, TranscriptEntry::Assistant { text, .. } if text == "initial reply")
            )
            .count(),
        1,
        "initial reply must not duplicate: {entries:?}"
    );
    assert!(
        entries.iter().any(|e| matches!(e, TranscriptEntry::Assistant { text, live: true, .. } if text.contains("LIVE-STREAM-DELTA"))),
        "post-upgrade live delta must stream immediately: {entries:?}"
    );
}

#[test]
fn subagent_esc_returns_by_tree_ancestor_and_remembers_last_opened_row_in_list() {
    let mut v = TuiView::headless_for_test(100, 24);
    v.echo_user("root question");
    v.input.set_text("root unsent draft");

    let mut snap_a = snapshot("/root/a", AgentStatus::Running);
    snap_a.session_id = "sid-a".into();
    let mut snap_a_sub = snapshot("/root/a/sub", AgentStatus::Running);
    snap_a_sub.session_id = "sid-a-sub".into();
    snap_a_sub.parent_session_id = "sid-a".into();
    let mut snap_b = snapshot("/root/b", AgentStatus::Running);
    snap_b.session_id = "sid-b".into();
    v.set_subagents(&[snap_a, snap_a_sub, snap_b]);

    // Open /subagents and press Ctrl+C -> only closes overlay, does not emit InputEvent::CtrlC
    v.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
    assert!(v.overlay_open(OverlayKind::Subagents));
    assert!(v
        .handle_crossterm(crate::tui::test_support::key_mod(
            KeyCode::Char('c'),
            crossterm::event::KeyModifiers::CONTROL,
        ))
        .is_none());
    assert!(!v.overlay_open(OverlayKind::Subagents));

    // Reopen /subagents, select /root/a (index 0) and open
    v.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
    assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());
    v.draw().expect("open /root/a");
    assert_eq!(v.active_subagent_path(), Some("/root/a"));

    // Inside /root/a, Esc does NOT trigger root double-Esc clear/rewind even with non-empty child draft
    v.input.set_text("child a draft");
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    v.draw().expect("back to root");
    assert_eq!(v.active_subagent_path(), None);
    assert_eq!(v.input.buffer(), "root unsent draft");
    assert!(
        v.toast.is_none(),
        "child Esc must not arm root double-Esc toast"
    );

    // Open /subagents again -> remembers last opened /root/a, enter /root/a, then drill down to /root/a/sub
    v.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
    assert_eq!(
        v.overlays
            .subagents
            .as_ref()
            .and_then(|s| s.selected_session_id.as_deref()),
        Some("sid-a")
    );
    assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());
    v.draw().expect("open /root/a again");

    v.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());
    v.draw().expect("drill into /root/a/sub");
    assert_eq!(
        v.subagent_view_stack
            .iter()
            .map(|view| view.agent_path.as_str())
            .collect::<Vec<_>>(),
        vec!["/root/a", "/root/a/sub"]
    );

    // Cross-branch switch from /root/a/sub to /root/b prunes unrelated frames
    v.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());
    v.draw().expect("switch to /root/b");
    assert_eq!(
        v.subagent_view_stack
            .iter()
            .map(|view| view.agent_path.as_str())
            .collect::<Vec<_>>(),
        vec!["/root/b"]
    );

    // Esc returns straight to root, and reopening /subagents remembers /root/b
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    v.draw().expect("return from /root/b to root");
    assert!(v.subagent_view_stack.is_empty());

    v.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
    assert_eq!(
        v.overlays
            .subagents
            .as_ref()
            .and_then(|s| s.selected_session_id.as_deref()),
        Some("sid-b")
    );
}

#[test]
fn subagent_overlay_live_removal_blocks_blind_enter_and_esc_closes_panels_first() {
    let mut v = TuiView::headless_for_test(90, 24);
    let mut snap_a = snapshot("/root/a", AgentStatus::Running);
    snap_a.session_id = "sid-a".into();
    let mut snap_b = snapshot("/root/b", AgentStatus::Running);
    snap_b.session_id = "sid-b".into();
    let mut snap_c = snapshot("/root/c", AgentStatus::Completed);
    snap_c.session_id = "sid-c".into();
    v.set_subagents(&[snap_a.clone(), snap_b.clone(), snap_c.clone()]);

    // Open /subagents and highlight /root/b
    v.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert_eq!(
        v.overlays
            .subagents
            .as_ref()
            .and_then(|s| s.selected_session_id.as_deref()),
        Some("sid-b")
    );

    // Live update removes /root/b -> highlight invalidated, blind Enter stays open and does not open /root/c
    v.set_subagents(&[snap_a.clone(), snap_c.clone()]);
    v.draw().expect("draw invalidated subagents");
    assert!(v
        .overlays
        .subagents
        .as_ref()
        .is_some_and(|s| s.selection_invalidated && s.selected_session_id.is_none()));
    assert!(buffer_has(&v, "Selection removed"), "{}", buffer_text(&v));
    assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());
    assert!(v.overlay_open(OverlayKind::Subagents));
    assert_eq!(v.subagent_open_request(), None);
    assert!(v.toast.is_some());

    // Explicit Down re-selects /root/a, then Enter opens it
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());
    assert_eq!(v.subagent_open_request(), Some("/root/a"));
    v.draw().expect("open /root/a");
    assert_eq!(v.active_subagent_path(), Some("/root/a"));

    // Inside subagent view, Esc closes foreground /subagents overlay before closing subagent view
    v.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
    assert!(v.overlay_open(OverlayKind::Subagents));
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(!v.overlay_open(OverlayKind::Subagents));
    assert_eq!(v.active_subagent_path(), Some("/root/a"));

    // Inside subagent view, Esc closes slash completion card before closing subagent view
    assert!(v.handle_crossterm(key_code(KeyCode::Char('/'))).is_none());
    assert!(v.slash_card_open());
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(!v.slash_card_open());
    assert_eq!(v.active_subagent_path(), Some("/root/a"));

    // Inside subagent view, Esc closes @ mention completion card before closing subagent view
    v.input.clear();
    v.stub_mention_listing(vec!["src/main.rs".into()], false);
    assert!(v.handle_crossterm(key_code(KeyCode::Char('@'))).is_none());
    assert!(v.mention_card_open());
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(!v.mention_card_open());
    assert_eq!(v.active_subagent_path(), Some("/root/a"));
    v.input.clear();

    // Direct Enter in subagent view emits SubagentSubmit cleanly
    v.input.set_text("hello child");
    assert!(matches!(
        v.handle_crossterm(key_code(KeyCode::Enter)),
        Some(InputEvent::SubagentSubmit {
            ref session_id,
            ref agent_path,
            ref submission,
            ..
        }) if session_id == "sid-a"
            && agent_path == "/root/a"
            && submission.text == "hello child"
    ));

    // Next Esc returns to root
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert_eq!(v.active_subagent_path(), None);
}

#[test]
fn replay_keeps_same_text_prompt_steered_across_turn_end_and_unpersisted_new_turn() {
    let items = vec![
        ConversationItem::user("turn 1"),
        ConversationItem::interjection_user("continue"),
        ConversationItem::assistant("reply 1", vec![]),
    ];

    // Case A: new turn starter not yet on disk -> previous turn's persisted interjection must not swallow it
    let events_unpersisted = vec![
        SessionEvent::PromptStarted {
            prompt_id: "p-2".into(),
            text: "turn 2".into(),
            skill_name: None,
        },
        SessionEvent::PromptSteered {
            prompt_id: "p-2".into(),
            text: "continue".into(),
        },
        SessionEvent::TextDelta {
            text: "reply 2".into(),
        },
    ];
    let mut transcript_a = TranscriptModel::default();
    super::subagent_transcript::replay_post_persisted_mirror_events(
        &mut transcript_a,
        &items,
        &events_unpersisted,
        &[],
    );
    assert_eq!(
        transcript_a
            .entries()
            .iter()
            .filter(|e| matches!(e, TranscriptEntry::User { text, .. } if text == "continue"))
            .count(),
        2,
        "unpersisted new turn PromptSteered must not be swallowed: {:?}",
        transcript_a.entries()
    );

    // Case B: replay_slice starts in turn 1 and crosses TurnEnded into turn 2 with same steer text
    let events_across_end = vec![
        SessionEvent::PromptStarted {
            prompt_id: "p-1".into(),
            text: "turn 1".into(),
            skill_name: None,
        },
        SessionEvent::PromptSteered {
            prompt_id: "p-1".into(),
            text: "continue".into(),
        },
        SessionEvent::TextDelta {
            text: "reply 1 pending tail".into(),
        },
        SessionEvent::TurnEnded {
            report: None,
            prompt_id: "p-1".into(),
            outcome: TurnOutcome::Completed {
                final_text: "reply 1 pending tail".into(),
            },
        },
        SessionEvent::PromptStarted {
            prompt_id: "p-2".into(),
            text: "turn 2".into(),
            skill_name: None,
        },
        SessionEvent::PromptSteered {
            prompt_id: "p-2".into(),
            text: "continue".into(),
        },
        SessionEvent::TextDelta {
            text: "reply 2".into(),
        },
    ];
    let mut transcript_b = TranscriptModel::default();
    super::subagent_transcript::replay_post_persisted_mirror_events(
        &mut transcript_b,
        &items,
        &events_across_end,
        &[],
    );
    assert_eq!(
        transcript_b
            .entries()
            .iter()
            .filter(|e| matches!(e, TranscriptEntry::User { text, .. } if text == "continue"))
            .count(),
        2,
        "PromptSteered after TurnEnded must not be swallowed by prior turn's interjection: {:?}",
        transcript_b.entries()
    );

    // Case C: turn 1 skipped as Persisted, followed by promptless turn 2 before disk advances to new starter
    let events_promptless_after_skipped = vec![
        SessionEvent::PromptStarted {
            prompt_id: "p-1".into(),
            text: "turn 1".into(),
            skill_name: None,
        },
        SessionEvent::PromptSteered {
            prompt_id: "p-1".into(),
            text: "continue".into(),
        },
        SessionEvent::TextDelta {
            text: "reply 1".into(),
        },
        SessionEvent::TurnEnded {
            report: None,
            prompt_id: "p-1".into(),
            outcome: TurnOutcome::Completed {
                final_text: "reply 1".into(),
            },
        },
        SessionEvent::StreamStarted,
        SessionEvent::PromptSteered {
            prompt_id: "p-2".into(),
            text: "continue".into(),
        },
        SessionEvent::TextDelta {
            text: "reply 2".into(),
        },
    ];
    let mut transcript_c = TranscriptModel::default();
    super::subagent_transcript::replay_post_persisted_mirror_events(
        &mut transcript_c,
        &items,
        &events_promptless_after_skipped,
        &[],
    );
    assert_eq!(
        transcript_c
            .entries()
            .iter()
            .filter(|e| matches!(e, TranscriptEntry::User { text, .. } if text == "continue"))
            .count(),
        2,
        "PromptSteered in promptless turn after skipped persisted turn must not be swallowed: {:?}",
        transcript_c.entries()
    );
}

#[test]
fn subagent_empty_up_key_does_not_focus_hidden_root_queue() {
    let mut v = TuiView::headless_for_test(90, 24);
    v.set_queue(&PromptQueueView {
        unconfirmed: Vec::new(),
        running_prompt_id: Some("root-turn-1".into()),
        queued: vec![shell::QueuedPromptView {
            prompt_id: "q-1".into(),
            kind: shell::QueuedKind::Prompt,
            preview: "queued root item".into(),
            text: "queued root item".into(),
            inject: false,
            image_spans: Vec::new(),
            leased: false,
        }],
    });
    let mut snap_a = snapshot("/root/a", AgentStatus::Running);
    snap_a.session_id = "sid-a".into();
    v.set_subagents(&[snap_a]);
    v.draw().expect("draw root");
    assert!(v.overlays.queue_painted());

    // Enter subagent view
    v.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
    assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());
    v.draw().expect("draw subagent");
    assert_eq!(v.active_subagent_path(), Some("/root/a"));
    assert!(v.input.is_empty());
    assert!(!v.overlays.queue_focused());

    // Pressing Up on empty subagent composer must not focus hidden root queue
    assert!(v.handle_crossterm(key_code(KeyCode::Up)).is_none());
    assert!(!v.overlays.queue_focused());
    assert!(!v.overlays.queue_painted());
    assert_eq!(v.focus, Focus::Input);

    // Direct Open(Queue) while in subagent view must also keep queue unfocused
    let _ = v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    assert!(!v.overlays.queue_focused());
    assert!(!v.overlays.queue_painted());

    // Composer remains editable in subagent view
    assert!(v.handle_crossterm(key_code(KeyCode::Char('x'))).is_none());
    assert_eq!(v.input.buffer(), "x");

    // Returning to root restores queue visibility and allows Up to focus queue when root composer is empty
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    v.draw().expect("draw root again");
    assert!(v.overlays.queue_painted());
    assert!(v.input.is_empty());
    assert!(v.handle_crossterm(key_code(KeyCode::Up)).is_none());
    assert!(v.overlays.queue_focused());
}

#[test]
fn upgrade_replayed_subagent_view_keeps_seen_resident_for_subsequent_unload_and_handles_empty_sid()
{
    let reader = Arc::new(MockReloadTranscriptReader {
        items: std::sync::Mutex::new(vec![
            ConversationItem::user("initial prompt"),
            ConversationItem::assistant("initial reply", vec![]),
        ]),
    });
    let mut v = TuiView::headless_for_test(100, 24);
    v.bind_subagent_reader(Some(Arc::clone(&reader) as Arc<dyn tools::AgentControl>));
    push_parent_row(&mut v);
    let mut unloaded = running_snapshot(AgentStatus::Completed);
    unloaded.resident = false;
    unloaded.resumable = true;
    v.apply_event(&SessionEvent::SubagentUpdated { snapshot: unloaded });
    v.draw().expect("draw parent");

    // Open replayed view (has session_id = OPEN_AGENT_SID)
    open_selected_row(&mut v, OPEN_AGENT);
    assert!(!v.active_subagent_view().unwrap().is_live());

    // Reload -> resident = true + mirror delta under session_id
    let mut reloaded = running_snapshot(AgentStatus::Running);
    reloaded.resident = true;
    reloaded.active_turn_id = Some("turn-2".into());
    v.apply_event(&SessionEvent::SubagentUpdated { snapshot: reloaded });
    v.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: "FROM-VIEW-SID".into(),
    }));

    // Call upgrade with empty session_id parameter: must still read view.session_id mirror
    v.upgrade_replayed_subagent_view_to_live("", OPEN_AGENT);
    assert!(v.active_subagent_view().unwrap().is_live());
    assert!(
        v.active_subagent_view()
            .unwrap()
            .transcript
            .entries()
            .iter()
            .any(|e| matches!(e, TranscriptEntry::Assistant { text, .. } if text.contains("FROM-VIEW-SID"))),
        "upgrade with empty session_id must fall back to view.session_id mirror"
    );

    // Subsequent second unload (before set_subagents refresh) must freeze view.live = false
    let mut unloaded_again = running_snapshot(AgentStatus::Completed);
    unloaded_again.resident = false;
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: unloaded_again,
    });
    assert!(
        !v.active_subagent_view().unwrap().is_live(),
        "subsequent unload after in-place upgrade must freeze view"
    );
    v.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: "POST-UNLOAD-LEAK".into(),
    }));
    assert!(
        !v.active_subagent_view()
            .unwrap()
            .transcript
            .entries()
            .iter()
            .any(|e| matches!(e, TranscriptEntry::Assistant { text, .. } if text.contains("POST-UNLOAD-LEAK")))
    );

    // Draft migration from empty-sid view to session_id must keep newer generation
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    v.draw().expect("back to parent");
    let mut no_sid = snapshot("/root/no-sid", AgentStatus::Completed);
    no_sid.session_id = String::new();
    no_sid.resident = false;
    no_sid.resumable = true;
    v.set_subagents(&[no_sid]);
    v.subagent_open_request = Some("/root/no-sid".into());
    v.draw().expect("open no-sid view");
    assert_eq!(v.active_subagent_path(), Some("/root/no-sid"));
    v.session_drafts.insert(
        "sid-real".into(),
        super::VersionedDraft {
            generation: 1,
            draft: ComposerDraft {
                text: "stale old draft".into(),
                image_spans: Vec::new(),
                image_counter: 0,
            },
        },
    );
    assert!(v.handle_crossterm(key_code(KeyCode::Char('a'))).is_none());
    assert!(v.handle_crossterm(key_code(KeyCode::Char('b'))).is_none());
    v.upgrade_replayed_subagent_view_to_live("sid-real", "/root/no-sid");
    assert_eq!(
        v.session_drafts
            .get("sid-real")
            .map(|d| d.draft.text.as_str()),
        Some("ab")
    );
}

struct MockAgentCwdReader {
    cwds: BTreeMap<String, std::path::PathBuf>,
}

#[async_trait::async_trait]
impl tools::AgentControl for MockAgentCwdReader {
    async fn spawn_agent(
        &self,
        _: &str,
        _: String,
        _: Option<&str>,
        _: Option<tools::ForkTurns>,
        _: Option<&str>,
        _: Option<&str>,
        _: Option<&str>,
        _: &str,
        _: &tokio_util::sync::CancellationToken,
    ) -> Result<tools::AgentSpawnResult, tools::SubagentError> {
        Err(tools::SubagentError::Runtime("unused".into()))
    }
    async fn send_agent_message(
        &self,
        _: &str,
        _: String,
        _: tools::AgentMessageMode,
        _: Option<&str>,
        _: &str,
        _: &tokio_util::sync::CancellationToken,
    ) -> Result<tools::AgentSendResult, tools::SubagentError> {
        Err(tools::SubagentError::Runtime("unused".into()))
    }
    async fn interrupt_agent(
        &self,
        _: &str,
        _: Option<&str>,
        _: &str,
        _: &tokio_util::sync::CancellationToken,
    ) -> Result<tools::AgentInterruptResult, tools::SubagentError> {
        Err(tools::SubagentError::Runtime("unused".into()))
    }
    async fn list_agents(
        &self,
        _: Option<&str>,
    ) -> Result<tools::AgentListResult, tools::SubagentError> {
        Ok(tools::AgentListResult::default())
    }
    async fn wait_agent(
        &self,
        _: u64,
        _: &tokio_util::sync::CancellationToken,
    ) -> Result<tools::AgentWaitResult, tools::SubagentError> {
        Err(tools::SubagentError::Runtime("unused".into()))
    }
    async fn terminate_agent(
        &self,
        _: &str,
    ) -> Result<tools::TreeCleanupReport, tools::SubagentError> {
        Ok(tools::TreeCleanupReport::default())
    }
    async fn shutdown_descendants(&self) -> Result<tools::TreeCleanupReport, tools::SubagentError> {
        Ok(tools::TreeCleanupReport::default())
    }
    async fn snapshots(&self) -> Result<Vec<AgentSnapshot>, tools::SubagentError> {
        Ok(Vec::new())
    }
    fn has_open_agents(&self) -> bool {
        false
    }
    fn read_transcript(&self, _: &str) -> Result<Vec<ConversationItem>, tools::SubagentError> {
        Ok(Vec::new())
    }
    fn agent_cwd(&self, target_path: &str) -> Option<std::path::PathBuf> {
        self.cwds.get(target_path).cloned()
    }
    async fn list_tree_tasks(
        &self,
    ) -> Result<Vec<tools::TaskRecordSnapshot>, tools::SubagentError> {
        Ok(Vec::new())
    }
    async fn read_tree_task_log_page(
        &self,
        _: Option<&str>,
        _: &str,
        _: u64,
        _: usize,
    ) -> Result<tools::TaskLogPage, tools::SubagentError> {
        Err(tools::SubagentError::Runtime("unused".into()))
    }
    async fn kill_tree_task(
        &self,
        _: Option<&str>,
        _: &str,
    ) -> Result<tools::KillOutcome, tools::SubagentError> {
        Err(tools::SubagentError::Runtime("unused".into()))
    }
}

#[test]
fn subagent_composer_ignores_empty_enter_ctrl_o_and_up_and_blocks_root_shortcuts() {
    use crate::tui::test_support::key_mod;

    let mut v = TuiView::headless_for_test(100, 24);
    v.bind_changes("root-session-1");
    v.set_follow_up_behavior(crate::config::FollowUpBehavior::Queue);
    v.set_queue(&PromptQueueView {
        unconfirmed: Vec::new(),
        running_prompt_id: Some("root-turn-1".into()),
        queued: vec![shell::QueuedPromptView {
            prompt_id: "q-1".into(),
            kind: shell::QueuedKind::Prompt,
            preview: "queued root item".into(),
            text: "queued root item".into(),
            inject: false,
            image_spans: Vec::new(),
            leased: false,
        }],
    });

    let mut snap_a = snapshot("/root/a", AgentStatus::Running);
    snap_a.root_session_id = "root-session-1".into();
    snap_a.session_id = "sid-a".into();
    snap_a.active_turn_id = Some("turn-a".into());
    v.set_subagents(&[snap_a]);
    v.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
    assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());
    v.draw().expect("draw subagent");
    assert_eq!(v.active_subagent_path(), Some("/root/a"));

    // Empty composer: Enter / Ctrl+Enter / Ctrl+O / Up must all be no-ops (even under replace_pending).
    assert!(v.input.is_empty());
    v.set_session_replace_pending(true);
    assert_eq!(v.handle_crossterm(key_code(KeyCode::Enter)), None);
    assert!(
        v.toast.is_none(),
        "empty subagent Enter during replace_pending must be a silent no-op"
    );
    v.set_session_replace_pending(false);
    assert_eq!(v.handle_crossterm(key_code(KeyCode::Enter)), None);
    assert_eq!(
        v.handle_crossterm(key_mod(KeyCode::Enter, KeyModifiers::CONTROL)),
        None
    );
    assert_eq!(
        v.handle_crossterm(key_mod(KeyCode::Char('o'), KeyModifiers::CONTROL)),
        None
    );
    assert_eq!(v.handle_crossterm(key_code(KeyCode::Up)), None);
    assert!(!v.overlays.queue_focused());

    // A root queue shortcut must never submit the active child draft.
    v.set_input("child draft");
    assert_eq!(
        v.handle_crossterm(key_mod(KeyCode::Char('q'), KeyModifiers::CONTROL)),
        None
    );
    assert_eq!(v.input_text(), "child draft");
    assert!(!v.overlays.queue_focused());
    v.clear_input();
    v.toast = None;

    // Blocked root shortcuts in subagent view: Shift+Tab, Ctrl+R, Ctrl+D.
    assert_eq!(v.handle_crossterm(key_code(KeyCode::BackTab)), None);
    assert!(
        v.toast
            .as_ref()
            .is_some_and(|t| t.text.contains("Only available in root session")),
        "Shift+Tab must warn in subagent view"
    );
    v.toast = None;
    assert_eq!(
        v.handle_crossterm(key_mod(KeyCode::Tab, KeyModifiers::SHIFT)),
        None
    );
    v.toast = None;
    assert_eq!(
        v.handle_crossterm(key_mod(KeyCode::Char('r'), KeyModifiers::CONTROL)),
        None
    );
    assert!(v
        .toast
        .as_ref()
        .is_some_and(|t| t.text.contains("Only available in root session")));
    v.toast = None;
    assert_eq!(
        v.handle_crossterm(key_mod(KeyCode::Char('d'), KeyModifiers::CONTROL)),
        None
    );
    assert!(v
        .toast
        .as_ref()
        .is_some_and(|t| t.text.contains("Only available in root session")));
    v.toast = None;
    v.input.set_text("hello");
    assert_eq!(
        v.handle_crossterm(key_mod(KeyCode::Char('b'), KeyModifiers::CONTROL)),
        None
    );
    assert_eq!(v.input.cursor(), 4);
    assert!(v.toast.is_none());
    v.clear_input();
    // Ctrl+. and ? remain available for help.
    assert_eq!(
        v.handle_crossterm(key_mod(KeyCode::Char('.'), KeyModifiers::CONTROL)),
        Some(InputEvent::Line("/help".into()))
    );
    assert_eq!(
        v.handle_crossterm(key_code(KeyCode::Char('?'))),
        Some(InputEvent::Line("/help".into()))
    );

    // Non-empty submission always emits InputEvent::SubagentSubmit regardless of self.steer.
    v.input.set_text("steer me");
    let ev_enter = v.handle_crossterm(key_code(KeyCode::Enter));
    assert!(
        matches!(
            ev_enter,
            Some(InputEvent::SubagentSubmit {
                ref root_session_id,
                ref session_id,
                ref agent_path,
                ref expected_turn_id,
                draft_generation,
                ref submission,
            }) if root_session_id == "root-session-1"
                && session_id == "sid-a"
                && agent_path == "/root/a"
                && expected_turn_id.as_deref() == Some("turn-a")
                && draft_generation >= 1
                && submission.text == "steer me"
        ),
        "got {ev_enter:?}"
    );
    let ev_ctrl_enter = v.handle_crossterm(key_mod(KeyCode::Enter, KeyModifiers::CONTROL));
    assert!(matches!(
        ev_ctrl_enter,
        Some(InputEvent::SubagentSubmit { .. })
    ));
    let ev_ctrl_o = v.handle_crossterm(key_mod(KeyCode::Char('o'), KeyModifiers::CONTROL));
    assert!(matches!(ev_ctrl_o, Some(InputEvent::SubagentSubmit { .. })));
}

#[test]
fn subagent_slash_menu_filters_forbidden_and_blocks_manual_forbidden_submit() {
    let root_dir = tempfile::tempdir().unwrap();
    let child_dir = tempfile::tempdir().unwrap();
    std::fs::write(root_dir.path().join("root_only.rs"), "").unwrap();
    std::fs::write(child_dir.path().join("child_only.rs"), "").unwrap();

    let mut cwds = BTreeMap::new();
    cwds.insert("/root/a".to_string(), child_dir.path().to_path_buf());
    let reader = Arc::new(MockAgentCwdReader { cwds });

    let mut v = TuiView::headless_for_test(100, 24);
    v.set_header(None, root_dir.path());
    v.bind_changes("root-session-1");
    v.bind_subagent_reader(Some(reader));
    v.set_skill_slash_entries(&[SkillSlashEntry {
        command: "/review".into(),
        help: "Review changes".into(),
        tab: "/review ".into(),
    }]);

    let mut snap_a = snapshot("/root/a", AgentStatus::Completed);
    snap_a.root_session_id = "root-session-1".into();
    snap_a.session_id = "sid-a".into();
    v.set_subagents(&[snap_a]);
    v.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
    assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());
    v.draw().expect("draw subagent");

    // Typing `/` opens scoped completion menu without forbidden commands or unavailable hints.
    assert!(v.handle_crossterm(key_code(KeyCode::Char('/'))).is_none());
    assert!(v.slash_card_open());
    v.draw().expect("draw slash menu");
    let painted = buffer_text(&v);
    for forbidden in [
        "/queue",
        "/steer",
        "/compact",
        "/new",
        "/fork",
        "/permissions",
    ] {
        assert!(
            !painted.contains(forbidden),
            "subagent slash card must hide {forbidden}:\n{painted}"
        );
    }
    assert!(painted.contains("/subagents"), "{painted}");
    assert!(painted.contains("/copy"), "{painted}");
    assert!(!painted.contains("reconnect"), "{painted}");
    assert!(!painted.contains("reload"), "{painted}");
    v.input.clear();

    // Manually submitting forbidden commands warns "Only available in root session" and preserves draft.
    for forbidden_cmd in [
        "/queue",
        "/steer",
        "/compact",
        "/new",
        "/fork",
        "/fork --worktree alt",
        "/permissions",
        "/permissions auto",
        "/mcps reconnect foo",
        "/skills reload",
    ] {
        v.toast = None;
        v.input.set_text(forbidden_cmd);
        assert_eq!(
            v.handle_crossterm(key_code(KeyCode::Enter)),
            None,
            "forbidden command {forbidden_cmd} must not emit InputEvent"
        );
        assert!(
            v.toast
                .as_ref()
                .is_some_and(|t| t.text.contains("Only available in root session")),
            "missing root-only toast for {forbidden_cmd}"
        );
        assert_eq!(
            v.input.buffer(),
            forbidden_cmd,
            "draft must be preserved for {forbidden_cmd}"
        );
        v.input.clear();
    }

    for command in ["/agents", "/subagents"] {
        v.input.set_text(&format!("{command} extra"));
        assert_eq!(v.handle_crossterm(key_code(KeyCode::Enter)), None);
        assert_eq!(
            v.toast.as_ref().map(|toast| toast.text.as_str()),
            Some(format!("Usage: {command}").as_str()),
        );
    }
    let close = format!("/subagents close {}", deterministic_uuid("/root/b"));
    v.input.set_text(&close);
    assert_eq!(v.handle_crossterm(key_code(KeyCode::Enter)), None);
    assert_eq!(v.input.buffer(), close);

    // Allowed /copy and /copy last route to SubagentCopy.
    v.input.set_text("/copy");
    assert_eq!(
        v.handle_crossterm(key_code(KeyCode::Enter)),
        Some(InputEvent::SubagentCopy {
            session_id: "sid-a".into(),
            agent_path: "/root/a".into(),
            last_only: false,
        })
    );
    v.input.set_text("/copy last");
    assert_eq!(
        v.handle_crossterm(key_code(KeyCode::Enter)),
        Some(InputEvent::SubagentCopy {
            session_id: "sid-a".into(),
            agent_path: "/root/a".into(),
            last_only: true,
        })
    );

    // Allowed /<skill> and /skills <name> route to SubagentSkillInvoke.
    v.input.set_text("/review fix");
    assert!(matches!(
        v.handle_crossterm(key_code(KeyCode::Enter)),
        Some(InputEvent::SubagentSkillInvoke {
            ref session_id,
            ref agent_path,
            ref name,
            ref args,
            ref original_input,
            ..
        }) if session_id == "sid-a"
            && agent_path == "/root/a"
            && name == "review"
            && args == "fix"
            && original_input == "/review fix"
    ));
    v.input.clear();

    // @mention completes from target subagent working directory instead of root directory.
    assert!(v.handle_crossterm(key_code(KeyCode::Char('@'))).is_none());
    assert!(v.mention_card_open());
    let mentions: Vec<&str> = v.mention_hits.iter().map(|h| h.path.as_str()).collect();
    assert!(
        mentions.contains(&"child_only.rs"),
        "expected child_only.rs in {mentions:?}"
    );
    assert!(
        !mentions.contains(&"root_only.rs"),
        "unexpected root_only.rs in {mentions:?}"
    );
}

#[test]
fn subagent_ctrl_c_targets_active_child_even_with_other_agent_ask_open_and_list_overlay_ctrl_c_only_closes_overlay(
) {
    use crate::tui::test_support::key_mod;

    let mut v = TuiView::headless_for_test(100, 24);
    v.bind_changes("root-session-1");
    let mut snap_a = snapshot("/root/a", AgentStatus::Running);
    snap_a.root_session_id = "root-session-1".into();
    snap_a.session_id = "sid-a".into();
    snap_a.active_turn_id = Some("turn-a".into());
    let mut snap_b = snapshot("/root/b", AgentStatus::Running);
    snap_b.root_session_id = "root-session-1".into();
    snap_b.session_id = "sid-b".into();
    snap_b.active_turn_id = Some("turn-b".into());
    v.set_subagents(&[snap_a, snap_b]);

    // Open subagent A view.
    v.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
    assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());
    v.draw().expect("draw subagent A");
    assert_eq!(v.active_subagent_path(), Some("/root/a"));

    // An approval can cover this read-only modal without dismissing it.
    v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
        items: Vec::new(),
    }));

    // Foreground permission card belongs to subagent B.
    let mut card_b = crate::tui::card::PermissionCardState::new("bash", "allow child B bash");
    card_b.source_agent_id = Some("/root/b".into());
    card_b.source_agent_path = Some("/root/b".into());
    v.permission = Some(card_b);

    // Ctrl+C targets A, preserves B's permission card, and displays Stopping….
    let cancel_ev = v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert_eq!(
        cancel_ev,
        Some(InputEvent::SubagentCancel {
            root_session_id: "root-session-1".into(),
            session_id: "sid-a".into(),
            agent_path: "/root/a".into(),
            expected_turn_id: Some("turn-a".into()),
        })
    );
    assert!(
        v.permission.is_some(),
        "foreground permission card for other agent must remain untouched"
    );
    assert_eq!(v.subagent_cancel_status_line(), Some("Stopping…"));

    assert!(v.overlay_open(OverlayKind::Skills));

    // Repeated Ctrl+C while waiting for confirmation is merged (no duplicate or root CtrlC).
    assert_eq!(
        v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        None
    );

    // Clear permission and cancelling state to verify list overlay Ctrl+C behavior.
    v.permission = None;
    v.overlay(OverlayCommand::Close(OverlayKind::Skills));
    v.subagent_cancel_settled(
        "sid-a",
        Some("turn-a"),
        shell::HostCancelOutcome::StaleOrIdle,
    );
    assert_ne!(v.subagent_cancel_status_line(), Some("Stopping…"));

    // Ctrl+C when /subagents is open closes overlay only.
    v.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
    assert!(v.overlay_open(OverlayKind::Subagents));
    assert_eq!(
        v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        None
    );
    assert!(!v.overlay_open(OverlayKind::Subagents));

    // Ctrl+C when /agents is open closes overlay only.
    v.overlay(OverlayCommand::Open(OverlayOpen::Agents {
        roles: Vec::new(),
    }));
    assert!(v.overlay_open(OverlayKind::Agents));
    assert_eq!(
        v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        None
    );
    assert!(!v.overlay_open(OverlayKind::Agents));
}

#[test]
fn subagent_detail_status_and_stop_follow_the_active_child() {
    let mut v = TuiView::headless_for_test(100, 24);
    let now = Instant::now();
    v.turn_status.begin_turn(now);
    v.turn_status
        .apply_event(&prepared("root-tool", "bash", "parent build"), now);
    let frame = now + Duration::from_secs(421);
    let mut child = snapshot("worker", AgentStatus::Running);
    child.active_turn_id = Some("child-turn".into());
    child.activity_name = Some("read_file".into());
    child.activity_summary = Some("child.rs".into());
    child.segment_started_at =
        Some((chrono::Utc::now() - chrono::Duration::seconds(121)).to_rfc3339());
    v.set_subagents(std::slice::from_ref(&child));
    v.open_live_subagent(child.canonical_path.clone());
    v.draw_at(frame).unwrap();

    let detail = buffer_text(&v);
    assert!(detail.contains("Parent session active"), "{detail}");
    assert!(!detail.contains("parent build"), "{detail}");
    assert!(!detail.contains("7m 01s"), "{detail}");
    assert!(detail.contains("child.rs"), "{detail}");
    let header = row_text(&v, "worker");
    assert!(header.contains("2m "), "{header}");
    assert!(header.contains("Ctrl+C stop"), "{header}");
    assert_eq!(
        v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Some(InputEvent::SubagentCancel {
            root_session_id: child.root_session_id,
            session_id: child.session_id,
            agent_path: child.canonical_path,
            expected_turn_id: child.active_turn_id,
        })
    );
    v.draw_at(frame).unwrap();
    assert!(buffer_has(&v, "Stopping…"));
    assert!(!buffer_has(&v, "Ctrl+C stop"), "{}", buffer_text(&v));

    v.close_subagent_view();
    v.draw_at(frame).unwrap();
    let parent = buffer_text(&v);
    assert!(parent.contains("parent build"), "{parent}");
    assert!(parent.contains("7m 01s"), "{parent}");
    assert!(parent.contains("Ctrl+C stop"), "{parent}");
}

#[test]
fn concurrent_identical_child_calls_stay_visible_until_the_last_finish() {
    let mut v = TuiView::headless_for_test(150, 24);
    push_parent_row(&mut v);
    let mut child = running_snapshot(AgentStatus::Running);
    child.activity_name = Some("bash".into());
    child.activity_summary = Some("Run checks".into());
    for id in ["a", "b"] {
        v.apply_event(&SessionEvent::SubagentUpdated {
            snapshot: child.clone(),
        });
        v.apply_event(&child_stream_event(SessionEvent::ToolStarted {
            call_id: id.into(),
            name: "bash".into(),
            summary: "Run checks".into(),
            display: None,
        }));
    }
    v.apply_event(&child_stream_event(finished("b", "bash", true, "done")));
    v.draw().unwrap();
    assert!(row_text(&v, "Agent ").contains("Run checks"));
    open_selected_row(&mut v, OPEN_AGENT);
    assert!(row_text(&v, "aa11fd156033").contains("Run checks"));

    child.activity_name = None;
    child.activity_summary = None;
    v.apply_event(&SessionEvent::SubagentUpdated { snapshot: child });
    v.apply_event(&child_stream_event(finished("a", "bash", true, "done")));
    v.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: "continuing".into(),
    }));
    v.draw().unwrap();
    assert!(!row_text(&v, "aa11fd156033").contains("Run checks"));
    let list = render_lines(ThemePreference::Oscura, v.subagent_rows(), 150);
    assert!(!list[0].contains("Run checks"));
    v.close_subagent_view();
    v.draw().unwrap();
    let row = row_text(&v, "Agent ");
    assert!(
        row.contains("running") && !row.contains("Run checks"),
        "{row}"
    );
}

#[test]
fn subagent_detail_clears_finished_tool_from_header_while_text_continues() {
    let mut v = TuiView::headless_for_test(120, 24);
    let mut child = running_snapshot(AgentStatus::Running);
    child.active_turn_id = Some("turn-1".into());
    v.set_subagents(std::slice::from_ref(&child));
    v.open_live_subagent(OPEN_AGENT.into());
    v.apply_event(&child_stream_event(SessionEvent::PromptStarted {
        prompt_id: "turn-1".into(),
        text: "compare files".into(),
        skill_name: None,
    }));
    for (id, path) in [("first", "old.rs"), ("second", "current.rs")] {
        child.activity_name = Some("read_file".into());
        child.activity_summary = Some(path.into());
        v.apply_event(&SessionEvent::SubagentUpdated {
            snapshot: child.clone(),
        });
        v.apply_event(&child_stream_event(SessionEvent::ToolStarted {
            call_id: id.into(),
            name: "read_file".into(),
            summary: path.into(),
            display: None,
        }));
    }
    v.apply_event(&child_stream_event(finished(
        "first",
        "read_file",
        true,
        "old",
    )));
    v.draw().unwrap();
    assert!(row_text(&v, "aa11fd156033").contains("current.rs"));

    v.apply_event(&child_stream_event(finished(
        "second",
        "read_file",
        true,
        "new",
    )));
    v.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: "comparing results".into(),
    }));
    v.set_subagents(&[child]);
    v.draw().unwrap();
    let header = row_text(&v, "aa11fd156033");
    assert!(header.contains("Ctrl+C stop"), "{header}");
    assert!(!header.contains("current.rs"), "{header}");
    assert!(
        !header.contains(crate::tui::tool_label("read_file")),
        "{header}"
    );
    assert!(buffer_has(&v, "comparing results"));

    v.apply_event(&child_stream_event(SessionEvent::ToolStarted {
        call_id: "third".into(),
        name: "read_file".into(),
        summary: "current.rs".into(),
        display: None,
    }));
    v.draw().unwrap();
    assert!(row_text(&v, "aa11fd156033").contains("current.rs"));
}

#[test]
fn subagent_detail_redacts_activity_before_fitting_it_to_the_header() {
    let mut v = TuiView::headless_for_test(160, 24);
    let mut child = snapshot("worker", AgentStatus::Running);
    child.active_turn_id = Some("turn-1".into());
    child.activity_name = Some("build api_key=sk-name-SECRET".into());
    child.activity_summary =
        Some("\x1b[32mdeploy\x1b[0m Authorization: Bearer PRIVATE-TOKEN\n$ private command".into());
    v.set_subagents(&[child]);
    v.open_live_subagent("/root/worker".into());
    v.draw().unwrap();
    let header = row_text(&v, "worker");
    assert!(
        header.contains("build") && header.contains("deploy"),
        "{header}"
    );
    for secret in ["SECRET", "PRIVATE-TOKEN", "private command", "[32m"] {
        assert!(!header.contains(secret), "{header}");
    }
    assert!(header.contains("Ctrl+C stop"), "{header}");
    assert!(!buffer_has(&v, "Parent session active"));
}

#[test]
fn subagent_detail_without_an_active_turn_never_offers_to_stop_the_parent() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.begin_turn();
    v.set_subagents(&[snapshot("worker", AgentStatus::Completed)]);
    v.open_live_subagent("/root/worker".into());
    v.draw().unwrap();
    assert!(row_text(&v, "worker").contains("completed"));
    assert!(!buffer_has(&v, "Ctrl+C stop"), "{}", buffer_text(&v));
    v.input.set_text("keep my draft");
    let Some(InputEvent::SubagentCancel {
        session_id,
        expected_turn_id,
        ..
    }) = v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL))
    else {
        panic!("idle Ctrl+C must check the child's inbox")
    };
    assert_eq!(expected_turn_id, None);
    assert_eq!(session_id, v.active_subagent_view().unwrap().session_id);
    v.subagent_cancel_settled(&session_id, None, shell::HostCancelOutcome::StaleOrIdle);
    assert_eq!(v.input.buffer(), "keep my draft");
    v.draw().unwrap();
    assert!(buffer_has(&v, "Subagent already idle"));
    assert!(!turn_idle(&v));
}

#[test]
fn subagent_ctrl_c_requires_a_turn_identity() {
    let mut v = TuiView::headless_for_test(100, 24);
    let mut running = snapshot("/root/a", AgentStatus::Running);
    running.root_session_id = "root-session".into();
    running.session_id = "sid-a".into();
    running.active_turn_id = None;
    v.set_subagents(&[running]);
    v.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
    v.handle_crossterm(key_code(KeyCode::Enter));
    v.draw().expect("draw subagent");
    assert_eq!(v.active_subagent_path(), Some("/root/a"));
    assert_eq!(v.subagent_cancel_status_line(), None);
    assert_eq!(
        v.handle_crossterm(crate::tui::test_support::key_mod(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
        )),
        None,
    );
}

#[test]
fn subagent_view_ctrl_c_cancels_delete_and_rewind_dialogs_instead_of_child() {
    use crate::tui::test_support::key_mod;

    let mut v = TuiView::headless_for_test(100, 24);
    let mut running = snapshot("/root/a", AgentStatus::Running);
    running.root_session_id = "root-session".into();
    running.session_id = "sid-a".into();
    running.active_turn_id = Some("turn-a".into());
    v.set_subagents(&[running]);
    v.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
    v.handle_crossterm(key_code(KeyCode::Enter));
    v.draw().expect("draw subagent");
    assert_eq!(v.active_subagent_path(), Some("/root/a"));

    v.overlay(OverlayCommand::Open(OverlayOpen::Delete));
    assert!(v.overlay_open(OverlayKind::Delete));
    assert_eq!(
        v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Some(InputEvent::DeleteCancel)
    );
    assert!(!v.overlay_open(OverlayKind::Delete));
    assert_eq!(v.subagent_cancel_status_line(), Some("Ctrl+C stop"));

    v.overlay(OverlayCommand::Open(OverlayOpen::RewindConfirm {
        target: 1,
        preview: "prompt".into(),
    }));
    assert!(v.overlay_open(OverlayKind::Rewind));
    assert_eq!(
        v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Some(InputEvent::RewindCancel)
    );
    assert!(!v.overlay_open(OverlayKind::Rewind));
    assert_eq!(v.subagent_cancel_status_line(), Some("Ctrl+C stop"));
}

#[test]
fn subagent_mcps_and_skills_overlays_are_read_only_in_subsession() {
    let mut v = TuiView::headless_for_test(100, 24);
    let mut snap_a = snapshot("/root/a", AgentStatus::Running);
    snap_a.session_id = "sid-a".into();
    v.set_subagents(&[snap_a]);
    v.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
    assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());
    v.draw().expect("draw subagent");

    let ctrl_r = || key_mod(KeyCode::Char('r'), KeyModifiers::CONTROL);

    // /mcps opened inside subagent is read-only and blocks reconnect key `Ctrl+R`.
    v.overlay(OverlayCommand::Open(OverlayOpen::Mcps {
        servers: vec![crate::ui::McpsOverlayRow {
            name: "docs".into(),
            status: mcp::McpServerStatus::Failed,
            tool_count: 0,
            last_error: Some("offline".into()),
            tools: Vec::new(),
        }],
    }));
    assert!(v.overlays.mcps.as_ref().is_some_and(|s| s.read_only));
    assert_eq!(v.handle_crossterm(ctrl_r()), None);
    assert!(v.overlays.prompt_history.is_none());
    assert_eq!(v.handle_crossterm(key_code(KeyCode::Char('r'))), None);
    assert_eq!(v.overlays.modal_list.query, "r");
    assert_eq!(v.handle_crossterm(key_code(KeyCode::Esc)), None);
    assert!(v.overlay_open(OverlayKind::Mcps));
    assert_eq!(v.handle_crossterm(key_code(KeyCode::Esc)), None);
    assert!(!v.overlay_open(OverlayKind::Mcps));

    // /skills opened inside subagent is read-only and blocks toggle `Space` and reload `Ctrl+R`.
    v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
        items: vec![crate::ui::SkillsOverlayItem::Skill {
            skill: SkillInfo {
                name: "review".into(),
                description: "Review code".into(),
                path: "/tmp/review/SKILL.md".into(),
                base_directory: "/tmp/review".into(),
                model_base_directory: "/tmp/review".into(),
                source: "/tmp/review/SKILL.md".into(),
                model_source: "/tmp/review/SKILL.md".into(),
                hash: "h".into(),
                enabled: true,
                user_invocable: true,
                disable_model_invocation: false,
                argument_hint: None,
            },
            group: crate::extensions_ui::SkillModalGroup::Project,
        }],
    }));
    assert!(v.overlays.skills.as_ref().is_some_and(|s| s.read_only));
    assert_eq!(v.handle_crossterm(key_code(KeyCode::Char(' '))), None);
    assert_eq!(v.handle_crossterm(ctrl_r()), None);
    assert!(v.overlays.prompt_history.is_none());
    assert_eq!(v.handle_crossterm(key_code(KeyCode::Char('r'))), None);
    assert_eq!(v.overlays.modal_list.query, "r");
    assert_eq!(v.handle_crossterm(key_code(KeyCode::Esc)), None);
    assert!(v.overlay_open(OverlayKind::Skills));
    assert_eq!(v.handle_crossterm(key_code(KeyCode::Esc)), None);
    assert!(!v.overlay_open(OverlayKind::Skills));

    // Empty /skills in subagent also blocks `Ctrl+R` reload.
    v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
        items: Vec::new(),
    }));
    assert!(v.overlays.skills.as_ref().is_some_and(|s| s.read_only));
    assert_eq!(v.handle_crossterm(ctrl_r()), None);
    assert_eq!(v.handle_crossterm(key_code(KeyCode::Char('r'))), None);
}

#[test]
fn subagent_empty_session_id_backfill_and_closed_reload_migrate_draft() {
    // Case A: active view opens with empty session_id -> SubagentUpdated backfills session_id & migrates draft.
    let mut v = TuiView::headless_for_test(100, 24);
    let mut snap_a = snapshot("/root/a", AgentStatus::Running);
    snap_a.session_id.clear();
    v.set_subagents(&[snap_a.clone()]);
    v.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
    assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());
    v.draw().expect("draw /root/a");
    assert_eq!(v.active_subagent_path(), Some("/root/a"));
    assert_eq!(v.active_subagent_view().unwrap().session_id, "");

    assert!(v.handle_crossterm(key_code(KeyCode::Char('a'))).is_none());
    assert_eq!(v.input.buffer(), "a");
    assert!(v.session_drafts.contains_key("/root/a"));
    let draft_gen = v.session_drafts["/root/a"].generation;

    let mut backfilled = snap_a;
    backfilled.session_id = "sid-a".into();
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: backfilled,
    });
    assert_eq!(v.active_subagent_view().unwrap().session_id, "sid-a");
    assert!(!v.session_drafts.contains_key("/root/a"));
    assert_eq!(
        v.session_drafts
            .get("sid-a")
            .map(|d| (d.generation, d.draft.text.as_str())),
        Some((draft_gen, "a"))
    );
    v.subagent_submit_settled("sid-a", draft_gen, Ok(()));
    assert!(v.input.is_empty());

    // Case B: user leaves unloaded view with empty session_id before ReloadedAndStarted returns -> still migrates & clears!
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    let mut snap_b = snapshot("/root/b", AgentStatus::Completed);
    snap_b.session_id.clear();
    snap_b.resident = false;
    snap_b.resumable = true;
    v.set_subagents(&[snap_b.clone()]);
    v.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
    assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());
    v.draw().expect("draw /root/b");
    assert!(v.handle_crossterm(key_code(KeyCode::Char('b'))).is_none());
    let draft_b_gen = v.session_drafts["/root/b"].generation;

    // Return to root before reload settles.
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert_eq!(v.active_subagent_path(), None);

    v.upgrade_subagent_to_live("sid-b", "/root/b");
    v.subagent_submit_settled("sid-b", draft_b_gen, Ok(()));
    assert!(!v.session_drafts.contains_key("/root/b"));
    assert_eq!(v.session_drafts["sid-b"].draft.text, "");

    // Reopening /root/b with backfilled session_id must have cleared draft, not leaked "b".
    let mut snap_b_live = snap_b;
    snap_b_live.session_id = "sid-b".into();
    snap_b_live.resident = true;
    v.set_subagents(&[snap_b_live]);
    v.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
    assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());
    v.draw().expect("reopen /root/b");
    assert!(
        v.input.is_empty(),
        "reopened draft leaked: {}",
        v.input.buffer()
    );
}

#[test]
fn agents_overlay_search_and_details_in_child_preserve_the_draft_and_focus() {
    let mut v = TuiView::headless_for_test(40, 22);
    v.input.insert_str("parent draft");
    v.set_subagents(&[snapshot("worker", AgentStatus::Completed)]);
    v.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
    assert_eq!(v.handle_crossterm(key_code(KeyCode::Enter)), None);
    v.draw().unwrap();
    assert_eq!(v.active_subagent_path(), Some("/root/worker"));
    v.input.insert_str("worker draft");
    v.overlay(OverlayCommand::Open(OverlayOpen::Agents {
        roles: vec![crate::ui::RoleCatalogItem::from_role(
            &agent::AgentRole {
                name: "reviewer".into(),
                description: "Review changes".into(),
                prompt_mode: Some(agent::PromptMode::Full),
                ..agent::AgentRole::default()
            },
            None,
        )],
    }));
    assert_eq!(v.handle_crossterm(Event::Paste("review".into())), None);
    v.draw().unwrap();
    assert!(buffer_has(&v, "Search  [review]"));
    assert_eq!(v.handle_crossterm(key_code(KeyCode::Enter)), None);
    v.draw().unwrap();
    assert!(buffer_has(&v, "Prompt mode  full"));
    assert_eq!(v.handle_crossterm(key_code(KeyCode::Esc)), None);
    v.draw().unwrap();
    assert!(buffer_has(&v, "Search  [review]"));
    assert_eq!(v.handle_crossterm(key_code(KeyCode::Esc)), None);
    v.draw().unwrap();
    assert!(buffer_has(&v, "Search  []"));
    assert_eq!(v.handle_crossterm(key_code(KeyCode::Esc)), None);
    assert!(!v.overlay_open(OverlayKind::Agents));
    assert_eq!(v.active_subagent_path(), Some("/root/worker"));
    assert_eq!(v.input.buffer(), "worker draft");
    assert_eq!(v.handle_crossterm(key_code(KeyCode::Esc)), None);
    assert_eq!(v.input.buffer(), "parent draft");
}

#[test]
fn old_subagent_cancel_feedback_keeps_the_next_turn_stopping() {
    let mut view = TuiView::headless_for_test(100, 24);
    let mut child = snapshot("worker", AgentStatus::Running);
    child.active_turn_id = Some("turn-1".into());
    view.set_subagents(&[child.clone()]);
    view.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
    view.handle_crossterm(key_code(KeyCode::Enter));
    view.draw().unwrap();
    let ctrl_c = || key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(matches!(
        view.handle_crossterm(ctrl_c()),
        Some(InputEvent::SubagentCancel { .. })
    ));
    child.active_turn_id = Some("turn-2".into());
    view.set_subagents(&[child.clone()]);
    assert!(matches!(
        view.handle_crossterm(ctrl_c()),
        Some(InputEvent::SubagentCancel { .. })
    ));

    view.subagent_cancel_settled(
        &child.session_id,
        Some("turn-1"),
        shell::HostCancelOutcome::StaleOrIdle,
    );
    assert_eq!(view.subagent_cancel_status_line(), Some("Stopping…"));
    assert!(view.toast.is_none());
}

#[test]
fn subagent_review_image_commands_use_scoped_routing() {
    let mut v = TuiView::headless_for_test(100, 24);
    push_parent_row(&mut v);
    v.set_subagents(&[running_snapshot(AgentStatus::Running)]);
    open_selected_row(&mut v, OPEN_AGENT);
    for command in [
        "/compact",
        "/copy last",
        "/skills review notes",
        "/review notes",
    ] {
        v.input.set_text(&format!("{command} "));
        assert!(v
            .input
            .insert_image(protocol::ImageRef::path("picture.png")));
        let event = v.submit_subagent_composer();
        if command.contains("review") {
            assert!(
                matches!(event, Some(InputEvent::SubagentSkillInvoke { ref name, ref args, .. }) if name == "review" && args == "notes"),
                "{event:?}"
            );
        } else {
            assert_eq!(event, None, "{command}");
            assert!(v.toast.is_some());
        }
        assert_eq!(v.input.image_spans().len(), 1);
    }
}

#[test]
fn interrupted_subagent_steer_keeps_draft_and_shows_rejection() {
    let mut v = TuiView::headless_for_test(100, 24);
    push_parent_row(&mut v);
    let mut child = running_snapshot(AgentStatus::Running);
    child.active_turn_id = Some("current".into());
    v.set_subagents(&[child]);
    open_selected_row(&mut v, OPEN_AGENT);
    v.input.set_text("only correct this turn");
    let Some(InputEvent::SubagentSubmit {
        draft_generation, ..
    }) = v.submit_subagent_composer()
    else {
        panic!("expected a child submission");
    };
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: running_snapshot(AgentStatus::Interrupted),
    });
    v.subagent_submit_settled(
        OPEN_AGENT_SID,
        draft_generation,
        Err("steer cancelled before injection".into()),
    );
    assert_eq!(v.input.buffer(), "only correct this turn");
    assert_eq!(
        v.toast.as_ref().unwrap().text,
        "steer cancelled before injection"
    );
}

#[test]
fn subagent_review_submit_upgrades_externally_reloaded_replay() {
    let mut v = TuiView::headless_for_test(100, 24);
    v.bind_subagent_reader(Some(Arc::new(MockReloadTranscriptReader {
        items: std::sync::Mutex::new(vec![ConversationItem::user("history")]),
    })));
    push_parent_row(&mut v);
    let mut snapshot = running_snapshot(AgentStatus::Completed);
    snapshot.resident = false;
    v.apply_event(&SessionEvent::SubagentUpdated { snapshot });
    open_selected_row(&mut v, OPEN_AGENT);
    assert!(!v.active_subagent_view().unwrap().is_live());
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: running_snapshot(AgentStatus::Running),
    });
    v.input.set_text("keep going");
    let Some(InputEvent::SubagentSubmit {
        draft_generation, ..
    }) = v.submit_subagent_composer()
    else {
        panic!("expected submit")
    };
    v.subagent_submit_settled(OPEN_AGENT_SID, draft_generation, Ok(()));
    assert!(v.active_subagent_view().unwrap().is_live());
    assert!(v.input.is_empty());
}

#[test]
fn changes_panel_in_subagent_shows_parent_name_or_id_and_turn_scope() {
    use crate::ui::OverlayAck;
    use tools::{ChangesAvailability, FileChangeSnapshot, FileChangeStatus, TurnDiffSnapshot};

    let mut v = TuiView::headless_for_test(100, 24);
    v.bind_changes("parent-sess-9999");
    v.set_subagents(&[running_snapshot(AgentStatus::Running)]);
    v.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
    assert_eq!(v.handle_crossterm(key_code(KeyCode::Enter)), None);
    v.draw().unwrap();
    assert_eq!(v.active_subagent_path(), Some(OPEN_AGENT));
    assert!(v.composer_has_focus());

    v.input.insert_str("subagent draft");
    assert!(v.handle_crossterm(key_code(KeyCode::Left)).is_none());
    assert!(v.handle_crossterm(key_code(KeyCode::Left)).is_none());
    let cursor_before = v.input.cursor();
    assert_eq!(cursor_before, "subagent dra".len());

    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Changes)),
        OverlayAck::Hosted
    );
    assert!(v.overlay_open(OverlayKind::Changes));

    // 1a. Neither rename nor first prompt summary available -> falls back to parent_session_id.
    v.set_changes_parent_name(None);
    v.draw().unwrap();
    assert!(
        buffer_has(&v, "Parent session \u{00b7} parent-sess-9999"),
        "{}",
        v.test_backend()
    );

    // 1b. First user prompt summary fallback.
    let prompt_fallback =
        crate::session_ui::resolve_parent_session_name(&[ConversationItem::user("Fix login bug")]);
    v.set_changes_parent_name(prompt_fallback.as_deref());
    v.draw().unwrap();
    assert!(
        buffer_has(&v, "Parent session \u{00b7} Fix login bug"),
        "{}",
        v.test_backend()
    );

    // 1c. Explicit rename takes precedence.
    v.set_changes_parent_name(Some("Release prep"));
    v.draw().unwrap();
    assert!(
        buffer_has(&v, "Parent session \u{00b7} Release prep"),
        "{}",
        v.test_backend()
    );

    // 2. Turn scope and new-turn loading state.
    v.apply_event(&SessionEvent::PromptStarted {
        prompt_id: "turn-1".into(),
        text: "implement".into(),
        skill_name: None,
    });
    v.draw().unwrap();
    assert!(buffer_has(&v, "Current turn"), "{}", v.test_backend());
    assert!(
        buffer_has(&v, "Loading turn changes\u{2026}"),
        "{}",
        v.test_backend()
    );

    v.set_changes(&TurnDiffSnapshot {
        parent_session_id: "parent-sess-9999".into(),
        turn_id: Some("turn-1".into()),
        revision: 1,
        availability: ChangesAvailability::Ready,
        files: vec![FileChangeSnapshot {
            path: "src/sub.rs".into(),
            status: FileChangeStatus::Modified,
            additions: Some(4),
            deletions: Some(2),
        }],
    });
    v.draw().unwrap();
    assert!(buffer_has(&v, "Current turn"), "{}", v.test_backend());
    assert!(buffer_has(&v, "src/sub.rs"), "{}", v.test_backend());
    assert!(buffer_has(&v, "+4 \u{2212}2"), "{}", v.test_backend());
    assert!(!buffer_has(&v, "Loading turn changes"));

    v.apply_event(&SessionEvent::TurnEnded {
        report: None,
        prompt_id: "turn-1".into(),
        outcome: TurnOutcome::Completed {
            final_text: "done".into(),
        },
    });
    v.draw().unwrap();
    assert!(
        buffer_has(&v, "Last completed turn"),
        "{}",
        v.test_backend()
    );
    assert!(buffer_has(&v, "src/sub.rs"), "{}", v.test_backend());

    // Starting turn 2 shows loading state until turn-2 snapshot arrives.
    v.apply_event(&SessionEvent::PromptStarted {
        prompt_id: "turn-2".into(),
        text: "next".into(),
        skill_name: None,
    });
    v.draw().unwrap();
    assert!(buffer_has(&v, "Current turn"), "{}", v.test_backend());
    assert!(
        buffer_has(&v, "Loading turn changes\u{2026}"),
        "{}",
        v.test_backend()
    );
    assert!(!buffer_has(&v, "src/sub.rs"), "{}", v.test_backend());

    // 3. Esc closes modal and returns to subagent composer with draft and cursor intact.
    assert_eq!(v.handle_crossterm(key_code(KeyCode::Esc)), None);
    assert!(!v.overlay_open(OverlayKind::Changes));
    assert_eq!(v.active_subagent_path(), Some(OPEN_AGENT));
    assert_eq!(v.input.buffer(), "subagent draft");
    assert_eq!(v.input.cursor(), cursor_before);
    assert!(v.composer_has_focus());
}

fn completed_background_task(session_id: &str, task_id: &str, code: i32) -> SessionEvent {
    SessionEvent::TaskCompleted {
        session_id: session_id.into(),
        task_id: task_id.into(),
        tool_call_id: None,
        label: "build target".into(),
        duration_ms: 100,
        termination: tools::TerminationReason::Exited(code),
        output_drain_incomplete: false,
        cleanup_unconfirmed: false,
        log_availability: tools::LogAvailability::Available,
        summary: String::new(),
        correlation: None,
    }
}

#[tokio::test]
async fn subagent_detail_reports_parent_and_child_task_failures_once_without_splitting_markdown() {
    let mut rt = crate::session_ui_tests::test_runtime();
    let mut v = TuiView::headless_for_test(90, 24);
    push_parent_row(&mut v);
    v.set_subagents(&[running_snapshot(AgentStatus::Running)]);
    v.draw().unwrap();
    open_selected_row(&mut v, OPEN_AGENT);
    v.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: "```rust\nlet joined".into(),
    }));
    v.draw().unwrap();
    assert!(buffer_has(&v, "joined"), "{}", v.test_backend());
    let original = v
        .active_subagent_view()
        .unwrap()
        .transcript
        .entries()
        .last()
        .unwrap()
        .id();

    // Independent sessions may reuse a task id. Replaying either must not replace the other.
    let parent = completed_background_task("dummy", "b-shared", 7);
    let child = child_stream_event(completed_background_task(OPEN_AGENT_SID, "b-shared", 8));
    for (event, source, status) in [
        (&parent, "Parent", "exit 7"),
        (&child, OPEN_AGENT, "exit 8"),
    ] {
        v.apply_event(event);
        rt.apply_task_lifecycle_event(event, &mut v).await;
        for width in [20, 24, 90] {
            v.test_backend_mut().resize(width, 24);
            v.handle_crossterm(Event::Resize(width, 24));
            v.draw().unwrap();
            assert!(buffer_has(&v, status), "{}", v.test_backend());
            if source == "Parent" {
                assert!(buffer_has(&v, source), "{}", v.test_backend());
            }
        }
        let toast = v.toast.as_ref().unwrap();
        assert_eq!(toast.kind, ToastKind::Danger);
        assert!(toast.text.contains(source), "{}", toast.text);
        assert!(v.notifications.iter().any(|(detail, kind)| {
            *kind == ToastKind::Danger && detail.contains(source) && detail.contains(status)
        }));
    }
    for event in [&parent, &child] {
        v.apply_event(event);
        rt.apply_task_lifecycle_event(event, &mut v).await;
    }
    assert_eq!(
        v.notifications
            .iter()
            .filter(|(s, _)| s.contains("b-shared"))
            .count(),
        2
    );
    let records: Vec<_> = v
        .transcript
        .entries()
        .iter()
        .filter_map(|entry| match entry {
            TranscriptEntry::System { text, .. } if text.contains("b-shared") => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(records.len(), 1);
    assert!(records[0].contains("exit 7"));
    v.apply_event(&child_stream_event(SessionEvent::TextDelta {
        text: "value = 1;\n```".into(),
    }));
    v.draw().unwrap();
    assert!(buffer_has(&v, "joinedvalue"), "{}", v.test_backend());
    assert!(matches!(
        v.active_subagent_view().unwrap().transcript.entries().last(),
        Some(TranscriptEntry::Assistant { id, text, live: true, .. })
            if *id == original && text.contains("joinedvalue")
    ));
    v.close_subagent_view();
    v.draw().unwrap();
    assert!(!buffer_has(&v, "exit 8"), "{}", v.test_backend());
}

#[tokio::test]
async fn hidden_subagent_tasks_and_visible_successes_do_not_notify_the_parent() {
    let mut rt = crate::session_ui_tests::test_runtime();
    let mut v = TuiView::headless_for_test(90, 24);
    push_parent_row(&mut v);
    v.set_subagents(&[running_snapshot(AgentStatus::Running)]);
    let hidden = child_stream_event(completed_background_task(OPEN_AGENT_SID, "b-hidden", 7));
    v.apply_event(&hidden);
    rt.apply_task_lifecycle_event(&hidden, &mut v).await;
    v.draw().unwrap();
    open_selected_row(&mut v, OPEN_AGENT);
    let mut sibling = child_stream_event(completed_background_task("other", "b-other", 8));
    if let SessionEvent::SubagentTranscript {
        agent_id,
        correlation,
        ..
    } = &mut sibling
    {
        *agent_id = "other".into();
        correlation.session_id = "other".into();
        correlation.agent_path = "/root/other".into();
    }
    let success = child_stream_event(completed_background_task(OPEN_AGENT_SID, "b-ok", 0));
    for event in [&sibling, &success] {
        v.apply_event(event);
        rt.apply_task_lifecycle_event(event, &mut v).await;
    }
    v.draw().unwrap();
    assert!(rt.reported_completed_tasks.is_empty());
    assert!(rt.task_completions.is_none());
    assert!(!v
        .notifications
        .iter()
        .any(|(text, _)| text.contains("build target")));
    assert!(!buffer_has(&v, "exit 7"), "{}", v.test_backend());
    assert!(!buffer_has(&v, "exit 8"), "{}", v.test_backend());
    assert!(!v.transcript.entries().iter().any(|entry| matches!(
        entry, TranscriptEntry::System { text, .. } if text.contains("build target")
    )));
}

#[test]
fn pre_acceptance_spawn_persistence_and_coordination_failures_use_agent_row_without_tool_names() {
    let reason = "cannot create subagents directory /tmp/demo/subagents: Permission denied";
    let persistence_preview = serde_json::json!({
        "error": "persistence",
        "message": format!("Subagent state could not be saved: {reason}"),
    })
    .to_string();
    let spawn_args = serde_json::json!({
        "task_name": "explorer",
        "message": "inspect auth",
        "agent_type": "explorer",
    });
    let spawn_summary = tools::history_summary(Path::new("."), "spawn_agent", &spawn_args).unwrap();

    let mut v = TuiView::headless_for_test(140, 24);
    v.begin_turn();
    v.apply_event(&prepared("spawn-fail", "spawn_agent", &spawn_summary));
    v.apply_event(&finished(
        "spawn-fail",
        "spawn_agent",
        false,
        &persistence_preview,
    ));
    v.draw().unwrap();

    let live = buffer_text(&v);
    assert!(
        live.contains(&format!(r#"◈ Agent "explorer" failed · {reason}"#)),
        "{live}"
    );
    assert!(!live.contains("Spawn"), "{live}");
    assert!(!live.contains("spawn_agent"), "{live}");
    assert!(!live.contains("Subagent"), "{live}");
    assert!(
        !live.contains("Subagent state could not be saved:"),
        "{live}"
    );

    // Expanding the failed row reveals the full persistence message.
    let failure_id = v
        .transcript
        .entries()
        .iter()
        .find_map(|entry| match entry {
            TranscriptEntry::SubagentFailure { id, .. } => Some(*id),
            _ => None,
        })
        .expect("subagent failure entry");
    v.transcript.toggle_collapsed(failure_id);
    v.draw().unwrap();
    let expanded = buffer_text(&v);
    assert!(
        expanded.contains(&format!("Subagent state could not be saved: {reason}")),
        "{expanded}"
    );

    // History replay renders the exact same Agent failure row.
    let mut failure_item = ConversationItem::tool_result("spawn-fail", &persistence_preview);
    if let ConversationItem::ToolResult(result) = &mut failure_item {
        result.ok = Some(false);
        result.outcome = Some(protocol::InvocationOutcome::Failed);
    }
    let mut replayed = TuiView::headless_for_test(140, 24);
    replayed.replace_items(&[
        ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                id: "spawn-fail".into(),
                name: "spawn_agent".into(),
                arguments: spawn_args.to_string(),
            }],
        ),
        failure_item,
    ]);
    replayed.draw().unwrap();
    let replay_text = buffer_text(&replayed);
    assert!(
        replay_text.contains(&format!(r#"◈ Agent "explorer" failed · {reason}"#)),
        "{replay_text}"
    );
    assert!(!replay_text.contains("Spawn"), "{replay_text}");
    assert!(!replay_text.contains("spawn_agent"), "{replay_text}");
    assert!(!replay_text.contains("Subagent"), "{replay_text}");

    // All four coordination tools keep the Agent shape on failure with zero tool names or raw labels.
    let mut coord = TuiView::headless_for_test(140, 24);
    let send_args = serde_json::json!({"target": "worker_a", "mode": "steer", "message": "go"});
    let send_summary =
        tools::history_summary(Path::new("."), "send_agent_message", &send_args).unwrap();
    let interrupt_args = serde_json::json!({"target": "worker_b"});
    let interrupt_summary =
        tools::history_summary(Path::new("."), "interrupt_agent", &interrupt_args).unwrap();

    coord.apply_event(&prepared("c-send", "send_agent_message", &send_summary));
    coord.apply_event(&finished(
        "c-send",
        "send_agent_message",
        false,
        r#"{"error":"not_found","message":"No subagent with that id exists in this session."}"#,
    ));
    coord.apply_event(&prepared("c-int", "interrupt_agent", &interrupt_summary));
    coord.apply_event(&finished(
        "c-int",
        "interrupt_agent",
        false,
        r#"{"error":"not_found","message":"No subagent with that id exists in this session."}"#,
    ));
    coord.apply_event(&prepared("c-wait", "wait_agent", "{}"));
    coord.apply_event(&finished(
        "c-wait",
        "wait_agent",
        false,
        r#"{"error":"runtime","message":"wait backend failed"}"#,
    ));
    coord.apply_event(&prepared("c-list", "list_agents", "{}"));
    coord.apply_event(&finished(
        "c-list",
        "list_agents",
        false,
        r#"{"error":"result_too_large","message":"Agent list exceeds 64 KiB; retry with a narrower path_prefix."}"#,
    ));
    coord.draw().unwrap();
    let coord_text = buffer_text(&coord);
    assert!(
        coord_text.contains(
            r#"◈ Agent "worker_a" failed · No subagent with that id exists in this session."#
        ),
        "{coord_text}"
    );
    assert!(
        coord_text.contains(
            r#"◈ Agent "worker_b" failed · No subagent with that id exists in this session."#
        ),
        "{coord_text}"
    );
    assert!(
        coord_text.contains("◈ Agent wait failed · wait backend failed"),
        "{coord_text}"
    );
    assert!(
        coord_text.contains("◈ Agent failed · Agent list exceeds 64 KiB"),
        "{coord_text}"
    );
    for forbidden in [
        "spawn_agent",
        "send_agent_message",
        "interrupt_agent",
        "wait_agent",
        "list_agents",
        "Spawn",
        "Message",
        "Interrupt",
        "List agents",
        "Subagent",
    ] {
        assert!(
            !coord_text.contains(forbidden),
            "forbidden `{forbidden}` in:\n{coord_text}"
        );
    }

    // Normal subagent spawn and elapsed display remain unchanged.
    let mut normal = TuiView::headless_for_test(140, 24);
    normal.apply_event(&prepared("spawn-ok", "spawn_agent", &spawn_summary));
    normal.apply_event(&finished(
        "spawn-ok",
        "spawn_agent",
        true,
        r#"{"task_name":"/root/explorer","message_id":"m-1"}"#,
    ));
    let mut snap = snapshot("explorer", AgentStatus::Completed);
    snap.segment_elapsed_ms = Some(12_000);
    normal.apply_event(&SessionEvent::SubagentUpdated { snapshot: snap });
    normal.draw().unwrap();
    let normal_text = buffer_text(&normal);
    assert!(
        normal_text.contains(r#"◈ Agent "explorer" completed · 12s"#),
        "{normal_text}"
    );
}

#[test]
fn subagent_failure_ignores_error_category_summaries_and_maps_empty_previews() {
    for (call_id, tool, category, raw_msg, expected_reason) in [
        (
            "c-persist",
            "spawn_agent",
            "persistence",
            "Subagent state could not be saved: cannot stat /tmp/subagents: Permission denied",
            "cannot stat /tmp/subagents: Permission denied",
        ),
        (
            "c-invalid",
            "spawn_agent",
            "invalid_arguments",
            "task_name must not be empty",
            "task_name must not be empty",
        ),
        (
            "c-cap",
            "spawn_agent",
            "capacity_exceeded",
            "The subagent limit has been reached.",
            "The subagent limit has been reached.",
        ),
        (
            "c-notfound",
            "send_agent_message",
            "not_found",
            "No subagent with that id exists in this session.",
            "No subagent with that id exists in this session.",
        ),
    ] {
        let mut v = TuiView::headless_for_test(140, 24);
        v.begin_turn();
        // ToolCallPrepared without a task_name/target, followed by real shell
        // ToolFinished where summary equals the error category name.
        v.apply_event(&prepared(call_id, tool, tool));
        v.apply_event(&SessionEvent::tool_finished(
            call_id,
            tool,
            protocol::InvocationOutcome::Failed,
            category,
            serde_json::json!({ "error": category, "message": raw_msg }).to_string(),
            false,
            None,
        ));
        v.draw().unwrap();
        let text = buffer_text(&v);
        assert!(
            text.contains(&format!("◈ Agent failed · {expected_reason}")),
            "{category}: {text}"
        );
        assert!(
            !text.contains(&format!(r#"Agent "{category}" failed"#)),
            "error category `{category}` misparsed as task name:\n{text}"
        );
    }

    // Empty preview with category summary renders human-readable text without underscores.
    let mut empty_preview = TuiView::headless_for_test(140, 24);
    empty_preview.begin_turn();
    empty_preview.apply_event(&prepared("c-empty", "spawn_agent", "spawn_agent"));
    empty_preview.apply_event(&SessionEvent::tool_finished(
        "c-empty",
        "spawn_agent",
        protocol::InvocationOutcome::Failed,
        "capacity_exceeded",
        "",
        false,
        None,
    ));
    empty_preview.draw().unwrap();
    let empty_text = buffer_text(&empty_preview);
    assert!(
        empty_text.contains("◈ Agent failed · subagent limit reached"),
        "{empty_text}"
    );
    assert!(!empty_text.contains("capacity_exceeded"), "{empty_text}");
}

#[test]
fn subagent_failure_is_navigable_in_child_view_redacts_secrets_and_handles_narrow_widths() {
    // 1. Child view containing only a SubagentFailure is navigable via Tab/Enter.
    let mut v = TuiView::headless_for_test(120, 24);
    push_parent_row(&mut v);
    v.open_live_subagent(OPEN_AGENT.into());
    let nested_reason = "cannot create /tmp/child/subagents with sk-proj-secret123456: EACCES";
    let nested_preview = serde_json::json!({
        "error": "persistence",
        "message": format!("Subagent state could not be saved: {nested_reason}"),
    })
    .to_string();
    v.apply_event(&child_stream_event(prepared(
        "child-fail",
        "spawn_agent",
        r#"{"task_name":"leaf"}"#,
    )));
    v.apply_event(&child_stream_event(SessionEvent::tool_finished(
        "child-fail",
        "spawn_agent",
        protocol::InvocationOutcome::Failed,
        "persistence",
        nested_preview,
        false,
        None,
    )));
    v.draw().unwrap();
    let child_buf = buffer_text(&v);
    assert!(
        child_buf.contains(r#"◈ Agent "leaf" failed · cannot create /tmp/child/subagents"#),
        "{child_buf}"
    );
    assert!(!child_buf.contains("sk-proj-secret123456"), "{child_buf}");

    v.handle_crossterm(key_code(KeyCode::Tab));
    v.handle_crossterm(key_code(KeyCode::Enter));
    v.draw().unwrap();
    let expanded = buffer_text(&v);
    assert!(
        expanded.contains("Subagent state could not be saved:")
            && expanded.contains("[REDACTED]")
            && expanded.contains("/tmp/child/subagents"),
        "{expanded}"
    );
    assert!(!expanded.contains("sk-proj-secret123456"), "{expanded}");

    // 2. Narrow widths preserve `failed` cleanly without double spaces or truncating `failed`.
    let mut narrow_wait = TuiView::headless_for_test(16, 12);
    narrow_wait.apply_event(&prepared("w-narrow", "wait_agent", "{}"));
    narrow_wait.apply_event(&SessionEvent::tool_finished(
        "w-narrow",
        "wait_agent",
        protocol::InvocationOutcome::Failed,
        "runtime",
        r#"{"error":"runtime","message":"timeout"}"#,
        false,
        None,
    ));
    narrow_wait.draw().unwrap();
    let wait_line = row_text(&narrow_wait, "failed");
    assert!(wait_line.contains("◈ Agent failed"), "{wait_line}");
    assert!(!wait_line.contains("◈  failed"), "{wait_line}");

    let mut narrow_exact = TuiView::headless_for_test(11, 12);
    narrow_exact.apply_event(&prepared(
        "s-narrow-exact",
        "spawn_agent",
        r#"{"task_name":"explorer"}"#,
    ));
    narrow_exact.apply_event(&SessionEvent::tool_finished(
        "s-narrow-exact",
        "spawn_agent",
        protocol::InvocationOutcome::Failed,
        "runtime",
        r#"{"error":"runtime","message":"boom"}"#,
        false,
        None,
    ));
    narrow_exact.draw().unwrap();
    let narrow_exact_line = row_text(&narrow_exact, "failed");
    assert!(
        narrow_exact_line.contains("◈ failed"),
        "{narrow_exact_line}"
    );
    assert!(
        !narrow_exact_line.contains("◈  failed"),
        "{narrow_exact_line}"
    );

    let mut ultra_narrow = TuiView::headless_for_test(9, 12);
    ultra_narrow.apply_event(&prepared(
        "s-narrow",
        "spawn_agent",
        r#"{"task_name":"explorer"}"#,
    ));
    ultra_narrow.apply_event(&SessionEvent::tool_finished(
        "s-narrow",
        "spawn_agent",
        protocol::InvocationOutcome::Failed,
        "runtime",
        r#"{"error":"runtime","message":"boom"}"#,
        false,
        None,
    ));
    ultra_narrow.draw().unwrap();
    let ultra_line = row_text(&ultra_narrow, "failed");
    assert!(ultra_line.contains("failed"), "{ultra_line}");
    assert!(!ultra_line.contains("◈failed"), "{ultra_line}");
    assert!(!ultra_line.contains("◈  failed"), "{ultra_line}");
}

#[test]
fn nested_subagent_relative_target_shows_action_in_all_three_views() {
    let mut child = snapshot("/root/build/worker", AgentStatus::Running);
    child.activity_name = Some("send_agent_message".into());
    child.activity_summary = Some(r#"{"target":"leaf","mode":"steer","message":"PRIVATE"}"#.into());
    let mut v = TuiView::headless_for_test(140, 24);
    v.apply_event(&prepared("spawn", "spawn_agent", "spawn_agent"));
    v.apply_event(&finished(
        "spawn",
        "spawn_agent",
        true,
        &spawn_preview("/root/build/worker", "running", "msg"),
    ));
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: child.clone(),
    });
    v.draw().unwrap();
    let parent = row_text(&v, "worker");
    let list = render_lines(ThemePreference::Oscura, std::slice::from_ref(&child), 140);
    v.open_live_subagent(child.canonical_path);
    v.draw().unwrap();
    let header = row_text(&v, "worker");
    for line in [&parent, &list[0], &header] {
        assert!(line.contains(r#"Sending message to "leaf""#), "{line}");
        assert!(!line.contains('{') && !line.contains("PRIVATE"), "{line}");
    }
}

#[tokio::test]
async fn spawn_tool_started_with_permission_preview_summary_keeps_task_name() {
    let args = serde_json::json!({"task_name": "reviewer-tests", "message": "PRIVATE"});
    let ctx = tools::ToolContext::new(
        PathBuf::from("."),
        tokio_util::sync::CancellationToken::new(),
    );
    let preview = tools::permission_preview(&ctx, "c-preview", "spawn_agent", &args).await;
    assert_eq!(preview.summary, "reviewer-tests");

    let mut v = TuiView::headless_for_test(110, 24);
    v.begin_turn();
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "c-preview".into(),
        name: "spawn_agent".into(),
        summary: preview.summary,
        display: preview.display,
    });
    v.draw().unwrap();
    let (_, line) = row_above_input(&v);
    assert!(
        line.contains(r#"Starting agent "reviewer-tests"…"#),
        "expected task name in executing footer, got: {line}"
    );
}

#[test]
fn subagent_view_ctrl_c_with_open_question_cancels_question_not_root_turn() {
    use tools::interaction::{QuestionItem, QuestionOption};

    let mut v = TuiView::headless_for_test(100, 24);
    let mut snap = snapshot("/root/worker", AgentStatus::Running);
    snap.session_id = "sid-worker".into();
    v.set_subagents(&[snap]);
    v.open_live_subagent("/root/worker".into());

    let pid = uuid::Uuid::now_v7();
    v.set_question_card(Some(&crate::ui::QuestionCardSnapshot {
        prompt_id: pid,
        questions: vec![QuestionItem {
            question: "Pick mode?".into(),
            header: "Mode".into(),
            options: vec![
                QuestionOption {
                    label: "Fast".into(),
                    description: "Quick".into(),
                },
                QuestionOption {
                    label: "Deep".into(),
                    description: "Thorough".into(),
                },
            ],
            multi_select: false,
        }],
    }));
    v.draw().unwrap();

    let ev = v.handle_crossterm(crate::tui::test_support::key_mod(
        KeyCode::Char('c'),
        crossterm::event::KeyModifiers::CONTROL,
    ));
    assert_eq!(
        ev,
        Some(InputEvent::QuestionAction {
            prompt_id: pid,
            action: crate::ui::QuestionAction::Cancel,
        })
    );
}

#[test]
fn bg_contract_e2e_input_and_cleanup_live_views() {
    use crate::tui::test_support::key_mod;
    let mut v = TuiView::headless_for_test(100, 24);
    v.begin_turn();
    push_parent_row(&mut v);
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: running_snapshot(AgentStatus::Running),
    });
    push_live_child_stream(&mut v);
    for child in [false, true] {
        for index in 0..2 {
            let started = SessionEvent::ToolStarted {
                call_id: format!("bash-{child}-{index}"),
                name: "bash".into(),
                summary: "sleep 60".into(),
                display: None,
            };
            v.apply_event(&if child {
                child_stream_event(started)
            } else {
                started
            });
        }
    }
    v.draw().unwrap();
    for child in [false, true] {
        if child {
            open_selected_row(&mut v, OPEN_AGENT);
            assert!(v.active_subagent_path().is_some());
            if v.focus == Focus::Scrollback {
                assert_eq!(v.handle_crossterm(key_code(KeyCode::Tab)), None);
            }
        }
        assert_eq!(v.focus, Focus::Input);
        for key in [
            key_mod(KeyCode::Char('b'), KeyModifiers::CONTROL),
            key_mod(KeyCode::Char('B'), KeyModifiers::CONTROL),
            key_code(KeyCode::Char('\u{0002}')),
        ] {
            v.input.set_text("hello");
            assert_eq!(v.handle_crossterm(key.clone()), None);
            assert_eq!(v.input.cursor(), 4, "child={child} key={key:?}");
            v.clear_input();
            assert_eq!(v.handle_crossterm(key), None);
            assert_eq!(v.input.cursor(), 0);
            assert!(v.toast.is_none());
        }
    }
}

pub(super) fn approval_view(width: u16, height: u16, start: Option<&str>) -> TuiView {
    let mut v = TuiView::headless_for_test(width, height);
    let mut a = snapshot("reviewer", AgentStatus::Running);
    a.active_turn_id = Some("turn".into());
    v.root_session_id.clone_from(&a.root_session_id);
    v.bind_permission_session(&a.root_session_id, None);
    let mut b = snapshot("b", AgentStatus::Running);
    b.task_name.clone_from(&a.task_name);
    v.set_subagents(&[a, b]);
    if let Some(path) = start {
        v.open_live_subagent(path.into());
    }
    v
}

pub(super) fn approval_ask(
    source: Option<&str>,
) -> (
    PermissionAsk,
    oneshot::Receiver<tools::ApprovalReply<PermissionDecision>>,
) {
    let (mut ask, rx) = child_ask("bash", source.unwrap_or("reviewer"));
    let p = ask.preview.as_mut().unwrap();
    if source.is_none() {
        p.source_agent_path = None;
        p.source_session_id = None;
    }
    p.execution_owner = Some(protocol::ExecutionOwner {
        session_id: p
            .source_session_id
            .clone()
            .unwrap_or_else(|| snapshot("reviewer", AgentStatus::Running).root_session_id),
        executor_id: Some("executor".into()),
        turn_id: Some("turn".into()),
    });
    p.display = Some(tools::ToolDisplayData::Execute(tools::ExecuteDisplay {
        command: "cargo test retry".into(),
        task_id: None,
        terminal_id: None,
    }));
    (ask, rx)
}

pub(super) fn paint_approval(rt: &crate::session_ui::SessionRuntime, v: &mut TuiView) {
    v.draw().unwrap();
    rt.publish_presented_permission(v);
}

pub(super) fn answer_key(
    rt: &mut crate::session_ui::SessionRuntime,
    v: &mut TuiView,
    event: Event,
) {
    let Some(InputEvent::PermissionAction { prompt_id, action }) = v.handle_crossterm(event) else {
        panic!("expected approval action: {}", v.test_backend());
    };
    rt.answer_permission_action(prompt_id, action, v);
}

#[test]
fn rail7b2_answer_in_place_and_navigate() {
    let a = Some("/root/reviewer");
    let b = Some("/root/b");
    for (start, source) in [
        (None, a),
        (a, a),
        (b, a),
        (a, None),
        (b, None),
        (None, None),
    ] {
        for action in [Some('y'), Some('n'), None] {
            let mut rt = crate::session_ui_tests::test_runtime();
            let mut v = approval_view(120, 36, start);
            let (ask, mut rx) = approval_ask(source);
            let id = ask.prompt_id;
            queue_permission_ask(&mut rt, &mut v, ask);
            paint_approval(&rt, &mut v);
            assert_eq!(v.active_subagent_path(), start);
            if let Some(ch) = action {
                answer_key(&mut rt, &mut v, key(ch));
                let expected = if ch == 'y' {
                    PermissionDecision::Allow
                } else {
                    PermissionDecision::Deny
                };
                assert_eq!(
                    rx.try_recv().unwrap(),
                    tools::ApprovalReply::Decision(expected)
                );
                assert!(rt.active_ask.is_none() && v.permission.is_none());
                continue;
            }
            for current in [start, source] {
                assert_eq!(v.active_subagent_path(), current);
                if current == source {
                    assert!(!buffer_has(&v, "F6"), "{}", v.test_backend());
                } else {
                    let hint = if source.is_some() {
                        "F6 View agent"
                    } else {
                        "F6 View root"
                    };
                    assert!(buffer_has(&v, hint), "{}", v.test_backend());
                }
                if source.is_some() || v.active_subagent_path().is_some() {
                    assert!(
                        buffer_has(&v, source.unwrap_or("Run · /root")),
                        "{}",
                        v.test_backend()
                    );
                }
                assert_eq!(v.handle_crossterm(key_code(KeyCode::F(6))), None);
                assert_eq!(v.active_subagent_path(), source);
                if current == source {
                    assert!(
                        v.permission_frame_drawn,
                        "F6 at the source invalidated the card"
                    );
                }
                assert_eq!(rt.active_ask.as_ref().unwrap().prompt_id, id);
                assert!(matches!(
                    rx.try_recv(),
                    Err(oneshot::error::TryRecvError::Empty)
                ));
                paint_approval(&rt, &mut v);
            }
        }
    }
}

#[test]
fn rail7b2_history_can_leave_for_a_verified_target() {
    for (source, expected) in [
        (None, None),
        (Some("reviewer"), Some("/root/reviewer")),
        (Some("b"), Some("/root/b")),
    ] {
        let mut rt = crate::session_ui_tests::test_runtime();
        let mut v = approval_view(120, 36, Some("/root/b"));
        let mut b = snapshot("b", AgentStatus::Shutdown);
        b.resident = false;
        v.set_subagents(&[snapshot("reviewer", AgentStatus::Running), b]);
        assert_eq!(v.active_subagent_path(), Some("/root/b"));
        assert!(!v.active_subagent_view().unwrap().is_live());
        let (ask, mut rx) = approval_ask(source);
        let id = ask.prompt_id;
        queue_permission_ask(&mut rt, &mut v, ask);
        paint_approval(&rt, &mut v);
        let already_here = expected == Some("/root/b");
        if already_here {
            assert!(!buffer_has(&v, "F6"));
        } else {
            let label = if expected.is_some() {
                "F6 View agent"
            } else {
                "F6 View root"
            };
            assert!(buffer_has(&v, label), "{source:?}: {}", v.test_backend());
        }
        assert_eq!(v.handle_crossterm(key_code(KeyCode::F(6))), None);
        assert_eq!(v.active_subagent_path(), expected);
        assert_eq!(rt.active_ask.as_ref().unwrap().prompt_id, id);
        assert_eq!(v.permission_frame_drawn, already_here);
        if !already_here {
            assert_eq!(v.handle_crossterm(key('y')), None);
        }
        assert!(matches!(
            rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
    }
}

#[test]
fn rail7b2_path_reuse() {
    let a = snapshot("reviewer", AgentStatus::Running);
    let b = snapshot("b", AgentStatus::Running);
    for case in [
        "reused",
        "unloaded",
        "missing",
        "conflict",
        "root",
        "history",
        "path only",
        "wrong root",
        "wrong path",
    ] {
        let mut rt = crate::session_ui_tests::test_runtime();
        let mut v = approval_view(120, 36, Some("/root/b"));
        let (mut ask, mut rx) = approval_ask(Some("reviewer"));
        if case == "path only" {
            let p = ask.preview.as_mut().unwrap();
            p.source_agent_id = p.source_session_id.take();
        }
        let id = ask.prompt_id;
        let mut changed = a.clone();
        changed.resident = false;
        if case == "history" {
            v.set_subagents(&[changed.clone(), b.clone()]);
        }
        queue_permission_ask(&mut rt, &mut v, ask);
        paint_approval(&rt, &mut v);
        if !matches!(case, "path only" | "history") {
            let row = find_row(&v, "F6 View agent").unwrap();
            let line = buffer_row(&v, row);
            let col = line[..line.find("F6").unwrap()].width() as u16;
            v.handle_crossterm(mouse_down(col, row));
            let mut rows = vec![b.clone()];
            match case {
                "root" => v.root_session_id = "different-root".into(),
                "missing" => {}
                "unloaded" => rows.push(changed),
                "wrong root" => rows.push(AgentSnapshot {
                    root_session_id: "other".into(),
                    ..a.clone()
                }),
                "wrong path" => rows.push(AgentSnapshot {
                    canonical_path: "/root/other".into(),
                    ..a.clone()
                }),
                _ => {
                    if case == "conflict" {
                        rows.push(a.clone());
                    }
                    rows.push(AgentSnapshot {
                        session_id: "other".into(),
                        ..a.clone()
                    });
                }
            }
            if case != "root" {
                v.set_subagents(&rows);
            }
            assert_eq!(v.handle_crossterm(mouse_up(col, row)), None);
        }
        assert_eq!(v.handle_crossterm(key_code(KeyCode::F(6))), None);
        assert_eq!(v.active_subagent_path(), Some("/root/b"), "{case}");
        paint_approval(&rt, &mut v);
        assert!(!buffer_has(&v, "F6 "), "{case}");
        assert_eq!(rt.active_ask.as_ref().unwrap().prompt_id, id);
        assert!(matches!(
            rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
    }
}

#[test]
fn rail7b2_grandchild_parent_end() {
    let mut rt = crate::session_ui_tests::test_runtime();
    let mut v = approval_view(120, 36, Some("/root/reviewer"));
    let mut child = snapshot("/root/reviewer/check", AgentStatus::Running);
    child.parent_session_id = deterministic_uuid("/root/reviewer");
    let path = child.canonical_path.clone();
    v.set_subagents(&[snapshot("reviewer", AgentStatus::Running), child]);
    let (ask, mut rx) = approval_ask(Some(&path));
    queue_permission_ask(&mut rt, &mut v, ask);
    v.apply_event(&SessionEvent::TurnEnded {
        report: None,
        prompt_id: "parent".into(),
        outcome: TurnOutcome::Completed {
            final_text: "done".into(),
        },
    });
    for at_source in [false, true] {
        paint_approval(&rt, &mut v);
        assert_eq!(buffer_has(&v, "F6 View agent"), !at_source);
        assert_eq!(v.handle_crossterm(key_code(KeyCode::F(6))), None);
        assert_eq!(v.active_subagent_path(), Some(path.as_str()));
        assert!(matches!(
            rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
    }
}

#[test]
fn rail7b2_drafts_and_anchors() {
    let mut rt = crate::session_ui_tests::test_runtime();
    let mut v = approval_view(100, 24, None);
    let lines = "reading line\n".repeat(100);
    v.echo_user(&lines);
    v.input.set_text("root draft");
    v.draw().unwrap();
    v.scroll_by(-30);
    v.draw().unwrap();
    let root = v.anchor.expect("root reading position");
    for path in ["/root/reviewer", "/root/b"] {
        let row = snapshot(path, AgentStatus::Running);
        v.note_subagent_transcript(
            &AgentEventCorrelation {
                root_session_id: row.root_session_id,
                parent_session_id: Some(row.parent_session_id),
                session_id: row.session_id,
                agent_path: path.into(),
                turn_id: None,
                tool_call_id: None,
            },
            &SessionEvent::TextDelta {
                text: lines.clone(),
            },
        );
        v.open_live_subagent(path.into());
        v.input.set_text(path);
        v.draw().unwrap();
    }
    assert!(
        v.child_reading.is_empty(),
        "ordinary sibling navigation does not create bookmarks"
    );
    v.scroll_subagent_view(-30);
    v.draw().unwrap();
    let b_offset = v.child_anchor_source_offset().expect("B reading position");
    let (ask, _rx) = approval_ask(Some("reviewer"));
    queue_permission_ask(&mut rt, &mut v, ask);
    paint_approval(&rt, &mut v);
    v.handle_crossterm(key_code(KeyCode::Tab));
    paint_approval(&rt, &mut v);
    v.handle_crossterm(key_code(KeyCode::F(6)));
    paint_approval(&rt, &mut v);
    assert_eq!(v.input.buffer(), "/root/reviewer");
    v.scroll_subagent_view(-20);
    paint_approval(&rt, &mut v);
    let a_offset = v.child_anchor_source_offset().expect("A reading position");
    // A new root request can take us to root after the child request is answered.
    let (root_ask, _root_rx) = approval_ask(None);
    queue_permission_ask(&mut rt, &mut v, root_ask);
    answer_key(&mut rt, &mut v, key('n'));
    paint_approval(&rt, &mut v);
    if buffer_has(&v, "Tab review approval") {
        v.handle_crossterm(key_code(KeyCode::Tab));
        paint_approval(&rt, &mut v);
    }
    assert!(buffer_has(&v, "F6 View root"));
    v.handle_crossterm(key_code(KeyCode::F(6)));
    paint_approval(&rt, &mut v);
    assert_eq!(v.input.buffer(), "root draft");
    answer_key(&mut rt, &mut v, key('n'));
    v.draw().unwrap();
    // The root request updates the transcript generation, not the reading position.
    let restored = v.anchor.expect("restored root reading position");
    assert_eq!(restored.target, root.target);
    assert_eq!(restored.point, root.point);
    assert_eq!(
        restored.visual.map(|(_, row)| row),
        root.visual.map(|(_, row)| row)
    );
    for (path, offset) in ["/root/reviewer", "/root/b"]
        .into_iter()
        .zip([a_offset, b_offset])
    {
        v.open_live_subagent(path.into());
        v.draw().unwrap();
        assert_eq!(v.input.buffer(), path);
        assert!(v.child_top_covers(offset), "{}", v.test_backend());
    }
    let (next, _next_rx) = approval_ask(Some("reviewer"));
    queue_permission_ask(&mut rt, &mut v, next);
    paint_approval(&rt, &mut v);
    v.handle_crossterm(key_code(KeyCode::Tab));
    paint_approval(&rt, &mut v);
    v.handle_crossterm(key_code(KeyCode::F(6)));
    assert!(v.child_reading.contains_key(&deterministic_uuid("/root/b")));
    let mut b = snapshot("b", AgentStatus::Running);
    b.resident = false;
    v.apply_event(&SessionEvent::SubagentUpdated { snapshot: b });
    assert!(v.child_reading.is_empty());
}

#[test]
fn rail7b2_live_destination_does_not_replay_a_path_only_mirror() {
    let mut rt = crate::session_ui_tests::test_runtime();
    let mut v = approval_view(100, 30, None);
    v.note_subagent_transcript(
        &AgentEventCorrelation {
            root_session_id: v.root_session_id.clone(),
            parent_session_id: Some(v.root_session_id.clone()),
            session_id: String::new(),
            agent_path: "/root/reviewer".into(),
            turn_id: None,
            tool_call_id: None,
        },
        &SessionEvent::TextDelta {
            text: "PATH-ONLY-OLD-TRANSCRIPT".into(),
        },
    );
    assert!(v.subagent_mirrors.contains_key("/root/reviewer"));
    let (ask, mut rx) = approval_ask(Some("reviewer"));
    queue_permission_ask(&mut rt, &mut v, ask);
    paint_approval(&rt, &mut v);
    v.handle_crossterm(key_code(KeyCode::F(6)));
    paint_approval(&rt, &mut v);
    assert_eq!(v.active_subagent_path(), Some("/root/reviewer"));
    assert!(!buffer_has(&v, "PATH-ONLY-OLD-TRANSCRIPT"));
    assert!(matches!(
        rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
}

#[test]
fn rail7b2_queue_edit_isolated_until_root_return() {
    for case in [
        "save",
        "abort",
        "ctrl-c",
        "closed",
        "changed",
        "removed",
        "replaced",
        "leased",
        "reordered",
    ] {
        let mut rt = crate::session_ui_tests::test_runtime();
        let mut v = approval_view(120, 36, None);
        v.set_input("root stash");
        assert!(v.input.insert_image(protocol::ImageRef::path("root.png")));
        let stash = v.input_draft();
        open_row_for_edit(&mut v, queued_view("q", "queued"));
        v.draw().unwrap();
        assert_eq!(
            v.handle_crossterm(key('e')),
            Some(InputEvent::QueueBeginEdit("q".into()))
        );
        type_chars(&mut v, " unsaved");
        assert!(v.input.insert_image(protocol::ImageRef::path("edit.png")));
        let draft = v.input_draft();
        let (ask, rx) = approval_ask(Some("reviewer"));
        queue_permission_ask(&mut rt, &mut v, ask);
        paint_approval(&rt, &mut v);
        assert!(buffer_has(&v, "Tab review approval"));
        assert_eq!(v.handle_crossterm(key_code(KeyCode::Tab)), None);
        paint_approval(&rt, &mut v);
        assert_eq!(v.handle_crossterm(key_code(KeyCode::F(6))), None);
        paint_approval(&rt, &mut v);
        assert_eq!(v.active_subagent_path(), Some("/root/reviewer"));
        assert!(v.input.is_empty());
        if matches!(case, "abort" | "ctrl-c") {
            answer_key(&mut rt, &mut v, key('n'));
            v.draw().unwrap();
            assert_eq!(v.handle_crossterm(key_code(KeyCode::Esc)), None);
            v.draw().unwrap();
            assert_eq!(v.active_subagent_path(), None);
            assert_eq!(v.input_draft(), draft);
            if case == "ctrl-c" {
                let cancel = v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL));
                assert_eq!(
                    cancel,
                    Some(InputEvent::CtrlC {
                        queue_edit_aborted: true,
                        editing_prompt_id: Some("q".into()),
                        edit_stash: Some(stash),
                    })
                );
                continue;
            }
            assert_eq!(
                v.handle_crossterm(key_code(KeyCode::Esc)),
                Some(InputEvent::QueueAbortEdit { drain: true })
            );
            assert_eq!(v.input_draft(), stash);
            continue;
        }
        if case == "closed" {
            drop(rx);
            settle_idle_permissions(&mut rt, &mut v);
        } else {
            answer_key(&mut rt, &mut v, key('y'));
        }
        v.draw().unwrap();
        type_chars(&mut v, "child message");
        let mut row = queued_view("q", "queued");
        let queued = match case {
            "changed" => vec![queued_view("q", "external change")],
            "removed" => Vec::new(),
            "replaced" => vec![queued_view("new", "replacement")],
            "leased" => {
                row.leased = true;
                vec![row]
            }
            "reordered" => vec![queued_view("new", "another"), row],
            _ => vec![row],
        };
        v.set_queue(&PromptQueueView {
            queued,
            running_prompt_id: Some("running".into()),
            unconfirmed: vec![],
        });
        assert_eq!(v.input.buffer(), "child message");
        let event = v.handle_crossterm(key_enter());
        assert!(
            matches!(&event, Some(InputEvent::SubagentSubmit { session_id, submission, .. })
                if *session_id == deterministic_uuid("/root/reviewer") && submission.text == "child message"),
            "{case}: {event:?}"
        );
        assert!(v.editing_queue.is_none());
        assert_eq!(v.handle_crossterm(key_code(KeyCode::Esc)), None);
        assert_eq!(v.active_subagent_path(), None);
        if matches!(case, "save" | "closed" | "reordered") {
            assert_eq!(v.input_draft(), draft);
            assert!(matches!(
                v.handle_crossterm(key_enter()),
                Some(InputEvent::QueueEdit { prompt_id, text, image_spans, .. })
                    if prompt_id == "q" && text == draft.text && image_spans == draft.image_spans
            ));
        }
        assert!(v.editing_queue.is_none(), "{case}");
        assert_eq!(v.input_draft(), stash, "{case}");
    }
}
