use std::time::Instant;

use crossterm::event::{Event, KeyCode, KeyEvent};
use ratatui::text::Line;
use unicode_width::UnicodeWidthStr;

use super::{overlay_blocks_modified_char, OverlayCtx};
use crate::config::ThemePreference;
use crate::tui::card::{plain_selection_row_with_detail, CardLayout};
use crate::ui::InputEvent;

// Mode marker, longest compact name, separator and restriction indicator.
pub(crate) const MIN_ROW_WIDTH: usize = "  always !".len();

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
        "Allow safe actions, review others with AI",
    ),
    (
        shell::PermissionMode::Bypass,
        "always-approve",
        "Skip all permission prompts",
    ),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermissionsState {
    trust: shell::WorkspaceTrust,
    /// Effective mode, including workspace trust restrictions.
    pub current: shell::PermissionMode,
    pub configured: shell::PermissionMode,
    pub selected: usize,
    rows: PermissionRows,
}

/// Both permission pickers use the same choice indices. A queued confirmation
/// is valid only while its target has remained visible since capture.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct PermissionRows {
    input_since: Option<Instant>,
    row_since: [Option<Instant>; PERMISSION_CHOICES.len()],
}

impl PermissionRows {
    pub(super) fn note_frame(&mut self, indices: impl Iterator<Item = usize>) {
        let now = Instant::now();
        let mut visible = [None; PERMISSION_CHOICES.len()];
        for index in indices {
            if index < visible.len() {
                visible[index] = Some(self.row_since[index].unwrap_or(now));
            }
        }
        self.input_since = visible
            .iter()
            .any(Option::is_some)
            .then(|| self.input_since.unwrap_or(now));
        self.row_since = visible;
    }

    pub(super) fn accepts(&self, index: usize, captured_at: Instant) -> bool {
        self.row_since
            .get(index)
            .is_some_and(|at| at.is_some_and(|t| captured_at >= t))
    }
}

impl PermissionsState {
    pub fn new(trust: shell::WorkspaceTrust, configured: shell::PermissionMode) -> Self {
        let selected = PERMISSION_CHOICES
            .iter()
            .position(|(mode, _, _)| *mode == configured)
            .unwrap_or(0);
        Self {
            trust,
            current: configured.effective_for_trust(trust),
            configured,
            selected,
            rows: PermissionRows::default(),
        }
    }

    pub(crate) fn note_frame(&mut self, layout: Option<&CardLayout>) {
        self.rows.note_frame(
            layout
                .into_iter()
                .flat_map(|layout| &layout.row_hits)
                .filter_map(|&(index, area)| (!area.is_empty()).then_some(index)),
        );
    }

    pub(crate) fn accepts_input(&self, event: &Event, captured_at: Instant) -> bool {
        if matches!(event, Event::Key(key) if key.code == KeyCode::Enter) {
            self.rows.accepts(self.selected, captured_at)
        } else {
            self.rows.input_since.is_some_and(|at| captured_at >= at)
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
    (0..PERMISSION_CHOICES.len())
        .map(|i| row(theme, state, content_w, i))
        .collect()
}

pub(crate) fn row(
    theme: ThemePreference,
    state: &PermissionsState,
    content_w: usize,
    index: usize,
) -> Line<'static> {
    let (mode, token, detail) = &PERMISSION_CHOICES[index];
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
        shell::PermissionMode::Auto if available >= "Workspace edits + AI review".len() => {
            "Workspace edits + AI review"
        }
        shell::PermissionMode::Auto if available >= "Edits + AI review".len() => {
            "Edits + AI review"
        }
        shell::PermissionMode::Auto => "AI review",
        shell::PermissionMode::Bypass => "Skip prompts",
    };
    let limited = mode.effective_for_trust(state.trust) != *mode;
    if limited && available < "Limited".len() {
        // All three restricted tokens start with 'a'. Keep the distinguishing
        // part visible before spending the remaining columns on the warning.
        let room = content_w.saturating_sub(prefix.width());
        let name = if token.len() + " lim".len() <= room {
            *token
        } else {
            match mode {
                shell::PermissionMode::AcceptEdits => "edits",
                shell::PermissionMode::Bypass => "always",
                _ => *token,
            }
        };
        let remaining = room.saturating_sub(name.len() + 1);
        let warning = ["Limited", "lim", "!"]
            .into_iter()
            .find(|warning| warning.len() <= remaining)
            .unwrap_or_default();
        return plain_selection_row_with_detail(
            theme,
            &format!("{prefix}{name}"),
            warning,
            content_w,
            true,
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
    plain_selection_row_with_detail(theme, &label, detail, content_w, detail.len() <= available)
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
            shell::WorkspaceTrust::Untrusted,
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
            shell::WorkspaceTrust::Trusted,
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
