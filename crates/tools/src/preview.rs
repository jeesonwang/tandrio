use std::borrow::Cow;

use crate::EditPrecondition;
use serde_json::Value;

use crate::backends::{BackendErrorKind, TextSnapshot};
use crate::implementations::edit_file::{cap_hunks, structured_edit, EditFileArgs};
use crate::paths::{
    format_session_display_path, format_session_display_path_lexical, resolve_session_path,
};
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
    permission_preview_checked(ctx, call_id, name, args, None, None).await
}

async fn permission_preview_checked(
    ctx: &ToolContext,
    call_id: &str,
    name: &str,
    args: &Value,
    checked: Option<&EditPrecondition>,
    approved_target: Option<&std::path::Path>,
) -> PermissionPreview {
    let (summary, display) = match name {
        "edit_file" => edit_file_preview(ctx, args, checked, approved_target).await,
        "write_file" => write_file_preview(ctx, args, checked),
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
        "spawn_agent" | "send_agent_message" => agent_permission_preview(name, args),
        _ => (
            history_summary_with_home_and_mode(
                &ctx.cwd,
                ctx.home_dir.as_deref(),
                ctx.is_local_native_file_io(),
                name,
                args,
            )
            .unwrap_or_default(),
            None,
        ),
    };
    PermissionPreview {
        requirement: Default::default(),
        call_id: call_id.to_string(),
        summary,
        display,
        source_agent_id: None,
        execution_owner: Some(ctx.execution_owner.clone()),
        source_agent_path: None,
        source_session_id: None,
        classifier_reason: None,
    }
}

fn agent_permission_preview(name: &str, args: &Value) -> (String, Option<ToolDisplayData>) {
    let argument = |key| args.get(key).and_then(Value::as_str).unwrap_or_default();
    let message = argument("message");
    let message = if message.len() > crate::subagents::MAX_MESSAGE_BYTES {
        "Message exceeds the 64 KiB agent message limit.".to_owned()
    } else {
        let clean = crate::sanitize_display_text(message);
        crate::classifier_input::redact_sensitive_text_multiline(&clean).0
    };
    let (summary, details) = if name == "spawn_agent" {
        let task = crate::classifier_input::redact_and_bound(
            argument("task_name"),
            crate::classifier_input::MAX_NAME_CHARS,
        )
        .text;
        let role = argument("agent_type").trim();
        let role = if role.is_empty() { "default" } else { role };
        let role = crate::classifier_input::redact_and_bound(
            role,
            crate::classifier_input::MAX_NAME_CHARS,
        )
        .text;
        (task, format!("Agent role: {role}\n\n{message}"))
    } else {
        let target = crate::classifier_input::redact_sensitive_text(argument("target"));
        let mode = crate::classifier_input::redact_sensitive_text(argument("mode"));
        (
            serde_json::json!({ "target": target, "mode": mode }).to_string(),
            message,
        )
    };
    (summary, Some(ToolDisplayData::PermissionDetails(details)))
}

/// Build the diff directly from the snapshot returned by edit preflight.
pub async fn permission_preview_for_checked(
    ctx: &ToolContext,
    call_id: &str,
    registered: &RegisteredTool,
    args: &Value,
    checked: Option<&EditPrecondition>,
) -> PermissionPreview {
    permission_preview_for_checked_target(ctx, call_id, registered, args, checked, None).await
}

pub async fn permission_preview_for_checked_target(
    ctx: &ToolContext,
    call_id: &str,
    registered: &RegisteredTool,
    args: &Value,
    checked: Option<&EditPrecondition>,
    approved_target: Option<&std::path::Path>,
) -> PermissionPreview {
    if let Some(display) = mcp_display_from_origin(&registered.origin, args, None) {
        let (server, tool) = match &display {
            ToolDisplayData::Mcp(mcp) => (mcp.server.clone(), mcp.tool.clone()),
            _ => unreachable!("mcp_display_from_origin returns Mcp"),
        };
        return PermissionPreview {
            requirement: Default::default(),
            call_id: call_id.to_string(),
            summary: mcp_header_summary(&server, &tool, MCP_STATUS_RUNNING),
            display: Some(display),
            source_agent_id: None,
            execution_owner: Some(ctx.execution_owner.clone()),
            source_agent_path: None,
            source_session_id: None,
            classifier_reason: None,
        };
    }
    permission_preview_checked(
        ctx,
        call_id,
        registered.tool.id(),
        args,
        checked,
        approved_target,
    )
    .await
}

