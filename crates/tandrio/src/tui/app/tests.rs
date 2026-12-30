#[path = "tests/display_regressions.rs"]
mod display_regressions;
#[path = "tests/reading_polish.rs"]
mod reading_polish;
#[path = "tests/selection.rs"]
mod selection;
#[path = "tests/size_regressions.rs"]
mod size_regressions;
use super::super::clipboard::{
    Clipboard, FakeImageClipboard, GatedImageClipboard, MemoryClipboard, SlowClipboard,
};
use super::super::modal_window::MODAL_CHEVRON;
use super::super::text_selection::SelectionJoiner;
use super::*;
use crate::extensions_ui::SkillModalGroup;
use crate::input::{parse_input, ParsedInput, SlashCommand};
use crate::settings_menu::SettingId;
use crate::tui::overlays::settings::sample_snapshot;
use crate::tui::{
    can_start_interactive_tui, fmt_tokens, footer_tokens, token_usage_style, AnchorPoint,
};
use crate::ui::ModelPickerEntry;
use crate::ui::{
    McpsOverlayRow, OverlayAck, OverlayCommand, OverlayKind, OverlayOpen, OverlayRefresh,
    RewindPick, SessionPickerEntry, SkillsOverlayItem,
};
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use mcp::McpServerStatus;
use protocol::InvocationOutcome;
use ratatui::style::Modifier;
use shell::QueuedKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use crate::tui::test_support::{key, key_code, key_enter, key_mod};

fn picker_entry(path: &str, title: &str, detail: &str) -> SessionPickerEntry {
    SessionPickerEntry {
        last_turn: None,
        path: PathBuf::from(path),
        title: title.into(),
        detail: detail.into(),
        modified: std::time::SystemTime::UNIX_EPOCH,
        id: None,
        created_at: None,
        git_branch: None,
        creation_source: None,
    }
}

fn finish_view_tool(v: &mut TuiView, call_id: &str, name: &str, summary: &str) {
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: call_id.into(),
        name: name.into(),
        summary: summary.into(),
        display: None,
    });
    v.apply_event(&SessionEvent::ToolFinished {
        call_id: call_id.into(),
        name: name.into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: summary.into(),
        preview: String::new(),
        preview_truncated: false,
        display: None,
    });
}

fn view_read_display(path: &str, content: &str) -> tools::ToolDisplayData {
    tools::ToolDisplayData::Read(tools::ReadDisplay {
        path: path.into(),
        start_line: 1,
        total_lines: content.lines().count().max(1),
        content: content.into(),
        truncated: false,
    })
}

fn view_search_display(pattern: &str, hit: &str) -> tools::ToolDisplayData {
    tools::ToolDisplayData::Search(tools::SearchDisplay {
        pattern: pattern.into(),
        scope: "src".into(),
        truncated: false,
        groups: vec![tools::SearchGroup {
            path: "src/e2e.rs".into(),
            lines: vec![tools::SearchLine {
                line_number: 1,
                kind: tools::SearchLineKind::Match,
                text: hit.into(),
                matched_ranges: Vec::new(),
            }],
        }],
    })
}

fn view_edit_display(path: &str, inserted: &str) -> tools::ToolDisplayData {
    tools::ToolDisplayData::Edit(tools::EditDisplay {
        path: path.into(),
        kind: tools::EditKind::Update,
        prior_existence_unknown: false,
        hunks: vec![tools::DiffHunk {
            header: "@@ -1 +1 @@".into(),
            lines: vec![
                tools::DiffLine {
                    old_line: Some(1),
                    new_line: None,
                    kind: tools::DiffLineKind::Delete,
                    text: "old-edit-body".into(),
                },
                tools::DiffLine {
                    old_line: None,
                    new_line: Some(1),
                    kind: tools::DiffLineKind::Insert,
                    text: inserted.into(),
                },
            ],
        }],
        additions: 1,
        deletions: 1,
        line_count: None,
        preview: None,
    })
}

fn start_view_read(v: &mut TuiView, call_id: &str, path: &str, content: &str) {
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: call_id.into(),
        name: "read_file".into(),
        summary: path.into(),
        display: Some(view_read_display(path, content)),
    });
}

fn finish_view_read(v: &mut TuiView, call_id: &str, path: &str, content: &str) {
    v.apply_event(&SessionEvent::ToolFinished {
        call_id: call_id.into(),
        name: "read_file".into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: path.into(),
        preview: content.into(),
        preview_truncated: false,
        display: Some(view_read_display(path, content)),
    });
}

fn start_view_search(v: &mut TuiView, call_id: &str, pattern: &str, hit: &str) {
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: call_id.into(),
        name: "grep".into(),
        summary: pattern.into(),
        display: Some(view_search_display(pattern, hit)),
    });
}

fn finish_view_search(v: &mut TuiView, call_id: &str, pattern: &str, hit: &str) {
    v.apply_event(&SessionEvent::ToolFinished {
        call_id: call_id.into(),
        name: "grep".into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: pattern.into(),
        preview: String::new(),
        preview_truncated: false,
        display: Some(view_search_display(pattern, hit)),
    });
}

fn painted_texts(v: &TuiView) -> Vec<String> {
    v.scrollback
        .visible_painted(0, v.scrollback.total_lines())
        .into_iter()
        .map(|line| line.visual_text())
        .collect()
}

fn painted_has(v: &TuiView, needle: &str) -> bool {
    painted_texts(v).iter().any(|line| line.contains(needle))
}

