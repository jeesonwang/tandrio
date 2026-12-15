use std::collections::BTreeMap;
use std::path::{Component, Path};
use std::time::SystemTime;

use mcp::{McpRuntimeSnapshot, McpServerInfo, McpServerStatus};
use skills::{SkillDiagnostic, SkillDiagnosticKind, SkillInfo};
use tools::ToolOrigin;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const FALLBACK_DETAIL_COLS: usize = 60;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum SkillModalGroup {
    Project,
    User,
    Config,
    Diagnostics,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum McpModalGroup {
    Ready,
    Attention,
    Disabled,
}

fn ends_with_components(path: &Path, parts: &[&str]) -> bool {
    let mut comps = path.components().rev();
    for part in parts.iter().rev() {
        match comps.next() {
            Some(Component::Normal(name)) if name == *part => {}
            _ => return false,
        }
    }
    true
}

pub fn classify_skill_source(
    source: &Path,
    user_dir: Option<&Path>,
    home: Option<&Path>,
) -> SkillModalGroup {
    if user_dir
        .map(|dir| dir.join("skills") == source)
        .unwrap_or(false)
        || home
            .map(|dir| dir.join(".agents").join("skills") == source)
            .unwrap_or(false)
    {
        return SkillModalGroup::User;
    }
    if ends_with_components(source, &[".tandrio", "skills"])
        || ends_with_components(source, &[".agents", "skills"])
    {
        SkillModalGroup::Project
    } else {
        SkillModalGroup::Config
    }
}

pub fn mcp_modal_group(status: McpServerStatus) -> McpModalGroup {
    match status {
        McpServerStatus::Ready | McpServerStatus::Connecting => McpModalGroup::Ready,
        McpServerStatus::Failed | McpServerStatus::AuthRequired => McpModalGroup::Attention,
        McpServerStatus::Disabled | McpServerStatus::Stopped => McpModalGroup::Disabled,
    }
}

fn counted(noun_one: &str, noun_many: &str, n: usize) -> String {
    if n == 1 {
        noun_one.to_string()
    } else {
        noun_many.to_string()
    }
}

pub fn skill_group_header(group: SkillModalGroup, n: usize) -> String {
    match group {
        SkillModalGroup::Project => {
            format!("Project ({n} {})", counted("skill", "skills", n))
        }
        SkillModalGroup::User => format!("User ({n} {})", counted("skill", "skills", n)),
        SkillModalGroup::Config => {
            format!("Config ({n} {})", counted("skill", "skills", n))
        }
        SkillModalGroup::Diagnostics => format!("Diagnostics ({n})"),
    }
}

pub fn mcp_group_header(group: McpModalGroup, n: usize) -> String {
    let noun = counted("server", "servers", n);
    match group {
        McpModalGroup::Ready => format!("Ready ({n} {noun})"),
        McpModalGroup::Attention => format!("Needs attention ({n} {noun})"),
        McpModalGroup::Disabled => format!("Disabled ({n} {noun})"),
    }
}

pub fn format_mcp_status(servers: &[McpServerInfo]) -> Vec<String> {
    if servers.is_empty() {
        return vec![
            "No MCP servers configured".into(),
            "Add [mcp_servers.<name>] in ~/.tandrio/config.toml".into(),
        ];
    }
    servers
        .iter()
        .map(|server| {
            let mut line = format!(
                "{}  {}  {} tools",
                server.name,
                status_label(server.status),
                server.tool_count
            );
            if let Some(error) = &server.last_error {
                let error = truncate_ellipsis(error, FALLBACK_DETAIL_COLS);
                if !error.is_empty() {
                    line.push_str("  ");
                    line.push_str(&error);
                }
            }
            line
        })
        .collect()
}

pub fn format_skills_status(
    skills: &[SkillInfo],
    diagnostics: &[SkillDiagnostic],
    cwd: &Path,
    home: Option<&Path>,
) -> Vec<String> {
    let mut lines = Vec::new();
    if skills.is_empty() {
        lines.push("No skills found".into());
        lines.push(
            "Place SKILL.md under .tandrio/skills, .agents/skills, or ~/.tandrio/skills".into(),
        );
    } else {
        for skill in skills {
            lines.push(format!(
                "{}  {}  {}  {}",
                skill.name,
                skill_badge(skill),
                compact_source(Path::new(&skill.source), cwd, home),
                truncate_ellipsis(&skill.description, FALLBACK_DETAIL_COLS),
            ));
        }
    }
    if !diagnostics.is_empty() {
        lines.push("Diagnostics".into());
        for diagnostic in diagnostics {
            lines.push(format_diagnostic_line(diagnostic, cwd, home));
        }
    }
    lines
}

pub fn skill_badge(skill: &SkillInfo) -> &'static str {
    if !skill.enabled {
        return "disabled";
    }
    match (skill.user_invocable, !skill.disable_model_invocation) {
        (true, true) => "user/model",
        (true, false) => "user",
        (false, true) => "model",
        (false, false) => "none",
    }
}

