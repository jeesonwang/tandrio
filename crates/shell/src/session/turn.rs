use std::collections::VecDeque;
use std::path::Path;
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
use super::context::{ContextState, Projection};
use super::events::AssistantDelivery;
use super::mentions::{
    attach_for_turn, emit_attach_skip_notices, request_reads, AttachResult, MentionInput,
};
use super::stationarity::{
    effective_step_tool_name, is_true_noop_step, stationarity_nudge, step_signature,
    IdenticalToolCallRun,
};
use super::tool_calls::{
    execute_batch_with_reads, fail_truncated_tool_calls_with_batch,
    fail_truncated_tool_calls_with_prepared, BatchFileReads, StreamToolDispatcher, ToolBatch,
};
use super::turn_stop::Evidence;
use super::{
    SessionEvent, SessionEventSender, SharedSamplerEvents, TurnCtx, TurnKey, TurnOutcome,
    TurnPreparation, TurnRequest,
};
use crate::subagents::{model::SpawnModels, ModelDirectives};

#[cfg(any(test, feature = "test-support"))]
static NEXT_TURN_PANIC: AtomicBool = AtomicBool::new(false);

/// The next turn worker panics once. Integration tests use this; production never arms it.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn arm_next_turn_panic() {
    NEXT_TURN_PANIC.store(true, Ordering::SeqCst);
}

#[cfg(any(test, feature = "test-support"))]
fn take_armed_turn_panic(request: &TurnRequest) -> bool {
    matches!(request, TurnRequest::Prompt { text, .. } if text == "__task27_panic__")
        && NEXT_TURN_PANIC.swap(false, Ordering::SeqCst)
}

#[cfg(not(any(test, feature = "test-support")))]
#[inline(always)]
fn take_armed_turn_panic(_request: &TurnRequest) -> bool {
    false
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
    pub key: TurnKey,
    pub worker_error: Option<String>,
    pub checkpoint_error: Option<String>,
    pub outcome: TurnOutcome,
}

