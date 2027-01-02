use super::*;

fn view_with(text: &str, width: u16) -> (TuiView, Arc<MemoryClipboard>) {
    let mut v = TuiView::headless_for_test(width, 24);
    let clipboard = MemoryClipboard::new();
    v.set_clipboard(clipboard.clone());
    v.replace_items(&[ConversationItem::assistant(text, vec![])]);
    v.draw().unwrap();
    (v, clipboard)
}

fn locate(v: &TuiView, text: &str) -> (u16, u16) {
    let y =
        find_visual_row(v, text).unwrap_or_else(|| panic!("missing {text}\n{}", v.test_backend()));
    let line = visual_buffer_row(v, y);
    (
        UnicodeWidthStr::width(&line[..line.find(text).unwrap()]) as u16,
        y,
    )
}

async fn drag_copy(
    v: &mut TuiView,
    clipboard: &MemoryClipboard,
    from: (u16, u16),
    to: (u16, u16),
    expected: &str,
) {
    let count = clipboard.texts().len();
    v.handle_crossterm(mouse_down(from.0, from.1));
    v.handle_crossterm(mouse_drag(to.0, to.1));
    v.draw().unwrap();
    v.handle_crossterm(mouse_up(to.0, to.1));
    wait_clipboard(v, clipboard, count + 1).await;
    assert_eq!(
        clipboard.texts().get(count).map(String::as_str),
        Some(expected),
        "{from:?} -> {to:?}"
    );
}

fn completed_diff_view() -> (TuiView, Arc<MemoryClipboard>) {
    let mut v = TuiView::headless_for_test(80, 24);
    let clipboard = MemoryClipboard::new();
    v.set_clipboard(clipboard.clone());
    let mut edit = crate::tui::render::retry_edit_display();
    edit.path = "路径/e\u{301}.rs".into();
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "retry".into(),
        name: "edit_file".into(),
        summary: edit.path.clone(),
        display: None,
    });
    v.apply_event(&SessionEvent::ToolFinished {
        call_id: "retry".into(),
        name: "edit_file".into(),
        summary: edit.path.clone(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        preview: format!("updated {}", edit.path),
        preview_truncated: false,
        display: Some(tools::ToolDisplayData::Edit(edit)),
    });
    v.draw().unwrap();
    (v, clipboard)
}

fn reversed_columns(v: &TuiView, row: u16) -> Vec<u16> {
    // TestBackend stores a wide glyph's style on its leading cell.
    let mut columns = Vec::new();
    let mut x = 0;
    while x < v.width {
        let cell = &v.test_backend().buffer()[(x, row)];
        let next = x + cell.symbol().width().max(1) as u16;
        if cell.modifier.contains(Modifier::REVERSED) {
            columns.extend(x..next);
        }
        x = next;
    }
    columns
}

#[tokio::test]
async fn diff_selection_blank_number_drag_has_no_highlight_or_copy() {
    let (mut v, clipboard) = completed_diff_view();
    let (x, y) = locate(&v, "19     -");
    v.handle_crossterm(mouse_down(x + 3, y));
    v.handle_crossterm(mouse_drag(x + 5, y));
    v.draw().unwrap();
    let drag = v.transcript_selection().expect("active drag");
    assert_eq!(v.scrollback.selected_text(drag), None);
    assert!(reversed_columns(&v, y).is_empty());
    v.handle_crossterm(mouse_up(x + 5, y));
    assert!(v.transcript_selection().is_none());
    assert!(clipboard.texts().is_empty());
}

#[tokio::test]
async fn diff_selection_header_uses_byte_omissions_after_unicode_path() {
    let (mut v, clipboard) = completed_diff_view();
    let (stats, y) = locate(&v, "+2/-1");
    let (start, _) = locate(&v, "Edit  路径");
    let end = start + "Edit  路径/e\u{301}.rs".width() as u16;
    v.handle_crossterm(mouse_down(stats, y));
    v.handle_crossterm(mouse_drag(stats + 4, y));
    v.draw().unwrap();
    assert!(v.transcript_selection().is_some());
    assert!(reversed_columns(&v, y).is_empty());
    v.handle_crossterm(mouse_drag(start, y));
    v.draw().unwrap();
    assert_eq!(reversed_columns(&v, y), (start..end).collect::<Vec<_>>());
    v.handle_crossterm(mouse_up(start, y));
    wait_clipboard(&mut v, &clipboard, 1).await;
    assert_eq!(clipboard.texts(), ["Edit  路径/e\u{301}.rs"]);

    let id = tool_id(&v, "retry");
    v.transcript.set_collapsed(id, true);
    v.draw().unwrap();
    let (stats, y) = locate(&v, "+2/-1");
    v.handle_crossterm(mouse_down(start, y));
    v.handle_crossterm(mouse_drag(stats + 4, y));
    v.draw().unwrap();
    assert_eq!(
        reversed_columns(&v, y),
        (start..end + 2).chain(stats..stats + 5).collect::<Vec<_>>()
    );
    v.handle_crossterm(mouse_up(stats + 4, y));
    wait_clipboard(&mut v, &clipboard, 2).await;
    assert_eq!(clipboard.texts()[1], "Edit  路径/e\u{301}.rs  +2/-1");
}

#[tokio::test]
async fn diff_selection_keeps_disjoint_ranges_across_rows_in_both_directions() {
    for reverse in [false, true] {
        let (mut v, clipboard) = completed_diff_view();
        let (x, y) = locate(&v, "19     -");
        let (last, next) = locate(&v, "500");
        let (old_end, _) = locate(&v, "400");
        let (new_number, _) = locate(&v, "19 +");
        let mut from = (x, y);
        let mut to = (last + 2, next);
        if reverse {
            std::mem::swap(&mut from, &mut to);
        }
        drag_copy(
            &mut v,
            &clipboard,
            from,
            to,
            "19 -     c >= 400\n19 +     c >= 500",
        )
        .await;
        assert_eq!(
            reversed_columns(&v, y),
            (x..x + 2).chain(x + 6..old_end + 3).collect::<Vec<_>>()
        );
        assert_eq!(
            reversed_columns(&v, next),
            (new_number..last + 3).collect::<Vec<_>>()
        );
    }
}

