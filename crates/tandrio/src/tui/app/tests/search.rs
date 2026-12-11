use super::*;

fn assert_match_colors(v: &TuiView, y: u16, text: &str, matches: &[usize], base: Color) {
    let row = buffer_row(v, y);
    let byte = row
        .find(text)
        .unwrap_or_else(|| panic!("missing {text:?} in {row:?}"));
    let x = unicode_width::UnicodeWidthStr::width(&row[..byte]) as u16;
    let buf = v.test_backend().buffer();
    for (index, _) in text.chars().enumerate() {
        let cell = &buf[(x + index as u16, y)];
        let matched = matches.contains(&index);
        assert_eq!(
            cell.fg,
            if matched { rgb(ACCENT_PRIMARY) } else { base },
            "match color for character {index} of {text:?}\n{}",
            v.test_backend()
        );
        assert_eq!(cell.modifier.contains(Modifier::BOLD), matched, "{cell:?}");
    }
}

#[test]
fn all_searchable_modals_highlight_matches_and_keep_consistent_selection_styles() {
    let cases = [
        (
            OverlayOpen::Resume {
                generation: 1,
                scanning: false,
                entries: vec![picker_entry("/tmp/code.jsonl", "Code review", "1h ago")],
            },
            "CODE",
            "Code review",
            "Code review",
            vec![0, 1, 2, 3],
            rgb(FG),
        ),
        (
            OverlayOpen::Skills {
                items: vec![overlay_item(
                    overlay_skill(true, true),
                    SkillModalGroup::Project,
                )],
            },
            "REV",
            "review",
            "review",
            vec![0, 1, 2],
            rgb(FG),
        ),
        (
            OverlayOpen::Mcps {
                servers: vec![McpsOverlayRow {
                    name: "docs-api".into(),
                    status: McpServerStatus::Ready,
                    tool_count: 1,
                    last_error: None,
                    tools: vec!["search".into()],
                }],
            },
            "DOC",
            "docs-api",
            "docs-api",
            vec![0, 1, 2],
            rgb(FG),
        ),
        (
            OverlayOpen::Help {
                session_id: "s".into(),
            },
            "res",
            "/resume",
            "/resume",
            vec![1, 2, 3],
            rgb(FG),
        ),
        (
            OverlayOpen::Settings {
                snapshot: sample_snapshot(),
            },
            "OSC",
            "Theme",
            "oscura",
            vec![0, 1, 2],
            rgb(DIM),
        ),
    ];
    for (open, query, row_text, field, matches, base) in cases {
        let mut v = TuiView::headless_for_test(100, 40);
        v.overlay(OverlayCommand::Open(open));
        type_chars(&mut v, &format!("/{query}"));
        let _ = v.draw();
        let y = find_row(&v, row_text).expect("filtered result row");
        assert_match_colors(&v, y, field, &matches, base);

        let selected = v
            .geometry
            .modal_row_hits
            .iter()
            .find(|(_, rect, _)| rect.y == y)
            .expect("selectable result")
            .0;
        v.overlays.modal_list.search_active = false;
        v.overlays.modal_list.selected = selected;
        let _ = v.draw();
        let y = find_row(&v, row_text).expect("selected result row");
        let selected_matches = if base == rgb(FG) {
            (0..field.chars().count()).collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        assert_match_colors(&v, y, field, &selected_matches, base);
        let hit = v
            .geometry
            .modal_row_hits
            .iter()
            .find(|(index, _, _)| *index == selected)
            .expect("selected row");
        assert_eq!(v.test_backend().buffer()[(hit.1.x, y)].bg, rgb(SELECT_BG));
    }
}

#[test]
fn slash_search_highlights_fuzzy_subsequence_and_keeps_tab_completion() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_skill_slash_entries(&[SkillSlashEntry {
        command: "/code-review".into(),
        help: "Review changes".into(),
        tab: "/code-review ".into(),
    }]);
    type_chars(&mut v, "/CDRV");
    let _ = v.draw();
    let y = find_row(&v, "/code-review").expect("fuzzy slash result");
    assert_match_colors(&v, y, "/code-review", &[1, 3, 6, 8], rgb(FG));
    v.handle_crossterm(key_code(KeyCode::Tab));
    assert_eq!(v.input.buffer(), "/code-review ");
}
