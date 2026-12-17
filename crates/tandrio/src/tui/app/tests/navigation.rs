use super::*;
use crate::tui::sticky::{scroll_to_uncover, ViewportSlot};

#[test]
fn tab_and_enter_preserve_the_tail_of_a_long_reply() {
    let mut v = TuiView::headless_for_test(80, 20);
    v.echo_user("question");
    v.apply_event(&SessionEvent::TextDelta {
        text: (1..=40).map(|i| format!("answer {i}\n")).collect(),
    });
    v.draw().unwrap();
    assert!(buffer_has(&v, "answer 40"));
    for code in [KeyCode::Tab, KeyCode::End, KeyCode::Enter] {
        v.handle_crossterm(key_code(code));
        v.draw().unwrap();
        assert!(
            buffer_has(&v, "answer 40"),
            "{code:?}\n{}",
            v.test_backend()
        );
    }
}

#[test]
fn composer_click_maps_visible_rows_unicode_and_images_to_safe_stops() {
    let mut v = TuiView::headless_for_test(32, 18);
    v.set_input("a\nb\nc\nd\ne\nf\n中👩‍💻X\nlast");
    v.draw().unwrap();
    let y = v.geometry.input_area.bottom() - 3;
    let x = v.geometry.input_area.x + 3 + 4;
    assert_eq!(v.test_backend().buffer()[(x, y)].symbol(), "X");
    v.handle_crossterm(mouse_down(x, y));
    v.handle_crossterm(mouse_up(x, y));
    v.handle_crossterm(key('!'));
    assert!(v.input.buffer().ends_with("中👩‍💻!X\nlast"));
    v.set_input(&"a".repeat(52));
    v.draw().unwrap();
    let area = v.geometry.input_area;
    let width = usize::from(area.width - 4);
    v.handle_crossterm(mouse_down(area.x + 6, area.y + 2));
    v.handle_crossterm(mouse_up(area.x + 6, area.y + 2));
    assert_eq!(v.input.cursor(), width + 3);
    v.clear_input();
    assert!(v
        .input
        .insert_image(protocol::ImageRef::path("example.png")));
    v.draw().unwrap();
    let area = v.geometry.input_area;
    v.handle_crossterm(mouse_down(area.x + 5, area.y + 1));
    v.handle_crossterm(mouse_up(area.x + 5, area.y + 1));
    assert!(v.input.cursor() == 0 || v.input.cursor() == v.input.buffer().len());
    assert_eq!(v.input.image_spans().len(), 1);
}

#[tokio::test]
async fn composer_drag_copies_without_submitting_or_replacing_the_draft() {
    let clipboard = MemoryClipboard::new();
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_clipboard(Arc::clone(&clipboard) as Arc<dyn Clipboard>);
    v.set_input("hello\n世界!");
    v.draw().unwrap();
    let area = v.geometry.input_area;
    let x = area.x + 3;
    v.handle_crossterm(mouse_down(x, area.y + 1));
    // Stop on the second cell of 界, before the final punctuation.
    v.handle_crossterm(mouse_drag(x + 3, area.y + 2));
    v.draw().unwrap();
    assert!(v.test_backend().buffer()[(x, area.y + 1)]
        .modifier
        .contains(Modifier::REVERSED));
    v.handle_crossterm(mouse_up(x + 3, area.y + 2));
    wait_clipboard(&mut v, &clipboard, 1).await;
    assert_eq!(clipboard.texts(), ["hello\n世界"]);
    assert_eq!(v.input_text(), "hello\n世界!");
}

#[test]
fn scrollback_navigation_skips_members_hidden_inside_read_group() {
    let mut v = TuiView::headless_for_test(80, 24);
    finish_view_tool(&mut v, "r1", "read_file", "src/app.rs");
    finish_view_tool(&mut v, "r2", "read_file", "src/render.rs");
    finish_view_tool(&mut v, "b1", "bash", "cargo test");
    v.sync_scrollback();
    let read_group = v.transcript.entries()[0].id();
    let bash = v.transcript.entries()[2].id();
    v.focus = Focus::Scrollback;
    v.selection = Some(InteractionTarget::GroupHeader(read_group));

    v.move_selection(1);

    assert_eq!(v.selection, Some(InteractionTarget::Member(bash)));
}

#[test]
fn page_up_and_mouse_scroll_return_none() {
    let mut v = TuiView::headless_for_test(80, 24);
    for i in 0..40 {
        v.echo_user(&format!("line {i}"));
    }
    let _ = v.draw();
    assert!(v.follow);
    assert!(v.handle_crossterm(key_code(KeyCode::PageUp)).is_none());
    assert!(!v.follow);
    assert!(v
        .handle_crossterm(Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 1,
            row: 1,
            modifiers: KeyModifiers::NONE,
        }))
        .is_none());
}

#[test]
fn long_search_title_fits_complete_tui_transcript_width() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.apply_event(&SessionEvent::ToolStarted {
            call_id: "c1".into(),
            name: "grep".into(),
            summary: r#""fn span_style|fn code_style|fn link_style|SpanRole::" in crates/tandrio/src/tui/markdown.rs"#.into(),
            display: None,
        });
    v.apply_event(&SessionEvent::ToolFinished {
        call_id: "c1".into(),
        name: "grep".into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: "19 matches".into(),
        preview: String::new(),
        preview_truncated: false,
        display: None,
    });

    v.draw().expect("draw long search title");

    let row = find_row(&v, "Search").expect("search header");
    let header = buffer_row(&v, row);
    assert!(
        header.contains('…'),
        "pattern was not compacted: {header:?}"
    );
    assert!(
        header.contains("crates/tandrio/src/tui/markdown.rs"),
        "search location was clipped: {header:?}"
    );
    assert!(
        header.trim_end().ends_with("(19 matches)"),
        "match count was clipped: {header:?}"
    );
    let next = buffer_row(&v, row.saturating_add(1));
    assert!(
        !next.contains("matches)"),
        "search header wrapped into a second row: {next:?}"
    );
}

#[test]
fn status_is_separated_from_transcript_by_a_blank_row() {
    let mut v = TuiView::headless_for_test(80, 24);
    fill_users(&mut v, 40);
    v.begin_turn();
    let now = Instant::now();
    let _ = v.draw_at(now);
    let (status_y, status) = row_above_input(&v);
    assert!(
        status.contains("Waiting for response…"),
        "missing status above input: {status:?}\n{}",
        v.test_backend()
    );
    assert!(status_y >= 2, "status row too close to the top: {status_y}");
    let gap = buffer_row(&v, status_y - 1);
    assert!(
        gap.trim().is_empty(),
        "expected a blank row between transcript and status\n{}",
        v.test_backend()
    );
    assert!(
        buffer_row(&v, status_y - 2).contains("line "),
        "history should sit just above the blank row\n{}",
        v.test_backend()
    );
}

#[test]
fn skill_expanded_header_stays_bright_when_unselected() {
    let header = Some(HeaderPresentation {
        expanded: true,
        group: false,
        status_diamond: false,
        pulse_diamond: false,
        keep_expanded_bright: true,
    });
    let name = SpanStyle {
        role: SpanRole::ToolPath,
        ..SpanStyle::default()
    };
    let verb = SpanStyle {
        role: SpanRole::Plain,
        bold: true,
        ..SpanStyle::default()
    };
    assert_eq!(
        compose_style(LineStyle::ToolHeader(ToolStatus::Ok), &name, header, false).fg,
        Some(rgb(TOOL_PATH)),
        "expanded skill name stays path-colored when unselected"
    );
    let verb_style = compose_style(LineStyle::ToolHeader(ToolStatus::Ok), &verb, header, false);
    assert_eq!(verb_style.fg, Some(rgb(FG)));
    assert!(verb_style.add_modifier.contains(Modifier::BOLD));
    let collapsed = Some(HeaderPresentation {
        expanded: false,
        group: false,
        status_diamond: false,
        pulse_diamond: false,
        keep_expanded_bright: true,
    });
    assert_eq!(
        compose_style(
            LineStyle::ToolHeader(ToolStatus::Ok),
            &name,
            collapsed,
            false
        )
        .fg,
        Some(rgb(MUTED)),
        "collapsed unselected skill stays muted"
    );
    let collapsed_verb = compose_style(
        LineStyle::ToolHeader(ToolStatus::Ok),
        &verb,
        collapsed,
        false,
    );
    assert_eq!(collapsed_verb.fg, Some(rgb(MUTED)));
    assert!(collapsed_verb.add_modifier.contains(Modifier::BOLD));
}

#[test]
fn readonly_diamond_stays_dim_when_unselected() {
    let header = Some(HeaderPresentation {
        expanded: false,
        group: false,
        status_diamond: false,
        pulse_diamond: false,
        keep_expanded_bright: false,
    });
    let indicator = SpanStyle {
        role: SpanRole::ToolIndicator,
        ..SpanStyle::default()
    };
    assert_eq!(
        compose_style(
            LineStyle::ToolHeader(ToolStatus::Ok),
            &indicator,
            header,
            false
        )
        .fg,
        Some(rgb(MUTED))
    );
}

#[test]
fn notice_event_toasts_instead_of_transcript() {
    let mut v = TuiView::headless_for_test(80, 12);
    v.apply_event(&SessionEvent::Notice {
        text: "skipped binary: bin.dat".into(),
    });
    v.tick(Instant::now());
    assert!(
        buffer_has(&v, "skipped binary: bin.dat"),
        "Notice must toast for 2s\n{}",
        v.test_backend()
    );
    assert!(
        !v.transcript.entries().iter().any(|entry| {
            matches!(
                entry,
                TranscriptEntry::System { text, .. } if text.contains("skipped binary")
            )
        }),
        "Notice must not enter the transcript"
    );

    let mut err = TuiView::headless_for_test(80, 12);
    err.apply_event(&SessionEvent::Error {
        message: "boom".into(),
    });
    err.tick(Instant::now());
    assert!(
        err.transcript.entries().iter().any(|entry| {
            matches!(
                entry,
                TranscriptEntry::System {
                    text,
                    kind: SystemKind::Error,
                    ..
                } if text == "boom"
            )
        }),
        "Error still goes to transcript"
    );
    assert!(
        err.toast.is_none(),
        "Error must not toast: {:?}",
        err.toast.as_ref().map(|toast| toast.text.as_str())
    );
}

