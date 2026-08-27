pub struct SlashEntry {
    pub command: &'static str,
    pub help: &'static str,
    pub tab: &'static str,
}

const COMMANDS: &[SlashEntry] = &[
    SlashEntry {
        command: "/help",
        help: "Browse commands and keyboard shortcuts",
        tab: "/help",
    },
    SlashEntry {
        command: "/always-approve",
        help: "Enable always-approve mode (skip all permission prompts)",
        tab: "/always-approve",
    },
    SlashEntry {
        command: "/accept-edits",
        help: "Enable accept-edits mode (auto-approve file edits)",
        tab: "/accept-edits",
    },
    SlashEntry {
        command: "/resume",
        help: "Resume a previous session",
        tab: "/resume",
    },
    SlashEntry {
        command: "/clear",
        help: "Start a new session",
        tab: "/clear",
    },
    SlashEntry {
        command: "/compact",
        help: "Compact conversation history",
        tab: "/compact",
    },
    SlashEntry {
        command: "/rewind",
        help: "Rewind to a previous turn",
        tab: "/rewind ",
    },
    SlashEntry {
        command: "/exit",
        help: "Quit the application",
        tab: "/exit",
    },
];

pub fn slash_commands() -> &'static [SlashEntry] {
    COMMANDS
}

/// True iff `buffer` matches `^/[^\s]*$`.
fn is_slash_prefix(buffer: &str) -> bool {
    let Some(rest) = buffer.strip_prefix('/') else {
        return false;
    };
    rest.chars().all(|c| !c.is_whitespace())
}

pub fn slash_matches(buffer: &str) -> Vec<&'static SlashEntry> {
    if !is_slash_prefix(buffer) {
        return Vec::new();
    }
    slash_commands()
        .iter()
        .filter(|entry| entry.command.starts_with(buffer))
        .collect()
}

pub fn slash_visible(buffer: &str) -> bool {
    !slash_matches(buffer).is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slash_prefix_exits_only() {
        let names: Vec<_> = slash_matches("/ex").iter().map(|e| e.command).collect();
        assert_eq!(names, vec!["/exit"]);
        assert!(!slash_commands().iter().any(|e| e.command == "/quit"));
        assert_eq!(slash_matches("/exz").len(), 0);
        assert!(!slash_visible("/resume "));
        assert_eq!(slash_matches("/").len(), 8);
    }

    #[test]
    fn command_descriptions_follow_grok_build_style_without_renaming_commands() {
        let rows: Vec<_> = slash_commands()
            .iter()
            .map(|entry| (entry.command, entry.help, entry.tab))
            .collect();
        assert_eq!(
            rows,
            vec![
                (
                    "/help",
                    "Browse commands and keyboard shortcuts",
                    "/help"
                ),
                (
                    "/always-approve",
                    "Enable always-approve mode (skip all permission prompts)",
                    "/always-approve"
                ),
                (
                    "/accept-edits",
                    "Enable accept-edits mode (auto-approve file edits)",
                    "/accept-edits"
                ),
                ("/resume", "Resume a previous session", "/resume"),
                ("/clear", "Start a new session", "/clear"),
                ("/compact", "Compact conversation history", "/compact"),
                ("/rewind", "Rewind to a previous turn", "/rewind "),
                ("/exit", "Quit the application", "/exit"),
            ]
        );
    }
}
