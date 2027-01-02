use super::*;

fn once_request(command: &str) -> tools::OnceApprovalRequest {
    let owner = protocol::ExecutionOwner {
        session_id: "child".into(),
        turn_id: Some("turn".into()),
        executor_id: None,
    };
    let mut preview = tools::PermissionPreview::new("same-call", command);
    preview.execution_owner = Some(owner.clone());
    preview.display = Some(tools::ToolDisplayData::Execute(tools::ExecuteDisplay {
        command: command.into(),
        task_id: None,
        terminal_id: None,
    }));
    tools::OnceApprovalRequest {
        tool_name: "bash".into(),
        binding: tools::OnceApprovalBinding::new(owner, "same-call", [211; 32]),
        preview,
        reason: tools::OnceApprovalReason::Dangerous(tools::DangerousShellKind::GitRewrite),
    }
}

#[tokio::test]
async fn permission_replacement_ignores_buffered_and_held_input_until_a_fresh_action() {
    use crate::session_ui::{queue_permission_ask, TerminalEventCapture};
    use tools::{OnceApprovalReply, PermissionDecision, PermissionHandle};

    let (host, mut asks) = crate::permission_ui::InteractivePermission::pair();
    let mut rt = crate::session_ui_tests::test_runtime();
    rt.permission = host.clone();
    let mut view = TuiView::headless_for_test(90, 24);
    let before_prompt = host.capture_line("w");
    let request = once_request("echo first");
    let mut once = Box::pin(host.request_once(&request));
    let ask = tokio::select! {
        ask = asks.recv() => ask.unwrap(),
        _ = &mut once => panic!("must prompt"),
    };
    queue_permission_ask(&mut rt, &mut view, ask);
    view.draw().unwrap();
    rt.publish_presented_permission(&view);
    let first = host.presented_prompt().unwrap();

    let mut standard = Box::pin(host.request(
        "bash",
        "echo replacement",
        Some(tools::PermissionGrant::Command {
            command: "echo replacement".into(),
        }),
    ));
    let ask = tokio::select! {
        ask = asks.recv() => ask.unwrap(),
        _ = &mut standard => panic!("must prompt"),
    };
    let next = ask.prompt_id;
    queue_permission_ask(&mut rt, &mut view, ask);
    let mut terminal = TerminalEventCapture::default();
    let stale_key = terminal.capture(key('2'), Some(first));
    let stale_line = host.capture_line("w");
    let raw_once_line = InputEvent::Line("a".into());
    let denial = stale_key.route(&rt, &mut view).expect("once option 2");
    rt.dispatch_input(denial, &mut view).await;
    assert!(matches!(once.await, OnceApprovalReply::Denied));
    assert!(buffer_has(&view, "Allow once"));
    assert_eq!(rt.active_ask.as_ref().unwrap().prompt_id, next);

    let before_paint = terminal.capture(key('w'), Some(first));
    assert!(before_paint.route(&rt, &mut view).is_none());
    let buffered_key = terminal.capture(key('2'), Some(first));
    view.draw().unwrap();
    rt.publish_presented_permission(&view);
    assert_eq!(host.presented_prompt(), Some(next));
    assert!(buffered_key.route(&rt, &mut view).is_none());
    rt.dispatch_input(before_prompt, &mut view).await;
    rt.dispatch_input(stale_line, &mut view).await;
    rt.dispatch_input(raw_once_line, &mut view).await;

    assert!(terminal
        .capture(key('x'), Some(next))
        .route(&rt, &mut view)
        .is_none());
    assert!(terminal
        .capture(key('2'), Some(next))
        .route(&rt, &mut view)
        .is_none());
    assert_eq!(
        view.toast.as_ref().map(|toast| &toast.source),
        Some(&notifications::NoticeSource::PermissionShortcut(next))
    );
    assert!(!view
        .notifications
        .iter()
        .any(|(text, _)| text.contains("Press Tab, then retry")));
    let repeat = Event::Key(KeyEvent::new_with_kind(
        KeyCode::Char('2'),
        KeyModifiers::NONE,
        KeyEventKind::Repeat,
    ));
    let repeat = terminal.capture(repeat, Some(next));
    assert_eq!(repeat.prompt_id, Some(first));
    assert!(repeat.route(&rt, &mut view).is_none());
    assert_eq!(rt.active_ask.as_ref().unwrap().prompt_id, next);
    assert!(!host.bypass());

    let release = Event::Key(KeyEvent::new_with_kind(
        KeyCode::Char('2'),
        KeyModifiers::NONE,
        KeyEventKind::Release,
    ));
    let release = terminal.capture(release, Some(next));
    assert_eq!(release.prompt_id, Some(first));
    assert!(release.route(&rt, &mut view).is_none());
    let fresh = terminal
        .capture(key('2'), Some(next))
        .route(&rt, &mut view)
        .expect("standard option 2");
    rt.dispatch_input(fresh, &mut view).await;
    assert_eq!(standard.await, PermissionDecision::AllowSession);
    assert!(view.toast.as_ref().is_none_or(|toast| !matches!(
        toast.source,
        notifications::NoticeSource::PermissionShortcut(_)
    )));
}

#[test]
fn permission_shortcut_hint_expires_on_tab_and_preserves_new_errors() {
    let mut view = TuiView::headless_for_test(90, 24);
    view.set_permission_ask(Some(("bash", "echo test")));
    let id = uuid::Uuid::now_v7();
    view.permission.as_mut().unwrap().prompt_id = Some(id);
    view.show_permission_shortcut_hint(uuid::Uuid::now_v7());
    assert!(view.toast.is_none());
    view.show_permission_shortcut_hint(id);
    assert!(view.toast.is_some());
    view.handle_crossterm(key_code(KeyCode::Tab));
    assert!(view.toast.is_none());
    view.show_permission_shortcut_hint(id);
    view.toast("read error", Duration::from_secs(2), ToastKind::Danger);
    view.set_permission_ask(None);
    assert_eq!(view.toast.as_ref().unwrap().text, "read error");
}

#[test]
fn permission_first_card_accepts_legacy_keys_previously_typed_in_composer() {
    use crate::session_ui::TerminalEventCapture;

    let prompt = Some(uuid::Uuid::now_v7());
    let mut terminal = TerminalEventCapture::default();
    for event in [key('y'), key_enter()] {
        let buffered = terminal.capture(event.clone(), None);
        assert_eq!(terminal.capture(event, prompt).prompt_id, prompt);
        assert_eq!(buffered.prompt_id, None);
    }
}

#[test]
fn regression_permission_ctrl_c_uses_the_current_card() {
    use crate::session_ui::TerminalEventCapture;

    let first = Some(uuid::Uuid::now_v7());
    let next = Some(uuid::Uuid::now_v7());
    let ctrl_c = key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL);
    let mut terminal = TerminalEventCapture::default();
    assert_eq!(terminal.capture(ctrl_c.clone(), first).prompt_id, first);
    assert_eq!(terminal.capture(ctrl_c, next).prompt_id, next);
    assert_eq!(
        terminal.capture(key_code(KeyCode::Down), first).prompt_id,
        first
    );
    assert_eq!(
        terminal.capture(key_code(KeyCode::Down), next).prompt_id,
        next
    );
}

#[test]
fn permission_legacy_tab_rearms_only_the_blocked_key_on_the_current_card() {
    use crate::session_ui::TerminalEventCapture;

    let first = Some(uuid::Uuid::now_v7());
    let second = Some(uuid::Uuid::now_v7());
    let third = Some(uuid::Uuid::now_v7());
    let tab = Event::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    let mut terminal = TerminalEventCapture::default();
    terminal.capture(key('y'), first);
    terminal.capture(key('n'), first);
    assert_eq!(terminal.capture(key('y'), second).prompt_id, first);
    terminal.capture(tab.clone(), first);
    assert_eq!(terminal.capture(key('y'), second).prompt_id, first);
    assert_eq!(terminal.capture(tab.clone(), second).prompt_id, second);
    assert_eq!(terminal.capture(key('y'), second).prompt_id, second);
    assert_eq!(terminal.capture(key('n'), second).prompt_id, first);
    terminal.capture(tab, third);
    assert_eq!(terminal.capture(key('n'), third).prompt_id, first);
}

#[test]
fn permission_legacy_key_blocks_continuous_hold_and_rearms_after_idle_or_release() {
    use crate::session_ui::TerminalEventCapture;

    let first = Some(uuid::Uuid::now_v7());
    let next = Some(uuid::Uuid::now_v7());
    let mut terminal = TerminalEventCapture::default();
    let mut now = Instant::now();
    assert_eq!(terminal.capture_at(key('2'), first, now).prompt_id, first);
    assert_eq!(terminal.capture_at(key('1'), first, now).prompt_id, first);
    assert_eq!(terminal.capture_at(key('2'), None, now).prompt_id, None);

    // Within the repeat window, a new press stays bound to the first card.
    now += Duration::from_millis(50);
    assert_eq!(terminal.capture_at(key('2'), next, now).prompt_id, first);

    // Continuous held presses refresh the repeat window and stay blocked even beyond 750ms total.
    for _ in 0..15 {
        now += Duration::from_millis(100);
        assert_eq!(terminal.capture_at(key('2'), next, now).prompt_id, first);
    }
    assert_eq!(terminal.capture_at(key('3'), next, now).prompt_id, next);

    // KeyEventKind::Repeat never unlocks a different card, even after an idle gap.
    let repeat = Event::Key(KeyEvent::new_with_kind(
        KeyCode::Char('1'),
        KeyModifiers::NONE,
        KeyEventKind::Repeat,
    ));
    assert_eq!(
        terminal
            .capture_at(repeat, next, now + Duration::from_millis(800))
            .prompt_id,
        first
    );

    // After leaving '2' idle past the repeat window, a fresh press binds to `next`.
    now += Duration::from_millis(800);
    assert_eq!(terminal.capture_at(key('2'), next, now).prompt_id, next);

    // KeyEventKind::Release immediately clears the binding as well.
    let release = Event::Key(KeyEvent::new_with_kind(
        KeyCode::Char('2'),
        KeyModifiers::NONE,
        KeyEventKind::Release,
    ));
    assert_eq!(terminal.capture_at(release, next, now).prompt_id, next);
    let third = Some(uuid::Uuid::now_v7());
    assert_eq!(terminal.capture_at(key('2'), third, now).prompt_id, third);
}

#[tokio::test]
async fn permission_exact_ask_rejects_reusable_choices_from_every_input_route() {
    use crate::session_ui::queue_permission_ask;
    use tools::{PermissionDecision, PermissionHandle, PermissionRequirement};

    let (host, mut asks) = crate::permission_ui::InteractivePermission::pair();
    let mut rt = crate::session_ui_tests::test_runtime();
    rt.permission = host.clone();
    let mut view = TuiView::headless_for_test(90, 24);
    let mut preview = tools::PermissionPreview::new("exact", "echo reviewed");
    preview.requirement = PermissionRequirement::CallOnly;
    let mut request = Box::pin(host.request_preview("bash", &preview, None));
    let ask = tokio::select! {
        ask = asks.recv() => ask.unwrap(),
        _ = &mut request => panic!("must prompt"),
    };
    queue_permission_ask(&mut rt, &mut view, ask);
    view.draw().unwrap();
    rt.publish_presented_permission(&view);
    assert_eq!(view.permission.as_ref().unwrap().option_count(), 2);
    assert!(buffer_has(&view, "Allow once"));
    assert!(!buffer_has(&view, "Allow for this session"));
    assert!(!buffer_has(&view, "Always allow"));

    for ch in ['a', 'w', '3', '4'] {
        assert!(view.handle_crossterm(key(ch)).is_none());
        rt.dispatch_input(host.capture_line(ch.to_string()), &mut view)
            .await;
        assert!(rt.active_ask.is_some());
        assert!(!host.bypass());
    }
    rt.dispatch_input(host.capture_line("1"), &mut view).await;
    assert_eq!(request.await, PermissionDecision::Allow);
    assert!(!host.bypass());
}

#[tokio::test]
async fn once_permission_keys_mouse_and_line_offer_only_the_two_displayed_choices() {
    use crate::session_ui::TerminalEventCapture;
    use tools::{OnceApprovalReply, PermissionHandle};

    let mut rt = crate::session_ui_tests::test_runtime();
    let mut view = TuiView::headless_for_test(120, 24);
    let (host, mut asks) = crate::permission_ui::InteractivePermission::pair();
    rt.permission = host.clone();
    let request = once_request("echo \x1b]unterminated; echo suffix");
    assert!(matches!(
        crate::permission_headless::HeadlessPermission::new(true)
            .request_once(&request)
            .await,
        OnceApprovalReply::Unavailable
    ));
    view.set_running_tasks(&[tools::RunningTaskSnapshot {
        id: "rail-task".into(),
        command: "echo rail fixture".into(),
        started_at_ms: 0,
    }]);
    view.draw().unwrap();
    let rail = view.geometry.rail_area;
    assert!(!rail.is_empty());
    let mut terminal = TerminalEventCapture::default();
    assert!(terminal
        .capture(mouse_down(rail.x, rail.y), None)
        .route(&rt, &mut view)
        .is_none());
    assert!(view.rail_press);
    let scoped = host.scoped_for_session();
    let pending = scoped.request_once(&request);
    tokio::pin!(pending);
    let ask = tokio::select! {
        ask = asks.recv() => ask.unwrap(),
        _ = &mut pending => panic!("must prompt"),
    };
    crate::session_ui::queue_permission_ask(&mut rt, &mut view, ask);
    assert!(view.handle_crossterm(key_enter()).is_none());
    view.draw().unwrap();
    rt.publish_presented_permission(&view);
    let prompt = host.presented_prompt();
    assert!(buffer_has(&view, "Allow once") && buffer_has(&view, "Deny"));
    assert!(!buffer_has(&view, "Always allow") && !buffer_has(&view, "this session"));
    assert!(buffer_has(&view, "Git may rewrite a commit."));
    assert!(buffer_has(&view, "echo suffix"));
    for ch in ['a', 'A', 'w', 'W', '3', '4'] {
        assert!(view.handle_crossterm(key(ch)).is_none());
        rt.dispatch_input(host.capture_line(ch.to_string()), &mut view)
            .await;
    }
    assert!(!rt.permission.bypass());
    assert!(rt.active_ask.is_some());
    assert!(matches!(
        view.handle_crossterm(key('1')),
        Some(InputEvent::PermissionAction {
            prompt_id,
            action: crate::ui::PermissionAction::AllowOnce
        }) if Some(prompt_id) == prompt
    ));
    assert!(matches!(
        view.handle_crossterm(key('2')),
        Some(InputEvent::PermissionAction {
            prompt_id,
            action: crate::ui::PermissionAction::Deny
        }) if Some(prompt_id) == prompt
    ));
    assert!(matches!(
        view.handle_crossterm(key_enter()),
        Some(InputEvent::PermissionAction {
            prompt_id,
            action: crate::ui::PermissionAction::Deny
        }) if Some(prompt_id) == prompt
    ));
    let hits = &view.geometry.card_layout.as_ref().unwrap().row_hits;
    assert_eq!(hits.len(), 2);
    let pos = hits[0].1;
    assert!(terminal
        .capture(mouse_up(pos.x, pos.y), None)
        .route(&rt, &mut view)
        .is_none());
    assert!(!view.rail_press);
    assert!(view.last_permission_click.is_none());
    assert!(rt.active_ask.is_some());
    for _ in 0..2 {
        assert!(terminal
            .capture(mouse_down(pos.x, pos.y), prompt)
            .route(&rt, &mut view)
            .is_none());
        if let Some(input) = terminal
            .capture(mouse_up(pos.x, pos.y), prompt)
            .route(&rt, &mut view)
        {
            rt.dispatch_input(input, &mut view).await;
        }
    }
    assert!(rt.active_ask.is_none());
    let OnceApprovalReply::Confirmed(receipt) = pending.await else {
        panic!("expected receipt")
    };
    assert!(receipt.consume(&request.binding));
}

#[test]
fn permission_keys_and_enter_ignored() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_permission_ask(Some(("bash", "echo")));
    v.draw().unwrap();
    assert!(matches!(v.handle_crossterm(key('y')), Some(InputEvent::Line(s)) if s == "y"));
    v.set_permission_ask(Some(("bash", "echo")));
    v.draw().unwrap();
    assert!(matches!(v.handle_crossterm(key_enter()), Some(InputEvent::Line(s)) if s == "y"));
    v.set_permission_ask(Some(("bash", "echo")));
    v.draw().unwrap();
    assert!(matches!(v.handle_crossterm(key('Y')), Some(InputEvent::Line(s)) if s == "y"));
    v.set_permission_ask(Some(("bash", "echo")));
    v.draw().unwrap();
    assert!(matches!(v.handle_crossterm(key('a')), Some(InputEvent::Line(s)) if s == "a"));
    v.set_permission_ask(Some(("bash", "echo")));
    v.draw().unwrap();
    assert!(v.handle_crossterm(key('w')).is_none());
    v.set_permission_ask(Some(("bash", "echo")));
    v.draw().unwrap();
    assert!(matches!(v.handle_crossterm(key('n')), Some(InputEvent::Line(s)) if s == "n"));
    v.set_permission_ask(Some(("bash", "echo")));
    v.draw().unwrap();
    assert!(v.handle_crossterm(key('h')).is_none());
    assert!(v.input_is_empty());
    v.set_permission_ask(Some(("bash", "echo")));
    v.draw().unwrap();
    assert!(matches!(
        v.handle_crossterm(key_code(KeyCode::Esc)),
        Some(InputEvent::Line(s)) if s == "n"
    ));
}

#[test]
fn permission_arrows_and_digits_select_options() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_permission_ask(Some(("bash", "echo")));
    let _ = v.draw();
    assert_eq!(v.permission.as_ref().map(|state| state.selected), Some(0));
    assert!(buffer_has(&v, "(●) 1. Allow once"));
    assert!(buffer_has(&v, "Allow for this session"));
    assert!(!buffer_has(&v, "Always allow"));
    assert!(buffer_has(&v, "Deny"));
    let outer = v
        .geometry
        .card_layout
        .as_ref()
        .map(|layout| layout.outer)
        .expect("permission card");
    for (position, corner) in [
        ((outer.x, outer.y), "╭"),
        ((outer.right() - 1, outer.y), "╮"),
        ((outer.x, outer.bottom() - 1), "╰"),
        ((outer.right() - 1, outer.bottom() - 1), "╯"),
    ] {
        let cell = &v.test_backend().buffer()[position];
        assert_eq!(cell.symbol(), corner, "{}", v.test_backend());
        assert_eq!(cell.fg, rgb(BORDER_FOCUS));
    }

    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert_eq!(v.permission.as_ref().map(|state| state.selected), Some(1));
    assert!(v.handle_crossterm(key('j')).is_none());
    assert_eq!(v.permission.as_ref().map(|state| state.selected), Some(2));
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert_eq!(v.permission.as_ref().map(|state| state.selected), Some(3));
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert_eq!(
        v.permission.as_ref().map(|state| state.selected),
        Some(3),
        "selection clamps at the last option"
    );
    assert!(v.handle_crossterm(key_code(KeyCode::Up)).is_none());
    assert_eq!(v.permission.as_ref().map(|state| state.selected), Some(2));
    assert!(v.handle_crossterm(key('k')).is_none());
    assert_eq!(v.permission.as_ref().map(|state| state.selected), Some(1));
    assert!(matches!(
        v.handle_crossterm(key('2')),
        Some(InputEvent::Line(s)) if s == "a"
    ));
    v.set_permission_ask(Some(("bash", "echo")));
    v.draw().unwrap();
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::Line(s)) if s == "a"
    ));
    v.set_permission_ask(Some(("bash", "echo")));
    assert!(v.handle_crossterm(key('0')).is_none());
    assert!(matches!(
        v.handle_crossterm(key('3')),
        Some(InputEvent::Line(s)) if s == "n"
    ));
    v.set_permission_ask(Some(("bash", "echo")));
    v.draw().unwrap();
    assert!(v.handle_crossterm(key('4')).is_none());
    assert!(v.permission.as_ref().is_some_and(|p| p.guidance_active));
    v.set_permission_ask(Some(("bash", "echo")));
    assert!(v.handle_crossterm(key('5')).is_none());
}

#[test]
fn tiny_permission_card_keeps_keyboard_selection_visible() {
    let mut v = TuiView::headless_for_test(20, 3);
    v.set_permission_ask(Some(("bash", "echo")));
    for _ in 0..2 {
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    }

    let _ = v.draw();
    assert!(
        buffer_has(&v, "(●) 3. Deny"),
        "selected action must remain visible\n{}",
        v.test_backend()
    );
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::Line(s)) if s == "n"
    ));
}

#[test]
fn permission_shortcuts_do_not_depend_on_footer_scroll() {
    let mut v = TuiView::headless_for_test(20, 7);
    v.set_permission_ask(Some(("bash", "echo")));
    for _ in 0..3 {
        v.handle_crossterm(key_code(KeyCode::Down));
    }
    v.draw().unwrap();
    assert!(permission_overlay::unavailable_hint(&v).is_none());
    assert!(!card_has(&v, "Allow"), "{}", v.test_backend());
    for (ch, line) in [('y', "y"), ('a', "a"), ('1', "y"), ('2', "a")] {
        assert_eq!(
            v.handle_crossterm(key(ch)),
            Some(InputEvent::Line(line.into()))
        );
    }
}

#[test]
fn permission_border_clicks_do_not_select_or_submit() {
    for theme in [ThemePreference::Oscura, ThemePreference::Terminal] {
        for (width, height) in [(80, 24), (32, 12), (20, 8), (20, 6)] {
            let mut v = TuiView::headless_for_test(width, height);
            v.theme = theme;
            v.set_permission_ask(Some(("bash", "echo alpha")));
            v.draw().expect("permission card");
            let layout = v.geometry.card_layout.as_ref().expect("layout");
            let outer = layout.outer;
            let (last_idx, cancel_hit) = *layout.row_hits.last().expect("cancel row");

            for x in [outer.x, outer.right() - 1] {
                for _ in 0..2 {
                    assert!(v.handle_crossterm(mouse_down(x, cancel_hit.y)).is_none());
                    assert!(v.handle_crossterm(mouse_up(x, cancel_hit.y)).is_none());
                }
                assert_eq!(v.permission.as_ref().unwrap().selected, 0);
            }

            // Row padding inside the frame remains clickable.
            let x = cancel_hit.right() - 1;
            assert!(v.handle_crossterm(mouse_down(x, cancel_hit.y)).is_none());
            assert!(v.handle_crossterm(mouse_up(x, cancel_hit.y)).is_none());
            assert_eq!(v.permission.as_ref().unwrap().selected, last_idx);
            assert!(v.handle_crossterm(mouse_down(x, cancel_hit.y)).is_none());
            let submit = v.handle_crossterm(mouse_up(x, cancel_hit.y));
            if permission_overlay::unavailable_hint(&v).is_none() || last_idx == 2 {
                match last_idx {
                    0 => assert!(matches!(submit, Some(InputEvent::Line(ref line)) if line == "y")),
                    1 => assert!(matches!(submit, Some(InputEvent::Line(ref line)) if line == "a")),
                    2 => assert!(matches!(submit, Some(InputEvent::Line(ref line)) if line == "n")),
                    3 => {
                        assert!(submit.is_none());
                        assert!(v.permission.as_ref().unwrap().guidance_active);
                    }
                    other => panic!("unexpected option index {other}"),
                }
            } else {
                assert!(submit.is_none());
            }
        }
    }
}

#[test]
fn permission_mouse_selects_and_double_click_submits() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_permission_ask(Some(("bash", "echo")));
    let _ = v.draw();
    let session_y = find_row(&v, "Allow for this session").expect("session option");
    let deny_y = find_row(&v, "(○) 3. Deny").expect("deny option");

    assert!(v.handle_crossterm(mouse_move(4, session_y)).is_none());
    assert_eq!(
        v.permission.as_ref().and_then(|state| state.hovered),
        Some(1)
    );
    let _ = v.draw();
    let hover_x = buffer_row(&v, session_y)
        .find("Allow for this session")
        .expect("session column") as u16;
    assert_eq!(
        v.test_backend().buffer()[(hover_x, session_y)].bg,
        rgb(super::super::super::PERMISSION_HOVER)
    );

    assert!(v.handle_crossterm(mouse_down(4, deny_y)).is_none());
    assert!(v.handle_crossterm(mouse_up(4, deny_y)).is_none());
    assert_eq!(v.permission.as_ref().map(|state| state.selected), Some(2));
    assert!(v.handle_crossterm(mouse_down(4, session_y)).is_none());
    assert!(v.handle_crossterm(mouse_up(4, session_y)).is_none());
    assert_eq!(v.permission.as_ref().map(|state| state.selected), Some(1));
    assert!(v.handle_crossterm(mouse_down(4, session_y)).is_none());
    assert!(matches!(
        v.handle_crossterm(mouse_up(4, session_y)),
        Some(InputEvent::Line(s)) if s == "a"
    ));
}

