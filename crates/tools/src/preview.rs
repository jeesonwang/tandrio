use std::borrow::Cow;

use crate::EditPrecondition;
use serde_json::Value;

use crate::backends::{BackendErrorKind, TextSnapshot};
use crate::implementations::edit_file::{cap_hunks, structured_edit, EditFileArgs};
use crate::paths::{resolve_path, workspace_display_path};
use crate::registry::RegisteredTool;
use crate::tool::ToolContext;
use crate::{
    clamp_display_text, mcp_display_from_origin, mcp_header_summary, EditDisplay, EditKind,
    ExecuteDisplay, PermissionPreview, ToolDisplayData, MAX_DISPLAY_BYTES, MCP_STATUS_RUNNING,
};

pub async fn permission_preview(
    ctx: &ToolContext,
    call_id: &str,
    name: &str,
    args: &Value,
) -> PermissionPreview {
    permission_preview_checked(ctx, call_id, name, args, None).await
}

async fn permission_preview_checked(
    ctx: &ToolContext,
    call_id: &str,
    name: &str,
    args: &Value,
    checked: Option<&EditPrecondition>,
) -> PermissionPreview {
    let (summary, display) = match name {
        "edit_file" => edit_file_preview(ctx, args, checked).await,
        "bash" => (
            args.get("description")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| args.get("command").and_then(Value::as_str).unwrap_or(""))
                .to_string(),
            args.get("command").and_then(Value::as_str).map(|command| {
                ToolDisplayData::Execute(ExecuteDisplay {
                    command: command.to_string(),
                    task_id: None,
                    terminal_id: None,
                })
            }),
        ),
        _ => (
            history_summary(&ctx.cwd, name, args).unwrap_or_default(),
            None,
        ),
    };
    PermissionPreview {
        call_id: call_id.to_string(),
        summary,
        display,
        source_agent_id: None,
        execution_owner: Some(ctx.execution_owner.clone()),
        source_agent_path: None,
        source_session_id: None,
    }
}

pub async fn permission_preview_for(
    ctx: &ToolContext,
    call_id: &str,
    registered: &RegisteredTool,
    args: &Value,
) -> PermissionPreview {
    permission_preview_for_checked(ctx, call_id, registered, args, None).await
}

/// Build the diff directly from the snapshot returned by edit preflight.
pub async fn permission_preview_for_checked(
    ctx: &ToolContext,
    call_id: &str,
    registered: &RegisteredTool,
    args: &Value,
    checked: Option<&EditPrecondition>,
) -> PermissionPreview {
    if let Some(display) = mcp_display_from_origin(&registered.origin, args, None) {
        let (server, tool) = match &display {
            ToolDisplayData::Mcp(mcp) => (mcp.server.clone(), mcp.tool.clone()),
            _ => unreachable!("mcp_display_from_origin returns Mcp"),
        };
        return PermissionPreview {
            call_id: call_id.to_string(),
            summary: mcp_header_summary(&server, &tool, MCP_STATUS_RUNNING),
            display: Some(display),
            source_agent_id: None,
            execution_owner: Some(ctx.execution_owner.clone()),
            source_agent_path: None,
            source_session_id: None,
        };
    }
    permission_preview_checked(ctx, call_id, registered.tool.id(), args, checked).await
}

pub async fn preview_summary(ctx: &ToolContext, name: &str, args: &Value) -> String {
    match name {
        "edit_file" => edit_file_summary(ctx, args).await,
        _ => history_summary(&ctx.cwd, name, args).unwrap_or_default(),
    }
}

pub fn history_summary(cwd: &std::path::Path, name: &str, args: &Value) -> Option<String> {
    if let Some(summary) = tool_argument_summary(cwd, name, args) {
        return Some(summary);
    }
    match name {
        "write_file" => Some(write_file_summary(args)),
        // Keep summaries readable for sessions saved before the tool rename.
        "edit_file" | "search_replace" => Some(path_argument_summary(cwd, args, "file_path")),
        "bash" => Some(bash_summary(args)),
        "get_task_output" | "kill_task" => Some(task_id_summary(args)),
        "todo_write" => Some("todos".to_string()),
        _ => None,
    }
}

pub fn tool_argument_summary(cwd: &std::path::Path, name: &str, args: &Value) -> Option<String> {
    match name {
        "read_file" => Some(path_argument_summary(cwd, args, "target_file")),
        "list_dir" => Some(path_argument_summary(cwd, args, "target_directory")),
        "grep" => Some(grep_summary(cwd, args)),
        "load_skill" => Some(
            args.get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        ),
        "tool_search" => Some(
            args.get("query")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        ),
        "tool_call" => Some(
            args.get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        ),
        _ => None,
    }
}

fn path_argument_summary(cwd: &std::path::Path, args: &Value, key: &str) -> String {
    args.get(key)
        .and_then(Value::as_str)
        .map(|path| workspace_display_path(cwd, path))
        .unwrap_or_default()
}

