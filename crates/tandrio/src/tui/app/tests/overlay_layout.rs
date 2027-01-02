use super::*;

fn modal_cases() -> Vec<(OverlayKind, OverlayOpen)> {
    let model = sample_model_overlay();
    vec![
        (
            OverlayKind::Help,
            OverlayOpen::Help {
                session_id: "layout".into(),
            },
        ),
        (
            OverlayKind::Settings,
            OverlayOpen::Settings {
                snapshot: sample_snapshot(),
            },
        ),
        (
            OverlayKind::Resume,
            OverlayOpen::Resume {
                generation: 1,
                scanning: false,
                entries: vec![picker_entry("/tmp/missing.jsonl", "session", "detail")],
            },
        ),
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
        (
            OverlayKind::Copy,
            OverlayOpen::Copy {
                items: (0..12).map(|i| format!("reply-{i}")).collect(),
            },
        ),
        (
            OverlayKind::Status,
            OverlayOpen::Status {
                lines: (0..12)
                    .map(|i| {
                        (
                            crate::ui::StatusKey::Notification(format!("key-{i}")),
                            "value".into(),
                        )
                    })
                    .collect(),
            },
        ),
        (OverlayKind::Subagents, OverlayOpen::Subagents),
        (
            OverlayKind::Agents,
            OverlayOpen::Agents { roles: Vec::new() },
        ),
        (
            OverlayKind::Model,
            OverlayOpen::Model {
                current: model.current,
                small: None,
                entries: model.entries,
            },
        ),
        (
            OverlayKind::Effort,
            OverlayOpen::Effort {
                current: "medium".into(),
                levels: vec!["low".into(), "medium".into(), "high".into()],
            },
        ),
        (
            OverlayKind::Permissions,
            OverlayOpen::Permissions {
                trust: shell::WorkspaceTrust::Trusted,
                configured: shell::PermissionMode::Auto,
            },
        ),
        (
            OverlayKind::Fork,
            OverlayOpen::Fork {
                kind: crate::ui::WorktreeChoiceKind::Fork,
                title: Some("Branch".into()),
                dirty: false,
            },
        ),
        (
            OverlayKind::Rename,
            OverlayOpen::Rename {
                initial: "title".into(),
            },
        ),
        (
            OverlayKind::Rewind,
            OverlayOpen::RewindPicker {
                points: (0..12)
                    .map(|i| RewindPick {
                        prompt_index: i,
                        preview: format!("prompt-{i}"),
                    })
                    .collect(),
            },
        ),
        (
            OverlayKind::Rewind,
            OverlayOpen::RewindConfirm {
                target: 1,
                preview: "prompt".into(),
            },
        ),
        (OverlayKind::Delete, OverlayOpen::Delete),
    ]
}

fn populate(v: &mut TuiView, panels: bool, multiline: bool, scrolled: bool, toast: bool) {
    fill_users(v, 40);
    if panels {
        seed_two_queued(v);
        v.apply_event(&SessionEvent::TodosUpdated {
            items: (0..10)
                .map(|i| tools::TodoItem {
                    id: i.to_string(),
                    content: format!("todo-{i}"),
                    status: tools::TodoStatus::Pending,
                })
                .collect(),
            prompt_text: String::new(),
            generation: 1,
        });
    }
    if multiline {
        v.input.insert_str("a\nb\nc\nd\ne\nf");
    }
    if toast {
        v.toast(
            "layout notification",
            Duration::from_secs(60),
            ToastKind::Info,
        );
    }
    v.draw().unwrap();
    if scrolled {
        v.handle_crossterm(key_code(KeyCode::PageUp));
        v.draw().unwrap();
    }
}

// Snapshot the underlying viewport, not the floating rectangles or their paint.
fn viewport(
    v: &TuiView,
) -> (
    Rect,
    Rect,
    Rect,
    Rect,
    usize,
    u16,
    bool,
    Option<ScrollAnchor>,
) {
    (
        v.geometry.transcript_area,
        v.geometry.input_area,
        v.geometry.footer_area,
        v.geometry.rail_area,
        v.scroll,
        v.page,
        v.follow,
        v.anchor,
    )
}

#[test]
fn modal_never_leaves_partial_draft_rows() {
    for height in 22..=34 {
        for draft in ["draft", "draft\nsecond\nthird"] {
            let mut v = TuiView::headless_for_test(92, height);
            v.handle_crossterm(Event::Paste(draft.into()));
            v.draw().unwrap();
            let input = v.geometry.input_area;
            v.overlay(OverlayCommand::Open(OverlayOpen::Help {
                session_id: "layout".into(),
            }));
            v.draw().unwrap();
            let popup = v.overlays.modal_chrome.popup_area.unwrap();
            if input.intersects(popup) {
                for y in popup.bottom()..input.bottom() {
                    assert!(
                        buffer_row_in(&v, input, y).trim().is_empty(),
                        "{height}: {}",
                        v.test_backend()
                    );
                }
            } else {
                assert!(buffer_has(&v, "draft"));
            }
            v.handle_crossterm(key_code(KeyCode::Esc));
            v.draw().unwrap();
            assert!(buffer_has(&v, "draft"));
        }
    }
}

