use super::*;

#[test]
fn collapsing_group_header_does_not_collapse_members() {
    let mut v = TuiView::headless_for_test(80, 24);
    finish_view_tool(&mut v, "r1", "read_file", "src/app.rs");
    finish_view_tool(&mut v, "r2", "read_file", "src/render.rs");
    let first = v.transcript.entries()[0].id();
    let second = v.transcript.entries()[1].id();
    v.transcript.set_collapsed(second, false);
    v.sync_scrollback();
    v.activity_state.set_expanded(first, true);
    v.sync_scrollback();
    v.focus = Focus::Scrollback;
    v.selection = Some(InteractionTarget::GroupHeader(first));

    v.handle_scrollback_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));

    assert!(!v.activity_state.expanded(first));
    assert!(matches!(
        v.transcript.entry(second),
        Some(TranscriptEntry::Tool {
            collapsed: false,
            ..
        })
    ));
}

#[tokio::test]
async fn clicking_group_header_and_first_member_are_independent() {
    let clipboard = MemoryClipboard::new();
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_clipboard(Arc::clone(&clipboard) as Arc<dyn Clipboard>);
    finish_view_tool(&mut v, "r1", "read_file", "src/app.rs");
    finish_view_tool(&mut v, "r2", "read_file", "src/render.rs");
    let first = v.transcript.entries()[0].id();
    let second = v.transcript.entries()[1].id();
    v.transcript.set_collapsed(first, false);
    v.transcript.set_collapsed(second, false);
    let _ = v.draw();
    assert!(
        v.activity_state.expanded(first),
        "expanded members keep the new group open"
    );

    let header_y = find_row(&v, "Read 2 files").expect("group header");
    let member_y = find_row(&v, "app.rs").expect("first member");
    assert_ne!(
        header_y, member_y,
        "header and first member are distinct rows"
    );

    let expanded = v.activity_state.expanded(first);
    assert!(v.handle_crossterm(mouse_down(2, header_y)).is_none());
    assert_eq!(v.selection, Some(InteractionTarget::GroupHeader(first)));
    assert_eq!(
        v.activity_state.expanded(first),
        expanded,
        "mouse-down must not toggle the group"
    );
    assert!(v.handle_crossterm(mouse_up(2, header_y)).is_none());
    assert_eq!(
        v.activity_state.expanded(first),
        expanded,
        "first click on an unselected group header only selects"
    );
    assert!(v.handle_crossterm(mouse_down(2, header_y)).is_none());
    assert!(v.handle_crossterm(mouse_up(2, header_y)).is_none());
    assert!(!v.activity_state.expanded(first));
    assert!(matches!(
        v.transcript.entry(first),
        Some(TranscriptEntry::Tool {
            collapsed: false,
            ..
        })
    ));
    assert!(matches!(
        v.transcript.entry(second),
        Some(TranscriptEntry::Tool {
            collapsed: false,
            ..
        })
    ));

    let _ = v.draw();
    let header_y = find_row(&v, "Read 2 files").expect("collapsed group header");
    assert!(v.handle_crossterm(mouse_down(2, header_y)).is_none());
    assert!(v.handle_crossterm(mouse_up(2, header_y)).is_none());
    assert!(v.activity_state.expanded(first));

    let _ = v.draw();
    let member_y = find_row(&v, "app.rs").expect("first member after expand");
    assert!(v.handle_crossterm(mouse_down(2, member_y)).is_none());
    assert_eq!(v.selection, Some(InteractionTarget::Member(first)));
    assert!(v.activity_state.expanded(first));
    assert!(v.handle_crossterm(mouse_up(2, member_y)).is_none());
    assert!(
        v.activity_state.expanded(first),
        "member click must not fold the group"
    );
    assert!(
        matches!(
            v.transcript.entry(first),
            Some(TranscriptEntry::Tool {
                collapsed: false,
                ..
            })
        ),
        "first click on an unselected member header only selects"
    );
    assert!(v.handle_crossterm(mouse_down(2, member_y)).is_none());
    assert!(v.handle_crossterm(mouse_up(2, member_y)).is_none());
    assert!(
        v.activity_state.expanded(first),
        "folding a member must not fold the group"
    );
    assert!(matches!(
        v.transcript.entry(first),
        Some(TranscriptEntry::Tool {
            collapsed: true,
            ..
        })
    ));
    assert!(matches!(
        v.transcript.entry(second),
        Some(TranscriptEntry::Tool {
            collapsed: false,
            ..
        })
    ));

    let _ = v.draw();
    let header_y = find_row(&v, "Read 2 files").expect("header after member click");
    assert!(v.handle_crossterm(mouse_down(2, header_y)).is_none());
    assert!(v.handle_crossterm(mouse_up(2, header_y)).is_none());
    assert_eq!(v.selection, Some(InteractionTarget::GroupHeader(first)));
    assert!(
        v.activity_state.expanded(first),
        "selecting the group header must not toggle it"
    );
    let expanded = v.activity_state.expanded(first);
    let text_x = content_x(&v).saturating_add(2);
    assert!(v.handle_crossterm(mouse_down(text_x, header_y)).is_none());
    assert!(v
        .handle_crossterm(mouse_drag(text_x.saturating_add(16), header_y))
        .is_none());
    assert!(v
        .handle_crossterm(mouse_up(text_x.saturating_add(16), header_y))
        .is_none());
    assert_eq!(
        v.activity_state.expanded(first),
        expanded,
        "drag selection must not toggle the group"
    );
    wait_clipboard(&mut v, &clipboard, 1).await;
    let copied = clipboard.texts();
    assert_eq!(copied.len(), 1, "{copied:?}");
    assert!(
        copied[0].contains("Read 2 files"),
        "header copy should keep the visible label: {copied:?}"
    );
    assert!(
        !copied[0].contains('›') && !copied[0].contains('⌄') && !copied[0].contains('◆'),
        "header copy must omit the indicator: {copied:?}"
    );
}

#[test]
fn activity_focus_from_read_to_search_restores_semantic_colors() {
    let mut v = TuiView::headless_for_test(80, 24);
    finish_view_tool(&mut v, "r1", "read_file", "unique-read.rs (1-3 of 3)");
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "s1".into(),
        name: "grep".into(),
        summary: r#""unique-pattern" in crates/src"#.into(),
        display: None,
    });
    v.apply_event(&SessionEvent::ToolFinished {
        call_id: "s1".into(),
        name: "grep".into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: r#""unique-pattern" in crates/src (2 matches)"#.into(),
        preview: String::new(),
        preview_truncated: false,
        display: None,
    });
    let read_id = v.transcript.entries()[0].id();
    let search_id = v.transcript.entries()[1].id();
    v.sync_scrollback();
    v.activity_state.set_expanded(read_id, true);
    v.sync_scrollback();
    v.focus = Focus::Scrollback;
    v.selection = Some(InteractionTarget::Member(read_id));
    v.draw().expect("draw selected read");
    let read_y = find_row(&v, "unique-read.rs").expect("read member");
    assert_eq!(
        fg_of_text(&v, read_y, "unique-read.rs"),
        rgb(TOOL_PATH),
        "selected Read path should use TOOL_PATH\n{}",
        v.test_backend()
    );

    v.selection = Some(InteractionTarget::Member(search_id));
    v.draw().expect("draw selected search");
    let search_y = find_row(&v, "unique-pattern").expect("search member");
    let read_y = find_row(&v, "unique-read.rs").expect("unselected read");
    assert_eq!(
        fg_of_text(&v, search_y, "unique-pattern"),
        rgb(WRITING),
        "selected Search pattern should use WRITING\n{}",
        v.test_backend()
    );
    assert_eq!(
        fg_of_text(&v, read_y, "unique-read.rs"),
        rgb(MUTED),
        "unselected Read path should mute to MUTED\n{}",
        v.test_backend()
    );
    let header_y = find_row(&v, "Read 1 file").expect("group header");
    assert_eq!(
        fg_of_text(&v, header_y, "Read"),
        rgb(FG),
        "expanded group header stays bright while a member is selected\n{}",
        v.test_backend()
    );
}

#[test]
fn selected_tool_cards_keep_diamond() {
    let mut v = TuiView::headless_for_test(80, 24);
    start_view_read(&mut v, "r1", "solo.rs", "fn solo() {}");
    finish_view_read(&mut v, "r1", "solo.rs", "fn solo() {}");
    finish_view_tool(&mut v, "b1", "bash", "echo hi");
    v.draw().expect("unselected");
    row_keeps_diamond(&v, "solo.rs");
    row_keeps_diamond(&v, "echo hi");

    let read_id = tool_id(&v, "r1");
    let bash_id = tool_id(&v, "b1");
    v.focus = Focus::Scrollback;
    v.selection = Some(InteractionTarget::Member(read_id));
    v.draw().expect("selected collapsed read");
    row_keeps_diamond(&v, "solo.rs");

    v.handle_scrollback_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    v.draw().expect("selected expanded read");
    row_keeps_diamond(&v, "solo.rs");
    assert!(
        buffer_has(&v, "fn solo()"),
        "expanded read should show body\n{}",
        v.test_backend()
    );

    v.selection = Some(InteractionTarget::Member(bash_id));
    v.draw().expect("selected run");
    row_keeps_diamond(&v, "echo hi");
}

#[test]
fn activity_group_header_keeps_fold_glyphs() {
    let mut v = TuiView::headless_for_test(80, 24);
    start_view_read(&mut v, "r1", "one.rs", "fn one() {}");
    finish_view_read(&mut v, "r1", "one.rs", "fn one() {}");
    start_view_read(&mut v, "r2", "two.rs", "fn two() {}");
    finish_view_read(&mut v, "r2", "two.rs", "fn two() {}");
    v.draw().expect("collapsed group");
    let header_y = find_row(&v, "Read 2 files").expect("group header");
    let collapsed = buffer_row(&v, header_y);
    assert!(collapsed.contains('›'), "{collapsed:?}");
    assert!(
        !collapsed.contains('◆') && !collapsed.contains('⌄'),
        "{collapsed:?}"
    );

    let group_id = tool_id(&v, "r1");
    v.focus = Focus::Scrollback;
    v.selection = Some(InteractionTarget::GroupHeader(group_id));
    v.draw().expect("selected collapsed group");
    let selected = buffer_row(&v, header_y);
    assert!(selected.contains('›'), "{selected:?}");
    assert!(!selected.contains('◆'), "{selected:?}");

    v.handle_scrollback_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    v.draw().expect("expanded group");
    let expanded_y = find_row(&v, "Read 2 files").expect("expanded header");
    let expanded = buffer_row(&v, expanded_y);
    assert!(expanded.contains('⌄'), "{expanded:?}");
    assert!(!expanded.contains('◆'), "{expanded:?}");

    v.selection = Some(InteractionTarget::Member(group_id));
    v.draw().expect("selected member");
    row_keeps_diamond(&v, "one.rs");
}

