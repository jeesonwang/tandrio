use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::backends::{BackendErrorKind, TextSnapshot, WritePrecondition};
use crate::paths::resolve_path;
use crate::tool::{permission_denied, Tool, ToolContext, ToolRunResult};
use crate::{clamp_display_text, EditDisplay, EditKind, ToolDisplayData, MAX_DISPLAY_BYTES};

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

    fn description(&self) -> &'static str {
        "Create or overwrite a file.\n\n\
         - Writing to an existing path replaces the file — read it first with the read_file tool.\n\
         - Parent directories are created for you."
    }

    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output {
        let path = resolve_path(&ctx.cwd, &args.path);
        if let Some(guard) = ctx.write_guard.as_ref() {
            if let Err(reason) = guard.check(&path) {
                return permission_denied(&reason);
            }
        }
        let read_blocked = ctx
            .read_guard
            .as_ref()
            .is_some_and(|guard| guard.blocks_read(&path, &ctx.read_phase));
        let (kind, precondition) = if read_blocked {
            // The guard hid the bytes, so this is not TextSnapshot::Missing.
            (None, WritePrecondition::None)
        } else {
            match ctx.read_text_snapshot(&path).await {
                Ok(TextSnapshot::Present { revision, .. }) => (
                    Some(EditKind::Update),
                    WritePrecondition::CheckRevision(revision),
                ),
                Ok(TextSnapshot::Missing) => (Some(EditKind::Create), WritePrecondition::None),
                Err(err) if err.kind() == BackendErrorKind::Cancelled => {
                    return ToolRunResult::new(false, "cancelled", "write_file failed");
                }
                Err(err) => {
                    return ToolRunResult::new(
                        false,
                        format!("failed to read {}: {}", path.display(), err.user_message()),
                        "write_file failed",
                    );
                }
            }
        };
        let token = ctx.observe_change_before(&path).await;
        let mut write_result = match ctx.commit_text(&path, &args.content, precondition).await {
            Ok(_) => Ok(()),
            Err(err) if err.kind() == BackendErrorKind::Cancelled => {
                return ToolRunResult::new(false, "cancelled", "write_file failed");
            }
            Err(err) => Err(std::io::Error::other(err.user_message())),
        };
        if let Some(fault) = crate::changes::take_write_fault(&path) {
            write_result = fault(write_result);
        }
        let write_ok = write_result.is_ok();
        ctx.observe_change_after(token, write_ok).await;
        if let Err(err) = write_result {
            return ToolRunResult::new(
                false,
                format!("failed to write {}: {err}", path.display()),
                "write_file failed",
            );
        }

        let n = args.content.lines().count();
        ToolRunResult::new(
            true,
            format!("wrote {n} lines to {}", args.path),
            format!("{} ({n} lines)", args.path),
        )
        .with_display(ToolDisplayData::Edit(EditDisplay {
            path: clamp_display_text(&args.path, MAX_DISPLAY_BYTES),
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
