use super::*;

mod events;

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
    assert!(permission_overlay::selectable_lines(&v).is_none());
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
            let omitted = v.painted_approval_omissions();
            let mut text = line.text.clone();
            for range in omitted[usize::from(y - area.y)].iter().rev() {
                text.replace_range(range.clone(), "");
            }
            selected.push_str(&text);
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

fn choice_keys(v: &TuiView) -> String {
    let footer = v.geometry.card_layout.as_ref().unwrap().footer;
    let mut keys = String::new();
    for y in footer.y..footer.bottom() {
        let row = buffer_row_in(v, footer, y);
        if row.contains(&format!("{}. ", keys.len() + 1)) {
            if let Some((_, key)) = row
                .trim_end()
                .strip_suffix(']')
                .and_then(|s| s.rsplit_once('['))
            {
                keys.push_str(key);
            }
        }
    }
    keys
}

pub(super) fn choice_view(tool: &str, session: bool, guide: bool, child: bool) -> TuiView {
    let mut card = approval(tool, session);
    card.can_guide = guide;
    if !child {
        return show(80, 24, &card);
    }
    let p = card.preview.as_mut().unwrap();
    let (ask, _rx) = super::super::subagents::approval_ask(Some("reviewer"));
    let source = ask.preview.unwrap();
    p.source_agent_path = source.source_agent_path;
    p.source_session_id = source.source_session_id;
    let mut v = super::super::subagents::approval_view(80, 24, Some("/root/b"));
    v.set_permission_card(Some(&card));
    v.draw().unwrap();
    assert_eq!(v.active_subagent_path(), Some("/root/b"));
    assert!(card_has(&v, "/root/reviewer"));
    v
}

#[test]
fn approval8b_choice_matrix() {
    for (tool, child) in [
        ("bash", false),
        ("edit_file", false),
        ("bash", true),
        ("edit_file", true),
    ] {
        for (session, guide, expected) in [
            (false, false, "yn"),
            (false, true, "ync"),
            (true, false, "yan"),
            (true, true, "yanc"),
        ] {
            let mut v = choice_view(tool, session, guide, child);
            assert_eq!(choice_keys(&v), expected, "{}", v.test_backend());
            assert_eq!(card_has(&v, "Deny and guide"), guide);
            let label = if child {
                "Allow for agent session"
            } else {
                "Allow for this session"
            };
            assert_eq!(card_has(&v, label), session);
            assert_permission_action(
                &mut v,
                key('2'),
                if session {
                    PermissionAction::AllowSession
                } else {
                    PermissionAction::Deny
                },
            );
            if !session {
                assert_eq!(v.handle_crossterm(key('a')), None);
            }
            if !guide {
                assert_eq!(v.handle_crossterm(key('c')), None);
            }
        }
    }
    for requirement in [
        tools::PermissionRequirement::CallOnly,
        tools::PermissionRequirement::Once,
    ] {
        let mut card = approval("bash", true);
        card.preview.as_mut().unwrap().requirement = requirement;
        let mut v = show(80, 24, &card);
        assert_eq!(choice_keys(&v), "ync");
        assert_eq!(v.handle_crossterm(key('a')), None);
        assert_permission_action(&mut v, key('2'), PermissionAction::Deny);
    }
    let v = show(40, 12, &approval("bash", true));
    assert!(card_has(&v, "$ printf approval-probe"));
    assert!(card_has(&v, "2. Allow for session"), "{}", v.test_backend());
}

