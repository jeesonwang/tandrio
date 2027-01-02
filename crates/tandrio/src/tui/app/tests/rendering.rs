use super::*;

#[tokio::test]
async fn background_failure_keeps_streaming_code_and_tables_in_one_reply() {
    let task_id = format!("b-{}", uuid::Uuid::new_v4());
    for (before, after) in [
        ("```rust\nlet joined", "value = 1;\n```"),
        ("| Name | Count |\n| --- | --- |\n| joined", "value | 1 |"),
    ] {
        let mut rt = crate::session_ui_tests::test_runtime();
        let mut v = TuiView::headless_for_test(80, 24);
        v.begin_turn();
        v.apply_event(&SessionEvent::TextDelta {
            text: before.into(),
        });
        v.draw().unwrap();
        let original = v.transcript.entries()[0].id();
        let failure = SessionEvent::TaskCompleted {
            session_id: "dummy".into(),
            task_id: task_id.clone(),
            tool_call_id: None,
            label: "build target".into(),
            duration_ms: 120,
            termination: tools::TerminationReason::Exited(7),
            output_drain_incomplete: false,
            cleanup_unconfirmed: false,
            log_availability: tools::LogAvailability::Available,
            summary: String::new(),
            correlation: None,
        };
        v.apply_event(&failure);
        rt.apply_task_lifecycle_event(&failure, &mut v).await;
        v.draw().unwrap();
        assert!(matches!(
            v.transcript.entries().last(),
            Some(TranscriptEntry::Assistant { id, live: true, .. }) if *id == original
        ));
        for width in [20, 24, 40, 80] {
            v.test_backend_mut().resize(width, 24);
            v.handle_crossterm(Event::Resize(width, 24));
            v.draw().unwrap();
            assert!(buffer_has(&v, "exit 7"), "{}", v.test_backend());
            if width >= 40 {
                assert!(buffer_has(&v, "failed (exit 7)"), "{}", v.test_backend());
                assert!(buffer_has(&v, "build target"), "{}", v.test_backend());
            }
        }
        assert!(v.toast.as_ref().is_some_and(|toast| {
            toast.kind == ToastKind::Danger && toast.text.contains("build")
        }));

        v.apply_event(&SessionEvent::TextDelta { text: after.into() });
        v.draw().unwrap();
        let reply = format!("{before}{after}");
        assert!(matches!(
            v.transcript.entries(),
            [TranscriptEntry::Assistant { id, text, live: true, .. }]
                if *id == original && text == &reply
        ));
        assert!(buffer_has(&v, "joinedvalue"), "{}", v.test_backend());

        v.apply_event(&SessionEvent::TurnEnded {
            report: None,
            prompt_id: "turn".into(),
            outcome: shell::TurnOutcome::Completed { final_text: reply },
        });
        v.draw().unwrap();
        assert!(buffer_has(&v, "joinedvalue"), "{}", v.test_backend());
        assert!(v.notifications.iter().any(|(text, kind)| {
            *kind == ToastKind::Danger && text.contains(&task_id) && text.contains("exit 7")
        }));
    }
}

#[test]
fn task_failure_keeps_the_full_exit_code_before_offering_status() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.apply_event(&SessionEvent::TextDelta {
        text: "Working".into(),
    });
    let summary = format!("failed (exit 127) · build {}", "target".repeat(12));
    v.background_task_error(&summary, &summary, Some(127), None);
    for width in [20, 24, 40, 80] {
        v.test_backend_mut().resize(width, 24);
        v.handle_crossterm(Event::Resize(width, 24));
        v.draw().unwrap();
        let row = find_row(&v, "exit 127").expect("exit code must fit in full");
        assert_eq!(row, v.geometry.transcript_area.bottom());
        // The hint moves to the last visible line and is unnecessary when
        // the full summary fits. Narrow views must still show the exit code.
        assert_eq!(
            find_row(&v, "/status"),
            (width < 40).then_some(row + 2),
            "{}",
            v.test_backend()
        );
    }
    assert_eq!(v.notifications.back().unwrap().0, summary);
}

#[test]
fn failed_todo_write_shows_the_reason_and_keeps_the_last_snapshot() {
    for has_snapshot in [false, true] {
        let mut v = TuiView::headless_for_test(110, 54);
        if has_snapshot {
            v.apply_event(&SessionEvent::TodosUpdated {
                items: vec![tools::TodoItem {
                    id: "a".into(),
                    content: "Review changes".into(),
                    status: tools::TodoStatus::InProgress,
                }],
                prompt_text: String::new(),
                generation: 1,
            });
            finish_view_tool(&mut v, "first", "todo_write", "todos");
            assert!(v.transcript.entries().is_empty());
        }
        let snapshot = v.todos.clone();
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: "bad".into(),
            name: "todo_write".into(),
            summary: "todos".into(),
            display: None,
        });
        v.apply_event(&SessionEvent::ToolFinished {
            call_id: "bad".into(),
            name: "todo_write".into(),
            ok: false,
            outcome: InvocationOutcome::Failed,
            summary: "todos".into(),
            preview: r#"Duplicate todo ID in request: "b". Each todo item must have a unique ID."#
                .into(),
            preview_truncated: false,
            display: None,
        });
        v.draw().unwrap();
        assert_eq!(v.todos, snapshot);
        assert!(matches!(
            v.transcript.entries(),
            [TranscriptEntry::System { kind: SystemKind::Error, text, .. }]
                if text.contains("not updated") && text.contains("Duplicate todo ID")
        ));
        assert!(buffer_has(&v, "not updated"), "{}", v.test_backend());
        assert!(buffer_has(&v, "Duplicate todo ID"), "{}", v.test_backend());
    }
}

#[test]
fn modal_toasts_stay_inside_the_popup_without_menu_hits() {
    for open in [
        OverlayOpen::Help {
            session_id: "test".into(),
        },
        OverlayOpen::Model {
            current: "model-0".into(),
            small: None,
            entries: vec![model_picker_entry("model-0", "Test model")],
        },
        OverlayOpen::Settings {
            snapshot: sample_snapshot(),
        },
        OverlayOpen::Resume {
            generation: 1,
            scanning: false,
            entries: vec![picker_entry("/tmp/missing.jsonl", "session", "detail")],
        },
        OverlayOpen::Skills { items: Vec::new() },
        OverlayOpen::Mcps {
            servers: Vec::new(),
        },
        OverlayOpen::Tasks { tasks: Vec::new() },
    ] {
        let mut v = TuiView::headless_for_test(80, 24);
        v.apply_event(&SessionEvent::TodosUpdated {
            items: (0..5)
                .map(|i| tools::TodoItem {
                    id: i.to_string(),
                    content: format!("task-{i}"),
                    status: tools::TodoStatus::Pending,
                })
                .collect(),
            prompt_text: String::new(),
            generation: 1,
        });
        v.overlay(OverlayCommand::Open(open));
        v.toast(
            "visible-notification\nhidden recovery step\nhidden detail",
            Duration::from_secs(3),
            ToastKind::Danger,
        );
        v.draw().unwrap();
        let row = find_row(&v, "visible-notification").expect("toast remains visible");
        let popup = v.overlays.modal_chrome.popup_area.expect("modal");
        assert!(buffer_row(&v, row).contains("/status"));
        assert!(!buffer_has(&v, "hidden recovery step"));
        assert!(v.notifications.back().unwrap().0.ends_with("hidden detail"));
        assert!(
            row == popup.bottom() - 1,
            "toast must use the popup border without covering its body\n{}",
            v.test_backend()
        );
        assert!(v
            .geometry
            .modal_row_hits
            .iter()
            .all(|(_, hit, _)| row < hit.y || row >= hit.bottom()));
    }
}

