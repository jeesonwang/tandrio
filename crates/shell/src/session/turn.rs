use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use chat::{rewind::CheckpointTaint, ChatError, CONTINUATION_PREFIX};
use protocol::{
    repair_assistant_tool_arguments, validate_provider_state_limits, ApiBackend, ConversationItem,
    ConversationResponse, ImageRef, InvocationOutcome, InvocationPhase, ReasoningRequest,
    SkillInvocationDisplay, StopReason, ThinkingLevel, UsageCompleteness, UserItem,
};
use sampler::{
    estimate_request_token_budget, SamplerHandle, SamplingError, SamplingEvent, SamplingPermit,
    TurnSampling,
};
use skills::{
    load_prepared, load_prepared_from, prepare_skill_call, InvocationSource, LoadedSkill,
    PreparedSkillCall, SkillError,
};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::task::{AbortHandle, JoinHandle};
use tokio_util::sync::CancellationToken;
use tools::{
    bounded_display_text, sanitize_display_text, PermissionDecision, PolicyVerdict, ToolAccess,
    TOOL_DISPLAY_VERSION,
};

use super::compact::{format_unconfirmed, CompactFailKind, CompactOutcome};
use super::compact_policy::{CompactTrigger, CompactTurnState};
use super::mentions::{attach_mentions, emit_attach_skip_notices};
use super::stationarity::{
    is_true_noop_step, stationarity_nudge, step_signature, IdenticalToolCallRun,
};
use super::tool_calls::{
    execute_tool_calls_with_batch, fail_truncated_tool_calls_with_batch, ToolBatch,
};
use super::{
    SessionEvent, SessionEventSender, SharedSamplerEvents, TurnCtx, TurnKey, TurnOutcome,
    TurnPreparation, TurnRequest,
};

static NEXT_TURN_PANIC: AtomicBool = AtomicBool::new(false);

/// The next turn worker panics once. Integration tests use this; production never arms it.
pub fn arm_next_turn_panic() {
    NEXT_TURN_PANIC.store(true, Ordering::SeqCst);
}

struct ClearTurn {
    permission: Arc<dyn tools::PermissionHandle>,
    interaction: Option<Arc<dyn tools::interaction::InteractionHandle>>,
    owner: protocol::ExecutionOwner,
    generation: u64,
}

impl Drop for ClearTurn {
    fn drop(&mut self) {
        self.permission.clear_turn(&self.owner, self.generation);
        if let Some(interaction) = &self.interaction {
            interaction.clear_turn(&self.owner, self.generation);
        }
    }
}

struct TurnInteractionEvents {
    events: SessionEventSender,
}

impl tools::interaction::InteractionNotifier for TurnInteractionEvents {
    fn opened(&self, key: &str) {
        let _ = self.events.send(SessionEvent::InteractionOpened {
            key: key.to_string(),
        });
    }

    fn closed(&self, key: &str) {
        let _ = self.events.send(SessionEvent::InteractionClosed {
            key: key.to_string(),
        });
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoreTurnPhase {
    Executing,
    CommittingConfig,
    Draining,
    Idle,
}

pub(crate) struct TurnFinished {
    pub prompt_id: String,
    pub outcome: TurnOutcome,
}

pub(crate) enum SampleOut {
    Response(ConversationResponse),
    Outcome(TurnOutcome),
    Error(SamplingError),
}

pub(crate) struct CurrentRequestGuard {
    slot: Arc<Mutex<Option<String>>>,
}

impl CurrentRequestGuard {
    pub(crate) fn set(slot: Arc<Mutex<Option<String>>>, request_id: String) -> Self {
        *slot.lock().expect("current request id") = Some(request_id);
        Self { slot }
    }
}

impl Drop for CurrentRequestGuard {
    fn drop(&mut self) {
        *self.slot.lock().expect("current request id") = None;
    }
}

async fn persist_sample_response(
    ctx: &TurnCtx,
    anchor: chat::RequestAnchor,
    mut response: ConversationResponse,
    batch_mode: chat::ToolBatchMode,
) -> Result<Option<chat::ToolBatchRecord>, ChatError> {
    chat::validate_jsonl_items(&response.items)?;
    let display_content = ctx
        .events
        .prepare_native_assistants(&mut response.items)
        .map_err(ChatError::PersistenceFailed)?;
    let batch_request = if response
        .items
        .iter()
        .any(|item| matches!(item, ConversationItem::Assistant(a) if !a.tool_calls.is_empty()))
    {
        ctx.events
            .tool_batch_request(batch_mode)
            .map_err(ChatError::PersistenceFailed)?
    } else {
        None
    };
    let extension = crate::skill_extension_context(&ctx.extensions.skills());
    let committed = ctx
        .chat
        .commit_sample_with_batch(
            anchor,
            response.items,
            response.usage.unwrap_or_default(),
            &extension,
            display_content,
            batch_request,
        )
        .await?;
    ctx.events
        .native_history_position(committed.next_assistant_ordinal)
        .map_err(ChatError::PersistenceFailed)?;
    Ok(committed.tool_batch)
}

enum HardCompactAction {
    Continue,
    Return(TurnOutcome),
    FallThrough,
}

struct HardCompactWindow {
    window: u64,
    has_compaction_continuation: bool,
}

async fn try_hard_compact(
    ctx: &TurnCtx,
    cancel: &CancellationToken,
    exec: &TurnExecution,
    turn: &mut CompactTurnState,
    limits: HardCompactWindow,
    images_omitted_emitted: &AtomicBool,
    permit: Option<&SamplingPermit>,
) -> HardCompactAction {
    let HardCompactWindow {
        window,
        has_compaction_continuation,
    } = limits;
    match super::compact::compact_chat(
        ctx,
        cancel,
        None,
        &exec.tools,
        &exec.extension_context,
        images_omitted_emitted,
        permit,
    )
    .await
    {
        Ok(CompactOutcome::Compacted {
            before_tokens,
            after_tokens,
            request_tokens,
            ..
        }) => {
            turn.record_success(before_tokens, after_tokens);
            if request_tokens > window {
                ctx.compact.suppress_sticky();
            }
            HardCompactAction::Continue
        }
        Ok(CompactOutcome::NothingToCompact) => {
            if has_compaction_continuation {
                ctx.compact.suppress_sticky();
            }
            HardCompactAction::FallThrough
        }
        Ok(CompactOutcome::Failed { kind, .. }) => {
            if let Some(outcome) = budget_turn_outcome(&ctx.events) {
                return HardCompactAction::Return(outcome);
            }
            match kind {
                CompactFailKind::Size => ctx.compact.suppress_sticky(),
                CompactFailKind::Transient => ctx.compact.suppress_turn(),
            }
            HardCompactAction::FallThrough
        }
        Ok(CompactOutcome::Cancelled) => {
            if let Some(outcome) = budget_turn_outcome(&ctx.events) {
                HardCompactAction::Return(outcome)
            } else {
                HardCompactAction::Return(TurnOutcome::Cancelled)
            }
        }
        Ok(CompactOutcome::Unconfirmed {
            id,
            committed,
            message,
            terminal_undelivered,
        }) => {
            let message = format_unconfirmed(id, message, terminal_undelivered);
            if committed || terminal_undelivered {
                HardCompactAction::Return(TurnOutcome::Error { message })
            } else {
                ctx.compact.suppress_turn();
                HardCompactAction::FallThrough
            }
        }
        Err(error) => HardCompactAction::Return(persistence_outcome(&ctx.events, error)),
    }
}

enum PrepareOutcome {
    Ready,
    Cancelled,
    Failed(String),
}

const MAX_PREPARE_CATALOG_REFRESHES: u32 = 1;

async fn prepare_turn(
    prompt_id: &str,
    ctx: &TurnCtx,
    cancel: &CancellationToken,
) -> PrepareOutcome {
    if cancel.is_cancelled() {
        return PrepareOutcome::Cancelled;
    }
    if !ctx.extensions.has_enabled_mcp_servers() {
        return PrepareOutcome::Ready;
    }

    let mut refreshes = 0u32;
    loop {
        if cancel.is_cancelled() {
            return PrepareOutcome::Cancelled;
        }
        if refreshes < MAX_PREPARE_CATALOG_REFRESHES && ctx.extensions.start_refresh_if_dirty() {
            refreshes += 1;
            let _ = ctx.events.send(SessionEvent::TurnPreparing {
                prompt_id: prompt_id.to_string(),
                step: TurnPreparation::RefreshCatalog,
            });
            if let Err(error) = ctx.extensions.run_refresh(cancel, &ctx.bridge).await {
                return if error == "cancelled" {
                    PrepareOutcome::Cancelled
                } else {
                    PrepareOutcome::Failed(error)
                };
            }
            continue;
        }

        if ctx.extensions.should_wait_for_extensions() {
            ctx.extensions.note_wait_for_extensions();
            let _ = ctx.events.send(SessionEvent::TurnPreparing {
                prompt_id: prompt_id.to_string(),
                step: TurnPreparation::WaitForExtensions,
            });
            if let Err(error) = ctx.extensions.wait_until_idle(cancel).await {
                return if error == "cancelled" {
                    PrepareOutcome::Cancelled
                } else {
                    PrepareOutcome::Failed(error)
                };
            }
            continue;
        }
        break;
    }

    if cancel.is_cancelled() {
        PrepareOutcome::Cancelled
    } else {
        PrepareOutcome::Ready
    }
}

fn emit_skill_update(
    ctx: &TurnCtx,
    prompt_id: &str,
    phase: Option<InvocationPhase>,
    outcome: Option<InvocationOutcome>,
    display: Option<SkillInvocationDisplay>,
    error: Option<String>,
) {
    let _ = ctx.events.send(SessionEvent::SkillInvocationUpdated {
        prompt_id: prompt_id.to_string(),
        phase,
        outcome,
        display,
        error,
    });
}

fn skill_invocation_display(
    loaded: &LoadedSkill,
    args: &str,
    original_input: &str,
) -> SkillInvocationDisplay {
    let (args_preview, _) = bounded_display_text(args);
    let (body_preview, body_truncated) = bounded_display_text(&loaded.raw_markdown);
    SkillInvocationDisplay {
        version: TOOL_DISPLAY_VERSION,
        name: sanitize_display_text(&loaded.name),
        source: sanitize_display_text(&loaded.source),
        base_directory: sanitize_display_text(&loaded.base_directory.to_string_lossy()),
        original_input: original_input.to_string(),
        args_preview,
        body_preview,
        body_truncated,
    }
}

fn skill_user_content(loaded: &LoadedSkill, args: &str) -> String {
    let mut content = format!(
        "Skill: {}\nSource: {}\nBase directory: {}",
        loaded.name,
        loaded.source,
        loaded.base_directory.display()
    );
    if !args.is_empty() {
        content.push_str("\nArguments: ");
        content.push_str(args);
    }
    content.push_str("\n\n");
    content.push_str(&loaded.content);
    content
}

fn skill_error_outcome(err: SkillError) -> (InvocationOutcome, String) {
    let message = err.to_string();
    let outcome = match err {
        SkillError::InvocationDenied(_) | SkillError::Disabled(_) => InvocationOutcome::Denied,
        SkillError::Cancelled => InvocationOutcome::Cancelled,
        _ => InvocationOutcome::Failed,
    };
    (outcome, message)
}

async fn authorize_skill_read(
    ctx: &TurnCtx,
    prompt_id: &str,
    prepared: &PreparedSkillCall,
    cancel: &CancellationToken,
) -> Result<(), TurnOutcome> {
    let published = tokio::select! {
        biased;
        _ = cancel.cancelled() => false,
        published = ctx.permission.wait_child_publication() => published,
    };
    if !published {
        return Err(TurnOutcome::Cancelled);
    }
    let accesses = vec![ToolAccess::Read(Some(prepared.path.clone()))];
    let evaluated = ctx.policy.policy.evaluate_all(&accesses, &ctx.cwd);
    match evaluated.verdict {
        Some(PolicyVerdict::Deny(reason)) => {
            let message = format!("permission denied: {reason}");
            emit_skill_update(
                ctx,
                prompt_id,
                None,
                Some(InvocationOutcome::Denied),
                None,
                Some(message.clone()),
            );
            Err(TurnOutcome::Error { message })
        }
        Some(PolicyVerdict::Ask(_)) if !ctx.permission.bypass() => {
            emit_skill_update(
                ctx,
                prompt_id,
                Some(InvocationPhase::AwaitingPermission),
                None,
                None,
                None,
            );
            let summary = format!("Read skill {}", prepared.name);
            let decision = tokio::select! {
                biased;
                _ = cancel.cancelled() => PermissionDecision::Cancelled,
                decision = ctx.permission.request("load_skill", &summary, None) => decision,
            };
            match decision {
                PermissionDecision::Allow => Ok(()),
                PermissionDecision::Deny => {
                    let message = "permission denied".to_string();
                    emit_skill_update(
                        ctx,
                        prompt_id,
                        None,
                        Some(InvocationOutcome::Denied),
                        None,
                        Some(message.clone()),
                    );
                    Err(TurnOutcome::Error { message })
                }
                PermissionDecision::Cancelled => {
                    emit_skill_update(
                        ctx,
                        prompt_id,
                        None,
                        Some(InvocationOutcome::Cancelled),
                        None,
                        Some("cancelled".into()),
                    );
                    Err(TurnOutcome::Cancelled)
                }
            }
        }
        _ => Ok(()),
    }
}

pub(crate) async fn load_user_skill_for_client(
    prompt_id: &str,
    name: &str,
    args: &str,
    original_input: &str,
    ctx: &TurnCtx,
    cancel: &CancellationToken,
) -> Result<PreparedTurnInput, TurnOutcome> {
    load_user_skill(prompt_id, name, args, original_input, ctx, cancel).await
}

async fn load_user_skill(
    prompt_id: &str,
    name: &str,
    args: &str,
    original_input: &str,
    ctx: &TurnCtx,
    cancel: &CancellationToken,
) -> Result<PreparedTurnInput, TurnOutcome> {
    let _ = ctx.events.send(SessionEvent::TurnPreparing {
        prompt_id: prompt_id.to_string(),
        step: TurnPreparation::LoadUserSkill,
    });
    emit_skill_update(
        ctx,
        prompt_id,
        Some(InvocationPhase::Preparing),
        None,
        None,
        None,
    );
    if cancel.is_cancelled() {
        emit_skill_update(
            ctx,
            prompt_id,
            None,
            Some(InvocationOutcome::Cancelled),
            None,
            Some("cancelled".into()),
        );
        return Err(TurnOutcome::Cancelled);
    }
    let catalog = ctx.extensions.skills();
    let prepared = match prepare_skill_call(catalog, name, args, InvocationSource::User) {
        Ok(prepared) => prepared,
        Err(err) => {
            let cancelled = matches!(&err, SkillError::Cancelled);
            let (outcome, message) = skill_error_outcome(err);
            emit_skill_update(
                ctx,
                prompt_id,
                None,
                Some(outcome),
                None,
                Some(message.clone()),
            );
            return Err(if cancelled {
                TurnOutcome::Cancelled
            } else {
                TurnOutcome::Error { message }
            });
        }
    };
    authorize_skill_read(ctx, prompt_id, &prepared, cancel).await?;
    if cancel.is_cancelled() {
        emit_skill_update(
            ctx,
            prompt_id,
            None,
            Some(InvocationOutcome::Cancelled),
            None,
            Some("cancelled".into()),
        );
        return Err(TurnOutcome::Cancelled);
    }
    let loaded = if let Some(source) = ctx.extensions.discovery_source() {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                emit_skill_update(ctx, prompt_id, None, Some(InvocationOutcome::Cancelled), None,
                    Some("cancelled".into()));
                return Err(TurnOutcome::Cancelled);
            }
            result = load_prepared_from(&prepared, source.as_ref()) => Ok(result),
        }
    } else {
        tokio::task::spawn_blocking(move || load_prepared(&prepared)).await
    };
    if cancel.is_cancelled() {
        emit_skill_update(
            ctx,
            prompt_id,
            None,
            Some(InvocationOutcome::Cancelled),
            None,
            Some("cancelled".into()),
        );
        return Err(TurnOutcome::Cancelled);
    }
    let loaded = match loaded {
        Ok(Ok(loaded)) => loaded,
        Ok(Err(err)) => {
            let cancelled = matches!(&err, SkillError::Cancelled);
            let (outcome, message) = skill_error_outcome(err);
            emit_skill_update(
                ctx,
                prompt_id,
                None,
                Some(outcome),
                None,
                Some(message.clone()),
            );
            return Err(if cancelled {
                TurnOutcome::Cancelled
            } else {
                TurnOutcome::Error { message }
            });
        }
        Err(err) => {
            let message = format!("skill load failed: {err}");
            emit_skill_update(
                ctx,
                prompt_id,
                None,
                Some(InvocationOutcome::Failed),
                None,
                Some(message.clone()),
            );
            return Err(TurnOutcome::Error { message });
        }
    };
    let display = skill_invocation_display(&loaded, args, original_input);
    emit_skill_update(
        ctx,
        prompt_id,
        None,
        Some(InvocationOutcome::Succeeded),
        Some(display.clone()),
        None,
    );
    Ok(PreparedTurnInput {
        persisted_prompt_index: None,
        content: skill_user_content(&loaded, args),
        images: Vec::new(),
        skill_invocation: Some(display),
    })
}

