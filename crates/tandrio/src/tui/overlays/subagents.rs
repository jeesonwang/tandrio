use std::cmp::Ordering;

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use tools::{sanitize_display_text, AgentPath, AgentSnapshotV2, AgentStatus};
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

pub(crate) fn compare_tree_snapshots(a: &AgentSnapshotV2, b: &AgentSnapshotV2) -> Ordering {
    a.canonical_path
        .split('/')
        .cmp(b.canonical_path.split('/'))
        .then_with(|| a.session_id.cmp(&b.session_id))
}

pub(crate) fn sort_snapshots(snaps: &[AgentSnapshotV2]) -> Vec<&AgentSnapshotV2> {
    let mut sorted: Vec<&AgentSnapshotV2> = snaps.iter().collect();
    sorted.sort_by(|a, b| compare_tree_snapshots(a, b));
    sorted
}

pub(crate) fn sort_snapshots_owned(snaps: &mut [AgentSnapshotV2]) {
    snaps.sort_by(compare_tree_snapshots);
}

fn path_depth(canonical_path: &str) -> usize {
    if let Ok(path) = AgentPath::parse_absolute(canonical_path) {
        return path.depth();
    }
    if canonical_path == AgentPath::ROOT_STR {
        return 0;
    }
    canonical_path
        .strip_prefix("/root/")
        .map(|rest| rest.split('/').filter(|s| !s.is_empty()).count())
        .unwrap_or_else(|| canonical_path.split('/').filter(|s| !s.is_empty()).count())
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

pub(crate) fn render_lines(snaps: &[AgentSnapshotV2], width: usize) -> Vec<String> {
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

pub(crate) fn render_rows(snaps: &[AgentSnapshotV2], width: usize) -> Vec<Line<'static>> {
    if width == 0 {
        return Vec::new();
    }
    if snaps.is_empty() {
        return vec![plain_line(&truncate_ellipsis("No subagents", width))];
    }
    let sorted = sort_snapshots(snaps);
    let base_depth = if sorted
        .iter()
        .any(|snap| snap.canonical_path == AgentPath::ROOT_STR)
    {
        0
    } else {
        1
    };
    sorted
        .into_iter()
        .map(|snap| paint_row(snap, width, base_depth))
        .collect()
}

const MIN_TASK_TAIL_WITH_ROLE_COLS: usize = 16;

fn paint_row(snap: &AgentSnapshotV2, width: usize, base_depth: usize) -> Line<'static> {
    let indent = "  ".repeat(path_depth(&snap.canonical_path).saturating_sub(base_depth));
    let path = sanitize_display_text(&snap.canonical_path);
    let prefix = format!("{indent}{path}");
    let role = sanitize_display_text(snap.role_name.trim());
    let role_tag = if role.is_empty() {
        String::new()
    } else {
        format!("  [{role}]")
    };
    let status = status_word(snap.status);
    let status_cols = UnicodeWidthStr::width(status);
    let status_style = Style::default().fg(rgb(status_color(snap.status)));
    let fg_style = Style::default().fg(rgb(FG));
    let dim_style = Style::default().fg(rgb(DIM));

    let rest = row_rest(snap);
    let rest_text = if rest.is_empty() {
        String::new()
    } else {
        format!("  {rest}")
    };

    let min_task_cols = task_quote(snap.task_line.as_deref())
        .as_deref()
        .map_or(0, |quote| 2 + UnicodeWidthStr::width(quote));
    let head_with_role_cols = UnicodeWidthStr::width(prefix.as_str())
        + UnicodeWidthStr::width(role_tag.as_str())
        + 2
        + status_cols;
    let prefix_status_cols = UnicodeWidthStr::width(prefix.as_str()) + 2 + status_cols;
    // Reserve only a short recognizable task snippet when width is very tight
    // (such as 43-44 col rail-split popups) instead of requiring the full
    // untruncated `task_line`, so normal 80-100 col terminals keep `[role]`.
    let min_tail_cols = min_task_cols.min(MIN_TASK_TAIL_WITH_ROLE_COLS);
    let (show_role, head_cols) =
        if !role_tag.is_empty() && head_with_role_cols + min_tail_cols <= width {
            (true, head_with_role_cols)
        } else {
            (false, prefix_status_cols)
        };
    if head_cols <= width {
        let mut spans = vec![Span::styled(prefix, fg_style)];
        if show_role {
            spans.push(Span::styled(role_tag, dim_style));
        }
        spans.push(Span::styled("  ".to_string(), fg_style));
        spans.push(Span::styled(status.to_string(), status_style));
        push_fitted_rest(&mut spans, rest_text, width, head_cols, fg_style);
        return Line::from(spans);
    }

    if width >= status_cols + 4 {
        let path_budget = width - status_cols - 2;
        return Line::from(vec![
            Span::styled(truncate_ellipsis(&prefix, path_budget), fg_style),
            Span::styled("  ".to_string(), fg_style),
            Span::styled(status.to_string(), status_style),
        ]);
    }

    Line::from(Span::styled(truncate_ellipsis(status, width), status_style))
}