pub fn skill_modal_badge(skill: &SkillInfo) -> Option<&'static str> {
    if !skill.enabled {
        Some("[disabled]")
    } else {
        None
    }
}

pub fn diagnostic_kind_label(kind: SkillDiagnosticKind) -> &'static str {
    match kind {
        SkillDiagnosticKind::InvalidMetadata => "invalid metadata",
        SkillDiagnosticKind::InvalidName => "invalid name",
        SkillDiagnosticKind::Overridden => "overridden",
        SkillDiagnosticKind::Conflict => "conflict",
        SkillDiagnosticKind::Ignored => "ignored",
        SkillDiagnosticKind::UnknownField => "unknown field",
        SkillDiagnosticKind::UnsupportedExecution => "unsupported field",
        SkillDiagnosticKind::OutsideRoot => "outside root",
        SkillDiagnosticKind::Io => "io error",
        SkillDiagnosticKind::Limit => "limit",
        SkillDiagnosticKind::NotUtf8 => "not utf-8",
    }
}

pub fn compact_source(path: &Path, cwd: &Path, home: Option<&Path>) -> String {
    if let Ok(rest) = path.strip_prefix(cwd) {
        if rest.as_os_str().is_empty() {
            return ".".to_string();
        }
        return rest.display().to_string();
    }
    if let Some(home) = home {
        if let Ok(rest) = path.strip_prefix(home) {
            if rest.as_os_str().is_empty() {
                return "~".to_string();
            }
            return format!("~/{}", rest.display());
        }
    }
    path.display().to_string()
}

pub fn truncate_ellipsis(text: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    let mut cols = 0usize;
    for grapheme in text.graphemes(true) {
        cols = cols.saturating_add(UnicodeWidthStr::width(grapheme));
        if cols > max {
            let budget = max.saturating_sub(1);
            let mut out = String::new();
            let mut kept = 0usize;
            for grapheme in text.graphemes(true) {
                let width = UnicodeWidthStr::width(grapheme);
                if kept.saturating_add(width) > budget {
                    break;
                }
                out.push_str(grapheme);
                kept = kept.saturating_add(width);
            }
            out.push('\u{2026}');
            return out;
        }
    }
    text.to_string()
}

pub fn mcp_tools_by_server(snapshot: &McpRuntimeSnapshot) -> BTreeMap<String, Vec<String>> {
    let mut tools: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for registered in &snapshot.registrations {
        if let ToolOrigin::Mcp { server, tool, .. } = &registered.origin {
            tools.entry(server.clone()).or_default().push(tool.clone());
        }
    }
    for names in tools.values_mut() {
        names.sort();
    }
    tools
}

fn format_diagnostic_line(diagnostic: &SkillDiagnostic, cwd: &Path, home: Option<&Path>) -> String {
    let kind = diagnostic_kind_label(diagnostic.kind);
    let mut parts = Vec::new();
    if let Some(parent) = diagnostic
        .path
        .parent()
        .and_then(|path| path.file_name())
        .map(|name| name.to_string_lossy().into_owned())
    {
        if !parent.is_empty() {
            parts.push(parent);
        }
    }
    parts.push(kind.to_string());
    let message = diagnostic.message.trim();
    if !message.is_empty() && !message.eq_ignore_ascii_case(kind) {
        parts.push(truncate_ellipsis(message, FALLBACK_DETAIL_COLS));
    }
    parts.push(compact_source(&diagnostic.path, cwd, home));
    parts.join("  ")
}

