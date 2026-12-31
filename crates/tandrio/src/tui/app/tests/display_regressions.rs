use super::*;
use crate::tui::sticky::ViewportSlot;

fn rail_todos(v: &mut TuiView, n: usize) {
    v.apply_event(&SessionEvent::TodosUpdated {
        items: (0..n)
            .map(|i| tools::TodoItem {
                id: i.to_string(),
                content: format!("Task {i}"),
                status: tools::TodoStatus::Pending,
            })
            .collect(),
        prompt_text: String::new(),
        generation: 1,
    });
}

#[test]
fn display_selected_message_border_stays_in_left_column() {
    let mut v = TuiView::headless_for_test(80, 24);
    rail_todos(&mut v, 6);
    v.echo_user("Select this message");
    v.draw().unwrap();
    v.handle_crossterm(key_code(KeyCode::Tab));
    v.draw().unwrap();
    let cells = v.message_selection_box_cells(
        &v.transcript_slots(v.scroll, v.page as usize),
        v.geometry.transcript_area,
    );
    let outside: Vec<_> = cells
        .iter()
        .filter(|(x, _, _)| *x >= v.geometry.rail_area.x)
        .collect();
    assert!(
        outside.is_empty(),
        "selection drawn across rail: {outside:?}, rail {:?}\n{}",
        v.geometry.rail_area,
        v.test_backend()
    );
}

#[test]
fn display_permission_availability_matches_painted_body() {
    let mut mismatches = Vec::new();
    for width in [78, 80, 100, 120] {
        for height in 7..26 {
            for len in [5, 60, 150, 300] {
                for input_lines in [1, 6] {
                    let mut v = TuiView::headless_for_test(width, height);
                    rail_todos(&mut v, 6);
                    v.echo_user("Approve command");
                    v.set_permission_ask(Some(("bash", &"a".repeat(len))));
                    v.set_input(&vec!["y"; input_lines].join("\n"));
                    v.draw().unwrap();
                    let visible = permission_overlay::unavailable_hint(&v).is_none();
                    let body = v.geometry.card_layout.as_ref().map_or(0, |l| l.body.height);
                    if visible != (body > 0) {
                        mismatches.push(format!("{width}x{height}, text={len}, input={input_lines}: available={visible}, body={body}, rail={:?}", v.geometry.rail_area));
                    }
                }
            }
        }
    }
    assert!(
        mismatches.is_empty(),
        "{}",
        mismatches
            .into_iter()
            .take(20)
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[test]
fn display_rail_resize_keeps_first_visible_content_anchor() {
    let mut v = TuiView::headless_for_test(100, 24);
    v.echo_user("Pinned question");
    v.apply_event(&SessionEvent::TextDelta {
        text: (0..500).map(|i| format!("word{i:04} ")).collect::<String>(),
    });
    v.draw().unwrap();
    v.follow = false;
    v.scroll = 8;
    v.anchor = v.scrollback.anchor_at(v.scroll);
    v.draw().unwrap();
    let first_content = |v: &TuiView| {
        v.transcript_slots(v.scroll, v.page as usize)
            .into_iter()
            .find_map(|s| match s {
                ViewportSlot::Content(i) => Some(i),
                _ => None,
            })
            .unwrap()
    };
    let before = first_content(&v);
    let anchor = v.scrollback.anchor_at(before).unwrap();
    let old_text = v.scrollback.visible_painted(before, 1)[0].visual_text();
    rail_todos(&mut v, 1);
    v.draw().unwrap();
    let expected = v.scrollback.resolve(&v.transcript, &anchor);
    let after = first_content(&v);
    assert_eq!(
        after,
        expected,
        "visible content moved: before {old_text:?}; after {:?}; virtual scroll {}",
        v.scrollback.visible_painted(after, 1)[0].visual_text(),
        v.scroll
    );

    for (width, todos) in [(100, 0), (78, 1), (77, 1), (110, 1)] {
        let anchor = v.scrollback.anchor_at(first_content(&v)).unwrap();
        rail_todos(&mut v, todos);
        v.test_backend_mut().resize(width, 24);
        v.handle_crossterm(Event::Resize(width, 24));
        v.draw().unwrap();
        assert_eq!(
            first_content(&v),
            v.scrollback.resolve(&v.transcript, &anchor),
            "visible source moved at width={width}, todos={todos}"
        );
    }
}

#[test]
fn display_todo_control_chars_never_reach_terminal_cells() {
    for (width, hidden) in [(60, false), (60, true), (80, false), (80, true)] {
        for content in [
            "ab\rcd",
            "a\r\nb",
            "a\t中😀",
            "a\u{1b}[31mb",
            "a\u{7f}b",
            "a\u{85}b",
        ] {
            let mut v = TuiView::headless_for_test(width, 24);
            v.todo_hidden = hidden;
            v.apply_event(&SessionEvent::TodosUpdated {
                items: vec![tools::TodoItem {
                    id: "x".into(),
                    content: content.into(),
                    status: tools::TodoStatus::InProgress,
                }],
                prompt_text: String::new(),
                generation: 1,
            });
            v.draw().unwrap();
            let bad: Vec<_> = v
                .test_backend()
                .buffer()
                .content
                .iter()
                .filter(|c| c.symbol().chars().any(char::is_control))
                .map(|c| c.symbol().to_owned())
                .collect();
            assert!(
                bad.is_empty(),
                "control chars in terminal output ({width}, hidden={hidden}): {bad:?}"
            );
        }
    }
}

#[test]
fn display_modal_wheel_does_not_scroll_sidebar_todos() {
    let cases = vec![
        ("subagents", OverlayOpen::Subagents),
        ("agents", OverlayOpen::Agents { roles: Vec::new() }),
        (
            "status",
            OverlayOpen::Status {
                lines: vec![(
                    crate::ui::StatusKey::Notification("key".into()),
                    "value".into(),
                )],
            },
        ),
        ("delete", OverlayOpen::Delete),
        (
            "rewind",
            OverlayOpen::RewindConfirm {
                target: 1,
                preview: "prompt".into(),
            },
        ),
    ];
    let mut leaked = Vec::new();
    for (label, open) in cases {
        let mut v = TuiView::headless_for_test(80, 24);
        rail_todos(&mut v, 9);
        v.draw().unwrap();
        v.overlay(OverlayCommand::Open(open));
        v.draw().unwrap();
        let todo = v.geometry.todo_list_area;
        let before = v.todo_scroll;
        v.handle_crossterm(Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: todo.x + 2,
            row: todo.y + 1,
            modifiers: KeyModifiers::NONE,
        }));
        if v.todo_scroll != before {
            leaked.push(format!("{label}: {before} -> {}", v.todo_scroll));
        }
    }
    assert!(
        leaked.is_empty(),
        "wheel penetrated modal: {}",
        leaked.join(", ")
    );
}

