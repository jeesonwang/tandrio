use super::*;
use crate::tui::overlays::{
    CopyState, DetailListKind, DetailListState, EffortState, ForkState, ModelState,
    PermissionsState, RenameState,
};

fn action_text(v: &TuiView, width: usize) -> String {
    let line = v.prepare_action_line(width, v.slash_card_open(), v.mention_card_open());
    assert!(line.width() <= width, "{line:?}");
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

fn action_shows(v: &TuiView, expected: &str) {
    assert!(
        (0..=100).any(|width| action_text(v, width) == expected),
        "no width showed {expected:?}"
    );
}

fn assert_no_actions(v: &TuiView, actions: &[&str]) {
    for width in 0..=100 {
        let text = action_text(v, width);
        for action in actions {
            assert!(
                !text.contains(action),
                "unavailable {action:?} at width {width}: {text:?}"
            );
        }
    }
}

#[test]
fn question_help_hint_tracks_the_actual_empty_input_shortcut() {
    let mut idle = TuiView::headless_for_test(80, 24);
    assert_eq!(action_text(&idle, 80), "? help");
    assert!(matches!(
        idle.handle_crossterm(key('?')),
        Some(InputEvent::Line(line)) if line == "/help"
    ));

    for draft in ["是否放", "draft", " ", "\n\t"] {
        let mut v = TuiView::headless_for_test(80, 24);
        v.input.set_text(draft);
        v.draw().unwrap();
        assert!(!buffer_row(&v, footer_row(&v)).contains("? help"));
        assert_no_actions(&v, &["? help"]);
        if !draft.trim().is_empty() {
            assert_eq!(action_text(&v, 80), "Enter send");
        }
        assert!(v.handle_crossterm(key('?')).is_none());
        assert_eq!(v.input.buffer(), format!("{draft}?"));
        v.clear_input();
        assert_eq!(action_text(&v, 80), "? help");
    }
}

#[test]
fn parked_continuations_and_images_do_not_advertise_question_help() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.input.set_text(r"parked\");
    assert!(v.input.submit().is_none());
    assert!(v.input.has_pending_continuation());
    assert_no_actions(&v, &["? help"]);
    assert!(v.handle_crossterm(key('?')).is_none());
    assert_eq!(v.input.buffer(), "?");

    let mut v = TuiView::headless_for_test(80, 24);
    assert!(v
        .input
        .insert_image(protocol::ImageRef::path("fixture.png")));
    assert_no_actions(&v, &["? help"]);
    assert_eq!(action_text(&v, 80), "Enter send");
    assert!(v.handle_crossterm(key('?')).is_none());
}

#[test]
fn history_refresh_keeps_draft_and_attachment_until_submission_is_available() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_input("unsent draft ");
    assert!(v
        .input
        .insert_image(protocol::ImageRef::path("fixture.png")));
    let draft = v.input_draft();
    v.set_history_notice(Some(crate::ui::HistoryNotice::Refreshing));

    assert_eq!(action_text(&v, 80), "Refreshing history…");
    assert!(v.handle_crossterm(key_enter()).is_none());
    assert_eq!(v.input_draft(), draft);

    v.set_history_notice(None);
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::ComposerSubmit(submission))
            if submission.text == draft.text && submission.image_spans == draft.image_spans
    ));
}

#[test]
fn running_turn_hints_distinguish_steering_from_queueing() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_queue(&PromptQueueView {
        unconfirmed: Vec::new(),
        running_prompt_id: Some("running".into()),
        queued: Vec::new(),
    });
    assert_eq!(action_text(&v, 80), "? help");
    assert!(v
        .handle_crossterm(key_mod(KeyCode::Char('o'), KeyModifiers::CONTROL))
        .is_none());
    assert_no_actions(&v, &["queue", "steer"]);

    v.input.set_text("follow-up");
    assert_eq!(action_text(&v, 80), "Enter steer · Ctrl+Q queue");
    v.set_follow_up_behavior(crate::config::FollowUpBehavior::Queue);
    assert_eq!(action_text(&v, 80), "Enter queue · Ctrl+O steer");
    assert_no_actions(&v, &["? help"]);
    assert!(matches!(
        v.handle_crossterm(key_mod(KeyCode::Char('o'), KeyModifiers::CONTROL)),
        Some(InputEvent::SteerSubmit)
    ));

    v.clear_input();
    seed_two_queued(&mut v);
    assert_eq!(action_text(&v, 80), "? help");
    assert_no_actions(&v, &["steer", "x interrupt"]);
    assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());
    v.queued[0].leased = true;
    assert_no_actions(&v, &["x interrupt", "steer"]);
}

