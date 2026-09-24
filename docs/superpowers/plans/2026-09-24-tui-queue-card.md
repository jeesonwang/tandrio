# Queue Card Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Paint the follow-up queue as a rounded card above the composer, with every card color coming from `queue_palette(theme)`.

**Architecture:** `QueuePalette` lives next to `TodoPalette` in `tui/theme.rs`. `overlays/queue.rs` owns the pure card renderer, the 5-row window, and the scroll math. `OverlayHost` stores `queue_scroll` and `queue_visible`. `TuiView` passes the active theme into the renderer, eats the wheel over the card, and reveals the selected row only on the events the spec names. The stacked layout, footer, and queue keys stay where they are.

**Tech Stack:** Rust, ratatui `Style` / `Line` / `Span`, existing `ThemePreference`, `plain_selection_row_with_detail`. No new crates.

**Spec:** [2026-09-24-tui-queue-card-design.md](../specs/2026-09-24-tui-queue-card-design.md). Read it before coding. Its §§3–6 are the behavior source of truth.

## Global Constraints

- Chrome copy is English: title word `Queue`, progress `{n} queued` (including `1 queued`), hint `↑ to review`, mark `≡`. Do not draw `Queued follow-up inputs` or `•`.
- Card border is `INPUT_FOCUS` `#5B4D82`. `≡`, `Queue`, and `{n} queued` are bold `BRANCH` `#C4B5FD`. `Queue` uses `header_title`; the mark and the progress use `header_accent`.
- Row prefix is `  ↳ ` in `DIM` `#6A6A6A`, roman. Preview is italic `FG` `#E6E6E6`. Suffixes stay `steer` / `steering` / `editing`, roman `WRITING` `#E3B341`. No `skill` suffix. Focused selection background is `SLASH_SEL` `#3A2F55` on the inner cells only.
- `oscura` and `terminal` both return `oscura_queue_palette()`. Do not add a third theme or a new settings row.
- `render_list` takes a `QueuePalette`. It must not name `DIM`, `FG`, `WRITING`, or `SLASH_SEL`.
- Window is `QUEUE_WINDOW = 5`. `MAX_BODY_ROWS` stays 8. Do not change slash or mention cards.
- Desired height is 0 when empty, otherwise `2 + min(n, 5)`, for both focused and unfocused.
- Do not insert a blank row between the todo card, the queue card, and the composer. Do not change the shrink order in `allocate_stacked_screen`.
- Do not change enqueue, steer, Send now, in-place edit, reorder, delete, Ctrl+C, FIFO, lease, focus model, footer copy, or `plain_selection_row_with_detail`.
- Footer `queued N` stays on the footer paint path. It is not a `QueuePalette` field.
- Yield does not change `queue_scroll`. `hide_queue` sets it to 0.
- One cargo invocation per step, one filter. `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target`. `--offline`. Never `cargo test --workspace`. Never `cargo test --bin nanobuild`.
- If cargo reports a stale rlib, touch a file you are already editing and rerun the same command. Do not commit a whitespace-only touch.
- Stage explicit paths. Commit `<type>: <description>`. No co-author trailer.
- rustc 1.85: name lifetimes on returned spans.

## File map

| File | Responsibility |
| --- | --- |
| `crates/nanobuild/src/tui/theme.rs` | `QueuePalette`, `queue_palette`, `oscura_queue_palette` |
| `crates/nanobuild/src/tui/overlays/queue.rs` | Card renderer, `list_height`, scroll helpers, `QUEUE_WINDOW` |
| `crates/nanobuild/src/tui/overlays/mod.rs` | `queue_scroll`, `queue_visible`, reset on `hide_queue`, page step, reveal before Down unfocuses |
| `crates/nanobuild/src/tui/app.rs` | Pass the palette, drop the queue scrollbar, wheel, click-through on the border, reveal after navigation and `set_queue` |

Do not edit `tui/card.rs`, `tui/todo_list.rs`, or the footer renderer.

---

### Task 1: Theme palette

**Files:**
- Modify: `crates/nanobuild/src/tui/theme.rs` (after `TodoPalette` / `todo_palette`)
- Test: `crates/nanobuild/src/tui/theme.rs` `mod tests`

