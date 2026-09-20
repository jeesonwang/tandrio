# Codex-Style Inline Queue List Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Paint mid-turn queued prompts as a Codex-style borderless list between turn status and the composer, instead of the 8-row `Queue` card.

**Architecture:** Keep `QueueState.focused`, `set_queue` auto-show, and yield from `feat/queue-pane-unfocused-auto-show`. Stop feeding queue rows into `LayoutRequest.slash_rows` / `layout_card`. Give the list its own stacked `ScreenLayout.queue_list` slot under `status`. Paint `• Queued follow-up inputs` + `↳` rows there. Esc / Take / Send now unfocus (or hide only when empty); they must not `hide_queue` a non-empty list.

**Tech Stack:** Rust `nanobuild` TUI (`tui/card.rs`, `tui/overlays/queue.rs`, `tui/app.rs`, `session_ui/input.rs`). Headless `TuiView` tests.

## Global Constraints

- Spec: `docs/superpowers/specs/2026-09-20-queue-inline-list-design.md`
- **Base:** this plan continues `feat/queue-pane-unfocused-auto-show` (`4be743e`) plus `nanobuild-mvp` spec commit `fda653f`. If the execution branch does not already have `QueueState.focused` / `queue_painted` / `yield_queue`, merge that feature branch first (no new behavior in the merge).
- Do not change follow-up routing, delayed echo, lease, or Send now **actor** semantics.
- Do not add `⌥ + ↑`, `⇧ + ←`, Grok `#1`, dock, Ctrl-;, Codex three-section headers, or a first-queue Send now toast.
- NullView stays list-less; `/queue` still dumps `1. {preview}`.
- Unfocused empty Enter is not Send now. Focused Enter is Send now.
- Queue footer hint only when focused. Unfocused list hint is `↑ to review` under the rows; footer stays `queued N`.
- Focused footer uses `Esc back` (never `Esc close`). Help Keyboard adds `empty ↑` → `focus queued follow-ups` and Esc mentions unfocus queue; no Alt+Up.
- Auto-show / focus keep `selected` on the **last** row (just queued). Send now still sends the selected row, not the FIFO head.
- After a yielding overlay closes, if `queued` is non-empty show Unfocused even when `queue` was never `Some`.
- `modal_overlay_open` is true for Queue only when painted **and** focused.
- One cargo invocation, at most one TESTNAME. `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target`.
- Stage explicit paths. Commit `<type>: <description>`. No co-author trailer.

## File map

| File | Responsibility |
| --- | --- |
| `crates/nanobuild/src/tui/overlays/queue.rs` | `list_height`, Codex `render_list` (header / `↳` / hint) |
| `crates/nanobuild/src/tui/card.rs` | `LayoutRequest.queue_list_rows`, `ScreenLayout.queue_list`, stack between status and input; shrink list before composer |
| `crates/nanobuild/src/tui/overlays/mod.rs` | `queue_list_rows`; Esc/Take/Send now **unfocus** not hide; `QUEUE_FOOTER_*` `Esc back` |
| `crates/nanobuild/src/tui/app.rs` | stop putting queue in the card slot; paint `queue_list`; mouse hits; restore/auto-show after yield; existing queue tests |
| `crates/nanobuild/src/tui/slash.rs` | Help Keyboard `empty ↑` / unfocus queue |
| `crates/nanobuild/src/session_ui/input.rs` | do not `Close(Queue)` on Take / Send now |

---

### Task 1: Stacked `queue_list` slot (not the card)

**Files:**
- Modify: `crates/nanobuild/src/tui/overlays/queue.rs`
- Modify: `crates/nanobuild/src/tui/overlays/mod.rs`
- Modify: `crates/nanobuild/src/tui/card.rs`
- Modify: `crates/nanobuild/src/tui/app.rs` (`allocate_screen` call, `slash_rows` max, `cue_visible`)

**Interfaces:**
- Consumes: `queue_painted()`, `queue_focused()`, `queued.len()`
- Produces:

```rust
// overlays/queue.rs
pub(crate) fn list_height(queued_len: usize, focused: bool) -> u16 {
    if queued_len == 0 {
        return 0;
    }
    let items = (queued_len.min(8)) as u16;
    let hint = u16::from(!focused);
    1u16.saturating_add(items).saturating_add(hint)
}

// card.rs
pub(crate) struct LayoutRequest {
    // ...existing fields...
    pub queue_list_rows: u16, // 0 = hidden
}
pub(crate) struct ScreenLayout {
    // ...existing fields...
    pub queue_list: Rect, // stacked under status, above input
}

impl OverlayHost {
    pub fn queue_list_rows(&self, queued_len: usize) -> u16 {
        if !self.queue_painted() {
            return 0;
        }
        queue::list_height(queued_len, self.queue_focused())
    }
}
```