#[test]
fn empty_queue_edits_and_pending_session_operations_hide_save_and_steer() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    assert!(v.begin_queue_edit("a".into()));
    v.input.set_text(" \n\t");
    assert_no_actions(&v, &["save", "steer", "? help"]);
    assert_eq!(action_text(&v, 80), "Esc cancel");
    assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());

    v.input.set_text("edited");
    assert!(action_text(&v, 80).contains("Enter save"));
    v.set_session_replace_pending(true);
    assert_no_actions(&v, &["save", "steer"]);
    assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());
    assert!(v
        .handle_crossterm(key_mod(KeyCode::Char('o'), KeyModifiers::CONTROL))
        .is_none());
    v.set_session_replace_pending(false);
    assert!(matches!(
        v.handle_crossterm(key_code(KeyCode::Enter)),
        Some(InputEvent::QueueEdit { text, .. }) if text == "edited"
    ));
}

#[test]
fn pending_session_operations_hide_composer_submissions() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.input.set_text("draft");
    v.set_session_replace_pending(true);
    assert_no_actions(&v, &["send", "queue", "steer", "? help"]);
    assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());
    assert!(v
        .handle_crossterm(key_mod(KeyCode::Char('o'), KeyModifiers::CONTROL))
        .is_none());
    v.set_session_replace_pending(false);
    assert!(action_text(&v, 80).contains("Enter steer · Ctrl+Q queue"));
}

#[test]
fn queue_save_hint_includes_a_parked_continuation() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    assert!(v.begin_queue_edit("a".into()));
    v.input.set_text(r"edited\");
    assert!(v.input.submit().is_none());
    assert!(v.input.buffer().is_empty());
    assert!(action_text(&v, 80).contains("Enter save"));
    assert!(matches!(
        v.handle_crossterm(key_code(KeyCode::Enter)),
        Some(InputEvent::QueueEdit { text, .. }) if text.contains("edited")
    ));
}

#[test]
fn mention_without_candidates_advertises_submit_instead_of_insert() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.stub_mention_listing(vec!["src/main.rs".into()], false);
    v.handle_crossterm(Event::Paste("draft @missing".into()));
    v.draw().unwrap();
    assert!(v.mention_card_open());
    assert_no_actions(&v, &["insert", "select", "? help"]);
    assert!(action_text(&v, 80).contains("Enter submit"));
    assert!(matches!(
        v.handle_crossterm(key_code(KeyCode::Enter)),
        Some(InputEvent::Line(text)) if text == "draft @missing"
    ));
}

#[test]
fn pending_mentions_keep_tab_completion_but_hide_blocked_enter() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.stub_mention_listing(vec!["src/main.rs".into()], false);
    v.handle_crossterm(Event::Paste("@src".into()));
    v.set_session_replace_pending(true);
    v.draw().unwrap();
    assert!(v.mention_card_open());
    assert_no_actions(&v, &["Enter"]);
    assert_no_actions(&v, &["Tab", "→ insert"]);
    assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());
    assert_eq!(v.input.buffer(), "@src");
    assert!(v.handle_crossterm(key_code(KeyCode::Tab)).is_none());
    assert!(v.input.buffer().contains("src/main.rs"));
}

#[test]
fn empty_mention_results_do_not_advertise_submit_from_scrollback() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.stub_mention_listing(Vec::new(), false);
    v.handle_crossterm(Event::Paste("@missing".into()));
    v.focus = Focus::Scrollback;
    v.draw().unwrap();
    assert!(v.mention_card_open());
    assert_no_actions(&v, &["submit", "insert", "select", "Enter"]);
    assert_eq!(action_text(&v, 80), "Esc close");
    assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());
}

