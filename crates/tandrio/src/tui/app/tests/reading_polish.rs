use super::*;

#[test]
fn modal_notice_keeps_the_status_hint_and_returns_above_input_after_close() {
    for (width, height) in [(42, 12), (52, 18)] {
        for (kind, open) in [
            (
                OverlayKind::Skills,
                OverlayOpen::Skills { items: Vec::new() },
            ),
            (
                OverlayKind::Mcps,
                OverlayOpen::Mcps {
                    servers: Vec::new(),
                },
            ),
            (OverlayKind::Tasks, OverlayOpen::Tasks { tasks: Vec::new() }),
        ] {
            let mut v = TuiView::headless_for_test(width, height);
            v.replace_items(&[ConversationItem::assistant("Keep this reply.", vec![])]);
            let entries = v.transcript.entries().len();
            v.overlay(OverlayCommand::Open(open));
            let error = "读取配置失败，请检查目录权限与服务设置。".repeat(10);
            v.toast(&error, Duration::from_secs(6), ToastKind::Danger);
            v.draw().unwrap();
            let popup = v.overlays.modal_chrome.popup_area.unwrap();
            let row = find_row(&v, "/status").expect("long notice retains its detail hint");
            assert_eq!(row, popup.bottom() - 1);
            assert_eq!(v.test_backend().buffer()[(popup.x, row)].symbol(), "╰");
            assert_eq!(
                v.test_backend().buffer()[(popup.right() - 1, row)].symbol(),
                "╯"
            );
            assert_eq!(v.notifications.back().unwrap().0, error);
            v.overlay(OverlayCommand::Close(kind));
            v.draw().unwrap();
            let row = find_row(&v, "/status").unwrap();
            assert!(row < v.geometry.input_area.y);
            assert_eq!(v.transcript.entries().len(), entries);
        }
    }
}

#[test]
fn polish_popup_clears_both_wide_edges_without_resetting_the_backdrop() {
    use ratatui::buffer::Buffer;
    let mut buffer = Buffer::empty(Rect::new(0, 0, 12, 3));
    buffer.set_style(buffer.area, Style::default().bg(rgb(USER_BG)));
    buffer.set_string(1, 1, "界", Style::default());
    buffer.set_string(7, 1, "👩‍💻", Style::default());
    crate::tui::card::clear_overlay_area(&mut buffer, Rect::new(2, 0, 6, 3));
    for x in [1, 8] {
        assert_eq!(buffer[(x, 1)].symbol(), " ");
        assert_eq!(buffer[(x, 1)].bg, rgb(USER_BG), "backdrop at {x}");
    }
}

#[test]
fn polish_short_file_menu_preserves_reply_and_scrolls_to_later_files() {
    for (width, height) in [(52, 18), (42, 12)] {
        let mut v = TuiView::headless_for_test(width, height);
        v.replace_items(&[ConversationItem::assistant(
            "Keep this reply visible.",
            vec![],
        )]);
        v.stub_mention_listing(
            (0..25).map(|i| format!("src/file_{i:02}.rs")).collect(),
            false,
        );
        v.handle_crossterm(key('@'));
        v.draw().unwrap();
        let card = v.geometry.card_layout.as_ref().unwrap();
        assert!(card.body.height <= 5, "{}", v.test_backend());
        assert!(
            buffer_has(&v, "Keep this reply visible."),
            "{}",
            v.test_backend()
        );
        for _ in 0..15 {
            v.handle_crossterm(key_code(KeyCode::Down));
        }
        v.draw().unwrap();
        let selected = v.input.mention_index(25);
        assert!(selected >= 15);
        assert!(v
            .geometry
            .card_layout
            .as_ref()
            .unwrap()
            .visible_body
            .contains(&selected));
        v.handle_crossterm(key_enter());
        assert!(v
            .input_text()
            .contains(&format!("src/file_{selected:02}.rs")));
        assert!(!v.mention_card_open());
    }
}

