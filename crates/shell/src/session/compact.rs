use std::collections::{BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Instant;

use chat::{
    assemble_compacted_history_with, drop_extra_compaction_reminders, estimate_items_tokens,
    fit_conversation_to_budget, fit_skeleton_working_tail, is_compactable, last_turn_anchor_index,
    prepare_compact_history_excluding, prepare_lossy_history, ChatError, CompactAssembleError,
    CompactAssembleOptions, CompactCommitBudget, CompactSnapshot, WORKING_TAIL_TOKEN_BUDGET,
};
use protocol::{ConversationItem, ConversationRequest, ProviderScope, ToolChoice};
use sampler::{estimate_request_token_budget, SamplingPermit};
use tokio_util::sync::CancellationToken;
use tools::{parse_agents_md_discovery_reminder, TaskRecordSnapshot, AGENTS_MD_FILENAME};

use super::events::{CompactionSummaryOp, CompactionTerminal};
use super::turn::{drain_sample, fail_content_budget, CurrentRequestGuard, SampleOut};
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
pub const SUMMARY_BUDGET_RESERVE_TOKENS: u64 = 32_768;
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

/// Injected failure for one compaction lifecycle send. Empty script entries pass through.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompactionNotifyFault {
    Budget,
    Closed,
}

static NOTIFY_SCRIPTS: LazyLock<Mutex<HashMap<String, VecDeque<Option<CompactionNotifyFault>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static IDENTITY_FAULTS: AtomicUsize = AtomicUsize::new(0);

/// Test seam. Compaction lifecycle sends for `session_id` use this script, then real delivery resumes.
/// An empty script clears that session only, so parallel tests cannot pop each other's faults.
pub fn script_compaction_notify_faults(
    session_id: &str,
    script: Vec<Option<CompactionNotifyFault>>,
) {
    let mut scripts = NOTIFY_SCRIPTS
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if script.is_empty() {
        scripts.remove(session_id);
    } else {
        scripts.insert(session_id.to_string(), VecDeque::from(script));
    }
}

/// Test seam. The next `display_id(Compaction)` allocations fail before a lifecycle starts.
pub fn fail_next_compaction_identity(count: usize) {
    IDENTITY_FAULTS.store(count, Ordering::SeqCst);
}

fn scripted_notify_fault(session_id: &str) -> Result<(), CompactionNotifyFault> {
    let mut scripts = NOTIFY_SCRIPTS
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let Some(queue) = scripts.get_mut(session_id) else {
        return Ok(());
    };
    let next = queue.pop_front();
    if queue.is_empty() {
        scripts.remove(session_id);
    }
    match next {
        Some(Some(fault)) => Err(fault),
        Some(None) | None => Ok(()),
    }
}

fn consume_identity_fault() -> bool {
    IDENTITY_FAULTS
        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |count| {
            count.checked_sub(1)
        })
        .is_ok()
}

pub(crate) enum CompactOutcome {
    Compacted {
        before_tokens: u64,
        after_tokens: u64,
        request_tokens: u64,
        retained_summary: Option<String>,
    },
    NothingToCompact,
    Cancelled,
    Failed {
        message: String,
        kind: CompactFailKind,
    },
    /// Commit or lifecycle receipt is not a clean success. `committed` is set
    /// only after `commit_compact` has already returned.
    /// `terminal_undelivered` means the client still has no terminal, so the
    /// connection must close instead of staying on `in_progress`.
    Unconfirmed {
        id: String,
        message: String,
        committed: bool,
        terminal_undelivered: bool,
    },
}

/// Present in the command or turn error when the terminal notification never left.
pub const COMPACTION_TERMINAL_UNDELIVERED: &str = "compaction terminal undelivered";

pub async fn compact_chat(
    ctx: &TurnCtx,
    cancel: &CancellationToken,
    focus: Option<&str>,
    tools: &tools::ToolSnapshot,
    extension_context: &str,
    images_omitted_emitted: &AtomicBool,
    permit: Option<&SamplingPermit>,
) -> Result<CompactOutcome, ChatError> {
    let snapshot = ctx.chat.snapshot_for_compact().await?;
    let items = snapshot.items.clone();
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
    if consume_identity_fault() {
        return Ok(CompactOutcome::Failed {
            message: "compaction identity failed".into(),
            kind: CompactFailKind::Transient,
        });
    }
    let before_tokens = estimated_context_tokens(ctx, tools, extension_context).await?;
    let super::events::DisplayAllocation {
        id,
        source,
        reservation,
        sender,
    } = match ctx.events.display_id(protocol::DisplayKind::Compaction) {
        Ok(pair) => pair,
        Err(message) => {
            return Ok(CompactOutcome::Failed {
                message: format!("compaction identity failed: {message}"),
                kind: CompactFailKind::Transient,
            });
        }
    };
    let epoch = source.history_epoch;
    if let Err(fault) = deliver_compaction_reserved(
        ctx,
        &sender,
        cancel,
        SessionEvent::CompactionStarted {
            id: id.clone(),
            source,
            epoch,
        },
        reservation,
    ) {
        return Ok(CompactOutcome::Failed {
            message: notify_message(fault).into(),
            kind: CompactFailKind::Transient,
        });
    }
    let guard = SessionOperationGuard::start(ctx.events.clone(), SessionOperation::Compacting);
    let result = compact_full_replace(
        ctx,
        cancel,
        focus,
        CompactHistory {
            snapshot,
            items,
            before_tokens,
        },
        CompactionTools {
            tools,
            extension_context,
        },
        images_omitted_emitted,
        permit,
    )
    .await;
    drop(guard);
    let epoch = ctx.events.history_epoch();
    match result {
        Ok(CompactOutcome::Compacted {
            before_tokens,
            after_tokens,
            request_tokens,
            retained_summary,
        }) => {
            if let Some(summary) = retained_summary.as_ref() {
                if let Err(fault) = deliver_compaction(
                    ctx,
                    cancel,
                    SessionEvent::CompactionSummary {
                        id: id.clone(),
                        text: summary.clone(),
                        op: CompactionSummaryOp::Replace,
                        epoch,
                    },
                ) {
                    return Ok(unconfirmed_receipt(ctx, cancel, id, epoch, fault));
                }
            }
            if let Err(fault) = deliver_compaction(
                ctx,
                cancel,
                SessionEvent::CompactionFinished {
                    id: id.clone(),
                    status: CompactionTerminal::Completed,
                    error: None,
                    epoch,
                },
            ) {
                return Ok(unconfirmed_receipt(ctx, cancel, id, epoch, fault));
            }
            let _ = ctx.events.send(SessionEvent::CompactionCompleted {
                elapsed: started_at.elapsed(),
                before_tokens,
                after_tokens,
            });
            Ok(CompactOutcome::Compacted {
                before_tokens,
                after_tokens,
                request_tokens,
                retained_summary,
            })
        }
        Ok(CompactOutcome::Failed { message, kind }) => Ok(finish_known(
            ctx,
            cancel,
            id,
            epoch,
            CompactionTerminal::Failed,
            Some(message.clone()),
            CompactOutcome::Failed { message, kind },
        )),
        Ok(CompactOutcome::Cancelled) => Ok(finish_known(
            ctx,
            cancel,
            id,
            epoch,
            CompactionTerminal::Cancelled,
            None,
            CompactOutcome::Cancelled,
        )),
        Ok(CompactOutcome::NothingToCompact) => Ok(CompactOutcome::NothingToCompact),
        Ok(outcome @ CompactOutcome::Unconfirmed { .. }) => Ok(outcome),
        Err(error) => {
            let message = error.to_string();
            match finish_known(
                ctx,
                cancel,
                id,
                epoch,
                CompactionTerminal::Failed,
                Some(message.clone()),
                CompactOutcome::Failed {
                    message,
                    kind: CompactFailKind::Transient,
                },
            ) {
                CompactOutcome::Failed { .. } => Err(error),
                other => Ok(other),
            }
        }
    }
}

fn finish_known(
    ctx: &TurnCtx,
    cancel: &CancellationToken,
    id: String,
    epoch: u64,
    status: CompactionTerminal,
    error: Option<String>,
    confirmed: CompactOutcome,
) -> CompactOutcome {
    let detail = error.clone().unwrap_or_else(|| match status {
        CompactionTerminal::Cancelled => "compact cancelled".into(),
        CompactionTerminal::Failed => "compaction failed".into(),
        CompactionTerminal::Completed => "compaction completed".into(),
    });
    match deliver_compaction(
        ctx,
        cancel,
        SessionEvent::CompactionFinished {
            id: id.clone(),
            status,
            error,
            epoch,
        },
    ) {
        Ok(()) => confirmed,
        Err(fault) => CompactOutcome::Unconfirmed {
            id,
            message: format!("{detail}; {}", notify_message(fault)),
            committed: false,
            terminal_undelivered: true,
        },
    }
}

/// Summary or completed terminal did not land. Try one non-completed terminal
/// so the client is not left on `in_progress`, and keep the same operation id.
fn unconfirmed_receipt(
    ctx: &TurnCtx,
    cancel: &CancellationToken,
    id: String,
    epoch: u64,
    fault: CompactionNotifyFault,
) -> CompactOutcome {
    let message = format!("compaction receipt unconfirmed: {}", notify_message(fault));
    let (message, terminal_undelivered) = match deliver_compaction(
        ctx,
        cancel,
        SessionEvent::CompactionFinished {
            id: id.clone(),
            status: CompactionTerminal::Failed,
            error: Some(message.clone()),
            epoch,
        },
    ) {
        Ok(()) => (message, false),
        Err(terminal) => (format!("{message}; {}", notify_message(terminal)), true),
    };
    CompactOutcome::Unconfirmed {
        id,
        message,
        committed: true,
        terminal_undelivered,
    }
}

pub(crate) fn format_unconfirmed(
    id: String,
    message: String,
    terminal_undelivered: bool,
) -> String {
    let mut text = format!("{message}; operation {id}");
    if terminal_undelivered {
        text.push_str("; ");
        text.push_str(COMPACTION_TERMINAL_UNDELIVERED);
    }
    text
}

fn notify_message(fault: CompactionNotifyFault) -> &'static str {
    match fault {
        CompactionNotifyFault::Budget => "content budget exceeded",
        CompactionNotifyFault::Closed => "compaction notification closed",
    }
}

fn deliver_compaction(
    ctx: &TurnCtx,
    cancel: &CancellationToken,
    event: SessionEvent,
) -> Result<(), CompactionNotifyFault> {
    deliver_compaction_reserved(ctx, &ctx.events, cancel, event, None)
}