#[test]
fn pending_slash_commands_keep_completion_but_hide_submission() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.handle_crossterm(Event::Paste("/hel".into()));
    v.set_session_replace_pending(true);
    v.draw().unwrap();
    assert!(v.slash_card_open());
    assert_no_actions(&v, &["Enter", "submit", "steer"]);
    assert_eq!(action_text(&v, 80), "↑/↓ select · Tab complete · Esc close");
    assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());
    assert_eq!(v.input.buffer(), "/hel");
    v.handle_crossterm(key_code(KeyCode::Tab));
    assert_eq!(v.input.buffer(), "/help ");
}

#[test]
fn leased_queue_items_hide_locked_actions_and_reordering() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.queued[0].leased = true;
    focus_queue(&mut v);
    v.overlays.queue.as_mut().unwrap().selected = 0;
    v.draw().unwrap();
    assert_no_actions(
        &v,
        &[
            "reorder",
            "edit",
            "delete",
            "steer",
            "x interrupt",
            "? help",
        ],
    );
    assert!(action_text(&v, 80).contains("Esc back"));
    for event in [key('e'), key('d'), key('j'), key_code(KeyCode::Enter)] {
        assert!(v.handle_crossterm(event).is_none());
    }
    v.overlays.queue.as_mut().unwrap().selected = 1;
    v.draw().unwrap();
    assert_no_actions(&v, &["reorder"]);
    assert!(action_text(&v, 80).contains("e edit"));
    assert!(matches!(
        v.handle_crossterm(key_code(KeyCode::Enter)),
        Some(InputEvent::QueueSteer(id)) if id == "b"
    ));
}

#[test]
fn queue_review_hint_requires_an_empty_focused_composer() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.draw().unwrap();
    assert!(buffer_has(&v, "↑ to review"));
    v.input.set_text("draft");
    v.draw().unwrap();
    assert!(!buffer_has(&v, "↑ to review"));
    v.handle_crossterm(key_code(KeyCode::Up));
    assert!(!v.overlays.queue_focused());
    v.clear_input();
    v.handle_crossterm(key_code(KeyCode::Tab));
    v.draw().unwrap();
    assert!(!buffer_has(&v, "↑ to review"));
    v.handle_crossterm(key_code(KeyCode::Tab));
    v.draw().unwrap();
    assert!(buffer_has(&v, "↑ to review"));
    v.handle_crossterm(key_code(KeyCode::Up));
    assert!(v.overlays.queue_focused());
}

#[test]
fn empty_picker_and_copy_lists_do_not_advertise_actions() {
    for kind in 0..6 {
        let mut v = TuiView::headless_for_test(80, 24);
        match kind {
            0 => {
                v.overlays.model = Some(ModelState {
                    detail_scroll: None,
                    current: "m".into(),
                    small: None,
                    entries: Vec::new(),
                    selected: 0,
                })
            }
            1 => {
                v.overlays.effort = Some(EffortState {
                    current: "medium".into(),
                    levels: Vec::new(),
                    selected: 0,
                })
            }
            2 => {
                v.overlays.copy = Some(CopyState {
                    items: Vec::new(),
                    selected: 0,
                })
            }
            3 => {
                v.overlays.detail_list =
                    Some(DetailListState::new(DetailListKind::Status(Vec::new())))
            }
            4 => {
                v.overlays.rewind = Some(RewindState::Picker {
                    points: Vec::new(),
                    selected: 0,
                })
            }
            _ => {
                v.overlays.rename = Some(RenameState {
                    buffer: " \t".into(),
                    cursor: 2,
                })
            }
        }
        assert_no_actions(
            &v,
            &[
                "Enter", "apply", "review", "copy", "save", "select", "? help",
            ],
        );
        if v.modal_is_open() {
            v.draw().unwrap();
            assert!(buffer_has(&v, "Esc close"));
        } else {
            assert!(action_text(&v, 80).contains("Esc"));
        }
        assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());
    }
}