#[test]
fn display_todo_resize_clamps_manual_scroll_before_next_wheel() {
    let mut v = TuiView::headless_for_test(60, 18);
    v.echo_user("Check compact layout");
    v.begin_turn();
    v.apply_event(&SessionEvent::TextDelta {
        text: (0..20).map(|n| format!("response line {n}\n")).collect(),
    });
    seed_queued_n(&mut v, 5);
    rail_todos(&mut v, 9);
    v.input.set_text(
        &(0..10)
            .map(|n| format!("draft {n}"))
            .collect::<Vec<_>>()
            .join("\n"),
    );
    v.toast(
        "Clipboard failed",
        Duration::from_secs(60),
        ToastKind::Danger,
    );
    v.draw().unwrap();
    let todo = v.geometry.todo_list_area;
    assert_eq!(todo.height, 1);
    for _ in 0..10 {
        v.handle_crossterm(Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: todo.x + 2,
            row: todo.y,
            modifiers: KeyModifiers::NONE,
        }));
    }
    assert!(v.todo_scroll_manual);
    assert_eq!(v.todo_scroll, 8);
    v.test_backend_mut().resize(80, 24);
    v.handle_crossterm(Event::Resize(80, 24));
    v.draw().unwrap();
    let todo = v.geometry.todo_list_area;
    assert_eq!(todo.height, 7);
    let before = buffer_row_in(&v, todo, todo.y + 1);
    v.handle_crossterm(Event::Mouse(MouseEvent {
        kind: MouseEventKind::ScrollUp,
        column: todo.x + 2,
        row: todo.y + 1,
        modifiers: KeyModifiers::NONE,
    }));
    v.draw().unwrap();
    let after = buffer_row_in(&v, todo, todo.y + 1);
    assert!(after.contains("Task 3"), "first upward wheel did not move displayed window; before={before:?}, after={after:?}, stored scroll={}", v.todo_scroll);
}