#[test]
fn operation_cards_keep_expected_placement_and_mouse_targets_aligned() {
    for open in [
        OverlayOpen::Effort {
            current: "medium".into(),
            levels: vec!["low".into(), "medium".into(), "high".into()],
        },
        OverlayOpen::Permissions {
            trust: shell::WorkspaceTrust::Trusted,
            configured: shell::PermissionMode::Auto,
        },
        OverlayOpen::Copy {
            items: vec!["first-assistant-text".into(), "last-assistant-text".into()],
        },
        OverlayOpen::Rename {
            initial: "session-title".into(),
        },
        OverlayOpen::Fork {
            kind: crate::ui::WorktreeChoiceKind::Fork,
            title: None,
            dirty: false,
        },
    ] {
        let mut v = TuiView::headless_for_test(80, 24);
        v.apply_event(&SessionEvent::TodosUpdated {
            items: (0..5)
                .map(|i| tools::TodoItem {
                    id: i.to_string(),
                    content: format!("task-{i}"),
                    status: tools::TodoStatus::Pending,
                })
                .collect(),
            prompt_text: String::new(),
            generation: 1,
        });
        v.overlay(OverlayCommand::Open(open.clone()));
        v.draw().unwrap();
        let layout = v.geometry.card_layout.as_ref().expect("operation window");
        assert_eq!(layout.outer.bottom(), v.geometry.transcript_area.bottom());
        assert_eq!(layout.outer.x, v.geometry.input_area.x);
        assert_eq!(layout.outer.width, v.geometry.input_area.width);
        assert!(layout.outer.right() <= v.geometry.rail_area.x);
        assert!(layout
            .row_hits
            .iter()
            .all(|(_, hit)| layout.outer.contains(Position::new(hit.x, hit.y))));
        match open {
            OverlayOpen::Rename { .. } => {
                assert_eq!(layout.row_hits.len(), 1);
                let (idx, hit) = layout.row_hits[0];
                assert_eq!(idx, 0);
                v.handle_crossterm(mouse_down(hit.x, hit.y));
                assert!(v.overlays.rename.is_some(), "rename overlay stays open");
            }
            OverlayOpen::Effort { .. } => {
                let (idx, hit) = layout
                    .row_hits
                    .last()
                    .cloned()
                    .expect("effort overlay must expose row_hits");
                v.handle_crossterm(mouse_down(hit.x, hit.y));
                let state = v
                    .overlays
                    .effort
                    .as_ref()
                    .expect("effort overlay stays open");
                assert_eq!(state.selected, idx);
            }
            OverlayOpen::Permissions { .. } => {
                let (idx, hit) = layout
                    .row_hits
                    .last()
                    .cloned()
                    .expect("permissions overlay must expose row_hits");
                v.handle_crossterm(mouse_down(hit.x, hit.y));
                let state = v
                    .overlays
                    .permissions
                    .as_ref()
                    .expect("permissions overlay stays open");
                assert_eq!(state.selected, idx);
            }
            OverlayOpen::Copy { .. } => {
                let (idx, hit) = layout
                    .row_hits
                    .last()
                    .cloned()
                    .expect("copy overlay must expose row_hits");
                v.handle_crossterm(mouse_down(hit.x, hit.y));
                let state = v.overlays.copy.as_ref().expect("copy overlay stays open");
                assert_eq!(state.selected, idx);
            }
            OverlayOpen::Fork { .. } => {
                assert_eq!(layout.row_hits.len(), 3);
                let (_, choice) = layout.row_hits[1];
                let (_, checkbox) = layout.row_hits[2];
                v.handle_crossterm(mouse_down(choice.x, choice.y));
                v.handle_crossterm(mouse_up(choice.x, choice.y));
                v.handle_crossterm(mouse_down(checkbox.x, checkbox.y));
                let state = v.overlays.fork.as_ref().unwrap();
                assert_eq!(state.selected, 1);
                assert!(state.remember);
            }
            other => panic!("unexpected overlay variant in loop: {other:?}"),
        }
        v.handle_crossterm(key_code(KeyCode::Esc));
        v.draw().unwrap();
        assert!(v.geometry.card_layout.is_none());
    }
}

#[test]
fn lightweight_card_wheel_does_not_scroll_background_todos() {
    let mut v = TuiView::headless_for_test(60, 24);
    v.apply_event(&SessionEvent::TodosUpdated {
        items: (0..10)
            .map(|i| tools::TodoItem {
                id: i.to_string(),
                content: format!("task-{i}"),
                status: tools::TodoStatus::Pending,
            })
            .collect(),
        prompt_text: String::new(),
        generation: 1,
    });
    v.overlay(OverlayCommand::Open(OverlayOpen::Copy {
        items: (0..10).map(|i| format!("assistant-reply-{i}")).collect(),
    }));
    v.draw().unwrap();
    let layout = v.geometry.card_layout.as_ref().unwrap();
    assert!(layout
        .body
        .intersection(v.geometry.todo_list_area)
        .is_empty());
    let position = Position::new(layout.body.x, layout.body.y);
    let todo_scroll = v.todo_scroll;
    let selected = v.overlays.copy.as_ref().unwrap().selected;
    v.handle_crossterm(mouse_scroll(
        MouseEventKind::ScrollDown,
        position.x,
        position.y,
    ));
    assert_eq!(
        v.todo_scroll, todo_scroll,
        "wheel must act on the foreground card"
    );
    assert_eq!(v.overlays.copy.as_ref().unwrap().selected, selected + 1);
}

#[test]
fn bash_bare_arguments_use_secondary_text_in_command_rows() {
    let command = "echo hello --label world 123 ./tmp && printf '%s' \"$HOME\"";
    for theme in [ThemePreference::Oscura, ThemePreference::Terminal] {
        let secondary = rgb(palette(theme).fg_secondary);
        for width in [80, 32] {
            let mut v = TuiView::headless_for_test(width, 24);
            v.set_theme(theme);
            let display = Some(tools::ToolDisplayData::Execute(tools::ExecuteDisplay {
                command: command.into(),
                task_id: None,
                terminal_id: None,
            }));
            v.apply_event(&SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "bash".into(),
                summary: "show argument colors".into(),
                display: display.clone(),
            });
            v.apply_event(&SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "bash".into(),
                ok: true,
                outcome: InvocationOutcome::Succeeded,
                summary: "show argument colors".into(),
                preview: String::new(),
                preview_truncated: false,
                display,
            });
            v.draw().expect("draw command");
            for argument in ["hello", "--label", "world", "123"] {
                let row = find_row(&v, argument).expect("argument row");
                assert_eq!(
                    fg_of_text(&v, row, argument),
                    secondary,
                    "{argument:?} should be secondary at {width} columns in {theme:?}\n{}",
                    v.test_backend()
                );
            }
            let path_row = find_row(&v, "./tmp").expect("path row");
            assert_eq!(fg_of_text(&v, path_row, "./tmp"), rgb(TOOL_PATH));
            assert_ne!(rgb(TOOL_PATH), secondary);
            for syntax in ["echo", "%s", "HOME"] {
                let row = find_row(&v, syntax).expect("syntax row");
                assert_ne!(
                    fg_of_text(&v, row, syntax),
                    secondary,
                    "{syntax:?} should retain syntax color\n{}",
                    v.test_backend()
                );
            }
        }
    }
}

#[test]
fn bash_shell_syntax_and_parameter_length_paths_keep_colors_in_command_rows() {
    let cases: &[(&str, &[(&str, Color)])] = &[
        (
            "for item in a b; do echo \"$item\"; done",
            &[
                ("in", Color::Rgb(0xBB, 0x9A, 0xF7)),
                ("echo", Color::Rgb(0x7A, 0xA2, 0xF7)),
            ],
        ),
        ("echo $((1 + 2))", &[("+", Color::Rgb(0x89, 0xDD, 0xFF))]),
        (
            "echo ${#HOME} && cat ./file.rs",
            &[("./file.rs", rgb(TOOL_PATH))],
        ),
        ("echo ${#items[@]} && ls /tmp", &[("/tmp", rgb(TOOL_PATH))]),
    ];
    for &(command, expected_colors) in cases {
        for theme in [ThemePreference::Oscura, ThemePreference::Terminal] {
            for width in [80, 32] {
                let mut v = TuiView::headless_for_test(width, 24);
                v.set_theme(theme);
                let display = Some(tools::ToolDisplayData::Execute(tools::ExecuteDisplay {
                    command: command.into(),
                    task_id: None,
                    terminal_id: None,
                }));
                v.apply_event(&SessionEvent::ToolStarted {
                    call_id: "c1".into(),
                    name: "bash".into(),
                    summary: "show syntax colors".into(),
                    display: display.clone(),
                });
                v.apply_event(&SessionEvent::ToolFinished {
                    call_id: "c1".into(),
                    name: "bash".into(),
                    ok: true,
                    outcome: InvocationOutcome::Succeeded,
                    summary: "show syntax colors".into(),
                    preview: String::new(),
                    preview_truncated: false,
                    display,
                });
                v.draw().expect("draw command");
                for &(text, expected) in expected_colors {
                    let row = find_row(&v, text).expect("syntax row");
                    assert_eq!(
                        fg_of_text(&v, row, text),
                        expected,
                        "{text:?} in {command:?} at {width} columns in {theme:?}\n{}",
                        v.test_backend()
                    );
                }
            }
        }
    }
}