pub(crate) fn persistence_outcome(events: &SessionEventSender, error: ChatError) -> TurnOutcome {
    let message = error.to_string();
    let _ = events.send(SessionEvent::Error {
        message: message.clone(),
    });
    TurnOutcome::Error { message }
}

pub(crate) fn stamp_reasoning(
    request: &mut protocol::RequestBuilder,
    ctx: &TurnCtx,
) -> Result<(), protocol::BudgetExceeded> {
    if !ctx.reasoning {
        return request.set_reasoning(&ReasoningRequest::Omit);
    }
    let level = *ctx.thinking_level.lock().unwrap_or_else(|p| p.into_inner());
    let Some(level) = level else {
        return request.set_reasoning(&ReasoningRequest::Omit);
    };
    let Some(effort) = ctx.thinking_map.get(&level) else {
        return request.set_reasoning(&ReasoningRequest::Omit);
    };
    if ctx.provider_scope.backend == ApiBackend::Messages && level == ThinkingLevel::Off {
        request.set_reasoning(&ReasoningRequest::MessagesDisabled)
    } else {
        request.set_reasoning_effort(effort, ctx.provider_scope.backend == ApiBackend::Messages)
    }
}

fn budget_filtered_request(
    req: &mut protocol::RequestBuilder,
    accepts_images: bool,
) -> Result<(sampler::RequestTokenEstimate, bool), protocol::BudgetExceeded> {
    let omitted = req.filter_images(accepts_images)?;
    Ok((estimate_request_token_budget(req), omitted))
}

fn request_has_compaction_continuation(items: &[ConversationItem]) -> bool {
    items.iter().any(|item| {
        matches!(
            item,
            ConversationItem::SystemReminder(reminder)
                if reminder.content.starts_with(CONTINUATION_PREFIX)
        )
    })
}

/// Runs one user conversation turn until the model returns a final response,
/// a tool execution stops the turn, or cancellation/error handling terminates it.
///
/// The function persists the user message, repeatedly samples the model, executes
/// returned tool calls, persists their results, and feeds those results into the
/// next model request.
///
/// # Arguments
///
/// * `user_text` - The user's input text that starts this conversation turn.
/// * `cancel` - A cancellation token used to stop the turn and any active work.
/// * `ctx` - Shared session state and services, including chat persistence, the
///   sampler, tools, permissions, model configuration, and event reporting.
pub(crate) struct TurnExecution {
    tools: tools::ToolSnapshot,
    extension_context: String,
}

pub(crate) struct TurnStart {
    pub request: TurnRequest,
    pub persisted_prompt_index: Option<u64>,
}

pub(crate) struct PreparedTurnInput {
    pub(crate) persisted_prompt_index: Option<u64>,
    pub(crate) content: String,
    pub(crate) images: Vec<ImageRef>,
    pub(crate) skill_invocation: Option<SkillInvocationDisplay>,
}

async fn inject_at_safe_point(
    ctx: &TurnCtx,
    target: &TurnKey,
    cancel: &CancellationToken,
    identical_tool_calls: &mut IdenticalToolCallRun,
    close_if_empty: bool,
) -> Result<bool, TurnOutcome> {
    let injected = super::steer::inject_pending_steers(ctx, target, cancel, close_if_empty).await?;
    if injected {
        identical_tool_calls.reset();
    }
    Ok(injected)
}

