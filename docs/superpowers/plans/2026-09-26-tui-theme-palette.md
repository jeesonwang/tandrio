# TUI Theme Palette Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Put the Oscura role colors on one `Palette` value, derive the todo and queue cards from it, and move the existing `terminal` exceptions into one `ThemePaint` value.

**Architecture:** `OSCURA` is the only color table. `palette(theme)` returns it for both `Oscura` and `Terminal`. `Palette::todo` and `Palette::queue` build `TodoPalette` and `QueuePalette` from those fields, so `todo_palette` and `queue_palette` stay the painter API. Public constants (`FG`, `DIM`, …) become aliases of `OSCURA` fields, so current painters keep compiling. `terminal` is not a second table. `theme_paint(theme)` carries the four exceptions that already exist: screen background, assistant body foreground, the blend target used by the status sweep and dimmed diamonds, and whether the streaming cursor blends.

**Tech Stack:** Rust, existing `ThemePreference`, ratatui `Color` only at the paint call sites. No new crates. `theme.rs` does not import ratatui.

**Design source:** The structure agreed in the thread that produced this plan. Behavior source for `terminal` is `docs/superpowers/specs/2026-09-23-tui-settings-design.md` §5 (the paragraph that starts `terminal` 只改两处, through the `StreamingTail` sentence). Do not invent a third theme.

## Global Constraints

- No visible change. `oscura` pixels stay. `terminal` still resets only the screen background and assistant body text, blends the status-sweep trough and the collapsed Run diamond toward black `(0, 0, 0)`, and paints the streaming-cursor cell background as `Color::Reset`.
- User-bar text stays `FG` `#E6E6E6` on `USER_BG` `#2A2F38` in both themes. Do not route `LineStyle::User` through `body_fg`.
- `StreamingTail` keeps blending `BACKGROUND` toward `RUNNING` and then `FG` in both themes. Do not read `ThemePaint::blend_bg` there.
- Same numeric color, different role, stays two fields: `ok` and `diff_insert` are both `#7EE787`; `failed` and `diff_delete` are both `#F85149`; `background` and `accent_blend_bg` are both `#030304`.
- Do not replace `rgb(FG)` / `rgb(DIM)` / the other role constants at paint sites. Aliases cover them.
- Do not add a settings row, a `ThemePreference` variant, or a light palette.
- `pub use theme::*` in `crates/nanobuild/src/tui/mod.rs` already re-exports new public items. Do not add a second export list.
- rustc on PATH is 1.98. Do not set `RUSTC`. Do not use let-chains or `is_multiple_of`.
- One cargo invocation per step, one filter, unless the filter is a shared prefix of the tests named in that step. `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target`. `--offline`. `cargo test -p nanobuild --lib`. Never `cargo test --workspace`. Never `cargo test --bin nanobuild`.
- Format only files the task edits. Do not stage rustfmt-only diffs in other files.
- Stage explicit paths. Commit `<type>: <description>`. No co-author trailer.

## File map

| File | Responsibility |
| --- | --- |
| `crates/nanobuild/src/tui/theme.rs` | `Palette`, `OSCURA`, role-constant aliases, `palette`, `todo` / `queue` derivation, `ThemePaint`, `theme_paint` |
| `crates/nanobuild/src/tui/app.rs` | Import `theme_paint` so the app modules can call it |
| `crates/nanobuild/src/tui/app/frame.rs` | Screen-clear style reads `theme_paint` |
| `crates/nanobuild/src/tui/app/style.rs` | `body_text_fg` reads `theme_paint.body_fg` |
| `crates/nanobuild/src/tui/app/paint_line.rs` | `dim_accent` and `cursor_pulse_bg` read `theme_paint` |
| `crates/nanobuild/src/tui/turn_status.rs` | Sweep trough reads `theme_paint.blend_bg` |
| `crates/nanobuild/src/tui/app/tests/composer.rs` | Terminal cursor background is `Color::Reset` |
| `docs/superpowers/specs/2026-09-23-todo-write-design.md` | One 修订 line: new themes extend `palette()` |
| `docs/superpowers/specs/2026-09-24-tui-queue-card-design.md` | One 修订 line: queue colors derive from `Palette` |
| `docs/superpowers/specs/2026-09-23-tui-settings-design.md` | One sentence on the existing 修订 line |