#[test]
fn expanded_run_card_keeps_bright_title_and_dim_output() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "c1".into(),
        name: "bash".into(),
        summary: "echo body".into(),
        display: None,
    });
    v.apply_event(&SessionEvent::ToolFinished {
        call_id: "c1".into(),
        name: "bash".into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: "echo body".into(),
        preview: "unique-bash-body\n".into(),
        preview_truncated: false,
        display: None,
    });
    v.draw().expect("draw bash");
    let title_y = find_row(&v, "Run").expect("bash title");
    let body_y = find_row(&v, "unique-bash-body").expect("bash body");
    assert_eq!(
        fg_of_text(&v, title_y, "Run"),
        rgb(FG),
        "default-expanded Run title stays primary\n{}",
        v.test_backend()
    );
    assert_eq!(
        fg_of_text(&v, body_y, "unique-bash-body"),
        rgb(TOOL_OUTPUT),
        "command output is secondary, like Codex\n{}",
        v.test_backend()
    );
}

#[test]
fn open_status_closes_copy() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Copy {
        items: vec!["hello from assistant".into()],
    }));
    assert!(v.overlays.copy.is_some());
    v.overlay(OverlayCommand::Open(OverlayOpen::Status {
        lines: sample_status_lines(),
    }));
    assert!(v.overlays.detail_list.is_some());
    assert!(v.overlays.copy.is_none(), "opening status must close copy");
    v.overlay(OverlayCommand::Open(OverlayOpen::Copy {
        items: vec!["hello from assistant".into()],
    }));
    assert!(v.overlays.copy.is_some());
    assert!(
        v.overlays.detail_list.is_none(),
        "opening copy must close status"
    );
}

#[test]
fn open_model_closes_copy_and_status() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Copy {
        items: vec!["hello from assistant".into()],
    }));
    v.overlay(OverlayCommand::Open(OverlayOpen::Model {
        current: sample_model_overlay().current,
        small: None,
        entries: sample_model_overlay().entries,
    }));
    assert!(v.overlays.model.is_some());
    assert!(v.overlays.copy.is_none(), "opening model must close copy");
    assert!(
        v.overlays.detail_list.is_none(),
        "opening model must close status"
    );
    v.overlay(OverlayCommand::Open(OverlayOpen::Status {
        lines: sample_status_lines(),
    }));
    assert!(
        v.overlays.model.is_none(),
        "opening status must close model"
    );
    v.overlay(OverlayCommand::Open(OverlayOpen::Model {
        current: sample_model_overlay().current,
        small: None,
        entries: sample_model_overlay().entries,
    }));
    v.overlay(OverlayCommand::Open(OverlayOpen::Copy {
        items: vec!["hello from assistant".into()],
    }));
    assert!(v.overlays.copy.is_some());
    assert!(v.overlays.model.is_none(), "opening copy must close model");
}

#[test]
fn styled_spans_survive_wrapping() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.apply_event(&SessionEvent::TextDelta {
        text: format!("start **{}** end", "boldword ".repeat(16)),
    });
    v.tick(Instant::now());
    let buf = v.test_backend().buffer();
    let mut bold_rows = 0usize;
    for y in 0..buf.area().height {
        let mut row_has_bold = false;
        for x in 0..buf.area().width {
            let cell = &buf[(x, y)];
            let ch = cell.symbol();
            if ch != " " && cell.modifier.contains(Modifier::BOLD) && "boldword".contains(ch) {
                row_has_bold = true;
            }
        }
        if row_has_bold {
            bold_rows += 1;
        }
    }
    assert!(
        bold_rows >= 2,
        "bold style did not survive wrapping ({bold_rows} rows)\n{}",
        v.test_backend()
    );
}

#[test]
fn reasoning_and_response_use_distinct_status_colors() {
    let mut v = TuiView::headless_for_test(80, 12);
    let started = Instant::now();
    v.begin_turn();
    v.apply_event(&SessionEvent::ReasoningDelta {
        text: "considering".into(),
    });
    v.tick(started);
    let (thinking_y, thinking) = row_above_input(&v);
    assert!(thinking.contains("Thinking…"), "{thinking:?}");
    assert_eq!(
        v.test_backend().buffer()[(content_x(&v), thinking_y)].fg,
        Color::Rgb(0xC4, 0xB5, 0xFD),
        "thinking spinner should be purple"
    );

    v.apply_event(&SessionEvent::TextDelta { text: "Hi".into() });
    v.tick(started);
    let (responding_y, responding) = row_above_input(&v);
    assert!(responding.contains("Responding…"), "{responding:?}");
    assert_eq!(
        v.test_backend().buffer()[(content_x(&v), responding_y)].fg,
        Color::Rgb(0x79, 0xC0, 0xFF),
        "responding spinner should be blue"
    );
}

#[test]
fn writing_and_running_tools_have_specific_status_labels_and_colors() {
    let mut v = TuiView::headless_for_test(80, 12);
    let started = Instant::now();
    v.begin_turn();
    v.apply_event(&SessionEvent::ToolCallWriting {
        tool_index: 0,
        name: Some("edit_file".into()),
    });
    v.apply_event(&SessionEvent::ToolCallWriting {
        tool_index: 0,
        name: None,
    });
    v.tick(started);
    let (writing_y, writing) = row_above_input(&v);
    assert!(writing.contains("Writing edit…"), "{writing:?}");
    assert_eq!(
        v.test_backend().buffer()[(content_x(&v), writing_y)].fg,
        rgb(WRITING)
    );

    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "c1".into(),
        name: "bash".into(),
        summary: "Run tests.\n$ cargo test".into(),
        display: None,
    });
    v.tick(started);
    let (running_y, running) = row_above_input(&v);
    assert!(running.contains(" Run tests. "), "{running:?}");
    assert!(
        !running.contains("Running") && !running.contains("cargo test"),
        "{running:?}"
    );
    assert_eq!(
        v.test_backend().buffer()[(content_x(&v), running_y)].fg,
        rgb(OK)
    );
}

#[test]
fn concurrent_tools_keep_running_status_until_all_finish() {
    let mut v = TuiView::headless_for_test(80, 12);
    let now = Instant::now();
    v.begin_turn();
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "slow".into(),
        name: "bash".into(),
        summary: "slow command".into(),
        display: None,
    });
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "fast".into(),
        name: "read_file".into(),
        summary: "fast file".into(),
        display: None,
    });
    v.apply_event(&SessionEvent::ToolFinished {
        call_id: "fast".into(),
        name: "read_file".into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: "done".into(),
        preview: String::new(),
        preview_truncated: false,
        display: None,
    });

    let status = v
        .turn_status
        .line(now, 80, None)
        .expect("remaining tool status");
    let text = status
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect::<String>();
    assert!(text.contains(" slow command "), "{text:?}");

    v.apply_event(&SessionEvent::ToolFinished {
        call_id: "slow".into(),
        name: "bash".into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: "done".into(),
        preview: String::new(),
        preview_truncated: false,
        display: None,
    });
    let status = v.turn_status.line(now, 80, None).expect("waiting status");
    let text = status
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect::<String>();
    assert!(text.contains("Waiting for response…"), "{text:?}");
}

#[test]
fn status_spinner_animates_and_phase_timer_uses_compact_seconds() {
    let mut v = TuiView::headless_for_test(80, 12);
    let started = Instant::now();
    v.turn_status.set_activity(ActivityKind::Thinking, started);
    let first = v
        .turn_status
        .line(started, 80, None)
        .expect("thinking status");
    let first_text = first
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect::<String>();
    assert!(first_text.contains("Thinking…"), "{first_text:?}");
    assert!(first_text.contains("<1s"), "{first_text:?}");

    v.tick(started);
    let first_symbol = v.test_backend().buffer()[(content_x(&v), row_above_input(&v).0)]
        .symbol()
        .to_string();
    v.tick(started + STATUS_ANIMATION_INTERVAL);
    let second_symbol = v.test_backend().buffer()[(content_x(&v), row_above_input(&v).0)]
        .symbol()
        .to_string();
    assert_ne!(first_symbol, second_symbol, "Braille frame must advance");
    let later = v
        .turn_status
        .line(started + Duration::from_millis(2_740), 80, None)
        .expect("thinking status");
    let later_text = later
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect::<String>();
    assert!(later_text.contains("2s"), "{later_text:?}");
}

#[test]
fn cancelling_status_is_red() {
    let mut v = TuiView::headless_for_test(80, 12);
    let now = Instant::now();
    v.begin_turn();
    v.set_cancelling();
    v.tick(now);
    let (status_y, status) = row_above_input(&v);
    assert!(status.contains("Cancelling…"), "{status:?}");
    assert_eq!(
        v.test_backend().buffer()[(content_x(&v), status_y)].fg,
        rgb(FAILED)
    );
}