`stack_screen` today takes `[u16; 9]`: header, transcript, card, confirmation, cue, toast, status, input, footer. Change to `[u16; 10]` and insert `queue_list` as the slot **after status, before input**. Update `heights_sum` to include `queue_list.height` (this region is stacked, unlike the overlay `card`). Grep `card.rs` for `[u16; 9]`, `rects[7]`, `rects[8]`, and every `refresh(header, card, ..., status, input, footer)` call.

`TuiView::draw_at` `LayoutRequest.slash_rows`: **remove** `.max(queue_rows)`. Pass `queue_list_rows: self.overlays.queue_list_rows(self.queued.len())`.

Keep `cue_visible` excluding `queue_painted()` (list already occupies the band above the composer).

- [ ] **Step 1: Write the failing tests**

In `overlays/queue.rs` next to existing tests:

```rust
#[test]
fn list_height_counts_header_items_and_unfocused_hint() {
    assert_eq!(list_height(0, false), 0);
    assert_eq!(list_height(1, false), 3); // header + 1 item + hint
    assert_eq!(list_height(1, true), 2);  // no hint
    assert_eq!(list_height(9, false), 10); // header + 8 items + hint
    assert_eq!(list_height(9, true), 9);
}
```

In `card.rs` next to `allocate_screen_keeps_status_flush_with_input_when_status_shown`:

```rust
#[test]
fn allocate_screen_places_queue_list_between_status_and_input() {
    let mut r = req(80, 24);
    r.status = true;
    r.queue_list_rows = 3;
    let screen = allocate_screen(r);
    assert_eq!(screen.status.height, 1);
    assert_eq!(screen.queue_list.height, 3);
    assert_eq!(screen.queue_list.y, screen.status.bottom());
    assert_eq!(screen.input.y, screen.queue_list.bottom());
}

#[test]
fn allocate_screen_status_stays_flush_when_queue_list_hidden() {
    let mut r = req(80, 24);
    r.status = true;
    r.queue_list_rows = 0;
    let screen = allocate_screen(r);
    assert_eq!(screen.queue_list.height, 0);
    assert_eq!(screen.input.y, screen.status.bottom());
}

#[test]
fn allocate_screen_shrinks_queue_list_before_composer() {
    let mut r = req(80, 16);
    r.status = true;
    r.queue_list_rows = 10;
    r.input_content_rows = 4;
    let screen = allocate_screen(r);
    assert!(
        screen.input.height >= 3,
        "composer must keep at least 3 rows, got {}",
        screen.input.height
    );
    assert!(
        screen.queue_list.height < 10,
        "queue list must shrink before the composer; height {}",
        screen.queue_list.height
    );
}
```

Add `queue_list_rows: 0` to `req()` in `card.rs`. Include `("queue_list", screen.queue_list)` in `assert_inset` so the new slot gets the same horizontal pad.

In `app.rs` next to `set_queue_auto_shows_unfocused`, after a `draw()`:

Existing `slash_rows` must not grow when the queue is painted. After implementing, `set_queue_auto_shows_unfocused` will still compile; do **not** yet change its `buffer_has("Queue")` assertion (Task 2). Add:

```rust
#[test]
fn painted_queue_does_not_take_the_slash_card_slot() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    let _ = v.draw();
    assert!(
        v.card_layout.is_none(),
        "unfocused queue must not allocate the Commands/Queue card\n{}",
        v.test_backend()
    );
}
```

