use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;

use crate::tasks::{TaskRegistry, TaskSnapshot};
use crate::tool::{Tool, ToolContext, ToolRunResult};

#[derive(Debug, Deserialize)]
pub struct TaskOutputArgs {
    #[serde(
        alias = "task_ids",
        deserialize_with = "crate::serde_lenient::deserialize_lenient_task_id"
    )]
    pub task_id: String,
    #[serde(
        default,
        alias = "timeout_ms",
        deserialize_with = "crate::serde_lenient::deserialize_lenient_option_u64"
    )]
    pub timeout: Option<u64>,
}

pub struct TaskOutputTool {
    pub tasks: Arc<TaskRegistry>,
}

fn snapshot_text(snap: &TaskSnapshot) -> String {
    let mut body = snap.output.clone();
    if !body.is_empty() {
        if !body.ends_with('\n') {
            body.push('\n');
        }
        body.push('\n');
    }
    body.push_str(&snap.status.as_line());
    body
}

#[async_trait]
impl Tool for TaskOutputTool {
    type Args = TaskOutputArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        "get_task_output"
    }

    fn description(&self) -> &'static str {
        "Get output and status from a background task.\n\n\
         Usage notes:\n\
         - Pass task_id from background=true commands; a one-element task_ids list is also accepted.\n\
         - Omit timeout (or timeout_ms) or pass 0 for a non-blocking status snapshot; set a positive value to wait up to that many milliseconds, capped at 300000\n\
         - Returns current output, status, and exit code if completed"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "task_id": {
                    "type": "string",
                    "description": "Task ID from a background=true command. A one-element task_ids list is also accepted."
                },
                "timeout": {
                    "type": "integer",
                    "description": "Max wait in milliseconds, up to 300000. Omit or 0 for a non-blocking snapshot. timeout_ms is accepted as an alias."
                }
            },
            "required": ["task_id"]
        })
    }

    async fn run(&self, _ctx: &ToolContext, args: Self::Args) -> Self::Output {
        let timeout = args.timeout.unwrap_or(0);
        let snap = if timeout == 0 {
            self.tasks.snapshot(&args.task_id)
        } else {
            self.tasks.wait(&args.task_id, timeout.min(300_000)).await
        };
        match snap {
            Some(snap) => ToolRunResult {
                ok: true,
                prompt_text: snapshot_text(&snap),
                summary: format!("get_task_output {}", args.task_id),
            },
            None => ToolRunResult {
                ok: false,
                prompt_text: self.tasks.not_found_message(&args.task_id, false),
                summary: "unknown task".into(),
            },
        }
    }
}
