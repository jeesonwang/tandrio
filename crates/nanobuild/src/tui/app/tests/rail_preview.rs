use super::*;

// Run with --nocapture to inspect the real terminal cells. Set
// NANOBUILD_RAIL_PREVIEW_DIR to export their positions/colors for visual review.
fn print_frame(v: &TuiView, name: &str) -> String {
    let buffer = v.test_backend().buffer();
    let area = *buffer.area();
    let mut text = String::new();
    let mut cells = Vec::new();
    for y in area.y..area.bottom() {
        let mut x = area.x;
        while x < area.right() {
            let cell = &buffer[(x, y)];
            let width = UnicodeWidthStr::width(cell.symbol()).max(1) as u16;
            text.push_str(cell.symbol());
            cells.push(serde_json::json!({
                "x": x, "y": y, "width": width, "text": cell.symbol(),
                "fg": format!("{:?}", cell.fg), "bg": format!("{:?}", cell.bg),
                "bold": cell.modifier.contains(Modifier::BOLD),
            }));
            x += width;
        }
        text.push('\n');
    }
    println!("\n--- {name} ({}x{}) ---\n{text}", area.width, area.height);
    if let Some(dir) = std::env::var_os("NANOBUILD_RAIL_PREVIEW_DIR") {
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{name}.txt")), &text).unwrap();
        let rail = v.geometry.rail_area;
        let data = serde_json::json!({
            "name": name, "width": area.width, "height": area.height,
            "rail": {"x": rail.x, "y": rail.y, "width": rail.width, "height": rail.height},
            "cells": cells,
        });
        std::fs::write(dir.join(format!("{name}.json")), data.to_string()).unwrap();
    }
    text
}

#[test]
fn rail_visual_preview_all_sections_and_states() {
    let mut v = TuiView::headless_for_test(120, 42);
    v.echo_user("Check the right rail: tasks, changes, and background commands");
    v.apply_event(&SessionEvent::TextDelta {
        text: "Checking the layout. The right rail shows task status and file changes for this session.".into(),
    });
    v.set_input("Continue checking layout");
    let mut editing = running_agent("Implement layout checks for the right rail");
    editing.segment_started_at =
        Some((chrono::Utc::now() - chrono::Duration::seconds(67)).to_rfc3339());
    editing.activity_name = Some("edit".into());
    editing.activity_summary = Some("src/views/long_directory/frame.rs".into());
    let mut queued = running_agent("Review tests and interactions");
    queued.agent_id = "agent-2".into();
    queued.status = SubagentStatus::Pending;
    queued.follow_up = Some(tools::SubagentDelivery::Queue);
    v.subagents = vec![editing, queued];
    let items = [
        ("Review requirements", TodoStatus::Completed),
        ("Build core features", TodoStatus::InProgress),
        ("Drop old design", TodoStatus::Cancelled),
        ("Add regression tests", TodoStatus::Pending),
        (
            "Check that very long task descriptions are truncated correctly",
            TodoStatus::Pending,
        ),
        ("Run the full suite", TodoStatus::Pending),
        ("Commit test results", TodoStatus::Pending),
    ]
    .into_iter()
    .map(|(content, status)| TodoItem {
        status,
        ..todo(content)
    })
    .collect();
    show_todos(&mut v, items);
    v.todo_scroll_manual = true;
    v.todo_scroll = 0;
    let files = [
        ("a_new.rs", FileChangeStatus::Added, 127, 0),
        (
            "internal/reception/reception_rules.rs",
            FileChangeStatus::Modified,
            171,
            5,
        ),
        ("old.rs", FileChangeStatus::Deleted, 0, 12),
        ("z_extra.rs", FileChangeStatus::Modified, 1404, 1),
    ]
    .into_iter()
    .map(|(path, status, additions, deletions)| FileChangeSnapshot {
        path: path.into(),
        status,
        additions: Some(additions),
        deletions: Some(deletions),
    })
    .collect();
    v.changes = changes_snapshot(ChangesAvailability::Ready, true, files);
    v.set_running_tasks(&[
        tools::RunningTaskSnapshot {
            id: "1".into(),
            command: "cargo test --lib --offline".into(),
        },
        tools::RunningTaskSnapshot {
            id: "2".into(),
            command: "python scripts/check_rail_output.py".into(),
        },
    ]);

    for (name, width, height) in [
        ("01-full-120", 120, 42),
        ("02-full-80", 80, 42),
        ("03-full-78", 78, 42),
        ("04-compact", 80, 24),
        ("05-short", 80, 16),
        ("06-narrow", 77, 24),
    ] {
        v.test_backend_mut().resize(width, height);
        v.handle_crossterm(Event::Resize(width, height));
        v.draw().unwrap();
        let painted = print_frame(&v, name);
        if width == 77 {
            assert_eq!(v.geometry.rail_area.width, 0);
            assert!(!buffer_has(&v, "Changes"));
        } else {
            assert_rail_presentation_gutters(&v);
        }
        if height == 42 {
            let labels = ["Subagents 2", "Todos", "Changes 4 files", "Running 2"];
            let positions: Vec<_> = labels.iter().map(|s| find_row(&v, s).unwrap()).collect();
            assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
            for label in [
                "+1,702 -18",
                "A a_new.rs +127 -0",
                "D old.rs +0 -12",
                "+1 more",
                "queue",
                "Review requirements",
                "Drop old design",
            ] {
                assert!(
                    painted.contains(label),
                    "missing {label}\n{}",
                    v.test_backend()
                );
            }
            let totals = find_row(&v, "+1,702 -18").unwrap();
            assert_rail_fg(&v, totals, "+1,702", rgb(DIFF_INSERT));
            assert_rail_fg(&v, totals, "-18", rgb(DIFF_DELETE));
        }
    }

    v.test_backend_mut().resize(80, 42);
    v.handle_crossterm(Event::Resize(80, 42));
    v.todo_hidden = true;
    v.subagents[0].activity_name = None;
    v.subagents[0].follow_up = Some(tools::SubagentDelivery::Steer);
    v.draw().unwrap();
    print_frame(&v, "07-collapsed-steer");
    assert_eq!(v.geometry.todo_list_area.height, 1);
    assert!(buffer_has(&v, "steer"));
    assert_rail_presentation_gutters(&v);

    v.changes.files[0].status = FileChangeStatus::Unknown;
    v.changes.files[0].additions = None;
    v.changes.files[0].deletions = None;
    v.draw().unwrap();
    print_frame(&v, "08-unknown-file");
    assert!(buffer_has(&v, "+? -?"));
    assert!(buffer_has(&v, "? a_new.rs"));
    assert_rail_presentation_gutters(&v);

    for (name, availability, durable, label) in [
        (
            "09-loading",
            ChangesAvailability::Loading,
            false,
            "Changes loading",
        ),
        (
            "10-unavailable",
            ChangesAvailability::Unavailable,
            false,
            "Changes unavailable",
        ),
        (
            "11-not-saved",
            ChangesAvailability::Ready,
            false,
            "Changes not saved",
        ),
    ] {
        v.changes.availability = availability;
        v.changes.durable = durable;
        v.draw().unwrap();
        print_frame(&v, name);
        assert!(buffer_has(&v, label));
        assert!(!buffer_has(&v, "a_new.rs"));
        assert_rail_presentation_gutters(&v);
    }
}
