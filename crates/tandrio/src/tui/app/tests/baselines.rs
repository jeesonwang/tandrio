//! Characterization of the current screen, including known layout limitations.
//! See tests/fixtures/tui/README.md before changing an expected frame.

pub(super) mod approval_layout;

use super::rail::{resize_view, running_agent};
use super::*;
use crate::ui::{PermissionAction, PermissionCardSnapshot};
use std::fmt::Write;
use tools::{PermissionPreview, TodoItem, TodoStatus, ToolDisplayData};

const SIZES: [(u16, u16); 6] = [(40, 12), (55, 14), (77, 24), (78, 24), (80, 24), (120, 36)];

fn view(width: u16, height: u16) -> TuiView {
    let mut v = TuiView::headless_for_test(width, height);
    v.set_show_timestamps(ShowTimestamps::Off);
    v.set_model("Qwen3-Coder-30B-A3B-Instruct");
    v.set_context_window(Some(131_072));
    v.used_tokens = Some(7_000);
    // No home-directory expansion, filesystem scans or Git background worker.
    v.cwd_disp = "/work/projects/tandrio".into();
    v
}

fn baseline(v: &TuiView, scene: &str) {
    assert_eq!(
        *v.test_backend().buffer().area(),
        Rect::new(0, 0, v.width, v.height)
    );
    let name = format!("{scene}-{}x{}.txt", v.width, v.height);
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/tui")
        .join(&name);
    assert_no_horizontal_overflow(v);
    let mut actual = String::new();
    for y in 0..v.height {
        // Keep blank rows and leading spaces. Skip continuation cells of wide glyphs.
        writeln!(
            actual,
            "{:02}|{}",
            y + 1,
            visual_buffer_row(v, y).trim_end()
        )
        .unwrap();
    }
    if std::env::var("UPDATE_TUI_BASELINES").as_deref() == Ok("1") {
        std::fs::write(&path, actual).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
    let expected = expected.replace("\r\n", "\n");
    if actual != expected {
        panic!("{name}\n--- expected ---\n{expected}--- actual ---\n{actual}");
    }
}

fn todos(v: &mut TuiView) {
    let items = [
        ("检查项目结构", TodoStatus::Completed),
        ("提取问候语函数", TodoStatus::InProgress),
        ("补充单元测试", TodoStatus::Pending),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, (content, status))| TodoItem {
        id: i.to_string(),
        content: content.into(),
        status,
    })
    .collect();
    v.apply_event(&SessionEvent::TodosUpdated {
        items,
        prompt_text: String::new(),
        generation: 1,
    });
}

#[test]
fn records_5b_resize_round_trip() {
    let mut v = view(80, 24);
    v.set_subagents(&[running_agent("Inspect tests")]);
    let path = "src/http/retry.rs";
    let mut display = view_edit_display(path, "first");
    let ToolDisplayData::Edit(edit) = &mut display else {
        unreachable!()
    };
    edit.hunks[0]
        .lines
        .extend((2..=120).map(|n| tools::DiffLine {
            old_line: Some(n),
            new_line: Some(n),
            kind: tools::DiffLineKind::Context,
            text: if n == 31 {
                "中文".repeat(35)
            } else {
                format!("source_{n}")
            },
        }));
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "edit".into(),
        name: "edit_file".into(),
        summary: path.into(),
        display: None,
    });
    v.apply_event(&SessionEvent::ToolFinished {
        call_id: "edit".into(),
        name: "edit_file".into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: path.into(),
        preview: String::new(),
        preview_truncated: false,
        display: Some(display),
    });
    v.draw().unwrap();
    let id = tool_id(&v, "edit");
    let selected_target = Some(InteractionTarget::Member(id));
    v.focus = Focus::Scrollback;
    v.selection = selected_target;
    v.follow = false;
    v.seen_revision = v.transcript.content_revision();
    v.scroll = v
        .scrollback
        .visible_painted(0, v.scrollback.total_lines())
        .iter()
        .position(|line| line.visual_text().ends_with("source_42"))
        .unwrap();
    v.anchor = v.scrollback.anchor_at(v.scroll);
    let offset = |v: &TuiView| {
        let anchor = v.scrollback.anchor_at(v.scroll).unwrap();
        assert_eq!(anchor.entry_id(), id);
        let AnchorPoint::Content {
            region: crate::tui::ContentRegion::ToolDisplay,
            source_offset,
        } = anchor.point
        else {
            panic!("{anchor:?}")
        };
        source_offset
    };
    let pinned_source_offset = offset(&v);
    for (w, h) in SIZES.into_iter().chain(SIZES.into_iter().rev()) {
        resize_view(&mut v, w, h);
        assert_no_horizontal_overflow(&v);
        assert_eq!(v.selection, selected_target);
        assert!(!v.follow);
        let restored_source_offset = offset(&v);
        assert_eq!(restored_source_offset, pinned_source_offset);
        let net_width = v.geometry.transcript_area.width;
        assert_eq!(net_width < v.geometry.footer_area.width, w >= 78);
        let expected_gutter = if net_width >= 64 {
            "│  42  42   "
        } else {
            "│  42   "
        };
        let row = v.scrollback.visible_painted(v.scroll, 1)[0].visual_text();
        let actual_gutter = row.strip_suffix("source_42").unwrap();
        assert_eq!(actual_gutter, expected_gutter);
        assert!(buffer_has(&v, &row));
    }
    for (key, expanded) in [(KeyCode::Left, false), (KeyCode::Right, true)] {
        v.handle_crossterm(key_code(key));
        v.draw().unwrap();
        assert_no_horizontal_overflow(&v);
        assert_eq!(v.selection, selected_target);
        assert_eq!(painted_has(&v, "source_42"), expanded);
        assert!(!v.follow);
    }
}

#[test]
fn selected_command_and_user_timestamp_have_readable_contrast() {
    let mut v = view(100, 28);
    v.set_show_timestamps(ShowTimestamps::On);
    v.echo_user("original prompt");
    v.handle_crossterm(key('/'));
    for theme in [
        ThemePreference::Oscura,
        ThemePreference::Terminal,
        ThemePreference::Paper,
        ThemePreference::NeonPink,
        ThemePreference::KittyPink,
    ] {
        v.set_theme(theme);
        v.draw().unwrap();
        let colors = theme.colors();
        for (row, text, bg) in [
            ("/help", "Browse commands", colors.slash_sel),
            ("original prompt", ":", colors.user_bg),
        ] {
            let cell = cell_of_text(&v, find_row(&v, row).unwrap(), text);
            assert_eq!(cell.bg, rgb(bg));
            let Color::Rgb(r, g, b) = cell.fg else {
                panic!("missing {text} foreground in {theme:?}");
            };
            crate::tui::theme::assert_readable_contrast(theme, (r, g, b), bg);
        }
        let new = find_row(&v, "/new").unwrap();
        assert_eq!(fg_of_text(&v, new, "Start a new"), rgb(colors.dim));
    }
}

#[test]
fn idle_commands_and_model_picker() {
    let mut v = view(80, 24);
    v.draw().unwrap();
    baseline(&v, "idle");
    v.handle_crossterm(key('/'));
    resize_view(&mut v, 40, 12);
    baseline(&v, "commands");
    v.handle_crossterm(key_code(KeyCode::Esc));
    assert_eq!(v.input_text(), "/");
    v.clear_input();
    let model = sample_model_overlay();
    v.set_model(&model.current);
    v.overlay(OverlayCommand::Open(OverlayOpen::Model {
        current: model.current,
        small: None,
        entries: model.entries,
    }));
    v.draw().unwrap();
    v.handle_crossterm(key_code(KeyCode::Down));
    resize_view(&mut v, 55, 14);
    baseline(&v, "model");
    assert_eq!(v.overlays.model.as_ref().unwrap().selected, 1);
    v.handle_crossterm(key_code(KeyCode::Esc));
    assert!(!v.modal_overlay_open());
}

pub(super) fn completed_reply_with_todos() -> TuiView {
    let mut v = view(120, 36);
    let start = Instant::now();
    v.echo_user("规划任务");
    todos(&mut v);
    let reply = concat!(
        "入口位于 src/main.rs。提取问候语函数便于测试。\n\n",
        "```rust\nfn greet(name: &str) -> String {\n    format!(\"Hello, {name}!\")\n}\n```\n\n",
        "- 空输入使用默认值。\n- 运行 cargo test。",
    );
    // Supply the two instants explicitly so the Worked row never depends on CPU load.
    v.transcript.begin_turn(start);
    v.transcript.apply_event(
        &SessionEvent::TextDelta { text: reply.into() },
        Local::now(),
        start,
    );
    v.transcript.apply_event(
        &SessionEvent::TurnEnded {
            prompt_id: "turn".into(),
            report: None,
            outcome: shell::TurnOutcome::Completed {
                final_text: reply.into(),
            },
        },
        Local::now(),
        start + Duration::from_secs(2),
    );
    v
}

#[test]
fn rail7c_layout_round_trip() {
    let mut v = completed_reply_with_todos();
    let draft = "draft";
    v.set_input(draft);
    for (width, height) in SIZES.into_iter().chain(SIZES.into_iter().rev().skip(1)) {
        resize_view(&mut v, width, height);
        assert_no_horizontal_overflow(&v);
        assert_eq!(v.input.buffer(), draft);
        assert!(matches!(v.focus, Focus::Input));
        assert_eq!(!v.geometry.rail_area.is_empty(), width >= 78);
        let area = v.geometry.todo_list_area;
        if width <= 55 {
            assert_eq!(area.height, 1);
            assert_eq!(v.todo_scroll, 1);
            let buf = v.test_backend().buffer();
            let mut x = area.x;
            let mut row = String::new();
            while x < area.right() {
                let symbol = buf[(x, area.y)].symbol();
                row.push_str(symbol);
                x += symbol.width().max(1) as u16;
            }
            assert!(
                row.starts_with("▶ 提取问候语函数") && row.ends_with(" Todos 1/3"),
                "{row:?}"
            );
        } else {
            assert_eq!(area.height, 5);
            assert_eq!(v.todo_scroll, 0);
            assert!(buffer_row_in(&v, area, area.y).contains("≡ Todos 1/3"));
        }
    }
    for height in [6, 7] {
        resize_view(&mut v, 20, height);
        assert_no_horizontal_overflow(&v);
        assert_eq!(v.input.buffer(), draft);
        assert_eq!(v.test_backend().buffer().area().height, height);
        let area = v.geometry.todo_list_area;
        assert!(area.height <= 1);
        if !area.is_empty() {
            assert!(buffer_row_in(&v, area, area.y).ends_with("Todos 1/3"));
        }
    }
    // Zero-height frames skip painting and retain the previous geometry.
    resize_view(&mut v, 20, 0);
    assert!(v.test_backend().buffer().content.is_empty());
    resize_view(&mut v, 78, 24);
    assert_eq!(v.input.buffer(), draft);
    assert_eq!(v.geometry.todo_list_area.height, 5);
    v.clear_todos();
    v.draw().unwrap();
    assert!(v.geometry.todo_list_area.is_empty());
    assert!(!buffer_has(&v, "Todos"));
}