Do not edit painters that only name `FG`, `DIM`, `BRANCH`, and the other aliases (`card.rs`, `todo_list.rs`, `overlays/queue.rs`, `modal_window.rs`, `tool_renderers/edit.rs`, syntax highlighting). Do not change `TurnStatus::line`, which still passes `ThemePreference::Oscura`. The draw path already calls `line_for_theme(..., self.theme)` in `frame.rs`.

---

### Task 1: Palette, Oscura table, and derived card colors

**Files:**
- Modify: `crates/nanobuild/src/tui/theme.rs`
- Test: `crates/nanobuild/src/tui/theme.rs` `mod tests`

**Interfaces:**
- Consumes: `crate::config::ThemePreference`, existing `TodoPalette` and `QueuePalette` field layouts
- Produces:
  - `pub struct Palette { ... }` with the 32 fields listed in Step 3, `Copy`
  - `pub const OSCURA: Palette`
  - `pub const BACKGROUND: (u8, u8, u8) = OSCURA.background` and the same for every other current role constant, including `pub const BG_RESET: Option<(u8, u8, u8)> = Some(BACKGROUND)`
  - `pub fn palette(theme: crate::config::ThemePreference) -> Palette`
  - `impl Palette { pub const fn todo(self) -> TodoPalette; pub const fn queue(self) -> QueuePalette }`
  - `todo_palette` and `queue_palette` keep their signatures and delegate to `palette(theme).todo()` / `.queue()`

- [ ] **Step 1: Write the failing palette test**

Add this test inside `mod tests`. Import `palette` and `Palette` from `super`. Leave the two existing `current_themes_share_*` tests in place.

```rust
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
                dim: (0x6A, 0x6A, 0x6A),
                frame: (0x34, 0x30, 0x48),
                muted: (0x81, 0x86, 0x8F),
                tool_output: (0x8A, 0x8A, 0x8A),
                tool_path: (0xA7, 0xD7, 0xA0),
                diff_meta: (0xA5, 0xB4, 0xFC),
                diff_hunk: (0x67, 0xE8, 0xF9),
                diff_insert: (0x7E, 0xE7, 0x87),
                diff_delete: (0xF8, 0x51, 0x49),
                diff_insert_bg: (0x10, 0x2A, 0x18),
                diff_delete_bg: (0x2A, 0x12, 0x14),
                tool_number: (0x7D, 0xD3, 0xFC),
                branch: (0xC4, 0xB5, 0xFD),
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
                input_border: (0x3A, 0x3A, 0x3A),
                input_focus: (0x5B, 0x4D, 0x82),
                todo_in_progress: (0xA7, 0x8B, 0xFA),
            }
        );
        assert_eq!(oscura.background, BACKGROUND);
        assert_eq!(oscura.fg, FG);
        assert_eq!(oscura.dim, DIM);
        assert_eq!(oscura.branch, BRANCH);
        assert_eq!(oscura.input_focus, INPUT_FOCUS);
        assert_eq!(oscura.todo_in_progress, TODO_IN_PROGRESS);
        assert_eq!(oscura.writing, WRITING);
        assert_eq!(oscura.slash_sel, SLASH_SEL);
        assert_eq!(BG_RESET, Some(oscura.background));
        assert_eq!(todo_palette(ThemePreference::Oscura), oscura.todo());
        assert_eq!(queue_palette(ThemePreference::Oscura), oscura.queue());
        assert_eq!(todo_palette(ThemePreference::Terminal), oscura.todo());
        assert_eq!(queue_palette(ThemePreference::Terminal), oscura.queue());
    }
```

`ok` / `diff_insert`, `failed` / `diff_delete`, and `background` / `accent_blend_bg` are both filled with the current shared hex. The struct still has both fields. Do not collapse them into one field to satisfy the test.

