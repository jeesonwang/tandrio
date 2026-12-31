use std::collections::BTreeSet;
use std::ops::Range;

use protocol::{ENVIRONMENT_CONTEXT_CLOSE_TAG, ENVIRONMENT_CONTEXT_OPEN_TAG};
use skills::SkillCatalog;
use tools::BackendShell;

use crate::builder::{PartKind, PromptEnvironment, PromptSpan, PromptToolSurface};
pub use crate::config::DEFAULT_MVP_PROMPT_TOOLS;
use crate::config::{InteractionMode, PromptAudience, PromptProfile, SystemPromptBase};
use crate::roles::AgentCapabilities;

const INSTRUCTION_FILES_HINT: &str =
    "Tandrio automatically lists nested instruction files it discovers. \
    Do not search for instruction files or re-read inlined files for guidance.";

/// Built-in system prompt body (`templates/prompt.md`).
pub const BUILTIN_SYSTEM_PROMPT: &str = include_str!("../templates/prompt.md");

/// Built-in subagent system prompt body (`templates/subagent_prompt.md`).
pub const SUBAGENT_SYSTEM_PROMPT: &str = include_str!("../templates/subagent_prompt.md");

pub const SKILL_CATALOG_BEGIN: &str = "<skill_catalog>";
pub const SKILL_CATALOG_END: &str = "</skill_catalog>";

pub const SKILL_CATALOG_INSTRUCTIONS: &str =
    "Use `load_skill` to invoke a skill by its exact name below.";

pub fn render_skill_catalog(catalog: &SkillCatalog) -> String {
    match catalog.model_listing() {
        Ok(listing) if !listing.is_empty() => format!(
            "{SKILL_CATALOG_INSTRUCTIONS}\n\n\
             {SKILL_CATALOG_BEGIN}\n{listing}{SKILL_CATALOG_END}"
        ),
        _ => String::new(),
    }
}