pub(crate) async fn process_conversation_turn(
    input: PreparedTurnInput,
    cancel: CancellationToken,
    ctx: TurnCtx,
    exec: TurnExecution,
    target: TurnKey,
    sampling: Option<SamplingPermit>,
) -> TurnOutcome {
    let prompt_index = match input.persisted_prompt_index {
        Some(index) => index,
        None => match ctx.chat.reserve_prompt_index().await {
            Ok(index) => index,
            Err(error) => return persistence_outcome(&ctx.events, error),
        },
    };
    if let Ok(mut turn) = ctx.change_turn.lock() {
        *turn = prompt_index.to_string();
    }
    let turn_owner = protocol::ExecutionOwner {
        session_id: ctx.executor_session_id.clone(),
        executor_id: Some(ctx.executor_session_id.clone()),
        turn_id: Some(prompt_index.to_string()),
    };
    ctx.permission.bind_turn(&turn_owner, prompt_index, &cancel);
    let interaction = ctx.bridge.interaction();
    if let Some(interaction) = &interaction {
        interaction.bind_turn(&turn_owner, prompt_index, &cancel);
        interaction.attach_notifier(Arc::new(TurnInteractionEvents {
            events: ctx.events.clone(),
        }));
    }
    let _clear_turn = ClearTurn {
        permission: Arc::clone(&ctx.permission),
        interaction,
        owner: turn_owner,
        generation: prompt_index,
    };
    ctx.events.set_turn(&target.prompt_id);
    if let Err(error) = ctx
        .chat
        .associate_prompt_id(&target.prompt_id, prompt_index)
        .await
    {
        return persistence_outcome(&ctx.events, error);
    }
    ctx.rewind.begin_prompt(prompt_index);
    if ctx.rewind.agents_are_open() {
        ctx.rewind.mark_taint(CheckpointTaint::Subagent {
            reason: crate::subagents::SUBAGENT_TAINT_REASON.to_string(),
        });
    }
    ctx.compact.begin_prompt();
    let attached = attach_mentions(&ctx.cwd, &ctx.policy, &input.content);
    if input.persisted_prompt_index.is_none() {
        if let Err(error) = ctx
            .chat
            .push_item(ConversationItem::User(UserItem {
                client_message: None,
                content: input.content,
                images: input.images,
                prompt_index: Some(prompt_index),
                skill_invocation: input.skill_invocation,
                created_at: None,
                interjection: false,
            }))
            .await
        {
            ctx.rewind
                .mark_taint(CheckpointTaint::IncompleteCheckpoint {
                    reason: "indexed user persistence failed".into(),
                });
            if let Err(rewind_error) = ctx.rewind.finalize().await {
                return TurnOutcome::Error {
                    message: rewind_error.to_string(),
                };
            }
            return persistence_outcome(&ctx.events, error);
        }
    }
    emit_attach_skip_notices(&ctx.events, &attached.skips);

    let mut identical_tool_calls = IdenticalToolCallRun::default();
    let mut tool_turn_count = 1u32;
    let mut turn = CompactTurnState {
        successful: 0,
        last_before: 0,
        last_after: 0,
    };
    let images_omitted_emitted = AtomicBool::new(false);
    loop {
        match inject_at_safe_point(&ctx, &target, &cancel, &mut identical_tool_calls, false).await {
            Ok(_) => {}
            Err(outcome) => return outcome,
        }
        if identical_tool_calls.run_len >= identical_tool_calls.hard_stop_threshold() {
            return TurnOutcome::StationarityEnded;
        }
        if identical_tool_calls.take_nudge() {
            if let Err(error) = ctx
                .chat
                .push_system_reminder(stationarity_nudge(
                    &identical_tool_calls.tool_name,
                    identical_tool_calls.run_len,
                ))
                .await
            {
                return persistence_outcome(&ctx.events, error);
            }
        }

        let tools = exec.tools.definitions();
        let chat_request = match ctx
            .chat
            .build_request_with_extension_context_budget(
                tools,
                ctx.provider_scope.clone(),
                exec.extension_context.clone(),
                ctx.events.budget(),
            )
            .await
        {
            Ok(chat_request) => chat_request,
            Err(error) => return persistence_outcome(&ctx.events, error),
        };
        let sample_anchor = chat_request.anchor.clone();
        let mut req = match chat_request.request.into_builder() {
            Ok(req) => req,
            Err(_) => return persistence_outcome(&ctx.events, ChatError::ContentBudgetExceeded),
        };
        if req
            .append_user_attachments(prompt_index, &attached.blocks)
            .is_err()
        {
            return persistence_outcome(&ctx.events, ChatError::ContentBudgetExceeded);
        }
        let (token_estimate, images_omitted) =
            match budget_filtered_request(&mut req, ctx.accepts_images) {
                Ok(estimate) => estimate,
                Err(_) => {
                    return persistence_outcome(&ctx.events, ChatError::ContentBudgetExceeded)
                }
            };
        let estimated_input_tokens = super::compact::compact_decision_tokens(
            ctx.accepts_images,
            chat_request
                .ledger
                .effective_input_tokens(token_estimate.input_tokens()),
            token_estimate,
        );
        let has_compaction_continuation = request_has_compaction_continuation(&req.items);
        let window = ctx.sampler.context_window();
        let suppressed = ctx.compact.load();
        let auto = turn.allow(CompactTrigger::Auto, suppressed, estimated_input_tokens)
            && super::compact::should_auto_compact(
                estimated_input_tokens,
                window,
                ctx.sampler.auto_compact_threshold_percent(),
            );
        let hard = turn.allow(CompactTrigger::Hard, suppressed, estimated_input_tokens)
            && estimated_input_tokens > window;
        if auto || hard {
            match super::compact::compact_chat(
                &ctx,
                &cancel,
                None,
                &exec.tools,
                &exec.extension_context,
                &images_omitted_emitted,
                sampling.as_ref(),
            )
            .await
            {
                Ok(CompactOutcome::Compacted {
                    before_tokens,
                    after_tokens,
                    request_tokens,
                    ..
                }) => {
                    turn.record_success(before_tokens, after_tokens);
                    if request_tokens > window {
                        ctx.compact.suppress_sticky();
                    }
                    continue;
                }
                Ok(CompactOutcome::NothingToCompact) => {
                    if hard && has_compaction_continuation {
                        ctx.compact.suppress_sticky();
                    }
                }
                Ok(CompactOutcome::Failed { kind, .. }) => {
                    if let Some(outcome) = budget_turn_outcome(&ctx.events) {
                        return outcome;
                    }
                    match kind {
                        CompactFailKind::Size => ctx.compact.suppress_sticky(),
                        CompactFailKind::Transient => ctx.compact.suppress_turn(),
                    }
                }
                Ok(CompactOutcome::Cancelled) => {
                    if let Some(outcome) = budget_turn_outcome(&ctx.events) {
                        return outcome;
                    }
                    return TurnOutcome::Cancelled;
                }
                Ok(CompactOutcome::Unconfirmed {
                    id,
                    committed,
                    message,
                    terminal_undelivered,
                }) => {
                    let message = format_unconfirmed(id, message, terminal_undelivered);
                    if committed || terminal_undelivered {
                        return TurnOutcome::Error { message };
                    }
                    ctx.compact.suppress_turn();
                }
                Err(error) => return persistence_outcome(&ctx.events, error),
            }
        }
        let request_id = uuid::Uuid::now_v7().to_string();
        let _current = CurrentRequestGuard::set(ctx.current_request_id.clone(), request_id.clone());
        if let Some(outcome) = budget_turn_outcome(&ctx.events) {
            return outcome;
        }
        if cancel.is_cancelled() {
            return TurnOutcome::Cancelled;
        }
        if images_omitted && !images_omitted_emitted.swap(true, Ordering::Relaxed) {
            let _ = ctx.events.send(SessionEvent::ImagesOmitted);
        }
        if stamp_reasoning(&mut req, &ctx).is_err() {
            return persistence_outcome(&ctx.events, ChatError::ContentBudgetExceeded);
        }
        if let Some(permit) = sampling.as_ref() {
            if req.set_route(permit.replay_scope()).is_err() {
                return persistence_outcome(&ctx.events, ChatError::ContentBudgetExceeded);
            }
        }
        if let Err(error) = ctx.sampler.submit_for_turn(
            request_id.clone(),
            req.freeze(),
            Some(token_estimate),
            sampling.as_ref(),
        ) {
            if error == sampler::SamplingAccessError::ContentBudgetExceeded {
                fail_content_budget(&ctx, &cancel);
            }
            return TurnOutcome::Error {
                message: error.to_string(),
            };
        }
        let mut response = match drain_sample(
            ctx.sampler.clone(),
            ctx.sampler_events.clone(),
            &ctx.events,
            &cancel,
            &request_id,
        )
        .await
        {
            SampleOut::Response(response) => response,
            SampleOut::Outcome(outcome) => return outcome,
            SampleOut::Error(error) => {
                if matches!(error, SamplingError::ProviderRefusal { .. }) {
                    ctx.events
                        .set_stop_cause(super::events::StopCause::ProviderRefusal);
                    if let Err(exclude_error) = ctx
                        .chat
                        .exclude_turn_from_model_context(&target.prompt_id)
                        .await
                    {
                        return persistence_outcome(&ctx.events, exclude_error);
                    }
                    return TurnOutcome::Error {
                        message: error.to_string(),
                    };
                }
                if matches!(error, SamplingError::BudgetExceeded { .. }) {
                    fail_content_budget(&ctx, &cancel);
                    return TurnOutcome::Error {
                        message: error.to_string(),
                    };
                }
                if error.is_context_overflow_hint()
                    && turn.allow(
                        CompactTrigger::Hard,
                        ctx.compact.load(),
                        estimated_input_tokens,
                    )
                {
                    match try_hard_compact(
                        &ctx,
                        &cancel,
                        &exec,
                        &mut turn,
                        HardCompactWindow {
                            window,
                            has_compaction_continuation,
                        },
                        &images_omitted_emitted,
                        sampling.as_ref(),
                    )
                    .await
                    {
                        HardCompactAction::Continue => continue,
                        HardCompactAction::Return(outcome) => return outcome,
                        HardCompactAction::FallThrough => {
                            return sample_error(&ctx.events, error).into_outcome();
                        }
                    }
                }
                return sample_error(&ctx.events, error).into_outcome();
            }
        };
        drop(_current);

        let final_text = response.text();
        repair_assistant_tool_arguments(&mut response.items);
        let tool_calls = response.tool_calls();
        let stop_reason = response.stop_reason;
        if stop_reason == Some(StopReason::ProviderRefusal) {
            ctx.events
                .set_stop_cause(super::events::StopCause::ProviderRefusal);
            if let Err(error) = ctx
                .chat
                .exclude_turn_from_model_context(&target.prompt_id)
                .await
            {
                return persistence_outcome(&ctx.events, error);
            }
        } else if stop_reason == Some(StopReason::MaxTokens) && tool_calls.is_empty() {
            ctx.events
                .set_stop_cause(super::events::StopCause::TokenLimit);
        }
        if let Err(error) = validate_provider_state_limits(&response.items) {
            let message = error.to_string();
            let _ = ctx.events.send(SessionEvent::Error {
                message: message.clone(),
            });
            return TurnOutcome::Error { message };
        }
        // Usage can show an overflow that the preflight estimate missed: an empty
        // completion whose input already exceeds the window, or a length stop that
        // produced no output after filling at least 99% of it. Cached tokens are
        // already inside input_tokens. Compact before persisting either case.
        if let Some(input) = reported_overflow_input(&response, window) {
            if turn.allow(CompactTrigger::Hard, ctx.compact.load(), input) {
                match try_hard_compact(
                    &ctx,
                    &cancel,
                    &exec,
                    &mut turn,
                    HardCompactWindow {
                        window,
                        has_compaction_continuation,
                    },
                    &images_omitted_emitted,
                    sampling.as_ref(),
                )
                .await
                {
                    HardCompactAction::Continue => continue,
                    HardCompactAction::Return(outcome) => return outcome,
                    HardCompactAction::FallThrough => {}
                }
            }
        }
        // Judge completion from items only: an empty CC stream (items=[]) is Empty,
        // while a response containing only Reasoning items is Completed.
        // Do not also check final_text.is_empty(), which would misclassify an empty Assistant.
        if response.items.is_empty() {
            match inject_at_safe_point(&ctx, &target, &cancel, &mut identical_tool_calls, true)
                .await
            {
                Ok(true) => continue,
                Ok(false) => return TurnOutcome::Empty,
                Err(outcome) => return outcome,
            }
        }
        let batch_mode = if stop_reason == Some(StopReason::MaxTokens) {
            chat::ToolBatchMode::Truncated
        } else {
            chat::ToolBatchMode::Normal
        };
        let committed_batch =
            match persist_sample_response(&ctx, sample_anchor, response, batch_mode).await {
                Ok(batch) => batch,
                Err(error) => return persistence_outcome(&ctx.events, error),
            };
        if tool_calls.is_empty() {
            let chat_request = match ctx
                .chat
                .build_request_with_extension_context_budget(
                    exec.tools.definitions(),
                    ctx.provider_scope.clone(),
                    exec.extension_context.clone(),
                    ctx.events.budget(),
                )
                .await
            {
                Ok(chat_request) => chat_request,
                Err(error) => return persistence_outcome(&ctx.events, error),
            };
            let mut req = match chat_request.request.into_builder() {
                Ok(req) => req,
                Err(_) => {
                    return persistence_outcome(&ctx.events, ChatError::ContentBudgetExceeded)
                }
            };
            if req
                .append_user_attachments(prompt_index, &attached.blocks)
                .is_err()
            {
                return persistence_outcome(&ctx.events, ChatError::ContentBudgetExceeded);
            }
            let (token_estimate, _images_omitted) =
                match budget_filtered_request(&mut req, ctx.accepts_images) {
                    Ok(estimate) => estimate,
                    Err(_) => {
                        return persistence_outcome(&ctx.events, ChatError::ContentBudgetExceeded)
                    }
                };
            let ledger_effective = chat_request
                .ledger
                .effective_input_tokens(token_estimate.input_tokens());
            let occupancy = super::compact::compact_decision_tokens(
                ctx.accepts_images,
                ledger_effective,
                token_estimate,
            );
            let has_compaction_continuation = request_has_compaction_continuation(&req.items);
            let over_window = if ctx.accepts_images {
                ledger_effective > window
            } else {
                occupancy > window
            };
            if over_window && turn.allow(CompactTrigger::Hard, ctx.compact.load(), occupancy) {
                match try_hard_compact(
                    &ctx,
                    &cancel,
                    &exec,
                    &mut turn,
                    HardCompactWindow {
                        window,
                        has_compaction_continuation,
                    },
                    &images_omitted_emitted,
                    sampling.as_ref(),
                )
                .await
                {
                    HardCompactAction::Continue => continue,
                    HardCompactAction::Return(outcome) => return outcome,
                    HardCompactAction::FallThrough => {}
                }
            }
            match inject_at_safe_point(&ctx, &target, &cancel, &mut identical_tool_calls, true)
                .await
            {
                Ok(true) => continue,
                Ok(false) => return TurnOutcome::Completed { final_text },
                Err(outcome) => return outcome,
            }
        }

        let step_tool_name = tool_calls
            .first()
            .map(|call| call.name.as_str())
            .unwrap_or_default();
        let is_true_noop = is_true_noop_step(&tool_calls);
        identical_tool_calls.observe(&step_signature(&tool_calls), step_tool_name, is_true_noop);

        // A background Bash process can emit while any tool batch runs (for
        // example get_task_output). Prepay before the batch and publish only
        // after it completes, so the next sample waits for its accepted output
        // prefix and the corresponding physical-write budget release.
        let output_barrier = if ctx.events.has_processing() && !tool_calls.is_empty() {
            let budget = ctx.events.budget();
            let (receipt, received) =
                match super::events::OutputBarrierReceipt::channel(budget.as_ref()) {
                    Ok(value) => value,
                    Err(_) => {
                        fail_content_budget(&ctx, &cancel);
                        return TurnOutcome::Error {
                            message: "content budget exceeded".into(),
                        };
                    }
                };
            let event = SessionEvent::OutputBarrier { receipt };
            let mut failure = None;
            match ctx.events.prepare_event(event, &mut failure) {
                Ok(prepared) => Some((prepared, received)),
                Err(_) => {
                    fail_content_budget(&ctx, &cancel);
                    return TurnOutcome::Error {
                        message: "content budget exceeded".into(),
                    };
                }
            }
        } else {
            None
        };

        let batch = if stop_reason == Some(StopReason::MaxTokens) {
            fail_truncated_tool_calls_with_batch(
                tool_calls,
                committed_batch.as_ref(),
                &ctx,
                &exec.tools,
                &cancel,
            )
            .await
        } else {
            execute_tool_calls_with_batch(
                tool_calls,
                committed_batch.as_ref(),
                &ctx,
                &cancel,
                &exec.tools,
            )
            .await
        };
        match batch {
            ToolBatch::Continue => {
                if let Some((prepared, received)) = output_barrier {
                    let send_failed = {
                        let mut failure = None;
                        prepared.send(&mut failure).is_err()
                    };
                    if send_failed {
                        return TurnOutcome::Error {
                            message: "output delivery was not confirmed".into(),
                        };
                    }
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return TurnOutcome::Cancelled,
                        result = received.wait() => if result.is_err() {
                            return TurnOutcome::Error { message: "output delivery was not confirmed".into() };
                        },
                    }
                }
                let next_turn = tool_turn_count + 1;
                if let Some(limit) = ctx.max_turns {
                    if next_turn > limit {
                        match inject_at_safe_point(
                            &ctx,
                            &target,
                            &cancel,
                            &mut identical_tool_calls,
                            true,
                        )
                        .await
                        {
                            Ok(true) => continue,
                            Ok(false) => return TurnOutcome::MaxTurnsReached { limit },
                            Err(outcome) => return outcome,
                        }
                    }
                }
                tool_turn_count = next_turn;
            }
            ToolBatch::Stop(outcome) => {
                if let Some(outcome) = budget_turn_outcome(&ctx.events) {
                    return outcome;
                }
                return outcome;
            }
        }
    }
}

