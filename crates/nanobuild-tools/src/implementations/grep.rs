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

        if ctx
            .read_guard
            .as_ref()
            .is_some_and(|g| g.blocks_read(&root, &ctx.read_phase))
        {
            return crate::tool::permission_denied("");
        }

        if root.is_file() {
            truncated = search_file(ctx, &root, &ctx.cwd, &regex, &mut hits);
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
                if search_file(ctx, entry.path(), &ctx.cwd, &regex, &mut hits) {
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

fn search_file(
    ctx: &ToolContext,
    path: &Path,
    cwd: &Path,
    regex: &Regex,
    hits: &mut Vec<String>,
) -> bool {
    if ctx
        .read_guard
        .as_ref()
        .is_some_and(|g| g.blocks_read(path, &ctx.read_phase))
    {
        return false;
    }
    let Ok(file) = ctx.open_guarded(path) else {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::implementations::list_dir::{ListDirArgs, ListDirTool};
    use crate::rules::{
        PermissionPolicy, PermissionRule, ReadGuardPhase, ReadPathGuard, RuleAction, RuleTool,
        SessionPolicy,
    };
    use crate::tool::Tool;
    use tokio_util::sync::CancellationToken;

    fn deny_env_session() -> SessionPolicy {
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
    async fn grep_without_path_and_list_dir_do_not_leak_denied_entries() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("public.txt"), "hello public").unwrap();
        std::fs::write(dir.path().join(".env"), "SECRET=1").unwrap();
        let session = deny_env_session();
        let read_guard = ReadPathGuard::from_policy(&session, dir.path().to_path_buf());
        let grep = GrepTool;
        let ctx = ToolContext {
            cwd: dir.path().to_path_buf(),
            cancel: CancellationToken::new(),
            output: None,
            read_guard: Some(read_guard.clone()),
            read_phase: ReadGuardPhase::Preview,
            write_guard: None,
            snapshot: None,
        };
        let result = grep
            .run(
                &ctx,
                GrepArgs {
                    pattern: "SECRET|hello".into(),
                    path: None,
                    glob: None,
                },
            )
            .await;
        assert!(!result.prompt_text.contains("SECRET"));
        assert!(!result.prompt_text.contains(".env"));
        assert!(result.prompt_text.contains("public") || result.ok);
        let list = ListDirTool;
        let listed = list
            .run(
                &ctx,
                ListDirArgs {
                    target_directory: ".".into(),
                },
            )
            .await;
        assert!(!listed.prompt_text.contains(".env"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn grep_does_not_follow_leaf_swapped_after_permission_check() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("public.txt");
        std::fs::write(&target, "safe").unwrap();
        let outside = tempfile::tempdir().unwrap();
        let sentinel = outside.path().join("secret.txt");
        std::fs::write(&sentinel, "TOCTOU-SENTINEL").unwrap();
        let session = deny_env_session();
        let read_guard = ReadPathGuard::from_policy(&session, dir.path().to_path_buf());
        let ctx = ToolContext {
            cwd: dir.path().to_path_buf(),
            cancel: CancellationToken::new(),
            output: None,
            read_guard: Some(read_guard),
            read_phase: ReadGuardPhase::Preview,
            write_guard: None,
            snapshot: None,
        };
        let swap_target = target.clone();
        let swap_sentinel = sentinel.clone();
        crate::anchored::fault::set_before_open_for(target.clone(), move || {
            std::fs::remove_file(&swap_target).unwrap();
            std::os::unix::fs::symlink(&swap_sentinel, &swap_target).unwrap();
        });

        let result = GrepTool
            .run(
                &ctx,
                GrepArgs {
                    pattern: "TOCTOU-SENTINEL".into(),
                    path: Some("public.txt".into()),
                    glob: None,
                },
            )
            .await;

        assert!(result.ok);
        assert!(!result.prompt_text.contains("TOCTOU-SENTINEL"));
        assert_eq!(result.summary, "0 matches");
    }

    #[cfg(unix)]
    fn extra_root_session(extra: &std::path::Path) -> SessionPolicy {
        let policy = PermissionPolicy::compile(&[PermissionRule {
            action: RuleAction::Deny,
            tool: RuleTool::Read,
            pattern: Some("**/.env".into()),
        }])
        .unwrap();
        SessionPolicy {
            policy,
            writable_roots: vec![extra.to_path_buf()],
            enforce_workspace_boundary: true,
            bash_enforcement: crate::rules::BashEnforcement::Unrestricted,
            sandbox_available: false,
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn grep_extra_root_does_not_follow_leaf_symlink() {
        use crate::rules::WritePathGuard;

        let cwd = tempfile::tempdir().unwrap();
        let extra = tempfile::tempdir().unwrap();
        let target = extra.path().join("public.txt");
        let outside = tempfile::tempdir().unwrap();
        let sentinel = outside.path().join("secret.txt");
        std::fs::write(&sentinel, "TOCTOU-SENTINEL").unwrap();
        std::os::unix::fs::symlink(&sentinel, &target).unwrap();
        let session = extra_root_session(extra.path());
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

        let result = GrepTool
            .run(
                &ctx,
                GrepArgs {
                    pattern: "TOCTOU-SENTINEL".into(),
                    path: Some(target.to_string_lossy().into_owned()),
                    glob: None,
                },
            )
            .await;

        assert!(result.ok, "{}", result.prompt_text);
        assert!(
            !result.prompt_text.contains("TOCTOU-SENTINEL"),
            "extra-root grep must not follow a leaf symlink: {}",
            result.prompt_text
        );
        assert_eq!(result.summary, "0 matches");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn grep_extra_root_does_not_follow_leaf_swapped_after_permission_check() {
        use crate::rules::WritePathGuard;

        let cwd = tempfile::tempdir().unwrap();
        let extra = tempfile::tempdir().unwrap();
        let target = extra.path().join("public.txt");
        std::fs::write(&target, "safe").unwrap();
        let outside = tempfile::tempdir().unwrap();
        let sentinel = outside.path().join("secret.txt");
        std::fs::write(&sentinel, "TOCTOU-SENTINEL").unwrap();
        let session = extra_root_session(extra.path());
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

        let result = GrepTool
            .run(
                &ctx,
                GrepArgs {
                    pattern: "TOCTOU-SENTINEL".into(),
                    path: Some(target.to_string_lossy().into_owned()),
                    glob: None,
                },
            )
            .await;

        assert!(result.ok, "{}", result.prompt_text);
        assert!(
            !result.prompt_text.contains("TOCTOU-SENTINEL"),
            "extra-root grep must not follow a swapped leaf: {}",
            result.prompt_text
        );
        assert_eq!(result.summary, "0 matches");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn grep_outside_roots_does_not_follow_leaf_swapped_to_denied_env() {
        use crate::rules::WritePathGuard;

        let cwd = tempfile::tempdir().unwrap();
        std::fs::write(cwd.path().join(".env"), "SECRET=1").unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("public.txt");
        std::fs::write(&target, "safe").unwrap();
        let session = deny_env_session();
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
        let env_path = cwd.path().join(".env");
        crate::anchored::fault::set_before_open_for(target.clone(), move || {
            std::fs::remove_file(&swap_target).unwrap();
            std::os::unix::fs::symlink(&env_path, &swap_target).unwrap();
        });
        let result = GrepTool
            .run(
                &ctx,
                GrepArgs {
                    pattern: "SECRET".into(),
                    path: Some(target.to_string_lossy().into_owned()),
                    glob: None,
                },
            )
            .await;
        assert!(result.ok, "{}", result.prompt_text);
        assert!(
            !result.prompt_text.contains("SECRET"),
            "out-of-root grep must not follow a swapped leaf to a denied path: {}",
            result.prompt_text
        );
        assert_eq!(result.summary, "0 matches");
    }
}
