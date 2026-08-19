use std::fs::File;
use std::io::{BufRead, BufReader};

use async_trait::async_trait;
use serde::Deserialize;

use crate::paths::resolve_path;
use crate::tool::{Tool, ToolContext, ToolRunResult};

#[derive(Debug, Deserialize)]
pub struct ReadFileArgs {
    pub target_file: String,
    #[serde(
        default,
        deserialize_with = "crate::serde_lenient::deserialize_lenient_option_i64"
    )]
    pub offset: Option<i64>,
    #[serde(
        default,
        deserialize_with = "crate::serde_lenient::deserialize_lenient_option_usize"
    )]
    pub limit: Option<usize>,
}

pub struct ReadFileTool;

#[async_trait]
impl Tool for ReadFileTool {
    type Args = ReadFileArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        "read_file"
    }

    fn description(&self) -> &'static str {
        "Read a text file. offset is 1-indexed; negative counts from the end. Default 1000 lines."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "target_file": { "type": "string" },
                "offset": { "type": "integer" },
                "limit": { "type": "integer" }
            },
            "required": ["target_file"]
        })
    }

    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output {
        let path = resolve_path(&ctx.cwd, &args.target_file);
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(err) => {
                return ToolRunResult {
                    ok: false,
                    prompt_text: format!("failed to read {}: {err}", path.display()),
                    summary: "read_file failed".into(),
                };
            }
        };

        let lines = match BufReader::new(file).lines().collect::<Result<Vec<_>, _>>() {
            Ok(lines) => lines,
            Err(err) => {
                return ToolRunResult {
                    ok: false,
                    prompt_text: format!("failed to read {}: {err}", path.display()),
                    summary: "read_file failed".into(),
                };
            }
        };

        let total = lines.len() as i64;
        let start = match args.offset {
            None | Some(0) | Some(1) => 0usize,
            Some(n) if n > 0 => (n as usize).saturating_sub(1),
            Some(n) => {
                let from_end = n.unsigned_abs() as usize;
                total.saturating_sub(from_end as i64).max(0) as usize
            }
        };
        let limit = args.limit.unwrap_or(1000);
        let end = start.saturating_add(limit).min(lines.len());
        let start = start.min(end);
        let prompt_text = lines[start..end]
            .iter()
            .enumerate()
            .map(|(i, line)| format!("{}|{line}", start + i + 1))
            .collect::<Vec<_>>()
            .join("\n");

        ToolRunResult {
            ok: true,
            summary: format!("{} lines", end.saturating_sub(start)),
            prompt_text,
        }
    }
}
