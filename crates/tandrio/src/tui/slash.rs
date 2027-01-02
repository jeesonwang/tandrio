use skills::SkillInfo;

use crate::input::{
    parse_tui_changes_command, TuiChangesCommand, BUILTIN_SLASH_NAMES, TUI_ONLY_SLASH_NAMES,
};

use super::search_highlight::subsequence_indices;

pub struct SlashEntry {
    pub command: &'static str,
    pub help: &'static str,
    pub tab: &'static str,
    pub ghost: &'static str,
}

pub use crate::ui::SkillSlashEntry;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlashEntryView {
    pub command: String,
    pub help: String,
    pub tab: String,
    pub ghost: String,
}

impl SlashEntryView {
    pub fn command(&self) -> &str {
        &self.command
    }

    pub fn help(&self) -> &str {
        &self.help
    }

    pub fn ghost(&self) -> &str {
        &self.ghost
    }

    fn from_static(entry: &SlashEntry) -> Self {
        Self {
            command: entry.command.to_string(),
            help: entry.help.to_string(),
            tab: entry.tab.to_string(),
            ghost: entry.ghost.to_string(),
        }
    }

    fn from_static_for_scope(entry: &SlashEntry, subagent_active: bool) -> Self {
        if subagent_active {
            match entry.command {
                "/subagents" => {
                    return Self {
                        command: entry.command.to_string(),
                        help: "List subagents".to_string(),
                        tab: entry.tab.to_string(),
                        ghost: String::new(),
                    };
                }
                "/mcps" => {
                    return Self {
                        command: entry.command.to_string(),
                        help: "List MCP servers (read-only)".to_string(),
                        tab: entry.tab.to_string(),
                        ghost: String::new(),
                    };
                }
                "/skills" => {
                    return Self {
                        command: entry.command.to_string(),
                        help: "List skills or invoke one".to_string(),
                        tab: entry.tab.to_string(),
                        ghost: " [<name>]".to_string(),
                    };
                }
                _ => {}
            }
        }
        Self::from_static(entry)
    }

    fn from_skill(entry: &SkillSlashEntry) -> Self {
        Self {
            command: entry.command.clone(),
            help: entry.help.clone(),
            tab: entry.tab.clone(),
            ghost: String::new(),
        }
    }
}

pub(super) fn slash_help(text: &str) -> String {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    tools::sanitize_display_text(&normalized).replace('\t', "    ")
}

pub fn skill_slash_entries(skills: &[SkillInfo]) -> Vec<SkillSlashEntry> {
    let mut rows: Vec<_> = skills
        .iter()
        .filter(|s| {
            s.enabled
                && s.user_invocable
                && !BUILTIN_SLASH_NAMES.contains(&s.name.as_str())
                && !TUI_ONLY_SLASH_NAMES.contains(&s.name.as_str())
        })
        .map(|s| SkillSlashEntry {
            command: format!("/{}", s.name),
            help: slash_help(&s.description),
            tab: format!("/{} ", s.name),
        })
        .collect();
    rows.sort_by(|a, b| a.command.cmp(&b.command));
    rows
}

const COMMANDS: &[SlashEntry] = &[
    SlashEntry {
        command: "/help",
        help: "Browse commands and keyboard shortcuts",
        tab: "/help ",
        ghost: "",
    },
    SlashEntry {
        command: "/permissions",
        help: "Switch permission mode for this session",
        tab: "/permissions ",
        ghost: " [default|accept-edits|auto|always-approve]",
    },
    SlashEntry {
        command: "/new",
        help: "Start a new session",
        tab: "/new ",
        ghost: " [--worktree | --no-worktree]",
    },
    SlashEntry {
        command: "/resume",
        help: "Resume a previous session",
        tab: "/resume ",
        ghost: "",
    },
    SlashEntry {
        command: "/fork",
        help: "Fork this session with an optional title",
        tab: "/fork ",
        ghost: " [--worktree | --no-worktree] [title]",
    },
    SlashEntry {
        command: "/worktree",
        help: "List or prune managed Git worktrees",
        tab: "/worktree ",
        ghost: " [list | prune [--dry-run]]",
    },
    SlashEntry {
        command: "/delete",
        help: "Delete this session",
        tab: "/delete ",
        ghost: "",
    },
    SlashEntry {
        command: "/compact",
        help: "Compact conversation history",
        tab: "/compact ",
        ghost: " compaction instructions",
    },
    SlashEntry {
        command: "/rewind",
        help: "Rewind to a previous turn",
        tab: "/rewind ",
        ghost: "",
    },
    SlashEntry {
        command: "/mcps",
        help: "List MCP servers or reconnect one",
        tab: "/mcps ",
        ghost: " [reconnect <server>]",
    },
    SlashEntry {
        command: "/skills",
        help: "List skills, reload, or invoke one",
        tab: "/skills ",
        ghost: " [reload | <name>]",
    },
    SlashEntry {
        command: "/reload",
        help: "Reload providers, models, AGENTS.md, skills, and subagent roles",
        tab: "/reload ",
        ghost: "",
    },
    SlashEntry {
        command: "/subagents",
        help: "List subagents or close a completed session by ID",
        tab: "/subagents ",
        ghost: " [close <session_id>]",
    },
    SlashEntry {
        command: "/agents",
        help: "Browse agent roles",
        tab: "/agents ",
        ghost: "",
    },
    SlashEntry {
        command: "/copy",
        help: "Copy an assistant reply",
        tab: "/copy ",
        ghost: " [last]",
    },
    SlashEntry {
        command: "/status",
        help: "Show session status and recent notifications",
        tab: "/status ",
        ghost: "",
    },
    SlashEntry {
        command: "/context",
        help: "Show context usage by source and prompt",
        tab: "/context ",
        ghost: "",
    },
    SlashEntry {
        command: "/model",
        help: "Switch model or small model for this session",
        tab: "/model ",
        ghost: " [provider/id | --small <model|none>]",
    },
    SlashEntry {
        command: "/effort",
        help: "Set reasoning effort for this model",
        tab: "/effort ",
        ghost: " [level]",
    },
    SlashEntry {
        command: "/rename",
        help: "Rename this session",
        tab: "/rename ",
        ghost: " [title | --reset]",
    },
    SlashEntry {
        command: "/queue",
        help: "Review queued prompts",
        tab: "/queue ",
        ghost: "",
    },
    SlashEntry {
        command: "/steer",
        help: "Toggle mid-turn queue vs steer",
        tab: "/steer ",
        ghost: "",
    },
    SlashEntry {
        command: "/settings",
        help: "Change session preferences",
        tab: "/settings ",
        ghost: "",
    },
    SlashEntry {
        command: "/tasks",
        help: "List and manage background tasks",
        tab: "/tasks ",
        ghost: "",
    },
    SlashEntry {
        command: "/changes",
        help: "Show files changed this turn",
        tab: "/changes ",
        ghost: "",
    },
    SlashEntry {
        command: "/exit",
        help: "Quit the application",
        tab: "/exit ",
        ghost: "",
    },
];

