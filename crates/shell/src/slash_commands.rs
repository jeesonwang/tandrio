//! Shared CLI and ACP slash-command syntax. Parsing does not execute commands.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorktreeSlashAction {
    List,
    Prune { dry_run: bool },
}

#[derive(Debug)]
pub enum SlashCommand {
    Help,
    Exit,
    Permissions {
        mode: Option<crate::PermissionMode>,
    },
    New {
        worktree: Option<bool>,
    },
    Clear,
    Delete,
    Compact {
        focus: Option<String>,
    },
    Rewind,
    Resume,
    Fork {
        worktree: Option<bool>,
        title: Option<String>,
    },
    Worktree(WorktreeSlashAction),
    McpList,
    McpReconnect(String),
    SkillsList,
    SkillsReload,
    Reload,
    SkillInvoke {
        name: String,
        args: String,
    },
    Copy,
    Status,
    Context,
    Model {
        id: Option<String>,
    },
    SmallModel {
        id: Option<String>,
    },
    Effort {
        level: Option<String>,
    },
    Rename {
        title: Option<String>,
        reset: bool,
    },
    Queue,
    Steer,
    Settings,
    Subagents,
    Agents,
    Tasks,
    InvalidUsage {
        command: &'static str,
        usage: &'static str,
    },
    Unknown(String),
}

#[derive(Debug)]
pub enum ParsedInput {
    Empty,
    Prompt(String),
    Slash(SlashCommand),
}

/// Only the root terminal composer may turn this syntax into a host action.
/// Shared slash parsing (including ACP and child views) keeps rejecting it.
/// Preserve the original ID bytes for the manager's exact lookup.
pub fn parse_interactive_subagent_close(line: &str) -> Option<Result<&str, &'static str>> {
    let mut words = line.split_whitespace();
    if words.next() != Some("/subagents") || words.next() != Some("close") {
        return None;
    }
    Some(match (words.next(), words.next()) {
        (Some(id), None)
            if line.starts_with('/')
                && !line.contains(['\r', '\n'])
                && id.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-')
                && uuid::Uuid::try_parse(id).is_ok() =>
        {
            Ok(id)
        }
        _ => Err("Usage: /subagents close <session_id>"),
    })
}

pub fn parse_input(line: &str) -> ParsedInput {
    let line = line.trim_end();
    if line.is_empty() {
        return ParsedInput::Empty;
    }
    if line.starts_with('/') {
        let mut parts = line.split_whitespace();
        let cmd = parts.next().unwrap_or(line);
        return ParsedInput::Slash(match cmd {
            "/help" => SlashCommand::Help,
            "/exit" | "/quit" => SlashCommand::Exit,
            "/permissions" => match (parts.next(), parts.next()) {
                (None, _) => SlashCommand::Permissions { mode: None },
                (Some(raw), None) => crate::PermissionMode::parse_slash(raw)
                    .map(|mode| SlashCommand::Permissions { mode: Some(mode) })
                    .unwrap_or(SlashCommand::InvalidUsage {
                        command: "/permissions",
                        usage: PERMISSIONS_USAGE,
                    }),
                _ => SlashCommand::InvalidUsage {
                    command: "/permissions",
                    usage: PERMISSIONS_USAGE,
                },
            },
            "/new" => parse_new_command(parts),
            "/clear" if parts.next().is_none() => SlashCommand::Clear,
            "/clear" => SlashCommand::InvalidUsage {
                command: "/clear",
                usage: "/clear",
            },
            "/delete" if parts.next().is_none() => SlashCommand::Delete,
            "/delete" => SlashCommand::InvalidUsage {
                command: "/delete",
                usage: "/delete",
            },
            "/compact" => {
                let focus = line
                    .strip_prefix("/compact")
                    .map(str::trim)
                    .filter(|rest| !rest.is_empty())
                    .map(str::to_string);
                SlashCommand::Compact { focus }
            }
            "/rewind" => SlashCommand::Rewind,
            "/resume" if parts.next().is_none() => SlashCommand::Resume,
            "/resume" => SlashCommand::InvalidUsage {
                command: "/resume",
                usage: "/resume",
            },
            "/fork" => parse_fork_command(line),
            "/worktree" => parse_worktree_command(parts),
            "/mcps" | "/mcp" => parse_mcp_command(parts),
            "/skills" => parse_skills_command(line, parts),
            "/reload" if parts.next().is_none() => SlashCommand::Reload,
            "/reload" => SlashCommand::InvalidUsage {
                command: "/reload",
                usage: "/reload",
            },
            "/copy" => match (parts.next(), parts.next()) {
                (None, _) => SlashCommand::Copy,
                (Some("last"), None) => SlashCommand::Copy,
                _ => SlashCommand::InvalidUsage {
                    command: "/copy",
                    usage: "/copy [last]",
                },
            },
            "/status" if parts.next().is_none() => SlashCommand::Status,
            "/status" => SlashCommand::InvalidUsage {
                command: "/status",
                usage: "/status",
            },
            "/context" if parts.next().is_none() => SlashCommand::Context,
            "/context" => SlashCommand::InvalidUsage {
                command: "/context",
                usage: "/context",
            },
            "/model" => parse_model_command(parts),
            "/effort" => match (parts.next(), parts.next()) {
                (None, _) => SlashCommand::Effort { level: None },
                (Some(level), None) => SlashCommand::Effort {
                    level: Some(level.to_string()),
                },
                _ => SlashCommand::InvalidUsage {
                    command: "/effort",
                    usage: EFFORT_USAGE,
                },
            },
            "/rename" => parse_rename_command(line),
            "/queue" if parts.next().is_none() => SlashCommand::Queue,
            "/queue" => SlashCommand::InvalidUsage {
                command: "/queue",
                usage: "/queue",
            },
            "/steer" if parts.next().is_none() => SlashCommand::Steer,
            "/steer" => SlashCommand::InvalidUsage {
                command: "/steer",
                usage: "/steer",
            },
            "/settings" if parts.next().is_none() => SlashCommand::Settings,
            "/settings" => SlashCommand::InvalidUsage {
                command: "/settings",
                usage: "/settings",
            },
            "/subagents" if parts.next().is_none() => SlashCommand::Subagents,
            "/subagents" => SlashCommand::InvalidUsage {
                command: "/subagents",
                usage: "/subagents",
            },
            "/agents" if parts.next().is_none() => SlashCommand::Agents,
            "/agents" => SlashCommand::InvalidUsage {
                command: "/agents",
                usage: "/agents",
            },
            "/tasks" if parts.next().is_none() => SlashCommand::Tasks,
            "/tasks" => SlashCommand::InvalidUsage {
                command: "/tasks",
                usage: "/tasks",
            },
            "/skill" => SlashCommand::Unknown(line.to_string()),
            _ => SlashCommand::Unknown(line.to_string()),
        });
    }
    ParsedInput::Prompt(line.to_string())
}

