use std::sync::Arc;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::presentation::{
    clamp_display_text, TaskDisplay, TaskItem, ToolDisplayData, ToolDisplayStatus,
    MAX_DISPLAY_BYTES,
};
use crate::tasks::{KillOutcome, TaskRegistry};
use crate::tool::{Tool, ToolContext, ToolRunResult};

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct KillTaskArgs {
    #[serde(deserialize_with = "crate::serde_lenient::deserialize_lenient_task_id")]
    #[schemars(description = "The task ID to terminate")]
    pub task_id: String,
}

pub struct KillTaskTool {
    pub tasks: Arc<TaskRegistry>,
}

#[async_trait]
impl Tool for KillTaskTool {
    type Args = KillTaskArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        "kill_task"
    }

    fn description(&self) -> &'static str {
        "Use only task_id. Closing a healthy transferred service requires current ownership, active host authorization and a fresh request after transfer. For a stall, inspect output and code and stop only a confirmed hang. Never reuse stale alerts. Verify terminal status and cleanup as owner."
    }

    fn should_defer(&self) -> bool {
        true
    }

    fn search_hint(&self) -> &'static str {
        "kill stop cancel terminate background task bash"
    }

    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output {
        let id = args.task_id.as_str();
        let registry = &self.tasks;
        if id.contains(':')
            || id.starts_with('/')
            || registry
                .owner_session_id()
                .is_some_and(|owner| owner != ctx.execution_owner.session_id)
        {
            return ToolRunResult::new(
                false,
                "Stop refused. Only the owning session can stop this task.",
                "stop refused",
            );
        }
        let empty = crate::StallView::new();
        let view = if ctx
            .sampling_request_id
            .as_ref()
            .is_some_and(|r| !r.is_empty())
        {
            &*ctx.stall_view
        } else {
            &empty
        };
        let (supervising, outcome) = registry
            .stop_for_request(id, ctx.sampling_request_id.as_deref(), view)
            .await;
        if supervising {
            // The supervisor receives no output, terminal observation or delivery proof.
            return match outcome {
                Ok(KillOutcome::Killed) => ToolRunResult::new(
                    true,
                    "Supervised stop completed. Verification remains with the original owner.",
                    "supervised stop",
                ),
                Err(progress) if !progress.progress_known => ToolRunResult::new(
                    false,
                    "Live output unavailable. No signal sent.",
                    "stop refused",
                ),
                Err(_) => ToolRunResult::new(
                    false,
                    "授权已失效或任务已恢复进展，未发送停止信号",
                    "stop refused",
                ),
                _ => ToolRunResult::new(
                    false,
                    "Supervised stop unavailable or unconfirmed.",
                    "stop unconfirmed",
                ),
            };
        }
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(progress) => {
                let reason = if !progress.progress_known {
                    "Live output is unavailable. No signal sent."
                } else if view
                    .get(id)
                    .is_some_and(|e| e.progress_version != progress.progress_version)
                {
                    "任务在告警后已恢复进展，未发送停止信号"
                } else if registry.received_service(id) && !view.contains_key(id) {
                    "Check active service authorization and use a fresh request after handoff. No signal sent."
                } else {
                    "Cannot confirm an active stall from the original request. No signal sent."
                };
                return ToolRunResult::new(
                    false,
                    format!("Stop refused. {reason}"),
                    "stop precondition failed",
                );
            }
        };
        let mut result = match outcome {
            KillOutcome::Killed => with_kill_display(
                ToolRunResult::new(
                    true,
                    "killed\nTask was terminated successfully",
                    format!("kill_task {id}"),
                ),
                id,
                ToolDisplayStatus::Killed,
                String::new(),
            ),
            KillOutcome::AlreadyExited => with_kill_display(
                ToolRunResult::new(
                    true,
                    "already_exited\nTask had already completed",
                    format!("kill_task {id}"),
                ),
                id,
                ToolDisplayStatus::AlreadyExited,
                String::new(),
            ),
            KillOutcome::Unconfirmed => with_kill_display(
                ToolRunResult::new(
                    false,
                    "task termination or cleanup is unconfirmed",
                    format!("kill_task {id}"),
                ),
                id,
                ToolDisplayStatus::Failed { exit_code: None },
                "task termination or cleanup is unconfirmed".into(),
            ),
            KillOutcome::NotFound => {
                let message = registry.not_found_message(id, true);
                with_kill_display(
                    ToolRunResult::new(false, message.clone(), "unknown task"),
                    id,
                    ToolDisplayStatus::NotFound,
                    message,
                )
            }
        };
        use crate::WaitReason;
        let record = registry.record_snapshot(id);
        let reason = match outcome {
            KillOutcome::NotFound => WaitReason::NotFound,
            KillOutcome::Unconfirmed => WaitReason::Unconfirmed,
            _ if record
                .as_ref()
                .and_then(crate::TaskRecordSnapshot::confirmed_termination)
                .is_some() =>
            {
                WaitReason::Completed
            }
            _ => WaitReason::Unconfirmed,
        };
        let mut observation = crate::TaskObservation::new(
            ctx,
            crate::TaskOperation::KillTask,
            id,
            0,
            reason,
            record.as_ref(),
        );
        if outcome != KillOutcome::NotFound {
            result.prompt_text.push('\n');
            let budget = MAX_DISPLAY_BYTES.saturating_sub(result.prompt_text.len());
            crate::presentation::append_terminal_line(
                &mut result.prompt_text,
                &mut observation,
                record.as_ref(),
                budget,
            );
        }
        result.task_observations.push(observation);
        result
    }
}