fn grep_summary(cwd: &std::path::Path, args: &Value) -> String {
    let pattern = args.get("pattern").and_then(Value::as_str).unwrap_or("");
    let glob = args
        .get("glob")
        .and_then(Value::as_str)
        .filter(|glob| !glob.is_empty());
    let mut summary = if pattern.is_empty() {
        glob.unwrap_or("").to_string()
    } else {
        let mut summary = format!("{pattern:?}");
        if let Some(glob) = glob {
            summary.push_str(" in ");
            summary.push_str(glob);
        }
        summary
    };
    if let Some(path) = args
        .get("path")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
    {
        let path = workspace_display_path(cwd, path);
        if path != "." {
            if !summary.is_empty() {
                summary.push_str(" in ");
            }
            summary.push_str(&path);
        }
    }
    summary
}

fn task_id_summary(args: &Value) -> String {
    if let Some(id) = args.get("task_id").and_then(Value::as_str) {
        return id.to_string();
    }
    match args.get("task_ids") {
        Some(Value::String(id)) => id.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(", "),
        _ => String::new(),
    }
}

fn write_file_summary(args: &Value) -> String {
    let path = args.get("path").and_then(Value::as_str).unwrap_or("");
    let content = args.get("content").and_then(Value::as_str).unwrap_or("");
    let n = content.lines().count();
    format!("{path} ({n} lines)")
}

fn bash_summary(args: &Value) -> String {
    let command = args.get("command").and_then(Value::as_str).unwrap_or("");
    match args.get("description").and_then(Value::as_str) {
        Some(desc) if !desc.is_empty() => format!("{desc}\n$ {command}"),
        _ => command.to_string(),
    }
}

async fn edit_file_summary(ctx: &ToolContext, args: &Value) -> String {
    let (summary, display) = edit_file_preview(ctx, args, None).await;
    plain_text_preview(&PermissionPreview {
        call_id: String::new(),
        summary,
        display,
        source_agent_id: None,
        execution_owner: Some(ctx.execution_owner.clone()),
        source_agent_path: None,
        source_session_id: None,
    })
}

pub fn plain_text_preview(preview: &PermissionPreview) -> String {
    if let Some(ToolDisplayData::Execute(execute)) = &preview.display {
        return if preview.summary.is_empty() || preview.summary == execute.command {
            execute.command.clone()
        } else {
            format!("{}\n$ {}", preview.summary, execute.command)
        };
    }
    let Some(ToolDisplayData::Edit(edit)) = &preview.display else {
        return preview.summary.clone();
    };
    let mut diff = format!(
        "{}\n--- {}\n+++ {}\n",
        preview.summary, edit.path, edit.path
    );
    for hunk in &edit.hunks {
        diff.push_str(&hunk.header);
        diff.push('\n');
        for line in &hunk.lines {
            diff.push(match line.kind {
                crate::DiffLineKind::Insert => '+',
                crate::DiffLineKind::Delete => '-',
                _ => ' ',
            });
            diff.push_str(&line.text);
            diff.push('\n');
        }
    }
    diff
}

async fn edit_file_preview(
    ctx: &ToolContext,
    args: &Value,
    checked: Option<&EditPrecondition>,
) -> (String, Option<ToolDisplayData>) {
    match edit_file_edit(ctx, args, checked).await {
        Ok(edit) => (
            mark_disk_edit(ctx, edit.path.clone()),
            Some(ToolDisplayData::Edit(edit)),
        ),
        Err(summary) => (summary, None),
    }
}

fn mark_disk_edit(ctx: &ToolContext, summary: String) -> String {
    if ctx.file_backend().disk_edit() {
        format!("disk edit {summary}")
    } else {
        summary
    }
}

