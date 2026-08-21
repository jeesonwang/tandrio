use nanobuild_tools::{
    accesses_for, grant_for, is_auto_allow, is_edit_tool, preview_summary, within_write_boundary,
    ApprovedAccessSet, PermissionDecision, PolicyVerdict, ReadGuardPhase, ReadPathGuard,
    TaskRegistry, ToolAccess, ToolContext, ToolOutputDelta, WritePathGuard,
};
use nanobuild_types::{ToolCall, ToolResultItem};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::turn::persistence_outcome;
use super::{SessionEvent, TurnCtx, TurnOutcome};

// Slow UI consumers may lose preview deltas; the capped final ToolResult remains available.
const TOOL_OUTPUT_CHANNEL_CAPACITY: usize = 64;

pub(crate) enum ToolBatch {
    Continue,
    Stop(TurnOutcome),
}

pub(crate) async fn execute_tool_calls(
    calls: Vec<ToolCall>,
    ctx: &TurnCtx,
    cancel: &CancellationToken,
) -> ToolBatch {
    for (index, call) in calls.iter().enumerate() {
        if cancel.is_cancelled() {
            return write_cancelled(&calls[index..], ctx).await;
        }

        let args = match serde_json::from_str(&call.arguments) {
            Ok(args) => args,
            Err(error) => {
                if let Err(error) =
                    push_tool_result(ctx, &call.id, format!("invalid tool arguments: {error}"))
                        .await
                {
                    return ToolBatch::Stop(persistence_outcome(&ctx.events, error));
                }
                continue;
            }
        };

        let accesses = accesses_for(&ctx.cwd, &call.name, &args);
        let enforceability = (call.name == "bash")
            .then(|| ctx.policy.bash_verdict())
            .flatten();
        let evaluated = ctx.policy.policy.evaluate_all(&accesses, &ctx.cwd);
        let verdict = enforceability.or(evaluated.verdict.clone());
        let outside_boundary = is_edit_tool(&call.name)
            && ctx.policy.enforce_workspace_boundary
            && accesses.iter().any(|a| {
                matches!(a, ToolAccess::Edit(p) if !within_write_boundary(p, &ctx.cwd, &ctx.policy.writable_roots))
            });
        if let Some(PolicyVerdict::Deny(reason)) = &verdict {
            if let Err(error) =
                push_tool_result(ctx, &call.id, format!("permission denied: {reason}")).await
            {
                return ToolBatch::Stop(persistence_outcome(&ctx.events, error));
            }
            continue;
        }
        if outside_boundary {
            if let Err(error) = push_tool_result(
                ctx,
                &call.id,
                "permission denied: path is outside configured writable roots".into(),
            )
            .await
            {
                return ToolBatch::Stop(persistence_outcome(&ctx.events, error));
            }
            continue;
        }

        let tool_ctx = guarded_context(ctx, cancel, None, ReadGuardPhase::Preview);
        let summary = preview_summary(&tool_ctx, &call.name, &args).await;
        let grant = grant_for(&ctx.cwd, &call.name, &args);

        let forced_ask = matches!(verdict, Some(PolicyVerdict::Ask(_))) && !ctx.permission.bypass();
        let decision = match &verdict {
            Some(PolicyVerdict::Allow) => PermissionDecision::Allow,
            _ => {
                let auto = !forced_ask
                    && (is_auto_allow(&call.name)
                        || ctx.permission.bypass()
                        || (ctx.permission.accept_edits() && is_edit_tool(&call.name))
                        || grant.as_ref().is_some_and(|g| ctx.permission.is_granted(g)));
                if auto {
                    PermissionDecision::Allow
                } else {
                    tokio::select! {
                        _ = cancel.cancelled() => PermissionDecision::Cancelled,
                        decision = ctx.permission.request(&call.name, &summary, grant) => decision,
                    }
                }
            }
        };

        match decision {
            PermissionDecision::Allow => {
                let approved =
                    ApprovedAccessSet::for_call(&call.id, &call.name, &evaluated.ask_matches);
                let name = call.name.clone();
                let _ = ctx.events.send(SessionEvent::ToolStarted {
                    name: name.clone(),
                    summary,
                });
                let (out_tx, mut out_rx) =
                    mpsc::channel::<ToolOutputDelta>(TOOL_OUTPUT_CHANNEL_CAPACITY);
                let events = ctx.events.clone();
                let pump_name = name.clone();
                let pump = tokio::spawn(async move {
                    while let Some(delta) = out_rx.recv().await {
                        let _ = events.send(SessionEvent::ToolOutputDelta {
                            name: pump_name.clone(),
                            text: delta.text,
                        });
                    }
                });
                let tool_ctx = guarded_context(
                    ctx,
                    cancel,
                    Some(out_tx.clone()),
                    ReadGuardPhase::Execute(approved),
                );
                let result = ctx.bridge.call(tool_ctx, &call.name, args, &call.id).await;
                drop(out_tx);
                match background_task_id(&call.name, &result.prompt_text, &ctx.bridge.tasks) {
                    Some(id) => ctx.bridge.tasks.attach_pump(&id, pump),
                    None => {
                        let _ = pump.await;
                    }
                }
                let _ = ctx.events.send(SessionEvent::ToolFinished {
                    name,
                    ok: result.ok,
                });
                if let Err(error) = push_tool_result(ctx, &call.id, result.prompt_text).await {
                    return ToolBatch::Stop(persistence_outcome(&ctx.events, error));
                }
            }
            PermissionDecision::Deny => {
                if let Err(error) =
                    push_tool_result(ctx, &call.id, "permission denied".to_string()).await
                {
                    return ToolBatch::Stop(persistence_outcome(&ctx.events, error));
                }
            }
            PermissionDecision::Cancelled => {
                return write_cancelled(&calls[index..], ctx).await;
            }
        }
    }

    if cancel.is_cancelled() {
        return ToolBatch::Stop(TurnOutcome::Cancelled);
    }
    ToolBatch::Continue
}