fn with_kill_display(
    result: ToolRunResult,
    id: &str,
    status: ToolDisplayStatus,
    output: String,
) -> ToolRunResult {
    result.with_display(ToolDisplayData::Task(TaskDisplay {
        tasks: vec![TaskItem {
            id: clamp_display_text(id, MAX_DISPLAY_BYTES),
            status,
            output: clamp_display_text(&output, MAX_DISPLAY_BYTES),
            output_truncated: output.len() > MAX_DISPLAY_BYTES,
        }],
    }))
}

#[tokio::test(start_paused = true)]
async fn bg_p0_stale_stop() {
    use crate::tasks::TerminationReason;
    let tasks = Arc::new(TaskRegistry::new());
    tasks.set_owner_session_id("s");
    let id = tasks.register_reserved(
        tasks.reserve_capacity().unwrap(),
        "test".into(),
        1,
        Default::default(),
        None,
    );
    let tool = KillTaskTool {
        tasks: tasks.clone(),
    };
    let args = || serde_json::from_value(serde_json::json!({"task_id":id})).unwrap();
    let quiet = std::time::Duration::from_secs(121);
    tokio::time::sleep(quiet).await;
    let sample = |request: &str| {
        let mut ctx = ToolContext::new(Default::default(), Default::default());
        ctx.execution_owner.session_id = "s".into();
        ctx.sampling_request_id = Some(request.into());
        let e = tasks.stall(&id).unwrap().0;
        assert!(tasks.confirm_stall(&e));
        ctx.stall_view = Arc::new([(id.clone(), e)].into());
        ctx
    };
    let a = sample("A");
    let mut missing = sample("lost");
    missing.sampling_request_id = None;
    assert!(!tool.run(&missing, args()).await.ok);
    assert_eq!(tasks.stop_reason(&id), None);
    let mut foreign = sample("other");
    foreign.execution_owner.session_id = "sibling".into();
    assert!(!tool.run(&foreign, args()).await.ok);
    tasks.set_owner_session_id("new");
    assert!(tasks.stop_from_sample(&id, &a.stall_view).await.is_err());
    tasks.set_owner_session_id("s");
    tasks.set_origin_branch_active(&id, false);
    assert!(tasks.stop_from_sample(&id, &a.stall_view).await.is_err());
    tasks.set_origin_branch_active(&id, true);
    assert_eq!(tasks.stop_reason(&id), None);
    tasks.append_log_chunk(&id, b"new");
    let mut b = None;
    let signal = tasks.stop_notify(&id).unwrap();
    for stage in 0..3 {
        if stage == 1 {
            tokio::time::sleep(quiet).await;
            assert!(tasks.stall(&id).unwrap().2);
        }
        if stage == 2 {
            b = Some(sample("B"));
        }
        let rejected = tool.run(&a, args()).await;
        assert!(
            !rejected.ok
                && rejected
                    .prompt_text
                    .contains("任务在告警后已恢复进展，未发送停止信号"),
            "{rejected:?}"
        );
        assert!(!rejected.prompt_text.contains("progress_version"));
        assert_eq!(tasks.stop_reason(&id), None);
        assert!(
            tokio::time::timeout(std::time::Duration::ZERO, signal.notified())
                .await
                .is_err()
        );
    }
    let b = b.unwrap();
    let (result, ()) = tokio::join!(tool.run(&b, args()), async {
        tokio::time::timeout(quiet, signal.notified())
            .await
            .unwrap();
        tasks.commit_terminal(&id, TerminationReason::ModelStopped, false, false, None);
    });
    assert!(result.ok);
    assert!(tool
        .run(&b, args())
        .await
        .prompt_text
        .contains("already_exited"));
    assert!(
        tokio::time::timeout(std::time::Duration::ZERO, signal.notified())
            .await
            .is_err()
    );
}
