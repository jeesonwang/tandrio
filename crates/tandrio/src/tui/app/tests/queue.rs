use super::*;

#[test]
fn draft_navigation_isolates_undo_and_redo_between_root_and_child() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_input("root draft");
    v.input.insert_str(" root edit");
    assert!(v.input.undo());
    v.open_live_subagent("/root/child".into());
    assert!(!v.input.redo());
    assert!(!v.input.undo());

    v.set_input("child draft");
    v.input.insert_str(" child edit");
    assert!(v.input.undo());
    v.close_subagent_view();
    assert_eq!(v.input.buffer(), "root draft");
    while v.input.redo() {
        assert!(!v.input.buffer().contains("child"));
    }
    while v.input.undo() {
        assert!(!v.input.buffer().contains("child"));
    }
}

#[test]
fn draft_navigation_late_root_cancel_restores_rows_to_root() {
    use crate::session_ui::{apply_restore_rows, RestoreCapture};

    for edited_after_cancel in [false, true] {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_input("root draft");
        let capture = RestoreCapture {
            s0: v.input_draft(),
            editing_prompt_id: None,
            edit_stash: None,
        };
        if edited_after_cancel {
            v.set_input("new root draft");
        }
        v.open_live_subagent("/root/child".into());
        v.set_input("child draft");
        assert!(v.input.insert_image(protocol::ImageRef::path("child.png")));
        let child = v.input_draft();

        apply_restore_rows(
            &mut v,
            Some(capture),
            &[shell::RestoredQueueItem {
                prompt_id: "q".into(),
                text: "queued".into(),
                image_spans: Vec::new(),
            }],
        );
        assert_eq!(v.input_draft(), child);
        v.close_subagent_view();
        let expected = if edited_after_cancel {
            "new root draft\nqueued"
        } else {
            "queued\nroot draft"
        };
        assert_eq!(v.input.buffer(), expected);
    }
}

#[test]
fn draft_navigation_entering_child_aborts_root_queue_edit_with_drain() {
    use crate::session_ui::TerminalEvents;

    let mut v = TuiView::headless_for_test(80, 24);
    v.set_subagents(&[tools::AgentSnapshot {
        root_session_id: "root".into(),
        parent_session_id: "root".into(),
        session_id: "child".into(),
        canonical_path: "/root/child".into(),
        task_name: "child".into(),
        role_name: "default".into(),
        status: tools::AgentStatus::Running,
        resident: true,
        resumable: true,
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
        can_background_bash: true,
    }]);
    v.set_input("root stash");
    open_row_for_edit(&mut v, queued_view("q", "queued"));
    v.draw().unwrap();
    assert!(
        matches!(v.handle_terminal(key('e')), Some(InputEvent::QueueBeginEdit(id)) if id == "q")
    );
    v.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
    let event = v.handle_terminal(key_enter());
    assert_eq!(v.active_subagent_path(), Some("/root/child"));
    assert!(matches!(
        event,
        Some(InputEvent::QueueAbortEdit { drain: true })
    ));
    assert!(v.input.is_empty());
    v.close_subagent_view();
    assert_eq!(v.input.buffer(), "root stash");
}

#[test]
fn queue_offscreen_actions_reveal_before_mutating() {
    for action in [
        key('d'),
        key('e'),
        key('j'),
        key('k'),
        key('x'),
        key_enter(),
    ] {
        let mut v = TuiView::headless_for_test(148, 24);
        seed_queued_n(&mut v, 7);
        focus_queue(&mut v);
        v.draw().unwrap();
        v.overlays.queue.as_mut().unwrap().selected = 5;
        v.overlays.queue_scroll = 1;
        v.draw().unwrap();
        let area = v.geometry.queue_list_area;
        v.handle_crossterm(mouse_scroll(MouseEventKind::ScrollUp, area.x, area.y + 1));
        v.draw().unwrap();
        assert!(!buffer_has(&v, "queued-item-05"));
        let footer = buffer_row(&v, footer_row(&v));
        for hint in ["delete", "edit", "steer", "interrupt", "reorder"] {
            assert!(!footer.contains(hint), "{footer}");
        }
        assert!(v.handle_crossterm(action.clone()).is_none(), "{action:?}");
        assert!(v.queue_interrupt.is_none());
        assert_eq!(v.overlays.queue.as_ref().unwrap().selected, 5);
        // Buffered keys cannot act before the row has actually been painted.
        assert!(v.handle_crossterm(key('d')).is_none());
        v.draw().unwrap();
        assert!(buffer_has(&v, "queued-item-05"));
        assert!(buffer_row(&v, footer_row(&v)).contains("d delete"));
        assert_eq!(
            v.handle_crossterm(key('d')),
            Some(InputEvent::QueueRemove("id-5".into()))
        );
    }
}

#[test]
fn queue_action_requires_the_painted_message_not_just_its_index() {
    for action in [
        key('d'),
        key('e'),
        key('j'),
        key('k'),
        key('x'),
        key_enter(),
    ] {
        let mut v = TuiView::headless_for_test(100, 24);
        seed_queued_n(&mut v, 7);
        focus_queue(&mut v);
        v.overlays.queue.as_mut().unwrap().selected = 4;
        v.draw().unwrap();
        assert!(buffer_has(&v, "queued-item-04"));
        assert!(!buffer_has(&v, "queued-item-05"));
        let mut queued = v.queued.clone();
        queued.remove(4);
        v.set_queue(&PromptQueueView {
            running_prompt_id: Some("running".into()),
            queued,
            ..Default::default()
        });
        assert!(v.handle_crossterm(action.clone()).is_none(), "{action:?}");
        assert!(v.queue_interrupt.is_none());
        assert!(v.editing_queue.is_none());
        v.draw().unwrap();
        assert!(buffer_has(&v, "queued-item-05"));
        assert_eq!(
            v.handle_crossterm(key('d')),
            Some(InputEvent::QueueRemove("id-5".into()))
        );
    }
}

#[tokio::test]
async fn queue_reveal_requires_a_fresh_press_through_terminal_dispatch() {
    use crate::session_ui::TerminalEventCapture;
    let rt = crate::session_ui_tests::test_runtime();
    for action in [key('d'), key_enter()] {
        let mut reader = TerminalEventCapture::default();
        let mut v = TuiView::headless_for_test(100, 24);
        seed_queued_n(&mut v, 7);
        focus_queue(&mut v);
        v.overlays.queue.as_mut().unwrap().selected = 5;
        v.draw().unwrap();
        let area = v.geometry.queue_list_area;
        reader
            .capture(
                mouse_scroll(MouseEventKind::ScrollUp, area.x, area.y + 1),
                None,
            )
            .route(&rt, &mut v);
        assert!(!buffer_has(&v, "queued-item-05"));
        let first = reader.capture(action.clone(), None);
        let buffered = reader.capture(action.clone(), None);
        assert!(first.route(&rt, &mut v).is_none());
        assert!(buffer_has(&v, "queued-item-05"));
        assert!(buffered.route(&rt, &mut v).is_none());
        let mut repeat = action.clone();
        if let Event::Key(k) = &mut repeat {
            k.kind = KeyEventKind::Repeat;
        }
        assert!(reader.capture(repeat, None).route(&rt, &mut v).is_none());
        let fresh = reader.capture(action.clone(), None);
        // An unrelated repaint must not invalidate a genuinely fresh press.
        v.draw().unwrap();
        let expected = if action == key('d') {
            InputEvent::QueueRemove("id-5".into())
        } else {
            InputEvent::QueueSteer("id-5".into())
        };
        assert_eq!(fresh.route(&rt, &mut v), Some(expected));
    }
}

#[test]
fn queue_ignored_shortcuts_leave_offscreen_selection_alone() {
    let mut v = TuiView::headless_for_test(100, 24);
    seed_queued_n(&mut v, 7);
    focus_queue(&mut v);
    v.overlays.queue.as_mut().unwrap().selected = 5;
    v.draw().unwrap();
    let area = v.geometry.queue_list_area;
    v.handle_crossterm(mouse_scroll(MouseEventKind::ScrollUp, area.x, area.y + 1));
    v.draw().unwrap();
    assert!(!buffer_has(&v, "queued-item-05"));
    for code in [KeyCode::Enter, KeyCode::Char('e'), KeyCode::Char('j')] {
        assert!(v
            .handle_crossterm(key_mod(code, KeyModifiers::CONTROL))
            .is_none());
        assert_eq!(v.overlays.queue_scroll, 0);
        assert!(v.overlays.queue_focused());
    }
}

#[test]
fn queue_actions_require_readable_preview_and_selection() {
    for (width, text) in [(4, "alpha"), (5, "中文")] {
        let mut v = TuiView::headless_for_test(width, 24);
        seed_two_queued(&mut v);
        focus_queue(&mut v);
        v.queued[1] = queued_view("b", text);
        v.draw().unwrap();
        for action in [key('d'), key('e'), key('k'), key_enter(), key('x')] {
            assert!(v.handle_crossterm(action).is_none());
            assert!(v.queue_interrupt.is_none());
        }
        v.test_backend_mut().resize(80, 24);
        v.handle_crossterm(Event::Resize(80, 24));
        v.draw().unwrap();
        assert!(find_visual_row(&v, text).is_some(), "{}", v.test_backend());
        assert_eq!(
            v.handle_crossterm(key('d')),
            Some(InputEvent::QueueRemove("b".into()))
        );
    }
}

