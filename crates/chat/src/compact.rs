use std::collections::BTreeSet;

use protocol::{AgentMessageKind, ConversationItem, ProviderRawItem};

use crate::usage::estimate_items_tokens;

pub use protocol::CONTINUATION_PREFIX;

/// Local token estimate (bytes/4) kept after the last real user turn.
pub const WORKING_TAIL_TOKEN_BUDGET: u64 = 16_000;

#[derive(Debug, Clone)]
pub struct CompactAssembleOptions {
    pub tail_token_budget: u64,
    pub extra_reminders: Vec<String>,
}

impl Default for CompactAssembleOptions {
    fn default() -> Self {
        Self {
            tail_token_budget: WORKING_TAIL_TOKEN_BUDGET,
            extra_reminders: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactAssembleError {
    MissingSystem,
}

pub fn is_fork_boundary_reminder(item: &ConversationItem) -> bool {
    matches!(
        item,
        ConversationItem::SystemReminder(r) if !r.compaction_summary && (
            (r.content.strip_prefix("<fork_context agent_path=\"").is_some()
             && r.content.ends_with("\n</fork_context>")
             && r.content.contains(">\nInherited parent conversation history ends at this spawn point; everything after this block belongs to this child session.")
             && extract_fork_context_attr(&r.content,"session_id").is_some()
             && extract_fork_context_attr(&r.content,"role").is_some())
            || (r.content.strip_prefix("<fork_context source=\"").is_some() && r.content.ends_with("</fork_context>"))
        )
    )
}

/// Bound after the host verifies the original transcript and retained row.
pub(crate) struct ForkBoundary {
    pub original: String,
    pub projected: String,
}

impl ForkBoundary {
    pub(crate) fn session_id(&self) -> Option<String> {
        extract_fork_context_attr(&self.original, "session_id")
    }

    pub fn locate(&self, items: &[ConversationItem]) -> Option<usize> {
        let mut matches = items
            .iter()
            .enumerate()
            .filter_map(|(row, item)| match item {
                ConversationItem::SystemReminder(r)
                    if !r.compaction_summary && r.content == self.original =>
                {
                    Some(row)
                }
                _ => None,
            });
        let row = matches.next()?;
        (matches.next().is_none() && items.iter().rposition(is_fork_boundary_reminder) == Some(row))
            .then_some(row)
    }
}

fn is_fork_boundary_turn_aborted(item: &ConversationItem) -> bool {
    matches!(
        item,
        ConversationItem::TurnAborted(t) if t.reason == "fork_boundary"
    )
}

fn extract_fork_context_attr(content: &str, attr_name: &str) -> Option<String> {
    let tag_end = content.find('>')?;
    let mut rest = content[..tag_end].strip_prefix("<fork_context")?;
    while !rest.is_empty() {
        let trimmed = rest.trim_start();
        if trimmed.len() == rest.len() {
            break;
        }
        rest = trimmed;
        let eq_quote = rest.find("=\"")?;
        let name = &rest[..eq_quote];
        let after_quote = &rest[eq_quote + 2..];
        let val_end = after_quote.find('"')?;
        let raw_val = &after_quote[..val_end];
        if name == attr_name {
            let unescaped = raw_val
                .replace("&quot;", "\"")
                .replace("&gt;", ">")
                .replace("&lt;", "<")
                .replace("&amp;", "&");
            return (!unescaped.is_empty()).then_some(unescaped);
        }
        rest = &after_quote[val_end + 1..];
    }
    None
}

pub fn last_user_index(items: &[ConversationItem]) -> Option<usize> {
    items.iter().rposition(|item| {
        matches!(item, ConversationItem::User(user) if !user.interjection)
            && !item.is_environment_context()
    })
}

pub fn last_turn_anchor_index(items: &[ConversationItem]) -> Option<usize> {
    let own_fork_boundary = items.iter().rev().find_map(|item| match item {
        ConversationItem::SystemReminder(r) if is_fork_boundary_reminder(item) => {
            Some(r.content.as_str())
        }
        _ => None,
    });
    let has_fork_boundary = own_fork_boundary.is_some();
    let fork_session_id =
        own_fork_boundary.and_then(|content| extract_fork_context_attr(content, "session_id"));

    let search_start = items
        .iter()
        .rposition(is_fork_boundary_reminder)
        .map_or(0, |idx| idx + 1)
        .max(
            items
                .iter()
                .rposition(is_fork_boundary_turn_aborted)
                .map_or(0, |idx| idx + 1),
        );

    items[search_start..]
        .iter()
        .rposition(|item| match item {
            ConversationItem::User(user)
                if !user.interjection && !item.is_environment_context() =>
            {
                !has_fork_boundary || user.prompt_index.is_some()
            }
            ConversationItem::AgentMessage(msg) if msg.kind == AgentMessageKind::Followup => {
                match fork_session_id.as_deref() {
                    Some(sid) => msg.recipient_session_id == sid,
                    None => true,
                }
            }
            _ => false,
        })
        .map(|rel| search_start + rel)
}

pub fn is_compactable(items: &[ConversationItem]) -> bool {
    let anchor = last_turn_anchor_index(items);
    items.iter().enumerate().any(|(i, item)| match item {
        ConversationItem::User(_) if item.is_environment_context() => false,
        ConversationItem::User(_) => anchor != Some(i),
        ConversationItem::Assistant(_) => {
            !protocol::RequestBuilder::is_compaction_display_copy(items, i)
        }
        ConversationItem::ToolResult(_)
        | ConversationItem::Reasoning(_)
        | ConversationItem::BackendToolCall(_) => true,
        ConversationItem::BackgroundTaskNotice(_) | ConversationItem::AgentMessage(_) => {
            anchor.is_some_and(|index| i < index)
        }
        ConversationItem::TurnAborted(_) => true,
        ConversationItem::System(_)
        | ConversationItem::SystemReminder(_)
        | ConversationItem::SessionMeta(_)
        | ConversationItem::Route(_) => false,
    })
}

pub fn assemble_compacted_history(
    items: &[ConversationItem],
    summary_text: &str,
) -> Result<Vec<ConversationItem>, CompactAssembleError> {
    assemble_compacted_history_with(items, summary_text, CompactAssembleOptions::default())
}

pub fn assemble_compacted_history_with(
    items: &[ConversationItem],
    summary_text: &str,
    options: CompactAssembleOptions,
) -> Result<Vec<ConversationItem>, CompactAssembleError> {
    match items.first() {
        Some(ConversationItem::System(_)) => {}
        _ => return Err(CompactAssembleError::MissingSystem),
    }
    let mut out = Vec::with_capacity(4);
    out.push(items[0].clone());
    if let Some(boundary) = items
        .iter()
        .rev()
        .find(|item| is_fork_boundary_reminder(item))
        .cloned()
    {
        out.push(boundary);
    }
    if let Some(index) = last_turn_anchor_index(items) {
        out.push(items[index].clone());
        out.extend(select_working_tail_from(
            items,
            index + 1,
            options.tail_token_budget,
        ));
    }
    out.push(ConversationItem::SystemReminder(
        protocol::SystemReminderItem {
            content: format!("{CONTINUATION_PREFIX}{summary_text}"),
            compaction_summary: true,
            fork_file_invalidations: Vec::new(),
        },
    ));
    for reminder in options.extra_reminders {
        if !reminder.is_empty() {
            out.push(ConversationItem::system_reminder(reminder));
        }
    }
    Ok(out)
}

fn is_keepable_tail_item(item: &ConversationItem) -> bool {
    match item {
        ConversationItem::Assistant(_)
        | ConversationItem::ToolResult(_)
        | ConversationItem::Reasoning(_)
        | ConversationItem::BackendToolCall(_)
        | ConversationItem::BackgroundTaskNotice(_)
        | ConversationItem::AgentMessage(_)
        | ConversationItem::TurnAborted(_) => true,
        ConversationItem::User(user) if user.interjection && !item.is_environment_context() => true,
        ConversationItem::SystemReminder(r) if protocol::is_steer_system_reminder(&r.content) => {
            true
        }
        _ => false,
    }
}

fn item_tokens(item: &ConversationItem) -> u64 {
    estimate_items_tokens(std::slice::from_ref(item))
}

/// Shrink history to `max_tokens` by dropping oldest whole items. Keeps a leading
/// System, does not start on an orphaned ToolResult, and truncates the last turn
/// in place when nothing else fits.
pub fn fit_conversation_to_budget(
    conversation: Vec<ConversationItem>,
    max_tokens: u64,
) -> Vec<ConversationItem> {
    fit_items(conversation, max_tokens, false)
}

fn fit_items(
    conversation: Vec<ConversationItem>,
    max_tokens: u64,
    working_tail: bool,
) -> Vec<ConversationItem> {
    if !working_tail && estimate_items_tokens(&conversation) <= max_tokens {
        return drop_orphan_tool_results(conversation);
    }
    let mut head: Vec<ConversationItem> = Vec::new();
    let mut body = conversation;
    if matches!(body.first(), Some(ConversationItem::System(_))) {
        head.push(body.remove(0));
    }
    let budget = max_tokens.saturating_sub(head.iter().map(item_tokens).sum::<u64>());
    let mut remaining = budget;
    let mut start = body.len();
    for i in (0..body.len()).rev() {
        let cost = if working_tail {
            working_bytes(&body[i]).div_ceil(4) as u64
        } else {
            item_tokens(&body[i])
        };
        if cost > remaining {
            break;
        }
        remaining -= cost;
        start = i;
    }
    while start < body.len() && matches!(body[start], ConversationItem::ToolResult(_)) {
        start += 1;
    }
    if working_tail {
        let safe = complete_working_start(&body, start);
        if safe > start && safe == body.len() {
            return head;
        }
        start = safe;
    }
    if start < body.len() {
        head.extend(body.into_iter().skip(start));
    } else if working_tail {
        head.extend(recover_working_tail(body, budget));
    } else {
        head.extend(recover_truncated_tail_unit(body, budget));
    }
    drop_orphan_tool_results(head)
}

// A stored preview keeps one complete invocation and its metadata. Never
// attach a control record or a full-file read proof to shortened text.
fn previewable_tool(item: &protocol::ToolResultItem) -> bool {
    item.control.is_none()
        && item
            .display
            .as_ref()
            .is_none_or(|d| d.get("file_read_evidence").is_none())
}

fn recover_working_tail(mut body: Vec<ConversationItem>, budget: u64) -> Vec<ConversationItem> {
    match body.last() {
        Some(ConversationItem::ToolResult(_)) => {}
        Some(ConversationItem::Assistant(a)) if !a.tool_calls.is_empty() => return Vec::new(),
        // Only Chat Completions can keep a shortened stand-alone text
        // thought. Never truncate a signed block or a backend invocation.
        Some(ConversationItem::Reasoning(r))
            if r.scope.backend != protocol::ApiBackend::ChatCompletions =>
        {
            return Vec::new()
        }
        Some(ConversationItem::BackendToolCall(_)) => return Vec::new(),
        _ => return recover_truncated_tail_unit(body, budget),
    }
    let [.., ConversationItem::Assistant(a), ConversationItem::ToolResult(r)] = body.as_slice()
    else {
        return Vec::new();
    };
    let start = body.len() - 2;
    if !previewable_tool(r)
        || a.tool_calls.len() != 1
        || a.tool_calls[0].id != r.tool_call_id
        || complete_working_start(&body, start) != start
        || r.content
            .rsplit_once("\n[... truncated ")
            .is_some_and(|(_, end)| {
                end.strip_suffix(" bytes ...]")
                    .is_some_and(|n| n.parse::<usize>().is_ok())
            })
    {
        return Vec::new();
    }
    // Only the text can shrink. Leave the cost of any images untouched.
    let fixed = item_tokens(&body[start + 1]).saturating_sub(r.content.len().div_ceil(4) as u64);
    let remaining = budget
        .saturating_sub(item_tokens(&body[start]))
        .saturating_sub(fixed);
    if remaining <= (MARKER_RESERVE / 4) as u64 {
        return Vec::new();
    }
    let remaining = if crate::usage::dense_tool_bytes(&r.content) > 0 {
        remaining / 4
    } else {
        remaining
    };
    if remaining <= (MARKER_RESERVE / 4) as u64 {
        return Vec::new();
    }
    let result = body.pop().unwrap();
    vec![
        body.pop().unwrap(),
        truncate_item_to_tokens(result, remaining),
    ]
}

/// A preview occupies the last position before the host summary. Compare
/// both the complete invocation and the exact byte cut produced by this
/// writer. A later result with the same ID is still a separate occurrence.
pub(crate) fn same_retained_item(
    source: &[ConversationItem],
    i: usize,
    live: &[ConversationItem],
    j: usize,
) -> bool {
    if source[i] == live[j] {
        return true;
    }
    let (ConversationItem::ToolResult(old), ConversationItem::ToolResult(short)) =
        (&source[i], &live[j])
    else {
        return false;
    };
    if !matches!(live.get(j + 1), Some(ConversationItem::SystemReminder(r)) if r.compaction_summary)
        || i == 0
        || j == 0
        || source[i - 1] != live[j - 1]
        || !matches!(&live[j-1], ConversationItem::Assistant(a)
            if a.tool_calls.len() == 1 && a.tool_calls[0].id == short.tool_call_id)
        || !previewable_tool(old)
        || !previewable_tool(short)
        || old.tool_call_id != short.tool_call_id
        || old.ok != short.ok
        || old.images != short.images
        || old.display != short.display
        || old.outcome != short.outcome
    {
        return false;
    }
    let Some((prefix, marker)) = short.content.rsplit_once("\n[... truncated ") else {
        return false;
    };
    let bytes = prefix.len().next_multiple_of(4);
    !prefix.is_empty()
        && prefix.len().saturating_add(MARKER_RESERVE) < old.content.len()
        && old.content.starts_with(prefix)
        && floor_char_boundary_idx(&old.content, bytes) == prefix.len()
        && marker == format!("{} bytes ...]", old.content.len() - prefix.len())
}

fn recover_truncated_tail_unit(
    mut body: Vec<ConversationItem>,
    budget: u64,
) -> Vec<ConversationItem> {
    let mut results = Vec::new();
    while matches!(body.last(), Some(ConversationItem::ToolResult(_))) {
        results.push(body.pop().expect("last() was Some"));
    }
    results.reverse();
    if results.is_empty() {
        return match body.pop() {
            Some(item) => vec![truncate_item_to_tokens(item, budget)],
            None => Vec::new(),
        };
    }
    let owner = match body.last() {
        Some(ConversationItem::Assistant(a)) if !a.tool_calls.is_empty() => body.pop(),
        _ => None,
    };
    let pieces = u64::from(owner.is_some()) + results.len() as u64;
    let share = (budget / pieces.max(1)).max(1);
    let mut unit = Vec::new();
    if let Some(owner) = owner {
        unit.push(truncate_item_to_tokens(owner, share));
    }
    unit.extend(
        results
            .into_iter()
            .map(|item| truncate_item_to_tokens(item, share)),
    );
    unit
}

fn truncate_item_to_tokens(item: ConversationItem, max_tokens: u64) -> ConversationItem {
    let max_bytes = (max_tokens as usize).saturating_mul(4);
    match item {
        ConversationItem::ToolResult(mut item) => {
            if let Some(content) = truncate_text_to_bytes(&item.content, max_bytes) {
                item.content = content;
            }
            ConversationItem::ToolResult(item)
        }
        ConversationItem::Assistant(mut item) => {
            truncate_assistant_to_bytes(&mut item, max_bytes);
            ConversationItem::Assistant(item)
        }
        ConversationItem::User(mut item) => {
            if let Some(content) = truncate_text_to_bytes(&item.content, max_bytes) {
                item.content = content;
            }
            ConversationItem::User(item)
        }
        ConversationItem::SystemReminder(mut item) => {
            if let Some(content) = truncate_text_to_bytes(&item.content, max_bytes) {
                item.content = content;
            }
            ConversationItem::SystemReminder(item)
        }
        ConversationItem::Reasoning(mut item) => {
            item.raw = None;
            item.encrypted = None;
            if let Some(text) = item.text.as_mut() {
                if let Some(truncated) = truncate_text_to_bytes(text, max_bytes) {
                    *text = truncated;
                }
            }
            ConversationItem::Reasoning(item)
        }
        ConversationItem::BackendToolCall(mut item) => {
            if item.raw.byte_len() > max_bytes {
                if let Ok(raw) = ProviderRawItem::new(r#"{"type":"truncated"}"#.into()) {
                    item.raw = raw;
                }
            }
            if let Some(summary) = item.summary.as_mut() {
                if let Some(truncated) = truncate_text_to_bytes(summary, max_bytes) {
                    *summary = truncated;
                }
            }
            ConversationItem::BackendToolCall(item)
        }
        ConversationItem::AgentMessage(mut item) => {
            if protocol::agent_message_fragment(&item).len() > max_bytes {
                let mut empty = item.clone();
                empty.body.clear();
                empty.truncated = true;
                let overhead = protocol::agent_message_fragment(&empty).len();
                truncate_notice_field(&mut item.body, max_bytes.saturating_sub(overhead));
                item.truncated = true;
                while protocol::agent_message_fragment(&item).len() > max_bytes
                    && !item.body.is_empty()
                {
                    let excess = protocol::agent_message_fragment(&item)
                        .len()
                        .saturating_sub(max_bytes)
                        .max(1);
                    let target = item.body.len().saturating_sub(excess);
                    let cut = floor_char_boundary_idx(&item.body, target);
                    item.body.truncate(cut);
                }
            }
            ConversationItem::AgentMessage(item)
        }
        ConversationItem::BackgroundTaskNotice(mut item) => {
            truncate_background_task_notice(&mut item, max_bytes);
            ConversationItem::BackgroundTaskNotice(item)
        }
        other => other,
    }
}

fn floor_char_boundary_idx(s: &str, max: usize) -> usize {
    let mut cut = max.min(s.len());
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    cut
}

fn truncate_notice_field(field: &mut String, budget: usize) -> bool {
    if field.len() <= budget {
        return false;
    }
    if let Some(truncated) = truncate_text_to_bytes(field, budget) {
        if truncated.len() <= budget {
            *field = truncated;
            return true;
        }
    }
    let cut = floor_char_boundary_idx(field, budget);
    field.truncate(cut);
    true
}

fn truncate_background_task_notice(
    item: &mut protocol::BackgroundTaskNoticeItem,
    max_bytes: usize,
) {
    let frag_len = protocol::background_task_notice_fragment(item).len();
    if frag_len <= max_bytes && item.summary.len() <= max_bytes {
        return;
    }

    let summary_overhead = {
        let mut empty = item.clone();
        empty.summary.clear();
        protocol::background_task_notice_fragment(&empty).len()
    };
    truncate_notice_field(
        &mut item.summary,
        max_bytes.saturating_sub(summary_overhead),
    );

    if protocol::background_task_notice_fragment(item).len() <= max_bytes {
        return;
    }

    // Drop optional log notes and labels across the whole batch before
    // moving even one terminal row out of the working tail.
    for logs in [true, false] {
        for idx in (0..item.entries.len()).rev() {
            if protocol::background_task_notice_fragment(item).len() <= max_bytes {
                return;
            }
            if logs {
                item.entries[idx].output_note = None;
            } else {
                item.entries[idx].label.clear();
            }
        }
    }

    while protocol::background_task_notice_fragment(item).len() > max_bytes {
        if item.entries.pop().is_some() {
            item.remaining_pending = item.remaining_pending.saturating_add(1);
        } else {
            break;
        }
    }

    if protocol::background_task_notice_fragment(item).len() > max_bytes
        || item.summary.len() > max_bytes
    {
        let summary_overhead = {
            let mut empty = item.clone();
            empty.summary.clear();
            protocol::background_task_notice_fragment(&empty).len()
        };
        truncate_notice_field(
            &mut item.summary,
            max_bytes.saturating_sub(summary_overhead),
        );
    }
}

fn truncate_assistant_to_bytes(item: &mut protocol::AssistantItem, max_bytes: usize) {
    let name_bytes: usize = item.tool_calls.iter().map(|call| call.name.len()).sum();
    let mut remaining = max_bytes.saturating_sub(name_bytes);
    if !item.content.is_empty() && !item.tool_calls.is_empty() {
        let content_budget = (remaining / 2).max(1);
        if let Some(content) = truncate_text_to_bytes(&item.content, content_budget) {
            item.content = content;
        }
        remaining = remaining.saturating_sub(item.content.len());
    } else if let Some(content) = truncate_text_to_bytes(&item.content, remaining) {
        item.content = content;
        remaining = remaining.saturating_sub(item.content.len());
    } else {
        remaining = remaining.saturating_sub(item.content.len());
    }
    let n = item.tool_calls.len().max(1);
    let per = (remaining / n).max(1);
    for call in &mut item.tool_calls {
        if let Some(arguments) = truncate_text_to_bytes(&call.arguments, per) {
            call.arguments = arguments;
        }
    }
}

const MARKER_RESERVE: usize = 64;

fn truncate_text_to_bytes(s: &str, max_bytes: usize) -> Option<String> {
    if s.len() <= max_bytes {
        return None;
    }
    let keep = max_bytes.saturating_sub(MARKER_RESERVE);
    let mut end = keep.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let dropped = s.len() - end;
    Some(format!(
        "{}\n[... truncated {dropped} bytes ...]",
        &s[..end]
    ))
}

/// Drop SessionMeta, environment-context User, and Reasoning, then pop a trailing
/// Assistant whose `tool_calls` have no following ToolResult.
/// Mid-conversation unpaired calls stay; a turn-starting User push repairs live.
pub fn prepare_compact_history(items: Vec<ConversationItem>) -> Vec<ConversationItem> {
    prepare_compact_history_excluding(items, &std::collections::BTreeSet::new())
}

pub fn prepare_compact_history_excluding(
    items: Vec<ConversationItem>,
    excluded_indexes: &std::collections::BTreeSet<u64>,
) -> Vec<ConversationItem> {
    let items = crate::model_context::omit_excluded_turns(&items, excluded_indexes);
    let items: Vec<ConversationItem> = items
        .into_iter()
        .filter(|item| {
            !item.is_environment_context()
                && !matches!(
                    item,
                    ConversationItem::SessionMeta(_) | ConversationItem::Reasoning(_)
                )
        })
        .collect();
    let mut items = truncate_trailing_incomplete_tool_call(items);
    crate::persist::fill_missing_tool_results(&mut items);
    items
}

fn truncate_trailing_incomplete_tool_call(
    mut items: Vec<ConversationItem>,
) -> Vec<ConversationItem> {
    while matches!(
        items.last(),
        Some(ConversationItem::Assistant(a)) if !a.tool_calls.is_empty()
    ) {
        items.pop();
    }
    items
}

/// Drop ToolResult and BackendToolCall; flatten assistant `tool_calls` into text.
pub fn prepare_lossy_history(items: Vec<ConversationItem>) -> Vec<ConversationItem> {
    items
        .into_iter()
        .filter_map(|item| match item {
            ConversationItem::ToolResult(_) | ConversationItem::BackendToolCall(_) => None,
            ConversationItem::Assistant(mut assistant) => {
                if !assistant.tool_calls.is_empty() {
                    let names: Vec<&str> = assistant
                        .tool_calls
                        .iter()
                        .map(|call| call.name.as_str())
                        .collect();
                    assistant
                        .content
                        .push_str(&format!("\n[Called tools: {}]", names.join(", ")));
                    assistant.tool_calls.clear();
                }
                Some(ConversationItem::Assistant(assistant))
            }
            other => Some(other),
        })
        .collect()
}

fn is_continuation_reminder(item: &ConversationItem) -> bool {
    matches!(
        item,
        ConversationItem::SystemReminder(r) if r.content.starts_with(CONTINUATION_PREFIX)
    )
}

/// Shrink only the keepable working tail between the last turn anchor and the
/// continuation reminder. Protected envelope items are never dropped.
pub fn fit_skeleton_working_tail(
    items: Vec<ConversationItem>,
    max_tokens: u64,
) -> Vec<ConversationItem> {
    if estimate_items_tokens(&items) <= max_tokens {
        return items;
    }
    let Some(anchor_idx) = last_turn_anchor_index(&items) else {
        return items;
    };
    let Some(cont_idx) = items.iter().position(is_continuation_reminder) else {
        return items;
    };
    if cont_idx <= anchor_idx {
        return items;
    }

    let prefix = items[..=anchor_idx].to_vec();
    let middle = &items[anchor_idx + 1..cont_idx];
    let suffix = items[cont_idx..].to_vec();
    let keepable: Vec<ConversationItem> = middle
        .iter()
        .filter(|item| is_keepable_tail_item(item))
        .cloned()
        .collect();
    let protected = prefix
        .iter()
        .chain(suffix.iter())
        .map(item_tokens)
        .sum::<u64>()
        + middle
            .iter()
            .filter(|item| !is_keepable_tail_item(item))
            .map(item_tokens)
            .sum::<u64>();
    let fitted = if max_tokens <= protected {
        Vec::new()
    } else {
        fit_items(keepable, max_tokens - protected, true)
    };

    let mut out = prefix;
    out.extend(
        middle
            .iter()
            .filter(|item| !is_keepable_tail_item(item))
            .cloned(),
    );
    out.extend(fitted);
    out.extend(suffix);
    out
}

fn working_bytes(row: &ConversationItem) -> usize {
    let extra = match row {
        ConversationItem::ToolResult(t) => {
            crate::usage::dense_tool_bytes(&t.content).saturating_mul(3)
        }
        _ => 0,
    };
    crate::usage::estimate_items_bytes(std::iter::once(row)).saturating_add(extra)
}

pub fn select_working_tail(tail: &[ConversationItem], max_tokens: u64) -> Vec<ConversationItem> {
    select_working_tail_from(tail, 0, max_tokens)
}

/// A concurrent followup may become the turn anchor between a continuation
/// reminder and its legacy display. Check provenance against the full history.
pub fn select_working_tail_from(
    items: &[ConversationItem],
    start: usize,
    max_tokens: u64,
) -> Vec<ConversationItem> {
    let keepable: Vec<&ConversationItem> = items
        .iter()
        .enumerate()
        .skip(start)
        .filter(|(index, item)| {
            is_keepable_tail_item(item)
                && !protocol::RequestBuilder::is_compaction_display_copy(items, *index)
        })
        .map(|(_, item)| item)
        .collect();
    if keepable.is_empty() || max_tokens == 0 {
        return Vec::new();
    }
    // Price the suffix once, including dense tool output. A four-byte
    // estimate for every token retained entire numeric files repeatedly.
    let mut left = max_tokens.saturating_mul(4);
    let mut start = keepable.len();
    for index in (0..keepable.len()).rev() {
        let Some(rest) = left.checked_sub(working_bytes(keepable[index]) as u64) else {
            break;
        };
        left = rest;
        start = index;
    }
    while start < keepable.len() && matches!(keepable[start], ConversationItem::ToolResult(_)) {
        start += 1;
    }
    let start = complete_working_start(&keepable, start);
    drop_orphan_tool_results(keepable.into_iter().skip(start).cloned().collect())
}

// The two cuts serve different purposes. A summarizer may inspect a
// truncated pair. A persisted tail must not split the batch across calls.
fn complete_working_start<T: std::borrow::Borrow<ConversationItem>>(
    items: &[T],
    start: usize,
) -> usize {
    // A retained native tool call may depend on a preceding signed
    // thought or server-side reasoning block. A cut through either is a
    // cut through the sample, even if all tool results would still fit.
    let cut_call = items[..start]
        .iter()
        .map(|r| r.borrow())
        .rev()
        .take_while(|row| {
            !matches!(
                row,
                ConversationItem::User(_)
                    | ConversationItem::TurnAborted(_)
                    | ConversationItem::ToolResult(_)
            )
        })
        .any(|row| {
            matches!(row, ConversationItem::Assistant(a) if !a.tool_calls.is_empty())
                || matches!(
                    row,
                    ConversationItem::Reasoning(_) | ConversationItem::BackendToolCall(_)
                )
        });
    if !cut_call {
        return start;
    }
    // If a single sample spans multiple assistant rows and a call was cut,
    // the remaining rows cannot claim its batch or be replayed independently.
    let mut kept_call = false;
    let mut after = start;
    for (i, row) in items.iter().enumerate().skip(start) {
        match row.borrow() {
            ConversationItem::User(_) | ConversationItem::TurnAborted(_) => break,
            ConversationItem::Assistant(_) if after != start => break,
            ConversationItem::Assistant(a) => kept_call |= !a.tool_calls.is_empty(),
            ConversationItem::ToolResult(_) if !kept_call => break,
            ConversationItem::ToolResult(_) => after = i + 1,
            _ => {}
        }
    }
    after
}

fn drop_orphan_tool_results(items: Vec<ConversationItem>) -> Vec<ConversationItem> {
    // IDs may be reused by later samples. Only preceding calls in the
    // current group can justify retaining a result after a cut.
    let mut ids = BTreeSet::new();
    let mut saw_result = false;
    items
        .into_iter()
        .filter(|item| match item {
            ConversationItem::User(_) | ConversationItem::TurnAborted(_) => {
                ids.clear();
                saw_result = false;
                true
            }
            ConversationItem::Assistant(a) => {
                if saw_result {
                    ids.clear();
                    saw_result = false;
                }
                ids.extend(a.tool_calls.iter().map(|call| call.id.clone()));
                true
            }
            ConversationItem::ToolResult(result) => {
                saw_result = true;
                ids.contains(&result.tool_call_id)
            }
            _ => true,
        })
        .collect()
}

/// Drop Assistant/Tool/Reasoning/BackendToolCall between the last turn anchor and
/// the continuation reminder. Other item types in that span are kept.
pub fn drop_working_tail(items: Vec<ConversationItem>) -> Vec<ConversationItem> {
    let Some(anchor_idx) = last_turn_anchor_index(&items) else {
        return items;
    };
    let Some(cont_idx) = items.iter().position(|item| {
        matches!(
            item,
            ConversationItem::SystemReminder(r) if r.content.starts_with(CONTINUATION_PREFIX)
        )
    }) else {
        return items;
    };
    items
        .into_iter()
        .enumerate()
        .filter(|(i, item)| {
            if *i <= anchor_idx || *i >= cont_idx {
                return true;
            }
            !matches!(
                item,
                ConversationItem::Assistant(_)
                    | ConversationItem::ToolResult(_)
                    | ConversationItem::Reasoning(_)
                    | ConversationItem::BackendToolCall(_)
            )
        })
        .map(|(_, item)| item)
        .collect()
}

/// Remove compaction extra reminders whose content starts with any of `prefixes`.
/// Continuation and fork-boundary reminders are always kept.
pub fn drop_extra_compaction_reminders(
    items: Vec<ConversationItem>,
    prefixes: &[&str],
) -> Vec<ConversationItem> {
    items
        .into_iter()
        .filter(|item| match item {
            ConversationItem::SystemReminder(r) => {
                if r.content.starts_with(CONTINUATION_PREFIX) || is_fork_boundary_reminder(item) {
                    return true;
                }
                !prefixes.iter().any(|prefix| r.content.starts_with(prefix))
            }
            _ => true,
        })
        .collect()
}

fn rewind_user_index(item: &ConversationItem) -> Option<u64> {
    match item {
        ConversationItem::User(user) if !item.is_environment_context() => user.prompt_index,
        _ => None,
    }
}

fn skip_rewind_history_item(item: &ConversationItem) -> bool {
    item.is_environment_context()
        || matches!(
            item,
            ConversationItem::System(_)
                | ConversationItem::SessionMeta(_)
                | ConversationItem::SystemReminder(_)
        )
}

fn rewind_agent_message_id(item: &ConversationItem) -> Option<&str> {
    match item {
        ConversationItem::AgentMessage(msg) if !msg.message_id.is_empty() => {
            Some(msg.message_id.as_str())
        }
        _ => None,
    }
}

/// Merge a compact-era live snapshot into the rewind archive.
///
/// First compact (empty archive) stores `live` verbatim. Later snapshots keep
/// the prefix through the last archived user, then merge that user's later
/// assistant/tool tail (same-prompt second compact) and any newer users.
/// System / env / session-meta / compaction reminders from live are skipped
/// so the assembled skeleton is not duplicated.
pub fn merge_rewind_history(
    archive: &[ConversationItem],
    live: &[ConversationItem],
) -> Vec<ConversationItem> {
    rewind_positions(archive, live, false)
        .into_iter()
        .map(|p| {
            if p.live {
                live[p.index].clone()
            } else {
                archive[p.index].clone()
            }
        })
        .collect()
}

fn live_after_fork_index(live: &[ConversationItem]) -> usize {
    live.iter()
        .rposition(is_fork_boundary_reminder)
        .map_or(0, |idx| idx + 1)
        .max(
            live.iter()
                .rposition(is_fork_boundary_turn_aborted)
                .map_or(0, |idx| idx + 1),
        )
}

#[derive(Clone, Copy)]
pub(crate) struct HistoryPosition {
    pub(crate) live: bool,
    pub(crate) index: usize,
    pub(crate) environment: bool,
}

/// Remember verified legacy provenance on copies that are about to lose
/// the original display ID (fork) or the matching reminder (rewind).
pub(crate) fn mark_summary_copy(item: &mut ConversationItem) {
    if let ConversationItem::Assistant(a) = item {
        if let Some(display) = &mut a.display {
            display.fallback = Some(protocol::NativeFallbackKind::CompactionSummary);
        }
    }
}

// A legacy rewind sidecar can outlive the live file's V4 upgrade. Compare
// actual payloads under unique user anchors before sharing any identities.
pub(crate) fn legacy_compaction_overlap<'a>(
    archive: &'a [ConversationItem],
    live: &'a [ConversationItem],
) -> Option<impl Iterator<Item = (usize, usize)> + Clone + 'a> {
    fn payload(
        rows: &[ConversationItem],
        start: usize,
    ) -> impl DoubleEndedIterator<Item = usize> + Clone + '_ {
        (start..rows.len()).filter(move |&i| {
            !skip_rewind_history_item(&rows[i])
                && !matches!(rows[i], ConversationItem::Route(_))
                && !protocol::RequestBuilder::is_compaction_display_copy(rows, i)
        })
    }
    fn unique(rows: &[ConversationItem], user: &ConversationItem) -> Option<usize> {
        let anchor = rewind_user_index(user)?;
        let mut matches = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| rewind_user_index(row) == Some(anchor));
        let (i, row) = matches.next()?;
        (row == user && matches.next().is_none()).then_some(i)
    }
    let mut boundaries = live.iter().enumerate().filter_map(|(i, row)| {
        matches!(row, ConversationItem::SystemReminder(r) if r.compaction_summary).then_some(i)
    });
    let boundary = boundaries.next()?;
    if boundaries.next().is_some() {
        return None;
    }
    let b = last_turn_anchor_index(&live[..boundary])?;
    unique(live, &live[b])?;
    let a = unique(archive, &live[b])?;
    let last = last_turn_anchor_index(archive)?;
    let end = if last == a {
        boundary
    } else {
        // A later capture can commit before the next summary fails. Only
        // extend the match past the summary if a later numbered prompt proves
        // which execution was captured, even for byte-identical tool calls.
        let later = unique(live, &archive[last])?;
        unique(archive, &archive[last])?;
        if last < a || later <= boundary {
            return None;
        }
        payload(live, later).nth(payload(archive, last + 1).count())? + 1
    };
    let old = payload(archive, a + 1).rev();
    let new = payload(&live[..end], b + 1).rev();
    let mut suffix = old.clone();
    if !new.clone().all(|j| suffix.next().is_some_and(|i| same_retained_item(archive, i, live, j)))
        || suffix.any(|i| matches!(&archive[i], ConversationItem::User(u) if !u.interjection)
            || matches!(&archive[i], ConversationItem::AgentMessage(m) if m.kind == AgentMessageKind::Followup))
    {
        return None;
    }
    Some(old.zip(new))
}