fn xml_text(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn xml_attr(value: &str) -> String {
    xml_text(value).replace('"', "&quot;")
}

fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    if max_bytes >= s.len() {
        return s.len();
    }
    let mut idx = max_bytes;
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn shell_tag_value(shell: &BackendShell) -> &str {
    match shell {
        BackendShell::Bash { program } | BackendShell::PosixSh { program } => program.as_str(),
        BackendShell::Unknown => "unknown",
    }
}

/// Render pre-resolved environment inputs as the separate environment context message.
pub fn render_environment_context(environment: &PromptEnvironment<'_>) -> String {
    let mut body = format!(
        "<cwd>{}</cwd>\n<os>{}</os>\n<shell>{}</shell>\n<current_date>{}</current_date>",
        xml_text(&environment.cwd.display().to_string()),
        xml_text(environment.os),
        xml_text(shell_tag_value(environment.shell)),
        environment.date.format("%Y-%m-%d"),
    );
    if let Some(branch) = environment.git_branch {
        body.push_str(&format!("\n<git_branch>{}</git_branch>", xml_text(branch)));
    }
    format!("{ENVIRONMENT_CONTEXT_OPEN_TAG}\n{body}\n{ENVIRONMENT_CONTEXT_CLOSE_TAG}")
}

fn default_builtin_tools() -> BTreeSet<String> {
    DEFAULT_MVP_PROMPT_TOOLS
        .iter()
        .map(|name| (*name).to_string())
        .collect()
}

fn default_prompt_tool_surface(profile: &PromptProfile) -> PromptToolSurface {
    let active_names = default_builtin_tools();
    PromptToolSurface {
        callable_names: active_names.clone(),
        active_names,
        background_policy: tools::BackgroundTaskPolicy {
            can_background_bash: true,
            auto_wake: profile.interaction_mode != InteractionMode::Headless,
            service_handoff: false,
            finish_policy: if profile.interaction_mode == InteractionMode::Headless {
                tools::FinishPolicy::HeadlessBlock
            } else {
                tools::FinishPolicy::InteractiveRoot
            },
        },
        ..PromptToolSurface::default()
    }
}

fn format_backtick_list(items: &[&str]) -> String {
    match items {
        [] => String::new(),
        [a] => format!("`{a}`"),
        [a, b] => format!("`{a}` and `{b}`"),
        [head @ .., last] => {
            let prefix = head
                .iter()
                .map(|item| format!("`{item}`"))
                .collect::<Vec<_>>()
                .join(", ");
            format!("{prefix}, and `{last}`")
        }
    }
}

fn render_host_security_invariants_section() -> String {
    format!(
        "## Host Security Invariants\n\n{}",
        protocol::HOST_SECURITY_INVARIANTS
    )
}

fn render_git_section(audience: PromptAudience, interaction_mode: InteractionMode) -> String {
    let unexpected = match (audience, interaction_mode) {
        (PromptAudience::Subagent, _) => {
            "Preserve unexpected changes and report conflicts to the parent agent."
        }
        (_, InteractionMode::Headless) => {
            "Preserve unexpected changes. Continue independent work and report any conflicts in your final response."
        }
        _ => "Preserve unexpected changes. If they conflict with your work, stop and ask how to proceed.",
    };
    format!(
        "## Git\n\n\
         When working in a git repository (which may have uncommitted changes):\n\n\
         - Never revert changes you did not make unless the user explicitly asks.\n\
         - Do not amend, commit, or create branches unless asked.\n\
         - Never run destructive commands (`git reset --hard`, `git checkout --`, `git push --force`) unless the user specifically requests them.\n\
         - {unexpected}"
    )
}

fn render_tools_section(
    audience: PromptAudience,
    interaction_mode: InteractionMode,
    active_tools: &BTreeSet<String>,
    deferred_tools: &BTreeSet<String>,
    policy: tools::BackgroundTaskPolicy,
) -> String {
    let mut bullets = Vec::new();
    match (audience, interaction_mode) {
        (PromptAudience::Subagent, _) => bullets.push(
            "- Never ask the user directly. Return decisions, missing authorization and blockers to the parent agent.".to_string(),
        ),
        (_, InteractionMode::Headless) => {
            bullets.push("- Non-interactive headless run: no user reply can follow this turn. Never ask questions or wait for user confirmation. Make safe assumptions and report blockers, including missing authorization.".to_string());
            if active_tools.contains("spawn_agent") || deferred_tools.contains("spawn_agent") {
                bullets.push("- Ending this turn stops unfinished subagents and causes a nonzero exit. Collect all required results before answering. If the user prohibits waiting, explain that background delegation requires an interactive session.".to_string());
            }
        }
        (_, InteractionMode::Interactive | InteractionMode::Acp) => {
            if interaction_mode == InteractionMode::Acp {
                bullets.push("- ACP host mode: the host client relays approvals, file operations, and user interactions.".to_string());
            }
            let ask = if active_tools.contains("ask_user") || deferred_tools.contains("ask_user") {
                "Use `ask_user` for clarification only, never for permissions or secrets."
            } else {
                "Ask in chat."
            };
            bullets.push(format!(
                "- Check available context first and make safe assumptions. Ask when only the user can decide and the answer changes your approach. {ask}"
            ));
            bullets.push("- If required authorization is missing, explain the impact and request confirmation in chat before acting.".to_string());
            bullets.push("- During long tasks, briefly report meaningful progress and changes of plan between tool calls.".to_string());
        }
    }
    bullets.push("- Diagnose errors before retrying. Fix the cause or try another permitted approach. Do not repeat a failed call unchanged or abandon viable work after one failure.".to_string());
    let has_bash = active_tools.contains("bash");
    let deferred_bash = deferred_tools.contains("bash");
    if has_bash || deferred_bash {
        let mut guidance = format!("- {}", policy.guidance());
        if policy.can_background_bash {
            if deferred_bash {
                guidance.push_str(" Bash waits 30000 ms (30 seconds) by default before moving a running command to the background.");
            }
            if deferred_bash
                || deferred_tools.contains("get_task_output")
                || deferred_tools.contains("kill_task")
            {
                guidance.push_str(
                    " Review deferred tools with tool_search and invoke them through tool_call.",
                );
            }
            if deferred_tools.contains("get_task_output") {
                guidance.push_str(
                    " For ordinary tasks, wait with get_task_output and inspect the exit status.",
                );
            }
        }
        bullets.push(guidance);
    } else if !policy.auto_wake {
        bullets.push(format!("- {}", policy.wake_guidance()));
    }
    let explore_tools = [
        ("read_file", "`cat`/`head`/`tail`"),
        ("list_dir", "`ls`/`find`"),
        ("grep", "`grep`"),
    ];
    if explore_tools
        .iter()
        .any(|(name, _)| active_tools.contains(*name) || deferred_tools.contains(*name))
    {
        bullets.push("- Batch independent reads and searches in parallel. Wait for prerequisites before dependent calls.".to_string());
    }

    let (explore, commands): (Vec<_>, Vec<_>) = explore_tools
        .into_iter()
        .filter(|(name, _)| active_tools.contains(*name))
        .unzip();
    if !explore.is_empty() {
        let tools = format_backtick_list(&explore);
        bullets.push(if has_bash {
            format!(
                "- Explore with {tools} instead of {} in the shell.",
                commands.join("/")
            )
        } else {
            format!("- Explore with {tools}.")
        });
    }

    let has_edit = active_tools.contains("edit_file");
    let has_write = active_tools.contains("write_file");
    let mut file_actions = Vec::new();
    if has_edit {
        file_actions.push("`edit_file` for edits");
    }
    if has_write {
        file_actions.push("`write_file` to create or overwrite files");
    }
    if has_bash && !file_actions.is_empty() {
        bullets.push(format!(
            "- To keep changes reviewable and guarded, use {} instead of `sed`, `awk`, heredocs, or `echo` redirection.",
            file_actions.join(" and ")
        ));
    }

    if has_write && active_tools.contains("read_file") {
        bullets.push("- Before overwriting existing text with `write_file`, you need a visible `read_file` result, valid file attachment or confirmed `write_file`. A partial read counts. The normalized file hash must still match. Re-read after changes.".to_string());
    }

    if has_bash {
        if active_tools.contains("read_file") {
            bullets.push("- If a long line is truncated, use `bash` to inspect a slice only when permitted. Search results and shell output do not count as prior reads.".to_string());
        }
        if policy.can_background_bash {
            bullets.push(
                "- Use `bash` only when a real shell is required. Never use shell output (`echo`, `printf`) to talk to the user; reply directly."
                    .to_string(),
            );
            let mut long_jobs = "- `bash` waits up to 30 seconds by default before moving a running command to the background. Set `block_until_ms` to change the wait (default `30000`) or use `0` to start in the background immediately.".to_string();
            if active_tools.contains("get_task_output") {
                long_jobs.push_str(" Use `get_task_output` to inspect output.");
            }
            if active_tools.contains("kill_task") {
                long_jobs.push_str(" Use `kill_task` to stop a task.");
            }
            bullets.push(long_jobs);
            bullets.push(
                "- File tools run immediately without waiting for background jobs; check completion before reading files a background job is still writing."
                    .to_string(),
            );
        } else {
            bullets.push(
                "- Use `bash` only when a real shell is required (foreground only). Never use shell output (`echo`, `printf`) to talk to the user; reply directly."
                    .to_string(),
            );
        }
        bullets.push(
            "- When a specialized tool exists for an action, use it instead of shell.".to_string(),
        );
    }

    format!("## Tools\n\n{}", bullets.join("\n"))
}

fn render_agents_md_section(agents: &str) -> String {
    format!("# Instruction files\n\n{agents}\n\n{INSTRUCTION_FILES_HINT}")
}

fn append_rendered_part(
    out: &mut String,
    spans: &mut Vec<PromptSpan>,
    kind: PartKind,
    label: &str,
    text: &str,
    local_spans: &[PromptSpan],
) {
    let start = out.len();
    if !spans.is_empty() {
        out.push_str("\n\n");
    }
    let content_start = out.len();
    out.push_str(text);
    if local_spans.is_empty() {
        spans.push(PromptSpan {
            bytes: start..out.len(),
            kind,
            label: label.to_owned(),
        });
        return;
    }
    for (index, local) in local_spans.iter().enumerate() {
        let local_start = if index == 0 && local.bytes.start == 0 {
            start
        } else {
            content_start + local.bytes.start
        };
        spans.push(PromptSpan {
            bytes: local_start..content_start + local.bytes.end,
            kind: local.kind,
            label: local.label.clone(),
        });
    }
}

fn agents_section_with_spans(
    agents: &str,
    ranges: &[(String, Range<usize>)],
) -> (String, Vec<PromptSpan>) {
    let text = render_agents_md_section(agents);
    if agents.is_empty() || ranges.is_empty() {
        return (
            text.clone(),
            vec![PromptSpan {
                bytes: 0..text.len(),
                kind: PartKind::Project,
                label: "Instruction #1".to_owned(),
            }],
        );
    }

    let prefix_len = "# Instruction files\n\n".len();
    let mut local = vec![PromptSpan {
        bytes: 0..prefix_len,
        kind: PartKind::Project,
        label: "Instruction #1".to_owned(),
    }];
    let mut cursor = 0usize;
    for (index, (label, range)) in ranges.iter().enumerate() {
        if range.start < cursor || range.end > agents.len() || range.start > range.end {
            return (
                text.clone(),
                vec![PromptSpan {
                    bytes: 0..text.len(),
                    kind: PartKind::Project,
                    label: "Instruction #1".to_owned(),
                }],
            );
        }
        if range.start > cursor {
            local.push(PromptSpan {
                bytes: prefix_len + cursor..prefix_len + range.start,
                kind: PartKind::Project,
                label: format!("Instruction #{}", index + 1),
            });
        }
        local.push(PromptSpan {
            bytes: prefix_len + range.start..prefix_len + range.end,
            kind: PartKind::Project,
            label: label.clone(),
        });
        cursor = range.end;
    }
    if cursor < agents.len() {
        local.push(PromptSpan {
            bytes: prefix_len + cursor..prefix_len + agents.len(),
            kind: PartKind::Project,
            label: format!("Instruction #{}", local.len() + 1),
        });
    }
    let suffix_start = prefix_len + agents.len();
    if suffix_start < text.len() {
        local.push(PromptSpan {
            bytes: suffix_start..text.len(),
            kind: PartKind::Project,
            label: format!("Instruction #{}", local.len() + 1),
        });
    }
    (text, local)
}

fn join_prompt_parts(parts: Vec<(PartKind, String, Vec<PromptSpan>)>) -> (String, Vec<PromptSpan>) {
    let mut out = String::new();
    let mut spans = Vec::new();
    for (kind, text, local_spans) in parts {
        append_rendered_part(
            &mut out,
            &mut spans,
            kind,
            "System prompt",
            &text,
            &local_spans,
        );
    }
    (out, spans)
}

/// Render the system prompt with the default prompt tool surface and explicit instructions.
pub fn render_system_prompt(profile: &PromptProfile, is_git_repo: bool, agents: &str) -> String {
    let tool_surface = default_prompt_tool_surface(profile);
    render_system_prompt_with_tools_and_agents_and_git(
        profile,
        PromptAudience::Primary,
        &tool_surface,
        is_git_repo,
        agents,
    )
}

#[allow(clippy::too_many_arguments)]
fn render_base_and_agents_parts_with_spans(
    profile: &PromptProfile,
    audience: PromptAudience,
    active_tools: &BTreeSet<String>,
    deferred_tools: &BTreeSet<String>,
    policy: tools::BackgroundTaskPolicy,
    is_git_repo: bool,
    agents: &str,
    agent_ranges: &[(String, Range<usize>)],
) -> Vec<(PartKind, String, Vec<PromptSpan>)> {
    let mut parts = Vec::new();
    match &profile.base {
        SystemPromptBase::Builtin => {
            let base = match audience {
                PromptAudience::Primary => BUILTIN_SYSTEM_PROMPT,
                PromptAudience::Subagent => SUBAGENT_SYSTEM_PROMPT,
            };
            parts.push((PartKind::System, base.trim_end().to_string(), Vec::new()));
        }
        SystemPromptBase::Custom(custom) => {
            if !custom.trim().is_empty() {
                parts.push((PartKind::System, custom.trim().to_string(), Vec::new()));
            }
            parts.push((
                PartKind::System,
                render_host_security_invariants_section(),
                Vec::new(),
            ));
        }
    }
    if is_git_repo {
        parts.push((
            PartKind::System,
            render_git_section(audience, profile.interaction_mode),
            Vec::new(),
        ));
    }
    parts.push((
        PartKind::System,
        render_tools_section(
            audience,
            profile.interaction_mode,
            active_tools,
            deferred_tools,
            policy,
        ),
        Vec::new(),
    ));
    if profile.include_agents_md && !agents.is_empty() {
        let (text, spans) = agents_section_with_spans(agents, agent_ranges);
        parts.push((PartKind::Project, text, spans));
    }
    parts
}

pub(crate) fn render_system_prompt_with_tools_and_agents_and_git(
    profile: &PromptProfile,
    audience: PromptAudience,
    tool_surface: &PromptToolSurface,
    is_git_repo: bool,
    agents: &str,
) -> String {
    render_system_prompt_with_tools_and_agents_and_git_with_ranges(
        profile,
        audience,
        tool_surface,
        is_git_repo,
        agents,
        &[],
    )
    .0
}

pub(crate) fn render_system_prompt_with_tools_and_agents_and_git_with_ranges(
    profile: &PromptProfile,
    audience: PromptAudience,
    tool_surface: &PromptToolSurface,
    is_git_repo: bool,
    agents: &str,
    agent_ranges: &[(String, Range<usize>)],
) -> (String, Vec<PromptSpan>) {
    let can_background_bash = tool_surface.background_policy.can_background_bash
        && tool_surface.callable_names.contains("bash");
    join_prompt_parts(render_base_and_agents_parts_with_spans(
        profile,
        audience,
        &tool_surface.active_names,
        &tool_surface.hidden_deferred_names,
        tools::BackgroundTaskPolicy {
            can_background_bash,
            ..tool_surface.background_policy
        },
        is_git_repo,
        agents,
        agent_ranges,
    ))
}

fn effective_registered_tools(caps: &AgentCapabilities) -> BTreeSet<String> {
    caps.registered_tools
        .iter()
        .filter(|t| t.as_str() != "spawn_agent" || caps.max_resident_subagents > 0)
        .cloned()
        .collect()
}

fn split_surface_tools(
    caps: &AgentCapabilities,
    effective_registered: &BTreeSet<String>,
) -> (BTreeSet<String>, BTreeSet<String>) {
    let deferred: BTreeSet<String> = effective_registered
        .intersection(&caps.deferred_tools)
        .cloned()
        .collect();
    let active: BTreeSet<String> = effective_registered
        .difference(&deferred)
        .cloned()
        .collect();
    (active, deferred)
}

pub const MAX_AVAILABLE_ROLES_PROMPT_BYTES: usize = 8 * 1024;

fn escape_prompt_inline_bounded(raw: &str, max_bytes: usize) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|ch| *ch != '`')
        .map(|ch| {
            if crate::roles::is_unsafe_prompt_control(ch) {
                ' '
            } else {
                ch
            }
        })
        .collect();
    let trimmed = cleaned.trim();
    let mut out = String::with_capacity(trimmed.len().min(max_bytes));
    for ch in trimmed.chars() {
        let piece_len = match ch {
            '<' | '>' => 4,
            _ => ch.len_utf8(),
        };
        if out.len().saturating_add(piece_len) > max_bytes {
            break;
        }
        match ch {
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out.trim_end().to_string()
}

fn sanitize_prompt_inline_token(raw: &str, max_bytes: usize) -> String {
    escape_prompt_inline_bounded(raw, max_bytes)
}

fn render_capabilities_section(
    caps: &AgentCapabilities,
    profile: &PromptProfile,
    can_delegate: bool,
) -> String {
    let mut sections = Vec::new();
    if can_delegate {
        let mut lines = vec![
            "# Agent Capabilities".to_string(),
            String::new(),
            "In a full-history fork, follow the latest host `<fork_context>` for your identity, role, task and restrictions. Inherited paths refer to the parent.".to_string(),
        ];
        if !caps.available_roles.is_empty() {
            lines.push(String::new());
            lines.push("- Available roles:".to_string());
            const OMITTED_RESERVE: usize = 96;
            let mut roles_bytes = 0usize;
            for (idx, role) in caps.available_roles.iter().enumerate() {
                let single_line_desc = escape_prompt_inline_bounded(
                    &crate::roles::sanitize_role_description(&role.description),
                    crate::roles::MAX_ROLE_DESCRIPTION_BYTES,
                );
                let safe_name =
                    sanitize_prompt_inline_token(&role.name, crate::roles::MAX_ROLE_MODEL_BYTES);
                let mut line = format!("  - `{safe_name}`: {single_line_desc}");
                let mut role_notes = Vec::new();
                if let Some(effort) = role.default_reasoning_effort {
                    role_notes.push(format!("default reasoning: `{}`", effort.as_str()));
                }
                if let Some(fork_turns) = role.fork_turns {
                    let token = match fork_turns {
                        tools::ForkTurns::All => "all",
                        tools::ForkTurns::None => "none",
                    };
                    role_notes.push(format!("fork_turns: `{token}`"));
                }
                if crate::normalize_role_model(role.default_model.as_deref()).is_some() {
                    role_notes.push("omit `model`".to_string());
                }
                if role.output.is_some() {
                    role_notes.push("output: structured JSON".to_string());
                }
                if !role_notes.is_empty() {
                    line.push_str(&format!(" ({})", role_notes.join(", ")));
                }
                let next_bytes = roles_bytes.saturating_add(line.len()).saturating_add(1);
                let has_more = idx + 1 < caps.available_roles.len();
                let limit = if has_more {
                    MAX_AVAILABLE_ROLES_PROMPT_BYTES.saturating_sub(OMITTED_RESERVE)
                } else {
                    MAX_AVAILABLE_ROLES_PROMPT_BYTES
                };
                if next_bytes > limit && idx > 0 {
                    let remaining = caps.available_roles.len() - idx;
                    lines.push(format!(
                        "  - (... {remaining} additional roles omitted due to prompt budget)"
                    ));
                    break;
                }
                roles_bytes = next_bytes;
                lines.push(line);
            }
        }
        sections.push(lines.join("\n"));
    }
    let instructions = caps.role_instructions.trim();
    let custom_matches_instructions = matches!(
        &profile.base,
        SystemPromptBase::Custom(custom) if custom.trim() == instructions
    );
    if !instructions.is_empty() && !custom_matches_instructions {
        sections.push(format!("## Role Instructions\n\n{instructions}"));
    }
    if let Some(schema) = &caps.role_output {
        sections.push(format!(
            "## Structured Output Format\n\nReturn only a JSON value that matches this JSON Schema, with no surrounding prose or Markdown fences.\n\n{}",
            schema.render_summary()
        ));
    }
    sections.join("\n\n")
}

fn render_multiagent_section(
    caps: &AgentCapabilities,
    active_tools: &BTreeSet<String>,
    deferred_tools: &BTreeSet<String>,
) -> Option<String> {
    let mut tool_bullets = Vec::new();
    for (name, guidance) in [
        ("spawn_agent", "start an independent task and keep its returned path."),
        ("send_agent_message", "use `queue` for follow-ups, `steer` to redirect or `note` for information. Target `/root` accepts only `note`."),
        ("wait_agent", "wait for messages or direct children. Check results before concluding."),
        ("interrupt_agent", "cancel a non-root agent's current turn when it has no active commands, and drop pending `queue` and `steer` messages. Keep notes, agent state and background tasks. Returns `previous_status` and `dropped_followups`."),
        ("list_agents", "check status or inspect a truncated result with `path_prefix` set to the sender path. Verify the turn ID and truncation flag."),
    ] {
        let label = if active_tools.contains(name) {
            ""
        } else if deferred_tools.contains(name) {
            " (deferred)"
        } else {
            continue;
        };
        tool_bullets.push(format!("- `{name}`{label}: {guidance}"));
    }
    if tool_bullets.is_empty() {
        return None;
    }
    let mut sections = vec!["# Multi-Agent Coordination".to_string()];
    if active_tools.contains("spawn_agent") || deferred_tools.contains("spawn_agent") {
        sections.push(
            tools::SpawnAgentTool::DELEGATION_POLICY
                .trim_end()
                .to_string(),
        );
        sections.push(format!(
            "Limit of {} resident subagents includes pending reservations.",
            caps.max_resident_subagents
        ));
    }
    let path = sanitize_prompt_inline_token(&caps.self_path, caps.self_path.len());
    sections.push(format!(
        "Your canonical path in this agent tree is `{path}`. Canonical paths start at `/root` (e.g. `/root/build`). Relative targets resolve under your path."
    ));
    sections.push(tool_bullets.join("\n"));
    let shell_isolation = if active_tools.contains("wait_agent")
        || deferred_tools.contains("wait_agent")
    {
        "- Per-session shell isolation: shell state and bare task IDs are local to each agent. `wait_agent` does not wait for background shell tasks. Wait for the child's report. Qualified child task IDs are read-only. Only the owner diagnoses stalls, stops confirmed hangs with the bare task ID and verifies the result."
    } else {
        "- Per-session shell isolation: shell state and bare task IDs are local to each agent."
    };

    sections.push(format!(
        "- Shared workspace: all agents in this tree operate in the same project directory. Assign disjoint files and avoid conflicting builds.\n{shell_isolation}"
    ));
    Some(sections.join("\n\n"))
}

/// Render the system prompt for the supplied capabilities, instructions, and Git status.
pub fn render_system_prompt_with_capabilities_and_agents_and_git(
    profile: &PromptProfile,
    capabilities: Option<&AgentCapabilities>,
    agents: &str,
    is_git_repo: bool,
) -> String {
    render_system_prompt_with_capabilities_and_agents_and_git_with_ranges(
        profile,
        capabilities,
        agents,
        is_git_repo,
        &[],
    )
    .0
}

pub fn render_system_prompt_with_capabilities_and_agents_and_git_with_ranges(
    profile: &PromptProfile,
    capabilities: Option<&AgentCapabilities>,
    agents: &str,
    is_git_repo: bool,
    agent_ranges: &[(String, Range<usize>)],
) -> (String, Vec<PromptSpan>) {
    let Some(caps) = capabilities else {
        let tool_surface = default_prompt_tool_surface(profile);
        return render_system_prompt_with_tools_and_agents_and_git_with_ranges(
            profile,
            PromptAudience::Primary,
            &tool_surface,
            is_git_repo,
            agents,
            agent_ranges,
        );
    };

    let effective_registered = effective_registered_tools(caps);
    let (active_tools, deferred_tools) = split_surface_tools(caps, &effective_registered);
    let can_delegate =
        active_tools.contains("spawn_agent") || deferred_tools.contains("spawn_agent");
    let audience = if caps.self_path == "/root" {
        PromptAudience::Primary
    } else {
        PromptAudience::Subagent
    };

    let mut parts = render_base_and_agents_parts_with_spans(
        profile,
        audience,
        &active_tools,
        &deferred_tools,
        tools::BackgroundTaskPolicy {
            can_background_bash: caps.can_background_bash,
            auto_wake: caps.auto_wake,
            service_handoff: caps.service_handoff,
            finish_policy: if caps.self_path != "/root" {
                tools::FinishPolicy::ChildBlock
            } else if profile.interaction_mode == InteractionMode::Headless {
                tools::FinishPolicy::HeadlessBlock
            } else {
                tools::FinishPolicy::InteractiveRoot
            },
        },
        is_git_repo,
        agents,
        agent_ranges,
    );
    let capabilities = render_capabilities_section(caps, profile, can_delegate);
    if !capabilities.is_empty() {
        parts.push((PartKind::System, capabilities, Vec::new()));
    }
    if let Some(coord_section) = render_multiagent_section(caps, &active_tools, &deferred_tools) {
        parts.push((PartKind::System, coord_section, Vec::new()));
    }
    join_prompt_parts(parts)
}

const FORK_BOUNDARY_TASK_PREVIEW_MAX_BYTES: usize = 2048;

pub fn render_fork_boundary_message(
    agent_path: &str,
    session_id: &str,
    role_name: &str,
    initial_task: &str,
) -> String {
    render_fork_boundary_message_with_restrictions(
        agent_path,
        session_id,
        role_name,
        initial_task,
        None,
    )
}

pub fn render_fork_boundary_message_with_restrictions(
    agent_path: &str,
    session_id: &str,
    role_name: &str,
    initial_task: &str,
    execution_restrictions: Option<&str>,
) -> String {
    let task_preview = if initial_task.len() <= FORK_BOUNDARY_TASK_PREVIEW_MAX_BYTES {
        initial_task.to_string()
    } else {
        let end = floor_char_boundary(initial_task, FORK_BOUNDARY_TASK_PREVIEW_MAX_BYTES);
        format!(
            "{}... [truncated; full task follows in the trailing followup message]",
            &initial_task[..end]
        )
    };
    let restrictions_line = execution_restrictions
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!("\n         - Execution restrictions: {}", xml_text(s)))
        .unwrap_or_default();

    format!(
        "<fork_context agent_path=\"{}\" session_id=\"{}\" role=\"{}\">\n\
         Inherited parent conversation history ends at this spawn point; everything after this block belongs to this child session.\n\n\
         - Child agent path: {}\n\
         - Session ID: {}\n\
         - Role: {}\n\
         - Initial task: {}{}\n\n\
         Note: Inherited tool calls are read-only historical context; live tool sessions and process handles are not inherited. Any inherited tool call whose result appears as \"interrupted\" may still be running in the parent session — \"interrupted\" only marks the fork cutoff, not a failure in the parent.\n\
         </fork_context>",
        xml_attr(agent_path),
        xml_attr(session_id),
        xml_attr(role_name),
        xml_text(agent_path),
        xml_text(session_id),
        xml_text(role_name),
        xml_text(&task_preview),
        restrictions_line,
    )
}