- [ ] **Step 2: Run the new test and confirm it fails to compile**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- oscura_palette_matches_the_role_constants`

Expected: FAIL compiling, `palette` or `Palette` not found.

- [ ] **Step 3: Add `Palette` and point the constants and card palettes at it**

Put `TodoPalette` and `QueuePalette` (the structs only) above `Palette`. Replace `oscura_todo_palette`, `oscura_queue_palette`, and the two `match` bodies with the code below. Move each existing doc comment onto the matching field. Do not rewrite those comments. `BG_RESET` is not a `Palette` field.

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    pub background: (u8, u8, u8),
    pub user_bg: (u8, u8, u8),
    pub permission_bg: (u8, u8, u8),
    pub fg: (u8, u8, u8),
    pub dim: (u8, u8, u8),
    pub frame: (u8, u8, u8),
    pub muted: (u8, u8, u8),
    pub tool_output: (u8, u8, u8),
    pub tool_path: (u8, u8, u8),
    pub diff_meta: (u8, u8, u8),
    pub diff_hunk: (u8, u8, u8),
    pub diff_insert: (u8, u8, u8),
    pub diff_delete: (u8, u8, u8),
    pub diff_insert_bg: (u8, u8, u8),
    pub diff_delete_bg: (u8, u8, u8),
    pub tool_number: (u8, u8, u8),
    pub branch: (u8, u8, u8),
    pub ok: (u8, u8, u8),
    pub accent_success: (u8, u8, u8),
    pub accent_error: (u8, u8, u8),
    pub accent_blend_bg: (u8, u8, u8),
    pub running: (u8, u8, u8),
    pub writing: (u8, u8, u8),
    pub retrying: (u8, u8, u8),
    pub failed: (u8, u8, u8),
    pub slash_sel: (u8, u8, u8),
    pub select_bg: (u8, u8, u8),
    pub permission_hover: (u8, u8, u8),
    pub input_border: (u8, u8, u8),
    pub input_focus: (u8, u8, u8),
    pub todo_in_progress: (u8, u8, u8),
}

impl Palette {
    pub const fn todo(self) -> TodoPalette {
        TodoPalette {
            border: self.input_focus,
            header_accent: self.branch,
            header_title: self.branch,
            pending: self.fg,
            in_progress: self.todo_in_progress,
            dim: self.dim,
        }
    }

    pub const fn queue(self) -> QueuePalette {
        QueuePalette {
            border: self.input_focus,
            header_accent: self.branch,
            header_title: self.branch,
            prefix: self.dim,
            preview: self.fg,
            suffix: self.writing,
            hint: self.dim,
            selected_bg: self.slash_sel,
        }
    }
}

pub const OSCURA: Palette = Palette {
    background: (0x03, 0x03, 0x04),
    user_bg: (0x2A, 0x2F, 0x38),
    permission_bg: (0x1B, 0x1F, 0x27),
    fg: (0xE6, 0xE6, 0xE6),
    dim: (0x6A, 0x6A, 0x6A),
    frame: (0x34, 0x30, 0x48),
    muted: (0x81, 0x86, 0x8F),
    tool_output: (0x8A, 0x8A, 0x8A),
    tool_path: (0xA7, 0xD7, 0xA0),
    diff_meta: (0xA5, 0xB4, 0xFC),
    diff_hunk: (0x67, 0xE8, 0xF9),
    diff_insert: (0x7E, 0xE7, 0x87),
    diff_delete: (0xF8, 0x51, 0x49),
    diff_insert_bg: (0x10, 0x2A, 0x18),
    diff_delete_bg: (0x2A, 0x12, 0x14),
    tool_number: (0x7D, 0xD3, 0xFC),
    branch: (0xC4, 0xB5, 0xFD),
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
    input_border: (0x3A, 0x3A, 0x3A),
    input_focus: (0x5B, 0x4D, 0x82),
    todo_in_progress: (0xA7, 0x8B, 0xFA),
};

pub const BACKGROUND: (u8, u8, u8) = OSCURA.background;
pub const BG_RESET: Option<(u8, u8, u8)> = Some(BACKGROUND);
pub const USER_BG: (u8, u8, u8) = OSCURA.user_bg;
pub const PERMISSION_BG: (u8, u8, u8) = OSCURA.permission_bg;
pub const FG: (u8, u8, u8) = OSCURA.fg;
pub const DIM: (u8, u8, u8) = OSCURA.dim;
pub const FRAME: (u8, u8, u8) = OSCURA.frame;
pub const MUTED: (u8, u8, u8) = OSCURA.muted;
pub const TOOL_OUTPUT: (u8, u8, u8) = OSCURA.tool_output;
pub const TOOL_PATH: (u8, u8, u8) = OSCURA.tool_path;
pub const DIFF_META: (u8, u8, u8) = OSCURA.diff_meta;
pub const DIFF_HUNK: (u8, u8, u8) = OSCURA.diff_hunk;
pub const DIFF_INSERT: (u8, u8, u8) = OSCURA.diff_insert;
pub const DIFF_DELETE: (u8, u8, u8) = OSCURA.diff_delete;
pub const DIFF_INSERT_BG: (u8, u8, u8) = OSCURA.diff_insert_bg;
pub const DIFF_DELETE_BG: (u8, u8, u8) = OSCURA.diff_delete_bg;
pub const TOOL_NUMBER: (u8, u8, u8) = OSCURA.tool_number;
pub const BRANCH: (u8, u8, u8) = OSCURA.branch;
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
pub const INPUT_BORDER: (u8, u8, u8) = OSCURA.input_border;
pub const INPUT_FOCUS: (u8, u8, u8) = OSCURA.input_focus;
pub const TODO_IN_PROGRESS: (u8, u8, u8) = OSCURA.todo_in_progress;

pub fn palette(theme: crate::config::ThemePreference) -> Palette {
    match theme {
        crate::config::ThemePreference::Oscura | crate::config::ThemePreference::Terminal => OSCURA,
    }
}

pub fn todo_palette(theme: crate::config::ThemePreference) -> TodoPalette {
    palette(theme).todo()
}

pub fn queue_palette(theme: crate::config::ThemePreference) -> QueuePalette {
    palette(theme).queue()
}
```