fn extend_merged_rewind_tail_positions(
    archive: &[ConversationItem],
    live: &[ConversationItem],
    out: &mut Vec<HistoryPosition>,
    archive_tail: Vec<HistoryPosition>,
    live_tail: Vec<HistoryPosition>,
    same_identity: &dyn Fn(usize, usize) -> bool,
) {
    let at = |p: HistoryPosition| {
        if p.live {
            &live[p.index]
        } else {
            &archive[p.index]
        }
    };
    let same = |a: &HistoryPosition, b: &HistoryPosition| {
        if same_retained_item(archive, a.index, live, b.index) {
            return same_identity(a.index, b.index);
        }
        // A retried capture can compare a promoted archive copy to the
        // original legacy display. Require the same native occurrence.
        let (ConversationItem::Assistant(x), ConversationItem::Assistant(y)) = (at(*a), at(*b))
        else {
            return false;
        };
        x.content == y.content
            && protocol::RequestBuilder::is_compaction_display_copy(archive, a.index)
            && protocol::RequestBuilder::is_compaction_display_copy(live, b.index)
            && x.display
                .as_ref()
                .zip(y.display.as_ref())
                .is_some_and(|(x, y)| x.id == y.id && x.source == y.source)
    };
    let equal = |a: &[HistoryPosition], b: &[HistoryPosition]| {
        a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b))
    };
    // Only the working tail *before* the host's summary is copied. Routes
    // move to the end of the envelope and ACP display copies stay in the
    // archive. Neither should interrupt the match or disappear from replay.
    if let Some(boundary) = live
        .iter()
        .rposition(|row| matches!(row, ConversationItem::SystemReminder(r) if r.compaction_summary))
    {
        let cut = live_tail.partition_point(|p| p.index < boundary);
        let (copied, later) = live_tail.split_at(cut);
        let payload = |p: &HistoryPosition| {
            let source = if p.live { live } else { archive };
            !matches!(at(*p), ConversationItem::Route(_))
                && !protocol::RequestBuilder::is_compaction_display_copy(source, p.index)
        };
        if copied.iter().any(payload)
            || later
                .first()
                .is_some_and(|p| matches!(at(*p), ConversationItem::Route(_)))
        {
            // A capture may have succeeded before a failed rewrite. In that
            // case some of the later rows are already archived as well.
            // Only a relocated copy of the active route can be skipped.
            // Earlier route transitions remain in their original positions.
            let mut later = later;
            if let Some(p) = later
                .first()
                .filter(|p| matches!(at(**p), ConversationItem::Route(_)))
            {
                if archive
                    .iter()
                    .rev()
                    .find(|r| matches!(r, ConversationItem::Route(_)))
                    == Some(at(*p))
                {
                    later = &later[1..];
                }
            }
            for overlap in (0..=archive_tail.len().min(later.len())).rev() {
                let (earlier, suffix) = archive_tail.split_at(archive_tail.len() - overlap);
                if !equal(suffix, &later[..overlap]) {
                    continue;
                }
                let mut prior = earlier.iter().rev().filter(|p| payload(p));
                if copied
                    .iter()
                    .rev()
                    .filter(|p| payload(p))
                    .all(|b| prior.next().is_some_and(|a| same(a, b)))
                {
                    out.extend(archive_tail);
                    out.extend_from_slice(&later[overlap..]);
                    return;
                }
            }
        }
    }
    if archive_tail.is_empty()
        || live_tail.len() >= archive_tail.len()
            && equal(&archive_tail, &live_tail[..archive_tail.len()])
    {
        out.extend(live_tail);
    } else if live_tail.is_empty()
        || archive_tail.len() >= live_tail.len()
            && (equal(&archive_tail[..live_tail.len()], &live_tail)
                || equal(
                    &archive_tail[archive_tail.len() - live_tail.len()..],
                    &live_tail,
                ))
    {
        out.extend(archive_tail);
    } else {
        let overlap = (1..=archive_tail.len().min(live_tail.len()))
            .rev()
            .find(|&n| equal(&archive_tail[archive_tail.len() - n..], &live_tail[..n]))
            .unwrap_or(0);
        out.extend(archive_tail);
        out.extend(live_tail.into_iter().skip(overlap));
    }
}