#[test]
fn permission_mouse_submission_requires_visible_context() {
    for (idx, submit) in [(0, "y"), (1, "a"), (2, "n"), (3, "c")] {
        let mut v = TuiView::headless_for_test(20, 6);
        v.set_permission_ask(Some(("bash", "critical command context")));
        v.draw().expect("tiny permission card");
        assert!(buffer_has(&v, "Resize"));
        assert_eq!(permission_overlay::unavailable_hint(&v), Some("Resize"));
        for _ in 0..idx {
            assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        }
        v.draw().expect("scrolled tiny permission card");
        let (_, hit) = v
            .geometry
            .card_layout
            .as_ref()
            .expect("permission card")
            .row_hits
            .iter()
            .find(|(option, _)| *option == idx)
            .copied()
            .expect("permission option");

        assert!(v.handle_crossterm(mouse_down(hit.x, hit.y)).is_none());
        assert!(v.handle_crossterm(mouse_up(hit.x, hit.y)).is_none());
        assert!(v.handle_crossterm(mouse_down(hit.x, hit.y)).is_none());
        let result = v.handle_crossterm(mouse_up(hit.x, hit.y));
        if idx == 2 {
            assert!(matches!(result, Some(InputEvent::Line(line)) if line == "n"));
        } else {
            assert!(
                result.is_none(),
                "option {idx} must not approve a command hidden by the tiny layout: {result:?}"
            );
            assert!(v.permission.is_some());

            v.test_backend_mut().resize(80, 24);
            v.handle_crossterm(Event::Resize(80, 24));
            v.draw().expect("resized permission card");
            assert!(buffer_has(&v, "critical command context"));
            let (_, hit) = v
                .geometry
                .card_layout
                .as_ref()
                .expect("permission card")
                .row_hits
                .iter()
                .find(|(option, _)| *option == idx)
                .copied()
                .expect("permission option");
            assert!(v.handle_crossterm(mouse_down(hit.x, hit.y)).is_none());
            assert!(v.handle_crossterm(mouse_up(hit.x, hit.y)).is_none());
            assert!(v.handle_crossterm(mouse_down(hit.x, hit.y)).is_none());
            let resized_submit = v.handle_crossterm(mouse_up(hit.x, hit.y));
            if submit == "c" {
                assert!(resized_submit.is_none());
                assert!(v.permission.as_ref().is_some_and(|p| p.guidance_active));
            } else {
                assert!(matches!(resized_submit, Some(InputEvent::Line(line)) if line == submit));
            }
        }
    }
}

#[tokio::test]
async fn approval8b_keycap_is_not_copy_text() {
    let clipboard = MemoryClipboard::new();
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_clipboard(Arc::clone(&clipboard) as Arc<dyn Clipboard>);
    v.set_permission_ask(Some(("bash", "echo ok")));
    v.draw().unwrap();
    let row = find_row(&v, "3. Deny").unwrap();
    let footer = v.geometry.card_layout.as_ref().unwrap().footer;
    let x = footer.right() - 3;
    assert!(buffer_row_in(&v, footer, row).ends_with("[n]"));
    let now = Instant::now();
    for expected in [None, Some(InputEvent::Line("n".into()))] {
        assert_eq!(v.handle_crossterm_at(mouse_down(x, row), now), None);
        assert_eq!(v.handle_crossterm_at(mouse_up(x, row), now), expected);
        assert_eq!(v.permission.as_ref().unwrap().selected, 2);
    }
    v.draw().unwrap();
    select_permission_body(&mut v, x, x + 2, row);
    let copy = || key_mod(KeyCode::Char('c'), KeyModifiers::SUPER);
    v.handle_crossterm(copy());
    v.tick(Instant::now());
    assert!(clipboard.texts().is_empty());
    v.draw().unwrap();
    select_permission_body(&mut v, footer.x + 7, x + 2, row);
    v.draw().unwrap();
    for col in x..=x + 2 {
        assert!(!v.test_backend().buffer()[(col, row)]
            .modifier
            .contains(Modifier::REVERSED));
    }
    assert_eq!(v.handle_crossterm(copy()), None);
    wait_clipboard(&mut v, &clipboard, 1).await;
    assert_eq!(clipboard.texts(), ["Deny"]);
}

#[test]
fn approval8b_details_follow_expandable_content() {
    for lines in [30, 6] {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_permission_ask(Some(("bash", &"echo ok\n".repeat(lines))));
        v.draw().unwrap();
        let footer = buffer_row(&v, footer_row(&v));
        assert!(footer.contains("Ctrl+F details"));
        if lines == 30 {
            assert!(footer.contains("PgUp/PgDn"), "{footer}");
        }
        v.handle_crossterm(key_mod(KeyCode::Char('f'), KeyModifiers::CONTROL));
        v.draw().unwrap();
        let footer = buffer_row(&v, footer_row(&v));
        assert!(footer.contains("Ctrl+F less"), "{footer}");
        assert_eq!(footer.contains("PgUp/PgDn"), lines == 30, "{footer}");
    }
}

#[test]
fn approval8b_complete_mcp_arguments_need_no_expansion() {
    let mut v = TuiView::headless_for_test(80, 24);
    let args = format!(r#"{{"q":"{}"}}"#, "x".repeat(66));
    show_echo_approval(&mut v, &args);
    v.draw().unwrap();
    assert!(!card_has(&v, "Ctrl-F to expand"));
    assert_eq!(
        buffer_row(&v, footer_row(&v)).trim(),
        "↑↓ select · Enter confirm · Esc deny"
    );
    let long_key = format!(r#"{{"{}":"ok"}}"#, "k".repeat(80));
    show_echo_approval(&mut v, &long_key);
    v.draw().unwrap();
    assert!(card_has(&v, r#""ok""#));
    assert!(!card_has(&v, "Ctrl-F to expand"));
    assert_eq!(
        buffer_row(&v, footer_row(&v)).trim(),
        "↑↓ select · Enter confirm · Esc deny"
    );
    let longer = format!(r#"{{"q":"{}"}}"#, "x".repeat(200));
    show_echo_approval(&mut v, &longer);
    v.draw().unwrap();
    assert!(card_has(&v, "Ctrl-F to expand"));
    assert!(buffer_row(&v, footer_row(&v)).contains("Ctrl+F details"));
    v.handle_crossterm(key_mod(KeyCode::Char('f'), KeyModifiers::CONTROL));
    v.draw().unwrap();
    assert!(buffer_row(&v, footer_row(&v)).contains("Ctrl+F less"));
}

#[test]
fn approval8b_unavailable_hints() {
    for (w, h) in [(40, 12), (55, 14)] {
        let mut v = TuiView::headless_for_test(w, h);
        show_echo_preview(&mut v, r#"{"q":"     "#, true);
        v.draw().unwrap();
        assert!(card_has(&v, "Incomplete arguments"));
        assert_eq!(buffer_row(&v, footer_row(&v)).trim(), "n/Esc deny");
        assert_eq!(v.handle_crossterm(key('y')), None);
        assert!(!card_has(&v, "[y]"));
    }
}

#[tokio::test]
async fn mouse_drag_keeps_permission_selection_until_copy_key() {
    let clipboard = MemoryClipboard::new();
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_clipboard(Arc::clone(&clipboard) as Arc<dyn Clipboard>);
    v.set_permission_ask(Some(("bash", "echo alpha beta gamma")));
    v.draw().expect("initial draw");

    let body = v
        .geometry
        .card_layout
        .as_ref()
        .expect("permission card")
        .body;
    let row = body.y;
    assert!(buffer_row(&v, row).contains("echo alpha beta gamma"));
    let row_text = buffer_row(&v, row);
    let start = UnicodeWidthStr::width(&row_text[..row_text.find("alpha beta").unwrap()]) as u16;
    let end = start + "alpha beta".len() as u16 - 1;

    assert!(v.handle_crossterm(mouse_down(start, row)).is_none());
    assert!(v.permission_text_selection.is_some());
    assert!(v.handle_crossterm(mouse_drag(end, row)).is_none());
    assert!(
        v.permission_text_selection
            .as_ref()
            .is_some_and(|state| state.selection.is_some()),
        "permission drag must create an active text selection"
    );
    v.draw().expect("selection draw");
    for col in start..=end {
        assert!(
            v.test_backend().buffer()[(col, row)]
                .modifier
                .contains(Modifier::REVERSED),
            "selected permission cell {col} must be highlighted\n{}",
            v.test_backend()
        );
    }

    assert!(v.handle_crossterm(mouse_up(end, row)).is_none());
    assert!(
        v.permission_text_selection
            .as_ref()
            .is_some_and(|state| state.selection.is_some()),
        "mouse-up must keep the card selection for Cmd/Ctrl+C"
    );
    v.tick(Instant::now());
    assert!(
        clipboard.texts().is_empty(),
        "selecting must not auto-copy: {:?}",
        clipboard.texts()
    );
    assert!(
        !buffer_has(&v, "Copied selection"),
        "selecting must not toast a copy\n{}",
        v.test_backend()
    );
    v.draw().expect("kept selection");
    for col in start..=end {
        assert!(
            v.test_backend().buffer()[(col, row)]
                .modifier
                .contains(Modifier::REVERSED),
            "kept permission cell {col} must stay highlighted\n{}",
            v.test_backend()
        );
    }

    assert!(v
        .handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL))
        .is_none());
    wait_clipboard(&mut v, &clipboard, 1).await;
    assert_eq!(clipboard.texts(), vec!["alpha beta".to_string()]);
    assert!(buffer_has(&v, "Copied selection"));
    assert!(
        v.permission_text_selection.is_some(),
        "copy must leave the selection in place"
    );

    v.draw().expect("option draw");
    let card = v.geometry.card_layout.as_ref().expect("permission card");
    let option_row = card
        .row_hits
        .iter()
        .find(|(idx, _)| *idx == 1)
        .expect("session option")
        .1
        .y;
    let option_start = card.footer.x + UnicodeWidthStr::width("(○) 2. ") as u16;
    let option_end = option_start + UnicodeWidthStr::width("Allow for this session") as u16 - 1;
    select_permission_body(&mut v, option_start, option_end, option_row);
    assert!(v
        .handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::SUPER))
        .is_none());
    wait_clipboard(&mut v, &clipboard, 2).await;
    assert_eq!(
        clipboard.texts(),
        vec![
            "alpha beta".to_string(),
            "Allow for this session".to_string()
        ]
    );
}

#[test]
fn permission_selection_starts_from_row_padding() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_permission_ask(Some(("bash", "echo alpha")));
    v.draw().expect("initial draw");
    let body = v
        .geometry
        .card_layout
        .as_ref()
        .expect("permission card")
        .body;
    let padding = body.right().saturating_sub(1);
    let start = body.x;
    assert!(
        padding > start + UnicodeWidthStr::width("echo alpha") as u16,
        "test needs empty cells after the summary"
    );

    assert!(v.handle_crossterm(mouse_down(padding, body.y)).is_none());
    assert!(
        v.permission_text_selection.is_some(),
        "mousedown on row padding must start a card selection"
    );
    assert!(v.handle_crossterm(mouse_drag(start, body.y)).is_none());
    assert!(v.handle_crossterm(mouse_up(start, body.y)).is_none());
    assert!(
        v.permission_text_selection
            .as_ref()
            .is_some_and(|state| state.selection.is_some()),
        "dragging from padding onto the summary must keep the selection"
    );
}

#[tokio::test]
async fn permission_drag_after_click_does_not_submit_as_double_click() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_permission_ask(Some(("bash", "echo")));
    v.draw().expect("initial draw");
    let row = find_row(&v, "Allow for this session").expect("session option");
    let start = v
        .geometry
        .card_layout
        .as_ref()
        .expect("permission card")
        .footer
        .x
        + 2;

    assert!(v.handle_crossterm(mouse_down(start, row)).is_none());
    assert!(v.handle_crossterm(mouse_up(start, row)).is_none());
    assert!(v.handle_crossterm(mouse_down(start, row)).is_none());
    assert!(v.handle_crossterm(mouse_drag(start + 8, row)).is_none());
    assert!(v.handle_crossterm(mouse_up(start + 8, row)).is_none());
    assert_eq!(v.permission.as_ref().map(|state| state.selected), Some(1));
}

#[test]
fn permission_drag_from_option_padding_does_not_submit_as_double_click() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_permission_ask(Some(("bash", "echo")));
    v.draw().expect("initial draw");
    let card = v.geometry.card_layout.as_ref().expect("permission card");
    let row = card
        .row_hits
        .iter()
        .find(|(idx, _)| *idx == 1)
        .expect("session option")
        .1
        .y;
    let padding = card.footer.right().saturating_sub(1);

    assert!(v.handle_crossterm(mouse_down(padding, row)).is_none());
    assert!(v.handle_crossterm(mouse_up(padding, row)).is_none());
    assert!(v.handle_crossterm(mouse_down(padding, row)).is_none());
    assert!(v
        .handle_crossterm(mouse_drag(padding.saturating_sub(1), row))
        .is_none());
    assert!(v
        .handle_crossterm(mouse_up(padding.saturating_sub(1), row))
        .is_none());
    assert_eq!(v.permission.as_ref().map(|state| state.selected), Some(1));
}

#[test]
fn moving_permission_option_clears_active_card_text_selection() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_permission_ask(Some(("bash", "echo alpha beta")));
    v.draw().expect("initial draw");
    let body = v
        .geometry
        .card_layout
        .as_ref()
        .expect("permission card")
        .body;
    let start = body.x + UnicodeWidthStr::width("echo ") as u16;

    assert!(v.handle_crossterm(mouse_down(start, body.y)).is_none());
    assert!(v.handle_crossterm(mouse_drag(start + 4, body.y)).is_none());
    assert!(v.permission_text_selection.is_some());
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert!(v.permission_text_selection.is_none());
}

#[test]
fn turn_end_clears_active_permission_text_selection() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_permission_ask(Some(("bash", "echo alpha beta")));
    v.draw().expect("initial draw");
    let body = v
        .geometry
        .card_layout
        .as_ref()
        .expect("permission card")
        .body;
    let start = body.x + UnicodeWidthStr::width("echo ") as u16;

    assert!(v.handle_crossterm(mouse_down(start, body.y)).is_none());
    assert!(v.handle_crossterm(mouse_drag(start + 4, body.y)).is_none());
    assert!(v.permission_text_selection.is_some());

    v.apply_event(&SessionEvent::TurnEnded {
        report: None,
        prompt_id: "p1".into(),
        outcome: shell::TurnOutcome::Completed {
            final_text: String::new(),
        },
    });
    assert!(v.permission.is_none());
    assert!(v.permission_text_selection.is_none());
    assert!(v.permission_press.is_none());
    assert!(v.last_permission_click.is_none());
}

#[test]
fn permission_bash_preserves_syntax_colors() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_permission_ask(Some(("bash", "printf '%s' \"hello\"")));
    v.draw().unwrap();
    let layout = v.geometry.card_layout.as_ref().unwrap();
    let buf = v.test_backend().buffer();
    let mut colors = std::collections::HashSet::new();
    for y in layout.body.y..layout.body.bottom() {
        for x in layout.body.x..layout.body.right() {
            let cell = &buf[(x, y)];
            if !cell.symbol().trim().is_empty() {
                colors.insert(cell.fg);
            }
        }
    }
    assert!(
        colors.len() > 1,
        "command rendered in one color: {colors:?}"
    );
}

#[test]
fn permission_long_command_can_expand() {
    let mut v = TuiView::headless_for_test(80, 32);
    let command = (0..16)
        .map(|i| format!("echo row{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    v.set_permission_ask(Some(("bash", &command)));
    v.draw().unwrap();
    assert!(buffer_has(&v, "Ctrl-F"));
    let before = v.geometry.card_layout.as_ref().unwrap().body.height;
    v.handle_crossterm(Event::Key(KeyEvent::new(
        KeyCode::Char('f'),
        KeyModifiers::CONTROL,
    )));
    v.draw().unwrap();
    assert!(v.geometry.card_layout.as_ref().unwrap().body.height > before);
    assert!(buffer_has(&v, "Allow for this session"));
}

#[test]
fn permission_copy_does_not_add_newlines_at_soft_wraps() {
    let mut v = TuiView::headless_for_test(24, 30);
    v.set_permission_ask(Some(("bash", "echo abcdefghijklmnopqrstuvwxyz")));
    v.draw().unwrap();
    let layout = v.geometry.card_layout.as_ref().unwrap();
    let (area, lines) = permission_overlay::selectable_lines(&v).unwrap();
    let row = (layout.body.y + 1 - area.y) as usize;
    assert!(matches!(
        lines[row].as_ref().unwrap().joiner,
        SelectionJoiner::Space | SelectionJoiner::Empty
    ));
}

#[test]
fn permission_edit_preview_is_visible_above_compact_card() {
    let mut v = TuiView::headless_for_test(100, 30);
    let mut preview = tools::PermissionPreview {
        requirement: Default::default(),
        source_agent_id: None,
        execution_owner: None,
        source_agent_path: None,
        source_session_id: None,
        classifier_reason: None,
        call_id: "edit-ui".into(),
        summary: "src/main.rs".into(),
        display: Some(tools::ToolDisplayData::Edit(tools::EditDisplay {
            path: "src/main.rs".into(),
            kind: tools::EditKind::Update,
            prior_existence_unknown: false,
            additions: 1,
            deletions: 1,
            line_count: None,
            preview: None,
            hunks: vec![tools::DiffHunk {
                header: "@@ -1 +1 @@".into(),
                lines: vec![
                    tools::DiffLine {
                        old_line: Some(1),
                        new_line: None,
                        kind: tools::DiffLineKind::Delete,
                        text: "old_value".into(),
                    },
                    tools::DiffLine {
                        old_line: None,
                        new_line: Some(1),
                        kind: tools::DiffLineKind::Insert,
                        text: "new_value".into(),
                    },
                ],
            }],
        })),
    };
    v.set_permission_preview("edit_file", &preview);
    v.draw().unwrap();
    let layout = v.geometry.card_layout.as_ref().unwrap();
    let preview_y = find_row(&v, "new_value").expect("pending diff visible");
    assert!(preview_y < layout.outer.y);
    assert!(buffer_has(&v, "src/main.rs  ·  Not applied"));
    assert!(!buffer_has(&v, "+++ src/main.rs"));
    let text = buffer_row(&v, preview_y);
    let x = UnicodeWidthStr::width(&text[..text.find("new_value").unwrap()]) as u16;
    v.begin_text_selection(x, preview_y);
    v.update_text_selection(x + 8, preview_y);
    assert!(v.transcript_selection().is_some());
    if let Some(tools::ToolDisplayData::Edit(edit)) = &mut preview.display {
        edit.hunks[0].lines.extend((2..60).map(|i| tools::DiffLine {
            old_line: None,
            new_line: Some(i),
            kind: tools::DiffLineKind::Insert,
            text: format!("long_diff_{i}"),
        }));
    }
    let mut v = TuiView::headless_for_test(100, 30);
    v.set_permission_preview("edit_file", &preview);
    v.draw().unwrap();
    assert!(card_has(&v, "old_value"));
    assert!(find_row_in(&v, v.geometry.transcript_area, "old_value").is_none());
    for _ in 0..10 {
        v.handle_crossterm(key_code(KeyCode::PageUp));
    }
    v.draw().unwrap();
    assert!(find_row_in(&v, v.geometry.transcript_area, "old_value").is_some());
    assert!(
        !v.follow,
        "Edit permission must allow inspecting scrollback"
    );
    v.permission_resolved(false);
    assert!(v.transcript.entries().iter().any(|entry| matches!(
        entry,
        TranscriptEntry::Tool {
            status: ToolStatus::Denied,
            collapsed: false,
            ..
        }
    )));
}

#[test]
fn permission_transcript_viewport_shrinks_only_for_edit_preview() {
    let mut bash = TuiView::headless_for_test(100, 30);
    bash.set_permission_ask(Some(("bash", "echo hi")));
    bash.draw().unwrap();
    let bash_card = bash.geometry.card_layout.as_ref().unwrap().outer;
    assert!(
        bash_card.y >= bash.geometry.transcript_area.y
            && bash_card.bottom() <= bash.geometry.transcript_area.bottom(),
        "bash permission overlays the transcript"
    );

    let mut plain = TuiView::headless_for_test(100, 30);
    plain.set_permission_ask(Some(("edit_file", "src/main.rs")));
    plain.draw().unwrap();
    let plain_card = plain.geometry.card_layout.as_ref().unwrap().outer;
    assert!(
        plain_card.y >= plain.geometry.transcript_area.y
            && plain_card.bottom() <= plain.geometry.transcript_area.bottom(),
        "edit_file without edit_preview must overlay, not shrink the transcript\n{}",
        plain.test_backend()
    );

    let preview = tools::PermissionPreview {
        requirement: Default::default(),
        source_agent_id: None,
        execution_owner: None,
        source_agent_path: None,
        source_session_id: None,
        classifier_reason: None,
        call_id: "edit-ui".into(),
        summary: "src/main.rs".into(),
        display: Some(tools::ToolDisplayData::Edit(tools::EditDisplay {
            path: "src/main.rs".into(),
            kind: tools::EditKind::Update,
            prior_existence_unknown: false,
            additions: 1,
            deletions: 1,
            line_count: None,
            preview: None,
            hunks: vec![tools::DiffHunk {
                header: "@@ -1 +1 @@".into(),
                lines: vec![tools::DiffLine {
                    old_line: None,
                    new_line: Some(1),
                    kind: tools::DiffLineKind::Insert,
                    text: "new_value".into(),
                }],
            }],
        })),
    };
    let mut edit = TuiView::headless_for_test(100, 30);
    edit.set_permission_preview("edit_file", &preview);
    edit.draw().unwrap();
    let card = edit.geometry.card_layout.as_ref().unwrap().outer;
    assert_eq!(
        edit.geometry.transcript_area.bottom(),
        card.y,
        "edit preview must leave the pending diff in an uncovered transcript viewport"
    );
}

#[test]
fn permission_collapsed_bash_keeps_command_when_description_is_long() {
    let mut v = TuiView::headless_for_test(80, 32);
    v.set_permission_preview(
        "bash",
        &tools::PermissionPreview {
            requirement: Default::default(),
            source_agent_id: None,
            execution_owner: None,
            source_agent_path: None,
            source_session_id: None,
            classifier_reason: None,
            call_id: "bash-1".into(),
            summary: (0..8)
                .map(|i| format!("desc-line-{i}"))
                .collect::<Vec<_>>()
                .join("\n"),
            display: Some(tools::ToolDisplayData::Execute(tools::ExecuteDisplay {
                command: "unique-approved-command".into(),
                task_id: None,
                terminal_id: None,
            })),
        },
    );
    v.draw().unwrap();
    let body = v
        .geometry
        .card_layout
        .as_ref()
        .expect("permission card")
        .body;
    let in_card_body = |v: &TuiView, needle: &str| {
        (body.y..body.y.saturating_add(body.height)).any(|y| buffer_row(v, y).contains(needle))
    };
    assert!(
        in_card_body(&v, "unique-approved-command"),
        "collapsed bash must keep the command being approved\n{}",
        v.test_backend()
    );
    assert!(buffer_has(&v, "Ctrl-F"));
}

#[test]
fn permission_edit_preview_jk_scroll_transcript_not_options() {
    let mut preview = tools::PermissionPreview {
        requirement: Default::default(),
        source_agent_id: None,
        execution_owner: None,
        source_agent_path: None,
        source_session_id: None,
        classifier_reason: None,
        call_id: "edit-ui".into(),
        summary: "src/main.rs".into(),
        display: Some(tools::ToolDisplayData::Edit(tools::EditDisplay {
            path: "src/main.rs".into(),
            kind: tools::EditKind::Update,
            prior_existence_unknown: false,
            additions: 1,
            deletions: 1,
            line_count: None,
            preview: None,
            hunks: vec![tools::DiffHunk {
                header: "@@ -1 +1 @@".into(),
                lines: vec![
                    tools::DiffLine {
                        old_line: Some(1),
                        new_line: None,
                        kind: tools::DiffLineKind::Delete,
                        text: "old_value".into(),
                    },
                    tools::DiffLine {
                        old_line: None,
                        new_line: Some(1),
                        kind: tools::DiffLineKind::Insert,
                        text: "new_value".into(),
                    },
                ],
            }],
        })),
    };
    if let Some(tools::ToolDisplayData::Edit(edit)) = &mut preview.display {
        edit.hunks[0].lines.extend((2..60).map(|i| tools::DiffLine {
            old_line: None,
            new_line: Some(i),
            kind: tools::DiffLineKind::Insert,
            text: format!("long_diff_{i}"),
        }));
    }
    let mut v = TuiView::headless_for_test(100, 30);
    v.set_permission_preview("edit_file", &preview);
    v.draw().unwrap();
    for _ in 0..10 {
        v.handle_crossterm(key_code(KeyCode::PageUp));
    }
    v.draw().unwrap();
    let scroll_before = v.scroll;
    let page = v.page.max(1) as usize;
    assert!(
        page > 1,
        "edit preview transcript page must be large enough to distinguish line vs page scroll"
    );
    assert_eq!(v.permission.as_ref().map(|state| state.selected), Some(0));
    assert!(v.handle_crossterm(key('j')).is_none());
    assert_eq!(v.permission.as_ref().map(|state| state.selected), Some(0));
    assert_eq!(
        v.scroll,
        scroll_before + 1,
        "j must scroll the pending diff by one line, not a full page ({page})"
    );
    let scroll_after_j = v.scroll;
    assert!(v.handle_crossterm(key('k')).is_none());
    assert_eq!(v.permission.as_ref().map(|state| state.selected), Some(0));
    assert_eq!(v.scroll, scroll_before);
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert_eq!(v.permission.as_ref().map(|state| state.selected), Some(0));
    assert_eq!(v.scroll, scroll_after_j);
    v.draw().unwrap();
    for _ in 0..64 {
        if card_has(&v, "long_diff_59") {
            break;
        }
        assert!(v.handle_crossterm(key_code(KeyCode::PageDown)).is_none());
        v.draw().unwrap();
        assert_eq!(v.scroll, scroll_after_j);
    }
    assert!(card_has(&v, "long_diff_59"));
    assert!(v.handle_crossterm(key_code(KeyCode::PageDown)).is_none());
    assert_eq!(v.permission.as_ref().map(|state| state.selected), Some(0));
    assert_eq!(
        v.scroll,
        scroll_after_j + page,
        "PageDown must keep paging the transcript"
    );
}

#[test]
fn page_up_scrolls_during_permission_overlay() {
    let mut v = TuiView::headless_for_test(80, 24);
    for i in 0..40 {
        v.echo_user(&format!("line {i}"));
    }
    let _ = v.draw();
    assert!(v.follow);
    let summary = (0..20)
        .map(|i| format!("perm-body-{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    v.set_permission_ask(Some(("edit_file", &summary)));
    let _ = v.draw();
    assert_eq!(
        v.permission.as_ref().map(|state| state.body_scroll),
        Some(0)
    );
    assert!(v.handle_crossterm(key_code(KeyCode::PageDown)).is_none());
    assert!(
        v.follow,
        "permission card page keys must not hit the transcript"
    );
    let scrolled = v.permission.as_ref().map(|state| state.body_scroll);
    assert!(
        scrolled.unwrap_or(0) > 0,
        "PageDown should scroll card body"
    );
    assert!(v.handle_crossterm(key_code(KeyCode::PageUp)).is_none());
    assert!(v.follow);
    assert_eq!(
        v.permission.as_ref().map(|state| state.body_scroll),
        Some(0)
    );
    assert_eq!(v.handle_crossterm(key('y')), None, "page not yet painted");
    v.draw().unwrap();
    assert!(matches!(
        v.handle_crossterm(key('y')),
        Some(InputEvent::Line(s)) if s == "y"
    ));
}

#[tokio::test]
async fn approval_boundary_routes_only_edits_to_the_live_draft() {
    use crate::session_ui::{queue_permission_ask, TerminalEventCapture};
    let (host, mut asks) = crate::permission_ui::InteractivePermission::pair();
    let mut rt = crate::session_ui_tests::test_runtime();
    rt.permission = host.clone();
    let mut v = TuiView::headless_for_test(92, 26);
    let mut reader = TerminalEventCapture::default();
    let mut pending = Box::pin(host.request("bash", "git status", None));
    let ask = tokio::select! {
        ask = asks.recv() => ask.unwrap(),
        _ = &mut pending => panic!("must prompt"),
    };
    let id = ask.prompt_id;
    type_chars(&mut v, "draft-abcdef");
    let g = reader.capture(key('g'), None);
    queue_permission_ask(&mut rt, &mut v, ask);
    assert!(g.route(&rt, &mut v).is_none());
    v.draw().unwrap();
    rt.publish_presented_permission(&v);
    for event in [
        key('h'),
        key('y'),
        Event::Paste("中文".into()),
        key_code(KeyCode::Tab),
        key_enter(),
        key_code(KeyCode::Esc),
    ] {
        assert!(reader.capture(event, None).route(&rt, &mut v).is_none());
    }
    assert!(reader
        .capture(key('z'), Some(uuid::Uuid::now_v7()))
        .route(&rt, &mut v)
        .is_none());
    assert!(reader
        .capture(key('a'), Some(id))
        .route(&rt, &mut v)
        .is_none());
    assert_eq!(v.input.buffer(), "draft-abcdefghy中文a");
    assert!(v.editing_permission_draft());
    assert!(reader
        .capture(key_code(KeyCode::Tab), Some(id))
        .route(&rt, &mut v)
        .is_none());
    assert!(reader.capture(key('y'), None).route(&rt, &mut v).is_none());
    assert_eq!(v.input.buffer(), "draft-abcdefghy中文a");
    assert!(reader
        .capture(key('n'), Some(id))
        .route(&rt, &mut v)
        .is_some());
    rt.active_ask.take().unwrap().cancel();
}

#[test]
fn approval_boundary_preserves_setup_fields_without_submitting() {
    for open in [
        OverlayOpen::Mcps { servers: vec![] },
        OverlayOpen::Skills { items: vec![] },
    ] {
        let mut v = TuiView::headless_for_test(92, 26);
        v.overlay(OverlayCommand::Open(open));
        v.handle_crossterm(key_enter());
        for prefix in ["ke", "https://example.org/ke"] {
            v.handle_crossterm(Event::Paste(prefix.into()));
            v.set_permission_ask(Some(("bash", "git status")));
            v.draw().unwrap();
            assert_eq!(v.handle_crossterm(key('y')), None);
            assert_eq!(v.handle_crossterm(key_enter()), None);
            v.draw().unwrap();
            assert!(
                buffer_has(&v, "Tab review approval"),
                "{}",
                v.test_backend()
            );
            v.handle_crossterm(key_code(KeyCode::Tab));
            assert_eq!(
                v.handle_crossterm(key('n')),
                Some(InputEvent::Line("n".into()))
            );
            v.permission_resolved(false);
            v.draw().unwrap();
            assert!(
                buffer_has(&v, &format!("{prefix}y")),
                "{}",
                v.test_backend()
            );
            assert_eq!(v.handle_crossterm(key_enter()), None);
        }
        v.draw().unwrap();
        assert!(buffer_has(&v, "Review before saving"));
    }
}

#[test]
fn approval_boundary_preserves_settings_search_without_authorizing() {
    let mut v = TuiView::headless_for_test(92, 26);
    v.overlay(OverlayCommand::Open(OverlayOpen::Settings {
        snapshot: sample_snapshot(),
    }));
    type_chars(&mut v, "/ke");
    v.set_permission_ask(Some(("bash", "git status")));
    v.draw().unwrap();
    assert_eq!(v.handle_crossterm(key('y')), None);
    assert_eq!(v.handle_crossterm(key_enter()), None);
    assert_eq!(v.overlays.modal_list.query, "key");
    v.draw().unwrap();
    assert!(
        buffer_has(&v, "Tab review approval"),
        "{}",
        v.test_backend()
    );
    v.handle_crossterm(key_code(KeyCode::Tab));
    v.draw().unwrap();
    assert_eq!(
        v.handle_crossterm(key('n')),
        Some(InputEvent::Line("n".into()))
    );
    v.permission_resolved(false);
    v.draw().unwrap();
    assert!(buffer_has(&v, "search: key"), "{}", v.test_backend());
}

#[test]
fn approval_boundary_preserves_startup_model_search() {
    use crate::settings_menu::SettingChoice;
    let mut v = TuiView::headless_for_test(92, 26);
    let mut snapshot = sample_snapshot();
    snapshot.startup_choices.push("key-model".into());
    v.overlay(OverlayCommand::Open(OverlayOpen::Settings { snapshot }));
    type_chars(&mut v, "/startup");
    v.handle_crossterm(key_code(KeyCode::Down));
    v.handle_crossterm(key_enter());
    type_chars(&mut v, "ke");
    v.set_permission_ask(Some(("bash", "git status")));
    v.draw().unwrap();
    assert_eq!(v.handle_crossterm(key('y')), None);
    assert_eq!(v.handle_crossterm(key_enter()), None);
    v.draw().unwrap();
    assert!(buffer_has(&v, "Tab review approval · Search key"));
    v.handle_crossterm(key_code(KeyCode::Tab));
    assert_eq!(
        v.handle_crossterm(key('n')),
        Some(InputEvent::Line("n".into()))
    );
    v.permission_resolved(false);
    v.draw().unwrap();
    assert!(buffer_has(&v, "Search: key"));
    assert_eq!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::SelectSetting(SettingChoice::StartupModel(
            "key-model".into()
        )))
    );
}

#[test]
fn approval_boundary_preserves_threshold_input() {
    use crate::settings_menu::SettingChoice;
    let mut v = TuiView::headless_for_test(92, 26);
    v.overlay(OverlayCommand::Open(OverlayOpen::Settings {
        snapshot: sample_snapshot(),
    }));
    type_chars(&mut v, "/threshold");
    v.handle_crossterm(key_code(KeyCode::Down));
    v.handle_crossterm(key_enter());
    type_chars(&mut v, "83");
    v.set_permission_ask(Some(("bash", "git status")));
    v.draw().unwrap();
    assert_eq!(v.handle_crossterm(key_enter()), None);
    assert_eq!(v.handle_crossterm(key_code(KeyCode::Backspace)), None);
    assert_eq!(v.handle_crossterm(Event::Paste("1".into())), None);
    v.draw().unwrap();
    assert!(buffer_has(&v, "Tab review approval · Threshold 81"));
    v.handle_crossterm(key_code(KeyCode::Tab));
    assert_eq!(
        v.handle_crossterm(key('n')),
        Some(InputEvent::Line("n".into()))
    );
    v.permission_resolved(false);
    assert_eq!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::SelectSetting(SettingChoice::Threshold(81)))
    );
}