#[cfg(test)]
mod edit_prompt_tests {
    use super::*;

    #[test]
    fn prompt_spans_cover_exact_join() {
        let mut out = String::new();
        let mut spans = Vec::new();
        append_rendered_part(&mut out, &mut spans, PartKind::System, "Base", "abc", &[]);
        append_rendered_part(
            &mut out,
            &mut spans,
            PartKind::Project,
            "AGENTS.md",
            "中",
            &[],
        );
        assert_eq!(out, "abc\n\n中");
        assert_eq!(spans[0].bytes, 0..3);
        assert_eq!(spans[1].bytes, 3..8);
    }

    #[test]
    fn rendered_prompt_spans_cover_agents_without_changing_text() {
        let profile = PromptProfile::default();
        let (with_ranges, spans) =
            render_system_prompt_with_capabilities_and_agents_and_git_with_ranges(
                &profile,
                None,
                "abc",
                false,
                &[("AGENTS.md".into(), 0..3)],
            );
        let without_ranges = render_system_prompt(&profile, false, "abc");
        assert_eq!(with_ranges, without_ranges);
        assert_eq!(spans.first().map(|span| span.bytes.start), Some(0));
        assert_eq!(
            spans.last().map(|span| span.bytes.end),
            Some(with_ranges.len())
        );
        for pair in spans.windows(2) {
            assert_eq!(pair[0].bytes.end, pair[1].bytes.start);
        }
        assert!(spans.iter().any(|span| span.label == "AGENTS.md"));
    }