fn push_fitted_rest(
    spans: &mut Vec<Span<'static>>,
    rest_text: String,
    width: usize,
    head_cols: usize,
    fg_style: Style,
) {
    let remaining = width.saturating_sub(head_cols);
    if rest_text.is_empty() || remaining <= 2 {
        return;
    }
    let fitted = if UnicodeWidthStr::width(rest_text.as_str()) <= remaining {
        rest_text
    } else {
        truncate_ellipsis(&rest_text, remaining)
    };
    spans.push(Span::styled(fitted, fg_style));
}

fn plain_line(text: &str) -> Line<'static> {
    Line::from(Span::styled(text.to_string(), Style::default().fg(rgb(FG))))
}

fn row_rest(snap: &AgentSnapshotV2) -> String {
    let mut parts = Vec::new();
    if let Some(quote) = task_quote(snap.task_line.as_deref()) {
        parts.push(quote);
    }
    if let Some(activity) = activity_tail(snap) {
        parts.push(activity);
    }
    parts.push(if snap.resident {
        "resident".to_string()
    } else {
        "unloaded".to_string()
    });
    let active = matches!(snap.status, AgentStatus::PendingInit | AgentStatus::Running);
    if let Some(failure) = snap
        .reload_failure
        .as_deref()
        .filter(|_| !active || !snap.resident)
    {
        parts.push(reload_reason_label(failure));
    } else if !snap.resident || !snap.resumable {
        parts.push(if snap.resumable {
            "resumable".to_string()
        } else {
            "not resumable".to_string()
        });
    }
    parts.join("  ")
}

fn task_quote(task_line: Option<&str>) -> Option<String> {
    let first = task_line.and_then(|text| text.lines().next()).unwrap_or("");
    let trimmed = sanitize_display_text(first.trim());
    if trimmed.is_empty() {
        None
    } else {
        Some(format!("“{trimmed}”"))
    }
}

fn activity_tail(snap: &AgentSnapshotV2) -> Option<String> {
    let name = snap
        .activity_name
        .as_deref()
        .filter(|name| !name.is_empty())?;
    let summary = snap.activity_summary.as_deref()?;
    let label = tool_label(name);
    let summary = sanitize_display_text(first_summary_line(summary));
    if summary.is_empty() {
        Some(format!("· {label}"))
    } else {
        Some(format!("· {label} {summary}"))
    }
}

fn first_summary_line(summary: &str) -> &str {
    summary.lines().next().unwrap_or("").trim()
}

pub(crate) fn status_word(status: AgentStatus) -> &'static str {
    match status {
        AgentStatus::PendingInit => "pending_init",
        AgentStatus::Running => "running",
        AgentStatus::Completed => "completed",
        AgentStatus::Errored => "errored",
        AgentStatus::Interrupted => "interrupted",
        AgentStatus::Shutdown => "shutdown",
    }
}

fn status_color(status: AgentStatus) -> (u8, u8, u8) {
    match status {
        AgentStatus::PendingInit | AgentStatus::Running => RUNNING,
        AgentStatus::Completed => ACCENT_SUCCESS,
        AgentStatus::Errored | AgentStatus::Shutdown => FAILED,
        AgentStatus::Interrupted => DIM,
    }
}

fn rgb(color: (u8, u8, u8)) -> ratatui::style::Color {
    ratatui::style::Color::Rgb(color.0, color.1, color.2)
}
