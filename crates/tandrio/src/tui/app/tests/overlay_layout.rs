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
                    .map(|i| (format!("key-{i}"), "value".into()))
                    .collect(),
            },
        ),
        (OverlayKind::Agents, OverlayOpen::Agents),
        (
            OverlayKind::Model,
            OverlayOpen::Model {
                current: model.current,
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
            OverlayKind::Fork,
            OverlayOpen::Fork {
                title: Some("Branch".into()),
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
fn display_compact_modal_keeps_its_reserved_toast_row_visible() {
    for (width, height) in [(20, 6), (80, 6), (80, 12)] {
        for open in [
            OverlayOpen::Help {
                session_id: "toast".into(),
            },
            OverlayOpen::Copy {
                items: vec!["reply".into()],
            },
        ] {
            let mut v = TuiView::headless_for_test(width, height);
            v.overlay(OverlayCommand::Open(open));
            v.toast("modal notice", Duration::from_secs(60), ToastKind::Info);
            v.draw().unwrap();
            assert!(
                buffer_row(&v, height - 1).contains("modal notice"),
                "reserved modal toast missing at {width}x{height}\n{}",
                v.test_backend()
            );
        }
    }
}
