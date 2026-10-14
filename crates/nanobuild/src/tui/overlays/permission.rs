use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use super::overlay_blocks_modified_char;
use crate::tui::app::{compose_style, layout_input, truncate_cols, TuiView};
use crate::tui::card::{
    allocate_screen, layout_permission_card, permission_content_width, permission_digit_index,
    permission_option_line, permission_title, wrap_card_lines, LayoutRequest, PermissionCardState,
    PERMISSION_CHOICES, PERMISSION_DOUBLE_CLICK_MS,
};
use crate::tui::clipboard::CopyKind;
use crate::tui::text_selection::{
    point_for_column, selected_cell_range, selected_text, SelectableLine, SelectionJoiner,
    TextPoint, TextSelection,
};
use crate::tui::{tool_label, LineStyle, ACCENT_PRIMARY, FG};
use crate::ui::{InputEvent, SessionView, ToastKind};

#[derive(Clone, Debug)]
pub(crate) struct PermissionTextSelectionState {
    pub selection: TextSelection,
    pub dragging: bool,
    pub area: Rect,
    pub lines: Vec<Option<SelectableLine>>,
}

pub(crate) fn handle_key(view: &mut TuiView, key: KeyEvent) -> Option<InputEvent> {
    if !context_visible(view)
        && matches!(
            key.code,
            KeyCode::Char('y' | 'Y' | 'a' | 'A' | 'w' | 'W' | '1' | '2' | '3')
        )
    {
        SessionView::toast(
            view,
            "Resize to review command · Esc cancel",
            Duration::from_secs(3),
            ToastKind::Info,
        );
        return None;
    }
    if overlay_blocks_modified_char(&key) {
        return None;
    }
    match key.code {
        KeyCode::PageUp | KeyCode::PageDown if view.overlays.rewind.is_some() => None,
        KeyCode::PageUp if view.permission.as_ref().is_some_and(|s| s.edit_preview) => {
            let step = view.transcript_page_step();
            view.scroll_by(-step);
            None
        }
        KeyCode::PageDown if view.permission.as_ref().is_some_and(|s| s.edit_preview) => {
            let step = view.transcript_page_step();
            view.scroll_by(step);
            None
        }
        KeyCode::Up | KeyCode::Char('k' | 'K')
            if view.permission.as_ref().is_some_and(|s| s.edit_preview) =>
        {
            view.scroll_by(-1);
            None
        }
        KeyCode::Down | KeyCode::Char('j' | 'J')
            if view.permission.as_ref().is_some_and(|s| s.edit_preview) =>
        {
            view.scroll_by(1);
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
        KeyCode::Enter if key.modifiers.contains(KeyModifiers::CONTROL) => None,
        KeyCode::Enter => submit_selection(view),
        KeyCode::Esc => Some(InputEvent::Line("n".into())),
        KeyCode::Char(ch) => {
            if let Some(idx) = permission_digit_index(ch) {
                return submit_index(view, idx);
            }
            key_line(key)
        }
        _ => None,
    }
}

pub(crate) fn context_visible(view: &TuiView) -> bool {
    let Some(state) = view.permission.as_ref() else {
        return false;
    };
    if view.width < 20 || view.height < 7 {
        return false;
    }
    let width = view.content_cols();
    let input = layout_input(
        view.input.buffer(),
        view.input.cursor(),
        width.saturating_sub(2),
        6,
        "",
        &view.input.file_ref_ranges(),
        view.input.slash_paint_range(),
        &view.input.image_ranges(),
    );
    let body = body_rows(state, permission_content_width(width));
    let screen = allocate_screen(LayoutRequest {
        width: view.width,
        height: view.height,
        permission: true,
        permission_body_lines: body.len(),
        permission_footer_lines: PERMISSION_CHOICES.len() as u16,
        slash_rows: 0,
        input_completion: false,
        card_footer_rows: 0,
        confirmation: false,
        cue: !view.follow
            && (view.last_total.saturating_sub(view.page.max(1) as usize) > 0 || view.new_output),
        toast: view.toast.is_some(),
        toast_urgent: view.toast.as_ref().is_some_and(|toast| toast.urgent()),
        status: view
            .turn_status
            .line(Instant::now(), width, view.used_tokens)
            .is_some(),
        todo_list_rows: 0,
        queue_list_rows: 0,
        queue_focused: false,
        input_content_rows: input.lines.len() as u16,
        rail_cols: 0,
    });
    let layout = layout_permission_card(
        screen.card,
        2,
        body.len(),
        PERMISSION_CHOICES.len() as u16,
        state.body_scroll,
        state.selected,
    );
    layout.body.height > 0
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
            truncate_cols(tool_label(&state.tool_name), layout.header.width as usize),
            SelectionJoiner::Newline,
        );
    }

    let body_lines = body_rows_with_joiners(state, layout.body.width as usize);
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

    for (row, (idx, _)) in layout.row_hits.iter().enumerate() {
        let line = permission_option_line(
            *idx,
            state.selected == *idx,
            state.hovered == Some(*idx),
            layout.footer.width as usize,
        );
        let text = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>();
        insert(layout.footer, row, text, SelectionJoiner::Newline);
    }
    Some((area, lines))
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
    if idx != 3 && !context_visible(view) {
        SessionView::toast(
            view,
            "Resize to review command · Esc cancel",
            Duration::from_secs(3),
            ToastKind::Info,
        );
        return None;
    }
    let state = view.permission.as_mut()?;
    state.select(idx);
    view.last_permission_click = None;
    view.permission_press = None;
    Some(InputEvent::Line(state.submit_key().into()))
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
    if !state.expanded {
        let collapsed_len = body_rows(state, inner).len();
        state.expanded = true;
        let expanded_len = body_rows(state, inner).len();
        if collapsed_len < expanded_len {
            state.body_scroll = 0;
            return;
        }
    }
    let body_len = body_rows(state, inner).len();
    state.scroll_by(delta, visible, body_len);
}