#[test]
fn off_bottom_delta_sets_cue_resize_and_fold_do_not() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.apply_event(&SessionEvent::ReasoningDelta {
        text: "ponder".into(),
    });
    fill_users(&mut v, 40);
    let _ = v.draw();
    assert!(v.handle_crossterm(key_code(KeyCode::PageUp)).is_none());
    assert!(!v.follow);
    let thought = v.transcript.interactive_ids()[0];
    let rev = v.transcript.content_revision();
    let _ = v.draw();
    assert!(
        buffer_has(&v, JUMP_TO_BOTTOM_CUE),
        "leaving the bottom without new output still offers jump\n{}",
        v.test_backend()
    );
    assert!(buffer_has(&v, "· esc"));
    assert!(!buffer_has(&v, NEW_MESSAGES_CUE));
    assert_cue_centered(&v, JUMP_TO_BOTTOM_CUE);

    let _ = v.terminal.resize(Rect::new(0, 0, 60, 20));
    assert!(v.handle_crossterm(Event::Resize(60, 20)).is_none());
    let _ = v.draw();
    assert!(!v.new_output, "resize must not set the new-output cue");
    assert!(buffer_has(&v, JUMP_TO_BOTTOM_CUE));
    assert!(!buffer_has(&v, NEW_MESSAGES_CUE));
    assert_eq!(v.transcript.content_revision(), rev);

    v.transcript.toggle_collapsed(thought);
    let _ = v.draw();
    assert!(!v.new_output, "fold must not set the new-output cue");
    assert!(buffer_has(&v, JUMP_TO_BOTTOM_CUE));
    assert!(!buffer_has(&v, NEW_MESSAGES_CUE));
    assert_eq!(v.transcript.content_revision(), rev);

    v.apply_event(&SessionEvent::TextDelta {
        text: "fresh assistant".into(),
    });
    let _ = v.draw();
    assert!(v.new_output);
    assert!(
        buffer_has(&v, NEW_MESSAGES_CUE),
        "assistant delta while off-bottom must show new-messages cue\n{}",
        v.test_backend()
    );
    assert!(buffer_has(&v, "· esc"));
    assert!(!buffer_has(&v, JUMP_TO_BOTTOM_CUE));
    assert_cue_centered(&v, NEW_MESSAGES_CUE);

    v.apply_event(&SessionEvent::ReasoningDelta {
        text: "more thought".into(),
    });
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "c1".into(),
        name: "bash".into(),
        summary: "ls".into(),
        display: None,
    });
    v.apply_event(&SessionEvent::ToolOutputDelta {
        call_id: "c1".into(),
        name: "bash".into(),
        text: "out\n".into(),
    });
    let _ = v.draw();
    assert!(v.new_output);
    assert!(buffer_has(&v, NEW_MESSAGES_CUE));
    assert!(!buffer_has(&v, JUMP_TO_BOTTOM_CUE));
}

#[test]
fn clicking_follow_cue_returns_to_bottom() {
    let mut v = TuiView::headless_for_test(80, 24);
    fill_users(&mut v, 40);
    let _ = v.draw();
    v.handle_crossterm(key_code(KeyCode::PageUp));
    let _ = v.draw();
    assert!(!v.follow);
    let jump_y = find_row(&v, JUMP_TO_BOTTOM_CUE).expect("jump cue");
    v.handle_crossterm(mouse_down(cue_glyph_x(&v, jump_y), jump_y));
    let _ = v.draw();
    assert!(v.follow, "clicking the cue pill must follow the bottom");
    assert!(!buffer_has(&v, JUMP_TO_BOTTOM_CUE));
    assert!(!buffer_has(&v, NEW_MESSAGES_CUE));

    v.handle_crossterm(key_code(KeyCode::PageUp));
    v.apply_event(&SessionEvent::TextDelta {
        text: "fresh".into(),
    });
    let _ = v.draw();
    assert!(v.new_output);
    let msg_y = find_row(&v, NEW_MESSAGES_CUE).expect("new-messages cue");
    v.handle_crossterm(mouse_down(cue_glyph_x(&v, msg_y), msg_y));
    let _ = v.draw();
    assert!(v.follow);
    assert!(!v.new_output);
    assert!(!buffer_has(&v, NEW_MESSAGES_CUE));
    assert!(!buffer_has(&v, JUMP_TO_BOTTOM_CUE));
}

fn cue_glyph_x(v: &TuiView, y: u16) -> u16 {
    (0..v.width)
        .find(|&x| cell_symbol(v, x, y) == "↓")
        .expect("cue glyph")
}

#[test]
fn clicking_beside_the_follow_cue_stays_put() {
    let mut v = TuiView::headless_for_test(80, 24);
    fill_users(&mut v, 40);
    let _ = v.draw();
    v.handle_crossterm(key_code(KeyCode::PageUp));
    let _ = v.draw();
    let y = find_row(&v, JUMP_TO_BOTTOM_CUE).expect("jump cue");
    let edge = v.geometry.cue_area.right().saturating_sub(1);
    assert!(edge >= v.geometry.cue_button.right());
    v.handle_crossterm(mouse_down(edge, y));
    let _ = v.draw();
    assert!(!v.follow, "empty cue-row space must not jump");
    assert!(buffer_has(&v, JUMP_TO_BOTTOM_CUE));
}

#[test]
fn hovering_the_follow_cue_recolors_the_whole_pill() {
    let mut v = TuiView::headless_for_test(80, 24);
    fill_users(&mut v, 40);
    let _ = v.draw();
    v.handle_crossterm(key_code(KeyCode::PageUp));
    let _ = v.draw();
    let y = find_row(&v, JUMP_TO_BOTTOM_CUE).expect("jump cue");
    let colors = crate::tui::cue_palette(v.theme);
    let pill = pill_columns(&v, y, rgb(colors.bg));
    assert!(pill.len() > 2, "pill needs padding cells");
    assert_eq!(cell_symbol(&v, pill[0], y), " ");
    assert_eq!(cell_symbol(&v, *pill.last().unwrap(), y), " ");
    let buf = v.test_backend().buffer();
    for x in &pill {
        let cell = &buf[(*x, y)];
        assert_eq!(cell.fg, rgb(colors.fg));
        assert_eq!(cell.bg, rgb(colors.bg));
        assert!(!cell.modifier.contains(Modifier::BOLD));
    }
    if pill[0] > 0 {
        assert_ne!(buf[(pill[0] - 1, y)].bg, rgb(colors.bg));
    }
    let x = pill[pill.len() / 2];
    v.handle_crossterm(mouse_move(x, y));
    let _ = v.draw();
    let hovered = pill_columns(&v, y, rgb(colors.hover_bg));
    assert_eq!(hovered, pill);
    let buf = v.test_backend().buffer();
    for x in &hovered {
        let cell = &buf[(*x, y)];
        assert_eq!(cell.fg, rgb(colors.hover_fg));
        assert_eq!(cell.bg, rgb(colors.hover_bg));
        assert!(cell.modifier.contains(Modifier::BOLD));
    }
    v.handle_crossterm(mouse_move(0, 0));
    let _ = v.draw();
    let buf = v.test_backend().buffer();
    assert_eq!(buf[(x, y)].bg, rgb(colors.bg));
    assert!(!buf[(x, y)].modifier.contains(Modifier::BOLD));
}

#[test]
fn follow_cue_label_drops_esc_as_the_line_gets_narrow() {
    let label = super::super::paint_line::follow_cue_label;
    assert_eq!(label(false, 24), Some(" ↓ Jump to bottom · esc "));
    assert_eq!(label(false, 23), Some(" ↓ Jump to bottom "));
    assert_eq!(label(false, 16), Some(" ↓ Bottom · esc "));
    assert_eq!(label(false, 10), Some(" ↓ Bottom "));
    assert_eq!(label(false, 3), Some(" ↓ "));
    assert_eq!(label(false, 2), None);
    assert_eq!(label(true, 22), Some(" ↓ New messages · esc "));
    assert_eq!(label(true, 21), Some(" ↓ New messages "));
    assert_eq!(label(true, 13), Some(" ↓ New · esc "));
    assert_eq!(label(true, 7), Some(" ↓ New "));
    assert_eq!(label(true, 3), Some(" ↓ "));
    assert_eq!(label(true, 2), None);
}

#[test]
fn esc_off_the_bottom_returns_and_keeps_the_draft() {
    let mut v = TuiView::headless_for_test(80, 24);
    fill_users(&mut v, 40);
    let _ = v.draw();
    v.handle_crossterm(key_code(KeyCode::PageUp));
    v.handle_crossterm(key('h'));
    v.handle_crossterm(key('i'));
    assert!(!v.follow);
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(v.follow);
    assert_eq!(v.input.buffer(), "hi");
    assert!(v.pending_esc.is_none());
    let _ = v.draw();
    assert!(!buffer_has(&v, "press again to clear"));
    assert!(!buffer_has(&v, JUMP_TO_BOTTOM_CUE));
}

#[test]
fn esc_off_the_bottom_then_arms_rewind_once_home() {
    let mut v = TuiView::headless_for_test(80, 24);
    fill_users(&mut v, 40);
    let _ = v.draw();
    v.handle_crossterm(key_code(KeyCode::PageUp));
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(v.follow);
    assert!(v.pending_esc.is_none());
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(matches!(
        v.pending_esc.as_ref().map(|pending| pending.arm),
        Some(EscArm::Rewind)
    ));
}

#[test]
fn esc_dismisses_slash_before_returning_to_the_bottom() {
    let mut v = TuiView::headless_for_test(80, 24);
    fill_users(&mut v, 40);
    let _ = v.draw();
    v.handle_crossterm(key_code(KeyCode::PageUp));
    v.handle_crossterm(key('/'));
    assert!(v.input.overlay_open());
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(!v.follow);
    assert!(!v.input.overlay_open());
    assert_eq!(v.input.buffer(), "/");
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(v.follow);
    assert_eq!(v.input.buffer(), "/");
    assert!(v.pending_esc.is_none());
}

#[test]
fn esc_returns_when_the_queue_hides_the_pill() {
    let mut v = TuiView::headless_for_test(80, 24);
    fill_users(&mut v, 40);
    let _ = v.draw();
    v.handle_crossterm(key_code(KeyCode::PageUp));
    seed_two_queued(&mut v);
    let _ = v.draw();
    assert!(v.overlays.queue_painted());
    assert!(v.geometry.cue_area.height > 0);
    assert!(buffer_has(&v, JUMP_TO_BOTTOM_CUE), "{}", v.test_backend());
    assert!(!buffer_has(&v, "↓ Latest"), "{}", v.test_backend());
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(v.follow);
    let _ = v.draw();
    assert!(!buffer_has(&v, JUMP_TO_BOTTOM_CUE));
    assert!(!buffer_has(&v, "↓ Latest"));
}