pub fn slash_commands() -> &'static [SlashEntry] {
    COMMANDS
}

/// True iff `buffer` matches `^/[^\s]*$`.
pub(crate) fn is_slash_prefix(buffer: &str) -> bool {
    let Some(rest) = buffer.strip_prefix('/') else {
        return false;
    };
    rest.chars().all(|c| !c.is_whitespace())
}

/// `/name` on the first line, after a known command has a trailing separator
/// and the cursor is not inside the name. The trailing space is not included.
pub(crate) fn slash_completed_command_range(
    buffer: &str,
    cursor: usize,
    is_known: impl Fn(&str) -> bool,
) -> Option<(usize, usize)> {
    let first_line_end = buffer.find('\n').unwrap_or(buffer.len());
    let first_line = &buffer[..first_line_end];
    let rest = first_line.strip_prefix('/')?;
    let name_len = rest.find(char::is_whitespace)?;
    if name_len == 0 {
        return None;
    }
    let command_end = 1 + name_len;
    let command = &first_line[..command_end];
    if !is_known(command) {
        return None;
    }
    if cursor < first_line_end && (1..command_end).contains(&cursor) {
        return None;
    }
    Some((0, command_end))
}

fn slash_match_rank(buffer: &str, command: &str) -> Option<u8> {
    if buffer == "/" {
        return Some(match command {
            "/help" => 0,
            "/new" => 1,
            "/resume" => 2,
            "/model" => 3,
            "/status" => 4,
            _ => 5,
        });
    }
    if command == buffer {
        return Some(0);
    }
    if command.starts_with(buffer) {
        return Some(1);
    }
    if subsequence_indices(command, buffer).is_some() {
        return Some(2);
    }
    None
}

#[cfg(test)]
pub fn slash_matches(buffer: &str) -> Vec<&'static SlashEntry> {
    if !is_slash_prefix(buffer) {
        return Vec::new();
    }
    let mut ranked: Vec<(u8, usize, &'static SlashEntry)> = slash_commands()
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            slash_match_rank(buffer, entry.command).map(|rank| (rank, index, entry))
        })
        .collect();
    ranked.sort_by_key(|(rank, index, _)| (*rank, *index));
    ranked.into_iter().map(|(_, _, entry)| entry).collect()
}

pub(crate) fn is_builtin_allowed_in_scope(command: &str, subagent_active: bool) -> bool {
    if !subagent_active {
        return true;
    }
    matches!(
        parse_tui_changes_command(command),
        Some(TuiChangesCommand::Open)
    ) || matches!(
        crate::input::parse_input(command),
        crate::input::ParsedInput::Slash(ref cmd)
            if crate::input::is_subagent_allowed_command(cmd)
    )
}

