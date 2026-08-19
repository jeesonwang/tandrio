use nanobuild_tools::{
    grant_for, is_auto_allow, is_edit_tool, preview_summary, PermissionDecision, ToolContext,
};
use nanobuild_types::{ToolCall, ToolResultItem};
use tokio_util::sync::CancellationToken;

use super::turn::persistence_outcome;
use super::{SessionEvent, TurnCtx, TurnOutcome};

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

        let tool_ctx = ToolContext {
            cwd: ctx.cwd.clone(),
            cancel: cancel.clone(),
            output: None,
        };
        let summary = preview_summary(&tool_ctx, &call.name, &args).await;
        let grant = grant_for(&ctx.cwd, &call.name, &args);
        let auto = is_auto_allow(&call.name)
            || ctx.permission.bypass()
            || (ctx.permission.accept_edits() && is_edit_tool(&call.name))
            || grant.as_ref().is_some_and(|g| ctx.permission.is_granted(g));
        let decision = if auto {
            PermissionDecision::Allow
        } else {
            tokio::select! {
                _ = cancel.cancelled() => PermissionDecision::Cancelled,
                decision = ctx.permission.request(&call.name, &summary, grant) => decision,
            }
        };

        match decision {
            PermissionDecision::Allow => {
                let name = call.name.clone();
                let _ = ctx.events.send(SessionEvent::ToolStarted {
                    name: name.clone(),
                    summary,
                });
                let result = ctx.bridge.call(tool_ctx, &call.name, args, &call.id).await;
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