#[test]
fn esc_aborts_a_queue_edit_before_returning_to_the_bottom() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.follow = false;
    v.editing_queue = Some(QueueEditSession {
        prompt_id: "p".into(),
        stash: None,
    });
    v.set_input("edited");
    assert!(matches!(
        v.handle_crossterm(key_code(KeyCode::Esc)),
        Some(InputEvent::QueueAbortEdit { drain: true })
    ));
    assert!(!v.follow);
    assert!(v.editing_queue.is_none());
}

fn pill_columns(v: &TuiView, y: u16, bg: ratatui::style::Color) -> Vec<u16> {
    let buffer = v.test_backend().buffer();
    (0..buffer.area().width)
        .filter(|&x| buffer[(x, y)].bg == bg)
        .collect()
}

#[test]
fn scroll_up_with_short_content_does_not_show_jump_cue() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_user("short prompt");
    let _ = v.draw();
    assert!(v.follow);
    assert!(!buffer_has(&v, JUMP_TO_BOTTOM_CUE));

    v.handle_crossterm(key_code(KeyCode::PageUp));
    let _ = v.draw();
    assert!(v.follow, "page up on short content must not leave bottom");
    assert!(
        !buffer_has(&v, JUMP_TO_BOTTOM_CUE),
        "short content must not display jump cue\n{}",
        v.test_backend()
    );
}

#[test]
fn help_previews_long_shortcuts_on_focus_and_keeps_explicit_expansion() {
    let mut v = TuiView::headless_for_test(58, 20);
    v.overlay(OverlayCommand::Open(OverlayOpen::Help {
        session_id: "sess-1".into(),
    }));
    v.draw().unwrap();
    assert!(popup_has(&v, "send or follow up"), "{}", v.test_backend());
    assert!(!popup_has(&v, "sess-1"));
    v.handle_crossterm(key_code(KeyCode::Down));
    v.draw().unwrap();
    assert!(!popup_has(&v, "send or follow up"));
    assert!(popup_has(&v, "send / follow up"));
    v.handle_crossterm(key_code(KeyCode::Right));
    assert!(v.overlays.modal_list.expanded.contains("Shift+Enter"));
    v.handle_crossterm(key_code(KeyCode::Left));
    assert!(!v.overlays.modal_list.expanded.contains("Shift+Enter"));
}

#[test]
fn selected_user_draws_box_in_insets() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_header(Some("tandrio-mvp"), Path::new("/tmp"));
    v.set_branch_segment(Some(BranchSegment {
        name: "tandrio-mvp".into(),
        glyphs: String::new(),
    }));
    v.echo_user("hello-gutter");
    v.draw().expect("draw");
    let user_y = find_row(&v, "hello-gutter").expect("user");
    assert_eq!(cell_symbol(&v, 0, user_y), " ");
    v.handle_crossterm(key_code(KeyCode::Tab));
    v.draw().expect("selected");
    assert_eq!(v.focus, Focus::Scrollback);
    let user_y = find_row(&v, "hello-gutter").expect("user");
    let right = box_right_x(&v);
    assert_eq!(cell_symbol(&v, 0, user_y), "│");
    assert_eq!(cell_symbol(&v, right, user_y), "│");
    assert_eq!(cell_symbol(&v, 1, user_y), " ");
    assert_eq!(cell_symbol(&v, 2, user_y), "›");
    assert_eq!(cell_symbol(&v, 4, user_y), "h");
    let buf = v.test_backend().buffer();
    assert_eq!(buf[(0, user_y)].fg, rgb(BORDER_FOCUS));
    assert_eq!(buf[(right, user_y)].fg, rgb(BORDER_FOCUS));
    assert_eq!(buf[(2, user_y)].bg, rgb(USER_BG));
    assert_ne!(buf[(0, user_y)].bg, rgb(USER_BG));
    assert_ne!(buf[(right, user_y)].bg, rgb(USER_BG));
    assert!(
        user_y > 0,
        "first user must have a row above for rounded corners"
    );
    assert_eq!(cell_symbol(&v, 0, user_y - 1), "╭");
    assert_eq!(cell_symbol(&v, right, user_y - 1), "╮");
    let status = status_footer_row(&v);
    assert!(
        buffer_row(&v, status).contains("⎇ tandrio-mvp"),
        "branch stays on the status row\n{}",
        v.test_backend()
    );
    assert!(
        !buffer_row(&v, header_y(&v)).contains("tandrio-mvp"),
        "branch is not on the first transcript row\n{}",
        v.test_backend()
    );
    assert_ne!(
        cell_symbol(&v, 0, status),
        "╭",
        "selection box must not wrap the status row\n{}",
        v.test_backend()
    );
    let below = user_y + 1;
    assert_eq!(cell_symbol(&v, 0, below), "╰");
    assert_eq!(cell_symbol(&v, right, below), "╯");
    assert_no_dashed_box(&v);
}

#[test]
fn short_selected_user_does_not_box_header() {
    let mut v = TuiView::headless_for_test(20, 12);
    v.set_header(Some("tandrio-mvp"), Path::new("/tmp"));
    v.set_branch_segment(Some(BranchSegment {
        name: "tandrio-mvp".into(),
        glyphs: String::new(),
    }));
    v.echo_user("short-user");
    v.handle_crossterm(key_code(KeyCode::Tab));
    v.draw().expect("draw");
    let user_y = find_row(&v, "short-user").expect("user");
    let status = status_footer_row(&v);
    let status_text = buffer_row(&v, status);
    assert_eq!(cell_symbol(&v, 0, user_y), "│");
    if user_y > 0 {
        assert_eq!(cell_symbol(&v, 0, user_y - 1), "╭");
    }
    // Content width is 18. `/tmp · ⎇ tandrio-mvp` is wider, so the branch drops.
    assert!(
        status_text.contains("/tmp"),
        "cwd stays on the status row\n{}",
        v.test_backend()
    );
    let height = v.test_backend().buffer().area().height;
    for y in 0..height {
        if y == status {
            continue;
        }
        assert!(
            !buffer_row(&v, y).contains("tandrio-mvp"),
            "branch text stays off non-status rows\n{}",
            v.test_backend()
        );
    }
    assert_ne!(
        cell_symbol(&v, 0, status),
        "╭",
        "selection box must not wrap the status row\n{}",
        v.test_backend()
    );
}

#[test]
fn narrow_selected_user_box_sits_in_one_col_gutter() {
    let mut v = TuiView::headless_for_test(20, 16);
    v.echo_user("hello-gutter");
    v.handle_crossterm(key_code(KeyCode::Tab));
    v.draw().expect("draw");
    let user_y = find_row(&v, "hello-gutter").expect("user");
    assert_eq!(cell_symbol(&v, 0, user_y), "│");
    assert_eq!(cell_symbol(&v, 19, user_y), "│");
    assert_eq!(cell_symbol(&v, 1, user_y), "›");
    assert!(user_y > 0);
    assert_eq!(cell_symbol(&v, 0, user_y - 1), "╭");
    assert_eq!(cell_symbol(&v, 19, user_y - 1), "╮");
}

#[test]
fn selected_assistant_draws_box_with_gap_corners() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_user("prompt-one");
    v.apply_event(&SessionEvent::TextDelta {
        text: "unique-assistant-reply".into(),
    });
    v.handle_crossterm(key_code(KeyCode::Tab));
    v.draw().expect("draw");
    let y = find_row(&v, "unique-assistant-reply").expect("assistant");
    let right = box_right_x(&v);
    assert_eq!(cell_symbol(&v, 0, y), "│");
    assert_eq!(cell_symbol(&v, right, y), "│");
    assert_eq!(cell_symbol(&v, 0, y - 1), "╭");
    assert_eq!(cell_symbol(&v, right, y - 1), "╮");
    let below = y + 1;
    if below < v.geometry.transcript_area.bottom() {
        assert_eq!(cell_symbol(&v, 0, below), "╰");
        assert_eq!(cell_symbol(&v, right, below), "╯");
    }
    let buf = v.test_backend().buffer();
    assert!(
        (0..buf.area().width).all(|x| buf[(x, y)].bg != rgb(SELECT_BG)),
        "assistant must not use SELECT_BG\n{}",
        v.test_backend()
    );
    assert_no_dashed_box(&v);
}

#[test]
fn selected_user_box_stays_solid_when_head_scrolled_off() {
    let mut v = TuiView::headless_for_test(80, 12);
    v.echo_user(&format!("unique-user-head {}", "word ".repeat(200)));
    v.handle_crossterm(key_code(KeyCode::Tab));
    // Tab 的 reveal 会把长 User 的首行拉回视口；再 End 才能测到顶裁切。
    v.handle_crossterm(key_code(KeyCode::End));
    v.draw().expect("draw");
    assert!(
        find_row(&v, "unique-user-head").is_none(),
        "head must be scrolled off under follow\n{}",
        v.test_backend()
    );
    let y = (v.geometry.transcript_area.y..v.geometry.transcript_area.bottom())
        .find(|&row| buffer_row(&v, row).contains("word"))
        .expect("visible wrap line");
    let right = box_right_x(&v);
    assert_eq!(cell_symbol(&v, 0, y), "│");
    assert_eq!(cell_symbol(&v, right, y), "│");
    assert_ne!(cell_symbol(&v, 0, y), "╭");
    assert_no_dashed_box(&v);
}