pub fn slash_matches_for_scope(
    query: &str,
    skills: &[SkillSlashEntry],
    subagent_active: bool,
) -> Vec<SlashEntryView> {
    if !is_slash_prefix(query) {
        return Vec::new();
    }
    let mut ranked: Vec<(u8, u8, usize, SlashEntryView)> = slash_commands()
        .iter()
        .enumerate()
        .filter(|(_, entry)| is_builtin_allowed_in_scope(entry.command, subagent_active))
        .filter_map(|(index, entry)| {
            slash_match_rank(query, entry.command).map(|rank| {
                (
                    0,
                    rank,
                    index,
                    SlashEntryView::from_static_for_scope(entry, subagent_active),
                )
            })
        })
        .collect();
    ranked.extend(skills.iter().enumerate().filter_map(|(index, entry)| {
        slash_match_rank(query, &entry.command)
            .map(|rank| (1, rank, index, SlashEntryView::from_skill(entry)))
    }));
    ranked.sort_by_key(|(group, rank, index, _)| (*rank, *group, *index));
    ranked.into_iter().map(|(_, _, _, entry)| entry).collect()
}

#[cfg(test)]
pub fn slash_matches_with(buffer: &str, skills: &[SkillSlashEntry]) -> Vec<SlashEntryView> {
    slash_matches_for_scope(buffer, skills, false)
}

#[cfg(test)]
pub fn slash_visible(buffer: &str) -> bool {
    !slash_matches(buffer).is_empty()
}

pub fn slash_ghost(buffer: &str, command: &str, ghost: &str) -> String {
    if !command.starts_with(buffer) {
        return String::new();
    }
    let mut out = command[buffer.len()..].to_string();
    out.push_str(ghost);
    out
}

/// Argument hint after a completed `/command ` while the user has not typed args.
/// The leading space lives in the buffer, so the returned hint has none.
pub fn slash_argument_ghost_for_scope(
    buffer: &str,
    cursor: usize,
    subagent_active: bool,
) -> String {
    let known = |cmd: &str| {
        slash_commands()
            .iter()
            .any(|entry| entry.command == cmd && is_builtin_allowed_in_scope(cmd, subagent_active))
    };
    let Some((start, end)) = slash_completed_command_range(buffer, cursor, known) else {
        return String::new();
    };
    if cursor != buffer.len() {
        return String::new();
    }
    let rest = &buffer[end..];
    if rest.is_empty() || !rest.chars().all(|c| c == ' ' || c == '\t') {
        return String::new();
    }
    let command = &buffer[start..end];
    if subagent_active {
        match command {
            "/mcps" | "/subagents" => return String::new(),
            "/skills" => return "[<name>]".to_string(),
            _ => {}
        }
    }
    slash_commands()
        .iter()
        .find(|entry| entry.command == command)
        .map(|entry| entry.ghost.trim_start().to_string())
        .filter(|hint| !hint.is_empty())
        .unwrap_or_default()
}

/// Argument hint after a completed `/command ` while the user has not typed args.
/// The leading space lives in the buffer, so the returned hint has none.
#[cfg(test)]
pub fn slash_argument_ghost(buffer: &str, cursor: usize) -> String {
    slash_argument_ghost_for_scope(buffer, cursor, false)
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
        (
            "Esc",
            "dismiss overlay or unfocus queue; draft arms clear; empty input arms rewind",
        ),
        ("Esc Esc", "rewind or clear draft"),
        ("Enter", "send or follow up during a turn (default: steer)"),
        ("Ctrl+Q", "queue a message for after this turn"),
        ("empty ↑", "review pending messages"),
        (
            "Queue",
            "Enter steer · e edit · d delete · j/k move · x interrupt & run after confirmation",
        ),
        (
            "Ctrl+Enter / Ctrl+O",
            "steer the current turn without stopping it",
        ),
        ("Shift+Enter", "newline"),
        (
            "Tab",
            "complete slash or @ / jump to unread agent reply / focus scrollback",
        ),
        (
            "Shift+Tab",
            "cycle default / accept-edits / auto / always-approve (subject to workspace trust)",
        ),
        ("@", "mention a file"),
        ("→", "insert highlighted @ mention"),
        ("↑/↓", "move overlay or cursor"),
        ("PageUp/PageDown", "page overlay or transcript"),
        ("Ctrl+V / Alt+V", "paste a clipboard image"),
        (
            "Ctrl+C",
            "close a picker. In the queue or composer, stop the turn and restore queued input",
        ),
        ("Ctrl+D", "exit when input is empty"),
        ("Ctrl+R", "replace draft with a sent prompt (Ctrl+Z undo)"),
        ("Ctrl+T", "collapse or expand the todo list"),
        ("Ctrl+A", "move to the start of the current line"),
        ("Ctrl+E", "move to the end of the current line"),
        ("Ctrl+U", "cut back to the start of the current line"),
        ("Ctrl+K", "cut forward to the end of the current line"),
        ("Ctrl+W", "cut the previous whitespace-delimited word"),
        ("Ctrl+Backspace", "delete the previous word"),
        ("Ctrl+Delete", "delete the next word"),
        ("Ctrl+Y", "insert the last cut at the cursor"),
        ("Ctrl+Z", "undo"),
        ("Ctrl+Shift+Z", "redo"),
        ("? / Ctrl+.", "this help (? needs empty input)"),
    ] {
        rows.push(HelpRow {
            label: label.into(),
            detail: detail.into(),
            heading: false,
        });
    }
    let choices = super::card::PERMISSION_CHOICES;
    rows.push(HelpRow {
        label: choices.map(|choice| choice.key.to_string()).join(" / "),
        detail: format!(
            "permission: {} (when available)",
            choices
                .map(|choice| match choice.key {
                    'c' => "deny and guide".to_string(),
                    _ => choice.label.to_lowercase(),
                })
                .join(" / ")
        ),
        heading: false,
    });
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

