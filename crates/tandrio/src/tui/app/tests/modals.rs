use super::*;
use crate::tui::overlays::tasks::TasksViewMode;

#[test]
fn tui_view_hosts_help_overlay_command() {
    use crate::ui::{OverlayAck, OverlayCommand, OverlayKind, OverlayOpen};

    let mut v = TuiView::headless_for_test(80, 24);
    assert!(v.hosts_overlays());
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Help {
            session_id: "s".into()
        })),
        OverlayAck::Hosted
    );
    assert!(v.overlay_open(OverlayKind::Help));
    assert_eq!(
        v.overlay(OverlayCommand::Close(OverlayKind::Help)),
        OverlayAck::Hosted
    );
    assert!(!v.overlay_open(OverlayKind::Help));
}

#[test]
fn context_overlay_opens_from_one_snapshot_without_requery() {
    let report = Arc::new(shell::ContextReport {
        model: "context-test".into(),
        window: Some(64_000),
        used: Some(16_000),
        estimate: Some(16_000),
        space: Some(shell::Space {
            remaining: 48_000,
            free: 38_400,
            buffer: 9_600,
            at: 51_200,
            until: 35_200,
        }),
        breakdown: shell::Breakdown {
            sources: vec![shell::SourceRow {
                name: "Messages".into(),
                tokens: 16_000,
                items: vec![],
            }],
            prompts: vec![shell::PromptRow {
                index: Some(18),
                ordinal: 0,
                input: 6_500,
                reply: 1_500,
                tools: 8_000,
                items: vec![("Image ×1".into(), 6_000)],
            }],
        },
        ..Default::default()
    });
    let mut v = TuiView::headless_for_test(120, 40);
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Context {
            report: report.clone(),
        })),
        OverlayAck::Hosted
    );
    v.draw().unwrap();
    let state = v.overlays.detail_list.as_ref().expect("context overlay");
    let crate::tui::overlays::DetailListKind::Context(panel) = &state.kind else {
        panic!("expected context panel")
    };
    assert!(Arc::ptr_eq(&report, &panel.report));
    assert!(buffer_has(&v, "Context Details"), "{}", v.test_backend());
    assert!(buffer_has(&v, "Messages"), "{}", v.test_backend());
}

#[test]
fn rewind_confirm_accepts_only_yes_or_no() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::RewindConfirm {
        target: 2,
        preview: "latest turn".into(),
    }));
    assert!(v.handle_crossterm(key('y')).is_none());
    v.draw().unwrap();
    assert!(matches!(
        v.handle_crossterm(key('y')),
        Some(InputEvent::RewindConfirm { target: 2 })
    ));
    v.overlay(OverlayCommand::Open(OverlayOpen::RewindConfirm {
        target: 2,
        preview: "latest turn".into(),
    }));
    assert!(v.handle_crossterm(key('a')).is_none());
    v.overlay(OverlayCommand::Open(OverlayOpen::RewindConfirm {
        target: 2,
        preview: "latest turn".into(),
    }));
    assert!(matches!(
        v.handle_crossterm(key('n')),
        Some(InputEvent::RewindCancel)
    ));
}

#[test]
fn destructive_confirmations_start_on_cancel_and_ignore_held_keys() {
    for (open, cancel, confirm) in [
        (
            OverlayOpen::Delete,
            InputEvent::DeleteCancel,
            InputEvent::DeleteConfirm,
        ),
        (
            OverlayOpen::RewindConfirm {
                target: 4,
                preview: "review".into(),
            },
            InputEvent::RewindCancel,
            InputEvent::RewindConfirm { target: 4 },
        ),
    ] {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(open.clone()));
        v.draw().unwrap();
        assert!(buffer_has(&v, "(●) Cancel"));
        assert_eq!(v.handle_crossterm(key_enter()), Some(cancel));
        v.overlay(OverlayCommand::Open(open));
        v.draw().unwrap();
        v.handle_crossterm(key_code(KeyCode::Up));
        assert_eq!(v.handle_crossterm(key_enter()), None);
        v.draw().unwrap();
        for code in [KeyCode::Enter, KeyCode::Char('y')] {
            assert!(v
                .handle_crossterm(Event::Key(KeyEvent::new_with_kind(
                    code,
                    KeyModifiers::NONE,
                    KeyEventKind::Repeat,
                )))
                .is_none());
        }
        assert_eq!(v.handle_crossterm(key_enter()), Some(confirm));
    }
}

#[test]
fn destructive_confirmations_ignore_unseen_navigation_and_unpainted_choices() {
    for (open, cancel, confirm) in [
        (
            OverlayOpen::Delete,
            InputEvent::DeleteCancel,
            InputEvent::DeleteConfirm,
        ),
        (
            OverlayOpen::RewindConfirm {
                target: 4,
                preview: "review".into(),
            },
            InputEvent::RewindCancel,
            InputEvent::RewindConfirm { target: 4 },
        ),
    ] {
        let mut v = TuiView::headless_for_test(80, 24);
        let old = Instant::now();
        v.overlay(OverlayCommand::Open(open.clone()));
        v.draw().unwrap();
        let action = v.geometry.card_layout.as_ref().unwrap().row_hits[0].1;
        for navigation in [
            key_code(KeyCode::Up),
            key('k'),
            key_code(KeyCode::PageUp),
            mouse_scroll(MouseEventKind::ScrollUp, action.x, action.y),
            mouse_down(action.x, action.y),
        ] {
            let enter = Instant::now();
            v.handle_crossterm_at(navigation, old);
            v.draw().unwrap();
            assert_eq!(
                v.handle_crossterm_at(key_enter(), enter).as_ref(),
                Some(&cancel)
            );
            v.overlay(OverlayCommand::Open(open.clone()));
            v.draw().unwrap();
        }
        let before_selection = Instant::now();
        v.handle_crossterm(key_code(KeyCode::Up));
        assert_eq!(v.handle_crossterm(key_enter()), None);
        v.draw().unwrap();
        assert_eq!(v.handle_crossterm_at(key_enter(), before_selection), None);
        assert_eq!(v.handle_crossterm(key_enter()), Some(confirm));
    }
}

#[test]
fn destructive_confirmations_require_a_fresh_key_for_this_painted_target() {
    for (open, confirmed) in [
        (OverlayOpen::Delete, InputEvent::DeleteConfirm),
        (
            OverlayOpen::RewindConfirm {
                target: 4,
                preview: "review".into(),
            },
            InputEvent::RewindConfirm { target: 4 },
        ),
    ] {
        let mut v = TuiView::headless_for_test(80, 24);
        let previous = match &open {
            OverlayOpen::RewindConfirm { .. } => OverlayOpen::RewindConfirm {
                target: 2,
                preview: "previous target".into(),
            },
            _ => open.clone(),
        };
        v.overlay(OverlayCommand::Open(previous));
        v.draw().unwrap();
        let queued = Instant::now();
        v.overlay(OverlayCommand::Open(open));
        v.draw().unwrap();
        assert_eq!(v.handle_crossterm_at(key('y'), queued), None);
        v.handle_crossterm(key_code(KeyCode::Up));
        assert_eq!(v.handle_crossterm_at(key_enter(), queued), None);
        v.test_backend_mut().resize(8, 9);
        v.handle_crossterm(Event::Resize(8, 9));
        assert_eq!(v.handle_crossterm(key('Y')), None);
        v.draw().unwrap();
        assert!(!buffer_has(&v, "Delete") && !buffer_has(&v, "Rewind"));
        assert!(buffer_has(&v, "Resize"), "{}", v.test_backend());
        assert_eq!(v.handle_crossterm(key('y')), None, "only markers fit");
        assert_eq!(v.handle_crossterm(key_enter()), None);
        v.test_backend_mut().resize(80, 24);
        v.handle_crossterm(Event::Resize(80, 24));
        v.draw().unwrap();
        assert_eq!(v.handle_crossterm(key_enter()), Some(confirmed));
    }
}

#[test]
fn wheel_outside_confirmation_and_permissions_cannot_move_selection() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Delete));
    v.draw().unwrap();
    let area = v.geometry.card_layout.as_ref().unwrap().body;
    v.handle_crossterm(mouse_scroll(MouseEventKind::ScrollUp, area.x, area.y - 2));
    assert_eq!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::DeleteCancel)
    );
    v.overlay(OverlayCommand::Open(OverlayOpen::Permissions {
        trust: shell::WorkspaceTrust::Trusted,
        configured: shell::PermissionMode::Default,
    }));
    v.draw().unwrap();
    let area = v.geometry.card_layout.as_ref().unwrap().body;
    v.handle_crossterm(mouse_scroll(MouseEventKind::ScrollDown, area.x, area.y - 2));
    assert_eq!(v.overlays.permissions.as_ref().unwrap().selected, 0);
    v.handle_crossterm(mouse_scroll(MouseEventKind::ScrollDown, area.x, area.y));
    v.draw().unwrap();
    assert_eq!(v.overlays.permissions.as_ref().unwrap().selected, 1);
    assert!(buffer_row(&v, area.y).contains("✓ default"));
    assert!(buffer_row(&v, area.y + 1).contains("›   accept-edits"));
}

#[test]
fn delete_confirm_accepts_only_yes_or_no() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Delete));
    assert!(v.handle_crossterm(key('Y')).is_none());
    v.draw().unwrap();
    assert!(matches!(
        v.handle_crossterm(key('y')),
        Some(InputEvent::DeleteConfirm)
    ));
    v.overlay(OverlayCommand::Open(OverlayOpen::Delete));
    assert!(v.handle_crossterm(key('a')).is_none());
    v.overlay(OverlayCommand::Open(OverlayOpen::Delete));
    assert!(matches!(
        v.handle_crossterm(key('n')),
        Some(InputEvent::DeleteCancel)
    ));
}

#[test]
fn delete_confirm_card_shows_permanent_delete_and_return_home_action() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Delete));
    let _ = v.draw();
    assert!(buffer_has(&v, "Delete this session permanently?"));
    assert!(buffer_has(&v, "Remove history and return to shell"));
    assert!(buffer_has(&v, "Cancel"));
}

#[test]
fn new_session_warning_requires_painted_consequences_and_defaults_to_cancel() {
    let choice = crate::ui::NewSessionChoice {
        source_session_id: "current".into(),
        worktree: true,
        remember: Some(crate::config::WorktreePreference::Always),
    };
    let open = OverlayCommand::Open(OverlayOpen::NewSessionConfirm(choice.clone()));
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(open.clone());
    assert!(v.handle_crossterm(key('y')).is_none());
    v.draw().unwrap();
    assert!(buffer_has(&v, "Start a new session?"));
    assert!(buffer_has(&v, "Stop agents and background tasks"));
    assert!(buffer_has(&v, "(●) Cancel"));
    assert!(!buffer_has(&v, "y delete"));
    assert_eq!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::NewSessionDecision(None))
    );
    for event in [
        key('n'),
        key_code(KeyCode::Esc),
        key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL),
    ] {
        v.overlay(open.clone());
        v.draw().unwrap();
        assert_eq!(
            v.handle_crossterm(event),
            Some(InputEvent::NewSessionDecision(None))
        );
        assert!(!v.overlay_open(OverlayKind::NewSessionConfirm));
    }
    v.overlay(open.clone());
    v.draw().unwrap();
    assert_eq!(
        v.handle_crossterm(key('y')),
        Some(InputEvent::NewSessionDecision(Some(choice)))
    );
    let mut narrow = TuiView::headless_for_test(22, 12);
    narrow.overlay(open);
    narrow.draw().unwrap();
    assert!(narrow.handle_crossterm(key('y')).is_none());
    assert_eq!(
        narrow.handle_crossterm(key_code(KeyCode::Esc)),
        Some(InputEvent::NewSessionDecision(None))
    );
}

#[test]
fn fork_overlay_renders_choices_and_handles_selection_and_cancel() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Fork {
        kind: crate::ui::WorktreeChoiceKind::Fork,
        title: Some("Alt path".into()),
        dirty: false,
    }));
    v.draw().unwrap();
    assert!(buffer_has(
        &v,
        "Where should the forked conversation run? · Alt path"
    ));
    let current = buffer_row(&v, find_row(&v, "› Use current Git worktree").unwrap());
    let new = buffer_row(&v, find_row(&v, "Create new Git worktree").unwrap());
    let (current_label, _) = current
        .split_once("Keep using the current working directory.")
        .unwrap();
    let (new_label, _) = new
        .split_once("Start from HEAD in a separate directory.")
        .unwrap();
    assert_eq!(current_label.width(), new_label.width());
    assert!(buffer_has(&v, "☐ Remember for /new and /fork"));
    assert!(!buffer_has(&v, "Always worktree"));
    assert!(!buffer_has(&v, "Never worktree"));

    assert_eq!(
        v.handle_crossterm(key_code(KeyCode::Enter)),
        Some(InputEvent::ForkConfirm {
            kind: crate::ui::WorktreeChoiceKind::Fork,
            worktree: false,
            remember: None,
            title: Some("Alt path".into()),
        })
    );
    assert!(!v.overlay_open(OverlayKind::Fork));

    v.overlay(OverlayCommand::Open(OverlayOpen::Fork {
        kind: crate::ui::WorktreeChoiceKind::Fork,
        title: Some("WT path".into()),
        dirty: true,
    }));
    v.draw().unwrap();
    assert!(buffer_has(&v, "Keep working with uncommitted changes."));
    assert!(buffer_has(
        &v,
        "Start from HEAD without uncommitted changes."
    ));
    assert_eq!(v.handle_crossterm(key_code(KeyCode::Down)), None);
    v.draw().unwrap();
    assert!(buffer_has(&v, "› Create new Git worktree"));
    assert!(buffer_has(
        &v,
        "Start from HEAD without uncommitted changes."
    ));
    assert!(buffer_has(&v, "Keep working with uncommitted changes."));
    assert_eq!(v.handle_crossterm(key(' ')), None);
    assert_eq!(v.handle_crossterm(key(' ')), None);
    assert_eq!(
        v.handle_crossterm(key_code(KeyCode::Enter)),
        Some(InputEvent::ForkConfirm {
            kind: crate::ui::WorktreeChoiceKind::Fork,
            worktree: true,
            remember: None,
            title: Some("WT path".into()),
        })
    );
    assert!(!v.overlay_open(OverlayKind::Fork));

    v.overlay(OverlayCommand::Open(OverlayOpen::Fork {
        kind: crate::ui::WorktreeChoiceKind::Fork,
        title: None,
        dirty: false,
    }));
    assert_eq!(v.handle_crossterm(key(' ')), None);
    assert_eq!(
        v.handle_crossterm(key_code(KeyCode::Esc)),
        Some(InputEvent::ForkCancel)
    );
    assert!(!v.overlay_open(OverlayKind::Fork));

    v.overlay(OverlayCommand::Open(OverlayOpen::Fork {
        kind: crate::ui::WorktreeChoiceKind::New,
        title: None,
        dirty: true,
    }));
    v.draw().unwrap();
    assert!(buffer_has(&v, "Where should the new conversation run?"));
    assert!(buffer_has(&v, "› Use current Git worktree"));
    assert!(buffer_has(&v, "Create new Git worktree"));
    assert!(buffer_has(
        &v,
        "Start from HEAD without uncommitted changes."
    ));
    assert!(buffer_has(&v, "☐ Remember for /new and /fork"));
    assert_eq!(v.handle_crossterm(key(' ')), None);
    v.draw().unwrap();
    assert!(buffer_has(&v, "☑ Remember for /new and /fork"));
    assert_eq!(v.handle_crossterm(key_code(KeyCode::Down)), None);
    assert_eq!(v.handle_crossterm(key_code(KeyCode::Down)), None);
    assert_eq!(
        v.handle_crossterm(key_code(KeyCode::Enter)),
        Some(InputEvent::ForkConfirm {
            kind: crate::ui::WorktreeChoiceKind::New,
            worktree: true,
            remember: Some(crate::config::WorktreePreference::Always),
            title: None,
        })
    );

    v.overlay(OverlayCommand::Open(OverlayOpen::Fork {
        kind: crate::ui::WorktreeChoiceKind::New,
        title: None,
        dirty: false,
    }));
    assert_eq!(v.handle_crossterm(key(' ')), None);
    assert_eq!(
        v.handle_crossterm(key_code(KeyCode::Enter)),
        Some(InputEvent::ForkConfirm {
            kind: crate::ui::WorktreeChoiceKind::New,
            worktree: false,
            remember: Some(crate::config::WorktreePreference::Never),
            title: None,
        })
    );
}

#[test]
fn ctrl_d_is_ignored_while_modal_overlay_is_open() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: ([picker_entry(
            "/tmp/first.jsonl",
            "First conversation",
            "first",
        )])
        .to_vec(),
    }));
    assert!(v
        .handle_crossterm(key_mod(KeyCode::Char('d'), KeyModifiers::CONTROL))
        .is_none());
    assert!(v.overlays.resume.is_some());
    v.overlay(OverlayCommand::Close(OverlayKind::Resume));
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Help {
            session_id: "sess".into(),
        })),
        OverlayAck::Hosted
    );
    assert!(v
        .handle_crossterm(key_mod(KeyCode::Char('d'), KeyModifiers::CONTROL))
        .is_none());
    assert!(v.overlays.help.is_some());
}

#[test]
fn rewind_ctrl_n_does_not_confirm_no() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::RewindConfirm {
        target: 2,
        preview: "latest turn".into(),
    }));
    assert!(v
        .handle_crossterm(key_mod(KeyCode::Char('n'), KeyModifiers::CONTROL))
        .is_none());
    assert!(v.overlays.rewind.is_some());
}

#[test]
fn mention_backspace_deletes_whole_chip() {
    let (_dir, mut v) = mention_temp_view(&[("src/main.rs", "fn main() {}\n")]);
    type_chars(&mut v, "@src");
    v.handle_crossterm(key_code(KeyCode::Tab));
    assert_eq!(v.input.buffer(), "@\"src/main.rs\" ");
    v.handle_crossterm(key_code(KeyCode::Backspace));
    assert_eq!(v.input.buffer(), "@\"src/main.rs\"");
    v.handle_crossterm(key_code(KeyCode::Backspace));
    assert_eq!(v.input.buffer(), "");
}

#[test]
fn mention_card_is_not_modal_overlay() {
    let (_dir, mut v) = mention_temp_view(&[("src/main.rs", "fn main() {}\n")]);
    type_chars(&mut v, "@src");
    let _ = v.draw();
    assert!(v.input.mention_open());
    assert!(!v.modal_overlay_open());
    assert!(!v.slash_card_open());
}

#[test]
fn slash_overlay_tab_and_enter() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.handle_crossterm(key('/'));
    let _ = v.draw();
    assert!(
        buffer_has(&v, "Commands"),
        "slash palette must render as a card\n{}",
        v.test_backend()
    );
    assert!(buffer_has(&v, "/help"));
    assert!(
        (0..v.test_backend().buffer().area().height)
            .any(|y| buffer_row(&v, y).contains('╭') || buffer_row(&v, y).contains('╮')),
        "slash card must use a rounded border\n{}",
        v.test_backend()
    );
    v.handle_crossterm(key_code(KeyCode::Tab));
    assert_eq!(v.input.buffer(), "/help ");
    assert!(!v.input.overlay_open());
    let _ = v.draw();
    assert!(
        !buffer_has(&v, "Commands"),
        "Tab must close the slash card after completing the command with a trailing space\n{}",
        v.test_backend()
    );
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::Line(s)) if s == "/help "
    ));
}

#[test]
fn help_modal_is_centered_and_not_a_bottom_card() {
    let mut v = TuiView::headless_for_test(80, 26);
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Help {
            session_id: "sess-1".into(),
        })),
        OverlayAck::Hosted
    );
    let _ = v.draw();
    assert!(
        v.geometry.card_layout.is_none(),
        "help must not use the 8-row card"
    );
    assert!(buffer_has(&v, "Help"), "{}", v.test_backend());
    assert!(buffer_has(&v, "[X]"), "{}", v.test_backend());
    assert!(buffer_has(&v, "Type to search"), "{}", v.test_backend());
    assert!(!buffer_has(&v, "session sess-1"), "{}", v.test_backend());
    assert!(buffer_has(&v, "Keyboard"), "{}", v.test_backend());
    assert!(buffer_has(&v, "↑/↓ select"), "{}", v.test_backend());
    let popup = v.overlays.modal_chrome.popup_area.expect("popup");
    assert!(popup.x > 0, "centered, not full width");
    assert!(popup.y > 0, "not glued to the top");
    let search_y = find_row(&v, "Type to search").expect("search");
    let buf = v.test_backend().buffer();
    let popup = v.overlays.modal_chrome.popup_area.expect("popup");
    let divider_y = search_y + 1;
    assert!(
        (popup.x + 1..popup.right().saturating_sub(1)).any(|x| buf[(x, divider_y)].symbol() == "─"),
        "search must sit on a divider\n{}",
        v.test_backend()
    );
}

#[test]
fn help_overlay_lists_shortcuts_and_esc_closes() {
    let mut v = TuiView::headless_for_test(80, 26);
    v.echo_user("hello");
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Help {
            session_id: "sess-1".into(),
        })),
        OverlayAck::Hosted
    );
    let _ = v.draw();
    assert!(buffer_has(&v, "Help"), "{}", v.test_backend());
    assert!(buffer_has(&v, "Keyboard"), "{}", v.test_backend());
    assert!(!buffer_has(&v, "session sess-1"), "{}", v.test_backend());
    assert!(buffer_has(&v, "Esc"), "{}", v.test_backend());
    for _ in 0..20 {
        assert!(v.handle_crossterm(key_code(KeyCode::PageDown)).is_none());
    }
    let _ = v.draw();
    assert!(
        buffer_has(&v, "/exit") || buffer_has(&v, "/resume") || buffer_has(&v, "Commands"),
        "{}",
        v.test_backend()
    );
    assert!(
            !v.transcript
                .entries()
                .iter()
                .any(|entry| matches!(entry, TranscriptEntry::System { text, .. } if text.contains("session sess-1"))),
            "help overlay must not dump into transcript"
        );
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(v.overlays.help.is_none());
    let _ = v.draw();
    assert!(!buffer_has(&v, "Keyboard") || buffer_has(&v, "hello"));
}

#[test]
fn help_overlay_unfocuses_input_box() {
    let mut v = TuiView::headless_for_test(80, 24);
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Help {
            session_id: "sess-1".into(),
        })),
        OverlayAck::Hosted
    );
    let _ = v.draw();
    let input = v.geometry.input_area;
    let cell = &v.test_backend().buffer()[(input.x, input.y)];
    assert!(!v.composer_has_focus());
    assert_eq!(cell.symbol(), " ", "hide the intersecting input border");
    assert_ne!(cell.fg, rgb(BORDER_FOCUS));
}

#[test]
fn settings_right_expands_the_focused_row() {
    let mut v = TuiView::headless_for_test(100, 40);
    v.overlay(OverlayCommand::Open(OverlayOpen::Settings {
        snapshot: sample_snapshot(),
    }));
    let _ = v.draw();
    for _ in 0..3 {
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    }
    assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
    let _ = v.draw();
    assert!(
        popup_has(&v, "Does not change this session"),
        "right arrow must expand the focused setting\n{}",
        v.test_backend()
    );
    assert!(!popup_has(&v, "This session only"));
    v.handle_crossterm(key_code(KeyCode::Left));
    let _ = v.draw();
    assert!(!popup_has(&v, "Does not change this session"));
}

#[test]
fn settings_tui_enter_opens_choices_and_does_not_submit() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_input("draft");
    v.overlay(OverlayCommand::Open(OverlayOpen::Settings {
        snapshot: sample_snapshot(),
    }));
    let event = v.handle_crossterm(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    assert_eq!(event, None);
    v.draw().unwrap();
    assert!(buffer_has(&v, "Settings · Permission mode"));
    assert!(buffer_has(&v, "✓ default"));
    v.handle_crossterm(key_code(KeyCode::Esc));
    assert!(v.overlay_open(OverlayKind::Settings));
    assert_eq!(v.input_text(), "draft");
}

#[test]
fn settings_preserve_custom_threshold_and_explain_restricted_permission() {
    let mut v = TuiView::headless_for_test(84, 24);
    let mut snapshot = sample_snapshot();
    snapshot.threshold = 83;
    snapshot.workspace_trust = shell::WorkspaceTrust::Untrusted;
    snapshot.permission_auto = true;
    v.overlay(OverlayCommand::Open(OverlayOpen::Settings { snapshot }));
    v.handle_crossterm(key_enter());
    v.draw().unwrap();
    assert!(
        buffer_has(&v, "✓ default") && buffer_has(&v, "Limited"),
        "{}",
        v.test_backend()
    );
    assert!(!buffer_has(&v, "✓ auto"));
    v.handle_crossterm(key_code(KeyCode::Esc));
    type_chars(&mut v, "/threshold");
    v.handle_crossterm(key_code(KeyCode::Down));
    v.handle_crossterm(key_enter());
    v.draw().unwrap();
    assert!(buffer_has(&v, "✓ 83%"), "{}", v.test_backend());
    assert_eq!(v.handle_crossterm(key_enter()), None);
}

#[test]
fn threshold_custom_input_rejects_invalid_numbers_and_preserves_previous_value() {
    use crate::settings_menu::SettingChoice;
    let mut v = TuiView::headless_for_test(60, 16);
    v.overlay(OverlayCommand::Open(OverlayOpen::Settings {
        snapshot: sample_snapshot(),
    }));
    type_chars(&mut v, "/threshold");
    v.handle_crossterm(key_code(KeyCode::Down));
    v.handle_crossterm(key_enter());
    for bad in ["0", "101", "5555", "-1", "1.5"] {
        type_chars(&mut v, bad);
        assert_eq!(v.handle_crossterm(key_enter()), None);
        assert!(v.overlays.modal_list.setting_picker.is_some());
        v.handle_crossterm(key_code(KeyCode::Esc));
    }
    type_chars(&mut v, "83");
    assert_eq!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::SelectSetting(SettingChoice::Threshold(83)))
    );
    assert_eq!(v.overlays.modal_list.query, "threshold");
    let mut snapshot = sample_snapshot();
    snapshot.threshold = 83;
    v.overlay(OverlayCommand::Refresh(OverlayRefresh::Settings {
        snapshot,
    }));
    v.draw().unwrap();
    assert!(buffer_has(&v, "› ✓ 83%"), "{}", v.test_backend());
    assert!(buffer_has(&v, "Type 1–100%"));
    assert_eq!(v.handle_crossterm(key_enter()), None);
    type_chars(&mut v, "84");
    assert_eq!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::SelectSetting(SettingChoice::Threshold(84)))
    );
}

#[test]
fn startup_model_picker_search_and_details_preserve_target() {
    use crate::settings_menu::{SettingChoice, StartupWrite};
    let mut v = TuiView::headless_for_test(42, 14);
    let mut snap = sample_snapshot();
    let shared = "workspace-reasoning-code-model-version-2026";
    let model = |provider: &str| StartupWrite {
        model_id: shared.into(),
        provider: Some(provider.into()),
        clear_provider: false,
    };
    let target = model("provider-beta");
    snap.startup_model = model("provider-alpha");
    snap.startup_choices = vec![snap.startup_model.clone(), target.clone()];
    v.overlay(OverlayCommand::Open(OverlayOpen::Settings {
        snapshot: snap,
    }));
    type_chars(&mut v, "/startup");
    v.handle_crossterm(key_code(KeyCode::Down));
    v.handle_crossterm(key_enter());
    v.draw().unwrap();
    assert!(
        buffer_has(&v, "alpha]") && buffer_has(&v, "beta]"),
        "{}",
        v.test_backend()
    );
    v.handle_crossterm(Event::Paste("not-a-match".into()));
    assert_eq!(v.handle_crossterm(key_enter()), None);
    v.handle_crossterm(key_code(KeyCode::Esc));
    type_chars(&mut v, "2026 [provider-beta");
    v.handle_crossterm(key_code(KeyCode::Right));
    v.draw().unwrap();
    assert!(
        buffer_has(&v, "workspace-reasoning") && buffer_has(&v, "beta]"),
        "{}",
        v.test_backend()
    );
    assert_eq!(v.handle_crossterm(key_enter()), None);
    v.handle_crossterm(key_code(KeyCode::Left));
    assert_eq!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::SelectSetting(SettingChoice::StartupModel(
            target.clone()
        )))
    );
    assert_eq!(v.overlays.modal_list.query, "startup");
    let mut updated = sample_snapshot();
    updated.startup_model = target.clone();
    updated.startup_choices = vec![target, "another".into()];
    v.overlay(OverlayCommand::Refresh(OverlayRefresh::Settings {
        snapshot: updated.clone(),
    }));
    v.draw().unwrap();
    assert!(buffer_has(&v, "Search: 2026 [provider-beta"));
    assert!(buffer_has(&v, "› ✓ "), "{}", v.test_backend());
    assert_eq!(v.handle_crossterm(key_enter()), None);
    v.handle_crossterm(key_code(KeyCode::Esc));
    v.handle_crossterm(key_code(KeyCode::Down));
    updated.startup_choices[1] = "replacement".into();
    v.overlay(OverlayCommand::Refresh(OverlayRefresh::Settings {
        snapshot: updated,
    }));
    assert_eq!(
        v.handle_crossterm(key_enter()),
        None,
        "a removed model cannot redirect Enter"
    );
    v.draw().unwrap();
    v.handle_crossterm(key_code(KeyCode::End));
    assert_eq!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::SelectSetting(SettingChoice::StartupModel(
            "replacement".into()
        )))
    );
}

#[test]
fn settings_picker_rejects_wheel_captured_on_parent() {
    use crate::settings_menu::SettingChoice;

    for redraw in [false, true] {
        let mut v = TuiView::headless_for_test(84, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Settings {
            snapshot: sample_snapshot(),
        }));
        type_chars(&mut v, "/startup");
        v.handle_crossterm(key_code(KeyCode::Down));
        v.draw().unwrap();
        let row = find_row(&v, "Startup model").unwrap();
        let captured = Instant::now();
        v.handle_crossterm_at(key_enter(), captured);
        if redraw {
            v.draw().unwrap();
        }
        v.handle_crossterm_at(mouse_scroll(MouseEventKind::ScrollDown, 16, row), captured);
        assert_eq!(v.handle_crossterm(key_enter()), None, "redraw={redraw}");

        v.draw().unwrap();
        let row = find_row(&v, "gpt-5-mini").unwrap();
        v.handle_crossterm(mouse_scroll(MouseEventKind::ScrollDown, 16, row));
        assert_eq!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::SelectSetting(SettingChoice::StartupModel(
                "gpt-5-mini".into()
            )))
        );
    }
}

#[test]
fn settings_model_refresh_rejects_clicks_captured_for_the_old_list() {
    use crate::settings_menu::SettingChoice;

    for redraw_before_delivery in [false, true] {
        let mut v = TuiView::headless_for_test(84, 24);
        let mut snapshot = sample_snapshot();
        v.overlay(OverlayCommand::Open(OverlayOpen::Settings {
            snapshot: snapshot.clone(),
        }));
        type_chars(&mut v, "/startup");
        v.handle_crossterm(key_code(KeyCode::Down));
        v.handle_crossterm(key_enter());
        v.handle_crossterm(key_code(KeyCode::Down));
        v.draw().unwrap();
        let y = find_row(&v, "gpt-5-mini").unwrap();
        let captured = Instant::now();
        snapshot.startup_choices[1] = "replacement".into();
        v.overlay(OverlayCommand::Refresh(OverlayRefresh::Settings {
            snapshot,
        }));
        if redraw_before_delivery {
            v.draw().unwrap();
        }
        v.handle_crossterm_at(mouse_scroll(MouseEventKind::ScrollUp, 16, y), captured);
        v.handle_crossterm_at(mouse_down(16, y), captured);
        v.handle_crossterm_at(mouse_up(16, y), captured);
        assert_eq!(
            v.handle_crossterm(key_enter()),
            None,
            "redraw={redraw_before_delivery}"
        );

        v.draw().unwrap();
        let y = find_row(&v, "replacement").unwrap();
        v.handle_crossterm(mouse_down(16, y));
        v.handle_crossterm(mouse_up(16, y));
        assert_eq!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::SelectSetting(SettingChoice::StartupModel(
                "replacement".into()
            )))
        );
    }
}

#[test]
fn settings_hidden_parent_does_not_consume_picker_shortcuts() {
    use crate::settings_menu::SettingChoice;
    let mut v = TuiView::headless_for_test(84, 24);
    let mut snapshot = sample_snapshot();
    v.overlay(OverlayCommand::Open(OverlayOpen::Settings {
        snapshot: snapshot.clone(),
    }));
    type_chars(&mut v, "/queue");
    v.handle_crossterm(key_code(KeyCode::Down));
    v.handle_crossterm(key_enter());
    v.handle_crossterm(key_code(KeyCode::Home));
    assert_eq!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::SelectSetting(SettingChoice::FollowUp(
            FollowUpBehavior::Steer
        )))
    );
    snapshot.follow_up = FollowUpBehavior::Steer;
    v.overlay(OverlayCommand::Refresh(OverlayRefresh::Settings {
        snapshot,
    }));
    v.handle_crossterm(key_code(KeyCode::End));
    assert_eq!(
        v.handle_crossterm(key(' ')),
        Some(InputEvent::SelectSetting(SettingChoice::FollowUp(
            FollowUpBehavior::Queue
        )))
    );
    v.handle_crossterm(key_code(KeyCode::Left));
    v.draw().unwrap();
    assert!(buffer_has(&v, "No matches") && v.overlays.modal_list.search_active);
}

#[test]
fn settings_filtered_model_keeps_details_and_returns_to_search() {
    let mut v = TuiView::headless_for_test(84, 24);
    let mut snapshot = sample_snapshot();
    snapshot.startup_model = "gpt-5-mini".into();
    v.overlay(OverlayCommand::Open(OverlayOpen::Settings {
        snapshot: snapshot.clone(),
    }));
    type_chars(&mut v, "/mini");
    v.handle_crossterm(key_code(KeyCode::Down));
    v.handle_crossterm(key_enter());
    v.handle_crossterm(key_code(KeyCode::Home));
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::SelectSetting(_))
    ));
    snapshot.startup_model = "gpt-5".into();
    v.overlay(OverlayCommand::Refresh(OverlayRefresh::Settings {
        snapshot,
    }));
    v.handle_crossterm(key_code(KeyCode::Right));
    v.draw().unwrap();
    assert!(buffer_has(&v, "←/Esc back"), "{}", v.test_backend());
    v.handle_crossterm(key_code(KeyCode::Left));
    v.draw().unwrap();
    assert!(buffer_has(&v, "✓ gpt-5"));
    v.handle_crossterm(key_code(KeyCode::Left));
    v.draw().unwrap();
    assert!(buffer_has(&v, "No matches") && v.overlays.modal_list.search_active);
    assert_eq!(v.overlays.modal_list.query, "mini");
}

#[test]
fn fork_narrow_stacked_layout_does_not_clip_labels_or_hide_space() {
    for kind in [
        crate::ui::WorktreeChoiceKind::New,
        crate::ui::WorktreeChoiceKind::Fork,
    ] {
        for height in [9, 10, 14] {
            let mut v = TuiView::headless_for_test(20, height);
            v.overlay(OverlayCommand::Open(OverlayOpen::Fork {
                kind,
                title: None,
                dirty: true,
            }));
            v.handle_crossterm(key_code(KeyCode::Down));
            v.draw().unwrap();
            for label in ["Here", "Worktree", "☐ Remember", "Space"] {
                assert!(
                    buffer_has(&v, label),
                    "missing {label}\n{}",
                    v.test_backend()
                );
            }
            if v.geometry.card_layout.as_ref().unwrap().body.height >= 4 {
                assert!(buffer_has(&v, "Clean HEAD"), "{}", v.test_backend());
            }
        }
    }
}

