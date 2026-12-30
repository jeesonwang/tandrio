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
    assert!(v
        .handle_crossterm(key_mod(KeyCode::Char('r'), KeyModifiers::CONTROL))
        .is_none());
    assert!(!popup_has(&v, "Ctrl+R reconnect"), "{}", v.test_backend());
    assert!(!popup_has(&v, "Enter tools"), "{}", v.test_backend());
    assert!(popup_has(&v, "Esc close"));

    v.handle_crossterm(key_code(KeyCode::Down));
    v.draw().unwrap();
    assert!(popup_has(&v, "Ctrl+R reconnect"), "{}", v.test_backend());
    assert!(popup_has(&v, "Enter tools"), "{}", v.test_backend());
    assert!(matches!(
        v.handle_crossterm(key_mod(KeyCode::Char('r'), KeyModifiers::CONTROL)),
        Some(InputEvent::McpsReconnect { server }) if server == "docs-api"
    ));
    assert!(v.handle_crossterm(key('r')).is_none());
    assert!(v.overlays.modal_list.search_active);
    assert_eq!(v.overlays.modal_list.query, "r");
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
        assert!(popup_has(&v, "Ctrl+R reload"), "{}", v.test_backend());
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
    assert_eq!(
        v.handle_crossterm(key_mod(KeyCode::Char('r'), KeyModifiers::CONTROL)),
        Some(InputEvent::SkillsReload)
    );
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
        key_mod(KeyCode::Char('r'), KeyModifiers::CONTROL),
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

#[test]
fn all_searchable_overlays_activate_search_on_direct_typing_and_optional_slash() {
    let small_models = vec![
        model_picker_entry("gpt-5", "GPT-5"),
        model_picker_entry("claude-sonnet", "Claude Sonnet"),
    ];
    let cases = [
        (
            OverlayKind::Help,
            OverlayOpen::Help {
                session_id: "s".into(),
            },
            "res",
            "/resume",
        ),
        (
            OverlayKind::Settings,
            OverlayOpen::Settings {
                snapshot: sample_snapshot(),
            },
            "osc",
            "Theme",
        ),
        (
            OverlayKind::Skills,
            OverlayOpen::Skills {
                items: vec![overlay_item(
                    overlay_skill(true, true),
                    SkillModalGroup::Project,
                )],
            },
            "rev",
            "review",
        ),
        (
            OverlayKind::Mcps,
            OverlayOpen::Mcps {
                servers: vec![McpsOverlayRow {
                    name: "docs-api".into(),
                    status: McpServerStatus::Ready,
                    tool_count: 1,
                    last_error: None,
                    tools: vec!["search".into()],
                }],
            },
            "doc",
            "docs-api",
        ),
        (
            OverlayKind::Resume,
            OverlayOpen::Resume {
                generation: 1,
                scanning: false,
                entries: vec![picker_entry("/tmp/code.jsonl", "Code review", "1h ago")],
            },
            "code",
            "Code review",
        ),
        (
            OverlayKind::Model,
            OverlayOpen::Model {
                current: "gpt-5".into(),
                small: None,
                entries: small_models,
            },
            "clau",
            "claude-sonnet",
        ),
    ];
    for (kind, open, query, expected_row) in cases {
        let mut v = TuiView::headless_for_test(100, 32);
        v.overlay(OverlayCommand::Open(open.clone()));
        v.draw().unwrap();
        assert!(v.modal_is_open(), "{kind:?} must render as a modal");
        assert!(
            popup_has(&v, "Type to search"),
            "{kind:?} empty placeholder must be Type to search\n{}",
            v.test_backend()
        );
        assert!(
            !popup_has(&v, "/ to search") && !popup_has(&v, "/ search"),
            "{kind:?} must not show / to search or / search\n{}",
            v.test_backend()
        );
        type_chars(&mut v, query);
        assert!(
            v.overlays.modal_list.search_active,
            "{kind:?} direct typing must focus search"
        );
        assert_eq!(v.overlays.modal_list.query, query, "{kind:?}");
        v.draw().unwrap();
        assert!(
            buffer_has(&v, expected_row),
            "{kind:?} missing {expected_row}\n{}",
            v.test_backend()
        );

        let mut slashed = TuiView::headless_for_test(100, 32);
        slashed.overlay(OverlayCommand::Open(open));
        type_chars(&mut slashed, &format!("/{query}"));
        assert!(slashed.overlays.modal_list.search_active, "{kind:?}");
        assert_eq!(slashed.overlays.modal_list.query, query, "{kind:?}");
    }
}