fn guarded_context(
    ctx: &TurnCtx,
    cancel: &CancellationToken,
    output: Option<tokio::sync::mpsc::Sender<ToolOutputDelta>>,
    phase: ReadGuardPhase,
) -> ToolContext {
    ToolContext::new(ctx.cwd.clone(), cancel.clone())
        .with_output(output)
        .with_read_phase(phase)
        .with_guards(
            Some(ReadPathGuard::from_policy(&ctx.policy, ctx.cwd.clone())),
            Some(WritePathGuard::from_policy(&ctx.policy, ctx.cwd.clone())),
        )
}

async fn write_cancelled(calls: &[ToolCall], ctx: &TurnCtx) -> ToolBatch {
    for call in calls {
        if let Err(error) = push_tool_result(ctx, &call.id, "cancelled".to_string()).await {
            let message = format!("failed to persist cancellation: {error}");
            let _ = ctx.events.send(SessionEvent::Error {
                message: message.clone(),
            });
            return ToolBatch::Stop(TurnOutcome::Error { message });
        }
    }
    ToolBatch::Stop(TurnOutcome::Cancelled)
}

fn background_task_id(name: &str, prompt_text: &str, tasks: &TaskRegistry) -> Option<String> {
    if name != "bash" {
        return None;
    }
    let id = prompt_text
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("task_id: "))
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)?;
    if tasks.snapshot(&id).is_some() {
        Some(id)
    } else {
        None
    }
}

async fn push_tool_result(
    ctx: &TurnCtx,
    tool_call_id: &str,
    content: String,
) -> nanobuild_chat::ChatResult<()> {
    ctx.chat
        .push_tool_result(ToolResultItem {
            tool_call_id: tool_call_id.to_string(),
            content,
        })
        .await
}
