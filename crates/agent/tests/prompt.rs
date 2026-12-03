use std::fs;
use std::path::Path;
use std::sync::Arc;

use chrono::NaiveDate;
use tempfile::tempdir;

use agent::{
    collect_agents_md_with_user_dir, collect_startup_agents_md_with_roots,
    render_environment_context, render_system_prompt, InteractionMode, PromptBundle,
    PromptCompiler, PromptEnvironment, PromptMode, PromptProfile, SystemPromptBase,
    BUILTIN_SYSTEM_PROMPT,
};
use protocol::{ConversationItem, ENVIRONMENT_CONTEXT_CLOSE_TAG, ENVIRONMENT_CONTEXT_OPEN_TAG};
use tools::ToolBridge;

fn write(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

#[test]
fn builtin_tools_are_the_mvp_names() {
    assert_eq!(
        agent::DEFAULT_MVP_PROMPT_TOOLS,
        &[
            "read_file",
            "list_dir",
            "grep",
            "write_file",
            "edit_file",
            "bash",
            "get_task_output",
            "kill_task",
            "todo_write",
        ]
    );
}

#[test]
fn tool_descriptions_stay_small() {
    let bridge = ToolBridge::mvp();
    let definitions = bridge.tool_definitions();
    let names: std::collections::BTreeSet<_> =
        definitions.iter().map(|tool| tool.name.as_str()).collect();
    let expected: std::collections::BTreeSet<_> = [
        "read_file",
        "list_dir",
        "grep",
        "write_file",
        "edit_file",
        "bash",
        "get_task_output",
        "kill_task",
        "todo_write",
        "ask_user",
        "tool_search",
        "tool_call",
    ]
    .into_iter()
    .collect();
    assert_eq!(names, expected);
    let joined: String = definitions.iter().map(|t| t.description.clone()).collect();
    assert!(
        joined.len() < 20_000,
        "tool descriptions grew past the budget: {}",
        joined.len()
    );
}

#[test]
fn compiler_puts_environment_context_in_bundle_not_system() {
    let tmp = tempdir().unwrap();
    let date = NaiveDate::from_ymd_opt(2026, 8, 18).unwrap();
    let shell = tools::BackendShell::Unknown;
    let profile = PromptProfile::default();
    let bundle = PromptCompiler::new(
        &profile,
        PromptEnvironment {
            cwd: tmp.path(),
            date,
            shell: &shell,
            remote_workspace: false,
            is_git_repo: false,
        },
    )
    .compile();
    assert!(bundle
        .environment_context
        .starts_with(ENVIRONMENT_CONTEXT_OPEN_TAG));
    assert!(!bundle.system_prompt.contains(ENVIRONMENT_CONTEXT_OPEN_TAG));
    assert!(!bundle.system_prompt.contains("<os>"));
}

#[test]
fn compiler_reads_injected_tool_bridge_without_mutating() {
    let cwd = tempdir().unwrap();
    let date = NaiveDate::from_ymd_opt(2026, 8, 18).unwrap();
    let shell = tools::BackendShell::Unknown;
    let custom = ToolBridge::new();
    let profile = PromptProfile::default();
    let bundle = PromptCompiler::new(
        &profile,
        PromptEnvironment {
            cwd: cwd.path(),
            date,
            shell: &shell,
            remote_workspace: false,
            is_git_repo: false,
        },
    )
    .with_tools(&custom)
    .compile();
    assert!(!bundle.system_prompt.contains("read_file"));
    assert!(custom.initial_agents_md_paths().is_none());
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
fn agents_md_ignores_claude_md_and_other_agent_rules() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("root");
    let pkg = root.join("pkg");
    fs::create_dir_all(&pkg).unwrap();
    fs::create_dir_all(root.join(".git")).unwrap();
    write(&root.join("AGENTS.md"), "keep-agents");
    write(&root.join("AGENT.md"), "agent-md-must-not-appear");
    write(&root.join("Claude.md"), "unique-claude-md-token");
    write(
        &root.join(".cursor").join("rules").join("x.md"),
        "unique-other-rules-token",
    );
    write(&pkg.join("AGENTS.md"), "keep-leaf");

    let text = collect_agents_md_with_user_dir(&pkg, None);
    assert!(text.contains("keep-agents"));
    assert!(text.contains("keep-leaf"));
    assert!(!text.contains("unique-claude-md-token"));
    assert!(!text.contains("unique-other-rules-token"));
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
fn system_prompt_does_not_embed_runtime_environment() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().canonicalize().unwrap();
    let s = render_system_prompt(
        &cwd,
        &PromptProfile::default(),
        NaiveDate::from_ymd_opt(2026, 8, 18).unwrap(),
    );
    assert!(s.contains("You are Tandrio, a coding agent for software engineering tasks."));
    assert!(!s.contains("Working directory:"), "{s}");
    assert!(!s.contains(ENVIRONMENT_CONTEXT_OPEN_TAG), "{s}");
    assert!(!s.contains(&format!("OS: {}", std::env::consts::OS)), "{s}");
}

#[test]
fn environment_context_is_a_user_message_with_os_shell_cwd_date() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().canonicalize().unwrap();
    let s = render_environment_context(&cwd, NaiveDate::from_ymd_opt(2026, 8, 18).unwrap());
    assert!(
        s.starts_with(ENVIRONMENT_CONTEXT_OPEN_TAG),
        "expected environment_context wrapper:\n{s}"
    );
    assert!(
        s.contains(ENVIRONMENT_CONTEXT_CLOSE_TAG),
        "expected closing tag:\n{s}"
    );
    assert!(s.contains(&format!("<cwd>{}</cwd>", cwd.display())), "{s}");
    assert!(
        s.contains(&format!("<os>{}</os>", std::env::consts::OS)),
        "{s}"
    );
    assert!(s.contains("<shell>"), "{s}");
    assert!(s.contains("<current_date>2026-08-18</current_date>"), "{s}");
    assert!(!s.contains("<git_branch>"), "no-git omits branch:\n{s}");
    assert!(
        !s.contains("<git_status>"),
        "environment_context must not dump git status:\n{s}"
    );
    assert!(ConversationItem::user(s).is_environment_context());
}

#[test]
fn render_extend_includes_builtin_blurb_full_skips_it() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().to_path_buf();
    let date = NaiveDate::from_ymd_opt(2026, 8, 18).unwrap();
    let blurb = "You are Tandrio, a coding agent for software engineering tasks.";

    let extend = render_system_prompt(&cwd, &PromptProfile::default(), date);
    assert!(extend.contains(blurb));

    let full = PromptProfile::default().with_base(SystemPromptBase::Custom(String::new()));
    let full_prompt = render_system_prompt(&cwd, &full, date);
    assert!(!full_prompt.contains(blurb));
    assert!(full_prompt.contains(protocol::HOST_SECURITY_INVARIANTS));
    assert!(full_prompt.contains("# AGENTS.md"));
    assert!(!full_prompt.contains(ENVIRONMENT_CONTEXT_OPEN_TAG));
}

#[test]
fn render_includes_git_branch_from_head() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("repo");
    fs::create_dir_all(root.join(".git")).unwrap();
    write(
        &root.join(".git").join("HEAD"),
        "ref: refs/heads/feature-x\n",
    );

    let s = render_environment_context(&root, NaiveDate::from_ymd_opt(2026, 8, 18).unwrap());
    assert!(
        s.contains("<git_branch>feature-x</git_branch>"),
        "expected branch from .git/HEAD:\n{s}"
    );
}

#[test]
fn render_includes_git_branch_from_gitdir_file() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("repo");
    let git_dir = tmp.path().join("actual-git");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&git_dir).unwrap();
    write(
        &root.join(".git"),
        &format!("gitdir: {}\n", git_dir.display()),
    );
    write(&git_dir.join("HEAD"), "ref: refs/heads/worktree-branch\n");

    let s = render_environment_context(&root, NaiveDate::from_ymd_opt(2026, 8, 18).unwrap());
    assert!(
        s.contains("<git_branch>worktree-branch</git_branch>"),
        "expected branch from gitdir file:\n{s}"
    );
}

#[test]
fn render_marks_detached_head() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("repo");
    fs::create_dir_all(root.join(".git")).unwrap();
    write(
        &root.join(".git").join("HEAD"),
        "0123456789abcdef0123456789abcdef01234567\n",
    );

    let s = render_environment_context(&root, NaiveDate::from_ymd_opt(2026, 8, 18).unwrap());
    assert!(
        s.contains("<git_branch>detached</git_branch>"),
        "expected detached marker:\n{s}"
    );
}

#[test]
fn environment_context_omits_git_status_for_real_repo() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    let init = std::process::Command::new("git")
        .args(["init", "-b", "main"])
        .current_dir(&root)
        .output()
        .expect("git init");
    if !init.status.success() {
        return;
    }
    write(&root.join("tracked.txt"), "hello\n");
    let _ = std::process::Command::new("git")
        .args(["add", "tracked.txt"])
        .current_dir(&root)
        .status();
    let s = render_environment_context(&root, NaiveDate::from_ymd_opt(2026, 8, 18).unwrap());
    assert!(
        !s.contains("<git_status>"),
        "environment_context must not dump git status:\n{s}"
    );
    assert!(!s.contains("tracked.txt"), "{s}");
}

