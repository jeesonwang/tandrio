//! Shared color roles, theme selection and terminal painting policy.
mod decoration;
mod kitty_pink;
mod neon_pink;
mod oscura;
mod palette;
mod paper;
#[cfg(test)]
mod tests;

use crate::config::ThemePreference;
use decoration::ThemeDecorations;
pub use kitty_pink::KITTY_PINK;
pub use neon_pink::NEON_PINK;
#[cfg(test)]
pub use oscura::baseline::*;
pub use oscura::OSCURA;
pub use palette::{CuePalette, Palette, QueuePalette, TodoPalette};
pub use paper::PAPER;
#[cfg(test)]
pub(super) use tests::assert_readable_contrast;

/// Foregrounds for text drawn on the user message background.
#[derive(Clone, Copy)]
pub(super) struct UserRowColors {
    pub text: (u8, u8, u8),
    pub secondary: (u8, u8, u8),
    pub accent: (u8, u8, u8),
    pub dim_marker: bool,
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

    pub(super) fn decorations(self) -> ThemeDecorations {
        match self {
            Self::KittyPink => kitty_pink::DECORATIONS,
            _ => ThemeDecorations::default(),
        }
    }

    /// Oscura and Terminal preserve Syntect's original token colors.
    pub(super) fn syntax_palette(self) -> Option<&'static Palette> {
        match self {
            Self::Oscura | Self::Terminal => None,
            _ => Some(self.colors()),
        }
    }

    pub(super) fn user_row(self) -> UserRowColors {
        let colors = self.colors();
        match self {
            Self::NeonPink => neon_pink::USER_ROW,
            _ => UserRowColors {
                text: colors.fg,
                secondary: if self == Self::KittyPink {
                    colors.dim
                } else {
                    colors.fg_secondary
                },
                accent: colors.accent_primary,
                dim_marker: matches!(self, Self::Oscura | Self::Terminal),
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
    let mut todo = palette(theme).todo();
    todo.in_progress_bg = match theme {
        ThemePreference::Oscura | ThemePreference::Terminal => (0x25, 0x21, 0x34),
        ThemePreference::Paper => (0xE8, 0xE5, 0xF3),
        ThemePreference::NeonPink | ThemePreference::KittyPink => todo.in_progress_bg,
    };
    todo
}

/// Queue-card colors for the active theme.
pub fn queue_palette(theme: ThemePreference) -> QueuePalette {
    palette(theme).queue()
}