#[tokio::test]
async fn diff_selection_double_click_on_omitted_space_does_not_copy_neighbor() {
    let (mut v, clipboard) = completed_diff_view();
    let (x, y) = locate(&v, "19     -");
    let t = Instant::now();
    click_at(&mut v, x + 3, y, t);
    click_at(&mut v, x + 3, y, t + Duration::from_millis(60));
    assert!(v.transcript_selection().is_none());
    v.draw().unwrap();
    assert!(reversed_columns(&v, y).is_empty());
    assert!(clipboard.texts().is_empty());
    click_at(&mut v, x, y, t + Duration::from_secs(1));
    click_at(&mut v, x, y, t + Duration::from_millis(1060));
    wait_clipboard(&mut v, &clipboard, 1).await;
    assert_eq!(clipboard.texts(), ["19"]);
}

#[tokio::test]
async fn copying_wrapped_edit_paths_preserves_spaces_and_directory_separators() {
    for n in [46, 47] {
        let mut v = TuiView::headless_for_test(55, 32);
        let clipboard = MemoryClipboard::new();
        v.set_clipboard(clipboard.clone());
        let path = format!("docs/reports/{}  Z", "x".repeat(n));
        v.set_permission_preview("edit_file", &edit_permission_preview(&path));
        v.draw().unwrap();
        let layout = v.geometry.card_layout.as_ref().unwrap();
        let body = layout.body;
        let y = (body.y..body.bottom())
            .find(|&row| visual_buffer_row(&v, row).contains("docs/reports/"))
            .unwrap();
        let x = (body.x..body.right())
            .find(|&x| v.test_backend().buffer()[(x, y)].symbol() == "d")
            .unwrap();
        let end = (body.x + n as u16 + 2 - body.width, y + 2);
        assert_eq!(v.test_backend().buffer()[end].symbol(), "Z");
        assert!(card_has(&v, "␠"));
        v.handle_crossterm(mouse_down(x, y));
        v.handle_crossterm(mouse_drag(end.0, end.1));
        v.draw().unwrap();
        assert_eq!(v.handle_crossterm(mouse_up(end.0, end.1)), None);
        assert!(clipboard.texts().is_empty());
        assert_eq!(
            v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            None
        );
        wait_clipboard(&mut v, &clipboard, 1).await;
        assert_eq!(clipboard.texts(), [path]);
        assert!(v.permission.is_some());
    }
}

#[tokio::test]
async fn edit_review_drag_highlights_and_copies_the_painted_line() {
    for (scroll_up, text) in [
        (false, "added_line_22"),
        (false, "added_line_24"),
        (true, "added_line_20"),
    ] {
        // Each copy notification takes a row from the next preview.
        let mut v = super::baselines::long_edit_review();
        let clipboard = MemoryClipboard::new();
        v.set_clipboard(clipboard.clone());
        if scroll_up {
            v.handle_crossterm(key_code(KeyCode::Up));
            v.draw().unwrap();
            assert!(!v.follow);
        }
        let (x, y) = locate(&v, text);
        let end = x + text.width() as u16 - 1;
        v.handle_crossterm(mouse_down(x, y));
        v.handle_crossterm(mouse_drag(end, y));
        v.draw().unwrap();
        let selection = v.transcript_selection().expect("selected preview text");
        assert_eq!(v.scrollback.selected_text(selection).as_deref(), Some(text));
        for column in x..=end {
            assert!(v.test_backend().buffer()[(column, y)]
                .modifier
                .contains(Modifier::REVERSED));
        }
        v.handle_crossterm(mouse_up(end, y));
        wait_clipboard(&mut v, &clipboard, 1).await;
        assert_eq!(clipboard.texts(), [text]);
    }
}

#[tokio::test]
async fn margins_are_boundaries_when_crossing_lines() {
    let (mut v, c) = view_with("```bash\ngit stash list\ngit status\n```", 80);
    let (x, y) = locate(&v, "git stash list");
    for (from, to, expected) in [
        ((x + 14, y), (x + 14, y + 1), "git status"),
        ((x + 14, y + 1), (x + 14, y), "git status"),
        ((x - 1, y + 1), (x, y), "git stash list"),
        ((x, y), (x - 1, y + 1), "git stash list"),
        ((x - 1, y), (x - 1, y + 1), "git stash list"),
        ((x, y), (x - 1, y), "g"),
        ((x + 13, y), (x + 14, y), "t"),
    ] {
        drag_copy(&mut v, &c, from, to, expected).await;
    }
}

#[tokio::test]
async fn single_cell_selection_is_symmetric() {
    let (mut v, c) = view_with("```\nA\n界\n```", 80);
    let (x, y) = locate(&v, "A");
    drag_copy(&mut v, &c, (x, y), (x + 5, y), "A").await;
    drag_copy(&mut v, &c, (x, y), (x - 1, y), "A").await;
    drag_copy(&mut v, &c, (x, y + 1), (x - 1, y + 1), "界").await;
}

#[tokio::test]
async fn streaming_preserves_unchanged_rows_and_code_in_the_same_reply() {
    let mut v = TuiView::headless_for_test(80, 24);
    let c = MemoryClipboard::new();
    v.set_clipboard(c.clone());
    v.echo_user("keep this");
    v.apply_event(&SessionEvent::TextDelta {
        text: "```bash\ngit stash list\n```\n\nanswer".into(),
    });
    v.draw().unwrap();
    for (i, needle) in ["keep", "git stash list", "answer"].into_iter().enumerate() {
        let (x, y) = locate(&v, needle);
        let end = x + needle.len() as u16 - 1;
        v.handle_crossterm(mouse_down(x, y));
        v.handle_crossterm(mouse_drag(end, y));
        v.apply_event(&SessionEvent::TextDelta { text: "!".into() });
        v.draw().unwrap();
        assert!(
            v.test_backend().buffer()[(x, y)]
                .modifier
                .contains(Modifier::REVERSED),
            "{needle}"
        );
        v.handle_crossterm(mouse_up(end, y));
        wait_clipboard(&mut v, &c, i + 1).await;
        assert_eq!(c.texts()[i], needle);
    }
}

#[tokio::test]
async fn pinned_prompt_copies_without_hidden_reply_rows() {
    let mut v = TuiView::headless_for_test(80, 24);
    let c = MemoryClipboard::new();
    v.set_clipboard(c.clone());
    v.echo_user("why-is-the-sky-blue");
    v.apply_event(&SessionEvent::TextDelta {
        text: "reply\n".repeat(60),
    });
    v.draw().unwrap();
    let (x, y) = locate(&v, "why-is");
    assert_eq!(y, v.geometry.transcript_area.y);
    drag_copy(&mut v, &c, (x, y), (x + 5, y), "why-is").await;
    assert!(v.test_backend().buffer()[(x, y)]
        .modifier
        .contains(Modifier::REVERSED));
    drag_copy(&mut v, &c, (x, y), (x + 6, y + 4), "why-is-the-sky-blue").await;
}