#[test]
fn rail7c_retry_stays_manual() {
    let toggle = || key_mod(KeyCode::Char('t'), KeyModifiers::CONTROL);
    let mut v = completed_reply_with_todos();
    resize_view(&mut v, 55, 11);
    let draft = "one\ntwo\nthree\nfour\nfive";
    v.set_input(draft);
    v.draw().unwrap();
    v.handle_crossterm(toggle());
    v.draw().unwrap();
    assert!(
        buffer_has(&v, "Resize to expand todos"),
        "{}",
        v.test_backend()
    );
    assert!(v.todo_expanded_for_reply.is_none());
    resize_view(&mut v, 55, 14);
    assert_eq!(v.geometry.todo_list_area.height, 1);
    assert_eq!(v.input.buffer(), draft);
    v.clear_input();
    v.draw().unwrap();
    assert_eq!(v.geometry.todo_list_area.height, 1);
    v.handle_crossterm(toggle());
    v.draw().unwrap();
    assert!(v.geometry.todo_list_area.height >= 3);
}

#[test]
fn compact_todos_stay_in_place_across_focus_and_command_changes() {
    let mut v = completed_reply_with_todos();
    resize_view(&mut v, 55, 14);
    let area = v.geometry.todo_list_area;
    assert_eq!(area.height, 1);
    for event in [key_code(KeyCode::Tab), key_code(KeyCode::Tab), key('/')] {
        v.handle_crossterm(event);
        v.draw().unwrap();
        assert_eq!(v.geometry.todo_list_area, area, "{}", v.test_backend());
    }
    assert!(v.slash_card_open());
}

#[test]
fn todo_expansion_under_layout_pressure_is_not_deferred() {
    let toggle = || key_mod(KeyCode::Char('t'), KeyModifiers::CONTROL);
    for (folded, queued) in [(false, false), (true, false), (false, true)] {
        let mut v = completed_reply_with_todos();
        resize_view(&mut v, 55, 14);
        if folded {
            v.handle_crossterm(toggle());
            v.draw().unwrap();
            v.handle_crossterm(toggle());
            v.draw().unwrap();
            assert!(v.todo_hidden);
        }
        let draft = if queued {
            seed_two_queued(&mut v);
            "one\ntwo\nthree\nfour"
        } else {
            "one\ntwo\nthree\nfour\nfive"
        };
        v.set_input(draft);
        v.draw().unwrap();
        assert_eq!(v.geometry.todo_list_area.height, 1, "{}", v.test_backend());
        v.handle_crossterm(toggle());
        v.draw().unwrap();
        assert!(
            buffer_has(&v, "Resize to expand todos"),
            "{}",
            v.test_backend()
        );
        assert_eq!(v.input_text(), draft);
        assert_eq!(v.todo_hidden, folded);
        assert!(v.todo_expanded_for_reply.is_none());
        v.clear_input();
        v.set_queue(&PromptQueueView::default());
        v.tick(Instant::now() + Duration::from_secs(4));
        v.draw().unwrap();
        assert_eq!(v.geometry.todo_list_area.height, 1, "{}", v.test_backend());
        assert!(buffer_has(&v, "cargo test"));
        v.handle_crossterm(toggle());
        v.draw().unwrap();
        assert_eq!(v.geometry.todo_list_area.height, 5);
    }
}

#[test]
fn todo_expansion_can_retry_immediately_after_clearing_the_draft() {
    let toggle = || key_mod(KeyCode::Char('t'), KeyModifiers::CONTROL);
    for folded in [false, true] {
        let mut v = completed_reply_with_todos();
        resize_view(&mut v, 55, 11);
        if folded {
            v.handle_crossterm(toggle());
            v.draw().unwrap();
            assert_eq!(v.geometry.todo_list_area.height, 3);
            v.handle_crossterm(toggle());
            v.draw().unwrap();
        }
        v.set_input("one\ntwo");
        v.draw().unwrap();
        v.handle_crossterm(toggle());
        v.draw().unwrap();
        assert!(buffer_has(&v, "Resize to expand todos"));
        assert_eq!(v.todo_hidden, folded);
        v.clear_input();
        v.draw().unwrap();
        assert!(buffer_has(&v, "Resize to expand todos"));
        v.handle_crossterm(toggle());
        v.draw().unwrap();
        assert_eq!(v.geometry.todo_list_area.height, 3, "{}", v.test_backend());
        assert!(!v.todo_hidden);
        assert!(v.toast.is_none());
    }
}

#[test]
fn todo_retries_keep_the_original_hint_deadline_and_other_notices() {
    let toggle = || key_mod(KeyCode::Char('t'), KeyModifiers::CONTROL);
    let mut v = completed_reply_with_todos();
    resize_view(&mut v, 55, 11);
    v.set_input("one\ntwo");
    v.draw().unwrap();
    v.handle_crossterm(toggle());
    v.draw().unwrap();
    let deadline = v.toast.as_ref().unwrap().until;
    v.handle_crossterm(toggle());
    v.draw().unwrap();
    assert_eq!(v.toast.as_ref().unwrap().until, deadline);
    assert_eq!(v.input_text(), "one\ntwo");
    v.clear_input();
    for kind in [ToastKind::Info, ToastKind::Danger] {
        v.show_toast("Keep this notice", Duration::from_secs(5), kind);
        v.draw().unwrap();
        v.handle_crossterm(toggle());
        v.draw().unwrap();
        assert!(buffer_has(&v, "Keep this notice"), "{}", v.test_backend());
        assert!(v.todo_expanded_for_reply.is_none());
    }
}

#[test]
fn todo_expansion_hint_expires_when_the_list_opens_or_disappears() {
    for (width, height) in [(120, 36), (55, 24), (55, 11)] {
        let mut v = completed_reply_with_todos();
        resize_view(&mut v, 55, 11);
        v.set_input("one\ntwo");
        v.draw().unwrap();
        v.handle_crossterm(key_mod(KeyCode::Char('t'), KeyModifiers::CONTROL));
        v.draw().unwrap();
        assert!(buffer_has(&v, "Resize to expand todos"));
        if height == 11 {
            v.clear_todos();
            v.draw().unwrap();
            assert!(v.geometry.todo_list_area.is_empty());
        } else {
            resize_view(&mut v, width, height);
            assert!(
                v.geometry.todo_list_area.height >= 3,
                "{}",
                v.test_backend()
            );
        }
        assert!(
            !buffer_has(&v, "Resize to expand todos"),
            "{}",
            v.test_backend()
        );
        assert!(v.toast.is_none());
        assert_eq!(v.input_text(), "one\ntwo");
        v.show_toast("Keep error", Duration::from_secs(5), ToastKind::Danger);
        resize_view(&mut v, 80, 24);
        assert!(buffer_has(&v, "Keep error"));
    }
}

#[test]
fn completed_reply_with_todos_across_the_rail_breakpoint() {
    let mut v = completed_reply_with_todos();
    for (width, height) in [(78, 24), (77, 24), (40, 12), (55, 14)] {
        resize_view(&mut v, width, height);
        assert!(!buffer_has(&v, "Ctrl+C stop"));
        assert!(buffer_has(&v, "cargo test"), "{}", v.test_backend());
        assert!(buffer_has(&v, "Todos 1/3"), "{}", v.test_backend());
        assert!(!v.todo_hidden);
        baseline(&v, "todos");
    }
    assert!(find_visual_row(&v, "空输入使用默认值").is_some());
    let area = v.geometry.todo_list_area;
    v.handle_crossterm(mouse_scroll(MouseEventKind::ScrollDown, area.x, area.y));
    v.draw().unwrap();
    assert!(
        find_visual_row(&v, "补充单元测试").is_some(),
        "{}",
        v.test_backend()
    );
    v.handle_crossterm(key_mod(KeyCode::Char('t'), KeyModifiers::CONTROL));
    v.draw().unwrap();
    assert_eq!(v.geometry.todo_list_area.height, 5, "{}", v.test_backend());
    for text in ["检查项目结构", "提取问候语函数", "补充单元测试"] {
        assert!(find_visual_row(&v, text).is_some());
    }
    v.handle_crossterm(key_mod(KeyCode::Char('t'), KeyModifiers::CONTROL));
    v.draw().unwrap();
    assert!(v.todo_hidden);
    baseline(&v, "todos-folded");
    assert!(buffer_has(&v, "cargo test"));
    v.handle_crossterm(key_mod(KeyCode::Char('t'), KeyModifiers::CONTROL));
    v.draw().unwrap();
    assert!(!v.todo_hidden);
    assert_eq!(v.geometry.todo_list_area.height, 5);
    resize_view(&mut v, 77, 24);
    assert_eq!(v.geometry.todo_list_area.height, 5);
    assert!(find_visual_row(&v, "检查项目结构").is_some());
    resize_view(&mut v, 120, 36);
    assert!(buffer_has(&v, "fn greet"));
    assert!(buffer_has(&v, "cargo test"));

    // An explicit expansion must not crowd the next completed response out.
    resize_view(&mut v, 55, 14);
    v.echo_user("Next step?");
    v.begin_turn();
    v.apply_event(&SessionEvent::TextDelta {
        text: "Check the result".into(),
    });
    v.apply_event(&SessionEvent::TurnEnded {
        prompt_id: "next".into(),
        report: None,
        outcome: shell::TurnOutcome::Completed {
            final_text: "Check the result".into(),
        },
    });
    v.draw().unwrap();
    assert_eq!(v.geometry.todo_list_area.height, 1);
    assert!(buffer_has(&v, "Check the result"));
}

