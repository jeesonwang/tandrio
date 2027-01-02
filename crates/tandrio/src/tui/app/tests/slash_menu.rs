use super::*;
use crate::session_ui::TerminalEvents;
use crate::tui::slash::slash_matches_for_scope;

fn menu(width: u16, height: u16, query: &str) -> TuiView {
    let mut v = TuiView::headless_for_test(width, height);
    type_chars(&mut v, query);
    v.draw().unwrap();
    v
}

fn names(q: &str) -> Vec<String> {
    slash_matches_for_scope(q, &[], false)
        .into_iter()
        .map(|entry| entry.command)
        .collect()
}

#[test]
fn slash_contract_search_and_order() {
    assert_eq!(
        &names("/")[..5],
        ["/help", "/new", "/resume", "/model", "/status"]
    );
    assert_eq!(names("/pm"), ["/permissions"]);
    assert_eq!(
        names("/ae"),
        ["/subagents", "/agents", "/rename", "/changes"]
    );
    assert!(names("/keyboard").is_empty());
    assert!(!menu(40, 12, "/keyboard").slash_card_open());
}

#[test]
fn slash_contract_choose_complete_cancel() {
    let mut v = menu(40, 12, "/");
    v.handle_crossterm(key_code(KeyCode::Down));
    assert_eq!(v.input.slash_index(), 1);
    v.draw().unwrap();
    assert!(matches!(v.handle_crossterm(key_enter()), Some(InputEvent::Line(s)) if s == "/new"));

    let mut completed = menu(40, 12, "/pm");
    completed.handle_crossterm(key_code(KeyCode::Tab));
    assert_eq!(completed.input.buffer(), "/permissions ");

    let mut dismissed = menu(40, 12, "/pm");
    dismissed.handle_crossterm(key_code(KeyCode::Esc));
    assert_eq!(dismissed.input.buffer(), "/pm");
    assert!(!dismissed.slash_card_open());
}

#[test]
fn slash_enter_requires_the_current_selection_to_be_painted() {
    let mut v = menu(40, 12, "/");
    for _ in 0..3 {
        v.handle_crossterm(key_code(KeyCode::Down));
    }
    assert!(!buffer_has(&v, "/model"));
    assert_eq!(v.handle_crossterm(key_enter()), None);
    assert_eq!(v.input.buffer(), "/");
    assert_eq!(v.input.slash_index(), 3);
    assert!(v.dirty);

    v.draw_if_dirty();
    assert!(buffer_has(&v, "› /model"));
    assert_eq!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::Line("/model".into()))
    );
}

#[test]
fn slash_enter_recovers_after_a_failed_draw_without_replaying_enter() {
    let mut v = menu(40, 12, "/");
    match &mut v.terminal {
        TuiTerminal::Test(_, fail) => *fail = true,
        _ => unreachable!(),
    }
    assert_eq!(v.handle_terminal(key_code(KeyCode::Down)), None);
    assert!(v.painted_slash.is_none());
    assert!(buffer_has(&v, "› /help"));

    // The first Enter requests a fresh frame but must not submit anything.
    assert_eq!(v.handle_terminal(key_enter()), None);
    assert_eq!(v.input.buffer(), "/");
    assert!(buffer_has(&v, "› /new"));
    assert_eq!(
        v.handle_terminal(key_enter()),
        Some(InputEvent::Line("/new".into()))
    );
}

#[test]
fn slash_enter_requires_a_fresh_frame_after_size_query_failure() {
    let mut v = menu(40, 12, "/");
    v.fail_next_frame_size = true;
    assert!(v.draw().is_err());
    assert_eq!(v.handle_terminal(key_enter()), None);
    assert_eq!(v.input.buffer(), "/");
    assert_eq!(
        v.handle_terminal(key_enter()),
        Some(InputEvent::Line("/help".into()))
    );
}

#[test]
fn slash_enter_rejects_replaced_candidates_and_backend_resize() {
    let mut v = skills_menu(&[1]);
    let mut entries = v.skill_slash.clone();
    entries[0].command = "/zz99".into();
    entries[0].tab = "/zz99 ".into();
    v.set_skill_slash_entries(&entries);
    assert_eq!(v.handle_terminal(key_enter()), None);
    assert_eq!(v.input.buffer(), "/zz");
    assert!(buffer_has(&v, "› /zz99"));

    v.test_backend_mut().resize(55, 14);
    assert_eq!(v.handle_terminal(key_enter()), None);
    assert_eq!(
        v.handle_terminal(key_enter()),
        Some(InputEvent::Line("/zz99".into()))
    );
}

