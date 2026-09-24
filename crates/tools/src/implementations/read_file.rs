use std::io::{BufRead, BufReader};

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::paths::{resolve_path, workspace_display_path};
use crate::schema::IntegerSchema;
use crate::tool::{permission_denied, Tool, ToolContext, ToolRunResult};
use crate::{clamp_display_text, ReadDisplay, ToolDisplayData, MAX_DISPLAY_BYTES};

fn schema_default_offset() -> Option<i64> {
    Some(1)
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadFileArgs {
    #[schemars(
        description = "The path of the file to read. You can use either a relative path in the workspace or an absolute path. If an absolute path is provided, it will be preserved as is."
    )]
    pub target_file: String,
    #[serde(
        default,
        deserialize_with = "crate::serde_lenient::deserialize_lenient_option_i64"
    )]
    #[schemars(
        with = "IntegerSchema",
        default = "schema_default_offset",
        description = "The line number to start reading from. Only provide if the file is too large to read at once."
    )]
    pub offset: Option<i64>,
    #[serde(
        default,
        deserialize_with = "crate::serde_lenient::deserialize_lenient_option_usize"
    )]
    #[schemars(
        with = "IntegerSchema",
        description = "The number of lines to read. Only provide if the file is too large to read at once."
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
        "Read a file.\n\n\
         Usage:\n\
         - The target_file parameter can be a relative path in the workspace or an absolute path\n\
         - By default, it reads up to 1000 lines starting from the beginning of the file\n\
         - Line numbers (1-based) appear as LINE_NUMBER|LINE_CONTENT on every returned line. offset is 1-indexed; negative counts from the end"
    }

    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output {
        let path = resolve_path(&ctx.cwd, &args.target_file);
        if ctx
            .read_guard
            .as_ref()
            .is_some_and(|g| g.blocks_read(&path, &ctx.read_phase))
        {
            return permission_denied("");
        }
        if let Some(observer) = ctx.snapshot.as_ref() {
            let _ = observer.capture_read(&ctx.cwd, &args.target_file);
        }
        let file = match ctx.open_guarded(&path) {
            Ok(file) => file,
            Err(err) => {
                return ToolRunResult::new(
                    false,
                    format!("failed to read {}: {err}", path.display()),
                    "read_file failed",
                );
            }
        };

        let lines = match BufReader::new(file).lines().collect::<Result<Vec<_>, _>>() {
            Ok(lines) => lines,
            Err(err) => {
                return ToolRunResult::new(
                    false,
                    format!("failed to read {}: {err}", path.display()),
                    "read_file failed",
                );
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
        let range = if start < end {
            format!("{}-{end}", start + 1)
        } else {
            "0".to_string()
        };
        let raw_content = lines[start..end].join("\n");
        let truncated = raw_content.len() > MAX_DISPLAY_BYTES;
        let content = clamp_display_text(&raw_content, MAX_DISPLAY_BYTES);
        let start_line = if start < end { start + 1 } else { 0 };
        let display_path = workspace_display_path(&ctx.cwd, &args.target_file);

        ToolRunResult::new(
            true,
            prompt_text,
            format!("{display_path} ({range} of {total})"),
        )
        .with_display(ToolDisplayData::Read(ReadDisplay {
            path: clamp_display_text(&display_path, MAX_DISPLAY_BYTES),
            start_line,
            total_lines: total as usize,
            content,
            truncated,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::implementations::search_replace::{SearchReplaceArgs, SearchReplaceTool};
    use crate::rules::{
        ApprovalScope, ApprovedAccessSet, AskMatch, PermissionPolicy, PermissionRule,
        ReadGuardPhase, ReadPathGuard, RuleAction, RuleTool, SessionPolicy, WritePathGuard,
    };
    use crate::tool::Tool;
    use crate::ToolDisplayData;
    use tokio_util::sync::CancellationToken;

    async fn read_lines_2_3_of_three_line_rust_file() -> ToolRunResult {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("app.rs"),
            "fn first() {}\nfn second() {}\nfn third() {}\n",
        )
        .unwrap();
        ReadFileTool
            .run(
                &ToolContext::new(dir.path().to_path_buf(), CancellationToken::new()),
                ReadFileArgs {
                    target_file: "app.rs".into(),
                    offset: Some(2),
                    limit: Some(2),
                },
            )
            .await
    }

    fn deny_env() -> SessionPolicy {
        let policy = PermissionPolicy::compile(&[PermissionRule {
            action: RuleAction::Deny,
            tool: RuleTool::Read,
            pattern: Some("**/.env".into()),
        }])
        .unwrap();
        SessionPolicy {
            policy,
            writable_roots: vec![],
            enforce_workspace_boundary: true,
            bash_enforcement: crate::rules::BashEnforcement::Unrestricted,
            sandbox_available: false,
        }
    }

    #[tokio::test]
    async fn read_file_and_search_replace_run_honor_read_guard() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".env"), "SECRET=1").unwrap();
        let session = deny_env();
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
            image_store: None,
        };
        let read = ReadFileTool
            .run(
                &ctx,
                ReadFileArgs {
                    target_file: ".env".into(),
                    offset: None,
                    limit: None,
                },
            )
            .await;
        assert!(!read.ok);
        assert!(read.prompt_text.starts_with("permission denied"));
        assert!(!read.prompt_text.contains("SECRET"));
        let replaced = SearchReplaceTool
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
        assert!(!replaced.ok);
        assert!(replaced.prompt_text.starts_with("permission denied"));
        assert_eq!(
            std::fs::read_to_string(dir.path().join(".env")).unwrap(),
            "SECRET=1"
        );
    }

    #[tokio::test]
    async fn approved_ask_allows_exact_read_but_not_unapproved_children() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("secret.txt"), "secret-body").unwrap();
        std::fs::write(dir.path().join("sibling.txt"), "sibling-body").unwrap();
        let policy = PermissionPolicy::compile(&[PermissionRule {
            action: RuleAction::Ask,
            tool: RuleTool::Read,
            pattern: Some("**/*.txt".into()),
        }])
        .unwrap();
        let session = SessionPolicy {
            policy: policy.clone(),
            writable_roots: vec![],
            enforce_workspace_boundary: true,
            bash_enforcement: crate::rules::BashEnforcement::Unrestricted,
            sandbox_available: false,
        };
        let secret = dir.path().join("secret.txt");
        let preview = ToolContext {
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
            image_store: None,
        };
        let preview_read = ReadFileTool
            .run(
                &preview,
                ReadFileArgs {
                    target_file: "secret.txt".into(),
                    offset: None,
                    limit: None,
                },
            )
            .await;
        assert!(preview_read.prompt_text.starts_with("permission denied"));
        let canonical = crate::paths::canonicalize_nearest_existing(&secret).unwrap();
        let eval = policy.evaluate_all(
            &[crate::rules::ToolAccess::Read(Some(secret.clone()))],
            dir.path(),
        );
        let set = ApprovedAccessSet::for_call("call-1", "read_file", &eval.ask_matches);
        assert!(!eval.ask_matches.is_empty());
        assert!(matches!(eval.ask_matches[0].scope, ApprovalScope::Exact(_)));
        let execute = preview.with_read_phase(ReadGuardPhase::Execute(set.clone()));
        let allowed = ReadFileTool
            .run(
                &execute,
                ReadFileArgs {
                    target_file: "secret.txt".into(),
                    offset: None,
                    limit: None,
                },
            )
            .await;
        assert!(allowed.ok, "{}", allowed.prompt_text);
        assert!(allowed.prompt_text.contains("secret-body"));
        let sibling = ReadFileTool
            .run(
                &execute,
                ReadFileArgs {
                    target_file: "sibling.txt".into(),
                    offset: None,
                    limit: None,
                },
            )
            .await;
        assert!(
            sibling.prompt_text.starts_with("permission denied"),
            "exact token must not cover sibling.txt: {}",
            sibling.prompt_text
        );
        let _ = canonical;
        let _ = AskMatch {
            rule_index: 0,
            scope: ApprovalScope::CallWide,
        };
    }

    #[tokio::test]
    async fn bypass_approves_ask_for_exact_access_but_never_deny() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("secret.txt"), "ask-body").unwrap();
        let ask = PermissionPolicy::compile(&[PermissionRule {
            action: RuleAction::Ask,
            tool: RuleTool::Read,
            pattern: Some("**/secret.txt".into()),
        }])
        .unwrap();
        let session = SessionPolicy {
            policy: ask.clone(),
            writable_roots: vec![],
            enforce_workspace_boundary: true,
            bash_enforcement: crate::rules::BashEnforcement::Unrestricted,
            sandbox_available: false,
        };
        let eval = ask.evaluate_all(
            &[crate::rules::ToolAccess::Read(Some(
                dir.path().join("secret.txt"),
            ))],
            dir.path(),
        );
        let execute = ToolContext {
            cwd: dir.path().to_path_buf(),
            cancel: CancellationToken::new(),
            output: None,
            read_guard: Some(ReadPathGuard::from_policy(
                &session,
                dir.path().to_path_buf(),
            )),
            read_phase: ReadGuardPhase::Execute(ApprovedAccessSet::for_call(
                "c1",
                "read_file",
                &eval.ask_matches,
            )),
            write_guard: None,
            snapshot: None,
            image_store: None,
        };
        let allowed = ReadFileTool
            .run(
                &execute,
                ReadFileArgs {
                    target_file: "secret.txt".into(),
                    offset: None,
                    limit: None,
                },
            )
            .await;
        assert!(allowed.ok, "{}", allowed.prompt_text);

        let deny = deny_env();
        std::fs::write(dir.path().join(".env"), "SECRET=1").unwrap();
        let denied = ToolContext {
            cwd: dir.path().to_path_buf(),
            cancel: CancellationToken::new(),
            output: None,
            read_guard: Some(ReadPathGuard::from_policy(&deny, dir.path().to_path_buf())),
            read_phase: ReadGuardPhase::Execute(ApprovedAccessSet::for_call(
                "c1",
                "read_file",
                &[],
            )),
            write_guard: None,
            snapshot: None,
            image_store: None,
        };
        let blocked = ReadFileTool
            .run(
                &denied,
                ReadFileArgs {
                    target_file: ".env".into(),
                    offset: None,
                    limit: None,
                },
            )
            .await;
        assert!(blocked.prompt_text.starts_with("permission denied"));
        assert!(!blocked.prompt_text.contains("SECRET"));
    }

    #[tokio::test]
    async fn patternless_read_ask_is_call_wide_but_child_rule_is_still_enforced() {
        use crate::implementations::grep::{GrepArgs, GrepTool};
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("public.txt"), "hello public").unwrap();
        std::fs::write(dir.path().join("secret.txt"), "hello secret").unwrap();
        let policy = PermissionPolicy::compile(&[
            PermissionRule {
                action: RuleAction::Ask,
                tool: RuleTool::Read,
                pattern: None,
            },
            PermissionRule {
                action: RuleAction::Ask,
                tool: RuleTool::Read,
                pattern: Some("**/secret.txt".into()),
            },
        ])
        .unwrap();
        let session = SessionPolicy {
            policy: policy.clone(),
            writable_roots: vec![],
            enforce_workspace_boundary: true,
            bash_enforcement: crate::rules::BashEnforcement::Unrestricted,
            sandbox_available: false,
        };
        let pathless = policy.evaluate_all(&[crate::rules::ToolAccess::Read(None)], dir.path());
        assert!(matches!(
            pathless.verdict,
            Some(crate::rules::PolicyVerdict::Ask(_))
        ));
        assert!(pathless
            .ask_matches
            .iter()
            .any(|m| matches!(m.scope, ApprovalScope::CallWide)));
        let set = ApprovedAccessSet::for_call("grep-1", "grep", &pathless.ask_matches);
        let ctx = ToolContext {
            cwd: dir.path().to_path_buf(),
            cancel: CancellationToken::new(),
            output: None,
            read_guard: Some(ReadPathGuard::from_policy(
                &session,
                dir.path().to_path_buf(),
            )),
            read_phase: ReadGuardPhase::Execute(set),
            write_guard: None,
            snapshot: None,
            image_store: None,
        };
        let result = GrepTool
            .run(
                &ctx,
                GrepArgs {
                    pattern: "hello".into(),
                    ..Default::default()
                },
            )
            .await;
        assert!(result.prompt_text.contains("public"));
        assert!(
            !result.prompt_text.contains("secret"),
            "child-specific Ask must stay skipped: {}",
            result.prompt_text
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn read_file_extra_root_does_not_follow_leaf_symlink() {
        let cwd = tempfile::tempdir().unwrap();
        let extra = tempfile::tempdir().unwrap();
        let target = extra.path().join("public.txt");
        let outside = tempfile::tempdir().unwrap();
        let sentinel = outside.path().join("secret.txt");
        std::fs::write(&sentinel, "TOCTOU-SENTINEL").unwrap();
        std::os::unix::fs::symlink(&sentinel, &target).unwrap();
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
            image_store: None,
        };
        let result = ReadFileTool
            .run(
                &ctx,
                ReadFileArgs {
                    target_file: target.to_string_lossy().into_owned(),
                    offset: None,
                    limit: None,
                },
            )
            .await;
        assert!(
            !result.prompt_text.contains("TOCTOU-SENTINEL"),
            "extra-root read_file must not follow a leaf symlink: {}",
            result.prompt_text
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn read_file_outside_roots_does_not_follow_leaf_swapped_to_denied_env() {
        let cwd = tempfile::tempdir().unwrap();
        std::fs::write(cwd.path().join(".env"), "SECRET=1").unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("public.txt");
        std::fs::write(&target, "safe").unwrap();
        let session = deny_env();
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
            image_store: None,
        };
        let swap_target = target.clone();
        let env_path = cwd.path().join(".env");
        crate::anchored::fault::set_before_open_for(target.clone(), move || {
            std::fs::remove_file(&swap_target).unwrap();
            std::os::unix::fs::symlink(&env_path, &swap_target).unwrap();
        });
        let result = ReadFileTool
            .run(
                &ctx,
                ReadFileArgs {
                    target_file: target.to_string_lossy().into_owned(),
                    offset: None,
                    limit: None,
                },
            )
            .await;
        assert!(
            !result.prompt_text.contains("SECRET"),
            "out-of-root read_file must not follow a swapped leaf to a denied path: {}",
            result.prompt_text
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn read_file_outside_roots_still_reads_a_regular_file() {
        let cwd = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("note.txt");
        std::fs::write(&target, "hello-outside").unwrap();
        let session = deny_env();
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
            image_store: None,
        };
        let result = ReadFileTool
            .run(
                &ctx,
                ReadFileArgs {
                    target_file: target.to_string_lossy().into_owned(),
                    offset: None,
                    limit: None,
                },
            )
            .await;
        assert!(result.ok, "{}", result.prompt_text);
        assert!(
            result.prompt_text.contains("hello-outside"),
            "{}",
            result.prompt_text
        );
    }

    #[tokio::test]
    async fn read_display_uses_absolute_range_and_raw_content() {
        let result = read_lines_2_3_of_three_line_rust_file().await;
        let ToolDisplayData::Read(display) = result.display.expect("read display") else {
            panic!("expected read display");
        };
        assert_eq!(display.start_line, 2);
        assert_eq!(display.total_lines, 3);
        assert!(!display.content.contains('|') || !display.content.starts_with("2|"));
        assert!(result.prompt_text.contains("2|"));
    }

    #[tokio::test]
    async fn read_display_offset_past_eof_is_empty_slice() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("app.rs"),
            "fn first() {}\nfn second() {}\nfn third() {}\n",
        )
        .unwrap();
        let result = ReadFileTool
            .run(
                &ToolContext::new(dir.path().to_path_buf(), CancellationToken::new()),
                ReadFileArgs {
                    target_file: "app.rs".into(),
                    offset: Some(10),
                    limit: Some(5),
                },
            )
            .await;
        let ToolDisplayData::Read(display) = result.display.expect("read display") else {
            panic!("expected read display");
        };
        assert_eq!(display.start_line, 0);
        assert_eq!(display.total_lines, 3);
        assert!(display.content.is_empty());
    }

    #[tokio::test]
    async fn read_display_last_empty_line_keeps_start_line() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("app.rs"),
            "fn first() {}\nfn second() {}\n\n",
        )
        .unwrap();
        let result = ReadFileTool
            .run(
                &ToolContext::new(dir.path().to_path_buf(), CancellationToken::new()),
                ReadFileArgs {
                    target_file: "app.rs".into(),
                    offset: Some(3),
                    limit: Some(1),
                },
            )
            .await;
        let ToolDisplayData::Read(display) = result.display.expect("read display") else {
            panic!("expected read display");
        };
        assert_eq!(display.start_line, 3);
        assert_eq!(display.total_lines, 3);
        assert!(display.content.is_empty());
    }
}
