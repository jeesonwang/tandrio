use super::*;
use crate::tui::rail::activity::RailFilter;
use crate::ui::{RailTaskLoadState, RailTaskSnapshot};

fn agents(count: usize, active: usize) -> Vec<AgentSnapshot> {
    (0..count)
        .map(|i| {
            let mut row = running_agent(&format!("Worker {i}"));
            row.canonical_path = format!("/root/worker-{i:02}");
            row.session_id = format!("worker-{i}");
            if i >= active {
                row.status = AgentStatus::Completed;
            }
            row
        })
        .collect()
}

fn bind_unknown(v: &mut TuiView) {
    v.bind_rail_tasks("root", 4);
}

#[test]
fn rail_compact_total_filter_and_terminal_history() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_subagents(&agents(3, 1));
    v.draw().unwrap();
    assert!(buffer_has(&v, "Subagents 3"));
    assert!(buffer_has(&v, "Worker 0"));
    assert!(!buffer_has(&v, "Worker 1"));
    assert!(buffer_has(&v, "See all"));
    assert!(buffer_has(&v, "1 running"));
    assert!(!buffer_row(&v, find_row(&v, "Worker 0").unwrap()).contains("running"));
    v.rail_subagent_group.toggle_filter(true);
    v.draw().unwrap();
    assert!(buffer_has(&v, "✓ Worker 1"));
    assert!(buffer_has(&v, "See less"));
    v.set_subagents(&agents(3, 0));
    v.draw().unwrap();
    assert!(buffer_has(&v, "✓ Worker 0"));
    v.rail_subagent_group.toggle_filter(false);
    v.draw().unwrap();
    assert!(!rail_is_open(&v));
    assert!(!buffer_has(&v, "/subagents"));
    assert!(!buffer_has(&v, "Worker 0"));
    assert!(v.geometry.rail_lists.is_empty());
    v.set_subagents(&[]);
    v.draw().unwrap();
    assert!(!rail_is_open(&v));
}

#[test]
fn rail_compact_pending_and_running_icons_are_distinct() {
    let mut v = TuiView::headless_for_test(80, 24);
    let mut rows = agents(2, 2);
    rows[0].status = AgentStatus::PendingInit;
    v.set_subagents(&rows);
    v.draw().unwrap();
    assert!(buffer_has(&v, "◌ Worker 0"));
    assert_eq!(v.rail_running_cells.len(), 1);
    let cell = v.rail_running_cells[0];
    assert_ne!(v.test_backend().buffer()[(cell.x, cell.y)].symbol(), "◌");
}

#[test]
fn rail_compact_long_groups_keep_every_logical_row_and_controls() {
    let mut v = TuiView::headless_for_test(120, 24);
    v.set_subagents(&agents(23, 1));
    v.rail_subagent_group.filter = RailFilter::All;
    v.set_running_tasks(
        &(0..32)
            .map(|i| tools::RunningTaskSnapshot {
                id: format!("task-{i:02}"),
                command: format!("command {i}"),
                started_at_ms: 0,
            })
            .collect::<Vec<_>>(),
    );
    v.draw().unwrap();
    assert!(buffer_has(&v, "Subagents 23"));
    assert!(buffer_has(&v, "Background Tasks"));
    assert_eq!(v.geometry.rail_lists.len(), 2);
    let non_row_controls = v
        .geometry
        .rail_controls
        .iter()
        .filter(|(c, _)| !matches!(c, RailControl::OpenSubagent(_)))
        .count();
    assert_eq!(non_row_controls, 4);
    assert!(v
        .geometry
        .rail_controls
        .iter()
        .any(|(c, _)| matches!(c, RailControl::OpenSubagent(_))));
    for (_, rect) in &v.geometry.rail_controls {
        assert!(v.geometry.rail_area.contains(Position::new(rect.x, rect.y)));
        assert!(rect.bottom() <= v.geometry.rail_area.bottom());
    }
    let frame = v.plan_rail_at(v.geometry.rail_area.height);
    let groups = frame.activity_groups().collect::<Vec<_>>();
    assert_eq!(groups[0].rows.len(), 23);
    assert_eq!(groups[1].rows.len(), 32);
    assert!(groups.iter().all(|g| g.visible.len() < g.rows.len()));
    v.rail_subagent_group.scroll = usize::MAX;
    v.draw().unwrap();
    assert!(buffer_has(&v, "Worker 22"));
    assert!(v.rail_subagent_group.scroll < 23);
}

#[test]
fn rail_compact_loading_error_demand_and_unknown_total() {
    let mut v = TuiView::headless_for_test(80, 24);
    bind_unknown(&mut v);
    assert!(!v.rail_task_metadata_demand());
    v.draw().unwrap();
    assert!(buffer_has(&v, "Loading"));
    assert!(!buffer_has(&v, "Background Tasks 0"));
    assert!(v.rail_task_metadata_demand());
    v.set_rail_task_snapshot(&RailTaskSnapshot {
        session_id: "root".into(),
        binding_generation: 4,
        refresh_version: 1,
        state: RailTaskLoadState::Failed,
        records: None,
    });
    v.draw().unwrap();
    assert!(buffer_has(&v, "Tasks unavailable"));
    assert!(v.rail_task_metadata_demand());
    v.rail_task_group.toggle_expanded(true);
    v.draw().unwrap();
    assert!(!v.rail_task_metadata_demand());
    v.rail_task_group.toggle_filter(false);
    assert!(v.take_rail_task_refresh_request());
    assert!(!v.take_rail_task_refresh_request());
    v.draw().unwrap();
    assert!(v.rail_task_metadata_demand());
    v.overlays.help = Some(crate::tui::overlays::help::HelpState {
        session_id: "root".into(),
    });
    v.draw().unwrap();
    assert!(!v.rail_task_metadata_demand());
    assert!(v.rail_running_cells.is_empty());
}

#[test]
fn rail_compact_dimensions_unicode_and_tiny() {
    for width in [76, 77, 78, 80, 120] {
        for height in [4, 8, 16, 24, 40] {
            let mut v = TuiView::headless_for_test(width, height);
            let mut rows = agents(23, 1);
            rows[0].task_line = Some("界👨‍👩‍👧‍👦\t\u{1b}[31m very long label very long label".into());
            rows[1].task_line = Some(" \nignored".into());
            rows[1].task_name.clear();
            v.set_subagents(&rows);
            v.rail_subagent_group.filter = RailFilter::All;
            bind_unknown(&mut v);
            v.draw().unwrap();
            let rail = v.geometry.rail_area;
            if rail.width > 0 {
                assert_eq!(rail.width, 30, "{width}x{height}");
                assert!(
                    v.geometry.input_area.width >= 44,
                    "left stack includes the transcript outline cell"
                );
                assert_eq!(rail.intersection(v.geometry.input_area).area(), 0);
                assert_eq!(rail.intersection(v.geometry.footer_area).area(), 0);
                assert!(rail.bottom() <= height);
                for (_, rect) in &v.geometry.rail_controls {
                    assert!(rect.right() < rail.right());
                    assert!(rect.bottom() <= rail.bottom());
                }
                for y in rail.y..rail.bottom() {
                    let mut row = String::new();
                    let mut x = rail.x + 2;
                    while x < rail.right() - 1 {
                        let symbol = v.test_backend().buffer()[(x, y)].symbol();
                        row.push_str(symbol);
                        x += UnicodeWidthStr::width(symbol).max(1) as u16;
                    }
                    assert!(UnicodeWidthStr::width(row.as_str()) <= 27);
                    assert!(!row.contains('\u{1b}'));
                    assert!(!row.contains('\t'));
                }
            } else {
                assert!(!v.rail_task_metadata_demand());
            }
            if width < 78 || height == 4 {
                assert_eq!(rail.width, 0);
            }
        }
    }
}

