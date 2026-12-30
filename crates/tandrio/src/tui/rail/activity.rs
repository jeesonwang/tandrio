use tools::{AgentSnapshot, AgentStatus, TaskPhase, TaskRecordSnapshot, TerminationReason};

use super::clean_inline;

/// Independently controlled activity groups in the rail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RailGroupKind {
    Subagents,
    BackgroundTasks,
}

/// Whether a group displays only active items or its complete retained history.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum RailFilter {
    #[default]
    Active,
    All,
}

/// Activity state derived exclusively from authoritative snapshot metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RailItemState {
    Pending,
    Running,
    WaitingApproval,
    Draining,
    Completed,
    Errored,
    Interrupted,
    Shutdown,
    Unknown,
}

/// An untruncated logical row whose key preserves the source item's identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RailActivityRow {
    pub(crate) key: String,
    pub(crate) label: String,
    pub(crate) state: RailItemState,
    pub(crate) disambiguator: Option<String>,
    pub(crate) started_at_ms: Option<i64>,
    pub(crate) sort_ts_ms: u64,
}

impl RailActivityRow {
    pub(crate) fn is_active(&self) -> bool {
        matches!(
            self.state,
            RailItemState::Pending
                | RailItemState::Running
                | RailItemState::WaitingApproval
                | RailItemState::Draining
        )
    }
}

pub(crate) fn format_compact_elapsed(started_at_ms: i64, now_ms: i64) -> String {
    let secs = now_ms.saturating_sub(started_at_ms).max(0) / 1000;
    if secs == 0 {
        "<1s".to_string()
    } else if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else {
        let hours = secs / 3600;
        let mins = (secs % 3600) / 60;
        if mins == 0 {
            format!("{hours}h")
        } else {
            format!("{hours}h{mins}m")
        }
    }
}

fn parse_rfc3339_ms(raw: Option<&str>) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(raw?.trim())
        .ok()
        .map(|dt| dt.timestamp_millis())
}

/// User choices retained independently of periodic activity snapshots.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct RailGroupState {
    pub(crate) filter: RailFilter,
    pub(crate) expanded_override: Option<bool>,
    pub(crate) scroll: usize,
}

impl RailGroupState {
    pub(crate) fn expanded(&self, has_active: bool) -> bool {
        self.expanded_override
            .unwrap_or(has_active || self.filter == RailFilter::All)
    }

    pub(crate) fn toggle_expanded(&mut self, has_active: bool) {
        self.expanded_override = Some(!self.expanded(has_active));
    }

    pub(crate) fn toggle_filter(&mut self, _has_active: bool) {
        self.filter = match self.filter {
            RailFilter::Active => RailFilter::All,
            RailFilter::All => RailFilter::Active,
        };
        // See all opens the group; See less restores activity-driven expansion.
        self.expanded_override = None;
        self.scroll = 0;
    }

    pub(crate) fn scroll_by(&mut self, delta: i32, rows: usize, viewport: usize) {
        let max_scroll = if viewport == 0 {
            0
        } else {
            rows.saturating_sub(viewport)
        };
        self.scroll = self
            .scroll
            .min(max_scroll)
            .saturating_add_signed(delta as isize)
            .min(max_scroll);
    }
}

/// Project every non-root agent identity, including terminal and unloaded agents.
pub(crate) fn subagent_rows(snaps: &[AgentSnapshot]) -> Vec<RailActivityRow> {
    // Keep the last supplied snapshot for repeated identities before allocating labels.
    let mut agents: Vec<_> = snaps
        .iter()
        .rev()
        .filter(|snap| snap.canonical_path != "/root")
        .collect();
    agents.sort_by(|a, b| a.canonical_path.split('/').cmp(b.canonical_path.split('/')));
    agents.dedup_by(|a, b| a.canonical_path == b.canonical_path);
    let mut rows: Vec<RailActivityRow> = agents
        .into_iter()
        .map(|snap| {
            let state = match snap.status {
                AgentStatus::PendingInit if snap.waiting_for_approval => {
                    RailItemState::WaitingApproval
                }
                AgentStatus::Running if snap.waiting_for_approval => RailItemState::WaitingApproval,
                AgentStatus::PendingInit => RailItemState::Pending,
                AgentStatus::Running => RailItemState::Running,
                AgentStatus::Completed => RailItemState::Completed,
                AgentStatus::Errored => RailItemState::Errored,
                AgentStatus::Interrupted => RailItemState::Interrupted,
                AgentStatus::Shutdown => RailItemState::Shutdown,
            };
            let active = matches!(
                state,
                RailItemState::Pending
                    | RailItemState::Running
                    | RailItemState::WaitingApproval
                    | RailItemState::Draining
            );
            RailActivityRow {
                key: snap.canonical_path.clone(),
                label: first_label(&[
                    snap.task_line.as_deref().unwrap_or(""),
                    &snap.task_name,
                    &snap.canonical_path,
                ]),
                state,
                disambiguator: None,
                started_at_ms: active
                    .then(|| parse_rfc3339_ms(snap.segment_started_at.as_deref()))
                    .flatten(),
                sort_ts_ms: 0,
            }
        })
        .collect();
    disambiguate_subagents(&mut rows);
    rows
}

