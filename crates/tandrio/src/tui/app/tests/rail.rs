use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::super::clipboard::{Clipboard, MemoryClipboard};
use super::super::TextSelectionState;
use super::*;
use crate::tui::text_selection::TextPoint;
use crate::ui::SessionView;
use crossterm::event::{KeyCode, KeyModifiers, MouseEvent, MouseEventKind};
use protocol::InvocationOutcome;
use ratatui::style::Modifier;
use tools::{
    AgentSnapshot, AgentStatus, BackgroundTask, ChangesAvailability, FileChangeSnapshot,
    FileChangeStatus, TaskRegistry, TaskStatus, TodoItem, TodoStatus, TurnDiffSnapshot,
};

#[path = "rail_preview.rs"]
mod preview;

#[path = "rail_compact.rs"]
mod compact;

fn todo(content: &str) -> TodoItem {
    TodoItem {
        id: content.to_string(),
        content: content.to_string(),
        status: TodoStatus::Pending,
    }
}

fn show_todos(v: &mut TuiView, items: Vec<TodoItem>) {
    v.apply_event(&SessionEvent::TodosUpdated {
        items,
        prompt_text: String::new(),
        generation: 1,
    });
}

fn column_of(v: &TuiView, y: u16, needle: &str) -> u16 {
    let row = buffer_row(v, y);
    let byte = row
        .find(needle)
        .unwrap_or_else(|| panic!("missing {needle:?} in {row:?}"));
    unicode_width::UnicodeWidthStr::width(&row[..byte]) as u16
}

fn mouse_scroll(column: u16, row: u16, down: bool) -> Event {
    Event::Mouse(MouseEvent {
        kind: if down {
            MouseEventKind::ScrollDown
        } else {
            MouseEventKind::ScrollUp
        },
        column,
        row,
        modifiers: KeyModifiers::NONE,
    })
}

pub(super) fn running_agent(task: &str) -> AgentSnapshot {
    AgentSnapshot {
        root_session_id: "root-1".to_string(),
        session_id: "agent-1".to_string(),
        parent_session_id: "root-1".to_string(),
        canonical_path: "/root/agent-1".to_string(),
        task_name: "agent-1".to_string(),
        role_name: "default".to_string(),
        status: AgentStatus::Running,
        resident: true,
        resumable: false,
        last_turn_id: None,
        active_turn_id: None,
        message: None,
        result_truncated: false,
        session_path: None,
        reload_failure: None,
        task_line: Some(task.to_string()),
        activity_name: None,
        activity_summary: None,
        segment_started_at: None,
        segment_elapsed_ms: None,
        waiting_for_approval: false,
    }
}

#[test]
fn rail7a_state_cells() {
    for (theme, expected_bg) in [
        (ThemePreference::Oscura, rgb((0x25, 0x21, 0x34))),
        (ThemePreference::Paper, rgb((0xE8, 0xE5, 0xF3))),
    ] {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_theme(theme);
        show_todos(
            &mut v,
            vec![
                TodoItem {
                    status: TodoStatus::Completed,
                    ..todo("finished")
                },
                TodoItem {
                    status: TodoStatus::InProgress,
                    ..todo("active")
                },
                TodoItem {
                    status: TodoStatus::Cancelled,
                    ..todo("dropped")
                },
                todo("pending"),
            ],
        );
        for width in [78, 77] {
            resize_view(&mut v, width, 24);
            let area = v.geometry.todo_list_area;
            let buf = v.test_backend().buffer();
            let x = area.x + 2;
            let y = area.y + 2;
            let active = &buf[(x, y)];
            assert_eq!(active.bg, expected_bg, "{theme:?} {width}");
            assert_eq!(active.symbol(), "▶");
            for column in area.x + 1..area.right() - 1 {
                assert_eq!(buf[(column, y)].bg, expected_bg, "{theme:?} x={column}");
            }
            for column in [area.x, area.right() - 1] {
                let border = &buf[(column, y)];
                assert_eq!(border.symbol(), "│");
                assert_ne!(border.bg, expected_bg);
            }
            let colors = theme.colors();
            for cell in [active, &buf[(x + 2, y)]] {
                assert_eq!(cell.fg, rgb(colors.todo_in_progress));
                assert!(cell.modifier.contains(Modifier::BOLD));
            }
            let check = &buf[(x, y - 1)];
            assert_eq!(check.symbol(), "✔");
            assert_eq!(check.fg, rgb(colors.accent_success));
            assert_eq!(buf[(x + 2, y - 1)].fg, rgb(colors.dim));
            assert_eq!(buf[(x, y + 1)].symbol(), "✗");
            for column in [x, x + 2] {
                let cancelled = &buf[(column, y + 1)];
                assert_eq!(cancelled.fg, rgb(colors.dim));
                assert!(cancelled.modifier.contains(Modifier::CROSSED_OUT));
                assert_eq!(buf[(column, y + 2)].fg, rgb(colors.fg));
            }
            assert_eq!(buf[(x, y + 2)].symbol(), "□");
        }
    }
}

#[test]
fn rail7a_manual_window_survives_resize_and_clamps_after_shrink() {
    let mut v = TuiView::headless_for_test(78, 24);
    let mut items: Vec<_> = (0..7).map(|idx| todo(&format!("task {idx}"))).collect();
    items[6].status = TodoStatus::InProgress;
    show_todos(&mut v, items.clone());
    v.draw().unwrap();
    assert!(buffer_has(&v, "↑2"));
    let area = v.geometry.todo_list_area;
    v.handle_crossterm(mouse_scroll(area.x + 2, area.y + 1, false));
    for width in [77, 78] {
        resize_view(&mut v, width, 24);
        assert!(v.todo_scroll_manual);
        assert!(buffer_has(&v, "↑1 ↓1"), "{}", v.test_backend());
        assert!(!buffer_has(&v, "task 6"));
    }
    items.truncate(4);
    set_todos(&mut v, 2, items);
    v.draw().unwrap();
    assert_eq!(v.todo_scroll, 0);
    let header = buffer_row(&v, v.geometry.todo_list_area.y);
    assert!(
        header.contains("Todos 0/4") && !header.contains(['↑', '↓']),
        "{header}"
    );
}

#[test]
fn rail7c_manual_window_clamps_across_breakpoint() {
    let mut v = super::baselines::completed_reply_with_todos();
    let mut items: Vec<_> = (0..7).map(|idx| todo(&format!("task {idx}"))).collect();
    items[0].status = TodoStatus::Completed;
    items[1].status = TodoStatus::Completed;
    items[2].status = TodoStatus::Cancelled;
    items[3].status = TodoStatus::InProgress;
    set_todos(&mut v, 2, items.clone());
    resize_view(&mut v, 55, 14);
    let area = v.geometry.todo_list_area;
    assert_eq!(area.height, 1);
    assert_eq!(v.todo_scroll, 3);
    v.handle_crossterm(mouse_scroll(area.x, area.y, false));
    v.draw().unwrap();
    assert!(v.todo_scroll_manual);
    assert_eq!(v.todo_scroll, 2);
    let row = buffer_row_in(&v, area, area.y);
    assert!(
        row.starts_with("✗ task 2") && row.ends_with(" Todos 2/7"),
        "{row}"
    );
    for width in [77, 78] {
        resize_view(&mut v, width, 24);
        assert!(v.todo_scroll_manual);
        assert_eq!(v.todo_scroll, 2);
        assert!(buffer_has(&v, "↑2"));
    }
    resize_view(&mut v, 55, 14);
    assert_eq!(buffer_row_in(&v, area, area.y), row);
    items.truncate(4);
    set_todos(&mut v, 3, items);
    for width in [78, 77, 78] {
        resize_view(&mut v, width, 24);
        assert_eq!(v.todo_scroll, 0);
        let area = v.geometry.todo_list_area;
        let title = buffer_row_in(&v, area, area.y);
        assert!(
            title.contains("Todos 2/4") && !title.contains(['↑', '↓']),
            "{title}"
        );
    }
    resize_view(&mut v, 55, 14);
    let area = v.geometry.todo_list_area;
    assert_eq!(area.height, 1);
    // A newer TodosUpdated generation resumes automatic following.
    assert!(!v.todo_scroll_manual);
    assert_eq!(v.todo_scroll, 3);
    let row = buffer_row_in(&v, area, area.y);
    assert!(
        row.starts_with("▶ task 3") && row.ends_with(" Todos 2/4"),
        "{row}"
    );
}

#[test]
fn rail7c_folded_task_background_stops_before_gap() {
    for theme in [
        ThemePreference::Oscura,
        ThemePreference::Paper,
        ThemePreference::Terminal,
        ThemePreference::NeonPink,
        ThemePreference::KittyPink,
    ] {
        let mut v = TuiView::headless_for_test(78, 24);
        v.set_theme(theme);
        show_todos(
            &mut v,
            vec![TodoItem {
                status: TodoStatus::InProgress,
                ..todo("active")
            }],
        );
        v.draw().unwrap();
        v.handle_crossterm(key_mod(KeyCode::Char('t'), KeyModifiers::CONTROL));
        for width in [78, 77] {
            resize_view(&mut v, width, 24);
            assert!(v.todo_hidden);
            let area = v.geometry.todo_list_area;
            assert_eq!(area.height, 1);
            let row = buffer_row_in(&v, area, area.y);
            assert!(
                row.starts_with("▶ active") && row.ends_with(" Todos 0/1"),
                "{row}"
            );
            let buf = v.test_backend().buffer();
            let palette = crate::tui::todo_palette(theme);
            let progress = &buf[(area.right() - 9, area.y)];
            assert_eq!(progress.symbol(), "T");
            assert!(progress.modifier.contains(Modifier::BOLD));
            for x in area.x..area.x + 8 {
                let cell = &buf[(x, area.y)];
                assert_eq!(cell.bg, rgb(palette.in_progress_bg));
                assert_eq!(cell.fg, rgb(palette.in_progress));
                assert!(cell.modifier.contains(Modifier::BOLD));
                assert_ne!(cell.bg, progress.bg);
            }
            for x in area.x + 8..area.right() - 9 {
                let gap = &buf[(x, area.y)];
                assert_eq!(gap.bg, progress.bg);
                assert!(!gap.modifier.contains(Modifier::BOLD));
            }
        }
    }
}

#[test]
fn rail_layout_puts_the_todo_card_in_the_column() {
    let mut v = TuiView::headless_for_test(80, 24);
    show_todos(&mut v, vec![todo("ship the rail")]);
    v.draw().unwrap();

    assert_eq!(v.geometry.transcript_area.width, 45, "{}", v.test_backend());
    assert_eq!(v.geometry.input_area.width, 46, "{}", v.test_backend());
    assert_eq!(v.geometry.footer_area.width, 76, "{}", v.test_backend());
    assert_eq!(
        v.geometry.transcript_area.width + 31,
        v.geometry.footer_area.width
    );
    let rail_x = v.geometry.rail_area.x;
    assert!(
        v.geometry.todo_list_area.height >= 3,
        "card hit rect {:?}",
        v.geometry.todo_list_area
    );
    assert_eq!(v.geometry.todo_list_area.x, rail_x + 2);
    assert!(v.geometry.todo_list_area.right() <= v.geometry.footer_area.right());
    let y = find_row(&v, "ship the rail").expect("card text");
    assert!(column_of(&v, y, "ship the rail") > rail_x);
    let buf = v.test_backend().buffer();
    let separator = &buf[(rail_x, y)];
    assert_eq!(separator.symbol(), "│", "{}", v.test_backend());
    assert_eq!(separator.fg, rgb(DIM));
    assert!(!separator.modifier.contains(Modifier::BOLD));

    let mut narrow = TuiView::headless_for_test(77, 24);
    show_todos(&mut narrow, vec![todo("ship the rail")]);
    narrow.draw().unwrap();
    assert_eq!(
        narrow.geometry.transcript_area.width, narrow.geometry.footer_area.width,
        "77 columns keep a single column"
    );
    assert_eq!(
        narrow.geometry.todo_list_area.x,
        narrow.geometry.transcript_area.x
    );
    assert!(narrow.geometry.todo_list_area.height >= 3);
    let y = find_row(&narrow, "ship the rail").expect("left card");
    assert!(column_of(&narrow, y, "ship the rail") < narrow.geometry.transcript_area.right());
}

