use super::*;

fn show(w: u16, h: u16, card: &PermissionCardSnapshot) -> TuiView {
    let mut v = view(w, h);
    v.begin_turn();
    v.set_permission_card(Some(card));
    v.draw().unwrap();
    v
}

fn card_rows(v: &TuiView) -> Vec<String> {
    let area = v.geometry.card_layout.as_ref().unwrap().outer;
    (area.y..area.bottom())
        .map(|y| buffer_row_in(v, area, y))
        .collect()
}

pub(in crate::tui::app::tests) fn command_card(
    command: &str,
    grant: Option<&str>,
) -> PermissionCardSnapshot {
    let mut card = approval("bash", grant.is_some());
    let Some(ToolDisplayData::Execute(run)) = &mut card.preview.as_mut().unwrap().display else {
        unreachable!()
    };
    run.command = command.into();
    card.grant_label = grant.map(str::to_owned);
    card
}

fn pages(v: &mut TuiView) -> Vec<String> {
    let mut seen = Vec::new();
    let mut previous = None;
    for _ in 0..128 {
        let area = v.geometry.card_layout.as_ref().unwrap().body;
        let rows: Vec<_> = (area.y..area.bottom())
            .map(|y| buffer_row_in(v, area, y))
            .collect();
        let pos = (v.permission.as_ref().unwrap().body_scroll, rows);
        if previous.as_ref() == Some(&pos) {
            return seen;
        }
        seen.extend(pos.1.iter().cloned());
        previous = Some(pos);
        v.handle_crossterm(key_code(KeyCode::PageDown));
        v.draw().unwrap();
    }
    panic!("approval body did not reach its end");
}

#[test]
fn approval8a_command_first() {
    let mut v = show(55, 14, &approval("bash", false));
    let rows = card_rows(&v);
    assert_eq!(rows.len(), 8);
    assert!(rows[1].contains("Run · Permission required"), "{rows:?}");
    assert!(rows[2].contains("$ printf approval-probe"));
    assert!(rows[3].contains("Untrusted workspace · Once only"));
    assert_eq!(
        v.permission_layout().unwrap().0,
        *v.geometry.card_layout.as_ref().unwrap()
    );
    assert_permission_action(&mut v, key('y'), PermissionAction::AllowOnce);
}

#[test]
fn approval8a_once_without_untrusted_reason() {
    let mut card = approval("bash", false);
    let p = card.preview.as_mut().unwrap();
    p.classifier_reason = None;
    p.requirement = tools::PermissionRequirement::Once;
    let v = show(55, 14, &card);
    assert!(card_has(&v, "This action only"));
    assert!(card_has(&v, "$ printf approval-probe"));
    assert!(!card_has(&v, "Untrusted workspace"));
    assert_eq!(v.permission.as_ref().unwrap().choices().len(), 3);
}

#[test]
fn approval8a_exact_root_scope() {
    for (w, h) in [(55, 14), (80, 24)] {
        let mut v = show(w, h, &approval("bash", true));
        assert!(
            card_has(&v, "$ printf approval-probe"),
            "{}",
            v.test_backend()
        );
        assert!(!card_has(&v, "Scope:"));
        assert_eq!(v.permission.as_ref().unwrap().choices().len(), 4);
        v.handle_crossterm(key_code(KeyCode::Right));
        v.draw().unwrap();
        assert!(!v.permission.as_ref().unwrap().expanded);
        v.handle_crossterm(key_mod(KeyCode::Char('f'), KeyModifiers::CONTROL));
        v.draw().unwrap();
        assert!(pages(&mut v)
            .join("")
            .contains("Scope: printf approval-probe"));
    }
}