- [ ] **Step 2: Run the new tests (expect fail)**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib list_height_counts_header
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib allocate_screen_places_queue_list
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib allocate_screen_shrinks_queue_list_before_composer
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib painted_queue_does_not_take_the_slash_card_slot
```

Expected: FAIL (`list_height` missing; `queue_list` missing; queue still fills `card_layout`).

- [ ] **Step 3: Implement layout only**

Add `list_height` and `OverlayHost::queue_list_rows`. Extend `LayoutRequest` / `ScreenLayout` / `stack_screen`. Wire `draw_at`. Do **not** implement Codex `render_list` yet.

After `slash_rows` no longer includes queue, `screen.card.height` is 0 for a painted queue, so the old `card_title = "Queue"` branch is dead and `card_layout` is `None`. Leave that branch for Task 2 to delete.

Existing tests that will go red until Task 2:

- `set_queue_auto_shows_unfocused` / `empty_input_up_opens_queue_pane_when_queued`: drop `buffer_has("Queue")` in this task (keep focused/selected/footer assertions). Task 2 puts back `Queued follow-up inputs` / `↳`.
- `queue_pane_is_modal`: it `expect`s `card_layout`. In `draw_at` set `self.queue_list_area = screen.queue_list` (mirror `input_area`). Assert `v.queue_list_area.height > 0` instead of `card_layout`. Click-outside behavior is Task 4; this task only needs the test to compile and not require a card.

Also add `queue_list` to `ScreenLayout::heights_sum`.

`allocate_stacked_screen`: add `queue_list` to `chrome` / `refresh`. After shrinking `card` to `useful_card` and **before** `while input > 3`, shrink `queue_list` toward 0:

```rust
while !fits_with_trans && queue_list > 0 {
    queue_list -= 1;
    fits_with_trans = refresh(...);
}
```

Do not rely on `stack_screen`'s reverse cut (that would trim `input` before `queue_list`).

- [ ] **Step 4: Re-run Task 1 tests and the queue filter (expect pass)**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib list_height_counts_header
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib allocate_screen_places_queue_list
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib allocate_screen_status_stays_flush
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib allocate_screen_shrinks_queue_list_before_composer
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib painted_queue_does_not_take_the_slash_card_slot
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib queue
```

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/overlays/queue.rs \
  crates/nanobuild/src/tui/overlays/mod.rs \
  crates/nanobuild/src/tui/card.rs \
  crates/nanobuild/src/tui/app.rs
git commit -m "feat(tui): stack queue list between status and composer"
```

---

### Task 2: Paint Codex list into `queue_list`

**Files:**
- Modify: `crates/nanobuild/src/tui/overlays/queue.rs`
- Modify: `crates/nanobuild/src/tui/app.rs` (draw path + tests that `buffer_has("Queue")`)

**Interfaces:**
- Consumes: `ScreenLayout.queue_list`, `list_height`, `row_detail`
- Produces:

```rust
pub(crate) const LIST_TITLE: &str = "Queued follow-up inputs";
pub(crate) const LIST_HINT: &str = "↑ to review";

pub(crate) fn render_list(
    queued: &[QueuedPromptView],
    content_w: usize,
    focused: bool,
    selected: usize,
    scroll: usize,
) -> Vec<Line<'static>> {
    // line 0: DIM "• " + FG LIST_TITLE
    // then up to 8 item lines from scroll:
    //   DIM "  ↳ " + DIM+ITALIC truncated preview + optional DIM " {detail}"
    // if focused: selected item (index in the full list) gets SLASH_SEL background on the whole line
    // if !focused: no selection bg; append DIM "    ↑ to review"
}
```

Keep `render` if other tests still call it, or switch those tests to `render_list`. Detail rules stay in `row_detail` (steer covers skill).

`draw_at`: if `queue_painted() && screen.queue_list.height > 0`, `f.render_widget(Paragraph::new(render_list(...)), screen.queue_list)`. Delete the `card_title = "Queue"` / `layout_card` branch. Build `row_hits` for item rows: `y = queue_list.y + 1 + visible_index` (skip header; ignore hint row). Keep `self.queue_list_area = screen.queue_list` from Task 1.

Item scroll: if `n > 8` and `selected >= 8`, `scroll = selected + 1 - 8` (same as the old card). Only draw a scrollbar when **focused** and `n > 8`, using `paint_overlay_scrollbar` on `queue_list` item band (`y + 1`, height `min(n,8)`).

- [ ] **Step 1: Write the failing tests** in `overlays/queue.rs`:

```rust
#[test]
fn render_list_unfocused_has_header_arrow_hint_no_selection_bg() {
    let queued = vec![item("a", "alpha"), item("b", "beta")];
    let lines = render_list(&queued, 40, false, 1, 0);
    assert_eq!(line_text(&lines[0]), "• Queued follow-up inputs");
    assert!(line_text(&lines[1]).contains("↳"));
    assert!(line_text(&lines[1]).contains("alpha"));
    assert!(line_text(&lines[2]).contains("beta"));
    assert_eq!(line_text(lines.last().unwrap()).trim(), "↑ to review");
    assert!(lines[2].spans.iter().all(|s| s.style.bg.is_none()
        || s.style.bg == ratatui::style::Color::Reset));
}

