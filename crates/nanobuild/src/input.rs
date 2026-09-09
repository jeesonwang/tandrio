pub enum SlashCommand {
    Help,
    Exit,
    AlwaysApprove,
    AcceptEdits,
    New,
    Clear,
    Delete,
    Compact,
    Rewind {
        target: Option<String>,
    },
    Resume,
    McpList,
    McpReconnect(String),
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
            "/exit" => SlashCommand::Exit,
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
            "/compact" => SlashCommand::Compact,
            "/rewind" => SlashCommand::Rewind {
                target: parts.next().map(str::to_string),
            },
            "/resume" if parts.next().is_none() => SlashCommand::Resume,
            "/resume" => SlashCommand::InvalidUsage {
                command: "/resume",
                usage: "/resume",
            },
            "/mcp" => parse_mcp_command(parts),
            other => SlashCommand::Unknown(other.to_string()),
        });
    }
    ParsedInput::Prompt(line.to_string())
}

const MCP_USAGE: &str = "/mcp [reconnect <server>]";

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
}
