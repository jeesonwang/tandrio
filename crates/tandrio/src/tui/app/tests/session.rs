use super::*;

#[test]
fn consecutive_empty_commands_replace_the_previous_notice() {
    let mut view = TuiView::headless_for_test(80, 24);
    for text in [
        "no rewind points recorded yet",
        crate::worktree::NO_MANAGED_WORKTREES,
    ] {
        view.toast(text, Duration::from_secs(2), ToastKind::Info);
        assert_eq!(view.toast.as_ref().unwrap().text, text);
    }
    assert!(view.transcript.entries().is_empty());
}

#[test]
fn session_reset_drops_old_errors_and_recent_notifications() {
    let mut view = TuiView::headless_for_test(80, 24);
    view.toast("old error", Duration::from_secs(6), ToastKind::Danger);
    view.reset_for_session();
    assert!(view.notifications.is_empty());
    assert!(view.toast.is_none());
    view.toast("new session", Duration::from_secs(2), ToastKind::Info);
    assert_eq!(view.toast.as_ref().unwrap().text, "new session");
}

fn worktree_row(name: &str) -> crate::ui::WorktreeRow {
    crate::ui::WorktreeRow {
        name: name.into(),
        status: if name == "beta" {
            crate::ui::WorktreeStatus::Modified
        } else {
            crate::ui::WorktreeStatus::Clean
        },
        locked: false,
        sessions: 1,
        details: format!("path: /tmp/{name}"),
    }
}

#[test]
fn background_failure_hides_an_unterminated_private_key_in_toast_and_status() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.begin_turn();
    v.apply_event(&SessionEvent::TextDelta {
        text: "Working".into(),
    });
    let detail = "build -----BEGIN PRIVATE KEY-----\nU0VDUkVU... [truncated]";
    v.background_task_error(detail, detail, None, None);
    let toast = &v.toast.as_ref().unwrap().text;
    assert!(toast.contains("build") && !toast.contains("U0VDUkVU"));
    let history = &v.notifications.back().unwrap().0;
    assert!(history.contains("build") && !history.contains("U0VDUkVU"));
}

#[test]
fn worktree_window_grows_for_details_and_shrinks_on_return() {
    let mut view = TuiView::headless_for_test(110, 29);
    let mut row = worktree_row("alpha");
    row.details = (0..60)
        .map(|i| format!("detail-{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    view.overlay(OverlayCommand::Open(OverlayOpen::Worktrees {
        lines: vec![row],
    }));
    view.draw().unwrap();
    let popup = view.overlays.modal_chrome.popup_area.unwrap();
    assert_eq!(popup.height, 6);
    assert!(buffer_has(&view, "Enter details"));
    view.handle_crossterm(key_code(KeyCode::Enter));
    view.handle_crossterm(key_code(KeyCode::End));
    view.draw().unwrap();
    assert!(view.overlays.modal_chrome.popup_area.unwrap().height > popup.height);
    assert!(buffer_has(&view, "detail-59"));
    view.handle_crossterm(key_code(KeyCode::Esc));
    view.draw().unwrap();
    assert_eq!(view.overlays.modal_chrome.popup_area, Some(popup));
}

#[test]
fn worktree_browser_lists_and_expands_without_session_notifications() {
    for width in [42, 90] {
        let mut v = TuiView::headless_for_test(width, 20);
        v.toast("unrelated", Duration::from_secs(2), ToastKind::Info);
        v.overlay(OverlayCommand::Open(OverlayOpen::Worktrees {
            lines: vec![worktree_row("alpha"), worktree_row("beta")],
        }));
        assert!(v.overlay_open(OverlayKind::Worktrees));
        assert!(!v.overlay_open(OverlayKind::Status));
        assert_eq!(v.overlays.detail_list.as_ref().unwrap().len(), 2);
        v.draw().unwrap();
        assert!(buffer_has(&v, "Worktrees"));
        assert!(buffer_has(&v, "modified"));
        v.handle_crossterm(key_code(KeyCode::Down));
        v.handle_crossterm(key_code(KeyCode::Enter));
        v.draw().unwrap();
        assert!(buffer_has(&v, "/tmp/beta"));
        v.handle_crossterm(key_code(KeyCode::Esc));
        assert!(v.overlay_open(OverlayKind::Worktrees));
        v.handle_crossterm(key_code(KeyCode::Esc));
        assert!(!v.overlay_open(OverlayKind::Worktrees));
        assert!(v.transcript.entries().is_empty());
    }
}

#[test]
fn task_completion_preserves_streaming_reply() {
    let mut rt = crate::session_ui_tests::test_runtime();
    let mut view = TuiView::headless_for_test(80, 24);
    view.apply_event(&SessionEvent::TextDelta {
        text: "hello ".into(),
    });
    let mut event = SessionEvent::TaskCompleted {
        session_id: "dummy".into(),
        task_id: "id".into(),
        tool_call_id: None,
        label: "test".into(),
        duration_ms: 20,
        termination: tools::TerminationReason::Exited(0),
        output_drain_incomplete: false,
        cleanup_unconfirmed: false,
        log_availability: tools::LogAvailability::Unavailable,
        summary: String::new(),
        correlation: None,
    };
    rt.apply_task_event(&event, &mut view);
    assert!(rt.task_completions.is_some());
    if let SessionEvent::TaskCompleted {
        task_id,
        termination,
        ..
    } = &mut event
    {
        *task_id = "second".into();
        *termination = tools::TerminationReason::UserStopped;
    }
    rt.apply_task_event(&event, &mut view);
    assert!(view.toast.as_ref().unwrap().text.contains("stopped"));
    view.apply_event(&SessionEvent::TextDelta {
        text: "world".into(),
    });
    assert!(matches!(view.transcript.entries(),
        [crate::tui::TranscriptEntry::Assistant { text, live: true, .. }] if text == "hello world"
    ));
}

#[test]
fn late_worktree_scan_does_not_displace_another_dialog() {
    let mut view = TuiView::headless_for_test(80, 24);
    view.overlay(OverlayCommand::Open(OverlayOpen::Status {
        lines: vec![(crate::ui::StatusKey::Session, "one".into())],
    }));
    view.overlay(OverlayCommand::Open(OverlayOpen::Worktrees {
        lines: vec![worktree_row("alpha")],
    }));
    assert!(view.overlay_open(OverlayKind::Status));
    assert!(!view.overlay_open(OverlayKind::Worktrees));
    assert_eq!(
        view.overlays
            .detail_list
            .as_ref()
            .unwrap()
            .entry(0)
            .unwrap()
            .1,
        "one"
    );
}

#[test]
fn late_clipboard_reply_is_isolated_from_new_session() {
    let mut v = TuiView::headless_for_test(80, 24);
    let old = v.copy_tx.clone();
    v.copy_in_flight = 1;
    v.reset_for_session();
    assert!(old.is_closed());
    assert_eq!(v.copy_in_flight, 0);
    assert!(!v.copy_tx.is_closed());
    assert!(v.notifications.is_empty());
}

#[test]
fn worktree_result_waits_for_an_explicit_reopen_after_typing() {
    let mut view = TuiView::headless_for_test(80, 24);
    let mut rt = crate::session_ui_tests::test_runtime();
    let revision = view.worktree_revision();
    assert!(revision.is_some());
    view.handle_crossterm(key('a'));
    rt.present_worktrees(&mut view, revision, vec![worktree_row("first")]);
    assert!(rt.deferred_worktrees.is_some());
    assert!(!view.overlay_open(OverlayKind::Worktrees));
    view.handle_crossterm(key('c'));
    assert_eq!(view.input_text(), "ac");
    assert_eq!(view.copy_in_flight, 0);
    view.clear_input();
    assert_ne!(view.worktree_revision(), revision);
    rt.present_worktrees(&mut view, revision, vec![worktree_row("second")]);
    assert!(!view.overlay_open(OverlayKind::Worktrees));
    view.focus = Focus::Scrollback;
    assert!(view.worktree_revision().is_none());
}