#[test]
fn rail_compact_animation_only_for_visible_running_cells() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_subagents(&agents(1, 1));
    v.draw().unwrap();
    let draws = v.draw_count;
    let now = v.last_animation_frame + TOOL_ANIMATION_INTERVAL;
    v.tick(now);
    assert_eq!(v.draw_count, draws + 1);
    let generation = v.geometry.rail_generation;
    v.tick(now + TOOL_ANIMATION_INTERVAL);
    assert_eq!(
        v.geometry.rail_generation, generation,
        "icon-only frames preserve controls"
    );
    v.rail_subagent_group.toggle_expanded(true);
    v.draw().unwrap();
    let draws = v.draw_count;
    v.tick(now + Duration::from_secs(2));
    assert_eq!(v.draw_count, draws);
    assert!(v.rail_running_cells.is_empty());
    v.rail_subagent_group.toggle_expanded(true);
    v.draw().unwrap();
    assert_eq!(v.rail_running_cells.len(), 1);
    resize_view(&mut v, 76, 24);
    v.draw().unwrap();
    assert!(v.rail_running_cells.is_empty());
}

#[test]
fn rail_compact_ready_tasks_total_lifecycle_and_independent_groups() {
    let tasks = TaskRegistry::new();
    tasks.insert(registry_task(
        "cargo test",
        Arc::new(Mutex::new(String::new())),
        TaskStatus::Running,
    ));
    tasks.insert(registry_task(
        "cargo fmt",
        Arc::new(Mutex::new(String::new())),
        TaskStatus::Exited(0),
    ));
    tasks.insert(registry_task(
        "cargo check",
        Arc::new(Mutex::new(String::new())),
        TaskStatus::Exited(1),
    ));
    let mut records = tasks.record_snapshots();
    let mut v = TuiView::headless_for_test(80, 24);
    bind_unknown(&mut v);
    v.set_subagents(&agents(3, 1));
    v.set_rail_task_snapshot(&RailTaskSnapshot {
        session_id: "root".into(),
        binding_generation: 4,
        refresh_version: 1,
        state: RailTaskLoadState::Ready,
        records: Some(records.clone()),
    });
    v.draw().unwrap();
    assert!(buffer_has(&v, "Background Tasks 3"));
    assert!(buffer_has(&v, "cargo test"));
    assert!(!buffer_has(&v, "cargo fmt"));
    assert!(!buffer_has(&v, "Run cargo"));
    assert!(!buffer_has(&v, "Running 1"));
    v.rail_task_group.toggle_filter(true);
    v.draw().unwrap();
    assert!(buffer_has(&v, "✓ cargo fmt"));
    assert!(buffer_has(&v, "! cargo check"));
    assert_eq!(v.rail_subagent_group.filter, RailFilter::Active);
    for record in &mut records {
        record.phase = tools::TaskPhase::Terminal;
        record.termination = Some(tools::TerminationReason::Exited(0));
    }
    v.set_rail_task_snapshot(&RailTaskSnapshot {
        session_id: "root".into(),
        binding_generation: 4,
        refresh_version: 2,
        state: RailTaskLoadState::Ready,
        records: Some(records),
    });
    v.draw().unwrap();
    assert!(buffer_has(&v, "✓ cargo test"));
    v.rail_task_group.toggle_filter(false);
    v.draw().unwrap();
    assert!(buffer_has(&v, "Background Tasks 3"));
    assert!(!buffer_has(&v, "cargo test"));
    assert!(!v.rail_task_metadata_demand());
}

#[test]
fn rail_compact_scrolled_off_running_icon_does_not_animate() {
    let mut v = TuiView::headless_for_test(80, 16);
    v.set_subagents(&agents(23, 1));
    v.rail_subagent_group.filter = RailFilter::All;
    v.rail_subagent_group.scroll = usize::MAX;
    v.draw().unwrap();
    assert!(buffer_has(&v, "Worker 22"));
    assert!(v.rail_running_cells.is_empty());
    let draws = v.draw_count;
    v.tick(v.last_animation_frame + Duration::from_secs(2));
    assert_eq!(v.draw_count, draws);
}

#[test]
fn rail_compact_failed_frame_retains_geometry_and_revokes_demand() {
    let mut v = TuiView::headless_for_test(80, 24);
    bind_unknown(&mut v);
    v.draw().unwrap();
    let area = v.geometry.rail_area;
    let controls = v.geometry.rail_controls.clone();
    let lists = v.geometry.rail_lists.clone();
    let generation = v.geometry.rail_generation;
    v.rail_press = true;
    match &mut v.terminal {
        TuiTerminal::Test(_, fail_next_draw) => *fail_next_draw = true,
        _ => unreachable!(),
    }
    assert!(v.draw().is_err());
    assert_eq!(v.geometry.rail_area, area);
    assert_eq!(v.geometry.rail_controls, controls);
    assert_eq!(v.geometry.rail_lists, lists);
    assert_eq!(v.geometry.rail_generation, generation);
    assert!(!v.rail_frame_valid);
    assert!(!v.rail_task_metadata_demand());
    assert!(
        v.rail_press,
        "failed paint cannot leak the captured gesture"
    );
    v.draw().unwrap();
    assert!(v.rail_frame_valid);
    assert!(v.rail_task_metadata_demand());
}

#[test]
fn rail_compact_terminal_group_manual_expansion_keeps_history_entry_point() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_subagents(&agents(3, 0));
    v.draw().unwrap();
    assert!(!rail_is_open(&v));
    assert!(!buffer_has(&v, "/subagents"));
    assert!(!buffer_has(&v, "See all"));
    v.rail_subagent_group.toggle_expanded(false);
    v.draw().unwrap();
    assert!(buffer_has(&v, "No active subagents"));
    assert!(buffer_has(&v, "See all"));
    v.rail_subagent_group.toggle_filter(false);
    v.draw().unwrap();
    assert!(buffer_has(&v, "✓ Worker 2"));
    assert!(buffer_has(&v, "See less"));
}

#[test]
fn rail_compact_stale_cache_keeps_new_activity_visible_and_retry_demanded() {
    use crate::session_ui::{RailTaskReceipt, RailTaskRefresh};
    for terminal_cache in [false, true] {
        let registry = TaskRegistry::new();
        if terminal_cache {
            registry.insert(registry_task(
                "old finished command",
                Arc::new(Mutex::new(String::new())),
                TaskStatus::Exited(0),
            ));
        }
        let records = registry.record_snapshots();
        let mut refresh = RailTaskRefresh::default();
        let binding_generation = refresh.bind("root");
        let ready = refresh
            .accept(RailTaskReceipt {
                session_id: "root".into(),
                binding_generation,
                refresh_version: 0,
                result: Ok(records.clone()),
            })
            .unwrap();
        let mut v = TuiView::headless_for_test(80, 24);
        v.bind_rail_tasks("root", binding_generation);
        v.set_rail_task_snapshot(&ready);
        v.draw().unwrap();
        assert!(!v.rail_task_metadata_demand());
        let running = [tools::RunningTaskSnapshot {
            id: "new-task".into(),
            command: "new active command".into(),
            started_at_ms: 0,
        }];
        refresh.observe_running(&running);
        v.set_running_tasks(&running);
        v.set_rail_task_snapshot(&RailTaskSnapshot {
            session_id: "root".into(),
            binding_generation,
            refresh_version: 1,
            state: RailTaskLoadState::Loading,
            records: Some(records),
        });
        v.draw().unwrap();
        assert!(buffer_has(&v, "new active command"));
        assert!(buffer_has(&v, "Loading"));
        assert!(v.rail_task_metadata_demand());
        assert_eq!(
            v.plan_rail_at(24).activity_groups().last().unwrap().total,
            None,
            "cached count is not a current authoritative total"
        );
        refresh.set_demand(v.rail_task_metadata_demand());
        let failed_at = Instant::now();
        let failed = refresh
            .accept(RailTaskReceipt {
                session_id: "root".into(),
                binding_generation,
                refresh_version: 1,
                result: Err("metadata unavailable".into()),
            })
            .unwrap();
        v.set_rail_task_snapshot(&failed);
        v.draw().unwrap();
        assert!(buffer_has(&v, "new active command"));
        assert!(buffer_has(&v, "Tasks unavailable"));
        assert!(v.rail_task_metadata_demand());
        refresh.set_demand(v.rail_task_metadata_demand());
        let deadline = refresh
            .retry_deadline()
            .expect("visible activity permits a deadline-gated retry");
        assert!(deadline >= failed_at + Duration::from_secs(1));
        assert!(
            deadline > Instant::now(),
            "a failed query must not immediately retry"
        );
        v.rail_task_group.toggle_filter(true);
        v.draw().unwrap();
        assert_eq!(v.rail_task_group.filter, RailFilter::All);
        v.rail_task_group.toggle_expanded(true);
        v.set_rail_task_snapshot(&failed);
        v.draw().unwrap();
        assert_eq!(v.rail_task_group.filter, RailFilter::All);
        assert!(
            !v.rail_task_metadata_demand(),
            "refresh cannot override explicit collapse"
        );
        refresh.set_demand(v.rail_task_metadata_demand());
        assert!(refresh.retry_deadline().is_none());
    }
}

