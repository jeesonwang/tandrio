mod content;
mod paging;
pub(crate) use content::{
    approval_content, command_rows, may_omit_scope, ApprovalAnchor, ApprovalContent, ApprovalPart,
    ApprovalRow, PLAIN_COMMAND_LIMIT,
};
use paging::page_approval;
pub(crate) use paging::{
    anchor_row, command_page, set_approval_expanded, CommandPage, CommandViewport,
};

use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use super::overlay_blocks_modified_char;
use crate::config::ThemePreference;
use crate::tui::app::{compose_style_with_theme, TuiView};
use crate::tui::card::{
    permission_digit_index, truncate_width, wrap_card_lines, PermissionCardState, PermissionChoice,
    PermissionFocus, PERMISSION_DOUBLE_CLICK_MS,
};
use crate::tui::clipboard::CopyKind;
use crate::tui::input_box::edit_window;
use crate::tui::text_selection::{
    drag_hit, drag_range, selected_cell_range, selected_segments, selected_text_mapped, Edge,
    SelectableLine, SelectionJoiner, TextHit, TextSelection,
};
use crate::tui::wrap::{wrap_spans_with_options, WrapOptions};
use crate::tui::{LineStyle, MdSpan};
use crate::ui::{InputEvent, PermissionAction, SessionView};

#[derive(Clone, Debug)]
pub(crate) struct PermissionTextSelectionState {
    pub anchor: Option<TextHit>,
    pub selection: Option<TextSelection>,
    pub held: bool,
    pub started_blank: bool,
    pub area: Rect,
    pub lines: Vec<Option<SelectableLine>>,
    pub omissions: Vec<Vec<std::ops::Range<usize>>>,
}

pub(crate) fn set_guidance_active(view: &mut TuiView, active: bool) {
    view.invalidate_approval_layout();
    if let Some(state) = view.permission.as_mut() {
        state.guidance_active = active;
    }
}

fn emit_choice_event(view: &mut TuiView, choice: PermissionChoice) -> Option<InputEvent> {
    let prompt_id = view.permission.as_ref().and_then(|state| state.prompt_id);
    if let Some(prompt_id) = prompt_id {
        return Some(InputEvent::PermissionAction {
            prompt_id,
            action: choice.action(),
        });
    }
    if choice.key == 'c' && view.permission.as_ref().is_some_and(|s| s.can_guide) {
        set_guidance_active(view, true);
        return None;
    }
    Some(InputEvent::Line(choice.submit.into()))
}

pub(crate) fn scroll_preview_or_body(view: &mut TuiView, step: i32) {
    if let Some(state) = view.permission.as_ref().filter(|s| s.edit_preview) {
        if state.root_edit_visible.is_some() {
            view.invalidate_permission_input();
        }
        view.scroll_edit_diff(step);
    } else {
        scroll(view, step);
    }
}

fn handle_guidance_key(view: &mut TuiView, key: KeyEvent) -> Option<InputEvent> {
    if matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
        let direction = if key.code == KeyCode::PageUp { -1 } else { 1 };
        if view.permission.as_ref()?.edit_preview {
            let step = view.transcript_page_step();
            scroll_preview_or_body(view, direction * step);
        } else {
            page_approval(view, direction);
        }
        return None;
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
                set_guidance_active(view, false);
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

pub(crate) fn handle_key(
    view: &mut TuiView,
    key: KeyEvent,
    captured_at: Instant,
) -> Option<InputEvent> {
    if key.code == KeyCode::Tab && key.modifiers.is_empty() {
        view.clear_permission_shortcut_hint();
    }
    let card = view.permission.as_ref()?;
    let editor_key =
        card.guidance_active && !matches!(key.code, KeyCode::PageUp | KeyCode::PageDown);
    if !editor_key && view.stale_approval_layout(captured_at) {
        return None;
    }
    if card.guidance_active {
        return handle_guidance_key(view, key);
    }
    if key.code == KeyCode::F(6)
        && key.modifiers.is_empty()
        && key.kind == crossterm::event::KeyEventKind::Press
    {
        view.activate_approval_navigation(captured_at);
        return None;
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
        KeyCode::Up | KeyCode::Char('k' | 'K') if state.edit_preview => {
            scroll_preview_or_body(view, -1);
            None
        }
        KeyCode::Down | KeyCode::Char('j' | 'J') if state.edit_preview => {
            scroll_preview_or_body(view, 1);
            None
        }
        KeyCode::PageUp => {
            page_approval(view, -1);
            None
        }
        KeyCode::PageDown => {
            page_approval(view, 1);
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
            set_approval_expanded(view, key.code == KeyCode::Right);
            None
        }
        KeyCode::Left | KeyCode::Right => None,
        KeyCode::Enter if key.modifiers.contains(KeyModifiers::CONTROL) => None,
        KeyCode::Enter => submit_index(view, state.selected, captured_at),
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
        KeyCode::Char(_) => submit_index(view, shortcut?, captured_at),
        _ => None,
    }
}

pub(crate) fn unavailable_hint(view: &TuiView) -> Option<&'static str> {
    let Some((layout, action)) = view.permission_layout() else {
        return Some("Resize");
    };
    layout_hint(view, &layout, &action)
}