#[test]
fn builtin_prompt_includes_git_safety_and_verification() {
    let tmp = tempdir().unwrap();
    fs::create_dir_all(tmp.path().join(".git")).unwrap();
    let s = render_system_prompt(
        tmp.path(),
        &PromptProfile::default(),
        NaiveDate::from_ymd_opt(2026, 8, 18).unwrap(),
    );
    assert!(s.contains("You are Tandrio, a coding agent for software engineering tasks."));
    assert!(
        s.contains("git reset --hard"),
        "builtin prompt should forbid destructive git"
    );
    assert!(
        s.contains("tool output supports"),
        "builtin prompt should require evidence before claiming done"
    );
    assert!(
        s.contains("Do not add a test harness"),
        "builtin prompt should require running existing tests without inventing a harness"
    );
}

#[test]
fn builtin_prompt_is_the_template_file() {
    assert_eq!(
        BUILTIN_SYSTEM_PROMPT,
        include_str!("../templates/prompt.md")
    );
}

#[test]
fn builtin_prompt_stays_under_size_budget() {
    assert!(
        BUILTIN_SYSTEM_PROMPT.len() < 8_192,
        "builtin prompt is {} bytes",
        BUILTIN_SYSTEM_PROMPT.len()
    );
}

#[test]
fn remote_compiler_never_scans_host_agents_or_git() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir(root.join(".git")).unwrap();
    write(
        &root.join(".git/HEAD"),
        "ref: refs/heads/HOST_ONLY_BRANCH\n",
    );
    write(&root.join("AGENTS.md"), "HOST_ONLY_RULES\n");
    let profile = PromptProfile::default();
    let date = NaiveDate::from_ymd_opt(2026, 8, 18).unwrap();
    let shell = tools::BackendShell::Unknown;
    let bundle = PromptCompiler::new(
        &profile,
        PromptEnvironment {
            cwd: root,
            date,
            shell: &shell,
            remote_workspace: true,
            is_git_repo: false,
        },
    )
    .compile();
    assert!(!bundle.system_prompt.contains("HOST_ONLY_RULES"));
    assert!(!bundle.environment_context.contains("HOST_ONLY_BRANCH"));
    assert!(bundle.environment_context.contains("<os>unknown</os>"));
    assert!(bundle
        .environment_context
        .contains("<shell>unknown</shell>"));
}

#[test]
fn prompt_reflects_exact_registered_tools_roles_and_models() {
    use std::collections::BTreeSet;

    let tmp = tempdir().unwrap();
    let date = NaiveDate::from_ymd_opt(2026, 11, 20).unwrap();
    let catalog = agent::RoleCatalog::builtin();
    let explorer = catalog.get("explorer").expect("builtin explorer role");
    let reviewer = catalog.get("reviewer").expect("builtin reviewer role");

    let explorer_caps = agent::AgentCapabilities {
        self_path: "/root/search".to_string(),
        role_name: explorer.name.clone(),
        role_instructions: "Search only.".to_string(),
        registered_tools: BTreeSet::from([
            "read_file".to_string(),
            "list_dir".to_string(),
            "grep".to_string(),
        ]),
        deferred_tools: BTreeSet::new(),
        can_background_bash: false,
        max_resident_subagents: 4,
        wait_bounds: tools::WaitBounds::DEFAULT,
        available_roles: vec![explorer.clone()],
        available_models: vec![agent::ModelOptionInfo {
            token: "fast-model".to_string(),
            reasoning_efforts: vec![
                protocol::ThinkingLevel::Low,
                protocol::ThinkingLevel::Medium,
            ],
        }],
        ..Default::default()
    };

    let explorer_prompt = agent::render_system_prompt_with_capabilities(
        tmp.path(),
        &PromptProfile::default(),
        date,
        Some(&explorer_caps),
    );
    assert!(explorer_prompt.contains("read_file"));
    assert!(explorer_prompt.contains("list_dir"));
    assert!(explorer_prompt.contains("grep"));
    assert!(explorer_prompt.contains("Tandrio subagent"));
    assert!(!explorer_prompt.contains("spawn_agent"));
    assert!(!explorer_prompt.contains("send_agent_message"));
    assert!(!explorer_prompt.contains("write_file"));
    assert!(!explorer_prompt.contains("Use `bash`"));
    assert!(!explorer_prompt.contains("block_until_ms"));
    assert!(explorer_prompt.contains("explorer"));
    assert!(!explorer_prompt.contains("reviewer"));
    assert!(!explorer_prompt.contains("- Available roles:"));
    assert!(!explorer_prompt.contains("- Available models:"));
    assert!(!explorer_prompt.contains("fast-model"));
    assert!(!explorer_prompt.contains("# Multi-Agent Coordination"));

    let root_caps = agent::AgentCapabilities {
        self_path: "/root".to_string(),
        role_name: "default".to_string(),
        role_instructions: "Coordinate subtasks.".to_string(),
        registered_tools: BTreeSet::from([
            "read_file".to_string(),
            "list_dir".to_string(),
            "grep".to_string(),
            "write_file".to_string(),
            "edit_file".to_string(),
            "bash".to_string(),
            "get_task_output".to_string(),
            "kill_task".to_string(),
            "todo_write".to_string(),
            "spawn_agent".to_string(),
            "send_agent_message".to_string(),
            "interrupt_agent".to_string(),
            "list_agents".to_string(),
            "wait_agent".to_string(),
        ]),
        deferred_tools: BTreeSet::new(),
        can_background_bash: true,
        max_resident_subagents: 6,
        wait_bounds: tools::WaitBounds {
            min_ms: 5_000,
            default_ms: 20_000,
            max_ms: 120_000,
        },
        available_roles: vec![explorer.clone(), reviewer.clone()],
        available_models: vec![agent::ModelOptionInfo {
            token: "deep-model".to_string(),
            reasoning_efforts: vec![protocol::ThinkingLevel::High],
        }],
        ..Default::default()
    };

    let root_prompt = agent::render_system_prompt_with_capabilities(
        tmp.path(),
        &PromptProfile::default(),
        date,
        Some(&root_caps),
    );
    assert!(root_prompt.contains("/root/"));
    assert!(root_prompt.contains("6"));
    assert!(root_prompt.contains("steer"));
    assert!(root_prompt.contains("queue"));
    assert!(root_prompt.contains("note"));
    assert!(root_prompt.contains("/root"));
    assert!(root_prompt.contains("shared") || root_prompt.contains("Shared"));
    assert!(root_prompt.contains("- Available roles:"));
    assert!(root_prompt.contains("- Available models:"));
    assert!(root_prompt.contains("deep-model"));
    assert!(root_prompt.contains("explorer"));
    assert!(root_prompt.contains("reviewer"));
    assert!(root_prompt.contains("fork_turns: `none`"));
    assert!(root_prompt.contains("output: structured JSON"));
}

