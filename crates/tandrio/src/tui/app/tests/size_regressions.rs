use super::*;

fn panels(v: &mut TuiView, multiline: bool) {
    fill_users(v, 12);
    seed_two_queued(v);
    v.apply_event(&SessionEvent::TodosUpdated {
        items: (0..10)
            .map(|i| tools::TodoItem {
                id: i.to_string(),
                content: format!("todo-{i}"),
                status: tools::TodoStatus::Pending,
            })
            .collect(),
        prompt_text: String::new(),
        generation: 1,
    });
    if multiline {
        v.set_input("a\nb\nc\nd\ne\nf");
    }
    v.draw().unwrap();
}

fn resize(v: &mut TuiView, width: u16, height: u16) {
    v.test_backend_mut().resize(width, height);
    v.handle_crossterm(Event::Resize(width, height));
}

#[test]
fn zero_sized_viewport_recovers_without_losing_the_draft() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_theme(ThemePreference::KittyPink);
    v.set_input("draft");
    for (width, height) in [(0, 24), (80, 0), (0, 0), (80, 24)] {
        v.test_backend_mut().resize(width, height);
        v.draw().unwrap();
    }
    assert!(buffer_has(&v, "draft"));
}

#[test]
fn empty_viewport_never_presents_a_permission_card() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.draw().unwrap();
    let count = v.draw_count;
    v.set_permission_ask(Some(("bash", "echo visible-command")));
    for (w, h) in [(0, 24), (80, 0), (0, 0)] {
        v.test_backend_mut().resize(w, h);
        v.draw().unwrap();
        assert!(!v.permission_presented());
        assert!(!v.rail_frame_valid);
        assert!(v.dirty);
        assert_eq!(v.draw_count, count);
    }
    v.test_backend_mut().resize(80, 24);
    v.tick(Instant::now());
    assert!(v.permission_presented());
    assert!(buffer_has(&v, "visible-command"));
    assert!(!v.dirty);

    v.test_backend_mut().resize(0, 24);
    v.draw().unwrap();
    assert!(!v.permission_presented());
    assert!(v.dirty);
}

#[test]
fn empty_viewport_clears_workspace_choices_until_repaint() {
    use crate::tui::startup_trust::{Action, TrustCard};

    let mut v = TuiView::headless_for_test(90, 24);
    v.set_theme(ThemePreference::KittyPink);
    let mut card = TrustCard::new(Path::new("/work"), shell::PermissionMode::Default);
    for (width, height) in [(90, 24), (0, 24), (90, 24)] {
        v.test_backend_mut().resize(width, height);
        v.draw_with_startup_card(Instant::now(), Some(&mut card))
            .unwrap();
        assert_eq!(card.choices_visible(), width > 0);
        if width == 0 {
            assert!(matches!(card.handle(key('y')), Action::Ignore));
        }
    }
}

#[test]
fn unpainted_frame_disarms_resume_delete_confirmation() {
    for failed in [false, true] {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            generation: 1,
            scanning: false,
            entries: vec![picker_entry("/tmp/a.jsonl", "Alpha", "detail")],
        }));
        v.draw().unwrap();
        assert!(v.handle_crossterm(key_code(KeyCode::Delete)).is_none());
        v.draw().unwrap();
        assert!(v.overlays.modal_chrome.resume_delete_target.is_some());
        if failed {
            match &mut v.terminal {
                TuiTerminal::Test(_, fail_next_draw) => *fail_next_draw = true,
                _ => unreachable!(),
            }
            assert!(v.draw().is_err());
        } else {
            v.test_backend_mut().resize(0, 24);
            v.draw().unwrap();
        }
        assert!(v.overlays.modal_chrome.resume_delete_presented_at.is_none());
        assert!(v.overlays.modal_chrome.resume_delete_target.is_none());
        assert!(v.handle_crossterm(key('y')).is_none());
    }
}

#[test]
fn discarded_reflow_keeps_the_last_painted_reading_position() {
    let mut v = TuiView::headless_for_test(80, 18);
    for i in 0..50 {
        v.echo_user(&format!("line {i}: {}", "wrapped text ".repeat(5)));
    }
    v.draw().unwrap();
    v.handle_crossterm(key_code(KeyCode::PageUp));
    v.draw().unwrap();
    assert!(!v.follow && v.scroll > 0);
    let before = first_content(&v).unwrap();
    let position = (v.scroll, v.anchor);
    for width in [80, 38, 120] {
        v.draw_for_area(Instant::now(), None, Rect::new(0, 0, width, 220))
            .unwrap();
        assert_eq!((v.scroll, v.anchor), position);
        assert_eq!(first_content(&v).as_deref(), Some(before.as_str()));
    }
    v.draw().unwrap();
    assert!(!v.follow);
    assert_eq!(first_content(&v), Some(before));
}