#[test]
fn selected_last_user_flush_with_viewport_bottom_closes_box() {
    let mut v = TuiView::headless_for_test(80, 12);
    for i in 0..20 {
        v.echo_user(&format!("pad-user-{i}"));
    }
    v.echo_user("unique-last-user");
    v.draw().expect("layout");
    let last = entry_id_of(
        &v,
        |e| matches!(e, TranscriptEntry::User { text, .. } if text == "unique-last-user"),
    );
    v.handle_crossterm(key_code(KeyCode::Tab));
    v.draw().expect("selected");
    let page = v.geometry.transcript_area.height as usize;
    let (start, len) = v.scrollback.entry_span(last).expect("last user span");
    let last_body = start + len - 1;
    v.follow = false;
    v.scroll = last_body.saturating_add(1).saturating_sub(page);
    v.anchor = v.scrollback.anchor_at(v.scroll);
    v.draw().expect("flush");
    let y = find_row(&v, "unique-last-user").expect("last user visible");
    assert_eq!(
        y,
        v.geometry.transcript_area.bottom() - 1,
        "last body must sit on the last transcript row\n{}",
        v.test_backend()
    );
    let right = box_right_x(&v);
    assert_eq!(cell_symbol(&v, 0, y), "│");
    assert_eq!(cell_symbol(&v, right, y), "│");
    assert_eq!(cell_symbol(&v, 0, y + 1), "╰");
    assert_eq!(cell_symbol(&v, right, y + 1), "╯");
    assert_no_dashed_box(&v);
}

#[test]
fn selected_assistant_after_skill_draws_complete_solid_box() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_user("请加载 skill");
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "s1".into(),
        name: "load_skill".into(),
        summary: "Skill codebase-memory".into(),
        display: Some(skill_display("")),
    });
    v.apply_event(&SessionEvent::ToolFinished {
        call_id: "s1".into(),
        name: "load_skill".into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: "Skill codebase-memory".into(),
        preview: String::new(),
        preview_truncated: false,
        display: Some(skill_display("")),
    });
    v.apply_event(&SessionEvent::TextDelta {
        text: "unique-asst-head\n- unique-bullet-one\n- unique-bullet-two".into(),
    });
    v.handle_crossterm(key_code(KeyCode::Tab));
    v.draw().expect("draw");
    let y = find_row(&v, "unique-bullet-two").expect("last bullet");
    let first = find_row(&v, "unique-asst-head").expect("assistant head");
    let right = box_right_x(&v);
    assert_eq!(cell_symbol(&v, 0, first), "│");
    assert_eq!(cell_symbol(&v, 0, first - 1), "╭");
    assert_eq!(cell_symbol(&v, right, first - 1), "╮");
    assert_eq!(cell_symbol(&v, 0, y), "│");
    assert_eq!(cell_symbol(&v, 0, y + 1), "╰");
    assert_eq!(cell_symbol(&v, right, y + 1), "╯");
    assert_no_dashed_box(&v);
    let skill_y = find_row(&v, "Skill").expect("skill tool");
    assert_eq!(cell_symbol(&v, 0, skill_y), " ");
}

#[test]
fn clicking_message_box_gutter_selects_the_message() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_user("unique-click-user");
    v.apply_event(&SessionEvent::TextDelta {
        text: "unique-click-assistant".into(),
    });
    v.draw().expect("draw");
    let user = entry_id_of(
        &v,
        |e| matches!(e, TranscriptEntry::User { text, .. } if text == "unique-click-user"),
    );
    let asst = entry_id_of(&v, |e| matches!(e, TranscriptEntry::Assistant { .. }));
    let user_y = find_row(&v, "unique-click-user").expect("user");
    let asst_y = find_row(&v, "unique-click-assistant").expect("assistant");
    let right = box_right_x(&v);

    v.handle_crossterm(mouse_down(0, user_y));
    assert_eq!(v.focus, Focus::Scrollback);
    assert_eq!(v.selection, Some(InteractionTarget::Member(user)));

    v.handle_crossterm(mouse_down(right, asst_y));
    assert_eq!(v.selection, Some(InteractionTarget::Member(asst)));

    v.handle_crossterm(mouse_down(1, user_y));
    assert_eq!(v.selection, Some(InteractionTarget::Member(user)));

    v.handle_crossterm(mouse_down(0, user_y.saturating_sub(1)));
    assert_eq!(
        v.selection,
        Some(InteractionTarget::Member(user)),
        "clicking the top corner selects the user"
    );
    v.handle_crossterm(mouse_down(right, user_y + 1));
    assert_eq!(
        v.selection,
        Some(InteractionTarget::Member(user)),
        "clicking the bottom corner selects the user"
    );

    v.handle_crossterm(mouse_down(right, asst_y));
    assert_eq!(v.selection, Some(InteractionTarget::Member(asst)));
    v.handle_crossterm(mouse_down(0, user_y.saturating_sub(1)));
    assert_eq!(
        v.selection,
        Some(InteractionTarget::Member(user)),
        "clicking the first-user top corner selects it even from another message"
    );
}

#[test]
fn clicking_narrow_gutter_selects_the_user() {
    let mut v = TuiView::headless_for_test(20, 16);
    v.echo_user("narrow-hit");
    v.draw().expect("draw");
    let user = entry_id_of(
        &v,
        |e| matches!(e, TranscriptEntry::User { text, .. } if text == "narrow-hit"),
    );
    let y = find_row(&v, "narrow-hit").expect("user");
    v.handle_crossterm(mouse_down(0, y));
    assert_eq!(v.focus, Focus::Scrollback);
    assert_eq!(v.selection, Some(InteractionTarget::Member(user)));
    v.handle_crossterm(mouse_down(19, y));
    assert_eq!(v.selection, Some(InteractionTarget::Member(user)));
}

#[test]
fn expanded_skill_title_stays_bright_when_user_is_selected() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_skill_user("p1", "demo-skill", "unique-skill-prompt");
    v.apply_event(&SessionEvent::SkillInvocationUpdated {
        prompt_id: "p1".into(),
        phase: None,
        outcome: Some(InvocationOutcome::Succeeded),
        display: Some(protocol::SkillInvocationDisplay {
            version: 1,
            name: "demo-skill".into(),
            source: "project".into(),
            base_directory: "/repo".into(),
            original_input: "unique-skill-prompt".into(),
            args_preview: String::new(),
            body_preview: "# Demo\nbody".into(),
            body_truncated: false,
        }),
        error: None,
    });
    let skill = entry_id_of(
        &v,
        |e| matches!(e, TranscriptEntry::Tool { name, .. } if name == "load_skill"),
    );
    v.transcript.set_collapsed(skill, false);
    v.handle_crossterm(key_code(KeyCode::Tab));
    v.handle_crossterm(key_code(KeyCode::Up));
    v.draw().expect("draw");
    let user = entry_id_of(
        &v,
        |e| matches!(e, TranscriptEntry::User { text, .. } if text == "unique-skill-prompt"),
    );
    assert_eq!(v.selection, Some(InteractionTarget::Member(user)));
    let title_y = find_row(&v, "demo-skill").expect("skill title");
    assert_eq!(fg_of_text(&v, title_y, "demo-skill"), rgb(TOOL_PATH));
    assert_eq!(fg_of_text(&v, title_y, "Skill"), rgb(FG));
}

#[test]
fn transcript_wraps_to_inset_content_width() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_user(&"x".repeat(66));
    let _ = v.draw();
    let rows: Vec<u16> = (0..v.test_backend().buffer().area().height)
        .filter(|&y| buffer_row(&v, y).contains('x'))
        .collect();
    assert!(
        rows.len() >= 2,
        "66 columns must wrap once timestamps reserve 11 of 76 inset cols\n{}",
        v.test_backend()
    );
}

#[test]
fn keyboard_selection_exits_follow_even_if_target_visible() {
    let mut v = TuiView::headless_for_test(80, 24);
    fill_users(&mut v, 40);
    finish_view_tool(&mut v, "t1", "bash", "alpha-cmd");
    finish_view_tool(&mut v, "t2", "bash", "beta-cmd");
    let _ = v.draw();
    assert!(v.follow);
    let ids = v.transcript.interactive_ids();
    let alpha = InteractionTarget::Member(ids[ids.len() - 2]);
    let beta = InteractionTarget::Member(ids[ids.len() - 1]);
    let page = v.page.max(1) as usize;
    let follow_off = v.scrollback.follow_offset(page);
    let in_view = v.scrollback.interactive_in_view(follow_off, page);
    assert!(
        in_view.contains(&alpha) && in_view.contains(&beta),
        "both tool titles must already be visible at the follow viewport"
    );

    v.handle_crossterm(key_code(KeyCode::Tab));
    assert_eq!(v.focus, Focus::Scrollback);
    assert_eq!(v.selection, Some(beta));
    v.handle_crossterm(key_code(KeyCode::Up));
    assert_eq!(v.selection, Some(alpha));
    let _ = v.draw();
    assert!(
        !v.follow,
        "selecting a still-visible target must leave follow"
    );
    assert!(
        buffer_has(&v, "alpha-cmd"),
        "selected title must stay on screen\n{}",
        v.test_backend()
    );
    let scroll_before = v.scroll;

    v.apply_event(&SessionEvent::TextDelta {
        text: "streamed-output\n".repeat(40),
    });
    let _ = v.draw();
    assert!(
        !v.follow,
        "streaming must not resume follow after selection"
    );
    assert_eq!(
        v.scroll, scroll_before,
        "streaming must not yank the viewport back to the bottom"
    );
    assert!(
        buffer_has(&v, "alpha-cmd"),
        "selected title must remain visible after streaming\n{}",
        v.test_backend()
    );
    assert!(
        v.scroll < v.scrollback.follow_offset(v.page.max(1) as usize),
        "viewport must stay pinned above the new bottom"
    );
}

#[test]
fn collapsing_read_after_title_scrolls_offscreen_does_not_overflow() {
    let mut v = TuiView::headless_for_test(80, 12);
    let body = (1..=40)
        .map(|n| format!("body-line-{n}"))
        .collect::<Vec<_>>()
        .join("\n");
    start_view_read(&mut v, "r1", "src/long.rs", &body);
    finish_view_read(&mut v, "r1", "src/long.rs", &body);
    let id = tool_id(&v, "r1");
    let _ = v.draw();

    v.focus = Focus::Scrollback;
    v.selection = Some(InteractionTarget::Member(id));
    v.handle_scrollback_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    assert!(matches!(
        v.transcript.entry(id),
        Some(TranscriptEntry::Tool {
            collapsed: false,
            ..
        })
    ));

    v.sync_scrollback();
    let (start, _) = v
        .scrollback
        .target_span(InteractionTarget::Member(id))
        .expect("member span");
    let page = v.page.max(1) as usize;
    assert!(
        v.scrollback.total_lines() > page,
        "fixture must be taller than the viewport"
    );
    v.follow = false;
    v.scroll = start.saturating_add(page);
    v.anchor = v.scrollback.anchor_at(v.scroll);
    assert!(
        start < v.scroll,
        "title must sit above the visible window before collapse"
    );

    v.handle_scrollback_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
    assert!(matches!(
        v.transcript.entry(id),
        Some(TranscriptEntry::Tool {
            collapsed: true,
            ..
        })
    ));
}