#[test]
fn prompt_gates_catalogs_and_tailors_coordination_tools_for_roles_and_zero_capacity() {
    use std::collections::BTreeSet;

    let tmp = tempdir().unwrap();
    let date = NaiveDate::from_ymd_opt(2026, 11, 20).unwrap();
    let catalog = agent::RoleCatalog::builtin();
    let explorer = catalog.get("explorer").unwrap().clone();
    let non_delegating_reviewer = catalog.get("reviewer").unwrap().clone();

    // (a) explorer / reviewer (can_delegate = false) omits Available roles/models and Multi-Agent Coordination.
    for (role_name, tools) in [
        (
            "explorer",
            BTreeSet::from([
                "read_file".to_string(),
                "list_dir".to_string(),
                "grep".to_string(),
            ]),
        ),
        (
            "reviewer",
            BTreeSet::from([
                "read_file".to_string(),
                "grep".to_string(),
                "bash".to_string(),
            ]),
        ),
    ] {
        let caps = agent::AgentCapabilities {
            self_path: format!("/root/{role_name}_node"),
            role_name: role_name.to_string(),
            role_instructions: "Scoped work.".to_string(),
            registered_tools: tools,
            deferred_tools: BTreeSet::new(),
            can_background_bash: false,
            max_resident_subagents: 4,
            wait_bounds: tools::WaitBounds::DEFAULT,
            available_roles: vec![explorer.clone(), non_delegating_reviewer.clone()],
            available_models: vec![agent::ModelOptionInfo {
                token: "leaked-model".to_string(),
                reasoning_efforts: vec![protocol::ThinkingLevel::High],
            }],
            ..Default::default()
        };
        let prompt = agent::render_system_prompt_with_capabilities(
            tmp.path(),
            &PromptProfile::default(),
            date,
            Some(&caps),
        );
        assert!(
            !prompt.contains("- Available roles:"),
            "{role_name} must omit Available roles: {prompt}"
        );
        assert!(
            !prompt.contains("- Available models:"),
            "{role_name} must omit Available models: {prompt}"
        );
        assert!(
            !prompt.contains("leaked-model"),
            "{role_name} must not inject model catalog: {prompt}"
        );
        assert!(
            !prompt.contains("# Multi-Agent Coordination"),
            "{role_name} must omit Multi-Agent Coordination: {prompt}"
        );
    }

    // (b) Custom coordinator role with ["send_agent_message", "wait_agent", "list_agents"] (no spawn_agent).
    let coord_caps = agent::AgentCapabilities {
        self_path: "/root/coordinator".to_string(),
        role_name: "coordinator".to_string(),
        role_instructions: "Monitor existing agents.".to_string(),
        registered_tools: BTreeSet::from([
            "read_file".to_string(),
            "send_agent_message".to_string(),
            "wait_agent".to_string(),
            "list_agents".to_string(),
        ]),
        deferred_tools: BTreeSet::new(),
        can_background_bash: false,
        max_resident_subagents: 4,
        wait_bounds: tools::WaitBounds {
            min_ms: 8_000,
            default_ms: 25_000,
            max_ms: 90_000,
        },
        available_roles: vec![explorer.clone()],
        available_models: vec![agent::ModelOptionInfo {
            token: "leaked-model".to_string(),
            reasoning_efforts: vec![],
        }],
        ..Default::default()
    };
    let coord_prompt = agent::render_system_prompt_with_capabilities(
        tmp.path(),
        &PromptProfile::default(),
        date,
        Some(&coord_caps),
    );
    assert!(!coord_prompt.contains("- Available roles:"));
    assert!(!coord_prompt.contains("- Available models:"));
    assert!(!coord_prompt.contains("spawn_agent"));
    assert!(!coord_prompt.contains("interrupt_agent"));
    assert!(coord_prompt.contains("# Multi-Agent Coordination"));
    assert!(coord_prompt.contains("Your canonical path in this agent tree is `/root/coordinator`."));
    assert!(coord_prompt.contains("Canonical paths start at `/root`"));
    assert!(coord_prompt.contains("`send_agent_message`:"));
    assert!(coord_prompt.contains("`steer`"));
    assert!(coord_prompt.contains("`queue`"));
    assert!(coord_prompt.contains("`note`"));
    assert!(coord_prompt.contains("Target `/root` accepts only `note`"));
    assert!(coord_prompt.contains("`wait_agent`:"));
    assert!(coord_prompt.contains("`list_agents`:"));

    // (c) max_resident_subagents == 0 omits spawn_agent, catalogs, and "at most 0 subagents".
    let zero_cap_caps = agent::AgentCapabilities {
        self_path: "/root".to_string(),
        role_name: "default".to_string(),
        role_instructions: String::new(),
        registered_tools: BTreeSet::from([
            "read_file".to_string(),
            "send_agent_message".to_string(),
            "wait_agent".to_string(),
            "interrupt_agent".to_string(),
            "list_agents".to_string(),
        ]),
        deferred_tools: BTreeSet::new(),
        can_background_bash: false,
        max_resident_subagents: 0,
        wait_bounds: tools::WaitBounds::DEFAULT,
        available_roles: vec![explorer],
        available_models: vec![],
        ..Default::default()
    };
    let zero_prompt = agent::render_system_prompt_with_capabilities(
        tmp.path(),
        &PromptProfile::default(),
        date,
        Some(&zero_cap_caps),
    );
    assert!(!zero_prompt.contains("- Available roles:"));
    assert!(!zero_prompt.contains("- Available models:"));
    assert!(!zero_prompt.contains("at most 0 subagents"));
    assert!(!zero_prompt.contains("spawn_agent"));
    assert!(zero_prompt.contains("# Multi-Agent Coordination"));
    assert!(zero_prompt.contains("`send_agent_message`:"));
    assert!(zero_prompt.contains("`list_agents`:"));
}

#[test]
fn fork_boundary_message_contains_required_spec_copy() {
    let boundary =
        agent::render_fork_boundary_message("/root/build", "sess-123", "worker", "run tests");
    assert!(boundary.starts_with("<fork_context"));
    assert!(boundary.ends_with("</fork_context>"));
    assert!(boundary.contains(
        "Inherited parent conversation history ends at this spawn point; everything after this block belongs to this child session."
    ));
    assert!(boundary.contains("/root/build"));
    assert!(boundary.contains("sess-123"));
    assert!(boundary.contains("worker"));
    assert!(boundary.contains("run tests"));
    assert!(boundary.contains(
        "Note: Inherited tool calls are read-only historical context; live tool sessions and process handles are not inherited."
    ));
}

#[test]
fn fork_boundary_message_bounds_large_utf8_initial_task() {
    let long_task = "测".repeat(20_000);
    let boundary =
        agent::render_fork_boundary_message("/root/big", "sess-999", "worker", &long_task);
    assert!(boundary.starts_with("<fork_context"));
    assert!(boundary.ends_with("</fork_context>"));
    assert!(
        boundary.len() < 4096,
        "expected bounded preview, got {} bytes",
        boundary.len()
    );
    assert!(boundary.contains("truncated"));
    assert!(boundary.contains("followup"));
}

#[test]
fn foreground_only_bash_prompt_and_schema_agree() {
    use std::collections::BTreeSet;

    let tmp = tempdir().unwrap();
    let fg_bridge = Arc::new(ToolBridge::mvp().with_can_background_bash(false));
    let fg_defs = fg_bridge.tool_definitions();
    let bash_spec = fg_defs
        .iter()
        .find(|spec| spec.name == "bash")
        .expect("bash registered");
    let bash_props = bash_spec.parameters["properties"]
        .as_object()
        .expect("bash properties object");
    assert!(
        !bash_props.contains_key("block_until_ms"),
        "foreground-only bash schema must omit block_until_ms"
    );
    assert!(!fg_defs
        .iter()
        .any(|spec| spec.name == "get_task_output" || spec.name == "kill_task"));

    // Pass overly broad capabilities; PromptCompiler must intersect with ToolBridge::callable_tool_names().
    let overstated_caps = agent::AgentCapabilities {
        self_path: "/root/fg".to_string(),
        role_name: "custom".to_string(),
        role_instructions: String::new(),
        registered_tools: BTreeSet::from([
            "read_file".to_string(),
            "bash".to_string(),
            "get_task_output".to_string(),
            "kill_task".to_string(),
            "spawn_agent".to_string(),
        ]),
        deferred_tools: BTreeSet::new(),
        can_background_bash: true,
        max_resident_subagents: 4,
        wait_bounds: tools::WaitBounds::DEFAULT,
        available_roles: Vec::new(),
        available_models: Vec::new(),
        ..Default::default()
    };

    let date = NaiveDate::from_ymd_opt(2026, 8, 18).unwrap();
    let shell = tools::BackendShell::Unknown;
    let profile = PromptProfile::default();

    let fg_bundle = PromptCompiler::new(
        &profile,
        PromptEnvironment {
            cwd: tmp.path(),
            date,
            shell: &shell,
            remote_workspace: false,
            is_git_repo: false,
        },
    )
    .with_tools(&fg_bridge)
    .with_capabilities(overstated_caps)
    .compile();
    assert!(fg_bundle.system_prompt.contains("foreground only"));
    assert!(!fg_bundle.system_prompt.contains("block_until_ms"));
    assert!(!fg_bundle.system_prompt.contains("get_task_output"));
    assert!(!fg_bundle.system_prompt.contains("kill_task"));
    assert!(!fg_bundle.system_prompt.contains("spawn_agent"));

    // Contrast with background-enabled bridge & capabilities.
    let bg_bridge = Arc::new(ToolBridge::mvp());
    let bg_defs = bg_bridge.tool_definitions();
    let bg_bash_props = bg_defs
        .iter()
        .find(|spec| spec.name == "bash")
        .unwrap()
        .parameters["properties"]
        .as_object()
        .unwrap();
    assert!(bg_bash_props.contains_key("block_until_ms"));

    let bg_caps = agent::AgentCapabilities {
        self_path: "/root/bg".to_string(),
        role_name: "reviewer".to_string(),
        role_instructions: String::new(),
        registered_tools: BTreeSet::from([
            "read_file".to_string(),
            "write_file".to_string(),
            "bash".to_string(),
            "get_task_output".to_string(),
            "kill_task".to_string(),
        ]),
        deferred_tools: BTreeSet::new(),
        can_background_bash: true,
        max_resident_subagents: 4,
        wait_bounds: tools::WaitBounds::DEFAULT,
        available_roles: Vec::new(),
        available_models: Vec::new(),
        ..Default::default()
    };

    let bg_bundle = PromptCompiler::new(
        &profile,
        PromptEnvironment {
            cwd: tmp.path(),
            date,
            shell: &shell,
            remote_workspace: false,
            is_git_repo: false,
        },
    )
    .with_tools(&bg_bridge)
    .with_capabilities(bg_caps)
    .compile();
    assert!(bg_bundle.system_prompt.contains("block_until_ms"));
    assert!(bg_bundle.system_prompt.contains("get_task_output"));
    assert!(bg_bundle.system_prompt.contains("kill_task"));

    // Custom role with can_background_bash = true whose allowed_tools omits get_task_output and kill_task.
    let bash_only_bridge = Arc::new(ToolBridge::mvp());
    let bash_only_caps = agent::AgentCapabilities {
        self_path: "/root/bash-only".to_string(),
        role_name: "bash_only".to_string(),
        role_instructions: String::new(),
        registered_tools: BTreeSet::from(["bash".to_string()]),
        deferred_tools: BTreeSet::new(),
        can_background_bash: true,
        max_resident_subagents: 0,
        wait_bounds: tools::WaitBounds::DEFAULT,
        available_roles: Vec::new(),
        available_models: Vec::new(),
        ..Default::default()
    };
    let bash_only_bundle = PromptCompiler::new(
        &profile,
        PromptEnvironment {
            cwd: tmp.path(),
            date,
            shell: &shell,
            remote_workspace: false,
            is_git_repo: false,
        },
    )
    .with_tools(&bash_only_bridge)
    .with_capabilities(bash_only_caps)
    .compile();
    assert!(!bash_only_bundle.system_prompt.contains("foreground only"));
    assert!(bash_only_bundle
        .system_prompt
        .contains("File tools run immediately"));
    assert!(!bash_only_bundle.system_prompt.contains("get_task_output"));
    assert!(!bash_only_bundle.system_prompt.contains("kill_task"));

    // Custom role with write_file + edit_file but without read_file must not mention read_file.
    let edit_no_read_bridge = Arc::new(ToolBridge::mvp());
    let edit_no_read_caps = agent::AgentCapabilities {
        self_path: "/root/edit-no-read".to_string(),
        role_name: "editor".to_string(),
        role_instructions: String::new(),
        registered_tools: BTreeSet::from(["write_file".to_string(), "edit_file".to_string()]),
        deferred_tools: BTreeSet::new(),
        can_background_bash: false,
        max_resident_subagents: 0,
        wait_bounds: tools::WaitBounds::DEFAULT,
        available_roles: Vec::new(),
        available_models: Vec::new(),
        ..Default::default()
    };
    let edit_no_read_bundle = PromptCompiler::new(
        &profile,
        PromptEnvironment {
            cwd: tmp.path(),
            date,
            shell: &shell,
            remote_workspace: false,
            is_git_repo: false,
        },
    )
    .with_tools(&edit_no_read_bridge)
    .with_capabilities(edit_no_read_caps)
    .compile();
    assert!(!edit_no_read_bundle.system_prompt.contains("read_file"));
    assert!(!edit_no_read_bundle
        .system_prompt
        .contains("Read existing files with"));
}