#[test]
fn status_modal_preserves_history_and_restores_queue() {
    for (scrolled, queued) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut v = TuiView::headless_for_test(118, 34);
        if queued {
            seed_two_queued(&mut v);
        }
        populate(&mut v, false, false, scrolled, false);
        let before = viewport(&v);
        let cue = v.geometry.cue_area;
        let queue = v.geometry.queue_list_area;
        assert_eq!(cue.height > 0, scrolled);
        v.overlay(OverlayCommand::Open(OverlayOpen::Status {
            lines: (0..12)
                .map(|i| {
                    (
                        crate::ui::StatusKey::Notification(format!("key-{i}")),
                        "value".into(),
                    )
                })
                .collect(),
        }));
        for event in [KeyCode::End, KeyCode::Right, KeyCode::Left] {
            v.handle_crossterm(key_code(event));
            v.draw().unwrap();
            assert!(v.geometry.card_layout.is_none());
            let popup = v.overlays.modal_chrome.popup_area.unwrap();
            assert!(popup.width > 60);
            if event == KeyCode::Right {
                assert_eq!(popup.height, 6);
            } else {
                assert!(popup.height > 10);
            }
            assert_eq!(viewport(&v), before);
        }
        let y = find_row(&v, "key-10").unwrap();
        let x = v.overlays.modal_chrome.popup_area.unwrap().x + 4;
        v.handle_crossterm(mouse_down(x, y));
        v.handle_crossterm(mouse_up(x, y));
        assert_eq!(v.overlays.detail_list.as_ref().unwrap().selected, 10);
        v.handle_crossterm(key_code(KeyCode::Esc));
        v.draw().unwrap();
        assert_eq!(v.geometry.cue_area, cue);
        assert_eq!(v.geometry.queue_list_area, queue);
        assert_eq!(viewport(&v), before);
    }
}

#[test]
fn status_modal_keeps_notice_inside_and_restores_composer() {
    let mut v = TuiView::headless_for_test(60, 34);
    v.begin_turn();
    populate(&mut v, true, false, true, false);
    v.toast("layout notice", Duration::from_secs(60), ToastKind::Info);
    v.draw().unwrap();
    let before = viewport(&v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Status {
        lines: vec![(crate::ui::StatusKey::Model, "test-model".into())],
    }));
    v.draw().unwrap();
    let popup = v.overlays.modal_chrome.popup_area.unwrap();
    assert!(buffer_row_in(&v, popup, popup.bottom() - 1).contains("layout notice"));
    assert!(buffer_has(&v, "test-model"));
    v.handle_crossterm(key_code(KeyCode::Esc));
    v.draw().unwrap();
    assert!(buffer_has(&v, "Waiting for response"));
    assert_eq!(viewport(&v).0, before.0);
}

#[test]
fn lightweight_operation_cards_stay_above_the_composer() {
    for (width, height) in [(118, 34), (80, 24), (52, 18), (42, 12), (20, 6)] {
        for (panels, multiline, toast) in [
            (false, false, false),
            (false, true, false),
            (true, false, true),
            (true, true, true),
        ] {
            for (kind, open) in modal_cases().into_iter().filter(|(kind, _)| {
                matches!(
                    kind,
                    OverlayKind::Effort
                        | OverlayKind::Permissions
                        | OverlayKind::Copy
                        | OverlayKind::Rename
                        | OverlayKind::Fork
                )
            }) {
                let mut v = TuiView::headless_for_test(width, height);
                populate(&mut v, panels, multiline, false, toast);
                let before = viewport(&v);
                let queue_rows = v.geometry.queue_list_area.height;
                v.overlay(OverlayCommand::Open(open));
                v.draw().unwrap();
                let popup = v.geometry.card_layout.as_ref().unwrap().outer;
                let transcript = v.geometry.transcript_area;
                let input = v.geometry.input_area;
                assert_eq!(
                    (popup.x, popup.width),
                    (input.x, input.width),
                    "{kind:?} must align with the composer at {width}x{height}\n{}",
                    v.test_backend()
                );
                if transcript.height > 0 {
                    assert_eq!(
                        popup.bottom(),
                        transcript.bottom() + queue_rows,
                        "{kind:?} floated away from the composer at {width}x{height}\n{}",
                        v.test_backend()
                    );
                    assert!(popup.bottom() <= input.y);
                } else {
                    assert_eq!(popup.y, 0, "tiny picker must use the top fallback row");
                }
                assert_eq!(viewport(&v), before);
                v.handle_crossterm(key_code(KeyCode::Esc));
                v.draw().unwrap();
                assert!(!v.overlay_open(kind));
                assert!(v.geometry.card_layout.is_none());
                assert_eq!(viewport(&v), before);
            }
        }
    }
}

#[tokio::test]
async fn lightweight_copy_card_scrolls_and_copies_full_text_after_resize() {
    let clipboard = MemoryClipboard::new();
    let mut v = TuiView::headless_for_test(118, 34);
    v.set_clipboard(clipboard.clone());
    v.overlay(OverlayCommand::Open(OverlayOpen::Copy {
        items: (0..16)
            .map(|i| format!("reply-{i} 中文完整内容\nsecond line"))
            .collect(),
    }));
    for _ in 0..11 {
        v.handle_crossterm(key_code(KeyCode::Down));
    }
    for (width, height) in [(118, 34), (52, 18), (42, 12), (80, 24)] {
        v.test_backend_mut().resize(width, height);
        v.handle_crossterm(Event::Resize(width, height));
        v.draw().unwrap();
        let layout = v.geometry.card_layout.as_ref().unwrap();
        assert_eq!(layout.outer.bottom(), v.geometry.transcript_area.bottom());
        let x = layout.body.x + 1;
        let y = find_row(&v, "reply-11").expect("selected reply stays visible");
        assert!(y < v.geometry.input_area.y);
        v.handle_crossterm(key_code(KeyCode::Up));
        v.handle_crossterm(mouse_down(x, y));
        v.handle_crossterm(mouse_up(x, y));
        assert_eq!(v.overlays.copy.as_ref().unwrap().selected, 11);
    }
    v.handle_crossterm(key_enter());
    tokio::time::timeout(Duration::from_secs(1), async {
        while clipboard.texts().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(clipboard.texts(), ["reply-11 中文完整内容\nsecond line"]);
    assert!(!v.overlay_open(OverlayKind::Copy));
}

#[test]
fn compact_rename_shows_its_purpose_without_a_partial_border() {
    for (w, h) in [(20, 6), (24, 7)] {
        let mut v = TuiView::headless_for_test(w, h);
        v.overlay(OverlayCommand::Open(OverlayOpen::Rename {
            initial: String::new(),
        }));
        v.draw().unwrap();
        let layout = v.geometry.card_layout.as_ref().unwrap();
        assert_eq!(layout.outer, layout.body);
        assert!(buffer_row(&v, layout.body.y).contains("Rename"));
        assert_eq!(layout.outer.bottom(), v.geometry.input_area.y);
    }
}

#[test]
fn lightweight_rename_card_keeps_cjk_text_and_cursor_visible_after_resize() {
    let mut v = TuiView::headless_for_test(118, 34);
    v.set_input("unfinished draft");
    let initial = format!("{}TAIL", "会话标题".repeat(20));
    v.overlay(OverlayCommand::Open(OverlayOpen::Rename {
        initial: initial.clone(),
    }));
    for (width, height) in [(118, 34), (52, 18), (42, 12), (24, 7), (20, 6), (80, 24)] {
        v.test_backend_mut().resize(width, height);
        v.handle_crossterm(Event::Resize(width, height));
        v.draw().unwrap();
        let layout = v.geometry.card_layout.as_ref().unwrap();
        assert_eq!(layout.outer.bottom(), v.geometry.transcript_area.bottom());
        let body = layout.body;
        assert!(buffer_row(&v, body.y).contains("TAIL"));
        let cursor_x = (body.x..body.right())
            .find(|&x| v.test_backend().buffer()[(x, body.y)].symbol() == "L")
            .expect("visible end of title")
            + 1;
        assert!(cursor_x < body.right());
        v.test_backend_mut()
            .assert_cursor_position(Position::new(cursor_x, body.y));
    }
    v.handle_crossterm(key_code(KeyCode::Home));
    v.handle_crossterm(key('新'));
    v.handle_crossterm(key_code(KeyCode::End));
    v.handle_crossterm(key('!'));
    assert_eq!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::Line(format!("/rename 新{initial}!")))
    );
    assert!(v.overlay_open(OverlayKind::Rename));
    v.handle_crossterm(key_code(KeyCode::Esc));
    assert!(!v.overlay_open(OverlayKind::Rename));
    assert_eq!(v.input_text(), "unfinished draft");
}

