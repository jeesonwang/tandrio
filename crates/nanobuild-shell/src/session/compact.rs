use std::time::Instant;

use nanobuild_chat::{split_for_compact, ChatError, CompactSplit};
use nanobuild_sampler::estimate_request_token_budget;
use nanobuild_types::{ConversationItem, ConversationRequest};
use tokio_util::sync::CancellationToken;

use super::turn::{drain_sample, CurrentRequestGuard, SampleOut};
use super::{
    session_event_channel, SessionEvent, SessionEventSender, SessionOperation, TurnCtx, TurnOutcome,
};

pub(crate) struct SessionOperationGuard {
    events: SessionEventSender,
    operation: SessionOperation,
}

impl SessionOperationGuard {
    pub(crate) fn start(events: SessionEventSender, operation: SessionOperation) -> Self {
        let _ = events.send(SessionEvent::OperationStarted { operation });
        Self { events, operation }
    }
}

impl Drop for SessionOperationGuard {
    fn drop(&mut self) {
        let _ = self.events.send(SessionEvent::OperationFinished {
            operation: self.operation,
        });
    }
}

pub const COMPACT_KEEP_USER_TURNS: usize = 2;
pub const COMPACT_STUB: &str = "Earlier turns were dropped after a context overflow.";
const SUMMARY_BUDGET_RESERVE_TOKENS: u64 = 32_768;
const COMPACT_INPUT_STEPS: [u64; 3] = [1, 2, 4];

const COMPACT_SUMMARIZER: &str = "Summarize the dropped conversation for a coding assistant. Keep file paths, decisions, and unfinished work. Be concise.";

pub(crate) enum CompactOutcome {
    Compacted {
        before_tokens: u64,
        after_tokens: u64,
    },
    NothingToCompact,
    Cancelled,
}

pub async fn compact_chat(
    ctx: &TurnCtx,
    cancel: &CancellationToken,
    tools: &nanobuild_tools::ToolSnapshot,
    extension_context: &str,
) -> Result<CompactOutcome, ChatError> {
    let items = ctx.chat.items().await?;
    let split = match split_for_compact(&items, COMPACT_KEEP_USER_TURNS) {
        Some(split) => split,
        None => return Ok(CompactOutcome::NothingToCompact),
    };
    let started_at = Instant::now();
    let guard = SessionOperationGuard::start(ctx.events.clone(), SessionOperation::Compacting);
    let before_tokens = estimated_context_tokens(ctx, tools, extension_context).await?;
    let result =
        compact_after_split(ctx, cancel, split, before_tokens, tools, extension_context).await;
    drop(guard);
    if let Ok(CompactOutcome::Compacted {
        before_tokens,
        after_tokens,
    }) = &result
    {
        let _ = ctx.events.send(SessionEvent::CompactionCompleted {
            elapsed: started_at.elapsed(),
            before_tokens: *before_tokens,
            after_tokens: *after_tokens,
        });
    }
    result
}

async fn estimated_context_tokens(
    ctx: &TurnCtx,
    tools: &nanobuild_tools::ToolSnapshot,
    extension_context: &str,
) -> Result<u64, ChatError> {
    let chat_request = ctx
        .chat
        .build_request_with_extension_context(
            tools.definitions(),
            ctx.provider_scope.clone(),
            extension_context.to_string(),
        )
        .await?;
    let estimate = estimate_request_token_budget(&chat_request.request);
    Ok(chat_request
        .ledger
        .effective_input_tokens(estimate.input_tokens()))
}