#[test]
fn queue_edit_keeps_target_and_isolates_undo_between_messages() {
    let mut v = TuiView::headless_for_test(148, 24);
    seed_two_queued(&mut v);
    v.set_input("root draft");
    v.draw().unwrap();
    let click = |v: &mut TuiView, index| {
        let rect = v
            .geometry
            .row_hits
            .iter()
            .find(|(n, _)| *n == index)
            .unwrap()
            .1;
        v.handle_crossterm(mouse_down(rect.x, rect.y));
        v.draw().unwrap();
    };
    click(&mut v, 0);
    assert_eq!(
        v.handle_crossterm(key('e')),
        Some(InputEvent::QueueBeginEdit("a".into()))
    );
    v.handle_crossterm(key('X'));
    v.draw().unwrap();
    click(&mut v, 1);
    assert!(!buffer_row(&v, footer_row(&v)).contains("e edit"));
    assert!(v.handle_crossterm(key('e')).is_none());
    assert_eq!(v.editing_queue.as_ref().unwrap().prompt_id, "a");
    assert_eq!(v.input.buffer(), "alphaX");
    if v.overlays.queue_focused() {
        v.handle_crossterm(key_code(KeyCode::Esc));
    }
    assert!(
        matches!(v.handle_crossterm(key_enter()), Some(InputEvent::QueueEdit { prompt_id, text, .. }) if prompt_id == "a" && text == "alphaX")
    );
    assert_eq!(v.input.buffer(), "root draft");
    assert!(!v.input.undo());
    v.draw().unwrap();
    click(&mut v, 1);
    assert_eq!(
        v.handle_crossterm(key('e')),
        Some(InputEvent::QueueBeginEdit("b".into()))
    );
    v.handle_crossterm(key_mod(KeyCode::Char('z'), KeyModifiers::CONTROL));
    assert_eq!(v.input.buffer(), "beta");
    v.handle_crossterm(key('X'));
    assert!(v.input.undo());
    assert_eq!(v.input.buffer(), "beta");
    assert!(matches!(
        v.handle_crossterm(key_code(KeyCode::Esc)),
        Some(InputEvent::QueueAbortEdit { .. })
    ));
    assert_eq!(v.input.buffer(), "root draft");
    assert!(!v.input.redo());
}

#[test]
fn queue_actions_pause_when_resize_hides_all_messages() {
    for height in [6, 7, 8] {
        for action in [
            KeyCode::Char('d'),
            KeyCode::Char('e'),
            KeyCode::Enter,
            KeyCode::Char('j'),
            KeyCode::Char('k'),
        ] {
            let mut v = TuiView::headless_for_test(80, 24);
            seed_two_queued(&mut v);
            focus_queue(&mut v);
            v.draw().unwrap();
            v.test_backend_mut().resize(80, height);
            v.handle_crossterm(Event::Resize(80, height));
            v.draw().unwrap();
            assert_eq!(v.overlays.queue_visible, 0);
            let selected = v.overlays.queue.as_ref().unwrap().selected;
            assert!(
                v.handle_crossterm(key_code(action)).is_none(),
                "hidden action {action:?} at height {height}"
            );
            assert_eq!(v.overlays.queue.as_ref().unwrap().selected, selected);
            let hints = v.prepare_action_line(80, false, false);
            assert!(!hints.to_string().contains("delete"));
            assert!(!hints.to_string().contains("send"));
            v.test_backend_mut().resize(80, 24);
            v.handle_crossterm(Event::Resize(80, 24));
            v.draw().unwrap();
            assert!(v.overlays.queue_visible > 0);
            assert!(matches!(
                v.handle_crossterm(key('d')),
                Some(InputEvent::QueueRemove(_))
            ));
        }
    }
}

#[test]
fn ctrl_enter_while_running_is_steer_submit() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_queue(&PromptQueueView {
        unconfirmed: Vec::new(),
        running_prompt_id: Some("running".into()),
        queued: vec![],
    });
    v.handle_crossterm(key('h'));
    v.handle_crossterm(key('i'));
    assert!(
        matches!(
            v.handle_crossterm(key_mod(KeyCode::Enter, KeyModifiers::CONTROL)),
            Some(InputEvent::SteerSubmit)
        ),
        "composer Ctrl+Enter while a turn is running must emit SteerSubmit"
    );
}

#[test]
fn ctrl_o_is_steer_submit() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.handle_crossterm(key('h'));
    v.handle_crossterm(key('i'));
    assert!(
        matches!(
            v.handle_crossterm(key_mod(KeyCode::Char('o'), KeyModifiers::CONTROL)),
            Some(InputEvent::SteerSubmit)
        ),
        "composer Ctrl+O must emit SteerSubmit"
    );
}

#[test]
fn set_queue_keeps_queued_prompt_views() {
    let mut v = TuiView::headless_for_test(80, 24);
    let item = QueuedPromptView {
        prompt_id: "q1".into(),
        preview: "hello".into(),
        text: "hello\nworld".into(),
        kind: QueuedKind::Prompt,
        inject: false,
        leased: false,
        image_spans: Vec::new(),
    };
    v.set_queue(&PromptQueueView {
        unconfirmed: Vec::new(),
        running_prompt_id: Some("r1".into()),
        queued: vec![item.clone()],
    });
    assert_eq!(v.queued, vec![item]);
}

#[test]
fn set_queue_auto_shows_unfocused() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    let pane = v.overlays.queue.as_ref().expect("auto-show");
    assert!(!pane.focused, "auto-show must not steal focus");
    assert_eq!(pane.selected, 1, "select the last enqueued row");
    assert!(!v.modal_overlay_open());
    let _ = v.draw();
    assert!(
        !buffer_has(&v, "x interrupt"),
        "an empty composer must not offer to interrupt\n{}",
        v.test_backend()
    );
    let area = v.geometry.queue_list_area;
    let input_area = v.geometry.input_area;
    assert_eq!(area.height, 4, "title, two items and a reserved hint row");
    for focused in [false, true] {
        if focused {
            assert!(v.handle_crossterm(key_code(KeyCode::Up)).is_none());
            let _ = v.draw();
        }
        assert_eq!(v.geometry.queue_list_area, area);
        assert_eq!(
            v.geometry.input_area, input_area,
            "queue focus must not move the composer"
        );
        assert_eq!(find_row(&v, "≡ Queued 2"), Some(area.y));
        let message_rows = [
            find_row(&v, "alpha").expect("first queued message"),
            find_row(&v, "beta").expect("second queued message"),
        ];
        assert_eq!(message_rows, [area.y + 1, area.y + 2]);
        assert_eq!(v.geometry.row_hits.len(), 2, "only messages are selectable");
        for (row, (index, hit)) in v.geometry.row_hits.iter().enumerate() {
            assert_eq!((*index, hit.y, hit.height), (row, message_rows[row], 1));
            assert!(buffer_row(&v, hit.y).contains('↳'));
        }
        let buffer = v.test_backend().buffer();
        assert!(
            (area.y..area.bottom()).all(|y| (area.x..area.right()).all(|x| {
                !matches!(
                    buffer[(x, y)].symbol(),
                    "╭" | "╮" | "╰" | "╯" | "┌" | "┐" | "└" | "┘" | "│" | "─"
                )
            })),
            "queue list must not paint a border\n{}",
            v.test_backend()
        );
        let hint_y = area.bottom() - 1;
        if focused {
            assert!(!buffer_has(&v, "↑ to review"), "{}", v.test_backend());
            assert!(
                (area.x..area.right()).all(|x| buffer[(x, hint_y)].symbol() == " "),
                "focused queue must preserve a blank hint row\n{}",
                v.test_backend()
            );
        } else {
            assert_eq!(find_row(&v, "↑ to review"), Some(hint_y));
        }
        let selected_bg = rgb(super::super::super::SLASH_SEL);
        assert_eq!(
            (area.x..area.right()).any(|x| buffer[(x, message_rows[1])].bg == selected_bg),
            focused,
            "the selected message is highlighted only while focused\n{}",
            v.test_backend()
        );
    }
}

#[test]
fn painted_queue_does_not_take_the_slash_card_slot() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    let _ = v.draw();
    assert!(
        v.geometry.card_layout.is_none(),
        "unfocused queue must not allocate the Commands/Queue card\n{}",
        v.test_backend()
    );
}

#[test]
fn set_queue_growth_keeps_unfocused_and_selects_newest() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_queue(&PromptQueueView {
        unconfirmed: Vec::new(),
        running_prompt_id: Some("running".into()),
        queued: vec![queued_view("a", "alpha")],
    });
    v.overlays.queue.as_mut().expect("pane").focused = false;
    v.set_queue(&PromptQueueView {
        unconfirmed: Vec::new(),
        running_prompt_id: Some("running".into()),
        queued: vec![queued_view("a", "alpha"), queued_view("b", "beta")],
    });
    let pane = v.overlays.queue.as_ref().expect("still visible");
    assert!(!pane.focused);
    assert_eq!(pane.selected, 1);
}

#[test]
fn set_queue_empty_hides_pane() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.set_queue(&PromptQueueView {
        unconfirmed: Vec::new(),
        running_prompt_id: Some("running".into()),
        queued: vec![],
    });
    assert!(v.overlays.queue.is_none());
}

#[test]
fn unfocused_queue_does_not_steal_composer_keys() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").focused = false;
    assert!(
        !v.modal_overlay_open(),
        "unfocused queue must not count as modal"
    );
    assert!(v.handle_crossterm(key('x')).is_none());
    assert_eq!(
        v.input.buffer(),
        "x",
        "unfocused queue must type into the composer"
    );
    assert!(
        matches!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::Line(s)) if s == "x"
        ),
        "unfocused queue Enter must submit composer, not Send now"
    );
}

#[test]
fn focused_queue_still_steals_keys() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    v.draw().unwrap();
    assert!(v.modal_overlay_open());
    assert!(
        v.overlays.queue.as_ref().is_some_and(|pane| pane.focused),
        "Open(Queue) must focus"
    );
    assert!(matches!(
        v.handle_crossterm(key('j')),
        Some(InputEvent::QueueReorder { .. })
    ));
    assert!(
        v.input.is_empty(),
        "focused queue must not type into composer"
    );
}

