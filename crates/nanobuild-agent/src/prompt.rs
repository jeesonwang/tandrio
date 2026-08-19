use std::fs;
use std::path::Path;

use chrono::NaiveDate;

use crate::config::{AgentDefinition, PromptMode};

pub const BUILTIN_SYSTEM_PROMPT: &str = "\
You are nanobuild, a CLI coding assistant in a git checkout.
Use read_file, list_dir, and grep to explore. Use write_file to create or overwrite a file.
Use search_replace for surgical edits; never pass an empty old_string.
Use bash only when a real shell is required (timeout is milliseconds).
Use background=true or block_until_ms on bash for long jobs; wait with await_bash.
Prefer small, correct changes. Be concise.";

pub fn collect_agents_md(cwd: &Path) -> String {
    let mut dirs = vec![cwd.to_path_buf()];
    let mut cur = cwd.to_path_buf();
    let mut found_git = cwd.join(".git").exists();
    while let Some(parent) = cur.parent() {
        if found_git {
            break;
        }
        cur = parent.to_path_buf();
        dirs.push(cur.clone());
        if cur.join(".git").exists() {
            found_git = true;
            break;
        }
    }
    if !found_git {
        dirs.truncate(1);
    } else {
        dirs.reverse();
    }

    let mut chunks = Vec::new();
    for dir in dirs {
        let path = dir.join("AGENTS.md");
        if let Ok(content) = fs::read_to_string(&path) {
            chunks.push(format!("{}\n{}", path.display(), content));
        }
    }
    chunks.join("\n\n")
}

pub fn render_system_prompt(cwd: &Path, definition: &AgentDefinition, now: NaiveDate) -> String {
    let mut parts = Vec::new();

    if definition.prompt_mode == PromptMode::Extend {
        parts.push(BUILTIN_SYSTEM_PROMPT.to_string());
    }

    let cwd_display = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    parts.push(format!(
        "Working directory: {}\nDate: {}",
        cwd_display.display(),
        now.format("%Y-%m-%d")
    ));

    if definition.agents_md {
        let agents = collect_agents_md(cwd);
        if agents.is_empty() {
            parts.push("# AGENTS.md".to_string());
        } else {
            parts.push(format!("# AGENTS.md\n{agents}"));
        }
    }

    parts.join("\n\n")
}
