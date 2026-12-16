use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use super::overlay_blocks_modified_char;
use crate::config::ThemePreference;
use crate::tui::app::{compose_style_with_theme, truncate_cols, TuiView};
use crate::tui::card::{
    permission_digit_index, permission_title, truncate_width, wrap_card_lines, PermissionCardState,
    PermissionChoice, PermissionFocus, PERMISSION_DOUBLE_CLICK_MS,
};
use crate::tui::clipboard::CopyKind;
use crate::tui::input_box::edit_window;
use crate::tui::text_selection::{
    point_for_column, selected_cell_range, selected_text, SelectableLine, SelectionJoiner,
    TextPoint, TextSelection,
};
use crate::tui::LineStyle;
use crate::ui::{InputEvent, PermissionAction, SessionView};

#[derive(Clone, Debug)]
pub(crate) struct PermissionTextSelectionState {
    pub selection: TextSelection,
    pub dragging: bool,
    pub area: Rect,
    pub lines: Vec<Option<SelectableLine>>,
}

fn emit_choice_event(view: &mut TuiView, choice: PermissionChoice) -> Option<InputEvent> {
    let prompt_id = view.permission.as_ref().and_then(|state| state.prompt_id);
    if let Some(prompt_id) = prompt_id {
        return Some(InputEvent::PermissionAction {
            prompt_id,
            action: choice.action(),
        });
    }
    if choice.key == 'c' {
        if let Some(state) = view.permission.as_mut().filter(|s| s.can_guide) {
            state.guidance_active = true;
            state.hovered = None;
            view.permission_text_selection = None;
            return None;
        }
    }
    Some(InputEvent::Line(choice.submit.into()))
}

fn scroll_guidance_or_card_body(view: &mut TuiView, step: i32) {
    if view.permission.as_ref().is_some_and(|s| s.edit_preview) {
        if !view.subagent_view_stack.is_empty() {
            view.scroll_subagent_view(step);
        } else {
            view.scroll_by(step);
        }
    } else {
        scroll(view, step);
    }
}

fn handle_guidance_key(view: &mut TuiView, key: KeyEvent) -> Option<InputEvent> {
    match key.code {
        KeyCode::PageUp => {
            let step = if view.permission.as_ref().is_some_and(|s| s.edit_preview) {
                view.transcript_page_step()
            } else {
                page(view) as i32
            };
            scroll_guidance_or_card_body(view, -step);
            return None;
        }
        KeyCode::PageDown => {
            let step = if view.permission.as_ref().is_some_and(|s| s.edit_preview) {
                view.transcript_page_step()
            } else {
                page(view) as i32
            };
            scroll_guidance_or_card_body(view, step);
            return None;
        }
        _ => {}
    }
    if overlay_blocks_modified_char(&key) {
        return None;
    }
    let prompt_id = view.permission.as_ref()?.prompt_id;
    match key.code {
        KeyCode::Esc => {
            view.last_permission_click = None;
            view.permission_press = None;
            if let Some(prompt_id) = prompt_id {
                Some(InputEvent::PermissionAction {
                    prompt_id,
                    action: PermissionAction::CancelGuidance,
                })
            } else {
                if let Some(state) = view.permission.as_mut() {
                    state.guidance_active = false;
                }
                view.permission_text_selection = None;
                None
            }
        }
        KeyCode::Enter
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            let text = view
                .permission
                .as_ref()
                .map(|s| s.guidance_editor.buffer.clone())
                .unwrap_or_default();
            if text.trim().is_empty() {
                return None;
            }
            if let Some(prompt_id) = prompt_id {
                Some(InputEvent::PermissionAction {
                    prompt_id,
                    action: PermissionAction::SubmitGuidance(text),
                })
            } else {
                Some(InputEvent::Line(text))
            }
        }
        KeyCode::Backspace => {
            if let Some(state) = view.permission.as_mut() {
                state.guidance_editor.backspace();
            }
            None
        }
        KeyCode::Delete => {
            if let Some(state) = view.permission.as_mut() {
                state.guidance_editor.delete();
            }
            None
        }
        KeyCode::Left => {
            if let Some(state) = view.permission.as_mut() {
                state.guidance_editor.move_left();
            }
            None
        }
        KeyCode::Right => {
            if let Some(state) = view.permission.as_mut() {
                state.guidance_editor.move_right();
            }
            None
        }
        KeyCode::Home => {
            if let Some(state) = view.permission.as_mut() {
                state.guidance_editor.move_home();
            }
            None
        }
        KeyCode::End => {
            if let Some(state) = view.permission.as_mut() {
                state.guidance_editor.move_end();
            }
            None
        }
        KeyCode::Char(c) if !c.is_control() => {
            if let Some(state) = view.permission.as_mut() {
                state.guidance_editor.insert_char(c);
            }
            None
        }
        _ => None,
    }
}