**Interfaces:**
- Consumes: `INPUT_FOCUS`, `BRANCH`, `DIM`, `FG`, `WRITING`, `SLASH_SEL`, `ThemePreference`
- Produces: `QueuePalette` and `queue_palette(theme: ThemePreference) -> QueuePalette`. Both `Oscura` and `Terminal` return the same value.

- [ ] **Step 1: Write the failing test**

Add this next to `current_themes_share_the_oscura_todo_palette`. Import `queue_palette` and `QueuePalette`.

```rust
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
```

- [ ] **Step 2: Run the test to verify it fails**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- current_themes_share_the_oscura_queue_palette`

Expected: FAIL compiling, `queue_palette` not found.

- [ ] **Step 3: Add the palette**

```rust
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
```

Re-export follows the existing `pub use theme::*` in `tui/mod.rs`. Do not add a second export list if that glob already covers the new type.

- [ ] **Step 4: Run the test to verify it passes**

Run the same command as Step 2.

Expected: PASS, 1 test.

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/theme.rs
git commit -m "feat(tui): add the queue card palette"
```

---

### Task 2: Paint the card

**Files:**
- Modify: `crates/nanobuild/src/tui/overlays/queue.rs`
- Modify: `crates/nanobuild/src/tui/app.rs` (the `queue_painted` draw block around the `render_list` call, and the four `buffer_has("Queued follow-up inputs")` tests)
- Test: `crates/nanobuild/src/tui/overlays/queue.rs` `mod tests`

**Interfaces:**
- Consumes: `QueuePalette`, `queue_palette`, `plain_selection_row_with_detail`, `row_detail`
- Produces:
  - `pub(crate) const QUEUE_WINDOW: usize = 5`
  - `pub(crate) const LIST_TITLE: &str = "Queue"`
  - `pub(crate) const LIST_HINT: &str = "↑ to review"`
  - `pub(crate) fn list_height(queued_len: usize, focused: bool) -> u16` — `focused` is ignored
  - `pub(crate) fn render_list(queued: &[QueuedPromptView], width: usize, focused: bool, selected: usize, scroll: usize, editing_id: Option<&str>, palette: QueuePalette) -> Vec<Line<'static>>`
  - The old `item_rows` argument is gone. The renderer always plans `min(len, QUEUE_WINDOW)` items starting at `scroll`.

- [ ] **Step 1: Write the failing renderer tests**

Replace `list_height_counts_header_items_and_unfocused_hint` with:

```rust
#[test]
fn list_height_is_chrome_plus_at_most_five() {
    assert_eq!(list_height(0, false), 0);
    assert_eq!(list_height(1, false), 3);
    assert_eq!(list_height(1, true), 3);
    assert_eq!(list_height(5, false), 7);
    assert_eq!(list_height(9, false), 7);
    assert_eq!(list_height(9, true), 7);
}
```

Change every `render_list(...)` call in this module to the new argument list: drop the literal `8`, and pass `queue_palette(ThemePreference::Oscura)` last. Update the assertions that still look for the old header:

- `render_list_unfocused_has_header_arrow_hint_no_selection_bg`: `line_text(&lines[0])` contains `≡ Queue 2 queued`. The last line contains `↑ to review`. Neither line contains `Queued follow-up inputs` or `•`. Item rows stay at index 1 and 2. The beta row still has no `SLASH_SEL` background.
- `render_list_focused_drops_hint_and_paints_selected_bg`: no line contains `↑ to review`. On the selected item row, an inner span has `bg == Some(rgb(palette.selected_bg))`. The first span (`│`) and the last span (`│`) do not.
- `render_list_preview_uses_fg_italic`: find the span that contains `↑` instead of assuming `lines.last().spans[0]` is the whole hint. That span's fg is `palette.hint`, and it is not italic. Prefix fg is `palette.prefix`. Preview fg is `palette.preview`.
- Keep the steer / steering / editing / skill tests on item index 1. Their color checks use `palette.preview`, `palette.suffix`, and `palette.prefix`. Selected rows still keep italic preview and roman suffix while adding `selected_bg`.

Add:

```rust
#[test]
fn render_list_uses_a_custom_palette() {
    let palette = QueuePalette {
        border: (1, 0, 0),
        header_accent: (2, 0, 0),
        header_title: (3, 0, 0),
        prefix: (4, 0, 0),
        preview: (5, 0, 0),
        suffix: (6, 0, 0),
        hint: (7, 0, 0),
        selected_bg: (8, 0, 0),
    };
    let mut steer = item("s", "alpha");
    steer.inject = true;
    let lines = render_list(&[steer], 40, true, 0, 0, None, palette);
    let top = &lines[0];
    assert_span_fg(top, "╭", palette.border);
    assert_span_fg(top, "≡", palette.header_accent);
    assert_span_fg(top, "Queue", palette.header_title);
    assert_span_fg(top, "1 queued", palette.header_accent);
    let row = &lines[1];
    assert_span_fg(row, "↳", palette.prefix);
    assert_span_fg(row, "alpha", palette.preview);
    assert_span_fg(row, "steer", palette.suffix);
    assert_span_bg(row, "alpha", palette.selected_bg);
    assert_span_fg(&lines[2], "╰", palette.border);
}

#[test]
fn render_list_window_is_five() {
    let queued: Vec<_> = (0..7).map(|i| item(&format!("{i}"), &format!("item {i}"))).collect();
    let palette = queue_palette(ThemePreference::Oscura);
    let head = render_list(&queued, 40, false, 0, 0, None, palette);
    let head_text = lines_text(&head);
    assert!(head_text.contains("item 0") && head_text.contains("item 4"));
    assert!(!head_text.contains("item 5"));
    let next = render_list(&queued, 40, false, 0, 1, None, palette);
    let next_text = lines_text(&next);
    assert!(!next_text.contains("item 0"));
    assert!(next_text.contains("item 5"));
    assert!(!next_text.contains("item 6"));
}

#[test]
fn render_list_narrow_title_keeps_corners() {
    let palette = queue_palette(ThemePreference::Oscura);
    let lines = render_list(&[item("a", "alpha")], 8, false, 0, 0, None, palette);
    let top = line_text(&lines[0]);
    assert_eq!(UnicodeWidthStr::width(top.as_str()), 8);
    assert!(top.starts_with('╭') && top.ends_with('╮'));
    assert!(!top.contains("Queue"));
    assert!(!line_text(lines.last().unwrap()).contains('↑'));
}

#[test]
fn render_list_tiny_widths_have_no_selection() {
    let palette = queue_palette(ThemePreference::Oscura);
    let queued = [item("a", "alpha")];
    let empty = render_list(&queued, 0, true, 0, 0, None, palette);
    assert_eq!(line_text(&empty[1]), "");
    let one = render_list(&queued, 1, true, 0, 0, None, palette);
    assert_eq!(line_text(&one[1]), "│");
    let two = render_list(&queued, 2, true, 0, 0, None, palette);
    assert_eq!(line_text(&two[1]), "││");
    for lines in [&one, &two] {
        assert!(lines.iter().all(|line| line
            .spans
            .iter()
            .all(|span| span.style.bg != Some(rgb(palette.selected_bg)))));
        assert!(lines.iter().all(|line| {
            UnicodeWidthStr::width(line_text(line).as_str()) <= 2
        }));
    }
}
```

`assert_span_fg` finds the span whose content contains the needle and compares `style.fg` to `Color::Rgb`. `assert_span_bg` does the same for `style.bg`. `lines_text` joins `line_text` with newlines. `rgb` already exists in the test module.