#[test]
fn rail_layout_recomputes_after_a_tiny_candidate() {
    let mut open = TuiView::headless_for_test(80, 16);
    open.subagents = vec![running_agent("Implement Task 5")];
    open.draw().unwrap();
    assert_eq!(
        open.geometry.transcript_area.width,
        45,
        "subagent content opens the rail before the squeeze\n{}",
        open.test_backend()
    );

    let mut squeezed = TuiView::headless_for_test(80, 16);
    squeezed.subagents = vec![running_agent("Implement Task 5")];
    squeezed.set_permission_ask(Some(("edit", &"p".repeat(217))));
    squeezed.set_input(&format!("{}TAIL", "w".repeat(210)));
    squeezed.draw().unwrap();
    assert_eq!(
        squeezed.geometry.transcript_area.width,
        76,
        "tiny candidate must fall back to the full inner width\n{}",
        squeezed.test_backend()
    );
    assert_eq!(squeezed.geometry.input_area.width, 76);
    assert_eq!(squeezed.geometry.footer_area.width, 76);
    assert!(
        squeezed.geometry.transcript_area.height > 1,
        "discarded tiny screen must not stay on screen\n{}",
        squeezed.test_backend()
    );
    assert_eq!(
        squeezed
            .geometry
            .card_layout
            .as_ref()
            .map(|card| card.outer.width),
        Some(76)
    );
    assert!(
        !buffer_has(&squeezed, "Subagents"),
        "candidate rail text must not remain\n{}",
        squeezed.test_backend()
    );
}

#[test]
fn rail_tiny_candidate_keeps_an_in_progress_text_selection() {
    let mut v = TuiView::headless_for_test(80, 16);
    v.subagents = vec![running_agent("Implement Task 5")];
    v.set_permission_ask(Some(("edit", &"p".repeat(217))));
    v.set_input(&format!("{}TAIL", "w".repeat(210)));
    v.draw().unwrap();
    assert_eq!(
        v.geometry.transcript_area.width,
        76,
        "tiny candidate falls back to the full inner width\n{}",
        v.test_backend()
    );
    let generation = v.scrollback.generation();
    v.text_selection = Some(TextSelectionState {
        selection: Some(TextSelection {
            anchor: TextPoint { line: 0, column: 0 },
            head: TextPoint { line: 0, column: 3 },
        }),
        generation,
        ..Default::default()
    });

    v.draw().unwrap();

    assert_eq!(v.geometry.transcript_area.width, 76, "{}", v.test_backend());
    let kept = v
        .text_selection
        .expect("a discarded tiny candidate must not clear the text selection");
    assert_eq!(kept.generation, v.scrollback.generation());
    let selection = kept.selection.expect("active selection");
    assert_eq!(selection.anchor.column, 0);
    assert_eq!(selection.head.column, 3);
}

#[test]
fn rail_layout_uses_the_left_width_for_the_composer() {
    let mut v = TuiView::headless_for_test(80, 24);
    show_todos(&mut v, vec![todo("ship the rail")]);
    v.set_input(&format!("{}TAIL", "a".repeat(60)));
    v.draw().unwrap();

    assert_eq!(v.geometry.input_area.width, 46, "{}", v.test_backend());
    assert_eq!(v.geometry.footer_area.width, 76, "{}", v.test_backend());
    assert_eq!(
        v.geometry.input_area.height,
        4,
        "composer must wrap at the left stack, not the full inner width\n{}",
        v.test_backend()
    );
    let input = v.geometry.input_area;
    let prompt_y = (input.y..input.bottom())
        .find(|y| buffer_row(&v, *y).contains('›'))
        .expect("prompt row");
    let tail_y = (input.y..input.bottom())
        .find(|y| buffer_row(&v, *y).contains("TAIL"))
        .expect("wrapped tail");
    assert_ne!(prompt_y, tail_y, "{}", v.test_backend());
    assert!(!buffer_row(&v, prompt_y).contains("TAIL"));
}

#[test]
fn rail_ctrl_p_wraps_at_the_left_stack() {
    let mut v = TuiView::headless_for_test(80, 24);
    show_todos(&mut v, vec![todo("ship the rail")]);
    let text = "a".repeat(50);
    v.set_input(&text);
    v.draw().unwrap();
    assert_eq!(v.geometry.input_area.width, 46, "{}", v.test_backend());
    assert_eq!(v.input.cursor(), text.len());

    v.handle_crossterm(key_mod(KeyCode::Char('p'), KeyModifiers::CONTROL));

    assert_eq!(v.input.buffer(), text);
    assert_eq!(
        v.input.cursor(),
        8,
        "Ctrl-P must wrap at the left stack, not the full inner width"
    );
}

#[test]
fn rail_ctrl_t_collapses_inside_the_column() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_input("draft");
    show_todos(
        &mut v,
        (0..7).map(|idx| todo(&format!("task {idx}"))).collect(),
    );
    v.draw().unwrap();
    let rail_x = v.geometry.rail_area.x;
    assert_eq!(v.geometry.todo_list_area.x, rail_x + 2);
    assert!(v.geometry.todo_list_area.height >= 3);
    let y = find_row(&v, "task 0").expect("card row");
    let x = column_of(&v, y, "task 0");
    v.handle_crossterm(mouse_scroll(x, y, true));
    assert!(v.todo_scroll > 0);
    assert!(v.todo_scroll_manual);
    let scrolled = v.todo_scroll;

    v.handle_crossterm(key_mod(KeyCode::Char('t'), KeyModifiers::CONTROL));
    assert_eq!(v.input.buffer(), "draft");
    v.draw().unwrap();
    assert!(v.todo_hidden);
    assert_eq!(v.todo_scroll, scrolled);
    assert!(v.todo_scroll_manual);
    assert_eq!(v.geometry.todo_list_area.height, 1);
    assert_eq!(v.geometry.todo_list_area.x, v.geometry.rail_area.x + 2);
    assert!(buffer_has(&v, "Todos 0/7"), "{}", v.test_backend());
    assert!(!buffer_has(&v, "task 0"), "{}", v.test_backend());
    let summary_y = find_row(&v, "Todos 0/7").expect("summary");
    let summary_x = column_of(&v, summary_y, "Todos 0/7");
    assert!(summary_x > v.geometry.transcript_area.right());
    v.handle_crossterm(mouse_scroll(summary_x, summary_y, false));
    assert_eq!(v.todo_scroll, scrolled);
    assert!(v.todo_scroll_manual);

    v.handle_crossterm(key_mod(KeyCode::Char('t'), KeyModifiers::CONTROL));
    v.draw().unwrap();
    assert!(!v.todo_hidden);
    assert_eq!(v.todo_scroll, scrolled);
    assert!(
        buffer_has(&v, "task 5") || buffer_has(&v, "task 6"),
        "{}",
        v.test_backend()
    );
    assert_eq!(v.geometry.todo_list_area.x, v.geometry.rail_area.x + 2);

    let mut short = TuiView::headless_for_test(80, 6);
    show_todos(
        &mut short,
        (0..7).map(|idx| todo(&format!("task {idx}"))).collect(),
    );
    short.draw().unwrap();
    assert!(!short.todo_hidden);
    assert_eq!(short.todo_scroll, 0);
    assert!(!short.todo_scroll_manual);
    assert_eq!(short.geometry.todo_list_area.height, 1);
    assert!(buffer_has(&short, "Todos 0/7"), "{}", short.test_backend());
    assert!(!buffer_has(&short, "task 0"), "{}", short.test_backend());
    short.handle_crossterm(key_mod(KeyCode::Char('t'), KeyModifiers::CONTROL));
    short.draw().unwrap();
    assert!(short.todo_hidden);
    assert_eq!(short.todo_scroll, 0);
    assert!(!short.todo_scroll_manual);
    assert_eq!(short.geometry.todo_list_area.height, 1);
    assert!(!buffer_has(&short, "task 0"), "{}", short.test_backend());
    short.handle_crossterm(key_mod(KeyCode::Char('t'), KeyModifiers::CONTROL));
    short.draw().unwrap();
    assert!(!short.todo_hidden);
    assert_eq!(short.geometry.todo_list_area.height, 1);
    assert_eq!(short.todo_scroll, 0);
    assert!(!buffer_has(&short, "task 0"), "{}", short.test_backend());
}

#[test]
fn rail_paints_subagent_status_in_running_color() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.subagents = vec![running_agent("Implement Task 5")];
    v.draw().unwrap();
    let title_y = find_row(&v, "Subagents 1").expect("subagent title");
    assert_eq!(fg_of_text(&v, title_y, "Subagents"), rgb(FG));
    let title_x = column_of(&v, title_y, "Subagents");
    assert!(!v.test_backend().buffer()[(title_x, title_y)]
        .modifier
        .contains(Modifier::BOLD));
    assert!(title_x > v.geometry.transcript_area.right());
    let status_y = find_row(&v, "Implement Task 5").expect("running row");
    assert_eq!(fg_of_text(&v, status_y, "⠋"), rgb(RUNNING));
    assert!(buffer_has(&v, "Implement Task 5"), "{}", v.test_backend());
}

fn changes_snapshot(
    availability: ChangesAvailability,
    files: Vec<FileChangeSnapshot>,
) -> TurnDiffSnapshot {
    TurnDiffSnapshot {
        parent_session_id: "parent".to_string(),
        revision: 1,
        availability,
        turn_id: (availability == ChangesAvailability::Ready).then(|| "turn-1".into()),
        files,
    }
}

#[test]
fn rail_shows_an_incomplete_turn_even_without_known_files() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.bind_changes("parent");
    let mut snapshot = changes_snapshot(ChangesAvailability::Unavailable, Vec::new());
    v.set_changes(&snapshot);
    v.draw().unwrap();
    assert!(!rail_is_open(&v));

    snapshot.turn_id = Some("incomplete-turn".into());
    snapshot.revision += 1;
    v.set_changes(&snapshot);
    assert!(v.dirty);
    v.draw().unwrap();
    assert!(buffer_has(&v, "Changes incomplete"));
}

#[test]
fn rail_paints_file_count_and_colored_totals_inside_a_single_badge() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.changes = changes_snapshot(
        ChangesAvailability::Ready,
        (0..29)
            .map(|index| FileChangeSnapshot {
                path: format!("sample-{index:02}.rs"),
                status: FileChangeStatus::Modified,
                additions: Some(if index == 0 { 10_599 } else { 1 }),
                deletions: Some(if index == 0 { 200 } else { 0 }),
            })
            .collect(),
    );
    v.draw().unwrap();

    let badge = "│ 🗋 29 • +10627 -200 │";
    let y = find_row(&v, badge).expect("file count and totals in one bordered row");
    let x = column_of(&v, y, badge);
    let right = x + UnicodeWidthStr::width(badge) as u16 - 1;
    let buffer = v.test_backend().buffer();
    assert_eq!(buffer[(x, y - 1)].symbol(), "╭");
    assert_eq!(buffer[(right, y - 1)].symbol(), "╮");
    assert_eq!(buffer[(x, y + 1)].symbol(), "╰");
    assert_eq!(buffer[(right, y + 1)].symbol(), "╯");
    assert_rail_fg(&v, y, "+10627", rgb(DIFF_INSERT));
    assert_rail_fg(&v, y, "-200", rgb(DIFF_DELETE));
    assert!(!buffer_has(&v, "sample-00.rs"));
}

#[test]
fn rail_paints_changes_and_running() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.changes = changes_snapshot(
        ChangesAvailability::Ready,
        vec![
            FileChangeSnapshot {
                path: "src/session.rs".to_string(),
                status: FileChangeStatus::Modified,
                additions: Some(18),
                deletions: Some(5),
            },
            FileChangeSnapshot {
                path: "notes".to_string(),
                status: FileChangeStatus::Unknown,
                additions: None,
                deletions: None,
            },
        ],
    );
    v.set_running_tasks(&[tools::RunningTaskSnapshot {
        id: "task-1".to_string(),
        command: "cargo test".to_string(),
        started_at_ms: 0,
    }]);
    v.draw().unwrap();
    assert_eq!(v.geometry.transcript_area.width, 45, "{}", v.test_backend());
    let totals_y = find_row(&v, "🗋 2 • +? -?").expect("badge with unknown totals");
    assert_rail_fg(&v, totals_y, "+?", rgb(MUTED));
    assert_rail_fg(&v, totals_y, "-?", rgb(MUTED));
    assert!(!buffer_has(&v, "src/session.rs"));
    let running_y = find_row(&v, "Background Tasks").expect("task title");
    assert_eq!(fg_of_text(&v, running_y, "Background Tasks"), rgb(FG));
    assert!(
        !v.test_backend().buffer()[(column_of(&v, running_y, "Background Tasks"), running_y)]
            .modifier
            .contains(Modifier::BOLD)
    );
    assert!(buffer_has(&v, "cargo test"), "{}", v.test_backend());

    let mut loading = TuiView::headless_for_test(80, 24);
    loading.changes = changes_snapshot(ChangesAvailability::Loading, Vec::new());
    loading.draw().unwrap();
    assert_eq!(loading.geometry.transcript_area.width, 45);
    assert!(
        buffer_has(&loading, "Changes loading"),
        "{}",
        loading.test_backend()
    );
}