pub(crate) fn handle_key(view: &mut TuiView, key: KeyEvent) -> Option<InputEvent> {
    if key.code == KeyCode::Tab && key.modifiers.is_empty() {
        view.clear_permission_shortcut_hint();
    }
    if view
        .permission
        .as_ref()
        .is_some_and(|state| state.guidance_active)
    {
        return handle_guidance_key(view, key);
    }
    let state = view.permission.as_ref()?;
    let choices = state.choices();
    let shortcut = match key.code {
        KeyCode::Char(ch) => permission_digit_index(ch)
            .filter(|&idx| idx < choices.len())
            .or_else(|| {
                choices
                    .iter()
                    .position(|choice| choice.key == ch.to_ascii_lowercase())
            }),
        _ => None,
    };
    if overlay_blocks_modified_char(&key) {
        return None;
    }
    match key.code {
        KeyCode::PageUp | KeyCode::PageDown if view.overlays.rewind.is_some() => None,
        KeyCode::PageUp | KeyCode::PageDown if !context_visible(view) => {
            let step = page(view) as i32;
            scroll(
                view,
                if key.code == KeyCode::PageDown {
                    step
                } else {
                    -step
                },
            );
            None
        }
        KeyCode::PageUp if view.permission.as_ref().is_some_and(|s| s.edit_preview) => {
            let step = view.transcript_page_step();
            if !view.subagent_view_stack.is_empty() {
                view.scroll_subagent_view(-step);
            } else {
                view.scroll_by(-step);
            }
            None
        }
        KeyCode::PageDown if view.permission.as_ref().is_some_and(|s| s.edit_preview) => {
            let step = view.transcript_page_step();
            if !view.subagent_view_stack.is_empty() {
                view.scroll_subagent_view(step);
            } else {
                view.scroll_by(step);
            }
            None
        }
        KeyCode::Up | KeyCode::Char('k' | 'K')
            if view.permission.as_ref().is_some_and(|s| s.edit_preview) =>
        {
            if !view.subagent_view_stack.is_empty() {
                view.scroll_subagent_view(-1);
            } else {
                view.scroll_by(-1);
            }
            None
        }
        KeyCode::Down | KeyCode::Char('j' | 'J')
            if view.permission.as_ref().is_some_and(|s| s.edit_preview) =>
        {
            if !view.subagent_view_stack.is_empty() {
                view.scroll_subagent_view(1);
            } else {
                view.scroll_by(1);
            }
            None
        }
        KeyCode::PageUp => {
            scroll(view, -(page(view) as i32));
            None
        }
        KeyCode::PageDown => {
            scroll(view, page(view) as i32);
            None
        }
        KeyCode::Up | KeyCode::Char('k' | 'K') => {
            move_selection(view, -1);
            None
        }
        KeyCode::Down | KeyCode::Char('j' | 'J') => {
            move_selection(view, 1);
            None
        }
        KeyCode::Left | KeyCode::Right if state.classifier_reason.is_some() => {
            let state = view.permission.as_mut()?;
            state.expanded = key.code == KeyCode::Right;
            state.body_scroll = 0;
            view.permission_text_selection = None;
            None
        }
        KeyCode::Left | KeyCode::Right => None,
        KeyCode::Enter if key.modifiers.contains(KeyModifiers::CONTROL) => None,
        KeyCode::Enter => submit_selection(view),
        KeyCode::Esc => {
            view.last_permission_click = None;
            view.permission_press = None;
            if let Some(prompt_id) = view.permission.as_ref().and_then(|s| s.prompt_id) {
                Some(InputEvent::PermissionAction {
                    prompt_id,
                    action: PermissionAction::Deny,
                })
            } else {
                Some(InputEvent::Line("n".into()))
            }
        }
        KeyCode::Char(_) => submit_index(view, shortcut?),
        _ => None,
    }
}