#[test]
fn activity_group_keyboard_navigates_header_and_members() {
    let mut v = TuiView::headless_for_test(80, 24);
    finish_view_tool(&mut v, "r1", "read_file", "src/app.rs");
    finish_view_tool(&mut v, "r2", "read_file", "src/render.rs");
    finish_view_tool(&mut v, "b1", "bash", "cargo test");
    let first = v.transcript.entries()[0].id();
    let second = v.transcript.entries()[1].id();
    let bash = v.transcript.entries()[2].id();
    v.sync_scrollback();
    v.focus = Focus::Scrollback;
    v.selection = Some(InteractionTarget::GroupHeader(first));

    v.handle_scrollback_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(v.activity_state.expanded(first));
    assert_eq!(v.selection, Some(InteractionTarget::GroupHeader(first)));
    assert!(matches!(
        v.transcript.entry(first),
        Some(TranscriptEntry::Tool {
            collapsed: true,
            ..
        })
    ));

    v.handle_scrollback_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    assert_eq!(v.selection, Some(InteractionTarget::Member(first)));

    v.handle_scrollback_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
    assert!(!v.activity_state.expanded(first));
    assert_eq!(v.selection, Some(InteractionTarget::GroupHeader(first)));
    assert!(matches!(
        v.transcript.entry(first),
        Some(TranscriptEntry::Tool {
            collapsed: true,
            ..
        })
    ));

    v.handle_scrollback_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(v.selection, Some(InteractionTarget::Member(bash)));

    v.handle_scrollback_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    assert_eq!(v.selection, Some(InteractionTarget::GroupHeader(first)));
    v.handle_scrollback_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    assert!(v.activity_state.expanded(first));
    assert_eq!(v.selection, Some(InteractionTarget::GroupHeader(first)));
    v.handle_scrollback_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(v.selection, Some(InteractionTarget::Member(first)));
    v.handle_scrollback_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(v.selection, Some(InteractionTarget::Member(second)));
    v.handle_scrollback_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(v.selection, Some(InteractionTarget::Member(bash)));
    v.handle_scrollback_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(
        v.selection,
        Some(InteractionTarget::Member(bash)),
        "down does not wrap"
    );
}

#[test]
fn activity_e2e_session_events_keep_targets_body_revision_and_anchors() {
    let mut v = TuiView::headless_for_test(80, 24);
    let read_body = format!(
        "fn e2e_read_body() {{}}\n{}",
        (1..=40)
            .map(|n| format!("e2e-read-pad-{n}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    start_view_read(&mut v, "r1", "src/e2e.rs", &read_body);
    let _ = v.draw();
    let read_id = tool_id(&v, "r1");
    assert_eq!(
        v.scrollback.interactive_targets(),
        vec![InteractionTarget::Member(read_id)]
    );
    assert_eq!(v.activity_state.revision(), 0);
    assert!(!painted_has(&v, "fn e2e_read_body() {}"));

    assert!(v.handle_crossterm(key_code(KeyCode::Tab)).is_none());
    assert_eq!(v.focus, Focus::Scrollback);
    assert_eq!(v.selection, Some(InteractionTarget::Member(read_id)));
    assert!(!v.follow);
    assert!(v.handle_crossterm(key_enter()).is_none());
    let _ = v.draw();
    assert!(matches!(
        v.transcript.entry(read_id),
        Some(TranscriptEntry::Tool {
            collapsed: false,
            ..
        })
    ));
    assert!(painted_has(&v, "fn e2e_read_body() {}"));
    assert!(!v.follow, "expanding Read must keep a manual viewport");
    assert_eq!(
        v.anchor.as_ref().map(|a| a.target),
        Some(InteractionTarget::Member(read_id))
    );
    let revision_after_read = v.activity_state.revision();

    start_view_search(&mut v, "s1", "e2e-search-needle", "e2e-search-hit");
    let _ = v.draw();
    let search_id = tool_id(&v, "s1");
    assert!(
        v.activity_state.expanded(read_id),
        "expanded Read must keep the upgraded group open"
    );
    assert_eq!(v.selection, Some(InteractionTarget::Member(read_id)));
    assert!(painted_has(&v, "fn e2e_read_body() {}"));
    assert!(!painted_has(&v, "e2e-search-hit"));
    assert_eq!(
        v.scrollback.interactive_targets(),
        vec![
            InteractionTarget::GroupHeader(read_id),
            InteractionTarget::Member(read_id),
            InteractionTarget::Member(search_id),
        ]
    );
    assert!(v.activity_state.revision() > revision_after_read);
    assert!(!v.follow, "Read→Grep merge must keep the manual viewport");
    assert_eq!(
        v.anchor.as_ref().map(|a| a.target),
        Some(InteractionTarget::Member(read_id))
    );
    let revision_grouped = v.activity_state.revision();

    v.apply_event(&SessionEvent::ReasoningDelta {
        text: format!(
            "e2e-thought-plan\n{}",
            (1..=40)
                .map(|n| format!("e2e-thought-pad-{n}"))
                .collect::<Vec<_>>()
                .join("\n")
        ),
    });
    let _ = v.draw();
    let thought = thought_id(&v);
    assert!(painted_has(&v, "Thinking"));
    assert!(v.activity_state.expanded(read_id));
    assert!(painted_has(&v, "fn e2e_read_body() {}"));
    assert_eq!(
        v.scrollback.interactive_targets(),
        vec![
            InteractionTarget::GroupHeader(read_id),
            InteractionTarget::Member(read_id),
            InteractionTarget::Member(search_id),
            InteractionTarget::Member(thought),
        ]
    );
    assert_eq!(v.activity_state.revision(), revision_grouped);

    let fill_body = (1..=40)
        .map(|n| format!("e2e-thought-fill-{n}"))
        .collect::<Vec<_>>()
        .join("\n");
    let fill_id = v.transcript.push_tool_entry(
        "fill1",
        "read_file",
        "src/fill.rs",
        Some(view_read_display("src/fill.rs", &fill_body)),
        false,
    );
    v.dirty = true;
    let _ = v.draw();

    v.focus = Focus::Scrollback;
    v.selection = Some(InteractionTarget::Member(thought));
    pin_viewport_to(&mut v, InteractionTarget::Member(thought));
    v.handle_scrollback_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(!v.follow, "opening Thought must keep a manual viewport");
    assert_eq!(
        v.anchor.as_ref().map(|a| a.target),
        Some(InteractionTarget::Member(thought))
    );
    let _ = v.draw();
    assert!(painted_has(&v, "e2e-thought-plan"));
    assert!(matches!(
        v.transcript.entry(thought),
        Some(TranscriptEntry::Thought {
            live: true,
            collapsed: false,
            ..
        })
    ));
    assert_eq!(v.activity_state.revision(), revision_grouped);
    assert!(!v.follow, "opening Thought must keep a manual viewport");
    assert_eq!(
        v.anchor.as_ref().map(|a| a.target),
        Some(InteractionTarget::Member(thought))
    );

    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "l1".into(),
        name: "list_dir".into(),
        summary: "src".into(),
        display: None,
    });
    let _ = v.draw();
    let list_id = tool_id(&v, "l1");
    assert!(
        v.activity_state.expanded(read_id),
        "completed Thought must merge into the open group"
    );
    assert_eq!(v.selection, Some(InteractionTarget::Member(thought)));
    assert!(painted_has(&v, "fn e2e_read_body() {}"));
    assert!(painted_has(&v, "e2e-thought-plan"));
    assert_eq!(
        v.scrollback.interactive_targets(),
        vec![
            InteractionTarget::GroupHeader(read_id),
            InteractionTarget::Member(read_id),
            InteractionTarget::Member(search_id),
            InteractionTarget::Member(thought),
            InteractionTarget::Member(fill_id),
            InteractionTarget::Member(list_id),
        ]
    );
    assert_eq!(
        group_id_of(&v.activity_units, thought),
        Some(read_id),
        "completed Thought must join the open group"
    );
    assert_eq!(
        group_id_of(&v.activity_units, list_id),
        Some(read_id),
        "next ToolStarted must merge into the open group"
    );
    assert!(matches!(
        v.transcript.entry(thought),
        Some(TranscriptEntry::Thought {
            live: false,
            collapsed: false,
            ..
        })
    ));
    assert_eq!(v.activity_state.revision(), revision_grouped);
    assert!(!v.follow, "Thought merge must keep the manual viewport");
    assert_eq!(
        v.anchor.as_ref().map(|a| a.target),
        Some(InteractionTarget::Member(thought))
    );

    for i in 0..40 {
        v.transcript
            .echo_user(&format!("e2e-tail {i}"), Local::now());
    }
    v.dirty = true;
    let tail_users: Vec<_> = v
        .transcript
        .entries()
        .iter()
        .filter_map(|e| match e {
            TranscriptEntry::User { id, text, .. } if text.starts_with("e2e-tail ") => {
                Some(InteractionTarget::Member(*id))
            }
            _ => None,
        })
        .collect();
    v.selection = Some(InteractionTarget::GroupHeader(read_id));
    pin_viewport_to(&mut v, InteractionTarget::GroupHeader(read_id));
    v.handle_scrollback_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let _ = v.draw();
    assert!(!v.activity_state.expanded(read_id));
    assert!(!painted_has(&v, "fn e2e_read_body() {}"));
    assert!(!painted_has(&v, "e2e-thought-plan"));
    let mut collapsed_targets = vec![InteractionTarget::GroupHeader(read_id)];
    collapsed_targets.extend(tail_users.iter().copied());
    assert_eq!(v.scrollback.interactive_targets(), collapsed_targets);
    assert!(matches!(
        v.transcript.entry(read_id),
        Some(TranscriptEntry::Tool {
            collapsed: false,
            ..
        })
    ));
    assert!(matches!(
        v.transcript.entry(thought),
        Some(TranscriptEntry::Thought {
            collapsed: false,
            ..
        })
    ));
    let revision_collapsed = v.activity_state.revision();
    assert!(revision_collapsed > revision_grouped);
    assert!(
        !v.follow,
        "collapsing the group must keep a manual viewport"
    );
    assert_eq!(
        v.anchor.as_ref().map(|a| a.target),
        Some(InteractionTarget::GroupHeader(read_id))
    );

    finish_view_search(&mut v, "s1", "e2e-search-needle", "e2e-search-hit");
    let _ = v.draw();
    assert!(
        !v.activity_state.expanded(read_id),
        "output updates must not reopen a user-collapsed group"
    );
    assert_eq!(v.activity_state.revision(), revision_collapsed);
    assert_eq!(v.scrollback.interactive_targets(), collapsed_targets);
    assert!(!v.follow, "output updates must keep the manual viewport");
    assert_eq!(
        v.anchor.as_ref().map(|a| a.target),
        Some(InteractionTarget::GroupHeader(read_id))
    );

    v.handle_scrollback_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let _ = v.draw();
    assert!(v.activity_state.expanded(read_id));
    assert!(v.activity_state.revision() > revision_collapsed);
    assert!(painted_has(&v, "fn e2e_read_body() {}"));
    assert!(painted_has(&v, "e2e-thought-plan"));
    assert!(!painted_has(&v, "e2e-search-hit"));
    let mut expanded_targets = vec![
        InteractionTarget::GroupHeader(read_id),
        InteractionTarget::Member(read_id),
        InteractionTarget::Member(search_id),
        InteractionTarget::Member(thought),
        InteractionTarget::Member(fill_id),
        InteractionTarget::Member(list_id),
    ];
    expanded_targets.extend(tail_users.iter().copied());
    assert_eq!(v.scrollback.interactive_targets(), expanded_targets);
    assert!(
        !v.follow,
        "re-expanding the group must keep a manual viewport"
    );
    assert_eq!(
        v.anchor.as_ref().map(|a| a.target),
        Some(InteractionTarget::GroupHeader(read_id))
    );
}

#[test]
fn activity_default_cards_and_two_level_expand_draw_at_80x24_and_40x12() {
    assert_default_cards_and_two_level(80, 24);
    assert_default_cards_and_two_level(40, 12);
}

#[test]
fn activity_middle_search_stays_selectable_when_group_header_scrolls_away() {
    assert_middle_search_stays_selectable(80, 24);
    assert_middle_search_stays_selectable(40, 12);
}

#[test]
fn activity_copy_omits_gutter_and_keeps_error_reasons() {
    let mut v = TuiView::headless_for_test(80, 24);
    start_view_read(&mut v, "r1", "src/copy.rs", "fn unique_copy_body() {}");
    finish_view_read(&mut v, "r1", "src/copy.rs", "fn unique_copy_body() {}");
    start_view_read(&mut v, "r2", "src/other.rs", "fn other() {}");
    finish_view_read(&mut v, "r2", "src/other.rs", "fn other() {}");
    let group_id = tool_id(&v, "r1");
    let read_id = tool_id(&v, "r1");
    v.transcript.set_collapsed(read_id, false);
    v.sync_scrollback();
    v.activity_state.set_expanded(group_id, true);
    v.system("unique-e2e-error: boom", SystemKind::Error);
    let display = Some(view_edit_display("docs/CHANGELOG.md", "unused-preview"));
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "e1".into(),
        name: "search_replace".into(),
        summary: "docs/CHANGELOG.md".into(),
        display: display.clone(),
    });
    v.apply_event(&SessionEvent::ToolFinished {
        call_id: "e1".into(),
        name: "search_replace".into(),
        ok: false,
        outcome: InvocationOutcome::Failed,
        summary: "docs/CHANGELOG.md".into(),
        preview: "cancelled by user".into(),
        preview_truncated: false,
        display,
    });
    let _ = v.draw();

    let header = copy_painted_needle(&v, "Read 2 files");
    assert!(header.contains("Read 2 files"), "{header:?}");
    assert!(
        !header.contains('›') && !header.contains('⌄') && !header.contains('◆'),
        "titles must omit indicators: {header:?}"
    );

    let body = copy_painted_needle(&v, "unique_copy_body");
    assert_eq!(body, "fn unique_copy_body() {}");
    assert!(!body.chars().any(|ch| ch.is_ascii_digit()));

    assert!(
        painted_has(&v, "unique-e2e-error: boom"),
        "system error must stay readable: {:?}",
        painted_texts(&v)
    );
    assert!(
        buffer_has(&v, "unique-e2e-error: boom"),
        "system error must remain on screen\n{}",
        v.test_backend()
    );

    let cancelled = copy_painted_needle(&v, "cancelled by user");
    assert!(cancelled.contains("cancelled by user"), "{cancelled:?}");
    assert!(
        !cancelled.contains('│'),
        "cancel copy must omit the rail: {cancelled:?}"
    );
}