#[test]
fn display_first_rail_frame_has_stable_follow_cue() {
    let mut unstable = Vec::new();
    for width in [80, 100, 120] {
        for height in [12, 18, 24] {
            for words in [40, 60, 80, 100, 140, 180] {
                let mut v = TuiView::headless_for_test(width, height);
                v.echo_user("Pinned question");
                v.apply_event(&SessionEvent::TextDelta {
                    text: "abcdefgh ".repeat(words),
                });
                v.draw().unwrap();
                v.handle_crossterm(key_code(KeyCode::Tab));
                v.draw().unwrap();
                rail_todos(&mut v, 1);
                v.draw().unwrap();
                let first = (v.geometry.cue_area, v.geometry.transcript_area, v.scroll);
                v.draw().unwrap();
                let second = (v.geometry.cue_area, v.geometry.transcript_area, v.scroll);
                if first != second {
                    unstable.push(format!(
                        "{width}x{height} words={words}: {first:?} -> {second:?}"
                    ));
                }
                rail_todos(&mut v, 0);
                v.draw().unwrap();
                let first = (v.geometry.cue_area, v.geometry.transcript_area, v.scroll);
                v.draw().unwrap();
                let second = (v.geometry.cue_area, v.geometry.transcript_area, v.scroll);
                if first != second {
                    unstable.push(format!(
                        "closing {width}x{height} words={words}: {first:?} -> {second:?}"
                    ));
                }
            }
        }
    }
    assert!(
        unstable.is_empty(),
        "rail toggling requires an extra redraw:\n{}",
        unstable.into_iter().take(20).collect::<Vec<_>>().join("\n")
    );
}

#[test]
fn display_lightweight_popup_release_does_not_select_transcript_after_close() {
    let mut v = TuiView::headless_for_test(80, 24);
    fill_users(&mut v, 30);
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "audit-tool".into(),
        name: "read_file".into(),
        summary: "visible-file.rs".into(),
        display: None,
    });
    fill_users(&mut v, 3);
    rail_todos(&mut v, 6);
    v.draw().unwrap();
    v.overlay(OverlayCommand::Open(OverlayOpen::Copy {
        items: (0..12).map(|n| format!("message {n}")).collect(),
    }));
    v.draw().unwrap();
    let popup = v.geometry.card_layout.as_ref().unwrap().outer;
    let hit = v
        .geometry
        .header_hits
        .iter()
        .find(|(_, r)| r.y > popup.y && r.y + 1 < popup.bottom())
        .unwrap_or_else(|| {
            panic!(
                "need a tool header covered by popup: popup={popup:?}, hits={:?}\n{}",
                v.geometry.header_hits,
                v.test_backend()
            )
        })
        .1;
    let x = popup.x + 2;
    let y = hit.y;
    assert!(popup.contains(Position::new(x, y)));
    assert!(x < v.geometry.rail_area.x);
    let before = v.focus;
    v.handle_crossterm(mouse_down(x, y));
    v.handle_crossterm(key_code(KeyCode::Esc));
    v.draw().unwrap();
    v.handle_crossterm(mouse_up(x, y));
    assert_eq!(
        v.focus, before,
        "popup press replayed onto transcript on release"
    );
}

#[test]
fn display_large_turn_diff_keeps_both_totals_inside_rail() {
    let mut v = TuiView::headless_for_test(78, 24);
    v.changes = tools::TurnDiffSnapshot {
        parent_session_id: "parent".into(),
        turn_id: Some("turn-1".into()),
        revision: 1,
        availability: tools::ChangesAvailability::Ready,
        files: vec![tools::FileChangeSnapshot {
            path: "src/file.rs".into(),
            status: tools::FileChangeStatus::Modified,
            additions: Some(1_234_567_890),
            deletions: Some(2_000_000_000),
        }],
    };
    v.draw().unwrap();
    let y = find_row(&v, "🗋 1 •").unwrap();
    let rail = v.geometry.rail_area;
    let row = buffer_row_in(&v, rail, y);
    assert!(row.contains("+123") && row.contains("-200"), "{row:?}");
    assert_eq!(row.matches('…').count(), 2, "{row:?}");
    assert!(row.trim_end().ends_with('│'), "{row:?}");
    assert_eq!(fg_of_text(&v, y, "+123"), rgb(DIFF_INSERT));
    assert_eq!(fg_of_text(&v, y, "-200"), rgb(DIFF_DELETE));
}