fn assert_rail_fg(v: &TuiView, y: u16, needle: &str, color: ratatui::style::Color) {
    let colors = rail_fgs(v, y, needle);
    assert!(
        colors.iter().all(|item| *item == color),
        "{needle:?} on row {y} is {colors:?}, want {color:?}\n{}",
        v.test_backend()
    );
}

fn rail_fgs(v: &TuiView, y: u16, needle: &str) -> Vec<ratatui::style::Color> {
    let buf = v.test_backend().buffer();
    let start_x = v.geometry.transcript_area.right().saturating_add(1);
    let mut assembled = String::new();
    let mut starts = Vec::new();
    for x in start_x..buf.area().width {
        let symbol = buf[(x, y)].symbol();
        if symbol.is_empty() {
            continue;
        }
        starts.push((assembled.len(), x));
        assembled.push_str(symbol);
    }
    let byte_at = assembled.find(needle).unwrap_or_else(|| {
        panic!(
            "missing {needle:?} in rail row {assembled:?}\n{}",
            v.test_backend()
        );
    });
    let end = byte_at + needle.len();
    starts
        .into_iter()
        .filter(|(start, _)| *start >= byte_at && *start < end)
        .map(|(_, x)| buf[(x, y)].fg)
        .collect()
}

fn bound_changes(
    id: &str,
    availability: ChangesAvailability,
    revision: u64,
    files: Vec<FileChangeSnapshot>,
) -> TurnDiffSnapshot {
    let mut snap = changes_snapshot(availability, files);
    snap.parent_session_id = id.to_string();
    snap.revision = revision;
    snap
}

#[test]
fn rail_changes_binding_accepts_first_turn_snapshot() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.changes = changes_snapshot(
        ChangesAvailability::Ready,
        vec![FileChangeSnapshot {
            path: "stale.rs".to_string(),
            status: FileChangeStatus::Added,
            additions: Some(1),
            deletions: Some(0),
        }],
    );
    v.bind_changes("parent-a");
    assert_eq!(v.changes.availability, ChangesAvailability::Loading);
    assert!(v.changes.files.is_empty());
    assert_ne!(v.changes.availability, ChangesAvailability::Ready);
    let restored = bound_changes(
        "parent-a",
        ChangesAvailability::Ready,
        4,
        vec![
            FileChangeSnapshot {
                path: "src/a.rs".to_string(),
                status: FileChangeStatus::Modified,
                additions: Some(12),
                deletions: Some(3),
            },
            FileChangeSnapshot {
                path: "src/b.rs".to_string(),
                status: FileChangeStatus::Added,
                additions: Some(4),
                deletions: Some(1),
            },
        ],
    );
    v.set_changes(&restored);
    assert_eq!(v.changes.availability, ChangesAvailability::Ready);
    assert_eq!(v.changes.files.len(), 2);
    v.draw().unwrap();
    assert!(buffer_has(&v, "🗋 2 •"), "{}", v.test_backend());
    assert!(buffer_has(&v, "+16 -4"), "{}", v.test_backend());
    assert!(!buffer_has(&v, "stale.rs"), "{}", v.test_backend());
}

#[test]
fn rail_changes_switch_and_return_keeps_the_session() {
    let old = bound_changes(
        "old",
        ChangesAvailability::Ready,
        3,
        vec![FileChangeSnapshot {
            path: "kept.rs".to_string(),
            status: FileChangeStatus::Modified,
            additions: Some(8),
            deletions: Some(2),
        }],
    );
    let mut v = TuiView::headless_for_test(80, 24);
    v.bind_changes("old");
    let generation = v.changes_generation();
    v.set_changes(&old);
    v.draw().unwrap();
    assert!(buffer_has(&v, "🗋 1 •"), "{}", v.test_backend());
    assert!(buffer_has(&v, "+8 -2"), "{}", v.test_backend());

    v.bind_changes("new");
    assert!(v.changes_generation() > generation);
    v.set_changes(&bound_changes(
        "new",
        ChangesAvailability::Ready,
        1,
        Vec::new(),
    ));
    v.draw().unwrap();
    assert!(!buffer_has(&v, "Changes"), "{}", v.test_backend());
    assert!(!buffer_has(&v, "🗋"), "{}", v.test_backend());

    v.bind_changes("old");
    v.set_changes(&old);
    v.draw().unwrap();
    assert!(buffer_has(&v, "🗋 1 •"), "{}", v.test_backend());
    assert!(buffer_has(&v, "+8 -2"), "{}", v.test_backend());
}

#[test]
fn rail_changes_ignores_foreign_and_duplicate_turn_snapshots() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.bind_changes("missing");
    v.set_changes(&bound_changes(
        "missing",
        ChangesAvailability::Unavailable,
        0,
        Vec::new(),
    ));
    v.draw().unwrap();
    assert!(!buffer_has(&v, "Changes unavailable"));
    assert_eq!(v.geometry.rail_area.width, 0);
    assert_eq!(v.changes.availability, ChangesAvailability::Unavailable);
    assert_eq!(v.changes.totals(), None);
    v.set_changes(&bound_changes(
        "missing",
        ChangesAvailability::Ready,
        2,
        vec![FileChangeSnapshot {
            path: "dirty.rs".to_string(),
            status: FileChangeStatus::Added,
            additions: Some(3),
            deletions: Some(0),
        }],
    ));
    v.draw().unwrap();
    assert!(buffer_has(&v, "🗋 1 • +3 -0"), "{}", v.test_backend());
    assert!(!buffer_has(&v, "dirty.rs"), "{}", v.test_backend());
    let seen = v.changes.clone();
    v.dirty = false;
    v.set_changes(&seen);
    assert!(!v.dirty, "same revision and status must not mark dirty");
    v.set_changes(&bound_changes(
        "other",
        ChangesAvailability::Ready,
        9,
        vec![FileChangeSnapshot {
            path: "other.rs".to_string(),
            status: FileChangeStatus::Added,
            additions: Some(1),
            deletions: Some(0),
        }],
    ));
    assert_eq!(v.changes.parent_session_id, "missing");
    assert_eq!(v.changes.availability, ChangesAvailability::Ready);
    assert_eq!(v.changes, seen);
}

fn set_todos(v: &mut TuiView, generation: u64, items: Vec<TodoItem>) {
    v.apply_event(&SessionEvent::TodosUpdated {
        items,
        prompt_text: String::new(),
        generation,
    });
}

pub(super) fn resize_view(v: &mut TuiView, width: u16, height: u16) {
    v.test_backend_mut().resize(width, height);
    assert!(v.handle_crossterm(Event::Resize(width, height)).is_none());
    v.draw().expect("resize draw");
}

fn transcript_row(v: &TuiView, offset: u16) -> String {
    let area = v.geometry.transcript_area;
    assert!(area.height > offset, "transcript {area:?}");
    buffer_row(v, area.y.saturating_add(offset))
}

fn transcript_has(v: &TuiView, needle: &str) -> bool {
    let area = v.geometry.transcript_area;
    (area.y..area.bottom()).any(|y| buffer_row(v, y).contains(needle))
}

fn painted_line_index(v: &TuiView, needle: &str) -> usize {
    v.scrollback
        .visible_painted(0, v.scrollback.total_lines())
        .iter()
        .position(|line| line.visual_text().contains(needle))
        .unwrap_or_else(|| panic!("missing {needle} in scrollback"))
}

fn pin_reading(v: &mut TuiView, needle: &str) -> (ScrollAnchor, usize) {
    let line = painted_line_index(v, needle);
    v.follow = false;
    v.seen_revision = v.transcript.content_revision();
    v.scroll = crate::tui::sticky::scroll_to_uncover(line, v.page as usize, &v.sticky_prompts());
    v.anchor = v.scrollback.anchor_at(v.scroll);
    v.draw().expect("pin draw");
    let anchor = visible_reading_anchor(v);
    let (_, source_offset) = content_anchor(anchor);
    assert!(
        top_line_covers(v, source_offset),
        "pinned line does not cover source {source_offset}"
    );
    assert!(
        transcript_row(v, first_content_row(v)).contains(needle),
        "pinned row should show {needle}, scroll {} row {:?}\n{}",
        v.scroll,
        transcript_row(v, 0),
        v.test_backend()
    );
    assert!(!v.follow);
    (anchor, v.scroll)
}

fn content_anchor(anchor: ScrollAnchor) -> (crate::tui::ContentRegion, u64) {
    match anchor.point {
        AnchorPoint::Content {
            region,
            source_offset,
        } => (region, source_offset),
        other => panic!("expected a content anchor, got {other:?}"),
    }
}

fn first_content_row(v: &TuiView) -> u16 {
    (v.first_content_line(v.scroll, v.page as usize)
        .expect("visible content")
        - v.scroll) as u16
}

fn visible_reading_anchor(v: &TuiView) -> ScrollAnchor {
    v.scrollback
        .anchor_at(v.scroll + usize::from(first_content_row(v)))
        .expect("reading anchor")
}

fn top_line_covers(v: &TuiView, offset: u64) -> bool {
    v.scrollback
        .visible_painted(v.scroll + usize::from(first_content_row(v)), 1)
        .first()
        .is_some_and(|line| {
            line.spans.iter().any(|span| {
                span.source_range
                    .as_ref()
                    .is_some_and(|range| range.start <= offset && offset < range.end)
            })
        })
}

fn assert_anchor_held(v: &TuiView, pinned: ScrollAnchor) {
    assert!(!v.follow, "resize must not resume following");
    let anchor = visible_reading_anchor(v);
    assert_eq!(
        anchor.target, pinned.target,
        "resize must keep the same message"
    );
    let (region, source_offset) = content_anchor(pinned);
    let (got_region, _) = content_anchor(anchor);
    assert_eq!(got_region, region);
    assert!(
        top_line_covers(v, source_offset),
        "text position {source_offset} left the top row, scroll {}, row {:?}\n{}",
        v.scroll,
        transcript_row(v, 0),
        v.test_backend()
    );
}

fn assert_same_reading(v: &TuiView, pinned: ScrollAnchor, old_scroll: usize) {
    assert_anchor_held(v, pinned);
    assert_ne!(
        v.scroll, old_scroll,
        "resize must not keep visual line {old_scroll}"
    );
}

fn assert_following_bottom(v: &TuiView, bottom: &str, hidden: &str) {
    assert!(v.follow, "rail width change must keep follow");
    assert!(
        transcript_has(v, bottom),
        "bottom {bottom:?} left the transcript\n{}",
        v.test_backend()
    );
    assert!(
        !transcript_has(v, hidden),
        "follow jumped away from the bottom; {hidden:?} is visible\n{}",
        v.test_backend()
    );
}

fn registry_task(command: &str, output: Arc<Mutex<String>>, status: TaskStatus) -> BackgroundTask {
    BackgroundTask::new_test(command.to_string(), 1, output, status)
}

#[test]
fn rail_running_line_uses_the_registry() {
    let tasks = TaskRegistry::new();
    let output = Arc::new(Mutex::new(String::new()));
    let running_id = tasks.insert(registry_task(
        "cargo test\n--lib",
        Arc::clone(&output),
        TaskStatus::Running,
    ));
    let _finished = tasks.insert(registry_task(
        "echo done",
        Arc::new(Mutex::new(String::new())),
        TaskStatus::Exited(0),
    ));
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_running_tasks(&tasks.running_snapshots());
    v.draw().unwrap();
    assert!(
        buffer_has(&v, "cargo test"),
        "registry command first line\n{}",
        v.test_backend()
    );
    assert!(!buffer_has(&v, &running_id), "{}", v.test_backend());
    assert!(!buffer_has(&v, "--lib"), "{}", v.test_backend());
    assert!(!buffer_has(&v, "echo done"), "{}", v.test_backend());
    assert!(rail_is_open(&v), "{}", v.test_backend());

    let draws = v.draw_count;
    *output.lock().expect("output") = "x".repeat(1_000_000);
    v.set_running_tasks(&tasks.running_snapshots());
    v.tick(Instant::now());
    assert_eq!(v.draw_count, draws, "output growth must not redraw");
    v.set_running_tasks(&tasks.running_snapshots());
    v.tick(Instant::now());
    assert_eq!(v.draw_count, draws, "identical list must not redraw");
}

