use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use similar::{ChangeTag, TextDiff};

use crate::anchored::write_nofollow;
use crate::paths::resolve_path;
use crate::tool::{permission_denied, Tool, ToolContext, ToolRunResult};
use crate::{
    clamp_display_text, DiffHunk, DiffLine, DiffLineKind, EditDisplay, EditKind, ToolDisplayData,
    MAX_DISPLAY_BYTES,
};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SearchReplaceArgs {
    #[schemars(
        description = "The path to the file to modify. You can use either a relative path in the workspace or an absolute path."
    )]
    pub file_path: String,
    #[schemars(description = "The text to replace")]
    pub old_string: String,
    #[schemars(description = "The text to replace it with (must be different from old_string)")]
    pub new_string: String,
    #[serde(
        default,
        deserialize_with = "crate::serde_lenient::deserialize_lenient_bool"
    )]
    #[schemars(description = "Replace all occurrences of old_string (default false)")]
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
        "Replace an exact string in a file.\n\n\
         - `read_file` prefixes each line with \"LINE_NUMBER|\". That prefix is not part of the file: match only what comes after the |, with its exact indentation.\n\
         - `old_string` must match exactly one place in the file. If it appears more than once, add surrounding lines to make it unique, or set `replace_all` to change every occurrence (handy for renaming an identifier).\n\
         - Empty old_string is illegal; use write_file to replace the whole file."
    }

    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output {
        if args.old_string.is_empty() {
            return ToolRunResult::new(
                false,
                "old_string must not be empty; use write_file to replace the whole file",
                String::new(),
            );
        }

        let path = resolve_path(&ctx.cwd, &args.file_path);
        if ctx
            .read_guard
            .as_ref()
            .is_some_and(|g| g.blocks_read(&path, &ctx.read_phase))
        {
            return permission_denied("");
        }
        if let Some(guard) = ctx.write_guard.as_ref() {
            if let Err(reason) = guard.check(&path) {
                return permission_denied(&reason);
            }
        }
        let src = match ctx.read_to_string_guarded(&path) {
            Ok(s) => s,
            Err(err) => {
                return ToolRunResult::new(
                    false,
                    format!("failed to read {}: {err}", path.display()),
                    String::new(),
                );
            }
        };

        let count = src.matches(&args.old_string).count();
        if count == 0 {
            return ToolRunResult::new(
                false,
                format!("old_string not found in {}", args.file_path),
                String::new(),
            );
        }
        if !args.replace_all && count > 1 {
            return ToolRunResult::new(
                false,
                format!(
                    "old_string matched {count} times; pass replace_all=true or provide a larger unique string"
                ),
                String::new(),
            );
        }

        let new = if args.replace_all {
            src.replace(&args.old_string, &args.new_string)
        } else {
            src.replacen(&args.old_string, &args.new_string, 1)
        };

        let write_result =
            if let Some(root) = ctx.write_guard.as_ref().and_then(|g| g.write_root(&path)) {
                write_nofollow(&root, &path, new.as_bytes())
            } else if ctx
                .write_guard
                .as_ref()
                .is_some_and(|g| !g.enforces_boundary())
            {
                std::fs::write(&path, new.as_bytes())
            } else {
                write_nofollow(&ctx.cwd, &path, new.as_bytes())
            };
        if let Err(err) = write_result {
            return ToolRunResult::new(
                false,
                format!("failed to write {}: {err}", path.display()),
                String::new(),
            );
        }

        let (hunks, additions, deletions) = structured_edit(&src, &new);
        let diff = unified_summary(&args.file_path, &hunks);

        ToolRunResult::new(
            true,
            format!("updated {}", args.file_path),
            format!("{}\n{diff}", args.file_path),
        )
        .with_display(ToolDisplayData::Edit(EditDisplay {
            path: clamp_display_text(&args.file_path, MAX_DISPLAY_BYTES),
            kind: EditKind::Update,
            hunks: cap_hunks(hunks),
            additions,
            deletions,
            line_count: None,
            preview: None,
        }))
    }
}

fn structured_edit(old: &str, new: &str) -> (Vec<DiffHunk>, usize, usize) {
    let diff = TextDiff::from_lines(old, new);
    let mut additions = 0usize;
    let mut deletions = 0usize;
    let mut hunks = Vec::new();
    for group in diff.grouped_ops(3) {
        let Some(first) = group.first() else { continue };
        let header = format!(
            "@@ -{},{} +{},{} @@",
            first.old_range().start.saturating_add(1),
            group.iter().map(|op| op.old_range().len()).sum::<usize>(),
            first.new_range().start.saturating_add(1),
            group.iter().map(|op| op.new_range().len()).sum::<usize>(),
        );
        let mut lines = Vec::new();
        for op in &group {
            for change in diff.iter_changes(op) {
                let text = change.value().trim_end_matches('\n').to_string();
                let (kind, old_line, new_line) = match change.tag() {
                    ChangeTag::Equal => (
                        DiffLineKind::Context,
                        change.old_index().map(|i| i + 1),
                        change.new_index().map(|i| i + 1),
                    ),
                    ChangeTag::Delete => {
                        deletions += 1;
                        (
                            DiffLineKind::Delete,
                            change.old_index().map(|i| i + 1),
                            None,
                        )
                    }
                    ChangeTag::Insert => {
                        additions += 1;
                        (
                            DiffLineKind::Insert,
                            None,
                            change.new_index().map(|i| i + 1),
                        )
                    }
                };
                lines.push(DiffLine {
                    old_line,
                    new_line,
                    kind,
                    text,
                });
            }
        }
        hunks.push(DiffHunk { header, lines });
    }
    (hunks, additions, deletions)
}