fn tool_id(v: &TuiView, call_id: &str) -> EntryId {
    v.transcript
        .entries()
        .iter()
        .find_map(|entry| match entry {
            TranscriptEntry::Tool {
                id,
                call_id: Some(id_text),
                ..
            } if id_text == call_id => Some(*id),
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing tool {call_id}"))
}

fn thought_id(v: &TuiView) -> EntryId {
    v.transcript
        .entries()
        .iter()
        .find_map(|entry| match entry {
            TranscriptEntry::Thought { id, .. } => Some(*id),
            _ => None,
        })
        .expect("thought")
}

fn entry_id_of<F>(v: &TuiView, pred: F) -> EntryId
where
    F: Fn(&TranscriptEntry) -> bool,
{
    v.transcript
        .entries()
        .iter()
        .find(|e| pred(e))
        .map(TranscriptEntry::id)
        .expect("entry")
}

fn copy_painted_needle(v: &TuiView, needle: &str) -> String {
    let painted = v.scrollback.visible_painted(0, v.scrollback.total_lines());
    let index = painted
        .iter()
        .position(|line| line.visual_text().contains(needle))
        .unwrap_or_else(|| {
            let lines: Vec<_> = painted.iter().map(|line| line.visual_text()).collect();
            panic!("missing {needle:?} in {lines:?}")
        });
    let selectable = painted[index].selectable.as_ref().unwrap_or_else(|| {
        let lines: Vec<_> = painted
            .iter()
            .enumerate()
            .map(|(i, line)| {
                format!(
                    "{i}: selectable={} {:?}",
                    line.selectable.is_some(),
                    line.visual_text()
                )
            })
            .collect();
        panic!("line {index} is not copyable for {needle:?}: {lines:?}")
    });
    let start = v
        .scrollback
        .text_point(index, selectable.display_start, true)
        .expect("copy start");
    let end_col = selectable
        .display_start
        .saturating_add(UnicodeWidthStr::width(selectable.text.as_str()).saturating_sub(1));
    let end = v
        .scrollback
        .text_point(index, end_col, true)
        .expect("copy end");
    v.scrollback
        .selected_text(TextSelection {
            anchor: start,
            head: end,
        })
        .expect("selected text")
}

fn row_keeps_diamond(v: &TuiView, needle: &str) {
    let y = find_row(v, needle).unwrap_or_else(|| panic!("missing {needle}"));
    let row = buffer_row(v, y);
    assert!(row.contains('◆'), "{needle} should keep diamond: {row:?}");
    assert!(
        !row.contains('▸') && !row.contains('▾'),
        "{needle} should not swap to a fold glyph: {row:?}"
    );
}

fn assert_default_cards_and_two_level(width: u16, height: u16) {
    let mut bash = TuiView::headless_for_test(width, height);
    bash.apply_event(&SessionEvent::ToolStarted {
        call_id: "b1".into(),
        name: "bash".into(),
        summary: "echo unique-bash-body".into(),
        display: None,
    });
    bash.apply_event(&SessionEvent::ToolFinished {
        call_id: "b1".into(),
        name: "bash".into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: "echo unique-bash-body".into(),
        preview: "unique-bash-body\n".into(),
        preview_truncated: false,
        display: None,
    });
    let _ = bash.draw();
    assert!(
        painted_has(&bash, "unique-bash-body"),
        "default Run must include body at {width}x{height}: {:?}",
        painted_texts(&bash)
    );

    let mut edit = TuiView::headless_for_test(width, height);
    let display = Some(view_edit_display("src/edit.rs", "unique-edit-body"));
    edit.apply_event(&SessionEvent::ToolStarted {
        call_id: "e1".into(),
        name: "edit_file".into(),
        summary: "src/edit.rs".into(),
        display: display.clone(),
    });
    edit.apply_event(&SessionEvent::ToolFinished {
        call_id: "e1".into(),
        name: "edit_file".into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: "src/edit.rs".into(),
        preview: String::new(),
        preview_truncated: false,
        display,
    });
    let _ = edit.draw();
    assert!(
        painted_has(&edit, "unique-edit-body"),
        "default Edit must include body at {width}x{height}: {:?}",
        painted_texts(&edit)
    );

    let mut group = TuiView::headless_for_test(width, height);
    start_view_read(&mut group, "r1", "unique-a.rs", "unique-a-body");
    finish_view_read(&mut group, "r1", "unique-a.rs", "unique-a-body");
    start_view_read(&mut group, "r2", "unique-b.rs", "unique-b-body");
    finish_view_read(&mut group, "r2", "unique-b.rs", "unique-b-body");
    let _ = group.draw();
    let first = tool_id(&group, "r1");
    let second = tool_id(&group, "r2");
    assert!(!group.activity_state.expanded(first));
    assert_eq!(
        group.scrollback.interactive_targets(),
        vec![InteractionTarget::GroupHeader(first)]
    );
    let collapsed = painted_texts(&group);
    assert!(
        collapsed.iter().any(|line| line.contains("Read 2 files")),
        "{collapsed:?}"
    );
    assert!(
        collapsed
            .iter()
            .filter(|line| !line.trim().is_empty())
            .count()
            == 1,
        "default readonly group is one line: {collapsed:?}"
    );
    assert!(collapsed.iter().all(|line| !line.contains("unique-a-body")));
    assert!(collapsed.iter().all(|line| !line.contains("unique-b.rs")));

    group.focus = Focus::Scrollback;
    group.selection = Some(InteractionTarget::GroupHeader(first));
    group.handle_scrollback_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let _ = group.draw();
    let members = painted_texts(&group);
    assert!(members.iter().any(|line| line.contains("unique-a.rs")));
    assert!(members.iter().any(|line| line.contains("unique-b.rs")));
    assert!(members.iter().all(|line| !line.contains("unique-a-body")));
    assert!(members.iter().all(|line| !line.contains("unique-b-body")));
    let member_lines = members.len();

    group.selection = Some(InteractionTarget::Member(first));
    group.handle_scrollback_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let _ = group.draw();
    let one_body = painted_texts(&group);
    assert!(one_body.iter().any(|line| line.contains("unique-a-body")));
    assert!(one_body.iter().all(|line| !line.contains("unique-b-body")));
    assert!(
        one_body.len() > member_lines,
        "opening one member should only add that body: {one_body:?}"
    );
    assert!(matches!(
        group.transcript.entry(second),
        Some(TranscriptEntry::Tool {
            collapsed: true,
            ..
        })
    ));
}

fn assert_middle_search_stays_selectable(width: u16, height: u16) {
    let mut v = TuiView::headless_for_test(width, height);
    let long_read = (1..=40)
        .map(|n| format!("unique-long-read-{n}"))
        .collect::<Vec<_>>()
        .join("\n");
    finish_view_tool(&mut v, "seed", "read_file", "src/first.rs");
    start_view_read(&mut v, "r1", "src/long.rs", &long_read);
    finish_view_read(&mut v, "r1", "src/long.rs", &long_read);
    start_view_search(&mut v, "s1", "e2eMid", "e2eMidHit");
    finish_view_search(&mut v, "s1", "e2eMid", "e2eMidHit");
    start_view_read(&mut v, "r2", "src/tail.rs", "unique-tail-body");
    finish_view_read(&mut v, "r2", "src/tail.rs", "unique-tail-body");
    let group_id = tool_id(&v, "seed");
    let read_id = tool_id(&v, "r1");
    let search_id = tool_id(&v, "s1");
    v.transcript.set_collapsed(read_id, false);
    v.sync_scrollback();
    v.activity_state.set_expanded(group_id, true);
    v.follow = false;
    let _ = v.draw();

    let (search_start, _) = v
        .scrollback
        .target_span(InteractionTarget::Member(search_id))
        .expect("search span");
    v.scroll = search_start;
    v.anchor = v.scrollback.anchor_at(search_start);
    let _ = v.draw();

    let page = v.page.max(1) as usize;
    let in_view = v.scrollback.interactive_in_view(v.scroll, page);
    assert!(
        in_view.contains(&InteractionTarget::Member(search_id)),
        "visible Search must stay selectable at {width}x{height}: {in_view:?}"
    );
    assert!(
        !in_view.contains(&InteractionTarget::GroupHeader(group_id)),
        "scrolled-away group header must leave the view list at {width}x{height}: {in_view:?}"
    );
    assert_eq!(
        v.scrollback.line_hit(search_start).map(|hit| hit.target),
        Some(InteractionTarget::Member(search_id))
    );
    v.focus = Focus::Scrollback;
    v.selection = Some(InteractionTarget::Member(search_id));
    v.sync_scrollback();
    assert_eq!(
        v.selection,
        Some(InteractionTarget::Member(search_id)),
        "ordinary sync must not remap a visible member to the group header at {width}x{height}"
    );
    assert!(
        buffer_has(&v, "e2eMid"),
        "Search title should remain visible at {width}x{height}\n{}",
        v.test_backend()
    );
    assert!(
        !buffer_has(&v, "Read 2 files"),
        "group header should be offscreen at {width}x{height}\n{}",
        v.test_backend()
    );
}

async fn wait_clipboard(v: &mut TuiView, clipboard: &MemoryClipboard, n: usize) {
    for _ in 0..20 {
        v.tick(Instant::now());
        if clipboard.texts().len() >= n {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn select_permission_body(v: &mut TuiView, start: u16, end: u16, row: u16) {
    assert!(v.handle_crossterm(mouse_down(start, row)).is_none());
    assert!(v.handle_crossterm(mouse_drag(end, row)).is_none());
    assert!(v.handle_crossterm(mouse_up(end, row)).is_none());
}

fn edit_permission_preview(path: &str) -> tools::PermissionPreview {
    tools::PermissionPreview {
        requirement: Default::default(),
        source_agent_id: None,
        execution_owner: None,
        source_agent_path: None,
        source_session_id: None,
        classifier_reason: None,
        call_id: "edit-cancel".into(),
        summary: path.into(),
        display: Some(tools::ToolDisplayData::Edit(tools::EditDisplay {
            path: path.into(),
            kind: tools::EditKind::Update,
            prior_existence_unknown: false,
            additions: 1,
            deletions: 1,
            line_count: None,
            preview: None,
            hunks: vec![tools::DiffHunk {
                header: "@@ -1 +1 @@".into(),
                lines: vec![
                    tools::DiffLine {
                        old_line: Some(1),
                        new_line: None,
                        kind: tools::DiffLineKind::Delete,
                        text: "old_value".into(),
                    },
                    tools::DiffLine {
                        old_line: None,
                        new_line: Some(1),
                        kind: tools::DiffLineKind::Insert,
                        text: "new_value".into(),
                    },
                ],
            }],
        })),
    }
}

fn mention_temp_view(files: &[(&str, &str)]) -> (tempfile::TempDir, TuiView) {
    let dir = tempfile::tempdir().unwrap();
    for (rel, contents) in files {
        let path = dir.path().join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, contents).unwrap();
    }
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_header(None, dir.path());
    (dir, v)
}

fn type_chars(v: &mut TuiView, text: &str) {
    for ch in text.chars() {
        v.handle_crossterm(key(ch));
    }
}

fn span_containing<'a>(line: &'a Line<'static>, needle: &str) -> &'a Span<'static> {
    line.spans
        .iter()
        .find(|span| span.content.contains(needle))
        .unwrap_or_else(|| panic!("missing {needle:?} in {line:?}"))
}

fn assert_fg_only(span: &Span<'_>, color: (u8, u8, u8)) {
    assert_eq!(span.style.fg, Some(rgb(color)), "{span:?}");
    assert_eq!(span.style.bg, None, "{span:?}");
    assert!(
        !span.style.add_modifier.contains(Modifier::BOLD),
        "{span:?}"
    );
    assert!(!span.style.add_modifier.contains(Modifier::DIM), "{span:?}");
    assert!(
        !span.style.add_modifier.contains(Modifier::UNDERLINED),
        "{span:?}"
    );
}

fn assert_no_input_focus_bg(layout: &InputLayout) {
    for (i, line) in layout.lines.iter().enumerate() {
        for span in &line.spans {
            assert_ne!(span.style.bg, Some(rgb(BORDER_FOCUS)), "line {i} {span:?}");
        }
    }
}

fn layout_with_refs(buf: &str, inner: usize, rows: usize, refs: &[(usize, usize)]) -> InputLayout {
    layout_input(
        ThemePreference::Oscura,
        buf,
        buf.len(),
        inner,
        rows,
        "",
        refs,
        None,
        &[],
    )
}

fn line_text(line: &Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

fn card_body_gutter_cells(v: &TuiView) -> Vec<(String, Color)> {
    let body = v.geometry.card_layout.as_ref().expect("card").body;
    assert!(
        body.width > 0 && body.height > 0,
        "card body must be visible\n{}",
        v.test_backend()
    );
    let x = body.x.saturating_add(body.width.saturating_sub(1));
    let buf = v.test_backend().buffer();
    (0..body.height)
        .map(|row| {
            let cell = &buf[(x, body.y.saturating_add(row))];
            (cell.symbol().to_string(), cell.fg)
        })
        .collect()
}

fn seed_clickable_bash(v: &mut TuiView) {
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "help-click".into(),
        name: "bash".into(),
        summary: "echo help-click-target".into(),
        display: None,
    });
    v.apply_event(&SessionEvent::ToolFinished {
        call_id: "help-click".into(),
        name: "bash".into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: "echo help-click-target".into(),
        preview: "help-click-target\n".into(),
        preview_truncated: false,
        display: None,
    });
}

fn sample_status_lines() -> Vec<crate::ui::StatusLine> {
    vec![
        (crate::ui::StatusKey::Model, "gpt-5".into()),
        (crate::ui::StatusKey::Permission, "default".into()),
        (crate::ui::StatusKey::PromptCache, "on".into()),
        (crate::ui::StatusKey::Session, "sess-uuid".into()),
        (crate::ui::StatusKey::Cwd, "~/work".into()),
        (crate::ui::StatusKey::Endpoint, "api.example.com".into()),
    ]
}

struct SampleModel {
    current: String,
    entries: Vec<ModelPickerEntry>,
}

fn model_picker_entry(id: &str, name: &str) -> ModelPickerEntry {
    ModelPickerEntry {
        context_window: None,
        token: id.into(),
        model_id: id.into(),
        provider: String::new(),
        name: name.into(),
    }
}

fn sample_model_overlay() -> SampleModel {
    SampleModel {
        current: "gpt-5".into(),
        entries: vec![
            model_picker_entry("gpt-5", "GPT-5"),
            model_picker_entry("gpt-5-mini", "gpt-5-mini"),
        ],
    }
}

fn queued_view(id: &str, text: &str) -> QueuedPromptView {
    QueuedPromptView {
        prompt_id: id.into(),
        preview: text.into(),
        text: text.into(),
        image_spans: Vec::new(),
        kind: QueuedKind::Prompt,
        inject: false,
        leased: false,
    }
}

fn seed_two_queued(v: &mut TuiView) {
    v.set_queue(&PromptQueueView {
        unconfirmed: Vec::new(),
        running_prompt_id: Some("running".into()),
        queued: vec![queued_view("a", "alpha"), queued_view("b", "beta")],
    });
}

fn seed_queued_n(v: &mut TuiView, n: usize) {
    let queued = (0..n)
        .map(|i| queued_view(&format!("id-{i}"), &format!("queued-item-{i:02}")))
        .collect();
    v.set_queue(&PromptQueueView {
        unconfirmed: Vec::new(),
        running_prompt_id: Some("running".into()),
        queued,
    });
}

fn focus_queue(v: &mut TuiView) {
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
}

fn queue_row_with_span(text: &str, span: protocol::ImageSpan) -> QueuedPromptView {
    QueuedPromptView {
        prompt_id: "a".into(),
        preview: text.into(),
        text: text.into(),
        image_spans: vec![span],
        kind: QueuedKind::Prompt,
        inject: false,
        leased: false,
    }
}

fn open_row_for_edit(v: &mut TuiView, row: QueuedPromptView) {
    v.set_queue(&PromptQueueView {
        unconfirmed: Vec::new(),
        running_prompt_id: Some("running".into()),
        queued: vec![row],
    });
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 0;
}

fn fg_of_text(v: &TuiView, y: u16, needle: &str) -> Color {
    cell_of_text(v, y, needle).fg
}

fn cell_of_text<'a>(v: &'a TuiView, y: u16, needle: &str) -> &'a ratatui::buffer::Cell {
    let buf = v.test_backend().buffer();
    let mut assembled = String::new();
    let mut starts = Vec::new();
    for x in 0..buf.area().width {
        let symbol = buf[(x, y)].symbol();
        if symbol.is_empty() {
            continue;
        }
        starts.push((assembled.len(), x));
        assembled.push_str(symbol);
    }
    let byte_at = assembled.find(needle).unwrap_or_else(|| {
        panic!("missing {needle:?} in {:?}", buffer_row(v, y));
    });
    let x = starts
        .iter()
        .rev()
        .find(|(start, _)| *start <= byte_at)
        .map(|(_, x)| *x)
        .expect("column for needle");
    &buf[(x, y)]
}

