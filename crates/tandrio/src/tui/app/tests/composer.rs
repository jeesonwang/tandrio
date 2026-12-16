use super::*;

#[test]
fn ctrl_c_first_dismisses_completion_and_keeps_the_draft() {
    for text in ["/sta", "@src"] {
        let (_dir, mut v) = mention_temp_view(&[("src/main.rs", "")]);
        type_chars(&mut v, text);
        v.draw().unwrap();
        assert!(v.slash_card_open() || v.mention_card_open());
        let ctrl_c = || key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(v.handle_crossterm(ctrl_c()).is_none());
        assert!(!v.slash_card_open() && !v.mention_card_open());
        assert_eq!(v.input_text(), text);
        assert!(matches!(
            v.handle_crossterm(ctrl_c()),
            Some(InputEvent::CtrlC { .. })
        ));
    }
}

#[test]
fn ctrl_r_prompt_history_filters_sent_prompts_and_recalls_the_full_text() {
    let mut v = TuiView::headless_for_test(90, 25);
    v.echo_user("Earlier prompt\nCache check");
    v.echo_user("Later prompt\nCache check");
    v.apply_event(&SessionEvent::TextDelta {
        text: "Assistant reply about the cache check".into(),
    });
    v.input.remember("Unsent draft cache check".into());
    v.set_input("working draft");

    let ctrl_r = key_mod(KeyCode::Char('r'), KeyModifiers::CONTROL);
    assert_eq!(v.handle_crossterm(ctrl_r), None);
    v.handle_crossterm(Event::Paste("CACHE CHECK".into()));
    v.draw().unwrap();
    assert!(v.overlays.modal_chrome.popup_area.is_none());
    let card = v
        .geometry
        .card_layout
        .as_ref()
        .expect("history bottom card");
    assert!(card.outer.y > 0, "must leave transcript visible above card");
    assert!(
        card.outer.height <= 12,
        "compact card height expected, got {}",
        card.outer.height
    );
    assert!(card_has(&v, "History"));
    assert!(card_has(&v, "Later prompt"));
    assert!(!card_has(&v, "Unsent draft"));
    assert!(!card_has(&v, "Assistant reply"));
    assert!(
        buffer_has(&v, "Assistant reply"),
        "transcript above the card should stay visible"
    );
    assert_eq!(v.input.buffer(), "working draft");
    v.handle_crossterm(key_code(KeyCode::Down));
    assert_eq!(v.handle_crossterm(key_enter()), None);
    assert_eq!(v.input.buffer(), "Earlier prompt\nCache check");
    v.handle_crossterm(key_mod(KeyCode::Char('z'), KeyModifiers::CONTROL));
    assert_eq!(v.input.buffer(), "working draft");
}

#[test]
fn ctrl_r_prompt_history_can_cancel_an_unmatched_search_without_editing_the_draft() {
    let mut v = TuiView::headless_for_test(90, 25);
    v.echo_user("previous prompt");
    v.set_input("working draft");
    v.handle_crossterm(key_code(KeyCode::Left));
    let cursor = v.input.cursor();

    v.handle_crossterm(key_mod(KeyCode::Char('r'), KeyModifiers::CONTROL));
    type_chars(&mut v, "no match here");
    assert_eq!(v.handle_crossterm(key_enter()), None);
    v.draw().unwrap();
    assert!(buffer_has(&v, "No matching prompts"));
    v.handle_crossterm(key_code(KeyCode::Esc));
    v.draw().unwrap();
    assert!(!buffer_has(&v, "History"));
    assert_eq!(v.input.buffer(), "working draft");
    assert_eq!(v.input.cursor(), cursor);
}

#[test]
fn ctrl_r_prompt_history_renders_compact_bottom_card_and_cycles_matches() {
    let mut v = TuiView::headless_for_test(90, 28);
    for idx in 1..=12 {
        v.echo_user(&format!("Prompt entry {idx:02}"));
    }
    v.set_input("draft text");

    let ctrl_r = || key_mod(KeyCode::Char('r'), KeyModifiers::CONTROL);
    v.handle_crossterm(ctrl_r());
    v.draw().unwrap();

    assert!(v.overlays.modal_chrome.popup_area.is_none());
    let third_row = {
        let card = v
            .geometry
            .card_layout
            .as_ref()
            .expect("history bottom card");
        assert_eq!(card.outer.height, 12);
        assert_eq!(card.header.height, 2);
        assert_eq!(card.body.height, 8);
        assert!(card.outer.y > 0);
        card.row_hits[2].1
    };
    assert!(card_has(&v, "Prompt entry 12"));

    // Pressing Ctrl+R again cycles to the next match; click & wheel also move selection.
    v.handle_crossterm(ctrl_r());
    assert_eq!(v.overlays.modal_list.selected, 1);

    v.handle_crossterm(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: third_row.x,
        row: third_row.y,
        modifiers: KeyModifiers::NONE,
    }));
    v.handle_crossterm(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Up(MouseButton::Left),
        column: third_row.x,
        row: third_row.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert_eq!(v.overlays.modal_list.selected, 2);

    v.handle_wheel(1);
    assert_eq!(v.overlays.modal_list.selected, 3);

    v.handle_crossterm(key_enter());
    assert_eq!(v.input.buffer(), "Prompt entry 09");
    v.draw().unwrap();
    assert!(v.overlays.prompt_history.is_none());
    assert!(v.geometry.card_layout.is_none());
}

#[test]
fn ctrl_r_prompt_history_recalls_the_authored_text_of_a_replayed_prompt() {
    let mut v = TuiView::headless_for_test(90, 25);
    v.replace_items(&[ConversationItem::User(protocol::UserItem {
        content: "Model input with embedded file content".into(),
        images: Vec::new(),
        prompt_index: Some(0),
        skill_invocation: None,
        created_at: None,
        interjection: false,
        client_message: None,
        user_authored_text: Some("Review @src/main.rs".into()),
    })]);

    assert_eq!(
        v.handle_crossterm(key_mod(KeyCode::Char('r'), KeyModifiers::CONTROL)),
        None
    );
    assert_eq!(v.handle_crossterm(key_enter()), None);
    assert_eq!(v.input.buffer(), "Review @src/main.rs");
}

#[test]
fn ctrl_r_recalls_an_exact_file_mention_as_an_atomic_chip() {
    let mut v = TuiView::headless_for_test(90, 25);
    let token = r#"@"docs/design notes.md":L3-L8"#;
    v.echo_user(&format!("Read {token}"));
    v.set_input("working draft");
    v.handle_crossterm(key_mod(KeyCode::Char('r'), KeyModifiers::CONTROL));
    v.handle_crossterm(key_enter());
    let start = "Read ".len();
    assert_eq!(
        v.input.file_ref_ranges(),
        vec![(start, start + token.len())]
    );
    v.handle_crossterm(key_mod(KeyCode::Char('u'), KeyModifiers::CONTROL));
    assert_eq!(v.input.buffer(), "");
    v.handle_crossterm(key_mod(KeyCode::Char('y'), KeyModifiers::CONTROL));
    assert_eq!(v.input.buffer(), format!("Read {token}"));
    assert_eq!(
        v.input.file_ref_ranges(),
        vec![(start, start + token.len())]
    );
    v.handle_crossterm(key_mod(KeyCode::Char('z'), KeyModifiers::CONTROL));
    assert_eq!(v.input.buffer(), "");
}

#[test]
fn ctrl_r_prompt_history_replay_skips_unavailable_acp_but_keeps_modern_authored_text() {
    let mut v = TuiView::headless_for_test(90, 25);
    let client = protocol::ClientMessageMeta {
        message_id: "client".into(),
        history_epoch: 0,
        content_ref: protocol::StoredContentRef {
            relative_path: "missing.json".into(),
            sha256: String::new(),
            bytes: 0,
        },
    };
    let modern: protocol::UserItem = serde_json::from_value(serde_json::json!({
        "content": "Literal [Image #1]", "user_authored_text": "Literal [Image #1]",
        "client_message": client, "interjection": true,
        "images": [protocol::ImageRef::path("/tmp/image.png")]
    }))
    .unwrap();
    let legacy = protocol::UserItem {
        content: "Flattened ACP resource body".into(),
        user_authored_text: None,
        images: Vec::new(),
        ..modern.clone()
    };
    v.replace_items(&[
        ConversationItem::User(modern),
        ConversationItem::User(legacy),
    ]);
    v.handle_crossterm(key_mod(KeyCode::Char('r'), KeyModifiers::CONTROL));
    v.handle_crossterm(key_enter());
    assert_eq!(v.input.buffer(), "Literal [Image #1]");
}

#[test]
fn ctrl_r_prompt_history_recovers_native_steer_text_before_attached_files() {
    let mut v = TuiView::headless_for_test(90, 25);
    let files = "\n\n<attached_file path=\"a\">\nfirst file\n</attached_file>\n\n<attached_file path=\"b\" lines=\"1-2\">\nsecond file\n</attached_file>";
    let steer: protocol::UserItem = serde_json::from_value(serde_json::json!({
        "content": format!("Literal [Image #1], read @a @b{files}"), "interjection": true
    }))
    .unwrap();
    let legacy_image = protocol::UserItem {
        content: format!("Compare [Image #2] with @a{files}"),
        user_authored_text: Some("Compare [Image #2] with @a".into()),
        images: vec![protocol::ImageRef::path("/tmp/image.png")],
        ..steer.clone()
    };
    v.replace_items(&[
        ConversationItem::User(steer),
        ConversationItem::User(legacy_image),
    ]);
    v.handle_crossterm(key_mod(KeyCode::Char('r'), KeyModifiers::CONTROL));
    v.handle_crossterm(key_enter());
    assert_eq!(v.input.buffer(), "Literal [Image #1], read @a @b");
}

#[test]
fn ctrl_r_prompt_history_skips_legacy_image_placeholders_but_keeps_literal_text() {
    let mut v = TuiView::headless_for_test(90, 25);
    let literal = protocol::UserItem {
        content: "Literal [Image #1]".into(),
        images: Vec::new(),
        prompt_index: Some(0),
        skill_invocation: None,
        created_at: None,
        interjection: false,
        client_message: None,
        user_authored_text: None,
    };
    let legacy_image = protocol::UserItem {
        content: "[Image #1]".into(),
        images: vec![protocol::ImageRef::path("/tmp/example.png")],
        prompt_index: Some(1),
        ..literal.clone()
    };
    v.replace_items(&[
        ConversationItem::User(literal),
        ConversationItem::User(legacy_image),
    ]);
    v.handle_crossterm(key_mod(KeyCode::Char('r'), KeyModifiers::CONTROL));
    v.handle_crossterm(key_enter());
    assert_eq!(v.input.buffer(), "Literal [Image #1]");
}

#[tokio::test]
async fn ctrl_r_prompt_history_reads_saved_sessions_after_restart() {
    let directory = tempfile::tempdir().unwrap();
    let (_, prior_session) = chat::create_session_file(directory.path()).unwrap();
    let chat = chat::ChatStateHandle::load(prior_session, "system".into())
        .await
        .unwrap();
    let saved_prompt = protocol::UserItem {
        content: "Literal [Image #1] [Image #2] in an earlier prompt".into(),
        user_authored_text: Some("Literal [Image #1]  in an earlier prompt".into()),
        images: vec![protocol::ImageRef::path("/tmp/example.png")],
        prompt_index: Some(0),
        skill_invocation: None,
        created_at: None,
        interjection: false,
        client_message: None,
    };
    chat.push_item(ConversationItem::User(saved_prompt.clone()))
        .await
        .unwrap();
    chat.push_item(ConversationItem::User(protocol::UserItem {
        content: "[Image #3]".into(),
        user_authored_text: Some(String::new()),
        prompt_index: Some(1),
        ..saved_prompt
    }))
    .await
    .unwrap();

    let mut v = TuiView::headless_for_test(90, 25);
    v.set_prompt_history_directory(Some(directory.path()));
    v.set_input("new session draft");
    v.handle_crossterm(key_mod(KeyCode::Char('r'), KeyModifiers::CONTROL));
    tokio::time::timeout(Duration::from_secs(2), async {
        while v.overlays.prompt_history.as_ref().unwrap().loading() {
            tokio::time::sleep(Duration::from_millis(5)).await;
            v.tick(Instant::now());
        }
    })
    .await
    .expect("The saved session history should finish loading");
    assert_eq!(v.handle_crossterm(key_enter()), None);
    assert_eq!(v.input.buffer(), "Literal [Image #1]  in an earlier prompt");
    assert!(v.input.image_spans().is_empty());
}

#[test]
fn up_arrow_recall_keeps_the_boundary_of_a_removed_image() {
    let mut v = TuiView::headless_for_test(90, 25);
    v.set_input("@");
    v.input
        .insert_image(protocol::ImageRef::path("/tmp/example.png"));
    v.handle_crossterm(Event::Paste(r#""docs/design notes.md""#.into()));
    let original = r#"@[Image #1]"docs/design notes.md""#;
    let spans = v.input.image_spans().to_vec();
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::ComposerSubmit(submission))
            if submission.text == original && submission.image_spans == spans
    ));

    v.handle_crossterm(key_code(KeyCode::Up));
    let replay = "@\n\"docs/design notes.md\"";
    assert_eq!(v.input.buffer(), replay);
    assert!(v.input.file_ref_ranges().is_empty());
    assert_eq!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::Line(replay.into()))
    );
}

#[tokio::test]
async fn ctrl_r_recall_keeps_the_persisted_boundary_of_a_removed_image() {
    let directory = tempfile::tempdir().unwrap();
    let (_, prior_session) = chat::create_session_file(directory.path()).unwrap();
    let chat = chat::ChatStateHandle::load(prior_session, "system".into())
        .await
        .unwrap();
    let content = r#"@[Image #1]"docs/design notes.md""#;
    let span = protocol::ImageSpan {
        id: "history-image".into(),
        start: 1,
        end: "@[Image #1]".len(),
        placeholder: "[Image #1]".into(),
        image: protocol::ImageRef::path("/tmp/example.png"),
    };
    let authored = protocol::text_without_image_spans(content, std::slice::from_ref(&span));
    chat.push_item(ConversationItem::User(protocol::UserItem {
        content: content.into(),
        user_authored_text: Some(authored),
        images: vec![span.image],
        prompt_index: Some(0),
        skill_invocation: None,
        created_at: None,
        interjection: false,
        client_message: None,
    }))
    .await
    .unwrap();

    let mut v = TuiView::headless_for_test(90, 25);
    v.set_prompt_history_directory(Some(directory.path()));
    v.handle_crossterm(key_mod(KeyCode::Char('r'), KeyModifiers::CONTROL));
    tokio::time::timeout(Duration::from_secs(2), async {
        while v.overlays.prompt_history.as_ref().unwrap().loading() {
            tokio::time::sleep(Duration::from_millis(5)).await;
            v.tick(Instant::now());
        }
    })
    .await
    .expect("The saved session history should finish loading");
    assert_eq!(v.handle_crossterm(key_enter()), None);
    let replay = "@\n\"docs/design notes.md\"";
    assert_eq!(v.input.buffer(), replay);
    assert!(v.input.file_ref_ranges().is_empty());
    assert_eq!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::Line(replay.into()))
    );
}

#[test]
fn ctrl_y_delimits_raw_file_mentions_beside_an_image() {
    let ctrl = |ch| key_mod(KeyCode::Char(ch), KeyModifiers::CONTROL);
    let token = r#"@"docs/design notes.md""#;
    for (image_first, move_left, expected) in [
        (true, false, format!("[Image #1]{token} word")),
        (false, true, format!("{token} word[Image #1]")),
    ] {
        let mut v = TuiView::headless_for_test(90, 25);
        v.set_input("word");
        v.handle_crossterm(ctrl('w'));
        let image = protocol::ImageRef::path("/tmp/example.png");
        if image_first {
            v.input.insert_image(image.clone());
        }
        v.handle_crossterm(Event::Paste(token.into()));
        if !image_first {
            v.input.insert_image(image.clone());
        }
        if move_left {
            v.handle_crossterm(key_code(KeyCode::Left));
        }
        assert!(v.input.file_ref_ranges().is_empty());
        v.handle_crossterm(ctrl('y'));
        assert_eq!(v.input.buffer(), expected);
        let spans = v.input.image_spans();
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].image, image);
        assert!(protocol::validate_image_spans(v.input.buffer(), spans).is_ok());
    }
}

#[test]
fn readline_editing_ctrl_y_inserts_the_last_nonempty_kill_at_the_cursor() {
    let mut v = TuiView::headless_for_test(90, 25);
    v.set_input("keep selected word");
    let ctrl = |ch| key_mod(KeyCode::Char(ch), KeyModifiers::CONTROL);

    v.handle_crossterm(ctrl('w'));
    assert_eq!(v.input.buffer(), "keep selected ");
    v.handle_crossterm(ctrl('y'));
    assert_eq!(v.input.buffer(), "keep selected word");
    v.handle_crossterm(ctrl('z'));
    v.handle_crossterm(ctrl('u'));
    assert!(v.input.buffer().is_empty());
    v.handle_crossterm(ctrl('w'));
    type_chars(&mut v, "before after");
    v.handle_crossterm(key_mod(KeyCode::Left, KeyModifiers::CONTROL));
    v.handle_crossterm(ctrl('y'));
    assert_eq!(v.input.buffer(), "before keep selected after");

    v.handle_crossterm(ctrl('z'));
    assert_eq!(v.input.buffer(), "before after");
    v.handle_crossterm(ctrl('y'));
    assert_eq!(v.input.buffer(), "before keep selected after");
}

#[test]
fn readline_editing_ctrl_y_restores_image_attachments_and_file_reference_chips() {
    let mut v = TuiView::headless_for_test(90, 25);
    v.set_input("keep\n");
    let image = protocol::ImageRef::path("/tmp/example.png");
    v.input.insert_image(image.clone());
    v.input.insert_str(" @design:L3-L8");
    v.input.complete_mention("docs/design notes.md");
    let ctrl = |ch| key_mod(KeyCode::Char(ch), KeyModifiers::CONTROL);

    v.handle_crossterm(ctrl('a'));
    v.handle_crossterm(ctrl('k'));
    assert_eq!(v.input.buffer(), "keep\n");
    assert!(v.input.image_spans().is_empty());
    assert!(v.input.file_ref_ranges().is_empty());

    v.handle_crossterm(key_code(KeyCode::Left));
    v.handle_crossterm(ctrl('y'));
    v.handle_crossterm(ctrl('y'));
    let buffer = v.input.buffer();
    assert_eq!(
        buffer,
        "keep[Image #2] @\"docs/design notes.md\":L3-L8 [Image #3] @\"docs/design notes.md\":L3-L8 \n"
    );
    let spans = v.input.image_spans();
    assert!(protocol::validate_image_spans(buffer, spans).is_ok());
    assert_eq!(spans.len(), 2);
    assert!(spans.iter().all(|span| span.image == image));
    assert_eq!(
        v.input
            .file_ref_ranges()
            .into_iter()
            .map(|(start, end)| &buffer[start..end])
            .collect::<Vec<_>>(),
        vec![
            "@\"docs/design notes.md\":L3-L8",
            "@\"docs/design notes.md\":L3-L8"
        ]
    );
    v.handle_crossterm(ctrl('z'));
    assert_eq!(
        v.input.buffer(),
        "keep[Image #2] @\"docs/design notes.md\":L3-L8 \n"
    );
    assert_eq!(v.input.image_spans().len(), 1);
    assert_eq!(v.input.file_ref_ranges().len(), 1);
}

#[test]
fn readline_editing_ctrl_y_submits_a_file_reference_between_words() {
    let mut v = TuiView::headless_for_test(90, 25);
    let ctrl = |ch| key_mod(KeyCode::Char(ch), KeyModifiers::CONTROL);
    v.set_input("@design:L3-L8");
    v.input.complete_mention("docs/design notes.md");
    v.handle_crossterm(key_code(KeyCode::Left));
    v.handle_crossterm(ctrl('w'));
    v.set_input("inspectsuffix");
    for _ in 0.."suffix".len() {
        v.handle_crossterm(key_code(KeyCode::Left));
    }
    v.handle_crossterm(ctrl('y'));
    assert_eq!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::Line(
            "inspect @\"docs/design notes.md\":L3-L8 suffix".into()
        ))
    );
}

#[test]
fn readline_editing_ctrl_delete_deletes_the_next_word() {
    let mut v = TuiView::headless_for_test(90, 25);
    v.set_input("alpha beta");
    v.handle_crossterm(key_code(KeyCode::Home));

    v.handle_crossterm(key_mod(KeyCode::Delete, KeyModifiers::CONTROL));
    assert_eq!(v.input.buffer(), " beta");
    v.handle_crossterm(key_code(KeyCode::Delete));
    assert_eq!(v.input.buffer(), "beta");
}

#[test]
fn files_completion_overlays_history_with_todos_and_queue() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.apply_event(&SessionEvent::TodosUpdated {
        items: (0..3)
            .map(|i| tools::TodoItem {
                id: i.to_string(),
                content: format!("task-{i}"),
                status: tools::TodoStatus::Pending,
            })
            .collect(),
        prompt_text: String::new(),
        generation: 1,
    });
    v.set_queue(&PromptQueueView {
        unconfirmed: Vec::new(),
        running_prompt_id: Some("running".into()),
        queued: vec![QueuedPromptView {
            prompt_id: "queued".into(),
            text: "queued-follow-up".into(),
            preview: "queued-follow-up".into(),
            kind: QueuedKind::Prompt,
            inject: false,
            leased: false,
            image_spans: Vec::new(),
        }],
    });
    v.stub_mention_listing(vec!["src/layout.rs".into()], false);
    type_chars(&mut v, "@src");
    v.draw().unwrap();
    let card = v.geometry.card_layout.as_ref().expect("Files completion");
    assert_eq!(card.outer.bottom(), v.geometry.transcript_area.bottom());
    assert!(card.outer.y >= v.geometry.transcript_area.y);
    assert!(buffer_has(&v, "queued-follow-up"), "{}", v.test_backend());
    assert!(buffer_has(&v, "src/layout.rs"));
    v.handle_crossterm(key_enter());
    assert!(v.input.buffer().contains("src/layout.rs"));
}
use crate::tui::SCROLLBAR_THUMB;