#[test]
fn mode_pickers_advertise_navigation_select_and_close() {
    let mut v = TuiView::headless_for_test(80, 24);
    let sample = sample_model_overlay();
    v.overlays.model = Some(ModelState {
        detail_scroll: None,
        current: sample.current,
        small: None,
        entries: sample.entries,
        selected: 0,
    });
    v.draw().unwrap();
    assert!(
        buffer_has(
            &v,
            "↑/↓ select · Enter main · Space set small · → details · Esc close"
        ),
        "{}",
        v.test_backend()
    );
    assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());
    assert!(v.overlays.model.is_none());

    v.overlays.effort = Some(EffortState {
        current: "medium".into(),
        levels: vec!["medium".into(), "high".into()],
        selected: 1,
    });
    assert_eq!(action_text(&v, 80), "↑/↓ select · Enter choose · Esc close");
    v.overlays.effort.as_mut().unwrap().selected = 0;
    assert_eq!(action_text(&v, 80), "↑/↓ select · Enter choose · Esc close");
    assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());
    assert!(v.overlays.effort.is_none());

    v.overlays.permissions = Some(PermissionsState::new(
        shell::PermissionMode::Auto,
        shell::PermissionMode::Auto,
    ));
    assert_eq!(action_text(&v, 80), "↑/↓ select · Enter choose · Esc close");
    v.overlays.permissions.as_mut().unwrap().selected = 0;
    assert_eq!(action_text(&v, 80), "↑/↓ select · Enter choose · Esc close");
    v.overlays.permissions.as_mut().unwrap().selected = 2;
    assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());
    assert!(v.overlays.permissions.is_none());

    v.overlays.fork = Some(ForkState::new(
        crate::ui::WorktreeChoiceKind::Fork,
        None,
        false,
    ));
    assert_eq!(
        action_text(&v, 80),
        "↑/↓ select · Space remember · Enter confirm · Esc cancel"
    );
    assert_eq!(action_text(&v, 40), "↑/↓ · Space remember · Enter · Esc");
    v.overlays.fork = None;
}

#[test]
fn rename_advertises_save_and_cancel() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlays.rename = Some(RenameState {
        buffer: "renamed session".into(),
        cursor: 15,
    });
    assert_eq!(action_text(&v, 80), "Enter save · Esc cancel");
    assert!(matches!(
        v.handle_crossterm(key_code(KeyCode::Enter)),
        Some(InputEvent::Line(line)) if line == "/rename renamed session"
    ));
}

#[test]
fn scrollback_hints_follow_selection_and_fold_state() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.handle_crossterm(key_code(KeyCode::Tab));
    assert_eq!(action_text(&v, 80), "Tab to input");
    v.handle_crossterm(key_code(KeyCode::Tab));
    v.apply_event(&SessionEvent::ReasoningDelta {
        text: "thought body".into(),
    });
    v.draw().unwrap();
    v.handle_crossterm(key_code(KeyCode::Tab));
    assert!(action_text(&v, 80).contains("→ expand"));
    assert_no_actions(&v, &["← collapse", "Enter fold"]);
    action_shows(&v, "Enter expand · Tab to input");
    v.handle_crossterm(key_code(KeyCode::Right));
    v.draw().unwrap();
    assert!(action_text(&v, 80).contains("← collapse"));
    assert_no_actions(&v, &["→ expand", "Enter expand"]);
    action_shows(&v, "Enter fold · Tab to input");
    v.handle_crossterm(key_code(KeyCode::Enter));
    v.draw().unwrap();
    assert!(action_text(&v, 80).contains("→ expand"));
    assert_no_actions(&v, &["Enter fold"]);
    action_shows(&v, "Enter expand · Tab to input");
}