#[test]
fn approval8a_reason_matrix() {
    let unavailable = "Automatic review is unavailable.";
    for (original, expected) in [
        (
            "approval classifier timed out",
            "Automatic review timed out.",
        ),
        ("structured approval classifier request failed", unavailable),
        (
            "approval classifier unauthorized or disabled in this connection",
            unavailable,
        ),
        (
            "approval classifier transcript preparation failed",
            unavailable,
        ),
        ("approval classifier could not read history", unavailable),
        ("approval classifier cancelled", unavailable),
        ("approval review endpoint changed", unavailable),
        (
            "Automatic review is unavailable. Review this action to continue.",
            unavailable,
        ),
        (
            "approval request limit reached",
            "Automatic review limit reached.",
        ),
        (
            "tool arguments truncated; manual review required",
            "The full request could not be reviewed.",
        ),
        (
            "workspace is not trusted; once-only confirmation required",
            "Untrusted workspace · Once only",
        ),
        (
            "Auto already declined this action. Review this retry.",
            "Auto declined this action before. Review the retry.",
        ),
        (
            "Auto declined several actions. Review this action to continue.",
            "Auto declined several actions. Please review this one.",
        ),
        (
            "Changing to a directory outside the workspace requires confirmation.",
            "This action reaches outside the workspace.",
        ),
        (
            "Writing outside the workspace requires your approval.",
            "This action reaches outside the workspace.",
        ),
        (
            "The shell command has unverified execution semantics.",
            "Auto could not verify what this command does.",
        ),
        (
            "A shell word cannot be resolved statically.",
            "Some command arguments could not be verified.",
        ),
        (
            "The shell analysis exceeded its work limit.",
            "This command is too complex to verify automatically.",
        ),
        (
            "The backend shell dialect is unverified.",
            "Auto could not verify how the shell will run this command.",
        ),
        (
            "approval classifier timed out (backend-1)",
            "Automatic review timed out.",
        ),
        (
            "unexpected check (detail)",
            "Auto check: unexpected check (detail)",
        ),
    ] {
        let mut card = approval("bash", false);
        card.preview.as_mut().unwrap().classifier_reason = Some(original.into());
        let mut v = show(120, 36, &card);
        assert!(card_has(&v, expected), "{original}: {}", v.test_backend());
        assert!(!card_has(&v, "This action only") && !card_has(&v, "Scope:"));
        let rows = card_rows(&v).join("\n");
        assert!(rows.find("$ printf").unwrap() < rows.find(expected).unwrap());
        assert!(rows.find(expected).unwrap() < rows.find("Check output").unwrap());
        v.handle_crossterm(key_code(KeyCode::Right));
        v.draw().unwrap();
        assert!(pages(&mut v).join("").contains(original));
        v.handle_crossterm(key_code(KeyCode::Left));
        v.draw().unwrap();
        assert!(card_has(&v, expected));
    }
}

#[test]
fn approval8a_multiple_reasons_stay_in_body() {
    let mut card = approval("bash", false);
    let reason = "workspace is not trusted; once-only confirmation required\napproval classifier timed out (backend  one)";
    card.preview.as_mut().unwrap().classifier_reason = Some(reason.into());
    let mut v = show(55, 14, &card);
    let rows = pages(&mut v).join("");
    assert!(
        rows.contains("Untrusted workspace · Once only")
            && rows.contains("Automatic review timed out.")
    );
    resize_view(&mut v, 55, 32);
    v.handle_crossterm(key_code(KeyCode::Right));
    v.draw().unwrap();
    let (_, lines) = permission_overlay::selectable_lines(&v).unwrap();
    let mut selected = String::new();
    for line in lines.iter().flatten() {
        match line.joiner {
            SelectionJoiner::Newline | SelectionJoiner::Boundary => selected.push('\n'),
            SelectionJoiner::Space => selected.push(' '),
            SelectionJoiner::Empty => {}
        }
        selected.push_str(&line.text);
    }
    assert!(
        selected.contains(&format!("Auto check: {reason}")),
        "{selected:?}"
    );
}

