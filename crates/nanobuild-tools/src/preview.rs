use serde_json::Value;
use similar::TextDiff;

use crate::implementations::search_replace::SearchReplaceArgs;
use crate::paths::{resolve_path, workspace_display_path};
use crate::tool::ToolContext;

pub async fn preview_summary(ctx: &ToolContext, name: &str, args: &Value) -> String {
    match name {
        "search_replace" => search_replace_summary(ctx, args).await,
        _ => history_summary(&ctx.cwd, name, args).unwrap_or_default(),
    }
}

pub fn history_summary(cwd: &std::path::Path, name: &str, args: &Value) -> Option<String> {
    if let Some(summary) = tool_argument_summary(cwd, name, args) {
        return Some(summary);
    }
    match name {
        "write_file" => Some(write_file_summary(args)),
        "search_replace" => Some(path_argument_summary(cwd, args, "file_path")),
        "bash" => Some(bash_summary(args)),
        "get_task_output" | "kill_task" => Some(task_id_summary(args)),
        _ => None,
    }
}

pub fn tool_argument_summary(cwd: &std::path::Path, name: &str, args: &Value) -> Option<String> {
    match name {
        "read_file" => Some(path_argument_summary(cwd, args, "target_file")),
        "list_dir" => Some(path_argument_summary(cwd, args, "target_directory")),
        "grep" => Some(grep_summary(cwd, args)),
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

async fn search_replace_summary(ctx: &ToolContext, args: &Value) -> String {
    let SearchReplaceArgs {
        file_path,
        old_string,
        new_string,
        replace_all,
    } = match serde_json::from_value(args.clone()) {
        Ok(args) => args,
        Err(_) => return "invalid arguments".to_string(),
    };
    let path = resolve_path(&ctx.cwd, &file_path);
    if ctx
        .read_guard
        .as_ref()
        .is_some_and(|g| g.blocks_read(&path, &ctx.read_phase))
    {
        return format!("{file_path}: permission denied");
    }
    if old_string.is_empty() {
        return format!(
            "{file_path}: old_string must not be empty; use write_file to replace the whole file"
        );
    }
    let src = match ctx.read_to_string_guarded(&path) {
        Ok(src) => src,
        Err(_) => return file_path.to_string(),
    };
    let count = src.matches(&old_string).count();
    if count == 0 {
        return format!("{file_path}: old_string not found in {file_path}");
    }
    if !replace_all && count > 1 {
        return format!(
            "{file_path}: old_string matched {count} times; pass replace_all=true or provide a larger unique string"
        );
    }
    let next = if replace_all {
        src.replace(&old_string, &new_string)
    } else {
        src.replacen(&old_string, &new_string, 1)
    };
    let diff = TextDiff::from_lines(&src, &next)
        .unified_diff()
        .context_radius(3)
        .header(&file_path, &file_path)
        .to_string();
    format!("{file_path}\n{diff}")
}