#[test]
fn rail_compact_refresh_failure_remains_visible_while_history_is_scrolled() {
    let registry = TaskRegistry::new();
    for index in 0..32 {
        registry.insert(registry_task(
            &format!("cached command {index:02}"),
            Arc::new(Mutex::new(String::new())),
            TaskStatus::Exited(0),
        ));
    }
    let records = registry.record_snapshots();
    let mut v = TuiView::headless_for_test(80, 16);
    bind_unknown(&mut v);
    v.set_rail_task_snapshot(&RailTaskSnapshot {
        session_id: "root".into(),
        binding_generation: 4,
        refresh_version: 1,
        state: RailTaskLoadState::Ready,
        records: Some(records.clone()),
    });
    v.rail_task_group.filter = RailFilter::All;
    v.rail_task_group.scroll = 8;
    v.draw().unwrap();
    let scroll = v.rail_task_group.scroll;
    assert_eq!(scroll, 8);
    for (version, state, status) in [
        (2, RailTaskLoadState::Loading, "Loading"),
        (3, RailTaskLoadState::Failed, "Tasks unavailable"),
    ] {
        v.set_rail_task_snapshot(&RailTaskSnapshot {
            session_id: "root".into(),
            binding_generation: 4,
            refresh_version: version,
            state,
            records: Some(records.clone()),
        });
        v.draw().unwrap();
        assert!(
            buffer_has(&v, status),
            "refresh status must not scroll out of view"
        );
        assert_eq!(v.rail_task_group.scroll, scroll);
        assert_eq!(v.rail_task_group.filter, RailFilter::All);
        assert!(buffer_has(&v, "cached command"));
        assert!(v.rail_task_metadata_demand());
        let plan = v.plan_rail_at(v.geometry.rail_area.height);
        assert_eq!(plan.activity_groups().next().unwrap().rows.len(), 32);
        assert_eq!(plan.activity_groups().next().unwrap().total, None);
    }
}

#[test]
fn rail_compact_failed_draw_preparation_preserves_todo_wheel_ownership() {
    let mut v = TuiView::headless_for_test(80, 24);
    fill_users(&mut v, 50);
    show_todos(
        &mut v,
        (0..32).map(|i| todo(&format!("todo {i}"))).collect(),
    );
    v.todo_scroll_manual = true;
    v.todo_scroll = 8;
    v.draw().unwrap();
    let todo_area = v.geometry.todo_list_area;
    assert!(todo_area.height > 2);
    assert!(v
        .geometry
        .rail_area
        .contains(Position::new(todo_area.x, todo_area.y)));
    let transcript_scroll = v.scroll;
    assert!(
        transcript_scroll > 0,
        "wheel fallback could otherwise be invisible"
    );
    let todo_scroll = v.todo_scroll;
    match &mut v.terminal {
        TuiTerminal::Test(_, fail_next_draw) => *fail_next_draw = true,
        _ => panic!("expected test terminal"),
    }
    assert!(v.draw_frame(Instant::now()).is_err());
    assert_eq!(
        v.geometry.todo_list_area, todo_area,
        "frame preparation must not erase the last successfully painted Todo hits"
    );
    assert!(!v.rail_frame_valid);
    assert!(v
        .handle_crossterm(mouse_scroll(todo_area.x + 1, todo_area.y + 1, false))
        .is_none());
    assert_eq!(
        v.scroll, transcript_scroll,
        "Todo wheel must not fall through to transcript"
    );
    assert!(v.todo_scroll < todo_scroll);
}

use crate::tui::rail::activity::RailGroupKind;
use crate::tui::rail::RailControl;

fn mouse_fixture() -> TuiView {
    let registry = TaskRegistry::new();
    for i in 0..32 {
        registry.insert(registry_task(
            &format!("fixture task {i:02}"),
            Arc::new(Mutex::new(String::new())),
            if i < 24 {
                TaskStatus::Running
            } else {
                TaskStatus::Exited(0)
            },
        ));
    }
    let mut v = TuiView::headless_for_test(100, 30);
    fill_users(&mut v, 60);
    bind_unknown(&mut v);
    v.set_subagents(&agents(12, 6));
    v.set_rail_task_snapshot(&RailTaskSnapshot {
        session_id: "root".into(),
        binding_generation: 4,
        refresh_version: 1,
        state: RailTaskLoadState::Ready,
        records: Some(registry.record_snapshots()),
    });
    v.draw().unwrap();
    v
}

fn control_position(v: &TuiView, control: RailControl) -> Position {
    let (_, rect) = v
        .geometry
        .rail_controls
        .iter()
        .find(|(c, _)| *c == control)
        .unwrap();
    Position::new(rect.x, rect.y)
}

fn click_control(v: &mut TuiView, control: RailControl) {
    let p = control_position(v, control);
    assert!(v.handle_crossterm(mouse_down(p.x, p.y)).is_none());
    assert!(v.handle_crossterm(mouse_up(p.x, p.y)).is_none());
    v.draw().unwrap();
}

#[test]
fn rail_compact_review_short_terminal_keeps_background_history_controls() {
    let registry = TaskRegistry::new();
    registry.insert(registry_task(
        "finished command",
        Arc::new(Mutex::new(String::new())),
        TaskStatus::Exited(0),
    ));
    let mut v = TuiView::headless_for_test(80, 8);
    v.set_subagents(&agents(1, 1));
    bind_unknown(&mut v);
    v.set_rail_task_snapshot(&RailTaskSnapshot {
        session_id: "root".into(),
        binding_generation: 4,
        refresh_version: 1,
        state: RailTaskLoadState::Ready,
        records: Some(registry.record_snapshots()),
    });
    v.draw().unwrap();
    let kind = RailGroupKind::BackgroundTasks;
    click_control(&mut v, RailControl::ToggleGroup(kind));
    assert!(buffer_has(&v, "Background Tasks 1"));
    click_control(&mut v, RailControl::ToggleFilter(kind));
    assert!(buffer_has(&v, "Subagents 1"));
    assert!(buffer_has(&v, "✓ finished command"));
    click_control(&mut v, RailControl::ToggleFilter(kind));
    assert!(buffer_has(&v, "Background Tasks 1"));
}