#[test]
fn settings_switches_toggle_directly_and_chooser_preserves_filter() {
    let mut v = TuiView::headless_for_test(84, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Settings {
        snapshot: sample_snapshot(),
    }));
    v.draw().unwrap();
    let value = find_row(&v, "Theme").unwrap();
    assert!(!buffer_row(&v, value).contains('›'));
    type_chars(&mut v, "/timestamps");
    v.handle_crossterm(key_code(KeyCode::Down));
    assert_eq!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::CycleSetting(SettingId::Timestamps))
    );
    assert!(v.overlays.modal_list.setting_picker.is_none());
    v.handle_crossterm(key_code(KeyCode::Esc));
    type_chars(&mut v, "/worktree mode");
    v.handle_crossterm(key_code(KeyCode::Down));
    let parent = v.overlays.modal_list.selected;
    assert_eq!(v.handle_crossterm(key_enter()), None);
    v.draw().unwrap();
    assert!(
        buffer_has(&v, "✓ ask") && buffer_has(&v, "always") && buffer_has(&v, "never"),
        "{}",
        v.test_backend()
    );
    v.handle_wheel(1);
    assert_eq!(v.handle_crossterm(key_code(KeyCode::Esc)), None);
    assert_eq!(v.overlays.modal_list.selected, parent);
    assert_eq!(v.overlays.modal_list.query, "worktree mode");
    assert!(v.overlay_open(OverlayKind::Settings));
}

#[test]
fn single_model_shows_provider_and_context_without_repeated_name() {
    let mut v = TuiView::headless_for_test(84, 24);
    let mut entry = model_picker_entry("alpha", "alpha");
    entry.context_window = Some(128000);
    entry.provider = "local".into();
    v.overlay(OverlayCommand::Open(OverlayOpen::Model {
        current: "alpha".into(),
        small: None,
        entries: vec![entry],
    }));
    v.draw().unwrap();
    assert!(buffer_has(&v, "[local]"), "{}", v.test_backend());
    assert!(buffer_has(&v, "Type to search"), "{}", v.test_backend());
    assert!(!buffer_has(&v, "Model Name:"));
    v.handle_crossterm(key_code(KeyCode::Right));
    v.draw().unwrap();
    assert!(buffer_has(&v, "Provider  local"), "{}", v.test_backend());
    assert!(buffer_has(&v, "Context  128K"));
    assert!(!buffer_has(&v, "Name  alpha"));
}

#[test]
fn status_headings_are_not_copy_or_click_targets() {
    let mut v = TuiView::headless_for_test(90, 28);
    v.overlay(OverlayCommand::Open(OverlayOpen::Status {
        lines: vec![
            (crate::ui::StatusKey::Endpoint, "host".into()),
            (crate::ui::StatusKey::Model, "alpha".into()),
            (crate::ui::StatusKey::Session, "session-id".into()),
            (crate::ui::StatusKey::Cwd, "somewhere".into()),
        ],
    }));
    v.draw().unwrap();
    for label in ["Session", "Model", "Workspace", "Diagnostics"] {
        let y = find_row(&v, label).unwrap();
        assert!(!v.geometry.modal_row_hits.iter().any(|(_, r, _)| r.y == y));
    }
    assert_eq!(v.geometry.modal_row_hits.len(), 4);
    v.handle_crossterm(key_code(KeyCode::Down));
    let state = v.overlays.detail_list.as_ref().unwrap();
    assert_eq!(state.entry(state.selected), Some(("model", "alpha")));
}

#[test]
fn resume_reindexes_changed_branches_and_outcomes_after_scan() {
    use crate::ui::{ResumeOverlayUpdate, ResumeScanStatus, ResumeScanUpdate};
    let mut v = TuiView::headless_for_test(96, 24);
    let mut entry = picker_entry("/tmp/topic.jsonl", "Familiar", "2m ago");
    entry.git_branch = Some("before".into());
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 42,
        scanning: true,
        entries: vec![entry.clone()],
    }));
    type_chars(&mut v, "cancelled");
    v.draw().unwrap();
    assert!(buffer_has(&v, "No matching sessions"));
    entry.git_branch = Some("after".into());
    entry.last_turn = Some(chat::LastTurn::Cancelled);
    v.overlay(OverlayCommand::Refresh(OverlayRefresh::Resume(
        ResumeOverlayUpdate::Scan(ResumeScanUpdate {
            generation: 42,
            status: ResumeScanStatus::Batch(vec![
                picker_entry("/tmp/else.jsonl", "Different", "now"),
                entry,
            ]),
        }),
    )));
    v.draw().unwrap();
    assert!(
        buffer_has(&v, "Familiar") && buffer_has(&v, "after") && !buffer_has(&v, "Different"),
        "{}",
        v.test_backend()
    );
    v.handle_crossterm(key_code(KeyCode::Down));
    assert_eq!(
        v.overlays.resume.as_ref().unwrap().selected_session_id(),
        Some("topic")
    );
}

#[test]
fn resume_surfaces_branch_and_last_turn_without_expanding() {
    let mut v = TuiView::headless_for_test(106, 26);
    let mut entry = picker_entry("/tmp/s.jsonl", "My feature", "2m ago");
    entry.git_branch = Some("topic".into());
    entry.last_turn = Some(chat::LastTurn::Cancelled);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: vec![entry],
    }));
    v.draw().unwrap();
    let y = find_row(&v, "My feature").unwrap();
    assert!(
        buffer_row(&v, y).contains("topic · Cancelled · 2m ago"),
        "{}",
        v.test_backend()
    );
    v.handle_crossterm(key_code(KeyCode::Right));
    v.draw().unwrap();
    assert!(buffer_has(&v, "Last turn:"));
}

#[test]
fn settings_tui_search_space_paste_and_wheel_stay_in_the_modal() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_input("draft");
    v.overlay(OverlayCommand::Open(OverlayOpen::Settings {
        snapshot: sample_snapshot(),
    }));
    v.handle_crossterm(Event::Key(KeyEvent::new(
        KeyCode::Char('/'),
        KeyModifiers::NONE,
    )));
    let event = v.handle_crossterm(Event::Key(KeyEvent::new(
        KeyCode::Char(' '),
        KeyModifiers::NONE,
    )));
    assert_eq!(event, None);
    assert_eq!(v.overlays.modal_list.query, " ");
    v.handle_crossterm(Event::Paste("theme".into()));
    assert_eq!(v.overlays.modal_list.query, " theme");
    assert_eq!(v.input_text(), "draft");
    v.handle_wheel(1);
    assert!(!v.overlays.modal_list.search_active);
    assert_eq!(v.handle_crossterm(key_enter()), None);
    v.draw().unwrap();
    assert!(buffer_has(&v, "Settings · Theme"));
    v.handle_crossterm(key_code(KeyCode::End));
    assert_eq!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::SelectSetting(
            crate::settings_menu::SettingChoice::Theme(ThemePreference::KittyPink)
        ))
    );
    assert_eq!(v.overlays.modal_list.query, " theme");
}

#[test]
fn settings_theme_preview_repaints_visible_history_and_footer_together() {
    let mut v = TuiView::headless_for_test(110, 54);
    v.set_model("demo-model");
    v.apply_event(&SessionEvent::TextDelta {
        text: "Visible reply\n\n".repeat(88),
    });
    v.draw().unwrap();
    v.overlay(OverlayCommand::Open(OverlayOpen::Settings {
        snapshot: sample_snapshot(),
    }));
    type_chars(&mut v, "/theme");
    v.handle_crossterm(key_code(KeyCode::Down));
    v.handle_crossterm(key_enter());
    v.handle_crossterm(key_code(KeyCode::Down));
    v.handle_crossterm(key_code(KeyCode::Down));
    v.draw().unwrap();
    let y = find_row(&v, "Visible reply").unwrap();
    let cell = cell_of_text(&v, y, "Visible reply");
    assert_eq!(cell.bg, rgb(ThemePreference::Paper.colors().background));
    assert_eq!(cell.fg, rgb(ThemePreference::Paper.colors().fg));
    let footer = find_row(&v, "demo-model").unwrap();
    assert_eq!(
        fg_of_text(&v, footer, "demo-model"),
        rgb(ThemePreference::Paper.colors().accent_primary)
    );
    assert_eq!(v.theme, ThemePreference::Oscura);
    v.handle_crossterm(key_code(KeyCode::Esc));
    v.draw().unwrap();
    assert_eq!(
        fg_of_text(&v, y, "Visible reply"),
        rgb(ThemePreference::Oscura.colors().fg)
    );
}

#[test]
fn settings_save_notice_keeps_six_line_picker_interactive() {
    use crate::settings_menu::SettingChoice;
    for width in [20, 24, 80] {
        let mut v = TuiView::headless_for_test(width, 6);
        v.overlay(OverlayCommand::Open(OverlayOpen::Settings {
            snapshot: sample_snapshot(),
        }));
        type_chars(&mut v, "/theme");
        v.handle_crossterm(key_code(KeyCode::Down));
        v.handle_crossterm(key_enter());
        v.handle_crossterm(key_code(KeyCode::End));
        v.draw().unwrap();
        assert_eq!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::SelectSetting(SettingChoice::Theme(
                ThemePreference::KittyPink
            )))
        );
        let mut snapshot = sample_snapshot();
        snapshot.theme = ThemePreference::KittyPink;
        v.set_theme(snapshot.theme);
        v.toast("Saved to config", Duration::from_secs(2), ToastKind::Info);
        v.overlay(OverlayCommand::Refresh(OverlayRefresh::Settings {
            snapshot,
        }));
        v.draw().unwrap();
        assert!(
            buffer_has(&v, "Saved to config") && buffer_has(&v, "✓ kitty-pink"),
            "{}",
            v.test_backend()
        );
        v.handle_crossterm(key_code(KeyCode::Home));
        assert_eq!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::SelectSetting(SettingChoice::Theme(
                ThemePreference::Oscura
            )))
        );
        v.handle_crossterm(key_code(KeyCode::Esc));
        assert!(v.overlay_open(OverlayKind::Settings));
    }
}

#[test]
fn settings_theme_values_have_readable_contrast_on_normal_selected_and_hovered_rows() {
    for theme in [
        ThemePreference::Paper,
        ThemePreference::Oscura,
        ThemePreference::Terminal,
        ThemePreference::NeonPink,
        ThemePreference::KittyPink,
    ] {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_theme(theme);
        let mut snapshot = sample_snapshot();
        snapshot.theme = theme;
        v.overlay(OverlayCommand::Open(OverlayOpen::Settings { snapshot }));
        v.draw().unwrap();

        let colors = theme.colors();
        let y = find_row(&v, "Permission mode").unwrap();
        let check_value = |v: &TuiView, bg| {
            let cell = cell_of_text(v, y, "default");
            assert_eq!(cell.bg, rgb(bg), "{theme:?} {cell:?}");
            let Color::Rgb(r, g, b) = cell.fg else {
                panic!("expected an RGB value on the modal background: {cell:?}");
            };
            crate::tui::theme::assert_readable_contrast(theme, (r, g, b), bg);
        };
        check_value(&v, colors.select_bg);
        v.handle_crossterm(key_code(KeyCode::Down));
        v.draw().unwrap();
        check_value(&v, colors.background);
        let popup = v.overlays.modal_chrome.popup_area.unwrap();
        v.handle_crossterm(mouse_move(popup.x + 6, y));
        v.draw().unwrap();
        check_value(&v, colors.permission_hover);
    }
}

#[test]
fn settings_theme_picker_previews_native_body_colors_outside_the_clickable_rows() {
    use crate::settings_menu::SettingChoice;

    for (width, height) in [(28, 9), (40, 12), (80, 24)] {
        let mut v = TuiView::headless_for_test(width, height);
        v.overlay(OverlayCommand::Open(OverlayOpen::Settings {
            snapshot: sample_snapshot(),
        }));
        type_chars(&mut v, "/theme");
        v.handle_crossterm(key_code(KeyCode::Down));
        v.handle_crossterm(key_enter());
        v.draw().unwrap();

        let terminal = find_row(&v, "terminal").unwrap();
        assert!(
            buffer_row(&v, terminal).contains("native bg"),
            "{}",
            v.test_backend()
        );
        let sample = find_row(&v, "Sample text").expect("body preview");
        let cell = cell_of_text(&v, sample, "Sample text");
        assert_eq!((cell.fg, cell.bg), (rgb(FG), rgb(BACKGROUND)));
        let rows = v.overlays.modal_chrome.picker_viewport.unwrap();
        assert!(sample < rows.y || sample >= rows.bottom());
        assert!(v
            .geometry
            .modal_row_hits
            .iter()
            .all(|(_, rect, _)| sample < rect.y || sample >= rect.bottom()));

        let x = rows.x + 5;
        v.handle_crossterm(mouse_down(x, terminal));
        v.handle_crossterm(mouse_up(x, terminal));
        v.draw().unwrap();
        let cell = cell_of_text(&v, sample, "Sample text");
        assert_eq!((cell.fg, cell.bg), (Color::Reset, Color::Reset));
        assert!(popup_has(&v, "✓ oscura") && popup_has(&v, "Enter apply"));
        assert_eq!(v.theme, ThemePreference::Oscura);

        v.handle_crossterm(mouse_down(x, sample));
        v.handle_crossterm(mouse_up(x, sample));
        assert_eq!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::SelectSetting(SettingChoice::Theme(
                ThemePreference::Terminal
            )))
        );
    }
}

#[test]
fn settings_theme_picker_keeps_saved_value_and_apply_key_visible_when_scrolled() {
    use crate::settings_menu::SettingChoice;

    for (width, height) in [(20, 6), (24, 6), (20, 7)] {
        let mut v = TuiView::headless_for_test(width, height);
        v.overlay(OverlayCommand::Open(OverlayOpen::Settings {
            snapshot: sample_snapshot(),
        }));
        type_chars(&mut v, "/theme");
        v.handle_crossterm(key_code(KeyCode::Down));
        v.handle_crossterm(key_enter());
        v.handle_crossterm(key_code(KeyCode::End));
        v.draw().unwrap();
        assert!(
            popup_has(&v, "✓ oscura") && popup_has(&v, "kitty-pink") && popup_has(&v, "Enter"),
            "{}",
            v.test_backend()
        );
        let saved = find_row(&v, "✓ oscura").unwrap();
        let rows = v.overlays.modal_chrome.picker_viewport.unwrap();
        assert!(saved >= rows.bottom());
        v.handle_crossterm(mouse_down(width / 2, saved));
        v.handle_crossterm(mouse_up(width / 2, saved));
        assert_eq!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::SelectSetting(SettingChoice::Theme(
                ThemePreference::KittyPink
            )))
        );
    }
}

#[test]
fn settings_theme_preview_follows_focus_and_never_changes_the_saved_palette() {
    let mut v = TuiView::headless_for_test(84, 24);
    v.set_theme(ThemePreference::Oscura);
    v.overlay(OverlayCommand::Open(OverlayOpen::Settings {
        snapshot: sample_snapshot(),
    }));
    type_chars(&mut v, "/theme");
    v.handle_crossterm(key_code(KeyCode::Down));
    v.handle_crossterm(key_enter());
    v.handle_crossterm(key_code(KeyCode::End));
    v.draw().unwrap();
    let popup = v.overlays.modal_chrome.popup_area.unwrap();
    let bg = |v: &TuiView| v.test_backend().buffer()[(popup.x, popup.y)].bg;
    assert_eq!(bg(&v), rgb(ThemePreference::KittyPink.colors().background));
    assert_eq!(v.theme, ThemePreference::Oscura);
    assert!(buffer_has(&v, "✓ oscura") && buffer_has(&v, "↑/↓ preview"));
    v.handle_crossterm(key_code(KeyCode::Esc));
    v.draw().unwrap();
    assert_eq!(bg(&v), rgb(ThemePreference::Oscura.colors().background));
    v.handle_crossterm(key_enter());
    v.handle_wheel(2);
    v.draw().unwrap();
    assert_eq!(bg(&v), rgb(ThemePreference::Paper.colors().background));
    let row = find_row(&v, "neon-pink").unwrap();
    v.handle_crossterm(mouse_down(popup.x + 6, row));
    v.handle_crossterm(mouse_up(popup.x + 6, row));
    v.draw().unwrap();
    assert_eq!(bg(&v), rgb(ThemePreference::NeonPink.colors().background));
    let close = v.overlays.modal_chrome.close_button_rect.unwrap();
    v.handle_crossterm(mouse_down(close.x, close.y));
    v.draw().unwrap();
    assert_eq!(bg(&v), rgb(ThemePreference::Oscura.colors().background));
    assert!(!v.overlay_open(OverlayKind::Settings));
}

#[test]
fn help_modal_click_outside_closes_without_selecting_scrollback() {
    let mut v = TuiView::headless_for_test(80, 40);
    seed_clickable_bash(&mut v);
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Help {
            session_id: "sess-1".into(),
        })),
        OverlayAck::Hosted
    );
    let _ = v.draw();
    let popup = v.overlays.modal_chrome.popup_area.expect("popup");
    let (col, row) = v
        .geometry
        .header_hits
        .first()
        .map(|(_, rect)| (rect.x, rect.y))
        .expect("tool header hit");
    assert!(row < popup.y, "click must be above the modal");
    assert!(v.handle_crossterm(mouse_down(col, row)).is_none());
    assert!(v.handle_crossterm(mouse_up(col, row)).is_none());
    assert!(v.overlays.help.is_none(), "click outside must close");
    assert_eq!(v.focus, Focus::Input);
    assert!(v.selection.is_none());
}

#[test]
fn modal_group_header_click_selects_before_fold() {
    let mut project = overlay_skill(true, true);
    project.name = "proj-skill".into();
    let mut user_skill = overlay_skill(true, true);
    user_skill.name = "user-skill".into();
    let mut v = TuiView::headless_for_test(80, 40);
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
            items: vec![
                overlay_item(project, SkillModalGroup::Project),
                overlay_item(user_skill, SkillModalGroup::User),
            ],
        })),
        OverlayAck::Hosted
    );
    let _ = v.draw();
    let project_header = v
        .geometry
        .modal_row_hits
        .iter()
        .find(|(_, _, id)| id.as_deref() == Some("project"))
        .cloned()
        .expect("project group header");
    let user_header = v
        .geometry
        .modal_row_hits
        .iter()
        .find(|(_, _, id)| id.as_deref() == Some("user"))
        .cloned()
        .expect("user group header");
    assert_ne!(v.overlays.modal_list.selected, project_header.0);
    assert!(v.overlays.modal_list.collapsed.is_empty());

    let click = |v: &mut TuiView, rect: ratatui::layout::Rect| {
        assert!(v.handle_crossterm(mouse_down(rect.x + 2, rect.y)).is_none());
        assert!(v.handle_crossterm(mouse_up(rect.x + 2, rect.y)).is_none());
    };
    click(&mut v, project_header.1);
    assert_eq!(v.overlays.modal_list.selected, project_header.0);
    assert!(
        !v.overlays.modal_list.collapsed.contains("project"),
        "first click on an unselected group header only selects"
    );

    click(&mut v, user_header.1);
    assert_eq!(v.overlays.modal_list.selected, user_header.0);
    assert!(
        v.overlays.modal_list.collapsed.is_empty(),
        "clicking another group header only selects"
    );

    click(&mut v, user_header.1);
    assert!(
        v.overlays.modal_list.collapsed.contains("user"),
        "second click on the selected group header folds it"
    );
    assert!(!v.overlays.modal_list.collapsed.contains("project"));
}

#[test]
fn resume_modal_click_inside_padding_does_not_close() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: (resume_entries()).to_vec(),
    }));
    let _ = v.draw();
    let popup = v.overlays.modal_chrome.popup_area.expect("popup");
    assert!(v
        .handle_crossterm(mouse_down(popup.x + 2, popup.y + 1))
        .is_none());
    assert!(v.overlays.resume.is_some());
}

#[test]
fn skills_modal_click_outside_closes_even_while_searching() {
    let mut v = TuiView::headless_for_test(80, 24);
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
            items: vec![overlay_item(
                overlay_skill(true, true),
                SkillModalGroup::Project
            )]
        })),
        OverlayAck::Hosted
    );
    assert!(v.handle_crossterm(key('/')).is_none());
    let _ = v.draw();
    let popup = v.overlays.modal_chrome.popup_area.expect("popup");
    assert!(
        popup.x > 0 && popup.y > 0,
        "need a cell outside the popup\n{}",
        v.test_backend()
    );
    assert!(v.handle_crossterm(mouse_down(0, 0)).is_none());
    assert!(!v.overlay_open(OverlayKind::Skills));
}

#[test]
fn resume_modal_click_outside_closes_pending_delete() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: (resume_entries()).to_vec(),
    }));
    assert!(v.handle_crossterm(key_code(KeyCode::Delete)).is_none());
    let _ = v.draw();
    assert!(buffer_has(&v, "Delete this session?"));
    let popup = v.overlays.modal_chrome.popup_area.expect("popup");
    assert!(popup.x > 0 && popup.y > 0, "{}", v.test_backend());
    assert!(v.handle_crossterm(mouse_down(0, 0)).is_none());
    assert!(v.overlays.resume.is_none());
}

#[test]
fn modal_close_button_hover_repaints_and_tracks_resizing() {
    let button_styles = |v: &TuiView, close: Rect| {
        (close.x..close.right())
            .map(|x| {
                let cell = &v.test_backend().buffer()[(x, close.y)];
                (cell.fg, cell.bg, cell.modifier)
            })
            .collect::<Vec<_>>()
    };
    for theme in [
        ThemePreference::Oscura,
        ThemePreference::Terminal,
        ThemePreference::Paper,
        ThemePreference::NeonPink,
        ThemePreference::KittyPink,
    ] {
        for (width, height) in [(80, 24), (40, 12)] {
            let mut v = TuiView::headless_for_test(width, height);
            v.set_theme(theme);
            let palette = theme.colors();
            v.overlay(OverlayCommand::Open(OverlayOpen::Help {
                session_id: "hover".into(),
            }));
            v.draw().unwrap();
            let close = v.overlays.modal_chrome.close_button_rect.expect("close");
            let normal = button_styles(&v, close);
            assert!(normal.iter().all(|(fg, bg, modifier)| {
                *fg == rgb(palette.dim)
                    && *bg == rgb(palette.background)
                    && !modifier.contains(Modifier::BOLD)
            }));

            v.handle_crossterm(mouse_move(close.x + 2, close.y));
            assert!(v.dirty, "entering [X] must schedule a repaint");
            v.draw().unwrap();
            let colors = crate::tui::cue_palette(theme);
            for (fg, bg, modifier) in button_styles(&v, close) {
                assert_eq!(fg, rgb(colors.hover_fg));
                assert_eq!(bg, rgb(colors.hover_bg));
                assert!(modifier.contains(Modifier::BOLD));
            }
            let border = &v.test_backend().buffer()[(close.right(), close.y)];
            assert_eq!(border.fg, rgb(palette.border_focus));
            assert_eq!(border.bg, rgb(palette.background));
            assert!(v.overlays.help.is_some(), "hover must not close the panel");

            for x in [close.x, close.right() - 1] {
                v.handle_crossterm(mouse_move(x, close.y));
                assert!(!v.dirty, "moving within [X] keeps its current style");
            }
            v.handle_crossterm(mouse_move(close.right(), close.y));
            assert!(v.dirty, "leaving [X] must schedule a repaint");
            v.draw().unwrap();
            assert_eq!(button_styles(&v, close), normal);

            let pointer = Position::new(close.x + 2, close.y);
            v.handle_crossterm(mouse_move(pointer.x, pointer.y));
            v.draw().unwrap();
            v.test_backend_mut().resize(width - 10, height);
            v.handle_crossterm(Event::Resize(width - 10, height));
            v.draw().unwrap();
            let resized = v.overlays.modal_chrome.close_button_rect.expect("close");
            assert!(!resized.contains(pointer));
            assert_eq!(button_styles(&v, resized), normal);
            v.handle_crossterm(mouse_move(resized.x + 2, resized.y));
            assert!(v.dirty, "the resized [X] must remain hoverable");
            v.draw().unwrap();
            assert_eq!(
                v.test_backend().buffer()[(resized.x + 2, resized.y)].bg,
                rgb(colors.hover_bg)
            );
        }
    }
}

#[test]
fn modal_close_button_closes_help() {
    let mut v = TuiView::headless_for_test(80, 24);
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Help {
            session_id: "sess-1".into(),
        })),
        OverlayAck::Hosted
    );
    let _ = v.draw();
    let close = v.overlays.modal_chrome.close_button_rect.expect("close");
    let (col, row) = (close.x + 2, close.y);
    assert!(v.handle_crossterm(mouse_move(col, row)).is_none());
    v.draw().unwrap();
    assert!(v.handle_crossterm(mouse_down(col, row)).is_none());
    assert!(v.handle_crossterm(mouse_up(col, row)).is_none());
    assert!(v.overlays.help.is_none());
    assert_eq!(v.focus, Focus::Input);
}

#[test]
fn modal_close_button_mouse_up_does_not_steal_focus() {
    let mut v = TuiView::headless_for_test(80, 40);
    seed_clickable_bash(&mut v);
    // Pack extra collapsed bash headers so one shares the modal top-border
    // row with [X]. rebuild_hits still records those rects under the popup.
    for i in 0..24 {
        finish_view_tool(
            &mut v,
            &format!("close-pad-{i}"),
            "bash",
            &format!("echo close-pad-{i}"),
        );
        let id = v.transcript.entries().last().expect("padded tool").id();
        v.transcript.set_collapsed(id, true);
    }
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Help {
            session_id: "sess-1".into(),
        })),
        OverlayAck::Hosted
    );
    let _ = v.draw();
    let close = v.overlays.modal_chrome.close_button_rect.expect("close");
    let (col, row) = (close.x + 2, close.y);
    let click = Position::new(col, row);
    let &(target, hit) = v
        .geometry
        .header_hits
        .iter()
        .find(|(_, rect)| rect.contains(click) || rect.intersects(close))
        .expect("tool header must overlap [X] so a leak would steal focus / toggle collapse");
    assert_eq!(hit.y, close.y, "header under [X] (y={})", close.y);
    let id = target.entry_id();
    let collapsed_before = v.member_collapsed(id);
    assert!(v.handle_crossterm(mouse_down(col, row)).is_none());
    assert!(v.handle_crossterm(mouse_up(col, row)).is_none());
    assert!(v.overlays.help.is_none());
    assert_eq!(v.focus, Focus::Input);
    assert!(v.selection.is_none());
    assert_eq!(
        v.member_collapsed(id),
        collapsed_before,
        "closing [X] must not fold the overlapping tool header"
    );
}

#[test]
fn open_skills_closes_session_picker() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: ([picker_entry(
            "/tmp/first.jsonl",
            "First conversation",
            "first",
        )])
        .to_vec(),
    }));
    assert!(v.overlays.resume.is_some());
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
            items: vec![SkillsOverlayItem::Skill {
                skill: overlay_skill(true, true),
                group: SkillModalGroup::Project,
            }]
        })),
        OverlayAck::Hosted
    );
    assert!(v.overlays.resume.is_none());
}

#[test]
fn resume_picker_preserves_composer_draft() {
    let mut v = TuiView::headless_for_test(80, 24);
    assert!(v.handle_crossterm(key('h')).is_none());
    assert!(v.handle_crossterm(key('i')).is_none());
    assert_eq!(v.input.buffer(), "hi");
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: (resume_entries()).to_vec(),
    }));
    assert_eq!(
        v.input.buffer(),
        "hi",
        "opening resume must not wipe a draft"
    );
    v.overlay(OverlayCommand::Close(OverlayKind::Resume));
    assert_eq!(
        v.input.buffer(),
        "hi",
        "closing resume must not wipe a draft"
    );
}

#[test]
fn open_resume_closes_skills_mcps_and_help() {
    let mut v = TuiView::headless_for_test(80, 24);
    let entries = [picker_entry(
        "/tmp/first.jsonl",
        "First conversation",
        "first",
    )];
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
            items: vec![SkillsOverlayItem::Skill {
                skill: overlay_skill(true, true),
                group: SkillModalGroup::Project,
            }]
        })),
        OverlayAck::Hosted
    );
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: (entries).to_vec(),
    }));
    assert!(v.overlays.skills.is_none());

    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Mcps { servers: vec![] })),
        OverlayAck::Hosted
    );
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: (entries).to_vec(),
    }));
    assert!(v.overlays.mcps.is_none());

    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Help {
            session_id: "sess-1".into(),
        })),
        OverlayAck::Hosted
    );
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: (entries).to_vec(),
    }));
    assert!(v.overlays.help.is_none());
    assert!(v.overlays.skills.is_none());
    assert!(v.overlays.mcps.is_none());
}

#[test]
fn copy_overlay_no_assistant_toasts() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Copy { items: vec![] }));
    assert!(v.overlays.copy.is_none());
    let _ = v.draw();
    assert!(
        buffer_has(&v, "no assistant reply to copy"),
        "empty copy overlay must toast\n{}",
        v.test_backend()
    );
}

#[test]
fn copy_overlay_two_assistants_selects_newest() {
    let items = vec!["newest reply".to_string(), "older reply".to_string()];
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Copy { items }));
    assert_eq!(
        v.overlays.copy.as_ref().map(|overlay| overlay.selected),
        Some(0)
    );
    assert_eq!(
        v.overlays
            .copy
            .as_ref()
            .map(|overlay| overlay.items[0].as_str()),
        Some("newest reply")
    );
    let _ = v.draw();
    assert!(buffer_has(&v, "Copy"), "{}", v.test_backend());
    assert!(buffer_has(&v, "newest reply"), "{}", v.test_backend());
}

#[tokio::test]
async fn copy_overlay_enter_copies_newest_full_content() {
    let clipboard = MemoryClipboard::new();
    let mut v = TuiView::headless_for_test(40, 24);
    v.set_clipboard(Arc::clone(&clipboard) as Arc<dyn Clipboard>);
    let newest =
        "newest assistant reply that overflows the copy card preview width\nand a second line";
    v.overlay(OverlayCommand::Open(OverlayOpen::Copy {
        items: vec![newest.into(), "older reply".into()],
    }));
    let _ = v.draw();
    assert!(buffer_has(&v, "newest assistant"), "{}", v.test_backend());
    assert!(
        !buffer_has(&v, "second line"),
        "preview must not show later lines\n{}",
        v.test_backend()
    );
    assert!(v.handle_crossterm(key_enter()).is_none());
    assert!(v.overlays.copy.is_none(), "Enter closes the copy overlay");
    wait_clipboard(&mut v, &clipboard, 1).await;
    assert_eq!(clipboard.texts(), vec![newest.to_string()]);
    tick_until_toast(&mut v, "Copied assistant reply").await;
}

#[test]
fn copy_overlay_is_modal() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_clickable_bash(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Copy {
        items: vec!["hello from assistant".into()],
    }));
    assert!(v
        .handle_crossterm(key_mod(KeyCode::Char('d'), KeyModifiers::CONTROL))
        .is_none());
    assert!(
        v.overlays.copy.is_some(),
        "Ctrl+D must not EOF while copy is open"
    );

    let _ = v.draw();
    let (col, row) = v
        .geometry
        .header_hits
        .first()
        .map(|(_, rect)| (rect.x, rect.y))
        .expect("tool header hit");
    let card = v.geometry.card_layout.as_ref().expect("copy card").outer;
    assert!(
        row < card.y,
        "click target must be above the copy card ({row} < {})",
        card.y
    );
    assert!(v.handle_crossterm(mouse_down(col, row)).is_none());
    assert!(v.handle_crossterm(mouse_up(col, row)).is_none());
    assert_eq!(
        v.focus,
        Focus::Input,
        "click outside copy must not enter scrollback"
    );
    assert!(v.selection.is_none());
    assert!(v.overlays.copy.is_some());
    assert!(!v.slash_card_open());
}

#[test]
fn status_overlay_six_labels_and_secret_stripping() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Status {
        lines: sample_status_lines(),
    }));
    let _ = v.draw();
    assert!(buffer_has(&v, "Status"), "{}", v.test_backend());
    assert!(buffer_has(&v, "api.example.com"), "{}", v.test_backend());
    assert!(
        !buffer_has(&v, "secret"),
        "status must not leak URL userinfo\n{}",
        v.test_backend()
    );
    assert!(matches!(
        parse_input("/status extra"),
        ParsedInput::Slash(SlashCommand::InvalidUsage {
            command: "/status",
            usage: "/status"
        })
    ));
}

#[tokio::test]
async fn status_overlay_enter_copies_without_closing() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_clipboard(MemoryClipboard::new());
    v.overlay(OverlayCommand::Open(OverlayOpen::Status {
        lines: sample_status_lines(),
    }));
    assert!(v.handle_crossterm(key_enter()).is_none());
    assert!(
        v.overlays.detail_list.is_some(),
        "Enter must not close the status overlay"
    );
    assert!(v.handle_crossterm(key('x')).is_none());
    assert!(
        v.overlays.detail_list.is_some(),
        "printable keys must be swallowed"
    );
}

#[test]
fn status_overlay_is_modal() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_clickable_bash(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Status {
        lines: sample_status_lines(),
    }));
    assert!(v
        .handle_crossterm(key_mod(KeyCode::Char('d'), KeyModifiers::CONTROL))
        .is_none());
    assert!(
        v.overlays.detail_list.is_some(),
        "Ctrl+D must not EOF while status is open"
    );

    let _ = v.draw();
    let popup = v.overlays.modal_chrome.popup_area.expect("status modal");
    let (col, row) = (popup.x.saturating_sub(1), popup.y);
    assert!(v.handle_crossterm(mouse_down(col, row)).is_none());
    assert!(v.handle_crossterm(mouse_up(col, row)).is_none());
    assert_eq!(
        v.focus,
        Focus::Input,
        "click outside status must not enter scrollback"
    );
    assert!(v.selection.is_none());
    assert!(v.overlays.detail_list.is_none());
    assert!(!v.slash_card_open());
}

#[test]
fn model_overlay_current_row_prefix() {
    let overlay = sample_model_overlay();
    assert_eq!(overlay.current, "gpt-5");
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Model {
        current: overlay.current,
        small: None,
        entries: overlay.entries,
    }));
    let _ = v.draw();
    assert!(buffer_has(&v, "Model"), "{}", v.test_backend());
    assert!(buffer_has(&v, "✓ gpt-5"), "{}", v.test_backend());
    assert!(buffer_has(&v, "GPT-5"), "{}", v.test_backend());
    assert!(buffer_has(&v, "gpt-5-mini"), "{}", v.test_backend());
    assert!(
        !buffer_has(&v, "✓ gpt-5-mini"),
        "only the current model gets the › prefix\n{}",
        v.test_backend()
    );
    assert!(!v.slash_card_open());
}

#[test]
fn model_overlay_paints_id_provider_bracket_and_model_name() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Model {
        current: "other/instruct_model".into(),
        small: None,
        entries: vec![
            crate::ui::ModelPickerEntry {
                context_window: None,
                token: "xisoft/instruct_model".into(),
                model_id: "instruct_model".into(),
                provider: "xisoft".into(),
                name: "Qwen3.6 35B A3B".into(),
            },
            crate::ui::ModelPickerEntry {
                context_window: None,
                token: "other/instruct_model".into(),
                model_id: "instruct_model".into(),
                provider: "other".into(),
                name: "Other Name".into(),
            },
        ],
    }));
    let _ = v.draw();
    assert!(buffer_has(&v, "instruct_model"), "{}", v.test_backend());
    assert!(
        buffer_has(&v, "[xisoft] Qwen3.6 35B A3B"),
        "{}",
        v.test_backend()
    );
    assert!(buffer_has(&v, "[other] Other Name"), "{}", v.test_backend());
    assert!(
        !buffer_has(&v, "xisoft/instruct_model"),
        "the row shows the id, not the slash token\n{}",
        v.test_backend()
    );
    assert!(v.handle_crossterm(key_code(KeyCode::Up)).is_none());
    let _ = v.draw();
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::PickModel(ref id)) if id == "xisoft/instruct_model"
    ));
}