pub(crate) fn layout_hint(
    view: &TuiView,
    layout: &crate::tui::card::CardLayout,
    action: &std::ops::Range<usize>,
) -> Option<&'static str> {
    if action.is_empty()
        && view
            .permission
            .as_ref()
            .is_some_and(|s| s.mcp_display.is_some())
    {
        Some("Incomplete arguments")
    } else if view.width < 20
        || view.height < 7
        || layout.visible_body.is_empty()
        || action.is_empty()
    {
        Some("Resize")
    } else {
        None
    }
}

pub(crate) fn begin_text_selection(view: &mut TuiView, column: u16, row: u16) {
    let Some((area, lines)) = selectable_lines(view) else {
        return;
    };
    if !area.contains(Position::new(column, row)) {
        return;
    }
    let anchor = text_hit_at(area, &lines, column, row, None);
    view.permission_text_selection = Some(PermissionTextSelectionState {
        anchor,
        selection: None,
        held: true,
        started_blank: anchor.is_none(),
        area,
        omissions: view.painted_approval_omissions(),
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
    let Some(selection) = state.selection else {
        return false;
    };
    let indent = view.painted_command_indent();
    let text = selected_text_mapped(
        selection,
        |i| state.lines.get(i)?.clone(),
        |i| state.omissions[i].clone(),
        |out, row, start, text| {
            // Only the cell immediately after the prompt represents the
            // original indent. A partial selection of the word stays literal.
            if let Some((_, original)) =
                indent.filter(|(line, _)| *line == row && start == "$ ".len())
            {
                out.push_str(original);
                let mut chars = text.chars();
                chars.next();
                out.push_str(chars.as_str());
            } else {
                out.push_str(text);
            }
        },
    );
    let Some(text) = text else {
        return false;
    };
    if text.is_empty() {
        return false;
    }
    view.spawn_copy(CopyKind::Selection, text);
    true
}

pub(crate) fn update_text_selection(view: &mut TuiView, column: u16, row: u16) {
    let Some(state) = view.permission_text_selection.as_mut() else {
        return;
    };
    if !state.held {
        return;
    }
    let Some(hit) = text_hit_at(state.area, &state.lines, column, row, state.anchor) else {
        return;
    };
    let anchor = *state.anchor.get_or_insert(hit);
    state.selection =
        if hit == anchor && hit.edge == Edge::Cell && state.started_blank && view.pointer_dragged {
            Some(TextSelection {
                anchor: hit.point,
                head: hit.point,
            })
        } else {
            drag_range(anchor, hit, |i| state.lines.get(i)?.as_ref())
        };
    if state.selection.is_some() {
        view.permission_press = None;
        view.last_permission_click = None;
    }
}

pub(crate) fn selectable_lines(view: &TuiView) -> Option<(Rect, Vec<Option<SelectableLine>>)> {
    view.painted_approval_lines()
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

pub(crate) fn submit_index(
    view: &mut TuiView,
    idx: usize,
    captured_at: Instant,
) -> Option<InputEvent> {
    let state = view.permission.as_ref()?;
    if state.guidance_active || state.focus != PermissionFocus::Review {
        return None;
    }
    let choice = *state.choices().get(idx)?;
    // Ignore input captured before this card became actionable. The current
    // page and the footer scroll position do not limit keyboard shortcuts.
    if choice.requires_content()
        && (!view.permission_presented()
            || state.actions_presented_at.is_none_or(|at| captured_at < at))
    {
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

pub(crate) fn handle_click(
    view: &mut TuiView,
    pos: Position,
    captured_at: Instant,
) -> Option<InputEvent> {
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
    let deny = state.choices().get(idx)?.key == 'n';
    if state
        .actions_presented_at
        .is_some_and(|at| captured_at < at)
    {
        view.permission_press = None;
        view.last_permission_click = None;
        return None;
    }
    if state.focus != PermissionFocus::Review {
        state.focus = PermissionFocus::Review;
        state.actions_presented_at = None;
    }
    state.select(idx);
    state.hovered = Some(idx);
    // The click that transfers focus must not start a double-click gesture.
    if deny || state.actions_presented_at.is_some() {
        view.permission_press = Some(idx);
    } else {
        view.permission_press = None;
        view.last_permission_click = None;
    }
    None
}

pub(crate) fn handle_release(
    view: &mut TuiView,
    pos: Position,
    captured_at: Instant,
) -> Option<InputEvent> {
    let pressed = view.permission_press.take()?;
    let idx = view.geometry.card_layout.as_ref().and_then(|layout| {
        layout
            .row_hits
            .iter()
            .find(|(_, rect)| rect.contains(pos))
            .map(|(idx, _)| *idx)
    });
    if idx != Some(pressed) {
        view.last_permission_click = None;
        return None;
    }
    // Dispatch can batch two releases that were collected far apart.
    let is_double = view
        .last_permission_click
        .is_some_and(|(prev_at, prev_idx)| {
            prev_idx == pressed
                && captured_at
                    .checked_duration_since(prev_at)
                    .is_some_and(|elapsed| elapsed.as_millis() < PERMISSION_DOUBLE_CLICK_MS)
        });
    if is_double {
        view.last_permission_click = None;
        return submit_index(view, pressed, captured_at);
    }
    view.last_permission_click = Some((captured_at, pressed));
    None
}

pub(crate) fn scroll(view: &mut TuiView, delta: i32) {
    view.permission_text_selection = None;
    view.invalidate_permission_input();
    let visible = page(view);
    if let Some(next) = view.approval_scroll_target(delta, false) {
        if let Some(state) = view.permission.as_mut() {
            state.scroll_body_to(next);
        }
        return;
    }
    let Some(mut body_len) = view.painted_approval_body_len() else {
        return;
    };
    let Some(state) = view.permission.as_mut() else {
        return;
    };
    if !state.edit_preview
        && !state.expanded
        // A plain card below the usable size still has its legacy wheel
        // expansion. It has no command viewport until the next usable frame.
        && (state.plain_ask || !state.uses_approval_layout())
        && state.classifier_reason.is_none()
    {
        state.expanded = true;
        let width = view
            .geometry
            .card_layout
            .as_ref()
            .map_or(0, |layout| layout.body.width as usize);
        let expanded_len = approval_content(view.theme, state, width, true).rows.len();
        if body_len < expanded_len {
            state.scroll_body_to(0);
            return;
        }
        body_len = expanded_len;
    }
    state.scroll_by(delta, visible, body_len);
}

pub(crate) fn clear_state(view: &mut TuiView) {
    view.clear_approval_navigation();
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
    let state = view.permission_text_selection.as_ref()?;
    let selection = state.selection?;
    let mut highlights = Vec::new();
    for (row, line) in state.lines.iter().enumerate() {
        if let Some(line) = line {
            if state.omissions[row].is_empty() {
                if let Some(cells) = selected_cell_range(selection, row, line) {
                    highlights.push((row, cells));
                }
            } else {
                highlights.extend(
                    selected_segments(selection, row, line, &state.omissions[row])
                        .map(|(_, cells)| (row, cells)),
                );
            }
        }
    }
    Some((state.area, highlights))
}

#[cfg(test)]
pub(crate) fn body_rows(
    theme: ThemePreference,
    state: &PermissionCardState,
    width: usize,
) -> Vec<Line<'static>> {
    approval_content(theme, state, width, true)
        .rows
        .into_iter()
        .map(|row| row.line)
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
    state.approval_source()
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
    if state.edit_preview {
        let preserve_spaces = label
            .split_once(' ')
            .is_some_and(|(_, path)| path.contains(' '));
        return edit_text_rows(
            text,
            width,
            preserve_spaces,
            rgb(theme.colors().accent_primary),
        );
    }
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
    if state.edit_preview {
        // A space is part of a filename, not a token boundary.
        return state.tool_name == grant_tool && state.summary == grant_target;
    }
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

/// The action range locates the operation within the complete body. It is
/// independent of which page the user chooses to inspect.
#[derive(Default)]
struct PermissionBody {
    rows: Vec<(Line<'static>, SelectionJoiner)>,
    action: std::ops::Range<usize>,
    edit_scope: std::ops::Range<usize>,
    expandable: bool,
}

/// Locate the first value in the serialized MCP preview. A long preview may
/// end mid-JSON, so consume only the keys leading to that value. Let serde
/// handle escaped quotes and colons inside keys.
fn first_mcp_value(args: &str) -> Option<&str> {
    let mut rest = args.trim_start();
    loop {
        if let Some(object) = rest.strip_prefix('{') {
            let key = object.trim_start();
            if key.starts_with('}') {
                return Some(rest);
            }
            if !key.starts_with('"') {
                return None;
            }
            let mut tokens =
                serde_json::Deserializer::from_str(key).into_iter::<serde::de::IgnoredAny>();
            tokens.next()?.ok()?;
            rest = key[tokens.byte_offset()..]
                .trim_start()
                .strip_prefix(':')?
                .trim_start();
        } else if let Some(array) = rest.strip_prefix('[') {
            if array.trim_start().starts_with(']') {
                return Some(rest);
            }
            rest = array.trim_start();
        } else {
            return (!rest.is_empty() && rest != "\"").then_some(rest);
        }
    }
}

const COLLAPSED_MCP_ROWS: usize = 3;

pub(crate) fn has_approval_details(state: &PermissionCardState, body: &ApprovalContent) -> bool {
    if state.classifier_reason.is_some()
        || (state.can_allow_session
            && state.requirement.allows_reusable()
            && state
                .grant_label
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty()))
    {
        return true;
    }
    body.expandable
        || state
            .details
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        || body.rows.iter().any(|r| r.part == ApprovalPart::Summary)
}

fn mcp_body_rows(
    theme: ThemePreference,
    state: &PermissionCardState,
    mcp: &tools::McpDisplay,
    width: usize,
    mut rows: Vec<(Line<'static>, SelectionJoiner)>,
) -> PermissionBody {
    const EXPANDED_MCP_ARGS_CAP: usize = 4096;

    let clean_args = crate::tui::transcript::sanitize_user_visible(&mcp.arguments_preview);
    let args = clean_args.trim();
    let args = if args.is_empty() && !mcp.arguments_truncated {
        "(none)"
    } else {
        args
    };
    // Find the value in the whole upstream preview before budgeting the key.
    // If the preview ends within a key, no amount of paging can reveal it.
    let Some(value) = first_mcp_value(args) else {
        rows.extend(plain_rows(
            theme,
            "No argument value in the preview.",
            width,
        ));
        return PermissionBody {
            rows,
            ..Default::default()
        };
    };
    let label = if mcp.arguments_truncated {
        "Current arguments: Incomplete preview"
    } else {
        "Current arguments:"
    };
    // Keep short arguments together. Otherwise wrap the key separately so
    // the value cannot disappear behind a clipped key or a trailing ellipsis.
    let first = rows.len();
    let compact = !mcp.arguments_truncated
        && args.len() <= EXPANDED_MCP_ARGS_CAP
        && !args.contains('\n')
        && args.width() <= width;
    let mut truncated = mcp.arguments_truncated;
    let mut key_expandable = false;
    let mut wrapped = if compact && label.len() + 1 + args.width() <= width {
        vec![format!("{label} {args}")]
    } else {
        rows.extend(plain_rows(theme, label, width));
        let tail = if compact { args } else { value };
        let prefix = &args[..args.len() - tail.len()];
        let mut budget = EXPANDED_MCP_ARGS_CAP;
        if prefix.len() > budget / 2 {
            let mut key = tools::clamp_display_text(prefix, budget / 2);
            key_expandable = key.width() > width.saturating_sub(1);
            if !state.expanded {
                key = truncate_width(&key, width.saturating_sub(1));
            }
            key.push('…');
            budget -= key.len();
            rows.extend(plain_rows(theme, &key, width));
        } else if !prefix.is_empty() {
            budget -= prefix.len();
            rows.extend(plain_rows(theme, prefix, width));
        }
        truncated |= tail.len() > budget;
        wrap_card_lines(&tools::clamp_display_text(tail, budget), width)
    };
    let start = rows.len();
    let value_row = wrapped.iter().position(|line| {
        let content = line.trim().strip_prefix('"').unwrap_or(line).trim();
        content.width() > 0
    });
    let budget = COLLAPSED_MCP_ROWS
        .saturating_sub(start - first)
        .max(value_row.unwrap_or(0) + 1);
    let value_expandable = truncated || wrapped.len() > budget;
    let needs_collapse = !state.expanded && value_expandable;
    if needs_collapse {
        wrapped.truncate(budget);
    }
    if needs_collapse || truncated {
        // Never remove the last cell to fit a marker. It may be the only
        // visible character of the value, including a double-width glyph.
        if let Some(last) = wrapped.last_mut() {
            if last.width() < width {
                last.push('…');
            } else {
                wrapped.push("…".into());
            }
        }
    }
    let style = Style::default().fg(rgb(theme.colors().fg));
    rows.extend(
        wrapped
            .into_iter()
            .map(|line| (Line::styled(line, style), SelectionJoiner::Newline)),
    );
    let action = value_row.map_or(0..0, |i| start + i..start + i + 1);
    if state.can_allow_session && state.requirement.allows_reusable() {
        if let Some(label) = state.grant_label.as_deref() {
            if state.expanded
                || child_agent_scope(state).is_some()
                || !header_shows_full_text(&state.header_tool_line(), label, width)
            {
                rows.extend(scope_rows(theme, state, label, width));
            }
        }
    }
    if needs_collapse {
        rows.extend(expand_hint(theme, width));
    }
    PermissionBody {
        rows,
        action,
        expandable: key_expandable || value_expandable,
        ..Default::default()
    }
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
            "Untrusted workspace · Once only"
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

fn edit_text_rows(
    text: String,
    width: usize,
    preserve_whitespace: bool,
    color: Color,
) -> Vec<(Line<'static>, SelectionJoiner)> {
    wrap_spans_with_options(
        &[MdSpan {
            text,
            style: Default::default(),
            source_range: None,
        }],
        WrapOptions {
            width,
            hanging_indent: 0,
            preserve_whitespace,
        },
    )
    .into_iter()
    .map(|row| {
        let text: String = row.spans.into_iter().map(|span| span.text).collect();
        (
            Line::from(Span::styled(text, Style::default().fg(color))),
            row.joiner,
        )
    })
    .collect()
}

fn edit_body(
    theme: ThemePreference,
    path: &str,
    width: usize,
    rows: &mut Vec<(Line<'static>, SelectionJoiner)>,
) -> std::ops::Range<usize> {
    // Keep a basename that fits on one line together, even after a long directory.
    const PREFIX: &str = "Allow Edit to ";
    let mut question = format!("{PREFIX}{path}");
    let mut name_joiner = SelectionJoiner::Space;
    if question.width() > width {
        let name_start = question.len() - path.rsplit('/').next().unwrap_or_default().len();
        if name_start == PREFIX.len() {
            question.replace_range(name_start - 1..name_start, "\n");
        } else {
            question.insert(name_start, '\n');
            name_joiner = SelectionJoiner::Empty;
        }
    }
    let start = rows.len();
    for (line, joiner) in
        edit_text_rows(question, width, path.contains(' '), rgb(theme.colors().fg))
    {
        // The break before the basename was added for display, not by the user.
        let joiner = if joiner == SelectionJoiner::Newline {
            name_joiner
        } else {
            joiner
        };
        rows.push((line, joiner));
    }
    let end = rows.len();
    if let Some((line, _)) = rows.last_mut() {
        // Avoid wrapping the question mark onto a page by itself.
        if line.width() < width {
            line.push_span(Span::styled(
                "?",
                Style::default().fg(rgb(theme.colors().fg)),
            ));
        }
    }
    rows.extend(plain_rows(
        theme,
        "Waiting for approval — changes have not been applied.",
        width,
    ));
    if path.trim().is_empty() {
        return 0..0;
    }
    start..end
}

fn tool_rows(
    theme: ThemePreference,
    logical: &crate::tui::tool_display::ToolLogicalLine,
    width: usize,
) -> impl Iterator<Item = (Line<'static>, SelectionJoiner)> {
    crate::tui::render::wrap_logical_line(logical, width)
        .into_iter()
        .map(move |row| {
            let spans = row.spans.into_iter().map(|span| {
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
            });
            (Line::from(spans.collect::<Vec<_>>()), row.joiner)
        })
}

fn other_body(theme: ThemePreference, state: &PermissionCardState, width: usize) -> PermissionBody {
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
        tool_rows(theme, &logical, width).collect::<Vec<_>>()
    } else if let Some(details) = &state.details {
        plain_rows(theme, details, width)
    } else {
        let scope = state.grant_label.as_deref().filter(|label| {
            state.can_allow_session
                && state.requirement.allows_reusable()
                && (child_agent_scope(state).is_some()
                    || state.expanded
                    || !non_mcp_scope_clearly_shown(state, label, false, width))
        });
        let mut edit_scope = 0..0;
        let action = if state.edit_preview {
            // PageDown switches to the transcript at the filename. Put the
            // applicable session and any different grant target before it.
            if let Some(label) = scope {
                let start = prefix_rows.len();
                prefix_rows.extend(scope_rows(theme, state, label, width));
                edit_scope = start..prefix_rows.len();
            }
            // Show the inline copy whenever the transcript cannot show the full diff.
            if state.root_edit_visible != Some(true) {
                for line in &state.inline_edit {
                    prefix_rows.extend(tool_rows(theme, line, width));
                }
            }
            edit_body(theme, &state.summary, width, &mut prefix_rows)
        } else {
            let start = prefix_rows.len();
            prefix_rows.extend(plain_rows(theme, &state.summary, width));
            let action = start..prefix_rows.len();
            if let Some(label) = scope {
                prefix_rows.extend(scope_rows(theme, state, label, width));
            }
            action
        };
        return PermissionBody {
            rows: prefix_rows,
            action,
            edit_scope,
            ..Default::default()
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
    if state.can_allow_session && state.requirement.allows_reusable() {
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
        ..Default::default()
    }
}

fn text_hit_at(
    area: Rect,
    lines: &[Option<SelectableLine>],
    column: u16,
    row: u16,
    anchor: Option<TextHit>,
) -> Option<TextHit> {
    if anchor.is_none() && !area.contains(Position::new(column, row)) {
        return None;
    }
    let (local_row, local_column) = if row < area.y {
        (0, -1)
    } else if row >= area.bottom() {
        (lines.len().checked_sub(1)?, i32::MAX)
    } else {
        (
            usize::from(row - area.y),
            i32::from(column) - i32::from(area.x),
        )
    };
    drag_hit(0..lines.len(), local_row, local_column, anchor, |i| {
        lines.get(i)?.as_ref()
    })
}
