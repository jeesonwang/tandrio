/// Colors for the checklist card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TodoPalette {
    pub border: (u8, u8, u8),
    pub header_accent: (u8, u8, u8),
    pub header_title: (u8, u8, u8),
    pub pending: (u8, u8, u8),
    pub in_progress: (u8, u8, u8),
    pub dim: (u8, u8, u8),
}

/// Colors for the jump-to-bottom pill. Roles come from the active palette.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CuePalette {
    pub bg: (u8, u8, u8),
    pub fg: (u8, u8, u8),
    pub hover_bg: (u8, u8, u8),
    pub hover_fg: (u8, u8, u8),
}

/// Colors for the follow-up queue card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueuePalette {
    pub border: (u8, u8, u8),
    pub border_focus: (u8, u8, u8),
    pub header_accent: (u8, u8, u8),
    pub header_title: (u8, u8, u8),
    pub prefix: (u8, u8, u8),
    pub preview: (u8, u8, u8),
    pub suffix: (u8, u8, u8),
    pub hint: (u8, u8, u8),
    pub selected_bg: (u8, u8, u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    /// Opaque background paired with the dark palette, independent of terminal theme.
    pub background: (u8, u8, u8),
    /// User row background `#2A2F38`.
    pub user_bg: (u8, u8, u8),
    /// Permission panel background `#1B1F27`.
    pub permission_bg: (u8, u8, u8),
    /// Primary body text `#E6E6E6`.
    pub fg: (u8, u8, u8),
    /// Neutral secondary text for arguments, output, and system information `#A8ADB7`.
    pub fg_secondary: (u8, u8, u8),
    /// Timestamps, elapsed time, and auxiliary hints `#81868F`.
    pub dim: (u8, u8, u8),
    /// Unfocused input and passive card borders, soft violet `#7D6AA3`.
    pub border: (u8, u8, u8),
    /// Focused input, active overlays, and selected messages, softer violet `#9B87C7`.
    pub border_focus: (u8, u8, u8),
    /// Auxiliary tool rails, muted violet `#5B4D82`.
    pub border_muted: (u8, u8, u8),
    /// Collapsed unselected tool titles. Grok Oscura Midnight `gray` `#81868F`.
    pub muted: (u8, u8, u8),
    /// Overlay list scrollbar thumb. Grok command dropdown `gray_dim` `#5E646C`.
    pub scrollbar_thumb: (u8, u8, u8),
    /// Expanded tool output; shares the secondary text color by default.
    pub tool_output: (u8, u8, u8),
    /// Subdued green for file mentions, tool paths, and the footer cwd `#A7D7A0`.
    pub tool_path: (u8, u8, u8),
    /// Diff file metadata (`diff --git`, `---`, `+++`).
    pub diff_meta: (u8, u8, u8),
    /// Diff hunk headers (`@@`).
    pub diff_hunk: (u8, u8, u8),
    /// Added and deleted diff lines.
    pub diff_insert: (u8, u8, u8),
    pub diff_delete: (u8, u8, u8),
    /// Very light insert/delete washes; content only, not the rail.
    pub diff_insert_bg: (u8, u8, u8),
    pub diff_delete_bg: (u8, u8, u8),
    /// Search line numbers and match counts.
    pub tool_number: (u8, u8, u8),
    /// Primary violet accent `#C4B5FD` for emphasis across the UI.
    pub accent_primary: (u8, u8, u8),
    /// Tool `ok` `#7EE787`. Status line still uses this mint green.
    pub ok: (u8, u8, u8),
    /// Grok Oscura Midnight success accent `#50B48C` (softened teal). Bash Ok diamond.
    pub accent_success: (u8, u8, u8),
    /// Grok Oscura Midnight error accent `#DC5A64` (muted rose-red). Bash Failed diamond.
    pub accent_error: (u8, u8, u8),
    /// Blend target for collapsed unselected bash diamonds. Oscura `bg_base` `#030304`.
    pub accent_blend_bg: (u8, u8, u8),
    /// Running tool wave accent `#79C0FF`.
    pub running: (u8, u8, u8),
    /// Tool-call writing activity `#E3B341`.
    pub writing: (u8, u8, u8),
    /// Retry activity `#F0A45D`.
    pub retrying: (u8, u8, u8),
    /// Tool `failed` red.
    pub failed: (u8, u8, u8),
    /// Slash selection bar `#3A2F55`.
    pub slash_sel: (u8, u8, u8),
    /// Scrollback selection bar `#242424` — lifted from the terminal bg, not reverse video.
    pub select_bg: (u8, u8, u8),
    /// Hovered permission option `#2A2438`.
    pub permission_hover: (u8, u8, u8),
    /// In-progress checklist row `#A78BFA`. Same violet as `ACCENT_PRIMARY`, more saturated.
    pub todo_in_progress: (u8, u8, u8),
}

