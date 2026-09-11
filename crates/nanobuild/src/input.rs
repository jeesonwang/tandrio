pub enum SlashCommand {
    Help,
    Exit,
    AlwaysApprove,
    AcceptEdits,
    New,
    Clear,
    Delete,
    Compact {
        focus: Option<String>,
    },
    Rewind {
        target: Option<String>,
    },
    Resume,
    McpList,
    McpReconnect(String),
    SkillsList,
    SkillsReload,
    SkillInvoke {
        name: String,
        args: String,
    },
    InvalidUsage {
        command: &'static str,
        usage: &'static str,
    },
    Unknown(String),
}

pub enum ParsedInput {
    Empty,
    Prompt(String),
    Slash(SlashCommand),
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
            "/always-approve" => SlashCommand::AlwaysApprove,
            "/accept-edits" => SlashCommand::AcceptEdits,
            "/new" if parts.next().is_none() => SlashCommand::New,
            "/new" => SlashCommand::InvalidUsage {
                command: "/new",
                usage: "/new",
            },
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
            "/rewind" => SlashCommand::Rewind {
                target: parts.next().map(str::to_string),
            },
            "/resume" if parts.next().is_none() => SlashCommand::Resume,
            "/resume" => SlashCommand::InvalidUsage {
                command: "/resume",
                usage: "/resume",
            },
            "/mcp" => parse_mcp_command(parts),
            "/skills" => parse_skills_command(parts),
            "/skill" => parse_skill_invoke(line),
            _ => SlashCommand::Unknown(line.to_string()),
        });
    }
    ParsedInput::Prompt(line.to_string())
}

const MCP_USAGE: &str = "/mcp [reconnect <server>]";
const SKILLS_USAGE: &str = "/skills [reload]";
const SKILL_USAGE: &str = "/skill <name> [args]";

fn parse_mcp_command<'a>(mut parts: impl Iterator<Item = &'a str>) -> SlashCommand {
    match parts.next() {
        None => SlashCommand::McpList,
        Some("reconnect") => match (parts.next(), parts.next()) {
            (Some(server), None) if !server.is_empty() => {
                SlashCommand::McpReconnect(server.to_string())
            }
            _ => SlashCommand::InvalidUsage {
                command: "/mcp",
                usage: MCP_USAGE,
            },
        },
        Some(_) => SlashCommand::InvalidUsage {
            command: "/mcp",
            usage: MCP_USAGE,
        },
    }
}

fn parse_skills_command<'a>(mut parts: impl Iterator<Item = &'a str>) -> SlashCommand {
    match parts.next() {
        None => SlashCommand::SkillsList,
        Some("reload") if parts.next().is_none() => SlashCommand::SkillsReload,
        Some(_) => SlashCommand::InvalidUsage {
            command: "/skills",
            usage: SKILLS_USAGE,
        },
    }
}

fn parse_skill_invoke(line: &str) -> SlashCommand {
    let rest = line.strip_prefix("/skill").unwrap_or(line).trim_start();
    if rest.is_empty() {
        return SlashCommand::InvalidUsage {
            command: "/skill",
            usage: SKILL_USAGE,
        };
    }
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

pub fn split_continuation(line: &str) -> Option<String> {
    line.strip_suffix('\\').map(str::to_string)
}

pub struct InputPolicy {
    pub turn_running: bool,
}

impl InputPolicy {
    pub fn can_submit(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_rewind_optional_target() {
        assert!(matches!(
            parse_input("/rewind"),
            ParsedInput::Slash(SlashCommand::Rewind { target: None })
        ));
        assert!(matches!(
            parse_input("/rewind 3"),
            ParsedInput::Slash(SlashCommand::Rewind { target: Some(ref s) }) if s == "3"
        ));
        assert!(matches!(
            parse_input("/rewind abc"),
            ParsedInput::Slash(SlashCommand::Rewind { target: Some(ref s) }) if s == "abc"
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
    fn parse_mcp_list_and_reconnect() {
        assert!(matches!(
            parse_input("/mcp"),
            ParsedInput::Slash(SlashCommand::McpList)
        ));
        assert!(matches!(
            parse_input("/mcp reconnect docs"),
            ParsedInput::Slash(SlashCommand::McpReconnect(ref s)) if s == "docs"
        ));
        assert!(matches!(
            parse_input("/mcp reconnect"),
            ParsedInput::Slash(SlashCommand::InvalidUsage {
                command: "/mcp",
                ..
            })
        ));
        assert!(matches!(
            parse_input("/mcp unknown"),
            ParsedInput::Slash(SlashCommand::InvalidUsage {
                command: "/mcp",
                ..
            })
        ));
        assert!(matches!(
            parse_input("/mcp extra"),
            ParsedInput::Slash(SlashCommand::InvalidUsage {
                command: "/mcp",
                ..
            })
        ));
        assert!(matches!(
            parse_input("/mcp reconnect docs extra"),
            ParsedInput::Slash(SlashCommand::InvalidUsage {
                command: "/mcp",
                ..
            })
        ));
    }

    #[test]
    fn parse_skill_keeps_original_spaces_and_quotes() {
        assert!(matches!(
            parse_input("/skill review a  \"b c\""),
            ParsedInput::Slash(SlashCommand::SkillInvoke { ref name, ref args })
                if name == "review" && args == "a  \"b c\""
        ));
        assert!(matches!(
            parse_input("/skill help"),
            ParsedInput::Slash(SlashCommand::SkillInvoke { ref name, ref args })
                if name == "help" && args.is_empty()
        ));
        assert!(matches!(
            parse_input("/help"),
            ParsedInput::Slash(SlashCommand::Help)
        ));
        assert!(matches!(
            parse_input("/skill"),
            ParsedInput::Slash(SlashCommand::InvalidUsage {
                command: "/skill",
                usage: SKILL_USAGE,
            })
        ));
    }

    #[test]
    fn parse_skills_list_and_reload() {
        assert!(matches!(
            parse_input("/skills"),
            ParsedInput::Slash(SlashCommand::SkillsList)
        ));
        assert!(matches!(
            parse_input("/skills reload"),
            ParsedInput::Slash(SlashCommand::SkillsReload)
        ));
        assert!(matches!(
            parse_input("/skills extra"),
            ParsedInput::Slash(SlashCommand::InvalidUsage {
                command: "/skills",
                ..
            })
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
            ParsedInput::Slash(SlashCommand::New)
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
                usage: "/new"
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
}
