pub(crate) mod activity;

use tools::{
    sanitize_display_text, AgentSnapshot, ChangesAvailability, FileChangeSnapshot,
    FileChangeStatus, RunningTaskSnapshot, SessionChangesSnapshot, TodoItem,
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::extensions_ui::truncate_ellipsis;
use crate::tui::todo_list::todo_list_rows;
use crate::ui::{RailTaskLoadState, RailTaskSnapshot};
use activity::{
    background_task_rows, subagent_rows, RailActivityRow, RailFilter, RailGroupKind,
    RailGroupState, RailItemState,
};
use ratatui::layout::Rect;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RailControl {
    ToggleGroup(RailGroupKind),
    ToggleFilter(RailGroupKind),
}

/// One logical group and its final, content-relative layout. Rows are never clipped
/// to the viewport: only `visible` selects which rows will be painted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RailActivityGroupPlan {
    pub(crate) kind: RailGroupKind,
    pub(crate) total: Option<usize>,
    pub(crate) filter: RailFilter,
    pub(crate) expanded: bool,
    pub(crate) rows: Vec<RailActivityRow>,
    pub(crate) visible: std::ops::Range<usize>,
    pub(crate) status: Option<&'static str>,
    pub(crate) title: Rect,
    /// Refresh status is pinned outside the independently scrollable row viewport.
    pub(crate) status_area: Rect,
    pub(crate) list: Rect,
    pub(crate) link: Rect,
}

#[derive(Clone, Copy)]
enum ActivityMinimum {
    List,
    Controls,
}

impl RailActivityGroupPlan {
    fn new(
        kind: RailGroupKind,
        rows: Vec<RailActivityRow>,
        total: Option<usize>,
        state: &RailGroupState,
        status: Option<&'static str>,
    ) -> Option<Self> {
        if total == Some(0) && status.is_none() {
            return None;
        }
        let active = rows.iter().any(RailActivityRow::is_active);
        let expanded = state.expanded(active || total.is_none());
        let rows = rows
            .into_iter()
            .filter(|r| state.filter == RailFilter::All || r.is_active())
            .collect();
        Some(Self {
            kind,
            total,
            filter: state.filter,
            expanded,
            rows,
            visible: state.scroll..state.scroll,
            status,
            title: Rect::default(),
            status_area: Rect::default(),
            list: Rect::default(),
            link: Rect::default(),
        })
    }

    fn body_rows(&self) -> usize {
        if self.status.is_some() {
            self.rows.len()
        } else {
            self.rows.len().max(1)
        }
    }

    fn minimum_rows(&self, minimum: ActivityMinimum) -> usize {
        match (self.expanded, minimum) {
            (true, ActivityMinimum::List) => {
                2 + usize::from(self.status.is_some()) + usize::from(self.body_rows() > 0)
            }
            (true, ActivityMinimum::Controls) => 2 + usize::from(self.status.is_some()),
            _ => 1,
        }
    }

    fn desired_rows(&self) -> usize {
        if self.expanded {
            self.body_rows()
                .saturating_add(2 + usize::from(self.status.is_some()))
        } else {
            1
        }
    }

    fn place(&mut self, y: u16, height: usize) {
        self.title = Rect::new(0, y, RAIL_CONTENT_COLS as u16, 1);
        if self.expanded {
            let status_rows = u16::from(self.status.is_some());
            self.status_area = Rect::new(0, y + 1, RAIL_CONTENT_COLS as u16, status_rows);
            let viewport = height.saturating_sub(2 + status_rows as usize) as u16;
            self.list = Rect::new(0, y + 1 + status_rows, RAIL_CONTENT_COLS as u16, viewport);
            self.link = Rect::new(
                0,
                y + 1 + status_rows + viewport,
                RAIL_CONTENT_COLS as u16,
                1,
            );
            let start = self
                .visible
                .start
                .min(self.body_rows().saturating_sub(viewport as usize));
            self.visible = start..(start + viewport as usize).min(self.body_rows());
        } else {
            self.visible = 0..0;
        }
    }

