pub struct SlashEntry {
    pub command: &'static str,
    pub help: &'static str,
    pub tab: &'static str,
}

const COMMANDS: &[SlashEntry] = &[
    SlashEntry {
        command: "/help",
        help: "show this list",
        tab: "/help",
    },
    SlashEntry {
        command: "/always-approve",
        help: "auto-approve remaining tool calls",
        tab: "/always-approve",
    },
    SlashEntry {
        command: "/accept-edits",
        help: "auto-approve file edits this session",
        tab: "/accept-edits",
    },
    SlashEntry {
        command: "/resume",
        help: "list sessions, or switch to one",
        tab: "/resume ",
    },
    SlashEntry {
        command: "/clear",
        help: "start a new session (keeps the old JSONL)",
        tab: "/clear",
    },
    SlashEntry {
        command: "/compact",
        help: "summarize older turns",
        tab: "/compact",
    },
    SlashEntry {
        command: "/rewind",
        help: "restore files and conversation to prompt N",
        tab: "/rewind ",
    },
    SlashEntry {
        command: "/exit",
        help: "exit",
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
}