async fn compact_after_split(
    ctx: &TurnCtx,
    cancel: &CancellationToken,
    split: CompactSplit,
    before_tokens: u64,
    tools: &nanobuild_tools::ToolSnapshot,
    extension_context: &str,
) -> Result<CompactOutcome, ChatError> {
    if cancel.is_cancelled() {
        return Ok(CompactOutcome::Cancelled);
    }
    let context_window = ctx.sampler.context_window();
    let base_budget = compact_input_budget(context_window);
    let (quiet_events, _quiet_rx) = session_event_channel();
    let mut summary = COMPACT_STUB.to_string();
    for divisor in COMPACT_INPUT_STEPS {
        let prefix_text = format_prefix(&split.prefix, base_budget / divisor);
        let request = ConversationRequest::new(
            ctx.provider_scope.clone(),
            vec![
                ConversationItem::system(COMPACT_SUMMARIZER),
                ConversationItem::user(prefix_text),
            ],
            vec![],
        );
        let request_id = uuid::Uuid::now_v7().to_string();
        let current = CurrentRequestGuard::set(ctx.current_request_id.clone(), request_id.clone());
        ctx.sampler.submit(request_id.clone(), request);
        let sampled = drain_sample(
            ctx.sampler.clone(),
            ctx.sampler_events.clone(),
            &quiet_events,
            cancel,
            &request_id,
        )
        .await;
        drop(current);
        match sampled {
            SampleOut::Response(response) if !response.text().is_empty() => {
                summary = response.text();
                break;
            }
            SampleOut::Outcome(TurnOutcome::Cancelled)
            | SampleOut::Error(nanobuild_sampler::SamplingError::Cancelled) => {
                return Ok(CompactOutcome::Cancelled);
            }
            SampleOut::Error(error) if error.is_context_overflow_hint() => {
                continue;
            }
            SampleOut::Response(_) | SampleOut::Error(_) | SampleOut::Outcome(_) => break,
        }
    }

    if cancel.is_cancelled() {
        return Ok(CompactOutcome::Cancelled);
    }

    let mut new_items = Vec::with_capacity(2 + split.tail.len());
    new_items.push(split.system);
    new_items.push(ConversationItem::system_reminder(summary));
    new_items.extend(split.tail);
    ctx.chat.replace_items(new_items).await?;
    let compacted_items = ctx.chat.items().await?;
    ctx.chat.reseed_after_compaction(&compacted_items).await?;
    ctx.bridge.on_agents_md_compaction();
    ctx.emit_usage().await;
    let after_tokens = estimated_context_tokens(ctx, tools, extension_context).await?;
    Ok(CompactOutcome::Compacted {
        before_tokens,
        after_tokens,
    })
}

fn format_prefix(prefix: &[ConversationItem], max_tokens: u64) -> String {
    let max_bytes = max_tokens.saturating_mul(4).min(usize::MAX as u64) as usize;
    if max_bytes == 0 || prefix.is_empty() {
        return String::new();
    }

    let pieces = prefix.iter().map(format_item).collect::<Vec<_>>();
    let mut remaining = max_bytes;
    let mut start = pieces.len();
    for index in (0..pieces.len()).rev() {
        let separator = usize::from(start < pieces.len());
        let cost = pieces[index].len().saturating_add(separator);
        if cost > remaining {
            break;
        }
        remaining -= cost;
        start = index;
    }

    // Do not start the summary on an orphaned tool result.
    while start < prefix.len() && matches!(prefix[start], ConversationItem::ToolResult(_)) {
        start += 1;
    }
    if start < pieces.len() {
        return pieces[start..].join("\n");
    }

    // If nothing fits, keep a byte-capped tail with its assistant owner.
    let mut fallback_start = pieces.len() - 1;
    if matches!(prefix.last(), Some(ConversationItem::ToolResult(_))) {
        while fallback_start > 0
            && matches!(prefix[fallback_start], ConversationItem::ToolResult(_))
        {
            fallback_start -= 1;
        }
        if !matches!(prefix[fallback_start], ConversationItem::Assistant(_)) {
            fallback_start = pieces.len() - 1;
        }
    }
    truncate_utf8_bytes(&pieces[fallback_start..].join("\n"), max_bytes)
}

fn compact_input_budget(context_window: u64) -> u64 {
    context_window
        .saturating_sub(SUMMARY_BUDGET_RESERVE_TOKENS)
        .max(1)
}

