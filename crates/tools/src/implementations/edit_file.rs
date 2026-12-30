use std::borrow::Cow;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use similar::{ChangeTag, TextDiff};

use crate::backends::{BackendErrorKind, TextSnapshot, WritePrecondition};
use crate::paths::resolve_session_path;
use crate::tool::{ClassifierProjection, Tool, ToolContext, ToolRunResult};
use crate::{
    clamp_display_text, DiffHunk, DiffLine, DiffLineKind, EditDisplay, EditKind, ToolDisplayData,
    MAX_DISPLAY_BYTES,
};
use crate::{
    validate_edit_precondition, EditGuardError, EditOpKind, EditPrecondition, FileReadEvidence,
};

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EditFileArgs {
    #[schemars(description = "Workspace-relative or absolute file path.")]
    pub file_path: String,
    #[schemars(description = "Non-empty exact text, including indentation.")]
    pub old_string: String,
    #[schemars(description = "Replacement text. Empty deletes the match.")]
    pub new_string: String,
    #[serde(
        default,
        deserialize_with = "crate::serde_lenient::deserialize_lenient_bool"
    )]
    #[schemars(description = "Replace all occurrences of old_string (default false)")]
    pub replace_all: bool,
}

pub(crate) fn format_zero_match_error(src: &str, old_string: &str, display_path: &str) -> String {
    let hint = nearest_match_hint(src, old_string);
    format!(
        "old_string not found in {display_path}. Check exact whitespace and indentation (omit LINE_NUMBER| prefixes), or re-read {display_path} with read_file to verify current contents.{hint}"
    )
}

fn nearest_match_hint(src: &str, old_string: &str) -> String {
    let keyword = old_string
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .split_whitespace()
        .filter(|word| word.len() >= 3)
        .max_by_key(|word| word.len())
        .unwrap_or("");
    if keyword.is_empty() {
        return String::new();
    }
    src.lines()
        .enumerate()
        .find(|(_, line)| line.contains(keyword))
        .map(|(idx, line)| {
            let full = format!("\nNearest match (line {}): {}", idx + 1, line.trim_end());
            if full.len() > 200 {
                format!("{}...", clamp_display_text(&full, 197))
            } else {
                full
            }
        })
        .unwrap_or_default()
}

fn with_lf(text: &str) -> Cow<'_, str> {
    if text.contains("\r\n") {
        Cow::Owned(text.replace("\r\n", "\n"))
    } else {
        Cow::Borrowed(text)
    }
}

impl EditFileArgs {
    /// Apply the builtin's exact, unique-or-replace-all matching contract.
    pub fn apply_exact(&self, src: &str) -> Result<String, String> {
        self.apply_exact_with_display(src, &self.file_path)
    }

    pub(crate) fn apply_exact_with_display(
        &self,
        src: &str,
        display_path: &str,
    ) -> Result<String, String> {
        if self.old_string.is_empty() {
            return Err(
                "old_string must not be empty; use write_file to replace the whole file".into(),
            );
        }
        let text = with_lf(src);
        let old = with_lf(&self.old_string);
        let count = text.matches(old.as_ref()).count();
        if count == 0 {
            return Err(format_zero_match_error(src, &self.old_string, display_path));
        }
        if !self.replace_all && count > 1 {
            return Err(format!("old_string matched {count} times; pass replace_all=true or provide a larger unique string"));
        }

        let new = with_lf(&self.new_string);
        if matches!(text, Cow::Borrowed(_)) {
            let replacement = if src.contains('\n') {
                new.as_ref()
            } else {
                &self.new_string
            };
            return Ok(src.replace(old.as_ref(), replacement));
        }

        // Walk the original line breaks once, translating ascending match
        // boundaries back to byte offsets. Unmatched spans stay byte-exact
        // even in files with mixed line endings.
        let mut endings = src
            .match_indices('\n')
            .map(|(lf, _)| {
                let crlf = lf > 0 && src.as_bytes()[lf - 1] == b'\r';
                (lf - usize::from(crlf), crlf)
            })
            .peekable();
        let mut extra = 0;
        let mut last_crlf = false;
        let mut original = |offset: usize| {
            while let Some((_, crlf)) = endings.next_if(|(at, _)| *at < offset + extra) {
                extra += usize::from(crlf);
                last_crlf = crlf;
            }
            // A final unterminated line inherits the preceding ending.
            (
                offset + extra,
                endings.peek().map_or(last_crlf, |&(_, crlf)| crlf),
            )
        };
        let windows = new.replace('\n', "\r\n");
        let mut result = String::with_capacity(src.len());
        let mut cursor = 0;
        for (offset, matched) in text.match_indices(old.as_ref()) {
            let (start, crlf) = original(offset);
            result.push_str(&src[cursor..start]);
            result.push_str(if crlf { &windows } else { &new });
            cursor = original(offset + matched.len()).0;
        }
        result.push_str(&src[cursor..]);
        Ok(result)
    }
}