#[test]
fn approval_boundary_accepts_shortcuts_when_only_diagnostics_fit() {
    for (width, height, expand) in [(56, 15, false), (80, 17, true)] {
        let mut v = TuiView::headless_for_test(width, height);
        v.begin_turn();
        let mut preview = tools::PermissionPreview::new("check", "git status --short");
        preview.requirement = tools::PermissionRequirement::Once;
        preview.execution_owner = Some(protocol::ExecutionOwner {
            session_id: "root".into(),
            executor_id: Some("root".into()),
            turn_id: Some("turn".into()),
        });
        preview.display = Some(tools::ToolDisplayData::Execute(tools::ExecuteDisplay {
            command: "git status --short".into(),
            terminal_id: None,
            task_id: None,
        }));
        preview.classifier_reason = Some(format!(
            "structured approval classifier request failed (endpoint-123/model)\n{}",
            "Additional warning.\n".repeat(12)
        ));
        v.set_permission_preview("bash", &preview);
        v.draw().unwrap();
        if expand {
            v.handle_crossterm(key_code(KeyCode::Right));
            v.draw().unwrap();
        }
        let layout = v.geometry.card_layout.as_ref().unwrap();
        assert!(layout.body.height > 0);
        assert!(card_has(&v, "$ git status --short"), "{}", v.test_backend());
        v.handle_crossterm(key_code(KeyCode::PageDown));
        v.draw().unwrap();
        assert!(
            card_has(&v, "Additional warning.") && !card_has(&v, "git status"),
            "{}",
            v.test_backend()
        );
        let layout = v.geometry.card_layout.as_ref().unwrap();
        let hit = layout.row_hits[0].1;
        assert!(buffer_has(&v, "(●) 1. Allow once"));
        assert_eq!(v.handle_crossterm(mouse_down(hit.x, hit.y)), None);
        assert_eq!(v.handle_crossterm(mouse_up(hit.x, hit.y)), None);
        assert_eq!(v.handle_crossterm(mouse_down(hit.x, hit.y)), None);
        assert_eq!(
            v.handle_crossterm(mouse_up(hit.x, hit.y)),
            Some(InputEvent::Line("y".into()))
        );
        for event in [key('y'), key('1'), key_enter()] {
            assert_eq!(
                v.handle_crossterm(event),
                Some(InputEvent::Line("y".into()))
            );
        }
        let queued = Instant::now();
        v.handle_crossterm(key_code(KeyCode::PageUp));
        assert_eq!(v.handle_crossterm(key_enter()), None);
        v.draw().unwrap();
        assert!(card_has(&v, "git status"), "{}", v.test_backend());
        assert!(!buffer_has(&v, "PgDn review"));
        for event in [key_enter(), key('y'), key('1')] {
            assert_eq!(v.handle_crossterm_at(event, queued), None);
        }
        assert_eq!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::Line("y".into()))
        );
        v.handle_crossterm(key_code(KeyCode::PageUp));
        v.draw().unwrap();
        assert_eq!(
            v.handle_crossterm(key('y')),
            Some(InputEvent::Line("y".into()))
        );
        assert_eq!(
            v.handle_crossterm(key_code(KeyCode::Esc)),
            Some(InputEvent::Line("n".into()))
        );
    }
}

#[test]
fn permission_keeps_draft_until_explicit_review() {
    let mut v = TuiView::headless_for_test(92, 26);
    type_chars(&mut v, "check m");
    v.set_permission_ask(Some(("bash", "git status --short")));
    v.draw().unwrap();
    assert!(
        buffer_has(&v, "Tab review approval"),
        "{}",
        v.test_backend()
    );
    assert!(!buffer_has(&v, "●"));
    for c in "y a1nc".chars() {
        assert_eq!(v.handle_crossterm(key(c)), None);
    }
    v.handle_crossterm(Event::Paste(" 中文".into()));
    assert_eq!(v.handle_crossterm(key_enter()), None);
    assert_eq!(v.input.buffer(), "check my a1nc 中文");
    assert!(v.permission.is_some());
    let queued = Instant::now();
    assert_eq!(v.handle_crossterm(key_code(KeyCode::Tab)), None);
    assert_eq!(v.handle_crossterm(key('y')), None);
    v.draw().unwrap();
    assert_eq!(v.handle_crossterm_at(key('a'), queued), None);
    assert!(buffer_has(&v, "↑↓ select · Enter confirm · Esc deny"));
    assert!(!buffer_has(&v, "Tab to review"));
    assert!(!buffer_has(&v, "Tab review approval"));
    assert_eq!(
        v.handle_crossterm(key('y')),
        Some(InputEvent::Line("y".into()))
    );
    v.permission_resolved(true);
    assert_eq!(v.input.buffer(), "check my a1nc 中文");
}

#[test]
fn permission_guidance_without_a_prompt_id_requires_repaint_after_escape() {
    for paint_editor in [false, true] {
        let mut v = TuiView::headless_for_test(90, 24);
        v.set_permission_ask(Some(("bash", "echo")));
        v.draw().unwrap();
        assert_eq!(v.handle_crossterm(key('c')), None);
        if paint_editor {
            v.draw().unwrap();
        }
        let queued = Instant::now();
        assert_eq!(v.handle_crossterm(key_code(KeyCode::Esc)), None);
        assert_eq!(v.handle_crossterm(key('y')), None);
        v.draw().unwrap();
        assert_eq!(v.handle_crossterm_at(key('2'), queued), None);
        assert_eq!(
            v.handle_crossterm(key('2')),
            Some(InputEvent::Line("a".into()))
        );
    }
}

#[test]
fn permission_emptying_draft_does_not_arm_shortcuts() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.handle_crossterm(key('x'));
    v.set_permission_ask(Some(("bash", "git status")));
    v.draw().unwrap();
    v.handle_crossterm(key_code(KeyCode::Backspace));
    assert_eq!(v.handle_crossterm(key_enter()), None);
    assert_eq!(v.handle_crossterm(key('a')), None);
    assert_eq!(v.input.buffer(), "a");
    let (_, hit) = v.geometry.card_layout.as_ref().unwrap().row_hits[0];
    let queued = Instant::now();
    assert_eq!(v.handle_crossterm(mouse_down(hit.x, hit.y)), None);
    assert_eq!(v.handle_crossterm(mouse_up(hit.x, hit.y)), None);
    assert_eq!(v.handle_crossterm(key_enter()), None);
    v.draw().unwrap();
    assert_eq!(v.handle_crossterm_at(key_enter(), queued), None);
    assert_eq!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::Line("y".into()))
    );
}

#[test]
fn permission_auto_diagnostics_preserve_other_warnings() {
    let mut v = TuiView::headless_for_test(80, 24);
    let mut preview = tools::PermissionPreview::new("bash", "git diff");
    preview.classifier_reason = Some(
        "Policy requires confirmation.\napproval classifier timed out (endpoint-123/model)".into(),
    );
    v.set_permission_preview("bash", &preview);
    v.draw().unwrap();
    assert!(buffer_has(&v, "Policy requires confirmation."));
    assert!(buffer_has(&v, "Automatic review timed out."));
    assert!(!buffer_has(&v, "endpoint-123"));
    v.handle_crossterm(key_mod(KeyCode::Char('f'), KeyModifiers::CONTROL));
    v.draw().unwrap();
    assert!(buffer_has(&v, "endpoint-123"));
}

#[test]
fn permission_auto_failure_keeps_diagnostics_behind_details() {
    let mut v = TuiView::headless_for_test(92, 26);
    let mut preview = tools::PermissionPreview::new("bash", "git diff --stat");
    preview.classifier_reason =
        Some("structured approval classifier request failed (endpoint-123/model)".into());
    v.set_permission_preview("bash", &preview);
    v.draw().unwrap();
    assert!(
        buffer_has(&v, "Automatic review is unavailable."),
        "{}",
        v.test_backend()
    );
    assert!(buffer_has(&v, "git diff --stat"));
    assert!(buffer_has(&v, "→ details"));
    assert!(!buffer_has(&v, "endpoint-123"));
    v.handle_crossterm(key_code(KeyCode::Right));
    v.draw().unwrap();
    assert!(buffer_has(&v, "endpoint-123/model"));
    v.handle_crossterm(key_code(KeyCode::Left));
    v.draw().unwrap();
    assert!(!buffer_has(&v, "endpoint-123"));
}

#[test]
fn paste_ignored_during_permission_overlay() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_permission_ask(Some(("bash", "echo")));
    assert!(v
        .handle_crossterm(Event::Paste("should not land\n".into()))
        .is_none());
    assert!(v.input_is_empty());
}

fn assert_permission_paste_preserves_modal_query(open: OverlayOpen, kind: OverlayKind, row: &str) {
    let mut v = TuiView::headless_for_test(80, 24);
    v.handle_crossterm(Event::Paste("draft prompt".into()));
    assert_eq!(v.overlay(OverlayCommand::Open(open)), OverlayAck::Hosted);
    type_chars(&mut v, "/rev");
    v.draw().expect("searchable modal");
    assert_eq!(v.overlays.modal_list.query, "rev");
    assert!(buffer_has(&v, row));

    v.set_permission_ask(Some(("bash", "echo hi")));
    v.draw().expect("permission over modal");
    assert!(v.overlay_open(kind));
    assert!(v.overlays.modal_chrome.popup_area.is_none());
    assert_eq!(v.handle_crossterm(key('y')), None);
    assert_eq!(v.overlays.modal_list.query, "revy");
    v.handle_crossterm(key_code(KeyCode::Backspace));
    v.handle_crossterm(key_code(KeyCode::Tab));
    assert!(v
        .handle_crossterm(Event::Paste("hidden paste".into()))
        .is_none());
    assert_eq!(v.overlays.modal_list.query, "rev");
    assert_eq!(v.input.buffer(), "draft prompt");
    assert!(v.permission.is_some());

    v.permission_resolved(false);
    v.draw().expect("restored searchable modal");
    assert!(v.overlay_open(kind));
    assert!(v.overlays.modal_chrome.popup_area.is_some());
    assert_eq!(v.overlays.modal_list.query, "rev");
    assert!(buffer_has(&v, row));
    assert!(v.handle_crossterm(Event::Paste("iew".into())).is_none());
    v.draw().expect("search resumes after permission");
    assert_eq!(v.overlays.modal_list.query, "review");
    assert_eq!(v.input.buffer(), "draft prompt");
    assert!(buffer_has(&v, row));
}

#[test]
fn permission_paste_preserves_hidden_skills_query() {
    assert_permission_paste_preserves_modal_query(
        OverlayOpen::Skills {
            items: vec![SkillsOverlayItem::Skill {
                skill: overlay_skill(true, true),
                group: SkillModalGroup::Project,
            }],
        },
        OverlayKind::Skills,
        "review",
    );
}

#[test]
fn permission_paste_preserves_hidden_mcps_query() {
    assert_permission_paste_preserves_modal_query(
        OverlayOpen::Mcps {
            servers: vec![McpsOverlayRow {
                name: "review-api".into(),
                status: McpServerStatus::Ready,
                tool_count: 1,
                last_error: None,
                tools: vec!["review".into()],
            }],
        },
        OverlayKind::Mcps,
        "review-api",
    );
}

#[test]
fn permission_paste_preserves_hidden_resume_query() {
    assert_permission_paste_preserves_modal_query(
        OverlayOpen::Resume {
            generation: 1,
            scanning: false,
            entries: vec![picker_entry(
                "/tmp/review.jsonl",
                "review session",
                "just now",
            )],
        },
        OverlayKind::Resume,
        "review session",
    );
}

#[test]
fn ctrl_r_prompt_history_respects_permission_card() {
    let mut v = TuiView::headless_for_test(80, 24);
    assert_eq!(
        v.handle_crossterm(key_mod(KeyCode::Char('r'), KeyModifiers::CONTROL)),
        None
    );
    assert!(v.overlays.prompt_history.is_some());
    type_chars(&mut v, "ke");
    v.set_permission_ask(Some(("bash", "echo")));
    v.draw().unwrap();
    assert_eq!(v.handle_crossterm(key('y')), None);
    assert_eq!(v.handle_crossterm(key_enter()), None);
    assert_eq!(v.overlays.modal_list.query, "key");
    v.handle_crossterm(key_code(KeyCode::Tab));
    assert_eq!(
        v.handle_crossterm(key('n')),
        Some(InputEvent::Line("n".into()))
    );
    v.permission_resolved(false);
    assert!(v.overlays.prompt_history.is_some());
    assert_eq!(v.overlays.modal_list.query, "key");
}

#[test]
fn permission_ctrl_f_still_toggles_expansion() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_permission_ask(Some(("bash", "echo")));
    assert!(!v.permission.as_ref().unwrap().expanded);
    v.handle_crossterm(key_mod(KeyCode::Char('f'), KeyModifiers::CONTROL));
    assert!(v.permission.as_ref().unwrap().expanded);
}

#[test]
fn permission_ctrl_a_does_not_submit_accept() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_permission_ask(Some(("bash", "echo")));
    assert!(v
        .handle_crossterm(key_mod(KeyCode::Char('a'), KeyModifiers::CONTROL))
        .is_none());
    assert!(v.permission.is_some());
}

#[test]
fn permission_ctrl_enter_does_not_confirm() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_permission_ask(Some(("bash", "echo")));
    assert!(
        v.handle_crossterm(key_mod(KeyCode::Enter, KeyModifiers::CONTROL))
            .is_none(),
        "permission Ctrl+Enter must be a noop, not confirm"
    );
    assert!(v.permission.is_some());
}

#[test]
fn permission_hides_skills_modal() {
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
    v.set_permission_ask(Some(("bash", "echo")));
    let _ = v.draw();
    assert!(v.overlay_open(OverlayKind::Skills));
    assert!(v.overlays.modal_chrome.popup_area.is_none());
    assert!(buffer_has(&v, "Run"), "{}", v.test_backend());
}

#[test]
fn set_permission_preview_closes_copy_overlay() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Copy {
        items: vec!["hello from assistant".into()],
    }));
    assert!(v.overlays.copy.is_some());
    v.set_permission_preview("edit_file", &edit_permission_preview("src/main.rs"));
    assert!(
        v.overlays.copy.is_none(),
        "edit-permission preview must close the copy overlay"
    );
}

#[test]
fn agent_permission_card_expands_to_show_the_message_tail() {
    let mut view = TuiView::headless_for_test(80, 24);
    let summary = r#"{"mode":"note","target":"/root"}"#;
    let mut preview = tools::PermissionPreview::new("agent-call", summary);
    let details = format!("{}Review only parser.rs.", "Review the tests.\n".repeat(40));
    preview.display = Some(tools::ToolDisplayData::PermissionDetails(details));
    view.set_permission_preview("send_agent_message", &preview);
    let state = view.permission.as_mut().unwrap();
    let body = |state: &crate::tui::card::PermissionCardState| {
        crate::tui::overlays::permission::body_rows(ThemePreference::Oscura, state, 60)
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let collapsed = body(state);
    assert!(collapsed.contains(summary), "{collapsed}");
    assert!(collapsed.contains("Ctrl-F to expand"));
    state.expanded = true;
    assert!(body(state).contains("Review only parser.rs."));
}

#[test]
fn set_permission_preview_sanitizes_classifier_reason() {
    let mut v = TuiView::headless_for_test(80, 24);
    let mut preview = tools::PermissionPreview::new("bash", "Allow Bash?");
    preview.classifier_reason = Some("blocked \x1b[31msecret\x1b[0m\u{2028}line".into());
    v.set_permission_preview("bash", &preview);
    let reason = v
        .permission
        .as_ref()
        .and_then(|card| card.classifier_reason.as_deref())
        .expect("classifier_reason stored on permission card");
    assert!(!reason.contains('\x1b'));
    assert!(!reason.contains('\u{2028}'));
    assert!(reason.contains("blocked"));
}

#[test]
fn set_permission_preview_closes_status_overlay() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Status {
        lines: sample_status_lines(),
    }));
    assert!(v.overlays.detail_list.is_some());
    v.set_permission_preview("edit_file", &edit_permission_preview("src/main.rs"));
    assert!(
        v.overlays.detail_list.is_none(),
        "edit-permission preview must close the status overlay"
    );
}