#[test]
fn polish_cjk_bold_and_numbered_lists_do_not_leave_orphan_prefixes() {
    for width in [38, 48] {
        for text in [
            "核心是 **模型、配置路径和连接超时**。我把参数表留在这条回复里，便于核对所有覆盖关系。",
            "1. 读取项目配置并核对模型名称、连接超时时间和环境变量的覆盖关系，确认这些参数都能按预期生效。",
        ] {
            let mut v = TuiView::headless_for_test(52, 18);
            v.replace_items(&[ConversationItem::assistant(text, vec![])]);
            let lines = crate::tui::render_entry_painted(&v.transcript.entries()[0], width);
            let first = lines[0].visual_text();
            assert!(UnicodeWidthStr::width(first.as_str()) >= width - 3, "{lines:?}");
            assert!(lines.iter().all(|line| UnicodeWidthStr::width(line.visual_text().as_str()) <= width));
            if text.starts_with("1.") {
                assert!(lines[1..].iter().all(|line| line.visual_text().starts_with("   ")), "{lines:?}");
            }
        }
    }
}

#[test]
fn polish_popup_borders_survive_wide_background_glyphs_and_resize() {
    let text = (0..30)
        .map(|_| format!("x{}\n", "界".repeat(80)))
        .collect::<String>();
    let mut v = TuiView::headless_for_test(118, 34);
    v.replace_items(&[ConversationItem::assistant(text, vec![])]);
    v.draw().unwrap();
    let before = v.test_backend().buffer().clone();
    v.overlay(OverlayCommand::Open(OverlayOpen::Help {
        session_id: "session".into(),
    }));
    for (width, height) in [(118, 34), (80, 24), (52, 18), (118, 34)] {
        v.test_backend_mut().resize(width, height);
        v.handle_crossterm(Event::Resize(width, height));
        v.draw().unwrap();
        let popup = v.overlays.modal_chrome.popup_area.unwrap();
        let buffer = v.test_backend().buffer();
        for y in popup.y + 1..popup.bottom() - 1 {
            assert_eq!(
                buffer[(popup.x, y)].symbol(),
                "│",
                "left border at {width}x{height}, row {y}\n{}",
                v.test_backend()
            );
            assert_eq!(
                buffer[(popup.right() - 1, y)].symbol(),
                "│",
                "right border at {width}x{height}, row {y}\n{}",
                v.test_backend()
            );
            if popup.x > 0 {
                assert!(
                    UnicodeWidthStr::width(buffer[(popup.x - 1, y)].symbol()) <= 1,
                    "wide glyph crosses popup edge"
                );
            }
        }
    }
    v.handle_crossterm(key_code(KeyCode::Esc));
    v.draw().unwrap();
    let visible_rows = |buffer: &ratatui::buffer::Buffer| {
        (0..buffer.area.height)
            .map(|y| {
                let mut row = String::new();
                let mut x = 0;
                while x < buffer.area.width {
                    let symbol = buffer[(x, y)].symbol();
                    row.push_str(symbol);
                    x += (UnicodeWidthStr::width(symbol) as u16).max(1);
                }
                row
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        visible_rows(v.test_backend().buffer()),
        visible_rows(&before)
    );
    assert!(v.overlays.help.is_none());
}

#[tokio::test]
async fn polish_status_details_scroll_return_and_copy_the_complete_error() {
    let error = format!(
        "FIRST_DETAIL {} LAST_DETAIL",
        "读取配置失败，请检查项目路径和文件权限。".repeat(20)
    );
    let clipboard = MemoryClipboard::new();
    let mut v = TuiView::headless_for_test(42, 12);
    v.set_clipboard(clipboard.clone());
    v.toast(&error, Duration::from_secs(6), ToastKind::Danger);
    v.overlay(OverlayCommand::Open(OverlayOpen::Status {
        lines: Vec::new(),
    }));
    v.draw().unwrap();
    v.handle_crossterm(key_code(KeyCode::Right));
    v.draw().unwrap();
    assert!(buffer_has(&v, "FIRST_DETAIL"), "{}", v.test_backend());
    for _ in 0..100 {
        v.handle_crossterm(key_code(KeyCode::PageDown));
        v.draw().unwrap();
    }
    assert!(buffer_has(&v, "LAST_DETAIL"), "{}", v.test_backend());
    v.handle_crossterm(key_enter());
    tokio::time::timeout(Duration::from_secs(1), async {
        while clipboard.texts().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(clipboard.texts(), [error]);
    v.handle_crossterm(key_code(KeyCode::Esc));
    v.draw().unwrap();
    assert!(
        v.overlay_open(OverlayKind::Status),
        "Esc returns to the status list before closing it"
    );
    v.handle_crossterm(key_code(KeyCode::Esc));
    assert!(!v.overlay_open(OverlayKind::Status));
}

#[test]
fn polish_truncated_errors_show_a_status_detail_hint() {
    let mut v = TuiView::headless_for_test(52, 18);
    v.toast(
        "Cannot delete session: permission denied while opening the selected history file.",
        Duration::from_secs(6),
        ToastKind::Danger,
    );
    v.draw().unwrap();
    assert!(buffer_has(&v, "/status"), "{}", v.test_backend());
    assert!(buffer_has(&v, "…"), "{}", v.test_backend());
}

#[test]
fn polish_empty_overlays_are_compact_and_keep_complete_guidance() {
    for (width, height) in [(42, 12), (52, 18), (80, 24), (118, 34)] {
        for (open, required) in [
            (
                OverlayOpen::Mcps {
                    servers: Vec::new(),
                },
                vec!["~/.tandrio/config.toml"],
            ),
            (
                OverlayOpen::Skills { items: Vec::new() },
                vec![".tandrio/skills", ".agents/skills", "~/.tandrio/skills"],
            ),
            (
                OverlayOpen::Tasks { tasks: Vec::new() },
                vec!["No background tasks"],
            ),
        ] {
            let mut v = TuiView::headless_for_test(width, height);
            v.overlay(OverlayCommand::Open(open));
            v.draw().unwrap();
            let popup = v.overlays.modal_chrome.popup_area.unwrap();
            assert!(
                popup.height <= 10 && popup.height < height,
                "{}",
                v.test_backend()
            );
            let content = (popup.y + 1..popup.bottom() - 1)
                .map(|y| {
                    buffer_row_in(&v, popup.inner(Margin::new(1, 0)), y)
                        .trim()
                        .to_string()
                })
                .collect::<String>();
            for text in required {
                assert!(content.contains(text), "missing {text}: {content}");
            }
            assert!(!buffer_has(&v, "/ to search"));
            assert!(!buffer_has(&v, "space toggle"));
            assert!(!buffer_has(&v, "x stop"));
            v.handle_crossterm(key('q'));
            v.handle_crossterm(Event::Paste("query".into()));
            v.handle_crossterm(key_code(KeyCode::Esc));
            assert!(!v.modal_overlay_open());
        }
    }
}

#[test]
fn polish_refresh_to_empty_dismisses_hidden_search_and_skills_can_reload() {
    let server = McpsOverlayRow {
        name: "demo".into(),
        status: McpServerStatus::Ready,
        tool_count: 0,
        last_error: None,
        tools: Vec::new(),
    };
    for (open, empty, kind) in [
        (
            OverlayOpen::Mcps {
                servers: vec![server],
            },
            OverlayRefresh::Mcps {
                servers: Vec::new(),
            },
            OverlayKind::Mcps,
        ),
        (
            OverlayOpen::Skills {
                items: vec![overlay_item(
                    overlay_skill(true, true),
                    SkillModalGroup::Project,
                )],
            },
            OverlayRefresh::Skills { items: Vec::new() },
            OverlayKind::Skills,
        ),
    ] {
        let mut v = TuiView::headless_for_test(52, 18);
        let populated = match &open {
            OverlayOpen::Mcps { servers } => OverlayRefresh::Mcps {
                servers: servers.clone(),
            },
            OverlayOpen::Skills { items } => OverlayRefresh::Skills {
                items: items.clone(),
            },
            _ => unreachable!(),
        };
        v.overlay(OverlayCommand::Open(open));
        v.handle_crossterm(key('/'));
        for ch in "needle".chars() {
            v.handle_crossterm(key(ch));
        }
        v.overlay(OverlayCommand::Refresh(empty.clone()));
        v.draw().unwrap();
        if kind == OverlayKind::Skills {
            assert!(buffer_has(&v, "r reload"));
            assert_eq!(v.handle_crossterm(key('r')), Some(InputEvent::SkillsReload));
        }
        v.overlay(OverlayCommand::Refresh(populated));
        v.draw().unwrap();
        let expected = if kind == OverlayKind::Skills {
            "review"
        } else {
            "demo"
        };
        assert!(
            buffer_has(&v, expected),
            "empty state must not retain a hidden search"
        );
        v.overlay(OverlayCommand::Refresh(empty));
        v.handle_crossterm(key_code(KeyCode::Esc));
        assert!(!v.overlay_open(kind));
    }
}

#[test]
fn polish_code_wrap_preserves_leading_internal_and_trailing_spaces() {
    use crate::tui::text_selection::{selected_text, TextPoint, TextSelection};
    for code in [
        " abcdefghijklmnopqrstuvwxyz  ",
        "    abcdefghijklmnopqrstuvwxyz   tail  ",
        "  a   b  \n\n ccccccccccccccccccccccccccccccccccc ",
    ] {
        let mut v = TuiView::headless_for_test(42, 12);
        v.replace_items(&[ConversationItem::assistant(
            format!("```text\n{code}\n```"),
            vec![],
        )]);
        let lines = crate::tui::render_entry_painted(&v.transcript.entries()[0], 24);
        let copied = selected_text(
            TextSelection {
                anchor: TextPoint { line: 0, column: 0 },
                head: TextPoint {
                    line: lines.len() - 1,
                    column: 23,
                },
            },
            |index| lines.get(index).and_then(|line| line.selectable.clone()),
        )
        .unwrap();
        assert_eq!(copied, code);
    }
}

#[test]
fn polish_lists_keep_the_first_long_inline_word_beside_the_number() {
    for content in [
        "averylongconfigurationkeywithoutanyspaces",
        "这是一个很长很长的中文路径没有空格",
    ] {
        let mut v = TuiView::headless_for_test(42, 12);
        v.replace_items(&[ConversationItem::assistant(
            format!("1. `{content}`"),
            vec![],
        )]);
        let lines = crate::tui::render_entry_painted(&v.transcript.entries()[0], 24);
        assert!(
            lines[0].visual_text().trim().len() > "1.".len(),
            "orphan list marker"
        );
    }
}

#[test]
fn polish_narrow_table_resize_keeps_the_current_record() {
    let mut src =
        "| 参数 | 默认值 | 配置项 | 来源 | 作用 | 说明 |\n|---|---|---|---|---|---|\n".to_string();
    for n in 1..=30 {
        src.push_str(&format!(
            "| key{n} | 30 秒 | timeout | 项目文件 | 连接 | note_{n} |\n"
        ));
    }
    let mut v = TuiView::headless_for_test(42, 18);
    v.replace_items(&[ConversationItem::assistant(src, vec![])]);
    v.draw().unwrap();
    let offset = (0..v.scrollback.total_lines())
        .find(|&index| {
            v.scrollback
                .painted_line(index)
                .is_some_and(|line| line.visual_text().contains("说明: note_12"))
        })
        .unwrap();
    v.follow = false;
    v.scroll = offset;
    v.anchor = v.scrollback.anchor_at(offset);
    v.draw().unwrap();
    for width in [38, 100, 42] {
        v.test_backend_mut().resize(width, 18);
        v.handle_crossterm(Event::Resize(width, 18));
        v.draw().unwrap();
        let first = v.first_content_line(v.scroll, v.page as usize).unwrap();
        let line = v.scrollback.painted_line(first).unwrap().visual_text();
        let current_record = if width == 42 { "key12" } else { "note_12" };
        assert!(
            line.contains(current_record),
            "lost current record at {width}: {line}"
        );
    }
}

#[test]
fn polish_multiline_draft_still_leaves_reply_above_file_menu() {
    let mut v = TuiView::headless_for_test(42, 12);
    v.replace_items(&[ConversationItem::assistant(
        (0..20)
            .map(|n| format!("Reply line {n}\n"))
            .collect::<String>(),
        vec![],
    )]);
    v.stub_mention_listing((0..25).map(|n| format!("file{n:02}.rs")).collect(), false);
    v.set_input("a\nb\nc\nd\n");
    v.handle_crossterm(key('@'));
    v.draw().unwrap();
    assert!(buffer_has(&v, "Reply line"), "{}", v.test_backend());
    assert!(v.geometry.card_layout.as_ref().unwrap().body.height > 0);
    for _ in 0..15 {
        v.handle_crossterm(key_code(KeyCode::Down));
    }
    v.draw().unwrap();
    let selected = v.input.mention_index(25);
    assert!(v
        .geometry
        .card_layout
        .as_ref()
        .unwrap()
        .visible_body
        .contains(&selected));
    v.handle_crossterm(key_enter());
    assert_eq!(
        v.input_text(),
        format!("a\nb\nc\nd\n@\"file{selected:02}.rs\" ")
    );
}

#[test]
fn polish_multiline_error_summary_always_marks_hidden_details() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.toast(
        "Short first line\nThe next line has more diagnostic details.",
        Duration::from_secs(6),
        ToastKind::Danger,
    );
    v.draw().unwrap();
    assert!(buffer_has(&v, "…"));
    assert!(buffer_has(&v, "/status"));
}

#[test]
fn polish_tiny_empty_overlay_requests_resize_instead_of_clipping_setup() {
    let mut v = TuiView::headless_for_test(20, 6);
    v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
        items: Vec::new(),
    }));
    v.draw().unwrap();
    assert!(buffer_has(&v, "Resize"));
    assert!(buffer_has(&v, "Esc"));
}