fn assert_project_status_row(v: &TuiView) {
    let w = v.width;
    if w >= 39 {
        assert!(v.geometry.footer_area.height >= 2, "width {w}");
    }
    if v.geometry.footer_area.height < 2 {
        assert_eq!(v.geometry.footer_area.height, 1);
        assert_eq!(footer_row(v), v.geometry.footer_area.y);
        return;
    }
    let row = visual_buffer_row(v, status_footer_row(v));
    match w {
        39 => assert_eq!(row.trim_end(), " Qwen3-Coder-30B-… · 7K/131K · tandrio"),
        40 => assert_eq!(row.trim_end(), "  Qwen3-Coder-30B… · 7K/131K · tandrio"),
        55 => assert_eq!(
            row.trim_end(),
            "  Qwen3-Coder-30B-A3B-Instruct · 7K / 131K · tandrio"
        ),
        77.. => assert_eq!(
            row.trim_end(),
            "  Qwen3-Coder-30B-A3B-Instruct · 7K / 131K · /work/projects/tandrio"
        ),
        _ => assert!(row.trim_end().width() <= usize::from(w)),
    }
}

#[test]
fn project_status_initial_40_columns() {
    let mut v = view(40, 12);
    v.draw().unwrap();
    assert_project_status_row(&v);
}

#[test]
fn project_status_initial_55_columns() {
    let mut v = view(55, 14);
    v.draw().unwrap();
    assert_project_status_row(&v);
}

#[test]
fn project_status_resize_round_trip() {
    let draft = "补充测试";
    let prepare = |v: &mut TuiView| {
        todos(v);
        v.handle_crossterm(Event::Paste(draft.into()));
    };
    let mut v = view(80, 24);
    prepare(&mut v);
    v.draw().unwrap();
    let sizes = [
        (20, 6),
        (39, 12),
        (40, 12),
        (55, 14),
        (77, 24),
        (78, 24),
        (80, 24),
        (120, 36),
    ];
    for (w, h) in sizes.into_iter().chain(sizes.into_iter().rev().skip(1)) {
        resize_view(&mut v, w, h);
        let mut control = view(w, h);
        control.cwd_disp.clear();
        prepare(&mut control);
        control.draw().unwrap();

        assert_no_horizontal_overflow(&v);
        assert_eq!(v.geometry.input_area, control.geometry.input_area);
        assert_eq!(v.geometry.footer_area, control.geometry.footer_area);
        assert_eq!(v.geometry.transcript_area, control.geometry.transcript_area);
        assert_eq!(v.geometry.rail_area, control.geometry.rail_area);
        assert_eq!(v.geometry.rail_area.width > 0, w >= 78);
        assert_eq!(
            buffer_row(&v, footer_row(&v)),
            buffer_row(&control, footer_row(&control))
        );
        assert_eq!(v.cwd_disp, "/work/projects/tandrio");
        assert_eq!(v.input_text(), draft);
        let inner = v.geometry.input_area.inner(Margin::new(1, 1));
        let y = find_visual_row(&v, draft).expect("draft line");
        v.test_backend_mut()
            .assert_cursor_position(Position::new(inner.x + 2 + draft.width() as u16, y));
        assert_project_status_row(&v);
    }
}

#[test]
fn streaming_queue_and_agent_keep_the_draft_across_resizes() {
    let mut v = view(80, 24);
    let start = Instant::now();
    v.echo_user("Review the patch");
    v.begin_turn();
    v.apply_event(&SessionEvent::TextDelta {
        text: "Checking ".into(),
    });
    v.set_subagents(&[running_agent("Inspect tests")]);
    seed_two_queued(&mut v);
    let draft = "read src/main.rs\n补充测试";
    v.handle_crossterm(Event::Paste(draft.into()));
    v.draw_frame(start).unwrap();
    baseline(&v, "streaming");
    for (width, height) in SIZES {
        resize_view(&mut v, width, height);
        assert_eq!(v.input_text(), draft);
        assert_no_horizontal_overflow(&v);
        let inner = v.geometry.input_area.inner(Margin::new(1, 1));
        let y = find_visual_row(&v, "补充测试").expect("last draft line");
        // Two columns for the prompt gutter, then four double-width glyphs.
        v.test_backend_mut()
            .assert_cursor_position(Position::new(inner.x + 10, y));
    }
    v.apply_event(&SessionEvent::TextDelta {
        text: "the diff.".into(),
    });
    v.draw().unwrap();
    assert!(buffer_has(&v, "Checking the diff."));
    assert!(buffer_has(&v, "Inspect tests"));
    assert!(buffer_has(&v, "Ctrl+C stop"));
    assert_eq!(
        v.handle_crossterm(key_mod(KeyCode::Char('q'), KeyModifiers::CONTROL)),
        Some(InputEvent::QueueSubmit)
    );
    assert!(matches!(
        v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Some(InputEvent::CtrlC { .. })
    ));
}

fn approval(tool: &str, session: bool) -> PermissionCardSnapshot {
    let (mut preview, scope) = match tool {
        "edit_file" => (
            edit_permission_preview("src/main.rs"),
            "edit_file src/main.rs",
        ),
        "bash" => {
            let command = "printf approval-probe";
            let mut preview = PermissionPreview::new("command", "Check output");
            preview.display = Some(ToolDisplayData::Execute(tools::ExecuteDisplay {
                command: command.into(),
                task_id: None,
                terminal_id: None,
            }));
            (preview, command)
        }
        _ => unreachable!(),
    };
    if !session {
        preview.requirement = tools::PermissionRequirement::CallOnly;
        preview.classifier_reason =
            Some("workspace is not trusted; once-only confirmation required".into());
    }
    PermissionCardSnapshot {
        prompt_id: uuid::Uuid::from_u128(7),
        name: tool.into(),
        summary: preview.summary.clone(),
        preview: Some(preview),
        can_allow_session: session,
        can_guide: true,
        grant_label: session.then(|| scope.to_owned()),
    }
}

fn session_edit(path: &str) -> PermissionCardSnapshot {
    let mut card = approval("edit_file", true);
    card.preview = Some(edit_permission_preview(path));
    card.summary = path.into();
    // PermissionCardSnapshot carries the formatted session grant label.
    card.grant_label = Some(format!(
        "edit_file {}",
        tools::terminal_file_path(None, path)
    ));
    card
}

pub(super) fn long_edit_review() -> TuiView {
    edit_review_with_lines(approval("edit_file", false))
}

fn add_edit_lines(card: &mut PermissionCardSnapshot) {
    let Some(ToolDisplayData::Edit(edit)) = card.preview.as_mut().unwrap().display.as_mut() else {
        unreachable!();
    };
    edit.additions = 24;
    edit.hunks[0]
        .lines
        .extend((2..=24).map(|i| tools::DiffLine {
            old_line: None,
            new_line: Some(i),
            kind: tools::DiffLineKind::Insert,
            text: format!("added_line_{i:02}"),
        }));
}

fn edit_review_with_lines(mut card: PermissionCardSnapshot) -> TuiView {
    let mut v = view(80, 24);
    v.echo_user("Review the replacement");
    v.begin_turn();
    add_edit_lines(&mut card);
    v.set_permission_card(Some(&card));
    v.draw().unwrap();
    v
}

#[test]
fn edit_review_scrolls_one_line_from_the_followed_bottom() {
    let mut v = long_edit_review();
    let bottom = v.scroll;
    assert!(v.follow && buffer_has(&v, "added_line_24"));
    for (event, back) in [
        (key_code(KeyCode::Up), 1),
        (key('k'), 2),
        (key('j'), 1),
        (key_code(KeyCode::Down), 0),
        (key('k'), 1),
    ] {
        assert_eq!(v.handle_crossterm(event), None);
        v.draw().unwrap();
        assert_eq!(v.scroll, bottom - back, "{}", v.test_backend());
        assert_eq!(v.follow, back == 0);
        let last = v.geometry.transcript_area.bottom() - 1;
        assert!(buffer_row(&v, last).contains(&format!("added_line_{}", 24 - back)));
        assert_eq!(v.permission.as_ref().unwrap().selected, 0);
    }
}

#[test]
fn edit_review_distinguishes_a_literal_final_question_mark_from_the_prompt() {
    let prefix = "r".repeat(46);
    for suffix in ["", "?"] {
        let path = format!("{prefix}{suffix}");
        let mut v = edit_review_with_lines(session_edit(&path));
        resize_view(&mut v, 55, 14);
        assert!(card_has(&v, &prefix));
        assert_permission_action(&mut v, key('y'), PermissionAction::AllowOnce);
        if !suffix.is_empty() {
            if !card_has(&v, "u{3f}") {
                v.handle_crossterm(key_code(KeyCode::PageDown));
                assert_eq!(v.handle_crossterm(key('y')), None);
                v.draw().unwrap();
            }
            assert!(card_has(&v, "u{3f}"), "{}", v.test_backend());
        } else {
            assert!(!card_has(&v, "u{3f}"));
        }
        assert!(card_has(&v, "(●) 1. Allow once"));
    }
}