fn disambiguate_subagents(rows: &mut [RailActivityRow]) {
    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for row in rows.iter() {
        *counts.entry(row.label.clone()).or_insert(0) += 1;
    }
    let mut leaf_counts_by_label: std::collections::HashMap<
        String,
        std::collections::HashMap<String, usize>,
    > = std::collections::HashMap::new();
    for row in rows.iter() {
        if counts.get(&row.label).copied().unwrap_or(0) > 1 {
            let leaf = row.key.rsplit('/').next().unwrap_or(&row.key).to_string();
            *leaf_counts_by_label
                .entry(row.label.clone())
                .or_default()
                .entry(leaf)
                .or_insert(0) += 1;
        }
    }
    for row in rows.iter_mut() {
        if counts.get(&row.label).copied().unwrap_or(0) > 1 {
            let leaf = row.key.rsplit('/').next().unwrap_or(&row.key);
            let leaf_collides = leaf_counts_by_label
                .get(&row.label)
                .and_then(|map| map.get(leaf))
                .copied()
                .unwrap_or(0)
                > 1;
            let suffix = if leaf_collides {
                row.key.strip_prefix("/root/").unwrap_or(&row.key)
            } else {
                leaf
            };
            let cleaned = clean_inline(suffix);
            if !cleaned.is_empty() {
                row.disambiguator = Some(cleaned);
            }
        }
    }
}

/// Project authoritative task records without reading logs or affecting processes.
pub(crate) fn background_task_rows(tasks: &[TaskRecordSnapshot]) -> Vec<RailActivityRow> {
    let mut tasks: Vec<_> = tasks.iter().rev().collect();
    tasks.sort_by(|a, b| a.id.cmp(&b.id));
    tasks.dedup_by(|a, b| a.id == b.id);
    let mut rows: Vec<RailActivityRow> = tasks
        .into_iter()
        .map(|task| {
            let state = task_state(task);
            let active = matches!(
                state,
                RailItemState::Pending
                    | RailItemState::Running
                    | RailItemState::WaitingApproval
                    | RailItemState::Draining
            );
            RailActivityRow {
                key: task.id.clone(),
                label: first_label(&[
                    &task.command,
                    task.description.as_deref().unwrap_or(""),
                    "Background task",
                ]),
                state,
                disambiguator: None,
                started_at_ms: (active && task.started_at_ms > 0)
                    .then_some(task.started_at_ms as i64),
                sort_ts_ms: task.finished_at_ms.unwrap_or(task.started_at_ms),
            }
        })
        .collect();
    finalize_background_task_rows(&mut rows);
    rows
}

pub(crate) fn finalize_background_task_rows(rows: &mut [RailActivityRow]) {
    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for row in rows.iter() {
        *counts.entry(row.label.clone()).or_insert(0) += 1;
    }
    for row in rows.iter_mut() {
        row.disambiguator = if counts.get(&row.label).copied().unwrap_or(0) > 1 {
            let cleaned = clean_inline(&row.key);
            (!cleaned.is_empty()).then_some(cleaned)
        } else {
            None
        };
    }
    rows.sort_by(|a, b| match (a.is_active(), b.is_active()) {
        (true, false) => std::cmp::Ordering::Less,
        (false, true) => std::cmp::Ordering::Greater,
        (true, true) => a.key.cmp(&b.key),
        (false, false) => b
            .sort_ts_ms
            .cmp(&a.sort_ts_ms)
            .then_with(|| a.key.cmp(&b.key)),
    });
}