- [ ] **Step 2: Run the tests to verify they fail**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- render_list`

Expected: FAIL compiling, because `render_list` still takes `item_rows` and no palette.

- [ ] **Step 3: Implement the renderer**

`list_height`:

```rust
pub(crate) fn list_height(queued_len: usize, _focused: bool) -> u16 {
    if queued_len == 0 {
        return 0;
    }
    2 + queued_len.min(QUEUE_WINDOW) as u16
}
```

`render_list` plans this line list, then returns it. Callers truncate to the allocated height.

1. Empty `queued` or the function is asked for a card with no items: return `Vec::new()`. A non-empty list always returns top, items, bottom, even when `width` is 0.
2. Clamp `scroll` with `scroll.min(queued.len().saturating_sub(QUEUE_WINDOW))`. Take `queued[scroll..].iter().take(QUEUE_WINDOW)`.
3. Width 0: top and bottom are empty lines. Each item line is empty. No selection background.
4. Width 1: top is `╭`, each item is `│`, bottom is `╰`, all fg `palette.border`. No selection background.
5. Width 2: top is `╭╮`, each item is `││`, bottom is `╰╯`, all fg `palette.border`. No inner text and no selection background.
6. Width >= 3: top border reserves one `─` when the inner width (`width - 2`) allows it, then fits the title into the remaining columns. Title spans are bold and have no background:
   - `" {≡} "` in `header_accent`
   - `Queue` plus a trailing space in `header_title`, shortened from 5 letters down to 0. At 0, omit the word and its trailing space.
   - `format!("{n} queued")` plus a trailing space in `header_accent`. `{n}` is `queued.len()`, not the visible count.
   - If the word is already gone and the rest still does not fit, clip `format!("≡ {n} queued")` to the budget and end the clipped text with `…`, using `header_accent`.
   - Fill the leftover inner columns with `─`, then `╮`. Corners and dashes use `border`.
7. Each item, for width >= 3: flatten `\n` and `\t` in `preview` to spaces. Prefix is `"  ↳ "` in `prefix`, roman. Give the remaining inner columns to `plain_selection_row_with_detail(preview, detail, inner, !detail.is_empty())`. Recolor span 0 to `preview` plus `ITALIC`. Recolor every later span to `suffix` without italic. If the prefix itself is wider than the inner width, clip the prefix and do not call the helper. When `focused` is true and this row's index equals `selected`, set `bg` to `selected_bg` on the inner spans only, including the space padding. Wrap the inner line in `│` spans colored `border` with no background. Pad with spaces so the display width is `width`.
8. Bottom border uses the same corner rule. When `focused` is false and `" ↑ to review "` fits in the same label budget the title uses, embed that sentence in `hint`, roman, not bold. Dashes and corners stay `border`. If the whole sentence does not fit, draw a plain bottom rule. Do not ellipsize the hint. Focused bottom is always a plain rule.
9. Every returned line has display width `<= width`.

Copy the column clip helper locally. Do not make `todo_list.rs` public and do not change `plain_selection_row_with_detail`.

In `TuiView::draw_at`, delete `hint_rows`, `item_cap`, the selection-following `scroll` calculation, `show_bar`, `queue_scrollbar`, and `paint_overlay_scrollbar` for the queue. Call:

```rust
let palette = queue_palette(self.theme);
let scroll = self.overlays.queue_scroll;
queue_list_lines = queue_overlay::render_list(
    &self.queued,
    screen.queue_list.width as usize,
    overlay.focused,
    selected,
    scroll,
    self.editing_queue.as_ref().map(|s| s.prompt_id.as_str()),
    palette,
);
let height = screen.queue_list.height as usize;
if queue_list_lines.len() > height {
    queue_list_lines.truncate(height);
}
```

Add `pub(crate) queue_scroll: usize` on `OverlayHost` and set it to 0 in `OverlayHost::default`. Leave it at 0. Do not reset or reveal it in this task. Task 3 adds `queue_visible` beside it. Item hit rects are the painted lines whose text starts with `│`. The top border and any `╰` line are not hits. `y = queue_list.y + item_ordinal`, where `item_ordinal` counts only those `│` lines. The hit index is `queue_scroll + item_ordinal`.

Update these app tests. The new title contains the substring `" Queue "`, so the old negative assertion fails on purpose:

| Test | New assertion |
| --- | --- |
| `set_queue_auto_shows_unfocused` | buffer contains `≡ Queue 2 queued`, `↳`, and `↑ to review`. Delete `!buffer_has(" Queue ")`. |
| `empty_input_up_opens_queue_pane_when_queued` | buffer contains `≡ Queue 2 queued` and `↳`. It still does not contain `↑ to review`. Delete `!buffer_has(" Queue ")`. |
| `focused_esc_unfocuses_and_keeps_list` | buffer contains `≡ Queue 2 queued` |
| `ctrl_c_keeps_queue_list_unfocused` | buffer contains `≡ Queue 2 queued` |

- [ ] **Step 4: Run the tests to verify they pass**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- queue`

