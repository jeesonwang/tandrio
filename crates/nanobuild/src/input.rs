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
            other => SlashCommand::Unknown(other.to_string()),
        });
    }
    ParsedInput::Prompt(line.to_string())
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