fn buffer_row(v: &TuiView, y: u16) -> String {
    let buf = v.test_backend().buffer();
    let mut s = String::new();
    for x in 0..buf.area().width {
        s.push_str(buf[(x, y)].symbol());
    }
    s
}

fn buffer_row_in(v: &TuiView, area: Rect, y: u16) -> String {
    let buf = v.test_backend().buffer();
    (area.x..area.right())
        .map(|x| buf[(x, y)].symbol())
        .collect()
}

fn find_row_in(v: &TuiView, area: Rect, needle: &str) -> Option<u16> {
    (area.y..area.bottom()).find(|&y| buffer_row_in(v, area, y).contains(needle))
}

fn content_x(v: &TuiView) -> u16 {
    if v.geometry.transcript_area.width > 0 {
        v.geometry.transcript_area.x
    } else {
        v.geometry.input_area.x
    }
}

fn header_y(v: &TuiView) -> u16 {
    super::super::card::outer_vpad(v.height)
}

fn status_footer_row(v: &TuiView) -> u16 {
    let footer = v.geometry.footer_area;
    assert!(
        footer.height >= 2,
        "status footer row requires a two-row footer, got {footer:?}"
    );
    footer.y
}

fn row_above_input(v: &TuiView) -> (u16, String) {
    let input_y = v.geometry.input_area.y;
    assert!(
        input_y > 0 && v.geometry.input_area.height > 0,
        "input has no row above it\n{}",
        v.test_backend()
    );
    let y = input_y - 1;
    (y, buffer_row(v, y))
}