#[test]
fn edit_header_preserves_count_colors_in_terminal_paint() {
    let mut model = TranscriptModel::default();
    model.echo_user("edit", chrono::Local::now());
    let entry = TranscriptEntry::Tool {
        id: model.entries()[0].id(),
        call_id: Some("edit".into()),
        name: "edit_file".into(),
        summary: "/workspace/progress.md\n--- old\n+++ new".into(),
        output: String::new(),
        output_base_offset: 0,
        output_truncated: false,
        collapsed: true,
        status: ToolStatus::Ok,
        display: Some(tools::ToolDisplayData::Edit(tools::EditDisplay {
            path: "/workspace/progress.md".into(),
            kind: tools::EditKind::Update,
            prior_existence_unknown: false,
            hunks: vec![],
            additions: 6,
            deletions: 1,
            line_count: None,
            preview: None,
        })),
    };
    let rows = crate::tui::render::render_entry_painted(&entry, 80);
    assert_eq!(rows.len(), 1);
    let line = paint_entry_line(
        rows.into_iter().next().unwrap(),
        80,
        0,
        0,
        false,
        true,
        ThemePreference::Oscura,
    );
    for (text, color) in [("+6", DIFF_INSERT), ("-1", DIFF_DELETE)] {
        let span = line
            .spans
            .iter()
            .find(|s| s.content == text)
            .expect("separate count span");
        assert_eq!(span.style.fg, Some(rgb(color)));
        assert!(span.style.bg.is_none());
    }
}

#[test]
fn cancelled_edit_auto_collapses_and_toggle_hides_structured_diff() {
    let mut v = TuiView::headless_for_test(100, 24);
    v.set_header(None, Path::new("/workspace"));
    v.set_permission_preview("edit_file", &edit_permission_preview("docs/CHANGELOG.md"));
    v.draw().unwrap();
    assert!(
        buffer_has(&v, "new_value"),
        "permission preview shows hunks"
    );

    v.permission_resolved(false);
    v.draw().unwrap();
    let cancelled = buffer_text(&v);
    assert!(
        cancelled.contains("CHANGELOG.md") && cancelled.contains("failed"),
        "cancelled edit keeps the filename + failed:\n{cancelled}"
    );
    assert!(
        cancelled.contains("new_value") && cancelled.contains("old_value"),
        "denied Edit must keep the unused preview:\n{cancelled}"
    );

    v.handle_crossterm(key_code(KeyCode::Tab));
    v.handle_crossterm(key_enter());
    v.draw().unwrap();
    let collapsed = buffer_text(&v);
    assert!(
        !collapsed.contains("new_value") && collapsed.contains("failed"),
        "keyboard collapse must hide the body:\n{collapsed}"
    );

    v.handle_crossterm(key_enter());
    v.draw().unwrap();
    let expanded = buffer_text(&v);
    assert!(
        expanded.contains("docs/CHANGELOG.md"),
        "keyboard expand shows the relative path:\n{expanded}"
    );
    assert!(
        expanded.contains("cancelled") && expanded.contains("new_value"),
        "keyboard expand shows the cancel reason and structured diff:\n{expanded}"
    );
    assert!(
        !expanded.contains("+++ "),
        "expanded body must stay structured:\n{expanded}"
    );

    v.handle_crossterm(key_enter());
    v.draw().unwrap();
    let folded = buffer_text(&v);
    assert!(
        !folded.contains("new_value") && folded.contains("failed"),
        "keyboard collapse must hide the body again:\n{folded}"
    );

    let y = find_row(&v, "Edit").expect("collapsed header");
    v.handle_crossterm(mouse_down(2, y));
    v.handle_crossterm(mouse_up(2, y));
    v.draw().unwrap();
    let mouse_expanded = buffer_text(&v);
    assert!(
        mouse_expanded.contains("new_value"),
        "clicking the header must expand:\n{mouse_expanded}"
    );
    let y = find_row(&v, "Edit").expect("expanded header");
    v.handle_crossterm(mouse_down(2, y));
    v.handle_crossterm(mouse_up(2, y));
    v.draw().unwrap();
    let mouse_folded = buffer_text(&v);
    assert!(
        !mouse_folded.contains("new_value"),
        "clicking the header again must collapse:\n{mouse_folded}"
    );
}

#[test]
fn idle_ctrl_c_clears_draft() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.handle_crossterm(key('h'));
    v.handle_crossterm(key('i'));
    assert!(!v.input_is_empty());
    v.clear_input();
    assert!(v.input_is_empty());
}

#[test]
fn set_input_restores_full_prompt_at_cursor_end() {
    let mut v = TuiView::headless_for_test(80, 24);

    v.set_input("line one\nline two");

    assert_eq!(v.input.buffer(), "line one\nline two");
    assert_eq!(v.input.cursor(), "line one\nline two".len());
    assert!(!v.input_is_empty());
}

#[test]
fn ctrl_c_always_becomes_ctrl_c() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.handle_crossterm(key('x'));
    assert!(matches!(
        v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Some(InputEvent::CtrlC { .. })
    ));
    assert_eq!(v.input.buffer(), "x");
    v.set_permission_ask(Some(("bash", "echo")));
    assert!(matches!(
        v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Some(InputEvent::CtrlC { .. })
    ));
}

#[test]
fn ctrl_d_is_eof_only_when_input_is_empty() {
    let mut v = TuiView::headless_for_test(80, 24);
    assert!(matches!(
        v.handle_crossterm(key_mod(KeyCode::Char('d'), KeyModifiers::CONTROL)),
        Some(InputEvent::Eof)
    ));
    v.handle_crossterm(key('x'));
    v.handle_crossterm(key_code(KeyCode::Home));
    assert!(v
        .handle_crossterm(key_mod(KeyCode::Char('d'), KeyModifiers::CONTROL))
        .is_none());
    assert_eq!(v.input.buffer(), "");
}

#[test]
fn empty_input_question_mark_and_ctrl_dot_open_help() {
    let mut v = TuiView::headless_for_test(80, 24);
    assert!(matches!(
        v.handle_crossterm(key('?')),
        Some(InputEvent::Line(s)) if s == "/help"
    ));
    v.handle_crossterm(key('x'));
    assert!(v.handle_crossterm(key('?')).is_none());
    assert_eq!(v.input.buffer(), "x?");
    v.clear_input();
    assert!(matches!(
        v.handle_crossterm(key_mod(KeyCode::Char('.'), KeyModifiers::CONTROL)),
        Some(InputEvent::Line(s)) if s == "/help"
    ));
}

#[test]
fn ctrl_a_e_w_edit_the_input_box() {
    let mut v = TuiView::headless_for_test(80, 24);
    for ch in "git hello-world".chars() {
        v.handle_crossterm(key(ch));
    }
    v.handle_crossterm(key_mod(KeyCode::Char('a'), KeyModifiers::CONTROL));
    assert_eq!(v.input.cursor(), 0);
    v.handle_crossterm(key_mod(KeyCode::Char('e'), KeyModifiers::CONTROL));
    assert_eq!(v.input.cursor(), "git hello-world".len());
    v.handle_crossterm(key_mod(KeyCode::Char('w'), KeyModifiers::CONTROL));
    assert_eq!(v.input.buffer(), "git ");
}

#[test]
fn ctrl_z_undoes_typed_text() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.handle_crossterm(key('a'));
    v.handle_crossterm(key('b'));
    v.handle_crossterm(key_mod(KeyCode::Char('z'), KeyModifiers::CONTROL));
    assert_eq!(v.input.buffer(), "");
    v.handle_crossterm(key_mod(
        KeyCode::Char('Z'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    ));
    assert_eq!(v.input.buffer(), "ab");
    v.handle_crossterm(key_mod(KeyCode::Char('z'), KeyModifiers::CONTROL));
    assert_eq!(v.input.buffer(), "");
    v.handle_crossterm(key_mod(
        KeyCode::Char('z'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    ));
    assert_eq!(v.input.buffer(), "ab");
    v.handle_crossterm(key_mod(KeyCode::Char('z'), KeyModifiers::SUPER));
    assert_eq!(v.input.buffer(), "");
}

#[test]
fn unmapped_ctrl_char_is_not_inserted() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.handle_crossterm(key('x'));
    assert!(v
        .handle_crossterm(key_mod(KeyCode::Char('l'), KeyModifiers::CONTROL))
        .is_none());
    assert_eq!(v.input.buffer(), "x");
}

#[test]
fn at_src_opens_mention_file_list() {
    let (_dir, mut v) =
        mention_temp_view(&[("src/main.rs", "fn main() {}\n"), ("README.md", "hi\n")]);
    type_chars(&mut v, "@src");
    let _ = v.draw();
    assert!(v.input.mention_open());
    assert!(!v.input.overlay_open());
    assert!(!v.slash_card_open());
    assert!(
        buffer_has(&v, "src/main.rs"),
        "typing @src must open the file list\n{}",
        v.test_backend()
    );
    assert!(
        !buffer_has(&v, "README.md"),
        "filter must hide files that do not match src\n{}",
        v.test_backend()
    );
}