#[test]
fn empty_input_up_opens_queue_pane_when_queued() {
    let mut v = TuiView::headless_for_test(120, 24);
    v.input.remember("previous prompt".into());
    seed_two_queued(&mut v);
    assert!(v.input.is_empty());
    assert_eq!(v.focus, Focus::Input);
    assert!(!v.modal_overlay_open());
    assert!(v.handle_crossterm(key_code(KeyCode::Up)).is_none());
    assert!(
        v.overlays.queue.as_ref().is_some_and(|pane| pane.focused),
        "empty ↑ with queued prompts must focus the auto-shown queue pane"
    );
    assert_eq!(v.overlays.queue.as_ref().map(|pane| pane.selected), Some(1));
    assert!(
        v.input.is_empty(),
        "opening the queue pane must not load input history"
    );
    let _ = v.draw();
    assert!(buffer_has(&v, "≡ Queued 2"), "{}", v.test_backend());
    assert!(buffer_has(&v, "↳"), "{}", v.test_backend());
    assert!(
        !buffer_has(&v, "↑ to review"),
        "focused list must drop the unfocused hint\n{}",
        v.test_backend()
    );
    assert!(
        buffer_has(
            &v,
            "↑/↓ select · j/k reorder · e edit · d delete · Enter steer · x interrupt & run · Esc back · Ctrl+C stop turn"
        ),
        "{}",
        v.test_backend()
    );
    assert!(!buffer_has(&v, "Ctrl+Enter"), "{}", v.test_backend());
    assert!(buffer_has(&v, "Esc back"), "{}", v.test_backend());
    assert!(!buffer_has(&v, "Esc close"), "{}", v.test_backend());
}

#[test]
fn empty_input_up_stays_history_when_queue_empty() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.input.remember("previous prompt".into());
    assert!(v.queued.is_empty());
    assert!(v.input.is_empty());
    v.handle_crossterm(key_code(KeyCode::Up));
    assert_eq!(v.input.buffer(), "previous prompt");
    assert!(v.overlays.queue.is_none());
}

#[test]
fn nonempty_input_up_does_not_open_queue_pane() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.handle_crossterm(key('x'));
    assert!(v.handle_crossterm(key_code(KeyCode::Up)).is_none());
    assert!(
        v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused),
        "↑ with a nonempty draft must not focus the auto-shown pane"
    );
}

#[test]
fn empty_up_focuses_auto_shown_queue() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    assert!(v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused));
    assert!(v.handle_crossterm(key_code(KeyCode::Up)).is_none());
    assert!(v.overlays.queue.as_ref().is_some_and(|pane| pane.focused));
    assert!(v.modal_overlay_open());
}

#[test]
fn focused_queue_footer_says_esc_back_not_close() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    let _ = v.draw();
    assert!(buffer_has(&v, "Esc back"), "{}", v.test_backend());
    assert!(!buffer_has(&v, "Esc close"), "{}", v.test_backend());
}

#[test]
fn unfocused_esc_does_not_hide_queue() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(v.overlays.queue.is_some());
}

#[test]
fn empty_or_repeated_submit_never_interrupts_a_running_turn() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.set_input("continue");
    assert_eq!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::Line("continue".into()))
    );
    for draft in ["", "  \n ", "   "] {
        v.set_input(draft);
        for event in [
            key_enter(),
            key_mod(KeyCode::Enter, KeyModifiers::CONTROL),
            key_mod(KeyCode::Char('o'), KeyModifiers::CONTROL),
            key_mod(KeyCode::Char('q'), KeyModifiers::CONTROL),
        ] {
            assert!(v.handle_crossterm(event).is_none());
            assert_eq!(v.input_text(), draft);
        }
        assert_eq!(v.queued.len(), 2);
        assert!(!v.overlays.queue_focused());
        assert_eq!(v.overlays.queue.as_ref().unwrap().selected, 1);
        v.draw().unwrap();
        assert!(buffer_has(&v, "Review messages"));
        v.handle_crossterm(key_code(KeyCode::Up));
        assert!(v.overlays.queue_focused());
        v.handle_crossterm(key_code(KeyCode::Esc));
    }
}

#[test]
fn ctrl_q_forces_queue_and_keeps_attachments_for_submission() {
    for busy in [false, true] {
        let mut v = TuiView::headless_for_test(80, 24);
        if busy {
            seed_two_queued(&mut v);
        }
        v.set_input("later");
        assert!(v.input.insert_image(protocol::ImageRef::path("a.png")));
        assert_eq!(
            v.handle_crossterm(key_mod(KeyCode::Char('q'), KeyModifiers::CONTROL)),
            Some(InputEvent::QueueSubmit)
        );
        let draft = v.take_input_submission().unwrap();
        assert_eq!(draft.image_spans.len(), 1);
        assert!(draft.text.starts_with("later"));
    }
}

#[test]
fn parked_image_continuation_survives_queue_edit_and_ctrl_c_draft() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    assert!(v
        .input
        .insert_image(protocol::ImageRef::path("/tmp/shot.png")));
    v.handle_crossterm(key('\\'));
    assert!(v.handle_crossterm(key_enter()).is_none());
    assert_eq!(v.input.buffer(), "");
    let draft = v.input_draft();
    assert!(
        draft.text.contains("[Image #1]"),
        "Ctrl+C draft must include the parked continuation: {}",
        draft.text
    );
    assert_eq!(draft.image_spans.len(), 1);
    assert_eq!(
        draft.image_spans[0].image,
        protocol::ImageRef::path("/tmp/shot.png")
    );

    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    v.draw().unwrap();
    assert!(matches!(
        v.handle_crossterm(key('e')),
        Some(InputEvent::QueueBeginEdit(ref id)) if id == "a"
    ));
    assert_eq!(v.input.buffer(), "alpha");
    assert!(matches!(
        v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Some(InputEvent::CtrlC {
            edit_stash: Some(stash),
            ..
        }) if stash.text.contains("[Image #1]") && stash.image_spans.len() == 1
    ));

    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    assert!(v
        .input
        .insert_image(protocol::ImageRef::path("/tmp/shot.png")));
    v.handle_crossterm(key('\\'));
    assert!(v.handle_crossterm(key_enter()).is_none());
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    v.draw().unwrap();
    assert!(v.handle_crossterm(key('e')).is_some());
    assert!(matches!(
        v.handle_crossterm(key_code(KeyCode::Esc)),
        Some(InputEvent::QueueAbortEdit { drain: true })
    ));
    assert!(
        v.input.buffer().contains("[Image #1]"),
        "cancelling the edit must restore the parked image: {}",
        v.input.buffer()
    );
    assert_eq!(v.input.image_spans().len(), 1);
    match v.handle_crossterm(key_enter()) {
        Some(InputEvent::ComposerSubmit(submission)) => {
            assert_eq!(submission.image_spans.len(), 1);
            assert_eq!(
                submission.image_spans[0].image,
                protocol::ImageRef::path("/tmp/shot.png")
            );
        }
        other => panic!("restored continuation must still submit: {other:?}"),
    }
}

#[test]
fn image_number_regression_cancel_empty_queue_edit_resets_composer() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    v.draw().unwrap();
    assert!(v.handle_crossterm(key('e')).is_some());
    assert!(v
        .input
        .insert_image(protocol::ImageRef::path("/tmp/deleted.png")));
    v.input.move_home();
    v.input.kill_to_line_end();
    assert!(v.input.is_empty());
    assert!(matches!(
        v.handle_crossterm(key_code(KeyCode::Esc)),
        Some(InputEvent::QueueAbortEdit { drain: true })
    ));
    assert!(v.input.insert_image(protocol::ImageRef::path("/tmp/a.png")));
    assert_eq!(v.input.buffer(), "[Image #1]");
}

#[test]
fn empty_ctrl_enter_send_now_idle_is_none() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_queue(&PromptQueueView {
        unconfirmed: Vec::new(),
        running_prompt_id: None,
        queued: vec![queued_view("a", "alpha"), queued_view("b", "beta")],
    });
    assert!(v
        .handle_crossterm(key_mod(KeyCode::Enter, KeyModifiers::CONTROL))
        .is_none());
}

#[test]
fn queue_growth_selects_inserted_row_not_the_old_tail() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.set_queue(&PromptQueueView {
        unconfirmed: Vec::new(),
        running_prompt_id: Some("running".into()),
        queued: vec![
            queued_view("a", "alpha"),
            queued_view("d", "delta"),
            queued_view("b", "beta"),
        ],
    });
    let pane = v.overlays.queue.as_ref().expect("list stays open");
    assert_eq!(pane.selected, 1);
    assert_eq!(v.queued[pane.selected].prompt_id, "d");
}

#[test]
fn queue_growth_selects_appended_tail() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.set_queue(&PromptQueueView {
        unconfirmed: Vec::new(),
        running_prompt_id: Some("running".into()),
        queued: vec![
            queued_view("a", "alpha"),
            queued_view("b", "beta"),
            queued_view("c", "gamma"),
        ],
    });
    assert_eq!(v.overlays.queue.as_ref().map(|pane| pane.selected), Some(2));
}

#[test]
fn empty_enter_send_now_idle_is_none() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_queue(&PromptQueueView {
        unconfirmed: Vec::new(),
        running_prompt_id: None,
        queued: vec![queued_view("a", "alpha"), queued_view("b", "beta")],
    });
    assert!(v.transcript.running_prompt_id().is_none());
    assert!(!v.queued.is_empty());
    assert!(v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused));
    assert!(
        v.handle_crossterm(key_enter()).is_none(),
        "idle empty Enter must not Send now"
    );
    v.set_input("   ");
    assert!(
        v.handle_crossterm(key_enter()).is_none(),
        "idle whitespace Enter must not emit Line"
    );
}

#[test]
fn empty_enter_send_now_while_editing_is_none() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    v.draw().unwrap();
    let _ = v.handle_crossterm(key('e'));
    v.set_input("");
    assert!(v.editing_queue.is_some());
    assert!(v.transcript.running_prompt_id().is_some());
    assert!(
        v.handle_crossterm(key_enter()).is_none(),
        "empty Enter while editing stays a noop"
    );
    assert!(v.editing_queue.is_some());
}