#[test]
fn background_completions_do_not_hide_user_actions_and_expired_batches_split() {
    let mut view = TuiView::headless_for_test(80, 24);
    let mut rt = crate::session_ui_tests::test_runtime();
    view.toast(
        "rewound · reattach images",
        Duration::from_secs(2),
        ToastKind::Info,
    );
    let event = |id: &str| SessionEvent::TaskCompleted {
        session_id: "dummy".into(),
        task_id: id.into(),
        tool_call_id: None,
        label: id.into(),
        duration_ms: 7,
        termination: tools::TerminationReason::Exited(0),
        output_drain_incomplete: false,
        cleanup_unconfirmed: false,
        log_availability: tools::LogAvailability::Available,
        summary: String::new(),
        correlation: None,
    };
    rt.apply_task_event(&event("first"), &mut view);
    rt.apply_task_event(&event("second"), &mut view);
    rt.task_completions.as_mut().unwrap().deadline = tokio::time::Instant::now();
    rt.apply_task_event(&event("third"), &mut view);
    assert_eq!(
        view.toast.as_ref().unwrap().text,
        "rewound · reattach images"
    );
    assert_eq!(
        view.notifications.back().unwrap().0,
        "2 tasks completed · /tasks"
    );
    assert_eq!(
        rt.task_completions.unwrap().message(),
        "Task completed · third"
    );
}

#[test]
fn tty_gate() {
    assert!(can_start_interactive_tui(true, true));
    assert!(!can_start_interactive_tui(true, false));
    assert!(!can_start_interactive_tui(false, true));
    assert!(!can_start_interactive_tui(false, false));
}

#[test]
fn completed_compact_keeps_compaction_instructions_ghost() {
    let mut v = TuiView::headless_for_test(80, 24);
    for ch in "/comp".chars() {
        v.handle_crossterm(key(ch));
    }
    v.handle_crossterm(key_code(KeyCode::Tab));
    assert_eq!(v.input.buffer(), "/compact ");
    let _ = v.draw();
    let row = find_row(&v, "compaction instructions").expect("argument ghost");
    let text = buffer_row(&v, row);
    assert!(
        text.contains("/compact") && !text.contains("[focus]"),
        "{text}"
    );
    let command_x = text.find("/compact").expect("command column") as u16;
    let hint_x = text.find("compaction").expect("hint column") as u16;
    let buffer = v.test_backend().buffer();
    assert_eq!(buffer[(command_x, row)].fg, rgb(ACCENT_PRIMARY));
    assert_eq!(buffer[(hint_x, row)].fg, rgb(DIM));
}

#[test]
fn e_stashes_draft_and_loads_row_without_take() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    v.set_input("old draft");
    v.draw().unwrap();
    assert!(matches!(
        v.handle_crossterm(key('e')),
        Some(InputEvent::QueueBeginEdit(ref id)) if id == "a"
    ));
    assert_eq!(v.input.buffer(), "alpha");
    assert!(v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused));
    assert_eq!(v.queued.len(), 2);
}

#[test]
fn e_same_row_twice_is_noop() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    v.set_input("old draft");
    v.draw().unwrap();
    let _ = v.handle_crossterm(key('e'));
    v.set_input("half-edited");
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    v.draw().unwrap();
    assert!(v.handle_crossterm(key('e')).is_none());
    assert_eq!(v.input.buffer(), "half-edited");
}

#[test]
fn e_other_row_keeps_outer_stash() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.set_input("old draft");
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    v.draw().unwrap();
    let _ = v.handle_crossterm(key('e'));
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 1;
    v.draw().unwrap();
    assert!(matches!(
        v.handle_crossterm(key('e')),
        Some(InputEvent::QueueBeginEdit(ref id)) if id == "b"
    ));
    v.handle_crossterm(key_mod(KeyCode::Char('z'), KeyModifiers::CONTROL));
    assert_eq!(v.input.buffer(), "beta");
    let _ = v.handle_crossterm(key_code(KeyCode::Esc));
    assert_eq!(v.input.buffer(), "old draft");
}

#[test]
fn echo_user_pins_follow() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.follow = false;
    v.echo_user("hi");
    assert!(v.follow);
}

#[test]
fn replace_items_keeps_usage_in_header() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_context_window(Some(256_000));
    v.apply_event(&shell::CacheUsageSnapshot::default().event(12_000));
    v.replace_items(&[]);
    v.tick(Instant::now());
    let header = buffer_row(&v, status_footer_row(&v));
    assert!(
        header.contains("12K") || header.contains(&fmt_tokens(12_000)),
        "rewind usage should survive replace_items: {header:?}"
    );
}

#[test]
fn reset_usage_clears_header_tokens() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_context_window(Some(256_000));
    v.apply_event(&shell::CacheUsageSnapshot::default().event(12_000));
    v.replace_items(&[]);
    v.reset_usage();
    v.tick(Instant::now());
    let header = buffer_row(&v, status_footer_row(&v));
    assert!(
        !header.contains("12K"),
        "reset_usage should hide used tokens: {header:?}"
    );
    assert!(
        !header.contains("0 /"),
        "reset_usage should hide token pair: {header:?}"
    );
}

#[test]
fn token_usage_style_warns_at_threshold() {
    assert_eq!(
        token_usage_style(ThemePreference::Oscura, 85, 100, 85),
        Some(WRITING)
    );
    assert_eq!(
        token_usage_style(ThemePreference::Oscura, 84, 100, 85),
        None
    );
}

#[test]
fn token_usage_style_errors_at_95_percent() {
    assert_eq!(
        token_usage_style(ThemePreference::Oscura, 95, 100, 85),
        Some(ACCENT_ERROR)
    );
}

#[test]
fn token_usage_style_errors_when_reserve_exhausted_on_large_window() {
    let window = 256_000;
    let used = window - shell::SUMMARY_BUDGET_RESERVE_TOKENS + 1;
    assert_eq!(
        token_usage_style(ThemePreference::Oscura, used, window, 85),
        Some(ACCENT_ERROR)
    );
}

#[test]
fn token_usage_style_small_window_does_not_use_reserve() {
    assert_eq!(
        token_usage_style(ThemePreference::Oscura, 1, 32_768, 85),
        None
    );
}

#[test]
fn token_usage_style_uses_session_threshold() {
    assert_eq!(
        token_usage_style(ThemePreference::Oscura, 80, 100, 80),
        Some(WRITING)
    );
    assert_eq!(
        token_usage_style(ThemePreference::Oscura, 80, 100, 85),
        None
    );
}

#[test]
fn header_token_span_warns_at_threshold_not_cwd() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_header(None, Path::new("/tmp/token-color-cwd"));
    v.set_context_window(Some(256_000));
    v.apply_event(&shell::CacheUsageSnapshot::default().event(217_600));
    v.tick(Instant::now());
    let y = status_footer_row(&v);
    let header = buffer_row(&v, y);
    let token = format!("{} / {}", fmt_tokens(217_600), fmt_tokens(256_000));
    assert!(
        header.contains(&token),
        "header missing token span {token:?}: {header:?}"
    );
    assert_eq!(
        fg_of_text(&v, y, &token),
        rgb(WRITING),
        "used / window span should use WRITING\n{}",
        v.test_backend()
    );
    assert_eq!(
        fg_of_text(&v, y, "token-color-cwd"),
        rgb(TOOL_PATH),
        "cwd span should keep the path color\n{}",
        v.test_backend()
    );
}

#[test]
fn header_token_span_uses_session_auto_compact_threshold() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_header(None, Path::new("/tmp/token-color-cwd"));
    v.set_context_window(Some(100));
    v.set_auto_compact_threshold_percent(80);
    v.apply_event(&shell::CacheUsageSnapshot::default().event(80));
    v.tick(Instant::now());
    let y = status_footer_row(&v);
    let token = format!("{} / {}", fmt_tokens(80), fmt_tokens(100));
    assert!(
        buffer_row(&v, y).contains(&token),
        "header missing token span {token:?}: {:?}",
        buffer_row(&v, y)
    );
    assert_eq!(
        fg_of_text(&v, y, &token),
        rgb(WRITING),
        "threshold 80 should warn at 80/100\n{}",
        v.test_backend()
    );

    v.set_auto_compact_threshold_percent(85);
    v.tick(Instant::now());
    assert_eq!(
        fg_of_text(&v, y, &token),
        rgb(DIM),
        "threshold 85 should keep normal usage dim at 80/100\n{}",
        v.test_backend()
    );
}