pub(crate) fn review_hint(view: &TuiView) -> Option<&'static str> {
    let Some((layout, action)) = view.permission_layout() else {
        return Some("Resize");
    };
    if view.width < 20 || view.height < 7 || layout.visible_body.is_empty() || action.is_empty() {
        Some("Resize")
    } else if layout.visible_body.end <= action.start {
        Some("PgDn review")
    } else if layout.visible_body.start >= action.end {
        Some("PgUp review")
    } else {
        None
    }
}

pub(crate) fn context_visible(view: &TuiView) -> bool {
    review_hint(view).is_none()
}

pub(crate) fn begin_text_selection(view: &mut TuiView, column: u16, row: u16) {
    let Some((area, lines)) = selectable_lines(view) else {
        return;
    };
    if !area.contains(Position::new(column, row)) {
        return;
    }
    let Some(point) = text_point_at(&area, &lines, column, row, false, None) else {
        return;
    };
    view.permission_text_selection = Some(PermissionTextSelectionState {
        selection: TextSelection {
            anchor: point,
            head: point,
        },
        dragging: false,
        area,
        lines,
    });
}

pub(crate) fn copy_selection_if_requested(view: &mut TuiView, key: &KeyEvent) -> bool {
    if !is_copy_chord(key) {
        return false;
    }
    copy_selection(view)
}

pub(crate) fn copy_selection(view: &mut TuiView) -> bool {
    let Some(state) = view.permission_text_selection.as_ref() else {
        return false;
    };
    if !state.dragging {
        return false;
    }
    let selection = state.selection;
    let lines = state.lines.clone();
    let Some(text) = selected_text(selection, |line| {
        lines.get(line).and_then(|line| line.clone())
    }) else {
        return false;
    };
    if text.is_empty() {
        return false;
    }
    view.spawn_copy(CopyKind::Selection, text);
    true
}

pub(crate) fn update_text_selection(view: &mut TuiView, column: u16, row: u16) {
    let Some(state) = view.permission_text_selection.as_ref() else {
        return;
    };
    let Some(point) = text_point_at(
        &state.area,
        &state.lines,
        column,
        row,
        false,
        Some(state.selection.anchor),
    ) else {
        return;
    };
    if let Some(state) = view.permission_text_selection.as_mut() {
        state.selection.head = point;
        state.dragging = !state.selection.is_empty();
        if state.dragging {
            view.permission_press = None;
            view.last_permission_click = None;
        }
    }
}