#[test]
fn approval8a_scope_preserves_quoted_differences() {
    for (cmd, grant) in [
        ("printf 'a  b'", "printf 'a b'"),
        ("cargo test --lib", "cargo test"),
        ("run a b", "run b a"),
    ] {
        let mut v = show(80, 24, &command_card(cmd, Some(grant)));
        let scope = format!("Scope: {grant}");
        assert!(card_has(&v, &scope));
        v.handle_crossterm(key_mod(KeyCode::Char('f'), KeyModifiers::CONTROL));
        v.draw().unwrap();
        assert!(card_has(&v, &scope));
    }
    for path in ["src/main.rs.bak", "other/main.rs"] {
        let mut card = session_edit(path);
        card.grant_label = Some("edit_file src/main.rs".into());
        assert!(card_has(
            &show(80, 24, &card),
            "Scope: edit_file src/main.rs"
        ));
    }
    let mut card = approval("bash", true);
    card.grant_label = None;
    let mut v = show(80, 24, &card);
    assert!(card_has(&v, "Scope unavailable"));
    assert_permission_action(&mut v, key('a'), PermissionAction::AllowSession);
}

#[test]
fn approval8a_folded_grant_survives() {
    let cmd = "echo part && ".repeat(20) + "echo END";
    let mut v = show(55, 14, &command_card(&cmd, Some(&cmd)));
    assert!(card_has(&v, "Scope: echo"), "{}", v.test_backend());
    assert!(pages(&mut v).iter().any(|row| row.contains("END")));
    assert_permission_action(&mut v, key('a'), PermissionAction::AllowSession);
    let grant = "echo part && ".repeat(20) + "echo GRANT_END";
    let mut v = show(55, 14, &command_card(&cmd, Some(&grant)));
    for round in 0..2 {
        assert!(card_has(&v, "Scope: echo"));
        assert!(!v.permission.as_ref().unwrap().expanded);
        let mut saw_command_end = false;
        for _ in 0..64 {
            v.handle_crossterm(key_code(KeyCode::PageDown));
            v.draw().unwrap();
            let state = v.permission.as_ref().unwrap();
            assert!(!state.expanded, "round {round}: {}", v.test_backend());
            assert!(state.body_scroll > 0);
            saw_command_end |= card_has(&v, "echo END");
            if card_has(&v, "GRANT_END") {
                break;
            }
        }
        assert!(
            saw_command_end && card_has(&v, "GRANT_END"),
            "{}",
            v.test_backend()
        );
        assert_permission_action(&mut v, key('a'), PermissionAction::AllowSession);
        for _ in 0..64 {
            if v.permission.as_ref().unwrap().body_scroll == 0 {
                break;
            }
            v.handle_crossterm(key_code(KeyCode::PageUp));
            v.draw().unwrap();
            assert!(!v.permission.as_ref().unwrap().expanded);
        }
        assert!(card_has(&v, "$ echo part") && card_has(&v, "Scope: echo"));
        if round == 0 {
            for expanded in [true, false] {
                v.handle_crossterm(key_mod(KeyCode::Char('f'), KeyModifiers::CONTROL));
                v.draw().unwrap();
                assert_eq!(v.permission.as_ref().unwrap().expanded, expanded);
            }
        }
    }
}

#[test]
fn approval8a_blank_path_prefers_source_session() {
    for session in [Some("session-A"), None] {
        let mut card = command_card("cargo test", Some("cargo test"));
        let p = card.preview.as_mut().unwrap();
        p.source_agent_path = Some("   ".into());
        p.source_session_id = session.map(str::to_owned);
        p.source_agent_id = Some("agent-fallback".into());
        let mut v = super::super::subagents::approval_view(80, 24, Some("/root/b"));
        v.set_permission_card(Some(&card));
        v.draw().unwrap();
        assert_eq!(v.active_subagent_path(), Some("/root/b"));
        let source = session.unwrap_or("agent-fallback");
        assert!(
            card_has(&v, source) && card_has(&v, "Scope: cargo test"),
            "{}",
            v.test_backend()
        );
        assert!(card_has(&v, &format!("Session grant · {source} only")));
        assert!(!card_has(&v, "F6"));
        if session.is_some() {
            assert!(!card_has(&v, "agent-fallback"));
        }
        assert_permission_action(&mut v, key('a'), PermissionAction::AllowSession);
    }
}

