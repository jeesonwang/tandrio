use crossterm::event::{KeyCode, KeyEvent};
use tools::SubagentSnapshot;

use super::{overlay_blocks_modified_char, OverlayCtx};
use crate::extensions_ui::truncate_ellipsis;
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
    if width == 0 {
        return Vec::new();
    }
    if snaps.is_empty() {
        return vec![truncate_ellipsis("No subagents", width)];
    }
    let mut lines = Vec::new();
    for snap in snaps {
        push_fit(&mut lines, &format!("{:?}", snap.status), width);
        push_fit(&mut lines, &snap.agent_id, width);
        if let Some(submission) = snap.submission_id.as_deref() {
            push_fit(&mut lines, submission, width);
        }
        if let Some(message) = snap.message.as_deref() {
            if !message.is_empty() {
                push_fit(&mut lines, message, width);
            }
        }
        if let Some(path) = snap.session_path.as_deref() {
            if !path.is_empty() {
                push_fit(&mut lines, path, width);
            }
        }
        if snap.resident {
            push_fit(&mut lines, "resident", width);
        }
        if snap.reloadable {
            push_fit(&mut lines, "reloadable", width);
        }
        if let Some(failure) = snap.reload_failure.as_deref() {
            push_fit(&mut lines, &reload_reason_label(failure), width);
        }
    }
    lines
}

fn push_fit(lines: &mut Vec<String>, text: &str, width: usize) {
    let fitted = truncate_ellipsis(text, width);
    if !fitted.is_empty() {
        lines.push(fitted);
    }
}