#[test]
fn rail_compact_review_short_terminal_keeps_failed_refresh_visible() {
    let registry = TaskRegistry::new();
    registry.insert(registry_task(
        "active command",
        Arc::new(Mutex::new(String::new())),
        TaskStatus::Running,
    ));
    let mut v = TuiView::headless_for_test(80, 9);
    v.set_subagents(&agents(1, 1));
    bind_unknown(&mut v);
    let mut snapshot = RailTaskSnapshot {
        session_id: "root".into(),
        binding_generation: 4,
        refresh_version: 1,
        state: RailTaskLoadState::Ready,
        records: Some(registry.record_snapshots()),
    };
    v.set_rail_task_snapshot(&snapshot);
    v.draw().unwrap();
    assert!(buffer_has(&v, "active command"));
    snapshot.refresh_version += 1;
    snapshot.state = RailTaskLoadState::Failed;
    v.set_rail_task_snapshot(&snapshot);
    v.draw().unwrap();
    assert!(buffer_has(&v, "Subagents 1"));
    assert!(buffer_has(&v, "Tasks unavailable"));
    assert!(buffer_has(&v, "active command"));
    assert!(v.rail_task_metadata_demand());
    control_position(
        &v,
        RailControl::ToggleFilter(RailGroupKind::BackgroundTasks),
    );

    v.set_subagents(&[]);
    let lone_task = v.plan_rail_at(4);
    let group = lone_task
        .activity_groups()
        .next()
        .expect("status, one item, and controls fit under Tier-2");
    assert_eq!(group.status_area.height, 1);
    assert_eq!(group.list.height, 1);
    assert_eq!(group.link.height, 1);
    v.set_running_tasks(&[]);
    snapshot.refresh_version += 1;
    snapshot.records = None;
    v.set_rail_task_snapshot(&snapshot);
    let empty_failed = v.plan_rail_at(3);
    assert!(!empty_failed.closed);
    assert_eq!(group.link.height, 1);
}

#[test]
fn rail_compact_review_todo_wheel_stays_on_uncovered_todos_during_completion() {
    for input in ["/", "@src"] {
        let mut v = TuiView::headless_for_test(100, 30);
        fill_users(&mut v, 20);
        show_todos(&mut v, (0..8).map(|i| todo(&format!("Todo {i}"))).collect());
        v.stub_mention_listing(vec!["src/main.rs".into(), "src/lib.rs".into()], false);
        type_text(&mut v, input);
        v.draw().unwrap();
        assert!(v.slash_card_open() || v.mention_card_open(), "{input}");
        let area = v.geometry.todo_list_area;
        let completion = v.geometry.card_layout.as_ref().unwrap().outer;
        assert!(area.height > 1 && area.intersection(completion).area() == 0);
        let before = v.todo_scroll;
        v.handle_crossterm(mouse_scroll(area.x + 1, area.y + 1, true));
        assert_eq!(v.todo_scroll, before + 1, "{input}");
    }
}

fn type_text(v: &mut TuiView, text: &str) {
    for ch in text.chars() {
        v.handle_crossterm(Event::Key(KeyEvent::new(
            KeyCode::Char(ch),
            KeyModifiers::NONE,
        )));
    }
}

#[test]
fn rail_compact_mouse_filters_folds_and_refresh_are_independent() {
    let mut v = mouse_fixture();
    let sub = RailGroupKind::Subagents;
    let tasks = RailGroupKind::BackgroundTasks;
    click_control(&mut v, RailControl::ToggleFilter(sub));
    assert_eq!(v.rail_subagent_group.filter, RailFilter::All);
    assert_eq!(v.rail_task_group.filter, RailFilter::Active);
    assert!(buffer_has(&v, "✓ Worker"));
    click_control(&mut v, RailControl::ToggleFilter(sub));
    assert_eq!(v.rail_subagent_group.filter, RailFilter::Active);
    assert!(!buffer_has(&v, "✓ Worker"));
    click_control(&mut v, RailControl::ToggleFilter(tasks));
    assert!(v.take_rail_task_refresh_request());
    assert_eq!(v.rail_subagent_group.filter, RailFilter::Active);
    click_control(&mut v, RailControl::ToggleGroup(tasks));
    v.set_subagents(&agents(12, 0));
    v.draw().unwrap();
    assert_eq!(v.rail_task_group.expanded_override, Some(false));
    assert_eq!(v.rail_task_group.filter, RailFilter::All);
    assert!(buffer_has(&v, "Subagents 12"));
    assert!(buffer_has(&v, "Background Tasks 32"));
    click_control(&mut v, RailControl::ToggleGroup(sub));
    assert!(buffer_has(&v, "No active subagents"));
    click_control(&mut v, RailControl::ToggleFilter(sub));
    assert!(buffer_has(&v, "✓ Worker"));
    click_control(&mut v, RailControl::ToggleGroup(sub));
    v.set_subagents(&agents(12, 3));
    v.draw().unwrap();
    assert_eq!(v.rail_subagent_group.expanded_override, Some(false));
    assert_eq!(v.rail_subagent_group.filter, RailFilter::All);
}

#[test]
fn rail_compact_mouse_cancel_events_before_and_after_redraw_never_restore_intent() {
    for redraw in [false, true] {
        for event in [
            "resize",
            "filter",
            "fold",
            "bind",
            "replace",
            "reset",
            "permission",
            "preview",
            "modal",
            "card",
            "delete",
            "completion",
            "mention",
            "failure",
        ] {
            let mut v = mouse_fixture();
            let control = RailControl::ToggleFilter(RailGroupKind::Subagents);
            let p = control_position(&v, control.clone());
            v.handle_crossterm(mouse_down(p.x, p.y));
            assert!(v.rail_control_arm.is_some(), "{event}");
            match event {
                "resize" => {
                    v.handle_crossterm(Event::Resize(102, 31));
                }
                "filter" => {
                    let _ = v.activate_rail_control(control);
                }
                "fold" => {
                    let _ = v.activate_rail_control(RailControl::ToggleGroup(
                        RailGroupKind::BackgroundTasks,
                    ));
                }
                "bind" => v.bind_rail_tasks("replacement", 5),
                "replace" => v.replace_items(&[]),
                "reset" => v.reset_for_session(),
                "permission" => v.set_permission_ask(Some(("fixture", "Allow fixture?"))),
                "preview" => v.set_permission_preview(
                    "fixture",
                    &tools::PermissionPreview::new("fixture", "Allow fixture?"),
                ),
                "modal" => {
                    v.overlay(OverlayCommand::Open(OverlayOpen::Help {
                        session_id: "root".into(),
                    }));
                }
                "card" => {
                    v.overlay(OverlayCommand::Open(OverlayOpen::Status {
                        lines: vec![(
                            crate::ui::StatusKey::Notification("fixture".into()),
                            "value".into(),
                        )],
                    }));
                }
                "delete" => {
                    v.overlay(OverlayCommand::Open(OverlayOpen::Delete));
                }
                "completion" => {
                    type_text(&mut v, "/");
                    assert!(v.slash_card_open());
                }
                "mention" => {
                    v.stub_mention_listing(vec!["fixture.rs".into()], false);
                    type_text(&mut v, "@f");
                    assert!(v.mention_card_open());
                }
                "failure" => {
                    match &mut v.terminal {
                        TuiTerminal::Test(_, fail) => *fail = true,
                        _ => unreachable!(),
                    }
                    assert!(v.draw_frame(Instant::now()).is_err());
                }
                _ => unreachable!(),
            }
            assert!(
                v.rail_control_arm.is_none(),
                "immediate cancellation: {event}"
            );
            assert!(v.rail_press, "capture survives {event}");
            let sub = v.rail_subagent_group.clone();
            let tasks = v.rail_task_group.clone();
            if redraw {
                v.draw().unwrap();
            }
            assert!(v.handle_crossterm(mouse_up(p.x, p.y)).is_none(), "{event}");
            assert_eq!(v.rail_subagent_group, sub, "{event}, redraw={redraw}");
            assert_eq!(v.rail_task_group.filter, tasks.filter, "{event}");
            assert!(!v.rail_press);
            assert!(v.selection.is_none());
            assert!(v.text_selection.is_none());
            assert!(v.permission_press.is_none());
            assert_eq!(v.copy_in_flight, 0);
            assert_eq!(v.subagent_open_request(), None);
            if !redraw {
                v.handle_crossterm(mouse_down(p.x, p.y));
                assert!(
                    v.rail_control_arm.is_none(),
                    "stale frame re-armed after {event}"
                );
            }
        }
    }
}