#[test]
fn lightweight_fork_card_keeps_choices_and_mouse_hits_aligned_after_resize() {
    for (width, height) in [(118, 34), (52, 18), (42, 12)] {
        let mut v = TuiView::headless_for_test(118, 34);
        v.overlay(OverlayCommand::Open(OverlayOpen::Fork {
            kind: crate::ui::WorktreeChoiceKind::Fork,
            title: Some("Branch".into()),
            dirty: false,
        }));
        v.handle_crossterm(key_code(KeyCode::Down));
        v.test_backend_mut().resize(width, height);
        v.handle_crossterm(Event::Resize(width, height));
        v.draw().unwrap();
        let layout = v.geometry.card_layout.as_ref().unwrap();
        assert_eq!(layout.outer.bottom(), v.geometry.transcript_area.bottom());
        let x = layout.body.x + 1;
        let y = find_row(&v, "› Create new Git worktree").expect("selected worktree choice");
        assert!(y < v.geometry.input_area.y);
        v.handle_crossterm(key_code(KeyCode::Up));
        v.handle_crossterm(mouse_down(x, y));
        v.handle_crossterm(mouse_up(x, y));
        assert_eq!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::ForkConfirm {
                kind: crate::ui::WorktreeChoiceKind::Fork,
                worktree: true,
                remember: None,
                title: Some("Branch".into()),
            })
        );
        assert!(!v.overlay_open(OverlayKind::Fork));
    }
}

#[test]
fn worktree_picker_stacks_details_and_keeps_them_with_their_choice() {
    let mut v = TuiView::headless_for_test(52, 18);
    v.overlay(OverlayCommand::Open(OverlayOpen::Fork {
        kind: crate::ui::WorktreeChoiceKind::Fork,
        title: Some("Branch".into()),
        dirty: true,
    }));
    v.draw().unwrap();
    assert!(buffer_has(&v, "Fork session · Branch"));
    let current = find_row(&v, "› Use current Git worktree").unwrap();
    let new = find_row(&v, "Create new Git worktree").unwrap();
    assert_eq!(new, current + 2);
    assert!(buffer_row(&v, current + 1).contains("Keep working with uncommitted changes."));
    assert!(buffer_row(&v, new + 1).contains("Start from HEAD without uncommitted changes."));
    let x = v.geometry.card_layout.as_ref().unwrap().body.x + 4;
    for (row, choice) in [
        (new, "Create new Git worktree"),
        (current, "Use current Git worktree"),
    ] {
        v.handle_crossterm(mouse_down(x, row + 1));
        v.handle_crossterm(mouse_up(x, row + 1));
        v.draw().unwrap();
        assert!(buffer_row(&v, row).contains(&format!("› {choice}")));
        assert!(!v.overlays.fork.as_ref().unwrap().remember);
    }
}

#[test]
fn new_session_checkbox_survives_resize_and_only_actionable_rows_respond() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Fork {
        kind: crate::ui::WorktreeChoiceKind::New,
        title: None,
        dirty: true,
    }));
    v.handle_crossterm(key_code(KeyCode::Down));
    v.draw().unwrap();
    let x = v.geometry.card_layout.as_ref().unwrap().body.x + 2;
    let checkbox = find_row(&v, "Remember for").unwrap();
    let new = find_row(&v, "› Create new Git worktree").unwrap();
    assert_eq!(checkbox, new + 2);
    for y in [new, checkbox - 1] {
        v.handle_crossterm(mouse_down(x, y));
        v.handle_crossterm(mouse_up(x, y));
    }
    assert!(!v.overlays.fork.as_ref().unwrap().remember);
    v.handle_crossterm(mouse_down(x, checkbox));
    v.handle_crossterm(mouse_up(x, checkbox));

    for (width, height) in [(42, 12), (32, 8), (24, 6), (80, 24)] {
        v.test_backend_mut().resize(width, height);
        v.handle_crossterm(Event::Resize(width, height));
        v.draw().unwrap();
        assert!(buffer_has(&v, "Space"), "{}", v.test_backend());
        assert!(buffer_has(&v, "Enter"), "{}", v.test_backend());
        assert!(buffer_has(&v, "Esc"), "{}", v.test_backend());
        assert!(buffer_has(&v, "☑"), "{}", v.test_backend());
        let layout = v.geometry.card_layout.as_ref().unwrap();
        assert_eq!(layout.row_hits.len(), 3);
        if layout.body.height < 3 {
            assert!(
                buffer_has(&v, "Here") && buffer_has(&v, "›Worktree"),
                "{}",
                v.test_backend()
            );
            let (_, check) = layout.row_hits[2];
            for expected in [false, true] {
                v.handle_crossterm(mouse_down(check.x, check.y));
                v.handle_crossterm(mouse_up(check.x, check.y));
                assert_eq!(v.overlays.fork.as_ref().unwrap().remember, expected);
            }
        } else {
            assert!(
                buffer_has(&v, "Use current Git worktree")
                    && buffer_has(&v, "Remember")
                    && buffer_has(&v, "› Create new Git worktree"),
                "{}",
                v.test_backend()
            );
        }
    }
    assert_eq!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::ForkConfirm {
            kind: crate::ui::WorktreeChoiceKind::New,
            worktree: true,
            remember: Some(crate::config::WorktreePreference::Always),
            title: None,
        })
    );
}