#[test]
fn approval8b_same_count_different_actions() {
    let second = |v: &TuiView| {
        let layout = v.geometry.card_layout.as_ref().unwrap();
        let rect = layout.row_hits.iter().find(|(i, _)| *i == 1).unwrap().1;
        (rect.x + 7, rect.y)
    };
    let mut v = show(80, 24, &approval("bash", false));
    assert_eq!(choice_keys(&v), "ync");
    assert!(card_has(&v, "2. Deny"));
    let (x, y) = second(&v);
    assert_eq!(v.handle_crossterm(mouse_down(x, y)), None);
    assert!(v.permission_press.is_some());
    let mut replacement = approval("bash", true);
    replacement.prompt_id = uuid::Uuid::from_u128(8);
    replacement.can_guide = false;
    v.set_permission_card(Some(&replacement));
    v.draw().unwrap();
    let (x2, y2) = second(&v);
    assert_eq!(choice_keys(&v), "yan");
    assert_eq!(v.handle_crossterm(mouse_up(x2, y2)), None);
    assert!(v.permission_press.is_none() && v.last_permission_click.is_none());
    assert!(card_has(&v, "2. Allow for this session"));
    assert_permission_action(&mut v, key('2'), PermissionAction::AllowSession);
}

#[test]
fn approval8b_hint_priority() {
    let check = |v: &TuiView, expected: &str| {
        assert_eq!(
            buffer_row(v, footer_row(v)).trim(),
            expected,
            "{}",
            v.test_backend()
        );
    };
    let short = command_card("echo ok", None);
    let mut v = show(40, 12, &short);
    check(&v, "↑↓ select · Enter confirm · Esc deny");
    let mut long = command_card(&"echo part && ".repeat(20), None);
    long.prompt_id = uuid::Uuid::from_u128(9);
    v.set_permission_card(Some(&long));
    v.draw().unwrap();
    check(&v, "↑↓ select · PgUp/PgDn · Esc deny");
    resize_view(&mut v, 55, 14);
    check(&v, "↑↓ select · PgUp/PgDn · Enter confirm · Esc deny");
    v.set_permission_card(Some(&short));
    v.draw().unwrap();
    check(&v, "↑↓ select · Enter confirm · Esc deny · → details");
    v.handle_crossterm(key_code(KeyCode::Right));
    v.draw().unwrap();
    check(&v, "↑↓ select · PgUp/PgDn · Enter confirm · Esc deny");
    resize_view(&mut v, 80, 24);
    check(&v, "↑↓ select · Enter confirm · Esc deny · ← less");
    let mut v = show(80, 24, &approval("bash", true));
    check(&v, "↑↓ select · Enter confirm · Esc deny · Ctrl+F details");
    v.handle_crossterm(key_mod(KeyCode::Char('f'), KeyModifiers::CONTROL));
    v.draw().unwrap();
    check(&v, "↑↓ select · Enter confirm · Esc deny · Ctrl+F less");
    let mut child = choice_view("bash", true, true, true);
    resize_view(&mut child, 40, 14);
    assert!(
        card_has(&child, "Allow agent session"),
        "{}",
        child.test_backend()
    );
    let v = show(40, 17, &approval("edit_file", false));
    check(&v, "↑↓ diff · Enter confirm · Esc deny");
    for (w, h) in [(40, 12), (55, 14)] {
        for queue in [false, true] {
            let mut v = view(w, h);
            if queue {
                seed_two_queued(&mut v);
                focus_queue(&mut v);
            } else {
                v.set_input("draft");
            }
            v.set_permission_card(Some(&short));
            v.draw().unwrap();
            check(
                &v,
                if queue {
                    "Tab review approval"
                } else {
                    "Tab review approval · Draft not sent"
                },
            );
        }
        let mut v = show(w, h, &short);
        v.set_permission_guidance(short.prompt_id, true);
        v.draw().unwrap();
        check(&v, "Enter send · Esc back");
    }
}