fn unified_summary(path: &str, hunks: &[DiffHunk]) -> String {
    let mut out = format!("--- {path}\n+++ {path}\n");
    for hunk in hunks {
        out.push_str(&hunk.header);
        out.push('\n');
        for line in &hunk.lines {
            let sign = match line.kind {
                DiffLineKind::Insert => '+',
                DiffLineKind::Delete => '-',
                DiffLineKind::Context | DiffLineKind::Hunk => ' ',
            };
            out.push(sign);
            out.push_str(&line.text);
            out.push('\n');
        }
    }
    out
}

fn cap_hunks(hunks: Vec<DiffHunk>) -> Vec<DiffHunk> {
    let mut used = 0usize;
    let mut out = Vec::new();
    for hunk in hunks {
        if used >= MAX_DISPLAY_BYTES {
            break;
        }
        let header = clamp_display_text(&hunk.header, MAX_DISPLAY_BYTES - used);
        used += header.len();
        let mut lines = Vec::new();
        for mut line in hunk.lines {
            if used >= MAX_DISPLAY_BYTES {
                break;
            }
            line.text = clamp_display_text(&line.text, MAX_DISPLAY_BYTES - used);
            used += line.text.len();
            lines.push(line);
        }
        out.push(DiffHunk { header, lines });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::{
        PermissionPolicy, PermissionRule, ReadGuardPhase, ReadPathGuard, RuleAction, RuleTool,
        SessionPolicy, WritePathGuard,
    };
    use crate::tool::Tool;
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn search_replace_run_does_not_read_denied_env() {
        let dir = tempfile::tempdir().unwrap();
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
            write_guard: Some(WritePathGuard::from_policy(
                &session,
                dir.path().to_path_buf(),
            )),
            snapshot: None,
        };
        let result = SearchReplaceTool
            .run(
                &ctx,
                SearchReplaceArgs {
                    file_path: ".env".into(),
                    old_string: "SECRET=1".into(),
                    new_string: "SECRET=2".into(),
                    replace_all: false,
                },
            )
            .await;
        assert!(result.prompt_text.starts_with("permission denied"));
        assert_eq!(
            std::fs::read_to_string(dir.path().join(".env")).unwrap(),
            "SECRET=1"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn search_replace_extra_root_does_not_follow_leaf_swapped_after_permission_check() {
        let cwd = tempfile::tempdir().unwrap();
        let extra = tempfile::tempdir().unwrap();
        let target = extra.path().join("public.txt");
        std::fs::write(&target, "safe").unwrap();
        let outside = tempfile::tempdir().unwrap();
        let sentinel = outside.path().join("secret.txt");
        std::fs::write(&sentinel, "TOCTOU-SENTINEL").unwrap();
        let session = SessionPolicy {
            policy: PermissionPolicy::compile(&[PermissionRule {
                action: RuleAction::Deny,
                tool: RuleTool::Read,
                pattern: Some("**/.env".into()),
            }])
            .unwrap(),
            writable_roots: vec![extra.path().to_path_buf()],
            enforce_workspace_boundary: true,
            bash_enforcement: crate::rules::BashEnforcement::Unrestricted,
            sandbox_available: false,
        };
        let ctx = ToolContext {
            cwd: cwd.path().to_path_buf(),
            cancel: CancellationToken::new(),
            output: None,
            read_guard: Some(ReadPathGuard::from_policy(
                &session,
                cwd.path().to_path_buf(),
            )),
            read_phase: ReadGuardPhase::Preview,
            write_guard: Some(WritePathGuard::from_policy(
                &session,
                cwd.path().to_path_buf(),
            )),
            snapshot: None,
        };
        let swap_target = target.clone();
        let swap_sentinel = sentinel.clone();
        crate::anchored::fault::set_before_open_for(target.clone(), move || {
            std::fs::remove_file(&swap_target).unwrap();
            std::os::unix::fs::symlink(&swap_sentinel, &swap_target).unwrap();
        });
        let result = SearchReplaceTool
            .run(
                &ctx,
                SearchReplaceArgs {
                    file_path: target.to_string_lossy().into_owned(),
                    old_string: "safe".into(),
                    new_string: "pwned".into(),
                    replace_all: false,
                },
            )
            .await;
        assert!(
            !result.ok,
            "extra-root search_replace must not edit after a leaf swap: {}",
            result.prompt_text
        );
        assert!(
            result.prompt_text.contains("failed to read"),
            "must fail on the nofollow open, not after reading through the symlink: {}",
            result.prompt_text
        );
        assert_eq!(
            std::fs::read_to_string(&sentinel).unwrap(),
            "TOCTOU-SENTINEL"
        );
    }
}
