use super::*;

fn crowded_view(width: u16, height: u16) -> TuiView {
    let mut v = TuiView::headless_for_test(width, height);
    v.set_model("a-provider-with-a-very-long-model-name");
    v.echo_user("Check the compact layout");
    v.begin_turn();
    v.apply_event(&SessionEvent::TextDelta {
        text: (0..20).map(|n| format!("response line {n}\n")).collect(),
    });
    seed_queued_n(&mut v, 5);
    v.todos = (0..5)
        .map(|n| tools::TodoItem {
            id: n.to_string(),
            content: if n == 4 {
                "current work".into()
            } else {
                format!("task {n}")
            },
            status: if n == 4 {
                tools::TodoStatus::InProgress
            } else {
                tools::TodoStatus::Pending
            },
        })
        .collect();
    v.input.set_text(
        &(0..10)
            .map(|n| format!("draft line {n}"))
            .collect::<Vec<_>>()
            .join("\n"),
    );
    v.toast(
        "Clipboard failed",
        Duration::from_secs(2),
        ToastKind::Danger,
    );
    v
}

#[test]
fn ux_compact_layout_keeps_context_and_complete_cards() {
    for (width, height, minimum) in [(80, 24, 6), (60, 18, 4), (40, 12, 2)] {
        let mut v = crowded_view(width, height);
        v.draw().unwrap();
        assert!(
            v.geometry.transcript_area.height >= minimum,
            "{}",
            v.test_backend()
        );
        assert!(buffer_has(&v, "Clipboard failed"), "{}", v.test_backend());
        assert!(buffer_has(&v, "current work"), "{}", v.test_backend());
        for area in [v.geometry.todo_list_area, v.geometry.queue_list_area] {
            if area.height >= 3 {
                assert_eq!(
                    cell_symbol(&v, area.x, area.bottom() - 1),
                    "╰",
                    "{}",
                    v.test_backend()
                );
                assert_eq!(cell_symbol(&v, area.right() - 1, area.bottom() - 1), "╯");
            }
        }
    }
}

#[test]
fn ux_left_todo_summary_keeps_following_current_item() {
    let mut v = crowded_view(60, 18);
    v.draw().unwrap();
    assert_eq!(v.geometry.rail_area.width, 0);
    assert_eq!(v.geometry.todo_list_area.height, 1);
    assert!(!v.todo_scroll_manual);
    assert_eq!(v.todo_scroll, 4);
    assert!(buffer_has(&v, "current work"), "{}", v.test_backend());
}

#[test]
fn ux_queue_summary_can_be_opened_with_mouse_and_keyboard() {
    let mut v = crowded_view(80, 24);
    v.draw().unwrap();
    let band = v.geometry.queue_list_area;
    assert_eq!(band.height, 1, "{}", v.test_backend());
    v.handle_crossterm(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: band.x + 2,
        row: band.y,
        modifiers: KeyModifiers::NONE,
    }));
    v.draw().unwrap();
    assert!(v.overlays.queue_focused());
    assert!(v.geometry.queue_list_area.height >= 3);
    assert!(v.overlays.queue_visible > 0);
    v.handle_crossterm(key_code(KeyCode::Esc));
    v.clear_input();
    v.handle_crossterm(key_code(KeyCode::Up));
    assert!(v.overlays.queue_focused());
}

#[test]
fn ux_new_output_has_a_header_entry_with_queue_visible() {
    let mut v = TuiView::headless_for_test(40, 12);
    fill_users(&mut v, 40);
    v.draw().unwrap();
    v.handle_crossterm(key_code(KeyCode::PageUp));
    v.apply_event(&SessionEvent::TextDelta {
        text: "fresh output".into(),
    });
    v.draw().unwrap();
    assert!(v.geometry.cue_area.height > 0);
    seed_two_queued(&mut v);
    v.draw().unwrap();
    assert!(v.overlays.queue_painted());
    assert!(v.geometry.cue_area.height > 0);
    assert!(buffer_has(&v, NEW_MESSAGES_CUE), "{}", v.test_backend());
    assert!(!buffer_has(&v, "↓ New output"), "{}", v.test_backend());
    let button = v.geometry.cue_button;
    v.handle_crossterm(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: button.x,
        row: button.y,
        modifiers: KeyModifiers::NONE,
    }));
    v.draw().unwrap();
    assert!(v.follow);
    assert!(!v.new_output);
}