#[test]
fn effort_card_enter_on_current_closes_without_command() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Effort {
        current: "medium".into(),
        levels: vec!["low".into(), "medium".into(), "high".into()],
    }));
    let _ = v.draw();
    assert!(buffer_has(&v, "Effort"), "{}", v.test_backend());
    assert!(buffer_has(&v, "✓ medium"), "{}", v.test_backend());
    assert!(v.handle_crossterm(key_enter()).is_none());
    assert!(
        v.overlays.effort.is_none(),
        "Enter on the current effort closes the card"
    );
}

#[test]
fn effort_card_enter_on_other_emits_level() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Effort {
        current: "medium".into(),
        levels: vec!["low".into(), "medium".into(), "high".into()],
    }));
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::Line(ref line)) if line == "/effort high"
    ));
    assert!(
        v.overlays.effort.is_some(),
        "Enter on another level leaves the card open until the command finishes"
    );
}

#[test]
fn permission_pickers_explain_workspace_limits_before_a_mode_is_chosen() {
    use shell::WorkspaceTrust::{Trusted, Unknown, Untrusted};
    for trust in [Trusted, Untrusted, Unknown] {
        for width in [40, 80] {
            for settings in [false, true] {
                let mut v = TuiView::headless_for_test(width, 24);
                if settings {
                    let mut snapshot = sample_snapshot();
                    snapshot.workspace_trust = trust;
                    v.overlay(OverlayCommand::Open(OverlayOpen::Settings { snapshot }));
                    v.handle_crossterm(key_enter());
                } else {
                    v.overlay(OverlayCommand::Open(OverlayOpen::Permissions {
                        trust,
                        configured: shell::PermissionMode::Default,
                    }));
                }
                v.draw().unwrap();
                assert!(buffer_has(&v, "✓ default"), "{}", v.test_backend());
                let rendered = buffer_blob(&v);
                assert_eq!(
                    rendered.matches("Limited").count(),
                    if trust == Trusted { 0 } else { 3 },
                    "{rendered}"
                );
                if width == 80 {
                    assert_eq!(
                        rendered.contains("Skip all permission prompts"),
                        trust == Trusted,
                        "{rendered}"
                    );
                }
            }
        }
    }
}

#[test]
fn narrow_permission_pickers_keep_restricted_modes_distinct_and_selectable() {
    use crate::settings_menu::SettingChoice;
    use shell::{PermissionMode, WorkspaceTrust};
    for width in [16, 17, 18, 20, 24] {
        for settings in [false, true] {
            for (index, (needle, mode)) in [
                ("edits", PermissionMode::AcceptEdits),
                ("auto", PermissionMode::Auto),
                ("always", PermissionMode::Bypass),
            ]
            .into_iter()
            .enumerate()
            {
                let mut v = TuiView::headless_for_test(width, 16);
                if settings {
                    let mut snapshot = sample_snapshot();
                    snapshot.workspace_trust = WorkspaceTrust::Untrusted;
                    v.overlay(OverlayCommand::Open(OverlayOpen::Settings { snapshot }));
                    v.draw().unwrap();
                    if width < 20 {
                        // The settings modal cannot open a picker at this width.
                        assert!(buffer_has(&v, "Esc close"));
                        if width >= 18 {
                            assert!(buffer_has(&v, "Resize"));
                        }
                        assert_eq!(v.handle_crossterm(key_enter()), None);
                        assert!(v.overlays.modal_list.setting_picker.is_none());
                        break;
                    }
                    v.handle_crossterm(key_enter());
                } else {
                    v.overlay(OverlayCommand::Open(OverlayOpen::Permissions {
                        trust: WorkspaceTrust::Untrusted,
                        configured: PermissionMode::Default,
                    }));
                }
                v.draw().unwrap();
                for _ in 0..=index {
                    v.handle_crossterm(key_code(KeyCode::Down));
                }
                v.draw().unwrap();
                assert_no_horizontal_overflow(&v);
                let y = find_row(&v, "✓ default").expect("effective default") + index as u16 + 1;
                let line = visual_buffer_row(&v, y);
                assert!(
                    line.contains('›') && line.contains(needle),
                    "{}",
                    v.test_backend()
                );
                assert!(
                    line.contains("Limited")
                        || line.contains("lim")
                        || (width < 18 && line.contains('!')),
                    "{line}"
                );
                let expected = if settings {
                    InputEvent::SelectSetting(SettingChoice::Permission(mode))
                } else {
                    InputEvent::Line(format!("/permissions {}", mode.as_slash_str()))
                };
                assert_eq!(v.handle_crossterm(key_enter()), Some(expected));
            }
        }
    }
}

#[test]
fn unreadable_permissions_picker_requires_resize_before_input() {
    for (width, height) in [(9, 16), (14, 16), (15, 16), (16, 9)] {
        let mut v = TuiView::headless_for_test(40, 16);
        v.overlay(OverlayCommand::Open(OverlayOpen::Permissions {
            trust: shell::WorkspaceTrust::Untrusted,
            configured: shell::PermissionMode::Default,
        }));
        let opening = Instant::now();
        assert_eq!(v.handle_crossterm(key_enter()), None);
        assert!(v.overlays.permissions.is_some());
        v.draw().unwrap();
        assert_eq!(v.handle_crossterm_at(key_enter(), opening), None);
        assert!(v.overlays.permissions.is_some());
        for _ in 0..3 {
            v.handle_crossterm(key_code(KeyCode::Down));
        }
        v.draw().unwrap();
        assert!(buffer_has(&v, "always-approve"));
        v.test_backend_mut().resize(width, height);
        v.handle_crossterm(Event::Resize(width, height));
        assert_eq!(v.handle_crossterm(key_enter()), None, "before repaint");
        v.draw().unwrap();
        assert!(buffer_has(&v, "Resize"), "{}", v.test_backend());
        assert!(buffer_has(&v, "Esc"), "{}", v.test_backend());
        assert!(!buffer_has(&v, "Resiz│"));
        if width >= 14 {
            assert!(buffer_has(&v, "Esc close"));
        }
        assert!(!buffer_has(&v, "Enter"));
        let layout = v.geometry.card_layout.as_ref().unwrap();
        let body = layout.body;
        assert!(layout.row_hits.is_empty());
        for event in [
            key_code(KeyCode::Up),
            key_enter(),
            key_code(KeyCode::BackTab),
            mouse_down(body.x, body.y),
            mouse_up(body.x, body.y),
            mouse_scroll(MouseEventKind::ScrollUp, body.x, body.y),
        ] {
            assert_eq!(v.handle_crossterm(event), None);
        }
        assert_eq!(v.overlays.permissions.as_ref().unwrap().selected, 3);
        let stale = Instant::now();
        v.test_backend_mut().resize(40, 16);
        v.handle_crossterm(Event::Resize(40, 16));
        assert_eq!(v.handle_crossterm(key_enter()), None);
        v.draw().unwrap();
        assert_eq!(v.handle_crossterm_at(key_enter(), stale), None);
        assert_eq!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::Line("/permissions always-approve".into()))
        );
    }
    let mut v = TuiView::headless_for_test(9, 16);
    v.overlay(OverlayCommand::Open(OverlayOpen::Permissions {
        trust: shell::WorkspaceTrust::Unknown,
        configured: shell::PermissionMode::Default,
    }));
    v.draw().unwrap();
    assert_eq!(v.handle_crossterm(key_code(KeyCode::Esc)), None);
    assert!(v.overlays.permissions.is_none());
}

#[test]
fn settings_permission_picker_rejects_confirmation_queued_on_the_parent() {
    use crate::settings_menu::SettingChoice;
    let mut v = TuiView::headless_for_test(64, 20);
    let mut snapshot = sample_snapshot();
    snapshot.workspace_trust = shell::WorkspaceTrust::Trusted;
    v.overlay(OverlayCommand::Open(OverlayOpen::Settings { snapshot }));
    v.draw().unwrap();
    let queued = Instant::now();
    v.handle_crossterm_at(key_enter(), queued);
    v.draw().unwrap();
    v.handle_crossterm_at(key_code(KeyCode::End), queued);
    v.draw().unwrap();
    assert!(buffer_has(&v, "always-approve"));
    for event in [key(' '), key_enter()] {
        assert_eq!(v.handle_crossterm_at(event, queued), None);
    }
    assert_eq!(
        v.handle_crossterm(key(' ')),
        Some(InputEvent::SelectSetting(SettingChoice::Permission(
            shell::PermissionMode::Bypass
        )))
    );
}

#[test]
fn settings_permission_picker_requires_a_continuously_visible_target() {
    use crate::settings_menu::SettingChoice;
    for confirm in [key_enter(), key(' ')] {
        let mut v = TuiView::headless_for_test(40, 6);
        let mut snapshot = sample_snapshot();
        snapshot.workspace_trust = shell::WorkspaceTrust::Trusted;
        v.overlay(OverlayCommand::Open(OverlayOpen::Settings { snapshot }));
        v.handle_crossterm(key_enter());
        v.draw().unwrap();
        assert!(buffer_has(&v, "auto"));
        assert!(!buffer_has(&v, "always-approve"));

        for _ in 0..2 {
            v.handle_crossterm(key_code(KeyCode::End));
            let queued = Instant::now();
            assert_eq!(v.handle_crossterm_at(confirm.clone(), queued), None);
            v.draw().unwrap();
            assert!(buffer_has(&v, "always-approve"));
            assert_eq!(v.handle_crossterm_at(confirm.clone(), queued), None);
            let fresh = Instant::now();
            v.draw().unwrap();
            assert_eq!(
                v.handle_crossterm_at(confirm.clone(), fresh),
                Some(InputEvent::SelectSetting(SettingChoice::Permission(
                    shell::PermissionMode::Bypass
                )))
            );
            v.handle_crossterm(key_code(KeyCode::Home));
            v.draw().unwrap();
            assert!(!buffer_has(&v, "always-approve"));
        }

        let queued = Instant::now();
        v.handle_crossterm(key_code(KeyCode::Down));
        v.handle_crossterm(key_code(KeyCode::Down));
        v.draw().unwrap();
        assert_eq!(
            v.handle_crossterm_at(confirm.clone(), queued),
            Some(InputEvent::SelectSetting(SettingChoice::Permission(
                shell::PermissionMode::Auto
            )))
        );
        v.handle_crossterm(Event::Resize(40, 6));
        assert_eq!(v.handle_crossterm(confirm.clone()), None);
        v.draw().unwrap();
        assert_eq!(v.handle_crossterm_at(confirm, queued), None);
        v.handle_crossterm(key_code(KeyCode::Esc));
        assert!(v.overlays.modal_list.setting_picker.is_none());
    }
}

#[test]
fn permissions_picker_rejects_enter_captured_before_the_target_row_was_visible() {
    for repaint_before_enter in [false, true] {
        let mut v = TuiView::headless_for_test(40, 8);
        v.overlay(OverlayCommand::Open(OverlayOpen::Permissions {
            trust: shell::WorkspaceTrust::Trusted,
            configured: shell::PermissionMode::Auto,
        }));
        v.draw().unwrap();
        assert!(buffer_has(&v, "✓ auto"));
        assert!(!buffer_has(&v, "always-approve"));

        v.handle_crossterm(key_code(KeyCode::Down));
        let queued = Instant::now();
        if repaint_before_enter {
            v.draw().unwrap();
            assert!(buffer_has(&v, "always-approve"));
        }
        assert_eq!(
            v.handle_crossterm_at(key_enter(), queued),
            None,
            "repaint_before_enter={repaint_before_enter}"
        );
        assert!(v.overlays.permissions.is_some());

        v.draw().unwrap();
        assert!(buffer_has(&v, "always-approve"));
        let confirmed = Instant::now();
        v.draw().unwrap();
        assert_eq!(
            v.handle_crossterm_at(key_enter(), confirmed),
            Some(InputEvent::Line("/permissions always-approve".into()))
        );
    }
}

#[test]
fn permissions_picker_can_reset_a_restricted_mode_to_default() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Permissions {
        trust: shell::WorkspaceTrust::Untrusted,
        configured: shell::PermissionMode::AcceptEdits,
    }));
    v.draw().unwrap();
    assert!(buffer_has(&v, "✓ default"));
    assert!(buffer_has(&v, "Limited by workspace trust"));
    v.handle_crossterm(key_code(KeyCode::Up));
    assert_eq!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::Line("/permissions default".into()))
    );
}

#[test]
fn permissions_card_enter_on_current_closes_without_command() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Permissions {
        trust: shell::WorkspaceTrust::Trusted,
        configured: shell::PermissionMode::Auto,
    }));
    let _ = v.draw();
    assert!(buffer_has(&v, "Permissions"), "{}", v.test_backend());
    assert!(buffer_has(&v, "✓ auto"), "{}", v.test_backend());
    assert!(
        buffer_has(&v, "Allow safe actions, review others with AI"),
        "{}",
        v.test_backend()
    );
    assert!(v.handle_crossterm(key_enter()).is_none());
    assert!(v.overlays.permissions.is_none());
}

#[test]
fn permissions_card_mouse_click_and_enter_behavior() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Permissions {
        trust: shell::WorkspaceTrust::Trusted,
        configured: shell::PermissionMode::Default,
    }));
    let _ = v.draw();
    let layout = v
        .geometry
        .card_layout
        .clone()
        .expect("permissions card layout");
    assert_eq!(layout.row_hits.len(), 4);
    let (_, row_rect) = layout.row_hits[3];
    assert!(v
        .handle_crossterm(mouse_down(row_rect.x + 1, row_rect.y))
        .is_none());
    assert_eq!(v.overlays.permissions.as_ref().map(|s| s.selected), Some(3));
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::Line(ref line)) if line == "/permissions always-approve"
    ));
}

#[test]
fn model_overlay_enter_on_current_closes() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Model {
        current: sample_model_overlay().current,
        small: None,
        entries: sample_model_overlay().entries,
    }));
    assert!(v.handle_crossterm(key_enter()).is_none());
    assert!(
        v.overlays.model.is_none(),
        "Enter on the current model must close the card without SetModel"
    );
}

#[test]
fn model_overlay_enter_on_other_emits_model_id() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Model {
        current: sample_model_overlay().current,
        small: None,
        entries: sample_model_overlay().entries,
    }));
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert_eq!(
        v.overlays.model.as_ref().map(|overlay| overlay.selected),
        Some(1)
    );
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::PickModel(ref id)) if id == "default/gpt-5-mini"
    ));
    assert!(
        v.overlays.model.is_some(),
        "Enter on another id leaves the card open until SetModel succeeds"
    );
}

#[test]
fn model_overlay_is_modal() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_clickable_bash(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Model {
        current: sample_model_overlay().current,
        small: None,
        entries: sample_model_overlay().entries,
    }));
    assert!(v
        .handle_crossterm(key_mod(KeyCode::Char('d'), KeyModifiers::CONTROL))
        .is_none());
    assert!(
        v.overlays.model.is_some(),
        "Ctrl+D must not EOF while model is open"
    );

    let _ = v.draw();
    let popup = v.overlays.modal_chrome.popup_area.expect("model modal");
    let (col, row) = (popup.x.saturating_sub(1), popup.y);
    assert!(v.handle_crossterm(mouse_down(col, row)).is_none());
    assert!(v.handle_crossterm(mouse_up(col, row)).is_none());
    assert_eq!(
        v.focus,
        Focus::Input,
        "click outside model must not enter scrollback"
    );
    assert!(v.selection.is_none());
    assert!(v.overlays.model.is_none());
    assert!(!v.slash_card_open());
}

#[test]
fn ctrl_m_is_enter_not_model_overlay() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.handle_crossterm(key('h'));
    v.handle_crossterm(key('i'));
    assert!(v
        .handle_crossterm(key_mod(KeyCode::Char('m'), KeyModifiers::CONTROL))
        .is_none());
    assert!(
        v.overlays.model.is_none(),
        "ctrl_char(..., 'm') must not bind /model (TTY maps Ctrl+M to Enter)"
    );
    assert_eq!(v.input.buffer(), "hi");
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::Line(ref line)) if line == "hi"
    ));
    assert!(v.overlays.model.is_none());
}

#[test]
fn rename_overlay_empty_enter_does_not_append() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Rename {
        initial: String::new(),
    }));
    assert!(v.overlays.rename.is_some());
    assert!(
        v.handle_crossterm(key_enter()).is_none(),
        "empty Enter must not emit /rename"
    );
    assert!(
        v.overlays.rename.is_none(),
        "empty Enter closes the rename overlay without writing"
    );

    v.overlay(OverlayCommand::Open(OverlayOpen::Rename {
        initial: "   ".into(),
    }));
    assert!(
        v.handle_crossterm(key_enter()).is_none(),
        "whitespace Enter must not emit /rename"
    );
    assert!(
        v.overlays.rename.is_none(),
        "whitespace Enter closes without appending"
    );
}

#[test]
fn rename_overlay_paste_is_not_swallowed() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Rename {
        initial: "hello".into(),
    }));
    assert!(v.handle_crossterm(Event::Paste(" world".into())).is_none());
    assert_eq!(
        v.overlays
            .rename
            .as_ref()
            .map(|overlay| overlay.buffer.as_str()),
        Some("hello world")
    );
    assert!(
        v.input_is_empty(),
        "paste must write the title buffer, not the prompt"
    );

    let mut copy = TuiView::headless_for_test(80, 24);
    copy.overlay(OverlayCommand::Open(OverlayOpen::Copy {
        items: vec!["hello from assistant".into()],
    }));
    assert!(copy
        .handle_crossterm(Event::Paste("stolen".into()))
        .is_none());
    assert!(
        copy.input_is_empty(),
        "copy overlay must swallow paste unlike rename"
    );
    assert_eq!(
        copy.overlays
            .copy
            .as_ref()
            .map(|overlay| overlay.items[0].as_str()),
        Some("hello from assistant")
    );
}

#[test]
fn single_line_overlays_normalize_cr_and_crlf_on_paste() {
    let mut rename = TuiView::headless_for_test(80, 24);
    rename.overlay(OverlayCommand::Open(OverlayOpen::Rename {
        initial: String::new(),
    }));
    assert!(rename
        .handle_crossterm(Event::Paste("line one\r\nline two\rline three".into()))
        .is_none());
    assert_eq!(
        rename.overlays.rename.as_ref().map(|o| o.buffer.as_str()),
        Some("line one line two line three")
    );

    let mut resume = TuiView::headless_for_test(80, 24);
    resume.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: resume_entries().to_vec(),
    }));
    assert!(resume
        .handle_crossterm(Event::Paste("line one\r\nline two\rline three".into()))
        .is_none());
    assert_eq!(
        resume.overlays.modal_list.query,
        "line one line two line three"
    );
}

#[test]
fn rename_overlay_enter_emits_rename_line() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Rename {
        initial: "  Fix picker wrap  ".into(),
    }));
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::Line(ref line)) if line == "/rename Fix picker wrap"
    ));
    assert!(
        v.overlays.rename.is_some(),
        "nonempty Enter waits for the save acknowledgement"
    );
}

#[test]
fn rename_overlay_is_modal() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_clickable_bash(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Rename {
        initial: "hello".into(),
    }));
    assert!(v
        .handle_crossterm(key_mod(KeyCode::Char('d'), KeyModifiers::CONTROL))
        .is_none());
    assert!(
        v.overlays.rename.is_some(),
        "Ctrl+D must not EOF while rename is open"
    );

    let _ = v.draw();
    assert!(buffer_has(&v, "Rename"), "{}", v.test_backend());
    assert!(buffer_has(&v, "hello"), "{}", v.test_backend());
    let (col, row) = v
        .geometry
        .header_hits
        .first()
        .map(|(_, rect)| (rect.x, rect.y))
        .expect("tool header hit");
    let card = v.geometry.card_layout.as_ref().expect("rename card").outer;
    assert!(
        row < card.y,
        "click target must be above the rename card ({row} < {})",
        card.y
    );
    assert!(v.handle_crossterm(mouse_down(col, row)).is_none());
    assert!(v.handle_crossterm(mouse_up(col, row)).is_none());
    assert_eq!(
        v.focus,
        Focus::Input,
        "click outside rename must not enter scrollback"
    );
    assert!(v.selection.is_none());
    assert!(v.overlays.rename.is_some());
    assert!(!v.slash_card_open());
}

#[test]
fn open_rename_closes_copy_status_model() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Copy {
        items: vec!["hello from assistant".into()],
    }));
    v.overlay(OverlayCommand::Open(OverlayOpen::Rename {
        initial: "hello".into(),
    }));
    assert!(v.overlays.rename.is_some());
    assert!(v.overlays.copy.is_none(), "opening rename must close copy");
    assert!(
        v.overlays.detail_list.is_none(),
        "opening rename must close status"
    );
    assert!(
        v.overlays.model.is_none(),
        "opening rename must close model"
    );

    v.overlay(OverlayCommand::Open(OverlayOpen::Status {
        lines: sample_status_lines(),
    }));
    assert!(
        v.overlays.rename.is_none(),
        "opening status must close rename"
    );
    v.overlay(OverlayCommand::Open(OverlayOpen::Rename {
        initial: "hello".into(),
    }));
    v.overlay(OverlayCommand::Open(OverlayOpen::Model {
        current: sample_model_overlay().current,
        small: None,
        entries: sample_model_overlay().entries,
    }));
    assert!(
        v.overlays.rename.is_none(),
        "opening model must close rename"
    );
    v.overlay(OverlayCommand::Open(OverlayOpen::Rename {
        initial: "hello".into(),
    }));
    v.overlay(OverlayCommand::Open(OverlayOpen::Copy {
        items: vec!["hello from assistant".into()],
    }));
    assert!(v.overlays.copy.is_some());
    assert!(
        v.overlays.rename.is_none(),
        "opening copy must close rename"
    );
}

#[test]
fn model_picker_search_filters_without_changing_submission_identity() {
    let mut entries: Vec<_> = (0..24)
        .map(|i| model_picker_entry(&format!("model-{i}"), "Demo"))
        .collect();
    entries[17].provider = "edge".into();
    entries[17].token = "edge/model-17".into();
    entries[17].name = format!("{} TAIL", "long ".repeat(70));
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Model {
        current: "model-0".into(),
        small: None,
        entries,
    }));
    v.draw().unwrap();
    assert!(buffer_has(&v, "Type to search"));
    assert!(buffer_has(&v, "█"));
    v.handle_crossterm(Event::Paste("/nomatch".into()));
    assert!(v.handle_crossterm(key_enter()).is_none());
    v.draw().unwrap();
    assert!(buffer_has(&v, "No matching models"));
    assert!(!buffer_has(&v, "Enter main"));
    v.handle_crossterm(key_code(KeyCode::Esc));
    v.handle_crossterm(Event::Paste("/edge".into()));
    v.draw().unwrap();
    assert!(buffer_has(&v, "1 / 24"));
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    v.handle_crossterm(key_code(KeyCode::Right));
    v.draw().unwrap();
    assert!(buffer_has(&v, "TAIL"));
    v.handle_crossterm(key_code(KeyCode::Esc));
    assert_eq!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::PickModel("edge/model-17".into()))
    );
}

#[test]
fn model_overlay_small_model_badge_toggle_clear_and_refresh() {
    let ctrl_x = || key_mod(KeyCode::Char('x'), KeyModifiers::CONTROL);
    let mut v = TuiView::headless_for_test(90, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Model {
        current: "gpt-5".into(),
        small: Some("gpt-5-mini".into()),
        entries: sample_model_overlay().entries,
    }));
    v.draw().unwrap();
    assert!(buffer_has(&v, "[small]"), "{}", v.test_backend());
    assert!(
        buffer_has(&v, "Space set small") && buffer_has(&v, "Ctrl+X clear small"),
        "{}",
        v.test_backend()
    );

    assert_eq!(
        v.handle_crossterm(key(' ')),
        Some(InputEvent::PickSmallModel(Some("default/gpt-5".into())))
    );
    assert!(
        v.overlays.model.is_some(),
        "toggling small model must keep /model open"
    );

    assert_eq!(
        v.handle_crossterm(ctrl_x()),
        Some(InputEvent::PickSmallModel(None))
    );
    assert!(v.overlays.model.is_some());

    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    v.draw().unwrap();
    assert!(buffer_has(&v, "Space clear small"), "{}", v.test_backend());
    assert!(
        !buffer_has(&v, "Ctrl+X clear small"),
        "{}",
        v.test_backend()
    );
    assert_eq!(
        v.handle_crossterm(key(' ')),
        Some(InputEvent::PickSmallModel(None))
    );

    v.handle_crossterm(key_code(KeyCode::Right));
    v.draw().unwrap();
    assert!(buffer_has(&v, "Small model  yes"), "{}", v.test_backend());
    v.handle_crossterm(key_code(KeyCode::Left));

    v.handle_crossterm(key('g'));
    v.handle_crossterm(key('p'));
    v.handle_crossterm(key('t'));
    v.handle_crossterm(key(' '));
    assert_eq!(v.overlays.modal_list.query, "gpt ");

    v.overlay(OverlayCommand::Refresh(OverlayRefresh::Model {
        current: "gpt-5".into(),
        small: Some("gpt-5".into()),
        entries: sample_model_overlay().entries,
    }));
    let state = v.overlays.model.as_ref().unwrap();
    assert_eq!(state.small.as_deref(), Some("gpt-5"));
    assert_eq!(state.entries[state.selected].token, "gpt-5");
    assert_eq!(v.overlays.modal_list.query, "gpt ");
}

fn model_hint_view(w: u16, h: u16, small: Option<&str>) -> TuiView {
    let mut v = TuiView::headless_for_test(w, h);
    let model = sample_model_overlay();
    v.overlay(OverlayCommand::Open(OverlayOpen::Model {
        current: model.current,
        small: small.map(str::to_owned),
        entries: model.entries,
    }));
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    v.draw().unwrap();
    v
}

#[test]
fn model_hint_compact_frames() {
    for (w, h, small, expected) in [
        (
            55,
            14,
            None,
            "│  → info · Enter main · Space set small · Esc close  │",
        ),
        (
            55,
            14,
            Some("gpt-5-mini"),
            "│ → info · Enter main · Space clear small · Esc close │",
        ),
        (40, 12, None, "│  Enter main · Space set small · Esc  │"),
        (
            40,
            12,
            Some("gpt-5-mini"),
            "│ Enter main · Space clear small · Esc │",
        ),
    ] {
        let v = model_hint_view(w, h, small);
        assert_eq!(visual_buffer_row(&v, h - 2), expected);
        assert!(buffer_has(&v, "✓ gpt-5"));
        assert!(!buffer_has(&v, "✓ gpt-5-mini"));
        assert_eq!(buffer_has(&v, "[small]"), small.is_some());
        assert_eq!(v.overlays.model.as_ref().unwrap().selected, 1);
        assert_no_horizontal_overflow(&v);
    }
}

#[test]
fn model_hint_refresh_tracks_token() {
    let mut v = model_hint_view(55, 14, None);
    let refresh = |small: Option<&str>| {
        let model = sample_model_overlay();
        OverlayCommand::Refresh(OverlayRefresh::Model {
            current: model.current,
            small: small.map(str::to_owned),
            entries: model.entries,
        })
    };
    assert_eq!(
        v.handle_crossterm(key(' ')),
        Some(InputEvent::PickSmallModel(Some(
            "default/gpt-5-mini".into()
        )))
    );
    v.draw().unwrap();
    assert!(v.overlays.model.is_some() && buffer_has(&v, "Space set small"));
    assert!(!buffer_has(&v, "[small]"));

    v.overlay(refresh(None));
    v.draw().unwrap();
    assert!(v.overlays.model.is_some() && buffer_has(&v, "Space set small"));
    assert!(!buffer_has(&v, "[small]"));

    v.overlay(refresh(Some("gpt-5-mini")));
    v.draw().unwrap();
    assert!(buffer_has(&v, "[small]") && buffer_has(&v, "Space clear small"));
    assert_eq!(
        v.handle_crossterm(key(' ')),
        Some(InputEvent::PickSmallModel(None))
    );
    v.draw().unwrap();
    assert!(v.overlays.model.is_some() && buffer_has(&v, "Space clear small"));
    assert!(buffer_has(&v, "[small]"));
    assert!(buffer_has(&v, "✓ gpt-5") && !buffer_has(&v, "✓ gpt-5-mini"));

    v.overlay(refresh(None));
    v.draw().unwrap();
    assert!(buffer_has(&v, "Space set small") && !buffer_has(&v, "[small]"));
}

#[test]
fn model_hint_same_id_different_tokens() {
    let ctrl_x = || key_mod(KeyCode::Char('x'), KeyModifiers::CONTROL);
    let entry = |provider: &str| ModelPickerEntry {
        token: format!("{provider}/m"),
        provider: provider.into(),
        ..model_picker_entry("m", "m")
    };
    let mut v = TuiView::headless_for_test(55, 14);
    v.overlay(OverlayCommand::Open(OverlayOpen::Model {
        current: "a/m".into(),
        small: Some("a/m".into()),
        entries: vec![entry("a"), entry("b")],
    }));
    v.draw().unwrap();
    assert!(buffer_has(&v, "Space clear small"));
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    v.draw().unwrap();
    assert!(buffer_has(&v, "Space set small"));

    v.overlay(OverlayCommand::Refresh(OverlayRefresh::Model {
        current: "a/m".into(),
        small: Some("a/m".into()),
        entries: vec![entry("b"), entry("a")],
    }));
    v.draw().unwrap();
    let state = v.overlays.model.as_ref().unwrap();
    assert_eq!(state.entries[state.selected].token, "b/m");
    assert!(buffer_has(&v, "Space set small"));
    assert!(!visual_buffer_row(&v, 3).contains("[small]"));
    let current = visual_buffer_row(&v, 4);
    assert!(current.contains("✓ m") && current.contains("[small]"));
    assert_eq!(
        v.handle_crossterm(key(' ')),
        Some(InputEvent::PickSmallModel(Some("b/m".into())))
    );
    assert_eq!(
        v.handle_crossterm(ctrl_x()),
        Some(InputEvent::PickSmallModel(None))
    );
    assert!(v.overlays.model.is_some());
}

#[test]
fn model_hint_focus_and_details() {
    let mut v = model_hint_view(55, 14, None);
    for ch in "gpt".chars() {
        assert!(v.handle_crossterm(key(ch)).is_none());
    }
    v.draw().unwrap();
    assert!(buffer_has(&v, "↓ results") && !buffer_has(&v, "Space set small"));
    assert!(v.handle_crossterm(key(' ')).is_none());
    v.draw().unwrap();
    assert_eq!(v.overlays.modal_list.query, "gpt ");
    assert!(!buffer_has(&v, "Space set small"));

    v.handle_crossterm(key_code(KeyCode::Backspace));
    v.handle_crossterm(key_code(KeyCode::Down));
    v.draw().unwrap();
    assert!(!v.overlays.modal_list.search_active);
    assert!(buffer_has(&v, "Space set small · Esc clear"));
    v.handle_crossterm(key_code(KeyCode::Right));
    v.draw().unwrap();
    assert!(buffer_has(&v, "←/Esc back"));
    assert!(!buffer_has(&v, "Enter main") && !buffer_has(&v, "Space set small"));

    v.handle_crossterm(key_code(KeyCode::Left));
    v.draw().unwrap();
    assert!(buffer_has(&v, "Space set small · Esc clear"));
    v.handle_crossterm(key_code(KeyCode::Esc));
    v.draw().unwrap();
    assert!(v.overlays.modal_list.query.is_empty() && v.overlays.model.is_some());
    assert!(buffer_has(&v, "Space set small · Esc close"));
    v.handle_crossterm(key_code(KeyCode::Esc));
    assert!(v.overlays.model.is_none());
}

#[test]
fn model_hint_empty_results() {
    let mut v = TuiView::headless_for_test(55, 14);
    v.overlay(OverlayCommand::Open(OverlayOpen::Model {
        current: String::new(),
        small: None,
        entries: Vec::new(),
    }));
    v.draw().unwrap();
    assert!(buffer_has(&v, "No models configured"));
    assert!(!buffer_has(&v, "Enter main") && !buffer_has(&v, "Space set small"));

    let mut v = model_hint_view(55, 14, None);
    v.handle_crossterm(Event::Paste("zzz".into()));
    v.draw().unwrap();
    assert!(buffer_has(&v, "No matching models"));
    assert!(!buffer_has(&v, "Enter main") && !buffer_has(&v, "Space set small"));
}

fn filtered_model_picker() -> TuiView {
    let mut v = TuiView::headless_for_test(55, 14);
    v.overlay(OverlayCommand::Open(OverlayOpen::Model {
        current: "main".into(),
        small: None,
        entries: vec![
            model_picker_entry("main", "main"),
            model_picker_entry("target", "find target"),
            model_picker_entry("find-more", "find-more"),
        ],
    }));
    v.handle_crossterm(Event::Paste("find".into()));
    v.handle_crossterm(key_code(KeyCode::Down));
    v.draw().unwrap();
    assert_eq!(v.overlays.model.as_ref().unwrap().selected, 1);
    v
}

#[test]
fn filtered_model_refresh_keeps_identity_across_provider_changes() {
    let mut v = TuiView::headless_for_test(55, 14);
    let entries = |qualified| {
        ["foo", "default/foo"]
            .map(|id| {
                let mut entry = model_picker_entry(id, id);
                if qualified {
                    entry.provider = "default".into();
                    entry.token = format!("default/{id}");
                }
                entry
            })
            .to_vec()
    };
    v.overlay(OverlayCommand::Open(OverlayOpen::Model {
        current: "foo".into(),
        small: None,
        entries: entries(false),
    }));
    v.handle_crossterm(Event::Paste("foo".into()));
    v.handle_crossterm(key_code(KeyCode::Down));
    v.handle_crossterm(key_code(KeyCode::Down));
    assert_eq!(
        v.handle_crossterm(key(' ')),
        Some(InputEvent::PickSmallModel(Some(
            "default/default/foo".into()
        )))
    );
    for qualified in [true, false] {
        let models = entries(qualified);
        v.overlay(OverlayCommand::Refresh(OverlayRefresh::Model {
            current: models[0].token.clone(),
            small: Some(models[1].token.clone()),
            entries: models,
        }));
        v.draw().unwrap();
        let state = v.overlays.model.as_ref().unwrap();
        assert_eq!(state.entries[state.selected].model_id, "default/foo");
        assert!(buffer_has(&v, "Space clear small"));
        assert_eq!(
            v.handle_crossterm(key(' ')),
            Some(InputEvent::PickSmallModel(None))
        );
    }
}

#[test]
fn filtered_model_refresh_keeps_actions_on_visible_results() {
    let mut v = filtered_model_picker();
    let old = v.geometry.modal_row_hits[0].1;
    v.overlay(OverlayCommand::Refresh(OverlayRefresh::Model {
        current: "main".into(),
        small: Some("target".into()),
        entries: vec![
            model_picker_entry("main", "main"),
            model_picker_entry("target", "renamed"),
            model_picker_entry("find-more", "find-more"),
        ],
    }));
    assert_eq!(v.overlays.model.as_ref().unwrap().selected, 2);
    // A click on a previously painted hit must not restore the hidden row.
    v.handle_crossterm(mouse_down(old.x + 1, old.y));
    v.handle_crossterm(mouse_up(old.x + 1, old.y));
    v.draw().unwrap();
    assert_eq!(v.overlays.modal_list.query, "find");
    assert!(!v.overlays.modal_list.search_active);
    assert!(buffer_has(&v, "Space set small · Esc clear"));
    assert_eq!(
        v.handle_crossterm(key(' ')),
        Some(InputEvent::PickSmallModel(Some("default/find-more".into())))
    );
    v.handle_crossterm(key_code(KeyCode::Right));
    v.draw().unwrap();
    assert!(buffer_has(&v, "Model details") && buffer_has(&v, "find-more"));
    assert!(!buffer_has(&v, "renamed"));
    v.handle_crossterm(key_code(KeyCode::Left));
    assert_eq!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::PickModel("default/find-more".into()))
    );
}