#[test]
fn polish_table_record_titles_and_empty_fields_keep_their_record_on_resize() {
    let mut src =
        "| 参数 | 默认值 | 配置项 | 来源 | 作用 | 说明 |\n|---|---|---|---|---|---|\n".to_string();
    for n in 1..=30 {
        src.push_str(&format!(
            "| key{n} | 30 秒 | timeout | | 连接 | note_{n} |\n"
        ));
    }
    let row_start = src.find("| key12 |").unwrap() as u64;
    let row_end = src.find("| key13 |").unwrap() as u64;
    for empty_field in [false, true] {
        let mut v = TuiView::headless_for_test(42, 18);
        v.replace_items(&[ConversationItem::assistant(src.clone(), vec![])]);
        v.draw().unwrap();
        let title = (0..v.scrollback.total_lines())
            .find(|&index| {
                v.scrollback
                    .painted_line(index)
                    .is_some_and(|line| line.visual_text() == "Row 12")
            })
            .unwrap();
        let offset = if empty_field {
            (title + 1..title + 7)
                .find(|&index| {
                    v.scrollback
                        .painted_line(index)
                        .is_some_and(|line| line.visual_text().starts_with("来源:"))
                })
                .unwrap()
        } else {
            title
        };
        v.follow = false;
        v.scroll = offset;
        v.anchor = v.scrollback.anchor_at(offset);
        v.draw().unwrap();
        for width in [38, 100, 42] {
            v.test_backend_mut().resize(width, 18);
            v.handle_crossterm(Event::Resize(width, 18));
            v.draw().unwrap();
            let first = v.first_content_line(v.scroll, v.page as usize).unwrap();
            let line = v.scrollback.painted_line(first).unwrap().visual_text();
            let AnchorPoint::Content { source_offset, .. } =
                v.scrollback.anchor_at(first).unwrap().point
            else {
                panic!("record lost its source anchor at {width}: {line}");
            };
            assert!(
                (row_start..row_end).contains(&source_offset),
                "lost record at {width}, empty={empty_field}: {line}"
            );
        }
    }
}