#[test]
fn edit_review_keeps_invisible_filename_characters_out_of_terminal_control_flow() {
    for (path, expected) in [
        ("A\rB.txt", r"A\rB.txt"),
        ("A\nB.txt", r"A\nB.txt"),
        ("A\tB.txt", r"A\tB.txt"),
        ("A\u{a0}B.txt", r"A\u{a0}B.txt"),
        ("A\u{200b}B.txt", r"A\u{200b}B.txt"),
        ("A\u{200c}B.txt", r"A\u{200c}B.txt"),
        ("A\u{200d}B.txt", r"A\u{200d}B.txt"),
        ("A\u{fe0f}B.txt", r"A\u{fe0f}B.txt"),
        ("A\u{202e}B.txt", r"A\u{202e}B.txt"),
        ("A\u{2066}B.txt", r"A\u{2066}B.txt"),
        ("A\u{feff}B.txt", r"A\u{feff}B.txt"),
        ("A B.txt", "A B.txt"),
        ("AB.txt", "AB.txt"),
        #[cfg(unix)]
        (r"A\B.txt", r"A\\B.txt"),
        #[cfg(unix)]
        (r"A\u{200b}B.txt", r"A\\u{200b}B.txt"),
        ("A/B.txt", "A/B.txt"),
    ] {
        let mut v = view(80, 30);
        v.set_permission_preview("edit_file", &edit_permission_preview(path));
        v.draw().unwrap();
        assert!(
            card_has(&v, &format!("{expected}  ·  Not applied")),
            "{path:?}: {}",
            v.test_backend()
        );
        assert!(
            buffer_has(&v, &format!("Edit  {expected}")),
            "{}",
            v.test_backend()
        );
        let (_, lines) = permission_overlay::selectable_lines(&v).unwrap();
        let omissions = v.painted_approval_omissions();
        assert!(lines
            .iter()
            .enumerate()
            .any(|(i, line)| line
                .as_ref()
                .is_some_and(
                    |line| line.text.strip_prefix(expected) == Some("  ·  Not applied")
                        && omissions[i].contains(&(expected.len()..line.text.len()))
                )));
    }
}

#[test]
fn wrapped_edit_paths_keep_spaces_visible_before_approval() {
    let prefix = "x".repeat(47);
    let trailing = format!("{}␠", "x".repeat(46));
    for (path, expected) in [
        (format!("{prefix}Z"), vec![&prefix, "Z"]),
        (format!("{prefix} Z"), vec![&prefix, "␠Z"]),
        (format!("{prefix}␠Z"), vec![&prefix, r"\u{2420}Z"]),
        (format!("{prefix}  Z"), vec![&prefix, "␠␠Z"]),
        (format!("{} Z", "x".repeat(46)), vec![&trailing, "Z"]),
        (
            format!("项目  资料/日报/{prefix} 中文"),
            vec!["项目  资料/日报/", &prefix, "␠中文"],
        ),
    ] {
        let mut v = edit_review_with_lines(session_edit(&path));
        resize_view(&mut v, 55, 14);
        let mut index = 0;
        for _ in 0..8 {
            let (area, lines) = permission_overlay::selectable_lines(&v).unwrap();
            let layout = v.geometry.card_layout.as_ref().unwrap();
            for (offset, y) in (layout.body.y..layout.body.bottom()).enumerate() {
                if layout.visible_body.start + offset != index || index >= expected.len() {
                    continue;
                }
                let row = expected[index];
                assert!(
                    visual_buffer_row(&v, y).contains(row),
                    "{path}: {}",
                    v.test_backend()
                );
                let line = lines[usize::from(y - area.y)].as_ref().unwrap();
                assert_eq!(line.text, row.replace('␠', " "));
                if index > 0 {
                    assert_eq!(line.joiner, SelectionJoiner::Empty);
                }
                index += 1;
            }
            assert_no_horizontal_overflow(&v);
            if index == expected.len() {
                break;
            }
            assert_permission_action(&mut v, key('y'), PermissionAction::AllowOnce);
            v.handle_crossterm(key_code(KeyCode::PageDown));
            assert_eq!(v.handle_crossterm(key('a')), None);
            v.draw().unwrap();
        }
        assert_eq!(index, expected.len());
        assert!(card_has(&v, "(●) 1. Allow once"));
    }
}

#[test]
fn edit_path_stays_pageable_and_actionable_after_reflow() {
    let name = format!("{}Z", "x".repeat(47));
    let path = format!("{}/{name}", "d".repeat(30));
    let card = session_edit(&path);
    for resize_event in [true, false] {
        let mut v = view(28, 17);
        v.echo_user("Review the edit");
        v.begin_turn();
        v.set_permission_card(Some(&card));
        v.draw().unwrap();
        for _ in 0..2 {
            if card_has(&v, "dddd/") {
                break;
            }
            v.handle_crossterm(key_code(KeyCode::PageDown));
            v.draw().unwrap();
        }
        assert!(card_has(&v, "dddd/"), "{}", v.test_backend());
        if resize_event {
            resize_view(&mut v, 55, 14);
        } else {
            v.test_backend_mut().resize(55, 14);
            v.draw().unwrap();
        }
        assert!(card_has(&v, "(●) 1. Allow once"));
        assert_permission_action(&mut v, key_enter(), PermissionAction::AllowOnce);
        assert_permission_action(&mut v, key('a'), PermissionAction::AllowSession);
        // Repeated PageDown is not limited to the prefix painted so far.
        for _ in 0..2 {
            v.handle_crossterm(key_code(KeyCode::PageDown));
        }
        v.draw().unwrap();
        assert!(card_has(&v, "Z"));
        assert_eq!(
            v.handle_crossterm(key('a')),
            Some(InputEvent::PermissionAction {
                prompt_id: card.prompt_id,
                action: PermissionAction::AllowSession,
            })
        );
    }
}

#[test]
fn edit_review_can_revisit_the_path_without_moving_the_diff() {
    let path = "reports/extra-long-directory-component/another-long-directory-component/before-the-target/one-more-component/project-very-long-path-to-reproducing-the-problem/actual-target-file.txt";
    for mouse in [false, true] {
        let mut v = edit_review_with_lines(session_edit(path));
        resize_view(&mut v, 55, 14);
        let body = v.geometry.card_layout.as_ref().unwrap().body;
        let page = |up: bool| {
            if mouse {
                mouse_scroll(
                    if up {
                        MouseEventKind::ScrollUp
                    } else {
                        MouseEventKind::ScrollDown
                    },
                    body.x,
                    body.y,
                )
            } else {
                key_code(if up {
                    KeyCode::PageUp
                } else {
                    KeyCode::PageDown
                })
            }
        };
        let bottom = v.scroll;
        for _ in 0..8 {
            if card_has(&v, "actual-target-file.txt") {
                break;
            }
            v.handle_crossterm(page(false));
            v.draw().unwrap();
        }
        assert!(
            card_has(&v, "(●) 1. Allow once"),
            "mouse={mouse}: {}",
            v.test_backend()
        );
        assert_eq!(v.scroll, bottom);
        v.handle_crossterm(page(true));
        v.draw().unwrap();
        assert!(
            card_has(
                &v,
                if mouse {
                    "the-problem/"
                } else {
                    "reports/extra-long-directory"
                }
            ),
            "mouse={mouse}: {}",
            v.test_backend()
        );
        assert_eq!(v.scroll, bottom);
        assert_permission_action(&mut v, key('y'), PermissionAction::AllowOnce);
        v.handle_crossterm(page(false));
        assert_eq!(v.handle_crossterm(key('y')), None);
        v.draw().unwrap();
        assert!(card_has(&v, "actual-target-file.txt"));
        assert!(card_has(&v, "(●) 1. Allow once"));
        v.handle_crossterm(key_code(KeyCode::Up));
        v.draw().unwrap();
        assert_eq!(v.scroll, bottom - 1);
        assert!(card_has(&v, "actual-target-file.txt"));
    }
}

#[test]
fn page_up_at_the_start_of_an_edit_path_pages_the_diff_without_approving() {
    let path = format!("reports/{}Z", "x".repeat(47 * 4));
    let mut v = edit_review_with_lines(session_edit(&path));
    resize_view(&mut v, 55, 14);
    let bottom = v.scroll;
    let page = |v: &mut TuiView, code| {
        assert_eq!(v.handle_crossterm(key_code(code)), None);
        v.draw().unwrap();
    };
    page(&mut v, KeyCode::PageDown);
    assert!(card_has(&v, "Z") && card_has(&v, "(●) 1. Allow once"));
    page(&mut v, KeyCode::PageUp);
    assert_eq!(v.scroll, bottom);
    assert!(card_has(&v, "reports/"));
    let step = v.transcript_page_step() as usize;
    assert!(step > 1);
    page(&mut v, KeyCode::PageUp);
    assert_eq!(v.scroll, bottom - step);
    assert!(card_has(&v, "reports/"));
    assert!(card_has(&v, "(●) 1. Allow once"));
    assert_permission_action(&mut v, key('y'), PermissionAction::AllowOnce);
    page(&mut v, KeyCode::PageDown);
    assert_permission_action(&mut v, key('y'), PermissionAction::AllowOnce);
    assert!(card_has(&v, "Z") && card_has(&v, "(●) 1. Allow once"));
    assert_eq!(v.scroll, bottom - step);
    for _ in 0..32 {
        if card_has(&v, "added_line_24") {
            break;
        }
        page(&mut v, KeyCode::PageDown);
        assert_eq!(v.scroll, bottom - step);
    }
    assert!(card_has(&v, "added_line_24"));
    page(&mut v, KeyCode::PageDown);
    assert_eq!(v.scroll, bottom);
}

#[test]
fn long_edit_path_can_be_approved_before_the_filename_page() {
    let path = "reports/extra-long-directory-component/another-long-directory-component/before-the-target/one-more-component/project-very-long-path-to-reproducing-the-problem/actual-target-file.txt";
    for session in [true, false] {
        let mut card = approval("edit_file", session);
        let mut preview = edit_permission_preview(path);
        let original = card.preview.take().unwrap();
        preview.requirement = original.requirement;
        preview.classifier_reason = original.classifier_reason;
        card.summary = preview.summary.clone();
        card.preview = Some(preview);
        card.grant_label = session.then(|| format!("edit_file {path}"));

        let mut v = view(55, 14);
        v.echo_user("Review this edit");
        v.begin_turn();
        v.set_permission_card(Some(&card));
        v.draw().unwrap();
        assert!(!card_has(&v, "actual-target-file.txt"));
        let mut saw_directory = false;
        for _ in 0..12 {
            if card_has(&v, "actual-target-file.txt") {
                break;
            }
            saw_directory |= card_has(&v, "reports/");
            assert!(card_has(&v, "(●) 1. Allow once"), "{}", v.test_backend());
            assert_permission_action(&mut v, key('y'), PermissionAction::AllowOnce);
            if !session {
                assert_eq!(v.handle_crossterm(key('a')), None);
            }
            assert_eq!(v.handle_crossterm(key_code(KeyCode::PageDown)), None);
            assert_eq!(v.handle_crossterm(key('y')), None, "unpainted page");
            v.draw().unwrap();
        }
        assert!(
            saw_directory && card_has(&v, "actual-target-file.txt"),
            "{}",
            v.test_backend()
        );
        assert!(card_has(&v, "(●) 1. Allow once"));
        let (shortcut, action) = if session {
            ('a', PermissionAction::AllowSession)
        } else {
            ('y', PermissionAction::AllowOnce)
        };
        assert_eq!(
            v.handle_crossterm(key(shortcut)),
            Some(InputEvent::PermissionAction {
                prompt_id: card.prompt_id,
                action,
            })
        );
    }
}