#[test]
fn filtered_model_refresh_closes_stale_details_when_no_matches_remain() {
    let mut v = filtered_model_picker();
    v.handle_crossterm(key_code(KeyCode::Right));
    v.draw().unwrap();
    assert!(buffer_has(&v, "Model details"));
    v.overlay(OverlayCommand::Refresh(OverlayRefresh::Model {
        current: "main".into(),
        small: None,
        entries: vec![
            model_picker_entry("main", "main"),
            model_picker_entry("target", "renamed"),
        ],
    }));
    v.draw().unwrap();
    assert!(buffer_has(&v, "No matching models"));
    assert!(!buffer_has(&v, "Enter main"));
    assert!(v.handle_crossterm(key_enter()).is_none());
    v.handle_crossterm(key_code(KeyCode::Right));
    v.draw().unwrap();
    assert!(!buffer_has(&v, "Model details"));
    v.handle_crossterm(key_code(KeyCode::Esc));
    v.draw().unwrap();
    assert!(v.overlays.modal_list.query.is_empty() && v.overlays.model.is_some());
}

#[test]
fn model_hint_resize_preserves_selection() {
    let mut v = TuiView::headless_for_test(55, 15);
    v.overlay(OverlayCommand::Open(OverlayOpen::Model {
        current: "gpt-0".into(),
        small: None,
        entries: (0..20)
            .map(|i| model_picker_entry(&format!("gpt-{i}"), "Demo"))
            .collect(),
    }));
    v.handle_crossterm(Event::Paste("gpt".into()));
    for _ in 0..14 {
        v.handle_crossterm(key_code(KeyCode::Down));
    }
    v.draw().unwrap();
    let hits = |v: &TuiView| {
        v.geometry
            .modal_row_hits
            .iter()
            .map(|(index, rect, _)| (*index, *rect))
            .collect::<Vec<_>>()
    };
    let token = |v: &TuiView| {
        let model = v.overlays.model.as_ref().unwrap();
        model.entries[model.selected].token.clone()
    };
    assert_eq!(v.overlays.modal_chrome.popup_area.unwrap().height, 15);
    assert!(!v.overlays.modal_list.search_active);
    assert!(buffer_has(&v, "→ info"));
    let before_scroll = v.overlays.modal_list.scroll;
    let before_hits = hits(&v);
    let before_token = token(&v);
    assert_eq!(before_token, "gpt-13");
    assert!(before_hits[0].0 > 0);

    super::rail::resize_view(&mut v, 55, 16);
    assert_eq!(v.overlays.modal_chrome.popup_area.unwrap().height, 16);
    assert!(!v.overlays.modal_list.search_active);
    assert_eq!(v.overlays.modal_list.query, "gpt");
    assert_eq!(token(&v), before_token);
    assert!(buffer_has(&v, "→ details"));
    assert!(visual_buffer_row(&v, 13).contains("↑/↓ select · Enter main · Space set small"));
    assert!(visual_buffer_row(&v, 14).contains("→ details · Esc clear"));

    super::rail::resize_view(&mut v, 55, 15);
    assert_eq!(v.overlays.modal_chrome.popup_area.unwrap().height, 15);
    assert!(!v.overlays.modal_list.search_active);
    assert_eq!(v.overlays.modal_list.query, "gpt");
    assert!(buffer_has(&v, "→ info"));
    let after_scroll = v.overlays.modal_list.scroll;
    let after_hits = hits(&v);
    let after_token = token(&v);
    assert_eq!(after_scroll, before_scroll);
    assert_eq!(after_hits, before_hits);
    assert_eq!(after_token, before_token);
}

#[test]
fn model_hint_resize_fallback() {
    for (w, h) in [(19, 14), (55, 5)] {
        let v = model_hint_view(w, h, None);
        assert!(buffer_has(&v, "Esc close / Resize"));
        assert!(!buffer_has(&v, "Enter main") && !buffer_has(&v, "Space set small"));
    }
}

#[test]
fn overlay_page_keys_move_selection_by_page() {
    let points: Vec<RewindPick> = (0..10)
        .map(|i| RewindPick {
            prompt_index: i,
            preview: format!("turn {i}"),
        })
        .collect();
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::RewindPicker { points }));
    assert_eq!(
        v.overlays.rewind.as_ref().map(RewindState::selected),
        Some(9)
    );
    assert!(v.handle_crossterm(key_code(KeyCode::PageUp)).is_none());
    assert_eq!(
        v.overlays.rewind.as_ref().map(RewindState::selected),
        Some(1)
    );
    assert!(v.handle_crossterm(key_code(KeyCode::PageUp)).is_none());
    assert_eq!(
        v.overlays.rewind.as_ref().map(RewindState::selected),
        Some(0)
    );
}

#[test]
fn edit_esc_aborts_and_restores_stash_without_rewind() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.set_input("old draft");
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    v.draw().unwrap();
    let _ = v.handle_crossterm(key('e'));
    v.set_input("half-edited");
    assert!(matches!(
        v.handle_crossterm(key_code(KeyCode::Esc)),
        Some(InputEvent::QueueAbortEdit { drain: true })
    ));
    assert_eq!(v.input.buffer(), "old draft");
    assert!(v.editing_queue.is_none());
}

#[test]
fn delete_editing_row_restores_stash() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.set_input("old draft");
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    v.draw().unwrap();
    let _ = v.handle_crossterm(key('e'));
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    v.draw().unwrap();
    assert!(matches!(
        v.handle_crossterm(key('d')),
        Some(InputEvent::QueueRemove(ref id)) if id == "a"
    ));
    assert_eq!(v.input.buffer(), "old draft");
    assert!(v.editing_queue.is_none());
}

#[test]
fn delete_other_row_keeps_edit_session() {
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
        v.handle_crossterm(key('d')),
        Some(InputEvent::QueueRemove(ref id)) if id == "b"
    ));
    assert_eq!(v.input.buffer(), "half-edited");
    assert_eq!(
        v.editing_queue.as_ref().map(|s| s.prompt_id.as_str()),
        Some("a")
    );
}

#[test]
fn footer_shows_overlay_hints() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_model("gpt-5");
    v.set_permission_ask(Some(("bash", "echo")));
    let _ = v.draw();
    assert!(
        buffer_has(&v, "y allow once")
            && buffer_has(&v, "a allow for session")
            && !buffer_has(&v, "w always allow")
            && buffer_has(&v, "n/Esc deny"),
        "{}",
        v.test_backend()
    );
    v.permission_resolved(false);
    v.handle_crossterm(key('/'));
    let _ = v.draw();
    assert_eq!(
        buffer_row(&v, footer_row(&v)).trim(),
        "↑/↓ select · Tab complete · Enter run · Esc close"
    );
    assert!(buffer_has(&v, "gpt-5"));
}

#[test]
fn rewind_status_omits_stop() {
    let mut v = TuiView::headless_for_test(80, 12);
    v.apply_event(&SessionEvent::OperationStarted {
        operation: shell::SessionOperation::Rewinding,
    });
    v.tick(Instant::now());
    let (status_y, status) = row_above_input(&v);
    assert!(status.contains("Rewinding…"), "{status:?}");
    assert!(
        !status.contains("Ctrl+C stop"),
        "rewind must not show a stop hint: {status:?}"
    );
    assert_eq!(
        v.test_backend().buffer()[(content_x(&v), status_y)].fg,
        rgb(RETRYING),
        "rewinding spinner should reuse RETRYING"
    );
}

#[test]
fn slash_commands_overlay_history_without_moving_it() {
    let mut v = TuiView::headless_for_test(80, 24);
    fill_users(&mut v, 40);
    let _ = v.draw();
    let before_area = v.geometry.transcript_area;
    let before_page = v.page;
    let before_scroll = v.scroll;
    let before_top = buffer_row(&v, before_area.y);
    let before_input = v.geometry.input_area;

    v.handle_crossterm(key('/'));
    let _ = v.draw();

    assert_eq!(v.geometry.transcript_area, before_area);
    assert_eq!(v.page, before_page);
    assert_eq!(v.scroll, before_scroll);
    assert_eq!(buffer_row(&v, before_area.y), before_top);
    assert!(v.follow);
    assert_eq!(v.geometry.input_area, before_input);
    let card = v.geometry.card_layout.as_ref().expect("slash card");
    assert!(
        card.outer.y >= before_area.y && card.outer.bottom() == before_area.bottom(),
        "command suggestions must overlay the bottom of the transcript\n{}",
        v.test_backend()
    );

    v.handle_crossterm(key('h'));
    v.draw().unwrap();
    assert_eq!(v.geometry.transcript_area, before_area);
    assert_eq!(v.page, before_page);
    assert_eq!(v.scroll, before_scroll);
    assert_eq!(buffer_row(&v, before_area.y), before_top);

    v.handle_crossterm(key_code(KeyCode::Esc));
    v.draw().unwrap();
    assert!(v.geometry.card_layout.is_none());
    assert_eq!(v.geometry.transcript_area, before_area);
    assert_eq!(v.page, before_page);
    assert_eq!(v.scroll, before_scroll);
    assert_eq!(buffer_row(&v, before_area.y), before_top);
}

#[test]
fn slash_commands_keep_scrolled_history_anchored() {
    let mut v = TuiView::headless_for_test(80, 24);
    fill_users(&mut v, 40);
    v.draw().unwrap();
    v.handle_crossterm(key_code(KeyCode::PageUp));
    v.draw().unwrap();
    let before_scroll = v.scroll;
    let before_anchor = v.anchor;
    let before_top = buffer_row(&v, v.geometry.transcript_area.y);

    for event in [key('/'), key('h'), key_code(KeyCode::Esc)] {
        v.handle_crossterm(event);
        v.draw().unwrap();
        assert!(!v.follow);
        assert_eq!(v.scroll, before_scroll);
        assert_eq!(v.anchor, before_anchor);
        assert_eq!(buffer_row(&v, v.geometry.transcript_area.y), before_top);
    }
}

#[test]
fn resume_picker_overlays_history_and_emits_selected_path() {
    let mut v = TuiView::headless_for_test(80, 24);
    fill_users(&mut v, 40);
    let _ = v.draw();
    let entries = [
        picker_entry("/tmp/first.jsonl", "First conversation", "first"),
        picker_entry("/tmp/second.jsonl", "Second conversation", "second"),
    ];

    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: (entries).to_vec(),
    }));
    let _ = v.draw();
    assert!(
        v.geometry.card_layout.is_none(),
        "resume must not use the 8-row card"
    );
    assert!(buffer_has(&v, "Resume session"), "{}", v.test_backend());
    assert!(buffer_has(&v, "[X]"), "{}", v.test_backend());
    assert!(buffer_has(&v, "Type to search"), "{}", v.test_backend());
    assert!(buffer_has(&v, "First conversation"), "{}", v.test_backend());
    assert!(
        buffer_has(&v, "Second conversation"),
        "{}",
        v.test_backend()
    );
    assert!(
        !buffer_has(&v, "(●)") && !buffer_has(&v, "(○)"),
        "resume rows use the highlight instead of radio markers\n{}",
        v.test_backend()
    );

    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::ResumeSession(path))
            if path.as_path() == Path::new("/tmp/second.jsonl")
    ));
    assert!(v.overlays.resume.is_none());
}

#[test]
fn resume_modal_is_near_fullscreen_on_100x40() {
    let mut v = TuiView::headless_for_test(100, 40);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: (resume_entries()).to_vec(),
    }));
    let _ = v.draw();
    let popup = v.overlays.modal_chrome.popup_area.expect("popup");
    assert_eq!(popup, Rect::new(1, 1, 98, 38), "{}", v.test_backend());
    assert!(v.handle_crossterm(mouse_down(0, 20)).is_none());
    assert!(v.overlays.resume.is_none(), "gutter click closes");
}

#[test]
fn skills_modal_stays_large_centered_on_100x40() {
    let mut v = TuiView::headless_for_test(100, 40);
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
            items: vec![overlay_item(
                overlay_skill(true, true),
                SkillModalGroup::Project
            )]
        })),
        OverlayAck::Hosted
    );
    let _ = v.draw();
    let popup = v.overlays.modal_chrome.popup_area.expect("popup");
    assert_eq!(popup.width, 90, "{}", v.test_backend());
    assert_eq!(popup.height, 26, "{}", v.test_backend());
    assert_eq!(popup.x, 5);
}

#[test]
fn resume_page_down_uses_full_list_height_not_medium() {
    let entries: Vec<SessionPickerEntry> = (0..28)
        .map(|i| picker_entry(&format!("/tmp/p{i}.jsonl"), &format!("Page{i}"), "1h ago"))
        .collect();
    let mut v = TuiView::headless_for_test(100, 40);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: (entries).to_vec(),
    }));
    assert_eq!(v.overlays.modal_list.selected, 0);
    assert!(v.handle_crossterm(key_code(KeyCode::PageDown)).is_none());
    assert_eq!(
        v.overlays.modal_list.selected, 27,
        "full() list height on 100x40 is > 25 (medium); one PageDown must reach the last of 28"
    );
}

#[test]
fn resume_expand_keeps_sessions_above_selected() {
    let entries: Vec<SessionPickerEntry> = (0..5)
        .map(|i| picker_entry(&format!("/tmp/pin{i}.jsonl"), &format!("Pin{i}"), "1h ago"))
        .collect();
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: (entries).to_vec(),
    }));
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert_eq!(v.overlays.modal_list.selected, 2);
    assert_eq!(v.overlays.modal_list.scroll, 0);
    assert!(matches!(
        v.handle_crossterm(key_code(KeyCode::Right)),
        Some(InputEvent::LoadResumePreview(_))
    ));
    let _ = v.draw();
    assert_eq!(
        v.overlays.modal_list.scroll,
        0,
        "expand must not pin by setting scroll = selected\n{}",
        v.test_backend()
    );
    assert_eq!(v.overlays.modal_list.selected, 2);
    assert!(buffer_has(&v, "Pin2"), "{}", v.test_backend());
    assert!(buffer_has(&v, "Session:"), "{}", v.test_backend());
    assert!(
        buffer_has(&v, "Pin0"),
        "sessions above the expanded title must stay visible\n{}",
        v.test_backend()
    );
}

#[test]
fn resume_expand_last_visible_row_scrolls_up_enough_for_details() {
    let entries: Vec<SessionPickerEntry> = (0..30)
        .map(|i| {
            picker_entry(
                &format!("/tmp/tail{i:02}.jsonl"),
                &format!("Tail{i:02}"),
                "1h ago",
            )
        })
        .collect();
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: (entries).to_vec(),
    }));
    for _ in 0..40 {
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    }
    let _ = v.draw();
    assert_eq!(v.overlays.modal_list.selected, 29);
    let scroll_before = v.overlays.modal_list.scroll;
    assert!(scroll_before > 0, "last row is below the first page");
    assert!(buffer_has(&v, "Tail29"), "{}", v.test_backend());
    assert!(
        buffer_has(&v, &format!("Tail{scroll_before:02}")),
        "top of the window before expand\n{}",
        v.test_backend()
    );
    assert!(matches!(
        v.handle_crossterm(key_code(KeyCode::Right)),
        Some(InputEvent::LoadResumePreview(_))
    ));
    let _ = v.draw();
    assert!(
        buffer_has(&v, "Session:"),
        "Codex scrolls up just enough so the last-row details are visible\n{}",
        v.test_backend()
    );
    assert!(buffer_has(&v, "Tail29"), "{}", v.test_backend());
    assert!(
        buffer_has(&v, "Tail28"),
        "sessions immediately above the last row stay\n{}",
        v.test_backend()
    );
    assert!(
        v.overlays.modal_list.scroll > scroll_before,
        "must eat rows above to reveal details, scroll {} -> {}\n{}",
        scroll_before,
        v.overlays.modal_list.scroll,
        v.test_backend()
    );
    assert!(
        v.overlays.modal_list.scroll < v.overlays.modal_list.selected,
        "must not pin the title to the top of the list\n{}",
        v.test_backend()
    );
    assert!(
        !buffer_has(&v, &format!("Tail{scroll_before:02}")),
        "the old top row should leave to make room for details\n{}",
        v.test_backend()
    );
}

#[test]
fn resume_wheel_moves_selection_when_expanded_details_fit() {
    let entries: Vec<SessionPickerEntry> = (0..5)
        .map(|i| picker_entry(&format!("/tmp/pin{i}.jsonl"), &format!("Pin{i}"), "1h ago"))
        .collect();
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: (entries).to_vec(),
    }));
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert!(matches!(
        v.handle_crossterm(key_code(KeyCode::Right)),
        Some(InputEvent::LoadResumePreview(_))
    ));
    v.draw().unwrap();
    assert_eq!(v.overlays.modal_list.selected, 2);
    assert_eq!(v.overlays.modal_list.scroll, 0);
    v.handle_wheel(1);
    assert_eq!(
        v.overlays.modal_list.selected,
        3,
        "wheel must move to the next session when details already fit\n{}",
        v.test_backend()
    );
}

#[test]
fn resume_page_down_leaves_details_when_they_cannot_scroll() {
    let entries = [
        picker_entry("/tmp/a.jsonl", "Alpha session title", "1h ago"),
        picker_entry("/tmp/b.jsonl", "Beta session title", "2h ago"),
        picker_entry("/tmp/c.jsonl", "Gamma session title", "3h ago"),
    ];
    let mut v = TuiView::headless_for_test(80, 16);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: (entries).to_vec(),
    }));
    assert!(matches!(
        v.handle_crossterm(key_code(KeyCode::Right)),
        Some(InputEvent::LoadResumePreview(_))
    ));
    v.draw().unwrap();
    assert_eq!(v.overlays.modal_list.selected, 0);
    for _ in 0..6 {
        assert!(v.handle_crossterm(key_code(KeyCode::PageDown)).is_none());
    }
    assert!(
        v.overlays.modal_list.selected > 0,
        "PageDown past the last detail row must change sessions\n{}",
        v.test_backend()
    );
}

#[test]
fn resume_expand_adds_scrollbar_when_details_overflow() {
    let entries = [
        picker_entry("/tmp/a.jsonl", "Alpha session title", "1h ago"),
        picker_entry("/tmp/b.jsonl", "Beta session title", "2h ago"),
        picker_entry("/tmp/c.jsonl", "Gamma session title", "3h ago"),
    ];
    let mut v = TuiView::headless_for_test(80, 16);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: (entries).to_vec(),
    }));
    let _ = v.draw();
    assert!(
        !buffer_has(&v, "█"),
        "collapsed 3 rows need no thumb\n{}",
        v.test_backend()
    );
    assert!(matches!(
        v.handle_crossterm(key_code(KeyCode::Right)),
        Some(InputEvent::LoadResumePreview(_))
    ));
    let _ = v.draw();
    assert!(buffer_has(&v, "Session:"), "{}", v.test_backend());
    assert!(
        buffer_has(&v, "█"),
        "expanded content must show its overflow\n{}",
        v.test_backend()
    );
}

#[test]
fn resume_scrollbar_follows_leaf_index_when_many_sessions() {
    let entries: Vec<SessionPickerEntry> = (0..40)
        .map(|i| {
            picker_entry(
                &format!("/tmp/many{i}.jsonl"),
                &format!("Many{i}"),
                "1h ago",
            )
        })
        .collect();
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: (entries).to_vec(),
    }));
    let _ = v.draw();
    assert!(
        buffer_has(&v, "█"),
        "40 leaves need a thumb\n{}",
        v.test_backend()
    );
    assert!(matches!(
        v.handle_crossterm(key_code(KeyCode::Right)),
        Some(InputEvent::LoadResumePreview(_))
    ));
    let _ = v.draw();
    assert!(
        buffer_has(&v, "█"),
        "expand must keep leaf-count thumb\n{}",
        v.test_backend()
    );
}

#[test]
fn resume_picker_selection_stops_at_ends() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: ([
            picker_entry("/tmp/first.jsonl", "First conversation", "first"),
            picker_entry("/tmp/second.jsonl", "Second conversation", "second"),
            picker_entry("/tmp/third.jsonl", "Third conversation", "third"),
        ])
        .to_vec(),
    }));

    assert!(v.handle_crossterm(key_code(KeyCode::Up)).is_none());
    let first = v.overlays.modal_list.selected;
    assert!(v.handle_crossterm(key_code(KeyCode::Up)).is_none());
    assert_eq!(
        v.overlays.modal_list.selected, first,
        "Up stops at the first visible row"
    );

    for _ in 0..10 {
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    }
    let last = v.overlays.modal_list.selected;
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert_eq!(
        v.overlays.modal_list.selected, last,
        "Down stops at the last visible row"
    );
    assert!(last > first, "grouped list has more than one visible row");
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::ResumeSession(path))
            if path.as_path() == Path::new("/tmp/third.jsonl")
    ));
}

#[test]
fn resume_picker_arrow_navigation_moves_and_stops_at_ends() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: ([
            picker_entry("/tmp/first.jsonl", "First conversation", "first"),
            picker_entry("/tmp/second.jsonl", "Second conversation", "second"),
        ])
        .to_vec(),
    }));
    assert!(v.handle_crossterm(key_code(KeyCode::Up)).is_none());
    assert!(
        v.overlays.modal_list.search_active,
        "Up from the first row focuses search"
    );
    assert!(v.overlays.modal_list.query.is_empty());
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert!(!v.overlays.modal_list.search_active);
    let first = v.overlays.modal_list.selected;
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    let last = v.overlays.modal_list.selected;
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert_eq!(v.overlays.modal_list.selected, last);
    assert!(last > first);
    assert!(
        v.overlays.modal_list.query.is_empty(),
        "arrows must not enter the query while the list is focused"
    );
    assert!(v.handle_crossterm(key_code(KeyCode::Up)).is_none());
    assert_eq!(v.overlays.modal_list.selected, first);
}

#[test]
fn resume_picker_ctrl_c_closes_without_resuming() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: ([picker_entry(
            "/tmp/first.jsonl",
            "First conversation",
            "first",
        )])
        .to_vec(),
    }));
    assert!(v
        .handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL))
        .is_none());
    assert!(v.overlays.resume.is_none());
}

#[test]
fn resume_picker_escape_closes_without_submitting() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: ([picker_entry(
            "/tmp/first.jsonl",
            "First conversation",
            "first",
        )])
        .to_vec(),
    }));
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(v.overlays.resume.is_none());
}

#[test]
fn resume_picker_empty_keeps_full_size_and_esc_returns_to_chat() {
    let mut v = TuiView::headless_for_test(100, 32);
    assert!(v.handle_crossterm(key('h')).is_none());
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: Vec::new(),
    }));
    let _ = v.draw();
    let popup = v.overlays.modal_chrome.popup_area.expect("resume popup");
    let area = v.overlays.modal_chrome.available_area.unwrap();
    let (expected, body, _) = crate::tui::modal_window::modal_regions(
        area,
        &crate::tui::modal_window::ModalSizing::full(),
        &["←/→/Tab page", "Esc close"],
    );
    assert_eq!(popup, expected);
    assert!(v.overlays.modal_chrome.resume_tab_rects.is_some());
    assert!(buffer_has(&v, "←/→/Tab page"));
    let row = find_row_in(&v, body, "No other sessions").unwrap();
    let detail = find_row_in(
        &v,
        body,
        "Previous chats appear here. The current chat is hidden.",
    )
    .unwrap();
    let above = row - (body.y + 1); // The first row contains the page tabs.
    let below = body.bottom() - detail - 1;
    assert!(above.abs_diff(below) <= 1, "{}", v.test_backend());
    let line = buffer_row_in(&v, body, row);
    assert!(line.trim_start().len().abs_diff(line.trim_end().len()) <= 1);
    assert!(buffer_has(&v, "No other sessions"));
    assert!(buffer_has(&v, "Esc close"));
    assert!(v.overlays.modal_chrome.search_bar_rect.is_none());

    assert!(v.handle_crossterm(key('/')).is_none());
    assert!(v.handle_crossterm(Event::Paste("query".into())).is_none());
    assert!(v.handle_crossterm(key_enter()).is_none());
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(v.overlays.resume.is_none());
    assert!(v.handle_crossterm(key('i')).is_none());
    assert_eq!(v.input.buffer(), "hi");
}

#[test]
fn resume_picker_has_no_gutter_with_seven_rows() {
    let entries: Vec<SessionPickerEntry> = (0..7)
        .map(|i| picker_entry(&format!("/tmp/s{i}.jsonl"), &format!("S{i}"), ""))
        .collect();
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: (entries).to_vec(),
    }));
    let _ = v.draw();
    assert!(
        v.geometry.card_layout.is_none(),
        "resume must not use the 8-row card"
    );
    assert!(!buffer_has(&v, "Today ("), "{}", v.test_backend());
    assert!(!buffer_has(&v, "Older ("), "{}", v.test_backend());
    assert!(buffer_has(&v, "S0"), "{}", v.test_backend());
    assert!(buffer_has(&v, "S6"), "{}", v.test_backend());
}

#[test]
fn resume_picker_type_filters_titles_and_backspace_restores() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: (resume_entries()).to_vec(),
    }));
    assert!(v.handle_crossterm(key('/')).is_none());
    for ch in "gam".chars() {
        assert!(v.handle_crossterm(key(ch)).is_none());
    }
    assert_eq!(v.overlays.modal_list.query, "gam");
    let _ = v.draw();
    assert!(buffer_has(&v, "Gamma three"));
    assert!(!buffer_has(&v, "Alpha one"), "{}", v.test_backend());
    assert!(!buffer_has(&v, "Beta two"), "{}", v.test_backend());
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::ResumeSession(path))
            if path.as_path() == Path::new("/tmp/gamma.jsonl")
    ));

    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: (resume_entries()).to_vec(),
    }));
    assert!(v.handle_crossterm(key('/')).is_none());
    for ch in "zzz".chars() {
        assert!(v.handle_crossterm(key(ch)).is_none());
    }
    assert_eq!(v.overlays.modal_list.query, "zzz");
    let _ = v.draw();
    assert!(!buffer_has(&v, "Alpha one"), "{}", v.test_backend());
    for _ in 0..3 {
        assert!(v.handle_crossterm(key_code(KeyCode::Backspace)).is_none());
    }
    assert!(v.overlays.modal_list.query.is_empty());
    let _ = v.draw();
    assert!(buffer_has(&v, "Alpha one"));
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert!(
        !v.overlays.modal_list.search_active,
        "down leaves search onto the first session"
    );
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::ResumeSession(path))
            if path.as_path() == Path::new("/tmp/beta.jsonl")
    ));
}

#[test]
fn resume_picker_slash_then_title_filters_without_literal_slash() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: ([
            picker_entry("/tmp/alpha.jsonl", "Alpha one", "just now"),
            picker_entry("/tmp/current.jsonl", "当前代码", "1m ago"),
        ])
        .to_vec(),
    }));
    assert!(v.handle_crossterm(key('/')).is_none());
    assert!(v.overlays.modal_list.query.is_empty());
    for ch in "当前代码".chars() {
        assert!(v.handle_crossterm(key(ch)).is_none());
    }
    assert_eq!(v.overlays.modal_list.query, "当前代码");
    let _ = v.draw();
    assert!(buffer_has(&v, "search:"), "{}", v.test_backend());
    assert!(
        buffer_has(&v, "1m ago"),
        "matching session should stay visible\n{}",
        v.test_backend()
    );
    assert!(!buffer_has(&v, "Alpha one"), "{}", v.test_backend());
    assert!(
        !buffer_has(&v, "No matching sessions"),
        "{}",
        v.test_backend()
    );
}

#[test]
fn resume_picker_esc_clears_query_then_closes() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: (resume_entries()).to_vec(),
    }));
    assert!(v.handle_crossterm(key('/')).is_none());
    assert!(v.handle_crossterm(key('z')).is_none());
    assert_eq!(v.overlays.modal_list.query, "z");
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(v.overlays.resume.is_some());
    assert!(v.overlays.modal_list.query.is_empty());
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::ResumeSession(path))
            if path.as_path() == Path::new("/tmp/beta.jsonl")
    ));

    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: (resume_entries()).to_vec(),
    }));
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(v.overlays.resume.is_none());
}

#[test]
fn resume_picker_enter_on_empty_filter_does_not_resume() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: (resume_entries()).to_vec(),
    }));
    assert!(v.handle_crossterm(key('/')).is_none());
    assert!(v.handle_crossterm(key('z')).is_none());
    let _ = v.draw();
    assert!(buffer_has(&v, "No matching sessions"));
    assert!(!buffer_has(&v, "No other sessions"));
    assert!(v.overlays.modal_chrome.search_bar_rect.is_some());
    assert!(v.handle_crossterm(key_enter()).is_none());
    assert!(v.overlays.resume.is_some());
}

#[test]
fn resume_picker_delete_then_y_emits_delete_listed_session() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: (resume_entries()).to_vec(),
    }));
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert!(v.handle_crossterm(key_code(KeyCode::Delete)).is_none());
    let queued = std::time::Instant::now() - Duration::from_millis(1);
    v.draw().unwrap();
    assert!(buffer_has(&v, "Delete this session?"));
    assert!(buffer_has(&v, "Delete “Beta two”?"));
    assert!(v.handle_crossterm_at(key('y'), queued).is_none());
    assert!(v.overlays.resume.is_some());
    assert!(matches!(
        v.handle_crossterm(key('y')),
        Some(InputEvent::DeleteListedSession(path))
            if path.as_path() == Path::new("/tmp/beta.jsonl")
    ));
    assert!(v.overlays.resume.is_some());
}

#[test]
fn resume_delete_confirm_enter_does_not_resume() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: (resume_entries()).to_vec(),
    }));
    assert!(v.handle_crossterm(key_code(KeyCode::Delete)).is_none());
    let _ = v.draw();
    assert!(
        buffer_has(&v, "Delete this session?"),
        "{}",
        v.test_backend()
    );
    assert!(
        v.handle_crossterm(key_enter()).is_none(),
        "Enter on delete confirm must not resume"
    );
    assert!(v.overlays.resume.is_some(), "picker stays open");
    assert!(
        v.overlays
            .resume
            .as_ref()
            .is_some_and(|state| state.pending_delete),
        "Enter must not leave the y/n confirm"
    );
}

#[test]
fn resume_picker_delete_then_n_cancels_delete_and_keeps_list() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: (resume_entries()).to_vec(),
    }));
    assert!(v.handle_crossterm(key_code(KeyCode::Delete)).is_none());
    assert!(v.handle_crossterm(key('n')).is_none());
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::ResumeSession(path))
            if path.as_path() == Path::new("/tmp/alpha.jsonl")
    ));
}

#[test]
fn resume_picker_up_from_first_leaf_does_not_select_a_header() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: (resume_entries()).to_vec(),
    }));
    let first = v.overlays.modal_list.selected;
    assert!(v.handle_crossterm(key_code(KeyCode::Up)).is_none());
    assert_eq!(
        v.overlays.modal_list.selected, first,
        "flat resume has no header above the first leaf"
    );
    assert!(
        v.overlays.modal_list.search_active,
        "up from the first row focuses search"
    );
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert!(!v.overlays.modal_list.search_active);
    assert_eq!(v.overlays.modal_list.selected, first);
    assert!(v.handle_crossterm(key_code(KeyCode::Delete)).is_none());
    assert!(
        v.overlays
            .resume
            .as_ref()
            .is_some_and(|state| state.pending_delete),
        "first row is a leaf so Delete arms confirmation"
    );
    let _ = v.draw();
    assert!(
        buffer_has(&v, "Delete this session?"),
        "{}",
        v.test_backend()
    );
}

#[test]
fn resume_typing_filters_without_deleting_or_navigating() {
    for query in ["dynamic", "jkhld", "day"] {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            generation: 1,
            scanning: false,
            entries: resume_entries().to_vec(),
        }));
        for ch in query.chars() {
            assert!(v.handle_crossterm(key(ch)).is_none());
        }
        assert_eq!(v.overlays.modal_list.query, query);
        assert!(!v.overlays.resume.as_ref().unwrap().pending_delete);
    }
}

#[test]
fn resume_delete_requires_a_painted_confirmation() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: resume_entries().to_vec(),
    }));
    v.draw().unwrap();
    assert!(v.handle_crossterm(key_code(KeyCode::Delete)).is_none());
    assert!(v.handle_crossterm(key('y')).is_none());
    assert!(!v.overlays.resume.as_ref().unwrap().pending_delete);
}

#[test]
fn resume_picker_slash_refocuses_existing_query_after_list_navigation() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: (resume_entries()).to_vec(),
    }));
    assert!(v.handle_crossterm(key('/')).is_none());
    assert!(v.handle_crossterm(key('a')).is_none());
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert!(!v.overlays.modal_list.search_active);
    assert_eq!(v.overlays.modal_list.query, "a");

    assert!(v.handle_crossterm(key('/')).is_none());
    assert!(v.overlays.modal_list.search_active);
    assert_eq!(
        v.overlays.modal_list.query, "a",
        "refocusing must preserve the query"
    );
    assert!(v.handle_crossterm(key('b')).is_none());
    assert_eq!(v.overlays.modal_list.query, "ab");
    assert!(v.handle_crossterm(key('/')).is_none());
    assert_eq!(
        v.overlays.modal_list.query, "ab/",
        "focused slash remains literal"
    );
}

#[test]
fn resume_picker_query_clamps_selection_instead_of_resetting() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: (resume_entries()).to_vec(),
    }));
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert!(v.handle_crossterm(key('e')).is_none());
    assert_eq!(v.overlays.modal_list.query, "e");
    assert_eq!(v.overlays.modal_list.selected, 2);
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert_eq!(v.overlays.modal_list.selected, 0);
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::ResumeSession(path))
            if path.as_path() == Path::new("/tmp/gamma.jsonl")
    ));
}

#[test]
fn resume_picker_click_disarms_pending_delete() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: (resume_entries()).to_vec(),
    }));
    assert!(v.handle_crossterm(key_code(KeyCode::Delete)).is_none());
    v.draw().expect("draw picker");
    assert!(buffer_has(&v, "Delete this session?"));
    assert!(v
        .overlays
        .resume
        .as_ref()
        .is_some_and(|state| state.pending_delete));
    let leaf_hits: Vec<_> = v
        .geometry
        .modal_row_hits
        .iter()
        .filter(|(_, _, group)| group.is_none())
        .cloned()
        .collect();
    assert!(
        leaf_hits.len() >= 2,
        "need two leaf hits\n{}",
        v.test_backend()
    );
    let (idx, rect, _) = leaf_hits[1];
    assert!(v.handle_crossterm(mouse_down(rect.x, rect.y)).is_none());
    assert_eq!(v.overlays.modal_list.selected, idx);
    assert!(
        !v.overlays
            .resume
            .as_ref()
            .is_some_and(|state| state.pending_delete),
        "clicking a leaf must disarm pending delete"
    );
    let _ = v.draw();
    assert!(
        !buffer_has(&v, "Delete this session?"),
        "{}",
        v.test_backend()
    );
    assert!(
        v.handle_crossterm(key('y')).is_none(),
        "click must disarm delete so y is not confirm"
    );
    assert!(v.overlays.resume.is_some());
}

#[test]
fn resume_picker_is_flat_mtime_list_without_age_headers() {
    let now = std::time::SystemTime::now();
    let mut today_a = picker_entry("/tmp/t1.jsonl", "Today A", "just now");
    today_a.modified = now;
    let mut today_b = picker_entry("/tmp/t2.jsonl", "Today B", "just now");
    today_b.modified = now;
    let mut older = picker_entry("/tmp/old.jsonl", "Older C", "8d ago");
    older.modified = now - Duration::from_secs(8 * 86400);
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: ([today_a, today_b, older]).to_vec(),
    }));
    let _ = v.draw();
    assert!(!buffer_has(&v, "Today ("), "{}", v.test_backend());
    assert!(!buffer_has(&v, "This week"), "{}", v.test_backend());
    assert!(!buffer_has(&v, "Older ("), "{}", v.test_backend());
    assert!(buffer_has(&v, "Today A"), "{}", v.test_backend());
    assert!(buffer_has(&v, "Older C"), "{}", v.test_backend());
    let first = find_row(&v, "Today A").expect("first leaf");
    let second = find_row(&v, "Today B").expect("second");
    let third = find_row(&v, "Older C").expect("third");
    assert!(first < second && second < third, "mtime order");
}