#[test]
fn polish_short_status_details_do_not_fill_the_card_with_blank_rows() {
    let mut v = TuiView::headless_for_test(52, 18);
    v.overlay(OverlayCommand::Open(OverlayOpen::Status {
        lines: vec![("error".into(), "Short error details.".into())],
    }));
    v.handle_crossterm(key_code(KeyCode::Right));
    v.draw().unwrap();
    assert!(v.geometry.card_layout.as_ref().unwrap().outer.height <= 4);
    assert!(buffer_has(&v, "Short error details."));
}

#[test]
fn polish_fenced_code_has_language_colors_and_indented_copyable_continuations() {
    use crate::tui::text_selection::{selected_text, TextPoint, TextSelection};
    let code = "    let timeout = std::env::var(\"TANDRIO_CONNECTION_TIMEOUT\").unwrap_or_else(|_| \"30\".into());";
    let src = format!("```rust\n{code}\n```");
    for width in [24, 38, 48] {
        let mut v = TuiView::headless_for_test(52, 18);
        v.replace_items(&[ConversationItem::assistant(src.clone(), vec![])]);
        let lines = crate::tui::render_entry_painted(&v.transcript.entries()[0], width);
        assert!(lines[0].visual_text().contains("rust"));
        assert!(lines
            .iter()
            .flat_map(|line| &line.spans)
            .any(|span| span.style.role == SpanRole::CodeBlock && span.style.fg.is_some()));
        assert!(
            lines
                .iter()
                .any(|line| line.visual_text().starts_with("│     ↳ ")),
            "missing indented continuation"
        );
        assert!(lines
            .iter()
            .all(|line| UnicodeWidthStr::width(line.visual_text().as_str()) <= width));
        let copied = selected_text(
            TextSelection {
                anchor: TextPoint { line: 0, column: 0 },
                head: TextPoint {
                    line: lines.len() - 1,
                    column: width - 1,
                },
            },
            |index| lines.get(index).and_then(|line| line.selectable.clone()),
        )
        .unwrap();
        assert_eq!(copied, code);
        for span in lines.iter().flat_map(|line| &line.spans) {
            if let Some(range) = &span.source_range {
                assert_eq!(&src[range.start as usize..range.end as usize], span.text);
            }
        }
    }
}

