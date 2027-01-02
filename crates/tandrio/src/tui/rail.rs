pub(crate) mod activity;

use tools::{
    sanitize_display_text, AgentSnapshot, ChangesAvailability, RunningTaskSnapshot, TodoItem,
    TurnDiffSnapshot,
};

use crate::tui::todo_list::todo_list_rows;
use crate::ui::{RailTaskLoadState, RailTaskSnapshot};
use activity::{
    background_task_rows, finalize_background_task_rows, subagent_rows, RailActivityRow,
    RailFilter, RailGroupKind, RailGroupState, RailItemState,
};
use ratatui::layout::Rect;

pub(crate) const RAIL_CONTENT_COLS: usize = 27;

/// Apply a turn diff only to the bound parent session and view generation.
pub(crate) fn changes_snapshot_applies(
    bound_session: &str,
    bound_generation: u64,
    event_generation: u64,
    snapshot: &TurnDiffSnapshot,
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
pub(crate) enum RailControl {
    ToggleGroup(RailGroupKind),
    ToggleFilter(RailGroupKind),
    OpenSubagent(String),
    OpenChanges,
}

/// One logical group and its final, content-relative layout. Rows are never clipped
/// to the viewport: only `visible` selects which rows will be painted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RailActivityGroupPlan {
    pub(crate) kind: RailGroupKind,
    pub(crate) total: Option<usize>,
    pub(crate) active_count: usize,
    pub(crate) approval_count: usize,
    pub(crate) running_count: usize,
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
    ThreeItems,
    OneItem,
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
        // Count before filtering. Closed identities remain reachable through See all.
        let mut active_count = 0;
        let mut approval_count = 0;
        let mut running_count = 0;
        let mut total = total;
        for row in &rows {
            active_count += usize::from(row.is_active());
            if kind == RailGroupKind::Subagents {
                match row.state {
                    RailItemState::WaitingApproval => approval_count += 1,
                    RailItemState::Running => running_count += 1,
                    RailItemState::Shutdown => total = total.map(|n| n.saturating_sub(1)),
                    _ => {}
                }
            }
        }
        let expanded = state.expanded(active_count > 0 || total.is_none());
        let rows = rows
            .into_iter()
            .filter(|r| state.filter == RailFilter::All || r.is_active())
            .collect();
        Some(Self {
            kind,
            total,
            active_count,
            approval_count,
            running_count,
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

    fn chrome_rows(&self) -> usize {
        if self.expanded {
            2 + usize::from(self.status.is_some())
        } else {
            1
        }
    }

    fn minimum_rows(&self, minimum: ActivityMinimum) -> usize {
        if !self.expanded {
            return 1;
        }
        let chrome = self.chrome_rows();
        match minimum {
            ActivityMinimum::ThreeItems => chrome + self.body_rows().min(3),
            ActivityMinimum::OneItem => chrome + usize::from(self.body_rows() > 0),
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
    Changes(RailChanges),
    Running(RailActivityGroupPlan),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RailChanges {
    Status(&'static str),
    Badge {
        files: usize,
        totals: Option<(usize, usize)>,
        bordered: bool,
    },
}

impl RailChanges {
    fn for_snapshot(snapshot: &TurnDiffSnapshot) -> Option<Self> {
        match snapshot.availability {
            ChangesAvailability::Loading => Some(Self::Status("Changes loading")),
            ChangesAvailability::Unavailable if snapshot.turn_id.is_some() => {
                Some(Self::Status("Changes incomplete"))
            }
            ChangesAvailability::Unavailable => Some(Self::Status("Changes unavailable")),
            ChangesAvailability::Ready if snapshot.files.is_empty() => None,
            ChangesAvailability::Ready => Some(Self::Badge {
                files: snapshot.files.len(),
                totals: snapshot.totals(),
                bordered: true,
            }),
        }
    }

    fn height(&self) -> usize {
        match self {
            Self::Badge { bordered: true, .. } => 3,
            _ => 1,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RailFrame {
    pub closed: bool,
    pub todo: RailTodoMode,
    pub blocks: Vec<RailBlock>,
    pub separate_blocks: bool,
    pub todo_rows: u16,
    pub todo_area: Rect,
    pub changes_area: Rect,
}

pub(crate) struct RailInput<'a> {
    pub height: u16,
    pub todo_hidden: bool,
    pub subagents: &'a [AgentSnapshot],
    pub todos: &'a [TodoItem],
    pub changes: &'a TurnDiffSnapshot,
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
                RailBlock::Changes(changes) => changes.height(),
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
            if !tasks.iter().any(|row| row.key == task.id) {
                let label = clean_inline(&task.command);
                tasks.push(RailActivityRow {
                    key: task.id.clone(),
                    label: if label.is_empty() {
                        "Background task".into()
                    } else {
                        label
                    },
                    state: RailItemState::Running,
                    disambiguator: None,
                    started_at_ms: (task.started_at_ms > 0).then_some(task.started_at_ms as i64),
                    sort_ts_ms: task.started_at_ms,
                });
            }
        }
    }
    finalize_background_task_rows(&mut tasks);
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
    let mut changes = RailChanges::for_snapshot(input.changes);
    let status_only = input.changes.availability == ChangesAvailability::Unavailable
        && input.changes.turn_id.is_none()
        && input.changes.files.is_empty();
    let card_rows = todo_list_rows(input.todos);
    // A collapsed agent history alone should not reserve an entire column.
    // Keep explicit expansion and See all, and retain the group in a shared rail.
    if card_rows == 0
        && running.is_none()
        && (changes.is_none() || status_only)
        && subagents
            .as_ref()
            .is_some_and(|group| !group.expanded && group.rows.is_empty())
    {
        return closed_frame(false);
    }
    let mut todo_card = card_rows > 0 && !input.todo_hidden;
    let mut blanks = true;
    let mut activity_minimum = ActivityMinimum::ThreeItems;
    loop {
        if status_only && card_rows == 0 && subagents.is_none() && running.is_none() {
            return closed_frame(false);
        }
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
            .saturating_add(changes.as_ref().map_or(0, RailChanges::height))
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
            let changes_area = if let Some(changes) = changes {
                let height = changes.height() as u16;
                let rect = Rect::new(0, y, RAIL_CONTENT_COLS as u16, height);
                y = y.saturating_add(height).saturating_add(gap);
                blocks.push(RailBlock::Changes(changes));
                rect
            } else {
                Rect::default()
            };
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
                changes_area,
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
            let mut remaining = excess;
            while remaining > 0 {
                let a_slack = agent_height.saturating_sub(agent_min);
                let t_slack = task_height.saturating_sub(task_min);
                if a_slack == 0 && t_slack == 0 {
                    break;
                }
                let a_list = subagents
                    .as_ref()
                    .filter(|_| a_slack > 0)
                    .map(|p| agent_height.saturating_sub(p.chrome_rows()));
                let t_list = running
                    .as_ref()
                    .filter(|_| t_slack > 0)
                    .map(|p| task_height.saturating_sub(p.chrome_rows()));
                match (a_list, t_list) {
                    (Some(a), Some(t)) if a >= t => agent_height -= 1,
                    (Some(_), Some(_)) => task_height -= 1,
                    (Some(_), None) => agent_height -= 1,
                    (None, Some(_)) => task_height -= 1,
                    (None, None) => break,
                }
                remaining -= 1;
            }
        } else if blanks {
            blanks = false;
        } else if status_only && changes.is_some() {
            changes = None;
        } else if let Some(RailChanges::Badge {
            bordered: bordered @ true,
            ..
        }) = &mut changes
        {
            *bordered = false;
        } else if todo_card {
            todo_card = false;
        } else if matches!(activity_minimum, ActivityMinimum::ThreeItems) {
            activity_minimum = ActivityMinimum::OneItem;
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
        changes_area: Rect::default(),
    }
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

#[cfg(test)]
mod tests {
    use chrono::{DateTime, SecondsFormat, Utc};
    use tools::{
        AgentSnapshot, AgentStatus, ChangesAvailability, FileChangeSnapshot, FileChangeStatus,
        RunningTaskSnapshot, TodoItem, TodoStatus, TurnDiffSnapshot,
    };
    use unicode_width::UnicodeWidthStr;

    use super::{
        plan_rail, RailBlock, RailChanges, RailFrame, RailInput, RailTodoMode, RAIL_CONTENT_COLS,
    };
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
            active_turn_id: None,
            message: None,
            result_truncated: false,
            session_path: None,
            reload_failure: None,
            task_line: task.map(str::to_string),
            activity_name: activity.map(|(name, _)| name.to_string()),
            activity_summary: activity.map(|(_, summary)| summary.to_string()),
            segment_started_at: started.map(str::to_string),
            segment_elapsed_ms: None,
            waiting_for_approval: false,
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
        files: Vec<FileChangeSnapshot>,
    ) -> TurnDiffSnapshot {
        TurnDiffSnapshot {
            parent_session_id: "parent-1".to_string(),
            revision: 7,
            availability,
            turn_id: (availability == ChangesAvailability::Ready).then(|| "turn-1".into()),
            files,
        }
    }

    fn task(id: &str, command: &str) -> RunningTaskSnapshot {
        RunningTaskSnapshot {
            id: id.to_string(),
            command: command.to_string(),
            started_at_ms: 0,
        }
    }

    fn empty_changes() -> TurnDiffSnapshot {
        changes(ChangesAvailability::Ready, Vec::new())
    }

    fn show(
        height: u16,
        subagents: &[AgentSnapshot],
        todos: &[TodoItem],
        todo_hidden: bool,
        changes: &TurnDiffSnapshot,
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
                RailBlock::Changes(_) => Vec::new(),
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

    fn changes_block(frame: &RailFrame) -> Option<RailChanges> {
        frame.blocks.iter().find_map(|block| match block {
            RailBlock::Changes(changes) => Some(*changes),
            _ => None,
        })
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
    fn rail_changes_keeps_totals_when_the_border_does_not_fit() {
        let snapshot = changes(ChangesAvailability::Ready, numbered_files(4));
        for (height, bordered, rows) in [(20, true, 3), (2, false, 1), (1, false, 1)] {
            let frame = show(height, &[], &[], false, &snapshot, &[]);
            assert_eq!(
                changes_block(&frame),
                Some(RailChanges::Badge {
                    files: 4,
                    totals: Some((4, 0)),
                    bordered,
                })
            );
            assert_eq!(frame.occupied_rows(), rows);
        }
    }

    #[test]
    fn rail_fit_preserves_groups_before_todo_concessions() {
        let todos = vec![todo("ship the rail")];
        let running = vec![task("b-1", "cargo test")];
        let changes = changes(
            ChangesAvailability::Ready,
            vec![file("only.rs", FileChangeStatus::Added, Some(3), Some(1))],
        );
        let roomy = show(12, &[], &todos, false, &changes, &running);
        assert_eq!(roomy.todo, RailTodoMode::Card);
        assert!(roomy.separate_blocks);
        assert!(has_running(&roomy));
        assert!(matches!(
            changes_block(&roomy),
            Some(RailChanges::Badge { bordered: true, .. })
        ));
        // Two-tier height budget: at height 6, Changes degrades to 1-row borderless summary
        // and Todo degrades to 1-row summary (neither summary is dropped), fitting in 5 rows.
        let tight = show(6, &[], &todos, false, &changes, &running);
        assert!(!tight.closed);
        assert_eq!(tight.todo, RailTodoMode::Summary);
        assert!(has_running(&tight));
        assert_eq!(
            changes_block(&tight),
            Some(RailChanges::Badge {
                files: 1,
                totals: Some((3, 1)),
                bordered: false,
            })
        );
        assert_eq!(tight.occupied_rows(), 5);
        // At height 7 (`running 3 + todo card 3 + borderless changes 1 = 7`), Todo card fits!
        let medium = show(7, &[], &todos, false, &changes, &running);
        assert_eq!(medium.todo, RailTodoMode::Card);
        assert!(matches!(
            changes_block(&medium),
            Some(RailChanges::Badge {
                bordered: false,
                ..
            })
        ));
        let summary = show(5, &[], &todos, false, &changes, &running);
        assert_eq!(summary.todo, RailTodoMode::Summary);
        assert!(has_running(&summary));
        assert!(changes_block(&summary).is_some());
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
    fn rail_changes_counts_all_files_and_keeps_unknown_totals_unknown() {
        let mut files = numbered_files(14);
        files[10].additions = Some(1784);
        files[10].deletions = Some(5);
        let snapshot = changes(ChangesAvailability::Ready, files.clone());
        let frame = show(20, &[], &[], false, &snapshot, &[]);
        assert_eq!(
            changes_block(&frame),
            Some(RailChanges::Badge {
                files: 14,
                totals: Some((1797, 5)),
                bordered: true,
            })
        );

        files[12].status = FileChangeStatus::Unknown;
        let snapshot = changes(ChangesAvailability::Ready, files);
        let frame = show(20, &[], &[], false, &snapshot, &[]);
        assert_eq!(
            changes_block(&frame),
            Some(RailChanges::Badge {
                files: 14,
                totals: None,
                bordered: true,
            })
        );
    }

    #[test]
    fn rail_changes_loading_is_not_an_empty_list() {
        let remembered = vec![file("a.rs", FileChangeStatus::Added, Some(3), Some(1))];
        for (availability, label) in [
            (ChangesAvailability::Loading, "Changes loading"),
            (ChangesAvailability::Unavailable, "Changes unavailable"),
        ] {
            let snapshot = changes(availability, remembered.clone());
            let frame = show(20, &[], &[], false, &snapshot, &[]);
            assert_eq!(changes_block(&frame), Some(RailChanges::Status(label)));
        }

        let frame = show(20, &[], &[], false, &empty_changes(), &[]);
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
            vec![file("only.rs", FileChangeStatus::Added, Some(3), Some(1))],
        );
        let running = vec![task("b-1", "cargo test")];
        let full_changes = Some(RailChanges::Badge {
            files: 1,
            totals: Some((3, 1)),
            bordered: true,
        });

        for height in [8, 10, 13, 15] {
            let frame = show(height, &subagents, &todos, false, &changes, &running);
            assert!(!frame.closed, "height={height}");
            assert!(has_running(&frame));
            assert!(!subagent_lines(&frame).is_empty());
            assert!(changes_block(&frame).is_some());
            assert!(frame.occupied_rows() <= height as usize);
        }
        assert!(show(7, &subagents, &todos, false, &changes, &running).closed);
        let roomy = show(15, &subagents, &todos, false, &changes, &running);
        assert_eq!(roomy.todo, RailTodoMode::Card);
        assert!(roomy.separate_blocks);
        assert_eq!(changes_block(&roomy), full_changes);
        let shut = show(3, &subagents, &todos, false, &changes, &running);
        assert!(shut.closed);
        assert_eq!(shut.todo, RailTodoMode::LeftStack);
        let restored = show(15, &subagents, &todos, false, &changes, &running);
        assert_eq!(changes_block(&restored), full_changes);
        assert_eq!(running_lines(&restored).len(), 3);
        assert_eq!(subagent_lines(&restored).len(), 3);
        let preferred = show(15, &subagents, &todos, true, &changes, &running);
        assert_eq!(preferred.todo, RailTodoMode::Summary);
    }

    #[test]
    fn rail_changes_records_relative_changes_area() {
        let subagents = vec![agent(
            "agent-1",
            AgentStatus::Running,
            Some("parent task"),
            None,
            None,
            None,
        )];
        let changes_ready = changes(
            ChangesAvailability::Ready,
            vec![file("only.rs", FileChangeStatus::Added, Some(3), Some(1))],
        );
        let roomy = show(20, &subagents, &[], false, &changes_ready, &[]);
        // Subagents takes rows 0..3, blank gap row 3, bordered changes badge rows 4..7.
        assert_eq!(
            roomy.changes_area,
            ratatui::layout::Rect::new(0, 4, RAIL_CONTENT_COLS as u16, 3)
        );

        let compact = show(1, &[], &[], false, &changes_ready, &[]);
        assert_eq!(
            compact.changes_area,
            ratatui::layout::Rect::new(0, 0, RAIL_CONTENT_COLS as u16, 1)
        );

        let loading = changes(ChangesAvailability::Loading, Vec::new());
        let loading_frame = show(10, &[], &[], false, &loading, &[]);
        assert_eq!(
            loading_frame.changes_area,
            ratatui::layout::Rect::new(0, 0, RAIL_CONTENT_COLS as u16, 1)
        );

        let empty = show(20, &subagents, &[], false, &empty_changes(), &[]);
        assert_eq!(empty.changes_area, ratatui::layout::Rect::default());
    }

    #[test]
    fn rail_two_tier_height_budget_splits_evenly_and_preserves_summaries() {
        let subagents: Vec<AgentSnapshot> = (0..10)
            .map(|i| {
                agent(
                    &format!("a-{i:02}"),
                    AgentStatus::Running,
                    Some(&format!("Subagent {i}")),
                    None,
                    None,
                    None,
                )
            })
            .collect();
        let running: Vec<RunningTaskSnapshot> = (0..10)
            .map(|i| task(&format!("t-{i:02}"), &format!("cmd-{i}")))
            .collect();
        // 5 todos -> card takes 7 rows (5 items + 2 borders), summary takes 1 row.
        let todos: Vec<TodoItem> = (0..5).map(|i| todo(&format!("todo {i}"))).collect();
        let changes_ready = changes(
            ChangesAvailability::Ready,
            vec![file("only.rs", FileChangeStatus::Added, Some(3), Some(1))],
        );

        // Height 26 (no blanks? Subagents 5 + Todo 7 + Changes 1 + Tasks 5 = 18;
        // 26 - 3 blanks - 7 todo - 3 changes = 13 -> split 6/7 between groups!).
        let balanced = show(26, &subagents, &todos, false, &changes_ready, &running);
        let b_groups: Vec<_> = balanced.activity_groups().collect();
        let diff = b_groups[0].list.height.abs_diff(b_groups[1].list.height);
        assert!(
            diff <= 1,
            "water-filling split must stay balanced: {b_groups:?}"
        );

        // Height 18 (typical 80x24 rail budget):
        // Tier-1 keeps 3 items (5 rows) per group + Todo card (7 rows) + Changes 1-row summary = 18.
        let h18 = show(18, &subagents, &todos, false, &changes_ready, &running);
        assert!(!h18.closed);
        assert!(!h18.separate_blocks);
        assert_eq!(h18.todo, RailTodoMode::Card);
        assert_eq!(
            changes_block(&h18),
            Some(RailChanges::Badge {
                files: 1,
                totals: Some((3, 1)),
                bordered: false,
            })
        );
        for g in h18.activity_groups() {
            assert_eq!(g.visible.len(), 3);
        }

        // Height 12: Todo degrades to 1-row summary, Changes summary stays visible, both groups keep 3 items.
        let h12 = show(12, &subagents, &todos, false, &changes_ready, &running);
        assert!(!h12.closed);
        assert_eq!(h12.todo, RailTodoMode::Summary);
        assert!(matches!(
            changes_block(&h12),
            Some(RailChanges::Badge {
                bordered: false,
                ..
            })
        ));
        for g in h12.activity_groups() {
            assert_eq!(g.visible.len(), 3);
        }

        // Height 8: Tier-2 shrinks both groups evenly to 1 item (3 rows each), preserving both summaries.
        let h8 = show(8, &subagents, &todos, false, &changes_ready, &running);
        assert!(!h8.closed);
        assert_eq!(h8.todo, RailTodoMode::Summary);
        assert!(matches!(
            changes_block(&h8),
            Some(RailChanges::Badge {
                bordered: false,
                ..
            })
        ));
        for g in h8.activity_groups() {
            assert_eq!(g.visible.len(), 1);
        }
        assert_eq!(h8.occupied_rows(), 8);

        // Height 7: cannot fit Tier-2 + both summaries -> closes rail and moves Todo to LeftStack.
        let h7 = show(7, &subagents, &todos, false, &changes_ready, &running);
        assert!(h7.closed);
        assert_eq!(h7.todo, RailTodoMode::LeftStack);
    }
}
