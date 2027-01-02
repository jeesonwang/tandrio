use std::fs;
use std::path::Path;
use std::sync::Arc;

use chrono::NaiveDate;
use tempfile::tempdir;

use agent::{
    render_environment_context, render_system_prompt, InteractionMode, PromptBundle,
    PromptCompiler, PromptEnvironment, PromptMode, PromptProfile, PromptToolSurface,
    SystemPromptBase, BUILTIN_SYSTEM_PROMPT,
};
use protocol::{ConversationItem, ENVIRONMENT_CONTEXT_CLOSE_TAG, ENVIRONMENT_CONTEXT_OPEN_TAG};
use tools::ToolBridge;

fn prompt_tool_surface(bridge: &ToolBridge) -> PromptToolSurface {
    let snapshot = bridge.snapshot();
    PromptToolSurface {
        active_names: snapshot
            .definitions()
            .into_iter()
            .map(|spec| spec.name)
            .collect(),
        hidden_deferred_names: snapshot.hidden_deferred_names(),
        callable_names: snapshot.callable_tool_names(),
        background_policy: bridge.background_policy(),
    }
}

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
fn overwrite_guidance_matches_line_based_read_file_schema() {
    let specs = ToolBridge::mvp().tool_definitions();
    let read = specs.iter().find(|spec| spec.name == "read_file").unwrap();
    let properties = read.parameters["properties"].as_object().unwrap();
    assert_eq!(properties.len(), 3);
    for name in ["file_path", "offset", "limit"] {
        assert!(properties.contains_key(name), "{properties:?}");
    }
    let edit = specs.iter().find(|spec| spec.name == "edit_file").unwrap();
    assert!(!edit.description.contains("No prior read is required"));
    assert!(edit
        .description
        .contains("Re-read with read_file if the file changed since your last read or write."));
    let write = specs.iter().find(|spec| spec.name == "write_file").unwrap();
    assert!(write
        .description
        .contains("Before overwriting an existing file"));
    assert!(write.description.contains("partial read"));
    assert!(write.description.contains("empty-file read"));
    assert!(write.description.contains("Prefer edit_file"));
    assert!(!write.description.contains("normalized file hash"));
    let prompt = render_system_prompt(&PromptProfile::default(), false, "");
    assert!(prompt.contains("valid file attachment or confirmed `write_file`"));
    assert!(prompt.contains("A partial read counts"));
    assert!(prompt.contains("only when permitted"));
    for text in [
        read.description.as_str(),
        write.description.as_str(),
        prompt.as_str(),
    ] {
        assert!(!text.contains("byte_offset"));
        assert!(!text.contains("byte_limit"));
        assert!(!text.contains("entire current contents"));
    }
}

