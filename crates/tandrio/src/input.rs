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