struct HeldText {
    text: String,
    reservations: Vec<protocol::ContentReservation>,
}

pub(crate) fn fail_content_budget(ctx: &TurnCtx, cancel: &CancellationToken) {
    ctx.events.note_budget_failure();
    if let Ok(guard) = ctx.current_request_id.lock() {
        if let Some(request_id) = guard.as_ref() {
            ctx.sampler.cancel(request_id);
        }
    }
    cancel.cancel();
}

fn budget_turn_outcome(events: &SessionEventSender) -> Option<TurnOutcome> {
    if events.budget_failed() {
        Some(TurnOutcome::Error {
            message: "content budget exceeded".into(),
        })
    } else {
        None
    }
}

pub(crate) async fn drain_sample(
    sampler: SamplerHandle,
    sampler_events: SharedSamplerEvents,
    events: &SessionEventSender,
    cancel: &CancellationToken,
    request_id: &str,
) -> SampleOut {
    // Drain events for this request until it completes, fails, is cancelled, or
    // the shared sampler event channel becomes unusable.
    let mut rx = sampler_events.lock().await;
    let mut pending_text: Option<HeldText> = None;
    let mut opened_text = false;
    let mut opened_thought = false;
    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                // submit and this cancel are sent sequentially by the same worker;
                // even if the actor's best-effort cancel ran before registration,
                // this cancellation happens after submit.
                let _ = flush_text(
                    events,
                    &sampler,
                    cancel,
                    request_id,
                    &mut pending_text,
                    &mut opened_text,
                );
                if let Some(outcome) = budget_turn_outcome(events) {
                    return SampleOut::Outcome(outcome);
                }
                sampler.cancel(request_id);
                return SampleOut::Outcome(TurnOutcome::Cancelled);
            }
            event = rx.recv() => match event {
                Ok(event) => {
                    let reservation = sampler.take_delivered();
                    if sampling_request_id(&event) != request_id {
                        drop(reservation);
                        continue;
                    }
                    if events.is_reliable() {
                        if let SamplingEvent::TextDelta { text, .. } = &event {
                            if let Some(out) = append_pending_text(
                                events,
                                &sampler,
                                cancel,
                                request_id,
                                &mut pending_text,
                                text,
                                reservation,
                            ) {
                                return out;
                            }
                            continue;
                        }
                        let flushed = pending_text.is_some();
                        if let Some(out) = flush_text(
                            events,
                            &sampler,
                            cancel,
                            request_id,
                            &mut pending_text,
                            &mut opened_text,
                        ) {
                            return out;
                        }
                        if flushed {
                            opened_thought = false;
                        }
                    }
                    if matches!(event, SamplingEvent::ReasoningDelta { .. }) && !opened_thought {
                        if let Ok(super::events::DisplayAllocation { id, source, reservation, sender }) = events.display_id(protocol::DisplayKind::Thought)
                        {
                            if let Some(out) = deliver_session(
                                &sender,
                                &sampler,
                                cancel,
                                request_id,
                                SessionEvent::DisplayStarted {
                                    id,
                                    kind: protocol::DisplayKind::Thought,
                                    source,
                                },
                                reservation.into_iter().collect(),
                            ) {
                                return out;
                            }
                        }
                        if events.budget_failed() {
                            sampler.cancel(request_id);
                            cancel.cancel();
                            return SampleOut::Outcome(TurnOutcome::Error { message: "content budget exceeded".into() });
                        }
                        opened_thought = true;
                    } else if !matches!(
                        event,
                        SamplingEvent::ReasoningDelta { .. } | SamplingEvent::TextDelta { .. }
                    ) {
                        opened_thought = false;
                    }
                    if let Some(out) =
                        handle_sample_event(event, request_id, events, &sampler, cancel)
                    {
                        drop(reservation);
                        return out;
                    }
                    drop(reservation);
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    sampler.release_lagged(skipped);
                    return sample_error(events, SamplingError::Lagged);
                }
                Err(broadcast::error::RecvError::Closed) => {
                    let message = String::from("sampler event channel closed");
                    let _ = events.send(SessionEvent::Error {
                        message: message.clone(),
                    });
                    return SampleOut::Outcome(TurnOutcome::Error { message });
                }
            }
        }
    }
}

