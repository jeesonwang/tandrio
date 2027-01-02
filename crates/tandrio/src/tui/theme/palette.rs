/// Colors for the checklist card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TodoPalette {
    pub border: (u8, u8, u8),
    pub header_accent: (u8, u8, u8),
    pub header_title: (u8, u8, u8),
    pub pending: (u8, u8, u8),
    pub in_progress: (u8, u8, u8),
    pub in_progress_bg: (u8, u8, u8),
    pub completed: (u8, u8, u8),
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
            in_progress_bg: self.select_bg,
            completed: self.accent_success,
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