pub fn format_relative_time_long(ts: SystemTime, now: SystemTime) -> String {
    let Ok(elapsed) = now.duration_since(ts) else {
        return "now".into();
    };
    let secs = elapsed.as_secs();
    if secs == 0 {
        "now".into()
    } else if secs < 60 {
        counted_ago(secs, "second", "seconds")
    } else if secs < 3_600 {
        counted_ago(secs / 60, "minute", "minutes")
    } else if secs < 86_400 {
        counted_ago(secs / 3_600, "hour", "hours")
    } else {
        counted_ago(secs / 86_400, "day", "days")
    }
}

pub fn format_session_timestamp(ts: SystemTime) -> String {
    chrono::DateTime::<chrono::Local>::from(ts)
        .format("%Y-%m-%d %H:%M:%S")
        .to_string()
}

pub fn format_resume_session_value(title: &str, id: Option<&str>) -> String {
    match (title.is_empty(), id) {
        (true, None) => "-".into(),
        (true, Some(id)) => id.to_string(),
        (false, None) => title.to_string(),
        (false, Some(id)) => format!("{title} ({id})"),
    }
}

fn counted_ago(n: u64, one: &str, many: &str) -> String {
    if n == 1 {
        format!("1 {one} ago")
    } else {
        format!("{n} {many} ago")
    }
}

