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
        if ctx
            .read_guard
            .as_ref()
            .is_some_and(|g| g.blocks_read(&root, &ctx.read_phase))
        {
            return crate::tool::permission_denied("");
        }
        if !root.is_dir() {
            return ToolRunResult {
                ok: false,
                prompt_text: format!("not a directory: {}", root.display()),
                summary: "list_dir failed".into(),
            };
        }

        let (prompt_text, truncated) = list_bfs(ctx, &root);
        let summary = if truncated {
            format!("{} (truncated)", args.target_directory)
        } else {
            args.target_directory
        };
        ToolRunResult {
            ok: true,
            prompt_text,
            summary,
        }
    }
}

fn list_bfs(ctx: &ToolContext, root: &Path) -> (String, bool) {
    let mut out = String::new();
    let mut queue = VecDeque::new();

    for child in list_children(root) {
        if blocked(ctx, &child) {
            continue;
        }
        if !push_entry(&mut out, root, &child) {
            out.push_str("\n[truncated]");
            return (out, true);
        }
        if is_real_dir(&child) {
            queue.push_back(child);
        }
    }

    while let Some(dir) = queue.pop_front() {
        if blocked(ctx, &dir) {
            continue;
        }
        for child in list_children(&dir) {
            if blocked(ctx, &child) {
                continue;
            }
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

fn blocked(ctx: &ToolContext, path: &Path) -> bool {
    ctx.read_guard
        .as_ref()
        .is_some_and(|g| g.blocks_read(path, &ctx.read_phase))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::{
        PermissionPolicy, PermissionRule, ReadGuardPhase, ReadPathGuard, RuleAction, RuleTool,
        SessionPolicy,
    };
    use crate::tool::Tool;
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn list_dir_skips_denied_children() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ok.txt"), "ok").unwrap();
        std::fs::write(dir.path().join(".env"), "SECRET=1").unwrap();
        let policy = PermissionPolicy::compile(&[PermissionRule {
            action: RuleAction::Deny,
            tool: RuleTool::Read,
            pattern: Some("**/.env".into()),
        }])
        .unwrap();
        let session = SessionPolicy {
            policy,
            writable_roots: vec![],
            enforce_workspace_boundary: true,
            bash_enforcement: crate::rules::BashEnforcement::Unrestricted,
            sandbox_available: false,
        };
        let ctx = ToolContext {
            cwd: dir.path().to_path_buf(),
            cancel: CancellationToken::new(),
            output: None,
            read_guard: Some(ReadPathGuard::from_policy(
                &session,
                dir.path().to_path_buf(),
            )),
            read_phase: ReadGuardPhase::Preview,
            write_guard: None,
            snapshot: None,
        };
        let listed = ListDirTool
            .run(
                &ctx,
                ListDirArgs {
                    target_directory: ".".into(),
                },
            )
            .await;
        assert!(listed.ok, "{}", listed.prompt_text);
        assert!(!listed.prompt_text.contains(".env"));
        assert!(listed.prompt_text.contains("ok.txt"));
    }
}