pub struct EditFileTool;

#[async_trait]
impl Tool for EditFileTool {
    type Args = EditFileArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        "edit_file"
    }

    fn search_hint(&self) -> &'static str {
        "edit modify replace patch file"
    }

    fn description(&self) -> &'static str {
        "Edit a file by exact string matching and replacement.\n\
         Omit the LINE_NUMBER| prefix from read_file. \
         Match once by including enough context or use replace_all for every match. Zero matches fail. \
         Re-read with read_file if the file changed since your last read or write. \
         Use write_file for whole-file replacement."
    }

    fn classifier_input(&self, args: &Self::Args) -> String {
        self.classifier_projection(args).text
    }

    fn classifier_projection(&self, args: &Self::Args) -> ClassifierProjection {
        let file_path = crate::classifier_input::redact_and_bound(
            &args.file_path,
            crate::classifier_input::MAX_STRING_CHARS,
        );
        let text = serde_json::json!({
            "file_path": file_path.text,
            "replace_all": args.replace_all,
            "old_bytes": args.old_string.len(),
            "new_bytes": args.new_string.len(),
        })
        .to_string();
        ClassifierProjection {
            text,
            truncated: file_path.truncated,
        }
    }

    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output {
        let path = resolve_session_path(&ctx.cwd, ctx.home_dir.as_deref(), &args.file_path);
        let display_path = ctx.format_display_path(&path);
        if let Err(error) = ctx.check_write_path(&path) {
            return EditGuardError::Backend(error.into()).tool_result("");
        }
        if ctx
            .read_guard
            .as_ref()
            .is_some_and(|guard| guard.blocks_read(&path, &ctx.read_phase))
        {
            return EditGuardError::BlockedRead.tool_result("");
        }
        if args.old_string.is_empty() {
            return ToolRunResult::new(
                false,
                "old_string must not be empty; use write_file to replace the whole file",
                String::new(),
            );
        }
        let checked = match validate_edit_precondition(ctx, &path, EditOpKind::EditFile).await {
            Ok(checked) => checked,
            Err(error) => return error.tool_result_for(ctx, &path, ""),
        };
        let snapshot = match checked {
            EditPrecondition::Verified { text, revision } => {
                TextSnapshot::Present { text, revision }
            }
            EditPrecondition::Missing => TextSnapshot::Missing,
            EditPrecondition::Untracked => match ctx.read_text_snapshot(&path).await {
                Ok(snapshot) => snapshot,
                Err(err) => {
                    return ToolRunResult::new(
                        false,
                        format!("failed to read {display_path}: {}", err.user_message()),
                        String::new(),
                    )
                }
            },
            EditPrecondition::DeferredReadApproval | EditPrecondition::ConfidentialWrite => {
                return EditGuardError::BlockedRead.tool_result("")
            }
        };
        let TextSnapshot::Present {
            text: src,
            revision,
        } = snapshot
        else {
            return ToolRunResult::new(
                false,
                format!("failed to read {display_path}: not found"),
                String::new(),
            );
        };

        let new = match args.apply_exact_with_display(&src, &display_path) {
            Ok(new) => new,
            Err(message) => return ToolRunResult::new(false, message, String::new()),
        };

        let key = ctx.file_read_key(&path);
        let mut evidence = None;
        let mut failure_outcome = protocol::InvocationOutcome::Failed;
        let token = ctx.observe_change_before(&path).await;
        let write_result = match ctx
            .commit_text(&path, &new, WritePrecondition::CheckRevision(revision))
            .await
        {
            Ok(receipt) => {
                evidence = key.and_then(|key| {
                    let after_digest = crate::file_read_digest(&new);
                    if !receipt.confirms_digest(after_digest) {
                        return None;
                    }
                    let before_digest = crate::file_read_digest(&src);
                    Some(FileReadEvidence::Replace {
                        key,
                        before_digest,
                        after_digest,
                        total_lines: new.lines().count(),
                    })
                });
                Ok(())
            }
            Err(err) if err.kind() == BackendErrorKind::Cancelled => {
                return ToolRunResult::from_outcome(
                    protocol::InvocationOutcome::Cancelled,
                    "cancelled",
                    String::new(),
                );
            }
            Err(err) => {
                if err.kind() == BackendErrorKind::Denied {
                    failure_outcome = protocol::InvocationOutcome::Denied;
                }
                Err(std::io::Error::other(err.user_message()))
            }
        };
        let write_result = crate::changes::apply_write_fault(&path, write_result);
        let write_ok = write_result.is_ok();
        ctx.observe_change_after(token, write_ok).await;
        if let Err(err) = write_result {
            return ToolRunResult::from_outcome(
                failure_outcome,
                format!("failed to write {display_path}: {err}"),
                String::new(),
            );
        }

        let (hunks, additions, deletions) = structured_edit(&src, &new);
        let diff = unified_summary(&display_path, &hunks);

        ToolRunResult::new(
            true,
            format!("updated {display_path}"),
            format!("{display_path}\n{diff}"),
        )
        .with_file_read_evidence(evidence)
        .with_display(ToolDisplayData::Edit(EditDisplay {
            path: clamp_display_text(&display_path, MAX_DISPLAY_BYTES),
            kind: EditKind::Update,
            prior_existence_unknown: false,
            hunks: cap_hunks(hunks),
            additions,
            deletions,
            line_count: None,
            preview: None,
        }))
    }
}

