use super::Palette;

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

// Baseline values for existing Oscura rendering assertions only.
#[cfg(test)]
pub mod baseline {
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
