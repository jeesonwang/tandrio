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
        let selected_base = if base == rgb(DIM) {
            rgb(v.theme.colors().fg_secondary)
        } else {
            base
        };
        assert_match_colors(&v, y, field, &selected_matches, selected_base);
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
fn modal_navigation_mcp_footer_only_offers_server_actions_on_servers() {
    let mut v = TuiView::headless_for_test(100, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Mcps {
        servers: vec![McpsOverlayRow {
            name: "docs-api".into(),
            status: McpServerStatus::Ready,
            tool_count: 1,
            last_error: None,
            tools: vec!["search".into()],
        }],
    }));
    v.draw().unwrap();
    v.handle_crossterm(key_code(KeyCode::Up));
    v.draw().unwrap();
    assert_eq!(v.overlays.modal_list.selected, 0);
    assert!(v.handle_crossterm(key('r')).is_none());
    assert!(!popup_has(&v, "r reconnect"), "{}", v.test_backend());
    assert!(!popup_has(&v, "Enter tools"), "{}", v.test_backend());
    assert!(popup_has(&v, "Esc close"));

    v.handle_crossterm(key_code(KeyCode::Down));
    v.draw().unwrap();
    assert!(popup_has(&v, "r reconnect"), "{}", v.test_backend());
    assert!(popup_has(&v, "Enter tools"), "{}", v.test_backend());
    assert!(matches!(
        v.handle_crossterm(key('r')),
        Some(InputEvent::McpsReconnect { server }) if server == "docs-api"
    ));
}

#[test]
fn modal_navigation_skills_footer_only_offers_toggle_on_skills() {
    let mut v = TuiView::headless_for_test(100, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
        items: vec![
            overlay_item(overlay_skill(true, true), SkillModalGroup::Project),
            SkillsOverlayItem::Diagnostic(SkillDiagnostic {
                path: PathBuf::from("/repo/.tandrio/skills/bad/SKILL.md"),
                kind: skills::SkillDiagnosticKind::InvalidName,
                message: "Invalid skill name".into(),
            }),
        ],
    }));
    v.draw().unwrap();
    assert!(popup_has(&v, "space toggle"), "{}", v.test_backend());
    assert!(matches!(
        v.handle_crossterm(key(' ')),
        Some(InputEvent::SkillsToggle { name }) if name == "review"
    ));

    // Move through the Diagnostics header to its first entry.
    for selected in [2, 3] {
        v.handle_crossterm(key_code(KeyCode::Down));
        v.draw().unwrap();
        assert_eq!(v.overlays.modal_list.selected, selected);
        assert!(v.handle_crossterm(key(' ')).is_none());
        assert!(!popup_has(&v, "space toggle"), "{}", v.test_backend());
        assert!(popup_has(&v, "r reload"), "{}", v.test_backend());
        assert!(popup_has(&v, "←/→ expand"), "{}", v.test_backend());
    }
}

#[test]
fn skills_refresh_requires_fresh_navigation_when_the_selected_skill_disappears() {
    let mut v = TuiView::headless_for_test(100, 24);
    let mut other = overlay_skill(true, true);
    other.name = "second".into();
    let second = overlay_item(other, SkillModalGroup::User);
    v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
        items: vec![
            overlay_item(overlay_skill(true, true), SkillModalGroup::Project),
            second.clone(),
        ],
    }));
    v.draw().unwrap();
    assert_eq!(v.handle_crossterm(key('r')), Some(InputEvent::SkillsReload));
    let captured = Instant::now();
    v.overlay(OverlayCommand::Refresh(OverlayRefresh::Skills {
        items: vec![second],
    }));
    assert_eq!(v.handle_crossterm(key_code(KeyCode::Down)), None);
    assert_eq!(v.handle_crossterm(key(' ')), None);
    v.draw().unwrap();
    let hit = v
        .geometry
        .modal_row_hits
        .iter()
        .find(|(_, _, group)| group.is_none())
        .expect("replacement skill")
        .1;
    for event in [
        key_code(KeyCode::Down),
        key(' '),
        key('r'),
        key_mod(KeyCode::Char('.'), KeyModifiers::CONTROL),
        key_code(KeyCode::Left),
        Event::Paste("second".into()),
        mouse_scroll(MouseEventKind::ScrollDown, hit.x, hit.y),
        mouse_down(hit.x, hit.y),
        mouse_up(hit.x, hit.y),
    ] {
        assert_eq!(v.handle_crossterm_at(event, captured), None);
    }
    v.draw().unwrap();
    assert!(v.overlays.modal_list.query.is_empty());
    assert!(!v.overlays.modal_list.search_active);
    assert!(popup_has(&v, "second"));
    assert!(!popup_has(&v, "space toggle"));
    assert_eq!(v.handle_crossterm(key(' ')), None);

    v.handle_crossterm(key_code(KeyCode::Down));
    assert_eq!(v.handle_crossterm_at(key(' '), captured), None);
    assert!(matches!(
        v.handle_crossterm(key(' ')),
        Some(InputEvent::SkillsToggle { name }) if name == "second"
    ));
}

#[test]
fn skills_refresh_does_not_select_a_different_source_with_the_same_name() {
    let mut v = TuiView::headless_for_test(100, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
        items: vec![overlay_item(
            overlay_skill(true, true),
            SkillModalGroup::Project,
        )],
    }));
    v.draw().unwrap();
    let mut replacement = overlay_skill(true, true);
    replacement.path = "/repo/.agents/skills/review/SKILL.md".into();
    v.overlay(OverlayCommand::Refresh(OverlayRefresh::Skills {
        items: vec![overlay_item(replacement, SkillModalGroup::Project)],
    }));
    v.draw().unwrap();
    assert_eq!(v.handle_crossterm(key(' ')), None);
    v.handle_crossterm(key_code(KeyCode::Down));
    assert!(matches!(
        v.handle_crossterm(key(' ')),
        Some(InputEvent::SkillsToggle { name }) if name == "review"
    ));
}

#[test]
fn skills_refresh_retains_the_same_skill_but_rejects_input_until_painted() {
    let mut v = TuiView::headless_for_test(100, 24);
    let review = overlay_item(overlay_skill(true, true), SkillModalGroup::Project);
    v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
        items: vec![review.clone()],
    }));
    v.draw().unwrap();
    let mut other = overlay_skill(true, true);
    other.name = "first".into();
    v.overlay(OverlayCommand::Refresh(OverlayRefresh::Skills {
        items: vec![overlay_item(other, SkillModalGroup::Project), review],
    }));
    let before_paint = Instant::now();
    assert_eq!(v.handle_crossterm(key(' ')), None);
    v.draw().unwrap();
    assert_eq!(v.handle_crossterm_at(key(' '), before_paint), None);
    assert!(matches!(
        v.handle_crossterm(key(' ')),
        Some(InputEvent::SkillsToggle { name }) if name == "review"
    ));
    let hit = v
        .geometry
        .modal_row_hits
        .iter()
        .find(|(_, _, group)| group.is_none())
        .unwrap()
        .1;
    v.handle_crossterm(mouse_down(hit.x, hit.y));
    v.handle_crossterm(mouse_up(hit.x, hit.y));
    assert!(matches!(
        v.handle_crossterm(key(' ')),
        Some(InputEvent::SkillsToggle { name }) if name == "first"
    ));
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