Expected: PASS. This filter covers `render_list`, `list_height`, and the app queue tests renamed above.

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/overlays/queue.rs crates/nanobuild/src/tui/overlays/mod.rs crates/nanobuild/src/tui/app.rs
git commit -m "feat(tui): paint the follow-up queue as a card"
```

`mod.rs` is included only if this task adds `queue_scroll`. Do not stage unrelated dirty files.

---

### Task 3: Scroll, wheel, page step, and clicks

**Files:**
- Modify: `crates/nanobuild/src/tui/overlays/queue.rs` (pure scroll helpers)
- Modify: `crates/nanobuild/src/tui/overlays/mod.rs` (`queue_visible`, `hide_queue`, Down-at-end, page step)
- Modify: `crates/nanobuild/src/tui/app.rs` (draw clamp/reveal, mouse, key dispatch, `set_queue`)
- Test: `queue.rs` unit tests and `app.rs` tests named `queue_card_`

**Interfaces:**
- Consumes: `QUEUE_WINDOW`, `queue_scroll`, `render_list`, `scroll_todos_at`, `handle_wheel`, `handle_click`
- Produces:
  - `pub(crate) fn visible_item_count(planned: usize, height: u16) -> usize`
  - `pub(crate) fn clamp_queue_scroll(len: usize, visible: usize, scroll: usize) -> usize`
  - `pub(crate) fn reveal_queue_scroll(scroll: usize, selected: usize, visible: usize) -> usize`
  - `OverlayHost::queue_page_step(&self) -> i32`
  - `OverlayHost::reveal_queue(&mut self)`

- [ ] **Step 1: Write the failing tests**

Pure helpers in `queue.rs`:

```rust
#[test]
fn queue_card_visible_item_count_drops_the_bottom_before_items() {
    assert_eq!(visible_item_count(5, 0), 0);
    assert_eq!(visible_item_count(5, 1), 0);
    assert_eq!(visible_item_count(5, 2), 1);
    assert_eq!(visible_item_count(5, 6), 5);
    assert_eq!(visible_item_count(5, 7), 5);
    assert_eq!(visible_item_count(1, 3), 1);
}

#[test]
fn queue_card_clamp_and_reveal_follow_the_spec() {
    assert_eq!(clamp_queue_scroll(9, 0, 4), 0);
    assert_eq!(clamp_queue_scroll(9, 5, 8), 4);
    assert_eq!(reveal_queue_scroll(4, 2, 0), 4);
    assert_eq!(reveal_queue_scroll(4, 2, 5), 2);
    assert_eq!(reveal_queue_scroll(0, 8, 5), 4);
    assert_eq!(reveal_queue_scroll(2, 3, 5), 2);
}
```

`reveal_queue_scroll(4, 2, 0)` stays 4 because a zero visible count does not pull. `reveal_queue_scroll(0, 8, 5)` becomes 4, which puts index 8 on the last row of a 5-row window.

App tests, each using `TuiView::headless_for_test`:

- `queue_card_wheel_scrolls_without_changing_selection`: seed 7 items, draw at 80×24, put the pointer on the first item row (`queue_list_area.y + 1`), send `ScrollDown`. `queue_scroll` becomes 1, `selected` is unchanged, transcript `scroll` is unchanged. A second wheel at the max scroll leaves `queue_scroll` unchanged and still does not change transcript `scroll`.
- `queue_card_modal_wheel_does_not_scroll_the_queue`: open Help, wheel over the queue rect, `queue_scroll` stays 0.
- `queue_card_outside_wheel_moves_selection_into_view`: 7 items, focused. After the first draw, set `queue_scroll = 0` and `selected = 4` (last row of the first 5-row window). `ScrollDown` on a row above `queue_list_area` moves `selected` to 5 and reveals it (`queue_scroll == 1`). Then `ScrollUp` on the first item row sets `queue_scroll` to 0 and leaves `selected` at 5. The following draw does not pull that row back.
- `queue_card_page_down_uses_the_visible_window`: 10 items, focused. After the first draw, set `queue_scroll = 0` and `selected = 4`. At 80×24, `queue_page_step` is 5. `PageDown` selects index 9 and sets `queue_scroll` to 5, so items 5 through 8 stay inside the window. This is not an 8-row jump. Then use `headless_for_test(80, 9)`, 10 items, focused, `queue_scroll = 0`, `selected = 0`. Idle chrome at that height leaves `queue_list_area.height == 3`, so the visible count is 2. Assert that height before `PageDown`. `PageDown` adds 2, not `MAX_BODY_ROWS`.
- `queue_card_down_reveals_without_unfocus_until_the_end`: 7 items, focused, `queue_scroll = 1`, `selected = 0` (the selected row is above the window). `Down` selects 1, leaves the list focused, and puts that row in the window. Separately, `queue_scroll = 0` and `selected = 6` (the last row is below the window). `Down` reveals index 6, then `focused == false`. The drawn row has no `selected_bg`.
- `queue_card_first_paint_and_resize_reveal_the_tail`: 9 items, first `draw` shows `item` text of the last row and hides the first row. Shrink the view until `queue_list_area.height == 0` and draw again (`queue_scroll == 0`). Grow back to 80×24 and draw. The last row is visible again.
- `queue_card_border_click_does_not_select`: click `queue_list_area.y` (the top border). `selected` and `focused` stay as they were, and `text_selection` stays `None`. Click the first item row. That index becomes `selected` and the list is focused.

`ScrollDown` is `MouseEventKind::ScrollDown` through the existing mouse entry the todo wheel test uses. Match that call shape. Seed helpers can clone `queued_view` in a loop. Focus with `OverlayCommand::Open(OverlayOpen::Queue)` after the rows exist, then set `selected` to the index the test needs.

- [ ] **Step 2: Run the tests to verify they fail**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- queue_card_`