#[test]
fn headless_drop_is_noop() {
    let v = TuiView::headless_for_test(80, 24);
    assert!(!v.entered);
    drop(v);
}

#[test]
fn set_header_draws_branch_name() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_header(Some("tandrio-mvp"), Path::new("/tmp"));
    v.tick(Instant::now());
    let absent = buffer_row(&v, status_footer_row(&v));
    assert!(
        !absent.contains("tandrio-mvp"),
        "set_header ignores the branch argument: {absent:?}"
    );
    v.set_branch_segment(Some(BranchSegment {
        name: "tandrio-mvp".into(),
        glyphs: String::new(),
    }));
    v.tick(Instant::now());
    let y = status_footer_row(&v);
    let header = buffer_row(&v, y);
    assert!(
        header.contains("⎇ tandrio-mvp"),
        "status row missing branch: {header:?}"
    );
    assert_eq!(
        fg_of_text(&v, y, "⎇ tandrio-mvp"),
        rgb(ACCENT_PRIMARY),
        "branch should use the violet accent\n{}",
        v.test_backend()
    );
    assert_eq!(
        fg_of_text(&v, y, "/tmp"),
        rgb(TOOL_PATH),
        "cwd should keep the path color\n{}",
        v.test_backend()
    );
}

#[test]
fn set_header_clears_cached_mention_list() {
    let dir = tempfile::tempdir().unwrap();
    let other_dir = tempfile::tempdir().unwrap();
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_header(None, dir.path());
    v.recent_session_files.insert("src/recent.rs".into());
    v.mention_hits
        .push(crate::tui::file_mentions::OwnedMentionHit {
            path: "old.rs".into(),
            score: 10,
            indices: vec![],
            order: 0,
        });
    v.mention_selected_path = Some("old.rs".into());
    v.mention_walk_scope = Some((
        dir.path().to_path_buf(),
        String::new(),
        crate::tui::file_mentions::ComposerTarget::Root,
    ));
    v.set_header(None, other_dir.path());
    assert!(v.mention_hits.is_empty());
    assert!(v.mention_selected_path.is_none());
    assert!(v.mention_walk_scope.is_none());
    assert!(v.recent_session_files.is_empty());
    assert!(!v.mention_searching);
}

#[test]
fn turn_end_requests_a_branch_refresh_without_painting_a_guess() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_header(Some("ignored"), Path::new("/tmp"));
    v.tick(Instant::now());
    let status = buffer_row(&v, status_footer_row(&v));
    assert!(!status.contains('⎇'), "{status}");
    v.apply_event(&SessionEvent::TurnEnded {
        report: None,
        prompt_id: "p".into(),
        outcome: shell::TurnOutcome::Completed {
            final_text: String::new(),
        },
    });
    assert!(v.branch_refresh_requested());
}

#[test]
fn in_flight_branch_probe_keeps_the_frame_clock() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_header(None, Path::new("/tmp"));
    v.tick(Instant::now());
    let status = buffer_row(&v, status_footer_row(&v));
    assert!(!status.contains('⎇'), "{status}");
    assert!(!v.branch_refresh_requested());
    assert!(v.needs_frame());
}

#[test]
fn assistant_markdown_marks_are_visible() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.apply_event(&SessionEvent::TextDelta {
        text: "**bold**\n*em*\n`code`".into(),
    });
    v.tick(Instant::now());
    let buf = v.test_backend().buffer();
    let mut saw_bold = false;
    let mut saw_italic = false;
    let mut saw_code = false;
    for y in 0..buf.area().height {
        for x in 0..buf.area().width {
            let cell = &buf[(x, y)];
            let ch = cell.symbol();
            if cell.modifier.contains(Modifier::BOLD) && "bold".contains(ch) && ch != " " {
                saw_bold = true;
            }
            if cell.modifier.contains(Modifier::ITALIC) && "em".contains(ch) && ch != " " {
                saw_italic = true;
            }
            if cell.fg == rgb(ACCENT_PRIMARY) && "code".contains(ch) && ch != " " {
                saw_code = true;
            }
            assert!(
                !(cell.modifier.contains(Modifier::UNDERLINED) && "code".contains(ch) && ch != " "),
                "inline code must not be underlined"
            );
        }
    }
    assert!(saw_bold, "bold mark missing\n{}", v.test_backend());
    assert!(saw_italic, "italic mark missing\n{}", v.test_backend());
    assert!(saw_code, "code mark missing\n{}", v.test_backend());
}

#[test]
fn fenced_code_block_is_not_underlined() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.apply_event(&SessionEvent::TextDelta {
        text: "```bash\nexport KEY=1\n```\n".into(),
    });
    v.tick(Instant::now());
    let buf = v.test_backend().buffer();
    let mut saw_export = false;
    let mut underlined = false;
    for y in 0..buf.area().height {
        for x in 0..buf.area().width {
            let cell = &buf[(x, y)];
            let ch = cell.symbol();
            if ch != " " && cell.modifier.contains(Modifier::UNDERLINED) {
                underlined = true;
            }
            if "export".contains(ch) && ch != " " {
                saw_export = true;
            }
        }
    }
    assert!(saw_export, "fence body missing\n{}", v.test_backend());
    assert!(
        !underlined,
        "fenced code must not be underlined\n{}",
        v.test_backend()
    );
}

#[test]
fn mixed_markdown_preserves_styles_on_one_row() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.apply_event(&SessionEvent::TextDelta {
        text: "plain **bold** and `code`".into(),
    });
    v.tick(Instant::now());
    let buf = v.test_backend().buffer();
    let mut saw_row = false;
    for y in 0..buf.area().height {
        let mut row = String::new();
        for x in 0..buf.area().width {
            row.push_str(buf[(x, y)].symbol());
        }
        if !row.contains("plain") || !row.contains("bold") || !row.contains("code") {
            continue;
        }
        saw_row = true;
        let mut saw_plain = false;
        let mut saw_bold = false;
        let mut saw_code = false;
        for x in 0..buf.area().width {
            let cell = &buf[(x, y)];
            let ch = cell.symbol();
            if ch == " " {
                continue;
            }
            if "plain".contains(ch)
                && !cell.modifier.contains(Modifier::BOLD)
                && !cell.modifier.contains(Modifier::ITALIC)
                && !cell.modifier.contains(Modifier::UNDERLINED)
                && cell.fg == rgb(FG)
            {
                saw_plain = true;
            }
            if cell.modifier.contains(Modifier::BOLD) && "bold".contains(ch) {
                saw_bold = true;
                assert!(
                    !cell.modifier.contains(Modifier::UNDERLINED),
                    "bold must not be underlined"
                );
            }
            if cell.fg == rgb(ACCENT_PRIMARY) && "code".contains(ch) {
                saw_code = true;
                assert!(
                    !cell.modifier.contains(Modifier::UNDERLINED),
                    "inline code must not be underlined"
                );
            }
        }
        let ts_start = buf.area().width.saturating_sub(11);
        for x in ts_start..buf.area().width {
            let cell = &buf[(x, y)];
            if cell.symbol() == " " {
                continue;
            }
            assert!(
                !cell.modifier.contains(Modifier::BOLD)
                    && !cell.modifier.contains(Modifier::ITALIC)
                    && !cell.modifier.contains(Modifier::UNDERLINED),
                "timestamp inherited markdown style at col {x}: {:?}",
                cell.modifier
            );
        }
        assert!(saw_plain, "plain span missing on mixed row\n{row}");
        assert!(saw_bold, "bold span missing on mixed row\n{row}");
        assert!(saw_code, "code span missing on mixed row\n{row}");
    }
    assert!(
        saw_row,
        "mixed markdown did not stay on one row\n{}",
        v.test_backend()
    );
}