fn bash_status_header(expanded: bool) -> HeaderPresentation {
    HeaderPresentation {
        expanded,
        group: false,
        status_diamond: true,
        pulse_diamond: false,
        keep_expanded_bright: false,
    }
}

fn paint_thought_diamond(live: bool, tick: u64) -> Color {
    let line = PaintedLine {
        spans: vec![crate::tui::PaintedSpan {
            text: "◆".into(),
            style: SpanStyle {
                role: SpanRole::ToolIndicator,
                ..SpanStyle::default()
            },
            source_range: None,
        }],
        timestamp: None,
        style: LineStyle::ToolHeader(ToolStatus::Ok),
        anchor: AnchorPoint::Header,
        anchor_entry_id: None,
        selectable: None,
        copy_omit: Vec::new(),
        frame: ToolFrame::None,
        background: None,
        target: None,
        header: Some(HeaderPresentation {
            expanded: false,
            group: false,
            status_diamond: false,
            pulse_diamond: live,
            keep_expanded_bright: true,
        }),
    };
    let painted = paint_entry_line(line, 8, tick, 0, false, false, ThemePreference::Oscura);
    painted.spans[0].style.fg.expect("diamond fg")
}

fn paint_bash_diamond(status: ToolStatus, selected: bool, tick: u64) -> Color {
    paint_bash_diamond_at(status, selected, tick, true)
}

