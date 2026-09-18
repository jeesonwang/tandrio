use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Instant;

use chat::{
    assemble_compacted_history_with, drop_extra_compaction_reminders, drop_working_tail,
    is_compactable, ChatError, CompactAssembleError, CompactAssembleOptions,
    WORKING_TAIL_TOKEN_BUDGET,
};
use protocol::{ConversationItem, ConversationRequest, ProviderScope};
use sampler::estimate_request_token_budget;
use tokio_util::sync::CancellationToken;
use tools::{
    parse_agents_md_discovery_reminder, workspace_display_path, TaskSnapshot, AGENTS_MD_FILENAME,
};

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

pub(crate) const MIN_SUMMARY_SEED_CHARS: usize = 500;
pub(crate) const AGENTS_MD_COMPACTION_PREFIX: &str =
    "The following project instruction files still apply:";
pub(crate) const RUNTIME_COMPACTION_PREFIX: &str = "Session state after compaction:";
const MAX_RUNTIME_TASKS: usize = 20;
const MAX_RUNTIME_FILES: usize = 32;
pub(crate) const TOOL_OUTPUT_STUB: &str = "Output truncated for compaction";
pub const SUMMARY_BUDGET_RESERVE_TOKENS: u64 = 32_768;
const COMPACT_INPUT_STEPS: [u64; 3] = [1, 2, 4];
const MAX_SUMMARY_ATTEMPTS: usize = 3;

const SUMMARIZER_SYSTEM: &str = r#"Your task is to produce a faithful, concise summary of the conversation so far so that a successor assistant can continue the work after earlier turns are discarded. The successor will see the user's latest query plus this summary; it will not see tool calls or tool outputs.

If earlier turns include a prior compaction summary, treat it as authoritative for the early history and carry still-relevant information forward.

Do NOT emit a separate analysis block. Do NOT call tools. Output the final summary inside a single <summary>...</summary> block. Include every section heading; write "None" if a section is empty. Prefer a few hundred to ~1500 words. Do not dump raw tool output.

1. Primary Request and Intent: the user's explicit requests, constraints, and preferences.
2. Files and Code: files examined or changed, with full paths and the key snippets still needed to continue.
3. Errors and Fixes: failures encountered and how they were resolved.
4. All User Messages: every real user message in order. Do not include this summarization instruction.
5. Current Work and Next Step: what was in progress and the single next step that continues the latest explicit request."#;

pub enum CompactFailKind {
    Transient,
    Size,
}

pub(crate) enum CompactOutcome {
    Compacted {
        before_tokens: u64,
        after_tokens: u64,
        request_tokens: u64,
    },
    NothingToCompact,
    Cancelled,
    Failed {
        message: String,
        kind: CompactFailKind,
    },
}

