pub use shell::slash_commands::{parse_input, ParsedInput, SlashCommand, BUILTIN_SLASH_NAMES};
pub(crate) use shell::slash_commands::{RENAME_USAGE, SKILL_GONE};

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
                "always-approve",
                "accept-edits",
                "new",
                "clear",
                "delete",
                "compact",
                "rewind",
                "resume",
                "mcp",
                "mcps",
                "skills",
                "agents",
                "skill",
                "copy",
                "status",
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
                usage: "/model [provider/id]"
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
}