#[test]
fn ansi_dim_does_not_repaint_foreground_as_theme_gray() {
    let span = SpanStyle {
        role: SpanRole::Plain,
        fg: Some(TerminalColor::Indexed(1)),
        dim: true,
        ..SpanStyle::default()
    };
    let style = compose_style(LineStyle::ToolOutput, &span, None, false);
    assert_eq!(style.fg, Some(Color::Indexed(1)));
    assert_ne!(style.fg, Some(ratatui::style::Color::Rgb(0x6A, 0x6A, 0x6A)));
    assert!(style.add_modifier.contains(ratatui::style::Modifier::DIM));
}

#[test]
fn rgb_foreground_background_and_modifiers_map() {
    let span = SpanStyle {
        role: SpanRole::Plain,
        fg: Some(TerminalColor::Rgb(1, 2, 3)),
        bg: Some(TerminalColor::Rgb(4, 5, 6)),
        bold: true,
        italic: true,
        underline: true,
        reverse: true,
        ..SpanStyle::default()
    };
    let style = compose_style(LineStyle::ToolOutput, &span, None, false);
    assert_eq!(style.fg, Some(Color::Rgb(1, 2, 3)));
    assert_eq!(style.bg, Some(Color::Rgb(4, 5, 6)));
    assert!(style.add_modifier.contains(Modifier::BOLD));
    assert!(style.add_modifier.contains(Modifier::ITALIC));
    assert!(style.add_modifier.contains(Modifier::UNDERLINED));
    assert!(style.add_modifier.contains(Modifier::REVERSED));
    assert!(!style.add_modifier.contains(Modifier::DIM));
}

#[test]
fn diff_change_rows_paint_semantic_backgrounds() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "c1".into(),
        name: "bash".into(),
        summary: "查看差异\n$ git diff".into(),
        display: None,
    });
    v.apply_event(&SessionEvent::ToolFinished {
            call_id: "c1".into(),
            name: "bash".into(),
            ok: true, outcome: InvocationOutcome::Succeeded,
            summary: "查看差异\n$ git diff".into(),
            preview: "diff --git a/card.rs b/card.rs\n--- a/card.rs\n+++ b/card.rs\n@@ -1 +1 @@\n-old\n+new\n context\n".into(),
            preview_truncated: false,
            display: None,
        });
    v.draw().expect("draw diff");
    let buf = v.test_backend().buffer();
    let insert_y = find_row(&v, "+new").expect("insert row");
    let delete_y = find_row(&v, "-old").expect("delete row");
    let meta_y = find_row(&v, "diff --git").expect("meta row");
    let hunk_y = find_row(&v, "@@ -1").expect("hunk row");
    let context_y = find_row(&v, " context").expect("context row");

    let insert_x = (0..buf.area().width)
        .find(|&x| buf[(x, insert_y)].symbol() == "+")
        .expect("insert plus");
    assert_eq!(buf[(insert_x, insert_y)].bg, reset_bg());
    assert_ne!(buf[(insert_x, insert_y)].bg, rgb(DIFF_INSERT_BG));
    assert_eq!(buf[(insert_x, insert_y)].fg, rgb(TOOL_OUTPUT));
    assert_ne!(buf[(insert_x, insert_y)].fg, rgb(DIFF_INSERT));
    let delete_x = (0..buf.area().width)
        .find(|&x| buf[(x, delete_y)].symbol() == "-")
        .expect("delete minus");
    assert_eq!(buf[(delete_x, delete_y)].bg, reset_bg());
    assert_ne!(buf[(delete_x, delete_y)].bg, rgb(DIFF_DELETE_BG));
    assert_eq!(buf[(delete_x, delete_y)].fg, rgb(TOOL_OUTPUT));
    assert_ne!(buf[(delete_x, delete_y)].fg, rgb(DIFF_DELETE));
    let meta_x = (0..buf.area().width)
        .find(|&x| buf[(x, meta_y)].symbol() == "d")
        .expect("diff meta");
    assert_eq!(buf[(meta_x, meta_y)].bg, reset_bg());
    assert_eq!(buf[(meta_x, meta_y)].fg, rgb(TOOL_OUTPUT));
    assert_ne!(buf[(meta_x, meta_y)].fg, rgb(DIFF_META));
    let hunk_x = (0..buf.area().width)
        .find(|&x| buf[(x, hunk_y)].symbol() == "@")
        .expect("hunk mark");
    assert_eq!(buf[(hunk_x, hunk_y)].bg, reset_bg());
    assert_eq!(buf[(hunk_x, hunk_y)].fg, rgb(TOOL_OUTPUT));
    assert_ne!(buf[(hunk_x, hunk_y)].fg, rgb(DIFF_HUNK));
    let context_x = (0..buf.area().width)
        .find(|&x| buf[(x, context_y)].symbol() == "c")
        .expect("context text");
    assert_eq!(buf[(context_x, context_y)].fg, rgb(TOOL_OUTPUT));
    assert_ne!(buf[(context_x, context_y)].bg, rgb(DIFF_INSERT_BG));
    assert_ne!(buf[(context_x, context_y)].bg, rgb(DIFF_DELETE_BG));
}

#[test]
fn compacting_status_keeps_context_and_stop_hint() {
    let mut v = TuiView::headless_for_test(80, 12);
    v.set_header(Some("tandrio-mvp"), Path::new("/tmp"));
    v.set_context_window(Some(256_000));
    v.apply_event(&shell::CacheUsageSnapshot::default().event(12_000));
    v.begin_turn();
    v.apply_event(&SessionEvent::OperationStarted {
        operation: shell::SessionOperation::Compacting,
    });
    let now = Instant::now();
    v.tick(now);
    let header = buffer_row(&v, status_footer_row(&v));
    assert!(
        header.contains("12K / 256K"),
        "header context must stay visible during compact: {header:?}"
    );
    let (status_y, status) = row_above_input(&v);
    assert!(status.contains("Compacting…"), "{status:?}");
    assert!(status.contains("Ctrl+C stop"), "{status:?}");
    assert!(status.contains("⇣12K"), "{status:?}");
    assert_eq!(
        v.test_backend().buffer()[(content_x(&v), status_y)].fg,
        rgb(ACCENT_PRIMARY),
        "compacting spinner should reuse ACCENT_PRIMARY"
    );
}

#[test]
fn clearing_status_reuses_writing_color_and_omits_stop() {
    let mut v = TuiView::headless_for_test(80, 12);
    v.set_ui_operation(Some(UiOperation::Clearing));
    v.tick(Instant::now());
    let (status_y, status) = row_above_input(&v);
    assert!(status.contains("Clearing session…"), "{status:?}");
    assert!(
        !status.contains("Ctrl+C stop"),
        "clear must not show a stop hint: {status:?}"
    );
    assert_eq!(
        v.test_backend().buffer()[(content_x(&v), status_y)].fg,
        rgb(WRITING),
        "clearing spinner should reuse WRITING"
    );
}

#[test]
fn narrow_status_drops_right_metadata_in_order() {
    let t0 = Instant::now();
    let mut status = TurnStatus::default();
    status.begin_turn(t0);
    status.apply_event(
        &SessionEvent::OperationStarted {
            operation: shell::SessionOperation::Compacting,
        },
        t0,
    );
    let now = t0 + Duration::from_secs(3);
    let used = Some(12_000);
    let wide = status_line_text(&status.line(now, 120, used).expect("wide status"));
    assert!(wide.contains("Ctrl+C stop"), "{wide:?}");
    assert!(wide.contains("⇣12K"), "{wide:?}");
    assert!(wide.contains("3s"), "{wide:?}");

    let mut saw_drop_stop = false;
    let mut saw_drop_token = false;
    let mut saw_drop_elapsed = false;
    let mut prev = wide;
    for width in (1..=120).rev() {
        let text = status_line_text(&status.line(now, width, used).expect("status"));
        if prev.contains("Ctrl+C stop") && !text.contains("Ctrl+C stop") {
            saw_drop_stop = true;
            assert!(
                text.contains("⇣12K"),
                "token must remain after dropping stop at width {width}: {text:?}"
            );
            assert!(
                text.contains("3s"),
                "elapsed must remain after dropping stop at width {width}: {text:?}"
            );
        }
        if prev.contains("⇣12K") && !text.contains("⇣12K") {
            saw_drop_token = true;
            assert!(
                !text.contains("Ctrl+C stop"),
                "stop must already be gone before dropping token at width {width}: {text:?}"
            );
            assert!(
                text.contains("3s"),
                "elapsed must remain after dropping token at width {width}: {text:?}"
            );
        }
        if prev.contains("3s") && !text.contains("3s") {
            saw_drop_elapsed = true;
            assert!(
                    !text.contains("Ctrl+C stop") && !text.contains("⇣12K"),
                    "stop and token must already be gone before dropping elapsed at width {width}: {text:?}"
                );
        }
        prev = text;
    }
    assert!(saw_drop_stop, "stop hint should drop first");
    assert!(saw_drop_token, "token should drop after stop");
    assert!(saw_drop_elapsed, "elapsed should drop last");

    let tiny = status.line(now, 1, used).expect("spinner remains");
    assert!(
        !tiny.spans.is_empty() && !tiny.spans[0].content.is_empty(),
        "left spinner must remain at width 1"
    );
}