fn deliver_compaction_reserved(
    ctx: &TurnCtx,
    events: &SessionEventSender,
    cancel: &CancellationToken,
    event: SessionEvent,
    reservation: Option<protocol::ContentReservation>,
) -> Result<(), CompactionNotifyFault> {
    if let Err(fault) = scripted_notify_fault(&ctx.executor_session_id) {
        if fault == CompactionNotifyFault::Budget {
            fail_content_budget(ctx, cancel);
        }
        return Err(fault);
    }
    let mut failure = None;
    let sent = match reservation {
        Some(hold) => events.send_with_reservations(event, vec![hold], &mut failure),
        None => events
            .send(event)
            .map_err(|error| error.store(&mut failure)),
    };
    match sent {
        Ok(()) => Ok(()),
        Err(error) if error.is_budget() => {
            fail_content_budget(ctx, cancel);
            Err(CompactionNotifyFault::Budget)
        }
        Err(_) => Err(CompactionNotifyFault::Closed),
    }
}

async fn estimated_context_tokens(
    ctx: &TurnCtx,
    tools: &tools::ToolSnapshot,
    extension_context: &str,
) -> Result<u64, ChatError> {
    let chat_request = ctx
        .chat
        .build_request_with_extension_context_budget(
            tools.definitions(),
            ctx.provider_scope.clone(),
            extension_context.to_string(),
            ctx.events.budget(),
        )
        .await?;
    let mut request = chat_request
        .request
        .into_builder()
        .map_err(|_| ChatError::ContentBudgetExceeded)?;
    request
        .filter_images(ctx.accepts_images)
        .map_err(|_| ChatError::ContentBudgetExceeded)?;
    let estimate = estimate_request_token_budget(&request);
    Ok(compact_decision_tokens(
        ctx.accepts_images,
        chat_request
            .ledger
            .effective_input_tokens(estimate.input_tokens()),
        estimate,
    ))
}

fn estimate_candidate_request_tokens(
    items: &[ConversationItem],
    tools: &tools::ToolSnapshot,
    extension_context: &str,
    provider_scope: &ProviderScope,
    accepts_images: bool,
) -> u64 {
    let mut items = items.to_vec();
    chat::attach_extension_context(&mut items, extension_context);
    let filtered = protocol::filter_images_for_model(&items, accepts_images);
    let request =
        ConversationRequest::new(provider_scope.clone(), filtered.items, tools.definitions());
    estimate_request_token_budget(&request).input_tokens()
}

#[derive(Clone, Copy)]
enum CompactInputStage {
    Verbatim,
    Fitted,
    Lossy,
}

impl CompactInputStage {
    fn next(self) -> Option<Self> {
        match self {
            Self::Verbatim => Some(Self::Fitted),
            Self::Fitted => Some(Self::Lossy),
            Self::Lossy => None,
        }
    }
}

fn with_prompt(
    mut history: Vec<ConversationItem>,
    prompt: &ConversationItem,
) -> Vec<ConversationItem> {
    history.push(prompt.clone());
    history
}

fn item_notice_seq(item: &ConversationItem) -> Option<u64> {
    match item {
        ConversationItem::BackgroundTaskNotice(notice) => Some(notice.notice_seq),
        ConversationItem::AgentMessage(msg) => Some(msg.notice_seq),
        _ => None,
    }
}

/// Only notices scheduled to survive verbatim belong outside the summary.
fn summarizer_source(
    items: &[ConversationItem],
    retained_notices: &BTreeSet<u64>,
) -> Vec<ConversationItem> {
    items
        .iter()
        .filter(|item| {
            if let Some(seq) = item_notice_seq(item) {
                !retained_notices.contains(&seq)
            } else {
                true
            }
        })
        .cloned()
        .collect()
}

fn compact_stage_items(
    stage: CompactInputStage,
    history: &[ConversationItem],
    prompt: &ConversationItem,
    context_window: u64,
    tool_tokens: u64,
    required_notices: &[ConversationItem],
) -> Vec<ConversationItem> {
    if matches!(stage, CompactInputStage::Verbatim) {
        return with_prompt(history.to_vec(), prompt);
    }
    // Notices omitted from the successor tail must reach every successful
    // summarizer stage, even when the rest of its input needs lossy fitting.
    let required_sequences: BTreeSet<u64> = required_notices
        .iter()
        .filter_map(item_notice_seq)
        .collect();
    let history: Vec<ConversationItem> = history
        .iter()
        .filter(|item| {
            if let Some(seq) = item_notice_seq(item) {
                !required_sequences.contains(&seq)
            } else {
                true
            }
        })
        .cloned()
        .collect();
    let reserved_tokens = tool_tokens.saturating_add(estimate_items_tokens(required_notices));
    let (history, budget) = match stage {
        CompactInputStage::Fitted => (
            history,
            compact_input_budget(context_window, reserved_tokens),
        ),
        CompactInputStage::Lossy => (
            prepare_lossy_history(history),
            lossy_input_budget(context_window, reserved_tokens),
        ),
        CompactInputStage::Verbatim => unreachable!("handled above"),
    };
    let mut fitted = fit_conversation_to_budget(history, budget);
    fitted.extend_from_slice(required_notices);
    with_prompt(fitted, prompt)
}

fn estimate_compaction_tool_tokens(
    provider_scope: &ProviderScope,
    tools: &[protocol::ToolSpec],
) -> u64 {
    if tools.is_empty() {
        return 0;
    }
    let request = ConversationRequest::new(provider_scope.clone(), Vec::new(), tools.to_vec());
    estimate_request_token_budget(&request).input_tokens()
}

fn compact_summarizer_request(
    provider_scope: &ProviderScope,
    items: Vec<ConversationItem>,
    tools: Vec<protocol::ToolSpec>,
) -> ConversationRequest {
    let mut request = ConversationRequest::new(provider_scope.clone(), items, tools);
    request.tool_choice = ToolChoice::None;
    request
}

struct CompactHistory {
    snapshot: CompactSnapshot,
    items: chat::HistorySnapshot,
    before_tokens: u64,
}

struct CompactionTools<'a> {
    tools: &'a tools::ToolSnapshot,
    extension_context: &'a str,
}