#[test]
fn quoted_completion_preserves_ranges_and_adjacent_instructions() {
    for (typed, expected) in [
        (
            r#"@"example.txt":3-8，请解释"#,
            r#"@"example.txt":3-8 ，请解释"#,
        ),
        (
            r#"@"example.txt":L3-L8,explain"#,
            r#"@"example.txt":L3-L8 ,explain"#,
        ),
        (r#"@"example.txt"explain"#, r#"@"example.txt" explain"#),
        (
            r#"@"design notes.txt":3-8,explain"#,
            r#"@"design notes.txt":3-8 ,explain"#,
        ),
    ] {
        let (_dir, mut v) =
            mention_temp_view(&[("example.txt", "text"), ("design notes.txt", "text")]);
        v.handle_crossterm(Event::Paste(typed.into()));
        v.handle_crossterm(key_code(KeyCode::Tab));
        assert_eq!(v.input.buffer(), expected, "{typed}");
        let Some(InputEvent::Line(submitted)) = v.handle_crossterm(key_enter()) else {
            panic!("expected a submitted message for {typed}");
        };
        assert_eq!(submitted, expected);
        if typed.contains(':') {
            let mention = protocol::file_mention::scan_mentions(&submitted)
                .next()
                .unwrap();
            assert_eq!(
                mention.lines,
                protocol::file_mention::MentionLines::Inclusive { start: 3, end: 8 }
            );
        }
    }
}

#[test]
fn appended_invalid_ranges_keep_the_draft_and_never_submit() {
    for suffix in [
        ":l3-l8",
        ": 3-8 explain",
        ":8-3",
        ":0",
        ":L3-",
        ":4294967296",
    ] {
        for paste in [true, false] {
            let (_dir, mut v) = mention_temp_view(&[("example.txt", "private contents")]);
            type_chars(&mut v, "@exam");
            v.handle_crossterm(key_code(KeyCode::Tab));
            v.handle_crossterm(key_code(KeyCode::Left));
            if paste {
                v.handle_crossterm(Event::Paste(suffix.into()));
            } else {
                type_chars(&mut v, suffix);
            }
            let draft = v.input.buffer().to_owned();
            assert!(draft.starts_with(r#"@"example.txt":"#), "{draft:?}");
            v.input.dismiss_mention();
            for event in [
                key_enter(),
                key_mod(KeyCode::Char('q'), KeyModifiers::CONTROL),
                key_mod(KeyCode::Char('o'), KeyModifiers::CONTROL),
            ] {
                assert_eq!(v.handle_crossterm(event), None, "{suffix}");
                assert_eq!(v.input.buffer(), draft);
                v.draw().unwrap();
                assert!(buffer_has(&v, "Invalid line range"), "{}", v.test_backend());
            }
        }
    }
}

fn excerpt_fixture() -> String {
    (1..=20).map(|i| format!("fixture-line-{i:02}\n")).collect()
}

async fn assert_only_excerpt(dir: &Path, submitted: String) {
    let has_instructions = submitted.contains("explain");
    let message = captured_mention_message(dir, submitted).await;
    assert_eq!(message.matches("<attached_file ").count(), 1, "{message}");
    assert!(
        message.contains(r#"<attached_file path="example.txt" lines="3-8">"#),
        "{message}"
    );
    if has_instructions {
        assert!(message.contains("explain"));
    }
    let lines: Vec<_> = message
        .lines()
        .filter(|line| line.starts_with("fixture-line-"))
        .collect();
    assert_eq!(
        lines,
        [
            "fixture-line-03",
            "fixture-line-04",
            "fixture-line-05",
            "fixture-line-06",
            "fixture-line-07",
            "fixture-line-08"
        ]
    );
}

#[tokio::test]
async fn appended_valid_ranges_survive_a_paste_split_and_keep_adjacent_text() {
    let contents = excerpt_fixture();
    for (prefix, paste) in [
        ("", ":3-8 explain"),
        (":", "3-8 explain"),
        (":3", "-8 explain"),
        (":L3", "-L8 explain"),
        (":3-", "8 explain"),
    ] {
        let (dir, mut v) = mention_temp_view(&[("example.txt", &contents)]);
        type_chars(&mut v, "@exam");
        v.handle_crossterm(key_code(KeyCode::Tab));
        v.handle_crossterm(key_code(KeyCode::Left));
        type_chars(&mut v, prefix);
        v.handle_crossterm(Event::Paste(paste.into()));
        let range_end = paste.split_once(' ').unwrap().0;
        let token = format!(r#"@"example.txt"{prefix}{range_end}"#);
        assert_eq!(v.input.file_ref_ranges(), [(0, token.len())]);
        let Some(InputEvent::Line(submitted)) = v.handle_crossterm(key_enter()) else {
            panic!("expected an excerpt request");
        };
        assert_eq!(submitted, format!("{token} explain "));
        assert_only_excerpt(dir.path(), submitted).await;
    }
}

#[test]
fn malformed_range_edits_never_submit_a_whole_file() {
    for (prefix, paste) in [
        ("", "：3-8 explain"),
        ("：L3-L8 explain", ""),
        ("", "：\u{ff2c}\u{ff13}\u{ff0d}\u{ff2c}\u{ff18} explain"),
        ("", ":8-3"),
        (":8", "-3 explain"),
        (":L8", "-L3 explain"),
    ] {
        let (_dir, mut v) = mention_temp_view(&[("example.txt", "private contents")]);
        type_chars(&mut v, "@exam");
        v.handle_crossterm(key_code(KeyCode::Tab));
        v.handle_crossterm(key_code(KeyCode::Left));
        type_chars(&mut v, prefix);
        if !paste.is_empty() {
            v.handle_crossterm(Event::Paste(paste.into()));
        }
        assert!(v.input.file_ref_ranges().is_empty(), "{prefix}{paste}");
        assert_invalid_range_draft(&mut v, &format!(r#"@"example.txt"{prefix}{paste} "#));
    }
}

fn assert_invalid_range_draft(v: &mut TuiView, draft: &str) {
    assert_eq!(v.input.buffer(), draft);
    assert_eq!(v.handle_crossterm(key_enter()), None, "{draft}");
    assert_eq!(v.input.buffer(), draft);
    v.draw().unwrap();
    assert!(buffer_has(v, "Invalid line range"), "{}", v.test_backend());
}

#[test]
fn fullwidth_range_is_rejected_before_and_after_dismissing_completion() {
    for token in [r#"@"example.txt"：3-8"#, "@example.txt：L3-L8"] {
        let (_dir, mut v) = mention_temp_view(&[("example.txt", "private contents")]);
        v.handle_crossterm(Event::Paste(token.into()));
        v.handle_crossterm(key_code(KeyCode::Tab));
        assert_eq!(v.input.buffer(), token);
        v.draw().unwrap();
        assert!(buffer_has(&v, "Invalid line range"), "{}", v.test_backend());
        v.handle_crossterm(key_code(KeyCode::Esc));
        assert_invalid_range_draft(&mut v, token);
    }
}

#[test]
fn yanking_a_malformed_range_rejoins_the_cut_verbatim() {
    for cut in ['u', 'k'] {
        let (_dir, mut v) = mention_temp_view(&[("example.txt", "private contents")]);
        type_chars(&mut v, "@exam");
        v.handle_crossterm(key_code(KeyCode::Tab));
        v.handle_crossterm(key_code(KeyCode::Left));
        v.handle_crossterm(Event::Paste(":l3-l8".into()));
        if cut == 'k' {
            v.handle_crossterm(key_code(KeyCode::Home));
            v.handle_crossterm(key_code(KeyCode::Right));
        }
        v.handle_crossterm(key_mod(KeyCode::Char(cut), KeyModifiers::CONTROL));
        v.handle_crossterm(key_mod(KeyCode::Char('y'), KeyModifiers::CONTROL));
        assert_invalid_range_draft(&mut v, r#"@"example.txt":l3-l8 "#);
    }
}

#[test]
fn deleting_the_last_range_colon_removes_the_unresolved_highlight() {
    let (_dir, mut v) = mention_temp_view(&[("example.txt", "private contents")]);
    type_chars(&mut v, "@exam");
    v.handle_crossterm(key_code(KeyCode::Tab));
    v.handle_crossterm(key_code(KeyCode::Left));
    v.handle_crossterm(Event::Paste(":l3-l8".into()));
    for code in [KeyCode::Home, KeyCode::Right, KeyCode::Delete] {
        v.handle_crossterm(key_code(code));
    }
    assert!(v.input.file_ref_ranges().is_empty());
    assert_invalid_range_draft(&mut v, r#"@"example.txt"l3-l8 "#);
    v.handle_crossterm(key_mod(KeyCode::Char('z'), KeyModifiers::CONTROL));
    assert_eq!(v.input.buffer(), r#"@"example.txt":l3-l8 "#);
    v.handle_crossterm(key_mod(KeyCode::Char('Z'), KeyModifiers::CONTROL));
    assert!(v.input.file_ref_ranges().is_empty());
    assert_invalid_range_draft(&mut v, r#"@"example.txt"l3-l8 "#);
}

#[tokio::test]
async fn deleting_the_completion_space_joins_the_range_through_undo_and_redo() {
    let contents = excerpt_fixture();
    for code in [KeyCode::Delete, KeyCode::Backspace] {
        let (dir, mut v) = mention_temp_view(&[("example.txt", &contents)]);
        type_chars(&mut v, "@exam");
        v.handle_crossterm(key_code(KeyCode::Tab));
        type_chars(&mut v, ":3-8");
        v.handle_crossterm(key_code(KeyCode::Home));
        v.handle_crossterm(key_code(KeyCode::Right));
        if code == KeyCode::Backspace {
            v.handle_crossterm(key_code(KeyCode::Right));
        }
        v.handle_crossterm(key_code(code));
        let token = r#"@"example.txt":3-8"#;
        assert_eq!(v.input.buffer(), token);
        assert_eq!(v.input.file_ref_ranges(), [(0, token.len())]);
        assert_eq!(v.input.cursor(), token.len());
        v.handle_crossterm(key_mod(KeyCode::Char('z'), KeyModifiers::CONTROL));
        assert_eq!(v.input.buffer(), r#"@"example.txt" :3-8"#);
        assert_eq!(v.input.file_ref_ranges(), [(0, r#"@"example.txt""#.len())]);
        v.handle_crossterm(key_mod(KeyCode::Char('Z'), KeyModifiers::CONTROL));
        assert_eq!(v.input.file_ref_ranges(), [(0, token.len())]);
        let Some(InputEvent::Line(submitted)) = v.handle_crossterm(key_enter()) else {
            panic!("expected an excerpt after removing the completion space");
        };
        assert_eq!(submitted, token);
        assert_only_excerpt(dir.path(), submitted).await;
    }
}

#[test]
fn deleting_the_completion_space_before_a_bad_range_keeps_the_draft() {
    let (_dir, mut v) = mention_temp_view(&[("example.txt", "private contents")]);
    type_chars(&mut v, "@exam");
    v.handle_crossterm(key_code(KeyCode::Tab));
    type_chars(&mut v, ":8-3 explain");
    for code in [KeyCode::Home, KeyCode::Right, KeyCode::Delete] {
        v.handle_crossterm(key_code(code));
    }
    assert_invalid_range_draft(&mut v, r#"@"example.txt":8-3 explain"#);
}

#[tokio::test]
async fn continued_mentions_submit_only_the_requested_lines() {
    let contents = excerpt_fixture();
    for token in [r#"@"example.txt":3-8"#, "@example.txt:L3-L8"] {
        let (dir, mut v) = mention_temp_view(&[("example.txt", &contents)]);
        v.handle_crossterm(Event::Paste(format!("{token}\\")));
        v.handle_crossterm(key_code(KeyCode::Esc));
        assert_eq!(v.handle_crossterm(key_enter()), None);
        assert_eq!(v.input.continuation_text(), Some(token));
        type_chars(&mut v, "explain");
        let Some(InputEvent::Line(submitted)) = v.handle_crossterm(key_enter()) else {
            panic!("expected a continued excerpt request");
        };
        assert_eq!(submitted, format!("{token}\nexplain"));
        assert_only_excerpt(dir.path(), submitted).await;
    }
}

#[test]
fn invalid_continued_mentions_remain_editable_across_image_boundaries() {
    for (token, image) in [
        ("@example.txt:8-3", false),
        ("@example.txt:8-3", true),
        (r#"@"example.txt":8-3"#, true),
    ] {
        let (_dir, mut v) = mention_temp_view(&[("example.txt", "private contents")]);
        if image {
            v.input
                .insert_image(protocol::ImageRef::path("/tmp/example.png"));
        }
        let draft = format!("{token}\\");
        v.handle_crossterm(Event::Paste(draft.clone()));
        v.handle_crossterm(key_code(KeyCode::Esc));
        let prefix = if image { "[Image #1]" } else { "" };
        assert_invalid_range_draft(&mut v, &format!("{prefix}{draft}"));
        assert!(!v.input.has_pending_continuation());
        assert_eq!(v.input.image_spans().len(), usize::from(image));
        // Keystrokes following the rejected Enter can already be queued.
        // They must not turn an invalid range into a different file name.
        type_chars(&mut v, "explain");
        assert_invalid_range_draft(&mut v, &format!("{prefix}{draft}explain"));
        assert_eq!(v.input.image_spans().len(), usize::from(image));
    }
}

#[test]
fn queue_edit_validates_the_literal_range_before_saving() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().unwrap().selected = 0;
    v.draw().unwrap();
    v.handle_crossterm(key('e'));
    let draft = r#"@"example.txt":3-8\"#;
    v.set_input(draft);
    assert_invalid_range_draft(&mut v, draft);
    assert!(v.editing_queue.is_some());
}

#[test]
fn invalid_quoted_range_cannot_expand_to_a_whole_file_on_completion() {
    for suffix in [":8-3", ":0", ":L3-", ":8-3,explain", ":4294967296"] {
        let (_dir, mut v) = mention_temp_view(&[("example.txt", "example")]);
        let draft = format!(r#"@"example.txt"{suffix}"#);
        v.handle_crossterm(Event::Paste(draft.clone()));
        v.handle_crossterm(key_code(KeyCode::Tab));
        assert_eq!(v.input.buffer(), draft);
        v.draw().unwrap();
        assert!(buffer_has(&v, "Invalid line range"), "{}", v.test_backend());
        assert_eq!(v.handle_crossterm(key_enter()), None);
        assert_eq!(v.input.buffer(), draft);
    }
}

#[test]
fn continuation_displays_the_whole_draft_and_keeps_slash_text_literal() {
    let mut v = TuiView::headless_for_test(80, 24);
    type_chars(&mut v, "pending draft\\");
    assert_eq!(v.handle_crossterm(key_enter()), None);
    type_chars(&mut v, "/he");
    v.draw().unwrap();
    assert!(
        buffer_has(&v, "pending draft") && buffer_has(&v, "/he"),
        "{}",
        v.test_backend()
    );
    assert!(!v.slash_card_open() && !buffer_has(&v, "Enter run"));
    assert!(buffer_has(&v, "Enter send"));
    let input = v.geometry.input_area;
    let x = input.x + 3;
    let parked = find_row(&v, "pending draft").unwrap();
    let editing = find_row(&v, "/he").unwrap();
    assert_eq!(v.input_hit(Position::new(x, parked)), None);
    assert_eq!(v.input_hit(Position::new(x + 1, editing)), Some(1));
    assert_eq!(
        v.input.preview_submission().unwrap().text,
        "pending draft\n/he"
    );
    assert_eq!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::Line("pending draft\n/he".into()))
    );
}

#[tokio::test]
async fn continuation_sends_changes_as_literal_text_after_an_image_or_plain_text() {
    for (prefix, with_image) in [("intro", false), ("", true), (" ", true), ("intro ", true)] {
        let (mut runtime, mut commands) = crate::session_ui_tests::runtime_with_mailbox();
        let mut v = TuiView::headless_for_test(80, 24);
        type_chars(&mut v, prefix);
        if with_image {
            assert!(v
                .input
                .insert_image(protocol::ImageRef::path("/tmp/shot.png")));
        }
        let first_line = v.input.buffer().to_owned();
        let images = v.input.image_spans().to_vec();
        v.handle_crossterm(key('\\'));
        assert_eq!(v.handle_crossterm(key_enter()), None);
        type_chars(&mut v, "/changes");
        v.draw().unwrap();
        assert!(!v.slash_card_open() && buffer_has(&v, "Enter send"));
        let preview = v.input.preview_submission().expect("continuation preview");
        let event = v
            .handle_crossterm(key_enter())
            .expect("submit continuation");
        runtime.dispatch_input(event, &mut v).await;
        let Ok(shell::SessionCommand::Prompt {
            text, image_spans, ..
        }) = commands.try_recv()
        else {
            panic!("expected a literal prompt after {first_line:?}");
        };
        assert_eq!(text, format!("{first_line}\n/changes"));
        assert_eq!(image_spans, images);
        assert_eq!(preview.text, text);
        assert_eq!(preview.image_spans, image_spans);
        assert!(crate::input::parse_tui_changes_command(&preview.command_text).is_none());
        assert!(!matches!(
            parse_input(&preview.command_text),
            ParsedInput::Slash(_)
        ));
    }
}

#[test]
fn repeat_enter_after_recall_or_completion_never_sends_the_draft() {
    let repeat = || {
        Event::Key(KeyEvent::new_with_kind(
            KeyCode::Enter,
            KeyModifiers::NONE,
            KeyEventKind::Repeat,
        ))
    };
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_user("old prompt");
    v.set_input("unsent draft");
    v.handle_crossterm(key_mod(KeyCode::Char('r'), KeyModifiers::CONTROL));
    assert_eq!(v.handle_crossterm(key_enter()), None);
    assert_eq!(v.handle_crossterm(repeat()), None);
    assert_eq!(v.input.buffer(), "old prompt");
    v.handle_crossterm(key_mod(KeyCode::Char('z'), KeyModifiers::CONTROL));
    assert_eq!(v.input.buffer(), "unsent draft");

    let (_dir, mut v) = mention_temp_view(&[("example.txt", "example")]);
    type_chars(&mut v, "@exam");
    assert_eq!(v.handle_crossterm(key_enter()), None);
    assert_eq!(v.handle_crossterm(repeat()), None);
    assert_eq!(v.input.buffer(), r#"@"example.txt" "#);
    assert_eq!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::Line(r#"@"example.txt" "#.into()))
    );
}

#[test]
fn quoted_mention_boundary_home_typing_keeps_the_submitted_file() {
    let (_dir, mut v) = mention_temp_view(&[("example.txt", "text")]);
    type_chars(&mut v, "@ex");
    v.handle_crossterm(key_code(KeyCode::Tab));
    let chip = r#"@"example.txt""#;
    assert_eq!(v.input.buffer(), format!("{chip} "));
    v.handle_crossterm(key_code(KeyCode::Home));
    let prefix = "请分析";
    type_chars(&mut v, prefix);
    assert_eq!(v.input.cursor(), prefix.len());
    let highlighted = v.input.file_ref_ranges();
    let Some(InputEvent::Line(submitted)) = v.handle_crossterm(key_enter()) else {
        panic!("expected a submitted message");
    };
    assert_eq!(submitted, format!("{prefix} {chip} "));
    let mention = protocol::file_mention::scan_mentions(&submitted)
        .next()
        .unwrap();
    assert_eq!(mention.path, "example.txt");
    assert_eq!(highlighted, vec![(mention.span.start, mention.span.end)]);
}

#[test]
fn quoted_mention_boundary_paste_after_range_keeps_the_submitted_lines() {
    let (_dir, mut v) = mention_temp_view(&[("example.txt", "text")]);
    let chip = r#"@"example.txt":3-8"#;
    v.handle_crossterm(Event::Paste(chip.into()));
    v.handle_crossterm(key_code(KeyCode::Tab));
    v.handle_crossterm(key_code(KeyCode::Left));
    assert_eq!(v.input.cursor(), chip.len());
    v.handle_crossterm(Event::Paste("explain this".into()));
    let highlighted = v.input.file_ref_ranges();
    let Some(InputEvent::Line(submitted)) = v.handle_crossterm(key_enter()) else {
        panic!("expected a submitted message");
    };
    assert_eq!(submitted, format!("{chip} explain this "));
    let mention = protocol::file_mention::scan_mentions(&submitted)
        .next()
        .unwrap();
    assert_eq!(mention.path, "example.txt");
    assert_eq!(
        mention.lines,
        protocol::file_mention::MentionLines::Inclusive { start: 3, end: 8 }
    );
    assert_eq!(highlighted, vec![(mention.span.start, mention.span.end)]);
}

async fn assert_highlighted_attachments(dir: &Path, v: &mut TuiView, files: &[(&str, &str)]) {
    let highlighted = v.input.file_ref_ranges();
    let layout = layout_with_refs(v.input.buffer(), 80, 1, &highlighted);
    let Some(InputEvent::Line(submitted)) = v.handle_crossterm(key_enter()) else {
        panic!("expected the edited draft to submit");
    };
    let resolved: Vec<_> = protocol::file_mention::scan_mentions(&submitted)
        .map(|mention| (mention.span.start, mention.span.end))
        .collect();
    assert_eq!(highlighted, resolved, "{submitted:?}");
    assert_eq!(highlighted.len(), files.len(), "{submitted:?}");
    let message = captured_mention_message(dir, submitted).await;
    assert_eq!(message.matches("<attached_file ").count(), files.len());
    for &(path, contents) in files {
        assert_fg_only(span_containing(&layout.lines[0], path), TOOL_PATH);
        let attachment = format!("<attached_file path=\"{path}\">\n{contents}\n</attached_file>");
        assert!(message.contains(&attachment), "{message}");
    }
}

#[tokio::test]
async fn deleting_a_separator_keeps_highlighted_files_attached() {
    let files = [("example.txt", "EXAMPLE_DATA"), ("other.txt", "OTHER_DATA")];
    for adjacent in [false, true] {
        for key in [KeyCode::Backspace, KeyCode::Delete] {
            let (dir, mut v) = mention_temp_view(&files);
            type_chars(&mut v, "intro @exam");
            v.handle_crossterm(key_code(KeyCode::Tab));
            if adjacent {
                type_chars(&mut v, "@oth");
                v.handle_crossterm(key_code(KeyCode::Tab));
            }
            let last = v.input.buffer().rfind('@').unwrap();
            v.input.place_cursor(if key == KeyCode::Backspace {
                last
            } else {
                last - 1
            });
            v.handle_crossterm(key_code(key));
            assert!(v.input.buffer().starts_with("intro "));
            let expected = if adjacent { &files[..] } else { &files[..1] };
            assert_highlighted_attachments(dir.path(), &mut v, expected).await;
        }
    }
}

#[tokio::test]
async fn cut_paste_and_undo_keep_highlighted_files_attached() {
    let files = [("example.txt", "EXAMPLE_DATA")];
    for edits in [0, 1, 2] {
        let (dir, mut v) = mention_temp_view(&files);
        v.handle_crossterm(Event::Paste("intro\n".into()));
        type_chars(&mut v, "@exam");
        v.handle_crossterm(key_code(KeyCode::Tab));
        v.input.place_cursor("intro".len());
        v.handle_crossterm(key_mod(KeyCode::Char('k'), KeyModifiers::CONTROL));
        if edits >= 1 {
            v.input.place_cursor(v.input.buffer().find('@').unwrap());
            v.handle_crossterm(Event::Paste("more".into()));
        }
        if edits == 2 {
            v.handle_crossterm(key_mod(KeyCode::Char('z'), KeyModifiers::CONTROL));
        }
        assert_eq!(v.input.buffer().contains("more"), edits == 1);
        assert_highlighted_attachments(dir.path(), &mut v, &files).await;
    }
}

#[test]
fn mention_tab_inserts_at_rel_path() {
    let (_dir, mut v) = mention_temp_view(&[("src/main.rs", "fn main() {}\n")]);
    type_chars(&mut v, "@src");
    v.handle_crossterm(key_code(KeyCode::Tab));
    assert_eq!(v.input.buffer(), "@\"src/main.rs\" ");
    assert!(!v.input.mention_open());
}

#[test]
fn mention_tab_accepts_fuzzy_subsequence() {
    let (_dir, mut v) = mention_temp_view(&[("src/Main.rs", "fn main() {}\n")]);
    type_chars(&mut v, "@mn");
    v.handle_crossterm(key_code(KeyCode::Tab));
    assert_eq!(v.input.buffer(), "@\"src/Main.rs\" ");
    assert!(!v.input.mention_open());
}

#[test]
fn mention_right_inserts_at_rel_path() {
    let (_dir, mut v) = mention_temp_view(&[("src/main.rs", "fn main() {}\n")]);
    type_chars(&mut v, "@src");
    assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
    assert_eq!(v.input.buffer(), "@\"src/main.rs\" ");
    assert!(!v.input.mention_open());
}

#[test]
fn mention_right_accepts_highlighted_row() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.stub_mention_listing(vec!["src/a.rs".into(), "src/b.rs".into()], false);
    type_chars(&mut v, "@");
    v.handle_crossterm(key_code(KeyCode::Down));
    assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
    assert_eq!(v.input.buffer(), "@\"src/b.rs\" ");
    assert!(!v.input.mention_open());
}

#[test]
fn mention_esc_leaves_typed_text() {
    let (_dir, mut v) = mention_temp_view(&[("src/main.rs", "fn main() {}\n")]);
    type_chars(&mut v, "@src");
    let _ = v.draw();
    assert!(buffer_has(&v, "src/main.rs"));
    v.handle_crossterm(key_code(KeyCode::Esc));
    assert_eq!(v.input.buffer(), "@src");
    assert!(!v.input.mention_open());
    let _ = v.draw();
    assert!(
        !buffer_has(&v, "src/main.rs"),
        "Esc must close the mention list and leave typed text\n{}",
        v.test_backend()
    );
    v.handle_crossterm(key_code(KeyCode::Backspace));
    assert_eq!(v.input.buffer(), "@sr");
}

#[test]
fn empty_input_up_stays_input_history() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.input.remember("previous prompt".into());
    assert!(v.input.is_empty());
    v.handle_crossterm(key_code(KeyCode::Up));
    assert_eq!(v.input.buffer(), "previous prompt");
    assert!(!v.input.mention_open());
}

#[test]
fn mention_dropdown_highlights_fuzzy_matches() {
    let paths = ["src/Main.rs", "src/Minor.rs"];
    let (_dir, mut v) =
        mention_temp_view(&[(paths[0], "fn main() {}\n"), (paths[1], "fn minor() {}\n")]);
    type_chars(&mut v, "@mn");
    for selected in 0..paths.len() {
        let _ = v.draw();
        let buf = v.test_backend().buffer();
        for (i, path) in paths.iter().enumerate() {
            let y = find_row(&v, path).expect("fuzzy match row");
            let mut matched = 0;
            for x in 0..buf.area().width {
                let cell = &buf[(x, y)];
                let ch = cell.symbol();
                if ch == " " || !path.contains(ch) {
                    continue;
                }
                let is_match = matches!(ch, "M" | "n");
                assert_eq!(
                    cell.fg,
                    rgb(if is_match { ACCENT_PRIMARY } else { FG }),
                    "file candidate {ch:?}\n{}",
                    v.test_backend()
                );
                assert_eq!(
                    cell.modifier.contains(Modifier::BOLD),
                    is_match,
                    "only matching characters should be bold: {ch:?}\n{}",
                    v.test_backend()
                );
                assert_eq!(
                    cell.bg,
                    rgb(if i == selected {
                        super::super::super::SLASH_SEL
                    } else {
                        BACKGROUND
                    }),
                    "selection background for {path}\n{}",
                    v.test_backend()
                );
                matched += usize::from(is_match);
            }
            assert_eq!(matched, 2, "expected bold M and n for {path}");
        }
        if selected + 1 < paths.len() {
            v.handle_crossterm(key_code(KeyCode::Down));
        }
    }
}

#[test]
fn mention_no_files_shows_dim_row() {
    let (_dir, mut v) = mention_temp_view(&[]);
    type_chars(&mut v, "@");
    let _ = v.draw();
    assert!(
        buffer_has(&v, "No matching files"),
        "empty workspace must show a No matching files row\n{}",
        v.test_backend()
    );
    let y = find_row(&v, "No matching files").expect("No matching files row");
    let buf = v.test_backend().buffer();
    let mut saw_dim = false;
    for x in 0..buf.area().width {
        let cell = &buf[(x, y)];
        if cell.symbol() != " " && cell.fg == rgb(DIM) {
            saw_dim = true;
            break;
        }
    }
    assert!(
        saw_dim,
        "No matching files row must be DIM\n{}",
        v.test_backend()
    );
}

#[test]
fn slash_scrollbar_leaves_gutter_instead_of_overwriting_text() {
    let entries: Vec<SkillSlashEntry> = (0..9)
        .map(|i| SkillSlashEntry {
            command: format!("/zzzz{i:02}"),
            help: "x".into(),
            tab: format!("/zzzz{i:02}"),
        })
        .collect();
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_skill_slash_entries(&entries);
    type_chars(&mut v, "/zzzz");
    v.draw().unwrap();
    let body = v.geometry.card_layout.as_ref().expect("slash card").body;
    assert!(
        (body.height as usize) < entries.len(),
        "need n > vis so the thumb has a gutter\n{}",
        v.test_backend()
    );
    let marker_cmd = format!("› {}", entries[0].command);
    let used = UnicodeWidthStr::width(marker_cmd.as_str());
    let budget = (body.width as usize).saturating_sub(used.saturating_add(1));
    let help = format!("{}中", "A".repeat(budget.saturating_sub(2)));
    let entries: Vec<SkillSlashEntry> = (0..9)
        .map(|i| SkillSlashEntry {
            command: format!("/zzzz{i:02}"),
            help: help.clone(),
            tab: format!("/zzzz{i:02}"),
        })
        .collect();
    v.set_skill_slash_entries(&entries);
    v.draw().unwrap();
    let gutter = card_body_gutter_cells(&v);
    assert!(
        gutter
            .iter()
            .any(|(sym, fg)| sym == "█" && *fg == rgb(SCROLLBAR_THUMB)),
        "slash card thumb must be the muted block\n{}",
        v.test_backend()
    );
    assert!(
        gutter.iter().all(|(sym, fg)| match sym.as_str() {
            "█" => *fg == rgb(SCROLLBAR_THUMB),
            " " => true,
            _ => false,
        }),
        "slash card scrollbar is a muted thumb on a blank track\n{}",
        v.test_backend()
    );
    let body = v.geometry.card_layout.as_ref().expect("slash card").body;
    let buf = v.test_backend().buffer();
    let thumb_row = gutter
        .iter()
        .position(|(sym, _)| sym == "█")
        .expect("thumb row");
    let thumb_cell = &buf[(body.right() - 1, body.y.saturating_add(thumb_row as u16))];
    assert_eq!(thumb_cell.bg, rgb(SCROLLBAR_THUMB));
    let track_row = gutter
        .iter()
        .position(|(sym, _)| sym == " ")
        .expect("track row");
    let track_cell = &buf[(body.right() - 1, body.y.saturating_add(track_row as u16))];
    assert_eq!(track_cell.bg, rgb(BACKGROUND));
    let y = find_row(&v, "/zzzz00").expect("slash row");
    let buf = v.test_backend().buffer();
    assert_ne!(
        buf[(body.right() - 2, y)].symbol(),
        "中",
        "scrollbar must not overwrite the last content column\n{}",
        v.test_backend()
    );
}

#[test]
fn mention_scrollbar_when_more_than_eight_files() {
    let files: Vec<(String, String)> = (0..9).map(|i| (format!("f{i}.rs"), "x\n".into())).collect();
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(n, c)| (n.as_str(), c.as_str()))
        .collect();
    let (_dir, mut v) = mention_temp_view(&files);
    type_chars(&mut v, "@");
    let _ = v.draw();
    let gutter = card_body_gutter_cells(&v);
    assert_eq!(gutter.len(), MAX_BODY_ROWS);
    assert!(
        gutter
            .iter()
            .any(|(sym, fg)| sym == "█" && *fg == rgb(SCROLLBAR_THUMB)),
        "mention card must paint a muted scrollbar when n > 8\n{}",
        v.test_backend()
    );
    assert_eq!(
        gutter[0].1,
        rgb(SCROLLBAR_THUMB),
        "thumb starts at the top when selected=0\n{}",
        v.test_backend()
    );
}

#[test]
fn mention_list_rebuilds_on_open_not_keystroke() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/main.rs"), "fn main() {}\n").unwrap();
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_header(None, dir.path());
    type_chars(&mut v, "@src");
    let _ = v.draw();
    assert!(buffer_has(&v, "src/main.rs"));
    std::fs::write(dir.path().join("src/other.rs"), "other\n").unwrap();
    type_chars(&mut v, "/m");
    let _ = v.draw();
    assert!(
        !buffer_has(&v, "src/other.rs"),
        "filtering must not rescan the workspace\n{}",
        v.test_backend()
    );
    v.handle_crossterm(key_code(KeyCode::Esc));
    v.clear_input();
    type_chars(&mut v, "@src");
    let _ = v.draw();
    assert!(
        buffer_has(&v, "src/other.rs"),
        "reopening the overlay must rescan\n{}",
        v.test_backend()
    );
}

#[test]
fn input_layout_does_not_paint_unselected_at_tokens() {
    for buf in ["@对吧", "@src/main.rs", "see @src"] {
        let layout = layout_with_refs(buf, 40, 1, &[]);
        assert!(
            layout
                .lines
                .iter()
                .flat_map(|line| &line.spans)
                .all(|span| span.style.fg != Some(rgb(TOOL_PATH))),
            "{buf} {layout:?}"
        );
        assert_no_input_focus_bg(&layout);
    }
}

#[test]
fn input_layout_paints_mention_tokens() {
    let buf = "@src/main.rs";
    let layout = layout_with_refs(buf, 40, 1, &[(0, buf.len())]);
    let line = &layout.lines[0];
    assert_fg_only(span_containing(line, "@"), DIM);
    assert_fg_only(span_containing(line, "src/main.rs"), TOOL_PATH);
    assert_no_input_focus_bg(&layout);
    let prefix = line
        .spans
        .iter()
        .find(|span| span.content.contains('›'))
        .expect("prefix");
    assert_ne!(prefix.style.fg, Some(rgb(TOOL_PATH)), "{prefix:?}");
}

#[test]
fn input_layout_paints_mention_surrounded_by_plain_text() {
    let buf = "see @src/a.rs x";
    let refs = [(4, 4 + "@src/a.rs".len())];
    let layout = layout_with_refs(buf, 40, 1, &refs);
    let line = &layout.lines[0];
    let see = span_containing(line, "see");
    assert_ne!(see.style.fg, Some(rgb(TOOL_PATH)), "{see:?}");
    assert_ne!(see.style.fg, Some(rgb(DIM)), "{see:?}");
    assert_fg_only(span_containing(line, "@"), DIM);
    assert_fg_only(span_containing(line, "src/a.rs"), TOOL_PATH);
    let tail = span_containing(line, " x");
    assert_ne!(tail.style.fg, Some(rgb(TOOL_PATH)), "{tail:?}");
    assert_no_input_focus_bg(&layout);
}

#[test]
fn input_layout_paints_two_mention_chips() {
    let buf = "@a.rs @b.rs";
    let layout = layout_with_refs(buf, 40, 1, &[(0, 5), (6, 11)]);
    let line = &layout.lines[0];
    assert_fg_only(span_containing(line, "a.rs"), TOOL_PATH);
    assert_fg_only(span_containing(line, "b.rs"), TOOL_PATH);
    let gap = line
        .spans
        .iter()
        .find(|span| span.content == " ")
        .expect("space between chips");
    assert_ne!(gap.style.fg, Some(rgb(TOOL_PATH)), "{gap:?}");
    assert_no_input_focus_bg(&layout);
}

#[test]
fn input_layout_paints_mention_line_range() {
    let buf = "@src/main.rs:2-3";
    let layout = layout_with_refs(buf, 40, 1, &[(0, buf.len())]);
    let line = &layout.lines[0];
    assert_fg_only(span_containing(line, "@"), DIM);
    assert_fg_only(span_containing(line, "src/main.rs"), TOOL_PATH);
    assert_fg_only(span_containing(line, ":"), DIM);
    assert_fg_only(span_containing(line, "2-3"), TOOL_NUMBER);
    assert_no_input_focus_bg(&layout);
}

#[test]
fn input_layout_keeps_partial_range_as_path() {
    let buf = "@src/main.rs:10-";
    let layout = layout_with_refs(buf, 40, 1, &[(0, buf.len())]);
    let line = &layout.lines[0];
    assert_fg_only(span_containing(line, "src/main.rs:10-"), TOOL_PATH);
    assert!(
        line.spans
            .iter()
            .all(|span| span.style.fg != Some(rgb(TOOL_NUMBER))),
        "{line:?}"
    );
    assert_no_input_focus_bg(&layout);
}

#[test]
fn input_layout_keeps_mention_path_color_when_wrapped() {
    let buf = "@src/main.rs";
    // Grapheme wrap reserves a caret row when the last content row is full,
    // so max_rows must be 3 to keep both wrapped lines in the viewport.
    let layout = layout_with_refs(buf, 8, 3, &[(0, buf.len())]);
    assert_eq!(line_text(&layout.lines[0]), "› @src/m");
    assert_eq!(line_text(&layout.lines[1]), "  ain.rs");
    assert_fg_only(span_containing(&layout.lines[0], "@"), DIM);
    assert_fg_only(span_containing(&layout.lines[0], "src/m"), TOOL_PATH);
    assert_fg_only(span_containing(&layout.lines[1], "ain.rs"), TOOL_PATH);
    assert_no_input_focus_bg(&layout);
}

#[test]
fn input_layout_does_not_paint_embedded_at() {
    let buf = "foo@bar";
    let layout = layout_with_refs(buf, 40, 1, &[]);
    let line = &layout.lines[0];
    assert!(
        line.spans
            .iter()
            .all(|span| span.style.fg != Some(rgb(TOOL_PATH))),
        "{line:?}"
    );
    assert_no_input_focus_bg(&layout);
}

#[test]
fn input_layout_paints_completed_slash_command() {
    let mut box_ = InputBox::default();
    for c in "/res".chars() {
        box_.insert(c);
    }
    box_.tab_complete();
    let buf = box_.buffer().to_string();
    let layout = layout_input(
        ThemePreference::Oscura,
        &buf,
        box_.cursor(),
        40,
        1,
        "",
        &[],
        box_.slash_paint_range(),
        &[],
    );
    let line = &layout.lines[0];
    assert_fg_only(span_containing(line, "/resume"), ACCENT_PRIMARY);
    let space = line
        .spans
        .iter()
        .find(|span| span.content == " ")
        .expect("trailing space after command");
    assert_ne!(space.style.fg, Some(rgb(ACCENT_PRIMARY)), "{space:?}");
    assert_no_input_focus_bg(&layout);
}

#[test]
fn input_layout_paints_completed_file_ref_from_input_box() {
    let mut box_ = InputBox::default();
    box_.insert_str("@src");
    box_.complete_mention("src/main.rs");
    let buf = box_.buffer().to_string();
    let refs = box_.file_ref_ranges();
    let layout = layout_input(
        ThemePreference::Oscura,
        &buf,
        buf.len(),
        40,
        1,
        "",
        &refs,
        None,
        &[],
    );
    assert_fg_only(span_containing(&layout.lines[0], "src/main.rs"), TOOL_PATH);
    box_.clear();
    box_.insert_str("@对吧");
    let buf = box_.buffer().to_string();
    let layout = layout_input(
        ThemePreference::Oscura,
        &buf,
        buf.len(),
        40,
        1,
        "",
        &box_.file_ref_ranges(),
        None,
        &[],
    );
    assert!(
        layout
            .lines
            .iter()
            .flat_map(|line| &line.spans)
            .all(|span| span.style.fg != Some(rgb(TOOL_PATH))),
        "{layout:?}"
    );
}

#[test]
fn mention_enter_inserts_at_rel_path() {
    let (_dir, mut v) = mention_temp_view(&[("src/main.rs", "fn main() {}\n")]);
    type_chars(&mut v, "@src");
    assert!(v.handle_crossterm(key_enter()).is_none());
    assert_eq!(v.input.buffer(), "@\"src/main.rs\" ");
}

#[test]
fn mention_truncation_toasts_once_per_open() {
    use crate::tui::file_mentions::MAX_MENTION_CANDIDATES;

    let mut v = TuiView::headless_for_test(80, 24);
    let files: Vec<String> = (0..30).map(|i| format!("src/file_{i:02}.rs")).collect();
    v.stub_mention_listing(files, true);
    type_chars(&mut v, "@");
    let _ = v.draw();
    assert!(
        !buffer_has(&v, "file list truncated"),
        "async bounded completion must not emit truncation toast\n{}",
        v.test_backend()
    );
    assert!(v.toast.is_none());
    assert_eq!(v.mention_hits.len(), MAX_MENTION_CANDIDATES);
    type_chars(&mut v, "src");
    let _ = v.draw();
    assert!(
        !buffer_has(&v, "file list truncated"),
        "filtering must not emit truncation toast\n{}",
        v.test_backend()
    );
    assert_eq!(v.mention_hits.len(), MAX_MENTION_CANDIDATES);
    v.handle_crossterm(key_code(KeyCode::Esc));
    v.clear_input();
    type_chars(&mut v, "@");
    let _ = v.draw();
    assert!(
        !buffer_has(&v, "file list truncated"),
        "reopening must not emit truncation toast\n{}",
        v.test_backend()
    );
    assert_eq!(v.mention_hits.len(), MAX_MENTION_CANDIDATES);
}

#[test]
fn mention_outside_click_is_not_swallowed() {
    let (_dir, mut v) = mention_temp_view(&[("src/main.rs", "fn main() {}\n")]);
    seed_clickable_bash(&mut v);
    type_chars(&mut v, "@src");
    let _ = v.draw();
    assert!(v.input.mention_open());
    assert!(!v.modal_overlay_open());
    let card = v.geometry.card_layout.as_ref().expect("mention card").outer;
    let (col, row) = v
        .geometry
        .header_hits
        .first()
        .map(|(_, rect)| (rect.x, rect.y))
        .expect("tool header hit");
    assert!(
        row < card.y,
        "click target must be above the mention card ({row} < {})",
        card.y
    );
    let y = find_row(&v, "help-click-target").expect("transcript target");
    let text = buffer_row(&v, y);
    let x = UnicodeWidthStr::width(&text[..text.find("help-click-target").unwrap()]) as u16;
    v.begin_text_selection(x, y);
    assert!(
        v.text_selection.is_some(),
        "transcript drag must work while mention is open\n{}",
        v.test_backend()
    );

    let id = v.transcript.entries()[0].id();
    assert!(matches!(
        v.transcript.entry(id),
        Some(TranscriptEntry::Tool {
            collapsed: false,
            ..
        })
    ));
    assert!(v.handle_crossterm(mouse_down(col, row)).is_none());
    assert_eq!(v.focus, Focus::Scrollback);
    assert!(v.selection.is_some());
    assert!(v.handle_crossterm(mouse_up(col, row)).is_none());
    assert!(
        matches!(
            v.transcript.entry(id),
            Some(TranscriptEntry::Tool {
                collapsed: false,
                ..
            })
        ),
        "unselected header click must not collapse while mention is open"
    );
    assert!(v.handle_crossterm(mouse_down(col, row)).is_none());
    assert!(v.handle_crossterm(mouse_up(col, row)).is_none());
    assert!(
        matches!(
            v.transcript.entry(id),
            Some(TranscriptEntry::Tool {
                collapsed: true,
                ..
            })
        ),
        "second click on the selected header still toggles while mention is open"
    );

    let input = v.geometry.input_area;
    assert!(v.handle_crossterm(mouse_down(input.x, input.y)).is_none());
    assert_eq!(v.focus, Focus::Input);
    assert!(v.input.mention_open());
}

#[test]
fn mention_in_card_click_accepts() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.stub_mention_listing(vec!["src/a.rs".into(), "src/b.rs".into()], false);
    type_chars(&mut v, "@");
    let _ = v.draw();
    assert!(v.input.mention_open());
    assert_eq!(v.input.mention_index(2), 0);
    let rect = v
        .geometry
        .card_layout
        .as_ref()
        .expect("mention card")
        .row_hits
        .get(1)
        .map(|(_, rect)| *rect)
        .expect("second mention row");
    assert!(v.handle_crossterm(mouse_down(rect.x, rect.y)).is_none());
    assert_eq!(v.input.buffer(), "@\"src/b.rs\" ");
    assert!(!v.input.mention_open());
}

#[test]
fn mention_history_recall_does_not_steal_arrows() {
    let (_dir, mut v) = mention_temp_view(&[("src/main.rs", "fn main() {}\n")]);
    v.input.remember("first @src".into());
    v.input.remember("second".into());
    v.handle_crossterm(key_code(KeyCode::Up));
    assert_eq!(v.input.buffer(), "second");
    v.handle_crossterm(key_code(KeyCode::Up));
    assert_eq!(v.input.buffer(), "first @src");
    assert!(!v.input.mention_open());
    let _ = v.draw();
    assert!(
        !buffer_has(&v, "src/main.rs"),
        "recalling history must not reopen the mention list\n{}",
        v.test_backend()
    );
    v.handle_crossterm(key_code(KeyCode::Down));
    assert_eq!(v.input.buffer(), "second");
}

#[test]
fn unmatched_mention_saves_queue_edit_without_submitting_a_copy() {
    let (_dir, mut v) = mention_temp_view(&[("src/main.rs", "")]);
    seed_two_queued(&mut v);
    v.set_input("old draft");
    assert!(v.begin_queue_edit("b".into()));
    type_chars(&mut v, " @zzxyz");
    v.draw().unwrap();
    assert!(buffer_has(&v, "No matching files"));
    let expected = v.input.buffer().to_owned();
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::QueueEdit {prompt_id, text, then: QueueEditThen::None, ..})
            if prompt_id == "b" && text == expected
    ));
    assert!(v.editing_queue.is_none());
    assert_eq!(v.input.buffer(), "old draft");
}

#[test]
fn mention_enter_with_no_matches_submits() {
    let (_dir, mut v) = mention_temp_view(&[("src/main.rs", "fn main() {}\n")]);
    type_chars(&mut v, "@someone");
    let _ = v.draw();
    assert!(v.input.mention_open());
    assert!(
        buffer_has(&v, "No matching files"),
        "unmatched filter must show No matching files\n{}",
        v.test_backend()
    );
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::Line(ref line)) if line == "@someone"
    ));
}

#[test]
fn mention_right_with_no_matches_does_not_complete() {
    let (_dir, mut v) = mention_temp_view(&[("src/main.rs", "fn main() {}\n")]);
    type_chars(&mut v, "@someone");
    let _ = v.draw();
    assert!(v.input.mention_open());
    assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
    assert_eq!(v.input.buffer(), "@someone");
    assert!(v.input.mention_open());
}

#[test]
fn completed_slash_command_paints_primary_accent_in_composer() {
    let mut v = TuiView::headless_for_test(80, 24);
    for ch in "/res".chars() {
        v.handle_crossterm(key(ch));
    }
    v.handle_crossterm(key_code(KeyCode::Tab));
    assert_eq!(v.input.buffer(), "/resume ");
    let _ = v.draw();
    assert!(
        !buffer_has(&v, "Commands"),
        "completed command must close the slash card\n{}",
        v.test_backend()
    );
    let row = find_row(&v, "/resume").expect("completed /resume in composer");
    let text = buffer_row(&v, row);
    let command_x = text.find("/resume").expect("command column") as u16;
    let buffer = v.test_backend().buffer();
    assert_eq!(buffer[(command_x, row)].fg, rgb(ACCENT_PRIMARY));
    assert_eq!(buffer[(command_x + 1, row)].fg, rgb(ACCENT_PRIMARY));
    let space_x = command_x + "/resume".len() as u16;
    assert_ne!(
        buffer[(space_x, row)].fg,
        rgb(ACCENT_PRIMARY),
        "trailing space must stay default: {:?}",
        buffer[(space_x, row)].fg
    );
}

#[test]
fn slash_fuzzy_accept_edits_and_argument_ghost() {
    let mut v = TuiView::headless_for_test(80, 24);
    for ch in "/pm".chars() {
        v.handle_crossterm(key(ch));
    }
    let _ = v.draw();
    assert!(buffer_has(&v, "/permissions"), "{}", v.test_backend());
    v.clear_input();
    for ch in "/permissions ".chars() {
        v.handle_crossterm(key(ch));
    }
    let _ = v.draw();
    assert_eq!(v.input.buffer(), "/permissions ");
    assert!(
        (0..v.test_backend().buffer().area().height).any(|y| {
            let row = buffer_row(&v, y);
            row.contains("/permissions [default|accept-edits|auto|always-approve]")
        }),
        "permissions ghost missing\n{}",
        v.test_backend()
    );
    v.clear_input();
    for ch in "/comp".chars() {
        v.handle_crossterm(key(ch));
    }
    let _ = v.draw();
    assert_eq!(v.input.buffer(), "/comp");
    assert!(
        (0..v.test_backend().buffer().area().height).any(|y| {
            let row = buffer_row(&v, y);
            row.contains("/compact compaction instructions") && !row.contains("conversation")
        }),
        "ghost missing\n{}",
        v.test_backend()
    );
}

#[test]
fn focused_esc_unfocuses_and_keeps_list() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    let _ = v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    let pane = v.overlays.queue.as_ref().expect("list stays");
    assert!(!pane.focused);
    assert!(!v.modal_overlay_open());
    let _ = v.draw();
    assert!(buffer_has(&v, "≡ Queued 2"), "{}", v.test_backend());
    assert!(buffer_has(&v, "↑ to review"), "{}", v.test_backend());
    assert!(v.handle_crossterm(key('x')).is_none());
    assert_eq!(v.input.buffer(), "x");
}

#[test]
fn empty_ctrl_enter_keeps_parked_image_continuation() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    assert!(v
        .input
        .insert_image(protocol::ImageRef::path("/tmp/shot.png")));
    v.handle_crossterm(key('\\'));
    assert!(
        v.handle_crossterm(key_enter()).is_none(),
        "backslash Enter parks the continuation"
    );
    assert_eq!(v.input.buffer(), "");
    let event = v.handle_crossterm(key_mod(KeyCode::Enter, KeyModifiers::CONTROL));
    assert!(
        event.is_none(),
        "empty Ctrl+Enter must keep the parked continuation, not send the queue head: {event:?}"
    );
    let submitted = v.handle_crossterm(key_enter());
    match submitted {
        Some(InputEvent::ComposerSubmit(submission)) => {
            assert!(
                submission.text.contains("[Image #1]"),
                "{}",
                submission.text
            );
            assert_eq!(submission.image_spans.len(), 1);
            assert_eq!(
                submission.image_spans[0].image,
                protocol::ImageRef::path("/tmp/shot.png")
            );
        }
        other => panic!("plain Enter should submit the parked image continuation: {other:?}"),
    }
}

#[test]
fn focused_down_on_last_row_returns_to_composer() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    let _ = v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 1;
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert!(
        v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused),
        "Down off the last row must unfocus, not hide"
    );
    assert!(v.handle_crossterm(key('z')).is_none());
    assert_eq!(v.input.buffer(), "z");
}

#[test]
fn edit_enter_saves_in_place_and_restores_stash() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    v.set_input("old draft");
    v.draw().unwrap();
    let _ = v.handle_crossterm(key('e'));
    v.set_input("edited-a");
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::QueueEdit { prompt_id, text, image_spans, then: QueueEditThen::None })
            if prompt_id == "a" && text == "edited-a" && image_spans.is_empty()
    ));
    assert_eq!(v.input.buffer(), "old draft");
    assert!(v.editing_queue.is_none());
}