#[test]
fn group_member_left_hint_describes_collapsing_the_group() {
    let mut v = TuiView::headless_for_test(80, 24);
    finish_view_tool(&mut v, "r1", "read_file", "src/app.rs");
    finish_view_tool(&mut v, "r2", "read_file", "src/render.rs");
    v.draw().unwrap();
    let first = v.transcript.entries()[0].id();
    let header = InteractionTarget::GroupHeader(first);
    let member = InteractionTarget::Member(first);
    v.focus = Focus::Scrollback;
    v.selection = Some(header);
    assert!(!v.activity_state.expanded(first));
    assert_no_actions(&v, &["Enter fold"]);
    action_shows(&v, "Enter expand · Tab to input");

    v.handle_crossterm(key_code(KeyCode::Right));
    v.handle_crossterm(key_code(KeyCode::Right));
    v.draw().unwrap();
    assert_eq!(v.selection, Some(member));
    assert_eq!(v.member_collapsed(first), Some(true));
    assert!(action_text(&v, 100).contains("← collapse group"));
    assert_no_actions(&v, &["← to group", "Enter fold"]);
    action_shows(&v, "Enter expand · Tab to input");
    v.selection = Some(header);
    assert!(v.activity_state.expanded(first));
    assert_no_actions(&v, &["Enter expand", "enter group"]);
    action_shows(&v, "Enter fold · Tab to input");
    v.selection = Some(member);

    v.handle_crossterm(key_code(KeyCode::Left));
    v.draw().unwrap();
    assert_eq!(v.selection, Some(header));
    assert!(!v.activity_state.expanded(first));
    assert_eq!(v.member_collapsed(first), Some(true));
    assert_no_actions(&v, &["← collapse group"]);

    v.handle_crossterm(key_code(KeyCode::Right));
    v.handle_crossterm(key_code(KeyCode::Right));
    v.handle_crossterm(key_code(KeyCode::Right));
    v.draw().unwrap();
    assert_eq!(v.selection, Some(member));
    assert_eq!(v.member_collapsed(first), Some(false));
    assert!(action_text(&v, 100).contains("← collapse"));
    assert_no_actions(&v, &["← collapse group", "← to group", "Enter expand"]);
    action_shows(&v, "Enter fold · Tab to input");

    v.handle_crossterm(key_code(KeyCode::Left));
    v.draw().unwrap();
    assert_eq!(v.selection, Some(member));
    assert!(v.activity_state.expanded(first));
    assert_eq!(v.member_collapsed(first), Some(true));
    assert!(action_text(&v, 100).contains("← collapse group"));

    v.handle_crossterm(key_code(KeyCode::Left));
    v.draw().unwrap();
    assert_eq!(v.selection, Some(header));
    assert!(!v.activity_state.expanded(first));
}

#[test]
fn ungrouped_nonfoldable_member_does_not_advertise_group_collapse() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_user("user message");
    v.draw().unwrap();
    let user = v.transcript.entries()[0].id();
    v.handle_crossterm(key_code(KeyCode::Tab));
    assert_eq!(v.selection, Some(InteractionTarget::Member(user)));
    assert_eq!(v.member_collapsed(user), None);
    assert_no_actions(&v, &["← collapse", "← to group", "Enter fold"]);

    v.handle_crossterm(key_code(KeyCode::Left));
    assert_eq!(v.selection, Some(InteractionTarget::Member(user)));
}

#[test]
fn permission_hint_hides_allow_when_the_command_cannot_be_reviewed() {
    let mut v = TuiView::headless_for_test(19, 24);
    v.set_permission_ask(Some(("bash", "echo secret")));
    assert_no_actions(&v, &["allow"]);
    assert!(action_text(&v, 80).contains("n/Esc deny"));
    assert!(v.handle_crossterm(key('y')).is_none());
    assert!(matches!(
        v.handle_crossterm(key_code(KeyCode::Esc)),
        Some(InputEvent::Line(line)) if line == "n"
    ));
}