pub(crate) fn selectable_lines(view: &TuiView) -> Option<(Rect, Vec<Option<SelectableLine>>)> {
    let state = view.permission.as_ref()?;
    let layout = view.geometry.card_layout.as_ref()?;
    if layout.outer.width == 0 || layout.outer.height == 0 {
        return None;
    }
    let area = layout.outer;
    let mut lines = vec![None; area.height as usize];
    let mut insert = |rect: Rect, row: usize, text: String, joiner: SelectionJoiner| {
        let y = rect.y.saturating_add(row as u16);
        let Some(index) = y.checked_sub(area.y).map(usize::from) else {
            return;
        };
        if index >= lines.len() {
            return;
        }
        lines[index] = Some(SelectableLine {
            text: text.trim_end().to_string(),
            display_start: rect.x.saturating_sub(area.x) as usize,
            joiner,
        });
    };

    if layout.header.height > 0 {
        insert(
            layout.header,
            0,
            truncate_cols(permission_title(area.width), layout.header.width as usize),
            SelectionJoiner::Newline,
        );
    }
    if layout.header.height > 1 {
        insert(
            layout.header,
            1,
            truncate_cols(&state.header_tool_line(), layout.header.width as usize),
            SelectionJoiner::Newline,
        );
    }

    let body_lines = body_rows_with_joiners(view.theme, state, layout.body.width as usize).rows;
    for row in 0..layout.body.height as usize {
        let text = body_lines
            .get(layout.visible_body.start.saturating_add(row))
            .map(|(line, _)| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .unwrap_or_default();
        let joiner = body_lines
            .get(layout.visible_body.start.saturating_add(row))
            .map(|(_, joiner)| *joiner)
            .unwrap_or(SelectionJoiner::Newline);
        insert(layout.body, row, text, joiner);
    }

    let footer_rows = state.footer_rows(view.theme, layout.footer.width as usize);
    for (row, entry) in layout
        .visible_footer
        .clone()
        .filter_map(|idx| footer_rows.get(idx))
        .enumerate()
    {
        insert(
            layout.footer,
            row,
            entry.text.clone(),
            SelectionJoiner::Newline,
        );
    }
    Some((area, lines))
}

pub(crate) fn guidance_cursor_col(state: &PermissionCardState, width: usize) -> Option<u16> {
    if !state.guidance_active || width == 0 {
        return None;
    }
    let budget = width.saturating_sub(2);
    let (_, col) = edit_window(
        &state.guidance_editor.buffer,
        state.guidance_editor.cursor,
        budget,
    );
    Some(2u16.saturating_add(col as u16))
}

pub(crate) fn move_selection(view: &mut TuiView, delta: i32) {
    view.permission_text_selection = None;
    if let Some(state) = view.permission.as_mut() {
        state.move_selection(delta);
        view.last_permission_click = None;
        view.permission_press = None;
    }
}

pub(crate) fn submit_selection(view: &mut TuiView) -> Option<InputEvent> {
    let idx = view.permission.as_ref().map(|state| state.selected)?;
    submit_index(view, idx)
}

pub(crate) fn submit_index(view: &mut TuiView, idx: usize) -> Option<InputEvent> {
    let state = view.permission.as_ref()?;
    if state.guidance_active || state.focus != PermissionFocus::Review {
        return None;
    }
    let choice = *state.choices().get(idx)?;
    if choice.key != 'n' && !view.permission_presented() {
        return None;
    }
    if choice.key != 'n' && !context_visible(view) {
        return None;
    }
    let state = view.permission.as_mut()?;
    state.select(idx);
    view.last_permission_click = None;
    view.permission_press = None;
    emit_choice_event(view, choice)
}

pub(crate) fn handle_hover(view: &mut TuiView, col: u16, row: u16) {
    if view.permission.is_none() {
        return;
    }
    let pos = Position::new(col, row);
    let hovered = view.geometry.card_layout.as_ref().and_then(|layout| {
        layout
            .row_hits
            .iter()
            .find(|(_, rect)| rect.contains(pos))
            .map(|(idx, _)| *idx)
    });
    if let Some(state) = view.permission.as_mut() {
        if state.hovered != hovered {
            state.hovered = hovered;
        }
    }
}

pub(crate) fn handle_click(view: &mut TuiView, pos: Position) -> Option<InputEvent> {
    let idx = view.geometry.card_layout.as_ref().and_then(|layout| {
        layout
            .row_hits
            .iter()
            .find(|(_, rect)| rect.contains(pos))
            .map(|(idx, _)| *idx)
    });
    let Some(idx) = idx else {
        view.permission_press = None;
        view.last_permission_click = None;
        return None;
    };
    let state = view.permission.as_mut()?;
    state.choices().get(idx)?;
    state.focus = PermissionFocus::Review;
    state.select(idx);
    state.hovered = Some(idx);
    view.permission_press = Some(idx);
    None
}

pub(crate) fn handle_release(view: &mut TuiView, pos: Position) -> Option<InputEvent> {
    let pressed = view.permission_press.take()?;
    let idx = view.geometry.card_layout.as_ref().and_then(|layout| {
        layout
            .row_hits
            .iter()
            .find(|(_, rect)| rect.contains(pos))
            .map(|(idx, _)| *idx)
    })?;
    if idx != pressed {
        view.last_permission_click = None;
        return None;
    }
    let now = Instant::now();
    let is_double = view
        .last_permission_click
        .is_some_and(|(prev_at, prev_idx)| {
            prev_idx == idx && now.duration_since(prev_at).as_millis() < PERMISSION_DOUBLE_CLICK_MS
        });
    if is_double {
        view.last_permission_click = None;
        return submit_index(view, idx);
    }
    view.last_permission_click = Some((now, idx));
    None
}

pub(crate) fn scroll(view: &mut TuiView, delta: i32) {
    view.permission_text_selection = None;
    view.permission_press = None;
    view.last_permission_click = None;
    let fallback_inner = view.content_cols().saturating_sub(3);
    let Some(state) = view.permission.as_mut() else {
        return;
    };
    let visible = view
        .geometry
        .card_layout
        .as_ref()
        .map(|layout| layout.body.height as usize)
        .unwrap_or(1)
        .max(1);
    let inner = view
        .geometry
        .card_layout
        .as_ref()
        .map(|layout| layout.body.width as usize)
        .unwrap_or(fallback_inner);
    if !state.expanded && state.classifier_reason.is_none() {
        let collapsed_len = body_rows(view.theme, state, inner).len();
        state.expanded = true;
        let expanded_len = body_rows(view.theme, state, inner).len();
        if collapsed_len < expanded_len {
            state.body_scroll = 0;
            return;
        }
    }
    let body_len = body_rows(view.theme, state, inner).len();
    state.scroll_by(delta, visible, body_len);
}

pub(crate) fn clear_state(view: &mut TuiView) {
    view.clear_permission_shortcut_hint();
    view.geometry.card_layout = None;
    view.permission_frame_drawn = false;
    view.permission = None;
    view.permission_text_selection = None;
    view.permission_press = None;
    view.last_permission_click = None;
}

type RowCellRanges = Vec<(usize, std::ops::Range<usize>)>;

pub(crate) fn selection_highlights(view: &TuiView) -> Option<(Rect, RowCellRanges)> {
    let state = view
        .permission_text_selection
        .as_ref()
        .filter(|state| state.dragging)?;
    let highlights = state
        .lines
        .iter()
        .enumerate()
        .filter_map(|(row, line)| {
            selected_cell_range(state.selection, row, line.as_ref()?).map(|cells| (row, cells))
        })
        .collect();
    Some((state.area, highlights))
}

pub(crate) fn body_rows(
    theme: ThemePreference,
    state: &PermissionCardState,
    width: usize,
) -> Vec<Line<'static>> {
    body_rows_with_joiners(theme, state, width)
        .rows
        .into_iter()
        .map(|(line, _)| line)
        .collect()
}