#[test]
fn resume_modal_uses_caret_column_leaves() {
    let now = std::time::SystemTime::now();
    let mut today = picker_entry("/tmp/t.jsonl", "Today A", "just now");
    today.modified = now;
    let mut older = picker_entry("/tmp/o.jsonl", "Older C", "8d ago");
    older.modified = now - Duration::from_secs(8 * 86400);
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: ([today, older]).to_vec(),
    }));
    let _ = v.draw();
    assert!(
        !popup_has(&v, "◆"),
        "modal leaves must not use ◆\n{}",
        v.test_backend()
    );
    let today_y = find_row(&v, "Today A").expect("today leaf");
    let older_y = find_row(&v, "Older C").expect("older leaf");
    let today_x = popup_col_of(&v, today_y, "Today A");
    let older_x = popup_col_of(&v, older_y, "Older C");
    assert_eq!(
        today_x,
        older_x,
        "titles must share a column\n{}\n{}",
        buffer_row(&v, today_y),
        buffer_row(&v, older_y)
    );
    assert_eq!(
        v.test_backend().buffer()[(today_x.saturating_sub(2), today_y)].symbol(),
        MODAL_CHEVRON,
        "selected leaf caret two cols left of title\n{}",
        buffer_row(&v, today_y)
    );
    assert_eq!(
        v.test_backend().buffer()[(older_x.saturating_sub(2), older_y)].symbol(),
        " ",
        "unselected leaf caret slot is empty\n{}",
        buffer_row(&v, older_y)
    );
    let row = buffer_row(&v, today_y);
    let title = row.find("Today A").expect("title col");
    let time = row.find("just now").expect("time col");
    assert!(
        time > title + "Today A".len(),
        "time must be right-aligned\n{row:?}"
    );
    assert!(
        !buffer_has(&v, "type to filter"),
        "old card footer must not repeat under the modal\n{}",
        v.test_backend()
    );
}

#[test]
fn resume_modal_has_no_foldable_age_headers() {
    let now = std::time::SystemTime::now();
    let mut today = picker_entry("/tmp/t.jsonl", "Today A", "just now");
    today.modified = now;
    let mut older = picker_entry("/tmp/o.jsonl", "Older C", "8d ago");
    older.modified = now - Duration::from_secs(8 * 86400);
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: ([today, older]).to_vec(),
    }));
    let _ = v.draw();
    assert!(
        v.geometry
            .modal_row_hits
            .iter()
            .all(|(_, _, group)| group.is_none()),
        "flat resume has no group-header hits\n{}",
        v.test_backend()
    );
    assert!(buffer_has(&v, "Today A"), "{}", v.test_backend());
    assert!(buffer_has(&v, "Older C"), "{}", v.test_backend());
}

#[test]
fn resume_modal_search_paints_cursor_and_ellipsis() {
    let mut long = picker_entry(
        "/tmp/long.jsonl",
        "You must call the list_dir tool exactly once with path before answering after receiving",
        "1m ago",
    );
    long.modified = std::time::SystemTime::now();
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: ([long]).to_vec(),
    }));
    let _ = v.draw();
    assert!(
        popup_has(&v, "\u{2026}"),
        "long titles truncate with ellipsis\n{}",
        v.test_backend()
    );
    assert!(v.handle_crossterm(key('/')).is_none());
    assert!(v.handle_crossterm(key('a')).is_none());
    let _ = v.draw();
    let y = find_row(&v, "search: a").expect("search row");
    let popup = v.overlays.modal_chrome.popup_area.expect("popup");
    let buf = v.test_backend().buffer();
    assert!(
        (popup.x..popup.right()).any(|x| buf[(x, y)].modifier.contains(Modifier::REVERSED)),
        "search cursor missing\n{}",
        v.test_backend()
    );
}

#[test]
fn resume_modal_slash_moves_terminal_cursor_to_search_bar() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: (resume_entries()).to_vec(),
    }));
    let _ = v.draw();
    assert!(v.handle_crossterm(key('/')).is_none());
    let _ = v.draw();
    let y = find_row(&v, "search:").expect("search row");
    let popup = v.overlays.modal_chrome.popup_area.expect("popup");
    let buf = v.test_backend().buffer();
    let cursor_x = (popup.x..popup.right())
        .find(|&x| buf[(x, y)].modifier.contains(Modifier::REVERSED))
        .expect("painted search caret");
    v.test_backend_mut()
        .assert_cursor_position(Position::new(cursor_x, y));
}

#[test]
fn help_modal_plain_leaves_use_caret_slot() {
    let mut v = TuiView::headless_for_test(80, 24);
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Help {
            session_id: "sess-1".into(),
        })),
        OverlayAck::Hosted
    );
    let _ = v.draw();
    assert!(
        !popup_has(&v, "◆"),
        "help leaves must not use ◆\n{}",
        v.test_backend()
    );
    assert!(
        popup_has(&v, "›"),
        "selected help leaf uses ›\n{}",
        v.test_backend()
    );
}

#[test]
fn skills_modal_puts_source_in_right_column() {
    let mut v = TuiView::headless_for_test(80, 24);
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
            items: vec![overlay_item(
                overlay_skill(true, true),
                SkillModalGroup::Project
            )]
        })),
        OverlayAck::Hosted
    );
    let _ = v.draw();
    assert!(
        !popup_has(&v, "◆"),
        "skill leaves must not use ◆\n{}",
        v.test_backend()
    );
    let y = find_row(&v, "review").expect("skill");
    let row = buffer_row(&v, y);
    let name = row.find("review").expect("name");
    let source = row
        .find(".tandrio/skills")
        .or_else(|| row.find("/repo/"))
        .unwrap_or_else(|| panic!("source on the right: {row:?}"));
    assert!(source > name, "source must be a right column\n{row:?}");
}

#[test]
fn mcps_server_row_uses_chevron_until_tools_expand() {
    let mut v = TuiView::headless_for_test(80, 24);
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Mcps {
            servers: vec![McpsOverlayRow {
                name: "docs".into(),
                status: McpServerStatus::Ready,
                tool_count: 1,
                last_error: None,
                tools: vec!["echo".into()],
            }]
        })),
        OverlayAck::Hosted
    );
    let _ = v.draw();
    assert!(
        popup_has(&v, "›"),
        "collapsed tools use ›\n{}",
        v.test_backend()
    );
    assert!(popup_has(&v, "ready"), "{}", v.test_backend());
    assert!(v.handle_crossterm(key_enter()).is_none());
    let _ = v.draw();
    assert!(buffer_has(&v, "echo"), "{}", v.test_backend());
    let y = find_row(&v, "docs").expect("server");
    let row = buffer_row(&v, y);
    assert!(
        row.contains('⌄'),
        "expanded tools use ⌄ on the server row\n{row:?}"
    );
    let echo_y = find_row(&v, "echo").expect("tool");
    let docs_y = find_row(&v, "docs").expect("server");
    let echo_x = popup_col_of(&v, echo_y, "echo");
    let docs_x = popup_col_of(&v, docs_y, "docs");
    assert_eq!(
        echo_x,
        docs_x + 2,
        "tools indent two cols under the title\n{}\n{}",
        buffer_row(&v, docs_y),
        buffer_row(&v, echo_y)
    );
    let echo_row = buffer_row(&v, echo_y);
    assert!(
        !echo_row.contains('›') && !echo_row.contains('⌄') && !echo_row.contains('◆'),
        "{echo_row:?}"
    );
}

#[test]
fn resume_picker_refresh_keeps_query() {
    let mut v = TuiView::headless_for_test(80, 24);
    let entries = resume_entries();
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: (entries).to_vec(),
    }));
    assert!(v.handle_crossterm(key('/')).is_none());
    assert!(v.handle_crossterm(key('a')).is_none());
    assert!(v.handle_crossterm(key(' ')).is_none());
    assert_eq!(v.overlays.modal_list.query, "a ");
    v.overlay(OverlayCommand::Refresh(OverlayRefresh::Resume(
        crate::ui::ResumeOverlayUpdate::Reset {
            generation: 1,
            scanning: false,
            entries: (entries[..2]).to_vec(),
        },
    )));
    assert!(v.overlays.resume.is_some());
    assert_eq!(
        v.overlays.modal_list.query, "a ",
        "Some → Some must keep the typed query"
    );
}

#[test]
fn resume_arrow_right_expands_codex_details_and_left_collapses() {
    let mut entry = picker_entry(
        "/tmp/01a03252-4641-7d62-bcf4-efa2700ba4b3.jsonl",
        "weekly report",
        "2h ago",
    );
    entry.id = Some("01a03252-4641-7d62-bcf4-efa2700ba4b3".into());
    entry.created_at = Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_746_192_668));
    entry.modified = SystemTime::UNIX_EPOCH + Duration::from_secs(1_746_193_699);
    entry.git_branch = Some("main".into());
    let mut v = TuiView::headless_for_test(140, 32);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: ([entry]).to_vec(),
    }));
    let _ = v.draw();
    assert!(!buffer_has(&v, "Session:"), "{}", v.test_backend());
    assert!(!buffer_has(&v, "PgUp/PgDn details"));
    assert!(
        buffer_has(&v, "←/→ expand") || buffer_has(&v, "expand"),
        "{}",
        v.test_backend()
    );
    assert!(!buffer_has(&v, "←/→ fold"), "{}", v.test_backend());
    assert!(matches!(
        v.handle_crossterm(key_code(KeyCode::Right)),
        Some(InputEvent::LoadResumePreview(_))
    ));
    let _ = v.draw();
    assert!(buffer_has(&v, "Session:"), "{}", v.test_backend());
    assert!(buffer_has(&v, "Created:"), "{}", v.test_backend());
    assert!(buffer_has(&v, "Updated:"), "{}", v.test_backend());
    assert!(buffer_has(&v, "Directory:"), "{}", v.test_backend());
    assert!(buffer_has(&v, "Branch:"), "{}", v.test_backend());
    assert!(buffer_has(&v, "Conversation:"), "{}", v.test_backend());
    assert!(!buffer_has(&v, "PgUp/PgDn details"));
    assert!(
        buffer_has(&v, "weekly report (01a03252-4641-7d62-bcf4-efa2700ba4b3)"),
        "{}",
        v.test_backend()
    );
    assert!(popup_has(&v, "⌄"), "{}", v.test_backend());
    let session_y = find_row(&v, "Session:").expect("details");
    let title_y = find_row(&v, "weekly report").expect("title");
    assert!(session_y > title_y);
    // 详情无 SELECT_BG：Session 行 bg 不是 SELECT_BG
    let buf = v.test_backend().buffer();
    let x = popup_col_of(&v, session_y, "Session:");
    assert_ne!(buf[(x, session_y)].bg, rgb(SELECT_BG));
    assert!(v.handle_crossterm(key_code(KeyCode::Left)).is_none());
    let _ = v.draw();
    assert!(!buffer_has(&v, "Session:"), "{}", v.test_backend());
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::ResumeSession(_))
    ));
}

#[test]
fn resume_narrow_details_keep_session_id_and_branch_visible() {
    for (width, height) in [(20, 6), (25, 8), (40, 12)] {
        let mut entry = picker_entry("/tmp/narrow-resume.jsonl", "session", "1h ago");
        entry.id = Some("IDMARK".into());
        entry.git_branch = Some("BRANCHMARK".into());
        let mut v = TuiView::headless_for_test(width, height);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            generation: 1,
            scanning: false,
            entries: vec![entry],
        }));
        assert!(matches!(
            v.handle_crossterm(key_code(KeyCode::Right)),
            Some(InputEvent::LoadResumePreview(_))
        ));
        let mut session_seen = false;
        let mut branch_seen = false;
        for _ in 0..80 {
            v.draw().unwrap();
            session_seen |= buffer_has(&v, "IDMARK");
            branch_seen |= buffer_has(&v, "BRANCHMARK");
            assert!(v.handle_crossterm(key_code(KeyCode::PageDown)).is_none());
        }
        assert!(
            session_seen,
            "{width}x{height}: scrolling must reveal the session ID\n{}",
            v.test_backend()
        );
        assert!(
            branch_seen,
            "{width}x{height}: scrolling must reveal the branch value\n{}",
            v.test_backend()
        );
    }
}

#[test]
fn resume_narrow_wrapped_values_remain_complete_and_clickable() {
    let mut entry = picker_entry("/tmp/wrapped-resume.jsonl", "session", "1h ago");
    entry.id = Some("IDMARK-SECOND-THIRD".into());
    entry.git_branch = Some("BRANCHMARK-SECOND-THIRD".into());
    let mut v = TuiView::headless_for_test(20, 6);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: vec![entry],
    }));
    assert!(matches!(
        v.handle_crossterm(key_code(KeyCode::Right)),
        Some(InputEvent::LoadResumePreview(_))
    ));
    let mut text = String::new();
    for _ in 0..80 {
        v.draw().unwrap();
        let old_scroll = v.overlays.modal_list.detail_scroll;
        let hits = v.geometry.modal_row_hits.clone();
        for (idx, rect, group) in hits {
            if group.is_none() {
                let row = buffer_row(&v, rect.y);
                if row.contains('│') || row.contains('└') {
                    text.extend(
                        row.chars().filter(|ch| {
                            !ch.is_whitespace() && !matches!(ch, '│' | '└' | '█' | '░')
                        }),
                    );
                    assert_eq!(idx, 0, "wrapped details belong to the selected session");
                }
            }
        }
        assert!(v.handle_crossterm(key_code(KeyCode::PageDown)).is_none());
        if v.overlays.modal_list.detail_scroll == old_scroll {
            break;
        }
    }
    assert!(
        text.contains("IDMARK-SECOND-THIRD"),
        "all wrapped session ID fragments must be reachable: {text:?}"
    );
    assert!(
        text.contains("BRANCHMARK-SECOND-THIRD"),
        "all wrapped branch fragments must be reachable: {text:?}"
    );
    for _ in 0..80 {
        if let Some(y) = find_row(&v, "BRANCHMARK") {
            let (_, rect, group) = v
                .geometry
                .modal_row_hits
                .iter()
                .find(|(_, rect, _)| rect.y == y)
                .expect("wrapped branch row is clickable");
            assert!(group.is_none(), "details must not toggle a group");
            assert!(v.handle_crossterm(mouse_down(rect.x + 4, y)).is_none());
            assert_eq!(v.overlays.modal_list.selected, 0);
            assert!(v.overlays.resume.as_ref().unwrap().expanded.is_some());
            return;
        }
        assert!(v.handle_crossterm(key_code(KeyCode::PageUp)).is_none());
        v.draw().unwrap();
    }
    panic!("PageUp must return to the wrapped branch value");
}

#[test]
fn resume_details_reveal_complete_long_values_on_each_page() {
    let id = "01234567-89ab-cdef-0123-456789abcdef";
    let branch = "feature/readable-resume-details";
    for width in [40, 80] {
        let mut entry = picker_entry("/tmp/long-resume.jsonl", "session", "1h ago");
        entry.id = Some(id.into());
        entry.git_branch = Some(branch.into());
        let mut v = TuiView::headless_for_test(width, 12);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            generation: 1,
            scanning: false,
            entries: vec![entry],
        }));
        v.handle_crossterm(key_code(KeyCode::Right));
        let mut text = String::new();
        for _ in 0..80 {
            v.draw().unwrap();
            let old_scroll = v.overlays.modal_list.detail_scroll;
            for (_, rect, group) in &v.geometry.modal_row_hits {
                let row = buffer_row(&v, rect.y);
                if group.is_none() && !row.contains('⌄') && !row.contains('›') {
                    text.extend(
                        row.chars().filter(|ch| {
                            !ch.is_whitespace() && !matches!(ch, '│' | '└' | '█' | '░')
                        }),
                    );
                }
            }
            v.handle_crossterm(key_code(KeyCode::PageDown));
            if v.overlays.modal_list.detail_scroll == old_scroll {
                break;
            }
        }
        assert!(
            text.contains(id),
            "{width} columns: complete ID must be reachable: {text:?}"
        );
        assert!(
            text.contains(branch),
            "{width} columns: complete branch must be reachable: {text:?}"
        );
    }
}

#[test]
fn resume_click_maps_through_expanded_detail_height() {
    let first = picker_entry("/tmp/first.jsonl", "First conversation", "1h ago");
    let second = picker_entry("/tmp/second.jsonl", "Second conversation", "2h ago");
    let mut v = TuiView::headless_for_test(100, 36);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: ([first, second]).to_vec(),
    }));
    assert!(matches!(
        v.handle_crossterm(key_code(KeyCode::Right)),
        Some(InputEvent::LoadResumePreview(_))
    ));
    let _ = v.draw();
    assert!(buffer_has(&v, "Session:"), "{}", v.test_backend());
    let first_y = find_row(&v, "First conversation").expect("first");
    let y = find_row(&v, "Second conversation").expect("second title below details");
    assert!(
        y > first_y + 1,
        "details must occupy rows between titles\n{}",
        v.test_backend()
    );
    let x = popup_col_of(&v, y, "Second conversation");
    assert!(v.handle_crossterm(mouse_down(x, y)).is_none());
    assert_eq!(v.overlays.modal_list.selected, 1);
    let _ = v.draw();
    assert!(
        !buffer_has(&v, "Session:"),
        "details follow the selected row\n{}",
        v.test_backend()
    );
}

#[test]
fn resume_detail_hits_use_leaf_index_without_group_id() {
    let entry = picker_entry("/tmp/only.jsonl", "Only conversation", "1h ago");
    let mut v = TuiView::headless_for_test(100, 32);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: ([entry]).to_vec(),
    }));
    assert!(matches!(
        v.handle_crossterm(key_code(KeyCode::Right)),
        Some(InputEvent::LoadResumePreview(_))
    ));
    let _ = v.draw();
    let y = find_row(&v, "Session:").expect("detail");
    let hit = v
        .geometry
        .modal_row_hits
        .iter()
        .find(|(_, rect, _)| rect.y == y)
        .expect("detail hit");
    assert_eq!(hit.0, 0, "{:?}", v.geometry.modal_row_hits);
    assert!(
        hit.2.is_none(),
        "detail click must not toggle_fold: {hit:?}"
    );
}

#[test]
fn resume_filter_does_not_clear_expanded() {
    let entry = picker_entry("/tmp/alpha.jsonl", "alpha session", "1h ago");
    let mut v = TuiView::headless_for_test(100, 32);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: ([entry]).to_vec(),
    }));
    assert!(matches!(
        v.handle_crossterm(key_code(KeyCode::Right)),
        Some(InputEvent::LoadResumePreview(_))
    ));
    let _ = v.draw();
    assert!(buffer_has(&v, "Session:"), "{}", v.test_backend());
    assert!(v.handle_crossterm(key('/')).is_none());
    for ch in "zzz".chars() {
        assert!(v.handle_crossterm(key(ch)).is_none());
    }
    let _ = v.draw();
    assert!(
        buffer_has(&v, "No matching sessions"),
        "{}",
        v.test_backend()
    );
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    let _ = v.draw();
    assert!(v.overlays.resume.is_some());
    assert!(
        buffer_has(&v, "Session:"),
        "clearing the filter must keep expanded\n{}",
        v.test_backend()
    );
}

#[test]
fn resume_picker_refresh_to_empty_displays_empty_state() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: resume_entries().to_vec(),
    }));
    assert!(v.handle_crossterm(key('/')).is_none());
    assert!(v.handle_crossterm(key('z')).is_none());
    v.overlay(OverlayCommand::Refresh(OverlayRefresh::Resume(
        crate::ui::ResumeOverlayUpdate::Reset {
            generation: 1,
            scanning: false,
            entries: Vec::new(),
        },
    )));
    let _ = v.draw();
    assert!(buffer_has(&v, "No other sessions"));
    assert!(v.overlays.modal_chrome.search_bar_rect.is_none());
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(v.overlays.resume.is_none());
}

#[test]
fn resume_refresh_keeps_expanded_if_path_remains() {
    let a = picker_entry("/tmp/a.jsonl", "keep me", "1h ago");
    let b = picker_entry("/tmp/b.jsonl", "other", "2h ago");
    let mut v = TuiView::headless_for_test(100, 32);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: ([a.clone(), b.clone()]).to_vec(),
    }));
    assert!(matches!(
        v.handle_crossterm(key_code(KeyCode::Right)),
        Some(InputEvent::LoadResumePreview(_))
    ));
    let _ = v.draw();
    assert!(buffer_has(&v, "Session:"), "{}", v.test_backend());
    v.overlay(OverlayCommand::Refresh(OverlayRefresh::Resume(
        crate::ui::ResumeOverlayUpdate::Reset {
            generation: 1,
            scanning: false,
            entries: ([a.clone(), b.clone()]).to_vec(),
        },
    )));
    let _ = v.draw();
    assert!(
        buffer_has(&v, "Session:"),
        "Some→Some must keep expanded\n{}",
        v.test_backend()
    );
    v.overlay(OverlayCommand::Refresh(OverlayRefresh::Resume(
        crate::ui::ResumeOverlayUpdate::Reset {
            generation: 1,
            scanning: false,
            entries: ([b]).to_vec(),
        },
    )));
    let _ = v.draw();
    assert!(
        !buffer_has(&v, "Session:"),
        "dropping the expanded path clears it\n{}",
        v.test_backend()
    );
}

#[test]
fn resume_expanded_missing_preview_keeps_conversation_header() {
    let entry = picker_entry("/tmp/missing-preview.jsonl", "empty-ish", "just now");
    let mut v = TuiView::headless_for_test(80, 28);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: ([entry]).to_vec(),
    }));
    let Some(InputEvent::LoadResumePreview(req)) = v.handle_crossterm(key_code(KeyCode::Right))
    else {
        panic!("Right must request transcript preview");
    };
    let _ = v.draw();
    assert!(buffer_has(&v, "Conversation:"), "{}", v.test_backend());
    assert!(
        buffer_has(&v, "Loading transcript preview…"),
        "{}",
        v.test_backend()
    );
    v.overlay(OverlayCommand::Refresh(OverlayRefresh::Resume(
        crate::ui::ResumeOverlayUpdate::Preview {
            request: req,
            result: Err("missing".into()),
        },
    )));
    let _ = v.draw();
    assert!(buffer_has(&v, "Conversation:"), "{}", v.test_backend());
    assert!(
        buffer_has(&v, "Could not load transcript preview"),
        "{}",
        v.test_backend()
    );
}

#[test]
fn resume_expand_shows_last_six_source_lines_not_whole_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("long.jsonl");
    let mut body = String::new();
    for i in 1..=20 {
        body.push_str(&format!("prompt-line-{i:02}\n"));
    }
    let mut out = b"{\"schema_version\":2}\n".to_vec();
    out.extend(serde_json::to_vec(&protocol::ConversationItem::system("sys")).unwrap());
    out.push(b'\n');
    out.extend(serde_json::to_vec(&protocol::ConversationItem::user(body)).unwrap());
    out.push(b'\n');
    std::fs::write(&path, out).unwrap();

    let long = picker_entry(path.to_str().unwrap(), "long prompt session", "1h ago");
    let neighbor = picker_entry("/tmp/neighbor.jsonl", "Neighbor session", "2h ago");
    let mut v = TuiView::headless_for_test(80, 28);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: ([long, neighbor]).to_vec(),
    }));
    let Some(InputEvent::LoadResumePreview(req)) = v.handle_crossterm(key_code(KeyCode::Right))
    else {
        panic!("Right must emit preview request");
    };
    let preview = chat::transcript_preview_from_tail(&path).map_err(|e| e.to_string());
    v.overlay(OverlayCommand::Refresh(OverlayRefresh::Resume(
        crate::ui::ResumeOverlayUpdate::Preview {
            request: req,
            result: preview,
        },
    )));
    let _ = v.draw();
    assert!(buffer_has(&v, "Conversation:"), "{}", v.test_backend());
    assert!(buffer_has(&v, "prompt-line-20"), "{}", v.test_backend());
    assert!(buffer_has(&v, "prompt-line-15"), "{}", v.test_backend());
    assert!(
        !buffer_has(&v, "prompt-line-01"),
        "must not dump the whole user prompt\n{}",
        v.test_backend()
    );
    assert!(
        !buffer_has(&v, "prompt-line-14"),
        "seventh oldest source line must be dropped\n{}",
        v.test_backend()
    );
    assert!(
        buffer_has(&v, "Neighbor session"),
        "six source lines must leave the next session visible\n{}",
        v.test_backend()
    );
}

#[test]
fn resume_key_e_types_query_and_does_not_expand() {
    let entry = picker_entry("/tmp/alpha.jsonl", "alpha session", "1h ago");
    let mut v = TuiView::headless_for_test(100, 32);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: ([entry]).to_vec(),
    }));
    assert!(v.handle_crossterm(key('e')).is_none());
    assert_eq!(v.overlays.modal_list.query, "e");
    let _ = v.draw();
    assert!(!buffer_has(&v, "Session:"), "{}", v.test_backend());
    assert!(v.handle_crossterm(key('l')).is_none());
    assert!(v.handle_crossterm(key('h')).is_none());
    assert_eq!(v.overlays.modal_list.query, "elh");
    let _ = v.draw();
    assert!(!buffer_has(&v, "Session:"), "{}", v.test_backend());
}

#[test]
fn mcps_right_expands_tools_and_left_collapses_them() {
    let mut v = TuiView::headless_for_test(80, 36);
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Mcps {
            servers: vec![McpsOverlayRow {
                name: "docs".into(),
                status: McpServerStatus::Ready,
                tool_count: 1,
                last_error: None,
                tools: vec!["echo".into()],
            }]
        })),
        OverlayAck::Hosted
    );
    let _ = v.draw();
    assert!(!buffer_has(&v, "PgUp/PgDn details"));
    assert!(
        !popup_has(&v, "echo"),
        "tools stay hidden until expand\n{}",
        v.test_backend()
    );
    assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
    let _ = v.draw();
    assert!(
        popup_has(&v, "echo"),
        "right arrow must expand the focused server\n{}",
        v.test_backend()
    );
    assert!(!buffer_has(&v, "PgUp/PgDn details"));
    v.handle_crossterm(key_code(KeyCode::Left));
    let _ = v.draw();
    assert!(!popup_has(&v, "echo"));
}

#[test]
fn mcps_details_hint_tracks_expansion_viewport_and_search() {
    for width in [36, 100] {
        let mut v = TuiView::headless_for_test(width, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Mcps {
            servers: vec![McpsOverlayRow {
                name: "docs".into(),
                status: McpServerStatus::Ready,
                tool_count: 40,
                last_error: None,
                tools: (0..40).map(|i| format!("tool-{i}")).collect(),
            }],
        }));
        v.draw().unwrap();
        assert!(!buffer_has(&v, "PgUp/PgDn details"));
        v.handle_crossterm(key_code(KeyCode::Right));
        v.draw().unwrap();
        assert!(buffer_has(&v, "PgUp/PgDn details"), "{}", v.test_backend());
        v.handle_crossterm(key_code(KeyCode::PageDown));
        assert!(v.overlays.modal_list.detail_scroll > 0);

        v.test_backend_mut().resize(width, 80);
        v.handle_crossterm(Event::Resize(width, 80));
        v.draw().unwrap();
        assert!(!buffer_has(&v, "PgUp/PgDn details"));
        assert_eq!(v.overlays.modal_list.detail_scroll, 0);
        v.test_backend_mut().resize(width, 24);
        v.handle_crossterm(Event::Resize(width, 24));
        v.draw().unwrap();
        assert!(buffer_has(&v, "PgUp/PgDn details"));

        v.handle_crossterm(key('/'));
        v.draw().unwrap();
        assert!(!buffer_has(&v, "PgUp/PgDn details"));
        assert!(buffer_has(&v, "↓ results"));
        assert!(!buffer_has(&v, "Enter results"));
        v.handle_crossterm(key_code(KeyCode::Esc));
        v.handle_crossterm(key_code(KeyCode::Left));
        v.draw().unwrap();
        assert!(!buffer_has(&v, "PgUp/PgDn details"));
    }
}

#[test]
fn resume_details_hint_tracks_expansion_viewport_and_search() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("preview.jsonl");
    let body = (0..6)
        .map(|i| format!("line-{i} {}", "preview ".repeat(20)))
        .collect::<Vec<_>>()
        .join("\n");
    let mut out = b"{\"schema_version\":2}\n".to_vec();
    out.extend(serde_json::to_vec(&protocol::ConversationItem::user(body)).unwrap());
    out.push(b'\n');
    std::fs::write(&path, out).unwrap();
    for width in [36, 100] {
        let entry = picker_entry(path.to_str().unwrap(), "session", "1h");
        let mut v = TuiView::headless_for_test(width, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            generation: 1,
            scanning: false,
            entries: vec![entry],
        }));
        v.draw().unwrap();
        assert!(!buffer_has(&v, "PgUp/PgDn details"));
        if let Some(InputEvent::LoadResumePreview(req)) =
            v.handle_crossterm(key_code(KeyCode::Right))
        {
            let preview = chat::transcript_preview_from_tail(&path).map_err(|e| e.to_string());
            v.overlay(OverlayCommand::Refresh(OverlayRefresh::Resume(
                crate::ui::ResumeOverlayUpdate::Preview {
                    request: req,
                    result: preview,
                },
            )));
        }
        v.draw().unwrap();
        assert!(buffer_has(&v, "PgUp/PgDn details"), "{}", v.test_backend());
        v.handle_crossterm(key_code(KeyCode::PageDown));
        assert!(v.overlays.modal_list.detail_scroll > 0);

        v.test_backend_mut().resize(width, 80);
        v.handle_crossterm(Event::Resize(width, 80));
        v.draw().unwrap();
        assert!(!buffer_has(&v, "PgUp/PgDn details"));
        assert_eq!(v.overlays.modal_list.detail_scroll, 0);
        v.test_backend_mut().resize(width, 24);
        v.handle_crossterm(Event::Resize(width, 24));
        v.draw().unwrap();
        assert!(buffer_has(&v, "PgUp/PgDn details"));

        v.handle_crossterm(key('/'));
        v.draw().unwrap();
        assert!(!buffer_has(&v, "PgUp/PgDn details"));
        assert!(buffer_has(&v, "↓ results"));
        assert!(!buffer_has(&v, "Enter results"));
        v.handle_crossterm(key_code(KeyCode::Esc));
        v.handle_crossterm(key_code(KeyCode::Left));
        v.draw().unwrap();
        assert!(!buffer_has(&v, "PgUp/PgDn details"));
    }
}

#[test]
fn mcps_overlay_lists_servers_and_reconnects_selected() {
    let mut v = TuiView::headless_for_test(80, 36);
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Mcps {
            servers: vec![
                McpsOverlayRow {
                    name: "docs".into(),
                    status: McpServerStatus::Ready,
                    tool_count: 2,
                    last_error: None,
                    tools: vec!["echo".into(), "search".into()],
                },
                McpsOverlayRow {
                    name: "broken".into(),
                    status: McpServerStatus::Failed,
                    tool_count: 0,
                    last_error: Some("boom".into()),
                    tools: vec![],
                },
            ]
        })),
        OverlayAck::Hosted
    );
    let _ = v.draw();
    assert!(
        v.geometry.card_layout.is_none(),
        "mcp must not use the 8-row card"
    );
    assert!(buffer_has(&v, "MCP servers"), "{}", v.test_backend());
    assert!(buffer_has(&v, "Ready"), "{}", v.test_backend());
    assert!(buffer_has(&v, "docs"), "{}", v.test_backend());
    assert!(buffer_has(&v, "Needs attention"), "{}", v.test_backend());
    assert!(buffer_has(&v, "broken"), "{}", v.test_backend());
    assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());
    let _ = v.draw();
    assert!(buffer_has(&v, "echo"), "{}", v.test_backend());
    assert!(matches!(
        v.handle_crossterm(key_mod(KeyCode::Char('r'), KeyModifiers::CONTROL)),
        Some(InputEvent::McpsReconnect { ref server }) if server == "docs"
    ));
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    let _ = v.draw();
    assert!(!v.overlay_open(OverlayKind::Mcps));
}

#[test]
fn mcps_overlay_esc_reports_closed() {
    let mut v = TuiView::headless_for_test(80, 24);
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Mcps { servers: vec![] })),
        OverlayAck::Hosted
    );
    assert!(v.overlay_open(OverlayKind::Mcps));
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(!v.overlay_open(OverlayKind::Mcps));
}

#[test]
fn ctrl_c_closes_mcps_overlay() {
    let mut v = TuiView::headless_for_test(80, 24);
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Mcps { servers: vec![] })),
        OverlayAck::Hosted
    );
    assert!(v
        .handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL))
        .is_none());
    assert!(!v.overlay_open(OverlayKind::Mcps));
}

#[test]
fn mcps_tool_rows_are_not_modal_row_hits() {
    let mut v = TuiView::headless_for_test(80, 36);
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Mcps {
            servers: vec![McpsOverlayRow {
                name: "docs".into(),
                status: McpServerStatus::Ready,
                tool_count: 2,
                last_error: None,
                tools: vec!["echo".into(), "search".into()],
            }]
        })),
        OverlayAck::Hosted
    );
    assert!(v.handle_crossterm(key_enter()).is_none());
    let _ = v.draw();
    assert!(buffer_has(&v, "echo"), "{}", v.test_backend());
    assert_eq!(
        v.geometry.modal_row_hits.len(),
        2,
        "tool lines must not be modal_row_hits\n{:?}",
        v.geometry.modal_row_hits
    );
}

#[test]
fn mcps_overlay_expanded_tools_keep_selection_visible() {
    let mut v = TuiView::headless_for_test(80, 24);
    let tools: Vec<String> = (0..8).map(|i| format!("tool-{i}")).collect();
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Mcps {
            servers: vec![
                McpsOverlayRow {
                    name: "alpha-mcp".into(),
                    status: McpServerStatus::Ready,
                    tool_count: tools.len(),
                    last_error: None,
                    tools,
                },
                McpsOverlayRow {
                    name: "omega-mcp".into(),
                    status: McpServerStatus::Ready,
                    tool_count: 1,
                    last_error: None,
                    tools: vec!["omega-tool".into()],
                },
            ]
        })),
        OverlayAck::Hosted
    );
    let _ = v.draw();
    assert!(buffer_has(&v, "alpha-mcp"), "{}", v.test_backend());
    assert!(v.handle_crossterm(key_enter()).is_none());
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    let _ = v.draw();
    assert!(
        buffer_has(&v, "omega-mcp"),
        "second server must stay in the visual window after expanding tools\n{}",
        v.test_backend()
    );
    let y = find_row(&v, "omega-mcp").expect("omega-mcp row");
    let popup = v.overlays.modal_chrome.popup_area.expect("popup");
    assert!(
        y >= popup.y && y < popup.bottom(),
        "omega-mcp y={y} outside popup {popup:?}\n{}",
        v.test_backend()
    );
    assert!(
        v.geometry
            .modal_row_hits
            .iter()
            .any(|(idx, _, _)| *idx == v.overlays.modal_list.selected),
        "selected leaf must be painted\n{:?}",
        v.geometry.modal_row_hits
    );
}