#[test]
fn queue_pane_j_swaps_local_rows_before_actor_ack() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_queue(&PromptQueueView {
        unconfirmed: Vec::new(),
        running_prompt_id: Some("running".into()),
        queued: vec![
            queued_view("a", "alpha"),
            queued_view("b", "beta"),
            queued_view("c", "gamma"),
        ],
    });
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    v.draw().unwrap();
    assert!(matches!(
        v.handle_crossterm(key('j')),
        Some(InputEvent::QueueReorder { ref prompt_id, delta })
            if prompt_id == "a" && delta == 1
    ));
    assert_eq!(
        v.queued
            .iter()
            .map(|item| item.prompt_id.as_str())
            .collect::<Vec<_>>(),
        vec!["b", "a", "c"],
        "j must swap local rows so a repeated key uses the same prompt_id"
    );
    assert_eq!(v.overlays.queue.as_ref().map(|pane| pane.selected), Some(1));
    v.draw().unwrap();
    assert!(matches!(
        v.handle_crossterm(key('j')),
        Some(InputEvent::QueueReorder { ref prompt_id, delta })
            if prompt_id == "a" && delta == 1
    ));
    assert_eq!(
        v.queued
            .iter()
            .map(|item| item.prompt_id.as_str())
            .collect::<Vec<_>>(),
        vec!["b", "c", "a"]
    );
    assert_eq!(v.overlays.queue.as_ref().map(|pane| pane.selected), Some(2));
}

#[test]
fn queue_pane_j_k_emit_reorder_and_move_selection() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    v.draw().unwrap();
    assert!(matches!(
        v.handle_crossterm(key('j')),
        Some(InputEvent::QueueReorder { ref prompt_id, delta })
            if prompt_id == "a" && delta == 1
    ));
    assert_eq!(
        v.overlays.queue.as_ref().map(|pane| pane.selected),
        Some(1),
        "j must move selection with the swapped row"
    );
    v.set_queue(&PromptQueueView {
        unconfirmed: Vec::new(),
        running_prompt_id: Some("running".into()),
        queued: vec![queued_view("b", "beta"), queued_view("a", "alpha")],
    });
    v.draw().unwrap();
    assert!(matches!(
        v.handle_crossterm(key('k')),
        Some(InputEvent::QueueReorder { ref prompt_id, delta })
            if prompt_id == "a" && delta == -1
    ));
    assert_eq!(v.overlays.queue.as_ref().map(|pane| pane.selected), Some(0));
    v.set_queue(&PromptQueueView {
        unconfirmed: Vec::new(),
        running_prompt_id: Some("running".into()),
        queued: vec![queued_view("a", "alpha"), queued_view("b", "beta")],
    });
    v.overlays.queue.as_mut().expect("pane").selected = 1;
    v.draw().unwrap();
    assert!(
        v.handle_crossterm(key('j')).is_none(),
        "j at the last row is a no-op"
    );
    assert_eq!(v.overlays.queue.as_ref().map(|pane| pane.selected), Some(1));
}

#[test]
fn queue_pane_d_emits_remove() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    v.draw().unwrap();
    assert!(matches!(
        v.handle_crossterm(key('d')),
        Some(InputEvent::QueueRemove(ref id)) if id == "a"
    ));
    assert!(v.overlays.queue.is_some());
    v.set_queue(&PromptQueueView {
        unconfirmed: Vec::new(),
        running_prompt_id: Some("running".into()),
        queued: vec![queued_view("b", "beta")],
    });
    assert_eq!(v.overlays.queue.as_ref().map(|pane| pane.selected), Some(0));
    v.draw().unwrap();
    assert!(matches!(
        v.handle_crossterm(key('d')),
        Some(InputEvent::QueueRemove(ref id)) if id == "b"
    ));
    v.set_queue(&PromptQueueView {
        unconfirmed: Vec::new(),
        running_prompt_id: Some("running".into()),
        queued: vec![],
    });
    assert!(
        v.overlays.queue.is_none(),
        "removing the last queued item must close the pane"
    );
}

#[test]
fn queue_edit_image_span_invalid_leaves_row_and_composer() {
    let mut v = TuiView::headless_for_test(80, 24);
    let bad = protocol::ImageSpan {
        id: "bad".into(),
        start: 0,
        end: "alpha".len(),
        placeholder: "[Image: missing]".into(),
        image: protocol::ImageRef::path("/tmp/a.png"),
    };
    v.set_queue(&PromptQueueView {
        unconfirmed: Vec::new(),
        running_prompt_id: Some("running".into()),
        queued: vec![QueuedPromptView {
            prompt_id: "a".into(),
            preview: "alpha".into(),
            text: "alpha".into(),
            image_spans: vec![bad],
            kind: QueuedKind::Prompt,
            inject: false,
            leased: false,
        }],
    });
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    v.set_input("old draft");
    v.draw().unwrap();
    let event = v.handle_crossterm(key('e'));
    assert!(
        event.is_none(),
        "invalid spans must not begin edit: {event:?}"
    );
    assert_eq!(v.input.buffer(), "old draft");
    assert!(v.input.image_spans().is_empty());
    assert!(v.editing_queue.is_none());
    assert_eq!(v.queued.len(), 1);
    assert!(
        v.overlays.queue.as_ref().is_some_and(|pane| pane.focused),
        "rejected edit must leave the queue row focused"
    );
    v.tick(Instant::now());
    assert!(
        buffer_has(&v, "image attachment state invalid"),
        "{}",
        v.test_backend()
    );
}

#[test]
fn queue_edit_image_span_loads_chip_from_row() {
    let mut v = TuiView::headless_for_test(80, 24);
    let placeholder = "[Image: a.png]";
    let text = format!("{placeholder} look");
    let span = protocol::ImageSpan {
        id: "img".into(),
        start: 0,
        end: placeholder.len(),
        placeholder: placeholder.into(),
        image: protocol::ImageRef::path("/tmp/a.png"),
    };
    v.set_queue(&PromptQueueView {
        unconfirmed: Vec::new(),
        running_prompt_id: Some("running".into()),
        queued: vec![QueuedPromptView {
            prompt_id: "a".into(),
            preview: text.clone(),
            text: text.clone(),
            image_spans: vec![span.clone()],
            kind: QueuedKind::Prompt,
            inject: false,
            leased: false,
        }],
    });
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    v.draw().unwrap();
    let event = v.handle_crossterm(key('e'));
    assert!(matches!(
        event,
        Some(InputEvent::QueueBeginEdit(ref id)) if id == "a"
    ));
    assert_eq!(v.input.buffer(), text);
    assert_eq!(v.input.image_spans(), &[span]);
}

#[test]
fn queue_edit_image_span_save_keeps_loaded_chip() {
    let mut v = TuiView::headless_for_test(80, 24);
    let placeholder = "[Image: a.png]";
    let text = format!("{placeholder} look");
    let span = protocol::ImageSpan {
        id: "img".into(),
        start: 0,
        end: placeholder.len(),
        placeholder: placeholder.into(),
        image: protocol::ImageRef::path("/tmp/a.png"),
    };
    open_row_for_edit(&mut v, queue_row_with_span(&text, span.clone()));
    v.draw().unwrap();
    assert!(v.handle_crossterm(key('e')).is_some());
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::QueueEdit {
            prompt_id,
            text: saved,
            image_spans,
            then: QueueEditThen::None,
        }) if prompt_id == "a" && saved == text && image_spans == vec![span]
    ));
}

#[test]
fn queue_edit_image_span_delete_chip_saves_empty() {
    let mut v = TuiView::headless_for_test(80, 24);
    let placeholder = "[Image: a.png]";
    let text = format!("{placeholder} look");
    let span = protocol::ImageSpan {
        id: "img".into(),
        start: 0,
        end: placeholder.len(),
        placeholder: placeholder.into(),
        image: protocol::ImageRef::path("/tmp/a.png"),
    };
    open_row_for_edit(&mut v, queue_row_with_span(&text, span));
    v.draw().unwrap();
    assert!(v.handle_crossterm(key('e')).is_some());
    let tail = " look";
    for _ in 0..tail.len() {
        assert!(v.handle_crossterm(key_code(KeyCode::Left)).is_none());
    }
    assert!(v.handle_crossterm(key_code(KeyCode::Backspace)).is_none());
    assert_eq!(v.input.buffer(), tail);
    assert!(v.input.image_spans().is_empty());
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::QueueEdit {
            prompt_id,
            text: saved,
            image_spans,
            then: QueueEditThen::None,
        }) if prompt_id == "a" && saved == tail && image_spans.is_empty()
    ));
}

#[test]
fn queue_skill_stays_a_skill_and_cannot_be_injected_as_text() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.queued[1].kind = QueuedKind::Skill;
    focus_queue(&mut v);
    v.draw().unwrap();
    assert!(v.handle_crossterm(key_enter()).is_none());
    assert!(v.overlays.queue_focused());
    v.draw().unwrap();
    assert!(buffer_has(&v, "Skills run as separate turns"));
    assert!(!buffer_has(&v, "Enter steer"));
    v.handle_crossterm(key('e'));
    v.set_input("edited");
    assert!(v
        .handle_crossterm(key_mod(KeyCode::Char('o'), KeyModifiers::CONTROL))
        .is_none());
    assert_eq!(v.input_text(), "edited");
}

#[test]
fn ctrl_q_while_editing_an_injection_explicitly_defers_it() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.queued[1].inject = true;
    focus_queue(&mut v);
    v.draw().unwrap();
    v.handle_crossterm(key('e'));
    v.set_input("later");
    assert!(
        matches!(v.handle_crossterm(key_mod(KeyCode::Char('q'), KeyModifiers::CONTROL)),
        Some(InputEvent::QueueEdit{prompt_id,text,then:QueueEditThen::Defer,..}) if prompt_id=="b" && text=="later")
    );
}