impl Palette {
    pub const fn todo(self) -> TodoPalette {
        TodoPalette {
            border: self.border,
            header_accent: self.accent_primary,
            header_title: self.accent_primary,
            pending: self.fg,
            in_progress: self.todo_in_progress,
            dim: self.dim,
        }
    }

    pub const fn cue(self) -> CuePalette {
        CuePalette {
            bg: self.user_bg,
            fg: self.accent_primary,
            hover_bg: self.accent_primary,
            hover_fg: self.background,
        }
    }

    pub const fn queue(self) -> QueuePalette {
        QueuePalette {
            border: self.border,
            border_focus: self.border_focus,
            header_accent: self.accent_primary,
            header_title: self.accent_primary,
            prefix: self.dim,
            preview: self.fg,
            suffix: self.writing,
            hint: self.dim,
            selected_bg: self.slash_sel,
        }
    }
}

const TEXT_SECONDARY: (u8, u8, u8) = (0xA8, 0xAD, 0xB7);

pub const OSCURA: Palette = Palette {
    background: (0x03, 0x03, 0x04),
    user_bg: (0x2A, 0x2F, 0x38),
    permission_bg: (0x1B, 0x1F, 0x27),
    fg: (0xE6, 0xE6, 0xE6),
    fg_secondary: TEXT_SECONDARY,
    dim: (0x81, 0x86, 0x8F),
    border: (0x7D, 0x6A, 0xA3),
    border_focus: (0x9B, 0x87, 0xC7),
    border_muted: (0x5B, 0x4D, 0x82),
    muted: (0x81, 0x86, 0x8F),
    scrollbar_thumb: (0x5E, 0x64, 0x6C),
    tool_output: TEXT_SECONDARY,
    tool_path: (0xA7, 0xD7, 0xA0),
    diff_meta: (0xA5, 0xB4, 0xFC),
    diff_hunk: (0x67, 0xE8, 0xF9),
    diff_insert: (0x7E, 0xE7, 0x87),
    diff_delete: (0xF8, 0x51, 0x49),
    diff_insert_bg: (0x10, 0x2A, 0x18),
    diff_delete_bg: (0x2A, 0x12, 0x14),
    tool_number: (0x7D, 0xD3, 0xFC),
    accent_primary: (0xC4, 0xB5, 0xFD),
    ok: (0x7E, 0xE7, 0x87),
    accent_success: (0x50, 0xB4, 0x8C),
    accent_error: (0xDC, 0x5A, 0x64),
    accent_blend_bg: (0x03, 0x03, 0x04),
    running: (0x79, 0xC0, 0xFF),
    writing: (0xE3, 0xB3, 0x41),
    retrying: (0xF0, 0xA4, 0x5D),
    failed: (0xF8, 0x51, 0x49),
    slash_sel: (0x3A, 0x2F, 0x55),
    select_bg: (0x24, 0x24, 0x24),
    permission_hover: (0x2A, 0x24, 0x38),
    todo_in_progress: (0xA7, 0x8B, 0xFA),
};

#[cfg_attr(not(test), allow(dead_code))]
pub const TODO_IN_PROGRESS: (u8, u8, u8) = OSCURA.todo_in_progress;
pub const BACKGROUND: (u8, u8, u8) = OSCURA.background;
#[cfg_attr(not(test), allow(dead_code))]
pub const BG_RESET: Option<(u8, u8, u8)> = Some(BACKGROUND);
pub const USER_BG: (u8, u8, u8) = OSCURA.user_bg;
pub const PERMISSION_BG: (u8, u8, u8) = OSCURA.permission_bg;
pub const FG: (u8, u8, u8) = OSCURA.fg;
pub const DIM: (u8, u8, u8) = OSCURA.dim;
pub const BORDER: (u8, u8, u8) = OSCURA.border;
pub const BORDER_FOCUS: (u8, u8, u8) = OSCURA.border_focus;
pub const BORDER_MUTED: (u8, u8, u8) = OSCURA.border_muted;
pub const MUTED: (u8, u8, u8) = OSCURA.muted;
pub const SCROLLBAR_THUMB: (u8, u8, u8) = OSCURA.scrollbar_thumb;
pub const TOOL_OUTPUT: (u8, u8, u8) = OSCURA.tool_output;
pub const TOOL_PATH: (u8, u8, u8) = OSCURA.tool_path;
pub const DIFF_META: (u8, u8, u8) = OSCURA.diff_meta;
pub const DIFF_HUNK: (u8, u8, u8) = OSCURA.diff_hunk;
pub const DIFF_INSERT: (u8, u8, u8) = OSCURA.diff_insert;
pub const DIFF_DELETE: (u8, u8, u8) = OSCURA.diff_delete;
pub const DIFF_INSERT_BG: (u8, u8, u8) = OSCURA.diff_insert_bg;
pub const DIFF_DELETE_BG: (u8, u8, u8) = OSCURA.diff_delete_bg;
pub const TOOL_NUMBER: (u8, u8, u8) = OSCURA.tool_number;
pub const ACCENT_PRIMARY: (u8, u8, u8) = OSCURA.accent_primary;
pub const OK: (u8, u8, u8) = OSCURA.ok;
pub const ACCENT_SUCCESS: (u8, u8, u8) = OSCURA.accent_success;
pub const ACCENT_ERROR: (u8, u8, u8) = OSCURA.accent_error;
#[cfg_attr(not(test), allow(dead_code))]
pub const ACCENT_BLEND_BG: (u8, u8, u8) = OSCURA.accent_blend_bg;
pub const RUNNING: (u8, u8, u8) = OSCURA.running;
pub const WRITING: (u8, u8, u8) = OSCURA.writing;
pub const RETRYING: (u8, u8, u8) = OSCURA.retrying;
pub const FAILED: (u8, u8, u8) = OSCURA.failed;
pub const SLASH_SEL: (u8, u8, u8) = OSCURA.slash_sel;
pub const SELECT_BG: (u8, u8, u8) = OSCURA.select_bg;
pub const PERMISSION_HOVER: (u8, u8, u8) = OSCURA.permission_hover;

