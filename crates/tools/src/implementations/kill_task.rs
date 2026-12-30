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
    #[serde(default)]
    #[schemars(
        with = "crate::schema::IntegerSchema",
        description = "Required after a stall. Use progress_version while stalled."
    )]
    pub expected_progress_version: Option<u64>,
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
        "Stop a background command (SIGTERM/SIGKILL). For a direct child use /root/worker:b-42. After a stall check progress before stopping."
    }

    fn should_defer(&self) -> bool {
        true
    }

    fn search_hint(&self) -> &'static str {
        "kill stop cancel terminate background task bash"
    }

    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output {
        let address = args.task_id.as_str();
        let child = if address.starts_with("/root/") {
            let Some(target) = self.tasks.child_task(address) else {
                return ToolRunResult::new(
                    false,
                    "Direct child task not found.",
                    "unknown child task",
                );
            };
            Some(target)
        } else {
            None
        };
        let (registry, id) = child
            .as_ref()
            .map_or((&self.tasks, address), |(tasks, id)| (tasks, *id));
        let outcome = match registry
            .kill_checked(
                id,
                crate::tasks::StopOrigin::Model,
                args.expected_progress_version,
            )
            .await
        {
            Ok(outcome) => outcome,
            Err(progress) => {
                return ToolRunResult::new(false, format!(
                        "Stop refused. No signal sent. progress_version: {} stalled: {} progress_known: {} output_bytes: {} idle_ms: {}. Recheck get_task_output. Only stop a confirmed stall using its current expected_progress_version.",
                        progress.progress_version, progress.stalled, progress.progress_known, progress.output_bytes, progress.idle_ms
                    ), "stop precondition failed");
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
        if child.is_none() {
            result.task_observations.push(observation);
        }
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