#[test]
fn only_links_are_underlined() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.apply_event(&SessionEvent::TextDelta {
            text: "see [docs](http://example.com) and `code`\n# [head](url)\n**[boldlink](url)**\n```\nexport KEY=1\n```\n".into(),
        });
    v.tick(Instant::now());
    let buf = v.test_backend().buffer();
    let mut underlined = String::new();
    let mut saw_code = false;
    let mut saw_export = false;
    for y in 0..buf.area().height {
        let mut row = String::new();
        for x in 0..buf.area().width {
            row.push_str(buf[(x, y)].symbol());
        }
        if row.contains("export KEY") {
            saw_export = true;
            for x in 0..buf.area().width {
                assert!(
                    !buf[(x, y)].modifier.contains(Modifier::UNDERLINED),
                    "fenced code must not be underlined\n{row}"
                );
            }
        }
        for x in 0..buf.area().width {
            let cell = &buf[(x, y)];
            let ch = cell.symbol();
            if ch != " " && cell.fg == rgb(ACCENT_PRIMARY) && row.contains("code") {
                saw_code = true;
                assert!(
                    !cell.modifier.contains(Modifier::UNDERLINED),
                    "inline code underlined\n{row}"
                );
            }
            if ch != " " && cell.modifier.contains(Modifier::UNDERLINED) {
                underlined.push_str(ch);
            }
        }
    }
    assert!(saw_code, "code missing\n{}", v.test_backend());
    assert!(saw_export, "fence body missing\n{}", v.test_backend());
    assert!(
        underlined.contains("docs"),
        "link label not underlined: {underlined:?}\n{}",
        v.test_backend()
    );
    assert!(
        underlined.contains("head"),
        "heading link not underlined: {underlined:?}\n{}",
        v.test_backend()
    );
    assert!(
        underlined.contains("boldlink"),
        "bold link not underlined: {underlined:?}\n{}",
        v.test_backend()
    );
    for forbidden in ["see", "and", "code", "export", "http", "url", "KEY"] {
        assert!(
            !underlined.contains(forbidden),
            "{forbidden} should not be underlined: {underlined:?}"
        );
    }
}

#[test]
fn tick_redraws_dirty_state_once() {
    let mut v = TuiView::headless_for_test(40, 10);
    assert!(v.dirty);
    assert!(v.needs_frame());
    v.tick(Instant::now());
    assert!(!v.dirty);
    assert!(!v.needs_frame());
    v.tick(Instant::now());
    assert!(!v.dirty);
    v.handle_crossterm(key('x'));
    assert!(v.dirty);
    v.tick(Instant::now());
    assert!(!v.dirty);
}

