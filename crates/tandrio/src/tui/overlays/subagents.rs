use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use tools::{SubagentSnapshot, SubagentStatus};
use unicode_width::UnicodeWidthStr;

use super::{overlay_blocks_modified_char, OverlayCtx};
use crate::extensions_ui::truncate_ellipsis;
use crate::tui::{tool_label, ACCENT_SUCCESS, DIM, FAILED, FG, RUNNING};
use crate::ui::InputEvent;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentsState {
    pub selected: usize,
    pub rows: usize,
}

pub(crate) fn handle_key(
    state: &mut AgentsState,
    key: KeyEvent,
    ctx: OverlayCtx<'_>,
) -> Option<InputEvent> {
    if overlay_blocks_modified_char(&key) {
        return None;
    }
    match key.code {
        KeyCode::Up | KeyCode::Char('k' | 'K') => {
            move_selection(state, -1);
            None
        }
        KeyCode::Down | KeyCode::Char('j' | 'J') => {
            move_selection(state, 1);
            None
        }
        KeyCode::PageUp => {
            move_selection(state, -ctx.page_step);
            None
        }
        KeyCode::PageDown => {
            move_selection(state, ctx.page_step);
            None
        }
        KeyCode::Esc => None,
        _ => None,
    }
}

pub(crate) fn move_selection(state: &mut AgentsState, delta: i32) {
    if state.rows == 0 {
        state.selected = 0;
        return;
    }
    let last = state.rows.saturating_sub(1) as i32;
    state.selected = (state.selected as i32).saturating_add(delta).clamp(0, last) as usize;
}

pub(crate) fn reload_reason_label(code: &str) -> String {
    match code {
        "source_missing" => "config source missing".to_string(),
        "config_changed" => "config changed".to_string(),
        "credential_missing" => "credential missing".to_string(),
        "ephemeral_config" => "ephemeral config".to_string(),
        _ => "config reload failed".to_string(),
    }
}

pub(crate) fn render_lines(snaps: &[SubagentSnapshot], width: usize) -> Vec<String> {
    render_rows(snaps, width)
        .into_iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect()
}

pub(crate) fn render_rows(snaps: &[SubagentSnapshot], width: usize) -> Vec<Line<'static>> {
    if width == 0 {
        return Vec::new();
    }
    if snaps.is_empty() {
        return vec![plain_line(&truncate_ellipsis("No subagents", width))];
    }
    snaps.iter().map(|snap| paint_row(snap, width)).collect()
}

fn paint_row(snap: &SubagentSnapshot, width: usize) -> Line<'static> {
    let status = status_word(snap.status);
    let status_cols = UnicodeWidthStr::width(status);
    let status_style = Style::default().fg(rgb(status_color(snap.status)));
    if status_cols >= width {
        return Line::from(Span::styled(truncate_ellipsis(status, width), status_style));
    }
    let rest = row_rest(snap);
    if rest.is_empty() {
        return Line::from(Span::styled(status.to_string(), status_style));
    }
    let rest_text = format!("  {rest}");
    let rest_budget = width - status_cols;
    let fitted = if UnicodeWidthStr::width(rest_text.as_str()) <= rest_budget {
        rest_text
    } else {
        truncate_ellipsis(&rest_text, rest_budget)
    };
    Line::from(vec![
        Span::styled(status.to_string(), status_style),
        Span::styled(fitted, Style::default().fg(rgb(FG))),
    ])
}

fn plain_line(text: &str) -> Line<'static> {
    Line::from(Span::styled(text.to_string(), Style::default().fg(rgb(FG))))
}

fn row_rest(snap: &SubagentSnapshot) -> String {
    let mut parts = Vec::new();
    if let Some(quote) = task_quote(snap.task_line.as_deref()) {
        parts.push(quote);
    }
    if let Some(tail) = row_tail(snap) {
        parts.push(tail);
    }
    parts.join("  ")
}

fn task_quote(task_line: Option<&str>) -> Option<String> {
    let first = task_line.and_then(|text| text.lines().next()).unwrap_or("");
    let trimmed = first.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(format!("“{trimmed}”"))
    }
}

// One tail: the latest activity, else the stable reload label, else resident.
fn row_tail(snap: &SubagentSnapshot) -> Option<String> {
    if let Some(activity) = activity_tail(snap) {
        return Some(activity);
    }
    if let Some(failure) = snap.reload_failure.as_deref() {
        return Some(reload_reason_label(failure));
    }
    if snap.resident {
        Some("resident".to_string())
    } else {
        None
    }
}

fn activity_tail(snap: &SubagentSnapshot) -> Option<String> {
    let name = snap
        .activity_name
        .as_deref()
        .filter(|name| !name.is_empty())?;
    let summary = snap.activity_summary.as_deref()?;
    let label = tool_label(name);
    let summary = first_summary_line(summary);
    if summary.is_empty() {
        Some(format!("· {label}"))
    } else {
        Some(format!("· {label} {summary}"))
    }
}

fn first_summary_line(summary: &str) -> &str {
    summary.lines().next().unwrap_or("").trim()
}

fn status_word(status: SubagentStatus) -> &'static str {
    match status {
        SubagentStatus::Pending | SubagentStatus::Running => "running",
        SubagentStatus::Completed => "completed",
        SubagentStatus::Failed => "failed",
        SubagentStatus::Cancelled => "cancelled",
        SubagentStatus::Interrupted => "interrupted",
    }
}

fn status_color(status: SubagentStatus) -> (u8, u8, u8) {
    match status {
        SubagentStatus::Pending | SubagentStatus::Running => RUNNING,
        SubagentStatus::Completed => ACCENT_SUCCESS,
        SubagentStatus::Failed | SubagentStatus::Cancelled => FAILED,
        SubagentStatus::Interrupted => DIM,
    }
}

fn rgb(color: (u8, u8, u8)) -> ratatui::style::Color {
    ratatui::style::Color::Rgb(color.0, color.1, color.2)
}
