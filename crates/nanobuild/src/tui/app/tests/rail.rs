use super::super::TextSelectionState;
use super::*;
use crate::tui::text_selection::{TextPoint, TextSelection};
use crate::ui::SessionView;
use crossterm::event::{KeyCode, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::style::Modifier;
use tools::{
    ChangesAvailability, FileChangeSnapshot, FileChangeStatus, SessionChangesSnapshot,
    SubagentSnapshot, SubagentStatus, TaskSnapshot, TaskStatus, TodoItem, TodoStatus,
};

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
    row.find(needle)
        .unwrap_or_else(|| panic!("missing {needle:?} in {row:?}")) as u16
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

fn running_agent(task: &str) -> SubagentSnapshot {
    SubagentSnapshot {
        agent_id: "agent-1".to_string(),
        submission_id: None,
        status: SubagentStatus::Running,
        resident: true,
        reloadable: false,
        message: None,
        result_truncated: false,
        session_path: None,
        reload_failure: None,
        task_line: Some(task.to_string()),
        activity_name: None,
        activity_summary: None,
        segment_started_at: None,
        follow_up: None,
    }
}

#[test]
fn rail_layout_puts_the_todo_card_in_the_column() {
    let mut v = TuiView::headless_for_test(80, 24);
    show_todos(&mut v, vec![todo("ship the rail")]);
    v.draw().unwrap();

    assert_eq!(v.geometry.transcript_area.width, 46, "{}", v.test_backend());
    assert_eq!(v.geometry.input_area.width, 46, "{}", v.test_backend());
    assert_eq!(v.geometry.footer_area.width, 76, "{}", v.test_backend());
    assert_eq!(
        v.geometry.transcript_area.width + 30,
        v.geometry.footer_area.width
    );
    let rail_x = v.geometry.transcript_area.right();
    assert!(
        v.geometry.todo_list_area.height >= 3,
        "card hit rect {:?}",
        v.geometry.todo_list_area
    );
    assert_eq!(v.geometry.todo_list_area.x, rail_x + 1);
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
        46,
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
        selection: TextSelection {
            anchor: TextPoint { line: 0, column: 0 },
            head: TextPoint { line: 0, column: 3 },
        },
        dragging: true,
        generation,
    });

    v.draw().unwrap();

    assert_eq!(v.geometry.transcript_area.width, 76, "{}", v.test_backend());
    let kept = v
        .text_selection
        .expect("a discarded tiny candidate must not clear the text selection");
    assert!(kept.dragging);
    assert_eq!(kept.generation, v.scrollback.generation());
    assert_eq!(kept.selection.anchor.column, 0);
    assert_eq!(kept.selection.head.column, 3);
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
    let rail_x = v.geometry.transcript_area.right();
    assert_eq!(v.geometry.todo_list_area.x, rail_x + 1);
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
    assert_eq!(
        v.geometry.todo_list_area.x,
        v.geometry.transcript_area.right() + 1
    );
    assert!(buffer_has(&v, "0/7 done"), "{}", v.test_backend());
    assert!(!buffer_has(&v, "task 0"), "{}", v.test_backend());
    let summary_y = find_row(&v, "0/7 done").expect("summary");
    let summary_x = column_of(&v, summary_y, "0/7 done");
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
    assert_eq!(
        v.geometry.todo_list_area.x,
        v.geometry.transcript_area.right() + 1
    );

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
    assert!(buffer_has(&short, "0/7 done"), "{}", short.test_backend());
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
    let status_y = find_row(&v, "running").expect("running status");
    assert_eq!(fg_of_text(&v, status_y, "running"), rgb(RUNNING));
    assert!(buffer_has(&v, "Implement Task 5"), "{}", v.test_backend());
}

fn changes_snapshot(
    availability: ChangesAvailability,
    durable: bool,
    files: Vec<FileChangeSnapshot>,
) -> SessionChangesSnapshot {
    SessionChangesSnapshot {
        parent_session_id: "parent".to_string(),
        revision: 1,
        availability,
        durable,
        files,
    }
}

#[test]
fn rail_paints_changes_and_running() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.changes = changes_snapshot(
        ChangesAvailability::Ready,
        true,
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
    v.running = vec![TaskSnapshot {
        id: "task-1".to_string(),
        command: "cargo test".to_string(),
        status: TaskStatus::Running,
        output: String::new(),
    }];
    v.draw().unwrap();
    assert_eq!(v.geometry.transcript_area.width, 46, "{}", v.test_backend());
    let title_y = find_row(&v, "Changes 2 files").expect("changes title");
    assert_eq!(fg_of_text(&v, title_y, "Changes"), rgb(FG));
    assert!(
        !v.test_backend().buffer()[(column_of(&v, title_y, "Changes"), title_y)]
            .modifier
            .contains(Modifier::BOLD)
    );
    let totals_y = find_row(&v, "+?").expect("unknown totals");
    assert_eq!(fg_of_text(&v, totals_y, "?"), rgb(MUTED));
    let file_y = find_row(&v, "src/session.rs").expect("file row");
    assert_eq!(fg_of_text(&v, file_y, "+18"), rgb(DIFF_INSERT));
    assert_eq!(fg_of_text(&v, file_y, "-5"), rgb(DIFF_DELETE));
    let unknown_y = find_row(&v, "notes").expect("unknown file");
    assert_eq!(fg_of_text(&v, unknown_y, "?"), rgb(MUTED));
    let running_y = find_row(&v, "Running 1").expect("running title");
    assert_eq!(fg_of_text(&v, running_y, "Running"), rgb(FG));
    assert!(
        !v.test_backend().buffer()[(column_of(&v, running_y, "Running"), running_y)]
            .modifier
            .contains(Modifier::BOLD)
    );
    assert!(buffer_has(&v, "Run cargo test"), "{}", v.test_backend());

    let mut loading = TuiView::headless_for_test(80, 24);
    loading.changes = changes_snapshot(ChangesAvailability::Loading, true, Vec::new());
    loading.draw().unwrap();
    assert_eq!(loading.geometry.transcript_area.width, 46);
    assert!(
        buffer_has(&loading, "Changes loading"),
        "{}",
        loading.test_backend()
    );

    let mut unsaved = TuiView::headless_for_test(80, 24);
    unsaved.changes = changes_snapshot(
        ChangesAvailability::Ready,
        false,
        vec![FileChangeSnapshot {
            path: "src/session.rs".to_string(),
            status: FileChangeStatus::Added,
            additions: Some(4),
            deletions: Some(0),
        }],
    );
    unsaved.draw().unwrap();
    assert!(
        buffer_has(&unsaved, "Changes not saved"),
        "{}",
        unsaved.test_backend()
    );
    assert!(!buffer_has(&unsaved, "src/session.rs"));
}