#[test]
fn replay_read_summary_hides_workspace_prefix() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_header(None, Path::new("/workspace/tandrio"));
    v.replace_items(&[
        ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                id: "c1".into(),
                name: "read_file".into(),
                arguments: serde_json::json!({
                    "file_path": "/workspace/tandrio/src/main.rs"
                })
                .to_string(),
            }],
        ),
        ConversationItem::tool_result("c1", "1|fn main() {}"),
    ]);

    match &v.transcript.entries()[0] {
        TranscriptEntry::Tool { summary, .. } => assert_eq!(summary, "src/main.rs"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn replay_search_summary_hides_argument_json() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_header(None, Path::new("/workspace/tandrio"));
    v.replace_items(&[
        ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                id: "c1".into(),
                name: "grep".into(),
                arguments: serde_json::json!({
                    "pattern": "fn rgb",
                    "path": "/workspace/tandrio/src/tui"
                })
                .to_string(),
            }],
        ),
        ConversationItem::tool_result("c1", "No matches found"),
    ]);

    match &v.transcript.entries()[0] {
        TranscriptEntry::Tool { summary, .. } => {
            assert_eq!(summary, r#""fn rgb" in src/tui (0 matches)"#)
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn expanded_search_uses_relative_paths_without_premature_truncation() {
    let mut v = TuiView::headless_for_test(100, 30);
    let cwd = Path::new("/workspace/tandrio");
    v.set_header(None, cwd);
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "c1".into(),
        name: "grep".into(),
        summary: r#""fn rgb" in src/tui"#.into(),
        display: None,
    });
    let output = ["turn_status.rs", "card.rs", "app.rs"]
        .into_iter()
        .enumerate()
        .map(|(index, file)| {
            format!(
                "{}/src/tui/{file}\n{}:fn rgb() {{}}",
                cwd.display(),
                index + 1
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    v.apply_event(&SessionEvent::ToolOutputDelta {
        call_id: "c1".into(),
        name: "grep".into(),
        text: format!("Found 3 matching lines\n{output}"),
    });
    let id = v.transcript.interactive_ids()[0];
    v.transcript.set_collapsed(id, false);
    v.draw().expect("draw search output");

    let transcript = v.geometry.transcript_area;
    let visible = (transcript.y..transcript.bottom())
        .map(|y| buffer_row(&v, y))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(visible.contains("src/tui/turn_status.rs"), "{visible}");
    assert!(!visible.contains("/workspace/tandrio"), "{visible}");
    assert!(!visible.contains("… +"), "{visible}");
    assert!(!visible.contains("output truncated"), "{visible}");
}

#[test]
fn running_wave_reaches_accent_and_cycles() {
    assert_eq!(running_wave_color(0), rgb(DIM));
    assert_eq!(running_wave_color(TOOL_ANIMATION_STEPS / 2), rgb(RUNNING));
    assert_eq!(running_wave_color(TOOL_ANIMATION_STEPS), rgb(DIM));
}

#[test]
fn expanded_thought_lights_the_diamond_and_draws_a_rail() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.begin_turn();
    v.apply_event(&SessionEvent::ReasoningDelta {
        text: "secret plan".into(),
    });
    v.apply_event(&SessionEvent::TextDelta {
        text: "done".into(),
    });
    v.draw().expect("draw collapsed thought");
    let y = find_row(&v, "Thought").expect("collapsed thought");
    let collapsed_diamond_x = buffer_row(&v, y).find('◆').expect("collapsed diamond");
    assert_eq!(fg_of_text(&v, y, "◆"), rgb(MUTED));
    assert_eq!(fg_of_text(&v, y, "Thought"), rgb(MUTED));
    assert_eq!(fg_of_text(&v, y, "for"), rgb(MUTED));
    assert!(
        !buffer_row(&v, y).contains('│'),
        "collapsed thought has no rail\n{}",
        v.test_backend()
    );

    let id = v
        .transcript
        .interactive_ids()
        .into_iter()
        .find(|id| {
            matches!(
                v.transcript.entry(*id),
                Some(TranscriptEntry::Thought { .. })
            )
        })
        .expect("thought id");
    v.transcript.set_collapsed(id, false);
    v.draw().expect("draw expanded thought");
    let y = find_row(&v, "Thought").expect("expanded thought");
    let header = buffer_row(&v, y);
    let diamond_x = header.find('◆').expect("diamond");
    assert_eq!(
        diamond_x, collapsed_diamond_x,
        "expanded title stays in the collapsed column: {header:?}"
    );
    assert!(
        !header.contains('│'),
        "the rail does not push the title: {header:?}"
    );
    assert_eq!(fg_of_text(&v, y, "◆"), rgb(FG));
    assert_eq!(fg_of_text(&v, y, "Thought"), rgb(FG));
    assert_eq!(fg_of_text(&v, y, "for"), rgb(DIM));
    assert!(
        v.test_backend().buffer()[(diamond_x as u16, y)]
            .modifier
            .contains(Modifier::BOLD),
        "expanded diamond is bold"
    );
    let body = find_row(&v, "secret plan").expect("thought body");
    let body_row = buffer_row(&v, body);
    let rail_x = body_row.find('│').expect("rail");
    assert_eq!(
        rail_x, diamond_x,
        "rail sits under the diamond: {body_row:?}"
    );
    assert!(
        body_row.contains("│ secret plan"),
        "body text lines up with the title: {body_row:?}"
    );
    assert_eq!(fg_of_text(&v, body, "│"), rgb(BORDER_MUTED));
}

#[test]
fn expanded_read_header_stays_bright_and_uses_dim_rail() {
    let mut read = TuiView::headless_for_test(100, 24);
    start_view_read(
        &mut read,
        "r1",
        "crates/tandrio/src/tui/render.rs",
        "fn attach() {}",
    );
    finish_view_read(
        &mut read,
        "r1",
        "crates/tandrio/src/tui/render.rs",
        "fn attach() {}",
    );
    read.draw().expect("draw collapsed read");
    let y = find_row(&read, "render.rs").expect("collapsed path");
    let collapsed_diamond_x = buffer_row(&read, y).find('◆').expect("collapsed diamond");
    assert_eq!(fg_of_text(&read, y, "Read"), rgb(MUTED));
    assert_eq!(fg_of_text(&read, y, "render.rs"), rgb(MUTED));
    assert!(
        !buffer_row(&read, y).contains('│'),
        "collapsed read has no rail\n{}",
        read.test_backend()
    );

    let id = read.transcript.interactive_ids()[0];
    read.transcript.set_collapsed(id, false);
    read.draw().expect("draw expanded read");
    let y = find_row(&read, "render.rs").expect("expanded path");
    let header = buffer_row(&read, y);
    assert_eq!(
        header.find('◆'),
        Some(collapsed_diamond_x),
        "expanded title stays in the collapsed column: {header:?}"
    );
    assert!(
        !header.contains('│'),
        "the rail does not push the title: {header:?}"
    );
    assert_eq!(fg_of_text(&read, y, "Read"), rgb(FG));
    assert_eq!(fg_of_text(&read, y, "render.rs"), rgb(TOOL_PATH));
    let body = find_row(&read, "fn attach").expect("read body");
    let body_row = buffer_row(&read, body);
    let rail = body_row.find('│').expect("rail");
    let code = body_row.find("fn attach").expect("code");
    assert_eq!(
        rail,
        content_x(&read) as usize,
        "rail sits on the content column: {body_row:?}"
    );
    assert!(
        code > rail + 1,
        "code sits to the right of the rail: {body_row:?}"
    );
    assert_eq!(fg_of_text(&read, body, "│"), rgb(BORDER_MUTED));
}

#[test]
fn expanded_list_search_and_write_headers_stay_bright_until_collapsed() {
    let mut list = TuiView::headless_for_test(100, 24);
    list.apply_event(&SessionEvent::ToolFinished {
        call_id: "l1".into(),
        name: "list_dir".into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: "src (3 entries)".into(),
        preview: String::new(),
        preview_truncated: false,
        display: None,
    });
    list.draw().expect("draw collapsed list");
    let y = find_row(&list, "src").expect("collapsed list");
    assert_eq!(fg_of_text(&list, y, "List"), rgb(MUTED));
    assert_eq!(fg_of_text(&list, y, "src"), rgb(MUTED));
    let id = list.transcript.interactive_ids()[0];
    list.transcript.set_collapsed(id, false);
    list.draw().expect("draw expanded list");
    let y = find_row(&list, "src").expect("expanded list");
    assert_eq!(fg_of_text(&list, y, "List"), rgb(FG));
    assert_eq!(fg_of_text(&list, y, "src"), rgb(TOOL_PATH));

    let mut search = TuiView::headless_for_test(100, 24);
    search.apply_event(&SessionEvent::ToolFinished {
        call_id: "s1".into(),
        name: "grep".into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: r#""needle" in crates/src (2 matches)"#.into(),
        preview: String::new(),
        preview_truncated: false,
        display: None,
    });
    search.draw().expect("draw collapsed search");
    let y = find_row(&search, "needle").expect("collapsed search");
    assert_eq!(fg_of_text(&search, y, "Search"), rgb(MUTED));
    assert_eq!(fg_of_text(&search, y, "needle"), rgb(MUTED));
    let id = search.transcript.interactive_ids()[0];
    search.transcript.set_collapsed(id, false);
    search.draw().expect("draw expanded search");
    let y = find_row(&search, "needle").expect("expanded search");
    assert_eq!(fg_of_text(&search, y, "Search"), rgb(FG));
    assert_eq!(fg_of_text(&search, y, "needle"), rgb(WRITING));
    assert_eq!(fg_of_text(&search, y, "crates/src"), rgb(TOOL_PATH));

    let mut write = TuiView::headless_for_test(100, 24);
    write.apply_event(&SessionEvent::ToolFinished {
        call_id: "w1".into(),
        name: "write_file".into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: "src/a.rs (2 lines)".into(),
        preview: String::new(),
        preview_truncated: false,
        display: None,
    });
    write.draw().expect("draw collapsed write");
    let y = find_row(&write, "a.rs").expect("collapsed write");
    assert_eq!(fg_of_text(&write, y, "Write"), rgb(MUTED));
    assert_eq!(fg_of_text(&write, y, "a.rs"), rgb(MUTED));
    let id = write.transcript.interactive_ids()[0];
    write.transcript.set_collapsed(id, false);
    write.draw().expect("draw expanded write");
    let y = find_row(&write, "a.rs").expect("expanded write");
    assert_eq!(fg_of_text(&write, y, "Write"), rgb(FG));
    assert_eq!(fg_of_text(&write, y, "a.rs"), rgb(TOOL_PATH));
}

#[test]
fn expanded_grouped_tools_stay_bright_and_use_dim_rail() {
    let mut grouped = TuiView::headless_for_test(100, 24);
    let list_display = tools::ToolDisplayData::List(tools::ListDisplay {
        root: "src/tools".into(),
        rows: vec![tools::ListRow::File {
            path: "zeta.rs".into(),
            depth: 1,
        }],
        entry_count: 2,
        truncated: false,
    });
    grouped.apply_event(&SessionEvent::ToolStarted {
        call_id: "l1".into(),
        name: "list_dir".into(),
        summary: "src/tools (2 entries)".into(),
        display: Some(list_display.clone()),
    });
    grouped.apply_event(&SessionEvent::ToolFinished {
        call_id: "l1".into(),
        name: "list_dir".into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: "src/tools (2 entries)".into(),
        preview: String::new(),
        preview_truncated: false,
        display: Some(list_display),
    });
    start_view_read(&mut grouped, "r1", "src/one.rs", "fn grouped_attach() {}");
    finish_view_read(&mut grouped, "r1", "src/one.rs", "fn grouped_attach() {}");
    let list_id = grouped.transcript.entries()[0].id();
    let read_id = grouped.transcript.entries()[1].id();
    grouped.sync_scrollback();
    grouped.activity_state.set_expanded(list_id, true);
    grouped.draw().expect("draw collapsed members");
    let collapsed_list = find_row(&grouped, "src/tools").expect("collapsed list");
    let collapsed_list_diamond = buffer_row(&grouped, collapsed_list)
        .find('◆')
        .expect("collapsed list diamond");
    assert_eq!(fg_of_text(&grouped, collapsed_list, "List"), rgb(MUTED));
    assert_eq!(
        fg_of_text(&grouped, collapsed_list, "src/tools"),
        rgb(MUTED)
    );
    assert!(
        !buffer_row(&grouped, collapsed_list).contains('│'),
        "collapsed member has no rail\n{}",
        grouped.test_backend()
    );

    grouped.transcript.set_collapsed(list_id, false);
    grouped.transcript.set_collapsed(read_id, false);
    grouped.draw().expect("draw expanded members");
    let list_header = find_row(&grouped, "src/tools").expect("list header");
    let list_header_row = buffer_row(&grouped, list_header);
    assert_eq!(
        list_header_row.find('◆'),
        Some(collapsed_list_diamond),
        "expanded list title stays in the collapsed column: {list_header_row:?}"
    );
    assert!(
        !list_header_row.contains('│'),
        "the rail does not push the list title: {list_header_row:?}"
    );
    assert_eq!(fg_of_text(&grouped, list_header, "List"), rgb(FG));
    assert_eq!(
        fg_of_text(&grouped, list_header, "src/tools"),
        rgb(TOOL_PATH)
    );
    assert_eq!(fg_of_text(&grouped, list_header, "(2 entries)"), rgb(DIM));
    let list_root = find_row(&grouped, "- src/tools/").expect("list root");
    assert_eq!(list_root, list_header + 2, "blank row before list root");
    assert_eq!(
        fg_of_text(&grouped, list_root, "src/tools"),
        rgb(TOOL_OUTPUT)
    );
    let list_body = find_row(&grouped, "zeta.rs").expect("list body");
    assert_eq!(fg_of_text(&grouped, list_body, "zeta.rs"), rgb(TOOL_OUTPUT));
    let list_row = buffer_row(&grouped, list_body);
    let list_rail = list_row.find('│').expect("list rail");
    let file = list_row.find("zeta.rs").expect("file");
    assert_eq!(list_rail, content_x(&grouped) as usize, "{list_row:?}");
    assert!(file > list_rail + 1, "{list_row:?}");

    let read_header = find_row(&grouped, "one.rs").expect("read header");
    let read_header_row = buffer_row(&grouped, read_header);
    assert_eq!(
        read_header_row.find('◆'),
        Some(collapsed_list_diamond),
        "expanded read title stays in the collapsed column: {read_header_row:?}"
    );
    assert!(
        !read_header_row.contains('│'),
        "the rail does not push the read title: {read_header_row:?}"
    );
    assert_eq!(fg_of_text(&grouped, read_header, "Read"), rgb(FG));
    assert_eq!(fg_of_text(&grouped, read_header, "one.rs"), rgb(TOOL_PATH));
    let read_body = find_row(&grouped, "fn grouped_attach").expect("read body");
    let read_row = buffer_row(&grouped, read_body);
    let read_rail = read_row.find('│').expect("read rail");
    let code = read_row.find("fn grouped_attach").expect("code");
    assert_eq!(read_rail, content_x(&grouped) as usize, "{read_row:?}");
    assert!(code > read_rail + 1, "{read_row:?}");
    assert!(buffer_has(&grouped, "Listed 1 dir, Read 1 file"));

    grouped.transcript.set_collapsed(read_id, true);
    grouped.draw().expect("draw collapsed read member");
    let group_header = find_row(&grouped, "Listed 1 dir, Read 1 file").expect("group header");
    assert!(
        !buffer_row(&grouped, group_header).contains('│'),
        "group header stays rail-less\n{}",
        grouped.test_backend()
    );

    let collapsed_read = find_row(&grouped, "one.rs").expect("collapsed read");
    assert_eq!(fg_of_text(&grouped, collapsed_read, "Read"), rgb(MUTED));
    assert_eq!(fg_of_text(&grouped, collapsed_read, "one.rs"), rgb(MUTED));
    assert!(
        !buffer_row(&grouped, collapsed_read).contains('│'),
        "collapsed member drops the rail\n{}",
        grouped.test_backend()
    );
}

#[test]
fn event_is_consumed_by_highest_priority_layer() {
    let mut v = TuiView::headless_for_test(80, 24);
    fill_users(&mut v, 40);
    let _ = v.draw();
    assert!(v.follow);

    v.set_permission_ask(Some(("bash", "echo")));
    let _ = v.draw();
    let header_y = find_row(&v, "Run").expect("permission or tool label");
    v.handle_crossterm(mouse_down(2, header_y));
    assert_eq!(
        v.focus,
        Focus::Input,
        "permission clicks must not fold transcript"
    );
    assert!(v.handle_crossterm(key('h')).is_none());
    assert!(v.input_is_empty());
    assert!(v.handle_crossterm(key_code(KeyCode::PageUp)).is_none());
    assert!(v.follow);
    v.permission_resolved(true);
    v.clear_input();

    v.overlay(OverlayCommand::Open(OverlayOpen::RewindConfirm {
        target: 1,
        preview: "latest turn".into(),
    }));
    let scroll = v.scroll;
    assert!(v.handle_crossterm(key_code(KeyCode::PageUp)).is_none());
    assert!(v.follow);
    assert_eq!(v.scroll, scroll);
    assert!(v.handle_crossterm(key('a')).is_none());
    v.overlay(OverlayCommand::Close(OverlayKind::Rewind));

    v.handle_crossterm(key('/'));
    let _ = v.draw();
    assert!(v.handle_crossterm(key_code(KeyCode::PageUp)).is_none());
    assert!(v.follow);
    v.input.dismiss_slash();
    v.clear_input();

    assert!(v.handle_crossterm(key_code(KeyCode::PageUp)).is_none());
    assert!(!v.follow);
}

#[test]
fn zero_pad_omits_message_box() {
    let mut v = TuiView::headless_for_test(7, 24);
    v.echo_user("hi");
    v.handle_crossterm(key_code(KeyCode::Tab));
    v.draw().expect("draw");
    assert!(
        v.geometry.transcript_area.height > 0,
        "7x24 must keep a transcript row\n{}",
        v.test_backend()
    );
    let user_y = find_row(&v, "hi").expect("user");
    let ch = cell_symbol(&v, 0, user_y);
    assert!(
        ch != "│" && ch != "╭" && ch != "┆" && ch != "[",
        "pad=0 must omit the box, got {ch:?}\n{}",
        v.test_backend()
    );
}

#[test]
fn narrow_rich_markdown_does_not_overflow_and_keeps_action_rows() {
    let markdown = rich_markdown();

    let mut mid = TuiView::headless_for_test(40, 10);
    mid.apply_event(&SessionEvent::TextDelta {
        text: markdown.into(),
    });
    let _ = mid.draw();
    assert_no_horizontal_overflow(&mid);
    assert_visible_rich_markdown(&mid);

    mid.set_permission_ask(Some(("bash", "cargo test")));
    mid.begin_turn();
    let _ = mid.draw();
    assert_no_horizontal_overflow(&mid);
    assert!(
        buffer_has(&mid, "Permission") || buffer_has(&mid, "Run"),
        "40x10 must keep required permission rows\n{}",
        mid.test_backend()
    );
    assert!(
        buffer_has(&mid, "Allow once") || buffer_has(&mid, "Once") || buffer_has(&mid, "(●) 1."),
        "40x10 must keep permission actions\n{}",
        mid.test_backend()
    );
    assert!(
        mid.geometry.input_area.height >= 2,
        "40x10 keeps input\n{}",
        mid.test_backend()
    );

    let mut tiny = TuiView::headless_for_test(20, 6);
    tiny.apply_event(&SessionEvent::TextDelta {
        text: markdown.into(),
    });
    let _ = tiny.draw();
    assert_no_horizontal_overflow(&tiny);
    assert_eq!(
        tiny.geometry.input_area.height,
        3,
        "20x6 no-card keeps input\n{}",
        tiny.test_backend()
    );

    tiny.set_permission_ask(Some(("bash", "cargo test --workspace")));
    let _ = tiny.draw();
    assert_no_horizontal_overflow(&tiny);
    assert!(
        buffer_has(&tiny, "Resize"),
        "20x6 permission resize guidance\n{}",
        tiny.test_backend()
    );
    assert!(
        buffer_has(&tiny, "Allow once") || buffer_has(&tiny, "Once") || buffer_has(&tiny, "(●) 1."),
        "20x6 permission keeps action rows\n{}",
        tiny.test_backend()
    );
}

#[test]
fn expired_clear_arm_does_not_clear_on_next_esc() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.handle_crossterm(key('h'));
    v.handle_crossterm(key_code(KeyCode::Esc));
    v.pending_esc.as_mut().unwrap().until = Instant::now() - Duration::from_secs(1);
    v.handle_crossterm(key_code(KeyCode::Esc));
    assert_eq!(v.input.buffer(), "h");
    assert!(matches!(
        v.pending_esc.as_ref().map(|p| p.arm),
        Some(EscArm::Clear)
    ));
}

#[test]
fn ux_fix_vertical_motion_keeps_desired_column() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_input("abcdefgh\nx\nabcdefgh");
    v.handle_crossterm(key_code(KeyCode::Up));
    v.handle_crossterm(key_code(KeyCode::Up));
    assert_eq!(v.input.cursor(), 8);
    v.handle_crossterm(key_code(KeyCode::Left));
    v.handle_crossterm(key_code(KeyCode::Down));
    v.handle_crossterm(key_code(KeyCode::Down));
    assert_eq!(v.input.cursor(), 18);
}

#[test]
fn older_todo_snapshot_does_not_replace_a_newer_list() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.apply_event(&SessionEvent::TodosUpdated {
        items: vec![tools::TodoItem {
            id: "b".into(),
            content: "new".into(),
            status: tools::TodoStatus::Pending,
        }],
        prompt_text: "- [pending] b: new\n".into(),
        generation: 2,
    });
    v.apply_event(&SessionEvent::TodosUpdated {
        items: vec![tools::TodoItem {
            id: "a".into(),
            content: "old".into(),
            status: tools::TodoStatus::Pending,
        }],
        prompt_text: "- [pending] a: old\n".into(),
        generation: 1,
    });
    assert_eq!(v.todos.len(), 1);
    assert_eq!(v.todos[0].id, "b");
}