const MCP_USAGE: &str = "/mcps [reconnect <server>]";
const SKILLS_USAGE: &str = "/skills [reload | <name> [args]]";
pub const NEW_USAGE: &str = "/new [--worktree | --no-worktree]";
pub const FORK_USAGE: &str = "/fork [--worktree | --no-worktree] [title]";
pub const WORKTREE_USAGE: &str = "/worktree [list | prune [--dry-run]]";
pub const RENAME_USAGE: &str = "/rename [title | --reset]";
pub const PERMISSIONS_USAGE: &str = "/permissions [default|accept-edits|auto|always-approve]";
pub const MODEL_USAGE: &str = "/model [provider/id | --small <model|none>]";
const EFFORT_USAGE: &str = "/effort [level]";
pub const SKILL_GONE: &str = "unknown command: /skill; use /skills <name> [args] or /<name>";

pub const BUILTIN_SLASH_NAMES: &[&str] = &[
    "help",
    "exit",
    "permissions",
    "new",
    "clear",
    "delete",
    "compact",
    "rewind",
    "resume",
    "fork",
    "worktree",
    "mcp",
    "mcps",
    "skills",
    "reload",
    "subagents",
    "agents",
    "skill",
    "copy",
    "status",
    "context",
    "model",
    "effort",
    "rename",
    "queue",
    "steer",
    "settings",
    "tasks",
    "quit",
];

fn parse_new_command<'a>(mut parts: impl Iterator<Item = &'a str>) -> SlashCommand {
    match (parts.next(), parts.next()) {
        (None, _) => SlashCommand::New { worktree: None },
        (Some("--worktree"), None) => SlashCommand::New {
            worktree: Some(true),
        },
        (Some("--no-worktree"), None) => SlashCommand::New {
            worktree: Some(false),
        },
        _ => SlashCommand::InvalidUsage {
            command: "/new",
            usage: NEW_USAGE,
        },
    }
}

fn parse_model_command<'a>(mut parts: impl Iterator<Item = &'a str>) -> SlashCommand {
    match (parts.next(), parts.next()) {
        (None, _) => SlashCommand::Model { id: None },
        (Some("--small"), Some(arg)) if parts.next().is_none() => {
            if arg.eq_ignore_ascii_case("none") {
                SlashCommand::SmallModel { id: None }
            } else {
                SlashCommand::SmallModel {
                    id: Some(arg.to_string()),
                }
            }
        }
        (Some(id), None) if !id.starts_with("--") => SlashCommand::Model {
            id: Some(id.to_string()),
        },
        _ => SlashCommand::InvalidUsage {
            command: "/model",
            usage: MODEL_USAGE,
        },
    }
}

fn parse_worktree_command<'a>(mut parts: impl Iterator<Item = &'a str>) -> SlashCommand {
    match (parts.next(), parts.next(), parts.next()) {
        (None, _, _) | (Some("list"), None, _) => SlashCommand::Worktree(WorktreeSlashAction::List),
        (Some("prune"), None, _) => {
            SlashCommand::Worktree(WorktreeSlashAction::Prune { dry_run: false })
        }
        (Some("prune"), Some("--dry-run"), None) => {
            SlashCommand::Worktree(WorktreeSlashAction::Prune { dry_run: true })
        }
        _ => SlashCommand::InvalidUsage {
            command: "/worktree",
            usage: WORKTREE_USAGE,
        },
    }
}