#[test]
fn mention_dropdown_paints_entire_paths_in_normal_text_color() {
    let paths = ["src/main.rs", "docs/tui.md"];
    let (_dir, mut v) = mention_temp_view(&[(paths[0], "fn main() {}\n"), (paths[1], "tui\n")]);
    type_chars(&mut v, "@");
    let _ = v.draw();
    let buf = v.test_backend().buffer();
    for path in paths {
        let y = find_row(&v, path).expect("mention row");
        for x in 0..buf.area().width {
            let cell = &buf[(x, y)];
            let ch = cell.symbol();
            if ch == "›" || (ch != " " && path.contains(ch)) {
                assert_eq!(
                    cell.fg,
                    rgb(FG),
                    "directory, filename and selection marker should use FG: {ch:?}\n{}",
                    v.test_backend()
                );
                assert!(!cell.modifier.contains(Modifier::BOLD), "{cell:?}");
            }
        }
    }
}

#[test]
fn interleaved_tool_call_deltas_restore_each_index_name() {
    let mut v = TuiView::headless_for_test(80, 12);
    let now = Instant::now();
    v.begin_turn();
    v.apply_event(&SessionEvent::ToolCallWriting {
        tool_index: 0,
        name: Some("search_replace".into()),
    });
    v.apply_event(&SessionEvent::ToolCallWriting {
        tool_index: 1,
        name: Some("bash".into()),
    });
    v.apply_event(&SessionEvent::ToolCallWriting {
        tool_index: 0,
        name: None,
    });

    let status = v.turn_status.line(now, 80, None).expect("writing status");
    let text = status
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect::<String>();
    assert!(text.contains("Writing edit…"), "{text:?}");
}

#[test]
fn text_between_tool_deltas_preserves_the_tool_name() {
    let mut v = TuiView::headless_for_test(80, 12);
    let now = Instant::now();
    v.begin_turn();
    v.apply_event(&SessionEvent::ToolCallWriting {
        tool_index: 0,
        name: Some("search_replace".into()),
    });
    v.apply_event(&SessionEvent::TextDelta {
        text: "before tool".into(),
    });
    v.apply_event(&SessionEvent::ToolCallWriting {
        tool_index: 0,
        name: None,
    });

    let status = v.turn_status.line(now, 80, None).expect("writing status");
    let text = status
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect::<String>();
    assert!(text.contains("Writing edit…"), "{text:?}");
}

#[test]
fn finished_tool_returns_to_waiting_until_turn_ends() {
    let mut v = TuiView::headless_for_test(80, 12);
    let started = Instant::now();
    v.begin_turn();
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "c1".into(),
        name: "bash".into(),
        summary: "cargo test".into(),
        display: None,
    });
    v.apply_event(&SessionEvent::ToolFinished {
        call_id: "c1".into(),
        name: "bash".into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: "exit 0".into(),
        preview: String::new(),
        preview_truncated: false,
        display: None,
    });
    v.tick(started);
    let (_, status) = row_above_input(&v);
    assert!(status.contains("Waiting for response…"), "{status:?}");
}

#[test]
fn cancelling_ignores_late_activity_until_turn_ends() {
    let mut v = TuiView::headless_for_test(80, 12);
    let now = Instant::now();
    v.begin_turn();
    v.set_cancelling();
    v.apply_event(&SessionEvent::TextDelta {
        text: "late token".into(),
    });
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "late".into(),
        name: "bash".into(),
        summary: "late tool".into(),
        display: None,
    });

    let status = v
        .turn_status
        .line(now, 80, None)
        .expect("cancelling status");
    let text = status
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect::<String>();
    assert!(text.contains("Cancelling…"), "{text:?}");

    v.apply_event(&SessionEvent::TurnEnded {
        prompt_id: "p1".into(),
        outcome: shell::TurnOutcome::Cancelled,
    });
    assert!(v.turn_status.line(now, 80, None).is_none());
}

#[test]
fn running_tool_returns_to_waiting_animation_until_turn_ends() {
    let mut v = TuiView::headless_for_test(80, 12);
    let started = Instant::now();
    v.tick(started);
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "c1".into(),
        name: "bash".into(),
        summary: "cargo test".into(),
        display: None,
    });
    v.tick(started);
    assert!(v.needs_frame());
    assert!((0..12).any(|row| buffer_row(&v, row).contains("cargo test")));
    let first_tick = v.animation_tick;

    v.tick(started + TOOL_ANIMATION_INTERVAL);
    assert_ne!(v.animation_tick, first_tick);
    assert!(v.needs_frame());

    v.apply_event(&SessionEvent::ToolFinished {
        call_id: "c1".into(),
        name: "bash".into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: "exit 0".into(),
        preview: String::new(),
        preview_truncated: false,
        display: None,
    });
    v.tick(started + TOOL_ANIMATION_INTERVAL * 2);
    assert!(v.needs_frame());
    v.apply_event(&SessionEvent::TurnEnded {
        prompt_id: "p1".into(),
        outcome: shell::TurnOutcome::Completed {
            final_text: String::new(),
        },
    });
    let settled = started + TOOL_ANIMATION_INTERVAL * 3;
    v.tick(settled);
    assert!(v.turn_status.line(settled, 80, None).is_none());
    assert!(!v.branch_refresh_requested());
    assert!(v.needs_frame());
    v.tick(settled + crate::tui::BRANCH_PROBE_TIMEOUT + Duration::from_millis(1));
    assert!(!v.needs_frame());
}

