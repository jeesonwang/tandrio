use std::sync::Arc;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::tasks::{KillOutcome, TaskRegistry};
use crate::tool::{Tool, ToolContext, ToolRunResult};

#[derive(Debug, Deserialize, JsonSchema)]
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

    async fn run(&self, _ctx: &ToolContext, args: Self::Args) -> Self::Output {
        match self.tasks.kill(&args.task_id).await {
            KillOutcome::Killed => ToolRunResult::new(
                true,
                "killed\nTask was terminated successfully",
                format!("kill_task {}", args.task_id),
            ),
            KillOutcome::AlreadyExited => ToolRunResult::new(
                true,
                "already_exited\nTask had already completed",
                format!("kill_task {}", args.task_id),
            ),
            KillOutcome::NotFound => ToolRunResult::new(
                false,
                self.tasks.not_found_message(&args.task_id, true),
                "unknown task",
            ),
        }
    }
}
