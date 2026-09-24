/// Opaque background paired with the dark palette, independent of terminal theme.
pub const BACKGROUND: (u8, u8, u8) = (0x03, 0x03, 0x04);
pub const BG_RESET: Option<(u8, u8, u8)> = Some(BACKGROUND);

/// User row background `#2A2F38`.
pub const USER_BG: (u8, u8, u8) = (0x2A, 0x2F, 0x38);

/// Permission panel background `#1B1F27`.
pub const PERMISSION_BG: (u8, u8, u8) = (0x1B, 0x1F, 0x27);

/// Near-white body text.
pub const FG: (u8, u8, u8) = (0xE6, 0xE6, 0xE6);

/// Timestamps, system text, and expanded title details `#6A6A6A`.
pub const DIM: (u8, u8, u8) = (0x6A, 0x6A, 0x6A);

/// Expanded tool rails and message selection borders.
/// Oscura Midnight `selection_border` `#343048`.
pub const FRAME: (u8, u8, u8) = (0x34, 0x30, 0x48);

/// Collapsed unselected tool titles. Grok Oscura Midnight `gray` `#81868F`.
pub const MUTED: (u8, u8, u8) = (0x81, 0x86, 0x8F);

/// Secondary body text for expanded tool output. Darker than FG so stdout
/// recedes like Codex `Modifier::DIM`.
pub const TOOL_OUTPUT: (u8, u8, u8) = (0x8A, 0x8A, 0x8A);

/// Paths inside expanded tool commands and output.
pub const TOOL_PATH: (u8, u8, u8) = (0xA7, 0xD7, 0xA0);

/// Diff file metadata (`diff --git`, `---`, `+++`).
pub const DIFF_META: (u8, u8, u8) = (0xA5, 0xB4, 0xFC);

/// Diff hunk headers (`@@`).
pub const DIFF_HUNK: (u8, u8, u8) = (0x67, 0xE8, 0xF9);

/// Added and deleted diff lines.
pub const DIFF_INSERT: (u8, u8, u8) = (0x7E, 0xE7, 0x87);
pub const DIFF_DELETE: (u8, u8, u8) = (0xF8, 0x51, 0x49);

/// Very light insert/delete washes; content only, not the rail.
pub const DIFF_INSERT_BG: (u8, u8, u8) = (0x10, 0x2A, 0x18);
pub const DIFF_DELETE_BG: (u8, u8, u8) = (0x2A, 0x12, 0x14);

/// Search line numbers and match counts.
pub const TOOL_NUMBER: (u8, u8, u8) = (0x7D, 0xD3, 0xFC);

/// Git branch `#C4B5FD`.
pub const BRANCH: (u8, u8, u8) = (0xC4, 0xB5, 0xFD);

/// Tool `ok` `#7EE787`. Status line still uses this mint green.
pub const OK: (u8, u8, u8) = (0x7E, 0xE7, 0x87);

/// Grok Oscura Midnight success accent `#50B48C` (softened teal). Bash Ok diamond.
pub const ACCENT_SUCCESS: (u8, u8, u8) = (0x50, 0xB4, 0x8C);

/// Grok Oscura Midnight error accent `#DC5A64` (muted rose-red). Bash Failed diamond.
pub const ACCENT_ERROR: (u8, u8, u8) = (0xDC, 0x5A, 0x64);

/// Blend target for collapsed unselected bash diamonds. Oscura `bg_base` `#030304`.
pub const ACCENT_BLEND_BG: (u8, u8, u8) = (0x03, 0x03, 0x04);

/// Running tool wave accent `#79C0FF`.
pub const RUNNING: (u8, u8, u8) = (0x79, 0xC0, 0xFF);

/// Tool-call writing activity `#E3B341`.
pub const WRITING: (u8, u8, u8) = (0xE3, 0xB3, 0x41);

/// Retry activity `#F0A45D`.
pub const RETRYING: (u8, u8, u8) = (0xF0, 0xA4, 0x5D);

/// Tool `failed` red.
pub const FAILED: (u8, u8, u8) = (0xF8, 0x51, 0x49);

/// Slash selection bar `#3A2F55`.
pub const SLASH_SEL: (u8, u8, u8) = (0x3A, 0x2F, 0x55);

/// Scrollback selection bar `#242424` — lifted from the terminal bg, not reverse video.
pub const SELECT_BG: (u8, u8, u8) = (0x24, 0x24, 0x24);

