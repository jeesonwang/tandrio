use std::borrow::Cow;
use std::collections::HashSet;

use super::{ConversationItem, ProviderStateError, SubagentNoticeItem};

pub fn subagent_notice_fragment(notice: &SubagentNoticeItem) -> String {
    let json = serde_json::to_string(notice).unwrap_or_else(|_| "{}".to_string());
    format!("<subagent_notification>{json}</subagent_notification>")
}

fn is_prefix_token(item: &ConversationItem) -> bool {
    matches!(
        item,
        ConversationItem::Reasoning(_)
            | ConversationItem::BackendToolCall(_)
            | ConversationItem::SubagentNotice(_)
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
    if !items
        .iter()
        .any(|item| matches!(item, ConversationItem::SubagentNotice(_)))
    {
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
            | ConversationItem::Reasoning(_)
            | ConversationItem::BackendToolCall(_)
            | ConversationItem::SessionMeta(_)
            | ConversationItem::Route(_)
            | ConversationItem::SystemReminder(_) => cursor += 1,
            ConversationItem::System(_) | ConversationItem::Assistant(_) => break,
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
        if matches!(item, ConversationItem::SubagentNotice(_)) {
            notices.push(item.clone());
        } else {
            kept.push(item.clone());
        }
    }
    kept.extend(notices);
    kept
}
