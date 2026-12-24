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
        "Terminate a running background task.\n\n\
         Usage notes:\n\
         - Pass its task_id.\n\
         - Sends SIGTERM/SIGKILL to a bash task.\n\
         - Returns success if the task was killed or had already exited."
    }

    fn should_defer(&self) -> bool {
        true
    }

    fn search_hint(&self) -> &'static str {
        "kill stop cancel terminate background task bash"
    }

    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output {
        let id = args.task_id.as_str();
        let outcome = self
            .tasks
            .kill_with_origin(id, crate::tasks::StopOrigin::Model)
            .await;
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
                let message = self.tasks.not_found_message(id, true);
                with_kill_display(
                    ToolRunResult::new(false, message.clone(), "unknown task"),
                    id,
                    ToolDisplayStatus::NotFound,
                    message,
                )
            }
        };
        use crate::WaitReason;
        let record = self.tasks.record_snapshot(id);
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
