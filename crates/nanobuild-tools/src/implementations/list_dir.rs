use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use ignore::WalkBuilder;
use serde::Deserialize;

use crate::paths::resolve_path;
use crate::tool::{Tool, ToolContext, ToolRunResult};

const OUTPUT_BUDGET: usize = 10_000;

#[derive(Debug, Deserialize)]
pub struct ListDirArgs {
    pub target_directory: String,
}

pub struct ListDirTool;

#[async_trait]
impl Tool for ListDirTool {
    type Args = ListDirArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        "list_dir"
    }

    fn description(&self) -> &'static str {
        "List a directory (BFS). Honors .gitignore. \".\" is cwd."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "target_directory": { "type": "string" }
            },
            "required": ["target_directory"]
        })
    }

    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output {
        let root = resolve_path(&ctx.cwd, &args.target_directory);
        if !root.is_dir() {
            return ToolRunResult {
                ok: false,
                prompt_text: format!("not a directory: {}", root.display()),
                summary: "list_dir failed".into(),
            };
        }

        let (prompt_text, truncated) = list_bfs(&root);
        let summary = if truncated {
            "directory listing truncated".into()
        } else {
            "directory listing".into()
        };
        ToolRunResult {
            ok: true,
            prompt_text,
            summary,
        }
    }
}

fn list_bfs(root: &Path) -> (String, bool) {
    let mut out = String::new();
    let mut queue = VecDeque::new();

    for child in list_children(root) {
        if !push_entry(&mut out, root, &child) {
            out.push_str("\n[truncated]");
            return (out, true);
        }
        if is_real_dir(&child) {
            queue.push_back(child);
        }
    }

    while let Some(dir) = queue.pop_front() {
        for child in list_children(&dir) {
            if !push_entry(&mut out, root, &child) {
                out.push_str("\n[truncated]");
                return (out, true);
            }
            if is_real_dir(&child) {
                queue.push_back(child);
            }
        }
    }

    (out, false)
}

fn list_children(dir: &Path) -> Vec<PathBuf> {
    let mut entries: Vec<PathBuf> = WalkBuilder::new(dir)
        .git_ignore(true)
        .hidden(false)
        .filter_entry(|entry| entry.file_name() != ".git")
        .max_depth(Some(1))
        .build()
        .filter_map(Result::ok)
        .map(|entry| entry.into_path())
        .filter(|path| path != dir)
        .collect();
    entries.sort();
    entries
}

fn push_entry(out: &mut String, root: &Path, path: &Path) -> bool {
    let line = rel_display(root, path);
    let extra = if out.is_empty() { 0 } else { 1 };
    if out.len() + extra + line.len() > OUTPUT_BUDGET {
        return false;
    }
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str(&line);
    true
}

fn is_real_dir(path: &Path) -> bool {
    path.symlink_metadata()
        .map(|meta| meta.file_type().is_dir())
        .unwrap_or(false)
}

fn rel_display(root: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    let mut display = rel.to_string_lossy().replace('\\', "/");
    if is_real_dir(path) && !display.ends_with('/') {
        display.push('/');
    }
    display
}