fn append_pending_text(
    events: &SessionEventSender,
    sampler: &SamplerHandle,
    cancel: &CancellationToken,
    request_id: &str,
    pending_text: &mut Option<HeldText>,
    text: &str,
    reservation: Option<protocol::ContentReservation>,
) -> Option<SampleOut> {
    let held = pending_text.get_or_insert_with(|| HeldText {
        text: String::new(),
        reservations: Vec::new(),
    });
    if let Some(reservation) = reservation {
        held.reservations.push(reservation);
    } else if let Err(()) = events.reserve_content(1, text.len()).map(|reservation| {
        if let Some(reservation) = reservation {
            held.reservations.push(reservation);
        }
    }) {
        events.note_budget_failure();
        sampler.cancel(request_id);
        cancel.cancel();
        return Some(SampleOut::Outcome(TurnOutcome::Error {
            message: "content budget exceeded".into(),
        }));
    }
    held.text.push_str(text);
    None
}

fn flush_text(
    events: &SessionEventSender,
    sampler: &SamplerHandle,
    cancel: &CancellationToken,
    request_id: &str,
    pending_text: &mut Option<HeldText>,
    opened_text: &mut bool,
) -> Option<SampleOut> {
    let held = pending_text.take()?;
    if !*opened_text && events.is_reliable() {
        if let Ok(super::events::DisplayAllocation {
            id,
            source,
            reservation,
            sender,
        }) = events.display_id(protocol::DisplayKind::Assistant)
        {
            if let Some(out) = deliver_session(
                &sender,
                sampler,
                cancel,
                request_id,
                SessionEvent::DisplayStarted {
                    id,
                    kind: protocol::DisplayKind::Assistant,
                    source,
                },
                reservation.into_iter().collect(),
            ) {
                return Some(out);
            }
        }
        if events.budget_failed() {
            sampler.cancel(request_id);
            cancel.cancel();
            return Some(SampleOut::Outcome(TurnOutcome::Error {
                message: "content budget exceeded".into(),
            }));
        }
        *opened_text = true;
    }
    deliver_session(
        events,
        sampler,
        cancel,
        request_id,
        SessionEvent::TextDelta { text: held.text },
        held.reservations,
    )
}

fn deliver_session(
    events: &SessionEventSender,
    sampler: &SamplerHandle,
    cancel: &CancellationToken,
    request_id: &str,
    event: SessionEvent,
    reservations: Vec<protocol::ContentReservation>,
) -> Option<SampleOut> {
    let mut failure = None;
    let sent = if reservations.is_empty() {
        events
            .send(event)
            .map_err(|error| error.store(&mut failure))
    } else {
        events.send_with_reservations(event, reservations, &mut failure)
    };
    match sent {
        Ok(()) => None,
        Err(error) if error.is_budget() => {
            events.note_budget_failure();
            sampler.cancel(request_id);
            cancel.cancel();
            Some(SampleOut::Outcome(TurnOutcome::Error {
                message: "content budget exceeded".into(),
            }))
        }
        Err(_) => Some(SampleOut::Outcome(TurnOutcome::Error {
            message: "session event channel closed".into(),
        })),
    }
}

fn handle_sample_event(
    event: SamplingEvent,
    request_id: &str,
    events: &SessionEventSender,
    sampler: &SamplerHandle,
    cancel: &CancellationToken,
) -> Option<SampleOut> {
    if sampling_request_id(&event) != request_id {
        return None;
    }
    match event {
        SamplingEvent::TextDelta { text, .. } => deliver_session(
            events,
            sampler,
            cancel,
            request_id,
            SessionEvent::TextDelta { text },
            Vec::new(),
        ),
        SamplingEvent::ReasoningDelta { text, .. } => deliver_session(
            events,
            sampler,
            cancel,
            request_id,
            SessionEvent::ReasoningDelta { text },
            Vec::new(),
        ),
        SamplingEvent::Completed { response, .. } => Some(SampleOut::Response(response)),
        SamplingEvent::Error { error, .. } => Some(SampleOut::Error(error)),
        SamplingEvent::StreamStarted { .. } => deliver_session(
            events,
            sampler,
            cancel,
            request_id,
            SessionEvent::StreamStarted,
            Vec::new(),
        ),
        SamplingEvent::ToolCallDelta {
            tool_index, name, ..
        } => deliver_session(
            events,
            sampler,
            cancel,
            request_id,
            SessionEvent::ToolCallWriting { tool_index, name },
            Vec::new(),
        ),
        SamplingEvent::Retrying { attempt, .. } => deliver_session(
            events,
            sampler,
            cancel,
            request_id,
            SessionEvent::Retrying { attempt },
            Vec::new(),
        ),
    }
}

/// `input_tokens` already includes cache reads. Adding `cached_input_tokens`
/// would count those tokens twice.
fn reported_overflow_input(response: &ConversationResponse, window: u64) -> Option<u64> {
    if window == 0 {
        return None;
    }
    let usage = response.usage.as_ref()?;
    if usage.completeness != UsageCompleteness::Complete {
        return None;
    }
    let input = usage.input_tokens?;
    let length_filled = response.stop_reason == Some(StopReason::MaxTokens)
        && usage.output_tokens == Some(0)
        && input.saturating_mul(100) >= window.saturating_mul(99);
    let empty_over = response.items.is_empty()
        && !matches!(
            response.stop_reason,
            Some(
                StopReason::MaxTokens
                    | StopReason::ModelContextWindowExceeded
                    | StopReason::ToolCalls
            )
        )
        && input > window;
    if length_filled || empty_over {
        Some(input)
    } else {
        None
    }
}

fn sample_error(events: &SessionEventSender, error: SamplingError) -> SampleOut {
    if matches!(error, SamplingError::Cancelled) {
        if let Some(outcome) = budget_turn_outcome(events) {
            return SampleOut::Outcome(outcome);
        }
        return SampleOut::Outcome(TurnOutcome::Cancelled);
    }
    let message = error.to_string();
    let _ = events.send(SessionEvent::Error {
        message: message.clone(),
    });
    SampleOut::Outcome(TurnOutcome::Error { message })
}

impl SampleOut {
    fn into_outcome(self) -> TurnOutcome {
        match self {
            Self::Outcome(outcome) => outcome,
            Self::Error(error) => TurnOutcome::Error {
                message: error.to_string(),
            },
            Self::Response(_) => TurnOutcome::Error {
                message: "unexpected sample response".to_string(),
            },
        }
    }
}

fn sampling_request_id(event: &SamplingEvent) -> &str {
    match event {
        SamplingEvent::StreamStarted { request_id }
        | SamplingEvent::TextDelta { request_id, .. }
        | SamplingEvent::ReasoningDelta { request_id, .. }
        | SamplingEvent::ToolCallDelta { request_id, .. }
        | SamplingEvent::Retrying { request_id, .. }
        | SamplingEvent::Completed { request_id, .. }
        | SamplingEvent::Error { request_id, .. } => request_id,
    }
}

struct FinishGuard {
    prompt_id: String,
    tx: mpsc::UnboundedSender<TurnFinished>,
    finished: bool,
}

impl FinishGuard {
    fn finish(mut self, outcome: TurnOutcome) {
        let _ = self.tx.send(TurnFinished {
            prompt_id: self.prompt_id.clone(),
            outcome,
        });
        self.finished = true;
    }
}

impl Drop for FinishGuard {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.tx.send(TurnFinished {
                prompt_id: self.prompt_id.clone(),
                outcome: TurnOutcome::Error {
                    message: "turn completion supervisor exited".into(),
                },
            });
        }
    }
}