pub(crate) fn should_auto_compact(
    estimated_input_tokens: u64,
    context_window: u64,
    threshold_percent: u8,
) -> bool {
    context_window > 0
        && estimated_input_tokens.saturating_mul(100)
            >= context_window.saturating_mul(u64::from(threshold_percent))
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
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
        ConversationItem::Reasoning(r) => match r.text.as_deref().filter(|text| !text.is_empty()) {
            Some(text) => format!("[reasoning] {text}"),
            None => "[reasoning]".to_string(),
        },
        ConversationItem::BackendToolCall(b) => b
            .summary
            .as_deref()
            .filter(|summary| !summary.is_empty())
            .unwrap_or(b.name.as_str())
            .to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fitted_prefix_keeps_recent_items_instead_of_large_oldest_item() {
        let prefix = vec![
            ConversationItem::user("x".repeat(1_000)),
            ConversationItem::assistant("recent decision", vec![]),
        ];

        let formatted = format_prefix(&prefix, 8);

        assert_eq!(formatted, "Assistant: recent decision");
        assert!(!formatted.contains(&"x".repeat(32)));
    }

    #[test]
    fn fitted_prefix_uses_utf8_bytes_for_token_budget() {
        let prefix = vec![ConversationItem::user("中".repeat(100))];

        let formatted = format_prefix(&prefix, 10);

        assert!(formatted.len() <= 40);
        assert!(formatted.is_char_boundary(formatted.len()));
    }

    #[test]
    fn fitted_prefix_drops_orphaned_tool_results() {
        let prefix = vec![
            ConversationItem::assistant(
                "",
                vec![nanobuild_types::ToolCall {
                    id: "call-1".into(),
                    name: "bash".into(),
                    arguments: "{}".into(),
                }],
            ),
            ConversationItem::tool_result("call-1", "short result"),
            ConversationItem::assistant("final", vec![]),
        ];

        let formatted = format_prefix(&prefix, 7);

        assert_eq!(formatted, "Assistant: final");
    }

    #[test]
    fn fitted_prefix_keeps_tool_owner_when_tail_is_a_result() {
        let prefix = vec![
            ConversationItem::assistant(
                "",
                vec![nanobuild_types::ToolCall {
                    id: "call-1".into(),
                    name: "bash".into(),
                    arguments: "{}".into(),
                }],
            ),
            ConversationItem::tool_result("call-1", "short result"),
        ];

        let formatted = format_prefix(&prefix, 9);

        assert!(formatted.starts_with("Assistant:"));
        assert!(!formatted.starts_with("Tool result"));
        assert!(formatted.len() <= 36);
    }

    #[test]
    fn compact_budget_uses_fixed_summary_reserve() {
        assert_eq!(compact_input_budget(256_000), 223_232);
        assert_eq!(compact_input_budget(32_768), 1);
    }

    #[test]
    fn auto_compact_threshold_does_not_round_down_small_windows() {
        assert!(!should_auto_compact(1, 3, 50));
        assert!(should_auto_compact(2, 3, 50));
    }

    #[test]
    fn format_reasoning_uses_marker_and_omits_encrypted() {
        let item = ConversationItem::Reasoning(nanobuild_types::ReasoningItem {
            scope: nanobuild_types::ProviderScope::new(
                nanobuild_types::ApiBackend::Messages,
                "anthropic",
                "claude-test",
            ),
            text: Some("visible thought".into()),
            encrypted: Some("secret-enc".into()),
            id: None,
            raw: None,
        });
        let formatted = format_item(&item);
        assert!(formatted.contains("[reasoning]"));
        assert!(formatted.contains("visible thought"));
        assert!(!formatted.contains("secret-enc"));
    }

    #[test]
    fn format_backend_tool_prefers_summary_then_name() {
        let with_summary =
            ConversationItem::BackendToolCall(nanobuild_types::BackendToolCallItem {
                scope: nanobuild_types::ProviderScope::new(
                    nanobuild_types::ApiBackend::Responses,
                    "openai",
                    "gpt-test",
                ),
                id: "ws_1".into(),
                name: "web_search_call".into(),
                raw: nanobuild_types::ProviderRawItem::new(
                    r#"{"type":"web_search_call","secret":"raw-sentinel"}"#.to_string(),
                )
                .unwrap(),
                summary: Some("searched rust".into()),
            });
        let formatted = format_item(&with_summary);
        assert_eq!(formatted, "searched rust");
        assert!(!formatted.contains("raw-sentinel"));

        let name_only = ConversationItem::BackendToolCall(nanobuild_types::BackendToolCallItem {
            scope: nanobuild_types::ProviderScope::new(
                nanobuild_types::ApiBackend::Responses,
                "openai",
                "gpt-test",
            ),
            id: "ws_2".into(),
            name: "web_search_call".into(),
            raw: nanobuild_types::ProviderRawItem::new(r#"{"type":"web_search_call"}"#.to_string())
                .unwrap(),
            summary: None,
        });
        assert_eq!(format_item(&name_only), "web_search_call");
    }
}