#[test]
fn single_row_toast_fallback_avoids_repeated_punctuation_and_keeps_history_hint() {
    let mut v = TuiView::headless_for_test(80, 12);
    for (input, expected) in [
        ("Failed.\ndetail", "Failed. · /status"),
        ("Loading…\ndetail", "Loading… · /status"),
        ("失败！\ndetail", "失败！ · /status"),
        ("Incomplete\ndetail", "Incomplete… · /status"),
        ("Done\n", "Done"),
    ] {
        v.toast(input, Duration::from_secs(2), ToastKind::Danger);
        let line = v.toast.as_ref().unwrap().line(v.theme, 80).to_string();
        assert_eq!(line.trim(), expected);
    }
}

#[test]
fn toast_renders_when_idle_and_expires_on_tick() {
    let mut v = TuiView::headless_for_test(80, 12);
    let t0 = Instant::now();
    v.tick(t0);
    assert!(
        !(0..v.test_backend().buffer().area().height)
            .any(|y| buffer_row(&v, y).contains("rewind cannot be stopped")),
        "idle view must not show toast before it is set\n{}",
        v.test_backend()
    );

    v.toast(
        "rewind cannot be stopped",
        Duration::from_secs(2),
        ToastKind::Danger,
    );
    v.tick(t0);
    assert!(
        (0..v.test_backend().buffer().area().height)
            .any(|y| buffer_row(&v, y).contains("rewind cannot be stopped")),
        "idle toast must occupy the status area\n{}",
        v.test_backend()
    );
    assert!(
        v.needs_frame(),
        "active toast must keep the view ticking so it can expire"
    );

    v.tick(Instant::now() + Duration::from_secs(7));
    assert!(
        !(0..v.test_backend().buffer().area().height)
            .any(|y| buffer_row(&v, y).contains("rewind cannot be stopped")),
        "expired toast must leave the buffer\n{}",
        v.test_backend()
    );
}

#[test]
fn cue_clears_on_end_echo_user_and_replace() {
    let mut v = TuiView::headless_for_test(80, 24);
    fill_users(&mut v, 40);
    let _ = v.draw();
    v.handle_crossterm(key_code(KeyCode::PageUp));
    v.apply_event(&SessionEvent::TextDelta {
        text: "delta".into(),
    });
    let _ = v.draw();
    assert!(v.new_output);

    v.handle_crossterm(key('x'));
    let cursor_before = v.input.cursor();
    v.handle_crossterm(key_code(KeyCode::End));
    assert_eq!(v.input.cursor(), cursor_before);
    assert!(!v.follow, "Input End must not jump the transcript");
    assert!(v.new_output, "Input End must not clear the cue");
    assert!(buffer_has(&v, NEW_MESSAGES_CUE));

    v.handle_crossterm(key_code(KeyCode::Tab));
    v.handle_crossterm(key_code(KeyCode::End));
    let _ = v.draw();
    assert!(v.follow);
    assert!(!v.new_output);
    assert!(!buffer_has(&v, NEW_MESSAGES_CUE));
    assert!(!buffer_has(&v, JUMP_TO_BOTTOM_CUE));

    v.handle_crossterm(key_code(KeyCode::PageUp));
    v.apply_event(&SessionEvent::TextDelta {
        text: "again".into(),
    });
    let _ = v.draw();
    assert!(v.new_output);
    assert_eq!(v.focus, Focus::Scrollback);
    v.handle_crossterm(key_code(KeyCode::End));
    let _ = v.draw();
    assert!(v.follow);
    assert!(!v.new_output);

    v.handle_crossterm(key_code(KeyCode::PageUp));
    v.apply_event(&SessionEvent::TextDelta {
        text: "third".into(),
    });
    assert!(v.new_output);
    v.echo_user("next prompt");
    assert!(v.follow);
    assert!(!v.new_output);

    v.handle_crossterm(key_code(KeyCode::PageUp));
    v.apply_event(&SessionEvent::TextDelta {
        text: "fourth".into(),
    });
    v.selection = Some(InteractionTarget::Member(v.transcript.entries()[0].id()));
    v.replace_items(&[]);
    assert!(v.follow);
    assert!(!v.new_output);
    assert!(v.selection.is_none());
    assert!(v.anchor.is_none());
}

#[test]
fn cue_status_and_toast_coexist_at_normal_height() {
    let mut v = TuiView::headless_for_test(80, 24);
    fill_users(&mut v, 40);
    let now = Instant::now();
    v.begin_turn();
    let _ = v.draw_at(now);
    v.handle_crossterm(key_code(KeyCode::PageUp));
    v.apply_event(&SessionEvent::TextDelta {
        text: "stream".into(),
    });
    v.toast("clipboard ping", Duration::from_secs(2), ToastKind::Info);
    let _ = v.draw_at(now);
    let cue_y = find_row(&v, NEW_MESSAGES_CUE).expect("cue row");
    let toast_y = find_row(&v, "clipboard ping").expect("toast row");
    let status_y = find_row(&v, "Responding")
        .or_else(|| find_row(&v, "Waiting for response"))
        .expect("status row");
    assert_ne!(cue_y, toast_y);
    assert_ne!(cue_y, status_y);
    assert_ne!(toast_y, status_y);
    assert!(
        cue_y < toast_y && toast_y < status_y,
        "cue, toast, status order"
    );
}

#[test]
fn cue_hidden_while_card_open_but_state_kept() {
    let mut v = TuiView::headless_for_test(80, 24);
    fill_users(&mut v, 40);
    let _ = v.draw();
    v.handle_crossterm(key_code(KeyCode::PageUp));
    v.apply_event(&SessionEvent::TextDelta {
        text: "fresh".into(),
    });
    let _ = v.draw();
    assert!(v.new_output);
    assert!(buffer_has(&v, NEW_MESSAGES_CUE));

    v.set_permission_ask(Some(("bash", "echo")));
    let _ = v.draw();
    assert!(v.new_output, "card must keep cue state");
    assert!(
        !buffer_has(&v, NEW_MESSAGES_CUE) && !buffer_has(&v, JUMP_TO_BOTTOM_CUE),
        "cue row is hidden while a card is open\n{}",
        v.test_backend()
    );

    v.permission_resolved(true);
    let _ = v.draw();
    assert!(v.new_output);
    assert!(
        buffer_has(&v, NEW_MESSAGES_CUE),
        "cue returns after the card closes\n{}",
        v.test_backend()
    );
}

#[test]
fn layout_40x10_and_80x24_keep_required_rows() {
    let mut mid = TuiView::headless_for_test(40, 10);
    mid.set_permission_ask(Some(("bash", "cargo test")));
    mid.begin_turn();
    let _ = mid.draw();
    assert!(buffer_has(&mid, "Resize"));
    assert!(buffer_has(&mid, "Run") || buffer_has(&mid, "(●) 1. Allow") || buffer_has(&mid, "(●)"));
    assert!(
        mid.geometry.input_area.height >= 2,
        "40x10 permission keeps input\n{}",
        mid.test_backend()
    );

    let mut wide = TuiView::headless_for_test(80, 24);
    fill_users(&mut wide, 8);
    wide.begin_turn();
    wide.set_permission_ask(Some(("bash", "echo")));
    wide.toast("clipboard ping", Duration::from_secs(2), ToastKind::Info);
    let now = Instant::now();
    wide.handle_crossterm(key_code(KeyCode::PageUp));
    wide.apply_event(&SessionEvent::TextDelta {
        text: "stream".into(),
    });
    let _ = wide.draw_at(now);
    assert!(buffer_has(&wide, "Permission required"));
    assert!(buffer_has(&wide, "Allow for this session") && !buffer_has(&wide, "Always allow"));
    assert!(buffer_has(&wide, "Waiting for approval") || buffer_has(&wide, "Responding"));
    assert!(
        !buffer_has(&wide, NEW_MESSAGES_CUE) && !buffer_has(&wide, JUMP_TO_BOTTOM_CUE),
        "cue stays hidden while the card is open"
    );
    assert!(!buffer_has(&wide, "↓ Latest"));
    assert!(!buffer_has(&wide, "↓ New output"));
}

