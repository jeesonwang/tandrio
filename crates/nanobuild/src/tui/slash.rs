use nanobuild_skills::SkillInfo;

use crate::extensions_ui::truncate_ellipsis;
use crate::input::BUILTIN_SLASH_NAMES;

pub struct SlashEntry {
    pub command: &'static str,
    pub help: &'static str,
    pub tab: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillSlashEntry {
    pub command: String,
    pub help: String,
    pub tab: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlashEntryView {
    pub command: String,
    pub help: String,
    pub tab: String,
}

impl SlashEntryView {
    pub fn command(&self) -> &str {
        &self.command
    }

    pub fn help(&self) -> &str {
        &self.help
    }

    fn from_static(entry: &SlashEntry) -> Self {
        Self {
            command: entry.command.to_string(),
            help: entry.help.to_string(),
            tab: entry.tab.to_string(),
        }
    }

    fn from_skill(entry: &SkillSlashEntry) -> Self {
        Self {
            command: entry.command.clone(),
            help: entry.help.clone(),
            tab: entry.tab.clone(),
        }
    }
}

pub fn skill_slash_entries(skills: &[SkillInfo]) -> Vec<SkillSlashEntry> {
    let mut rows: Vec<_> = skills
        .iter()
        .filter(|s| {
            s.enabled && s.user_invocable && !BUILTIN_SLASH_NAMES.contains(&s.name.as_str())
        })
        .map(|s| SkillSlashEntry {
            command: format!("/{}", s.name),
            help: truncate_ellipsis(&s.description, 60),
            tab: if s.argument_hint.is_some() {
                format!("/{} ", s.name)
            } else {
                format!("/{}", s.name)
            },
        })
        .collect();
    rows.sort_by(|a, b| a.command.cmp(&b.command));
    rows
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
        command: "/new",
        help: "Start a new session",
        tab: "/new",
    },
    SlashEntry {
        command: "/resume",
        help: "Resume a previous session",
        tab: "/resume",
    },
    SlashEntry {
        command: "/delete",
        help: "Delete this session",
        tab: "/delete",
    },
    SlashEntry {
        command: "/compact",
        help: "Compact conversation [focus]",
        tab: "/compact",
    },
    SlashEntry {
        command: "/rewind",
        help: "Rewind to a previous turn",
        tab: "/rewind ",
    },
    SlashEntry {
        command: "/mcps",
        help: "List MCP servers or reconnect one",
        tab: "/mcps",
    },
    SlashEntry {
        command: "/skills",
        help: "List skills, reload, or invoke one",
        tab: "/skills",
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

#[cfg(test)]
pub fn slash_matches(buffer: &str) -> Vec<&'static SlashEntry> {
    if !is_slash_prefix(buffer) {
        return Vec::new();
    }
    slash_commands()
        .iter()
        .filter(|entry| entry.command.starts_with(buffer))
        .collect()
}

pub fn slash_matches_with(buffer: &str, skills: &[SkillSlashEntry]) -> Vec<SlashEntryView> {
    if !is_slash_prefix(buffer) {
        return Vec::new();
    }
    let mut rows: Vec<_> = slash_commands()
        .iter()
        .filter(|entry| entry.command.starts_with(buffer))
        .map(SlashEntryView::from_static)
        .collect();
    rows.extend(
        skills
            .iter()
            .filter(|entry| entry.command.starts_with(buffer))
            .map(SlashEntryView::from_skill),
    );
    rows
}

#[cfg(test)]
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
        assert_eq!(slash_matches("/").len(), 11);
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
                ("/help", "Browse commands and keyboard shortcuts", "/help"),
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
                ("/new", "Start a new session", "/new"),
                ("/resume", "Resume a previous session", "/resume"),
                ("/delete", "Delete this session", "/delete"),
                ("/compact", "Compact conversation [focus]", "/compact"),
                ("/rewind", "Rewind to a previous turn", "/rewind "),
                ("/mcps", "List MCP servers or reconnect one", "/mcps"),
                ("/skills", "List skills, reload, or invoke one", "/skills"),
                ("/exit", "Quit the application", "/exit"),
            ]
        );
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
            source: "/tmp".into(),
            hash: "h".into(),
            enabled,
            user_invocable,
            disable_model_invocation: false,
            argument_hint: hint.map(str::to_string),
        }
    }

    #[test]
    fn slash_matches_includes_skill_rows_after_builtins() {
        let skills = vec![SkillSlashEntry {
            command: "/review".into(),
            help: "Review the diff.".into(),
            tab: "/review ".into(),
        }];
        // `/rewind`.starts_with("/rev") is false; `/re` is the shared prefix.
        let names: Vec<_> = slash_matches_with("/re", &skills)
            .into_iter()
            .map(|e| e.command().to_string())
            .collect();
        assert_eq!(
            names,
            vec![
                "/resume".to_string(),
                "/rewind".to_string(),
                "/review".to_string()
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
    fn skill_slash_entries_filters_sorts_and_sets_tab() {
        let skills = vec![
            sample_skill("zeta", true, true, None, "Z last"),
            sample_skill("review", true, true, Some("path"), "Review the diff."),
            sample_skill("help", true, true, None, "must not collide"),
            sample_skill("off", false, true, None, "disabled"),
            sample_skill("silent", true, false, None, "model only"),
        ];
        let rows = skill_slash_entries(&skills);
        let commands: Vec<_> = rows.iter().map(|row| row.command.as_str()).collect();
        assert_eq!(commands, vec!["/review", "/zeta"]);
        assert_eq!(rows[0].tab, "/review ");
        assert_eq!(rows[0].help, "Review the diff.");
        assert_eq!(rows[1].tab, "/zeta");
    }
}