#[test]
fn render_list_focused_drops_hint_and_paints_selected_bg() {
    let queued = vec![item("a", "alpha")];
    let lines = render_list(&queued, 40, true, 0, 0);
    assert!(lines.iter().all(|l| !line_text(l).contains("↑ to review")));
    assert!(
        lines[1].spans.iter().any(|s| s.style.bg == Some(rgb(crate::tui::SLASH_SEL))),
        "focused selected row must use SLASH_SEL"
    );
}

#[test]
fn render_list_steer_suffix_is_not_italic() {
    let mut steer = item("s", "please continue");
    steer.inject = true;
    let lines = render_list(&[steer], 40, false, 0, 0);
    let item_line = &lines[1];
    assert!(line_text(item_line).contains("steer"));
    // preview spans italic; the "steer" span must not be italic
}
```

Update `set_queue_auto_shows_unfocused` and `empty_input_up_opens_queue_pane_when_queued` in `app.rs`:

```rust
assert!(buffer_has(&v, "Queued follow-up inputs"), "{}", v.test_backend());
assert!(buffer_has(&v, "↳"), "{}", v.test_backend());
assert!(buffer_has(&v, "↑ to review"), "{}", v.test_backend());
assert!(
    !buffer_has(&v, " Queue "),
    "must not paint the old card title\n{}",
    v.test_backend()
);
```

Focused `empty_input_up_opens_queue_pane_when_queued`: **no** `↑ to review`; still `Ctrl+Enter steer` in the footer.

- [ ] **Step 2: Run (expect fail)**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib render_list_unfocused_has_header
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib set_queue_auto_shows_unfocused
```

- [ ] **Step 3: Implement `render_list` and the draw path**

Use `crate::tui::{DIM, FG, SLASH_SEL}` and `rgb`. Prefixes: `"• "`, `"  ↳ "`, `"    "` + `LIST_HINT`. Truncate preview with existing `truncate_width` / `plain_selection_row_with_detail` budget so the detail still fits. Delete the `card_title = "Queue"` branch in `draw_at`.

- [ ] **Step 4: Re-run (expect pass)** plus a broader queue filter:

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib queue
```

Fix any leftover `buffer_has("Queue")` that was matching the card title (the word still appears inside `Queued follow-up inputs` — assert the full header or `" Queue "` with spaces).

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/overlays/queue.rs crates/nanobuild/src/tui/app.rs
git commit -m "feat(tui): paint Codex-style queued follow-up list"
```

---

### Task 3: Esc / Take / Send now keep a non-empty list

**Files:**
- Modify: `crates/nanobuild/src/tui/overlays/mod.rs` (`handle_key` Queue arm, `QUEUE_FOOTER_HINT`, `QUEUE_FOOTER_COMPACT`)
- Modify: `crates/nanobuild/src/session_ui/input.rs`
- Modify: `crates/nanobuild/src/tui/app.rs` tests `focused_esc_hides_and_next_enqueue_auto_shows`, `queue_pane_is_modal` Esc assertion, `queue_pane_bare_enter_still_send_now` copy if it says “closes the pane”
- Modify: `crates/nanobuild/src/tui/slash.rs` (`help_overlay_rows`)

**Interfaces:**
- Consumes: `hide_queue()` (empty / Ctrl+C / `set_queue` len 0 only)
- Produces:

```rust
impl OverlayHost {
    pub fn unfocus_queue(&mut self) {
        if let Some(pane) = self.queue.as_mut() {
            pane.focused = false;
        }
    }
}
```

Queue `handle_key` arm today:

```rust
if Esc || QueueSendNow { self.hide_queue(); }
```

Change to:

```rust
if matches!(key.code, KeyCode::Esc)
    || matches!(event, Some(InputEvent::QueueSendNow(_) | InputEvent::QueueTake(_)))
{
    self.unfocus_queue();
}
```

Do **not** reset `queue_prev_len`. Empty list still goes through `set_queue` → `hide_queue()`.

`session_ui/input.rs`: delete both

```rust
let _ = view.overlay(OverlayCommand::Close(OverlayKind::Queue));
```

on `QueueTake` and `QueueSendNow`. Take still `set_input` + `replaced draft`. Actor `PromptQueueState` updates the rows; if the last item left, `set_queue` hides.

Footer constants (must match spec; never `Esc close`):

