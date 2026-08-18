pub enum SlashCommand {
    Help,
    Exit,
    Yes,
    Clear,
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
        let cmd = line.split_whitespace().next().unwrap_or(line);
        return ParsedInput::Slash(match cmd {
            "/help" => SlashCommand::Help,
            "/exit" => SlashCommand::Exit,
            "/yes" => SlashCommand::Yes,
            "/clear" => SlashCommand::Clear,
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
        !self.turn_running
    }
}