#[test]
fn rail_compact_mouse_drag_out_and_back_and_blank_gestures_stay_captured() {
    let mut v = mouse_fixture();
    let control = RailControl::ToggleFilter(RailGroupKind::Subagents);
    let p = control_position(&v, control);
    v.handle_crossterm(mouse_down(p.x, p.y));
    v.handle_crossterm(mouse_drag(2, 2));
    assert!(v.rail_control_arm.is_none());
    v.handle_crossterm(mouse_drag(p.x, p.y));
    v.handle_crossterm(mouse_up(p.x, p.y));
    assert_eq!(v.rail_subagent_group.filter, RailFilter::Active);
    let list = v.geometry.rail_lists[0].1;
    for start in [
        Position::new(list.x, list.y),
        Position::new(
            v.geometry.rail_area.right() - 1,
            v.geometry.rail_area.bottom() - 1,
        ),
    ] {
        v.handle_crossterm(mouse_down(start.x, start.y));
        assert!(v.rail_press);
        v.set_permission_ask(Some(("fixture", "Allow fixture?")));
        v.draw().unwrap();
        let permission = v.geometry.card_layout.as_ref().unwrap().outer;
        v.handle_crossterm(mouse_drag(permission.x + 1, permission.y + 1));
        assert!(v
            .handle_crossterm(mouse_up(permission.x + 1, permission.y + 1))
            .is_none());
        assert!(v.permission.is_some());
        assert!(v.permission_text_selection.is_none());
        assert_eq!(v.focus, Focus::Input);
        v.set_permission_ask(None);
        v.draw().unwrap();
    }
    assert!(v.text_selection.is_none());
    assert_eq!(v.copy_in_flight, 0);
}

#[test]
fn rail_compact_mouse_animation_preserves_click_but_moved_geometry_cancels() {
    let mut v = mouse_fixture();
    let c = RailControl::ToggleFilter(RailGroupKind::BackgroundTasks);
    let p = control_position(&v, c.clone());
    v.handle_crossterm(mouse_down(p.x, p.y));
    let generation = v.geometry.rail_generation;
    v.tick(v.last_animation_frame + TOOL_ANIMATION_INTERVAL);
    assert_eq!(v.geometry.rail_generation, generation);
    assert!(v.rail_control_arm.is_some());
    v.handle_crossterm(mouse_up(p.x, p.y));
    assert_eq!(v.rail_task_group.filter, RailFilter::All);
    v.draw().unwrap();
    let p = control_position(&v, c);
    v.handle_crossterm(mouse_down(p.x, p.y));
    v.set_subagents(&agents(1, 1));
    v.draw().unwrap();
    assert!(v.rail_control_arm.is_none());
    v.set_subagents(&agents(12, 6));
    v.draw().unwrap();
    v.handle_crossterm(mouse_up(p.x, p.y));
    assert_eq!(v.rail_task_group.filter, RailFilter::All);
}

#[test]
fn rail_compact_mouse_release_rechecks_owner_and_invalid_frames_cannot_arm() {
    let mut v = mouse_fixture();
    let c = RailControl::ToggleFilter(RailGroupKind::Subagents);
    let p = control_position(&v, c);
    v.handle_crossterm(mouse_down(p.x, p.y));
    // Simulate ownership changing without going through a public acquisition hook.
    v.overlays.help = Some(crate::tui::overlays::help::HelpState {
        session_id: "root".into(),
    });
    v.handle_crossterm(mouse_up(p.x, p.y));
    assert_eq!(v.rail_subagent_group.filter, RailFilter::Active);
    v.overlays.help = None;
    v.invalidate_rail_frame();
    v.handle_crossterm(mouse_down(p.x, p.y));
    assert!(v.rail_press);
    assert!(v.rail_control_arm.is_none());
    v.draw().unwrap();
    v.handle_crossterm(mouse_up(p.x, p.y));
    assert_eq!(v.rail_subagent_group.filter, RailFilter::Active);
}

#[test]
fn rail_compact_mouse_list_wheel_is_bounded_and_preserves_parent_child_and_todo() {
    let mut v = mouse_fixture();
    show_todos(
        &mut v,
        (0..20).map(|i| todo(&format!("todo {i}"))).collect(),
    );
    v.draw().unwrap();
    click_control(
        &mut v,
        RailControl::ToggleFilter(RailGroupKind::BackgroundTasks),
    );
    assert_eq!(v.rail_task_group.filter, RailFilter::All);
    let parent = (
        v.scroll,
        v.follow,
        v.anchor,
        v.todo_scroll,
        v.todo_scroll_manual,
    );
    let list = v
        .geometry
        .rail_lists
        .iter()
        .find(|(k, _)| *k == RailGroupKind::BackgroundTasks)
        .unwrap()
        .1;
    for _ in 0..40 {
        v.handle_crossterm(mouse_scroll(list.x, list.y, true));
        v.draw().unwrap();
    }
    assert!(buffer_has(&v, "fixture task 31"));
    assert!(v.rail_task_group.scroll > 0);
    assert_eq!(
        (
            v.scroll,
            v.follow,
            v.anchor,
            v.todo_scroll,
            v.todo_scroll_manual
        ),
        parent
    );
    v.apply_event(&child_prompt("worker-0"));
    v.apply_event(&child_text("worker-0", &"child line\n".repeat(80)));
    v.subagent_open_request = Some("/root/worker-00".into());
    v.draw().unwrap();
    assert!(!v.subagent_view_stack.is_empty());
    let child_follow = v.child_is_following();
    v.handle_crossterm(mouse_scroll(list.x, list.y, false));
    assert_eq!(v.child_is_following(), child_follow);
    assert_eq!(
        (
            v.scroll,
            v.follow,
            v.anchor,
            v.todo_scroll,
            v.todo_scroll_manual
        ),
        parent
    );
    let scroll = v.rail_task_group.scroll;
    let title = control_position(&v, RailControl::ToggleGroup(RailGroupKind::BackgroundTasks));
    v.handle_crossterm(mouse_scroll(title.x, title.y, false));
    assert_eq!(v.rail_task_group.scroll, scroll);
    assert!(
        !v.child_is_following(),
        "heading uses existing body dispatch"
    );
}

#[test]
fn rail_compact_mouse_wheel_overlay_ownership_and_restoration() {
    for owner in [
        "permission",
        "modal",
        "card",
        "completion",
        "mention",
        "delete",
    ] {
        let mut v = mouse_fixture();
        let list = v
            .geometry
            .rail_lists
            .iter()
            .find(|(k, _)| *k == RailGroupKind::BackgroundTasks)
            .unwrap()
            .1;
        let before = v.rail_task_group.scroll;
        match owner {
            "permission" => v.set_permission_ask(Some(("fixture", &"line\n".repeat(80)))),
            "modal" => {
                v.overlay(OverlayCommand::Open(OverlayOpen::Help {
                    session_id: "root".into(),
                }));
            }
            "card" => {
                v.overlay(OverlayCommand::Open(OverlayOpen::Status {
                    lines: (0..80)
                        .map(|i| {
                            (
                                crate::ui::StatusKey::Notification(format!("line {i}")),
                                "value".into(),
                            )
                        })
                        .collect(),
                }));
            }
            "completion" => {
                type_text(&mut v, "/");
                assert!(v.slash_card_open());
            }
            "mention" => {
                v.stub_mention_listing((0..30).map(|i| format!("fixture-{i}.rs")).collect(), false);
                type_text(&mut v, "@f");
                assert!(v.mention_card_open());
            }
            "delete" => {
                v.overlay(OverlayCommand::Open(OverlayOpen::Delete));
            }
            _ => unreachable!(),
        }
        v.handle_crossterm(mouse_scroll(list.x, list.y, true));
        assert_eq!(
            v.rail_task_group.scroll, before,
            "owner before its first frame: {owner}"
        );
        v.draw().unwrap();
        // Scrolling over the old rail location cannot change the foreground selection.
        let selected = v.overlays.modal_list.selected;
        let slash_before = v.input.slash_index();
        v.handle_crossterm(mouse_scroll(list.x, list.y, true));
        assert_eq!(v.rail_task_group.scroll, before, "{owner}");
        match owner {
            "permission" => {
                assert!(!v.permission.as_ref().unwrap().expanded);
                let card = v.geometry.card_layout.as_ref().unwrap().body;
                v.handle_crossterm(mouse_scroll(card.x, card.y, true));
                assert!(v.permission.as_ref().unwrap().expanded);
            }
            "modal" => assert_eq!(v.overlays.modal_list.selected, selected),
            "completion" => assert_eq!(v.input.slash_index(), slash_before),
            "mention" => assert_eq!(v.input.mention_index(30), 0),
            _ => {}
        }
        v.set_permission_ask(None);
        v.overlay(OverlayCommand::CloseAll);
        v.clear_input();
        v.draw().unwrap();
        let list = v
            .geometry
            .rail_lists
            .iter()
            .find(|(k, _)| *k == RailGroupKind::BackgroundTasks)
            .unwrap()
            .1;
        v.handle_crossterm(mouse_scroll(list.x, list.y, true));
        assert!(v.rail_task_group.scroll > before, "restored after {owner}");
    }
}

