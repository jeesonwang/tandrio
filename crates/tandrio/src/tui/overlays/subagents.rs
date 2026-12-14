use std::cmp::Ordering;

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use tools::{sanitize_display_text, AgentPath, AgentSnapshot, AgentStatus};
use unicode_width::UnicodeWidthStr;

use super::{overlay_blocks_modified_char, OverlayCtx};
use crate::config::ThemePreference;
use crate::extensions_ui::truncate_ellipsis;
use crate::tui::tool_label;
use crate::ui::InputEvent;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SubagentsState {
    pub selected: usize,
    pub rows: usize,
    pub selected_session_id: Option<String>,
    pub selection_invalidated: bool,
    pub last_opened_session_id: Option<String>,
    pub initialized: bool,
    pub hint: Option<String>,
}

fn snapshot_identity(snap: &AgentSnapshot) -> &str {
    if !snap.session_id.is_empty() {
        &snap.session_id
    } else {
        &snap.canonical_path
    }
}

impl SubagentsState {
    pub(crate) fn with_last_opened(last_opened_session_id: Option<String>) -> Self {
        Self {
            last_opened_session_id,
            ..Self::default()
        }
    }

    /// Synchronize selection with the live snapshot list, preserving the selected row by
    /// `session_id` and invalidating highlight if that row disappears.
    /// Returns `true` when an active selection just became invalidated.
    pub(crate) fn sync_snapshots(&mut self, snaps: &[AgentSnapshot]) -> bool {
        let ordered = sort_snapshots(snaps);
        self.rows = ordered.len();
        if !self.initialized {
            self.initialized = true;
            self.selection_invalidated = false;
            self.hint = None;
            if ordered.is_empty() {
                self.selected = 0;
                self.selected_session_id = None;
            } else if let Some(idx) = self.last_opened_session_id.as_deref().and_then(|id| {
                ordered
                    .iter()
                    .position(|snap| snapshot_identity(snap) == id)
            }) {
                self.selected = idx;
                self.selected_session_id = Some(snapshot_identity(ordered[idx]).to_string());
            } else {
                self.selected = 0;
                self.selected_session_id = Some(snapshot_identity(ordered[0]).to_string());
            }
            return false;
        }
        if self.selection_invalidated {
            self.selected = 0;
            self.selected_session_id = None;
            return false;
        }
        if let Some(prev_id) = self.selected_session_id.as_deref() {
            if let Some(idx) = ordered
                .iter()
                .position(|snap| snapshot_identity(snap) == prev_id)
            {
                self.selected = idx;
                false
            } else {
                self.selected_session_id = None;
                self.selection_invalidated = true;
                self.selected = 0;
                self.hint = Some("Selected subagent removed — select another row".to_string());
                true
            }
        } else {
            if !ordered.is_empty() {
                self.selected = 0;
                self.selected_session_id = Some(snapshot_identity(ordered[0]).to_string());
                self.hint = None;
            } else {
                self.selected = 0;
            }
            false
        }
    }

    pub(crate) fn move_selection_with(&mut self, snaps: &[AgentSnapshot], delta: i32) {
        let _ = self.sync_snapshots(snaps);
        let ordered = sort_snapshots(snaps);
        self.rows = ordered.len();
        if ordered.is_empty() {
            self.selected = 0;
            self.selected_session_id = None;
            return;
        }
        let last = ordered.len().saturating_sub(1) as i32;
        let next = if self.selection_invalidated || self.selected_session_id.is_none() {
            if delta >= 0 {
                0
            } else {
                last as usize
            }
        } else {
            (self.selected as i32).saturating_add(delta).clamp(0, last) as usize
        };
        self.selected = next;
        self.selected_session_id = Some(snapshot_identity(ordered[next]).to_string());
        self.selection_invalidated = false;
        self.hint = None;
    }

    pub(crate) fn select_index(&mut self, snaps: &[AgentSnapshot], idx: usize) {
        let ordered = sort_snapshots(snaps);
        self.rows = ordered.len();
        self.initialized = true;
        if let Some(snap) = ordered.get(idx) {
            self.selected = idx;
            self.selected_session_id = Some(snapshot_identity(snap).to_string());
            self.selection_invalidated = false;
            self.hint = None;
        }
    }