#[test]
fn ordinary_tool_guidance_limits_questions_reloads_and_task_lists() {
    let mut bridge = ToolBridge::mvp();
    bridge.register_skill_loader(Arc::new(tools::SkillCatalog::default()));
    let specs = bridge.tool_definitions();
    let description = |name: &str| {
        specs
            .iter()
            .find(|spec| spec.name == name)
            .unwrap()
            .description
            .as_str()
    };
    let ask = description("ask_user");
    assert!(ask.contains("only the user can decide"));
    assert!(ask.contains("permission requests"));
    assert!(ask.contains("do not retry ask_user"));
    assert!(ask.contains("other secrets"));
    let skill = description("load_skill");
    assert!(skill.contains("requested or clearly applicable skill"));
    assert!(skill.contains("exact catalog name"));
    assert!(skill.contains("same arguments"));
    assert!(skill.contains("base_directory"));
    assert!(skill.contains("before starting"));
    assert!(skill.contains("grant extra tool permissions"));
    assert!(description("todo_write").contains("routine lookups"));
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
            os: std::env::consts::OS,
            git_branch: None,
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
fn compiler_only_uses_explicit_environment_and_instructions() {
    const INSTRUCTION_HINT: &str =
        "Tandrio automatically lists nested instruction files it discovers. \
        Do not search for instruction files or re-read inlined files for guidance.";

    let tmp = tempdir().unwrap();
    let cwd = tmp.path();
    let head = cwd.join(".git/HEAD");
    let agents = cwd.join("AGENTS.md");
    let profile = PromptProfile::default();
    let environment = || PromptEnvironment {
        cwd,
        date: NaiveDate::from_ymd_opt(2026, 12, 9).unwrap(),
        shell: &tools::BackendShell::Unknown,
        os: std::env::consts::OS,
        git_branch: Some("provided-branch"),
        is_git_repo: true,
    };
    let compile = || {
        PromptCompiler::new(&profile, environment())
            .with_agents_text("PROVIDED_RULE".to_owned())
            .compile()
    };

    write(&head, "ref: refs/heads/initial-disk-branch\n");
    let before = compile();
    assert!(before.system_prompt.ends_with(&format!(
        "# Instruction files\n\nPROVIDED_RULE\n\n{INSTRUCTION_HINT}"
    )));
    assert!(before
        .environment_context
        .contains("<git_branch>provided-branch</git_branch>"));
    assert!(before
        .environment_context
        .contains("<current_date>2026-12-09</current_date>"));

    write(&agents, "ON_DISK_RULE");
    write(&head, "ref: refs/heads/on-disk-branch\n");
    let after = compile();
    assert_eq!(after, before);
    assert!(!after.system_prompt.contains("ON_DISK_RULE"));
    assert!(!after.environment_context.contains("on-disk-branch"));

    let without_agents = PromptCompiler::new(&profile, environment()).compile();
    assert_eq!(without_agents.initial_agents_text.as_deref(), Some(""));
    assert!(!without_agents.system_prompt.contains("# Instruction files"));
    assert!(!without_agents.system_prompt.contains("# AGENTS.md"));
    assert!(!without_agents.system_prompt.contains(INSTRUCTION_HINT));
    assert!(!without_agents
        .system_prompt
        .contains("check for additional AGENTS.md files"));
    assert!(!without_agents.system_prompt.contains("ON_DISK_RULE"));
    assert!(!without_agents.system_prompt.contains("PROVIDED_RULE"));
}

#[test]
fn compiler_honors_an_empty_tool_surface() {
    let cwd = tempdir().unwrap();
    let date = NaiveDate::from_ymd_opt(2026, 8, 18).unwrap();
    let shell = tools::BackendShell::Unknown;
    let profile = PromptProfile::default();
    let bundle = PromptCompiler::new(
        &profile,
        PromptEnvironment {
            cwd: cwd.path(),
            date,
            shell: &shell,
            os: std::env::consts::OS,
            git_branch: None,
            is_git_repo: false,
        },
    )
    .with_tool_surface(PromptToolSurface::default())
    .compile();
    assert!(!bundle.system_prompt.contains("read_file"));
}

#[test]
fn compiler_omits_hidden_questions_when_the_role_cannot_use_the_bridge() {
    let bridge = ToolBridge::mvp()
        .with_tools_config(tools::ToolsConfig::default().with_eager(["read_file"]))
        .with_tool_scope(tools::ToolScope::AllowSet(
            ["read_file".into(), "ask_user".into()].into(),
        ));
    let surface = prompt_tool_surface(&bridge);
    assert!(surface.hidden_deferred_names.contains("ask_user"));
    assert!(!surface.callable_names.contains("ask_user"));
    let prompt = PromptCompiler::new(
        &PromptProfile::default(),
        PromptEnvironment {
            cwd: Path::new("/workspace"),
            date: NaiveDate::from_ymd_opt(2026, 12, 9).unwrap(),
            shell: &tools::BackendShell::Unknown,
            os: "unknown",
            git_branch: None,
            is_git_repo: false,
        },
    )
    .with_tool_surface(surface)
    .compile()
    .system_prompt;
    assert!(!prompt.contains("ask_user"));
    assert!(prompt.contains("Ask in chat."));
}

#[test]
fn compiler_keeps_the_supplied_tool_surface_after_bridge_changes() {
    let bridge = ToolBridge::mvp();
    let profile = PromptProfile::default();
    let environment = || PromptEnvironment {
        cwd: Path::new("/workspace"),
        date: NaiveDate::from_ymd_opt(2026, 12, 9).unwrap(),
        shell: &tools::BackendShell::Unknown,
        os: "unknown",
        git_branch: None,
        is_git_repo: false,
    };
    let caps = agent::AgentCapabilities {
        self_path: "/root".into(),
        registered_tools: ["read_file".into()].into(),
        ..Default::default()
    };
    let compiler = || {
        PromptCompiler::new(&profile, environment())
            .with_tool_surface(prompt_tool_surface(&bridge))
            .with_capabilities(caps.clone())
    };
    let before = compiler().compile();
    let pending = compiler();
    assert!(before.system_prompt.contains("Explore with `read_file`"));

    // The inherited declaration hides read_file while leaving it callable via the bridge.
    bridge.set_inherited_declared_names(Some(["tool_search".into(), "tool_call".into()].into()));
    let fresh = compiler().compile();
    assert!(!fresh.system_prompt.contains("Explore with `read_file`"));
    assert_eq!(pending.compile(), before);
}

#[test]
fn system_prompt_does_not_embed_runtime_environment() {
    let s = render_system_prompt(&PromptProfile::default(), false, "");
    assert!(s.contains("You are Tandrio, a coding agent for software engineering tasks."));
    assert!(!s.contains("Working directory:"), "{s}");
    assert!(!s.contains(ENVIRONMENT_CONTEXT_OPEN_TAG), "{s}");
    assert!(!s.contains(&format!("OS: {}", std::env::consts::OS)), "{s}");
}

#[test]
fn environment_context_is_a_user_message_with_os_shell_cwd_date() {
    let cwd = Path::new("/workspace");
    let s = render_environment_context(&PromptEnvironment {
        cwd,
        date: NaiveDate::from_ymd_opt(2026, 8, 18).unwrap(),
        shell: &tools::BackendShell::Unknown,
        os: "test-os",
        git_branch: None,
        is_git_repo: false,
    });
    assert!(
        s.starts_with(ENVIRONMENT_CONTEXT_OPEN_TAG),
        "expected environment_context wrapper:\n{s}"
    );
    assert!(
        s.contains(ENVIRONMENT_CONTEXT_CLOSE_TAG),
        "expected closing tag:\n{s}"
    );
    assert!(s.contains(&format!("<cwd>{}</cwd>", cwd.display())), "{s}");
    assert!(s.contains("<os>test-os</os>"), "{s}");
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
    let blurb = "You are Tandrio, a coding agent for software engineering tasks.";

    let extend = render_system_prompt(&PromptProfile::default(), false, "");
    assert!(extend.contains(blurb));

    let full = PromptProfile::default().with_base(SystemPromptBase::Custom(String::new()));
    let full_prompt = render_system_prompt(&full, false, "");
    assert!(!full_prompt.contains(blurb));
    assert!(full_prompt.contains(protocol::HOST_SECURITY_INVARIANTS));
    assert!(!full_prompt.contains("# Instruction files"));
    assert!(!full_prompt.contains(ENVIRONMENT_CONTEXT_OPEN_TAG));
}

#[test]
fn builtin_prompt_includes_git_safety_and_verification() {
    let s = render_system_prompt(&PromptProfile::default(), true, "");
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
fn git_conflicts_follow_the_available_interaction_channel() {
    for mode in [
        InteractionMode::Interactive,
        InteractionMode::Acp,
        InteractionMode::Headless,
    ] {
        let profile = PromptProfile {
            interaction_mode: mode,
            ..Default::default()
        };
        let root = render_system_prompt(&profile, true, "");
        assert!(root.contains("git reset --hard"));
        assert_eq!(
            root.contains("stop and ask"),
            mode != InteractionMode::Headless
        );
        if mode == InteractionMode::Headless {
            assert!(root.contains("Never ask questions"));
            assert!(root.contains("Continue independent work and report any conflicts"));
        }
        let child = agent::AgentCapabilities {
            self_path: "/root/child".into(),
            registered_tools: ["wait_agent".to_string()].into(),
            ..Default::default()
        };
        let prompt = agent::render_system_prompt_with_capabilities_and_agents_and_git(
            &profile,
            Some(&child),
            "",
            true,
        );
        assert!(prompt.contains("report conflicts to the parent agent"));
        assert!(!prompt.contains("stop and ask"));
        assert!(prompt.contains("`wait_agent`"));
        assert!(!prompt.contains("new user input"));
    }
}

#[test]
fn role_guidance_follows_overrides_without_exposing_model_names() {
    let mut roles = agent::RoleCatalog::builtin();
    roles
        .upsert_md_override(
            agent::AgentRole {
                name: "explorer".into(),
                description: "Project worker".into(),
                default_model: Some("inherit".into()),
                fork_turns: Some(tools::ForkTurns::All),
                ..Default::default()
            },
            ".tandrio/agents/explorer.md",
        )
        .unwrap();
    roles
        .register(agent::AgentRole {
            name: "worker".into(),
            description: "Project research".into(),
            default_model: Some("private-route".into()),
            fork_turns: Some(tools::ForkTurns::None),
            ..Default::default()
        })
        .unwrap();
    let caps = agent::AgentCapabilities {
        self_path: "/root".into(),
        registered_tools: ["spawn_agent".to_string()].into(),
        max_resident_subagents: 2,
        available_roles: roles.roles().into_iter().cloned().collect(),
        ..Default::default()
    };
    let prompt = agent::render_system_prompt_with_capabilities_and_agents_and_git(
        &PromptProfile::default(),
        Some(&caps),
        "",
        false,
    );
    assert!(prompt.contains("`explorer`: Project worker (fork_turns: `all`)"));
    assert!(prompt.contains("`worker`: Project research (fork_turns: `none`, omit `model`)"));
    assert!(!prompt.contains("private-route"));
    assert!(!prompt.contains("broad, multi-file investigations"));
}

#[test]
fn builtin_roles_distinguish_filename_search_and_read_only_work() {
    let roles = agent::RoleCatalog::builtin();
    let explorer = &roles.get("explorer").unwrap().instructions;
    assert!(explorer.contains("`list_dir` for filenames"));
    assert!(explorer.contains("`grep` for content regexes"));
    assert!(!explorer.contains("literal patterns and paths"));
    let reviewer = &roles.get("reviewer").unwrap().instructions;
    assert!(reviewer.contains("read-only research role from the current catalog"));
    assert!(!reviewer.contains("`explorer`"));
    let default = &roles.get("default").unwrap().instructions;
    assert!(default.contains("read-only unless edits are requested"));
    assert!(!default.contains("Run long commands"));
}

#[test]
fn builtin_prompt_is_the_template_file() {
    assert_eq!(
        BUILTIN_SYSTEM_PROMPT,
        include_str!("../../templates/prompt.md")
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
fn runtime_guidance_follows_mode_and_callable_tools_even_for_custom_roles() {
    use agent::{AgentCapabilities, InteractionMode};
    let mut caps = AgentCapabilities {
        self_path: "/root".into(),
        registered_tools: [
            "tool_search",
            "tool_call",
            "ask_user",
            "read_file",
            "write_file",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
        deferred_tools: ["ask_user".to_string()].into(),
        ..Default::default()
    };
    let render = |mode, caps: &AgentCapabilities| {
        let profile = PromptProfile::default()
            .with_base(SystemPromptBase::Custom("My own role".into()))
            .with_interaction_mode(mode);
        agent::render_system_prompt_with_capabilities_and_agents_and_git(
            &profile,
            Some(caps),
            "",
            true,
        )
    };
    let interactive = render(InteractionMode::Interactive, &caps);
    assert!(interactive.contains("ask_user"));
    assert!(interactive.contains("only the user can decide"));
    assert!(interactive.contains("externally visible"));
    assert!(interactive.contains("User approval applies only within its stated scope."));
    assert!(interactive.contains("Automatic tool approval does not establish user authorization."));
    assert!(interactive.contains("request confirmation in chat"));
    assert!(interactive.contains("never for permissions or secrets"));
    assert!(interactive.contains("Diagnose errors before retrying"));
    assert!(interactive.contains("Batch independent reads"));
    assert!(interactive.contains("briefly report meaningful progress"));
    assert!(interactive.contains("Before overwriting"));
    assert!(interactive.contains("Never revert"));
    assert!(!interactive.contains("# Agent Capabilities"));
    let headless = render(InteractionMode::Headless, &caps);
    assert!(headless.contains("Never ask questions"));
    assert!(!headless.contains("ask_user"));
    assert!(!headless.contains("request confirmation in chat"));
    assert!(!headless.contains("briefly report meaningful progress"));
    caps.registered_tools.remove("ask_user");
    assert!(!render(InteractionMode::Interactive, &caps).contains("ask_user"));
    caps.self_path = "/root/check".into();
    let child = render(InteractionMode::Interactive, &caps);
    assert!(child.contains("parent agent"));
    assert!(!child.contains("ask_user"));
}

#[test]
fn deferred_coordination_is_discoverable_without_inventing_roles() {
    let caps = agent::AgentCapabilities {
        self_path: "/root".into(),
        max_resident_subagents: 2,
        registered_tools: [
            "tool_search",
            "tool_call",
            "list_agents",
            "interrupt_agent",
            "spawn_agent",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
        deferred_tools: ["list_agents", "interrupt_agent", "spawn_agent"]
            .into_iter()
            .map(String::from)
            .collect(),
        ..Default::default()
    };
    let prompt = agent::render_system_prompt_with_capabilities_and_agents_and_git(
        &PromptProfile::default(),
        Some(&caps),
        "",
        false,
    );
    assert!(prompt.contains("list_agents` (deferred)"));
    assert!(prompt.contains("interrupt_agent` (deferred)"));
    assert!(prompt.contains(tools::InterruptAgentTool::DESCRIPTION));
    assert!(prompt.contains("path_prefix"));
    assert!(!prompt.contains("Available roles:"));
    assert!(!prompt.contains("`tool_search`"));
    assert_eq!(prompt.matches("Delegation policy:").count(), 1);
}

#[test]
fn prompt_shows_delegation_policy_and_roles_without_model_catalog() {
    use std::collections::BTreeSet;

    let catalog = agent::RoleCatalog::builtin();
    let mut explorer = catalog
        .get("explorer")
        .expect("builtin explorer role")
        .clone();
    explorer.fork_turns = Some(tools::ForkTurns::None);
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

    let explorer_prompt = agent::render_system_prompt_with_capabilities_and_agents_and_git(
        &PromptProfile::default(),
        Some(&explorer_caps),
        "",
        false,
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
    assert!(!explorer_prompt.contains("# Agent Capabilities"));
    assert!(explorer_prompt.contains("Search only."));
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
        available_roles: vec![
            explorer.clone(),
            reviewer.clone(),
            agent::AgentRole {
                name: "structured_auditor".to_string(),
                description: "Audit with JSON output".to_string(),
                output: Some(
                    agent::RoleOutputSchema::from_json(serde_json::json!({
                        "type": "object",
                        "properties": {
                            "verdict": { "type": "string" }
                        },
                        "required": ["verdict"],
                        "additionalProperties": false
                    }))
                    .unwrap(),
                ),
                ..Default::default()
            },
        ],
        available_models: (0..27)
            .map(|i| agent::ModelOptionInfo {
                token: format!("deep-model-{i}"),
                reasoning_efforts: vec![protocol::ThinkingLevel::High],
            })
            .collect(),
        ..Default::default()
    };

    let root_prompt = agent::render_system_prompt_with_capabilities_and_agents_and_git(
        &PromptProfile::default(),
        Some(&root_caps),
        "",
        false,
    );
    assert!(root_prompt.contains("/root/"));
    assert_eq!(root_prompt.matches("6 resident subagents").count(), 1);
    assert_eq!(root_prompt.matches("Your canonical path").count(), 1);
    assert!(!root_prompt.contains("Max active subagents"));
    assert!(!root_prompt.contains("Agent path:"));
    assert!(root_prompt.contains("steer"));
    assert!(root_prompt.contains("queue"));
    assert!(root_prompt.contains("note"));
    assert!(root_prompt.contains("/root"));
    assert!(root_prompt.contains("shared") || root_prompt.contains("Shared"));
    assert!(root_prompt.contains("- Available roles:"));
    assert!(!root_prompt.contains("- Available models:"));
    assert!(!root_prompt.contains("deep-model-"));
    assert!(root_prompt.contains("# Multi-Agent Coordination\n\nDelegation policy:\n"));
    assert!(root_prompt.contains("broad, multi-file investigations"));
    assert!(root_prompt.contains("reviewer"));
    assert!(root_prompt.contains("fork_turns: `none`"));
    assert!(root_prompt.contains("output: structured JSON"));
    let reviewer_line = root_prompt
        .lines()
        .find(|line| line.contains("- `reviewer`:"))
        .expect("reviewer role line in root prompt");
    assert!(
        reviewer_line.contains("fork_turns: `none`"),
        "{reviewer_line}"
    );
    assert!(
        !reviewer_line.contains("output: structured JSON"),
        "{reviewer_line}"
    );
}

#[test]
fn prompt_gates_catalogs_and_tailors_coordination_tools_for_roles_and_zero_capacity() {
    use std::collections::BTreeSet;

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
        let prompt = agent::render_system_prompt_with_capabilities_and_agents_and_git(
            &PromptProfile::default(),
            Some(&caps),
            "",
            false,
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
    let coord_prompt = agent::render_system_prompt_with_capabilities_and_agents_and_git(
        &PromptProfile::default(),
        Some(&coord_caps),
        "",
        false,
    );
    assert!(!coord_prompt.contains("- Available roles:"));
    assert!(!coord_prompt.contains("- Available models:"));
    assert!(!coord_prompt.contains("spawn_agent"));
    assert!(!coord_prompt.contains("interrupt_agent"));
    assert!(coord_prompt.contains("# Multi-Agent Coordination"));
    assert!(!coord_prompt.contains("Delegation policy:"));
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
    let zero_prompt = agent::render_system_prompt_with_capabilities_and_agents_and_git(
        &PromptProfile::default(),
        Some(&zero_cap_caps),
        "",
        false,
    );
    assert!(!zero_prompt.contains("- Available roles:"));
    assert!(!zero_prompt.contains("- Available models:"));
    assert!(!zero_prompt.contains("at most 0 subagents"));
    assert!(!zero_prompt.contains("spawn_agent"));
    assert!(zero_prompt.contains("# Multi-Agent Coordination"));
    assert!(!zero_prompt.contains("Delegation policy:"));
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
            os: std::env::consts::OS,
            git_branch: None,
            is_git_repo: false,
        },
    )
    .with_tool_surface(prompt_tool_surface(&fg_bridge))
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
            os: std::env::consts::OS,
            git_branch: None,
            is_git_repo: false,
        },
    )
    .with_tool_surface(prompt_tool_surface(&bg_bridge))
    .with_capabilities(bg_caps)
    .compile();
    assert!(bg_bundle.system_prompt.contains("block_until_ms"));
    assert!(bg_bundle.system_prompt.contains("get_task_output"));
    assert!(bg_bundle.system_prompt.contains("kill_task"));
    assert!(bg_bundle
        .system_prompt
        .contains("Wait for your tests to finish"));
    assert!(bg_bundle.system_prompt.contains("Never submit early"));
    assert!(bg_bundle
        .system_prompt
        .contains("hand them off individually"));
    assert!(!bg_bundle.system_prompt.contains("retain_task_ids"));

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
            os: std::env::consts::OS,
            git_branch: None,
            is_git_repo: false,
        },
    )
    .with_tool_surface(prompt_tool_surface(&bash_only_bridge))
    .with_capabilities(bash_only_caps)
    .compile();
    assert!(!bash_only_bundle.system_prompt.contains("foreground only"));
    assert!(bash_only_bundle
        .system_prompt
        .contains("waits up to 30 seconds by default"));
    assert!(bash_only_bundle.system_prompt.contains("`30000`"));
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
            os: std::env::consts::OS,
            git_branch: None,
            is_git_repo: false,
        },
    )
    .with_tool_surface(prompt_tool_surface(&edit_no_read_bridge))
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

    // The live catalog owns the workflow, even when both bridge tools are registered.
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
    let prompt_with_bridge = agent::render_system_prompt_with_capabilities_and_agents_and_git(
        &PromptProfile::default(),
        Some(&with_bridge),
        "",
        false,
    );
    assert!(!prompt_with_bridge.contains("`tool_search`"));
    assert!(!prompt_with_bridge.contains("`tool_call`"));
    assert!(!prompt_with_bridge.contains("`select:<name>`"));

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
        let prompt = agent::render_system_prompt_with_capabilities_and_agents_and_git(
            &PromptProfile::default(),
            Some(&caps),
            "",
            false,
        );
        assert!(
            !prompt.contains("`select:<name>`"),
            "incomplete bridge must omit tool_search + tool_call guidance: {prompt}"
        );
    }
}