#[test]
fn edit_preview_keeps_markdown_keycaps_intact_on_narrow_screens() {
    let keys = "1\u{fe0f}\u{20e3} *\u{fe0f}\u{20e3} #\u{fe0f}\u{20e3}";
    for path in ["README.txt", "README.md"] {
        let mut card = session_edit(path);
        let Some(ToolDisplayData::Edit(edit)) = card.preview.as_mut().unwrap().display.as_mut()
        else {
            unreachable!()
        };
        edit.hunks[0].lines[1].text = keys.into();
        let mut v = view(36, 30);
        v.set_permission_card(Some(&card));
        v.draw().unwrap();
        assert!(
            find_visual_row(&v, &format!("1 + {keys}")).is_some(),
            "{path}\n{}",
            v.test_backend()
        );
    }
}

#[test]
fn root_and_delegated_edit_previews_keep_unicode_sequences_in_diff_text() {
    let text = "👩\u{200d}💻 ❤\u{fe0f} می\u{200c}روم ب\u{200c}ب";
    for delegated in [false, true] {
        let mut card = session_edit("unicode.txt");
        let preview = card.preview.as_mut().unwrap();
        if delegated {
            preview.source_agent_path = Some("/root/worker".into());
        }
        let Some(ToolDisplayData::Edit(edit)) = preview.display.as_mut() else {
            unreachable!()
        };
        edit.hunks[0].lines[1].text = format!("{text}\u{202e}end");
        let mut v = view(100, 36);
        v.set_permission_card(Some(&card));
        v.draw().unwrap();
        assert!(
            find_visual_row(&v, &format!("1 + {text}⟨U+202E⟩end")).is_some(),
            "delegated={delegated}\n{}",
            v.test_backend()
        );
    }
}

#[test]
fn root_and_delegated_edit_previews_preserve_lines_with_control_characters() {
    for delegated in [false, true] {
        let mut card = session_edit("report.rs");
        let preview = card.preview.as_mut().unwrap();
        if delegated {
            preview.source_agent_path = Some("/root/worker".into());
        }
        let Some(ToolDisplayData::Edit(edit)) = preview.display.as_mut() else {
            unreachable!()
        };
        edit.hunks[0].lines[1].text = "head\rtail\tend".into();
        let mut v = view(100, 36);
        v.set_permission_card(Some(&card));
        v.draw().unwrap();
        assert!(buffer_has(&v, "1 + head␍tail␉end"), "{}", v.test_backend());
        assert!(card_has(&v, "report.rs  ·  Not applied"));
        assert!(!buffer_has(&v, "\r"));
        assert!(!buffer_has(&v, "\t"));
    }
}

#[test]
fn delegated_edit_pages_keep_the_diff_and_target_bound_to_the_prompt() {
    let mut card = approval("edit_file", true);
    let preview = card.preview.as_mut().unwrap();
    preview.source_agent_path = Some("/root/worker".into());
    preview.source_session_id = Some("worker-session".into());
    let mut v = view(55, 14);
    v.echo_user("Review a delegated edit");
    v.set_permission_card(Some(&card));
    v.draw().unwrap();
    let mut seen = Vec::new();
    for _ in 0..10 {
        for needle in [
            "src/main.rs  ·  Not applied",
            "Scope: edit_file src/main.rs",
            "Session grant · /root/worker only",
            "1 - old_value",
            "1 + new_value",
        ] {
            if card_has(&v, needle) && !seen.contains(&needle) {
                seen.push(needle);
            }
        }
        assert!(card_has(&v, "(●) 1. Allow once"));
        assert_permission_action(&mut v, key('y'), PermissionAction::AllowOnce);
        if card_has(&v, "1 + new_value") {
            break;
        }
        v.handle_crossterm(key_code(KeyCode::PageDown));
        assert_eq!(v.handle_crossterm(key('y')), None);
        v.draw().unwrap();
    }
    assert_eq!(
        seen,
        [
            "src/main.rs  ·  Not applied",
            "Scope: edit_file src/main.rs",
            "Session grant · /root/worker only",
            "1 - old_value",
            "1 + new_value",
        ]
    );
    assert_eq!(
        v.handle_crossterm(key('a')),
        Some(InputEvent::PermissionAction {
            prompt_id: card.prompt_id,
            action: PermissionAction::AllowSession,
        })
    );
    v.handle_crossterm(key_code(KeyCode::PageUp));
    v.draw().unwrap();
    assert!(card_has(&v, "src/main.rs  ·  Not applied"));
    assert_permission_action(&mut v, key('a'), PermissionAction::AllowSession);
    v.permission_resolved(false);
    v.draw().unwrap();
    assert!(!buffer_has(&v, "new_value"));
}

#[test]
fn edit_review_does_not_hide_a_distinct_session_target_inside_a_longer_name() {
    let path = "report final.txt";
    let mut card = session_edit(path);
    card.grant_label = Some("edit_file report".into());
    let mut v = edit_review_with_lines(card);
    resize_view(&mut v, 55, 14);
    assert!(
        card_has(&v, "Scope: edit_file report"),
        "{}",
        v.test_backend()
    );
    assert_permission_action(&mut v, key('a'), PermissionAction::AllowSession);
    assert!(card_has(&v, "report final.txt  ·  Not applied"));
    v.draw().unwrap();
    assert!(card_has(&v, "(●) 2. Allow for this session"));
}

#[test]
fn edit_session_scope_preserves_spaces_at_its_own_wrap_boundary() {
    let mut card = session_edit("alias.txt");
    let prefix = "Scope: edit_file ";
    let target = format!("{} Z", "x".repeat(47 - prefix.len()));
    card.grant_label = Some(format!("edit_file {target}"));
    let mut v = edit_review_with_lines(card);
    resize_view(&mut v, 55, 14);
    assert!(card_has(&v, prefix));
    assert!(card_has(&v, "alias.txt  ·  Not applied"));
    assert!(card_has(&v, "␠Z"), "{}", v.test_backend());
    let (area, lines) = permission_overlay::selectable_lines(&v).unwrap();
    let y = find_row_in(&v, v.geometry.card_layout.as_ref().unwrap().body, "␠Z").unwrap();
    assert_eq!(lines[usize::from(y - area.y)].as_ref().unwrap().text, " Z");
    assert_permission_action(&mut v, key('a'), PermissionAction::AllowSession);
    v.draw().unwrap();
    assert!(card_has(&v, "alias.txt  ·  Not applied"));
    assert!(card_has(&v, "(●) 2. Allow for this session"));
}

#[test]
fn edit_approval_cannot_submit_when_the_card_covers_the_entire_diff() {
    let card = session_edit("a");
    let mut v = edit_review_with_lines(card.clone());
    for (w, h) in [(55, 12), (27, 8), (22, 13)] {
        resize_view(&mut v, w, h);
        assert_eq!(v.geometry.transcript_area.height, 0, "{}", v.test_backend());
        let body = v.geometry.card_layout.as_ref().unwrap().body;
        assert_eq!(
            buffer_row_in(&v, body, body.y).trim_end(),
            if body.width >= 17 {
                "a  ·  Not applied"
            } else {
                "a"
            }
        );
        let option = v.geometry.card_layout.as_ref().unwrap().footer;
        for event in [
            key_enter(),
            key('1'),
            key('y'),
            key('a'),
            key('c'),
            mouse_down(option.x, option.y),
            mouse_up(option.x, option.y),
            mouse_down(option.x, option.y),
            mouse_up(option.x, option.y),
        ] {
            assert_eq!(
                v.handle_crossterm(event),
                None,
                "{w}x{h}: {}",
                v.test_backend()
            );
        }
        assert!(card_has(&v, "Resize"));
        assert!(card_has(&v, "[-] 1. Allow"));
        for event in [
            key_code(KeyCode::PageUp),
            key_code(KeyCode::Up),
            mouse_scroll(MouseEventKind::ScrollUp, option.x, option.y),
        ] {
            assert_eq!(v.handle_crossterm(event), None);
            assert!(v.follow, "cannot scroll the hidden diff at {w}x{h}");
        }
        if w == 22 {
            assert!(card_has(&v, "Resize · Esc"));
            assert!(!card_has(&v, "Esc d"));
        }
        let stale = Instant::now();
        resize_view(&mut v, 55, 14);
        assert!(buffer_has(&v, "added_line_24"), "{}", v.test_backend());
        assert_eq!(v.handle_crossterm_at(key('y'), stale), None);
        assert_eq!(
            v.handle_crossterm(key('y')),
            Some(InputEvent::PermissionAction {
                prompt_id: card.prompt_id,
                action: PermissionAction::AllowOnce,
            })
        );
    }
    resize_view(&mut v, 55, 12);
    assert_eq!(
        v.handle_crossterm(key_code(KeyCode::Esc)),
        Some(InputEvent::PermissionAction {
            prompt_id: card.prompt_id,
            action: PermissionAction::Deny,
        })
    );
}

#[test]
fn approval8a_edit_rail_survives_compact_choices_with_room_for_diff() {
    for session in [false, true] {
        let mut v = view(80, 36);
        v.echo_user("Inspect the output");
        v.begin_turn();
        todos(&mut v);
        v.set_permission_card(Some(&approval("edit_file", session)));
        for height in [36, 25, 24, 25, 36] {
            resize_view(&mut v, 80, height);
            let card = v.geometry.card_layout.as_ref().unwrap();
            let transcript = v.geometry.transcript_area;
            for needle in ["1 - old_value", "1 + new_value"] {
                assert!(find_row_in(&v, transcript, needle).is_some_and(|y| y < card.outer.y));
            }
            if height >= 25 {
                assert_eq!(v.geometry.rail_area.width, 30, "{}", v.test_backend());
                assert!(buffer_has(&v, "Todos 1/3"));
                assert_eq!(card.body.width, 42);
                assert_eq!(card.footer.height as usize, if session { 4 } else { 3 });
            } else {
                assert!(v.geometry.rail_area.is_empty(), "{}", v.test_backend());
                assert_eq!(card.body.width, 72);
            }
            assert_permission_action(&mut v, key('y'), PermissionAction::AllowOnce);
        }
    }
}