#[test]
fn scrollback_keys_navigate_fold_and_users() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_user("user-one");
    v.apply_event(&SessionEvent::TextDelta {
        text: "assistant-one".into(),
    });
    v.apply_event(&SessionEvent::ReasoningDelta {
        text: "thought body".into(),
    });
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
    v.echo_user("user-two");
    let _ = v.draw();

    let user_one = entry_id_of(
        &v,
        |e| matches!(e, TranscriptEntry::User { text, .. } if text == "user-one"),
    );
    let assistant = entry_id_of(&v, |e| matches!(e, TranscriptEntry::Assistant { .. }));
    let thought = entry_id_of(&v, |e| matches!(e, TranscriptEntry::Thought { .. }));
    let tool = entry_id_of(&v, |e| matches!(e, TranscriptEntry::Tool { .. }));
    let user_two = entry_id_of(
        &v,
        |e| matches!(e, TranscriptEntry::User { text, .. } if text == "user-two"),
    );

    v.handle_crossterm(key_code(KeyCode::Tab));
    assert_eq!(v.selection, Some(InteractionTarget::Member(user_two)));
    v.handle_crossterm(key_code(KeyCode::Up));
    assert_eq!(v.selection, Some(InteractionTarget::Member(tool)));
    v.handle_crossterm(key_code(KeyCode::Up));
    assert_eq!(v.selection, Some(InteractionTarget::Member(thought)));
    v.handle_crossterm(key_code(KeyCode::Up));
    assert_eq!(v.selection, Some(InteractionTarget::Member(assistant)));
    v.handle_crossterm(key_code(KeyCode::Up));
    assert_eq!(v.selection, Some(InteractionTarget::Member(user_one)));
    v.handle_crossterm(key_code(KeyCode::Up));
    assert_eq!(
        v.selection,
        Some(InteractionTarget::Member(user_one)),
        "clamp at first message"
    );

    v.handle_crossterm(key_code(KeyCode::Enter));
    assert!(matches!(
        v.transcript.entry(user_one),
        Some(TranscriptEntry::User { .. })
    ));

    v.handle_crossterm(key_code(KeyCode::Down));
    v.handle_crossterm(key_code(KeyCode::Down));
    assert_eq!(v.selection, Some(InteractionTarget::Member(thought)));
    v.handle_crossterm(key_code(KeyCode::Enter));
    assert!(v.transcript.entry(thought).is_some_and(|e| matches!(
        e,
        TranscriptEntry::Thought {
            collapsed: false,
            ..
        }
    )));
    v.handle_crossterm(key_code(KeyCode::Enter));
    v.handle_crossterm(key_code(KeyCode::Right));
    v.handle_crossterm(key_code(KeyCode::Left));
    assert!(v.transcript.entry(thought).is_some_and(|e| matches!(
        e,
        TranscriptEntry::Thought {
            collapsed: true,
            ..
        }
    )));

    let user_y = find_row(&v, "user-one").expect("user row");
    v.handle_crossterm(mouse_down(content_x(&v).saturating_add(2), user_y));
    assert_eq!(v.focus, Focus::Scrollback);
    assert_eq!(v.selection, Some(InteractionTarget::Member(user_one)));

    fill_users(&mut v, 30);
    let _ = v.draw();
    if v.focus == Focus::Scrollback {
        v.handle_crossterm(key_code(KeyCode::Tab));
    }
    v.handle_crossterm(key_code(KeyCode::Tab));
    v.handle_crossterm(key_code(KeyCode::Home));
    assert!(!v.follow);
    assert_eq!(v.scroll, 0);
    v.handle_crossterm(key(']'));
    let after_first = v.scroll;
    assert!(after_first > 0);
    v.handle_crossterm(key(']'));
    assert!(v.scroll >= after_first);
    v.handle_crossterm(key('['));
    v.handle_crossterm(key_code(KeyCode::End));
    assert!(v.follow);
}

#[test]
fn jump_user_selects_the_landed_user() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_user("user-one");
    finish_view_tool(&mut v, "c1", "bash", "ls");
    v.echo_user("user-two");
    let _ = v.draw();
    let user_one = entry_id_of(
        &v,
        |e| matches!(e, TranscriptEntry::User { text, .. } if text == "user-one"),
    );
    let user_two = entry_id_of(
        &v,
        |e| matches!(e, TranscriptEntry::User { text, .. } if text == "user-two"),
    );

    v.handle_crossterm(key_code(KeyCode::Tab));
    assert_eq!(v.selection, Some(InteractionTarget::Member(user_two)));
    v.handle_crossterm(key_code(KeyCode::Home));
    v.handle_crossterm(key(']'));
    assert_eq!(v.selection, Some(InteractionTarget::Member(user_two)));
    v.handle_crossterm(key('['));
    assert_eq!(v.selection, Some(InteractionTarget::Member(user_one)));
    v.draw().expect("bracket");
    let y = find_row(&v, "user-one").expect("user-one visible");
    assert_eq!(cell_symbol(&v, 0, y), "│");
    assert_eq!(cell_symbol(&v, box_right_x(&v), y), "│");
    assert!(y > 0);
    assert_eq!(cell_symbol(&v, 0, y - 1), "╭");
    assert_eq!(cell_symbol(&v, box_right_x(&v), y - 1), "╮");
}

#[test]
fn selecting_next_message_scrolls_until_the_block_is_fully_visible() {
    let mut v = TuiView::headless_for_test(80, 12);
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "c1".into(),
        name: "bash".into(),
        summary: "Check render.rs diff details".into(),
        display: None,
    });
    v.apply_event(&SessionEvent::ToolOutputDelta {
        call_id: "c1".into(),
        name: "bash".into(),
        text: (1..=20)
            .map(|i| format!("diff-line-{i}\n"))
            .collect::<String>(),
    });
    v.apply_event(&SessionEvent::TextDelta {
        text: "asst-head-unique\nasst-mid-unique\nasst-tail-unique".into(),
    });
    v.draw().expect("layout");
    let tool = entry_id_of(&v, |e| matches!(e, TranscriptEntry::Tool { .. }));
    let asst = entry_id_of(&v, |e| matches!(e, TranscriptEntry::Assistant { .. }));
    let (start, len) = v
        .scrollback
        .target_span(InteractionTarget::Member(asst))
        .expect("assistant span");
    assert!(
        len > 1,
        "fixture must wrap the last message across multiple rows"
    );

    v.handle_crossterm(key_code(KeyCode::Tab));
    v.handle_crossterm(key_code(KeyCode::Up));
    v.draw().expect("tool selected");
    assert_eq!(v.selection, Some(InteractionTarget::Member(tool)));
    assert!(
        find_row(&v, "asst-tail-unique").is_none(),
        "Down-target tail must start off-screen after focusing the tool\n{}",
        v.test_backend()
    );

    v.handle_crossterm(key_code(KeyCode::Down));
    v.draw().expect("message selected");
    assert_eq!(v.selection, Some(InteractionTarget::Member(asst)));
    let head = find_row(&v, "asst-head-unique").expect("focused block head");
    let tail = find_row(&v, "asst-tail-unique").expect("focused block tail");
    let top = v.geometry.transcript_area.y;
    let bottom = v.geometry.transcript_area.bottom();
    assert!(
            head >= top && tail < bottom,
            "focused block must sit fully in the transcript, span={start}+{len} page={} scroll={} follow={}\n{}",
            v.page,
            v.scroll,
            v.follow,
            v.test_backend()
        );
    assert_eq!(cell_symbol(&v, 0, head), "│");
    assert_eq!(cell_symbol(&v, 0, tail), "│");
    if head > 0 {
        assert_eq!(cell_symbol(&v, 0, head - 1), "╭");
    }
    if tail + 1 < v.test_backend().buffer().area().height {
        assert_eq!(cell_symbol(&v, 0, tail + 1), "╰");
    }
    assert!(
        !buffer_has(&v, JUMP_TO_BOTTOM_CUE),
        "fully visible last block must not offer jump to bottom\n{}",
        v.test_backend()
    );
}

#[test]
fn selecting_a_full_page_reply_from_the_top_keeps_its_start_visible() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_user("pinned-question");
    v.draw().expect("page");
    let page = v.page.max(1) as usize;
    let reply = (0..page)
        .map(|i| format!("reply-line-{i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    v.apply_event(&SessionEvent::TextDelta { text: reply });
    v.follow = false;
    v.scroll = 0;
    v.draw().expect("top");
    let asst = entry_id_of(&v, |e| matches!(e, TranscriptEntry::Assistant { .. }));
    let (start, len) = v
        .scrollback
        .target_span(InteractionTarget::Member(asst))
        .expect("assistant span");
    let end = start.saturating_add(len);
    let aligned = end.saturating_sub(page);
    assert!(
        len <= page && end > page,
        "reply must extend past the first page and still fit in one page, len={len} page={page}"
    );
    assert!(
        aligned.saturating_add(v.sticky_header_rows_at(aligned, page)) > start,
        "bottom-align must be the case that hides the reply start"
    );

    v.handle_crossterm(key_code(KeyCode::Tab));
    v.draw().expect("selected");

    assert_eq!(v.selection, Some(InteractionTarget::Member(asst)));
    let header = v.sticky_header_rows_at(v.scroll, page);
    assert!(
        v.scroll.saturating_add(header) <= start,
        "reply start stays in the content window, scroll={} header={} start={start}",
        v.scroll,
        header
    );
    let row = find_row(&v, "reply-line-00").expect("first reply line");
    let top = v.geometry.transcript_area.y;
    assert!(
        row >= top.saturating_add(header as u16),
        "first reply line sits under the pin, row={row} top={top} header={header}\n{}",
        v.test_backend()
    );
}

#[test]
fn mouse_header_toggles_and_body_selects() {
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
        text: "tool-body-line\n".into(),
    });
    let _ = v.draw();
    let id = v.transcript.interactive_ids()[0];
    assert!(v.transcript.entry(id).is_some_and(|e| matches!(
        e,
        TranscriptEntry::Tool {
            collapsed: false,
            ..
        }
    )));

    let header_y = find_row(&v, "Run").expect("tool header");
    v.handle_crossterm(mouse_down(2, header_y));
    assert_eq!(v.focus, Focus::Scrollback);
    assert_eq!(v.selection, Some(InteractionTarget::Member(id)));
    assert!(v.transcript.entry(id).is_some_and(|e| matches!(
        e,
        TranscriptEntry::Tool {
            collapsed: false,
            ..
        }
    )));
    v.handle_crossterm(mouse_up(2, header_y));
    assert!(
        v.transcript.entry(id).is_some_and(|e| matches!(
            e,
            TranscriptEntry::Tool {
                collapsed: false,
                ..
            }
        )),
        "first click on an unselected header only selects"
    );
    v.handle_crossterm(mouse_down(2, header_y));
    v.handle_crossterm(mouse_up(2, header_y));
    assert!(v.transcript.entry(id).is_some_and(|e| matches!(
        e,
        TranscriptEntry::Tool {
            collapsed: true,
            ..
        }
    )));

    v.transcript.set_collapsed(id, false);
    let _ = v.draw();
    let body_y = find_row(&v, "tool-body-line").expect("tool body");
    v.handle_crossterm(mouse_down(4, body_y));
    assert_eq!(v.selection, Some(InteractionTarget::Member(id)));
    assert!(v.transcript.entry(id).is_some_and(|e| matches!(
        e,
        TranscriptEntry::Tool {
            collapsed: false,
            ..
        }
    )));
}