fn paint_bash_diamond_at(status: ToolStatus, selected: bool, tick: u64, expanded: bool) -> Color {
    let line = PaintedLine {
        spans: vec![crate::tui::PaintedSpan {
            text: "◆".into(),
            style: SpanStyle {
                role: SpanRole::ToolIndicator,
                ..SpanStyle::default()
            },
            source_range: None,
        }],
        timestamp: None,
        style: LineStyle::ToolHeader(status),
        anchor: AnchorPoint::Header,
        anchor_entry_id: None,
        selectable: None,
        copy_omit: Vec::new(),
        frame: ToolFrame::None,
        background: None,
        target: None,
        header: Some(bash_status_header(expanded)),
    };
    let painted = paint_entry_line(line, 8, tick, 0, false, selected, ThemePreference::Oscura);
    painted.spans[0].style.fg.expect("diamond fg")
}

fn expand_first_tool(v: &mut TuiView) {
    let id = v.transcript.interactive_ids()[0];
    v.transcript.set_collapsed(id, false);
}

fn tool_rail_colors(v: &TuiView) -> Vec<(u16, Color)> {
    let buf = v.test_backend().buffer();
    let start = find_row(v, "Run").expect("tool header");
    let mut colors = Vec::new();
    for y in start..buf.area().height {
        let row = buffer_row(v, y);
        if !row.contains('│') {
            if !colors.is_empty() && row.trim().is_empty() {
                break;
            }
            continue;
        }
        let x = (0..buf.area().width)
            .find(|&x| buf[(x, y)].symbol() == "│")
            .expect("rail column");
        colors.push((y, buf[(x, y)].fg));
    }
    colors
}