#[test]
fn ctrl_b_hint_shows_only_when_can_ctrl_b_background() {
    let mut v = TuiView::headless_for_test(80, 24);

    // Idle: no active foreground bash
    assert_no_actions(&v, &["Ctrl+B background"]);

    // Exactly one active spawned foreground bash
    v.apply_event(&SessionEvent::ForegroundBashSpawned {
        call_id: "c1".into(),
    });
    assert!(
        action_text(&v, 80).contains("Ctrl+B background"),
        "hint must show when can_ctrl_b_background is true: {}",
        action_text(&v, 80)
    );

    // Non-empty draft hides hint
    v.input.set_text("draft");
    assert_no_actions(&v, &["Ctrl+B background"]);
    v.clear_input();
    assert!(action_text(&v, 80).contains("Ctrl+B background"));

    // Scrollback focus hides hint
    v.focus = Focus::Scrollback;
    assert_no_actions(&v, &["Ctrl+B background"]);
    v.focus = Focus::Input;
    assert!(action_text(&v, 80).contains("Ctrl+B background"));

    // Modal open hides hint
    let _ = v.overlay(OverlayCommand::Open(OverlayOpen::Tasks {
        tasks: Vec::new(),
    }));
    assert_no_actions(&v, &["Ctrl+B background"]);
    v.close_modal();
    assert!(action_text(&v, 80).contains("Ctrl+B background"));

    // Foreground cleared hides hint
    v.apply_event(&SessionEvent::ForegroundBashCleared {
        call_id: "c1".into(),
    });
    assert_no_actions(&v, &["Ctrl+B background"]);
}

fn background_task(id: &str) -> tools::RunningTaskSnapshot {
    tools::RunningTaskSnapshot {
        id: id.into(),
        command: "cargo test".into(),
        started_at_ms: 0,
    }
}

#[test]
fn activity_hint_counts_active_subagents_above_input_with_or_without_rail() {
    use super::subagents::snapshot;
    use tools::AgentStatus::*;

    for width in [60, 120] {
        let mut v = TuiView::headless_for_test(width, 24);
        let mut waiting = snapshot("/root/build/review", Running);
        waiting.waiting_for_approval = true;
        v.set_subagents(&[
            snapshot("/root", Running),
            snapshot("/root/build", Running),
            snapshot("/root/build", Running),
            snapshot("/root/pending", PendingInit),
            waiting,
            snapshot("/root/done", Completed),
            snapshot("/root/interrupted", Interrupted),
        ]);
        v.draw().unwrap();
        assert_eq!(v.geometry.rail_area.width > 0, width == 120);
        let (_, row) = row_above_input(&v);
        assert!(
            row.contains("• 3 subagents active · /subagents to view"),
            "{row}"
        );
        assert!(!buffer_row(&v, footer_row(&v)).contains("/subagents"));

        v.set_subagents(&[snapshot("/root/done", Completed)]);
        v.draw().unwrap();
        assert!(!buffer_has(&v, "/subagents"), "{}", buffer_text(&v));
    }
}

#[test]
fn activity_hint_shares_the_turn_row_and_survives_turn_end() {
    let mut v = TuiView::headless_for_test(140, 24);
    v.set_subagents(&[super::subagents::snapshot(
        "build",
        tools::AgentStatus::Running,
    )]);
    v.set_running_tasks(&[background_task("one"), background_task("two")]);
    v.begin_turn();
    v.draw().unwrap();
    let (y, row) = row_above_input(&v);
    assert!(
        row.contains("Waiting for response… · 1 subagent active · 2 background tasks running"),
        "{row}"
    );
    assert!(row.contains("Ctrl+C stop"), "{row}");
    v.apply_event(&SessionEvent::TurnEnded {
        prompt_id: "p1".into(),
        outcome: shell::TurnOutcome::Completed {
            final_text: String::new(),
        },
    });
    v.set_input("next message");
    v.draw().unwrap();
    let (idle_y, row) = row_above_input(&v);
    assert_eq!(idle_y, y);
    assert!(
        row.contains("• 1 subagent active · /subagents · 2 background tasks running · /tasks"),
        "{row}"
    );
    assert!(!row.contains("Ctrl+C stop"));
    assert!(!v.turn_status.animation_active());
    assert!(buffer_row(&v, footer_row(&v)).contains("Enter send"));
    v.set_running_tasks(&[]);
    v.draw().unwrap();
    assert!(row_above_input(&v)
        .1
        .contains("• 1 subagent active · /subagents to view"));
}