#[test]
fn rail_compact_mouse_status_heading_and_link_are_not_item_viewports() {
    let mut v = mouse_fixture();
    let mut snapshot = v.rail_task_snapshot.clone().unwrap();
    snapshot.refresh_version += 1;
    snapshot.state = RailTaskLoadState::Failed;
    v.set_rail_task_snapshot(&snapshot);
    v.draw().unwrap();
    let status_y = find_row(&v, "Tasks unavailable").unwrap();
    let title = control_position(&v, RailControl::ToggleGroup(RailGroupKind::BackgroundTasks));
    let link = control_position(
        &v,
        RailControl::ToggleFilter(RailGroupKind::BackgroundTasks),
    );
    for p in [Position::new(title.x, status_y), title, link] {
        let scroll = v.rail_task_group.scroll;
        v.handle_crossterm(mouse_scroll(p.x, p.y, true));
        assert_eq!(v.rail_task_group.scroll, scroll);
    }
    let list = v
        .geometry
        .rail_lists
        .iter()
        .find(|(k, _)| *k == RailGroupKind::BackgroundTasks)
        .unwrap()
        .1;
    v.handle_crossterm(mouse_scroll(list.x, list.y, true));
    assert!(v.rail_task_group.scroll > 0);
}

#[test]
fn rail_compact_mouse_queue_owns_wheel_and_acquisition_cancels_until_release() {
    let mut v = mouse_fixture();
    seed_queued_n(&mut v, 12);
    v.draw().unwrap();
    let c = RailControl::ToggleFilter(RailGroupKind::Subagents);
    let p = control_position(&v, c);
    v.handle_crossterm(mouse_down(p.x, p.y));
    focus_queue(&mut v);
    assert!(v.rail_control_arm.is_none());
    v.draw().unwrap();
    v.overlays.queue.as_mut().unwrap().selected = 0;
    let list = v
        .geometry
        .rail_lists
        .iter()
        .find(|(k, _)| *k == RailGroupKind::BackgroundTasks)
        .unwrap()
        .1;
    v.handle_crossterm(mouse_scroll(list.x, list.y, true));
    assert_eq!(v.overlays.queue.as_ref().unwrap().selected, 0);
    assert_eq!(v.rail_task_group.scroll, 0);
    v.overlays.unfocus_queue();
    v.draw().unwrap();
    assert!(v.rail_press);
    assert_eq!(v.rail_subagent_group.filter, RailFilter::Active);
    let list = v
        .geometry
        .rail_lists
        .iter()
        .find(|(k, _)| *k == RailGroupKind::BackgroundTasks)
        .unwrap()
        .1;
    v.handle_crossterm(mouse_scroll(list.x, list.y, true));
    assert!(v.rail_press, "the queue-owned release is still captured");
    v.handle_crossterm(mouse_up(p.x, p.y));
    assert!(v.rail_task_group.scroll > 0);
}

#[test]
fn rail_compact_mouse_other_control_release_and_closed_overlay_do_not_activate() {
    let mut v = mouse_fixture();
    let c = RailControl::ToggleFilter(RailGroupKind::Subagents);
    let p = control_position(&v, c);
    let other = control_position(&v, RailControl::ToggleGroup(RailGroupKind::Subagents));
    v.handle_crossterm(mouse_down(p.x, p.y));
    v.handle_crossterm(mouse_up(other.x, other.y));
    assert_eq!(v.rail_subagent_group.filter, RailFilter::Active);
    assert_eq!(v.rail_subagent_group.expanded_override, None);
    v.handle_crossterm(mouse_down(p.x, p.y));
    type_text(&mut v, "/");
    assert!(v.slash_card_open());
    assert!(v.rail_control_arm.is_none());
    v.clear_input();
    v.draw().unwrap();
    v.handle_crossterm(mouse_up(p.x, p.y));
    assert_eq!(v.rail_subagent_group.filter, RailFilter::Active);
    v.handle_crossterm(mouse_down(p.x, p.y));
    v.handle_crossterm(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Moved,
        column: 1,
        row: 1,
        modifiers: KeyModifiers::NONE,
    }));
    v.handle_crossterm(mouse_up(p.x, p.y));
    assert_eq!(v.rail_subagent_group.filter, RailFilter::Active);
}

#[test]
fn rail_compact_mouse_does_not_change_keyboard_submit_tab_or_ctrl_c() {
    let mut v = mouse_fixture();
    click_control(&mut v, RailControl::ToggleFilter(RailGroupKind::Subagents));
    v.set_input("local text");
    assert!(
        matches!(v.handle_crossterm(key_enter()), Some(InputEvent::Line(s)) if s == "local text")
    );
    type_text(&mut v, "/hel");
    assert!(v.slash_card_open());
    v.handle_crossterm(key_code(KeyCode::Down));
    assert!(v.handle_crossterm(key_code(KeyCode::Tab)).is_none());
    assert_eq!(v.input.buffer(), "/help ");
    assert!(matches!(
        v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Some(InputEvent::CtrlC { .. })
    ));
}

#[test]
fn rail_compact_mouse_completion_only_scrolls_over_card() {
    let mut v = mouse_fixture();
    type_text(&mut v, "/");
    assert!(v.slash_card_open());
    v.draw().unwrap();
    let card = v.geometry.card_layout.as_ref().unwrap().outer;
    let list = v
        .geometry
        .rail_lists
        .iter()
        .find(|(k, _)| *k == RailGroupKind::BackgroundTasks)
        .unwrap()
        .1;
    // Exercise the shared dispatch inside the completion card and on a committed rail list cell.
    // Completion owns the whole wheel event, not only its pointer rectangle.
    let inside_card = Position::new(card.x + 1, card.y + 1);
    let selected = v.input.selected_slash().unwrap().command().to_string();
    v.handle_crossterm(mouse_scroll(inside_card.x, inside_card.y, true));
    assert_ne!(v.input.selected_slash().unwrap().command(), selected);
    assert_eq!(v.rail_task_group.scroll, 0);
    let after_card = v.input.selected_slash().unwrap().command().to_string();
    v.handle_crossterm(mouse_scroll(list.x, list.y, true));
    assert_eq!(v.input.selected_slash().unwrap().command(), after_card);
    assert_eq!(v.rail_task_group.scroll, 0);
}