#[test]
fn approval8a_short_notice_boundary() {
    let mut card = command_card("ls", None);
    let p = card.preview.as_mut().unwrap();
    p.classifier_reason = None;
    p.requirement = tools::PermissionRequirement::Once;
    for (width, fits) in [(28, true), (27, false)] {
        let mut v = show(width, 10, &card);
        let header = v.geometry.card_layout.as_ref().unwrap().header;
        let title = buffer_row_in(&v, header, header.y);
        assert_eq!(header.width, width - 6);
        assert_eq!(
            title.contains("This action only"),
            fits,
            "{}",
            v.test_backend()
        );
        assert!(card_has(&v, "$ ls"));
        if !fits {
            assert!(pages(&mut v).join("").contains("This action only"));
        }
    }
}

#[test]
fn approval8a_edit_target_and_gap() {
    let v = show(80, 24, &session_edit("src/main.rs"));
    assert!(card_has(&v, "src/main.rs  ·  Not applied"));
    assert!(!card_has(&v, "Allow Edit to"));
    assert!(!card_has(&v, "Scope:"));
    assert_eq!(buffer_text(&v).matches("new_value").count(), 1);
}

#[test]
fn approval8a_child_edit_reaches_last_hunk() {
    let mut v = super::super::subagents::approval_view(80, 24, Some("/root/b"));
    let mut card = approval("edit_file", true);
    add_edit_lines(&mut card);
    v.set_permission_card(Some(&card));
    v.draw().unwrap();
    assert!(card_has(&v, "src/main.rs  ·  Not applied"));
    assert_permission_action(&mut v, key('y'), PermissionAction::AllowOnce);
    assert!(pages(&mut v).iter().any(|s| s.contains("added_line_24")));
    for _ in 0..32 {
        if v.permission.as_ref().unwrap().body_scroll == 0 {
            break;
        }
        v.handle_crossterm(key_code(KeyCode::PageUp));
        v.draw().unwrap();
    }
    assert!(card_has(&v, "src/main.rs  ·  Not applied"));
}

#[test]
fn approval8a_root_partial_diff_keeps_inline_preview() {
    let mut card = session_edit("src/main.rs");
    add_edit_lines(&mut card);
    let mut v = show(80, 24, &card);
    assert!(pages(&mut v).iter().any(|s| s.contains("added_line_24")));
}

#[test]
fn approval8a_text_tracks_only_presented_frames() {
    let mut v = show(80, 24, &approval("bash", true));
    let first = permission_overlay::selectable_lines(&v).unwrap();
    v.handle_crossterm(key_mod(KeyCode::Char('f'), KeyModifiers::CONTROL));
    assert_eq!(permission_overlay::selectable_lines(&v).unwrap(), first);
    v.draw().unwrap();
    assert_ne!(permission_overlay::selectable_lines(&v).unwrap(), first);
    v.invalidate_unpainted_frame();
    assert!(permission_overlay::selectable_lines(&v).is_none());
    v.draw().unwrap();
    v.set_permission_card(Some(&approval("edit_file", false)));
    assert!(permission_overlay::selectable_lines(&v).is_none());
}

#[test]
fn approval8a_run_without_structured_command() {
    let mut card = approval("bash", true);
    card.preview.as_mut().unwrap().display = None;
    let v = show(80, 24, &card);
    assert!(card_has(&v, "Check output") && !card_has(&v, "$ Check output"));
    assert!(card_has(&v, "Scope: printf approval-probe"));
}