pub fn help_modal_sections(session_id: &str) -> (String, Vec<HelpRow>, Vec<HelpRow>) {
    let rows = help_overlay_rows(session_id);
    // The first help row is the session subtitle. Headings separate the remaining sections.
    let session = rows
        .first()
        .filter(|row| !row.heading)
        .map(|row| row.label.clone())
        .unwrap_or_default();
    let mut keyboard = Vec::new();
    let mut commands = Vec::new();
    let mut section = 0u8;
    for row in rows.into_iter().skip(1) {
        if row.heading {
            section = if row.label == "Commands" { 2 } else { 1 };
            continue;
        }
        if section == 2 {
            commands.push(row);
        } else {
            keyboard.push(row);
        }
    }
    (session, keyboard, commands)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slash_prefix_exits_only() {
        let names: Vec<_> = slash_matches("/exi").iter().map(|e| e.command).collect();
        assert_eq!(names, vec!["/exit"]);
        assert!(!slash_commands().iter().any(|e| e.command == "/quit"));
        assert_eq!(slash_matches("/exz").len(), 0);
        assert!(!slash_visible("/resume "));
        assert_eq!(slash_matches("/").len(), 26);
    }

    #[test]
    fn completed_slash_range_covers_command_not_trailing_space() {
        let known = |cmd: &str| cmd == "/resume" || cmd == "/compact";
        assert_eq!(
            slash_completed_command_range("/resume ", "/resume ".len(), known),
            Some((0, "/resume".len()))
        );
        assert_eq!(slash_completed_command_range("/res", 4, known), None);
        assert_eq!(slash_completed_command_range("/resume", 7, known), None);
        assert_eq!(slash_completed_command_range("/resume ", 3, known), None);
        assert_eq!(slash_completed_command_range("/unknown ", 9, known), None);
        assert_eq!(
            slash_completed_command_range("/compact focus", "/compact focus".len(), known),
            Some((0, "/compact".len()))
        );
    }

    #[test]
    fn slash_matches_root_prioritizes_session_commands() {
        let names: Vec<_> = slash_matches("/").iter().map(|e| e.command).collect();
        assert_eq!(
            &names[..5],
            ["/help", "/new", "/resume", "/model", "/status"]
        );
        let skills = names.iter().position(|c| *c == "/skills").expect("/skills");
        let copy = names.iter().position(|c| *c == "/copy").expect("/copy");
        let effort = names.iter().position(|c| *c == "/effort").expect("/effort");
        let rename = names.iter().position(|c| *c == "/rename").expect("/rename");
        let queue = names.iter().position(|c| *c == "/queue").expect("/queue");
        let steer = names.iter().position(|c| *c == "/steer").expect("/steer");
        let settings = names
            .iter()
            .position(|c| *c == "/settings")
            .expect("/settings");
        let tasks = names.iter().position(|c| *c == "/tasks").expect("/tasks");
        let changes = names
            .iter()
            .position(|c| *c == "/changes")
            .expect("/changes");
        let exit = names.iter().position(|c| *c == "/exit").expect("/exit");
        assert!(
            skills < copy
                && copy < effort
                && effort < rename
                && rename < queue
                && queue < steer
                && steer < settings
                && settings < tasks
                && tasks < changes
                && changes < exit,
            "{names:?}"
        );
        assert_eq!(names.len(), 26);
    }

    #[test]
    fn slash_matches_root_lists_queue_after_rename() {
        let names: Vec<_> = slash_matches("/").iter().map(|e| e.command).collect();
        let rename = names.iter().position(|c| *c == "/rename").expect("/rename");
        let queue = names.iter().position(|c| *c == "/queue").expect("/queue");
        let exit = names.iter().position(|c| *c == "/exit").expect("/exit");
        assert!(rename < queue && queue < exit, "{names:?}");
        assert!(slash_commands()
            .iter()
            .any(|entry| entry.command == "/queue" && entry.help == "Review queued prompts"));
    }

    #[test]
    fn slash_fuzzy_matches_command_subsequence_not_help() {
        let names: Vec<_> = slash_matches("/ae").iter().map(|e| e.command).collect();
        assert_eq!(names, vec!["/subagents", "/agents", "/rename", "/changes"]);
        let pm_names: Vec<_> = slash_matches("/pm").iter().map(|e| e.command).collect();
        assert_eq!(pm_names, vec!["/permissions"]);
        assert_eq!(
            slash_argument_ghost("/permissions ", "/permissions ".len()),
            "[default|accept-edits|auto|always-approve]"
        );
        assert!(
            slash_matches("/skip").is_empty(),
            "help text must not rank commands: {:?}",
            slash_matches("/skip")
                .iter()
                .map(|e| e.command)
                .collect::<Vec<_>>()
        );
        assert!(slash_matches("/a")
            .iter()
            .any(|entry| entry.command == "/agents"));
        assert!(!slash_matches("/a")
            .iter()
            .any(|entry| entry.command == "/help"));
    }

    #[test]
    fn slash_matches_review_does_not_rank_queue_first() {
        let names: Vec<_> = slash_matches("/review").iter().map(|e| e.command).collect();
        assert_ne!(names.first().copied(), Some("/queue"), "{names:?}");
        assert!(
            !names.contains(&"/queue"),
            "/review must not match /queue via help: {names:?}"
        );
        let assistant: Vec<_> = slash_matches("/assistant")
            .iter()
            .map(|e| e.command)
            .collect();
        assert_ne!(assistant.first().copied(), Some("/copy"), "{assistant:?}");
        assert!(
            !assistant.contains(&"/copy"),
            "/assistant must not match /copy via help: {assistant:?}"
        );
    }

    #[test]
    fn exact_skill_beats_builtin_prefix() {
        let skills = [SkillSlashEntry {
            command: "/ex".into(),
            help: "Example".into(),
            tab: "/ex ".into(),
        }];
        let hits = slash_matches_with("/ex", &skills);
        assert_eq!(hits[0].command(), "/ex");
        assert_eq!(hits[1].command(), "/exit");
    }

    #[test]
    fn slash_matches_review_skill_beats_queue() {
        let skills = vec![SkillSlashEntry {
            command: "/review".into(),
            help: "Review the diff.".into(),
            tab: "/review".into(),
        }];
        let names: Vec<_> = slash_matches_with("/review", &skills)
            .into_iter()
            .map(|e| e.command)
            .collect();
        assert_eq!(
            names.first().map(String::as_str),
            Some("/review"),
            "{names:?}"
        );
        let review = names.iter().position(|name| name == "/review");
        let queue = names.iter().position(|name| name == "/queue");
        assert!(
            queue.is_none() || review < queue,
            "review skill must beat /queue: {names:?}"
        );
        let revi: Vec<_> = slash_matches_with("/revi", &skills)
            .into_iter()
            .map(|e| e.command)
            .collect();
        assert_eq!(
            revi.first().map(String::as_str),
            Some("/review"),
            "{revi:?}"
        );
        assert!(
            !revi.iter().any(|name| name == "/queue"),
            "/revi must not match /queue via help: {revi:?}"
        );
    }

    #[test]
    fn slash_ghost_completes_command_and_argument_hint() {
        let compact = slash_commands()
            .iter()
            .find(|entry| entry.command == "/compact")
            .unwrap();
        assert_eq!(
            slash_ghost("/comp", compact.command, compact.ghost),
            "act compaction instructions"
        );
        assert_eq!(
            slash_ghost("/compact", compact.command, compact.ghost),
            " compaction instructions"
        );
        assert_eq!(
            slash_argument_ghost("/compact ", "/compact ".len()),
            "compaction instructions"
        );
        assert_eq!(slash_argument_ghost("/compact", "/compact".len()), "");
        assert_eq!(
            slash_argument_ghost("/compact focus", "/compact focus".len()),
            ""
        );
        assert_eq!(slash_argument_ghost("/compact ", "/compact".len()), "");
        assert_eq!(slash_argument_ghost("/resume ", "/resume ".len()), "");
        let resume = slash_commands()
            .iter()
            .find(|entry| entry.command == "/resume")
            .unwrap();
        assert_eq!(slash_ghost("/re", resume.command, resume.ghost), "sume");
        assert_eq!(slash_ghost("/ae", compact.command, compact.ghost), "");
    }

    #[test]
    fn command_descriptions_match_expected_copy_without_renaming_commands() {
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
                    "/help ",
                    ""
                ),
                (
                    "/permissions",
                    "Switch permission mode for this session",
                    "/permissions ",
                    " [default|accept-edits|auto|always-approve]"
                ),
                (
                    "/new",
                    "Start a new session",
                    "/new ",
                    " [--worktree | --no-worktree]"
                ),
                ("/resume", "Resume a previous session", "/resume ", ""),
                (
                    "/fork",
                    "Fork this session with an optional title",
                    "/fork ",
                    " [--worktree | --no-worktree] [title]"
                ),
                (
                    "/worktree",
                    "List or prune managed Git worktrees",
                    "/worktree ",
                    " [list | prune [--dry-run]]"
                ),
                ("/delete", "Delete this session", "/delete ", ""),
                (
                    "/compact",
                    "Compact conversation history",
                    "/compact ",
                    " compaction instructions"
                ),
                ("/rewind", "Rewind to a previous turn", "/rewind ", ""),
                (
                    "/mcps",
                    "List MCP servers or reconnect one",
                    "/mcps ",
                    " [reconnect <server>]"
                ),
                (
                    "/skills",
                    "List skills, reload, or invoke one",
                    "/skills ",
                    " [reload | <name>]"
                ),
                (
                    "/reload",
                    "Reload providers, models, AGENTS.md, skills, and subagent roles",
                    "/reload ",
                    ""
                ),
                (
                    "/subagents",
                    "List subagents or close a completed session by ID",
                    "/subagents ",
                    " [close <session_id>]",
                ),
                ("/agents", "Browse agent roles", "/agents ", ""),
                ("/copy", "Copy an assistant reply", "/copy ", " [last]"),
                (
                    "/status",
                    "Show session status and recent notifications",
                    "/status ",
                    ""
                ),
                (
                    "/context",
                    "Show context usage by source and prompt",
                    "/context ",
                    ""
                ),
                (
                    "/model",
                    "Switch model or small model for this session",
                    "/model ",
                    " [provider/id | --small <model|none>]"
                ),
                (
                    "/effort",
                    "Set reasoning effort for this model",
                    "/effort ",
                    " [level]"
                ),
                (
                    "/rename",
                    "Rename this session",
                    "/rename ",
                    " [title | --reset]"
                ),
                ("/queue", "Review queued prompts", "/queue ", ""),
                ("/steer", "Toggle mid-turn queue vs steer", "/steer ", ""),
                ("/settings", "Change session preferences", "/settings ", ""),
                ("/tasks", "List and manage background tasks", "/tasks ", ""),
                ("/changes", "Show files changed this turn", "/changes ", ""),
                ("/exit", "Quit the application", "/exit ", ""),
            ]
        );
    }

    #[test]
    fn help_modal_sections_split_keyboard_and_commands() {
        let (session, keyboard, commands) = help_modal_sections("sess-1");
        assert_eq!(session, "session sess-1");
        assert!(keyboard.iter().any(|row| row.label == "Esc"));
        assert!(commands.iter().any(|row| row.label == "/exit"), "has /exit");
        assert!(!keyboard.iter().any(|row| row.heading));
        assert!(!commands.iter().any(|row| row.heading));
        let enter = keyboard
            .iter()
            .find(|row| row.label == "Enter")
            .expect("Enter help row");
        assert_eq!(
            enter.detail,
            "send or follow up during a turn (default: steer)"
        );
        let ctrl_enter = keyboard
            .iter()
            .find(|row| row.label == "Ctrl+Enter / Ctrl+O")
            .expect("Ctrl+Enter / Ctrl+O help row");
        assert_eq!(
            ctrl_enter.detail,
            "steer the current turn without stopping it"
        );
    }

    #[test]
    fn readline_editing_shortcuts_are_listed_in_help() {
        let (_, keyboard, _) = help_modal_sections("test-session");
        for shortcut in [
            "Ctrl+A",
            "Ctrl+E",
            "Ctrl+U",
            "Ctrl+K",
            "Ctrl+W",
            "Ctrl+Backspace",
            "Ctrl+Delete",
            "Ctrl+Y",
            "Ctrl+Z",
            "Ctrl+Shift+Z",
        ] {
            assert!(
                keyboard.iter().any(|row| row.label == shortcut),
                "Missing keyboard shortcut from help: {shortcut}"
            );
        }
    }

    #[test]
    fn help_overlay_rows_include_shortcuts_and_commands() {
        let rows = help_overlay_rows("sess-1");
        assert_eq!(rows[0].label, "session sess-1");
        assert!(rows
            .iter()
            .any(|row| row.heading && row.label == "Keyboard"));
        assert!(rows.iter().any(|row| row.label == "Ctrl+R"));
        let ctrl_t = rows
            .iter()
            .find(|row| row.label == "Ctrl+T")
            .expect("Ctrl+T help row");
        assert_eq!(ctrl_t.detail, "collapse or expand the todo list");
        let esc = rows
            .iter()
            .find(|row| row.label == "Esc")
            .expect("Esc help row");
        assert!(
            esc.detail.contains("draft") && esc.detail.contains("rewind"),
            "Esc must distinguish draft-clear from empty rewind: {}",
            esc.detail
        );
        assert!(
            !esc.detail.contains("empty input arms rewind / clear"),
            "Esc must not treat clear as empty-input: {}",
            esc.detail
        );
        let enter = rows
            .iter()
            .find(|row| row.label == "Enter")
            .expect("Enter help row");
        assert_eq!(
            enter.detail, "send or follow up during a turn (default: steer)",
            "Enter must describe queue/steer while running: {}",
            enter.detail
        );
        let ctrl_enter = rows
            .iter()
            .find(|row| row.label == "Ctrl+Enter / Ctrl+O")
            .expect("Ctrl+Enter / Ctrl+O help row");
        assert_eq!(
            ctrl_enter.detail,
            "steer the current turn without stopping it"
        );
        let tab = rows
            .iter()
            .find(|row| row.label == "Tab")
            .expect("Tab help row");
        assert!(
            tab.detail.contains('@') || tab.detail.to_ascii_lowercase().contains("mention"),
            "Tab must mention @ complete: {}",
            tab.detail
        );
        let ctrl_c = rows
            .iter()
            .find(|row| row.label == "Ctrl+C")
            .expect("Ctrl+C help row");
        assert_eq!(
            ctrl_c.detail,
            "close a picker. In the queue or composer, stop the turn and restore queued input",
            "Ctrl+C restores the queue instead of only cancelling: {}",
            ctrl_c.detail
        );
        let shift_tab = rows
            .iter()
            .find(|row| row.label == "Shift+Tab")
            .expect("Shift+Tab help row");
        assert!(
            shift_tab.detail.contains("always-approve")
                && shift_tab.detail.contains("accept-edits")
                && shift_tab.detail.contains("default"),
            "Shift+Tab must cycle the footer permission modes: {}",
            shift_tab.detail
        );
        assert!(
            rows.iter()
                .any(|row| row.label == "@" || row.label.contains('@')),
            "Help Keyboard must list @ file mention"
        );
        assert!(
            rows.iter().any(|row| {
                (row.label.contains("Ctrl+.") || row.detail.contains("Ctrl+."))
                    && (row.label.contains('?') || row.detail.contains('?'))
            }),
            "Help must list both ? and Ctrl+."
        );
        let permission = rows
            .iter()
            .find(|row| row.label.contains("y / a / n / c"))
            .unwrap();
        assert!(permission.detail.contains("deny") && permission.detail.contains("guide"));
        assert!(!permission.detail.contains("always"));
        assert!(rows
            .iter()
            .any(|row| row.heading && row.label == "Commands"));
        assert!(rows
            .iter()
            .any(|row| row.label == "/help" && row.detail.contains("keyboard shortcuts")));
        assert!(rows.iter().any(|row| row.label == "/mcps"));
        assert!(rows
            .iter()
            .any(|row| row.label == "/copy" && row.detail.contains("assistant reply")));
        assert!(rows
            .iter()
            .any(|row| row.label == "/status" && row.detail.contains("session status")));
        assert!(rows
            .iter()
            .any(|row| row.label == "/model" && row.detail.contains("Switch model")));
        assert!(rows
            .iter()
            .any(|row| { row.label == "/effort" && row.detail.contains("Set reasoning effort") }));
        assert!(rows
            .iter()
            .any(|row| row.label == "/rename" && row.detail.contains("Rename this session")));
        assert!(rows
            .iter()
            .any(|row| row.label == "/queue" && row.detail.contains("queued prompts")));
        assert!(rows.iter().any(|row| {
            row.label == "/steer" && row.detail.contains("Toggle mid-turn queue vs steer")
        }));
        assert!(!rows.iter().any(|row| row.label == "/mcp"));
        assert!(!rows.iter().any(|row| row.label == "/skill"));
        assert!(!rows.iter().any(|row| row.label == "/quit"));
    }

    #[test]
    fn help_lists_clipboard_image_paste() {
        let (_session, keyboard, _commands) = help_modal_sections("sess-1");
        let paste = keyboard
            .iter()
            .position(|row| row.label == "Ctrl+V / Alt+V")
            .expect("clipboard image paste help row");
        assert_eq!(keyboard[paste].detail, "paste a clipboard image");
        let ctrl_c = keyboard
            .iter()
            .position(|row| row.label == "Ctrl+C")
            .expect("Ctrl+C help row");
        assert!(
            paste < ctrl_c,
            "paste row must precede Ctrl+C: paste={paste} ctrl_c={ctrl_c}"
        );
    }

    #[test]
    fn help_lists_empty_up_for_queue_and_esc_unfocus() {
        let rows = help_overlay_rows("s");
        assert!(rows
            .iter()
            .any(|r| r.label == "empty ↑" && r.detail.contains("pending messages")));
        let esc = rows.iter().find(|r| r.label == "Esc").expect("Esc");
        assert!(esc.detail.contains("unfocus queue"), "{}", esc.detail);
        assert!(rows
            .iter()
            .all(|r| !r.detail.contains("Alt+Up") && !r.label.contains("Alt+Up")));
    }

    fn sample_skill(
        name: &str,
        enabled: bool,
        user_invocable: bool,
        hint: Option<&str>,
        description: &str,
    ) -> SkillInfo {
        SkillInfo {
            name: name.into(),
            description: description.into(),
            path: std::path::PathBuf::from(format!("/tmp/{name}/SKILL.md")),
            base_directory: std::path::PathBuf::from(format!("/tmp/{name}")),
            model_base_directory: format!("/tmp/{name}"),
            source: "/tmp".into(),
            model_source: "/tmp".into(),
            hash: "h".into(),
            enabled,
            user_invocable,
            disable_model_invocation: false,
            argument_hint: hint.map(str::to_string),
        }
    }

    #[test]
    fn slash_matches_ranks_prefix_skills_before_fuzzy_builtins() {
        let skills = vec![SkillSlashEntry {
            command: "/review".into(),
            help: "Review the diff.".into(),
            tab: "/review ".into(),
        }];
        let names: Vec<_> = slash_matches_with("/re", &skills)
            .into_iter()
            .map(|e| e.command().to_string())
            .collect();
        assert_eq!(
            names,
            vec![
                "/resume".to_string(),
                "/rewind".to_string(),
                "/reload".to_string(),
                "/rename".to_string(),
                "/review".to_string(),
                "/worktree".to_string()
            ]
        );
    }

    #[test]
    fn slash_static_table_excludes_mcp_and_skill() {
        assert!(!slash_commands()
            .iter()
            .any(|e| e.command == "/mcp" || e.command == "/skill"));
        assert!(slash_commands().iter().any(|e| e.command == "/mcps"));
    }

    #[test]
    fn slash_layout_safe_skill() {
        let raw = format!("{}\r\n\x1b[31m中\x1b[0m\tZ\x07\r尾", "a".repeat(65));
        let rows = skill_slash_entries(&[sample_skill("zz", true, true, None, &raw)]);
        assert_eq!(rows[0].help, format!("{}\n中    Z\n尾", "a".repeat(65)));
    }

    #[test]
    fn skill_slash_entries_filters_sorts_and_sets_tab() {
        let skills = vec![
            sample_skill("zeta", true, true, None, "Z last"),
            sample_skill("review", true, true, Some("path"), "Review the diff."),
            sample_skill("help", true, true, None, "must not collide"),
            sample_skill("copy", true, true, None, "must not collide"),
            sample_skill("status", true, true, None, "must not collide"),
            sample_skill("model", true, true, None, "must not collide"),
            sample_skill("rename", true, true, None, "must not collide"),
            sample_skill("queue", true, true, None, "must not collide"),
            sample_skill("steer", true, true, None, "must not collide"),
            sample_skill("off", false, true, None, "disabled"),
            sample_skill("silent", true, false, None, "model only"),
        ];
        let rows = skill_slash_entries(&skills);
        let commands: Vec<_> = rows.iter().map(|row| row.command.as_str()).collect();
        assert_eq!(commands, vec!["/review", "/zeta"]);
        assert_eq!(rows[0].tab, "/review ");
        assert_eq!(rows[0].help, "Review the diff.");
        assert_eq!(rows[1].tab, "/zeta ");
    }

    #[test]
    fn settings_slash_entry_help_and_tab() {
        let entry = slash_commands()
            .iter()
            .find(|entry| entry.command == "/settings")
            .unwrap();
        assert_eq!(entry.help, "Change session preferences");
        assert_eq!(entry.tab, "/settings ");
        assert_eq!(entry.ghost, "");
    }

    #[test]
    fn fork_slash_entry_matches_and_shows_ghost() {
        let names: Vec<_> = slash_matches("/fo").iter().map(|e| e.command).collect();
        assert_eq!(names.first().copied(), Some("/fork"));
        let exact_names: Vec<_> = slash_matches("/fork").iter().map(|e| e.command).collect();
        assert_eq!(exact_names, vec!["/fork"]);
        let fork = slash_commands()
            .iter()
            .find(|entry| entry.command == "/fork")
            .unwrap();
        assert_eq!(
            slash_ghost("/fo", fork.command, fork.ghost),
            "rk [--worktree | --no-worktree] [title]"
        );
        assert_eq!(
            slash_argument_ghost("/fork ", "/fork ".len()),
            "[--worktree | --no-worktree] [title]"
        );
    }

    #[test]
    fn slash_matches_for_subagent_hides_root_only_commands() {
        let skills = vec![SkillSlashEntry {
            command: "/review".into(),
            help: "Review the diff.".into(),
            tab: "/review ".into(),
        }];
        let entries = slash_matches_for_scope("/", &skills, true);
        let find_help = |cmd: &str| {
            entries
                .iter()
                .find(|entry| entry.command == cmd)
                .map(|entry| entry.help.as_str())
        };
        assert_eq!(find_help("/subagents"), Some("List subagents"));
        assert_eq!(find_help("/agents"), Some("Browse agent roles"));
        for required in [
            "/subagents",
            "/agents",
            "/copy",
            "/help",
            "/tasks",
            "/mcps",
            "/skills",
            "/review",
        ] {
            assert!(
                entries.iter().any(|entry| entry.command == required),
                "subagent slash completion must include {required}: {entries:?}"
            );
        }
        for forbidden in [
            "/queue",
            "/steer",
            "/compact",
            "/new",
            "/fork",
            "/rewind",
            "/permissions",
        ] {
            assert!(
                !entries.iter().any(|entry| entry.command == forbidden),
                "subagent slash completion must hide {forbidden}: {entries:?}"
            );
        }
        assert_eq!(
            slash_argument_ghost_for_scope("/permissions ", 13, true),
            ""
        );
    }

    #[test]
    fn changes_command_appears_in_slash_help_and_shadows_skill() {
        assert!(slash_commands().iter().any(|e| e.command == "/changes"));
        let (_, _, commands) = help_modal_sections("sess-1");
        assert!(commands.iter().any(|row| row.label == "/changes"));

        let subagent_matches = slash_matches_for_scope("/cha", &[], true);
        assert!(
            subagent_matches.iter().any(|e| e.command == "/changes"),
            "/changes must appear in subagent slash completion: {subagent_matches:?}"
        );

        let skills = vec![
            sample_skill("changes", true, true, None, "user changes skill"),
            sample_skill("review", true, true, None, "Review the diff."),
        ];
        let skill_entries = skill_slash_entries(&skills);
        assert!(
            !skill_entries.iter().any(|e| e.command == "/changes"),
            "user skill named `changes` must be shadowed by TUI /changes"
        );
        assert!(skill_entries.iter().any(|e| e.command == "/review"));
    }
}