#[test]
fn activity_hint_redraws_on_task_count_changes_without_rail() {
    let mut v = TuiView::headless_for_test(60, 24);
    let now = Instant::now();
    v.draw().unwrap();
    v.set_running_tasks(&[background_task("one")]);
    v.tick(now);
    let (_, row) = row_above_input(&v);
    assert_eq!(row.trim(), "• 1 background task running · /tasks to view");
    let draws = v.draw_count;
    v.set_running_tasks(&[background_task("other")]);
    v.tick(now + Duration::from_secs(1));
    assert_eq!(v.draw_count, draws);
    v.set_running_tasks(&[]);
    v.tick(now + Duration::from_secs(2));
    assert_eq!(v.draw_count, draws + 1);
    assert!(!buffer_has(&v, "background task"));
    assert!(!v.needs_running_task_poll());
}

#[test]
fn activity_hint_yields_to_focused_queue_in_short_terminals() {
    for height in [9, 11, 12] {
        let mut v = TuiView::headless_for_test(60, height);
        v.set_running_tasks(&[background_task("one")]);
        seed_two_queued(&mut v);
        focus_queue(&mut v);
        v.draw().unwrap();
        assert!(v.overlays.queue_visible > 0, "{}", v.test_backend());
        assert_eq!(buffer_has(&v, "/tasks"), height == 12);
        assert_eq!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::QueueSteer("b".into()))
        );
    }
}

#[test]
fn activity_hint_preserves_foreground_retry_approval_and_cancel() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_subagents(&[super::subagents::snapshot(
        "build",
        tools::AgentStatus::Running,
    )]);
    v.set_running_tasks(&[background_task("one"), background_task("two")]);
    v.begin_turn();
    let start = Instant::now();
    v.apply_event(&SessionEvent::Retrying {
        request_id: "req".into(),
        attempt: 2,
        max_retries: 3,
        delay: Duration::from_secs(4),
        reason: sampler::RetryReasonKind::RateLimited,
    });
    v.draw_at(start).unwrap();
    let (_, row) = row_above_input(&v);
    assert!(row.contains("retry 2/3 in 4s"), "{row}");
    v.draw_at(start + Duration::from_millis(1500)).unwrap();
    assert!(row_above_input(&v).1.contains("retry 2/3 in 3s"));
    v.turn_status.set_permission_waiting(true, start);
    v.draw().unwrap();
    assert!(row_above_input(&v).1.contains("Waiting for approval…"));
    v.turn_status.set_permission_waiting(false, start);
    v.set_cancelling();
    v.draw().unwrap();
    assert!(row_above_input(&v).1.contains("Cancelling…"));
}

#[test]
fn activity_hint_keeps_joined_emoji_and_complete_task_count_in_rendered_cells() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_subagents(&[super::subagents::snapshot(
        "build",
        tools::AgentStatus::Running,
    )]);
    v.set_running_tasks(&[background_task("one"), background_task("two")]);
    v.begin_turn();
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "c".into(),
        name: "bash".into(),
        summary: "👩‍💻abcdefghijklmnopqrstuvwxyz123456789".into(),
        display: None,
    });
    v.draw().unwrap();
    let area = v.geometry.input_area;
    let row = buffer_row_in(&v, area, area.y - 1);
    assert!(
        row.contains("👩‍💻") && row.contains("1 subagent · 2 tasks"),
        "{row}"
    );
}

#[test]
fn activity_hint_keeps_both_counts_on_narrow_turns() {
    let mut v = TuiView::headless_for_test(48, 24);
    v.set_subagents(&[super::subagents::snapshot(
        "build",
        tools::AgentStatus::Running,
    )]);
    v.set_running_tasks(&[background_task("one"), background_task("two")]);
    v.begin_turn();
    v.turn_status
        .set_activity(ActivityKind::Thinking, Instant::now());
    v.draw().unwrap();
    let (_, row) = row_above_input(&v);
    assert!(row.contains("Thinking… · 1 subagent · 2 tasks"), "{row}");
}