    #[test]
    fn shell_alternatives_match_active_file_tools() {
        let render = |names: &[&str]| {
            render_tools_section(
                PromptAudience::Primary,
                InteractionMode::Interactive,
                &names.iter().map(|name| name.to_string()).collect(),
                &BTreeSet::new(),
                Default::default(),
            )
        };
        let reader = render(&["bash", "read_file"]);
        assert!(
            reader.contains("Explore with `read_file` instead of `cat`/`head`/`tail` in the shell")
        );
        assert!(!reader.contains("heredocs"));

        let editor = render(&["bash", "edit_file"]);
        assert!(editor.contains(
            "`edit_file` for edits instead of `sed`, `awk`, heredocs, or `echo` redirection"
        ));
        assert!(!editor.contains("`write_file`"));

        let writer = render(&["bash", "write_file"]);
        assert!(writer.contains("`write_file` to create or overwrite files instead of `sed`"));
        assert!(!writer.contains("`edit_file`"));

        let no_shell = render(&["read_file", "edit_file", "write_file"]);
        assert!(!no_shell.contains("`cat`"));
        assert!(!no_shell.contains("heredocs"));
    }

    #[test]
    fn prompt_limits_prior_read_guidance_to_overwrites() {
        for (names, overwrite) in [
            (vec!["read_file"], false),
            (vec!["edit_file"], false),
            (vec!["write_file", "edit_file"], false),
            (vec!["read_file", "write_file"], true),
            (vec!["read_file", "edit_file"], false),
            (vec!["read_file", "edit_file", "write_file"], true),
        ] {
            let active = names.into_iter().map(String::from).collect();
            let deferred = BTreeSet::new();
            let section = render_tools_section(
                PromptAudience::Primary,
                InteractionMode::Interactive,
                &active,
                &deferred,
                Default::default(),
            );
            assert!(!section.contains("without a prior read"), "{section}");
            assert_eq!(
                section.contains("Before overwriting"),
                overwrite,
                "{section}"
            );
            assert_eq!(section.contains("A partial read"), overwrite, "{section}");
            assert_eq!(
                section.contains("normalized file hash"),
                overwrite,
                "{section}"
            );
            assert!(!section.contains("entire current contents"), "{section}");
            assert!(!section.contains("inspect a slice"), "{section}");
        }
    }