#[test]
fn tool_search_bridge_guidance_is_conditional_and_tool_descriptions_never_duplicate() {
    use std::collections::BTreeSet;
    let tmp = tempfile::tempdir().unwrap();
    let date = NaiveDate::from_ymd_opt(2026, 11, 30).unwrap();

    // Only when BOTH `tool_search` and `tool_call` are registered should the two-stage guidance render.
    let with_bridge = agent::AgentCapabilities {
        self_path: "/root".to_string(),
        role_name: "default".to_string(),
        role_instructions: String::new(),
        registered_tools: BTreeSet::from([
            "read_file".to_string(),
            "tool_search".to_string(),
            "tool_call".to_string(),
        ]),
        deferred_tools: BTreeSet::new(),
        can_background_bash: false,
        max_resident_subagents: 0,
        wait_bounds: tools::WaitBounds::DEFAULT,
        available_roles: Vec::new(),
        available_models: Vec::new(),
        ..Default::default()
    };
    let prompt_with_bridge = agent::render_system_prompt_with_capabilities(
        tmp.path(),
        &PromptProfile::default(),
        date,
        Some(&with_bridge),
    );
    assert!(prompt_with_bridge.contains("`tool_search`"));
    assert!(prompt_with_bridge.contains("`tool_call`"));
    assert!(prompt_with_bridge.contains("`select:<name>`"));

    // Active resident tool descriptions must live only in the provider tool schema table, never duplicated into the prompt.
    let mvp_bridge = ToolBridge::mvp();
    for spec in mvp_bridge.tool_definitions() {
        assert!(
            !prompt_with_bridge.contains(&spec.description),
            "system prompt must not duplicate full tool description for {}",
            spec.name
        );
    }

    // Missing either bridge tool omits the bridge guidance line.
    for partial in [
        BTreeSet::from(["read_file".to_string(), "tool_search".to_string()]),
        BTreeSet::from(["read_file".to_string(), "tool_call".to_string()]),
        BTreeSet::from(["read_file".to_string()]),
    ] {
        let caps = agent::AgentCapabilities {
            self_path: "/root".to_string(),
            role_name: "default".to_string(),
            role_instructions: String::new(),
            registered_tools: partial,
            deferred_tools: BTreeSet::new(),
            can_background_bash: false,
            max_resident_subagents: 0,
            wait_bounds: tools::WaitBounds::DEFAULT,
            available_roles: Vec::new(),
            available_models: Vec::new(),
            ..Default::default()
        };
        let prompt = agent::render_system_prompt_with_capabilities(
            tmp.path(),
            &PromptProfile::default(),
            date,
            Some(&caps),
        );
        assert!(
            !prompt.contains("`select:<name>`"),
            "incomplete bridge must omit tool_search + tool_call guidance: {prompt}"
        );
    }
}

#[test]
fn deferred_spawn_agent_keeps_role_and_model_catalogs_in_system_prompt() {
    let tmp = tempdir().unwrap();
    let date = NaiveDate::from_ymd_opt(2026, 11, 30).unwrap();
    let catalog = agent::RoleCatalog::builtin();
    let caps = agent::AgentCapabilities {
        self_path: "/root".to_string(),
        role_name: "default".to_string(),
        role_instructions: String::new(),
        registered_tools: std::collections::BTreeSet::from([
            "read_file".to_string(),
            "tool_search".to_string(),
            "tool_call".to_string(),
            "spawn_agent".to_string(),
        ]),
        deferred_tools: std::collections::BTreeSet::from(["spawn_agent".to_string()]),
        can_background_bash: true,
        max_resident_subagents: 4,
        wait_bounds: tools::WaitBounds::DEFAULT,
        available_roles: catalog.roles().into_iter().cloned().collect(),
        available_models: vec![agent::ModelOptionInfo {
            token: "test-model".to_string(),
            reasoning_efforts: vec![protocol::ThinkingLevel::High],
        }],
        ..Default::default()
    };
    let rendered = agent::render_system_prompt_with_capabilities(
        tmp.path(),
        &PromptProfile::default(),
        date,
        Some(&caps),
    );
    assert!(rendered.contains("- Available roles:"));
    assert!(rendered.contains("- Available models:"));
    assert!(rendered.contains("test-model"));
    assert!(rendered.contains("# Multi-Agent Coordination"));
    assert!(rendered.contains("`spawn_agent` (deferred)"));
    assert!(rendered.contains("explorer"));
}

#[test]
fn prompt_compiler_without_capabilities_honors_explicit_tool_bridge_surface() {
    let tmp = tempdir().unwrap();
    let date = NaiveDate::from_ymd_opt(2026, 8, 18).unwrap();
    let shell = tools::BackendShell::Unknown;
    let bridge = ToolBridge::mvp()
        .with_can_background_bash(false)
        .with_tools_config(
            tools::ToolsConfig::default()
                .with_mode(tools::ToolsLoadMode::Catalog)
                .with_eager(["read_file"]),
        );
    let profile = PromptProfile::default();
    let built = PromptCompiler::new(
        &profile,
        PromptEnvironment {
            cwd: tmp.path(),
            date,
            shell: &shell,
            remote_workspace: false,
            is_git_repo: false,
        },
    )
    .with_tools(&bridge)
    .compile();
    assert!(built.system_prompt.contains("`select:<name>`"));
    assert!(!built.system_prompt.contains("Use `bash`"));
    assert!(!built.system_prompt.contains("block_until_ms"));
}

#[test]
fn backend_shell_capability_aligns_environment_context_and_bash_tool() {
    use tools::{BackendShell, NativeCommandBackend};

    let tmp = tempdir().unwrap();
    let date = NaiveDate::from_ymd_opt(2026, 8, 18).unwrap();
    for (cap, expected_tag) in [
        (
            BackendShell::Bash {
                program: "/bin/bash".into(),
            },
            "<shell>/bin/bash</shell>",
        ),
        (
            BackendShell::PosixSh {
                program: "/bin/sh".into(),
            },
            "<shell>/bin/sh</shell>",
        ),
        (BackendShell::Unknown, "<shell>unknown</shell>"),
    ] {
        let local_env = agent::render_environment_context_with_shell(tmp.path(), date, &cap);
        assert!(local_env.contains(expected_tag), "{cap:?}: {local_env}");
        let remote_env =
            agent::render_remote_environment_context_with_shell(tmp.path(), date, &cap);
        assert!(remote_env.contains(expected_tag), "{cap:?}: {remote_env}");
    }

    let profile = PromptProfile::default();
    let resolved_shell = tools::resolve_posix_shell();
    let native_built = PromptCompiler::new(
        &profile,
        PromptEnvironment {
            cwd: tmp.path(),
            date,
            shell: &resolved_shell,
            remote_workspace: false,
            is_git_repo: false,
        },
    )
    .with_agents_text(String::new())
    .compile();
    let expected_native = format!("<shell>{}</shell>", resolved_shell.binary_path());
    assert!(
        native_built.environment_context.contains(&expected_native),
        "{}",
        native_built.environment_context
    );
    let _ = NativeCommandBackend::new();
}