Keep a short comment on `todo_palette` and `queue_palette`: both themes use `palette(theme)`, and `terminal` does not recolor these cards. Delete the old "a new theme adds a match arm" wording from those comments. Task 3 records the new extension point in the specs.

- [ ] **Step 4: Run the theme tests**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- theme::tests`

Expected: PASS. The filter is the shared prefix of `oscura_palette_matches_the_role_constants`, `current_themes_share_the_oscura_queue_palette`, and `current_themes_share_the_oscura_todo_palette`.

- [ ] **Step 5: Format and commit**

Format `crates/nanobuild/src/tui/theme.rs` only.

```bash
git add crates/nanobuild/src/tui/theme.rs
git commit -m "refactor(tui): gather oscura colors onto Palette"
```

---

### Task 2: Terminal exceptions go through ThemePaint

**Files:**
- Modify: `crates/nanobuild/src/tui/theme.rs`
- Modify: `crates/nanobuild/src/tui/app.rs` (import list around the `todo_palette` import)
- Modify: `crates/nanobuild/src/tui/app/frame.rs` (clear style, about line 284)
- Modify: `crates/nanobuild/src/tui/app/style.rs` (`body_text_fg`)
- Modify: `crates/nanobuild/src/tui/app/paint_line.rs` (`dim_accent`, `cursor_pulse_bg`)
- Modify: `crates/nanobuild/src/tui/turn_status.rs` (`sweep_spans` trough)
- Test: `theme.rs` `mod tests`; `crates/nanobuild/src/tui/app/tests/composer.rs` (`cursor_pulse_bg` and `dim_accent` are already in scope there through `use super::*`)

**Interfaces:**
- Consumes: `palette`, `OSCURA` from Task 1
- Produces:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThemePaint {
    pub palette: Palette,
    /// `None` means `Color::Reset`.
    pub screen_bg: Option<(u8, u8, u8)>,
    /// `None` means `Color::Reset` for assistant and plain body text, and for the frame-clear foreground.
    pub body_fg: Option<(u8, u8, u8)>,
    /// Status-sweep trough and dimmed accent diamonds blend toward this color.
    pub blend_bg: (u8, u8, u8),
    /// When false, the streaming cursor cell background is `Color::Reset`.
    pub cursor_blends: bool,
}

pub fn theme_paint(theme: crate::config::ThemePreference) -> ThemePaint
```

- [ ] **Step 1: Write the failing `theme_paint` test**

Add this next to `oscura_palette_matches_the_role_constants`. Import `theme_paint`.

```rust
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
```

The last assert is the reason sweep may read `blend_bg`. Oscura sweep historically blends toward `BACKGROUND`, and dimmed diamonds blend toward `ACCENT_BLEND_BG`. Those two fields are the same hex today. `blend_bg` is that shared target. Cursor blending, when enabled, still starts from `palette.background`, not from `blend_bg`.

- [ ] **Step 2: Run the test and confirm it fails to compile**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- theme_paint_shares_the_oscura_palette`

Expected: FAIL compiling, `theme_paint` not found.

- [ ] **Step 3: Implement `ThemePaint`**

Add the struct and function to `theme.rs` next to `palette`.

```rust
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
```

- [ ] **Step 4: Run the `theme_paint` test**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- theme_paint_shares_the_oscura_palette`

Expected: PASS.

- [ ] **Step 5: Wire the four existing theme branches**

In `crates/nanobuild/src/tui/app.rs`, add `theme_paint` to the `use super::{queue_palette, todo_palette};` import.