pub async fn compact_chat(
    ctx: &TurnCtx,
    cancel: &CancellationToken,
    focus: Option<&str>,
    tools: &tools::ToolSnapshot,
    extension_context: &str,
) -> Result<CompactOutcome, ChatError> {
    let items = ctx.chat.items().await?;
    if !is_compactable(&items) {
        return Ok(CompactOutcome::NothingToCompact);
    }
    if !matches!(items.first(), Some(ConversationItem::System(_))) {
        return Ok(CompactOutcome::Failed {
            message: "compaction failed: no system message in conversation history".into(),
            kind: CompactFailKind::Transient,
        });
    }
    let started_at = Instant::now();
    let guard = SessionOperationGuard::start(ctx.events.clone(), SessionOperation::Compacting);
    let before_tokens = estimated_context_tokens(ctx, tools, extension_context).await?;
    let result = compact_full_replace(
        ctx,
        cancel,
        focus,
        items,
        before_tokens,
        tools,
        extension_context,
    )
    .await;
    drop(guard);
    if let Ok(CompactOutcome::Compacted {
        before_tokens,
        after_tokens,
        ..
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
    tools: &tools::ToolSnapshot,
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

fn estimate_candidate_request_tokens(
    items: &[ConversationItem],
    tools: &tools::ToolSnapshot,
    extension_context: &str,
    provider_scope: &ProviderScope,
) -> u64 {
    let mut items = items.to_vec();
    chat::attach_extension_context(&mut items, extension_context);
    let request = ConversationRequest::new(provider_scope.clone(), items, tools.definitions());
    estimate_request_token_budget(&request).input_tokens()
}

enum CompactLadder {
    ToolStub,
    Budget,
    Lossy,
}

async fn compact_full_replace(
    ctx: &TurnCtx,
    cancel: &CancellationToken,
    focus: Option<&str>,
    items: Vec<ConversationItem>,
    before_tokens: u64,
    tools: &tools::ToolSnapshot,
    extension_context: &str,
) -> Result<CompactOutcome, ChatError> {
    if cancel.is_cancelled() {
        return Ok(CompactOutcome::Cancelled);
    }
    let context_window = ctx.sampler.context_window();
    let base_budget = compact_input_budget(context_window);
    let (quiet_events, _quiet_rx) = session_event_channel();
    let mut working = items.clone();
    let mut last_error: Option<String> = None;
    let mut last_failure_was_overflow = false;
    let mut cleaned = None;

    'stages: for stage in [
        CompactLadder::ToolStub,
        CompactLadder::Budget,
        CompactLadder::Lossy,
    ] {
        let mut budget_steps = COMPACT_INPUT_STEPS.into_iter();
        let mut divisor = budget_steps.next().expect("nonempty compact budgets");
        let mut attempt = 0;
        while attempt < MAX_SUMMARY_ATTEMPTS {
            attempt += 1;
            if cancel.is_cancelled() {
                return Ok(CompactOutcome::Cancelled);
            }
            let user_text = match stage {
                CompactLadder::ToolStub => {
                    let max_bytes = (base_budget.saturating_mul(4).min(usize::MAX as u64)) as usize;
                    stub_oldest_tool_results(&mut working, max_bytes);
                    flattened_text(&working)
                }
                CompactLadder::Budget => format_prefix(&working, base_budget / divisor),
                CompactLadder::Lossy => {
                    format_prefix(&lossy_copy(&working), base_budget.saturating_mul(7) / 10)
                }
            };
            let request = ConversationRequest::new(
                ctx.provider_scope.clone(),
                vec![
                    ConversationItem::system(build_summarizer_system(focus)),
                    ConversationItem::user(user_text),
                ],
                vec![],
            );
            let request_id = uuid::Uuid::now_v7().to_string();
            let current =
                CurrentRequestGuard::set(ctx.current_request_id.clone(), request_id.clone());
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
                SampleOut::Outcome(TurnOutcome::Cancelled)
                | SampleOut::Error(sampler::SamplingError::Cancelled) => {
                    return Ok(CompactOutcome::Cancelled);
                }
                SampleOut::Error(error) if error.is_context_overflow_hint() => {
                    last_error = Some(error.to_string());
                    if matches!(stage, CompactLadder::Budget) {
                        if let Some(next_divisor) = budget_steps.next() {
                            divisor = next_divisor;
                            attempt = 0;
                            continue;
                        }
                    }
                    last_failure_was_overflow = true;
                    break;
                }
                SampleOut::Response(response) => {
                    let text = response.text();
                    if text.is_empty() || is_degenerate_summary(&text) {
                        last_error = Some("compaction failed: empty summary".into());
                        last_failure_was_overflow = false;
                        tokio::time::sleep(compact_retry_delay()).await;
                        continue;
                    }
                    cleaned = Some(format_compact_summary(&text));
                    break 'stages;
                }
                SampleOut::Error(error) => {
                    last_error = Some(error.to_string());
                    last_failure_was_overflow = false;
                    tokio::time::sleep(compact_retry_delay()).await;
                }
                SampleOut::Outcome(TurnOutcome::Error { message }) => {
                    last_error = Some(message);
                    last_failure_was_overflow = false;
                    tokio::time::sleep(compact_retry_delay()).await;
                }
                SampleOut::Outcome(_) => {
                    last_error = Some("compaction failed: empty summary".into());
                    last_failure_was_overflow = false;
                    tokio::time::sleep(compact_retry_delay()).await;
                }
            }
        }
    }

    if cancel.is_cancelled() {
        return Ok(CompactOutcome::Cancelled);
    }

    let Some(cleaned) = cleaned else {
        return Ok(CompactOutcome::Failed {
            message: last_error.unwrap_or_else(|| "compaction failed: empty summary".into()),
            kind: if last_failure_was_overflow {
                CompactFailKind::Size
            } else {
                CompactFailKind::Transient
            },
        });
    };

    let live_items = ctx.chat.items().await?;
    let (extra_reminders, agents_paths) = compact_skeleton_reminders(ctx, &items).await;
    let new_items = match assemble_compacted_history_with(
        &items,
        &cleaned,
        CompactAssembleOptions {
            tail_token_budget: WORKING_TAIL_TOKEN_BUDGET,
            extra_reminders,
        },
    ) {
        Ok(new_items) => {
            let mut new_items = splice_session_meta(new_items, &live_items);
            protocol::apply_environment_context(
                &mut new_items,
                agent::render_current_environment_context(&ctx.cwd),
            );
            new_items
        }
        Err(CompactAssembleError::MissingSystem) => {
            return Ok(CompactOutcome::Failed {
                message: "compaction failed: no system message in conversation history".into(),
                kind: CompactFailKind::Transient,
            });
        }
    };
    ctx.chat.capture_rewind_history(&items).await?;
    let mut fitted = new_items;
    if estimate_candidate_request_tokens(&fitted, tools, extension_context, &ctx.provider_scope)
        > context_window
    {
        fitted = drop_working_tail(fitted);
    }
    if estimate_candidate_request_tokens(&fitted, tools, extension_context, &ctx.provider_scope)
        > context_window
    {
        fitted = drop_extra_compaction_reminders(
            fitted,
            &[AGENTS_MD_COMPACTION_PREFIX, RUNTIME_COMPACTION_PREFIX],
        );
    }
    let request_tokens =
        estimate_candidate_request_tokens(&fitted, tools, extension_context, &ctx.provider_scope);
    ctx.chat.replace_items(fitted.clone()).await?;
    let compacted_items = ctx.chat.items().await?;
    ctx.chat.reseed_after_compaction(&compacted_items).await?;
    ctx.bridge.on_agents_md_compaction();
    ctx.bridge
        .restore_agents_md_reminded(agents_paths_to_restore(&fitted, agents_paths));
    ctx.emit_usage().await;
    let after_tokens = estimated_context_tokens(ctx, tools, extension_context).await?;
    Ok(CompactOutcome::Compacted {
        before_tokens,
        after_tokens,
        request_tokens,
    })
}

async fn compact_skeleton_reminders(
    ctx: &TurnCtx,
    items: &[ConversationItem],
) -> (Vec<String>, Vec<PathBuf>) {
    let (agents_reminder, agents_paths) = agents_md_compaction_reminder(&ctx.cwd, ctx, items);
    let runtime_reminder = runtime_compaction_reminder(ctx).await;
    let mut reminders = Vec::new();
    if let Some(agents) = agents_reminder {
        reminders.push(agents);
    }
    if let Some(runtime) = runtime_reminder {
        reminders.push(runtime);
    }
    (reminders, agents_paths)
}

fn agents_md_compaction_reminder(
    cwd: &Path,
    ctx: &TurnCtx,
    items: &[ConversationItem],
) -> (Option<String>, Vec<PathBuf>) {
    let mut paths = BTreeSet::new();
    for path in startup_agents_md_paths(cwd) {
        paths.insert(path);
    }
    for path in ctx.bridge.reminded_agents_md_paths() {
        paths.insert(path);
    }
    for item in items {
        let ConversationItem::SystemReminder(reminder) = item else {
            continue;
        };
        if let Some(discovered) = parse_agents_md_discovery_reminder(&reminder.content) {
            paths.extend(discovered);
        }
    }
    let mut chunks = Vec::new();
    let mut used = Vec::new();
    for path in paths {
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        chunks.push(format!("{}\n{content}", path.display()));
        used.push(path);
    }
    if chunks.is_empty() {
        (None, used)
    } else {
        (
            Some(format!(
                "{AGENTS_MD_COMPACTION_PREFIX}\n\n{}",
                chunks.join("\n\n")
            )),
            used,
        )
    }
}

fn startup_agents_md_paths(cwd: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(dir) = agent::nanobuild_user_dir() {
        let path = dir.join(AGENTS_MD_FILENAME);
        if path.is_file() {
            paths.push(path);
        }
    }
    let (_git_root, dirs) = tools::startup_dir_chain(cwd);
    for dir in dirs {
        let path = dir.join(AGENTS_MD_FILENAME);
        if path.is_file() {
            paths.push(path);
        }
    }
    paths
}

async fn runtime_compaction_reminder(ctx: &TurnCtx) -> Option<String> {
    format_runtime_compaction_reminder(
        &ctx.bridge.tasks.snapshots(),
        &recent_file_labels(ctx).await,
    )
}

pub(crate) fn format_runtime_compaction_reminder(
    tasks: &[TaskSnapshot],
    files: &[String],
) -> Option<String> {
    let mut lines = Vec::new();
    if !tasks.is_empty() {
        lines.push("Background tasks:".to_string());
        for task in tasks.iter().take(MAX_RUNTIME_TASKS) {
            lines.push(format!(
                "- `{}` {} (`{}`)",
                task.id,
                task.status.as_line(),
                task.command
            ));
        }
    }
    if !files.is_empty() {
        lines.push("Recently touched files:".to_string());
        for path in files.iter().take(MAX_RUNTIME_FILES) {
            lines.push(format!("- {path}"));
        }
    }
    if lines.is_empty() {
        None
    } else {
        Some(format!("{RUNTIME_COMPACTION_PREFIX}\n{}", lines.join("\n")))
    }
}

async fn recent_file_labels(ctx: &TurnCtx) -> Vec<String> {
    let mut labels = Vec::new();
    for path in ctx.rewind.recently_touched_paths().await {
        let raw = path.to_string_lossy();
        let label = workspace_display_path(&ctx.cwd, raw.as_ref());
        if !label.is_empty() {
            labels.push(label);
        }
    }
    labels.sort();
    labels.dedup();
    labels
}

fn agents_paths_to_restore(
    fitted: &[ConversationItem],
    agents_paths: Vec<PathBuf>,
) -> Vec<PathBuf> {
    let kept = fitted.iter().any(|item| {
        matches!(
            item,
            ConversationItem::SystemReminder(reminder)
                if reminder.content.starts_with(AGENTS_MD_COMPACTION_PREFIX)
        )
    });
    if kept {
        agents_paths
    } else {
        Vec::new()
    }
}

fn splice_session_meta(
    compacted: Vec<ConversationItem>,
    original: &[ConversationItem],
) -> Vec<ConversationItem> {
    let metas: Vec<ConversationItem> = original
        .iter()
        .filter(|item| matches!(item, ConversationItem::SessionMeta(_)))
        .cloned()
        .collect();
    if metas.is_empty() {
        return compacted;
    }
    let mut out = compacted;
    let insert_at = match out.first() {
        Some(ConversationItem::System(_)) => 1,
        _ => 0,
    };
    out.splice(insert_at..insert_at, metas);
    out
}

fn compact_retry_delay() -> std::time::Duration {
    if cfg!(test) {
        std::time::Duration::ZERO
    } else {
        std::time::Duration::from_secs(3)
    }
}

fn format_prefix(prefix: &[ConversationItem], max_tokens: u64) -> String {
    let max_bytes = max_tokens.saturating_mul(4).min(usize::MAX as u64) as usize;
    let pairs: Vec<(&ConversationItem, String)> = prefix
        .iter()
        .filter_map(|item| format_item(item).map(|text| (item, text)))
        .collect();
    if max_bytes == 0 || pairs.is_empty() {
        return String::new();
    }

    let mut remaining = max_bytes;
    let mut start = pairs.len();
    for index in (0..pairs.len()).rev() {
        let separator = usize::from(start < pairs.len());
        let cost = pairs[index].1.len().saturating_add(separator);
        if cost > remaining {
            break;
        }
        remaining -= cost;
        start = index;
    }

    // Do not start the summary on an orphaned tool result.
    while start < pairs.len() && matches!(pairs[start].0, ConversationItem::ToolResult(_)) {
        start += 1;
    }
    if start < pairs.len() {
        return pairs[start..]
            .iter()
            .map(|(_, text)| text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
    }

    // If nothing fits, keep a byte-capped tail with its assistant owner.
    let mut fallback_start = pairs.len() - 1;
    if matches!(
        pairs.last().map(|(item, _)| *item),
        Some(ConversationItem::ToolResult(_))
    ) {
        while fallback_start > 0
            && matches!(pairs[fallback_start].0, ConversationItem::ToolResult(_))
        {
            fallback_start -= 1;
        }
        if !matches!(pairs[fallback_start].0, ConversationItem::Assistant(_)) {
            fallback_start = pairs.len() - 1;
        }
    }
    truncate_utf8_bytes(
        &pairs[fallback_start..]
            .iter()
            .map(|(_, text)| text.as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        max_bytes,
    )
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

fn format_item(item: &ConversationItem) -> Option<String> {
    if item.is_environment_context() {
        return None;
    }
    match item {
        ConversationItem::System(s) => Some(format!("System: {}", s.content)),
        ConversationItem::User(u) => Some(format!("User: {}", u.content)),
        ConversationItem::Assistant(a) => {
            let mut text = format!("Assistant: {}", a.content);
            for call in &a.tool_calls {
                text.push_str(&format!(
                    "\nTool call {} {}: {}",
                    call.id, call.name, call.arguments
                ));
            }
            Some(text)
        }
        ConversationItem::ToolResult(t) => {
            Some(format!("Tool result {}: {}", t.tool_call_id, t.content))
        }
        ConversationItem::SystemReminder(r) => Some(format!("Reminder: {}", r.content)),
        ConversationItem::Reasoning(r) => {
            Some(match r.text.as_deref().filter(|text| !text.is_empty()) {
                Some(text) => format!("[reasoning] {text}"),
                None => "[reasoning]".to_string(),
            })
        }
        ConversationItem::BackendToolCall(b) => Some(
            b.summary
                .as_deref()
                .filter(|summary| !summary.is_empty())
                .unwrap_or(b.name.as_str())
                .to_string(),
        ),
        ConversationItem::SessionMeta(_) => None,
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
            None => return String::new(),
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
    items
        .iter()
        .filter_map(format_item)
        .collect::<Vec<_>>()
        .join("\n")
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
    use std::path::PathBuf;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;
    use std::time::Duration;

    use agent::AgentDefinition;
    use chat::{ChatStateHandle, CONTINUATION_PREFIX};
    use protocol::{ApiBackend, AssistantItem, ConversationResponse, ProviderScope};
    use sampler::{
        scripted_handle, scripted_handle_with_limits, SamplingError, SamplingEvent,
        ScriptedResponse,
    };
    use tokio::sync::{oneshot, Notify};
    use tokio::time::timeout;
    use tools::AtomicPermission;

    use crate::{SessionCommand, TurnOutcome};

    use super::*;

    #[test]
    fn agents_paths_to_restore_empty_when_reminder_dropped() {
        let paths = vec![PathBuf::from("/repo/nested/AGENTS.md")];
        let fitted = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("last", 1),
            ConversationItem::system_reminder(format!("{CONTINUATION_PREFIX}sum")),
        ];
        assert!(agents_paths_to_restore(&fitted, paths.clone()).is_empty());
        let mut kept = fitted;
        kept.push(ConversationItem::system_reminder(format!(
            "{AGENTS_MD_COMPACTION_PREFIX}\n\n/repo/nested/AGENTS.md\nbody"
        )));
        assert_eq!(agents_paths_to_restore(&kept, paths.clone()), paths);
    }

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
                vec![protocol::ToolCall {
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
                vec![protocol::ToolCall {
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
    fn format_omits_session_meta_title() {
        let title = "Fix picker wrap";
        let meta = ConversationItem::SessionMeta(protocol::SessionMetaItem {
            title: Some(title.into()),
            manual: true,
        });
        assert!(format_item(&meta).is_none());

        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::user("hi"),
            meta,
            ConversationItem::assistant("ok", vec![]),
        ];
        let text = flattened_text(&items);
        assert!(!text.contains(title));
        assert_eq!(text, "System: sys\nUser: hi\nAssistant: ok");
        let formatted = format_prefix(&items, 10_000);
        assert!(!formatted.contains(title));
        assert_eq!(formatted, "System: sys\nUser: hi\nAssistant: ok");
    }

    #[test]
    fn format_omits_environment_context() {
        let env = ConversationItem::user(format!(
            "{}\n<cwd>/repo</cwd>\n{}",
            protocol::ENVIRONMENT_CONTEXT_OPEN_TAG,
            protocol::ENVIRONMENT_CONTEXT_CLOSE_TAG
        ));
        assert!(format_item(&env).is_none());

        let items = vec![
            ConversationItem::system("sys"),
            env,
            ConversationItem::user("hi"),
            ConversationItem::assistant("ok", vec![]),
        ];
        let text = flattened_text(&items);
        assert!(!text.contains(protocol::ENVIRONMENT_CONTEXT_OPEN_TAG));
        assert!(!text.contains("<cwd>"));
        assert_eq!(text, "System: sys\nUser: hi\nAssistant: ok");
        let formatted = format_prefix(&items, 10_000);
        assert!(!formatted.contains(protocol::ENVIRONMENT_CONTEXT_OPEN_TAG));
        assert_eq!(formatted, "System: sys\nUser: hi\nAssistant: ok");
    }

    #[test]
    fn compact_places_env_immediately_after_system_even_with_session_meta() {
        let assembled = vec![
            ConversationItem::system("sys"),
            ConversationItem::user("last"),
            ConversationItem::system_reminder("sum"),
        ];
        let original = vec![
            ConversationItem::system("sys"),
            ConversationItem::SessionMeta(protocol::SessionMetaItem {
                title: Some("Fix picker wrap".into()),
                manual: true,
            }),
            ConversationItem::user("last"),
        ];
        let mut items = splice_session_meta(assembled, &original);
        protocol::apply_environment_context(
            &mut items,
            format!(
                "{}\n<cwd>/repo</cwd>\n{}",
                protocol::ENVIRONMENT_CONTEXT_OPEN_TAG,
                protocol::ENVIRONMENT_CONTEXT_CLOSE_TAG
            ),
        );
        assert!(matches!(&items[0], ConversationItem::System(_)));
        assert!(items[1].is_environment_context());
        assert!(matches!(&items[2], ConversationItem::SessionMeta(_)));
        assert!(matches!(&items[3], ConversationItem::User(u) if u.content == "last"));
    }

    #[test]
    fn format_reasoning_uses_marker_and_omits_encrypted() {
        let item = ConversationItem::Reasoning(protocol::ReasoningItem {
            scope: protocol::ProviderScope::new(
                protocol::ApiBackend::Messages,
                "anthropic",
                "claude-test",
            ),
            text: Some("visible thought".into()),
            encrypted: Some("secret-enc".into()),
            id: None,
            raw: None,
        });
        let formatted = format_item(&item).expect("reasoning is formatted");
        assert!(formatted.contains("[reasoning]"));
        assert!(formatted.contains("visible thought"));
        assert!(!formatted.contains("secret-enc"));
    }

    #[test]
    fn format_backend_tool_prefers_summary_then_name() {
        let with_summary = ConversationItem::BackendToolCall(protocol::BackendToolCallItem {
            scope: protocol::ProviderScope::new(
                protocol::ApiBackend::Responses,
                "openai",
                "gpt-test",
            ),
            id: "ws_1".into(),
            name: "web_search_call".into(),
            raw: protocol::ProviderRawItem::new(
                r#"{"type":"web_search_call","secret":"raw-sentinel"}"#.to_string(),
            )
            .unwrap(),
            summary: Some("searched rust".into()),
        });
        let formatted = format_item(&with_summary).expect("backend tool is formatted");
        assert_eq!(formatted, "searched rust");
        assert!(!formatted.contains("raw-sentinel"));

        let name_only = ConversationItem::BackendToolCall(protocol::BackendToolCallItem {
            scope: protocol::ProviderScope::new(
                protocol::ApiBackend::Responses,
                "openai",
                "gpt-test",
            ),
            id: "ws_2".into(),
            name: "web_search_call".into(),
            raw: protocol::ProviderRawItem::new(r#"{"type":"web_search_call"}"#.to_string())
                .unwrap(),
            summary: None,
        });
        assert_eq!(format_item(&name_only).as_deref(), Some("web_search_call"));
    }

    #[test]
    fn runtime_reminder_lists_tasks_and_files() {
        let tasks = vec![TaskSnapshot {
            id: "b-1".into(),
            command: "sleep 8".into(),
            status: tools::TaskStatus::Running,
            output: String::new(),
        }];
        let reminder =
            format_runtime_compaction_reminder(&tasks, &["src/main.rs".into()]).expect("reminder");
        assert!(reminder.starts_with(RUNTIME_COMPACTION_PREFIX));
        assert!(reminder.contains("`b-1` running (`sleep 8`)"));
        assert!(reminder.contains("- src/main.rs"));
        assert!(format_runtime_compaction_reminder(&[], &[]).is_none());
    }

    #[tokio::test]
    async fn compact_reinjects_startup_agents_md_body() {
        let dir = tempfile::tempdir().unwrap();
        let marker = "NANOB-COMPACT-AGENTS-BODY";
        std::fs::write(
            dir.path().join("AGENTS.md"),
            format!("{marker}\nprefer small diffs\n"),
        )
        .unwrap();
        let chat = ChatStateHandle::spawn(dir.path().join("s.jsonl"), "sys".into())
            .await
            .unwrap();
        let (sampler, _) = scripted_handle(vec![completed_text(&"valid summary ".repeat(50))]);
        let handle = crate::AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            AgentDefinition::builtin(),
            sampler,
            chat.clone(),
            Arc::new(AtomicPermission::deny_by_default()),
            test_wiring(),
        );
        seed_user_turns(&chat, 1, "a1").await;
        let (tx, rx) = oneshot::channel();
        handle.send(SessionCommand::Compact {
            focus: None,
            respond_to: tx,
        });
        assert_eq!(
            timeout(Duration::from_secs(2), rx).await.unwrap().unwrap(),
            Ok(true)
        );
        let items = chat.items().await.unwrap();
        assert!(items.iter().any(|item| matches!(
            item,
            ConversationItem::SystemReminder(r)
                if r.content.contains(AGENTS_MD_COMPACTION_PREFIX) && r.content.contains(marker)
        )));
    }

    #[tokio::test]
    async fn compact_reinjects_running_background_task() {
        let dir = tempfile::tempdir().unwrap();
        let chat = ChatStateHandle::spawn(dir.path().join("s.jsonl"), "sys".into())
            .await
            .unwrap();
        let (sampler, _) = scripted_handle(vec![completed_text(&"valid summary ".repeat(50))]);
        let handle = crate::AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            AgentDefinition::builtin(),
            sampler,
            chat.clone(),
            Arc::new(AtomicPermission::deny_by_default()),
            test_wiring(),
        );
        let bridge = handle.test_bridge().expect("session bridge");
        let id = bridge.tasks.insert(tools::BackgroundTask {
            command: "cargo test".into(),
            pgid: 1,
            output: Arc::new(std::sync::Mutex::new(String::new())),
            status: Arc::new(std::sync::Mutex::new(tools::TaskStatus::Running)),
            notify: Arc::new(Notify::new()),
            waiter: std::sync::Mutex::new(None),
            pump: std::sync::Mutex::new(None),
            completed_seq: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            active_waiters: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        });
        seed_user_turns(&chat, 1, "a1").await;
        let (tx, rx) = oneshot::channel();
        handle.send(SessionCommand::Compact {
            focus: None,
            respond_to: tx,
        });
        assert_eq!(
            timeout(Duration::from_secs(2), rx).await.unwrap().unwrap(),
            Ok(true)
        );
        let items = chat.items().await.unwrap();
        assert!(items.iter().any(|item| matches!(
            item,
            ConversationItem::SystemReminder(r)
                if r.content.contains(RUNTIME_COMPACTION_PREFIX)
                    && r.content.contains(&id)
                    && r.content.contains("cargo test")
        )));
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
    fn unterminated_leading_analysis_is_degenerate() {
        for prefix in ["<analysis>", "<summary>\n<analysis>"] {
            let raw = format!("{prefix}{}", "unfinished reasoning ".repeat(30));
            assert!(is_degenerate_summary(&raw));
        }
        let literal = format!(
            "<summary>Useful summary {} <analysis> is a literal tag.</summary>",
            "x".repeat(500)
        );
        assert!(!is_degenerate_summary(&literal));
    }

    #[test]
    fn short_summary_is_degenerate() {
        assert!(is_degenerate_summary("ok"));
        assert!(is_degenerate_summary("<summary>ok</summary>"));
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
                vec![protocol::ToolCall {
                    id: "old".into(),
                    name: "bash".into(),
                    arguments: "{}".into(),
                }],
            ),
            ConversationItem::tool_result("old", "Y".repeat(200)),
            ConversationItem::assistant(
                "",
                vec![protocol::ToolCall {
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
                vec![protocol::ToolCall {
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

    fn completed_text(text: &str) -> ScriptedResponse {
        ScriptedResponse::Events(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant(text, vec![]),
        }])
    }

    fn context_overflow_error() -> SamplingError {
        SamplingError::Api {
            status: 400,
            message: "prompt is too long for this model".into(),
            error_code: Some("context_length_exceeded".into()),
            should_retry: Some(false),
        }
    }

    fn test_wiring() -> crate::SessionWiring {
        crate::SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "grok-4",
        ))
    }

    async fn seed_user_turns(chat: &ChatStateHandle, n: usize, assistant_content: &str) {
        for i in 1..=n {
            chat.push_user_message(format!("u{i}")).await.unwrap();
            chat.push_assistant(AssistantItem {
                content: assistant_content.to_string(),
                tool_calls: vec![],
                created_at: None,
            })
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn degenerate_summary_three_times_fails_closed_without_rewriting_history() {
        let dir = tempfile::tempdir().unwrap();
        let chat = ChatStateHandle::spawn(dir.path().join("s.jsonl"), "sys".into())
            .await
            .unwrap();
        let (sampler, _) = scripted_handle((0..9).map(|_| completed_text("ok")).collect());
        let handle = crate::AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            AgentDefinition::builtin(),
            sampler,
            chat.clone(),
            Arc::new(AtomicPermission::deny_by_default()),
            test_wiring(),
        );
        chat.push_user_message("u1".into()).await.unwrap();
        chat.push_assistant(AssistantItem {
            content: "a1".into(),
            tool_calls: vec![],
            created_at: None,
        })
        .await
        .unwrap();
        let before = chat.items().await.unwrap();
        let (tx, rx) = oneshot::channel();
        handle.send(SessionCommand::Compact {
            focus: None,
            respond_to: tx,
        });
        let result = timeout(Duration::from_secs(2), rx)
            .await
            .expect("compact oneshot timed out")
            .unwrap();
        assert!(
            result.is_err(),
            "degenerate summaries must fail closed: {result:?}"
        );
        assert_eq!(chat.items().await.unwrap(), before);
        assert!(!before.iter().any(|item| matches!(
            item,
            ConversationItem::SystemReminder(r) if r.content.starts_with(CONTINUATION_PREFIX)
        )));
        assert!(!chat.items().await.unwrap().iter().any(|item| matches!(
            item,
            ConversationItem::SystemReminder(r) if r.content.starts_with(CONTINUATION_PREFIX)
        )));
    }

    #[tokio::test]
    async fn unterminated_analysis_fails_closed_without_rewriting_history() {
        let dir = tempfile::tempdir().unwrap();
        let chat = ChatStateHandle::spawn(dir.path().join("s.jsonl"), "sys".into())
            .await
            .unwrap();
        let (sampler, _) = scripted_handle(
            (0..9)
                .map(|_| {
                    completed_text(&format!("<analysis>{}", "unfinished reasoning ".repeat(30)))
                })
                .collect(),
        );
        let handle = crate::AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            AgentDefinition::builtin(),
            sampler,
            chat.clone(),
            Arc::new(AtomicPermission::deny_by_default()),
            test_wiring(),
        );
        chat.push_user_message("u1".into()).await.unwrap();
        chat.push_assistant(AssistantItem {
            content: "a1".into(),
            tool_calls: vec![],
            created_at: None,
        })
        .await
        .unwrap();
        let before = chat.items().await.unwrap();
        let (tx, rx) = oneshot::channel();
        handle.send(SessionCommand::Compact {
            focus: None,
            respond_to: tx,
        });
        let result = timeout(Duration::from_secs(2), rx)
            .await
            .expect("compact oneshot timed out")
            .unwrap();
        assert!(
            result.is_err(),
            "degenerate summaries must fail closed: {result:?}"
        );
        assert_eq!(chat.items().await.unwrap(), before);
        assert!(!before.iter().any(|item| matches!(
            item,
            ConversationItem::SystemReminder(r) if r.content.starts_with(CONTINUATION_PREFIX)
        )));
        assert!(!chat.items().await.unwrap().iter().any(|item| matches!(
            item,
            ConversationItem::SystemReminder(r) if r.content.starts_with(CONTINUATION_PREFIX)
        )));
    }

    #[tokio::test]
    async fn overflow_reaches_quarter_budget_before_failing() {
        let dir = tempfile::tempdir().unwrap();
        let chat = ChatStateHandle::spawn(dir.path().join("s.jsonl"), "sys".into())
            .await
            .unwrap();
        let mut scripts: Vec<_> = (0..3)
            .map(|_| {
                ScriptedResponse::Events(vec![SamplingEvent::Error {
                    request_id: String::new(),
                    error: context_overflow_error(),
                }])
            })
            .collect();
        scripts.push(completed_text(&"valid summary ".repeat(50)));
        let (sampler, probe) = scripted_handle(scripts);
        let handle = crate::AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            AgentDefinition::builtin(),
            sampler,
            chat.clone(),
            Arc::new(AtomicPermission::deny_by_default()),
            test_wiring(),
        );
        seed_user_turns(&chat, 2, "previous work").await;
        let (tx, rx) = oneshot::channel();
        handle.send(SessionCommand::Compact {
            focus: None,
            respond_to: tx,
        });
        assert_eq!(
            timeout(Duration::from_secs(2), rx).await.unwrap().unwrap(),
            Ok(true)
        );
        assert_eq!(probe.submits.load(Ordering::SeqCst), 4);
        let items = chat.items().await.unwrap();
        assert!(items[1].is_environment_context());
        assert!(items.iter().any(|item| matches!(
            item,
            ConversationItem::User(u) if u.content == "u2"
        )));
        assert!(items.iter().any(|item| matches!(
            item,
            ConversationItem::Assistant(a) if a.content == "previous work"
        )));
        assert!(items.iter().any(|item| matches!(
            item,
            ConversationItem::SystemReminder(r) if r.content.contains("valid summary")
        )));
    }

    #[tokio::test]
    async fn auto_compact_failure_suppresses_retry_and_samples_uncompressed() {
        let dir = tempfile::tempdir().unwrap();
        let chat = ChatStateHandle::spawn(dir.path().join("s.jsonl"), "sys".into())
            .await
            .unwrap();
        let overflow_event = || {
            ScriptedResponse::Events(vec![SamplingEvent::Error {
                request_id: String::new(),
                error: context_overflow_error(),
            }])
        };
        let (sampler, probe) = scripted_handle_with_limits(
            vec![
                overflow_event(),
                overflow_event(),
                overflow_event(),
                overflow_event(),
                overflow_event(),
                completed_text("after fail"),
            ],
            64,
            8,
        );
        let handle = crate::AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            AgentDefinition::builtin(),
            sampler,
            chat.clone(),
            Arc::new(AtomicPermission::deny_by_default()),
            test_wiring(),
        );
        seed_user_turns(&chat, 5, &"x".repeat(400)).await;
        let (tx, rx) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            prompt_id: "go".into(),
            text: "go".into(),
            respond_to: tx,
        });
        assert_eq!(
            timeout(Duration::from_secs(2), rx).await.unwrap().unwrap(),
            TurnOutcome::Completed {
                final_text: "after fail".into()
            }
        );
        let items = chat.items().await.unwrap();
        assert!(items
            .iter()
            .any(|item| matches!(item, ConversationItem::User(u) if u.content == "u1")));
        assert!(!items.iter().any(|item| matches!(
            item,
            ConversationItem::SystemReminder(r) if r.content.starts_with(CONTINUATION_PREFIX)
        )));
        assert_eq!(probe.submits.load(Ordering::SeqCst), 6);
    }

    #[tokio::test]
    async fn compact_keeps_last_session_meta_title() {
        let dir = tempfile::tempdir().unwrap();
        let chat = ChatStateHandle::spawn(dir.path().join("s.jsonl"), "sys".into())
            .await
            .unwrap();
        let (sampler, _) = scripted_handle(vec![completed_text(&"valid summary ".repeat(50))]);
        let handle = crate::AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            AgentDefinition::builtin(),
            sampler,
            chat.clone(),
            Arc::new(AtomicPermission::deny_by_default()),
            test_wiring(),
        );
        chat.push_user_message("hello".into()).await.unwrap();
        chat.push_assistant(AssistantItem {
            content: "a1".into(),
            tool_calls: vec![],
            created_at: None,
        })
        .await
        .unwrap();
        chat.push_item(ConversationItem::SessionMeta(protocol::SessionMetaItem {
            title: Some("Old title".into()),
            manual: true,
        }))
        .await
        .unwrap();
        chat.push_user_message("u2".into()).await.unwrap();
        chat.push_assistant(AssistantItem {
            content: "a2".into(),
            tool_calls: vec![],
            created_at: None,
        })
        .await
        .unwrap();
        chat.push_item(ConversationItem::SessionMeta(protocol::SessionMetaItem {
            title: Some("Fix picker wrap".into()),
            manual: true,
        }))
        .await
        .unwrap();

        let (tx, rx) = oneshot::channel();
        handle.send(SessionCommand::Compact {
            focus: None,
            respond_to: tx,
        });
        assert_eq!(
            timeout(Duration::from_secs(2), rx).await.unwrap().unwrap(),
            Ok(true)
        );

        let items = chat.items().await.unwrap();
        assert!(matches!(&items[0], ConversationItem::System(_)));
        assert!(
            items[1].is_environment_context(),
            "env must stay immediately after system: {items:?}"
        );
        let metas: Vec<_> = items
            .iter()
            .filter_map(|item| match item {
                ConversationItem::SessionMeta(meta) => Some(meta),
                _ => None,
            })
            .collect();
        assert_eq!(
            metas
                .iter()
                .map(|meta| meta.title.as_deref())
                .collect::<Vec<_>>(),
            vec![Some("Old title"), Some("Fix picker wrap")]
        );
        assert!(matches!(&items[2], ConversationItem::SessionMeta(_)));
        assert!(matches!(&items[3], ConversationItem::SessionMeta(_)));
        assert_eq!(
            metas.last().and_then(|meta| meta.title.as_deref()),
            Some("Fix picker wrap")
        );

        let jsonl = std::fs::read_to_string(chat.path()).unwrap();
        assert!(
            jsonl.contains(r#""type":"session_meta""#),
            "compacted JSONL must keep session_meta: {jsonl}"
        );
        assert!(
            jsonl.contains("Fix picker wrap"),
            "compacted JSONL must keep last meta title: {jsonl}"
        );
        assert_eq!(
            chat::session_picker_title(&chat.path()).as_deref(),
            Some("Fix picker wrap")
        );
    }

    #[tokio::test]
    async fn compact_keeps_session_meta_renamed_after_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let chat = ChatStateHandle::spawn(dir.path().join("s.jsonl"), "sys".into())
            .await
            .unwrap();
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let (sampler, _) = scripted_handle(vec![ScriptedResponse::Gated {
            started: started.clone(),
            release: release.clone(),
            events: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("valid summary ".repeat(50), vec![]),
            }],
        }]);
        let handle = crate::AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            AgentDefinition::builtin(),
            sampler,
            chat.clone(),
            Arc::new(AtomicPermission::deny_by_default()),
            test_wiring(),
        );
        chat.push_user_message("hello".into()).await.unwrap();
        chat.push_assistant(AssistantItem {
            content: "a1".into(),
            tool_calls: vec![],
            created_at: None,
        })
        .await
        .unwrap();
        chat.push_item(ConversationItem::SessionMeta(protocol::SessionMetaItem {
            title: Some("Old title".into()),
            manual: true,
        }))
        .await
        .unwrap();

        let (tx, rx) = oneshot::channel();
        handle.send(SessionCommand::Compact {
            focus: None,
            respond_to: tx,
        });
        timeout(Duration::from_secs(2), started.notified())
            .await
            .expect("compact should start sampling");
        chat.push_item(ConversationItem::SessionMeta(protocol::SessionMetaItem {
            title: Some("Renamed during compact".into()),
            manual: true,
        }))
        .await
        .unwrap();
        release.notify_one();
        assert_eq!(
            timeout(Duration::from_secs(2), rx).await.unwrap().unwrap(),
            Ok(true)
        );

        let items = chat.items().await.unwrap();
        let titles: Vec<_> = items
            .iter()
            .filter_map(|item| match item {
                ConversationItem::SessionMeta(meta) => meta.title.as_deref(),
                _ => None,
            })
            .collect();
        assert!(
            titles.contains(&"Renamed during compact"),
            "compact must keep the rename pushed after snapshot: {titles:?}"
        );
        assert_eq!(
            chat::session_picker_title(&chat.path()).as_deref(),
            Some("Renamed during compact")
        );
    }
}