async fn compact_full_replace(
    ctx: &TurnCtx,
    cancel: &CancellationToken,
    focus: Option<&str>,
    history: CompactHistory,
    inputs: CompactionTools<'_>,
    images_omitted_emitted: &AtomicBool,
    permit: Option<&SamplingPermit>,
) -> Result<CompactOutcome, ChatError> {
    let CompactionTools {
        tools,
        extension_context,
    } = inputs;
    let CompactHistory {
        snapshot,
        items,
        before_tokens,
    } = history;
    if cancel.is_cancelled() {
        return Ok(CompactOutcome::Cancelled);
    }
    let excluded = ctx.chat.excluded_prompt_indexes().await?;
    let context_window = ctx.sampler.context_window();
    let (quiet_events, _quiet_rx) = session_event_channel();
    let prompt = ConversationItem::user(build_summarizer_prompt(focus));
    let tool_defs = tools.definitions();
    let tool_tokens = estimate_compaction_tool_tokens(&ctx.provider_scope, &tool_defs);
    let mut retained_notices: BTreeSet<u64> = last_turn_anchor_index(&items)
        .map(|index| chat::select_working_tail(&items[index + 1..], WORKING_TAIL_TOKEN_BUDGET))
        .unwrap_or_default()
        .into_iter()
        .filter_map(|item| item_notice_seq(&item))
        .collect();
    let (fitted, agents_paths) = loop {
        let required_notices: Vec<ConversationItem> = last_turn_anchor_index(&items)
            .map(|index| &items[index + 1..])
            .unwrap_or_default()
            .iter()
            .filter(|item| {
                if let Some(seq) = item_notice_seq(item) {
                    !retained_notices.contains(&seq)
                } else {
                    false
                }
            })
            .cloned()
            .collect();
        let summary_filter = protocol::filter_images_for_model(
            &prepare_compact_history_excluding(
                summarizer_source(&items, &retained_notices),
                &excluded,
            ),
            ctx.accepts_images,
        );
        let summary_omitted = summary_filter.omitted;
        let summary_history = summary_filter.items;
        let mut last_error: Option<String> = None;
        let mut last_failure_was_overflow = false;
        let mut cleaned = None;
        let mut stage = Some(CompactInputStage::Verbatim);

        'stages: while let Some(current) = stage {
            if cancel.is_cancelled() {
                return Ok(CompactOutcome::Cancelled);
            }
            let request_items = compact_stage_items(
                current,
                &summary_history,
                &prompt,
                context_window,
                tool_tokens,
                &required_notices,
            );
            let mut request =
                compact_summarizer_request(&ctx.provider_scope, request_items, tool_defs.clone());
            if let Some(path) = ctx.chat.persistent_path() {
                if let Some(file_name) = path.file_name().and_then(|name| name.to_str()) {
                    request.image_root = Some(path.with_file_name(format!("{file_name}.images")));
                }
            }
            if estimate_request_token_budget(&request).input_tokens() > context_window {
                last_failure_was_overflow = true;
                stage = current.next();
                if stage.is_none() {
                    return Ok(CompactOutcome::Failed {
                        message: last_error.unwrap_or_else(|| {
                            "compaction failed: compact input exceeds context window".into()
                        }),
                        kind: CompactFailKind::Size,
                    });
                }
                continue;
            }

            // Stage producers above remain a separate preallocation boundary.
            // Adoption owns this actual request through all retries and queues.
            let budget = ctx.events.budget();
            let mut request = protocol::RequestBuilder::adopt(request, budget.as_ref())
                .map_err(|_| ChatError::ContentBudgetExceeded)?;
            super::turn::stamp_reasoning(&mut request, ctx)
                .map_err(|_| ChatError::ContentBudgetExceeded)?;
            if let Some(permit) = permit {
                request
                    .set_route(permit.replay_scope())
                    .map_err(|_| ChatError::ContentBudgetExceeded)?;
            }
            let request = request.freeze();
            let mut attempt = 0;
            while attempt < MAX_SUMMARY_ATTEMPTS {
                attempt += 1;
                if cancel.is_cancelled() {
                    return Ok(CompactOutcome::Cancelled);
                }
                let request_id = uuid::Uuid::now_v7().to_string();
                let current_guard =
                    CurrentRequestGuard::set(ctx.compact.active_request_id(), request_id.clone());
                if summary_omitted {
                    emit_images_omitted_once(&ctx.events, images_omitted_emitted);
                }
                if let Err(error) =
                    ctx.sampler
                        .submit_for_turn(request_id.clone(), request.clone(), None, permit)
                {
                    if error == sampler::SamplingAccessError::ContentBudgetExceeded {
                        fail_content_budget(ctx, cancel);
                    }
                    return Ok(CompactOutcome::Failed {
                        message: error.to_string(),
                        kind: CompactFailKind::Transient,
                    });
                }
                let sampled = drain_sample(
                    ctx.sampler.clone(),
                    ctx.sampler_events.clone(),
                    &quiet_events,
                    cancel,
                    &request_id,
                    None,
                )
                .await;
                drop(current_guard);
                match sampled {
                    SampleOut::Outcome(TurnOutcome::Cancelled)
                    | SampleOut::Error(sampler::SamplingError::Cancelled) => {
                        return Ok(CompactOutcome::Cancelled);
                    }
                    SampleOut::Error(error) if error.is_context_overflow_hint() => {
                        last_error = Some(error.to_string());
                        last_failure_was_overflow = true;
                        break;
                    }
                    SampleOut::Response { response, .. } => {
                        if !response.tool_calls().is_empty() {
                            last_error = Some("compaction failed: empty summary".into());
                            last_failure_was_overflow = false;
                            if !wait_compact_retry(cancel).await {
                                return Ok(CompactOutcome::Cancelled);
                            }
                            continue;
                        }
                        let text = response.text();
                        if text.is_empty() || is_degenerate_summary(&text) {
                            last_error = Some("compaction failed: empty summary".into());
                            last_failure_was_overflow = false;
                            if !wait_compact_retry(cancel).await {
                                return Ok(CompactOutcome::Cancelled);
                            }
                            continue;
                        }
                        cleaned = Some(format_compact_summary(&text));
                        break 'stages;
                    }
                    SampleOut::Error(error) => {
                        last_error = Some(error.to_string());
                        last_failure_was_overflow = false;
                        if !wait_compact_retry(cancel).await {
                            return Ok(CompactOutcome::Cancelled);
                        }
                    }
                    SampleOut::Outcome(TurnOutcome::Error { message }) => {
                        last_error = Some(message);
                        last_failure_was_overflow = false;
                        if !wait_compact_retry(cancel).await {
                            return Ok(CompactOutcome::Cancelled);
                        }
                    }
                    SampleOut::Outcome(_) => {
                        last_error = Some("compaction failed: empty summary".into());
                        last_failure_was_overflow = false;
                        if !wait_compact_retry(cancel).await {
                            return Ok(CompactOutcome::Cancelled);
                        }
                    }
                }
            }
            stage = current.next();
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

        let (extra_reminders, agents_paths) = compact_skeleton_reminders(ctx, &items).await;
        let anchor_index = last_turn_anchor_index(&items);
        let tail_source: Vec<ConversationItem> = items
            .iter()
            .enumerate()
            .filter(|(idx, item)| {
                if anchor_index == Some(*idx) {
                    return true;
                }
                if let Some(seq) = item_notice_seq(item) {
                    retained_notices.contains(&seq)
                } else {
                    true
                }
            })
            .map(|(_, item)| item)
            .cloned()
            .collect();
        let new_items = match assemble_compacted_history_with(
            &tail_source,
            &cleaned,
            CompactAssembleOptions {
                tail_token_budget: WORKING_TAIL_TOKEN_BUDGET,
                extra_reminders,
            },
        ) {
            Ok(mut new_items) => {
                new_items = chat::overlay_live_envelope(new_items, &items);
                let remote_ws = ctx.policy.policy.uses_remote_paths();
                let env_shell = if remote_ws && ctx.bridge.commands().is_native() {
                    tools::BackendShell::Unknown
                } else {
                    ctx.bridge.commands().shell_capability()
                };
                let environment = if remote_ws {
                    agent::render_current_remote_environment_context_with_shell(
                        &ctx.cwd, &env_shell,
                    )
                } else {
                    agent::render_current_environment_context_with_shell(&ctx.cwd, &env_shell)
                };
                protocol::apply_environment_context(&mut new_items, environment);
                new_items
            }
            Err(CompactAssembleError::MissingSystem) => {
                return Ok(CompactOutcome::Failed {
                    message: "compaction failed: no system message in conversation history".into(),
                    kind: CompactFailKind::Transient,
                });
            }
        };
        let mut fitted = new_items;
        let assembled_request_tokens = estimate_candidate_request_tokens(
            &fitted,
            tools,
            extension_context,
            &ctx.provider_scope,
            ctx.accepts_images,
        );
        if assembled_request_tokens > context_window {
            fitted = shrink_assembled_history(
                fitted,
                assembled_request_tokens,
                context_window,
                ctx.accepts_images,
            );
        }
        if estimate_candidate_request_tokens(
            &fitted,
            tools,
            extension_context,
            &ctx.provider_scope,
            ctx.accepts_images,
        ) > context_window
        {
            fitted = drop_extra_compaction_reminders(
                fitted,
                &[AGENTS_MD_COMPACTION_PREFIX, RUNTIME_COMPACTION_PREFIX],
            );
        }
        let lost_notices: BTreeSet<u64> = items
            .iter()
            .filter_map(|item| {
                item_notice_seq(item)
                    .filter(|seq| retained_notices.contains(seq) && !fitted.contains(item))
            })
            .collect();
        if !lost_notices.is_empty() {
            // Each retry moves every lost notice into the summary input. The set
            // strictly shrinks, bounding retries by the original retained notices.
            retained_notices.retain(|sequence| !lost_notices.contains(sequence));
            continue;
        }
        break (fitted, agents_paths);
    };
    if cancel.is_cancelled() {
        return Ok(CompactOutcome::Cancelled);
    }
    ctx.chat.capture_rewind_history(&items).await?;
    let tools_for_budget = tools.clone();
    let extension_for_budget = extension_context.to_string();
    let scope = ctx.provider_scope.clone();
    let accepts_images = ctx.accepts_images;
    // An irreducible skeleton may still exceed the window. Preserve its sticky
    // overflow handling while refusing concurrent additions beyond that budget.
    let candidate_tokens = estimate_candidate_request_tokens(
        &fitted,
        tools,
        extension_context,
        &ctx.provider_scope,
        ctx.accepts_images,
    );
    let budget = CompactCommitBudget {
        context_window: context_window.max(candidate_tokens),
        estimate: Arc::new(move |merged| {
            estimate_candidate_request_tokens(
                merged,
                &tools_for_budget,
                &extension_for_budget,
                &scope,
                accepts_images,
            )
        }),
    };
    let mut reads_ready = ctx.bridge.file_read_initialization().lock().await;
    if cancel.is_cancelled() {
        return Ok(CompactOutcome::Cancelled);
    }
    let committed = ctx.chat.commit_compact(snapshot, fitted, budget).await?;
    super::file_read_history::compact_file_reads(ctx, &committed, &mut reads_ready, cancel).await?;
    drop(reads_ready);
    ctx.events.set_history_epoch(committed.epoch);
    let retained_summary = committed.retained_summary;
    let committed = committed.items;
    if let Some(drainer) = &ctx.inbox_drainer {
        let surviving_ids: std::collections::HashSet<&str> = committed
            .iter()
            .filter_map(|item| match item {
                ConversationItem::AgentMessage(msg) => Some(msg.message_id.as_str()),
                _ => None,
            })
            .collect();
        let compacted_agent_message_ids: Vec<String> = items
            .iter()
            .filter_map(|item| match item {
                ConversationItem::AgentMessage(msg)
                    if !surviving_ids.contains(msg.message_id.as_str()) =>
                {
                    Some(msg.message_id.clone())
                }
                _ => None,
            })
            .collect();
        if !compacted_agent_message_ids.is_empty() {
            drainer.on_messages_compacted(&compacted_agent_message_ids);
        }
    }
    let request_tokens = estimate_candidate_request_tokens(
        &committed,
        tools,
        extension_context,
        &ctx.provider_scope,
        ctx.accepts_images,
    );
    ctx.bridge.on_agents_md_compaction();
    ctx.bridge
        .restore_agents_md_reminded(agents_paths_to_restore(&committed, agents_paths));
    ctx.emit_usage().await;
    let after_tokens = estimated_context_tokens(ctx, tools, extension_context)
        .await
        .unwrap_or(request_tokens);
    Ok(CompactOutcome::Compacted {
        before_tokens,
        after_tokens,
        request_tokens,
        retained_summary,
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
    if let Some(dir) = agent::tandrio_user_dir() {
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
        &ctx.bridge.tasks.record_snapshots(),
        &recent_file_labels(ctx).await,
    )
}

fn task_snapshot_line(task: &TaskRecordSnapshot) -> String {
    let status_str = match task.phase {
        tools::TaskPhase::Running => "running".to_string(),
        tools::TaskPhase::Draining => "draining".to_string(),
        tools::TaskPhase::Starting => "starting".to_string(),
        tools::TaskPhase::Terminal => match &task.termination {
            Some(tools::TerminationReason::Exited(c)) => format!("exit: {c}"),
            Some(tools::TerminationReason::Signaled(s)) => format!("signal: {s}"),
            Some(tools::TerminationReason::TimedOut) => "timed out".to_string(),
            Some(tools::TerminationReason::UserStopped) => "stopped by user".to_string(),
            Some(tools::TerminationReason::ModelStopped) => "stopped by model".to_string(),
            Some(tools::TerminationReason::SessionClosed) => "session closed".to_string(),
            Some(tools::TerminationReason::InterruptedOnRestart) => {
                "interrupted on restart".to_string()
            }
            Some(tools::TerminationReason::WaitError(_))
            | Some(tools::TerminationReason::Unknown)
            | None => "unknown".to_string(),
        },
    };
    let annotation = if !task.origin_branch_active {
        " [discarded branch]"
    } else if task.needs_model_delivery {
        " [undelivered]"
    } else {
        ""
    };
    format!(
        "- `{}` {status_str}{annotation} (`{}`)",
        task.id, task.command
    )
}

fn task_compaction_priority(task: &TaskRecordSnapshot) -> u8 {
    match task.phase {
        tools::TaskPhase::Starting | tools::TaskPhase::Running | tools::TaskPhase::Draining => 0,
        tools::TaskPhase::Terminal => {
            if task.needs_model_delivery {
                1
            } else {
                2
            }
        }
    }
}

pub fn format_runtime_compaction_reminder(
    tasks: &[TaskRecordSnapshot],
    files: &[String],
) -> Option<String> {
    let mut lines = Vec::new();
    if !tasks.is_empty() {
        lines.push("Background tasks:".to_string());
        let mut sorted = tasks.to_vec();
        sorted.sort_by(|a, b| {
            let priority_a = task_compaction_priority(a);
            let priority_b = task_compaction_priority(b);
            priority_a.cmp(&priority_b).then_with(|| {
                let time_a = a.finished_at_ms.unwrap_or(a.started_at_ms);
                let time_b = b.finished_at_ms.unwrap_or(b.started_at_ms);
                time_b.cmp(&time_a)
            })
        });
        for task in sorted.iter().take(MAX_RUNTIME_TASKS) {
            lines.push(task_snapshot_line(task));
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
    let home = ctx.extensions.discovery_roots().home;
    let mut labels = Vec::new();
    for path in ctx.rewind.recently_touched_paths().await {
        let label = tools::format_session_display_path(&ctx.cwd, home.as_deref(), &path);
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

#[cfg(test)]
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

async fn wait_compact_retry(cancel: &CancellationToken) -> bool {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => false,
        _ = tokio::time::sleep(compact_retry_delay()) => true,
    }
}

fn compact_input_budget(context_window: u64, tool_tokens: u64) -> u64 {
    context_window
        .saturating_sub(SUMMARY_BUDGET_RESERVE_TOKENS)
        .saturating_sub(tool_tokens)
        .max(1)
}

fn lossy_input_budget(context_window: u64, tool_tokens: u64) -> u64 {
    (context_window.saturating_mul(7) / 10)
        .saturating_sub(tool_tokens)
        .max(1)
}

fn shrink_assembled_history(
    fitted: Vec<ConversationItem>,
    assembled_request_tokens: u64,
    context_window: u64,
    accepts_images: bool,
) -> Vec<ConversationItem> {
    if assembled_request_tokens <= context_window {
        return fitted;
    }
    let overflow = assembled_request_tokens.saturating_sub(context_window);
    if accepts_images {
        let item_budget = estimate_items_tokens(&fitted).saturating_sub(overflow);
        return fit_skeleton_working_tail(fitted, item_budget);
    }
    let priced = protocol::filter_images_for_model(&fitted, false).items;
    let item_budget = estimate_items_tokens(&priced).saturating_sub(overflow);
    project_priced_skeleton_shrink(fitted, priced, item_budget)
}

fn emit_images_omitted_once(events: &SessionEventSender, emitted: &AtomicBool) {
    if emitted.swap(true, Ordering::Relaxed) {
        return;
    }
    let _ = events.send(SessionEvent::ImagesOmitted);
}

fn project_priced_skeleton_shrink(
    stored: Vec<ConversationItem>,
    priced: Vec<ConversationItem>,
    item_budget: u64,
) -> Vec<ConversationItem> {
    let Some(user_idx) = chat::last_turn_anchor_index(&priced) else {
        return stored;
    };
    let Some(cont_idx) = priced.iter().position(is_continuation_reminder) else {
        return stored;
    };
    if cont_idx <= user_idx || estimate_items_tokens(&priced) <= item_budget {
        return stored;
    }

    let priced_out = fit_skeleton_working_tail(priced.clone(), item_budget);
    let suffix_len = priced.len() - cont_idx;
    if priced_out.len() < user_idx + 1 + suffix_len {
        return stored;
    }
    let middle_end = priced_out.len() - suffix_len;
    let middle_out = &priced_out[user_idx + 1..middle_end];
    let non_keepable: Vec<usize> = (user_idx + 1..cont_idx)
        .filter(|index| !is_skeleton_keepable(&stored[*index]))
        .collect();
    let keepable: Vec<usize> = (user_idx + 1..cont_idx)
        .filter(|index| is_skeleton_keepable(&stored[*index]))
        .collect();
    if middle_out.len() < non_keepable.len() {
        return stored;
    }

    let mut out = stored[..=user_idx].to_vec();
    for index in &non_keepable {
        out.push(stored[*index].clone());
    }
    let stored_keepable: Vec<ConversationItem> = keepable
        .iter()
        .map(|index| stored[*index].clone())
        .collect();
    let priced_keepable: Vec<ConversationItem> = keepable
        .iter()
        .map(|index| priced[*index].clone())
        .collect();
    out.extend(project_fitted_keepable(
        &stored_keepable,
        &priced_keepable,
        &middle_out[non_keepable.len()..],
    ));
    out.extend(stored[cont_idx..].iter().cloned());
    out
}

fn project_fitted_keepable(
    stored: &[ConversationItem],
    priced: &[ConversationItem],
    fitted: &[ConversationItem],
) -> Vec<ConversationItem> {
    if fitted.is_empty() || fitted.len() > priced.len() || stored.len() != priced.len() {
        return Vec::new();
    }
    let tail_equal = equal_item_suffix(priced, fitted);
    let fitted_head = &fitted[..fitted.len() - tail_equal];
    let priced_head = &priced[..priced.len() - tail_equal];
    // Orphan tool results are removed from the middle of the priced tail.
    // A contiguous length match then pairs a kept Reasoning with an older image result.
    let Some(head_indexes) = align_fitted_head(priced_head, fitted_head) else {
        return project_contiguous_keepable(stored, priced, fitted, tail_equal);
    };
    let mut out = Vec::with_capacity(fitted.len());
    for (offset, index) in head_indexes.into_iter().enumerate() {
        out.push(truncate_like_priced(
            stored[index].clone(),
            &priced[index],
            &fitted_head[offset],
        ));
    }
    let stored_tail = priced.len() - tail_equal;
    out.extend(stored[stored_tail..].iter().cloned());
    out
}

fn project_contiguous_keepable(
    stored: &[ConversationItem],
    priced: &[ConversationItem],
    fitted: &[ConversationItem],
    tail_equal: usize,
) -> Vec<ConversationItem> {
    let head_len = fitted.len() - tail_equal;
    if priced.len() < tail_equal + head_len {
        return Vec::new();
    }
    let priced_start = priced.len() - tail_equal - head_len;
    let mut out = Vec::with_capacity(fitted.len());
    for offset in 0..head_len {
        out.push(truncate_like_priced(
            stored[priced_start + offset].clone(),
            &priced[priced_start + offset],
            &fitted[offset],
        ));
    }
    let stored_tail = priced.len() - tail_equal;
    out.extend(stored[stored_tail..].iter().cloned());
    out
}

fn equal_item_suffix(priced: &[ConversationItem], fitted: &[ConversationItem]) -> usize {
    let mut tail_equal = 0usize;
    while tail_equal < fitted.len() {
        let priced_index = priced.len() - 1 - tail_equal;
        let fitted_index = fitted.len() - 1 - tail_equal;
        if priced[priced_index] != fitted[fitted_index] {
            break;
        }
        tail_equal += 1;
    }
    tail_equal
}

fn align_fitted_head(
    priced_head: &[ConversationItem],
    fitted_head: &[ConversationItem],
) -> Option<Vec<usize>> {
    if fitted_head.is_empty() {
        return Some(Vec::new());
    }
    let mut start = priced_head.len();
    while start > 0 {
        start -= 1;
        if let Some(local) = walk_fitted_head(&priced_head[start..], fitted_head) {
            let mut indexes = Vec::with_capacity(local.len());
            for index in local {
                indexes.push(start + index);
            }
            return Some(indexes);
        }
    }
    None
}

fn walk_fitted_head(
    priced: &[ConversationItem],
    fitted: &[ConversationItem],
) -> Option<Vec<usize>> {
    let mut indexes = Vec::with_capacity(fitted.len());
    let mut priced_index = 0usize;
    for fitted_item in fitted {
        while priced_index < priced.len() && !item_fits_source(&priced[priced_index], fitted_item) {
            if !matches!(priced[priced_index], ConversationItem::ToolResult(_)) {
                return None;
            }
            priced_index += 1;
        }
        if priced_index >= priced.len() {
            return None;
        }
        indexes.push(priced_index);
        priced_index += 1;
    }
    while priced_index < priced.len() {
        if !matches!(priced[priced_index], ConversationItem::ToolResult(_)) {
            return None;
        }
        priced_index += 1;
    }
    Some(indexes)
}

fn item_fits_source(priced: &ConversationItem, fitted: &ConversationItem) -> bool {
    if priced == fitted {
        return true;
    }
    match (priced, fitted) {
        (ConversationItem::Assistant(before), ConversationItem::Assistant(after)) => {
            before.tool_calls.len() == after.tool_calls.len()
                && before
                    .tool_calls
                    .iter()
                    .zip(after.tool_calls.iter())
                    .all(|(left, right)| left.id == right.id && left.name == right.name)
                && text_fits(&before.content, &after.content)
                && before
                    .tool_calls
                    .iter()
                    .zip(after.tool_calls.iter())
                    .all(|(left, right)| text_fits(&left.arguments, &right.arguments))
        }
        (ConversationItem::ToolResult(before), ConversationItem::ToolResult(after)) => {
            before.tool_call_id == after.tool_call_id && text_fits(&before.content, &after.content)
        }
        (ConversationItem::Reasoning(before), ConversationItem::Reasoning(after)) => {
            before.id == after.id
                && before.scope == after.scope
                && text_fits(
                    before.text.as_deref().unwrap_or(""),
                    after.text.as_deref().unwrap_or(""),
                )
        }
        (ConversationItem::User(before), ConversationItem::User(after)) => {
            before.prompt_index == after.prompt_index
                && before.interjection == after.interjection
                && text_fits(&before.content, &after.content)
        }
        (ConversationItem::SystemReminder(before), ConversationItem::SystemReminder(after)) => {
            text_fits(&before.content, &after.content)
        }
        (ConversationItem::BackendToolCall(before), ConversationItem::BackendToolCall(after)) => {
            before.id == after.id
                && before.name == after.name
                && text_fits(
                    before.summary.as_deref().unwrap_or(""),
                    after.summary.as_deref().unwrap_or(""),
                )
        }
        _ => false,
    }
}

fn text_fits(before: &str, after: &str) -> bool {
    if before == after {
        return true;
    }
    let Some(marker) = after.find("\n[... truncated ") else {
        return false;
    };
    let prefix = &after[..marker];
    before.starts_with(prefix) && before.len() > prefix.len()
}

fn truncate_like_priced(
    mut stored: ConversationItem,
    priced_before: &ConversationItem,
    priced_after: &ConversationItem,
) -> ConversationItem {
    if priced_before == priced_after {
        return stored;
    }
    // Filter leaves reasoning and backend calls unchanged, so the fitted copy
    // already has their truncation. Image users and tool results differ before
    // the fit and must keep stored ImageRefs instead of the placeholder.
    if &stored == priced_before {
        return priced_after.clone();
    }
    match (&mut stored, priced_before, priced_after) {
        (
            ConversationItem::Assistant(stored_item),
            ConversationItem::Assistant(before),
            ConversationItem::Assistant(after),
        ) => {
            apply_truncated_text(&mut stored_item.content, &before.content, &after.content);
            let count = stored_item
                .tool_calls
                .len()
                .min(before.tool_calls.len())
                .min(after.tool_calls.len());
            for index in 0..count {
                apply_truncated_text(
                    &mut stored_item.tool_calls[index].arguments,
                    &before.tool_calls[index].arguments,
                    &after.tool_calls[index].arguments,
                );
            }
        }
        (
            ConversationItem::ToolResult(stored_item),
            ConversationItem::ToolResult(before),
            ConversationItem::ToolResult(after),
        ) => {
            apply_truncated_text(&mut stored_item.content, &before.content, &after.content);
        }
        (
            ConversationItem::User(stored_item),
            ConversationItem::User(before),
            ConversationItem::User(after),
        ) => {
            apply_truncated_text(&mut stored_item.content, &before.content, &after.content);
        }
        (
            ConversationItem::SystemReminder(stored_item),
            ConversationItem::SystemReminder(before),
            ConversationItem::SystemReminder(after),
        ) => {
            apply_truncated_text(&mut stored_item.content, &before.content, &after.content);
        }
        _ => {}
    }
    stored
}

fn apply_truncated_text(stored: &mut String, before: &str, after: &str) {
    if before == after {
        return;
    }
    if stored == before {
        *stored = after.to_string();
        return;
    }
    let Some(max_bytes) = truncation_max_bytes(before, after) else {
        return;
    };
    if let Some(content) = truncate_text_to_bytes(stored, max_bytes) {
        *stored = content;
    }
}

fn truncation_max_bytes(original: &str, truncated: &str) -> Option<usize> {
    let marker_at = truncated.rfind("\n[... truncated ")?;
    let marker = &truncated[marker_at..];
    let dropped = marker
        .strip_prefix("\n[... truncated ")?
        .strip_suffix(" bytes ...]")?
        .parse::<usize>()
        .ok()?;
    let end = original.len().checked_sub(dropped)?;
    if !original.is_char_boundary(end) || truncated[..marker_at] != original[..end] {
        return None;
    }
    Some(end.saturating_add(64))
}

fn truncate_text_to_bytes(text: &str, max_bytes: usize) -> Option<String> {
    if text.len() <= max_bytes {
        return None;
    }
    const MARKER_RESERVE: usize = 64;
    let keep = max_bytes.saturating_sub(MARKER_RESERVE);
    let mut end = keep.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let dropped = text.len() - end;
    Some(format!(
        "{}\n[... truncated {dropped} bytes ...]",
        &text[..end]
    ))
}

fn is_continuation_reminder(item: &ConversationItem) -> bool {
    matches!(
        item,
        ConversationItem::SystemReminder(reminder)
            if reminder.content.starts_with(chat::CONTINUATION_PREFIX)
    )
}

fn is_skeleton_keepable(item: &ConversationItem) -> bool {
    match item {
        ConversationItem::Assistant(_)
        | ConversationItem::ToolResult(_)
        | ConversationItem::Reasoning(_)
        | ConversationItem::BackendToolCall(_) => true,
        ConversationItem::BackgroundTaskNotice(_)
        | ConversationItem::AgentMessage(_)
        | ConversationItem::TurnAborted(_) => true,
        ConversationItem::User(user) if user.interjection && !item.is_environment_context() => true,
        ConversationItem::SystemReminder(reminder)
            if reminder
                .content
                .starts_with("The user sent a message while you were working:") =>
        {
            true
        }
        _ => false,
    }
}

pub(crate) fn compact_occupancy(
    ledger_effective: u64,
    request: sampler::RequestTokenEstimate,
) -> u64 {
    ledger_effective
        .max(request.input_tokens())
        .max(request.conservative_input_tokens())
}

/// Auto-compact occupancy for one sampling attempt.
/// Text-only routes ignore ledger totals, which can still contain image tokens.
pub(crate) fn compact_decision_tokens(
    accepts_images: bool,
    ledger_effective: u64,
    request: sampler::RequestTokenEstimate,
) -> u64 {
    if accepts_images {
        compact_occupancy(ledger_effective, request)
    } else {
        request
            .input_tokens()
            .max(request.conservative_input_tokens())
    }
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

pub(crate) fn build_summarizer_prompt(focus: Option<&str>) -> String {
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;
    use std::time::Duration;

    use agent::AgentDefinition;
    use chat::{ChatStateHandle, CONTINUATION_PREFIX};
    use protocol::{
        ApiBackend, AssistantItem, AuthScheme, ConversationItem, ConversationResponse,
        ProviderScope, ThinkingLevel,
    };
    use sampler::{
        scripted_handle, scripted_handle_with_limits, SamplingError, SamplingEvent,
        ScriptedResponse,
    };
    use tokio::sync::{oneshot, Notify};
    use tokio::time::timeout;
    use tools::AtomicPermission;

    use crate::{FollowUpRoute, SessionCommand, TurnOutcome};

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
    fn compact_budget_uses_fixed_summary_reserve() {
        assert_eq!(compact_input_budget(256_000, 0), 223_232);
        assert_eq!(compact_input_budget(32_768, 0), 1);
        assert_eq!(compact_input_budget(256_000, 1_000), 222_232);
        assert_eq!(compact_input_budget(32_768, 10), 1);
    }

    #[test]
    fn lossy_budget_is_seventy_percent_minus_tools() {
        assert_eq!(lossy_input_budget(100_000, 0), 70_000);
        assert_eq!(lossy_input_budget(100_000, 5_000), 65_000);
        assert_eq!(lossy_input_budget(10, 100), 1);
    }

    #[test]
    fn fitted_stage_uses_tighter_budget_when_tools_are_large() {
        let history = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u", 1),
            ConversationItem::assistant("x".repeat(8_000), vec![]),
        ];
        let prompt = ConversationItem::user("summarize");
        let window = 40_000;
        let fitted =
            compact_stage_items(CompactInputStage::Fitted, &history, &prompt, window, 0, &[]);
        let fitted_tools = compact_stage_items(
            CompactInputStage::Fitted,
            &history,
            &prompt,
            window,
            20_000,
            &[],
        );
        let assistant_len = |items: &[ConversationItem]| {
            items.iter().find_map(|item| match item {
                ConversationItem::Assistant(a) => Some(a.content.len()),
                _ => None,
            })
        };
        assert!(
            assistant_len(&fitted_tools).unwrap_or(0) < assistant_len(&fitted).unwrap_or(0),
            "Fitted must subtract tool tokens from the fit budget, got {} vs {}",
            assistant_len(&fitted_tools).unwrap_or(0),
            assistant_len(&fitted).unwrap_or(0)
        );
    }

    #[test]
    fn auto_compact_threshold_does_not_round_down_small_windows() {
        assert!(!should_auto_compact(1, 3, 50));
        assert!(should_auto_compact(2, 3, 50));
    }

    #[test]
    fn compact_occupancy_takes_max_of_ledger_and_conservative() {
        let request = sampler::RequestTokenEstimate::from_raw_for_test(8, 12);
        assert_eq!(compact_occupancy(10, request), 12);
    }

    #[test]
    fn text_only_route_ignores_image_tokens_for_compact() {
        let scope = ProviderScope::new(ApiBackend::ChatCompletions, "test", "text-only");
        let mut items = vec![ConversationItem::user("hello")];
        match &mut items[0] {
            ConversationItem::User(user) => {
                user.images.push(protocol::ImageRef::path("/tmp/a.png"));
                user.images.push(protocol::ImageRef::path("/tmp/b.png"));
            }
            other => panic!("{other:?}"),
        }
        let unfiltered_request =
            protocol::ConversationRequest::new(scope.clone(), items.clone(), vec![]);
        let unfiltered = estimate_request_token_budget(&unfiltered_request);
        let filtered = protocol::filter_images_for_model(&items, false);
        assert!(filtered.omitted);
        let filtered_request = protocol::ConversationRequest::new(scope, filtered.items, vec![]);
        let filtered_estimate = estimate_request_token_budget(&filtered_request);

        let ledger = chat::TokenLedger {
            authoritative_total: Some(unfiltered.input_tokens()),
            ..chat::TokenLedger::default()
        };
        let ledger_effective = ledger.effective_input_tokens(filtered_estimate.input_tokens());
        assert!(
            ledger_effective >= unfiltered.input_tokens(),
            "authoritative total must still include the image tokens"
        );

        let image_route = compact_decision_tokens(true, ledger_effective, unfiltered);
        let text_route = compact_decision_tokens(false, ledger_effective, filtered_estimate);
        let window = unfiltered.input_tokens().max(1);
        let threshold_percent = 80;
        assert!(
            should_auto_compact(image_route, window, threshold_percent),
            "unfiltered total {image_route} must cross window {window}"
        );
        assert!(
            should_auto_compact(
                compact_occupancy(ledger_effective, filtered_estimate),
                window,
                threshold_percent
            ),
            "ledger max of the filtered estimate must still cross"
        );
        assert!(
            !should_auto_compact(text_route, window, threshold_percent),
            "text-only route {text_route} must stay under the threshold crossed by {image_route}"
        );
        assert!(text_route < ledger_effective);
    }

    #[test]
    fn text_only_skeleton_shrink_ignores_stored_image_tokens() {
        let recent = "R".repeat(8_000);
        let mut user = ConversationItem::user("ask");
        match &mut user {
            ConversationItem::User(item) => {
                item.images.push(protocol::ImageRef::path("/tmp/ask.png"));
            }
            other => panic!("{other:?}"),
        }
        let mut old = ConversationItem::tool_result("call-old", "old");
        match &mut old {
            ConversationItem::ToolResult(item) => {
                for index in 0..40 {
                    item.images
                        .push(protocol::ImageRef::path(format!("/tmp/old-{index}.png")));
                }
            }
            other => panic!("{other:?}"),
        }
        let items = vec![
            ConversationItem::system("sys"),
            user,
            old,
            ConversationItem::assistant(recent.clone(), vec![]),
            ConversationItem::system_reminder(format!("{CONTINUATION_PREFIX}sum")),
        ];
        let filtered = protocol::filter_images_for_model(&items, false);
        assert!(filtered.omitted);
        let user_idx = 1usize;
        let cont_idx = 4usize;
        let protected_filtered: u64 = filtered.items[..=user_idx]
            .iter()
            .chain(filtered.items[cont_idx..].iter())
            .map(|item| estimate_items_tokens(std::slice::from_ref(item)))
            .sum();
        let recent_tokens = estimate_items_tokens(std::slice::from_ref(&filtered.items[3]));
        let window = protected_filtered + recent_tokens / 2;
        let assembled = estimate_items_tokens(&filtered.items);
        assert!(
            assembled > window,
            "filtered request must overflow the text-only window"
        );

        let overflow = assembled - window;
        let inflated_budget = estimate_items_tokens(&items).saturating_sub(overflow);
        let inflated = fit_skeleton_working_tail(items.clone(), inflated_budget);
        let shrunk = shrink_assembled_history(items.clone(), assembled, window, false);

        let assistant_len = |history: &[ConversationItem]| {
            history.iter().find_map(|item| match item {
                ConversationItem::Assistant(assistant) => Some(assistant.content.len()),
                _ => None,
            })
        };
        assert_eq!(
            assistant_len(&inflated),
            Some(recent.len()),
            "stored image tokens keep a working tail the text-only budget cannot afford"
        );
        let shrunk_assistant = shrunk.iter().find_map(|item| match item {
            ConversationItem::Assistant(assistant) => Some(assistant.content.as_str()),
            _ => None,
        });
        let shrunk_text = shrunk_assistant.expect("recent assistant must stay in the working tail");
        assert!(
            shrunk_text.len() < recent.len(),
            "text-only shrink kept {} tail bytes; budget allows fewer than {}",
            shrunk_text.len(),
            recent.len()
        );
        assert!(
            shrunk_text.starts_with('R') && shrunk_text.contains("[... truncated "),
            "text-only budget must truncate the tail instead of dropping it: {shrunk_text}"
        );
        match shrunk
            .iter()
            .find(|item| matches!(item, ConversationItem::User(_)))
        {
            Some(ConversationItem::User(kept)) => {
                assert_eq!(kept.content, "ask");
                assert_eq!(kept.images.len(), 1);
            }
            other => panic!("stored user image must survive, got {other:?}"),
        }
        assert!(
            shrunk.iter().all(|item| match item {
                ConversationItem::User(user) => !user.content.contains("image omitted"),
                ConversationItem::ToolResult(result) => !result.content.contains("image omitted"),
                ConversationItem::Assistant(assistant) => {
                    !assistant.content.contains("image omitted")
                }
                _ => true,
            }),
            "stored history must keep ImageRefs, not omission placeholders"
        );

        let image_route = shrink_assembled_history(items.clone(), assembled, window, true);
        let today = fit_skeleton_working_tail(items, inflated_budget);
        assert_eq!(image_route, today);
    }

    #[test]
    fn text_only_skeleton_shrink_projects_reasoning_truncation() {
        let scope = ProviderScope::new(ApiBackend::ChatCompletions, "test", "text-only");
        let raw = protocol::ProviderRawItem::new(format!(r#"{{"data":"{}"}}"#, "r".repeat(8_000)))
            .expect("reasoning raw");
        let mut user = ConversationItem::user("ask");
        match &mut user {
            ConversationItem::User(item) => {
                item.images.push(protocol::ImageRef::path("/tmp/ask.png"));
            }
            other => panic!("{other:?}"),
        }
        let reasoning = ConversationItem::Reasoning(protocol::ReasoningItem {
            scope,
            text: Some("thought".into()),
            encrypted: Some("enc".repeat(32)),
            id: Some("r1".into()),
            raw: Some(raw),
            duration_ms: None,
        });
        let items = vec![
            ConversationItem::system("sys"),
            user,
            reasoning,
            ConversationItem::system_reminder(format!("{CONTINUATION_PREFIX}sum")),
        ];
        let filtered = protocol::filter_images_for_model(&items, false);
        assert!(filtered.omitted);
        let user_idx = 1usize;
        let cont_idx = 3usize;
        let protected_filtered: u64 = filtered.items[..=user_idx]
            .iter()
            .chain(filtered.items[cont_idx..].iter())
            .map(|item| estimate_items_tokens(std::slice::from_ref(item)))
            .sum();
        let reasoning_tokens = estimate_items_tokens(std::slice::from_ref(&filtered.items[2]));
        assert!(reasoning_tokens > protected_filtered);
        let window = protected_filtered + reasoning_tokens / 4;
        let assembled = estimate_items_tokens(&filtered.items);
        assert!(assembled > window);

        let shrunk = shrink_assembled_history(items, assembled, window, false);
        let kept_user = shrunk.iter().find_map(|item| match item {
            ConversationItem::User(user) => Some(user),
            _ => None,
        });
        let kept_user = kept_user.expect("image user stays in the shrunk tail");
        assert_eq!(kept_user.images.len(), 1);
        assert_eq!(kept_user.content, "ask");
        assert!(!kept_user
            .content
            .contains("(image omitted: model does not support images)"));
        match shrunk
            .iter()
            .find(|item| matches!(item, ConversationItem::Reasoning(_)))
        {
            Some(ConversationItem::Reasoning(item)) => {
                assert!(item.raw.is_none(), "truncated reasoning must clear raw");
                assert!(
                    item.encrypted.is_none(),
                    "truncated reasoning must clear encrypted"
                );
            }
            other => panic!("reasoning must stay in the tail, got {other:?}"),
        }
    }

    #[test]
    fn text_only_shrink_keeps_reasoning_when_an_image_tool_result_is_orphan() {
        let scope = ProviderScope::new(ApiBackend::ChatCompletions, "test", "text-only");
        let mut user = ConversationItem::user("ask");
        match &mut user {
            ConversationItem::User(item) => {
                item.images.push(protocol::ImageRef::path("/tmp/ask.png"));
            }
            other => panic!("{other:?}"),
        }
        let assistant = ConversationItem::assistant(
            "A".repeat(8_000),
            vec![protocol::ToolCall {
                id: "img".into(),
                name: "read_file".into(),
                arguments: "{}".into(),
            }],
        );
        let mut image_result = ConversationItem::tool_result("img", "picture");
        match &mut image_result {
            ConversationItem::ToolResult(item) => {
                for index in 0..20 {
                    item.images
                        .push(protocol::ImageRef::path(format!("/tmp/shot-{index}.png")));
                }
            }
            other => panic!("{other:?}"),
        }
        let reasoning = ConversationItem::Reasoning(protocol::ReasoningItem {
            scope,
            text: Some("keep this thought".into()),
            encrypted: None,
            id: Some("r-keep".into()),
            raw: None,
            duration_ms: None,
        });
        let mut orphan = ConversationItem::tool_result("cut", "old image bytes");
        match &mut orphan {
            ConversationItem::ToolResult(item) => {
                for index in 0..20 {
                    item.images
                        .push(protocol::ImageRef::path(format!("/tmp/old-{index}.png")));
                }
            }
            other => panic!("{other:?}"),
        }
        let items = vec![
            ConversationItem::system("sys"),
            user,
            assistant,
            image_result,
            reasoning,
            orphan,
            ConversationItem::system_reminder(format!("{CONTINUATION_PREFIX}sum")),
        ];
        let filtered = protocol::filter_images_for_model(&items, false);
        assert!(filtered.omitted);
        let assembled = estimate_items_tokens(&filtered.items);
        let window = assembled.saturating_sub(1).max(1);
        assert!(assembled > window);

        let shrunk = shrink_assembled_history(items, assembled, window, false);
        assert!(
            shrunk.iter().any(|item| matches!(
                item,
                ConversationItem::Reasoning(reasoning) if reasoning.text.as_deref() == Some("keep this thought")
            )),
            "reasoning was replaced: {shrunk:?}"
        );
        assert!(
            shrunk.iter().all(|item| match item {
                ConversationItem::ToolResult(result) => result.tool_call_id != "cut",
                _ => true,
            }),
            "orphan image result was written back: {shrunk:?}"
        );
        assert!(
            shrunk.iter().all(|item| match item {
                ConversationItem::ToolResult(result) => {
                    !result.content.contains("tool image omitted")
                }
                ConversationItem::User(user) => !user.content.contains("image omitted"),
                _ => true,
            }),
            "stored history kept an omission placeholder: {shrunk:?}"
        );
    }

    #[test]
    fn compact_occupancy_uses_conservative_for_cjk() {
        let request = ConversationRequest::new(
            ProviderScope::new(protocol::ApiBackend::ChatCompletions, "test", "test-model"),
            vec![ConversationItem::user("中".repeat(100))],
            vec![],
        );
        let estimate = estimate_request_token_budget(&request);
        assert!(estimate.conservative_input_tokens() > estimate.input_tokens());
        assert_eq!(
            compact_occupancy(estimate.input_tokens(), estimate),
            estimate.conservative_input_tokens()
        );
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
    fn runtime_reminder_lists_tasks_and_files() {
        let tasks = vec![TaskRecordSnapshot {
            id: "b-1".into(),
            command: "sleep 8".into(),
            tool_call_id: None,
            owner_session_id: None,
            owner_agent_path: None,
            description: None,
            cwd: None,
            started_at_ms: 0,
            finished_at_ms: None,
            phase: tools::TaskPhase::Running,
            termination: None,
            cleanup_unconfirmed: false,
            output_drain_incomplete: false,
            log_availability: tools::LogAvailability::Available,
            output_bytes: 0,
            tail_preview: String::new(),
            needs_model_delivery: false,
            origin_branch_active: true,
        }];
        let reminder =
            format_runtime_compaction_reminder(&tasks, &["src/main.rs".into()]).expect("reminder");
        assert!(reminder.starts_with(RUNTIME_COMPACTION_PREFIX));
        assert!(reminder.contains("`b-1` running (`sleep 8`)"));
        assert!(reminder.contains("- src/main.rs"));
        assert!(format_runtime_compaction_reminder(&[], &[]).is_none());
    }

    #[test]
    fn compaction_runtime_reminder_prioritizes_active_and_undelivered_over_old_delivered_and_retains_notices(
    ) {
        use tools::{LogAvailability, TaskPhase, TerminationReason};

        // 25 completed delivered tasks
        let mut tasks = Vec::new();
        for i in 1..=25 {
            tasks.push(TaskRecordSnapshot {
                id: format!("b-delivered-{i}"),
                tool_call_id: None,
                owner_session_id: None,
                owner_agent_path: None,
                command: format!("echo delivered-{i}"),
                description: None,
                cwd: None,
                started_at_ms: i * 100,
                finished_at_ms: Some(i * 100 + 50),
                phase: TaskPhase::Terminal,
                termination: Some(TerminationReason::Exited(0)),
                cleanup_unconfirmed: false,
                output_drain_incomplete: false,
                log_availability: LogAvailability::Available,
                output_bytes: 10,
                tail_preview: String::new(),
                needs_model_delivery: false,
                origin_branch_active: true,
            });
        }
        // 2 running tasks
        for i in 1..=2 {
            tasks.push(TaskRecordSnapshot {
                id: format!("b-running-{i}"),
                tool_call_id: None,
                owner_session_id: None,
                owner_agent_path: None,
                command: format!("echo running-{i}"),
                description: None,
                cwd: None,
                started_at_ms: 5000 + i * 10,
                finished_at_ms: None,
                phase: TaskPhase::Running,
                termination: None,
                cleanup_unconfirmed: false,
                output_drain_incomplete: false,
                log_availability: LogAvailability::Available,
                output_bytes: 0,
                tail_preview: String::new(),
                needs_model_delivery: true,
                origin_branch_active: true,
            });
        }
        // 2 undelivered tasks
        for i in 1..=2 {
            tasks.push(TaskRecordSnapshot {
                id: format!("b-undelivered-{i}"),
                tool_call_id: None,
                owner_session_id: None,
                owner_agent_path: None,
                command: format!("echo undelivered-{i}"),
                description: None,
                cwd: None,
                started_at_ms: 6000 + i * 10,
                finished_at_ms: Some(6000 + i * 10 + 50),
                phase: TaskPhase::Terminal,
                termination: Some(TerminationReason::Exited(0)),
                cleanup_unconfirmed: false,
                output_drain_incomplete: false,
                log_availability: LogAvailability::Available,
                output_bytes: 10,
                tail_preview: String::new(),
                needs_model_delivery: true,
                origin_branch_active: true,
            });
        }
        // 1 pruned branch task
        tasks.push(TaskRecordSnapshot {
            id: "b-discarded-1".into(),
            tool_call_id: None,
            owner_session_id: None,
            owner_agent_path: None,
            command: "echo discarded-1".into(),
            description: None,
            cwd: None,
            started_at_ms: 7000,
            finished_at_ms: Some(7050),
            phase: TaskPhase::Terminal,
            termination: Some(TerminationReason::Exited(0)),
            cleanup_unconfirmed: false,
            output_drain_incomplete: false,
            log_availability: LogAvailability::Available,
            output_bytes: 10,
            tail_preview: String::new(),
            needs_model_delivery: true,
            origin_branch_active: false,
        });

        let reminder = format_runtime_compaction_reminder(&tasks, &[]).expect("reminder");
        // Must contain all 2 running, 2 undelivered, and discarded task
        assert!(reminder.contains("b-running-1"));
        assert!(reminder.contains("b-running-2"));
        assert!(reminder.contains("b-undelivered-1"));
        assert!(reminder.contains("b-undelivered-2"));
        assert!(reminder.contains("[undelivered]"));
        assert!(reminder.contains("b-discarded-1"));
        assert!(reminder.contains("[discarded branch]"));

        // Count number of background task lines (lines starting with "- `b-")
        let task_lines: Vec<_> = reminder
            .lines()
            .filter(|l| l.trim_start().starts_with("- `b-"))
            .collect();
        assert_eq!(
            task_lines.len(),
            MAX_RUNTIME_TASKS,
            "expected capped at 20 tasks"
        );

        // Verify BackgroundTaskNotice and AgentMessage retention helpers parity
        let sub_notice_item = ConversationItem::AgentMessage(protocol::AgentMessageItem {
            notice_seq: 41,
            message_id: "msg-1".into(),
            sender_session_id: "sess-1".into(),
            sender_path: "/root/worker".into(),
            recipient_session_id: "sess-root".into(),
            recipient_path: "/root".into(),
            kind: protocol::AgentMessageKind::TurnResult,
            turn_id: Some("sub-1".into()),
            status: Some(protocol::AgentTurnStatus::Completed),
            body: "subagent completed".into(),
            truncated: false,
        });
        let bg_notice_item =
            ConversationItem::BackgroundTaskNotice(protocol::BackgroundTaskNoticeItem {
                delivery_id: "del-1".into(),
                notice_seq: 42,
                entries: vec![],
                remaining_pending: 0,
                summary: "1 task completed".into(),
            });
        let items = vec![sub_notice_item.clone(), bg_notice_item.clone()];
        let mut retained = BTreeSet::new();
        retained.insert(41);
        retained.insert(42);

        // summarizer_source excludes retained notices for both
        assert!(summarizer_source(&items, &retained).is_empty());
        // summarizer_source keeps non-retained notices for both
        assert_eq!(summarizer_source(&items, &BTreeSet::new()).len(), 2);

        // is_skeleton_keepable keeps both
        assert!(is_skeleton_keepable(&sub_notice_item));
        assert!(is_skeleton_keepable(&bg_notice_item));

        // compact_stage_items parity: required notices are stripped from history and appended to fitted
        let prompt_item = ConversationItem::user("summarize");
        let staged = compact_stage_items(
            CompactInputStage::Fitted,
            &items,
            &prompt_item,
            100_000,
            0,
            &[sub_notice_item.clone(), bg_notice_item.clone()],
        );
        assert!(staged.contains(&sub_notice_item));
        assert!(staged.contains(&bg_notice_item));

        // required_notices parity: notices after last user turn not in retained are required
        let user_turn = ConversationItem::user("turn text");
        let convo = vec![user_turn, sub_notice_item.clone(), bg_notice_item.clone()];
        let req_notices: Vec<ConversationItem> = last_turn_anchor_index(&convo)
            .map(|index| &convo[index + 1..])
            .unwrap_or_default()
            .iter()
            .filter(|item| {
                if let Some(seq) = item_notice_seq(item) {
                    !retained.contains(&seq)
                } else {
                    false
                }
            })
            .cloned()
            .collect();
        assert!(req_notices.is_empty(), "when both retained, none required");

        let req_notices_unretained: Vec<ConversationItem> = last_turn_anchor_index(&convo)
            .map(|index| &convo[index + 1..])
            .unwrap_or_default()
            .iter()
            .filter(|item| {
                if let Some(seq) = item_notice_seq(item) {
                    !BTreeSet::<u64>::new().contains(&seq)
                } else {
                    false
                }
            })
            .cloned()
            .collect();
        assert_eq!(
            req_notices_unretained.len(),
            2,
            "both required when unretained"
        );
        assert!(req_notices_unretained.contains(&sub_notice_item));
        assert!(req_notices_unretained.contains(&bg_notice_item));

        // tail_source parity: kept when in retained_notices
        let tail_kept: Vec<ConversationItem> = items
            .iter()
            .filter(|item| {
                let seq = match item {
                    ConversationItem::AgentMessage(msg) => Some(msg.notice_seq),
                    ConversationItem::BackgroundTaskNotice(notice) => Some(notice.notice_seq),
                    _ => None,
                };
                if let Some(seq) = seq {
                    retained.contains(&seq)
                } else {
                    true
                }
            })
            .cloned()
            .collect();
        assert_eq!(tail_kept.len(), 2);
        let tail_dropped: Vec<ConversationItem> = items
            .iter()
            .filter(|item| {
                let seq = match item {
                    ConversationItem::AgentMessage(msg) => Some(msg.notice_seq),
                    ConversationItem::BackgroundTaskNotice(notice) => Some(notice.notice_seq),
                    _ => None,
                };
                if let Some(seq) = seq {
                    BTreeSet::<u64>::new().contains(&seq)
                } else {
                    true
                }
            })
            .cloned()
            .collect();
        assert!(
            tail_dropped.is_empty(),
            "both dropped from tail when not retained"
        );

        // lost_notices parity: detected as lost when retained but absent from fitted
        let lost: BTreeSet<u64> = items
            .iter()
            .filter_map(|item| {
                let seq = match item {
                    ConversationItem::AgentMessage(msg) => Some(msg.notice_seq),
                    ConversationItem::BackgroundTaskNotice(notice) => Some(notice.notice_seq),
                    _ => None,
                };
                seq.filter(|s| {
                    retained.contains(s) && !Vec::<ConversationItem>::new().contains(item)
                })
            })
            .collect();
        assert!(
            lost.contains(&41),
            "subagent notice detected in lost_notices"
        );
        assert!(
            lost.contains(&42),
            "background task notice detected in lost_notices"
        );
    }

    #[test]
    fn agent_message_retention_and_priced_skeleton_shrink_match_followup_anchor() {
        let agent_msg_followup = ConversationItem::AgentMessage(protocol::AgentMessageItem {
            notice_seq: 51,
            message_id: "msg-51".into(),
            sender_session_id: "sess-root".into(),
            sender_path: "/root".into(),
            recipient_session_id: "sess-child".into(),
            recipient_path: "/root/child".into(),
            kind: protocol::AgentMessageKind::Followup,
            turn_id: Some("turn-1".into()),
            status: None,
            body: "followup task".into(),
            truncated: false,
        });
        let agent_msg_note = ConversationItem::AgentMessage(protocol::AgentMessageItem {
            notice_seq: 52,
            message_id: "msg-52".into(),
            sender_session_id: "sess-root".into(),
            sender_path: "/root".into(),
            recipient_session_id: "sess-child".into(),
            recipient_path: "/root/child".into(),
            kind: protocol::AgentMessageKind::Message,
            turn_id: None,
            status: None,
            body: "note body".into(),
            truncated: false,
        });
        let agent_msg_result = ConversationItem::AgentMessage(protocol::AgentMessageItem {
            notice_seq: 53,
            message_id: "msg-53".into(),
            sender_session_id: "sess-grandchild".into(),
            sender_path: "/root/child/leaf".into(),
            recipient_session_id: "sess-child".into(),
            recipient_path: "/root/child".into(),
            kind: protocol::AgentMessageKind::TurnResult,
            turn_id: Some("turn-2".into()),
            status: Some(protocol::AgentTurnStatus::Completed),
            body: "leaf done".into(),
            truncated: false,
        });

        let items = vec![
            agent_msg_followup.clone(),
            agent_msg_note.clone(),
            agent_msg_result.clone(),
        ];
        let retained: BTreeSet<u64> = [51, 52, 53].into_iter().collect();
        assert!(summarizer_source(&items, &retained).is_empty());
        assert_eq!(summarizer_source(&items, &BTreeSet::new()).len(), 3);
        assert!(is_skeleton_keepable(&agent_msg_note));
        assert!(is_skeleton_keepable(&agent_msg_result));

        let prompt_item = ConversationItem::user("summarize");
        let staged = compact_stage_items(
            CompactInputStage::Fitted,
            &items,
            &prompt_item,
            100_000,
            0,
            &items,
        );
        assert!(staged.contains(&agent_msg_followup));
        assert!(staged.contains(&agent_msg_note));
        assert!(staged.contains(&agent_msg_result));

        // Verify project_priced_skeleton_shrink uses last_turn_anchor_index (Followup anchor)
        // identically to fit_skeleton_working_tail on text-only child models.
        let large_tail_a = ConversationItem::Assistant(AssistantItem {
            content: "A".repeat(4_000),
            tool_calls: vec![],
            created_at: None,
            display: None,
            phase: None,
            responses_tool_ids_paired: None,
        });
        let large_tail_b = ConversationItem::Assistant(AssistantItem {
            content: "B".repeat(4_000),
            tool_calls: vec![],
            created_at: None,
            display: None,
            phase: None,
            responses_tool_ids_paired: None,
        });
        let skeleton = vec![
            ConversationItem::system("child sys"),
            ConversationItem::user("<environment_context>cwd=/repo</environment_context>"),
            ConversationItem::system_reminder("<fork_context>boundary</fork_context>"),
            agent_msg_followup.clone(),
            large_tail_a.clone(),
            agent_msg_note.clone(),
            large_tail_b.clone(),
            ConversationItem::system_reminder(format!("{CONTINUATION_PREFIX}summary")),
        ];
        let priced = protocol::filter_images_for_model(&skeleton, false).items;
        let item_budget = estimate_items_tokens(&priced).saturating_sub(1_200);
        let direct = fit_skeleton_working_tail(priced.clone(), item_budget);
        let projected = project_priced_skeleton_shrink(skeleton, priced, item_budget);
        assert_eq!(projected, direct);
        assert!(projected.contains(&agent_msg_followup));
        assert!(!projected.contains(&large_tail_a));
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
        let id = bridge.tasks.insert_test_task(
            "cargo test",
            Arc::new(std::sync::Mutex::new(String::new())),
            tools::TaskStatus::Running,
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
                if r.content.contains(RUNTIME_COMPACTION_PREFIX)
                    && r.content.contains(&id)
                    && r.content.contains("cargo test")
        )));
    }

    #[tokio::test]
    async fn compaction_request_carries_session_image_root() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        let (sampler, probe) = scripted_handle(vec![completed_text(&"valid summary ".repeat(50))]);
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
        let file_name = path.file_name().unwrap().to_str().unwrap();
        let expected = path.with_file_name(format!("{file_name}.images"));
        let compact: Vec<_> = probe
            .captured_requests()
            .into_iter()
            .filter(|request| request.tool_choice == protocol::ToolChoice::None)
            .collect();
        assert!(!compact.is_empty());
        for request in &compact {
            assert_eq!(request.image_root, Some(expected.clone()));
        }

        let injected_path = dir.path().join("injected.jsonl");
        let injected =
            ChatStateHandle::spawn_with_writer(injected_path, tokio::io::sink(), "sys".into())
                .await
                .unwrap();
        let (sampler, probe) = scripted_handle(vec![completed_text(&"valid summary ".repeat(50))]);
        let handle = crate::AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            AgentDefinition::builtin(),
            sampler,
            injected.clone(),
            Arc::new(AtomicPermission::deny_by_default()),
            test_wiring(),
        );
        seed_user_turns(&injected, 1, "a1").await;
        let (tx, rx) = oneshot::channel();
        handle.send(SessionCommand::Compact {
            focus: None,
            respond_to: tx,
        });
        let _ = timeout(Duration::from_secs(2), rx).await;
        let compact: Vec<_> = probe
            .captured_requests()
            .into_iter()
            .filter(|request| request.tool_choice == protocol::ToolChoice::None)
            .collect();
        assert!(
            !compact.is_empty(),
            "injected writer must still submit a compaction request"
        );
        for request in &compact {
            assert_eq!(request.image_root, None);
        }
    }

    #[test]
    fn summarizer_prompt_contains_five_sections_and_optional_focus() {
        let base = build_summarizer_prompt(None);
        assert!(base.contains("1. Primary Request and Intent"));
        assert!(base.contains("4. All User Messages"));
        assert!(!base.contains("User-provided context for this compaction"));
        let focused = build_summarizer_prompt(Some("关注 auth"));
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
            "gpt-5",
        ))
    }

    async fn seed_user_turns(chat: &ChatStateHandle, n: usize, assistant_content: &str) {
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

    #[tokio::test]
    async fn degenerate_summary_three_times_fails_closed_without_rewriting_history() {
        let dir = tempfile::tempdir().unwrap();
        let chat = ChatStateHandle::spawn(dir.path().join("s.jsonl"), "sys".into())
            .await
            .unwrap();
        let (sampler, probe) = scripted_handle((0..9).map(|_| completed_text("ok")).collect());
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
            display: None,
            phase: None,
            responses_tool_ids_paired: None,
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
        let requests = probe.captured_requests();
        assert_eq!(
            requests.len(),
            9,
            "all three actual stages retry three times"
        );
        for stage in requests.chunks_exact(3) {
            assert!(
                stage[0].items.len() > 1,
                "real nonempty stage storage, not an empty Vec sentinel"
            );
            assert!(std::ptr::eq(
                stage[0].items.as_ptr(),
                stage[1].items.as_ptr()
            ));
            assert!(
                std::ptr::eq(stage[0].items.as_ptr(), stage[2].items.as_ptr()),
                "actual compact retries must share frozen stage storage"
            );
        }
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
            display: None,
            phase: None,
            responses_tool_ids_paired: None,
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
    async fn overflow_demotes_verbatim_and_retries_fitted() {
        let dir = tempfile::tempdir().unwrap();
        let chat = ChatStateHandle::spawn(dir.path().join("s.jsonl"), "sys".into())
            .await
            .unwrap();
        let scripts = vec![
            ScriptedResponse::Events(vec![SamplingEvent::Error {
                request_id: String::new(),
                error: context_overflow_error(),
            }]),
            completed_text(&"valid summary ".repeat(50)),
        ];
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
        assert_eq!(probe.submits.load(Ordering::SeqCst), 2);
        let compact: Vec<_> = probe
            .captured_requests()
            .into_iter()
            .filter(|request| request.tool_choice == protocol::ToolChoice::None)
            .collect();
        assert_eq!(compact.len(), 2);
        for request in &compact {
            assert!(!request.tools.is_empty());
            assert!(matches!(
                request.items.first(),
                Some(ConversationItem::System(s)) if s.content == "sys"
            ));
            assert!(matches!(
                request.items.last(),
                Some(ConversationItem::User(u))
                    if u.content.contains("1. Primary Request and Intent")
            ));
        }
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
        let (sampler, probe) =
            scripted_handle_with_limits(vec![completed_text("after fail")], 64, 8);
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
            accepted_to: None,
            client_submission: None,
            prompt_id: "go".into(),
            text: "go".into(),
            route: FollowUpRoute::Queue,
            respond_to: tx,
            image_spans: Vec::new(),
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
        assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn compact_keeps_last_route() {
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
            display: None,
            phase: None,
            responses_tool_ids_paired: None,
        })
        .await
        .unwrap();
        chat.append_route(protocol::RouteItem {
            provider: "alpha".into(),
            model: "alpha-model".into(),
            thinking: Some(protocol::ThinkingLevel::Low),
        })
        .await
        .unwrap();
        chat.push_user_message("u2".into()).await.unwrap();
        chat.push_assistant(AssistantItem {
            content: "a2".into(),
            tool_calls: vec![],
            created_at: None,
            display: None,
            phase: None,
            responses_tool_ids_paired: None,
        })
        .await
        .unwrap();
        chat.append_route(protocol::RouteItem {
            provider: "beta".into(),
            model: "beta-model".into(),
            thinking: Some(protocol::ThinkingLevel::High),
        })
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
        let summary_at = items
            .iter()
            .position(|item| {
                matches!(
                    item,
                    ConversationItem::SystemReminder(reminder)
                        if reminder.content.starts_with(CONTINUATION_PREFIX)
                            && reminder.content.contains("valid summary")
                )
            })
            .expect("compaction summary");
        let routes: Vec<_> = items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| match item {
                ConversationItem::Route(route) => Some((index, route)),
                _ => None,
            })
            .collect();
        assert_eq!(routes.len(), 1, "only the pre-compact last route remains");
        let (route_at, route) = routes[0];
        assert!(
            route_at > summary_at,
            "route must follow the summary: summary {summary_at}, route {route_at}"
        );
        assert_eq!(route.provider, "beta");
        assert_eq!(route.model, "beta-model");
        assert_eq!(route.thinking, Some(protocol::ThinkingLevel::High));
        let jsonl = std::fs::read_to_string(chat.path()).unwrap();
        assert!(
            jsonl.starts_with("{\"schema_version\":3}\n"),
            "route in the compacted transcript must write header 3: {jsonl}"
        );
    }

    #[tokio::test]
    async fn compact_keeps_last_route_appended_by_effort_during_summary() {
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
        let route = effort_route();
        let wiring = crate::SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "alpha-model",
        ))
        .with_route_catalog(vec![route.clone()], ThinkingLevel::Medium)
        .with_active_route(route);
        let handle = crate::AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            AgentDefinition::builtin(),
            sampler,
            chat.clone(),
            Arc::new(AtomicPermission::deny_by_default()),
            wiring,
        );
        chat.push_user_message("hello".into()).await.unwrap();
        chat.push_assistant(AssistantItem {
            content: "a1".into(),
            tool_calls: vec![],
            created_at: None,
            display: None,
            phase: None,
            responses_tool_ids_paired: None,
        })
        .await
        .unwrap();

        let (tx, rx) = oneshot::channel();
        handle.send(SessionCommand::Compact {
            focus: None,
            respond_to: tx,
        });
        timeout(Duration::from_secs(2), started.notified())
            .await
            .expect("summary should be in flight");
        handle
            .set_effort(ThinkingLevel::High)
            .await
            .expect("effort during compaction");
        release.notify_one();
        assert_eq!(
            timeout(Duration::from_secs(2), rx).await.unwrap().unwrap(),
            Ok(true)
        );

        let items = chat.items().await.unwrap();
        let routes: Vec<_> = items
            .iter()
            .filter_map(|item| match item {
                ConversationItem::Route(route) => Some(route),
                _ => None,
            })
            .collect();
        assert_eq!(
            routes.len(),
            1,
            "in-compaction effort must replace the stale route"
        );
        assert_eq!(routes[0].provider, "alpha");
        assert_eq!(routes[0].model, "alpha-model");
        assert_eq!(routes[0].thinking, Some(ThinkingLevel::High));
        let summary_at = items
            .iter()
            .position(|item| {
                matches!(
                    item,
                    ConversationItem::SystemReminder(reminder)
                        if reminder.content.starts_with(CONTINUATION_PREFIX)
                )
            })
            .expect("summary");
        let route_at = items
            .iter()
            .position(|item| matches!(item, ConversationItem::Route(_)))
            .expect("route");
        assert!(route_at > summary_at);
    }

    fn effort_route() -> crate::RouteSnapshot {
        crate::RouteSnapshot {
            route_name: "alpha".into(),
            model_id: "alpha-model".into(),
            endpoint: sampler::EndpointUpdate {
                base_url: "https://alpha.example/v1".into(),
                api_key: None,
                api_backend: ApiBackend::ChatCompletions,
                auth_scheme: AuthScheme::None,
                headers: Vec::new(),
                query_params: Vec::new(),
                model: "alpha-model".into(),
                context_window: 100_000,
                max_completion_tokens: 1024,
                context_window_overridden: true,
                max_completion_tokens_overridden: true,
                parallel_tool_calls: None,
                parallel_tool_calls_overridden: false,
                model_discovery: false,
                models_url: None,
                models_inherit_request_config: false,
                include_stream_options: true,
                accepts_images: true,
            },
            parallel_tool_calls: None,
            reasoning: true,
            startup_thinking: Some(ThinkingLevel::Low),
            thinking_map: BTreeMap::from([
                (ThinkingLevel::Low, "low-wire".to_string()),
                (ThinkingLevel::High, "high-wire".to_string()),
            ]),
        }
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
            display: None,
            phase: None,
            responses_tool_ids_paired: None,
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
            display: None,
            phase: None,
            responses_tool_ids_paired: None,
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
            display: None,
            phase: None,
            responses_tool_ids_paired: None,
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