fn parse_fork_command(line: &str) -> SlashCommand {
    let mut worktree = None;
    let mut rest = line.strip_prefix("/fork").unwrap_or("").trim_start();
    while !rest.is_empty() {
        let (flag, after) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        match flag {
            "--worktree" => {
                if worktree.is_some() {
                    return SlashCommand::InvalidUsage {
                        command: "/fork",
                        usage: FORK_USAGE,
                    };
                }
                worktree = Some(true);
                rest = after.trim_start();
            }
            "--no-worktree" => {
                if worktree.is_some() {
                    return SlashCommand::InvalidUsage {
                        command: "/fork",
                        usage: FORK_USAGE,
                    };
                }
                worktree = Some(false);
                rest = after.trim_start();
            }
            "--" => {
                rest = after.trim_start();
                break;
            }
            other if other.starts_with("--") => {
                return SlashCommand::InvalidUsage {
                    command: "/fork",
                    usage: FORK_USAGE,
                };
            }
            _ => break,
        }
    }
    let title = Some(rest.trim())
        .filter(|title| !title.is_empty())
        .map(str::to_string);
    SlashCommand::Fork { worktree, title }
}

fn parse_rename_command(line: &str) -> SlashCommand {
    let rest = line
        .strip_prefix("/rename")
        .map(str::trim)
        .filter(|rest| !rest.is_empty());
    match rest {
        None => SlashCommand::Rename {
            title: None,
            reset: false,
        },
        Some("--reset") => SlashCommand::Rename {
            title: None,
            reset: true,
        },
        Some(rest) if rest.split_whitespace().next() == Some("--reset") => {
            SlashCommand::InvalidUsage {
                command: "/rename",
                usage: RENAME_USAGE,
            }
        }
        Some(title) => SlashCommand::Rename {
            title: Some(title.to_string()),
            reset: false,
        },
    }
}

fn parse_mcp_command<'a>(mut parts: impl Iterator<Item = &'a str>) -> SlashCommand {
    match parts.next() {
        None => SlashCommand::McpList,
        Some("reconnect") => match (parts.next(), parts.next()) {
            (Some(server), None) if !server.is_empty() => {
                SlashCommand::McpReconnect(server.to_string())
            }
            _ => SlashCommand::InvalidUsage {
                command: "/mcps",
                usage: MCP_USAGE,
            },
        },
        Some(_) => SlashCommand::InvalidUsage {
            command: "/mcps",
            usage: MCP_USAGE,
        },
    }
}

fn parse_skills_command<'a>(line: &str, mut parts: impl Iterator<Item = &'a str>) -> SlashCommand {
    match parts.next() {
        None => SlashCommand::SkillsList,
        Some("reload") if parts.next().is_none() => SlashCommand::SkillsReload,
        Some("reload") => SlashCommand::InvalidUsage {
            command: "/skills",
            usage: SKILLS_USAGE,
        },
        Some(_) => {
            let rest = line.strip_prefix("/skills").unwrap_or(line).trim_start();
            match rest.split_once(char::is_whitespace) {
                Some((name, args)) if !name.is_empty() => SlashCommand::SkillInvoke {
                    name: name.to_string(),
                    args: args.trim_start().to_string(),
                },
                _ => SlashCommand::SkillInvoke {
                    name: rest.to_string(),
                    args: String::new(),
                },
            }
        }
    }
}

/// Protocol-neutral command catalog entry. The event producer freezes these
/// fields before changing skill configuration; ACP owns schema conversion.
#[derive(Clone, Debug, serde::Serialize)]
pub struct AvailableCommand {
    pub name: String,
    pub description: String,
    pub hint: Option<String>,
}
impl AvailableCommand {
    pub fn from_fields((name, description, hint): (&str, &str, Option<&str>)) -> Self {
        Self {
            name: name.to_owned(),
            description: description.to_owned(),
            hint: hint.map(str::to_owned),
        }
    }
    pub fn allocation_bytes(&self) -> usize {
        self.name
            .capacity()
            .saturating_add(self.description.capacity())
            .saturating_add(self.hint.as_ref().map_or(0, String::capacity))
    }
}
/// Borrow the exact next catalog without first cloning the skills or fields.
pub fn command_fields<'a>(
    skills: impl Iterator<Item = &'a crate::SkillInfo> + 'a,
    change: Option<(&'a str, bool)>,
) -> impl Iterator<Item = (&'a str, &'a str, Option<&'a str>)> {
    BUILTIN_COMMANDS.iter().copied().chain(
        skills
            .filter(move |skill| {
                let enabled = change
                    .filter(|(name, _)| *name == skill.name)
                    .map_or(skill.enabled, |(_, enabled)| enabled);
                enabled
                    && skill.user_invocable
                    && !BUILTIN_SLASH_NAMES.contains(&skill.name.as_str())
            })
            .map(|skill| {
                (
                    skill.name.as_str(),
                    skill.description.as_str(),
                    Some(skill.argument_hint.as_deref().unwrap_or("[args]")),
                )
            }),
    )
}
/// Returns whether `cmd` is permitted inside an active subagent conversation.
pub fn is_subagent_allowed_command(cmd: &SlashCommand) -> bool {
    matches!(
        cmd,
        SlashCommand::Help
            | SlashCommand::Subagents
            | SlashCommand::Agents
            | SlashCommand::Tasks
            | SlashCommand::Copy
            | SlashCommand::McpList
            | SlashCommand::SkillsList
            | SlashCommand::SkillInvoke { .. }
    )
}