#[test]
fn rail_running_task_clears_after_the_parent_turn() {
    let tasks = TaskRegistry::new();
    let status = Arc::new(Mutex::new(TaskStatus::Running));
    let mut task = registry_task(
        "sleep 5",
        Arc::new(Mutex::new(String::new())),
        TaskStatus::Running,
    );
    task.status = Arc::clone(&status);
    tasks.insert(task);
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_running_tasks(&tasks.running_snapshots());
    v.draw().unwrap();
    assert!(buffer_has(&v, "sleep 5"), "{}", v.test_backend());
    assert!(rail_is_open(&v), "{}", v.test_backend());
    assert!(
        v.needs_frame(),
        "visible running task animates while parent is idle"
    );
    assert!(v.needs_running_task_poll());

    *status.lock().expect("status") = TaskStatus::Exited(0);
    let draws = v.draw_count;
    v.set_running_tasks(&tasks.running_snapshots());
    v.tick(Instant::now());
    assert!(
        !buffer_has(&v, "sleep 5"),
        "exited task leaves on the sample frame\n{}",
        v.test_backend()
    );
    assert!(!buffer_has(&v, "Running"), "{}", v.test_backend());
    assert!(
        !rail_is_open(&v),
        "only content closes the rail\n{}",
        v.test_backend()
    );
    assert_eq!(v.draw_count, draws + 1);
    assert!(!v.needs_running_task_poll());

    let draws = v.draw_count;
    v.set_running_tasks(&tasks.running_snapshots());
    v.tick(Instant::now());
    assert_eq!(v.draw_count, draws, "empty republish must not redraw");
}

fn rail_is_open(v: &TuiView) -> bool {
    v.geometry.transcript_area.width + 31 == v.geometry.footer_area.width
        && v.geometry.transcript_area.width < v.geometry.footer_area.width
}

fn spawn_child_agent(v: &mut TuiView, call_id: &str, agent_id: &str, task: &str) {
    let path = format!("/root/{agent_id}");
    v.apply_event(&SessionEvent::ToolCallPrepared {
        call_id: call_id.into(),
        name: "spawn_agent".into(),
        summary: serde_json::json!({ "message": task, "task_name": agent_id }).to_string(),
        display: None,
    });
    v.apply_event(&SessionEvent::ToolFinished {
        call_id: call_id.into(),
        name: "spawn_agent".into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: "spawn_agent".into(),
        preview: serde_json::json!({
            "task_name": path,
            "status": "running",
        })
        .to_string(),
        preview_truncated: false,
        display: None,
    });
    let mut snapshot = running_agent(task);
    snapshot.session_id = agent_id.to_string();
    snapshot.canonical_path = path;
    snapshot.task_name = agent_id.to_string();
    v.apply_event(&SessionEvent::SubagentUpdated { snapshot });
}

fn child_text(agent_id: &str, text: &str) -> SessionEvent {
    SessionEvent::SubagentTranscript {
        written: None,
        source: None,
        generation: 0,
        agent_id: agent_id.to_string(),
        correlation: shell::AgentEventCorrelation {
            root_session_id: "root-1".into(),
            parent_session_id: Some("root-1".into()),
            session_id: agent_id.to_string(),
            agent_path: format!("/root/{agent_id}"),
            turn_id: None,
            tool_call_id: None,
        },
        event: Box::new(SessionEvent::TextDelta {
            text: text.to_string(),
        }),
    }
}

fn child_prompt(agent_id: &str) -> SessionEvent {
    SessionEvent::SubagentTranscript {
        written: None,
        source: None,
        generation: 0,
        agent_id: agent_id.to_string(),
        correlation: shell::AgentEventCorrelation {
            root_session_id: "root-1".into(),
            parent_session_id: Some("root-1".into()),
            session_id: agent_id.to_string(),
            agent_path: format!("/root/{agent_id}"),
            turn_id: None,
            tool_call_id: None,
        },
        event: Box::new(SessionEvent::PromptStarted {
            prompt_id: format!("prompt-{agent_id}"),
            text: format!("task-{agent_id}"),
            skill_name: None,
        }),
    }
}

#[test]
fn rail_resize_keeps_the_reading_anchor() {
    let mut followed = TuiView::headless_for_test(80, 24);
    fill_users(&mut followed, 40);
    followed.draw().expect("follow draw");
    assert_following_bottom(&followed, "line 39", "line 0");
    assert!(!rail_is_open(&followed));

    set_todos(&mut followed, 1, vec![todo("ship the rail")]);
    followed.draw().expect("rail open");
    assert!(rail_is_open(&followed), "{}", followed.test_backend());
    assert_following_bottom(&followed, "line 39", "line 0");

    set_todos(&mut followed, 2, Vec::new());
    followed.draw().expect("rail close");
    assert!(!rail_is_open(&followed), "{}", followed.test_backend());
    assert_following_bottom(&followed, "line 39", "line 0");

    set_todos(&mut followed, 3, vec![todo("ship the rail")]);
    resize_view(&mut followed, 78, 24);
    assert!(
        rail_is_open(&followed),
        "78 columns open the rail\n{}",
        followed.test_backend()
    );
    assert_following_bottom(&followed, "line 39", "line 0");
    resize_view(&mut followed, 77, 24);
    assert!(
        !rail_is_open(&followed),
        "77 columns keep a single column\n{}",
        followed.test_backend()
    );
    assert_following_bottom(&followed, "line 39", "line 0");
    resize_view(&mut followed, 78, 24);
    assert!(rail_is_open(&followed));
    assert_following_bottom(&followed, "line 39", "line 0");

    let mut reading = TuiView::headless_for_test(80, 24);
    let head = "headword ".repeat(80);
    let tail = " tailword".repeat(80);
    reading.echo_user("Pinned question");
    reading.apply_event(&SessionEvent::TextDelta {
        text: format!("{head}ANCHORTOKEN{tail}"),
    });
    fill_users(&mut reading, 30);
    reading.draw().expect("history draw");
    let (pinned, scroll) = pin_reading(&mut reading, "ANCHORTOKEN");
    set_todos(&mut reading, 1, vec![todo("ship the rail")]);
    reading.draw().expect("narrow draw");
    assert!(rail_is_open(&reading));
    assert_same_reading(&reading, pinned, scroll);
    let narrowed = visible_reading_anchor(&reading);
    let narrow_scroll = reading.scroll;
    set_todos(&mut reading, 2, Vec::new());
    reading.draw().expect("wide draw");
    assert!(!rail_is_open(&reading));
    assert_same_reading(&reading, narrowed, narrow_scroll);

    let widened = visible_reading_anchor(&reading);
    set_todos(&mut reading, 3, vec![todo("ship the rail")]);
    resize_view(&mut reading, 78, 24);
    assert!(rail_is_open(&reading));
    assert_anchor_held(&reading, widened);
    let at_78 = visible_reading_anchor(&reading);
    let at_78_scroll = reading.scroll;
    resize_view(&mut reading, 77, 24);
    assert!(!rail_is_open(&reading));
    assert_same_reading(&reading, at_78, at_78_scroll);

    let mut tools = TuiView::headless_for_test(80, 24);
    tools.apply_event(&SessionEvent::ToolStarted {
        call_id: "keep".into(),
        name: "bash".into(),
        summary: "KEEPTOOL".into(),
        display: None,
    });
    tools.draw().expect("tool draw");
    let tool = tool_id(&tools, "keep");
    let tool_target = InteractionTarget::Member(tool);
    tools.focus = Focus::Scrollback;
    tools.selection = Some(tool_target);
    tools.draw().expect("tool select");
    set_todos(&mut tools, 1, vec![todo("ship the rail")]);
    tools.draw().expect("tool rail");
    assert_eq!(tools.selection, Some(tool_target));
    resize_view(&mut tools, 77, 24);
    assert_eq!(
        tools.selection,
        Some(tool_target),
        "77 columns must keep the tool row"
    );
    resize_view(&mut tools, 78, 24);
    assert_eq!(tools.selection, Some(tool_target));

    let mut agents = TuiView::headless_for_test(80, 24);
    spawn_child_agent(&mut agents, "spawn-a", "agent-a", "alpha task");
    spawn_child_agent(&mut agents, "spawn-b", "agent-b", "beta task");
    agents.draw().expect("rows");
    let agent_a = entry_id_of(
        &agents,
        |entry| matches!(entry, TranscriptEntry::SubagentRow { agent_id, .. } if agent_id == "/root/agent-a"),
    );
    let row_target = InteractionTarget::Member(agent_a);
    agents.focus = Focus::Scrollback;
    agents.selection = Some(row_target);
    agents.draw().expect("row select");
    resize_view(&mut agents, 77, 24);
    assert_eq!(agents.selection, Some(row_target));
    assert!(agents.subagent_view_stack.is_empty());
    assert_eq!(agents.subagent_open_request(), None);
    resize_view(&mut agents, 80, 24);
    assert_eq!(agents.selection, Some(row_target));
    assert!(agents.subagent_view_stack.is_empty());

    let mut child = TuiView::headless_for_test(80, 24);
    spawn_child_agent(&mut child, "spawn-a", "agent-a", "alpha task");
    spawn_child_agent(&mut child, "spawn-b", "agent-b", "beta task");
    child.apply_event(&child_prompt("agent-a"));
    let mut body = "beforeword ".repeat(80);
    body.push_str("CHILDANCHOR ");
    body.push_str(&"afterword ".repeat(160));
    body.push_str("CHILDTAIL");
    child.apply_event(&child_text("agent-a", &body));
    child.apply_event(&child_prompt("agent-b"));
    child.apply_event(&child_text("agent-b", "CHILD-B-ONLY"));
    child.subagent_open_request = Some("/root/agent-a".into());
    child.draw().expect("open child");
    assert!(!child.subagent_view_stack.is_empty());
    assert!(
        transcript_has(&child, "CHILDTAIL"),
        "open child should follow its own tail\n{}",
        child.test_backend()
    );
    assert!(!transcript_has(&child, "CHILD-B-ONLY"));
    assert!(
        !transcript_has(&child, "CHILDANCHOR"),
        "open child is not pinned to its tail\n{}",
        child.test_backend()
    );
    resize_view(&mut child, 77, 24);
    assert!(
        transcript_has(&child, "CHILDTAIL"),
        "follow must stay on the open child's tail\n{}",
        child.test_backend()
    );
    assert!(
        !transcript_has(&child, "CHILD-B-ONLY"),
        "rewrap opened a different child\n{}",
        child.test_backend()
    );
    assert!(!transcript_has(&child, "CHILDANCHOR"));
    resize_view(&mut child, 80, 24);
    assert!(transcript_has(&child, "CHILDTAIL"));
    assert!(!transcript_has(&child, "CHILD-B-ONLY"));

    child.focus = Focus::Scrollback;
    assert!(child.handle_crossterm(key_code(KeyCode::Home)).is_none());
    child.draw().expect("child home");
    for _ in 0..80 {
        if transcript_row(&child, 1).contains("CHILDANCHOR") {
            break;
        }
        assert!(child.handle_crossterm(key_code(KeyCode::Down)).is_none());
        child.draw().expect("child line");
    }
    assert!(
        transcript_row(&child, 1).contains("CHILDANCHOR"),
        "failed to reach the child anchor\n{}",
        child.test_backend()
    );
    resize_view(&mut child, 77, 24);
    assert!(
        transcript_row(&child, 1).contains("CHILDANCHOR"),
        "child rewrap kept the visual line, not the text\n{}",
        child.test_backend()
    );
    assert!(!transcript_has(&child, "CHILD-B-ONLY"));
    assert!(!child.subagent_view_stack.is_empty());
    resize_view(&mut child, 78, 24);
    let child_top = transcript_row(&child, 1);
    let child_next = transcript_row(&child, 2);
    assert!(
        child_top.contains("CHILDANCHOR") || child_next.contains("CHILDANCHOR"),
        "78-column rail must keep the child text position\n{}",
        child.test_backend()
    );
    assert!(
        child_top.contains("beforeword") || child_top.contains("CHILDANCHOR"),
        "78-column rail jumped off the anchored child line\n{}",
        child.test_backend()
    );
    assert!(!transcript_has(&child, "CHILD-B-ONLY"));
}

