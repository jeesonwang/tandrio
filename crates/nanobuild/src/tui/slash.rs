pub struct SlashEntry {
    pub command: &'static str,
    pub help: &'static str,
    pub tab: &'static str,
    pub ghost: &'static str,
}

const COMMANDS: &[SlashEntry] = &[
    SlashEntry {
        command: "/help",
        help: "Browse commands and keyboard shortcuts",
        tab: "/help",
        ghost: "",
    },
    SlashEntry {
        command: "/always-approve",
        help: "Toggle always-approve mode (skip all permission prompts)",
        tab: "/always-approve",
        ghost: "",
    },
    SlashEntry {
        command: "/accept-edits",
        help: "Toggle accept-edits mode (auto-approve file edits)",
        tab: "/accept-edits",
        ghost: "",
    },
    SlashEntry {
        command: "/new",
        help: "Start a new session",
        tab: "/new",
        ghost: "",
    },
    SlashEntry {
        command: "/resume",
        help: "Resume a previous session",
        tab: "/resume",
        ghost: "",
    },
    SlashEntry {
        command: "/delete",
        help: "Delete this session",
        tab: "/delete",
        ghost: "",
    },
    SlashEntry {
        command: "/compact",
        help: "Compact conversation [focus]",
        tab: "/compact",
        ghost: " [focus]",
    },
    SlashEntry {
        command: "/rewind",
        help: "Rewind to a previous turn",
        tab: "/rewind ",
        ghost: " [N]",
    },
    SlashEntry {
        command: "/mcp",
        help: "List MCP servers or reconnect one",
        tab: "/mcp",
        ghost: " [reconnect <server>]",
    },
    SlashEntry {
        command: "/skills",
        help: "List skills or reload the catalog",
        tab: "/skills",
        ghost: "",
    },
    SlashEntry {
        command: "/skill",
        help: "Invoke a skill by name",
        tab: "/skill ",
        ghost: " <name>",
    },
    SlashEntry {
        command: "/exit",
        help: "Quit the application",
        tab: "/exit",
        ghost: "",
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

fn is_subsequence(haystack: &str, needle: &str) -> bool {
    let mut chars = haystack.chars();
    needle.chars().all(|want| chars.any(|got| got == want))
}

fn slash_match_rank(buffer: &str, entry: &SlashEntry) -> Option<u8> {
    if buffer == "/" {
        return Some(0);
    }
    if entry.command.starts_with(buffer) {
        return Some(1);
    }
    let needle = buffer.to_ascii_lowercase();
    if is_subsequence(&entry.command.to_ascii_lowercase(), &needle) {
        return Some(2);
    }
    let help_needle = needle.trim_start_matches('/');
    if help_needle.len() >= 3 && entry.help.to_ascii_lowercase().contains(help_needle) {
        return Some(3);
    }
    None
}

pub fn slash_matches(buffer: &str) -> Vec<&'static SlashEntry> {
    if !is_slash_prefix(buffer) {
        return Vec::new();
    }
    let mut ranked: Vec<(u8, usize, &'static SlashEntry)> = slash_commands()
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            slash_match_rank(buffer, entry).map(|rank| (rank, index, entry))
        })
        .collect();
    ranked.sort_by_key(|(rank, index, _)| (*rank, *index));
    ranked.into_iter().map(|(_, _, entry)| entry).collect()
}

pub fn slash_visible(buffer: &str) -> bool {
    !slash_matches(buffer).is_empty()
}

pub fn slash_ghost(buffer: &str, entry: &SlashEntry) -> String {
    if !entry.command.starts_with(buffer) {
        return String::new();
    }
    let mut ghost = entry.command[buffer.len()..].to_string();
    ghost.push_str(entry.ghost);
    ghost
}

pub struct HelpRow {
    pub label: String,
    pub detail: String,
    pub heading: bool,
}