fn status_line_text(line: &Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

fn fill_users(v: &mut TuiView, n: usize) {
    for i in 0..n {
        v.echo_user(&format!("line {i}"));
    }
}

fn pin_viewport_to(v: &mut TuiView, target: InteractionTarget) {
    v.sync_scrollback();
    let (start, _) = v
        .scrollback
        .target_span(target)
        .expect("pinned target span");
    v.follow = false;
    v.scroll = start;
    v.anchor = v.scrollback.anchor_at(start);
}

fn buffer_has(v: &TuiView, needle: &str) -> bool {
    (0..v.test_backend().buffer().area().height).any(|y| buffer_row(v, y).contains(needle))
}

fn popup_has(v: &TuiView, needle: &str) -> bool {
    let Some(popup) = v.overlays.modal_chrome.popup_area else {
        return false;
    };
    let buf = v.test_backend().buffer();
    (popup.y..popup.bottom()).any(|y| {
        let mut row = String::new();
        for x in popup.x..popup.right() {
            row.push_str(buf[(x, y)].symbol());
        }
        row.contains(needle)
    })
}

fn card_has(v: &TuiView, needle: &str) -> bool {
    let Some(card) = v.geometry.card_layout.as_ref() else {
        return false;
    };
    let buf = v.test_backend().buffer();
    (card.outer.y..card.outer.bottom()).any(|y| {
        let mut row = String::new();
        for x in card.outer.x..card.outer.right() {
            row.push_str(buf[(x, y)].symbol());
        }
        row.contains(needle)
    })
}

fn popup_col_of(v: &TuiView, y: u16, needle: &str) -> u16 {
    let popup = v.overlays.modal_chrome.popup_area.expect("popup");
    let buf = v.test_backend().buffer();
    for x in popup.x..popup.right() {
        let mut s = String::new();
        for col in x..popup.right() {
            s.push_str(buf[(col, y)].symbol());
        }
        if s.starts_with(needle) {
            return x;
        }
    }
    panic!("needle {needle:?} not found as a cell-prefix on y={y}");
}

fn buffer_text(v: &TuiView) -> String {
    (0..v.test_backend().buffer().area().height)
        .map(|y| buffer_row(v, y))
        .collect::<Vec<_>>()
        .join("\n")
}

fn find_row(v: &TuiView, needle: &str) -> Option<u16> {
    (0..v.test_backend().buffer().area().height).find(|&y| buffer_row(v, y).contains(needle))
}

fn assert_cue_centered(v: &TuiView, label: &str) {
    let y = find_row(v, label).unwrap_or_else(|| {
        panic!("missing cue {label:?}\n{}", v.test_backend());
    });
    let buffer = v.test_backend().buffer();
    let width = buffer.area().width;
    let bg = rgb(crate::tui::cue_palette(v.theme).bg);
    let mut start = None;
    let mut end = 0u16;
    for x in 0..width {
        if buffer[(x, y)].bg == bg {
            if start.is_none() {
                start = Some(x);
            }
            end = x + 1;
        } else if start.is_some() {
            break;
        }
    }
    let start =
        start.unwrap_or_else(|| panic!("cue pill missing theme background\n{}", v.test_backend()));
    let span = end - start;
    let expected = width.saturating_sub(span) / 2;
    assert_eq!(
        start,
        expected,
        "cue pill should be centered on row {y}\n{}",
        v.test_backend()
    );
    let mut text = String::new();
    for x in start..end {
        text.push_str(buffer[(x, y)].symbol());
    }
    assert!(
        text.contains(label),
        "pill {text:?} should contain {label:?}\n{}",
        v.test_backend()
    );
}

fn find_visual_row(v: &TuiView, needle: &str) -> Option<u16> {
    (0..v.test_backend().buffer().area().height).find(|&y| visual_buffer_row(v, y).contains(needle))
}

fn visual_buffer_row(v: &TuiView, y: u16) -> String {
    let buffer = v.test_backend().buffer();
    let mut text = String::new();
    let mut x = 0u16;
    while x < buffer.area().width {
        let symbol = buffer[(x, y)].symbol();
        text.push_str(symbol);
        x = x.saturating_add(UnicodeWidthStr::width(symbol).max(1) as u16);
    }
    text
}

fn mouse_down(column: u16, row: u16) -> Event {
    Event::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column,
        row,
        modifiers: KeyModifiers::NONE,
    })
}

fn mouse_scroll(kind: MouseEventKind, column: u16, row: u16) -> Event {
    Event::Mouse(MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    })
}

fn mouse_move(column: u16, row: u16) -> Event {
    Event::Mouse(MouseEvent {
        kind: MouseEventKind::Moved,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    })
}

fn mouse_drag(column: u16, row: u16) -> Event {
    Event::Mouse(MouseEvent {
        kind: MouseEventKind::Drag(MouseButton::Left),
        column,
        row,
        modifiers: KeyModifiers::NONE,
    })
}

fn mouse_up(column: u16, row: u16) -> Event {
    Event::Mouse(MouseEvent {
        kind: MouseEventKind::Up(MouseButton::Left),
        column,
        row,
        modifiers: KeyModifiers::NONE,
    })
}

fn resume_entries() -> [SessionPickerEntry; 3] {
    [
        picker_entry("/tmp/alpha.jsonl", "Alpha one", "just now"),
        picker_entry("/tmp/beta.jsonl", "Beta two", "1m ago"),
        picker_entry("/tmp/gamma.jsonl", "Gamma three", "2h ago"),
    ]
}

fn overlay_skill(enabled: bool, user_invocable: bool) -> SkillInfo {
    SkillInfo {
        name: "review".into(),
        description: "Review the diff.".into(),
        path: PathBuf::from("/repo/.tandrio/skills/review/SKILL.md"),
        base_directory: PathBuf::from("/repo/.tandrio/skills/review"),
        model_base_directory: ".tandrio/skills/review".into(),
        source: "/repo/.tandrio/skills".into(),
        model_source: ".tandrio/skills".into(),
        hash: "h".into(),
        enabled,
        user_invocable,
        disable_model_invocation: false,
        argument_hint: None,
    }
}

fn overlay_item(skill: SkillInfo, group: SkillModalGroup) -> SkillsOverlayItem {
    SkillsOverlayItem::Skill { skill, group }
}

fn cell_symbol(v: &TuiView, x: u16, y: u16) -> String {
    v.test_backend().buffer()[(x, y)].symbol().to_string()
}

