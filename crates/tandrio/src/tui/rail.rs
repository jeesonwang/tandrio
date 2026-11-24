use chrono::{DateTime, Utc};
use tools::{
    sanitize_display_text, AgentSnapshotV2, AgentStatus, ChangesAvailability, FileChangeSnapshot,
    FileChangeStatus, RunningTaskSnapshot, SessionChangesSnapshot, TodoItem,
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::extensions_ui::truncate_ellipsis;
use crate::tui::render::tool_label;
use crate::tui::todo_list::todo_list_rows;

pub(crate) const RAIL_CONTENT_COLS: usize = 27;

/// A display event applies only to the bound parent session and generation.
/// The generation is not part of the durable ledger identity.
pub(crate) fn changes_snapshot_applies(
    bound_session: &str,
    bound_generation: u64,
    event_generation: u64,
    snapshot: &SessionChangesSnapshot,
) -> bool {
    !bound_session.is_empty()
        && bound_generation == event_generation
        && snapshot.parent_session_id == bound_session
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RailTodoMode {
    Absent,
    Card,
    Summary,
    LeftStack,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RailBlock {
    Subagents(Vec<String>),
    Changes(Vec<String>),
    Running(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RailFrame {
    pub closed: bool,
    pub todo: RailTodoMode,
    pub blocks: Vec<RailBlock>,
    pub separate_blocks: bool,
    pub todo_rows: u16,
}

pub(crate) struct RailInput<'a> {
    pub now: DateTime<Utc>,
    pub height: u16,
    pub todo_hidden: bool,
    pub subagents: &'a [AgentSnapshotV2],
    pub todos: &'a [TodoItem],
    pub changes: &'a SessionChangesSnapshot,
    pub running: &'a [RunningTaskSnapshot],
}

impl RailFrame {
    pub(crate) fn occupied_rows(&self) -> usize {
        if self.closed {
            return 0;
        }
        let mut pieces = 0usize;
        let mut rows = 0usize;
        for block in &self.blocks {
            let len = match block {
                RailBlock::Subagents(lines)
                | RailBlock::Changes(lines)
                | RailBlock::Running(lines) => lines.len(),
            };
            if len > 0 {
                pieces += 1;
                rows += len;
            }
        }
        if self.todo_rows > 0 {
            pieces += 1;
            rows += usize::from(self.todo_rows);
        }
        if self.separate_blocks && pieces > 1 {
            rows += pieces - 1;
        }
        rows
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChangesKind {
    Absent,
    Status,
    Full,
    Summary,
}

struct RailContent<'a> {
    subagents: &'a Option<Vec<String>>,
    running: &'a Option<Vec<String>>,
    changes: &'a SessionChangesSnapshot,
    changes_body: &'a [String],
    card_rows: u16,
}

struct RailLayout {
    changes_kind: ChangesKind,
    todo_card: bool,
    drop_running: bool,
    blanks: bool,
}

pub(crate) fn plan_rail(input: &RailInput<'_>) -> RailFrame {
    let subagents = subagent_lines(input.subagents, input.now);
    let running = running_lines(input.running);
    let changes_body = changes_body(input.changes);
    let changes_kind = initial_changes_kind(input.changes);
    let changes_status_only = input.changes.availability == ChangesAvailability::Unavailable
        && input.changes.files.is_empty();
    let card_rows = todo_list_rows(input.todos);
    let wants_todo = card_rows > 0;
    let content = RailContent {
        subagents: &subagents,
        running: &running,
        changes: input.changes,
        changes_body: &changes_body,
        card_rows,
    };
    let mut layout = RailLayout {
        changes_kind,
        todo_card: wants_todo && !input.todo_hidden,
        drop_running: false,
        blanks: true,
    };
    let budget = usize::from(input.height);

    loop {
        // Missing history may annotate a live rail, but must not open one.
        if changes_status_only
            && !wants_todo
            && subagents.is_none()
            && (layout.drop_running || running.is_none())
        {
            return closed_frame(false);
        }
        let frame = assemble(&content, &layout);
        if frame.blocks.is_empty() && frame.todo_rows == 0 {
            return closed_frame(wants_todo);
        }
        if frame.occupied_rows() <= budget {
            return frame;
        }
        if layout.blanks {
            layout.blanks = false;
            continue;
        }
        if changes_status_only && layout.changes_kind != ChangesKind::Absent {
            layout.changes_kind = ChangesKind::Absent;
            continue;
        }
        if running.is_some() && !layout.drop_running {
            layout.drop_running = true;
            continue;
        }
        if layout.changes_kind == ChangesKind::Full {
            layout.changes_kind = ChangesKind::Summary;
            continue;
        }
        if layout.changes_kind != ChangesKind::Absent {
            layout.changes_kind = ChangesKind::Absent;
            continue;
        }
        if layout.todo_card {
            layout.todo_card = false;
            continue;
        }
        return closed_frame(wants_todo);
    }
}

fn closed_frame(wants_todo: bool) -> RailFrame {
    RailFrame {
        closed: true,
        todo: if wants_todo {
            RailTodoMode::LeftStack
        } else {
            RailTodoMode::Absent
        },
        blocks: Vec::new(),
        separate_blocks: false,
        todo_rows: 0,
    }
}

fn assemble(content: &RailContent<'_>, layout: &RailLayout) -> RailFrame {
    let mut blocks = Vec::new();
    if let Some(lines) = content.subagents {
        blocks.push(RailBlock::Subagents(lines.clone()));
    }
    let (todo, todo_rows) = if content.card_rows == 0 {
        (RailTodoMode::Absent, 0)
    } else if layout.todo_card {
        (RailTodoMode::Card, content.card_rows)
    } else {
        (RailTodoMode::Summary, 1)
    };
    if let Some(lines) =
        changes_lines_for(content.changes, content.changes_body, layout.changes_kind)
    {
        blocks.push(RailBlock::Changes(lines));
    }
    if !layout.drop_running {
        if let Some(lines) = content.running {
            blocks.push(RailBlock::Running(lines.clone()));
        }
    }
    let pieces = blocks.len() + usize::from(todo_rows > 0);
    RailFrame {
        closed: false,
        todo,
        blocks,
        separate_blocks: layout.blanks && pieces > 1,
        todo_rows,
    }
}

fn subagent_lines(snaps: &[AgentSnapshotV2], now: DateTime<Utc>) -> Option<Vec<String>> {
    let mut alive: Vec<&AgentSnapshotV2> = snaps
        .iter()
        .filter(|snap| {
            snap.canonical_path != "/root"
                && matches!(
                    snap.status,
                    AgentStatus::PendingInit | AgentStatus::Running
                )
        })
        .collect();
    if alive.is_empty() {
        return None;
    }
    alive.sort_by(|a, b| {
        a.canonical_path
            .split('/')
            .cmp(b.canonical_path.split('/'))
            .then_with(|| a.session_id.cmp(&b.session_id))
    });
    let mut lines = vec![clip(&format!("Subagents {}", alive.len()))];
    for snap in alive {
        if let Some(task) = snap.task_line.as_deref() {
            let task = clean_inline(task);
            if !task.is_empty() {
                lines.push(clip(&task));
            }
        }
        let status = match elapsed_text(snap.segment_started_at.as_deref(), now) {
            Some(elapsed) => format!("running \u{00b7} {elapsed}"),
            None => "running".to_string(),
        };
        lines.push(clip(&status));
        if let Some(action) = action_line(snap) {
            if !action.is_empty() {
                lines.push(clip(&action));
            }
        }
    }
    Some(lines)
}

fn action_line(snap: &AgentSnapshotV2) -> Option<String> {
    if let Some(name) = snap.activity_name.as_deref() {
        if !name.is_empty() {
            if let Some(summary) = snap.activity_summary.as_deref() {
                let summary = clean_inline(summary);
                let label = clean_inline(tool_label(name));
                if !label.is_empty() && !summary.is_empty() {
                    return Some(format!("{label} {summary}"));
                }
                if !label.is_empty() {
                    return Some(label);
                }
                if !summary.is_empty() {
                    return Some(summary);
                }
            }
        }
    }
    None
}

pub(crate) fn subagent_clock_signature(
    snaps: &[AgentSnapshotV2],
    now: DateTime<Utc>,
) -> Option<String> {
    let mut key = String::new();
    let mut live = false;
    for snap in snaps {
        if snap.canonical_path == "/root"
            || !matches!(
                snap.status,
                AgentStatus::PendingInit | AgentStatus::Running
            )
        {
            continue;
        }
        live = true;
        key.push('\n');
        match elapsed_text(snap.segment_started_at.as_deref(), now) {
            Some(elapsed) => key.push_str(&elapsed),
            None => key.push('-'),
        }
    }
    if live {
        Some(key)
    } else {
        None
    }
}

fn elapsed_text(started: Option<&str>, now: DateTime<Utc>) -> Option<String> {
    let started = started?;
    let parsed = DateTime::parse_from_rfc3339(started).ok()?;
    let started = parsed.with_timezone(&Utc);
    if started > now {
        return Some("0s".to_string());
    }
    let secs = (now - started).num_seconds();
    if secs < 0 {
        return Some("0s".to_string());
    }
    Some(format_elapsed(secs as u64))
}

fn format_elapsed(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3_600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h{:02}m", secs / 3_600, (secs % 3_600) / 60)
    }
}

fn running_lines(tasks: &[RunningTaskSnapshot]) -> Option<Vec<String>> {
    if tasks.is_empty() {
        return None;
    }
    let mut lines = vec![clip(&format!("Running {}", tasks.len()))];
    for task in tasks {
        let command = clean_inline(&task.command);
        let line = if command.is_empty() {
            "Run".to_string()
        } else {
            format!("Run {command}")
        };
        lines.push(clip(&line));
    }
    Some(lines)
}

fn initial_changes_kind(changes: &SessionChangesSnapshot) -> ChangesKind {
    match changes.availability {
        ChangesAvailability::Loading | ChangesAvailability::Unavailable => ChangesKind::Status,
        ChangesAvailability::Ready if !changes.durable => ChangesKind::Status,
        ChangesAvailability::Ready if changes.files.is_empty() => ChangesKind::Absent,
        ChangesAvailability::Ready => ChangesKind::Full,
    }
}

fn changes_body(changes: &SessionChangesSnapshot) -> Vec<String> {
    if changes.availability != ChangesAvailability::Ready || !changes.durable {
        return Vec::new();
    }
    let mut files = changes.files.clone();
    files.sort_by(|left, right| left.path.cmp(&right.path));
    if files.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![
        clip(&changes_title(files.len())),
        clip(&totals_line(changes)),
    ];
    let hidden = files.len().saturating_sub(3);
    for file in files.iter().take(3) {
        lines.push(file_line(file));
    }
    if hidden > 0 {
        lines.push(clip(&format!("+{hidden} more")));
    }
    lines
}

fn changes_lines_for(
    changes: &SessionChangesSnapshot,
    full: &[String],
    kind: ChangesKind,
) -> Option<Vec<String>> {
    match kind {
        ChangesKind::Absent => None,
        ChangesKind::Status => Some(vec![clip(changes_status_line(changes))]),
        ChangesKind::Summary => Some(vec![clip(&changes_title(changes.files.len()))]),
        ChangesKind::Full if full.is_empty() => None,
        ChangesKind::Full => Some(full.to_vec()),
    }
}

fn changes_status_line(changes: &SessionChangesSnapshot) -> &'static str {
    match changes.availability {
        ChangesAvailability::Loading => "Changes loading",
        ChangesAvailability::Unavailable => "Changes unavailable",
        ChangesAvailability::Ready => "Changes not saved",
    }
}

fn changes_title(count: usize) -> String {
    if count == 1 {
        "Changes 1 file".to_string()
    } else {
        format!("Changes {count} files")
    }
}

fn totals_line(changes: &SessionChangesSnapshot) -> String {
    match changes.totals() {
        Some((added, removed)) => {
            format!("+{} -{}", group_digits(added), group_digits(removed))
        }
        None => "+? -?".to_string(),
    }
}

fn file_line(file: &FileChangeSnapshot) -> String {
    let path = clean_inline(&file.path);
    match known_counts(file) {
        Some((added, removed)) => {
            let suffix = format!(" +{} -{}", group_digits(added), group_digits(removed));
            join_fixed(status_char(file.status), &path, &suffix)
        }
        None => join_fixed(status_char(file.status), &path, ""),
    }
}

fn known_counts(file: &FileChangeSnapshot) -> Option<(usize, usize)> {
    if file.status == FileChangeStatus::Unknown {
        return None;
    }
    match (file.additions, file.deletions) {
        (Some(added), Some(removed)) => Some((added, removed)),
        _ => None,
    }
}

fn status_char(status: FileChangeStatus) -> char {
    match status {
        FileChangeStatus::Added => 'A',
        FileChangeStatus::Modified => 'M',
        FileChangeStatus::Deleted => 'D',
        FileChangeStatus::Unknown => '?',
    }
}

fn join_fixed(status: char, path: &str, suffix: &str) -> String {
    if suffix.is_empty() {
        let head = format!("{status} ");
        let budget = RAIL_CONTENT_COLS.saturating_sub(display_cols(&head));
        let shown = truncate_middle(path, budget);
        return clip(&format!("{head}{shown}"));
    }
    let head = format!("{status} ");
    let fixed = display_cols(&head).saturating_add(display_cols(suffix));
    if path.is_empty() || fixed >= RAIL_CONTENT_COLS {
        return clip(&format!("{status}{suffix}"));
    }
    let budget = RAIL_CONTENT_COLS - fixed;
    let shown = truncate_middle(path, budget);
    clip(&format!("{head}{shown}{suffix}"))
}

fn group_digits(value: usize) -> String {
    let digits = value.to_string();
    let mut grouped = String::new();
    for (index, ch) in digits.chars().rev().enumerate() {
        if index > 0 && index % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    grouped.chars().rev().collect()
}

fn clean_inline(text: &str) -> String {
    let line = text.lines().next().unwrap_or("").trim();
    let sanitized = sanitize_display_text(line);
    let mut inline = String::with_capacity(sanitized.len());
    for ch in sanitized.chars() {
        if ch == '\t' {
            inline.push(' ');
        } else {
            inline.push(ch);
        }
    }
    inline.trim().to_string()
}

fn clip(text: &str) -> String {
    truncate_ellipsis(&clean_inline(text), RAIL_CONTENT_COLS)
}

fn display_cols(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

fn truncate_middle(text: &str, max_cols: usize) -> String {
    if display_cols(text) <= max_cols {
        return text.to_string();
    }
    if max_cols == 0 {
        return String::new();
    }
    const ELLIPSIS: &str = "\u{2026}";
    let ellipsis_cols = display_cols(ELLIPSIS);
    if max_cols <= ellipsis_cols {
        return ELLIPSIS.to_string();
    }
    let keep = max_cols - ellipsis_cols;
    let left_cols = keep / 2;
    let right_cols = keep - left_cols;
    format!(
        "{}{ELLIPSIS}{}",
        take_prefix_cols(text, left_cols),
        take_suffix_cols(text, right_cols)
    )
}

fn take_prefix_cols(text: &str, cols: usize) -> &str {
    let mut width = 0usize;
    for (index, grapheme) in text.grapheme_indices(true) {
        let grapheme_width = UnicodeWidthStr::width(grapheme);
        if width + grapheme_width > cols {
            return &text[..index];
        }
        width += grapheme_width;
    }
    text
}

fn take_suffix_cols(text: &str, cols: usize) -> &str {
    let mut width = 0usize;
    let mut start = text.len();
    for (index, grapheme) in text.grapheme_indices(true).rev() {
        let grapheme_width = UnicodeWidthStr::width(grapheme);
        if width + grapheme_width > cols {
            break;
        }
        width += grapheme_width;
        start = index;
    }
    &text[start..]
}

#[cfg(test)]
mod tests {
    use chrono::{DateTime, SecondsFormat, Utc};
    use tools::{
        AgentSnapshotV2, AgentStatus, ChangesAvailability, FileChangeSnapshot, FileChangeStatus,
        RunningTaskSnapshot, SessionChangesSnapshot, TodoItem, TodoStatus,
    };
    use unicode_width::UnicodeWidthStr;

    use super::{plan_rail, RailBlock, RailFrame, RailInput, RailTodoMode, RAIL_CONTENT_COLS};
    use crate::extensions_ui::truncate_ellipsis;

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-10-13T12:00:00Z")
            .expect("fixed now")
            .with_timezone(&Utc)
    }

    fn at_offset(seconds: i64) -> String {
        (now() + chrono::Duration::seconds(seconds)).to_rfc3339_opts(SecondsFormat::Secs, true)
    }

    fn agent(
        id: &str,
        status: AgentStatus,
        task: Option<&str>,
        started: Option<&str>,
        activity: Option<(&str, &str)>,
        _follow_up: Option<()>,
    ) -> AgentSnapshotV2 {
        AgentSnapshotV2 {
            root_session_id: "root-1".to_string(),
            session_id: id.to_string(),
            parent_session_id: "root-1".to_string(),
            canonical_path: format!("/root/{id}"),
            task_name: id.to_string(),
            role_name: "default".to_string(),
            status,
            resident: true,
            resumable: false,
            last_turn_id: None,
            message: None,
            result_truncated: false,
            session_path: None,
            reload_failure: None,
            task_line: task.map(str::to_string),
            activity_name: activity.map(|(name, _)| name.to_string()),
            activity_summary: activity.map(|(_, summary)| summary.to_string()),
            segment_started_at: started.map(str::to_string),
        }
    }

    fn todo(content: &str) -> TodoItem {
        TodoItem {
            id: "todo-1".to_string(),
            content: content.to_string(),
            status: TodoStatus::Pending,
        }
    }

    fn file(
        path: &str,
        status: FileChangeStatus,
        additions: Option<usize>,
        deletions: Option<usize>,
    ) -> FileChangeSnapshot {
        FileChangeSnapshot {
            path: path.to_string(),
            status,
            additions,
            deletions,
        }
    }

    fn changes(
        availability: ChangesAvailability,
        durable: bool,
        files: Vec<FileChangeSnapshot>,
    ) -> SessionChangesSnapshot {
        SessionChangesSnapshot {
            parent_session_id: "parent-1".to_string(),
            revision: 7,
            availability,
            durable,
            files,
        }
    }

    fn task(id: &str, command: &str) -> RunningTaskSnapshot {
        RunningTaskSnapshot {
            id: id.to_string(),
            command: command.to_string(),
        }
    }

    fn empty_changes() -> SessionChangesSnapshot {
        changes(ChangesAvailability::Ready, true, Vec::new())
    }

    fn show(
        height: u16,
        subagents: &[AgentSnapshotV2],
        todos: &[TodoItem],
        todo_hidden: bool,
        changes: &SessionChangesSnapshot,
        running: &[RunningTaskSnapshot],
    ) -> RailFrame {
        let frame = plan_rail(&RailInput {
            now: now(),
            height,
            todo_hidden,
            subagents,
            todos,
            changes,
            running,
        });
        assert_within_cols(&texts(&frame));
        frame
    }

    fn texts(frame: &RailFrame) -> Vec<String> {
        frame
            .blocks
            .iter()
            .flat_map(|block| match block {
                RailBlock::Subagents(lines)
                | RailBlock::Changes(lines)
                | RailBlock::Running(lines) => lines.clone(),
            })
            .collect()
    }

    fn changes_lines(frame: &RailFrame) -> Vec<String> {
        frame
            .blocks
            .iter()
            .find_map(|block| match block {
                RailBlock::Changes(lines) => Some(lines.clone()),
                _ => None,
            })
            .unwrap_or_default()
    }

    fn running_lines(frame: &RailFrame) -> Vec<String> {
        frame
            .blocks
            .iter()
            .find_map(|block| match block {
                RailBlock::Running(lines) => Some(lines.clone()),
                _ => None,
            })
            .unwrap_or_default()
    }

    fn subagent_lines(frame: &RailFrame) -> Vec<String> {
        frame
            .blocks
            .iter()
            .find_map(|block| match block {
                RailBlock::Subagents(lines) => Some(lines.clone()),
                _ => None,
            })
            .unwrap_or_default()
    }

    fn has_running(frame: &RailFrame) -> bool {
        frame
            .blocks
            .iter()
            .any(|block| matches!(block, RailBlock::Running(_)))
    }

    fn assert_within_cols(lines: &[String]) {
        for line in lines {
            let width = UnicodeWidthStr::width(line.as_str());
            assert!(
                width <= RAIL_CONTENT_COLS,
                "{line:?} is {width} cols, budget {RAIL_CONTENT_COLS}"
            );
            assert!(
                !line.contains('\t'),
                "tab escaped the column budget: {line:?}"
            );
            assert!(
                !line.contains('\u{1b}'),
                "control sequence escaped the column budget: {line:?}"
            );
        }
    }

    fn numbered_files(count: usize) -> Vec<FileChangeSnapshot> {
        (0..count)
            .map(|index| {
                file(
                    &format!("f{index:02}.rs"),
                    FileChangeStatus::Added,
                    Some(1),
                    Some(0),
                )
            })
            .collect()
    }

    #[test]
    fn rail_subagent_paints_task_status_and_activity() {
        let started = at_offset(-(6 * 60 + 47));
        let task = "Implement Task 5 residency and rewind";
        let subagents = vec![
            agent(
                "agent-hidden",
                AgentStatus::Running,
                Some(task),
                Some(&started),
                Some(("read_file", "session.rs\nignored")),
                None,
            ),
            agent(
                "pending-1",
                AgentStatus::PendingInit,
                Some("beta task"),
                None,
                None,
                None,
            ),
            agent(
                "done-1",
                AgentStatus::Completed,
                Some("completed-task-should-hide"),
                Some(&started),
                Some(("read_file", "secret.rs")),
                None,
            ),
            agent(
                "queued-1",
                AgentStatus::Running,
                Some("   \nquoted second line"),
                Some("not-rfc3339"),
                None,
                None,
            ),
            agent(
                "quiet-1",
                AgentStatus::Running,
                Some(""),
                None,
                None,
                None,
            ),
        ];
        let changes = empty_changes();
        let frame = show(40, &subagents, &[], false, &changes, &[]);
        let clipped = truncate_ellipsis(task, RAIL_CONTENT_COLS);
        assert_ne!(clipped, task);
        assert!(clipped.contains('\u{2026}'));
        assert!(!frame.closed);
        assert_eq!(frame.todo, RailTodoMode::Absent);
        assert_eq!(
            subagent_lines(&frame),
            vec![
                "Subagents 4".to_string(),
                clipped,
                "running \u{00b7} 6m47s".to_string(),
                "Read session.rs".to_string(),
                "beta task".to_string(),
                "running".to_string(),
                "running".to_string(),
                "running".to_string(),
            ]
        );
        let flat = texts(&frame).join("\n");
        assert!(!flat.contains('“'));
        assert!(!flat.contains("completed-task-should-hide"));
        assert!(!flat.contains("secret.rs"));
        assert!(!flat.contains("agent-hidden"));
        assert!(!flat.contains("resident"));
        assert!(!flat.contains("quoted second line"));
        assert!(!flat.contains("pending"));
    }

    #[test]
    fn rail_elapsed_formats_whole_seconds() {
        let cases = [
            (Some(at_offset(0)), "running \u{00b7} 0s"),
            (Some(at_offset(-59)), "running \u{00b7} 59s"),
            (Some(at_offset(-60)), "running \u{00b7} 1m00s"),
            (Some(at_offset(-(6 * 60 + 47))), "running \u{00b7} 6m47s"),
            (Some(at_offset(-(59 * 60 + 59))), "running \u{00b7} 59m59s"),
            (Some(at_offset(-3600)), "running \u{00b7} 1h00m"),
            (Some(at_offset(-(3600 + 2 * 60))), "running \u{00b7} 1h02m"),
            (Some(at_offset(30)), "running \u{00b7} 0s"),
            (None, "running"),
            (Some("yesterday".to_string()), "running"),
        ];
        let subagents: Vec<AgentSnapshotV2> = cases
            .iter()
            .enumerate()
            .map(|(index, (started, _))| {
                agent(
                    &format!("agent-{index}"),
                    AgentStatus::Running,
                    None,
                    started.as_deref(),
                    None,
                    None,
                )
            })
            .collect();
        let changes = empty_changes();
        let frame = show(30, &subagents, &[], false, &changes, &[]);
        let mut expected = vec![format!("Subagents {}", cases.len())];
        expected.extend(cases.iter().map(|(_, label)| (*label).to_string()));
        assert_eq!(subagent_lines(&frame), expected);
        assert!(!texts(&frame).iter().any(|line| line.ends_with("\u{00b7} ")));
    }

    #[test]
    fn rail_changes_keeps_three_files_and_the_rest_as_more() {
        let three = changes(ChangesAvailability::Ready, true, numbered_files(3));
        assert_eq!(three.totals(), Some((3, 0)));
        let frame = show(20, &[], &[], false, &three, &[]);
        assert_eq!(
            changes_lines(&frame),
            vec![
                "Changes 3 files".to_string(),
                "+3 -0".to_string(),
                "A f00.rs +1 -0".to_string(),
                "A f01.rs +1 -0".to_string(),
                "A f02.rs +1 -0".to_string(),
            ]
        );
        assert!(!texts(&frame).iter().any(|line| line.contains("more")));

        let four = changes(ChangesAvailability::Ready, true, numbered_files(4));
        assert_eq!(four.totals(), Some((4, 0)));
        let frame = show(20, &[], &[], false, &four, &[]);
        assert_eq!(
            changes_lines(&frame),
            vec![
                "Changes 4 files".to_string(),
                "+4 -0".to_string(),
                "A f00.rs +1 -0".to_string(),
                "A f01.rs +1 -0".to_string(),
                "A f02.rs +1 -0".to_string(),
                "+1 more".to_string(),
            ]
        );

        let seven = changes(ChangesAvailability::Ready, true, numbered_files(7));
        assert_eq!(seven.totals(), Some((7, 0)));
        let frame = show(20, &[], &[], false, &seven, &[]);
        assert_eq!(
            changes_lines(&frame).last().map(String::as_str),
            Some("+4 more")
        );
        assert_eq!(changes_lines(&frame).len(), 6);
        assert_eq!(frame.occupied_rows(), 6);
        assert_eq!(
            changes_lines(&frame)[..5],
            [
                "Changes 7 files".to_string(),
                "+7 -0".to_string(),
                "A f00.rs +1 -0".to_string(),
                "A f01.rs +1 -0".to_string(),
                "A f02.rs +1 -0".to_string(),
            ]
        );
    }

    fn changes_text(files: Vec<FileChangeSnapshot>) -> Vec<String> {
        let snapshot = changes(ChangesAvailability::Ready, true, files);
        let frame = show(20, &[], &[], false, &snapshot, &[]);
        changes_lines(&frame)
    }

    #[test]
    fn rail_changes_shortens_a_long_path_from_the_middle() {
        let long = "alpha/beta/gamma/delta/epsilon/zeta/a.rs";
        let lines = changes_text(vec![
            file(
                "tests/session.rs",
                FileChangeStatus::Added,
                Some(11),
                Some(2),
            ),
            file(long, FileChangeStatus::Modified, Some(12), Some(3)),
            file("src/session.rs", FileChangeStatus::Added, Some(10), Some(1)),
        ]);
        assert_eq!(
            lines,
            vec![
                "Changes 3 files".to_string(),
                "+33 -6".to_string(),
                "M alpha/be…zeta/a.rs +12 -3".to_string(),
                "A src/session.rs +10 -1".to_string(),
                "A tests/session.rs +11 -2".to_string(),
            ]
        );

        let wide = format!("目录{}", "文".repeat(20));
        let lines = changes_text(vec![file(
            &wide,
            FileChangeStatus::Modified,
            Some(2),
            Some(1),
        )]);
        let path_line = lines.last().expect("wide path line").clone();
        assert!(path_line.starts_with("M "), "{path_line}");
        assert!(path_line.ends_with(" +2 -1"), "{path_line}");
        assert!(path_line.contains('文'), "{path_line}");
        assert!(path_line.contains('\u{2026}'), "{path_line}");
        assert!(UnicodeWidthStr::width(path_line.as_str()) <= RAIL_CONTENT_COLS);

        let lines = changes_text(vec![file(
            "\u{1F600}.rs",
            FileChangeStatus::Added,
            Some(1),
            Some(0),
        )]);
        assert!(
            lines.iter().any(|line| line == "A \u{1F600}.rs +1 -0"),
            "emoji path was clipped or dropped: {lines:?}"
        );

        let family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466}";
        let crowded = format!("{}{family}", "n".repeat(40));
        let lines = changes_text(vec![file(
            &crowded,
            FileChangeStatus::Added,
            Some(1),
            Some(0),
        )]);
        for line in &lines {
            if line.contains('\u{200D}') || line.contains('\u{1F468}') {
                assert!(line.contains(family), "emoji grapheme was split: {line:?}");
            }
        }

        let lines = changes_text(vec![file(
            "src/\tfoo.rs",
            FileChangeStatus::Added,
            Some(4),
            Some(0),
        )]);
        assert!(
            lines.iter().any(|line| line == "A src/ foo.rs +4 -0"),
            "tab was not turned into a single column: {lines:?}"
        );

        let lines = changes_text(vec![file(
            "dir/\u{1b}[31mfile.rs",
            FileChangeStatus::Added,
            Some(5),
            Some(0),
        )]);
        assert!(
            lines.iter().any(|line| line == "A dir/file.rs +5 -0"),
            "ansi path was not cleaned: {lines:?}"
        );
    }

    #[test]
    fn rail_fit_drops_running_before_the_todo_card() {
        let todos = vec![todo("ship the rail")];
        let running = vec![task("b-1", "cargo test")];
        let changes = changes(
            ChangesAvailability::Ready,
            true,
            vec![file("only.rs", FileChangeStatus::Added, Some(3), Some(1))],
        );
        let roomy = show(10, &[], &todos, false, &changes, &running);
        assert!(!roomy.closed);
        assert_eq!(roomy.todo, RailTodoMode::Card);
        assert!(roomy.separate_blocks);
        assert!(has_running(&roomy));
        assert_eq!(changes_lines(&roomy).len(), 3);
        assert_eq!(roomy.occupied_rows(), 10);

        let tightened = show(8, &[], &todos, false, &changes, &running);
        assert!(!tightened.closed);
        assert_eq!(tightened.todo, RailTodoMode::Card);
        assert!(!tightened.separate_blocks);
        assert!(has_running(&tightened));
        assert_eq!(changes_lines(&tightened).len(), 3);
        assert_eq!(tightened.occupied_rows(), 8);

        let dropped = show(6, &[], &todos, false, &changes, &running);
        assert!(!dropped.closed);
        assert_eq!(dropped.todo, RailTodoMode::Card);
        assert!(!has_running(&dropped));
        assert_eq!(
            changes_lines(&dropped),
            vec![
                "Changes 1 file".to_string(),
                "+3 -1".to_string(),
                "A only.rs +3 -1".to_string(),
            ]
        );
        assert_eq!(dropped.occupied_rows(), 6);

        let summarized = show(4, &[], &todos, false, &changes, &running);
        assert!(!summarized.closed);
        assert_eq!(summarized.todo, RailTodoMode::Card);
        assert!(!has_running(&summarized));
        assert_eq!(
            changes_lines(&summarized),
            vec!["Changes 1 file".to_string()]
        );
        assert_eq!(summarized.occupied_rows(), 4);

        let card_only = show(3, &[], &todos, false, &changes, &running);
        assert!(!card_only.closed);
        assert_eq!(card_only.todo, RailTodoMode::Card);
        assert!(card_only.blocks.is_empty());
        assert_eq!(card_only.occupied_rows(), 3);

        let blank = empty_changes();
        let hidden = show(20, &[], &todos, true, &blank, &[]);
        assert!(!hidden.closed);
        assert_eq!(hidden.todo, RailTodoMode::Summary);
        assert_eq!(hidden.todo_rows, 1);
        assert!(hidden.blocks.is_empty());

        let shut = show(0, &[], &todos, true, &blank, &[]);
        assert!(shut.closed);
        assert_eq!(shut.todo, RailTodoMode::LeftStack);
        assert!(shut.blocks.is_empty());
        assert_eq!(shut.occupied_rows(), 0);
    }

    #[test]
    fn rail_fit_closes_when_only_running_does_not_fit() {
        let changes = empty_changes();
        let long = "cargo test --lib --offline -- rail_with_extra_padding";
        let running = vec![
            task("b-9", ""),
            task("b-1", "cargo test"),
            task("b-2", long),
        ];
        let open = show(4, &[], &[], false, &changes, &running);
        assert!(!open.closed);
        assert_eq!(open.todo, RailTodoMode::Absent);
        let clipped = truncate_ellipsis(&format!("Run {long}"), RAIL_CONTENT_COLS);
        assert_eq!(
            running_lines(&open),
            vec![
                "Running 3".to_string(),
                "Run".to_string(),
                "Run cargo test".to_string(),
                clipped.clone(),
            ]
        );
        let flat = texts(&open).join("\n");
        assert!(!flat.contains("b-9"));
        assert!(!flat.contains("b-1"));
        assert!(!flat.contains("b-2"));
        assert!(!flat.contains("b-3"));
        assert!(!flat.contains("output-"));
        assert!(!flat.contains("--check"));
        assert!(clipped.contains('\u{2026}'));

        let closed = show(3, &[], &[], false, &changes, &running);
        assert!(closed.closed);
        assert!(closed.blocks.is_empty());
        assert_eq!(closed.todo, RailTodoMode::Absent);
        assert_eq!(closed.occupied_rows(), 0);

        let started = at_offset(-5);
        let tall = agent(
            "agent-tall",
            AgentStatus::Running,
            Some("Implement Task 5 residency and rewind"),
            Some(&started),
            Some(("read_file", "session.rs")),
            None,
        );
        let shut = show(3, &[tall], &[], false, &changes, &[]);
        assert!(
            shut.closed,
            "a partial subagent row must not keep the rail open"
        );
        assert!(shut.blocks.is_empty());
        assert_eq!(shut.occupied_rows(), 0);
    }

    #[test]
    fn rail_changes_totals_include_hidden_files() {
        let mut files = vec![
            file("z09.rs", FileChangeStatus::Added, Some(0), Some(0)),
            file("m.rs", FileChangeStatus::Modified, Some(1_404), Some(5)),
            file("c.rs", FileChangeStatus::Added, Some(95), Some(0)),
            file("a.rs", FileChangeStatus::Added, Some(127), Some(0)),
            file("b.rs", FileChangeStatus::Added, Some(171), Some(0)),
        ];
        for index in 0..9 {
            files.push(file(
                &format!("z0{index}.rs"),
                FileChangeStatus::Added,
                Some(0),
                Some(0),
            ));
        }
        assert_eq!(files.len(), 14);
        let snapshot = changes(ChangesAvailability::Ready, true, files);
        assert_eq!(snapshot.totals(), Some((1_797, 5)));
        let frame = show(20, &[], &[], false, &snapshot, &[]);
        assert_eq!(
            changes_lines(&frame),
            vec![
                "Changes 14 files".to_string(),
                "+1,797 -5".to_string(),
                "A a.rs +127 -0".to_string(),
                "A b.rs +171 -0".to_string(),
                "A c.rs +95 -0".to_string(),
                "+11 more".to_string(),
            ]
        );
        assert_eq!(frame.occupied_rows(), 6);
        assert!(!texts(&frame).iter().any(|line| line.contains("1,404")));
    }

    #[test]
    fn rail_changes_unknown_totals_are_not_zero() {
        let mut files = vec![
            file("a.rs", FileChangeStatus::Added, None, Some(0)),
            file("b.rs", FileChangeStatus::Added, Some(171), Some(0)),
            file("c.rs", FileChangeStatus::Added, Some(95), Some(0)),
            file("m.rs", FileChangeStatus::Modified, Some(1_404), Some(5)),
        ];
        for index in 0..10 {
            files.push(file(
                &format!("z{index:02}.rs"),
                FileChangeStatus::Added,
                Some(0),
                Some(0),
            ));
        }
        let snapshot = changes(ChangesAvailability::Ready, true, files);
        assert_eq!(snapshot.totals(), None);
        let frame = show(20, &[], &[], false, &snapshot, &[]);
        let lines = changes_lines(&frame);
        assert_eq!(lines.first().map(String::as_str), Some("Changes 14 files"));
        assert_eq!(lines.get(1).map(String::as_str), Some("+? -?"));
        assert_eq!(lines.get(2).map(String::as_str), Some("A a.rs"));
        assert!(!lines.iter().any(|line| line.contains("+0 -0")));
        assert!(!lines.iter().any(|line| line.contains("+0 -?")));

        let unknown = changes(
            ChangesAvailability::Ready,
            true,
            vec![file(
                "src/session.rs",
                FileChangeStatus::Unknown,
                Some(4),
                Some(4),
            )],
        );
        assert_eq!(unknown.totals(), None);
        let frame = show(20, &[], &[], false, &unknown, &[]);
        assert_eq!(
            changes_lines(&frame),
            vec![
                "Changes 1 file".to_string(),
                "+? -?".to_string(),
                "? src/session.rs".to_string(),
            ]
        );

        let overflow = changes(
            ChangesAvailability::Ready,
            true,
            vec![
                file("a.rs", FileChangeStatus::Added, Some(usize::MAX), Some(1)),
                file("b.rs", FileChangeStatus::Added, Some(1), Some(usize::MAX)),
            ],
        );
        assert_eq!(overflow.totals(), None);
    }

    #[test]
    fn rail_changes_loading_is_not_an_empty_list() {
        let remembered = vec![file("a.rs", FileChangeStatus::Added, Some(3), Some(1))];
        let loading = changes(ChangesAvailability::Loading, true, remembered.clone());
        assert_eq!(loading.totals(), None);
        let frame = show(20, &[], &[], false, &loading, &[]);
        assert_eq!(changes_lines(&frame), vec!["Changes loading".to_string()]);
        assert!(!texts(&frame).iter().any(|line| line.contains("0 file")));
        assert!(!texts(&frame).iter().any(|line| line.contains("+0 -0")));
        assert!(!texts(&frame).iter().any(|line| line.contains("a.rs")));

        let unavailable = changes(ChangesAvailability::Unavailable, false, remembered.clone());
        assert_eq!(unavailable.totals(), None);
        let frame = show(20, &[], &[], false, &unavailable, &[]);
        assert_eq!(
            changes_lines(&frame),
            vec!["Changes unavailable".to_string()]
        );

        let unsaved = changes(ChangesAvailability::Ready, false, remembered);
        assert_eq!(unsaved.totals(), Some((3, 1)));
        let frame = show(20, &[], &[], false, &unsaved, &[]);
        assert_eq!(changes_lines(&frame), vec!["Changes not saved".to_string()]);
        let flat = texts(&frame).join("\n");
        assert!(!flat.contains("a.rs"));
        assert!(!flat.contains("+3 -1"));
        assert!(!flat.contains("0 file"));

        let one = changes(
            ChangesAvailability::Ready,
            true,
            vec![file("only.rs", FileChangeStatus::Added, Some(3), Some(1))],
        );
        let frame = show(20, &[], &[], false, &one, &[]);
        assert_eq!(
            changes_lines(&frame),
            vec![
                "Changes 1 file".to_string(),
                "+3 -1".to_string(),
                "A only.rs +3 -1".to_string(),
            ]
        );
        assert!(!texts(&frame).iter().any(|line| line.contains("files")));

        let empty = empty_changes();
        assert_eq!(empty.totals(), Some((0, 0)));
        let frame = show(20, &[], &[], false, &empty, &[]);
        assert!(frame.closed);
        assert!(frame.blocks.is_empty());
        assert_eq!(frame.todo, RailTodoMode::Absent);
    }

    #[test]
    fn rail_inline_text_keeps_one_cleaned_line() {
        let changes = empty_changes();
        let subagents = vec![agent(
            "agent-1",
            AgentStatus::Running,
            Some("alpha\rbeta\nsecond line"),
            None,
            Some(("custom\ttool\u{1b}[31m", "sum\nmary")),
            None,
        )];
        let running = vec![task("b-1", "echo foo\rbar\nsecond")];
        let frame = show(20, &subagents, &[], false, &changes, &running);
        assert_eq!(
            subagent_lines(&frame),
            vec![
                "Subagents 1".to_string(),
                "alphabeta".to_string(),
                "running".to_string(),
                "custom tool sum".to_string(),
            ]
        );
        assert_eq!(
            running_lines(&frame),
            vec!["Running 1".to_string(), "Run echo foobar".to_string()]
        );
        let flat = texts(&frame).join("\n");
        assert!(!flat.contains('\t'));
        assert!(!flat.contains('\u{1b}'));
        assert!(!flat.contains('\r'));
        assert!(!flat.contains("second"));
        assert!(!flat.contains("mary"));
    }

    #[test]
    fn rail_restores_sections_when_height_returns() {
        let subagents = vec![agent(
            "agent-1",
            AgentStatus::Running,
            Some("parent task"),
            None,
            None,
            None,
        )];
        let todos = vec![todo("ship the rail")];
        let changes = changes(
            ChangesAvailability::Ready,
            true,
            vec![file("only.rs", FileChangeStatus::Added, Some(3), Some(1))],
        );
        let running = vec![task("b-1", "cargo test")];
        let full_changes = vec![
            "Changes 1 file".to_string(),
            "+3 -1".to_string(),
            "A only.rs +3 -1".to_string(),
        ];

        let roomy = show(14, &subagents, &todos, false, &changes, &running);
        assert!(!roomy.closed);
        assert_eq!(roomy.todo, RailTodoMode::Card);
        assert!(roomy.separate_blocks);
        assert_eq!(roomy.occupied_rows(), 14);
        assert_eq!(
            subagent_lines(&roomy),
            vec![
                "Subagents 1".to_string(),
                "parent task".to_string(),
                "running".to_string(),
            ]
        );
        assert_eq!(changes_lines(&roomy), full_changes);
        assert_eq!(
            running_lines(&roomy),
            vec!["Running 1".to_string(), "Run cargo test".to_string()]
        );

        let blanks_only = show(13, &subagents, &todos, false, &changes, &running);
        assert!(!blanks_only.closed);
        assert_eq!(blanks_only.todo, RailTodoMode::Card);
        assert!(!blanks_only.separate_blocks);
        assert!(has_running(&blanks_only));
        assert_eq!(changes_lines(&blanks_only), full_changes);
        assert!(!subagent_lines(&blanks_only).is_empty());
        assert_eq!(blanks_only.occupied_rows(), 11);

        let dropped_running = show(10, &subagents, &todos, false, &changes, &running);
        assert!(!dropped_running.closed);
        assert_eq!(dropped_running.todo, RailTodoMode::Card);
        assert!(!dropped_running.separate_blocks);
        assert!(!has_running(&dropped_running));
        assert_eq!(changes_lines(&dropped_running), full_changes);
        assert_eq!(dropped_running.occupied_rows(), 9);

        let summarized = show(8, &subagents, &todos, false, &changes, &running);
        assert!(!summarized.closed);
        assert_eq!(summarized.todo, RailTodoMode::Card);
        assert!(!has_running(&summarized));
        assert_eq!(
            changes_lines(&summarized),
            vec!["Changes 1 file".to_string()]
        );
        assert_eq!(summarized.occupied_rows(), 7);

        let changes_gone = show(6, &subagents, &todos, false, &changes, &running);
        assert!(!changes_gone.closed);
        assert_eq!(changes_gone.todo, RailTodoMode::Card);
        assert!(changes_lines(&changes_gone).is_empty());
        assert!(!has_running(&changes_gone));
        assert_eq!(changes_gone.occupied_rows(), 6);

        let todo_summary = show(4, &subagents, &todos, false, &changes, &running);
        assert!(!todo_summary.closed);
        assert_eq!(todo_summary.todo, RailTodoMode::Summary);
        assert_eq!(todo_summary.todo_rows, 1);
        assert!(todo_summary.blocks.len() == 1);
        assert!(!subagent_lines(&todo_summary).is_empty());
        assert!(changes_lines(&todo_summary).is_empty());
        assert!(!has_running(&todo_summary));
        assert_eq!(todo_summary.occupied_rows(), 4);

        let shut = show(3, &subagents, &todos, false, &changes, &running);
        assert!(shut.closed);
        assert_eq!(shut.todo, RailTodoMode::LeftStack);
        assert!(shut.blocks.is_empty());
        assert_eq!(shut.occupied_rows(), 0);

        let restored = show(14, &subagents, &todos, false, &changes, &running);
        assert!(!restored.closed);
        assert_eq!(restored.todo, RailTodoMode::Card);
        assert!(restored.separate_blocks);
        assert_eq!(restored.occupied_rows(), 14);
        assert_eq!(changes_lines(&restored), full_changes);
        assert!(has_running(&restored));
        assert_eq!(running_lines(&restored).len(), 2);
        assert_eq!(subagent_lines(&restored).len(), 3);

        let preferred = show(14, &subagents, &todos, true, &changes, &running);
        assert!(!preferred.closed);
        assert_eq!(preferred.todo, RailTodoMode::Summary);
        assert_eq!(preferred.todo_rows, 1);
        assert!(preferred.separate_blocks);
        assert_eq!(changes_lines(&preferred), full_changes);
        assert!(has_running(&preferred));
        assert_eq!(preferred.occupied_rows(), 12);

        let preferred_shut = show(3, &subagents, &todos, true, &changes, &running);
        assert!(preferred_shut.closed);
        assert_eq!(preferred_shut.todo, RailTodoMode::LeftStack);
        let preferred_back = show(14, &subagents, &todos, true, &changes, &running);
        assert_eq!(preferred_back.todo, RailTodoMode::Summary);
        assert!(preferred_back.separate_blocks);
        assert_eq!(changes_lines(&preferred_back), full_changes);
        assert!(has_running(&preferred_back));
    }
}