#[test]
fn slash_enter_accepts_queued_keys_and_pinned_command_names() {
    let mut v = menu(40, 12, "/");
    let captured = Instant::now();
    for _ in 0..3 {
        assert_eq!(
            v.handle_terminal_at(key_code(KeyCode::Down), captured),
            None
        );
    }
    assert!(buffer_has(&v, "› /model"));
    assert_eq!(
        v.handle_terminal_at(key_enter(), captured),
        Some(InputEvent::Line("/model".into()))
    );

    let mut v = skills_menu(&[6]);
    v.handle_terminal(key_code(KeyCode::PageDown));
    assert_eq!(v.slash_viewport.offsets.desc_scroll, 2);
    assert!(body_line(&v, 0).starts_with("› /zz00"));
    assert_eq!(
        v.handle_terminal(key_enter()),
        Some(InputEvent::Line("/zz00".into()))
    );
}

#[test]
fn slash_layout_ctrl_c_clears_scrolled_menu_before_repaint() {
    let mut v = menu(40, 12, "/");
    v.handle_crossterm(key_code(KeyCode::Down));
    v.draw().unwrap();
    assert!(v.slash_viewport.offsets.top > 0);
    assert!(v.painted_slash.is_some());

    let ctrl_c = key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(v.handle_crossterm(ctrl_c).is_none());
    assert!(!v.slash_card_open());
    assert_eq!(v.input.buffer(), "/");
    assert_eq!(
        (v.slash_viewport.offsets, v.painted_slash.is_some()),
        (SlashViewport::default(), false)
    );
}

fn owners(v: &TuiView) -> Vec<(usize, u16)> {
    v.geometry
        .card_layout
        .as_ref()
        .unwrap()
        .row_hits
        .iter()
        .map(|(i, r)| (*i, r.height))
        .collect()
}

fn body_line(v: &TuiView, row: u16) -> String {
    let card = v.geometry.card_layout.as_ref().unwrap();
    let mut body = card.body;
    body.width = card.row_hits[0].1.width;
    buffer_row_in(v, body, body.y + row)
}

fn skills_menu(heights: &[usize]) -> TuiView {
    let mut v = TuiView::headless_for_test(40, 12);
    let entries: Vec<_> = heights
        .iter()
        .enumerate()
        .map(|(i, &height)| SkillSlashEntry {
            command: format!("/zz{i:02}"),
            help: (1..=height)
                .map(|n| n.to_string())
                .collect::<Vec<_>>()
                .join("\n"),
            tab: format!("/zz{i:02} "),
        })
        .collect();
    v.set_skill_slash_entries(&entries);
    type_chars(&mut v, "/zz");
    v.draw().unwrap();
    v
}

#[test]
fn slash_layout_sizes() {
    for (w, h, q, b, o) in [
        (40, 12, "/", 4, 6),
        (40, 12, "/help", 2, 4),
        (55, 14, "/", 6, 8),
        (55, 14, "/help", 1, 3),
        (52, 18, "/", 8, 10),
        (80, 24, "/", 8, 10),
    ] {
        let v = menu(w, h, q);
        let c = v.geometry.card_layout.as_ref().unwrap();
        assert_eq!((c.body.height, c.outer.height), (b, o), "{w}x{h} {q}");
        assert_eq!(c.outer.bottom(), v.geometry.input_area.y);
    }
}

#[test]
fn slash_layout_wrap_and_scroll() {
    let mut v = menu(40, 12, "/");
    assert_eq!(
        body_line(&v, 0).trim_end(),
        "› /help         Browse commands"
    );
    assert_eq!(body_line(&v, 1).trim_end(), "                and keyboard");
    assert_eq!(owners(&v), [(0, 3), (1, 1)]);
    let count = names("/").len();
    for (key, idx) in (1..count)
        .map(|i| (KeyCode::Down, i))
        .chain((0..count - 1).rev().map(|i| (KeyCode::Up, i)))
    {
        v.handle_crossterm(key_code(key));
        v.draw().unwrap();
        let card = v.geometry.card_layout.as_ref().unwrap();
        assert_eq!(card.body.height, 4);
        assert_eq!(v.input.slash_index(), idx);
        assert!(card.row_hits.iter().any(|(i, _)| *i == idx));
        if key == KeyCode::Down && idx == 1 {
            assert_eq!(owners(&v)[0], (1, 2));
            assert_eq!(body_line(&v, 1).trim_end(), "                session");
        }
        if key == KeyCode::Down && idx == 2 {
            assert_eq!(owners(&v), [(1, 2), (2, 2)]);
            assert_eq!(v.input.slash_index(), 2);
        }
    }
}