fn collect_filtered_positions(
    items: &[ConversationItem],
    from_live: bool,
    start: usize,
    end: usize,
) -> Vec<HistoryPosition> {
    let mut out = Vec::with_capacity(end.saturating_sub(start));
    for (index, item) in items.iter().enumerate().take(end).skip(start) {
        if !skip_rewind_history_item(item) {
            out.push(HistoryPosition {
                live: from_live,
                index,
                environment: false,
            });
        }
    }
    out
}

fn rewind_positions_by_agent_message(
    archive: &[ConversationItem],
    live: &[ConversationItem],
    same_identity: &dyn Fn(usize, usize) -> bool,
) -> Vec<HistoryPosition> {
    let live_after_fork = live_after_fork_index(live);
    let Some(last_archive_msg_pos) = archive
        .iter()
        .rposition(|item| rewind_agent_message_id(item).is_some())
    else {
        let Some(archive_user_pos) = archive
            .iter()
            .rposition(|item| rewind_user_index(item).is_some())
        else {
            if archive.iter().any(task_history_item) {
                let mut out = Vec::with_capacity(archive.len() + live.len() + 2);
                let tail = collect_filtered_positions(archive, false, 0, archive.len());
                let current = collect_filtered_positions(live, true, live_after_fork, live.len());
                extend_merged_rewind_tail_positions(
                    archive,
                    live,
                    &mut out,
                    tail,
                    current,
                    same_identity,
                );
                return out;
            }
            return (0..live.len())
                .map(|index| HistoryPosition {
                    live: true,
                    index,
                    environment: false,
                })
                .collect();
        };
        let Some(rel) = live[live_after_fork..]
            .iter()
            .position(|item| rewind_agent_message_id(item).is_some())
        else {
            return (0..archive.len())
                .map(|index| HistoryPosition {
                    live: false,
                    index,
                    environment: false,
                })
                .collect();
        };
        let start = live_after_fork + rel;
        let mut out = (0..=archive_user_pos)
            .map(|index| HistoryPosition {
                live: false,
                index,
                environment: false,
            })
            .collect::<Vec<_>>();
        out.extend(collect_filtered_positions(
            archive,
            false,
            archive_user_pos + 1,
            archive.len(),
        ));
        out.extend(collect_filtered_positions(live, true, start, live.len()));
        return out;
    };

    let archive_msg_ids: BTreeSet<&str> =
        archive.iter().filter_map(rewind_agent_message_id).collect();
    if let Some((live_shared_pos, shared_id)) = live[live_after_fork..]
        .iter()
        .enumerate()
        .rev()
        .find_map(|(rel, item)| {
            let id = rewind_agent_message_id(item)?;
            archive_msg_ids
                .contains(id)
                .then_some((live_after_fork + rel, id))
        })
    {
        let archive_shared_pos = archive
            .iter()
            .rposition(|item| rewind_agent_message_id(item) == Some(shared_id))
            .expect("shared_id came from archive_msg_ids");
        let mut out = (0..=archive_shared_pos)
            .filter(|&index| !is_continuation_reminder(&archive[index]))
            .map(|index| HistoryPosition {
                live: false,
                index,
                environment: false,
            })
            .collect::<Vec<_>>();
        let archive_tail =
            collect_filtered_positions(archive, false, archive_shared_pos + 1, archive.len());
        let live_tail = collect_filtered_positions(live, true, live_shared_pos + 1, live.len());
        extend_merged_rewind_tail_positions(
            archive,
            live,
            &mut out,
            archive_tail,
            live_tail,
            same_identity,
        );
        return out;
    }

    let mut out = (0..=last_archive_msg_pos)
        .filter(|&index| !is_continuation_reminder(&archive[index]))
        .map(|index| HistoryPosition {
            live: false,
            index,
            environment: false,
        })
        .collect::<Vec<_>>();
    let archive_tail =
        collect_filtered_positions(archive, false, last_archive_msg_pos + 1, archive.len());
    let max_archive_notice_seq = archive
        .iter()
        .filter_map(|item| match item {
            ConversationItem::AgentMessage(msg) => Some(msg.notice_seq),
            _ => None,
        })
        .max()
        .unwrap_or(0);

    if let Some(rel) = live[live_after_fork..].iter().position(|item| match item {
        ConversationItem::AgentMessage(msg) => {
            (max_archive_notice_seq > 0 && msg.notice_seq > max_archive_notice_seq)
                || (!msg.message_id.is_empty()
                    && !archive_msg_ids.contains(msg.message_id.as_str()))
        }
        _ => false,
    }) {
        let start = live_after_fork + rel;
        out.extend(archive_tail);
        out.extend(collect_filtered_positions(live, true, start, live.len()));
        return out;
    }

    let live_tail = collect_filtered_positions(live, true, live_after_fork, live.len());
    extend_merged_rewind_tail_positions(
        archive,
        live,
        &mut out,
        archive_tail,
        live_tail,
        same_identity,
    );
    out
}

fn task_history_item(item: &ConversationItem) -> bool {
    match item {
        ConversationItem::BackgroundTaskNotice(_) => true,
        ConversationItem::Assistant(a) => a
            .tool_calls
            .iter()
            .any(|c| matches!(c.name.as_str(), "bash" | "tool_call")),
        ConversationItem::ToolResult(r) => r
            .display
            .as_ref()
            .is_some_and(|d| d.get("task_delivery").is_some()),
        _ => false,
    }
}

pub(crate) fn rewind_positions(
    archive: &[ConversationItem],
    live: &[ConversationItem],
    overlay: bool,
) -> Vec<HistoryPosition> {
    rewind_positions_with_identities(archive, live, overlay, &|_, _| true)
}

