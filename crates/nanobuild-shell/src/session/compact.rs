use nanobuild_chat::{split_for_compact, ChatError};
use nanobuild_types::{ConversationItem, ConversationRequest};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::turn::{drain_sample, CurrentRequestGuard, SampleOut};
use super::{TurnCtx, TurnOutcome};

pub const COMPACT_KEEP_USER_TURNS: usize = 2;
pub const COMPACT_ITEM_CHARS: usize = 2000;
pub const COMPACT_PREFIX_CHARS: usize = 80_000;
pub const COMPACT_STUB: &str = "Earlier turns were dropped after a context overflow.";

const COMPACT_SUMMARIZER: &str = "Summarize the dropped conversation for a coding assistant. Keep file paths, decisions, and unfinished work. Be concise.";

pub(crate) enum CompactOutcome {
    Compacted,
    NothingToCompact,
    Cancelled,
}

pub async fn compact_chat(
    ctx: &TurnCtx,
    cancel: &CancellationToken,
) -> Result<CompactOutcome, ChatError> {
    let items = ctx.chat.items().await?;
    let split = match split_for_compact(&items, COMPACT_KEEP_USER_TURNS) {
        Some(split) => split,
        None => return Ok(CompactOutcome::NothingToCompact),
    };
    if cancel.is_cancelled() {
        return Ok(CompactOutcome::Cancelled);
    }
    let prefix_text = format_prefix(&split.prefix);
    let request = ConversationRequest {
        items: vec![
            ConversationItem::system(COMPACT_SUMMARIZER),
            ConversationItem::user(prefix_text),
        ],
        tools: vec![],
        model: ctx.model.clone(),
    };
    let request_id = uuid::Uuid::now_v7().to_string();
    let _current = CurrentRequestGuard::set(ctx.current_request_id.clone(), request_id.clone());
    ctx.sampler.submit(request_id.clone(), request);
    // Compact sampling reuses drain_sample / SharedSamplerEvents, not the session UI.
    let (quiet_events, _quiet_rx) = mpsc::unbounded_channel();
    let summary = match drain_sample(
        ctx.sampler.clone(),
        ctx.sampler_events.clone(),
        &quiet_events,
        cancel,
        &request_id,
    )
    .await
    {
        SampleOut::Response(response) => {
            if response.content.is_empty() {
                COMPACT_STUB.to_string()
            } else {
                response.content
            }
        }
        SampleOut::Outcome(TurnOutcome::Cancelled) => {
            return Ok(CompactOutcome::Cancelled);
        }
        SampleOut::ContextOverflow { .. } | SampleOut::Outcome(_) => COMPACT_STUB.to_string(),
    };
    drop(_current);

    if cancel.is_cancelled() {
        return Ok(CompactOutcome::Cancelled);
    }

    let mut new_items = Vec::with_capacity(2 + split.tail.len());
    new_items.push(split.system);
    new_items.push(ConversationItem::system_reminder(summary));
    new_items.extend(split.tail);
    ctx.chat.replace_items(new_items).await?;
    Ok(CompactOutcome::Compacted)
}

fn format_prefix(prefix: &[ConversationItem]) -> String {
    let mut out = String::new();
    for item in prefix {
        let piece = truncate_chars(&format_item(item), COMPACT_ITEM_CHARS);
        if out.is_empty() {
            out = truncate_chars(&piece, COMPACT_PREFIX_CHARS);
            continue;
        }
        let used = out.chars().count();
        if used + 1 >= COMPACT_PREFIX_CHARS {
            break;
        }
        let remaining = COMPACT_PREFIX_CHARS - used - 1;
        out.push('\n');
        out.push_str(&truncate_chars(&piece, remaining));
        if out.chars().count() >= COMPACT_PREFIX_CHARS {
            break;
        }
    }
    out
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        s.chars().take(max).collect()
    }
}

fn format_item(item: &ConversationItem) -> String {
    match item {
        ConversationItem::System(s) => format!("System: {}", s.content),
        ConversationItem::User(u) => format!("User: {}", u.content),
        ConversationItem::Assistant(a) => {
            let mut text = format!("Assistant: {}", a.content);
            for call in &a.tool_calls {
                text.push_str(&format!(
                    "\nTool call {} {}: {}",
                    call.id, call.name, call.arguments
                ));
            }
            text
        }
        ConversationItem::ToolResult(t) => {
            format!("Tool result {}: {}", t.tool_call_id, t.content)
        }
        ConversationItem::SystemReminder(r) => format!("Reminder: {}", r.content),
    }
}