#[test]
fn skills_expanded_description_scrolls_to_the_tail() {
    let mut skill = overlay_skill(true, true);
    skill.description = format!("{} unique-skill-tail.", "detail ".repeat(80));
    let mut v = TuiView::headless_for_test(36, 14);
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
            items: vec![overlay_item(skill, SkillModalGroup::Project)]
        })),
        OverlayAck::Hosted
    );
    assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
    v.draw().unwrap();
    assert!(
        !popup_has(&v, "unique-skill-tail"),
        "the tail starts below the viewport\n{}",
        v.test_backend()
    );
    for _ in 0..40 {
        v.handle_wheel(1);
        v.draw().unwrap();
    }
    assert!(
        popup_has(&v, "unique-skill-tail"),
        "wheel must reach the rest of the description\n{}",
        v.test_backend()
    );
    assert!(v.overlays.modal_list.detail_scroll > 0);
    for _ in 0..40 {
        v.handle_crossterm(key_code(KeyCode::PageUp));
        v.draw().unwrap();
    }
    assert_eq!(v.overlays.modal_list.detail_scroll, 0);
    assert!(popup_has(&v, "review"));
}

#[test]
fn skills_right_expands_the_description() {
    let mut skill = overlay_skill(true, true);
    skill.source = "/s".into();
    skill.description = format!(
        "Review the diff. {} unique-skill-tail.",
        "detail ".repeat(12)
    );
    let mut v = TuiView::headless_for_test(80, 30);
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
            items: vec![overlay_item(skill, SkillModalGroup::Project)]
        })),
        OverlayAck::Hosted
    );
    let _ = v.draw();
    assert!(
        !popup_has(&v, "unique-skill-tail"),
        "collapsed skill keeps the description tail hidden\n{}",
        v.test_backend()
    );
    let collapsed_y = find_row(&v, "review").expect("skill title");
    assert!(
        buffer_row(&v, collapsed_y).contains("Review the diff"),
        "collapsed title keeps the description preview\n{}",
        buffer_row(&v, collapsed_y)
    );
    assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
    let _ = v.draw();
    assert!(
        popup_has(&v, "unique-skill-tail"),
        "right arrow must expand the focused skill\n{}",
        v.test_backend()
    );
    let expanded_y = find_row(&v, "review").expect("skill title");
    let expanded = buffer_row(&v, expanded_y);
    assert!(
        !expanded.contains("Review"),
        "expanded title drops the description preview\n{expanded:?}"
    );
    assert!(
        expanded.contains("/s"),
        "expanded title keeps the source\n{expanded:?}"
    );
    let body_y = find_row(&v, "Review the diff").expect("description body");
    assert!(
        body_y > expanded_y,
        "description is only under the title\n{}",
        v.test_backend()
    );
    v.handle_crossterm(key_code(KeyCode::Left));
    let _ = v.draw();
    assert!(!popup_has(&v, "unique-skill-tail"));
    assert!(
        buffer_row(&v, find_row(&v, "review").expect("skill title")).contains("Review the diff"),
        "collapsing restores the description preview\n{}",
        v.test_backend()
    );
}

#[test]
fn skills_modal_hides_eligibility_and_marks_disabled() {
    let mut enabled = overlay_skill(true, true);
    enabled.name = "codebase-memory".into();
    let mut disabled = overlay_skill(true, true);
    disabled.name = "catchup".into();
    disabled.enabled = false;
    let mut v = TuiView::headless_for_test(80, 26);
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
            items: vec![
                overlay_item(enabled, SkillModalGroup::User),
                overlay_item(disabled, SkillModalGroup::User),
            ]
        })),
        OverlayAck::Hosted
    );
    let _ = v.draw();
    assert!(buffer_has(&v, "codebase-memory"), "{}", v.test_backend());
    assert!(!buffer_has(&v, "user/model"), "{}", v.test_backend());
    assert!(!buffer_has(&v, "enabled"), "{}", v.test_backend());
    assert!(buffer_has(&v, "[disabled]"), "{}", v.test_backend());
    assert!(buffer_has(&v, "catchup"), "{}", v.test_backend());
}

#[test]
fn skills_modal_groups_search_and_space_not_in_query() {
    let mut v = TuiView::headless_for_test(80, 26);
    let mut user = overlay_skill(true, true);
    user.name = "presentations".into();
    user.source = "/Users/me/.agents/skills".into();
    user.description = "slides".into();
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
            items: vec![
                overlay_item(overlay_skill(true, true), SkillModalGroup::Project),
                overlay_item(user, SkillModalGroup::User),
            ]
        })),
        OverlayAck::Hosted
    );
    let _ = v.draw();
    assert!(v.geometry.card_layout.is_none());
    assert!(buffer_has(&v, "Project"), "{}", v.test_backend());
    assert!(buffer_has(&v, "User"), "{}", v.test_backend());
    assert!(buffer_has(&v, "Type to search"), "{}", v.test_backend());
    assert!(v.handle_crossterm(key('/')).is_none());
    assert!(v.handle_crossterm(key('z')).is_none());
    let _ = v.draw();
    assert!(buffer_has(&v, "search: z"), "{}", v.test_backend());
    assert!(buffer_has(&v, "No matches"), "{}", v.test_backend());
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(v.overlay_open(OverlayKind::Skills));
    assert!(v.handle_crossterm(key(' ')).is_some());
    assert!(v.overlays.skills.as_ref().is_some());
    assert!(v.overlays.modal_list.query.is_empty());
}

#[test]
fn skills_space_types_into_focused_search_instead_of_toggling() {
    let mut v = TuiView::headless_for_test(80, 26);
    let mut skill = overlay_skill(true, true);
    skill.name = "codebase-memory".into();
    skill.description = "graph".into();
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
            items: vec![overlay_item(skill, SkillModalGroup::User)]
        })),
        OverlayAck::Hosted
    );
    assert!(v.handle_crossterm(key('/')).is_none());
    for ch in "code".chars() {
        assert!(v.handle_crossterm(key(ch)).is_none());
    }
    assert_eq!(v.overlays.modal_list.query, "code");
    assert!(v.overlays.modal_list.search_active);
    let _ = v.draw();
    let skill_y = find_row(&v, "codebase-memory").expect("skill row");
    let buf = v.test_backend().buffer();
    assert!(
        (0..buf.area().width).all(|x| buf[(x, skill_y)].bg != rgb(SELECT_BG)),
        "focused search must not keep the list selected\n{}",
        v.test_backend()
    );
    assert!(
        v.handle_crossterm(key(' ')).is_none(),
        "space in the search box must not toggle the skill"
    );
    assert_eq!(v.overlays.modal_list.query, "code ");
    assert!(v.handle_crossterm(key_code(KeyCode::Backspace)).is_none());
    assert_eq!(v.overlays.modal_list.query, "code");
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert!(!v.overlays.modal_list.search_active);
    assert!(matches!(
        v.handle_crossterm(key(' ')),
        Some(InputEvent::SkillsToggle { ref name }) if name == "codebase-memory"
    ));
    assert_eq!(v.overlays.modal_list.query, "code");
}

#[test]
fn skills_up_from_first_row_focuses_search_and_down_returns_to_list() {
    let mut v = TuiView::headless_for_test(80, 26);
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
            items: vec![overlay_item(
                overlay_skill(true, true),
                SkillModalGroup::User
            )]
        })),
        OverlayAck::Hosted
    );
    let _ = v.draw();
    assert!(!v.overlays.modal_list.search_active);
    while !v.overlays.modal_list.search_active {
        let prev = v.overlays.modal_list.selected;
        assert!(v.handle_crossterm(key_code(KeyCode::Up)).is_none());
        if v.overlays.modal_list.search_active {
            break;
        }
        assert!(
            v.overlays.modal_list.selected < prev,
            "up must move toward the first row or focus search"
        );
    }
    let _ = v.draw();
    assert!(buffer_has(&v, "search:"), "{}", v.test_backend());
    let skill_y = find_row(&v, "review").expect("skill");
    let buf = v.test_backend().buffer();
    assert!(
        (0..buf.area().width).all(|x| buf[(x, skill_y)].bg != rgb(SELECT_BG)),
        "search focus hides list selection\n{}",
        v.test_backend()
    );
    assert!(v.handle_crossterm(key(' ')).is_none());
    assert_eq!(v.overlays.modal_list.query, " ");
    assert!(v.handle_crossterm(key_code(KeyCode::Backspace)).is_none());
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert!(!v.overlays.modal_list.search_active);
    assert!(matches!(
        v.handle_crossterm(key(' ')),
        Some(InputEvent::SkillsToggle { ref name }) if name == "review"
    ));
}

#[test]
fn skills_click_search_bar_focuses_search() {
    let mut v = TuiView::headless_for_test(80, 26);
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
            items: vec![overlay_item(
                overlay_skill(true, true),
                SkillModalGroup::User
            )]
        })),
        OverlayAck::Hosted
    );
    let _ = v.draw();
    let search = v.overlays.modal_chrome.search_bar_rect.expect("search hit");
    assert!(v
        .handle_crossterm(mouse_down(search.x.saturating_add(2), search.y))
        .is_none());
    assert!(v.overlays.modal_list.search_active);
    let _ = v.draw();
    assert!(buffer_has(&v, "search:"), "{}", v.test_backend());
    assert!(v.handle_crossterm(key(' ')).is_none());
    assert_eq!(v.overlays.modal_list.query, " ");
}

#[test]
fn resume_help_mcps_up_and_click_focus_search() {
    let mut resume = TuiView::headless_for_test(80, 24);
    resume.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: (resume_entries()).to_vec(),
    }));
    let _ = resume.draw();
    assert!(resume.handle_crossterm(key_code(KeyCode::Up)).is_none());
    assert!(resume.overlays.modal_list.search_active);
    let search = resume
        .overlays
        .modal_chrome
        .search_bar_rect
        .expect("resume search");
    resume.overlays.modal_list.search_active = false;
    let _ = resume.draw();
    assert!(resume
        .handle_crossterm(mouse_down(search.x.saturating_add(2), search.y))
        .is_none());
    assert!(resume.overlays.modal_list.search_active);
    assert!(resume.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert!(!resume.overlays.modal_list.search_active);

    let mut help = TuiView::headless_for_test(80, 26);
    assert_eq!(
        help.overlay(OverlayCommand::Open(OverlayOpen::Help {
            session_id: "sess-1".into(),
        })),
        OverlayAck::Hosted
    );
    let _ = help.draw();
    while !help.overlays.modal_list.search_active {
        let prev = help.overlays.modal_list.selected;
        assert!(help.handle_crossterm(key_code(KeyCode::Up)).is_none());
        if help.overlays.modal_list.search_active {
            break;
        }
        assert!(help.overlays.modal_list.selected < prev);
    }
    let search = help
        .overlays
        .modal_chrome
        .search_bar_rect
        .expect("help search");
    help.overlays.modal_list.search_active = false;
    let _ = help.draw();
    assert!(help
        .handle_crossterm(mouse_down(search.x.saturating_add(2), search.y))
        .is_none());
    assert!(help.overlays.modal_list.search_active);

    let mut mcps = TuiView::headless_for_test(80, 36);
    assert_eq!(
        mcps.overlay(OverlayCommand::Open(OverlayOpen::Mcps {
            servers: vec![McpsOverlayRow {
                name: "docs".into(),
                status: McpServerStatus::Ready,
                tool_count: 0,
                last_error: None,
                tools: vec![],
            }]
        })),
        OverlayAck::Hosted
    );
    let _ = mcps.draw();
    while !mcps.overlays.modal_list.search_active {
        let prev = mcps.overlays.modal_list.selected;
        assert!(mcps.handle_crossterm(key_code(KeyCode::Up)).is_none());
        if mcps.overlays.modal_list.search_active {
            break;
        }
        assert!(mcps.overlays.modal_list.selected < prev);
    }
    assert!(mcps.handle_crossterm(key(' ')).is_none());
    assert_eq!(mcps.overlays.modal_list.query, " ");
    let search = mcps
        .overlays
        .modal_chrome
        .search_bar_rect
        .expect("mcps search");
    mcps.overlays.modal_list.search_active = false;
    let _ = mcps.draw();
    assert!(mcps
        .handle_crossterm(mouse_down(search.x.saturating_add(2), search.y))
        .is_none());
    assert!(mcps.overlays.modal_list.search_active);
}

#[test]
fn skills_modal_slash_activates_search_without_literal_slash() {
    let mut v = TuiView::headless_for_test(80, 24);
    let mut skill = overlay_skill(true, true);
    skill.name = "code-review".into();
    skill.description = "Review the current code.".into();
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
            items: vec![overlay_item(skill, SkillModalGroup::Project)]
        })),
        OverlayAck::Hosted
    );
    assert!(v.handle_crossterm(key('/')).is_none());
    assert!(
        v.overlays.modal_list.query.is_empty(),
        "`/` advertised by the search hint must not enter the query"
    );
    let _ = v.draw();
    assert!(
        buffer_has(&v, "search:"),
        "slash must switch the hint into the search field\n{}",
        v.test_backend()
    );
    assert!(
        !buffer_has(&v, "Type to search"),
        "focused search must not keep the placeholder\n{}",
        v.test_backend()
    );
    assert!(
        !buffer_has(&v, "/ to search"),
        "focused search must not show old slash placeholder\n{}",
        v.test_backend()
    );
    let y = find_row(&v, "search:").expect("search row");
    let popup = v.overlays.modal_chrome.popup_area.expect("popup");
    let buf = v.test_backend().buffer();
    assert!(
        (popup.x..popup.right()).any(|x| buf[(x, y)].modifier.contains(Modifier::REVERSED)),
        "slash must put the cursor in the search bar\n{}",
        v.test_backend()
    );
    for ch in "code".chars() {
        assert!(v.handle_crossterm(key(ch)).is_none());
    }
    assert_eq!(v.overlays.modal_list.query, "code");
    let _ = v.draw();
    assert!(buffer_has(&v, "search: code"), "{}", v.test_backend());
    assert!(buffer_has(&v, "code-review"), "{}", v.test_backend());
    assert!(
        !buffer_has(&v, "No matches"),
        "substring `code` must hit code-review\n{}",
        v.test_backend()
    );
}

#[test]
fn skills_modal_esc_after_slash_unfocuses_search_without_closing() {
    let mut v = TuiView::headless_for_test(80, 24);
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
            items: vec![overlay_item(
                overlay_skill(true, true),
                SkillModalGroup::Project
            )]
        })),
        OverlayAck::Hosted
    );
    assert!(v.handle_crossterm(key('/')).is_none());
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(v.overlay_open(OverlayKind::Skills));
    let _ = v.draw();
    assert!(
        buffer_has(&v, "Type to search"),
        "esc after slash should restore the placeholder\n{}",
        v.test_backend()
    );
}

#[test]
fn skills_overlay_enter_does_not_invoke_and_space_toggles() {
    let mut v = TuiView::headless_for_test(80, 24);
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
            items: vec![SkillsOverlayItem::Skill {
                skill: overlay_skill(true, true),
                group: SkillModalGroup::Project,
            }]
        })),
        OverlayAck::Hosted
    );
    assert!(matches!(
        v.handle_crossterm(key(' ')),
        Some(InputEvent::SkillsToggle { ref name }) if name == "review"
    ));
    assert!(v.overlay_open(OverlayKind::Skills));
    assert!(
        v.handle_crossterm(key_enter()).is_none(),
        "Enter on a skill must not run it"
    );
    assert!(v.overlay_open(OverlayKind::Skills));
    let _ = v.draw();
    assert!(
        !buffer_has(&v, "Enter run"),
        "skills footer must not offer Enter to run\n{}",
        v.test_backend()
    );
    assert!(buffer_has(&v, "space toggle"), "{}", v.test_backend());
}

#[test]
fn skills_overlay_enter_on_disabled_skill_keeps_overlay_open() {
    let mut v = TuiView::headless_for_test(80, 24);
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
            items: vec![SkillsOverlayItem::Skill {
                skill: overlay_skill(false, true),
                group: SkillModalGroup::Project,
            }]
        })),
        OverlayAck::Hosted
    );
    assert!(
        v.handle_crossterm(key_enter()).is_none(),
        "Enter on a disabled skill must not run it"
    );
    assert!(v.overlay_open(OverlayKind::Skills));
}

#[test]
fn skills_expanded_diagnostic_drops_the_message_preview() {
    let mut v = TuiView::headless_for_test(100, 40);
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
            items: vec![SkillsOverlayItem::Diagnostic(SkillDiagnostic {
                path: PathBuf::from("/repo/.tandrio/skills/bad/SKILL.md"),
                kind: skills::SkillDiagnosticKind::InvalidName,
                message: "ZZMSG name has a space".into(),
            })]
        })),
        OverlayAck::Hosted
    );
    let _ = v.draw();
    let collapsed_y = find_row(&v, "invalid name").expect("diagnostic title");
    let collapsed = buffer_row(&v, collapsed_y);
    assert!(
        collapsed.contains("ZZMSG"),
        "collapsed title keeps the message preview\n{collapsed:?}"
    );
    assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
    let _ = v.draw();
    let expanded_y = find_row(&v, "invalid name").expect("diagnostic title");
    let expanded = buffer_row(&v, expanded_y);
    assert!(
        !expanded.contains("ZZMSG"),
        "expanded title drops the message preview\n{expanded:?}"
    );
    assert!(
        expanded.contains("invalid name"),
        "expanded title keeps the kind\n{expanded:?}"
    );
    assert!(
        expanded.contains("SKILL.md") || expanded.contains("bad"),
        "expanded title keeps the path\n{expanded:?}"
    );
    let body_y = find_row(&v, "ZZMSG").expect("message body");
    assert!(
        body_y > expanded_y,
        "message is only under the title\n{}",
        v.test_backend()
    );
    v.handle_crossterm(key_code(KeyCode::Left));
    let _ = v.draw();
    assert!(
        buffer_row(&v, find_row(&v, "invalid name").expect("diagnostic title")).contains("ZZMSG"),
        "collapsing restores the message preview\n{}",
        v.test_backend()
    );
}

#[test]
fn skills_overlay_enter_on_diagnostic_and_empty_is_noop() {
    let mut v = TuiView::headless_for_test(80, 24);
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
            items: vec![SkillsOverlayItem::Diagnostic(SkillDiagnostic {
                path: PathBuf::from("/repo/.tandrio/skills/bad/SKILL.md"),
                kind: skills::SkillDiagnosticKind::InvalidName,
                message: "invalid skill name".into(),
            })]
        })),
        OverlayAck::Hosted
    );
    assert!(v.handle_crossterm(key_enter()).is_none());
    assert!(v.overlay_open(OverlayKind::Skills));

    assert_eq!(
        v.overlay(OverlayCommand::Refresh(OverlayRefresh::Skills {
            items: vec![]
        })),
        OverlayAck::Hosted
    );
    assert!(v.handle_crossterm(key_enter()).is_none());
    assert!(v.overlay_open(OverlayKind::Skills));
}

#[test]
fn skills_overlay_esc_reports_closed() {
    let mut v = TuiView::headless_for_test(80, 24);
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Skills { items: vec![] })),
        OverlayAck::Hosted
    );
    assert!(v.overlay_open(OverlayKind::Skills));
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(!v.overlay_open(OverlayKind::Skills));
}

#[test]
fn ctrl_c_closes_skills_overlay() {
    let mut v = TuiView::headless_for_test(80, 24);
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Skills { items: vec![] })),
        OverlayAck::Hosted
    );
    assert!(v
        .handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL))
        .is_none());
    assert!(!v.overlay_open(OverlayKind::Skills));
}

#[test]
fn empty_mcps_overlay_swallows_space_and_paste_without_starting_hidden_search() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Mcps { servers: vec![] }));
    let _ = v.draw();
    assert!(
        buffer_has(&v, "No MCP servers configured"),
        "{}",
        v.test_backend()
    );
    assert!(buffer_has(&v, "Add MCP server"), "{}", v.test_backend());
    assert!(v.handle_crossterm(key(' ')).is_none());
    assert!(v.handle_crossterm(Event::Paste("docs".into())).is_none());
    let _ = v.draw();
    assert!(!v.overlays.modal_list.search_active);
    v.handle_crossterm(key_code(KeyCode::Esc));
    assert!(!v.overlay_open(OverlayKind::Mcps));
}

#[test]
fn rewind_confirm_card_uses_preview_and_defaults_to_cancel() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::RewindConfirm {
        target: 2,
        preview: "latest turn".into(),
    }));
    let _ = v.draw();
    assert!(buffer_has(&v, "Rewind conversation to"));
    assert!(buffer_has(&v, "latest turn"));
    assert!(buffer_has(&v, "(○) Rewind"));
    assert!(buffer_has(&v, "(●) Cancel"));
    assert!(!buffer_has(&v, "1. Yes"));
    assert!(!buffer_has(&v, "2. No"));
    assert!(!buffer_has(&v, "confirm rewind?"));
    assert!(!buffer_has(&v, "rewind will discard"));
    assert!(matches!(
        v.handle_crossterm(key('y')),
        Some(InputEvent::RewindConfirm { target: 2 })
    ));
    v.overlay(OverlayCommand::Open(OverlayOpen::RewindConfirm {
        target: 2,
        preview: "latest turn".into(),
    }));
    assert!(v.handle_crossterm(key('a')).is_none());
    v.draw().unwrap();
    assert!(v.handle_crossterm(key_code(KeyCode::Up)).is_none());
    v.draw().unwrap();
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::RewindConfirm { target: 2 })
    ));
    assert!(v.overlays.rewind.is_none());
}

#[test]
fn esc_without_overlay_keeps_input_focus_and_accepts_text() {
    let mut v = TuiView::headless_for_test(80, 24);

    v.handle_crossterm(key_code(KeyCode::Esc));
    v.handle_crossterm(key('x'));

    assert_eq!(v.focus, Focus::Input);
    assert_eq!(v.input.buffer(), "x");
}

#[test]
fn tab_without_overlay_enters_scrollback_preserving_draft() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.apply_event(&SessionEvent::ReasoningDelta {
        text: "think".into(),
    });
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "c1".into(),
        name: "bash".into(),
        summary: "ls".into(),
        display: None,
    });
    let _ = v.draw();
    let ids = v.transcript.interactive_ids();
    v.handle_crossterm(Event::Paste("hello".into()));
    v.handle_crossterm(key_code(KeyCode::Left));
    let cursor = v.input.cursor();

    v.handle_crossterm(key_code(KeyCode::Tab));

    assert_eq!(v.focus, Focus::Scrollback);
    assert_eq!(
        v.selection,
        Some(InteractionTarget::Member(ids[1])),
        "lowest interactive in viewport"
    );
    assert_eq!(v.input.buffer(), "hello");
    assert_eq!(v.input.cursor(), cursor);
}

#[test]
fn rewind_picker_defaults_to_latest_and_enter_opens_confirm() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::RewindPicker {
        points: vec![
            RewindPick {
                prompt_index: 1,
                preview: "first turn".into(),
            },
            RewindPick {
                prompt_index: 2,
                preview: "latest turn".into(),
            },
        ],
    }));
    let _ = v.draw();
    assert!(buffer_has(&v, "Rewind to which turn?"));
    assert!(buffer_has(&v, "first turn"));
    assert!(buffer_has(&v, "latest turn"));
    assert!(
        !(0..v.test_backend().buffer().area().height).any(|y| {
            let row = buffer_row(&v, y);
            row.contains("(●)") || row.contains("(○)")
        }),
        "rewind targets should not use radio markers\n{}",
        v.test_backend()
    );
    let latest_y = find_row(&v, "latest turn").expect("latest rewind target");
    assert_eq!(
        v.test_backend().buffer()[(content_x(&v).saturating_add(2), latest_y)].bg,
        rgb(super::super::super::SLASH_SEL),
        "latest turn should still be selected by background"
    );
    assert!(v.handle_crossterm(key('y')).is_none());
    assert!(v.handle_crossterm(key_enter()).is_none());
    let queued = Instant::now();
    assert!(v.handle_crossterm(key('y')).is_none());
    let _ = v.draw();
    assert!(buffer_has(&v, "Rewind conversation to"));
    assert!(v.handle_crossterm_at(key('y'), queued).is_none());
    assert!(buffer_has(&v, "latest turn"));
    assert!(matches!(
        v.handle_crossterm(key('y')),
        Some(InputEvent::RewindConfirm { target: 2 })
    ));
}

#[test]
fn rewind_picker_up_then_enter_confirms_earlier_turn() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::RewindPicker {
        points: vec![
            RewindPick {
                prompt_index: 1,
                preview: "first turn".into(),
            },
            RewindPick {
                prompt_index: 2,
                preview: "latest turn".into(),
            },
        ],
    }));
    assert!(v.handle_crossterm(key_code(KeyCode::Up)).is_none());
    assert!(v.handle_crossterm(key_enter()).is_none());
    let _ = v.draw();
    assert!(buffer_has(&v, "first turn"));
    assert!(matches!(
        v.handle_crossterm(key('y')),
        Some(InputEvent::RewindConfirm { target: 1 })
    ));
}

#[test]
fn rewind_picker_esc_cancels_without_confirming() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::RewindPicker {
        points: vec![RewindPick {
            prompt_index: 1,
            preview: "only turn".into(),
        }],
    }));
    assert!(matches!(
        v.handle_crossterm(key_code(KeyCode::Esc)),
        Some(InputEvent::RewindCancel)
    ));
    assert!(v.overlays.rewind.is_none());
}

#[test]
fn rewind_confirmation_and_status_are_both_visible_and_y_only_confirms_rewind() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.begin_turn();
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "c1".into(),
        name: "bash".into(),
        summary: "ls".into(),
        display: None,
    });
    v.apply_event(&SessionEvent::ToolOutputDelta {
        call_id: "c1".into(),
        name: "bash".into(),
        text: "tool-body\n".into(),
    });
    let _ = v.draw();
    v.handle_crossterm(key_code(KeyCode::Tab));
    assert_eq!(v.focus, Focus::Scrollback);
    assert!(v.selection.is_some());
    v.overlay(OverlayCommand::Open(OverlayOpen::RewindConfirm {
        target: 1,
        preview: "latest turn".into(),
    }));
    let now = Instant::now();
    let _ = v.draw_at(now);
    assert!(buffer_has(&v, "Rewind conversation to"));
    assert!(buffer_has(&v, "(○) Rewind"));
    let conf_y = find_row(&v, "Rewind conversation to").expect("confirmation row");
    let status_y = find_row(&v, "Ctrl+C stop").expect("status row beside confirmation");
    assert_ne!(
        conf_y,
        status_y,
        "rewind confirmation and status must both be visible\n{}",
        v.test_backend()
    );
    assert!(matches!(
        v.handle_crossterm(key('y')),
        Some(InputEvent::RewindConfirm { target: 1 })
    ));
    assert!(v.input_is_empty());
    assert!(v.overlays.rewind.is_none());
}

#[test]
fn slash_escape_dismisses_overlay_without_clearing() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.handle_crossterm(key('/'));
    assert!(v.input.overlay_open());
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(!v.input.overlay_open());
    assert_eq!(v.input.buffer(), "/");
    assert!(v.pending_esc.is_none());
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert_eq!(v.input.buffer(), "/");
    assert!(matches!(
        v.pending_esc.as_ref().map(|pending| pending.arm),
        Some(EscArm::Clear)
    ));
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(v.input_is_empty());
}

#[test]
fn empty_prompt_esc_esc_emits_rewind_when_user_exists() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_user("hello");
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(v.pending_esc.is_some());
    let _ = v.draw();
    assert!(
        buffer_has(&v, "press again to rewind"),
        "first Esc on empty input with a conversation must hint rewind: {}",
        v.test_backend()
    );
    assert!(!buffer_has(&v, "press again to clear"));
    assert!(matches!(
        v.handle_crossterm(key_code(KeyCode::Esc)),
        Some(InputEvent::Line(ref s)) if s == "/rewind"
    ));
    assert!(v.input.buffer().is_empty());
    assert_eq!(v.input.history_len(), 0);
}

#[test]
fn empty_session_esc_esc_does_not_rewind() {
    let mut v = TuiView::headless_for_test(80, 24);
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(v.pending_esc.is_none());
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(v.pending_esc.is_none());
}

#[test]
fn system_only_transcript_does_not_rewind() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.system("hello", SystemKind::Info);
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(v.pending_esc.is_none());
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
}

#[test]
fn scrollback_esc_esc_rewinds_when_empty_with_user() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_user("hello");
    let _ = v.draw();
    v.handle_crossterm(key_code(KeyCode::Tab));
    assert_eq!(v.focus, Focus::Scrollback);
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert_eq!(v.focus, Focus::Scrollback);
    assert!(matches!(
        v.handle_crossterm(key_code(KeyCode::Esc)),
        Some(InputEvent::Line(ref s)) if s == "/rewind"
    ));
}

#[test]
fn skills_compact_footer_omits_enter_run() {
    let mut v = TuiView::headless_for_test(40, 12);
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
            items: vec![overlay_item(
                overlay_skill(true, true),
                SkillModalGroup::Project,
            )]
        })),
        OverlayAck::Hosted
    );
    v.draw().unwrap();
    assert!(
        !buffer_has(&v, "Enter run") && !buffer_has(&v, "Enter select"),
        "skills footer must not offer Enter to run\n{}",
        v.test_backend()
    );
    assert!(
        buffer_has(&v, "Esc close") || buffer_has(&v, "Esc"),
        "{}",
        v.test_backend()
    );
}

#[test]
fn toast_is_visible_over_resume_modal() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: (resume_entries()).to_vec(),
    }));
    v.toast(
        "session operation in progress",
        Duration::from_secs(2),
        ToastKind::Info,
    );
    v.draw().unwrap();
    assert!(
        buffer_has(&v, "session operation in progress"),
        "toasts must paint above the resume overlay\n{}",
        v.test_backend()
    );
}

#[test]
fn modal_small_screen_keeps_content_and_exit_visible() {
    for (w, h) in [
        (20, 6),
        (40, 10),
        (40, 11),
        (40, 12),
        (80, 19),
        (80, 22),
        (80, 24),
        (100, 40),
    ] {
        for kind in 0..4 {
            let mut v = TuiView::headless_for_test(w, h);
            match kind {
                0 => {
                    v.overlay(OverlayCommand::Open(OverlayOpen::Help {
                        session_id: "audit".into(),
                    }));
                }
                1 => {
                    v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
                        items: vec![overlay_item(
                            overlay_skill(true, true),
                            SkillModalGroup::Project,
                        )],
                    }));
                }
                2 => {
                    v.overlay(OverlayCommand::Open(OverlayOpen::Mcps { servers: vec![] }));
                }
                _ => {
                    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
                        generation: 1,
                        scanning: false,
                        entries: (resume_entries()).to_vec(),
                    }));
                }
            }
            v.draw().unwrap();
            assert_eq!(
                v.overlays.modal_chrome.search_bar_rect.is_some(),
                kind != 2,
                "{kind} {w}x{h}\n{}",
                v.test_backend()
            );
            assert!(
                buffer_has(&v, "Esc"),
                "{kind} {w}x{h}\n{}",
                v.test_backend()
            );
            if kind != 2 {
                assert!(!v.geometry.modal_row_hits.is_empty(), "{kind} {w}x{h}");
            }
            if kind == 0 && h == 24 {
                assert!(v.geometry.modal_row_hits.len() >= 8);
            }
            if let (Some(popup), Some(search)) = (
                v.overlays.modal_chrome.popup_area,
                v.overlays.modal_chrome.search_bar_rect,
            ) {
                for (_, rect, _) in &v.geometry.modal_row_hits {
                    assert!(
                        rect.y >= search.bottom(),
                        "list overlaps search {kind} {w}x{h} search={search:?} row={rect:?}\n{}",
                        v.test_backend()
                    );
                    assert!(
                            rect.bottom() < popup.bottom(),
                            "list overlaps footer/border {kind} {w}x{h} popup={popup:?} row={rect:?}\n{}",
                            v.test_backend()
                        );
                }
            }
            v.handle_crossterm(key_code(KeyCode::Esc));
            assert!(!v.modal_is_open());
        }
    }
}

#[test]
fn invisible_modal_blocks_actions_and_can_be_closed() {
    let mut v = TuiView::headless_for_test(19, 10);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: (resume_entries()).to_vec(),
    }));
    v.draw().unwrap();
    assert!(buffer_has(&v, "Esc"));
    assert!(v.handle_crossterm(key_enter()).is_none());
    v.handle_crossterm(key_code(KeyCode::Esc));
    assert!(v.overlays.resume.is_none());
}

#[test]
fn tiny_modal_swallows_wheel() {
    let mut v = TuiView::headless_for_test(19, 10);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: (resume_entries()).to_vec(),
    }));
    v.draw().unwrap();
    assert_eq!(v.overlays.modal_list.selected, 0);
    v.handle_wheel(1);
    assert_eq!(
        v.overlays.modal_list.selected,
        0,
        "fallback Esc/Resize overlay must ignore wheel\n{}",
        v.test_backend()
    );
}

#[test]
fn long_search_and_rename_follow_edit_position() {
    let mut v = TuiView::headless_for_test(40, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: (resume_entries()).to_vec(),
    }));
    v.handle_crossterm(Event::Paste("中".repeat(100)));
    v.handle_crossterm(key('Z'));
    v.draw().unwrap();
    assert!(buffer_has(&v, "Z"));
    v.overlay(OverlayCommand::Close(OverlayKind::Resume));
    v.overlay(OverlayCommand::Open(OverlayOpen::Rename {
        initial: "中".repeat(100),
    }));
    v.handle_crossterm(key('Z'));
    v.draw().unwrap();
    assert!(buffer_has(&v, "Z"));
    v.handle_crossterm(key_code(KeyCode::Home));
    v.handle_crossterm(key('A'));
    v.draw().unwrap();
    assert!(buffer_has(&v, "A"));
    assert!(!buffer_blob(&v).contains("Z"), "{}", v.test_backend());
    assert!(v.overlays.rename.as_ref().unwrap().buffer.ends_with('Z'));
}

#[test]
fn resume_bottom_expand_clips_details_instead_of_inner_scroll() {
    let entries: Vec<_> = (0..30)
        .map(|i| picker_entry(&format!("/tmp/audit-{i}.jsonl"), &format!("Audit{i}"), "1h"))
        .collect();
    let mut v = TuiView::headless_for_test(80, 16);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: (entries).to_vec(),
    }));
    for _ in 0..40 {
        v.handle_crossterm(key_code(KeyCode::Down));
    }
    v.handle_crossterm(key_code(KeyCode::Right));
    v.draw().unwrap();
    assert_eq!(v.overlays.modal_list.selected, 29);
    assert!(buffer_has(&v, "Audit29"), "{}", v.test_backend());
    assert!(
        buffer_has(&v, "█"),
        "many leaves still have a thumb\n{}",
        v.test_backend()
    );
    let selected = v.overlays.modal_list.selected;
    v.handle_wheel(1);
    v.draw().unwrap();
    assert_eq!(
        v.overlays.modal_list.selected,
        selected,
        "wheel at the last session must not inner-scroll details\n{}",
        v.test_backend()
    );
    v.handle_crossterm(key_code(KeyCode::Left));
    v.draw().unwrap();
    assert!(!buffer_has(&v, "Session:"), "{}", v.test_backend());
    assert!(buffer_has(&v, "Audit29"), "{}", v.test_backend());
}

#[test]
fn narrow_confirm_overlays_keep_y_not_enter() {
    let mut v = TuiView::headless_for_test(20, 24);
    v.set_permission_ask(Some(("bash", "echo hi")));
    v.draw().unwrap();
    assert_narrow_yn_footer(&v, "permission");

    let mut v = TuiView::headless_for_test(20, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Delete));
    v.draw().unwrap();
    assert_narrow_yn_footer(&v, "delete");

    let mut v = TuiView::headless_for_test(20, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::RewindConfirm {
        target: 2,
        preview: "latest turn".into(),
    }));
    v.draw().unwrap();
    assert_narrow_yn_footer(&v, "rewind");
}