pub async fn preview_summary(ctx: &ToolContext, name: &str, args: &Value) -> String {
    match name {
        "edit_file" => edit_file_summary(ctx, args).await,
        _ => history_summary_with_home_and_mode(
            &ctx.cwd,
            ctx.home_dir.as_deref(),
            ctx.is_local_native_file_io(),
            name,
            args,
        )
        .unwrap_or_default(),
    }
}

pub fn compact_failure_reason(raw: &str) -> String {
    let redacted = crate::classifier_input::redact_sensitive_text(raw);
    let first_line = redacted.lines().next().unwrap_or("").trim();
    let without_os_err = match first_line.rfind(" (os error ") {
        Some(idx) if first_line.ends_with(')') => first_line[..idx].trim_end(),
        _ => first_line,
    };
    let normalized: String = without_os_err
        .chars()
        .map(|ch| match ch {
            '(' => '[',
            ')' => ']',
            _ => ch,
        })
        .collect();
    const MAX_REASON_CHARS: usize = 80;
    let mut iter = normalized.char_indices();
    if let Some((cutoff, _)) = iter.nth(MAX_REASON_CHARS) {
        let prev = normalized[..cutoff]
            .char_indices()
            .next_back()
            .map_or(0, |(idx, _)| idx);
        format!("{}…", normalized[..prev].trim_end())
    } else {
        normalized
    }
}

pub fn path_failure_summary(display_path: &str, reason: &str) -> String {
    let short = compact_failure_reason(reason);
    if short.is_empty() {
        display_path.to_string()
    } else {
        format!("{display_path} ({short})")
    }
}

pub fn history_summary(cwd: &std::path::Path, name: &str, args: &Value) -> Option<String> {
    history_summary_with_home(cwd, None, name, args)
}

pub fn history_summary_with_home(
    cwd: &std::path::Path,
    session_home: Option<&std::path::Path>,
    name: &str,
    args: &Value,
) -> Option<String> {
    history_summary_with_home_and_mode(cwd, session_home, true, name, args)
}

pub fn history_summary_with_home_and_mode(
    cwd: &std::path::Path,
    session_home: Option<&std::path::Path>,
    allow_canonicalize: bool,
    name: &str,
    args: &Value,
) -> Option<String> {
    if let Some(summary) =
        tool_argument_summary_with_home_and_mode(cwd, session_home, allow_canonicalize, name, args)
    {
        return Some(summary);
    }
    match name {
        "write_file" => Some(write_file_summary(
            cwd,
            session_home,
            allow_canonicalize,
            args,
        )),
        "edit_file" => Some(path_argument_summary(
            cwd,
            session_home,
            allow_canonicalize,
            args,
            "file_path",
        )),
        "bash" => Some(bash_summary(args)),
        "get_task_output" | "kill_task" => Some(task_id_summary(args)),
        "todo_write" => Some("todos".to_string()),
        "spawn_agent" => {
            let task_name = crate::classifier_input::redact_and_bound(
                args.get("task_name")?.as_str()?,
                crate::classifier_input::MAX_NAME_CHARS,
            );
            Some(serde_json::json!({ "task_name": task_name.text }).to_string())
        }
        "send_agent_message" => {
            let target = args.get("target")?.as_str()?;
            let mode = args.get("mode")?.as_str()?;
            Some(serde_json::json!({ "target": target, "mode": mode }).to_string())
        }
        "interrupt_agent" => {
            let target = args.get("target")?.as_str()?;
            Some(serde_json::json!({ "target": target }).to_string())
        }
        _ => None,
    }
}

pub fn tool_argument_summary(cwd: &std::path::Path, name: &str, args: &Value) -> Option<String> {
    tool_argument_summary_with_home(cwd, None, name, args)
}

pub fn tool_argument_summary_with_home(
    cwd: &std::path::Path,
    session_home: Option<&std::path::Path>,
    name: &str,
    args: &Value,
) -> Option<String> {
    tool_argument_summary_with_home_and_mode(cwd, session_home, true, name, args)
}

