use crate::config::ThemePreference;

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

/// Colors for the inline follow-up queue list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueuePalette {
    pub header_accent: (u8, u8, u8),
    pub header_title: (u8, u8, u8),
    pub prefix: (u8, u8, u8),
    pub preview: (u8, u8, u8),
    pub suffix: (u8, u8, u8),
    pub hint: (u8, u8, u8),
    pub selected_bg: (u8, u8, u8),
}

/// Color roles shared by all themes. Example hues below refer to Oscura.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    /// Opaque background used unless the terminal supplies its own colors.
    pub background: (u8, u8, u8),
    /// User row background.
    pub user_bg: (u8, u8, u8),
    /// Permission panel background.
    pub permission_bg: (u8, u8, u8),
    /// Primary body text.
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
    /// Collapsed unselected tool titles. Oscura Midnight `gray` `#81868F`.
    pub muted: (u8, u8, u8),
    /// Overlay list scrollbar thumb. Command dropdown `gray_dim` `#5E646C`.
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
    /// Oscura Midnight success accent `#50B48C` (softened teal). Bash Ok diamond.
    pub accent_success: (u8, u8, u8),
    /// Oscura Midnight error accent `#DC5A64` (muted rose-red). Bash Failed diamond.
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

    pub const fn queue(self) -> QueuePalette {
        QueuePalette {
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

pub const PAPER: Palette = Palette {
    background: (0xFA, 0xF9, 0xF5),
    user_bg: (0xEA, 0xE7, 0xDF),
    permission_bg: (0xF0, 0xEC, 0xE5),
    fg: (0x2C, 0x30, 0x38),
    fg_secondary: (0x56, 0x5D, 0x6B),
    dim: (0x67, 0x6C, 0x77),
    border: (0x91, 0x84, 0xAC),
    border_focus: (0x73, 0x56, 0xA0),
    border_muted: (0xB6, 0xAF, 0xC8),
    muted: (0x69, 0x6A, 0x75),
    scrollbar_thumb: (0xA2, 0x99, 0xAE),
    tool_output: (0x56, 0x5D, 0x6B),
    tool_path: (0x31, 0x67, 0x47),
    diff_meta: (0x55, 0x45, 0x95),
    diff_hunk: (0x08, 0x73, 0x84),
    diff_insert: (0x15, 0x64, 0x3B),
    diff_delete: (0xA4, 0x25, 0x31),
    diff_insert_bg: (0xDE, 0xF3, 0xE4),
    diff_delete_bg: (0xFB, 0xE1, 0xE3),
    tool_number: (0x1A, 0x60, 0x9D),
    accent_primary: (0x65, 0x43, 0xAA),
    ok: (0x19, 0x72, 0x43),
    accent_success: (0x27, 0x80, 0x5C),
    accent_error: (0xB4, 0x32, 0x45),
    accent_blend_bg: (0xFA, 0xF9, 0xF5),
    running: (0x21, 0x5F, 0xA9),
    writing: (0x87, 0x58, 0x0C),
    retrying: (0xA6, 0x47, 0x18),
    failed: (0xB5, 0x26, 0x3B),
    slash_sel: (0xDF, 0xD5, 0xF3),
    select_bg: (0xE5, 0xE3, 0xDE),
    permission_hover: (0xE0, 0xD9, 0xF2),
    todo_in_progress: (0x74, 0x42, 0xB5),
};

pub const NEON_PINK: Palette = Palette {
    background: (0x19, 0x0D, 0x22),
    user_bg: (0xA5, 0x65, 0x8E),
    permission_bg: (0x2C, 0x14, 0x32),
    fg: (0xFF, 0xEE, 0xF7),
    fg_secondary: (0xE0, 0xBE, 0xD9),
    dim: (0xBA, 0x9B, 0xB8),
    border: (0xB9, 0x57, 0x91),
    border_focus: (0xA5, 0x65, 0x8E),
    border_muted: (0x90, 0x3C, 0x76),
    muted: (0xBA, 0x96, 0xB9),
    scrollbar_thumb: (0xA0, 0x5D, 0x91),
    tool_output: (0xDE, 0xC3, 0xE2),
    tool_path: (0xE1, 0xA5, 0xFF),
    diff_meta: (0xEE, 0xA4, 0xFF),
    diff_hunk: (0x85, 0xE8, 0xFF),
    diff_insert: (0x82, 0xF8, 0xC4),
    diff_delete: (0xFF, 0x9B, 0x8E),
    diff_insert_bg: (0x12, 0x33, 0x34),
    diff_delete_bg: (0x4A, 0x1D, 0x2E),
    tool_number: (0xFF, 0xCA, 0x75),
    accent_primary: (0xE8, 0x9E, 0xC8),
    ok: (0x78, 0xF3, 0xC5),
    accent_success: (0x47, 0xDA, 0xAD),
    accent_error: (0xFF, 0x70, 0x68),
    accent_blend_bg: (0x19, 0x0D, 0x22),
    running: (0x6F, 0xE5, 0xFF),
    writing: (0xFF, 0xD4, 0x79),
    retrying: (0xFF, 0xAC, 0x75),
    failed: (0xFF, 0x85, 0x7D),
    slash_sel: (0x59, 0x1B, 0x46),
    select_bg: (0x42, 0x1B, 0x3D),
    permission_hover: (0x56, 0x1E, 0x47),
    todo_in_progress: (0xFF, 0x92, 0xD5),
};

pub const KITTY_PINK: Palette = Palette {
    background: (0xFE, 0xEA, 0xF3),
    user_bg: (0xFF, 0xFF, 0xFF),
    permission_bg: (0xFF, 0xF9, 0xFB),
    fg: (0x50, 0x2F, 0x36),
    fg_secondary: (0x69, 0x45, 0x4D),
    dim: (0x78, 0x54, 0x5F),
    border: (0xB6, 0x6A, 0x7C),
    border_focus: (0xBF, 0x36, 0x55),
    border_muted: (0xF4, 0x85, 0x8F),
    muted: (0x79, 0x53, 0x5D),
    scrollbar_thumb: (0xAF, 0x5D, 0x74),
    tool_output: (0x66, 0x44, 0x4E),
    tool_path: (0x79, 0x40, 0x75),
    diff_meta: (0x77, 0x40, 0x74),
    diff_hunk: (0x41, 0x5A, 0x87),
    diff_insert: (0x16, 0x5B, 0x4A),
    diff_delete: (0xA1, 0x22, 0x3A),
    diff_insert_bg: (0xDA, 0xF3, 0xE8),
    diff_delete_bg: (0xFF, 0xD3, 0xDB),
    tool_number: (0x8B, 0x51, 0x0C),
    accent_primary: (0xAD, 0x21, 0x4B),
    ok: (0x19, 0x62, 0x54),
    accent_success: (0x19, 0x68, 0x54),
    accent_error: (0xB4, 0x25, 0x36),
    accent_blend_bg: (0xFE, 0xEA, 0xF3),
    running: (0x40, 0x56, 0x8B),
    writing: (0x89, 0x50, 0x08),
    retrying: (0x9B, 0x42, 0x1F),
    failed: (0xAA, 0x24, 0x30),
    slash_sel: (0xFF, 0xCB, 0xDA),
    select_bg: (0xFB, 0xD6, 0xE5),
    permission_hover: (0xFF, 0xDB, 0xE6),
    todo_in_progress: (0xA1, 0x20, 0x55),
};

// Baseline values for existing Oscura rendering assertions only.
#[cfg(test)]
mod baseline {
    use super::OSCURA;
    pub const TODO_IN_PROGRESS: (u8, u8, u8) = OSCURA.todo_in_progress;
    pub const BACKGROUND: (u8, u8, u8) = OSCURA.background;
    pub const BG_RESET: Option<(u8, u8, u8)> = Some(BACKGROUND);
    pub const USER_BG: (u8, u8, u8) = OSCURA.user_bg;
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
    pub const ACCENT_BLEND_BG: (u8, u8, u8) = OSCURA.accent_blend_bg;
    pub const RUNNING: (u8, u8, u8) = OSCURA.running;
    pub const WRITING: (u8, u8, u8) = OSCURA.writing;
    pub const RETRYING: (u8, u8, u8) = OSCURA.retrying;
    pub const FAILED: (u8, u8, u8) = OSCURA.failed;
    pub const SLASH_SEL: (u8, u8, u8) = OSCURA.slash_sel;
    pub const SELECT_BG: (u8, u8, u8) = OSCURA.select_bg;
    pub const PERMISSION_HOVER: (u8, u8, u8) = OSCURA.permission_hover;
}
#[cfg(test)]
pub use baseline::*;

/// Foregrounds for text drawn on the user message background.
#[derive(Clone, Copy)]
pub(super) struct UserRowColors {
    pub text: (u8, u8, u8),
    pub secondary: (u8, u8, u8),
    pub accent: (u8, u8, u8),
}

impl ThemePreference {
    pub(super) fn colors(self) -> &'static Palette {
        match self {
            Self::Oscura | Self::Terminal => &OSCURA,
            Self::Paper => &PAPER,
            Self::NeonPink => &NEON_PINK,
            Self::KittyPink => &KITTY_PINK,
        }
    }

    pub(super) fn user_row(self) -> UserRowColors {
        let colors = self.colors();
        match self {
            // The pink surface is much lighter than the rest of this theme.
            // Use plum ink on it, leaving the chosen surface and accents intact.
            Self::NeonPink => UserRowColors {
                text: (0x09, 0x03, 0x0D),
                secondary: (0x12, 0x06, 0x1A),
                accent: (0x10, 0x04, 0x14),
            },
            _ => UserRowColors {
                text: colors.fg,
                secondary: if self == Self::Paper {
                    colors.fg_secondary
                } else {
                    colors.dim
                },
                accent: colors.accent_primary,
            },
        }
    }
}

pub fn palette(theme: ThemePreference) -> Palette {
    *theme.colors()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThemePaint {
    pub palette: Palette,
    pub screen_bg: Option<(u8, u8, u8)>,
    pub body_fg: Option<(u8, u8, u8)>,
    pub blend_bg: (u8, u8, u8),
    pub cursor_blends: bool,
}

pub fn theme_paint(theme: ThemePreference) -> ThemePaint {
    let colors = palette(theme);
    match theme {
        ThemePreference::Oscura
        | ThemePreference::Paper
        | ThemePreference::NeonPink
        | ThemePreference::KittyPink => ThemePaint {
            palette: colors,
            screen_bg: Some(colors.background),
            body_fg: Some(colors.fg),
            blend_bg: colors.accent_blend_bg,
            cursor_blends: true,
        },
        ThemePreference::Terminal => ThemePaint {
            palette: colors,
            screen_bg: None,
            body_fg: None,
            blend_bg: (0, 0, 0),
            cursor_blends: false,
        },
    }
}

/// Jump-to-bottom pill colors for the active theme.
pub fn cue_palette(theme: ThemePreference) -> CuePalette {
    let colors = theme.colors();
    CuePalette {
        bg: colors.user_bg,
        fg: theme.user_row().accent,
        hover_bg: colors.accent_primary,
        hover_fg: colors.background,
    }
}

/// Checklist colors for the active theme.
pub fn todo_palette(theme: ThemePreference) -> TodoPalette {
    palette(theme).todo()
}

/// Queue-card colors for the active theme.
pub fn queue_palette(theme: ThemePreference) -> QueuePalette {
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
    fn theme_message_and_cue_text_have_readable_contrast() {
        fn luminance((r, g, b): (u8, u8, u8)) -> f64 {
            let linear = |byte: u8| {
                let c = f64::from(byte) / 255.0;
                if c <= 0.04045 {
                    c / 12.92
                } else {
                    ((c + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b)
        }
        for theme in [
            ThemePreference::Paper,
            ThemePreference::NeonPink,
            ThemePreference::KittyPink,
        ] {
            let row = theme.user_row();
            let colors = theme.colors();
            let bg = colors.user_bg;
            let cue = cue_palette(theme);
            for (fg, bg) in [
                (colors.fg, colors.background),
                (colors.accent_primary, colors.background),
                (colors.diff_insert, colors.diff_insert_bg),
                (colors.diff_delete, colors.diff_delete_bg),
                (row.text, bg),
                (row.secondary, bg),
                (row.accent, bg),
                (cue.fg, cue.bg),
                (cue.hover_fg, cue.hover_bg),
            ] {
                let a = luminance(fg);
                let b = luminance(bg);
                let ratio = (a.max(b) + 0.05) / (a.min(b) + 0.05);
                assert!(ratio >= 4.5, "{theme:?} {fg:?} on {bg:?}: {ratio}");
            }
        }
    }

    #[test]
    fn cue_palette_uses_existing_theme_roles() {
        let expected = CuePalette {
            bg: USER_BG,
            fg: ACCENT_PRIMARY,
            hover_bg: ACCENT_PRIMARY,
            hover_fg: BACKGROUND,
        };
        assert_eq!(cue_palette(ThemePreference::Oscura), expected);
        assert_eq!(cue_palette(ThemePreference::Terminal), expected);
    }

    #[test]
    fn terminal_and_oscura_share_the_queue_palette() {
        let oscura = queue_palette(ThemePreference::Oscura);
        assert_eq!(queue_palette(ThemePreference::Terminal), oscura);
        assert_eq!(
            oscura,
            QueuePalette {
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
    fn terminal_and_oscura_share_the_todo_palette() {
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