#[test]
fn ux_error_toast_outlasts_success_and_is_retained_in_status() {
    let mut v = TuiView::headless_for_test(80, 24);
    let now = Instant::now();
    v.toast(
        "Clipboard failed",
        Duration::from_secs(2),
        ToastKind::Danger,
    );
    v.draw_at(now).unwrap();
    v.toast(
        "Copied selection",
        Duration::from_millis(1500),
        ToastKind::Info,
    );
    v.toast(
        crate::tui::permission_toggle_notice(true, true),
        Duration::from_secs(2),
        crate::tui::permission_toggle_kind(true, true),
    );
    v.tick(now + Duration::from_secs(3));
    assert!(buffer_has(&v, "Clipboard failed"), "{}", v.test_backend());
    v.tick(now + Duration::from_secs(7));
    v.overlay(OverlayCommand::Open(OverlayOpen::Status { lines: vec![] }));
    let lines = v.overlays.detail_list.as_ref().unwrap().status_lines();
    assert!(lines.iter().any(|(_, value)| value == "Clipboard failed"));
    assert!(lines.iter().any(|(_, value)| value == "Copied selection"));
}

#[test]
fn ux_permission_toggle_does_not_leave_a_stale_enabled_notice() {
    let mut v = TuiView::headless_for_test(80, 24);
    for on in [true, false] {
        v.set_permission_mode(on, false, false);
        v.toast(
            crate::tui::permission_toggle_notice(true, on),
            Duration::from_secs(2),
            crate::tui::permission_toggle_kind(true, on),
        );
        v.draw().unwrap();
    }
    assert!(buffer_has(&v, "Always-approve: off"));
    assert!(!buffer_has(&v, "Always-approve ON"));
}

#[test]
fn ux_error_timer_starts_when_the_message_can_be_seen() {
    let mut v = TuiView::headless_for_test(80, 2);
    let now = Instant::now();
    v.toast(
        "Clipboard failed",
        Duration::from_secs(2),
        ToastKind::Danger,
    );
    v.draw_at(now).unwrap();
    assert!(!buffer_has(&v, "Clipboard failed"));
    v.tick(now + Duration::from_secs(30));
    v.test_backend_mut().resize(80, 24);
    v.handle_crossterm(Event::Resize(80, 24));
    v.draw_at(now + Duration::from_secs(30)).unwrap();
    assert!(buffer_has(&v, "Clipboard failed"), "{}", v.test_backend());
    v.tick(now + Duration::from_secs(35));
    assert!(v.toast.is_some());
    v.tick(now + Duration::from_secs(37));
    assert!(v.toast.is_none());
}

#[test]
fn ux_error_timer_pauses_while_the_window_is_too_short() {
    let mut v = TuiView::headless_for_test(80, 24);
    let now = Instant::now();
    v.toast(
        "Clipboard failed",
        Duration::from_secs(2),
        ToastKind::Danger,
    );
    v.draw_at(now).unwrap();
    v.test_backend_mut().resize(80, 2);
    v.handle_crossterm(Event::Resize(80, 2));
    v.draw_at(now + Duration::from_secs(2)).unwrap();
    assert!(
        !v.needs_frame(),
        "a hidden toast should not spin the idle view"
    );
    v.tick(now + Duration::from_secs(30));
    v.test_backend_mut().resize(80, 24);
    v.handle_crossterm(Event::Resize(80, 24));
    v.draw_at(now + Duration::from_secs(30)).unwrap();
    v.tick(now + Duration::from_secs(33));
    assert!(buffer_has(&v, "Clipboard failed"));
    v.tick(now + Duration::from_secs(35));
    assert!(v.toast.is_none());
}

#[test]
fn ux_status_retains_complete_recent_notifications_without_repeating_them() {
    let mut v = TuiView::headless_for_test(40, 12);
    for n in 0..25 {
        let text = format!("notification {n}");
        v.toast(&text, Duration::from_secs(2), ToastKind::Info);
        v.toast(&text, Duration::from_secs(2), ToastKind::Info);
    }
    let long_error = "复制失败：请检查剪贴板服务。".repeat(20);
    v.toast(&long_error, Duration::from_secs(2), ToastKind::Danger);
    v.draw().unwrap();
    v.overlay(OverlayCommand::Open(OverlayOpen::Status { lines: vec![] }));
    let lines = v.overlays.detail_list.as_ref().unwrap().status_lines();
    assert_eq!(lines.len(), 20);
    assert_eq!(
        lines[0].1, long_error,
        "history must retain the untruncated error"
    );
    assert_eq!(lines[1].1, "notification 24");
    assert_eq!(lines[19].1, "notification 6");
}