In `frame.rs`, replace the `clear_style` match with:

```rust
                let paint = theme_paint(theme);
                let clear_bg = match paint.screen_bg {
                    Some(color) => rgb(color),
                    None => Color::Reset,
                };
                let clear_fg = match paint.body_fg {
                    Some(color) => rgb(color),
                    None => Color::Reset,
                };
                let clear_style = Style::default().bg(clear_bg).fg(clear_fg);
```

In `style.rs`, replace the body of `body_text_fg`:

```rust
pub(super) fn body_text_fg(theme: ThemePreference) -> Color {
    match theme_paint(theme).body_fg {
        Some(color) => rgb(color),
        None => Color::Reset,
    }
}
```

Leave the `LineStyle::User` arm on `rgb(FG)` and `rgb(USER_BG)`. Leave `reset_bg()` on `BG_RESET`.

In `paint_line.rs`, replace the base match in `dim_accent`:

```rust
pub(super) fn dim_accent(theme: ThemePreference, accent: (u8, u8, u8)) -> Color {
    let base = theme_paint(theme).blend_bg;
    Color::Rgb(
        dim_channel(base.0, accent.0),
        dim_channel(base.1, accent.1),
        dim_channel(base.2, accent.2),
    )
}
```

Replace the start of `cursor_pulse_bg`. Keep the 15% trough and 55% peak math. The blend source is `paint.palette.background` and the accent is `paint.palette.running`.

```rust
pub(super) fn cursor_pulse_bg(theme: ThemePreference, status_tick: u64) -> Color {
    let paint = theme_paint(theme);
    if !paint.cursor_blends {
        return Color::Reset;
    }
    let from = paint.palette.background;
    let accent = paint.palette.running;
    let num = cursor_pulse_intensity(status_tick);
    let trough = (
        blend_channel(from.0, accent.0, 15, 100),
        blend_channel(from.1, accent.1, 15, 100),
        blend_channel(from.2, accent.2, 15, 100),
    );
    let peak = (
        blend_channel(from.0, accent.0, 55, 100),
        blend_channel(from.1, accent.1, 55, 100),
        blend_channel(from.2, accent.2, 55, 100),
    );
    Color::Rgb(
        blend_channel(trough.0, peak.0, num, 256),
        blend_channel(trough.1, peak.1, num, 256),
        blend_channel(trough.2, peak.2, num, 256),
    )
}
```

Do not edit the `StreamingTail` block above `cursor_pulse_bg`. It keeps using the `BACKGROUND`, `RUNNING`, and `FG` constants.

In `turn_status.rs`, import `theme_paint` beside `BACKGROUND`. In `sweep_spans`, replace the `trough_rgb` match with:

```rust
    let trough_rgb = theme_paint(theme).blend_bg;
```

Leave `TurnStatus::line` passing `ThemePreference::Oscura`.

- [ ] **Step 6: Lock the terminal cursor and the dimmed diamond**

In `crates/nanobuild/src/tui/app/tests/composer.rs`, add:

```rust
#[test]
fn streaming_cursor_terminal_background_resets() {
    assert_eq!(
        cursor_pulse_bg(ThemePreference::Terminal, 0),
        Color::Reset
    );
    assert_eq!(
        cursor_pulse_bg(ThemePreference::Terminal, 8),
        Color::Reset
    );
}
```

In the same file, `app/tests/composer.rs`, add this test. `dim_accent` and `ACCENT_SUCCESS` are already in scope the same way `cursor_pulse_bg` is. Do not make `dim_accent` public.

```rust
#[test]
fn terminal_dim_accent_blends_toward_black() {
    let accent = ACCENT_SUCCESS;
    let oscura = dim_accent(ThemePreference::Oscura, accent);
    let terminal = dim_accent(ThemePreference::Terminal, accent);
    let Color::Rgb(tr, tg, tb) = terminal else {
        panic!("terminal dim accent must be rgb: {terminal:?}");
    };
    let Color::Rgb(or, og, ob) = oscura else {
        panic!("oscura dim accent must be rgb: {oscura:?}");
    };
    assert!(tr <= or && tg <= og && tb <= ob);
    assert_ne!(terminal, oscura);
}
```

- [ ] **Step 7: Run the cursor tests**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- streaming_cursor`

Expected: PASS. The filter covers `streaming_cursor_pulse_peaks_at_half_period`, `streaming_cursor_paints_while_responding`, and `streaming_cursor_terminal_background_resets`.

- [ ] **Step 8: Run the dimmed-diamond test**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- terminal_dim_accent_blends_toward_black`