#[test]
fn running_tool_animation_keeps_header_context_visible() {
    let mut v = TuiView::headless_for_test(32, 12);
    v.set_header(
        Some("nanobuild-mvp"),
        Path::new("/Users/wjs/work/ossp/nanobuild"),
    );
    v.set_context_window(256_000);
    v.apply_event(&SessionEvent::Usage {
        used_tokens: 12_000,
    });
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "c1".into(),
        name: "bash".into(),
        summary: "cargo test".into(),
        display: None,
    });

    let started = Instant::now();
    for frame in 0..3 {
        v.tick(started + TOOL_ANIMATION_INTERVAL * frame);
        let header = buffer_row(&v, status_footer_row(&v));
        assert!(
            header.contains("12K / 256K"),
            "context disappeared on animation frame {frame}: {header:?}"
        );
    }
}

#[test]
fn activity_unselected_status_is_not_dimmed() {
    let header = Some(HeaderPresentation {
        expanded: false,
        group: false,
        status_diamond: false,
        pulse_diamond: false,
        keep_expanded_bright: false,
    });
    let path = SpanStyle {
        role: SpanRole::ToolPath,
        ..SpanStyle::default()
    };
    let failed = SpanStyle {
        role: SpanRole::ToolFailed,
        ..SpanStyle::default()
    };
    assert_eq!(
        compose_style(
            LineStyle::ToolHeader(ToolStatus::Failed),
            &path,
            header,
            false
        )
        .fg,
        Some(rgb(MUTED))
    );
    assert_eq!(
        compose_style(
            LineStyle::ToolHeader(ToolStatus::Failed),
            &failed,
            header,
            false
        )
        .fg,
        Some(rgb(FAILED))
    );
    assert_eq!(
        compose_style(LineStyle::ToolHeader(ToolStatus::Ok), &path, header, true).fg,
        Some(rgb(TOOL_PATH))
    );
}

#[test]
fn activity_tool_output_body_keeps_semantic_color() {
    let path = SpanStyle {
        role: SpanRole::ToolPath,
        ..SpanStyle::default()
    };
    assert_eq!(
        compose_style(LineStyle::ToolOutput, &path, None, false).fg,
        Some(rgb(TOOL_PATH))
    );
    assert_eq!(
        compose_style(LineStyle::ToolOutput, &path, None, true).fg,
        Some(rgb(TOOL_PATH)),
        "body color must not follow title selection"
    );
}

#[test]
fn activity_expanded_group_header_stays_bright_when_unselected() {
    let header = Some(HeaderPresentation {
        expanded: true,
        group: true,
        status_diamond: false,
        pulse_diamond: false,
        keep_expanded_bright: false,
    });
    let label = SpanStyle {
        role: SpanRole::Plain,
        ..SpanStyle::default()
    };
    let failed = SpanStyle {
        role: SpanRole::ToolFailed,
        ..SpanStyle::default()
    };
    let style = compose_style(LineStyle::ToolHeader(ToolStatus::Ok), &label, header, false);
    assert_eq!(style.fg, Some(rgb(FG)));
    assert!(style.add_modifier.contains(Modifier::BOLD));
    assert_eq!(
        compose_style(
            LineStyle::ToolHeader(ToolStatus::Failed),
            &failed,
            header,
            false
        )
        .fg,
        Some(rgb(FAILED))
    );
}

#[test]
fn activity_running_and_failed_keep_status_colors_together() {
    let header = Some(HeaderPresentation {
        expanded: false,
        group: true,
        status_diamond: false,
        pulse_diamond: false,
        keep_expanded_bright: false,
    });
    let running = SpanStyle {
        role: SpanRole::ToolRunning,
        ..SpanStyle::default()
    };
    let failed = SpanStyle {
        role: SpanRole::ToolFailed,
        dim: true,
        ..SpanStyle::default()
    };
    assert_eq!(
        compose_style(
            LineStyle::ToolHeader(ToolStatus::Failed),
            &running,
            header,
            false
        )
        .fg,
        Some(rgb(RUNNING))
    );
    let failed_style = compose_style(
        LineStyle::ToolHeader(ToolStatus::Failed),
        &failed,
        header,
        false,
    );
    assert_eq!(failed_style.fg, Some(rgb(FAILED)));
    assert!(
        !failed_style.add_modifier.contains(Modifier::DIM),
        "FAILED must not inherit dim"
    );
}

#[test]
fn bash_diamond_uses_status_color_when_unselected() {
    assert_eq!(
        paint_bash_diamond(ToolStatus::Ok, false, 0),
        Color::Rgb(0x50, 0xB4, 0x8C),
        "expanded unselected success diamond stays full Oscura teal"
    );
    assert_eq!(
        paint_bash_diamond_at(ToolStatus::Ok, false, 0, false),
        Color::Rgb(0x2A, 0x5C, 0x48),
        "collapsed unselected success diamond is 50% blended toward #030304"
    );
    assert_ne!(
        paint_bash_diamond_at(ToolStatus::Ok, false, 0, false),
        rgb(DIM),
        "dimmed success diamond must still read as green, not DIM"
    );
    assert_eq!(
        paint_bash_diamond(ToolStatus::Failed, false, 0),
        Color::Rgb(0xDC, 0x5A, 0x64),
        "expanded unselected failed diamond stays full Oscura rose"
    );
    assert_eq!(
        paint_bash_diamond_at(ToolStatus::Failed, false, 0, false),
        Color::Rgb(0x70, 0x2F, 0x34),
        "collapsed unselected failed diamond is 50% blended toward #030304"
    );
    assert_ne!(
        paint_bash_diamond_at(ToolStatus::Failed, false, 0, false),
        rgb(DIM),
        "dimmed failed diamond must still read as red, not DIM"
    );
    assert_eq!(
        paint_bash_diamond(ToolStatus::Running, false, 0),
        running_wave_color(0)
    );
    assert_eq!(
        paint_bash_diamond(ToolStatus::Running, false, TOOL_ANIMATION_STEPS / 2),
        running_wave_color(TOOL_ANIMATION_STEPS / 2)
    );
    assert_ne!(
        paint_bash_diamond(ToolStatus::Running, false, 0),
        paint_bash_diamond(ToolStatus::Running, false, TOOL_ANIMATION_STEPS / 2),
        "unselected running diamond must wave"
    );
}

#[test]
fn bash_diamond_keeps_status_color_when_selected() {
    assert_eq!(
        paint_bash_diamond(ToolStatus::Ok, true, 0),
        Color::Rgb(0x50, 0xB4, 0x8C)
    );
    assert_eq!(
        paint_bash_diamond(ToolStatus::Failed, true, 0),
        Color::Rgb(0xDC, 0x5A, 0x64)
    );
    assert_eq!(
        paint_bash_diamond(ToolStatus::Running, true, TOOL_ANIMATION_STEPS / 2),
        running_wave_color(TOOL_ANIMATION_STEPS / 2)
    );
}

#[test]
fn thinking_diamond_waves_like_running_bash() {
    assert_eq!(paint_thought_diamond(true, 0), running_wave_color(0));
    assert_eq!(
        paint_thought_diamond(true, TOOL_ANIMATION_STEPS / 2),
        running_wave_color(TOOL_ANIMATION_STEPS / 2)
    );
    assert_ne!(
        paint_thought_diamond(true, 0),
        paint_thought_diamond(true, TOOL_ANIMATION_STEPS / 2),
        "live thought diamond must wave"
    );
    assert_eq!(paint_thought_diamond(false, 0), rgb(MUTED));
    assert_eq!(
        paint_thought_diamond(false, TOOL_ANIMATION_STEPS / 2),
        rgb(MUTED),
        "collapsed finished thought diamond stays muted"
    );
}

fn thought_diamond_row(v: &TuiView, label: &str) -> u16 {
    (0..v.test_backend().buffer().area().height)
        .find(|&y| {
            let row = buffer_row(v, y);
            row.contains('◆') && row.contains(label)
        })
        .unwrap_or_else(|| panic!("missing {label} diamond\n{}", v.test_backend()))
}

#[test]
fn live_thought_drives_diamond_animation() {
    let mut v = TuiView::headless_for_test(80, 24);
    let started = Instant::now();
    v.tick(started);
    v.apply_event(&SessionEvent::ReasoningDelta {
        text: "plan".into(),
    });
    v.tick(started);
    assert!(v.tool_animation_active());
    let y = thought_diamond_row(&v, "Thinking");
    assert_eq!(fg_of_text(&v, y, "◆"), running_wave_color(v.animation_tick));
    assert_eq!(fg_of_text(&v, y, "Thinking"), rgb(MUTED));

    let first = v.animation_tick;
    v.tick(started + TOOL_ANIMATION_INTERVAL);
    assert_ne!(v.animation_tick, first);
    let y = thought_diamond_row(&v, "Thinking");
    assert_eq!(fg_of_text(&v, y, "◆"), running_wave_color(v.animation_tick));
    assert_eq!(
        fg_of_text(&v, y, "Thinking"),
        rgb(MUTED),
        "only the diamond waves"
    );

    v.apply_event(&SessionEvent::TextDelta { text: "hi".into() });
    let settled = started + TOOL_ANIMATION_INTERVAL * 2;
    v.tick(settled);
    assert!(!v.tool_animation_active());
    let y = thought_diamond_row(&v, "Thought");
    assert_eq!(fg_of_text(&v, y, "◆"), rgb(MUTED));
    assert_eq!(fg_of_text(&v, y, "Thought"), rgb(MUTED));
    let frozen = v.animation_tick;
    v.tick(settled + TOOL_ANIMATION_INTERVAL);
    assert_eq!(v.animation_tick, frozen);
}

