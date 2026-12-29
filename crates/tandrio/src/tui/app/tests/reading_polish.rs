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
    let first = find_row(&v, "Cannot delete session").unwrap();
    assert!(buffer_row(&v, first + 1).contains("selected history file."));
    assert!(!buffer_has(&v, "/status"));

    // With only one row available the same error needs a details shortcut.
    v.test_backend_mut().resize(52, 8);
    v.handle_crossterm(Event::Resize(52, 8));
    v.draw().unwrap();
    assert!(buffer_has(&v, "… · /status"), "{}", v.test_backend());
    assert!(!buffer_has(&v, "selected history file."));
}

#[test]
fn polish_empty_overlays_keep_large_geometry_and_center_complete_guidance() {
    for (width, height) in [(42, 12), (52, 18), (80, 24), (118, 34)] {
        for (open, required) in [
            (
                OverlayOpen::Mcps {
                    servers: Vec::new(),
                },
                vec!["Add MCP server", "View configuration"],
            ),
            (
                OverlayOpen::Skills { items: Vec::new() },
                vec!["Create a skill", "View skill directories"],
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
            let area = v.overlays.modal_chrome.available_area.unwrap();
            let (expected, body, _) = crate::tui::modal_window::modal_regions(
                area,
                &crate::tui::modal_window::ModalSizing::large(),
                &["Esc close"],
            );
            assert_eq!(popup, expected, "{}", v.test_backend());
            assert!(v.overlays.modal_chrome.close_button_rect.is_some());
            assert!(v.overlays.modal_chrome.search_bar_rect.is_none());
            let actions = if v.overlays.tasks.is_some() { 0 } else { 2 };
            assert_eq!(v.geometry.modal_row_hits.len(), actions);
            let occupied: Vec<_> = (body.y..body.bottom())
                .filter(|&y| !buffer_row_in(&v, body, y).trim().is_empty())
                .collect();
            assert!(!occupied.is_empty());
            let top = occupied[0] - body.y;
            let bottom = body.bottom() - occupied.last().unwrap() - 1;
            assert!(top.abs_diff(bottom) <= 1, "{}", v.test_backend());
            for y in occupied {
                let row = buffer_row_in(&v, body, y);
                assert!(
                    row.trim_start().len().abs_diff(row.trim_end().len()) <= 1,
                    "{row:?}"
                );
            }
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
            assert!(!buffer_has(&v, "Type to search"));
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
        v.draw().unwrap();
        let populated_area = v.overlays.modal_chrome.popup_area;
        v.handle_crossterm(key('/'));
        for ch in "needle".chars() {
            v.handle_crossterm(key(ch));
        }
        v.draw().unwrap();
        assert_eq!(v.overlays.modal_chrome.popup_area, populated_area);
        assert!(buffer_has(&v, "No matches"));
        assert!(!buffer_has(&v, "↓ results"));
        assert!(buffer_has(&v, "Esc clear"));
        v.overlay(OverlayCommand::Refresh(empty.clone()));
        v.draw().unwrap();
        assert_eq!(v.overlays.modal_chrome.popup_area, populated_area);
        assert!(v.overlays.modal_chrome.search_bar_rect.is_none());
        if kind == OverlayKind::Skills {
            assert!(buffer_has(&v, "Ctrl+R reload"));
            assert_eq!(v.handle_crossterm(key('r')), None);
            assert_eq!(
                v.handle_crossterm(key_mod(KeyCode::Char('r'), KeyModifiers::CONTROL)),
                Some(InputEvent::SkillsReload)
            );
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
    let first = find_row(&v, "Short first line").unwrap();
    assert!(buffer_row(&v, first + 1).contains("The next line has more diagnostic details."));
    assert!(!buffer_has(&v, "/status"));

    v.toast(
        "Short first line\nSecond line\nThird line\nMore diagnostic details.",
        Duration::from_secs(6),
        ToastKind::Danger,
    );
    v.draw().unwrap();
    let first = find_row(&v, "Short first line").unwrap();
    assert!(buffer_row(&v, first + 2).contains("Third line… · /status"));
    assert!(!buffer_has(&v, "More diagnostic details."));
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
fn polish_short_status_details_stay_in_the_status_modal() {
    let mut v = TuiView::headless_for_test(52, 18);
    v.overlay(OverlayCommand::Open(OverlayOpen::Status {
        lines: vec![(
            crate::ui::StatusKey::Notification("error".into()),
            "Short error details.".into(),
        )],
    }));
    v.handle_crossterm(key_code(KeyCode::Right));
    v.draw().unwrap();
    assert!(v.overlays.modal_chrome.popup_area.is_some());
    assert!(buffer_has(&v, "Status · error"));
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

#[test]
fn modal_hovers_follow_visible_rows_across_themes_without_selecting() {
    for theme in [
        ThemePreference::Terminal,
        ThemePreference::Paper,
        ThemePreference::Oscura,
        ThemePreference::NeonPink,
        ThemePreference::KittyPink,
    ] {
        for (w, h) in [(46, 14), (100, 32)] {
            let mut v = TuiView::headless_for_test(w, h);
            v.set_theme(theme);
            v.set_input("typed text");
            v.draw().unwrap();
            let y = find_row(&v, "typed text").unwrap();
            let x = buffer_row(&v, y).chars().position(|ch| ch == 't').unwrap() as u16;
            let expected = if theme == ThemePreference::Terminal {
                Color::Reset
            } else {
                rgb(theme.colors().fg)
            };
            assert_eq!(v.test_backend().buffer()[(x, y)].fg, expected);
            v.overlay(OverlayCommand::Open(OverlayOpen::Settings {
                snapshot: sample_snapshot(),
            }));
            v.draw().unwrap();
            let selected = v.overlays.modal_list.selected;
            let (_, hit, _) = v
                .geometry
                .modal_row_hits
                .iter()
                .find(|(idx, _, group)| *idx != selected && group.is_none())
                .unwrap();
            let (x, y) = (hit.x, hit.y);
            let before = v.test_backend().buffer()[(x, y)].bg;
            v.handle_crossterm(mouse_move(x, y));
            assert!(v.dirty);
            v.draw().unwrap();
            assert_eq!(v.overlays.modal_list.selected, selected);
            assert_eq!(
                v.test_backend().buffer()[(x, y)].bg,
                rgb(theme.colors().permission_hover)
            );
            v.handle_crossterm(mouse_move(x, 0));
            v.draw().unwrap();
            assert_eq!(v.test_backend().buffer()[(x, y)].bg, before);
        }
    }
}

#[test]
fn settings_and_help_show_no_phantom_results_or_commands() {
    for open in [
        OverlayOpen::Help {
            session_id: "test".into(),
        },
        OverlayOpen::Settings {
            snapshot: sample_snapshot(),
        },
    ] {
        let mut v = TuiView::headless_for_test(90, 26);
        v.overlay(OverlayCommand::Open(open));
        v.handle_crossterm(Event::Paste("/zzz_no_hits".into()));
        v.draw().unwrap();
        assert!(buffer_has(&v, "0 / "));
        assert!(buffer_has(&v, "No matches"));
        assert!(buffer_has(&v, "Esc clear"));
        assert!(!buffer_has(&v, "↓ results"));
        assert!(v.geometry.modal_row_hits.is_empty());
        assert!(v.handle_crossterm(key_enter()).is_none());
    }
}

#[test]
fn workspace_paths_and_permission_limit_are_visible() {
    let mut v = TuiView::headless_for_test(105, 28);
    v.config_path = Some("/custom/tandrio/config.toml".into());
    v.skill_user_dir = Some("/custom/tandrio".into());
    v.overlay(OverlayCommand::Open(OverlayOpen::Mcps { servers: vec![] }));
    v.draw().unwrap();
    assert!(buffer_has(&v, "/custom/tandrio/config.toml"));
    v.overlay(OverlayCommand::Open(OverlayOpen::Skills { items: vec![] }));
    v.draw().unwrap();
    assert!(buffer_has(&v, "/custom/tandrio/skills"));
    let mut snapshot = sample_snapshot();
    snapshot.workspace_trust = shell::WorkspaceTrust::Untrusted;
    snapshot.permission_bypass = true;
    for w in [24, 32, 46, 80] {
        let mut v = TuiView::headless_for_test(w, 16);
        v.overlay(OverlayCommand::Open(OverlayOpen::Settings {
            snapshot: snapshot.clone(),
        }));
        v.draw().unwrap();
        assert!(buffer_has(&v, "limited"), "{}", v.test_backend());
    }
}

#[test]
fn mcp_expansion_wraps_long_errors_and_tool_names_with_scroll() {
    let mut v = TuiView::headless_for_test(48, 12);
    v.overlay(OverlayCommand::Open(OverlayOpen::Mcps {
        servers: vec![McpsOverlayRow {
            name: "demo".into(),
            status: McpServerStatus::Failed,
            tool_count: 1,
            last_error: Some(format!("START_ERROR {} END_ERROR", "内容很长 ".repeat(36))),
            tools: vec![format!("{} TAIL_TOOL", "long-tool-".repeat(12))],
        }],
    }));
    v.handle_crossterm(key_code(KeyCode::Right));
    v.draw().unwrap();
    assert!(buffer_has(&v, "START_ERROR"));
    for _ in 0..24 {
        v.handle_crossterm(key_code(KeyCode::PageDown));
        v.draw().unwrap();
    }
    assert!(buffer_has(&v, "TAIL_TOOL"), "{}", v.test_backend());
    assert!(v.overlays.modal_list.detail_scroll > 0);
}

#[test]
fn skill_detail_pages_cover_every_line_in_both_directions() {
    let mut view = TuiView::headless_for_test(36, 9);
    let mut skill = overlay_skill(true, true);
    let markers: Vec<_> = (0..12)
        .map(|i| format!("Line{i:02}_0123456789abcdef"))
        .collect();
    skill.description = markers.join(" ");
    view.overlay(OverlayCommand::Open(OverlayOpen::Skills {
        items: vec![overlay_item(skill, SkillModalGroup::User)],
    }));
    view.handle_crossterm(key_code(KeyCode::Right));
    for code in [KeyCode::PageDown, KeyCode::PageUp] {
        let mut seen = String::new();
        for _ in 0..10 {
            view.draw().unwrap();
            seen.push_str(&buffer_text(&view));
            view.handle_crossterm(key_code(code));
        }
        for marker in &markers {
            assert!(
                seen.contains(marker),
                "missing {marker} while paging {code:?}"
            );
        }
    }
}

#[test]
fn modal_navigation_filtered_headers_ignore_fold_keys_and_hide_inactive_actions() {
    for (open, query) in [
        (
            OverlayOpen::Help {
                session_id: "test".into(),
            },
            "res",
        ),
        (
            OverlayOpen::Settings {
                snapshot: sample_snapshot(),
            },
            "theme",
        ),
        (
            OverlayOpen::Skills {
                items: vec![overlay_item(
                    overlay_skill(true, true),
                    SkillModalGroup::Project,
                )],
            },
            "review",
        ),
        (
            OverlayOpen::Mcps {
                servers: vec![McpsOverlayRow {
                    name: "demo".into(),
                    status: McpServerStatus::Ready,
                    tool_count: 0,
                    last_error: None,
                    tools: Vec::new(),
                }],
            },
            "demo",
        ),
    ] {
        let mut v = TuiView::headless_for_test(110, 32);
        v.overlay(OverlayCommand::Open(open));
        v.handle_crossterm(Event::Paste(format!("/{query}")));
        v.handle_crossterm(key_code(KeyCode::Down));
        v.handle_crossterm(key_code(KeyCode::Up));
        v.draw().unwrap();
        let list = &v.overlays.modal_list;
        assert_eq!(list.query, query);
        assert!(!list.search_active);
        assert!(v
            .geometry
            .modal_row_hits
            .iter()
            .any(|(i, _, group)| *i == list.selected && group.is_some()));
        for code in [KeyCode::Left, KeyCode::Enter] {
            assert_eq!(v.handle_crossterm(key_code(code)), None);
            assert!(
                v.overlays.modal_list.collapsed.is_empty(),
                "{query} {code:?}"
            );
        }
        v.draw().unwrap();
        assert!(popup_has(&v, "Esc clear"));
        for label in [
            "←/→ expand",
            "←/→ details",
            "Enter toggle",
            "Enter tools",
            "space toggle",
        ] {
            assert!(!popup_has(&v, label), "{query} still offers {label}");
        }
        v.handle_crossterm(key_code(KeyCode::Down));
        v.draw().unwrap();
        assert!(popup_has(&v, "←/→ expand") || popup_has(&v, "←/→ details"));
        v.handle_crossterm(key_code(KeyCode::Esc));
        assert!(v.modal_overlay_open());
        assert!(v.overlays.modal_list.query.is_empty());
        assert!(v.overlays.modal_list.collapsed.is_empty());
    }
}

#[test]
fn modal_navigation_filtered_help_preserves_prior_fold_on_click_and_right() {
    let mut v = TuiView::headless_for_test(100, 32);
    v.overlay(OverlayCommand::Open(OverlayOpen::Help {
        session_id: "test".into(),
    }));
    v.handle_crossterm(key_code(KeyCode::Up));
    v.handle_crossterm(key_code(KeyCode::Left));
    assert!(v.overlays.modal_list.collapsed.contains("keyboard"));
    v.handle_crossterm(Event::Paste("/res".into()));
    v.draw().unwrap();
    assert!(popup_has(&v, "Ctrl+C"));
    let (idx, rect, _) = v
        .geometry
        .modal_row_hits
        .iter()
        .find(|(_, _, group)| group.as_deref() == Some("keyboard"))
        .cloned()
        .expect("matching keyboard group");
    for _ in 0..2 {
        v.handle_crossterm(mouse_down(rect.x + 2, rect.y));
        v.handle_crossterm(mouse_up(rect.x + 2, rect.y));
        v.draw().unwrap();
        assert_eq!(v.overlays.modal_list.selected, idx);
        assert!(v.overlays.modal_list.collapsed.contains("keyboard"));
    }
    v.handle_crossterm(key_code(KeyCode::Right));
    v.handle_crossterm(key_code(KeyCode::Esc));
    v.draw().unwrap();
    assert!(v.overlays.modal_list.collapsed.contains("keyboard"));
    assert!(!popup_has(&v, "Ctrl+C"));
    v.handle_crossterm(key_code(KeyCode::Right));
    v.draw().unwrap();
    assert!(popup_has(&v, "Ctrl+C"));
}

#[test]
fn settings_count_ignores_folding_and_escape_describes_the_next_action() {
    let mut view = TuiView::headless_for_test(82, 24);
    view.overlay(OverlayCommand::Open(OverlayOpen::Settings {
        snapshot: sample_snapshot(),
    }));
    view.draw().unwrap();
    view.handle_crossterm(key_code(KeyCode::Up));
    view.handle_crossterm(key_code(KeyCode::Left));
    view.handle_crossterm(key('/'));
    view.draw().unwrap();
    assert!(buffer_has(&view, "9 / 9"));
    assert!(!buffer_has(&view, "Permission mode"));
    for ch in "theme".chars() {
        view.handle_crossterm(key(ch));
    }
    view.handle_crossterm(key_code(KeyCode::Down));
    view.draw().unwrap();
    assert!(buffer_has(&view, "1 / 9") && buffer_has(&view, "Esc clear"));
    view.handle_crossterm(key_code(KeyCode::Esc));
    view.draw().unwrap();
    assert!(buffer_has(&view, "Esc close"));
}

#[test]
fn compact_permission_and_status_cards_preserve_explanations() {
    for width in [45, 52] {
        let mut view = TuiView::headless_for_test(width, 14);
        view.overlay(OverlayCommand::Open(OverlayOpen::Permissions {
            trust: shell::WorkspaceTrust::Trusted,
            configured: shell::PermissionMode::Default,
        }));
        view.draw().unwrap();
        let y = find_row(&view, "auto").unwrap();
        assert!(
            buffer_row(&view, y).contains("AI review"),
            "{}",
            view.test_backend()
        );
        view.overlay(OverlayCommand::Open(OverlayOpen::Status {
            lines: vec![(crate::ui::StatusKey::Cwd, "/work".into())],
        }));
        view.draw().unwrap();
        assert!(buffer_has(&view, "→ details"), "{}", view.test_backend());
    }
}

#[test]
fn resume_directory_error_keeps_heading_and_scrolls_to_the_end() {
    use crate::ui::{ResumeScanStatus, ResumeScanUpdate};
    let mut view = TuiView::headless_for_test(36, 9);
    view.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: true,
        entries: vec![],
    }));
    view.overlay(OverlayCommand::Refresh(OverlayRefresh::Resume(
        crate::ui::ResumeOverlayUpdate::Scan(ResumeScanUpdate {
            generation: 1,
            status: ResumeScanStatus::DirectoryError(format!(
                "FIRST {} LAST",
                "directory/".repeat(80)
            )),
        }),
    )));
    view.draw().unwrap();
    assert!(buffer_has(&view, "Could not read sessions") && buffer_has(&view, "FIRST"));
    view.handle_crossterm(key_code(KeyCode::PageDown));
    view.draw().unwrap();
    assert!(!buffer_has(&view, "FIRST"));
    view.handle_crossterm(key_code(KeyCode::End));
    view.draw().unwrap();
    assert!(buffer_has(&view, "Could not read sessions") && buffer_has(&view, "LAST"));
    view.handle_crossterm(key_code(KeyCode::Esc));
    assert!(!view.overlay_open(OverlayKind::Resume));
}

#[test]
fn empty_setup_guides_and_save_require_explicit_confirmation() {
    for (open, name, value, guide, event) in [
        (
            OverlayOpen::Mcps { servers: vec![] },
            "docs",
            "https://example.com/mcp",
            "[mcp_servers.docs]",
            InputEvent::AddMcpServer {
                name: "docs".into(),
                url: "https://example.com/mcp".into(),
            },
        ),
        (
            OverlayOpen::Skills { items: vec![] },
            "review",
            "检查工作区",
            ".agents/skills",
            InputEvent::CreateSkill {
                name: "review".into(),
                instructions: "检查工作区".into(),
            },
        ),
    ] {
        let mut v = TuiView::headless_for_test(90, 28);
        v.overlay(OverlayCommand::Open(open));
        v.draw().unwrap();
        let popup = v.overlays.modal_chrome.popup_area;
        let row = v.geometry.modal_row_hits[1].1;
        v.handle_crossterm(mouse_down(row.x, row.y));
        v.handle_crossterm(mouse_up(row.x, row.y));
        assert!(v.handle_crossterm(key_enter()).is_none());
        v.draw().unwrap();
        assert!(buffer_has(&v, guide), "{}", v.test_backend());
        assert_eq!(v.overlays.modal_chrome.popup_area, popup);
        assert!(v.geometry.modal_row_hits.is_empty());
        v.handle_crossterm(key_code(KeyCode::Esc));
        v.handle_crossterm(key_code(KeyCode::Up));
        v.handle_crossterm(key_enter());
        v.handle_crossterm(Event::Paste(name.into()));
        assert!(v.handle_crossterm(key_enter()).is_none());
        v.handle_crossterm(Event::Paste(value.into()));
        assert!(v.handle_crossterm(key_enter()).is_none());
        assert!(v.handle_crossterm(key_enter()).is_none());
        v.draw().unwrap();
        assert_eq!(v.overlays.modal_chrome.popup_area, popup);
        assert!(
            buffer_has(&v, "Review before saving"),
            "{}",
            v.test_backend()
        );
        assert!(
            v.test_backend().to_string().contains(value),
            "{}",
            v.test_backend()
        );
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
        assert!(v.handle_crossterm(key_enter()).is_none());
        v.draw().unwrap();
        assert_eq!(v.handle_crossterm(key_enter()), Some(event));
    }
}

#[test]
fn empty_setup_rejects_unsafe_urls_and_preserves_drafts_on_cancel() {
    let mut v = TuiView::headless_for_test(85, 24);
    v.handle_crossterm(Event::Paste("draft".into()));
    v.overlay(OverlayCommand::Open(OverlayOpen::Mcps { servers: vec![] }));
    v.draw().unwrap();
    v.handle_crossterm(key_enter());
    v.handle_crossterm(Event::Paste("My_Server".into()));
    v.handle_crossterm(key_enter());
    v.handle_crossterm(Event::Paste("http://example.com/mcp".into()));
    assert_eq!(v.handle_crossterm(key_enter()), None);
    v.draw().unwrap();
    assert!(buffer_has(&v, "Use HTTPS"), "{}", v.test_backend());
    for _ in 0..3 {
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    }
    assert!(!v.modal_overlay_open());
    assert_eq!(v.input_text(), "draft");
}

#[test]
fn modal_navigation_read_only_empty_guides_close_after_wheel_and_reopen() {
    let mut v = TuiView::headless_for_test(100, 36);
    v.set_subagents(&[super::subagents::snapshot(
        "/root/a",
        tools::AgentStatus::Running,
    )]);
    v.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
    v.handle_crossterm(key_enter());
    v.draw().unwrap();

    for open in [
        OverlayOpen::Mcps { servers: vec![] },
        OverlayOpen::Skills { items: vec![] },
    ] {
        for wheel in [MouseEventKind::ScrollDown, MouseEventKind::ScrollUp] {
            v.overlay(OverlayCommand::Open(open.clone()));
            v.draw().unwrap();
            let popup = v.overlays.modal_chrome.popup_area.unwrap();
            assert!(v.geometry.modal_row_hits.is_empty());
            assert!(v.overlays.modal_chrome.error_scroll.is_none());
            assert!(!v.overlays.modal_list.search_active);
            v.handle_crossterm(mouse_scroll(wheel, popup.x + 4, popup.y + 4));
            v.handle_crossterm(key('/'));
            v.handle_crossterm(Event::Paste("ignored".into()));
            v.draw().unwrap();
            assert!(v.overlays.modal_chrome.search_bar_rect.is_none());
            assert!(v.overlays.modal_list.query.is_empty());
            assert!(
                !v.overlays.modal_list.search_active,
                "{open:?} after {wheel:?}"
            );
            v.handle_crossterm(key_code(KeyCode::Esc));
            assert!(!v.modal_overlay_open(), "{open:?} after {wheel:?}");
        }
    }
}

#[test]
fn empty_setup_read_only_views_have_no_create_or_reload_action() {
    for open in [
        OverlayOpen::Mcps { servers: vec![] },
        OverlayOpen::Skills { items: vec![] },
    ] {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(open));
        if let Some(state) = &mut v.overlays.mcps {
            state.read_only = true;
        }
        if let Some(state) = &mut v.overlays.skills {
            state.read_only = true;
        }
        v.draw().unwrap();
        assert!(v.geometry.modal_row_hits.is_empty());
        assert!(!buffer_has(&v, "Create a skill"));
        assert!(!buffer_has(&v, "Add MCP server"));
        assert_eq!(v.handle_crossterm(key('r')), None);
        assert_eq!(v.handle_crossterm(key_enter()), None);
        v.handle_crossterm(key_code(KeyCode::Esc));
        assert!(!v.modal_overlay_open());
    }
}

#[test]
fn empty_setup_ignores_paste_when_the_field_is_hidden() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Skills { items: vec![] }));
    v.handle_crossterm(key_enter());
    v.handle_crossterm(Event::Paste("review".into()));
    for (w, h) in [(20, 6), (80, 24)] {
        v.test_backend_mut().resize(w, h);
        v.handle_crossterm(Event::Resize(w, h));
        v.draw().unwrap();
        if w == 20 {
            assert!(buffer_has(&v, "Resize"));
            v.handle_crossterm(Event::Paste("hidden".into()));
        }
    }
    assert!(buffer_has(&v, "review"));
    assert!(!buffer_has(&v, "hidden"));
}

#[test]
fn empty_setup_refresh_releases_guide_navigation() {
    let mut v = TuiView::headless_for_test(42, 10);
    v.overlay(OverlayCommand::Open(OverlayOpen::Mcps { servers: vec![] }));
    v.handle_crossterm(key_code(KeyCode::Down));
    v.handle_crossterm(key_enter());
    v.draw().unwrap();
    assert!(v.overlays.modal_chrome.error_scroll.is_some());
    let servers = ["db", "docs"].map(|name| McpsOverlayRow {
        name: name.into(),
        status: McpServerStatus::Ready,
        tool_count: 0,
        last_error: None,
        tools: vec![],
    });
    v.overlay(OverlayCommand::Refresh(OverlayRefresh::Mcps {
        servers: servers.into(),
    }));
    v.draw().unwrap();
    assert!(v.overlays.modal_chrome.error_scroll.is_none());
    let before = v.overlays.modal_list.selected;
    v.handle_crossterm(key_code(KeyCode::Down));
    assert_ne!(v.overlays.modal_list.selected, before);
}