#[tokio::test]
async fn permission_gap_stops_before_actions_and_single_character_is_copyable() {
    let mut v = TuiView::headless_for_test(80, 24);
    let c = MemoryClipboard::new();
    v.set_clipboard(c.clone());
    let mut card =
        super::baselines::approval_layout::command_card("echo alpha", Some("echo alpha"));
    card.summary = "echo alpha".into();
    v.set_permission_card(Some(&card));
    v.draw().unwrap();
    for (i, (from, to, dy, expected)) in [(0, 6, 1, "echo alpha"), (12, 9, 0, "a")]
        .into_iter()
        .enumerate()
    {
        let body = v.geometry.card_layout.as_ref().unwrap().body;
        assert_eq!(body.bottom(), body.y + 1);
        assert_eq!(
            body.bottom() + 1,
            v.geometry.card_layout.as_ref().unwrap().footer.y
        );
        let y = body.y;
        let x = body.x + 2;
        assert_eq!(cell_symbol(&v, x, y), "e");
        v.handle_crossterm(mouse_down(x + from, y));
        v.handle_crossterm(mouse_drag(x + to, y + dy));
        assert!(v.handle_crossterm(mouse_up(x + to, y + dy)).is_none());
        assert!(
            v.permission_text_selection
                .as_ref()
                .is_some_and(|s| s.selection.is_some()),
            "drag {i}: {}",
            v.test_backend()
        );
        assert_eq!(c.texts().len(), i);
        assert!(v
            .handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL))
            .is_none());
        wait_clipboard(&mut v, &c, i + 1).await;
        assert_eq!(c.texts().get(i).map(String::as_str), Some(expected));
    }
}

#[tokio::test]
async fn composer_drag_includes_end_grapheme_and_clamps_at_wrap_and_border() {
    let (mut v, c) = view_with("sample", 80);
    v.set_input("git stash list");
    v.draw().unwrap();
    let (x, y) = locate(&v, "git stash list");
    drag_copy(&mut v, &c, (x, y), (x + 13, y), "git stash list").await;
    drag_copy(&mut v, &c, (x + 13, y), (x, y), "git stash list").await;
    drag_copy(&mut v, &c, (x, y), (79, y), "git stash list").await;
    v.set_input("go中👩‍💻!");
    v.draw().unwrap();
    drag_copy(&mut v, &c, (x, y), (x + 4, y), "go中👩‍💻").await;
    let (mut v, c) = view_with("sample", 20);
    v.set_input("ABCDEFGHIJKLMNOPQ");
    v.draw().unwrap();
    let (x, y) = locate(&v, "ABCDEFGHIJKLMN");
    drag_copy(&mut v, &c, (x, y), (x + 14, y), "ABCDEFGHIJKLMN").await;
    assert_eq!(v.input_text(), "ABCDEFGHIJKLMNOPQ");
}

fn click_at(v: &mut TuiView, x: u16, y: u16, time: Instant) {
    v.handle_crossterm_at(mouse_down(x, y), time);
    v.handle_crossterm_at(mouse_up(x, y), time);
}

#[tokio::test]
async fn unchanged_release_does_not_copy_new_streamed_suffix() {
    let mut v = TuiView::headless_for_test(80, 24);
    let c = MemoryClipboard::new();
    v.set_clipboard(c.clone());
    v.apply_event(&SessionEvent::TextDelta {
        text: "echo alpha".into(),
    });
    v.draw().unwrap();
    let (x, y) = locate(&v, "echo alpha");
    v.handle_crossterm(mouse_down(x, y));
    v.handle_crossterm(mouse_drag(x + 20, y));
    v.apply_event(&SessionEvent::TextDelta {
        text: " beta".into(),
    });
    v.draw().unwrap();
    assert!(!v.test_backend().buffer()[(x + 12, y)]
        .modifier
        .contains(Modifier::REVERSED));
    v.handle_crossterm(mouse_up(x + 20, y));
    wait_clipboard(&mut v, &c, 1).await;
    assert_eq!(c.texts(), ["echo alpha"]);
}

#[tokio::test]
async fn multi_click_in_composer_and_permission_body_preserves_actions() {
    let (mut v, c) = view_with("sample", 80);
    v.set_input("first\ngit stash list");
    v.draw().unwrap();
    let (x, y) = locate(&v, "stash");
    let t = Instant::now();
    for i in 0..3 {
        click_at(&mut v, x, y, t + Duration::from_millis(i * 50));
    }
    wait_clipboard(&mut v, &c, 2).await;
    assert_eq!(c.texts(), ["stash", "git stash list"]);
    assert_eq!(v.input_text(), "first\ngit stash list");

    let mut v = TuiView::headless_for_test(80, 24);
    v.set_clipboard(c.clone());
    v.set_permission_ask(Some(("bash", "echo alpha")));
    v.draw().unwrap();
    let body = v.geometry.card_layout.as_ref().unwrap().body;
    for i in 0..2 {
        click_at(
            &mut v,
            body.x + 7,
            body.y,
            t + Duration::from_millis(i * 50),
        );
    }
    assert_eq!(v.copy_in_flight, 0);
    assert!(v
        .permission_text_selection
        .as_ref()
        .is_some_and(|s| s.selection.is_some()));
    assert!(v
        .handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL))
        .is_none());
    wait_clipboard(&mut v, &c, 3).await;
    assert_eq!(c.texts()[2], "alpha");
    assert!(v.permission.is_some());
}

#[tokio::test]
async fn multi_click_copies_word_then_wrapped_logical_line() {
    let command = "git stash list --format=long-long-long-long-long-long-long";
    let (mut v, c) = view_with(&format!("```bash\n{command}\nsecond\n```"), 32);
    let (x, y) = locate(&v, "stash");
    let t = Instant::now();
    click_at(&mut v, x, y, t);
    assert!(v.transcript_selection().is_none());
    click_at(&mut v, x, y, t + Duration::from_millis(100));
    wait_clipboard(&mut v, &c, 1).await;
    assert_eq!(c.texts(), ["stash"]);
    click_at(&mut v, x, y, t + Duration::from_millis(200));
    wait_clipboard(&mut v, &c, 2).await;
    assert_eq!(c.texts(), ["stash", command]);
    click_at(&mut v, x, y, t + Duration::from_secs(1));
    assert!(v.transcript_selection().is_none());
}

