use std::fs;
use std::path::Path;
use std::sync::Arc;

use chrono::NaiveDate;
use tempfile::tempdir;

use nanobuild_agent::{
    collect_agents_md_with_user_dir, render_system_prompt, AgentBuilder, AgentDefinition,
};
use nanobuild_tools::ToolBridge;

fn write(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

#[test]
fn builtin_tools_are_the_mvp_names() {
    assert_eq!(
        AgentDefinition::builtin().tools,
        vec![
            "read_file",
            "list_dir",
            "grep",
            "write_file",
            "search_replace",
            "bash",
            "get_task_output",
            "kill_task",
        ]
    );
}

#[test]
fn tool_descriptions_stay_small() {
    let bridge = ToolBridge::mvp();
    assert_eq!(bridge.tool_definitions().len(), 8);
    let joined: String = bridge
        .tool_definitions()
        .iter()
        .map(|t| t.description.clone())
        .collect();
    assert!(
        joined.len() < 20_000,
        "tool descriptions grew past the budget: {}",
        joined.len()
    );
}

#[test]
fn builder_preserves_injected_tool_bridge() {
    let cwd = tempdir().unwrap();
    let custom = Arc::new(ToolBridge::new());
    let agent = AgentBuilder::new(cwd.path().to_path_buf(), AgentDefinition::builtin())
        .tools(custom.clone())
        .build();
    assert!(Arc::ptr_eq(&agent.tools, &custom));
}

#[test]
fn agents_md_walks_to_git_root_root_to_leaf() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("root");
    let pkg = root.join("pkg");
    fs::create_dir_all(&pkg).unwrap();
    fs::create_dir_all(root.join(".git")).unwrap();
    write(&root.join("AGENTS.md"), "root-rules");
    write(&pkg.join("AGENTS.md"), "leaf-rules");

    let text = collect_agents_md_with_user_dir(&pkg, None);
    let root_at = text.find("root-rules").unwrap();
    let leaf_at = text.find("leaf-rules").unwrap();
    assert!(root_at < leaf_at);
}

#[test]
fn agents_md_ignores_claude_md_and_home_grok() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("root");
    let pkg = root.join("pkg");
    fs::create_dir_all(&pkg).unwrap();
    fs::create_dir_all(root.join(".git")).unwrap();
    write(&root.join("AGENTS.md"), "keep-agents");
    write(&root.join("AGENT.md"), "agent-md-must-not-appear");
    write(&root.join("Claude.md"), "unique-claude-md-token");
    write(
        &root.join(".grok").join("rules").join("x.md"),
        "unique-grok-rules-token",
    );
    write(&pkg.join("AGENTS.md"), "keep-leaf");

    let text = collect_agents_md_with_user_dir(&pkg, None);
    assert!(text.contains("keep-agents"));
    assert!(text.contains("keep-leaf"));
    assert!(!text.contains("unique-claude-md-token"));
    assert!(!text.contains("unique-grok-rules-token"));
    assert!(!text.contains("agent-md-must-not-appear"));
}

#[test]
fn no_git_reads_only_cwd_agents() {
    let tmp = tempdir().unwrap();
    let parent = tmp.path().join("parent");
    let cwd = parent.join("cwd");
    fs::create_dir_all(&cwd).unwrap();
    write(&parent.join("AGENTS.md"), "parent-must-not-appear");
    write(&cwd.join("AGENTS.md"), "cwd-only-agents");

    let text = collect_agents_md_with_user_dir(&cwd, None);
    assert!(text.contains("cwd-only-agents"));
    assert!(!text.contains("parent-must-not-appear"));
}

#[test]
fn agents_md_prepends_user_dir_before_repo() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let root = tmp.path().join("root");
    let pkg = root.join("pkg");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&pkg).unwrap();
    fs::create_dir_all(root.join(".git")).unwrap();
    write(&home.join("AGENTS.md"), "user-home-rules");
    write(&root.join("AGENTS.md"), "root-rules");
    write(&pkg.join("AGENTS.md"), "leaf-rules");

    let text = collect_agents_md_with_user_dir(&pkg, Some(&home));
    let home_at = text.find("user-home-rules").unwrap();
    let root_at = text.find("root-rules").unwrap();
    let leaf_at = text.find("leaf-rules").unwrap();
    assert!(home_at < root_at && root_at < leaf_at);
}

#[test]
fn render_includes_cwd_and_date() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().canonicalize().unwrap();
    let s = render_system_prompt(
        &cwd,
        &AgentDefinition::builtin(),
        NaiveDate::from_ymd_opt(2026, 8, 18).unwrap(),
    );
    assert!(s.contains("2026-08-18"));
    assert!(s.contains(cwd.to_str().unwrap()));
}

#[test]
fn render_extend_includes_builtin_blurb_full_skips_it() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().to_path_buf();
    let date = NaiveDate::from_ymd_opt(2026, 8, 18).unwrap();
    let blurb = "You are nanobuild, a CLI coding assistant in a git checkout.";

    let extend = render_system_prompt(&cwd, &AgentDefinition::builtin(), date);
    assert!(extend.contains(blurb));

    let mut full = AgentDefinition::builtin();
    full.prompt_mode = nanobuild_agent::PromptMode::Full;
    let full_prompt = render_system_prompt(&cwd, &full, date);
    assert!(!full_prompt.contains(blurb));
    assert!(full_prompt.contains("Working directory:"));
    assert!(full_prompt.contains("2026-08-18"));
}