#[test]
fn queue_pane_enter_steers_selected_message() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 1;
    v.draw().unwrap();
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::QueueSteer(ref id)) if id == "b"
    ));
    assert!(
        v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused),
        "Enter steer unfocuses the list"
    );
}

#[test]
fn edit_slash_enter_is_not_queue_edit() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    v.draw().unwrap();
    let _ = v.handle_crossterm(key('e'));
    v.set_input("");
    v.handle_crossterm(key('/'));
    assert!(v.slash_card_open(), "typing / must open Commands");
    let event = v.handle_crossterm(key_enter());
    assert!(
        !matches!(event, Some(InputEvent::QueueEdit { .. })),
        "slash Enter must not QueueEdit: {event:?}"
    );
}

#[test]
fn set_queue_drops_editing_row_restores_stash_and_toasts() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.set_input("old draft");
    v.overlays.queue.as_mut().expect("pane").selected = 1;
    v.draw().unwrap();
    let _ = v.handle_crossterm(key('e'));
    v.set_queue(&PromptQueueView {
        unconfirmed: Vec::new(),
        running_prompt_id: Some("running".into()),
        queued: vec![queued_view("a", "alpha")],
    });
    assert_eq!(v.input.buffer(), "old draft");
    assert!(v.editing_queue.is_none());
    let _ = v.draw();
    assert!(
        buffer_has(&v, "queued prompt is no longer in the queue"),
        "{}",
        v.test_backend()
    );
}

#[test]
fn set_queue_running_edited_id_does_not_toast() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    v.set_input("old draft");
    v.draw().unwrap();
    let _ = v.handle_crossterm(key('e'));
    v.set_input("edited-a");
    let _ = v.handle_crossterm(key_enter());
    v.set_queue(&PromptQueueView {
        unconfirmed: Vec::new(),
        running_prompt_id: Some("a".into()),
        queued: vec![queued_view("b", "beta")],
    });
    assert_eq!(v.input.buffer(), "old draft");
    let _ = v.draw();
    assert!(
        !buffer_has(&v, "queued prompt is no longer in the queue"),
        "{}",
        v.test_backend()
    );
}

#[test]
fn enter_editing_row_emits_edit_then_steer() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    v.draw().unwrap();
    let _ = v.handle_crossterm(key('e'));
    v.set_input("edited-a");
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    v.draw().unwrap();
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::QueueEdit {
            ref prompt_id,
            ref text,
            ref image_spans,
            then: QueueEditThen::Steer
        }) if prompt_id == "a" && text == "edited-a" && image_spans.is_empty()
    ));
}

#[test]
fn edit_ctrl_enter_steers_when_busy() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    v.draw().unwrap();
    let _ = v.handle_crossterm(key('e'));
    v.set_input("edited-a");
    assert!(matches!(
        v.handle_crossterm(key_mod(KeyCode::Enter, KeyModifiers::CONTROL)),
        Some(InputEvent::QueueEdit {
            then: QueueEditThen::Steer,
            ..
        })
    ));
}

#[test]
fn steer_other_row_keeps_edit_session() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.set_input("old draft");
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    v.draw().unwrap();
    let _ = v.handle_crossterm(key('e'));
    v.set_input("half-edited");
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 1;
    v.draw().unwrap();
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::QueueSteer(ref id)) if id == "b"
    ));
    assert_eq!(v.input.buffer(), "half-edited");
    assert_eq!(
        v.editing_queue.as_ref().map(|s| s.prompt_id.as_str()),
        Some("a")
    );
}

#[test]
fn focused_steer_unfocuses_without_hiding() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.draw().unwrap();
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::QueueSteer(_))
    ));
    assert!(v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused));
}

#[test]
fn queue_pane_ctrl_enter_is_queue_steer_not_send_now() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 1;
    let event = v.handle_crossterm(key_mod(KeyCode::Enter, KeyModifiers::CONTROL));
    assert!(
        event.is_none(),
        "focused queue Ctrl+Enter is a noop, not Send now or Steer: {event:?}"
    );
    assert!(
        !matches!(
            event,
            Some(InputEvent::QueueSendNow { .. } | InputEvent::QueueSteer(_))
        ),
        "queue pane Ctrl+Enter must not emit Send now or Steer"
    );
    let pane = v.overlays.queue.as_ref().expect("pane stays open");
    assert!(pane.focused, "Ctrl+Enter noop must stay focused");
}

#[test]
fn queue_pane_ctrl_o_is_queue_steer() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 1;
    let event = v.handle_crossterm(key_mod(KeyCode::Char('o'), KeyModifiers::CONTROL));
    assert!(
        event.is_none(),
        "focused queue Ctrl+O is a noop, not Send now or Steer: {event:?}"
    );
    assert!(
        !matches!(
            event,
            Some(InputEvent::QueueSendNow { .. } | InputEvent::QueueSteer(_))
        ),
        "queue pane Ctrl+O must not emit Send now or Steer"
    );
    let pane = v.overlays.queue.as_ref().expect("pane stays open");
    assert!(pane.focused, "Ctrl+O noop must stay focused");
}

#[test]
fn queue_interrupt_requires_visible_confirmation_and_preserves_draft() {
    for width in [24, 80] {
        let mut v = TuiView::headless_for_test(width, 24);
        seed_two_queued(&mut v);
        v.set_input("draft");
        focus_queue(&mut v);
        v.draw().unwrap();
        assert!(v.handle_crossterm(key('x')).is_none());
        let early = Instant::now();
        assert!(v.handle_crossterm(key('y')).is_none());
        v.draw().unwrap();
        assert!(buffer_has(&v, "Stop"), "{}", v.test_backend());
        assert!(v.handle_crossterm_at(key('y'), early).is_none());
        assert_eq!(
            v.handle_crossterm(key('y')),
            Some(InputEvent::QueueSendNow {
                prompt_id: "b".into(),
                running_id: "running".into()
            })
        );
        assert!(!v.overlays.queue_focused());
        assert_eq!(v.input_text(), "draft");
    }
}

#[test]
fn approval_cannot_consume_queue_keys_or_an_interrupt_confirmation() {
    for confirm in [false, true] {
        let mut v = TuiView::headless_for_test(90, 24);
        seed_two_queued(&mut v);
        focus_queue(&mut v);
        v.draw().unwrap();
        if confirm {
            v.handle_crossterm(key('x'));
            v.draw().unwrap();
            assert!(v.queue_interrupt_valid());
        }
        v.set_permission_ask(Some(("bash", "echo hi")));
        v.draw().unwrap();
        for event in [
            key('y'),
            key_enter(),
            key('n'),
            key('a'),
            key_mod(KeyCode::Char('q'), KeyModifiers::CONTROL),
        ] {
            assert_eq!(v.handle_crossterm(event), None);
        }
        assert!(v.queue_interrupt.is_none());
        assert!(buffer_has(&v, "Tab review approval"));
        v.handle_crossterm(key_code(KeyCode::Tab));
        assert_eq!(
            v.handle_crossterm(key('n')),
            Some(InputEvent::Line("n".into()))
        );
        v.permission_resolved(false);
        assert_eq!(v.queued.len(), 2);
        assert!(!v.overlays.queue_focused());
    }
}

#[test]
fn queue_interrupt_cancels_on_dismissal_navigation_or_turn_change() {
    for event in [
        key('n'),
        key('d'),
        key_enter(),
        key_code(KeyCode::Esc),
        key_code(KeyCode::Up),
        Event::Resize(60, 20),
    ] {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        focus_queue(&mut v);
        v.draw().unwrap();
        v.handle_crossterm(key('x'));
        v.draw().unwrap();
        assert!(v.queue_interrupt_valid());
        assert!(v.handle_crossterm(event).is_none());
        assert!(!v.queue_interrupt_valid());
        assert!(v.handle_crossterm(key('y')).is_none());
    }
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    focus_queue(&mut v);
    v.draw().unwrap();
    v.handle_crossterm(key('x'));
    v.draw().unwrap();
    v.set_queue(&PromptQueueView {
        running_prompt_id: Some("next".into()),
        queued: v.queued.clone(),
        ..Default::default()
    });
    assert!(v.handle_crossterm(key('y')).is_none());
    v.queued[1].leased = true;
    v.handle_crossterm(key('x'));
    assert!(!v.queue_interrupt_valid());
}

#[test]
fn queue_pane_is_modal() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_clickable_bash(&mut v);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    assert!(v
        .handle_crossterm(key_mod(KeyCode::Char('d'), KeyModifiers::CONTROL))
        .is_none());
    assert!(
        v.overlays.queue.is_some(),
        "Ctrl+D must not EOF while the queue pane is open"
    );
    assert!(v.handle_crossterm(Event::Paste("stolen".into())).is_none());
    assert!(
        v.input_is_empty(),
        "queue pane must swallow paste; edit goes through e"
    );

    let _ = v.draw();
    assert!(
        v.geometry.queue_list_area.height > 0,
        "focused queue must occupy the stacked list slot"
    );
    let (col, row) = v
        .geometry
        .header_hits
        .first()
        .map(|(_, rect)| (rect.x, rect.y))
        .expect("tool header hit");
    assert!(
        row < v.geometry.queue_list_area.y,
        "click target must be above the queue list ({row} < {})",
        v.geometry.queue_list_area.y
    );
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(
        v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused),
        "Esc unfocuses a non-empty list"
    );
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    assert!(v.handle_crossterm(mouse_down(col, row)).is_none());
    assert!(v.handle_crossterm(mouse_up(col, row)).is_none());
    assert_eq!(
        v.focus,
        Focus::Scrollback,
        "transcript click unfocuses then follows scrollback"
    );
    assert!(v.selection.is_some());
    assert!(v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused));
    assert!(!v.slash_card_open());
}