#[test]
fn set_permission_ask_closes_status_overlay() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Status {
        lines: sample_status_lines(),
    }));
    assert!(v.overlays.detail_list.is_some());
    v.set_permission_ask(Some(("bash", "echo hi")));
    assert!(
        v.overlays.detail_list.is_none(),
        "permission ask must close the status overlay"
    );
}

#[test]
fn set_permission_preview_closes_model_overlay() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Model {
        current: sample_model_overlay().current,
        small: None,
        entries: sample_model_overlay().entries,
    }));
    assert!(v.overlays.model.is_some());
    v.set_permission_preview("edit_file", &edit_permission_preview("src/main.rs"));
    assert!(
        v.overlays.model.is_none(),
        "edit-permission preview must close the model overlay"
    );
}

#[test]
fn set_permission_ask_closes_model_overlay() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Model {
        current: sample_model_overlay().current,
        small: None,
        entries: sample_model_overlay().entries,
    }));
    assert!(v.overlays.model.is_some());
    v.set_permission_ask(Some(("bash", "echo hi")));
    assert!(
        v.overlays.model.is_none(),
        "permission ask must close the model overlay"
    );
}

#[test]
fn permission_preserves_rename_text_without_saving_or_authorizing() {
    for preview in [false, true] {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Rename {
            initial: "m".into(),
        }));
        if preview {
            v.set_permission_preview("edit_file", &edit_permission_preview("src/main.rs"));
        } else {
            v.set_permission_ask(Some(("bash", "echo hi")));
        }
        v.draw().unwrap();
        assert_eq!(v.handle_crossterm(key('y')), None);
        v.handle_crossterm(Event::Paste(" title".into()));
        assert_eq!(v.handle_crossterm(key_enter()), None);
        assert_eq!(v.overlays.rename.as_ref().unwrap().buffer, "my title");
        v.handle_crossterm(key_code(KeyCode::Tab));
        assert_eq!(
            v.handle_crossterm(key('n')),
            Some(InputEvent::Line("n".into()))
        );
        v.permission_resolved(false);
        assert_eq!(v.overlays.rename.as_ref().unwrap().buffer, "my title");
    }
}

#[test]
fn permission_blocks_auto_show_then_restore_on_resolve() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_permission_ask(Some(("bash", "echo hi")));
    seed_two_queued(&mut v);
    assert!(
        v.overlays.queue.is_none(),
        "permission occupies the card slot and must block auto-show"
    );
    assert_eq!(v.overlays.queue_prev_len, 2);
    v.permission_resolved(false);
    let pane = v.overlays.queue.as_ref().expect("restore after permission");
    assert!(!pane.focused);
    assert_eq!(pane.selected, 1);
    assert!(v.overlays.queue_painted());
}

#[test]
fn permission_wait_freezes_braille_but_keeps_diamond_pulse() {
    let mut v = TuiView::headless_for_test(80, 12);
    let now = Instant::now();
    v.tick(now);
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "c1".into(),
        name: "bash".into(),
        summary: "cargo test".into(),
        display: None,
    });
    v.tick(now + TOOL_ANIMATION_INTERVAL);
    v.set_permission_ask(Some(("bash", "cargo test")));
    v.tick(now + TOOL_ANIMATION_INTERVAL);
    let tool_tick = v.animation_tick;
    let (status_y, status) = row_above_input(&v);
    let diamond_color = v.test_backend().buffer()[(content_x(&v), status_y)].fg;
    assert!(status.contains("◆ Waiting for approval…"), "{status:?}");
    assert!(v.needs_frame());

    v.tick(now + TOOL_ANIMATION_INTERVAL + STATUS_ANIMATION_INTERVAL);
    assert_eq!(
        v.animation_tick, tool_tick,
        "Braille tool animation must freeze"
    );
    assert_ne!(
        v.test_backend().buffer()[(content_x(&v), status_y)].fg,
        diamond_color,
        "approval diamond should keep pulsing"
    );
}

#[test]
fn terminal_event_clears_permission_status_and_animation() {
    let mut v = TuiView::headless_for_test(80, 12);
    let now = Instant::now();
    v.begin_turn();
    v.set_permission_ask(Some(("bash", "cargo test")));
    assert!(v.turn_status.animation_active());

    v.apply_event(&SessionEvent::TurnEnded {
        report: None,
        prompt_id: "p1".into(),
        outcome: shell::TurnOutcome::Cancelled,
    });

    assert!(v.permission.is_none());
    assert!(v.turn_status.line(now, 80, None).is_none());
    assert!(!v.turn_status.animation_active());
}

#[test]
fn permission_card_overlays_scrollback_without_changing_baseline_geometry() {
    let now = Instant::now();
    let mut baseline = TuiView::headless_for_test(80, 24);
    fill_users(&mut baseline, 40);
    baseline.set_permission_ask(Some(("bash", "cargo test")));
    baseline.permission = None;
    let _ = baseline.draw_at(now);
    let expected_area = baseline.geometry.transcript_area;
    let expected_page = baseline.page;
    let expected_scroll = baseline.scroll;
    let expected_top = buffer_row(&baseline, expected_area.y);

    let mut overlay = TuiView::headless_for_test(80, 24);
    fill_users(&mut overlay, 40);
    overlay.set_permission_ask(Some(("bash", "cargo test")));
    let _ = overlay.draw_at(now);

    assert_eq!(overlay.geometry.transcript_area, expected_area);
    assert_eq!(overlay.page, expected_page);
    assert_eq!(overlay.scroll, expected_scroll);
    assert_eq!(buffer_row(&overlay, expected_area.y), expected_top);
    let card = overlay
        .geometry
        .card_layout
        .as_ref()
        .expect("permission card");
    assert!(
        card.outer.y >= overlay.geometry.transcript_area.y
            && card.outer.bottom() <= overlay.geometry.transcript_area.bottom(),
        "permission card must be painted inside the scrollback surface\n{}",
        overlay.test_backend()
    );
}

#[test]
fn permission_card_keeps_footer_while_body_scrolls() {
    let mut v = TuiView::headless_for_test(80, 24);
    let summary = (0..20)
        .map(|i| format!("perm-body-{i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    v.set_permission_ask(Some(("bash", &summary)));
    let _ = v.draw();
    assert!(buffer_has(&v, "Permission required"));
    assert!(buffer_has(&v, "Run"));
    assert!(buffer_has(&v, "Allow"));
    let body = v
        .geometry
        .card_layout
        .as_ref()
        .expect("permission card")
        .body;
    let in_card_body = |v: &TuiView, body: Rect, needle: &str| {
        (body.y..body.y.saturating_add(body.height)).any(|y| buffer_row(v, y).contains(needle))
    };
    assert!(
        in_card_body(&v, body, "perm-body-00"),
        "first summary line starts in the card body\n{}",
        v.test_backend()
    );
    assert!(v.handle_crossterm(key_code(KeyCode::PageDown)).is_none());
    let _ = v.draw();
    assert!(
        v.permission
            .as_ref()
            .is_some_and(|state| !state.expanded && state.body_scroll == 4),
        "first PageDown must advance one command page without expanding"
    );
    let body = v
        .geometry
        .card_layout
        .as_ref()
        .expect("permission card")
        .body;
    assert!(
        !in_card_body(&v, body, "perm-body-00"),
        "second page must start after the four compact rows\n{}",
        v.test_backend()
    );
    assert!(
        in_card_body(&v, body, "perm-body-04"),
        "newly revealed command lines under the fold must stay on screen\n{}",
        v.test_backend()
    );
    assert!(v.handle_crossterm(key_code(KeyCode::PageDown)).is_none());
    let _ = v.draw();
    let body = v
        .geometry
        .card_layout
        .as_ref()
        .expect("permission card")
        .body;
    assert!(
        buffer_has(&v, "Allow for this session"),
        "footer must stay while the body scrolls\n{}",
        v.test_backend()
    );
    assert!(
        !(body.y..body.y.saturating_add(body.height))
            .any(|y| buffer_row(&v, y).contains("perm-body-00")),
        "second PageDown should hide the first summary line\n{}",
        v.test_backend()
    );
    assert!(v
        .permission
        .as_ref()
        .is_some_and(|state| state.body_scroll > 0));
    assert!(v.follow);
}

#[test]
fn off_bottom_permission_audit_sets_cue_without_prior_output() {
    let mut v = TuiView::headless_for_test(80, 24);
    fill_users(&mut v, 40);
    let _ = v.draw();
    v.handle_crossterm(key_code(KeyCode::PageUp));
    assert!(!v.follow);
    assert!(!v.new_output);

    v.set_permission_ask(Some(("bash", "cargo test")));
    assert!(
        v.new_output,
        "opening a permission audit entry must record unseen output"
    );

    v.new_output = false;
    v.seen_revision = v.transcript.content_revision();
    v.permission_resolved(false);
    let _ = v.draw();
    assert!(
        v.new_output,
        "denying the permission audit entry must record its status change"
    );
    assert!(buffer_has(&v, NEW_MESSAGES_CUE));
}

#[test]
fn layout_20x6_permission_slash_and_no_card() {
    let mut perm = TuiView::headless_for_test(20, 6);
    perm.set_permission_ask(Some(("bash", "cargo test --workspace")));
    let _ = perm.draw();
    assert!(
        buffer_has(&perm, "Resize"),
        "tiny permission resize guidance\n{}",
        perm.test_backend()
    );
    assert!(buffer_has(&perm, "Run"));
    assert!(
        buffer_has(&perm, "Allow") || buffer_has(&perm, "[-] 1."),
        "tiny permission actions\n{}",
        perm.test_backend()
    );
    assert!(buffer_has(&perm, "[-] 1. Allow"));
    assert!(buffer_has(&perm, "once"));
    assert!(buffer_has(&perm, "[-] 2. Allow"));
    assert!(buffer_has(&perm, "for"));
    assert!(!buffer_has(&perm, "Always"));
    assert_eq!(
        perm.geometry.input_area.height,
        0,
        "permission tiny mode hides the input box\n{}",
        perm.test_backend()
    );
    assert!(!buffer_has(&perm, NEW_MESSAGES_CUE));
    assert!(!buffer_has(&perm, JUMP_TO_BOTTOM_CUE));

    let mut slash = TuiView::headless_for_test(20, 6);
    slash.handle_crossterm(key('/'));
    let _ = slash.draw();
    assert!(
        buffer_has(&slash, "/help") || buffer_has(&slash, "Commands"),
        "slash tiny keeps the selected command\n{}",
        slash.test_backend()
    );
    assert_eq!(
        slash.geometry.input_area.height,
        3,
        "slash tiny keeps input\n{}",
        slash.test_backend()
    );

    let mut none = TuiView::headless_for_test(20, 6);
    none.echo_user("hello-transcript");
    let _ = none.draw();
    assert!(
        buffer_has(&none, "hello-transcript"),
        "no-card 20x6 keeps a transcript row\n{}",
        none.test_backend()
    );
    assert_eq!(
        none.geometry.input_area.height,
        3,
        "no-card 20x6 keeps input\n{}",
        none.test_backend()
    );
}

#[test]
fn permission_panel_background_stays_distinct_from_user_bar() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_user("user-bar-probe");
    v.set_permission_ask(Some(("bash", "echo")));
    let _ = v.draw();
    let buf = v.test_backend().buffer();
    let user_y = find_row(&v, "user-bar-probe").expect("user row");
    let user_x = content_x(&v).saturating_add(2);
    assert_eq!(
        buf[(user_x, user_y)].bg,
        rgb(USER_BG),
        "user bar uses the lifted fill\n{}",
        v.test_backend()
    );
    let card = v.geometry.card_layout.as_ref().expect("permission card");
    let panel = Color::Rgb(0x1B, 0x1F, 0x27);
    assert_eq!(
        buf[(card.header.x, card.header.y)].bg,
        panel,
        "permission panel keeps the original fill\n{}",
        v.test_backend()
    );
    assert_ne!(
        buf[(card.header.x, card.header.y)].bg,
        rgb(USER_BG),
        "lifting USER_BG must not brighten the permission card"
    );
}

#[test]
fn ux_fix_permission_requires_visible_context() {
    for h in 1..=6 {
        let mut v = TuiView::headless_for_test(40, h);
        v.set_permission_ask(Some(("bash", "critical command context")));
        v.draw().unwrap();
        assert!(buffer_has(&v, "Resize"));
        for c in ['y', 'a', 'w', 'c', '1', '2', '4'] {
            assert!(v.handle_crossterm(key(c)).is_none());
        }
        assert!(v.handle_crossterm(key_enter()).is_none());
        assert!(permission_overlay::submit_index(&mut v, 0, Instant::now()).is_none());
        assert!(
            matches!(v.handle_crossterm(key_code(KeyCode::Esc)),Some(InputEvent::Line(ref s)) if s=="n")
        );
        v.test_backend_mut().resize(80, 24);
        v.handle_crossterm(Event::Resize(80, 24));
        v.draw().unwrap();
        assert!(buffer_has(&v, "critical command context"));
        assert!(matches!(v.handle_crossterm(key_enter()),Some(InputEvent::Line(ref s)) if s=="y"));

        let mut v_deny = TuiView::headless_for_test(40, h);
        v_deny.set_permission_ask(Some(("bash", "critical command context")));
        v_deny.draw().unwrap();
        assert!(
            matches!(v_deny.handle_crossterm(key('3')), Some(InputEvent::Line(ref s)) if s == "n")
        );
    }
}
#[test]
fn paint_toast_permission_off_uses_primary_accent() {
    let line = paint_toast(
        ThemePreference::Oscura,
        "\u{2713} Always-approve: off",
        ToastKind::Info,
    );
    assert_eq!(line.spans.len(), 1);
    assert_fg_only(&line.spans[0], ACCENT_PRIMARY);
}

#[test]
fn ux_fix_footer_preserves_approval_mode() {
    let mut v = TuiView::headless_for_test(40, 24);
    v.set_model(&"model-name-".repeat(8));
    v.set_permission_mode(true, false, false);
    v.draw().unwrap();
    assert!(buffer_has(&v, "always-approve"));
    v.set_permission_mode(false, true, false);
    v.draw().unwrap();
    assert!(buffer_has(&v, "accept-edits"));
    v.set_permission_mode(false, false, true);
    v.draw().unwrap();
    assert!(buffer_has(&v, "auto"));
}

#[test]
fn footer_prefixes_provider_only_when_several_fit() {
    let mut single = TuiView::headless_for_test(100, 24);
    single.set_model_footer("instruct_model", "xisoft", 1, None);
    single.draw().unwrap();
    assert!(buffer_has(&single, "instruct_model"));
    assert!(!buffer_has(&single, "(xisoft)"));
    assert!(!buffer_has(&single, "xisoft/instruct_model"));

    let mut wide = TuiView::headless_for_test(100, 24);
    wide.set_model_footer("instruct_model", "xisoft", 2, Some("high"));
    wide.draw().unwrap();
    assert!(buffer_has(&wide, "(xisoft) instruct_model · high"));
    assert!(!buffer_has(&wide, "xisoft/instruct_model"));
    let status = buffer_row(&wide, status_footer_row(&wide));
    let action = buffer_row(&wide, footer_row(&wide));
    assert_ne!(status_footer_row(&wide), footer_row(&wide));
    assert!(status
        .trim_start()
        .starts_with("(xisoft) instruct_model · high"));
    assert_eq!(action.trim(), "? help");
    assert!(!action.contains("Enter send"));
    assert!(!action.contains("Shift+Enter new line"));

    let mut narrow = TuiView::headless_for_test(32, 24);
    narrow.set_model_footer("instruct_model", "xisoft", 2, None);
    narrow.draw().unwrap();
    let status = buffer_row(&narrow, status_footer_row(&narrow));
    // Terminal 32 is content width 30. `(xisoft) instruct_model` fits on its own row.
    assert!(
        status.contains("(xisoft)"),
        "status row keeps the provider once the hint has its own row, got {status:?}"
    );
    assert!(
        status.contains("instruct_model"),
        "narrow status row must keep the model id, got {status:?}"
    );

    let mut modal = TuiView::headless_for_test(30, 24);
    modal.set_model_footer("instruct_model", "xisoft", 2, None);
    modal.overlays.help = Some(super::super::super::overlays::HelpState {
        session_id: String::new(),
    });
    modal.draw().unwrap();
    assert_eq!(modal.geometry.footer_area.height, 2);
    let status: String = modal
        .prepare_status_line(modal.content_cols())
        .spans
        .iter()
        .map(|span| span.content.clone())
        .collect();
    let action = modal.prepare_action_line(modal.content_cols(), false, false);
    assert_eq!(status, "(xisoft) instruct_model");
    assert!(action.spans.is_empty(), "{action:?}");
}

#[test]
fn input_border_paints_permission_mode_colors() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_model("instruct_model");

    for ((bypass, accept_edits, auto_approve), label, label_color, border_color) in [
        ((false, true, false), "accept-edits", WRITING, WRITING),
        ((false, false, true), "auto", RUNNING, RUNNING),
        ((true, false, false), "always-approve", FAILED, FAILED),
        ((false, false, false), "default", DIM, BORDER_FOCUS),
    ] {
        v.set_permission_mode(bypass, accept_edits, auto_approve);
        v.draw().unwrap();
        let input = v.geometry.input_area;
        let bottom = input.bottom() - 1;
        assert_eq!(fg_of_text(&v, bottom, label), rgb(label_color));
        let buffer = v.test_backend().buffer();
        assert_eq!(
            buffer[(input.x, input.y)].fg,
            rgb(border_color),
            "top border in {label} mode"
        );
        assert_eq!(
            buffer[(input.right() - 1, bottom)].fg,
            rgb(border_color),
            "bottom border in {label} mode"
        );
        assert_eq!(
            fg_of_text(&v, status_footer_row(&v), "instruct_model"),
            rgb(ACCENT_PRIMARY)
        );
        assert!(!buffer_row(&v, footer_row(&v)).contains(label));
    }
}

#[test]
fn shift_tab_cycles_while_permissions_picker_is_open() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Permissions {
        trust: shell::WorkspaceTrust::Trusted,
        configured: shell::PermissionMode::Default,
    }));
    assert_eq!(v.handle_crossterm(key_code(KeyCode::BackTab)), None);
    v.draw().unwrap();
    assert!(matches!(
        v.handle_crossterm(key_code(KeyCode::BackTab)),
        Some(InputEvent::CyclePermission)
    ));
}

#[test]
fn shift_tab_emits_cycle_permission_for_all_encodings() {
    let encodings = [
        key_code(KeyCode::BackTab),
        key_mod(KeyCode::BackTab, KeyModifiers::SHIFT),
        key_mod(KeyCode::Tab, KeyModifiers::SHIFT),
    ];
    for event in encodings {
        let mut v = TuiView::headless_for_test(80, 12);
        assert!(
            matches!(
                v.handle_crossterm(event.clone()),
                Some(InputEvent::CyclePermission)
            ),
            "Shift+Tab ({event:?}) must cycle permission mode"
        );
        assert_eq!(v.focus, Focus::Input);
        assert!(
            v.handle_crossterm(key_code(KeyCode::Tab)).is_none(),
            "plain Tab must still enter scrollback"
        );
        assert_eq!(v.focus, Focus::Scrollback);
        assert!(
            matches!(v.handle_crossterm(event), Some(InputEvent::CyclePermission)),
            "Shift+Tab from scrollback must still cycle"
        );
    }
}

#[tokio::test]
async fn tui_permission_card_displays_grandchild_path_and_allow_session_isolates_grants() {
    use crate::permission_ui::PermissionAsk;
    use crate::session_ui::{
        drop_agent_permission_asks, permission_should_drop, queue_permission_ask,
    };
    use tokio::sync::oneshot;
    use tools::{AgentStatus, PermissionDecision, PermissionGrant, PermissionPreview};

    let mut rt = crate::session_ui_tests::test_runtime();
    let mut v = TuiView::headless_for_test(90, 24);
    let grant = PermissionGrant::Command {
        command: "cargo test".into(),
    };

    let (reply1, mut rx1) = oneshot::channel();
    let ask1 = PermissionAsk {
        prompt_id: uuid::Uuid::now_v7(),
        name: "bash".into(),
        summary: "run workspace tests".into(),
        preview: Some(PermissionPreview {
            requirement: Default::default(),
            call_id: "call-rec-1".into(),
            summary: "run workspace tests".into(),
            display: Some(tools::ToolDisplayData::Execute(tools::ExecuteDisplay {
                command: "cargo test".into(),
                task_id: None,
                terminal_id: None,
            })),
            source_agent_id: None,
            execution_owner: None,
            source_agent_path: Some("/root/build/recovery".into()),
            source_session_id: Some("sess-rec".into()),
            classifier_reason: None,
        }),
        grant: Some(grant.clone()),
        reply: crate::permission_ui::PermissionAskReply::Standard(reply1),
    };

    queue_permission_ask(&mut rt, &mut v, ask1);
    v.draw().unwrap();
    assert!(
        buffer_has(&v, "/root/build/recovery"),
        "permission card header must display grandchild path:\n{}",
        v.test_backend()
    );
    let header = v
        .geometry
        .card_layout
        .as_ref()
        .expect("permission card layout")
        .header;
    let header_text: String = (header.y..header.bottom())
        .map(|y| buffer_row(&v, y))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        header_text.contains("/root/build/recovery"),
        "source_agent_path must be rendered in card header: {header_text}"
    );

    rt.publish_presented_permission(&v);
    rt.dispatch_input(rt.permission.capture_line("a"), &mut v)
        .await;
    assert_eq!(
        rx1.try_recv().expect("permission reply"),
        tools::ApprovalReply::Decision(PermissionDecision::AllowSession)
    );
    assert!(
        !rt.permission.is_granted(&grant),
        "AllowSession from UI must not poison root InteractivePermission grants"
    );

    let (reply_rev, mut rx_rev) = oneshot::channel();
    let ask_rev = PermissionAsk {
        prompt_id: uuid::Uuid::now_v7(),
        name: "read_file".into(),
        summary: "read Cargo.toml".into(),
        preview: Some(PermissionPreview {
            requirement: Default::default(),
            call_id: "call-rev-1".into(),
            summary: "read Cargo.toml".into(),
            display: None,
            source_agent_id: None,
            execution_owner: None,
            source_agent_path: Some("/root/review".into()),
            source_session_id: Some("sess-rev".into()),
            classifier_reason: None,
        }),
        grant: None,
        reply: crate::permission_ui::PermissionAskReply::Standard(reply_rev),
    };
    let (reply_rec2, mut rx_rec2) = oneshot::channel();
    let ask_rec2 = PermissionAsk {
        prompt_id: uuid::Uuid::now_v7(),
        name: "bash".into(),
        summary: "retry test".into(),
        preview: Some(PermissionPreview {
            requirement: Default::default(),
            call_id: "call-rec-2".into(),
            summary: "retry test".into(),
            display: None,
            source_agent_id: None,
            execution_owner: None,
            source_agent_path: Some("/root/build/recovery".into()),
            source_session_id: Some("sess-rec".into()),
            classifier_reason: None,
        }),
        grant: None,
        reply: crate::permission_ui::PermissionAskReply::Standard(reply_rec2),
    };

    queue_permission_ask(&mut rt, &mut v, ask_rev);
    queue_permission_ask(&mut rt, &mut v, ask_rec2);
    let _ = drop_agent_permission_asks(&mut rt, &mut v, "sess-rec");
    assert_eq!(
        rx_rec2.try_recv().expect("dropped sess-rec ask"),
        tools::ApprovalReply::Decision(PermissionDecision::Cancelled)
    );
    assert!(
        rx_rev.try_recv().is_err(),
        "sibling sess-rev ask must remain active"
    );
    assert_eq!(
        v.permission
            .as_ref()
            .and_then(|c| c.source_agent_id.as_deref()),
        Some("/root/review")
    );

    assert!(permission_should_drop(AgentStatus::Completed, true));
    assert!(permission_should_drop(AgentStatus::Errored, true));
    assert!(permission_should_drop(AgentStatus::Interrupted, true));
    assert!(permission_should_drop(AgentStatus::Shutdown, true));
    assert!(permission_should_drop(AgentStatus::Running, false));
    assert!(!permission_should_drop(AgentStatus::Running, true));
}