fn box_right_x(v: &TuiView) -> u16 {
    v.test_backend().buffer().area().width.saturating_sub(1)
}

fn assert_no_dashed_box(v: &TuiView) {
    let buf = v.test_backend().buffer();
    let right = box_right_x(v);
    for y in 0..buf.area().height {
        for x in [0, right] {
            assert_ne!(
                buf[(x, y)].symbol(),
                "┆",
                "selection box must stay solid, dashed at ({x},{y})\n{}",
                v.test_backend()
            );
        }
    }
}

async fn tick_until_toast(v: &mut TuiView, needle: &str) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        v.tick(Instant::now());
        if buffer_has(v, needle) {
            return;
        }
        if Instant::now() >= deadline {
            panic!(
                "timed out waiting for toast {needle:?}\n{}",
                v.test_backend()
            );
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn transcript_blob(v: &TuiView) -> String {
    format!("{:?}", v.transcript.entries())
}

fn assert_no_horizontal_overflow(v: &TuiView) {
    let buf = v.test_backend().buffer();
    let width = buf.area().width;
    for y in 0..buf.area().height {
        let mut used = 0usize;
        let mut x = 0u16;
        while x < width {
            let symbol = buf[(x, y)].symbol();
            if symbol.is_empty() {
                x = x.saturating_add(1);
                continue;
            }
            let w = UnicodeWidthStr::width(symbol).max(1) as u16;
            used = used.saturating_add(w as usize);
            x = x.saturating_add(w);
        }
        assert!(
            used <= width as usize,
            "row {y} overflows ({used} > {width})\n{}",
            v.test_backend()
        );
    }
}

fn buffer_blob(v: &TuiView) -> String {
    let buf = v.test_backend().buffer();
    let width = buf.area().width;
    (0..buf.area().height)
        .map(|y| {
            let mut s = String::new();
            let mut x = 0u16;
            while x < width {
                let symbol = buf[(x, y)].symbol();
                if symbol.is_empty() {
                    x = x.saturating_add(1);
                    continue;
                }
                let w = UnicodeWidthStr::width(symbol).max(1) as u16;
                s.push_str(symbol);
                x = x.saturating_add(w);
            }
            s
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn assert_visible_rich_markdown(v: &TuiView) {
    let blob = buffer_blob(v);
    assert!(
        blob.contains("docs"),
        "link label missing\n{}",
        v.test_backend()
    );
    assert!(
        blob.contains("code"),
        "inline code missing\n{}",
        v.test_backend()
    );
    assert!(blob.contains("bold"), "bold missing\n{}", v.test_backend());
    assert!(blob.contains("你好"), "CJK missing\n{}", v.test_backend());
    assert!(blob.contains("👨‍👩‍👧‍👦"), "emoji missing\n{}", v.test_backend());
    assert!(
        blob.contains("http://example.com"),
        "link URL must be visible\n{}",
        v.test_backend()
    );

    let buf = v.test_backend().buffer();
    let mut underlined = String::new();
    let mut saw_code = false;
    let mut saw_bold = false;
    for y in 0..buf.area().height {
        let row = buffer_row(v, y);
        for x in 0..buf.area().width {
            let cell = &buf[(x, y)];
            let ch = cell.symbol();
            if ch == " " || ch.is_empty() {
                continue;
            }
            if cell.modifier.contains(Modifier::UNDERLINED) {
                underlined.push_str(ch);
            }
            if cell.fg == rgb(ACCENT_PRIMARY) && row.contains("code") && "code".contains(ch) {
                saw_code = true;
                assert!(
                    !cell.modifier.contains(Modifier::UNDERLINED),
                    "code must not be underlined\n{row}"
                );
            }
            if cell.modifier.contains(Modifier::BOLD) && row.contains("bold") && "bold".contains(ch)
            {
                saw_bold = true;
            }
        }
    }
    assert!(
        underlined.contains("docs"),
        "link cells must be underlined: {underlined:?}\n{}",
        v.test_backend()
    );
    assert!(
        saw_code,
        "code cells missing from the visible buffer\n{}",
        v.test_backend()
    );
    assert!(
        saw_bold,
        "bold cells missing from the visible buffer\n{}",
        v.test_backend()
    );
}

fn rich_markdown() -> &'static str {
    "see [docs](http://example.com) and `code` **bold** 你好 👨‍👩‍👧‍👦"
}

fn readonly_group_items(user: &str, files: &[&str]) -> Vec<ConversationItem> {
    let calls = files
        .iter()
        .enumerate()
        .map(|(index, path)| protocol::ToolCall {
            id: format!("r{index}"),
            name: "read_file".into(),
            arguments: serde_json::json!({ "file_path": path }).to_string(),
        })
        .collect::<Vec<_>>();
    let mut items = vec![
        ConversationItem::user(user),
        ConversationItem::assistant("", calls),
    ];
    items.extend(files.iter().enumerate().map(|(index, path)| {
        ConversationItem::tool_result(format!("r{index}"), format!("1|// {path}"))
    }));
    items
}

fn mcp_display(result: &str, truncated: bool, unknown: bool) -> tools::ToolDisplayData {
    tools::ToolDisplayData::Mcp(tools::McpDisplay {
        version: 1,
        server: "docs".into(),
        tool: "search".into(),
        arguments_preview: r#"{"q":"中文查询很长很长很长"}"#.into(),
        arguments_truncated: false,
        result_preview: result.into(),
        result_truncated: truncated,
        result_unknown: unknown,
    })
}

fn apply_mcp(
    v: &mut TuiView,
    call_id: &str,
    summary: &str,
    display: tools::ToolDisplayData,
    finished: Option<(InvocationOutcome, &str)>,
) {
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: call_id.into(),
        name: "docs__search".into(),
        summary: summary.into(),
        display: Some(display.clone()),
    });
    if let Some((outcome, preview)) = finished {
        v.apply_event(&SessionEvent::ToolFinished {
            call_id: call_id.into(),
            name: "docs__search".into(),
            ok: outcome == InvocationOutcome::Succeeded,
            outcome,
            summary: String::new(),
            preview: preview.into(),
            preview_truncated: false,
            display: Some(display),
        });
    }
}

fn skill_display(body: &str) -> tools::ToolDisplayData {
    tools::ToolDisplayData::Skill(tools::SkillDisplay {
        version: 1,
        name: "review".into(),
        source: "project".into(),
        base_directory: "/repo/.tandrio/skills/review".into(),
        args_preview: "src".into(),
        body_preview: body.into(),
        body_truncated: false,
    })
}

fn footer_row(v: &TuiView) -> u16 {
    let footer = v.geometry.footer_area;
    if footer.height > 0 {
        footer.bottom().saturating_sub(1)
    } else {
        v.height.saturating_sub(1)
    }
}

fn user_row(v: &TuiView, needle: &str) -> u16 {
    find_row(v, needle).unwrap_or_else(|| {
        panic!("missing user row {needle:?}\n{}", v.test_backend());
    })
}

fn assistant_row(v: &TuiView, needle: &str) -> u16 {
    find_row(v, needle).unwrap_or_else(|| {
        panic!("missing assistant row {needle:?}\n{}", v.test_backend());
    })
}

fn first_blank_cell(v: &TuiView) -> (u16, u16) {
    let skip = [
        header_y(v),
        user_row(v, "user-body"),
        assistant_row(v, "assistant-body"),
        footer_row(v),
    ];
    let buf = v.test_backend().buffer();
    for y in 0..buf.area().height {
        if skip.contains(&y) {
            continue;
        }
        for x in 0..buf.area().width {
            if buf[(x, y)].symbol() == " " {
                return (x, y);
            }
        }
    }
    panic!("no blank cell\n{}", v.test_backend());
}

fn assert_narrow_yn_footer(v: &TuiView, label: &str) {
    let footer = buffer_row(v, footer_row(v));
    assert!(
        footer.contains('y') && footer.contains("Esc"),
        "{label} width-20 footer must keep y/Esc, got {footer:?}\n{}",
        v.test_backend()
    );
    assert!(
        !footer.contains("Enter"),
        "{label} width-20 footer must not advertise Enter, got {footer:?}\n{}",
        v.test_backend()
    );
}

fn cursor_cell_after(v: &TuiView, needle: &str) -> (Color, Color) {
    let y = find_row(v, needle).expect(needle);
    let buf = v.test_backend().buffer();
    let mut assembled = String::new();
    let mut starts = Vec::new();
    for x in 0..buf.area().width {
        let symbol = buf[(x, y)].symbol();
        if symbol.is_empty() {
            continue;
        }
        starts.push((assembled.len(), x));
        assembled.push_str(symbol);
    }
    let byte_at = assembled.find(needle).expect(needle) + needle.len();
    let x = starts
        .iter()
        .find(|(start, _)| *start == byte_at)
        .or_else(|| starts.iter().find(|(start, _)| *start >= byte_at))
        .map(|(_, x)| *x)
        .expect("column after needle");
    (buf[(x, y)].fg, buf[(x, y)].bg)
}

fn tiny_png() -> Vec<u8> {
    vec![
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 2,
        0, 0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99, 224, 81, 178, 0, 0,
        0, 164, 0, 103, 152, 208, 224, 152, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ]
}

fn ctrl_v_key() -> Event {
    Event::Key(KeyEvent::new(
        KeyCode::Char('V'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    ))
}

async fn view_with_image_store() -> (TuiView, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let chat = chat::ChatStateHandle::spawn(dir.path().join("session.jsonl"), "sys".into())
        .await
        .expect("chat");
    let store = chat.image_store().expect("shared image store");
    let mut view = TuiView::headless_for_test(80, 24);
    view.install_session_image_store("sess-clip", Some(store));
    (view, dir)
}

async fn tick_until_paste_settled(v: &mut TuiView) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        v.tick(Instant::now());
        if v.paste_in_flight == 0 {
            return;
        }
        if Instant::now() >= deadline {
            panic!(
                "timed out waiting for clipboard paste\n{}",
                v.test_backend()
            );
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn wait_until_clipboard_started(clipboard: &GatedImageClipboard) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while !clipboard.started() {
        if Instant::now() >= deadline {
            panic!("clipboard read did not start");
        }
        tokio::task::yield_now().await;
    }
}

fn image_dir_entries(dir: &std::path::Path) -> Vec<std::ffi::OsString> {
    let image_dir = chat::image_dir_for(&dir.join("session.jsonl"));
    let mut names = Vec::new();
    let entries = match std::fs::read_dir(&image_dir) {
        Ok(entries) => entries,
        Err(_) => return names,
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => continue,
        };
        names.push(entry.file_name());
    }
    names
}

#[test]
fn footer_hides_compatibility_limit() {
    assert_eq!(footer_tokens(Some(31250), None), fmt_tokens(31250));
    assert_eq!(footer_tokens(None, Some(64000)), "");
    assert_eq!(
        footer_tokens(Some(1), Some(256000)),
        format!("{} / {}", fmt_tokens(1), fmt_tokens(256000))
    );
}

mod activity;
mod baselines;
mod composer;
mod hints;
mod modals;
mod navigation;
mod overlay_layout;
mod permission;
mod queue;
mod rail;
mod rendering;
mod search;
mod session;
mod slash_menu;
mod subagents;
mod ux;