#[test]
fn deferred_spawn_agent_keeps_delegation_policy_and_roles_without_models() {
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
    let rendered = agent::render_system_prompt_with_capabilities_and_agents_and_git(
        &PromptProfile::default(),
        Some(&caps),
        "",
        false,
    );
    assert!(rendered.contains("- Available roles:"));
    assert!(!rendered.contains("- Available models:"));
    assert!(!rendered.contains("test-model"));
    assert!(rendered.contains("# Multi-Agent Coordination\n\nDelegation policy:\n"));
    assert!(rendered.contains("`spawn_agent` (deferred)"));
    assert!(rendered.contains("explorer"));
}

#[test]
fn prompt_compiler_without_capabilities_honors_explicit_tool_surface() {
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
            os: std::env::consts::OS,
            git_branch: None,
            is_git_repo: false,
        },
    )
    .with_tool_surface(prompt_tool_surface(&bridge))
    .compile();
    assert!(!built.system_prompt.contains("`select:<name>`"));
    assert!(!built.system_prompt.contains("Use `bash`"));
    assert!(!built.system_prompt.contains("block_until_ms"));
}

#[test]
fn environment_context_renders_supplied_shell_capability() {
    use tools::BackendShell;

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
        for os in [std::env::consts::OS, "unknown"] {
            let env = render_environment_context(&PromptEnvironment {
                cwd: tmp.path(),
                date,
                shell: &cap,
                os,
                git_branch: None,
                is_git_repo: false,
            });
            assert!(env.contains(expected_tag), "{cap:?}: {env}");
        }
    }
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
            os: std::env::consts::OS,
            git_branch: None,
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
            os: std::env::consts::OS,
            git_branch: None,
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
            os: std::env::consts::OS,
            git_branch: None,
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
            os: "unknown",
            git_branch: None,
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
            os: std::env::consts::OS,
            git_branch: None,
            is_git_repo: false,
        },
    )
    .with_tool_surface(prompt_tool_surface(&bridge))
    .with_capabilities(caps)
    .with_agents_text("PROJECT_RULE".to_owned())
    .compile();
    // Active read_file appears, deferred bash / get_task_output / edit_file / write_file do not.
    assert!(built.system_prompt.contains("Explore with `read_file`"));
    assert!(!built.system_prompt.contains("Use `bash`"));
    assert!(!built.system_prompt.contains("`get_task_output`"));
    assert!(!built.system_prompt.contains("`edit_file`"));
    assert!(!built.system_prompt.contains("`write_file`"));
    assert!(!built.system_prompt.contains("- Registered tools:"));
    assert!(built.system_prompt.starts_with("You are Tandrio"));
    assert!(built.system_prompt.contains("# Instruction files"));
    assert!(!built.system_prompt.contains("# Agent Capabilities"));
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
    let catalog = agent::RoleCatalog::builtin();
    let reviewer = catalog.get("reviewer").unwrap();
    let reviewer_caps = agent::AgentCapabilities {
        self_path: "/root/review".to_string(),
        role_name: reviewer.name.clone(),
        role_instructions: reviewer.instructions.clone(),
        role_output: reviewer.output.clone(),
        registered_tools: std::collections::BTreeSet::from(["read_file".to_string()]),
        max_resident_subagents: 0,
        ..Default::default()
    };
    let reviewer_prompt = agent::render_system_prompt_with_capabilities_and_agents_and_git(
        &PromptProfile::default(),
        Some(&reviewer_caps),
        "",
        false,
    );
    assert!(
        !reviewer_prompt.contains("## Structured Output Format"),
        "{reviewer_prompt}"
    );

    let custom_schema = agent::RoleOutputSchema::from_json(serde_json::json!({
        "type": "object",
        "required": ["overall_correctness", "explanation", "confidence"],
        "additionalProperties": false,
        "properties": {
            "overall_correctness": {
                "type": "string",
                "enum": ["correct", "incorrect"]
            },
            "explanation": { "type": "string" },
            "confidence": { "type": "number", "minimum": 0, "maximum": 1 }
        }
    }))
    .unwrap();
    let caps = agent::AgentCapabilities {
        self_path: "/root/review".to_string(),
        role_name: "structured_auditor".to_string(),
        role_instructions: "Audit changes.".to_string(),
        role_output: Some(custom_schema),
        registered_tools: std::collections::BTreeSet::from(["read_file".to_string()]),
        max_resident_subagents: 0,
        ..Default::default()
    };
    let prompt = agent::render_system_prompt_with_capabilities_and_agents_and_git(
        &PromptProfile::default(),
        Some(&caps),
        "",
        false,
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

    let home_repo_pkg = Path::new("/workspace/isolated_home/repo/pkg");
    let direct_repo_pkg = Path::new("/workspace/direct_repo/pkg");
    let git_empty = Path::new("/workspace/git_empty");
    let non_git = Path::new("/workspace/non_git");
    let fixture_branch = Some("feat/v1-matrix");

    let fixed_date = NaiveDate::from_ymd_opt(2026, 8, 18).unwrap();
    let catalog = agent::RoleCatalog::builtin();
    let reviewer_schema = agent::RoleOutputSchema::from_json(serde_json::json!({
        "type": "object",
        "required": ["overall_correctness", "explanation", "confidence"],
        "additionalProperties": false,
        "properties": {
            "overall_correctness": {
                "type": "string",
                "enum": ["correct", "incorrect"],
                "description": "Whether the change is correct (no bugs/blockers)"
            },
            "explanation": {
                "type": "string",
                "description": "Plain-text verdict summary, 1-3 sentences"
            },
            "confidence": {
                "type": "number",
                "minimum": 0,
                "maximum": 1,
                "description": "Verdict confidence (0.0-1.0)"
            },
            "findings": {
                "type": "array",
                "description": "Issues found, if any; omit when there are none",
                "items": {
                    "type": "object",
                    "required": [
                        "title",
                        "body",
                        "priority",
                        "confidence",
                        "file_path",
                        "line_start",
                        "line_end"
                    ],
                    "additionalProperties": false,
                    "properties": {
                        "title": {
                            "type": "string",
                            "maxLength": 80,
                            "description": "Imperative finding title"
                        },
                        "body": {
                            "type": "string",
                            "description": "One paragraph: bug, trigger condition, impact"
                        },
                        "priority": {
                            "type": "integer",
                            "minimum": 0,
                            "maximum": 3,
                            "description": "P0 blocks release, P1 fix next cycle, P2 fix eventually, P3 nice to have"
                        },
                        "confidence": {
                            "type": "number",
                            "minimum": 0,
                            "maximum": 1,
                            "description": "Confidence it is a real bug (0.0-1.0)"
                        },
                        "file_path": {
                            "type": "string",
                            "description": "Path to the affected file"
                        },
                        "line_start": {
                            "type": "integer",
                            "minimum": 1,
                            "description": "First line (1-indexed)"
                        },
                        "line_end": {
                            "type": "integer",
                            "minimum": 1,
                            "description": "Last line (1-indexed, at most 10 lines)"
                        }
                    }
                }
            }
        }
    }))
    .expect("custom output schema");
    let primary_roles: Vec<agent::AgentRole> = catalog.roles().into_iter().cloned().collect();
    let models = vec![agent::ModelOptionInfo {
        token: "v1-model".to_string(),
        reasoning_efforts: vec![protocol::ThinkingLevel::Low, protocol::ThinkingLevel::High],
    }];

    let bash_shell = tools::BackendShell::Bash {
        program: "/bin/bash".to_string(),
    };
    let sh_shell = tools::BackendShell::PosixSh {
        program: "/bin/sh".to_string(),
    };
    let unknown_shell = tools::BackendShell::Unknown;
    let native_shell = bash_shell.binary_path();
    let os_name = std::env::consts::OS;
    let render_env = |cwd, shell, os, git_branch, is_git_repo| {
        render_environment_context(&PromptEnvironment {
            cwd,
            date: fixed_date,
            shell,
            os,
            git_branch,
            is_git_repo,
        })
    };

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
        let system = render_system_prompt(
            &profile,
            true,
            "<project_instructions path=\"AGENTS.md\">\nPkg direct rule.\n</project_instructions>",
        );
        let env = render_env(direct_repo_pkg, &bash_shell, os_name, fixture_branch, true);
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
        let system = render_system_prompt(&profile, false, "");
        let env = render_env(non_git, &sh_shell, os_name, None, false);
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
        let system = render_system_prompt(&profile, false, "");
        let env = render_env(remote_cwd, &unknown_shell, "unknown", None, false);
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
            auto_wake: true,
            can_background_bash: true,
            max_resident_subagents: 4,
            wait_bounds: tools::WaitBounds::DEFAULT,
            available_roles: primary_roles.clone(),
            available_models: models.clone(),
            ..Default::default()
        };
        let system = agent::render_system_prompt_with_capabilities_and_agents_and_git(
            &profile,
            Some(&caps),
            "<project_instructions path=\"AGENTS.md\">\nDirect caps rule.\n</project_instructions>",
            true,
        );
        let env = render_env(direct_repo_pkg, &bash_shell, os_name, fixture_branch, true);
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
        let agents_text = concat!(
            "<project_instructions path=\"$HOME/.tandrio/AGENTS.md\">\nHome user rule.\n</project_instructions>\n\n",
            "<project_instructions path=\"$HOME/repo/AGENTS.md\">\nRepo root rule.\n</project_instructions>\n\n",
            "<project_instructions path=\"AGENTS.md\">\nPkg leaf rule.\n</project_instructions>",
        );
        let bundle = PromptCompiler::new(
            &profile,
            PromptEnvironment {
                cwd: home_repo_pkg,
                date: fixed_date,
                shell: &bash_shell,
                os: os_name,
                git_branch: fixture_branch,
                is_git_repo: true,
            },
        )
        .with_tool_surface(prompt_tool_surface(&bridge))
        .with_capabilities(caps)
        .with_agents_text(agents_text.to_owned())
        .compile();
        assert_eq!(bundle.initial_agents_text.as_deref(), Some(agents_text));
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
                cwd: git_empty,
                date: fixed_date,
                shell: &bash_shell,
                os: os_name,
                git_branch: Some("detached"),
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
            .with_background_policy(Default::default())
            .with_tools_config(
                tools::ToolsConfig::default()
                    .with_mode(tools::ToolsLoadMode::Catalog)
                    .with_eager(["read_file"]),
            );
        let bundle = PromptCompiler::new(
            &profile,
            PromptEnvironment {
                cwd: non_git,
                date: fixed_date,
                shell: &bash_shell,
                os: os_name,
                git_branch: None,
                is_git_repo: false,
            },
        )
        .with_tool_surface(prompt_tool_surface(&bridge))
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
                cwd: git_empty,
                date: fixed_date,
                shell: &bash_shell,
                os: os_name,
                git_branch: Some("detached"),
                is_git_repo: true,
            },
        )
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
                cwd: git_empty,
                date: fixed_date,
                shell: &bash_shell,
                os: os_name,
                git_branch: Some("detached"),
                is_git_repo: true,
            },
        )
        .with_tool_surface(prompt_tool_surface(&bridge))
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
        let remote_cwd = Path::new("/remote/workspace/app");
        let bundle = PromptCompiler::new(
            &profile,
            PromptEnvironment {
                cwd: remote_cwd,
                date: fixed_date,
                shell: &unknown_shell,
                os: "unknown",
                git_branch: None,
                is_git_repo: true,
            },
        )
        .with_tool_surface(prompt_tool_surface(&bridge))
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
        let remote_cwd = Path::new("/remote/non_git");
        let bundle = PromptCompiler::new(
            &profile,
            PromptEnvironment {
                cwd: remote_cwd,
                date: fixed_date,
                shell: &unknown_shell,
                os: "unknown",
                git_branch: None,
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

    let subagent_bridge = ToolBridge::mvp().with_background_policy(Default::default());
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
                cwd: non_git,
                date: fixed_date,
                shell: &bash_shell,
                os: os_name,
                git_branch: None,
                is_git_repo: false,
            },
        )
        .with_tool_surface(prompt_tool_surface(&subagent_bridge))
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
                cwd: non_git,
                date: fixed_date,
                shell: &bash_shell,
                os: os_name,
                git_branch: None,
                is_git_repo: false,
            },
        )
        .with_tool_surface(prompt_tool_surface(&subagent_bridge))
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
        let mvp_bridge = ToolBridge::mvp().with_background_policy(Default::default());
        let caps = agent::AgentCapabilities {
            self_path: "/root/lead".to_string(),
            role_name: "lead".to_string(),
            role_instructions: "Lead subagents.".to_string(),
            role_output: Some(reviewer_schema),
            auto_wake: false,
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
                cwd: non_git,
                date: fixed_date,
                shell: &bash_shell,
                os: os_name,
                git_branch: None,
                is_git_repo: false,
            },
        )
        .with_tool_surface(prompt_tool_surface(&mvp_bridge))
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
                cwd: non_git,
                date: fixed_date,
                shell: &bash_shell,
                os: os_name,
                git_branch: None,
                is_git_repo: false,
            },
        )
        .with_tool_surface(prompt_tool_surface(&subagent_bridge))
        .with_capabilities(base_subagent_caps.clone())
        .compile();
        assert!(
            !bundle.system_prompt.contains("# Instruction files"),
            "{name}"
        );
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
    assert!(!empty_custom.contains("# Agent Capabilities"));
    let pos_role_empty = empty_custom.find("## Role Instructions").unwrap();
    assert!(pos_sec_empty < pos_role_empty);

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
    assert!(!matching_custom.contains("# Agent Capabilities"));
    assert!(pos_sec_match < matching_custom.find("## Tools").unwrap());

    let diff_custom =
        &custom_variant_outputs["19_builder_subagent_full_different_role_instructions"];
    assert!(
        diff_custom.starts_with("Custom full subagent prompt.\n\n## Host Security Invariants"),
        "non-matching custom body must precede Host Security Invariants:\n{diff_custom}"
    );
    let pos_sec_diff = diff_custom.find("## Host Security Invariants").unwrap();
    assert!(!diff_custom.contains("# Agent Capabilities"));
    let pos_role_diff = diff_custom.find("## Role Instructions").unwrap();
    assert!(pos_sec_diff < pos_role_diff);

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
fn prompt_compiler_capabilities_only_matches_mvp_bridge() {
    use std::collections::BTreeSet;

    let tmp = tempdir().unwrap();
    let date = NaiveDate::from_ymd_opt(2026, 8, 18).unwrap();
    let shell = tools::BackendShell::Unknown;
    let profile = PromptProfile::default();
    let environment = || PromptEnvironment {
        cwd: tmp.path(),
        date,
        shell: &shell,
        os: "unknown",
        git_branch: None,
        is_git_repo: false,
    };

    let bridge = ToolBridge::mvp();
    let mut registered_tools = bridge.callable_tool_names();
    registered_tools.extend(["spawn_agent".to_string(), "send_agent_message".to_string()]);
    let caps = agent::AgentCapabilities {
        self_path: "/root".to_string(),
        role_name: "default".to_string(),
        registered_tools,
        deferred_tools: BTreeSet::from(["read_file".to_string()]),
        auto_wake: true,
        can_background_bash: true,
        max_resident_subagents: 2,
        wait_bounds: tools::WaitBounds::DEFAULT,
        ..Default::default()
    };
    let caps_only = PromptCompiler::new(&profile, environment())
        .with_capabilities(caps.clone())
        .compile();
    assert!(
        !caps_only.system_prompt.contains("# Agent Capabilities"),
        "the default MVP bridge lacks spawn_agent"
    );
    assert!(caps_only.system_prompt.contains("Explore with `read_file`"));
    assert!(caps_only.system_prompt.contains("`block_until_ms`"));
    assert!(!caps_only.system_prompt.contains("`select:<name>`"));
    assert_eq!(caps_only.initial_agents_text.as_deref(), Some(""));

    assert!(bridge.initial_agents_md_paths().is_none());
    let with_bridge = PromptCompiler::new(&profile, environment())
        .with_tool_surface(prompt_tool_surface(&bridge))
        .with_capabilities(caps)
        .compile();
    assert_eq!(caps_only, with_bridge);
    assert!(
        bridge.initial_agents_md_paths().is_none(),
        "compilation must leave the bridge unseeded"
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

#[test]
fn bg_contract_prompt_surface() {
    let bash = ToolBridge::mvp()
        .tool_definitions()
        .into_iter()
        .find(|s| s.name == "bash")
        .unwrap();
    assert!(bash
        .description
        .contains("may wake an eligible idle session"));
    assert!(!bash.description.contains("detach"));
    assert!(!bash.description.contains("Only interactive roots"));
    assert!(bash
        .description
        .contains(r#"{"answer":"...","retain_task_ids":["b-42"]}"#));
    assert!(bash
        .description
        .contains("every listed ID exactly once and no others"));
    assert!(bash.description.contains("Retained tasks remain pending"));
    assert!(!bash.description.contains("Service handoff is unavailable"));
    let child = ToolBridge::mvp().with_background_policy(tools::BackgroundTaskPolicy {
        can_background_bash: true,
        auto_wake: false,
        finish_policy: tools::FinishPolicy::ChildBlock,
    });
    let spec = child.snapshot().get("bash").unwrap().tool.definition();
    assert!(spec.description.contains("Never submit early"));
    assert!(spec.description.contains("hand them off individually"));
    assert!(!spec.description.contains("retain_task_ids"));
    assert!(!spec.description.contains("host authorization"));
    let kill = child.snapshot().get("kill_task").unwrap().tool.definition();
    assert!(kill.description.contains("current owner"));
    assert!(kill.description.contains("close a healthy service"));
    assert!(kill.description.contains("fresh request"));
    assert!(!kill.description.contains("authorization"));
    assert!(kill.description.contains("stop only a confirmed hang"));
    assert_eq!(kill.parameters["properties"].as_object().unwrap().len(), 1);
    assert!(kill.parameters["properties"].get("task_id").is_some());
    assert!(bash.parameters["properties"].get("handoff").is_none());
    assert!(bash.description.contains("30000"));
    let fg = ToolBridge::mvp().with_can_background_bash(false);
    let spec = fg
        .tool_definitions()
        .into_iter()
        .find(|s| s.name == "bash")
        .unwrap();
    assert!(!spec.description.contains("detach"));
    assert!(!spec.description.contains("retain_task_ids"));
    assert!(!spec.description.contains("block_until_ms"));
}