    pub(crate) fn activate_selected(&mut self, snaps: &[AgentSnapshot]) -> Option<AgentSnapshot> {
        let _ = self.sync_snapshots(snaps);
        if self.selection_invalidated {
            self.hint = Some("Selected subagent removed — select another row".to_string());
            return None;
        }
        let selected_id = self.selected_session_id.as_deref()?;
        let ordered = sort_snapshots(snaps);
        let snap = ordered
            .into_iter()
            .find(|snap| snapshot_identity(snap) == selected_id)
            .cloned()?;
        self.last_opened_session_id = Some(snapshot_identity(&snap).to_string());
        self.hint = None;
        Some(snap)
    }
}

pub(crate) fn compare_tree_snapshots(a: &AgentSnapshot, b: &AgentSnapshot) -> Ordering {
    a.canonical_path
        .split('/')
        .cmp(b.canonical_path.split('/'))
        .then_with(|| a.session_id.cmp(&b.session_id))
}

pub(crate) fn sort_snapshots(snaps: &[AgentSnapshot]) -> Vec<&AgentSnapshot> {
    let mut sorted: Vec<&AgentSnapshot> = snaps.iter().collect();
    sorted.sort_by(|a, b| compare_tree_snapshots(a, b));
    sorted
}

pub(crate) fn sort_snapshots_owned(snaps: &mut [AgentSnapshot]) {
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
    state: &mut SubagentsState,
    key: KeyEvent,
    ctx: OverlayCtx<'_>,
) -> Option<InputEvent> {
    if overlay_blocks_modified_char(&key) {
        return None;
    }
    match key.code {
        KeyCode::Up | KeyCode::Char('k' | 'K') => {
            move_selection(state, -1, ctx);
            None
        }
        KeyCode::Down | KeyCode::Char('j' | 'J') => {
            move_selection(state, 1, ctx);
            None
        }
        KeyCode::PageUp => {
            move_selection(state, -ctx.page_step, ctx);
            None
        }
        KeyCode::PageDown => {
            move_selection(state, ctx.page_step, ctx);
            None
        }
        KeyCode::Esc => None,
        _ => None,
    }
}

pub(crate) fn move_selection(state: &mut SubagentsState, delta: i32, ctx: OverlayCtx<'_>) {
    state.move_selection_with(ctx.subagents, delta);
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

pub(crate) fn render_lines(
    theme: ThemePreference,
    snaps: &[AgentSnapshot],
    width: usize,
) -> Vec<String> {
    render_rows(theme, snaps, width)
        .into_iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect()
}

pub(crate) fn render_rows(
    theme: ThemePreference,
    snaps: &[AgentSnapshot],
    width: usize,
) -> Vec<Line<'static>> {
    if width == 0 {
        return Vec::new();
    }
    if snaps.is_empty() {
        return vec![plain_line(theme, &truncate_ellipsis("No subagents", width))];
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
        .map(|snap| paint_row(theme, snap, width, base_depth))
        .collect()
}

const MIN_TASK_TAIL_WITH_ROLE_COLS: usize = 16;

fn paint_row(
    theme: ThemePreference,
    snap: &AgentSnapshot,
    width: usize,
    base_depth: usize,
) -> Line<'static> {
    let colors = theme.colors();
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
    let status_style = Style::default().fg(rgb(status_color(theme, snap.status)));
    let fg_style = Style::default().fg(rgb(colors.fg));
    let dim_style = Style::default().fg(rgb(colors.dim));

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
        // Reclaim padding before clipping the task or activity text.
        let compact = head_cols + UnicodeWidthStr::width(rest_text.as_str()) > width;
        spans.push(Span::styled(if compact { " " } else { "  " }, fg_style));
        spans.push(Span::styled(status.to_string(), status_style));
        let rest_text = if compact {
            format!(" {rest}")
        } else {
            rest_text
        };
        push_fitted_rest(
            &mut spans,
            rest_text,
            width,
            head_cols - usize::from(compact),
            fg_style,
        );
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

fn plain_line(theme: ThemePreference, text: &str) -> Line<'static> {
    Line::from(Span::styled(
        text.to_string(),
        Style::default().fg(rgb(theme.colors().fg)),
    ))
}