#[test]
fn rail_compact_waiting_approval_elapsed_refresh_and_click_navigation() {
    use chrono::{Duration as ChronoDuration, SecondsFormat, Utc};

    let mut v = TuiView::headless_for_test(80, 24);
    let started =
        (Utc::now() - ChronoDuration::seconds(125)).to_rfc3339_opts(SecondsFormat::Secs, true);
    let mut wait = running_agent("Inspect auth flow");
    wait.canonical_path = "/root/auth-1".into();
    wait.session_id = "sid-auth-1".into();
    wait.waiting_for_approval = true;
    wait.segment_started_at = Some(started);

    let mut interrupted = running_agent("Paused worker");
    interrupted.canonical_path = "/root/paused-2".into();
    interrupted.session_id = "sid-paused-2".into();
    interrupted.status = AgentStatus::Interrupted;

    v.set_subagents(&[wait, interrupted]);
    v.draw().unwrap();
    assert!(buffer_has(&v, "Subagents 2"));
    assert!(buffer_has(&v, "◆ Inspect auth"));
    assert!(buffer_has(&v, "2m"));
    assert!(!buffer_has(&v, "Paused worker"));
    // Static WaitingApproval row with elapsed time has no spinner, yet needs_frame() stays true.
    assert!(v.rail_running_cells.is_empty());
    assert!(v.needs_frame());

    // Clicking the subagent row requests opening that subagent transcript.
    let wait_y = find_row(&v, "◆ Inspect auth").unwrap();
    let (_, row_rect) = v
        .geometry
        .rail_controls
        .iter()
        .find(|(c, _)| matches!(c, RailControl::OpenSubagent(p) if p == "/root/auth-1"))
        .expect("clickable OpenSubagent control")
        .clone();
    assert_eq!(row_rect.y, wait_y);
    assert!(v
        .handle_crossterm(mouse_down(row_rect.x + 1, row_rect.y))
        .is_none());
    assert!(v
        .handle_crossterm(mouse_up(row_rect.x + 1, row_rect.y))
        .is_none());
    v.draw().unwrap();
    assert_eq!(v.active_subagent_path(), Some("/root/auth-1"));

    // An idle group no longer keeps a whole column or its old hit targets alive.
    v.set_subagents(&[AgentSnapshot {
        status: AgentStatus::Interrupted,
        waiting_for_approval: false,
        ..running_agent("Paused worker")
    }]);
    v.draw().unwrap();
    assert!(!v.needs_frame());
    assert!(!rail_is_open(&v));
    assert!(!v
        .geometry
        .rail_controls
        .iter()
        .any(|(c, _)| matches!(c, RailControl::OpenSubagent(_))));
}

#[test]
fn rail_compact_collision_disambiguation_and_elapsed_stay_within_27_cols() {
    use chrono::{Duration as ChronoDuration, SecondsFormat, Utc};

    let mut v = TuiView::headless_for_test(80, 24);
    let started =
        (Utc::now() - ChronoDuration::seconds(45)).to_rfc3339_opts(SecondsFormat::Secs, true);
    let mut a = running_agent("Very long identical reviewer task name");
    a.canonical_path = "/root/a1".into();
    a.session_id = "sid-a1".into();
    a.segment_started_at = Some(started.clone());

    let mut b = running_agent("Very long identical reviewer task name");
    b.canonical_path = "/root/b2".into();
    b.session_id = "sid-b2".into();
    b.segment_started_at = Some(started);

    let mut u = running_agent("Unique task");
    u.canonical_path = "/root/u3".into();
    u.session_id = "sid-u3".into();

    v.set_subagents(&[a, b, u]);
    v.draw().unwrap();
    assert!(buffer_has(&v, "(a1)"));
    assert!(buffer_has(&v, "(b2)"));
    assert!(!buffer_has(&v, "(u3)"));
    let rail = v.geometry.rail_area;
    for y in rail.y..rail.bottom() {
        let mut row = String::new();
        let mut x = rail.x + 2;
        while x < rail.right() - 1 {
            let symbol = v.test_backend().buffer()[(x, y)].symbol();
            row.push_str(symbol);
            x += UnicodeWidthStr::width(symbol).max(1) as u16;
        }
        assert!(UnicodeWidthStr::width(row.as_str()) <= 27, "row={row:?}");
    }
}

fn seven_agents() -> Vec<AgentSnapshot> {
    let mut rows = agents(7, 3);
    for (row, (name, status)) in rows.iter_mut().zip([
        ("检查请求日志", AgentStatus::Running),
        ("验证重试策略", AgentStatus::Running),
        ("检查变更范围", AgentStatus::PendingInit),
        ("运行集成测试", AgentStatus::Errored),
        ("定位调用入口", AgentStatus::Completed),
        ("复查旧版行为", AgentStatus::Interrupted),
        ("核对接口文档", AgentStatus::Shutdown),
    ]) {
        row.task_line = Some(name.into());
        row.status = status;
    }
    rows[0].segment_started_at = Some("2026-01-01T00:01:16Z".into());
    rows[1].segment_started_at = Some("2026-01-01T00:00:00Z".into());
    rows[1].waiting_for_approval = true;
    rows[4].resident = false;
    rows[4].waiting_for_approval = true;
    rows[4].segment_started_at = rows[1].segment_started_at.clone();
    rows
}

#[test]
fn rail7b1_counts_before_filter() {
    let mut v = TuiView::headless_for_test(80, 36);
    let mut rows = seven_agents();
    let mut old = rows[4].clone();
    old.status = AgentStatus::Running;
    rows.insert(0, old);
    let mut root = running_agent("root");
    root.canonical_path = "/root".into();
    rows.push(root);
    v.set_subagents(&rows);
    v.draw().unwrap();
    let kind = RailGroupKind::Subagents;
    let title = |v: &TuiView| {
        let p = control_position(v, RailControl::ToggleGroup(kind));
        buffer_row_in(v, Rect::new(p.x, p.y, 27, 1), p.y)
    };
    let hits = |v: &TuiView| {
        v.geometry
            .rail_controls
            .iter()
            .filter(|(control, _)| matches!(control, RailControl::OpenSubagent(_)))
            .count()
    };
    assert_eq!(title(&v), "Subagents 6    1 approval ▾");
    assert_eq!(hits(&v), 3);
    click_control(&mut v, RailControl::ToggleFilter(kind));
    assert_eq!(hits(&v), 7);
    assert_eq!(title(&v), "Subagents 6    1 approval ▾");
    click_control(&mut v, RailControl::ToggleGroup(kind));
    assert_eq!(title(&v), "Subagents 6    1 approval ▸");
    assert_eq!(hits(&v), 0);
    click_control(&mut v, RailControl::ToggleGroup(kind));
    click_control(&mut v, RailControl::ToggleFilter(kind));
    assert_eq!(hits(&v), 3);
    click_control(&mut v, RailControl::ToggleFilter(kind));
    v.set_subagents(&agents(7, 0));
    v.draw().unwrap();
    assert_eq!(title(&v), "Subagents 7               ▾");
    assert_eq!(hits(&v), 7);
}

fn subagent_plan(rows: &[AgentSnapshot]) -> crate::tui::rail::RailActivityGroupPlan {
    let mut v = TuiView::headless_for_test(80, 36);
    v.set_subagents(rows);
    v.rail_subagent_group.filter = RailFilter::All;
    v.plan_rail_at(36)
        .activity_groups()
        .find(|g| g.kind == RailGroupKind::Subagents)
        .cloned()
        .unwrap()
}

fn paint_group(
    plan: &crate::tui::rail::RailActivityGroupPlan,
    width: u16,
    theme: ThemePreference,
) -> Vec<Line<'static>> {
    let now = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:02:00Z")
        .unwrap()
        .timestamp_millis();
    activity_rail::paint_activity_group(plan, Rect::new(0, 0, width, 36), 0, now, theme).lines
}
#[test]
fn rail7b1_title_prioritizes_waits_and_keeps_closed_history_accessible() {
    let mut rows = seven_agents();
    let title = |rows: &[AgentSnapshot]| {
        let lines = paint_group(&subagent_plan(rows), 27, ThemePreference::Oscura);
        line_text(&lines[0])
    };
    rows[2].waiting_for_approval = true;
    assert_eq!(title(&rows), "Subagents 6   2 approvals ▾");
    rows[2].waiting_for_approval = false;
    rows[1].waiting_for_approval = false;
    assert_eq!(title(&rows), "Subagents 6     2 running ▾");
    assert_eq!(title(&rows[2..]), "Subagents 4    1 starting ▾");
    let closed = paint_group(&subagent_plan(&rows[6..]), 27, ThemePreference::Oscura);
    assert_eq!(line_text(&closed[0]), "Subagents 0               ▾");
    assert!(line_text(&closed[1]).ends_with("closed"));
}