#[test]
fn approval8b_footer_nav_budget() {
    use crate::tui::app::chrome::approval_hints;

    let v = show(80, 24, &approval("bash", false));
    let state = v.permission.as_ref().unwrap();
    for (width, expected) in [
        (7, "Esc"),
        (18, "Esc deny"),
        (19, "Esc deny · F6 Agent"),
        (35, "↑↓ select · Esc deny · F6 Agent"),
        (36, "↑↓ select · Esc deny · F6 View agent"),
        (51, "↑↓ select · PgUp/PgDn · Esc deny · F6 View agent"),
    ] {
        assert_eq!(
            approval_hints(state, width, false, true, true, Some("F6 Agent")),
            expected
        );
    }
    assert_eq!(
        approval_hints(state, 36, true, true, true, Some("F6 Root")),
        "n/Esc deny · F6 View root"
    );
}

#[test]
fn approval8c_one_row_command_pages() {
    let cmd = "cargo test --locked -p tandrio --lib tui::app::tests::permission -- --test-threads=2 --nocapture";
    let mut v = show(55, 14, &command_card(cmd, None));
    let scroll = v.scroll;
    for (i, (page, part)) in [
        ("1/3", "cargo test"),
        ("2/3", "tui::app::tests::permission"),
        ("3/3", "--nocapture"),
    ]
    .into_iter()
    .enumerate()
    {
        let layout = v.geometry.card_layout.as_ref().unwrap();
        assert!(
            buffer_row_in(&v, layout.header, layout.header.y).contains(page),
            "{}",
            v.test_backend()
        );
        let line = buffer_row_in(&v, layout.body, layout.body.y);
        assert!(line.contains(part), "{line}");
        assert_eq!(line.trim_end().ends_with(" …"), i < 2);
        assert!(card_has(&v, "Untrusted workspace · Once only"));
        assert!(!card_has(&v, "PgDn review") && !card_has(&v, "[-]"));
        let mut fresh = show(55, 14, &command_card(cmd, None));
        for _ in 0..i {
            fresh.handle_crossterm(key_code(KeyCode::PageDown));
            fresh.draw().unwrap();
        }
        assert_permission_action(&mut fresh, key('y'), PermissionAction::AllowOnce);
        v.handle_crossterm(key_code(KeyCode::PageDown));
        v.draw().unwrap();
        assert_eq!(v.scroll, scroll);
    }
    for page in ["3/3", "2/3", "1/3"] {
        assert!(card_has(&v, page), "{}", v.test_backend());
        v.handle_crossterm(key_code(KeyCode::PageUp));
        v.draw().unwrap();
    }
    resize_view(&mut v, 80, 24);
    assert!(!card_has(&v, "1/") && card_has(&v, "--nocapture"));
    resize_view(&mut v, 40, 12);
    assert!(card_has(&v, "1/5"), "{}", v.test_backend());
    for page in ["2/5", "3/5", "4/5", "5/5"] {
        v.handle_crossterm(key_code(KeyCode::PageDown));
        v.draw().unwrap();
        assert!(card_has(&v, page), "{}", v.test_backend());
    }
    assert!(card_has(&v, "--nocapture"));
}