#[test]
fn resize_between_layout_and_paint_discards_stale_frame() {
    for theme in [ThemePreference::Oscura, ThemePreference::KittyPink] {
        let mut v = TuiView::headless_for_test(120, 36);
        v.set_theme(theme);
        if theme == ThemePreference::Oscura {
            v.echo_user("earlier message");
        }
        v.set_input("draft");
        v.draw().unwrap();
        let original = v.geometry.input_area;
        let mut measured = Rect::new(0, 0, 120, 36);
        let count = v.draw_count;
        // The backend changes dimensions after measurement, without a resize event.
        for (width, height) in [(120, 15), (48, 15), (100, 30)] {
            v.test_backend_mut().resize(width, height);
            let actual = Rect::new(0, 0, width, height);
            assert_eq!(
                v.draw_for_area(Instant::now(), None, measured).unwrap(),
                super::super::frame::FrameOutcome::Resized(actual)
            );
            assert_eq!(v.draw_count, count);
            assert_eq!(v.geometry.input_area, original);
            assert!(v.dirty);
            measured = actual;
        }
        v.draw().unwrap();
        assert_eq!(v.draw_count, count + 1);
        assert!(!v.dirty);
        assert_eq!(v.input_text(), "draft");
        assert!(buffer_has(&v, "draft"));
        assert!(measured.contains(v.geometry.input_area.as_position()));
        assert!(v.geometry.input_area.bottom() <= measured.bottom());
        if theme == ThemePreference::Oscura {
            assert!(buffer_has(&v, "earlier message"));
        }
    }
}

#[test]
fn size_permission_blocks_approval_when_rail_collapse_hides_command() {
    for event in [
        key('1'),
        key('2'),
        key('4'),
        key('y'),
        key('a'),
        key('c'),
        key('w'),
        key_enter(),
    ] {
        for paint in [false, true] {
            let mut v = TuiView::headless_for_test(80, 24);
            panels(&mut v, true);
            v.set_permission_ask(Some(("bash", "touch visible-command")));
            v.draw().unwrap();
            assert!(buffer_has(&v, "touch visible-command"));
            // Explicitly review so it is the resize guard, not draft focus, blocking approval.
            assert!(v.handle_crossterm(key_code(KeyCode::Tab)).is_none());
            assert!(!v.editing_permission_draft());
            resize(&mut v, 77, 24);
            if paint {
                v.draw().unwrap();
                assert!(!buffer_has(&v, "touch visible-command"));
            }
            assert!(
                v.handle_crossterm(event.clone()).is_none(),
                "approval escaped at 77x24, paint={paint}, event={event:?}"
            );
            v.draw().unwrap();
            assert!(buffer_has(&v, "Resize"));
            assert!(
                matches!(v.handle_crossterm(key_code(KeyCode::Esc)),Some(InputEvent::Line(s)) if s=="n")
            );
        }
    }
}

#[test]
fn size_permission_layout_matches_visible_context_with_panels() {
    for width in [20, 40, 77, 78, 80, 120] {
        for height in 7..27 {
            for multiline in [false, true] {
                let mut v = TuiView::headless_for_test(width, height);
                panels(&mut v, multiline);
                v.set_permission_ask(Some(("bash", &"command-part ".repeat(40))));
                v.draw().unwrap();
                assert_eq!(
                    permission_overlay::context_visible(&v),
                    v.geometry.card_layout.as_ref().unwrap().body.height > 0,
                    "{width}x{height}, multiline={multiline}"
                );
            }
        }
    }
}

#[test]
fn size_permission_mouse_approval_recovers_after_growing() {
    let mut v = TuiView::headless_for_test(80, 24);
    panels(&mut v, true);
    v.set_permission_ask(Some(("bash", "touch visible-command")));
    resize(&mut v, 77, 24);
    v.draw().unwrap();
    let hit = v.geometry.card_layout.as_ref().unwrap().row_hits[0].1;
    for _ in 0..2 {
        assert!(v.handle_crossterm(mouse_down(hit.x, hit.y)).is_none());
        assert!(v.handle_crossterm(mouse_up(hit.x, hit.y)).is_none());
    }
    resize(&mut v, 100, 30);
    v.draw().unwrap();
    assert!(buffer_has(&v, "touch visible-command"));
    assert!(matches!(v.handle_crossterm(key_enter()),Some(InputEvent::Line(s)) if s=="y"));
}

