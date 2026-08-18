use serde_json::Value;
use similar::TextDiff;

use crate::paths::resolve_path;
use crate::tool::ToolContext;

pub async fn preview_summary(ctx: &ToolContext, name: &str, args: &Value) -> String {
    match name {
        "write_file" => write_file_summary(args),
        "search_replace" => search_replace_summary(ctx, args).await,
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

fn bash_summary(args: &Value) -> String {
    let command = args.get("command").and_then(Value::as_str).unwrap_or("");
    match args.get("description").and_then(Value::as_str) {
        Some(desc) if !desc.is_empty() => format!("{desc}\n$ {command}"),
        _ => command.to_string(),
    }
}

async fn search_replace_summary(ctx: &ToolContext, args: &Value) -> String {
    let file_path = args.get("file_path").and_then(Value::as_str).unwrap_or("");
    let old_string = args.get("old_string").and_then(Value::as_str).unwrap_or("");
    let new_string = args.get("new_string").and_then(Value::as_str).unwrap_or("");
    let replace_all = args
        .get("replace_all")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let path = resolve_path(&ctx.cwd, file_path);
    let src = match tokio::fs::read_to_string(&path).await {
        Ok(src) => src,
        Err(_) => return file_path.to_string(),
    };
    let next = if replace_all {
        src.replace(old_string, new_string)
    } else {
        src.replacen(old_string, new_string, 1)
    };
    let diff = TextDiff::from_lines(&src, &next)
        .unified_diff()
        .context_radius(3)
        .header(file_path, file_path)
        .to_string();
    format!("{file_path}\n{diff}")
}
