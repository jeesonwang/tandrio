use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt::Write as _;

use super::{
    AgentMessageItem, AgentMessageKind, AgentTurnStatus, BackgroundTaskNoticeEntry,
    BackgroundTaskNoticeItem, BackgroundTaskNoticeStatus, ConversationItem, ProviderStateError,
    SubagentNoticeItem, TurnAbortedItem,
};

pub fn subagent_notice_fragment(notice: &SubagentNoticeItem) -> String {
    let json = serde_json::to_string(notice).unwrap_or_else(|_| "{}".to_string());
    format!("<subagent_notification>{json}</subagent_notification>")
}

pub fn agent_message_fragment(msg: &AgentMessageItem) -> String {
    let kind = match msg.kind {
        AgentMessageKind::Message => "message",
        AgentMessageKind::Followup => "followup",
        AgentMessageKind::TurnResult => "turn_result",
    };
    let mut attrs = String::new();
    let _ = write!(
        attrs,
        "notice_seq=\"{}\" message_id=\"{}\" kind=\"{}\" from=\"{}\" to=\"{}\" sender_session_id=\"{}\" recipient_session_id=\"{}\"",
        msg.notice_seq,
        escape_xml_attr(&msg.message_id),
        kind,
        escape_xml_attr(&msg.sender_path),
        escape_xml_attr(&msg.recipient_path),
        escape_xml_attr(&msg.sender_session_id),
        escape_xml_attr(&msg.recipient_session_id),
    );
    if let Some(turn_id) = &msg.turn_id {
        let _ = write!(attrs, " turn_id=\"{}\"", escape_xml_attr(turn_id));
    }
    if let Some(status) = msg.status {
        let status_str = match status {
            AgentTurnStatus::Completed => "completed",
            AgentTurnStatus::Errored => "errored",
            AgentTurnStatus::Interrupted => "interrupted",
        };
        let _ = write!(attrs, " status=\"{status_str}\"");
    }
    if msg.truncated {
        attrs.push_str(" truncated=\"true\"");
    }
    let encoded_body = encode_json_string_safe(&msg.body);
    format!("<agent_message {attrs}>\n{encoded_body}\n</agent_message>")
}

pub fn turn_aborted_fragment(aborted: &TurnAbortedItem) -> String {
    format!(
        "<turn_aborted reason=\"{}\" />",
        escape_xml_attr(&aborted.reason)
    )
}

fn escape_xml_attr(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\n' => out.push_str("&#10;"),
            '\r' => out.push_str("&#13;"),
            '\t' => out.push_str("&#9;"),
            c if c.is_control() => {
                let _ = write!(out, "&#x{:X};", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

fn encode_json_string_safe(value: &str) -> String {
    let json = serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string());
    let mut out = String::with_capacity(json.len());
    for ch in json.chars() {
        match ch {
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            c => out.push(c),
        }
    }
    out
}

pub fn background_task_notice_fragment(notice: &BackgroundTaskNoticeItem) -> String {
    let mut fragment = String::new();
    fragment.push_str("<background_task_notification>\n");
    if !notice.summary.trim().is_empty() {
        fragment.push_str(notice.summary.trim());
        fragment.push('\n');
    }
    for entry in &notice.entries {
        fragment.push_str(&format_task_entry_row(entry));
        fragment.push('\n');
    }
    if notice.remaining_pending > 0 {
        fragment.push_str(&format!(
            "Notice: {} additional background tasks pending delivery (remaining_pending: {}).\n",
            notice.remaining_pending, notice.remaining_pending
        ));
    }
    fragment.push_str("</background_task_notification>");
    fragment
}

fn format_task_entry_row(entry: &BackgroundTaskNoticeEntry) -> String {
    let mut parts = Vec::new();
    parts.push(format!("Task {}", entry.task_id));
    if !entry.label.is_empty() {
        parts.push(format!("({})", entry.label));
    }
    parts.push(format!("status: {}", format_task_status(&entry.status)));
    if let Some(code) = entry.exit_code {
        parts.push(format!("exit code: {code}"));
    }
    if let Some(sig) = entry.signal {
        parts.push(format!("signal: {sig}"));
    }
    if let Some(duration) = entry.duration_ms {
        parts.push(format!("duration: {duration}ms"));
    }
    if let Some(note) = &entry.output_note {
        parts.push(format!("output: {note}"));
    } else {
        parts.push("output: use `get_task_output` to retrieve full logs".to_string());
    }
    if entry.cleanup_unconfirmed {
        parts.push("warning: cleanup unconfirmed; child processes may remain".to_string());
    }
    parts.join(" | ")
}

fn format_task_status(status: &BackgroundTaskNoticeStatus) -> &'static str {
    match status {
        BackgroundTaskNoticeStatus::Completed => "completed",
        BackgroundTaskNoticeStatus::Failed => "failed",
        BackgroundTaskNoticeStatus::TimedOut => "timed out",
        BackgroundTaskNoticeStatus::StoppedByUser => {
            "stopped by user; do not restart; do not automatically restart"
        }
        BackgroundTaskNoticeStatus::StoppedByModel => "stopped by model",
        BackgroundTaskNoticeStatus::SessionClosed => "session closed",
        BackgroundTaskNoticeStatus::InterruptedOnRestart => "interrupted on restart",
        BackgroundTaskNoticeStatus::Unknown => "unknown",
    }
}

fn is_prefix_token(item: &ConversationItem) -> bool {
    matches!(
        item,
        ConversationItem::Reasoning(_)
            | ConversationItem::BackendToolCall(_)
            | ConversationItem::SubagentNotice(_)
            | ConversationItem::BackgroundTaskNotice(_)
    )
}

fn is_tool_assistant(item: &ConversationItem) -> bool {
    matches!(item, ConversationItem::Assistant(assistant) if !assistant.tool_calls.is_empty())
}

fn tool_call_ids(item: &ConversationItem) -> Vec<String> {
    match item {
        ConversationItem::Assistant(assistant) => assistant
            .tool_calls
            .iter()
            .map(|call| call.id.clone())
            .collect(),
        _ => Vec::new(),
    }
}

/// Delay in-group notices until after that parallel tool group's results.
/// JSONL order of non-notices, and the relative order of notices, stay unchanged.
pub fn normalize_subagent_notices(
    items: &[ConversationItem],
) -> Result<Cow<'_, [ConversationItem]>, ProviderStateError> {
    if !items.iter().any(|item| {
        matches!(
            item,
            ConversationItem::SubagentNotice(_)
                | ConversationItem::BackgroundTaskNotice(_)
                | ConversationItem::AgentMessage(_)
        )
    }) {
        return Ok(Cow::Borrowed(items));
    }

    let mut output = Vec::with_capacity(items.len());
    let mut index = 0;
    let mut changed = false;
    while index < items.len() {
        let assistant_at = group_assistant_at(items, index);
        let Some(assistant_at) = assistant_at else {
            output.push(items[index].clone());
            index += 1;
            continue;
        };
        let end = tool_group_end(items, assistant_at)?;
        let reordered = delay_notices(&items[index..end]);
        if reordered.as_slice() != &items[index..end] {
            changed = true;
        }
        output.extend(reordered);
        index = end;
    }
    if changed {
        Ok(Cow::Owned(output))
    } else {
        Ok(Cow::Borrowed(items))
    }
}