pub(crate) enum SampleOut {
    Response {
        response: ConversationResponse,
        delivery: AssistantDelivery,
        clean_stop: bool,
    },
    Cancelled {
        partial: PartialSample,
        opened_text: bool,
    },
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

#[allow(clippy::too_many_arguments)]
async fn persist_sample_response(
    ctx: &TurnCtx,
    anchor: chat::RequestAnchor,
    deferred_overflow: Option<chat::usage::DeferredOverflow>,
    mut response: ConversationResponse,
    cache_trace: &sampler::CacheTraceFields,
    request_id: &str,
    delivery: AssistantDelivery,
    report_turn: Option<&str>,
) -> Result<Option<chat::ToolBatchRecord>, ChatError> {
    chat::validate_jsonl_items(&response.items)?;
    let display_content = ctx
        .events
        .prepare_native_assistants(&mut response.items, delivery)
        .map_err(ChatError::PersistenceFailed)?;
    let batch_request = if response
        .items
        .iter()
        .any(|item| matches!(item, ConversationItem::Assistant(a) if !a.tool_calls.is_empty()))
    {
        let batch_mode = if response.stop_reason == Some(StopReason::MaxTokens) {
            chat::ToolBatchMode::Truncated
        } else {
            chat::ToolBatchMode::Normal
        };
        if ctx.events.is_reliable() {
            ctx.events
                .tool_batch_request(batch_mode)
                .map_err(ChatError::PersistenceFailed)?
                .map(chat::SampleToolBatch::Required)
        } else if batch_mode == chat::ToolBatchMode::Normal {
            Some(chat::SampleToolBatch::ExistingV4(
                ctx.events
                    .sample_batch_identity(batch_mode)
                    .map_err(ChatError::PersistenceFailed)?,
            ))
        } else {
            // Native length-stop results are failures and carry no file proof.
            None
        }
    } else {
        None
    };
    let extension = if ctx.inherited_fork_surface.is_some() {
        String::new()
    } else {
        ctx.extensions.extension_context(&ctx.bridge)
    };
    let last_assistant_message = ctx.inbox_drainer.as_ref().and(report_turn).and_then(|_| {
        response.items.iter().rev().find_map(|item| match item {
            ConversationItem::Assistant(assistant) if !assistant.content.is_empty() => {
                Some(tools::cap_list_agent_message_tail(&assistant.content))
            }
            _ => None,
        })
    });
    let committed = ctx
        .chat
        .commit_sample_with_overflow(
            anchor,
            response.items,
            response.usage.clone().unwrap_or_default(),
            &extension,
            display_content,
            batch_request,
            deferred_overflow,
        )
        .await?;
    if let (Some(turn_id), Some(drainer)) = (report_turn, &ctx.inbox_drainer) {
        drainer.on_assistant_sample_committed(turn_id, last_assistant_message);
    }
    super::prompt_cache::record_completion(
        cache_trace,
        request_id,
        super::prompt_cache::CacheRequestKind::Main,
        response.usage.as_ref(),
    );
    ctx.events
        .native_history_position(committed.next_assistant_ordinal)
        .map_err(ChatError::PersistenceFailed)?;
    Ok(committed.tool_batch)
}

fn cancelled_marker() -> ConversationItem {
    ConversationItem::TurnAborted(protocol::TurnAbortedItem {
        reason: "cancelled".into(),
    })
}

/// Finish an interruption without a partial sample, including accepted prompts
/// cancelled before the worker was created.
pub(super) async fn finish_cancelled_turn(
    ctx: &TurnCtx,
    policy: &super::CancelRecordPolicy,
    needs_marker: bool,
) -> TurnOutcome {
    if needs_marker && policy.should_record_aborted() && !ctx.events.budget_failed() {
        match ctx.chat.push_item(cancelled_marker()).await {
            // The terminal event is prepaid. A marker that cannot acquire
            // history capacity must not turn the accepted cancel into an error.
            Ok(()) | Err(ChatError::ContentBudgetExceeded) => {}
            Err(error) => return persistence_outcome(&ctx.events, error),
        }
    }
    TurnOutcome::Cancelled
}

async fn persist_cancelled_sample(
    ctx: &TurnCtx,
    anchor: chat::RequestAnchor,
    partial: PartialSample,
    opened_text: bool,
) -> Result<(), ChatError> {
    let PartialSample {
        text, reservation, ..
    } = partial;
    // A partial answer without its boundary would look complete on replay.
    let mut items = vec![
        ConversationItem::assistant_with_phase(
            text,
            vec![],
            Some(protocol::AssistantPhase::PartialAnswer),
        ),
        cancelled_marker(),
    ];
    chat::validate_jsonl_items(&items)?;
    let mut display_content = ctx
        .events
        .prepare_native_assistants(
            &mut items,
            if opened_text {
                AssistantDelivery::Stream { byte_offset: 0 }
            } else {
                AssistantDelivery::Unopened
            },
        )
        .map_err(ChatError::PersistenceFailed)?;
    // Transfer the stream copy's ownership through the actor mailbox.
    if let Some(mut hold) = reservation {
        if let Some(display) = display_content.as_mut() {
            display
                .merge_owned(&mut hold)
                .map_err(|_| ChatError::ContentBudgetExceeded)?;
        } else {
            display_content = Some(hold);
        }
    }
    let extension = if ctx.inherited_fork_surface.is_some() {
        String::new()
    } else {
        ctx.extensions.extension_context(&ctx.bridge)
    };
    let committed = ctx
        .chat
        .commit_sample_with_batch_policy(
            anchor,
            items,
            protocol::TokenUsage::default(),
            &extension,
            display_content,
            None,
        )
        .await?;
    // Leave the live capture intact. The agent tree needs the real stream
    // tail for interrupted turns, even when the history prefix was truncated.
    ctx.events
        .native_history_position(committed.next_assistant_ordinal)
        .map_err(ChatError::PersistenceFailed)?;
    Ok(())
}

enum HardCompactAction {
    Continue,
    Return(TurnOutcome),
    FallThrough,
}

struct HardCompactWindow {
    window: Option<u64>,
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
        super::compact::CompactReason::Hard,
    )
    .await
    {
        Ok(CompactOutcome::Compacted {
            before_tokens,
            after_tokens,
            request_tokens,
            bound_window,
            ..
        }) => {
            turn.record_success(before_tokens, after_tokens);
            if bound_window.is_some_and(|w| request_tokens > w) {
                ctx.compact.suppress_sticky_for(bound_window);
            }
            HardCompactAction::Continue
        }
        Ok(CompactOutcome::NothingToCompact) => {
            if has_compaction_continuation {
                ctx.compact.suppress_sticky_for(window);
            }
            HardCompactAction::FallThrough
        }
        Ok(CompactOutcome::Failed {
            kind, bound_window, ..
        }) => {
            if let Some(outcome) = budget_turn_outcome(&ctx.events) {
                return HardCompactAction::Return(outcome);
            }
            match kind {
                CompactFailKind::Size => ctx.compact.suppress_sticky_for(bound_window),
                CompactFailKind::Transient
                | CompactFailKind::Quality
                | CompactFailKind::Rejected => ctx.compact.suppress_turn(),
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
    if ctx.agents_md_enabled
        && ctx
            .agents_md_dirty
            .load(std::sync::atomic::Ordering::Acquire)
    {
        if let Ok(Some(candidate)) =
            super::reload::scan_agents_and_roles_candidate(ctx, false, cancel).await
        {
            if let Ok((system_changed, _, _, _)) =
                super::reload::commit_agents_and_roles(ctx, candidate).await
            {
                if system_changed {
                    ctx.emit_usage().await;
                }
            }
        }
        if cancel.is_cancelled() {
            return PrepareOutcome::Cancelled;
        }
    }
    if ctx.extensions.skills_dirty() {
        let started = std::time::Instant::now();
        let mut published = false;
        if let Ok((scanned_epoch, catalog)) = ctx.extensions.scan_skills_strict(cancel).await {
            if super::reload::publish_skills_catalog_and_commands(ctx, catalog, None).is_ok() {
                published = true;
                let _ = ctx.extensions.clear_skills_dirty_if_epoch(scanned_epoch);
            }
        }
        tracing::debug!(target: "tandrio::request", kind = "skills_refresh",
            session_id = ctx.executor_session_id.as_str(), turn_id = prompt_id,
            skills_refresh_ms = started.elapsed().as_millis() as u64, published);
        if cancel.is_cancelled() {
            return PrepareOutcome::Cancelled;
        }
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
            let before_mcp_generation = ctx.bridge.snapshot().generation;
            let refresh_res = ctx.extensions.run_refresh(cancel, &ctx.bridge).await;
            let after_mcp_generation = ctx.bridge.snapshot().generation;
            tracing::debug!(target: "tandrio::request", kind = "mcp_refresh",
                session_id = ctx.executor_session_id.as_str(), turn_id = prompt_id,
                before_mcp_generation, after_mcp_generation, success = refresh_res.is_ok());
            if after_mcp_generation != before_mcp_generation {
                ctx.context_state.invalidate();
            }
            if let Err(error) = refresh_res {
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

pub(crate) fn skill_invocation_display(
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

pub(crate) fn skill_user_content(loaded: &LoadedSkill, args: &str) -> String {
    let name_attr = protocol::escape_xml_attr(&loaded.name);
    let source_attr = protocol::escape_xml_attr(&loaded.model_source);
    let base_dir_attr = protocol::escape_xml_attr(&loaded.model_base_directory);
    let body = protocol::escape_closing_tag(&loaded.content, "loaded_skill");
    if args.is_empty() {
        format!(
            "<loaded_skill name=\"{name_attr}\" source=\"{source_attr}\" base_directory=\"{base_dir_attr}\">\n{body}\n</loaded_skill>"
        )
    } else {
        let escaped_args = protocol::escape_closing_tag(args, "loaded_skill");
        format!(
            "<loaded_skill name=\"{name_attr}\" source=\"{source_attr}\" base_directory=\"{base_dir_attr}\">\nArguments: {escaped_args}\n\n{body}\n</loaded_skill>"
        )
    }
}

fn skill_error_outcome_with_mode(
    err: SkillError,
    home_dir: Option<&Path>,
    allow_canonicalize: bool,
) -> (InvocationOutcome, String) {
    let message =
        tools::scrub_home_dir_text_with_mode(&err.to_string(), home_dir, allow_canonicalize);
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
    let effective_policy = ctx.effective_policy();
    let evaluated = effective_policy.policy.evaluate_all(&accesses, &ctx.cwd);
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
                PermissionDecision::Allow | PermissionDecision::AllowSession => Ok(()),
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
            let home_dir = ctx.extensions.discovery_roots().home;
            let allow_canonicalize = !super::compact::uses_remote_agents_paths(ctx);
            let (outcome, message) =
                skill_error_outcome_with_mode(err, home_dir.as_deref(), allow_canonicalize);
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
            let home_dir = ctx.extensions.discovery_roots().home;
            let allow_canonicalize = !super::compact::uses_remote_agents_paths(ctx);
            let (outcome, message) =
                skill_error_outcome_with_mode(err, home_dir.as_deref(), allow_canonicalize);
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
        mention_input: None,
        content: skill_user_content(&loaded, args),
        user_authored_text: None,
        images: Vec::new(),
        skill_invocation: Some(display),
        is_background_wake: false,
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
    thinking_override: Option<ThinkingLevel>,
) -> Result<(), protocol::BudgetExceeded> {
    if !ctx.reasoning {
        return request.set_reasoning(&ReasoningRequest::Omit);
    }
    let level =
        thinking_override.or_else(|| *ctx.thinking_level.lock().unwrap_or_else(|p| p.into_inner()));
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

async fn resolve_turn_thinking_override(
    ctx: &TurnCtx,
    prompt_index: Option<u64>,
    prompt_text_fallback: Option<String>,
    cancel: &CancellationToken,
) -> Result<Option<ThinkingLevel>, TurnOutcome> {
    if !ctx.reasoning || !ctx.effort_auto.load(Ordering::Acquire) {
        return Ok(None);
    }
    let supported: Vec<ThinkingLevel> = ctx.thinking_map.keys().copied().collect();
    let fallback = protocol::clamp_thinking_level(ctx.default_thinking_level, &supported);
    let difficulty_prompt = if let Some(text) = prompt_text_fallback {
        Some(text)
    } else if let Some(idx) = prompt_index {
        let items = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(TurnOutcome::Cancelled),
            res = ctx.chat.items() => res.ok(),
        };
        if cancel.is_cancelled() {
            return Err(TurnOutcome::Cancelled);
        }
        match items {
            Some(snap) => {
                let target_user = snap.iter().rev().find_map(|item| match item {
                    ConversationItem::User(u) if u.prompt_index == Some(idx) => Some(u.clone()),
                    _ => None,
                });
                match target_user {
                    Some(u) if u.user_authored_text.is_none() && u.client_message.is_some() => {
                        let chat_path = ctx.chat.path();
                        let handle = tokio::task::spawn_blocking(move || {
                            let client_store = chat::ClientContentStore::open(&chat_path).ok();
                            crate::aux_model::extract_user_text_source_with_store(
                                &u,
                                client_store.as_ref(),
                            )
                        });
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => return Err(TurnOutcome::Cancelled),
                            res = handle => res.ok().flatten(),
                        }
                    }
                    Some(u) => crate::aux_model::extract_user_text_source_with_store(&u, None),
                    None => None,
                }
            }
            None => None,
        }
    } else {
        None
    };
    let Some(prompt_text) = difficulty_prompt else {
        return Ok(fallback);
    };
    let aux = ctx.aux_model.for_turn(ctx, None);
    let classified = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(TurnOutcome::Cancelled),
        res = crate::aux_model::classify_difficulty(&aux, &prompt_text, cancel) => res,
    };
    if cancel.is_cancelled() {
        return Err(TurnOutcome::Cancelled);
    }
    Ok(match classified {
        Some(diff) => {
            protocol::clamp_thinking_level(diff.to_thinking_level(), &supported).or(fallback)
        }
        None => fallback,
    })
}

#[cfg(any(test, feature = "test-support"))]
static AUTO_TITLE_DONE_SIGNALS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, Arc<tokio::sync::Notify>>>,
> = std::sync::OnceLock::new();

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn register_auto_title_done_signal(
    session_path: std::path::PathBuf,
) -> Arc<tokio::sync::Notify> {
    let notify = Arc::new(tokio::sync::Notify::new());
    AUTO_TITLE_DONE_SIGNALS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(session_path, Arc::clone(&notify));
    notify
}

#[cfg(any(test, feature = "test-support"))]
fn notify_auto_title_done(session_path: &std::path::Path) {
    let notify = AUTO_TITLE_DONE_SIGNALS.get().and_then(|map| {
        map.lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(session_path)
    });
    if let Some(notify) = notify {
        notify.notify_one();
    }
}

#[cfg(not(any(test, feature = "test-support")))]
#[inline(always)]
fn notify_auto_title_done(_session_path: &std::path::Path) {}

async fn maybe_spawn_auto_title(ctx: &TurnCtx) {
    if !ctx.auto_title_enabled {
        return;
    }
    if !matches!(
        ctx.aux_model.small_model(),
        crate::aux_model::SmallModelRoute::Available(_)
    ) {
        return;
    }
    let Ok(Some(title_ctx)) = ctx.chat.auto_title_context(40).await else {
        return;
    };
    let meta_count = title_ctx.meta_count;
    let history_epoch = title_ctx.history_epoch;
    let needs_blocking_store = title_ctx.dialog_items.iter().any(|item| {
        matches!(
            item,
            ConversationItem::User(u) if u.user_authored_text.is_none() && u.client_message.is_some()
        )
    });
    let excerpt = if needs_blocking_store {
        let dialog_items = title_ctx.dialog_items;
        let chat_path = ctx.chat.path();
        tokio::task::spawn_blocking(move || {
            crate::aux_model::title::build_title_conversation_excerpt_for_session(
                &dialog_items,
                Some(&chat_path),
            )
        })
        .await
        .ok()
        .flatten()
    } else {
        let ex = crate::aux_model::title::build_title_conversation_excerpt_for_session(
            &title_ctx.dialog_items,
            None,
        );
        drop(title_ctx);
        ex
    };
    let Some(excerpt) = excerpt else {
        return;
    };
    let aux = ctx.aux_model.for_turn(ctx, None);
    let chat = ctx.chat.clone();
    let cancel = CancellationToken::new();
    tokio::spawn(async move {
        if let Some(title) = crate::aux_model::title::generate_session_title_from_excerpt(
            &aux,
            &excerpt,
            crate::aux_model::title::DEFAULT_TITLE_TIMEOUT,
            &cancel,
        )
        .await
        {
            let _ = chat
                .push_auto_title_if_unset(title, meta_count, history_epoch)
                .await;
        }
        notify_auto_title_done(&chat.path());
    });
}

pub(crate) fn stamp_parallel_tool_calls(request: &mut protocol::RequestBuilder, ctx: &TurnCtx) {
    request.set_parallel_tool_calls(ctx.sampler.parallel_tool_calls());
}

// The attachment blocks and target prompt are fixed for one turn. Only requests
// that actually reinsert them can reuse usage from an attached sample.
fn turn_usage_matches(
    state: &ContextState,
    projection: &Projection,
    attachment_anchor: Option<&Projection>,
    has_attachments: bool,
) -> bool {
    match attachment_anchor {
        Some(anchor) => {
            has_attachments && anchor == projection && state.revision() == projection.revision
        }
        None => state.matches(projection),
    }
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
    spawn_models: SpawnModels,
    tools: tools::ToolSnapshot,
    extension_context: String,
    extension_spans: Vec<agent::PromptSpan>,
}

impl TurnExecution {
    fn request_tools(&self, ctx: &TurnCtx) -> Vec<protocol::ToolSpec> {
        super::context::request_tools(
            ctx.inherited_fork_surface
                .as_ref()
                .map(|surface| surface.tool_specs.as_slice()),
            &self.tools,
            ctx.bridge.agent_control().is_some(),
            self.spawn_models.has_grades(),
        )
    }
}

fn is_root_primary_session(ctx: &TurnCtx) -> bool {
    ctx.caller_taint.as_ref().is_some_and(|t| t.is_root())
        && ctx
            .event_correlation
            .as_ref()
            .is_some_and(|c| c.parent_session_id.is_none())
}

pub(super) fn active_turn_id(ctx: &TurnCtx) -> Option<String> {
    let change_turn_id = ctx
        .change_turn
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    ctx.current_turn_id
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
        .or_else(|| (!change_turn_id.is_empty()).then_some(change_turn_id))
}

fn effective_thinking_level_for_request(
    ctx: &TurnCtx,
    thinking_override: Option<ThinkingLevel>,
) -> Option<ThinkingLevel> {
    if !ctx.reasoning {
        return None;
    }
    let level =
        thinking_override.or_else(|| *ctx.thinking_level.lock().unwrap_or_else(|p| p.into_inner()));
    level.filter(|lvl| ctx.thinking_map.contains_key(lvl))
}

fn capture_fork_request_surface(
    snapshot: &tools::ToolSnapshot,
    ctx: &TurnCtx,
    req: &protocol::RequestBuilder,
    binding: &super::prompt_cache::SampleBinding<'_>,
    effective_thinking_level: Option<ThinkingLevel>,
    extension_context: &str,
    extension_spans: &[agent::PromptSpan],
) -> Arc<crate::subagents::ForkRequestSurface> {
    let effective_system_prompt = req
        .items
        .first()
        .and_then(|item| match item {
            ConversationItem::System(s) => Some(s.content.clone()),
            _ => None,
        })
        .unwrap_or_default();
    let inherited_environment_context = req.items.iter().find_map(|item| match item {
        ConversationItem::User(u) if u.content.starts_with("<environment_context>") => {
            Some(u.content.clone())
        }
        _ => None,
    });
    let system_spans = req
        .items
        .first()
        .and_then(|item| match item {
            ConversationItem::System(system) => Some(ctx.context_state.request_system_spans(
                &system.content,
                extension_context,
                extension_spans,
            )),
            _ => None,
        })
        .unwrap_or_default();
    let base_route = ctx
        .live_route
        .as_ref()
        .map(|slot| slot.lock().unwrap_or_else(|p| p.into_inner()).clone())
        .or_else(|| {
            ctx.routes
                .iter()
                .find(|route| {
                    (ctx.route_name.is_empty() || route.route_name == ctx.route_name)
                        && route.model_id == ctx.provider_scope.model
                })
                .cloned()
        });
    let scope = req.provider_scope.clone();
    let mut effective_route = match base_route {
        Some(route) => {
            crate::subagents::PersistedRouteSettings::from_route(&route, effective_thinking_level)
        }
        None => crate::subagents::PersistedRouteSettings {
            provider_id: if ctx.route_name.is_empty() {
                scope.provider_id.clone()
            } else {
                ctx.route_name.clone()
            },
            model_id: scope.model.clone(),
            api_backend: scope.backend,
            auth_scheme: protocol::AuthScheme::Bearer,
            base_url: String::new(),
            context_window: ctx.sampler.context_window(),
            max_completion_tokens: ctx.sampler.max_completion_tokens(),
            context_window_overridden: false,
            max_completion_tokens_overridden: false,
            parallel_tool_calls: ctx.sampler.parallel_tool_calls(),
            accepts_images: ctx.accepts_images,
            reasoning: ctx.reasoning,
            thinking_level: effective_thinking_level,
            thinking_map: ctx.thinking_map.clone(),
            model_discovery: false,
            prompt_cache_overrides: None,
            include_stream_options: false,
        },
    };
    // A guarded permit can carry credentials rotated since this public route was projected.
    effective_route.prompt_cache_overrides = effective_route
        .prompt_cache_overrides
        .filter(|local| binding.can_persist_cache_overrides(local));
    effective_route.model_id = scope.model;
    effective_route.api_backend = scope.backend;
    effective_route.thinking_level = effective_thinking_level;
    let mut surface = crate::subagents::ForkRequestSurface {
        origins: None,
        effective_system_prompt,
        system_spans,
        tool_specs: req.tools.clone(),
        inherited_environment_context,
        effective_route,
        effective_thinking_level,
    };
    surface.capture_origins(snapshot, ctx.inherited_fork_surface.as_deref());
    Arc::new(surface)
}

pub(crate) struct TurnStart {
    pub request: TurnRequest,
    pub persisted_prompt_index: Option<u64>,
}

pub(crate) struct PreparedTurnInput {
    pub(crate) persisted_prompt_index: Option<u64>,
    pub(crate) mention_input: Option<MentionInput>,
    pub(crate) content: String,
    pub(crate) user_authored_text: Option<String>,
    pub(crate) images: Vec<ImageRef>,
    pub(crate) skill_invocation: Option<SkillInvocationDisplay>,
    pub(crate) is_background_wake: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct SafePointInjection {
    user_steer: bool,
    agent_message: bool,
}

impl SafePointInjection {
    fn any(self) -> bool {
        self.user_steer || self.agent_message
    }
}

/// Called only once continuation has been selected. None asks the worker to
/// recheck without charging a reminder or changing the repeated-call counter.
pub(super) async fn continue_background_input(
    ctx: &TurnCtx,
    input: super::background_finish::InputTicket,
    cancel: &CancellationToken,
    identical_tool_calls: &mut IdenticalToolCallRun,
    directives: &mut ModelDirectives,
) -> Result<Option<SafePointInjection>, TurnOutcome> {
    use super::background_finish::InputClaim;
    let agent_steer = input.inbox.steer;
    let target = input.key.clone();
    let user_steer = match ctx.claim_background_input(input, cancel).await {
        InputClaim::Retry => return Ok(None),
        InputClaim::Interrupted => return Err(TurnOutcome::Cancelled),
        InputClaim::BudgetDenied => {
            return Err(TurnOutcome::Error {
                message: "content budget exceeded".into(),
            })
        }
        InputClaim::Failed(message) => return Err(TurnOutcome::Error { message }),
        InputClaim::Granted(lease) => {
            super::steer::inject_steer_lease(ctx, lease, cancel, false, directives).await?
        }
        InputClaim::AgentOnly => false,
    };
    if cancel.is_cancelled() {
        return Err(TurnOutcome::Cancelled);
    }
    let agent_message = if let Some(d) = &ctx.inbox_drainer {
        d.drain_ready(true, false, &target.prompt_id)
            .await
            .map_err(|message| TurnOutcome::Error { message })?
            > 0
    } else {
        false
    };
    let injected = SafePointInjection {
        user_steer,
        agent_message,
    };
    if user_steer || (agent_steer && agent_message) {
        identical_tool_calls.reset();
    }
    Ok(Some(injected))
}

async fn inject_at_safe_point(
    ctx: &TurnCtx,
    target: &TurnKey,
    cancel: &CancellationToken,
    identical_tool_calls: &mut IdenticalToolCallRun,
    directives: &mut ModelDirectives,
    close_if_empty: bool,
) -> Result<SafePointInjection, TurnOutcome> {
    let injection = if let Some(drainer) = &ctx.inbox_drainer {
        let mut user_steer = super::steer::inject_pending_steers_with_empty_pause(
            ctx,
            target,
            cancel,
            false,
            !close_if_empty,
            directives,
        )
        .await?;
        if cancel.is_cancelled() {
            return Err(TurnOutcome::Cancelled);
        }
        let turn_id = ctx
            .current_turn_id
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
            .unwrap_or_else(|| target.prompt_id.clone());
        let mut agent_message = drainer
            .drain_ready(true, close_if_empty && !user_steer, &turn_id)
            .await
            .map_err(|message| TurnOutcome::Error { message })?
            > 0;
        if close_if_empty && !user_steer && !agent_message {
            let late_user = super::steer::inject_pending_steers_with_empty_pause(
                ctx, target, cancel, true, true, directives,
            )
            .await?;
            if late_user {
                user_steer = true;
                agent_message |= drainer
                    .drain_ready(true, false, &turn_id)
                    .await
                    .map_err(|message| TurnOutcome::Error { message })?
                    > 0;
            }
        }
        SafePointInjection {
            user_steer,
            agent_message,
        }
    } else {
        SafePointInjection {
            user_steer: super::steer::inject_pending_steers_with_empty_pause(
                ctx,
                target,
                cancel,
                close_if_empty,
                true,
                directives,
            )
            .await?,
            agent_message: false,
        }
    };
    if injection.any() {
        identical_tool_calls.reset();
    }
    Ok(injection)
}

pub(crate) const MAX_PAUSED_TURN_CONTINUATIONS: u32 = 8;
pub(crate) const MAX_TOTAL_PAUSED_TURN_CONTINUATIONS: u32 = 24;
pub(crate) const PAUSE_TURN_CAP_NOTICE: &str =
    "Model reached the paused-turn continuation limit and stopped.";

fn emit_pause_turn_cap_notice(ctx: &TurnCtx) {
    let _ = ctx.events.send(SessionEvent::Notice {
        text: PAUSE_TURN_CAP_NOTICE.to_string(),
    });
}

fn empty_or_last_paused(last_paused_text: &Option<String>) -> TurnOutcome {
    match last_paused_text {
        Some(text) => TurnOutcome::Completed {
            final_text: text.clone(),
        },
        None => TurnOutcome::Empty,
    }
}

#[derive(Clone)]
pub(crate) struct TurnCancel {
    pub(crate) turn: CancellationToken,
    pub(crate) compact: CancellationToken,
    pub(crate) record_policy: super::CancelRecordPolicy,
}

impl From<CancellationToken> for TurnCancel {
    fn from(cancel: CancellationToken) -> Self {
        let turn = cancel.child_token();
        Self {
            turn,
            compact: cancel,
            record_policy: super::CancelRecordPolicy::new(),
        }
    }
}

use super::background_finish::{
    effective_block_limit, BackgroundAnswer, BackgroundCheck, BackgroundTurnState, CommitAnswer,
    Reminder, ReportChannel, TaskAction, TaskCheckSnapshot,
};
use protocol::BackgroundReportReason as Stop;

/// Lives only for this invocation of the turn worker. A pending tool result
/// is not delivery. A delivered alert still needs a visible row on every sample.
#[derive(Default)]
struct TurnStalls {
    branch: u64,
    tools: Vec<super::tasks::StallCandidate>,
    // Request projections are rebuilt from immutable history. Keep the
    // original offsets for redaction while that history row is present.
    withdrawn: Vec<super::tasks::StallCandidate>,
    delivered: tools::StallView,
}

struct StallProjection {
    candidates: Vec<super::tasks::StallCandidate>,
    host_row: Option<String>,
    // Only alerts added to this projection, never earlier deliveries.
    alerts: std::collections::BTreeMap<String, (u64, u32)>,
}

impl TurnStalls {
    // A later quiet interval does not revoke an already delivered diagnosis
    // if progress has not changed. It must not advance the delivery cursor.
    fn valid(&self, registry: &tools::TaskRegistry, e: &tools::StallEvidence) -> bool {
        registry.stall(&e.task_id).is_some_and(|(current, _, _)| {
            current == *e
                || (self.delivered.get(&e.task_id) == Some(e)
                    && current.owner_session_id == e.owner_session_id
                    && current.progress_version == e.progress_version
                    && current.stall_count > e.stall_count)
        })
    }

    fn project(
        &mut self,
        registry: &tools::TaskRegistry,
        branch: u64,
        owner: &str,
        items: &[ConversationItem],
        reminder: Option<&Reminder>,
    ) -> StallProjection {
        use super::tasks::{visible_stalls, StallCandidate};
        if self.branch != branch {
            *self = Self {
                branch,
                ..Default::default()
            };
        }
        let live = |e: &tools::StallEvidence| {
            e.owner_session_id == owner
                && registry
                    .stall(&e.task_id)
                    .is_some_and(|(current, _, _)| current == *e)
        };
        self.withdrawn.extend(
            self.tools
                .extract_if(.., |c| !live(&c.evidence) || !c.has_diagnostic(items)),
        );
        self.delivered.retain(|id, e| {
            e.owner_session_id == owner
                && registry.stall(id).is_some_and(|(current, _, _)| {
                    current.owner_session_id == owner
                        && current.progress_version == e.progress_version
                        && current.stall_count >= e.stall_count
                })
        });
        let mut candidates = self.tools.clone();
        let mut visible = visible_stalls(items, &candidates);
        let mut content = reminder.map(|r| r.content.clone()).unwrap_or_default();
        let mut host = Vec::new();
        let mut alerts = std::collections::BTreeMap::new();
        // The registry is the inbox for both a busy turn and an idle wake.
        // A poll, a queued wake and a discarded projection leave it untouched.
        for task in registry.running_snapshots() {
            let id = task.id;
            let Some((e, p, true)) = registry.stall(&id) else {
                continue;
            };
            if e.owner_session_id != owner || visible.contains_key(&id) {
                continue;
            }
            let diagnostic = if let Some(path) = registry.log_path(&id).filter(|p| p.is_file()) {
                format!("output_file: {}", path.display())
            } else {
                let output = registry.snapshot(&id).map(|s| s.output).unwrap_or_default();
                let mut start = output.len().saturating_sub(512);
                while !output.is_char_boundary(start) {
                    start += 1;
                }
                format!("output_tail: {:?}", &output[start..])
            };
            if !content.is_empty() {
                content.push('\n');
            }
            content.push_str(&format!(
                "{id}: suspected_stall, idle_ms: {}, stall_count: {}, {diagnostic}",
                p.idle_ms, p.stall_count
            ));
            alerts.insert(id.clone(), (p.idle_ms, p.stall_count));
            visible.insert(id, e.clone());
            host.push(e);
        }
        for (id, e) in &self.delivered {
            if !visible.contains_key(id) {
                if !content.is_empty() {
                    content.push('\n');
                }
                content.push_str(&format!(
                    "{id}: still running, no new output since diagnosis alert, stall_count: {}",
                    e.stall_count
                ));
                host.push(e.clone());
            }
        }
        if !host.is_empty() {
            let text: Arc<str> = content.as_str().into();
            candidates.extend(host.into_iter().map(|e| {
                StallCandidate::host(e, items.len(), text.clone(), reminder.map(|r| r.id.clone()))
            }));
        }
        StallProjection {
            candidates,
            host_row: (!content.is_empty()).then_some(content),
            alerts,
        }
    }

    fn submitted(
        &mut self,
        registry: &tools::TaskRegistry,
        view: tools::StallView,
    ) -> Arc<tools::StallView> {
        // Progress can race submit. Never erase the original sample's stale
        // basis: downstream stop validation must see the old version.
        for (id, e) in &view {
            if registry.confirm_stall(e) {
                self.delivered.insert(id.clone(), e.clone());
            }
        }
        self.withdrawn.extend(
            self.tools
                .extract_if(.., |c| view.get(&c.evidence.task_id) != Some(&c.evidence)),
        );
        Arc::new(view)
    }
}

struct BackgroundWorker {
    turn: BackgroundTurnState,
    sample: u64,
    reminder: Option<Reminder>,
    streamed_draft: bool,
}

struct Boundary {
    candidate: TurnOutcome,
    channel: ReportChannel,
    batch: bool,
    hard_stop: Option<Stop>,
}

impl Boundary {
    fn refusal(candidate: TurnOutcome) -> Self {
        Self {
            candidate,
            channel: ReportChannel::Refusal,
            batch: false,
            hard_stop: None,
        }
    }

    fn failure(candidate: TurnOutcome, reason: Stop) -> Self {
        Self {
            candidate,
            hard_stop: Some(reason),
            ..Self::continuing()
        }
    }

    fn continuing() -> Self {
        Self {
            candidate: TurnOutcome::Empty,
            channel: ReportChannel::Fallback,
            batch: true,
            hard_stop: None,
        }
    }
}

fn worker_cut(ctx: &TurnCtx) -> TaskCheckSnapshot {
    let coordinator = ctx.tasks_coordinator.lock().unwrap();
    let (_, owner, records) = ctx.bridge.tasks.versioned_records();
    coordinator.check_snapshot(owner.as_deref(), &records)
}

// These retries never trigger a model request or spend a task reminder.
// A stale ticket can occur while a lease is being persisted. Back off and
// give its owner time to settle instead of busy-polling the actor.
const MAX_BOUNDARY_CONFLICTS: u32 = 64;
const MAX_EMPTY_INTERVENTIONS: u8 = 3;

async fn retry_boundary(
    conflicts: &mut u32,
    cancel: &CancellationToken,
) -> Result<(), TurnOutcome> {
    *conflicts += 1;
    if cancel.is_cancelled() {
        return Err(TurnOutcome::Cancelled);
    }
    if *conflicts >= MAX_BOUNDARY_CONFLICTS {
        return Err(TurnOutcome::Error {
            message: "Repeated conflicts prevented verification of input and task status at the end of the turn.".into(),
        });
    }
    let delay = std::time::Duration::from_millis(1 << (*conflicts - 1).min(8));
    tokio::select! {
        _ = cancel.cancelled() => Err(TurnOutcome::Cancelled),
        _ = tokio::time::sleep(delay) => Ok(()),
    }
}

impl BackgroundWorker {
    /// Retry only the read-only decision on conflicts. A claimed continuation
    /// owns its input and reminder through any request rebuild.
    async fn check_background_boundary(
        &mut self,
        ctx: &TurnCtx,
        cancel: &CancellationToken,
        mut boundary: Boundary,
        loop_turn_count: u32,
        repeated: &mut IdenticalToolCallRun,
        directives: &mut ModelDirectives,
    ) -> Result<SafePointInjection, TurnOutcome> {
        let mut conflicts = 0;
        let mut cleanup_deadline = None;
        let mut empty_interventions = 0;
        loop {
            let mut request = BackgroundCheck::finish(
                ctx,
                self.turn.clone(),
                self.sample,
                boundary.candidate.clone(),
                boundary.hard_stop,
            );
            request.batch = boundary.batch;
            request.cleanup_expired =
                cleanup_deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline);
            request.block_limit_reached = !boundary.batch
                && effective_block_limit(ctx.finish_policy, ctx.max_turns)
                    .is_some_and(|limit| loop_turn_count >= limit);
            request.channel = boundary.channel;
            let (input, reminder, cut) = match ctx.check_background_turn(request, cancel).await {
                BackgroundAnswer::ContinueInput(input) => (input, None, None),
                BackgroundAnswer::ContinueWithEvidence(e) => {
                    // A transfer can commit after the last delta or Completed
                    // event. Mark the draft at the actor veto in that case.
                    if !boundary.batch
                        && e.reminder.is_some()
                        && std::mem::take(&mut self.streamed_draft)
                    {
                        let _ = ctx.events.send(SessionEvent::Notice {
                            text:
                                "Draft not submitted. Background tasks changed during this reply."
                                    .into(),
                        });
                    }
                    {
                        if let Some(id) = e.cut.pending_cleanup() {
                            // Recheck after publication or deadline, without
                            // sampling, reserving a reminder or holding actor locks.
                            let pending = e
                                .cut
                                .report
                                .unresolved
                                .iter()
                                .map(|entry| entry.task_id.as_str());
                            let budget = ctx
                                .bridge
                                .tasks
                                .settlement_deadline(pending)
                                .unwrap_or_else(|| {
                                    tokio::time::Instant::now() + tools::SHUTDOWN_BUDGET
                                });
                            let deadline =
                                cleanup_deadline.map_or(budget, |prior| budget.min(prior));
                            cleanup_deadline = Some(deadline);
                            tokio::select! {
                                _=cancel.cancelled()=>return Err(TurnOutcome::Cancelled),
                                _=ctx.bridge.tasks.wait_cleanup(id,deadline)=>continue,
                            }
                        }
                    }
                    (e.input, e.reminder, Some(e.cut))
                }
                BackgroundAnswer::Interrupted => return Err(TurnOutcome::Cancelled),
                BackgroundAnswer::Failed(message) => return Err(TurnOutcome::Error { message }),
                BackgroundAnswer::Ready(ticket) => match ctx
                    .commit_background_turn(ticket, cancel)
                    .await
                {
                    CommitAnswer::Transferred(reason) => {
                        if let Some(reason) = reason {
                            boundary.hard_stop = Some(reason);
                            if matches!(
                                boundary.candidate,
                                TurnOutcome::Completed { .. } | TurnOutcome::Empty
                            ) {
                                boundary.candidate = TurnOutcome::Error {
                                    message: format!("Background turn stopped: {reason:?}"),
                                };
                            }
                        }
                        conflicts = 0;
                        continue;
                    }
                    CommitAnswer::Deferred => continue,
                    CommitAnswer::Retry => {
                        if let Err(error) = retry_boundary(&mut conflicts, cancel).await {
                            return Err(match boundary.candidate {
                                prior @ (TurnOutcome::Error { .. }
                                | TurnOutcome::MaxTurnsReached { .. }
                                | TurnOutcome::StationarityEnded)
                                    if !cancel.is_cancelled() =>
                                {
                                    prior
                                }
                                _ => error,
                            });
                        }
                        continue;
                    }
                    CommitAnswer::Committed(frozen) => {
                        // This is a committed close, independent of steer leases.
                        #[cfg(any(test, feature = "test-support"))]
                        {
                            let hold = ctx.test_hooks.input_closed.lock().unwrap().take();
                            if let Some((started, release)) = hold {
                                let resumed = release.notified();
                                tokio::pin!(resumed);
                                resumed.as_mut().enable();
                                started.notify_one();
                                tokio::select! {
                                    _ = cancel.cancelled() => {}
                                    _ = resumed => {}
                                }
                            }
                        }
                        return Err(frozen.candidate.clone());
                    }
                    CommitAnswer::Interrupted => return Err(TurnOutcome::Cancelled),
                    CommitAnswer::Failed(message) => return Err(TurnOutcome::Error { message }),
                },
            };
            let intervention = cut.is_none();
            let veto = input.veto;
            let injected =
                match continue_background_input(ctx, input, cancel, repeated, directives).await {
                    Ok(Some(injected)) => injected,
                    Ok(None) => {
                        retry_boundary(&mut conflicts, cancel).await?;
                        continue;
                    }
                    Err(error @ TurnOutcome::Error { .. }) => {
                        if let Some(sample) = veto {
                            self.turn.veto(sample);
                        }
                        boundary = Boundary::failure(error, Stop::DeliveryError);
                        continue;
                    }
                    Err(other) => return Err(other),
                };
            if intervention && !injected.any() {
                empty_interventions += 1;
                if empty_interventions == MAX_EMPTY_INTERVENTIONS {
                    self.turn.veto(self.sample);
                    boundary = Boundary::failure(
                        TurnOutcome::Error {
                            message: format!(
                                "Input was ready, but injection failed {MAX_EMPTY_INTERVENTIONS} times. The turn was stopped."
                            ),
                        },
                        Stop::DeliveryError,
                    );
                } else {
                    tokio::task::yield_now().await;
                }
                continue;
            }
            if let Some(sample) = veto {
                self.turn.veto(sample);
            }
            if let Some(reminder) = reminder {
                if !self.turn.reserve(&reminder.id) {
                    return Err(TurnOutcome::Error {
                        message: "invalid background reminder reservation".into(),
                    });
                }
                self.reminder = Some(reminder);
            }
            // Registry completion can precede the lifecycle event. Only
            // reconcile IDs already selected on this branch by the actor.
            let cut = cut.unwrap_or_else(|| worker_cut(ctx));
            let mut required = Vec::new();
            {
                let mut c = ctx.tasks_coordinator.lock().unwrap();
                for (id, action) in &cut.actions {
                    if matches!(action, TaskAction::Deliver | TaskAction::AwaitDelivery) {
                        if c.get_task(id).is_none_or(|r| r.completion.is_none()) {
                            if let Some(snapshot) = ctx.bridge.tasks.record_snapshot(id) {
                                c.on_task_completed(tools::TaskCompleteEvent {
                                    id: id.clone(),
                                    snapshot,
                                });
                            }
                        }
                        required.push(id.clone());
                    }
                }
            }
            if !required.is_empty() {
                if let Err(error) = super::actor::flush_required_notices(ctx, required).await {
                    boundary = Boundary::failure(error, Stop::DeliveryError);
                    continue;
                }
            }
            return Ok(injected);
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn process_conversation_turn(
    input: PreparedTurnInput,
    cancel: CancellationToken,
    compact_cancel: CancellationToken,
    record_policy: &super::CancelRecordPolicy,
    needs_abort_marker: &mut bool,
    ctx: TurnCtx,
    exec: TurnExecution,
    target: TurnKey,
    sampling: Option<SamplingPermit>,
) -> TurnOutcome {
    let mut ctx = ctx;
    ctx.turn_key = Some(target.clone());
    if let Err(outcome) = super::file_read_history::ensure_file_reads_restored(&ctx, &cancel).await
    {
        return outcome;
    }
    let prior_file_reads = ctx.bridge.file_reads().snapshot();
    if !input.is_background_wake {
        if let Some(drainer) = ctx.inbox_drainer.as_ref() {
            if let Err(message) = drainer.drain_ready(false, false, "").await {
                return TurnOutcome::Error { message };
            }
        }
    }
    let prompt_index = if input.is_background_wake {
        input.persisted_prompt_index
    } else {
        match input.persisted_prompt_index {
            Some(index) => Some(index),
            None => match ctx.chat.reserve_prompt_index().await {
                Ok(index) => Some(index),
                Err(error) => return persistence_outcome(&ctx.events, error),
            },
        }
    };
    if let Some(index) = prompt_index {
        if let Ok(mut turn) = ctx.change_turn.lock() {
            *turn = index.to_string();
        }
        if !input.is_background_wake {
            ctx.tasks_coordinator
                .lock()
                .unwrap()
                .set_last_committed_prompt_index(Some(index));
            ctx.rewind.ensure_prompt_open(index);
        }
    } else if let Ok(mut turn) = ctx.change_turn.lock() {
        *turn = String::new();
    }
    let turn_owner_index = prompt_index.unwrap_or(0);
    // Register the exact owner used by tool previews. The checkpoint index
    // remains the generation for rejecting late replies.
    let mut turn_owner = super::tool_calls::execution_owner_for_ctx(&ctx);
    turn_owner
        .turn_id
        .get_or_insert_with(|| target.prompt_id.clone());
    ctx.permission
        .bind_turn(&turn_owner, turn_owner_index, &cancel);
    let interaction = ctx.bridge.interaction();
    if let Some(interaction) = &interaction {
        interaction.bind_turn(&turn_owner, turn_owner_index, &cancel);
        interaction.attach_notifier(Arc::new(TurnInteractionEvents {
            events: ctx.events.clone(),
        }));
    }
    let _clear_turn = ClearTurn {
        permission: Arc::clone(&ctx.permission),
        interaction,
        owner: turn_owner,
        generation: turn_owner_index,
    };
    ctx.events.set_turn(&target.prompt_id);
    if let Some(index) = prompt_index {
        if let Err(error) = ctx.chat.associate_prompt_id(&target.prompt_id, index).await {
            return persistence_outcome(&ctx.events, error);
        }
        if !input.is_background_wake {
            ctx.rewind.begin_prompt(index);
        }
    }
    if ctx.rewind.agents_are_open() {
        ctx.rewind.mark_taint(CheckpointTaint::Subagent {
            reason: crate::subagents::SUBAGENT_TAINT_REASON.to_string(),
        });
    }
    if !ctx.bridge.tasks.running_snapshots().is_empty() {
        ctx.rewind.mark_taint(CheckpointTaint::BackgroundTask);
    }
    let difficulty_prompt_in_memory = if !input.is_background_wake
        && input.persisted_prompt_index.is_none()
        && ctx.reasoning
        && ctx.effort_auto.load(Ordering::Acquire)
    {
        crate::aux_model::extract_user_text_parts(
            &input.content,
            input.skill_invocation.as_ref(),
            None,
        )
    } else {
        None
    };
    let turn_thinking_override = if !input.is_background_wake {
        match resolve_turn_thinking_override(
            &ctx,
            if input.persisted_prompt_index.is_some() {
                prompt_index
            } else {
                None
            },
            difficulty_prompt_in_memory,
            &cancel,
        )
        .await
        {
            Ok(level) => level,
            Err(outcome) => return outcome,
        }
    } else {
        None
    };

    // Human interjections are bound when their lease is persisted. Do not scan
    // inherited history or treat parent-agent messages as human instructions.
    let mut directives = ModelDirectives::default();
    let can_delegate =
        exec.tools.contains("spawn_agent") || exec.tools.contains("send_agent_message");
    ctx.compact.begin_prompt();
    let attached = if !input.is_background_wake {
        let attached = match &input.mention_input {
            Some(mentions) => attach_for_turn(&ctx, &cancel, mentions).await,
            None => AttachResult::default(),
        };
        if input.persisted_prompt_index.is_none() {
            let user = UserItem {
                client_message: None,
                content: input.content,
                images: input.images,
                prompt_index,
                skill_invocation: input.skill_invocation,
                created_at: None,
                interjection: false,
                user_authored_text: input.user_authored_text,
            };
            if can_delegate {
                directives.apply_turn_user(&user, &ctx);
            }
            if let Err(error) = ctx.chat.push_item(ConversationItem::User(user)).await {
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
            *needs_abort_marker = true;
        } else if can_delegate {
            let items = tokio::select! {
                biased;
                _ = cancel.cancelled() => return TurnOutcome::Cancelled,
                res = ctx.chat.items() => res.ok(),
            };
            if cancel.is_cancelled() {
                return TurnOutcome::Cancelled;
            }
            if let Some(ConversationItem::User(user)) = items.as_deref().and_then(|snap| {
                snap.iter().rev().find(
                    |i| matches!(i, ConversationItem::User(u) if u.prompt_index == prompt_index),
                )
            }) {
                directives.apply_turn_user(user, &ctx);
            }
        }
        emit_attach_skip_notices(&ctx.events, &attached.skips);
        attached
    } else {
        AttachResult::default()
    };

    let append_attachments = |req: &mut protocol::RequestBuilder| match prompt_index {
        Some(index) => req.append_user_attachments(index, &attached.blocks),
        None => Ok(None),
    };
    let mut attachment_anchor = None;
    let mut identical_tool_calls = IdenticalToolCallRun::default();
    let mut loop_turn_count = 1u32;
    let mut paused_turn_continuations = 0u32;
    let mut total_paused_turn_continuations = 0u32;
    let mut last_paused_text: Option<String> = None;
    let mut turn = CompactTurnState {
        successful: 0,
        last_before: 0,
        last_after: 0,
    };
    let images_omitted_emitted = AtomicBool::new(false);
    let interactive = ctx.finish_policy == tools::FinishPolicy::InteractiveRoot;
    // Even a root with no tasks at sampling time can receive a transfer while
    // streaming. Its final answer must pass the same atomic admission check.
    let mut checking = ctx.finish_policy.blocks() || ctx.bridge.tasks.owner_session_id().is_some();
    let mut stalls = TurnStalls::default();
    let mut background = BackgroundWorker {
        turn: BackgroundTurnState::new(target.clone()),
        sample: 0,
        reminder: None,
        streamed_draft: false,
    };
    let mut boundary = Boundary::continuing();
    'work: loop {
        // Carry the actual error through the same atomic close. No lease or
        // additional model request is permitted on this path.
        macro_rules! stop_with {
            ($outcome:expr, $reason:expr) => {{
                let outcome = $outcome;
                if !checking
                    || !matches!(outcome, TurnOutcome::Error { .. })
                    || cancel.is_cancelled()
                {
                    return outcome;
                }
                boundary = Boundary::failure(outcome, $reason);
                continue 'work;
            }};
        }
        macro_rules! request_failure {
            ($error:expr) => {{
                let error = $error;
                let reason = if matches!(error, ChatError::ContentBudgetExceeded) {
                    Stop::ContextLimit
                } else {
                    Stop::DeliveryError
                };
                stop_with!(persistence_outcome(&ctx.events, error), reason)
            }};
        }
        // Apply both image limits before fitting task evidence. Estimate the
        // final request only after any report restoration and row remapping.
        macro_rules! filter_request_images {
            ($req:ident) => {{
                let omitted = match $req.filter_images(ctx.accepts_images) {
                    Ok(omitted) => omitted,
                    Err(_) => request_failure!(ChatError::ContentBudgetExceeded),
                };
                let limited = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return TurnOutcome::Cancelled,
                    result = sampler::limit_request_images($req) => result,
                };
                match limited {
                    Ok(req) => (req, omitted),
                    Err(_) => request_failure!(ChatError::ContentBudgetExceeded),
                }
            }};
        }
        let stationary = identical_tool_calls.run_len >= identical_tool_calls.hard_stop_threshold();
        // Root turns without any background work keep the ordinary streaming path.
        if interactive && !checking && !worker_cut(&ctx).actions.is_empty() {
            checking = true;
        }
        // A queued user correction can break a no-op loop. Preserve the
        // interactive injection order when this batch owns no obligations.
        // The eventual final answer still goes through atomic admission.
        let ordinary_batch = interactive
            && boundary.batch
            && boundary.hard_stop.is_none()
            && worker_cut(&ctx).actions.is_empty();
        let injection = if checking && !ordinary_batch {
            if stationary && boundary.hard_stop.is_none() {
                boundary.candidate = TurnOutcome::StationarityEnded;
                boundary.hard_stop = Some(Stop::Stationarity);
            }
            let finishing = !boundary.batch;
            let next = std::mem::replace(&mut boundary, Boundary::continuing());
            let result = background
                .check_background_boundary(
                    &ctx,
                    &cancel,
                    next,
                    loop_turn_count,
                    &mut identical_tool_calls,
                    &mut directives,
                )
                .await;
            if finishing && result.is_ok() {
                loop_turn_count += 1;
                if background.turn.vetoed.is_some() {
                    last_paused_text = None;
                }
            }
            result
        } else {
            inject_at_safe_point(
                &ctx,
                &target,
                &cancel,
                &mut identical_tool_calls,
                &mut directives,
                false,
            )
            .await
        };
        match injection {
            Ok(injection) if injection.user_steer => {
                paused_turn_continuations = 0;
                last_paused_text = None;
            }
            Ok(_) => {}
            Err(outcome) => return outcome,
        }
        // Both ordinary finish checks and buffered root replies reach this
        // point before resampling. Latch the turn-wide limit only on a veto.
        if background.reminder.is_some() {
            ctx.max_turns = effective_block_limit(ctx.finish_policy, ctx.max_turns);
        }
        if (!checking || ordinary_batch)
            && identical_tool_calls.run_len >= identical_tool_calls.hard_stop_threshold()
        {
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
                request_failure!(error);
            }
        }

        use super::prompt_cache::{stamp_prompt_cache, CacheRequestKind, SampleBinding};
        let prepare_start = std::time::Instant::now();
        let binding = tokio::select! {
            _ = cancel.cancelled() => return TurnOutcome::Cancelled,
            res = SampleBinding::select(&ctx, sampling.as_ref()) => match res {
                Ok(binding) => binding,
                Err(error) => return TurnOutcome::Error { message: error.to_string() },
            }
        };
        let tools_start = std::time::Instant::now();
        let tools = exec.request_tools(&ctx);
        let tools_prepare_ms = tools_start.elapsed().as_millis() as u64;
        let context_start = std::time::Instant::now();
        let sample_revision = ctx.context_state.revision();
        let sample_projection = Projection {
            scope: binding.scope().clone(),
            images: ctx.accepts_images,
            revision: sample_revision,
        };
        let chat_request = match ctx
            .chat
            .build_request_with_extension_context_budget(
                tools,
                binding.scope().clone(),
                exec.extension_context.clone(),
                ctx.events.budget(),
            )
            .await
        {
            Ok(chat_request) => chat_request,
            Err(error) => request_failure!(error),
        };
        let sample_anchor = chat_request.anchor.clone();
        let mut req = match chat_request.request.into_builder() {
            Ok(req) => req,
            Err(_) => request_failure!(ChatError::ContentBudgetExceeded),
        };
        let branch = ctx.tasks_coordinator.lock().unwrap().stall_branch();
        let StallProjection {
            mut candidates,
            mut host_row,
            alerts,
        } = stalls.project(
            &ctx.bridge.tasks,
            branch,
            &ctx.executor_session_id,
            &req.items,
            background.reminder.as_ref(),
        );
        background.turn.offered.clear();
        if interactive {
            let selection = worker_cut(&ctx);
            let ids = selection.retention_offer(&ctx.bridge.tasks);
            if !ids.is_empty() {
                checking = true;
                let row = host_row.get_or_insert_with(String::new);
                if !row.is_empty() {
                    row.push('\n');
                }
                row.push_str(&selection.offer_text(&ids));
                background.turn.offered = ids;
            }
        }
        let mut host_index = req.items.len();
        if !stalls.withdrawn.is_empty() {
            let mut rows = req.items.clone();
            stalls.withdrawn.retain_mut(|c| c.withdraw(&mut rows));
            if !stalls.withdrawn.is_empty() && req.replace_projected_items(rows).is_err() {
                request_failure!(ChatError::ContentBudgetExceeded);
            }
        }
        if let Some(content) = &host_row {
            // Retention instructions can extend this system row after
            // projection. Bind the alert to the exact outgoing text, so a
            // combined row still carries the original trusted stop basis.
            if !background.turn.offered.is_empty() && candidates.iter().any(|c| c.is_host()) {
                let text: Arc<str> = content.as_str().into();
                for candidate in candidates.iter_mut().filter(|c| c.is_host()) {
                    *candidate = super::tasks::StallCandidate::host(
                        candidate.evidence.clone(),
                        host_index,
                        text.clone(),
                        background.reminder.as_ref().map(|r| r.id.clone()),
                    );
                }
            }
            let mut rows = req.items.clone();
            rows.push(ConversationItem::system_reminder(content.clone()));
            if req.replace_projected_items(rows).is_err() {
                if background.reminder.is_some() || !background.turn.offered.is_empty() {
                    request_failure!(ChatError::ContentBudgetExceeded);
                }
                // An optional status summary must not block sampling. Remove
                // its identity too, before attachments can reuse this index.
                candidates.retain(|c| !c.is_host());
                host_row = None;
            }
        }
        // Keep the live receiver list separate from the exact system row
        // carrying stall evidence and the root retention offer.
        let handoffs = super::actor::handoff_notice::owner_list(&ctx);
        if let Some(content) = &handoffs {
            let mut rows = req.items.clone();
            rows.push(ConversationItem::system_reminder(content.clone()));
            if req.replace_projected_items(rows).is_err() {
                request_failure!(ChatError::ContentBudgetExceeded);
            }
        }
        let mut attachment_row = match append_attachments(&mut req) {
            Ok(row) => row,
            Err(_) => request_failure!(ChatError::ContentBudgetExceeded),
        };
        let detached = ctx.tasks_coordinator.lock().unwrap().detached_deliveries();
        let mut live_rows = chat_request.live_rows;
        let mut search_rows = chat_request.observed_tool_search_rows;
        let (mut req, images_omitted) = filter_request_images!(req);
        let protected = match ctx.chat.pending_results().await {
            Ok(rows) => rows,
            Err(error) => request_failure!(error),
        };
        let mut restored_reports =
            host_row.is_some() || handoffs.is_some() || !stalls.withdrawn.is_empty();
        if !protected.is_empty() {
            let mut rows = req.items.clone();
            for report in &protected {
                if report.recipient_session_id != ctx.executor_session_id {
                    request_failure!(ChatError::PreconditionRejected);
                }
                let existing = rows.iter_mut().find(|item| match item {
                    ConversationItem::AgentMessage(m) => m.message_id == report.message_id,
                    _ => false,
                });
                if let Some(existing) = existing {
                    *existing = ConversationItem::AgentMessage(report.clone());
                } else {
                    rows.push(ConversationItem::AgentMessage(report.clone()));
                }
            }
            restored_reports |= rows != req.items;
            if restored_reports && req.replace_projected_items(rows).is_err() {
                request_failure!(ChatError::ContentBudgetExceeded);
            }
        }
        let has_evidence =
            !detached.is_empty() || !protected.is_empty() || background.reminder.is_some();
        if has_evidence {
            let valid = !restored_reports
                && turn_usage_matches(
                    &ctx.context_state,
                    &sample_projection,
                    attachment_anchor.as_ref(),
                    attachment_row.is_some(),
                );
            let layout =
                match super::tasks::layout_task_evidence(&mut req, &detached, |candidate| {
                    binding.window().is_none_or(|w| {
                        super::context::occupancy(
                            &chat_request.ledger,
                            valid,
                            ctx.accepts_images,
                            estimate_request_token_budget(candidate),
                        )
                        .decision
                            <= w
                    })
                }) {
                    Ok(layout) => layout,
                    Err(error) => request_failure!(error),
                };
            for c in &mut candidates {
                c.remap(&layout.map);
            }
            host_index = layout
                .map
                .get(host_index)
                .copied()
                .flatten()
                .unwrap_or(usize::MAX);
            if layout.deferred > 0 {
                let _ = ctx.events.send(SessionEvent::Error {
                    message: format!(
                        "Request budget deferred {} detached task results",
                        layout.deferred
                    ),
                });
            }
            if !layout
                .map
                .iter()
                .copied()
                .eq((0..layout.map.len()).map(Some))
            {
                let budget = ctx.events.budget();
                let mapped = live_rows
                    .remap(&layout.map, budget.as_ref())
                    .and_then(|live| Ok((live, search_rows.remap(&layout.map, budget.as_ref())?)));
                (live_rows, search_rows) = match mapped {
                    Ok(rows) => rows,
                    Err(error) => request_failure!(error),
                };
                if let Some(old) = attachment_row {
                    let Some(new) = layout.map.get(old) else {
                        request_failure!(ChatError::PreconditionRejected);
                    };
                    attachment_row = *new;
                }
            }
        }
        let observed_search_results: Vec<&protocol::ToolResultItem> = search_rows
            .as_slice()
            .iter()
            .filter_map(|&row| match req.items.get(row) {
                Some(ConversationItem::ToolResult(result)) => Some(result),
                _ => None,
            })
            .collect();
        let tool_search_rows = observed_search_results.len();
        ctx.bridge
            .reviewed_declarations()
            .sync_from_tool_search_results(observed_search_results);
        let token_estimate = estimate_request_token_budget(&req);
        #[cfg(test)]
        {
            let (estimate, breakdown) = super::context::breakdown::collect(&req, &[], &exec.tools);
            assert_eq!(estimate, token_estimate);
            super::context::breakdown::check_totals(&breakdown, estimate);
        }
        let context_build_ms = context_start.elapsed().as_millis() as u64;
        let valid = !restored_reports
            && turn_usage_matches(
                &ctx.context_state,
                &sample_projection,
                attachment_anchor.as_ref(),
                attachment_row.is_some(),
            );
        let estimated_input_tokens = super::context::occupancy(
            &chat_request.ledger,
            valid,
            ctx.accepts_images,
            token_estimate,
        )
        .decision;
        let has_compaction_continuation = request_has_compaction_continuation(&req.items);
        let window = binding.window();
        // A matching oversize completion is a hard preflight signal even
        // on text-only routes and after the in-memory anchor was lost.
        let deferred = window.and_then(|w| {
            chat_request.ledger.deferred_overflow_tokens(
                binding.scope(),
                ctx.accepts_images,
                sample_anchor.history_epoch,
                w,
            )
        });
        let estimated_input_tokens = estimated_input_tokens.max(deferred.unwrap_or_default());
        let suppressed = ctx.compact.load_for(window);
        let threshold_percent = ctx.sampler.auto_compact_threshold_percent();
        let auto = turn.allow(CompactTrigger::Auto, suppressed, estimated_input_tokens)
            && window.is_some_and(|w| {
                super::compact::should_auto_compact(estimated_input_tokens, w, threshold_percent)
            });
        let hard = turn.allow(CompactTrigger::Hard, suppressed, estimated_input_tokens)
            && window.is_some_and(|w| estimated_input_tokens > w);
        tracing::debug!(target: "tandrio::compaction", kind = "compaction_decision",
            session_id = ctx.executor_session_id.as_str(), turn_id = ctx.trace_turn_id().as_deref(),
            history_epoch = ctx.events.history_epoch(), estimated_input_tokens, context_window = window,
            threshold_percent, auto, hard, deferred_overflow = deferred.is_some(), suppression_mode = suppressed,
            previous_compactions = turn.successful);
        let mut deferred_failure = None;
        if auto || hard {
            if cancel.is_cancelled() {
                return TurnOutcome::Cancelled;
            }
            match super::compact::compact_chat(
                &ctx,
                &compact_cancel,
                None,
                &exec.tools,
                &exec.extension_context,
                &images_omitted_emitted,
                sampling.as_ref(),
                if hard {
                    super::compact::CompactReason::Hard
                } else {
                    super::compact::CompactReason::Auto
                },
            )
            .await
            {
                Ok(CompactOutcome::Compacted {
                    before_tokens,
                    after_tokens,
                    request_tokens,
                    bound_window,
                    ..
                }) => {
                    turn.record_success(before_tokens, after_tokens);
                    if bound_window.is_some_and(|w| request_tokens > w) {
                        ctx.compact.suppress_sticky_for(bound_window);
                    }
                    last_paused_text = None;
                    continue;
                }
                Ok(CompactOutcome::NothingToCompact) => {
                    if deferred.is_some() {
                        deferred_failure = Some("The context window is full and there is no eligible history to compact. Rewind the session or switch to a model with a larger context window.".into());
                    }
                    if hard && has_compaction_continuation {
                        ctx.compact.suppress_sticky_for(window);
                    }
                }
                Ok(CompactOutcome::Failed {
                    message,
                    kind,
                    bound_window,
                }) => {
                    if let Some(outcome) = budget_turn_outcome(&ctx.events) {
                        return outcome;
                    }
                    deferred_failure = Some(message);
                    match kind {
                        CompactFailKind::Size => ctx.compact.suppress_sticky_for(bound_window),
                        CompactFailKind::Transient
                        | CompactFailKind::Quality
                        | CompactFailKind::Rejected => ctx.compact.suppress_turn(),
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
                    deferred_failure = Some(message);
                    ctx.compact.suppress_turn();
                }
                Err(error) => request_failure!(error),
            }
        }
        if let Some(outcome) = budget_turn_outcome(&ctx.events) {
            return outcome;
        }
        if cancel.is_cancelled() {
            return TurnOutcome::Cancelled;
        }
        if deferred.is_some() {
            // Success rebuilds the request above. Do not submit known
            // oversized history if compaction failed or is suppressed.
            let message = deferred_failure.unwrap_or_else(|| {
                "The previous answer filled the context window. Compact the session, rewind, or switch models before continuing.".into()
            });
            stop_with!(TurnOutcome::Error { message }, Stop::ContextLimit);
        }
        if has_evidence && binding.window().is_some_and(|w| estimated_input_tokens > w) {
            stop_with!(
                TurnOutcome::Error {
                    message: "Background task results exceed the context window".into(),
                },
                Stop::ContextLimit
            );
        }
        let request_uuid = uuid::Uuid::now_v7();
        let request_id = request_uuid.to_string();
        let _current = CurrentRequestGuard::set(ctx.current_request_id.clone(), request_id.clone());
        if images_omitted && !images_omitted_emitted.swap(true, Ordering::Relaxed) {
            let _ = ctx.events.send(SessionEvent::ImagesOmitted);
        }
        let effective_override = ctx
            .effort_auto
            .load(Ordering::Acquire)
            .then_some(turn_thinking_override)
            .flatten();
        if stamp_reasoning(&mut req, &ctx, effective_override).is_err() {
            request_failure!(ChatError::ContentBudgetExceeded);
        }
        stamp_parallel_tool_calls(&mut req, &ctx);
        if req.set_route(binding.scope()).is_err() {
            request_failure!(ChatError::ContentBudgetExceeded);
        }
        let cache_trace =
            match stamp_prompt_cache(&ctx, &mut req, &binding, CacheRequestKind::Main).await {
                Ok(trace) => trace,
                Err(error) => request_failure!(error),
            };
        let effective_thinking_level =
            effective_thinking_level_for_request(&ctx, effective_override);
        let step_surface = capture_fork_request_surface(
            &exec.tools,
            &ctx,
            &req,
            &binding,
            effective_thinking_level,
            &exec.extension_context,
            &exec.extension_spans,
        );
        let step_role_catalog = Arc::new(
            ctx.role_catalog
                .read()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
        );
        let req = req.freeze();
        let mut trace = super::prompt_cache::trace_context(&ctx, &cache_trace, "main");
        trace
            .turn_id
            .get_or_insert_with(|| target.prompt_id.clone());
        let outgoing = ctx.context_state.guard_main_request(
            req.clone(),
            ctx.events.history_epoch(),
            ctx.inherited_fork_surface.is_some(),
            &step_surface.system_spans,
        );
        let prepare_ms = prepare_start.elapsed().as_millis() as u64;
        macro_rules! preparation {
            ($level:ident) => {
                tracing::$level!(target: "tandrio::request", kind = "request_prepared",
                    request_id = request_id.as_str(), session_id = trace.session_id.as_str(),
                    turn_id = trace.turn_id.as_deref(), model = cache_trace.model.as_str(),
                    estimated_input_tokens, context_window = window, tool_count = req.tools.len(),
                    tool_search_rows, skills_generation = ctx.extensions.skills_published(),
                    mcp_generation = exec.tools.generation,
                    tools_prepare_ms, context_build_ms, prepare_ms)
            };
        }
        if prepare_ms >= 1000 {
            preparation!(warn);
        } else {
            preparation!(debug);
        }
        let submission_turn = trace
            .turn_id
            .clone()
            .unwrap_or_else(|| target.prompt_id.clone());
        let outgoing = outgoing.with_trace_context(trace);
        if !background.turn.offered.is_empty()
            && !matches!(outgoing.items.get(host_index),Some(ConversationItem::SystemReminder(r)) if Some(&r.content)==host_row.as_ref())
        {
            return TurnOutcome::Error {
                message: "Retention protocol unavailable: cannot deliver the current task list."
                    .into(),
            };
        }
        if let Some(reminder) = &background.reminder {
            if !background.turn.reserved(&reminder.id)
                || !matches!(outgoing.items.get(host_index),Some(ConversationItem::SystemReminder(r)) if Some(&r.content)==host_row.as_ref())
            {
                request_failure!(ChatError::PreconditionRejected);
            }
        }
        let mut receipts = Vec::new();
        for report in &protected {
            let mut matching = outgoing.items.iter().filter_map(|item| match item {
                ConversationItem::AgentMessage(m) if m.message_id == report.message_id => Some(m),
                _ => None,
            });
            if matching.next() != Some(report) || matching.next().is_some() {
                request_failure!(ChatError::PreconditionRejected);
            }
            let Some(receipt) = report.result_receipt() else {
                request_failure!(ChatError::PreconditionRejected);
            };
            receipts.push(receipt);
        }
        let agent_message_ids: Vec<_> = outgoing
            .items
            .iter()
            .filter_map(|item| match item {
                ConversationItem::AgentMessage(m)
                    if m.background_tasks.is_none()
                        || receipts.iter().any(|r| r.message_id == m.message_id) =>
                {
                    Some(m.message_id.clone())
                }
                _ => None,
            })
            .collect();
        // Snapshot before streaming can dispatch tools.
        let submitted_cut = checking.then(|| worker_cut(&ctx));
        // No cursor is reserved before submit. Failure or cancellation leaves
        // every unsubmitted alert available for a later wait or block.
        candidates.retain(|c| c.reserved(&background.turn));
        let mut stall_view = super::tasks::visible_stalls(&outgoing.items, &candidates);
        if ctx.tasks_coordinator.lock().unwrap().stall_branch() != branch {
            request_failure!(ChatError::PreconditionRejected);
        }
        let before_recheck = stall_view.len();
        stall_view.retain(|_, e| stalls.valid(&ctx.bridge.tasks, e));
        if cancel.is_cancelled() {
            return TurnOutcome::Cancelled;
        }
        if before_recheck != stall_view.len()
            || handoffs != super::actor::handoff_notice::owner_list(&ctx)
        {
            // Rebuild transient diagnostics without submitting a stale line
            // or committing the reserved reminder ordinal.
            continue 'work;
        }
        ctx.events
            .turn_stop_log()
            .request(target.generation, request_uuid);
        ctx.bridge.tasks.bind_stop_request(&request_id, &stall_view);
        if let Err(error) = binding.submit(
            &ctx.sampler,
            request_id.clone(),
            outgoing,
            Some(token_estimate),
        ) {
            if let Some(reminder) = background.reminder.take() {
                background.turn.release(&reminder.id);
            }
            if error == sampler::SamplingAccessError::ContentBudgetExceeded {
                fail_content_budget(&ctx, &compact_cancel);
            }
            let reason = if error == sampler::SamplingAccessError::ContentBudgetExceeded {
                Stop::ContextLimit
            } else {
                Stop::DeliveryError
            };
            stop_with!(
                TurnOutcome::Error {
                    message: error.to_string()
                },
                reason
            );
        }
        for (task_id, &(idle_ms, stall_count)) in &alerts {
            if stall_view.contains_key(task_id)
                && !background
                    .reminder
                    .as_ref()
                    .is_some_and(|r| r.actions.contains_key(task_id))
            {
                tracing::info!(target: "tandrio::background_stall",
                    session_id = ctx.executor_session_id.as_str(),
                    turn_id = submission_turn.as_str(),
                    request_id = request_id.as_str(),
                    task_id = task_id.as_str(),
                    idle_ms, stall_count);
            }
        }
        if let Some(reminder) = &background.reminder {
            for (id, round) in &reminder.stall_rounds {
                ctx.bridge.tasks.mark_stall_reminded(id, *round);
            }
            for task_id in reminder.actions.keys() {
                let (idle_ms, stall_count) = alerts.get(task_id).copied().unwrap_or_default();
                tracing::info!(target: "tandrio::background_reminder",
                    session_id = ctx.executor_session_id.as_str(),
                    turn_id = submission_turn.as_str(),
                    request_id = request_id.as_str(),
                    task_id = task_id.as_str(),
                    ordinal = reminder.id.ordinal,
                    idle_ms, stall_count);
            }
        }
        let sample = (
            branch,
            request_id.clone(),
            stalls.submitted(&ctx.bridge.tasks, stall_view),
        );
        background.sample += 1;
        let reads = request_reads(
            ctx.bridge.file_reads(),
            &req.items,
            live_rows.as_slice(),
            attachment_row.map(|row| (row, attached.reads.as_slice())),
        );
        drop(req);
        let require_ack = !receipts.is_empty();
        if !require_ack {
            if let Some(drainer) = &ctx.inbox_drainer {
                drainer.on_sampling_submitted(&agent_message_ids);
            }
        }
        let mut reads = BatchFileReads::new(&ctx, reads);
        reads.sample = Some(sample);
        let surface_batch_guard = super::ActiveSurfaceBatchGuard::enter(&ctx.request_surfaces);
        let batch_id = surface_batch_guard.batch_id();
        let mut stream_dispatcher: Option<StreamToolDispatcher> = None;
        let stream_dispatch = (!require_ack && !ctx.events.is_reliable()).then_some((
            &ctx,
            &exec,
            &reads,
            &mut stream_dispatcher,
        ));
        let sample_cancel = if require_ack {
            cancel.child_token()
        } else {
            cancel.clone()
        };
        let drain = drain_sample(
            ctx.sampler.clone(),
            ctx.sampler_events.clone(),
            &ctx.events,
            &sample_cancel,
            &request_id,
            Some(MainSampleStreams {
                drain_cancel: require_ack,
                stop_binding: Some((&ctx, &exec.tools, &reads)),
                buffer_final: !background.turn.offered.is_empty(),
                root_tasks: interactive.then_some(ctx.bridge.tasks.as_ref()),
                stream_dispatch,
                root_text: ctx
                    .inbox_drainer
                    .as_ref()
                    .filter(|_| background.turn.vetoed.is_none())
                    .and_then(|d| d.start_root_sample(&target.prompt_id)),
            }),
        );
        let sample = if require_ack {
            let confirm = async {
                if !receipts.is_empty() {
                    tokio::time::timeout(
                        std::time::Duration::from_secs(5),
                        ctx.chat.observe_results(receipts),
                    )
                    .await
                    .map_err(|_| {
                        ChatError::PersistenceFailed(
                            "parent result acknowledgement timed out".into(),
                        )
                    })??;
                }
                if let Some(drainer) = &ctx.inbox_drainer {
                    drainer.on_sampling_submitted(&agent_message_ids);
                }
                Ok(())
            };
            let (sample, ack) = drain_with_result_ack(drain, confirm, &sample_cancel).await;
            if let Err(error) = ack {
                ctx.sampler.cancel(&request_id);
                if cancel.is_cancelled() {
                    return TurnOutcome::Cancelled;
                }
                request_failure!(error);
            }
            if cancel.is_cancelled() && !matches!(&sample, SampleOut::Cancelled { .. }) {
                return TurnOutcome::Cancelled;
            }
            sample
        } else {
            drain.await
        };
        if let Some(cut) = &submitted_cut {
            let included = background.reminder.take();
            background
                .turn
                .submitted(background.sample, included.as_ref().map(|r| &r.id), cut);
        }
        let at_limit = ctx.max_turns.is_some_and(|limit| loop_turn_count >= limit);
        let (mut response, delivery, clean_stop) = match sample {
            SampleOut::Response {
                response,
                delivery,
                clean_stop,
            } => (response, delivery, clean_stop),
            SampleOut::Cancelled {
                partial,
                opened_text,
            } => {
                if record_policy.should_record_aborted()
                    && !ctx.events.budget_failed()
                    && !partial.text.trim().is_empty()
                {
                    if let Err(error) =
                        persist_cancelled_sample(&ctx, sample_anchor, partial, opened_text).await
                    {
                        return persistence_outcome(&ctx.events, error);
                    }
                    *needs_abort_marker = false;
                    ctx.context_state.confirm(sample_projection, false);
                }
                return TurnOutcome::Cancelled;
            }
            SampleOut::Outcome(outcome) => {
                if let Some(d) = stream_dispatcher.take() {
                    d.abort_discard().await;
                }
                if checking && matches!(outcome, TurnOutcome::Completed { .. } | TurnOutcome::Empty)
                {
                    boundary = Boundary {
                        candidate: outcome,
                        channel: ReportChannel::Fallback,
                        batch: false,
                        hard_stop: at_limit.then_some(Stop::MaxTurns),
                    };
                    continue;
                }
                return outcome;
            }
            SampleOut::Error(error) => {
                ctx.events
                    .turn_stop_log()
                    .observe(target.generation, Evidence::from_error(&error));
                if let Some(d) = stream_dispatcher.take() {
                    d.abort_discard().await;
                }
                if matches!(error, SamplingError::ProviderRefusal { .. }) {
                    ctx.events
                        .set_stop_cause(super::events::StopCause::ProviderRefusal);
                    if let Err(exclude_error) = super::file_read_history::exclude_file_read_turn(
                        &ctx,
                        &target.prompt_id,
                        &prior_file_reads,
                    )
                    .await
                    {
                        return persistence_outcome(&ctx.events, exclude_error);
                    }
                    return TurnOutcome::Error {
                        message: error.to_string(),
                    };
                }
                if matches!(error, SamplingError::BudgetExceeded { .. }) {
                    fail_content_budget(&ctx, &compact_cancel);
                    stop_with!(
                        TurnOutcome::Error {
                            message: error.to_string()
                        },
                        Stop::ContextLimit
                    );
                }
                if error.is_context_overflow_hint()
                    && turn.allow(
                        CompactTrigger::Hard,
                        ctx.compact.load_for(window),
                        estimated_input_tokens,
                    )
                {
                    if cancel.is_cancelled() {
                        return TurnOutcome::Cancelled;
                    }
                    match try_hard_compact(
                        &ctx,
                        &compact_cancel,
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
                        HardCompactAction::Continue => {
                            last_paused_text = None;
                            continue;
                        }
                        HardCompactAction::Return(outcome) => {
                            stop_with!(outcome, Stop::ContextLimit)
                        }
                        HardCompactAction::FallThrough => {
                            if cancel.is_cancelled() {
                                return TurnOutcome::Cancelled;
                            }
                            stop_with!(
                                bound_sample_error(&ctx, &binding, error).into_outcome(),
                                Stop::ContextLimit
                            );
                        }
                    }
                }
                if error.is_context_overflow_hint() {
                    stop_with!(
                        bound_sample_error(&ctx, &binding, error).into_outcome(),
                        Stop::ContextLimit
                    );
                }
                return bound_sample_error(&ctx, &binding, error).into_outcome();
            }
        };
        drop(_current);

        repair_assistant_tool_arguments(&mut response.items);
        let tool_calls = response.tool_calls();
        let stop_reason = response.stop_reason;
        // Partial text is useful only as a fallback while waiting for a
        // continuation. A veto requires a new final answer.
        let (answer_text, unclassified) = if background.turn.vetoed.is_none()
            && matches!(
                stop_reason,
                Some(StopReason::PauseTurn | StopReason::MaxTokens | StopReason::ProviderRefusal)
            ) {
            (response.answer_text(), false)
        } else {
            match response.assistant_answer() {
                Some(protocol::AssistantAnswer::Final(text)) => (text, false),
                // Preserve a clean stop from a provider with an unfamiliar
                // phase, without treating it as a verified background report.
                Some(protocol::AssistantAnswer::Unclassified(text))
                    if clean_stop && background.turn.vetoed.is_none() =>
                {
                    (text, true)
                }
                _ => (String::new(), false),
            }
        };
        background.streamed_draft = interactive
            && tool_calls.is_empty()
            && matches!(delivery, AssistantDelivery::Stream { .. });
        // Plain text is the common final channel of the current adapters. A
        // complete object is mandatory only for an explicitly offered cut.
        // Decide before publishing any final row or carrying text into history.
        if interactive
            && tool_calls.is_empty()
            && stop_reason != Some(StopReason::ProviderRefusal)
            && (!background.turn.offered.is_empty() || !worker_cut(&ctx).actions.is_empty())
        {
            checking = true;
            if let Some(d) = stream_dispatcher.take() {
                d.abort_discard().await;
            }
            let trial = Boundary {
                candidate: TurnOutcome::Completed {
                    final_text: answer_text,
                },
                channel: if clean_stop && !unclassified {
                    ReportChannel::Final
                } else {
                    ReportChannel::Fallback
                },
                batch: false,
                hard_stop: None,
            };
            match background
                .check_background_boundary(
                    &ctx,
                    &cancel,
                    trial,
                    loop_turn_count,
                    &mut identical_tool_calls,
                    &mut directives,
                )
                .await
            {
                Ok(_) => {
                    loop_turn_count += 1;
                    last_paused_text = None;
                    boundary = Boundary::continuing();
                    continue;
                }
                Err(TurnOutcome::Completed { final_text }) => {
                    response.items = vec![ConversationItem::assistant(final_text.clone(), vec![])];
                    if let Err(err) = persist_sample_response(
                        &ctx,
                        sample_anchor,
                        None,
                        response,
                        &cache_trace,
                        &request_id,
                        AssistantDelivery::TerminalRows,
                        Some(&target.prompt_id),
                    )
                    .await
                    {
                        return persistence_outcome(&ctx.events, err);
                    }
                    ctx.context_state.confirm(sample_projection, false);
                    if !ctx.events.is_reliable() {
                        let _ = ctx.events.send(SessionEvent::TextDelta {
                            text: final_text.clone(),
                        });
                    }
                    return TurnOutcome::Completed { final_text };
                }
                Err(outcome) => return outcome,
            }
        }
        let has_visible_answer = !answer_text.trim().is_empty();
        let non_final_only = !has_visible_answer
            && response.items.iter().any(|item| {
                matches!(item, ConversationItem::Assistant(a) if !a.content.trim().is_empty())
            });
        // A confirmed stop with a usable answer needs no replacement
        // sample. Keep the normal completion and safe-point checks below.
        let toolless_stop = clean_stop && tool_calls.is_empty();
        let finished_answer = toolless_stop && has_visible_answer;
        let finish_limit = if at_limit {
            Some(Stop::MaxTurns)
        } else if stop_reason == Some(StopReason::ModelContextWindowExceeded) {
            Some(Stop::ContextLimit)
        } else {
            None
        };
        if tool_calls.is_empty() {
            ctx.events
                .turn_stop_log()
                .observe(target.generation, Evidence::from_response(stop_reason));
        }
        // A refusal without calls is terminal regardless of the background
        // policy. Never recover it as an overflow or return a paused draft.
        let refused = stop_reason == Some(StopReason::ProviderRefusal);
        if refused {
            last_paused_text = None;
            ctx.events
                .set_stop_cause(super::events::StopCause::ProviderRefusal);
            if let Err(error) = super::file_read_history::exclude_file_read_turn(
                &ctx,
                &target.prompt_id,
                &prior_file_reads,
            )
            .await
            {
                request_failure!(error);
            }
        } else if stop_reason == Some(StopReason::MaxTokens) && tool_calls.is_empty() {
            ctx.events
                .set_stop_cause(super::events::StopCause::TokenLimit);
        }
        if let Err(error) = validate_provider_state_limits(&response.items) {
            if let Some(d) = stream_dispatcher.take() {
                d.abort_discard().await;
            }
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
        let pause_turn_capped = stop_reason == Some(StopReason::PauseTurn)
            && (paused_turn_continuations >= MAX_PAUSED_TURN_CONTINUATIONS
                || total_paused_turn_continuations >= MAX_TOTAL_PAUSED_TURN_CONTINUATIONS);
        if !pause_turn_capped && !refused {
            if let Some(input) = window.and_then(|w| reported_overflow_input(&response, w)) {
                if turn.allow(CompactTrigger::Hard, ctx.compact.load_for(window), input) {
                    if let Some(d) = stream_dispatcher.take() {
                        d.abort_discard().await;
                    }
                    if cancel.is_cancelled() {
                        return TurnOutcome::Cancelled;
                    }
                    match try_hard_compact(
                        &ctx,
                        &compact_cancel,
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
                        HardCompactAction::Continue => {
                            last_paused_text = None;
                            continue;
                        }
                        HardCompactAction::Return(outcome) => {
                            stop_with!(outcome, Stop::ContextLimit)
                        }
                        HardCompactAction::FallThrough => {
                            if cancel.is_cancelled() {
                                return TurnOutcome::Cancelled;
                            }
                        }
                    }
                }
            }
        }
        // Judge completion from items only: an empty CC stream (items=[]) is Empty,
        // while a response containing only Reasoning items is Completed.
        // Do not also check final_text.is_empty(), which would misclassify an empty Assistant.
        if response.items.is_empty() {
            if let Some(d) = stream_dispatcher.take() {
                d.abort_discard().await;
            }
            if checking && refused {
                boundary = Boundary::refusal(TurnOutcome::Empty);
                continue;
            }
            if checking
                && (stop_reason != Some(StopReason::PauseTurn) || pause_turn_capped || at_limit)
            {
                if pause_turn_capped {
                    emit_pause_turn_cap_notice(&ctx);
                }
                boundary = Boundary {
                    candidate: empty_or_last_paused(&last_paused_text),
                    channel: ReportChannel::Fallback,
                    batch: false,
                    hard_stop: finish_limit,
                };
                continue;
            }
            if stop_reason == Some(StopReason::PauseTurn) && !pause_turn_capped {
                if ctx.max_turns.is_some_and(|limit| loop_turn_count >= limit) {
                    return empty_or_last_paused(&last_paused_text);
                }
                paused_turn_continuations += 1;
                total_paused_turn_continuations += 1;
                loop_turn_count += 1;
                continue;
            }
            if ctx.max_turns.is_some_and(|limit| loop_turn_count >= limit) {
                if pause_turn_capped {
                    emit_pause_turn_cap_notice(&ctx);
                }
                return empty_or_last_paused(&last_paused_text);
            }
            match inject_at_safe_point(
                &ctx,
                &target,
                &cancel,
                &mut identical_tool_calls,
                &mut directives,
                true,
            )
            .await
            {
                Ok(injection) if injection.any() => {
                    if injection.user_steer {
                        paused_turn_continuations = 0;
                        last_paused_text = None;
                    }
                    loop_turn_count += 1;
                    continue;
                }
                Ok(_) => {
                    if pause_turn_capped {
                        emit_pause_turn_cap_notice(&ctx);
                    }
                    return empty_or_last_paused(&last_paused_text);
                }
                Err(outcome) => return outcome,
            }
        }
        let parent_history_len = sample_anchor.item_count as usize;
        let complete = !refused
            && response
                .usage
                .as_ref()
                .is_some_and(|u| u.completeness == protocol::UsageCompleteness::Complete);
        if attachment_row.is_some() {
            // A concurrent history snapshot must not pair the new ledger with
            // the previous shared anchor while we await the commit.
            ctx.context_state.confirm(sample_projection.clone(), false);
        }
        if let Some(dispatcher) = &stream_dispatcher {
            dispatcher.resolve_approval_ids(&tool_calls);
        }
        // Request-only attachments and restored reports are not stable
        // history. Their usage must not force compaction after they go away.
        // The next sample after a tool batch can be in this loop or after a
        // restart. Either way, never resubmit a known oversized prefix with
        // another result appended. Generating tool arguments alone is not proof.
        let tool_sample = !tool_calls.is_empty()
            && matches!(
                stop_reason,
                None | Some(StopReason::ToolCalls | StopReason::Stop)
            );
        let deferred_overflow = match (window, response.usage.as_ref()) {
            (Some(window), Some(usage))
                if attachment_row.is_none()
                    && !restored_reports
                    && (toolless_stop
                        || (tool_sample
                            && usage.measured_input().is_some_and(|n| {
                                n > window
                                    && usage
                                        .authoritative_context_total()
                                        .is_some_and(|total| n <= total)
                            }))) =>
            {
                chat::usage::DeferredOverflow::from_sample(
                    &sample_projection.scope,
                    sample_projection.images,
                    sample_anchor.history_epoch,
                    &step_surface.effective_system_prompt,
                    &step_surface.tool_specs,
                    window,
                    usage,
                )
            }
            _ => None,
        };
        let committed_batch = match persist_sample_response(
            &ctx,
            sample_anchor,
            deferred_overflow,
            response,
            &cache_trace,
            &request_id,
            delivery,
            background
                .turn
                .vetoed
                .is_none()
                .then_some(target.prompt_id.as_str()),
        )
        .await
        {
            Ok(batch) => {
                attachment_anchor = if attachment_row.is_some() {
                    complete.then_some(sample_projection)
                } else {
                    ctx.context_state.confirm(sample_projection, complete);
                    None
                };
                batch
            }
            Err(error) => {
                if let Some(d) = stream_dispatcher.take() {
                    d.abort_discard().await;
                }
                request_failure!(error);
            }
        };
        if tool_calls.is_empty() {
            if let Some(d) = stream_dispatcher.take() {
                d.abort_discard().await;
            }
            if stop_reason == Some(StopReason::PauseTurn)
                && !pause_turn_capped
                && ctx.max_turns.is_none_or(|limit| loop_turn_count < limit)
            {
                if has_visible_answer {
                    last_paused_text = Some(answer_text);
                }
                paused_turn_continuations += 1;
                total_paused_turn_continuations += 1;
                loop_turn_count += 1;
                continue;
            }
            let terminal_outcome = |last_paused: &Option<String>| {
                if has_visible_answer {
                    TurnOutcome::Completed {
                        final_text: answer_text.clone(),
                    }
                } else if let Some(text) = last_paused {
                    TurnOutcome::Completed {
                        final_text: text.clone(),
                    }
                } else if non_final_only || pause_turn_capped {
                    TurnOutcome::Empty
                } else {
                    TurnOutcome::Completed {
                        final_text: String::new(),
                    }
                }
            };
            if checking && refused {
                boundary = Boundary::refusal(terminal_outcome(&None));
                continue;
            }
            if !finished_answer && !refused && stop_reason != Some(StopReason::PauseTurn) {
                let post_revision = ctx.context_state.revision();
                let chat_request = match ctx
                    .chat
                    .build_request_with_extension_context_budget(
                        exec.request_tools(&ctx),
                        binding.scope().clone(),
                        exec.extension_context.clone(),
                        ctx.events.budget(),
                    )
                    .await
                {
                    Ok(chat_request) => chat_request,
                    Err(error) => request_failure!(error),
                };
                let mut req = match chat_request.request.into_builder() {
                    Ok(req) => req,
                    Err(_) => {
                        request_failure!(ChatError::ContentBudgetExceeded)
                    }
                };
                let post_attachment_row = match append_attachments(&mut req) {
                    Ok(row) => row,
                    Err(_) => {
                        request_failure!(ChatError::ContentBudgetExceeded)
                    }
                };
                let (req, _) = filter_request_images!(req);
                let token_estimate = estimate_request_token_budget(&req);
                let post_projection = Projection {
                    scope: binding.scope().clone(),
                    images: ctx.accepts_images,
                    revision: post_revision,
                };
                let valid = turn_usage_matches(
                    &ctx.context_state,
                    &post_projection,
                    attachment_anchor.as_ref(),
                    post_attachment_row.is_some(),
                );
                let occ = super::context::occupancy(
                    &chat_request.ledger,
                    valid,
                    ctx.accepts_images,
                    token_estimate,
                );
                // A confirmed stop can still be only a draft. In that case
                // consume the matching overflow immediately, even on text-only
                // routes where arbitrary historical image usage is ignored.
                let measured_overflow = window.and_then(|w| {
                    chat_request.ledger.deferred_overflow_tokens(
                        binding.scope(),
                        ctx.accepts_images,
                        chat_request.anchor.history_epoch,
                        w,
                    )
                });
                let occupancy = occ.decision.max(measured_overflow.unwrap_or_default());
                let has_compaction_continuation = request_has_compaction_continuation(&req.items);
                let over_window = measured_overflow.is_some()
                    || window.is_some_and(|w| {
                        if ctx.accepts_images {
                            occ.used > w
                        } else {
                            occupancy > w
                        }
                    });
                if over_window
                    && turn.allow(
                        CompactTrigger::Hard,
                        ctx.compact.load_for(window),
                        occupancy,
                    )
                {
                    if cancel.is_cancelled() {
                        return TurnOutcome::Cancelled;
                    }
                    match try_hard_compact(
                        &ctx,
                        &compact_cancel,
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
                        HardCompactAction::Continue => {
                            if cancel.is_cancelled() {
                                return TurnOutcome::Cancelled;
                            }
                            let fallback = terminal_outcome(&last_paused_text);
                            last_paused_text = None;
                            if ctx.max_turns.is_some_and(|limit| loop_turn_count >= limit) {
                                if checking {
                                    boundary = Boundary {
                                        candidate: fallback,
                                        channel: if has_visible_answer {
                                            ReportChannel::Final
                                        } else {
                                            ReportChannel::Fallback
                                        },
                                        batch: false,
                                        hard_stop: Some(Stop::MaxTurns),
                                    };
                                    continue;
                                }
                                return fallback;
                            }
                            loop_turn_count += 1;
                            continue;
                        }
                        HardCompactAction::Return(outcome) => {
                            stop_with!(outcome, Stop::ContextLimit)
                        }
                        HardCompactAction::FallThrough => {
                            if cancel.is_cancelled() {
                                return TurnOutcome::Cancelled;
                            }
                        }
                    }
                }
            }
            let capped_without_answer =
                pause_turn_capped && !has_visible_answer && last_paused_text.is_none();
            if !refused
                && !capped_without_answer
                && !non_final_only
                && !cancel.is_cancelled()
                && is_root_primary_session(&ctx)
            {
                ctx.sampler.note_primary_success(binding.attempt());
            }
            if checking {
                if pause_turn_capped {
                    emit_pause_turn_cap_notice(&ctx);
                }
                boundary = Boundary {
                    candidate: terminal_outcome(&last_paused_text),
                    channel: if has_visible_answer
                        && !unclassified
                        && stop_reason != Some(StopReason::PauseTurn)
                    {
                        ReportChannel::Final
                    } else {
                        ReportChannel::Fallback
                    },
                    batch: false,
                    hard_stop: finish_limit,
                };
                continue;
            }
            if ctx.max_turns.is_some_and(|limit| loop_turn_count >= limit) {
                if pause_turn_capped {
                    emit_pause_turn_cap_notice(&ctx);
                }
                return terminal_outcome(&last_paused_text);
            }
            match inject_at_safe_point(
                &ctx,
                &target,
                &cancel,
                &mut identical_tool_calls,
                &mut directives,
                true,
            )
            .await
            {
                Ok(injection) if injection.any() => {
                    if injection.user_steer {
                        paused_turn_continuations = 0;
                        last_paused_text = None;
                    }
                    loop_turn_count += 1;
                    continue;
                }
                Ok(_) => {
                    if pause_turn_capped {
                        emit_pause_turn_cap_notice(&ctx);
                    }
                    return terminal_outcome(&last_paused_text);
                }
                Err(outcome) => return outcome,
            }
        }

        if !refused && !cancel.is_cancelled() && is_root_primary_session(&ctx) {
            ctx.sampler.note_primary_success(binding.attempt());
        }

        last_paused_text = None;

        let step_tool_name = effective_step_tool_name(&tool_calls);
        let is_true_noop = is_true_noop_step(&tool_calls);
        identical_tool_calls.observe(&step_signature(&tool_calls), &step_tool_name, is_true_noop);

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
                        fail_content_budget(&ctx, &compact_cancel);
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
                    fail_content_budget(&ctx, &compact_cancel);
                    return TurnOutcome::Error {
                        message: "content budget exceeded".into(),
                    };
                }
            }
        } else {
            None
        };

        let reliable_batch = committed_batch
            .as_ref()
            .filter(|_| ctx.events.is_reliable());
        let bind_turn_id = active_turn_id(&ctx);
        let mut consumed_ordered: Vec<(String, crate::subagents::TakenOrderedDirective)> =
            Vec::new();
        if stop_reason != Some(StopReason::MaxTokens) {
            if let Ok(mut slot) = ctx.request_surfaces.lock() {
                use super::tool_calls::DelegationCall;
                let reviewed = ctx.bridge.reviewed_declarations();
                let mut prohibited = directives.prohibited.clone();
                prohibited.extend(&slot.inherited_prohibitions);
                for (index, call) in tool_calls.iter().enumerate() {
                    let Some(delegation) =
                        super::tool_calls::delegation_call(call, &exec.tools, reviewed)
                    else {
                        continue;
                    };
                    // Reliable dispatch passes the reserved display ID to ToolContext.
                    // Native dispatch uses the provider ID, including for early calls.
                    let execution_call_id = if let Some(batch) = reliable_batch {
                        let Some(display_id) = batch
                            .entries
                            .get(index)
                            .filter(|entry| entry.selected && entry.provider_call_id == call.id)
                            .and_then(|entry| entry.display_id.as_deref())
                        else {
                            continue;
                        };
                        display_id
                    } else {
                        &call.id
                    };
                    let (requested, ordered) = match delegation {
                        DelegationCall::Spawn(role) => directives.take_for_role_tracked(&role),
                        DelegationCall::Send if prohibited.is_empty() => continue,
                        DelegationCall::Send => (None, None),
                    };
                    if let Some(taken) = ordered {
                        consumed_ordered.push((execution_call_id.to_owned(), taken));
                    }
                    slot.record_in_batch(
                        batch_id,
                        bind_turn_id.clone(),
                        execution_call_id,
                        super::CapturedRequestContext {
                            cache_policy: binding.fork_policy(),
                            spawn_models: Arc::new(
                                exec.spawn_models.with_request(requested, &prohibited),
                            ),
                            surface: Arc::clone(&step_surface),
                            role_catalog: Arc::clone(&step_role_catalog),
                            parent_history_len,
                        },
                    );
                }
            }
        }

        let batch = if let Some(reliable_batch) = reliable_batch {
            if let Some(d) = stream_dispatcher.take() {
                d.abort_discard().await;
            }
            if stop_reason == Some(StopReason::MaxTokens) {
                super::tool_calls::ToolBatchExecution::from_batch(
                    fail_truncated_tool_calls_with_batch(
                        tool_calls,
                        Some(reliable_batch),
                        &ctx,
                        &exec.tools,
                        &cancel,
                    )
                    .await,
                    false,
                )
            } else {
                execute_batch_with_reads(
                    tool_calls,
                    Some(reliable_batch),
                    &ctx,
                    &cancel,
                    &exec.tools,
                    reads.clone(),
                )
                .await
            }
        } else if stop_reason == Some(StopReason::MaxTokens) {
            let early_prepared_ids = match stream_dispatcher.take() {
                Some(d) => d.abort_truncated(&tool_calls).await,
                None => std::collections::HashMap::new(),
            };
            super::tool_calls::ToolBatchExecution::from_batch(
                fail_truncated_tool_calls_with_prepared(
                    tool_calls,
                    &ctx,
                    &exec.tools,
                    &cancel,
                    &early_prepared_ids,
                )
                .await,
                false,
            )
        } else {
            let dispatcher = stream_dispatcher.take().unwrap_or_else(|| {
                StreamToolDispatcher::with_reads(&ctx, &cancel, &exec.tools, reads.clone())
            });
            dispatcher
                .finish_native_batch(tool_calls, committed_batch.as_ref())
                .await
        };
        drop(surface_batch_guard);
        match batch {
            super::tool_calls::ToolBatchExecution {
                batch: ToolBatch::Continue,
                any_succeeded,
                succeeded_call_ids,
                task_observations,
                stalls: new_stalls,
            } => {
                stalls.tools.extend(new_stalls);
                // Terminal results are already persisted. Release the batch before
                // awaiting output delivery. Wait results never trigger a veto.
                drop(task_observations);
                for (call_id, taken) in consumed_ordered.into_iter().rev() {
                    if !succeeded_call_ids.contains(&call_id) {
                        directives.restore_ordered(taken);
                    }
                }
                if any_succeeded {
                    paused_turn_continuations = 0;
                }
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
                if checking {
                    if let Some(limit) = ctx.max_turns.filter(|_| at_limit) {
                        boundary.candidate = TurnOutcome::MaxTurnsReached { limit };
                        boundary.hard_stop = Some(Stop::MaxTurns);
                        continue;
                    }
                }
                // The background checker closes a refused batch after applying
                // its request limit. Automatic wake keeps the normal tool
                // continuation, with the refused turn excluded from context.
                if refused && (ctx.finish_policy.blocks() || !worker_cut(&ctx).actions.is_empty()) {
                    boundary = Boundary::refusal(TurnOutcome::Empty);
                    continue;
                }
                let next_turn = loop_turn_count + 1;
                if let Some(limit) = ctx.max_turns {
                    if next_turn > limit {
                        return TurnOutcome::MaxTurnsReached { limit };
                    }
                }
                loop_turn_count = next_turn;
            }
            super::tool_calls::ToolBatchExecution {
                batch: ToolBatch::Stop(outcome),
                ..
            } => {
                if let Some(outcome) = budget_turn_outcome(&ctx.events) {
                    return outcome;
                }
                if checking && matches!(outcome, TurnOutcome::Completed { .. } | TurnOutcome::Empty)
                {
                    boundary = Boundary {
                        candidate: outcome,
                        channel: ReportChannel::Fallback,
                        batch: false,
                        hard_stop: at_limit.then_some(Stop::MaxTurns),
                    };
                    continue;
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
    ctx.cancel_active_requests(true);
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

pub(crate) type StreamDispatchCtx<'a> = (
    &'a TurnCtx,
    &'a TurnExecution,
    &'a BatchFileReads,
    &'a mut Option<StreamToolDispatcher>,
);

/// Bounded tail of one root sample. A new sample receives a distinct buffer.
#[derive(Debug, Default)]
pub struct RootSampleText {
    bytes: VecDeque<u8>,
}

impl RootSampleText {
    fn push(&mut self, text: &str) {
        // After dropping up to three leading UTF-8 continuation bytes we still
        // have more than the cap, so the common formatter can detect truncation.
        const KEEP: usize = tools::LIST_AGENTS_MAX_MESSAGE_BYTES + 4;
        let suffix = &text.as_bytes()[text.len().saturating_sub(KEEP)..];
        let discard = self.bytes.len().saturating_sub(KEEP - suffix.len());
        self.bytes.drain(..discard);
        self.bytes.extend(suffix);
    }

    pub(crate) fn last_message(&mut self) -> Option<(String, bool)> {
        let bytes = self.bytes.make_contiguous();
        let start = bytes.iter().position(|b| b & 0xc0 != 0x80)?;
        let text = std::str::from_utf8(&bytes[start..]).expect("tail of valid UTF-8 text");
        Some(tools::cap_list_agent_message_tail(text))
    }
}

#[derive(Default)]
pub(crate) struct MainSampleStreams<'a> {
    drain_cancel: bool,
    // Receipt is independent of permission to dispatch early. Reliable events
    // and result acknowledgements can both postpone dispatch until persistence.
    stop_binding: Option<(&'a TurnCtx, &'a tools::ToolSnapshot, &'a BatchFileReads)>,
    stream_dispatch: Option<StreamDispatchCtx<'a>>,
    root_text: Option<Arc<Mutex<RootSampleText>>>,
    buffer_final: bool,
    root_tasks: Option<&'a tools::TaskRegistry>,
}

async fn drain_with_result_ack<T>(
    drain: impl std::future::Future<Output = T>,
    confirm: impl std::future::Future<Output = chat::ChatResult<()>>,
    sample_cancel: &CancellationToken,
) -> (T, chat::ChatResult<()>) {
    let ack = async {
        let result = confirm.await;
        if result.is_err() {
            sample_cancel.cancel();
        }
        result
    };
    tokio::join!(drain, ack)
}

const MAX_PARTIAL_ASSISTANT_BYTES: usize = 256 * 1024;
const PARTIAL_TRUNCATED_SUFFIX: &str = "\n... [truncated]";

#[derive(Default)]
pub(crate) struct PartialSample {
    text: String,
    truncated: bool,
    reservation: Option<protocol::ContentReservation>,
}

enum TerminalDisplay {
    Append,
    Separate,
    AlreadyShown(usize),
}

impl PartialSample {
    /// A live display can span several assistant rows. Append only if the
    /// delivered bytes are an exact prefix. Some endpoints omit the earlier
    /// progress from a standalone final packet, so keep that message distinct.
    fn terminal_display<'a>(
        &self,
        response: &'a ConversationResponse,
    ) -> Option<(TerminalDisplay, impl Iterator<Item = &'a str>)> {
        if self.truncated {
            return None;
        }
        let mut seen = self.text.as_str();
        let mut bodies = response.items.iter().filter_map(|item| match item {
            ConversationItem::Assistant(a) if !a.content.is_empty() => Some(a.content.as_str()),
            _ => None,
        });
        while let Some(body) = bodies.next() {
            if let Some(rest) = seen.strip_prefix(body) {
                seen = rest;
                continue;
            }
            if response.items.iter().any(
                |item| matches!(item, ConversationItem::Assistant(a) if !a.tool_calls.is_empty()),
            ) {
                return None;
            }
            let answer = response.assistant_answer()?;
            let (target, text) = match body.strip_prefix(seen) {
                Some(tail) => (TerminalDisplay::Append, Some(tail)),
                None if matches!(answer, protocol::AssistantAnswer::Final(_))
                    && response
                        .items
                        .iter()
                        .filter(|i| matches!(i, ConversationItem::Assistant(_)))
                        .count()
                        == 1 =>
                {
                    match self.text.strip_suffix(body) {
                        Some(prefix) => (TerminalDisplay::AlreadyShown(prefix.len()), None),
                        None => (TerminalDisplay::Separate, Some(body)),
                    }
                }
                None => return None,
            };
            return Some((target, text.into_iter().chain(bodies)));
        }
        None
    }

    fn append(&mut self, events: &SessionEventSender, delta: &str) -> Result<(), ()> {
        if self.truncated || delta.is_empty() {
            return Ok(());
        }
        let limit = MAX_PARTIAL_ASSISTANT_BYTES - PARTIAL_TRUNCATED_SUFFIX.len();
        let mut end = (limit - self.text.len()).min(delta.len());
        while !delta.is_char_boundary(end) {
            end -= 1;
        }
        let truncated = end < delta.len();
        let required = self.text.len()
            + end
            + if truncated {
                PARTIAL_TRUNCATED_SUFFIX.len()
            } else {
                0
            };
        if required > self.text.capacity() {
            // Pay for geometric growth before allocating the independent copy.
            let capacity = required
                .max(self.text.capacity().saturating_mul(2))
                .min(MAX_PARTIAL_ASSISTANT_BYTES);
            if let Some(mut extra) = events.reserve_content(0, capacity - self.text.capacity())? {
                if let Some(current) = self.reservation.as_mut() {
                    current.merge_owned(&mut extra).map_err(|_| ())?;
                } else {
                    self.reservation = Some(extra);
                }
            }
            self.text.reserve_exact(capacity - self.text.len());
        }
        self.text.push_str(&delta[..end]);
        if truncated {
            self.text.push_str(PARTIAL_TRUNCATED_SUFFIX);
            self.truncated = true;
        }
        Ok(())
    }
}

pub(crate) async fn drain_sample(
    sampler: SamplerHandle,
    sampler_events: SharedSamplerEvents,
    events: &SessionEventSender,
    cancel: &CancellationToken,
    request_id: &str,
    main_streams: Option<MainSampleStreams<'_>>,
) -> SampleOut {
    // Drain events for this request until it completes, fails, is cancelled, or
    // the shared sampler event channel becomes unusable.
    let mut partial = main_streams.as_ref().map(|_| PartialSample::default());
    let MainSampleStreams {
        drain_cancel,
        stop_binding,
        mut stream_dispatch,
        root_text,
        mut buffer_final,
        root_tasks,
    } = main_streams.unwrap_or_default();
    let mut rx = sampler_events.lock().await;
    let mut pending_text: Option<HeldText> = None;
    let mut opened_text = false;
    let mut opened_thought = false;
    let drain_cancel = loop {
        tokio::select! {
            _ = cancel.cancelled() => break drain_cancel,
            event = rx.recv() => match event {
                Ok(event) => {
                    let reservation = sampler.take_delivered();
                    if sampling_request_id(&event) != request_id {
                        drop(reservation);
                        continue;
                    }
                    if let Some((ctx, tools, reads)) = stop_binding {
                        let bind = |call: &protocol::ToolCall| {
                            super::tool_calls::bind_stop_call(
                                ctx, reads, call, tools, ctx.bridge.reviewed_declarations(),
                            );
                        };
                        match &event {
                            SamplingEvent::ToolCallReady { call, .. } => bind(call),
                            SamplingEvent::Completed { response, .. } => {
                                // Some backends only report complete calls here.
                                // Repeated IDs and wrappers keep their first basis.
                                for item in &response.items {
                                    if let ConversationItem::Assistant(row) = item {
                                        row.tool_calls.iter().for_each(bind);
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    // The sampler may acknowledge cancellation before this task polls
                    // the token. Both paths must flush and return the same text.
                    if matches!(event, SamplingEvent::Error { error: SamplingError::Cancelled, .. }) {
                        break false;
                    }
                    if !buffer_final && root_tasks.is_some_and(|tasks| tasks.has_active_tasks()) {
                        buffer_final = true;
                        pending_text = None;
                        if opened_text {
                            let _ = events.send(SessionEvent::Notice { text: "Draft not submitted. Background tasks changed during this reply.".into() });
                        }
                    }
                    if buffer_final && matches!(event,SamplingEvent::TextDelta { .. }) {
                        // Never display or persist a prefix of a retention envelope.
                        drop(reservation);
                        continue;
                    }
                    if let SamplingEvent::TextDelta { text, .. } = &event {
                        if let Some(sample) = &mut partial {
                            if sample.append(events, text).is_err() {
                                events.note_budget_failure();
                                sampler.cancel(request_id);
                                cancel.cancel();
                                return SampleOut::Outcome(TurnOutcome::Error { message: "content budget exceeded".into() });
                            }
                        }
                        if let Some(capture) = &root_text {
                            capture.lock().unwrap_or_else(|p| p.into_inner()).push(text);
                        }
                        if events.is_reliable() {
                            // An empty delta can clear an open message (ACP v2).
                            // Keep it in the normal event stream.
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
                        // Native consumers receive each delta directly below.
                        opened_text |= !text.is_empty();
                    }
                    let mut stream_offset = 0;
                    let mut terminal_rows = false;
                    let mut clean_stop = false;
                    if let SamplingEvent::Completed { response, .. } = &event {
                        // Completed is the sampler's success boundary, including
                        // completion-only responses. Bare EOF and faults are
                        // errors. Keep the raw reason for tracing and TURN_STOP.
                        clean_stop = response.stop_reason == Some(StopReason::Stop)
                            || (response.stop_reason.is_none()
                                && response.items.iter().any(|item| {
                                    matches!(item, ConversationItem::Assistant(a) if !a.content.trim().is_empty())
                                }));
                        let supplement = partial.as_ref()
                            .filter(|_| !buffer_final && clean_stop && !cancel.is_cancelled())
                            .and_then(|sample| sample.terminal_display(response));
                        if let Some((target, suffix)) = supplement {
                            match target {
                                TerminalDisplay::Append => {}
                                TerminalDisplay::AlreadyShown(offset) => stream_offset = offset,
                                TerminalDisplay::Separate => {
                                    if let Some(out) = flush_text(
                                        events, &sampler, cancel, request_id, &mut pending_text, &mut opened_text,
                                    ) {
                                        return out;
                                    }
                                    opened_text = false;
                                }
                            }
                            // With no live stream, a multiphase completion has
                            // separate, unambiguous native message boundaries.
                            // Publish those rows with their own IDs at commit.
                            terminal_rows = !opened_text
                                && pending_text.as_ref().is_none_or(|held| held.text.is_empty())
                                && events.is_reliable()
                                && response.items.iter().filter(|item| {
                                    matches!(item, ConversationItem::Assistant(_))
                                }).nth(1).is_some();
                            if terminal_rows {
                                // An unflushed empty prefix has no display to clear.
                                pending_text = None;
                            }
                            for text in suffix {
                                if !terminal_rows {
                                    if let Some(out) = append_pending_text(
                                        events, &sampler, cancel, request_id, &mut pending_text, text, None,
                                    ) {
                                        return out;
                                    }
                                }
                                if let Some(capture) = &root_text {
                                    capture.lock().unwrap_or_else(|p| p.into_inner()).push(text);
                                }
                            }
                        }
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
                    match &event {
                        SamplingEvent::ToolCallReady { call, .. } => {
                            if let Some((
                                ctx,
                                exec,
                                reads,
                                ref mut dispatcher,
                            )) = stream_dispatch
                            {
                                // Only file reads can dispatch early. Spawn bindings
                                // are assigned once, in the final response's call order.
                                let d = dispatcher.get_or_insert_with(|| {
                                    StreamToolDispatcher::with_reads(
                                        ctx,
                                        cancel,
                                        &exec.tools,
                                        reads.clone(),
                                    )
                                });
                                d.push(call.clone());
                            }
                        }
                        SamplingEvent::Retrying { .. } => {
                            if let Some(sample) = &mut partial {
                                *sample = PartialSample::default();
                            }
                            if let Some(capture) = &root_text {
                                *capture.lock().unwrap_or_else(|p| p.into_inner()) = RootSampleText::default();
                            }
                            if let Some((_, _, _, ref mut dispatcher)) = stream_dispatch {
                                if let Some(d) = dispatcher.take() {
                                    d.abort_discard().await;
                                }
                            }
                        }
                        _ => {}
                    }
                    let delivery = if terminal_rows || buffer_final {
                        AssistantDelivery::TerminalRows
                    } else if opened_text {
                        AssistantDelivery::Stream { byte_offset: stream_offset }
                    } else {
                        AssistantDelivery::Unopened
                    };
                    if let Some(out) =
                        handle_sample_event(event, request_id, events, &sampler, cancel, delivery, clean_stop)
                    {
                        drop(reservation);
                        return out;
                    }
                    drop(reservation);
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    sampler.release_lagged(skipped);
                    if let Some((_, _, _, ref mut dispatcher)) = stream_dispatch {
                        if let Some(d) = dispatcher.take() {
                            d.abort_discard().await;
                        }
                    }
                    return sample_error(events, SamplingError::Lagged, "", true);
                }
                Err(broadcast::error::RecvError::Closed) => {
                    if let Some((_, _, _, ref mut dispatcher)) = stream_dispatch {
                        if let Some(d) = dispatcher.take() {
                            d.abort_discard().await;
                        }
                    }
                    let message = String::from("sampler event channel closed");
                    let _ = events.send(SessionEvent::Error {
                        message: message.clone(),
                    });
                    return SampleOut::Outcome(TurnOutcome::Error { message });
                }
            }
        }
    };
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
    // Send after submit even if the actor's best-effort cancel raced registration.
    sampler.cancel(request_id);
    if drain_cancel {
        // A cancelled producer can still enqueue its terminal event.
        // Finish this FIFO before a later request acquires the receiver.
        let _ = tokio::time::timeout(std::time::Duration::from_millis(250), async {
            loop {
                match rx.recv().await {
                    Ok(event) => {
                        drop(sampler.take_delivered());
                        if sampling_request_id(&event) == request_id
                            && matches!(
                                event,
                                SamplingEvent::Completed { .. } | SamplingEvent::Error { .. }
                            )
                        {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => sampler.release_lagged(n),
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        })
        .await;
    }
    drop(rx);
    if let Some((_, _, _, dispatcher)) = stream_dispatch {
        if let Some(d) = dispatcher.take() {
            d.abort_discard().await;
        }
    }
    match partial {
        Some(partial) => SampleOut::Cancelled {
            partial,
            opened_text,
        },
        None => SampleOut::Outcome(TurnOutcome::Cancelled),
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
    if !*opened_text {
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
            *opened_text = true;
        }
        if events.budget_failed() {
            sampler.cancel(request_id);
            cancel.cancel();
            return Some(SampleOut::Outcome(TurnOutcome::Error {
                message: "content budget exceeded".into(),
            }));
        }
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
    delivery: AssistantDelivery,
    clean_stop: bool,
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
        SamplingEvent::ReasoningStarted { .. } => deliver_session(
            events,
            sampler,
            cancel,
            request_id,
            SessionEvent::ReasoningStarted,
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
        SamplingEvent::ReasoningFinished { duration_ms, .. } => deliver_session(
            events,
            sampler,
            cancel,
            request_id,
            SessionEvent::ReasoningFinished { duration_ms },
            Vec::new(),
        ),
        SamplingEvent::Completed { response, .. } => Some(SampleOut::Response {
            response,
            delivery,
            clean_stop,
        }),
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
        SamplingEvent::Retrying {
            request_id: event_request_id,
            attempt,
            max_retries,
            delay,
            reason,
        } => deliver_session(
            events,
            sampler,
            cancel,
            request_id,
            SessionEvent::Retrying {
                request_id: event_request_id,
                attempt,
                max_retries,
                delay,
                reason,
            },
            Vec::new(),
        ),
        SamplingEvent::RetryAttemptStarted {
            request_id: event_request_id,
            attempt,
        } => deliver_session(
            events,
            sampler,
            cancel,
            request_id,
            SessionEvent::RetryAttemptStarted {
                request_id: event_request_id,
                attempt,
            },
            Vec::new(),
        ),
        SamplingEvent::ToolCallReady { .. } => None,
    }
}

/// `input_tokens` already includes cache reads. Adding `cached_input_tokens`
/// would count those tokens twice.
pub(super) fn reported_overflow_input(response: &ConversationResponse, window: u64) -> Option<u64> {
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

// SessionEvent::Error is for display. A child outcome also becomes the body of
// a TurnResult delivered to its parent model, so it must retain the sampler text.
fn bound_sample_error(
    ctx: &TurnCtx,
    binding: &super::prompt_cache::SampleBinding<'_>,
    error: SamplingError,
) -> SampleOut {
    let child = ctx
        .event_correlation
        .as_ref()
        .is_some_and(|c| c.parent_session_id.is_some())
        || ctx
            .caller_taint
            .as_ref()
            .is_some_and(|caller| !caller.is_root());
    let provider = binding.diagnostic_provider(&ctx.route_name);
    sample_error(&ctx.events, error, provider, child)
}

pub(super) fn sampling_error_message(error: &SamplingError, route: &str) -> String {
    let provider = if route.is_empty() { "default" } else { route };
    match error {
        SamplingError::OutputBudget { .. } => format!("{error}. Shorten the prompt or start a new session."),
        _ if error.is_context_overflow_hint() => {
            "Model context window exceeded. Shorten the prompt or start a new session.".into()
        }
        SamplingError::Auth { status, .. } => {
            let hint = if provider == "default" {
                "Check TANDRIO_API_KEY and the top-level api_key in config.toml, then restart Tandrio."
            } else {
                "Check api_key in its [[providers]] entry in config.toml or the environment variable named by api_key_env, then restart Tandrio."
            };
            format!("Authentication rejected by provider '{provider}' ({status}). {hint}")
        }
        SamplingError::Api { status, .. } => {
            let hint = match status {
                400 | 422 => "Check api, the model ID and request limits in config.toml, then retry.",
                404 => "Check base_url, api and the model ID in config.toml.",
                413 => "Shorten the prompt or reduce the size of attached files.",
                429 => "Check your provider quota and retry after the rate limit resets.",
                500..=599 => "Retry later or select another provider.",
                _ => "Check the endpoint and model in config.toml before retrying.",
            };
            format!("Provider '{provider}' rejected the request (HTTP {status}). {hint}")
        }
        SamplingError::Transport { .. } => format!("Cannot reach provider '{provider}'. Check your connection and base_url in config.toml, then retry."),
        SamplingError::Stream { .. } => format!("Provider '{provider}' rejected or interrupted the response stream. Check the last response before retrying."),
        SamplingError::MaxTokensTruncation => format!("{error}. Ask for a shorter response or increase max_completion_tokens in config.toml."),
        SamplingError::Lagged => "Missed response events. Check the last response before retrying the prompt.".into(),
        _ => error.to_string(),
    }
}

fn sample_error(
    events: &SessionEventSender,
    error: SamplingError,
    route: &str,
    child: bool,
) -> SampleOut {
    if matches!(error, SamplingError::Cancelled) {
        if let Some(outcome) = budget_turn_outcome(events) {
            return SampleOut::Outcome(outcome);
        }
        return SampleOut::Outcome(TurnOutcome::Cancelled);
    }
    let display = sampling_error_message(&error, route);
    let message = if child {
        error.to_string()
    } else {
        display.clone()
    };
    let _ = events.send(SessionEvent::Error { message: display });
    SampleOut::Outcome(TurnOutcome::Error { message })
}

impl SampleOut {
    fn into_outcome(self) -> TurnOutcome {
        match self {
            Self::Outcome(outcome) => outcome,
            Self::Cancelled { .. } => TurnOutcome::Cancelled,
            Self::Error(error) => TurnOutcome::Error {
                message: error.to_string(),
            },
            Self::Response { .. } => TurnOutcome::Error {
                message: "unexpected sample response".to_string(),
            },
        }
    }
}

fn sampling_request_id(event: &SamplingEvent) -> &str {
    match event {
        SamplingEvent::StreamStarted { request_id }
        | SamplingEvent::TextDelta { request_id, .. }
        | SamplingEvent::ReasoningStarted { request_id }
        | SamplingEvent::ReasoningDelta { request_id, .. }
        | SamplingEvent::ReasoningFinished { request_id, .. }
        | SamplingEvent::ToolCallDelta { request_id, .. }
        | SamplingEvent::ToolCallReady { request_id, .. }
        | SamplingEvent::Retrying { request_id, .. }
        | SamplingEvent::RetryAttemptStarted { request_id, .. }
        | SamplingEvent::Completed { request_id, .. }
        | SamplingEvent::Error { request_id, .. } => request_id,
    }
}

struct FinishGuard {
    key: TurnKey,
    tx: mpsc::UnboundedSender<TurnFinished>,
    finished: bool,
}

impl FinishGuard {
    fn finish(
        mut self,
        outcome: TurnOutcome,
        worker_error: Option<String>,
        checkpoint_error: Option<String>,
    ) {
        let _ = self.tx.send(TurnFinished {
            key: self.key.clone(),
            worker_error,
            checkpoint_error,
            outcome,
        });
        self.finished = true;
    }
}

impl Drop for FinishGuard {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.tx.send(TurnFinished {
                key: self.key.clone(),
                worker_error: Some("turn completion supervisor exited".into()),
                checkpoint_error: None,
                outcome: TurnOutcome::Error {
                    message: "turn completion supervisor exited".into(),
                },
            });
        }
    }
}

struct CurrentTurnIdGuard {
    slot: Arc<Mutex<Option<String>>>,
    caller_taint: Option<Arc<crate::subagents::CallerTaintSession>>,
    turn_id: String,
}

impl CurrentTurnIdGuard {
    fn enter(ctx: &TurnCtx, turn_id: String, is_user_turn: bool) -> Self {
        // AgentWake drains its task after entering this guard. A later turn on
        // the same resident must not inherit a previous caller's prohibitions.
        ctx.request_surfaces
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .inherited_prohibitions = Default::default();
        if let Ok(mut guard) = ctx.current_turn_id.lock() {
            *guard = Some(turn_id.clone());
        }
        if let Some(taint) = &ctx.caller_taint {
            taint.note_turn_started(&turn_id, is_user_turn);
        }
        Self {
            slot: Arc::clone(&ctx.current_turn_id),
            caller_taint: ctx.caller_taint.clone(),
            turn_id,
        }
    }
}

impl Drop for CurrentTurnIdGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.slot.lock() {
            if guard.as_deref() == Some(self.turn_id.as_str()) {
                *guard = None;
            }
        }
        if let Some(taint) = &self.caller_taint {
            taint.note_turn_finished(&self.turn_id);
        }
    }
}

async fn chat_has_unsampled_tail(ctx: &TurnCtx) -> Result<bool, ChatError> {
    let items = ctx.chat.items().await?;
    Ok(items
        .iter()
        .rev()
        .find_map(|item| match item {
            ConversationItem::Assistant(_) | ConversationItem::TurnAborted(_) => Some(false),
            ConversationItem::User(_) if item.is_environment_context() => Some(false),
            ConversationItem::User(_)
            | ConversationItem::AgentMessage(_)
            | ConversationItem::ToolResult(_)
            | ConversationItem::BackgroundTaskNotice(_) => Some(true),
            ConversationItem::System(_)
            | ConversationItem::SystemReminder(_)
            | ConversationItem::Reasoning(_)
            | ConversationItem::BackendToolCall(_)
            | ConversationItem::SessionMeta(_)
            | ConversationItem::Route(_) => None,
        })
        .unwrap_or(false))
}

pub(crate) fn spawn_turn_supervisor(
    key: TurnKey,
    start_input: TurnStart,
    cancel: impl Into<TurnCancel>,
    finished_tx: mpsc::UnboundedSender<TurnFinished>,
    ctx: TurnCtx,
    start: oneshot::Receiver<()>,
    admitted_sampling: Option<TurnSampling>,
) -> (JoinHandle<()>, AbortHandle) {
    let TurnCancel {
        turn: cancel,
        compact: compact_cancel,
        record_policy,
    } = cancel.into();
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
    let tasks = ctx.bridge.tasks.clone();
    let worker_events = ctx.events.downgrade();
    let generation = key.generation;
    let guard = FinishGuard {
        key: key.clone(),
        tx: finished_tx,
        finished: false,
    };
    let worker_prompt_id = prompt_id.clone();
    let worker = tokio::spawn(async move {
        let _execution_permit = match &request {
            TurnRequest::AgentWake {
                execution_permit, ..
            } => execution_permit.clone(),
            _ => None,
        };
        let (active_turn_id, is_user_turn) = match &request {
            TurnRequest::AgentWake { turn_id, .. } => (turn_id.clone(), false),
            TurnRequest::BackgroundWake => (
                worker_prompt_id.clone(),
                ctx.caller_taint.as_ref().is_some_and(|t| t.is_root()),
            ),
            TurnRequest::Prompt { .. } | TurnRequest::Skill { .. } => {
                (worker_prompt_id.clone(), true)
            }
        };
        let _turn_id_guard = CurrentTurnIdGuard::enter(&ctx, active_turn_id, is_user_turn);

        // Client submissions can already be durable while preparation is waiting.
        // Keep cancellation finalization inside the turn guard and before rewind finalization.
        let is_prompt = matches!(
            request,
            TurnRequest::Prompt { .. } | TurnRequest::Skill { .. }
        );
        let mut needs_abort_marker = is_prompt && persisted_prompt_index.is_some();
        let outcome = async {
            if start.await.is_err() || cancel.is_cancelled() {
                return TurnOutcome::Cancelled;
            }
            let _turn_diff = ctx.changes.as_ref().and_then(|ledger| {
                ledger.begin_turn_diff(&ctx.executor_session_id, &_turn_id_guard.turn_id)
            });
            #[cfg(test)]
            if matches!(&request, TurnRequest::Prompt { text, .. } if text == "__panic__") {
                panic!("test panic");
            }
            if take_armed_turn_panic(&request) {
                panic!("armed turn panic");
            }
            match prepare_turn(&worker_prompt_id, &ctx, &cancel).await {
                PrepareOutcome::Ready => {}
                PrepareOutcome::Cancelled => return TurnOutcome::Cancelled,
                PrepareOutcome::Failed(message) => return TurnOutcome::Error { message },
            }
            let mention_input = request.mention_input();
            let input = match request {
                TurnRequest::Prompt {
                    text, image_spans, ..
                } => PreparedTurnInput {
                    persisted_prompt_index,
                    mention_input,
                    user_authored_text: (!image_spans.is_empty())
                        .then(|| protocol::text_without_image_spans(&text, &image_spans)),
                    content: text,
                    images: super::commands::image_refs_in_span_order(&image_spans),
                    skill_invocation: None,
                    is_background_wake: false,
                },
                TurnRequest::Skill {
                    name,
                    args,
                    original_input,
                    image_spans,
                    ..
                } => {
                    if persisted_prompt_index.is_some() {
                        PreparedTurnInput {
                            persisted_prompt_index,
                            mention_input,
                            content: String::new(),
                            user_authored_text: None,
                            images: super::commands::image_refs_in_span_order(&image_spans),
                            skill_invocation: None,
                            is_background_wake: false,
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
                                mention_input,
                                user_authored_text: (!image_spans.is_empty()).then(|| {
                                    protocol::text_without_image_spans(
                                        &original_input,
                                        &image_spans,
                                    )
                                }),
                                images: super::commands::image_refs_in_span_order(&image_spans),
                                is_background_wake: false,
                                ..input
                            },
                            Err(outcome) => return outcome,
                        }
                    }
                }
                TurnRequest::BackgroundWake => PreparedTurnInput {
                    persisted_prompt_index,
                    mention_input: None,
                    content: String::new(),
                    user_authored_text: None,
                    images: Vec::new(),
                    skill_invocation: None,
                    is_background_wake: true,
                },
                TurnRequest::AgentWake { turn_id, .. } => {
                    let Some(drainer) = ctx.inbox_drainer.as_ref() else {
                        return TurnOutcome::Error {
                            message: "agent inbox drainer is not configured".into(),
                        };
                    };
                    let drained = match drainer.drain_ready(false, false, &turn_id).await {
                        Ok(count) => count,
                        Err(message) => return TurnOutcome::Error { message },
                    };
                    if drainer.interrupt_requested(&turn_id) {
                        return TurnOutcome::Cancelled;
                    }
                    if drained == 0 {
                        match chat_has_unsampled_tail(&ctx).await {
                            Ok(true) => {}
                            Ok(false) => return TurnOutcome::Empty,
                            Err(error) => return persistence_outcome(&ctx.events, error),
                        }
                    }
                    super::actor::flush_turn_notices(&ctx).await;
                    PreparedTurnInput {
                        persisted_prompt_index: None,
                        mention_input: None,
                        content: String::new(),
                        user_authored_text: None,
                        images: Vec::new(),
                        skill_invocation: None,
                        is_background_wake: true,
                    }
                }
            };
            if cancel.is_cancelled() {
                return TurnOutcome::Cancelled;
            }
            let spawn_models = SpawnModels::for_session(&ctx);
            let spawn_before = ctx.bridge.tool_definitions();
            ctx.bridge.refresh_spawn_grades(spawn_models.has_grades());
            let snapshot = ctx.extensions.turn_snapshot(&ctx.bridge);
            if spawn_before != snapshot.tools.definitions() {
                ctx.context_state.invalidate();
            }
            let extension_context = if ctx.inherited_fork_surface.is_some() {
                String::new()
            } else {
                snapshot.extension_context
            };
            let exec = TurnExecution {
                spawn_models,
                tools: snapshot.tools,
                extension_context,
                extension_spans: if ctx.inherited_fork_surface.is_some() {
                    Vec::new()
                } else {
                    snapshot.spans
                },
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
            needs_abort_marker |= input.is_background_wake;
            process_conversation_turn(
                input,
                cancel,
                compact_cancel,
                &record_policy,
                &mut needs_abort_marker,
                ctx.clone(),
                exec,
                key,
                sampling,
            )
            .await
        }
        .await;
        if matches!(outcome, TurnOutcome::Cancelled) {
            return finish_cancelled_turn(&ctx, &record_policy, needs_abort_marker).await;
        }
        if matches!(outcome, TurnOutcome::Completed { .. }) && is_prompt {
            maybe_spawn_auto_title(&ctx).await;
        }
        outcome
    });
    let worker_abort = worker.abort_handle();
    let supervisor = tokio::spawn(async move {
        let mut worker_error = None;
        let outcome = match worker.await {
            Ok(outcome) => outcome,
            Err(error) => {
                if error.is_panic() {
                    worker_events.note_worker_panic(generation);
                }
                let message = format!("turn task exited: {error}");
                worker_error = Some(message.clone());
                TurnOutcome::Error { message }
            }
        };
        if !tasks.running_snapshots().is_empty() {
            rewind.mark_taint(CheckpointTaint::BackgroundTask);
        }
        if rewind.agents_are_open() {
            rewind.mark_taint(CheckpointTaint::Subagent {
                reason: crate::subagents::SUBAGENT_TAINT_REASON.to_string(),
            });
        }
        let checkpoint_error = rewind
            .finalize()
            .await
            .err()
            .map(|error| format!("failed to persist rewind checkpoint: {error}"));
        guard.finish(outcome, worker_error, checkpoint_error);
    });
    (supervisor, worker_abort)
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn bg_p0_stall_across_samples_immutable_views() {
    use super::tasks::{visible_stalls, StallCandidate};
    let tasks = tools::TaskRegistry::new();
    tasks.set_owner_session_id("s");
    let id = tasks.register_reserved(
        tasks.reserve_capacity().unwrap(),
        "test".into(),
        1,
        Default::default(),
        None,
    );
    let mut turn = TurnStalls::default();
    let pause = std::time::Duration::from_secs(121);
    tokio::time::sleep(pause).await;
    let alert = |e| StallCandidate::host(e, 0, "alert".into(), None);
    let row = [ConversationItem::system_reminder("alert".to_string())];
    let (first, _, pending) = tasks.stall(&id).unwrap();
    assert!(pending);
    let candidates = [alert(first.clone())];
    assert!(visible_stalls(&[], &candidates).is_empty());
    // A rejected submit drops the provisional projection, leaving the event pending.
    drop(visible_stalls(&row, &candidates));
    assert!(tasks.stall(&id).unwrap().2);
    let a = turn.submitted(&tasks, visible_stalls(&row, &candidates));
    assert_eq!(a.get(&id), Some(&first));
    let retry = Arc::clone(&a);
    let wait = tasks
        .wait_all_with_reason(std::slice::from_ref(&id), 15000, &CancellationToken::new())
        .await;
    assert_eq!(wait.items[0].reason, tools::WaitReason::Deadline);
    let StallProjection {
        candidates: summary,
        host_row: text,
        ..
    } = turn.project(&tasks, 0, "s", &[], None);
    assert!(visible_stalls(&[], &summary).is_empty());
    let after_read = turn.submitted(
        &tasks,
        visible_stalls(
            &[ConversationItem::system_reminder(text.unwrap())],
            &summary,
        ),
    );
    assert_eq!(a, after_read);
    assert!(TurnStalls::default()
        .project(&tasks, 0, "s", &row, None)
        .candidates
        .is_empty());
    assert!(tasks.record_snapshot(&id).unwrap().delivery.is_none());
    tokio::time::sleep(pause).await;
    let StallProjection {
        candidates: summary,
        host_row: text,
        ..
    } = turn.project(&tasks, 0, "s", &[], None);
    let view = visible_stalls(
        &[ConversationItem::system_reminder(text.unwrap())],
        &summary,
    );
    let repeated = tasks.stall(&id).unwrap().0;
    assert_eq!(repeated.stall_count, first.stall_count + 1);
    assert_eq!(view.get(&id), Some(&repeated));
    assert!(turn.valid(&tasks, &first));
    turn.submitted(&tasks, view);
    assert!(!tasks.stall(&id).unwrap().2);
    assert_eq!(retry.get(&id), Some(&first));
    tasks.append_log_chunk(&id, b"resumed");
    let raced = turn.submitted(&tasks, visible_stalls(&row, &candidates));
    assert_eq!(raced, a);
    assert!(turn
        .project(&tasks, 0, "s", &row, None)
        .candidates
        .is_empty());
    assert!(!tasks.confirm_stall(&first));
    tokio::time::sleep(pause).await;
    let (second, _, pending) = tasks.stall(&id).unwrap();
    assert!(pending);
    assert!(!tasks.confirm_stall(&first));
    let b = turn.submitted(&tasks, visible_stalls(&row, &[alert(second.clone())]));
    assert_eq!(b.get(&id), Some(&second));
    assert_ne!(first.progress_version, second.progress_version);
    assert_eq!(retry.get(&id), Some(&first));
    assert!(!tasks.confirm_stall(&first));
    assert!(turn
        .project(&tasks, 1, "s", &row, None)
        .candidates
        .is_empty());
    tasks.set_origin_branch_active(&id, false);
    assert!(tasks.stall(&id).is_none());
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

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

    #[test]
    fn overflow_diagnostics_preserve_the_cause_without_echoing_server_text() {
        for error in [
            sampler::SamplingError::Api {
                status: 400,
                message: "private-canary".into(),
                error_code: Some("context_length_exceeded".into()),
                should_retry: Some(false),
            },
            sampler::SamplingError::Stream {
                message: "prompt is too long for this model: private-canary".into(),
                error_code: None,
                should_retry: None,
            },
        ] {
            let message = super::sampling_error_message(&error, "relay");
            assert!(message.contains("context window") && message.contains("Shorten the prompt"));
            assert!(!message.contains("private-canary"));
        }
    }

    #[test]
    fn auth_message_uses_route_without_echoing_server_body() {
        for status in [401, 403] {
            let error = sampler::SamplingError::Auth {
                status,
                message: "Authorization: Bearer secret-sentinel".into(),
            };
            let named = super::sampling_error_message(&error, "relay");
            assert!(named.contains("provider 'relay'") && named.contains("api_key_env"));
            assert!(named.contains("[[providers]]") && named.contains("config.toml"));
            assert!(!named.contains("TANDRIO_API_KEY"));
            let default = super::sampling_error_message(&error, "default");
            assert!(default.contains("TANDRIO_API_KEY") && default.contains("top-level api_key"));
            for message in [named, default] {
                assert!(message.contains(&status.to_string()));
                assert!(!message.contains("Authorization") && !message.contains("sentinel"));
            }
        }
    }

    #[tokio::test]
    async fn child_sampling_errors_preserve_model_text_and_hide_provider_bodies_from_events() {
        for error in [
            sampler::SamplingError::Auth {
                status: 401,
                message: "server detail".into(),
            },
            sampler::SamplingError::Stream {
                message: "server detail".into(),
                error_code: None,
                should_retry: None,
            },
            sampler::SamplingError::Transport {
                message: "server detail".into(),
            },
            sampler::SamplingError::ContextOverflow(Box::new(sampler::SamplingError::Stream {
                message: "server detail".into(),
                error_code: None,
                should_retry: None,
            })),
            sampler::SamplingError::Api {
                status: 400,
                message: "server detail".into(),
                error_code: None,
                should_retry: Some(false),
            },
        ] {
            let (tx, mut rx) = crate::session::session_event_channel();
            let original = error.to_string();
            let result = super::sample_error(&tx, error, "relay", true).into_outcome();
            assert!(matches!(result, TurnOutcome::Error { message } if message == original));
            let Some(SessionEvent::Error { message }) = rx.recv().await else {
                panic!("missing diagnostic");
            };
            assert!(!message.contains("server detail"), "{message}");
            assert!(message.contains(". "), "{message}");
        }
    }

    fn scope(backend: ApiBackend, provider_id: &str, model: &str) -> ProviderScope {
        ProviderScope::new(backend, provider_id, model)
    }

    #[tokio::test]
    async fn bg_p1_root_retention_invalid_replies_hit_turn_limit() {
        for (configured, expected) in [(None, 100), (Some(3), 3)] {
            let dir = tempfile::tempdir().unwrap();
            let (mut ctx, _chat) = crate::session::tool_calls::tests::turn_ctx(
                dir.path().into(),
                Arc::new(AtomicPermission::allow_all()),
                Default::default(),
            )
            .await;
            ctx.executor_session_id = "root".into();
            let tasks = ctx.bridge.tasks.clone();
            tasks.set_owner_session_id("root");
            let id =
                tasks.insert_test_task("service", Default::default(), tools::TaskStatus::Running);
            let (sampler, probe) =
                scripted_handle((0..=expected).map(|_| completed_text("invalid")).collect());
            let (events, rx) = crate::session::session_event_channel();
            ctx.events = events;
            ctx.sampler_events = Arc::new(tokio::sync::Mutex::new(sampler.subscribe()));
            ctx.sampler = sampler;
            ctx.finish_policy = tools::FinishPolicy::InteractiveRoot;
            ctx.background_task_auto_wake = false;
            ctx.max_turns = configured;
            let handle = crate::session::spawn(
                agent::PromptProfile::default(),
                ctx,
                rx,
                Default::default(),
                None,
                false,
            );
            let turn = handle.submit_prompt("check".into()).unwrap();
            let outcome = timeout(Duration::from_secs(30), turn.completion)
                .await
                .unwrap()
                .unwrap();
            tasks
                .commit_terminal(&id, tools::TerminationReason::Exited(0), false, false, None)
                .unwrap();
            handle.shutdown().await.unwrap();
            assert!(
                matches!(&outcome, TurnOutcome::Error { message } if message.contains("step limit")),
                "{outcome:?}"
            );
            let requests = probe.captured_requests();
            assert_eq!(requests.len(), expected);
            assert!(requests
                .iter()
                .all(|request| request.items.iter().any(|item| {
                    matches!(item, ConversationItem::SystemReminder(row)
                    if row.content.contains("retain_task_ids") && row.content.contains(&id))
                })));
        }
    }

    #[tokio::test]
    async fn bg_p0_block_wait_observation_matrix() {
        use tools::implementations::task_output::{TaskOutputArgs, TaskOutputTool};
        use tools::{TaskStatus, TerminationReason, WaitReason::*};

        // A backend without a live output monitor cannot establish silence.
        struct Unmonitored;
        #[async_trait::async_trait]
        impl tools::CommandHandle for Unmonitored {
            async fn output(
                &self,
                _: Option<tools::OutputCursor>,
            ) -> tools::BackendResult<tools::CommandOutput> {
                Ok(tools::CommandOutput::empty(tools::OutputView::Snapshot))
            }
            async fn wait(&self) -> tools::BackendResult<tools::CommandExit> {
                std::future::pending().await
            }
            fn request_kill(&self) {}
            async fn kill(&self) -> tools::BackendResult<()> {
                Ok(())
            }
            async fn release(&self) -> tools::BackendResult<()> {
                Ok(())
            }
        }

        // Keep the real wait implementation, dispatch, persistence and actor. Only
        // the query's cancellation token and one cropped proof are fault-injected.
        struct Query(TaskOutputTool);
        #[async_trait::async_trait]
        impl tools::Tool for Query {
            type Args = TaskOutputArgs;
            type Output = tools::ToolRunResult;
            fn id(&self) -> &'static str {
                self.0.id()
            }
            fn description(&self) -> &'static str {
                self.0.description()
            }
            async fn run(&self, ctx: &tools::ToolContext, args: Self::Args) -> Self::Output {
                let mut ctx = ctx.clone();
                let call = ctx.call_id.as_deref().unwrap();
                match call {
                    "cancel" => {
                        ctx.cancel = ctx.cancel.child_token();
                        ctx.cancel.cancel();
                    }
                    "output" => self
                        .0
                        .tasks
                        .append_log_chunk(&args.task_ids[1], b"new output"),
                    "visible" | "cropped" => {
                        self.0
                            .tasks
                            .commit_terminal(
                                &args.task_ids[1],
                                TerminationReason::Exited(7),
                                false,
                                false,
                                None,
                            )
                            .unwrap();
                    }
                    "stall" => {
                        tokio::time::pause();
                        let (result, ()) = tokio::join!(
                            self.0.run(&ctx, args),
                            tokio::time::advance(Duration::from_secs(121))
                        );
                        tokio::time::resume();
                        return result;
                    }
                    _ => {}
                }
                let mut result = self.0.run(&ctx, args).await;
                if call == "cropped" {
                    let proof = result.task_observations[1].visible_proof.as_ref().unwrap();
                    result.prompt_text.truncate(proof.offset);
                }
                result
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let (mut ctx, chat) = crate::session::tool_calls::tests::turn_ctx(
            dir.path().into(),
            Arc::new(AtomicPermission::allow_all()),
            Default::default(),
        )
        .await;
        let mut bridge = tools::ToolBridge::new();
        let tasks = bridge.tasks.clone();
        bridge.register(Query(TaskOutputTool {
            tasks: tasks.clone(),
        }));
        let running = |name| {
            tasks.register_reserved(
                tasks.reserve_capacity().unwrap(),
                name,
                1,
                Default::default(),
                None,
            )
        };
        let pending = running("pending".into());
        let output = running("output".into());
        let visible = running("visible".into());
        let cropped = running("cropped".into());
        let unknown = tasks.register_external_reserved(
            tasks.reserve_capacity().unwrap(),
            "unknown".into(),
            Arc::new(Unmonitored),
            Default::default(),
            None,
            None,
            None,
            tools::TaskRegistration::background(false),
        );
        let unconfirmed =
            tasks.insert_test_task("unconfirmed", Default::default(), TaskStatus::Unconfirmed);
        let mut service = tools::BackgroundTask::new_test(
            "service".into(),
            1,
            Default::default(),
            TaskStatus::Running,
        );
        service.registration = tools::TaskRegistration::background(true);
        let detached = tasks.insert(service);
        let cases = [
            ("unknown", vec![unknown.as_str()], 5, vec![ProgressUnknown]),
            ("cancel", vec![&pending], 5, vec![Cancelled]),
            ("snapshot", vec![&pending], 0, vec![Snapshot]),
            ("missing", vec!["b-missing"], 5, vec![NotFound]),
            ("unconfirmed", vec![&unconfirmed], 5, vec![Unconfirmed]),
            ("detached", vec![&detached], 5, vec![Deadline]),
            (
                "output",
                vec![&pending, &output],
                5,
                vec![Deadline, DeadlineWithOutput],
            ),
            (
                "visible",
                vec![&pending, &visible],
                5,
                vec![Deadline, Completed],
            ),
            (
                "cropped",
                vec![&pending, &cropped],
                5,
                vec![Deadline, Completed],
            ),
            // The visible exit has already been delivered on this branch.
            (
                "repeated",
                vec![&pending, &visible],
                5,
                vec![Deadline, Completed],
            ),
            ("stall", vec![&pending], 300_000, vec![SuspectedStall]),
        ];
        let mut script: Vec<_> = cases
            .iter()
            .map(|(call, ids, ms, _)| {
                scripted_items(vec![ConversationItem::assistant(
                    "",
                    vec![protocol::ToolCall {
                        id: (*call).into(),
                        name: "get_task_output".into(),
                        arguments: serde_json::json!({"task_ids":ids,"timeout":ms}).to_string(),
                    }],
                )])
            })
            .collect();
        script.extend([completed_text("premature"), completed_text("still pending")]);
        let (sampler, probe) = scripted_handle(script);
        let (events, rx) = crate::session::session_event_channel();
        ctx.events = events;
        ctx.sampler_events = Arc::new(tokio::sync::Mutex::new(sampler.subscribe()));
        ctx.sampler = sampler;
        ctx.executor_session_id = "session".into();
        ctx.bridge = Arc::new(bridge);
        ctx.finish_policy = tools::FinishPolicy::HeadlessBlock;
        ctx.background_task_auto_wake = false;
        ctx.max_turns = Some(cases.len() as u32 + 2);
        let handle = crate::session::spawn(
            agent::PromptProfile::default(),
            ctx,
            rx,
            Default::default(),
            None,
            false,
        );
        let turn = handle.submit_prompt("check".into()).unwrap();
        // The stall query advances this runtime by 121 seconds.
        let outcome = timeout(Duration::from_secs(140), turn.completion)
            .await
            .unwrap()
            .unwrap();
        let requests = probe.captured_requests();
        let items = chat.items().await.unwrap();
        for id in [&pending, &output, &unknown, &unconfirmed, &detached] {
            tasks
                .commit_terminal(id, TerminationReason::Exited(0), false, false, None)
                .unwrap();
        }
        handle.shutdown().await.unwrap();
        assert!(
            matches!(&outcome,TurnOutcome::Error{message} if message.contains("step limit")),
            "{outcome:?}"
        );
        assert_eq!(requests.len(), cases.len() + 2, "{outcome:?}");
        for (i, (call, ids, ms, reasons)) in cases.iter().enumerate() {
            let row = items
                .iter()
                .find_map(|item| match item {
                    ConversationItem::ToolResult(r) if r.tool_call_id == *call => Some(r),
                    _ => None,
                })
                .unwrap();
            let display = row.display.as_ref().unwrap();
            let observations: Vec<tools::TaskObservation> =
                serde_json::from_value(display["task_observations"].clone()).unwrap();
            assert_eq!(observations.len(), ids.len(), "{call}");
            for ((o, id), reason) in observations.iter().zip(ids).zip(reasons) {
                assert_eq!(
                    (&o.task_id[..], o.timeout_ms, o.reason),
                    (*id, *ms, *reason),
                    "{call}"
                );
                assert_eq!(o.detached, *call == "detached");
                assert_eq!(
                    o.wait_timed_out,
                    matches!(reason, Deadline | DeadlineWithOutput | ProgressUnknown),
                    "{call}"
                );
                if o.reason == Completed {
                    assert_eq!(o.exit_code, Some(7));
                    assert_eq!(o.visible_proof.is_some(), *call != "cropped", "{call}");
                }
            }
            assert_eq!(
                display["task_delivery"].as_array().unwrap().len(),
                usize::from(*call == "visible"),
                "{call}"
            );
            assert!(
                requests[i + 1].items.iter().any(
                    |item| matches!(item,ConversationItem::ToolResult(r) if r.tool_call_id==*call)
                ),
                "{call}"
            );
        }
        // A real finish attempt is the positive control for this same turn.
        for (i, request) in requests.iter().enumerate() {
            let reminders = request
                .items
                .iter()
                .filter(|item| {
                    matches!(item, ConversationItem::SystemReminder(r)
                    if r.content.contains("Background verification incomplete"))
                })
                .count();
            assert_eq!(reminders, usize::from(i == cases.len() + 1), "sample {i}");
        }
    }

    fn test_wiring() -> SessionWiring {
        SessionWiring::new(scope(ApiBackend::ChatCompletions, "test", "gpt-5"))
    }

    fn completed_text(text: &str) -> ScriptedResponse {
        ScriptedResponse::Events(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant(text, vec![]),
        }])
    }

    fn compacted_summary(marker: &str) -> String {
        format!(
            "<summary>\n{marker}\n{}\n</summary>",
            sampler::scripted::summary_body(500)
        )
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
                phase: None,
                responses_tool_ids_paired: None,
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
                        fallback: None,
                        stream: None,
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
    async fn bg_contract_finalize_once_guard_drop_and_root_receipts() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let key = super::TurnKey {
            prompt_id: "same-id".into(),
            generation: 42,
        };
        drop(super::FinishGuard {
            key: key.clone(),
            tx,
            finished: false,
        });
        let failed = rx.recv().await.unwrap();
        assert_eq!(failed.key, key);
        assert!(failed.worker_error.is_some());
        assert!(rx.recv().await.is_none());

        let dir = tempfile::tempdir().unwrap();
        let chat = ChatStateHandle::spawn(dir.path().join("session.jsonl"), "sys".into())
            .await
            .unwrap();
        let (sampler, _) = scripted_handle(vec![completed_text("hi")]);
        let handle = AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            sampler,
            chat,
            Arc::new(AtomicPermission::deny_by_default()),
            test_wiring(),
        );
        let _events = handle.subscribe().unwrap();
        for (id, route) in [
            (
                "stale",
                FollowUpRoute::StrictSteer {
                    expected_target: key,
                },
            ),
            ("panic", FollowUpRoute::Queue),
        ] {
            drop(handle.subscribe_turn_report(id));
            let mut receipt = handle.subscribe_turn_report(id);
            let (tx, rx) = oneshot::channel();
            handle.send(SessionCommand::Prompt {
                accepted_to: None,
                client_submission: None,
                prompt_id: id.into(),
                text: "__panic__".into(),
                route,
                respond_to: tx,
                image_spans: vec![],
            });
            assert!(matches!(
                timeout(Duration::from_secs(5), rx).await.unwrap().unwrap(),
                TurnOutcome::Error { .. }
            ));
            assert!(receipt.try_recv().unwrap().is_none());
        }
        handle.shutdown().await.unwrap();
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
                12_000,
                8,
            );
            // Leave room for the full tool schemas under conservative
            // accounting, then cross the auto threshold with history alone.
            sampler.set_auto_compact_threshold_percent(60);
            let handle = AgentHost::new_session_with_handles(
                dir.path().to_path_buf(),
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

            seed_user_turns(&chat, 5, &"x".repeat(3_200)).await;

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
    async fn pc_observe_missing_usage_after_hit() {
        use std::{collections::BTreeMap, sync::Mutex};
        use tracing::{
            field::{Field, Visit},
            span::{Attributes, Id, Record},
            Subscriber,
        };

        #[derive(Clone, Default)]
        struct Capture {
            rows: Arc<Mutex<Vec<BTreeMap<String, String>>>>,
            enabled: Arc<std::sync::atomic::AtomicBool>,
        }
        struct Fields(BTreeMap<String, String>);
        impl Visit for Fields {
            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                self.0.insert(field.name().into(), format!("{value:?}"));
            }
            fn record_str(&mut self, field: &Field, value: &str) {
                self.0.insert(field.name().into(), value.to_string());
            }
        }
        impl Subscriber for Capture {
            fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
                metadata.target() == "tandrio::prompt_cache"
                    && metadata.fields().field("request_id").is_some()
                    && self.enabled.load(std::sync::atomic::Ordering::Acquire)
            }

            fn register_callsite(
                &self,
                _: &'static tracing::Metadata<'static>,
            ) -> tracing::subscriber::Interest {
                tracing::subscriber::Interest::sometimes()
            }
            fn new_span(&self, _: &Attributes<'_>) -> Id {
                Id::from_u64(1)
            }
            fn record(&self, _: &Id, _: &Record<'_>) {}
            fn record_follows_from(&self, _: &Id, _: &Id) {}
            fn enter(&self, _: &Id) {}
            fn exit(&self, _: &Id) {}
            fn event(&self, event: &tracing::Event<'_>) {
                let mut fields = Fields(BTreeMap::new());
                event.record(&mut fields);
                self.rows.lock().unwrap().push(fields.0);
            }
        }
        let capture = Capture::default();
        let _guard = tracing::subscriber::set_default(capture.clone());
        let dir = tempfile::tempdir().unwrap();
        let chat = ChatStateHandle::spawn(dir.path().join("s.jsonl"), "sys".into())
            .await
            .unwrap();
        let usage = |cached| {
            Some(TokenUsage {
                input_tokens: Some(100),
                cached_input_tokens: Some(cached),
                cache_creation_input_tokens: Some(0),
                completeness: UsageCompleteness::Partial,
                ..Default::default()
            })
        };
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let ScriptedResponse::Events(first) = completed_with_usage("hit", usage(25)) else {
            unreachable!()
        };
        let (sampler, _) = scripted_handle(vec![
            completed_with_usage(&sampler::scripted::summary_body(640), None),
            ScriptedResponse::Gated {
                started: started.clone(),
                release: release.clone(),
                events: first,
            },
            completed_with_usage("missing", None),
            completed_with_usage(&compacted_summary("ok"), usage(70)),
        ]);
        let handle = AgentHost::new_session_with_handles(
            dir.path().into(),
            sampler,
            chat.clone(),
            Arc::new(AtomicPermission::deny_by_default()),
            test_wiring(),
        );
        for prompt in ["warmup", "hit", "missing"] {
            let (reply, rx) = oneshot::channel();
            handle.send(SessionCommand::Prompt {
                accepted_to: None,
                client_submission: None,
                prompt_id: prompt.into(),
                text: prompt.into(),
                route: FollowUpRoute::Queue,
                respond_to: reply,
                image_spans: Vec::new(),
            });
            if prompt == "hit" {
                timeout(Duration::from_secs(3), started.notified())
                    .await
                    .unwrap();
                // Warmup registered the completion callsite. Refresh its interest
                // under this thread's subscriber in case another test registered it first.
                tracing::callsite::rebuild_interest_cache();
                capture
                    .enabled
                    .store(true, std::sync::atomic::Ordering::Release);
                release.notify_one();
            }
            assert!(matches!(
                timeout(Duration::from_secs(3), rx).await.unwrap().unwrap(),
                TurnOutcome::Completed { .. }
            ));
        }
        assert_eq!(
            chat.usage_snapshot()
                .await
                .unwrap()
                .last_cached_input_tokens,
            Some(25)
        );
        seed_user_turns(&chat, 5, "a").await;
        let (reply, rx) = oneshot::channel();
        handle.send(SessionCommand::Compact {
            focus: None,
            respond_to: reply,
        });
        assert_eq!(
            timeout(Duration::from_secs(3), rx).await.unwrap().unwrap(),
            Ok(true)
        );
        assert_eq!(
            chat.usage_snapshot()
                .await
                .unwrap()
                .total_cached_input_tokens,
            25
        );
        let rows = capture.rows.lock().unwrap();
        assert_eq!(rows.len(), 3, "{rows:?}");
        assert_eq!(
            (
                &rows[0]["kind"][..],
                &rows[1]["kind"][..],
                &rows[2]["kind"][..]
            ),
            ("main", "main", "compaction")
        );
        let ids: std::collections::BTreeSet<_> =
            rows.iter().map(|row| &row["request_id"]).collect();
        assert_eq!(ids.len(), 3);
        assert_eq!(rows[0]["cached_input_tokens"], "25");
        assert_eq!(rows[0]["cache_creation_input_tokens"], "0");
        for key in [
            "input_tokens",
            "cached_input_tokens",
            "cache_hit_percent",
            "cache_creation_input_tokens",
        ] {
            assert!(!rows[1].contains_key(key));
        }
        assert_eq!(rows[2]["cached_input_tokens"], "70");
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

        seed_user_turns(&chat, 5, &"a".repeat(120)).await;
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

    #[test]
    fn attachment_usage_requires_the_same_visible_projection() {
        let state = super::ContextState::default();
        let anchor = super::Projection {
            scope: scope(ApiBackend::ChatCompletions, "test", "gpt-5"),
            images: true,
            revision: state.revision(),
        };
        let matches = |projection, attached| {
            super::turn_usage_matches(&state, projection, Some(&anchor), attached)
        };
        assert!(matches(&anchor, true));
        assert!(!matches(&anchor, false));
        let mut changed = anchor.clone();
        changed.images = false;
        assert!(!matches(&changed, true));
        state.invalidate();
        assert!(!matches(&anchor, true));
    }

    #[tokio::test]
    async fn mention_usage_expires_with_the_attachment_and_preserves_cache_totals() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "attached text").unwrap();
        std::fs::write(dir.path().join("bin.dat"), b"ok\0no").unwrap();
        let chat = ChatStateHandle::spawn(dir.path().join("s.jsonl"), "sys".into())
            .await
            .unwrap();
        let scripts = [1_000, 50_000, 2_000].map(|input| {
            completed_with_usage(
                "ok",
                Some(TokenUsage {
                    input_tokens: Some(input),
                    output_tokens: Some(10),
                    total_tokens: Some(input + 10),
                    cached_input_tokens: Some(100),
                    completeness: UsageCompleteness::Complete,
                    ..Default::default()
                }),
            )
        });
        // The attached response fits, but reusing its total on the next
        // prompt would put that request over the auto-compaction threshold.
        let (sampler, probe) = scripted_handle_with_limits(scripts.into(), 51_000, 128);
        let handle = AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            sampler,
            chat,
            Arc::new(AtomicPermission::deny_by_default()),
            test_wiring(),
        );
        let mut events = handle.subscribe().unwrap();
        for (index, (text, expected)) in [
            ("ordinary", Some(1_010)),
            ("@a.txt", None),
            ("@bin.dat", Some(2_010)),
        ]
        .into_iter()
        .enumerate()
        {
            let (tx, mut rx) = oneshot::channel();
            handle.send(SessionCommand::Prompt {
                accepted_to: None,
                client_submission: None,
                prompt_id: text.into(),
                text: text.into(),
                route: FollowUpRoute::Queue,
                respond_to: tx,
                image_spans: Vec::new(),
            });
            // File lookup and history preparation precede the scripted response.
            // Keep the completion watchdog separate and surface early turn errors.
            let outcome = tokio::select! {
                reply = &mut rx => reply,
                started = timeout(Duration::from_secs(10), probe.wait_for_submits(index as u32 + 1)) => {
                    started.unwrap_or_else(|_| panic!("prompt {text:?} never reached the sampler"));
                    timeout(Duration::from_secs(2), &mut rx).await
                        .unwrap_or_else(|_| panic!("prompt {text:?} did not finish after sampling"))
                }
            };
            assert_eq!(
                outcome.expect("turn dropped its reply"),
                TurnOutcome::Completed {
                    final_text: "ok".into()
                }
            );
            let report = handle.context_snapshot().await.unwrap();
            assert_eq!(report.provider, expected.is_some(), "{text}");
            assert_eq!(report.used, expected.or(report.estimate), "{text}");
            if expected.is_none() {
                assert!(report.estimate.is_some());
                assert_ne!(report.used, Some(50_010));
                assert_eq!(report.cache.total_input_tokens, 51_000);
                assert_eq!(report.cache.total_cached_input_tokens, 200);
                let mut displayed = None;
                while let Ok(event) = events.try_recv() {
                    if let SessionEvent::Usage {
                        used_tokens,
                        used_known: true,
                        last_input_tokens: Some(50_000),
                        ..
                    } = event
                    {
                        displayed = Some(used_tokens);
                    }
                }
                assert_eq!(displayed, report.estimate);
            }
        }
        let requests = probe.captured_requests();
        assert_eq!(requests.len(), 3);
        assert!(user_contents(&requests[1].items)
            .iter()
            .any(|content| content.contains("<attached_file")));
        assert!(user_contents(&requests[2].items)
            .iter()
            .all(|content| !content.contains("<attached_file")));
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

    mod mock_inbox {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};

        use chat::ChatStateHandle;
        use protocol::{AgentMessageDraft, AgentMessageKind};

        use crate::session::{AgentInboxDrainer, NextAgentTurn, TurnOutcome};

        #[derive(Clone, Copy, PartialEq, Eq)]
        pub(super) enum MockTiming {
            Note,
            Steer,
            Queue,
        }

        pub(super) struct MockEnvelope {
            pub timing: MockTiming,
            pub draft: AgentMessageDraft,
        }

        pub(super) struct DropFlag(pub Arc<AtomicUsize>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }

        pub(super) struct MockDrainer {
            pub chat: ChatStateHandle,
            pub inbox: Mutex<Vec<MockEnvelope>>,
            pub drain_calls: Mutex<Vec<(bool, bool, String)>>,
            pub submitted_message_ids: Mutex<Vec<Vec<String>>>,
            pub finished_calls: Mutex<Vec<(String, TurnOutcome, bool)>>,
            pub fail_next_drain: AtomicBool,
            pub stall_drain: AtomicBool,
            pub pop_one_per_drain: AtomicBool,
            pub auto_steer_on_submit: AtomicBool,
            pub auto_steer_seq: AtomicUsize,
            pub active_permits: Arc<AtomicUsize>,
            pub chained_next: Mutex<Option<NextAgentTurn>>,
        }

        impl MockDrainer {
            pub(super) fn new(chat: ChatStateHandle, active_permits: Arc<AtomicUsize>) -> Self {
                Self {
                    chat,
                    inbox: Mutex::new(Vec::new()),
                    drain_calls: Mutex::new(Vec::new()),
                    submitted_message_ids: Mutex::new(Vec::new()),
                    finished_calls: Mutex::new(Vec::new()),
                    fail_next_drain: AtomicBool::new(false),
                    stall_drain: AtomicBool::new(false),
                    pop_one_per_drain: AtomicBool::new(false),
                    auto_steer_on_submit: AtomicBool::new(false),
                    auto_steer_seq: AtomicUsize::new(0),
                    active_permits,
                    chained_next: Mutex::new(None),
                }
            }

            pub(super) fn mint_permit(&self) -> Arc<dyn std::any::Any + Send + Sync> {
                self.active_permits.fetch_add(1, Ordering::SeqCst);
                Arc::new(DropFlag(Arc::clone(&self.active_permits)))
            }

            pub(super) fn push(&self, timing: MockTiming, message_id: &str, body: &str) {
                self.inbox.lock().unwrap().push(MockEnvelope {
                    timing,
                    draft: AgentMessageDraft {
                        message_id: message_id.to_string(),
                        sender_session_id: "sess-parent".into(),
                        sender_path: "/root".into(),
                        recipient_session_id: "sess-child".into(),
                        recipient_path: "/root/child".into(),
                        kind: match timing {
                            MockTiming::Note => AgentMessageKind::Message,
                            MockTiming::Steer | MockTiming::Queue => AgentMessageKind::Followup,
                        },
                        turn_id: None,
                        status: None,
                        body: body.to_string(),
                        background_tasks: None,
                        truncated: false,
                    },
                });
            }

            pub(super) fn remaining_ids(&self) -> Vec<String> {
                self.inbox
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|e| e.draft.message_id.clone())
                    .collect()
            }
        }

        // Direct worker fixtures have no SessionActor. Model its no-user,
        // no-blocker mailbox while keeping the real inbox timing and limits.
        impl MockDrainer {
            pub(super) fn worker_mailbox(
                self: &Arc<Self>,
            ) -> tokio::sync::mpsc::UnboundedSender<crate::SessionCommand> {
                use crate::session::{
                    background_finish::*, SessionCommand, SessionTaskCoordinator,
                };
                let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
                let drainer = Arc::clone(self);
                tokio::spawn(async move {
                    while let Some(cmd) = rx.recv().await {
                        match cmd {
                            SessionCommand::CheckBackgroundTurn {
                                request,
                                respond_to,
                            } => {
                                let key = request.turn.key;
                                let mut inbox = crate::InboxProbe::default();
                                drainer.with_turn_input(&key.prompt_id, &mut |probe| inbox = probe);
                                let input = InputTicket {
                                    key: key.clone(),
                                    session: request.session,
                                    local: InputProbe {
                                        version: 0,
                                        state: InputState::Empty,
                                    },
                                    inbox,
                                    veto: None,
                                };
                                let answer = if request.hard_stop.is_none() && input.inbox.steer {
                                    BackgroundAnswer::ContinueInput(input)
                                } else if request.hard_stop.is_none() && request.batch {
                                    BackgroundAnswer::ContinueWithEvidence(Box::new(Evidence {
                                        input,
                                        cut: TaskCheckSnapshot::default(),
                                        reminder: None,
                                    }))
                                } else {
                                    BackgroundAnswer::Ready(EndTicket {
                                        transfer: None,
                                        input,
                                        revision: 0,
                                        observation: SessionTaskCoordinator::new()
                                            .check_version(None, &[]),
                                        frozen: Arc::new(crate::FrozenTurn {
                                            key,
                                            candidate: request.candidate,
                                            report: None,
                                            vetoed_through: None,
                                            original_stop: request.hard_stop,
                                        }),
                                    })
                                };
                                let _ = respond_to.send(answer);
                            }
                            SessionCommand::ClaimBackgroundInput { respond_to, .. } => {
                                let _ = respond_to.send(InputClaim::AgentOnly);
                            }
                            SessionCommand::CommitBackgroundTurn { ticket, respond_to } => {
                                let _ = respond_to.send(CommitAnswer::Committed(ticket.frozen));
                            }
                            SessionCommand::LeasePendingSteers { respond_to, .. } => {
                                let _ = respond_to.send(None);
                            }
                            _ => {}
                        }
                    }
                });
                tx
            }
        }

        #[async_trait::async_trait]
        impl AgentInboxDrainer for MockDrainer {
            fn with_turn_input(&self, _: &str, visit: &mut dyn FnMut(crate::InboxProbe)) -> bool {
                let inbox = self.inbox.lock().unwrap();
                visit(crate::InboxProbe {
                    steer: inbox.iter().any(|e| e.timing == MockTiming::Steer),
                    owner: "/root/worker".into(),
                    ..Default::default()
                });
                true
            }
            async fn drain_ready(
                &self,
                for_running_turn: bool,
                close_if_empty: bool,
                turn_id: &str,
            ) -> Result<usize, String> {
                self.drain_calls.lock().unwrap().push((
                    for_running_turn,
                    close_if_empty,
                    turn_id.to_string(),
                ));
                if self.fail_next_drain.swap(false, Ordering::SeqCst) {
                    return Err("injected drain failure".into());
                }
                if self.stall_drain.load(Ordering::SeqCst) {
                    return Ok(0);
                }
                let one_only = self.pop_one_per_drain.load(Ordering::SeqCst);
                let to_drain: Vec<AgentMessageDraft> = {
                    let mut inbox = self.inbox.lock().unwrap();
                    if for_running_turn {
                        let has_steer = inbox.iter().any(|e| e.timing == MockTiming::Steer);
                        if close_if_empty && !has_steer {
                            return Ok(0);
                        }
                        let mut drained = Vec::new();
                        let mut kept = Vec::new();
                        for env in inbox.drain(..) {
                            if env.timing == MockTiming::Queue || (one_only && !drained.is_empty())
                            {
                                kept.push(env);
                            } else {
                                drained.push(env.draft);
                            }
                        }
                        *inbox = kept;
                        drained
                    } else if one_only && !inbox.is_empty() {
                        vec![inbox.remove(0).draft]
                    } else {
                        inbox.drain(..).map(|e| e.draft).collect()
                    }
                };
                let count = to_drain.len();
                for draft in to_drain {
                    self.chat
                        .append_agent_message(draft)
                        .await
                        .map_err(|e| e.to_string())?;
                }
                Ok(count)
            }

            fn on_sampling_submitted(&self, message_ids: &[String]) {
                self.submitted_message_ids
                    .lock()
                    .unwrap()
                    .push(message_ids.to_vec());
                if self.auto_steer_on_submit.load(Ordering::SeqCst) {
                    let seq = self.auto_steer_seq.fetch_add(1, Ordering::SeqCst) + 1;
                    self.push(
                        MockTiming::Steer,
                        &format!("auto-steer-{seq}"),
                        &format!("steer-{seq}"),
                    );
                }
            }

            fn on_turn_finished_and_claim_next(
                &self,
                finished_turn_id: &str,
                outcome: &TurnOutcome,
                allow_chain: bool,
                _drop_followups: bool,
            ) -> Option<NextAgentTurn> {
                self.finished_calls.lock().unwrap().push((
                    finished_turn_id.to_string(),
                    outcome.clone(),
                    allow_chain,
                ));
                if allow_chain {
                    self.chained_next.lock().unwrap().take()
                } else {
                    None
                }
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn bg_contract_boundary_retries_are_bounded_and_cancellable() {
        let token = tokio_util::sync::CancellationToken::new();
        let mut n = 0;
        for _ in 1..super::MAX_BOUNDARY_CONFLICTS {
            super::retry_boundary(&mut n, &token).await.unwrap();
        }
        assert!(matches!(
            super::retry_boundary(&mut n, &token).await,
            Err(TurnOutcome::Error { message }) if message.contains("Repeated conflicts")
        ));
        token.cancel();
        assert_eq!(
            super::retry_boundary(&mut n, &token).await,
            Err(TurnOutcome::Cancelled)
        );
    }

    async fn check_stalled_intervention(mut ctx: super::TurnCtx) {
        use mock_inbox::{MockDrainer, MockTiming};
        let inbox = Arc::new(MockDrainer::new(ctx.chat.clone(), Default::default()));
        inbox
            .stall_drain
            .store(true, std::sync::atomic::Ordering::SeqCst);
        inbox.push(MockTiming::Steer, "held", "must not be consumed");
        ctx.cmd_tx = inbox.worker_mailbox();
        ctx.inbox_drainer = Some(inbox.clone());
        let mut worker = super::BackgroundWorker {
            streamed_draft: false,
            turn: super::BackgroundTurnState::new(super::TurnKey {
                generation: 1,
                prompt_id: "stalled".into(),
            }),
            sample: 1,
            reminder: None,
        };
        let result = timeout(
            Duration::from_secs(2),
            worker.check_background_boundary(
                &ctx,
                &tokio_util::sync::CancellationToken::new(),
                super::Boundary {
                    batch: false,
                    ..super::Boundary::continuing()
                },
                1,
                &mut super::IdenticalToolCallRun::default(),
                &mut super::ModelDirectives::default(),
            ),
        )
        .await
        .unwrap();
        assert!(
            matches!(result, Err(TurnOutcome::Error { message }) if message.contains("injection failed 3 times"))
        );
        assert_eq!(inbox.drain_calls.lock().unwrap().len(), 3);
        assert_eq!(inbox.remaining_ids(), ["held"]);
        assert_eq!(worker.turn.vetoed, Some(1));
        assert!(worker.reminder.is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn agent_wake_drains_inbox_with_delivery_timing_user_priority_idle_guard_and_budget() {
        use crate::session::NextAgentTurn;
        use mock_inbox::{MockDrainer, MockTiming};
        use protocol::ToolCall;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Mutex;
        use tokio::sync::Notify;

        // 1. Test direct spawn_turn_supervisor for AgentWake: empty drain, error drain, normal wake + compaction retry + on_sampling_submitted
        let dir = tempfile::tempdir().unwrap();
        let jsonl = dir.path().join("wake.jsonl");
        let chat = ChatStateHandle::spawn(jsonl.clone(), "sys".into())
            .await
            .unwrap();
        let active_permits = Arc::new(AtomicUsize::new(0));
        let drainer = Arc::new(MockDrainer::new(chat.clone(), active_permits.clone()));
        let (sampler, probe) = scripted_handle_with_limits(
            vec![
                completed_compact_summary("compacted-wake"),
                completed_text("wake-done"),
            ],
            12_000,
            100,
        );
        let (events, _rx) = crate::session::session_event_channel();
        let bridge = Arc::new(tools::ToolBridge::mvp());
        let rewind = Arc::new(crate::session::RewindState::new(jsonl.clone()));
        let current_turn_id = Arc::new(Mutex::new(None));
        let change_turn = crate::session::TurnCtx::idle_change_turn();
        let cmd_tx = drainer.worker_mailbox();
        let ctx = crate::session::TurnCtx {
            sampler_events: Arc::new(tokio::sync::Mutex::new(sampler.subscribe())),
            sampler,
            current_request_id: Arc::new(Mutex::new(None)),
            chat: chat.clone(),
            bridge,
            permission: Arc::new(AtomicPermission::deny_by_default()),
            cwd: dir.path().to_path_buf(),
            provider_scope: scope(ApiBackend::ChatCompletions, "test", "gpt-5"),
            policy: tools::SessionPolicy::default(),
            events,
            max_turns: Some(100),
            rewind: Arc::clone(&rewind),
            compact: crate::session::CompactPolicy::new(),
            extensions: crate::session::ExtensionOps::disabled(),
            cmd_tx,
            test_hooks: crate::session::TurnTestHooks::default(),
            accepts_images: true,
            routes: Vec::new(),
            default_thinking_level: protocol::ThinkingLevel::Medium,
            route_name: String::new(),
            reasoning: false,
            thinking_level: crate::session::TurnCtx::idle_thinking_level(),
            thinking_map: std::collections::BTreeMap::new(),
            sampling_blocked: false,
            startup_route: None,
            live_route: None,
            steer_note: crate::session::INTERJECTION_NOTE,
            resume_queue_after_cancel: true,
            changes: None,
            executor_session_id: "sess-child".into(),
            change_turn: Arc::clone(&change_turn),
            background_task_auto_wake: false,
            finish_policy: tools::FinishPolicy::ChildBlock,
            tasks_coordinator: crate::session::TurnCtx::idle_tasks_coordinator(),
            inbox_drainer: Some(drainer.clone()),
            turn_key: None,
            current_turn_id: Arc::clone(&current_turn_id),
            live_root_policy: None,
            caller_taint: None,
            event_correlation: None,
            workspace: None,
            tandrio_home: None,
            protected_skill_roots: Vec::new(),
            repo_root: None,
            auto_title_enabled: false,
            aux_model: super::TurnCtx::idle_aux_model(),
            effort_auto: super::TurnCtx::idle_effort_auto(),
            agents_md_enabled: true,
            discovery_files: None,
            role_catalog: crate::session::TurnCtx::idle_role_catalog(),
            system_prompt_spec: None,
            agents_md_dirty: crate::session::TurnCtx::idle_agents_md_dirty(),
            agents_md_dirty_epoch: crate::session::TurnCtx::idle_agents_md_dirty_epoch(),
            request_surfaces: crate::session::TurnCtx::idle_request_surfaces(),
            inherited_fork_surface: None,
            workspace_trust_source: None,
            pending_approval_guidance: crate::session::TurnCtx::idle_pending_approval_guidance(),
            context_state: Default::default(),
        };

        check_stalled_intervention(ctx.clone()).await;

        // Empty and failed wakes must leave the service backlog for a real input.
        let tasks = &ctx.bridge.tasks;
        let mut task = tools::BackgroundTask::new_test(
            "service".into(),
            1,
            Default::default(),
            tools::TaskStatus::Running,
        );
        task.registration = tools::TaskRegistration::background(true);
        let id = tasks.insert(task);
        let snapshot = tasks
            .commit_terminal(&id, tools::TerminationReason::Exited(7), false, false, None)
            .unwrap();
        ctx.tasks_coordinator
            .lock()
            .unwrap()
            .on_task_completed(tools::TaskCompleteEvent { id, snapshot });

        // 1a. Empty drain returns Empty and drops permit
        let (fin_tx, mut fin_rx) = tokio::sync::mpsc::unbounded_channel();
        let (start_tx, start_rx) = oneshot::channel();
        let permit = drainer.mint_permit();
        assert_eq!(active_permits.load(Ordering::SeqCst), 1);
        let (sup, _abort) = super::spawn_turn_supervisor(
            super::TurnKey {
                prompt_id: "wake-empty".into(),
                generation: 1,
            },
            super::TurnStart {
                request: super::TurnRequest::AgentWake {
                    turn_id: "wake-empty".into(),
                    origin_message_id: None,
                    execution_permit: Some(permit),
                },
                persisted_prompt_index: None,
            },
            tokio_util::sync::CancellationToken::new(),
            fin_tx.clone(),
            ctx.clone(),
            start_rx,
            None,
        );
        let _ = start_tx.send(());
        sup.await.unwrap();
        let fin = fin_rx.recv().await.unwrap();
        assert_eq!(fin.outcome, TurnOutcome::Empty);
        assert_eq!(active_permits.load(Ordering::SeqCst), 0);
        assert!(current_turn_id.lock().unwrap().is_none());

        // 1b. Failed drain returns Error and drops permit
        drainer.fail_next_drain.store(true, Ordering::SeqCst);
        let (start_tx, start_rx) = oneshot::channel();
        let permit = drainer.mint_permit();
        let (sup, _abort) = super::spawn_turn_supervisor(
            super::TurnKey {
                prompt_id: "wake-err".into(),
                generation: 2,
            },
            super::TurnStart {
                request: super::TurnRequest::AgentWake {
                    turn_id: "wake-err".into(),
                    origin_message_id: None,
                    execution_permit: Some(permit),
                },
                persisted_prompt_index: None,
            },
            tokio_util::sync::CancellationToken::new(),
            fin_tx.clone(),
            ctx.clone(),
            start_rx,
            None,
        );
        let _ = start_tx.send(());
        sup.await.unwrap();
        let fin = fin_rx.recv().await.unwrap();
        assert!(matches!(fin.outcome, TurnOutcome::Error { .. }));
        assert_eq!(active_permits.load(Ordering::SeqCst), 0);

        // 1c. Abort drops permit
        let (start_tx, start_rx) = oneshot::channel();
        let permit = drainer.mint_permit();
        let (sup, worker_abort) = super::spawn_turn_supervisor(
            super::TurnKey {
                prompt_id: "wake-abort".into(),
                generation: 3,
            },
            super::TurnStart {
                request: super::TurnRequest::AgentWake {
                    turn_id: "wake-abort".into(),
                    origin_message_id: None,
                    execution_permit: Some(permit),
                },
                persisted_prompt_index: None,
            },
            tokio_util::sync::CancellationToken::new(),
            fin_tx.clone(),
            ctx.clone(),
            start_rx,
            None,
        );
        worker_abort.abort();
        drop(start_tx);
        sup.await.unwrap();
        let _ = fin_rx.recv().await.unwrap();
        assert_eq!(active_permits.load(Ordering::SeqCst), 0);

        assert_eq!(ctx.tasks_coordinator.lock().unwrap().pending_count(), 1);
        // 1d. Normal wake with huge history triggering auto-compact retry:
        // on_sampling_submitted MUST NOT be called before compaction retry, ONLY once at final submit.
        // Note: compact needs a prior user/assistant pair + Followup anchor to compact.
        // The compacted request must fit the conservative tool and notice
        // budget while the uncompressed history triggers a summary.
        seed_user_turns(&chat, 5, &"x".repeat(3_200)).await;
        ctx.sampler.set_auto_compact_threshold_percent(60);
        drainer.push(MockTiming::Steer, "msg-wake-1", "do wake task");
        let (start_tx, start_rx) = oneshot::channel();
        let permit = drainer.mint_permit();
        let (sup, _) = super::spawn_turn_supervisor(
            super::TurnKey {
                prompt_id: "wake-ok".into(),
                generation: 4,
            },
            super::TurnStart {
                request: super::TurnRequest::AgentWake {
                    turn_id: "wake-ok".into(),
                    origin_message_id: Some("msg-wake-1".into()),
                    execution_permit: Some(permit),
                },
                persisted_prompt_index: None,
            },
            tokio_util::sync::CancellationToken::new(),
            fin_tx.clone(),
            ctx.clone(),
            start_rx,
            None,
        );
        let _ = start_tx.send(());
        sup.await.unwrap();
        let fin = fin_rx.recv().await.unwrap();
        assert_eq!(
            fin.outcome,
            TurnOutcome::Completed {
                final_text: "wake-done".into()
            }
        );
        assert_eq!(active_permits.load(Ordering::SeqCst), 0);
        assert_eq!(change_turn.lock().unwrap().as_str(), "");
        assert!(rewind.open_taints().is_none());
        assert!(probe.submits.load(Ordering::SeqCst) >= 1);
        assert_eq!(ctx.tasks_coordinator.lock().unwrap().delivered_count(), 1);
        let items_after = chat.items().await.unwrap();
        assert!(
            !items_after
                .iter()
                .any(|item| matches!(item, ConversationItem::User(u) if u.content.is_empty())),
            "AgentWake must never insert synthetic User"
        );
        let submitted = drainer.submitted_message_ids.lock().unwrap().clone();
        assert_eq!(
            submitted.len(),
            1,
            "must not call on_sampling_submitted before compaction retry: {submitted:?}"
        );
        assert_eq!(submitted[0], vec!["msg-wake-1".to_string()]);

        // 2. Test SessionActor integration:
        // - DrainAgentInbox { wake_if_idle: false } is a strict no-op while turn, compact, rewind, delete hook active
        // - inject_at_safe_point runs user steers BEFORE inbox_drainer, passes close_if_empty=false first,
        //   keeps turn open on Agent Steer, closes cleanly when only Note/Queue exist
        // - Queue chaining atomically hands off permit via on_turn_finished_and_claim_next
        // - max_turns = 100 strictly enforced even across in-turn steer
        let dir2 = tempfile::tempdir().unwrap();
        let jsonl2 = dir2.path().join("actor.jsonl");
        let chat2 = ChatStateHandle::spawn(jsonl2.clone(), "sys".into())
            .await
            .unwrap();
        let actor_permits = Arc::new(AtomicUsize::new(0));
        let actor_drainer = Arc::new(MockDrainer::new(chat2.clone(), actor_permits.clone()));
        let turn1_started = Arc::new(Notify::new());
        let turn1_release = Arc::new(Notify::new());
        let (sampler2, _probe2) = scripted_handle(vec![
            ScriptedResponse::Gated {
                started: turn1_started.clone(),
                release: turn1_release.clone(),
                events: vec![SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::assistant("first-turn-reply", vec![]),
                }],
            },
            completed_text("after-agent-steer"),
            completed_text("after-chained-queue"),
        ]);
        let (ev_tx2, ev_rx2) = crate::session::session_event_channel();
        let bridge2 = Arc::new(tools::ToolBridge::mvp());
        let ctx2 = crate::session::TurnCtx {
            sampler_events: Arc::new(tokio::sync::Mutex::new(sampler2.subscribe())),
            sampler: sampler2,
            current_request_id: Arc::new(Mutex::new(None)),
            chat: chat2.clone(),
            bridge: bridge2,
            permission: Arc::new(AtomicPermission::deny_by_default()),
            cwd: dir2.path().to_path_buf(),
            provider_scope: scope(ApiBackend::ChatCompletions, "test", "gpt-5"),
            policy: tools::SessionPolicy::default(),
            events: ev_tx2,
            max_turns: Some(100),
            rewind: Arc::new(crate::session::RewindState::new(jsonl2.clone())),
            compact: crate::session::CompactPolicy::new(),
            extensions: crate::session::ExtensionOps::disabled(),
            cmd_tx: tokio::sync::mpsc::unbounded_channel().0,
            test_hooks: crate::session::TurnTestHooks::default(),
            accepts_images: true,
            routes: Vec::new(),
            default_thinking_level: protocol::ThinkingLevel::Medium,
            route_name: String::new(),
            reasoning: false,
            thinking_level: crate::session::TurnCtx::idle_thinking_level(),
            thinking_map: std::collections::BTreeMap::new(),
            sampling_blocked: false,
            startup_route: None,
            live_route: None,
            steer_note: crate::session::SUBAGENT_FOLLOWUP_NOTE,
            resume_queue_after_cancel: true,
            changes: None,
            executor_session_id: "sess-actor".into(),
            change_turn: crate::session::TurnCtx::idle_change_turn(),
            background_task_auto_wake: false,
            finish_policy: tools::FinishPolicy::HeadlessBlock,
            tasks_coordinator: crate::session::TurnCtx::idle_tasks_coordinator(),
            inbox_drainer: Some(actor_drainer.clone()),
            turn_key: None,
            current_turn_id: Arc::new(Mutex::new(None)),
            live_root_policy: None,
            caller_taint: None,
            event_correlation: None,
            workspace: None,
            tandrio_home: None,
            protected_skill_roots: Vec::new(),
            repo_root: None,
            auto_title_enabled: false,
            aux_model: super::TurnCtx::idle_aux_model(),
            effort_auto: super::TurnCtx::idle_effort_auto(),
            agents_md_enabled: true,
            discovery_files: None,
            role_catalog: crate::session::TurnCtx::idle_role_catalog(),
            system_prompt_spec: None,
            agents_md_dirty: crate::session::TurnCtx::idle_agents_md_dirty(),
            agents_md_dirty_epoch: crate::session::TurnCtx::idle_agents_md_dirty_epoch(),
            request_surfaces: crate::session::TurnCtx::idle_request_surfaces(),
            inherited_fork_surface: None,
            workspace_trust_source: None,
            pending_approval_guidance: crate::session::TurnCtx::idle_pending_approval_guidance(),
            context_state: Default::default(),
        };
        let handle2 = crate::session::spawn(
            agent::PromptProfile::default(),
            ctx2,
            ev_rx2,
            std::collections::BTreeMap::new(),
            None,
            false,
        );
        let mut ev2 = handle2.subscribe().unwrap();

        // Start turn 1 via AgentWake
        actor_drainer.push(MockTiming::Steer, "m-t1", "initial-task");
        let p1 = actor_drainer.mint_permit();
        let ack = handle2
            .drain_agent_inbox(true, Some("turn-1".into()), Some("m-t1".into()), Some(p1))
            .await
            .unwrap();
        assert_eq!(ack, "turn-1");
        timeout(Duration::from_secs(2), turn1_started.notified())
            .await
            .unwrap();

        // While turn 1 is running:
        // Push Note + Queue + Steer. DrainAgentInbox { wake_if_idle: false } MUST be a strict no-op!
        actor_drainer.push(MockTiming::Note, "m-note", "note-msg");
        actor_drainer.push(MockTiming::Queue, "m-queue", "queue-msg");
        actor_drainer.push(MockTiming::Steer, "m-steer", "steer-msg");
        let noop_ack = handle2
            .drain_agent_inbox(false, None, None, None)
            .await
            .unwrap();
        assert_eq!(noop_ack, "");
        assert_eq!(
            actor_drainer.remaining_ids(),
            vec!["m-note", "m-queue", "m-steer"],
            "DrainAgentInbox(wake_if_idle=false) mid-turn must leave items in NodeInbox"
        );

        // Set up atomic Queue chain when turn-1 ends
        *actor_drainer.chained_next.lock().unwrap() = Some(NextAgentTurn {
            turn_id: "turn-2-chained".into(),
            origin_message_id: Some("m-queue".into()),
            execution_permit: Some(actor_drainer.mint_permit()),
        });

        // Release turn 1: at safe point, Note + Steer drain into turn-1 keeping turn-1 open,
        // Queue stays in inbox until turn-1 ends, then atomic chain runs turn-2-chained!
        turn1_release.notify_one();
        let mut ended = Vec::new();
        timeout(Duration::from_secs(5), async {
            while ended.len() < 2 {
                if let Some(SessionEvent::TurnEnded {
                    prompt_id, outcome, ..
                }) = ev2.recv().await
                {
                    ended.push((prompt_id, outcome));
                }
            }
        })
        .await
        .expect("both turn-1 and chained turn-2 must end");
        assert_eq!(ended[0].0, "turn-1");
        assert_eq!(
            ended[0].1,
            TurnOutcome::Completed {
                final_text: "after-agent-steer".into()
            }
        );
        assert_eq!(ended[1].0, "turn-2-chained");
        assert_eq!(
            ended[1].1,
            TurnOutcome::Completed {
                final_text: "after-chained-queue".into()
            }
        );
        // Round-trip through the actor after `TurnEnded` so post-event `drop(old_permit)`
        // in `complete_running_turn` has completed before asserting `actor_permits == 0`.
        let _ = handle2.snapshot_for_fork().await.unwrap();
        assert_eq!(actor_permits.load(Ordering::SeqCst), 0);
        assert!(actor_drainer.remaining_ids().is_empty());

        // 2b. Verify max_turns = 100 is strictly enforced even across an in-turn steer!
        let mut budget_responses = Vec::new();
        for i in 0..100 {
            budget_responses.push(ScriptedResponse::Events(vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant(
                    "",
                    vec![ToolCall {
                        id: format!("c-{i}"),
                        name: "list_dir".into(),
                        arguments: format!(r#"{{"file_path":"d{i}"}}"#),
                    }],
                ),
            }]));
        }
        budget_responses.push(completed_text("should-never-exceed-100"));
        let dir3 = tempfile::tempdir().unwrap();
        let jsonl3 = dir3.path().join("budget.jsonl");
        let chat3 = ChatStateHandle::spawn(jsonl3.clone(), "sys".into())
            .await
            .unwrap();
        let budget_permits = Arc::new(AtomicUsize::new(0));
        let budget_drainer = Arc::new(MockDrainer::new(chat3.clone(), budget_permits.clone()));
        let (sampler3, probe3) = scripted_handle(budget_responses);
        let (ev_tx3, ev_rx3) = crate::session::session_event_channel();
        let bridge3 = Arc::new(tools::ToolBridge::mvp());
        let ctx3 = crate::session::TurnCtx {
            sampler_events: Arc::new(tokio::sync::Mutex::new(sampler3.subscribe())),
            sampler: sampler3,
            current_request_id: Arc::new(Mutex::new(None)),
            chat: chat3.clone(),
            bridge: bridge3,
            permission: Arc::new(AtomicPermission::allow_all()),
            cwd: dir3.path().to_path_buf(),
            provider_scope: scope(ApiBackend::ChatCompletions, "test", "gpt-5"),
            policy: tools::SessionPolicy::default(),
            events: ev_tx3,
            max_turns: Some(100),
            rewind: Arc::new(crate::session::RewindState::new(jsonl3.clone())),
            compact: crate::session::CompactPolicy::new(),
            extensions: crate::session::ExtensionOps::disabled(),
            cmd_tx: tokio::sync::mpsc::unbounded_channel().0,
            test_hooks: crate::session::TurnTestHooks::default(),
            accepts_images: true,
            routes: Vec::new(),
            default_thinking_level: protocol::ThinkingLevel::Medium,
            route_name: String::new(),
            reasoning: false,
            thinking_level: crate::session::TurnCtx::idle_thinking_level(),
            thinking_map: std::collections::BTreeMap::new(),
            sampling_blocked: false,
            startup_route: None,
            live_route: None,
            steer_note: crate::session::SUBAGENT_FOLLOWUP_NOTE,
            resume_queue_after_cancel: true,
            changes: None,
            executor_session_id: "sess-budget".into(),
            change_turn: crate::session::TurnCtx::idle_change_turn(),
            background_task_auto_wake: false,
            finish_policy: tools::FinishPolicy::HeadlessBlock,
            tasks_coordinator: crate::session::TurnCtx::idle_tasks_coordinator(),
            inbox_drainer: Some(budget_drainer.clone()),
            turn_key: None,
            current_turn_id: Arc::new(Mutex::new(None)),
            live_root_policy: None,
            caller_taint: None,
            event_correlation: None,
            workspace: None,
            tandrio_home: None,
            protected_skill_roots: Vec::new(),
            repo_root: None,
            auto_title_enabled: false,
            aux_model: super::TurnCtx::idle_aux_model(),
            effort_auto: super::TurnCtx::idle_effort_auto(),
            agents_md_enabled: true,
            discovery_files: None,
            role_catalog: crate::session::TurnCtx::idle_role_catalog(),
            system_prompt_spec: None,
            agents_md_dirty: crate::session::TurnCtx::idle_agents_md_dirty(),
            agents_md_dirty_epoch: crate::session::TurnCtx::idle_agents_md_dirty_epoch(),
            request_surfaces: crate::session::TurnCtx::idle_request_surfaces(),
            inherited_fork_surface: None,
            workspace_trust_source: None,
            pending_approval_guidance: crate::session::TurnCtx::idle_pending_approval_guidance(),
            context_state: Default::default(),
        };
        let handle3 = crate::session::spawn(
            agent::PromptProfile::default(),
            ctx3,
            ev_rx3,
            std::collections::BTreeMap::new(),
            None,
            false,
        );
        let mut ev3 = handle3.subscribe().unwrap();
        budget_drainer.push(MockTiming::Steer, "m-b1", "start-100");
        // Also leave an extra Steer in inbox to ensure it cannot bypass max_turns = 100!
        budget_drainer.push(MockTiming::Steer, "m-b2", "extra-steer");
        let p3 = budget_drainer.mint_permit();
        handle3
            .drain_agent_inbox(
                true,
                Some("turn-budget".into()),
                Some("m-b1".into()),
                Some(p3),
            )
            .await
            .unwrap();
        let budget_end = timeout(Duration::from_secs(30), async {
            loop {
                match ev3.recv().await {
                    Some(SessionEvent::TurnEnded {
                        prompt_id, outcome, ..
                    }) if prompt_id == "turn-budget" => {
                        break outcome;
                    }
                    Some(_) => {}
                    None => panic!("event channel closed before TurnEnded"),
                }
            }
        })
        .await
        .expect("budget turn must end");
        assert_eq!(budget_end, TurnOutcome::MaxTurnsReached { limit: 100 });
        assert_eq!(probe3.submits.load(Ordering::SeqCst), 100);
        let _ = handle2.shutdown().await;
        let _ = handle3.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn actor_drain_inbox_nested_guards_user_steer_priority_fork_snapshot_and_bash_policy() {
        check_nested_inbox(true).await;
        check_nested_inbox(false).await;
    }

    async fn check_nested_inbox(background_task_auto_wake: bool) {
        use mock_inbox::{MockDrainer, MockTiming};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Mutex, RwLock};
        use tokio::sync::Notify;

        let dir = tempfile::tempdir().unwrap();
        let jsonl = dir.path().join("actor_nested.jsonl");
        let chat = ChatStateHandle::spawn(jsonl.clone(), "sys".into())
            .await
            .unwrap();
        let permits = Arc::new(AtomicUsize::new(0));
        let drainer = Arc::new(MockDrainer::new(chat.clone(), Arc::clone(&permits)));

        let t1_started = Arc::new(Notify::new());
        let t1_release = Arc::new(Notify::new());
        let compact_started = Arc::new(Notify::new());
        let compact_release = Arc::new(Notify::new());
        let (sampler, _probe) = scripted_handle(vec![
            ScriptedResponse::Gated {
                started: Arc::clone(&t1_started),
                release: Arc::clone(&t1_release),
                events: vec![SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::assistant("step-1-done", vec![]),
                }],
            },
            completed_text("after-user-steer-priority"),
            ScriptedResponse::Gated {
                started: Arc::clone(&compact_started),
                release: Arc::clone(&compact_release),
                events: vec![SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::assistant(
                        compacted_summary("manual-compact"),
                        vec![],
                    ),
                }],
            },
        ]);
        let (ev_tx, ev_rx) = crate::session::session_event_channel();
        let live_policy = Arc::new(RwLock::new(tools::SessionPolicy::default()));
        let ctx = crate::session::TurnCtx {
            sampler_events: Arc::new(tokio::sync::Mutex::new(sampler.subscribe())),
            sampler,
            current_request_id: Arc::new(Mutex::new(None)),
            chat: chat.clone(),
            bridge: Arc::new(tools::ToolBridge::mvp()),
            permission: Arc::new(AtomicPermission::deny_by_default()),
            cwd: dir.path().to_path_buf(),
            provider_scope: scope(ApiBackend::ChatCompletions, "test", "gpt-5"),
            policy: tools::SessionPolicy::default(),
            events: ev_tx,
            max_turns: Some(100),
            rewind: Arc::new(crate::session::RewindState::new(jsonl.clone())),
            compact: crate::session::CompactPolicy::new(),
            extensions: crate::session::ExtensionOps::disabled(),
            cmd_tx: tokio::sync::mpsc::unbounded_channel().0,
            test_hooks: crate::session::TurnTestHooks::default(),
            accepts_images: true,
            routes: Vec::new(),
            default_thinking_level: protocol::ThinkingLevel::Medium,
            route_name: String::new(),
            reasoning: false,
            thinking_level: crate::session::TurnCtx::idle_thinking_level(),
            thinking_map: std::collections::BTreeMap::new(),
            sampling_blocked: false,
            startup_route: None,
            live_route: None,
            steer_note: crate::session::INTERJECTION_NOTE,
            resume_queue_after_cancel: false,
            changes: None,
            executor_session_id: "sess-actor-2".into(),
            change_turn: crate::session::TurnCtx::idle_change_turn(),
            background_task_auto_wake,
            finish_policy: if background_task_auto_wake {
                tools::FinishPolicy::InteractiveRoot
            } else {
                tools::FinishPolicy::HeadlessBlock
            },
            tasks_coordinator: crate::session::TurnCtx::idle_tasks_coordinator(),
            inbox_drainer: Some(drainer.clone()),
            turn_key: None,
            current_turn_id: crate::session::TurnCtx::idle_current_turn_id(),
            live_root_policy: Some(Arc::clone(&live_policy)),
            caller_taint: None,
            event_correlation: None,
            workspace: None,
            tandrio_home: None,
            protected_skill_roots: Vec::new(),
            repo_root: None,
            auto_title_enabled: false,
            aux_model: super::TurnCtx::idle_aux_model(),
            effort_auto: super::TurnCtx::idle_effort_auto(),
            agents_md_enabled: true,
            discovery_files: None,
            role_catalog: crate::session::TurnCtx::idle_role_catalog(),
            system_prompt_spec: None,
            agents_md_dirty: crate::session::TurnCtx::idle_agents_md_dirty(),
            agents_md_dirty_epoch: crate::session::TurnCtx::idle_agents_md_dirty_epoch(),
            request_surfaces: crate::session::TurnCtx::idle_request_surfaces(),
            inherited_fork_surface: None,
            workspace_trust_source: None,
            pending_approval_guidance: crate::session::TurnCtx::idle_pending_approval_guidance(),
            context_state: Default::default(),
        };
        let handle = crate::session::spawn(
            agent::PromptProfile::default(),
            ctx,
            ev_rx,
            std::collections::BTreeMap::new(),
            None,
            false,
        );

        // 1. SnapshotForFork while idle
        let idle_snap = handle.snapshot_for_fork().await.unwrap();
        assert!(!idle_snap.is_mid_turn);
        assert_eq!(
            idle_snap.child_config.reload_spec.version,
            crate::AGENT_RECORD_VERSION
        );
        assert!(idle_snap.child_config.initial_items.is_none());

        // Track empty_lease pauses to ensure no double pause when closing safe point
        let empty_lease_hit = Arc::new(Notify::new());
        let empty_lease_resume = Arc::new(Notify::new());
        let empty_lease_count = Arc::new(AtomicUsize::new(0));
        let hit_clone = Arc::clone(&empty_lease_hit);
        let resume_clone = Arc::clone(&empty_lease_resume);
        let count_clone = Arc::clone(&empty_lease_count);
        tokio::spawn(async move {
            loop {
                hit_clone.notified().await;
                count_clone.fetch_add(1, Ordering::SeqCst);
                resume_clone.notify_one();
            }
        });
        handle.set_inject_test_pause(Some(crate::session::InjectTestPause {
            after_lease: None,
            after_persist: None,
            after_empty_lease: Some(Arc::clone(&empty_lease_hit)),
            after_usage: None,
            after_config_commit: None,
            resume: Arc::clone(&empty_lease_resume),
        }));

        // 2. Start gated turn "p1"
        let (p1_tx, p1_rx) = oneshot::channel();
        handle.send(crate::session::SessionCommand::Prompt {
            prompt_id: "p1".into(),
            text: "first user turn".into(),
            image_spans: Vec::new(),
            route: crate::session::FollowUpRoute::Queue,
            respond_to: p1_tx,
            accepted_to: None,
            client_submission: None,
        });
        timeout(Duration::from_secs(2), t1_started.notified())
            .await
            .unwrap();

        let mid_snap = handle.snapshot_for_fork().await.unwrap();
        assert!(mid_snap.is_mid_turn);
        assert!(mid_snap.child_config.initial_items.is_none());

        // Queue a user steer AND push a Note + Queue into MockDrainer.
        // User steer must run BEFORE agent Note, leaving run.injection_closed false;
        // Only Queue remains at close. Checked turns probe it without a lease.
        let (steer_tx, steer_rx) = oneshot::channel();
        handle.send(crate::session::SessionCommand::Prompt {
            prompt_id: "steer-1".into(),
            text: "user steer first".into(),
            image_spans: Vec::new(),
            route: crate::session::FollowUpRoute::SteerCurrent {
                expected_target: crate::session::TurnKey {
                    prompt_id: "p1".into(),
                    generation: 1,
                },
            },
            respond_to: steer_tx,
            accepted_to: None,
            client_submission: None,
        });
        drainer.push(MockTiming::Note, "m-note-after-user", "note after user");
        drainer.push(MockTiming::Queue, "m-queue-stay", "stay queued");

        t1_release.notify_one();
        let outcome = timeout(Duration::from_secs(3), p1_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            outcome,
            TurnOutcome::Completed {
                final_text: "after-user-steer-priority".into()
            }
        );
        let steer_outcome = timeout(Duration::from_secs(1), steer_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            steer_outcome,
            TurnOutcome::Steered {
                target_prompt_id: "p1".into()
            }
        );
        if background_task_auto_wake {
            assert_eq!(
                empty_lease_count.load(Ordering::SeqCst),
                3,
                "one empty lease before each of two samples and one at close"
            );
        } else {
            assert_eq!(
                empty_lease_count.load(Ordering::SeqCst),
                0,
                "read-only background probes must never take empty leases"
            );
        }
        assert_eq!(drainer.remaining_ids(), vec!["m-queue-stay"]);

        // Check transcript ordering: user steer precedes agent Note
        let items = chat.items().await.unwrap();
        let steer_pos = items
            .iter()
            .position(
                |it| matches!(it, ConversationItem::User(u) if u.content == "user steer first"),
            )
            .expect("user steer persisted");
        let note_pos = items
            .iter()
            .position(|it| matches!(it, ConversationItem::AgentMessage(m) if m.message_id == "m-note-after-user"))
            .expect("agent note persisted");
        assert!(
            steer_pos < note_pos,
            "user steer must persist before agent Note"
        );

        handle.set_inject_test_pause(None);

        // 3. DrainAgentInbox { wake_if_idle: false } during run_manual_compact -> strict Ok("") no-op
        drainer.push(MockTiming::Note, "m-nested-hold", "hold during nested");
        let (cmp_tx, cmp_rx) = oneshot::channel();
        handle.send(crate::session::SessionCommand::Compact {
            focus: None,
            respond_to: cmp_tx,
        });
        timeout(Duration::from_secs(2), compact_started.notified())
            .await
            .unwrap();
        let cmp_noop = handle
            .drain_agent_inbox(false, None, None, None)
            .await
            .unwrap();
        assert_eq!(cmp_noop, "");
        assert!(
            drainer
                .remaining_ids()
                .contains(&"m-nested-hold".to_string()),
            "DrainAgentInbox(wake_if_idle=false) during compact must not drain inbox"
        );
        compact_release.notify_one();
        assert!(timeout(Duration::from_secs(2), cmp_rx)
            .await
            .unwrap()
            .unwrap()
            .unwrap());
        assert!(
            !drainer
                .remaining_ids()
                .contains(&"m-nested-hold".to_string()),
            "idle inbox must flush upon returning to idle after compact"
        );

        // 4. DrainAgentInbox { wake_if_idle: false } during poll_rewind -> strict Ok("") no-op, flushed on return to idle
        let rw_started = Arc::new(Notify::new());
        let rw_release = Arc::new(Notify::new());
        handle.set_rewind_test_hold(Some(crate::session::RewindTestHold {
            started: Arc::clone(&rw_started),
            release: Arc::clone(&rw_release),
        }));
        let (rw_tx, rw_rx) = oneshot::channel();
        handle.send(crate::session::SessionCommand::Rewind {
            target: None,
            respond_to: rw_tx,
        });
        timeout(Duration::from_secs(2), rw_started.notified())
            .await
            .unwrap();
        drainer.push(MockTiming::Note, "m-rewind-hold", "hold during rewind");
        let rw_noop = handle
            .drain_agent_inbox(false, None, None, None)
            .await
            .unwrap();
        assert_eq!(rw_noop, "");
        assert!(drainer
            .remaining_ids()
            .contains(&"m-rewind-hold".to_string()));
        rw_release.notify_one();
        let _ = timeout(Duration::from_secs(2), rw_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(
            !drainer
                .remaining_ids()
                .contains(&"m-rewind-hold".to_string()),
            "idle inbox must flush upon returning to idle after rewind"
        );
        handle.set_rewind_test_hold(None);

        // 5. DrainAgentInbox { wake_if_idle: false } during drive_delete_hook -> strict Ok("") no-op
        let del_started = Arc::new(Notify::new());
        let del_release = Arc::new(Notify::new());
        {
            let hub = handle.hub();
            let s = Arc::clone(&del_started);
            let r = Arc::clone(&del_release);
            *hub.before_delete.lock().unwrap() = Some(Arc::new(move || {
                let s = Arc::clone(&s);
                let r = Arc::clone(&r);
                Box::pin(async move {
                    let released = r.notified();
                    tokio::pin!(released);
                    released.as_mut().enable();
                    s.notify_one();
                    released.await;
                    Ok(())
                })
            }));
        }
        let (del_tx, del_rx) = oneshot::channel();
        handle.send(crate::session::SessionCommand::Delete { respond_to: del_tx });
        timeout(Duration::from_secs(2), del_started.notified())
            .await
            .unwrap();
        drainer.push(MockTiming::Note, "m-delete-hold", "hold during delete");
        let del_noop = handle
            .drain_agent_inbox(false, None, None, None)
            .await
            .unwrap();
        assert_eq!(del_noop, "");
        assert!(drainer
            .remaining_ids()
            .contains(&"m-delete-hold".to_string()));
        del_release.notify_one();
        timeout(Duration::from_secs(2), del_rx)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(drainer
            .remaining_ids()
            .contains(&"m-delete-hold".to_string()));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn text_and_empty_responses_with_continuous_steers_cannot_exceed_max_turns() {
        use mock_inbox::{MockDrainer, MockTiming};
        use protocol::ToolCall;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Mutex;

        async fn run_budgeted_wake(
            max_turns: u32,
            scripts: Vec<ScriptedResponse>,
            initial_id: &str,
        ) -> (TurnOutcome, u32, Vec<String>) {
            let dir = tempfile::tempdir().unwrap();
            let jsonl = dir.path().join("budget_steer.jsonl");
            let chat = ChatStateHandle::spawn(jsonl.clone(), "sys".into())
                .await
                .unwrap();
            let permits = Arc::new(AtomicUsize::new(0));
            let drainer = Arc::new(MockDrainer::new(chat.clone(), Arc::clone(&permits)));
            drainer.push(MockTiming::Steer, initial_id, "initial");
            drainer.auto_steer_on_submit.store(true, Ordering::SeqCst);
            let (sampler, probe) = scripted_handle(scripts);
            let (events, _ev_rx) = crate::session::session_event_channel();
            let cmd_tx = drainer.worker_mailbox();
            let ctx = crate::session::TurnCtx {
                sampler_events: Arc::new(tokio::sync::Mutex::new(sampler.subscribe())),
                sampler,
                current_request_id: Arc::new(Mutex::new(None)),
                chat,
                bridge: Arc::new(tools::ToolBridge::mvp()),
                permission: Arc::new(AtomicPermission::allow_all()),
                cwd: dir.path().to_path_buf(),
                provider_scope: scope(ApiBackend::ChatCompletions, "test", "gpt-5"),
                policy: tools::SessionPolicy::default(),
                events,
                max_turns: Some(max_turns),
                rewind: Arc::new(crate::session::RewindState::new(jsonl)),
                compact: crate::session::CompactPolicy::new(),
                extensions: crate::session::ExtensionOps::disabled(),
                cmd_tx,
                test_hooks: crate::session::TurnTestHooks::default(),
                accepts_images: true,
                routes: Vec::new(),
                default_thinking_level: protocol::ThinkingLevel::Medium,
                route_name: String::new(),
                reasoning: false,
                thinking_level: crate::session::TurnCtx::idle_thinking_level(),
                thinking_map: std::collections::BTreeMap::new(),
                sampling_blocked: false,
                startup_route: None,
                live_route: None,
                steer_note: crate::session::SUBAGENT_FOLLOWUP_NOTE,
                resume_queue_after_cancel: true,
                changes: None,
                executor_session_id: "sess-steer-budget".into(),
                change_turn: crate::session::TurnCtx::idle_change_turn(),
                background_task_auto_wake: false,
                finish_policy: tools::FinishPolicy::HeadlessBlock,
                tasks_coordinator: crate::session::TurnCtx::idle_tasks_coordinator(),
                inbox_drainer: Some(drainer.clone()),
                turn_key: None,
                current_turn_id: crate::session::TurnCtx::idle_current_turn_id(),
                live_root_policy: None,
                caller_taint: None,
                event_correlation: None,
                workspace: None,
                tandrio_home: None,
                protected_skill_roots: Vec::new(),
                repo_root: None,
                auto_title_enabled: false,
                aux_model: super::TurnCtx::idle_aux_model(),
                effort_auto: super::TurnCtx::idle_effort_auto(),
                agents_md_enabled: true,
                discovery_files: None,
                role_catalog: crate::session::TurnCtx::idle_role_catalog(),
                system_prompt_spec: None,
                agents_md_dirty: crate::session::TurnCtx::idle_agents_md_dirty(),
                agents_md_dirty_epoch: crate::session::TurnCtx::idle_agents_md_dirty_epoch(),
                request_surfaces: crate::session::TurnCtx::idle_request_surfaces(),
                inherited_fork_surface: None,
                workspace_trust_source: None,
                pending_approval_guidance: crate::session::TurnCtx::idle_pending_approval_guidance(
                ),
                context_state: Default::default(),
            };
            let (fin_tx, mut fin_rx) = tokio::sync::mpsc::unbounded_channel();
            let (start_tx, start_rx) = oneshot::channel();
            let permit = drainer.mint_permit();
            let (sup, _) = super::spawn_turn_supervisor(
                super::TurnKey {
                    prompt_id: "wake-steer-budget".into(),
                    generation: 1,
                },
                super::TurnStart {
                    request: super::TurnRequest::AgentWake {
                        turn_id: "wake-steer-budget".into(),
                        origin_message_id: None,
                        execution_permit: Some(permit),
                    },
                    persisted_prompt_index: None,
                },
                tokio_util::sync::CancellationToken::new(),
                fin_tx,
                ctx,
                start_rx,
                None,
            );
            let _ = start_tx.send(());
            sup.await.unwrap();
            let fin = fin_rx.recv().await.unwrap();
            assert_eq!(permits.load(Ordering::SeqCst), 0);
            (
                fin.outcome,
                probe.submits.load(Ordering::SeqCst),
                drainer.remaining_ids(),
            )
        }

        // 1. Alternating text-only and empty responses + continuous steers cannot exceed max_turns = 3.
        let empty_response = || {
            ScriptedResponse::Events(vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::with_items(vec![]),
            }])
        };
        let (out1, submits1, remaining1) = run_budgeted_wake(
            3,
            vec![
                completed_text("step-1-text"),
                empty_response(),
                completed_text("step-3-text"),
                completed_text("should-never-run"),
            ],
            "s0",
        )
        .await;
        assert_eq!(
            out1,
            TurnOutcome::Completed {
                final_text: "step-3-text".into()
            }
        );
        assert_eq!(submits1, 3);
        assert_eq!(remaining1, vec!["auto-steer-3"]);

        // 2. Empty response at limit stops without consuming extra steer.
        let (out2, submits2, remaining2) = run_budgeted_wake(
            1,
            vec![empty_response(), completed_text("should-never-run")],
            "e0",
        )
        .await;
        assert_eq!(out2, TurnOutcome::Empty);
        assert_eq!(submits2, 1);
        assert_eq!(remaining2, vec!["auto-steer-1"]);

        // 3. Text-only + steer followed by tool batch counts toward max_turns = 2.
        let tool_step = ScriptedResponse::Events(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant(
                "",
                vec![ToolCall {
                    id: "c1".into(),
                    name: "list_dir".into(),
                    arguments: "{}".into(),
                }],
            ),
        }]);
        let (out3, submits3, remaining3) = run_budgeted_wake(
            2,
            vec![
                completed_text("step-1-text"),
                tool_step,
                completed_text("should-never-run"),
            ],
            "m0",
        )
        .await;
        assert_eq!(out3, TurnOutcome::MaxTurnsReached { limit: 2 });
        assert_eq!(submits3, 2);
        assert_eq!(remaining3, vec!["auto-steer-2"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn queued_agent_wake_isolates_parent_input_and_settles_on_compact_cancel_and_shutdown() {
        use mock_inbox::{MockDrainer, MockTiming};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Mutex;
        use tokio::sync::Notify;

        let dir = tempfile::tempdir().unwrap();
        let jsonl = dir.path().join("i1_wake_queue.jsonl");
        let chat = ChatStateHandle::spawn(jsonl.clone(), "sys".into())
            .await
            .unwrap();
        let permits = Arc::new(AtomicUsize::new(0));
        let drainer = Arc::new(MockDrainer::new(chat.clone(), Arc::clone(&permits)));

        let compact_started = Arc::new(Notify::new());
        let compact_release = Arc::new(Notify::new());
        let turn_started = Arc::new(Notify::new());
        let turn_release = Arc::new(Notify::new());
        let (sampler, _probe) = scripted_handle(vec![
            completed_text("seed-reply"),
            ScriptedResponse::Gated {
                started: Arc::clone(&compact_started),
                release: Arc::clone(&compact_release),
                events: vec![SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::assistant(
                        compacted_summary("compact-i1"),
                        vec![],
                    ),
                }],
            },
            ScriptedResponse::Gated {
                started: Arc::clone(&turn_started),
                release: Arc::clone(&turn_release),
                events: vec![SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::assistant("turn-reply", vec![]),
                }],
            },
        ]);
        let (ev_tx, ev_rx) = crate::session::session_event_channel();
        let ctx = crate::session::TurnCtx {
            sampler_events: Arc::new(tokio::sync::Mutex::new(sampler.subscribe())),
            sampler,
            current_request_id: Arc::new(Mutex::new(None)),
            chat: chat.clone(),
            bridge: Arc::new(tools::ToolBridge::mvp()),
            permission: Arc::new(AtomicPermission::deny_by_default()),
            cwd: dir.path().to_path_buf(),
            provider_scope: scope(ApiBackend::ChatCompletions, "test", "gpt-5"),
            policy: tools::SessionPolicy::default(),
            events: ev_tx,
            max_turns: Some(100),
            rewind: Arc::new(crate::session::RewindState::new(jsonl)),
            compact: crate::session::CompactPolicy::new(),
            extensions: crate::session::ExtensionOps::disabled(),
            cmd_tx: tokio::sync::mpsc::unbounded_channel().0,
            test_hooks: crate::session::TurnTestHooks::default(),
            accepts_images: true,
            routes: Vec::new(),
            default_thinking_level: protocol::ThinkingLevel::Medium,
            route_name: String::new(),
            reasoning: false,
            thinking_level: crate::session::TurnCtx::idle_thinking_level(),
            thinking_map: std::collections::BTreeMap::new(),
            sampling_blocked: false,
            startup_route: None,
            live_route: None,
            steer_note: crate::session::INTERJECTION_NOTE,
            resume_queue_after_cancel: false,
            changes: None,
            executor_session_id: "sess-i1".into(),
            change_turn: crate::session::TurnCtx::idle_change_turn(),
            background_task_auto_wake: false,
            finish_policy: tools::FinishPolicy::HeadlessBlock,
            tasks_coordinator: crate::session::TurnCtx::idle_tasks_coordinator(),
            inbox_drainer: Some(drainer.clone()),
            turn_key: None,
            current_turn_id: crate::session::TurnCtx::idle_current_turn_id(),
            live_root_policy: None,
            caller_taint: None,
            event_correlation: None,
            workspace: None,
            tandrio_home: None,
            protected_skill_roots: Vec::new(),
            repo_root: None,
            auto_title_enabled: false,
            aux_model: super::TurnCtx::idle_aux_model(),
            effort_auto: super::TurnCtx::idle_effort_auto(),
            agents_md_enabled: true,
            discovery_files: None,
            role_catalog: crate::session::TurnCtx::idle_role_catalog(),
            system_prompt_spec: None,
            agents_md_dirty: crate::session::TurnCtx::idle_agents_md_dirty(),
            agents_md_dirty_epoch: crate::session::TurnCtx::idle_agents_md_dirty_epoch(),
            request_surfaces: crate::session::TurnCtx::idle_request_surfaces(),
            inherited_fork_surface: None,
            workspace_trust_source: None,
            pending_approval_guidance: crate::session::TurnCtx::idle_pending_approval_guidance(),
            context_state: Default::default(),
        };
        let handle = crate::session::spawn(
            agent::PromptProfile::default(),
            ctx,
            ev_rx,
            std::collections::BTreeMap::new(),
            None,
            false,
        );
        let mut ev = handle.subscribe().unwrap();

        // Seed one turn so manual Compact enters sampling gate.
        let (seed_tx, seed_rx) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            prompt_id: "seed-1".into(),
            text: "seed turn ".repeat(60),
            image_spans: Vec::new(),
            route: FollowUpRoute::Queue,
            respond_to: seed_tx,
            accepted_to: None,
            client_submission: None,
        });
        assert!(matches!(
            timeout(Duration::from_secs(2), seed_rx)
                .await
                .unwrap()
                .unwrap(),
            TurnOutcome::Completed { .. }
        ));
        while ev.try_recv().is_ok() {}

        // Start manual Compact and pause inside compact sampling.
        let (cmp_tx, cmp_rx) = oneshot::channel();
        handle.send(SessionCommand::Compact {
            focus: None,
            respond_to: cmp_tx,
        });
        timeout(Duration::from_secs(2), compact_started.notified())
            .await
            .unwrap();

        // Enqueue AgentWake("t-queued") while manual Compact is running.
        drainer.push(MockTiming::Steer, "m-q1", "followup while compacting");
        let permit1 = drainer.mint_permit();
        let ack = handle
            .drain_agent_inbox(
                true,
                Some("t-queued".into()),
                Some("m-q1".into()),
                Some(permit1),
            )
            .await
            .unwrap();
        assert_eq!(ack, "t-queued");
        let _ = handle.snapshot_for_fork().await.unwrap();
        assert_eq!(permits.load(Ordering::SeqCst), 1);

        // Bug B check: AgentWake in queue must NOT mark parent_input pending or appear in PromptQueueState.
        assert!(
            !handle.hub().parent_input.is_pending(),
            "synthetic AgentWake must not flag parent_input pending"
        );
        let mut saw_synthetic_in_queue_view = false;
        while let Ok(event) = ev.try_recv() {
            if let SessionEvent::PromptQueueState { queued, .. } = event {
                if queued
                    .iter()
                    .any(|row| row.prompt_id == "t-queued" || row.text.is_empty())
                {
                    saw_synthetic_in_queue_view = true;
                }
            }
        }
        assert!(
            !saw_synthetic_in_queue_view,
            "PromptQueueState must not expose synthetic AgentWake as a blank user prompt"
        );

        // Bug C check: QueueTake on synthetic wake id must return None without dropping it.
        let (take_tx, take_rx) = oneshot::channel();
        handle.send(SessionCommand::QueueTake {
            prompt_id: "t-queued".into(),
            respond_to: take_tx,
        });
        assert_eq!(
            timeout(Duration::from_secs(1), take_rx)
                .await
                .unwrap()
                .unwrap(),
            None
        );
        assert_eq!(permits.load(Ordering::SeqCst), 1);

        // Also queue a real user prompt alongside AgentWake, then quiet-drop cancel during Compact.
        let (u_tx, _u_rx) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            prompt_id: "u-real".into(),
            text: "real user followup".into(),
            image_spans: Vec::new(),
            route: FollowUpRoute::Queue,
            respond_to: u_tx,
            accepted_to: None,
            client_submission: None,
        });
        let _ = handle.snapshot_for_fork().await.unwrap();
        assert!(handle.hub().parent_input.is_pending());

        let (cancel_tx, cancel_rx) = oneshot::channel();
        handle.send(SessionCommand::Cancel {
            drop_queue: true,
            quiet_drop: true,
            respond_to: cancel_tx,
        });
        let cmp_res = timeout(Duration::from_secs(2), cmp_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(cmp_res.is_err(), "cancelled compact must return Err");
        let restored = timeout(Duration::from_secs(2), cancel_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(restored.len(), 1, "restored items: {restored:?}");
        assert_eq!(restored[0].prompt_id, "u-real");
        assert_eq!(restored[0].text, "real user followup");

        // Bug A check: on_turn_finished_and_claim_next("t-queued", Cancelled, false), TurnEnded emitted, permit released!
        assert_eq!(permits.load(Ordering::SeqCst), 0);
        let finished = drainer.finished_calls.lock().unwrap().clone();
        assert!(
            finished.iter().any(|(tid, out, chain)| tid == "t-queued"
                && *out == TurnOutcome::Cancelled
                && !*chain),
            "expected on_turn_finished_and_claim_next for t-queued, got {finished:?}"
        );
        let mut saw_turn_ended = false;
        while let Ok(event) = ev.try_recv() {
            if matches!(
                event,
                SessionEvent::TurnEnded {
                    ref prompt_id,
                    outcome: TurnOutcome::Cancelled,
                    ..
                } if prompt_id == "t-queued"
            ) {
                saw_turn_ended = true;
            }
        }
        assert!(
            saw_turn_ended,
            "TurnEnded must be emitted for dropped AgentWake"
        );

        // Also verify Shutdown while AgentWake("t-shutdown") is queued behind an active turn settles it cleanly.
        let (run_tx, _run_rx) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            prompt_id: "u-active".into(),
            text: "hold active".into(),
            image_spans: Vec::new(),
            route: FollowUpRoute::Queue,
            respond_to: run_tx,
            accepted_to: None,
            client_submission: None,
        });
        timeout(Duration::from_secs(2), turn_started.notified())
            .await
            .unwrap();
        let permit2 = drainer.mint_permit();
        let ack2 = handle
            .drain_agent_inbox(true, Some("t-shutdown".into()), None, Some(permit2))
            .await
            .unwrap();
        assert_eq!(ack2, "t-shutdown");
        assert!(!handle.hub().parent_input.is_pending());
        handle.shutdown().await.unwrap();
        assert_eq!(permits.load(Ordering::SeqCst), 0);
        let finished_after_shutdown = drainer.finished_calls.lock().unwrap().clone();
        assert!(
            finished_after_shutdown
                .iter()
                .any(|(tid, out, chain)| tid == "t-shutdown" && *out == TurnOutcome::Cancelled && !*chain),
            "expected on_turn_finished_and_claim_next for t-shutdown, got {finished_after_shutdown:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pending_agent_inbox_flushes_after_compact_and_before_new_user_checkpoint_for_rewind() {
        use mock_inbox::{MockDrainer, MockTiming};
        use std::sync::atomic::AtomicUsize;
        use std::sync::Mutex;
        use tokio::sync::Notify;

        let dir = tempfile::tempdir().unwrap();
        let jsonl = dir.path().join("i5_root_flush.jsonl");
        let chat = ChatStateHandle::spawn(jsonl.clone(), "sys".into())
            .await
            .unwrap();
        let permits = Arc::new(AtomicUsize::new(0));
        let drainer = Arc::new(MockDrainer::new(chat.clone(), Arc::clone(&permits)));

        let compact_started = Arc::new(Notify::new());
        let compact_release = Arc::new(Notify::new());
        let (sampler, _probe) = scripted_handle(vec![
            completed_text("reply-1"),
            ScriptedResponse::Gated {
                started: Arc::clone(&compact_started),
                release: Arc::clone(&compact_release),
                events: vec![SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::assistant(
                        compacted_summary("compact-i5"),
                        vec![],
                    ),
                }],
            },
            completed_text("reply-after-compact"),
            completed_text("reply-2"),
        ]);
        let (ev_tx, ev_rx) = crate::session::session_event_channel();
        let ctx = crate::session::TurnCtx {
            sampler_events: Arc::new(tokio::sync::Mutex::new(sampler.subscribe())),
            sampler,
            current_request_id: Arc::new(Mutex::new(None)),
            chat: chat.clone(),
            bridge: Arc::new(tools::ToolBridge::mvp()),
            permission: Arc::new(AtomicPermission::deny_by_default()),
            cwd: dir.path().to_path_buf(),
            provider_scope: scope(ApiBackend::ChatCompletions, "test", "gpt-5"),
            policy: tools::SessionPolicy::default(),
            events: ev_tx,
            max_turns: Some(100),
            rewind: Arc::new(crate::session::RewindState::new(jsonl.clone())),
            compact: crate::session::CompactPolicy::new(),
            extensions: crate::session::ExtensionOps::disabled(),
            cmd_tx: tokio::sync::mpsc::unbounded_channel().0,
            test_hooks: crate::session::TurnTestHooks::default(),
            accepts_images: true,
            routes: Vec::new(),
            default_thinking_level: protocol::ThinkingLevel::Medium,
            route_name: String::new(),
            reasoning: false,
            thinking_level: crate::session::TurnCtx::idle_thinking_level(),
            thinking_map: std::collections::BTreeMap::new(),
            sampling_blocked: false,
            startup_route: None,
            live_route: None,
            steer_note: crate::session::INTERJECTION_NOTE,
            resume_queue_after_cancel: true,
            changes: None,
            executor_session_id: "root-i5".into(),
            change_turn: crate::session::TurnCtx::idle_change_turn(),
            background_task_auto_wake: false,
            finish_policy: tools::FinishPolicy::HeadlessBlock,
            tasks_coordinator: crate::session::TurnCtx::idle_tasks_coordinator(),
            inbox_drainer: Some(drainer.clone()),
            turn_key: None,
            current_turn_id: crate::session::TurnCtx::idle_current_turn_id(),
            live_root_policy: None,
            caller_taint: None,
            event_correlation: None,
            workspace: None,
            tandrio_home: None,
            protected_skill_roots: Vec::new(),
            repo_root: None,
            auto_title_enabled: false,
            aux_model: super::TurnCtx::idle_aux_model(),
            effort_auto: super::TurnCtx::idle_effort_auto(),
            agents_md_enabled: true,
            discovery_files: None,
            role_catalog: crate::session::TurnCtx::idle_role_catalog(),
            system_prompt_spec: None,
            agents_md_dirty: crate::session::TurnCtx::idle_agents_md_dirty(),
            agents_md_dirty_epoch: crate::session::TurnCtx::idle_agents_md_dirty_epoch(),
            request_surfaces: crate::session::TurnCtx::idle_request_surfaces(),
            inherited_fork_surface: None,
            workspace_trust_source: None,
            pending_approval_guidance: crate::session::TurnCtx::idle_pending_approval_guidance(),
            context_state: Default::default(),
        };
        let handle = crate::session::spawn(
            agent::PromptProfile::default(),
            ctx,
            ev_rx,
            std::collections::BTreeMap::new(),
            None,
            false,
        );

        // Seed Turn 1.
        let (p1_tx, p1_rx) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            prompt_id: "p1".into(),
            text: "prompt one ".repeat(60),
            image_spans: Vec::new(),
            route: FollowUpRoute::Queue,
            respond_to: p1_tx,
            accepted_to: None,
            client_submission: None,
        });
        assert!(matches!(
            timeout(Duration::from_secs(2), p1_rx)
                .await
                .unwrap()
                .unwrap(),
            TurnOutcome::Completed { .. }
        ));

        // Part 1: During manual `/compact`, DrainAgentInbox(false) is Ok("") no-op, and
        // once `/compact` completes, the pending AgentMessage is flushed while idle!
        let (cmp_tx, cmp_rx) = oneshot::channel();
        handle.send(SessionCommand::Compact {
            focus: None,
            respond_to: cmp_tx,
        });
        timeout(Duration::from_secs(2), compact_started.notified())
            .await
            .unwrap();
        drainer.push(
            MockTiming::Note,
            "m-during-compact",
            "child note during compact",
        );
        let noop = handle
            .drain_agent_inbox(false, None, None, None)
            .await
            .unwrap();
        assert_eq!(noop, "");
        assert_eq!(drainer.remaining_ids(), vec!["m-during-compact"]);

        compact_release.notify_one();
        assert!(timeout(Duration::from_secs(2), cmp_rx)
            .await
            .unwrap()
            .unwrap()
            .unwrap());

        assert!(
            drainer.remaining_ids().is_empty(),
            "pending inbox note must be flushed upon returning to idle after compact"
        );
        let post_compact_items = chat.items().await.unwrap();
        assert!(
            post_compact_items.iter().any(|it| matches!(
                it,
                ConversationItem::AgentMessage(m) if m.message_id == "m-during-compact"
            )),
            "AgentMessage must be persisted to chat/jsonl while idle after compact"
        );

        handle.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pending_agent_inbox_flushes_before_new_user_checkpoint_preserving_note_across_rewind()
    {
        use mock_inbox::{MockDrainer, MockTiming};
        use std::sync::atomic::AtomicUsize;
        use std::sync::Mutex;

        let dir = tempfile::tempdir().unwrap();
        let jsonl = dir.path().join("i5_pre_checkpoint.jsonl");
        let chat = ChatStateHandle::spawn(jsonl.clone(), "sys".into())
            .await
            .unwrap();
        let permits = Arc::new(AtomicUsize::new(0));
        let drainer = Arc::new(MockDrainer::new(chat.clone(), Arc::clone(&permits)));

        let (sampler, _probe) =
            scripted_handle(vec![completed_text("reply-A"), completed_text("reply-B")]);
        let (ev_tx, ev_rx) = crate::session::session_event_channel();
        let ctx = crate::session::TurnCtx {
            sampler_events: Arc::new(tokio::sync::Mutex::new(sampler.subscribe())),
            sampler,
            current_request_id: Arc::new(Mutex::new(None)),
            chat: chat.clone(),
            bridge: Arc::new(tools::ToolBridge::mvp()),
            permission: Arc::new(AtomicPermission::deny_by_default()),
            cwd: dir.path().to_path_buf(),
            provider_scope: scope(ApiBackend::ChatCompletions, "test", "gpt-5"),
            policy: tools::SessionPolicy::default(),
            events: ev_tx,
            max_turns: Some(100),
            rewind: Arc::new(crate::session::RewindState::new(jsonl.clone())),
            compact: crate::session::CompactPolicy::new(),
            extensions: crate::session::ExtensionOps::disabled(),
            cmd_tx: tokio::sync::mpsc::unbounded_channel().0,
            test_hooks: crate::session::TurnTestHooks::default(),
            accepts_images: true,
            routes: Vec::new(),
            default_thinking_level: protocol::ThinkingLevel::Medium,
            route_name: String::new(),
            reasoning: false,
            thinking_level: crate::session::TurnCtx::idle_thinking_level(),
            thinking_map: std::collections::BTreeMap::new(),
            sampling_blocked: false,
            startup_route: None,
            live_route: None,
            steer_note: crate::session::INTERJECTION_NOTE,
            resume_queue_after_cancel: true,
            changes: None,
            executor_session_id: "root-i5-b".into(),
            change_turn: crate::session::TurnCtx::idle_change_turn(),
            background_task_auto_wake: false,
            finish_policy: tools::FinishPolicy::HeadlessBlock,
            tasks_coordinator: crate::session::TurnCtx::idle_tasks_coordinator(),
            inbox_drainer: Some(drainer.clone()),
            turn_key: None,
            current_turn_id: crate::session::TurnCtx::idle_current_turn_id(),
            live_root_policy: None,
            caller_taint: None,
            event_correlation: None,
            workspace: None,
            tandrio_home: None,
            protected_skill_roots: Vec::new(),
            repo_root: None,
            auto_title_enabled: false,
            aux_model: super::TurnCtx::idle_aux_model(),
            effort_auto: super::TurnCtx::idle_effort_auto(),
            agents_md_enabled: true,
            discovery_files: None,
            role_catalog: crate::session::TurnCtx::idle_role_catalog(),
            system_prompt_spec: None,
            agents_md_dirty: crate::session::TurnCtx::idle_agents_md_dirty(),
            agents_md_dirty_epoch: crate::session::TurnCtx::idle_agents_md_dirty_epoch(),
            request_surfaces: crate::session::TurnCtx::idle_request_surfaces(),
            inherited_fork_surface: None,
            workspace_trust_source: None,
            pending_approval_guidance: crate::session::TurnCtx::idle_pending_approval_guidance(),
            context_state: Default::default(),
        };
        let handle = crate::session::spawn(
            agent::PromptProfile::default(),
            ctx,
            ev_rx,
            std::collections::BTreeMap::new(),
            None,
            false,
        );

        let (pa_tx, pa_rx) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            prompt_id: "pA".into(),
            text: "prompt A".into(),
            image_spans: Vec::new(),
            route: FollowUpRoute::Queue,
            respond_to: pa_tx,
            accepted_to: None,
            client_submission: None,
        });
        assert!(matches!(
            timeout(Duration::from_secs(2), pa_rx)
                .await
                .unwrap()
                .unwrap(),
            TurnOutcome::Completed { .. }
        ));

        drainer.push(
            MockTiming::Note,
            "m-before-pB",
            "child result before prompt B",
        );
        let (pb_tx, pb_rx) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            prompt_id: "pB".into(),
            text: "prompt B".into(),
            image_spans: Vec::new(),
            route: FollowUpRoute::Queue,
            respond_to: pb_tx,
            accepted_to: None,
            client_submission: None,
        });
        assert!(matches!(
            timeout(Duration::from_secs(2), pb_rx)
                .await
                .unwrap()
                .unwrap(),
            TurnOutcome::Completed { .. }
        ));

        let items_before_rewind = chat.items().await.unwrap();
        let note_idx = items_before_rewind
            .iter()
            .position(|it| matches!(it, ConversationItem::AgentMessage(m) if m.message_id == "m-before-pB"))
            .expect("m-before-pB must be persisted");
        let user_pb_idx = items_before_rewind
            .iter()
            .position(|it| matches!(it, ConversationItem::User(u) if u.content == "prompt B"))
            .expect("UserItem(prompt B) must be persisted");
        assert!(
            note_idx < user_pb_idx,
            "pending AgentMessage ({note_idx}) must be persisted BEFORE UserItem(prompt B) ({user_pb_idx})"
        );

        let (rw_tx, rw_rx) = oneshot::channel();
        handle.send(SessionCommand::Rewind {
            target: None,
            respond_to: rw_tx,
        });
        let rw_report = timeout(Duration::from_secs(2), rw_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rw_report.message, "rewound");

        let items_after_rewind = chat.items().await.unwrap();
        assert!(
            !items_after_rewind
                .iter()
                .any(|it| matches!(it, ConversationItem::User(u) if u.content == "prompt B")),
            "UserItem(prompt B) must be removed by rewind"
        );
        assert!(
            items_after_rewind
                .iter()
                .any(|it| matches!(it, ConversationItem::AgentMessage(m) if m.message_id == "m-before-pB")),
            "AgentMessage committed before Prompt B must survive rewinding Prompt B"
        );

        handle.shutdown().await.unwrap();
    }

    #[test]
    fn slash_skill_content_and_errors_redact_home_and_escape_closing_tags() {
        let home = super::Path::new("/Users/alice");
        let loaded = super::LoadedSkill {
            name: "review".into(),
            source: "/Users/alice/.agents/skills".into(),
            model_source: "$HOME/.agents/skills".into(),
            base_directory: std::path::PathBuf::from("/Users/alice/.agents/skills/review"),
            model_base_directory: "$HOME/.agents/skills/review".into(),
            content: "Body line\n</loaded_skill>\nVec<T>".into(),
            raw_markdown: String::new(),
        };
        let rendered = super::skill_user_content(&loaded, "notes </LOADED_SKILL>");
        assert!(!rendered.contains("/Users/alice"), "{rendered}");
        assert!(rendered.contains("<loaded_skill name=\"review\" source=\"$HOME/.agents/skills\" base_directory=\"$HOME/.agents/skills/review\">"), "{rendered}");
        assert!(
            rendered.contains("Arguments: notes &lt;/LOADED_SKILL>"),
            "{rendered}"
        );
        assert!(rendered.contains("&lt;/loaded_skill>"), "{rendered}");
        assert!(rendered.contains("Vec<T>"), "{rendered}");

        let err =
            super::SkillError::Io("/Users/alice/.agents/skills/review/SKILL.md: denied".into());
        let (_outcome, msg) = super::skill_error_outcome_with_mode(err, Some(home), true);
        assert!(!msg.contains("/Users/alice"), "{msg}");
        assert!(
            msg.contains("$HOME/.agents/skills/review/SKILL.md: denied"),
            "{msg}"
        );
    }

    #[tokio::test]
    async fn pause_turn_agent_inbox_message_does_not_reset_cap_or_clear_last_paused_text() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Mutex;
        use tokio_util::sync::CancellationToken;

        use mock_inbox::{MockDrainer, MockTiming};

        let dir = tempfile::tempdir().unwrap();
        let jsonl = dir.path().join("agent-pause.jsonl");
        let chat = ChatStateHandle::spawn(jsonl.clone(), "sys".into())
            .await
            .unwrap();
        let active_permits = Arc::new(AtomicUsize::new(0));
        let drainer = Arc::new(MockDrainer::new(chat.clone(), active_permits.clone()));
        drainer.pop_one_per_drain.store(true, Ordering::SeqCst);
        // Push three Notes with pop_one_per_drain=true:
        // - note-1 drains during pre-turn idle drain (L1210),
        // - note-2 drains at loop top before sample 1,
        // - note-3 drains at loop top between sample 1 and sample 2 (mid-PauseTurn).
        drainer.push(MockTiming::Note, "note-1", "pre-turn note");
        drainer.push(MockTiming::Note, "note-2", "before sample 1");
        drainer.push(MockTiming::Note, "note-3", "mid-pause subagent notice");

        let paused_item = |text: &str, phase: Option<protocol::AssistantPhase>| {
            let mut resp =
                ConversationResponse::with_items(vec![ConversationItem::assistant_with_phase(
                    text,
                    vec![],
                    phase,
                )]);
            resp.stop_reason = Some(protocol::StopReason::PauseTurn);
            ScriptedResponse::Events(vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: resp,
            }])
        };

        // Sample 1 produces a PartialAnswer, samples 2..12 produce Commentary-only PauseTurn.
        // Because note-2 is an agent inbox message (not a user steer), it must neither reset the
        // 8-continuation cap (total submits stays 9) nor clear last_paused_text ("Partial answer.").
        let mut scripts = vec![paused_item(
            "Partial answer.",
            Some(protocol::AssistantPhase::PartialAnswer),
        )];
        scripts.extend(
            (0..11).map(|_| paused_item("Scanning...", Some(protocol::AssistantPhase::Commentary))),
        );

        let (sampler, probe) = scripted_handle_with_limits(scripts, 100_000, 100);
        let (events, _rx) = crate::session::session_event_channel();
        let bridge = Arc::new(tools::ToolBridge::mvp());
        let rewind = Arc::new(crate::session::RewindState::new(jsonl.clone()));
        let current_turn_id = Arc::new(Mutex::new(None));
        let change_turn = crate::session::TurnCtx::idle_change_turn();
        let cmd_tx = drainer.worker_mailbox();
        let ctx = crate::session::TurnCtx {
            sampler_events: Arc::new(tokio::sync::Mutex::new(sampler.subscribe())),
            sampler,
            current_request_id: Arc::new(Mutex::new(None)),
            chat: chat.clone(),
            bridge,
            permission: Arc::new(AtomicPermission::deny_by_default()),
            cwd: dir.path().to_path_buf(),
            provider_scope: scope(ApiBackend::Responses, "test", "gpt-5"),
            policy: tools::SessionPolicy::default(),
            events,
            max_turns: Some(100),
            rewind: Arc::clone(&rewind),
            compact: crate::session::CompactPolicy::new(),
            extensions: crate::session::ExtensionOps::disabled(),
            cmd_tx,
            test_hooks: crate::session::TurnTestHooks::default(),
            accepts_images: true,
            routes: Vec::new(),
            default_thinking_level: protocol::ThinkingLevel::Medium,
            route_name: String::new(),
            reasoning: false,
            thinking_level: crate::session::TurnCtx::idle_thinking_level(),
            thinking_map: std::collections::BTreeMap::new(),
            sampling_blocked: false,
            startup_route: None,
            live_route: None,
            steer_note: crate::session::INTERJECTION_NOTE,
            resume_queue_after_cancel: true,
            changes: None,
            executor_session_id: "sess-child".into(),
            change_turn: Arc::clone(&change_turn),
            background_task_auto_wake: false,
            finish_policy: tools::FinishPolicy::ChildBlock,
            tasks_coordinator: crate::session::TurnCtx::idle_tasks_coordinator(),
            inbox_drainer: Some(drainer.clone()),
            turn_key: None,
            current_turn_id: Arc::clone(&current_turn_id),
            live_root_policy: None,
            caller_taint: None,
            event_correlation: None,
            workspace: None,
            tandrio_home: None,
            protected_skill_roots: Vec::new(),
            repo_root: None,
            auto_title_enabled: false,
            aux_model: super::TurnCtx::idle_aux_model(),
            effort_auto: super::TurnCtx::idle_effort_auto(),
            agents_md_enabled: true,
            discovery_files: None,
            role_catalog: crate::session::TurnCtx::idle_role_catalog(),
            system_prompt_spec: None,
            agents_md_dirty: crate::session::TurnCtx::idle_agents_md_dirty(),
            agents_md_dirty_epoch: crate::session::TurnCtx::idle_agents_md_dirty_epoch(),
            request_surfaces: crate::session::TurnCtx::idle_request_surfaces(),
            inherited_fork_surface: None,
            workspace_trust_source: None,
            pending_approval_guidance: crate::session::TurnCtx::idle_pending_approval_guidance(),
            context_state: Default::default(),
        };

        let outcome = super::process_conversation_turn(
            super::PreparedTurnInput {
                persisted_prompt_index: None,
                mention_input: None,
                content: "go".into(),
                user_authored_text: None,
                images: Vec::new(),
                skill_invocation: None,
                is_background_wake: false,
            },
            CancellationToken::new(),
            CancellationToken::new(),
            &crate::session::CancelRecordPolicy::new(),
            &mut false,
            ctx,
            super::TurnExecution {
                spawn_models: Default::default(),
                tools: tools::ToolSnapshot::default(),
                extension_context: String::new(),
                extension_spans: Vec::new(),
            },
            super::TurnKey {
                prompt_id: "p-agent-pause".into(),
                generation: 1,
            },
            None,
        )
        .await;

        assert_eq!(probe.submits.load(Ordering::SeqCst), 9);
        assert_eq!(
            outcome,
            TurnOutcome::Completed {
                final_text: "Partial answer.".into(),
            }
        );
        let reqs = probe.captured_requests();
        assert!(reqs[1].items.iter().any(|item| matches!(
            item,
            ConversationItem::AgentMessage(msg) if msg.message_id == "note-3"
        )));
    }