pub fn help_overlay_rows(session_id: &str) -> Vec<HelpRow> {
    let mut rows = vec![
        HelpRow {
            label: format!("session {session_id}"),
            detail: String::new(),
            heading: false,
        },
        HelpRow {
            label: "Keyboard".into(),
            detail: String::new(),
            heading: true,
        },
    ];
    for (label, detail) in [
        ("Esc", "dismiss overlay; empty input arms rewind / clear"),
        ("Esc Esc", "rewind or clear draft"),
        ("Enter", "submit"),
        ("Shift+Enter", "newline"),
        ("Tab", "complete slash / focus scrollback"),
        ("↑/↓", "move overlay or cursor"),
        ("PageUp/PageDown", "page overlay or transcript"),
        ("Ctrl+C", "cancel turn"),
        ("Ctrl+D", "exit when input is empty"),
        ("Ctrl+R", "resume session"),
        ("Ctrl+Z", "undo"),
        ("?", "this help (empty input)"),
        ("y / a / w / n", "permission once / session / always / deny"),
    ] {
        rows.push(HelpRow {
            label: label.into(),
            detail: detail.into(),
            heading: false,
        });
    }
    rows.push(HelpRow {
        label: "Commands".into(),
        detail: String::new(),
        heading: true,
    });
    for entry in slash_commands() {
        rows.push(HelpRow {
            label: entry.command.into(),
            detail: entry.help.into(),
            heading: false,
        });
    }
    rows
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
        assert_eq!(slash_matches("/").len(), 12);
    }

    #[test]
    fn slash_fuzzy_matches_command_subsequence_and_help() {
        let names: Vec<_> = slash_matches("/ae").iter().map(|e| e.command).collect();
        assert_eq!(names, vec!["/always-approve", "/accept-edits"]);
        let skip: Vec<_> = slash_matches("/skip").iter().map(|e| e.command).collect();
        assert_eq!(skip, vec!["/always-approve"]);
        assert!(slash_matches("/a")
            .iter()
            .any(|entry| entry.command == "/accept-edits"));
        assert!(!slash_matches("/a")
            .iter()
            .any(|entry| entry.command == "/help"));
    }

    #[test]
    fn slash_ghost_completes_command_and_argument_hint() {
        let compact = slash_commands()
            .iter()
            .find(|entry| entry.command == "/compact")
            .unwrap();
        assert_eq!(slash_ghost("/comp", compact), "act [focus]");
        assert_eq!(slash_ghost("/compact", compact), " [focus]");
        let resume = slash_commands()
            .iter()
            .find(|entry| entry.command == "/resume")
            .unwrap();
        assert_eq!(slash_ghost("/re", resume), "sume");
        assert_eq!(slash_ghost("/ae", compact), "");
    }

    #[test]
    fn command_descriptions_follow_grok_build_style_without_renaming_commands() {
        let rows: Vec<_> = slash_commands()
            .iter()
            .map(|entry| (entry.command, entry.help, entry.tab, entry.ghost))
            .collect();
        assert_eq!(
            rows,
            vec![
                (
                    "/help",
                    "Browse commands and keyboard shortcuts",
                    "/help",
                    ""
                ),
                (
                    "/always-approve",
                    "Toggle always-approve mode (skip all permission prompts)",
                    "/always-approve",
                    ""
                ),
                (
                    "/accept-edits",
                    "Toggle accept-edits mode (auto-approve file edits)",
                    "/accept-edits",
                    ""
                ),
                ("/new", "Start a new session", "/new", ""),
                ("/resume", "Resume a previous session", "/resume", ""),
                ("/delete", "Delete this session", "/delete", ""),
                (
                    "/compact",
                    "Compact conversation [focus]",
                    "/compact",
                    " [focus]"
                ),
                ("/rewind", "Rewind to a previous turn", "/rewind ", " [N]"),
                (
                    "/mcp",
                    "List MCP servers or reconnect one",
                    "/mcp",
                    " [reconnect <server>]"
                ),
                (
                    "/skills",
                    "List skills or reload the catalog",
                    "/skills",
                    ""
                ),
                ("/skill", "Invoke a skill by name", "/skill ", " <name>"),
                ("/exit", "Quit the application", "/exit", ""),
            ]
        );
    }

    #[test]
    fn help_overlay_rows_include_shortcuts_and_commands() {
        let rows = help_overlay_rows("sess-1");
        assert_eq!(rows[0].label, "session sess-1");
        assert!(rows
            .iter()
            .any(|row| row.heading && row.label == "Keyboard"));
        assert!(rows.iter().any(|row| row.label == "Ctrl+R"));
        assert!(rows
            .iter()
            .any(|row| row.heading && row.label == "Commands"));
        assert!(rows
            .iter()
            .any(|row| row.label == "/help" && row.detail.contains("keyboard shortcuts")));
        assert!(!rows.iter().any(|row| row.label == "/quit"));
    }
}
