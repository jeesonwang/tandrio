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
pub(crate) const MIN_SUMMARY_SEED_CHARS: usize = 500;
pub(crate) const TOOL_OUTPUT_STUB: &str = "Output truncated for compaction";
const SUMMARY_BUDGET_RESERVE_TOKENS: u64 = 32_768;
const COMPACT_INPUT_STEPS: [u64; 3] = [1, 2, 4];

const COMPACT_SUMMARIZER: &str = "Summarize the dropped conversation for a coding assistant. Keep file paths, decisions, and unfinished work. Be concise.";
const SUMMARIZER_SYSTEM: &str = r#"Your task is to produce a faithful, concise summary of the conversation so far so that a successor assistant can continue the work after earlier turns are discarded. The successor will see the user's latest query plus this summary; it will not see tool calls or tool outputs.

If earlier turns include a prior compaction summary, treat it as authoritative for the early history and carry still-relevant information forward.

Do NOT emit a separate analysis block. Do NOT call tools. Output the final summary inside a single <summary>...</summary> block. Include every section heading; write "None" if a section is empty. Prefer a few hundred to ~1500 words. Do not dump raw tool output.

1. Primary Request and Intent: the user's explicit requests, constraints, and preferences.
2. Files and Code: files examined or changed, with full paths and the key snippets still needed to continue.
3. Errors and Fixes: failures encountered and how they were resolved.
4. All User Messages: every real user message in order. Do not include this summarization instruction.
5. Current Work and Next Step: what was in progress and the single next step that continues the latest explicit request."#;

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
) -> Result<CompactOutcome, ChatError> {
    let items = ctx.chat.items().await?;
    let split = match split_for_compact(&items, COMPACT_KEEP_USER_TURNS) {
        Some(split) => split,
        None => return Ok(CompactOutcome::NothingToCompact),
    };
    let started_at = Instant::now();
    let guard = SessionOperationGuard::start(ctx.events.clone(), SessionOperation::Compacting);
    let before_tokens = estimated_context_tokens(ctx).await?;
    let result = compact_after_split(ctx, cancel, split, before_tokens).await;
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

async fn estimated_context_tokens(ctx: &TurnCtx) -> Result<u64, ChatError> {
    let chat_request = ctx
        .chat
        .build_request(ctx.bridge.tool_definitions(), ctx.provider_scope.clone())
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
    let after_tokens = estimated_context_tokens(ctx).await?;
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

pub(crate) fn build_summarizer_system(focus: Option<&str>) -> String {
    match focus {
        Some(focus) if !focus.is_empty() => format!(
            "{SUMMARIZER_SYSTEM}\n\n**User-provided context for this compaction:**\n{focus}\n\nIncorporate this context into the relevant sections."
        ),
        _ => SUMMARIZER_SYSTEM.to_string(),
    }
}

pub(crate) fn format_compact_summary(raw: &str) -> String {
    let mut result = raw.to_string();
    while let Some(start) = result.find("<analysis>") {
        let is_leading = match result.find("<summary>") {
            Some(summary_at) => {
                start < summary_at
                    || result[summary_at + "<summary>".len()..start]
                        .trim()
                        .is_empty()
            }
            None => result[..start].trim().is_empty(),
        };
        if !is_leading {
            break;
        }
        match result[start..].find("</analysis>") {
            Some(rel) => {
                let end = start + rel + "</analysis>".len();
                result.replace_range(start..end, "");
            }
            None => break,
        }
    }

    if let Some(start) = result.find("<summary>") {
        if let Some(end) = result.rfind("</summary>") {
            if end > start {
                result = result[start + "<summary>".len()..end].to_string();
            }
        }
    }

    result = result
        .replace("</summary>", "<\u{200b}/summary>")
        .replace("<summary>", "<\u{200b}summary>")
        .replace("</analysis>", "<\u{200b}/analysis>")
        .replace("<analysis>", "<\u{200b}analysis>")
        .replace("</summary_request>", "<\u{200b}/summary_request>")
        .replace("<summary_request>", "<\u{200b}summary_request>");

    while result.contains("\n\n\n") {
        result = result.replace("\n\n\n", "\n\n");
    }
    result.trim().to_string()
}

pub(crate) fn is_degenerate_summary(raw: &str) -> bool {
    format_compact_summary(raw).chars().count() < MIN_SUMMARY_SEED_CHARS
}

fn flattened_text(items: &[ConversationItem]) -> String {
    items.iter().map(format_item).collect::<Vec<_>>().join("\n")
}

fn stub_oldest_tool_results(items: &mut [ConversationItem], max_bytes: usize) {
    loop {
        if flattened_text(items).len() <= max_bytes {
            return;
        }
        match items.iter().position(|item| {
            matches!(
                item,
                ConversationItem::ToolResult(result) if result.content != TOOL_OUTPUT_STUB
            )
        }) {
            Some(index) => {
                if let ConversationItem::ToolResult(result) = &mut items[index] {
                    result.content = TOOL_OUTPUT_STUB.to_string();
                }
            }
            None => return,
        }
    }
}

fn lossy_copy(items: &[ConversationItem]) -> Vec<ConversationItem> {
    let mut copied = items.to_vec();
    for item in &mut copied {
        match item {
            ConversationItem::ToolResult(result) => {
                result.content = TOOL_OUTPUT_STUB.to_string();
            }
            ConversationItem::Assistant(assistant) => {
                for call in &mut assistant.tool_calls {
                    call.arguments = "{}".to_string();
                }
            }
            _ => {}
        }
    }
    copied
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

    #[test]
    fn summarizer_system_contains_five_sections_and_optional_focus() {
        let base = build_summarizer_system(None);
        assert!(base.contains("1. Primary Request and Intent"));
        assert!(base.contains("4. All User Messages"));
        assert!(!base.contains("User-provided context for this compaction"));
        let focused = build_summarizer_system(Some("关注 auth"));
        assert!(focused.contains("关注 auth"));
        assert!(focused.contains("**User-provided context for this compaction:**"));
    }

    #[test]
    fn format_compact_summary_strips_analysis_and_unwraps_summary() {
        let raw = "<analysis>scratch</analysis>\n<summary>\n1. Primary Request and Intent: ship it\n</summary>";
        let cleaned = format_compact_summary(raw);
        assert!(!cleaned.contains("<analysis>"));
        assert!(!cleaned.contains("<summary>"));
        assert!(cleaned.contains("1. Primary Request and Intent: ship it"));
    }

    #[test]
    fn short_summary_is_degenerate() {
        assert!(is_degenerate_summary("ok"));
        assert!(is_degenerate_summary(&"<summary>ok</summary>".to_string()));
        let long = "x".repeat(MIN_SUMMARY_SEED_CHARS);
        assert!(!is_degenerate_summary(&long));
    }

    #[test]
    fn stub_oldest_tools_shrinks_from_the_front() {
        let mut items = vec![
            ConversationItem::system("sys"),
            ConversationItem::user("u"),
            ConversationItem::assistant(
                "",
                vec![nanobuild_types::ToolCall {
                    id: "old".into(),
                    name: "bash".into(),
                    arguments: "{}".into(),
                }],
            ),
            ConversationItem::tool_result("old", "Y".repeat(200)),
            ConversationItem::assistant(
                "",
                vec![nanobuild_types::ToolCall {
                    id: "new".into(),
                    name: "bash".into(),
                    arguments: "{}".into(),
                }],
            ),
            ConversationItem::tool_result("new", "Z".repeat(200)),
        ];
        let before = flattened_text(&items).len();
        stub_oldest_tool_results(&mut items, before / 2);
        assert!(matches!(
            &items[3],
            ConversationItem::ToolResult(t) if t.content == TOOL_OUTPUT_STUB
        ));
        assert!(flattened_text(&items).len() < before);
    }

    #[test]
    fn lossy_copy_stubs_all_tool_io_and_keeps_user_text() {
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::user("keep me"),
            ConversationItem::assistant(
                "said",
                vec![nanobuild_types::ToolCall {
                    id: "c".into(),
                    name: "bash".into(),
                    arguments: "{\"cmd\":\"secret\"}".into(),
                }],
            ),
            ConversationItem::tool_result("c", "huge output"),
        ];
        let lossy = lossy_copy(&items);
        assert!(matches!(&lossy[1], ConversationItem::User(u) if u.content == "keep me"));
        assert!(matches!(
            &lossy[2],
            ConversationItem::Assistant(a)
                if a.content == "said" && a.tool_calls[0].arguments == "{}"
        ));
        assert!(matches!(
            &lossy[3],
            ConversationItem::ToolResult(t) if t.content == TOOL_OUTPUT_STUB
        ));
    }
}
