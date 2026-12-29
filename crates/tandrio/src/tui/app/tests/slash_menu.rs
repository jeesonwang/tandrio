use super::*;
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
                v.current_slash_layout().as_ref(),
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