#[test]
fn queue_edit_restores_an_exact_file_mention_next_to_an_image() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_input("old draft");
    let token = r#"@"docs/design notes.md":L3-L8"#;
    let placeholder = "[Image #1]";
    let span = protocol::ImageSpan {
        id: "queued-image".into(),
        start: 0,
        end: placeholder.len(),
        placeholder: placeholder.into(),
        image: protocol::ImageRef::path("/tmp/queued.png"),
    };
    let draft = format!("{placeholder}{token}");
    open_row_for_edit(&mut v, queue_row_with_span(&draft, span.clone()));
    v.draw().unwrap();
    v.handle_crossterm(key('e'));
    assert_eq!(v.input.file_ref_ranges(), vec![(span.end, draft.len())]);
    assert_eq!(v.input.image_spans(), std::slice::from_ref(&span));
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::QueueEdit { prompt_id, text, image_spans, then: QueueEditThen::None })
            if prompt_id == "a" && text == draft && image_spans == [span]
    ));
    assert_eq!(v.input.buffer(), "old draft");
}

#[test]
fn edit_empty_enter_is_noop() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    v.draw().unwrap();
    let _ = v.handle_crossterm(key('e'));
    v.set_input("   ");
    assert!(v.handle_crossterm(key_enter()).is_none());
    assert!(v.editing_queue.is_some());
}

#[test]
fn focused_click_composer_unfocuses() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    let _ = v.draw();
    let input = v.geometry.input_area;
    assert!(v
        .handle_crossterm(mouse_down(input.x + 2, input.y + 1))
        .is_none());
    assert!(v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused));
    assert_eq!(v.focus, Focus::Input);
    assert!(v.input.is_empty(), "click must not insert");
}

#[test]
fn slash_completion_explains_navigation_completion_and_dismissal() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_model("gpt-5");
    v.handle_crossterm(key('/'));
    let _ = v.draw();
    assert!(v.slash_card_open());
    assert_eq!(
        buffer_row(&v, footer_row(&v)).trim(),
        "↑/↓ select · Tab complete · Enter run · Esc close"
    );
    assert!(matches!(
        v.handle_crossterm(key_code(KeyCode::Enter)),
        Some(InputEvent::Line(line)) if line == "/help"
    ));
}

#[test]
fn slash_menu_prioritizes_session_commands_and_scrolls_on_short_screens() {
    let mut v = TuiView::headless_for_test(52, 18);
    v.echo_user("Review this change");
    v.handle_crossterm(key('/'));
    v.draw().unwrap();
    let card = v.geometry.card_layout.as_ref().expect("commands");
    assert!((4..=5).contains(&card.body.height));
    assert!(card.outer.height <= 7);
    for command in ["/help", "/new", "/resume", "/model"] {
        assert!(buffer_has(&v, command), "{command}\n{}", v.test_backend());
    }

    let initial_end = card.row_hits.last().unwrap().0;
    for _ in 0..=initial_end {
        v.handle_crossterm(key_code(KeyCode::Down));
    }
    v.draw().unwrap();
    let selected = v.input.slash_index();
    assert!(selected > initial_end);
    assert!(v
        .geometry
        .card_layout
        .as_ref()
        .unwrap()
        .row_hits
        .iter()
        .any(|(idx, _)| *idx == selected));
    v.handle_crossterm(key_code(KeyCode::Esc));
    assert!(!v.slash_card_open());
}

#[test]
fn mention_footer_says_enter_inserts() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_model("gpt-5");
    v.stub_mention_listing(vec!["src/a.rs".into()], false);
    type_chars(&mut v, "@a");
    let _ = v.draw();
    assert!(v.mention_card_open(), "fixture must open the mention card");
    assert!(
        buffer_has(&v, "Enter insert"),
        "mention footer explains Enter insertion\n{}",
        v.test_backend()
    );
    assert!(
        !buffer_row(&v, footer_row(&v)).contains("→")
            && !buffer_row(&v, footer_row(&v)).contains("Tab"),
        "mention footer must not repeat equivalent insertion keys\n{}",
        v.test_backend()
    );
    assert!(
        !buffer_has(&v, "Enter submit"),
        "mention Enter must not look like submit\n{}",
        v.test_backend()
    );
}

#[test]
fn replace_pending_enter_toasts_and_keeps_draft() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_session_replace_pending(true);
    assert!(v.handle_crossterm(key('h')).is_none());
    assert!(v.handle_crossterm(key('i')).is_none());
    assert!(
        v.handle_crossterm(key_enter()).is_none(),
        "Enter during replace_pending must not submit"
    );
    assert!(!v.input_is_empty(), "draft must remain editable");
    v.tick(Instant::now());
    assert!(
        (0..v.test_backend().buffer().area().height)
            .any(|y| buffer_row(&v, y).contains("session operation in progress")),
        "Enter must toast while replacement is pending\n{}",
        v.test_backend()
    );
    assert!(v
        .handle_crossterm(key_mod(KeyCode::Enter, KeyModifiers::SHIFT))
        .is_none());
    assert!(!v.input_is_empty());
}

#[test]
fn shift_enter_inserts_newline_and_plain_enter_submits() {
    let mut v = TuiView::headless_for_test(80, 24);
    assert!(v.handle_crossterm(Event::Paste("hello".into())).is_none());
    assert!(!v.input_is_empty());
    assert!(v
        .handle_crossterm(key_mod(KeyCode::Enter, KeyModifiers::SHIFT))
        .is_none());
    assert!(v.handle_crossterm(Event::Paste("world".into())).is_none());
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::Line(s)) if s == "hello\nworld"
    ));
}

#[test]
fn paste_preserves_newlines() {
    let mut v = TuiView::headless_for_test(80, 24);
    assert!(v
        .handle_crossterm(Event::Paste("hello\nworld".into()))
        .is_none());
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::Line(s)) if s == "hello\nworld"
    ));
}

#[test]
fn input_layout_wraps_multiline_text_and_keeps_cursor_visible() {
    let layout = layout_input(
        ThemePreference::Oscura,
        "abcd\n你efgh",
        "abcd\n你efgh".len(),
        6,
        2,
        "",
        &[],
        None,
        &[],
    );
    let lines: Vec<String> = layout
        .lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<Vec<_>>()
                .concat()
        })
        .collect();
    assert_eq!(lines, vec!["  你ef", "  gh"]);
    assert_eq!((layout.cursor_row, layout.cursor_col), (1, 4));
}

#[test]
fn unchanged_terminal_events_do_not_redraw_but_input_does() {
    let mut v = TuiView::headless_for_test(40, 10);
    v.draw().expect("initial draw");
    let baseline = v.draw_count;

    let release = Event::Key(KeyEvent::new_with_kind(
        KeyCode::Char('x'),
        KeyModifiers::NONE,
        KeyEventKind::Release,
    ));
    assert!(crate::session_ui::TerminalEvents::handle_terminal(&mut v, release).is_none());
    assert!(crate::session_ui::TerminalEvents::handle_terminal(&mut v, mouse_move(2, 2)).is_none());
    assert_eq!(v.draw_count, baseline);

    assert!(crate::session_ui::TerminalEvents::handle_terminal(&mut v, key('x')).is_none());
    assert_eq!(v.draw_count, baseline + 1);
    assert_eq!(v.input.buffer(), "x");
}

