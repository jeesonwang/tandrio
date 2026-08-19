use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;

use crate::tasks::{TaskRegistry, TaskSnapshot};
use crate::tool::{Tool, ToolContext, ToolRunResult};

#[derive(Debug, Deserialize)]
pub struct AwaitBashArgs {
    pub task_id: String,
    #[serde(
        default,
        deserialize_with = "crate::serde_lenient::deserialize_lenient_option_u64"
    )]
    pub timeout: Option<u64>,
}

pub struct AwaitBashTool {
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
impl Tool for AwaitBashTool {
    type Args = AwaitBashArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        "await_bash"
    }

    fn description(&self) -> &'static str {
        "Snapshot or wait for a background bash task. timeout 0 returns immediately."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "task_id": { "type": "string" },
                "timeout": {
                    "type": "integer",
                    "description": "Milliseconds to wait; 0 returns a snapshot (max 300000)"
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
                summary: format!("await_bash {}", args.task_id),
            },
            None => ToolRunResult {
                ok: false,
                prompt_text: "unknown task".into(),
                summary: "unknown task".into(),
            },
        }
    }
}