#[test]
fn size_model_keeps_an_option_when_card_has_three_rows() {
    for (width, height) in [(60, 10), (60, 12), (60, 15), (80, 12), (100, 12), (120, 12)] {
        let mut v = TuiView::headless_for_test(width, height);
        panels(&mut v, false);
        let model = sample_model_overlay();
        v.overlay(OverlayCommand::Open(OverlayOpen::Model {
            current: model.current,
            small: None,
            entries: model.entries,
        }));
        v.draw().unwrap();
        let viewport = v
            .overlays
            .modal_chrome
            .picker_viewport
            .expect("missing model modal viewport");
        assert!(
            viewport.height > 0,
            "missing model list at {width}x{height}\n{}",
            v.test_backend()
        );
        let (idx, hit, _) = v.geometry.modal_row_hits[0].clone();
        let expected = v.overlays.model.as_ref().unwrap().entries[idx]
            .model_id
            .clone();
        assert!(buffer_row_in(&v, viewport, hit.y).contains(&expected));
        v.handle_crossterm(mouse_down(hit.x, hit.y));
        v.handle_crossterm(mouse_up(hit.x, hit.y));
        assert_eq!(v.overlays.model.as_ref().unwrap().selected, idx);
        v.handle_crossterm(key_code(KeyCode::Down));
        v.draw().unwrap();
        let selected = v.overlays.model.as_ref().unwrap().selected;
        assert!(v
            .geometry
            .modal_row_hits
            .iter()
            .any(|(row_idx, _, _)| *row_idx == selected));
    }
}

#[test]
fn size_rename_cursor_matches_text_in_borderless_cards() {
    for (width, height) in [(20, 6), (60, 6), (80, 6), (80, 7), (80, 12), (80, 24)] {
        for initial in ["0123456789".repeat(10), format!("{}Z", "中👩‍💻".repeat(40))] {
            let mut v = TuiView::headless_for_test(width, height);
            panels(&mut v, false);
            v.overlay(OverlayCommand::Open(OverlayOpen::Rename { initial }));
            v.draw().unwrap();
            let body = v.geometry.card_layout.as_ref().unwrap().body;
            let end = (body.x..body.right())
                .filter(|&x| {
                    !v.test_backend().buffer()[(x, body.y)]
                        .symbol()
                        .trim()
                        .is_empty()
                })
                .next_back()
                .unwrap();
            v.test_backend_mut()
                .assert_cursor_position(Position::new(end + 1, body.y));
            v.handle_crossterm(key_code(KeyCode::Home));
            v.draw().unwrap();
            let body = v.geometry.card_layout.as_ref().unwrap().body;
            let prefix = if v.geometry.card_layout.as_ref().unwrap().outer.height < 3 {
                assert!(buffer_row(&v, body.y).contains("Rename"));
                "Rename  ".len() as u16
            } else {
                0
            };
            v.test_backend_mut()
                .assert_cursor_position(Position::new(body.x + prefix, body.y));
        }
    }
}

fn first_content(v: &TuiView) -> Option<String> {
    let line = v.first_content_line(v.scroll, v.page as usize)?;
    Some(v.scrollback.painted_line(line)?.visual_text())
}

#[test]
fn size_height_resize_preserves_reading_position_when_pin_disappears() {
    let mut v = TuiView::headless_for_test(80, 24);
    panels(&mut v, false);
    v.echo_user("Pinned question");
    v.apply_event(&SessionEvent::TextDelta {
        text: (0..300).map(|i| format!("line-{i:04}\n")).collect(),
    });
    v.draw().unwrap();
    v.follow = false;
    v.scroll = 80;
    v.anchor = v.scrollback.anchor_at(v.scroll);
    v.draw().unwrap();
    let before = first_content(&v).unwrap();
    for height in [12, 10, 8, 7, 6, 2, 8, 12, 24, 40] {
        resize(&mut v, 80, height);
        v.draw().unwrap();
        if v.page > 0 {
            assert_eq!(first_content(&v), Some(before.clone()), "height={height}");
        }
        let first = v.test_backend().buffer().clone();
        v.draw().unwrap();
        assert_eq!(
            *v.test_backend().buffer(),
            first,
            "unstable frame at height={height}"
        );
        assert!(!v.follow);
    }
}