#[test]
fn active_turn_shows_status_above_input_and_idle_hides_it() {
    let mut v = TuiView::headless_for_test(80, 12);
    let started = Instant::now();
    v.tick(started);

    v.begin_turn();
    v.tick(started);
    let (_, status) = row_above_input(&v);
    assert!(
        status.contains("Waiting for response…"),
        "missing active status above input: {status:?}\n{}",
        v.test_backend()
    );

    v.apply_event(&SessionEvent::TurnEnded {
        prompt_id: "p1".into(),
        outcome: shell::TurnOutcome::Completed {
            final_text: String::new(),
        },
    });
    v.tick(started);
    assert!(
        !(0..v.test_backend().buffer().area().height)
            .any(|y| buffer_row(&v, y).contains("Waiting for response…")),
        "idle view must hide the status row\n{}",
        v.test_backend()
    );
}

#[test]
fn edit_headers_keep_running_and_failed_suffixes() {
    let mut running = TuiView::headless_for_test(80, 24);
    running.apply_event(&SessionEvent::ToolStarted {
        call_id: "e1".into(),
        name: "edit_file".into(),
        summary: "progress.md".into(),
        display: None,
    });
    running.draw().expect("draw running edit");
    let header = buffer_row(&running, find_row(&running, "Edit").expect("edit"));
    assert!(
        header.contains("running"),
        "non-bash tools keep the running suffix\n{}",
        running.test_backend()
    );

    let mut failed = TuiView::headless_for_test(80, 24);
    failed.apply_event(&SessionEvent::ToolStarted {
        call_id: "e1".into(),
        name: "edit_file".into(),
        summary: "secret.rs".into(),
        display: None,
    });
    failed.apply_event(&SessionEvent::ToolFinished {
        call_id: "e1".into(),
        name: "edit_file".into(),
        ok: false,
        outcome: InvocationOutcome::Failed,
        summary: "secret.rs".into(),
        preview: String::new(),
        preview_truncated: false,
        display: None,
    });
    failed.draw().expect("draw failed edit");
    let header = buffer_row(&failed, find_row(&failed, "Edit").expect("edit"));
    assert!(
        header.contains("failed"),
        "non-bash tools keep the failed suffix\n{}",
        failed.test_backend()
    );
}

#[test]
fn expanded_edit_header_stays_bright_until_collapsed() {
    let mut edit = TuiView::headless_for_test(100, 24);
    edit.apply_event(&SessionEvent::ToolStarted {
        call_id: "e1".into(),
        name: "edit_file".into(),
        summary: "crates/tandrio/src/tui/transcript.rs".into(),
        display: None,
    });
    edit.apply_event(&SessionEvent::ToolFinished {
        call_id: "e1".into(),
        name: "edit_file".into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: "crates/tandrio/src/tui/transcript.rs".into(),
        preview: String::new(),
        preview_truncated: false,
        display: Some(tools::ToolDisplayData::Edit(tools::EditDisplay {
            path: "crates/tandrio/src/tui/transcript.rs".into(),
            kind: tools::EditKind::Update,
            prior_existence_unknown: false,
            hunks: Vec::new(),
            additions: 1,
            deletions: 0,
            line_count: None,
            preview: None,
        })),
    });
    edit.draw().expect("draw expanded edit");
    let y = find_row(&edit, "transcript.rs").expect("expanded path");
    assert_eq!(fg_of_text(&edit, y, "Edit"), rgb(FG));
    assert_eq!(fg_of_text(&edit, y, "transcript.rs"), rgb(TOOL_PATH));

    let id = edit.transcript.interactive_ids()[0];
    edit.transcript.set_collapsed(id, true);
    edit.draw().expect("draw collapsed edit");
    let y = find_row(&edit, "transcript.rs").expect("collapsed path");
    assert_eq!(fg_of_text(&edit, y, "Edit"), rgb(MUTED));
    assert_eq!(fg_of_text(&edit, y, "transcript.rs"), rgb(MUTED));
}

#[test]
fn slash_commands_overlay_history_and_keep_todo_and_queue_in_place() {
    for width in [80, 40] {
        let mut v = TuiView::headless_for_test(width, 24);
        fill_users(&mut v, 40);
        seed_two_queued(&mut v);
        v.apply_event(&SessionEvent::TodosUpdated {
            items: vec![tools::TodoItem {
                id: "layout".into(),
                content: "inspect layout".into(),
                status: tools::TodoStatus::Pending,
            }],
            prompt_text: String::new(),
            generation: 1,
        });
        v.draw().unwrap();
        let input_area = v.geometry.input_area;
        let footer_area = v.geometry.footer_area;
        let transcript_area = v.geometry.transcript_area;
        let todo_area = v.geometry.todo_list_area;
        let queue_area = v.geometry.queue_list_area;

        v.handle_crossterm(key('/'));
        v.draw().unwrap();
        let card = v
            .geometry
            .card_layout
            .as_ref()
            .expect("command suggestions");
        assert!(
            card.outer.y >= transcript_area.y && card.outer.bottom() == transcript_area.bottom(),
            "command suggestions must overlay history\n{}",
            v.test_backend()
        );
        assert_eq!(v.geometry.transcript_area, transcript_area);
        assert_eq!(v.geometry.todo_list_area, todo_area);
        assert_eq!(v.geometry.queue_list_area, queue_area);
        assert_eq!(v.geometry.input_area, input_area);
        assert_eq!(v.geometry.footer_area, footer_area);
        assert!(buffer_has(&v, "inspect layout"), "{}", v.test_backend());
        assert!(buffer_has(&v, "alpha"), "{}", v.test_backend());
        assert!(buffer_has(&v, "beta"), "{}", v.test_backend());

        let resume_y = find_row(&v, "/resume").expect("resume command");
        assert!(v.handle_crossterm(mouse_down(4, resume_y)).is_none());
        assert_eq!(
            v.input
                .selected_slash()
                .as_ref()
                .map(|entry| entry.command()),
            Some("/resume")
        );
        assert_eq!(v.input.buffer(), "/");
        assert!(
            v.selection.is_none(),
            "command clicks must not select history"
        );
        assert_eq!(
            v.queued.len(),
            2,
            "clicking a command must not edit the queue"
        );

        let queued_y = find_row(&v, "alpha").expect("queued message");
        assert!(v.handle_crossterm(mouse_down(4, queued_y)).is_none());
        assert!(v.overlays.queue_focused());
        assert_eq!(v.overlays.queue.as_ref().unwrap().selected, 0);
        v.draw().unwrap();
        assert!(!buffer_has(&v, "Commands"));
        assert_eq!(v.input.buffer(), "/");
    }
}

#[test]
fn slash_commands_keep_the_input_usable_on_short_screens() {
    for (width, height) in [(40, 12), (20, 6)] {
        let mut v = TuiView::headless_for_test(width, height);
        seed_two_queued(&mut v);
        v.apply_event(&SessionEvent::TodosUpdated {
            items: vec![tools::TodoItem {
                id: "layout".into(),
                content: "inspect layout".into(),
                status: tools::TodoStatus::Pending,
            }],
            prompt_text: String::new(),
            generation: 1,
        });
        v.handle_crossterm(key('/'));
        v.draw().unwrap();
        let card = v
            .geometry
            .card_layout
            .as_ref()
            .expect("command suggestions");
        assert!(card.outer.bottom() <= v.geometry.input_area.y);
        assert!(card.body.height > 0, "a command must remain selectable");
        assert!(v.geometry.input_area.height >= 3, "{}", v.test_backend());
        assert!(v.geometry.input_area.bottom() <= height);
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        v.draw().unwrap();
        assert!(matches!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::Line(line)) if line == "/new"
        ));
    }
}

#[test]
fn slash_card_click_selects_without_executing() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.handle_crossterm(key('/'));
    let _ = v.draw();
    assert_eq!(
        v.input.selected_slash().as_ref().map(|e| e.command()),
        Some("/help")
    );
    let resume_y = find_row(&v, "/resume").expect("slash row");
    assert!(v.handle_crossterm(mouse_down(4, resume_y)).is_none());
    assert_eq!(
        v.input.selected_slash().as_ref().map(|e| e.command()),
        Some("/resume")
    );
    assert_eq!(v.input.buffer(), "/");
    let _ = v.draw();
    assert!(buffer_has(&v, "Commands"));
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::Line(s)) if s == "/resume"
    ));
}

#[test]
fn slash_card_highlights_matching_characters_and_dims_help() {
    let mut v = TuiView::headless_for_test(80, 24);
    for c in "/res".chars() {
        assert!(v.handle_crossterm(key(c)).is_none());
    }
    let _ = v.draw();

    let row = find_row(&v, "/resume").expect("resume slash row");
    let text = buffer_row(&v, row);
    let command_byte = text.find("/resume").expect("command column");
    let help_byte = text.find("Resume a previous session").expect("help column");
    let command_x = unicode_width::UnicodeWidthStr::width(&text[..command_byte]) as u16;
    let help_x = unicode_width::UnicodeWidthStr::width(&text[..help_byte]) as u16;
    let buffer = v.test_backend().buffer();

    for (index, _) in "/resume".chars().enumerate() {
        let cell = &buffer[(command_x + index as u16, row)];
        let matched = (1..4).contains(&index);
        assert_eq!(cell.fg, rgb(if matched { ACCENT_PRIMARY } else { FG }));
        assert_eq!(cell.modifier.contains(Modifier::BOLD), matched);
    }
    assert_eq!(buffer[(help_x, row)].fg, rgb(DIM));
    assert_eq!(
        buffer[(command_x, row)].bg,
        rgb(super::super::super::SLASH_SEL)
    );
    assert_eq!(
        buffer[(help_x, row)].bg,
        rgb(super::super::super::SLASH_SEL)
    );
}

#[test]
fn slash_card_includes_skill_prefix_before_fuzzy_commands() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_skill_slash_entries(&[SkillSlashEntry {
        command: "/review".into(),
        help: "Review the diff.".into(),
        tab: "/review ".into(),
    }]);
    for c in "/re".chars() {
        assert!(v.handle_crossterm(key(c)).is_none());
    }
    assert!(v.input.overlay_open());
    let _ = v.draw();
    assert!(buffer_has(&v, "/resume"), "{}", buffer_text(&v));
    assert!(buffer_has(&v, "/rewind"), "{}", buffer_text(&v));
    assert!(buffer_has(&v, "/reload"), "{}", buffer_text(&v));
    assert!(buffer_has(&v, "/rename"), "{}", buffer_text(&v));
    assert!(buffer_has(&v, "/review"), "{}", buffer_text(&v));
    for _ in 0..4 {
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    }
    assert_eq!(
        v.input.selected_slash().as_ref().map(|e| e.command()),
        Some("/review")
    );
    assert!(v.handle_crossterm(key_code(KeyCode::Tab)).is_none());
    assert_eq!(v.input.buffer(), "/review ");
}

#[test]
fn wide_layout_leaves_gutter_and_rounded_input() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_header(Some("tandrio-mvp"), Path::new("/tmp"));
    v.set_branch_segment(Some(BranchSegment {
        name: "tandrio-mvp".into(),
        glyphs: String::new(),
    }));
    v.echo_user("hello-gutter");
    let _ = v.draw();

    assert_eq!(v.geometry.input_area.x, 2);
    assert_eq!(v.geometry.input_area.width, 76);
    assert_eq!(v.geometry.transcript_area.x, 2);
    assert_eq!(cell_symbol(&v, 0, 0), " ");
    assert_eq!(cell_symbol(&v, 1, 0), " ");
    assert!(!buffer_row(&v, header_y(&v)).contains("tandrio-mvp"));
    assert!(buffer_row(&v, status_footer_row(&v)).contains("⎇ tandrio-mvp"));

    let user_y = find_row(&v, "hello-gutter").expect("user row");
    assert_eq!(cell_symbol(&v, 0, user_y), " ");
    assert_eq!(cell_symbol(&v, 1, user_y), " ");
    assert_eq!(cell_symbol(&v, 2, user_y), "›");
    assert_eq!(cell_symbol(&v, 4, user_y), "h");

    let input = v.geometry.input_area;
    assert_eq!(cell_symbol(&v, 0, input.y), " ");
    assert_eq!(cell_symbol(&v, 1, input.y), " ");
    assert_eq!(cell_symbol(&v, input.x, input.y), "╭");
    assert_eq!(cell_symbol(&v, input.right() - 1, input.y), "╮");
    assert_eq!(cell_symbol(&v, input.x, input.bottom() - 1), "╰");
    assert_eq!(cell_symbol(&v, input.right() - 1, input.bottom() - 1), "╯");
}

#[test]
fn kitty_pink_bow_stays_on_the_input_border_across_theme_switches() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_input("你好");
    v.set_permission_mode(false, true, false);
    v.draw().unwrap();
    let input = v.geometry.input_area;
    for theme in [
        ThemePreference::KittyPink,
        ThemePreference::NeonPink,
        ThemePreference::Paper,
        ThemePreference::Terminal,
        ThemePreference::Oscura,
    ] {
        v.set_theme(theme);
        v.draw().unwrap();
        assert_eq!(v.geometry.input_area, input);
        let top = visual_buffer_row(&v, input.y);
        if theme == ThemePreference::KittyPink {
            assert!(top.trim_end().ends_with("─ 🎀 ─╮"), "{top:?}");
        } else {
            assert!(!top.contains('🎀'), "{theme:?}: {top:?}");
        }
        assert!(buffer_row(&v, input.bottom() - 1).contains("accept-edits"));
        assert!(visual_buffer_row(&v, input.y + 1).contains("你好"));
        assert_eq!(v.input_text(), "你好");
    }
}

#[test]
fn kitty_pink_omits_the_bow_when_it_cannot_fit() {
    let mut v = TuiView::headless_for_test(6, 12);
    v.set_theme(ThemePreference::KittyPink);
    v.draw().unwrap();
    let input = v.geometry.input_area;
    assert_eq!(cell_symbol(&v, input.x, input.y), "╭");
    assert_eq!(cell_symbol(&v, input.right() - 1, input.y), "╮");
    assert!(!buffer_row(&v, input.y).contains('🎀'));
}

#[test]
fn input_focus_hides_message_box() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_user("hello-gutter");
    v.handle_crossterm(key_code(KeyCode::Tab));
    let user = entry_id_of(&v, |e| matches!(e, TranscriptEntry::User { .. }));
    v.handle_crossterm(key_code(KeyCode::Tab));
    assert_eq!(v.focus, Focus::Input);
    assert_eq!(v.selection, Some(InteractionTarget::Member(user)));
    v.draw().expect("input focus");
    let user_y = find_row(&v, "hello-gutter").expect("user");
    let right = box_right_x(&v);
    assert_eq!(cell_symbol(&v, 0, user_y), " ");
    assert_eq!(cell_symbol(&v, right, user_y), " ");
    assert_eq!(cell_symbol(&v, 2, user_y), "›");
}

#[test]
fn tab_keeps_last_assistant_visible_when_cue_appears() {
    let mut v = TuiView::headless_for_test(80, 24);
    for i in 0..20 {
        v.echo_user(&format!("pad-user-{i}"));
    }
    v.apply_event(&SessionEvent::TextDelta {
        text: "unique-bottom-assistant".into(),
    });
    v.draw().expect("layout");
    let asst = entry_id_of(&v, |e| matches!(e, TranscriptEntry::Assistant { .. }));
    v.handle_crossterm(key_code(KeyCode::Tab));
    v.draw().expect("draw");
    assert_eq!(v.focus, Focus::Scrollback);
    assert_eq!(v.selection, Some(InteractionTarget::Member(asst)));
    let y = find_row(&v, "unique-bottom-assistant")
        .expect("Tab must keep the last assistant in view after the cue appears");
    let ch = cell_symbol(&v, 0, y);
    assert!(
        ch == "│" || ch == "╭" || ch == "╰",
        "last assistant must be boxed, got {ch:?}\n{}",
        v.test_backend()
    );
    assert!(
        !buffer_has(&v, JUMP_TO_BOTTOM_CUE),
        "Tab onto the last visible block must not offer jump to bottom\n{}",
        v.test_backend()
    );
    assert_no_dashed_box(&v);
}

#[test]
fn narrow_layout_uses_one_column_gutter_and_rounded_input() {
    let mut v = TuiView::headless_for_test(20, 6);
    v.echo_user("hello-gutter");
    let _ = v.draw();
    assert_eq!(v.geometry.input_area.x, 1);
    assert_eq!(v.geometry.input_area.width, 18);
    assert_eq!(cell_symbol(&v, 0, 0), " ");
    assert_eq!(
        cell_symbol(&v, v.geometry.input_area.x, v.geometry.input_area.y),
        "╭"
    );
}

#[test]
fn input_home_end_do_not_scroll_transcript() {
    let mut v = TuiView::headless_for_test(80, 24);
    fill_users(&mut v, 40);
    let _ = v.draw();
    v.handle_crossterm(key_code(KeyCode::PageUp));
    let scroll = v.scroll;
    v.handle_crossterm(Event::Paste("hello".into()));
    v.handle_crossterm(key_code(KeyCode::Home));
    assert_eq!(v.input.cursor(), 0);
    assert_eq!(v.scroll, scroll);
    assert!(!v.follow);
    v.handle_crossterm(key_code(KeyCode::End));
    assert_eq!(v.input.cursor(), 5);
    assert_eq!(v.scroll, scroll);
    assert_eq!(v.focus, Focus::Input);
}

#[test]
fn tab_into_already_selected_last_item_leaves_follow() {
    let mut v = TuiView::headless_for_test(80, 24);
    fill_users(&mut v, 40);
    finish_view_tool(&mut v, "t1", "bash", "last-cmd");
    let _ = v.draw();
    assert!(v.follow);
    let last = InteractionTarget::Member(
        *v.transcript
            .interactive_ids()
            .last()
            .expect("last interactive"),
    );

    v.handle_crossterm(key_code(KeyCode::Tab));
    assert_eq!(v.focus, Focus::Scrollback);
    assert_eq!(v.selection, Some(last));
    v.handle_crossterm(key_code(KeyCode::End));
    assert!(v.follow, "End must restore follow");
    assert_eq!(v.selection, Some(last));

    v.handle_crossterm(key_code(KeyCode::Tab));
    assert_eq!(v.focus, Focus::Input);
    assert!(v.follow, "Tab into the input box must keep follow");
    v.handle_crossterm(key_code(KeyCode::Tab));
    assert_eq!(v.focus, Focus::Scrollback);
    assert_eq!(v.selection, Some(last));
    assert!(
        !v.follow,
        "Tab into the already-selected last item must leave follow"
    );

    let scroll_before = v.scroll;
    v.apply_event(&SessionEvent::TextDelta {
        text: "streamed-output\n".repeat(40),
    });
    let _ = v.draw();
    assert!(
        !v.follow,
        "streaming must not resume follow after same-target Tab"
    );
    assert_eq!(
        v.scroll, scroll_before,
        "streaming must not yank the viewport back to the bottom"
    );
    assert!(
        buffer_has(&v, "last-cmd"),
        "selected title must remain visible after streaming\n{}",
        v.test_backend()
    );
}

#[test]
fn enter_scrollback_after_echo_user_uses_follow_viewport() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "top".into(),
        name: "bash".into(),
        summary: "top".into(),
        display: None,
    });
    fill_users(&mut v, 40);
    v.apply_event(&SessionEvent::ReasoningDelta {
        text: "bottom thought".into(),
    });
    let _ = v.draw();
    let top_tool = tool_id(&v, "top");
    let bottom_thought = thought_id(&v);

    v.handle_crossterm(key_code(KeyCode::PageUp));
    assert!(!v.follow);
    let stale = v.scroll;
    let page = v.page.max(1) as usize;
    let stale_ids = v.scrollback.interactive_in_view(stale, page);
    assert!(
        !stale_ids.contains(&InteractionTarget::Member(bottom_thought)),
        "page-up viewport must not include the bottom thought"
    );

    v.echo_user("next prompt");
    assert!(v.follow);
    assert_eq!(v.scroll, stale, "echo_user must leave scroll unsynced");
    let next_prompt = entry_id_of(
        &v,
        |e| matches!(e, TranscriptEntry::User { text, .. } if text == "next prompt"),
    );

    v.handle_crossterm(key_code(KeyCode::Tab));
    assert_eq!(v.focus, Focus::Scrollback);
    assert_eq!(
        v.selection,
        Some(InteractionTarget::Member(next_prompt)),
        "follow viewport should select the bottom user, not the stale window"
    );
    assert_ne!(v.selection, Some(InteractionTarget::Member(top_tool)));
    assert_ne!(v.selection, Some(InteractionTarget::Member(bottom_thought)));
}

#[test]
fn tab_from_scrollback_returns_input_preserving_draft() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.handle_crossterm(Event::Paste("hello".into()));
    v.handle_crossterm(key_code(KeyCode::Left));
    let cursor = v.input.cursor();
    v.enter_scrollback();

    v.handle_crossterm(key_code(KeyCode::Tab));

    assert_eq!(v.focus, Focus::Input);
    assert_eq!(v.input.buffer(), "hello");
    assert_eq!(v.input.cursor(), cursor);
}

#[test]
fn clicking_input_box_restores_input_focus() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.handle_crossterm(Event::Paste("draft".into()));
    v.handle_crossterm(key_code(KeyCode::Tab));
    assert_eq!(v.focus, Focus::Scrollback);
    v.draw().expect("scrollback draw");

    let input = v.geometry.input_area;
    assert!(input.height >= 2, "input box missing\n{}", v.test_backend());
    assert!(v
        .handle_crossterm(mouse_down(input.x.saturating_add(1), input.y))
        .is_none());

    assert_eq!(v.focus, Focus::Input);
}

#[test]
fn scrollback_focus_dims_input_and_shows_key_hints() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.draw().expect("initial draw");

    v.handle_crossterm(key_code(KeyCode::Tab));
    v.draw().expect("scrollback draw");

    let input = v.geometry.input_area;
    assert_eq!(
        v.test_backend().buffer()[(input.x, input.y)].fg,
        Color::Rgb(BORDER.0, BORDER.1, BORDER.2)
    );
    assert!(!buffer_has(&v, "↑/↓ select"));
    assert!(!buffer_has(&v, "← collapse"));
    assert!(!buffer_has(&v, "→ expand"));
    assert!(buffer_has(&v, "Tab to input"));
    assert!(
        !buffer_has(&v, "Tab/Esc input"),
        "Esc no longer returns to input from scrollback when a conversation exists"
    );
    assert!(
        !buffer_has(&v, "Esc input"),
        "footer must not advertise Esc as returning to input"
    );
}

#[test]
fn paste_from_scrollback_returns_to_input_and_submits_text() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.enter_scrollback();

    v.handle_crossterm(Event::Paste("pasted text".into()));

    assert_eq!(v.focus, Focus::Input);
    assert_eq!(v.input.buffer(), "pasted text");
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::Line(text)) if text == "pasted text"
    ));
}

