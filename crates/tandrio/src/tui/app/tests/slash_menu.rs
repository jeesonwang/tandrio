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