#[test]
fn lightweight_operation_errors_stay_above_the_composer() {
    for (width, height) in [(52, 18), (42, 12), (20, 6)] {
        for open in [
            OverlayOpen::Copy {
                items: vec!["reply".into()],
            },
            OverlayOpen::Rename {
                initial: "title".into(),
            },
            OverlayOpen::Fork {
                kind: crate::ui::WorktreeChoiceKind::Fork,
                title: None,
                dirty: false,
            },
        ] {
            let mut v = TuiView::headless_for_test(width, height);
            v.overlay(OverlayCommand::Open(open));
            v.toast(
                "operation failed",
                Duration::from_secs(6),
                ToastKind::Danger,
            );
            v.draw().unwrap();
            let row = find_row(&v, "operation failed").expect("error stays visible");
            assert!(row < v.geometry.input_area.y, "{}", v.test_backend());
            assert!(v.geometry.card_layout.as_ref().unwrap().outer.bottom() <= row);
        }
    }
}

#[test]
fn model_and_effort_cards_keep_visible_selection_and_mouse_hits_after_resize() {
    for (kind, open, steps, command) in [
        (
            OverlayKind::Model,
            OverlayOpen::Model {
                current: "model-0".into(),
                small: None,
                entries: (0..16)
                    .map(|i| model_picker_entry(&format!("model-{i}"), "Test model"))
                    .collect(),
            },
            11,
            InputEvent::PickModel("default/model-11".into()),
        ),
        (
            OverlayKind::Effort,
            OverlayOpen::Effort {
                current: "medium".into(),
                levels: ["off", "minimal", "low", "medium", "high", "xhigh", "auto"]
                    .map(str::to_string)
                    .to_vec(),
            },
            3,
            InputEvent::Line("/effort auto".into()),
        ),
    ] {
        let mut v = TuiView::headless_for_test(118, 34);
        v.overlay(OverlayCommand::Open(open));
        for _ in 0..steps {
            v.handle_crossterm(key_code(KeyCode::Down));
        }
        for (width, height) in [(118, 34), (52, 18), (42, 12), (80, 24)] {
            v.test_backend_mut().resize(width, height);
            v.handle_crossterm(Event::Resize(width, height));
            v.draw().unwrap();
            let hit = match kind {
                OverlayKind::Model => {
                    let selected = v.overlays.model.as_ref().unwrap().selected;
                    let rect = v
                        .geometry
                        .modal_row_hits
                        .iter()
                        .find(|(idx, _, _)| *idx == selected)
                        .unwrap()
                        .1;
                    assert!(v
                        .overlays
                        .modal_chrome
                        .popup_area
                        .unwrap()
                        .contains(Position::new(rect.x, rect.y)));
                    rect
                }
                _ => {
                    let layout = v.geometry.card_layout.as_ref().unwrap();
                    assert_eq!(layout.outer.bottom(), v.geometry.transcript_area.bottom());
                    let selected = v.overlays.effort.as_ref().unwrap().selected;
                    let hit = layout
                        .row_hits
                        .iter()
                        .find(|(idx, _)| *idx == selected)
                        .unwrap()
                        .1;
                    assert!(hit.y < v.geometry.input_area.y);
                    hit
                }
            };
            // Clicking chooses a row; Enter applies it. The hit must still
            // refer to the painted row before the next keyboard-driven draw.
            v.handle_crossterm(key_code(KeyCode::Up));
            assert!(v.handle_crossterm(mouse_down(hit.x + 1, hit.y)).is_none());
            assert!(v.handle_crossterm(mouse_up(hit.x + 1, hit.y)).is_none());
            assert_eq!(
                v.handle_crossterm(key_enter()).as_ref(),
                Some(&command),
                "{kind:?} mouse hit must follow the visible row at {width}x{height}"
            );
        }
    }
}

#[test]
fn ctrl_c_dismisses_information_overlays_before_cancelling_a_turn() {
    for (kind, open) in modal_cases() {
        if matches!(kind, OverlayKind::Delete | OverlayKind::Rewind) {
            // These dialogs have pending operations that the session runtime must cancel.
            continue;
        }
        let mut v = TuiView::headless_for_test(100, 24);
        seed_two_queued(&mut v);
        v.set_input("a draft");
        v.overlay(OverlayCommand::Open(open));
        assert!(v.overlay_open(kind));
        let interrupt = || key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(v.handle_crossterm(interrupt()).is_none(), "{kind:?}");
        assert!(!v.overlay_open(kind), "{kind:?}");
        assert_eq!(v.input_text(), "a draft");
        assert_eq!(v.queued.len(), 2);
        assert!(matches!(
            v.handle_crossterm(interrupt()),
            Some(InputEvent::CtrlC { .. })
        ));
    }
}

#[test]
fn skills_notice_keeps_selection_and_mouse_targets_at_six_and_normal_heights() {
    for (width, height) in [(40, 6), (100, 24)] {
        assert_skills_notice_preserves_layout(width, height);
    }
}