#[test]
fn scrollback_text_keys_return_to_input_and_preserve_keypress() {
    for character in ['j', 'k', 'g', 'G', 'y', 'a', 'Z', '/'] {
        let mut v = TuiView::headless_for_test(80, 24);
        v.enter_scrollback();

        v.handle_crossterm(key(character));

        assert_eq!(v.focus, Focus::Input, "character {character:?}");
        assert_eq!(
            v.input.buffer(),
            character.to_string(),
            "character {character:?}"
        );
        if character == '/' {
            assert!(v.input.overlay_open());
        }
    }

    let mut v = TuiView::headless_for_test(80, 24);
    v.enter_scrollback();
    v.handle_crossterm(key_mod(KeyCode::Char('G'), KeyModifiers::SHIFT));
    assert_eq!(v.focus, Focus::Input);
    assert_eq!(v.input.buffer(), "G");
}

#[test]
fn tab_enters_scrollback_and_esc_restores_input() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.handle_crossterm(key('/'));
    assert!(v.input.overlay_open());
    v.handle_crossterm(key_code(KeyCode::Esc));
    assert!(!v.input.overlay_open());
    assert_eq!(v.focus, Focus::Input);
    v.clear_input();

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
    assert_eq!(ids.len(), 2);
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

    v.handle_crossterm(key_code(KeyCode::Esc));
    assert_eq!(v.focus, Focus::Input);
    assert_eq!(v.input.buffer(), "hello");
    assert_eq!(v.input.cursor(), cursor);
}

#[test]
fn tab_into_scrollback_selects_bottom_assistant() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_user("prompt-one");
    finish_view_tool(&mut v, "c1", "bash", "mid-cmd");
    v.apply_event(&SessionEvent::TextDelta {
        text: "unique-assistant-reply".into(),
    });
    let _ = v.draw();
    let asst = entry_id_of(&v, |e| matches!(e, TranscriptEntry::Assistant { .. }));
    v.handle_crossterm(key_code(KeyCode::Tab));
    assert_eq!(v.focus, Focus::Scrollback);
    assert_eq!(v.selection, Some(InteractionTarget::Member(asst)));
}

#[test]
fn enter_toggles_skill_user_not_plain_user() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_user("plain-user");
    v.echo_skill_user("p1", "demo-skill", "unique-skill-prompt");
    let _ = v.draw();
    let plain = entry_id_of(
        &v,
        |e| matches!(e, TranscriptEntry::User { text, .. } if text == "plain-user"),
    );
    let skill_user = entry_id_of(
        &v,
        |e| matches!(e, TranscriptEntry::User { text, .. } if text == "unique-skill-prompt"),
    );
    let skill = entry_id_of(
        &v,
        |e| matches!(e, TranscriptEntry::Tool { name, .. } if name == "load_skill"),
    );
    v.handle_crossterm(key_code(KeyCode::Tab));
    assert_eq!(v.selection, Some(InteractionTarget::Member(skill)));
    assert!(matches!(
        v.transcript.entry(skill),
        Some(TranscriptEntry::Tool {
            collapsed: true,
            ..
        })
    ));
    v.handle_crossterm(key_code(KeyCode::Enter));
    assert!(matches!(
        v.transcript.entry(skill),
        Some(TranscriptEntry::Tool {
            collapsed: false,
            ..
        })
    ));
    v.handle_crossterm(key_code(KeyCode::Up));
    assert_eq!(v.selection, Some(InteractionTarget::Member(skill_user)));
    v.handle_crossterm(key_code(KeyCode::Enter));
    assert!(matches!(
        v.transcript.entry(skill_user),
        Some(TranscriptEntry::User { .. })
    ));
    v.handle_crossterm(key_code(KeyCode::Up));
    assert_eq!(v.selection, Some(InteractionTarget::Member(plain)));
    v.handle_crossterm(key_code(KeyCode::Enter));
    assert!(matches!(
        v.transcript.entry(plain),
        Some(TranscriptEntry::User { .. })
    ));
}

#[test]
fn esc_esc_clears_draft_after_hint() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.handle_crossterm(key('h'));
    v.handle_crossterm(key('i'));
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert_eq!(v.input.buffer(), "hi");
    let _ = v.draw();
    assert!(buffer_has(&v, "press again to clear"));
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(v.input_is_empty());
    assert!(v.pending_esc.is_none());
}

#[test]
fn ctrl_c_cancels_clear_arm_so_next_esc_rearms() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.handle_crossterm(key('h'));
    v.handle_crossterm(key('i'));
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(matches!(
        v.pending_esc.as_ref().map(|pending| pending.arm),
        Some(EscArm::Clear)
    ));
    assert!(matches!(
        v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Some(InputEvent::CtrlC { .. })
    ));
    assert!(v.pending_esc.is_none());
    assert_eq!(v.input.buffer(), "hi");
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert_eq!(v.input.buffer(), "hi");
    assert!(matches!(
        v.pending_esc.as_ref().map(|pending| pending.arm),
        Some(EscArm::Clear)
    ));
}

#[test]
fn scrollback_esc_with_draft_returns_to_input() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_user("hello");
    let _ = v.draw();
    v.handle_crossterm(key('x'));
    v.handle_crossterm(key_code(KeyCode::Tab));
    assert_eq!(v.focus, Focus::Scrollback);
    v.handle_crossterm(key_code(KeyCode::Esc));
    assert_eq!(v.focus, Focus::Input);
    assert_eq!(v.input.buffer(), "x");
    assert!(v.pending_esc.is_none());
}

#[test]
fn ctrl_z_restores_draft_cleared_by_esc_esc() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.handle_crossterm(key('h'));
    v.handle_crossterm(key('i'));
    v.handle_crossterm(key_code(KeyCode::Esc));
    v.handle_crossterm(key_code(KeyCode::Esc));
    assert!(v.input_is_empty());
    v.handle_crossterm(key_mod(KeyCode::Char('z'), KeyModifiers::CONTROL));
    assert_eq!(v.input.buffer(), "hi");
}

#[test]
fn search_focus_owns_letters_and_enter_only_selects_results() {
    for kind in 0..3 {
        let mut v = TuiView::headless_for_test(100, 40);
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
            _ => {
                v.overlay(OverlayCommand::Open(OverlayOpen::Mcps {
                    servers: vec![McpsOverlayRow {
                        name: "docs".into(),
                        status: McpServerStatus::Ready,
                        tool_count: 0,
                        last_error: None,
                        tools: Vec::new(),
                    }],
                }));
            }
        }
        v.draw().unwrap();
        v.handle_crossterm(key_code(KeyCode::Up));
        if !v.overlays.modal_list.search_active {
            v.handle_crossterm(key('/'));
        }
        for ch in "hljr ".chars() {
            v.handle_crossterm(key(ch));
        }
        assert_eq!(v.overlays.modal_list.query, "hljr ");
        assert!(v.overlays.modal_list.collapsed.is_empty());
        assert!(v.handle_crossterm(key_enter()).is_none());
        assert!(
            v.overlays.modal_list.search_active,
            "Enter on zero matches should keep focus in the search bar"
        );
        // Clearing search back to matching rows allows Enter to select the first result.
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
        assert!(v.handle_crossterm(key('/')).is_none());
        assert!(v.overlays.modal_list.search_active);
        assert!(v.handle_crossterm(key_enter()).is_none());
        assert!(!v.overlays.modal_list.search_active);
    }
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries: (resume_entries()).to_vec(),
    }));
    v.handle_crossterm(key('/'));
    assert!(v.handle_crossterm(key_enter()).is_none());
    assert!(v.overlays.resume.is_some());
    assert!(!v.overlays.modal_list.search_active);
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::ResumeSession(_))
    ));
    v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
        items: vec![overlay_item(
            overlay_skill(true, true),
            SkillModalGroup::Project,
        )],
    }));
    v.handle_crossterm(key('/'));
    assert!(v.handle_crossterm(key_enter()).is_none());
    assert!(v.overlays.skills.is_some());
    assert!(!v.overlays.modal_list.search_active);
    assert!(v.handle_crossterm(key_enter()).is_none());
    assert!(v.overlays.skills.is_some());
}

#[test]
fn wrapped_input_arrows_move_cursor_before_history() {
    let mut v = TuiView::headless_for_test(40, 24);
    v.set_input("old prompt");
    v.handle_crossterm(key_enter());
    let draft = "中文 👩‍💻 text ".repeat(10);
    v.set_input(&draft);
    v.draw().unwrap();
    let end = v.input.cursor();
    v.handle_crossterm(key_code(KeyCode::Up));
    assert_eq!(v.input.buffer(), draft);
    assert!(v.input.cursor() < end);
    v.handle_crossterm(key_code(KeyCode::Down));
    assert_eq!(v.input.cursor(), end);
    v.handle_crossterm(key_code(KeyCode::Home));
    v.handle_crossterm(key_code(KeyCode::Up));
    assert_eq!(v.input.buffer(), "old prompt");
    v.handle_crossterm(key_code(KeyCode::Down));
    assert_eq!(v.input.buffer(), draft);
}

#[test]
fn wrapped_input_down_from_last_row_loads_next_history() {
    let mut v = TuiView::headless_for_test(40, 24);
    let wrapped = "中文 👩‍💻 text ".repeat(10);
    v.set_input(&wrapped);
    v.handle_crossterm(key_enter());
    v.set_input("live draft");
    v.draw().unwrap();
    v.handle_crossterm(key_code(KeyCode::Up));
    assert_eq!(v.input.buffer(), wrapped);
    v.handle_crossterm(key_code(KeyCode::Down));
    assert_eq!(
        v.input.buffer(),
        "live draft",
        "Down on the last visual row must leave the buffer for newer history\n{}",
        v.test_backend()
    );
}

#[test]
fn emoji_cursor_and_wrap_share_grapheme_widths() {
    for value in ["👩‍💻", "e\u{301}", "🇨🇳", "👍🏽", "中👩‍💻文"] {
        let layout = layout_input(
            ThemePreference::Oscura,
            value,
            value.len(),
            40,
            6,
            "",
            &[],
            None,
            &[],
        );
        assert_eq!(
            layout.cursor_col as usize,
            layout.lines[0].width(),
            "{value}"
        );
        let mut input = InputBox::default();
        input.set_text(value);
        input.move_left();
        assert!(value
            .grapheme_indices(true)
            .any(|(i, _)| i == input.cursor()));
        input.move_right();
        assert_eq!(input.cursor(), value.len());
    }
    let value = "👩‍💻👩‍💻";
    let layout = layout_input(
        ThemePreference::Oscura,
        value,
        value.len(),
        6,
        6,
        "",
        &[],
        None,
        &[],
    );
    assert_eq!(layout.lines.len(), 2, "full row reserves next-row caret");
    assert_eq!(layout.cursor_col, 2);
    assert_eq!(layout.cursor_row, 1);
}

#[test]
fn streaming_cursor_pulse_peaks_at_half_period() {
    let trough = (
        blend_channel(BACKGROUND.0, RUNNING.0, 15, 100),
        blend_channel(BACKGROUND.1, RUNNING.1, 15, 100),
        blend_channel(BACKGROUND.2, RUNNING.2, 15, 100),
    );
    assert_eq!(cursor_pulse_bg(ThemePreference::Oscura, 0), rgb(trough));
    let peak = (
        blend_channel(BACKGROUND.0, RUNNING.0, 55, 100),
        blend_channel(BACKGROUND.1, RUNNING.1, 55, 100),
        blend_channel(BACKGROUND.2, RUNNING.2, 55, 100),
    );
    let at_eight = cursor_pulse_bg(ThemePreference::Oscura, 8);
    let dist_peak = {
        let Color::Rgb(r, g, b) = at_eight else {
            panic!("{at_eight:?}")
        };
        (r as i32 - peak.0 as i32).abs()
            + (g as i32 - peak.1 as i32).abs()
            + (b as i32 - peak.2 as i32).abs()
    };
    let dist_trough = {
        let Color::Rgb(r, g, b) = at_eight else {
            panic!("{at_eight:?}")
        };
        (r as i32 - trough.0 as i32).abs()
            + (g as i32 - trough.1 as i32).abs()
            + (b as i32 - trough.2 as i32).abs()
    };
    assert!(
        dist_peak < dist_trough,
        "tick 8 should sit near the peak: {at_eight:?}"
    );
}

#[test]
fn streaming_cursor_paints_while_responding() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.apply_event(&SessionEvent::TextDelta { text: "Hi".into() });
    v.draw().unwrap();
    let (fg, bg) = cursor_cell_after(&v, "Hi");
    assert_eq!(fg, rgb(FG));
    assert_ne!(bg, Color::Reset);
    assert_ne!(bg, rgb(BG_RESET.unwrap_or(BACKGROUND)));

    v.apply_event(&SessionEvent::TurnEnded {
        prompt_id: "1".into(),
        outcome: shell::TurnOutcome::Completed {
            final_text: "Hi".into(),
        },
    });
    v.draw().unwrap();
    let (fg, bg) = cursor_cell_after(&v, "Hi");
    assert_eq!(fg, rgb(FG));
    assert!(
        bg == Color::Reset || bg == rgb(BG_RESET.unwrap_or(BACKGROUND)),
        "caret bg must clear after TurnEnded: {bg:?}"
    );
}

#[test]
fn streaming_cursor_terminal_background_resets() {
    assert_eq!(cursor_pulse_bg(ThemePreference::Terminal, 0), Color::Reset);
    assert_eq!(cursor_pulse_bg(ThemePreference::Terminal, 8), Color::Reset);
}

#[test]
fn terminal_dim_accent_blends_toward_black() {
    let accent = ACCENT_SUCCESS;
    let oscura = dim_accent(ThemePreference::Oscura, accent);
    let terminal = dim_accent(ThemePreference::Terminal, accent);
    let Color::Rgb(tr, tg, tb) = terminal else {
        panic!("terminal dim accent must be rgb: {terminal:?}");
    };
    let Color::Rgb(or, og, ob) = oscura else {
        panic!("oscura dim accent must be rgb: {oscura:?}");
    };
    assert!(tr <= or && tg <= og && tb <= ob);
    assert_ne!(terminal, oscura);
}

#[test]
fn shift_tab_does_not_cycle_while_slash_mention_or_help_owns_keys() {
    let mut slash = TuiView::headless_for_test(80, 16);
    slash.handle_crossterm(key('/'));
    assert!(slash.slash_card_open());
    assert!(
        slash.handle_crossterm(key_code(KeyCode::BackTab)).is_none(),
        "Shift+Tab must not cycle while the slash card is open"
    );
    assert_eq!(slash.input.buffer(), "/");

    let mut mention = TuiView::headless_for_test(80, 16);
    mention.handle_crossterm(key('@'));
    assert!(mention.mention_card_open());
    assert!(
        mention
            .handle_crossterm(key_mod(KeyCode::Tab, KeyModifiers::SHIFT))
            .is_none(),
        "Shift+Tab must not cycle while @ mentions are open"
    );

    let mut help = TuiView::headless_for_test(80, 16);
    assert_eq!(
        help.overlay(OverlayCommand::Open(OverlayOpen::Help {
            session_id: "sess-1".into(),
        })),
        OverlayAck::Hosted
    );
    assert!(
        help.handle_crossterm(key_code(KeyCode::BackTab)).is_none(),
        "Shift+Tab must not cycle while Help is open"
    );
}
#[test]
fn todo_list_paints_above_the_composer_and_ignores_clicks() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.apply_event(&SessionEvent::TodosUpdated {
        items: vec![tools::TodoItem {
            id: "a".into(),
            content: "read registry".into(),
            status: tools::TodoStatus::Pending,
        }],
        prompt_text: "- [pending] a: read registry\n".into(),
        generation: 1,
    });
    v.draw().unwrap();
    assert!(buffer_has(&v, "read registry"));
    let y = (0..v.height)
        .find(|y| buffer_row(&v, *y).contains("read registry"))
        .unwrap();
    v.handle_crossterm(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 4,
        row: y,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(matches!(v.focus, Focus::Input));
    assert!(v.selection.is_none());
    assert!(v.text_selection.is_none());
    v.replace_items(&[]);
    assert_eq!(v.todos.len(), 1);
    v.clear_todos();
    v.draw().unwrap();
    assert!(!buffer_has(&v, "read registry"));
}

#[test]
fn todo_list_ctrl_t_hides_and_shows_the_card() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_input("draft");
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
    let area = v.geometry.todo_list_area;
    let y = find_row_in(&v, area, "task 0").unwrap();
    v.handle_crossterm(Event::Mouse(MouseEvent {
        kind: MouseEventKind::ScrollDown,
        column: area.x + 2,
        row: y,
        modifiers: KeyModifiers::NONE,
    }));
    v.draw().unwrap();
    assert!(buffer_has(&v, "task 5"));
    let scrolled = v.todo_scroll;
    assert!(scrolled > 0);

    assert!(v
        .handle_crossterm(key_mod(KeyCode::Char('t'), KeyModifiers::CONTROL))
        .is_none());
    assert_eq!(v.input.buffer(), "draft");
    assert!(matches!(v.focus, Focus::Input));
    v.draw().unwrap();
    assert_eq!(v.geometry.todo_list_area.height, 1);
    assert_eq!(v.todos.len(), 7);
    assert!(v.todo_hidden);
    assert_eq!(v.todo_scroll, scrolled);
    assert!(buffer_has(&v, "0/7 done"), "{}", v.test_backend());
    assert!(!buffer_has(&v, "task 0"), "{}", v.test_backend());
    assert!(!buffer_has(&v, "task 5"), "{}", v.test_backend());
    let summary_area = v.geometry.todo_list_area;
    let summary_y = find_row_in(&v, summary_area, "0/7 done").unwrap();
    v.handle_crossterm(Event::Mouse(MouseEvent {
        kind: MouseEventKind::ScrollUp,
        column: summary_area.x + 2,
        row: summary_y,
        modifiers: KeyModifiers::NONE,
    }));
    assert_eq!(v.todo_scroll, scrolled);
    assert!(v.follow, "wheel on the summary must not scroll the list");
    v.handle_crossterm(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: summary_area.x + 2,
        row: summary_y,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(matches!(v.focus, Focus::Input));
    assert!(v.selection.is_none());
    assert!(v.text_selection.is_none());

    v.handle_crossterm(key_mod(KeyCode::Char('t'), KeyModifiers::CONTROL));
    v.draw().unwrap();
    assert!(buffer_has(&v, "task 5"));
    assert!(!buffer_has(&v, "task 0"));
    assert!(!v.todo_hidden);
    assert_eq!(v.todo_scroll, scrolled);
    assert_eq!(v.input.buffer(), "draft");

    v.handle_crossterm(key_mod(KeyCode::Char('t'), KeyModifiers::CONTROL));
    v.apply_event(&SessionEvent::TodosUpdated {
        items: vec![tools::TodoItem {
            id: "later".into(),
            content: "arrived hidden".into(),
            status: tools::TodoStatus::Pending,
        }],
        prompt_text: String::new(),
        generation: 2,
    });
    v.draw().unwrap();
    assert!(v.todo_hidden);
    assert_eq!(v.geometry.todo_list_area.height, 1);
    assert!(buffer_has(&v, "0/1 done"), "{}", v.test_backend());
    assert!(!buffer_has(&v, "0/7 done"), "{}", v.test_backend());
    assert!(!buffer_has(&v, "arrived hidden"), "{}", v.test_backend());

    v.apply_event(&SessionEvent::TodosUpdated {
        items: vec![
            tools::TodoItem {
                id: "p".into(),
                content: "still waiting".into(),
                status: tools::TodoStatus::Pending,
            },
            tools::TodoItem {
                id: "n".into(),
                content: "ship".into(),
                status: tools::TodoStatus::InProgress,
            },
            tools::TodoItem {
                id: "c".into(),
                content: "already shipped".into(),
                status: tools::TodoStatus::Completed,
            },
        ],
        prompt_text: String::new(),
        generation: 3,
    });
    v.draw().unwrap();
    assert!(v.todo_hidden);
    assert_eq!(v.geometry.todo_list_area.height, 1);
    assert!(buffer_has(&v, "1/3 done"), "{}", v.test_backend());
    assert!(buffer_has(&v, "▶ ship"), "{}", v.test_backend());
    assert!(!buffer_has(&v, "still waiting"), "{}", v.test_backend());
    assert!(!buffer_has(&v, "already shipped"), "{}", v.test_backend());

    v.clear_todos();
    v.apply_event(&SessionEvent::TodosUpdated {
        items: vec![tools::TodoItem {
            id: "fresh".into(),
            content: "after clear".into(),
            status: tools::TodoStatus::Pending,
        }],
        prompt_text: String::new(),
        generation: 1,
    });
    v.draw().unwrap();
    assert!(v.todo_hidden);
    assert_eq!(v.geometry.todo_list_area.height, 1);
    assert!(buffer_has(&v, "0/1 done"), "{}", v.test_backend());
    assert!(!buffer_has(&v, "after clear"), "{}", v.test_backend());

    v.handle_crossterm(key_mod(KeyCode::Char('t'), KeyModifiers::CONTROL));
    v.draw().unwrap();
    assert!(buffer_has(&v, "after clear"));

    v.handle_crossterm(key_code(KeyCode::Tab));
    assert!(matches!(v.focus, Focus::Scrollback));
    assert!(v
        .handle_crossterm(key_mod(KeyCode::Char('t'), KeyModifiers::CONTROL))
        .is_none());
    assert!(matches!(v.focus, Focus::Scrollback));
    assert_eq!(v.input.buffer(), "draft");
    v.draw().unwrap();
    assert!(!buffer_has(&v, "after clear"));
    assert!(buffer_has(&v, "0/1 done"), "{}", v.test_backend());
    assert_eq!(v.geometry.todo_list_area.height, 1);

    let help = crate::tui::slash::help_overlay_rows("s");
    let ctrl_t = help
        .iter()
        .find(|row| row.label == "Ctrl+T")
        .expect("Ctrl+T help row");
    assert_eq!(ctrl_t.detail, "collapse or expand the todo list");
}

#[tokio::test]
async fn ctrl_v_inserts_clipboard_image_chip() {
    let (mut v, _dir) = view_with_image_store().await;
    let clipboard = FakeImageClipboard::png(tiny_png());
    v.set_clipboard(Arc::clone(&clipboard) as Arc<dyn Clipboard>);
    v.input.insert('/');
    assert!(v.input.overlay_open());

    assert!(v.handle_crossterm(ctrl_v_key()).is_none());
    tick_until_paste_settled(&mut v).await;

    assert_eq!(v.input.buffer(), "/[Image #1]");
    assert_eq!(v.input.image_spans().len(), 1);
    assert!(!v.input.overlay_open());
    assert!(v.toast.is_none());
    match &v.input.image_spans()[0].image {
        protocol::ImageRef::Path { path } => {
            let stored = std::fs::read(path).expect("stored clipboard image");
            assert!(stored.starts_with(&[0x89, b'P', b'N', b'G']));
        }
        protocol::ImageRef::Url { url } => panic!("clipboard chip must be a path, got {url}"),
    }
}