```rust
pub(crate) const QUEUE_FOOTER_HINT: &str =
    "↑/↓ · j/k reorder · e edit · d delete · Enter send now · Ctrl+Enter steer · Esc back";
pub(crate) const QUEUE_FOOTER_COMPACT: &str =
    "Enter send · Ctrl+Enter steer · Esc back · ↑↓ · j/k · e · d";
```

Help Keyboard in `slash.rs` `help_overlay_rows`:

- Insert after the Enter row: `("empty ↑", "focus queued follow-ups")`
- Change Esc detail to `dismiss overlay or unfocus queue; draft arms clear; empty input arms rewind`
- Do not mention Alt+Up

`empty_input_up_opens_queue_pane_when_queued` (after Task 2 paints the list): assert footer contains `Esc back` and not `Esc close`. If that test still only checks `Ctrl+Enter steer` in Task 2, add the Esc assertion here.

- [ ] **Step 1: Write / rewrite failing tests** in `app.rs`

Replace `focused_esc_hides_and_next_enqueue_auto_shows` with:

```rust
#[test]
fn focused_esc_unfocuses_and_keeps_list() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    let _ = v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    let pane = v.overlays.queue.as_ref().expect("list stays");
    assert!(!pane.focused);
    assert!(!v.modal_overlay_open());
    let _ = v.draw();
    assert!(buffer_has(&v, "Queued follow-up inputs"), "{}", v.test_backend());
    assert!(buffer_has(&v, "↑ to review"), "{}", v.test_backend());
    assert!(v.handle_crossterm(key('x')).is_none());
    assert_eq!(v.input.buffer(), "x");
}

#[test]
fn focused_queue_footer_says_esc_back_not_close() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    let _ = v.draw();
    assert!(buffer_has(&v, "Esc back"), "{}", v.test_backend());
    assert!(!buffer_has(&v, "Esc close"), "{}", v.test_backend());
}
```

In `slash.rs` tests next to the Enter help assertion:

```rust
#[test]
fn help_lists_empty_up_for_queue_and_esc_unfocus() {
    let rows = help_overlay_rows("s");
    assert!(rows.iter().any(|r| r.label == "empty ↑" && r.detail.contains("queued")));
    let esc = rows.iter().find(|r| r.label == "Esc").expect("Esc");
    assert!(esc.detail.contains("unfocus queue"), "{}", esc.detail);
    assert!(rows.iter().all(|r| !r.detail.contains("Alt+Up") && !r.label.contains("Alt+Up")));
}
```

Add:

```rust
#[test]
fn focused_e_unfocuses_without_hiding() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 1;
    assert!(matches!(
        v.handle_crossterm(key('e')),
        Some(InputEvent::QueueTake(ref id)) if id == "b"
    ));
    assert!(v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused));
}

#[test]
fn focused_send_now_unfocuses_without_hiding() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::QueueSendNow(_))
    ));
    assert!(v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused));
}
```

If a session_ui test asserts the overlay closed after Take, change it to “unfocused or hidden only when `queued` is empty after the fake actor replies”.

- [ ] **Step 2: Run (expect fail)**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib focused_esc_unfocuses_and_keeps_list
```

Expected: FAIL (`queue` is `None` after Esc).

- [ ] **Step 3: Implement `unfocus_queue` and stop Close-on-take**

- [ ] **Step 4: Re-run**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib focused_esc_unfocuses
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib focused_queue_footer_says_esc_back
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib help_lists_empty_up_for_queue
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib focused_e_unfocuses
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib focused_send_now_unfocuses
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib queue
```

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/overlays/mod.rs \
  crates/nanobuild/src/tui/app.rs \
  crates/nanobuild/src/tui/slash.rs \
  crates/nanobuild/src/session_ui/input.rs