#[test]
fn dark_palette_background_covers_screen_modal_and_card() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.draw().unwrap();
    assert_eq!(
        v.test_backend().buffer()[(0, 0)].bg,
        rgb(super::super::super::BACKGROUND)
    );
    v.overlay(OverlayCommand::Open(OverlayOpen::Help {
        session_id: "audit".into(),
    }));
    v.draw().unwrap();
    let popup = v.overlays.modal_chrome.popup_area.unwrap();
    assert_eq!(
        v.test_backend().buffer()[(popup.x + 1, popup.y + 1)].bg,
        rgb(super::super::super::BACKGROUND)
    );
    v.overlay(OverlayCommand::Close(OverlayKind::Help));
    v.overlay(OverlayCommand::Open(OverlayOpen::Rename {
        initial: "name".into(),
    }));
    v.draw().unwrap();
    let card = v.geometry.card_layout.as_ref().unwrap();
    assert_eq!(
        v.test_backend().buffer()[(card.outer.x, card.outer.y)].bg,
        rgb(super::super::super::BACKGROUND)
    );
    v.overlay(OverlayCommand::Close(OverlayKind::Rename));
    v.draw().unwrap();
    let input = v.geometry.input_area;
    assert!(input.width > 0 && input.height > 0);
    assert_eq!(
        v.test_backend().buffer()[(input.x, input.y)].bg,
        rgb(super::super::super::BACKGROUND),
        "input chrome must use the dark background\n{}",
        v.test_backend()
    );
    let footer_y = v.geometry.footer_area.bottom().saturating_sub(1);
    assert_eq!(
        v.test_backend().buffer()[(input.x, footer_y)].bg,
        rgb(super::super::super::BACKGROUND),
        "footer must use the dark background\n{}",
        v.test_backend()
    );
}
#[test]
fn ux_fix_delete_reveals_selected_cancel() {
    let mut v = TuiView::headless_for_test(40, 9);
    v.overlay(OverlayCommand::Open(OverlayOpen::Delete));
    v.draw().unwrap();
    v.handle_crossterm(key_code(KeyCode::Down));
    v.draw().unwrap();
    assert!(buffer_has(&v, "Cancel"));
    assert!(v
        .geometry
        .card_layout
        .as_ref()
        .unwrap()
        .row_hits
        .iter()
        .any(|(i, _)| *i == 1));
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::DeleteCancel)
    ));
}
#[test]
fn ux_fix_resume_details_reach_last_line() {
    let mut e = picker_entry("/tmp/ux-missing.jsonl", "session", "1h");
    e.id = Some("LONGSESSION".repeat(20));
    let mut v = TuiView::headless_for_test(40, 10);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: ([e]).to_vec(),
    }));
    v.handle_crossterm(key_code(KeyCode::Right));
    v.draw().unwrap();
    for _ in 0..100 {
        v.handle_crossterm(key_code(KeyCode::PageDown));
        v.draw().unwrap();
    }
    assert!(v.overlays.modal_list.detail_scroll > 0);
    assert!(buffer_has(&v, "preview"), "{}", v.test_backend());
    assert!(buffer_has(&v, "session"));
    for _ in 0..100 {
        v.handle_wheel(-1);
        v.draw().unwrap();
    }
    assert_eq!(v.overlays.modal_list.detail_scroll, 0);
    v.test_backend_mut().resize(20, 6);
    v.handle_crossterm(Event::Resize(20, 6));
    v.draw().unwrap();
    for _ in 0..100 {
        v.handle_wheel(1);
        v.draw().unwrap();
    }
    assert!(buffer_has(&v, "preview"), "{}", v.test_backend());
}
#[test]
fn ux_fix_rename_moves_and_deletes_whole_graphemes() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Rename {
        initial: "A👩‍💻B".into(),
    }));
    v.handle_crossterm(key_code(KeyCode::Left));
    v.handle_crossterm(key_code(KeyCode::Left));
    assert_eq!(v.overlays.rename.as_ref().unwrap().cursor, 1);
    v.handle_crossterm(key('X'));
    assert_eq!(v.overlays.rename.as_ref().unwrap().buffer, "AX👩‍💻B");
    v.handle_crossterm(key_code(KeyCode::Delete));
    assert_eq!(v.overlays.rename.as_ref().unwrap().buffer, "AXB");
}
#[test]
fn theme_repaints_plain_task_log_and_agent_detail_text() {
    let mut view = TuiView::headless_for_test(100, 30);
    view.overlay(OverlayCommand::Open(OverlayOpen::Agents {
        roles: vec![crate::ui::RoleCatalogItem::from_role(
            &agent::AgentRole {
                name: "reviewer".into(),
                description: "Inspect changes".into(),
                ..agent::AgentRole::default()
            },
            None,
        )],
    }));
    view.draw().unwrap();
    view.handle_crossterm(key_code(KeyCode::Enter));
    for theme in [
        ThemePreference::Paper,
        ThemePreference::NeonPink,
        ThemePreference::KittyPink,
    ] {
        view.set_theme(theme);
        view.draw().unwrap();
        let y = find_row(&view, "Role model").expect("agent details");
        assert_eq!(fg_of_text(&view, y, "Role model"), rgb(theme.colors().fg));
    }
    view.overlay(OverlayCommand::Close(OverlayKind::Agents));
    view.overlay(OverlayCommand::Open(OverlayOpen::Tasks { tasks: vec![] }));
    view.overlays.tasks.as_mut().unwrap().mode = TasksViewMode::LogPage {
        owner_session_id: None,
        task_id: "log".into(),
        error: None,
        page: Some(std::sync::Arc::new(tools::TaskLogPage {
            task_id: "log".into(),
            offset: 0,
            next_offset: 9,
            total_log_bytes: 9,
            total_stream_bytes: 9,
            content: "log-entry".into(),
            eof: true,
            completed: true,
            log_availability: tools::LogAvailability::Available,
            integrity_note: None,
        })),
        scroll: 0,
    };
    for theme in [
        ThemePreference::KittyPink,
        ThemePreference::NeonPink,
        ThemePreference::Paper,
    ] {
        view.set_theme(theme);
        view.draw().unwrap();
        let y = find_row(&view, "log-entry").expect("task log");
        let colors = theme.colors();
        let cell = cell_of_text(&view, y, "log-entry");
        assert_eq!(cell.fg, rgb(colors.fg));
        assert_eq!(cell.bg, rgb(colors.background));
        let y = find_row(&view, "Log status:").unwrap();
        assert_eq!(fg_of_text(&view, y, "Log status:"), rgb(colors.dim));
    }
}

#[test]
fn settings_terminal_theme_resets_bg_and_body_fg() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_user("user-body");
    v.apply_event(&SessionEvent::TextDelta {
        text: "assistant-body".into(),
    });
    v.set_permission_mode(true, false, false);
    v.set_theme(ThemePreference::Terminal);
    v.tick(Instant::now());

    assert_eq!(
        fg_of_text(&v, user_row(&v, "user-body"), "user-body"),
        rgb(FG)
    );
    assert_eq!(
        fg_of_text(&v, assistant_row(&v, "assistant-body"), "assistant-body"),
        Color::Reset
    );
    assert_eq!(
        fg_of_text(
            &v,
            find_row(&v, "always-approve").unwrap(),
            "always-approve"
        ),
        rgb(FAILED)
    );
    let blank = first_blank_cell(&v);
    assert_eq!(v.test_backend().buffer()[blank].bg, Color::Reset);

    v.set_theme(ThemePreference::Oscura);
    v.tick(Instant::now());
    assert_eq!(v.test_backend().buffer()[blank].bg, rgb(BACKGROUND));
    assert_eq!(
        fg_of_text(&v, assistant_row(&v, "assistant-body"), "assistant-body"),
        rgb(FG)
    );
}

#[test]
fn help_modal_closes_on_rail_click_without_selecting_the_background() {
    let mut v = TuiView::headless_for_test(80, 24);
    fill_users(&mut v, 20);
    v.apply_event(&SessionEvent::TodosUpdated {
        items: vec![tools::TodoItem {
            id: "a".into(),
            content: "read registry".into(),
            status: tools::TodoStatus::Pending,
        }],
        prompt_text: String::new(),
        generation: 1,
    });
    v.overlay(OverlayCommand::Open(OverlayOpen::Help {
        session_id: "sess-1".into(),
    }));
    v.draw().unwrap();
    let band = v.geometry.todo_list_area;
    let popup = v.overlays.modal_chrome.popup_area.expect("help chrome");
    assert!(band.height > 0);
    assert!(popup.right() <= v.geometry.rail_area.x);
    let before = (v.focus, v.scroll, v.todo_scroll);
    assert!(v.handle_crossterm(mouse_down(band.x, band.y)).is_none());
    assert!(v.modal_pointer_capture);
    assert!(v.overlays.help.is_none(), "outside click must dismiss Help");
    v.draw().unwrap();
    assert!(v.handle_crossterm(mouse_up(band.x, band.y)).is_none());
    assert_eq!((v.focus, v.scroll, v.todo_scroll), before);
    assert!(v.text_selection.is_none());
}

#[tokio::test]
async fn modal_swallows_clipboard_image_paste() {
    let (mut v, _dir) = view_with_image_store().await;
    v.set_clipboard(FakeImageClipboard::png(tiny_png()));
    v.input.insert_str("keep");
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Help {
            session_id: "s".into(),
        })),
        OverlayAck::Hosted
    );

    assert!(v.handle_crossterm(ctrl_v_key()).is_none());
    tick_until_paste_settled(&mut v).await;

    assert_eq!(v.input.buffer(), "keep");
    assert!(v.input.image_spans().is_empty());
    assert!(v.toast.is_none());
    assert!(v.overlay_open(OverlayKind::Help));
    assert_eq!(v.paste_in_flight, 0);
}

#[test]
fn slash_tasks_opens_grouped_tasks_panel_showing_running_draining_and_terminal() {
    use tools::{LogAvailability, TaskPhase, TaskRecordSnapshot, TerminationReason};

    // 1. Verify /tasks parses cleanly and appears in slash autocomplete
    assert!(matches!(
        parse_input("/tasks"),
        ParsedInput::Slash(SlashCommand::Tasks)
    ));
    assert!(matches!(
        parse_input("/tasks extra"),
        ParsedInput::Slash(SlashCommand::InvalidUsage {
            command: "/tasks",
            usage: "/tasks",
        })
    ));
    assert!(
        crate::tui::slash_commands()
            .iter()
            .any(|e| e.command == "/tasks"),
        "/tasks must appear in slash autocomplete"
    );

    // 2. Open OverlayKind::Tasks with running, draining, and terminal tasks
    let mut v = TuiView::headless_for_test(100, 30);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let t_terminal = TaskRecordSnapshot {
        provenance: None,
        origin: tools::TaskOrigin::Background,
        detached: false,
        id: "task-term-1".into(),
        tool_call_id: None,
        owner_session_id: None,
        owner_agent_path: None,
        command: "cargo check".into(),
        description: Some("Check workspace".into()),
        cwd: None,
        started_at_ms: 1000,
        finished_at_ms: Some(1120),
        phase: TaskPhase::Terminal,
        termination: Some(TerminationReason::Exited(0)),
        cleanup_unconfirmed: false,
        output_drain_incomplete: false,
        log_availability: LogAvailability::Available,
        output_bytes: 512,
        tail_preview: "Finished".into(),
        delivery: None,
        needs_model_delivery: false,
        origin_branch_active: true,
    };
    let t_running = TaskRecordSnapshot {
        provenance: None,
        origin: tools::TaskOrigin::Background,
        detached: false,
        id: "task-run-1".into(),
        tool_call_id: None,
        owner_session_id: None,
        owner_agent_path: None,
        command: "cargo test --all".into(),
        description: Some("Run unit tests".into()),
        cwd: None,
        started_at_ms: now.saturating_sub(5000),
        finished_at_ms: None,
        phase: TaskPhase::Running,
        termination: None,
        cleanup_unconfirmed: false,
        output_drain_incomplete: false,
        log_availability: LogAvailability::Available,
        output_bytes: 1024,
        tail_preview: "running tests...".into(),
        delivery: None,
        needs_model_delivery: false,
        origin_branch_active: true,
    };
    let t_draining = TaskRecordSnapshot {
        provenance: None,
        origin: tools::TaskOrigin::Background,
        detached: false,
        id: "task-drain-1".into(),
        tool_call_id: None,
        owner_session_id: None,
        owner_agent_path: None,
        command: "sleep 10".into(),
        description: None,
        cwd: None,
        started_at_ms: now.saturating_sub(2000),
        finished_at_ms: None,
        phase: TaskPhase::Draining,
        termination: None,
        cleanup_unconfirmed: false,
        output_drain_incomplete: false,
        log_availability: LogAvailability::Incomplete("draining output".into()),
        output_bytes: 64,
        tail_preview: String::new(),
        delivery: None,
        needs_model_delivery: false,
        origin_branch_active: true,
    };

    // Notice we pass them out of order: Terminal, Running, Draining
    let ack = v.overlay(OverlayCommand::Open(OverlayOpen::Tasks {
        tasks: vec![t_terminal, t_running, t_draining],
    }));
    assert_eq!(ack, OverlayAck::Hosted);
    assert!(v.overlay_open(OverlayKind::Tasks));

    v.draw().unwrap();
    let popup = v.overlays.modal_chrome.popup_area.expect("tasks popup");
    assert!(popup.width > 0 && popup.height > 0);

    // Verify grouped order Running -> Draining -> Terminal
    assert!(buffer_has(&v, "Running"));
    assert!(buffer_has(&v, "Draining"));
    assert!(buffer_has(&v, "Terminal"));

    // Verify task IDs, descriptions/commands, elapsed duration, termination status, log availability
    assert!(buffer_has(&v, "task-run-1"));
    assert!(buffer_has(&v, "Run unit tests"));
    assert!(buffer_has(&v, "task-drain-1"));
    assert!(buffer_has(&v, "sleep 10"));
    assert!(buffer_has(&v, "task-term-1"));
    assert!(buffer_has(&v, "Check workspace"));
    assert!(buffer_has(&v, "<1s"));
    assert!(buffer_has(&v, "completed (exit 0)"));
    assert!(buffer_has(&v, "available"));
    assert!(buffer_has(&v, "incomplete"));
    v.overlay(OverlayCommand::Refresh(OverlayRefresh::Tasks {
        tasks: vec![],
    }));
    v.draw().unwrap();
    assert_eq!(v.overlays.modal_chrome.popup_area, Some(popup));
    assert!(buffer_has(&v, "No background tasks"));
    assert!(v.geometry.modal_row_hits.is_empty());
    assert!(!buffer_has(&v, "Enter log"));
}

#[test]
fn tasks_panel_pages_bounded_output_and_kills_through_unified_path() {
    use tools::{LogAvailability, TaskLogPage, TaskPhase, TaskRecordSnapshot, TerminationReason};

    let mut v = TuiView::headless_for_test(100, 30);
    let t_running = TaskRecordSnapshot {
        provenance: None,
        origin: tools::TaskOrigin::Background,
        detached: false,
        id: "task-live-1".into(),
        tool_call_id: None,
        owner_session_id: None,
        owner_agent_path: None,
        command: "cargo watch".into(),
        description: Some("Watcher".into()),
        cwd: None,
        started_at_ms: 1000,
        finished_at_ms: None,
        phase: TaskPhase::Running,
        termination: None,
        cleanup_unconfirmed: false,
        output_drain_incomplete: false,
        log_availability: LogAvailability::Available,
        output_bytes: 128 * 1024,
        tail_preview: "watching...".into(),
        delivery: None,
        needs_model_delivery: false,
        origin_branch_active: true,
    };
    let t_terminal = TaskRecordSnapshot {
        provenance: None,
        origin: tools::TaskOrigin::Background,
        detached: false,
        id: "task-done-2".into(),
        tool_call_id: None,
        owner_session_id: None,
        owner_agent_path: None,
        command: "echo done".into(),
        description: None,
        cwd: None,
        started_at_ms: 500,
        finished_at_ms: Some(600),
        phase: TaskPhase::Terminal,
        termination: Some(TerminationReason::Exited(0)),
        cleanup_unconfirmed: false,
        output_drain_incomplete: false,
        log_availability: LogAvailability::Available,
        output_bytes: 10,
        tail_preview: "done\n".into(),
        delivery: None,
        needs_model_delivery: false,
        origin_branch_active: true,
    };

    v.overlay(OverlayCommand::Open(OverlayOpen::Tasks {
        tasks: vec![t_running.clone(), t_terminal.clone()],
    }));
    assert!(v.overlay_open(OverlayKind::Tasks));

    // 1. Verify j/k and arrow keys navigate cleanly without killing
    assert!(v.handle_crossterm(key('j')).is_none());
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert!(v.handle_crossterm(key('k')).is_none());
    assert!(v.handle_crossterm(key_code(KeyCode::Up)).is_none());
    assert!(v.overlay_open(OverlayKind::Tasks));

    // Selection is on task-live-1; press Enter to view bounded paginated output
    let ev = v.handle_crossterm(key_code(KeyCode::Enter));
    assert_eq!(
        ev,
        Some(InputEvent::TasksSelectPage {
            owner_session_id: None,
            task_id: "task-live-1".into(),
            offset: 0,
        })
    );

    v.draw().unwrap();
    let loading_popup = v.overlays.modal_chrome.popup_area;
    assert!(buffer_has(&v, "Loading log for task task-live-1..."));
    assert!(!buffer_has(&v, "n next") && !buffer_has(&v, "p prev"));
    assert!(buffer_has(&v, "Esc back"));

    for (owner, message) in [
        (Some("other".to_owned()), "stale log"),
        (None, "read failed"),
    ] {
        v.overlay(OverlayCommand::Refresh(OverlayRefresh::TaskLogError {
            owner_session_id: owner,
            task_id: "task-live-1".into(),
            offset: 0,
            message: message.into(),
        }));
        v.draw().unwrap();
        assert!(!buffer_has(&v, "stale log"));
    }
    assert!(buffer_has(&v, "Could not read task log"));
    assert!(buffer_has(&v, "read failed") && buffer_has(&v, "r retry"));
    assert!(!buffer_has(&v, "Loading log"));
    assert_eq!(v.handle_crossterm(key('r')), ev);

    // Provide first 64 KiB page
    let page1 = TaskLogPage {
        task_id: "task-live-1".into(),
        offset: 0,
        next_offset: 65536,
        total_log_bytes: 131072,
        total_stream_bytes: 131072,
        content: "--- PAGE 1 LOG OUTPUT LINE ---".into(),
        eof: false,
        completed: false,
        log_availability: LogAvailability::Available,
        integrity_note: Some("integrity verified".into()),
    };
    v.overlay(OverlayCommand::Refresh(OverlayRefresh::TaskLogPage {
        owner_session_id: None,
        page: page1,
    }));
    v.draw().unwrap();

    assert_eq!(v.overlays.modal_chrome.popup_area, loading_popup);
    assert!(buffer_has(&v, "PAGE 1 LOG OUTPUT LINE"));
    assert!(buffer_has(&v, "n next") && !buffer_has(&v, "p prev"));
    assert!(buffer_has(&v, "integrity verified"));

    // Navigate to next page: press 'n'
    let next_ev = v.handle_crossterm(key('n'));
    assert_eq!(
        next_ev,
        Some(InputEvent::TasksSelectPage {
            owner_session_id: None,
            task_id: "task-live-1".into(),
            offset: 65536,
        })
    );

    // Provide second page (EOF)
    v.overlay(OverlayCommand::Refresh(OverlayRefresh::TaskLogError {
        owner_session_id: None,
        task_id: "task-live-1".into(),
        offset: 65536,
        message: "log unavailable".into(),
    }));
    v.draw().unwrap();
    assert_eq!(v.handle_crossterm(key('r')), next_ev);
    let page2 = TaskLogPage {
        task_id: "task-live-1".into(),
        offset: 65536,
        next_offset: 131072,
        total_log_bytes: 131072,
        total_stream_bytes: 131072,
        content: "--- PAGE 2 TAIL OUTPUT LINE ---".into(),
        eof: true,
        completed: false,
        log_availability: LogAvailability::Available,
        integrity_note: None,
    };
    v.overlay(OverlayCommand::Refresh(OverlayRefresh::TaskLogPage {
        owner_session_id: None,
        page: page2,
    }));
    v.draw().unwrap();
    assert!(buffer_has(&v, "PAGE 2 TAIL OUTPUT LINE"));

    // Navigate back to prev page: press 'p'
    let prev_ev = v.handle_crossterm(key('p'));
    assert_eq!(
        prev_ev,
        Some(InputEvent::TasksSelectPage {
            owner_session_id: None,
            task_id: "task-live-1".into(),
            offset: 0,
        })
    );

    // Stop shortcut: press 'x' (or 's' or Delete) on active task emits TasksKill
    let kill_ev = v.handle_crossterm(key('x'));
    assert_eq!(
        kill_ev,
        Some(InputEvent::TasksKill {
            owner_session_id: None,
            task_id: "task-live-1".into(),
        })
    );

    // Press Esc in detail view returns to list view without closing overlay
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(v.overlay_open(OverlayKind::Tasks));
    v.draw().unwrap();
    assert!(buffer_has(&v, "Running"));

    // Press Esc in list view closes overlay
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(!v.overlay_open(OverlayKind::Tasks));
}

#[test]
fn tui_tasks_overlay_labels_owner_agent_path_and_routes_by_composite_key() {
    use crate::tui::overlays::tasks::TasksViewMode;
    use tools::{LogAvailability, TaskLogPage, TaskPhase, TaskRecordSnapshot};

    let mut v = TuiView::headless_for_test(110, 30);
    let t1 = TaskRecordSnapshot {
        provenance: None,
        origin: tools::TaskOrigin::Background,
        detached: false,
        id: "t1".into(),
        tool_call_id: None,
        owner_session_id: Some("sess-root".into()),
        owner_agent_path: Some("/root".into()),
        command: "cargo test".into(),
        description: Some("Run tests".into()),
        cwd: None,
        started_at_ms: 1000,
        finished_at_ms: None,
        phase: TaskPhase::Running,
        termination: None,
        cleanup_unconfirmed: false,
        output_drain_incomplete: false,
        log_availability: LogAvailability::Available,
        output_bytes: 10,
        tail_preview: String::new(),
        delivery: None,
        needs_model_delivery: false,
        origin_branch_active: true,
    };
    let t2 = TaskRecordSnapshot {
        provenance: None,
        origin: tools::TaskOrigin::Background,
        detached: false,
        id: "t2".into(),
        tool_call_id: None,
        owner_session_id: Some("sess-build".into()),
        owner_agent_path: Some("/root/build".into()),
        command: "cargo test".into(),
        description: Some("Run tests".into()),
        cwd: None,
        started_at_ms: 2000,
        finished_at_ms: None,
        phase: TaskPhase::Running,
        termination: None,
        cleanup_unconfirmed: false,
        output_drain_incomplete: false,
        log_availability: LogAvailability::Available,
        output_bytes: 20,
        tail_preview: String::new(),
        delivery: None,
        needs_model_delivery: false,
        origin_branch_active: true,
    };

    v.overlay(OverlayCommand::Open(OverlayOpen::Tasks {
        tasks: vec![t1.clone(), t2.clone()],
    }));
    v.draw().unwrap();
    assert!(
        buffer_has(&v, "[/root]"),
        "root owner badge missing:\n{}",
        v.test_backend()
    );
    assert!(
        buffer_has(&v, "[/root/build]"),
        "child owner badge missing:\n{}",
        v.test_backend()
    );

    // Move selection to t2 and open its log page
    assert!(v.handle_crossterm(key('j')).is_none());
    let ev = v.handle_crossterm(key_code(KeyCode::Enter));
    assert_eq!(
        ev,
        Some(InputEvent::TasksSelectPage {
            owner_session_id: Some("sess-build".into()),
            task_id: "t2".into(),
            offset: 0,
        })
    );
    match &v.overlays.tasks.as_ref().expect("tasks state").mode {
        TasksViewMode::LogPage {
            owner_session_id,
            task_id,
            ..
        } => {
            assert_eq!(owner_session_id.as_deref(), Some("sess-build"));
            assert_eq!(task_id, "t2");
        }
        other => panic!("expected LogPage, got {other:?}"),
    }

    // Mismatched owner_session_id log page must be ignored
    v.overlay(OverlayCommand::Refresh(OverlayRefresh::TaskLogPage {
        owner_session_id: Some("sess-root".into()),
        page: TaskLogPage {
            task_id: "t2".into(),
            offset: 0,
            next_offset: 10,
            total_log_bytes: 10,
            total_stream_bytes: 10,
            content: "WRONG OWNER LOG".into(),
            eof: true,
            completed: false,
            log_availability: LogAvailability::Available,
            integrity_note: None,
        },
    }));
    if let TasksViewMode::LogPage { page, .. } = &v.overlays.tasks.as_ref().unwrap().mode {
        assert!(page.is_none(), "mismatched owner log page must be ignored");
    }

    // Matching owner_session_id updates the log page
    v.overlay(OverlayCommand::Refresh(OverlayRefresh::TaskLogPage {
        owner_session_id: Some("sess-build".into()),
        page: TaskLogPage {
            task_id: "t2".into(),
            offset: 0,
            next_offset: 16,
            total_log_bytes: 16,
            total_stream_bytes: 16,
            content: "BUILD OWNER LOG".into(),
            eof: true,
            completed: false,
            log_availability: LogAvailability::Available,
            integrity_note: None,
        },
    }));
    v.draw().unwrap();
    assert!(buffer_has(&v, "BUILD OWNER LOG"));

    // Pressing 'x' kills (Some("sess-build"), "t2")
    let kill_ev = v.handle_crossterm(key('x'));
    assert_eq!(
        kill_ev,
        Some(InputEvent::TasksKill {
            owner_session_id: Some("sess-build".into()),
            task_id: "t2".into(),
        })
    );

    // Refreshing tasks with duplicate task IDs across owners preserves composite selection
    let dup_root = TaskRecordSnapshot {
        provenance: None,
        origin: tools::TaskOrigin::Background,
        detached: false,
        id: "shared-id".into(),
        owner_session_id: Some("sess-root".into()),
        owner_agent_path: Some("/root".into()),
        started_at_ms: 500,
        ..t1
    };
    let dup_build = TaskRecordSnapshot {
        provenance: None,
        origin: tools::TaskOrigin::Background,
        detached: false,
        id: "shared-id".into(),
        owner_session_id: Some("sess-build".into()),
        owner_agent_path: Some("/root/build".into()),
        started_at_ms: 1500,
        ..t2
    };
    v.overlay(OverlayCommand::Open(OverlayOpen::Tasks {
        tasks: vec![dup_root.clone(), dup_build.clone()],
    }));
    assert!(v.handle_crossterm(key('j')).is_none());
    v.overlay(OverlayCommand::Refresh(OverlayRefresh::Tasks {
        tasks: vec![dup_root, dup_build],
    }));
    let selected = v
        .overlays
        .tasks
        .as_ref()
        .and_then(|s| s.selected_task())
        .expect("selected task");
    assert_eq!(selected.owner_session_id.as_deref(), Some("sess-build"));
    assert_eq!(selected.id, "shared-id");
}

#[test]
fn tasks_overlay_handles_wheel_scroll_and_blocks_paste_and_selection() {
    let mut v = TuiView::headless_for_test(90, 24);
    for i in 0..40 {
        v.echo_user(&format!("parent-line-{i}"));
    }
    v.draw().unwrap();
    let parent_follow_before = v.follow;
    let parent_scroll_before = v.scroll;

    let mk_task = |id: &str, started_at_ms: u64| tools::TaskRecordSnapshot {
        provenance: None,
        origin: tools::TaskOrigin::Background,
        detached: false,
        id: id.into(),
        tool_call_id: None,
        owner_session_id: Some("sess-root".into()),
        owner_agent_path: Some("/root".into()),
        command: format!("echo {id}"),
        description: Some(format!("task {id}")),
        cwd: None,
        started_at_ms,
        finished_at_ms: None,
        phase: tools::TaskPhase::Running,
        termination: None,
        cleanup_unconfirmed: false,
        output_drain_incomplete: false,
        log_availability: tools::LogAvailability::Available,
        output_bytes: 0,
        tail_preview: String::new(),
        delivery: None,
        needs_model_delivery: false,
        origin_branch_active: false,
    };
    v.overlay(OverlayCommand::Open(OverlayOpen::Tasks {
        tasks: vec![
            mk_task("t1", 10),
            mk_task("t2", 20),
            mk_task("t3", 30),
            mk_task("t4", 40),
        ],
    }));
    v.draw().unwrap();

    // 1. Mouse wheel scrolls /tasks list selection instead of hidden parent transcript.
    let _ = v.handle_crossterm(crossterm::event::Event::Mouse(
        crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::ScrollDown,
            column: 10,
            row: 5,
            modifiers: KeyModifiers::NONE,
        },
    ));
    assert!(v.overlays.tasks.as_ref().unwrap().selected > 0);
    assert_eq!(v.follow, parent_follow_before);
    assert_eq!(v.scroll, parent_scroll_before);

    // 2. Event::Paste is blocked while /tasks is open.
    v.set_input("keep");
    let _ = v.handle_crossterm(crossterm::event::Event::Paste("leaked".into()));
    assert_eq!(v.input_text(), "keep");

    // 3. Left click drag does not begin background text selection while /tasks is open.
    let _ = v.handle_crossterm(crossterm::event::Event::Mouse(
        crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: 5,
            row: 3,
            modifiers: KeyModifiers::NONE,
        },
    ));
    assert!(v.text_selection.is_none());

    // 4. In LogPage mode, wheel scroll adjusts log scroll instead of background transcript.
    let selected_task_id = v
        .overlays
        .tasks
        .as_ref()
        .unwrap()
        .selected_task()
        .unwrap()
        .id
        .clone();
    let _ = v.handle_crossterm(key_code(KeyCode::Enter));
    let long_log = (0..30)
        .map(|i| format!("log line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    v.overlay(OverlayCommand::Refresh(OverlayRefresh::TaskLogPage {
        owner_session_id: Some("sess-root".into()),
        page: tools::TaskLogPage {
            task_id: selected_task_id,
            offset: 0,
            next_offset: long_log.len() as u64,
            total_log_bytes: long_log.len() as u64,
            total_stream_bytes: long_log.len() as u64,
            content: long_log,
            eof: true,
            completed: false,
            log_availability: tools::LogAvailability::Available,
            integrity_note: None,
        },
    }));
    v.draw().unwrap();
    let _ = v.handle_crossterm(crossterm::event::Event::Mouse(
        crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::ScrollDown,
            column: 10,
            row: 5,
            modifiers: KeyModifiers::NONE,
        },
    ));
    match &v.overlays.tasks.as_ref().unwrap().mode {
        TasksViewMode::LogPage { scroll, .. } => assert!(*scroll > 0),
        other => panic!("expected LogPage, got {other:?}"),
    }
    assert!(
        v.overlays.tasks.as_ref().unwrap().render_scroll_state().0 > 0,
        "frame draw must sync log_wrap_width back into tasks overlay state"
    );
    assert_eq!(v.follow, parent_follow_before);
    assert_eq!(v.scroll, parent_scroll_before);
}

#[test]
fn tasks_log_page_scrolls_wrapped_single_long_line_via_synced_wrap_width() {
    let mut v = TuiView::headless_for_test(90, 24);
    let task = tools::TaskRecordSnapshot {
        provenance: None,
        origin: tools::TaskOrigin::Background,
        detached: false,
        id: "t-wrap".into(),
        tool_call_id: None,
        owner_session_id: Some("sess-root".into()),
        owner_agent_path: Some("/root".into()),
        command: "echo long".into(),
        description: Some("long".into()),
        cwd: None,
        started_at_ms: 10,
        finished_at_ms: None,
        phase: tools::TaskPhase::Running,
        termination: None,
        cleanup_unconfirmed: false,
        output_drain_incomplete: false,
        log_availability: tools::LogAvailability::Available,
        output_bytes: 0,
        tail_preview: String::new(),
        delivery: None,
        needs_model_delivery: false,
        origin_branch_active: false,
    };
    v.overlay(OverlayCommand::Open(OverlayOpen::Tasks {
        tasks: vec![task],
    }));
    let _ = v.handle_crossterm(key_code(KeyCode::Enter));
    v.overlay(OverlayCommand::Refresh(OverlayRefresh::TaskLogPage {
        owner_session_id: Some("sess-root".into()),
        page: tools::TaskLogPage {
            task_id: "t-wrap".into(),
            offset: 0,
            next_offset: 600,
            total_log_bytes: 600,
            total_stream_bytes: 600,
            content: "w".repeat(600),
            eof: false,
            completed: false,
            log_availability: tools::LogAvailability::Available,
            integrity_note: None,
        },
    }));
    v.draw().unwrap();
    let (wrap_width, _) = v.overlays.tasks.as_ref().unwrap().render_scroll_state();
    assert!(wrap_width > 0, "draw must sync nonzero log_wrap_width");
    let _ = v.handle_crossterm(crossterm::event::Event::Mouse(
        crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::ScrollDown,
            column: 10,
            row: 5,
            modifiers: KeyModifiers::NONE,
        },
    ));
    match &v.overlays.tasks.as_ref().unwrap().mode {
        TasksViewMode::LogPage { scroll, .. } => {
            assert!(*scroll > 0, "single wrapped line must scroll down");
        }
        other => panic!("expected LogPage, got {other:?}"),
    }
}

#[test]
fn opening_delete_or_rewind_dismisses_tasks_and_prioritizes_key_handling() {
    let mut v = TuiView::headless_for_test(90, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Tasks {
        tasks: Vec::new(),
    }));
    assert!(v.overlay_open(OverlayKind::Tasks));

    v.overlay(OverlayCommand::Open(OverlayOpen::Delete));
    assert!(v.overlay_open(OverlayKind::Delete));
    assert!(
        !v.overlay_open(OverlayKind::Tasks),
        "opening Delete confirmation must dismiss Tasks overlay"
    );

    // Even if Tasks and Delete are simultaneously present, Enter/Esc must route to Delete first.
    v.overlay(OverlayCommand::Open(OverlayOpen::Tasks {
        tasks: Vec::new(),
    }));
    assert!(v.overlay_open(OverlayKind::Tasks));
    assert!(v.overlay_open(OverlayKind::Delete));
    let ev = v.handle_crossterm(key_code(KeyCode::Esc));
    assert_eq!(ev, Some(InputEvent::DeleteCancel));
    assert!(!v.overlay_open(OverlayKind::Delete));
}