#[test]
fn offscreen_live_thought_does_not_drive_diamond_animation() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.apply_event(&SessionEvent::ReasoningDelta {
        text: "plan".into(),
    });
    fill_users(&mut v, 80);
    let now = Instant::now();
    let _ = v.draw_at(now);
    assert!(
        !v.tool_animation_active(),
        "offscreen live thought must not animate the diamond"
    );
    let tick = v.animation_tick;
    v.tick(now + TOOL_ANIMATION_INTERVAL * 3);
    assert_eq!(v.animation_tick, tick);
}

#[test]
fn unselected_finished_bash_diamond_is_green() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "c1".into(),
        name: "bash".into(),
        summary: "echo body".into(),
        display: None,
    });
    v.apply_event(&SessionEvent::ToolFinished {
        call_id: "c1".into(),
        name: "bash".into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: "echo body".into(),
        preview: "unique-bash-body\n".into(),
        preview_truncated: false,
        display: None,
    });
    v.draw().expect("draw bash");
    let title_y = find_row(&v, "Run").expect("bash title");
    assert_eq!(
        fg_of_text(&v, title_y, "◆"),
        Color::Rgb(0x50, 0xB4, 0x8C),
        "default-expanded unselected bash diamond is full Oscura success teal\n{}",
        v.test_backend()
    );
    assert_eq!(
        fg_of_text(&v, title_y, "Run"),
        rgb(FG),
        "expanded unselected Run verb stays primary, not DIM\n{}",
        v.test_backend()
    );

    let id = v.transcript.interactive_ids()[0];
    v.transcript.set_collapsed(id, true);
    v.draw().expect("draw collapsed bash");
    let collapsed_y = find_row(&v, "Run").expect("collapsed bash title");
    assert_eq!(
        fg_of_text(&v, collapsed_y, "◆"),
        Color::Rgb(0x2A, 0x5C, 0x48),
        "collapsed unselected bash diamond is dimmed Oscura success teal\n{}",
        v.test_backend()
    );
    assert_eq!(
        fg_of_text(&v, collapsed_y, "Run"),
        rgb(MUTED),
        "collapsed unselected Run verb is muted\n{}",
        v.test_backend()
    );
}

#[test]
fn bash_body_plain_span_maps_to_tool_output() {
    let body = compose_style(LineStyle::ToolOutput, &SpanStyle::default(), None, false);
    assert_eq!(
        body.fg,
        Some(rgb(TOOL_OUTPUT)),
        "bash/generic body Plain spans use secondary TOOL_OUTPUT, not primary FG"
    );
    assert_ne!(body.fg, Some(rgb(FG)));

    let prompt = compose_style(
        LineStyle::ToolOutput,
        &SpanStyle {
            role: SpanRole::ToolPrompt,
            ..SpanStyle::default()
        },
        None,
        false,
    );
    assert_eq!(prompt.fg, Some(rgb(DIM)), "$ prompt stays ToolPrompt / DIM");
}

#[test]
fn tool_auxiliary_maps_to_theme_dim_without_span_dim() {
    let span = SpanStyle {
        role: SpanRole::ToolAuxiliary,
        ..SpanStyle::default()
    };
    assert!(!span.dim);
    let style = compose_style(LineStyle::ToolOutput, &span, None, false);
    assert_eq!(style.fg, Some(rgb(DIM)));
    assert!(!style.add_modifier.contains(Modifier::DIM));
}

#[test]
fn failed_tool_keeps_label_readable_and_red_suffix() {
    let line = paint_tool_status("◆ Read  secret.rs failed".into(), " failed", rgb(FAILED));

    assert_eq!(line.spans.len(), 3);
    assert_eq!(line.spans[0].content.as_ref(), "◆ Read");
    assert_eq!(line.spans[0].style.fg, Some(rgb(FG)));
    assert_eq!(line.spans[1].content.as_ref(), "  secret.rs");
    assert_eq!(line.spans[1].style.fg, Some(rgb(FG)));
    assert_eq!(line.spans[2].content.as_ref(), " failed");
    assert_eq!(line.spans[2].style.fg, Some(rgb(FAILED)));
}

#[test]
fn tool_frame_status_colors() {
    let mut failed = TuiView::headless_for_test(80, 24);
    failed.apply_event(&SessionEvent::ToolStarted {
        call_id: "c1".into(),
        name: "bash".into(),
        summary: "失败\n$ false".into(),
        display: None,
    });
    failed.apply_event(&SessionEvent::ToolFinished {
        call_id: "c1".into(),
        name: "bash".into(),
        ok: false,
        outcome: InvocationOutcome::Failed,
        summary: "失败\n$ false".into(),
        preview: "boom\n".into(),
        preview_truncated: false,
        display: None,
    });
    expand_first_tool(&mut failed);
    failed.draw().expect("draw failed tool");
    let failed_rails = tool_rail_colors(&failed);
    assert!(
        failed_rails.len() >= 3,
        "expected title, command, and output rails\n{}",
        failed.test_backend()
    );
    assert!(
        failed_rails
            .iter()
            .all(|(_, color)| *color == rgb(BORDER_MUTED)),
        "failed rails must stay faint: {failed_rails:?}"
    );

    let mut ok = TuiView::headless_for_test(80, 24);
    ok.apply_event(&SessionEvent::ToolStarted {
        call_id: "c1".into(),
        name: "bash".into(),
        summary: "成功\n$ true".into(),
        display: None,
    });
    ok.apply_event(&SessionEvent::ToolFinished {
        call_id: "c1".into(),
        name: "bash".into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: "成功\n$ true".into(),
        preview: "done\n".into(),
        preview_truncated: false,
        display: None,
    });
    expand_first_tool(&mut ok);
    ok.draw().expect("draw ok tool");
    let header = buffer_row(&ok, find_row(&ok, "Run").expect("ok header"));
    assert!(
        !header.contains(" ok"),
        "successful tools must not show a green ok: {header:?}"
    );
    let ok_rails = tool_rail_colors(&ok);
    assert!(
        ok_rails
            .iter()
            .all(|(_, color)| *color == rgb(BORDER_MUTED)),
        "completed rails must stay faint: {ok_rails:?}"
    );

    let mut running = TuiView::headless_for_test(80, 24);
    running.apply_event(&SessionEvent::ToolStarted {
        call_id: "c1".into(),
        name: "bash".into(),
        summary: "运行\n$ cargo test".into(),
        display: None,
    });
    running.apply_event(&SessionEvent::ToolOutputDelta {
        call_id: "c1".into(),
        name: "bash".into(),
        text: "compiling\n".into(),
    });
    running.tick(Instant::now());
    let running_rails = tool_rail_colors(&running);
    assert!(
        running_rails.len() >= 3,
        "running frame should include title, command, and output\n{}",
        running.test_backend()
    );
    assert!(
        running_rails
            .iter()
            .all(|(_, color)| *color == rgb(BORDER_MUTED)),
        "running rails must stay faint, not wave: {running_rails:?}"
    );
}

#[test]
fn expanded_edit_rail_is_dim_and_collapsed_bash_has_none() {
    let mut edit = TuiView::headless_for_test(80, 24);
    edit.apply_event(&SessionEvent::ToolStarted {
        call_id: "e1".into(),
        name: "search_replace".into(),
        summary: "card.rs".into(),
        display: None,
    });
    edit.apply_event(&SessionEvent::ToolFinished {
        call_id: "e1".into(),
        name: "search_replace".into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: "card.rs".into(),
        preview: "diff --git a/card.rs b/card.rs\n+ok\n".into(),
        preview_truncated: false,
        display: None,
    });
    expand_first_tool(&mut edit);
    edit.draw().expect("draw edit");
    let y = find_row(&edit, "Edit").expect("edit header");
    assert!(
        !buffer_row(&edit, y).contains('│'),
        "expanded edit title stays in the collapsed column\n{}",
        edit.test_backend()
    );
    let body = find_row(&edit, "+ok").expect("edit body");
    assert_eq!(fg_of_text(&edit, body, "│"), rgb(BORDER_MUTED));

    let mut bash = TuiView::headless_for_test(80, 24);
    bash.apply_event(&SessionEvent::ToolStarted {
        call_id: "c1".into(),
        name: "bash".into(),
        summary: "echo hi".into(),
        display: None,
    });
    bash.apply_event(&SessionEvent::ToolFinished {
        call_id: "c1".into(),
        name: "bash".into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: "echo hi".into(),
        preview: "hi\n".into(),
        preview_truncated: false,
        display: None,
    });
    let id = bash.transcript.interactive_ids()[0];
    bash.transcript.set_collapsed(id, true);
    bash.draw().expect("draw collapsed bash");
    let y = find_row(&bash, "Run").expect("bash title");
    assert!(
        !buffer_row(&bash, y).contains('│'),
        "collapsed bash has no rail\n{}",
        bash.test_backend()
    );
}

#[test]
fn tool_output_line_fills_row_so_collapse_cannot_leave_glyphs() {
    let line = PaintedLine {
        spans: vec![crate::tui::PaintedSpan {
            text: "hello".into(),
            style: SpanStyle::default(),
            source_range: None,
        }],
        timestamp: None,
        style: LineStyle::ToolOutput,
        anchor: AnchorPoint::Header,
        anchor_entry_id: None,
        selectable: None,
        frame: ToolFrame::None,
        background: None,
        target: None,
        header: None,
    };
    let painted = paint_entry_line(line, 80, 0, 0, false, false, ThemePreference::Oscura);
    assert_eq!(
            painted.width(),
            80,
            "short tool rows must pad to the terminal width so a later collapse cannot leave stale glyphs"
        );
}