git commit -m "fix(tui): unfocus queue list on Esc, take, and send now"
```

---

### Task 4: Mouse — list rows focus; composer click unfocuses

**Files:**
- Modify: `crates/nanobuild/src/tui/app.rs` (mouse down on `row_hits` / `input_area` / transcript)

**Interfaces:**
- Consumes: item `row_hits` recorded in Task 2 from `queue_list` (header row is not a hit)
- Produces: click item → `focused = true`, `selected = idx`; click `input_area` while focused → `unfocus_queue`, `Focus::Input`, **do not** insert; click transcript while focused → `unfocus_queue` then existing scrollback hit handling

Today `queue_pane_is_modal` clicks a tool header *above the card* and expects scrollback not to take focus (card swallowed outside clicks). New spec: transcript click unfocuses **and** then follows scrollback. Rewrite that test.

Yield tests (`open_queue_closes_copy_status_model_rename`): opening copy/status must still **yield** (`!queue_painted()`). Assert `queue.is_some()` so we did not `hide_queue`. Opening `/queue` may still `dismiss_peers` and close copy (focusing the list is a real overlay). Update the assertion strings from “close queue” to “yield queue”.

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn click_queue_item_focuses_that_row() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    let _ = v.draw();
    let (col, row) = v
        .row_hits
        .first()
        .map(|(_, rect)| (rect.x, rect.y))
        .expect("item hit");
    assert!(v.handle_crossterm(mouse_down(col, row)).is_none());
    let pane = v.overlays.queue.as_ref().expect("list");
    assert!(pane.focused);
    assert_eq!(pane.selected, 0);
}

#[test]
fn focused_click_composer_unfocuses() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    let _ = v.draw();
    let input = v.input_area;
    assert!(v.handle_crossterm(mouse_down(input.x + 2, input.y + 1)).is_none());
    assert!(v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused));
    assert_eq!(v.focus, Focus::Input);
    assert!(v.input.is_empty(), "click must not insert");
}
```

Change `open_queue_closes_copy_status_model_rename` yield direction:

```rust
assert!(v.overlays.queue.is_some());
assert!(!v.overlays.queue_painted(), "opening status must yield the list");
```

Enqueue while a yielding overlay is open, then close it (spec §5.4 — auto-show even if `queue` was never `Some`):

```rust
#[test]
fn closing_slash_auto_shows_queue_enqueued_while_hidden() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.handle_crossterm(key('/'));
    assert!(v.slash_card_open());
    v.set_queue(&PromptQueueView {
        running_prompt_id: Some("running".into()),
        queued: vec![queued_view("a", "alpha")],
    });
    assert!(
        v.overlays.queue.is_none() || !v.overlays.queue_painted(),
        "slash must keep the list off-screen"
    );
    v.handle_crossterm(key_code(KeyCode::Esc));
    assert!(
        v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused),
        "closing slash must auto-show Unfocused even if queue was never Some"
    );
}
```

- [ ] **Step 2: Run (expect fail on composer click)**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib focused_click_composer_unfocuses
```

- [ ] **Step 3: Implement mouse routing**

In the mouse-down path, **before** treating the click as a swallowed overlay hit: if `queue_focused()` and `input_area.contains(pos)`, `unfocus_queue()` and return. If `queue_focused()` and the point is in the transcript (not `queue_list`, not composer), `unfocus_queue()` then fall through to existing transcript selection. Item `row_hits` still set `focused = true`.

Unfocused click on an item row still focuses (already Task 2 hits + existing `queue_painted()` mouse arm).

Generalize `restore_queue_after_permission` and call it from `sync_queue_card_slot` (slash/@ dismiss) and copy/status/model/rename/help close:

```rust
fn restore_queue_if_pending(&mut self) {
    if self.queued.is_empty() || self.card_slot_occupied() {
        return;
    }
    if self.overlays.queue.is_some() {
        self.overlays.restore_yielded_queue();
    } else {
        self.auto_show_unfocused_queue();
    }
}
```

`set_queue` while `card_slot_occupied()` must **not** create the pane (keep Hidden / update `queue_prev_len`). Closing the overlay then hits `restore_queue_if_pending`.

- [ ] **Step 4: Re-run**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib click_queue_item_focuses
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib focused_click_composer_unfocuses
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib closing_slash_auto_shows_queue
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib queue
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib allocate_screen
```

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/app.rs
git commit -m "feat(tui): focus queue rows and return keys on composer click"
```

---

## Spec coverage

| Spec | Task |
| --- | --- |
| Layout: status → list → composer; not `layout_card` | 1 |
| Shrink list before composer on short terminals | 1 |
| Header / `↳` / Unfocused `↑ to review`; no `Queue` card title | 2 |
| Focused selection bg; no hint; steer/skill suffix | 2 |
| Height = header + min(8,n) + optional hint; scroll items only | 1+2 |
| Auto-show Unfocused; selected = last row | base + 2 tests |
| Esc → Unfocused, list stays; footer `Esc back` | 3 |
| Help `empty ↑` / unfocus queue; no Alt+Up | 3 |
| `e` / Send now → Unfocused if remaining | 3 |
| slash/@/copy yield; close auto-shows even if never `Some` | 4 |
| Click row focuses; click composer unfocuses | 4 |
| NullView unchanged | (no code) |