#[test]
fn slash_layout_hit_and_hover() {
    for theme in [
        ThemePreference::KittyPink,
        ThemePreference::NeonPink,
        ThemePreference::Paper,
        ThemePreference::Terminal,
        ThemePreference::Oscura,
    ] {
        let mut v = menu(40, 12, "/");
        v.set_theme(theme);
        let body = v.geometry.card_layout.as_ref().unwrap().body;
        v.handle_crossterm(mouse_move(body.x + 16, body.y + 1));
        v.draw().unwrap();
        let colors = theme.colors();
        let buf = v.test_backend().buffer();
        let selected_cells: Vec<_> = (body.y..body.y + 3)
            .flat_map(|y| (body.x..body.right() - 1).map(move |x| &buf[(x, y)]))
            .collect();
        let continuation = &buf[(body.x + 16, body.y + 1)];
        let thumb = &buf[(body.right() - 1, body.y)];
        assert!(selected_cells.iter().all(|c| c.bg == rgb(colors.slash_sel)
            && c.modifier.contains(Modifier::UNDERLINED)), "{theme:?}");
        assert_eq!(continuation.fg, rgb(colors.fg_secondary));
        assert!(!thumb.modifier.contains(Modifier::UNDERLINED));
        for x in [body.x - 1, body.right() - 1, body.right()] {
            v.handle_crossterm(mouse_down(x, body.y + 3));
            assert_eq!(v.input.slash_index(), 0);
        }
        assert!(v.handle_crossterm(mouse_down(body.x, body.y + 3)).is_none());
        assert_eq!(v.input.slash_index(), 1);
        v.draw().unwrap();
        assert!(v
            .handle_crossterm(mouse_down(body.x + 16, body.y + 3))
            .is_none());
        assert_eq!((v.input.slash_index(), v.input.buffer()), (2, "/"));
    }
}

#[test]
fn slash_layout_stale_click() {
    let mut v = menu(40, 12, "/");
    let new = v.geometry.card_layout.as_ref().unwrap().row_hits[1].1;
    type_chars(&mut v, "ae");
    v.handle_crossterm(mouse_down(new.x, new.y));
    assert_eq!(v.input.buffer(), "/ae");
    assert_eq!(v.input.slash_index(), 0);
    assert_eq!(v.input.selected_slash().unwrap().command(), "/subagents");

    for size in [(55, 14), (40, 12)] {
        let mut v = menu(40, 12, "/");
        v.handle_crossterm(Event::Resize(size.0, size.1));
        v.handle_crossterm(mouse_down(new.x, new.y));
        assert_eq!(v.input.slash_index(), 0);
    }

    let mut v = skills_menu(&[1, 1]);
    let hit = v.geometry.card_layout.as_ref().unwrap().row_hits[1].1;
    let mut changed = v.skill_slash.clone();
    changed[1].command = "/zz99".into();
    v.set_skill_slash_entries(&changed);
    v.handle_crossterm(mouse_down(hit.x, hit.y));
    assert_eq!(v.input.slash_index(), 0);

    let mut v = menu(40, 12, "/");
    v.invalidate_unpainted_frame();
    v.handle_crossterm(mouse_down(new.x, new.y));
    assert_eq!(v.input.slash_index(), 0);

    let mut v = menu(40, 12, "/");
    v.test_backend_mut().resize(55, 14);
    v.handle_crossterm(mouse_down(new.x, new.y));
    assert_eq!(
        v.input.slash_index(),
        0,
        "backend resized before the Resize event"
    );
}

// Separate the two paint times even when the clock has coarse resolution.
fn backdate_slash_frame(v: &mut TuiView) -> Instant {
    let painted = v.painted_slash.as_mut().unwrap();
    painted.presented_at -= Duration::from_secs(1);
    painted.presented_at
}