Expected: PASS.

- [ ] **Step 9: Run the existing terminal-theme integration test**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- settings_terminal_theme_resets_bg_and_body_fg`

Expected: PASS. Terminal blank cells are `Color::Reset`, assistant text is `Color::Reset`, user text stays `FG`, the permission word stays `FAILED`, and switching back to Oscura restores `BACKGROUND` and `FG`.

- [ ] **Step 10: Run the sweep tests**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- sweep_spans`

Expected: PASS. The filter is the shared prefix of the existing `sweep_spans_*` tests.

- [ ] **Step 11: Format and commit**

Format only the files this task edited.

```bash
git add \
  crates/nanobuild/src/tui/theme.rs \
  crates/nanobuild/src/tui/app.rs \
  crates/nanobuild/src/tui/app/frame.rs \
  crates/nanobuild/src/tui/app/style.rs \
  crates/nanobuild/src/tui/app/paint_line.rs \
  crates/nanobuild/src/tui/turn_status.rs \
  crates/nanobuild/src/tui/app/tests/composer.rs
```

```bash
git commit -m "refactor(tui): resolve terminal paint from ThemePaint"
```

---

### Task 3: Point the specs at the new extension point

**Files:**
- Modify: `docs/superpowers/specs/2026-09-23-todo-write-design.md`
- Modify: `docs/superpowers/specs/2026-09-24-tui-queue-card-design.md`
- Modify: `docs/superpowers/specs/2026-09-23-tui-settings-design.md`

**Interfaces:**
- Consumes: `palette`, `Palette::todo`, `Palette::queue`, `theme_paint` from Tasks 1 and 2
- Produces: a 修订 sentence in each spec. Do not rewrite the color tables or the old "add a match arm" paragraphs. The 修订 is the correction.

- [ ] **Step 1: Add the three revision lines**

In `2026-09-23-todo-write-design.md`, after the 姊妹 spec paragraph and before `## 1`, add:

```markdown
修订：新主题加一个 `Palette` 常量，并在 `palette()` 里加一支。清单颜色由 `Palette::todo()` 从基础色派生。绘制仍调用 `todo_palette(theme)`。见 `2026-09-26-tui-theme-palette.md`。
```

In `2026-09-24-tui-queue-card-design.md`, after the 姊妹 spec paragraph and before the 本文覆盖 paragraph, add:

```markdown
修订：新主题加一个 `Palette` 常量，并在 `palette()` 里加一支。队列颜色由 `Palette::queue()` 从基础色派生。绘制仍调用 `queue_palette(theme)`。见 `2026-09-26-tui-theme-palette.md`。
```

In `2026-09-23-tui-settings-design.md`, append this sentence to the existing 修订 line (the line that starts `修订：非字符串`):

```markdown
色板收到 `Palette`。`terminal` 仍只改清屏底、助手正文、扫光和菱形的混合底，以及流式光标底，不另备一套色值。见 `2026-09-26-tui-theme-palette.md`。
```

- [ ] **Step 2: Commit the spec pointers only**

```bash
git add \
  docs/superpowers/specs/2026-09-23-todo-write-design.md \
  docs/superpowers/specs/2026-09-24-tui-queue-card-design.md \
  docs/superpowers/specs/2026-09-23-tui-settings-design.md
git commit -m "docs: point theme specs at Palette"
```

Do not stage the plan file in this commit unless it is still untracked and the user asked to commit plans. This task's commit is the three spec paths.

---

## Self-review

- One color table: Task 1 `OSCURA` plus aliases. Card palettes derive in `Palette::todo` / `queue`. Painters of those cards stay on `todo_palette` / `queue_palette`.
- `terminal` stays a policy: Task 2 `ThemePaint`. Screen bg, body fg, blend target, cursor flag. User bar and `StreamingTail` are named exceptions and are left on the constants.
- Shared hex values stay separate fields, locked by the `Palette` literal in the Task 1 test.
- Adding a later theme is one `Palette` constant and one arm in `palette()`, plus a `theme_paint` arm if that theme is not "Oscura colors with terminal resets". Task 3 tells the three specs. No painter migration is required until a role actually differs.
- Out of scope on purpose: replacing `rgb(FG)` call sites, a third `ThemePreference`, syntax colors, `TurnStatus::line`'s hardcoded Oscura.