pub(crate) fn clear_state(view: &mut TuiView) {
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

pub(crate) fn body_rows(state: &PermissionCardState, width: usize) -> Vec<Line<'static>> {
    body_rows_with_joiners(state, width)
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

fn key_line(key: KeyEvent) -> Option<InputEvent> {
    match key.code {
        KeyCode::Char(ch) => PERMISSION_CHOICES
            .iter()
            .find(|choice| choice.key == ch.to_ascii_lowercase())
            .map(|choice| InputEvent::Line(choice.submit.into())),
        _ => None,
    }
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

fn plain_rows(text: &str, width: usize) -> Vec<(Line<'static>, SelectionJoiner)> {
    wrap_card_lines(text, width)
        .into_iter()
        .map(|text| {
            (
                Line::from(Span::styled(text, Style::default().fg(rgb(FG)))),
                SelectionJoiner::Newline,
            )
        })
        .collect()
}

fn expand_hint(width: usize) -> Vec<(Line<'static>, SelectionJoiner)> {
    wrap_card_lines("… Ctrl-F to expand", width)
        .into_iter()
        .map(|text| {
            (
                Line::from(Span::styled(text, Style::default().fg(rgb(ACCENT_PRIMARY)))),
                SelectionJoiner::Newline,
            )
        })
        .collect()
}

fn body_rows_with_joiners(
    state: &PermissionCardState,
    width: usize,
) -> Vec<(Line<'static>, SelectionJoiner)> {
    if width == 0 {
        return Vec::new();
    }
    let Some(command) = &state.command else {
        return plain_rows(&state.summary, width);
    };
    let command_rows = {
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
                                    compose_style(LineStyle::ToolOutput, &span.style, None, false),
                                )
                            })
                            .collect::<Vec<_>>(),
                    ),
                    row.joiner,
                )
            })
            .collect::<Vec<_>>()
    };
    let description_rows = if !state.summary.is_empty() && command != &state.summary {
        plain_rows(&state.summary, width)
    } else {
        Vec::new()
    };
    const COLLAPSED_BODY: usize = 4;
    if !state.expanded && description_rows.len() + command_rows.len() > COLLAPSED_BODY + 1 {
        let command_keep = command_rows.len().min(COLLAPSED_BODY);
        let desc_keep = COLLAPSED_BODY
            .saturating_sub(command_keep)
            .min(description_rows.len());
        let mut rows = description_rows
            .into_iter()
            .take(desc_keep)
            .collect::<Vec<_>>();
        rows.extend(command_rows.into_iter().take(command_keep));
        rows.extend(expand_hint(width));
        return rows;
    }
    let mut rows = description_rows;
    rows.extend(command_rows);
    rows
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
