use async_trait::async_trait;
use serde::Deserialize;
use similar::TextDiff;
use tokio::fs;

use crate::paths::resolve_path;
use crate::tool::{Tool, ToolContext, ToolRunResult};

#[derive(Debug, Deserialize)]
pub struct SearchReplaceArgs {
    pub file_path: String,
    pub old_string: String,
    pub new_string: String,
    #[serde(
        default,
        deserialize_with = "crate::serde_lenient::deserialize_lenient_bool"
    )]
    pub replace_all: bool,
}

pub struct SearchReplaceTool;

#[async_trait]
impl Tool for SearchReplaceTool {
    type Args = SearchReplaceArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        "search_replace"
    }

    fn description(&self) -> &'static str {
        "Replace text in a file. Empty old_string is illegal; use write_file for whole-file writes."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "file_path": { "type": "string" },
                "old_string": { "type": "string" },
                "new_string": { "type": "string" },
                "replace_all": { "type": "boolean" }
            },
            "required": ["file_path", "old_string", "new_string"]
        })
    }

    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output {
        if args.old_string.is_empty() {
            return ToolRunResult {
                ok: false,
                prompt_text:
                    "old_string must not be empty; use write_file to replace the whole file".into(),
                summary: String::new(),
            };
        }

        let path = resolve_path(&ctx.cwd, &args.file_path);
        let src = match fs::read_to_string(&path).await {
            Ok(s) => s,
            Err(err) => {
                return ToolRunResult {
                    ok: false,
                    prompt_text: format!("failed to read {}: {err}", path.display()),
                    summary: String::new(),
                };
            }
        };

        let count = src.matches(&args.old_string).count();
        if count == 0 {
            return ToolRunResult {
                ok: false,
                prompt_text: format!("old_string not found in {}", args.file_path),
                summary: String::new(),
            };
        }
        if !args.replace_all && count > 1 {
            return ToolRunResult {
                ok: false,
                prompt_text: format!(
                    "old_string matched {count} times; pass replace_all=true or provide a larger unique string"
                ),
                summary: String::new(),
            };
        }

        let new = if args.replace_all {
            src.replace(&args.old_string, &args.new_string)
        } else {
            src.replacen(&args.old_string, &args.new_string, 1)
        };

        if let Err(err) = fs::write(&path, &new).await {
            return ToolRunResult {
                ok: false,
                prompt_text: format!("failed to write {}: {err}", path.display()),
                summary: String::new(),
            };
        }

        let diff = TextDiff::from_lines(&src, &new)
            .unified_diff()
            .context_radius(3)
            .header(&args.file_path, &args.file_path)
            .to_string();

        ToolRunResult {
            ok: true,
            prompt_text: format!("updated {}", args.file_path),
            summary: format!("{}\n{diff}", args.file_path),
        }
    }
}