pub(crate) fn structured_edit(old: &str, new: &str) -> (Vec<DiffHunk>, usize, usize) {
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

pub(crate) fn cap_hunks(hunks: Vec<DiffHunk>) -> Vec<DiffHunk> {
    // Spend the budget on changed lines before context. Charge per-row overhead
    // as well as text so empty lines cannot create an unbounded display.
    const ROW_COST: usize = 64;
    const MAX_ROWS: usize = 128;
    const MAX_LINE_BYTES: usize = 2048;
    let mut used = 0usize;
    let mut count = 0usize;
    let mut retained = hunks
        .iter()
        .map(|h| vec![None; h.lines.len()])
        .collect::<Vec<Vec<Option<String>>>>();
    for changed in [true, false] {
        for (hunk, selected) in hunks.iter().zip(&mut retained) {
            for (line, slot) in hunk.lines.iter().zip(selected) {
                if matches!(line.kind, DiffLineKind::Insert | DiffLineKind::Delete) != changed {
                    continue;
                }
                if count >= MAX_ROWS || used + ROW_COST >= MAX_DISPLAY_BYTES {
                    continue;
                }
                let budget = (MAX_DISPLAY_BYTES - used - ROW_COST).min(MAX_LINE_BYTES);
                let mut text = clamp_display_text(&line.text, budget);
                if text.len() < line.text.len() {
                    let suffix = " … truncated";
                    text = clamp_display_text(&line.text, budget.saturating_sub(suffix.len()));
                    text.push_str(suffix);
                }
                used += text.len() + ROW_COST;
                count += 1;
                *slot = Some(text);
            }
        }
    }
    let mut out = Vec::new();
    let mut skipped_hunk = false;
    for (hunk, selected) in hunks.into_iter().zip(retained) {
        if selected.iter().all(Option::is_none) {
            skipped_hunk = true;
            continue;
        }
        let header = clamp_display_text(&hunk.header, 256);
        let mut lines = Vec::new();
        let mut skipped = skipped_hunk;
        skipped_hunk = false;
        for (mut line, text) in hunk.lines.into_iter().zip(selected) {
            let Some(text) = text else {
                skipped = true;
                continue;
            };
            if skipped {
                lines.push(truncated_diff_line());
                skipped = false;
            }
            line.text = text;
            lines.push(line);
        }
        if skipped {
            lines.push(truncated_diff_line());
        }
        out.push(DiffHunk { header, lines });
    }
    if skipped_hunk {
        if let Some(last) = out.last_mut() {
            last.lines.push(truncated_diff_line());
        }
    }
    out
}

fn truncated_diff_line() -> DiffLine {
    DiffLine {
        old_line: None,
        new_line: None,
        kind: DiffLineKind::Hunk,
        text: "… diff truncated".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crlf_matching_preserves_unedited_bytes_and_uses_local_line_endings() {
        let edit = |src: &str, old: &str, new: &str, replace_all| {
            EditFileArgs {
                file_path: "a.txt".into(),
                old_string: old.into(),
                new_string: new.into(),
                replace_all,
            }
            .apply_exact(src)
        };
        let src = "\u{feff}头\r\none\r\ntwo\r\n尾";
        assert_eq!(
            edit(src, "one\ntwo", "x\ny", false).unwrap(),
            "\u{feff}头\r\nx\r\ny\r\n尾"
        );
        assert_eq!(
            edit(src, "one", "x\r\ny\nz", false).unwrap(),
            "\u{feff}头\r\nx\r\ny\r\nz\r\ntwo\r\n尾"
        );
        assert_eq!(
            edit(src, "尾", "三\n四", false).unwrap(),
            "\u{feff}头\r\none\r\ntwo\r\n三\r\n四"
        );
        assert_eq!(
            edit(src, "one\r\ntwo\n", "", false).unwrap(),
            "\u{feff}头\r\n尾"
        );
        let mixed = "a\r\nb\r\nkeep\nx\ra\na\nb\n";
        assert!(edit(mixed, "a\nb", "q", false)
            .unwrap_err()
            .contains("matched 2 times"));
        assert_eq!(
            edit(mixed, "a\nb", "y\nz", true).unwrap(),
            "y\r\nz\r\nkeep\nx\ra\ny\nz\n"
        );
        assert_eq!(edit("A\nB\n", "A\r\nB", "Q\r\nR", false).unwrap(), "Q\nR\n");
        assert_eq!(edit("a\r\nb\r\n", "\n", "", true).unwrap(), "ab");
        assert!(edit("a\rb", "a\nb", "x", false).is_err());
    }

    #[test]
    fn long_context_keeps_modifications_and_marks_truncation() {
        let context = "x".repeat(MAX_DISPLAY_BYTES + 10);
        let (hunks, _, _) =
            structured_edit(&format!("{context}\nold\n"), &format!("{context}\nnew\n"));
        let capped = cap_hunks(hunks);
        let lines = capped.iter().flat_map(|h| &h.lines).collect::<Vec<_>>();
        assert!(lines
            .iter()
            .any(|l| l.kind == DiffLineKind::Delete && l.text == "old"));
        assert!(lines
            .iter()
            .any(|l| l.kind == DiffLineKind::Insert && l.text == "new"));
        assert!(lines.iter().any(|l| l.text.contains("truncated")));
    }

    #[test]
    fn empty_diff_lines_cannot_bypass_display_budget() {
        let (hunks, _, _) = structured_edit("old\n", &"\n".repeat(20_000));
        let capped = cap_hunks(hunks);
        assert!(capped.iter().map(|h| h.lines.len()).sum::<usize>() < 1024);
        assert!(capped
            .iter()
            .flat_map(|h| &h.lines)
            .any(|l| l.text.contains("truncated")));
    }
    use crate::rules::{
        PermissionPolicy, PermissionRule, ReadGuardPhase, ReadPathGuard, RuleAction, RuleTool,
        SessionPolicy, WritePathGuard,
    };
    use crate::tool::Tool;
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn edit_file_run_does_not_read_denied_env() {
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
            output_observer: None,
            workspace: None,
            read_guard: Some(ReadPathGuard::from_policy(
                &session,
                dir.path().to_path_buf(),
            )),
            file_read_path_mode: crate::FileReadPathMode::default(),
            file_reads: None,
            read_phase: ReadGuardPhase::Preview,
            write_guard: Some(WritePathGuard::from_policy(
                &session,
                dir.path().to_path_buf(),
            )),
            snapshot: None,
            image_store: None,
            changes: None,
            change_call: None,
            execution_owner: crate::ExecutionOwner {
                session_id: String::new(),
                executor_id: None,
                turn_id: None,
            },
            sandbox: crate::SandboxRequirement::NotRequired,
            acp_confirmed: false,
            files: None,
            discovery: None,
            terminal_observer: None,
            call_id: None,
            turn_id: None,
            sampling_request_id: None,
            stall_view: Default::default(),
            task_origin: None,
            output_pump_slot: None,
            tool_snapshot: None,
            read_only_bash: false,
            approved_shell_state: None,
            approved_shell_environment: None,
            shell_dispatch_check: None,
            home_dir: None,
        };
        let result = EditFileTool
            .run(
                &ctx,
                EditFileArgs {
                    file_path: ".env".into(),
                    old_string: "SECRET=1".into(),
                    new_string: "SECRET=2".into(),
                    replace_all: false,
                },
            )
            .await;
        assert!(!result.ok);
        assert!(result.prompt_text.starts_with("permission denied"));
        assert_eq!(
            std::fs::read_to_string(dir.path().join(".env")).unwrap(),
            "SECRET=1"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn edit_file_extra_root_does_not_follow_leaf_swapped_after_permission_check() {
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
            output_observer: None,
            workspace: None,
            read_guard: Some(ReadPathGuard::from_policy(
                &session,
                cwd.path().to_path_buf(),
            )),
            file_read_path_mode: crate::FileReadPathMode::default(),
            file_reads: None,
            read_phase: ReadGuardPhase::Preview,
            write_guard: Some(WritePathGuard::from_policy(
                &session,
                cwd.path().to_path_buf(),
            )),
            snapshot: None,
            image_store: None,
            changes: None,
            change_call: None,
            execution_owner: crate::ExecutionOwner {
                session_id: String::new(),
                executor_id: None,
                turn_id: None,
            },
            sandbox: crate::SandboxRequirement::NotRequired,
            acp_confirmed: false,
            files: None,
            discovery: None,
            terminal_observer: None,
            call_id: None,
            turn_id: None,
            sampling_request_id: None,
            stall_view: Default::default(),
            task_origin: None,
            output_pump_slot: None,
            tool_snapshot: None,
            read_only_bash: false,
            approved_shell_state: None,
            approved_shell_environment: None,
            shell_dispatch_check: None,
            home_dir: None,
        };
        let swap_target = target.clone();
        let swap_sentinel = sentinel.clone();
        crate::anchored::fault::set_before_open_for(target.clone(), move || {
            std::fs::remove_file(&swap_target).unwrap();
            std::os::unix::fs::symlink(&swap_sentinel, &swap_target).unwrap();
        });
        let result = EditFileTool
            .run(
                &ctx,
                EditFileArgs {
                    file_path: target.to_string_lossy().into_owned(),
                    old_string: "safe".into(),
                    new_string: "pwned".into(),
                    replace_all: false,
                },
            )
            .await;
        assert!(
            !result.ok,
            "extra-root edit_file must not edit after a leaf swap: {}",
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

    #[test]
    fn zero_match_error_includes_guidance_and_nearest_match_hint() {
        let src = "fn alpha() {\n    let timeout_ms = 500;\n}\n";
        let args = EditFileArgs {
            file_path: "src/lib.rs".into(),
            old_string: "    let timeout_ms = 999;".into(),
            new_string: "    let timeout_ms = 1000;".into(),
            replace_all: false,
        };
        let err = args.apply_exact(src).unwrap_err();
        assert!(
            err.starts_with("old_string not found in src/lib.rs."),
            "{err}"
        );
        assert!(err.contains("whitespace and indentation"), "{err}");
        assert!(err.contains("read_file"), "{err}");
        assert!(
            err.contains("Nearest match (line 2):     let timeout_ms = 500;"),
            "{err}"
        );
    }
}
