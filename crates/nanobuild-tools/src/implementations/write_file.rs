use async_trait::async_trait;
use serde::Deserialize;
use tokio::fs;

use crate::paths::resolve_path;
use crate::tool::{Tool, ToolContext, ToolRunResult};

#[derive(Debug, Deserialize)]
pub struct WriteFileArgs {
    pub path: String,
    pub content: String,
}

pub struct WriteFileTool;

#[async_trait]
impl Tool for WriteFileTool {
    type Args = WriteFileArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        "write_file"
    }

    fn description(&self) -> &'static str {
        "Create or overwrite a text file. Parent directories are created as needed."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "content": { "type": "string" }
            },
            "required": ["path", "content"]
        })
    }

    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output {
        let path = resolve_path(&ctx.cwd, &args.path);
        if let Some(parent) = path.parent() {
            if let Err(err) = fs::create_dir_all(parent).await {
                return ToolRunResult {
                    ok: false,
                    prompt_text: format!(
                        "failed to create parent dirs for {}: {err}",
                        path.display()
                    ),
                    summary: "write_file failed".into(),
                };
            }
        }

        if let Err(err) = fs::write(&path, &args.content).await {
            return ToolRunResult {
                ok: false,
                prompt_text: format!("failed to write {}: {err}", path.display()),
                summary: "write_file failed".into(),
            };
        }

        let n = args.content.lines().count();
        ToolRunResult {
            ok: true,
            prompt_text: format!("wrote {n} lines to {}", args.path),
            summary: format!("{} ({n} lines)", args.path),
        }
    }
}