#[tokio::test]
async fn wrapped_approval_options_have_full_labels_and_shared_hit_targets() {
    use crate::session_ui::queue_permission_ask;
    use tools::{PermissionDecision, PermissionGrant, PermissionHandle};

    let (host, mut asks) = crate::permission_ui::InteractivePermission::pair();
    let mut rt = crate::session_ui_tests::test_runtime();
    rt.permission = host.clone();
    let mut view = TuiView::headless_for_test(26, 24);

    let owner = protocol::ExecutionOwner {
        session_id: "root".into(),
        turn_id: Some("turn-wrap".into()),
        executor_id: Some("root".into()),
    };
    let grant = PermissionGrant::Command {
        command: "echo wrapped".into(),
    };
    let mut preview = tools::PermissionPreview::new("wrap-1", "echo wrapped");
    preview.execution_owner = Some(owner);
    preview.display = Some(tools::ToolDisplayData::Execute(tools::ExecuteDisplay {
        command: "echo wrapped".into(),
        task_id: None,
        terminal_id: None,
    }));

    let mut req1 = Box::pin(host.request_preview("bash", &preview, Some(grant.clone())));
    let ask1 = tokio::select! {
        ask = asks.recv() => ask.unwrap(),
        _ = &mut req1 => panic!("must prompt"),
    };
    queue_permission_ask(&mut rt, &mut view, ask1);
    view.draw().unwrap();
    rt.publish_presented_permission(&view);

    let all_rows: Vec<String> = (0..24).map(|y| buffer_row(&view, y)).collect();
    let screen = all_rows.join("\n");
    assert!(
        !screen.contains("Always allow"),
        "w / Always allow must be removed: {screen}"
    );
    assert!(
        screen.contains("Allow once"),
        "fixed label `Allow once` missing: {screen}"
    );
    assert!(
        screen.contains("Allow for") && screen.contains("session"),
        "full wrapped `Allow for session` label missing: {screen}"
    );
    assert!(
        screen.contains("Deny") && screen.contains("guide"),
        "full wrapped `Deny and guide` label missing: {screen}"
    );

    let first_row = (0..24)
        .find(|&y| buffer_row(&view, y).contains("Allow for"))
        .expect("first row of wrapped Allow for session");
    let cont_row = first_row + 1;
    assert!(
        buffer_row(&view, cont_row).contains("session"),
        "continuation row must contain wrapped tail `session`: {:?}",
        buffer_row(&view, cont_row)
    );
    let col1 = buffer_row(&view, first_row)
        .split_once("Allow for")
        .unwrap()
        .0
        .width() as u16;
    let col2 = buffer_row(&view, cont_row)
        .split_once("session")
        .unwrap()
        .0
        .width() as u16;

    assert_eq!(col1, col2);
    // First click on wrapped line 1 selects option 1; second click on continuation line 2 submits it.
    assert!(view.handle_crossterm(mouse_down(col1, first_row)).is_none());
    assert!(view.handle_crossterm(mouse_up(col1, first_row)).is_none());
    let first_line_selected = view.permission.as_ref().map(|p| p.selected);
    assert_eq!(first_line_selected, Some(1));

    assert!(view.handle_crossterm(mouse_down(col2, cont_row)).is_none());
    let continuation_click = view
        .handle_crossterm(mouse_up(col2, cont_row))
        .expect("continuation row click must submit option 1");
    rt.dispatch_input(continuation_click, &mut view).await;
    assert_eq!(req1.await, PermissionDecision::AllowSession);

    // Verify option area scrolls to keep selected wrapped option visible in tight height.
    let mut small = TuiView::headless_for_test(26, 10);
    let grant2 = PermissionGrant::Command {
        command: "echo wrapped-scroll".into(),
    };
    let mut preview_scroll = tools::PermissionPreview::new("wrap-2", "echo wrapped-scroll");
    preview_scroll.execution_owner = preview.execution_owner.clone();
    let mut req_scroll = Box::pin(host.request_preview("bash", &preview_scroll, Some(grant2)));
    let ask_scroll = tokio::select! {
        ask = asks.recv() => ask.unwrap(),
        _ = &mut req_scroll => panic!("must prompt"),
    };
    let mut rt2 = crate::session_ui_tests::test_runtime();
    rt2.permission = host.clone();
    queue_permission_ask(&mut rt2, &mut small, ask_scroll);
    small.draw().unwrap();
    for _ in 0..3 {
        assert!(small.handle_crossterm(key_code(KeyCode::Down)).is_none());
        small.draw().unwrap();
    }
    let selected_option_is_visible = buffer_has(&small, "Deny and") || buffer_has(&small, "guide");
    assert!(
        selected_option_is_visible,
        "selected bottom option must scroll into view:\n{}",
        small.test_backend()
    );
    let _ = small.permission.take();
}

#[tokio::test]
async fn mcp_approval_distinguishes_current_arguments_from_the_grant() {
    use crate::session_ui::queue_permission_ask;
    use tools::{PermissionDecision, PermissionGrant, PermissionHandle};

    let (host, mut asks) = crate::permission_ui::InteractivePermission::pair();
    let mut rt = crate::session_ui_tests::test_runtime();
    rt.permission = host.clone();
    let mut view = TuiView::headless_for_test(90, 24);

    let long_query = "alpha-token ".repeat(35);
    let mcp_args = serde_json::json!({ "query": long_query }).to_string();
    let mut preview =
        tools::PermissionPreview::new("mcp-1", "MCP · notes / search_notes · running");
    preview.display = Some(tools::ToolDisplayData::Mcp(tools::McpDisplay {
        version: 1,
        server: "notes".into(),
        tool: "search_notes".into(),
        arguments_preview: mcp_args,
        arguments_truncated: true,
        result_preview: String::new(),
        result_truncated: false,
        result_unknown: false,
    }));
    let grant_v1 = PermissionGrant::McpTool {
        server: "notes".into(),
        tool: "search_notes".into(),
        config_fingerprint: "fp-v1-secret".into(),
    };

    let mut req1 = Box::pin(host.request_preview(
        "mcp__notes__search_notes",
        &preview,
        Some(grant_v1.clone()),
    ));
    let ask1 = tokio::select! {
        ask = asks.recv() => ask.unwrap(),
        _ = &mut req1 => panic!("must prompt"),
    };
    queue_permission_ask(&mut rt, &mut view, ask1);
    view.draw().unwrap();
    rt.publish_presented_permission(&view);

    assert!(
        buffer_has(&view, "notes") && buffer_has(&view, "search_notes"),
        "MCP server/tool must render:\n{}",
        view.test_backend()
    );
    assert!(
        buffer_has(&view, "Current arguments:"),
        "MCP approval card must label current arguments:\n{}",
        view.test_backend()
    );
    assert!(
        buffer_has(&view, "…"),
        "collapsed truncated arguments must end with ellipsis:\n{}",
        view.test_backend()
    );
    assert!(
        !buffer_has(&view, "fp-v1-secret"),
        "config_fingerprint must never leak to UI:\n{}",
        view.test_backend()
    );

    // Expand details with Ctrl+F: longer preview keeps truncation marker and shows Session approval scope.
    assert!(view
        .handle_crossterm(key_mod(KeyCode::Char('f'), KeyModifiers::CONTROL))
        .is_none());
    view.draw().unwrap();
    assert!(
        buffer_has(&view, "…"),
        "expanded MCP preview must preserve truncation ellipsis when truncated:\n{}",
        view.test_backend()
    );
    assert!(
        buffer_has(&view, "Session approval:") && buffer_has(&view, "notes / search_notes"),
        "expanded view must show MCP grant scope without fingerprint:\n{}",
        view.test_backend()
    );
    assert!(
        !buffer_has(&view, "fp-v1-secret"),
        "expanded view must not leak config_fingerprint:\n{}",
        view.test_backend()
    );

    // Approve for session via `a`.
    let action = view.handle_crossterm(key('a')).expect("a approves session");
    rt.dispatch_input(action, &mut view).await;
    assert_eq!(req1.await, PermissionDecision::AllowSession);
    host.grant(grant_v1.clone());

    // Different arguments, same server/tool/fingerprint -> matches session grant without prompting.
    let same_tool_other_args_grant = PermissionGrant::McpTool {
        server: "notes".into(),
        tool: "search_notes".into(),
        config_fingerprint: "fp-v1-secret".into(),
    };
    assert!(
        host.is_granted(&same_tool_other_args_grant),
        "reused MCP grant must match same server/tool/fingerprint regardless of arguments"
    );
    assert!(
        asks.try_recv().is_err(),
        "reused MCP grant must not re-prompt"
    );

    // Different tool on same server does not match grant and still prompts.
    let create_grant = PermissionGrant::McpTool {
        server: "notes".into(),
        tool: "create_note".into(),
        config_fingerprint: "fp-v1-secret".into(),
    };
    assert!(!host.is_granted(&create_grant));
    let create_preview =
        tools::PermissionPreview::new("mcp-2", "MCP · notes / create_note · running");
    let mut create_req = Box::pin(host.request_preview(
        "mcp__notes__create_note",
        &create_preview,
        Some(create_grant),
    ));
    let create_ask = tokio::select! {
        ask = asks.recv() => ask.unwrap(),
        _ = &mut create_req => panic!("different MCP tool must prompt"),
    };
    create_ask.cancel();
    assert_eq!(create_req.await, PermissionDecision::Cancelled);

    // Same server/tool with different config_fingerprint does not match grant and still prompts.
    let mut preview_other_args = preview.clone();
    preview_other_args.display = Some(tools::ToolDisplayData::Mcp(tools::McpDisplay {
        version: 1,
        server: "notes".into(),
        tool: "search_notes".into(),
        arguments_preview: r#"{"query":"totally different args"}"#.into(),
        arguments_truncated: false,
        result_preview: String::new(),
        result_truncated: false,
        result_unknown: false,
    }));
    let fp2_grant = PermissionGrant::McpTool {
        server: "notes".into(),
        tool: "search_notes".into(),
        config_fingerprint: "fp-v2-secret".into(),
    };
    assert!(!host.is_granted(&fp2_grant));
    let mut fp2_req = Box::pin(host.request_preview(
        "mcp__notes__search_notes",
        &preview_other_args,
        Some(fp2_grant),
    ));
    let fp2_ask = tokio::select! {
        ask = asks.recv() => ask.unwrap(),
        _ = &mut fp2_req => panic!("different MCP config_fingerprint must prompt"),
    };
    fp2_ask.cancel();
    assert_eq!(fp2_req.await, PermissionDecision::Cancelled);
}

fn show_echo_approval(v: &mut TuiView, args: &str) {
    show_echo_preview(v, args, false);
}

fn show_echo_preview(v: &mut TuiView, args: &str, truncated: bool) {
    let mut preview = tools::PermissionPreview::new("call", "MCP · docs / echo");
    preview.display = Some(tools::ToolDisplayData::Mcp(tools::McpDisplay {
        version: 1,
        server: "docs".into(),
        tool: "echo".into(),
        arguments_preview: args.into(),
        arguments_truncated: truncated,
        result_preview: String::new(),
        result_truncated: false,
        result_unknown: false,
    }));
    v.set_permission_preview("docs__echo", &preview);
}