#[test]
fn display_message_outline_preserves_the_last_text_column() {
    let mut v = TuiView::headless_for_test(80, 24);
    rail_todos(&mut v, 1);
    v.echo_user("Question");
    v.apply_event(&SessionEvent::TextDelta {
        text: "0123456789 ".repeat(12),
    });
    v.draw().unwrap();
    v.handle_crossterm(key_code(KeyCode::Tab));
    v.draw().unwrap();
    let area = v.geometry.transcript_area;
    assert_eq!(
        area.right() + 1,
        v.geometry.rail_area.x,
        "one cell belongs to the outline"
    );
    let slots = v.transcript_slots(v.scroll, v.page as usize);
    for (row, slot) in slots.iter().enumerate() {
        if let Some(line) = slot.line().and_then(|line| v.scrollback.painted_line(line)) {
            if line.visual_text().starts_with("012345") {
                assert!(
                    buffer_row_in(&v, area, area.y + row as u16).starts_with(&line.visual_text()),
                    "selection clipped source text"
                );
            }
        }
    }
    assert!(v
        .message_selection_box_cells(&slots, area)
        .iter()
        .all(|(x, _, _)| *x < area.x || *x >= area.right()));
}

#[test]
fn display_equal_stack_width_still_restores_a_changed_transcript_width() {
    let mut v = TuiView::headless_for_test(77, 24);
    rail_todos(&mut v, 1);
    v.echo_user("Pinned question");
    v.apply_event(&SessionEvent::TextDelta {
        text: (0..80)
            .map(|i| format!("word{i:04}{}\n", "x".repeat(65)))
            .collect(),
    });
    v.draw().unwrap();
    v.follow = false;
    v.scroll = 8;
    v.anchor = v.scrollback.anchor_at(v.scroll);
    v.draw().unwrap();
    let before = v.first_content_line(v.scroll, v.page as usize).unwrap();
    let anchor = v.scrollback.anchor_at(before).unwrap();
    let stack = v.painted_column_width();
    v.test_backend_mut().resize(107, 24);
    v.handle_crossterm(Event::Resize(107, 24));
    v.draw().unwrap();
    assert_eq!(stack, v.painted_column_width());
    assert_eq!(
        v.first_content_line(v.scroll, v.page as usize),
        Some(v.scrollback.resolve(&v.transcript, &anchor))
    );
}

#[test]
fn display_file_completion_release_does_not_select_covered_tool() {
    let mut v = TuiView::headless_for_test(80, 24);
    fill_users(&mut v, 30);
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "covered-tool".into(),
        name: "read_file".into(),
        summary: "visible-file.rs".into(),
        display: None,
    });
    fill_users(&mut v, 3);
    rail_todos(&mut v, 6);
    v.draw().unwrap();
    v.stub_mention_listing((0..12).map(|i| format!("src/file-{i}.rs")).collect(), false);
    type_chars(&mut v, "@src");
    v.draw().unwrap();
    let layout = v.geometry.card_layout.as_ref().expect("Files popup");
    let hit = layout
        .row_hits
        .iter()
        .find(|(_, r)| {
            v.geometry
                .header_hits
                .iter()
                .any(|(_, h)| h.contains(Position::new(r.x, r.y)))
        })
        .expect("a Files row must cover the tool header")
        .1;
    let before = (v.focus, v.selection, v.follow);
    v.handle_crossterm(mouse_down(hit.x, hit.y));
    assert!(!v.mention_card_open(), "completion accepted on press");
    v.draw().unwrap();
    v.handle_crossterm(mouse_up(hit.x, hit.y));
    assert_eq!(
        (v.focus, v.selection, v.follow),
        before,
        "completion release selected the covered tool"
    );
}