fn group_assistant_at(items: &[ConversationItem], index: usize) -> Option<usize> {
    if is_tool_assistant(&items[index]) {
        return Some(index);
    }
    if !is_prefix_token(&items[index]) {
        return None;
    }
    let mut cursor = index;
    while cursor < items.len() && is_prefix_token(&items[cursor]) {
        cursor += 1;
    }
    if cursor < items.len() && is_tool_assistant(&items[cursor]) {
        Some(cursor)
    } else {
        None
    }
}

fn tool_group_end(
    items: &[ConversationItem],
    assistant_at: usize,
) -> Result<usize, ProviderStateError> {
    let mut pending: HashSet<String> = tool_call_ids(&items[assistant_at]).into_iter().collect();
    let mut cursor = assistant_at + 1;
    while cursor < items.len() {
        if pending.is_empty() {
            break;
        }
        match &items[cursor] {
            ConversationItem::User(_) => break,
            ConversationItem::ToolResult(result) => {
                pending.remove(&result.tool_call_id);
                cursor += 1;
                if pending.is_empty() {
                    break;
                }
            }
            ConversationItem::SubagentNotice(_)
            | ConversationItem::BackgroundTaskNotice(_)
            | ConversationItem::AgentMessage(_)
            | ConversationItem::Reasoning(_)
            | ConversationItem::BackendToolCall(_)
            | ConversationItem::SessionMeta(_)
            | ConversationItem::Route(_)
            | ConversationItem::SystemReminder(_) => cursor += 1,
            ConversationItem::System(_)
            | ConversationItem::Assistant(_)
            | ConversationItem::TurnAborted(_) => break,
        }
    }
    if pending.is_empty() {
        Ok(cursor)
    } else {
        let mut missing_call_ids: Vec<String> = pending.into_iter().collect();
        missing_call_ids.sort();
        Err(ProviderStateError::UnfinishedToolGroup { missing_call_ids })
    }
}

fn delay_notices(group: &[ConversationItem]) -> Vec<ConversationItem> {
    let mut kept = Vec::with_capacity(group.len());
    let mut notices = Vec::new();
    for item in group {
        if matches!(
            item,
            ConversationItem::SubagentNotice(_)
                | ConversationItem::BackgroundTaskNotice(_)
                | ConversationItem::AgentMessage(_)
        ) {
            notices.push(item.clone());
        } else {
            kept.push(item.clone());
        }
    }
    kept.extend(notices);
    kept
}