#[test]
fn collapsing_expanded_bash_does_not_leave_orphaned_markdown_extensions() {
    let preview = "\
On branch nanobuild-mvp
Untracked files:
	docs/superpowers/plans/2026-09-03-tool-frame-rendering.md
	docs/superpowers/specs/2026-09-03-tool-frame-rendering-design.md
";
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_user("提交当前更改的代码");
    v.apply_event(&SessionEvent::TextDelta {
        text: "我来先查看当前仓库的 git 状态，了解有哪些更改需要提交。".into(),
    });
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "c1".into(),
        name: "bash".into(),
        summary: "查看当前 git 状态，了解有哪些更改\n$ git status".into(),
        display: None,
    });
    v.apply_event(&SessionEvent::ToolFinished {
        call_id: "c1".into(),
        name: "bash".into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: "查看当前 git 状态，了解有哪些更改\n$ git status".into(),
        preview: preview.into(),
        preview_truncated: false,
        display: None,
    });
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "c2".into(),
        name: "bash".into(),
        summary: "查看修改的文件统计\n$ git diff --stat".into(),
        display: None,
    });
    v.apply_event(&SessionEvent::ToolFinished {
        call_id: "c2".into(),
        name: "bash".into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: "查看修改的文件统计\n$ git diff --stat".into(),
        preview: " crates/nanobuild/src/tui/render.rs | 12 +++++++++++-\n".into(),
        preview_truncated: false,
        display: None,
    });
    v.draw().expect("draw expanded");
    assert!(
        buffer_has(&v, "tool-frame-rendering.md")
            || (0..v.test_backend().buffer().area().height)
                .any(|y| buffer_row(&v, y).contains(".md")),
        "expanded git status should show the markdown paths\n{}",
        v.test_backend()
    );

    let ids = v.transcript.interactive_ids();
    for id in ids {
        v.transcript.set_collapsed(id, true);
    }
    v.draw().expect("draw collapsed");

    for y in 0..v.test_backend().buffer().area().height {
        let row = buffer_row(&v, y);
        let trimmed = row.trim();
        assert_ne!(
            trimmed,
            ".md",
            "collapsed view left a dangling .md on row {y}\n{}",
            v.test_backend()
        );
        if trimmed.ends_with(".md") {
            assert!(
                trimmed.contains("Run") || trimmed.contains('/'),
                "collapsed view left a path fragment on row {y}: {trimmed:?}\n{}",
                v.test_backend()
            );
        }
    }
    assert!(
        !buffer_has(&v, "Untracked files"),
        "collapsed bash must hide git status output\n{}",
        v.test_backend()
    );
}

#[tokio::test]
async fn tool_frame_chrome_is_not_selectable() {
    let clipboard = MemoryClipboard::new();
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_clipboard(Arc::clone(&clipboard) as Arc<dyn Clipboard>);
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "c1".into(),
        name: "bash".into(),
        summary: "检查\n$ git diff crates/nanobuild/src/tui/card.rs".into(),
        display: None,
    });
    v.apply_event(&SessionEvent::ToolFinished {
        call_id: "c1".into(),
        name: "bash".into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: "检查\n$ git diff crates/nanobuild/src/tui/card.rs".into(),
        preview: "diff --git a/card.rs b/card.rs\n".into(),
        preview_truncated: false,
        display: None,
    });
    v.draw().expect("draw tool");

    let row = find_row(&v, "$ git diff").expect("command row");
    let origin = v.geometry.transcript_area.y;
    let offset = row.saturating_sub(origin) as usize;
    assert_eq!(
        v.scrollback.text_point(offset, 0, true),
        None,
        "the rail column must not be a selectable text point"
    );
    let buf = v.test_backend().buffer();
    let start = (0..buf.area().width)
        .find(|&x| buf[(x, row)].symbol() == "$")
        .expect("prompt");
    let end = (0..buf.area().width)
        .rev()
        .find(|&x| buf[(x, row)].symbol() != " ")
        .expect("command end");
    assert!(v.handle_crossterm(mouse_down(start, row)).is_none());
    assert!(v.handle_crossterm(mouse_drag(end, row)).is_none());
    assert!(v.handle_crossterm(mouse_up(end, row)).is_none());
    wait_clipboard(&mut v, &clipboard, 1).await;
    let copied = clipboard.texts();
    assert_eq!(copied.len(), 1, "{copied:?}");
    assert!(
        copied[0].contains("$ git diff crates/nanobuild/src/tui/card.rs"),
        "{copied:?}"
    );
    assert!(
        !copied[0].contains('│'),
        "copied text must omit the rail: {copied:?}"
    );
}

#[test]
fn tool_frame_selection_and_narrow_layout_regression() {
    let mut v = TuiView::headless_for_test(28, 24);
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "c1".into(),
        name: "bash".into(),
        summary: "查看 card.rs 的更改\n$ git diff crates/nanobuild/src/tui/card.rs".into(),
        display: None,
    });
    v.apply_event(&SessionEvent::ToolFinished {
        call_id: "c1".into(),
        name: "bash".into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: "查看 card.rs 的更改\n$ git diff crates/nanobuild/src/tui/card.rs".into(),
        preview: "diff --git a/card.rs b/card.rs\n+added line\n".into(),
        preview_truncated: false,
        display: None,
    });
    v.draw().expect("draw narrow tool");
    assert_no_horizontal_overflow(&v);
    let header = find_row(&v, "Run").unwrap_or_else(|| panic!("header\n{}", v.test_backend()));
    assert!(
        !buffer_row(&v, header).contains('│'),
        "narrow titles stay in the collapsed column\n{}",
        v.test_backend()
    );
    assert!(
        (header + 1..v.test_backend().buffer().area().height)
            .any(|y| buffer_row(&v, y).contains('│')),
        "narrow bodies keep the rail\n{}",
        v.test_backend()
    );
    let origin = v.geometry.transcript_area.y;
    assert_eq!(
        v.scrollback
            .line_hit(header.saturating_sub(origin) as usize)
            .map(|hit| hit.interactive_header),
        Some(true)
    );
    let body = find_row(&v, "+added").expect("output");
    assert_eq!(
        v.scrollback
            .line_hit(body.saturating_sub(origin) as usize)
            .map(|hit| hit.interactive_header),
        Some(false)
    );
}

#[test]
fn wheel_down_through_bash_blocks_reaches_bottom_without_bouncing() {
    let mut v = TuiView::headless_for_test(150, 16);
    for i in 0..12 {
        let display = Some(tools::ToolDisplayData::Execute(tools::ExecuteDisplay {
            command: "git log --oneline HEAD~20..HEAD | wc -l".into(),
            task_id: None,
            terminal_id: None,
        }));
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: format!("wheel-{i}"),
            name: "bash".into(),
            summary: "统计提交数量".into(),
            display: display.clone(),
        });
        v.apply_event(&SessionEvent::ToolFinished {
            call_id: format!("wheel-{i}"),
            name: "bash".into(),
            ok: true,
            outcome: InvocationOutcome::Succeeded,
            summary: "统计提交数量".into(),
            preview: "20\n".into(),
            preview_truncated: false,
            display,
        });
    }
    v.draw().unwrap();
    v.scroll_to_top();
    v.draw().unwrap();
    for step in 0..60 {
        let before = v.scroll;
        v.handle_crossterm(Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 4,
            row: 4,
            modifiers: KeyModifiers::NONE,
        }));
        v.draw().unwrap();
        assert!(
            v.scroll > before,
            "wheel step {step} bounced: {before} -> {}",
            v.scroll
        );
        let after = v.scroll;
        v.draw().unwrap();
        assert_eq!(v.scroll, after, "idle redraw moved the viewport");
        if v.follow {
            break;
        }
    }
    assert!(v.follow, "downward wheel never reached the bottom");
    for _ in 0..60 {
        let before = v.scroll;
        v.handle_crossterm(Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 4,
            row: 4,
            modifiers: KeyModifiers::NONE,
        }));
        v.draw().unwrap();
        assert!(v.scroll < before, "upward wheel failed to advance");
        if v.scroll == 0 {
            break;
        }
    }
    assert_eq!(v.scroll, 0, "upward wheel never reached the top");
}

#[test]
fn bash_two_line_summary_stays_visible_on_wheel() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_permission_ask(Some(("bash", "查看当前 git 状态\n$ git status")));
    let _ = v.draw();
    let body = v
        .geometry
        .card_layout
        .as_ref()
        .expect("permission card")
        .body;
    let in_card_body = |v: &TuiView, body: Rect, needle: &str| {
        (body.y..body.y.saturating_add(body.height))
            .any(|y| visual_buffer_row(v, y).contains(needle))
    };
    assert!(
        in_card_body(&v, body, "查看当前 git 状态"),
        "description must stay in the card body\n{}",
        v.test_backend()
    );
    assert!(
        in_card_body(&v, body, "$ git status"),
        "command must stay in the card body\n{}",
        v.test_backend()
    );
    assert_eq!(body.height, 2, "two-line bash summary needs two body rows");

    assert!(v
        .handle_crossterm(Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 4,
            row: body.y,
            modifiers: KeyModifiers::NONE,
        }))
        .is_none());
    let _ = v.draw();
    let body = v
        .geometry
        .card_layout
        .as_ref()
        .expect("permission card")
        .body;
    assert!(
        in_card_body(&v, body, "查看当前 git 状态"),
        "wheel must not hide the description\n{}",
        v.test_backend()
    );
    assert!(
        in_card_body(&v, body, "$ git status"),
        "wheel must not hide the command\n{}",
        v.test_backend()
    );
    assert_eq!(
        v.permission.as_ref().map(|state| state.body_scroll),
        Some(0),
        "short summaries must not body-scroll"
    );
}

#[test]
fn clicking_tool_header_gutter_selects_the_tool() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_user("prompt-one");
    finish_view_tool(&mut v, "c1", "bash", "ls");
    v.draw().expect("draw");
    let tool = entry_id_of(&v, |e| matches!(e, TranscriptEntry::Tool { .. }));
    let y = find_row(&v, "Run").expect("tool");
    v.handle_crossterm(mouse_down(0, y));
    assert_eq!(v.focus, Focus::Scrollback);
    assert_eq!(v.selection, Some(InteractionTarget::Member(tool)));
}

#[test]
fn selected_tool_has_no_message_box() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_user("prompt-one");
    finish_view_tool(&mut v, "c1", "bash", "ls");
    v.handle_crossterm(key_code(KeyCode::Tab));
    v.draw().expect("draw");
    let tool_y = find_row(&v, "Run").expect("tool");
    let right = box_right_x(&v);
    assert_eq!(cell_symbol(&v, 0, tool_y), " ");
    assert_ne!(cell_symbol(&v, 0, tool_y), "│");
    assert_ne!(cell_symbol(&v, right, tool_y), "│");
    let buf = v.test_backend().buffer();
    assert!(
        (0..buf.area().width).any(|x| buf[(x, tool_y)].bg == rgb(SELECT_BG)),
        "tool header keeps SELECT_BG\n{}",
        v.test_backend()
    );
}