#[test]
fn approval8c_detail_owns_page_keys() {
    for edit in [false, true] {
        let mut card = if edit {
            session_edit(&format!("{}file.rs", "directory/".repeat(35)))
        } else {
            command_card(&("cargo test ".repeat(42) + "CMD_END"), Some("grant"))
        };
        card.grant_label = Some("grant ".repeat(48) + "SCOPE_END");
        card.preview.as_mut().unwrap().classifier_reason =
            Some("check\n".repeat(12) + "REASON_END");
        let mut v = view(55, 18);
        for i in 0..40 {
            v.echo_user(&format!("record {i}"));
        }
        v.begin_turn();
        v.set_permission_card(Some(&card));
        v.draw().unwrap();
        v.handle_crossterm(key_code(KeyCode::PageDown));
        v.draw().unwrap();
        let collapsed = v.permission.as_ref().unwrap().body_scroll;
        assert!(collapsed > 0);
        let toggle = || key_mod(KeyCode::Char('f'), KeyModifiers::CONTROL);
        v.handle_crossterm(toggle());
        v.draw().unwrap();
        let transcript_before = v.scroll;
        let selected_before = v.permission.as_ref().unwrap().selected;
        let seen = pages(&mut v).join("");
        assert!(
            seen.contains("REASON_END") && seen.contains("SCOPE_END"),
            "{seen}"
        );
        assert_eq!(v.scroll, transcript_before);
        for _ in 0..32 {
            v.handle_crossterm(key_code(KeyCode::PageUp));
            v.draw().unwrap();
            if v.permission.as_ref().unwrap().body_scroll == 0 {
                break;
            }
        }
        v.handle_crossterm(key_code(KeyCode::PageUp));
        v.draw().unwrap();
        assert_eq!(v.permission.as_ref().unwrap().body_scroll, 0);
        assert_eq!(v.scroll, transcript_before);
        assert_eq!(v.permission.as_ref().unwrap().selected, selected_before);
        v.handle_crossterm(toggle());
        v.draw().unwrap();
        assert_eq!(v.permission.as_ref().unwrap().body_scroll, collapsed);
        for up in [key_code(KeyCode::Up), key('k')] {
            v.handle_crossterm(up);
            v.draw().unwrap();
        }
        assert_eq!(!v.follow, edit);
        for down in [key_code(KeyCode::Down), key('j')] {
            v.handle_crossterm(down);
            v.draw().unwrap();
        }
        assert_eq!(
            v.permission.as_ref().unwrap().selected,
            if edit { 0 } else { 2 }
        );
        for _ in 0..32 {
            if v.permission.as_ref().unwrap().body_scroll == 0 {
                break;
            }
            v.handle_crossterm(key_code(KeyCode::PageUp));
            v.draw().unwrap();
            assert!(v.follow);
        }
        v.handle_crossterm(key_code(KeyCode::PageUp));
        v.draw().unwrap();
        assert_eq!(!v.follow, edit);
    }
}