#[test]
fn transcript_click_pins_viewport_without_folding() {
    let mut v = TuiView::headless_for_test(80, 24);
    fill_users(&mut v, 40);
    finish_view_tool(&mut v, "r1", "read_file", "render.rs");
    let read = entry_id_of(
        &v,
        |e| matches!(e, TranscriptEntry::Tool { name, .. } if name == "read_file"),
    );
    v.draw().expect("draw");
    assert!(v.follow);
    let y = find_row(&v, "render.rs").expect("read header at the bottom");
    let x = content_x(&v);
    assert!(v.handle_crossterm(mouse_down(x, y)).is_none());
    assert!(v.handle_crossterm(mouse_up(x, y)).is_none());
    assert_eq!(v.focus, Focus::Scrollback);
    assert_eq!(v.selection, Some(InteractionTarget::Member(read)));
    assert_eq!(
        v.member_collapsed(read),
        Some(true),
        "selecting the header must not expand it"
    );
    assert!(
        !v.follow,
        "selecting a block must stop following the bottom"
    );

    let mut v = TuiView::headless_for_test(80, 24);
    fill_users(&mut v, 40);
    let user = entry_id_of(
        &v,
        |e| matches!(e, TranscriptEntry::User { text, .. } if text == "line 39"),
    );
    v.draw().expect("draw");
    assert!(v.follow);
    let y = find_row(&v, "line 39").expect("last user");
    assert!(v.handle_crossterm(mouse_down(content_x(&v), y)).is_none());
    assert!(v.handle_crossterm(mouse_up(content_x(&v), y)).is_none());
    assert_eq!(v.selection, Some(InteractionTarget::Member(user)));
    assert!(
        !v.follow,
        "clicking a message must stop following the bottom"
    );
}