#[test]
fn pending_edit_keeps_changed_lines_above_the_card_with_todos() {
    for session in [false, true] {
        let mut v = view(80, 24);
        v.echo_user("Review this edit");
        v.begin_turn();
        todos(&mut v);
        v.apply_event(&SessionEvent::TextDelta {
            text: "Inspecting the file.".into(),
        });
        v.set_permission_card(Some(&approval("edit_file", session)));
        for (width, height) in [(80, 24), (77, 24), (78, 24), (55, 14), (120, 36)] {
            resize_view(&mut v, width, height);
            let card = v.geometry.card_layout.as_ref().unwrap().outer;
            for text in ["1 - old_value", "1 + new_value"] {
                assert!(
                    find_row(&v, text).is_some_and(|y| y < card.y),
                    "{width}x{height}, session={session}\n{}",
                    buffer_blob(&v)
                );
            }
            assert!(card_has(&v, "(●) 1. Allow once"), "{}", v.test_backend());
            assert!(card_has(&v, "Deny"));
        }
        v.permission_resolved(false);
        resize_view(&mut v, 80, 24);
        assert!(buffer_has(&v, "Todos 1/3"));
    }
}

#[test]
fn pending_preview_is_not_a_running_tool_and_keeps_its_identity_on_approval() {
    for tool in ["edit_file", "bash"] {
        let mut v = view(120, 36);
        let card = approval(tool, true);
        let preview = card.preview.as_ref().unwrap();
        v.apply_event(&SessionEvent::ToolCallPrepared {
            call_id: preview.call_id.clone(),
            name: tool.into(),
            summary: preview.summary.clone(),
            display: preview.display.clone(),
        });
        let id = v.transcript.entries()[0].id();
        v.set_permission_card(Some(&card));
        v.draw().unwrap();
        let header = find_row(&v, "◆ ").unwrap();
        assert!(
            buffer_row(&v, header).contains("awaiting approval"),
            "{}",
            buffer_blob(&v)
        );
        assert!(!buffer_has(&v, " running"));
        v.permission_resolved(true);
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: preview.call_id.clone(),
            name: tool.into(),
            summary: preview.summary.clone(),
            display: None,
        });
        v.draw().unwrap();
        assert!(!buffer_has(&v, "awaiting approval"));
        assert!(matches!(v.transcript.entries(), [TranscriptEntry::Tool {
            id: same, status: ToolStatus::Running, ..
        }] if *same == id));
    }
}

#[test]
fn denied_tool_stays_distinct_from_execution_failure() {
    for tool in ["edit_file", "bash"] {
        let mut v = view(120, 36);
        let card = approval(tool, true);
        v.set_permission_card(Some(&card));
        v.draw().unwrap();
        v.permission_resolved(false);
        v.draw().unwrap();
        assert!(buffer_has(&v, " denied"), "{}", buffer_blob(&v));
        assert!(!buffer_has(&v, "failed"));
        assert!(!buffer_has(&v, "cancelled"));
        v.apply_event(&SessionEvent::tool_finished(
            &card.preview.unwrap().call_id,
            tool,
            InvocationOutcome::Denied,
            "permission denied",
            "User rejected the execution",
            false,
            None,
        ));
        v.draw().unwrap();
        assert!(buffer_row(&v, find_row(&v, "◆ ").unwrap()).contains(" denied"));
        assert_eq!(v.transcript.entries().len(), 1);
    }
    let mut failed = view(80, 24);
    failed.apply_event(&SessionEvent::tool_finished(
        "other",
        "edit_file",
        InvocationOutcome::Failed,
        "edit_file failed",
        "permission denied by filesystem",
        false,
        None,
    ));
    failed.draw().unwrap();
    assert!(buffer_has(&failed, " failed"));
}

#[test]
fn approval_frames_include_the_current_preview_and_outcome() {
    for (tool, session, width, height, scene) in [
        ("edit_file", false, 80, 24, "edit-restricted"),
        ("edit_file", true, 120, 36, "edit-session"),
        ("bash", false, 55, 14, "command-restricted"),
        ("bash", true, 80, 24, "command-session"),
    ] {
        let mut v = view(width, height);
        let start = Instant::now();
        v.echo_user("Inspect the output");
        v.begin_turn();
        if tool == "edit_file" {
            todos(&mut v);
        }
        let card = approval(tool, session);
        v.set_permission_card(Some(&card));
        v.draw_frame(start).unwrap();
        baseline(&v, scene);
        if tool == "edit_file" && session {
            v.permission_resolved(false);
            v.apply_event(&SessionEvent::ToolFinished {
                call_id: card.preview.unwrap().call_id,
                name: tool.into(),
                ok: false,
                outcome: InvocationOutcome::Denied,
                summary: "permission denied".into(),
                preview: "User rejected the execution for tool `edit_file`".into(),
                preview_truncated: false,
                display: None,
            });
            v.apply_event(&SessionEvent::TurnEnded {
                report: None,
                prompt_id: "turn".into(),
                outcome: shell::TurnOutcome::PermissionDenied,
            });
            v.draw().unwrap();
            assert_eq!(buffer_blob(&v).matches("◆ Edit").count(), 1);
            baseline(&v, "edit-denied");
        }
    }
}

#[test]
fn scrolling_back_during_streaming_keeps_the_reading_position_and_draft() {
    let mut v = view(80, 24);
    v.echo_user("Inspect output");
    v.begin_turn();
    v.apply_event(&SessionEvent::TextDelta {
        text: (0..150).map(|i| format!("result-{i:03}\n")).collect(),
    });
    v.set_input("follow up");
    v.draw().unwrap();
    for _ in 0..3 {
        v.handle_crossterm(key_code(KeyCode::PageUp));
        v.draw().unwrap();
    }
    let first_result = |v: &TuiView| {
        (0..v.height)
            .map(|y| visual_buffer_row(v, y))
            .find_map(|row| {
                row.split_whitespace()
                    .find(|s| s.starts_with("result-"))
                    .map(str::to_owned)
            })
    };
    let before = first_result(&v).expect("scrolled output");
    todos(&mut v);
    v.apply_event(&SessionEvent::TextDelta {
        text: "latest output".into(),
    });
    for width in [78, 77, 80, 120] {
        resize_view(&mut v, width, 24);
        assert_eq!(
            first_result(&v).as_deref(),
            Some(before.as_str()),
            "{}",
            v.test_backend()
        );
        assert!(!buffer_has(&v, "latest output"));
        assert!(buffer_has(&v, NEW_MESSAGES_CUE));
    }
    v.handle_crossterm(key_code(KeyCode::Esc));
    v.draw().unwrap();
    assert!(buffer_has(&v, "latest output"));
    assert_eq!(v.input_text(), "follow up");
}

#[test]
fn failed_prompt_hints_only_offer_recall_for_the_matching_history_entry() {
    let mut v = view(55, 14);
    v.set_input("检查配置");
    assert_eq!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::Line("检查配置".into()))
    );
    v.echo_user("检查配置");
    v.begin_turn();
    let error = "Provider 'default' rejected the request (HTTP 400).";
    v.apply_event(&SessionEvent::Error {
        message: error.into(),
    });
    v.draw().unwrap();
    assert!(buffer_has(&v, "↑ edit"), "{}", v.test_backend());
    v.apply_event(&SessionEvent::TurnEnded {
        prompt_id: "turn".into(),
        report: None,
        outcome: shell::TurnOutcome::Error {
            message: error.into(),
        },
    });
    for (width, height) in [(40, 12), (55, 14), (80, 24)] {
        resize_view(&mut v, width, height);
        let footer = buffer_row(&v, footer_row(&v));
        for hint in ["↑ edit", "/model", "/status"] {
            assert!(footer.contains(hint), "{footer}");
        }
        if width == 55 {
            baseline(&v, "provider-recovery");
        }
    }
    assert_eq!(v.handle_crossterm(key_code(KeyCode::Up)), None);
    assert_eq!(v.input_text(), "检查配置");
    v.draw().unwrap();
    assert!(buffer_has(&v, "Enter send"));
    v.clear_input();
    seed_two_queued(&mut v);
    v.draw().unwrap();
    assert!(!buffer_has(&v, "↑ edit"));
    v.set_queue(&Default::default());
    v.echo_user("a different prompt");
    v.begin_turn();
    v.draw().unwrap();
    assert!(!buffer_has(&v, "↑ edit"));
    v.apply_event(&SessionEvent::Error {
        message: error.into(),
    });
    v.draw().unwrap();
    assert!(!buffer_has(&v, "↑ edit"));
    assert!(buffer_has(&v, "/model"));
    v.replace_items(&[]);
    v.draw().unwrap();
    assert!(!buffer_has(&v, "/model"));
}

#[test]
fn failed_image_prompt_hints_warn_that_history_only_restores_text() {
    for text in ["", "describe"] {
        let mut v = view(55, 14);
        v.input.remember("older unrelated prompt".into());
        v.set_input(text);
        v.input
            .insert_image(protocol::ImageRef::path("/tmp/example.png"));
        let Some(InputEvent::ComposerSubmit(submission)) = v.handle_crossterm(key_enter()) else {
            panic!("expected image submission");
        };
        v.echo_user(&submission.text);
        v.begin_turn();
        v.apply_event(&SessionEvent::Error {
            message: "Request rejected".into(),
        });
        v.draw().unwrap();
        let footer = buffer_row(&v, footer_row(&v));
        assert!(footer.contains("reattach images"), "{footer}");
        assert_eq!(footer.contains("↑ edit"), !text.is_empty(), "{footer}");
        if !text.is_empty() {
            assert_eq!(v.handle_crossterm(key_code(KeyCode::Up)), None);
            assert_eq!(v.input_text().trim(), text);
            assert!(v.input.image_spans().is_empty());
        }
    }
}