#[tokio::test]
async fn losing_focus_or_mouse_capture_stops_drag_scrolling() {
    for event in [Event::FocusLost, mouse_move(5, 1)] {
        let (mut v, c) = view_with(&"row\n".repeat(60), 80);
        let top = v.geometry.transcript_area.y;
        let before = v.scroll;
        v.handle_crossterm(mouse_down(3, top + 4));
        v.handle_crossterm(mouse_drag(3, top));
        v.handle_crossterm(event);
        v.tick(Instant::now() + Duration::from_millis(180));
        assert_eq!(v.scroll, before);
        v.handle_crossterm(mouse_up(3, top));
        assert!(c.texts().is_empty());
        assert_eq!(v.copy_in_flight, 0);
    }
}

#[tokio::test]
async fn triple_click_keeps_the_line_when_word_copy_is_slow() {
    struct DelayedWord(Arc<MemoryClipboard>);
    #[async_trait::async_trait]
    impl Clipboard for DelayedWord {
        async fn set_text(&self, text: String) -> Result<(), ClipboardError> {
            if text == "stash" {
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
            self.0.set_text(text).await
        }
    }
    let (mut v, c) = view_with("git stash list", 80);
    v.set_clipboard(Arc::new(DelayedWord(c.clone())));
    let (x, y) = locate(&v, "stash");
    let t = Instant::now();
    for i in 0..3 {
        click_at(&mut v, x, y, t + Duration::from_millis(50 * i));
    }
    wait_clipboard(&mut v, &c, 2).await;
    assert_eq!(c.texts().last().map(String::as_str), Some("git stash list"));
}

#[tokio::test]
async fn entering_text_from_a_blank_row_can_copy_a_single_cell() {
    let (mut v, c) = view_with("```bash\ngit stash list\n```", 80);
    let (x, y) = locate(&v, "git stash");
    drag_copy(&mut v, &c, (x, y - 1), (x, y), "g").await;
}

#[tokio::test]
async fn composer_can_select_one_wide_grapheme() {
    let (mut v, c) = view_with("sample", 80);
    v.set_input("go界!");
    v.draw().unwrap();
    let (x, y) = locate(&v, "界");
    drag_copy(&mut v, &c, (x, y), (x + 1, y), "界").await;
}

#[tokio::test]
async fn drag_scroll_ticks_while_held_and_stops_on_release_or_resize() {
    let content = (0..80)
        .map(|i| format!("line-{i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    let (mut v, c) = view_with(&content, 80);
    let (x, y) = locate(&v, "line-79");
    let old = v.scroll;
    let top = v.geometry.transcript_area.y;
    v.handle_crossterm(mouse_down(x + 6, y));
    v.handle_crossterm(mouse_drag(x, top));
    let t = Instant::now();
    for i in 1..=5 {
        v.tick(t + Duration::from_millis(100 * i));
    }
    assert!(v.scroll < old);
    let end = v.scroll;
    v.handle_crossterm(mouse_up(x, top));
    wait_clipboard(&mut v, &c, 1).await;
    assert!(c.texts()[0].contains("line-79"));
    assert!(c.texts()[0].starts_with(&format!("line-{end:02}")));
    v.tick(t + Duration::from_secs(2));
    assert_eq!(v.scroll, end);
    v.handle_crossterm(mouse_down(x, top + 1));
    v.handle_crossterm(mouse_drag(x, v.geometry.transcript_area.bottom() - 1));
    v.tick(t + Duration::from_secs(3));
    assert!(v.scroll > end);
    v.handle_crossterm(Event::Resize(70, 22));
    v.draw().unwrap();
    let end = v.scroll;
    v.tick(t + Duration::from_secs(4));
    assert_eq!(v.scroll, end);
    assert!(v.text_selection.is_none());
}

#[tokio::test]
async fn multi_click_succeeds_during_streaming_deltas_on_unchanged_rows() {
    let mut v = TuiView::headless_for_test(80, 24);
    let c = MemoryClipboard::new();
    v.set_clipboard(c.clone());
    v.echo_user("alpha beta gamma");
    v.apply_event(&SessionEvent::TextDelta {
        text: "first".into(),
    });
    v.draw().unwrap();
    let (x, y) = locate(&v, "beta");
    let t = Instant::now();
    click_at(&mut v, x, y, t);
    v.apply_event(&SessionEvent::TextDelta {
        text: " second".into(),
    });
    v.draw().unwrap();
    click_at(&mut v, x, y, t + Duration::from_millis(60));
    wait_clipboard(&mut v, &c, 1).await;
    assert_eq!(c.texts(), ["beta"]);
    v.apply_event(&SessionEvent::TextDelta {
        text: " third".into(),
    });
    v.draw().unwrap();
    click_at(&mut v, x, y, t + Duration::from_millis(120));
    wait_clipboard(&mut v, &c, 2).await;
    assert_eq!(c.texts(), ["beta", "alpha beta gamma"]);
}

#[test]
fn streaming_append_invalidates_after_edge_anchor_on_extended_line() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.apply_event(&SessionEvent::TextDelta {
        text: "echo".into(),
    });
    v.draw().unwrap();
    let (x, y) = locate(&v, "echo");
    v.handle_crossterm(mouse_down(x + 10, y));
    assert!(v
        .text_selection
        .as_ref()
        .is_some_and(|s| s.anchor.is_some_and(|a| a.edge == Edge::After)));
    v.apply_event(&SessionEvent::TextDelta {
        text: " alpha".into(),
    });
    v.draw().unwrap();
    assert!(v.text_selection.is_none());
}

#[tokio::test]
async fn drag_scroll_respects_sticky_header_height_and_allows_right_outer_margin() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_user("sticky-prompt");
    let content = (0..30)
        .map(|i| format!("line-{i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    v.apply_event(&SessionEvent::TextDelta { text: content });
    v.draw().unwrap();

    // Dragging in the right outer margin (no rail open) still triggers drag scroll.
    let (x, y) = locate(&v, "line-29");
    let right_margin = v.geometry.transcript_area.right();
    assert!(right_margin < v.width);
    let top = v.geometry.transcript_area.y;
    let before = v.scroll;
    v.handle_crossterm(mouse_down(x, y));
    v.handle_crossterm(mouse_drag(right_margin, top));
    v.tick(Instant::now() + Duration::from_millis(120));
    assert!(v.scroll < before);
    v.handle_crossterm(mouse_up(right_margin, top));

    // When sticky header leaves no room between top and bottom triggers, dragging
    // to the bottom row must not scroll upward.
    for h in 6..=16 {
        v.test_backend_mut().resize(80, h);
        v.handle_crossterm(Event::Resize(80, h));
        v.draw().unwrap();
        if v.geometry.transcript_area.height == 3 {
            break;
        }
    }
    assert_eq!(v.geometry.transcript_area.height, 3);
    v.scroll_by(-1);
    v.draw().unwrap();
    let area = v.geometry.transcript_area;
    assert_eq!(
        v.sticky_header_rows_at(v.scroll, usize::from(area.height)),
        2
    );
    let stuck = v.scroll;
    v.handle_crossterm(mouse_down(x, area.y));
    v.handle_crossterm(mouse_drag(x, area.bottom() - 1));
    v.tick(Instant::now() + Duration::from_millis(500));
    assert_eq!(v.scroll, stuck);
}

#[test]
fn focus_events_preserve_queue_interrupt_and_clear_only_held_drags() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    focus_queue(&mut v);
    v.draw().unwrap();
    v.handle_crossterm(key('x'));
    v.draw().unwrap();
    assert!(v.queue_interrupt_valid());
    assert!(v.handle_crossterm(Event::FocusLost).is_none());
    assert!(v.handle_crossterm(Event::FocusGained).is_none());
    assert!(v.queue_interrupt_valid());
    assert_eq!(
        v.handle_crossterm(key('y')),
        Some(InputEvent::QueueSendNow {
            prompt_id: "b".into(),
            running_id: "running".into(),
        })
    );

    let (mut v, _) = view_with("sample", 80);
    v.set_input("hello world");
    v.draw().unwrap();
    let (ix, iy) = locate(&v, "hello");
    v.handle_crossterm(mouse_down(ix, iy));
    v.handle_crossterm(mouse_drag(ix + 4, iy));
    assert!(v.input_drag.is_some());
    assert!(v.handle_crossterm(Event::FocusLost).is_none());
    assert!(v.input_drag.is_none());

    v.set_permission_ask(Some(("bash", "echo alpha beta")));
    v.draw().unwrap();
    let body = v.geometry.card_layout.as_ref().unwrap().body;
    v.handle_crossterm(mouse_down(body.x + 2, body.y));
    v.handle_crossterm(mouse_drag(body.x + 6, body.y));
    assert!(v
        .permission_text_selection
        .as_ref()
        .is_some_and(|s| s.held && s.selection.is_some()));
    assert!(v.handle_crossterm(Event::FocusLost).is_none());
    assert!(v.permission_text_selection.is_none());

    v.handle_crossterm(mouse_down(body.x + 2, body.y));
    v.handle_crossterm(mouse_drag(body.x + 6, body.y));
    v.handle_crossterm(mouse_up(body.x + 6, body.y));
    assert!(v.handle_crossterm(Event::FocusLost).is_none());
    assert!(v
        .permission_text_selection
        .as_ref()
        .is_some_and(|s| !s.held && s.selection.is_some()));
}

#[tokio::test]
async fn composer_margin_drag_across_lines_skips_newlines_and_empty_boundary_never_copies() {
    let (mut v, c) = view_with("sample", 80);
    v.set_input("abc\ndef");
    v.draw().unwrap();
    let (ax, ay) = locate(&v, "abc");
    let (dx, dy) = locate(&v, "def");

    drag_copy(&mut v, &c, (ax + 10, ay), (dx + 1, dy), "de").await;
    drag_copy(&mut v, &c, (dx - 1, dy), (ax, ay), "abc").await;

    let copies = c.texts().len();
    v.handle_crossterm(mouse_down(ax + 10, ay));
    v.handle_crossterm(mouse_drag(dx - 1, dy));
    v.draw().unwrap();
    for x in 0..v.width {
        for y in [ay, dy] {
            assert!(
                !v.test_backend().buffer()[(x, y)]
                    .modifier
                    .contains(Modifier::REVERSED),
                "unexpected highlight at ({x}, {y})"
            );
        }
    }
    v.handle_crossterm(mouse_up(dx - 1, dy));
    tokio::task::yield_now().await;
    assert_eq!(c.texts().len(), copies);
}

#[tokio::test]
async fn dragging_back_to_cell_anchor_after_drag_scroll_clears_selection() {
    let content = (0..80)
        .map(|i| format!("line-{i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    let (mut v, c) = view_with(&content, 80);
    let (x, y) = locate(&v, "line-79");
    let top = v.geometry.transcript_area.y;
    v.handle_crossterm(mouse_down(x + 5, y));
    v.handle_crossterm(mouse_drag(x, top));
    v.tick(Instant::now() + Duration::from_millis(120));
    v.draw().unwrap();
    let (new_x, new_y) = locate(&v, "line-79");
    assert_ne!(new_y, y);
    v.handle_crossterm(mouse_drag(new_x + 5, new_y));
    assert!(v.transcript_selection().is_none());
    v.handle_crossterm(mouse_up(new_x + 5, new_y));
    tokio::task::yield_now().await;
    assert!(c.texts().is_empty());
}

#[tokio::test]
async fn permission_drag_above_top_and_from_blank_row_to_single_cell() {
    let mut v = TuiView::headless_for_test(80, 24);
    let c = MemoryClipboard::new();
    v.set_clipboard(c.clone());
    v.set_permission_ask(Some(("bash", "echo alpha")));
    v.draw().unwrap();
    let card = v.geometry.card_layout.clone().unwrap();
    let body = card.body;
    let x = body.x + 2;
    assert_eq!(cell_symbol(&v, x, body.y), "e");

    // Dragging above the top of the card reaches the start of the first line,
    // regardless of horizontal pointer position.
    v.handle_crossterm(mouse_down(x + 3, body.y));
    v.handle_crossterm(mouse_drag(x + 15, card.outer.y.saturating_sub(1)));
    v.handle_crossterm(mouse_up(x + 15, card.outer.y.saturating_sub(1)));
    assert!(v
        .handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL))
        .is_none());
    wait_clipboard(&mut v, &c, 1).await;
    let texts = c.texts();
    let first_line = texts[0].lines().next().unwrap_or("");
    assert!(!first_line.is_empty());
    assert!(texts[0].ends_with("echo"));

    // Starting on a blank row in the card and entering one text cell selects 1 char.
    let body = v.geometry.card_layout.as_ref().unwrap().body;
    let x = body.x + 2;
    assert_eq!(cell_symbol(&v, x, body.y), "e");
    let (area, lines) = crate::tui::overlays::permission::selectable_lines(&v).unwrap();
    let blank_y = lines
        .iter()
        .position(|line| line.as_ref().is_none_or(|l| l.text.is_empty()))
        .map(|row| area.y + row as u16)
        .expect("blank row in permission card");
    v.handle_crossterm(mouse_down(x, blank_y));
    v.handle_crossterm(mouse_drag(x, body.y));
    v.handle_crossterm(mouse_up(x, body.y));
    assert!(v
        .handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL))
        .is_none());
    wait_clipboard(&mut v, &c, 2).await;
    assert_eq!(c.texts()[1], "e");
}