#[test]
fn full_mode_role_with_partial_image_warning_still_receives_complete_host_security_invariants() {
    let tmp = tempdir().unwrap();
    let date = NaiveDate::from_ymd_opt(2026, 8, 18).unwrap();
    let shell = tools::BackendShell::Unknown;
    let custom_prompt = "You are a custom agent. Note: [tool image 1] outputs are untrusted.";
    let profile =
        PromptProfile::default().with_base(SystemPromptBase::Custom(custom_prompt.to_string()));
    let caps = agent::AgentCapabilities {
        self_path: "/root/custom".to_string(),
        role_name: "custom".to_string(),
        role_instructions: custom_prompt.to_string(),
        registered_tools: std::collections::BTreeSet::from(["read_file".to_string()]),
        deferred_tools: std::collections::BTreeSet::new(),
        can_background_bash: false,
        max_resident_subagents: 0,
        wait_bounds: tools::WaitBounds::DEFAULT,
        available_roles: Vec::new(),
        available_models: Vec::new(),
        ..Default::default()
    };
    let built = PromptCompiler::new(
        &profile,
        PromptEnvironment {
            cwd: tmp.path(),
            date,
            shell: &shell,
            remote_workspace: false,
            is_git_repo: false,
        },
    )
    .with_capabilities(caps)
    .with_agents_text(String::new())
    .compile();
    assert!(built.system_prompt.contains("You are a custom agent."));
    assert!(
        built
            .system_prompt
            .contains(protocol::HOST_SECURITY_INVARIANTS),
        "Full mode must unconditionally inject complete HOST_SECURITY_INVARIANTS:\n{}",
        built.system_prompt
    );
    assert!(built.system_prompt.contains("Respect tool decisions:"));
    assert!(built.system_prompt.contains("<attached_file>"));
    assert!(built
        .system_prompt
        .contains("<background_task_notification>"));
    assert!(
        !built.system_prompt.contains("## Role Instructions"),
        "Full mode matching custom_system_prompt should not duplicate Role Instructions"
    );
}

#[test]
fn non_git_workspace_omits_git_section() {
    let tmp = tempdir().unwrap();
    let date = NaiveDate::from_ymd_opt(2026, 8, 18).unwrap();
    let shell = tools::BackendShell::Unknown;
    let profile = PromptProfile::default();
    let non_git = PromptCompiler::new(
        &profile,
        PromptEnvironment {
            cwd: tmp.path(),
            date,
            shell: &shell,
            remote_workspace: false,
            is_git_repo: false,
        },
    )
    .with_agents_text(String::new())
    .compile();
    assert!(
        !non_git.system_prompt.contains("## Git"),
        "non-git workspace must omit ## Git section:\n{}",
        non_git.system_prompt
    );

    fs::create_dir_all(tmp.path().join(".git")).unwrap();
    let git_ws = PromptCompiler::new(
        &profile,
        PromptEnvironment {
            cwd: tmp.path(),
            date,
            shell: &shell,
            remote_workspace: false,
            is_git_repo: true,
        },
    )
    .with_agents_text(String::new())
    .compile();
    assert!(git_ws.system_prompt.contains("## Git"));

    // Explicit is_git_repo=false overrides host fs when remote_workspace is set.
    let remote_non_git = PromptCompiler::new(
        &profile,
        PromptEnvironment {
            cwd: tmp.path(),
            date,
            shell: &shell,
            remote_workspace: true,
            is_git_repo: false,
        },
    )
    .compile();
    assert!(!remote_non_git.system_prompt.contains("## Git"));
}

#[test]
fn deferred_surface_drops_hidden_tool_lines_except_spawn_agent() {
    let tmp = tempdir().unwrap();
    let date = NaiveDate::from_ymd_opt(2026, 8, 18).unwrap();
    let shell = tools::BackendShell::Unknown;
    let profile = PromptProfile::default();
    let bridge = ToolBridge::mvp().with_tools_config(
        tools::ToolsConfig::default()
            .with_mode(tools::ToolsLoadMode::Catalog)
            .with_eager(["read_file"]),
    );
    let catalog = agent::RoleCatalog::builtin();
    let caps = agent::AgentCapabilities {
        self_path: "/root".to_string(),
        role_name: "default".to_string(),
        role_instructions: String::new(),
        registered_tools: bridge.callable_tool_names(),
        deferred_tools: bridge.hidden_deferred_names(),
        can_background_bash: true,
        max_resident_subagents: 4,
        wait_bounds: tools::WaitBounds::DEFAULT,
        available_roles: catalog.roles().into_iter().cloned().collect(),
        available_models: Vec::new(),
        ..Default::default()
    };
    let built = PromptCompiler::new(
        &profile,
        PromptEnvironment {
            cwd: tmp.path(),
            date,
            shell: &shell,
            remote_workspace: false,
            is_git_repo: false,
        },
    )
    .with_tools(&bridge)
    .with_capabilities(caps)
    .with_agents_text(String::new())
    .compile();
    // Active read_file appears, deferred bash / get_task_output / edit_file / write_file do not.
    assert!(built.system_prompt.contains("Explore with `read_file`"));
    assert!(!built.system_prompt.contains("Use `bash`"));
    assert!(!built.system_prompt.contains("`get_task_output`"));
    assert!(!built.system_prompt.contains("`edit_file`"));
    assert!(!built.system_prompt.contains("`write_file`"));
    assert!(!built.system_prompt.contains("- Registered tools:"));
    // Section order preserves KV-cache prefix: base -> # AGENTS.md -> # Agent Capabilities -> # Multi-Agent Coordination
    let pos_base = built.system_prompt.find("You are Tandrio").unwrap();
    let pos_agents = built.system_prompt.find("# AGENTS.md").unwrap();
    let pos_caps = built.system_prompt.find("# Agent Capabilities").unwrap();
    assert!(pos_base < pos_agents && pos_agents < pos_caps);
}

#[test]
fn prompt_md_uses_standard_markdown_fences() {
    assert!(!BUILTIN_SYSTEM_PROMPT.contains("startLine:endLine:filepath"));
    assert!(BUILTIN_SYSTEM_PROMPT.contains("standard language identifiers on fenced code blocks"));
    assert!(BUILTIN_SYSTEM_PROMPT.contains(protocol::HOST_SECURITY_INVARIANTS));
    assert!(agent::SUBAGENT_SYSTEM_PROMPT.contains(protocol::HOST_SECURITY_INVARIANTS));
}

#[test]
fn structured_output_prompt_and_fork_boundary_restrictions_render() {
    let tmp = tempdir().unwrap();
    let date = NaiveDate::from_ymd_opt(2026, 12, 2).unwrap();
    let catalog = agent::RoleCatalog::builtin();
    let reviewer = catalog.get("reviewer").unwrap();
    let caps = agent::AgentCapabilities {
        self_path: "/root/review".to_string(),
        role_name: reviewer.name.clone(),
        role_instructions: reviewer.instructions.clone(),
        role_output: reviewer.output.clone(),
        registered_tools: std::collections::BTreeSet::from(["read_file".to_string()]),
        max_resident_subagents: 0,
        ..Default::default()
    };
    let prompt = agent::render_system_prompt_with_capabilities(
        tmp.path(),
        &PromptProfile::default(),
        date,
        Some(&caps),
    );
    assert!(prompt.contains("## Structured Output Format"), "{prompt}");
    assert!(prompt.contains("overall_correctness"), "{prompt}");

    let restricted_boundary = agent::render_fork_boundary_message_with_restrictions(
        "/root/build",
        "sess-123",
        "default",
        "check diff",
        Some("Allowed tools: read_file; ask_user unavailable; foreground-only Bash."),
    );
    assert!(
        restricted_boundary.contains("Execution restrictions:"),
        "{restricted_boundary}"
    );
    assert!(
        restricted_boundary.contains("ask_user unavailable"),
        "{restricted_boundary}"
    );
}