fn assert_skills_notice_preserves_layout(width: u16, height: u16) {
    let mut v = TuiView::headless_for_test(width, height);
    v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
        items: vec![overlay_item(
            overlay_skill(true, true),
            SkillModalGroup::Project,
        )],
    }));
    v.draw().unwrap();
    let popup = v.overlays.modal_chrome.popup_area.unwrap();
    let selected = v.overlays.modal_list.selected;
    let hits = v.geometry.modal_row_hits.clone();
    let hit = hits.iter().find(|(idx, _, _)| *idx == selected).unwrap().1;
    assert!(buffer_row_in(&v, popup, hit.y).contains("review"));
    if height == 24 {
        assert!(popup.y > 0 && popup.bottom() < height);
    }

    assert_eq!(
        v.handle_crossterm(key_mod(KeyCode::Char('r'), KeyModifiers::CONTROL)),
        Some(InputEvent::SkillsReload)
    );
    v.toast("reloading skills", Duration::from_secs(2), ToastKind::Info);
    v.draw().unwrap();
    assert!(!buffer_has(&v, "Resize"), "{}", v.test_backend());
    assert_eq!(v.overlays.modal_chrome.popup_area, Some(popup));
    assert!(buffer_row_in(&v, popup, popup.bottom() - 1).contains("reloading skills"));
    assert!(buffer_row_in(&v, popup, hit.y).contains("review"));
    assert_eq!(v.overlays.modal_list.selected, selected);
    assert_eq!(v.geometry.modal_row_hits, hits);
    v.handle_crossterm(key_code(KeyCode::Up));
    assert_ne!(v.overlays.modal_list.selected, selected);
    v.handle_crossterm(mouse_down(hit.x, hit.y));
    v.handle_crossterm(mouse_up(hit.x, hit.y));
    assert_eq!(v.overlays.modal_list.selected, selected);
    assert!(matches!(
        v.handle_crossterm(key(' ')),
        Some(InputEvent::SkillsToggle { name }) if name == "review"
    ));
}

#[test]
fn modal_navigation_resume_clicks_keep_the_current_preview_page() {
    let mut v = paged_resume_preview();
    let offset = v.overlays.modal_list.detail_scroll;
    let popup = v.overlays.modal_chrome.popup_area.unwrap();
    let [sessions, headless] = v.overlays.modal_chrome.resume_tab_rects.unwrap();
    let y = find_row_in(&v, popup, "Paragraph").expect("visible preview body");
    let x = popup_col_of(&v, y, "Paragraph");
    let paragraph = buffer_row_in(&v, popup, y);
    for (col, row) in [(x, y), (popup.x + 1, y), (sessions.x, sessions.y)] {
        v.handle_crossterm(mouse_down(col, row));
        v.handle_crossterm(mouse_up(col, row));
        v.draw().unwrap();
        assert_eq!(v.overlays.modal_list.detail_scroll, offset);
        assert_eq!(buffer_row_in(&v, popup, y), paragraph);
    }
    let search = v.overlays.modal_chrome.search_bar_rect.unwrap();
    v.handle_crossterm(mouse_down(search.x, search.y));
    v.handle_crossterm(mouse_up(search.x, search.y));
    v.draw().unwrap();
    assert!(v.overlays.modal_list.search_active);
    assert!(!popup_has(&v, "Paragraph"));
    v.handle_crossterm(key_code(KeyCode::Esc));
    v.draw().unwrap();
    assert_eq!(buffer_row_in(&v, popup, y), paragraph);
    v.handle_crossterm(mouse_down(headless.x, headless.y));
    v.handle_crossterm(mouse_up(headless.x, headless.y));
    assert_eq!(
        v.overlays.resume.as_ref().unwrap().page,
        crate::ui::ResumePage::Headless
    );
    assert_eq!(v.overlays.modal_list.detail_scroll, 0);
}

fn paged_resume_preview() -> TuiView {
    paged_resume_preview_for(resume_entries().to_vec())
}

fn paged_resume_preview_for(entries: Vec<SessionPickerEntry>) -> TuiView {
    let mut v = TuiView::headless_for_test(90, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
        generation: 1,
        scanning: false,
        entries,
    }));
    let Some(InputEvent::LoadResumePreview(request)) = v.handle_crossterm(key_code(KeyCode::Right))
    else {
        panic!("expanding the session should request its transcript");
    };
    let lines = (0..48)
        .map(|i| chat::TranscriptPreviewLine {
            speaker: chat::TranscriptSpeaker::User,
            text: format!("Paragraph {i:02}"),
        })
        .collect();
    v.overlay(OverlayCommand::Refresh(OverlayRefresh::Resume(
        crate::ui::ResumeOverlayUpdate::Preview {
            request,
            result: Ok(lines),
        },
    )));
    v.draw().unwrap();
    v.handle_crossterm(key_code(KeyCode::PageDown));
    v.draw().unwrap();
    assert!(v.overlays.modal_list.detail_scroll > 0);
    v
}

#[test]
fn modal_navigation_resume_cancel_delete_preserves_the_last_preview_page() {
    for entries in [vec![resume_entries()[0].clone()], resume_entries().to_vec()] {
        assert_resume_cancel_preserves_last_page(paged_resume_preview_for(entries));
    }
}