#[tokio::test]
async fn oversize_file_list_fails_without_unbounded_decode() {
    let (mut v, dir) = view_with_image_store().await;
    let path = dir.path().join("huge.png");
    std::fs::write(&path, [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]).expect("png magic");
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .expect("reopen huge file");
    file.set_len((protocol::MAX_RAW_IMAGE_BYTES as u64).saturating_add(1))
        .expect("set oversize length");
    drop(file);
    v.set_input("keep");
    v.set_clipboard(FakeImageClipboard::file(path));

    let started = Instant::now();
    assert!(v.handle_crossterm(ctrl_v_key()).is_none());
    tick_until_paste_settled(&mut v).await;

    assert!(
        started.elapsed() < Duration::from_secs(2),
        "oversize file must fail from the raw cap, not a full decode"
    );
    assert_eq!(v.input.buffer(), "keep");
    assert!(v.input.image_spans().is_empty());
    assert!(
        buffer_has(&v, "image is too large"),
        "missing cap toast\n{}",
        v.test_backend()
    );
    assert!(
        !buffer_has(&v, "invalid image data"),
        "oversize file was decoded\n{}",
        v.test_backend()
    );
}

#[test]
fn worktree_choice_requires_fresh_presses_but_repeats_navigation() {
    use crate::ui::WorktreeChoiceKind;
    let repeat = |code| {
        Event::Key(KeyEvent::new_with_kind(
            code,
            KeyModifiers::NONE,
            KeyEventKind::Repeat,
        ))
    };
    for kind in [WorktreeChoiceKind::New, WorktreeChoiceKind::Fork] {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Fork {
            kind,
            title: None,
            dirty: true,
        }));
        assert_eq!(v.handle_crossterm(repeat(KeyCode::Enter)), None);
        v.draw().unwrap();
        assert_eq!(v.handle_crossterm(repeat(KeyCode::Char(' '))), None);
        assert!(!v.overlays.fork.as_ref().unwrap().remember);
        v.handle_crossterm(key(' '));
        v.handle_crossterm(repeat(KeyCode::Char(' ')));
        v.handle_crossterm(repeat(KeyCode::Down));
        assert_eq!(v.handle_crossterm(repeat(KeyCode::Enter)), None);
        assert_eq!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::ForkConfirm {
                kind,
                worktree: true,
                remember: Some(crate::config::WorktreePreference::Always),
                title: None,
            })
        );
    }
}