pub(crate) fn rewind_positions_with_identities(
    archive: &[ConversationItem],
    live: &[ConversationItem],
    overlay: bool,
    same_identity: &dyn Fn(usize, usize) -> bool,
) -> Vec<HistoryPosition> {
    let at = |p: HistoryPosition| {
        if p.live {
            &live[p.index]
        } else {
            &archive[p.index]
        }
    };
    let mut out = Vec::with_capacity(archive.len() + live.len() + 2);
    let last = archive.iter().rev().find_map(rewind_user_index);
    if archive.is_empty() {
        out.extend((0..live.len()).map(|index| HistoryPosition {
            live: true,
            index,
            environment: false,
        }));
    } else if let Some((last, a)) = last.and_then(|last| {
        archive
            .iter()
            .rposition(|item| rewind_user_index(item) == Some(last))
            .map(|a| (last, a))
    }) {
        let archive_tail = collect_filtered_positions(archive, false, a + 1, archive.len());
        if let Some(l) = live
            .iter()
            .rposition(|item| rewind_user_index(item) == Some(last))
        {
            let live_tail = collect_filtered_positions(live, true, l + 1, live.len());
            out.extend((0..=a).map(|index| HistoryPosition {
                live: false,
                index,
                environment: false,
            }));
            extend_merged_rewind_tail_positions(
                archive,
                live,
                &mut out,
                archive_tail,
                live_tail,
                same_identity,
            );
        } else if let Some(start) = live
            .iter()
            .position(|item| rewind_user_index(item).is_some_and(|i| i > last))
        {
            let live_after_fork = live_after_fork_index(live);
            if live_after_fork < start
                && live[live_after_fork..start]
                    .iter()
                    .any(|item| rewind_agent_message_id(item).is_some())
            {
                out = rewind_positions_by_agent_message(archive, live, same_identity);
            } else {
                out.extend((0..=a).map(|index| HistoryPosition {
                    live: false,
                    index,
                    environment: false,
                }));
                // Synthetic work may land after compaction but before the next
                // user. Keep those rows at their actual side of the user cut.
                if live[live_after_fork..start].iter().any(task_history_item) {
                    let current = collect_filtered_positions(live, true, live_after_fork, start);
                    extend_merged_rewind_tail_positions(
                        archive,
                        live,
                        &mut out,
                        archive_tail,
                        current,
                        same_identity,
                    );
                } else {
                    out.extend(archive_tail);
                }
                // No temporary third tail buffer: push directly into the fixed output.
                for (index, item) in live.iter().enumerate().skip(start) {
                    if !skip_rewind_history_item(item) {
                        out.push(HistoryPosition {
                            live: true,
                            index,
                            environment: false,
                        });
                    }
                }
            }
        } else {
            let live_after_fork = live_after_fork_index(live);
            if live[live_after_fork..]
                .iter()
                .any(|item| rewind_agent_message_id(item).is_some())
            {
                out = rewind_positions_by_agent_message(archive, live, same_identity);
            } else if live[live_after_fork..].iter().any(task_history_item) {
                out.extend((0..=a).map(|index| HistoryPosition {
                    live: false,
                    index,
                    environment: false,
                }));
                let current = collect_filtered_positions(live, true, live_after_fork, live.len());
                extend_merged_rewind_tail_positions(
                    archive,
                    live,
                    &mut out,
                    archive_tail,
                    current,
                    same_identity,
                );
            } else {
                out.extend((0..archive.len()).map(|index| HistoryPosition {
                    live: false,
                    index,
                    environment: false,
                }));
            }
        }
    } else {
        out = rewind_positions_by_agent_message(archive, live, same_identity);
    }
    // A shortened copy is not a second delivery. Preserve the original
    // entries and their positions in the archive, even for synthetic turns.
    if !archive.is_empty() {
        out.retain(|p| {
            let ConversationItem::BackgroundTaskNotice(n)=at(*p) else {return true;};
            !p.live || !archive.iter().any(|item|{
                matches!(item,ConversationItem::BackgroundTaskNotice(a) if a.delivery_id==n.delivery_id && a.notice_seq==n.notice_seq && a!=n)
            })
        });
    }
    if overlay {
        if let Some(index) = live
            .iter()
            .position(|item| matches!(item, ConversationItem::System(_)))
        {
            let p = HistoryPosition {
                live: true,
                index,
                environment: false,
            };
            if out
                .first()
                .is_some_and(|p| matches!(at(*p), ConversationItem::System(_)))
            {
                out[0] = p;
            } else {
                out.insert(0, p);
            }
        }
        out.retain(|p| {
            !at(*p).is_environment_context() && !matches!(at(*p), ConversationItem::SessionMeta(_))
        });
        let mut insert = if out
            .first()
            .is_some_and(|p| matches!(at(*p), ConversationItem::System(_)))
        {
            1
        } else {
            0
        };
        if let Some(index) = live
            .iter()
            .position(ConversationItem::is_environment_context)
        {
            // apply_environment_context inserts after the first System anywhere.
            insert = out
                .iter()
                .position(|p| matches!(at(*p), ConversationItem::System(_)))
                .map(|i| i + 1)
                .unwrap_or(0);
            out.insert(
                insert,
                HistoryPosition {
                    live: true,
                    index,
                    environment: true,
                },
            );
            insert += 1;
        }
        for (index, item) in live.iter().enumerate() {
            if matches!(item, ConversationItem::SessionMeta(_)) {
                out.insert(
                    insert,
                    HistoryPosition {
                        live: true,
                        index,
                        environment: false,
                    },
                );
                insert += 1;
            }
        }
    }
    out
}