#[tokio::test]
async fn cancel_pointer_capture_clears_input_click_range() {
    let (mut v, _) = view_with("sample", 80);
    v.set_input("hello world");
    v.draw().unwrap();
    let (x, y) = locate(&v, "world");
    let t = Instant::now();
    click_at(&mut v, x, y, t);
    click_at(&mut v, x, y, t + Duration::from_millis(50));
    assert!(v.input_click_range.is_some());
    v.cancel_pointer_capture();
    assert!(v.input_click_range.is_none());
}

#[tokio::test]
async fn approval8c_copy_wraps_without_decorations() {
    for cmd in [
        r#"printf  '%s' "alpha  beta" 'keep …' --tag "chapter 8" --path "src/a b/file.rs""#,
        "echo '同名 e\u{301} …'\nprintf '同名 e\u{301} …'  --target '目录/文件.rs'",
    ] {
        for reverse in [false, true] {
            let mut v = TuiView::headless_for_test(55, 32);
            let clipboard = MemoryClipboard::new();
            v.set_clipboard(clipboard.clone());
            v.set_permission_card(Some(&super::baselines::approval_layout::command_card(
                cmd, None,
            )));
            v.draw().unwrap();
            let body = v.geometry.card_layout.as_ref().unwrap().body;
            let end = (body.y..body.bottom())
                .find(|&y| visual_buffer_row(&v, y).contains(".rs"))
                .unwrap();
            let literal = (body.x..body.right())
                .find(|&x| v.test_backend().buffer()[(x, body.y)].symbol() == "…")
                .unwrap();
            let mut from = (body.x, body.y);
            let mut to = (body.right() - 1, end);
            if reverse {
                std::mem::swap(&mut from, &mut to);
            }
            v.handle_crossterm(mouse_down(from.0, from.1));
            v.handle_crossterm(mouse_drag(to.0, to.1));
            v.draw().unwrap();
            assert!(!reversed_columns(&v, body.y).contains(&body.x));
            assert!(reversed_columns(&v, body.y).contains(&literal));
            v.handle_crossterm(mouse_up(to.0, to.1));
            v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL));
            wait_clipboard(&mut v, &clipboard, 1).await;
            assert_eq!(clipboard.texts(), [cmd.to_owned()]);
        }
    }
}