#[test]
fn delete_rewind_dismiss_all_modals_enforce_draw_input_and_small_screen_permission_priority() {
    // 1. Opening Delete / Rewind dismisses mcps, skills, resume, and each other.
    let mut v = TuiView::headless_for_test(90, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Mcps {
        servers: Vec::new(),
    }));
    assert!(v.overlay_open(OverlayKind::Mcps));
    v.overlay(OverlayCommand::Open(OverlayOpen::Delete));
    assert!(v.overlay_open(OverlayKind::Delete));
    assert!(!v.overlay_open(OverlayKind::Mcps));

    v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
        items: Vec::new(),
    }));
    assert!(v.overlay_open(OverlayKind::Skills));
    v.overlay(OverlayCommand::Open(OverlayOpen::RewindConfirm {
        target: 1,
        preview: "p1".into(),
    }));
    assert!(v.overlay_open(OverlayKind::Rewind));
    assert!(!v.overlay_open(OverlayKind::Skills));

    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: resume_entries().to_vec(),
    }));
    assert!(v.overlay_open(OverlayKind::Resume));
    v.overlay(OverlayCommand::Open(OverlayOpen::Delete));
    assert!(v.overlay_open(OverlayKind::Delete));
    assert!(!v.overlay_open(OverlayKind::Resume));
    assert!(!v.overlay_open(OverlayKind::Rewind));

    // 2. If a modal (e.g. Mcps) and Delete coexist simultaneously, frame hides modal so Delete card is visible,
    //    Paste & PageUp do not leak into the modal, and LeftDown routes to Delete instead of modal.
    v.overlay(OverlayCommand::Open(OverlayOpen::Mcps {
        servers: Vec::new(),
    }));
    assert!(v.overlay_open(OverlayKind::Mcps) && v.overlay_open(OverlayKind::Delete));
    v.draw().unwrap();
    assert!(buffer_has(&v, "Delete this session permanently?"));
    assert!(!buffer_has(&v, "MCP Servers"));
    assert!(v
        .handle_crossterm(Event::Paste("leak-query".into()))
        .is_none());
    assert!(v.overlays.modal_list.query.is_empty());
    let card = v.geometry.card_layout.as_ref().unwrap().outer;
    let click_ev = v.handle_crossterm(Event::Mouse(crossterm::event::MouseEvent {
        kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
        column: card.x + 1,
        row: card.y + 1,
        modifiers: KeyModifiers::NONE,
    }));
    let _ = v.handle_crossterm(Event::Mouse(crossterm::event::MouseEvent {
        kind: crossterm::event::MouseEventKind::Up(crossterm::event::MouseButton::Left),
        column: card.x + 1,
        row: card.y + 1,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(
        click_ev.is_none(),
        "click on Delete must not close or leak to modal"
    );
    assert!(v.overlay_open(OverlayKind::Delete));

    // 3. On a tiny terminal (< 20 cols) with modal open underneath, permission card still scrolls on wheel.
    let mut small = TuiView::headless_for_test(18, 10);
    small.overlay(OverlayCommand::Open(OverlayOpen::Help {
        session_id: "s".into(),
    }));
    let long_cmd =
        "echo line1 && echo line2 && echo line3 && echo line4 && echo line5 && echo line6";
    small.set_permission_ask(Some(("bash", long_cmd)));
    small.draw().unwrap();
    // First ScrollDown expands the collapsed permission card; second scrolls its body.
    for _ in 0..2 {
        let _ = small.handle_crossterm(Event::Mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::ScrollDown,
            column: 5,
            row: 5,
            modifiers: KeyModifiers::NONE,
        }));
    }
    assert!(
        small.permission.as_ref().unwrap().expanded
            && small.permission.as_ref().unwrap().body_scroll > 0,
        "wheel scroll must expand and scroll permission card on small terminal over open modal"
    );
}

#[test]
fn resume_picker_distinguishes_loading_empty_and_no_matches() {
    use crate::ui::{ResumePage, ResumeScanStatus, ResumeScanUpdate};

    let mut status_labels = Vec::new();
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: true,
        entries: Vec::new(),
    }));
    v.draw().unwrap();
    let original = v.overlays.modal_chrome.popup_area;
    assert!(buffer_has(&v, "Scanning sessions…"), "{}", v.test_backend());
    status_labels.push(
        v.overlays
            .resume
            .as_ref()
            .unwrap()
            .status_label()
            .expect("loading status"),
    );

    v.overlay(OverlayCommand::Refresh(OverlayRefresh::Resume(
        crate::ui::ResumeOverlayUpdate::Scan(ResumeScanUpdate {
            generation: 1,
            status: ResumeScanStatus::Finished { unreadable: 0 },
        }),
    )));
    v.draw().unwrap();
    assert_eq!(v.overlays.modal_chrome.popup_area, original);
    assert!(buffer_has(&v, "No other sessions"), "{}", v.test_backend());
    status_labels.push(
        v.overlays
            .resume
            .as_ref()
            .unwrap()
            .status_label()
            .expect("empty sessions status"),
    );

    assert!(v.handle_crossterm(key_code(KeyCode::Tab)).is_none());
    v.draw().unwrap();
    assert_eq!(v.overlays.modal_chrome.popup_area, original);
    assert_eq!(
        v.overlays.resume.as_ref().unwrap().page,
        ResumePage::Headless
    );
    assert!(
        buffer_has(&v, "No headless sessions"),
        "{}",
        v.test_backend()
    );
    status_labels.push(
        v.overlays
            .resume
            .as_ref()
            .unwrap()
            .status_label()
            .expect("empty headless status"),
    );

    let mut entry = picker_entry(
        "/tmp/17000000-0000-7000-8000-000000000010.jsonl",
        "Alpha session",
        "1m ago",
    );
    entry.id = Some("17000000-0000-7000-8000-000000000010".into());
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 2,
        scanning: false,
        entries: vec![entry],
    }));
    v.draw().unwrap();
    assert_eq!(v.overlays.modal_chrome.popup_area, original);
    assert!(v.handle_crossterm(key('/')).is_none());
    for ch in "zzz".chars() {
        assert!(v.handle_crossterm(key(ch)).is_none());
    }
    v.draw().unwrap();
    assert_eq!(v.overlays.modal_chrome.popup_area, original);
    assert!(
        buffer_has(&v, "No matching sessions"),
        "{}",
        v.test_backend()
    );
    status_labels.push(
        v.overlays
            .resume
            .as_ref()
            .unwrap()
            .status_label()
            .expect("no matching status"),
    );

    assert_eq!(
        status_labels,
        [
            "Scanning sessions…",
            "No other sessions",
            "No headless sessions",
            "No matching sessions"
        ]
    );
}

#[test]
fn resume_tabs_switch_by_tab_and_click_filter_current_page() {
    use crate::ui::ResumePage;

    let mut interactive = picker_entry(
        "/tmp/17000000-0000-7000-8000-000000000001.jsonl",
        "Interactive shared",
        "just now",
    );
    interactive.id = Some("17000000-0000-7000-8000-000000000001".into());
    interactive.creation_source = Some(protocol::SessionCreationSource::Interactive);

    let mut headless = picker_entry(
        "/tmp/17000000-0000-7000-8000-000000000002.jsonl",
        "Headless shared",
        "1m ago",
    );
    headless.id = Some("17000000-0000-7000-8000-000000000002".into());
    headless.creation_source = Some(protocol::SessionCreationSource::Headless);

    let mut legacy = picker_entry(
        "/tmp/17000000-0000-7000-8000-000000000003.jsonl",
        "Legacy session",
        "2m ago",
    );
    legacy.id = Some("17000000-0000-7000-8000-000000000003".into());

    let mut v = TuiView::headless_for_test(90, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: vec![interactive, headless, legacy],
    }));
    v.draw().unwrap();
    assert_eq!(
        v.overlays.resume.as_ref().unwrap().page,
        ResumePage::Sessions
    );
    assert!(buffer_has(&v, "Interactive shared"));
    assert!(buffer_has(&v, "Legacy session"));
    assert!(!buffer_has(&v, "Headless shared"));

    // Search filters only current page.
    assert!(v.handle_crossterm(key('/')).is_none());
    for ch in "Headless".chars() {
        assert!(v.handle_crossterm(key(ch)).is_none());
    }
    v.draw().unwrap();
    assert!(buffer_has(&v, "No matching sessions"));

    // Tab switches to Headless and clears search.
    assert!(v.handle_crossterm(key_code(KeyCode::Tab)).is_none());
    v.draw().unwrap();
    assert_eq!(
        v.overlays.resume.as_ref().unwrap().page,
        ResumePage::Headless
    );
    assert_eq!(v.overlays.modal_list.query, "");
    assert!(buffer_has(&v, "Headless shared"));
    assert!(!buffer_has(&v, "Interactive shared"));

    // Click Sessions tab to switch back.
    let [sessions_rect, headless_rect] =
        v.overlays.modal_chrome.resume_tab_rects.expect("tab rects");
    assert!(v
        .handle_crossterm(mouse_down(sessions_rect.x, sessions_rect.y))
        .is_none());
    v.draw().unwrap();
    assert_eq!(
        v.overlays.resume.as_ref().unwrap().page,
        ResumePage::Sessions
    );
    assert!(buffer_has(&v, "Interactive shared"));
    assert!(!buffer_has(&v, "Headless shared"));

    // Click Headless tab to switch again.
    assert!(v
        .handle_crossterm(mouse_down(headless_rect.x, headless_rect.y))
        .is_none());
    v.draw().unwrap();
    assert_eq!(
        v.overlays.resume.as_ref().unwrap().page,
        ResumePage::Headless
    );
    assert!(buffer_has(&v, "Headless shared"));
}

#[test]
fn resume_modal_directory_error_is_distinct_from_empty_and_unreadable() {
    use crate::ui::{ResumeScanStatus, ResumeScanUpdate};

    let mut v = TuiView::headless_for_test(90, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: true,
        entries: Vec::new(),
    }));
    v.overlay(OverlayCommand::Refresh(OverlayRefresh::Resume(
        crate::ui::ResumeOverlayUpdate::Scan(ResumeScanUpdate {
            generation: 1,
            status: ResumeScanStatus::DirectoryError("permission denied".into()),
        }),
    )));
    v.draw().unwrap();
    assert!(
        buffer_has(&v, "Could not read sessions"),
        "{}",
        v.test_backend()
    );
    assert!(buffer_has(&v, "permission denied"), "{}", v.test_backend());
    assert!(!buffer_has(&v, "No other sessions"));
    assert!(!buffer_has(&v, "Scanning sessions…"));
}

#[test]
fn resume_preview_error_retries_after_collapse_and_reexpand() {
    use crate::ui::ResumeOverlayUpdate;

    let mut entry = picker_entry(
        "/tmp/17000000-0000-7000-8000-000000000021.jsonl",
        "Retryable preview",
        "1m ago",
    );
    entry.id = Some("17000000-0000-7000-8000-000000000021".into());

    let mut v = TuiView::headless_for_test(90, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: vec![entry],
    }));

    let Some(InputEvent::LoadResumePreview(req1)) = v.handle_crossterm(key_code(KeyCode::Right))
    else {
        panic!("first Right must request transcript preview");
    };
    v.overlay(OverlayCommand::Refresh(OverlayRefresh::Resume(
        ResumeOverlayUpdate::Preview {
            request: req1,
            result: Err("transient read error".into()),
        },
    )));
    v.draw().unwrap();
    assert!(
        buffer_has(&v, "Could not load transcript preview"),
        "{}",
        v.test_backend()
    );

    // Collapsing and re-expanding retries failed preview instead of sticking on cached Err.
    assert!(v.handle_crossterm(key_code(KeyCode::Left)).is_none());
    let Some(InputEvent::LoadResumePreview(req2)) = v.handle_crossterm(key_code(KeyCode::Right))
    else {
        panic!("re-expanding after Err must emit a fresh LoadResumePreview");
    };
    assert_eq!(req2.request_id, 2);
    v.draw().unwrap();
    assert!(
        buffer_has(&v, "Loading transcript preview…"),
        "{}",
        v.test_backend()
    );

    v.overlay(OverlayCommand::Refresh(OverlayRefresh::Resume(
        ResumeOverlayUpdate::Preview {
            request: req2,
            result: Ok(vec![chat::TranscriptPreviewLine {
                speaker: chat::TranscriptSpeaker::User,
                text: "Recovered preview line".into(),
            }]),
        },
    )));
    v.draw().unwrap();
    assert!(
        buffer_has(&v, "Recovered preview line"),
        "{}",
        v.test_backend()
    );

    // Collapsing and re-expanding after Ok hits cache and keeps active_preview_request cleared.
    assert!(v.handle_crossterm(key_code(KeyCode::Left)).is_none());
    assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
    assert!(v
        .overlays
        .resume
        .as_ref()
        .unwrap()
        .active_preview_request
        .is_none());
}

#[test]
fn resume_directory_error_clears_active_search_and_wraps_on_narrow_tall_pane() {
    use crate::ui::{ResumeScanStatus, ResumeScanUpdate};

    let mut entry = picker_entry(
        "/tmp/17000000-0000-7000-8000-000000000022.jsonl",
        "Alpha session",
        "1m ago",
    );
    entry.id = Some("17000000-0000-7000-8000-000000000022".into());

    let mut v = TuiView::headless_for_test(36, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: true,
        entries: vec![entry],
    }));
    assert!(v.handle_crossterm(key('/')).is_none());
    assert!(v.handle_crossterm(key('a')).is_none());
    assert!(v.overlays.modal_list.search_active);

    v.overlay(OverlayCommand::Refresh(OverlayRefresh::Resume(
        crate::ui::ResumeOverlayUpdate::Scan(ResumeScanUpdate {
            generation: 1,
            status: ResumeScanStatus::DirectoryError(
                "permission denied while reading the sessions directory on disk".into(),
            ),
        }),
    )));

    assert!(!v.overlays.modal_list.search_active);
    assert_eq!(v.overlays.modal_list.query, "");
    assert_eq!(v.overlays.resume.as_ref().unwrap().query, "");

    v.draw().unwrap();
    assert!(
        buffer_has(&v, "Could not read sessions"),
        "{}",
        v.test_backend()
    );
    assert!(
        !buffer_has(&v, "Resize to read all details."),
        "{}",
        v.test_backend()
    );

    // Single Esc closes immediately instead of requiring a hidden-search dismissal first.
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(!v.overlay_open(OverlayKind::Resume));
}

#[test]
fn changes_panel_formats_sorted_rows_states_scroll_and_esc() {
    use tools::{ChangesAvailability, FileChangeSnapshot, FileChangeStatus, TurnDiffSnapshot};

    // 1 & 2. Lexicographically sorted paths, status labels, +n −m with Unicode minus,
    //    omitted counts for None/Unknown, and scope notice.
    let mut v = TuiView::headless_for_test(90, 24);
    v.bind_changes("parent-1");
    v.apply_event(&SessionEvent::PromptStarted {
        prompt_id: "turn-1".into(),
        text: "edit".into(),
        skill_name: None,
    });
    v.set_changes(&TurnDiffSnapshot {
        parent_session_id: "parent-1".into(),
        turn_id: Some("turn-1".into()),
        revision: 5,
        availability: ChangesAvailability::Ready,
        files: vec![
            FileChangeSnapshot {
                path: "src/z.rs".into(),
                status: FileChangeStatus::Added,
                additions: Some(5),
                deletions: Some(0),
            },
            FileChangeSnapshot {
                path: "src/d.rs".into(),
                status: FileChangeStatus::Unknown,
                additions: Some(9),
                deletions: Some(9),
            },
            FileChangeSnapshot {
                path: "src/a.rs".into(),
                status: FileChangeStatus::Modified,
                additions: Some(12),
                deletions: Some(3),
            },
            FileChangeSnapshot {
                path: "src/c.rs".into(),
                status: FileChangeStatus::Modified,
                additions: None,
                deletions: None,
            },
            FileChangeSnapshot {
                path: "src/b.rs".into(),
                status: FileChangeStatus::Deleted,
                additions: Some(0),
                deletions: Some(4),
            },
        ],
    });
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Changes)),
        OverlayAck::Hosted
    );
    assert!(v.overlay_open(OverlayKind::Changes));
    v.draw().unwrap();
    let rendered = buffer_text(&v);
    assert!(rendered.contains("Changes this turn"), "{rendered}");
    assert!(rendered.contains("Current turn"), "{rendered}");
    assert!(
        rendered.contains("Observed write and edit tool changes for this turn."),
        "{rendered}"
    );
    assert!(rendered.contains("↑/↓ scroll"), "{rendered}");
    assert!(rendered.contains("Esc close"), "{rendered}");

    let row_a = find_row(&v, "src/a.rs").expect("row a");
    let row_b = find_row(&v, "src/b.rs").expect("row b");
    let row_c = find_row(&v, "src/c.rs").expect("row c");
    let row_d = find_row(&v, "src/d.rs").expect("row d");
    let row_z = find_row(&v, "src/z.rs").expect("row z");
    assert!(
        row_a < row_b && row_b < row_c && row_c < row_d && row_d < row_z,
        "rows must be sorted by path:\n{rendered}"
    );
    assert!(
        buffer_row(&v, row_a).contains("Modified"),
        "{}",
        buffer_row(&v, row_a)
    );
    assert!(
        buffer_row(&v, row_a).contains("+12 \u{2212}3"),
        "{}",
        buffer_row(&v, row_a)
    );
    assert!(
        buffer_row(&v, row_b).contains("Deleted"),
        "{}",
        buffer_row(&v, row_b)
    );
    assert!(
        buffer_row(&v, row_b).contains("+0 \u{2212}4"),
        "{}",
        buffer_row(&v, row_b)
    );
    assert!(
        buffer_row(&v, row_c).contains("Modified"),
        "{}",
        buffer_row(&v, row_c)
    );
    assert!(
        !buffer_row(&v, row_c).contains('+') && !buffer_row(&v, row_c).contains('\u{2212}'),
        "missing line counts must be omitted: {}",
        buffer_row(&v, row_c)
    );
    assert!(
        buffer_row(&v, row_d).contains("Unknown"),
        "{}",
        buffer_row(&v, row_d)
    );
    assert!(
        !buffer_row(&v, row_d).contains("+9") && !buffer_row(&v, row_d).contains('\u{2212}'),
        "Unknown status must omit counts: {}",
        buffer_row(&v, row_d)
    );
    assert!(
        buffer_row(&v, row_z).contains("Added"),
        "{}",
        buffer_row(&v, row_z)
    );
    assert!(
        buffer_row(&v, row_z).contains("+5 \u{2212}0"),
        "{}",
        buffer_row(&v, row_z)
    );

    assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
    v.draw().unwrap();
    assert!(buffer_has(&v, "Changed paths"));
    assert!(buffer_has(&v, "src/a.rs"));
    assert!(!buffer_has(&v, "Modified"));
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    v.draw().unwrap();
    assert!(v.overlay_open(OverlayKind::Changes));
    assert!(buffer_has(&v, "Changes this turn"));
    assert!(buffer_has(&v, "Modified"));

    // 5. Out-of-order snapshot update (stale revision) does not overwrite newer revision while open.
    v.set_changes(&TurnDiffSnapshot {
        parent_session_id: "parent-1".into(),
        turn_id: Some("turn-1".into()),
        revision: 3,
        availability: ChangesAvailability::Ready,
        files: vec![FileChangeSnapshot {
            path: "src/stale.rs".into(),
            status: FileChangeStatus::Added,
            additions: Some(1),
            deletions: Some(0),
        }],
    });
    v.draw().unwrap();
    assert!(!buffer_has(&v, "src/stale.rs"), "{}", v.test_backend());
    assert!(buffer_has(&v, "src/a.rs"), "{}", v.test_backend());

    // Newer revision updates open modal content.
    v.set_changes(&TurnDiffSnapshot {
        parent_session_id: "parent-1".into(),
        turn_id: Some("turn-1".into()),
        revision: 6,
        availability: ChangesAvailability::Ready,
        files: vec![FileChangeSnapshot {
            path: "src/fresh.rs".into(),
            status: FileChangeStatus::Added,
            additions: Some(7),
            deletions: Some(0),
        }],
    });
    assert!(v.dirty, "open changes modal must mark dirty on update");
    v.draw().unwrap();
    assert!(buffer_has(&v, "src/fresh.rs"), "{}", v.test_backend());

    // 3. Loading, empty, unavailable, and incomplete render distinct messages.
    v.set_changes(&TurnDiffSnapshot {
        parent_session_id: "parent-1".into(),
        turn_id: Some("turn-1".into()),
        revision: 7,
        availability: ChangesAvailability::Loading,
        files: Vec::new(),
    });
    v.draw().unwrap();
    assert!(
        buffer_has(&v, "Loading turn changes\u{2026}"),
        "{}",
        v.test_backend()
    );
    assert!(!buffer_has(&v, "No recorded changes this turn"));
    assert!(!buffer_has(&v, "Turn changes unavailable"));

    v.set_changes(&TurnDiffSnapshot {
        parent_session_id: "parent-1".into(),
        turn_id: Some("turn-1".into()),
        revision: 8,
        availability: ChangesAvailability::Ready,
        files: Vec::new(),
    });
    v.draw().unwrap();
    assert!(
        buffer_has(&v, "No recorded changes this turn"),
        "{}",
        v.test_backend()
    );
    assert!(!buffer_has(&v, "Loading turn changes"));
    assert!(!buffer_has(&v, "Turn changes unavailable"));

    v.apply_event(&SessionEvent::TurnEnded {
        report: None,
        prompt_id: "turn-1".into(),
        outcome: shell::TurnOutcome::Completed {
            final_text: "done".into(),
        },
    });
    v.set_changes(&TurnDiffSnapshot {
        parent_session_id: "parent-1".into(),
        turn_id: None,
        revision: 9,
        availability: ChangesAvailability::Unavailable,
        files: Vec::new(),
    });
    v.draw().unwrap();
    assert!(
        buffer_has(&v, "Turn changes unavailable"),
        "{}",
        v.test_backend()
    );
    assert!(!buffer_has(&v, "No recorded changes this turn"));

    v.set_changes(&TurnDiffSnapshot {
        parent_session_id: "parent-1".into(),
        turn_id: Some("turn-1".into()),
        revision: 10,
        availability: ChangesAvailability::Unavailable,
        files: Vec::new(),
    });
    v.draw().unwrap();
    assert!(
        buffer_has(&v, "Turn changes incomplete"),
        "{}",
        v.test_backend()
    );
    assert!(!buffer_has(&v, "No recorded changes this turn"));
    assert!(!buffer_has(&v, "Turn changes unavailable"));

    // 4. Narrow screen (width 52, rail hidden) opens via OverlayOpen::Changes,
    //    scrolls with Down/PageDown/wheel, and Esc closes while restoring composer text & cursor.
    let mut narrow = TuiView::headless_for_test(52, 18);
    narrow.bind_changes("parent-narrow");
    narrow.set_input("keep this draft");
    for _ in 0..5 {
        narrow.handle_crossterm(key_code(KeyCode::Left));
    }
    let cursor_before = narrow.input.cursor();
    assert_eq!(cursor_before, "keep this ".len());

    let many_files: Vec<FileChangeSnapshot> = (0..25)
        .map(|i| FileChangeSnapshot {
            path: format!("src/file_{i:02}.rs"),
            status: FileChangeStatus::Added,
            additions: Some(i + 1),
            deletions: Some(0),
        })
        .collect();
    narrow.set_changes(&TurnDiffSnapshot {
        parent_session_id: "parent-narrow".into(),
        turn_id: Some("turn-n".into()),
        revision: 1,
        availability: ChangesAvailability::Ready,
        files: many_files,
    });
    narrow.draw().unwrap();
    assert_eq!(
        narrow.geometry.rail_area.width, 0,
        "rail must stay hidden at width 52"
    );

    assert_eq!(
        narrow.overlay(OverlayCommand::Open(OverlayOpen::Changes)),
        OverlayAck::Hosted
    );
    narrow.draw().unwrap();
    assert!(
        buffer_has(&narrow, "Changes this turn"),
        "{}",
        narrow.test_backend()
    );
    assert!(
        buffer_has(&narrow, "Observed write and edit tool changes for this")
            && buffer_has(&narrow, "turn."),
        "{}",
        narrow.test_backend()
    );
    assert!(
        buffer_has(&narrow, "█"),
        "scrollbar must paint when overflowing\n{}",
        narrow.test_backend()
    );
    assert!(
        buffer_has(&narrow, "src/file_00.rs"),
        "{}",
        narrow.test_backend()
    );
    assert!(
        !buffer_has(&narrow, "src/file_24.rs"),
        "{}",
        narrow.test_backend()
    );

    // Paste and mouse drag must not leak into composer or transcript while modal is open.
    assert!(narrow
        .handle_crossterm(Event::Paste("leaked".into()))
        .is_none());
    assert_eq!(narrow.input_text(), "keep this draft");
    assert!(narrow.handle_crossterm(mouse_down(5, 5)).is_none());
    assert!(narrow.handle_crossterm(mouse_drag(10, 5)).is_none());
    assert!(narrow.handle_crossterm(mouse_up(10, 5)).is_none());
    assert!(narrow.text_selection.is_none());

    // Down scroll
    assert!(narrow.handle_crossterm(key_code(KeyCode::Down)).is_none());
    narrow.draw().unwrap();
    assert!(narrow.overlays.changes.as_ref().unwrap().scroll > 0);
    assert!(
        !buffer_has(&narrow, "src/file_00.rs"),
        "{}",
        narrow.test_backend()
    );

    // PageDown scroll to reach bottom files
    for _ in 0..5 {
        assert!(narrow
            .handle_crossterm(key_code(KeyCode::PageDown))
            .is_none());
    }
    narrow.draw().unwrap();
    let rendered_before_wheel = buffer_text(&narrow);
    assert!(
        buffer_has(&narrow, "src/file_24.rs"),
        "{}",
        narrow.test_backend()
    );

    // Mouse wheel up scrolls back
    let scroll_before_wheel = narrow.overlays.changes.as_ref().unwrap().scroll;
    assert!(narrow
        .handle_crossterm(Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 10,
            row: 6,
            modifiers: KeyModifiers::NONE,
        }))
        .is_none());
    assert!(narrow.overlays.changes.as_ref().unwrap().scroll < scroll_before_wheel);
    assert!(
        narrow.dirty,
        "mouse wheel scroll must mark changes modal dirty"
    );
    narrow.draw().unwrap();
    let top_visible = format!(
        "src/file_{:02}.rs",
        narrow.overlays.changes.as_ref().unwrap().scroll
    );
    assert!(
        buffer_has(&narrow, &top_visible),
        "{}",
        narrow.test_backend()
    );
    assert!(
        !buffer_has(&narrow, "src/file_24.rs"),
        "{}",
        narrow.test_backend()
    );
    assert_ne!(buffer_text(&narrow), rendered_before_wheel);

    // Esc closes while restoring draft & cursor position
    assert!(narrow.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(!narrow.overlay_open(OverlayKind::Changes));
    assert_eq!(narrow.input_text(), "keep this draft");
    assert_eq!(narrow.input.cursor(), cursor_before);
    assert!(narrow.composer_has_focus());

    // Close button [X] also closes modal and preserves draft & cursor
    assert_eq!(
        narrow.overlay(OverlayCommand::Open(OverlayOpen::Changes)),
        OverlayAck::Hosted
    );
    narrow.draw().unwrap();
    let close_rect = narrow
        .overlays
        .modal_chrome
        .close_button_rect
        .expect("close button rect");
    assert!(narrow
        .handle_crossterm(mouse_down(close_rect.x + 1, close_rect.y))
        .is_none());
    assert!(narrow
        .handle_crossterm(mouse_up(close_rect.x + 1, close_rect.y))
        .is_none());
    assert!(!narrow.overlay_open(OverlayKind::Changes));
    assert_eq!(narrow.input_text(), "keep this draft");
    assert_eq!(narrow.input.cursor(), cursor_before);
    assert!(narrow.composer_has_focus());
}

#[test]
fn changes_panel_narrow_truncates_long_paths_and_ultra_narrow_omits_counts() {
    use tools::{ChangesAvailability, FileChangeSnapshot, FileChangeStatus, TurnDiffSnapshot};

    let mut narrow = TuiView::headless_for_test(52, 18);
    narrow.bind_changes("parent-narrow");
    narrow.set_changes(&TurnDiffSnapshot {
        parent_session_id: "parent-narrow".into(),
        turn_id: Some("turn-n".into()),
        revision: 1,
        availability: ChangesAvailability::Ready,
        files: vec![FileChangeSnapshot {
            path: "crates/tandrio/src/tui/overlays/very_long_component_name_for_narrow_modal.rs"
                .into(),
            status: FileChangeStatus::Modified,
            additions: Some(123),
            deletions: Some(45),
        }],
    });
    assert_eq!(
        narrow.overlay(OverlayCommand::Open(OverlayOpen::Changes)),
        OverlayAck::Hosted
    );
    narrow.draw().unwrap();
    let row = find_row(&narrow, "Modified").expect("modified row in narrow modal");
    let line = buffer_row(&narrow, row);
    assert!(line.contains("Modified  crates/tandrio/src/"), "{line}");
    assert!(line.contains('\u{2026}'), "{line}");
    assert!(
        line.contains("  +123 \u{2212}45  \u{2502}"),
        "counts must stay right-aligned inside border: {line}"
    );
    assert!(
        !buffer_has(&narrow, "narrow_modal.rs"),
        "{}",
        narrow.test_backend()
    );

    // Ultra-narrow modal (width 24 -> content width 18 -> remaining 10 <= 2 + counts_w + 1)
    // omits +a -d counts and shows only the truncated path.
    let mut ultra = TuiView::headless_for_test(24, 18);
    ultra.bind_changes("parent-ultra");
    ultra.set_changes(&TurnDiffSnapshot {
        parent_session_id: "parent-ultra".into(),
        turn_id: Some("turn-u".into()),
        revision: 1,
        availability: ChangesAvailability::Ready,
        files: vec![FileChangeSnapshot {
            path: "src/very/long/nested/component_path.rs".into(),
            status: FileChangeStatus::Modified,
            additions: Some(12),
            deletions: Some(3),
        }],
    });
    assert_eq!(
        ultra.overlay(OverlayCommand::Open(OverlayOpen::Changes)),
        OverlayAck::Hosted
    );
    ultra.draw().unwrap();
    assert!(
        buffer_has(&ultra, "Modified  src/ver\u{2026}"),
        "{}",
        ultra.test_backend()
    );
    assert!(
        !buffer_has(&ultra, "+12") && !buffer_has(&ultra, "\u{2212}3"),
        "ultra-narrow fallback must omit diff counts:\n{}",
        ultra.test_backend()
    );
}

#[test]
fn set_permission_ask_and_preview_close_changes_overlay() {
    let mut v = TuiView::headless_for_test(90, 24);
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Changes)),
        OverlayAck::Hosted
    );
    assert!(v.overlay_open(OverlayKind::Changes));
    assert!(v.overlays.changes.is_some());

    v.set_permission_ask(Some(("bash", "echo hi")));
    assert!(
        !v.overlay_open(OverlayKind::Changes) && v.overlays.changes.is_none(),
        "permission ask must close the changes overlay"
    );
    v.set_permission_ask(None);
    v.draw().unwrap();
    assert!(
        !v.overlay_open(OverlayKind::Changes) && !buffer_has(&v, "Changes this turn"),
        "changes overlay must remain closed after resolving permission ask"
    );

    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Changes)),
        OverlayAck::Hosted
    );
    assert!(v.overlay_open(OverlayKind::Changes));
    assert!(v.overlays.changes.is_some());

    v.set_permission_preview("edit_file", &edit_permission_preview("src/main.rs"));
    assert!(
        !v.overlay_open(OverlayKind::Changes) && v.overlays.changes.is_none(),
        "permission preview must close the changes overlay"
    );
    v.draw().unwrap();
    assert!(v.permission.is_some());
    assert!(
        !v.overlay_open(OverlayKind::Changes) && !buffer_has(&v, "Changes this turn"),
        "changes overlay must not render over permission preview"
    );
}

#[test]
fn agents_overlay_mouse_click_and_pointer_wheel() {
    let mut v = TuiView::headless_for_test(90, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Agents {
        roles: vec![
            crate::ui::RoleCatalogItem::from_role(
                &agent::AgentRole {
                    name: "alpha".into(),
                    description: "Project alpha".into(),
                    ..agent::AgentRole::default()
                },
                Some(&agent::RoleSource {
                    kind: agent::RoleSourceKind::Project,
                    location: ".tandrio/agents/alpha.md".into(),
                }),
            ),
            crate::ui::RoleCatalogItem::from_role(
                &agent::AgentRole {
                    name: "beta".into(),
                    description: "Built-in beta".into(),
                    ..agent::AgentRole::default()
                },
                Some(&agent::RoleSource {
                    kind: agent::RoleSourceKind::BuiltIn,
                    location: "built-in".into(),
                }),
            ),
        ],
    }));
    v.draw().unwrap();
    let popup = v.overlays.modal_chrome.popup_area.expect("agents popup");
    // Click "Project" row in the left sidebar (2nd content row inside popup).
    let sidebar_x = popup.x + 4;
    let project_y = popup.y + 3;
    assert!(v
        .handle_crossterm(mouse_down(sidebar_x, project_y))
        .is_none());
    v.draw().unwrap();
    assert!(buffer_has(&v, "Source  Project"));
    assert!(!buffer_has(&v, "beta  "));

    // Click "All" row back, then click "beta" in the right list.
    let all_y = popup.y + 2;
    assert!(v.handle_crossterm(mouse_down(sidebar_x, all_y)).is_none());
    v.draw().unwrap();
    let list_x = popup.x + 24;
    let beta_y = popup.y + 4;
    assert!(v.handle_crossterm(mouse_down(list_x, beta_y)).is_none());
    v.draw().unwrap();
    assert!(buffer_has(&v, "› beta"));

    // Wheel over sidebar switches category back to Project without moving list selection away from beta after returning.
    assert!(v
        .handle_crossterm(Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: sidebar_x,
            row: project_y,
            modifiers: KeyModifiers::NONE,
        }))
        .is_none());
    v.draw().unwrap();
    assert!(buffer_has(&v, "Source  Project"));
}

#[test]
fn tasks_overlay_clicks_row_and_avoids_duplicate_footer_hints() {
    use tools::{LogAvailability, TaskPhase, TaskRecordSnapshot};

    let mut v = TuiView::headless_for_test(90, 24);
    let mk_task = |id: &str, phase: TaskPhase| TaskRecordSnapshot {
        provenance: None,
        origin: tools::TaskOrigin::Background,
        detached: false,
        id: id.into(),
        tool_call_id: None,
        owner_session_id: None,
        owner_agent_path: None,
        command: format!("echo {id}"),
        description: Some(format!("Task {id}")),
        cwd: None,
        started_at_ms: 1000,
        finished_at_ms: None,
        phase,
        termination: None,
        cleanup_unconfirmed: false,
        output_drain_incomplete: false,
        log_availability: LogAvailability::Available,
        output_bytes: 64,
        tail_preview: String::new(),
        delivery: None,
        needs_model_delivery: false,
        origin_branch_active: true,
    };
    v.overlay(OverlayCommand::Open(OverlayOpen::Tasks {
        tasks: vec![
            mk_task("task-1", TaskPhase::Running),
            mk_task("task-2", TaskPhase::Running),
        ],
    }));
    v.draw().unwrap();
    let footer_line = v.prepare_action_line(90, v.slash_card_open(), v.mention_card_open());
    let footer_text: String = footer_line
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert_eq!(footer_text, "");
    assert_eq!(v.overlays.tasks.as_ref().unwrap().selected, 0);
    let second_rect = v
        .geometry
        .modal_row_hits
        .iter()
        .find(|(idx, _, _)| *idx == 1)
        .expect("second task hit")
        .1;
    assert!(v
        .handle_crossterm(mouse_down(second_rect.x + 1, second_rect.y))
        .is_none());
    assert_eq!(v.overlays.tasks.as_ref().unwrap().selected, 1);
}

#[test]
fn resume_empty_page_switches_and_leaf_expands_with_arrows() {
    use crate::ui::ResumePage;

    let mut entries = resume_entries().to_vec();
    let mut v = TuiView::headless_for_test(90, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: entries.clone(),
    }));
    v.draw().unwrap();

    assert!(matches!(
        v.handle_crossterm(key_code(KeyCode::Right)),
        Some(InputEvent::LoadResumePreview(_))
    ));
    assert!(v.overlays.resume.as_ref().unwrap().expanded.is_some());
    assert!(v.handle_crossterm(key_code(KeyCode::Left)).is_none());
    assert!(v.overlays.resume.as_ref().unwrap().expanded.is_none());

    // Switch to empty Headless page and switch back with Left/Right.
    let mut empty_headless = TuiView::headless_for_test(90, 24);
    entries.retain(|e| e.creation_source != Some(protocol::SessionCreationSource::Headless));
    empty_headless.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries,
    }));
    empty_headless.draw().unwrap();
    assert!(empty_headless
        .handle_crossterm(key_code(KeyCode::Tab))
        .is_none());
    assert_eq!(
        empty_headless.overlays.resume.as_ref().unwrap().page,
        ResumePage::Headless
    );
    assert!(empty_headless
        .handle_crossterm(key_code(KeyCode::Left))
        .is_none());
    assert_eq!(
        empty_headless.overlays.resume.as_ref().unwrap().page,
        ResumePage::Sessions
    );
}