    #[tokio::test]
    async fn leaf_forked_subagent_preserves_inherited_spawn_agent_spec() {
        use std::sync::Mutex;
        use tools::ErasedTool as _;

        let mut spawn_spec = tools::ToolAdapter(tools::SpawnAgentTool::new(
            crate::subagents::AgentControlSlot::new(),
        ))
        .definition();
        tools::SpawnAgentTool::set_model_grades(&mut spawn_spec.parameters, true);
        assert!(
            spawn_spec.parameters["properties"].get("model").is_some(),
            "parent spec must advertise model grades"
        );

        let dir = tempfile::tempdir().unwrap();
        let jsonl = dir.path().join("leaf.jsonl");
        let chat = ChatStateHandle::spawn(jsonl.clone(), "sys".into())
            .await
            .unwrap();
        let (sampler, probe) = scripted_handle_with_limits(
            vec![completed_compact_summary("fork handoff")],
            100_000,
            4096,
        );
        let (events, _rx) = crate::session::session_event_channel();
        let bridge = Arc::new(tools::ToolBridge::new());
        let rewind = Arc::new(crate::session::RewindState::new(jsonl));
        let current_turn_id = Arc::new(Mutex::new(None));
        let change_turn = crate::session::TurnCtx::idle_change_turn();
        let (cmd_tx, _cmd_rx) = tokio::sync::mpsc::unbounded_channel();

        let mut ctx = crate::session::TurnCtx {
            sampler_events: Arc::new(tokio::sync::Mutex::new(sampler.subscribe())),
            sampler,
            current_request_id: Arc::new(Mutex::new(None)),
            chat,
            bridge,
            permission: Arc::new(AtomicPermission::deny_by_default()),
            cwd: dir.path().to_path_buf(),
            provider_scope: scope(ApiBackend::Responses, "test", "gpt-5"),
            policy: tools::SessionPolicy::default(),
            events,
            max_turns: Some(100),
            rewind,
            compact: crate::session::CompactPolicy::new(),
            extensions: crate::session::ExtensionOps::disabled(),
            cmd_tx,
            test_hooks: crate::session::TurnTestHooks::default(),
            accepts_images: true,
            routes: Vec::new(),
            default_thinking_level: protocol::ThinkingLevel::Medium,
            route_name: String::new(),
            reasoning: false,
            thinking_level: crate::session::TurnCtx::idle_thinking_level(),
            thinking_map: std::collections::BTreeMap::new(),
            sampling_blocked: false,
            startup_route: None,
            live_route: None,
            steer_note: crate::session::INTERJECTION_NOTE,
            resume_queue_after_cancel: true,
            changes: None,
            executor_session_id: "sess-leaf".into(),
            change_turn,
            background_task_auto_wake: false,
            finish_policy: tools::FinishPolicy::ChildBlock,
            tasks_coordinator: crate::session::TurnCtx::idle_tasks_coordinator(),
            inbox_drainer: None,
            turn_key: None,
            current_turn_id,
            live_root_policy: None,
            caller_taint: None,
            event_correlation: None,
            workspace: None,
            tandrio_home: None,
            protected_skill_roots: Vec::new(),
            repo_root: None,
            auto_title_enabled: false,
            aux_model: super::TurnCtx::idle_aux_model(),
            effort_auto: super::TurnCtx::idle_effort_auto(),
            agents_md_enabled: true,
            discovery_files: None,
            role_catalog: crate::session::TurnCtx::idle_role_catalog(),
            system_prompt_spec: None,
            agents_md_dirty: crate::session::TurnCtx::idle_agents_md_dirty(),
            agents_md_dirty_epoch: crate::session::TurnCtx::idle_agents_md_dirty_epoch(),
            request_surfaces: crate::session::TurnCtx::idle_request_surfaces(),
            inherited_fork_surface: Some(Arc::new(crate::subagents::ForkRequestSurface {
                origins: None,
                effective_system_prompt: String::new(),
                system_spans: Vec::new(),
                tool_specs: vec![spawn_spec.clone()],
                inherited_environment_context: None,
                effective_route: crate::subagents::PersistedRouteSettings {
                    provider_id: "test".into(),
                    model_id: "gpt-5".into(),
                    api_backend: ApiBackend::Responses,
                    auth_scheme: protocol::AuthScheme::None,
                    base_url: "https://example.invalid".into(),
                    context_window: 100_000,
                    max_completion_tokens: 4096,
                    context_window_overridden: false,
                    max_completion_tokens_overridden: false,
                    parallel_tool_calls: None,
                    accepts_images: true,
                    reasoning: false,
                    thinking_level: None,
                    thinking_map: std::collections::BTreeMap::new(),
                    model_discovery: false,
                    prompt_cache_overrides: None,
                    include_stream_options: false,
                },
                effective_thinking_level: None,
            })),
            workspace_trust_source: None,
            pending_approval_guidance: crate::session::TurnCtx::idle_pending_approval_guidance(),
            context_state: Default::default(),
        };
        let exec = super::TurnExecution {
            spawn_models: Default::default(),
            tools: tools::ToolSnapshot::default(),
            extension_context: String::new(),
            extension_spans: Vec::new(),
        };
        let tools_out = exec.request_tools(&ctx);
        assert_eq!(tools_out, vec![spawn_spec]);

        // A restored fork can still carry the old wait_agent schema. Both
        // the actual turn and its summarizer must use the refreshed surface.
        let inherited = Arc::make_mut(ctx.inherited_fork_surface.as_mut().unwrap());
        inherited.tool_specs.push(protocol::ToolSpec {
            name: "wait_agent".into(),
            description: "stale".into(),
            parameters: serde_json::json!({"properties":{"ids":{}, "timeout_ms":{}}}),
        });
        let expected = exec.request_tools(&ctx);
        assert!(expected[1].parameters["properties"].get("ids").is_none());
        ctx.chat
            .push_indexed_user_message("previous".into(), 1)
            .await
            .unwrap();
        ctx.chat
            .push_item(ConversationItem::assistant("finished ".repeat(60), vec![]))
            .await
            .unwrap();
        ctx.chat
            .push_indexed_user_message("next".into(), 2)
            .await
            .unwrap();
        let _ = crate::session::compact::compact_chat(
            &ctx,
            &tokio_util::sync::CancellationToken::new(),
            None,
            &exec.tools,
            "",
            &std::sync::atomic::AtomicBool::new(false),
            None,
            crate::session::compact::CompactReason::Manual,
        )
        .await
        .unwrap();
        let captured = probe.captured_requests();
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].tools, expected);
    }

    async fn wait_for_text_delta(events: &mut crate::SessionEventReceiver, expected_substr: &str) {
        timeout(Duration::from_secs(3), async {
            loop {
                match events.recv().await {
                    Some(SessionEvent::TextDelta { text }) if text.contains(expected_substr) => {
                        return;
                    }
                    Some(_) => continue,
                    None => panic!("event channel ended before TextDelta"),
                }
            }
        })
        .await
        .expect("timed out waiting for TextDelta");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn streaming_cancel_persists_partial_answer_and_turn_aborted_for_next_turn() {
        let dir = tempfile::tempdir().unwrap();
        let chat = ChatStateHandle::spawn(dir.path().join("s.jsonl"), "sys".into())
            .await
            .unwrap();
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let (sampler, probe) = scripted_handle(vec![
            ScriptedResponse::PrefixGated {
                prefix: vec![SamplingEvent::TextDelta {
                    request_id: String::new(),
                    text: "Step 1: long wrong plan...".into(),
                }],
                started: started.clone(),
                release: release.clone(),
                suffix: vec![SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::assistant(
                        "Step 1: long wrong plan... done",
                        vec![],
                    ),
                }],
            },
            completed_text("Okay, switching approach."),
        ]);
        let handle = AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            sampler,
            chat.clone(),
            Arc::new(AtomicPermission::deny_by_default()),
            test_wiring(),
        );
        let mut events = handle.subscribe().unwrap();

        let (tx1, rx1) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            accepted_to: None,
            client_submission: None,
            prompt_id: "p1".into(),
            text: "write a long plan".into(),
            route: FollowUpRoute::Queue,
            respond_to: tx1,
            image_spans: Vec::new(),
        });
        wait_for_text_delta(&mut events, "Step 1: long wrong plan...").await;

        let (cancel_tx, cancel_rx) = oneshot::channel();
        handle.send(SessionCommand::Cancel {
            drop_queue: false,
            quiet_drop: false,
            respond_to: cancel_tx,
        });
        let _ = timeout(Duration::from_secs(3), cancel_rx).await.unwrap();
        assert_eq!(
            timeout(Duration::from_secs(3), rx1).await.unwrap().unwrap(),
            TurnOutcome::Cancelled
        );

        let after_cancel = chat.items().await.unwrap();
        let partial_idx = after_cancel
            .iter()
            .position(|item| {
                matches!(
                    item,
                    ConversationItem::Assistant(a)
                        if a.content == "Step 1: long wrong plan..."
                            && a.tool_calls.is_empty()
                            && a.phase == Some(protocol::AssistantPhase::PartialAnswer)
                )
            })
            .expect("partial assistant must be persisted on cancel");
        let aborted_idx = after_cancel
            .iter()
            .position(
                |item| matches!(item, ConversationItem::TurnAborted(t) if t.reason == "cancelled"),
            )
            .expect("turn_aborted marker must be persisted on cancel");
        assert!(
            partial_idx < aborted_idx,
            "partial assistant must precede turn_aborted: {after_cancel:?}"
        );

        let (tx2, rx2) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            accepted_to: None,
            client_submission: None,
            prompt_id: "p2".into(),
            text: "switch approach".into(),
            route: FollowUpRoute::Queue,
            respond_to: tx2,
            image_spans: Vec::new(),
        });
        assert_eq!(
            timeout(Duration::from_secs(3), rx2).await.unwrap().unwrap(),
            TurnOutcome::Completed {
                final_text: "Okay, switching approach.".into()
            }
        );

        let requests = probe.captured_requests();
        assert_eq!(requests.len(), 2);
        let encoded = protocol::encode_chat_completions(&requests[1]).unwrap();
        let body = encoded.to_string();
        assert!(body.contains("Step 1: long wrong plan..."), "{body}");
        assert!(
            body.contains("<turn_aborted reason=\\\"cancelled\\\">"),
            "{body}"
        );
        assert!(body.contains("switch approach"), "{body}");
    }

    #[tokio::test]
    async fn bg_p1_stop_binds_ready_and_completion_before_reliable_or_ack_dispatch() {
        use crate::session::tool_calls;
        for (reliable, require_ack, wrapped) in [
            (true, false, false),
            (false, true, true),
            (true, true, false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (mut ctx, _chat) = tool_calls::tests::turn_ctx(
                dir.path().into(),
                Arc::new(AtomicPermission::allow_all()),
                Default::default(),
            )
            .await;
            if wrapped {
                ctx.bridge = Arc::new(tools::ToolBridge::mvp().with_tools_config(
                    tools::ToolsConfig::default().with_mode(tools::ToolsLoadMode::Catalog),
                ));
                let review = ctx
                    .bridge
                    .call(
                        tools::ToolContext::new(dir.path().into(), Default::default())
                            .with_tool_snapshot(ctx.bridge.snapshot()),
                        "tool_search",
                        serde_json::json!({"query":"select:kill_task"}),
                        "review",
                    )
                    .await;
                assert!(review.ok, "{}", review.prompt_text);
            }
            let tools = ctx.bridge.snapshot();
            let tasks = &ctx.bridge.tasks;
            tasks.set_owner_session_id("owner");
            let launch = || {
                tasks.register_reserved(
                    tasks.reserve_capacity().unwrap(),
                    "job".into(),
                    1,
                    Default::default(),
                    None,
                )
            };
            let ready = launch();
            let completion_only = launch();
            let call = |id: &str| {
                let args = serde_json::json!({"task_id":id});
                protocol::ToolCall {
                    id: id.into(),
                    name: if wrapped { "tool_call" } else { "kill_task" }.into(),
                    arguments: if wrapped {
                        serde_json::json!({"name":"kill_task","arguments":args}).to_string()
                    } else {
                        args.to_string()
                    },
                }
            };
            let mut reads = tool_calls::committed_reads(&ctx);
            let view = Arc::new(tools::StallView::new());
            tasks.bind_stop_request("sample", &view);
            reads.sample = Some((
                ctx.tasks_coordinator.lock().unwrap().stall_branch(),
                "sample".into(),
                view.clone(),
            ));
            let release = Arc::new(tokio::sync::Notify::new());
            let (sampler, _) = scripted_handle(vec![ScriptedResponse::PrefixGated {
                prefix: vec![
                    SamplingEvent::ToolCallReady {
                        request_id: String::new(),
                        tool_index: 0,
                        call: call(&ready),
                    },
                    // The consumer sees this marker only after receiving Ready.
                    SamplingEvent::ToolCallDelta {
                        request_id: String::new(),
                        tool_index: 1,
                        id: None,
                        name: Some("kill_task".into()),
                        arguments_delta: None,
                    },
                ],
                started: Arc::new(tokio::sync::Notify::new()),
                release: release.clone(),
                suffix: vec![SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::assistant(
                        "",
                        vec![call(&ready), call(&completion_only)],
                    ),
                }],
            }]);
            let rx = Arc::new(tokio::sync::Mutex::new(sampler.subscribe()));
            let (events, mut event_rx) = crate::session::session_event_channel();
            let events = if reliable {
                events.with_policy(crate::EventDeliveryPolicy::Reliable(
                    protocol::ContentBudget::new(32, 1 << 20),
                ))
            } else {
                events
            };
            sampler.submit(
                "sample".into(),
                protocol::ConversationRequest::new(
                    scope(ApiBackend::ChatCompletions, "test", "gpt-5"),
                    vec![ConversationItem::user("stop")],
                    vec![],
                ),
            );
            let cancel = super::CancellationToken::new();
            let drain = super::drain_sample(
                sampler,
                rx,
                &events,
                &cancel,
                "sample",
                Some(super::MainSampleStreams {
                    drain_cancel: require_ack,
                    stop_binding: Some((&ctx, &tools, &reads)),
                    stream_dispatch: None,
                    buffer_final: true,
                    ..Default::default()
                }),
            );
            let between = async {
                assert!(matches!(
                    event_rx.recv().await,
                    Some(SessionEvent::ToolCallWriting { tool_index: 1, .. })
                ));
                tasks.append_log_chunk(&ready, b"after ready");
                release.notify_one();
                Ok(())
            };
            let (sample, barrier) = timeout(
                Duration::from_secs(3),
                super::drain_with_result_ack(drain, between, &cancel),
            )
            .await
            .unwrap();
            barrier.unwrap();
            assert!(matches!(sample, super::SampleOut::Response { .. }));
            tasks.append_log_chunk(&completion_only, b"after completion");
            for id in [&ready, &completion_only] {
                tasks.bind_stop_call("sample", id);
                assert!(tasks.stop_for_request(id, Some("sample"), &view).await.is_err(),
                    "wrong basis: reliable={reliable}, ack={require_ack}, wrapped={wrapped}, task={id}");
                assert!(tasks.stop_reason(id).is_none());
                tasks.commit_terminal(id, tools::TerminationReason::Exited(0), false, false, None);
            }
        }
    }

    #[tokio::test]
    async fn sampler_cancel_event_keeps_partial_even_before_token_is_polled() {
        let (sampler, _) = scripted_handle(vec![ScriptedResponse::Events(vec![
            SamplingEvent::TextDelta {
                request_id: String::new(),
                text: "already shown".into(),
            },
            SamplingEvent::Error {
                request_id: String::new(),
                error: sampler::SamplingError::Cancelled,
            },
        ])]);
        let rx = Arc::new(tokio::sync::Mutex::new(sampler.subscribe()));
        let (events, _events_rx) = crate::session::session_event_channel();
        sampler.submit(
            "sample".into(),
            protocol::ConversationRequest::new(
                scope(ApiBackend::ChatCompletions, "test", "gpt-5"),
                vec![ConversationItem::user("go")],
                vec![],
            ),
        );
        let out = timeout(
            Duration::from_secs(3),
            super::drain_sample(
                sampler,
                rx,
                &events,
                &super::CancellationToken::new(),
                "sample",
                Some(super::MainSampleStreams::default()),
            ),
        )
        .await
        .unwrap();
        assert!(matches!(out, super::SampleOut::Cancelled { partial, .. }
            if partial.text == "already shown"));
    }

    #[tokio::test]
    async fn cancelled_sample_commits_both_rows_or_reports_failure() {
        for (with_text, fail_first) in [(true, true), (false, true), (true, false)] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("cancel.jsonl");
            let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
                .await
                .unwrap();
            let started = Arc::new(tokio::sync::Notify::new());
            let (sampler, _) = scripted_handle(vec![ScriptedResponse::PrefixGated {
                prefix: if with_text {
                    vec![SamplingEvent::TextDelta {
                        request_id: String::new(),
                        text: "partial".into(),
                    }]
                } else {
                    vec![]
                },
                started: started.clone(),
                release: Arc::new(tokio::sync::Notify::new()),
                suffix: vec![],
            }]);
            let handle = AgentHost::new_session_with_handles(
                dir.path().to_owned(),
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
                prompt_id: "p".into(),
                text: "go".into(),
                route: FollowUpRoute::Queue,
                respond_to: tx,
                image_spans: vec![],
            });
            timeout(Duration::from_secs(3), started.notified())
                .await
                .unwrap();
            if with_text {
                wait_for_text_delta(&mut events, "partial").await;
            }
            // A fault on the second replacement must never split the pair.
            chat::persist_fault::fail_atomic_replace_after(path.clone(), usize::from(!fail_first));
            let (respond_to, ack) = oneshot::channel();
            handle.send(SessionCommand::Cancel {
                drop_queue: false,
                quiet_drop: false,
                respond_to,
            });
            timeout(Duration::from_secs(3), ack).await.unwrap().unwrap();
            let outcome = rx.await.unwrap();
            let log = std::fs::read_to_string(&path).unwrap();
            if fail_first {
                assert!(matches!(outcome, TurnOutcome::Error { .. }), "{outcome:?}");
                assert!(
                    !log.contains("partial_answer") && !log.contains("turn_aborted"),
                    "{log}"
                );
                timeout(Duration::from_secs(3), async {
                    while let Some(ev) = events.recv().await {
                        if matches!(ev, SessionEvent::Error { .. }) {
                            return;
                        }
                    }
                    panic!("missing persistence error");
                })
                .await
                .unwrap();
            } else {
                assert_eq!(outcome, TurnOutcome::Cancelled);
                assert_eq!(log.matches("partial_answer").count(), 1);
                assert_eq!(log.matches("turn_aborted").count(), 1);
                assert!(chat::persist_fault::take_fail_atomic_replace(&path));
            }
            handle.shutdown().await.unwrap();
        }
    }

    #[test]
    fn cancelled_sample_budget_covers_capacity_and_releases_on_drop() {
        let budget = protocol::ContentBudget::new(4, 64);
        let (events, _rx) = crate::session::session_event_channel();
        let events = events.with_policy(crate::EventDeliveryPolicy::Reliable(budget.clone()));
        let mut sample = super::PartialSample::default();
        sample.append(&events, "some").unwrap();
        sample.append(&events, " more").unwrap();
        assert_eq!(budget.snapshot().bytes, sample.text.capacity());
        assert!(sample.append(&events, &"z".repeat(64)).is_err());
        assert_eq!(sample.text, "some more");
        drop(sample);
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn cancelled_sample_truncates_once_at_utf8_boundary() {
        let (events, _rx) = crate::session::session_event_channel();
        let mut sample = super::PartialSample::default();
        let limit = super::MAX_PARTIAL_ASSISTANT_BYTES - super::PARTIAL_TRUNCATED_SUFFIX.len();
        sample.append(&events, &"x".repeat(limit - 1)).unwrap();
        sample.append(&events, "界").unwrap();
        sample.append(&events, "later").unwrap();
        assert_eq!(sample.text.len(), super::MAX_PARTIAL_ASSISTANT_BYTES - 1);
        assert!(sample.text.ends_with(super::PARTIAL_TRUNCATED_SUFFIX));
    }

    #[tokio::test]
    async fn compact_cancel_never_captures_partial_text() {
        let (sampler, _) = scripted_handle(vec![ScriptedResponse::Events(vec![
            SamplingEvent::TextDelta {
                request_id: String::new(),
                text: "hidden summary".into(),
            },
            SamplingEvent::Error {
                request_id: String::new(),
                error: sampler::SamplingError::Cancelled,
            },
        ])]);
        let rx = Arc::new(tokio::sync::Mutex::new(sampler.subscribe()));
        let (events, _events_rx) = crate::session::session_event_channel();
        sampler.submit(
            "compact".into(),
            protocol::ConversationRequest::new(
                scope(ApiBackend::ChatCompletions, "test", "gpt-5"),
                vec![ConversationItem::user("summarize")],
                vec![],
            ),
        );
        let out = super::drain_sample(
            sampler,
            rx,
            &events,
            &super::CancellationToken::new(),
            "compact",
            None,
        )
        .await;
        assert!(matches!(
            out,
            super::SampleOut::Outcome(TurnOutcome::Cancelled)
        ));
    }

    #[tokio::test]
    async fn ttft_cancel_persists_turn_aborted_without_empty_assistant() {
        let dir = tempfile::tempdir().unwrap();
        let chat = ChatStateHandle::spawn(dir.path().join("s.jsonl"), "sys".into())
            .await
            .unwrap();
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let (sampler, _) = scripted_handle(vec![ScriptedResponse::Gated {
            started: started.clone(),
            release: release.clone(),
            events: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("never sent", vec![]),
            }],
        }]);
        let handle = AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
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
            text: "hello".into(),
            route: FollowUpRoute::Queue,
            respond_to: tx,
            image_spans: Vec::new(),
        });
        timeout(Duration::from_secs(3), started.notified())
            .await
            .unwrap();

        let (cancel_tx, cancel_rx) = oneshot::channel();
        handle.send(SessionCommand::Cancel {
            drop_queue: false,
            quiet_drop: false,
            respond_to: cancel_tx,
        });
        let _ = timeout(Duration::from_secs(3), cancel_rx).await.unwrap();
        assert_eq!(
            timeout(Duration::from_secs(3), rx).await.unwrap().unwrap(),
            TurnOutcome::Cancelled
        );

        let items = chat.items().await.unwrap();
        assert!(
            !items
                .iter()
                .any(|item| matches!(item, ConversationItem::Assistant(_))),
            "TTFT cancel must not persist empty assistant: {items:?}"
        );
        assert!(
            items.iter().any(|item| matches!(
                item,
                ConversationItem::TurnAborted(t) if t.reason == "cancelled"
            )),
            "TTFT cancel must persist turn_aborted: {items:?}"
        );
    }

    #[tokio::test]
    async fn retrying_clears_partial_text_before_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let chat = ChatStateHandle::spawn(dir.path().join("s.jsonl"), "sys".into())
            .await
            .unwrap();
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let (sampler, _) = scripted_handle(vec![ScriptedResponse::PrefixGated {
            prefix: vec![
                SamplingEvent::TextDelta {
                    request_id: String::new(),
                    text: "stale-before-retry".into(),
                },
                SamplingEvent::Retrying {
                    request_id: String::new(),
                    attempt: 1,
                    max_retries: 2,
                    delay: Duration::from_millis(10),
                    reason: sampler::RetryReasonKind::TransientError,
                },
                SamplingEvent::TextDelta {
                    request_id: String::new(),
                    text: "fresh-after-retry".into(),
                },
            ],
            started: started.clone(),
            release: release.clone(),
            suffix: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("fresh-after-retry done", vec![]),
            }],
        }]);
        let handle = AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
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
            text: "retry test".into(),
            route: FollowUpRoute::Queue,
            respond_to: tx,
            image_spans: Vec::new(),
        });
        wait_for_text_delta(&mut events, "fresh-after-retry").await;

        let (cancel_tx, cancel_rx) = oneshot::channel();
        handle.send(SessionCommand::Cancel {
            drop_queue: false,
            quiet_drop: false,
            respond_to: cancel_tx,
        });
        let _ = timeout(Duration::from_secs(3), cancel_rx).await.unwrap();
        assert_eq!(
            timeout(Duration::from_secs(3), rx).await.unwrap().unwrap(),
            TurnOutcome::Cancelled
        );

        let items = chat.items().await.unwrap();
        let assistant = items
            .iter()
            .find_map(|item| match item {
                ConversationItem::Assistant(a) => Some(a),
                _ => None,
            })
            .expect("fresh partial assistant must be persisted");
        assert_eq!(assistant.content, "fresh-after-retry");
        assert_eq!(
            assistant.phase,
            Some(protocol::AssistantPhase::PartialAnswer)
        );
    }

    #[tokio::test]
    async fn queue_send_now_mid_stream_persists_partial_and_turn_aborted() {
        let dir = tempfile::tempdir().unwrap();
        let chat = ChatStateHandle::spawn(dir.path().join("s.jsonl"), "sys".into())
            .await
            .unwrap();
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let (sampler, _) = scripted_handle(vec![
            ScriptedResponse::PrefixGated {
                prefix: vec![SamplingEvent::TextDelta {
                    request_id: String::new(),
                    text: "partial before send-now".into(),
                }],
                started: started.clone(),
                release: release.clone(),
                suffix: vec![SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::assistant("should not finish", vec![]),
                }],
            },
            completed_text("handled send-now"),
        ]);
        let handle = AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            sampler,
            chat.clone(),
            Arc::new(AtomicPermission::deny_by_default()),
            test_wiring(),
        );
        let mut events = handle.subscribe().unwrap();

        let (tx1, rx1) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            accepted_to: None,
            client_submission: None,
            prompt_id: "p1".into(),
            text: "first".into(),
            route: FollowUpRoute::Queue,
            respond_to: tx1,
            image_spans: Vec::new(),
        });
        wait_for_text_delta(&mut events, "partial before send-now").await;

        let (tx2, rx2) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            accepted_to: None,
            client_submission: None,
            prompt_id: "p2".into(),
            text: "urgent redirect".into(),
            route: FollowUpRoute::Queue,
            respond_to: tx2,
            image_spans: Vec::new(),
        });
        handle.send(SessionCommand::QueueSendNow {
            prompt_id: "p2".into(),
        });

        assert_eq!(
            timeout(Duration::from_secs(3), rx1).await.unwrap().unwrap(),
            TurnOutcome::Cancelled
        );
        assert_eq!(
            timeout(Duration::from_secs(3), rx2).await.unwrap().unwrap(),
            TurnOutcome::Completed {
                final_text: "handled send-now".into()
            }
        );

        let items = chat.items().await.unwrap();
        let partial_idx = items
            .iter()
            .position(|item| {
                matches!(
                    item,
                    ConversationItem::Assistant(a)
                        if a.content == "partial before send-now"
                            && a.phase == Some(protocol::AssistantPhase::PartialAnswer)
                )
            })
            .expect("send-now must persist partial assistant");
        let aborted_idx = items
            .iter()
            .position(
                |item| matches!(item, ConversationItem::TurnAborted(t) if t.reason == "cancelled"),
            )
            .expect("send-now must persist turn_aborted");
        let p2_idx = items
            .iter()
            .position(
                |item| matches!(item, ConversationItem::User(u) if u.content == "urgent redirect"),
            )
            .expect("queued prompt must follow turn_aborted");
        assert!(partial_idx < aborted_idx && aborted_idx < p2_idx);
    }

    #[tokio::test]
    async fn shutdown_mid_stream_skips_partial_and_turn_aborted() {
        let dir = tempfile::tempdir().unwrap();
        let chat = ChatStateHandle::spawn(dir.path().join("s.jsonl"), "sys".into())
            .await
            .unwrap();
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let (sampler, _) = scripted_handle(vec![ScriptedResponse::PrefixGated {
            prefix: vec![SamplingEvent::TextDelta {
                request_id: String::new(),
                text: "partial before shutdown".into(),
            }],
            started: started.clone(),
            release: release.clone(),
            suffix: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("should not persist", vec![]),
            }],
        }]);
        let handle = AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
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
            text: "hello".into(),
            route: FollowUpRoute::Queue,
            respond_to: tx,
            image_spans: Vec::new(),
        });
        wait_for_text_delta(&mut events, "partial before shutdown").await;

        let _ = timeout(Duration::from_secs(3), handle.shutdown()).await;
        let _ = timeout(Duration::from_secs(3), rx).await;

        let items = chat.items().await.unwrap();
        assert!(
            !items
                .iter()
                .any(|item| matches!(item, ConversationItem::Assistant(_))),
            "shutdown must not persist partial assistant: {items:?}"
        );
        assert!(
            !items
                .iter()
                .any(|item| matches!(item, ConversationItem::TurnAborted(_))),
            "shutdown must not persist turn_aborted: {items:?}"
        );
    }

    #[tokio::test]
    async fn reliable_streaming_cancel_binds_native_display_and_history_position() {
        let dir = tempfile::tempdir().unwrap();
        let chat = ChatStateHandle::spawn(dir.path().join("s.jsonl"), "sys".into())
            .await
            .unwrap();
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let (sampler, _) = scripted_handle(vec![ScriptedResponse::PrefixGated {
            prefix: vec![
                SamplingEvent::TextDelta {
                    request_id: String::new(),
                    text: "reliable partial".into(),
                },
                SamplingEvent::ReasoningFinished {
                    request_id: String::new(),
                    duration_ms: Some(1),
                },
            ],
            started: started.clone(),
            release: release.clone(),
            suffix: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("reliable partial done", vec![]),
            }],
        }]);
        let budget = protocol::ContentBudget::new(1024, 16 * 1024 * 1024);
        let handle = AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            sampler,
            chat.clone(),
            Arc::new(AtomicPermission::deny_by_default()),
            test_wiring().with_delivery_policy(crate::EventDeliveryPolicy::Reliable(budget)),
        );
        let mut events = handle.subscribe().unwrap();

        let (tx, rx) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            accepted_to: None,
            client_submission: None,
            prompt_id: "p1".into(),
            text: "reliable cancel".into(),
            route: FollowUpRoute::Queue,
            respond_to: tx,
            image_spans: Vec::new(),
        });

        let mut displayed_id = None;
        timeout(Duration::from_secs(3), async {
            loop {
                match events.recv().await.unwrap() {
                    SessionEvent::DisplayStarted {
                        id,
                        kind: protocol::DisplayKind::Assistant,
                        ..
                    } => {
                        displayed_id = Some(id);
                    }
                    SessionEvent::TextDelta { text } if text.contains("reliable partial") => {
                        return;
                    }
                    _ => continue,
                }
            }
        })
        .await
        .expect("timed out waiting for reliable assistant stream");
        let displayed_id = displayed_id.expect("DisplayStarted(Assistant) must precede TextDelta");

        let (cancel_tx, cancel_rx) = oneshot::channel();
        handle.send(SessionCommand::Cancel {
            drop_queue: false,
            quiet_drop: false,
            respond_to: cancel_tx,
        });
        let _ = timeout(Duration::from_secs(3), cancel_rx).await.unwrap();
        assert_eq!(
            timeout(Duration::from_secs(3), rx).await.unwrap().unwrap(),
            TurnOutcome::Cancelled
        );

        let mut saw_history_position = None;
        let _ = timeout(Duration::from_secs(2), async {
            loop {
                match events.recv().await {
                    Some(SessionEvent::HistoryPosition {
                        before_assistant_ordinal,
                    }) => {
                        saw_history_position = Some(before_assistant_ordinal);
                        return;
                    }
                    Some(SessionEvent::TurnEnded { .. }) => return,
                    Some(_) => continue,
                    None => return,
                }
            }
        })
        .await;
        assert_eq!(saw_history_position, Some(1));

        let items = chat.items().await.unwrap();
        let assistant = items
            .iter()
            .find_map(|item| match item {
                ConversationItem::Assistant(a) => Some(a),
                _ => None,
            })
            .expect("partial assistant must be persisted in reliable mode");
        assert_eq!(assistant.content, "reliable partial");
        assert_eq!(
            assistant.phase,
            Some(protocol::AssistantPhase::PartialAnswer)
        );
        assert_eq!(
            assistant.display.as_ref().map(|d| d.id.as_str()),
            Some(displayed_id.as_str())
        );
        assert!(items.iter().any(|item| matches!(
            item,
            ConversationItem::TurnAborted(t) if t.reason == "cancelled"
        )));
    }
}

#[cfg(test)]
#[tokio::test]
async fn bg_contract_parent_result_ack_stream() {
    let token = CancellationToken::new();
    let (tx, rx) = oneshot::channel();
    let confirm = async {
        rx.await.unwrap();
        Err(ChatError::PreconditionRejected)
    };
    let drain = async {
        tx.send(()).unwrap();
        token.cancelled().await;
        42
    };
    let (result, ack) = drain_with_result_ack(drain, confirm, &token).await;
    assert_eq!(result, 42);
    assert!(ack.is_err());
}