#[test]
fn open_queue_closes_copy_status_model_rename() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Copy {
        items: vec!["hello from assistant".into()],
    }));
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    assert!(v.overlays.queue.is_some());
    assert!(v.overlays.copy.is_none(), "opening queue must close copy");
    assert!(
        v.overlays.detail_list.is_none(),
        "opening queue must close status"
    );
    assert!(v.overlays.model.is_none(), "opening queue must close model");
    assert!(
        v.overlays.rename.is_none(),
        "opening queue must close rename"
    );

    v.overlay(OverlayCommand::Open(OverlayOpen::Status {
        lines: sample_status_lines(),
    }));
    assert!(v.overlays.queue.is_some());
    assert!(
        !v.overlays.queue_painted(),
        "opening status must yield the list"
    );
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlay(OverlayCommand::Open(OverlayOpen::Model {
        current: sample_model_overlay().current,
        small: None,
        entries: sample_model_overlay().entries,
    }));
    assert!(v.overlays.queue.is_some());
    assert!(
        !v.overlays.queue_painted(),
        "opening model must yield the list"
    );
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlay(OverlayCommand::Open(OverlayOpen::Rename {
        initial: "hello".into(),
    }));
    assert!(v.overlays.queue.is_some());
    assert!(
        !v.overlays.queue_painted(),
        "opening rename must yield the list"
    );
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlay(OverlayCommand::Open(OverlayOpen::Copy {
        items: vec!["hello from assistant".into()],
    }));
    assert!(v.overlays.copy.is_some());
    assert!(v.overlays.queue.is_some());
    assert!(
        !v.overlays.queue_painted(),
        "opening copy must yield the list"
    );
}

#[test]
fn slash_keeps_the_unfocused_queue_visible() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    assert!(v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused));
    v.handle_crossterm(key('/'));
    assert!(
        v.slash_card_open(),
        "typing / must open Commands even with an unfocused queue"
    );
    assert!(
        v.overlays.queue_painted() && !v.overlays.queue_focused(),
        "command suggestions must keep queued messages visible"
    );
    v.handle_crossterm(key_code(KeyCode::Esc));
    assert!(!v.slash_card_open());
    assert!(
        v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused),
        "dismissing slash must keep the queue unfocused"
    );
    let _ = v.draw();
    assert!(
        v.geometry.queue_list_area.height > 0,
        "the queue must occupy the stacked list slot"
    );
}

#[test]
fn slash_shows_newly_enqueued_messages_without_closing_suggestions() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.handle_crossterm(key('/'));
    assert!(v.slash_card_open());
    v.set_queue(&PromptQueueView {
        unconfirmed: Vec::new(),
        running_prompt_id: Some("running".into()),
        queued: vec![queued_view("a", "alpha")],
    });
    assert!(
        v.overlays.queue_painted() && !v.overlays.queue_focused(),
        "new queued messages must appear alongside command suggestions"
    );
    v.draw().unwrap();
    assert!(buffer_has(&v, "alpha"));
    assert!(buffer_has(&v, "Commands"));
    v.handle_crossterm(key_code(KeyCode::Esc));
    assert!(
        v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused),
        "closing slash must keep the queue unfocused"
    );
}

#[test]
fn ctrl_c_keeps_queue_list_unfocused() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    assert!(v.overlays.queue_focused());
    assert_eq!(v.overlays.queue_prev_len, 2);
    assert!(matches!(
        v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Some(InputEvent::CtrlC {
            queue_edit_aborted: false,
            editing_prompt_id: None,
            edit_stash: None,
        })
    ));
    assert!(
        v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused),
        "Ctrl+C unfocuses and keeps the list"
    );
    assert_eq!(
        v.overlays.queue_prev_len, 2,
        "must not reset auto-show edge"
    );
    assert!(!v.queued.is_empty());
    let _ = v.draw();
    assert!(buffer_has(&v, "≡ Queued 2"), "{}", v.test_backend());
}

#[test]
fn ctrl_c_keeps_queue_list_after_edit_restores_stash() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    v.set_input("old draft");
    v.draw().unwrap();
    let _ = v.handle_crossterm(key('e'));
    v.set_input("half-edited");
    assert!(matches!(
        v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Some(InputEvent::CtrlC {
            queue_edit_aborted: true,
            editing_prompt_id: Some(id),
            edit_stash: Some(stash),
        }) if id == "a" && stash.text == "old draft" && stash.image_spans.is_empty()
    ));
    assert_eq!(v.input.buffer(), "half-edited");
    assert!(v.editing_queue.is_none());
    assert!(
        v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused),
        "Ctrl+C unfocuses and keeps the list"
    );
    assert_eq!(v.overlays.queue_prev_len, 2);
}

#[test]
fn ctrl_c_keeps_queue_list_after_edit_with_empty_stash() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    assert!(v.input.buffer().is_empty());
    v.draw().unwrap();
    let _ = v.handle_crossterm(key('e'));
    v.set_input("half-edited");
    assert!(matches!(
        v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Some(InputEvent::CtrlC {
            queue_edit_aborted: true,
            editing_prompt_id: Some(_),
            edit_stash: None,
        })
    ));
    assert_eq!(v.input.buffer(), "half-edited");
    assert!(v.editing_queue.is_none());
    assert!(v.overlays.queue.is_some());
}

#[test]
fn hidden_open_queue_selects_last_row() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlays.hide_queue();
    assert!(v.overlays.queue.is_none());
    assert_eq!(v.queued.len(), 2);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    let pane = v.overlays.queue.as_ref().expect("opened");
    assert!(pane.focused);
    assert_eq!(pane.selected, 1, "Hidden /queue must focus the last row");
}

#[test]
fn painted_queue_keeps_the_follow_cue() {
    let mut v = TuiView::headless_for_test(80, 24);
    fill_users(&mut v, 40);
    let _ = v.draw();
    v.handle_crossterm(key_code(KeyCode::PageUp));
    seed_two_queued(&mut v);
    let _ = v.draw();
    assert!(v.overlays.queue_painted());
    assert!(
        !v.follow,
        "scrolled-up transcript must still be off the bottom"
    );
    assert!(v.geometry.cue_area.height > 0);
    assert!(buffer_has(&v, JUMP_TO_BOTTOM_CUE), "{}", v.test_backend());
    let status = buffer_row(&v, status_footer_row(&v));
    let action = buffer_row(&v, footer_row(&v));
    assert!(!status.contains('↓'), "{status:?}");
    assert!(!action.contains('↓'), "{action:?}");
}

#[test]
fn short_terminal_queue_window_reveals_the_tail() {
    let mut v = TuiView::headless_for_test(80, 12);
    let queued: Vec<_> = (0..9)
        .map(|i| queued_view(&format!("id-{i}"), &format!("queued-item-{i:02}")))
        .collect();
    v.set_queue(&PromptQueueView {
        unconfirmed: Vec::new(),
        running_prompt_id: Some("running".into()),
        queued,
    });
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    let _ = v.draw();
    assert_eq!(v.overlays.queue.as_ref().map(|pane| pane.selected), Some(8));
    assert!(buffer_has(&v, "queued-item-08"), "{}", v.test_backend());
    assert!(
        !buffer_has(&v, "queued-item-00"),
        "first paint reveals the selected tail\n{}",
        v.test_backend()
    );
}

#[test]
fn queue_card_wheel_scrolls_without_changing_selection() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_queued_n(&mut v, 7);
    focus_queue(&mut v);
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    let _ = v.draw();
    let selected = v.overlays.queue.as_ref().expect("pane").selected;
    let transcript = v.scroll;
    let col = v.geometry.queue_list_area.x;
    let row = v.geometry.queue_list_area.y + 1;
    assert!(v.geometry.queue_list_area.contains(Position::new(col, row)));
    assert!(v
        .handle_crossterm(mouse_scroll(MouseEventKind::ScrollDown, col, row))
        .is_none());
    assert_eq!(v.overlays.queue_scroll, 1);
    assert_eq!(v.overlays.queue.as_ref().expect("pane").selected, selected);
    assert_eq!(v.scroll, transcript);

    let max = v.queued.len().saturating_sub(v.overlays.queue_visible);
    assert!(
        max > 1,
        "fixture must be able to sit at a max scroll above 1"
    );
    v.overlays.queue_scroll = max;
    let transcript = v.scroll;
    assert!(v
        .handle_crossterm(mouse_scroll(MouseEventKind::ScrollDown, col, row))
        .is_none());
    assert_eq!(v.overlays.queue_scroll, max);
    assert_eq!(v.overlays.queue.as_ref().expect("pane").selected, selected);
    assert_eq!(v.scroll, transcript);
}

#[test]
fn queue_card_modal_wheel_does_not_scroll_the_queue() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_queued_n(&mut v, 7);
    focus_queue(&mut v);
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    let _ = v.draw();
    let col = v.geometry.queue_list_area.x;
    let row = v.geometry.queue_list_area.y + 1;
    assert_eq!(v.overlays.queue_scroll, 0);
    v.overlay(OverlayCommand::Open(OverlayOpen::Help {
        session_id: "s".into(),
    }));
    assert!(v
        .handle_crossterm(mouse_scroll(MouseEventKind::ScrollDown, col, row))
        .is_none());
    assert_eq!(v.overlays.queue_scroll, 0);
}