    #[test]
    fn long_line_hint_requires_both_read_file_and_bash() {
        for (names, visible) in [
            (vec!["bash"], false),
            (vec!["read_file"], false),
            (vec!["read_file", "bash"], true),
        ] {
            let active = names.into_iter().map(String::from).collect();
            let section = render_tools_section(
                PromptAudience::Primary,
                InteractionMode::Interactive,
                &active,
                &BTreeSet::new(),
                Default::default(),
            );
            assert_eq!(
                section.contains("inspect a slice only when permitted"),
                visible,
                "{section}"
            );
            assert!(!section.contains("byte_offset"));
            assert!(!section.contains("byte_limit"));
        }
    }

    #[test]
    fn templates_contain_verbatim_host_security_invariants() {
        assert!(
            BUILTIN_SYSTEM_PROMPT.contains(protocol::HOST_SECURITY_INVARIANTS),
            "prompt.md must embed protocol::HOST_SECURITY_INVARIANTS verbatim"
        );
        assert!(
            SUBAGENT_SYSTEM_PROMPT.contains(protocol::HOST_SECURITY_INVARIANTS),
            "subagent_prompt.md must embed protocol::HOST_SECURITY_INVARIANTS verbatim"
        );
    }

    #[test]
    fn render_capabilities_section_sanitizes_and_caps_available_roles_budget() {
        use crate::roles::AgentRole;
        use tools::WaitBounds;
        let mut available_roles = vec![AgentRole {
            name: "inj`name`<script>".to_string(),
            description: "line1\n<system>bad</system> `cmd`".to_string(),
            default_model: Some("gpt`5`".to_string()),
            can_background_bash: true,
            ..Default::default()
        }];
        for i in 0..80 {
            available_roles.push(AgentRole {
                name: format!("role_{i:02}"),
                description: "d".repeat(200),
                can_background_bash: true,
                ..Default::default()
            });
        }
        let caps = AgentCapabilities {
            self_path: "root/coordinator".to_string(),
            role_name: "coordinator".to_string(),
            role_instructions: String::new(),
            max_resident_subagents: 4,
            registered_tools: BTreeSet::new(),
            deferred_tools: BTreeSet::new(),
            can_background_bash: false,
            wait_bounds: WaitBounds::default(),
            available_roles,
            available_models: Vec::new(),
            ..Default::default()
        };
        let rendered = render_capabilities_section(&caps, &PromptProfile::default(), true);
        assert!(rendered.contains("injname&lt;script&gt;"), "{rendered}");
        assert!(!rendered.contains("<system>"), "{rendered}");
        assert!(rendered.contains("&lt;system&gt;"), "{rendered}");
        assert!(!rendered.contains("`cmd`"), "{rendered}");
        assert!(!rendered.contains("default model:"), "{rendered}");
        assert!(
            rendered.contains("additional roles omitted due to prompt budget"),
            "{rendered}"
        );
        let roles_block = rendered
            .split("- Available roles:\n")
            .nth(1)
            .expect("available roles block");
        assert!(
            roles_block.len() <= MAX_AVAILABLE_ROLES_PROMPT_BYTES + 128,
            "roles block unexpectedly large: {} bytes",
            roles_block.len()
        );

        let token = sanitize_prompt_inline_token("<<<\u{2028}\u{202E}x", 6);
        assert_eq!(token, "&lt;");

        let mut catalog = crate::roles::RoleCatalog::builtin();
        for i in 0..4 {
            catalog
                .upsert_custom(AgentRole {
                    name: format!("a{i}_angle"),
                    description: "<".repeat(512),
                    can_background_bash: true,
                    ..Default::default()
                })
                .unwrap();
        }
        let ordered_roles: Vec<AgentRole> = catalog.roles().into_iter().cloned().collect();
        let angle_caps = AgentCapabilities {
            self_path: "root".to_string(),
            role_name: "default".to_string(),
            role_instructions: String::new(),
            max_resident_subagents: 2,
            registered_tools: BTreeSet::new(),
            deferred_tools: BTreeSet::new(),
            can_background_bash: false,
            wait_bounds: WaitBounds::default(),
            available_roles: ordered_roles,
            available_models: vec![crate::roles::ModelOptionInfo {
                token: "gpt`5`\u{202E}<x>".to_string(),
                reasoning_efforts: Vec::new(),
            }],
            ..Default::default()
        };
        let rendered_angles =
            render_capabilities_section(&angle_caps, &PromptProfile::default(), true);
        assert!(rendered_angles.contains("`default`:"), "{rendered_angles}");
        assert!(rendered_angles.contains("`explorer`:"), "{rendered_angles}");
        assert!(rendered_angles.contains("`reviewer`:"), "{rendered_angles}");
        assert!(!rendered_angles.contains("gpt5"), "{rendered_angles}");
        assert!(!rendered_angles.contains("- Available models:"));
    }
}