#[test]
fn expanding_group_on_short_transcript_leaves_follow() {
    let mut v = TuiView::headless_for_test(80, 24);
    finish_view_tool(&mut v, "r1", "read_file", "src/app.rs");
    finish_view_tool(&mut v, "r2", "read_file", "src/render.rs");
    let first = v.transcript.entries()[0].id();
    let _ = v.draw();
    assert!(
        v.scrollback.total_lines() <= v.page.max(1) as usize,
        "fixture must fit on one page"
    );
    assert!(v.follow);
    assert!(!v.activity_state.expanded(first));

    let y = find_row(&v, "Read 2 files").expect("group header");
    assert!(v.handle_crossterm(mouse_down(2, y)).is_none());
    assert!(v.handle_crossterm(mouse_up(2, y)).is_none());
    assert!(
        !v.activity_state.expanded(first),
        "first click on an unselected group header only selects"
    );
    assert!(v.handle_crossterm(mouse_down(2, y)).is_none());
    assert!(v.handle_crossterm(mouse_up(2, y)).is_none());
    assert!(v.activity_state.expanded(first));
    assert!(
        !v.follow,
        "explicit expand must leave follow even when content fits on one page"
    );

    v.focus = Focus::Scrollback;
    v.selection = Some(InteractionTarget::GroupHeader(first));
    v.follow = true;
    v.handle_scrollback_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(!v.activity_state.expanded(first));
    assert!(
        !v.follow,
        "explicit collapse must leave follow even when content fits on one page"
    );

    v.follow = true;
    v.handle_scrollback_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(v.activity_state.expanded(first));
    assert!(!v.follow);

    let scroll_before = v.scroll;
    v.apply_event(&SessionEvent::TextDelta {
        text: "streamed-output\n".repeat(40),
    });
    let _ = v.draw();
    assert!(
        !v.follow,
        "streaming must not resume follow after explicit expand"
    );
    assert_eq!(
        v.scroll, scroll_before,
        "streaming must not yank the viewport to the bottom"
    );
    assert!(
        buffer_has(&v, "Read 2 files") || buffer_has(&v, "app.rs"),
        "expanded group must stay in view\n{}",
        v.test_backend()
    );
}

#[test]
fn scrollback_selection_highlights_tool_header_but_not_expanded_body() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "c1".into(),
        name: "bash".into(),
        summary: "ls".into(),
        display: None,
    });
    v.apply_event(&SessionEvent::ToolOutputDelta {
        call_id: "c1".into(),
        name: "bash".into(),
        text: "tool-body-line".into(),
    });
    v.draw().expect("initial draw");

    v.handle_crossterm(key_code(KeyCode::Tab));
    v.draw().expect("scrollback draw");

    let row = find_row(&v, "Run").expect("selected tool row");
    let buffer = v.test_backend().buffer();
    assert!(
        (0..buffer.area().width).any(|x| buffer[(x, row)].bg == rgb(SELECT_BG)),
        "selected tool header must use the dim selection bar\n{}",
        v.test_backend()
    );
    assert!(
        (0..buffer.area().width).all(|x| !buffer[(x, row)].modifier.contains(Modifier::REVERSED)),
        "selected header must not invert to white\n{}",
        v.test_backend()
    );
    let body_row = find_row(&v, "tool-body-line").expect("expanded tool body");
    assert!(
        (0..buffer.area().width).all(|x| buffer[(x, body_row)].bg != rgb(SELECT_BG)
            && !buffer[(x, body_row)].modifier.contains(Modifier::REVERSED)),
        "selected tool body must remain readable\n{}",
        v.test_backend()
    );
}

#[test]
fn scrollback_selection_highlights_first_header_not_bash_command() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "c1".into(),
        name: "bash".into(),
        summary: "暂存所有更改并提交\n$ git add -A && git commit -m \"feat: x\"".into(),
        display: None,
    });
    v.apply_event(&SessionEvent::ToolOutputDelta {
        call_id: "c1".into(),
        name: "bash".into(),
        text: "commit-body-line".into(),
    });
    v.draw().expect("initial draw");

    v.handle_crossterm(key_code(KeyCode::Tab));
    v.draw().expect("scrollback draw");

    let header_row = find_visual_row(&v, "暂存所有更改并提交").expect("description header");
    let command_row = find_row(&v, "git add").expect("bash command");
    let body_row = find_row(&v, "commit-body-line").expect("stdout");
    let buffer = v.test_backend().buffer();
    assert!(
        (0..buffer.area().width).any(|x| buffer[(x, header_row)].bg == rgb(SELECT_BG)),
        "first header line must be highlighted\n{}",
        v.test_backend()
    );
    for (label, row) in [("command", command_row), ("stdout", body_row)] {
        assert!(
            (0..buffer.area().width).all(|x| buffer[(x, row)].bg != rgb(SELECT_BG)
                && !buffer[(x, row)].modifier.contains(Modifier::REVERSED)),
            "{label} must stay dim and unselected\n{}",
            v.test_backend()
        );
    }
    assert!(
        (0..buffer.area().width).all(|x| !buffer[(x, header_row)]
            .modifier
            .contains(Modifier::REVERSED)),
        "header highlight must not reverse to white\n{}",
        v.test_backend()
    );
}

#[test]
fn unselected_tool_header_click_selects_without_expanding() {
    let mut v = TuiView::headless_for_test(80, 24);
    finish_view_tool(&mut v, "r1", "read_file", "render.rs");
    finish_view_tool(&mut v, "b1", "bash", "echo other-tool");
    let read = entry_id_of(
        &v,
        |e| matches!(e, TranscriptEntry::Tool { name, .. } if name == "read_file"),
    );
    let bash = entry_id_of(
        &v,
        |e| matches!(e, TranscriptEntry::Tool { name, .. } if name == "bash"),
    );
    assert_eq!(v.member_collapsed(read), Some(true));
    assert_eq!(v.member_collapsed(bash), Some(false));
    v.draw().expect("draw");

    let read_y = find_row(&v, "render.rs").expect("read header");
    let title_x = content_x(&v);
    v.handle_crossterm(mouse_down(title_x, read_y));
    v.handle_crossterm(mouse_up(title_x, read_y));
    assert_eq!(v.focus, Focus::Scrollback);
    assert_eq!(v.selection, Some(InteractionTarget::Member(read)));
    assert_eq!(
        v.member_collapsed(read),
        Some(true),
        "unselected header click must select without expanding"
    );

    v.handle_crossterm(mouse_down(title_x, read_y));
    v.handle_crossterm(mouse_up(title_x, read_y));
    assert_eq!(
        v.member_collapsed(read),
        Some(false),
        "clicking the selected header expands it"
    );

    v.draw().expect("redraw after expand");
    let bash_y = find_row(&v, "other-tool").expect("bash header");
    v.handle_crossterm(mouse_down(title_x, bash_y));
    v.handle_crossterm(mouse_up(title_x, bash_y));
    assert_eq!(v.selection, Some(InteractionTarget::Member(bash)));
    assert_eq!(
        v.member_collapsed(bash),
        Some(false),
        "clicking a different header selects it without collapsing"
    );
    assert_eq!(v.member_collapsed(read), Some(false));

    v.focus = Focus::Input;
    v.selection = Some(InteractionTarget::Member(read));
    v.draw().expect("input focus hides the selection");
    let read_y = find_row(&v, "render.rs").expect("read header still visible");
    v.handle_crossterm(mouse_down(title_x, read_y));
    v.handle_crossterm(mouse_up(title_x, read_y));
    assert_eq!(v.focus, Focus::Scrollback);
    assert_eq!(v.selection, Some(InteractionTarget::Member(read)));
    assert_eq!(
        v.member_collapsed(read),
        Some(false),
        "input focus does not count as selected, so the click must not collapse"
    );
}

#[test]
fn mixed_running_and_failed_group_keeps_running_animation() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "r1".into(),
        name: "read_file".into(),
        summary: "src/secret.rs".into(),
        display: None,
    });
    v.apply_event(&SessionEvent::ToolFinished {
        call_id: "r1".into(),
        name: "read_file".into(),
        ok: false,
        outcome: InvocationOutcome::Failed,
        summary: "src/secret.rs".into(),
        preview: String::new(),
        preview_truncated: false,
        display: None,
    });
    start_view_search(&mut v, "s1", "needle", "hit");
    let group_id = v.transcript.entries()[0].id();
    v.focus = Focus::Scrollback;
    v.selection = Some(InteractionTarget::GroupHeader(group_id));
    v.animation_tick = 0;
    let _ = v.draw();

    let header = find_row(&v, "1 running").expect("mixed group header");
    let row = buffer_row(&v, header);
    assert!(
        row.contains("running") && row.contains("failed"),
        "header must keep both statuses: {row:?}"
    );
    assert!(
        v.tool_animation_active(),
        "a visible Running member must keep the running tick"
    );
    assert_eq!(
        fg_of_text(&v, header, "failed"),
        rgb(FAILED),
        "failed fragment must keep FAILED under the running wave\n{}",
        v.test_backend()
    );
    assert_eq!(
        fg_of_text(&v, header, "running"),
        rgb(DIM),
        "running fragment must take the wave at tick 0\n{}",
        v.test_backend()
    );
}

#[test]
fn offscreen_running_tool_does_not_drive_header_animation() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "c1".into(),
        name: "bash".into(),
        summary: "ls".into(),
        display: None,
    });
    fill_users(&mut v, 80);
    let now = Instant::now();
    let _ = v.draw_at(now);
    assert!(
        !v.tool_animation_active(),
        "offscreen running tool must not animate the header"
    );
    let tick = v.animation_tick;
    v.tick(now + TOOL_ANIMATION_INTERVAL * 3);
    assert_eq!(v.animation_tick, tick);
}

