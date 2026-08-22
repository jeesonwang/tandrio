use serde_json::Value;
use similar::TextDiff;

use crate::anchored::read_to_string_nofollow;
use crate::implementations::search_replace::SearchReplaceArgs;
use crate::paths::resolve_path;
use crate::tool::ToolContext;

pub async fn preview_summary(ctx: &ToolContext, name: &str, args: &Value) -> String {
    match name {
        "write_file" => write_file_summary(args),
        "search_replace" => search_replace_summary(ctx, args).await,
        "delete_file" => delete_file_summary(args),
        "bash" => bash_summary(args),
        _ => String::new(),
    }
}

fn write_file_summary(args: &Value) -> String {
    let path = args.get("path").and_then(Value::as_str).unwrap_or("");
    let content = args.get("content").and_then(Value::as_str).unwrap_or("");
    let n = content.lines().count();
    format!("{path} ({n} lines)")
}

fn delete_file_summary(args: &Value) -> String {
    let path = args.get("path").and_then(Value::as_str).unwrap_or("");
    format!("delete {path}")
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
    let src = match read_preview_source(ctx, &path) {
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

fn read_preview_source(ctx: &ToolContext, path: &std::path::Path) -> std::io::Result<String> {
    if ctx.read_guard.is_some() && crate::anchored::relative_to_root(&ctx.cwd, path).is_ok() {
        read_to_string_nofollow(&ctx.cwd, path)
    } else {
        std::fs::read_to_string(path)
    }
}