#[test]
fn approval8a_blank_identifiers_still_belong_to_a_child() {
    let mut card = command_card("ls", Some("ls"));
    let preview = card.preview.as_mut().unwrap();
    preview.source_agent_path = Some("  ".into());
    preview.source_session_id = Some("".into());
    let v = show(80, 24, &card);
    assert!(card_has(&v, "Run · Subagent"));
    assert!(card_has(&v, "Scope: ls") && card_has(&v, "Requesting agent only"));
    assert!(!card_has(&v, "F6"));
}

#[test]
fn approval8a_root_collapsed_diff_is_readable() {
    let mut v = view(80, 24);
    v.transcript.set_run_edit_cards(RunEditCards::Collapsed);
    v.begin_turn();
    v.set_permission_card(Some(&session_edit("src/main.rs")));
    v.draw().unwrap();
    assert!(card_has(&v, "new_value"));
    assert_eq!(buffer_text(&v).matches("new_value").count(), 1);
}

#[test]
fn approval8a_scope_requires_all_command_rows() {
    let cmd = "echo first\necho second\necho third\necho fourth";
    let mut v = show(55, 14, &command_card(cmd, Some(cmd)));
    assert!(card_has(&v, "$ echo first"));
    assert!(card_has(&v, "Scope: echo first"), "{}", v.test_backend());
    assert!(pages(&mut v).iter().any(|s| s.contains("echo fourth")));
    assert_permission_action(&mut v, key('a'), PermissionAction::AllowSession);
    assert!(!v.permission.as_ref().unwrap().expanded);
    resize_view(&mut v, 80, 32);
    assert!(
        card_has(&v, "echo fourth") && !card_has(&v, "Scope:"),
        "{}",
        v.test_backend()
    );
}

#[test]
fn approval8a_no_session_scope_for_call_only() {
    let mut card = command_card("echo hi", Some("echo"));
    card.preview.as_mut().unwrap().requirement = tools::PermissionRequirement::CallOnly;
    let mut v = show(55, 14, &card);
    assert!(card_has(&v, "This action only"));
    assert_eq!(v.handle_crossterm(key('a')), None);
    assert!(!pages(&mut v).join("").contains("Scope:"));
}

#[test]
fn approval8a_final_width_matches_painted_command_and_scope() {
    let cmd = format!("echo {} LAST", "x".repeat(45));
    let mut v = view(80, 11);
    v.begin_turn();
    todos(&mut v);
    v.set_permission_card(Some(&command_card(&cmd, Some(&cmd))));
    for width in [80, 77, 78, 77, 78, 80] {
        resize_view(&mut v, width, 11);
        let layout = v.geometry.card_layout.as_ref().unwrap();
        let body = layout.body;
        let (area, lines) = permission_overlay::selectable_lines(&v).unwrap();
        assert_eq!(v.permission_layout().unwrap().0, *layout);
        assert!(card_has(&v, "$ echo"), "{}", v.test_backend());
        let mut selected = String::new();
        for y in body.y..body.bottom() {
            let line = lines[usize::from(y - area.y)].as_ref().unwrap();
            let start = area.x + line.display_start as u16;
            let painted = buffer_row_in(&v, Rect::new(start, y, body.right() - start, 1), y);
            selected.push_str(&line.text);
            assert!(
                painted.starts_with(&line.text),
                "{width}x11: body={body:?} selected={line:?}\n{}",
                v.test_backend()
            );
        }
        if card_has(&v, "LAST") {
            assert!(selected.starts_with(&cmd), "{width}x11: {selected:?}");
        } else {
            assert!(card_has(&v, "Scope: echo"), "{}", v.test_backend());
            let rows = pages(&mut v);
            assert!(rows.iter().any(|s| s.contains("LAST")));
            assert!(!v.permission.as_ref().unwrap().expanded);
            for _ in 0..8 {
                if v.permission.as_ref().unwrap().body_scroll == 0 {
                    break;
                }
                v.handle_crossterm(key_code(KeyCode::PageUp));
                v.draw().unwrap();
            }
        }
        assert_permission_action(&mut v, key('a'), PermissionAction::AllowSession);
    }
}