#[tokio::test]
async fn mouse_drag_selects_and_copies_transcript_text() {
    let clipboard = MemoryClipboard::new();
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_clipboard(Arc::clone(&clipboard) as Arc<dyn Clipboard>);
    v.echo_user("alpha beta gamma");
    v.draw().expect("initial draw");

    let row = find_row(&v, "alpha beta gamma").expect("user row");
    let start = content_x(&v).saturating_add(2);
    let end = start + "alpha beta".len() as u16 - 1;

    assert!(v.handle_crossterm(mouse_down(start, row)).is_none());
    assert!(v.handle_crossterm(mouse_drag(end, row)).is_none());
    v.draw().expect("selection draw");
    for col in start..=end {
        assert!(
            v.test_backend().buffer()[(col, row)]
                .modifier
                .contains(Modifier::REVERSED),
            "selected cell {col} must be highlighted\n{}",
            v.test_backend()
        );
    }

    assert!(v.handle_crossterm(mouse_up(end, row)).is_none());
    for _ in 0..20 {
        v.tick(Instant::now());
        if !clipboard.texts().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(clipboard.texts(), vec!["alpha beta".to_string()]);
    assert!(buffer_has(&v, "Copied selection"));
}

#[tokio::test]
async fn mouse_drag_copies_cjk_across_markdown_lines() {
    let clipboard = MemoryClipboard::new();
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_clipboard(Arc::clone(&clipboard) as Arc<dyn Clipboard>);
    v.apply_event(&SessionEvent::TextDelta {
        text: "第一行 **粗体**\n第二行 `代码`".into(),
    });
    v.draw().expect("initial draw");

    let first_row = find_visual_row(&v, "第一行 粗体")
        .unwrap_or_else(|| panic!("first markdown row\n{}", v.test_backend()));
    let last_row = find_visual_row(&v, "第二行 代码")
        .unwrap_or_else(|| panic!("second markdown row\n{}", v.test_backend()));
    let end = content_x(&v) + UnicodeWidthStr::width("第二行 代码") as u16 - 1;
    assert!(v
        .handle_crossterm(mouse_down(content_x(&v), first_row))
        .is_none());
    assert!(v.handle_crossterm(mouse_drag(end, last_row)).is_none());
    assert!(v.handle_crossterm(mouse_up(end, last_row)).is_none());

    for _ in 0..20 {
        v.tick(Instant::now());
        if !clipboard.texts().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        clipboard.texts(),
        vec!["第一行 粗体\n第二行 代码".to_string()]
    );
}

fn command_view() -> (TuiView, u16, u16) {
    let mut v = TuiView::headless_for_test(80, 24);
    v.replace_items(&[ConversationItem::assistant(
        "前一段\n\n```bash\ngit stash list\n```\n\n下一段",
        vec![],
    )]);
    v.draw().unwrap();
    let row = find_visual_row(&v, "│ git stash list").expect("command row");
    let first = content_x(&v) + 2;
    assert_eq!(cell_symbol(&v, first, row), "g");
    (v, first, row)
}

#[tokio::test]
async fn transcript_drag_from_padding_copies_only_the_command_in_either_direction() {
    let (mut v, first, y) = command_view();
    let clipboard = MemoryClipboard::new();
    v.set_clipboard(clipboard.clone());
    let last = first + "git stash list".len() as u16 - 1;
    for (start, end) in [(first - 1, last), (first - 2, last + 8), (last + 1, first)] {
        v.handle_crossterm(mouse_down(start, y));
        v.handle_crossterm(mouse_drag(end, y));
        v.draw().unwrap();
        for x in (first - 2)..=last + 1 {
            assert_eq!(
                v.test_backend().buffer()[(x, y)]
                    .modifier
                    .contains(Modifier::REVERSED),
                (first..=last).contains(&x),
                "start={start}, end={end}, x={x}"
            );
        }
        let count = clipboard.texts().len();
        v.handle_crossterm(mouse_up(end, y));
        wait_clipboard(&mut v, &clipboard, count + 1).await;
        assert_eq!(
            clipboard.texts().get(count).map(String::as_str),
            Some("git stash list")
        );
    }
}

#[tokio::test]
async fn transcript_drag_from_padding_can_select_one_cell() {
    let (mut v, first, y) = command_view();
    let clipboard = MemoryClipboard::new();
    v.set_clipboard(clipboard.clone());
    let last = first + "git stash list".len() as u16 - 1;
    for (from, to, expected) in [(first - 1, first, "g"), (last + 1, last, "t")] {
        let count = clipboard.texts().len();
        v.handle_crossterm(mouse_down(from, y));
        v.handle_crossterm(mouse_drag(to, y));
        v.handle_crossterm(mouse_up(to, y));
        wait_clipboard(&mut v, &clipboard, count + 1).await;
        assert_eq!(
            clipboard.texts().get(count).map(String::as_str),
            Some(expected)
        );
    }
}

#[test]
fn transcript_drag_waiting_for_text_is_cancelled_by_reflow() {
    let (mut v, first, y) = command_view();
    v.handle_crossterm(mouse_down(first, y - 1));
    v.apply_event(&SessionEvent::TextDelta {
        text: "additional output".into(),
    });
    v.handle_crossterm(mouse_drag(first, y));
    v.handle_crossterm(mouse_drag(first + 5, y));
    assert!(v.text_selection.is_none());
    v.handle_crossterm(mouse_up(first + 5, y));
    assert_eq!(v.copy_in_flight, 0);
}

#[tokio::test]
async fn transcript_drag_from_empty_rows_anchors_where_text_is_entered() {
    let (mut v, first, y) = command_view();
    let clipboard = MemoryClipboard::new();
    v.set_clipboard(clipboard.clone());
    for start in [y - 2, y - 1, y + 1] {
        v.handle_crossterm(mouse_down(first, start));
        v.handle_crossterm(mouse_drag(first + 1, y - 1));
        v.handle_crossterm(mouse_drag(first + 4, y));
        v.handle_crossterm(mouse_drag(first + 8, y));
        let count = clipboard.texts().len();
        v.handle_crossterm(mouse_up(first + 8, y));
        wait_clipboard(&mut v, &clipboard, count + 1).await;
        assert_eq!(
            clipboard.texts().get(count).map(String::as_str),
            Some("stash")
        );
    }
}

#[tokio::test]
async fn transcript_drag_on_borders_stops_at_text_but_can_continue_into_the_next_paragraph() {
    let (mut v, first, y) = command_view();
    let clipboard = MemoryClipboard::new();
    v.set_clipboard(clipboard.clone());
    let last = first + "git stash list".len() as u16 - 1;
    for (start, end_y) in [(first, y + 1), (first, y + 2), (last, y - 1), (last, y - 2)] {
        v.handle_crossterm(mouse_down(start, y));
        v.handle_crossterm(mouse_drag(first + 3, end_y));
        let count = clipboard.texts().len();
        v.handle_crossterm(mouse_up(first + 3, end_y));
        wait_clipboard(&mut v, &clipboard, count + 1).await;
        assert_eq!(
            clipboard.texts().get(count).map(String::as_str),
            Some("git stash list")
        );
    }

    let next = find_visual_row(&v, "下一段").unwrap();
    v.handle_crossterm(mouse_down(first, y));
    v.handle_crossterm(mouse_drag(first, y + 1));
    v.handle_crossterm(mouse_drag(first, next));
    v.handle_crossterm(mouse_up(first, next));
    wait_clipboard(&mut v, &clipboard, 5).await;
    assert_eq!(clipboard.texts()[4], "git stash list\n\n下一");
}

#[tokio::test]
async fn transcript_drag_from_outer_margin_selects_wide_text() {
    let (mut v, _, _) = command_view();
    let clipboard = MemoryClipboard::new();
    v.set_clipboard(clipboard.clone());
    let row = find_visual_row(&v, "前一段").unwrap();
    let start = content_x(&v) - 1;
    v.handle_crossterm(mouse_down(start, row));
    v.handle_crossterm(mouse_drag(start + 3, row));
    v.handle_crossterm(mouse_up(start + 3, row));
    wait_clipboard(&mut v, &clipboard, 1).await;
    assert_eq!(clipboard.texts(), ["前一"]);
}

#[test]
fn transcript_drag_without_text_or_after_cancel_never_copies() {
    let (mut v, first, y) = command_view();
    for (start, end) in [(first - 2, first - 2), (first + 18, first + 30)] {
        v.handle_crossterm(mouse_down(start, y));
        v.handle_crossterm(mouse_drag(end, y));
        v.handle_crossterm(mouse_up(end, y));
        assert!(v.text_selection.is_none());
    }
    v.handle_crossterm(mouse_down(first, y - 1));
    v.handle_crossterm(mouse_drag(first, y - 2));
    v.handle_crossterm(mouse_up(first, y - 2));
    assert!(v.text_selection.is_none());
    for row in [y, y - 1] {
        v.handle_crossterm(mouse_down(first, row));
        v.cancel_pointer_capture();
        v.handle_crossterm(mouse_drag(first, y));
        v.handle_crossterm(mouse_drag(first + 5, y));
        assert!(v.text_selection.is_none());
    }
    assert_eq!(v.copy_in_flight, 0);
}

#[tokio::test]
async fn transcript_drag_from_tool_indicator_does_not_toggle_the_header() {
    let clipboard = MemoryClipboard::new();
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_clipboard(clipboard.clone());
    finish_view_tool(&mut v, "r1", "read_file", "render.rs");
    v.draw().unwrap();
    let id = tool_id(&v, "r1");
    let y = find_row(&v, "render.rs").unwrap();
    let x = content_x(&v);
    v.handle_crossterm(mouse_down(x, y));
    v.handle_crossterm(mouse_up(x, y));
    assert!(v.text_selection.is_none());
    assert_eq!(v.member_collapsed(id), Some(true));
    v.handle_crossterm(mouse_down(x, y));
    v.handle_crossterm(mouse_drag(x + 5, y));
    v.handle_crossterm(mouse_up(x + 5, y));
    wait_clipboard(&mut v, &clipboard, 1).await;
    assert_eq!(clipboard.texts(), ["Read"]);
    assert_eq!(v.member_collapsed(id), Some(true));
    v.handle_crossterm(mouse_down(x, y));
    v.handle_crossterm(mouse_up(x, y));
    assert_eq!(v.member_collapsed(id), Some(false));
    assert_eq!(v.copy_in_flight, 0);
}

#[test]
fn mouse_drag_on_bottom_gap_stays_inside_transcript_viewport() {
    let mut v = TuiView::headless_for_test(80, 24);
    fill_users(&mut v, 40);
    finish_view_tool(&mut v, "select", "read_file", "visible-selection-header");
    v.apply_event(&SessionEvent::TextDelta {
        text: "offscreen-assistant".into(),
    });
    v.draw().expect("initial draw");
    let tool = tool_id(&v, "select");
    v.focus = Focus::Scrollback;
    v.selection = Some(InteractionTarget::Member(tool));
    v.follow = false;
    v.new_output = true;
    v.draw().expect("pinned draw");
    let header = v
        .scrollback
        .target_span(InteractionTarget::Member(tool))
        .expect("tool header")
        .0;
    let gap = (header..v.scrollback.total_lines().saturating_sub(1))
        .find(|line| v.scrollback.text_point(*line, 0, false).is_none())
        .expect("separator before the assistant");
    v.scroll = gap.saturating_sub(v.page.saturating_sub(1) as usize);
    v.anchor = v.scrollback.anchor_at(v.scroll);
    v.draw().expect("separator at bottom draw");
    let area = v.geometry.transcript_area;
    assert_eq!(v.scroll + area.height as usize - 1, gap);
    let anchor = (v.scroll..gap)
        .find_map(|line| v.scrollback.text_point(line, 0, false))
        .expect("visible starting text");

    let head = v
        .transcript_hit(
            Position::new(area.right(), area.bottom()),
            &v.transcript_slots(v.scroll, area.height as usize),
            &TextSelectionState {
                anchor: Some(TextHit {
                    point: anchor,
                    edge: Edge::Cell,
                }),
                ..Default::default()
            },
        )
        .expect("drag endpoint")
        .point;
    let copied = v
        .scrollback
        .selected_text(TextSelection { anchor, head })
        .expect("selected text");

    assert_eq!(head.line, gap - 1, "drag stops at the last visible text");
    assert!(copied.contains("visible-selection-header"), "{copied:?}");
    assert!(!copied.contains("offscreen-assistant"), "{copied:?}");
}

#[test]
fn mouse_drag_on_top_gap_stays_inside_transcript_viewport() {
    let mut v = TuiView::headless_for_test(80, 24);
    fill_users(&mut v, 40);
    finish_view_tool(&mut v, "select", "read_file", "offscreen-selection-header");
    v.apply_event(&SessionEvent::TextDelta {
        text: "visible-assistant".into(),
    });
    fill_users(&mut v, 40);
    v.draw().expect("initial draw");
    let tool = tool_id(&v, "select");
    v.focus = Focus::Scrollback;
    v.selection = Some(InteractionTarget::Member(tool));
    v.follow = false;
    v.new_output = true;
    v.draw().expect("pinned draw");
    let header = v
        .scrollback
        .target_span(InteractionTarget::Member(tool))
        .expect("tool header")
        .0;
    let gap = (header..v.scrollback.total_lines().saturating_sub(1))
        .find(|line| v.scrollback.text_point(*line, 0, false).is_none())
        .expect("separator before the assistant");
    let page = v.page.max(1) as usize;
    v.scroll = scroll_to_uncover(gap, page, &v.sticky_prompts());
    v.anchor = v.scrollback.anchor_at(v.scroll);
    v.draw().expect("separator at top draw");
    let area = v.geometry.transcript_area;
    let content_start = v
        .transcript_slots(v.scroll, area.height as usize)
        .into_iter()
        .find_map(|slot| match slot {
            ViewportSlot::Content(index) => Some(index),
            ViewportSlot::Header(_) | ViewportSlot::Gap => None,
        })
        .expect("content row");
    assert_eq!(content_start, gap, "the separator is the first content row");
    assert!(v.scrollback.text_point(content_start, 0, false).is_none());
    let anchor = (v.scroll..v.scroll + area.height as usize)
        .rev()
        .find_map(|line| v.scrollback.text_point(line, usize::MAX, false))
        .expect("visible starting text");

    let head = v
        .transcript_hit(
            Position::new(area.x, area.y.saturating_sub(1)),
            &v.transcript_slots(v.scroll, area.height as usize),
            &TextSelectionState {
                anchor: Some(TextHit {
                    point: anchor,
                    edge: Edge::Cell,
                }),
                ..Default::default()
            },
        )
        .expect("drag endpoint")
        .point;
    let copied = v
        .scrollback
        .selected_text(TextSelection { anchor, head })
        .expect("selected text");

    assert_eq!(head.line, gap + 1, "drag stops at the first visible text");
    assert!(copied.contains("visible-assistant"), "{copied:?}");
    assert!(!copied.contains("offscreen-selection-header"), "{copied:?}");
}

#[tokio::test]
async fn transcript_reflow_cancels_an_in_progress_mouse_selection() {
    let clipboard = MemoryClipboard::new();
    let mut v = TuiView::headless_for_test(40, 16);
    v.set_clipboard(Arc::clone(&clipboard) as Arc<dyn Clipboard>);
    // Closing a Markdown span re-renders the selected text itself.
    v.apply_event(&SessionEvent::TextDelta {
        text: "**select this text".into(),
    });
    v.draw().expect("initial draw");

    let row = find_row(&v, "select this text").expect("user row");
    assert!(v
        .handle_crossterm(mouse_down(content_x(&v).saturating_add(2), row))
        .is_none());
    assert!(v.handle_crossterm(mouse_drag(5, row)).is_none());
    assert!(v.text_selection.is_some());

    v.apply_event(&SessionEvent::TextDelta { text: "**".into() });
    assert!(v.handle_crossterm(mouse_up(5, row)).is_none());
    tokio::task::yield_now().await;

    assert!(v.text_selection.is_none());
    assert!(clipboard.texts().is_empty());
}

#[tokio::test]
async fn replace_items_clears_selection_hits_and_anchor_late_copy_only_toasts() {
    let (clipboard, _) = SlowClipboard::new(Duration::from_millis(80));
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_clipboard(clipboard);
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "old".into(),
        name: "bash".into(),
        summary: "build".into(),
        display: None,
    });
    v.apply_event(&SessionEvent::ToolOutputDelta {
        call_id: "old".into(),
        name: "bash".into(),
        text: "old-tool-output\n".into(),
    });
    let _ = v.draw();
    v.handle_crossterm(key_code(KeyCode::Tab));
    let old_id = v.selection.expect("old Tool selected");
    assert!(
        v.geometry.header_hits.iter().any(|(id, _)| *id == old_id)
            || v.geometry.body_hits.iter().any(|(id, _)| *id == old_id),
        "selected Tool must have a hit rect before replace"
    );
    v.handle_crossterm(key_code(KeyCode::PageUp));
    assert!(!v.follow);
    assert!(v.anchor.is_some(), "leaving follow must keep an anchor");
    assert_eq!(v.selection, Some(old_id));
    v.spawn_copy(CopyKind::Selection, "old-tool-output".into());
    assert!(v.copy_in_flight > 0);

    v.replace_items(&[ConversationItem::user("after-replace")]);
    assert!(v.selection.is_none(), "replace_items must clear selection");
    assert!(
        v.anchor.is_none(),
        "replace_items must clear the scroll anchor"
    );
    assert!(
        v.geometry.header_hits.is_empty() && v.geometry.body_hits.is_empty(),
        "replace_items must clear stale hit rects"
    );
    assert!(
        v.copy_in_flight > 0,
        "copy must stay in flight across replace"
    );

    tick_until_toast(&mut v, "Copied selection").await;
    assert!(
        v.selection.is_none(),
        "late copy must not restore selection"
    );
    assert!(v.anchor.is_none());
    assert!(
        v.geometry.header_hits.iter().all(|(id, _)| *id != old_id)
            && v.geometry.body_hits.iter().all(|(id, _)| *id != old_id),
        "late copy must not restore old hit rects"
    );
    assert!(!transcript_blob(&v).contains("Copied selection"));
    assert!(buffer_has(&v, "after-replace"));
    assert!(v.text_selection.is_none());

    finish_view_tool(&mut v, "n1", "read_file", "a.rs");
    finish_view_tool(&mut v, "n2", "read_file", "b.rs");
    let _ = v.draw();
    let new_first = v
        .transcript
        .entries()
        .iter()
        .find_map(|entry| match entry {
            TranscriptEntry::Tool { id, name, .. } if name == "read_file" => Some(*id),
            _ => None,
        })
        .expect("replacement reads");
    assert!(
        !v.activity_state.expanded(old_id.entry_id()),
        "old group state must not leak across sessions"
    );
    assert!(
        !v.activity_state.expanded(new_first),
        "replacement group must start collapsed"
    );
    v.selection = Some(old_id);
    v.sync_scrollback();
    assert_ne!(
        v.selection,
        Some(old_id),
        "same numeric id must not restore the previous session target"
    );
}