#[test]
fn wrapped_user_box_covers_every_visible_body_line() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_user(&format!("unique-user-head {}", "word ".repeat(40)));
    v.handle_crossterm(key_code(KeyCode::Tab));
    v.draw().expect("draw");
    let first = find_row(&v, "unique-user-head").expect("first");
    let right = box_right_x(&v);
    assert_eq!(cell_symbol(&v, 0, first), "│");
    assert_eq!(cell_symbol(&v, right, first), "│");
    assert!(first > 0);
    assert_eq!(cell_symbol(&v, 0, first - 1), "╭");
    assert_eq!(cell_symbol(&v, right, first - 1), "╮");
    let second = first + 1;
    assert!(
        buffer_row(&v, second).contains("word"),
        "expected wrap\n{}",
        v.test_backend()
    );
    assert_eq!(cell_symbol(&v, 0, second), "│");
    assert_eq!(cell_symbol(&v, right, second), "│");
    assert_no_dashed_box(&v);
}

#[test]
fn skill_user_box_does_not_cover_skill_card() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_skill_user("p1", "demo-skill", "unique-skill-prompt");
    v.handle_crossterm(key_code(KeyCode::Tab));
    v.draw().expect("draw");
    let body_y = find_row(&v, "unique-skill-prompt").expect("prompt");
    let header_y = find_row(&v, "demo-skill").expect("skill header");
    let right = box_right_x(&v);
    assert_ne!(header_y, body_y);
    assert!(
        body_y < header_y,
        "skill prompt is painted before the skill header\n{}",
        v.test_backend()
    );
    let buf = v.test_backend().buffer();
    assert!(
        (0..buf.area().width).any(|x| buf[(x, header_y)].bg == rgb(SELECT_BG)),
        "selected skill card uses SELECT_BG\n{}",
        v.test_backend()
    );
    assert_eq!(cell_symbol(&v, 0, header_y), " ");
    assert_ne!(cell_symbol(&v, 0, header_y), "│");
    assert_ne!(cell_symbol(&v, right, header_y), "│");

    v.handle_crossterm(key_code(KeyCode::Up));
    v.draw().expect("draw");
    assert_eq!(cell_symbol(&v, 0, body_y), "│");
    assert_eq!(cell_symbol(&v, right, body_y), "│");
    assert!(body_y > 0);
    assert_eq!(cell_symbol(&v, 0, body_y - 1), "╭");
    assert_eq!(cell_symbol(&v, right, body_y - 1), "╮");
    assert_ne!(cell_symbol(&v, 0, header_y), "│");
    assert_ne!(cell_symbol(&v, right, header_y), "│");
}

fn ends_in_clock(row: &str) -> bool {
    row.split_whitespace().next_back().is_some_and(|stamp| {
        stamp.len() == 5 && chrono::NaiveTime::parse_from_str(stamp, "%H:%M").is_ok()
    })
}

#[test]
fn timestamps_only_on_user_messages_and_setting_hides_them() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_user("clock-probe");
    v.apply_event(&SessionEvent::TextDelta {
        text: "assistant-line".into(),
    });
    v.draw().expect("draw");
    let user = buffer_row(&v, find_row(&v, "clock-probe").expect("user"));
    assert!(ends_in_clock(&user), "{user:?}");
    let assistant = buffer_row(&v, find_row(&v, "assistant-line").expect("assistant"));
    assert!(!ends_in_clock(&assistant), "{assistant:?}");

    v.set_show_timestamps(ShowTimestamps::Off);
    v.draw().expect("hide");
    let user = buffer_row(&v, find_row(&v, "clock-probe").expect("user"));
    assert!(!ends_in_clock(&user), "{user:?}");

    v.set_show_timestamps(ShowTimestamps::On);
    v.draw().expect("restore");
    let user = buffer_row(&v, find_row(&v, "clock-probe").expect("user"));
    assert!(ends_in_clock(&user), "{user:?}");
}

#[test]
fn timestamps_follow_inset_content_width_gate() {
    let mut narrow = TuiView::headless_for_test(40, 24);
    narrow.echo_user("clock-probe");
    let _ = narrow.draw();
    let row = find_row(&narrow, "clock-probe").expect("user row");
    let text = buffer_row(&narrow, row);
    assert!(
        !ends_in_clock(&text),
        "40-col terminal content is 36 cols, so clocks stay off: {text:?}"
    );

    let mut wide = TuiView::headless_for_test(44, 24);
    wide.echo_user("clock-probe");
    let _ = wide.draw();
    let row = find_row(&wide, "clock-probe").expect("user row");
    let text = buffer_row(&wide, row);
    assert!(
        ends_in_clock(&text),
        "44-col terminal content is 40 cols, so clocks stay on: {text:?}"
    );
}

#[test]
fn running_turn_off_bottom_cue_hidden_by_card_then_status_and_cue_share_two_rows() {
    let mut v = TuiView::headless_for_test(80, 24);
    fill_users(&mut v, 40);
    v.begin_turn();
    let now = Instant::now();
    let _ = v.draw_at(now);
    v.handle_crossterm(key_code(KeyCode::PageUp));
    v.apply_event(&SessionEvent::TextDelta {
        text: "off-bottom-delta".into(),
    });
    let _ = v.draw_at(now);
    assert!(v.new_output);
    assert!(buffer_has(&v, NEW_MESSAGES_CUE));
    assert!(
        buffer_has(&v, "Responding") || buffer_has(&v, "Waiting for response"),
        "running turn must keep a status row\n{}",
        v.test_backend()
    );

    v.set_permission_ask(Some(("bash", "echo")));
    let _ = v.draw_at(now);
    assert!(v.new_output, "card must keep cue state");
    assert!(
        !buffer_has(&v, NEW_MESSAGES_CUE) && !buffer_has(&v, JUMP_TO_BOTTOM_CUE),
        "cue is hidden while a permission card is open\n{}",
        v.test_backend()
    );
    assert!(buffer_has(&v, "Permission required"));

    v.permission_resolved(true);
    let _ = v.draw_at(now);
    assert!(v.new_output);
    let cue_y = find_row(&v, NEW_MESSAGES_CUE).expect("cue returns after permission closes");
    let status_y = find_row(&v, "Responding")
        .or_else(|| find_row(&v, "Waiting for response"))
        .expect("status returns after permission closes");
    assert_ne!(
        cue_y,
        status_y,
        "status and cue must occupy two rows after the card closes\n{}",
        v.test_backend()
    );

    v.handle_crossterm(key('/'));
    let _ = v.draw_at(now);
    assert!(v.new_output, "slash card must keep cue state");
    assert!(
        !buffer_has(&v, NEW_MESSAGES_CUE) && !buffer_has(&v, JUMP_TO_BOTTOM_CUE),
        "cue is hidden while a slash card is open\n{}",
        v.test_backend()
    );
    assert!(buffer_has(&v, "Commands"));
    v.input.dismiss_slash();
    v.clear_input();
    let _ = v.draw_at(now);
    let cue_y = find_row(&v, NEW_MESSAGES_CUE).expect("cue returns after slash closes");
    let status_y = find_row(&v, "Responding")
        .or_else(|| find_row(&v, "Waiting for response"))
        .expect("status remains after slash closes");
    assert_ne!(
        cue_y,
        status_y,
        "status and cue must occupy two rows after the slash card closes\n{}",
        v.test_backend()
    );
}

#[test]
fn typing_cancels_clear_arm_and_toast() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.handle_crossterm(key('h'));
    v.handle_crossterm(key_code(KeyCode::Esc));
    v.handle_crossterm(key('i'));
    assert!(v.pending_esc.is_none());
    assert_eq!(v.input.buffer(), "hi");
    let _ = v.draw();
    assert!(!buffer_has(&v, "press again to clear"));
}

#[test]
fn help_compact_footer_does_not_advertise_enter() {
    let mut v = TuiView::headless_for_test(40, 12);
    assert_eq!(
        v.overlay(OverlayCommand::Open(OverlayOpen::Help {
            session_id: "sess".into(),
        })),
        OverlayAck::Hosted
    );
    v.draw().unwrap();
    assert!(buffer_has(&v, "Esc"), "{}", v.test_backend());
    assert!(
        !buffer_has(&v, "Enter select"),
        "Help Enter is a no-op; compact footer must not name it\n{}",
        v.test_backend()
    );
    assert!(!buffer_has(&v, "Enter · Esc"), "{}", v.test_backend());
}