fn row_rest(snap: &AgentSnapshot) -> String {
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

fn activity_tail(snap: &AgentSnapshot) -> Option<String> {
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

fn status_color(theme: ThemePreference, status: AgentStatus) -> (u8, u8, u8) {
    let colors = theme.colors();
    match status {
        AgentStatus::PendingInit | AgentStatus::Running => colors.running,
        AgentStatus::Completed => colors.accent_success,
        AgentStatus::Errored | AgentStatus::Shutdown => colors.failed,
        AgentStatus::Interrupted => colors.dim,
    }
}

fn rgb(color: (u8, u8, u8)) -> ratatui::style::Color {
    ratatui::style::Color::Rgb(color.0, color.1, color.2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use std::path::Path;

    fn snap(path: &str, sid: &str, status: AgentStatus) -> AgentSnapshot {
        AgentSnapshot {
            root_session_id: "root-1".into(),
            session_id: sid.into(),
            parent_session_id: "root-1".into(),
            canonical_path: path.into(),
            task_name: path.rsplit('/').next().unwrap_or(path).into(),
            role_name: "default".into(),
            status,
            resident: true,
            resumable: true,
            last_turn_id: None,
            active_turn_id: None,
            message: None,
            result_truncated: false,
            session_path: None,
            reload_failure: None,
            task_line: Some(format!("task for {path}")),
            activity_name: None,
            activity_summary: None,
            segment_started_at: None,
            segment_elapsed_ms: None,
            waiting_for_approval: false,
            can_background_bash: true,
        }
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn test_ctx<'a>(subagents: &'a [AgentSnapshot]) -> OverlayCtx<'a> {
        OverlayCtx {
            width: 80,
            height: 24,
            page_step: 10,
            queued: &[],
            cwd: Path::new("."),
            subagents,
        }
    }

    #[test]
    fn subagents_state_clears_highlight_on_removed_row_and_blocks_blind_enter() {
        let a = snap("/root/a", "sid-a", AgentStatus::Running);
        let b = snap("/root/b", "sid-b", AgentStatus::Running);
        let c = snap("/root/c", "sid-c", AgentStatus::Completed);
        let initial = vec![a.clone(), b.clone()];

        let mut state = SubagentsState::default();
        state.sync_snapshots(&initial);
        assert_eq!(state.selected_session_id.as_deref(), Some("sid-a"));
        assert!(!state.selection_invalidated);

        // Move highlight to /root/b
        let _ = handle_key(&mut state, key(KeyCode::Down), test_ctx(&initial));
        assert_eq!(state.selected, 1);
        assert_eq!(state.selected_session_id.as_deref(), Some("sid-b"));

        // Inserting a new row before /root/b preserves selection by session_id
        let z0 = snap("/root/0", "sid-0", AgentStatus::Running);
        let shifted = vec![z0.clone(), a.clone(), b.clone()];
        state.sync_snapshots(&shifted);
        assert_eq!(state.selected, 2);
        assert_eq!(state.selected_session_id.as_deref(), Some("sid-b"));
        assert!(!state.selection_invalidated);

        // Live snapshot removes currently selected /root/b -> clears highlight & sets selection_invalidated
        let after_remove = vec![a.clone(), c.clone()];
        state.sync_snapshots(&after_remove);
        assert_eq!(state.selected_session_id, None);
        assert!(state.selection_invalidated);
        assert!(state.hint.is_some());

        // Pressing Enter before explicit re-selection returns None and keeps hint
        assert_eq!(state.activate_selected(&after_remove), None);
        assert!(state.selection_invalidated);
        assert!(state.hint.is_some());

        // Pressing Down explicitly re-selects a valid row, clearing selection_invalidated
        let _ = handle_key(&mut state, key(KeyCode::Down), test_ctx(&after_remove));
        assert!(!state.selection_invalidated);
        assert_eq!(state.selected, 0);
        assert_eq!(state.selected_session_id.as_deref(), Some("sid-a"));

        // Now Enter opens /root/a and records last_opened_session_id
        let chosen = state.activate_selected(&after_remove);
        assert_eq!(
            chosen.as_ref().map(|item| item.session_id.as_str()),
            Some("sid-a")
        );
        assert_eq!(state.last_opened_session_id.as_deref(), Some("sid-a"));
    }
}