#[test]
fn slash_layout_rejects_queued_click_after_rows_change() {
    let mut v = menu(40, 12, "/");
    let hit = v.geometry.card_layout.as_ref().unwrap().row_hits[1].1;
    assert_eq!(owners(&v), [(0, 3), (1, 1)]);
    let click = mouse_down(hit.x, hit.y);
    let captured_at = backdate_slash_frame(&mut v);
    v.handle_crossterm(key_code(KeyCode::Down));
    v.draw().unwrap();
    assert_eq!(owners(&v), [(1, 2), (2, 2)]);
    assert!(v.handle_crossterm_at(click, captured_at).is_none());
    assert_eq!(v.input.selected_slash().unwrap().command(), "/new");
    v.handle_crossterm(mouse_down(hit.x, hit.y));
    assert_eq!(v.input.selected_slash().unwrap().command(), "/resume");
}

#[test]
fn slash_layout_accepts_queued_click_after_selection_only_repaint() {
    let mut v = menu(80, 24, "/");
    let hits = v.geometry.card_layout.as_ref().unwrap().row_hits.clone();
    let hit = hits[2].1;
    let captured_at = backdate_slash_frame(&mut v);
    v.handle_crossterm(key_code(KeyCode::Down));
    v.draw().unwrap();
    assert_eq!(v.geometry.card_layout.as_ref().unwrap().row_hits, hits);
    assert_eq!(v.input.slash_index(), 1);
    v.handle_crossterm_at(mouse_down(hit.x, hit.y), captured_at);
    assert_eq!(v.input.selected_slash().unwrap().command(), "/resume");
}

#[test]
fn slash_layout_tail() {
    let mut v = skills_menu(&[5, 2, 1]);
    v.handle_crossterm(key_code(KeyCode::Down));
    v.handle_crossterm(key_code(KeyCode::Down));
    v.draw().unwrap();
    assert_eq!(owners(&v), [(1, 2), (2, 1)]);
    let card = v.geometry.card_layout.as_ref().unwrap();
    let blank = Position::new(card.body.x, card.body.bottom() - 1);
    assert_eq!(card.body.height, 4);
    assert_eq!(card.row_hits.iter().find(|(_, r)| r.contains(blank)), None);
    v.handle_crossterm(mouse_down(blank.x, blank.y));
    assert_eq!(v.input.slash_index(), 2);
}

#[test]
fn slash_layout_resize_and_rail() {
    let sizes = [(120, 36), (78, 24), (77, 24), (55, 14), (40, 12), (20, 6)];
    for case in ["history", "todo", "queue", "agent"] {
        let mut v = TuiView::headless_for_test(120, 36);
        let mut closed = TuiView::headless_for_test(120, 36);
        for view in [&mut v, &mut closed] {
            match case {
                "history" => {
                    fill_users(view, 60);
                    view.draw().unwrap();
                    view.handle_crossterm(key_code(KeyCode::PageUp));
                    view.draw().unwrap();
                    assert!(view.anchor.is_some());
                }
                "todo" => {
                    view.apply_event(&SessionEvent::TodosUpdated {
                        items: vec![tools::TodoItem {
                            id: "layout".into(),
                            content: "inspect layout".into(),
                            status: tools::TodoStatus::Pending,
                        }],
                        prompt_text: String::new(),
                        generation: 1,
                    });
                }
                "queue" => seed_two_queued(view),
                _ => {
                    let agent = super::rail::running_agent("worker");
                    view.bind_changes(&agent.root_session_id);
                    view.set_subagents(&[agent]);
                    view.subagent_open_request = Some("/root/agent-1".into());
                    view.draw().unwrap();
                    assert!(view.active_subagent_view().is_some());
                }
            }
            type_chars(view, "/");
        }
        closed.handle_crossterm(key_code(KeyCode::Esc));
        v.handle_crossterm(key_code(KeyCode::Down));
        for (w, h) in sizes.into_iter().chain(sizes.into_iter().rev().skip(1)) {
            super::rail::resize_view(&mut v, w, h);
            super::rail::resize_view(&mut closed, w, h);
            assert_eq!(
                v.geometry.input_area, closed.geometry.input_area,
                "{case} {w}x{h}"
            );
            assert_eq!(v.anchor, closed.anchor, "{case} {w}x{h}");
            assert!(owners(&v).iter().any(|(i, _)| *i == 1));
            assert_eq!(
                v.current_slash_layout(&v.slash_entries()).as_ref(),
                v.painted_slash.as_ref().map(|p| &p.layout),
                "{case} {w}x{h}"
            );
            assert!(v.geometry.input_area.height >= 3);
        }
    }
    let mut draft = menu(40, 12, "/");
    type_chars(&mut draft, &"a".repeat(100));
    assert!(!draft.slash_card_open());
    type_chars(&mut draft, "\\");
    draft.handle_crossterm(key_enter());
    type_chars(&mut draft, "/he");
    assert!(!draft.slash_card_open());
}