pub fn palette(theme: crate::config::ThemePreference) -> Palette {
    match theme {
        crate::config::ThemePreference::Oscura | crate::config::ThemePreference::Terminal => OSCURA,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThemePaint {
    pub palette: Palette,
    pub screen_bg: Option<(u8, u8, u8)>,
    pub body_fg: Option<(u8, u8, u8)>,
    pub blend_bg: (u8, u8, u8),
    pub cursor_blends: bool,
}

pub fn theme_paint(theme: crate::config::ThemePreference) -> ThemePaint {
    let colors = palette(theme);
    match theme {
        crate::config::ThemePreference::Oscura => ThemePaint {
            palette: colors,
            screen_bg: Some(colors.background),
            body_fg: Some(colors.fg),
            blend_bg: colors.accent_blend_bg,
            cursor_blends: true,
        },
        crate::config::ThemePreference::Terminal => ThemePaint {
            palette: colors,
            screen_bg: None,
            body_fg: None,
            blend_bg: (0, 0, 0),
            cursor_blends: false,
        },
    }
}

/// Jump-to-bottom pill colors for the active theme.
///
/// Both themes use `palette(theme)`, and `terminal` does not recolor the pill.
pub fn cue_palette(theme: crate::config::ThemePreference) -> CuePalette {
    palette(theme).cue()
}

/// Checklist colors for the active theme.
///
/// Both themes use `palette(theme)`, and `terminal` does not recolor these cards.
pub fn todo_palette(theme: crate::config::ThemePreference) -> TodoPalette {
    palette(theme).todo()
}

/// Queue-card colors for the active theme.
///
/// Both themes use `palette(theme)`, and `terminal` does not recolor these cards.
pub fn queue_palette(theme: crate::config::ThemePreference) -> QueuePalette {
    palette(theme).queue()
}

#[cfg(test)]
mod tests {
    use super::{
        cue_palette, palette, queue_palette, theme_paint, todo_palette, CuePalette, Palette,
        QueuePalette, TodoPalette, ACCENT_BLEND_BG, ACCENT_PRIMARY, BACKGROUND, BG_RESET, BORDER,
        BORDER_FOCUS, BORDER_MUTED, DIM, FG, OSCURA, SCROLLBAR_THUMB, SLASH_SEL, TODO_IN_PROGRESS,
        USER_BG, WRITING,
    };
    use crate::config::ThemePreference;

    #[test]
    fn oscura_palette_matches_the_role_constants() {
        let oscura = palette(ThemePreference::Oscura);
        assert_eq!(palette(ThemePreference::Terminal), oscura);
        assert_eq!(
            oscura,
            Palette {
                background: (0x03, 0x03, 0x04),
                user_bg: (0x2A, 0x2F, 0x38),
                permission_bg: (0x1B, 0x1F, 0x27),
                fg: (0xE6, 0xE6, 0xE6),
                fg_secondary: (0xA8, 0xAD, 0xB7),
                dim: (0x81, 0x86, 0x8F),
                border: (0x7D, 0x6A, 0xA3),
                border_focus: (0x9B, 0x87, 0xC7),
                border_muted: (0x5B, 0x4D, 0x82),
                muted: (0x81, 0x86, 0x8F),
                scrollbar_thumb: (0x5E, 0x64, 0x6C),
                tool_output: (0xA8, 0xAD, 0xB7),
                tool_path: (0xA7, 0xD7, 0xA0),
                diff_meta: (0xA5, 0xB4, 0xFC),
                diff_hunk: (0x67, 0xE8, 0xF9),
                diff_insert: (0x7E, 0xE7, 0x87),
                diff_delete: (0xF8, 0x51, 0x49),
                diff_insert_bg: (0x10, 0x2A, 0x18),
                diff_delete_bg: (0x2A, 0x12, 0x14),
                tool_number: (0x7D, 0xD3, 0xFC),
                accent_primary: (0xC4, 0xB5, 0xFD),
                ok: (0x7E, 0xE7, 0x87),
                accent_success: (0x50, 0xB4, 0x8C),
                accent_error: (0xDC, 0x5A, 0x64),
                accent_blend_bg: (0x03, 0x03, 0x04),
                running: (0x79, 0xC0, 0xFF),
                writing: (0xE3, 0xB3, 0x41),
                retrying: (0xF0, 0xA4, 0x5D),
                failed: (0xF8, 0x51, 0x49),
                slash_sel: (0x3A, 0x2F, 0x55),
                select_bg: (0x24, 0x24, 0x24),
                permission_hover: (0x2A, 0x24, 0x38),
                todo_in_progress: (0xA7, 0x8B, 0xFA),
            }
        );
        assert_eq!(oscura.background, BACKGROUND);
        assert_eq!(oscura.accent_blend_bg, ACCENT_BLEND_BG);
        assert_eq!(oscura.fg, FG);
        assert_eq!(oscura.dim, DIM);
        assert_eq!(oscura.scrollbar_thumb, SCROLLBAR_THUMB);
        assert_eq!(oscura.accent_primary, ACCENT_PRIMARY);
        assert_eq!(oscura.border, BORDER);
        assert_eq!(oscura.border_focus, BORDER_FOCUS);
        assert_eq!(oscura.border_muted, BORDER_MUTED);
        assert_eq!(oscura.todo_in_progress, TODO_IN_PROGRESS);
        assert_eq!(oscura.writing, WRITING);
        assert_eq!(oscura.slash_sel, SLASH_SEL);
        assert_eq!(BG_RESET, Some(oscura.background));
        assert_eq!(todo_palette(ThemePreference::Oscura), oscura.todo());
        assert_eq!(queue_palette(ThemePreference::Oscura), oscura.queue());
        assert_eq!(todo_palette(ThemePreference::Terminal), oscura.todo());
        assert_eq!(queue_palette(ThemePreference::Terminal), oscura.queue());
    }

    #[test]
    fn theme_paint_shares_the_oscura_palette() {
        let oscura = theme_paint(ThemePreference::Oscura);
        let terminal = theme_paint(ThemePreference::Terminal);
        assert_eq!(oscura.palette, OSCURA);
        assert_eq!(terminal.palette, OSCURA);
        assert_eq!(oscura.screen_bg, Some(OSCURA.background));
        assert_eq!(oscura.body_fg, Some(OSCURA.fg));
        assert_eq!(oscura.blend_bg, OSCURA.accent_blend_bg);
        assert!(oscura.cursor_blends);
        assert_eq!(terminal.screen_bg, None);
        assert_eq!(terminal.body_fg, None);
        assert_eq!(terminal.blend_bg, (0, 0, 0));
        assert!(!terminal.cursor_blends);
        assert_eq!(OSCURA.background, OSCURA.accent_blend_bg);
    }

    #[test]
    fn cue_palette_uses_existing_theme_roles() {
        let expected = CuePalette {
            bg: USER_BG,
            fg: ACCENT_PRIMARY,
            hover_bg: ACCENT_PRIMARY,
            hover_fg: BACKGROUND,
        };
        assert_eq!(palette(ThemePreference::Oscura).cue(), expected);
        assert_eq!(cue_palette(ThemePreference::Oscura), expected);
        assert_eq!(cue_palette(ThemePreference::Terminal), expected);
    }

    #[test]
    fn current_themes_share_the_oscura_queue_palette() {
        let oscura = queue_palette(ThemePreference::Oscura);
        assert_eq!(queue_palette(ThemePreference::Terminal), oscura);
        assert_eq!(
            oscura,
            QueuePalette {
                border: BORDER,
                border_focus: BORDER_FOCUS,
                header_accent: ACCENT_PRIMARY,
                header_title: ACCENT_PRIMARY,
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
                border: BORDER,
                header_accent: ACCENT_PRIMARY,
                header_title: ACCENT_PRIMARY,
                pending: FG,
                in_progress: TODO_IN_PROGRESS,
                dim: DIM,
            }
        );
    }
}