#[test]
fn ux_narrow_footer_keeps_actions_and_cancel_without_overflow() {
    let mut v = TuiView::headless_for_test(20, 12);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.draw().unwrap();
    let footer = buffer_row(&v, footer_row(&v));
    assert!(
        footer.contains("Enter steer") && footer.contains("Esc"),
        "{footer:?}"
    );
    v.handle_crossterm(key_code(KeyCode::Esc));
    assert!(v.begin_queue_edit("a".into()));
    v.draw().unwrap();
    let footer = buffer_row(&v, footer_row(&v));
    assert!(
        footer.contains("Enter save") && footer.contains("Esc"),
        "{footer:?}"
    );
    v.set_model("模型名称😀".repeat(20).as_str());
    for width in 0..=80 {
        for (bypass, accept_edits, auto_approve) in [
            (false, false, false),
            (true, false, false),
            (false, true, false),
            (false, false, true),
        ] {
            v.set_permission_mode(bypass, accept_edits, auto_approve);
            assert!(v.prepare_status_line(width).width() <= width);
            assert!(v.prepare_action_line(width, false, false).width() <= width);
        }
    }
}

#[test]
fn ux_footer_keeps_context_actions_and_permission_mode() {
    let mut v = TuiView::headless_for_test(40, 12);
    v.set_model(&"long-model-name".repeat(12));
    v.input.set_text("draft");
    v.draw().unwrap();
    let footer = buffer_row(&v, footer_row(&v));
    let status = buffer_row(&v, status_footer_row(&v));
    assert!(!footer.contains("? help"), "{footer:?}");
    assert_eq!(footer.trim(), "Enter send");
    assert!(
        status.contains("long-model-name") || status.contains('…'),
        "status row should hold the model: {status:?}"
    );
    assert!(!footer.contains("Shift+Enter new line"), "{footer:?}");
    seed_two_queued(&mut v);
    v.draw().unwrap();
    assert!(buffer_has(&v, "Ctrl+Q queue"), "{}", v.test_backend());
    v.set_follow_up_behavior(FollowUpBehavior::Queue);
    v.draw().unwrap();
    assert!(buffer_has(&v, "Enter queue"), "{}", v.test_backend());
    assert!(!buffer_row(&v, footer_row(&v)).contains("Shift+Enter new line"));
    v.set_follow_up_behavior(FollowUpBehavior::Steer);
    v.draw().unwrap();
    assert!(buffer_has(&v, "Enter steer"));
    v.set_permission_mode(true, false, false);
    v.draw().unwrap();
    assert!(buffer_has(&v, "Enter steer") && buffer_has(&v, "always-approve"));
    v.set_permission_mode(false, false, false);
    v.clear_input();
    v.draw().unwrap();
    assert!(!buffer_has(&v, "x interrupt"));
    v.input.set_text("  \n \t");
    v.draw().unwrap();
    assert!(!buffer_has(&v, "x interrupt"));
    assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());
    assert!(v.begin_queue_edit("a".into()));
    v.draw().unwrap();
    assert!(buffer_has(&v, "Enter save"));
    assert!(!buffer_row(&v, footer_row(&v)).contains("Shift+Enter new line"));
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.draw().unwrap();
    assert!(buffer_has(&v, "Enter steer"), "{}", v.test_backend());
}

#[test]
fn error_toast_grows_only_for_visible_rows_and_keeps_the_draft() {
    let mut v = TuiView::headless_for_test(60, 24);
    v.set_input("draft\nsecond line");
    v.draw().unwrap();
    let input = v.geometry.input_area;
    let footer = v.geometry.footer_area;
    let page = v.page;
    for (text, kind, rows) in [
        ("Done\nhidden", ToastKind::Info, 1),
        ("Permission\nhidden", ToastKind::Permission, 1),
        ("Failed", ToastKind::Danger, 1),
        ("Failed\nSet api_key", ToastKind::Danger, 2),
        ("Failed\nSet api_key\nRetry.", ToastKind::Danger, 3),
    ] {
        v.toast(text, Duration::from_secs(2), kind);
        v.draw().unwrap();
        assert_eq!(v.page, page - rows, "{text}\n{}", v.test_backend());
        assert_eq!(v.geometry.input_area, input);
        assert_eq!(v.geometry.footer_area, footer);
        assert_eq!(v.input_text(), "draft\nsecond line");
        assert!(!buffer_has(&v, "hidden"));
        assert!(!buffer_has(&v, "/status"));
        if rows > 1 {
            let y = find_row(&v, "Failed").unwrap();
            assert_eq!(fg_of_text(&v, y, "Failed"), rgb(v.theme.colors().failed));
            assert_eq!(
                fg_of_text(&v, y + 1, "Set api_key"),
                rgb(v.theme.colors().fg_secondary)
            );
        }
    }
    assert!(buffer_has(&v, "Retry."));
}