#[tokio::test]
async fn rail_resize_drops_a_stale_text_selection_without_copying() {
    let clipboard = MemoryClipboard::new();
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_clipboard(Arc::clone(&clipboard) as Arc<dyn Clipboard>);
    v.echo_user("alpha beta gamma");
    v.draw().expect("text draw");
    assert!(!rail_is_open(&v));
    let row = find_row(&v, "alpha beta gamma").expect("user row");
    let start = content_x(&v).saturating_add(2);
    let end = start + 4;
    assert!(v.handle_crossterm(mouse_down(start, row)).is_none());
    assert!(v.handle_crossterm(mouse_drag(end, row)).is_none());
    assert!(v.transcript_selection().is_some());

    spawn_child_agent(&mut v, "spawn-a", "agent-a", "alpha task");
    spawn_child_agent(&mut v, "spawn-b", "agent-b", "beta task");
    v.apply_event(&child_prompt("agent-a"));
    v.apply_event(&child_text("agent-a", "CHILD-A-ONLY"));
    v.apply_event(&child_prompt("agent-b"));
    v.apply_event(&child_text("agent-b", "CHILD-B-ONLY"));
    v.draw().expect("rail opens under the drag");
    assert!(rail_is_open(&v), "{}", v.test_backend());
    assert!(
        v.text_selection.is_none(),
        "a width change must drop the text selection"
    );

    let agent_row = find_row(&v, "alpha task").expect("subagent row");
    let agent_x = column_of(&v, agent_row, "alpha task");
    assert!(v.handle_crossterm(mouse_drag(agent_x, agent_row)).is_none());
    assert!(v.handle_crossterm(mouse_up(agent_x, agent_row)).is_none());
    v.tick(Instant::now());
    tokio::time::sleep(Duration::from_millis(20)).await;
    v.tick(Instant::now());

    assert_eq!(v.copy_in_flight, 0);
    assert!(
        clipboard.texts().is_empty(),
        "mouse-up after a width change copied {:?}",
        clipboard.texts()
    );
    assert_eq!(v.subagent_open_request(), None);
    assert!(
        v.subagent_view_stack.is_empty(),
        "mouse-up opened a subagent"
    );
    assert!(v.text_selection.is_none());

    v.draw().expect("settled layout");
    let row = find_row(&v, "alpha beta gamma").expect("rewrapped user row");
    let start = content_x(&v).saturating_add(2);
    let end = start + 4;
    assert!(v.handle_crossterm(mouse_down(start, row)).is_none());
    assert!(v.handle_crossterm(mouse_drag(end, row)).is_none());
    assert!(v.handle_crossterm(mouse_up(end, row)).is_none());
    wait_clipboard(&mut v, &clipboard, 1).await;
    assert_eq!(clipboard.texts(), vec!["alpha".to_string()]);
    assert!(v.subagent_view_stack.is_empty());
    assert_eq!(v.subagent_open_request(), None);
}

/// Lines after `TAILANCHOR` fill the open-rail body: stable rows, one gap,
/// and a block that drops two wraps when the transcript widens to 73 columns.
/// That is the gap between `total - old_body` and `total - new_body`.
fn near_tail_child_body(body_rows: usize, width: usize) -> String {
    let wrapped_rows = 6;
    let short_after = body_rows.saturating_sub(wrapped_rows + 1);
    let mut body = String::new();
    for i in 0..30 {
        body.push_str(&format!("p{i:02}\n"));
    }
    body.push_str("TAILANCHOR\n");
    for i in 0..short_after {
        body.push_str(&format!("z{i:02}\n"));
    }
    let cols = width.saturating_mul(wrapped_rows).saturating_sub(1);
    body.push_str(&"a".repeat(cols));
    body
}

#[test]
fn rail_resize_keeps_a_near_tail_child_anchor() {
    let mut child = TuiView::headless_for_test(78, 24);
    set_todos(&mut child, 1, vec![todo("ship the rail")]);
    spawn_child_agent(&mut child, "spawn-a", "agent-a", "alpha task");
    child.draw().expect("rail draw");
    assert!(
        rail_is_open(&child),
        "78 columns open the rail\n{}",
        child.test_backend()
    );
    assert_eq!(
        child.geometry.transcript_area.width, 43,
        "open-rail wrap width"
    );
    let tall = child.geometry.transcript_area.height;
    let body_rows = usize::from(child.page.saturating_sub(1));
    assert!(
        body_rows > 8,
        "need room after the anchor, page {} height {tall}",
        child.page
    );
    let body = near_tail_child_body(body_rows, 43);
    child.apply_event(&child_text("agent-a", &body));
    child.subagent_open_request = Some("/root/agent-a".into());
    child.draw().expect("open child");
    assert!(!child.subagent_view_stack.is_empty());
    assert_eq!(child.geometry.transcript_area.height, tall);

    child.focus = Focus::Scrollback;
    assert!(child.handle_crossterm(key_code(KeyCode::Home)).is_none());
    child.draw().expect("child home");
    for _ in 0..80 {
        if transcript_row(&child, 1).contains("TAILANCHOR") {
            break;
        }
        assert!(
            !child.child_is_following(),
            "reached the tail before TAILANCHOR\n{}",
            child.test_backend()
        );
        assert!(child.handle_crossterm(key_code(KeyCode::Down)).is_none());
        child.draw().expect("child line");
    }
    assert!(
        transcript_row(&child, 1).contains("TAILANCHOR"),
        "anchor is not on the first body row\n{}",
        child.test_backend()
    );
    assert!(
        !child.child_is_following(),
        "near-tail read must not follow"
    );
    let source = child
        .child_anchor_source_offset()
        .expect("child reading anchor");
    assert!(
        child.child_top_covers(source),
        "pinned source {source} is not on the top row, row {:?}\n{}",
        transcript_row(&child, 1),
        child.test_backend()
    );

    resize_view(&mut child, 77, 24);
    assert!(
        !rail_is_open(&child),
        "77 columns keep a single column\n{}",
        child.test_backend()
    );
    assert!(
        child.geometry.transcript_area.height < tall,
        "the todo card must shorten the transcript, was {tall} now {}",
        child.geometry.transcript_area.height
    );
    assert!(!child.child_is_following(), "resize resumed following");
    assert!(
        child.child_top_covers(source),
        "top row lost source {source} after the rail closed, row {:?}\n{}",
        transcript_row(&child, 1),
        child.test_backend()
    );
}

fn rail_column(v: &TuiView, y: u16, needle: &str) -> u16 {
    let x = column_of(v, y, needle);
    assert!(
        x >= v.geometry.transcript_area.right(),
        "{needle:?} at ({x}, {y}) is not in the rail\n{}",
        v.test_backend()
    );
    x
}

#[test]
fn rail_wheel_over_subagents_scrolls_the_transcript() {
    let mut v = TuiView::headless_for_test(80, 24);
    fill_users(&mut v, 40);
    show_todos(
        &mut v,
        (0..7).map(|idx| todo(&format!("task {idx}"))).collect(),
    );
    v.subagents = vec![running_agent("Implement Task 5")];
    v.draw().expect("rail");
    assert!(rail_is_open(&v), "{}", v.test_backend());
    assert!(v.follow);
    let title_y = find_row(&v, "Subagents").expect("subagent title");
    let title_x = rail_column(&v, title_y, "Subagents");
    let todo_scroll = v.todo_scroll;
    let before = v.scroll;
    assert!(v
        .handle_crossterm(mouse_scroll(title_x, title_y, false))
        .is_none());
    assert!(
        !v.follow,
        "a wheel on Subagents must leave follow, like the transcript"
    );
    assert!(
        v.scroll < before,
        "a wheel on Subagents must scroll the transcript, before {before} now {}",
        v.scroll
    );
    assert_eq!(v.todo_scroll, todo_scroll);
    assert!(!v.todo_scroll_manual);

    let separator_x = v.geometry.transcript_area.right();
    let scrolled = v.scroll;
    assert!(v
        .handle_crossterm(mouse_scroll(separator_x, title_y, false))
        .is_none());
    assert!(
        v.scroll < scrolled,
        "the separator must scroll the transcript too"
    );
    assert_eq!(v.todo_scroll, todo_scroll);

    let card_y = find_row(&v, "task 0").expect("todo card");
    let beside_card = v.scroll;
    assert!(v
        .handle_crossterm(mouse_scroll(separator_x, card_y, false))
        .is_none());
    assert!(
        v.scroll < beside_card,
        "the separator beside the todo card must scroll the transcript"
    );
    assert_eq!(
        v.todo_scroll, todo_scroll,
        "the separator is not the todo card"
    );

    let blank_x = separator_x.saturating_add(2);
    let blank_y = v.geometry.input_area.y;
    let beside_input = v.scroll;
    assert!(v
        .handle_crossterm(mouse_scroll(blank_x, blank_y, false))
        .is_none());
    assert!(
        v.scroll < beside_input,
        "blank rail space must scroll the transcript"
    );
    assert_eq!(v.todo_scroll, todo_scroll);
    assert!(!v.todo_scroll_manual);

    let parent_scroll = v.scroll;
    let parent_follow = v.follow;
    v.apply_event(&child_prompt("agent-1"));
    v.apply_event(&child_text("agent-1", &"child line\n".repeat(80)));
    v.subagent_open_request = Some("/root/agent-1".into());
    v.draw().expect("child");
    assert!(!v.subagent_view_stack.is_empty());
    assert!(v.child_is_following());
    let title_y = find_row(&v, "Subagents").expect("subagent title beside the child");
    let title_x = rail_column(&v, title_y, "Subagents");
    assert!(v
        .handle_crossterm(mouse_scroll(title_x, title_y, false))
        .is_none());
    assert_eq!(
        v.scroll, parent_scroll,
        "a rail wheel must not scroll the parent under an open child"
    );
    assert_eq!(v.follow, parent_follow);
    assert!(
        !v.child_is_following(),
        "a rail wheel must use the child transcript scroll"
    );
    assert_eq!(v.todo_scroll, todo_scroll);
    assert!(!v.todo_scroll_manual);
    assert_eq!(v.subagent_open_request(), None);
}

fn left_of_rail(v: &TuiView, needle: &str) -> (u16, u16) {
    let rail = v.geometry.transcript_area.right();
    for y in 0..v.height {
        let row = buffer_row(v, y);
        if let Some(offset) = row.find(needle) {
            let x = offset as u16;
            if x < rail {
                return (x, y);
            }
        }
    }
    panic!("no left-column {needle:?}\n{}", v.test_backend());
}

#[test]
fn rail_press_never_selects_even_if_the_rail_closes() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_user("alpha beta gamma");
    spawn_child_agent(&mut v, "spawn-a", "alpha-task", "alpha task");
    v.draw().expect("rail");
    assert!(rail_is_open(&v), "{}", v.test_backend());
    let (left_x, row_y) = left_of_rail(&v, "alpha-task");
    let rail_x = v.geometry.transcript_area.right().saturating_add(2);

    assert!(v.handle_crossterm(mouse_down(rail_x, row_y)).is_none());
    assert!(v.handle_crossterm(mouse_drag(left_x, row_y)).is_none());
    assert!(v.handle_crossterm(mouse_up(left_x, row_y)).is_none());
    assert_eq!(v.focus, Focus::Input);
    assert!(v.selection.is_none());
    assert!(v.text_selection.is_none());
    assert_eq!(v.copy_in_flight, 0);
    assert_eq!(v.subagent_open_request(), None);
    assert!(v.subagent_view_stack.is_empty());

    assert!(v.handle_crossterm(mouse_down(rail_x, row_y)).is_none());
    assert!(v.handle_crossterm(mouse_up(rail_x, row_y)).is_none());
    assert!(v.handle_crossterm(mouse_down(rail_x, row_y)).is_none());
    assert!(v.handle_crossterm(mouse_up(rail_x, row_y)).is_none());
    assert_eq!(v.focus, Focus::Input);
    assert!(
        v.selection.is_none(),
        "a second rail press selected {:?}",
        v.selection
    );
    assert_eq!(
        v.subagent_open_request(),
        None,
        "a rail press opened a subagent"
    );
    assert!(v.subagent_view_stack.is_empty());

    let generation = v.scrollback.generation();
    v.text_selection = Some(TextSelectionState {
        selection: Some(TextSelection {
            anchor: TextPoint { line: 0, column: 0 },
            head: TextPoint { line: 0, column: 4 },
        }),
        generation,
        ..Default::default()
    });
    assert!(v.handle_crossterm(mouse_down(rail_x, row_y)).is_none());
    assert!(v.handle_crossterm(mouse_drag(left_x, row_y)).is_none());
    assert!(v.handle_crossterm(mouse_up(left_x, row_y)).is_none());
    let kept = v
        .text_selection
        .expect("a rail press must not clear or copy an existing selection");
    let selection = kept.selection.expect("active selection");
    assert_eq!(selection.anchor.column, 0);
    assert_eq!(selection.head.column, 4);
    assert_eq!(v.copy_in_flight, 0);
    assert_eq!(v.focus, Focus::Input);
    assert_eq!(v.subagent_open_request(), None);

    v.text_selection = None;
    v.draw().expect("redraw");
    let (_, row_y) = left_of_rail(&v, "alpha-task");
    let rail_x = v.geometry.transcript_area.right().saturating_add(2);
    assert!(v.handle_crossterm(mouse_down(rail_x, row_y)).is_none());
    v.subagents.clear();
    v.draw().expect("close the rail under the press");
    assert!(!rail_is_open(&v), "{}", v.test_backend());
    let (left_x, row_y) = left_of_rail(&v, "alpha-task");
    assert!(v.handle_crossterm(mouse_drag(left_x, row_y)).is_none());
    assert!(v.handle_crossterm(mouse_up(left_x, row_y)).is_none());
    assert_eq!(v.focus, Focus::Input);
    assert!(
        v.selection.is_none(),
        "release after the rail closed selected"
    );
    assert!(v.text_selection.is_none());
    assert_eq!(v.copy_in_flight, 0);
    assert_eq!(v.subagent_open_request(), None);
    assert!(v.subagent_view_stack.is_empty());
}