pub fn command_catalog_bytes<'a>(
    fields: impl Iterator<Item = (&'a str, &'a str, Option<&'a str>)>,
) -> usize {
    fields.fold(0usize, |n, (name, description, hint)| {
        n.saturating_add(std::mem::size_of::<AvailableCommand>())
            .saturating_add(name.len())
            .saturating_add(description.len())
            .saturating_add(hint.map_or(0, str::len))
    })
}

pub const BUILTIN_COMMANDS: &[(&str, &str, Option<&str>)] = &[
    ("help", "Show commands and parser usage", None),
    (
        "exit",
        "Close the session after this reply is written",
        None,
    ),
    (
        "quit",
        "Close the session after this reply is written",
        None,
    ),
    (
        "permissions",
        "Show or set permission mode",
        Some("[default|accept-edits|auto|always-approve]"),
    ),
    (
        "new",
        "Create a new session",
        Some("[--worktree | --no-worktree]"),
    ),
    ("clear", "Create a new session", None),
    (
        "delete",
        "Delete the session after this reply is written",
        None,
    ),
    ("compact", "Compact the conversation", Some("[focus]")),
    ("rewind", "Choose a prompt and rewind to it", None),
    ("resume", "List resumable sessions", None),
    (
        "fork",
        "Fork this session with an optional title",
        Some("[--worktree | --no-worktree] [title]"),
    ),
    (
        "worktree",
        "List or prune managed Git worktrees",
        Some("[list | prune [--dry-run]]"),
    ),
    ("mcp", "List MCP servers", Some("[reconnect <server>]")),
    ("mcps", "List MCP servers", Some("[reconnect <server>]")),
    (
        "skills",
        "List, reload, or invoke a skill",
        Some("[reload | <name> [args]]"),
    ),
    (
        "reload",
        "Reload AGENTS.md, skills, and subagent roles",
        None,
    ),
    ("copy", "Show the latest assistant text", Some("[last]")),
    ("status", "Show session status", None),
    ("context", "Show context usage by source and prompt", None),
    (
        "model",
        "Show or set the model route",
        Some("[provider/id]"),
    ),
    ("effort", "Show or set reasoning effort", Some("[level]")),
    (
        "rename",
        "Show, set, or reset the session title",
        Some("[title | --reset]"),
    ),
    ("queue", "Show the follow-up queue", None),
    (
        "steer",
        "Steer the current turn through the negotiated extension",
        None,
    ),
    ("settings", "Show the committed configuration", None),
    ("subagents", "List subagents", None),
    ("agents", "Browse agent roles", None),
    ("tasks", "Show background tasks", None),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_parser_preserves_whitespace_and_permissive_commands() {
        assert!(matches!(parse_input("\t \n"), ParsedInput::Empty));
        assert!(matches!(parse_input(" /help  "), ParsedInput::Prompt(s) if s == " /help"));
        assert!(
            matches!(parse_input("hello  world\n"), ParsedInput::Prompt(s) if s == "hello  world")
        );
        for (line, expected) in [
            ("/help ignored", "Help"),
            ("/quit ignored", "Exit"),
            ("/rewind ignored", "Rewind"),
        ] {
            let ParsedInput::Slash(command) = parse_input(line) else {
                panic!("expected builtin command: {line}");
            };
            assert_eq!(format!("{command:?}"), expected, "{line}");
        }
    }

    #[test]
    fn parse_rewind_ignores_trailing_text() {
        for line in [
            "/rewind",
            "/rewind ",
            "/rewind 1",
            "/rewind 3",
            "/rewind abc",
            "/rewind 1 extra",
        ] {
            assert!(
                matches!(parse_input(line), ParsedInput::Slash(SlashCommand::Rewind)),
                "{line}"
            );
        }
        assert!(matches!(
            parse_input("/rewindfoo"),
            ParsedInput::Slash(SlashCommand::Unknown(ref s)) if s == "/rewindfoo"
        ));
    }

    #[test]
    fn resume_is_tui_picker_only_and_rejects_session_id_arguments() {
        assert!(matches!(
            parse_input("/resume"),
            ParsedInput::Slash(SlashCommand::Resume)
        ));
        assert!(matches!(
            parse_input("/resume abc"),
            ParsedInput::Slash(SlashCommand::InvalidUsage {
                command: "/resume",
                usage: "/resume"
            })
        ));
    }

    #[test]
    fn parse_mcps_and_hidden_mcp_alias() {
        assert!(matches!(
            parse_input("/mcps"),
            ParsedInput::Slash(SlashCommand::McpList)
        ));
        assert!(matches!(
            parse_input("/mcp"),
            ParsedInput::Slash(SlashCommand::McpList)
        ));
        assert!(matches!(
            parse_input("/mcps reconnect docs"),
            ParsedInput::Slash(SlashCommand::McpReconnect(ref s)) if s == "docs"
        ));
        match parse_input("/mcp reconnect") {
            ParsedInput::Slash(SlashCommand::InvalidUsage { command, usage }) => {
                assert_eq!(command, "/mcps");
                assert_eq!(usage, "/mcps [reconnect <server>]");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn builtin_slash_names_cover_parse_aliases() {
        assert_eq!(
            BUILTIN_SLASH_NAMES,
            &[
                "help",
                "exit",
                "permissions",
                "new",
                "clear",
                "delete",
                "compact",
                "rewind",
                "resume",
                "fork",
                "worktree",
                "mcp",
                "mcps",
                "skills",
                "reload",
                "subagents",
                "agents",
                "skill",
                "copy",
                "status",
                "context",
                "model",
                "effort",
                "rename",
                "queue",
                "steer",
                "settings",
                "tasks",
                "quit",
            ]
        );
        assert_eq!(
            SKILL_GONE,
            "unknown command: /skill; use /skills <name> [args] or /<name>"
        );
    }

    #[test]
    fn parse_skills_invoke_and_reject_skill_command() {
        assert!(matches!(
            parse_input("/skills review a  \"b c\""),
            ParsedInput::Slash(SlashCommand::SkillInvoke { ref name, ref args })
                if name == "review" && args == "a  \"b c\""
        ));
        assert!(matches!(
            parse_input("/skills reload extra"),
            ParsedInput::Slash(SlashCommand::InvalidUsage {
                command: "/skills",
                ..
            })
        ));
        assert!(matches!(
            parse_input("/skill"),
            ParsedInput::Slash(SlashCommand::Unknown(ref s)) if s == "/skill"
        ));
        assert!(matches!(
            parse_input("/skill review"),
            ParsedInput::Slash(SlashCommand::Unknown(ref s)) if s.starts_with("/skill")
        ));
    }

    #[test]
    fn unknown_slash_keeps_full_tail() {
        assert!(matches!(
            parse_input("/review a  \"b c\""),
            ParsedInput::Slash(SlashCommand::Unknown(ref s)) if s == "/review a  \"b c\""
        ));
        assert!(matches!(
            parse_input("/yes"),
            ParsedInput::Slash(SlashCommand::Unknown(ref s)) if s == "/yes"
        ));
    }

    #[test]
    fn new_and_delete_are_no_argument_commands() {
        assert!(matches!(
            parse_input("/new"),
            ParsedInput::Slash(SlashCommand::New { worktree: None })
        ));
        assert!(matches!(
            parse_input("/new --worktree"),
            ParsedInput::Slash(SlashCommand::New {
                worktree: Some(true)
            })
        ));
        assert!(matches!(
            parse_input("/new --no-worktree"),
            ParsedInput::Slash(SlashCommand::New {
                worktree: Some(false)
            })
        ));
        assert!(matches!(
            parse_input("/clear"),
            ParsedInput::Slash(SlashCommand::Clear)
        ));
        assert!(matches!(
            parse_input("/delete"),
            ParsedInput::Slash(SlashCommand::Delete)
        ));
        assert!(matches!(
            parse_input("/new extra"),
            ParsedInput::Slash(SlashCommand::InvalidUsage {
                command: "/new",
                usage: NEW_USAGE
            })
        ));
        assert!(matches!(
            parse_input("/worktree"),
            ParsedInput::Slash(SlashCommand::Worktree(WorktreeSlashAction::List))
        ));
        assert!(matches!(
            parse_input("/worktree list"),
            ParsedInput::Slash(SlashCommand::Worktree(WorktreeSlashAction::List))
        ));
        assert!(matches!(
            parse_input("/worktree prune"),
            ParsedInput::Slash(SlashCommand::Worktree(WorktreeSlashAction::Prune {
                dry_run: false
            }))
        ));
        assert!(matches!(
            parse_input("/worktree prune --dry-run"),
            ParsedInput::Slash(SlashCommand::Worktree(WorktreeSlashAction::Prune {
                dry_run: true
            }))
        ));
        assert!(matches!(
            parse_input("/worktree bogus"),
            ParsedInput::Slash(SlashCommand::InvalidUsage {
                command: "/worktree",
                usage: WORKTREE_USAGE
            })
        ));
        assert!(matches!(
            parse_input("/delete extra"),
            ParsedInput::Slash(SlashCommand::InvalidUsage {
                command: "/delete",
                usage: "/delete"
            })
        ));
    }

    #[test]
    fn quit_is_hidden_exit_alias() {
        assert!(matches!(
            parse_input("/quit"),
            ParsedInput::Slash(SlashCommand::Exit)
        ));
        assert!(matches!(
            parse_input("/exit"),
            ParsedInput::Slash(SlashCommand::Exit)
        ));
    }

    #[test]
    fn parse_copy_status_model_slash_commands() {
        assert!(matches!(
            parse_input("/copy"),
            ParsedInput::Slash(SlashCommand::Copy)
        ));
        assert!(matches!(
            parse_input("/copy last"),
            ParsedInput::Slash(SlashCommand::Copy)
        ));
        assert!(matches!(
            parse_input("/copy foo"),
            ParsedInput::Slash(SlashCommand::InvalidUsage {
                command: "/copy",
                usage: "/copy [last]"
            })
        ));
        assert!(matches!(
            parse_input("/copy last extra"),
            ParsedInput::Slash(SlashCommand::InvalidUsage {
                command: "/copy",
                usage: "/copy [last]"
            })
        ));
        assert!(matches!(
            parse_input("/status"),
            ParsedInput::Slash(SlashCommand::Status)
        ));
        assert!(matches!(
            parse_input("/status extra"),
            ParsedInput::Slash(SlashCommand::InvalidUsage {
                command: "/status",
                usage: "/status"
            })
        ));
        assert!(matches!(
            parse_input("/model"),
            ParsedInput::Slash(SlashCommand::Model { id: None })
        ));
        assert!(matches!(
            parse_input("/model gpt-5-mini"),
            ParsedInput::Slash(SlashCommand::Model { id: Some(ref s) }) if s == "gpt-5-mini"
        ));
        assert!(matches!(
            parse_input("/model gpt-5-mini extra"),
            ParsedInput::Slash(SlashCommand::InvalidUsage {
                command: "/model",
                usage: "/model [provider/id | --small <model|none>]"
            })
        ));
        assert!(matches!(
            parse_input("/model --small"),
            ParsedInput::Slash(SlashCommand::InvalidUsage {
                command: "/model",
                usage: "/model [provider/id | --small <model|none>]"
            })
        ));
        assert!(matches!(
            parse_input("/model --small qwen3:8b extra"),
            ParsedInput::Slash(SlashCommand::InvalidUsage {
                command: "/model",
                usage: "/model [provider/id | --small <model|none>]"
            })
        ));
        assert!(matches!(
            parse_input("/model --unknown foo"),
            ParsedInput::Slash(SlashCommand::InvalidUsage {
                command: "/model",
                usage: "/model [provider/id | --small <model|none>]"
            })
        ));
        assert!(matches!(
            parse_input("/model --small qwen3:8b"),
            ParsedInput::Slash(SlashCommand::SmallModel { id: Some(ref s) }) if s == "qwen3:8b"
        ));
        assert!(matches!(
            parse_input("/model --small none"),
            ParsedInput::Slash(SlashCommand::SmallModel { id: None })
        ));
        assert!(matches!(
            parse_input("/model --small NONE"),
            ParsedInput::Slash(SlashCommand::SmallModel { id: None })
        ));
        assert!(!is_subagent_allowed_command(&SlashCommand::SmallModel {
            id: Some("qwen3:8b".into())
        }));
        assert!(!is_subagent_allowed_command(&SlashCommand::SmallModel {
            id: None
        }));
    }

    #[test]
    fn context_command_is_bare_and_public() {
        assert!(matches!(
            parse_input("/context"),
            ParsedInput::Slash(SlashCommand::Context)
        ));
        assert!(matches!(
            parse_input("/context all"),
            ParsedInput::Slash(SlashCommand::InvalidUsage {
                command: "/context",
                usage: "/context"
            })
        ));
        assert!(BUILTIN_SLASH_NAMES.contains(&"context"));
        assert!(BUILTIN_COMMANDS.contains(&(
            "context",
            "Show context usage by source and prompt",
            None
        )));
    }

    #[test]
    fn parse_compact_optional_focus() {
        assert!(matches!(
            parse_input("/compact"),
            ParsedInput::Slash(SlashCommand::Compact { focus: None })
        ));
        assert!(matches!(
            parse_input("/compact 关注 auth"),
            ParsedInput::Slash(SlashCommand::Compact { focus: Some(ref s) }) if s == "关注 auth"
        ));
        assert!(matches!(
            parse_input("/compacted"),
            ParsedInput::Slash(SlashCommand::Unknown(ref s)) if s == "/compacted"
        ));
    }

    #[test]
    fn parse_rename_keeps_full_title_and_reset_flag() {
        match parse_input("/rename") {
            ParsedInput::Slash(SlashCommand::Rename {
                title: None,
                reset: false,
            }) => {}
            other => panic!("{other:?}"),
        }
        match parse_input("/rename Fix picker wrap") {
            ParsedInput::Slash(SlashCommand::Rename {
                title: Some(title),
                reset: false,
            }) => assert_eq!(title, "Fix picker wrap"),
            other => panic!("must not split title to first word: {other:?}"),
        }
        match parse_input("/rename --reset") {
            ParsedInput::Slash(SlashCommand::Rename {
                title: None,
                reset: true,
            }) => {}
            other => panic!("{other:?}"),
        }
        match parse_input("/rename --reset extra") {
            ParsedInput::Slash(SlashCommand::InvalidUsage { command, usage }) => {
                assert_eq!(command, "/rename");
                assert_eq!(usage, "/rename [title | --reset]");
            }
            other => panic!("{other:?}"),
        }
        match parse_input("/rename  Fix  picker wrap") {
            ParsedInput::Slash(SlashCommand::Rename {
                title: Some(title),
                reset: false,
            }) => assert_eq!(title, "Fix  picker wrap"),
            other => panic!("{other:?}"),
        }
        match parse_input("/renamed") {
            ParsedInput::Slash(SlashCommand::Unknown(cmd)) => assert_eq!(cmd, "/renamed"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn parse_queue_slash_command() {
        assert!(matches!(
            parse_input("/queue"),
            ParsedInput::Slash(SlashCommand::Queue)
        ));
        assert!(matches!(
            parse_input("/queue extra"),
            ParsedInput::Slash(SlashCommand::InvalidUsage {
                command: "/queue",
                usage: "/queue"
            })
        ));
        assert!(matches!(
            parse_input("/queued"),
            ParsedInput::Slash(SlashCommand::Unknown(ref s)) if s == "/queued"
        ));
    }

    #[test]
    fn parse_steer_toggle() {
        assert!(matches!(
            parse_input("/steer"),
            ParsedInput::Slash(SlashCommand::Steer)
        ));
        assert!(matches!(
            parse_input("/steer extra"),
            ParsedInput::Slash(SlashCommand::InvalidUsage {
                command: "/steer",
                usage: "/steer"
            })
        ));
        assert!(matches!(
            parse_input("/steered"),
            ParsedInput::Slash(SlashCommand::Unknown(ref s)) if s == "/steered"
        ));
    }

    #[test]
    fn settings_parses_bare_command_and_rejects_args() {
        assert!(matches!(
            parse_input("/settings"),
            ParsedInput::Slash(SlashCommand::Settings)
        ));
        match parse_input("/settings theme") {
            ParsedInput::Slash(SlashCommand::InvalidUsage { command, usage }) => {
                assert_eq!(command, "/settings");
                assert_eq!(usage, "/settings");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn parse_effort_high_is_slash_variant() {
        assert!(matches!(
            parse_input("/effort"),
            ParsedInput::Slash(SlashCommand::Effort { level: None })
        ));
        assert!(matches!(
            parse_input("/effort high"),
            ParsedInput::Slash(SlashCommand::Effort { level: Some(ref level) }) if level == "high"
        ));
        assert!(matches!(
            parse_input("/effort HIGH"),
            ParsedInput::Slash(SlashCommand::Effort { level: Some(ref level) }) if level == "HIGH"
        ));
    }

    #[test]
    fn parse_effort_extra_token_is_invalid_usage() {
        assert!(matches!(
            parse_input("/effort high extra"),
            ParsedInput::Slash(SlashCommand::InvalidUsage {
                command: "/effort",
                usage: "/effort [level]",
            })
        ));
    }

    #[test]
    fn parse_fork_flags_and_title() {
        assert!(matches!(
            parse_input("/fork"),
            ParsedInput::Slash(SlashCommand::Fork {
                worktree: None,
                title: None,
            })
        ));
        assert!(matches!(
            parse_input("/fork  My  branch "),
            ParsedInput::Slash(SlashCommand::Fork {
                worktree: None,
                title: Some(ref title),
            }) if title == "My  branch"
        ));
        assert!(matches!(
            parse_input("/fork --worktree"),
            ParsedInput::Slash(SlashCommand::Fork {
                worktree: Some(true),
                title: None,
            })
        ));
        assert!(matches!(
            parse_input("/fork --no-worktree"),
            ParsedInput::Slash(SlashCommand::Fork {
                worktree: Some(false),
                title: None,
            })
        ));
        assert!(matches!(
            parse_input("/fork --worktree Fix  issue"),
            ParsedInput::Slash(SlashCommand::Fork {
                worktree: Some(true),
                title: Some(ref title),
            }) if title == "Fix  issue"
        ));
        assert!(matches!(
            parse_input("/fork --no-worktree Keep local"),
            ParsedInput::Slash(SlashCommand::Fork {
                worktree: Some(false),
                title: Some(ref title),
            }) if title == "Keep local"
        ));
        for invalid in [
            "/fork --worktree --no-worktree",
            "/fork --no-worktree --worktree",
            "/fork --worktree --worktree",
            "/fork --no-worktree --no-worktree title",
            "/fork --worktre",
            "/fork --worktree --unknown title",
        ] {
            assert!(
                matches!(
                    parse_input(invalid),
                    ParsedInput::Slash(SlashCommand::InvalidUsage {
                        command: "/fork",
                        usage: FORK_USAGE,
                    })
                ),
                "{invalid}"
            );
        }
        assert!(matches!(
            parse_input("/fork -- --literal title"),
            ParsedInput::Slash(SlashCommand::Fork {
                worktree: None,
                title: Some(ref title),
            }) if title == "--literal title"
        ));
        assert!(matches!(
            parse_input("/fork --worktree -- --literal"),
            ParsedInput::Slash(SlashCommand::Fork {
                worktree: Some(true),
                title: Some(ref title),
            }) if title == "--literal"
        ));
        assert!(matches!(
            parse_input("/forked"),
            ParsedInput::Slash(SlashCommand::Unknown(ref raw)) if raw == "/forked"
        ));
    }

    #[test]
    fn bg_p1_subagent_close_is_reserved_for_direct_interactive_input() {
        let id = "01a2ca42-e5ef-7740-b570-45cc9adbb0cc";
        let line = format!("/subagents close {id}");
        assert_eq!(parse_interactive_subagent_close(&line), Some(Ok(id)));
        let ParsedInput::Slash(cmd) = parse_input(&line) else {
            panic!("a close command must never become a model prompt");
        };
        assert!(!is_subagent_allowed_command(&cmd));
        assert!(matches!(cmd, SlashCommand::InvalidUsage { .. }));
        for invalid in [
            "/subagents close",
            "/subagents close worker",
            "/subagents close /root/worker",
            "/subagents close 01a2ca42",
            &format!("/subagents close {id} extra"),
            &format!("/subagents close\n{id}"),
            &format!(" /subagents close {id}"),
        ] {
            assert!(matches!(
                parse_interactive_subagent_close(invalid),
                Some(Err(_))
            ));
        }
        for other in ["/subagents", "/agents close", "message /subagents close"] {
            assert!(parse_interactive_subagent_close(other).is_none());
        }
    }

    #[test]
    fn parse_subagents_and_agents_reject_extra_args_and_filter_subagent_scope() {
        assert!(matches!(
            parse_input("/subagents"),
            ParsedInput::Slash(SlashCommand::Subagents)
        ));
        assert!(matches!(
            parse_input("/subagents foo"),
            ParsedInput::Slash(SlashCommand::InvalidUsage {
                command: "/subagents",
                usage: "/subagents",
            })
        ));
        assert!(matches!(
            parse_input("/agents"),
            ParsedInput::Slash(SlashCommand::Agents)
        ));
        assert!(matches!(
            parse_input("/agents foo"),
            ParsedInput::Slash(SlashCommand::InvalidUsage {
                command: "/agents",
                usage: "/agents",
            })
        ));
        assert!(BUILTIN_SLASH_NAMES.contains(&"subagents"));
        assert!(BUILTIN_SLASH_NAMES.contains(&"agents"));

        for allowed in [
            "/copy",
            "/skills foo bar",
            "/subagents",
            "/agents",
            "/tasks",
            "/help",
            "/mcps",
            "/skills",
        ] {
            let ParsedInput::Slash(cmd) = parse_input(allowed) else {
                panic!("expected slash command: {allowed}");
            };
            assert!(
                is_subagent_allowed_command(&cmd),
                "subagent scope must allow {allowed}"
            );
        }

        for rejected in [
            "/queue",
            "/steer",
            "/mcps reconnect x",
            "/skills reload",
            "/compact",
            "/new",
            "/worktree",
            "/permissions",
            "/permissions auto",
        ] {
            let ParsedInput::Slash(cmd) = parse_input(rejected) else {
                panic!("expected slash command: {rejected}");
            };
            assert!(
                !is_subagent_allowed_command(&cmd),
                "subagent scope must reject {rejected}"
            );
        }
    }

    #[test]
    fn parse_permissions_and_reject_removed_permission_commands() {
        for bare in ["/permissions", "/permissions   "] {
            assert!(
                matches!(
                    parse_input(bare),
                    ParsedInput::Slash(SlashCommand::Permissions { mode: None })
                ),
                "{bare}"
            );
        }
        for (line, expected_mode) in [
            ("/permissions default", crate::PermissionMode::Default),
            (
                "/permissions accept-edits",
                crate::PermissionMode::AcceptEdits,
            ),
            ("/permissions auto", crate::PermissionMode::Auto),
            ("/permissions always-approve", crate::PermissionMode::Bypass),
        ] {
            assert!(
                matches!(
                    parse_input(line),
                    ParsedInput::Slash(SlashCommand::Permissions { mode: Some(m) }) if m == expected_mode
                ),
                "{line}"
            );
        }
        for invalid in [
            "/permissions bypass",
            "/permissions always-allow",
            "/permissions accept-edit",
            "/permissions AUTO",
            "/permissions auto extra",
        ] {
            assert!(
                matches!(
                    parse_input(invalid),
                    ParsedInput::Slash(SlashCommand::InvalidUsage {
                        command: "/permissions",
                        usage: PERMISSIONS_USAGE,
                    })
                ),
                "{invalid}"
            );
        }
        for removed in ["/auto", "/accept-edits", "/always-approve"] {
            assert!(
                matches!(
                    parse_input(removed),
                    ParsedInput::Slash(SlashCommand::Unknown(ref raw)) if raw == removed
                ),
                "{removed}"
            );
        }
    }
}
