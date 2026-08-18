use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

use async_trait::async_trait;
use ignore::overrides::OverrideBuilder;
use ignore::WalkBuilder;
use regex::Regex;
use serde::Deserialize;

use crate::paths::resolve_path;
use crate::tool::{Tool, ToolContext, ToolRunResult};

const MAX_HITS: usize = 100;
const MAX_LINE_CHARS: usize = 400;

#[derive(Debug, Deserialize)]
pub struct GrepArgs {
    pub pattern: String,
    pub path: Option<String>,
    pub glob: Option<String>,
}

pub struct GrepTool;

#[async_trait]
impl Tool for GrepTool {
    type Args = GrepArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        "grep"
    }

    fn description(&self) -> &'static str {
        "Search file contents with a regex. Optional path and glob. Honors .gitignore. Max 100 hits."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "pattern": { "type": "string" },
                "path": { "type": "string" },
                "glob": { "type": "string" }
            },
            "required": ["pattern"]
        })
    }

    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output {
        let regex = match Regex::new(&args.pattern) {
            Ok(regex) => regex,
            Err(err) => {
                return ToolRunResult {
                    ok: false,
                    prompt_text: format!("invalid regex: {err}"),
                    summary: "grep failed".into(),
                };
            }
        };

        let root = match args.path.as_deref() {
            Some(path) => resolve_path(&ctx.cwd, path),
            None => ctx.cwd.clone(),
        };

        if !root.exists() {
            return ToolRunResult {
                ok: false,
                prompt_text: format!("path not found: {}", root.display()),
                summary: "grep failed".into(),
            };
        }

        let mut hits = Vec::new();
        let mut truncated = false;

        if root.is_file() {
            truncated = search_file(&root, &ctx.cwd, &regex, &mut hits);
        } else {
            let mut builder = WalkBuilder::new(&root);
            builder
                .git_ignore(true)
                .hidden(false)
                .filter_entry(|entry| entry.file_name() != ".git");

            if let Some(glob) = args.glob.as_deref() {
                let mut overrides = OverrideBuilder::new(&root);
                if let Err(err) = overrides.add(glob) {
                    return ToolRunResult {
                        ok: false,
                        prompt_text: format!("invalid glob: {err}"),
                        summary: "grep failed".into(),
                    };
                }
                match overrides.build() {
                    Ok(built) => {
                        builder.overrides(built);
                    }
                    Err(err) => {
                        return ToolRunResult {
                            ok: false,
                            prompt_text: format!("invalid glob: {err}"),
                            summary: "grep failed".into(),
                        };
                    }
                }
            }

            for entry in builder.build() {
                let Ok(entry) = entry else {
                    continue;
                };
                if !entry
                    .file_type()
                    .map(|kind| kind.is_file())
                    .unwrap_or(false)
                {
                    continue;
                }
                if search_file(entry.path(), &ctx.cwd, &regex, &mut hits) {
                    truncated = true;
                    break;
                }
            }
        }

        let mut prompt_text = hits.join("\n");
        if truncated {
            if !prompt_text.is_empty() {
                prompt_text.push('\n');
            }
            prompt_text.push_str("[truncated]");
        }

        let summary = if truncated {
            format!("{} matches (truncated)", hits.len())
        } else {
            format!("{} matches", hits.len())
        };

        ToolRunResult {
            ok: true,
            prompt_text,
            summary,
        }
    }
}

fn search_file(path: &Path, cwd: &Path, regex: &Regex, hits: &mut Vec<String>) -> bool {
    let Ok(file) = File::open(path) else {
        return false;
    };
    let display = display_path(cwd, path);
    for (idx, line) in BufReader::new(file).lines().enumerate() {
        let Ok(line) = line else {
            break;
        };
        if !regex.is_match(&line) {
            continue;
        }
        hits.push(format!("{}:{}:{}", display, idx + 1, truncate_line(&line)));
        if hits.len() >= MAX_HITS {
            return true;
        }
    }
    false
}

fn display_path(cwd: &Path, path: &Path) -> String {
    path.strip_prefix(cwd)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn truncate_line(line: &str) -> String {
    if line.chars().count() > MAX_LINE_CHARS {
        let mut truncated: String = line.chars().take(MAX_LINE_CHARS).collect();
        truncated.push('…');
        truncated
    } else {
        line.to_string()
    }
}