#[tokio::test]
async fn rail_drag_from_the_transcript_clamps_at_the_rail() {
    let clipboard = MemoryClipboard::new();
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_clipboard(Arc::clone(&clipboard) as Arc<dyn Clipboard>);
    v.echo_user("alpha beta gamma");
    spawn_child_agent(&mut v, "spawn-a", "alpha-task", "alpha task");
    v.draw().expect("rail");
    assert!(rail_is_open(&v), "{}", v.test_backend());
    let row = find_row(&v, "alpha beta gamma").expect("user row");
    let start = content_x(&v).saturating_add(2);
    let edge = v.geometry.transcript_area.right().saturating_sub(1);
    assert!(edge > start);

    assert!(v.handle_crossterm(mouse_down(start, row)).is_none());
    assert!(v.handle_crossterm(mouse_drag(edge, row)).is_none());
    assert!(v.handle_crossterm(mouse_up(edge, row)).is_none());
    wait_clipboard(&mut v, &clipboard, 1).await;
    let clamped = clipboard.texts()[0].clone();
    assert!(clamped.contains("alpha"), "{clamped}");
    assert!(!clamped.contains("Subagents"), "{clamped}");
    assert!(!clamped.contains("Implement"), "{clamped}");
    assert_eq!(v.subagent_open_request(), None);

    let rail_x = v.geometry.transcript_area.right().saturating_add(8);
    assert!(v.handle_crossterm(mouse_down(start, row)).is_none());
    assert!(v.handle_crossterm(mouse_drag(rail_x, row)).is_none());
    assert!(v.handle_crossterm(mouse_up(rail_x, row)).is_none());
    wait_clipboard(&mut v, &clipboard, 2).await;
    assert_eq!(
        clipboard.texts()[1],
        clamped,
        "dragging into the rail must copy the clamped left text"
    );
    assert!(!clipboard.texts()[1].contains("Subagents"));
    assert_eq!(v.subagent_open_request(), None);
    assert!(v.subagent_view_stack.is_empty());

    let end = start + "alpha beta gamma".len() as u16 - 1;
    let copies = clipboard.texts().len();
    assert!(v.handle_crossterm(mouse_down(end, row)).is_none());
    assert!(v.handle_crossterm(mouse_drag(rail_x, row)).is_none());
    assert!(v.handle_crossterm(mouse_up(rail_x, row)).is_none());
    v.tick(Instant::now());
    tokio::time::sleep(Duration::from_millis(20)).await;
    v.tick(Instant::now());
    assert_eq!(
        clipboard.texts().len(),
        copies,
        "an empty clamped selection must not copy {:?}",
        clipboard.texts()
    );
    assert!(v.text_selection.is_none());

    let (_, agent_y) = left_of_rail(&v, "alpha-task");
    assert!(v.handle_crossterm(mouse_down(start, row)).is_none());
    assert!(v.handle_crossterm(mouse_drag(rail_x, agent_y)).is_none());
    assert!(v.handle_crossterm(mouse_up(rail_x, agent_y)).is_none());
    v.tick(Instant::now());
    assert_eq!(v.subagent_open_request(), None);
    assert!(v.subagent_view_stack.is_empty());
    if clipboard.texts().len() > copies {
        assert!(
            !clipboard.texts().last().unwrap().contains("Subagents"),
            "release on the rail copied rail text {:?}",
            clipboard.texts()
        );
    }
}

#[test]
fn rail_modal_keeps_hits_in_the_left_column() {
    let mut v = TuiView::headless_for_test(80, 24);
    fill_users(&mut v, 20);
    show_todos(&mut v, vec![todo("ship the rail")]);
    v.subagents = vec![running_agent("Implement Task 5")];
    v.overlay(OverlayCommand::Open(OverlayOpen::Help {
        session_id: "sess-rail".into(),
    }));
    v.draw().expect("modal over the rail");
    assert!(rail_is_open(&v), "{}", v.test_backend());
    assert!(v.overlays.help.is_some());
    let rail_x = v.geometry.rail_area.x;
    let popup = v.overlays.modal_chrome.popup_area.expect("help popup");
    assert!(
        popup.right() <= rail_x,
        "the help popup must stay left of the rail, popup {popup:?} rail {rail_x}"
    );
    let selected = v.overlays.modal_list.selected;
    let hit = v
        .geometry
        .modal_row_hits
        .iter()
        .find(|(idx, rect, _)| *idx != selected && rect.right() <= rail_x)
        .cloned()
        .expect("a modal row in the left column");
    let x = hit.1.x;
    let y = hit.1.y;
    assert!(
        hit.1.contains(Position::new(x, y)),
        "hit {:?} does not contain column {x}",
        hit.1
    );
    assert_ne!(
        v.test_backend().buffer()[(x, y)].symbol(),
        "│",
        "the rail must not paint over the modal\n{}",
        v.test_backend()
    );
    let scroll = v.scroll;
    let follow = v.follow;
    let todo_scroll = v.todo_scroll;
    assert!(v.handle_crossterm(mouse_down(x, y)).is_none());
    assert!(v.handle_crossterm(mouse_up(x, y)).is_none());
    assert!(v.overlays.help.is_some(), "the modal click fell through");
    assert_eq!(v.overlays.modal_list.selected, hit.0);
    assert_eq!(v.focus, Focus::Input);
    assert!(v.selection.is_none());
    assert_eq!(v.scroll, scroll);
    assert_eq!(v.todo_scroll, todo_scroll);

    assert!(v.handle_crossterm(mouse_scroll(x, y, true)).is_none());
    assert_eq!(v.scroll, scroll, "a modal wheel scrolled the transcript");
    assert_eq!(v.follow, follow);
    assert_eq!(v.todo_scroll, todo_scroll);
    assert!(v.overlays.help.is_some());
    assert_ne!(
        v.overlays.modal_list.selected, hit.0,
        "the wheel did not stay on the modal list"
    );

    assert!(v.handle_crossterm(mouse_down(x, y)).is_none());
    assert!(v.modal_pointer_capture);
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(v.overlays.help.is_none());
    v.draw().expect("modal closed");
    assert!(rail_is_open(&v));
    assert!(v.handle_crossterm(mouse_up(x, y)).is_none());
    assert_eq!(v.focus, Focus::Input);
    assert!(
        v.selection.is_none(),
        "mouse-up replayed onto the column after the modal closed"
    );
    assert_eq!(v.scroll, scroll);
    assert_eq!(v.todo_scroll, todo_scroll);

    let (_, row_y) = left_of_rail(&v, "line 19");
    let rail_press_x = v.geometry.transcript_area.right().saturating_add(2);
    assert!(v
        .handle_crossterm(mouse_down(rail_press_x, row_y))
        .is_none());
    assert!(v.handle_crossterm(mouse_up(rail_press_x, row_y)).is_none());
    assert_eq!(v.focus, Focus::Input);
    assert!(
        v.selection.is_none(),
        "after the modal closed, a rail press used a stale hit"
    );
    assert_eq!(v.todo_scroll, todo_scroll);
}

fn painted_rail_rows(v: &TuiView) -> Vec<String> {
    let rail = v.geometry.rail_area;
    if rail.width < 2 || rail.height == 0 {
        return Vec::new();
    }
    let start = usize::from(rail.x.saturating_add(2));
    let mut rows = Vec::new();
    for y in rail.y..rail.bottom() {
        let row = buffer_row(v, y);
        let text: String = row.chars().skip(start).collect();
        let trimmed = text.trim_end();
        if !trimmed.is_empty() {
            rows.push(trimmed.to_string());
        }
    }
    rows
}

fn rail_plan(
    height: u16,
    todo_hidden: bool,
    subagents: &[tools::AgentSnapshot],
    todos: &[TodoItem],
    changes: &TurnDiffSnapshot,
    running: &[tools::RunningTaskSnapshot],
) -> crate::tui::rail::RailFrame {
    use crate::tui::rail::{plan_rail, RailInput};

    plan_rail(&RailInput {
        height,
        todo_hidden,
        subagents,
        todos,
        changes,
        running,
        subagent_group: &Default::default(),
        task_group: &Default::default(),
        task_snapshot: None,
    })
}

fn rail_plan_changes(frame: &crate::tui::rail::RailFrame) -> Option<crate::tui::rail::RailChanges> {
    use crate::tui::rail::RailBlock;

    frame.blocks.iter().find_map(|block| match block {
        RailBlock::Changes(changes) => Some(*changes),
        _ => None,
    })
}

#[test]
fn rail_reclaims_terminal_only_space_and_still_shows_changes() {
    use crate::tui::rail::RailTodoMode;

    let mut done = running_agent("completed task should hide");
    done.status = AgentStatus::Completed;
    let remembered = vec![FileChangeSnapshot {
        path: "secret.rs".to_string(),
        status: FileChangeStatus::Added,
        additions: Some(4),
        deletions: Some(1),
    }];
    let mut view = TuiView::headless_for_test(80, 24);
    view.subagents = vec![done.clone()];
    view.changes = changes_snapshot(ChangesAvailability::Ready, Vec::new());
    view.set_running_tasks(&[]);
    view.draw().unwrap();
    assert!(!rail_is_open(&view), "{}", view.test_backend());
    assert!(!buffer_has(&view, "/subagents"), "{}", view.test_backend());
    assert!(!buffer_has(&view, "Changes"), "{}", view.test_backend());
    assert!(!buffer_has(&view, "Running"), "{}", view.test_backend());
    assert!(
        !buffer_has(&view, "completed task should hide"),
        "{}",
        view.test_backend()
    );
    view.subagents.clear();

    let statuses = [
        (ChangesAvailability::Loading, "Changes loading"),
        (ChangesAvailability::Unavailable, "Changes unavailable"),
    ];
    for (availability, label) in statuses {
        view.changes = changes_snapshot(availability, remembered.clone());
        view.draw().unwrap();
        assert!(
            rail_is_open(&view),
            "{label} must open the wide rail\n{}",
            view.test_backend()
        );
        assert_eq!(
            view.geometry.transcript_area.width,
            45,
            "{}",
            view.test_backend()
        );
        assert_eq!(
            view.geometry.footer_area.width,
            76,
            "{}",
            view.test_backend()
        );
        assert!(
            view.geometry.rail_area.height > 1,
            "{label} is one content row inside the column, not a one-row rail"
        );
        assert_eq!(
            painted_rail_rows(&view),
            vec![label.to_string()],
            "{label} must be the only rail line\n{}",
            view.test_backend()
        );
        assert!(!buffer_has(&view, "secret.rs"), "{}", view.test_backend());
        assert!(!buffer_has(&view, "+4 -1"), "{}", view.test_backend());

        let todos = vec![todo("ship the rail")];
        let open = rail_plan(4, false, &[], &todos, &view.changes, &[]);
        assert!(!open.closed);
        assert_eq!(open.todo, RailTodoMode::Card);
        assert_eq!(open.todo_rows, 3);
        assert!(!open.separate_blocks);
        assert_eq!(
            rail_plan_changes(&open),
            Some(crate::tui::rail::RailChanges::Status(label))
        );
        assert_eq!(open.occupied_rows(), 4);

        let squeezed = rail_plan(3, false, &[], &todos, &view.changes, &[]);
        assert!(!squeezed.closed);
        assert_eq!(squeezed.todo, RailTodoMode::Summary);
        assert_eq!(
            rail_plan_changes(&squeezed),
            Some(crate::tui::rail::RailChanges::Status(label))
        );
        assert_eq!(squeezed.occupied_rows(), 2);

        let one = rail_plan(1, false, &[], &[], &view.changes, &[]);
        assert!(!one.closed);
        assert_eq!(one.todo, RailTodoMode::Absent);
        assert_eq!(
            rail_plan_changes(&one),
            Some(crate::tui::rail::RailChanges::Status(label))
        );
        assert_eq!(one.occupied_rows(), 1);

        let none = rail_plan(0, false, &[], &[], &view.changes, &[]);
        assert!(none.closed);
        assert!(none.blocks.is_empty());
        assert_eq!(none.occupied_rows(), 0);
    }

    view.changes = changes_snapshot(ChangesAvailability::Ready, Vec::new());
    view.draw().unwrap();
    assert!(!rail_is_open(&view), "{}", view.test_backend());
    assert_eq!(view.geometry.rail_area.width, 0);
    assert_eq!(view.geometry.rail_area.height, 0);

    let empty = changes_snapshot(ChangesAvailability::Ready, Vec::new());
    let closed = rail_plan(24, false, &[done], &[], &empty, &[]);
    assert!(closed.closed);
    assert_eq!(closed.todo, RailTodoMode::Absent);
    assert_eq!(closed.occupied_rows(), 0);
}