#[test]
fn short_model_modal_pages_and_thumb_use_visible_height() {
    let mut overlay = sample_model_overlay();
    overlay.entries = (0..20)
        .map(|i| {
            let mut e = overlay.entries[0].clone();
            e.token = format!("model-{i}");
            e.model_id = e.token.clone();
            e
        })
        .collect();
    let mut v = TuiView::headless_for_test(40, 10);
    v.overlay(OverlayCommand::Open(OverlayOpen::Model {
        current: overlay.current,
        small: None,
        entries: overlay.entries,
    }));
    v.draw().unwrap();
    let height = v.overlays.modal_chrome.picker_viewport.unwrap().height;
    assert_eq!(v.overlay_page_step(), height as i32);
    v.handle_crossterm(key_code(KeyCode::PageDown));
    v.draw().unwrap();
    assert_eq!(v.overlays.model.as_ref().unwrap().selected, height as usize);
    for _ in 0..30 {
        v.handle_crossterm(key_code(KeyCode::Down));
    }
    v.draw().unwrap();
    let body = v.overlays.modal_chrome.picker_viewport.unwrap();
    assert_eq!(
        v.test_backend().buffer()[(body.right() - 1, body.bottom() - 1)].symbol(),
        "█"
    );
}

#[tokio::test]
async fn ux_fix_status_copies_untruncated_value() {
    let value = format!("{}TAIL-ID", "prefix/".repeat(30));
    let mut v = TuiView::headless_for_test(40, 24);
    let clipboard = MemoryClipboard::new();
    v.set_clipboard(clipboard.clone());
    v.toast(&value, Duration::from_secs(6), ToastKind::Danger);
    v.draw().unwrap();
    assert!(buffer_has(&v, "… · /status"));
    assert!(!buffer_has(&v, "TAIL-ID"));
    v.overlay(OverlayCommand::Open(OverlayOpen::Status { lines: vec![] }));
    v.draw().unwrap();
    assert!(!buffer_has(&v, "TAIL-ID"));
    v.handle_crossterm(key_enter());
    wait_clipboard(&mut v, &clipboard, 1).await;
    assert_eq!(clipboard.texts(), vec![value]);
    assert!(v.overlays.detail_list.is_some());
}

#[test]
fn paint_toast_info_uses_primary_accent() {
    let line = paint_toast(ThemePreference::Oscura, "Copied selection", ToastKind::Info);
    assert_eq!(line.spans.len(), 1);
    assert_eq!(line.spans[0].content.as_ref(), "Copied selection");
    assert_fg_only(&line.spans[0], ACCENT_PRIMARY);
}

#[test]
fn paint_toast_danger_uses_failed() {
    let line = paint_toast(
        ThemePreference::Oscura,
        "rewind cannot be stopped",
        ToastKind::Danger,
    );
    assert_eq!(line.spans.len(), 1);
    assert_fg_only(&line.spans[0], FAILED);
}

#[test]
fn paint_toast_always_approve_on_uses_failed() {
    let line = paint_toast(
        ThemePreference::Oscura,
        "\u{26A0} Always-approve ON: all tool actions auto-run",
        ToastKind::Danger,
    );
    assert_fg_only(span_containing(&line, "Always-approve"), FAILED);
    assert_fg_only(&line.spans[0], FAILED);
}

#[test]
fn paint_toast_accept_edits_on_uses_writing() {
    let line = paint_toast(
        ThemePreference::Oscura,
        "\u{26A0} Accept-edits ON: file edits auto-run",
        ToastKind::Permission,
    );
    assert_eq!(line.spans.len(), 1);
    assert_fg_only(&line.spans[0], WRITING);
}

#[test]
fn paint_toast_truncated_keeps_kind() {
    let line = paint_toast(
        ThemePreference::Oscura,
        "\u{26A0} Always-appr\u{2026}",
        ToastKind::Danger,
    );
    assert_eq!(line.spans.len(), 1);
    assert_fg_only(&line.spans[0], FAILED);
    assert_eq!(
        line.spans[0].content.as_ref(),
        "\u{26A0} Always-appr\u{2026}"
    );
}

#[test]
fn toast_paints_kind_colors() {
    let mut v = TuiView::headless_for_test(80, 24);

    v.toast("Copied selection", Duration::from_secs(2), ToastKind::Info);
    v.draw().unwrap();
    let y = find_row(&v, "Copied selection").expect("info toast");
    assert_eq!(fg_of_text(&v, y, "Copied selection"), rgb(ACCENT_PRIMARY));

    v.toast(
        "rewind cannot be stopped",
        Duration::from_secs(2),
        ToastKind::Danger,
    );
    v.draw().unwrap();
    let y = find_row(&v, "rewind cannot be stopped").expect("danger toast");
    assert_eq!(fg_of_text(&v, y, "rewind cannot be stopped"), rgb(FAILED));

    v.tick(Instant::now() + Duration::from_secs(7));

    v.toast(
        "\u{26A0} Accept-edits ON: file edits auto-run",
        Duration::from_secs(2),
        ToastKind::Permission,
    );
    v.draw().unwrap();
    let y = find_row(&v, "Accept-edits").expect("permission toast");
    assert_eq!(fg_of_text(&v, y, "Accept-edits"), rgb(WRITING));

    v.apply_event(&SessionEvent::Notice {
        text: "skipped binary: bin.dat".into(),
    });
    v.draw().unwrap();
    let y = find_row(&v, "skipped binary: bin.dat").expect("notice toast");
    assert_eq!(
        fg_of_text(&v, y, "skipped binary: bin.dat"),
        rgb(ACCENT_PRIMARY)
    );

    v.toast(
        "\u{26A0} Always-approve ON: all tool actions auto-run",
        Duration::from_secs(2),
        ToastKind::Danger,
    );
    v.draw().unwrap();
    let y = find_row(&v, "Always-approve ON").expect("always-approve on");
    assert_eq!(fg_of_text(&v, y, "Always-approve ON"), rgb(FAILED));

    v.toast(
        "\u{2713} Always-approve: off",
        Duration::from_secs(2),
        ToastKind::Info,
    );
    v.draw().unwrap();
    let y = find_row(&v, "Always-approve: off").expect("always-approve off");
    assert_eq!(
        fg_of_text(&v, y, "Always-approve: off"),
        rgb(ACCENT_PRIMARY)
    );
}

#[test]
fn sticky_question_stays_pinned_over_a_long_reply() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_user("why-is-the-sky-blue");
    let reply = (0..60)
        .map(|i| format!("reply-line-{i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    v.apply_event(&SessionEvent::TextDelta { text: reply });
    v.draw().expect("draw");
    assert!(v.follow);

    let top = v.geometry.transcript_area.y;
    let pinned = buffer_row(&v, top);
    assert!(
        pinned.contains("why-is-the-sky-blue"),
        "the question stays on the top transcript row\n{}",
        v.test_backend()
    );
    assert_eq!(v.test_backend().buffer()[(2, top)].bg, rgb(USER_BG));
    assert!(
        buffer_has(&v, "reply-line-59"),
        "the tail of the reply stays on screen\n{}",
        v.test_backend()
    );
    assert!(
        !buffer_row(&v, top.saturating_add(2)).contains("reply-line-00"),
        "the pin replaces the start of the reply\n{}",
        v.test_backend()
    );

    let user = v.transcript.entries()[0].id();
    assert!(v
        .handle_crossterm(mouse_down(content_x(&v).saturating_add(2), top))
        .is_none());
    assert_eq!(v.selection, Some(InteractionTarget::Member(user)));
    v.draw().expect("redraw after click");
    assert!(
        buffer_row(&v, v.geometry.transcript_area.y).contains("why-is-the-sky-blue"),
        "leaving follow keeps the question pinned\n{}",
        v.test_backend()
    );
}

#[test]
fn sticky_header_skips_a_short_turn() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_user("only-once-question");
    v.apply_event(&SessionEvent::TextDelta {
        text: "tiny-reply".into(),
    });
    v.draw().expect("draw");
    let copies = (0..v.test_backend().buffer().area().height)
        .filter(|y| buffer_row(&v, *y).contains("only-once-question"))
        .count();
    assert_eq!(copies, 1, "a reply that fits must not repeat the question");
}

fn has_portrait(view: &TuiView) -> bool {
    // The status spinner also uses Braille. Inspect only the transcript.
    let buffer = view.test_backend().buffer();
    view.geometry.transcript_area.positions().any(|pos| {
        buffer[pos]
            .symbol()
            .chars()
            .any(|ch| ('\u{2801}'..='\u{28ff}').contains(&ch))
    })
}

#[test]
fn kitty_tracks_empty_root_sessions_and_does_not_enter_history() {
    let mut view = TuiView::headless_for_test(120, 36);
    view.set_theme(ThemePreference::KittyPink);
    view.set_input("draft");
    view.draw().unwrap();
    assert!(has_portrait(&view));
    assert_eq!(view.last_total, 0);
    assert_eq!(view.input_text(), "draft");

    view.set_theme(ThemePreference::Paper);
    view.draw().unwrap();
    assert!(!has_portrait(&view));
    view.set_theme(ThemePreference::KittyPink);
    view.draw().unwrap();
    assert!(has_portrait(&view));

    view.echo_user("hello");
    view.draw().unwrap();
    assert!(!has_portrait(&view));
    view.replace_items(&[]);
    view.draw().unwrap();
    assert!(has_portrait(&view));
    view.begin_turn();
    view.draw().unwrap();
    assert!(!has_portrait(&view));
}