#[test]
fn rewind_requires_the_file_warning_to_be_visible_before_confirming() {
    for (width, height) in [(20, 7), (24, 6), (40, 7), (40, 24), (80, 24), (110, 54)] {
        for (last_subagent, expected) in [
            (None, "Keeps background task edits"),
            (Some(2), "Keeps background + subagent edits"),
        ] {
            let mut v = TuiView::headless_for_test(width, height);
            v.set_rewind_preview(shell::RewindPreview {
                last_subagent,
                last_background: Some(2),
                ..Default::default()
            });
            v.overlay(OverlayCommand::Open(OverlayOpen::RewindConfirm {
                target: 2,
                preview: "previous turn".into(),
            }));
            v.draw().unwrap();
            if width >= 40 && height >= 24 {
                assert!(buffer_has(&v, expected), "{}", v.test_backend());
            }
            if !buffer_has(&v, expected) {
                assert_eq!(v.handle_crossterm(key('y')), None, "{}", v.test_backend());
                assert!(buffer_has(&v, "Resize"), "{}", v.test_backend());
            }
            v.handle_crossterm(key_code(KeyCode::Up));
            v.draw().unwrap();
            if width >= 40 {
                assert!(buffer_has(&v, expected), "{}", v.test_backend());
                assert_eq!(
                    v.handle_crossterm(key_enter()),
                    Some(InputEvent::RewindConfirm { target: 2 })
                );
            } else {
                assert_eq!(v.handle_crossterm(key_enter()), None);
                assert_eq!(
                    v.handle_crossterm(key_code(KeyCode::Esc)),
                    Some(InputEvent::RewindCancel)
                );
            }
        }
    }
}

#[test]
fn rewind_rechecks_changes_to_the_warning_while_open() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let active = Arc::new(AtomicBool::new(false));
    let probe = active.clone();
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_rewind_preview(shell::RewindPreview {
        active_tasks: Some(Arc::new(move || probe.load(Ordering::Relaxed))),
        ..Default::default()
    });
    v.overlay(OverlayCommand::Open(OverlayOpen::RewindConfirm {
        target: 2,
        preview: "review".into(),
    }));
    v.draw().unwrap();
    let queued = Instant::now();
    active.store(true, Ordering::Relaxed);
    assert_eq!(v.handle_crossterm(key('y')), None);
    v.draw().unwrap();
    assert!(buffer_has(&v, "Keeps background task edits"));
    assert_eq!(v.handle_crossterm_at(key('y'), queued), None);
    assert_eq!(
        v.handle_crossterm(key('y')),
        Some(InputEvent::RewindConfirm { target: 2 })
    );
}

#[test]
fn rewind_only_blocks_affected_points_while_agents_are_open() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let mut v = TuiView::headless_for_test(80, 24);
    let live = std::sync::Arc::new(AtomicBool::new(true));
    let probe = live.clone();
    v.set_rewind_preview(shell::RewindPreview {
        last_subagent: Some(1),
        open_agents: Some(std::sync::Arc::new(move || probe.load(Ordering::Relaxed))),
        ..Default::default()
    });
    v.overlay(OverlayCommand::Open(OverlayOpen::RewindPicker {
        points: (1..=2)
            .map(|prompt_index| crate::ui::RewindPick {
                prompt_index,
                preview: format!("turn {prompt_index}"),
            })
            .collect(),
    }));
    assert!(!v.overlays.rewind_blocked());
    v.handle_crossterm(key_code(KeyCode::Up));
    let _ = v.draw();
    assert!(buffer_has(&v, "Wait for subagents"));
    v.handle_crossterm(key_code(KeyCode::Enter));
    assert!(v.handle_crossterm(key('y')).is_none());
    live.store(false, Ordering::Relaxed);
    v.handle_crossterm(key_code(KeyCode::Enter));
    let _ = v.draw();
    assert!(buffer_has(&v, "Keeps subagent edits"));
    assert!(matches!(
        v.handle_crossterm(key('y')),
        Some(InputEvent::RewindConfirm { target: 1 })
    ));

    let mut narrow = TuiView::headless_for_test(36, 24);
    let active_tasks = std::sync::Arc::new(AtomicBool::new(true));
    let task_probe = active_tasks.clone();
    narrow.set_rewind_preview(shell::RewindPreview {
        last_subagent: Some(1),
        active_tasks: Some(std::sync::Arc::new(move || {
            task_probe.load(Ordering::Relaxed)
        })),
        ..Default::default()
    });
    narrow.overlay(OverlayCommand::Open(OverlayOpen::RewindPicker {
        points: vec![crate::ui::RewindPick {
            prompt_index: 1,
            preview: "turn 1".into(),
        }],
    }));
    let _ = narrow.draw();
    let narrow_text = buffer_text(&narrow);
    assert!(narrow_text.contains("Rewind · "), "{narrow_text}");
    assert!(narrow_text.contains('…'), "{narrow_text}");
    active_tasks.store(false, Ordering::Relaxed);
    assert_eq!(
        narrow.overlays.rewind_warning(),
        Some("Keeps subagent edits")
    );
}

#[test]
fn rewind_with_background_task_warns_user_without_blocking_confirm_and_shows_report_advisory() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_rewind_preview(shell::RewindPreview {
        active_tasks: Some(std::sync::Arc::new(|| true)),
        ..Default::default()
    });
    v.overlay(OverlayCommand::Open(OverlayOpen::RewindConfirm {
        target: 2,
        preview: "latest turn".into(),
    }));
    let _ = v.draw();
    let text = buffer_text(&v);
    assert!(
        text.contains("Keeps background task edits"),
        "confirm overlay must contain background task warning: {text}"
    );
    assert!(
        matches!(
            v.handle_crossterm(key('y')),
            Some(InputEvent::RewindConfirm { target: 2 })
        ),
        "advisory warning must not block confirmation"
    );

    let mut v2 = TuiView::headless_for_test(80, 24);
    let report = shell::RewindReport {
        target: Some(2),
        message: "rewound".into(),
        taints: vec![chat::rewind::CheckpointTaint::BackgroundTask],
        ..Default::default()
    };
    crate::session_ui::show_rewind_report(&mut v2, &report);
    assert!(v2.transcript.entries().is_empty());
    assert_eq!(
        v2.toast.as_ref().unwrap().text,
        "rewound · background task files kept"
    );
}