fn status_label(status: McpServerStatus) -> &'static str {
    match status {
        McpServerStatus::Disabled => "disabled",
        McpServerStatus::Connecting => "connecting",
        McpServerStatus::Ready => "ready",
        McpServerStatus::Failed => "failed",
        McpServerStatus::AuthRequired => "auth required",
        McpServerStatus::Stopped => "stopped",
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use super::*;

    #[test]
    fn empty_status_explains_no_servers() {
        assert_eq!(
            format_mcp_status(&[]),
            vec![
                "No MCP servers configured".to_string(),
                "Add [mcp_servers.<name>] in ~/.tandrio/config.toml".to_string(),
            ]
        );
    }

    #[test]
    fn ready_server_lists_tool_count_without_error() {
        let lines = format_mcp_status(&[McpServerInfo {
            name: "docs".into(),
            status: McpServerStatus::Ready,
            tool_count: 2,
            last_error: None,
        }]);
        assert_eq!(lines, vec!["docs  ready  2 tools".to_string()]);
    }

    #[test]
    fn failed_server_appends_redacted_error() {
        let lines = format_mcp_status(&[McpServerInfo {
            name: "broken".into(),
            status: McpServerStatus::Failed,
            tool_count: 0,
            last_error: Some("must set command or url".into()),
        }]);
        assert_eq!(
            lines,
            vec!["broken  failed  0 tools  must set command or url".to_string()]
        );
    }

    #[test]
    fn disabled_server_is_listed() {
        let lines = format_mcp_status(&[McpServerInfo {
            name: "docs".into(),
            status: McpServerStatus::Disabled,
            tool_count: 0,
            last_error: None,
        }]);
        assert_eq!(lines, vec!["docs  disabled  0 tools".to_string()]);
    }

    #[test]
    fn empty_skills_explains_none_found() {
        use std::path::Path;
        assert_eq!(
            format_skills_status(&[], &[], Path::new("/"), None),
            vec![
                "No skills found".to_string(),
                "Place SKILL.md under .tandrio/skills, .agents/skills, or ~/.tandrio/skills"
                    .to_string(),
            ]
        );
    }

    #[test]
    fn skills_fallback_truncates_description_and_labels_diagnostics() {
        use skills::{SkillDiagnostic, SkillDiagnosticKind};
        use std::path::PathBuf;
        let skill = SkillInfo {
            name: "codebase-memory".into(),
            description: format!("{}Triggers on: explore the codebase", "x".repeat(80)),
            path: PathBuf::from("/Users/me/.agents/skills/codebase-memory/SKILL.md"),
            base_directory: PathBuf::from("/Users/me/.agents/skills/codebase-memory"),
            model_base_directory: "$HOME/.agents/skills/codebase-memory".into(),
            source: "/Users/me/.agents/skills".into(),
            model_source: "$HOME/.agents/skills".into(),
            hash: "h".into(),
            enabled: true,
            user_invocable: true,
            disable_model_invocation: false,
            argument_hint: None,
        };
        let diag = SkillDiagnostic {
            path: PathBuf::from("/Users/me/.agents/skills/日本語/SKILL.md"),
            kind: SkillDiagnosticKind::InvalidName,
            message: "invalid skill name '日本語'".into(),
        };
        let cwd = PathBuf::from("/repo");
        let home = PathBuf::from("/Users/me");
        let lines = format_skills_status(&[skill], &[diag], &cwd, Some(&home));
        let joined = lines.join("\n");
        assert!(!joined.contains("InvalidName"), "{joined}");
        assert!(joined.contains("invalid name"), "{joined}");
        assert!(joined.contains("~/"), "{joined}");
        assert!(!joined.contains("Triggers on:"), "{joined}");
        assert!(joined.contains("user/model"), "{joined}");
    }

    #[test]
    fn skill_modal_badge_only_marks_disabled() {
        use std::path::PathBuf;
        let mut skill = SkillInfo {
            name: "catchup".into(),
            description: "d".into(),
            path: PathBuf::from("/tmp/catchup/SKILL.md"),
            base_directory: PathBuf::from("/tmp/catchup"),
            model_base_directory: "/tmp/catchup".into(),
            source: "/tmp".into(),
            model_source: "/tmp".into(),
            hash: "h".into(),
            enabled: true,
            user_invocable: true,
            disable_model_invocation: false,
            argument_hint: None,
        };
        assert_eq!(skill_modal_badge(&skill), None);
        skill.enabled = false;
        assert_eq!(skill_modal_badge(&skill), Some("[disabled]"));
        skill.user_invocable = false;
        skill.disable_model_invocation = true;
        assert_eq!(skill_modal_badge(&skill), Some("[disabled]"));
    }

    #[test]
    fn compact_source_prefers_cwd_then_home() {
        use std::path::Path;
        let cwd = Path::new("/repo");
        let home = Path::new("/Users/me");
        assert_eq!(
            compact_source(Path::new("/repo/.tandrio/skills"), cwd, Some(home)),
            ".tandrio/skills"
        );
        assert_eq!(
            compact_source(Path::new("/Users/me/.agents/skills"), cwd, Some(home)),
            "~/.agents/skills"
        );
        assert_eq!(compact_source(cwd, cwd, Some(home)), ".");
        assert_eq!(compact_source(home, cwd, Some(home)), "~");
    }

    #[test]
    fn truncate_ellipsis_uses_width_budget() {
        assert_eq!(truncate_ellipsis("abc", 0), "");
        assert_eq!(truncate_ellipsis("abc", 3), "abc");
        assert_eq!(truncate_ellipsis("abcd", 3), "ab\u{2026}");
    }

    #[test]
    fn mcp_tools_by_server_empty_snapshot() {
        let snapshot = McpRuntimeSnapshot {
            generation: 0,
            statuses: BTreeMap::new(),
            registrations: Vec::new(),
            last_errors: BTreeMap::new(),
        };
        assert!(mcp_tools_by_server(&snapshot).is_empty());
    }

    #[test]
    fn classify_skill_source_user_before_tandrio_suffix() {
        let home = Path::new("/Users/me");
        let user_dir = Path::new("/Users/me/.tandrio");
        assert_eq!(
            classify_skill_source(
                Path::new("/Users/me/.tandrio/skills"),
                Some(user_dir),
                Some(home)
            ),
            SkillModalGroup::User
        );
        assert_eq!(
            classify_skill_source(
                Path::new("/Users/me/.agents/skills"),
                Some(user_dir),
                Some(home)
            ),
            SkillModalGroup::User
        );
        assert_eq!(
            classify_skill_source(
                Path::new("/repo/.tandrio/skills"),
                Some(user_dir),
                Some(home)
            ),
            SkillModalGroup::Project
        );
        assert_eq!(
            classify_skill_source(
                Path::new("/repo/.agents/skills"),
                Some(user_dir),
                Some(home)
            ),
            SkillModalGroup::Project
        );
        assert_eq!(
            classify_skill_source(Path::new("/opt/team-skills"), Some(user_dir), Some(home)),
            SkillModalGroup::Config
        );
    }

    #[test]
    fn mcp_and_resume_groups_and_headers() {
        assert_eq!(
            mcp_modal_group(McpServerStatus::Ready),
            McpModalGroup::Ready
        );
        assert_eq!(
            mcp_modal_group(McpServerStatus::Connecting),
            McpModalGroup::Ready
        );
        assert_eq!(
            mcp_modal_group(McpServerStatus::Failed),
            McpModalGroup::Attention
        );
        assert_eq!(
            mcp_modal_group(McpServerStatus::AuthRequired),
            McpModalGroup::Attention
        );
        assert_eq!(
            mcp_modal_group(McpServerStatus::Disabled),
            McpModalGroup::Disabled
        );
        assert_eq!(
            mcp_modal_group(McpServerStatus::Stopped),
            McpModalGroup::Disabled
        );
        assert_eq!(
            skill_group_header(SkillModalGroup::Project, 1),
            "Project (1 skill)"
        );
        assert_eq!(
            skill_group_header(SkillModalGroup::Project, 2),
            "Project (2 skills)"
        );
        assert_eq!(
            skill_group_header(SkillModalGroup::Diagnostics, 3),
            "Diagnostics (3)"
        );
        assert_eq!(
            mcp_group_header(McpModalGroup::Attention, 1),
            "Needs attention (1 server)"
        );
        assert_eq!(
            mcp_group_header(McpModalGroup::Ready, 2),
            "Ready (2 servers)"
        );
    }

    #[test]
    fn format_relative_time_long_matches_codex_buckets() {
        let now = UNIX_EPOCH + Duration::from_secs(1_000_000);
        assert_eq!(format_relative_time_long(now, now), "now");
        assert_eq!(
            format_relative_time_long(now - Duration::from_secs(17 * 60), now),
            "17 minutes ago"
        );
        assert_eq!(
            format_relative_time_long(now - Duration::from_secs(2 * 3600), now),
            "2 hours ago"
        );
        assert_eq!(
            format_relative_time_long(now - Duration::from_secs(21 * 86400), now),
            "21 days ago"
        );
        assert_eq!(
            format_relative_time_long(now + Duration::from_secs(30), now),
            "now"
        ); // 时钟回拨
        assert_eq!(
            format_relative_time_long(now - Duration::from_secs(1), now),
            "1 second ago"
        );
        assert_eq!(
            format_relative_time_long(now - Duration::from_secs(17), now),
            "17 seconds ago"
        );
        assert_eq!(
            format_relative_time_long(now - Duration::from_secs(60), now),
            "1 minute ago"
        );
    }

    #[test]
    fn format_session_timestamp_uses_local_time() {
        use chrono::TimeZone;
        let local = chrono::Local
            .with_ymd_and_hms(2026, 5, 2, 18, 31, 8)
            .unwrap();
        assert_eq!(
            format_session_timestamp(local.into()),
            "2026-05-02 18:31:08"
        );
    }

    #[test]
    fn format_resume_session_value_joins_title_and_id() {
        assert_eq!(
            format_resume_session_value("weekly", Some("abc")),
            "weekly (abc)"
        );
        assert_eq!(format_resume_session_value("weekly", None), "weekly");
        assert_eq!(format_resume_session_value("", Some("abc")), "abc");
        assert_eq!(format_resume_session_value("", None), "-");
    }
}