#[test]
fn polish_code_block_chrome_is_visible_in_the_terminal() {
    let mut v = TuiView::headless_for_test(52, 18);
    v.replace_items(&[ConversationItem::assistant("```rust\n    let path = very_long_function_name_that_exceeds_the_terminal_width_and_needs_wrapping();\n```", vec![])]);
    v.draw().unwrap();
    assert!(
        buffer_has(&v, "rust"),
        "language header missing\n{}",
        v.test_backend()
    );
    assert!(
        buffer_has(&v, "↳"),
        "continuation marker missing\n{}",
        v.test_backend()
    );
}

#[test]
fn polish_narrow_tables_use_readable_labeled_records() {
    let src = "| 参数 | 默认值 | 配置项 | 来源 | 作用 | 说明 |\n| --- | --- | --- | --- | --- | --- |\n| 超时 | 30 秒 | timeout | 项目文件 | 连接 | 可覆盖 |\n| 重试 | 3 次 | retry | 命令行 | 容错 | 指数退避 |";
    let mut v = TuiView::headless_for_test(52, 18);
    v.replace_items(&[ConversationItem::assistant(src, vec![])]);
    for width in [24, 38] {
        let lines = crate::tui::render_entry_painted(&v.transcript.entries()[0], width);
        let text: Vec<_> = lines.iter().map(|line| line.visual_text()).collect();
        assert!(
            text.iter().any(|line| line.contains("参数: 超时")),
            "{text:?}"
        );
        assert!(
            text.iter().any(|line| line.contains("说明: 指数退避")),
            "{text:?}"
        );
        assert!(text
            .iter()
            .all(|line| UnicodeWidthStr::width(line.as_str()) <= width));
        assert!(!text.iter().any(|line| line.contains("---")));
        for span in lines.iter().flat_map(|line| &line.spans) {
            if let Some(range) = &span.source_range {
                assert_eq!(&src[range.start as usize..range.end as usize], span.text);
            }
        }
    }
    let wide = crate::tui::render_entry_painted(&v.transcript.entries()[0], 100);
    assert!(wide.iter().any(|line| line.visual_text().contains('│')));
}