pub(crate) fn spawn_turn_supervisor(
    key: TurnKey,
    start_input: TurnStart,
    cancel: CancellationToken,
    finished_tx: mpsc::UnboundedSender<TurnFinished>,
    ctx: TurnCtx,
    start: oneshot::Receiver<()>,
    admitted_sampling: Option<TurnSampling>,
) -> (JoinHandle<()>, AbortHandle) {
    let prompt_id = key.prompt_id.clone();
    let mut ctx = ctx;
    if ctx.events.is_reliable() {
        ctx.events = ctx.events.scoped_turn(&prompt_id, key.generation);
    }
    let TurnStart {
        request,
        persisted_prompt_index,
    } = start_input;
    let rewind = ctx.rewind.clone();
    let worker_prompt_id = prompt_id.clone();
    let worker = tokio::spawn(async move {
        if start.await.is_err() || cancel.is_cancelled() {
            return TurnOutcome::Cancelled;
        }
        #[cfg(test)]
        if matches!(&request, TurnRequest::Prompt { text, .. } if text == "__panic__") {
            panic!("test panic");
        }
        if let TurnRequest::Prompt { text, .. } = &request {
            if text == "__task27_panic__" && NEXT_TURN_PANIC.swap(false, Ordering::SeqCst) {
                panic!("armed turn panic");
            }
        }
        match prepare_turn(&worker_prompt_id, &ctx, &cancel).await {
            PrepareOutcome::Ready => {}
            PrepareOutcome::Cancelled => return TurnOutcome::Cancelled,
            PrepareOutcome::Failed(message) => return TurnOutcome::Error { message },
        }
        let input = match request {
            TurnRequest::Prompt { text, image_spans } => PreparedTurnInput {
                persisted_prompt_index,
                content: text,
                images: super::commands::image_refs_in_span_order(&image_spans),
                skill_invocation: None,
            },
            TurnRequest::Skill {
                name,
                args,
                original_input,
                image_spans,
            } => {
                if persisted_prompt_index.is_some() {
                    PreparedTurnInput {
                        persisted_prompt_index,
                        content: String::new(),
                        images: super::commands::image_refs_in_span_order(&image_spans),
                        skill_invocation: None,
                    }
                } else {
                    match load_user_skill(
                        &worker_prompt_id,
                        &name,
                        &args,
                        &original_input,
                        &ctx,
                        &cancel,
                    )
                    .await
                    {
                        Ok(input) => PreparedTurnInput {
                            images: super::commands::image_refs_in_span_order(&image_spans),
                            ..input
                        },
                        Err(outcome) => return outcome,
                    }
                }
            }
        };
        if cancel.is_cancelled() {
            return TurnOutcome::Cancelled;
        }
        let snapshot = ctx.extensions.turn_snapshot(&ctx.bridge);
        let exec = TurnExecution {
            tools: snapshot.tools,
            extension_context: snapshot.extension_context,
        };
        let sampling = match admitted_sampling
            .map(Ok)
            .unwrap_or_else(|| ctx.sampler.begin_execution())
        {
            Ok(TurnSampling::Native) => None,
            Ok(TurnSampling::Guarded(permit)) => Some(permit),
            Err(_) => {
                return TurnOutcome::Error {
                    message: "authentication required".into(),
                };
            }
        };
        process_conversation_turn(input, cancel, ctx, exec, key, sampling).await
    });
    let worker_abort = worker.abort_handle();
    let supervisor = tokio::spawn(async move {
        let guard = FinishGuard {
            prompt_id: prompt_id.clone(),
            tx: finished_tx,
            finished: false,
        };
        let outcome = match worker.await {
            Ok(outcome) => outcome,
            Err(error) => TurnOutcome::Error {
                message: format!("turn task exited: {error}"),
            },
        };
        let outcome = match rewind.finalize().await {
            Ok(()) => outcome,
            Err(error) => TurnOutcome::Error {
                message: format!("failed to persist rewind checkpoint: {error}"),
            },
        };
        guard.finish(outcome);
    });
    (supervisor, worker_abort)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use agent::AgentDefinition;
    use chat::ChatStateHandle;
    use protocol::{
        ApiBackend, AssistantItem, BackendToolCallItem, ConversationItem, ConversationResponse,
        ProviderRawItem, ProviderScope, ReasoningItem, TokenUsage, UsageCompleteness,
        MAX_PROVIDER_ITEM_BYTES,
    };
    use sampler::{scripted_handle, scripted_handle_with_limits, SamplingEvent, ScriptedResponse};
    use tokio::sync::oneshot;
    use tokio::time::timeout;
    use tools::AtomicPermission;

    use crate::{
        AgentHost, FollowUpRoute, SessionCommand, SessionEvent, SessionWiring, TurnOutcome,
    };

    fn scope(backend: ApiBackend, provider_id: &str, model: &str) -> ProviderScope {
        ProviderScope::new(backend, provider_id, model)
    }

    fn test_wiring() -> SessionWiring {
        SessionWiring::new(scope(ApiBackend::ChatCompletions, "test", "grok-4"))
    }

    fn completed_text(text: &str) -> ScriptedResponse {
        ScriptedResponse::Events(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant(text, vec![]),
        }])
    }

    fn compacted_summary(marker: &str) -> String {
        format!("<summary>\n{marker}\n{}\n</summary>", "x".repeat(500))
    }

    fn completed_compact_summary(marker: &str) -> ScriptedResponse {
        completed_text(&compacted_summary(marker))
    }

    fn scripted_items(items: Vec<ConversationItem>) -> ScriptedResponse {
        ScriptedResponse::Events(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::with_items(items),
        }])
    }

    fn completed_with_usage(text: &str, usage: Option<TokenUsage>) -> ScriptedResponse {
        ScriptedResponse::Events(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse {
                items: vec![ConversationItem::assistant(text, vec![])],
                usage,
                stop_reason: None,
            },
        }])
    }

    async fn seed_user_turns(chat: &ChatStateHandle, n: usize, assistant_content: &str) {
        for i in 1..=n {
            chat.push_user_message(format!("u{i}")).await.unwrap();
            chat.push_assistant(AssistantItem {
                content: assistant_content.to_string(),
                tool_calls: vec![],
                created_at: None,
                display: None,
            })
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn native_identity_pending_sampler_accepts_actual_fallback_but_not_arbitrary_assistant() {
        for native in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let chat = ChatStateHandle::spawn(dir.path().join("session.jsonl"), "sys".into())
                .await
                .unwrap();
            let started = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());
            let (sampler, _) = scripted_handle(vec![ScriptedResponse::Gated {
                started: started.clone(),
                release: release.clone(),
                events: vec![SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::assistant("ordinary provider", vec![]),
                }],
            }]);
            let handle = AgentHost::new_session_with_handles(
                dir.path().to_path_buf(),
                AgentDefinition::builtin(),
                sampler,
                chat.clone(),
                Arc::new(AtomicPermission::deny_by_default()),
                test_wiring(),
            );
            let _events = handle.subscribe().unwrap();
            let (tx, rx) = oneshot::channel();
            handle.send(SessionCommand::Prompt {
                accepted_to: None,
                client_submission: None,
                prompt_id: "identity-interleaved".into(),
                text: "hi".into(),
                route: FollowUpRoute::Queue,
                respond_to: tx,
                image_spans: Vec::new(),
            });
            timeout(Duration::from_secs(3), started.notified())
                .await
                .unwrap();
            let budget = protocol::ContentBudget::new(256, 1024 * 1024);
            let mut request = if native {
                Some(
                    chat.prepare_native_assistant("actual fallback", &budget)
                        .unwrap(),
                )
            } else {
                None
            };
            if let Some(request) = &mut request {
                request.resume().await.unwrap();
            } else {
                let mut forged = ConversationItem::assistant("arbitrary assistant", vec![]);
                if let ConversationItem::Assistant(a) = &mut forged {
                    a.display = Some(protocol::NativeAssistantDisplay {
                        id: "forged-display".into(),
                        source: protocol::DisplaySource {
                            owner: protocol::ExecutionOwner {
                                session_id: "session".into(),
                                executor_id: Some("session".into()),
                                turn_id: Some("identity-interleaved".into()),
                            },
                            history_epoch: 0,
                        },
                    });
                }
                chat.push_item(forged).await.unwrap();
            }
            release.notify_one();
            let outcome = timeout(Duration::from_secs(3), rx).await.unwrap().unwrap();
            if native {
                assert_eq!(
                    outcome,
                    TurnOutcome::Completed {
                        final_text: "ordinary provider".into()
                    },
                    "an actual original native fallback must coexist with the pending sample"
                );
                let items = chat.items().await.unwrap();
                let bodies: Vec<_> = items
                    .iter()
                    .filter_map(|item| {
                        if let ConversationItem::Assistant(a) = item {
                            Some(a.content.as_str())
                        } else {
                            None
                        }
                    })
                    .collect();
                assert_eq!(bodies, ["actual fallback", "ordinary provider"]);
            } else {
                assert!(
                    matches!(outcome, TurnOutcome::Error { .. }),
                    "arbitrary Assistant must still invalidate the request anchor"
                );
            }
        }
    }

    #[tokio::test]
    async fn turn_panic_becomes_error_outcome() {
        let dir = tempfile::tempdir().unwrap();
        let chat = ChatStateHandle::spawn(dir.path().join("session.jsonl"), "sys".into())
            .await
            .unwrap();
        let (sampler, _) = scripted_handle(vec![completed_text("hi")]);
        let handle = AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            AgentDefinition::builtin(),
            sampler,
            chat,
            Arc::new(AtomicPermission::deny_by_default()),
            test_wiring(),
        );
        let mut events = handle.subscribe().unwrap();
        let (tx, rx) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            accepted_to: None,
            client_submission: None,
            prompt_id: "panic-1".into(),
            text: "__panic__".into(),
            route: FollowUpRoute::Queue,
            respond_to: tx,
            image_spans: Vec::new(),
        });
        match timeout(Duration::from_secs(2), rx).await.unwrap().unwrap() {
            TurnOutcome::Error { message } => assert!(!message.is_empty()),
            other => panic!("{other:?}"),
        }
        let mut ended = 0;
        while let Ok(Some(ev)) = timeout(Duration::from_secs(1), events.recv()).await {
            if matches!(ev, SessionEvent::TurnEnded { .. }) {
                ended += 1;
            }
        }
        assert_eq!(ended, 1);
        let (tx2, rx2) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            accepted_to: None,
            client_submission: None,
            prompt_id: "after-panic".into(),
            text: "hi".into(),
            route: FollowUpRoute::Queue,
            respond_to: tx2,
            image_spans: Vec::new(),
        });
        assert_eq!(
            timeout(Duration::from_secs(2), rx2).await.unwrap().unwrap(),
            TurnOutcome::Completed {
                final_text: "hi".into()
            }
        );
    }

    #[tokio::test]
    async fn reasoning_items_are_persisted_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let chat = ChatStateHandle::spawn(dir.path().join("s.jsonl"), "sys".into())
            .await
            .unwrap();
        let reasoning = ConversationItem::Reasoning(ReasoningItem {
            scope: scope(ApiBackend::Messages, "anthropic", "claude-test"),
            text: Some("t".into()),
            encrypted: Some("sig".into()),
            id: None,
            raw: None,
            duration_ms: Some(300),
        });
        let (sampler, _) = scripted_handle(vec![scripted_items(vec![
            reasoning.clone(),
            ConversationItem::assistant("done", vec![]),
        ])]);
        let handle = AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            AgentDefinition::builtin(),
            sampler,
            chat.clone(),
            Arc::new(AtomicPermission::deny_by_default()),
            SessionWiring::new(scope(ApiBackend::Messages, "anthropic", "claude-test")),
        );
        let (tx, rx) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            accepted_to: None,
            client_submission: None,
            prompt_id: "p1".into(),
            text: "hi".into(),
            route: FollowUpRoute::Queue,
            respond_to: tx,
            image_spans: Vec::new(),
        });
        assert_eq!(
            timeout(Duration::from_secs(2), rx).await.unwrap().unwrap(),
            TurnOutcome::Completed {
                final_text: "done".into()
            }
        );
        let items = chat.items().await.unwrap();
        let kinds: Vec<&str> = items
            .iter()
            .map(|i| match i {
                ConversationItem::System(_) => "system",
                ConversationItem::User(_) => "user",
                ConversationItem::Reasoning(_) => "reasoning",
                ConversationItem::Assistant(_) => "assistant",
                _ => "other",
            })
            .collect();
        assert_eq!(kinds, vec!["system", "user", "reasoning", "assistant"]);
        // Close the actor and join its actual history writer before reloading.
        handle.shutdown().await.unwrap();
        handle.shutdown_history().await.unwrap();
        // Reloading JSONL preserves the scope and opaque bytes.
        let reloaded = ChatStateHandle::load(dir.path().join("s.jsonl"), "sys".into())
            .await
            .unwrap();
        assert_eq!(reloaded.items().await.unwrap(), items);
    }

    #[tokio::test]
    async fn reasoning_only_response_is_completed_not_empty() {
        let dir = tempfile::tempdir().unwrap();
        let chat = ChatStateHandle::spawn(dir.path().join("s.jsonl"), "sys".into())
            .await
            .unwrap();
        let reasoning = ConversationItem::Reasoning(ReasoningItem {
            scope: scope(ApiBackend::Messages, "anthropic", "claude-test"),
            text: Some("t".into()),
            encrypted: Some("sig".into()),
            id: None,
            raw: None,
            duration_ms: None,
        });
        let (sampler, _) = scripted_handle(vec![scripted_items(vec![reasoning.clone()])]);
        let handle = AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            AgentDefinition::builtin(),
            sampler,
            chat.clone(),
            Arc::new(AtomicPermission::deny_by_default()),
            SessionWiring::new(scope(ApiBackend::Messages, "anthropic", "claude-test")),
        );
        let (tx, rx) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            accepted_to: None,
            client_submission: None,
            prompt_id: "p1".into(),
            text: "hi".into(),
            route: FollowUpRoute::Queue,
            respond_to: tx,
            image_spans: Vec::new(),
        });
        assert_eq!(
            timeout(Duration::from_secs(2), rx).await.unwrap().unwrap(),
            TurnOutcome::Completed {
                final_text: String::new()
            }
        );
        let items = chat.items().await.unwrap();
        assert!(items
            .iter()
            .any(|item| matches!(item, ConversationItem::Reasoning(_))));
        assert!(!items
            .iter()
            .any(|item| matches!(item, ConversationItem::Assistant(_))));
    }

    #[tokio::test]
    async fn backend_tool_only_response_is_persisted() {
        let dir = tempfile::tempdir().unwrap();
        let chat = ChatStateHandle::spawn(dir.path().join("s.jsonl"), "sys".into())
            .await
            .unwrap();
        let backend = ConversationItem::BackendToolCall(BackendToolCallItem {
            scope: scope(ApiBackend::Responses, "openai", "gpt-test"),
            id: "ws_1".into(),
            name: "web_search_call".into(),
            raw: ProviderRawItem::new(r#"{"type":"web_search_call","id":"ws_1"}"#.to_string())
                .unwrap(),
            summary: Some("searched".into()),
        });
        let (sampler, _) = scripted_handle(vec![scripted_items(vec![backend.clone()])]);
        let handle = AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            AgentDefinition::builtin(),
            sampler,
            chat.clone(),
            Arc::new(AtomicPermission::deny_by_default()),
            SessionWiring::new(scope(ApiBackend::Responses, "openai", "gpt-test")),
        );
        let (tx, rx) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            accepted_to: None,
            client_submission: None,
            prompt_id: "p1".into(),
            text: "hi".into(),
            route: FollowUpRoute::Queue,
            respond_to: tx,
            image_spans: Vec::new(),
        });
        assert_eq!(
            timeout(Duration::from_secs(2), rx).await.unwrap().unwrap(),
            TurnOutcome::Completed {
                final_text: String::new()
            }
        );
        let items = chat.items().await.unwrap();
        assert!(items
            .iter()
            .any(|item| matches!(item, ConversationItem::BackendToolCall(_))));
        handle.shutdown().await.unwrap();
        handle.shutdown_history().await.unwrap();
        let reloaded = ChatStateHandle::load(dir.path().join("s.jsonl"), "sys".into())
            .await
            .unwrap();
        assert_eq!(reloaded.items().await.unwrap(), items);
    }

    #[tokio::test]
    async fn empty_items_response_is_turn_empty() {
        let dir = tempfile::tempdir().unwrap();
        let chat = ChatStateHandle::spawn(dir.path().join("s.jsonl"), "sys".into())
            .await
            .unwrap();
        let (sampler, _) = scripted_handle(vec![scripted_items(vec![])]);
        let handle = AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            AgentDefinition::builtin(),
            sampler,
            chat.clone(),
            Arc::new(AtomicPermission::deny_by_default()),
            test_wiring(),
        );
        let (tx, rx) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            accepted_to: None,
            client_submission: None,
            prompt_id: "p1".into(),
            text: "hi".into(),
            route: FollowUpRoute::Queue,
            respond_to: tx,
            image_spans: Vec::new(),
        });
        assert_eq!(
            timeout(Duration::from_secs(2), rx).await.unwrap().unwrap(),
            TurnOutcome::Empty
        );
        let items = chat.items().await.unwrap();
        assert!(!items
            .iter()
            .any(|item| matches!(item, ConversationItem::Assistant(_))));
    }

    #[tokio::test]
    async fn oversized_provider_state_errors_before_any_push() {
        let dir = tempfile::tempdir().unwrap();
        let chat = ChatStateHandle::spawn(dir.path().join("s.jsonl"), "sys".into())
            .await
            .unwrap();
        let small = ConversationItem::Reasoning(ReasoningItem {
            scope: scope(ApiBackend::Messages, "anthropic", "claude-test"),
            text: Some("visible".into()),
            encrypted: Some("secret-encrypted-sentinel".into()),
            id: Some("r1".into()),
            raw: None,
            duration_ms: None,
        });
        let oversized = ConversationItem::Reasoning(ReasoningItem {
            scope: scope(ApiBackend::Messages, "anthropic", "claude-test"),
            text: Some("raw-sentinel-should-not-appear".into()),
            encrypted: Some("x".repeat(MAX_PROVIDER_ITEM_BYTES + 1)),
            id: Some("r2".into()),
            raw: None,
            duration_ms: None,
        });
        let (sampler, _) = scripted_handle(vec![scripted_items(vec![small, oversized])]);
        let handle = AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            AgentDefinition::builtin(),
            sampler,
            chat.clone(),
            Arc::new(AtomicPermission::deny_by_default()),
            SessionWiring::new(scope(ApiBackend::Messages, "anthropic", "claude-test")),
        );
        let mut events = handle.subscribe().unwrap();
        let (tx, rx) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            accepted_to: None,
            client_submission: None,
            prompt_id: "p1".into(),
            text: "hi".into(),
            route: FollowUpRoute::Queue,
            respond_to: tx,
            image_spans: Vec::new(),
        });
        match timeout(Duration::from_secs(2), rx).await.unwrap().unwrap() {
            TurnOutcome::Error { message } => {
                assert!(!message.contains("secret-encrypted-sentinel"), "{message}");
                assert!(
                    !message.contains("raw-sentinel-should-not-appear"),
                    "{message}"
                );
                assert!(!message.contains(&"x".repeat(32)), "{message}");
                assert!(message.contains("reasoning"), "{message}");
            }
            other => panic!("{other:?}"),
        }
        let mut session_error = None;
        while let Ok(event) = events.try_recv() {
            if let SessionEvent::Error { message } = event {
                assert!(!message.contains("secret-encrypted-sentinel"), "{message}");
                assert!(
                    !message.contains("raw-sentinel-should-not-appear"),
                    "{message}"
                );
                assert!(!message.contains(&"x".repeat(32)), "{message}");
                session_error = Some(message);
            }
        }
        let session_error =
            session_error.expect("SessionEvent::Error required on size-limit failure");
        assert!(session_error.contains("reasoning"), "{session_error}");
        let items = chat.items().await.unwrap();
        assert!(!items
            .iter()
            .any(|item| matches!(item, ConversationItem::Reasoning(_))));
    }

    #[tokio::test]
    async fn oversized_later_jsonl_item_errors_before_any_response_item_is_pushed() {
        let dir = tempfile::tempdir().unwrap();
        let chat = ChatStateHandle::spawn(dir.path().join("s.jsonl"), "sys".into())
            .await
            .unwrap();
        let reasoning = ConversationItem::Reasoning(ReasoningItem {
            scope: scope(ApiBackend::Messages, "anthropic", "claude-test"),
            text: Some("must-not-be-orphaned".into()),
            encrypted: None,
            id: Some("r1".into()),
            raw: None,
            duration_ms: None,
        });
        let oversized = ConversationItem::assistant("x".repeat(17 * 1024 * 1024), vec![]);
        let (sampler, _) = scripted_handle(vec![
            scripted_items(vec![reasoning, oversized]),
            completed_text("recovered"),
        ]);
        let handle = AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            AgentDefinition::builtin(),
            sampler,
            chat.clone(),
            Arc::new(AtomicPermission::deny_by_default()),
            SessionWiring::new(scope(ApiBackend::Messages, "anthropic", "claude-test")),
        );

        let (tx, rx) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            accepted_to: None,
            client_submission: None,
            prompt_id: "p1".into(),
            text: "hi".into(),
            route: FollowUpRoute::Queue,
            respond_to: tx,
            image_spans: Vec::new(),
        });
        match timeout(Duration::from_secs(5), rx).await.unwrap().unwrap() {
            TurnOutcome::Error { message } => {
                assert!(message.contains("jsonl item exceeds max"), "{message}")
            }
            other => panic!("{other:?}"),
        }
        let items = chat.items().await.unwrap();
        assert!(!items.iter().any(|item| matches!(
            item,
            ConversationItem::Reasoning(reasoning)
                if reasoning.text.as_deref() == Some("must-not-be-orphaned")
        )));
        assert!(!items
            .iter()
            .any(|item| matches!(item, ConversationItem::Assistant(_))));

        let (tx, rx) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            accepted_to: None,
            client_submission: None,
            prompt_id: "p2".into(),
            text: "again".into(),
            route: FollowUpRoute::Queue,
            respond_to: tx,
            image_spans: Vec::new(),
        });
        assert_eq!(
            timeout(Duration::from_secs(2), rx).await.unwrap().unwrap(),
            TurnOutcome::Completed {
                final_text: "recovered".into()
            }
        );
    }

    #[tokio::test]
    async fn complete_usage_is_recorded_after_turn() {
        let dir = tempfile::tempdir().unwrap();
        let chat = ChatStateHandle::spawn(dir.path().join("s.jsonl"), "sys".into())
            .await
            .unwrap();
        let usage = TokenUsage {
            total_tokens: Some(5_000),
            completeness: UsageCompleteness::Complete,
            ..Default::default()
        };
        let (sampler, _) = scripted_handle(vec![
            completed_with_usage("ok", Some(usage.clone())),
            completed_with_usage("again", Some(usage)),
        ]);
        let handle = AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            AgentDefinition::builtin(),
            sampler,
            chat.clone(),
            Arc::new(AtomicPermission::deny_by_default()),
            test_wiring(),
        );
        let (tx, rx) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            accepted_to: None,
            client_submission: None,
            prompt_id: "p1".into(),
            text: "hi".into(),
            route: FollowUpRoute::Queue,
            respond_to: tx,
            image_spans: Vec::new(),
        });
        assert_eq!(
            timeout(Duration::from_secs(2), rx).await.unwrap().unwrap(),
            TurnOutcome::Completed {
                final_text: "ok".into()
            }
        );
        assert_eq!(
            chat.usage_snapshot().await.unwrap().authoritative_total,
            Some(5_000)
        );

        let (tx, rx) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            accepted_to: None,
            client_submission: None,
            prompt_id: "p2".into(),
            text: "more".into(),
            route: FollowUpRoute::Queue,
            respond_to: tx,
            image_spans: Vec::new(),
        });
        assert_eq!(
            timeout(Duration::from_secs(2), rx).await.unwrap().unwrap(),
            TurnOutcome::Completed {
                final_text: "again".into()
            }
        );
        assert_eq!(
            chat.usage_snapshot().await.unwrap().authoritative_total,
            Some(5_000)
        );
    }

    #[tokio::test]
    async fn partial_missing_and_zero_usage_clear_authoritative_and_auto_compact_uses_full_estimate(
    ) {
        let fixtures = [
            Some(TokenUsage {
                input_tokens: Some(10),
                completeness: UsageCompleteness::Partial,
                ..Default::default()
            }),
            None,
            Some(TokenUsage {
                input_tokens: Some(0),
                output_tokens: Some(0),
                total_tokens: Some(0),
                completeness: UsageCompleteness::Missing,
                ..Default::default()
            }),
        ];
        for usage in fixtures {
            let dir = tempfile::tempdir().unwrap();
            let chat = ChatStateHandle::spawn(dir.path().join("s.jsonl"), "sys".into())
                .await
                .unwrap();
            let (sampler, _) = scripted_handle_with_limits(
                vec![
                    completed_with_usage("ok", usage.clone()),
                    completed_compact_summary("summary"),
                    completed_text("after compact"),
                ],
                3000,
                8,
            );
            let handle = AgentHost::new_session_with_handles(
                dir.path().to_path_buf(),
                AgentDefinition::builtin(),
                sampler,
                chat.clone(),
                Arc::new(AtomicPermission::deny_by_default()),
                test_wiring(),
            );
            let (tx, rx) = oneshot::channel();
            handle.send(SessionCommand::Prompt {
                accepted_to: None,
                client_submission: None,
                prompt_id: "p1".into(),
                text: "hi".into(),
                route: FollowUpRoute::Queue,
                respond_to: tx,
                image_spans: Vec::new(),
            });
            assert_eq!(
                timeout(Duration::from_secs(2), rx).await.unwrap().unwrap(),
                TurnOutcome::Completed {
                    final_text: "ok".into()
                }
            );
            assert_eq!(
                chat.usage_snapshot().await.unwrap().authoritative_total,
                None
            );

            seed_user_turns(&chat, 5, &"x".repeat(800)).await;

            let (tx, rx) = oneshot::channel();
            handle.send(SessionCommand::Prompt {
                accepted_to: None,
                client_submission: None,
                prompt_id: "p2".into(),
                text: "go".into(),
                route: FollowUpRoute::Queue,
                respond_to: tx,
                image_spans: Vec::new(),
            });
            assert_eq!(
                timeout(Duration::from_secs(2), rx).await.unwrap().unwrap(),
                TurnOutcome::Completed {
                    final_text: "after compact".into()
                }
            );
            let items = chat.items().await.unwrap();
            assert!(
                items.iter().any(|item| matches!(
                    item,
                    ConversationItem::SystemReminder(reminder)
                        if reminder.content.contains(
                            "This session is being continued from a previous conversation"
                        ) && reminder.content.contains("summary")
                )),
                "next round must auto-compact using the full local estimate: {items:?}"
            );
        }
    }

    #[tokio::test]
    async fn compact_after_complete_usage_keeps_scaled_authoritative_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let chat = ChatStateHandle::spawn(dir.path().join("s.jsonl"), "sys".into())
            .await
            .unwrap();
        let (sampler, _) = scripted_handle(vec![
            completed_with_usage(
                "ok",
                Some(TokenUsage {
                    total_tokens: Some(10_000),
                    completeness: UsageCompleteness::Complete,
                    ..Default::default()
                }),
            ),
            completed_compact_summary("sum"),
        ]);
        let handle = AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            AgentDefinition::builtin(),
            sampler,
            chat.clone(),
            Arc::new(AtomicPermission::deny_by_default()),
            test_wiring(),
        );
        let (tx, rx) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            accepted_to: None,
            client_submission: None,
            prompt_id: "p1".into(),
            text: "hi".into(),
            route: FollowUpRoute::Queue,
            respond_to: tx,
            image_spans: Vec::new(),
        });
        assert_eq!(
            timeout(Duration::from_secs(2), rx).await.unwrap().unwrap(),
            TurnOutcome::Completed {
                final_text: "ok".into()
            }
        );
        assert_eq!(
            chat.usage_snapshot().await.unwrap().authoritative_total,
            Some(10_000)
        );

        seed_user_turns(&chat, 5, "a").await;
        let (tx, rx) = oneshot::channel();
        handle.send(SessionCommand::Compact {
            focus: None,
            respond_to: tx,
        });
        assert_eq!(
            timeout(Duration::from_secs(2), rx).await.unwrap().unwrap(),
            Ok(true)
        );
        let ledger = chat.usage_snapshot().await.unwrap();
        assert!(
            ledger.authoritative_total.is_some(),
            "compact must keep a scaled Complete baseline, got {ledger:?}"
        );
    }

    fn user_contents(items: &[ConversationItem]) -> Vec<&str> {
        items
            .iter()
            .filter_map(|item| match item {
                ConversationItem::User(user) => Some(user.content.as_str()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn mention_attach_stays_on_current_user_encode() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "fn a() {}\n").unwrap();
        let jsonl_path = dir.path().join("s.jsonl");
        let chat = ChatStateHandle::spawn(jsonl_path.clone(), "sys".into())
            .await
            .unwrap();
        let (sampler, probe) = scripted_handle(vec![completed_text("ok"), completed_text("next")]);
        let handle = AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            AgentDefinition::builtin(),
            sampler,
            chat.clone(),
            Arc::new(AtomicPermission::deny_by_default()),
            test_wiring(),
        );
        let (tx, rx) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            accepted_to: None,
            client_submission: None,
            prompt_id: "p1".into(),
            text: "@src/a.rs".into(),
            route: FollowUpRoute::Queue,
            respond_to: tx,
            image_spans: Vec::new(),
        });
        assert_eq!(
            timeout(Duration::from_secs(2), rx).await.unwrap().unwrap(),
            TurnOutcome::Completed {
                final_text: "ok".into()
            }
        );

        let persisted_items = chat.items().await.unwrap();
        assert_eq!(user_contents(&persisted_items), vec!["@src/a.rs"]);
        let jsonl = std::fs::read_to_string(&jsonl_path).unwrap();
        assert!(
            jsonl.lines().any(|line| {
                serde_json::from_str::<ConversationItem>(line)
                    .ok()
                    .is_some_and(|item| {
                        matches!(item, ConversationItem::User(user) if user.content == "@src/a.rs")
                    })
            }),
            "jsonl user must stay @src/a.rs: {jsonl}"
        );
        assert!(
            !jsonl.contains("<attached_file"),
            "jsonl must not persist attach blocks: {jsonl}"
        );

        let requests = probe.captured_requests();
        assert_eq!(requests.len(), 1);
        let first_users = user_contents(&requests[0].items);
        assert!(
            first_users.iter().any(
                |content| content.contains("<attached_file path=\"src/a.rs\">")
                    && content.contains("fn a() {}")
            ),
            "first request must attach current file: {first_users:?}"
        );
        let encoded = protocol::encode_chat_completions(&requests[0]).unwrap();
        assert!(
            encoded["messages"].as_array().is_some_and(|messages| {
                messages.iter().any(|message| {
                    message["content"].as_str().is_some_and(|content| {
                        content.contains("<attached_file path=\"src/a.rs\">")
                    })
                })
            }),
            "encoded request must contain attach block: {encoded}"
        );

        let (tx, rx) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            accepted_to: None,
            client_submission: None,
            prompt_id: "p2".into(),
            text: "next".into(),
            route: FollowUpRoute::Queue,
            respond_to: tx,
            image_spans: Vec::new(),
        });
        assert_eq!(
            timeout(Duration::from_secs(2), rx).await.unwrap().unwrap(),
            TurnOutcome::Completed {
                final_text: "next".into()
            }
        );
        let requests = probe.captured_requests();
        assert_eq!(requests.len(), 2);
        let second_users = user_contents(&requests[1].items);
        assert!(
            second_users.contains(&"@src/a.rs"),
            "history user must keep original @path: {second_users:?}"
        );
        assert!(
            second_users
                .iter()
                .all(|content| !content.contains("<attached_file")),
            "second turn must not re-attach history files: {second_users:?}"
        );
        let persisted_items = chat.items().await.unwrap();
        assert_eq!(user_contents(&persisted_items), vec!["@src/a.rs", "next"]);
    }

    #[tokio::test]
    async fn mention_skip_emits_notice_not_error() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("bin.dat"), b"ok\0no").unwrap();
        let chat = ChatStateHandle::spawn(dir.path().join("s.jsonl"), "sys".into())
            .await
            .unwrap();
        let (sampler, probe) = scripted_handle(vec![completed_text("ok")]);
        let handle = AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            AgentDefinition::builtin(),
            sampler,
            chat.clone(),
            Arc::new(AtomicPermission::deny_by_default()),
            test_wiring(),
        );
        let mut events = handle.subscribe().unwrap();
        let (tx, rx) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            accepted_to: None,
            client_submission: None,
            prompt_id: "p1".into(),
            text: "@bin.dat".into(),
            route: FollowUpRoute::Queue,
            respond_to: tx,
            image_spans: Vec::new(),
        });
        assert_eq!(
            timeout(Duration::from_secs(2), rx).await.unwrap().unwrap(),
            TurnOutcome::Completed {
                final_text: "ok".into()
            }
        );
        let persisted_items = chat.items().await.unwrap();
        assert_eq!(user_contents(&persisted_items), vec!["@bin.dat"]);
        let requests = probe.captured_requests();
        assert_eq!(requests.len(), 1);
        assert!(
            user_contents(&requests[0].items)
                .iter()
                .all(|content| !content.contains("<attached_file")),
            "skipped binary must not attach: {:?}",
            user_contents(&requests[0].items)
        );
        let mut notices = Vec::new();
        let mut errors = Vec::new();
        while let Ok(event) = events.try_recv() {
            match event {
                SessionEvent::Notice { text } => notices.push(text),
                SessionEvent::Error { message } => errors.push(message),
                _ => {}
            }
        }
        assert_eq!(notices, vec!["skipped binary: bin.dat".to_string()]);
        assert!(errors.is_empty(), "skips must not use Error: {errors:?}");
    }
}