#[test]
fn slash_layout_long_command_preserves_actions() {
    let command = format!("/zz{}", "long".repeat(15));
    for key in [KeyCode::Tab, KeyCode::Enter] {
        let mut v = TuiView::headless_for_test(40, 12);
        v.set_skill_slash_entries(&[SkillSlashEntry {
            command: command.clone(),
            tab: format!("{command} "),
            help: "read me".into(),
        }]);
        type_chars(&mut v, "/zz");
        v.draw().unwrap();
        assert!(body_line(&v, 0).contains("…  read me"));
        let event = v.handle_crossterm(key_code(key));
        if key == KeyCode::Tab {
            assert_eq!(v.input.buffer(), format!("{command} "));
        } else {
            assert_eq!(event, Some(InputEvent::Line(command.clone())));
        }
    }
}

fn page_down(v: &mut TuiView) {
    v.handle_crossterm(key_code(KeyCode::PageDown));
}

fn page_up(v: &mut TuiView) {
    v.handle_crossterm(key_code(KeyCode::PageUp));
}

#[test]
fn slash_paging_partial() {
    let mut v = menu(40, 12, "/");
    assert_eq!(owners(&v), [(0, 3), (1, 1)]);
    page_down(&mut v);
    assert_eq!(v.input.slash_index(), 1);
    page_up(&mut v);
    assert_eq!(v.input.slash_index(), 0);

    let mut wide = menu(80, 24, "/");
    page_down(&mut wide);
    assert_eq!(wide.input.slash_index(), 8);
}

#[test]
fn slash_paging_backend_resize_before_event() {
    let mut v = menu(80, 24, "/");
    v.test_backend_mut().resize(55, 14);
    page_down(&mut v);
    assert_eq!(v.input.slash_index(), 4);
    assert_eq!(v.input.selected_slash().unwrap().command(), "/status");
    assert!(v.painted_slash.is_none());
}

fn assert_slash_restored_after_empty_page(width: u16, height: u16) {
    let mut v = menu(40, 12, "/");
    let area = v.geometry.card_layout.as_ref().unwrap().outer;
    let menu_lines = |view: &TuiView| {
        (area.y..area.bottom())
            .map(|y| buffer_row_in(view, area, y))
            .collect::<Vec<_>>()
    };
    let original = menu_lines(&v);
    v.test_backend_mut().resize(width, height);
    page_down(&mut v);
    assert!(v.painted_slash.is_none());
    v.draw().unwrap();
    v.test_backend_mut().resize(40, 12);
    v.draw().unwrap();
    assert!(buffer_has(&v, "Commands"));
    assert!(buffer_has(&v, "/help"));
    assert_eq!(menu_lines(&v), original);
}

#[test]
fn slash_paging_zero_width_restores_menu() {
    assert_slash_restored_after_empty_page(0, 12);
}

#[test]
fn slash_paging_zero_height_restores_menu() {
    assert_slash_restored_after_empty_page(40, 0);
}

#[test]
fn slash_paging_adjacent_tall_commands() {
    let mut v = skills_menu(&[6, 6]);
    for (key, index, offset) in [
        (KeyCode::PageDown, 0, 2),
        (KeyCode::PageDown, 1, 0),
        (KeyCode::PageDown, 1, 2),
        (KeyCode::PageUp, 1, 0),
        (KeyCode::PageUp, 0, 0),
    ] {
        v.handle_crossterm(key_code(key));
        v.draw().unwrap();
        assert_eq!(owners(&v), [(index, 4)]);
        assert_eq!(v.input.slash_index(), index);
        assert_eq!(v.slash_viewport.offsets.desc_scroll, offset);
        assert!(body_line(&v, 0)
            .trim_end()
            .ends_with(&(offset + 1).to_string()));
    }
}

#[test]
fn slash_paging_resize_before_paint() {
    let mut v = menu(80, 24, "/");
    v.test_backend_mut().resize(55, 14);
    v.handle_crossterm(Event::Resize(55, 14));
    page_down(&mut v);
    assert_eq!(v.input.slash_index(), 4);
    assert_eq!(v.input.selected_slash().unwrap().command(), "/status");
    type_chars(&mut v, "pm");
    page_down(&mut v);
    assert_eq!(v.input.slash_index(), 0);
    assert_eq!(v.input.selected_slash().unwrap().command(), "/permissions");
    assert_eq!(v.slash_viewport.offsets, SlashViewport::default());
}