/// Replace archive System / environment context / SessionMeta / fork-boundary
/// reminder with live's current envelope so neither compaction nor `/rewind`
/// drops or duplicates `<fork_context...>` or restores stale metadata.
pub fn overlay_live_envelope(
    mut history: Vec<ConversationItem>,
    live: &[ConversationItem],
) -> Vec<ConversationItem> {
    if let Some(system) = live
        .iter()
        .find(|item| matches!(item, ConversationItem::System(_)))
    {
        match history.first_mut() {
            Some(ConversationItem::System(_)) => history[0] = system.clone(),
            _ => history.insert(0, system.clone()),
        }
    }
    let history_creation_source = history.iter().rev().find_map(|item| match item {
        ConversationItem::SessionMeta(meta) => meta.creation_source,
        _ => None,
    });
    history.retain(|item| {
        !item.is_environment_context()
            && !matches!(item, ConversationItem::SessionMeta(_))
            && !is_fork_boundary_reminder(item)
    });
    if let Some(ConversationItem::User(env)) =
        live.iter().find(|item| item.is_environment_context())
    {
        protocol::apply_environment_context(&mut history, env.content.clone());
    }
    let mut metas: Vec<ConversationItem> = live
        .iter()
        .filter(|item| matches!(item, ConversationItem::SessionMeta(_)))
        .cloned()
        .collect();
    if let Some(source) = history_creation_source {
        let live_has_source = metas.iter().any(|item| {
            matches!(
                item,
                ConversationItem::SessionMeta(meta) if meta.creation_source.is_some()
            )
        });
        if !live_has_source {
            metas.insert(
                0,
                ConversationItem::SessionMeta(protocol::SessionMetaItem {
                    title: None,
                    manual: false,
                    creation_source: Some(source),
                }),
            );
        }
    }
    if !metas.is_empty() {
        let insert_at = history
            .iter()
            .position(ConversationItem::is_environment_context)
            .map(|idx| idx + 1)
            .unwrap_or_else(|| match history.first() {
                Some(ConversationItem::System(_)) => 1,
                _ => 0,
            });
        history.splice(insert_at..insert_at, metas);
    }
    if let Some(boundary) = live
        .iter()
        .rev()
        .find(|item| is_fork_boundary_reminder(item))
        .cloned()
    {
        let insert_at = history
            .iter()
            .rposition(|item| matches!(item, ConversationItem::SessionMeta(_)))
            .map(|idx| idx + 1)
            .or_else(|| {
                history
                    .iter()
                    .position(ConversationItem::is_environment_context)
                    .map(|idx| idx + 1)
            })
            .unwrap_or_else(|| match history.first() {
                Some(ConversationItem::System(_)) => 1,
                _ => 0,
            });
        history.insert(insert_at, boundary);
    }
    history
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::ToolCall;

    fn summary_fallback(kind: Option<protocol::NativeFallbackKind>) -> ConversationItem {
        let mut item = ConversationItem::assistant("Compaction completed.\n\nkept summary", vec![]);
        let ConversationItem::Assistant(a) = &mut item else {
            unreachable!()
        };
        a.display = Some(protocol::NativeAssistantDisplay {
            id: crate::native_fallback_display_id(),
            source: protocol::DisplaySource {
                owner: protocol::ExecutionOwner {
                    session_id: "session".into(),
                    executor_id: Some("session".into()),
                    turn_id: Some("turn".into()),
                },
                history_epoch: 1,
            },
            stream: None,
            fallback: kind,
        });
        item
    }

    async fn compact_in_place(chat: &crate::ChatStateHandle, concurrent: bool) {
        let snapshot = chat.snapshot_for_compact().await.unwrap();
        let candidate = assemble_compacted_history(&snapshot.items, "kept summary").unwrap();
        if concurrent {
            chat.append_background_task_notice(protocol::BackgroundTaskNoticeDraft {
                delivery_id: "background".into(),
                entries: vec![],
                remaining_pending: 0,
                summary: "done".into(),
            })
            .await
            .unwrap();
            chat.append_agent_message(protocol::AgentMessageDraft {
                message_id: "agent".into(),
                sender_session_id: "worker".into(),
                sender_path: "/root/worker".into(),
                recipient_session_id: "session".into(),
                recipient_path: "/root".into(),
                kind: AgentMessageKind::Message,
                turn_id: None,
                status: None,
                body: "done".into(),
                background_tasks: None,
                truncated: false,
            })
            .await
            .unwrap();
        }
        chat.capture_rewind_history(&snapshot.items).await.unwrap();
        assert!(
            chat.commit_compact(
                snapshot,
                candidate,
                crate::CompactCommitBudget {
                    context_window: 65536,
                    estimate: std::sync::Arc::new(estimate_items_tokens),
                }
            )
            .await
            .unwrap()
            .applied
        );
    }

    #[tokio::test]
    async fn consecutive_compactions_replay_each_v4_batch_and_display_once() {
        for route in [false, true] {
            for legacy in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("replay.jsonl");
                std::fs::write(
                    &path,
                    include_bytes!(
                        "../../../scripts/tests/fixtures/compacted_v4.jsonl.rewind_history"
                    ),
                )
                .unwrap();
                let chat = crate::ChatStateHandle::load(path.clone(), "fixture".into())
                    .await
                    .unwrap();
                if route {
                    chat.append_route(protocol::RouteItem {
                        provider: "test".into(),
                        model: "model".into(),
                        thinking: None,
                    })
                    .await
                    .unwrap();
                }
                let original = chat.replay_history_bundle().await.unwrap();
                compact_in_place(&chat, false).await;
                chat.push_item(summary_fallback(
                    (!legacy).then_some(protocol::NativeFallbackKind::CompactionSummary),
                ))
                .await
                .unwrap();
                chat.push_item(ConversationItem::assistant("continued", vec![]))
                    .await
                    .unwrap();
                // Simulate a captured archive whose first rewrite did not commit.
                chat.capture_rewind_history(&chat.items().await.unwrap())
                    .await
                    .unwrap();
                compact_in_place(&chat, false).await;
                chat.push_item(summary_fallback(Some(
                    protocol::NativeFallbackKind::CompactionSummary,
                )))
                .await
                .unwrap();
                let check = |b: &crate::ReplayHistoryBundle| {
                    assert_eq!(b.tool_batches, original.tool_batches);
                    assert_eq!(b.tool_result_bindings, original.tool_result_bindings);
                    assert_eq!(b.observed_calls().len(), 2);
                    assert_eq!(
                        b.items
                            .iter()
                            .filter(|x| matches!(x, ConversationItem::Route(_)))
                            .count(),
                        usize::from(route)
                    );
                    let texts: Vec<_> = b
                        .items
                        .iter()
                        .filter_map(|r| match r {
                            ConversationItem::Assistant(a) if !a.content.is_empty() => {
                                Some(a.content.as_str())
                            }
                            _ => None,
                        })
                        .collect();
                    assert_eq!(
                        texts,
                        [
                            "Compaction completed.\n\nkept summary",
                            "continued",
                            "Compaction completed.\n\nkept summary"
                        ]
                    );
                };
                check(&chat.replay_history_bundle().await.unwrap());
                chat.shutdown_history().await.unwrap();
                drop(chat);
                let restored = crate::ChatStateHandle::load(path, "fixture".into())
                    .await
                    .unwrap();
                check(&restored.replay_history_bundle().await.unwrap());
                let visible = restored.model_context_items().await.unwrap();
                assert_eq!(
                    crate::retained_compaction_summary(&visible).as_deref(),
                    Some("kept summary")
                );
                assert!(!visible.iter().any(|r| matches!(r,ConversationItem::Assistant(a) if a.content.starts_with("Compaction completed."))));
            }
        }
    }

    #[tokio::test]
    async fn legacy_summary_survives_notices_recovery_and_fork_id_remapping() {
        let dir = tempfile::tempdir().unwrap();
        let workspace =
            protocol::WorkspaceIdentity::new("test".into(), dir.path().to_owned(), vec![]).unwrap();
        let layout = crate::SessionStorageLayout {
            root: dir.path().to_owned(),
        };
        let (id, path) = crate::create_session(&layout, &workspace).unwrap();
        let chat = crate::ChatStateHandle::spawn(path.clone(), "system".into())
            .await
            .unwrap();
        chat.push_indexed_user_message("user".into(), 1)
            .await
            .unwrap();
        chat.push_item(ConversationItem::assistant("real", vec![]))
            .await
            .unwrap();
        compact_in_place(&chat, true).await;
        chat.push_item(summary_fallback(None)).await.unwrap();
        chat.shutdown_history().await.unwrap();
        drop(chat);
        let source = std::fs::read(&path).unwrap();
        let fork = crate::SessionTransactions::new(layout)
            .fork(
                &id,
                crate::SessionDescriptor {
                    session_id: uuid::Uuid::now_v7().to_string(),
                    workspace,
                    title: None,
                    updated_at: "2026-12-27T00:00:00Z".into(),
                },
            )
            .await
            .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), source);
        for (path, remapped) in [(path, false), (fork.path, true)] {
            let restored = crate::ChatStateHandle::load(path, "system".into())
                .await
                .unwrap();
            let raw = restored.items().await.unwrap();
            let visible = restored.model_context_items().await.unwrap();
            assert_eq!(raw.len(), visible.len() + 1);
            let mut followup = raw.to_vec();
            for row in &mut followup {
                if let ConversationItem::AgentMessage(message) = row {
                    message.kind = AgentMessageKind::Followup;
                }
            }
            let selected = prepare_compact_history(followup.clone());
            assert_eq!(
                assemble_compacted_history(&followup, "next").unwrap(),
                assemble_compacted_history(&selected, "next").unwrap()
            );
            assert_eq!(
                visible.iter().filter(|r| r.notice_seq().is_some()).count(),
                2
            );
            let Some(ConversationItem::Assistant(a)) = raw.last() else {
                panic!("missing display")
            };
            let display = a.display.as_ref().unwrap();
            assert_eq!(display.id.starts_with("fork-"), remapped);
            assert_eq!(
                display.fallback,
                remapped.then_some(protocol::NativeFallbackKind::CompactionSummary)
            );
            let replay = restored.replay_history_bundle().await.unwrap();
            assert_eq!(
                replay
                    .items
                    .iter()
                    .filter(|r| matches!(r,ConversationItem::Assistant(row)
                if row.content==a.content && row.display.as_ref().is_some_and(|d|d.id==display.id)))
                    .count(),
                1
            );
        }
    }

    #[test]
    fn empty_working_tail_replays_relocated_route_and_both_summaries_once() {
        let route = ConversationItem::Route(protocol::RouteItem {
            provider: "test".into(),
            model: "model".into(),
            thinking: None,
        });
        let display = || summary_fallback(Some(protocol::NativeFallbackKind::CompactionSummary));
        let mut archive = vec![
            ConversationItem::system("system"),
            ConversationItem::indexed_user("prompt", 1),
            route.clone(),
            display(),
            ConversationItem::assistant("continued", vec![]),
        ];
        let mut live = assemble_compacted_history_with(
            &archive,
            "kept summary",
            CompactAssembleOptions {
                tail_token_budget: 0,
                ..Default::default()
            },
        )
        .unwrap();
        let next = display();
        live.extend([route, next.clone()]);
        let merged = merge_rewind_history(&archive, &live);
        archive.push(next);
        assert_eq!(merged, archive);
        assert_eq!(merge_rewind_history(&merged, &live), archive);
    }

    #[test]
    fn compaction_fallback_is_display_only_after_reload_and_during_recompaction() {
        use protocol::NativeFallbackKind;
        for kind in [None, Some(NativeFallbackKind::CompactionSummary)] {
            let history = vec![
                ConversationItem::system("system"),
                ConversationItem::indexed_user("last", 1),
            ];
            let mut items = assemble_compacted_history(&history, "kept summary").unwrap();
            items.push(ConversationItem::system_reminder("extra"));
            items.push(ConversationItem::Route(protocol::RouteItem {
                provider: "provider".into(),
                model: "model".into(),
                thinking: None,
            }));
            let visible = items.clone();
            items.push(summary_fallback(kind));
            let saved = serde_json::to_vec(&items).unwrap();
            let loaded: Vec<ConversationItem> = serde_json::from_slice(&saved).unwrap();
            assert_eq!(loaded, items);
            assert!(!is_compactable(&loaded));
            assert_eq!(prepare_compact_history(loaded.clone()), visible);
            for backend in [
                protocol::ApiBackend::ChatCompletions,
                protocol::ApiBackend::Messages,
                protocol::ApiBackend::Responses,
            ] {
                let request = protocol::RequestBuilder::copy_model_context(
                    &loaded,
                    &BTreeSet::new(),
                    protocol::ProviderScope::new(backend, "provider", "model"),
                    vec![],
                    "",
                    None,
                    None,
                )
                .unwrap();
                assert_eq!(request.items, visible);
                let wire = match backend {
                    protocol::ApiBackend::ChatCompletions => {
                        protocol::encode_chat_completions(&request)
                    }
                    protocol::ApiBackend::Messages => protocol::messages::encode_messages(&request),
                    protocol::ApiBackend::Responses => {
                        protocol::responses::encode_responses(&request)
                    }
                }
                .unwrap()
                .to_string();
                assert_eq!(wire.matches("kept summary").count(), 1);
                assert!(!wire.contains("Compaction completed."));
            }
            assert_eq!(
                assemble_compacted_history(&loaded, "new summary").unwrap(),
                assemble_compacted_history(&visible, "new summary").unwrap()
            );
            assert_eq!(
                crate::omit_excluded_turns(&loaded, &BTreeSet::from([1])),
                vec![visible[0].clone(), visible[4].clone()]
            );
            let mut usage = crate::TokenLedger {
                usage_anchor_item_count: visible.len() as u64,
                authoritative_total: Some(200),
                ..Default::default()
            };
            usage.restore_against_items(&loaded);
            assert_eq!(usage.authoritative_total, Some(200));
            assert_eq!(usage.estimated_since_model, 0);
            let seed = crate::TokenLedger::reseeded_for_items(&loaded);
            assert_eq!(
                seed.estimate_at_last_response,
                estimate_items_tokens(&visible)
            );
            assert_eq!(seed.usage_anchor_item_count, loaded.len() as u64);
        }
    }

    #[test]
    fn compaction_fallback_never_suppresses_similar_dialog_or_notices() {
        let mut history = assemble_compacted_history(
            &[
                ConversationItem::system("sys"),
                ConversationItem::indexed_user("last", 1),
            ],
            "kept summary",
        )
        .unwrap();
        let legacy = summary_fallback(None);
        let same_text = "Compaction completed.\n\nkept summary";
        let mut ordinary = legacy.clone();
        let ConversationItem::Assistant(a) = &mut ordinary else {
            unreachable!()
        };
        a.display.as_mut().unwrap().id = "ordinary-reply".into();
        let mut changed = legacy.clone();
        let ConversationItem::Assistant(a) = &mut changed else {
            unreachable!()
        };
        a.content.push_str(" plus a real answer");
        for row in [
            ConversationItem::assistant(same_text, vec![]),
            ConversationItem::user(same_text),
            summary_fallback(Some(protocol::NativeFallbackKind::Notice)),
            ordinary,
            changed,
        ] {
            history.push(row);
            assert_eq!(
                crate::omit_excluded_turns(&history, &BTreeSet::new()),
                history
            );
            history.pop();
        }
        history.push(ConversationItem::indexed_user("new prompt", 2));
        history.push(legacy.clone());
        assert_eq!(
            crate::omit_excluded_turns(&history, &BTreeSet::new()),
            history
        );
        let untrusted = vec![
            ConversationItem::system_reminder(format!("{CONTINUATION_PREFIX}kept summary")),
            legacy,
        ];
        assert_eq!(
            crate::omit_excluded_turns(&untrusted, &BTreeSet::new()),
            untrusted
        );
    }

    #[tokio::test]
    async fn compaction_fallback_preserves_history_and_projected_tool_positions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        let chat = crate::ChatStateHandle::spawn(path, "system".into())
            .await
            .unwrap();
        let mut rows = assemble_compacted_history(
            &[
                ConversationItem::system("system"),
                ConversationItem::indexed_user("last", 1),
            ],
            "kept summary",
        )
        .unwrap();
        rows.remove(0); // The file-backed chat already has its system message.
        rows.push(summary_fallback(Some(
            protocol::NativeFallbackKind::CompactionSummary,
        )));
        for (id, tool) in [("a", "list_dir"), ("b", "list_dir"), ("c", "tool_search")] {
            rows.push(ConversationItem::assistant(
                "",
                vec![ToolCall {
                    id: id.into(),
                    name: tool.into(),
                    arguments: "{}".into(),
                }],
            ));
            let mut result = ConversationItem::tool_result(id, "listing".repeat(30));
            if let ConversationItem::ToolResult(r) = &mut result {
                r.ok = Some(true);
                r.outcome = Some(protocol::InvocationOutcome::Succeeded);
                r.display = Some(serde_json::json!({
                    "type":"list", "data":{"truncated":false},
                    "executed_tool":{"version":1,"name":tool,"origin":"builtin","bridged":false}
                }));
            }
            rows.push(result);
        }
        chat.push_items_batch(rows).await.unwrap();
        let raw = chat.items().await.unwrap();
        let visible = chat.model_context_items().await.unwrap();
        assert_eq!(raw.len(), visible.len() + 1);
        assert_eq!(
            chat.working_replay_bundle(false).await.unwrap().0.items,
            raw
        );
        let (projected, _) = chat.model_context_usage_snapshot().await.unwrap();
        let built = chat
            .build_request(
                vec![],
                protocol::ProviderScope::new(protocol::ApiBackend::Responses, "test", "model"),
            )
            .await
            .unwrap();
        assert_eq!(built.anchor.item_count, raw.len() as u64);
        assert_eq!(built.request.items, projected.as_ref());
        assert_eq!(
            built.observed_tool_search_rows.as_slice(),
            &[projected.len() - 1]
        );
        assert!(
            matches!(&projected[projected.len()-3],ConversationItem::ToolResult(r)
            if r.content.starts_with("[list_dir unchanged]"))
        );
        assert_eq!(chat.items().await.unwrap(), raw);
    }

    #[test]
    fn compact_and_rewind_preserve_creation_source_and_manual_rename_without_overwriting_title() {
        let source_meta = ConversationItem::SessionMeta(protocol::SessionMetaItem {
            title: None,
            manual: false,
            creation_source: Some(protocol::SessionCreationSource::Interactive),
        });
        let rename_meta = ConversationItem::SessionMeta(protocol::SessionMetaItem {
            title: Some("Manual title".into()),
            manual: true,
            creation_source: None,
        });
        let later_source_only = ConversationItem::SessionMeta(protocol::SessionMetaItem {
            title: None,
            manual: false,
            creation_source: Some(protocol::SessionCreationSource::Interactive),
        });

        let archive = vec![
            ConversationItem::system("sys"),
            source_meta.clone(),
            ConversationItem::user("u1"),
            ConversationItem::assistant("a1", Vec::new()),
            rename_meta.clone(),
        ];
        let live = vec![
            ConversationItem::system("sys"),
            source_meta.clone(),
            rename_meta.clone(),
            later_source_only.clone(),
            ConversationItem::user("u2"),
            ConversationItem::assistant("a2", Vec::new()),
        ];

        let assembled = vec![
            ConversationItem::system("sys"),
            ConversationItem::user("summary"),
            ConversationItem::user("u2"),
            ConversationItem::assistant("a2", Vec::new()),
        ];
        let compacted = overlay_live_envelope(assembled, &live);
        let metas: Vec<_> = compacted
            .iter()
            .filter_map(|item| match item {
                ConversationItem::SessionMeta(meta) => Some(meta.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            metas.iter().filter_map(|m| m.creation_source).next_back(),
            Some(protocol::SessionCreationSource::Interactive)
        );
        assert_eq!(
            metas
                .iter()
                .filter(|m| !m.is_creation_source_only())
                .filter_map(|m| m.title.clone())
                .next_back()
                .as_deref(),
            Some("Manual title")
        );

        let rewound = overlay_live_envelope(merge_rewind_history(&archive, &compacted), &compacted);
        let rw_metas: Vec<_> = rewound
            .iter()
            .filter_map(|item| match item {
                ConversationItem::SessionMeta(meta) => Some(meta.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            rw_metas
                .iter()
                .filter_map(|m| m.creation_source)
                .next_back(),
            Some(protocol::SessionCreationSource::Interactive)
        );
        assert_eq!(
            rw_metas
                .iter()
                .filter(|m| !m.is_creation_source_only())
                .filter_map(|m| m.title.clone())
                .next_back()
                .as_deref(),
            Some("Manual title")
        );
    }

    fn tool_pair(id: &str, out: impl AsRef<str>) -> (ConversationItem, ConversationItem) {
        (
            ConversationItem::assistant(
                "",
                vec![ToolCall {
                    id: id.into(),
                    name: "bash".into(),
                    arguments: "{}".into(),
                }],
            ),
            ConversationItem::tool_result(id, out.as_ref()),
        )
    }

    #[test]
    fn compactable_table() {
        assert!(!is_compactable(&[]));
        assert!(!is_compactable(&[ConversationItem::system("sys")]));
        assert!(!is_compactable(&[
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
        ]));
        let (asst, tool) = tool_pair("c", "out");
        assert!(is_compactable(&[
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            asst.clone(),
            tool.clone(),
        ]));
        assert!(is_compactable(&[
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            ConversationItem::assistant("a1", vec![]),
            ConversationItem::indexed_user("u2", 2),
            asst,
            tool,
        ]));
        assert!(!is_compactable(&[
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u2", 2),
            ConversationItem::system_reminder("old summary"),
        ]));
        assert!(is_compactable(&[
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u2", 2),
            ConversationItem::system_reminder("old summary"),
            ConversationItem::indexed_user("u3", 3),
            ConversationItem::assistant("a3", vec![]),
        ]));
    }

    #[test]
    fn assemble_keeps_last_user_and_budgeted_working_tail() {
        let (a1, t1) = tool_pair("1", "out1");
        let (a2, t2) = tool_pair("2", "out2");
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            a1,
            t1,
            ConversationItem::indexed_user("u2", 2),
            a2.clone(),
            t2.clone(),
        ];
        let out = assemble_compacted_history(&items, "did work").unwrap();
        assert!(matches!(&out[0], ConversationItem::System(s) if s.content == "sys"));
        assert!(matches!(
            &out[1],
            ConversationItem::User(u) if u.content == "u2" && u.prompt_index == Some(2)
        ));
        assert_eq!(out[2], a2);
        assert_eq!(out[3], t2);
        assert!(matches!(
            &out[4],
            ConversationItem::SystemReminder(r)
                if r.content.starts_with(CONTINUATION_PREFIX) && r.content.ends_with("did work")
        ));
        assert!(!out
            .iter()
            .any(|i| matches!(i, ConversationItem::User(u) if u.content == "u1")));
        assert!(!out.iter().any(|i| matches!(
            i,
            ConversationItem::ToolResult(t) if t.tool_call_id == "1"
        )));
    }

    #[test]
    fn assemble_drops_working_tail_over_token_budget() {
        let (asst, tool) = tool_pair("big", "x".repeat(70_000));
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            asst,
            tool,
        ];
        let out = assemble_compacted_history_with(
            &items,
            "sum",
            CompactAssembleOptions {
                tail_token_budget: 16_000,
                extra_reminders: Vec::new(),
            },
        )
        .unwrap();
        assert!(matches!(&out[0], ConversationItem::System(_)));
        assert!(matches!(&out[1], ConversationItem::User(_)));
        assert!(matches!(&out[2], ConversationItem::SystemReminder(_)));
        assert!(!out
            .iter()
            .any(|i| matches!(i, ConversationItem::ToolResult(_))));
        assert!(!out
            .iter()
            .any(|i| matches!(i, ConversationItem::Assistant(_))));
    }

    #[test]
    fn assemble_does_not_start_working_tail_on_orphaned_tool_result() {
        let asst = ConversationItem::assistant(
            "",
            vec![ToolCall {
                id: "call".into(),
                name: "bash".into(),
                arguments: "{}".into(),
            }],
        );
        let huge = ConversationItem::tool_result("call", "y".repeat(70_000));
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            asst,
            huge,
        ];
        let out = assemble_compacted_history_with(
            &items,
            "sum",
            CompactAssembleOptions {
                tail_token_budget: 100,
                extra_reminders: Vec::new(),
            },
        )
        .unwrap();
        assert!(!out
            .iter()
            .any(|i| matches!(i, ConversationItem::ToolResult(_))));
        assert!(!out
            .iter()
            .any(|i| matches!(i, ConversationItem::Assistant(_))));
    }

    #[test]
    fn assemble_skips_old_reminders_in_working_tail() {
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            ConversationItem::system_reminder("old discovery"),
            ConversationItem::assistant("a1", vec![]),
        ];
        let out = assemble_compacted_history(&items, "sum").unwrap();
        assert!(matches!(&out[1], ConversationItem::User(_)));
        assert!(matches!(&out[2], ConversationItem::Assistant(a) if a.content == "a1"));
        assert!(matches!(
            &out[3],
            ConversationItem::SystemReminder(r) if r.content.starts_with(CONTINUATION_PREFIX)
        ));
        assert!(!out.iter().any(|i| matches!(
            i,
            ConversationItem::SystemReminder(r) if r.content == "old discovery"
        )));
    }

    #[test]
    fn assemble_appends_extra_reminders_after_summary() {
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            ConversationItem::assistant("a1", vec![]),
        ];
        let out = assemble_compacted_history_with(
            &items,
            "sum",
            CompactAssembleOptions {
                tail_token_budget: 16_000,
                extra_reminders: vec!["AGENTS.md body".into(), "task b-1 running".into()],
            },
        )
        .unwrap();
        let reminders: Vec<&str> = out
            .iter()
            .filter_map(|i| match i {
                ConversationItem::SystemReminder(r) => Some(r.content.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(reminders.len(), 3);
        assert!(reminders[0].starts_with(CONTINUATION_PREFIX));
        assert_eq!(reminders[1], "AGENTS.md body");
        assert_eq!(reminders[2], "task b-1 running");
    }

    #[test]
    fn environment_prefix_is_not_a_real_user_turn() {
        let env = ConversationItem::user(format!(
            "{}<cwd>/repo</cwd>{}",
            protocol::ENVIRONMENT_CONTEXT_OPEN_TAG,
            protocol::ENVIRONMENT_CONTEXT_CLOSE_TAG
        ));
        assert!(!is_compactable(&[
            ConversationItem::system("sys"),
            env.clone(),
        ]));
        assert!(!is_compactable(&[
            ConversationItem::system("sys"),
            env.clone(),
            ConversationItem::indexed_user("u1", 1),
        ]));
        assert_eq!(
            last_user_index(&[
                ConversationItem::system("sys"),
                env,
                ConversationItem::indexed_user("u1", 1),
            ]),
            Some(2)
        );
    }

    #[test]
    fn last_user_index_skips_explicit_interjection_but_keeps_legacy_user() {
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("open", 1),
            ConversationItem::assistant("work", vec![]),
            ConversationItem::system_reminder(
                "The user sent a message while you were working:\n\nMake sure to complete any unfinished tasks from previous turns.",
            ),
            ConversationItem::interjection_user("steer"), // prompt_index None, interjection true
        ];
        assert_eq!(last_user_index(&items), Some(1));
        let out = assemble_compacted_history(&items, "sum").unwrap();
        assert!(matches!(&out[1], ConversationItem::User(u) if u.content == "open"));
        assert!(out
            .iter()
            .any(|i| matches!(i, ConversationItem::User(u) if u.content == "steer")));
        assert!(out.iter().any(|i| matches!(
            i,
            ConversationItem::SystemReminder(r)
                if r.content.starts_with("The user sent a message while you were working:")
        )));

        let legacy = vec![
            ConversationItem::system("sys"),
            ConversationItem::user("u1"),
            ConversationItem::assistant("a1", vec![]),
            ConversationItem::user("u2"),
            ConversationItem::assistant("a2", vec![]),
            ConversationItem::system_reminder(
                "The user sent a message while you were working:\n\nMake sure to complete any unfinished tasks from previous turns.",
            ),
            ConversationItem::interjection_user("steer"),
        ];
        assert_eq!(last_user_index(&legacy), Some(3));
        let out = assemble_compacted_history(&legacy, "sum").unwrap();
        assert!(matches!(
            &out[1],
            ConversationItem::User(u)
                if u.content == "u2" && !u.interjection && u.prompt_index.is_none()
        ));
        assert!(out
            .iter()
            .any(|i| matches!(i, ConversationItem::User(u) if u.content == "steer")));
        assert!(out.iter().any(|i| matches!(
            i,
            ConversationItem::SystemReminder(r)
                if r.content.starts_with("The user sent a message while you were working:")
        )));
    }

    fn jsonl_items(jsonl: &str) -> Vec<ConversationItem> {
        jsonl
            .lines()
            .filter(|line| !line.is_empty() && !line.starts_with(r#"{"schema_version""#))
            .map(|line| serde_json::from_str(line).expect("jsonl item"))
            .collect()
    }

    #[test]
    fn last_user_index_keeps_unindexed_user_loaded_from_schema_v1_and_v2_jsonl() {
        let reminder = ConversationItem::system_reminder(
            "The user sent a message while you were working:\n\nMake sure to complete any unfinished tasks from previous turns.",
        );
        let body = [
            serde_json::to_string(&ConversationItem::system("sys")).unwrap(),
            r#"{"type":"user","content":"legacy-open"}"#.to_string(),
            serde_json::to_string(&ConversationItem::assistant("work", vec![])).unwrap(),
            serde_json::to_string(&reminder).unwrap(),
            serde_json::to_string(&ConversationItem::interjection_user("steer")).unwrap(),
        ]
        .join("\n");
        let v1_headerless = format!("{body}\n");
        let v1_header = format!("{{\"schema_version\":1}}\n{body}\n");
        let v2_header = format!("{{\"schema_version\":2}}\n{body}\n");
        for jsonl in [v1_headerless, v1_header, v2_header] {
            let items = jsonl_items(&jsonl);
            assert_eq!(last_user_index(&items), Some(1), "{jsonl}");
            let out = assemble_compacted_history(&items, "sum").unwrap();
            assert!(
                matches!(
                    &out[1],
                    ConversationItem::User(user)
                        if user.content == "legacy-open"
                            && !user.interjection
                            && user.prompt_index.is_none()
                ),
                "unindexed JSONL user must remain the compact anchor: {out:?}"
            );
            assert!(out.iter().any(
                |item| matches!(item, ConversationItem::User(user) if user.content == "steer")
            ));
            assert!(out.iter().any(|item| matches!(
                item,
                ConversationItem::SystemReminder(r)
                    if r.content.starts_with("The user sent a message while you were working:")
            )));
        }
    }

    #[test]
    fn assemble_without_user_is_system_plus_reminder() {
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::assistant("orphan", vec![]),
        ];
        let out = assemble_compacted_history(&items, "sum").unwrap();
        assert_eq!(out.len(), 2);
        assert!(matches!(&out[0], ConversationItem::System(_)));
        assert!(matches!(&out[1], ConversationItem::SystemReminder(_)));
    }

    #[test]
    fn assemble_rejects_missing_system() {
        let items = vec![
            ConversationItem::user("u"),
            ConversationItem::assistant("a", vec![]),
        ];
        assert_eq!(
            assemble_compacted_history(&items, "sum"),
            Err(CompactAssembleError::MissingSystem)
        );
    }

    #[test]
    fn earlier_reasoning_is_dropped_and_last_turn_reasoning_stays_in_tail() {
        let earlier = ConversationItem::Reasoning(protocol::ReasoningItem {
            scope: protocol::ProviderScope::new(
                protocol::ApiBackend::Messages,
                "anthropic",
                "claude-test",
            ),
            text: Some("old think".into()),
            encrypted: Some("secret-enc".into()),
            id: None,
            raw: None,
            duration_ms: None,
        });
        let latest = ConversationItem::Reasoning(protocol::ReasoningItem {
            scope: protocol::ProviderScope::new(
                protocol::ApiBackend::Messages,
                "anthropic",
                "claude-test",
            ),
            text: Some("latest think".into()),
            encrypted: None,
            id: None,
            raw: None,
            duration_ms: None,
        });
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            earlier,
            ConversationItem::assistant("a1", vec![]),
            ConversationItem::indexed_user("u2", 2),
            latest,
            ConversationItem::assistant("a2", vec![]),
        ];
        assert!(is_compactable(&items));
        let out = assemble_compacted_history(&items, "sum").unwrap();
        assert!(!out.iter().any(|i| matches!(
            i,
            ConversationItem::Reasoning(r) if r.text.as_deref() == Some("old think")
        )));
        assert!(out.iter().any(|i| matches!(
            i,
            ConversationItem::Reasoning(r) if r.text.as_deref() == Some("latest think")
        )));
        assert!(matches!(&out[1], ConversationItem::User(u) if u.content == "u2"));
        assert!(!out.iter().any(|i| matches!(
            i,
            ConversationItem::Assistant(a) if a.content == "a1"
        )));
    }

    #[test]
    fn merge_rewind_history_first_compact_keeps_live() {
        let live = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            ConversationItem::assistant("a1", vec![]),
            ConversationItem::indexed_user("u2", 2),
            ConversationItem::assistant("a2", vec![]),
        ];
        assert_eq!(merge_rewind_history(&[], &live), live);
    }

    #[test]
    fn merge_rewind_history_appends_users_after_compact_skeleton() {
        let archive = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            ConversationItem::assistant("a1", vec![]),
            ConversationItem::indexed_user("u2", 2),
            ConversationItem::assistant("a2", vec![]),
            ConversationItem::indexed_user("u3", 3),
            ConversationItem::assistant("a3", vec![]),
        ];
        let live = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u3", 3),
            ConversationItem::system_reminder(format!("{CONTINUATION_PREFIX}sum")),
            ConversationItem::indexed_user("u4", 4),
            ConversationItem::assistant("a4", vec![]),
        ];
        let merged = merge_rewind_history(&archive, &live);
        let users: Vec<_> = merged
            .iter()
            .filter_map(|item| match item {
                ConversationItem::User(user) if !item.is_environment_context() => {
                    Some(user.content.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(users, ["u1", "u2", "u3", "u4"]);
        assert!(merged
            .iter()
            .any(|item| matches!(item, ConversationItem::Assistant(a) if a.content == "a1")));
        assert!(merged
            .iter()
            .any(|item| matches!(item, ConversationItem::Assistant(a) if a.content == "a4")));
        assert!(!merged.iter().any(|item| matches!(
            item,
            ConversationItem::SystemReminder(r) if r.content.starts_with(CONTINUATION_PREFIX)
        )));
    }

    #[test]
    fn merge_rewind_history_without_new_users_keeps_archive() {
        let archive = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            ConversationItem::indexed_user("u2", 2),
        ];
        let live = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u2", 2),
            ConversationItem::system_reminder(format!("{CONTINUATION_PREFIX}sum")),
        ];
        let merged = merge_rewind_history(&archive, &live);
        let users: Vec<_> = merged.iter().filter_map(rewind_user_index).collect();
        assert_eq!(users, [1, 2]);
    }

    #[test]
    fn merge_rewind_history_appends_same_prompt_tool_tail() {
        let (old_asst, old_tool) = tool_pair("old", "first compact");
        let (new_asst, new_tool) = tool_pair("new", "second compact");
        let archive = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            ConversationItem::assistant("a1", vec![]),
            ConversationItem::indexed_user("u2", 2),
            old_asst.clone(),
            old_tool.clone(),
        ];
        let live = vec![
            ConversationItem::system("sys-new"),
            ConversationItem::indexed_user("u2", 2),
            ConversationItem::system_reminder(format!("{CONTINUATION_PREFIX}sum")),
            new_asst.clone(),
            new_tool.clone(),
        ];
        let merged = merge_rewind_history(&archive, &live);
        assert!(merged
            .iter()
            .any(|item| matches!(item, ConversationItem::Assistant(a) if a.content == "a1")));
        assert_eq!(
            merged
                .iter()
                .filter(|item| matches!(item, ConversationItem::ToolResult(_)))
                .count(),
            2
        );
        assert!(merged.iter().any(|item| item == &old_tool));
        assert!(merged.iter().any(|item| item == &new_tool));
        assert!(!merged.iter().any(|item| matches!(
            item,
            ConversationItem::SystemReminder(r) if r.content.starts_with(CONTINUATION_PREFIX)
        )));
    }

    #[test]
    fn merge_rewind_history_overlaps_working_tail_suffix_without_duplicates() {
        let (old_asst, old_tool) = tool_pair("old", "dropped prefix");
        let (kept_asst, kept_tool) = tool_pair("kept", "working suffix");
        let (new_asst, new_tool) = tool_pair("new", "after compact");
        let archive = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            ConversationItem::assistant("a1", vec![]),
            ConversationItem::indexed_user("u2", 2),
            old_asst.clone(),
            old_tool.clone(),
            kept_asst.clone(),
            kept_tool.clone(),
        ];
        let live = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u2", 2),
            ConversationItem::system_reminder(format!("{CONTINUATION_PREFIX}sum")),
            kept_asst.clone(),
            kept_tool.clone(),
            new_asst.clone(),
            new_tool.clone(),
            ConversationItem::indexed_user("u3", 3),
            ConversationItem::assistant("a3", vec![]),
        ];
        let merged = merge_rewind_history(&archive, &live);
        assert_eq!(
            tool_result_ids(&merged),
            ["old", "kept", "new"],
            "working-tail suffix must not duplicate kept tool results"
        );
        let cut = merged
            .iter()
            .position(|item| rewind_user_index(item) == Some(3))
            .unwrap();
        assert_eq!(tool_result_ids(&merged[..cut]), ["old", "kept", "new"]);
        assert!(merged.iter().any(|item| item == &old_tool));
        assert!(merged.iter().any(|item| item == &kept_tool));
        assert!(merged.iter().any(|item| item == &new_tool));

        let suffix_only = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u2", 2),
            kept_asst,
            kept_tool.clone(),
        ];
        let kept_archive = merge_rewind_history(&archive, &suffix_only);
        assert_eq!(tool_result_ids(&kept_archive), ["old", "kept"]);
    }

    fn tool_result_ids(items: &[ConversationItem]) -> Vec<&str> {
        items
            .iter()
            .filter_map(|item| match item {
                ConversationItem::ToolResult(result) => Some(result.tool_call_id.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn overlay_live_envelope_replaces_system_env_and_session_meta() {
        let env_old = ConversationItem::user(format!(
            "{}<cwd>/old</cwd>{}",
            protocol::ENVIRONMENT_CONTEXT_OPEN_TAG,
            protocol::ENVIRONMENT_CONTEXT_CLOSE_TAG
        ));
        let env_new = ConversationItem::user(format!(
            "{}<cwd>/new</cwd>{}",
            protocol::ENVIRONMENT_CONTEXT_OPEN_TAG,
            protocol::ENVIRONMENT_CONTEXT_CLOSE_TAG
        ));
        let archive = vec![
            ConversationItem::system("sys-old"),
            env_old,
            ConversationItem::SessionMeta(protocol::SessionMetaItem {
                title: Some("old title".into()),
                manual: true,
                creation_source: None,
            }),
            ConversationItem::indexed_user("u1", 1),
            ConversationItem::indexed_user("u2", 2),
        ];
        let live = vec![
            ConversationItem::system("sys-new"),
            env_new.clone(),
            ConversationItem::SessionMeta(protocol::SessionMetaItem {
                title: Some("renamed".into()),
                manual: true,
                creation_source: None,
            }),
            ConversationItem::indexed_user("u2", 2),
            ConversationItem::system_reminder(format!("{CONTINUATION_PREFIX}sum")),
        ];
        let out = overlay_live_envelope(merge_rewind_history(&archive, &live), &live);
        assert!(matches!(&out[0], ConversationItem::System(s) if s.content == "sys-new"));
        assert!(out[1].is_environment_context());
        assert!(matches!(
            &out[1],
            ConversationItem::User(u) if u.content.contains("/new")
        ));
        assert!(matches!(
            &out[2],
            ConversationItem::SessionMeta(m) if m.title.as_deref() == Some("renamed")
        ));
        assert!(!out.iter().any(|item| matches!(
            item,
            ConversationItem::System(s) if s.content == "sys-old"
        )));
        assert!(!out.iter().any(|item| matches!(
            item,
            ConversationItem::SessionMeta(m) if m.title.as_deref() == Some("old title")
        )));
        let users: Vec<_> = out.iter().filter_map(rewind_user_index).collect();
        assert_eq!(users, [1, 2]);
    }

    #[test]
    fn drop_working_tail_keeps_continuation_and_user() {
        let (asst, tool) = tool_pair("t1", "out");
        let env = ConversationItem::user(format!(
            "{}<cwd>/repo</cwd>{}",
            protocol::ENVIRONMENT_CONTEXT_OPEN_TAG,
            protocol::ENVIRONMENT_CONTEXT_CLOSE_TAG
        ));
        let items = vec![
            ConversationItem::system("sys"),
            env.clone(),
            ConversationItem::indexed_user("u2", 2),
            asst,
            tool,
            ConversationItem::system_reminder("old discovery"),
            ConversationItem::system_reminder(format!("{CONTINUATION_PREFIX}did work")),
            ConversationItem::system_reminder("AGENTS.md body"),
        ];
        let out = drop_working_tail(items);
        assert!(matches!(&out[0], ConversationItem::System(s) if s.content == "sys"));
        assert_eq!(out[1], env);
        assert!(matches!(
            &out[2],
            ConversationItem::User(u) if u.content == "u2" && u.prompt_index == Some(2)
        ));
        assert!(matches!(
            &out[3],
            ConversationItem::SystemReminder(r) if r.content == "old discovery"
        ));
        assert!(matches!(
            &out[4],
            ConversationItem::SystemReminder(r)
                if r.content.starts_with(CONTINUATION_PREFIX) && r.content.ends_with("did work")
        ));
        assert!(matches!(
            &out[5],
            ConversationItem::SystemReminder(r) if r.content == "AGENTS.md body"
        ));
        assert_eq!(out.len(), 6);
        assert!(!out
            .iter()
            .any(|i| matches!(i, ConversationItem::Assistant(_))));
        assert!(!out
            .iter()
            .any(|i| matches!(i, ConversationItem::ToolResult(_))));
    }

    #[test]
    fn drop_working_tail_without_continuation_is_unchanged() {
        let (asst, tool) = tool_pair("t1", "out");
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            asst.clone(),
            tool.clone(),
            ConversationItem::system_reminder("not a continuation"),
        ];
        assert_eq!(drop_working_tail(items.clone()), items);
    }

    #[test]
    fn drop_extra_compaction_reminders_keeps_continuation() {
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            ConversationItem::system_reminder(format!("{CONTINUATION_PREFIX}sum")),
            ConversationItem::system_reminder("AGENTS_PREFIX: body"),
            ConversationItem::system_reminder("RUNTIME_PREFIX: tasks"),
            ConversationItem::system_reminder("keep me"),
        ];
        let out = drop_extra_compaction_reminders(items, &["AGENTS_PREFIX:", "RUNTIME_PREFIX:"]);
        let reminders: Vec<&str> = out
            .iter()
            .filter_map(|i| match i {
                ConversationItem::SystemReminder(r) => Some(r.content.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(reminders.len(), 2);
        assert!(reminders[0].starts_with(CONTINUATION_PREFIX));
        assert_eq!(reminders[1], "keep me");
        assert!(matches!(&out[0], ConversationItem::System(_)));
        assert!(matches!(&out[1], ConversationItem::User(_)));
    }

    #[test]
    fn fit_conversation_to_budget_keeps_system_and_recent_turns() {
        let sys = ConversationItem::system("sys");
        let recent_user = ConversationItem::indexed_user("recent question", 2);
        let recent_asst = ConversationItem::assistant("recent answer", vec![]);
        let items = vec![
            sys.clone(),
            ConversationItem::indexed_user("x".repeat(800), 1),
            ConversationItem::assistant("y".repeat(800), vec![]),
            recent_user.clone(),
            recent_asst.clone(),
        ];
        let budget = [&sys, &recent_user, &recent_asst]
            .into_iter()
            .map(|item| estimate_items_tokens(std::slice::from_ref(item)))
            .sum();
        let out = fit_conversation_to_budget(items, budget);
        assert!(matches!(&out[0], ConversationItem::System(s) if s.content == "sys"));
        assert!(out.iter().any(
            |item| matches!(item, ConversationItem::User(u) if u.content == "recent question")
        ));
        assert!(out.iter().any(
            |item| matches!(item, ConversationItem::Assistant(a) if a.content == "recent answer")
        ));
        assert!(!out
            .iter()
            .any(|item| { matches!(item, ConversationItem::User(u) if u.content.len() > 100) }));
        assert!(!out.iter().any(|item| {
            matches!(item, ConversationItem::Assistant(a) if a.content.len() > 100)
        }));
    }

    #[test]
    fn compact_working_tail_never_splits_signed_thinking_from_tools() {
        for backend in [
            protocol::ApiBackend::Responses,
            protocol::ApiBackend::Messages,
            protocol::ApiBackend::ChatCompletions,
        ] {
            let thought = ConversationItem::Reasoning(protocol::ReasoningItem {
                scope: protocol::ProviderScope::new(backend, "test", "m"),
                text: Some("a".repeat(8192)),
                encrypted: Some("signature".into()),
                id: Some("rs_1".into()),
                raw: None,
                duration_ms: None,
            });
            let (call, result) = tool_pair("one", "ok");
            let (next, answer) = tool_pair("two", "next result");
            let tail = vec![thought, call, result, next.clone(), answer.clone()];
            let small = estimate_items_tokens(&tail[1..]) + 16;
            assert_eq!(
                select_working_tail(&tail, small),
                vec![next.clone(), answer.clone()]
            );
            let mut history = vec![
                ConversationItem::system("s"),
                ConversationItem::indexed_user("q", 1),
            ];
            history.extend(tail.clone());
            let skeleton = assemble_compacted_history(&history, "done").unwrap();
            let overhead =
                estimate_items_tokens(&skeleton[..2]) + item_tokens(skeleton.last().unwrap());
            let fitted = fit_skeleton_working_tail(skeleton, small + overhead);
            assert_eq!(&fitted[2..fitted.len() - 1], &[next, answer]);
            assert!(select_working_tail(&tail[..3], small).is_empty());
            assert_eq!(select_working_tail(&tail, 16_000), tail);
        }
    }

    #[test]
    fn compact_dense_tail_price_does_not_change_ordinary_ledger_or_text() {
        let (call, result) = tool_pair("read", "12345678 ".repeat(1400));
        assert_eq!(item_tokens(&result), 3150);
        assert_eq!(working_bytes(&result), 50400);
        let tagged = format!("{}验收代码 = V77，超时 37 秒", "12345678 ".repeat(1400));
        assert_eq!(crate::usage::dense_tool_bytes(&tagged), tagged.len());
        let (_, plain) = tool_pair("read", "a".repeat(12600));
        assert_eq!(working_bytes(&plain), 12600);
        let tail = vec![call.clone(), result.clone(), call.clone(), result.clone()];
        assert_eq!(select_working_tail(&tail, 16_000), vec![call, result]);
    }

    #[test]
    fn both_working_tail_cuts_keep_only_whole_tool_groups() {
        let (large, first) = tool_pair("a", "a result");
        let ConversationItem::Assistant(mut large) = large else {
            unreachable!()
        };
        large.content = "progress".repeat(1024);
        let (second, last) = tool_pair("b", "b result");
        let (later, result) = tool_pair("b", "later result");
        let mut group = vec![ConversationItem::Assistant(large), second, first, last];
        let complete = group.clone();
        let later = vec![later, result];
        for expected in [vec![], later.clone()] {
            group.truncate(complete.len());
            group.extend_from_slice(&expected);
            let tail_budget = estimate_items_tokens(&group[1..]) + 16;
            assert_eq!(select_working_tail(&group, tail_budget), expected);
            let mut history = vec![
                ConversationItem::system("sys"),
                ConversationItem::indexed_user("ask", 1),
            ];
            history.extend(group.clone());
            let skeleton = assemble_compacted_history(&history, "summary").unwrap();
            let protected =
                estimate_items_tokens(&skeleton[..2]) + item_tokens(skeleton.last().unwrap());
            let fitted = fit_skeleton_working_tail(skeleton, protected + tail_budget);
            assert_eq!(&fitted[2..fitted.len() - 1], expected.as_slice());
        }
        assert_eq!(select_working_tail(&complete, u64::MAX), complete);
    }

    #[test]
    fn an_orphan_cannot_borrow_a_later_call_with_the_same_provider_id() {
        let (call, result) = tool_pair("same", "real");
        let orphan = ConversationItem::tool_result("same", "orphan");
        let notice = ConversationItem::TurnAborted(protocol::TurnAbortedItem {
            reason: "cancelled".into(),
        });
        let rows = [notice.clone(), orphan, call.clone(), result.clone()];
        assert_eq!(select_working_tail(&rows, u64::MAX), [notice, call, result]);
    }

    #[test]
    fn stored_tool_preview_replays_only_the_verified_full_result() {
        use crate::history_items::HistoryItems;
        let (call, result) = tool_pair("a", "数字".repeat(1024));
        let history = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("ask", 1),
            call,
            result,
        ];
        let skeleton = assemble_compacted_history(&history, "summary").unwrap();
        let fitted = fit_skeleton_working_tail(skeleton, 120);
        assert_eq!(fitted.len(), 5);
        assert!(estimate_items_tokens(&fitted) <= 120);
        assert!(
            matches!(&fitted[3], ConversationItem::ToolResult(r) if r.content.contains("[... truncated "))
        );
        assert!(same_retained_item(&history, 3, &fitted, 3));
        assert_eq!(merge_rewind_history(&history, &fitted), history);

        for edit in ["text", "count", "status", "args", "marker"] {
            let mut changed = fitted.clone();
            let ConversationItem::ToolResult(r) = &mut changed[3] else {
                unreachable!()
            };
            match edit {
                "text" => r.content.insert(0, 'x'),
                "count" => r.content = r.content.replace("truncated ", "truncated 0"),
                "status" => r.ok = Some(false),
                "args" => {
                    let ConversationItem::Assistant(a) = &mut changed[2] else {
                        unreachable!()
                    };
                    a.tool_calls[0].arguments = "changed".into();
                }
                _ => {
                    changed.pop();
                }
            }
            assert!(!same_retained_item(&history, 3, &changed, 3), "{edit}");
        }

        let mut old = HistoryItems::adopt(history.clone(), None).unwrap();
        crate::identity_batch::upgrade_legacy_observations(
            &mut old,
            "session",
            crate::IdentityWatermark::fresh(0),
        )
        .unwrap();
        let mut live = HistoryItems::adopt(fitted, None).unwrap();
        crate::actor::attach_compact_identities(&old, &mut live).unwrap();
        assert_eq!(live.tool_result_binding(3), old.tool_result_binding(3));
        let replay = old.merged_replay_bundle(&live, true).unwrap();
        assert_eq!(replay.observed_calls(), [(2, 0, 3)]);
        assert_eq!(&replay.items[..], history.as_slice());
    }

    #[test]
    fn stored_preview_preserves_images_and_charges_their_full_cost() {
        let (call, mut result) = tool_pair("a", "data".repeat(1024));
        let ConversationItem::ToolResult(r) = &mut result else {
            unreachable!()
        };
        r.images.push(protocol::ImageRef::path("placeholder.png"));
        let history = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("ask", 1),
            call,
            result,
        ];
        let skeleton = assemble_compacted_history(&history, "summary").unwrap();
        assert_eq!(fit_skeleton_working_tail(skeleton.clone(), 120).len(), 3);
        let mut fitted = fit_skeleton_working_tail(skeleton, 6120);
        assert_eq!(fitted.len(), 5);
        assert!(estimate_items_tokens(&fitted) <= 6120);
        assert!(same_retained_item(&history, 3, &fitted, 3));
        let ConversationItem::ToolResult(r) = &mut fitted[3] else {
            unreachable!()
        };
        r.images.clear();
        assert!(!same_retained_item(&history, 3, &fitted, 3));
    }

    #[test]
    fn stored_preview_never_truncates_invocations_or_read_evidence() {
        for proof in [false, true] {
            let (mut call, mut result) = tool_pair("a", "data".repeat(1024));
            if proof {
                let ConversationItem::ToolResult(r) = &mut result else {
                    unreachable!()
                };
                r.display = Some(serde_json::json!({"file_read_evidence": {}}));
            } else {
                let ConversationItem::Assistant(a) = &mut call else {
                    unreachable!()
                };
                a.tool_calls[0].arguments = "z".repeat(2048);
            }
            let history = vec![
                ConversationItem::system("sys"),
                ConversationItem::indexed_user("ask", 1),
                call,
                result,
            ];
            let skeleton = assemble_compacted_history(&history, "summary").unwrap();
            assert_eq!(fit_skeleton_working_tail(skeleton, 120).len(), 3);
            assert!(fit_conversation_to_budget(history, 120).iter().any(|row|
                matches!(row, ConversationItem::ToolResult(r) if r.content.contains("[... truncated "))));
        }
    }

    #[test]
    fn tail_drops_tool_result_whose_call_was_cut_with_the_notice() {
        let assistant = ConversationItem::assistant(
            "",
            vec![ToolCall {
                id: "cut".into(),
                name: "bash".into(),
                arguments: "z".repeat(400),
            }],
        );
        let tool = ConversationItem::tool_result("cut", "kept-output");
        let notice = ConversationItem::AgentMessage(protocol::AgentMessageItem {
            notice_seq: 1,
            message_id: "msg-cut".into(),
            sender_session_id: "sess-agent".into(),
            sender_path: "/root/agent".into(),
            recipient_session_id: "sess-root".into(),
            recipient_path: "/root".into(),
            kind: protocol::AgentMessageKind::TurnResult,
            turn_id: Some("sub".into()),
            status: Some(protocol::AgentTurnStatus::Completed),
            body: "still here".into(),
            background_tasks: None,
            truncated: false,
        });
        let notice_tokens = estimate_items_tokens(std::slice::from_ref(&notice));
        let tool_tokens = estimate_items_tokens(std::slice::from_ref(&tool));
        let budget = notice_tokens + tool_tokens;
        let tail = select_working_tail(&[assistant.clone(), notice.clone(), tool.clone()], budget);
        assert!(tail.iter().any(|item| item == &notice));
        assert!(!tail
            .iter()
            .any(|item| matches!(item, ConversationItem::ToolResult(_))));
        let sys = ConversationItem::system("s");
        let fitted = fit_conversation_to_budget(
            vec![sys, assistant, notice.clone(), tool],
            estimate_items_tokens(&[ConversationItem::system("s")]) + budget,
        );
        assert!(fitted.iter().any(|item| item == &notice));
        assert!(!fitted
            .iter()
            .any(|item| matches!(item, ConversationItem::ToolResult(_))));
    }

    #[test]
    fn fit_does_not_start_on_orphaned_tool_result() {
        let sys = ConversationItem::system("s");
        let asst = ConversationItem::assistant(
            "",
            vec![ToolCall {
                id: "c1".into(),
                name: "bash".into(),
                arguments: "x".repeat(40),
            }],
        );
        let tool = ConversationItem::tool_result("c1", "ok");
        let user = ConversationItem::indexed_user("u", 1);
        let budget = [&sys, &tool, &user]
            .into_iter()
            .map(|item| estimate_items_tokens(std::slice::from_ref(item)))
            .sum();
        let out = fit_conversation_to_budget(vec![sys, asst, tool, user], budget);
        assert!(matches!(&out[0], ConversationItem::System(_)));
        assert!(out
            .iter()
            .any(|item| matches!(item, ConversationItem::User(u) if u.content == "u")));
        assert!(!out
            .iter()
            .any(|item| matches!(item, ConversationItem::ToolResult(_))));
        assert!(!out
            .iter()
            .any(|item| matches!(item, ConversationItem::Assistant(_))));
    }

    #[test]
    fn fit_truncates_last_turn_when_nothing_else_fits() {
        let sys = ConversationItem::system("sys");
        let (asst, tool) = tool_pair("c1", "z".repeat(40_000));
        let items = vec![
            sys.clone(),
            ConversationItem::indexed_user("old", 1),
            ConversationItem::assistant("old answer", vec![]),
            asst,
            tool,
        ];
        let out = fit_conversation_to_budget(items, 100);
        let result = out
            .iter()
            .find_map(|item| match item {
                ConversationItem::ToolResult(t) => Some(t),
                _ => None,
            })
            .expect("tool pair must still be present");
        assert!(
            result.content.contains("[... truncated ") && result.content.contains(" bytes ...]"),
            "truncated text must carry the plan marker, got {:?}",
            result.content
        );
        assert!(result.content.len() < 40_000);
        assert!(out.iter().any(|item| {
            matches!(item, ConversationItem::Assistant(a) if !a.tool_calls.is_empty())
        }));
        assert!(matches!(&out[0], ConversationItem::System(_)));
    }

    #[test]
    fn fit_truncates_last_turn_tool_call_arguments_when_nothing_else_fits() {
        let sys = ConversationItem::system("sys");
        let asst = ConversationItem::assistant(
            "",
            vec![ToolCall {
                id: "c1".into(),
                name: "write_file".into(),
                arguments: "a".repeat(40_000),
            }],
        );
        let tool = ConversationItem::tool_result("c1", "ok");
        let items = vec![
            sys.clone(),
            ConversationItem::indexed_user("old", 1),
            ConversationItem::assistant("old answer", vec![]),
            asst,
            tool,
        ];
        let budget = 100;
        let out = fit_conversation_to_budget(items, budget);
        assert!(matches!(&out[0], ConversationItem::System(_)));
        let args = out
            .iter()
            .find_map(|item| match item {
                ConversationItem::Assistant(a) => {
                    a.tool_calls.first().map(|call| call.arguments.clone())
                }
                _ => None,
            })
            .expect("assistant tool pair must still be present");
        assert!(
            args.contains("[... truncated ") && args.contains(" bytes ...]"),
            "truncated arguments must carry the plan marker, got {args:?}"
        );
        assert!(args.len() < 40_000);
        assert!(
            estimate_items_tokens(&out) <= budget,
            "fitted estimate {} exceeds budget {budget}",
            estimate_items_tokens(&out)
        );
    }

    #[test]
    fn prepare_compact_history_drops_env_meta_reasoning_and_dangling_tool_use() {
        let env = ConversationItem::user(format!(
            "{}<cwd>/repo</cwd>{}",
            protocol::ENVIRONMENT_CONTEXT_OPEN_TAG,
            protocol::ENVIRONMENT_CONTEXT_CLOSE_TAG
        ));
        let reasoning = ConversationItem::Reasoning(protocol::ReasoningItem {
            scope: protocol::ProviderScope::new(
                protocol::ApiBackend::Messages,
                "anthropic",
                "claude-test",
            ),
            text: Some("think".into()),
            encrypted: None,
            id: None,
            raw: None,
            duration_ms: None,
        });
        let (asst, tool) = tool_pair("kept", "out");
        let dangling = ConversationItem::assistant(
            "",
            vec![ToolCall {
                id: "dangling".into(),
                name: "bash".into(),
                arguments: "{}".into(),
            }],
        );
        let items = vec![
            ConversationItem::system("sys"),
            env,
            ConversationItem::SessionMeta(protocol::SessionMetaItem {
                title: Some("title".into()),
                manual: true,
                creation_source: None,
            }),
            reasoning,
            ConversationItem::indexed_user("u1", 1),
            asst.clone(),
            tool.clone(),
            dangling,
        ];
        let out = prepare_compact_history(items);
        assert!(matches!(&out[0], ConversationItem::System(s) if s.content == "sys"));
        assert!(out
            .iter()
            .any(|item| matches!(item, ConversationItem::User(u) if u.content == "u1")));
        assert_eq!(out.iter().filter(|item| *item == &asst).count(), 1);
        assert_eq!(out.iter().filter(|item| *item == &tool).count(), 1);
        assert!(!out.iter().any(|item| item.is_environment_context()));
        assert!(!out
            .iter()
            .any(|item| matches!(item, ConversationItem::SessionMeta(_))));
        assert!(!out
            .iter()
            .any(|item| matches!(item, ConversationItem::Reasoning(_))));
        assert!(!out.iter().any(|item| {
            matches!(item, ConversationItem::Assistant(a) if a.tool_calls.iter().any(|c| c.id == "dangling"))
        }));
    }

    #[test]
    fn prepare_compact_history_keeps_unpaired_tool_use_when_followed_by_user() {
        let dangling = ConversationItem::assistant(
            "working",
            vec![ToolCall {
                id: "mid".into(),
                name: "bash".into(),
                arguments: "{}".into(),
            }],
        );
        let out = prepare_compact_history(vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            dangling.clone(),
            ConversationItem::indexed_user("u2", 2),
        ]);
        assert!(
            out.iter().any(|item| {
                matches!(item, ConversationItem::Assistant(a) if a.tool_calls.iter().any(|c| c.id == "mid"))
            }),
            "compact must not drop a mid-conversation unpaired assistant; live push repairs it: {out:?}"
        );
        assert!(out
            .iter()
            .any(|item| matches!(item, ConversationItem::User(u) if u.content == "u2")));
    }

    #[test]
    fn compacted_responses_history_omits_fc_id_after_removing_reasoning() {
        let scope =
            protocol::ProviderScope::new(protocol::ApiBackend::Responses, "openai", "gpt-test");
        let (assistant, result) = tool_pair("c1|fc_abc", "ok");
        let items = prepare_compact_history(vec![
            ConversationItem::system("sys"),
            ConversationItem::user("run bash"),
            ConversationItem::Reasoning(protocol::ReasoningItem {
                scope: scope.clone(),
                text: Some("thought".into()),
                encrypted: Some("enc-1".into()),
                id: Some("rs_1".into()),
                raw: None,
                duration_ms: None,
            }),
            assistant,
            result,
        ]);
        let request = protocol::ConversationRequest::new(scope, items, vec![]);
        let body = protocol::conversation::responses::encode_responses(&request).unwrap();
        let input = body["input"].as_array().unwrap();
        assert!(!input.iter().any(|item| item["type"] == "reasoning"));
        let call = input
            .iter()
            .find(|item| item["type"] == "function_call")
            .unwrap();
        assert_eq!(call["call_id"], "c1");
        assert!(call.get("id").is_none(), "{call}");
        let output = input
            .iter()
            .find(|item| item["type"] == "function_call_output")
            .unwrap();
        assert_eq!(output["call_id"], "c1");
        assert_eq!(output["output"], "ok");
    }

    #[test]
    fn prepare_lossy_history_strips_tool_io_keeps_user_text() {
        let (asst, tool) = tool_pair("c1", "secret output");
        let backend = ConversationItem::BackendToolCall(protocol::BackendToolCallItem {
            scope: protocol::ProviderScope::new(
                protocol::ApiBackend::Responses,
                "openai",
                "gpt-test",
            ),
            id: "ws_1".into(),
            name: "web_search_call".into(),
            raw: protocol::ProviderRawItem::new(r#"{"type":"web_search_call"}"#.to_string())
                .unwrap(),
            summary: Some("searched".into()),
        });
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("please do it", 1),
            asst,
            tool,
            backend,
            ConversationItem::assistant("done", vec![]),
        ];
        let out = prepare_lossy_history(items);
        assert!(matches!(&out[0], ConversationItem::System(s) if s.content == "sys"));
        assert!(out
            .iter()
            .any(|item| matches!(item, ConversationItem::User(u) if u.content == "please do it")));
        assert!(!out
            .iter()
            .any(|item| matches!(item, ConversationItem::ToolResult(_))));
        assert!(!out
            .iter()
            .any(|item| matches!(item, ConversationItem::BackendToolCall(_))));
        let called = out
            .iter()
            .find_map(|item| match item {
                ConversationItem::Assistant(a) if a.content.contains("[Called tools:") => Some(a),
                _ => None,
            })
            .expect("assistant tool_calls should flatten into text");
        assert!(called.tool_calls.is_empty());
        assert!(called.content.contains("[Called tools: bash]"));
        assert!(out
            .iter()
            .any(|item| matches!(item, ConversationItem::Assistant(a) if a.content == "done")));
    }

    #[test]
    fn fit_skeleton_tail_preserves_last_user_and_continuation() {
        let sys = ConversationItem::system("sys");
        let env = ConversationItem::user(format!(
            "{}<cwd>/repo</cwd>{}",
            protocol::ENVIRONMENT_CONTEXT_OPEN_TAG,
            protocol::ENVIRONMENT_CONTEXT_CLOSE_TAG
        ));
        let meta = ConversationItem::SessionMeta(protocol::SessionMetaItem {
            title: Some("title".into()),
            manual: true,
            creation_source: None,
        });
        let user = ConversationItem::indexed_user("last", 2);
        let (old_asst, old_tool) = tool_pair("old", "x".repeat(800));
        let (new_asst, new_tool) = tool_pair("new", "ok");
        let continuation =
            ConversationItem::system_reminder(format!("{CONTINUATION_PREFIX}did work"));
        let extra = ConversationItem::system_reminder("AGENTS.md body");
        let kept = [
            sys.clone(),
            env.clone(),
            meta.clone(),
            user.clone(),
            new_asst.clone(),
            new_tool.clone(),
            continuation.clone(),
            extra.clone(),
        ];
        let budget = kept
            .iter()
            .map(|item| estimate_items_tokens(std::slice::from_ref(item)))
            .sum();
        let items = vec![
            sys,
            env,
            meta,
            user,
            old_asst,
            old_tool,
            new_asst.clone(),
            new_tool.clone(),
            continuation,
            extra,
        ];
        let out = fit_skeleton_working_tail(items, budget);
        assert!(out
            .iter()
            .any(|item| matches!(item, ConversationItem::User(u) if u.content == "last")));
        assert!(out.iter().any(|item| matches!(
            item,
            ConversationItem::SystemReminder(r) if r.content.starts_with(CONTINUATION_PREFIX)
        )));
        assert!(out.iter().any(|item| matches!(
            item,
            ConversationItem::SystemReminder(r) if r.content == "AGENTS.md body"
        )));
        assert!(!out.iter().any(|item| matches!(
            item,
            ConversationItem::ToolResult(t) if t.tool_call_id == "old"
        )));
        assert!(out.iter().any(|item| matches!(
            item,
            ConversationItem::ToolResult(t) if t.tool_call_id == "new"
        )));
        assert!(out
            .first()
            .is_some_and(|item| matches!(item, ConversationItem::System(_))));
        assert!(out.iter().any(|item| item.is_environment_context()));
        assert!(out
            .iter()
            .any(|item| matches!(item, ConversationItem::SessionMeta(_))));
    }

    #[test]
    fn compaction_and_merge_rewind_history_retain_background_task_notice() {
        let bg_item = ConversationItem::BackgroundTaskNotice(protocol::BackgroundTaskNoticeItem {
            notice_seq: 1,
            delivery_id: "del-1".into(),
            entries: vec![protocol::BackgroundTaskNoticeEntry {
                task_id: "t1".into(),
                status: protocol::BackgroundTaskNoticeStatus::Completed,
                exit_code: Some(0),
                signal: None,
                duration_ms: Some(100),
                label: "echo".into(),
                output_note: None,
                cleanup_unconfirmed: false,
            }],
            remaining_pending: 0,
            summary: "summary".into(),
        });
        let subagent_item = ConversationItem::AgentMessage(protocol::AgentMessageItem {
            notice_seq: 2,
            message_id: "msg-a1".into(),
            sender_session_id: "sess-a1".into(),
            sender_path: "/root/a1".into(),
            recipient_session_id: "sess-root".into(),
            recipient_path: "/root".into(),
            kind: protocol::AgentMessageKind::TurnResult,
            turn_id: Some("s1".into()),
            status: Some(protocol::AgentTurnStatus::Completed),
            body: "subagent msg".into(),
            background_tasks: None,
            truncated: false,
        });

        // 1. is_compactable: before last user is compactable, at tail is not
        let items_with_user_after = vec![
            ConversationItem::system("sys"),
            bg_item.clone(),
            ConversationItem::user("user 1"),
        ];
        assert!(is_compactable(&items_with_user_after));

        let items_at_tail = vec![
            ConversationItem::system("sys"),
            ConversationItem::user("user 1"),
            bg_item.clone(),
        ];
        assert!(!is_compactable(&items_at_tail));

        // 2. is_keepable_tail_item: BackgroundTaskNotice and AgentMessage are both keepable
        assert!(is_keepable_tail_item(&bg_item));
        assert!(is_keepable_tail_item(&subagent_item));

        // 3. skip_rewind_history_item: neither BackgroundTaskNotice nor AgentMessage is skipped
        assert!(!skip_rewind_history_item(&bg_item));
        assert!(!skip_rewind_history_item(&subagent_item));

        // 4. drop_working_tail: keeps keepable tail items between last user and continuation
        let tail_test_items = vec![
            ConversationItem::system("sys"),
            ConversationItem::user("u1"),
            bg_item.clone(),
            subagent_item.clone(),
            ConversationItem::assistant("assistant msg", vec![]),
            ConversationItem::system_reminder(format!("{CONTINUATION_PREFIX}summary")),
        ];
        let dropped = drop_working_tail(tail_test_items);
        assert!(dropped.contains(&bg_item));
        assert!(dropped.contains(&subagent_item));
        // assistant was dropped because it's not keepable in working tail between user and continuation
        assert!(!dropped
            .iter()
            .any(|i| matches!(i, ConversationItem::Assistant(_))));

        // 5. merge_rewind_history: preserves BackgroundTaskNotice in archive and live
        let archive = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            bg_item.clone(),
        ];
        let live = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            bg_item.clone(),
            subagent_item.clone(),
            ConversationItem::indexed_user("u2", 2),
        ];
        let merged = merge_rewind_history(&archive, &live);
        assert!(merged.contains(&bg_item));
        assert!(merged.contains(&subagent_item));
    }

    #[test]
    fn fit_conversation_and_tail_truncate_oversized_agent_message() {
        let big_body = "agent-line-".repeat(6_000); // ~66 KiB
        let big_msg = ConversationItem::AgentMessage(protocol::AgentMessageItem {
            notice_seq: 1,
            message_id: "msg-big".into(),
            sender_session_id: "sess-child".into(),
            sender_path: "/root/worker".into(),
            recipient_session_id: "sess-root".into(),
            recipient_path: "/root".into(),
            kind: AgentMessageKind::TurnResult,
            turn_id: Some("turn-1".into()),
            status: Some(protocol::AgentTurnStatus::Completed),
            body: big_body,
            background_tasks: None,
            truncated: false,
        });
        let bg_notice =
            ConversationItem::BackgroundTaskNotice(protocol::BackgroundTaskNoticeItem {
                notice_seq: 2,
                delivery_id: "del-big".into(),
                entries: vec![],
                remaining_pending: 0,
                summary: "bg-summary-".repeat(2_000),
            });

        let small_budget = 600;
        let fitted = fit_conversation_to_budget(
            vec![
                ConversationItem::system("sys"),
                ConversationItem::indexed_user("u1", 1),
                big_msg.clone(),
            ],
            small_budget,
        );
        let fitted_agent = fitted
            .iter()
            .find_map(|item| match item {
                ConversationItem::AgentMessage(m) => Some(m),
                _ => None,
            })
            .expect("agent message retained within tail");
        assert!(
            fitted_agent.truncated,
            "oversized AgentMessage must mark truncated = true"
        );
        assert!(
            estimate_items_tokens(std::slice::from_ref(&ConversationItem::AgentMessage(
                fitted_agent.clone()
            ))) <= small_budget,
            "truncated AgentMessage must fit within token budget"
        );
        assert!(
            estimate_items_tokens(&fitted) <= small_budget,
            "total fitted history {} exceeds budget {}",
            estimate_items_tokens(&fitted),
            small_budget
        );

        let fitted_bg = fit_conversation_to_budget(
            vec![
                ConversationItem::system("sys"),
                ConversationItem::indexed_user("u1", 1),
                bg_notice,
            ],
            small_budget,
        );
        assert!(
            estimate_items_tokens(&fitted_bg) <= small_budget,
            "fitted BackgroundTaskNotice {} exceeds budget {}",
            estimate_items_tokens(&fitted_bg),
            small_budget
        );

        let skeleton_out = fit_skeleton_working_tail(
            vec![
                ConversationItem::system("sys"),
                ConversationItem::indexed_user("u1", 1),
                big_msg,
                ConversationItem::system_reminder(format!("{CONTINUATION_PREFIX}summary")),
            ],
            small_budget,
        );
        let skel_agent = skeleton_out
            .iter()
            .find_map(|item| match item {
                ConversationItem::AgentMessage(m) => Some(m),
                _ => None,
            })
            .expect("agent message present in skeleton working tail");
        assert!(skel_agent.truncated);
        assert!(
            estimate_items_tokens(&skeleton_out) <= small_budget,
            "skeleton working tail {} exceeds budget {}",
            estimate_items_tokens(&skeleton_out),
            small_budget
        );
    }
}