#[test]
fn replace_items_into_readonly_group_stays_collapsed() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_user("old-prompt");
    finish_view_tool(&mut v, "old", "bash", "build");
    let _ = v.draw();
    let bash_id = v
        .transcript
        .entries()
        .iter()
        .find_map(|entry| match entry {
            TranscriptEntry::Tool { id, name, .. } if name == "bash" => Some(*id),
            _ => None,
        })
        .expect("old bash");
    assert!(
        v.scrollback
            .keep_visible_members(v.selection, v.anchor.as_ref())
            .contains(&bash_id),
        "expanded bash must be in the pre-replace keep_visible set"
    );

    v.transcript.reset_next_entry_id();
    v.replace_items(&readonly_group_items(
        "new-prompt",
        &["src/a.rs", "src/b.rs"],
    ));
    let _ = v.draw();

    let group_id = v
        .transcript
        .entries()
        .iter()
        .find_map(|entry| match entry {
            TranscriptEntry::Tool { id, name, .. } if name == "read_file" => Some(*id),
            _ => None,
        })
        .expect("replacement reads");
    assert!(
        !v.activity_state.expanded(group_id),
        "full replace must initialize a new readonly group collapsed"
    );
    assert!(
        buffer_has(&v, "Read 2 files"),
        "collapsed replacement group header must render\n{}",
        v.test_backend()
    );
    assert!(
        !buffer_has(&v, "a.rs") && !buffer_has(&v, "b.rs"),
        "stale keep_visible must not expand the replacement group\n{}",
        v.test_backend()
    );
}

#[test]
fn expand_live_thought_compact_and_tool_finish_keep_user_fold() {
    let mut v = TuiView::headless_for_test(80, 24);
    let t0 = Instant::now();
    v.begin_turn();
    v.apply_event(&SessionEvent::ReasoningDelta {
        text: "live-plan".into(),
    });
    let _ = v.draw_at(t0);
    let thought = v.transcript.interactive_ids()[0];
    assert!(v.transcript.entry(thought).is_some_and(|e| matches!(
        e,
        TranscriptEntry::Thought {
            live: true,
            collapsed: true,
            ..
        }
    )));
    v.handle_crossterm(key_code(KeyCode::Tab));
    assert_eq!(v.selection, Some(InteractionTarget::Member(thought)));
    v.handle_crossterm(key_code(KeyCode::Enter));
    assert!(v.transcript.entry(thought).is_some_and(|e| matches!(
        e,
        TranscriptEntry::Thought {
            collapsed: false,
            ..
        }
    )));

    let compact_at = t0 + Duration::from_secs(10);
    v.apply_event(&SessionEvent::OperationStarted {
        operation: shell::SessionOperation::Compacting,
    });
    // apply_event stamps Instant::now(); restamp so draw_at can tell compact's clock from the turn.
    v.turn_status.apply_event(
        &SessionEvent::OperationStarted {
            operation: shell::SessionOperation::Compacting,
        },
        compact_at,
    );
    let _ = v.draw_at(compact_at);
    assert!(
        buffer_has(&v, "Compacting…"),
        "compact must paint through TuiView draw\n{}",
        v.test_backend()
    );
    assert!(
        buffer_has(&v, "0.0s"),
        "compact elapsed is compact's clock\n{}",
        v.test_backend()
    );
    assert!(
        !buffer_has(&v, "10.0s"),
        "must not use the whole-turn clock while compact is visible\n{}",
        v.test_backend()
    );
    v.apply_event(&SessionEvent::TextDelta {
        text: "answer".into(),
    });
    let _ = v.draw_at(compact_at + Duration::from_secs(2));
    assert!(
        buffer_has(&v, "Compacting…"),
        "TextDelta during compact stays masked\n{}",
        v.test_backend()
    );
    assert!(
        !buffer_has(&v, "Responding"),
        "Responding must stay masked during compact\n{}",
        v.test_backend()
    );
    v.apply_event(&SessionEvent::OperationFinished {
        operation: shell::SessionOperation::Compacting,
    });
    let _ = v.draw_at(compact_at + Duration::from_secs(2));
    let (_, restored) = row_above_input(&v);
    assert!(
        restored.contains("Responding…"),
        "finish compact restores Responding on the status row: {restored:?}\n{}",
        v.test_backend()
    );
    assert!(
        !buffer_has(&v, "Compacting…"),
        "finished compact must leave the status row\n{}",
        v.test_backend()
    );
    assert!(v.transcript.entry(thought).is_some_and(|e| matches!(
        e,
        TranscriptEntry::Thought {
            collapsed: false,
            ..
        }
    )));

    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "c1".into(),
        name: "bash".into(),
        summary: "ls".into(),
        display: None,
    });
    let _ = v.draw_at(compact_at);
    let tool = tool_id(&v, "c1");
    v.transcript.set_collapsed(tool, true);
    v.apply_event(&SessionEvent::ToolFinished {
        call_id: "c1".into(),
        name: "bash".into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: "exit 0".into(),
        preview: String::new(),
        preview_truncated: false,
        display: None,
    });
    assert!(v.transcript.entry(tool).is_some_and(|e| matches!(
        e,
        TranscriptEntry::Tool {
            collapsed: true,
            ..
        }
    )));
    assert!(v.transcript.entry(thought).is_some_and(|e| matches!(
        e,
        TranscriptEntry::Thought {
            collapsed: false,
            ..
        }
    )));

    v.set_ui_operation(Some(UiOperation::LoadingSession));
    v.apply_event(&SessionEvent::TurnEnded {
        prompt_id: "p1".into(),
        outcome: shell::TurnOutcome::Completed {
            final_text: String::new(),
        },
    });
    let _ = v.draw_at(compact_at);
    assert!(
        buffer_has(&v, "Loading session…"),
        "TurnEnded must not clear UI Creating operation\n{}",
        v.test_backend()
    );
}

#[test]
fn ux_fix_mcp_details_reach_last_tool_and_return() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Mcps {
        servers: vec![McpsOverlayRow {
            name: "server".into(),
            status: McpServerStatus::Ready,
            tool_count: 80,
            last_error: None,
            tools: (0..80).map(|i| format!("tool-{i:02}")).collect(),
        }],
    }));
    v.handle_crossterm(key_enter());
    v.draw().unwrap();
    for _ in 0..100 {
        v.handle_wheel(1);
        v.draw().unwrap();
    }
    assert!(buffer_has(&v, "tool-79"), "{}", v.test_backend());
    assert!(buffer_has(&v, "server"));
    for _ in 0..100 {
        v.handle_crossterm(key_code(KeyCode::PageUp));
        v.draw().unwrap();
    }
    assert!(buffer_has(&v, "tool-00"));
    v.test_backend_mut().resize(20, 6);
    v.handle_crossterm(Event::Resize(20, 6));
    v.draw().unwrap();
    for _ in 0..100 {
        v.handle_wheel(1);
        v.draw().unwrap();
    }
    assert!(buffer_has(&v, "tool-79"), "{}", v.test_backend());
}
#[test]
fn thought_does_not_paint_streaming_cursor() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.apply_event(&SessionEvent::ReasoningDelta {
        text: "plan".into(),
    });
    v.draw().unwrap();
    assert!(
        find_row(&v, "Thinking").is_some() || buffer_has(&v, "Thinking"),
        "thought header should paint\n{}",
        v.test_backend()
    );
    let buf = v.test_backend().buffer();
    for y in 0..buf.area().height {
        for x in 0..buf.area().width {
            let cell = &buf[(x, y)];
            if cell.symbol() == " " {
                assert!(
                    cell.bg == Color::Reset || cell.bg == rgb(BG_RESET.unwrap_or(BACKGROUND)),
                    "thought must not wash a caret cell at ({x},{y}): {:?}",
                    cell.bg
                );
            }
        }
    }
}

#[tokio::test]
async fn clipboard_and_tool_share_session_image_store() {
    let dir = tempfile::tempdir().expect("tempdir");
    let chat = chat::ChatStateHandle::spawn(dir.path().join("session.jsonl"), "sys".into())
        .await
        .expect("chat");
    let (sampler, _probe) = sampler::scripted_handle(Vec::new());
    let handle = shell::AgentHost::new_session_with_handles(
        dir.path().to_path_buf(),
        agent::AgentDefinition::builtin(),
        sampler,
        chat,
        Arc::new(tools::AtomicPermission::deny_by_default()),
        shell::SessionWiring::new(protocol::ProviderScope::new(
            protocol::ApiBackend::ChatCompletions,
            "test",
            "grok-4",
        )),
    );
    let tool_store = handle.image_store().expect("tool store");
    let again = handle.image_store().expect("cached store");
    assert!(Arc::ptr_eq(&tool_store, &again));

    let mut v = TuiView::headless_for_test(80, 24);
    crate::session_ui::bind_view_session_images(&mut v, &handle);
    let bound = v.image_store.clone().expect("view store");
    assert!(
        Arc::ptr_eq(&tool_store, &bound),
        "clipboard paste must use SessionHandle's shared store"
    );

    v.set_clipboard(FakeImageClipboard::png(tiny_png()));
    assert!(v.handle_crossterm(ctrl_v_key()).is_none());
    tick_until_paste_settled(&mut v).await;
    assert_eq!(v.input.image_spans().len(), 1);

    let fitted = protocol::fit_image(&tiny_png()).expect("tiny png");
    let tool_path =
        tools::ImageStore::store_fitted(tool_store.as_ref(), &fitted).expect("tool write");
    assert_eq!(
        tool_path.parent().map(|path| path.to_path_buf()),
        Some(chat::image_dir_for(&handle.session_path()))
    );

    let filler = tool_path.parent().expect("image dir").join("filler.bin");
    let file = std::fs::File::create(&filler).expect("filler");
    file.set_len(256 * 1024 * 1024).expect("fill quota");
    drop(file);

    v.set_clipboard(FakeImageClipboard::png(tiny_png()));
    assert!(v.handle_crossterm(ctrl_v_key()).is_none());
    tick_until_paste_settled(&mut v).await;
    assert_eq!(v.input.image_spans().len(), 1);
    assert!(
        buffer_has(&v, "image storage full"),
        "paste must observe the shared quota\n{}",
        v.test_backend()
    );
    let tool_error = tool_store.store(&fitted).expect_err("quota");
    assert_eq!(tool_error, "image storage full");
}