#[tokio::test]
async fn ctrl_v_no_image_keeps_text_and_toasts() {
    let (mut v, _dir) = view_with_image_store().await;
    v.set_input("stay");
    v.set_clipboard(FakeImageClipboard::none());
    assert!(v.handle_crossterm(ctrl_v_key()).is_none());
    tick_until_paste_settled(&mut v).await;

    assert_eq!(v.input.buffer(), "stay");
    assert!(v.input.image_spans().is_empty());
    assert!(
        buffer_has(&v, "clipboard has no image"),
        "missing toast\n{}",
        v.test_backend()
    );
}

#[tokio::test]
async fn stale_generation_discards_clipboard_paste() {
    let (mut v, _dir) = view_with_image_store().await;
    let clipboard = GatedImageClipboard::png(tiny_png());
    v.set_clipboard(Arc::clone(&clipboard) as Arc<dyn Clipboard>);
    assert!(v.handle_crossterm(ctrl_v_key()).is_none());
    wait_until_clipboard_started(&clipboard).await;
    v.set_input("next target");
    clipboard.release();
    tick_until_paste_settled(&mut v).await;
    assert_eq!(v.input.buffer(), "next target");
    assert!(v.input.image_spans().is_empty());
    assert!(v.toast.is_none());

    let clipboard = GatedImageClipboard::png(tiny_png());
    v.set_clipboard(Arc::clone(&clipboard) as Arc<dyn Clipboard>);
    v.set_input("session target");
    assert!(v.handle_crossterm(ctrl_v_key()).is_none());
    wait_until_clipboard_started(&clipboard).await;
    let store = v.image_store.clone();
    v.install_session_image_store("other-session", store);
    clipboard.release();
    tick_until_paste_settled(&mut v).await;
    assert_eq!(v.input.buffer(), "session target");
    assert!(v.input.image_spans().is_empty());
    assert!(v.toast.is_none());
}

#[tokio::test]
async fn ctrl_enter_continuation_discards_late_clipboard_paste() {
    use crate::ui::SessionView;

    let (mut v, _dir) = view_with_image_store().await;
    let clipboard = GatedImageClipboard::png(tiny_png());
    v.set_clipboard(Arc::clone(&clipboard) as Arc<dyn Clipboard>);
    assert!(v.handle_crossterm(ctrl_v_key()).is_none());
    wait_until_clipboard_started(&clipboard).await;
    for ch in "note\\".chars() {
        v.handle_crossterm(key(ch));
    }
    assert!(matches!(
        v.handle_crossterm(key_mod(KeyCode::Enter, KeyModifiers::CONTROL)),
        Some(InputEvent::SteerSubmit)
    ));
    assert!(v.take_input_submission().is_none());
    clipboard.release();
    tick_until_paste_settled(&mut v).await;
    assert_eq!(v.input.buffer(), "");
    assert!(
        v.input.image_spans().is_empty(),
        "a paste started before Ctrl+Enter must not land in the continuation draft"
    );
    assert!(v.toast.is_none());
    match v.handle_crossterm(key_enter()) {
        Some(InputEvent::Line(text)) => {
            assert!(text.contains("note"), "{text}");
            assert!(!text.contains("[Image #"), "{text}");
        }
        other => panic!("parked continuation should submit on plain Enter: {other:?}"),
    }
}

#[tokio::test]
async fn replaced_composer_discards_inflight_clipboard_paste() {
    let (mut v, _dir) = view_with_image_store().await;
    v.input.insert_str("draft");
    let clipboard = GatedImageClipboard::png(tiny_png());
    v.set_clipboard(Arc::clone(&clipboard) as Arc<dyn Clipboard>);
    assert!(v.handle_crossterm(ctrl_v_key()).is_none());
    wait_until_clipboard_started(&clipboard).await;
    assert!(v
        .handle_crossterm(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE
        )))
        .is_some());
    clipboard.release();
    tick_until_paste_settled(&mut v).await;
    assert_eq!(v.input.buffer(), "");
    assert!(v.input.image_spans().is_empty());
    assert!(v.toast.is_none());

    v.input.remember("older".into());
    let clipboard = GatedImageClipboard::png(tiny_png());
    v.set_clipboard(Arc::clone(&clipboard) as Arc<dyn Clipboard>);
    assert!(v.handle_crossterm(ctrl_v_key()).is_none());
    wait_until_clipboard_started(&clipboard).await;
    assert!(v
        .handle_crossterm(Event::Key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)))
        .is_none());
    clipboard.release();
    tick_until_paste_settled(&mut v).await;
    assert_eq!(v.input.buffer(), "older");
    assert!(v.input.image_spans().is_empty());
    assert!(v.toast.is_none());
}

#[tokio::test]
async fn clipboard_read_timeout_does_not_store() {
    let (mut v, dir) = view_with_image_store().await;
    let clipboard = GatedImageClipboard::png(tiny_png());
    v.set_clipboard(Arc::clone(&clipboard) as Arc<dyn Clipboard>);
    struct ReleaseGate<'a>(&'a GatedImageClipboard);
    impl Drop for ReleaseGate<'_> {
        fn drop(&mut self) {
            self.0.release();
        }
    }
    let _guard = ReleaseGate(clipboard.as_ref());

    assert!(v.handle_crossterm(ctrl_v_key()).is_none());
    tick_until_paste_settled(&mut v).await;

    assert!(v.input.image_spans().is_empty());
    assert!(
        buffer_has(&v, "clipboard timeout"),
        "timed-out read must toast\n{}",
        v.test_backend()
    );
    assert!(
        image_dir_entries(dir.path()).is_empty(),
        "timeout must not store"
    );
    clipboard.release();
    tokio::time::sleep(Duration::from_millis(200)).await;
    v.tick(Instant::now());
    assert!(v.input.image_spans().is_empty());
    assert!(
        image_dir_entries(dir.path()).is_empty(),
        "a late read must not store after timeout"
    );
}

#[test]
fn ctrl_b_transfers_only_when_all_7_preconditions_hold_and_falls_back_to_cursor_left_otherwise() {
    let mut v = TuiView::headless_for_test(80, 24);

    let action_str = |view: &TuiView| -> String {
        let line = view.prepare_action_line(80, view.slash_card_open(), view.mention_card_open());
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    };

    // Precondition 9: 0 spawned foreground bashes -> fails
    assert!(!v.can_ctrl_b_background());
    assert!(!action_str(&v).contains("Ctrl+B background"));
    assert_eq!(
        v.handle_crossterm(key_mod(KeyCode::Char('b'), KeyModifiers::CONTROL)),
        None
    );

    // Spawn 2 foreground bashes -> can_ctrl_b_background is true (moves all to background)
    v.apply_event(&SessionEvent::ForegroundBashSpawned {
        call_id: "call-1".into(),
    });
    v.apply_event(&SessionEvent::ForegroundBashSpawned {
        call_id: "call-2".into(),
    });
    assert_eq!(v.active_spawned_foreground_bashes.len(), 2);
    assert!(v.can_ctrl_b_background());
    assert!(action_str(&v).contains("Ctrl+B background"));
    assert_eq!(
        v.handle_crossterm(key_mod(KeyCode::Char('b'), KeyModifiers::CONTROL)),
        Some(InputEvent::BackgroundActiveBash)
    );

    // Clear one bash so len == 1
    v.apply_event(&SessionEvent::ForegroundBashCleared {
        call_id: "call-2".into(),
    });
    assert_eq!(v.active_spawned_foreground_bashes.len(), 1);

    // Now test each of the remaining preconditions failing while active_spawned == 1:

    // 1. Scrollback focus
    v.focus = Focus::Scrollback;
    assert!(!v.can_ctrl_b_background());
    assert!(!action_str(&v).contains("Ctrl+B background"));
    assert_eq!(
        v.handle_crossterm(key_mod(KeyCode::Char('b'), KeyModifiers::CONTROL)),
        None
    );
    v.focus = Focus::Input;

    // 2. Modal overlay open (/tasks)
    let _ = v.overlay(OverlayCommand::Open(OverlayOpen::Tasks {
        tasks: Vec::new(),
    }));
    assert!(v.modal_overlay_open());
    assert!(!v.can_ctrl_b_background());
    assert!(!action_str(&v).contains("Ctrl+B background"));
    assert_eq!(
        v.handle_crossterm(key_mod(KeyCode::Char('b'), KeyModifiers::CONTROL)),
        None
    );
    v.close_modal();
    assert!(!v.modal_overlay_open());

    // 3. Permission prompt open
    v.set_permission_ask(Some(("bash", "echo prompt")));
    assert!(v.permission.is_some());
    assert!(!v.can_ctrl_b_background());
    assert!(!action_str(&v).contains("Ctrl+B background"));
    assert_eq!(
        v.handle_crossterm(key_mod(KeyCode::Char('b'), KeyModifiers::CONTROL)),
        None
    );
    v.set_permission_ask(None);
    assert!(v.permission.is_none());

    // 4. Slash card open
    v.handle_crossterm(key('/'));
    assert!(v.slash_card_open());
    assert!(!v.can_ctrl_b_background());
    assert!(!action_str(&v).contains("Ctrl+B background"));
    assert_eq!(
        v.handle_crossterm(key_mod(KeyCode::Char('b'), KeyModifiers::CONTROL)),
        None
    );
    v.clear_input();
    assert!(!v.slash_card_open());

    // 5. Mention card open
    v.handle_crossterm(key('@'));
    assert!(v.mention_card_open());
    assert!(!v.can_ctrl_b_background());
    assert!(!action_str(&v).contains("Ctrl+B background"));
    assert_eq!(
        v.handle_crossterm(key_mod(KeyCode::Char('b'), KeyModifiers::CONTROL)),
        None
    );
    v.clear_input();
    assert!(!v.mention_card_open());

    // 6. editing_queue is some
    v.editing_queue = Some(QueueEditSession {
        prompt_id: "q1".into(),
        stash: None,
    });
    assert!(!v.can_ctrl_b_background());
    assert!(!action_str(&v).contains("Ctrl+B background"));
    assert_eq!(
        v.handle_crossterm(key_mod(KeyCode::Char('b'), KeyModifiers::CONTROL)),
        None
    );
    v.editing_queue = None;

    // 7. Non-empty input buffer -> must fall back to cursor left (move_left)
    v.input.set_text("hello");
    assert_eq!(v.input.cursor(), 5);
    assert!(!v.can_ctrl_b_background());
    assert!(!action_str(&v).contains("Ctrl+B background"));
    assert_eq!(
        v.handle_crossterm(key_mod(KeyCode::Char('b'), KeyModifiers::CONTROL)),
        None
    );
    assert_eq!(
        v.input.cursor(),
        4,
        "Ctrl+B must fall back cleanly to move_left"
    );
    v.clear_input();

    // 8. Subagent transcript view open: root's foreground bashes do NOT enable Ctrl+B in child view;
    // child's own foreground bashes enable Ctrl+B scoped to that child.
    let mut child_snap = crate::tui::app::tests::subagents::snapshot(
        "/root/child-agent",
        tools::AgentStatus::Running,
    );
    child_snap.root_session_id = "root-sid".into();
    child_snap.session_id = "child-sid".into();
    child_snap.active_turn_id = Some("turn-1".into());
    v.set_subagents(&[child_snap]);
    v.open_live_subagent("/root/child-agent".into());
    assert!(!v.subagent_view_stack.is_empty());
    assert!(!v.can_ctrl_b_background());
    assert!(!action_str(&v).contains("Ctrl+B background"));
    assert_eq!(
        v.handle_crossterm(key_mod(KeyCode::Char('b'), KeyModifiers::CONTROL)),
        None
    );
    v.apply_event(&SessionEvent::SubagentTranscript {
        written: None,
        source: None,
        generation: 0,
        agent_id: "child-sid".into(),
        correlation: shell::AgentEventCorrelation {
            root_session_id: "root-sid".into(),
            parent_session_id: Some("root-sid".into()),
            session_id: "child-sid".into(),
            agent_path: "/root/child-agent".into(),
            turn_id: Some("turn-1".into()),
            tool_call_id: None,
        },
        event: Box::new(SessionEvent::ForegroundBashSpawned {
            call_id: "child-bash-1".into(),
        }),
    });
    v.apply_event(&SessionEvent::SubagentTranscript {
        written: None,
        source: None,
        generation: 0,
        agent_id: "child-sid".into(),
        correlation: shell::AgentEventCorrelation {
            root_session_id: "root-sid".into(),
            parent_session_id: Some("root-sid".into()),
            session_id: "child-sid".into(),
            agent_path: "/root/child-agent".into(),
            turn_id: Some("turn-1".into()),
            tool_call_id: None,
        },
        event: Box::new(SessionEvent::ForegroundBashSpawned {
            call_id: "child-bash-2".into(),
        }),
    });
    assert!(v.can_ctrl_b_background());
    assert!(action_str(&v).contains("Ctrl+B background"));
    assert_eq!(
        v.handle_crossterm(key_mod(KeyCode::Char('b'), KeyModifiers::CONTROL)),
        Some(InputEvent::BackgroundSubagentBash {
            root_session_id: "root-sid".into(),
            session_id: "child-sid".into(),
        })
    );
    // Child with can_background_bash = false hides Ctrl+B hint and ignores Ctrl+B even with spawned bash.
    let mut fg_only_snap = crate::tui::app::tests::subagents::snapshot(
        "/root/child-agent",
        tools::AgentStatus::Running,
    );
    fg_only_snap.root_session_id = "root-sid".into();
    fg_only_snap.session_id = "child-sid".into();
    fg_only_snap.active_turn_id = Some("turn-1".into());
    fg_only_snap.can_background_bash = false;
    v.set_subagents(&[fg_only_snap]);
    assert!(!v.can_ctrl_b_background());
    assert!(!action_str(&v).contains("Ctrl+B background"));
    assert_eq!(
        v.handle_crossterm(key_mod(KeyCode::Char('b'), KeyModifiers::CONTROL)),
        None
    );
    v.close_subagent_view();
    assert!(v.subagent_view_stack.is_empty());

    // Extra modifier keys: Ctrl+Alt+B, Super+B, Ctrl+Shift+B must NOT trigger transfer
    assert_eq!(
        v.handle_crossterm(key_mod(
            KeyCode::Char('b'),
            KeyModifiers::CONTROL | KeyModifiers::ALT
        )),
        None
    );
    assert_eq!(
        v.handle_crossterm(key_mod(KeyCode::Char('b'), KeyModifiers::SUPER)),
        None
    );
    assert_eq!(
        v.handle_crossterm(key_mod(
            KeyCode::Char('b'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT
        )),
        None
    );

    // WHEN ALL 7 CONDITIONS HOLD:
    assert!(v.can_ctrl_b_background(), "all 7 conditions now hold");
    let act = action_str(&v);
    assert!(
        act.contains("Ctrl+B background"),
        "footer hint must include 'Ctrl+B background': {act}"
    );

    // Exact Ctrl+b
    assert_eq!(
        v.handle_crossterm(key_mod(KeyCode::Char('b'), KeyModifiers::CONTROL)),
        Some(InputEvent::BackgroundActiveBash)
    );

    // Exact Ctrl+B
    assert_eq!(
        v.handle_crossterm(key_mod(KeyCode::Char('B'), KeyModifiers::CONTROL)),
        Some(InputEvent::BackgroundActiveBash)
    );

    // Exact \u{0002} with empty modifiers
    assert_eq!(
        v.handle_crossterm(key_mod(KeyCode::Char('\u{0002}'), KeyModifiers::NONE)),
        Some(InputEvent::BackgroundActiveBash)
    );

    // Clearing foreground bash disables Ctrl+B transfer
    v.apply_event(&SessionEvent::ForegroundBashCleared {
        call_id: "call-1".into(),
    });
    assert!(!v.can_ctrl_b_background());
    assert_eq!(
        v.handle_crossterm(key_mod(KeyCode::Char('b'), KeyModifiers::CONTROL)),
        None
    );

    // Resetting session clears active_spawned_foreground_bashes
    v.apply_event(&SessionEvent::ForegroundBashSpawned {
        call_id: "call-3".into(),
    });
    assert!(v.can_ctrl_b_background());
    v.reset_for_session();
    assert!(v.active_spawned_foreground_bashes.is_empty());
    assert!(!v.can_ctrl_b_background());
}

#[test]
fn reset_for_session_clears_active_retry_countdown_and_request_tracking() {
    let mut v = TuiView::headless_for_test(90, 25);
    v.begin_turn();
    v.apply_event(&SessionEvent::Retrying {
        request_id: "req-1".into(),
        attempt: 2,
        max_retries: 3,
        delay: Duration::from_secs(4),
        reason: sampler::RetryReasonKind::RateLimited,
    });
    v.apply_event(&SessionEvent::Retrying {
        request_id: "req-2".into(),
        attempt: 2,
        max_retries: 3,
        delay: Duration::from_secs(4),
        reason: sampler::RetryReasonKind::RateLimited,
    });
    let active_line: String = v
        .turn_status
        .line(Instant::now(), 80, None)
        .expect("active retry status line")
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert!(
        active_line.contains("Rate limited · retry 2/3 in "),
        "expected active retry countdown before session switch: {active_line:?}"
    );

    v.reset_for_session();
    assert!(
        v.turn_status.line(Instant::now(), 80, None).is_none(),
        "reset_for_session must clear active TurnStatus retry countdown"
    );

    // Previously retired request_id ("req-1") must no longer be ignored after session switch.
    v.apply_event(&SessionEvent::Retrying {
        request_id: "req-1".into(),
        attempt: 1,
        max_retries: 2,
        delay: Duration::from_secs(3),
        reason: sampler::RetryReasonKind::ServerError,
    });
    let after_req1: String = v
        .turn_status
        .line(Instant::now(), 80, None)
        .expect("req-1 should be accepted after reset_for_session")
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert!(
        after_req1.contains("Server error · retry 1/2 in "),
        "retired_retry_requests must be cleared on reset_for_session: {after_req1:?}"
    );

    // Previously active request_id ("req-2") at a lower attempt must also be accepted after reset_for_session.
    v.reset_for_session();
    assert!(v.turn_status.line(Instant::now(), 80, None).is_none());
    v.apply_event(&SessionEvent::Retrying {
        request_id: "req-2".into(),
        attempt: 1,
        max_retries: 2,
        delay: Duration::from_secs(2),
        reason: sampler::RetryReasonKind::NetworkError,
    });
    let after_req2: String = v
        .turn_status
        .line(Instant::now(), 80, None)
        .expect("req-2 attempt 1 should be accepted after reset_for_session")
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert!(
        after_req2.contains("Network error · retry 1/2 in "),
        "latest_retry_request must be cleared on reset_for_session: {after_req2:?}"
    );
}

#[derive(Clone)]
struct TestMentionClock {
    now: Arc<std::sync::Mutex<Instant>>,
}

impl TestMentionClock {
    fn new(start: Instant) -> Self {
        Self {
            now: Arc::new(std::sync::Mutex::new(start)),
        }
    }

    fn now_fn(&self) -> Arc<dyn Fn() -> Instant + Send + Sync> {
        let now = Arc::clone(&self.now);
        Arc::new(move || *now.lock().unwrap())
    }

    fn advance(&self, delta: Duration) {
        *self.now.lock().unwrap() += delta;
    }
}

struct TestSubagentCwdReader {
    cwds: std::collections::BTreeMap<String, PathBuf>,
}

#[async_trait::async_trait]
impl tools::AgentControl for TestSubagentCwdReader {
    async fn spawn_agent(
        &self,
        _: &str,
        _: String,
        _: Option<&str>,
        _: Option<tools::ForkTurns>,
        _: Option<&str>,
        _: Option<&str>,
        _: Option<&str>,
        _: &str,
        _: &tokio_util::sync::CancellationToken,
    ) -> Result<tools::AgentSpawnResult, tools::SubagentError> {
        Err(tools::SubagentError::Runtime("unused".into()))
    }
    async fn send_agent_message(
        &self,
        _: &str,
        _: String,
        _: tools::AgentMessageMode,
        _: Option<&str>,
        _: &str,
        _: &tokio_util::sync::CancellationToken,
    ) -> Result<tools::AgentSendResult, tools::SubagentError> {
        Err(tools::SubagentError::Runtime("unused".into()))
    }
    async fn interrupt_agent(
        &self,
        _: &str,
        _: Option<&str>,
        _: &str,
        _: &tokio_util::sync::CancellationToken,
    ) -> Result<tools::AgentInterruptResult, tools::SubagentError> {
        Err(tools::SubagentError::Runtime("unused".into()))
    }
    async fn list_agents(
        &self,
        _: Option<&str>,
    ) -> Result<tools::AgentListResult, tools::SubagentError> {
        Ok(tools::AgentListResult { agents: Vec::new() })
    }
    async fn wait_agent(
        &self,
        _: u64,
        _: &tokio_util::sync::CancellationToken,
    ) -> Result<tools::AgentWaitResult, tools::SubagentError> {
        Err(tools::SubagentError::Runtime("unused".into()))
    }
    async fn terminate_agent(
        &self,
        _: &str,
    ) -> Result<tools::TreeCleanupReport, tools::SubagentError> {
        Ok(tools::TreeCleanupReport::default())
    }
    async fn shutdown_descendants(&self) -> Result<tools::TreeCleanupReport, tools::SubagentError> {
        Ok(tools::TreeCleanupReport::default())
    }
    async fn snapshots(&self) -> Result<Vec<tools::AgentSnapshot>, tools::SubagentError> {
        Ok(Vec::new())
    }
    fn has_open_agents(&self) -> bool {
        false
    }
    fn read_transcript(&self, _: &str) -> Result<Vec<ConversationItem>, tools::SubagentError> {
        Ok(Vec::new())
    }
    fn agent_cwd(&self, target_path: &str) -> Option<PathBuf> {
        self.cwds.get(target_path).cloned()
    }
    async fn list_tree_tasks(
        &self,
    ) -> Result<Vec<tools::TaskRecordSnapshot>, tools::SubagentError> {
        Ok(Vec::new())
    }
    async fn read_tree_task_log_page(
        &self,
        _: Option<&str>,
        _: &str,
        _: u64,
        _: usize,
    ) -> Result<tools::TaskLogPage, tools::SubagentError> {
        Err(tools::SubagentError::Runtime("unused".into()))
    }
    async fn kill_tree_task(
        &self,
        _: Option<&str>,
        _: &str,
    ) -> Result<tools::KillOutcome, tools::SubagentError> {
        Err(tools::SubagentError::Runtime("unused".into()))
    }
}

#[test]
fn searching_enter_keeps_draft_and_esc_then_enter_submits() {
    use crate::tui::file_mentions::{MentionWorkerHooks, DEEP_SEARCH_TIMEOUT};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{mpsc, Mutex};

    let dir = tempfile::tempdir().unwrap();
    let clock = TestMentionClock::new(Instant::now());
    let (deep_gate_tx, deep_gate_rx) = mpsc::channel::<()>();
    let deep_gate_rx = Mutex::new(deep_gate_rx);
    let (shallow_started_tx, shallow_started_rx) = mpsc::channel::<()>();
    let (shallow_gate_tx, shallow_gate_rx) = mpsc::channel::<()>();
    let shallow_gate_rx = Mutex::new(shallow_gate_rx);
    let walk_count = Arc::new(AtomicUsize::new(0));
    let walk_count_hook = Arc::clone(&walk_count);

    let hooks = MentionWorkerHooks {
        enumerate_deep: Arc::new(move |_, _, _| {
            let idx = walk_count_hook.fetch_add(1, Ordering::SeqCst);
            if idx == 0 {
                let _ = deep_gate_rx.lock().unwrap().recv();
            } else {
                // Keep walk 2 open until test finishes.
                let _ = deep_gate_rx.lock().unwrap().recv();
            }
            true
        }),
        enumerate_shallow: Arc::new(move |_, _, _| {
            let _ = shallow_started_tx.send(());
            let _ = shallow_gate_rx.lock().unwrap().recv();
            Some(Vec::new())
        }),
        git_dirty: Arc::new(|_| HashSet::new()),
        now: clock.now_fn(),
    };

    let mut v = TuiView::headless_for_test(80, 24);
    v.set_header(None, dir.path());
    v.install_mention_worker_hooks(hooks);

    // 1. While searching with 0 candidates, Enter keeps draft and returns None.
    type_chars(&mut v, "@foo");
    v.draw().unwrap();
    assert!(v.mention_card_open());
    assert!(v.mention_searching);
    assert!(v.mention_hits.is_empty());
    assert!(
        buffer_has(&v, "Searching…"),
        "expected Searching… while waiting:\n{}",
        v.test_backend()
    );
    assert!(!buffer_has(&v, "no files"));
    assert!(!buffer_has(&v, "Enter submit"));
    assert!(v.handle_crossterm(key_enter()).is_none());
    assert_eq!(v.input.buffer(), "@foo");

    // 2. Typing and moving cursor while waiting keep working smoothly.
    type_chars(&mut v, "o");
    assert_eq!(v.input.buffer(), "@fooo");
    v.handle_crossterm(key_code(KeyCode::Left));
    assert_eq!(v.input.cursor(), "@foo".len());
    v.handle_crossterm(key_code(KeyCode::Right));
    assert_eq!(v.input.cursor(), "@fooo".len());

    // 3. Pressing Esc dismisses popup; pressing Enter afterwards submits normally.
    v.handle_crossterm(key_code(KeyCode::Esc));
    v.draw().unwrap();
    assert!(!v.mention_card_open());
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::Line(ref line)) if line == "@fooo"
    ));

    // 4. Deep timeout while shallow fallback is still pending stays in Searching…
    //    and blocks Enter; once shallow finishes with 0 hits, shows "No matching files"
    //    and Enter submits normally.
    let _ = deep_gate_tx.send(());
    v.clear_input();
    type_chars(&mut v, "@bar");
    v.draw().unwrap();
    clock.advance(DEEP_SEARCH_TIMEOUT);
    shallow_started_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("shallow fallback should start after deep deadline");
    v.poll_mention_updates();
    v.draw().unwrap();
    assert!(v.mention_searching);
    assert!(v.mention_hits.is_empty());
    assert!(
        buffer_has(&v, "Searching…"),
        "pending shallow fallback must keep showing Searching…:\n{}",
        v.test_backend()
    );
    assert!(v.handle_crossterm(key_enter()).is_none());
    assert_eq!(v.input.buffer(), "@bar");

    shallow_gate_tx.send(()).unwrap();
    v.drain_mention_updates_for_test(Duration::from_secs(2));
    v.draw().unwrap();
    assert!(!v.mention_searching);
    assert!(v.mention_hits.is_empty());
    assert!(
        buffer_has(&v, "No matching files"),
        "both layers empty must show No matching files:\n{}",
        v.test_backend()
    );
    assert!(buffer_has(&v, "Enter submit"));
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::Line(ref line)) if line == "@bar"
    ));
    let _ = deep_gate_tx.send(());
}