pub fn tool_argument_summary_with_home_and_mode(
    cwd: &std::path::Path,
    session_home: Option<&std::path::Path>,
    allow_canonicalize: bool,
    name: &str,
    args: &Value,
) -> Option<String> {
    match name {
        "read_file" | "list_dir" => Some(path_argument_summary(
            cwd,
            session_home,
            allow_canonicalize,
            args,
            "file_path",
        )),
        "grep" => Some(grep_summary(cwd, session_home, allow_canonicalize, args)),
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

fn path_argument_summary(
    cwd: &std::path::Path,
    session_home: Option<&std::path::Path>,
    allow_canonicalize: bool,
    args: &Value,
    key: &str,
) -> String {
    args.get(key)
        .and_then(Value::as_str)
        .map(|raw| {
            if raw.is_empty() {
                String::new()
            } else {
                let resolved = resolve_session_path(cwd, session_home, raw);
                if allow_canonicalize {
                    format_session_display_path(cwd, session_home, &resolved)
                } else {
                    format_session_display_path_lexical(cwd, session_home, &resolved)
                }
            }
        })
        .unwrap_or_default()
}

fn grep_summary(
    cwd: &std::path::Path,
    session_home: Option<&std::path::Path>,
    allow_canonicalize: bool,
    args: &Value,
) -> String {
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
    if let Some(raw) = args
        .get("path")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
    {
        let resolved = resolve_session_path(cwd, session_home, raw);
        let path = if allow_canonicalize {
            format_session_display_path(cwd, session_home, &resolved)
        } else {
            format_session_display_path_lexical(cwd, session_home, &resolved)
        };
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

/// Only show proposed text, never fetch prior contents or disclose existence
/// when the file is write-only. Keep the classifier projection metadata-only.
fn write_file_preview(
    ctx: &ToolContext,
    args: &Value,
    checked: Option<&EditPrecondition>,
) -> (String, Option<ToolDisplayData>) {
    let summary = write_file_summary(
        &ctx.cwd,
        ctx.home_dir.as_deref(),
        ctx.is_local_native_file_io(),
        args,
    );
    let Some(content) = args.get("content").and_then(Value::as_str) else {
        return (summary, None);
    };
    let action = match checked {
        Some(EditPrecondition::Missing) => "Create",
        Some(EditPrecondition::Verified { .. }) => "Overwrite",
        _ => "Write",
    };
    let projection = crate::classifier_input::redact_and_bound_multiline(content, 4096);
    let mut lines = projection.text.lines();
    let mut details = lines.by_ref().take(80).collect::<Vec<_>>().join("\n");
    if projection.truncated || lines.next().is_some() {
        details.push_str("\n[Preview truncated]");
    } else if details.is_empty() {
        details.push_str("[Empty file]");
    }
    (
        format!("{action} {summary}"),
        Some(ToolDisplayData::PermissionDetails(details)),
    )
}

fn write_file_summary(
    cwd: &std::path::Path,
    session_home: Option<&std::path::Path>,
    allow_canonicalize: bool,
    args: &Value,
) -> String {
    let raw = args.get("file_path").and_then(Value::as_str).unwrap_or("");
    let path = if raw.is_empty() {
        String::new()
    } else {
        let resolved = resolve_session_path(cwd, session_home, raw);
        if allow_canonicalize {
            format_session_display_path(cwd, session_home, &resolved)
        } else {
            format_session_display_path_lexical(cwd, session_home, &resolved)
        }
    };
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
    let (summary, display) = edit_file_preview(ctx, args, None, None).await;
    plain_text_preview(&PermissionPreview {
        requirement: Default::default(),
        call_id: String::new(),
        summary,
        display,
        source_agent_id: None,
        execution_owner: Some(ctx.execution_owner.clone()),
        source_agent_path: None,
        source_session_id: None,
        classifier_reason: None,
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
    approved_target: Option<&std::path::Path>,
) -> (String, Option<ToolDisplayData>) {
    match edit_file_edit(ctx, args, checked, approved_target).await {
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
    approved_target: Option<&std::path::Path>,
) -> Result<EditDisplay, String> {
    let edit: EditFileArgs =
        serde_json::from_value(args.clone()).map_err(|_| "invalid arguments".to_string())?;
    let path = approved_target
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| {
            resolve_session_path(&ctx.cwd, ctx.home_dir.as_deref(), &edit.file_path)
        });
    let display_path = ctx.format_display_path(&path);
    if ctx
        .read_guard
        .as_ref()
        .is_some_and(|g| g.blocks_read(&path, &ctx.read_phase))
    {
        return Err(format!("{display_path}: permission denied"));
    }
    if edit.old_string.is_empty() {
        return Err(format!(
            "{display_path}: old_string must not be empty; use write_file to replace the whole file"
        ));
    }
    let src = match checked {
        Some(EditPrecondition::Verified { text, .. }) => Cow::Borrowed(text.as_str()),
        Some(EditPrecondition::Missing) => {
            return Err(format!("{display_path}: failed to read: not found"))
        }
        Some(EditPrecondition::DeferredReadApproval | EditPrecondition::ConfidentialWrite) => {
            return Err(format!("{display_path}: permission denied"))
        }
        Some(EditPrecondition::Untracked) | None => match ctx.read_text_snapshot(&path).await {
            Ok(TextSnapshot::Present { text, .. }) => Cow::Owned(text),
            Ok(TextSnapshot::Missing) => {
                return Err(format!("{display_path}: failed to read: not found"))
            }
            Err(err) if err.kind() == BackendErrorKind::Cancelled => {
                return Err(format!("{display_path}: cancelled"))
            }
            Err(err) => {
                return Err(format!(
                    "{display_path}: failed to read: {}",
                    err.user_message()
                ))
            }
        },
    };
    let next = edit
        .apply_exact_with_display(&src, &display_path)
        .map_err(|message| format!("{display_path}: {message}"))?;
    let (hunks, additions, deletions) = structured_edit(&src, &next);
    Ok(EditDisplay {
        path: clamp_display_text(&display_path, MAX_DISPLAY_BYTES),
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
        }
    }

    #[test]
    fn write_approval_shows_only_bounded_proposed_content() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let args = serde_json::json!({"file_path":"config.txt","content":"new text\n".repeat(120)});
        for (state, expected) in [
            (EditPrecondition::Missing, "Create"),
            (EditPrecondition::ConfidentialWrite, "Write"),
            (
                EditPrecondition::Verified {
                    text: "old".into(),
                    revision: crate::TextRevision {
                        token: "old".into(),
                    },
                },
                "Overwrite",
            ),
        ] {
            let (summary, display) = write_file_preview(&ctx, &args, Some(&state));
            assert!(summary.starts_with(expected));
            let Some(ToolDisplayData::PermissionDetails(details)) = display else {
                panic!()
            };
            assert!(details.starts_with("new text") && details.contains("truncated"));
            assert!(details.lines().count() <= 81);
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
    async fn agent_permission_previews_include_the_message_tail() {
        let message = format!(
            "{}Approved scope ends here.",
            "Check the parser.\n".repeat(650)
        );
        let ctx = context(std::path::Path::new("."));
        for (name, args) in [
            (
                "spawn_agent",
                serde_json::json!({"task_name":"review","agent_type":"reviewer","message":message}),
            ),
            (
                "send_agent_message",
                serde_json::json!({"target":"/root/review","mode":"note","message":message}),
            ),
        ] {
            let preview = permission_preview(&ctx, "call", name, &args).await;
            let display = serde_json::to_string(&preview.display).unwrap();
            assert!(
                display.contains("Approved scope ends here."),
                "{name} has no message tail"
            );
            assert!(
                display.contains(r"Check the parser.\n"),
                "{name} lost the line breaks"
            );
        }
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn edit_preview_preserves_literal_backslashes_in_unix_filenames() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("A")).unwrap();
        for name in [r"A\B.txt", "A/B.txt"] {
            std::fs::write(dir.path().join(name), "old\n").unwrap();
            let preview = permission_preview(
                &context(dir.path()),
                "edit-1",
                "edit_file",
                &serde_json::json!({"file_path":name,"old_string":"old","new_string":"new"}),
            )
            .await;
            let Some(ToolDisplayData::Edit(display)) = preview.display else {
                panic!("missing edit preview")
            };
            assert_eq!(display.path, name);
            for tool in ["read_file", "edit_file"] {
                let started = crate::presentation::started_display_with_home_and_mode(
                    dir.path(),
                    None,
                    true,
                    tool,
                    &serde_json::json!({"file_path":name}),
                );
                let started_path = match started {
                    Some(ToolDisplayData::Read(read)) => read.path,
                    Some(ToolDisplayData::Edit(edit)) => edit.path,
                    _ => panic!("missing {tool} display"),
                };
                assert_eq!(started_path, display.path, "{tool}");
            }
            assert_eq!(
                std::fs::read_to_string(dir.path().join(name)).unwrap(),
                "old\n"
            );
        }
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
    async fn crlf_edit_preview_and_actual_write_agree() {
        use crate::implementations::edit_file::EditFileTool;
        use crate::Tool;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "keep\r\none\r\ntwo\r\n").unwrap();
        let args = serde_json::json!({"file_path":"a.txt","old_string":"one\ntwo","new_string":"three\nfour"});
        let ctx = context(dir.path());
        let preview = permission_preview(&ctx, "c", "edit_file", &args).await;
        assert!(matches!(preview.display, Some(ToolDisplayData::Edit(_))));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "keep\r\none\r\ntwo\r\n"
        );
        let result = EditFileTool
            .run(&ctx, serde_json::from_value(args).unwrap())
            .await;
        assert!(result.ok, "{}", result.prompt_text);
        assert_eq!(preview.display, result.display);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "keep\r\nthree\r\nfour\r\n"
        );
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
        let (_, display) = edit_file_preview(&ctx, &args, Some(&checked), None).await;
        assert!(
            matches!(display, Some(ToolDisplayData::Edit(edit)) if edit.additions == 1 && edit.deletions == 1)
        );
        let (_, deferred) = edit_file_preview(
            &ctx,
            &args,
            Some(&EditPrecondition::DeferredReadApproval),
            None,
        )
        .await;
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

    #[cfg(unix)]
    #[tokio::test]
    async fn remote_permission_preview_uses_lexical_paths_without_host_symlink_collapse() {
        struct RemoteMissingBackend;

        #[async_trait::async_trait]
        impl crate::FileBackend for RemoteMissingBackend {
            fn authority(&self) -> String {
                "remote-host".to_string()
            }
            async fn resolve(
                &self,
                path: &std::path::Path,
                _: crate::FileIntent,
                _: &crate::BackendOperationContext,
            ) -> crate::BackendResult<crate::PathIdentity> {
                Ok(crate::PathIdentity {
                    authority: self.authority(),
                    namespace: "remote-host".into(),
                    logical_path: path.to_path_buf(),
                    verified: "v1".into(),
                })
            }
            async fn list_dir(
                &self,
                _: &crate::PathIdentity,
                _: &crate::BackendOperationContext,
            ) -> crate::BackendResult<Vec<crate::DirectoryEntry>> {
                Err(crate::BackendError::not_found("missing"))
            }
            async fn read_text(
                &self,
                _: &crate::PathIdentity,
                _: &crate::BackendOperationContext,
            ) -> crate::BackendResult<crate::TextSnapshot> {
                Ok(crate::TextSnapshot::Missing)
            }
            async fn write_text(
                &self,
                _: &crate::PathIdentity,
                _: &str,
                _: crate::WritePrecondition,
                _: &crate::BackendOperationContext,
            ) -> crate::BackendResult<crate::WriteReceipt> {
                Err(crate::BackendError::unsupported("write"))
            }
            async fn read_binary(
                &self,
                _: &crate::PathIdentity,
                _: &crate::BackendOperationContext,
            ) -> crate::BackendResult<Vec<u8>> {
                Err(crate::BackendError::unsupported("bin"))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        let link = dir.path().join("link");
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let outside_alias = real.join("a.rs").to_string_lossy().into_owned();

        let remote_ctx = ToolContext::new(link, tokio_util::sync::CancellationToken::new())
            .with_files(std::sync::Arc::new(RemoteMissingBackend));
        let edit_preview = permission_preview(
            &remote_ctx,
            "e1",
            "edit_file",
            &serde_json::json!({"file_path": outside_alias, "old_string": "a", "new_string": "b"}),
        )
        .await;
        assert!(
            edit_preview.summary.contains("/real/a.rs"),
            "expected lexical path without host symlink collapse: {}",
            edit_preview.summary
        );

        let write_preview = permission_preview(
            &remote_ctx,
            "w1",
            "write_file",
            &serde_json::json!({"file_path": outside_alias, "content": "hi"}),
        )
        .await;
        assert!(
            write_preview.summary.contains("/real/a.rs"),
            "expected lexical path in write_file preview: {}",
            write_preview.summary
        );
    }
}