/// Hovered permission option `#2A2438`.
pub const PERMISSION_HOVER: (u8, u8, u8) = (0x2A, 0x24, 0x38);

/// Input box border `#3A3A3A`.
pub const INPUT_BORDER: (u8, u8, u8) = (0x3A, 0x3A, 0x3A);

/// Focused input box border `#5B4D82`.
pub const INPUT_FOCUS: (u8, u8, u8) = (0x5B, 0x4D, 0x82);

/// In-progress checklist row `#A78BFA`. Same violet as `BRANCH`, more saturated.
pub const TODO_IN_PROGRESS: (u8, u8, u8) = (0xA7, 0x8B, 0xFA);

/// Colors for the checklist card. A new theme adds a `todo_palette` arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TodoPalette {
    pub border: (u8, u8, u8),
    pub header_accent: (u8, u8, u8),
    pub header_title: (u8, u8, u8),
    pub pending: (u8, u8, u8),
    pub in_progress: (u8, u8, u8),
    pub dim: (u8, u8, u8),
}

/// Checklist colors for the active theme.
///
/// `terminal` keeps this palette. It only resets the screen background and
/// assistant text; chrome colors stay on the Oscura values.
pub fn todo_palette(theme: crate::config::ThemePreference) -> TodoPalette {
    match theme {
        crate::config::ThemePreference::Oscura => oscura_todo_palette(),
        crate::config::ThemePreference::Terminal => oscura_todo_palette(),
    }
}

fn oscura_todo_palette() -> TodoPalette {
    TodoPalette {
        border: INPUT_FOCUS,
        header_accent: BRANCH,
        header_title: BRANCH,
        pending: FG,
        in_progress: TODO_IN_PROGRESS,
        dim: DIM,
    }
}

/// Colors for the follow-up queue card. A new theme adds a `queue_palette` arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueuePalette {
    pub border: (u8, u8, u8),
    pub header_accent: (u8, u8, u8),
    pub header_title: (u8, u8, u8),
    pub prefix: (u8, u8, u8),
    pub preview: (u8, u8, u8),
    pub suffix: (u8, u8, u8),
    pub hint: (u8, u8, u8),
    pub selected_bg: (u8, u8, u8),
}

/// Queue-card colors for the active theme.
///
/// `terminal` keeps this palette. It only resets the screen background and
/// assistant text; chrome colors stay on the Oscura values.
pub fn queue_palette(theme: crate::config::ThemePreference) -> QueuePalette {
    match theme {
        crate::config::ThemePreference::Oscura => oscura_queue_palette(),
        crate::config::ThemePreference::Terminal => oscura_queue_palette(),
    }
}

fn oscura_queue_palette() -> QueuePalette {
    QueuePalette {
        border: INPUT_FOCUS,
        header_accent: BRANCH,
        header_title: BRANCH,
        prefix: DIM,
        preview: FG,
        suffix: WRITING,
        hint: DIM,
        selected_bg: SLASH_SEL,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        queue_palette, todo_palette, QueuePalette, TodoPalette, BRANCH, DIM, FG, INPUT_FOCUS,
        SLASH_SEL, TODO_IN_PROGRESS, WRITING,
    };
    use crate::config::ThemePreference;

    #[test]
    fn current_themes_share_the_oscura_queue_palette() {
        let oscura = queue_palette(ThemePreference::Oscura);
        assert_eq!(queue_palette(ThemePreference::Terminal), oscura);
        assert_eq!(
            oscura,
            QueuePalette {
                border: INPUT_FOCUS,
                header_accent: BRANCH,
                header_title: BRANCH,
                prefix: DIM,
                preview: FG,
                suffix: WRITING,
                hint: DIM,
                selected_bg: SLASH_SEL,
            }
        );
    }

    #[test]
    fn current_themes_share_the_oscura_todo_palette() {
        let oscura = todo_palette(ThemePreference::Oscura);
        assert_eq!(todo_palette(ThemePreference::Terminal), oscura);
        assert_eq!(
            oscura,
            TodoPalette {
                border: INPUT_FOCUS,
                header_accent: BRANCH,
                header_title: BRANCH,
                pending: FG,
                in_progress: TODO_IN_PROGRESS,
                dim: DIM,
            }
        );
    }
}