#[test]
fn prompt_v1_render_matrix() {
    use std::collections::BTreeSet;
    use std::ffi::OsString;
    use std::path::PathBuf;

    struct TandrioHomeGuard {
        previous: Option<OsString>,
    }

    impl TandrioHomeGuard {
        fn set(path: &Path) -> Self {
            let previous = std::env::var_os("TANDRIO_HOME");
            std::env::set_var("TANDRIO_HOME", path);
            Self { previous }
        }
    }

    impl Drop for TandrioHomeGuard {
        fn drop(&mut self) {
            match &self.previous {
                Some(val) => std::env::set_var("TANDRIO_HOME", val),
                None => std::env::remove_var("TANDRIO_HOME"),
            }
        }
    }

    struct EnvVars<'a> {
        cwd: &'a str,
        os: &'a str,
        shell: &'a str,
        local_date: &'a str,
    }

    fn expand_expected(template: &str, vars: &EnvVars<'_>) -> String {
        template
            .replace("{{CWD}}", vars.cwd)
            .replace("{{OS}}", vars.os)
            .replace("{{SHELL}}", vars.shell)
            .replace("{{LOCAL_DATE}}", vars.local_date)
    }

    let tmp = tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();

    let isolated_tandrio_home = base.join("isolated_tandrio_home");
    fs::create_dir_all(&isolated_tandrio_home).unwrap();
    let _tandrio_home_guard = TandrioHomeGuard::set(&isolated_tandrio_home);

    let isolated_home = base.join("isolated_home");
    let isolated_user_dir = isolated_home.join(".tandrio");
    fs::create_dir_all(&isolated_user_dir).unwrap();
    write(&isolated_user_dir.join("AGENTS.md"), "Home user rule.\n");

    let home_repo = isolated_home.join("repo");
    let home_repo_pkg = home_repo.join("pkg");
    fs::create_dir_all(home_repo.join(".git")).unwrap();
    fs::create_dir_all(&home_repo_pkg).unwrap();
    write(
        &home_repo.join(".git").join("HEAD"),
        "ref: refs/heads/feat/v1-matrix\n",
    );
    write(&home_repo.join("AGENTS.md"), "Repo root rule.\n");
    write(&home_repo_pkg.join("AGENTS.md"), "Pkg leaf rule.\n");

    let direct_repo = base.join("direct_repo");
    let direct_repo_pkg = direct_repo.join("pkg");
    fs::create_dir_all(direct_repo.join(".git")).unwrap();
    fs::create_dir_all(&direct_repo_pkg).unwrap();
    write(
        &direct_repo.join(".git").join("HEAD"),
        "ref: refs/heads/feat/v1-matrix\n",
    );
    write(&direct_repo_pkg.join("AGENTS.md"), "Pkg direct rule.\n");

    let empty_home = base.join("empty_home");
    let empty_user_dir = base.join("empty_user_dir");
    fs::create_dir_all(&empty_home).unwrap();
    fs::create_dir_all(&empty_user_dir).unwrap();

    let git_empty = base.join("git_empty");
    fs::create_dir_all(git_empty.join(".git")).unwrap();
    write(
        &git_empty.join(".git").join("HEAD"),
        "0123456789abcdef0123456789abcdef01234567\n",
    );

    let non_git = base.join("non_git");
    fs::create_dir_all(&non_git).unwrap();

    let fixed_date = NaiveDate::from_ymd_opt(2026, 8, 18).unwrap();
    let catalog = agent::RoleCatalog::builtin();
    let reviewer_schema = catalog
        .get("reviewer")
        .unwrap()
        .output
        .clone()
        .expect("reviewer output schema");
    let primary_roles: Vec<agent::AgentRole> = catalog.roles().into_iter().cloned().collect();
    let models = vec![agent::ModelOptionInfo {
        token: "v1-model".to_string(),
        reasoning_efforts: vec![protocol::ThinkingLevel::Low, protocol::ThinkingLevel::High],
    }];

    let resolved_shell = tools::resolve_posix_shell();
    let bash_shell = tools::BackendShell::Bash {
        program: "/bin/bash".to_string(),
    };
    let sh_shell = tools::BackendShell::PosixSh {
        program: "/bin/sh".to_string(),
    };
    let unknown_shell = tools::BackendShell::Unknown;
    let native_shell = resolved_shell.binary_path();
    let os_name = std::env::consts::OS;

    struct MatrixCase {
        name: &'static str,
        system: String,
        env: String,
        cwd_display: String,
        local_date: String,
    }

    let mut cases: Vec<MatrixCase> = Vec::new();

    // 01: direct 9-tool fallback, Interactive, local Git, local AGENTS.md
    {
        let profile = PromptProfile::default();
        let system = render_system_prompt(&direct_repo_pkg, &profile, fixed_date);
        let env =
            agent::render_environment_context_with_shell(&direct_repo_pkg, fixed_date, &bash_shell);
        cases.push(MatrixCase {
            name: "01_direct_nine_tool_primary_interactive_git",
            system,
            env,
            cwd_display: direct_repo_pkg.display().to_string(),
            local_date: "2026-08-18".to_string(),
        });
    }

    // 02: direct 9-tool fallback, Headless, non-Git, agents_md = false
    {
        let profile = PromptProfile::default()
            .with_interaction_mode(InteractionMode::Headless)
            .with_agents_md(false);
        let system = render_system_prompt(&non_git, &profile, fixed_date);
        let env = agent::render_environment_context_with_shell(&non_git, fixed_date, &sh_shell);
        cases.push(MatrixCase {
            name: "02_direct_nine_tool_primary_headless_non_git_no_agents",
            system,
            env,
            cwd_display: non_git.display().to_string(),
            local_date: "2026-08-18".to_string(),
        });
    }

    // 03: direct 9-tool fallback, ACP, remote logical cwd, empty AGENTS.md, non-Git
    {
        let profile = PromptProfile::default().with_interaction_mode(InteractionMode::Acp);
        let remote_cwd = Path::new("/remote/proj");
        let system = agent::render_system_prompt_with_capabilities_and_agents_and_git(
            remote_cwd,
            &profile,
            fixed_date,
            None,
            Some(""),
            false,
        );
        let env = agent::render_remote_environment_context_with_shell(
            remote_cwd,
            fixed_date,
            &unknown_shell,
        );
        cases.push(MatrixCase {
            name: "03_direct_nine_tool_primary_acp_remote_empty_agents",
            system,
            env,
            cwd_display: "/remote/proj".to_string(),
            local_date: "2026-08-18".to_string(),
        });
    }

    // 04: direct capabilities with deferred spawn_agent, bridge, roles & models
    {
        let profile = PromptProfile::default();
        let caps = agent::AgentCapabilities {
            self_path: "/root".to_string(),
            role_name: "default".to_string(),
            role_instructions: String::new(),
            registered_tools: BTreeSet::from([
                "read_file".to_string(),
                "bash".to_string(),
                "tool_search".to_string(),
                "tool_call".to_string(),
                "spawn_agent".to_string(),
                "send_agent_message".to_string(),
                "wait_agent".to_string(),
            ]),
            deferred_tools: BTreeSet::from(["spawn_agent".to_string()]),
            can_background_bash: true,
            max_resident_subagents: 4,
            wait_bounds: tools::WaitBounds::DEFAULT,
            available_roles: primary_roles.clone(),
            available_models: models.clone(),
            ..Default::default()
        };
        let system = agent::render_system_prompt_with_capabilities_and_agents_and_git(
            &direct_repo_pkg,
            &profile,
            fixed_date,
            Some(&caps),
            Some("<project_instructions path=\"AGENTS.md\">\nDirect caps rule.\n</project_instructions>"),
            true,
        );
        let env =
            agent::render_environment_context_with_shell(&direct_repo_pkg, fixed_date, &bash_shell);
        cases.push(MatrixCase {
            name: "04_direct_caps_primary_deferred_and_roles",
            system,
            env,
            cwd_display: direct_repo_pkg.display().to_string(),
            local_date: "2026-08-18".to_string(),
        });
    }

    // 05: compiler primary Interactive, explicit bridge + caps, Git + user/root/leaf AGENTS.md
    {
        let profile = PromptProfile::default();
        let bridge = ToolBridge::mvp();
        let caps = agent::AgentCapabilities {
            self_path: "/root".to_string(),
            role_name: "default".to_string(),
            role_instructions: String::new(),
            registered_tools: bridge.callable_tool_names(),
            deferred_tools: bridge.hidden_deferred_names(),
            can_background_bash: true,
            max_resident_subagents: 4,
            wait_bounds: tools::WaitBounds::DEFAULT,
            available_roles: primary_roles.clone(),
            available_models: models.clone(),
            ..Default::default()
        };
        let agents_text = collect_startup_agents_md_with_roots(
            &home_repo_pkg,
            Some(&isolated_user_dir),
            Some(&isolated_home),
        )
        .rendered;
        let bundle = PromptCompiler::new(
            &profile,
            PromptEnvironment {
                cwd: &home_repo_pkg,
                date: fixed_date,
                shell: resolved_shell,
                remote_workspace: false,
                is_git_repo: true,
            },
        )
        .with_tools(&bridge)
        .with_capabilities(caps)
        .with_agents_text(agents_text.clone())
        .compile();
        assert_eq!(
            bundle.initial_agents_text.as_deref(),
            Some(agents_text.as_str())
        );
        cases.push(MatrixCase {
            name: "05_builder_primary_interactive_explicit_bridge_git_with_agents",
            system: bundle.system_prompt,
            env: bundle.environment_context,
            cwd_display: home_repo_pkg.display().to_string(),
            local_date: "2026-08-18".to_string(),
        });
    }

    // 06: compiler primary 9-tool fallback (no .with_tools, no .with_capabilities), detached HEAD, empty AGENTS.md
    {
        let profile = PromptProfile::default();
        let bundle = PromptCompiler::new(
            &profile,
            PromptEnvironment {
                cwd: &git_empty,
                date: fixed_date,
                shell: resolved_shell,
                remote_workspace: false,
                is_git_repo: true,
            },
        )
        .compile();
        assert_eq!(bundle.initial_agents_text.as_deref(), Some(""));
        cases.push(MatrixCase {
            name: "06_builder_primary_default_nine_tool_fallback_git",
            system: bundle.system_prompt,
            env: bundle.environment_context,
            cwd_display: git_empty.display().to_string(),
            local_date: "2026-08-18".to_string(),
        });
    }

    // 07: compiler primary Headless, explicit bridge WITHOUT capabilities
    {
        let profile = PromptProfile::default().with_interaction_mode(InteractionMode::Headless);
        let bridge = ToolBridge::mvp()
            .with_can_background_bash(false)
            .with_tools_config(
                tools::ToolsConfig::default()
                    .with_mode(tools::ToolsLoadMode::Catalog)
                    .with_eager(["read_file"]),
            );
        let bundle = PromptCompiler::new(
            &profile,
            PromptEnvironment {
                cwd: &non_git,
                date: fixed_date,
                shell: resolved_shell,
                remote_workspace: false,
                is_git_repo: false,
            },
        )
        .with_tools(&bridge)
        .compile();
        assert_eq!(bundle.initial_agents_text.as_deref(), Some(""));
        cases.push(MatrixCase {
            name: "07_builder_primary_headless_explicit_bridge_only_no_caps",
            system: bundle.system_prompt,
            env: bundle.environment_context,
            cwd_display: non_git.display().to_string(),
            local_date: "2026-08-18".to_string(),
        });
    }

    // 08: compiler primary ACP, capabilities + default MVP bridge intersection, agents_md = false
    {
        let profile = PromptProfile::default()
            .with_interaction_mode(InteractionMode::Acp)
            .with_agents_md(false);
        let mvp_bridge = ToolBridge::mvp();
        let caps = agent::AgentCapabilities {
            self_path: "/root".to_string(),
            role_name: "default".to_string(),
            role_instructions: String::new(),
            registered_tools: BTreeSet::from([
                "read_file".to_string(),
                "write_file".to_string(),
                "bash".to_string(),
                "spawn_agent".to_string(),
            ]),
            deferred_tools: BTreeSet::new(),
            can_background_bash: false,
            max_resident_subagents: 2,
            wait_bounds: tools::WaitBounds::DEFAULT,
            available_roles: primary_roles.clone(),
            available_models: models.clone(),
            ..Default::default()
        };
        let bundle = PromptCompiler::new(
            &profile,
            PromptEnvironment {
                cwd: &git_empty,
                date: fixed_date,
                shell: resolved_shell,
                remote_workspace: false,
                is_git_repo: true,
            },
        )
        .with_tools(&mvp_bridge)
        .with_capabilities(caps)
        .compile();
        assert_eq!(bundle.initial_agents_text, None);
        cases.push(MatrixCase {
            name: "08_builder_primary_acp_caps_only_default_bridge_intersection",
            system: bundle.system_prompt,
            env: bundle.environment_context,
            cwd_display: git_empty.display().to_string(),
            local_date: "2026-08-18".to_string(),
        });
    }

    // 09: compiler primary Interactive, explicit deferred bridge + caps
    {
        let profile = PromptProfile::default();
        let bridge = ToolBridge::mvp().with_tools_config(
            tools::ToolsConfig::default()
                .with_mode(tools::ToolsLoadMode::Catalog)
                .with_eager(["read_file"]),
        );
        let caps = agent::AgentCapabilities {
            self_path: "/root".to_string(),
            role_name: "default".to_string(),
            role_instructions: String::new(),
            registered_tools: bridge.callable_tool_names(),
            deferred_tools: bridge.hidden_deferred_names(),
            can_background_bash: true,
            max_resident_subagents: 2,
            wait_bounds: tools::WaitBounds::DEFAULT,
            available_roles: primary_roles.clone(),
            available_models: Vec::new(),
            ..Default::default()
        };
        let bundle = PromptCompiler::new(
            &profile,
            PromptEnvironment {
                cwd: &git_empty,
                date: fixed_date,
                shell: resolved_shell,
                remote_workspace: false,
                is_git_repo: true,
            },
        )
        .with_tools(&bridge)
        .with_capabilities(caps)
        .compile();
        cases.push(MatrixCase {
            name: "09_builder_primary_deferred_tools_hidden_and_bridge",
            system: bundle.system_prompt,
            env: bundle.environment_context,
            cwd_display: git_empty.display().to_string(),
            local_date: "2026-08-18".to_string(),
        });
    }

    // 10: compiler remote primary ACP, explicit git root override, agents_md = false
    {
        let profile = PromptProfile::default()
            .with_interaction_mode(InteractionMode::Acp)
            .with_agents_md(false);
        let bridge = ToolBridge::mvp();
        let caps = agent::AgentCapabilities {
            self_path: "/root".to_string(),
            role_name: "default".to_string(),
            role_instructions: String::new(),
            registered_tools: bridge.callable_tool_names(),
            deferred_tools: bridge.hidden_deferred_names(),
            can_background_bash: true,
            max_resident_subagents: 0,
            wait_bounds: tools::WaitBounds::DEFAULT,
            available_roles: Vec::new(),
            available_models: Vec::new(),
            ..Default::default()
        };
        let remote_cwd = PathBuf::from("/remote/workspace/app");
        let bundle = PromptCompiler::new(
            &profile,
            PromptEnvironment {
                cwd: &remote_cwd,
                date: fixed_date,
                shell: &unknown_shell,
                remote_workspace: true,
                is_git_repo: true,
            },
        )
        .with_tools(&bridge)
        .with_capabilities(caps)
        .compile();
        assert_eq!(bundle.initial_agents_text, None);
        cases.push(MatrixCase {
            name: "10_builder_remote_primary_acp_git_override_no_agents",
            system: bundle.system_prompt,
            env: bundle.environment_context,
            cwd_display: "/remote/workspace/app".to_string(),
            local_date: "2026-08-18".to_string(),
        });
    }

    // 11: compiler remote primary Interactive, non-Git, empty AGENTS.md
    {
        let profile = PromptProfile::default();
        let remote_cwd = PathBuf::from("/remote/non_git");
        let bundle = PromptCompiler::new(
            &profile,
            PromptEnvironment {
                cwd: &remote_cwd,
                date: fixed_date,
                shell: &unknown_shell,
                remote_workspace: true,
                is_git_repo: false,
            },
        )
        .compile();
        assert_eq!(bundle.initial_agents_text.as_deref(), Some(""));
        cases.push(MatrixCase {
            name: "11_builder_remote_primary_interactive_non_git_empty_agents",
            system: bundle.system_prompt,
            env: bundle.environment_context,
            cwd_display: "/remote/non_git".to_string(),
            local_date: "2026-08-18".to_string(),
        });
    }

    let subagent_bridge = ToolBridge::mvp().with_can_background_bash(false);
    let base_subagent_caps = agent::AgentCapabilities {
        self_path: "/root/worker".to_string(),
        role_name: "custom_sub".to_string(),
        role_instructions: "Follow strict audit checklist.".to_string(),
        registered_tools: BTreeSet::from([
            "read_file".to_string(),
            "grep".to_string(),
            "bash".to_string(),
        ]),
        deferred_tools: BTreeSet::new(),
        can_background_bash: false,
        max_resident_subagents: 0,
        wait_bounds: tools::WaitBounds::DEFAULT,
        available_roles: Vec::new(),
        available_models: Vec::new(),
        ..Default::default()
    };

    // 12: subagent Builtin, Interactive, role_instructions, empty AGENTS.md
    {
        let profile = PromptProfile::default();
        let bundle = PromptCompiler::new(
            &profile,
            PromptEnvironment {
                cwd: &non_git,
                date: fixed_date,
                shell: resolved_shell,
                remote_workspace: false,
                is_git_repo: false,
            },
        )
        .with_tools(&subagent_bridge)
        .with_capabilities(base_subagent_caps.clone())
        .compile();
        cases.push(MatrixCase {
            name: "12_builder_subagent_extend_interactive_with_role_instructions",
            system: bundle.system_prompt,
            env: bundle.environment_context,
            cwd_display: non_git.display().to_string(),
            local_date: "2026-08-18".to_string(),
        });
    }

    // 13: subagent Extend ignores custom_system_prompt (AgentRole::prompt_base maps to Builtin)
    {
        let extend_role = agent::AgentRole {
            name: "custom_sub".to_string(),
            instructions: "Ignored custom prompt in extend mode.".to_string(),
            prompt_mode: Some(PromptMode::Extend),
            ..Default::default()
        };
        let derived_base = extend_role.prompt_base(tools::ForkTurns::None);
        assert_eq!(derived_base, SystemPromptBase::Builtin);
        let profile = PromptProfile::default().with_base(derived_base);
        let bundle = PromptCompiler::new(
            &profile,
            PromptEnvironment {
                cwd: &non_git,
                date: fixed_date,
                shell: resolved_shell,
                remote_workspace: false,
                is_git_repo: false,
            },
        )
        .with_tools(&subagent_bridge)
        .with_capabilities(base_subagent_caps.clone())
        .compile();
        cases.push(MatrixCase {
            name: "13_builder_subagent_extend_ignores_custom_prompt",
            system: bundle.system_prompt,
            env: bundle.environment_context,
            cwd_display: non_git.display().to_string(),
            local_date: "2026-08-18".to_string(),
        });
    }

    // 14: subagent Builtin, Headless, delegating with output schema, agents_md = false
    {
        let profile = PromptProfile::default()
            .with_interaction_mode(InteractionMode::Headless)
            .with_agents_md(false);
        let mvp_bridge = ToolBridge::mvp();
        let caps = agent::AgentCapabilities {
            self_path: "/root/lead".to_string(),
            role_name: "lead".to_string(),
            role_instructions: "Lead subagents.".to_string(),
            role_output: Some(reviewer_schema),
            registered_tools: BTreeSet::from([
                "read_file".to_string(),
                "bash".to_string(),
                "spawn_agent".to_string(),
                "send_agent_message".to_string(),
                "wait_agent".to_string(),
            ]),
            deferred_tools: BTreeSet::new(),
            can_background_bash: false,
            max_resident_subagents: 3,
            wait_bounds: tools::WaitBounds::DEFAULT,
            available_roles: primary_roles,
            available_models: models,
        };
        let bundle = PromptCompiler::new(
            &profile,
            PromptEnvironment {
                cwd: &non_git,
                date: fixed_date,
                shell: resolved_shell,
                remote_workspace: false,
                is_git_repo: false,
            },
        )
        .with_tools(&mvp_bridge)
        .with_capabilities(caps)
        .compile();
        cases.push(MatrixCase {
            name: "14_builder_subagent_extend_headless_delegating",
            system: bundle.system_prompt,
            env: bundle.environment_context,
            cwd_display: non_git.display().to_string(),
            local_date: "2026-08-18".to_string(),
        });
    }

    // 15..19: subagent Custom body variants with non-empty role_instructions
    let mut custom_variant_outputs: std::collections::BTreeMap<&'static str, String> =
        std::collections::BTreeMap::new();
    for (name, custom_body) in [
        ("15_builder_subagent_full_missing_custom_prompt", ""),
        ("16_builder_subagent_full_empty_custom_prompt", ""),
        (
            "17_builder_subagent_full_whitespace_custom_prompt",
            "   \n\t  ",
        ),
        (
            "18_builder_subagent_full_matching_role_instructions",
            "  Follow strict audit checklist.\n",
        ),
        (
            "19_builder_subagent_full_different_role_instructions",
            "  Custom full subagent prompt.\n",
        ),
    ] {
        let profile =
            PromptProfile::default().with_base(SystemPromptBase::Custom(custom_body.to_string()));
        let bundle: PromptBundle = PromptCompiler::new(
            &profile,
            PromptEnvironment {
                cwd: &non_git,
                date: fixed_date,
                shell: resolved_shell,
                remote_workspace: false,
                is_git_repo: false,
            },
        )
        .with_tools(&subagent_bridge)
        .with_capabilities(base_subagent_caps.clone())
        .compile();
        custom_variant_outputs.insert(name, bundle.system_prompt.clone());
        cases.push(MatrixCase {
            name,
            system: bundle.system_prompt,
            env: bundle.environment_context,
            cwd_display: non_git.display().to_string(),
            local_date: "2026-08-18".to_string(),
        });
    }

    // Explicit section order comparisons so any section shift is caught immediately.
    let empty_custom = &custom_variant_outputs["16_builder_subagent_full_empty_custom_prompt"];
    assert_eq!(
        empty_custom,
        &custom_variant_outputs["17_builder_subagent_full_whitespace_custom_prompt"]
    );
    assert!(
        empty_custom.starts_with("## Host Security Invariants\n"),
        "Custom(\"\") must start directly with Host Security Invariants:\n{empty_custom}"
    );
    let pos_sec_empty = empty_custom.find("## Host Security Invariants").unwrap();
    let pos_agents_empty = empty_custom.find("# AGENTS.md").unwrap();
    let pos_caps_empty = empty_custom.find("# Agent Capabilities").unwrap();
    let pos_role_empty = empty_custom.find("## Role Instructions").unwrap();
    assert!(pos_sec_empty < pos_agents_empty);
    assert!(pos_agents_empty < pos_caps_empty);
    assert!(pos_caps_empty < pos_role_empty);

    let matching_custom =
        &custom_variant_outputs["18_builder_subagent_full_matching_role_instructions"];
    assert!(
        matching_custom
            .starts_with("Follow strict audit checklist.\n\n## Host Security Invariants"),
        "matching custom body must precede Host Security Invariants:\n{matching_custom}"
    );
    assert!(
        !matching_custom.contains("## Role Instructions"),
        "matching custom body must omit duplicate Role Instructions:\n{matching_custom}"
    );
    let pos_sec_match = matching_custom.find("## Host Security Invariants").unwrap();
    let pos_agents_match = matching_custom.find("# AGENTS.md").unwrap();
    let pos_caps_match = matching_custom.find("# Agent Capabilities").unwrap();
    assert!(pos_sec_match < pos_agents_match && pos_agents_match < pos_caps_match);

    let diff_custom =
        &custom_variant_outputs["19_builder_subagent_full_different_role_instructions"];
    assert!(
        diff_custom.starts_with("Custom full subagent prompt.\n\n## Host Security Invariants"),
        "non-matching custom body must precede Host Security Invariants:\n{diff_custom}"
    );
    let pos_sec_diff = diff_custom.find("## Host Security Invariants").unwrap();
    let pos_agents_diff = diff_custom.find("# AGENTS.md").unwrap();
    let pos_caps_diff = diff_custom.find("# Agent Capabilities").unwrap();
    let pos_role_diff = diff_custom.find("## Role Instructions").unwrap();
    assert!(pos_sec_diff < pos_agents_diff);
    assert!(pos_agents_diff < pos_caps_diff);
    assert!(pos_caps_diff < pos_role_diff);

    let fixture_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("prompt_v1");

    for case in &cases {
        let expected_system =
            fs::read_to_string(fixture_dir.join(format!("{}.system.txt", case.name)))
                .unwrap_or_else(|err| panic!("missing system fixture for {}: {err}", case.name));
        let raw_env = fs::read_to_string(fixture_dir.join(format!("{}.env.txt", case.name)))
            .unwrap_or_else(|err| panic!("missing env fixture for {}: {err}", case.name));
        let expected_env = expand_expected(
            &raw_env,
            &EnvVars {
                cwd: &case.cwd_display,
                os: os_name,
                shell: native_shell,
                local_date: &case.local_date,
            },
        );
        assert_eq!(
            case.system.as_bytes(),
            expected_system.as_bytes(),
            "system prompt mismatch for {}\nactual:\n{}\nexpected:\n{}",
            case.name,
            case.system,
            expected_system
        );
        assert_eq!(
            case.env.as_bytes(),
            expected_env.as_bytes(),
            "environment_context mismatch for {}\nactual:\n{}\nexpected:\n{}",
            case.name,
            case.env,
            expected_env
        );
    }
}

