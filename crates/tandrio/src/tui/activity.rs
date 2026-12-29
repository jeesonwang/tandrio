use std::collections::{HashMap, HashSet};
use std::ops::Range;

use super::transcript::{EntryId, TranscriptEntry};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum InteractionTarget {
    GroupHeader(EntryId),
    Member(EntryId),
}

impl InteractionTarget {
    pub(crate) fn entry_id(self) -> EntryId {
        match self {
            Self::GroupHeader(id) | Self::Member(id) => id,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ActivityRun {
    // The group retains its identity across member folds.
    pub group_id: EntryId,
    pub members: Vec<EntryId>,
    pub entry_range: Range<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ActivityUnit {
    Single(usize),
    Group(ActivityRun),
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ActivityState {
    expanded: HashMap<EntryId, bool>,
    revision: u64,
}

pub(crate) fn scan_activity(entries: &[TranscriptEntry]) -> Vec<ActivityUnit> {
    let mut units = Vec::new();
    let mut index = 0;
    while index < entries.len() {
        if !is_run_member(&entries[index]) {
            units.push(ActivityUnit::Single(index));
            index += 1;
            continue;
        }
        let start = index;
        while index < entries.len() && is_run_member(&entries[index]) {
            index += 1;
        }
        let segment = &entries[start..index];
        let tool_count = segment
            .iter()
            .filter(|entry| is_activity_tool(entry))
            .count();
        if tool_count < 2 {
            units.extend((start..index).map(ActivityUnit::Single));
            continue;
        }
        let group_id = segment
            .iter()
            .find(|entry| is_activity_tool(entry))
            .map(TranscriptEntry::id)
            .expect("whitelist run with at least two tools");
        units.push(ActivityUnit::Group(ActivityRun {
            group_id,
            members: segment.iter().map(TranscriptEntry::id).collect(),
            entry_range: start..index,
        }));
    }
    units
}

pub(crate) fn visible_group_members<'a>(
    members: &'a [&'a TranscriptEntry],
    expanded: bool,
) -> impl DoubleEndedIterator<Item = &'a TranscriptEntry> {
    members
        .iter()
        .copied()
        .filter(move |entry| expanded || entry.activity_collapsed() == Some(false))
}

impl ActivityState {
    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    pub(crate) fn expanded(&self, id: EntryId) -> bool {
        self.expanded.get(&id).copied().unwrap_or(false)
    }

    pub(crate) fn set_expanded(&mut self, id: EntryId, expanded: bool) {
        if self.expanded(id) == expanded {
            return;
        }
        self.expanded.insert(id, expanded);
        self.revision = self.revision.saturating_add(1);
    }

    pub(crate) fn clear(&mut self) {
        self.expanded.clear();
        self.revision = self.revision.saturating_add(1);
    }

    pub(crate) fn reconcile(
        &mut self,
        previous: &[ActivityUnit],
        current: &[ActivityUnit],
        entries: &[TranscriptEntry],
        keep_visible: &HashSet<EntryId>,
    ) -> HashMap<InteractionTarget, InteractionTarget> {
        let present: HashSet<EntryId> = entries.iter().map(TranscriptEntry::id).collect();
        let old_groups: Vec<(&ActivityRun, bool)> = previous
            .iter()
            .filter_map(|unit| match unit {
                ActivityUnit::Group(run) => Some((run, self.expanded(run.group_id))),
                ActivityUnit::Single(_) => None,
            })
            .collect();

        let mut mapping = HashMap::new();
        for (run, _) in &old_groups {
            let Some(earliest) = run.members.iter().copied().find(|id| present.contains(id)) else {
                continue;
            };
            mapping.insert(
                InteractionTarget::GroupHeader(run.group_id),
                successor_target(earliest, current, entries),
            );
        }

        let mut next_expanded = HashMap::new();
        // An open body remains visible inside a closed group after regrouping.
        let needs_reveal = |id: &EntryId| keep_visible.contains(id) && !body_expanded(entries, *id);
        for unit in current {
            let ActivityUnit::Group(run) = unit else {
                continue;
            };
            let new_members: HashSet<EntryId> = run.members.iter().copied().collect();
            let sources: Vec<_> = old_groups
                .iter()
                .copied()
                .filter(|(old, _)| old.members.iter().any(|id| new_members.contains(id)))
                .collect();
            let expanded = if sources.len() > 1 {
                sources.iter().any(|(_, open)| *open) || run.members.iter().any(needs_reveal)
            } else if let Some((old, open)) = sources.first() {
                let old_members: HashSet<EntryId> = old.members.iter().copied().collect();
                *open || new_members.difference(&old_members).any(needs_reveal)
            } else {
                run.members
                    .iter()
                    .any(|id| keep_visible.contains(id) || body_expanded(entries, *id))
            };
            next_expanded.insert(run.group_id, expanded);
        }

        if self.expanded != next_expanded {
            self.expanded = next_expanded;
            self.revision = self.revision.saturating_add(1);
        }
        mapping
    }
}

fn is_activity_tool(entry: &TranscriptEntry) -> bool {
    matches!(
        entry,
        TranscriptEntry::Tool { name, status, .. }
            if !matches!(status, super::ToolStatus::AwaitingApproval | super::ToolStatus::Denied)
                && matches!(name.as_str(), "read_file" | "list_dir" | "grep")
    )
}

fn is_run_member(entry: &TranscriptEntry) -> bool {
    is_activity_tool(entry) || matches!(entry, TranscriptEntry::Thought { live: false, .. })
}

fn body_expanded(entries: &[TranscriptEntry], id: EntryId) -> bool {
    entries.iter().any(|entry| match entry {
        TranscriptEntry::Thought {
            id: entry_id,
            collapsed,
            ..
        }
        | TranscriptEntry::Tool {
            id: entry_id,
            collapsed,
            ..
        } if *entry_id == id => !*collapsed,
        _ => false,
    })
}

fn successor_target(
    earliest: EntryId,
    current: &[ActivityUnit],
    entries: &[TranscriptEntry],
) -> InteractionTarget {
    for unit in current {
        match unit {
            ActivityUnit::Group(run) if run.members.contains(&earliest) => {
                return InteractionTarget::GroupHeader(run.group_id);
            }
            ActivityUnit::Single(index)
                if entries
                    .get(*index)
                    .is_some_and(|entry| entry.id() == earliest) =>
            {
                return InteractionTarget::Member(earliest);
            }
            _ => {}
        }
    }
    InteractionTarget::Member(earliest)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::time::Instant;

    use chrono::Local;
    use protocol::InvocationOutcome;
    use shell::{SessionEvent, TurnOutcome};

    use super::super::transcript::{EntryId, TranscriptEntry, TranscriptModel};
    use super::*;

    #[test]
    fn activity_mixed_run_uses_first_tool_id() {
        use super::super::transcript::TranscriptModel;
        use chrono::Local;
        use shell::SessionEvent;
        use std::time::Instant;
        let mut model = TranscriptModel::default();
        for (i, name) in ["read_file", "grep", "list_dir"].iter().enumerate() {
            model.apply_event(
                &SessionEvent::ToolStarted {
                    call_id: i.to_string(),
                    name: (*name).into(),
                    summary: "x".into(),
                    display: None,
                },
                Local::now(),
                Instant::now(),
            );
        }
        let units = scan_activity(model.entries());
        let ActivityUnit::Group(run) = &units[0] else {
            panic!("expected group")
        };
        assert_eq!(units.len(), 1);
        assert_eq!(run.members.len(), 3);
        assert_eq!(run.group_id, model.entries()[0].id());
        assert_ne!(
            InteractionTarget::GroupHeader(run.group_id),
            InteractionTarget::Member(run.group_id)
        );
    }

    fn now() -> chrono::DateTime<chrono::Local> {
        Local::now()
    }

    fn tick() -> Instant {
        Instant::now()
    }

    fn start_tool(model: &mut TranscriptModel, call_id: &str, name: &str) {
        model.apply_event(
            &SessionEvent::ToolStarted {
                call_id: call_id.into(),
                name: name.into(),
                summary: name.into(),
                display: None,
            },
            now(),
            tick(),
        );
    }

    fn finish_tool(model: &mut TranscriptModel, call_id: &str, name: &str, ok: bool) {
        model.apply_event(
            &SessionEvent::ToolFinished {
                call_id: call_id.into(),
                name: name.into(),
                ok,
                outcome: if ok {
                    InvocationOutcome::Succeeded
                } else {
                    InvocationOutcome::Failed
                },
                summary: if ok { "ok" } else { "failed" }.into(),
                preview: "body".into(),
                preview_truncated: false,
                display: None,
            },
            now(),
            tick(),
        );
    }

    fn start_thought(model: &mut TranscriptModel, text: &str) {
        model.apply_event(
            &SessionEvent::ReasoningDelta { text: text.into() },
            now(),
            tick(),
        );
    }

    fn thought_index(entries: &[TranscriptEntry]) -> usize {
        entries
            .iter()
            .position(|entry| matches!(entry, TranscriptEntry::Thought { .. }))
            .expect("thought")
    }

    fn set_thought_live(entries: &mut [TranscriptEntry], live: bool) {
        let index = thought_index(entries);
        if let TranscriptEntry::Thought { live: flag, .. } = &mut entries[index] {
            *flag = live;
        }
    }

    fn set_entry_collapsed(entries: &mut [TranscriptEntry], id: EntryId, collapsed: bool) {
        for entry in entries {
            if entry.id() != id {
                continue;
            }
            match entry {
                TranscriptEntry::Thought {
                    collapsed: flag, ..
                }
                | TranscriptEntry::Tool {
                    collapsed: flag, ..
                } => *flag = collapsed,
                _ => {}
            }
        }
    }

    fn group_run(units: &[ActivityUnit], index: usize) -> &ActivityRun {
        match &units[index] {
            ActivityUnit::Group(run) => run,
            other => panic!("expected group at {index}, got {other:?}"),
        }
    }

    fn assert_group_then_singles(entries: &[TranscriptEntry], label: &str) {
        let units = scan_activity(entries);
        assert_eq!(units.len(), 3, "{label}");
        let run = group_run(&units, 0);
        assert_eq!(run.members.len(), 2, "{label}");
        assert_eq!(run.group_id, entries[0].id(), "{label}");
        assert_eq!(run.entry_range, 0..2, "{label}");
        assert!(matches!(units[1], ActivityUnit::Single(2)), "{label}");
        assert!(matches!(units[2], ActivityUnit::Single(3)), "{label}");
    }

    #[test]
    fn activity_scan_breaks_runs_on_non_whitelist() {
        for name in [
            "bash",
            "write_file",
            "edit_file",
            "get_task_output",
            "kill_task",
            "unknown_tool",
            "docs__search",
            "load_skill",
        ] {
            let mut model = TranscriptModel::default();
            start_tool(&mut model, "a", "read_file");
            start_tool(&mut model, "b", "read_file");
            start_tool(&mut model, "c", name);
            start_tool(&mut model, "d", "read_file");
            assert_group_then_singles(model.entries(), name);
        }

        let mut user = TranscriptModel::default();
        start_tool(&mut user, "a", "read_file");
        start_tool(&mut user, "b", "read_file");
        user.echo_user("hi", now());
        start_tool(&mut user, "c", "read_file");
        assert_group_then_singles(user.entries(), "user");

        let mut assistant = TranscriptModel::default();
        start_tool(&mut assistant, "a", "read_file");
        start_tool(&mut assistant, "b", "read_file");
        assistant.apply_event(
            &SessionEvent::TextDelta {
                text: "hello".into(),
            },
            now(),
            tick(),
        );
        start_tool(&mut assistant, "c", "read_file");
        assert_group_then_singles(assistant.entries(), "assistant");

        let mut skill_boundary = TranscriptModel::default();
        start_tool(&mut skill_boundary, "a", "read_file");
        start_tool(&mut skill_boundary, "b", "load_skill");
        start_tool(&mut skill_boundary, "c", "read_file");
        let skill_units = scan_activity(skill_boundary.entries());
        assert_eq!(skill_units.len(), 3, "read → Skill → read");
        assert!(matches!(skill_units[0], ActivityUnit::Single(0)));
        assert!(matches!(skill_units[1], ActivityUnit::Single(1)));
        assert!(matches!(skill_units[2], ActivityUnit::Single(2)));

        let mut mcp_boundary = TranscriptModel::default();
        start_tool(&mut mcp_boundary, "a", "read_file");
        start_tool(&mut mcp_boundary, "b", "docs__search");
        start_tool(&mut mcp_boundary, "c", "read_file");
        let mcp_units = scan_activity(mcp_boundary.entries());
        assert_eq!(mcp_units.len(), 3, "read → MCP → read");
        assert!(matches!(mcp_units[0], ActivityUnit::Single(0)));
        assert!(matches!(mcp_units[1], ActivityUnit::Single(1)));
        assert!(matches!(mcp_units[2], ActivityUnit::Single(2)));

        let mut grouped_then_skill = TranscriptModel::default();
        start_tool(&mut grouped_then_skill, "a", "read_file");
        start_tool(&mut grouped_then_skill, "b", "read_file");
        start_tool(&mut grouped_then_skill, "c", "load_skill");
        start_tool(&mut grouped_then_skill, "d", "read_file");
        assert_group_then_singles(grouped_then_skill.entries(), "read-read-skill-read");

        let mut system = TranscriptModel::default();
        start_tool(&mut system, "a", "read_file");
        start_tool(&mut system, "b", "read_file");
        system.apply_event(
            &SessionEvent::Error {
                message: "boom".into(),
            },
            now(),
            tick(),
        );
        start_tool(&mut system, "c", "read_file");
        assert_group_then_singles(system.entries(), "system");
        match &system.entries()[2] {
            TranscriptEntry::System { text, .. } => assert_eq!(text, "boom"),
            other => panic!("{other:?}"),
        }

        let mut worked = TranscriptModel::default();
        worked.begin_turn(tick());
        start_tool(&mut worked, "a", "read_file");
        start_tool(&mut worked, "b", "read_file");
        worked.apply_event(
            &SessionEvent::TurnEnded {
                report: None,
                prompt_id: "1".into(),
                outcome: TurnOutcome::Completed {
                    final_text: "x".into(),
                },
            },
            now(),
            tick(),
        );
        start_tool(&mut worked, "c", "read_file");
        assert_group_then_singles(worked.entries(), "worked");
        assert!(matches!(
            worked.entries()[2],
            TranscriptEntry::Worked { .. }
        ));
    }

    #[test]
    fn activity_scan_includes_running_and_failed_readonly_tools() {
        let mut model = TranscriptModel::default();
        start_tool(&mut model, "a", "read_file");
        finish_tool(&mut model, "a", "read_file", false);
        start_tool(&mut model, "b", "grep");
        let units = scan_activity(model.entries());
        assert_eq!(units.len(), 1);
        let run = group_run(&units, 0);
        assert_eq!(run.members.len(), 2);
        assert_eq!(run.group_id, model.entries()[0].id());
    }

    #[test]
    fn activity_scan_claims_finished_thoughts_in_original_order() {
        let mut model = TranscriptModel::default();
        start_thought(&mut model, "lead");
        start_tool(&mut model, "a", "read_file");
        start_thought(&mut model, "mid");
        start_tool(&mut model, "b", "read_file");
        start_thought(&mut model, "trail");
        let mut entries = model.entries().to_vec();
        if let TranscriptEntry::Thought { live, .. } = entries.last_mut().unwrap() {
            *live = false;
        }

        let units = scan_activity(&entries);
        assert_eq!(units.len(), 1);
        let run = group_run(&units, 0);
        assert_eq!(run.members.len(), 5);
        assert_eq!(run.group_id, entries[1].id());
        assert_ne!(run.group_id, entries[0].id());
        assert_eq!(run.entry_range, 0..5);
        assert_eq!(
            run.members,
            entries.iter().map(TranscriptEntry::id).collect::<Vec<_>>()
        );
    }

    #[test]
    fn activity_scan_emits_singles_below_tool_threshold() {
        let mut one_read = TranscriptModel::default();
        start_tool(&mut one_read, "a", "read_file");
        assert_eq!(
            scan_activity(one_read.entries()),
            vec![ActivityUnit::Single(0)]
        );

        let mut read_and_thought = TranscriptModel::default();
        start_tool(&mut read_and_thought, "a", "read_file");
        start_thought(&mut read_and_thought, "note");
        let mut entries = read_and_thought.entries().to_vec();
        set_thought_live(&mut entries, false);
        let units = scan_activity(&entries);
        assert_eq!(units.len(), 2);
        assert!(units
            .iter()
            .all(|unit| matches!(unit, ActivityUnit::Single(_))));

        let mut thought_only = TranscriptModel::default();
        start_thought(&mut thought_only, "only");
        let mut entries = thought_only.entries().to_vec();
        set_thought_live(&mut entries, false);
        assert_eq!(scan_activity(&entries), vec![ActivityUnit::Single(0)]);
    }

    #[test]
    fn activity_scan_live_thought_breaks_run() {
        let mut model = TranscriptModel::default();
        start_tool(&mut model, "a", "read_file");
        start_tool(&mut model, "b", "read_file");
        start_thought(&mut model, "thinking");
        start_tool(&mut model, "c", "read_file");
        start_tool(&mut model, "d", "read_file");
        let mut entries = model.entries().to_vec();
        set_thought_live(&mut entries, true);

        let units = scan_activity(&entries);
        assert_eq!(units.len(), 3);
        let left = group_run(&units, 0);
        assert_eq!(left.members.len(), 2);
        assert_eq!(left.entry_range, 0..2);
        assert!(matches!(units[1], ActivityUnit::Single(2)));
        let right = group_run(&units, 2);
        assert_eq!(right.members.len(), 2);
        assert_eq!(right.group_id, entries[3].id());
        assert_eq!(right.entry_range, 3..5);
    }

    #[test]
    fn activity_set_expanded_same_value_does_not_bump_revision() {
        let mut model = TranscriptModel::default();
        start_tool(&mut model, "a", "read_file");
        let id = model.entries()[0].id();
        let mut state = ActivityState::default();
        assert_eq!(state.revision(), 0);
        assert!(!state.expanded(id));
        state.set_expanded(id, false);
        assert_eq!(state.revision(), 0);
        state.set_expanded(id, true);
        let revision = state.revision();
        assert!(revision > 0);
        assert!(state.expanded(id));
        state.set_expanded(id, true);
        assert_eq!(state.revision(), revision);
        state.set_expanded(id, false);
        assert!(state.revision() > revision);
        assert!(!state.expanded(id));
    }

    #[test]
    fn activity_reconcile_live_thought_join_keeps_body() {
        let mut model = TranscriptModel::default();
        start_tool(&mut model, "a", "read_file");
        start_thought(&mut model, "plan");
        start_tool(&mut model, "b", "read_file");
        let mut entries = model.entries().to_vec();
        let thought_id = entries[1].id();
        set_thought_live(&mut entries, true);
        set_entry_collapsed(&mut entries, thought_id, false);
        let previous = scan_activity(&entries);
        assert!(previous
            .iter()
            .all(|unit| matches!(unit, ActivityUnit::Single(_))));

        set_thought_live(&mut entries, false);
        let current = scan_activity(&entries);
        assert_eq!(current.len(), 1);
        let mut state = ActivityState::default();
        state.reconcile(&previous, &current, &entries, &HashSet::from([thought_id]));
        assert!(state.expanded(group_run(&current, 0).group_id));
        match &entries[1] {
            TranscriptEntry::Thought {
                collapsed: false,
                live: false,
                ..
            } => {}
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn activity_reconcile_upgrade_and_hidden_member_table() {
        struct Case {
            label: &'static str,
            member_collapsed: bool,
            keep_visible: bool,
            expect_open: bool,
        }
        for case in [
            Case {
                label: "expanded single stays visible",
                member_collapsed: false,
                keep_visible: true,
                expect_open: true,
            },
            Case {
                label: "unexpanded single stays collapsed",
                member_collapsed: true,
                keep_visible: false,
                expect_open: false,
            },
        ] {
            let mut model = TranscriptModel::default();
            start_tool(&mut model, "a", "read_file");
            start_tool(&mut model, "b", "grep");
            let mut current_entries = model.entries().to_vec();
            let first = current_entries[0].id();
            set_entry_collapsed(&mut current_entries, first, case.member_collapsed);
            let previous = scan_activity(&current_entries[..1]);
            let current = scan_activity(&current_entries);
            let keep_visible = if case.keep_visible {
                HashSet::from([first])
            } else {
                HashSet::new()
            };
            let mut state = ActivityState::default();
            state.reconcile(&previous, &current, &current_entries, &keep_visible);
            assert_eq!(
                state.expanded(group_run(&current, 0).group_id),
                case.expect_open,
                "{}",
                case.label
            );
            match &current_entries[0] {
                TranscriptEntry::Tool { collapsed, .. } => {
                    assert_eq!(*collapsed, case.member_collapsed, "{}", case.label)
                }
                other => panic!("{}: {other:?}", case.label),
            }
        }
    }

    #[test]
    fn activity_reconcile_append_and_closed_group_stay_put() {
        let mut model = TranscriptModel::default();
        start_tool(&mut model, "a", "read_file");
        start_tool(&mut model, "b", "grep");
        start_tool(&mut model, "c", "list_dir");
        let current_entries = model.entries().to_vec();
        let previous = scan_activity(&current_entries[..2]);
        let current = scan_activity(&current_entries);
        let group_id = group_run(&current, 0).group_id;

        let mut open = ActivityState::default();
        open.set_expanded(group_id, true);
        open.reconcile(&previous, &current, &current_entries, &HashSet::new());
        assert!(open.expanded(group_id));

        let mut closed = ActivityState::default();
        let mut hidden = current_entries.clone();
        let hidden_id = hidden[0].id();
        set_entry_collapsed(&mut hidden, hidden_id, false);
        let previous = scan_activity(&hidden[..2]);
        let current = scan_activity(&hidden);
        closed.set_expanded(group_id, false);
        closed.reconcile(&previous, &current, &hidden, &HashSet::new());
        assert!(!closed.expanded(group_id));
        match &hidden[0] {
            TranscriptEntry::Tool {
                collapsed: false, ..
            } => {}
            other => panic!("{other:?}"),
        }

        let same = scan_activity(&hidden[..2]);
        closed.reconcile(&same, &same, &hidden[..2], &HashSet::new());
        assert!(!closed.expanded(group_id));
    }

    #[test]
    fn activity_reconcile_merge_table() {
        struct Case {
            left_open: bool,
            right_open: bool,
            thought_visible: bool,
            expect_open: bool,
        }
        for case in [
            Case {
                left_open: false,
                right_open: false,
                thought_visible: false,
                expect_open: false,
            },
            Case {
                left_open: true,
                right_open: false,
                thought_visible: false,
                expect_open: true,
            },
            Case {
                left_open: false,
                right_open: true,
                thought_visible: false,
                expect_open: true,
            },
            Case {
                left_open: false,
                right_open: false,
                thought_visible: true,
                expect_open: false,
            },
        ] {
            let mut model = TranscriptModel::default();
            start_tool(&mut model, "a", "read_file");
            start_tool(&mut model, "b", "read_file");
            start_thought(&mut model, "join");
            start_tool(&mut model, "c", "grep");
            start_tool(&mut model, "d", "list_dir");
            let mut live_entries = model.entries().to_vec();
            set_thought_live(&mut live_entries, true);
            let previous = scan_activity(&live_entries);
            assert_eq!(previous.len(), 3);

            let mut current_entries = live_entries.clone();
            set_thought_live(&mut current_entries, false);
            let thought_id = current_entries[2].id();
            if case.thought_visible {
                set_entry_collapsed(&mut current_entries, thought_id, false);
            }
            let current = scan_activity(&current_entries);
            assert_eq!(current.len(), 1);
            let new_id = group_run(&current, 0).group_id;
            let left_id = group_run(&previous, 0).group_id;
            let right_id = group_run(&previous, 2).group_id;

            let mut state = ActivityState::default();
            state.set_expanded(left_id, case.left_open);
            state.set_expanded(right_id, case.right_open);
            let keep_visible = if case.thought_visible {
                HashSet::from([thought_id])
            } else {
                HashSet::new()
            };
            let map = state.reconcile(&previous, &current, &current_entries, &keep_visible);
            assert_eq!(
                state.expanded(new_id),
                case.expect_open,
                "left={} right={} thought={}",
                case.left_open,
                case.right_open,
                case.thought_visible
            );
            assert_eq!(
                map.get(&InteractionTarget::GroupHeader(left_id)),
                Some(&InteractionTarget::GroupHeader(new_id))
            );
            assert_eq!(
                map.get(&InteractionTarget::GroupHeader(right_id)),
                Some(&InteractionTarget::GroupHeader(new_id))
            );
            assert!(map
                .keys()
                .all(|key| matches!(key, InteractionTarget::GroupHeader(_))));
            if case.thought_visible {
                match &current_entries[2] {
                    TranscriptEntry::Thought {
                        collapsed: false, ..
                    } => {}
                    other => panic!("{other:?}"),
                }
            }
        }
    }

    #[test]
    fn activity_reconcile_delete_split_degrade_and_clear() {
        let mut model = TranscriptModel::default();
        start_tool(&mut model, "a", "read_file");
        start_tool(&mut model, "b", "grep");
        start_tool(&mut model, "c", "list_dir");
        let previous_entries = model.entries().to_vec();
        let previous = scan_activity(&previous_entries);
        let old_id = group_run(&previous, 0).group_id;
        let mut state = ActivityState::default();
        state.set_expanded(old_id, true);

        let mut deleted = previous_entries.clone();
        deleted.remove(0);
        let current = scan_activity(&deleted);
        let new_id = group_run(&current, 0).group_id;
        let map = state.reconcile(&previous, &current, &deleted, &HashSet::new());
        assert_ne!(old_id, new_id);
        assert!(state.expanded(new_id));
        assert!(!state.expanded(old_id));
        assert_eq!(
            map.get(&InteractionTarget::GroupHeader(old_id)),
            Some(&InteractionTarget::GroupHeader(new_id))
        );

        let mut split_model = TranscriptModel::default();
        start_tool(&mut split_model, "a", "read_file");
        start_tool(&mut split_model, "b", "grep");
        start_tool(&mut split_model, "x", "bash");
        start_tool(&mut split_model, "c", "list_dir");
        start_tool(&mut split_model, "d", "read_file");
        let split_entries = split_model.entries().to_vec();
        let mut merged = split_entries.clone();
        merged.remove(2);
        let previous = scan_activity(&merged);
        let current = scan_activity(&split_entries);
        let old_id = group_run(&previous, 0).group_id;
        let left_id = group_run(&current, 0).group_id;
        let right_id = group_run(&current, 2).group_id;
        let mut state = ActivityState::default();
        state.set_expanded(old_id, true);
        let map = state.reconcile(&previous, &current, &split_entries, &HashSet::new());
        assert!(state.expanded(left_id));
        assert!(state.expanded(right_id));
        assert_eq!(
            map.get(&InteractionTarget::GroupHeader(old_id)),
            Some(&InteractionTarget::GroupHeader(left_id))
        );

        let mut degrade_model = TranscriptModel::default();
        start_tool(&mut degrade_model, "a", "read_file");
        start_tool(&mut degrade_model, "b", "grep");
        let degrade_entries = degrade_model.entries().to_vec();
        let previous = scan_activity(&degrade_entries);
        let old_id = group_run(&previous, 0).group_id;
        let remaining = degrade_entries[0].id();
        let mut state = ActivityState::default();
        state.set_expanded(old_id, true);
        let current_entries = vec![degrade_entries[0].clone()];
        let current = scan_activity(&current_entries);
        assert_eq!(current, vec![ActivityUnit::Single(0)]);
        let map = state.reconcile(&previous, &current, &current_entries, &HashSet::new());
        assert!(!state.expanded(old_id));
        assert_eq!(
            map.get(&InteractionTarget::GroupHeader(old_id)),
            Some(&InteractionTarget::Member(remaining))
        );

        let mut state = ActivityState::default();
        state.set_expanded(old_id, true);
        let before = state.revision();
        state.clear();
        assert!(state.revision() > before);
        assert!(!state.expanded(old_id));
        let mut replay = TranscriptModel::default();
        start_tool(&mut replay, "a", "read_file");
        start_tool(&mut replay, "b", "grep");
        let replay_entries = replay.entries().to_vec();
        let current = scan_activity(&replay_entries);
        let replay_id = group_run(&current, 0).group_id;
        state.reconcile(&[], &current, &replay_entries, &HashSet::new());
        assert!(!state.expanded(replay_id));
    }
}