#[test]
fn provider_error_replaces_the_busy_indicator_and_leaves_the_prompt_editable() {
    let mut v = view(55, 14);
    v.echo_user("检查配置");
    v.begin_turn();
    v.set_input("try another model");
    v.apply_event(&SessionEvent::Error {
        message: concat!(
            "Provider 'default' rejected the request (HTTP 400). ",
            "Check api, the model ID and request limits in config.toml, then retry.",
        )
        .into(),
    });
    v.draw().unwrap();
    baseline(&v, "provider-error");
    assert!(buffer_has(&v, "HTTP 400"));
    assert!(!buffer_has(&v, "Ctrl+C stop"));
    v.handle_crossterm(key('!'));
    assert_eq!(v.input_text(), "try another model!");
}

#[test]
fn displayed_numbers_shortcuts_and_mouse_agree_on_each_approval_action() {
    use PermissionAction::{AllowOnce, AllowSession, Deny, EditGuidance};

    for (tool, child) in [
        ("bash", false),
        ("edit_file", false),
        ("bash", true),
        ("edit_file", true),
    ] {
        for (session, guide) in [(false, false), (false, true), (true, false), (true, true)] {
            let fresh = || approval_layout::choice_view(tool, session, guide, child);
            let mut actions = vec![('y', "Allow once", AllowOnce)];
            if session {
                actions.push((
                    'a',
                    if child {
                        "Allow for agent session"
                    } else {
                        "Allow for this session"
                    },
                    AllowSession,
                ));
            }
            actions.push(('n', "Deny", Deny));
            if guide {
                actions.push(('c', "Deny and guide", EditGuidance));
            }
            let mut v = fresh();
            assert_permission_action(&mut v, key_enter(), AllowOnce);
            if actions.len() < 4 {
                assert_eq!(v.handle_crossterm(key('4')), None);
            }
            for (idx, (shortcut, label, action)) in actions.into_iter().enumerate() {
                let number = idx + 1;
                let needle = format!("{number}. {label}");
                let digit = char::from_digit(number as u32, 10).unwrap();
                for ch in [shortcut, digit] {
                    assert_permission_action(&mut fresh(), key(ch), action.clone());
                }
                for double in [false, true] {
                    let mut v = fresh();
                    // Click the painted label, independently of the internal hit map.
                    let y = find_row(&v, &needle)
                        .unwrap_or_else(|| panic!("missing {needle} in {}", v.test_backend()));
                    let line = visual_buffer_row(&v, y);
                    let x = UnicodeWidthStr::width(line.split_once(&needle).unwrap().0) as u16;
                    let now = Instant::now();
                    assert_eq!(v.handle_crossterm_at(mouse_down(x, y), now), None);
                    assert_eq!(v.handle_crossterm_at(mouse_up(x, y), now), None);
                    assert_eq!(v.permission.as_ref().unwrap().selected, idx);
                    if double {
                        assert_eq!(v.handle_crossterm_at(mouse_down(x, y), now), None);
                        let prompt_id = v.permission.as_ref().unwrap().prompt_id.unwrap();
                        assert_eq!(
                            v.handle_crossterm_at(mouse_up(x, y), now),
                            Some(InputEvent::PermissionAction {
                                prompt_id,
                                action: action.clone()
                            })
                        );
                    } else {
                        v.draw().unwrap();
                        assert_permission_action(&mut v, key_enter(), action.clone());
                    }
                }
            }
        }
    }
}

#[test]
fn approval_options_stay_active_on_the_first_command_page() {
    let mut v = view(55, 14);
    let card = approval("bash", false);
    v.begin_turn();
    v.set_permission_card(Some(&card));
    v.draw().unwrap();
    assert!(card_has(&v, "$ printf approval-probe"));
    assert!(card_has(&v, "(●) 1. Allow once"));
    assert!(card_has(&v, "(○) 2. Deny"));
    assert!(card_has(&v, "(○) 3. Deny and guide"));
    let y = find_row(&v, "Allow once").unwrap();
    let x = v.geometry.card_layout.as_ref().unwrap().footer.x + 7;
    v.handle_crossterm(mouse_move(x, y));
    v.draw().unwrap();
    let cell = cell_of_text(&v, y, "Allow once");
    assert_ne!(cell.fg, rgb(v.theme.colors().muted));
    assert_eq!(v.handle_crossterm(mouse_down(x, y)), None);
    assert_eq!(v.handle_crossterm(mouse_up(x, y)), None);
    assert_eq!(v.handle_crossterm(mouse_down(x, y)), None);
    assert_permission_action(&mut v, mouse_up(x, y), PermissionAction::AllowOnce);
    assert_permission_action(&mut v, key_enter(), PermissionAction::AllowOnce);
    assert_eq!(v.handle_crossterm(key_code(KeyCode::PageDown)), None);
    assert_eq!(v.handle_crossterm(key('y')), None);
    v.draw().unwrap();
    assert!(
        card_has(&v, "$ printf approval-probe"),
        "{}",
        v.test_backend()
    );
    assert!(card_has(&v, "(●) 1. Allow once"));
    assert_eq!(
        v.handle_crossterm(key('y')),
        Some(InputEvent::PermissionAction {
            prompt_id: card.prompt_id,
            action: PermissionAction::AllowOnce,
        })
    );
}

#[test]
fn resize_preserves_draft_and_blocks_approval_only_when_content_cannot_fit() {
    for tool in ["edit_file", "bash"] {
        for session in [false, true] {
            let mut v = view(120, 36);
            todos(&mut v);
            v.set_input("一行\nsecond ");
            let card = approval(tool, session);
            v.set_permission_card(Some(&card));
            v.draw().unwrap();
            type_chars(&mut v, "ya2");
            assert_eq!(v.input_text(), "一行\nsecond ya2");
            v.handle_crossterm(key_code(KeyCode::Tab));
            v.draw().unwrap();
            resize_view(&mut v, 40, 12);
            assert!(buffer_has(&v, "Esc deny"), "{}", v.test_backend());
            if card_has(&v, "Resize") {
                assert!(card_has(&v, "[-] 1. Allow once"), "{}", v.test_backend());
                for ch in ['1', 'y', 'a', 'c'] {
                    assert_eq!(v.handle_crossterm(key(ch)), None);
                }
                assert_eq!(v.handle_crossterm(key_enter()), None);
            } else {
                assert_permission_action(&mut v, key_enter(), PermissionAction::AllowOnce);
            }
            resize_view(&mut v, 120, 36);
            assert!(buffer_has(
                &v,
                if tool == "bash" {
                    "printf approval-probe"
                } else {
                    "new_value"
                }
            ));
            assert_eq!(
                v.handle_crossterm(key_code(KeyCode::Esc)),
                Some(InputEvent::PermissionAction {
                    prompt_id: card.prompt_id,
                    action: PermissionAction::Deny,
                })
            );
            v.permission_resolved(false);
            v.draw().unwrap();
            assert_eq!(v.input_text(), "一行\nsecond ya2");
            assert!(v.composer_has_focus());
        }
    }
}

#[test]
fn theme_changes_repaint_the_live_diff_and_selected_approval() {
    let mut v = view(120, 36);
    v.set_permission_card(Some(&approval("edit_file", true)));
    for theme in [
        ThemePreference::Oscura,
        ThemePreference::Terminal,
        ThemePreference::Paper,
        ThemePreference::NeonPink,
        ThemePreference::KittyPink,
    ] {
        v.set_theme(theme);
        v.draw().unwrap();
        let colors = palette(theme);
        for (text, bg) in [
            ("old_value", colors.diff_delete_bg),
            ("new_value", colors.diff_insert_bg),
            ("Allow once", colors.slash_sel),
            ("Allow for this session", colors.permission_bg),
        ] {
            let y = find_row(&v, text).expect("visible approval and diff");
            let cell = cell_of_text(&v, y, text);
            assert_eq!(cell.bg, rgb(bg), "{theme:?} {text}");
            if text.starts_with("Allow") {
                let Color::Rgb(r, g, b) = cell.fg else {
                    panic!("missing approval foreground: {theme:?} {cell:?}");
                };
                crate::tui::theme::assert_readable_contrast(theme, (r, g, b), bg);
            }
        }
    }
}

fn assert_permission_action(v: &mut TuiView, event: Event, action: PermissionAction) {
    let prompt_id = v.permission.as_ref().unwrap().prompt_id.unwrap();
    assert_eq!(
        v.handle_crossterm(event),
        Some(InputEvent::PermissionAction { prompt_id, action }),
        "{}",
        v.test_backend()
    );
}

#[test]
fn approval_long_command_is_actionable_before_paging_and_still_readable() {
    let mut card = approval("bash", true);
    let command = format!("printf '{}END_OF_COMMAND'", "abcdefgh ".repeat(130));
    card.preview.as_mut().unwrap().display =
        Some(ToolDisplayData::Execute(tools::ExecuteDisplay {
            command,
            task_id: None,
            terminal_id: None,
        }));
    card.preview.as_mut().unwrap().classifier_reason = Some("Check this operation. ".repeat(18));
    let mut v = view(55, 14);
    v.set_permission_card(Some(&card));
    v.draw().unwrap();
    assert!(!card_has(&v, "END_OF_COMMAND"));
    assert_permission_action(&mut v, key('y'), PermissionAction::AllowOnce);
    assert_permission_action(&mut v, key('a'), PermissionAction::AllowSession);
    assert_permission_action(&mut v, key('1'), PermissionAction::AllowOnce);
    assert_permission_action(&mut v, key('2'), PermissionAction::AllowSession);
    assert_permission_action(&mut v, key('c'), PermissionAction::EditGuidance);
    assert!(!card_has(&v, "PgDn review") && !card_has(&v, "[-]"));
    for _ in 0..64 {
        if card_has(&v, "END_OF_COMMAND") {
            break;
        }
        v.handle_crossterm(key_code(KeyCode::PageDown));
        v.draw().unwrap();
    }
    assert!(card_has(&v, "END_OF_COMMAND"), "{}", v.test_backend());
    v.handle_crossterm(key_code(KeyCode::PageUp));
    v.draw().unwrap();
    assert!(!card_has(&v, "PgUp review"));
    assert_permission_action(&mut v, key('y'), PermissionAction::AllowOnce);
}