#[test]
fn kitty_yields_to_picker_and_returns_on_dismissal() {
    let mut view = TuiView::headless_for_test(100, 30);
    view.set_theme(ThemePreference::KittyPink);
    view.handle_crossterm(key('/'));
    view.draw().unwrap();
    assert!(view.slash_card_open());
    assert!(!has_portrait(&view));
    view.handle_crossterm(key_code(KeyCode::Esc));
    view.draw().unwrap();
    assert!(!view.slash_card_open());
    assert!(has_portrait(&view));
}

#[test]
fn theme_switch_repaints_existing_messages_code_and_chrome() {
    let mut view = TuiView::headless_for_test(100, 28);
    view.set_model("test-model");
    view.echo_user("original prompt");
    view.apply_event(&SessionEvent::TextDelta {
        text: "existing reply\n\n```rust\nfn greeting() {}\n```\n".into(),
    });
    view.draw().unwrap();

    for theme in [
        ThemePreference::Paper,
        ThemePreference::NeonPink,
        ThemePreference::KittyPink,
        ThemePreference::Oscura,
    ] {
        view.set_theme(theme);
        view.draw().unwrap();
        let colors = palette(theme);
        let buffer = view.test_backend().buffer();
        assert_eq!(buffer[(0, 0)].bg, rgb(colors.background));
        let y = user_row(&view, "original prompt");
        assert_eq!(
            fg_of_text(&view, y, "original prompt"),
            rgb(theme.user_row().text)
        );
        assert_eq!(
            cell_of_text(&view, y, "original prompt").bg,
            rgb(colors.user_bg)
        );
        if theme != ThemePreference::Oscura {
            let timestamp = fg_of_text(&view, y, ":");
            assert_eq!(timestamp, rgb(theme.user_row().secondary));
            let marker = cell_of_text(&view, y, "›");
            assert_eq!(marker.fg, timestamp);
            assert!(!marker.modifier.contains(Modifier::DIM));
        }
        let y = assistant_row(&view, "existing reply");
        assert_eq!(fg_of_text(&view, y, "existing reply"), rgb(colors.fg));
        let y = find_row(&view, "fn greeting").unwrap();
        let keyword = if theme == ThemePreference::Oscura {
            Color::Rgb(0xBB, 0x9A, 0xF7)
        } else {
            rgb(colors.accent_primary)
        };
        assert_eq!(fg_of_text(&view, y, "fn"), keyword);
        assert_eq!(
            fg_of_text(&view, status_footer_row(&view), "test-model"),
            rgb(colors.accent_primary)
        );
        let input = view.geometry.input_area;
        assert_eq!(buffer[(input.x, input.y)].fg, rgb(colors.border_focus));
    }
}

#[test]
fn theme_diff_colors_follow_the_view_without_recoloring_ansi() {
    let raw = TerminalColor::Rgb(0xBB, 0x9A, 0xF7);
    for theme in [
        ThemePreference::Paper,
        ThemePreference::NeonPink,
        ThemePreference::KittyPink,
    ] {
        let colors = palette(theme);
        for (role, bg, fg, expected_bg) in [
            (
                SpanRole::ToolDiffInsert,
                TerminalColor::DiffInsertBg,
                colors.diff_insert,
                colors.diff_insert_bg,
            ),
            (
                SpanRole::ToolDiffDelete,
                TerminalColor::DiffDeleteBg,
                colors.diff_delete,
                colors.diff_delete_bg,
            ),
        ] {
            let span = SpanStyle {
                role,
                bg: Some(bg),
                ..SpanStyle::default()
            };
            let style = compose_body_style(theme, LineStyle::ToolOutput, &span);
            assert_eq!(
                (style.fg, style.bg),
                (Some(rgb(fg)), Some(rgb(expected_bg)))
            );
        }
        let ansi = SpanStyle {
            fg: Some(raw),
            bg: Some(TerminalColor::Indexed(3)),
            ..SpanStyle::default()
        };
        let style = compose_body_style(theme, LineStyle::ToolOutput, &ansi);
        assert_eq!(style.fg, Some(Color::Rgb(0xBB, 0x9A, 0xF7)));
        assert_eq!(style.bg, Some(Color::Indexed(3)));
    }
}

#[test]
fn theme_painters_use_the_requested_theme_outside_a_draw() {
    for theme in [
        ThemePreference::Paper,
        ThemePreference::NeonPink,
        ThemePreference::KittyPink,
        ThemePreference::Paper,
    ] {
        let colors = theme.colors();
        let toast = paint_toast(theme, "notice", ToastKind::Info);
        assert_eq!(toast.spans[0].style.fg, Some(rgb(colors.accent_primary)));
        let cue = follow_cue_style(theme, false);
        assert_eq!(cue.bg, Some(rgb(colors.user_bg)));
        assert_eq!(cue.fg, Some(rgb(theme.user_row().accent)));
        let mut view = TuiView::headless_for_test(80, 24);
        view.set_theme(theme);
        view.set_model("test-model");
        let footer = view.prepare_status_line(80);
        assert_eq!(footer.spans[0].style.fg, Some(rgb(colors.accent_primary)));
    }
}

#[test]
fn records_5c_focus_survives_paint() {
    check_edit_focus(80, "    c", false);
}

#[test]
fn records_5c_focus_survives_continuation_paint() {
    check_edit_focus(40, "threshold_for_current_request_value", true);
}

fn check_edit_focus(width: u16, operand: &str, continuation: bool) {
    let path = "src/retry.rs";
    let mut display = view_edit_display(path, &format!("{operand} >= 500"));
    let tools::ToolDisplayData::Edit(edit) = &mut display else {
        unreachable!()
    };
    edit.hunks[0].lines[0].text = format!("{operand} >= 400");
    for theme in [ThemePreference::Oscura, ThemePreference::Paper] {
        let mut preview = edit_permission_preview(path);
        preview.display = Some(display.clone());
        let mut pending = TuiView::headless_for_test(80, 24);
        pending.set_theme(theme);
        pending.set_permission_card(Some(&crate::ui::PermissionCardSnapshot {
            prompt_id: uuid::Uuid::from_u128(7),
            name: "edit_file".into(),
            summary: path.into(),
            preview: Some(preview),
            can_allow_session: false,
            can_guide: true,
            grant_label: None,
        }));
        pending.draw().unwrap();

        let mut view = TuiView::headless_for_test(width, 24);
        view.set_theme(theme);
        view.apply_event(&SessionEvent::ToolStarted {
            call_id: "e".into(),
            name: "edit_file".into(),
            summary: path.into(),
            display: None,
        });
        view.apply_event(&SessionEvent::ToolFinished {
            call_id: "e".into(),
            name: "edit_file".into(),
            summary: path.into(),
            ok: true,
            outcome: InvocationOutcome::Succeeded,
            preview: String::new(),
            preview_truncated: false,
            display: Some(display.clone()),
        });
        view.draw().unwrap();
        for digits in ["400", "500"] {
            let pending_digit = cell_of_text(&pending, find_row(&pending, digits).unwrap(), digits);
            assert!(!pending_digit.modifier.contains(Modifier::UNDERLINED));
            let y = find_row(&view, digits).unwrap();
            let digit = cell_of_text(&view, y, digits);
            let adjacent = cell_of_text(&view, y, ">=");
            let rail = cell_of_text(&view, y, "│");
            let right = view.geometry.transcript_area.right() - 1;
            if continuation {
                let first = cell_of_text(&view, y - 1, "threshold");
                let colors = theme.colors();
                let wash = if digits == "400" {
                    colors.diff_delete_bg
                } else {
                    colors.diff_insert_bg
                };
                assert_eq!(first.bg, rgb(wash));
                assert_eq!(adjacent.bg, first.bg);
            }
            assert_eq!(adjacent.bg, view.test_backend().buffer()[(right, y)].bg);
            assert_ne!(rail.bg, adjacent.bg);
            assert_eq!(digit.fg, pending_digit.fg);
            assert_ne!(digit.bg, adjacent.bg);
            assert!(digit.modifier.contains(Modifier::UNDERLINED));
        }
        let y = find_row(&view, "500").unwrap();
        let x = (0..view.width)
            .find(|&x| view.test_backend().buffer()[(x, y)].symbol() == "5")
            .unwrap();
        view.handle_crossterm(mouse_down(x, y));
        view.handle_crossterm(mouse_drag(x + 2, y));
        view.draw().unwrap();
        assert!(view.test_backend().buffer()[(x, y)]
            .modifier
            .contains(Modifier::REVERSED));
    }
}