#[test]
fn queue_card_outside_wheel_preserves_selection_until_key_navigation() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_queued_n(&mut v, 7);
    focus_queue(&mut v);
    let _ = v.draw();
    v.overlays.queue_scroll = 0;
    v.overlays.queue.as_mut().expect("pane").selected = 4;
    let above = v.geometry.queue_list_area.y.saturating_sub(1);
    assert!(above < v.geometry.queue_list_area.y);
    assert!(v
        .handle_crossterm(mouse_scroll(
            MouseEventKind::ScrollDown,
            v.geometry.queue_list_area.x,
            above,
        ))
        .is_none());
    assert_eq!(v.overlays.queue.as_ref().expect("pane").selected, 4);
    assert_eq!(v.overlays.queue_scroll, 0);
    v.handle_crossterm(key_code(KeyCode::Down));
    assert_eq!(v.overlays.queue.as_ref().expect("pane").selected, 5);
    assert_eq!(v.overlays.queue_scroll, 1);
    let row = v.geometry.queue_list_area.y + 1;
    assert!(v
        .handle_crossterm(mouse_scroll(
            MouseEventKind::ScrollUp,
            v.geometry.queue_list_area.x,
            row
        ))
        .is_none());
    assert_eq!(v.overlays.queue_scroll, 0);
    assert_eq!(v.overlays.queue.as_ref().expect("pane").selected, 5);
    let _ = v.draw();
    assert_eq!(v.overlays.queue_scroll, 0);
    assert_eq!(v.overlays.queue.as_ref().expect("pane").selected, 5);
    assert!(buffer_has(&v, "queued-item-00"), "{}", v.test_backend());
    assert!(
        !buffer_has(&v, "queued-item-05"),
        "draw must not pull the selected row back into the window\n{}",
        v.test_backend()
    );
}

#[test]
fn queue_card_page_down_uses_the_visible_window() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_queued_n(&mut v, 10);
    focus_queue(&mut v);
    let _ = v.draw();
    v.overlays.queue_scroll = 0;
    v.overlays.queue.as_mut().expect("pane").selected = 4;
    assert_eq!(v.overlays.queue_page_step(), 5);
    assert!(v.handle_crossterm(key_code(KeyCode::PageDown)).is_none());
    assert_eq!(v.overlays.queue.as_ref().expect("pane").selected, 9);
    assert_eq!(v.overlays.queue_scroll, 5);
    let _ = v.draw();
    for i in 5..=8 {
        assert!(
            buffer_has(&v, &format!("queued-item-{i:02}")),
            "item {i} stays inside the window\n{}",
            v.test_backend()
        );
    }
    assert!(
        !buffer_has(&v, "queued-item-04"),
        "page step must not leave the previous row in the window\n{}",
        v.test_backend()
    );

    let mut v = TuiView::headless_for_test(80, 9);
    seed_queued_n(&mut v, 10);
    focus_queue(&mut v);
    let _ = v.draw();
    assert_eq!(v.geometry.queue_list_area.height, 3);
    v.overlays.queue_scroll = 0;
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    assert!(v.handle_crossterm(key_code(KeyCode::PageDown)).is_none());
    assert_eq!(v.overlays.queue.as_ref().expect("pane").selected, 1);
}

#[test]
fn queue_card_down_reveals_without_unfocus_until_the_end() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_queued_n(&mut v, 7);
    focus_queue(&mut v);
    let _ = v.draw();
    v.overlays.queue_scroll = 1;
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    let pane = v.overlays.queue.as_ref().expect("pane");
    assert!(pane.focused);
    assert_eq!(pane.selected, 1);
    assert!(v.overlays.queue_scroll <= 1);
    assert!(1 < v.overlays.queue_scroll + v.overlays.queue_visible);

    let mut v = TuiView::headless_for_test(80, 24);
    seed_queued_n(&mut v, 7);
    focus_queue(&mut v);
    let _ = v.draw();
    v.overlays.queue_scroll = 0;
    v.overlays.queue.as_mut().expect("pane").selected = 6;
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert!(v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused));
    assert_eq!(v.overlays.queue.as_ref().map(|pane| pane.selected), Some(6));
    let _ = v.draw();
    let y = find_row(&v, "queued-item-06").expect("revealed tail");
    let buf = v.test_backend().buffer();
    let sel = rgb(super::super::super::SLASH_SEL);
    assert!(
        (0..buf.area().width).all(|x| buf[(x, y)].bg != sel),
        "unfocused revealed row must not paint selected_bg\n{}",
        v.test_backend()
    );
}

#[test]
fn queue_card_first_paint_and_resize_reveal_the_tail() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_queued_n(&mut v, 9);
    focus_queue(&mut v);
    let _ = v.draw();
    assert!(buffer_has(&v, "queued-item-08"), "{}", v.test_backend());
    assert!(!buffer_has(&v, "queued-item-00"), "{}", v.test_backend());
    for height in (1..24).rev() {
        v.test_backend_mut().resize(80, height);
        assert!(v.handle_crossterm(Event::Resize(80, height)).is_none());
        let _ = v.draw();
        if v.geometry.queue_list_area.height == 0 {
            break;
        }
    }
    assert_eq!(v.geometry.queue_list_area.height, 0);
    assert_eq!(v.overlays.queue_scroll, 0);
    v.test_backend_mut().resize(80, 24);
    assert!(v.handle_crossterm(Event::Resize(80, 24)).is_none());
    let _ = v.draw();
    assert!(buffer_has(&v, "queued-item-08"), "{}", v.test_backend());
}

#[test]
fn queue_card_shrink_keeps_an_offscreen_row_outside() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_queued_n(&mut v, 7);
    focus_queue(&mut v);
    let _ = v.draw();
    assert_eq!(v.overlays.queue_visible, 5);
    v.overlays.queue_scroll = 0;
    v.overlays.queue.as_mut().expect("pane").selected = 4;
    let above = v.geometry.queue_list_area.y.saturating_sub(1);
    assert!(above < v.geometry.queue_list_area.y);
    assert!(v
        .handle_crossterm(mouse_scroll(
            MouseEventKind::ScrollDown,
            v.geometry.queue_list_area.x,
            above,
        ))
        .is_none());
    assert_eq!(v.overlays.queue.as_ref().expect("pane").selected, 4);
    assert_eq!(v.overlays.queue_scroll, 0);
    v.handle_crossterm(key_code(KeyCode::Down));
    assert_eq!(v.overlays.queue.as_ref().expect("pane").selected, 5);
    assert_eq!(v.overlays.queue_scroll, 1);
    let row = v.geometry.queue_list_area.y + 1;
    assert!(v
        .handle_crossterm(mouse_scroll(
            MouseEventKind::ScrollUp,
            v.geometry.queue_list_area.x,
            row
        ))
        .is_none());
    assert_eq!(v.overlays.queue_scroll, 0);
    assert_eq!(v.overlays.queue.as_ref().expect("pane").selected, 5);
    // 80×11 keeps the title, one message and the reserved hint row.
    v.test_backend_mut().resize(80, 11);
    assert!(v.handle_crossterm(Event::Resize(80, 11)).is_none());
    let _ = v.draw();
    assert_eq!(v.overlays.queue_visible, 1);
    assert_eq!(
        v.overlays.queue_scroll, 0,
        "a row the wheel already left outside stays outside"
    );
    assert!(
        !buffer_has(&v, "queued-item-05"),
        "shrink must not pull the off-screen row back\n{}",
        v.test_backend()
    );

    let mut v = TuiView::headless_for_test(80, 24);
    seed_queued_n(&mut v, 7);
    focus_queue(&mut v);
    let _ = v.draw();
    let visible = v.overlays.queue_visible;
    let scroll = v.overlays.queue_scroll;
    let selected = v.overlays.queue.as_ref().expect("pane").selected;
    assert_eq!(visible, 5);
    assert_eq!(
        selected,
        scroll + visible - 1,
        "selected row sits on the last visible line"
    );
    v.test_backend_mut().resize(80, 11);
    assert!(v.handle_crossterm(Event::Resize(80, 11)).is_none());
    let _ = v.draw();
    assert_eq!(v.overlays.queue_visible, 1);
    assert_eq!(v.overlays.queue_scroll, selected);
    let scroll = v.overlays.queue_scroll;
    let visible = v.overlays.queue_visible;
    assert!(selected >= scroll && selected < scroll + visible);
    assert!(
        buffer_has(&v, &format!("queued-item-{selected:02}")),
        "the dropped last line is revealed back into the window\n{}",
        v.test_backend()
    );
}

#[test]
fn queue_card_delete_non_tail_reveals_the_selected_row() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_queued_n(&mut v, 7);
    focus_queue(&mut v);
    let _ = v.draw();
    assert_eq!(v.overlays.queue_visible, 5);
    v.overlays.queue.as_mut().expect("pane").selected = 1;
    v.overlays.queue_scroll = 2;
    let _ = v.draw();
    assert_eq!(
        v.overlays.queue_scroll, 2,
        "draw must not pull a wheeled-away row"
    );
    assert!(v.handle_crossterm(key('d')).is_none());
    v.draw().unwrap();
    assert!(buffer_has(&v, "queued-item-01"));
    let removed = v
        .handle_crossterm(key_code(KeyCode::Char('d')))
        .expect("d removes the visible selected row");
    assert_eq!(removed, InputEvent::QueueRemove("id-1".into()));

    let mut queued = v.queued.clone();
    queued.remove(1);
    v.set_queue(&PromptQueueView {
        unconfirmed: Vec::new(),
        running_prompt_id: Some("running".into()),
        queued,
    });
    let pane = v.overlays.queue.as_ref().expect("pane");
    assert_eq!(pane.selected, 1, "a non-tail delete keeps the index");
    assert!(
        pane.selected >= v.overlays.queue_scroll
            && pane.selected < v.overlays.queue_scroll + v.overlays.queue_visible,
        "the kept index must be inside the window, scroll {}",
        v.overlays.queue_scroll
    );
    let _ = v.draw();
    assert!(
        buffer_has(&v, "queued-item-02"),
        "the row now under the kept index is on screen\n{}",
        v.test_backend()
    );
    assert_eq!(
        v.handle_crossterm(key_code(KeyCode::Char('d'))),
        Some(InputEvent::QueueRemove("id-2".into()))
    );
}

