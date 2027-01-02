use super::*;

fn long_request() -> PermissionCardSnapshot {
    let cmd = (0..40)
        .map(|i| format!("echo R{i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    command_card(&cmd, Some("scope first\nscope end"))
}

#[test]
fn pr19_resize_revokes_page_and_wheel_until_paint() {
    for wheel in [false, true] {
        let mut v = show(55, 24, &long_request());
        let body = v.geometry.card_layout.as_ref().unwrap().body;
        v.test_backend_mut().resize(55, 14);
        v.handle_crossterm(Event::Resize(55, 14));
        let queued = if wheel {
            mouse_scroll(MouseEventKind::ScrollDown, body.x, body.bottom() - 1)
        } else {
            key_code(KeyCode::PageDown)
        };
        v.handle_crossterm(queued);
        assert_eq!(
            v.permission.as_ref().unwrap().body_scroll,
            0,
            "wheel={wheel}"
        );
        assert!(!v.permission_presented());
        assert_eq!(v.handle_crossterm(key('y')), None);
        v.draw().unwrap();
        assert!(card_has(&v, "R00"));
        let body = v.geometry.card_layout.as_ref().unwrap().body;
        let step = if wheel {
            1
        } else {
            v.approval_layout
                .as_ref()
                .unwrap()
                .command_page
                .as_ref()
                .unwrap()
                .visible
                .len()
        };
        v.handle_crossterm(if wheel {
            mouse_scroll(MouseEventKind::ScrollDown, body.x, body.y)
        } else {
            key_code(KeyCode::PageDown)
        });
        v.draw().unwrap();
        assert_eq!(v.permission.as_ref().unwrap().body_scroll, step);
        assert_permission_action(&mut v, key('y'), PermissionAction::AllowOnce);
    }
}

#[test]
fn pr19_resize_disarms_old_deny_rows() {
    let mut v = show(55, 18, &long_request());
    let deny = |v: &TuiView| {
        v.geometry
            .card_layout
            .as_ref()
            .unwrap()
            .row_hits
            .iter()
            .find(|(idx, _)| *idx == 2)
            .unwrap()
            .1
    };
    let old = deny(&v);
    let click = |v: &mut TuiView, r: Rect| {
        v.handle_crossterm(mouse_down(r.x + 2, r.y));
        v.handle_crossterm(mouse_up(r.x + 2, r.y))
    };
    v.test_backend_mut().resize(55, 14);
    v.handle_crossterm(Event::Resize(55, 14));
    for _ in 0..2 {
        assert_eq!(click(&mut v, old), None);
    }
    assert!(v.permission_press.is_none() && v.last_permission_click.is_none());
    v.draw().unwrap();
    let new = deny(&v);
    assert_ne!(old.y, new.y);
    assert_eq!(click(&mut v, new), None);
    assert!(matches!(
        click(&mut v, new),
        Some(InputEvent::PermissionAction {
            action: PermissionAction::Deny,
            ..
        })
    ));
}

#[test]
fn pr19_transition_waits_for_new_page_geometry() {
    for (guide, active) in [(false, false), (false, true), (true, false), (true, true)] {
        let card = long_request();
        let mut v = show(55, 18, &card);
        let toggle = |v: &mut TuiView, on: bool| {
            if guide {
                v.set_permission_guidance(card.prompt_id, on);
            } else {
                v.handle_crossterm(key_mod(KeyCode::Char('f'), KeyModifiers::CONTROL));
            }
        };
        if active {
            toggle(&mut v, true);
            v.draw().unwrap();
        }
        toggle(&mut v, !active);
        if guide && !active {
            v.handle_crossterm(key('x'));
            assert_eq!(v.permission.as_ref().unwrap().guidance_editor.buffer, "x");
        }
        v.handle_crossterm(key_code(KeyCode::PageDown));
        assert_eq!(
            v.permission.as_ref().unwrap().body_scroll,
            0,
            "guide={guide},active={active}"
        );
        v.draw().unwrap();
        let plan = v.approval_layout.as_ref().unwrap();
        let step = plan
            .command_page
            .as_ref()
            .map_or(plan.layout.visible_body.len(), |p| p.visible.len());
        assert!(step > 0 && card_has(&v, "R00"));
        v.handle_crossterm(key_code(KeyCode::PageDown));
        v.draw().unwrap();
        assert_eq!(v.permission.as_ref().unwrap().body_scroll, step);
    }
}

#[test]
fn pr19_captured_geometry_events_cannot_act_on_replacement_frame() {
    let card = long_request();
    let mut v = show(55, 18, &card);
    v.handle_crossterm(Event::Resize(55, 14));
    let queued = Instant::now();
    v.test_backend_mut().resize(55, 14);
    v.draw().unwrap();
    let body = v.geometry.card_layout.as_ref().unwrap().body;
    v.handle_crossterm_at(key_code(KeyCode::PageDown), queued);
    assert_eq!(v.permission.as_ref().unwrap().body_scroll, 0);
    v.handle_crossterm_at(
        mouse_scroll(MouseEventKind::ScrollDown, body.x, body.y),
        queued,
    );
    assert_eq!(v.permission.as_ref().unwrap().body_scroll, 0);
    v.handle_crossterm(key_code(KeyCode::PageDown));
    assert!(v.permission.as_ref().unwrap().body_scroll > 0);
}

#[test]
fn pr19_exiting_guidance_disarms_queued_denials() {
    let card = long_request();
    let mut v = show(55, 18, &card);
    v.set_permission_guidance(card.prompt_id, true);
    v.draw().unwrap();
    v.set_permission_guidance(card.prompt_id, false);
    let queued = Instant::now();
    for event in [key('n'), key('3'), key_code(KeyCode::Esc)] {
        assert_eq!(v.handle_crossterm_at(event, queued), None);
    }
    v.draw().unwrap();
    assert_eq!(v.handle_crossterm_at(key('n'), queued), None);
    assert_permission_action(&mut v, key('n'), PermissionAction::Deny);
}

#[test]
fn pr19_guidance_edit_reads_the_card_before_paging_the_transcript() {
    for expanded in [false, true] {
        let card = session_edit(&format!("{}end.rs", "path/to/file/".repeat(70)));
        let mut v = view(80, 24);
        for i in 0..60 {
            v.echo_user(&format!("record {i}"));
        }
        v.begin_turn();
        v.set_permission_card(Some(&card));
        v.draw().unwrap();
        v.set_permission_guidance(card.prompt_id, true);
        v.draw().unwrap();
        if expanded {
            v.handle_crossterm(key_mod(KeyCode::Char('f'), KeyModifiers::CONTROL));
        }
        v.draw().unwrap();
        assert_eq!(v.permission.as_ref().unwrap().expanded, expanded);
        v.handle_crossterm(key('x'));
        let bottom = v.scroll;
        v.handle_crossterm(key_code(KeyCode::PageDown));
        v.draw().unwrap();
        assert!(v.permission.as_ref().unwrap().body_scroll > 0);
        assert_eq!(v.scroll, bottom);
        v.handle_crossterm(key_code(KeyCode::PageUp));
        v.draw().unwrap();
        assert_eq!(v.permission.as_ref().unwrap().body_scroll, 0);
        assert_eq!(v.scroll, bottom);
        v.handle_crossterm(key_code(KeyCode::PageUp));
        v.draw().unwrap();
        if expanded {
            assert_eq!(v.scroll, bottom);
        } else {
            assert!(v.scroll < bottom);
        }
        let s = v.permission.as_ref().unwrap();
        assert!(s.guidance_active);
        assert_eq!(s.guidance_editor.buffer, "x");
    }
}

#[test]
fn pr19_guidance_edit_ignores_page_keys_without_a_painted_card() {
    let card = session_edit("short.rs");
    let mut v = view(80, 24);
    for i in 0..40 {
        v.echo_user(&format!("record {i}"));
    }
    v.begin_turn();
    v.set_permission_card(Some(&card));
    v.draw().unwrap();
    v.set_permission_guidance(card.prompt_id, true);
    v.draw().unwrap();
    v.fail_next_frame_size = true;
    assert!(v.draw().is_err());
    let before = (v.scroll, v.follow);
    v.handle_crossterm(key_code(KeyCode::PageUp));
    assert_eq!((v.scroll, v.follow), before);
}

#[test]
fn pr19_guidance_ignores_repeat_of_ctrl_f_but_accepts_repeated_text() {
    let card = long_request();
    let mut v = show(55, 18, &card);
    v.set_permission_guidance(card.prompt_id, true);
    v.draw().unwrap();
    v.handle_crossterm(key_mod(KeyCode::Char('f'), KeyModifiers::CONTROL));
    v.draw().unwrap();
    let repeat = |modifiers| {
        Event::Key(crossterm::event::KeyEvent::new_with_kind(
            KeyCode::Char('f'),
            modifiers,
            crossterm::event::KeyEventKind::Repeat,
        ))
    };
    v.handle_crossterm(repeat(KeyModifiers::CONTROL));
    v.handle_crossterm(repeat(KeyModifiers::NONE));
    let s = v.permission.as_ref().unwrap();
    assert!(s.expanded);
    assert_eq!(s.guidance_editor.buffer, "f");
}

#[test]
fn pr19_unavailable_does_not_advance_hidden_text() {
    for (w, h) in [(20, 6), (19, 14)] {
        let mut v = show(w, h, &long_request());
        assert!(card_has(&v, "Resize"));
        let body = v.geometry.card_layout.as_ref().unwrap().body;
        v.handle_crossterm(key_code(KeyCode::PageDown));
        v.handle_crossterm(mouse_scroll(MouseEventKind::ScrollDown, body.x, body.y));
        assert_eq!(v.permission.as_ref().unwrap().body_scroll, 0);
        assert_eq!(v.handle_crossterm(key('y')), None);
        resize_view(&mut v, 55, 14);
        assert!(card_has(&v, "R00"));
        assert_permission_action(&mut v, key('y'), PermissionAction::AllowOnce);
    }
}

#[test]
fn pr19_page_keys_follow_displayed_page_after_wheel() {
    let cmd = "echo 0\necho 1\necho 2\necho 3\necho 4\necho 5\necho 6";
    for (wheel_rows, from, key, to) in [
        (4, "3/3", KeyCode::PageUp, 3),
        (1, "1/3", KeyCode::PageDown, 3),
        (5, "3/3", KeyCode::PageUp, 3),
    ] {
        let mut v = show(55, 18, &command_card(cmd, Some("a\nb\nc\nd\ne")));
        let body = v.geometry.card_layout.as_ref().unwrap().body;
        for _ in 0..wheel_rows {
            v.handle_crossterm(mouse_scroll(MouseEventKind::ScrollDown, body.x, body.y));
            v.draw().unwrap();
        }
        assert!(card_has(&v, from), "{}", v.test_backend());
        v.handle_crossterm(key_code(key));
        v.draw().unwrap();
        assert!(card_has(&v, "2/3"), "{}", v.test_backend());
        assert_eq!(v.permission.as_ref().unwrap().body_scroll, to);
        v.handle_crossterm(key_code(KeyCode::PageDown));
        v.draw().unwrap();
        assert!(card_has(&v, "3/3") && card_has(&v, "echo 6"));
        v.handle_crossterm(key_code(KeyCode::PageDown));
        v.draw().unwrap();
        assert!(card_has(&v, "Scope: a") && !card_has(&v, "3/3"));
    }
}

#[test]
fn pr19_blank_nonfinal_command_row_has_a_continuation() {
    for middle in ["", "   "] {
        let mut v = show(
            55,
            14,
            &command_card(&format!("echo first\n{middle}\necho last"), None),
        );
        v.handle_crossterm(key_code(KeyCode::PageDown));
        v.draw().unwrap();
        let body = v.geometry.card_layout.as_ref().unwrap().body;
        assert!(card_has(&v, "2/3"));
        assert_eq!(buffer_row_in(&v, body, body.y).trim(), "…");
        v.handle_crossterm(key_code(KeyCode::PageDown));
        v.draw().unwrap();
        assert!(card_has(&v, "echo last") && !card_has(&v, "last …"));
    }
}

#[test]
fn pr19_sanitized_command_requires_explicit_scope_even_with_raw_label() {
    for raw in [
        "printf \x1b[31mred\x1b[0m",
        "echo a\x07b",
        "echo \x1b]0;title\x07text",
    ] {
        let clean = tools::sanitize_display_text(raw);
        assert_ne!(raw, clean);
        for label in [raw, clean.as_str()] {
            let mut v = show(80, 24, &command_card(raw, Some(label)));
            assert!(
                card_has(&v, &format!("Scope: {clean}")),
                "{}",
                v.test_backend()
            );
            assert!(!card_rows(&v).join("").contains(['\x1b', '\x07']));
            assert_permission_action(&mut v, key('a'), PermissionAction::AllowSession);
        }
        let v = show(80, 24, &command_card(&clean, Some(&clean)));
        assert!(!card_has(&v, "Scope:"));
    }
}