fn visible_approval_ranges(
    v: &TuiView,
    part: permission_overlay::ApprovalPart,
) -> Vec<std::ops::Range<usize>> {
    let plan = v.approval_layout.as_ref().unwrap();
    plan.body.rows[plan.layout.visible_body.clone()]
        .iter()
        .filter(|row| row.part == part)
        .filter_map(|row| row.source.clone())
        .collect()
}

#[tokio::test]
async fn approval8c_repeated_unicode_anchor_and_copy() {
    use permission_overlay::ApprovalPart::{Command, Path};
    let cmd = format!(
        "echo '同名 e\u{301} …'\n{}printf '同名 e\u{301} …'  --target '目录/文件.rs'",
        " --repeat '同名 e\u{301} …' ".repeat(18)
    );
    let card = super::baselines::approval_layout::command_card(&cmd, None);
    let mut v = TuiView::headless_for_test(55, 14);
    v.begin_turn();
    v.set_permission_card(Some(&card));
    v.draw().unwrap();
    let mut previous = 0;
    for _ in 0..32 {
        let ranges = visible_approval_ranges(&v, Command);
        assert_eq!(ranges.len(), 1, "{}", v.test_backend());
        let range = ranges[0].clone();
        assert_eq!(
            &cmd[previous..range.start],
            if previous == "echo '同名 e\u{301} …'".len() {
                "\n"
            } else {
                ""
            }
        );
        previous = range.end;
        let body = v.geometry.card_layout.as_ref().unwrap().body;
        let clipboard = MemoryClipboard::new();
        v.set_clipboard(clipboard.clone());
        select_permission_body(&mut v, body.x, body.right() - 1, body.y);
        v.draw().unwrap();
        let reversed = reversed_columns(&v, body.y);
        assert!(!reversed.contains(&body.x));
        assert!(!reversed.contains(&(body.x + 2 + cmd[range.clone()].width() as u16)));
        assert_eq!(
            v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            None
        );
        wait_clipboard(&mut v, &clipboard, 1).await;
        assert_eq!(clipboard.texts(), [cmd[range.clone()].to_owned()]);
        // Expire the copy notification before measuring the next fixed-height page.
        v.tick(Instant::now() + Duration::from_secs(10));
        if range.end == cmd.len() {
            break;
        }
        v.handle_crossterm(key_code(KeyCode::PageDown));
        v.draw().unwrap();
    }
    assert_eq!(previous, cmd.len());

    for part in [Command, Path] {
        let mut v = TuiView::headless_for_test(55, 14);
        v.begin_turn();
        let anchor_byte = if part == Command {
            v.set_permission_card(Some(&card));
            cmd.rfind("同名").unwrap()
        } else {
            let path = format!(
                "{}second/{}/file.rs",
                "same/".repeat(23),
                "same/".repeat(52)
            );
            v.set_permission_preview("edit_file", &edit_permission_preview(&path));
            path.find("second/").unwrap()
        };
        v.draw().unwrap();
        for _ in 0..32 {
            if visible_approval_ranges(&v, part)
                .iter()
                .any(|r| r.contains(&anchor_byte))
            {
                break;
            }
            v.handle_crossterm(key_code(KeyCode::PageDown));
            v.draw().unwrap();
        }
        assert!(
            visible_approval_ranges(&v, part)
                .iter()
                .any(|r| r.contains(&anchor_byte)),
            "{}",
            v.test_backend()
        );
        assert!(
            card_has(&v, if part == Path { "second" } else { "printf" }),
            "{}",
            v.test_backend()
        );
        // Compare every reflow to the same source position, including a
        // wider layout where the anchor lands in the middle of a row.
        let before = visible_approval_ranges(&v, part)[0].start;
        for width in [40, 80, 55] {
            super::rail::resize_view(&mut v, width, 14);
            let visible_ranges = visible_approval_ranges(&v, part);
            assert!(
                visible_ranges.iter().any(|r| r.contains(&before)),
                "{part:?} {width}: {before} {visible_ranges:?}\n{}",
                v.test_backend()
            );
        }
    }
}