#[test]
fn background_replace_preserves_selected_path_even_outside_top_25() {
    use crate::tui::file_mentions::{MentionWorkerHooks, MAX_MENTION_CANDIDATES};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{mpsc, Mutex};

    let dir = tempfile::tempdir().unwrap();
    let walk_idx = Arc::new(AtomicUsize::new(0));
    let walk_idx_hook = Arc::clone(&walk_idx);
    let (walk2_started_tx, walk2_started_rx) = mpsc::channel::<()>();
    let (walk2_gate_tx, walk2_gate_rx) = mpsc::channel::<()>();
    let walk2_gate_rx = Mutex::new(walk2_gate_rx);
    let (walk3_started_tx, walk3_started_rx) = mpsc::channel::<()>();
    let (walk3_gate_tx, walk3_gate_rx) = mpsc::channel::<()>();
    let walk3_gate_rx = Mutex::new(walk3_gate_rx);

    let hooks = MentionWorkerHooks {
        enumerate_deep: Arc::new(move |_, _, sink| {
            match walk_idx_hook.fetch_add(1, Ordering::SeqCst) {
                0 => sink("target.rs".to_string()) && sink("z_t_long_g_fallback.rs".to_string()),
                1 => {
                    let _ = walk2_started_tx.send(());
                    let _ = walk2_gate_rx.lock().unwrap().recv();
                    for i in 0..30 {
                        if !sink(format!("tg_{i:02}.rs")) {
                            return false;
                        }
                    }
                    sink("target.rs".to_string())
                }
                2 => sink("target.rs".to_string()) && sink("z_t_long_g_fallback.rs".to_string()),
                _ => {
                    let _ = walk3_started_tx.send(());
                    let _ = walk3_gate_rx.lock().unwrap().recv();
                    for i in 0..30 {
                        if !sink(format!("tg_{i:02}.rs")) {
                            return false;
                        }
                    }
                    sink("target.rs".to_string()) && sink("z_t_long_g_fallback.rs".to_string())
                }
            }
        }),
        enumerate_shallow: Arc::new(|_, _, _| Some(Vec::new())),
        git_dirty: Arc::new(|_| HashSet::new()),
        now: Arc::new(Instant::now),
    };

    let mut v = TuiView::headless_for_test(80, 24);
    v.set_header(None, dir.path());
    v.install_mention_worker_hooks(hooks);

    // Seed cache with `target.rs` (index 0) and `z_tg_fallback.rs` (index 1).
    type_chars(&mut v, "@tg");
    v.drain_mention_updates_for_test(Duration::from_secs(2));
    assert_eq!(v.mention_hits[0].path, "target.rs");
    v.handle_crossterm(key_code(KeyCode::Esc));
    v.clear_input();

    // 1. Reopen `@tg`: cached preview shows `target.rs` selected while background walk is gated.
    type_chars(&mut v, "@tg");
    walk2_started_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("walk 2 must start");
    v.draw().unwrap();
    assert_eq!(v.mention_hits[0].path, "target.rs");
    assert_eq!(v.input.mention_index(v.mention_hits.len()), 0);
    assert_eq!(v.mention_selected_path.as_deref(), Some("target.rs"));

    // 2-3. Background arrives with 30 higher-scoring `tg_00..tg_29.rs` + `target.rs` (rank 31).
    // List is capped at 25, still includes and selects `target.rs`, and Enter completes `target.rs`.
    walk2_gate_tx.send(()).unwrap();
    v.drain_mention_updates_for_test(Duration::from_secs(2));
    v.draw().unwrap();
    assert_eq!(v.mention_hits.len(), MAX_MENTION_CANDIDATES);
    assert!(
        v.mention_hits.iter().any(|h| h.path == "target.rs"),
        "retained path must remain in top 25: {:?}",
        v.mention_hits
    );
    let sel_idx = v.input.mention_index(v.mention_hits.len());
    assert_eq!(v.mention_hits[sel_idx].path, "target.rs");
    assert!(v.handle_crossterm(key_enter()).is_none());
    assert_eq!(v.input.buffer(), "@\"target.rs\" ");

    // 4. Moving selection with Down releases pinned `target.rs`; editing out of match clears selection.
    v.clear_input();
    type_chars(&mut v, "@tg");
    v.drain_mention_updates_for_test(Duration::from_secs(2));
    v.handle_crossterm(key_code(KeyCode::Esc));
    v.clear_input();

    type_chars(&mut v, "@tg");
    walk3_started_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("walk 3 must start");
    v.draw().unwrap();
    assert_eq!(v.mention_hits[0].path, "target.rs");
    assert_eq!(v.mention_hits[1].path, "z_t_long_g_fallback.rs");
    v.handle_crossterm(key_code(KeyCode::Down));
    assert_eq!(
        v.mention_selected_path.as_deref(),
        Some("z_t_long_g_fallback.rs")
    );
    walk3_gate_tx.send(()).unwrap();
    v.drain_mention_updates_for_test(Duration::from_secs(2));
    assert_eq!(v.mention_hits.len(), MAX_MENTION_CANDIDATES);
    assert!(
        !v.mention_hits.iter().any(|h| h.path == "target.rs"),
        "unpinned target.rs at rank 31 should drop out once selection moved: {:?}",
        v.mention_hits
    );
    let new_sel = v.input.mention_index(v.mention_hits.len());
    assert_eq!(v.mention_hits[new_sel].path, "z_t_long_g_fallback.rs");

    type_chars(&mut v, "_nomatch");
    v.drain_mention_updates_for_test(Duration::from_secs(2));
    assert!(v.mention_hits.is_empty());
    assert!(v.mention_selected_path.is_none());
}

#[test]
fn stale_results_from_switched_workspace_or_composer_are_dropped() {
    use crate::tui::file_mentions::MentionWorkerHooks;
    use std::sync::{mpsc, Mutex};

    let ws1 = tempfile::tempdir().unwrap();
    let ws2 = tempfile::tempdir().unwrap();
    let child_ws = tempfile::tempdir().unwrap();

    let (ws1_started_tx, ws1_started_rx) = mpsc::channel::<()>();
    let (ws1_gate_tx, ws1_gate_rx) = mpsc::channel::<()>();
    let ws1_gate_rx = Mutex::new(ws1_gate_rx);
    let (child_started_tx, child_started_rx) = mpsc::channel::<()>();
    let (child_gate_tx, child_gate_rx) = mpsc::channel::<()>();
    let child_gate_rx = Mutex::new(child_gate_rx);

    let ws1_root = ws1.path().to_path_buf();
    let ws2_root = ws2.path().to_path_buf();
    let child_root = child_ws.path().to_path_buf();
    let ws1_hook_root = ws1_root.clone();
    let ws2_hook_root = ws2_root.clone();
    let child_hook_root = child_root.clone();

    let hooks = MentionWorkerHooks {
        enumerate_deep: Arc::new(move |root, _, sink| {
            if root == ws1_hook_root {
                let _ = ws1_started_tx.send(());
                let _ = ws1_gate_rx.lock().unwrap().recv();
                sink("ws1_only.rs".to_string())
            } else if root == ws2_hook_root {
                sink("ws2_only.rs".to_string())
            } else if root == child_hook_root {
                let _ = child_started_tx.send(());
                let _ = child_gate_rx.lock().unwrap().recv();
                sink("child_only.rs".to_string())
            } else {
                true
            }
        }),
        enumerate_shallow: Arc::new(|_, _, _| Some(Vec::new())),
        git_dirty: Arc::new(|_| HashSet::new()),
        now: Arc::new(Instant::now),
    };

    let mut v = TuiView::headless_for_test(80, 24);
    v.set_header(None, &ws1_root);
    v.install_mention_worker_hooks(hooks);

    // Part A: Switching workspace via set_header immediately clears old state & drops late results.
    type_chars(&mut v, "@only");
    ws1_started_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("ws1 walk must start");
    assert!(v.mention_searching);

    v.set_header(None, &ws2_root);
    assert!(v.mention_hits.is_empty());
    assert!(!v.mention_searching);
    assert!(v.mention_selected_path.is_none());

    // Release delayed ws1 walk before and after drawing ws2.
    ws1_gate_tx.send(()).unwrap();
    v.poll_mention_updates();
    assert!(!v.mention_hits.iter().any(|h| h.path == "ws1_only.rs"));

    v.draw().unwrap();
    v.drain_mention_updates_for_test(Duration::from_secs(2));
    assert_eq!(
        v.mention_hits
            .iter()
            .map(|h| h.path.as_str())
            .collect::<Vec<_>>(),
        vec!["ws2_only.rs"]
    );

    // Part B: Switching between root and subagent composer invalidates & isolates updates.
    let mut cwds = std::collections::BTreeMap::new();
    cwds.insert("/root/a".to_string(), child_root);
    v.bind_subagent_reader(Some(Arc::new(TestSubagentCwdReader { cwds })));
    let snap = tools::AgentSnapshot {
        root_session_id: "root".into(),
        session_id: "sid-a".into(),
        parent_session_id: "root".into(),
        canonical_path: "/root/a".into(),
        task_name: "a".into(),
        role_name: "default".into(),
        status: tools::AgentStatus::Completed,
        resident: true,
        resumable: true,
        last_turn_id: Some("turn-1".into()),
        active_turn_id: None,
        message: None,
        result_truncated: false,
        session_path: None,
        reload_failure: None,
        task_line: None,
        activity_name: None,
        activity_summary: None,
        segment_started_at: None,
        segment_elapsed_ms: None,
        waiting_for_approval: false,
        can_background_bash: true,
    };
    v.set_subagents(&[snap]);

    v.subagent_open_request = Some("/root/a".into());
    v.draw().unwrap();
    assert_eq!(v.active_subagent_path(), Some("/root/a"));
    type_chars(&mut v, "@only");
    child_started_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("child walk must start");
    assert!(v.mention_searching);

    // Close subagent back to root while child walk is still in flight; then release child walk.
    v.close_subagent_view();
    assert!(v.mention_hits.is_empty());
    assert!(!v.mention_searching);
    child_gate_tx.send(()).unwrap();
    v.poll_mention_updates();
    assert!(!v.mention_hits.iter().any(|h| h.path == "child_only.rs"));

    // Reopen `@only` in root composer -> gets only root's ws2_only.rs, never child_only.rs.
    v.clear_input();
    type_chars(&mut v, "@only");
    v.draw().unwrap();
    v.drain_mention_updates_for_test(Duration::from_secs(2));
    assert_eq!(
        v.mention_hits
            .iter()
            .map(|h| h.path.as_str())
            .collect::<Vec<_>>(),
        vec!["ws2_only.rs"]
    );
}

#[test]
fn reopen_popup_scans_new_renamed_deleted_files() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("initial.rs"), "pub fn init() {}\n").unwrap();
    std::fs::write(dir.path().join("old_name.rs"), "pub fn old() {}\n").unwrap();
    std::fs::write(dir.path().join("to_delete.rs"), "pub fn del() {}\n").unwrap();

    let mut v = TuiView::headless_for_test(80, 24);
    v.set_header(None, dir.path());
    v.set_mention_auto_drain_for_test(false);

    type_chars(&mut v, "@");
    v.drain_mention_updates_for_test(Duration::from_secs(5));
    v.draw().unwrap();
    let before: Vec<&str> = v.mention_hits.iter().map(|h| h.path.as_str()).collect();
    assert!(before.contains(&"initial.rs"), "{before:?}");
    assert!(before.contains(&"old_name.rs"), "{before:?}");
    assert!(before.contains(&"to_delete.rs"), "{before:?}");

    v.handle_crossterm(key_code(KeyCode::Esc));
    v.clear_input();

    std::fs::write(dir.path().join("created.rs"), "pub fn created() {}\n").unwrap();
    std::fs::rename(
        dir.path().join("old_name.rs"),
        dir.path().join("renamed.rs"),
    )
    .unwrap();
    std::fs::remove_file(dir.path().join("to_delete.rs")).unwrap();

    type_chars(&mut v, "@");
    v.drain_mention_updates_for_test(Duration::from_secs(5));
    v.draw().unwrap();
    let after: Vec<&str> = v.mention_hits.iter().map(|h| h.path.as_str()).collect();
    assert!(after.contains(&"initial.rs"), "{after:?}");
    assert!(after.contains(&"created.rs"), "{after:?}");
    assert!(after.contains(&"renamed.rs"), "{after:?}");
    assert!(!after.contains(&"old_name.rs"), "{after:?}");
    assert!(!after.contains(&"to_delete.rs"), "{after:?}");
    assert!(buffer_has(&v, "created.rs"));
    assert!(buffer_has(&v, "renamed.rs"));
    assert!(!buffer_has(&v, "old_name.rs"));
    assert!(!buffer_has(&v, "to_delete.rs"));
}

#[tokio::test]
async fn unlisted_full_path_still_resolves_via_workspace_mentions() {
    use crate::tui::file_mentions::MAX_MENTION_CANDIDATES;

    let dir = tempfile::tempdir().unwrap();
    for i in 0..30 {
        std::fs::write(
            dir.path().join(format!("alpha_{i:02}.txt")),
            format!("item {i}"),
        )
        .unwrap();
    }
    std::fs::write(
        dir.path().join("alpha_zz_unlisted.txt"),
        "UNLISTED_SENTINEL_DATA",
    )
    .unwrap();

    let mut v = TuiView::headless_for_test(80, 24);
    v.set_header(None, dir.path());
    v.set_mention_auto_drain_for_test(false);

    // Typing `@alpha` caps displayed candidates at 25 and excludes `alpha_zz_unlisted.txt`.
    type_chars(&mut v, "@alpha");
    v.drain_mention_updates_for_test(Duration::from_secs(5));
    assert_eq!(v.mention_hits.len(), MAX_MENTION_CANDIDATES);
    assert!(
        !v.mention_hits
            .iter()
            .any(|h| h.path == "alpha_zz_unlisted.txt"),
        "unlisted file should fall outside top 25: {:?}",
        v.mention_hits
    );

    // User finishes typing the full valid path, dismisses popup, and submits.
    type_chars(&mut v, "_zz_unlisted.txt");
    v.handle_crossterm(key_code(KeyCode::Esc));
    let submitted = match v.handle_crossterm(key_enter()) {
        Some(InputEvent::Line(text)) => text,
        other => panic!("expected submitted line, got {other:?}"),
    };
    assert_eq!(submitted, "@alpha_zz_unlisted.txt");

    let user_msg = captured_mention_message(dir.path(), submitted).await;
    assert!(
        user_msg.contains("<attached_file path=\"alpha_zz_unlisted.txt\">\nUNLISTED_SENTINEL_DATA\n</attached_file>"),
        "expected exact workspace attachment for unlisted file, got:\n{user_msg}"
    );
}

async fn captured_mention_message(dir: &Path, submitted: String) -> String {
    let chat = chat::ChatStateHandle::spawn(dir.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, probe) = sampler::scripted_handle(vec![sampler::ScriptedResponse::Events(vec![
        sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response: protocol::ConversationResponse::assistant("done", vec![]),
        },
    ])]);
    let handle = shell::AgentHost::new_session_with_handles(
        dir.to_path_buf(),
        sampler,
        chat,
        Arc::new(tools::AtomicPermission::allow_all()),
        shell::SessionWiring::new(protocol::ProviderScope::new(
            protocol::ApiBackend::ChatCompletions,
            "test",
            "gpt-5",
        )),
    );
    let (tx, rx) = tokio::sync::oneshot::channel();
    handle.send(shell::SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "mention-test".into(),
        text: submitted,
        image_spans: Vec::new(),
        route: shell::FollowUpRoute::Queue,
        respond_to: tx,
    });
    let outcome = tokio::time::timeout(Duration::from_secs(5), rx)
        .await
        .expect("turn timeout")
        .expect("turn outcome channel");
    assert!(matches!(outcome, shell::TurnOutcome::Completed { .. }));

    let requests = probe.captured_requests();
    let user_msg = requests[0]
        .items
        .iter()
        .find_map(|item| match item {
            ConversationItem::User(u) if u.content.contains("<attached_file") => {
                Some(u.content.clone())
            }
            _ => None,
        })
        .expect("user message with mention in captured request");
    handle.send(shell::SessionCommand::Shutdown);
    user_msg
}

#[test]
fn cjk_key_input_inserts_and_advances_cursor_by_display_width() {
    let mut v = TuiView::headless_for_test(80, 24);
    assert_eq!(
        v.handle_crossterm(Event::Key(KeyEvent::new(
            KeyCode::Char('你'),
            KeyModifiers::NONE
        ))),
        None
    );
    assert_eq!(
        v.handle_crossterm(Event::Key(KeyEvent::new(
            KeyCode::Char('好'),
            KeyModifiers::NONE
        ))),
        None
    );
    assert_eq!(v.input.buffer(), "你好");
    v.draw().unwrap();
    let inner = v.geometry.input_area.inner(Margin::new(1, 1));
    assert!(
        buffer_blob(&v).contains("› 你好"),
        "expected CJK text in composer\n{}",
        v.test_backend()
    );
    // "› " (2 cols) + "你好" (4 cols) => cursor at column 6 inside the input area.
    v.test_backend_mut()
        .assert_cursor_position(Position::new(inner.x + 6, inner.y));
}

#[test]
fn question_mark_help_accepts_plain_and_shift_modifiers() {
    let mut v = TuiView::headless_for_test(80, 24);
    assert_eq!(
        v.handle_crossterm(Event::Key(KeyEvent::new(
            KeyCode::Char('?'),
            KeyModifiers::NONE
        ))),
        Some(InputEvent::Line("/help".into()))
    );
    assert_eq!(
        v.handle_crossterm(Event::Key(KeyEvent::new(
            KeyCode::Char('?'),
            KeyModifiers::SHIFT
        ))),
        Some(InputEvent::Line("/help".into()))
    );
    assert_eq!(
        v.handle_crossterm(Event::Key(KeyEvent::new(
            KeyCode::Char('?'),
            KeyModifiers::CONTROL
        ))),
        None
    );
    assert_eq!(v.input.buffer(), "");
}

#[test]
fn composer_paste_normalizes_cr_and_crlf_newlines() {
    let mut v = TuiView::headless_for_test(80, 24);
    assert!(v
        .handle_crossterm(Event::Paste("line one\rline two\r\nline three".into()))
        .is_none());
    assert_eq!(v.input.buffer(), "line one\nline two\nline three");
}
