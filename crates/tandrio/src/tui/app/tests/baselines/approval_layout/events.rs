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