fn gutter(v: &TuiView) -> Vec<String> {
    let card = v.geometry.card_layout.as_ref().unwrap();
    let buf = v.test_backend().buffer();
    (card.body.y..card.body.bottom())
        .map(|y| buf[(card.body.right() - 1, y)].symbol().to_owned())
        .collect()
}

#[test]
fn slash_paging_tall() {
    let mut v = skills_menu(&[6]);
    let before_gutter = gutter(&v);
    page_down(&mut v);
    v.draw().unwrap();
    assert_eq!(
        (v.input.slash_index(), v.slash_viewport.offsets.desc_scroll),
        (0, 2)
    );
    assert!(body_line(&v, 0).starts_with("› /zz"));
    assert!(body_line(&v, 3).trim_end().ends_with('6'));
    let after_gutter = gutter(&v);
    assert_ne!(before_gutter, after_gutter);

    let body = v.geometry.card_layout.as_ref().unwrap().body;
    page_down(&mut v);
    v.handle_crossterm(mouse_scroll(MouseEventKind::ScrollDown, body.x, body.y));
    v.draw().unwrap();
    assert_eq!(v.slash_viewport.offsets.desc_scroll, 2);
    v.handle_crossterm(mouse_down(body.x, body.y + 2));
    assert_eq!(v.slash_viewport.offsets.desc_scroll, 2);
    page_up(&mut v);
    page_up(&mut v);
    assert_eq!(v.slash_viewport.offsets.desc_scroll, 0);
}

#[test]
fn slash_paging_mixed() {
    let mut v = skills_menu(&[2, 1, 2, 6, 1]);
    v.handle_crossterm(key_code(KeyCode::Down));
    let mut indices = Vec::new();
    for _ in 0..4 {
        page_down(&mut v);
        indices.push(v.input.slash_index());
        if indices.len() == 3 {
            assert_eq!(v.slash_viewport.offsets.desc_scroll, 2);
        }
    }
    assert_eq!(indices, [2, 3, 3, 4]);
    page_up(&mut v);
    assert_eq!(
        (v.input.slash_index(), v.slash_viewport.offsets.desc_scroll),
        (3, 0)
    );
    page_up(&mut v);
    assert_eq!(v.input.slash_index(), 2);
    page_up(&mut v);
    assert_eq!(v.input.slash_index(), 0);
}

#[test]
fn slash_paging_controls() {
    let mut v = skills_menu(&[2, 1, 2, 6, 1]);
    for _ in 0..3 {
        v.handle_crossterm(key_code(KeyCode::Down));
    }
    page_down(&mut v);
    assert_eq!(v.slash_viewport.offsets.desc_scroll, 2);
    v.handle_crossterm(key_mod(KeyCode::Char('n'), KeyModifiers::CONTROL));
    assert_eq!(v.input.slash_index(), 4);
    v.handle_crossterm(key_mod(KeyCode::Char('p'), KeyModifiers::CONTROL));
    assert_eq!(
        (v.input.slash_index(), v.slash_viewport.offsets.desc_scroll),
        (3, 0)
    );

    let body = v.geometry.card_layout.as_ref().unwrap().body;
    for (next, prev) in [
        (key_code(KeyCode::Down), key_code(KeyCode::Up)),
        (
            mouse_scroll(MouseEventKind::ScrollDown, body.x, body.y),
            mouse_scroll(MouseEventKind::ScrollUp, body.x, body.y),
        ),
    ] {
        page_down(&mut v);
        assert_eq!(v.slash_viewport.offsets.desc_scroll, 2);
        v.handle_crossterm(next);
        assert_eq!(v.input.slash_index(), 4);
        v.handle_crossterm(prev);
        assert_eq!(
            (v.input.slash_index(), v.slash_viewport.offsets.desc_scroll),
            (3, 0)
        );
    }
    // A click from the old frame cannot select its first command.
    v.handle_crossterm(mouse_down(body.x, body.y));
    assert_eq!(v.input.slash_index(), 3);
    v.handle_crossterm(key_code(KeyCode::Up));
    v.draw().unwrap();
    let hit = v.geometry.card_layout.as_ref().unwrap().row_hits[1].1;
    v.handle_crossterm(mouse_down(hit.x, hit.y + 1));
    assert_eq!(v.input.slash_index(), 3);
    page_down(&mut v);
    assert_eq!(v.slash_viewport.offsets.desc_scroll, 2);
}
