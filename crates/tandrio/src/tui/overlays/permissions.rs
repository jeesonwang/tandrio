use crossterm::event::{KeyCode, KeyEvent};
use ratatui::text::Line;
use unicode_width::UnicodeWidthStr;

use super::{overlay_blocks_modified_char, OverlayCtx};
use crate::config::ThemePreference;
use crate::tui::card::plain_selection_row_with_detail;
use crate::ui::InputEvent;

/// Canonical `/permissions` modes, slash tokens, and card descriptions in display order.
pub const PERMISSION_CHOICES: [(shell::PermissionMode, &str, &str); 4] = [
    (
        shell::PermissionMode::Default,
        "default",
        "Ask before edits and commands",
    ),
    (
        shell::PermissionMode::AcceptEdits,
        "accept-edits",
        "Auto-approve file edits",
    ),
    (
        shell::PermissionMode::Auto,
        "auto",
        "Auto-approve workspace edits and safe tools",
    ),
    (
        shell::PermissionMode::Bypass,
        "always-approve",
        "Skip all permission prompts",
    ),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermissionsState {
    /// Effective mode, including workspace trust restrictions.
    pub current: shell::PermissionMode,
    pub configured: shell::PermissionMode,
    pub selected: usize,
}

impl PermissionsState {
    pub fn new(current: shell::PermissionMode, configured: shell::PermissionMode) -> Self {
        let selected = PERMISSION_CHOICES
            .iter()
            .position(|(mode, _, _)| *mode == configured)
            .unwrap_or(0);
        Self {
            current,
            configured,
            selected,
        }
    }
}

pub(crate) fn handle_key(
    state: &mut PermissionsState,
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
        KeyCode::Enter => submit(state),
        _ => None,
    }
}

pub(crate) fn move_selection(state: &mut PermissionsState, delta: i32) {
    let last = PERMISSION_CHOICES.len().saturating_sub(1) as i32;
    state.selected = (state.selected as i32).saturating_add(delta).clamp(0, last) as usize;
}

pub(crate) fn submit(state: &PermissionsState) -> Option<InputEvent> {
    let (mode, _, _) = PERMISSION_CHOICES.get(state.selected)?;
    if *mode == state.configured {
        None
    } else {
        Some(InputEvent::Line(format!(
            "/permissions {}",
            mode.as_slash_str()
        )))
    }
}

pub(crate) fn is_current(state: &PermissionsState) -> bool {
    PERMISSION_CHOICES
        .get(state.selected)
        .is_some_and(|(mode, _, _)| *mode == state.configured)
}

pub(crate) fn render(
    theme: ThemePreference,
    state: &PermissionsState,
    content_w: usize,
) -> Vec<Line<'static>> {
    PERMISSION_CHOICES
        .iter()
        .map(|(mode, token, detail)| {
            let prefix = if *mode == state.current {
                "✓ "
            } else if *mode == state.configured {
                "· "
            } else {
                "  "
            };
            let label = if content_w > 18 {
                format!("{prefix}{token:<15}")
            } else {
                format!("{prefix}{token}")
            };
            // Prefixes contain 2-col non-ASCII markers, while descriptions are ASCII.
            let available = content_w.saturating_sub(UnicodeWidthStr::width(label.as_str()) + 1);
            let short = match mode {
                shell::PermissionMode::Default => "Ask first",
                shell::PermissionMode::AcceptEdits => "Allow edits",
                shell::PermissionMode::Auto
                    if available >= "Workspace edits + safe tools".len() =>
                {
                    "Workspace edits + safe tools"
                }
                shell::PermissionMode::Auto if available >= "Edits + safe tools".len() => {
                    "Edits + safe tools"
                }
                shell::PermissionMode::Auto => "Safe tools",
                shell::PermissionMode::Bypass => "Skip prompts",
            };
            let limited = state.configured != state.current && *mode == state.configured;
            if limited && available < "Limited".len() {
                return plain_selection_row_with_detail(
                    theme,
                    &format!("· Limited: {token}"),
                    "",
                    content_w,
                    false,
                );
            }
            let detail = if limited {
                if available >= "Limited by workspace trust".len() {
                    "Limited by workspace trust"
                } else {
                    "Limited"
                }
            } else if short.len() > available && *mode == shell::PermissionMode::Auto {
                return plain_selection_row_with_detail(
                    theme,
                    &format!("{prefix}{token}"),
                    short,
                    content_w,
                    true,
                );
            } else if detail.len() <= available {
                *detail
            } else {
                short
            };
            plain_selection_row_with_detail(
                theme,
                &label,
                detail,
                content_w,
                detail.len() <= available,
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row_text(line: &Line<'_>) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn permissions_render_uses_display_width_for_non_ascii_prefixes() {
        let limited = PermissionsState::new(
            shell::PermissionMode::Default,
            shell::PermissionMode::AcceptEdits,
        );
        // "· accept-edits   " has display width 17 (+ 1 separating space = 18);
        // 44 - 18 = 26 fits "Limited by workspace trust" (26 cols) exactly.
        let rows = render(ThemePreference::Oscura, &limited, 44);
        assert!(
            row_text(&rows[1]).contains("Limited by workspace trust"),
            "{:?}",
            row_text(&rows[1])
        );

        let default = PermissionsState::new(
            shell::PermissionMode::Default,
            shell::PermissionMode::Default,
        );
        // "✓ default        " has display width 17 (+ 1 separating space = 18);
        // 47 - 18 = 29 fits "Ask before edits and commands" (29 cols) exactly.
        let rows = render(ThemePreference::Oscura, &default, 47);
        assert!(
            row_text(&rows[0]).contains("Ask before edits and commands"),
            "{:?}",
            row_text(&rows[0])
        );
    }
}
