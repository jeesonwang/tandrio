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
#[serde(deny_unknown_fields)]
pub struct WriteFileArgs {
    #[schemars(
        description = "The path of the file to write. Relative to the workspace or absolute."
    )]
    pub file_path: String,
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
        "Create or overwrite a file.\n\
         Parent directories are created as needed. \
         Before overwriting an existing file, read it first with read_file in this conversation (even a partial read, empty-file read, or file attachment counts; grep, bash output, and prior blind edit_file calls do not), and re-read if the file changed since your last read or write. \
         Check what to preserve before replacing a file. Prefer edit_file for targeted changes."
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
            "content_lines": args.content.lines().count(),
            "content_bytes": args.content.len(),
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
        let checked = match validate_edit_precondition(ctx, &path, EditOpKind::WriteFile).await {
            Ok(checked) => checked,
            Err(error) => {
                let summary = crate::path_failure_summary(&display_path, &error.to_string());
                return error.tool_result_for(ctx, &path, &summary);
            }
        };
        let (kind, precondition) = match checked {
            EditPrecondition::Verified { revision, .. } => (
                Some(EditKind::Update),
                WritePrecondition::CheckRevision(revision),
            ),
            EditPrecondition::Missing => {
                (Some(EditKind::Create), WritePrecondition::CreateIfAbsent)
            }
            EditPrecondition::ConfidentialWrite => (None, WritePrecondition::None),
            EditPrecondition::DeferredReadApproval => {
                let summary = crate::path_failure_summary(&display_path, "permission denied");
                return EditGuardError::BlockedRead.tool_result(&summary);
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
                                crate::path_failure_summary(&display_path, "cancelled"),
                            );
                        }
                        Err(err) => {
                            let reason = err.user_message();
                            return ToolRunResult::new(
                                false,
                                format!("failed to read {display_path}: {reason}"),
                                crate::path_failure_summary(&display_path, &reason),
                            );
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
                Ok(())
            }
            Err(err) if err.kind() == BackendErrorKind::Cancelled => {
                return ToolRunResult::from_outcome(
                    protocol::InvocationOutcome::Cancelled,
                    "cancelled",
                    crate::path_failure_summary(&display_path, "cancelled"),
                );
            }
            Err(err) => {
                if err.kind() == BackendErrorKind::Denied {
                    failure_outcome = protocol::InvocationOutcome::Denied;
                }
                let mut message = err.user_message();
                if kind == Some(EditKind::Update)
                    && err.kind() == BackendErrorKind::Conflict
                    && message.starts_with("revision changed")
                    && !message.contains("read_file")
                {
                    message.push_str(
                        ". Read it again with read_file and revise the change before retrying.",
                    );
                }
                Err(std::io::Error::other(message))
            }
        };
        let write_result = crate::changes::apply_write_fault(&path, write_result);
        let write_ok = write_result.is_ok();
        ctx.observe_change_after(token, write_ok).await;
        if let Err(err) = write_result {
            let reason = err.to_string();
            return ToolRunResult::from_outcome(
                failure_outcome,
                format!("failed to write {display_path}: {reason}"),
                crate::path_failure_summary(&display_path, &reason),
            );
        }

        let n = args.content.lines().count();
        ToolRunResult::new(
            true,
            format!("wrote {n} lines to {display_path}"),
            format!("{display_path} ({n} lines)"),
        )
        .with_file_read_evidence(evidence)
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

    #[test]
    fn write_file_rejects_legacy_path_alias() {
        assert!(serde_json::from_value::<WriteFileArgs>(serde_json::json!({
            "path": "note",
            "content": "x"
        }))
        .is_err());
    }

    #[tokio::test]
    async fn write_conflicts_request_a_reread_only_for_changed_revisions() {
        struct ConcurrentWriter;

        #[async_trait]
        impl crate::FileChangeObserver for ConcurrentWriter {
            async fn before_write(
                &self,
                _ctx: &ToolContext,
                path: &std::path::Path,
            ) -> Option<crate::FileChangeToken> {
                tokio::fs::write(path, "other").await.unwrap();
                None
            }

            async fn after_write(
                &self,
                _ctx: &ToolContext,
                _token: crate::FileChangeToken,
                _write_ok: bool,
            ) {
            }
        }

        for existing in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let cwd = dir.path().canonicalize().unwrap();
            let target = cwd.join("note");
            let reads = crate::FileReadState::default();
            let ctx = ToolContext::new(cwd, CancellationToken::new())
                .with_file_reads(Default::default(), reads.clone());
            let args = || WriteFileArgs {
                file_path: "note".into(),
                content: "draft".into(),
            };
            if existing {
                let created = WriteFileTool.run(&ctx, args()).await;
                assert!(created.ok, "{}", created.prompt_text);
                reads.apply(&created.file_read_evidence.unwrap());
            }
            let ctx = ctx.with_changes(std::sync::Arc::new(ConcurrentWriter));
            let result = WriteFileTool.run(&ctx, args()).await;
            assert_eq!(result.outcome, protocol::InvocationOutcome::Failed);
            assert!(result.file_read_evidence.is_none());
            let reason = if existing {
                "revision changed"
            } else {
                "file already exists"
            };
            assert!(
                result.prompt_text.contains(reason),
                "{}",
                result.prompt_text
            );
            assert_eq!(result.prompt_text.contains("read_file"), existing);
            assert_eq!(tokio::fs::read_to_string(target).await.unwrap(), "other");
        }
    }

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
        let result = WriteFileTool
            .run(
                &ctx,
                WriteFileArgs {
                    file_path: target.to_string_lossy().into_owned(),
                    content: "nope".into(),
                },
            )
            .await;
        assert!(!result.ok);
        assert!(result.prompt_text.starts_with("permission denied"));
        assert!(!target.exists());
        assert!(!outside.path().join("escape").exists());
        assert!(
            result.summary.contains("escape/nested.txt ("),
            "{}",
            result.summary
        );
        assert!(
            !result.summary.contains("write_file failed"),
            "{}",
            result.summary
        );
    }

    #[tokio::test]
    async fn write_file_failure_summary_includes_path_and_reason() {
        let dir = tempfile::tempdir().unwrap();
        let existing = dir.path().join("existing.txt");
        std::fs::write(&existing, "before").unwrap();

        let mut ctx = ToolContext::new(dir.path().to_path_buf(), CancellationToken::new());
        ctx.file_reads = Some(crate::FileReadState::default());

        let unread = WriteFileTool
            .run(
                &ctx,
                WriteFileArgs {
                    file_path: "existing.txt".into(),
                    content: "after".into(),
                },
            )
            .await;
        assert!(!unread.ok);
        assert!(
            unread.summary.starts_with("existing.txt ("),
            "{}",
            unread.summary
        );
        assert!(
            !unread.summary.contains("write_file failed"),
            "{}",
            unread.summary
        );
    }
}