#[test]
fn rail7b1_status_and_elapsed() {
    let mut rows = seven_agents();
    let plan = subagent_plan(&rows);
    let lines = paint_group(&plan, 27, ThemePreference::Oscura);
    assert_eq!(line_text(&lines[2]), "◆ 验证重试策略 2m  approval");
    assert_eq!(line_text(&lines[1]), "⠋ 检查请求日志          44s");
    assert_eq!(line_text(&lines[3]), "◌ 检查变更范围");
    assert_eq!(line_text(&lines[4]), "! 运行集成测试       failed");
    assert_eq!(line_text(&lines[5]), "✓ 定位调用入口");
    assert_eq!(line_text(&lines[7]), "○ 核对接口文档       closed");
    rows[1].segment_started_at = Some("2025-12-31T23:52:00Z".into());
    let elapsed = paint_group(&subagent_plan(&rows), 27, ThemePreference::Oscura);
    assert_eq!(line_text(&elapsed[2]), "◆ 验证重试策略 10m approval");
    rows[1].segment_started_at = Some("invalid".into());
    rows[1].status = AgentStatus::PendingInit;
    let lines = paint_group(&subagent_plan(&rows), 27, ThemePreference::Oscura);
    assert_eq!(line_text(&lines[2]), "◆ 验证重试策略     approval");
}

#[test]
fn rail7b1_interrupted_and_status_colors() {
    use ratatui::buffer::Buffer;
    use ratatui::widgets::Widget;
    let plan = subagent_plan(&seven_agents());
    for theme in [
        ThemePreference::Oscura,
        ThemePreference::Paper,
        ThemePreference::NeonPink,
        ThemePreference::KittyPink,
        ThemePreference::Terminal,
    ] {
        let lines = paint_group(&plan, 27, theme);
        assert_eq!(line_text(&lines[6]), "■ 复查旧版行为  interrupted");
        let mut buf = Buffer::empty(Rect::new(0, 0, 27, 8));
        for (y, line) in lines.into_iter().take(8).enumerate() {
            line.render(Rect::new(0, y as u16, 27, 1), &mut buf);
        }
        let c = theme.colors();
        let (diamond, approval) = match theme {
            ThemePreference::Oscura => ((255, 218, 69), (255, 218, 69)),
            ThemePreference::Paper => ((181, 138, 0), (128, 99, 0)),
            _ => (c.writing, c.writing),
        };
        for (y, icon, name) in [
            (1, c.running, c.fg),
            (2, diamond, c.fg),
            (3, c.muted, c.fg),
            (4, c.accent_error, c.accent_error),
            (5, c.accent_success, c.muted),
            (6, c.muted, c.muted),
            (7, c.muted, c.muted),
        ] {
            assert_eq!(buf[(0, y)].fg, rgb(icon), "{theme:?} icon {y}");
            assert_eq!(buf[(2, y)].fg, rgb(name), "{theme:?} name {y}");
        }
        for (x, y, expected) in [
            (24, 1, c.muted),
            (19, 2, approval),
            (15, 2, c.muted),
            (21, 4, c.accent_error),
            (16, 6, c.muted),
            (21, 7, c.muted),
        ] {
            assert_eq!(buf[(x, y)].fg, rgb(expected), "{theme:?} ({x},{y})");
        }
    }
}

#[test]
fn rail7b1_zero_width_prefix_reserves_visible_name_before_elapsed() {
    let mut rows = agents(2, 2);
    for (row, id) in rows.iter_mut().zip(["reviewer01", "reviewer02"]) {
        row.canonical_path = format!("/root/{id}");
        row.task_line = Some("\u{200b}验证重试策略".into());
        row.waiting_for_approval = true;
        row.segment_started_at = Some("2026-01-01T00:00:00Z".into());
    }
    let plan = subagent_plan(&rows);
    for (width, name) in [(27, "\u{200b}验…"), (26, "\u{200b}验")] {
        let lines = paint_group(&plan, width, ThemePreference::Oscura);
        assert_eq!(
            line_text(&lines[1]),
            format!("◆ {name} (reviewer01) approval")
        );
        assert_eq!(lines[1].width(), width as usize);
    }
}

#[test]
fn rail7b1_widths_preserve_identity_and_whole_words() {
    let mut rows = agents(2, 2);
    for (row, id) in rows.iter_mut().zip(["a", "b"]) {
        row.canonical_path = format!("/root/{id}");
        row.task_line = Some("\x1b[31me\u{301}界👩‍💻很长的同名任务名称".into());
        row.waiting_for_approval = true;
        row.segment_started_at = Some("2026-01-01T00:00:00Z".into());
    }
    let mut plan = subagent_plan(&rows);
    for width in 1..=27 {
        let lines = paint_group(&plan, width, ThemePreference::Paper);
        let title = line_text(&lines[0]);
        assert!(
            lines[0].width() <= width as usize && title.ends_with('▾'),
            "{width}: {title}"
        );
        assert_eq!(title.contains(" 2 approvals "), width >= 25);
        for (line, suffix) in lines[1..=2].iter().zip([" (a)", " (b)"]) {
            let text = line_text(line);
            assert!(
                line.width() <= width as usize && text.starts_with('◆'),
                "{width}: {text}"
            );
            assert_eq!(text.contains(suffix), width >= 7, "{width}: {text}");
            assert_eq!(text.contains(" approval"), width >= 16, "{width}: {text}");
            assert_eq!(
                text.contains(&format!("{suffix} 2m")) && text.ends_with(" approval"),
                width >= 19,
                "{width}: {text}"
            );
            let identity = text
                .trim_end_matches(" approval")
                .trim_end()
                .trim_end_matches(" 2m")
                .trim_end_matches(suffix)
                .trim_start_matches('◆')
                .trim_start()
                .trim_end_matches('…');
            assert!(
                plan.rows[0]
                    .label
                    .graphemes(true)
                    .take(identity.graphemes(true).count())
                    .eq(identity.graphemes(true)),
                "{width}: {text}"
            );
            if width >= 3 {
                assert!(identity.starts_with("e\u{301}"), "{width}: {text}");
            }
        }
    }
    let chinese = subagent_plan(&seven_agents());
    let lines = paint_group(&chinese, 4, ThemePreference::Paper);
    assert_eq!(line_text(&lines[2]), "◆ 验");
    let lines = paint_group(&chinese, 13, ThemePreference::Paper);
    assert_eq!(line_text(&lines[2]), "◆ 验 approval");
    plan.total = None;
    let lines = paint_group(&plan, 27, ThemePreference::Paper);
    assert_eq!(line_text(&lines[0]), "Subagents                 ▾");
}

#[test]
fn rail7b1_resize_keeps_only_visible_targets() {
    let mut v = TuiView::headless_for_test(80, 36);
    v.set_subagents(&seven_agents());
    let sizes = [
        (40, 12),
        (55, 14),
        (77, 24),
        (78, 24),
        (80, 24),
        (120, 36),
        (20, 6),
        (20, 7),
        (80, 0),
    ];
    for (w, h) in sizes.into_iter().chain(sizes.into_iter().rev()) {
        resize_view(&mut v, w, h);
        let expected = if w >= 78 && h > 0 { 3 } else { 0 };
        let hits = v
            .geometry
            .rail_controls
            .iter()
            .filter(|(c, _)| matches!(c, RailControl::OpenSubagent(_)))
            .count();
        assert_eq!(hits, expected, "{w}x{h}");
        assert_eq!(v.active_subagent_path(), None);
    }
}

#[test]
fn rail7b1_background_title_retains_legacy_count_when_narrow() {
    let v = mouse_fixture();
    let frame = v.plan_rail_at(30);
    let tasks = frame
        .activity_groups()
        .find(|g| g.kind == RailGroupKind::BackgroundTasks)
        .unwrap();
    let lines = paint_group(tasks, 4, ThemePreference::Paper);
    assert_eq!(line_text(&lines[0]), " 32▾");
}