#[tokio::test]
async fn drag_inside_long_child_keeps_the_visible_row_and_scrolls_only_the_child() {
    let mut v = TuiView::headless_for_test(80, 24);
    let c = MemoryClipboard::new();
    v.set_clipboard(c.clone());
    fill_users(&mut v, 40);
    spawn_child_agent(&mut v, "spawn-a", "agent-a", "alpha task");
    v.draw().unwrap();
    let parent = v.scroll;
    let content = (0..70)
        .map(|i| format!("child-{i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    v.apply_event(&child_text("agent-a", &content));
    v.subagent_open_request = Some("/root/agent-a".into());
    v.draw().unwrap();
    let y = find_row(&v, "child-68").unwrap();
    let x = column_of(&v, y, "child-68");
    v.handle_crossterm(mouse_down(x + 7, y));
    v.draw().unwrap();
    assert_eq!(
        find_row(&v, "child-68"),
        Some(y),
        "click must not reveal the start of a long answer"
    );
    let top = v.geometry.transcript_area.y + 1;
    let previous = buffer_row(&v, top);
    v.handle_crossterm(mouse_drag(x, top));
    v.tick(Instant::now() + Duration::from_millis(120));
    assert_ne!(buffer_row(&v, top), previous);
    assert_eq!(v.scroll, parent);
    v.handle_crossterm(mouse_up(x, top));
    wait_clipboard(&mut v, &c, 1).await;
    let text = &c.texts()[0];
    assert!(
        text.ends_with("child-68") && text.lines().all(|line| line.starts_with("child-")),
        "{text}"
    );
}

#[tokio::test]
async fn selection_child_uses_its_own_scrollback_and_highlights() {
    let mut v = TuiView::headless_for_test(80, 24);
    let c = MemoryClipboard::new();
    v.set_clipboard(c.clone());
    v.echo_user("hidden parent");
    spawn_child_agent(&mut v, "spawn-a", "agent-a", "alpha task");
    v.draw().unwrap();
    v.apply_event(&child_text("agent-a", "HELLO-CHILD"));
    v.subagent_open_request = Some("/root/agent-a".into());
    v.draw().unwrap();
    let y = find_row(&v, "HELLO-CHILD").unwrap();
    let x = column_of(&v, y, "HELLO-CHILD");
    v.handle_crossterm(mouse_down(x, y));
    v.handle_crossterm(mouse_drag(x + 4, y));
    v.draw().unwrap();
    assert!(v.test_backend().buffer()[(x, y)]
        .modifier
        .contains(Modifier::REVERSED));
    v.handle_crossterm(mouse_up(x + 4, y));
    wait_clipboard(&mut v, &c, 1).await;
    assert_eq!(c.texts(), ["HELLO"]);
    v.close_subagent_view();
    assert!(v.text_selection.is_none());
}

#[test]
fn rail_child_view_keeps_the_parent_column() {
    let mut view = TuiView::headless_for_test(80, 24);
    fill_users(&mut view, 40);
    show_todos(&mut view, vec![todo("parent todo")]);
    view.subagents = vec![running_agent("parent task")];
    view.changes = changes_snapshot(
        ChangesAvailability::Ready,
        vec![FileChangeSnapshot {
            path: "parent-kept.rs".to_string(),
            status: FileChangeStatus::Modified,
            additions: Some(4),
            deletions: Some(1),
        }],
    );
    view.changes.parent_session_id = "parent-session".to_string();
    view.set_running_tasks(&[tools::RunningTaskSnapshot {
        id: "task-parent".to_string(),
        command: "cargo test".to_string(),
        started_at_ms: 0,
    }]);
    view.draw().expect("parent rail");
    assert!(rail_is_open(&view), "{}", view.test_backend());
    assert!(buffer_has(&view, "parent task"), "{}", view.test_backend());
    assert!(buffer_has(&view, "parent todo"), "{}", view.test_backend());
    assert!(buffer_has(&view, "🗋 1 • +4 -1"), "{}", view.test_backend());
    assert!(buffer_has(&view, "cargo test"), "{}", view.test_backend());
    let parent_subagents = view.subagents.clone();
    let parent_todos = view.todos.clone();
    let parent_changes = view.changes.clone();
    let parent_running = view.running.clone();
    assert!(!view.todo_hidden);

    let mut child_agent = running_agent("child task should stay off the rail");
    child_agent.session_id = "agent-1".to_string();
    child_agent.canonical_path = "/root/agent-1".to_string();
    view.apply_event(&SessionEvent::SubagentTranscript {
        written: None,
        source: None,
        generation: 0,
        agent_id: "agent-1".into(),
        correlation: shell::AgentEventCorrelation {
            root_session_id: "root-1".into(),
            parent_session_id: Some("root-1".into()),
            session_id: "agent-1".into(),
            agent_path: "/root/agent-1".into(),
            turn_id: None,
            tool_call_id: None,
        },
        event: Box::new(SessionEvent::SubagentUpdated {
            snapshot: child_agent,
        }),
    });
    view.apply_event(&SessionEvent::SubagentTranscript {
        written: None,
        source: None,
        generation: 0,
        agent_id: "agent-1".into(),
        correlation: shell::AgentEventCorrelation {
            root_session_id: "root-1".into(),
            parent_session_id: Some("root-1".into()),
            session_id: "agent-1".into(),
            agent_path: "/root/agent-1".into(),
            turn_id: None,
            tool_call_id: None,
        },
        event: Box::new(SessionEvent::TodosUpdated {
            items: vec![todo("child-only todo")],
            prompt_text: String::new(),
            generation: 9,
        }),
    });
    view.apply_event(&child_prompt("agent-1"));
    let mut body = String::new();
    for index in 0..60 {
        body.push_str(&format!("CHILD{index:02}\n"));
    }
    body.push_str("CHILDTAIL");
    view.apply_event(&child_text("agent-1", &body));
    view.subagent_open_request = Some("/root/agent-1".into());
    view.draw().expect("open child");
    assert!(!view.subagent_view_stack.is_empty());
    assert!(view.child_is_following());
    assert!(
        transcript_has(&view, "CHILDTAIL"),
        "the child transcript should be on screen\n{}",
        view.test_backend()
    );
    assert!(
        !transcript_has(&view, "line 39"),
        "the open child replaced the parent transcript\n{}",
        view.test_backend()
    );
    let rail = painted_rail_rows(&view);
    assert!(
        rail.iter().any(|row| row.contains("Subagents")),
        "parent subagents left the rail: {rail:?}\n{}",
        view.test_backend()
    );
    assert!(
        rail.iter().any(|row| row.contains("parent task")),
        "parent task left the rail: {rail:?}\n{}",
        view.test_backend()
    );
    assert!(
        rail.iter().any(|row| row.contains("parent todo")),
        "parent todos left the rail: {rail:?}\n{}",
        view.test_backend()
    );
    assert!(
        rail.iter().any(|row| row.contains("🗋 1 •")),
        "parent changes summary left the rail: {rail:?}\n{}",
        view.test_backend()
    );
    assert!(
        rail.iter().any(|row| row.contains("+4 -1")),
        "parent totals left the rail: {rail:?}\n{}",
        view.test_backend()
    );
    assert!(
        rail.iter().any(|row| row.contains("Background Tasks")),
        "parent running tasks left the rail: {rail:?}\n{}",
        view.test_backend()
    );
    assert!(
        rail.iter().any(|row| row.contains("cargo test")),
        "parent command left the rail: {rail:?}\n{}",
        view.test_backend()
    );
    assert!(
        rail.iter().all(|row| !row.contains("CHILD")),
        "child transcript text entered the rail: {rail:?}"
    );
    assert!(
        !buffer_has(&view, "child-only todo"),
        "child todos replaced the parent column\n{}",
        view.test_backend()
    );
    assert!(
        !buffer_has(&view, "child task should stay off the rail"),
        "child subagent snapshot replaced the parent column\n{}",
        view.test_backend()
    );
    assert_eq!(view.subagents, parent_subagents);
    assert_eq!(view.todos, parent_todos);
    assert_eq!(view.changes, parent_changes);
    assert_eq!(view.running, parent_running);
    assert!(!view.todo_hidden);

    let parent_scroll = view.scroll;
    let parent_follow = view.follow;
    assert!(
        parent_scroll > 0,
        "parent follow offset should be past the top"
    );
    let title_y = find_row(&view, "Subagents").expect("parent subagent title");
    let title_x = rail_column(&view, title_y, "Subagents");
    for _ in 0..30 {
        assert!(view
            .handle_crossterm(mouse_scroll(title_x, title_y, false))
            .is_none());
        assert_eq!(view.scroll, parent_scroll);
        assert_eq!(view.follow, parent_follow);
    }
    assert!(!view.child_is_following());
    assert_eq!(view.todo_scroll, 0);
    assert!(!view.todo_scroll_manual);
    view.draw().expect("scrolled child");
    assert_eq!(view.scroll, parent_scroll);
    assert_eq!(view.follow, parent_follow);
    assert!(
        transcript_has(&view, "CHILD00"),
        "child wheel did not scroll the child transcript\n{}",
        view.test_backend()
    );
    assert!(
        !transcript_has(&view, "CHILDTAIL"),
        "child wheel left the child tail on screen\n{}",
        view.test_backend()
    );
    assert!(
        !transcript_has(&view, "line 39"),
        "child wheel revealed the parent transcript\n{}",
        view.test_backend()
    );
    let rail = painted_rail_rows(&view);
    assert!(
        rail.iter().any(|row| row.contains("parent task")),
        "scrolling the child dropped the parent task: {rail:?}\n{}",
        view.test_backend()
    );
    assert!(
        rail.iter().any(|row| row.contains("parent todo")),
        "scrolling the child dropped the parent todo: {rail:?}\n{}",
        view.test_backend()
    );
    assert!(
        rail.iter().any(|row| row.contains("🗋 1 • +4 -1")),
        "scrolling the child dropped parent changes: {rail:?}\n{}",
        view.test_backend()
    );
    assert!(
        rail.iter().any(|row| row.contains("cargo test")),
        "scrolling the child dropped the parent command: {rail:?}\n{}",
        view.test_backend()
    );
    assert_eq!(view.subagents, parent_subagents);
    assert_eq!(view.todos, parent_todos);
    assert_eq!(view.changes, parent_changes);
    assert_eq!(view.running, parent_running);
    assert_eq!(view.changes.parent_session_id, "parent-session");
}

#[test]
fn rail_presentation_empty_unavailable_does_not_hold_the_column_open() {
    for width in [78, 80, 120] {
        let mut v = TuiView::headless_for_test(width, 24);
        v.bind_changes("missing");
        v.set_changes(&bound_changes(
            "missing",
            ChangesAvailability::Unavailable,
            0,
            Vec::new(),
        ));
        v.draw().unwrap();
        assert_eq!(v.geometry.rail_area.width, 0, "{}", v.test_backend());
        assert_eq!(v.geometry.input_area.width, v.geometry.footer_area.width);
        assert_eq!(
            v.geometry.transcript_area.width,
            v.geometry.footer_area.width
        );
        assert!(!buffer_has(&v, "Changes"));
        assert_eq!(v.changes.availability, ChangesAvailability::Unavailable);
        assert_eq!(v.changes.totals(), None);

        show_todos(&mut v, vec![todo("work")]);
        v.draw().unwrap();
        assert_eq!(v.geometry.rail_area.width, 30);
        assert!(buffer_has(&v, "Changes unavailable"));
        set_todos(&mut v, 2, Vec::new());
        v.draw().unwrap();
        assert_eq!(v.geometry.rail_area.width, 0);
        assert!(!buffer_has(&v, "Changes"));
        assert_eq!(v.changes.availability, ChangesAvailability::Unavailable);

        v.set_running_tasks(&[tools::RunningTaskSnapshot {
            id: "bg".into(),
            command: "sleep 9".into(),
            started_at_ms: 0,
        }]);
        v.draw().unwrap();
        assert!(buffer_has(&v, "sleep 9"));
        assert!(buffer_has(&v, "Changes unavailable"));
        v.set_running_tasks(&[]);
        v.draw().unwrap();
        assert_eq!(v.geometry.rail_area.width, 0);
        assert!(!buffer_has(&v, "Changes"));
    }
}

#[test]
fn rail_presentation_empty_unavailable_yields_before_live_content() {
    let changes = changes_snapshot(ChangesAvailability::Unavailable, Vec::new());
    let running = [tools::RunningTaskSnapshot {
        id: "bg".into(),
        command: "sleep 9".into(),
        started_at_ms: 0,
    }];
    let roomy = rail_plan(4, false, &[], &[], &changes, &running);
    assert_eq!(
        rail_plan_changes(&roomy),
        Some(crate::tui::rail::RailChanges::Status("Changes unavailable"))
    );
    let tight = rail_plan(3, false, &[], &[], &changes, &running);
    assert!(rail_plan_changes(&tight).is_none(), "{tight:?}");
    assert_eq!(tight.activity_groups().count(), 1);
    assert_eq!(
        tight.activity_groups().next().unwrap().rows[0].label,
        "sleep 9"
    );
    assert!(!tight.closed);
    assert!(rail_plan(1, false, &[], &[], &changes, &running).closed);
}

fn assert_rail_presentation_gutters(v: &TuiView) {
    let rail = v.geometry.rail_area;
    assert_eq!(rail.width, 30, "{}", v.test_backend());
    for y in rail.y..rail.bottom() {
        assert_eq!(v.test_backend().buffer()[(rail.x, y)].symbol(), "│");
        for x in [rail.x + 1, rail.right() - 1] {
            assert_eq!(
                v.test_backend().buffer()[(x, y)].symbol(),
                " ",
                "gutter {x},{y}\n{}",
                v.test_backend()
            );
        }
    }
}

#[test]
fn rail_presentation_all_blocks_keep_gutters_after_resize() {
    for width in [78, 80, 120] {
        for hidden in [false, true] {
            let mut v = TuiView::headless_for_test(width, 40);
            show_todos(&mut v, vec![todo(&"中文👩‍💻very-long-task-".repeat(8))]);
            v.todo_hidden = hidden;
            v.subagents = vec![running_agent(&"中文👩‍💻very-long-agent-".repeat(8))];
            v.changes = changes_snapshot(
                ChangesAvailability::Ready,
                vec![FileChangeSnapshot {
                    path: "src/中文👩‍💻/very-long-directory/file.rs".into(),
                    status: FileChangeStatus::Modified,
                    additions: Some(1234),
                    deletions: Some(56),
                }],
            );
            v.set_running_tasks(&[tools::RunningTaskSnapshot {
                id: "bg".into(),
                command: "中文👩‍💻long-command-".repeat(8),
                started_at_ms: 0,
            }]);
            for height in [40, 24, 16, 40] {
                v.test_backend_mut().resize(width, height);
                v.handle_crossterm(Event::Resize(width, height));
                v.draw().unwrap();
                assert_rail_presentation_gutters(&v);
                assert_eq!(v.geometry.todo_list_area.x, v.geometry.rail_area.x + 2);
                assert_eq!(v.geometry.todo_list_area.width, 27);
                if height == 40 {
                    for text in ["Subagents 1", "│ 🗋 1 • +1234 -56 │", "Background Tasks"]
                    {
                        let y = find_row(&v, text).unwrap();
                        assert_eq!(column_of(&v, y, text), v.geometry.rail_area.x + 2);
                    }
                }
            }
            v.test_backend_mut().resize(77, 24);
            v.handle_crossterm(Event::Resize(77, 24));
            v.draw().unwrap();
            assert_eq!(v.geometry.rail_area.width, 0);
            v.test_backend_mut().resize(width, 40);
            v.handle_crossterm(Event::Resize(width, 40));
            v.draw().unwrap();
            assert_rail_presentation_gutters(&v);
        }
    }
}

#[test]
fn rail_presentation_status_lines_share_the_content_inset() {
    for (availability, text) in [
        (ChangesAvailability::Loading, "Changes loading"),
        (ChangesAvailability::Unavailable, "Changes unavailable"),
    ] {
        let mut v = TuiView::headless_for_test(80, 24);
        show_todos(&mut v, vec![todo("work")]);
        v.changes = changes_snapshot(availability, Vec::new());
        v.draw().unwrap();
        let y = find_row(&v, text).unwrap();
        assert_eq!(column_of(&v, y, text), v.geometry.rail_area.x + 2);
        assert_rail_presentation_gutters(&v);
    }
}

#[test]
fn rail_presentation_gutters_do_not_scroll_todos_or_transcript() {
    let mut v = TuiView::headless_for_test(80, 24);
    fill_users(&mut v, 30);
    show_todos(
        &mut v,
        (0..10).map(|i| todo(&format!("item {i}"))).collect(),
    );
    v.draw().unwrap();
    let rail = v.geometry.rail_area;
    let y = v.geometry.todo_list_area.y + 1;
    let old = (v.todo_scroll, v.scroll, v.follow);
    for x in [rail.x + 1, rail.right() - 1] {
        v.handle_crossterm(mouse_scroll(x, y, true));
        assert_eq!((v.todo_scroll, v.scroll, v.follow), old, "gutter at x={x}");
        v.handle_crossterm(mouse_down(x, y));
        v.handle_crossterm(mouse_up(x, y));
        assert!(v.text_selection.is_none());
    }
    v.handle_crossterm(mouse_scroll(rail.x + 2, y, true));
    assert!(v.todo_scroll > old.0);
    assert_eq!((v.scroll, v.follow), (old.1, old.2));
    v.draw().unwrap();
    assert_rail_presentation_gutters(&v);
}

#[test]
fn rail_note_on_idle_agent_stays_compact_and_nested_running_agent_renders() {
    let mut v = TuiView::headless_for_test(80, 24);
    let mut idle_build = running_agent("Idle build");
    idle_build.canonical_path = "/root/build".into();
    idle_build.session_id = "sess-build".into();
    idle_build.status = AgentStatus::Completed;
    v.apply_event(&SessionEvent::SubagentUpdated {
        snapshot: idle_build,
    });
    v.apply_event(&SessionEvent::ToolFinished {
        call_id: "c-note".into(),
        name: "send_agent_message".into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: "send_agent_message /root/build note".into(),
        preview: serde_json::json!({ "accepted": true, "message_id": "m-note" }).to_string(),
        preview_truncated: false,
        display: None,
    });
    v.draw().expect("draw idle after note");
    assert!(!rail_is_open(&v), "{}", v.test_backend());
    assert!(!buffer_has(&v, "/subagents"), "{}", v.test_backend());
    assert!(!buffer_has(&v, "Idle build"), "{}", v.test_backend());

    let mut nested = running_agent("Investigate crash recovery");
    nested.canonical_path = "/root/build/recovery".into();
    nested.session_id = "sess-rec".into();
    nested.parent_session_id = "sess-build".into();
    nested.status = AgentStatus::Running;
    v.apply_event(&SessionEvent::SubagentUpdated { snapshot: nested });
    v.draw().expect("draw nested running");
    assert!(rail_is_open(&v), "{}", v.test_backend());
    assert!(buffer_has(&v, "Subagents 2"), "{}", v.test_backend());
    assert!(buffer_has(&v, "Investigate crash"), "{}", v.test_backend());
}

#[test]
fn rail_control_click_uses_committed_hit_geometry_without_changing_focus() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_subagents(&[running_agent("one worker")]);
    v.draw().expect("initial rail frame");
    assert!(buffer_has(&v, "Subagents 1"));
    assert!(buffer_has(&v, "See all"));
    let (_, rect) = v
        .geometry
        .rail_controls
        .iter()
        .find(|(control, _)| {
            *control
                == crate::tui::rail::RailControl::ToggleFilter(
                    crate::tui::rail::activity::RailGroupKind::Subagents,
                )
        })
        .cloned()
        .unwrap();
    assert!(v.handle_crossterm(mouse_down(rect.x, rect.y)).is_none());
    assert!(v.rail_control_arm.is_some());
    assert!(v.handle_crossterm(mouse_up(rect.x, rect.y)).is_none());
    v.draw().expect("filter frame");
    assert_eq!(
        v.rail_subagent_group.filter,
        crate::tui::rail::activity::RailFilter::All
    );
    assert!(buffer_has(&v, "Subagents 1"));
    assert!(buffer_has(&v, "See less"));
    assert_eq!(v.focus, Focus::Input);
    assert!(v.selection.is_none());
    assert!(v.text_selection.is_none());
}

#[test]
fn clicking_rail_changes_summary_opens_changes_panel() {
    use crate::tui::rail::RailControl;
    use crate::ui::{OverlayAck, OverlayCommand, OverlayKind, OverlayOpen};

    let mut v = TuiView::headless_for_test(80, 24);
    v.bind_changes("parent-1");
    v.set_changes(&bound_changes(
        "parent-1",
        ChangesAvailability::Ready,
        2,
        vec![FileChangeSnapshot {
            path: "src/a.rs".to_string(),
            status: FileChangeStatus::Modified,
            additions: Some(2),
            deletions: Some(1),
        }],
    ));
    v.draw().expect("rail changes frame");
    assert!(buffer_has(&v, "🗋 1 • +2 -1"), "{}", v.test_backend());

    let (_, changes_rect) = v
        .geometry
        .rail_controls
        .iter()
        .find(|(control, _)| *control == RailControl::OpenChanges)
        .cloned()
        .expect("rail changes control rect");

    // Press inside and release outside cancels arm and returns None.
    assert!(v
        .handle_crossterm(mouse_down(changes_rect.x, changes_rect.y))
        .is_none());
    assert!(v.rail_control_arm.is_some());
    assert!(v.handle_crossterm(mouse_up(0, 0)).is_none());
    assert!(v.rail_control_arm.is_none());
    assert!(!v.rail_press);

    // Click and release inside rail changes badge returns OpenChanges.
    assert!(v
        .handle_crossterm(mouse_down(changes_rect.x, changes_rect.y))
        .is_none());
    assert_eq!(
        v.handle_crossterm(mouse_up(changes_rect.x, changes_rect.y)),
        Some(InputEvent::OpenChanges)
    );

    // Dispatching OpenChanges opens OverlayKind::Changes with title "Changes this turn".
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Changes)),
        OverlayAck::Hosted
    );
    assert!(v.overlay_open(OverlayKind::Changes));
    v.draw().expect("changes panel draw");
    assert!(buffer_has(&v, "Changes this turn"), "{}", v.test_backend());
}

#[test]
fn rail_error_toast_uses_the_left_column_and_leaves_rail_hits_unchanged() {
    let mut v = TuiView::headless_for_test(80, 24);
    show_todos(&mut v, vec![todo("ship the rail")]);
    v.draw().unwrap();
    let rail = v.geometry.rail_area;
    let todo_area = v.geometry.todo_list_area;
    let page = v.page;
    let input = v.geometry.input_area;
    let message = "Failed to open the selected model. Check the provider in config.toml.";
    assert!(message.len() < v.content_cols() && message.len() > input.width as usize);
    v.toast(message, Duration::from_secs(2), ToastKind::Danger);
    v.draw().unwrap();
    assert_eq!(v.page, page - 2);
    assert_eq!(v.geometry.rail_area, rail);
    assert_eq!(v.geometry.todo_list_area, todo_area);
    assert_eq!(v.geometry.input_area, input);
    let first = find_row(&v, "Failed to open").unwrap();
    assert!(buffer_row_in(&v, input, first + 1).contains("config.toml."));
    assert!(buffer_has(&v, "ship the rail"));
}