fn page(view: &TuiView) -> usize {
    view.geometry
        .card_layout
        .as_ref()
        .map(|layout| (layout.body.height as usize).max(1))
        .unwrap_or(1)
}

fn is_copy_chord(key: &KeyEvent) -> bool {
    matches!(key.code, KeyCode::Char('c' | 'C'))
        && key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::SUPER | KeyModifiers::META)
}

fn rgb(c: (u8, u8, u8)) -> Color {
    Color::Rgb(c.0, c.1, c.2)
}

fn plain_rows(
    theme: ThemePreference,
    text: &str,
    width: usize,
) -> Vec<(Line<'static>, SelectionJoiner)> {
    wrap_card_lines(text, width)
        .into_iter()
        .map(|text| {
            (
                Line::from(Span::styled(
                    text,
                    Style::default().fg(rgb(theme.colors().fg)),
                )),
                SelectionJoiner::Newline,
            )
        })
        .collect()
}

fn expand_hint(theme: ThemePreference, width: usize) -> Vec<(Line<'static>, SelectionJoiner)> {
    wrap_card_lines("… Ctrl-F to expand", width)
        .into_iter()
        .map(|text| {
            (
                Line::from(Span::styled(
                    text,
                    Style::default().fg(rgb(theme.colors().accent_primary)),
                )),
                SelectionJoiner::Newline,
            )
        })
        .collect()
}

fn child_agent_scope(state: &PermissionCardState) -> Option<&str> {
    state
        .source_agent_path
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| state.source_agent_id.as_deref().filter(|s| !s.is_empty()))
}

fn scope_rows(
    theme: ThemePreference,
    state: &PermissionCardState,
    label: &str,
    width: usize,
) -> Vec<(Line<'static>, SelectionJoiner)> {
    let text = match child_agent_scope(state) {
        Some(agent) => format!("Applies to: {label} (subagent {agent} session only)"),
        None => format!("Session approval: {label}"),
    };
    wrap_card_lines(&text, width)
        .into_iter()
        .map(|text| {
            (
                Line::from(Span::styled(
                    text,
                    Style::default().fg(rgb(theme.colors().accent_primary)),
                )),
                SelectionJoiner::Newline,
            )
        })
        .collect()
}

