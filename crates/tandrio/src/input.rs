pub use shell::slash_commands::{
    is_subagent_allowed_command, parse_input, ParsedInput, SlashCommand, WorktreeSlashAction,
    BUILTIN_SLASH_NAMES,
};
pub(crate) use shell::slash_commands::{RENAME_USAGE, SKILL_GONE};

pub(crate) const TUI_ONLY_SLASH_NAMES: &[&str] = &["changes"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TuiChangesCommand {
    Open,
    InvalidUsage,
}

pub(crate) fn parse_tui_changes_command(line: &str) -> Option<TuiChangesCommand> {
    let line = line.trim_end();
    if !line.starts_with('/') {
        return None;
    }
    let mut parts = line.split_whitespace();
    if parts.next() != Some("/changes") {
        return None;
    }
    if parts.next().is_none() {
        Some(TuiChangesCommand::Open)
    } else {
        Some(TuiChangesCommand::InvalidUsage)
    }
}

pub fn split_continuation(line: &str) -> Option<String> {
    line.strip_suffix('\\').map(str::to_string)
}

pub(crate) fn sanitize_fork_title(raw: &str) -> Option<String> {
    let mut cleaned = String::with_capacity(raw.len());
    let mut prev_newline_space = false;
    for ch in raw.chars() {
        if matches!(ch, '\n' | '\r' | '\t') {
            if !prev_newline_space && !cleaned.is_empty() {
                cleaned.push(' ');
                prev_newline_space = true;
            }
        } else if !ch.is_control() {
            cleaned.push(ch);
            prev_newline_space = ch == ' ';
        }
    }
    let trimmed = cleaned.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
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
    fn sanitize_fork_title_strips_controls_and_flattens_newlines() {
        assert_eq!(
            sanitize_fork_title("  first\r\nsecond\x1b[31m\tthird  "),
            Some("first second[31m third".to_string())
        );
        assert_eq!(sanitize_fork_title("\r\n\x07\t  "), None);
    }

    #[test]
    fn parse_tui_changes_command_handles_valid_and_extra_args() {
        assert!(matches!(
            parse_tui_changes_command("/changes"),
            Some(TuiChangesCommand::Open)
        ));
        assert!(matches!(
            parse_tui_changes_command("/changes  "),
            Some(TuiChangesCommand::Open)
        ));
        assert!(matches!(
            parse_tui_changes_command("/changes extra"),
            Some(TuiChangesCommand::InvalidUsage)
        ));
        assert!(parse_tui_changes_command("/changes2").is_none());
        assert!(parse_tui_changes_command(" /changes").is_none());
        assert!(parse_tui_changes_command("hello").is_none());
    }
}