#[tokio::test]
async fn approval8c_decorations_are_not_selected() {
    let mut v = TuiView::headless_for_test(55, 14);
    let clipboard = MemoryClipboard::new();
    v.set_clipboard(clipboard.clone());
    v.begin_turn();
    v.set_permission_card(Some(&super::baselines::approval_layout::command_card(
        &"printf '…'  ".repeat(10),
        None,
    )));
    v.draw().unwrap();
    let layout = v.geometry.card_layout.as_ref().unwrap().clone();
    let y = layout.body.y;
    let x = (layout.body.x..layout.body.right())
        .rev()
        .find(|&x| cell_symbol(&v, x, y) == "…")
        .unwrap();
    let right = layout.header.right() - 1;
    for (from, to, row) in [
        (x - 1, x, y),
        (right - 2, right, layout.header.y),
        (right - 2, right, layout.footer.y),
    ] {
        select_permission_body(&mut v, from, to, row);
        v.draw().unwrap();
        assert!(!reversed_columns(&v, row)
            .iter()
            .any(|col| (from..=to).contains(col)));
        assert!(!permission_overlay::copy_selection(&mut v));
    }
    select_permission_body(&mut v, layout.body.x, layout.body.right() - 1, y);
    v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL));
    wait_clipboard(&mut v, &clipboard, 1).await;
    assert_eq!(
        clipboard.texts(),
        ["printf '…'  printf '…'  printf '…'  printf "]
    );
}

#[tokio::test]
async fn approval8c_space_at_wrap_stays_with_the_next_word() {
    let command = "x".repeat(43) + " " + &"y".repeat(43);
    let card = super::baselines::approval_layout::command_card(&command, None);
    let clipboard = MemoryClipboard::new();
    for (page, range) in [(1, 0..43), (2, 43..86), (3, 86..87)] {
        // The copy notification changes the available height. Reach each
        // page from the same 55x14 frame before exercising its selection.
        let mut v = TuiView::headless_for_test(55, 14);
        v.begin_turn();
        v.set_permission_card(Some(&card));
        v.set_clipboard(clipboard.clone());
        v.draw().unwrap();
        for _ in 1..page {
            v.handle_crossterm(key_code(KeyCode::PageDown));
            v.draw().unwrap();
        }
        let body = v.geometry.card_layout.as_ref().unwrap().body;
        let line = buffer_row_in(&v, body, body.y);
        assert!(
            card_has(&v, &format!("{page}/3")),
            "page {page}: {}",
            v.test_backend()
        );
        assert!(line.contains(&command[range.clone()]), "{line:?}");
        assert_eq!(line.trim_end().ends_with(" …"), page < 3);
        assert_eq!(
            visible_approval_ranges(&v, permission_overlay::ApprovalPart::Command),
            [range.clone()]
        );
        select_permission_body(&mut v, body.x, body.right() - 1, body.y);
        v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL));
        wait_clipboard(&mut v, &clipboard, page).await;
        assert_eq!(clipboard.texts()[page - 1], command[range]);
    }
    assert_eq!(clipboard.texts().concat(), command);
}

#[tokio::test]
async fn approval8_leading_whitespace_reveals_command_and_copies_original() {
    for padding in [
        " ".repeat(50),
        "\n".into(),
        "\t \n  \n".into(),
        " ".repeat(43),
        "\t".into(),
    ] {
        let cmd = format!("{padding}printf approval-probe");
        let mut card = super::baselines::approval_layout::command_card(&cmd, None);
        card.summary = cmd.clone();
        card.preview.as_mut().unwrap().summary = cmd.clone();
        let mut v = TuiView::headless_for_test(55, 14);
        v.begin_turn();
        let clipboard = MemoryClipboard::new();
        v.set_clipboard(clipboard.clone());
        v.set_permission_card(Some(&card));
        v.draw().unwrap();
        let body = v.geometry.card_layout.as_ref().unwrap().body;
        let line = buffer_row_in(&v, body, body.y);
        assert!(
            line.contains("printf approval-probe"),
            "{padding:?}: {line:?}"
        );
        assert!(card_has(&v, "Untrusted workspace"));
        assert_eq!(
            visible_approval_ranges(&v, permission_overlay::ApprovalPart::Command),
            std::iter::once(0..cmd.len()).collect::<Vec<_>>()
        );

        // The leading whitespace indicator stands for real input. Selecting
        // only the word must not prepend whitespace that was not selected.
        select_permission_body(&mut v, body.x, body.right() - 1, body.y);
        v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL));
        wait_clipboard(&mut v, &clipboard, 1).await;
        assert_eq!(clipboard.texts(), [cmd]);
        let (x, y) = locate(&v, "printf");
        select_permission_body(&mut v, x, x + 5, y);
        v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL));
        wait_clipboard(&mut v, &clipboard, 2).await;
        assert_eq!(clipboard.texts()[1], "printf");
    }
}

#[tokio::test]
async fn approval8_leading_whitespace_keeps_page_offsets_and_literal_markers() {
    let cmd = format!(
        "\n{}printf '␠  ⇥  ↵' {} END",
        " ".repeat(50),
        "参数 ".repeat(23)
    );
    let card = super::baselines::approval_layout::command_card(&cmd, None);
    let mut v = TuiView::headless_for_test(55, 14);
    v.begin_turn();
    v.set_permission_card(Some(&card));
    let clipboard = MemoryClipboard::new();
    v.set_clipboard(clipboard.clone());
    v.draw().unwrap();
    let mut offset = 0;
    for page in 1..=10 {
        let ranges = visible_approval_ranges(&v, permission_overlay::ApprovalPart::Command);
        assert_eq!(ranges.len(), 1);
        let range = &ranges[0];
        assert_eq!(range.start, offset);
        assert!(range.end > offset);
        let body = v.geometry.card_layout.as_ref().unwrap().body;
        if offset == 0 {
            assert!(buffer_row_in(&v, body, body.y).contains("↵printf"));
        }
        select_permission_body(&mut v, body.right() - 1, body.x, body.y);
        v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL));
        wait_clipboard(&mut v, &clipboard, page).await;
        assert_eq!(clipboard.texts()[page - 1], cmd[range.clone()]);
        offset = range.end;
        if offset == cmd.len() {
            break;
        }
        v.tick(Instant::now() + Duration::from_secs(10));
        v.handle_crossterm(key_code(KeyCode::PageDown));
        v.draw().unwrap();
    }
    assert_eq!(clipboard.texts().concat(), cmd);
}