fn header_shows_full_text(text: &str, needle: &str, width: usize) -> bool {
    !needle.is_empty()
        && unicode_width::UnicodeWidthStr::width(text) <= width
        && text.contains(needle)
}

fn non_mcp_scope_clearly_shown(
    state: &PermissionCardState,
    label: &str,
    collapsed_truncated: bool,
    width: usize,
) -> bool {
    if collapsed_truncated {
        return false;
    }
    if state.command.as_deref() == Some(label) {
        return true;
    }
    let Some((grant_tool, grant_target)) = label.split_once(' ') else {
        return false;
    };
    let header = state.header_tool_line();
    let tool_matches = header == grant_tool
        || (grant_tool == "edit_file" && header.starts_with("Edit"))
        || (grant_tool == "write_file" && header.starts_with("Write"))
        || state.summary.contains(grant_tool);
    tool_matches
        && !grant_target.is_empty()
        && summary_contains_exact_token(&state.summary, grant_target)
        && unicode_width::UnicodeWidthStr::width(header.as_str()) <= width
}

fn is_scope_token_boundary(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, '?' | ',' | ';' | '"' | '\'' | '`')
}

fn summary_contains_exact_token(summary: &str, target: &str) -> bool {
    if target.is_empty() {
        return false;
    }
    summary.match_indices(target).any(|(start, _)| {
        let before_ok = summary[..start]
            .chars()
            .next_back()
            .is_none_or(is_scope_token_boundary);
        let after_ok = summary[start + target.len()..]
            .chars()
            .next()
            .is_none_or(is_scope_token_boundary);
        before_ok && after_ok
    })
}

fn append_ellipsis(line: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if line.ends_with('…') {
        return line.to_string();
    }
    let with_ellipsis = format!("{line}…");
    if unicode_width::UnicodeWidthStr::width(with_ellipsis.as_str()) <= width {
        with_ellipsis
    } else {
        let head = truncate_width(line, width.saturating_sub(1));
        format!("{head}…")
    }
}