#[test]
fn prompt_compiler_capabilities_only_and_bridge_read_only() {
    use std::collections::BTreeSet;

    let tmp = tempdir().unwrap();
    let date = NaiveDate::from_ymd_opt(2026, 8, 18).unwrap();
    let shell = tools::BackendShell::Unknown;
    let profile = PromptProfile::default();

    // Capabilities only (without .with_tools): must NOT intersect with ToolBridge::mvp().
    let caps = agent::AgentCapabilities {
        self_path: "/root".to_string(),
        role_name: "default".to_string(),
        role_instructions: String::new(),
        registered_tools: BTreeSet::from([
            "read_file".to_string(),
            "spawn_agent".to_string(),
            "send_agent_message".to_string(),
        ]),
        deferred_tools: BTreeSet::new(),
        can_background_bash: false,
        max_resident_subagents: 2,
        wait_bounds: tools::WaitBounds::DEFAULT,
        available_roles: Vec::new(),
        available_models: Vec::new(),
        ..Default::default()
    };
    let caps_only = PromptCompiler::new(
        &profile,
        PromptEnvironment {
            cwd: tmp.path(),
            date,
            shell: &shell,
            remote_workspace: true,
            is_git_repo: false,
        },
    )
    .with_capabilities(caps.clone())
    .compile();
    assert!(
        caps_only
            .system_prompt
            .contains("- Can delegate subagents: yes"),
        "capabilities-only compiler path must preserve spawn_agent:\n{}",
        caps_only.system_prompt
    );
    assert!(
        caps_only
            .system_prompt
            .contains("# Multi-Agent Coordination"),
        "{}",
        caps_only.system_prompt
    );
    assert_eq!(caps_only.initial_agents_text.as_deref(), Some(""));

    // Explicit ToolBridge passed to PromptCompiler must remain unseeded / read-only.
    let unseeded_bridge = ToolBridge::mvp();
    assert!(unseeded_bridge.initial_agents_md_paths().is_none());
    let with_bridge = PromptCompiler::new(
        &profile,
        PromptEnvironment {
            cwd: tmp.path(),
            date,
            shell: &shell,
            remote_workspace: false,
            is_git_repo: false,
        },
    )
    .with_tools(&unseeded_bridge)
    .with_capabilities(caps)
    .compile();
    assert!(
        with_bridge
            .system_prompt
            .contains("- Can delegate subagents: no"),
        "compiler with MVP bridge must intersect out spawn_agent:\n{}",
        with_bridge.system_prompt
    );
    assert!(
        unseeded_bridge.initial_agents_md_paths().is_none(),
        "PromptCompiler must not mutate or seed ToolBridge"
    );
}

#[test]
fn agent_role_prompt_base_derives_custom_only_for_none_and_full() {
    use tools::ForkTurns;

    let mut role = agent::AgentRole {
        name: "custom".to_string(),
        description: "desc".to_string(),
        instructions: "Role body.".to_string(),
        prompt_mode: Some(PromptMode::Full),
        ..Default::default()
    };

    assert_eq!(
        role.prompt_base(ForkTurns::None),
        SystemPromptBase::Custom("Role body.".to_string())
    );
    assert_eq!(role.prompt_base(ForkTurns::All), SystemPromptBase::Builtin);

    role.prompt_mode = Some(PromptMode::Extend);
    assert_eq!(role.prompt_base(ForkTurns::None), SystemPromptBase::Builtin);
    assert_eq!(role.prompt_base(ForkTurns::All), SystemPromptBase::Builtin);

    role.prompt_mode = None;
    assert_eq!(role.prompt_base(ForkTurns::None), SystemPromptBase::Builtin);
    assert_eq!(role.prompt_base(ForkTurns::All), SystemPromptBase::Builtin);
}