#[tokio::test]
async fn approval8_expanded_command_copies_leading_line_breaks() {
    for cmd in [
        "\nprintf probe",
        "\n\nprintf '↵'  probe",
        "\t printf probe",
        "\n  \n\tprintf probe",
    ] {
        let card = super::baselines::approval_layout::command_card(cmd, None);
        let mut v = TuiView::headless_for_test(55, 24);
        let clipboard = MemoryClipboard::new();
        v.set_clipboard(clipboard.clone());
        v.set_permission_card(Some(&card));
        v.draw().unwrap();
        v.handle_crossterm(key_mod(KeyCode::Char('f'), KeyModifiers::CONTROL));
        v.draw().unwrap();
        assert!(v.permission.as_ref().unwrap().expanded);
        let body = v.geometry.card_layout.as_ref().unwrap().body;
        let end = (body.y..body.bottom())
            .find(|&y| visual_buffer_row(&v, y).contains("printf"))
            .unwrap();
        assert_eq!(usize::from(end - body.y), cmd.matches('\n').count());
        v.handle_crossterm(mouse_down(body.x, body.y));
        v.handle_crossterm(mouse_drag(body.right() - 1, end));
        v.handle_crossterm(mouse_up(body.right() - 1, end));
        assert!(v
            .handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL))
            .is_none());
        wait_clipboard(&mut v, &clipboard, 1).await;
        assert_eq!(clipboard.texts(), [cmd]);
    }
}

#[tokio::test]
async fn pr19_copy_keeps_zero_width_command_prefix() {
    for cmd in [
        "\u{200b}printf ok",
        "\u{301}printf ok",
        "echo first\n\u{200b}printf ok",
        "echo first\n\u{301}printf ok",
    ] {
        let mut v = TuiView::headless_for_test(55, 24);
        let card = super::baselines::approval_layout::command_card(cmd, None);
        let clipboard = MemoryClipboard::new();
        v.set_clipboard(clipboard.clone());
        v.set_permission_card(Some(&card));
        v.draw().unwrap();
        let body = v.geometry.card_layout.as_ref().unwrap().body;
        let y = body.y + cmd.matches('\n').count() as u16;
        v.handle_crossterm(mouse_down(body.x, body.y));
        v.handle_crossterm(mouse_drag(body.right() - 1, y));
        v.handle_crossterm(mouse_up(body.right() - 1, y));
        v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL));
        wait_clipboard(&mut v, &clipboard, 1).await;
        assert_eq!(clipboard.texts(), [cmd]);
        v.tick(Instant::now() + Duration::from_secs(10));
        let body = v.geometry.card_layout.as_ref().unwrap().body;
        let y = body.y + cmd.matches('\n').count() as u16;
        let x = body.x + 2 + "printf ".width() as u16;
        select_permission_body(&mut v, x, x + 1, y);
        v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL));
        wait_clipboard(&mut v, &clipboard, 2).await;
        assert_eq!(
            clipboard.texts(),
            [cmd, "ok"],
            "{cmd:?} {}",
            v.test_backend()
        );
    }
}

#[tokio::test]
async fn pr19_copy_after_compact_indent() {
    for (cmd, expected) in [
        ("\n\u{200b}printf ok", "\u{200b}printf"),
        ("\n\u{301}printf ok", "\u{301}printf"),
    ] {
        let mut v = TuiView::headless_for_test(55, 24);
        let card = super::baselines::approval_layout::command_card(cmd, None);
        let clipboard = MemoryClipboard::new();
        v.set_clipboard(clipboard.clone());
        v.set_permission_card(Some(&card));
        v.draw().unwrap();
        let body = v.geometry.card_layout.as_ref().unwrap().body;
        assert!(buffer_row_in(&v, body, body.y).contains("printf"));
        select_permission_body(&mut v, body.x + 3, body.x + 8, body.y);
        v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL));
        wait_clipboard(&mut v, &clipboard, 1).await;
        assert_eq!(clipboard.texts(), [expected], "{cmd:?}");
    }
}

#[tokio::test]
async fn pr19_copy_over_blank_tail_keeps_newline_without_ellipsis() {
    let mut v = TuiView::headless_for_test(55, 18);
    let card = super::baselines::approval_layout::command_card(
        "echo 0\necho 1\n\necho 3",
        Some("first\nsecond\nthird\nfourth\nfifth"),
    );
    let clipboard = MemoryClipboard::new();
    v.set_clipboard(clipboard.clone());
    v.begin_turn();
    v.set_permission_card(Some(&card));
    v.draw().unwrap();
    let body = v.geometry.card_layout.as_ref().unwrap().body;
    assert_eq!(buffer_row_in(&v, body, body.y + 2).trim(), "…");
    v.handle_crossterm(mouse_down(body.x, body.y));
    v.handle_crossterm(mouse_drag(body.right() - 1, body.y + 3));
    v.handle_crossterm(mouse_up(body.right() - 1, body.y + 3));
    v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL));
    wait_clipboard(&mut v, &clipboard, 1).await;
    assert_eq!(clipboard.texts(), ["echo 0\necho 1\n\nScope: first"]);
}

#[tokio::test]
async fn pr19_copy_through_final_blank_line_keeps_command_newlines() {
    for cmd in ["printf ok\n", "printf '↵'\n\n", "\necho next\n"] {
        let card = super::baselines::approval_layout::command_card(cmd, None);
        let mut v = TuiView::headless_for_test(55, 24);
        let clipboard = MemoryClipboard::new();
        v.set_clipboard(clipboard.clone());
        v.set_permission_card(Some(&card));
        v.draw().unwrap();
        let body = v.geometry.card_layout.as_ref().unwrap().body;
        // A leading newline may already be folded into the command marker.
        let rows = v.approval_layout.as_ref().unwrap().body.action.len();
        let last = body.y + rows as u16 - 1;
        assert_eq!(buffer_row_in(&v, body, last).trim(), "↵");
        v.handle_crossterm(mouse_down(body.x, body.y));
        v.handle_crossterm(mouse_drag(body.right() - 1, last));
        v.handle_crossterm(mouse_up(body.right() - 1, last));
        v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL));
        wait_clipboard(&mut v, &clipboard, 1).await;
        assert_eq!(clipboard.texts(), [cmd]);
    }
}