async fn edit_file_edit(
    ctx: &ToolContext,
    args: &Value,
    checked: Option<&EditPrecondition>,
) -> Result<EditDisplay, String> {
    let EditFileArgs {
        file_path,
        old_string,
        new_string,
        replace_all,
    } = match serde_json::from_value(args.clone()) {
        Ok(args) => args,
        Err(_) => return Err("invalid arguments".to_string()),
    };
    let path = resolve_path(&ctx.cwd, &file_path);
    if ctx
        .read_guard
        .as_ref()
        .is_some_and(|g| g.blocks_read(&path, &ctx.read_phase))
    {
        return Err(format!("{file_path}: permission denied"));
    }
    if old_string.is_empty() {
        return Err(format!(
            "{file_path}: old_string must not be empty; use write_file to replace the whole file"
        ));
    }
    let src = match checked {
        Some(EditPrecondition::Verified { text, .. }) => Cow::Borrowed(text.as_str()),
        Some(EditPrecondition::Missing) => {
            return Err(format!("{file_path}: failed to read: not found"))
        }
        Some(EditPrecondition::DeferredReadApproval | EditPrecondition::ConfidentialWrite) => {
            return Err(format!("{file_path}: permission denied"))
        }
        Some(EditPrecondition::Untracked | EditPrecondition::VerifiedUnchanged { .. }) | None => {
            match ctx.read_text_snapshot(&path).await {
                Ok(TextSnapshot::Present { text, .. }) => Cow::Owned(text),
                Ok(TextSnapshot::Missing) => {
                    return Err(format!("{file_path}: failed to read: not found"))
                }
                Err(err) if err.kind() == BackendErrorKind::Cancelled => {
                    return Err(format!("{file_path}: cancelled"))
                }
                Err(err) => {
                    return Err(format!(
                        "{file_path}: failed to read: {}",
                        err.user_message()
                    ))
                }
            }
        }
    };
    let count = src.matches(&old_string).count();
    if count == 0 {
        return Err(format!("{file_path}: old_string not found in {file_path}"));
    }
    if !replace_all && count > 1 {
        return Err(format!(
            "{file_path}: old_string matched {count} times; pass replace_all=true or provide a larger unique string"
        ));
    }
    let next = if replace_all {
        src.replace(&old_string, &new_string)
    } else {
        src.replacen(&old_string, &new_string, 1)
    };
    let (hunks, additions, deletions) = structured_edit(&src, &next);
    Ok(EditDisplay {
        path: clamp_display_text(&file_path, MAX_DISPLAY_BYTES),
        kind: EditKind::Update,
        prior_existence_unknown: false,
        hunks: cap_hunks(hunks),
        additions,
        deletions,
        line_count: None,
        preview: None,
    })
}

#[cfg(test)]
mod permission_preview_tests {
    use super::*;
    use crate::{DiffLineKind, ToolDisplayData};

    fn context(cwd: &std::path::Path) -> ToolContext {
        ToolContext {
            cwd: cwd.to_path_buf(),
            cancel: tokio_util::sync::CancellationToken::new(),
            output: None,
            output_observer: None,
            workspace: None,
            read_guard: None,
            file_read_path_mode: crate::FileReadPathMode::default(),
            file_reads: None,
            read_phase: crate::ReadGuardPhase::Preview,
            write_guard: None,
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
        }
    }

    #[tokio::test]
    async fn permission_preview_preserves_full_command_and_call_id() {
        let command = format!(
            "echo {}\nprintf done",
            "x".repeat(crate::MAX_DISPLAY_BYTES + 1)
        );
        let preview = permission_preview(
            &context(std::path::Path::new(".")),
            "call-2",
            "bash",
            &serde_json::json!({"command":command,"description":"Run command"}),
        )
        .await;
        assert_eq!(preview.call_id, "call-2");
        assert_eq!(preview.summary, "Run command");
        let Some(ToolDisplayData::Execute(display)) = preview.display else {
            panic!("missing execute preview")
        };
        assert_eq!(display.command, command);
    }

    #[tokio::test]
    async fn permission_preview_has_numbered_diff_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "keep\nold\n").unwrap();
        let preview = permission_preview(
            &context(dir.path()),
            "edit-1",
            "edit_file",
            &serde_json::json!({"file_path":"a.txt","old_string":"old","new_string":"new"}),
        )
        .await;
        assert_eq!(std::fs::read_to_string(path).unwrap(), "keep\nold\n");
        let Some(ToolDisplayData::Edit(display)) = preview.display else {
            panic!("missing edit preview")
        };
        assert_eq!((display.additions, display.deletions), (1, 1));
        assert!(display
            .hunks
            .iter()
            .flat_map(|h| &h.lines)
            .any(|l| l.kind == DiffLineKind::Insert && l.new_line == Some(2) && l.text == "new"));
    }

    #[tokio::test]
    async fn permission_preview_from_verified_text_never_recaptures_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let checked = EditPrecondition::Verified {
            text: "old".into(),
            revision: crate::TextRevision { token: "r1".into() },
        };
        let args =
            serde_json::json!({"file_path":"not-on-disk","old_string":"old","new_string":"new"});
        let (_, display) = edit_file_preview(&ctx, &args, Some(&checked)).await;
        assert!(
            matches!(display, Some(ToolDisplayData::Edit(edit)) if edit.additions == 1 && edit.deletions == 1)
        );
        let (_, deferred) =
            edit_file_preview(&ctx, &args, Some(&EditPrecondition::DeferredReadApproval)).await;
        assert!(deferred.is_none());
    }

    #[tokio::test]
    async fn permission_preview_read_failure_is_explicit_without_diff() {
        let dir = tempfile::tempdir().unwrap();
        let preview = permission_preview(
            &context(dir.path()),
            "edit-1",
            "edit_file",
            &serde_json::json!({"file_path":"missing.txt","old_string":"old","new_string":"new"}),
        )
        .await;
        assert!(preview.summary.contains("failed to read"));
        assert!(preview.display.is_none());
    }
}