#[test]
fn freed_single_letter_shortcuts_type_search_while_arrows_keep_navigating() {
    for open in [
        OverlayOpen::Help {
            session_id: "s".into(),
        },
        OverlayOpen::Settings {
            snapshot: sample_snapshot(),
        },
        OverlayOpen::Skills {
            items: vec![overlay_item(
                overlay_skill(true, true),
                SkillModalGroup::Project,
            )],
        },
        OverlayOpen::Mcps {
            servers: vec![McpsOverlayRow {
                name: "docs-api".into(),
                status: McpServerStatus::Ready,
                tool_count: 1,
                last_error: None,
                tools: vec!["search".into()],
            }],
        },
    ] {
        let mut v = TuiView::headless_for_test(100, 32);
        v.overlay(OverlayCommand::Open(open.clone()));
        v.draw().unwrap();
        assert!(v.handle_crossterm(key('l')).is_none());
        assert!(v.overlays.modal_list.search_active);
        assert_eq!(v.overlays.modal_list.query, "l");
        assert!(v.overlays.modal_list.expanded.is_empty());
        v.handle_crossterm(key_code(KeyCode::Esc));
        assert!(v.overlays.modal_list.query.is_empty());
        assert!(v.handle_crossterm(key('h')).is_none());
        assert_eq!(v.overlays.modal_list.query, "h");
        v.handle_crossterm(key_code(KeyCode::Esc));
        assert!(v.handle_crossterm(key('r')).is_none());
        assert_eq!(v.overlays.modal_list.query, "r");
        v.handle_crossterm(key_code(KeyCode::Esc));
        assert!(!v.overlays.modal_list.search_active);
        // Arrow keys still expand/collapse after clearing search.
        if v.overlays.modal_list.selected == 0 {
            v.handle_crossterm(key_code(KeyCode::Down));
        }
        v.handle_crossterm(key_code(KeyCode::Right));
        if let Some(mcps) = v.overlays.mcps.as_ref() {
            assert!(mcps.expanded.contains("docs-api"));
        } else {
            assert!(!v.overlays.modal_list.expanded.is_empty());
        }
    }

    let mut model = TuiView::headless_for_test(100, 32);
    model.overlay(OverlayCommand::Open(OverlayOpen::Model {
        current: "gpt-5".into(),
        small: None,
        entries: vec![
            model_picker_entry("gpt-5", "GPT-5"),
            model_picker_entry("gpt-5-mini", "GPT-5 Mini"),
        ],
    }));
    model.draw().unwrap();
    assert!(model.handle_crossterm(key('j')).is_none());
    assert!(model.overlays.modal_list.search_active);
    assert_eq!(model.overlays.modal_list.query, "j");
    assert_eq!(model.overlays.model.as_ref().unwrap().selected, 0);
    model.handle_crossterm(key_code(KeyCode::Esc));
    assert!(model.handle_crossterm(key('k')).is_none());
    assert_eq!(model.overlays.modal_list.query, "k");
    model.handle_crossterm(key_code(KeyCode::Esc));
    assert!(model.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert_eq!(model.overlays.model.as_ref().unwrap().selected, 1);
}

#[test]
fn ctrl_r_reloads_skills_and_reconnects_mcps_without_opening_prompt_history() {
    let ctrl_r = || key_mod(KeyCode::Char('r'), KeyModifiers::CONTROL);

    // Non-empty /skills: `r` searches, `Ctrl+R` reloads, never opens prompt_history.
    let mut skills = TuiView::headless_for_test(100, 24);
    skills.overlay(OverlayCommand::Open(OverlayOpen::Skills {
        items: vec![overlay_item(
            overlay_skill(true, true),
            SkillModalGroup::Project,
        )],
    }));
    skills.draw().unwrap();
    assert_eq!(skills.handle_crossterm(key('r')), None);
    assert_eq!(skills.overlays.modal_list.query, "r");
    assert_eq!(
        skills.handle_crossterm(ctrl_r()),
        Some(InputEvent::SkillsReload)
    );
    assert!(skills.overlays.prompt_history.is_none());

    // Empty /skills (setup empty panel): footer shows Ctrl+R reload and Ctrl+R reloads.
    let mut empty_skills = TuiView::headless_for_test(100, 24);
    empty_skills.overlay(OverlayCommand::Open(OverlayOpen::Skills {
        items: Vec::new(),
    }));
    empty_skills.draw().unwrap();
    assert!(
        popup_has(&empty_skills, "Ctrl+R reload"),
        "{}",
        empty_skills.test_backend()
    );
    assert_eq!(empty_skills.handle_crossterm(key('r')), None);
    assert_eq!(
        empty_skills.handle_crossterm(ctrl_r()),
        Some(InputEvent::SkillsReload)
    );
    assert!(empty_skills.overlays.prompt_history.is_none());
    empty_skills.handle_crossterm(key_code(KeyCode::Esc));
    assert!(!empty_skills.overlay_open(OverlayKind::Skills));

    // After closing the overlay, global Ctrl+R opens prompt_history again.
    assert_eq!(empty_skills.handle_crossterm(ctrl_r()), None);
    assert!(empty_skills.overlays.prompt_history.is_some());

    // /mcps: `r` searches, `Ctrl+R` reconnects selected server, never opens prompt_history.
    let mut mcps = TuiView::headless_for_test(100, 24);
    mcps.overlay(OverlayCommand::Open(OverlayOpen::Mcps {
        servers: vec![McpsOverlayRow {
            name: "docs-api".into(),
            status: McpServerStatus::Ready,
            tool_count: 1,
            last_error: None,
            tools: vec!["search".into()],
        }],
    }));
    mcps.draw().unwrap();
    assert!(matches!(
        mcps.handle_crossterm(ctrl_r()),
        Some(InputEvent::McpsReconnect { server }) if server == "docs-api"
    ));
    assert!(mcps.overlays.prompt_history.is_none());
    assert_eq!(mcps.handle_crossterm(key('r')), None);
    assert_eq!(mcps.overlays.modal_list.query, "r");
    // While search is active, Ctrl+R does not reconnect or open prompt_history.
    assert_eq!(mcps.handle_crossterm(ctrl_r()), None);
    assert!(mcps.overlays.prompt_history.is_none());
}

#[test]
fn space_rules_match_toggleable_and_read_only_searchable_overlays() {
    // Toggleable overlays (/skills, /settings): empty query Space toggles/opens; typing then Space searches.
    let mut skills = TuiView::headless_for_test(100, 24);
    skills.overlay(OverlayCommand::Open(OverlayOpen::Skills {
        items: vec![overlay_item(
            overlay_skill(true, true),
            SkillModalGroup::Project,
        )],
    }));
    skills.draw().unwrap();
    assert!(matches!(
        skills.handle_crossterm(key(' ')),
        Some(InputEvent::SkillsToggle { name }) if name == "review"
    ));
    skills.handle_crossterm(key('r'));
    skills.handle_crossterm(key(' '));
    assert_eq!(skills.overlays.modal_list.query, "r ");

    let mut settings = TuiView::headless_for_test(100, 24);
    settings.overlay(OverlayCommand::Open(OverlayOpen::Settings {
        snapshot: sample_snapshot(),
    }));
    settings.draw().unwrap();
    assert_eq!(settings.handle_crossterm(key(' ')), None);
    assert!(settings.overlays.modal_list.setting_picker.is_some());
    settings.handle_crossterm(key_code(KeyCode::Esc));
    settings.handle_crossterm(key('t'));
    settings.handle_crossterm(key(' '));
    assert_eq!(settings.overlays.modal_list.query, "t ");

    let mut model = TuiView::headless_for_test(100, 24);
    model.overlay(OverlayCommand::Open(OverlayOpen::Model {
        current: "gpt-5".into(),
        small: None,
        entries: vec![model_picker_entry("gpt-5", "GPT-5")],
    }));
    model.draw().unwrap();
    assert!(matches!(
        model.handle_crossterm(key(' ')),
        Some(InputEvent::PickSmallModel(Some(ref id))) if id == "default/gpt-5"
    ));
    model.handle_crossterm(key('g'));
    model.handle_crossterm(key(' '));
    assert_eq!(model.overlays.modal_list.query, "g ");

    // Non-toggleable overlays (/help, /mcps, /resume): Space on empty query is ignored, Space after typing appends.
    for open in [
        OverlayOpen::Help {
            session_id: "s".into(),
        },
        OverlayOpen::Mcps {
            servers: vec![McpsOverlayRow {
                name: "docs-api".into(),
                status: McpServerStatus::Ready,
                tool_count: 1,
                last_error: None,
                tools: vec!["search".into()],
            }],
        },
        OverlayOpen::Resume {
            generation: 1,
            scanning: false,
            entries: vec![picker_entry("/tmp/code.jsonl", "Code review", "1h ago")],
        },
    ] {
        let mut v = TuiView::headless_for_test(100, 24);
        v.overlay(OverlayCommand::Open(open));
        v.draw().unwrap();
        assert_eq!(v.handle_crossterm(key(' ')), None);
        assert!(v.overlays.modal_list.query.is_empty());
        assert!(!v.overlays.modal_list.search_active);
        v.handle_crossterm(key('a'));
        v.handle_crossterm(key(' '));
        assert_eq!(v.overlays.modal_list.query, "a ");
    }
}