fn review_echo_file(v: &mut TuiView) {
    show_echo_approval(v, r#"{"file_path":"notes.txt"}"#);
    v.draw().unwrap();
    assert!(
        !card_has(v, "› "),
        "picker cursor leaked into approval\n{}",
        v.test_backend()
    );
    for _ in 0..8 {
        let body = v.geometry.card_layout.as_ref().unwrap().body;
        assert!(body.height > 0, "20x{}\n{}", v.height, v.test_backend());
        let visible = (body.y..body.bottom()).any(|y| buffer_row(v, y).contains("notes.txt"));
        assert!(permission_overlay::unavailable_hint(v).is_none());
        if visible {
            return;
        }
        assert_eq!(
            v.handle_crossterm(key('y')),
            Some(InputEvent::Line("y".into()))
        );
        assert_eq!(v.handle_crossterm(key_code(KeyCode::PageDown)), None);
        assert_eq!(v.handle_crossterm(key('y')), None, "unpainted page");
        v.draw().unwrap();
    }
    panic!(
        "MCP value unreachable at 20x{}\n{}",
        v.height,
        v.test_backend()
    );
}

#[test]
fn mcp_approval_pages_over_rewind_and_restores_the_target_after_allow_or_deny() {
    for choice in ['y', 'n'] {
        let mut v = TuiView::headless_for_test(20, 7);
        let points = (1..=8)
            .map(|prompt_index| RewindPick {
                prompt_index,
                preview: format!("turn {prompt_index}"),
            })
            .collect();
        v.overlay(OverlayCommand::Open(OverlayOpen::RewindPicker { points }));
        assert_eq!(v.handle_crossterm(key_code(KeyCode::Up)), None);
        v.draw().unwrap();
        assert!(card_has(&v, "turn 7"), "{}", v.test_backend());
        let page = v
            .geometry
            .card_layout
            .as_ref()
            .unwrap()
            .visible_body
            .clone();

        review_echo_file(&mut v);
        assert_eq!(v.handle_crossterm(key_code(KeyCode::PageUp)), None);
        v.draw().unwrap();
        assert!(!card_has(&v, "notes.txt"));
        assert_eq!(
            v.handle_crossterm(key('y')),
            Some(InputEvent::Line("y".into()))
        );
        assert_eq!(v.handle_crossterm(key_code(KeyCode::PageDown)), None);
        v.draw().unwrap();
        assert!(card_has(&v, "notes.txt"), "{}", v.test_backend());
        assert_eq!(
            v.handle_crossterm(key(choice)),
            Some(InputEvent::Line(choice.to_string()))
        );
        v.permission_resolved(choice == 'y');
        v.draw().unwrap();
        assert_eq!(
            v.overlays.rewind.as_ref().and_then(RewindState::target),
            Some(7)
        );
        assert_eq!(v.geometry.card_layout.as_ref().unwrap().visible_body, page);
        assert!(card_has(&v, "turn 7"), "{}", v.test_backend());
    }
}

#[test]
fn mcp_collapsed_ellipsis_keeps_the_first_value_character_visible() {
    for (spaces, value) in [
        (10, "Z"),
        (11, "Z"),
        (12, "Z"),
        (13, "Z"),
        (14, "Z"),
        (11, "猫"),
    ] {
        let mut v = TuiView::headless_for_test(20, 40);
        let args = format!(r#"{{"q":"{}{value} example"}}"#, " ".repeat(spaces));
        show_echo_approval(&mut v, &args);
        v.draw().unwrap();
        assert!(card_has(&v, value), "spaces={spaces}\n{}", v.test_backend());
        assert!(permission_overlay::unavailable_hint(&v).is_none());
        assert_eq!(
            v.handle_crossterm(key('y')),
            Some(InputEvent::Line("y".into()))
        );
    }
}

#[test]
fn mcp_truncated_value_keeps_the_last_visible_character_in_both_views() {
    let mut v = TuiView::headless_for_test(20, 40);
    let args = format!("{{\"q\":\"{}Z", " ".repeat(12));
    show_echo_preview(&mut v, &args, true);
    for _ in 0..2 {
        v.draw().unwrap();
        assert!(card_has(&v, "Z"), "{}", v.test_backend());
        assert!(card_has(&v, "…"));
        assert!(permission_overlay::unavailable_hint(&v).is_none());
        v.handle_crossterm(key_mod(KeyCode::Char('f'), KeyModifiers::CONTROL));
    }
}

#[test]
fn mcp_long_keys_leave_room_for_the_first_value() {
    for name in ["k".repeat(4100), "文".repeat(4000)] {
        let mut v = TuiView::headless_for_test(96, 40);
        let args = format!(r#"{{"{name}":"notes.txt"}}"#);
        show_echo_approval(&mut v, &args);
        v.draw().unwrap();
        assert!(!card_has(&v, "Resize"));
        v.handle_crossterm(key_mod(KeyCode::Char('f'), KeyModifiers::CONTROL));
        v.draw().unwrap();
        for _ in 0..18 {
            if card_has(&v, "notes.txt") {
                break;
            }
            assert_eq!(
                v.handle_crossterm(key('y')),
                Some(InputEvent::Line("y".into()))
            );
            v.handle_crossterm(key_code(KeyCode::PageDown));
            v.draw().unwrap();
        }
        assert!(card_has(&v, "notes.txt"), "{}", v.test_backend());
        assert_eq!(
            v.handle_crossterm(key('y')),
            Some(InputEvent::Line("y".into()))
        );
    }
}

#[test]
fn mcp_incomplete_preview_without_a_value_only_allows_denial() {
    for args in [
        format!("{{\"{}", "k".repeat(16382)),
        r#"{"q":"     "#.into(),
    ] {
        let mut v = TuiView::headless_for_test(96, 40);
        show_echo_preview(&mut v, &args, true);
        for _ in 0..2 {
            v.draw().unwrap();
            assert!(card_has(&v, "Incomplete"), "{}", v.test_backend());
            assert!(!card_has(&v, "Resize"));
            for event in [key('y'), key('a'), key('1'), key('2'), key_enter()] {
                assert_eq!(v.handle_crossterm(event), None);
            }
            v.handle_crossterm(key_mod(KeyCode::Char('f'), KeyModifiers::CONTROL));
        }
        v.draw().unwrap();
        assert_eq!(
            v.handle_crossterm(key_code(KeyCode::Esc)),
            Some(InputEvent::Line("n".into()))
        );
    }
}

#[test]
fn mcp_approval_keeps_the_value_reviewable_at_every_height_from_7_to_14() {
    for height in 7..=14 {
        let mut v = TuiView::headless_for_test(20, height);
        review_echo_file(&mut v);
        assert_eq!(
            v.handle_crossterm(key('y')),
            Some(InputEvent::Line("y".into())),
            "20x{height}\n{}",
            v.test_backend()
        );
    }
}

#[test]
fn approval_double_click_uses_capture_times_and_one_visible_frame() {
    let mut v = TuiView::headless_for_test(90, 24);
    let stale = Instant::now();
    show_echo_approval(&mut v, r#"{"file_path":"notes.txt"}"#);
    v.draw().unwrap();
    let hit = v.geometry.card_layout.as_ref().unwrap().row_hits[0].1;
    let click = |v: &mut TuiView, down, up| {
        assert_eq!(v.handle_crossterm_at(mouse_down(hit.x, hit.y), down), None);
        v.handle_crossterm_at(mouse_up(hit.x, hit.y), up)
    };
    let start = Instant::now();
    let later = start + Duration::from_millis(410);
    assert_eq!(click(&mut v, start, start), None);
    assert_eq!(
        click(&mut v, later, later),
        None,
        "two queued single clicks"
    );
    v.handle_crossterm(Event::Resize(90, 24));
    v.draw().unwrap();
    let fresh = Instant::now();
    assert_eq!(click(&mut v, stale, fresh), None, "press before paint");
    assert_eq!(
        click(&mut v, fresh, fresh),
        None,
        "stale press cannot start a double click"
    );
    v.handle_crossterm(Event::Resize(90, 24));
    v.draw().unwrap();
    let first = Instant::now();
    let second = first + Duration::from_millis(100);
    assert_eq!(
        click(&mut v, first, first),
        None,
        "resize cancels prior click"
    );
    assert_eq!(
        click(&mut v, second, second),
        Some(InputEvent::Line("y".into()))
    );
}

#[test]
fn mcp_approval_allows_paging_to_values_without_disabling_shortcuts() {
    for expanded in [false, true] {
        for (args, value) in [
            (r#"{"key":"data"}"#, "data"),
            (r#"{"file_path":"notes.txt"}"#, "notes.txt"),
            (
                r#"{"outer":[{"long_field_name":"secret.txt"}]}"#,
                "secret.txt",
            ),
            (r#"{"a\":\"b":{"inner_key":false}}"#, "false"),
            ("", "(none)"),
        ] {
            let mut v = TuiView::headless_for_test(20, 7);
            show_echo_approval(&mut v, args);
            v.permission.as_mut().unwrap().expanded = expanded;
            v.draw().unwrap();
            assert!(buffer_has(&v, "Current"), "{}", v.test_backend());
            let queued = Instant::now();
            for _ in 0..14 {
                if buffer_has(&v, value) {
                    break;
                }
                for (event, line) in [(key('y'), "y"), (key('a'), "a"), (key_enter(), "a")] {
                    assert_eq!(
                        v.handle_crossterm(event),
                        Some(InputEvent::Line(line.into()))
                    );
                }
                v.handle_crossterm(key_code(KeyCode::PageDown));
                assert_eq!(v.handle_crossterm(key('y')), None, "scroll was not painted");
                v.draw().unwrap();
            }
            assert!(buffer_has(&v, value), "{}", v.test_backend());
            assert_eq!(v.handle_crossterm_at(key('y'), queued), None);
            let choice = if expanded { 'a' } else { 'y' };
            assert_eq!(
                v.handle_crossterm(key(choice)),
                Some(InputEvent::Line(choice.to_string()))
            );
        }
    }
}

#[tokio::test]
async fn guidance_input_does_not_repeat_keys_across_state_transitions() {
    use crate::session_ui::{queue_permission_ask, TerminalEventCapture};
    use tools::{ApprovalReply, PermissionGrant, PermissionHandle};

    let clipboard = MemoryClipboard::new();
    let (host, mut asks) = crate::permission_ui::InteractivePermission::pair();
    let mut rt = crate::session_ui_tests::test_runtime();
    rt.permission = host.clone();
    let mut view = TuiView::headless_for_test(90, 24);
    view.set_clipboard(Arc::clone(&clipboard) as Arc<dyn Clipboard>);

    // Type a composer draft before any permission card appears.
    assert!(view
        .handle_crossterm(Event::Paste("draft prompt".into()))
        .is_none());
    view.draw().unwrap();
    assert!(buffer_has(&view, "draft prompt"));

    let owner = protocol::ExecutionOwner {
        session_id: "root".into(),
        turn_id: Some("turn-guide".into()),
        executor_id: Some("root".into()),
    };
    let grant1 = PermissionGrant::Command {
        command: "git status # read-only".into(),
    };
    let mut preview1 = tools::PermissionPreview::new("guide-1", "git status # read-only");
    preview1.execution_owner = Some(owner.clone());
    preview1.display = Some(tools::ToolDisplayData::Execute(tools::ExecuteDisplay {
        command: "git status # read-only".into(),
        task_id: None,
        terminal_id: None,
    }));

    let (reply_tx1, mut reply_rx1) = tokio::sync::oneshot::channel();
    let ask1 = crate::permission_ui::PermissionAsk {
        prompt_id: uuid::Uuid::now_v7(),
        name: "bash".into(),
        summary: "git status # read-only".into(),
        preview: Some(preview1),
        grant: Some(grant1.clone()),
        reply: crate::permission_ui::PermissionAskReply::Standard(reply_tx1),
    };
    let p1 = ask1.prompt_id;

    let grant2 = PermissionGrant::Command {
        command: "echo next-after-guidance".into(),
    };
    let mut preview2 = tools::PermissionPreview::new("guide-2", "echo next-after-guidance");
    preview2.execution_owner = Some(owner);
    let mut req2 = Box::pin(host.request_preview("bash", &preview2, Some(grant2)));
    let ask2 = tokio::select! {
        ask = asks.recv() => ask.unwrap(),
        _ = &mut req2 => panic!("must prompt second"),
    };
    let p2 = ask2.prompt_id;

    queue_permission_ask(&mut rt, &mut view, ask1);
    queue_permission_ask(&mut rt, &mut view, ask2);
    view.draw().unwrap();
    rt.publish_presented_permission(&view);

    assert!(buffer_has(&view, "Tab review approval"));
    view.handle_crossterm(key_code(KeyCode::Tab));
    view.draw().unwrap();

    // Old `w` leaves request pending and does not enable bypass.
    assert!(view.handle_crossterm(key('w')).is_none());
    rt.dispatch_input(host.capture_line("w"), &mut view).await;
    assert!(!host.bypass());
    assert_eq!(rt.active_ask.as_ref().map(|a| a.prompt_id), Some(p1));
    assert!(buffer_has(&view, "Esc deny"));

    // Left / Right arrows do not adjust grant scope or dismiss card.
    assert!(view.handle_crossterm(key_code(KeyCode::Left)).is_none());
    assert!(view.handle_crossterm(key_code(KeyCode::Right)).is_none());
    assert_eq!(rt.active_ask.as_ref().map(|a| a.prompt_id), Some(p1));

    // Open guidance editor with `c`; a repeat of `c` must not insert `'c'` into the editor.
    let mut terminal = TerminalEventCapture::default();
    let open = terminal
        .capture(key('c'), Some(p1))
        .route(&rt, &mut view)
        .expect("c opens guidance editor");
    rt.dispatch_input(open, &mut view).await;
    view.draw().unwrap();
    assert!(
        buffer_has(&view, "Esc back"),
        "guidance editor hints must show `Esc back`:\n{}",
        view.test_backend()
    );
    assert!(
        !buffer_has(&view, "Esc deny"),
        "guidance editor must not show `Esc deny`:\n{}",
        view.test_backend()
    );

    let repeat_c = Event::Key(KeyEvent::new_with_kind(
        KeyCode::Char('c'),
        KeyModifiers::NONE,
        KeyEventKind::Repeat,
    ));
    assert!(terminal
        .capture(repeat_c, Some(p1))
        .route(&rt, &mut view)
        .is_none());
    let release_c = Event::Key(KeyEvent::new_with_kind(
        KeyCode::Char('c'),
        KeyModifiers::NONE,
        KeyEventKind::Release,
    ));
    assert!(terminal
        .capture(release_c, Some(p1))
        .route(&rt, &mut view)
        .is_none());

    // Blank Enter keeps editor open.
    assert!(view.handle_crossterm(key_enter()).is_none());
    view.draw().unwrap();
    assert!(
        buffer_has(&view, "Esc back"),
        "blank Enter must keep editor open"
    );

    // Hotkey / digit characters must be captured literally as editor text.
    for ch in ['y', 'a', 'n', 'c', '1', '2', 'j', 'k'] {
        assert!(view.handle_crossterm(key(ch)).is_none());
    }
    view.draw().unwrap();
    assert!(
        buffer_has(&view, "yanc12jk"),
        "guidance editor must capture `yanc12jk` verbatim:\n{}",
        view.test_backend()
    );

    // Esc returns to options (`Esc back` -> `Esc deny`), preserving composer draft and edited text,
    // and repeat Esc immediately after must NOT deny p1.
    let cancel_ev = terminal
        .capture(key_code(KeyCode::Esc), Some(p1))
        .route(&rt, &mut view)
        .expect("Esc cancels guidance back to options");
    let queued =
        ['y', 'a', '1', '2'].map(|ch| terminal.capture_with_guidance(key(ch), Some(p1), true));
    let queued_after_paint =
        ['y', 'a', '1', '2'].map(|ch| terminal.capture_with_guidance(key(ch), Some(p1), true));
    rt.dispatch_input(cancel_ev, &mut view).await;
    for event in queued {
        assert!(event.route(&rt, &mut view).is_none());
    }
    view.draw().unwrap();
    for event in queued_after_paint {
        assert!(event.route(&rt, &mut view).is_none());
    }
    assert!(buffer_has(&view, "Esc deny"));
    assert!(buffer_has(&view, "draft prompt"));

    let repeat_esc = Event::Key(KeyEvent::new_with_kind(
        KeyCode::Esc,
        KeyModifiers::NONE,
        KeyEventKind::Repeat,
    ));
    assert!(terminal
        .capture(repeat_esc, Some(p1))
        .route(&rt, &mut view)
        .is_none());
    assert_eq!(rt.active_ask.as_ref().map(|a| a.prompt_id), Some(p1));
    let release_esc = Event::Key(KeyEvent::new_with_kind(
        KeyCode::Esc,
        KeyModifiers::NONE,
        KeyEventKind::Release,
    ));
    assert!(terminal
        .capture(release_esc, Some(p1))
        .route(&rt, &mut view)
        .is_none());

    // Re-open guidance editor, verify Paste works and Ctrl+C copies active text selection without closing.
    let reopen = terminal
        .capture(key('c'), Some(p1))
        .route(&rt, &mut view)
        .expect("reopen guidance");
    rt.dispatch_input(reopen, &mut view).await;
    assert!(view
        .handle_crossterm(Event::Paste(" extra".into()))
        .is_none());
    view.draw().unwrap();
    assert!(
        buffer_has(&view, "yanc12jk extra"),
        "paste must append into guidance editor:\n{}",
        view.test_backend()
    );

    let card_body = view.geometry.card_layout.as_ref().unwrap().body;
    let ro_row = (card_body.y..card_body.bottom())
        .find(|&y| buffer_row(&view, y).contains("read-only"))
        .expect("card body row with read-only");
    let ro_line = buffer_row(&view, ro_row);
    let ro_byte = ro_line.find("read-only").expect("read-only col");
    let ro_col = unicode_width::UnicodeWidthStr::width(&ro_line[..ro_byte]) as u16;
    select_permission_body(
        &mut view,
        ro_col,
        ro_col + "read-only".len() as u16 - 1,
        ro_row,
    );
    assert!(view
        .handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL))
        .is_none());
    wait_clipboard(&mut view, &clipboard, 1).await;
    assert_eq!(clipboard.texts(), vec!["read-only".to_string()]);
    assert!(
        buffer_has(&view, "Esc back"),
        "Ctrl+C copy must keep guidance editor open"
    );

    // Submit non-blank guidance with Enter; repeat Enter afterward must NOT confirm next card p2 or submit draft.
    let submit = terminal
        .capture(key_enter(), Some(p1))
        .route(&rt, &mut view)
        .expect("non-blank Enter submits guidance");
    rt.dispatch_input(submit, &mut view).await;
    view.draw().unwrap();
    rt.publish_presented_permission(&view);

    assert!(matches!(
        reply_rx1.try_recv().expect("p1 guidance reply"),
        ApprovalReply::DenyWithGuidance(text) if text == "yanc12jk extra"
    ));
    assert_eq!(rt.active_ask.as_ref().map(|a| a.prompt_id), Some(p2));

    let repeat_enter = Event::Key(KeyEvent::new_with_kind(
        KeyCode::Enter,
        KeyModifiers::NONE,
        KeyEventKind::Repeat,
    ));
    assert!(terminal
        .capture(repeat_enter.clone(), Some(p2))
        .route(&rt, &mut view)
        .is_none());
    assert!(view.handle_crossterm(repeat_enter).is_none());
    assert_eq!(
        rt.active_ask.as_ref().map(|a| a.prompt_id),
        Some(p2),
        "held Enter repeat must leave next request p2 pending"
    );
    assert!(buffer_has(&view, "draft prompt"));
}

#[tokio::test]
async fn stale_permission_click_keeps_replacement_card_pending() {
    use crate::session_ui::{queue_permission_ask, TerminalEventCapture};
    use tools::{PermissionGrant, PermissionHandle};

    let (host, mut asks) = crate::permission_ui::InteractivePermission::pair();
    let mut rt = crate::session_ui_tests::test_runtime();
    rt.permission = host.clone();
    let mut view = TuiView::headless_for_test(90, 24);

    let owner = protocol::ExecutionOwner {
        session_id: "root".into(),
        turn_id: Some("turn-stale".into()),
        executor_id: Some("root".into()),
    };
    let grant_a = PermissionGrant::Path {
        tool: "write_file".into(),
        path: "a.rs".into(),
    };
    let mut preview_a = tools::PermissionPreview::new("stale-a", "write_file a.rs");
    preview_a.execution_owner = Some(owner.clone());
    let mut req_a = Box::pin(host.request_preview("write_file", &preview_a, Some(grant_a.clone())));
    let ask_a = tokio::select! {
        ask = asks.recv() => ask.unwrap(),
        _ = &mut req_a => panic!("must prompt A"),
    };
    let p_a = ask_a.prompt_id;

    let grant_b = PermissionGrant::Path {
        tool: "write_file".into(),
        path: "b.rs".into(),
    };
    let mut preview_b = tools::PermissionPreview::new("stale-b", "write_file b.rs");
    preview_b.execution_owner = Some(owner.clone());
    let mut req_b = Box::pin(host.request_preview("write_file", &preview_b, Some(grant_b.clone())));
    let ask_b = tokio::select! {
        ask = asks.recv() => ask.unwrap(),
        _ = &mut req_b => panic!("must prompt B"),
    };
    let p_b = ask_b.prompt_id;

    queue_permission_ask(&mut rt, &mut view, ask_a);
    queue_permission_ask(&mut rt, &mut view, ask_b);
    view.draw().unwrap();
    rt.publish_presented_permission(&view);

    let hits_a = view.geometry.card_layout.as_ref().unwrap().row_hits.clone();
    assert_eq!(hits_a.len(), 4);
    let a_pos = hits_a[1].1;
    let mut terminal = TerminalEventCapture::default();
    assert!(terminal
        .capture(mouse_down(a_pos.x, a_pos.y), Some(p_a))
        .route(&rt, &mut view)
        .is_none());
    let stale_a_click_up = terminal.capture(mouse_up(a_pos.x, a_pos.y), Some(p_a));

    // Resolve A with `n` so queued B replaces A before stale `a` events arrive.
    rt.dispatch_input(host.capture_line("n"), &mut view).await;
    assert_eq!(req_a.await, tools::PermissionDecision::Deny);
    view.draw().unwrap();
    rt.publish_presented_permission(&view);
    assert_eq!(host.presented_prompt(), Some(p_b));

    assert!(stale_a_click_up.route(&rt, &mut view).is_none());
    rt.dispatch_input(
        InputEvent::PermissionLine {
            prompt_id: p_a,
            line: "a".into(),
        },
        &mut view,
    )
    .await;
    rt.dispatch_input(
        InputEvent::PermissionLine {
            prompt_id: p_a,
            line: "c".into(),
        },
        &mut view,
    )
    .await;

    assert_eq!(rt.active_ask.as_ref().map(|a| a.prompt_id), Some(p_b));
    assert!(!host.is_granted(&grant_b));
    view.draw().unwrap();
    assert!(
        buffer_has(&view, "Esc deny") && buffer_has(&view, "Allow for this session"),
        "stale click/line for A must leave B pending in options screen:\n{}",
        view.test_backend()
    );

    // Verify stale `c` click on B before C replaces B neither opens C's guidance editor
    // nor confirms via leftover mouse_down state.
    let grant_c = PermissionGrant::Path {
        tool: "write_file".into(),
        path: "c.rs".into(),
    };
    let mut preview_c = tools::PermissionPreview::new("stale-c", "write_file c.rs");
    preview_c.execution_owner = Some(owner);
    let mut req_c = Box::pin(host.request_preview("write_file", &preview_c, Some(grant_c.clone())));
    let ask_c = tokio::select! {
        ask = asks.recv() => ask.unwrap(),
        _ = &mut req_c => panic!("must prompt C"),
    };
    let p_c = ask_c.prompt_id;
    queue_permission_ask(&mut rt, &mut view, ask_c);

    let hits_b = view.geometry.card_layout.as_ref().unwrap().row_hits.clone();
    let c_pos = hits_b[3].1;
    assert!(terminal
        .capture(mouse_down(c_pos.x, c_pos.y), Some(p_b))
        .route(&rt, &mut view)
        .is_none());
    let stale_c_click_up = terminal.capture(mouse_up(c_pos.x, c_pos.y), Some(p_b));

    rt.dispatch_input(host.capture_line("n"), &mut view).await;
    assert_eq!(req_b.await, tools::PermissionDecision::Deny);
    view.draw().unwrap();
    rt.publish_presented_permission(&view);
    assert_eq!(host.presented_prompt(), Some(p_c));

    assert!(stale_c_click_up.route(&rt, &mut view).is_none());
    assert!(view.handle_crossterm(mouse_up(c_pos.x, c_pos.y)).is_none());
    assert_eq!(rt.active_ask.as_ref().map(|a| a.prompt_id), Some(p_c));
    assert!(!host.is_granted(&grant_c));
    view.draw().unwrap();
    assert!(
        buffer_has(&view, "Esc deny") && !buffer_has(&view, "Esc back"),
        "stale `c` click must not open replacement card C's guidance editor:\n{}",
        view.test_backend()
    );
}

#[tokio::test]
async fn permission_ask_capabilities_require_grant_and_active_executor() {
    use crate::session_ui::queue_permission_ask;

    let (reply_no_exec, _rx1) = tokio::sync::oneshot::channel();
    let mut preview_no_exec = tools::PermissionPreview::new("cap-1", "echo test");
    preview_no_exec.execution_owner = Some(protocol::ExecutionOwner {
        session_id: "root".into(),
        turn_id: Some("turn-1".into()),
        executor_id: None,
    });
    let ask_no_exec = crate::permission_ui::PermissionAsk {
        prompt_id: uuid::Uuid::now_v7(),
        name: "bash".into(),
        summary: "echo test".into(),
        preview: Some(preview_no_exec),
        grant: None,
        reply: crate::permission_ui::PermissionAskReply::Standard(reply_no_exec),
    };
    assert!(
        !ask_no_exec.allows_reusable(),
        "requests without a grant must not allow session grants"
    );
    assert!(
        !ask_no_exec.has_active_turn(),
        "requests without non-empty executor_id must not offer c guidance"
    );

    let (host, mut asks) = crate::permission_ui::InteractivePermission::pair();
    let mut rt = crate::session_ui_tests::test_runtime();
    rt.permission = host.clone();
    let mut view = TuiView::headless_for_test(90, 24);
    let mut once = once_request("echo active-once");
    once.binding.owner.executor_id = Some("child".into());
    if let Some(owner) = once.preview.execution_owner.as_mut() {
        owner.executor_id = Some("child".into());
    }
    let mut once_fut = Box::pin(tools::PermissionHandle::request_once(&*host, &once));
    let ask_once = tokio::select! {
        ask = asks.recv() => ask.unwrap(),
        _ = &mut once_fut => panic!("must prompt"),
    };
    assert!(!ask_once.allows_reusable());
    assert!(ask_once.has_active_turn());
    queue_permission_ask(&mut rt, &mut view, ask_once);
    view.draw().unwrap();
    rt.publish_presented_permission(&view);
    assert!(buffer_has(&view, "Allow once"));
    assert!(!buffer_has(&view, "Allow for this session"));
    assert!(buffer_has(&view, "Deny"));
    assert!(buffer_has(&view, "Deny and guide"));
}

#[tokio::test]
async fn permission_scope_clarity_shows_session_approval_only_when_unclear() {
    use crate::session_ui::queue_permission_ask;
    use tools::PermissionGrant;

    // 1. Write to a.rs where summary already clearly shows a.rs -> omit redundant Session approval when collapsed.
    let (host, mut asks) = crate::permission_ui::InteractivePermission::pair();
    let mut rt = crate::session_ui_tests::test_runtime();
    rt.permission = host.clone();
    let mut view = TuiView::headless_for_test(90, 24);
    let grant_clear = PermissionGrant::Path {
        tool: "write_file".into(),
        path: "a.rs".into(),
    };
    let preview_clear = tools::PermissionPreview::new("clear-1", "write_file a.rs");
    let mut req_clear = Box::pin(tools::PermissionHandle::request_preview(
        &*host,
        "write_file",
        &preview_clear,
        Some(grant_clear),
    ));
    let ask_clear = tokio::select! {
        ask = asks.recv() => ask.unwrap(),
        _ = &mut req_clear => panic!("must prompt"),
    };
    queue_permission_ask(&mut rt, &mut view, ask_clear);
    view.draw().unwrap();
    assert!(
        !buffer_has(&view, "Session approval:"),
        "redundant Session approval must be omitted when card already shows `write_file a.rs`:\n{}",
        view.test_backend()
    );
    assert!(view
        .handle_crossterm(key_mod(KeyCode::Char('f'), KeyModifiers::CONTROL))
        .is_none());
    view.draw().unwrap();
    assert!(
        buffer_has(&view, "Session approval: write_file a.rs"),
        "expanded view must show Session approval scope:\n{}",
        view.test_backend()
    );
    rt.active_ask.take().unwrap().cancel();
    assert_eq!(req_clear.await, tools::PermissionDecision::Cancelled);

    // 2. Edit via symlink where grant points outside workspace (/outside/secret.txt) -> MUST show Session approval collapsed.
    let grant_symlink = PermissionGrant::Path {
        tool: "edit_file".into(),
        path: "/outside/secret.txt".into(),
    };
    let mut preview_symlink = tools::PermissionPreview::new("sym-1", "link.txt");
    preview_symlink.display = Some(tools::ToolDisplayData::Edit(tools::EditDisplay {
        path: "link.txt".into(),
        kind: tools::EditKind::Update,
        prior_existence_unknown: false,
        hunks: Vec::new(),
        additions: 1,
        deletions: 0,
        line_count: None,
        preview: None,
    }));
    let mut req_sym = Box::pin(tools::PermissionHandle::request_preview(
        &*host,
        "edit_file",
        &preview_symlink,
        Some(grant_symlink),
    ));
    let ask_sym = tokio::select! {
        ask = asks.recv() => ask.unwrap(),
        _ = &mut req_sym => panic!("must prompt"),
    };
    queue_permission_ask(&mut rt, &mut view, ask_sym);
    view.draw().unwrap();
    assert!(
        buffer_has(&view, "Scope: edit_file /outside/secret.txt"),
        "symlink-escaped grant path must be clarified collapsed:\n{}",
        view.test_backend()
    );
    rt.active_ask.take().unwrap().cancel();
    assert_eq!(req_sym.await, tools::PermissionDecision::Cancelled);
}

#[tokio::test]
async fn narrow_20x6_and_20x7_permission_cards_preserve_header_and_scroll() {
    use crate::session_ui::queue_permission_ask;
    use tools::PermissionGrant;

    let (host, mut asks) = crate::permission_ui::InteractivePermission::pair();
    let owner = protocol::ExecutionOwner {
        session_id: "root".into(),
        turn_id: Some("turn-20".into()),
        executor_id: Some("root".into()),
    };
    let mut preview = tools::PermissionPreview::new("narrow-1", "echo narrow check");
    preview.execution_owner = Some(owner);
    let grant = PermissionGrant::Command {
        command: "echo narrow check".into(),
    };

    let mut req1 = Box::pin(tools::PermissionHandle::request_preview(
        &*host,
        "bash",
        &preview,
        Some(grant.clone()),
    ));
    let ask1 = tokio::select! {
        ask = asks.recv() => ask.unwrap(),
        _ = &mut req1 => panic!("must prompt"),
    };
    let mut rt = crate::session_ui_tests::test_runtime();
    rt.permission = host.clone();
    let mut v20x6 = TuiView::headless_for_test(20, 6);
    queue_permission_ask(&mut rt, &mut v20x6, ask1);
    for _ in 0..3 {
        assert!(v20x6.handle_crossterm(key_code(KeyCode::Down)).is_none());
    }
    v20x6.draw().unwrap();
    assert!(
        buffer_has(&v20x6, "Resize · Esc"),
        "20x6 must keep resize/Esc deny header row:\n{}",
        v20x6.test_backend()
    );
    assert!(
        buffer_has(&v20x6, "Run"),
        "20x6 must keep tool label:\n{}",
        v20x6.test_backend()
    );
    assert!(
        buffer_has(&v20x6, "[-] 4. Deny"),
        "20x6 must scroll selected wrapped option into view:\n{}",
        v20x6.test_backend()
    );
    rt.active_ask.take().unwrap().cancel();
    assert_eq!(req1.await, tools::PermissionDecision::Cancelled);

    let mut req2 = Box::pin(tools::PermissionHandle::request_preview(
        &*host,
        "bash",
        &preview,
        Some(grant),
    ));
    let ask2 = tokio::select! {
        ask = asks.recv() => ask.unwrap(),
        _ = &mut req2 => panic!("must prompt"),
    };
    let mut rt2 = crate::session_ui_tests::test_runtime();
    rt2.permission = host.clone();
    let mut v20x7 = TuiView::headless_for_test(20, 7);
    queue_permission_ask(&mut rt2, &mut v20x7, ask2);
    v20x7.draw().unwrap();
    assert!(
        v20x7
            .geometry
            .card_layout
            .as_ref()
            .is_some_and(|layout| layout.body.height >= 1),
        "20x7 must retain >= 1 body row:\n{}",
        v20x7.test_backend()
    );
    assert!(permission_overlay::unavailable_hint(&v20x7).is_none());
    rt2.active_ask.take().unwrap().cancel();
    assert_eq!(req2.await, tools::PermissionDecision::Cancelled);
}

#[tokio::test]
async fn narrow_guidance_resize_header_shows_esc_back_and_escapes_to_options() {
    use crate::session_ui::{queue_permission_ask, TerminalEventCapture};
    use tools::PermissionGrant;

    let (host, mut asks) = crate::permission_ui::InteractivePermission::pair();
    let mut rt = crate::session_ui_tests::test_runtime();
    rt.permission = host.clone();
    let mut view = TuiView::headless_for_test(60, 16);

    let owner = protocol::ExecutionOwner {
        session_id: "root".into(),
        turn_id: Some("turn-narrow-guidance".into()),
        executor_id: Some("root".into()),
    };
    let grant = PermissionGrant::Command {
        command: "echo narrow guidance".into(),
    };
    let mut preview = tools::PermissionPreview::new("narrow-g", "echo narrow guidance");
    preview.execution_owner = Some(owner);
    let mut req = Box::pin(tools::PermissionHandle::request_preview(
        &*host,
        "bash",
        &preview,
        Some(grant),
    ));
    let ask = tokio::select! {
        ask = asks.recv() => ask.unwrap(),
        _ = &mut req => panic!("must prompt"),
    };
    let prompt_id = ask.prompt_id;

    queue_permission_ask(&mut rt, &mut view, ask);
    view.draw().unwrap();
    rt.publish_presented_permission(&view);

    let mut terminal = TerminalEventCapture::default();
    let open = terminal
        .capture(key('c'), Some(prompt_id))
        .route(&rt, &mut view)
        .expect("c opens guidance editor");
    rt.dispatch_input(open, &mut view).await;
    view.draw().unwrap();
    assert!(view.permission.as_ref().is_some_and(|p| p.guidance_active));
    assert!(buffer_has(&view, "Esc back"));

    view.test_backend_mut().resize(34, 6);
    view.handle_crossterm(Event::Resize(34, 6));
    view.draw().unwrap();
    assert_eq!(permission_overlay::unavailable_hint(&view), Some("Resize"));
    assert!(
        buffer_has(&view, "Resize · Esc back"),
        "narrow guidance header must show `Resize · Esc back`:\n{}",
        view.test_backend()
    );
    assert!(
        !buffer_has(&view, "Esc deny"),
        "narrow guidance header must not show `Esc deny`:\n{}",
        view.test_backend()
    );

    view.test_backend_mut().resize(18, 10);
    view.handle_crossterm(Event::Resize(18, 10));
    view.draw().unwrap();
    assert_eq!(permission_overlay::unavailable_hint(&view), Some("Resize"));
    assert!(buffer_has(&view, "Resize"));
    assert!(
        !buffer_has(&view, "Esc deny"),
        "18x10 guidance header must not show `Esc deny`:\n{}",
        view.test_backend()
    );

    let esc = terminal
        .capture(key_code(KeyCode::Esc), Some(prompt_id))
        .route(&rt, &mut view)
        .expect("Esc returns from guidance editor");
    rt.dispatch_input(esc, &mut view).await;
    view.draw().unwrap();
    assert!(
        view.permission.as_ref().is_some_and(|p| !p.guidance_active),
        "Esc in narrow guidance mode must return to options without denying"
    );
    assert_eq!(rt.active_ask.as_ref().map(|a| a.prompt_id), Some(prompt_id));

    view.test_backend_mut().resize(34, 6);
    view.handle_crossterm(Event::Resize(34, 6));
    view.draw().unwrap();
    assert!(
        buffer_has(&view, "Resize · Esc deny"),
        "leaving guidance must restore `Resize · Esc deny` on narrow card:\n{}",
        view.test_backend()
    );

    rt.active_ask.take().unwrap().cancel();
    assert_eq!(req.await, tools::PermissionDecision::Cancelled);
}

#[tokio::test]
async fn collapsed_clipped_summary_displays_session_approval_scope() {
    use crate::session_ui::queue_permission_ask;
    use tools::PermissionGrant;

    let (host, mut asks) = crate::permission_ui::InteractivePermission::pair();
    let mut rt = crate::session_ui_tests::test_runtime();
    rt.permission = host.clone();
    let mut view = TuiView::headless_for_test(90, 24);

    let grant = PermissionGrant::Path {
        tool: "write_file".into(),
        path: "target.rs".into(),
    };
    let mut preview = tools::PermissionPreview::new(
        "clipped-summary-1",
        "context line 1\ncontext line 2\ncontext line 3\ncontext line 4\nwrite_file target.rs",
    );
    preview.display = Some(tools::ToolDisplayData::PermissionDetails(
        "single-line detail".into(),
    ));
    let mut req = Box::pin(tools::PermissionHandle::request_preview(
        &*host,
        "write_file",
        &preview,
        Some(grant),
    ));
    let ask = tokio::select! {
        ask = asks.recv() => ask.unwrap(),
        _ = &mut req => panic!("must prompt"),
    };
    queue_permission_ask(&mut rt, &mut view, ask);
    view.draw().unwrap();

    assert!(
        buffer_has(&view, "Ctrl-F"),
        "summary exceeding collapsed budget must show expand hint:\n{}",
        view.test_backend()
    );
    assert!(
        buffer_has(&view, "Session approval: write_file target.rs"),
        "collapsed card with clipped summary target path must display Session approval:\n{}",
        view.test_backend()
    );

    assert!(view
        .handle_crossterm(key_mod(KeyCode::Char('f'), KeyModifiers::CONTROL))
        .is_none());
    view.draw().unwrap();
    assert!(buffer_has(&view, "Session approval: write_file target.rs"));

    rt.active_ask.take().unwrap().cancel();
    assert_eq!(req.await, tools::PermissionDecision::Cancelled);
}

#[tokio::test]
async fn toggling_permission_guidance_clears_active_text_selection() {
    use crate::session_ui::{queue_permission_ask, TerminalEventCapture};
    use tools::PermissionGrant;

    let (host, mut asks) = crate::permission_ui::InteractivePermission::pair();
    let mut rt = crate::session_ui_tests::test_runtime();
    rt.permission = host.clone();
    let mut view = TuiView::headless_for_test(90, 24);

    let owner = protocol::ExecutionOwner {
        session_id: "root".into(),
        turn_id: Some("turn-sel-clear".into()),
        executor_id: Some("root".into()),
    };
    let mut preview = tools::PermissionPreview::new("sel-clear", "echo alpha beta gamma");
    preview.execution_owner = Some(owner);
    let mut req = Box::pin(tools::PermissionHandle::request_preview(
        &*host,
        "bash",
        &preview,
        Some(PermissionGrant::Command {
            command: "echo alpha beta gamma".into(),
        }),
    ));
    let ask = tokio::select! {
        ask = asks.recv() => ask.unwrap(),
        _ = &mut req => panic!("must prompt"),
    };
    let prompt_id = ask.prompt_id;

    queue_permission_ask(&mut rt, &mut view, ask);
    view.draw().unwrap();
    rt.publish_presented_permission(&view);

    let body = view.geometry.card_layout.as_ref().unwrap().body;
    select_permission_body(&mut view, body.x, body.x + 5, body.y);
    assert!(view.permission_text_selection.is_some());

    let mut terminal = TerminalEventCapture::default();
    let open = terminal
        .capture(key('c'), Some(prompt_id))
        .route(&rt, &mut view)
        .expect("c opens guidance");
    rt.dispatch_input(open, &mut view).await;
    assert!(view.permission.as_ref().is_some_and(|p| p.guidance_active));
    assert!(
        view.permission_text_selection.is_none(),
        "entering guidance must clear stale permission_text_selection"
    );

    view.draw().unwrap();
    let body2 = view.geometry.card_layout.as_ref().unwrap().body;
    select_permission_body(&mut view, body2.x, body2.x + 5, body2.y);
    assert!(view.permission_text_selection.is_some());

    let esc = terminal
        .capture(key_code(KeyCode::Esc), Some(prompt_id))
        .route(&rt, &mut view)
        .expect("Esc closes guidance");
    rt.dispatch_input(esc, &mut view).await;
    assert!(view.permission.as_ref().is_some_and(|p| !p.guidance_active));
    assert!(
        view.permission_text_selection.is_none(),
        "exiting guidance must clear stale permission_text_selection"
    );

    rt.active_ask.take().unwrap().cancel();
    assert_eq!(req.await, tools::PermissionDecision::Cancelled);
}

#[tokio::test]
async fn space_in_path_respects_scope_boundary_deduplication() {
    use crate::session_ui::queue_permission_ask;
    use tools::PermissionGrant;

    let (host, mut asks) = crate::permission_ui::InteractivePermission::pair();
    let mut rt = crate::session_ui_tests::test_runtime();
    rt.permission = host.clone();
    let mut view = TuiView::headless_for_test(100, 24);
    let norm_cwd = tools::normalize_path(rt.handle.cwd());
    view.cwd = norm_cwd.clone();
    let spaced = norm_cwd.join("docs/design notes.md");

    // 1. Exact path with spaces already in summary must NOT duplicate `Session approval:`.
    let grant1 = PermissionGrant::Path {
        tool: "edit_file".into(),
        path: spaced.to_string_lossy().into_owned(),
    };
    let mut preview1 = tools::PermissionPreview::new("space-exact", "edit docs/design notes.md");
    preview1.display = Some(tools::ToolDisplayData::Edit(tools::EditDisplay {
        path: spaced.to_string_lossy().into_owned(),
        kind: tools::EditKind::Update,
        prior_existence_unknown: false,
        additions: 1,
        deletions: 0,
        line_count: None,
        preview: None,
        hunks: Vec::new(),
    }));
    let mut req1 = Box::pin(tools::PermissionHandle::request_preview(
        &*host,
        "edit_file",
        &preview1,
        Some(grant1),
    ));
    let ask1 = tokio::select! {
        ask = asks.recv() => ask.unwrap(),
        _ = &mut req1 => panic!("must prompt"),
    };
    queue_permission_ask(&mut rt, &mut view, ask1);
    view.draw().unwrap();
    assert!(
        !buffer_has(&view, "Scope:"),
        "exact space-containing path in summary must suppress duplicate Session approval line:\n{}",
        view.test_backend()
    );
    rt.active_ask.take().unwrap().cancel();
    assert_eq!(req1.await, tools::PermissionDecision::Cancelled);

    // 2. Superstring path (`.bak` suffix) in summary must STILL display explicit `Session approval:`.
    let grant2 = PermissionGrant::Path {
        tool: "write_file".into(),
        path: spaced.to_string_lossy().into_owned(),
    };
    let preview2 =
        tools::PermissionPreview::new("space-prefix-only", "write_file docs/design notes.md.bak?");
    let mut req2 = Box::pin(tools::PermissionHandle::request_preview(
        &*host,
        "write_file",
        &preview2,
        Some(grant2),
    ));
    let ask2 = tokio::select! {
        ask = asks.recv() => ask.unwrap(),
        _ = &mut req2 => panic!("must prompt"),
    };
    queue_permission_ask(&mut rt, &mut view, ask2);
    view.draw().unwrap();
    assert!(
        buffer_has(&view, "Session approval: write_file docs/design notes.md"),
        "superstring `.bak` path in summary must not suppress explicit Session approval:\n{}",
        view.test_backend()
    );
    rt.active_ask.take().unwrap().cancel();
    assert_eq!(req2.await, tools::PermissionDecision::Cancelled);
}

#[test]
fn child_permission_card_always_states_subagent_session_only_scope() {
    use crate::ui::PermissionCardSnapshot;
    use tools::{PermissionPreview, ToolDisplayData};

    let mut v = TuiView::headless_for_test(90, 24);
    let snap = PermissionCardSnapshot {
        prompt_id: uuid::Uuid::now_v7(),
        name: "bash".into(),
        summary: "cargo test".into(),
        preview: Some(PermissionPreview {
            requirement: Default::default(),
            call_id: "c-child-scope".into(),
            summary: "cargo test".into(),
            display: Some(ToolDisplayData::Execute(tools::ExecuteDisplay {
                command: "cargo test".into(),
                task_id: None,
                terminal_id: None,
            })),
            source_agent_id: Some("sess-worker".into()),
            execution_owner: None,
            source_agent_path: Some("/root/worker-1".into()),
            source_session_id: Some("sess-worker".into()),
            classifier_reason: None,
        }),
        can_allow_session: true,
        can_guide: true,
        grant_label: Some("cargo test".into()),
    };
    v.set_permission_card(Some(&snap));
    v.draw().unwrap();
    let rendered = buffer_text(&v);
    assert!(
        rendered.contains("Scope: cargo test")
            && rendered.contains("Session grant · /root/worker-1 only"),
        "child ask must explicitly scope session grant to subagent session:\n{rendered}"
    );
    assert!(
        !rendered.contains("Session approval:"),
        "child ask should explicitly name the requesting agent:\n{rendered}"
    );
}

mod rail7b2_tests {
    use super::super::subagents::{answer_key, approval_ask, approval_view, paint_approval};
    use super::*;
    use crate::session_ui::{
        drop_agent_permission_asks, queue_permission_ask, settle_idle_permissions,
        TerminalEventCapture,
    };
    use crate::session_ui_tests::test_runtime;
    use tokio::sync::oneshot::error::TryRecvError;
    use tools::{ApprovalReply, PermissionDecision, PermissionGrant};

    fn position(v: &TuiView, label: &str) -> (u16, u16) {
        let y =
            find_row(v, label).unwrap_or_else(|| panic!("missing {label}: {}", v.test_backend()));
        let line = buffer_row(v, y);
        (line[..line.find(label).unwrap()].width() as u16, y)
    }

    #[test]
    fn approval8c_pending_digit_rollover_disarms_click() {
        let mut rt = test_runtime();
        let mut v = approval_view(45, 24, None);
        v.input.set_text("unsent draft");
        let (ask, mut rx) = approval_ask(Some("reviewer"));
        let id = ask.prompt_id;
        queue_permission_ask(&mut rt, &mut v, ask);
        paint_approval(&rt, &mut v);
        assert_eq!(v.handle_crossterm(key_code(KeyCode::Tab)), None);
        paint_approval(&rt, &mut v);
        for overlap in [false, true] {
            v.set_pending_approval_count(id, 9);
            paint_approval(&rt, &mut v);
            let (left, y) = position(&v, "F6 View agent");
            let x = if overlap {
                left + "F6 View agent".width() as u16 - 1
            } else {
                left
            };
            assert_eq!(v.handle_crossterm(mouse_down(x, y)), None);
            v.set_pending_approval_count(id, 10);
            paint_approval(&rt, &mut v);
            assert!(
                buffer_has(&v, "+10") && buffer_has(&v, "F6 Agent"),
                "{}",
                v.test_backend()
            );
            let (new_left, new_y) = position(&v, "F6 Agent");
            assert_eq!(new_y, y);
            assert_eq!(
                (new_left..new_left + "F6 Agent".width() as u16).contains(&x),
                overlap
            );
            assert_eq!(v.handle_crossterm(mouse_up(x, y)), None);
            assert_eq!(v.active_subagent_path(), None);
            assert_eq!(v.permission.as_ref().unwrap().prompt_id, Some(id));
            assert_eq!(v.input.buffer(), "unsent draft");
            assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
        }
    }

    #[test]
    fn approval8c_source_matrix() {
        for (start, case) in [
            (None, "live"),
            (Some("/root/reviewer"), "live"),
            (Some("/root/b"), "live"),
            (Some("/root/b"), "history"),
            (Some("/root/b"), "missing"),
            (Some("/root/b"), "agent"),
            (Some("/root/b"), "conflict"),
        ] {
            let mut rt = test_runtime();
            let mut v = approval_view(120, 36, start);
            let (mut ask, mut rx) = approval_ask(Some("reviewer"));
            let p = ask.preview.as_mut().unwrap();
            let mut who = "/root/reviewer".to_owned();
            match case {
                "missing" => {
                    p.source_agent_path = Some("  ".into());
                    who = p.source_session_id.clone().unwrap();
                }
                "agent" => {
                    p.source_agent_path = None;
                    p.source_session_id = None;
                    who = "reviewer-id".into();
                    p.source_agent_id = Some(who.clone());
                }
                "history" | "conflict" => {
                    let mut rows = v.subagents.clone();
                    if case == "history" {
                        let b = rows
                            .iter_mut()
                            .find(|s| s.canonical_path == "/root/b")
                            .unwrap();
                        b.resident = false;
                        b.status = tools::AgentStatus::Shutdown;
                    } else {
                        let mut other = rows
                            .iter()
                            .find(|s| s.canonical_path == "/root/reviewer")
                            .unwrap()
                            .clone();
                        other.session_id = "other".into();
                        rows.push(other);
                    }
                    v.set_subagents(&rows);
                }
                _ => {}
            }
            ask.grant = Some(PermissionGrant::Command {
                command: "cargo test retry".into(),
            });
            queue_permission_ask(&mut rt, &mut v, ask);
            paint_approval(&rt, &mut v);
            for label in [
                format!("Run · {who}"),
                format!("Session grant · {who} only"),
                "Allow for agent session".into(),
                "Scope: cargo test retry".into(),
            ] {
                assert!(
                    card_has(&v, &label),
                    "{case}: {label}: {}",
                    v.test_backend()
                );
            }
            assert_eq!(
                buffer_has(&v, "F6 "),
                matches!(case, "live" | "history") && start != Some("/root/reviewer"),
                "{case}: {}",
                v.test_backend()
            );
            answer_key(&mut rt, &mut v, key('a'));
            assert_eq!(
                rx.try_recv().unwrap(),
                ApprovalReply::Decision(PermissionDecision::AllowSession)
            );
        }
    }

    #[test]
    fn approval8c_header_width_sweep() {
        for agent in [true, false] {
            let mut rt = test_runtime();
            let mut v = approval_view(40, 24, (!agent).then_some("/root/b"));
            let (ask, _rx) = approval_ask(agent.then_some("reviewer"));
            let id = ask.prompt_id;
            queue_permission_ask(&mut rt, &mut v, ask);
            for n in [2, 0, 12] {
                v.set_pending_approval_count(id, n);
                for width in (32..=80).chain(20..32) {
                    super::super::rail::resize_view(
                        &mut v,
                        width
                            + match width {
                                20..=31 => 6,
                                70.. => 38,
                                _ => 8,
                            },
                        24,
                    );
                    let header = v.geometry.card_layout.as_ref().unwrap().header;
                    let title = buffer_row_in(&v, header, header.y);
                    assert_eq!(header.width, width);
                    let screen = v.test_backend().to_string();
                    assert_eq!(screen.matches("F6 ").count(), 1, "{screen}");
                    assert_eq!(
                        title.contains(" more") || title.contains(" +"),
                        n != 0,
                        "{title}"
                    );
                    if agent && n == 2 {
                        let expected = match width {
                            31 => "Run · 2 more pending",
                            32 => "Run · /root/reviewer +2 F6 Agent",
                            37 => "+2 F6 View agent",
                            38 | 45 => "· 2 more ",
                            46 | 50 => "· 2 more pending",
                            51 => "F6 View agent",
                            _ => continue,
                        };
                        assert!(title.contains(expected), "{width}: {title}");
                    }
                }
            }
        }
    }

    #[test]
    fn approval8c_child_scope_and_navigation() {
        let mut rt = test_runtime();
        let mut v = approval_view(40, 14, None);
        let (mut ask, mut rx) = approval_ask(Some("reviewer"));
        let command = "cargo test -p shell --lib";
        let Some(tools::ToolDisplayData::Execute(run)) = &mut ask.preview.as_mut().unwrap().display
        else {
            unreachable!()
        };
        run.command = command.into();
        ask.grant = Some(PermissionGrant::Command {
            command: command.into(),
        });
        let (b, _b) = approval_ask(Some("b"));
        let (c, _c) = approval_ask(None);
        for pending in [ask, b, c] {
            queue_permission_ask(&mut rt, &mut v, pending);
        }
        paint_approval(&rt, &mut v);
        for label in [
            "Run · /root/reviewer +2 F6 Agent",
            "Scope: cargo test -p shell --lib",
            "Agent: /root/reviewer only",
        ] {
            assert!(card_has(&v, label), "{label}: {}", v.test_backend());
        }
        super::super::rail::resize_view(&mut v, 55, 16);
        paint_approval(&rt, &mut v);
        assert!(card_has(&v, "Session grant · /root/reviewer only"));
        answer_key(&mut rt, &mut v, key('a'));
        assert_eq!(
            rx.try_recv().unwrap(),
            ApprovalReply::Decision(PermissionDecision::AllowSession)
        );
    }

    #[test]
    fn rail7b2_source_and_choices() {
        for tool in ["bash", "edit_file"] {
            for reusable in [false, true] {
                for ch in ['1', '2', '3', '4', 'a'] {
                    if !reusable && ch == '4' {
                        continue;
                    }
                    let mut rt = test_runtime();
                    let mut v = approval_view(150, 40, Some("/root/b"));
                    let (mut ask, mut rx) = approval_ask(Some("reviewer"));
                    ask.name = tool.into();
                    let p = ask.preview.as_mut().unwrap();
                    if tool == "edit_file" {
                        p.display = edit_permission_preview("child.rs").display;
                    }
                    if reusable {
                        ask.grant = Some(if tool == "bash" {
                            PermissionGrant::Command {
                                command: "cargo test retry".into(),
                            }
                        } else {
                            PermissionGrant::Path {
                                tool: tool.into(),
                                path: "child.rs".into(),
                            }
                        });
                    } else {
                        p.requirement = tools::PermissionRequirement::CallOnly;
                    }
                    let call_id = p.call_id.clone();
                    v.apply_event(&SessionEvent::ToolStarted {
                        call_id: call_id.clone(),
                        name: "read_file".into(),
                        summary: "parent.rs".into(),
                        display: None,
                    });
                    let parent = |v: &TuiView| {
                        v.transcript
                            .entries()
                            .iter()
                            .find_map(|e| match e {
                                TranscriptEntry::Tool {
                                    call_id: Some(id),
                                    summary,
                                    status,
                                    ..
                                } if id == &call_id => Some((summary.clone(), *status)),
                                _ => None,
                            })
                            .unwrap()
                    };
                    let before = parent(&v);
                    queue_permission_ask(&mut rt, &mut v, ask);
                    for expected in [Some("/root/b"), Some("/root/reviewer")] {
                        paint_approval(&rt, &mut v);
                        assert_eq!(v.active_subagent_path(), expected);
                        for label in [
                            "/root/reviewer",
                            "1. Allow once",
                            if tool == "bash" {
                                "cargo test retry"
                            } else {
                                "1 + new_value"
                            },
                            if reusable { "3. Deny" } else { "2. Deny" },
                            if reusable {
                                "4. Deny and guide"
                            } else {
                                "3. Deny and guide"
                            },
                        ] {
                            assert!(buffer_has(&v, label), "{label}: {}", v.test_backend());
                        }
                        assert_eq!(buffer_has(&v, "2. Allow for agent session"), reusable);
                        assert_eq!(
                            buffer_has(&v, "Session grant · /root/reviewer only"),
                            reusable
                        );
                        assert_eq!(parent(&v), before);
                        if expected == Some("/root/b") {
                            assert_eq!(v.handle_crossterm(key_code(KeyCode::F(6))), None);
                        } else {
                            assert!(!buffer_has(&v, "F6"));
                        }
                    }
                    if !reusable && ch == 'a' {
                        assert_eq!(v.handle_crossterm(key(ch)), None);
                        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
                        continue;
                    }
                    answer_key(&mut rt, &mut v, key(ch));
                    let expected = match (reusable, ch) {
                        (_, '1') => ApprovalReply::Decision(PermissionDecision::Allow),
                        (true, '2' | 'a') => {
                            ApprovalReply::Decision(PermissionDecision::AllowSession)
                        }
                        (false, '2') | (true, '3') => {
                            ApprovalReply::Decision(PermissionDecision::Deny)
                        }
                        _ => {
                            paint_approval(&rt, &mut v);
                            type_chars(&mut v, "revise");
                            answer_key(&mut rt, &mut v, key_enter());
                            ApprovalReply::DenyWithGuidance("revise".into())
                        }
                    };
                    assert_eq!(rx.try_recv().unwrap(), expected);
                    assert_eq!(parent(&v), before);
                    assert!(v.permission.is_none() && rt.active_ask.is_none());
                }
            }
        }
    }

    #[test]
    fn rail7b2_pending_without_reinstall() {
        let mut rt = test_runtime();
        let mut v = approval_view(120, 36, None);
        let (a, mut a_rx) = approval_ask(Some("reviewer"));
        queue_permission_ask(&mut rt, &mut v, a);
        paint_approval(&rt, &mut v);
        v.handle_crossterm(key_code(KeyCode::Down));
        let (b, mut b_rx) = approval_ask(Some("b"));
        let (c, c_rx) = approval_ask(Some("c"));
        queue_permission_ask(&mut rt, &mut v, b);
        queue_permission_ask(&mut rt, &mut v, c);
        paint_approval(&rt, &mut v);
        assert!(buffer_has(&v, "2 more pending"));
        assert_eq!(v.permission.as_ref().unwrap().selected, 1);
        v.set_pending_approval_count(uuid::Uuid::now_v7(), 42);
        assert!(!v.dirty);
        assert_eq!(v.permission.as_ref().unwrap().pending_count, 2);
        answer_key(&mut rt, &mut v, key('c'));
        paint_approval(&rt, &mut v);
        type_chars(&mut v, "please change");
        v.handle_crossterm(key_code(KeyCode::Left));
        let draft = |v: &TuiView| {
            let g = &v.permission.as_ref().unwrap().guidance_editor;
            (g.buffer.clone(), g.cursor)
        };
        let before = draft(&v);
        assert!(!drop_agent_permission_asks(&mut rt, &mut v, "/root/b"));
        assert_eq!(
            b_rx.try_recv().unwrap(),
            ApprovalReply::Decision(PermissionDecision::Cancelled)
        );
        paint_approval(&rt, &mut v);
        assert!(buffer_has(&v, "1 more pending"));
        assert_eq!(draft(&v), before);
        drop(c_rx);
        settle_idle_permissions(&mut rt, &mut v);
        paint_approval(&rt, &mut v);
        assert!(!buffer_has(&v, "more pending"));
        assert_eq!(draft(&v), before);
        assert!(matches!(a_rx.try_recv(), Err(TryRecvError::Empty)));
        assert!(v.permission.as_ref().unwrap().guidance_active);
    }

    #[test]
    fn rail7b2_promotion_is_fifo() {
        let mut rt = test_runtime();
        let mut v = approval_view(120, 36, None);
        let (a, mut a_rx) = approval_ask(Some("reviewer"));
        let (b, b_rx) = approval_ask(Some("reviewer"));
        let (c, mut c_rx) = approval_ask(None);
        let (a_id, c_id) = (a.prompt_id, c.prompt_id);
        for ask in [a, b, c] {
            queue_permission_ask(&mut rt, &mut v, ask);
        }
        paint_approval(&rt, &mut v);
        assert!(buffer_has(&v, "2 more pending"));
        let old = TerminalEventCapture::default().capture(key('n'), Some(a_id));
        v.handle_crossterm(key_code(KeyCode::F(6)));
        paint_approval(&rt, &mut v);
        assert!(buffer_has(&v, "2 more pending"));
        drop(b_rx);
        answer_key(&mut rt, &mut v, key('y'));
        assert_eq!(
            a_rx.try_recv().unwrap(),
            ApprovalReply::Decision(PermissionDecision::Allow)
        );
        paint_approval(&rt, &mut v);
        assert_eq!(rt.active_ask.as_ref().unwrap().prompt_id, c_id);
        assert!(!buffer_has(&v, "more pending"));
        assert!(old.route(&rt, &mut v).is_none());
        assert!(matches!(c_rx.try_recv(), Err(TryRecvError::Empty)));
        answer_key(&mut rt, &mut v, key('n'));
        paint_approval(&rt, &mut v);
        assert!(v.permission.is_none() && !buffer_has(&v, "more pending"));
        v.set_pending_approval_count(c_id, 1);
        assert!(!v.dirty && v.permission.is_none());
    }

    #[test]
    fn rail7b2_legacy_f6_held_before_tab_cannot_activate_review() {
        let mut rt = test_runtime();
        let mut v = approval_view(120, 36, None);
        v.input.set_text("draft");
        let (ask, mut rx) = approval_ask(Some("reviewer"));
        let id = Some(ask.prompt_id);
        queue_permission_ask(&mut rt, &mut v, ask);
        paint_approval(&rt, &mut v);
        assert!(!buffer_has(&v, "F6 "));
        let mut reader = TerminalEventCapture::default();
        let f6 = KeyCode::F(6);
        for code in [f6, KeyCode::Tab] {
            assert_eq!(reader.capture(key_code(code), id).route(&rt, &mut v), None);
        }
        paint_approval(&rt, &mut v);
        assert!(buffer_has(&v, "F6 View agent"));
        assert_eq!(reader.capture(key_code(f6), id).route(&rt, &mut v), None);
        assert_eq!(
            v.active_subagent_path(),
            None,
            "held F6 activated a new entry"
        );
        assert_eq!(v.input.buffer(), "draft");
        let release = Event::Key(KeyEvent::new_with_kind(
            f6,
            KeyModifiers::NONE,
            KeyEventKind::Release,
        ));
        assert_eq!(reader.capture(release, id).route(&rt, &mut v), None);
        assert_eq!(reader.capture(key_code(f6), id).route(&rt, &mut v), None);
        assert_eq!(v.active_subagent_path(), Some("/root/reviewer"));
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
    }

    #[test]
    fn rail7b2_focus() {
        for focus in [
            PermissionFocus::Composer,
            PermissionFocus::Queue,
            PermissionFocus::Overlay,
            PermissionFocus::Review,
        ] {
            let mut rt = test_runtime();
            let mut v = approval_view(120, 36, None);
            let (ask, mut rx) = approval_ask(Some("reviewer"));
            match focus {
                PermissionFocus::Composer => v.input.set_text("draft"),
                PermissionFocus::Queue => {
                    seed_two_queued(&mut v);
                    focus_queue(&mut v);
                }
                PermissionFocus::Overlay => {
                    v.overlay(OverlayCommand::Open(OverlayOpen::Settings {
                        snapshot: sample_snapshot(),
                    }));
                    type_chars(&mut v, "/query");
                }
                _ => {}
            }
            queue_permission_ask(&mut rt, &mut v, ask);
            paint_approval(&rt, &mut v);
            let header = v.geometry.card_layout.as_ref().unwrap().header;
            let (x, y) = (header.right() - 5, header.y);
            if focus == PermissionFocus::Review {
                answer_key(&mut rt, &mut v, key('c'));
                paint_approval(&rt, &mut v);
                type_chars(&mut v, "guide");
            }
            assert!(!buffer_has(&v, "F6 "));
            let before = v.input_draft();
            for e in [key_code(KeyCode::F(6)), mouse_down(x, y), mouse_up(x, y)] {
                assert_eq!(v.handle_crossterm(e), None);
            }
            assert_eq!(v.active_subagent_path(), None);
            assert_eq!(v.permission.as_ref().unwrap().focus, focus);
            assert_eq!(v.input_draft(), before);
            if focus == PermissionFocus::Overlay {
                assert_eq!(v.overlays.modal_list.query, "query");
            }
            if focus == PermissionFocus::Review {
                assert_eq!(
                    v.permission.as_ref().unwrap().guidance_editor.buffer,
                    "guide"
                );
                answer_key(&mut rt, &mut v, key_code(KeyCode::Esc));
            } else {
                assert!(buffer_has(&v, "Tab review approval"));
                v.handle_crossterm(key_code(KeyCode::Tab));
            }
            v.handle_crossterm(key_code(KeyCode::F(6)));
            assert_eq!(v.active_subagent_path(), None);
            paint_approval(&rt, &mut v);
            v.handle_crossterm(key_code(KeyCode::F(6)));
            assert_eq!(v.active_subagent_path(), Some("/root/reviewer"));
            assert!(v.input.is_empty());
            assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
        }
    }

    #[test]
    fn rail7b2_visible_label_and_fallback() {
        let mut rt = test_runtime();
        let mut v = approval_view(61, 24, None);
        let (a, mut rx) = approval_ask(Some("reviewer"));
        let (b, _b) = approval_ask(Some("b"));
        let (c, _c) = approval_ask(None);
        for ask in [a, b, c] {
            queue_permission_ask(&mut rt, &mut v, ask);
        }
        for theme in [
            ThemePreference::Oscura,
            ThemePreference::Paper,
            ThemePreference::Terminal,
            ThemePreference::NeonPink,
            ThemePreference::KittyPink,
        ] {
            v.set_theme(theme);
            paint_approval(&rt, &mut v);
            let header = v.geometry.card_layout.as_ref().unwrap().header;
            assert_eq!(
                buffer_row_in(&v, header, header.y),
                "Run · /root/reviewer · 2 more pending   F6 View agent"
            );
            let cell = cell_of_text(&v, header.y, "F6");
            assert_eq!(cell.bg, rgb(palette(theme).permission_bg));
            assert_eq!(cell.fg, rgb(palette(theme).fg));
            crate::tui::theme::assert_readable_contrast(
                theme,
                palette(theme).fg,
                palette(theme).permission_bg,
            );
        }
        super::super::rail::resize_view(&mut v, 29, 24);
        rt.publish_presented_permission(&v);
        let (x, y) = position(&v, "F6 ");
        assert!(
            v.geometry
                .card_layout
                .as_ref()
                .unwrap()
                .header
                .contains(Position::new(x, y)),
            "{}",
            v.test_backend()
        );
        assert!(buffer_has(&v, "Esc deny"));
        assert_eq!(v.handle_crossterm(mouse_down(x, y)), None);
        assert_eq!(v.handle_crossterm(mouse_up(x, y)), None);
        assert_eq!(v.active_subagent_path(), Some("/root/reviewer"));
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
    }

    #[test]
    fn rail7b2_hidden_label_is_keyboard_only() {
        let mut rt = test_runtime();
        let mut v = approval_view(20, 6, None);
        let (ask, mut rx) = approval_ask(Some("reviewer"));
        queue_permission_ask(&mut rt, &mut v, ask);
        let stale = Instant::now();
        paint_approval(&rt, &mut v);
        assert!(!buffer_has(&v, "F6"));
        assert_eq!(v.handle_crossterm_at(key_code(KeyCode::F(6)), stale), None);
        let header = v.geometry.card_layout.as_ref().unwrap().header;
        let x = header.right() - 1;
        v.handle_crossterm(mouse_down(x, header.y));
        v.handle_crossterm(mouse_up(x, header.y));
        assert_eq!(v.active_subagent_path(), None);
        assert_eq!(v.handle_crossterm(key_code(KeyCode::F(6))), None);
        assert_eq!(v.active_subagent_path(), Some("/root/reviewer"));
        assert_eq!(v.handle_crossterm(key('y')), None);
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
    }

    #[test]
    fn approval8b_footer_navigation_owns_only_its_label() {
        let mut rt = test_runtime();
        let mut v = approval_view(26, 24, None);
        // Permission +2 and F6 Agent cannot share a 20-cell header.
        let (mut ask, _rx) = approval_ask(Some("reviewer"));
        ask.name = "read_file".into();
        ask.preview.as_mut().unwrap().display = None;
        let id = ask.prompt_id;
        queue_permission_ask(&mut rt, &mut v, ask);
        v.set_pending_approval_count(id, 2);
        paint_approval(&rt, &mut v);
        assert!(card_has(&v, "Permission · 2 more"), "{}", v.test_backend());
        let y = footer_row(&v);
        let line = buffer_row(&v, y);
        assert_eq!(
            line.trim(),
            "Esc deny · F6 View agent",
            "{}",
            v.test_backend()
        );
        assert!(!card_has(&v, "F6"));
        let x = line.split_once("F6").unwrap().0.width() as u16;
        for col in [x - 1, x + "F6 View agent".width() as u16, x] {
            assert_eq!(v.active_subagent_path(), None);
            assert_eq!(v.handle_crossterm(mouse_down(col, y)), None);
            assert_eq!(v.handle_crossterm(mouse_up(col, y)), None);
        }
        assert_eq!(v.active_subagent_path(), Some("/root/reviewer"));
        paint_approval(&rt, &mut v);
        assert!(!buffer_has(&v, "F6"));
    }

    #[test]
    fn rail7b2_navigation_labels_stop_at_the_named_destination() {
        use crate::tui::app::permission_navigation::{approval_chrome, ApprovalTarget};
        let agent = ApprovalTarget::Agent {
            session_id: "a".into(),
            path: "/root/a".into(),
        };
        for (target, short, full) in [
            (agent, "F6 Agent", "F6 View agent"),
            (ApprovalTarget::Root, "F6 Root", "F6 View root"),
        ] {
            let title = "Permission required";
            let min = (title.width() + 1 + short.width()) as u16;
            let max = (title.width() + 1 + full.width()) as u16;
            for width in min - 1..=max {
                let header = Rect::new(0, 0, width, 1);
                let budget = crate::tui::app::permission_navigation::approval_header_budget(
                    title,
                    width as usize,
                    Some(&target),
                    0,
                );
                let chrome = approval_chrome(title, header, "", Rect::default(), &budget);
                if width < min {
                    assert_eq!(chrome.title, title);
                    assert!(chrome.nav_rect.is_none());
                } else {
                    let label = if width == max { full } else { short };
                    assert!(chrome.title.ends_with(label), "{}", chrome.title);
                    assert_eq!(chrome.nav_rect.unwrap().width as usize, label.width());
                }
            }
        }
    }

    #[test]
    fn rail7b2_pending_count_survives_shorter_navigation_labels() {
        let mut rt = test_runtime();
        let mut v = approval_view(60, 24, None);
        let (a, mut rx) = approval_ask(Some("reviewer"));
        let (b, _b) = approval_ask(Some("b"));
        let (c, _c) = approval_ask(None);
        for ask in [a, b, c] {
            queue_permission_ask(&mut rt, &mut v, ask);
        }
        super::super::rail::resize_view(&mut v, 40, 24);
        assert!(
            buffer_has(&v, "Run · /root/reviewer +2 F6 Agent"),
            "{}",
            v.test_backend()
        );
        for width in 46..=58 {
            super::super::rail::resize_view(&mut v, width, 24);
            rt.publish_presented_permission(&v);
            let header = v.geometry.card_layout.as_ref().unwrap().header;
            let title = buffer_row_in(&v, header, header.y);
            assert!(
                title.starts_with("Run · /root/reviewer · 2 more"),
                "{width}: {title}"
            );
            assert_eq!(title.matches("F6 ").count(), 1, "{width}: {title}");
            if (46..=50).contains(&header.width) {
                assert!(
                    title.contains("2 more pending") && title.ends_with("F6 Agent"),
                    "{width}: {title}"
                );
            }
        }
        super::super::rail::resize_view(&mut v, 55, 24);
        rt.publish_presented_permission(&v);
        let (x, y) = position(&v, "F6 Agent");
        let (count, _) = position(&v, "2 more pending");
        v.handle_crossterm(mouse_down(count, y));
        v.handle_crossterm(mouse_up(count, y));
        assert_eq!(v.active_subagent_path(), None);
        v.handle_crossterm(mouse_down(x, y));
        v.handle_crossterm(mouse_up(x, y));
        assert_eq!(v.active_subagent_path(), Some("/root/reviewer"));
        paint_approval(&rt, &mut v);
        assert!(buffer_has(&v, "2 more pending") && !buffer_has(&v, "F6"));
        v.handle_crossterm(mouse_down(x, y));
        v.handle_crossterm(mouse_up(x, y));
        assert_eq!(v.active_subagent_path(), Some("/root/reviewer"));
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
    }

    #[test]
    fn rail7b2_geometry() {
        let mut rt = test_runtime();
        let mut v = approval_view(120, 36, None);
        assert_eq!(v.handle_crossterm(key_code(KeyCode::F(6))), None);
        let (a, mut rx) = approval_ask(Some("reviewer"));
        let (b, _b) = approval_ask(Some("b"));
        let (c, _c) = approval_ask(None);
        for ask in [a, b, c] {
            queue_permission_ask(&mut rt, &mut v, ask);
        }
        let sizes = [
            (120, 36),
            (80, 24),
            (78, 24),
            (77, 24),
            (55, 14),
            (40, 12),
            (20, 7),
            (20, 6),
            (20, 0),
        ];
        for (w, h) in sizes.into_iter().chain(sizes.into_iter().rev()) {
            super::super::rail::resize_view(&mut v, w, h);
            rt.publish_presented_permission(&v);
            let text = buffer_text(&v);
            assert_eq!(
                text.matches("F6 ").count(),
                usize::from(h >= 7),
                "{w}x{h}: {text}"
            );
            if w >= 40 {
                let header = v.geometry.card_layout.as_ref().unwrap().header;
                let title = buffer_row_in(&v, header, header.y);
                if header.width >= 46 {
                    assert!(title.contains("2 more pending"), "{text}");
                } else {
                    // A shorter safety hint can leave room for the longer count.
                    assert!(title.contains("2 more") || title.contains("+2"), "{text}");
                }
            }
            if h > 0 && (40..=55).contains(&w) {
                assert!(text.contains("Esc deny"), "{text}");
            }
            if h == 6 {
                assert!(text.contains("Resize"), "{text}");
            }
            if h == 0 {
                v.handle_crossterm(key_code(KeyCode::F(6)));
                assert_eq!(v.active_subagent_path(), None);
            }
        }
        for (w, h) in [(55, 14), (40, 12), (20, 7), (20, 6)] {
            let mut session = test_runtime();
            let mut view = approval_view(w, h, None);
            let (ask, mut reply) = approval_ask(Some("reviewer"));
            queue_permission_ask(&mut session, &mut view, ask);
            paint_approval(&session, &mut view);
            for _ in 0..2 {
                assert_eq!(view.handle_crossterm(key_code(KeyCode::F(6))), None);
                assert_eq!(
                    view.active_subagent_path(),
                    Some("/root/reviewer"),
                    "{w}x{h}"
                );
                paint_approval(&session, &mut view);
                assert!(!buffer_has(&view, "F6"));
                assert!(matches!(reply.try_recv(), Err(TryRecvError::Empty)));
            }
        }
        for kind in [KeyEventKind::Release, KeyEventKind::Repeat] {
            v.handle_crossterm(Event::Key(KeyEvent::new_with_kind(
                KeyCode::F(6),
                KeyModifiers::NONE,
                kind,
            )));
        }
        v.handle_crossterm(key_mod(KeyCode::F(6), KeyModifiers::SHIFT));
        let (x, y) = position(&v, "F6 View agent");
        let (count, _) = position(&v, "2 more pending");
        let (sx, sy) = position(&v, "reviewer (b)");
        v.handle_crossterm(mouse_down(sx, sy));
        v.handle_crossterm(mouse_up(sx, sy));
        paint_approval(&rt, &mut v);
        assert_eq!(v.active_subagent_path(), None);
        v.fail_next_frame_size = true;
        assert!(v.draw().is_err());
        v.handle_crossterm(key_code(KeyCode::F(6)));
        assert_eq!(v.active_subagent_path(), None);
        paint_approval(&rt, &mut v);
        let (_, lines) = permission_overlay::selectable_lines(&v).unwrap();
        let omissions = v.painted_approval_omissions();
        for (row, line) in lines.iter().enumerate() {
            if let Some(line) = line {
                for token in ["F6", "more pending"] {
                    if let Some(i) = line.text.find(token) {
                        assert!(omissions[row].iter().any(|r| r.contains(&i)));
                    }
                }
            }
        }
        for e in [
            mouse_down(count, y),
            mouse_up(count, y),
            mouse_down(x, y),
            mouse_drag(0, 0),
            mouse_up(x, y),
            mouse_down(x, y),
            Event::Resize(120, 36),
        ] {
            assert_eq!(v.handle_crossterm(e), None);
        }
        paint_approval(&rt, &mut v);
        assert_eq!(v.handle_crossterm(mouse_up(x, y)), None);
        assert_eq!(v.active_subagent_path(), None);
        for _ in 0..2 {
            assert_eq!(v.handle_crossterm(mouse_down(x + 3, y)), None);
            assert_eq!(v.handle_crossterm(mouse_up(x + 3, y)), None);
            paint_approval(&rt, &mut v);
            assert_eq!(v.active_subagent_path(), Some("/root/reviewer"));
        }
        assert!(v.permission_text_selection.is_none());
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
    }

    #[test]
    fn rail7b2_switch_keeps_a_fresh_cancel_available_without_a_card_layout() {
        for zero_height in [false, true] {
            let mut rt = test_runtime();
            let mut v = approval_view(120, 36, None);
            let (ask, mut rx) = approval_ask(Some("reviewer"));
            let id = ask.prompt_id;
            queue_permission_ask(&mut rt, &mut v, ask);
            paint_approval(&rt, &mut v);
            let before_switch = Instant::now();
            let cancel = key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL);
            v.handle_crossterm(key_code(KeyCode::F(6)));
            assert_eq!(v.active_subagent_path(), Some("/root/reviewer"));
            if zero_height {
                super::super::rail::resize_view(&mut v, 20, 0);
                rt.publish_presented_permission(&v);
                assert!(v.geometry.card_layout.is_none());
            }
            assert_eq!(v.handle_crossterm_at(cancel.clone(), before_switch), None);
            assert_eq!(v.handle_crossterm(key('y')), None);
            assert_eq!(
                v.handle_crossterm_at(key_code(KeyCode::Esc), before_switch),
                None
            );
            assert_eq!(v.handle_crossterm(key_code(KeyCode::Esc)), None);
            let mut reader = TerminalEventCapture::default();
            let binding = rt.permission.presented_prompt();
            assert_eq!(binding, (!zero_height).then_some(id));
            let stale = reader.capture_at(cancel.clone(), binding, before_switch);
            assert_eq!(stale.route(&rt, &mut v), None);
            let fresh = reader.capture(cancel, binding);
            assert!(matches!(fresh.route(&rt, &mut v),
                Some(InputEvent::SubagentCancel { agent_path, .. }) if agent_path == "/root/reviewer"));
            assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
        }
    }

    #[test]
    fn rail7b2_held_shortcut_explains_how_to_retry_after_switching_views() {
        for kind in [KeyEventKind::Press, KeyEventKind::Repeat] {
            let mut rt = test_runtime();
            let mut v = approval_view(120, 36, None);
            let (ask, mut rx) = approval_ask(Some("reviewer"));
            let id = Some(ask.prompt_id);
            queue_permission_ask(&mut rt, &mut v, ask);
            paint_approval(&rt, &mut v);
            let mut reader = TerminalEventCapture::default();
            let start = Instant::now();
            let stale = reader.capture_at(key('y'), id, start);
            reader
                .capture(key_code(KeyCode::F(6)), id)
                .route(&rt, &mut v);
            assert_eq!(stale.route(&rt, &mut v), None);
            let held = Event::Key(KeyEvent::new_with_kind(
                KeyCode::Char('y'),
                KeyModifiers::NONE,
                kind,
            ));
            let now = start + Duration::from_millis(100);
            assert_eq!(reader.capture_at(held, id, now).route(&rt, &mut v), None);
            paint_approval(&rt, &mut v);
            assert!(buffer_has(&v, "Release"), "{kind:?}: {}", v.test_backend());
            assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
            let retry = reader.capture_at(key('y'), id, now + crate::ui::LEGACY_KEY_IDLE_UNLOCK);
            assert!(matches!(
                retry.route(&rt, &mut v),
                Some(InputEvent::PermissionAction {
                    action: crate::ui::PermissionAction::AllowOnce,
                    ..
                })
            ));
        }
    }

    #[test]
    fn rail7b2_new_request_accepts_its_first_navigation_click() {
        let mut rt = test_runtime();
        let mut v = approval_view(120, 36, None);
        let (a, _a) = approval_ask(Some("reviewer"));
        let (b, mut rx) = approval_ask(Some("b"));
        queue_permission_ask(&mut rt, &mut v, a);
        queue_permission_ask(&mut rt, &mut v, b);
        for path in ["/root/reviewer", "/root/b"] {
            paint_approval(&rt, &mut v);
            let (x, y) = position(&v, "F6 View agent");
            assert_eq!(v.handle_crossterm(mouse_down(x, y)), None);
            assert_eq!(v.handle_crossterm(mouse_up(x, y)), None);
            assert_eq!(v.active_subagent_path(), Some(path));
            if path == "/root/reviewer" {
                paint_approval(&rt, &mut v);
                answer_key(&mut rt, &mut v, key('n'));
            }
        }
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
    }

    #[test]
    fn rail7b2_removed_view_rejects_captured_input_on_same_prompt() {
        let mut rt = test_runtime();
        let mut v = approval_view(120, 36, Some("/root/b"));
        let (ask, mut rx) = approval_ask(Some("reviewer"));
        let id = ask.prompt_id;
        queue_permission_ask(&mut rt, &mut v, ask);
        paint_approval(&rt, &mut v);
        let mut reader = TerminalEventCapture::default();
        let old = [
            key('y'),
            key('n'),
            key_code(KeyCode::Esc),
            key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL),
            key_code(KeyCode::F(6)),
        ]
        .map(|event| reader.capture(event, Some(id)));
        let reviewer = v
            .subagents
            .iter()
            .find(|row| row.canonical_path == "/root/reviewer")
            .unwrap()
            .clone();
        v.set_subagents(&[reviewer]);
        assert_eq!(v.active_subagent_path(), None);
        let awaiting_paint = !v.permission_frame_drawn;
        let before_paint = v.handle_crossterm(key('n'));
        paint_approval(&rt, &mut v);
        for event in old {
            assert_eq!(event.route(&rt, &mut v), None);
            assert_eq!(v.active_subagent_path(), None);
        }
        assert!(awaiting_paint);
        assert_eq!(before_paint, None, "awaiting the new root frame");
        assert_eq!(rt.active_ask.as_ref().unwrap().prompt_id, id);
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
        answer_key(&mut rt, &mut v, key('y'));
        assert_eq!(
            rx.try_recv().unwrap(),
            ApprovalReply::Decision(PermissionDecision::Allow)
        );
    }

    #[test]
    fn rail7b2_long_mcp_label_keeps_requester() {
        for (source, suffix) in [(None, " · /root"), (Some("reviewer"), " · /root/reviewer")] {
            for (width, height) in [(40, 12), (55, 14)] {
                let mut rt = test_runtime();
                let mut v = approval_view(width, height, Some("/root/b"));
                let (mut ask, _rx) = approval_ask(source);
                ask.name = "docs__lookup".into();
                ask.preview.as_mut().unwrap().display =
                    Some(tools::ToolDisplayData::Mcp(tools::McpDisplay {
                        version: 1,
                        server: "docs".into(),
                        tool: "lookup_很长的名字".repeat(6),
                        arguments_preview: r#"{"id":7}"#.into(),
                        arguments_truncated: false,
                        result_preview: String::new(),
                        result_truncated: false,
                        result_unknown: false,
                    }));
                queue_permission_ask(&mut rt, &mut v, ask);
                paint_approval(&rt, &mut v);
                let header = v.geometry.card_layout.as_ref().unwrap().header;
                let line = buffer_row(&v, header.y + 1);
                assert!(
                    line.contains("docs / ") && line.contains(suffix),
                    "{}",
                    v.test_backend()
                );
                assert!(buffer_has(&v, "F6 "));
                let (_, lines) = permission_overlay::selectable_lines(&v).unwrap();
                assert!(lines
                    .iter()
                    .flatten()
                    .any(|l| l.text.starts_with("docs / ") && l.text.ends_with(suffix)));
            }
        }
    }

    #[test]
    fn rail7b2_stale_same_prompt() {
        let mut rt = test_runtime();
        let mut v = approval_view(120, 36, None);
        let (mut ask, mut rx) = approval_ask(Some("reviewer"));
        ask.grant = Some(PermissionGrant::Command {
            command: "cargo test retry".into(),
        });
        let id = Some(ask.prompt_id);
        queue_permission_ask(&mut rt, &mut v, ask);
        paint_approval(&rt, &mut v);
        let mut reader = TerminalEventCapture::default();
        let hit = v.geometry.card_layout.as_ref().unwrap().row_hits[0].1;
        reader
            .capture(mouse_down(hit.x, hit.y), id)
            .route(&rt, &mut v);
        let old = [
            key('y'),
            key('a'),
            key('1'),
            key('3'),
            key_enter(),
            key('n'),
            key_code(KeyCode::Esc),
            key_code(KeyCode::F(6)),
            mouse_up(hit.x, hit.y),
        ]
        .map(|e| reader.capture(e, id));
        assert!(reader
            .capture(key_code(KeyCode::F(6)), id)
            .route(&rt, &mut v)
            .is_none());
        assert_eq!(v.active_subagent_path(), Some("/root/reviewer"));
        // TerminalEvents draws after routing. The direct terminal tests cover
        // the interval before the first redraw.
        assert!(v.permission_frame_drawn);
        paint_approval(&rt, &mut v);
        for e in old {
            assert!(e.route(&rt, &mut v).is_none());
            assert_eq!(v.active_subagent_path(), Some("/root/reviewer"));
        }
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
        let ctrl_c = reader.capture(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL), id);
        assert!(matches!(
            ctrl_c.route(&rt, &mut v),
            Some(InputEvent::SubagentCancel { agent_path, .. }) if agent_path == "/root/reviewer"
        ));
    }
}

#[test]
fn pr19_incomplete_arguments_do_not_page_or_auto_expand() {
    let mut v = TuiView::headless_for_test(40, 12);
    show_echo_preview(&mut v, &format!("{{\"{}", "k".repeat(4096)), true);
    v.draw().unwrap();
    assert!(card_has(&v, "Incomplete arguments"));
    let body = v.geometry.card_layout.as_ref().unwrap().body;
    v.handle_crossterm(key_code(KeyCode::PageDown));
    v.handle_crossterm(mouse_scroll(MouseEventKind::ScrollDown, body.x, body.y));
    let s = v.permission.as_ref().unwrap();
    assert!(!s.expanded);
    assert_eq!(s.body_scroll, 0);
    assert_eq!(v.handle_crossterm(key('y')), None);
    assert_eq!(
        v.handle_crossterm(key('n')),
        Some(InputEvent::Line("n".into()))
    );
}

#[test]
fn pr19_header_retries_navigation_when_footer_is_too_small() {
    use super::subagents::{approval_ask, approval_view, paint_approval};
    use crate::session_ui::queue_permission_ask;
    use crate::session_ui_tests::test_runtime;
    for agent in [true, false] {
        for n in [2, 12] {
            let mut rt = test_runtime();
            let mut v = approval_view(20, 12, (!agent).then_some("/root/b"));
            let (ask, mut rx) = approval_ask(agent.then_some("reviewer"));
            let id = ask.prompt_id;
            queue_permission_ask(&mut rt, &mut v, ask);
            v.set_pending_approval_count(id, n);
            for w in (20..=27).rev() {
                super::rail::resize_view(&mut v, w, 12);
                let l = v.geometry.card_layout.as_ref().unwrap();
                let h = buffer_row_in(&v, l.header, l.header.y);
                let f = buffer_row(&v, footer_row(&v));
                let short = if agent { "F6 Agent" } else { "F6 Root" };
                let fits =
                    3 + short.len() + 1 + format!(" +{n}").len() <= usize::from(l.header.width);
                let foot_fits = "Esc deny · ".width() + short.len()
                    <= usize::from(v.geometry.footer_area.width);
                assert_eq!(
                    h.matches("F6 ").count() + f.matches("F6 ").count(),
                    1,
                    "{w}: {h} | {f}"
                );
                if fits || foot_fits {
                    assert!(h.contains(&format!("+{n}")) || h.contains("more"), "{h}");
                } else {
                    assert!(h.contains(short), "{h}");
                }
            }
            paint_approval(&rt, &mut v);
            v.handle_crossterm(key_code(KeyCode::F(6)));
            assert_eq!(v.active_subagent_path(), agent.then_some("/root/reviewer"));
            assert!(rx.try_recv().is_err());
        }
    }
}

#[test]
fn pr19_legacy_title_shrinks_for_agent_without_pending_count() {
    use super::subagents::{approval_ask, approval_view, paint_approval};
    use crate::session_ui::queue_permission_ask;
    use crate::session_ui_tests::test_runtime;
    let mut rt = test_runtime();
    let mut v = approval_view(26, 24, None);
    let (mut ask, _rx) = approval_ask(Some("reviewer"));
    ask.name = "read_file".into();
    ask.preview.as_mut().unwrap().display = None;
    queue_permission_ask(&mut rt, &mut v, ask);
    paint_approval(&rt, &mut v);
    assert!(card_has(&v, "F6 Agent"), "{}", v.test_backend());
    assert!(!buffer_row(&v, footer_row(&v)).contains("F6"));
}