#[test]
fn approval8c_scope_after_command_and_back() {
    let command = (0..13)
        .map(|i| format!("echo row{i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    let grant = (0..15)
        .map(|i| format!("entry{i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut card = command_card(&command, Some(&grant));
    card.summary = "long description ".repeat(35);
    card.preview.as_mut().unwrap().summary = card.summary.clone();
    let mut v = show(55, 18, &card);
    let body = v.geometry.card_layout.as_ref().unwrap().body;
    let height = usize::from(body.height) - 1;
    assert!(height > 1 && height < 13);
    let wheel = |kind| mouse_scroll(kind, body.x, body.y);
    v.handle_crossterm(wheel(MouseEventKind::ScrollDown));
    v.draw().unwrap();
    assert_eq!(v.permission.as_ref().unwrap().body_scroll, 1);
    assert!(card_has(&v, "row01"));
    v.handle_crossterm(wheel(MouseEventKind::ScrollUp));
    v.draw().unwrap();
    let mut seen = Vec::new();
    for start in (0..13).step_by(height) {
        let plan = v.approval_layout.as_ref().unwrap();
        assert_eq!(
            plan.command_page.as_ref().unwrap().visible,
            start..(start + height).min(13)
        );
        assert!(card_has(&v, "Scope: entry00"));
        assert!(card_rows(&v).join("").matches("Ctrl-F").count() <= 1);
        for y in body.y..body.bottom() {
            let line = buffer_row_in(&v, body, y);
            if let Some((_, suffix)) = line.split_once("row") {
                seen.push(suffix[..2].to_owned());
            }
        }
        v.handle_crossterm(key_code(KeyCode::PageDown));
        v.draw().unwrap();
    }
    assert_eq!(seen, (0..13).map(|i| format!("{i:02}")).collect::<Vec<_>>());
    assert!(v.approval_layout.as_ref().unwrap().command_page.is_none());
    let scope = pages(&mut v).join("");
    for i in 0..15 {
        assert!(scope.contains(&format!("entry{i:02}")), "{scope}");
    }
    for _ in 0..15 {
        v.handle_crossterm(key_code(KeyCode::PageUp));
        v.draw().unwrap();
        if v.approval_layout.as_ref().unwrap().command_page.is_some() {
            break;
        }
    }
    assert!(card_has(&v, "row12"));
    assert_permission_action(&mut v, key('a'), PermissionAction::AllowSession);
}

#[test]
fn approval8c_guidance_keys_page_the_command() {
    let card = command_card(&"echo guide\n".repeat(30), None);
    let mut v = show(55, 18, &card);
    v.set_permission_guidance(card.prompt_id, true);
    v.draw().unwrap();
    for c in "try again".chars() {
        v.handle_crossterm(key(c));
    }
    v.draw().unwrap();
    let height = v
        .approval_layout
        .as_ref()
        .unwrap()
        .command_page
        .as_ref()
        .unwrap()
        .visible
        .len();
    assert!(height >= 2);
    let before = v.scroll;
    for (key, start) in [
        (KeyCode::PageDown, height),
        (KeyCode::PageDown, 2 * height),
        (KeyCode::PageUp, height),
        (KeyCode::PageUp, 0),
    ] {
        assert_eq!(v.handle_crossterm(key_code(key)), None);
        v.draw().unwrap();
        let state = v.permission.as_ref().unwrap();
        assert!(state.guidance_active);
        assert_eq!(state.focus, PermissionFocus::Review);
        assert_eq!(state.guidance_editor.buffer, "try again");
        assert_eq!(v.scroll, before);
        assert_eq!(state.body_scroll, start);
        assert_eq!(
            v.approval_layout
                .as_ref()
                .unwrap()
                .command_page
                .as_ref()
                .unwrap()
                .visible,
            start..start + height
        );
    }
}

#[test]
fn approval8c_wheel_crosses_scope_one_row_at_a_time() {
    let command = "echo 0\necho 1\necho 2\necho 3\necho 4\necho 5";
    let mut v = show(
        55,
        18,
        &command_card(command, Some("first\nsecond\nthird\nfourth\nfifth")),
    );
    let body = v.geometry.card_layout.as_ref().unwrap().body;
    assert_eq!(body.height, 4, "{}", v.test_backend());
    let before = v.scroll;
    let mut wheel = |kind, start, top: &str| {
        v.handle_crossterm(mouse_scroll(kind, body.x, body.y));
        v.draw().unwrap();
        assert_eq!(
            v.permission.as_ref().unwrap().body_scroll,
            start,
            "{}",
            v.test_backend()
        );
        assert!(
            buffer_row_in(&v, body, body.y).contains(top),
            "{}",
            v.test_backend()
        );
        assert_eq!(
            v.approval_layout.as_ref().unwrap().command_page.is_some(),
            start < 6
        );
        assert_eq!(v.scroll, before);
    };
    let first = [
        "echo 0",
        "echo 1",
        "echo 2",
        "echo 3",
        "echo 4",
        "echo 5",
        "Scope: first",
        "second",
    ];
    for (i, line) in first.iter().enumerate().skip(1) {
        wheel(MouseEventKind::ScrollDown, i, line);
    }
    wheel(MouseEventKind::ScrollDown, 7, "second");
    for (i, line) in first[..7].iter().enumerate().rev() {
        wheel(MouseEventKind::ScrollUp, i, line);
    }
}

fn select_approval_text(v: &mut TuiView, needle: &str) {
    let body = v.geometry.card_layout.as_ref().unwrap().body;
    let y = find_row_in(v, body, needle).unwrap();
    let line = buffer_row(v, y);
    let x = line[..line.find(needle).unwrap()].width() as u16;
    let end = x + needle.width() as u16 - 1;
    select_permission_body(v, x, end, y);
    v.draw().unwrap();
    assert!(v.test_backend().buffer()[(x, y)]
        .modifier
        .contains(Modifier::REVERSED));
    assert!(v
        .permission_text_selection
        .as_ref()
        .unwrap()
        .selection
        .is_some());
}

async fn copy_newly_selected_approval_option(redraw_during_drag: bool) {
    let mut v = show(80, 24, &approval("bash", true));
    let clipboard = MemoryClipboard::new();
    v.set_clipboard(clipboard.clone());
    let label = "Allow for this session";
    let footer = v.geometry.card_layout.as_ref().unwrap().footer;
    let y = find_row_in(&v, footer, "(○) 2. Allow for this session").unwrap();
    let start = footer.x + "(○) 2. ".width() as u16;
    let end = start + label.width() as u16 - 1;
    assert_eq!(v.handle_crossterm(mouse_down(start, y)), None);
    if redraw_during_drag {
        assert_eq!(v.handle_crossterm(mouse_drag(start + 4, y)), None);
        v.draw().unwrap();
    }
    assert_eq!(v.handle_crossterm(mouse_drag(end, y)), None);
    assert_eq!(v.handle_crossterm(mouse_up(end, y)), None);
    v.draw().unwrap();
    assert!(buffer_row_in(&v, footer, y).starts_with("(●) 2. Allow for this session"));
    assert!(card_has(&v, "(○) 1. Allow once"));
    let copy = key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert_eq!(v.handle_crossterm(copy), None);
    wait_clipboard(&mut v, &clipboard, 1).await;
    assert_eq!(clipboard.texts(), [label]);
    assert_permission_action(&mut v, key_enter(), PermissionAction::AllowSession);
}

#[tokio::test]
async fn approval8fix_option_copy_after_release_redraw() {
    copy_newly_selected_approval_option(false).await;
}

#[tokio::test]
async fn approval8fix_option_copy_during_drag_redraw() {
    copy_newly_selected_approval_option(true).await;
}

#[test]
fn approval8fix_notice_moves_released_selection_with_identical_card_rows() {
    let mut v = show(80, 24, &approval("bash", false));
    select_approval_text(&mut v, "printf");
    let before = v.geometry.card_layout.as_ref().unwrap().body;
    v.toast("Copied selection", Duration::from_secs(2), ToastKind::Info);
    v.draw().unwrap();
    let after = v.geometry.card_layout.as_ref().unwrap().body;
    assert_ne!(after.y, before.y);
    let x = after.x + 2;
    assert!(v.test_backend().buffer()[(x, after.y)]
        .modifier
        .contains(Modifier::REVERSED));
    assert!(!v.test_backend().buffer()[(x, before.y)]
        .modifier
        .contains(Modifier::REVERSED));
    v.test_backend_mut().resize(80, 23);
    v.draw().unwrap();
    assert!(v.permission_text_selection.is_none());
}

#[test]
fn approval8fix_direct_shrink_drops_frozen_selection_before_paint() {
    let card = command_card(
        "printf 'a single command with a long prefix and approval-probe'",
        None,
    );
    let mut v = show(80, 24, &card);
    select_approval_text(&mut v, "approval-probe");
    v.test_backend_mut().resize(40, 12);
    v.draw().unwrap();
    assert!(v.permission_text_selection.is_none());
    assert!(!permission_overlay::copy_selection(&mut v));
    assert_permission_action(&mut v, key('y'), PermissionAction::AllowOnce);
}

#[test]
fn approval8fix_count_reflow_discards_selection_without_resetting_scroll() {
    use super::super::subagents::{approval_ask, approval_view, paint_approval};
    use crate::session_ui::queue_permission_ask;
    let mut rt = crate::session_ui_tests::test_runtime();
    let mut v = approval_view(40, 24, None);
    let (mut ask, _rx) = approval_ask(Some("reviewer"));
    let Some(ToolDisplayData::Execute(run)) = &mut ask.preview.as_mut().unwrap().display else {
        unreachable!()
    };
    run.command = "cargo test retry ".repeat(40);
    let id = ask.prompt_id;
    queue_permission_ask(&mut rt, &mut v, ask);
    v.set_pending_approval_count(id, 9);
    paint_approval(&rt, &mut v);
    assert!(card_has(&v, "Run · /root/reviewer +9"));
    v.handle_crossterm(key_code(KeyCode::PageDown));
    paint_approval(&rt, &mut v);
    select_approval_text(&mut v, "cargo");
    let anchor = v.permission.as_ref().unwrap().body_anchor.unwrap();
    assert!(anchor.byte > 0);
    let area = v.geometry.card_layout.as_ref().unwrap().outer;
    v.set_pending_approval_count(id, 10);
    paint_approval(&rt, &mut v);
    assert!(!card_has(&v, "Run · /root/reviewer"));
    assert!(card_has(&v, "/root/reviewer"));
    assert!(v.permission_text_selection.is_none());
    assert_eq!(v.geometry.card_layout.as_ref().unwrap().outer, area);
    assert_eq!(v.permission.as_ref().unwrap().body_anchor, Some(anchor));
}

#[test]
fn approval8fix_draft_long_edit_can_approve_before_paging() {
    for start in [None, Some("/root/b")] {
        for session in [false, true] {
            let mut v = super::super::subagents::approval_view(80, 24, start);
            v.set_input("unsent draft");
            let mut card = approval("edit_file", session);
            add_edit_lines(&mut card);
            v.set_permission_card(Some(&card));
            v.draw().unwrap();
            assert!(
                buffer_has(&v, "Tab review approval"),
                "{}",
                v.test_backend()
            );
            assert_eq!(v.handle_crossterm(key_code(KeyCode::Tab)), None);
            v.draw().unwrap();
            assert_permission_action(&mut v, key('y'), PermissionAction::AllowOnce);
            if session {
                assert_permission_action(&mut v, key('a'), PermissionAction::AllowSession);
            }
            assert!(v.geometry.transcript_area.height > u16::from(start.is_some()));
            assert!(card_has(&v, "src/main.rs"));
            assert!(pages(&mut v).iter().any(|s| s.contains("added_line_24")));
            assert_eq!(v.input_text(), "unsent draft");
            resize_view(&mut v, 20, 7);
            assert!(card_has(&v, "Resize"), "{}", v.test_backend());
            assert_eq!(v.handle_crossterm(key('y')), None);
            assert_eq!(v.input_text(), "unsent draft");
        }
    }
}

#[test]
fn approval8fix_edit_rail_guide_width_boundary() {
    for session in [false, true] {
        let mut v = view(83, 25);
        v.echo_user("Inspect the output");
        v.begin_turn();
        todos(&mut v);
        v.set_permission_card(Some(&approval("edit_file", session)));
        for (width, height, rail) in [(83, 25, true), (83, 24, false), (84, 24, true)] {
            resize_view(&mut v, width, height);
            assert_eq!(
                !v.geometry.rail_area.is_empty(),
                rail,
                "{}",
                v.test_backend()
            );
            if rail {
                let footer = v.geometry.card_layout.as_ref().unwrap().footer;
                assert_eq!(footer.width, width - 38);
            }
            assert!(find_row_in(&v, v.geometry.transcript_area, "1 + new_value").is_some());
            assert_permission_action(&mut v, key('y'), PermissionAction::AllowOnce);
        }
    }
}

#[test]
fn approval8fix_size_error_revokes_keys_until_fresh_paint() {
    let mut v = show(80, 24, &approval("bash", true));
    v.fail_next_frame_size = true;
    assert!(v.draw().is_err());
    let stale = Instant::now();
    for event in [key('y'), key('a'), key_enter(), key('1')] {
        assert_eq!(v.handle_crossterm(event), None);
    }
    v.draw().unwrap();
    assert_eq!(v.handle_crossterm_at(key('y'), stale), None);
    assert_permission_action(&mut v, key('y'), PermissionAction::AllowOnce);
}

#[test]
fn approval8fix_size_error_disarms_second_press_across_recovery() {
    let mut v = show(80, 24, &approval("bash", true));
    let hit = v.geometry.card_layout.as_ref().unwrap().row_hits[0].1;
    let down = mouse_down(hit.x, hit.y);
    let up = mouse_up(hit.x, hit.y);
    for event in [down.clone(), up.clone(), down] {
        assert_eq!(v.handle_crossterm(event), None);
    }
    v.fail_next_frame_size = true;
    assert!(v.draw().is_err());
    v.draw().unwrap();
    assert_eq!(v.handle_crossterm(up), None);
    assert_permission_action(&mut v, key('a'), PermissionAction::AllowSession);
}

#[tokio::test]
async fn approval8fix_size_error_still_allows_a_fresh_interrupt() {
    let mut v = show(80, 24, &approval("bash", false));
    v.set_clipboard(MemoryClipboard::new());
    select_approval_text(&mut v, "approval-probe");
    v.fail_next_frame_size = true;
    assert!(v.draw().is_err());
    let cancel = key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(matches!(
        v.handle_crossterm(cancel),
        Some(InputEvent::CtrlC { .. })
    ));
}

#[test]
fn approval8_leading_whitespace_preserves_scope_and_immediate_approval() {
    for prefix in ["\n".to_owned(), " ".repeat(50)] {
        let command = prefix + "printf approval-probe";
        let card = command_card(&command, Some(&command));
        let mut v = show(55, 14, &card);
        assert!(card_has(&v, "printf"), "{}", v.test_backend());
        assert!(card_has(&v, "Scope:"), "{}", v.test_backend());
        assert_permission_action(&mut v, key('a'), PermissionAction::AllowSession);

        let mut v = show(55, 14, &command_card(&command, None));
        assert!(card_has(&v, "printf"), "{}", v.test_backend());
        assert_permission_action(&mut v, key('y'), PermissionAction::AllowOnce);
    }
}

#[test]
fn approval8_resize_roundtrip_preserves_reading_position_until_navigation() {
    let cmd = "cargo test --locked -p tandrio --lib tui::app::tests::permission -- --test-threads=2 --nocapture";
    let mut v = show(55, 14, &command_card(cmd, None));
    v.handle_crossterm(key_code(KeyCode::PageDown));
    v.draw().unwrap();
    assert!(card_has(&v, "2/3"));
    let second = v.permission.as_ref().unwrap().body_anchor.unwrap();
    assert_eq!(second.byte, cmd.find("tui::").unwrap());

    for (width, height) in [(80, 24), (40, 12), (55, 14)] {
        resize_view(&mut v, width, height);
        if width == 80 {
            assert!(!card_has(&v, "1/3") && card_has(&v, "--nocapture"));
            assert_eq!(v.permission.as_ref().unwrap().body_scroll, 0);
        }
    }
    assert!(card_has(&v, "2/3"), "{}", v.test_backend());
    assert_eq!(v.permission.as_ref().unwrap().body_anchor, Some(second));
    assert!(card_has(&v, "tui::app::tests::permission"));

    v.handle_crossterm(key_code(KeyCode::PageDown));
    v.draw().unwrap();
    assert!(card_has(&v, "3/3"));
    resize_view(&mut v, 80, 24);
    // A page key that cannot move the one-page body must not lose the anchor.
    v.handle_crossterm(key_code(KeyCode::PageDown));
    v.draw().unwrap();
    resize_view(&mut v, 55, 14);
    assert!(card_has(&v, "3/3") && card_has(&v, "--nocapture"));

    let mut other = command_card(cmd, None);
    other.prompt_id = uuid::Uuid::from_u128(99);
    v.set_permission_card(Some(&other));
    v.draw().unwrap();
    assert!(card_has(&v, "1/3"));
}