#[test]
fn rail7b2_f6_preserves_paging_and_immediate_actions() {
    use super::subagents::{answer_key, approval_ask, approval_view, paint_approval};
    use crate::session_ui::queue_permission_ask;
    for edit in [true, false] {
        let mut rt = crate::session_ui_tests::test_runtime();
        let mut v = approval_view(80, 24, None);
        let (mut ask, mut rx) = approval_ask(Some("reviewer"));
        if edit {
            let mut card = approval("edit_file", true);
            add_edit_lines(&mut card);
            ask.name = card.name;
            ask.preview.as_mut().unwrap().display = card.preview.unwrap().display;
            ask.grant = Some(tools::PermissionGrant::Path {
                tool: ask.name.clone(),
                path: "src/main.rs".into(),
            });
        } else {
            ask.preview.as_mut().unwrap().display =
                Some(ToolDisplayData::Execute(tools::ExecuteDisplay {
                    command: "echo checking ; ".repeat(180),
                    task_id: None,
                    terminal_id: None,
                }));
            ask.summary = "long command description ".repeat(12);
        }
        queue_permission_ask(&mut rt, &mut v, ask);
        paint_approval(&rt, &mut v);
        if !edit {
            v.handle_crossterm(key_mod(KeyCode::Char('f'), KeyModifiers::CONTROL));
            v.draw().unwrap();
        }
        v.handle_crossterm(key_code(KeyCode::PageDown));
        paint_approval(&rt, &mut v);
        let offset = v.permission.as_ref().unwrap().body_scroll;
        assert!(offset > 0);
        let (pending, _pending_rx) = approval_ask(None);
        queue_permission_ask(&mut rt, &mut v, pending);
        paint_approval(&rt, &mut v);
        assert_eq!(v.permission.as_ref().unwrap().body_scroll, offset);
        let old = Instant::now();
        assert_eq!(v.handle_crossterm(key_code(KeyCode::F(6))), None);
        assert_eq!(v.active_subagent_path(), Some("/root/reviewer"));
        assert!(!v.permission_frame_drawn);
        assert!(v.permission_press.is_none() && v.last_permission_click.is_none());
        for event in [
            key('y'),
            key('a'),
            key('n'),
            key_enter(),
            key_code(KeyCode::Esc),
        ] {
            assert_eq!(v.handle_crossterm(event), None);
        }
        paint_approval(&rt, &mut v);
        assert_eq!(v.handle_crossterm_at(key('y'), old), None);
        assert_eq!(v.permission.as_ref().unwrap().body_scroll, offset);
        assert!(!card_has(&v, "PgDn review") && !card_has(&v, "[-]"));
        assert!(!buffer_has(&v, "F6"));
        assert_eq!(v.handle_crossterm(key_code(KeyCode::F(6))), None);
        assert_eq!(v.active_subagent_path(), Some("/root/reviewer"));
        assert_eq!(v.permission.as_ref().unwrap().body_scroll, offset);
        assert_permission_action(&mut v, key_enter(), PermissionAction::AllowOnce);
        assert_permission_action(&mut v, key('n'), PermissionAction::Deny);
        assert_permission_action(&mut v, key('y'), PermissionAction::AllowOnce);
        answer_key(&mut rt, &mut v, key('y'));
        assert_eq!(
            rx.try_recv().unwrap(),
            tools::ApprovalReply::Decision(tools::PermissionDecision::Allow)
        );
    }
}

#[test]
fn rail7b2_root_edit_single_preview() {
    for (scrolled, collapsed) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut v = super::subagents::approval_view(120, 36, None);
        if collapsed {
            v.transcript.set_run_edit_cards(RunEditCards::Collapsed);
        }
        if scrolled {
            for i in 0..50 {
                v.echo_user(&format!("earlier message {i}"));
            }
            v.draw().unwrap();
            v.scroll_by(-1_000);
            v.draw().unwrap();
            assert!(!v.follow && buffer_has(&v, "earlier message 0"));
        }
        v.open_live_subagent("/root/b".into());
        let card = approval("edit_file", true);
        v.set_permission_card(Some(&card));
        v.draw().unwrap();
        assert_eq!(buffer_text(&v).matches("1 + new_value").count(), 1);
        let child_frame = Instant::now();
        v.handle_crossterm(key_code(KeyCode::F(6)));
        assert_eq!(v.active_subagent_path(), None);
        assert_eq!(v.handle_crossterm(key('y')), None);
        v.draw().unwrap();
        assert_eq!(v.handle_crossterm_at(key('y'), child_frame), None);
        if scrolled {
            assert!(!v.follow && buffer_has(&v, "earlier message 0"));
        }
        let id = v.permission.as_ref().unwrap().root_edit_entry.unwrap();
        assert!(matches!(
            v.transcript.entry(id),
            Some(TranscriptEntry::Tool { collapsed: actual, .. }) if *actual == collapsed
        ));
        let body = v.geometry.card_layout.as_ref().unwrap().body;
        assert_eq!(
            (body.y..body.bottom()).any(|y| buffer_row(&v, y).contains("1 + new_value")),
            collapsed || scrolled,
            "only a fully visible transcript can replace the inline diff"
        );
        if scrolled && !collapsed {
            // A short diff can move between the two surfaces. Neither surface
            // inherits an approval key captured while the other was visible.
            let inline = Instant::now();
            for _ in 0..32 {
                if !card_has(&v, "new_value") {
                    break;
                }
                v.handle_crossterm(key_code(KeyCode::PageDown));
                assert_eq!(v.handle_crossterm(key('y')), None);
                v.draw().unwrap();
            }
            assert!(!card_has(&v, "new_value") && buffer_has(&v, "new_value"));
            assert_eq!(v.handle_crossterm_at(key('y'), inline), None);
            let transcript = Instant::now();
            v.handle_crossterm(key_code(KeyCode::PageUp));
            assert_eq!(v.handle_crossterm(key('y')), None);
            v.draw().unwrap();
            assert!(card_has(&v, "new_value"));
            assert_eq!(v.handle_crossterm_at(key('y'), transcript), None);
        }
        assert_eq!(
            buffer_text(&v).matches("1 + new_value").count(),
            1,
            "{}",
            v.test_backend()
        );
        assert_eq!(
            v.handle_crossterm(key('y')),
            Some(InputEvent::PermissionAction {
                prompt_id: card.prompt_id,
                action: PermissionAction::AllowOnce,
            })
        );
    }
}

#[test]
fn rail7b2_partial_root_diff_is_pageable_without_locking_approval() {
    let mut v = super::subagents::approval_view(80, 24, None);
    v.open_live_subagent("/root/b".into());
    let mut card = approval("edit_file", true);
    add_edit_lines(&mut card);
    v.set_permission_card(Some(&card));
    v.draw().unwrap();
    assert_permission_action(&mut v, key('y'), PermissionAction::AllowOnce);
    v.handle_crossterm(key_code(KeyCode::F(6)));
    v.draw().unwrap();
    assert_eq!(v.active_subagent_path(), None);
    let area = v.geometry.transcript_area;
    let transcript = (area.y..area.bottom())
        .map(|y| buffer_row(&v, y))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        transcript.contains("added_line_24") && !transcript.contains("old_value"),
        "{transcript}"
    );
    let first = Instant::now();
    assert_permission_action(&mut v, key('y'), PermissionAction::AllowOnce);
    assert_permission_action(&mut v, key('a'), PermissionAction::AllowSession);
    assert_permission_action(&mut v, key('1'), PermissionAction::AllowOnce);
    assert_permission_action(&mut v, key('2'), PermissionAction::AllowSession);
    assert_permission_action(&mut v, key_enter(), PermissionAction::AllowSession);
    let mut seen = String::new();
    for _ in 0..32 {
        let layout = v.geometry.card_layout.as_ref().unwrap();
        for y in layout.body.y..layout.body.bottom() {
            seen.push_str(&buffer_row(&v, y));
        }
        if seen.contains("added_line_24") {
            break;
        }
        assert_permission_action(&mut v, key('y'), PermissionAction::AllowOnce);
        v.handle_crossterm(key_code(KeyCode::PageDown));
        v.draw().unwrap();
    }
    assert!(
        seen.contains("old_value") && seen.contains("new_value"),
        "{seen}"
    );
    for i in 2..=24 {
        assert!(
            seen.contains(&format!("added_line_{i:02}")),
            "missed line {i}: {seen}"
        );
    }
    assert_eq!(v.handle_crossterm_at(key('y'), first), None);
    assert_eq!(
        v.handle_crossterm(key('a')),
        Some(InputEvent::PermissionAction {
            prompt_id: card.prompt_id,
            action: PermissionAction::AllowSession,
        })
    );
}

#[test]
fn rail7b2_root_edit_resize_keeps_actions_and_switches_preview_source() {
    let mut v = super::subagents::approval_view(80, 60, Some("/root/b"));
    let mut card = approval("edit_file", true);
    add_edit_lines(&mut card);
    v.set_permission_card(Some(&card));
    v.draw().unwrap();
    v.handle_crossterm(key_code(KeyCode::F(6)));
    v.draw().unwrap();
    assert_eq!(v.active_subagent_path(), None);
    for _ in 0..2 {
        assert_eq!(buffer_text(&v).matches("added_line_12").count(), 1);
        assert!(!card_has(&v, "new_value"));
        assert!(buffer_has(&v, "new_value") && buffer_has(&v, "added_line_24"));
        let full = Instant::now();
        resize_view(&mut v, 80, 24);
        assert_permission_action(&mut v, key('y'), PermissionAction::AllowOnce);
        assert!(card_has(&v, "new_value"));
        v.handle_crossterm(key_code(KeyCode::PageDown));
        v.draw().unwrap();
        assert!(v.permission.as_ref().unwrap().body_scroll > 0);
        resize_view(&mut v, 80, 60);
        assert_eq!(v.handle_crossterm_at(key('y'), full), None);
        assert_eq!(v.permission.as_ref().unwrap().body_scroll, 0);
    }
    assert_eq!(
        v.handle_crossterm(key('y')),
        Some(InputEvent::PermissionAction {
            prompt_id: card.prompt_id,
            action: PermissionAction::AllowOnce,
        })
    );
}