#[test]
fn error_toast_exactly_three_full_rows_hints_only_when_more_text_follows() {
    let mut v = TuiView::headless_for_test(40, 18);
    let rows = ["a", "b", "c"]
        .map(|s| s.repeat(v.content_cols()))
        .join("\n");
    v.toast(&rows, Duration::from_secs(2), ToastKind::Danger);
    v.draw().unwrap();
    let y = find_row(&v, "aaaa").unwrap();
    assert!(!buffer_has(&v, "/status"));
    let longer = format!("{rows}\nmore");
    v.toast(&longer, Duration::from_secs(2), ToastKind::Danger);
    v.draw().unwrap();
    assert_eq!(find_row(&v, "… · /status"), Some(y + 2));
    assert!(!buffer_has(&v, "more"));
    assert_eq!(v.notifications.back().unwrap().0, longer);
}

#[test]
fn error_toast_rewraps_unicode_after_resize_and_status_keeps_the_full_message() {
    let mut v = TuiView::headless_for_test(20, 24);
    let cluster = "👩‍💻";
    let text = format!(
        "配置错误{}e\u{301}{}",
        cluster.repeat(5),
        "检查模型配置".repeat(5)
    );
    v.toast(&text, Duration::from_secs(2), ToastKind::Danger);
    v.draw().unwrap();
    let y = find_visual_row(&v, "配置错误").unwrap();
    assert_eq!(find_row(&v, "/status"), Some(y + 2), "{}", v.test_backend());
    assert!(buffer_row(&v, y + 2).contains("… · /status"));
    let visible = (y..y + 3)
        .map(|i| visual_buffer_row(&v, i))
        .collect::<String>();
    assert_eq!(visible.matches(cluster).count(), 5);
    assert!(visible.contains("e\u{301}"));
    for (width, height) in [(120, 24), (60, 8), (20, 24)] {
        v.test_backend_mut().resize(width, height);
        v.handle_crossterm(Event::Resize(width, height));
        v.draw().unwrap();
        if width == 120 {
            assert!(find_visual_row(&v, &text).is_some());
            assert!(!buffer_has(&v, "/status"));
        } else {
            let y = find_visual_row(&v, "配置错误").unwrap();
            assert_eq!(
                find_row(&v, "/status"),
                Some(if height == 8 { y } else { y + 2 })
            );
        }
    }
    v.overlay(OverlayCommand::Open(OverlayOpen::Status { lines: vec![] }));
    let history = v.overlays.detail_list.as_ref().unwrap().status_lines();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].1, text);
}

#[test]
fn expanding_and_expiring_error_toast_preserves_scroll_anchor_and_cue() {
    let mut v = TuiView::headless_for_test(80, 24);
    fill_users(&mut v, 60);
    v.draw().unwrap();
    v.handle_crossterm(key_code(KeyCode::PageUp));
    v.draw().unwrap();
    let anchor = v.first_content_line(v.scroll, v.page as usize).unwrap();
    let page = v.page;
    let input = v.geometry.input_area;
    let now = Instant::now();
    v.toast(
        "Failed\nCheck config.toml\nRetry.",
        Duration::from_secs(1),
        ToastKind::Danger,
    );
    v.draw_at(now).unwrap();
    assert_eq!(v.page, page - 3);
    assert_eq!(
        v.first_content_line(v.scroll, v.page as usize),
        Some(anchor)
    );
    assert_eq!(
        v.geometry.cue_area.bottom(),
        find_row(&v, "Failed").unwrap()
    );
    assert_eq!(v.geometry.input_area, input);
    v.tick(now + Duration::from_secs(7));
    v.draw_at(now + Duration::from_secs(7)).unwrap();
    assert_eq!(v.page, page);
    assert!(!v.follow);
    assert_eq!(
        v.first_content_line(v.scroll, v.page as usize),
        Some(anchor)
    );
    assert!(!buffer_has(&v, "Check config.toml"));
}

#[test]
fn long_toast_keeps_permission_layout_and_keyboard_targets() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_permission_ask(Some(("bash", "echo")));
    v.toast("Short", Duration::from_secs(2), ToastKind::Danger);
    v.draw().unwrap();
    let card = v.geometry.card_layout.clone().unwrap();
    let input = v.geometry.input_area;
    v.toast(
        "Failed\nhidden action\nhidden detail",
        Duration::from_secs(2),
        ToastKind::Danger,
    );
    v.draw().unwrap();
    assert_eq!(v.geometry.card_layout.as_ref(), Some(&card));
    assert_eq!(v.permission_layout().unwrap().0, card);
    assert_eq!(v.geometry.input_area, input);
    assert!(buffer_has(&v, "Failed… · /status"));
    assert!(!buffer_has(&v, "hidden action"));
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert_eq!(v.permission.as_ref().unwrap().selected, 1);
}