#[test]
fn rewind_with_subagent_taint_shows_report_advisory() {
    let mut v = TuiView::headless_for_test(80, 24);
    let report = shell::RewindReport {
        target: Some(1),
        message: "rewound".into(),
        taints: vec![chat::rewind::CheckpointTaint::Subagent {
            reason: "subagent activity".into(),
        }],
        ..Default::default()
    };
    crate::session_ui::show_rewind_report(&mut v, &report);
    assert!(v.transcript.entries().is_empty());
    assert_eq!(
        v.toast.as_ref().unwrap().text,
        "rewound · subagent files and records kept"
    );
    let mut report = report;
    report.had_images = true;
    report
        .taints
        .push(chat::rewind::CheckpointTaint::BackgroundTask);
    crate::session_ui::show_rewind_report(&mut v, &report);
    assert!(v.transcript.entries().is_empty());
    assert_eq!(
        v.toast.as_ref().unwrap().text,
        "rewound · reattach images · task files, subagent files and records kept"
    );
}

#[test]
fn recent_session_files_collect_from_read_edit_replay_changes_and_clear_on_reset_or_workspace_switch(
) {
    let dir = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/a_plain.rs"), "plain\n").unwrap();
    std::fs::write(root.join("src/b_read.rs"), "read\n").unwrap();
    std::fs::write(root.join("src/c_edit.rs"), "edit\n").unwrap();
    std::fs::write(root.join("src/d_diff.rs"), "diff\n").unwrap();
    std::fs::write(root.join("src/e_replay_r.rs"), "rr\n").unwrap();
    std::fs::write(root.join("src/f_replay_e.rs"), "re\n").unwrap();

    let mut v = TuiView::headless_for_test(80, 24);
    v.set_header(None, root);

    // 1. Live ToolFinished events: record successful Read/Edit normalized to workspace-relative POSIX,
    //    ignoring failed calls and paths outside workspace.
    v.apply_event(&SessionEvent::ToolFinished {
        call_id: "r1".into(),
        name: "read_file".into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: "src/b_read.rs".into(),
        preview: String::new(),
        preview_truncated: false,
        display: Some(view_read_display(
            root.join("src/b_read.rs").to_str().unwrap(),
            "read",
        )),
    });
    v.apply_event(&SessionEvent::ToolFinished {
        call_id: "e1".into(),
        name: "edit_file".into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: "src/c_edit.rs".into(),
        preview: String::new(),
        preview_truncated: false,
        display: Some(view_edit_display("./src/c_edit.rs", "new")),
    });
    v.apply_event(&SessionEvent::ToolFinished {
        call_id: "fail1".into(),
        name: "read_file".into(),
        ok: false,
        outcome: InvocationOutcome::Failed,
        summary: "src/a_plain.rs".into(),
        preview: String::new(),
        preview_truncated: false,
        display: Some(view_read_display("src/a_plain.rs", "no")),
    });
    v.apply_event(&SessionEvent::ToolFinished {
        call_id: "esc1".into(),
        name: "read_file".into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: "/outside/secret.txt".into(),
        preview: String::new(),
        preview_truncated: false,
        display: Some(view_read_display("/outside/secret.txt", "no")),
    });

    assert!(v.recent_session_files.contains("src/b_read.rs"));
    assert!(v.recent_session_files.contains("src/c_edit.rs"));
    assert!(!v.recent_session_files.contains("src/a_plain.rs"));
    assert!(!v
        .recent_session_files
        .iter()
        .any(|p| p.contains("secret.txt")));

    // 2. replace_items scans existing successful Read/Edit ToolResult items.
    let replay_read_val = serde_json::to_value(view_read_display("src/e_replay_r.rs", "rr"))
        .expect("serialize read display");
    let replay_edit_val = serde_json::to_value(view_edit_display("src/f_replay_e.rs", "re"))
        .expect("serialize edit display");
    let replay_fail_val = serde_json::to_value(view_read_display("src/a_plain.rs", "fail"))
        .expect("serialize fail display");
    v.replace_items(&[
        ConversationItem::ToolResult(protocol::ToolResultItem {
            tool_call_id: "rr".into(),
            content: "ok".into(),
            images: Vec::new(),
            ok: Some(true),
            display: Some(replay_read_val),
            outcome: Some(InvocationOutcome::Succeeded),
            control: None,
        }),
        ConversationItem::ToolResult(protocol::ToolResultItem {
            tool_call_id: "re".into(),
            content: "ok".into(),
            images: Vec::new(),
            ok: Some(true),
            display: Some(replay_edit_val),
            outcome: Some(InvocationOutcome::Succeeded),
            control: None,
        }),
        ConversationItem::ToolResult(protocol::ToolResultItem {
            tool_call_id: "rf".into(),
            content: "err".into(),
            images: Vec::new(),
            ok: Some(false),
            display: Some(replay_fail_val),
            outcome: Some(InvocationOutcome::Failed),
            control: None,
        }),
    ]);
    assert!(v.recent_session_files.contains("src/e_replay_r.rs"));
    assert!(v.recent_session_files.contains("src/f_replay_e.rs"));
    assert!(!v.recent_session_files.contains("src/a_plain.rs"));

    // 3. set_changes records changed files.
    v.bind_changes("sess-recent");
    v.set_changes(&tools::TurnDiffSnapshot {
        parent_session_id: "sess-recent".into(),
        turn_id: Some("t1".into()),
        revision: 1,
        availability: tools::ChangesAvailability::Ready,
        files: vec![tools::FileChangeSnapshot {
            path: "src/d_diff.rs".into(),
            status: tools::FileChangeStatus::Modified,
            additions: Some(1),
            deletions: Some(0),
        }],
    });
    assert!(v.recent_session_files.contains("src/d_diff.rs"));

    // 4. Recent signal breaks ties ahead of plain files on equal fuzzy match quality.
    //    Equal length names (`src/a_pln.rs` vs `src/b_rec.rs`) with needle `src/` tie on fuzzy score.
    let eq_dir = tempfile::tempdir().unwrap();
    let eq_root = eq_dir.path();
    std::fs::create_dir_all(eq_root.join("src")).unwrap();
    std::fs::write(eq_root.join("src/a_pln.rs"), "plain\n").unwrap();
    std::fs::write(eq_root.join("src/b_rec.rs"), "recent\n").unwrap();
    v.set_header(None, eq_root);
    assert!(
        v.recent_session_files.is_empty(),
        "set_header to a new workspace must clear recent_session_files"
    );
    v.apply_event(&SessionEvent::ToolFinished {
        call_id: "r_eq".into(),
        name: "read_file".into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: "src/b_rec.rs".into(),
        preview: String::new(),
        preview_truncated: false,
        display: Some(view_read_display("src/b_rec.rs", "recent")),
    });
    assert!(v.recent_session_files.contains("src/b_rec.rs"));
    type_chars(&mut v, "@src/");
    v.draw().unwrap();
    assert_eq!(
        v.mention_hits
            .iter()
            .map(|h| h.path.as_str())
            .collect::<Vec<_>>(),
        vec!["src/b_rec.rs", "src/a_pln.rs"],
        "recent file must rank ahead of equal-score plain file"
    );

    // 5. reset_for_session and set_header workspace switch clear recent_session_files.
    v.reset_for_session();
    assert!(v.recent_session_files.is_empty());

    v.apply_event(&SessionEvent::ToolFinished {
        call_id: "r2".into(),
        name: "read_file".into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: "src/b_rec.rs".into(),
        preview: String::new(),
        preview_truncated: false,
        display: Some(view_read_display("src/b_rec.rs", "recent")),
    });
    assert!(v.recent_session_files.contains("src/b_rec.rs"));
    v.set_header(None, other.path());
    assert!(v.recent_session_files.is_empty());
}
