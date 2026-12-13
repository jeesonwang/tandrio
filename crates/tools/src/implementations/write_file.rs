use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::backends::{BackendErrorKind, TextSnapshot, WritePrecondition};
use crate::paths::resolve_session_path;
use crate::tool::{ClassifierProjection, Tool, ToolContext, ToolRunResult};
use crate::{clamp_display_text, EditDisplay, EditKind, ToolDisplayData, MAX_DISPLAY_BYTES};
use crate::{
    validate_edit_precondition, EditGuardError, EditOpKind, EditPrecondition, FileReadEvidence,
};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WriteFileArgs {
    #[schemars(
        description = "The path of the file to write. Relative to the workspace or absolute."
    )]
    pub path: String,
    #[schemars(description = "The full file content to write.")]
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

    fn search_hint(&self) -> &'static str {
        "write create save overwrite file"
    }

    fn description(&self) -> &'static str {
        "Create or overwrite a file.\n\n\
         - Before overwriting an existing file, review its entire current contents with read_file in an earlier response. For a partial edit use edit_file.\n\
         - Parent directories are created for you."
    }

    fn classifier_input(&self, args: &Self::Args) -> String {
        self.classifier_projection(args).text
    }

    fn classifier_projection(&self, args: &Self::Args) -> ClassifierProjection {
        let path = crate::classifier_input::redact_and_bound(
            &args.path,
            crate::classifier_input::MAX_STRING_CHARS,
        );
        let text = serde_json::json!({
            "path": path.text,
            "content_lines": args.content.lines().count(),
            "content_bytes": args.content.len(),
        })
        .to_string();
        ClassifierProjection {
            text,
            truncated: path.truncated,
        }
    }

    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output {
        let path = resolve_session_path(&ctx.cwd, ctx.home_dir.as_deref(), &args.path);
        let display_path = ctx.format_display_path(&path);
        let checked = match validate_edit_precondition(ctx, &path, EditOpKind::WriteFile).await {
            Ok(checked) => checked,
            Err(error) => return error.tool_result_for(ctx, &path, "write_file failed"),
        };
        let (kind, precondition) = match checked {
            EditPrecondition::Verified { revision, .. }
            | EditPrecondition::VerifiedUnchanged {
                revision: Some(revision),
            } => (
                Some(EditKind::Update),
                WritePrecondition::CheckRevision(revision),
            ),
            EditPrecondition::VerifiedUnchanged { revision: None } => {
                match ctx.read_text_snapshot(&path).await {
                    Ok(TextSnapshot::Present { text, revision }) => {
                        if let Some(reads) = &ctx.file_reads {
                            let Some(key) = ctx.file_read_key(&path) else {
                                return EditGuardError::Backend(crate::BackendError::denied(
                                    "use a path without '..' for a tracked edit with the local file backend",
                                ))
                                .tool_result("write_file failed");
                            };
                            if reads
                                .get(&key)
                                .is_none_or(|base| base.digest != crate::file_read_digest(&text))
                            {
                                return EditGuardError::Stale.tool_result_for(
                                    ctx,
                                    &path,
                                    "write_file failed",
                                );
                            }
                        }
                        (
                            Some(EditKind::Update),
                            WritePrecondition::CheckRevision(revision),
                        )
                    }
                    Ok(TextSnapshot::Missing) => {
                        (Some(EditKind::Create), WritePrecondition::CreateIfAbsent)
                    }
                    Err(err) if err.kind() == BackendErrorKind::Cancelled => {
                        return ToolRunResult::from_outcome(
                            protocol::InvocationOutcome::Cancelled,
                            "cancelled",
                            "write_file failed",
                        );
                    }
                    Err(err) => {
                        return ToolRunResult::new(
                            false,
                            format!("failed to read {display_path}: {}", err.user_message()),
                            "write_file failed",
                        )
                    }
                }
            }
            EditPrecondition::Missing => {
                (Some(EditKind::Create), WritePrecondition::CreateIfAbsent)
            }
            EditPrecondition::ConfidentialWrite => (None, WritePrecondition::None),
            EditPrecondition::DeferredReadApproval => {
                return EditGuardError::BlockedRead.tool_result("write_file failed")
            }
            EditPrecondition::Untracked => {
                if ctx
                    .read_guard
                    .as_ref()
                    .is_some_and(|guard| guard.blocks_read(&path, &ctx.read_phase))
                {
                    (None, WritePrecondition::None)
                } else {
                    match ctx.read_text_snapshot(&path).await {
                        Ok(TextSnapshot::Present { revision, .. }) => (
                            Some(EditKind::Update),
                            WritePrecondition::CheckRevision(revision),
                        ),
                        Ok(TextSnapshot::Missing) => {
                            (Some(EditKind::Create), WritePrecondition::None)
                        }
                        Err(err) if err.kind() == BackendErrorKind::Cancelled => {
                            return ToolRunResult::from_outcome(
                                protocol::InvocationOutcome::Cancelled,
                                "cancelled",
                                "write_file failed",
                            );
                        }
                        Err(err) => {
                            return ToolRunResult::new(
                                false,
                                format!("failed to read {display_path}: {}", err.user_message()),
                                "write_file failed",
                            )
                        }
                    }
                }
            }
        };
        // Pin a blind write's access before observers or other writers can change the path.
        let write_only_ctx = kind.is_none().then(|| {
            ctx.clone()
                .with_read_phase(crate::ReadGuardPhase::WriteOnly)
        });
        let commit_ctx = write_only_ctx.as_ref().unwrap_or(ctx);
        let key = ctx.file_read_key(&path);
        let token = ctx.observe_change_before(&path).await;
        let mut evidence = None;
        let mut local_cache = None;
        let mut failure_outcome = protocol::InvocationOutcome::Failed;
        let write_result = match commit_ctx
            .commit_text(&path, &args.content, precondition)
            .await
        {
            Ok(receipt) => {
                evidence = key.and_then(|key| {
                    let digest = crate::file_read_digest(&args.content);
                    receipt
                        .confirms_digest(digest)
                        .then(|| FileReadEvidence::Write {
                            key,
                            digest,
                            total_lines: args.content.lines().count(),
                        })
                });
                if let Some(FileReadEvidence::Write { key, digest, .. }) = &evidence {
                    if ctx.is_local_native_file_io() && !receipt.after_invalid {
                        let revision = match &receipt.after {
                            Some(TextSnapshot::Present { revision, .. }) => Some(revision.clone()),
                            _ => None,
                        };
                        local_cache = Some(crate::LocalReadCache {
                            key: key.clone(),
                            digest: *digest,
                            local_stat: crate::local_stat_if_matching_len(
                                &path,
                                args.content.len() as u64,
                            ),
                            revision,
                        });
                    }
                }
                Ok(())
            }
            Err(err) if err.kind() == BackendErrorKind::Cancelled => {
                return ToolRunResult::from_outcome(
                    protocol::InvocationOutcome::Cancelled,
                    "cancelled",
                    "write_file failed",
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
                "write_file failed",
            );
        }

        let n = args.content.lines().count();
        ToolRunResult::new(
            true,
            format!("wrote {n} lines to {display_path}"),
            format!("{display_path} ({n} lines)"),
        )
        .with_file_read_evidence(evidence)
        .with_local_read_cache(local_cache)
        .with_display(ToolDisplayData::Edit(EditDisplay {
            path: clamp_display_text(&display_path, MAX_DISPLAY_BYTES),
            kind: kind.unwrap_or(EditKind::Update),
            prior_existence_unknown: kind.is_none(),
            hunks: Vec::new(),
            additions: 0,
            deletions: 0,
            line_count: Some(n),
            preview: Some(clamp_display_text(&args.content, MAX_DISPLAY_BYTES)),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::{PermissionPolicy, SessionPolicy, WritePathGuard};
    use crate::tool::Tool;
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn write_file_calls_write_guard_before_create_dir_all() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("escape/nested.txt");
        let session = SessionPolicy {
            policy: PermissionPolicy::default(),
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
            read_guard: None,
            file_read_path_mode: crate::FileReadPathMode::default(),
            file_reads: None,
            read_phase: crate::rules::ReadGuardPhase::Preview,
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
            output_pump_slot: None,
            tool_snapshot: None,
            read_only_bash: false,
            approved_shell_state: None,
            approved_shell_environment: None,
            shell_dispatch_check: None,
            home_dir: None,
        };
        let result = WriteFileTool
            .run(
                &ctx,
                WriteFileArgs {
                    path: target.to_string_lossy().into_owned(),
                    content: "nope".into(),
                },
            )
            .await;
        assert!(!result.ok);
        assert!(result.prompt_text.starts_with("permission denied"));
        assert!(!target.exists());
        assert!(!outside.path().join("escape").exists());
    }
}