fn assert_resume_cancel_preserves_last_page(mut v: TuiView) {
    v.test_backend_mut().resize(40, 20);
    v.handle_crossterm(Event::Resize(40, 20));
    v.draw().unwrap();
    for _ in 0..12 {
        if popup_has(&v, "Paragraph 47") {
            break;
        }
        v.handle_crossterm(key_code(KeyCode::PageDown));
        v.draw().unwrap();
    }
    assert!(popup_has(&v, "Paragraph 47"), "{}", v.test_backend());
    let offset = v.overlays.modal_list.detail_scroll;
    let popup = v.overlays.modal_chrome.popup_area.unwrap();
    let y = find_row_in(&v, popup, "Paragraph").expect("visible preview body");
    for cancel in [
        key_code(KeyCode::Esc),
        key('n'),
        mouse_scroll(MouseEventKind::ScrollDown, popup.x + 4, y),
        key_code(KeyCode::PageDown),
    ] {
        assert!(v.handle_crossterm(key_code(KeyCode::Delete)).is_none());
        v.draw().unwrap();
        assert!(v.overlays.resume.as_ref().unwrap().pending_delete);
        assert_eq!(v.overlays.modal_list.detail_scroll, offset);

        assert!(v.handle_crossterm(cancel).is_none());
        v.draw().unwrap();
        assert!(!v.overlays.resume.as_ref().unwrap().pending_delete);
        assert_eq!(v.overlays.modal_list.detail_scroll, offset);
        assert!(popup_has(&v, "Paragraph 47"), "{}", v.test_backend());
    }
    v.handle_crossterm(key_code(KeyCode::Delete));
    v.draw().unwrap();
    v.handle_crossterm(mouse_scroll(MouseEventKind::ScrollUp, popup.x + 4, y));
    v.draw().unwrap();
    assert!(!v.overlays.resume.as_ref().unwrap().pending_delete);
    assert_eq!(v.overlays.modal_list.detail_scroll, offset - 3);
}

#[test]
fn modal_navigation_resume_resize_blocks_page_keys_and_wheel_until_visible() {
    let mut v = paged_resume_preview();
    v.test_backend_mut().resize(40, 20);
    v.handle_crossterm(Event::Resize(40, 20));
    v.draw().unwrap();
    let popup = v.overlays.modal_chrome.popup_area.unwrap();
    let y = find_row_in(&v, popup, "Paragraph").expect("visible preview body");
    let paragraph = buffer_row_in(&v, popup, y);
    let offset = v.overlays.modal_list.detail_scroll;
    let selected = v.overlays.modal_list.selected;
    for (width, height) in [(19, 10), (40, 5)] {
        v.test_backend_mut().resize(width, height);
        v.handle_crossterm(Event::Resize(width, height));
        v.draw().unwrap();
        assert!(buffer_has(&v, "Resize"), "{}", v.test_backend());
        for event in [
            mouse_scroll(MouseEventKind::ScrollDown, 5, 2),
            mouse_scroll(MouseEventKind::ScrollUp, 5, 2),
            key_code(KeyCode::PageDown),
            key_code(KeyCode::PageUp),
            Event::Paste("Beta".into()),
        ] {
            assert!(v.handle_crossterm(event).is_none());
            v.draw().unwrap();
            assert!(v.overlays.modal_list.query.is_empty());
            assert!(!v.overlays.modal_list.search_active);
            assert_eq!(v.overlays.modal_list.selected, selected);
            assert_eq!(v.overlays.modal_list.detail_scroll, offset);
        }

        v.test_backend_mut().resize(40, 20);
        v.handle_crossterm(Event::Resize(40, 20));
        v.draw().unwrap();
        assert_eq!(buffer_row_in(&v, popup, y), paragraph);
    }
    v.handle_crossterm(key_code(KeyCode::PageDown));
    v.draw().unwrap();
    assert!(v.overlays.modal_list.detail_scroll > offset);
    v.handle_crossterm(Event::Paste("Beta".into()));
    assert_eq!(v.overlays.modal_list.query, "Beta");
    assert!(v.overlays.modal_list.search_active);
}

#[test]
fn modal_resize_allows_paste_into_the_editor_interrupted_by_approval() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Help {
        session_id: "resize".into(),
    }));
    type_chars(&mut v, "/re");
    v.draw().unwrap();
    v.set_permission_ask(Some(("bash", "echo hi")));
    v.test_backend_mut().resize(19, 10);
    v.handle_crossterm(Event::Resize(19, 10));
    v.draw().unwrap();
    assert_eq!(v.handle_crossterm(Event::Paste("sum".into())), None);
    assert_eq!(v.handle_crossterm(key('e')), None);
    assert_eq!(v.overlays.modal_list.query, "resume");
    assert!(v.permission.is_some());
}

#[test]
fn modal_navigation_resume_repeated_expand_keeps_position_until_collapse_or_move() {
    let mut v = paged_resume_preview();
    let offset = v.overlays.modal_list.detail_scroll;
    assert_eq!(v.handle_crossterm(key_code(KeyCode::Right)), None);
    v.draw().unwrap();
    assert_eq!(v.overlays.modal_list.detail_scroll, offset);
    v.handle_crossterm(key_code(KeyCode::Left));
    assert_eq!(v.overlays.modal_list.detail_scroll, 0);
    v.handle_crossterm(key_code(KeyCode::Right));
    v.handle_crossterm(key_code(KeyCode::PageDown));
    assert!(v.overlays.modal_list.detail_scroll > 0);
    v.handle_crossterm(key_code(KeyCode::Down));
    assert_eq!(v.overlays.modal_list.selected, 1);
    assert_eq!(v.overlays.modal_list.detail_scroll, 0);
}

#[test]
fn modal_open_and_close_preserve_scrollback_layout() {
    for (width, height) in [(80, 24), (60, 24), (40, 24), (80, 12), (20, 6)] {
        for (panels, multiline, scrolled, toast) in [
            (false, false, false, false),
            (false, false, true, false),
            (true, false, false, false),
            (true, true, false, false),
            (false, true, false, false),
            (true, true, true, true),
            (false, false, false, true),
        ] {
            for (kind, open) in modal_cases() {
                let mut v = TuiView::headless_for_test(width, height);
                populate(&mut v, panels, multiline, scrolled, toast);
                let before = viewport(&v);
                v.overlay(OverlayCommand::Open(open));
                v.draw().unwrap();
                assert_eq!(viewport(&v), before, "opening {kind:?} at {width}x{height}, panels={panels} multiline={multiline} scrolled={scrolled} toast={toast}");
                assert!(
                    v.geometry.card_layout.is_some()
                        || v.overlays.modal_chrome.popup_area.is_some(),
                    "missing {kind:?}"
                );
                v.overlay(OverlayCommand::Close(kind));
                v.draw().unwrap();
                assert_eq!(viewport(&v), before, "closing {kind:?} at {width}x{height}");
            }
        }
    }
}