    pub(crate) fn height(&self) -> usize {
        1 + self.status_area.height as usize + self.list.height as usize + self.link.height as usize
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RailBlock {
    Subagents(RailActivityGroupPlan),
    Changes(Vec<String>),
    Running(RailActivityGroupPlan),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RailFrame {
    pub closed: bool,
    pub todo: RailTodoMode,
    pub blocks: Vec<RailBlock>,
    pub separate_blocks: bool,
    pub todo_rows: u16,
    pub todo_area: Rect,
}

pub(crate) struct RailInput<'a> {
    pub height: u16,
    pub todo_hidden: bool,
    pub subagents: &'a [AgentSnapshot],
    pub todos: &'a [TodoItem],
    pub changes: &'a SessionChangesSnapshot,
    pub running: &'a [RunningTaskSnapshot],
    pub subagent_group: &'a RailGroupState,
    pub task_group: &'a RailGroupState,
    pub task_snapshot: Option<&'a RailTaskSnapshot>,
}

impl RailFrame {
    pub(crate) fn activity_groups(&self) -> impl Iterator<Item = &RailActivityGroupPlan> {
        self.blocks.iter().filter_map(|block| match block {
            RailBlock::Subagents(plan) | RailBlock::Running(plan) => Some(plan),
            RailBlock::Changes(_) => None,
        })
    }

    pub(crate) fn occupied_rows(&self) -> usize {
        if self.closed {
            return 0;
        }
        let mut rows = self.todo_rows as usize;
        for block in &self.blocks {
            rows += match block {
                RailBlock::Subagents(plan) | RailBlock::Running(plan) => plan.height(),
                RailBlock::Changes(lines) => lines.len(),
            };
        }
        let pieces = self.blocks.len() + usize::from(self.todo_rows > 0);
        rows + if self.separate_blocks {
            pieces.saturating_sub(1)
        } else {
            0
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChangesKind {
    Absent,
    Status,
    Full,
    Summary,
}

pub(crate) fn plan_rail(input: &RailInput<'_>) -> RailFrame {
    let agents = subagent_rows(input.subagents);
    let total_agents = agents.len();
    let mut subagents = RailActivityGroupPlan::new(
        RailGroupKind::Subagents,
        agents,
        Some(total_agents),
        input.subagent_group,
        None,
    );
    let records = input.task_snapshot.and_then(|s| s.records.as_deref());
    let mut tasks = records.map(background_task_rows).unwrap_or_default();
    let status = input.task_snapshot.and_then(|s| match s.state {
        RailTaskLoadState::Loading => Some("Loading"),
        RailTaskLoadState::Failed => Some("Tasks unavailable"),
        RailTaskLoadState::Ready => None,
    });
    // A retained cache is not a current census while a query is loading or failed.
    // Keep its known identities, supplement newly observed lightweight activity,
    // and withhold its old total rather than presenting it as authoritative.
    if records.is_none() || status.is_some() {
        for task in input.running {
            if let Err(index) = tasks.binary_search_by(|row| row.key.cmp(&task.id)) {
                let label = clean_inline(&task.command);
                tasks.insert(
                    index,
                    RailActivityRow {
                        key: task.id.clone(),
                        label: if label.is_empty() {
                            "Background task".into()
                        } else {
                            label
                        },
                        state: RailItemState::Running,
                    },
                );
            }
        }
    }
    let total = if status.is_none() {
        records.map(|_| tasks.len())
    } else {
        None
    };
    let mut running = if input.task_snapshot.is_some() || !tasks.is_empty() {
        RailActivityGroupPlan::new(
            RailGroupKind::BackgroundTasks,
            tasks,
            total,
            input.task_group,
            status,
        )
    } else {
        None
    };
    let mut agent_height = subagents
        .as_ref()
        .map_or(0, RailActivityGroupPlan::desired_rows);
    let mut task_height = running
        .as_ref()
        .map_or(0, RailActivityGroupPlan::desired_rows);
    let changes_body = changes_body(input.changes);
    let mut changes_kind = initial_changes_kind(input.changes);
    let status_only = input.changes.availability == ChangesAvailability::Unavailable
        && input.changes.files.is_empty();
    let card_rows = todo_list_rows(input.todos);
    let mut todo_card = card_rows > 0 && !input.todo_hidden;
    let mut blanks = true;
    let mut activity_minimum = ActivityMinimum::List;
    loop {
        if status_only && card_rows == 0 && subagents.is_none() && running.is_none() {
            return closed_frame(false);
        }
        let changes = changes_lines_for(input.changes, &changes_body, changes_kind);
        let todo_rows = if card_rows == 0 {
            0
        } else if todo_card {
            card_rows
        } else {
            1
        };
        let pieces = usize::from(subagents.is_some())
            + usize::from(running.is_some())
            + usize::from(changes.is_some())
            + usize::from(todo_rows > 0);
        let occupied = agent_height
            .saturating_add(task_height)
            .saturating_add(changes.as_ref().map_or(0, Vec::len))
            .saturating_add(todo_rows as usize)
            .saturating_add(if blanks { pieces.saturating_sub(1) } else { 0 });
        if pieces == 0 {
            return closed_frame(card_rows > 0);
        }
        if occupied <= input.height as usize {
            let mut blocks = Vec::with_capacity(3);
            let mut y = 0u16;
            let gap = u16::from(blanks);
            if let Some(mut plan) = subagents.take() {
                plan.place(y, agent_height);
                y = y.saturating_add(agent_height as u16).saturating_add(gap);
                blocks.push(RailBlock::Subagents(plan));
            }
            let todo_area = if todo_rows > 0 {
                let rect = Rect::new(0, y, RAIL_CONTENT_COLS as u16, todo_rows);
                y = y.saturating_add(todo_rows).saturating_add(gap);
                rect
            } else {
                Rect::default()
            };
            if let Some(lines) = changes {
                y = y.saturating_add(lines.len() as u16).saturating_add(gap);
                blocks.push(RailBlock::Changes(lines));
            }
            if let Some(mut plan) = running.take() {
                plan.place(y, task_height);
                blocks.push(RailBlock::Running(plan));
            }
            return RailFrame {
                closed: false,
                todo: if card_rows == 0 {
                    RailTodoMode::Absent
                } else if todo_card {
                    RailTodoMode::Card
                } else {
                    RailTodoMode::Summary
                },
                blocks,
                separate_blocks: blanks && pieces > 1,
                todo_rows,
                todo_area,
            };
        }
        let agent_min = subagents
            .as_ref()
            .map_or(0, |plan| plan.minimum_rows(activity_minimum));
        let task_min = running
            .as_ref()
            .map_or(0, |plan| plan.minimum_rows(activity_minimum));
        let excess = occupied.saturating_sub(input.height as usize);
        let agent_slack = agent_height.saturating_sub(agent_min);
        let task_slack = task_height.saturating_sub(task_min);
        if agent_slack > 0 || task_slack > 0 {
            // When only one list row fits, prefer actual items, then the All view
            // the user opened, then the group reporting a refresh status.
            let priority = |group: &RailActivityGroupPlan| {
                (
                    !group.rows.is_empty(),
                    group.filter == RailFilter::All,
                    group.status.is_some(),
                )
            };
            let shrink_agents = match activity_minimum {
                ActivityMinimum::List => agent_slack >= task_slack,
                ActivityMinimum::Controls => {
                    agent_slack > 0
                        && (task_slack == 0
                            || subagents.as_ref().map(priority) <= running.as_ref().map(priority))
                }
            };
            if shrink_agents {
                agent_height -= excess.min(agent_slack);
            } else {
                task_height -= excess.min(task_slack);
            }
        } else if blanks {
            blanks = false;
        } else if changes_kind == ChangesKind::Full {
            changes_kind = ChangesKind::Summary;
        } else if changes_kind != ChangesKind::Absent {
            changes_kind = ChangesKind::Absent;
        } else if todo_card {
            todo_card = false;
        } else if matches!(activity_minimum, ActivityMinimum::List)
            && running
                .as_ref()
                .is_some_and(|plan| subagents.is_some() || plan.status.is_some())
        {
            activity_minimum = ActivityMinimum::Controls;
        } else {
            return closed_frame(card_rows > 0);
        }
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
        todo_area: Rect::default(),
    }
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
        AgentSnapshot, AgentStatus, ChangesAvailability, FileChangeSnapshot, FileChangeStatus,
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
    ) -> AgentSnapshot {
        AgentSnapshot {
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
        subagents: &[AgentSnapshot],
        todos: &[TodoItem],
        todo_hidden: bool,
        changes: &SessionChangesSnapshot,
        running: &[RunningTaskSnapshot],
    ) -> RailFrame {
        let frame = plan_rail(&RailInput {
            height,
            todo_hidden,
            subagents,
            todos,
            changes,
            running,
            subagent_group: &Default::default(),
            task_group: &Default::default(),
            task_snapshot: None,
        });
        assert_within_cols(&texts(&frame));
        frame
    }

    fn texts(frame: &RailFrame) -> Vec<String> {
        frame
            .blocks
            .iter()
            .flat_map(|block| match block {
                RailBlock::Subagents(plan) | RailBlock::Running(plan) => activity_texts(plan),
                RailBlock::Changes(lines) => lines.clone(),
            })
            .collect()
    }

    fn activity_texts(plan: &super::RailActivityGroupPlan) -> Vec<String> {
        let title = match plan.kind {
            super::RailGroupKind::Subagents => "Subagents",
            super::RailGroupKind::BackgroundTasks => "Background Tasks",
        };
        let mut lines = vec![format!(
            "{}{}",
            title,
            plan.total.map(|n| format!(" {n}")).unwrap_or_default()
        )];
        for row in plan
            .rows
            .iter()
            .skip(plan.visible.start)
            .take(plan.visible.len())
        {
            lines.push(truncate_ellipsis(&row.label, RAIL_CONTENT_COLS - 2));
        }
        if plan.expanded {
            lines.push(
                if plan.filter == super::RailFilter::All {
                    "See less"
                } else {
                    "See all"
                }
                .into(),
            );
        }
        lines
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
                RailBlock::Running(plan) => Some(activity_texts(plan)),
                _ => None,
            })
            .unwrap_or_default()
    }

    fn subagent_lines(frame: &RailFrame) -> Vec<String> {
        frame
            .blocks
            .iter()
            .find_map(|block| match block {
                RailBlock::Subagents(plan) => Some(activity_texts(plan)),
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
            agent("quiet-1", AgentStatus::Running, Some(""), None, None, None),
        ];
        let changes = empty_changes();
        let frame = show(40, &subagents, &[], false, &changes, &[]);
        let clipped = truncate_ellipsis(task, RAIL_CONTENT_COLS - 2);
        assert_ne!(clipped, task);
        assert!(clipped.contains('\u{2026}'));
        assert!(!frame.closed);
        assert_eq!(frame.todo, RailTodoMode::Absent);
        assert_eq!(
            subagent_lines(&frame),
            vec![
                "Subagents 5".to_string(),
                clipped,
                "beta task".to_string(),
                "queued-1".to_string(),
                "quiet-1".to_string(),
                "See all".to_string(),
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
    fn rail_compact_elapsed_metadata_does_not_add_rows() {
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
        let subagents: Vec<AgentSnapshot> = cases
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
        expected.extend((0..cases.len()).map(|i| format!("agent-{i}")));
        expected.push("See all".into());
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
    fn rail_fit_preserves_groups_before_todo_concessions() {
        let todos = vec![todo("ship the rail")];
        let running = vec![task("b-1", "cargo test")];
        let changes = changes(
            ChangesAvailability::Ready,
            true,
            vec![file("only.rs", FileChangeStatus::Added, Some(3), Some(1))],
        );
        let roomy = show(12, &[], &todos, false, &changes, &running);
        assert_eq!(roomy.todo, RailTodoMode::Card);
        assert!(roomy.separate_blocks);
        assert!(has_running(&roomy));
        assert_eq!(changes_lines(&roomy).len(), 3);
        let tight = show(6, &[], &todos, false, &changes, &running);
        assert!(!tight.closed);
        assert_eq!(tight.todo, RailTodoMode::Card);
        assert!(has_running(&tight));
        assert!(changes_lines(&tight).is_empty());
        assert_eq!(tight.occupied_rows(), 6);
        let summary = show(4, &[], &todos, false, &changes, &running);
        assert_eq!(summary.todo, RailTodoMode::Summary);
        assert!(has_running(&summary));
        let hidden = show(20, &[], &todos, true, &empty_changes(), &[]);
        assert_eq!(hidden.todo, RailTodoMode::Summary);
        assert_eq!(hidden.todo_rows, 1);
        assert!(hidden.blocks.is_empty());
        let shut = show(0, &[], &todos, true, &empty_changes(), &[]);
        assert!(shut.closed);
        assert_eq!(shut.todo, RailTodoMode::LeftStack);
    }

    #[test]
    fn rail_fit_bounds_activity_lists_instead_of_dropping_groups() {
        let changes = empty_changes();
        let running = vec![
            task("b-9", ""),
            task("b-1", "cargo test"),
            task(
                "b-2",
                "cargo test --lib --offline -- rail_with_extra_padding",
            ),
        ];
        let open = show(5, &[], &[], false, &changes, &running);
        assert!(!open.closed);
        assert_eq!(running_lines(&open).len(), 5);
        let bounded = show(3, &[], &[], false, &changes, &running);
        assert!(!bounded.closed);
        assert_eq!(bounded.occupied_rows(), 3);
        assert_eq!(bounded.activity_groups().next().unwrap().rows.len(), 3);
        assert!(show(2, &[], &[], false, &changes, &running).closed);
        let tall = agent(
            "agent-tall",
            AgentStatus::Running,
            Some("Implement Task 5 residency and rewind"),
            Some(&at_offset(-5)),
            Some(("read_file", "session.rs")),
            None,
        );
        assert!(!show(3, &[tall], &[], false, &changes, &[]).closed);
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
                "See all".to_string(),
            ]
        );
        assert_eq!(
            running_lines(&frame),
            vec![
                "Background Tasks".to_string(),
                "echo foobar".to_string(),
                "See all".to_string()
            ]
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

        for height in [7, 8, 10, 13, 15] {
            let frame = show(height, &subagents, &todos, false, &changes, &running);
            assert!(!frame.closed);
            assert!(has_running(&frame));
            assert!(!subagent_lines(&frame).is_empty());
            assert!(frame.occupied_rows() <= height as usize);
        }
        let roomy = show(15, &subagents, &todos, false, &changes, &running);
        assert_eq!(roomy.todo, RailTodoMode::Card);
        assert!(roomy.separate_blocks);
        assert_eq!(changes_lines(&roomy), full_changes);
        let shut = show(3, &subagents, &todos, false, &changes, &running);
        assert!(shut.closed);
        assert_eq!(shut.todo, RailTodoMode::LeftStack);
        let restored = show(15, &subagents, &todos, false, &changes, &running);
        assert_eq!(changes_lines(&restored), full_changes);
        assert_eq!(running_lines(&restored).len(), 3);
        assert_eq!(subagent_lines(&restored).len(), 3);
        let preferred = show(15, &subagents, &todos, true, &changes, &running);
        assert_eq!(preferred.todo, RailTodoMode::Summary);
    }
}