Expected: FAIL compiling, helpers and tests missing.

- [ ] **Step 3: Implement scroll behavior**

```rust
pub(crate) fn visible_item_count(planned: usize, height: u16) -> usize {
    if planned == 0 || height == 0 {
        return 0;
    }
    if height as usize >= planned + 2 {
        planned
    } else {
        planned.min(height as usize - 1)
    }
}

pub(crate) fn clamp_queue_scroll(len: usize, visible: usize, scroll: usize) -> usize {
    if visible == 0 {
        0
    } else {
        scroll.min(len.saturating_sub(visible))
    }
}

pub(crate) fn reveal_queue_scroll(scroll: usize, selected: usize, visible: usize) -> usize {
    if visible == 0 {
        return scroll;
    }
    if selected < scroll {
        selected
    } else if selected >= scroll + visible {
        selected + 1 - visible
    } else {
        scroll
    }
}
```

On `OverlayHost`:

- `queue_visible: usize`, default 0.
- `hide_queue` sets `queue_scroll = 0` and `queue_visible = 0`.
- `yield_queue` and `restore_yielded_queue` do not write either field.
- `queue_page_step`: if `queue_visible == 0 { 1 } else { queue_visible.min(QUEUE_WINDOW) as i32 }`.
- `reveal_queue`: if `queue_visible == 0` or there is no pane, return. Otherwise `queue_scroll = reveal_queue_scroll(queue_scroll, pane.selected, queue_visible)`.
- In the existing Down-at-last-item arm, call `reveal_queue` before `pane.focused = false`.

In `TuiView::dispatch_key`, when `queue_was_focused`, pass `self.overlays.queue_page_step()` as `OverlayCtx.page_step` instead of `overlay_page_step()`. Other overlays keep `overlay_page_step()`. After `handle_key` returns, if the queue was focused and the key is Up, Down, PageUp, PageDown, `j`, `J`, `k`, or `K`, call `reveal_queue`. That second call is what puts a row back after a wheel, including when Down then unfocuses.

In `handle_wheel`, the queue branch already calls `move_selection(dir, ctx)`. Build that `ctx` with `queue_page_step` only when the queue is focused. After `move_selection`, if the queue is still focused, call `reveal_queue`. Wheel direction here is still one row, because `handle_wheel` passes `±1`, not the page step.

Mouse wheel order in `handle_mouse`:

```rust
MouseEventKind::ScrollUp => {
    if !self.scroll_queue_at(mouse.column, mouse.row, -1)
        && !self.scroll_todos_at(mouse.column, mouse.row, -1)
    {
        self.handle_wheel(-1);
    }
    None
}
```

`ScrollDown` uses `1`. `scroll_queue_at` returns false when a modal is open, a permission card is open, or the point is outside a non-zero `queue_list_area`. Otherwise it adds `dir` with `saturating_add_signed`, clamps with `clamp_queue_scroll(self.queued.len(), self.overlays.queue_visible, next)`, sets `dirty` when the value changes, and returns true even when the value did not change.

Draw, only when `queue_painted` and the rect is being measured:

```rust
let planned = self.queued.len().min(QUEUE_WINDOW);
let visible = visible_item_count(planned, screen.queue_list.height);
let prev = self.overlays.queue_visible;
if screen.queue_list.height == 0 {
    self.overlays.queue_scroll = 0;
    self.overlays.queue_visible = 0;
} else {
    let grew_from_zero = prev == 0 && visible > 0;
    let shrank = visible < prev;
    self.overlays.queue_visible = visible;
    if grew_from_zero || shrank {
        self.overlays.reveal_queue();
    }
    self.overlays.queue_scroll = clamp_queue_scroll(
        self.queued.len(),
        visible,
        self.overlays.queue_scroll,
    );
}
```

Skip this block when `!queue_painted()`, so a yielded list does not zero `queue_scroll`. `render_list` then receives the clamped scroll. Truncate to the allocated height as in Task 2.

`set_queue`: when `new_len == 0`, `hide_queue` already zeros the scroll. When the pane's `selected` changes, or `new_len` grows, call `reveal_queue` after the existing selected-index update. Do this even if `queue_visible` is still 0; `reveal_queue` no-ops until a later draw sees a positive visible count and reveals because `prev == 0`.

Clicks: after the modal and permission early-returns, and after the existing "focused queue click outside the list unfocuses" check, if `queue_list_area` contains the point and no `row_hits` rect does, return `None` before `begin_text_selection`. Item-row clicks keep today's `handle_click` path. After that path sets `selected`, call `reveal_queue`.

`apply_local_queue_reorder` already updates `selected` through the overlay handler. The nav-key reveal covers `j` / `k`. A `QueueRemove` does not change the local vec until a later `set_queue`; the `set_queue` reveal covers that.

- [ ] **Step 4: Run the new tests to verify they pass**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- queue_card_`

Expected: PASS.

- [ ] **Step 5: Run the existing queue tests**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- queue`

Expected: PASS. `set_queue_auto_shows_unfocused`, `empty_input_up_opens_queue_pane_when_queued`, `focused_esc_unfocuses_and_keeps_list`, and `ctrl_c_keeps_queue_list_unfocused` are in this set.

- [ ] **Step 6: Commit**

```bash
git add crates/nanobuild/src/tui/overlays/queue.rs crates/nanobuild/src/tui/overlays/mod.rs crates/nanobuild/src/tui/app.rs
git commit -m "feat(tui): scroll the queue card from the wheel"
```

---

## Spec coverage

| Spec | Task |
| --- | --- |
| §§3–4 card paint and `QueuePalette` | 1, 2 |
| §5 height, 5-row window, no scrollbar | 2 |
| §5 wheel, reveal, page step, border click, yield versus `hide_queue` | 3 |
| §6 tests | 1 (`queue_palette`), 2 (paint, window, narrow width, height), 3 (wheel, page, Down, resize, click) |
| Shrink order, footer, keys, `MAX_BODY_ROWS` | unchanged; Global Constraints |

## Self-review

- Placeholder scan: no TBD, no "similar to Task N", no missing signatures.
- `render_list` drops `item_rows` in Task 2 and every test call in that task uses the new list.
- `queue_scroll` is introduced in Task 2 so Task 2 compiles, and Task 3 owns every write besides the initial 0.
- Page step for a focused queue is `queue_visible`, not `overlay_page_step`. Other overlays keep `overlay_page_step`.
- A yielded queue does not enter the draw clamp, so opening a slash card does not zero `queue_scroll`.