#[test]
fn mcp_expand_then_update_keeps_fold_and_focus() {
    let mut v = TuiView::headless_for_test(80, 24);
    apply_mcp(
        &mut v,
        "c1",
        "MCP · docs / search · running",
        mcp_display("", false, false),
        None,
    );
    let id = tool_id(&v, "c1");
    v.transcript.set_collapsed(id, false);
    v.focus = Focus::Scrollback;
    v.selection = Some(InteractionTarget::Member(id));
    v.sync_scrollback();
    let scroll = v.scroll;
    apply_mcp(
        &mut v,
        "c1",
        "MCP · docs / search · succeeded",
        mcp_display(r#"{"hits":[{"title":"中文"}]} "#, false, false),
        Some((InvocationOutcome::Succeeded, r#"{"hits":1}"#)),
    );
    match &v.transcript.entries()[0] {
        TranscriptEntry::Tool {
            id: card_id,
            collapsed: false,
            summary,
            display: Some(tools::ToolDisplayData::Mcp(mcp)),
            ..
        } => {
            assert_eq!(*card_id, id);
            assert_eq!(summary, "MCP · docs / search · succeeded");
            assert!(mcp.result_preview.contains("hits"));
        }
        other => panic!("{other:?}"),
    }
    v.sync_scrollback();
    assert_eq!(v.selection, Some(InteractionTarget::Member(id)));
    assert_eq!(v.focus, Focus::Scrollback);
    assert_eq!(v.scroll, scroll);
    assert!(painted_has(&v, "中文"));
    assert!(painted_has(&v, tools::MCP_REWIND_NOTE));
}

#[test]
fn mcp_relayout_keeps_scroll_anchor_across_widths() {
    for width in [40_u16, 80, 120] {
        let mut v = TuiView::headless_for_test(width, 24);
        apply_mcp(
            &mut v,
            "c1",
            "MCP · docs / search · succeeded",
            mcp_display("{\"hits\":1}", true, false),
            Some((InvocationOutcome::Succeeded, "{\"hits\":1}")),
        );
        let id = tool_id(&v, "c1");
        v.transcript.set_collapsed(id, false);
        v.focus = Focus::Scrollback;
        v.selection = Some(InteractionTarget::Member(id));
        v.sync_scrollback();
        let _ = v.draw();
        assert_eq!(v.selection, Some(InteractionTarget::Member(id)));
        assert!(
            buffer_has(&v, "MCP") || painted_has(&v, "MCP"),
            "width {width} missing MCP header"
        );
    }
}

#[test]
fn skill_expand_then_update_keeps_fold_and_focus() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "c1".into(),
        name: "load_skill".into(),
        summary: "Skill review  loading".into(),
        display: Some(skill_display("")),
    });
    let id = tool_id(&v, "c1");
    v.transcript.set_collapsed(id, false);
    v.focus = Focus::Scrollback;
    v.selection = Some(InteractionTarget::Member(id));
    v.sync_scrollback();
    let scroll = v.scroll;
    v.apply_event(&SessionEvent::ToolFinished {
        call_id: "c1".into(),
        name: "load_skill".into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: String::new(),
        preview: "Check".into(),
        preview_truncated: false,
        display: Some(skill_display("Check the 中文 diff.")),
    });
    match &v.transcript.entries()[0] {
        TranscriptEntry::Tool {
            id: card_id,
            collapsed: false,
            summary,
            ..
        } => {
            assert_eq!(*card_id, id);
            assert_eq!(summary, "Skill review");
        }
        other => panic!("{other:?}"),
    }
    v.sync_scrollback();
    assert_eq!(v.selection, Some(InteractionTarget::Member(id)));
    assert_eq!(v.focus, Focus::Scrollback);
    assert_eq!(v.scroll, scroll);
    assert!(painted_has(&v, "中文"));
}

#[test]
fn skill_relayout_keeps_scroll_anchor_across_widths() {
    for width in [40_u16, 80, 120] {
        let mut v = TuiView::headless_for_test(width, 24);
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: "c1".into(),
            name: "load_skill".into(),
            summary: "Skill review".into(),
            display: Some(skill_display("preview")),
        });
        v.apply_event(&SessionEvent::ToolFinished {
            call_id: "c1".into(),
            name: "load_skill".into(),
            ok: true,
            outcome: InvocationOutcome::Succeeded,
            summary: String::new(),
            preview: "preview".into(),
            preview_truncated: false,
            display: Some(skill_display("preview")),
        });
        let id = tool_id(&v, "c1");
        v.transcript.set_collapsed(id, false);
        v.focus = Focus::Scrollback;
        v.selection = Some(InteractionTarget::Member(id));
        v.sync_scrollback();
        let _ = v.draw();
        assert_eq!(v.selection, Some(InteractionTarget::Member(id)));
        assert!(
            buffer_has(&v, "Skill") || painted_has(&v, "Skill"),
            "width {width} missing Skill header"
        );
    }
}

#[test]
fn user_skill_is_foldable_and_replace_items_clears_focus() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_skill_user("p1", "review", "/review src");
    v.apply_event(&SessionEvent::SkillInvocationUpdated {
        prompt_id: "p1".into(),
        phase: None,
        outcome: Some(InvocationOutcome::Succeeded),
        display: Some(protocol::SkillInvocationDisplay {
            version: 1,
            name: "review".into(),
            source: "project".into(),
            base_directory: "/repo".into(),
            original_input: "/review src".into(),
            args_preview: "src".into(),
            body_preview: "preview".into(),
            body_truncated: false,
        }),
        error: None,
    });
    let ids = v.transcript.interactive_ids();
    assert_eq!(ids.len(), 2);
    let skill_id = ids[1];
    v.focus = Focus::Scrollback;
    v.selection = Some(InteractionTarget::Member(skill_id));
    v.sync_scrollback();
    v.handle_crossterm(key_code(KeyCode::Right));
    match v.transcript.entry(skill_id) {
        Some(TranscriptEntry::Tool {
            collapsed: false, ..
        }) => {}
        other => panic!("{other:?}"),
    }
    v.replace_items(&[ConversationItem::User(protocol::UserItem {
        client_message: None,
        content: "body".into(),
        images: Vec::new(),
        prompt_index: Some(1),
        skill_invocation: Some(protocol::SkillInvocationDisplay {
            version: 1,
            name: "review".into(),
            source: "project".into(),
            base_directory: "/repo".into(),
            original_input: "/review src".into(),
            args_preview: "src".into(),
            body_preview: "preview".into(),
            body_truncated: false,
        }),
        created_at: None,
        interjection: false,
        user_authored_text: None,
    })]);
    assert!(v.selection.is_none(), "rewind/replace must clear focus");
    assert!(v.anchor.is_none());
    assert_eq!(v.transcript.entries().len(), 2);
    let user = crate::tui::render::render_entry(&v.transcript.entries()[0], 80).join("\n");
    let skill = crate::tui::render::render_entry(&v.transcript.entries()[1], 80).join("\n");
    assert!(user.contains("/review src"), "{user}");
    assert!(skill.contains("Skill"), "{skill}");
    assert!(skill.contains("review"), "{skill}");
    assert!(!skill.contains("已加载"), "{skill}");
    assert!(!user.contains("body"), "{user}");
}

#[test]
fn ux_fix_scrollback_accepts_unicode_and_digits() {
    for text in ["你好123", "123", "👩‍💻"] {
        let mut v = TuiView::headless_for_test(80, 24);
        v.echo_user("previous");
        v.draw().unwrap();
        v.handle_crossterm(key_code(KeyCode::Tab));
        for c in text.chars() {
            v.handle_crossterm(key(c));
        }
        assert_eq!(v.input.buffer(), text);
        assert_eq!(v.focus, Focus::Input);
    }
}
#[test]
fn todo_list_wheel_scrolls_past_the_fifth_task() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.apply_event(&SessionEvent::TodosUpdated {
        items: (0..7)
            .map(|idx| tools::TodoItem {
                id: idx.to_string(),
                content: format!("task {idx}"),
                status: tools::TodoStatus::Pending,
            })
            .collect(),
        prompt_text: String::new(),
        generation: 1,
    });
    v.draw().unwrap();
    assert!(buffer_has(&v, "task 0"));
    assert!(!buffer_has(&v, "task 5"));
    let area = v.geometry.todo_list_area;
    let y = find_row_in(&v, area, "task 0").unwrap();
    v.handle_crossterm(Event::Mouse(MouseEvent {
        kind: MouseEventKind::ScrollDown,
        column: area.x + 2,
        row: y,
        modifiers: KeyModifiers::NONE,
    }));
    v.draw().unwrap();
    assert!(!buffer_has(&v, "task 0"));
    assert!(buffer_has(&v, "task 5"));
    assert!(!buffer_has(&v, "task 6"));
}