#[test]
fn completions_preserve_scrollback_layout_while_open_filtering_and_closing() {
    for (width, height) in [(80, 24), (60, 24), (40, 24), (80, 12), (20, 6)] {
        for panels in [false, true] {
            for scrolled in [false, true] {
                for prefix in ['/', '@'] {
                    let mut v = TuiView::headless_for_test(width, height);
                    populate(&mut v, panels, false, scrolled, false);
                    v.stub_mention_listing(
                        (0..12).map(|i| format!("src/file-{i}.rs")).collect(),
                        false,
                    );
                    let before = viewport(&v);
                    for event in [
                        key(prefix),
                        key(if prefix == '/' { 'h' } else { 's' }),
                        key_code(KeyCode::Esc),
                    ] {
                        v.handle_crossterm(event);
                        v.draw().unwrap();
                        assert_eq!(viewport(&v), before, "completion {prefix} at {width}x{height}, panels={panels} scrolled={scrolled}");
                    }
                    assert!(v.geometry.card_layout.is_none());
                }
            }
        }
    }
}

#[test]
fn files_popup_click_and_drag_do_not_select_covered_history() {
    let mut v = TuiView::headless_for_test(80, 24);
    populate(&mut v, false, false, false, false);
    v.stub_mention_listing(vec!["src/a.rs".into(), "src/b.rs".into()], false);
    type_chars(&mut v, "@src");
    v.draw().unwrap();
    let body = v.geometry.card_layout.as_ref().unwrap().body;
    let before = viewport(&v);
    v.handle_crossterm(mouse_down(body.x + 1, body.y + 1));
    assert!(
        v.text_selection.is_none(),
        "popup press selected the transcript underneath"
    );
    v.handle_crossterm(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Drag(MouseButton::Left),
        column: body.x + 6,
        row: body.y + 1,
        modifiers: KeyModifiers::NONE,
    }));
    v.handle_crossterm(mouse_up(body.x + 6, body.y + 1));
    assert!(v.text_selection.is_none());
    v.draw().unwrap();
    assert_eq!(viewport(&v), before);
}

#[test]
fn modal_over_focused_queue_preserves_scrollback_layout() {
    for (width, height) in [(80, 24), (60, 24), (40, 12), (80, 12)] {
        for (kind, open) in modal_cases() {
            let mut v = TuiView::headless_for_test(width, height);
            populate(&mut v, true, true, false, false);
            focus_queue(&mut v);
            v.draw().unwrap();
            let before = viewport(&v);
            v.overlay(OverlayCommand::Open(open));
            v.draw().unwrap();
            assert_eq!(
                viewport(&v),
                before,
                "opening {kind:?} over focused queue at {width}x{height}"
            );
            v.overlay(OverlayCommand::Close(kind));
            v.draw().unwrap();
            assert_eq!(
                viewport(&v),
                before,
                "closing {kind:?} over focused queue at {width}x{height}"
            );
        }
    }
}

#[test]
fn display_modals_stay_in_left_column_and_leave_rail_unchanged() {
    for (width, height) in [(78, 24), (80, 24), (100, 30), (120, 18), (60, 24)] {
        for (kind, open) in modal_cases() {
            let mut v = TuiView::headless_for_test(width, height);
            populate(&mut v, true, false, false, false);
            let rail = v.geometry.rail_area;
            let before = v.test_backend().buffer().clone();
            v.overlay(OverlayCommand::Open(open));
            v.draw().unwrap();
            let popup = v
                .geometry
                .card_layout
                .as_ref()
                .map(|l| l.outer)
                .or(v.overlays.modal_chrome.popup_area)
                .expect("modal rectangle");
            let right = if rail.width > 0 { rail.x } else { width };
            assert!(
                popup.right() <= right,
                "{kind:?} crosses column at {width}x{height}: popup={popup:?} rail={rail:?}"
            );
            for y in rail.y..rail.bottom() {
                for x in rail.x..rail.right() {
                    assert_eq!(
                        v.test_backend().buffer()[(x, y)],
                        before[(x, y)],
                        "{kind:?} covered rail cell ({x}, {y})"
                    );
                }
            }
        }
    }
}

#[test]
fn display_compact_help_modal_keeps_its_notification_inside_the_popup() {
    for (width, height) in [(20, 6), (80, 6), (80, 12)] {
        let mut v = TuiView::headless_for_test(width, height);
        v.overlay(OverlayCommand::Open(OverlayOpen::Help {
            session_id: "toast".into(),
        }));
        v.toast("modal notice", Duration::from_secs(60), ToastKind::Info);
        v.draw().unwrap();
        let popup = v.overlays.modal_chrome.popup_area.expect("help popup");
        assert!(
            buffer_row(&v, popup.bottom() - 1).contains("modal notice"),
            "modal notification missing at {width}x{height}\n{}",
            v.test_backend()
        );
    }
}