fn first_label(candidates: &[&str]) -> String {
    candidates
        .iter()
        .map(|text| clean_inline(text))
        .find(|label| !label.is_empty())
        .unwrap_or_default()
}

fn task_state(task: &TaskRecordSnapshot) -> RailItemState {
    match task.phase {
        TaskPhase::Starting => RailItemState::Pending,
        TaskPhase::Running => RailItemState::Running,
        TaskPhase::Draining => RailItemState::Draining,
        TaskPhase::Terminal => match task.termination.as_ref() {
            Some(TerminationReason::Exited(0)) => RailItemState::Completed,
            Some(
                TerminationReason::Exited(_)
                | TerminationReason::Signaled(_)
                | TerminationReason::TimedOut
                | TerminationReason::WaitError(_),
            ) => RailItemState::Errored,
            Some(
                TerminationReason::UserStopped
                | TerminationReason::ModelStopped
                | TerminationReason::InterruptedOnRestart,
            ) => RailItemState::Interrupted,
            Some(TerminationReason::SessionClosed) => RailItemState::Shutdown,
            Some(TerminationReason::Unknown) | None => RailItemState::Unknown,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tools::{AgentStatus, LogAvailability, TaskPhase, TerminationReason};

    fn agent(path: &str, status: AgentStatus) -> AgentSnapshot {
        AgentSnapshot {
            root_session_id: "root-session".into(),
            session_id: format!("session-{path}"),
            parent_session_id: "root-session".into(),
            canonical_path: path.into(),
            task_name: "Task name".into(),
            role_name: "default".into(),
            status,
            resident: true,
            resumable: false,
            last_turn_id: None,
            active_turn_id: None,
            message: None,
            result_truncated: false,
            session_path: None,
            reload_failure: None,
            task_line: None,
            activity_name: None,
            activity_summary: None,
            segment_started_at: None,
            segment_elapsed_ms: None,
            waiting_for_approval: false,
        }
    }

    fn task(id: &str, phase: TaskPhase) -> TaskRecordSnapshot {
        TaskRecordSnapshot {
            provenance: None,
            origin: tools::TaskOrigin::Background,
            detached: false,
            id: id.into(),
            tool_call_id: None,
            owner_session_id: Some("root-session".into()),
            owner_agent_path: None,
            command: "cargo test".into(),
            description: None,
            cwd: None,
            started_at_ms: 0,
            finished_at_ms: None,
            phase,
            termination: None,
            cleanup_unconfirmed: false,
            output_drain_incomplete: false,
            log_availability: LogAvailability::Unavailable,
            output_bytes: 0,
            tail_preview: String::new(),
            observed: None,
            needs_model_delivery: false,
            origin_branch_active: true,
        }
    }

    #[test]
    fn rail_activity_subagents_count_identities_and_include_unloaded_history() {
        let root = agent("/root", AgentStatus::Running);
        let mut earlier = agent("/root/worker", AgentStatus::Completed);
        earlier.last_turn_id = Some("turn-one".into());
        let mut running = agent("/root/worker", AgentStatus::Running);
        running.last_turn_id = Some("turn-two".into());
        let completed = agent("/root/done", AgentStatus::Completed);
        let mut unloaded = agent("/root/unloaded", AgentStatus::Interrupted);
        unloaded.resident = false;
        let rows = subagent_rows(&[root, earlier, completed, unloaded, running]);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows.iter().filter(|row| row.is_active()).count(), 1);
        assert_eq!(rows[1].key, "/root/unloaded");
        assert_eq!(rows[1].state, RailItemState::Interrupted);
        assert_eq!(rows[2].key, "/root/worker");
        assert_eq!(rows[2].state, RailItemState::Running);
    }

    #[test]
    fn rail_activity_agent_states_preserve_terminal_meaning() {
        for (status, state, active) in [
            (AgentStatus::PendingInit, RailItemState::Pending, true),
            (AgentStatus::Running, RailItemState::Running, true),
            (AgentStatus::Completed, RailItemState::Completed, false),
            (AgentStatus::Errored, RailItemState::Errored, false),
            (AgentStatus::Interrupted, RailItemState::Interrupted, false),
            (AgentStatus::Shutdown, RailItemState::Shutdown, false),
        ] {
            let rows = subagent_rows(&[agent("/root/worker", status)]);
            assert_eq!(rows[0].state, state, "{status:?}");
            assert_eq!(rows[0].is_active(), active, "{status:?}");
        }
    }

    #[test]
    fn rail_activity_task_phase_controls_activity_before_termination() {
        for (phase, state, active) in [
            (TaskPhase::Starting, RailItemState::Pending, true),
            (TaskPhase::Running, RailItemState::Running, true),
            (TaskPhase::Draining, RailItemState::Draining, true),
            (TaskPhase::Terminal, RailItemState::Completed, false),
        ] {
            let mut snapshot = task("task-1", phase);
            snapshot.termination = Some(TerminationReason::Exited(0));
            let rows = background_task_rows(&[snapshot]);
            assert_eq!(rows[0].state, state, "{phase:?}");
            assert_eq!(rows[0].is_active(), active, "{phase:?}");
        }
    }

    #[test]
    fn rail_activity_task_terminal_reasons_are_not_inferred_from_logs() {
        for (reason, state) in [
            (Some(TerminationReason::Exited(0)), RailItemState::Completed),
            (Some(TerminationReason::Exited(1)), RailItemState::Errored),
            (Some(TerminationReason::Exited(-1)), RailItemState::Errored),
            (Some(TerminationReason::Signaled(9)), RailItemState::Errored),
            (Some(TerminationReason::TimedOut), RailItemState::Errored),
            (
                Some(TerminationReason::WaitError("wait failed".into())),
                RailItemState::Errored,
            ),
            (
                Some(TerminationReason::UserStopped),
                RailItemState::Interrupted,
            ),
            (
                Some(TerminationReason::ModelStopped),
                RailItemState::Interrupted,
            ),
            (
                Some(TerminationReason::InterruptedOnRestart),
                RailItemState::Interrupted,
            ),
            (
                Some(TerminationReason::SessionClosed),
                RailItemState::Shutdown,
            ),
            (Some(TerminationReason::Unknown), RailItemState::Unknown),
            (None, RailItemState::Unknown),
        ] {
            let mut snapshot = task("task-1", TaskPhase::Terminal);
            snapshot.termination = reason.clone();
            snapshot.tail_preview = "success".into();
            snapshot.cleanup_unconfirmed = true;
            snapshot.output_drain_incomplete = true;
            let rows = background_task_rows(&[snapshot]);
            assert_eq!(rows[0].state, state, "{reason:?}");
            assert!(!rows[0].is_active(), "{reason:?}");
        }
    }

    #[test]
    fn rail_activity_all_and_manual_collapse_are_independent() {
        let mut agents = RailGroupState::default();
        let tasks = RailGroupState::default();
        assert!(agents.expanded(true));
        assert!(!agents.expanded(false));
        agents.toggle_filter(true);
        assert_eq!(agents.filter, RailFilter::All);
        assert!(agents.expanded(false));
        assert_eq!(tasks.filter, RailFilter::Active);
        agents.toggle_expanded(false);
        assert!(!agents.expanded(true));
        agents.toggle_filter(false);
        assert_eq!(agents.filter, RailFilter::Active);
        assert!(!agents.expanded(false));
    }

    #[test]
    fn rail_activity_manual_collapse_survives_activity_refresh() {
        let mut group = RailGroupState::default();
        group.toggle_expanded(true);
        assert_eq!(group.expanded_override, Some(false));
        for has_active in [false, true, true, false] {
            assert!(!group.expanded(has_active));
        }
    }

    #[test]
    fn rail_activity_see_less_clears_temporary_expansion() {
        let mut group = RailGroupState::default();
        group.toggle_expanded(false);
        assert!(group.expanded(false));
        group.toggle_filter(false);
        assert!(group.expanded(false));
        group.toggle_filter(false);
        assert_eq!(group.expanded_override, None);
        assert!(!group.expanded(false));
        assert!(group.expanded(true));
    }

    #[test]
    fn rail_activity_see_all_reopens_a_manually_collapsed_group() {
        let mut group = RailGroupState::default();
        group.toggle_expanded(true);
        group.toggle_filter(true);
        assert!(group.expanded(false));
    }

    #[test]
    fn rail_activity_group_filters_and_scrolling_are_independent() {
        let mut agents = RailGroupState::default();
        let mut tasks = RailGroupState::default();
        agents.scroll_by(3, 10, 4);
        tasks.scroll_by(2, 8, 3);
        agents.toggle_filter(true);
        assert_eq!(agents.scroll, 0);
        assert_eq!(tasks.scroll, 2);
        assert_eq!(tasks.filter, RailFilter::Active);
        tasks.toggle_expanded(true);
        assert!(agents.expanded(false));
        assert!(!tasks.expanded(true));
        agents.scroll_by(2, 10, 4);
        agents.toggle_filter(false);
        assert_eq!(agents.scroll, 0);
    }

    #[test]
    fn rail_activity_scroll_clamps_large_deltas_and_shrinking_rows() {
        let mut group = RailGroupState::default();
        group.scroll_by(i32::MAX, 10, 3);
        assert_eq!(group.scroll, 7);
        group.scroll_by(-1, 5, 2);
        assert_eq!(group.scroll, 2);
        group.scroll_by(i32::MIN, 5, 2);
        assert_eq!(group.scroll, 0);
        group.scroll_by(i32::MAX, 2, 3);
        assert_eq!(group.scroll, 0);
        group.scroll_by(1, 0, 3);
        assert_eq!(group.scroll, 0);
        group.scroll_by(1, 5, 0);
        assert_eq!(group.scroll, 0);
    }

    #[test]
    fn rail_activity_agent_labels_use_clean_first_line_fallbacks() {
        for (task_line, task_name, expected) in [
            (
                Some(" \x1b[31mReview\x1b[0m\tcode\x07\nsecret"),
                "Name",
                "Review code",
            ),
            (
                Some("\nnot the title"),
                " Named\tjob\r\nsecret",
                "Named job",
            ),
            (Some("\x1b[31m\x1b[0m"), "\x07 \t", "/root/worker"),
            (None, " Name\nsecret", "Name"),
        ] {
            let mut snapshot = agent("/root/worker", AgentStatus::Running);
            snapshot.task_line = task_line.map(str::to_string);
            snapshot.task_name = task_name.into();
            assert_eq!(subagent_rows(&[snapshot])[0].label, expected);
        }
    }

    #[test]
    fn rail_activity_projection_preserves_unclipped_labels_and_identity() {
        let mut snapshot = agent("/root/worker", AgentStatus::Running);
        snapshot.task_line =
            Some("A complete descriptive task title longer than twenty seven columns".into());
        let rows = subagent_rows(&[snapshot]);
        assert_eq!(rows[0].key, "/root/worker");
        assert_eq!(
            rows[0].label,
            "A complete descriptive task title longer than twenty seven columns"
        );
    }

    #[test]
    fn rail_activity_subagents_sort_by_path_segments_and_deduplicate_paths() {
        let mut latest = agent("/root/a/child", AgentStatus::Running);
        latest.session_id = "new-session".into();
        let snapshots = [
            agent("/root/z", AgentStatus::Completed),
            agent("/root/a/child", AgentStatus::Completed),
            agent("/root/a-other", AgentStatus::Completed),
            agent("/root/a", AgentStatus::Completed),
            latest,
        ];
        let rows = subagent_rows(&snapshots);
        assert_eq!(
            rows.iter().map(|row| row.key.as_str()).collect::<Vec<_>>(),
            ["/root/a", "/root/a/child", "/root/a-other", "/root/z"]
        );
        assert_eq!(rows[1].state, RailItemState::Running);
        let reversed: Vec<_> = snapshots.into_iter().rev().collect();
        assert_eq!(
            subagent_rows(&reversed)
                .iter()
                .map(|row| row.key.as_str())
                .collect::<Vec<_>>(),
            ["/root/a", "/root/a/child", "/root/a-other", "/root/z"]
        );
    }

    #[test]
    fn rail_activity_background_tasks_deduplicate_ids_and_sort_stably() {
        let mut t1 = task("task-z", TaskPhase::Terminal);
        t1.finished_at_ms = Some(100);
        let mut t2 = task("task-m", TaskPhase::Terminal);
        t2.finished_at_ms = Some(300);
        let mut t3 = task("task-z", TaskPhase::Draining);
        t3.started_at_ms = 500;
        let t4 = task("task-a", TaskPhase::Running);
        let rows = background_task_rows(&[t1, t2, t4, t3]);
        assert_eq!(rows.len(), 3);
        // Active first by id ascending ("task-a", "task-z"), then terminal by finished desc ("task-m").
        assert_eq!(rows[0].key, "task-a");
        assert_eq!(rows[1].key, "task-z");
        assert_eq!(rows[1].state, RailItemState::Draining);
        assert_eq!(rows[2].key, "task-m");
        assert_eq!(rows[2].state, RailItemState::Unknown);
        // Terminal task timestamp is ordered descending before older terminal tasks.
        let mut done_old = task("task-1", TaskPhase::Terminal);
        done_old.finished_at_ms = Some(10);
        let mut done_new = task("task-2", TaskPhase::Terminal);
        done_new.finished_at_ms = Some(200);
        let done_rows = background_task_rows(&[done_old, done_new]);
        assert_eq!(done_rows[0].key, "task-2");
        assert_eq!(done_rows[1].key, "task-1");
    }

    #[test]
    fn rail_activity_waiting_approval_and_elapsed_and_disambiguation() {
        assert_eq!(format_compact_elapsed(1_000, 1_000), "<1s");
        assert_eq!(format_compact_elapsed(5_000, 1_000), "<1s");
        assert_eq!(format_compact_elapsed(0, 45_999), "45s");
        assert_eq!(format_compact_elapsed(0, 59_000), "59s");
        assert_eq!(format_compact_elapsed(0, 60_000), "1m");
        assert_eq!(format_compact_elapsed(0, 185_000), "3m");
        assert_eq!(format_compact_elapsed(0, 3_600_000), "1h");
        assert_eq!(format_compact_elapsed(0, 3_720_000), "1h2m");

        let mut wait = agent("/root/a1", AgentStatus::Running);
        wait.task_line = Some("Reviewer".into());
        wait.waiting_for_approval = true;
        wait.segment_started_at = Some("2026-10-13T12:00:00Z".into());

        let mut interrupted = agent("/root/b2", AgentStatus::Interrupted);
        interrupted.task_line = Some("Reviewer".into());

        let mut unique = agent("/root/nested/b2", AgentStatus::Running);
        unique.task_line = Some("Unique task".into());

        let rows = subagent_rows(&[wait, interrupted, unique]);
        assert_eq!(rows[0].state, RailItemState::WaitingApproval);
        assert!(rows[0].is_active());
        assert_eq!(rows[0].disambiguator.as_deref(), Some("a1"));
        assert!(rows[0].started_at_ms.is_some());
        assert_eq!(rows[1].state, RailItemState::Interrupted);
        assert!(!rows[1].is_active());
        assert_eq!(rows[1].disambiguator.as_deref(), Some("b2"));
        assert_eq!(rows[2].disambiguator, None);

        // Nested leaf collision uses relative path without `/root/`.
        let mut n1 = agent("/root/p1/worker", AgentStatus::Running);
        n1.task_line = Some("Same".into());
        let mut n2 = agent("/root/p2/worker", AgentStatus::Running);
        n2.task_line = Some("Same".into());
        let nested = subagent_rows(&[n1, n2]);
        assert_eq!(nested[0].disambiguator.as_deref(), Some("p1/worker"));
        assert_eq!(nested[1].disambiguator.as_deref(), Some("p2/worker"));
    }

    #[test]
    fn rail_activity_background_labels_prefer_command_then_description_then_generic() {
        for (description, command, expected) in [
            (
                Some("Misleading description"),
                " \x1b[32mcargo\x1b[0m\ttest\x07\nsecret",
                "cargo test",
            ),
            (
                Some("\x1b[32mBuild\x1b[0m\tproject\x07\nsecret"),
                "\nignored command line",
                "Build project",
            ),
            (Some("\nignored"), " cargo\ttest\nsecret", "cargo test"),
            (None, "\x07\t", "Background task"),
            (Some("\x07\t"), "", "Background task"),
        ] {
            let mut snapshot = task("a6e9f301", TaskPhase::Running);
            snapshot.description = description.map(str::to_string);
            snapshot.command = command.into();
            assert_eq!(background_task_rows(&[snapshot])[0].label, expected);
        }
    }
}