#[test]
fn mixed_queue_preview_scroll_click_and_resize_keep_source_indices() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_queued_n(&mut v, 7);
    v.queued[1].inject = true;
    v.queued[4].inject = true;
    let _ = v.draw();
    let area = v.geometry.queue_list_area;
    assert_eq!(find_row(&v, "Steering 2 · Queued 5"), Some(area.y));
    assert_eq!(find_row(&v, "+4 more"), Some(area.bottom() - 1));
    assert_eq!((v.overlays.queue_scroll, v.overlays.queue_visible), (4, 3));
    assert!(v
        .handle_crossterm(mouse_scroll(MouseEventKind::ScrollUp, area.x, area.y + 1))
        .is_none());
    let _ = v.draw();
    assert_eq!(v.overlays.queue.as_ref().expect("pane").selected, 6);
    assert_eq!(v.geometry.row_hits.len(), 3);
    for (ordinal, &(idx, hit)) in v.geometry.row_hits.iter().enumerate() {
        assert_eq!(idx, ordinal + 3);
        let label = if idx == 4 { "[steer]" } else { "[queued]" };
        assert!(buffer_row(&v, hit.y).contains(&format!("{label} queued-item-{idx:02}")));
    }
    let (_, hit) = v.geometry.row_hits[1];
    assert!(v.handle_crossterm(mouse_down(hit.x, hit.y)).is_none());
    let _ = v.draw();
    assert!(v.overlays.queue_focused());
    assert_eq!(v.overlays.queue.as_ref().expect("pane").selected, 4);
    assert_eq!(v.overlays.queue_visible, 5);
    assert_eq!(v.geometry.row_hits.len(), 5);
    assert!(!buffer_has(&v, "+4 more"));

    v.test_backend_mut().resize(80, 11);
    assert!(v.handle_crossterm(Event::Resize(80, 11)).is_none());
    let _ = v.draw();
    assert_eq!(v.overlays.queue_visible, 1);
    assert_eq!(v.geometry.row_hits.len(), 1);
    assert_eq!(v.geometry.row_hits[0].0, 4);
    assert!(buffer_has(&v, "[steer] queued-item-04"));

    v.test_backend_mut().resize(80, 24);
    assert!(v.handle_crossterm(Event::Resize(80, 24)).is_none());
    let _ = v.draw();
    assert_eq!(v.overlays.queue_visible, 5);
    assert_eq!(v.geometry.row_hits[2].0, 4);
    v.overlays.unfocus_queue();
    let _ = v.draw();
    assert_eq!(v.geometry.row_hits.len(), 3);
    assert_eq!(v.geometry.row_hits[2].0, 4);
    assert!(buffer_has(&v, "+4 more"));
}

#[test]
fn queue_list_header_and_hint_click_do_not_select() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_queued_n(&mut v, 7);
    v.overlays.queue.as_mut().expect("pane").selected = 1;
    let _ = v.draw();
    let area = v.geometry.queue_list_area;
    assert_eq!(area.height, 5, "title, three previews and a hint row");
    let header_y = find_row(&v, "≡ Queued 7").expect("queue title");
    let hint_y = find_row(&v, "↑ to review").expect("unfocused hint");
    assert_eq!((header_y, hint_y), (area.y, area.bottom() - 1));
    assert_eq!(find_row(&v, "+4 more"), Some(hint_y));
    assert_eq!(v.geometry.row_hits.len(), 3);
    assert!(v
        .geometry
        .row_hits
        .iter()
        .all(|(_, hit)| hit.y > header_y && hit.y < hint_y));
    for y in [header_y, hint_y] {
        assert!(v.handle_crossterm(mouse_down(area.x, y)).is_none());
        assert_eq!(v.overlays.queue.as_ref().expect("pane").selected, 1);
        assert!(v.text_selection.is_none());
    }
    let (idx, hit) = v
        .geometry
        .row_hits
        .first()
        .copied()
        .expect("first item row");
    assert_eq!(hit.y, area.y + 1);
    assert!(v.handle_crossterm(mouse_down(hit.x, hit.y)).is_none());
    let pane = v.overlays.queue.as_ref().expect("pane");
    assert!(pane.focused);
    assert_eq!(pane.selected, idx);
}

#[test]
fn open_status_yields_queue_and_restore_on_close() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Status {
        lines: sample_status_lines(),
    }));
    assert!(v.overlays.detail_list.is_some());
    assert!(!v.overlays.queue_painted(), "status takes the card slot");
    v.handle_crossterm(key_code(KeyCode::Esc));
    assert!(v.overlays.detail_list.is_none());
    assert!(
        v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused),
        "closing status restores unfocused queue"
    );
}

#[test]
fn slash_open_queue_focuses_in_place() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlays.queue.as_mut().expect("pane").selected = 1;
    let _ = v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    let pane = v.overlays.queue.as_ref().expect("pane");
    assert!(pane.focused);
    assert_eq!(pane.selected, 1, "/queue must not reset selection");
}

#[test]
fn click_queue_row_focuses() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    let _ = v.draw();
    assert!(
        v.geometry.queue_list_area.height > 0,
        "painted queue must occupy the stacked list slot"
    );
    assert!(
        v.geometry.card_layout.is_none(),
        "queue list must not allocate the Commands/Queue card"
    );
}

#[test]
fn click_queue_item_focuses_that_row() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    let _ = v.draw();
    let (col, row) = v
        .geometry
        .row_hits
        .first()
        .map(|(_, rect)| (rect.x, rect.y))
        .expect("item hit");
    assert!(v.handle_crossterm(mouse_down(col, row)).is_none());
    let pane = v.overlays.queue.as_ref().expect("list");
    assert!(pane.focused);
    assert_eq!(pane.selected, 0);
}

#[test]
fn click_queue_row_from_scrollback_returns_composer_after_down() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_clickable_bash(&mut v);
    seed_two_queued(&mut v);
    let _ = v.draw();
    let (header_col, header_row) = v
        .geometry
        .header_hits
        .first()
        .map(|(_, rect)| (rect.x, rect.y))
        .expect("tool header hit");
    let list_y = v.geometry.queue_list_area.y;
    assert!(
        v.geometry.queue_list_area.height > 0,
        "painted queue must occupy the stacked list slot"
    );
    assert!(
        header_row < list_y,
        "transcript click must be above the queue list ({header_row} < {list_y})"
    );
    assert!(v
        .handle_crossterm(mouse_down(header_col, header_row))
        .is_none());
    assert_eq!(v.focus, Focus::Scrollback);
    let _ = v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    assert!(
        v.overlays.queue.as_ref().is_some_and(|pane| pane.focused),
        "Open(Queue) must focus the list"
    );
    assert_eq!(
        v.focus,
        Focus::Input,
        "focusing the queue list must return composer focus"
    );
    assert_eq!(v.overlays.queue.as_ref().map(|pane| pane.selected), Some(1));
    // Down-off-last must restore Input even if TuiView.focus was left on scrollback.
    v.focus = Focus::Scrollback;
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert!(
        v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused),
        "Down off the last row must unfocus, not hide"
    );
    assert_eq!(v.focus, Focus::Input);
    assert!(v.handle_crossterm(key('z')).is_none());
    assert_eq!(v.input.buffer(), "z");
}

#[test]
fn unfocused_queue_outside_click_does_not_swallow() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_clickable_bash(&mut v);
    seed_two_queued(&mut v);
    let _ = v.draw();
    assert!(v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused));
    let (col, row) = v
        .geometry
        .header_hits
        .first()
        .map(|(_, rect)| (rect.x, rect.y))
        .expect("tool header hit");
    assert!(
        v.geometry.queue_list_area.height > 0,
        "painted queue must occupy the stacked list slot"
    );
    assert!(
        row < v.geometry.queue_list_area.y,
        "click target must be above the queue list ({row} < {})",
        v.geometry.queue_list_area.y
    );
    assert!(v.handle_crossterm(mouse_down(col, row)).is_none());
    assert_eq!(
        v.focus,
        Focus::Scrollback,
        "unfocused queue must not swallow transcript clicks"
    );
    assert!(v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused));
}

#[test]
fn narrow_queue_keeps_confirm_and_cancel_hints() {
    for width in [20, 40, 80] {
        let mut v = TuiView::headless_for_test(width, 24);
        seed_two_queued(&mut v);
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.draw().unwrap();
        assert!(buffer_has(&v, "Enter"), "{}", v.test_backend());
        assert!(buffer_has(&v, "Esc"), "{}", v.test_backend());
        if width >= 40 {
            assert!(buffer_has(&v, "x interrupt"), "{}", v.test_backend());
        }
    }
}

#[test]
fn status_line_omits_queued_and_action_starts_at_column_zero() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_model("model");
    seed_two_queued(&mut v);
    let status: String = v
        .prepare_status_line(40)
        .spans
        .iter()
        .map(|span| span.content.clone())
        .collect();
    assert!(!status.contains("queued"), "{status}");
    v.input.set_text("guidance");
    let action = v.prepare_action_line(40, false, false);
    let text: String = action
        .spans
        .iter()
        .map(|span| span.content.clone())
        .collect();
    assert_eq!(text, "Enter steer · Ctrl+Q queue");
    assert!(!text.starts_with(' '));
    assert_eq!(action.spans[0].content, "Enter");
    assert_eq!(action.spans[0].style.fg, Some(rgb(FG)));
    assert_eq!(action.spans[1].content, " steer");
    assert_eq!(action.spans[1].style.fg, Some(rgb(MUTED)));
    assert_eq!(action.spans[2].content, " · ");
    assert_eq!(action.spans[2].style.fg, Some(rgb(DIM)));
    assert_eq!(action.spans[3].content, "Ctrl+Q");
    assert_eq!(action.spans[3].style.fg, Some(rgb(FG)));
    assert_eq!(action.spans[4].content, " queue");
    assert_eq!(action.spans[4].style.fg, Some(rgb(MUTED)));

    let idle = TuiView::headless_for_test(80, 24);
    let help = idle.prepare_action_line(40, false, false);
    assert_eq!(help.spans[0].content, "?");
    assert_eq!(help.spans[0].style.fg, Some(rgb(FG)));
    assert_eq!(help.spans[1].content, " help");
    assert_eq!(help.spans[1].style.fg, Some(rgb(MUTED)));
}