/// Only the actual operation counts as reviewable, never a diagnostic,
/// grant explanation or expansion hint that happens to fit in the viewport.
#[derive(Default)]
struct PermissionBody {
    rows: Vec<(Line<'static>, SelectionJoiner)>,
    action: std::ops::Range<usize>,
}

pub(crate) fn body_metrics(
    theme: ThemePreference,
    state: &PermissionCardState,
    width: usize,
) -> (usize, std::ops::Range<usize>) {
    let body = body_rows_with_joiners(theme, state, width);
    (body.rows.len(), body.action)
}

fn mcp_body_rows(
    theme: ThemePreference,
    state: &PermissionCardState,
    mcp: &tools::McpDisplay,
    width: usize,
    mut rows: Vec<(Line<'static>, SelectionJoiner)>,
) -> PermissionBody {
    let start = rows.len();
    const COLLAPSED_MCP_ROWS: usize = 3;
    const EXPANDED_MCP_ARGS_CAP: usize = 4096;

    let clean_args = crate::tui::transcript::sanitize_user_visible(&mcp.arguments_preview);
    let header_clear = state
        .grant_label
        .as_deref()
        .is_some_and(|label| header_shows_full_text(&state.header_tool_line(), label, width));

    if !state.expanded {
        let base = if clean_args.is_empty() {
            "Current arguments: (none)".to_string()
        } else {
            format!("Current arguments: {clean_args}")
        };
        let mut wrapped = wrap_card_lines(&base, width);
        let needs_collapse = wrapped.len() > COLLAPSED_MCP_ROWS || mcp.arguments_truncated;
        if wrapped.len() > COLLAPSED_MCP_ROWS {
            wrapped.truncate(COLLAPSED_MCP_ROWS);
        }
        if needs_collapse {
            if let Some(last) = wrapped.last_mut() {
                *last = append_ellipsis(last, width);
            }
        }
        for line in wrapped {
            rows.push((
                Line::from(Span::styled(
                    line,
                    Style::default().fg(rgb(theme.colors().fg)),
                )),
                SelectionJoiner::Newline,
            ));
        }
        let action = start..rows.len();
        if state.can_allow_session && (child_agent_scope(state).is_some() || !header_clear) {
            if let Some(label) = state.grant_label.as_deref() {
                rows.extend(scope_rows(theme, state, label, width));
            }
        }
        if needs_collapse {
            rows.extend(expand_hint(theme, width));
        }
        return PermissionBody { rows, action };
    }

    let ui_truncated = clean_args.len() > EXPANDED_MCP_ARGS_CAP;
    let clamped = if ui_truncated {
        tools::clamp_display_text(&clean_args, EXPANDED_MCP_ARGS_CAP)
    } else {
        clean_args
    };
    let arg_text = if clamped.is_empty() {
        if mcp.arguments_truncated {
            "Current arguments: (none)…".to_string()
        } else {
            "Current arguments: (none)".to_string()
        }
    } else if ui_truncated || mcp.arguments_truncated {
        format!("Current arguments: {clamped}…")
    } else {
        format!("Current arguments: {clamped}")
    };
    rows.extend(plain_rows(theme, &arg_text, width));
    let action = start..rows.len();
    if state.can_allow_session {
        if let Some(label) = state.grant_label.as_deref() {
            rows.extend(scope_rows(theme, state, label, width));
        }
    }
    PermissionBody { rows, action }
}

// Reasons may contain a policy warning followed by a diagnostic on another
// line. Preserve unknown warnings verbatim and never infer a permission grant.
fn review_summary(reason: &str) -> &str {
    let diagnostic = reason
        .split_once(" (")
        .map_or(reason, |(message, _)| message);
    match diagnostic {
        "approval classifier timed out" => "Automatic review timed out.",
        "structured approval classifier request failed"
        | "approval classifier unauthorized or disabled in this connection"
        | "approval classifier transcript preparation failed"
        | "approval classifier could not read history"
        | "approval classifier cancelled"
        | "approval review endpoint changed"
        | "Automatic review is unavailable. Review this action to continue." => {
            "Automatic review is unavailable."
        }
        "approval request limit reached" => "Automatic review limit reached.",
        "tool arguments truncated; manual review required" => {
            "The full request could not be reviewed."
        }
        "workspace is not trusted; once-only confirmation required" => {
            "Untrusted workspace. Approval applies only to this action."
        }
        "Auto already declined this action. Review this retry." => {
            "Auto declined this action before. Review the retry."
        }
        "Auto declined several actions. Review this action to continue." => {
            "Auto declined several actions. Please review this one."
        }
        "Changing to a directory outside the workspace requires confirmation."
        | "Writing outside the workspace requires your approval." => {
            "This action reaches outside the workspace."
        }
        "The shell command has unverified execution semantics." => {
            "Auto could not verify what this command does."
        }
        "A shell word cannot be resolved statically." => {
            "Some command arguments could not be verified."
        }
        "The shell analysis exceeded its work limit." => {
            "This command is too complex to verify automatically."
        }
        "The backend shell dialect is unverified." => {
            "Auto could not verify how the shell will run this command."
        }
        _ => reason,
    }
}

fn review_banner(reason: &str, expanded: bool) -> String {
    if expanded {
        return format!("Auto check: {reason}");
    }
    let mut lines = reason.lines();
    let first = lines.next().unwrap_or_default();
    let summary = review_summary(first);
    let mut text = if summary == first {
        format!("Auto check: {first}")
    } else {
        summary.to_owned()
    };
    for line in lines {
        text.push('\n');
        text.push_str(review_summary(line));
    }
    text
}

fn body_rows_with_joiners(
    theme: ThemePreference,
    state: &PermissionCardState,
    width: usize,
) -> PermissionBody {
    if width == 0 {
        return PermissionBody::default();
    }
    let mut prefix_rows = match state.classifier_reason.as_deref() {
        Some(reason) => wrap_card_lines(&review_banner(reason, state.expanded), width)
            .into_iter()
            .map(|text| {
                (
                    Line::from(Span::styled(
                        text,
                        Style::default().fg(rgb(theme.colors().accent_primary)),
                    )),
                    SelectionJoiner::Newline,
                )
            })
            .collect(),
        None => Vec::new(),
    };
    if let Some(mcp) = state.mcp_display.as_ref() {
        return mcp_body_rows(theme, state, mcp, width, prefix_rows);
    }
    let detail_rows = if let Some(command) = &state.command {
        let logical = crate::tui::tool_renderers::command_line(command);
        crate::tui::render::wrap_logical_line(&logical, width)
            .into_iter()
            .map(|row| {
                (
                    Line::from(
                        row.spans
                            .into_iter()
                            .map(|span| {
                                Span::styled(
                                    span.text,
                                    compose_style_with_theme(
                                        theme,
                                        LineStyle::ToolOutput,
                                        &span.style,
                                        None,
                                        false,
                                    ),
                                )
                            })
                            .collect::<Vec<_>>(),
                    ),
                    row.joiner,
                )
            })
            .collect::<Vec<_>>()
    } else if let Some(details) = &state.details {
        plain_rows(theme, details, width)
    } else {
        let start = prefix_rows.len();
        prefix_rows.extend(plain_rows(theme, &state.summary, width));
        let action = start..prefix_rows.len();
        if state.can_allow_session {
            if let Some(label) = state.grant_label.as_deref() {
                if child_agent_scope(state).is_some()
                    || state.expanded
                    || !non_mcp_scope_clearly_shown(state, label, false, width)
                {
                    prefix_rows.extend(scope_rows(theme, state, label, width));
                }
            }
        }
        return PermissionBody {
            rows: prefix_rows,
            action,
        };
    };
    let description_rows =
        if !state.summary.is_empty() && state.command.as_deref() != Some(state.summary.as_str()) {
            plain_rows(theme, &state.summary, width)
        } else {
            Vec::new()
        };
    const COLLAPSED_BODY: usize = 4;
    let total_details = detail_rows.len();
    let (desc_keep, detail_keep) =
        if !state.expanded && description_rows.len() + total_details > COLLAPSED_BODY + 1 {
            let desc_keep = if state.details.is_some() {
                description_rows.len().min(COLLAPSED_BODY - 1)
            } else {
                COLLAPSED_BODY
                    .saturating_sub(total_details)
                    .min(description_rows.len())
            };
            (desc_keep, COLLAPSED_BODY - desc_keep)
        } else {
            (description_rows.len(), total_details)
        };
    let truncated = desc_keep < description_rows.len() || detail_keep < total_details;
    let mut start = prefix_rows.len();
    prefix_rows.extend(description_rows.into_iter().take(desc_keep));
    if state.command.is_some() {
        // A description provided by the model is not the command.
        start = prefix_rows.len();
    }
    prefix_rows.extend(detail_rows.into_iter().take(detail_keep));
    let action = start..prefix_rows.len();
    if state.can_allow_session {
        if let Some(label) = state.grant_label.as_deref() {
            if child_agent_scope(state).is_some()
                || state.expanded
                || !non_mcp_scope_clearly_shown(state, label, truncated, width)
            {
                prefix_rows.extend(scope_rows(theme, state, label, width));
            }
        }
    }
    if truncated {
        prefix_rows.extend(expand_hint(theme, width));
    }
    PermissionBody {
        rows: prefix_rows,
        action,
    }
}

fn text_point_at(
    area: &Rect,
    lines: &[Option<SelectableLine>],
    column: u16,
    row: u16,
    exact: bool,
    anchor: Option<TextPoint>,
) -> Option<TextPoint> {
    if area.width == 0 || area.height == 0 {
        return None;
    }
    let position = Position::new(column, row);
    if exact && !area.contains(position) {
        return None;
    }
    let local_row = row
        .clamp(area.y, area.bottom().saturating_sub(1))
        .saturating_sub(area.y) as usize;
    let local_column = column
        .clamp(area.x, area.right().saturating_sub(1))
        .saturating_sub(area.x) as usize;
    if exact {
        return point_for_column(
            lines.get(local_row)?.as_ref()?,
            local_row,
            local_column,
            true,
        );
    }

    let prefer_later = anchor.is_some_and(|anchor| local_row >= anchor.line);
    let row = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.as_ref().is_some_and(|line| !line.text.is_empty()))
        .min_by_key(|(line, _)| {
            (
                line.abs_diff(local_row),
                if prefer_later {
                    usize::MAX.saturating_sub(*line)
                } else {
                    *line
                },
            )
        })?
        .0;
    point_for_column(lines.get(row)?.as_ref()?, row, local_column, false)
}