#[test]
fn question_input_requires_paint_of_this_prompt_and_question() {
    let mut v = TuiView::headless_for_test(90, 28);
    let question = |title: &str| tools::interaction::QuestionItem {
        header: title.into(),
        question: title.into(),
        multi_select: false,
        options: ["Alpha", "Beta"]
            .map(|label| tools::interaction::QuestionOption {
                label: label.into(),
                description: "Description".into(),
            })
            .to_vec(),
    };
    let before = Instant::now();
    let mut card = crate::ui::QuestionCardSnapshot {
        prompt_id: uuid::Uuid::now_v7(),
        questions: vec![question("First"), question("Second")],
    };
    v.set_question_card(Some(&card));
    let digit = || key_code(KeyCode::Char('1'));
    v.handle_crossterm(digit());
    assert_eq!(v.question.as_ref().unwrap().active_question, 0);
    v.draw().unwrap();
    v.handle_crossterm_at(key_enter(), before);
    assert_eq!(v.question.as_ref().unwrap().active_question, 0);
    let first_painted = Instant::now();
    assert!(v.handle_crossterm(digit()).is_none());
    assert_eq!(v.question.as_ref().unwrap().active_question, 1);
    assert!(v.handle_crossterm(digit()).is_none());
    v.draw().unwrap();
    assert!(v.handle_crossterm_at(digit(), first_painted).is_none());
    let Event::Key(mut held) = digit() else {
        unreachable!()
    };
    held.kind = KeyEventKind::Repeat;
    assert!(v.handle_crossterm(Event::Key(held)).is_none());
    assert!(
        v.handle_crossterm(digit()).is_none(),
        "legacy held press after paint"
    );
    held.kind = KeyEventKind::Release;
    assert!(v.handle_crossterm(Event::Key(held)).is_none());
    assert!(matches!(v.handle_crossterm(digit()),
        Some(InputEvent::QuestionAction { prompt_id, action: crate::ui::QuestionAction::Submit(_) }) if prompt_id == card.prompt_id));
    let old_prompt = Instant::now();
    card.prompt_id = uuid::Uuid::now_v7();
    card.questions.truncate(1);
    v.set_question_card(Some(&card));
    v.draw().unwrap();
    assert!(v.handle_crossterm_at(key_enter(), old_prompt).is_none());
    assert!(matches!(
        v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Some(InputEvent::CtrlC { .. })
    ));
}

#[test]
fn question_card_renders_and_handles_selection_and_other_input() {
    use tools::interaction::{QuestionAnswer, QuestionItem, QuestionOption};

    let mut v = TuiView::headless_for_test(90, 28);
    let pid = uuid::Uuid::now_v7();
    v.set_question_card(Some(&crate::ui::QuestionCardSnapshot {
        prompt_id: pid,
        questions: vec![QuestionItem {
            question: "Which storage backend should we target?".into(),
            header: "Storage".into(),
            options: vec![
                QuestionOption {
                    label: "Postgres".into(),
                    description: "Managed relational database".into(),
                },
                QuestionOption {
                    label: "SQLite".into(),
                    description: "Embedded local file store".into(),
                },
            ],
            multi_select: true,
        }],
    }));
    v.draw().unwrap();
    assert!(buffer_has(&v, "Question"), "{}", v.test_backend());
    assert!(buffer_has(&v, "Storage"), "{}", v.test_backend());
    assert!(buffer_has(&v, "Postgres"), "{}", v.test_backend());
    assert!(
        buffer_has(&v, "Managed relational database"),
        "{}",
        v.test_backend()
    );
    assert!(buffer_has(&v, "Other"), "{}", v.test_backend());
    assert!(v.modal_overlay_open());

    // Toggle first option via digit, enter Other via digit 3, type text, submit on Enter.
    assert!(v.handle_crossterm(key_code(KeyCode::Char('1'))).is_none());
    assert!(v.handle_crossterm(key_code(KeyCode::Char('3'))).is_none());
    assert!(v.question.as_ref().unwrap().is_editing_other());
    // Paste into Other editor while open must stay out of composer.
    assert!(v.handle_crossterm(Event::Paste("DuckDB".into())).is_none());
    assert!(v.input_is_empty());
    let submitted = v.handle_crossterm(key_enter());
    assert_eq!(
        submitted,
        Some(InputEvent::QuestionAction {
            prompt_id: pid,
            action: crate::ui::QuestionAction::Submit(vec![QuestionAnswer {
                selected: vec!["Postgres".into()],
                other: Some("DuckDB".into()),
            }]),
        })
    );
    v.set_question_card(None);
    assert!(!v.modal_overlay_open());
}

#[test]
fn long_question_in_short_terminal_keeps_options_visible_and_esc_unblocked_when_tiny() {
    use tools::interaction::{QuestionAnswer, QuestionItem, QuestionOption};

    let pid = uuid::Uuid::now_v7();
    let long_q = "Long prompt segment ".repeat(20);
    let snapshot = crate::ui::QuestionCardSnapshot {
        prompt_id: pid,
        questions: vec![QuestionItem {
            question: long_q,
            header: "Scope".into(),
            options: vec![
                QuestionOption {
                    label: "Fast".into(),
                    description: "Quick path".into(),
                },
                QuestionOption {
                    label: "Full".into(),
                    description: "Complete path".into(),
                },
            ],
            multi_select: false,
        }],
    };

    let mut v = TuiView::headless_for_test(40, 12);
    v.set_question_card(Some(&snapshot));
    v.draw().unwrap();
    assert!(buffer_has(&v, "Fast"), "{}", v.test_backend());
    assert_eq!(
        v.handle_crossterm(key_code(KeyCode::Char('1'))),
        Some(InputEvent::QuestionAction {
            prompt_id: pid,
            action: crate::ui::QuestionAction::Submit(vec![QuestionAnswer {
                selected: vec!["Fast".into()],
                other: None,
            }]),
        })
    );

    // Esc before the card is painted (or from before it was presented) must not cancel an unseen card.
    let mut unseen = TuiView::headless_for_test(60, 20);
    let captured_before_draw = Instant::now();
    unseen.set_question_card(Some(&snapshot));
    assert!(unseen
        .handle_crossterm_at(key_code(KeyCode::Esc), captured_before_draw)
        .is_none());
    unseen.draw().unwrap();
    assert!(unseen
        .handle_crossterm_at(key_code(KeyCode::Esc), captured_before_draw)
        .is_none());
    assert_eq!(
        unseen.handle_crossterm(key_code(KeyCode::Esc)),
        Some(InputEvent::QuestionAction {
            prompt_id: pid,
            action: crate::ui::QuestionAction::Cancel,
        })
    );

    // Tiny terminal where the card cannot render must still let Esc cancel after draw().
    let mut tiny = TuiView::headless_for_test(18, 5);
    tiny.set_question_card(Some(&snapshot));
    tiny.draw().unwrap();
    assert_eq!(
        tiny.handle_crossterm(key_code(KeyCode::Esc)),
        Some(InputEvent::QuestionAction {
            prompt_id: pid,
            action: crate::ui::QuestionAction::Cancel,
        })
    );
}
