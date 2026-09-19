# Unfocused Queue Pane Auto-Show Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Mid-turn enqueue paints the existing 8-row Queue card without taking composer focus, matching Grok auto-show (`visible` without `focused`).

**Architecture:** Keep the same bottom-card Queue overlay. Split “visible” from “focused”: `overlays.queue: Option<QueueState>` means the card exists; `QueueState.focused` decides key stealing and `modal_overlay_open`. Auto-show lives only in `TuiView::set_queue` (no new `OverlayCommand`). Slash/@/copy/status/model/rename/fullscreen temporarily yield the card slot and restore Unfocused when they close.

**Tech Stack:** Rust `nanobuild` TUI (`tui/app.rs`, `tui/overlays/{mod,queue}.rs`). Headless `TuiView` tests.

## Global Constraints

- Spec: `docs/superpowers/specs/2026-09-20-queue-pane-unfocused-auto-show-design.md`
- Do not change follow-up routing, delayed echo, lease, or Send now actor semantics.
- Do not add Ctrl-;, Grok dock layout, combine-follow-ups, or a first-queue Send now toast.
- NullView stays card-less; `/queue` still dumps `1. {preview}`.
- `/queue` and empty-input ↑ still **focus** the card. Auto-show never focuses.
- Send now is only VisibleFocused. Unfocused empty Enter must not emit `QueueSendNow`.
- Queue footer hint only when focused. Unfocused footer stays `queued N`.
- `modal_overlay_open` is true for Queue only when painted **and** focused.
- One cargo invocation, at most one TESTNAME. Use `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target`.
- Stage explicit paths. Commit `<type>: <description>`. No co-author trailer.
- When the painted queue **grows**, select the last row (the item just enqueued) without changing `focused`.

## File map

| File | Responsibility |
| --- | --- |
| `crates/nanobuild/src/tui/overlays/queue.rs` | `QueueState.focused` |
| `crates/nanobuild/src/tui/overlays/mod.rs` | paint vs focus vs yield; Open(Queue) focuses without resetting selection; layout skips yielded; Esc/Send now hide + reset edge |
| `crates/nanobuild/src/tui/app.rs` | `set_queue` auto-show; key dispatch only if focused; slash/@ yield; footer; mouse; existing queue tests |
| `crates/nanobuild/src/tui/mod.rs` | NullView `/queue` unchanged |

---

### Task 1: Focused vs unfocused key routing

**Files:**
- Modify: `crates/nanobuild/src/tui/overlays/queue.rs`
- Modify: `crates/nanobuild/src/tui/overlays/mod.rs`
- Modify: `crates/nanobuild/src/tui/app.rs` (`modal_overlay_open`, `dispatch_key`, `footer_context_hint`, compact footer, `slash_card_open`, `input_focused`, `overlay(Open::Queue)`, Ctrl+C hide)

**Interfaces:**
- Consumes: existing `QueueState { selected }` and `OverlayHost.handle_key`
- Produces:

```rust
pub struct QueueState {
    pub selected: usize,
    pub focused: bool,
}

impl OverlayHost {
    pub fn queue_focused(&self) -> bool {
        !self.queue_yielded && self.queue.as_ref().is_some_and(|pane| pane.focused)
    }
    pub fn queue_painted(&self) -> bool {
        self.queue.is_some() && !self.queue_yielded
    }
    pub fn hide_queue(&mut self) { /* queue = None; queue_yielded = false; queue_prev_len = 0 */ }
}
```

Add `queue_yielded: bool` and `queue_prev_len: usize` on `OverlayHost` (default false / 0) so later tasks can use them. Task 1 may leave `queue_yielded` always false. `hide_queue` is the only path that clears a user-dismissed / Send now / empty queue, and it **resets** `queue_prev_len` to 0.

`OverlayOpen::Queue`: if `queue` is already `Some`, set `focused = true` and `queue_yielded = false`; **do not** reset `selected`. If `None`, create `QueueState { selected: 0, focused: true }`.

`TuiView::modal_overlay_open`: replace `self.overlays.queue.is_some()` with `self.overlays.queue_focused()`.

`dispatch_key`: the branch that currently runs when `self.overlays.queue.is_some()` must run only when `queue_focused()`. Unfocused painted queue falls through to slash / composer.

`footer_context_hint` and the narrow compact footer: `QUEUE_FOOTER_HINT` / `QUEUE_FOOTER_COMPACT` only if `queue_focused()`.

`slash_card_open` and the `input_focused` paint flag: treat focused queue as blocking (same as today). Unfocused painted queue must **not** block slash or dim the composer.

Ctrl+C: call `hide_queue()` instead of `self.overlays.queue = None`.

OverlayHost queue Esc / `QueueSendNow`: call `hide_queue()` (not just `queue = None`).

- [ ] **Step 1: Write the failing test** in `app.rs` next to `empty_input_up_opens_queue_pane_when_queued`:

```rust
#[test]
fn unfocused_queue_does_not_steal_composer_keys() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").focused = false;
    assert!(
        !v.modal_overlay_open(),
        "unfocused queue must not count as modal"
    );
    assert!(v.handle_crossterm(key('x')).is_none());
    assert_eq!(
        v.input.buffer(),
        "x",
        "unfocused queue must type into the composer"
    );
    assert!(
        v.handle_crossterm(key_enter()).is_none()
            || matches!(v.handle_crossterm(key_enter()), Some(InputEvent::Line(_))),
        "setup: next enter should be composer submit, not Send now"
    );
}

#[test]
fn focused_queue_still_steals_keys() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    assert!(v.modal_overlay_open());
    assert!(
        v.overlays.queue.as_ref().is_some_and(|pane| pane.focused),
        "Open(Queue) must focus"
    );
    assert!(matches!(
        v.handle_crossterm(key('j')),
        Some(InputEvent::QueueReorder { .. })
    ));
    assert!(v.input.is_empty(), "focused queue must not type into composer");
}
```

Fix the first test so it does **not** consume Enter twice. After typing `x`, call `handle_crossterm(key_enter())` **once** and assert it is `Some(InputEvent::Line(s)) if s == "x"`, not `QueueSendNow`.

- [ ] **Step 2: Run the tests and confirm they fail**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib unfocused_queue_does_not_steal_composer_keys`

Expected: FAIL (no `focused` field, or unfocused still modal / still steals `j`/`Enter`).

- [ ] **Step 3: Implement `focused` + routing**

`QueueState { selected, focused }`. Every `QueueState { selected: n }` construction in tests/open gets `focused: true` unless the test sets it false.

Wire `queue_focused` / `hide_queue` / Open-without-reset as in Interfaces. Update `dispatch_key`, `modal_overlay_open`, footer hints, `slash_card_open`, composer `input_focused`.

Existing `queue.rs` unit tests construct `QueueState { selected: 0 }` — add `focused: true`.

- [ ] **Step 4: Run tests**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib unfocused_queue_does_not_steal_composer_keys`

Expected: PASS.

Then: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib focused_queue_still_steals_keys`

Expected: PASS.

Then: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib queue_pane`

Expected: PASS (existing focused-pane tests still Open then press keys).

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/overlays/queue.rs \
        crates/nanobuild/src/tui/overlays/mod.rs \
        crates/nanobuild/src/tui/app.rs
git commit -m "feat(tui): split queue pane visibility from focus"
```

---

### Task 2: Auto-show Unfocused on `set_queue`

**Files:**
- Modify: `crates/nanobuild/src/tui/app.rs` (`set_queue`, `card_slot_occupied`)
- Modify: `crates/nanobuild/src/tui/overlays/mod.rs` (`queue_prev_len`, layout already skips none)

**Interfaces:**
- Consumes: Task 1 `QueueState.focused`, `hide_queue`, `queue_painted`
- Produces: `TuiView::set_queue` auto-show

```rust
fn card_slot_occupied(&self) -> bool {
    self.permission.is_some()
        || self.overlays.delete.is_some()
        || self.overlays.rewind.is_some()
        || self.overlays.resume.is_some()
        || self.overlays.help.is_some()
        || self.overlays.mcps.is_some()
        || self.overlays.skills.is_some()
        || self.overlays.copy.is_some()
        || self.overlays.status.is_some()
        || self.overlays.model.is_some()
        || self.overlays.rename.is_some()
        || self.slash_card_open()
        || self.mention_card_open()
}
```

`set_queue` (replace the current empty/clamp-only body, keep `transcript.set_running_prompt_id`):

1. Copy `queue.queued` into `self.queued`.
2. Let `new_len = self.queued.len()`.
3. If `new_len == 0`: `hide_queue()` (pins `queue_prev_len = 0`). Done.
4. If painted (or yielded) already: clamp `selected`; if `new_len > queue_prev_len` set `selected = new_len - 1`; set `queue_prev_len = new_len`; do **not** change `focused` or `queue_yielded`.
5. If Hidden (`queue.is_none()`) and `new_len > 0` and (`queue_prev_len == 0` || `new_len > queue_prev_len`) and `!card_slot_occupied()`: `queue = Some(QueueState { selected: new_len - 1, focused: false })`, `queue_yielded = false`, `queue_prev_len = new_len`. Do not change `Focus::Input`.
6. Else if Hidden and slot occupied: leave Hidden, but still set `queue_prev_len = new_len` so a later restore/auto-show can see the count. Permission-open enqueue must **not** steal the permission card.

Do **not** call `OverlayCommand::Open(Queue)` from `set_queue`.

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn set_queue_auto_shows_unfocused() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    let pane = v.overlays.queue.as_ref().expect("auto-show");
    assert!(!pane.focused, "auto-show must not steal focus");
    assert_eq!(pane.selected, 1, "select the last enqueued row");
    assert!(!v.modal_overlay_open());
    let _ = v.draw();
    assert!(buffer_has(&v, "Queue"), "{}", v.test_backend());
    assert!(buffer_has(&v, "beta"), "{}", v.test_backend());
    assert!(
        !buffer_has(&v, "Enter send now"),
        "unfocused footer must not use the queue hint\n{}",
        v.test_backend()
    );
    assert!(buffer_has(&v, "queued 2"), "{}", v.test_backend());
}

#[test]
fn set_queue_growth_keeps_unfocused_and_selects_newest() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_queue(&PromptQueueView {
        running_prompt_id: Some("running".into()),
        queued: vec![queued_view("a", "alpha")],
    });
    v.overlays.queue.as_mut().expect("pane").focused = false;
    v.set_queue(&PromptQueueView {
        running_prompt_id: Some("running".into()),
        queued: vec![queued_view("a", "alpha"), queued_view("b", "beta")],
    });
    let pane = v.overlays.queue.as_ref().expect("still visible");
    assert!(!pane.focused);
    assert_eq!(pane.selected, 1);
}

#[test]
fn set_queue_empty_hides_pane() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.set_queue(&PromptQueueView {
        running_prompt_id: Some("running".into()),
        queued: vec![],
    });
    assert!(v.overlays.queue.is_none());
}
```

`seed_two_queued` now auto-shows. Update `nonempty_input_up_does_not_open_queue_pane` in this task if it still asserts `overlays.queue.is_none()` after `seed_two_queued`: the pane **is** visible; Up with a nonempty draft must not **focus** it.

```rust
assert!(
    v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused),
    "↑ with a nonempty draft must not focus the auto-shown pane"
);
```

- [ ] **Step 2: Run tests to verify they fail**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib set_queue_auto_shows_unfocused`

Expected: FAIL (`queue` still `None` after `set_queue`).

- [ ] **Step 3: Implement `set_queue` auto-show**

- [ ] **Step 4: Run tests**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib set_queue_auto_shows_unfocused`

Expected: PASS.

Then: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib queue_pane`

Expected: PASS. Any test that assumed `set_queue` leaves `queue == None` must be updated to match auto-show (still `Open(Queue)` before pressing `j`/`d`/`e`).

Then: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib empty_input_up`

Expected: PASS. `empty_input_up_opens_queue_pane_when_queued` should still `!modal_overlay_open()` **before** Up (unfocused), then Up focuses via existing `Open(Queue)`.

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/app.rs crates/nanobuild/src/tui/overlays/mod.rs
git commit -m "feat(tui): auto-show the queue card unfocused on enqueue"
```

---

### Task 3: Focus, Esc, Down-off-last, empty Enter

**Files:**
- Modify: `crates/nanobuild/src/tui/overlays/mod.rs` (Down on last row unfocuses)
- Modify: `crates/nanobuild/src/tui/app.rs` (`handle_input_key` Up; Esc policy already skipped when focused because `dispatch_key` handles focused queue first)

**Interfaces:**
- Consumes: Task 1–2
- Produces: Grok-style focus cycle

In `OverlayHost::handle_key` queue branch, **before** `queue::handle_key`:

- `KeyCode::Down` (no ctrl) and `selected == queued.len().saturating_sub(1)` → set `focused = false`, return `None` (composer takes subsequent keys). Do not clamp.

Empty-input ↑ already calls `Open(Queue)`, which Task 1 made “focus in place”. Keep that.

Unfocused Esc: must **not** enter the queue `handle_key` branch (Task 1 already). Composer Esc policy runs.

Unfocused empty Enter: composer `submit()` on empty is `None`, not Send now.

Focused Esc: existing close + `hide_queue()` resets auto-show edge so the next `set_queue` growth shows again.

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn empty_up_focuses_auto_shown_queue() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    assert!(v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused));
    assert!(v.handle_crossterm(key_code(KeyCode::Up)).is_none());
    assert!(v.overlays.queue.as_ref().is_some_and(|pane| pane.focused));
    assert!(v.modal_overlay_open());
}

#[test]
fn focused_esc_hides_and_next_enqueue_auto_shows() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    let _ = v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(v.overlays.queue.is_none());
    v.set_queue(&PromptQueueView {
        running_prompt_id: Some("running".into()),
        queued: vec![queued_view("c", "gamma")],
    });
    let pane = v.overlays.queue.as_ref().expect("re-show");
    assert!(!pane.focused);
    assert_eq!(pane.selected, 0);
}

#[test]
fn unfocused_esc_does_not_hide_queue() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    assert!(v.overlays.queue.is_some());
}

#[test]
fn unfocused_empty_enter_is_not_send_now() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    assert!(v.input.is_empty());
    assert!(
        v.handle_crossterm(key_enter()).is_none(),
        "unfocused empty Enter must not Send now"
    );
    assert!(v.overlays.queue.is_some());
}

#[test]
fn focused_down_on_last_row_returns_to_composer() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    let _ = v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 1;
    assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
    assert!(
        v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused),
        "Down off the last row must unfocus, not hide"
    );
    assert!(v.handle_crossterm(key('z')).is_none());
    assert_eq!(v.input.buffer(), "z");
}
```

- [ ] **Step 2: Run one failing test**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib focused_down_on_last_row_returns_to_composer`

Expected: FAIL (Down clamps selection).

- [ ] **Step 3: Implement Down-unfocus + confirm Esc/Enter paths**

- [ ] **Step 4: Run tests**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib focused_down_on_last_row_returns_to_composer`

Expected: PASS.

Then: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib unfocused_empty_enter_is_not_send_now`

Expected: PASS.

Then: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib focused_esc_hides_and_next_enqueue_auto_shows`

Expected: PASS.

Then: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib queue_pane_enter_emits_send_now`

Expected: PASS (focused Enter still Send now and `hide_queue`).

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/overlays/mod.rs crates/nanobuild/src/tui/app.rs
git commit -m "feat(tui): focus, esc, and down-off-last for the queue card"
```

---

### Task 4: Yield the card slot, click-to-focus, permission

**Files:**
- Modify: `crates/nanobuild/src/tui/overlays/mod.rs` (`yield_queue`, `restore_yielded_queue`, `dismiss_peers`, `layout.queue_rows`)
- Modify: `crates/nanobuild/src/tui/app.rs` (slash/mention yield+restore; mouse click on a queue row focuses; unfocused outside click does not swallow; permission blocks auto-show — already in `card_slot_occupied`)

**Interfaces:**
- Consumes: Task 1–3
- Produces:

```rust
impl OverlayHost {
    pub fn yield_queue(&mut self) {
        if self.queue.is_some() {
            if let Some(pane) = self.queue.as_mut() {
                pane.focused = false;
            }
            self.queue_yielded = true;
        }
    }
    pub fn restore_yielded_queue(&mut self) {
        if self.queue_yielded && self.queue.is_some() {
            self.queue_yielded = false;
            if let Some(pane) = self.queue.as_mut() {
                pane.focused = false;
            }
        }
    }
}
```

`layout().queue_rows`: 0 when `queue_yielded` or `queue` is `None`.

`dismiss_peers(keep)`: if `keep != OverlayKind::Queue` and queue is `Some`, **yield** instead of `queue = None`. If `keep == OverlayKind::Queue`, clear copy/status/model/rename as today and `queue_yielded = false`.

When copy/status/model/rename/help/resume/mcps/skills **close** (Esc paths that set them `None`), call `restore_yielded_queue` only if the card slot is free.

Slash/@: they are not OverlayHost cards. In `TuiView::dispatch_key` / `draw_at` (pick **one** place and use it for both key and paint):

- If `slash_card_open()` or `mention_card_open()` would be true **except** for a painted unfocused queue, yield first so the dropdown can use the slot.
- When slash/mention dismisses and the slot is free and `queued` is non-empty, `restore_yielded_queue`.

Do not reset `queue_prev_len` on yield.

Mouse: if queue is painted and the click hits a queue row, set `focused = true`, `selected = idx`, consume the click. If queue is painted **unfocused** and the click is **outside** the card, do **not** treat it as `modal_overlay_open` (transcript/composer clicks work). Focused queue keeps today’s swallow-outside-without-close.

`/queue` while yielded: `Open(Queue)` already un-yields and focuses (Task 1).

Permission: auto-show skipped while permission is open (`card_slot_occupied`). After permission resolves, if `queued` is non-empty and queue is still Hidden, `set_queue` is not called again — restore from a `permission_resolved` path **or** from the next `set_queue`. Spec: “权限关掉后再按 §3.2/§3.5 决定是否亮卡”. Implement restore in `permission_resolved` (and the TUI method that clears the permission card): if `queued` non-empty and `queue.is_none()` and slot free, auto-show Unfocused with `selected = queued.len() - 1` (same helper as `set_queue` step 5).

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn slash_yields_unfocused_queue_and_restores() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    assert!(v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused));
    v.handle_crossterm(key('/'));
    assert!(
        v.slash_card_open(),
        "typing / must open Commands even with an unfocused queue"
    );
    assert!(
        v.overlays.queue_yielded || v.overlays.layout(v.queued.len()).queue_rows == 0,
        "slash must take the card slot"
    );
    v.handle_crossterm(key_code(KeyCode::Esc));
    assert!(!v.slash_card_open());
    assert!(
        v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused),
        "dismissing slash must restore an unfocused queue"
    );
    let _ = v.draw();
    assert!(buffer_has(&v, "Queue"), "{}", v.test_backend());
}

#[test]
fn open_status_yields_queue_and_restore_on_close() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Status {
        lines: sample_status_lines(),
    }));
    assert!(v.overlays.status.is_some());
    assert!(
        !v.overlays.queue_painted(),
        "status takes the card slot"
    );
    v.handle_crossterm(key_code(KeyCode::Esc));
    assert!(v.overlays.status.is_none());
    assert!(
        v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused),
        "closing status restores unfocused queue"
    );
}

#[test]
fn slash_open_queue_focuses_in_place() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlays.queue.as_mut().expect("pane").selected = 1;
    let _ = v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    let pane = v.overlays.queue.as_ref().expect("pane");
    assert!(pane.focused);
    assert_eq!(pane.selected, 1, "/queue must not reset selection");
}

#[test]
fn click_queue_row_focuses() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    let _ = v.draw();
    let card = v.card_layout.as_ref().expect("queue card");
    let (col, row) = card
        .row_hits
        .last()
        .map(|(_, rect)| (rect.x, rect.y))
        .expect("row hit");
    assert!(v.handle_crossterm(mouse_down(col, row)).is_none());
    assert!(
        v.overlays.queue.as_ref().is_some_and(|pane| pane.focused),
        "clicking a queue row must focus the card"
    );
}
```

Use the existing `mouse_down` helper (`app.rs` tests) and `sample_status_lines`. Typing `/` opens the builtin Commands card (`InputBox::overlay_open`). `queue_painted` / `queue_yielded` must be `pub(crate)` so tests can see them.

- [ ] **Step 2: Run a failing test**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib slash_yields_unfocused_queue_and_restores`

Expected: FAIL (`slash_card_open` still false while queue is Some).

- [ ] **Step 3: Implement yield/restore, slash gating, click-to-focus, permission restore**

Update `open_queue_closes_copy_status_model_rename`: opening status still hides the **painted** queue (yielded). After Esc on status, queue returns Unfocused — change the assertions that expect `queue.is_none()` after opening status to `!queue_painted()`, and add restore-on-close coverage via `open_status_yields_queue_and_restore_on_close`.

- [ ] **Step 4: Run tests**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib slash_yields_unfocused_queue_and_restores`

Expected: PASS.

Then: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib open_status_yields_queue_and_restore_on_close`

Expected: PASS.

Then: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib queue_pane`

Expected: PASS.

Then: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib null_view_queue_pane_is_not_hosted`

Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/overlays/mod.rs crates/nanobuild/src/tui/app.rs
git commit -m "feat(tui): yield the queue card to slash and other overlays"
```

---

## Spec coverage

| Spec | Task |
| --- | --- |
| §2 Hidden / Unfocused / Focused + `modal_overlay_open` | 1 |
| §3.1–3.4 auto-show, select last, empty hide, Esc reset edge | 2, 3 |
| §3.5 / §5 yield and restore | 4 |
| §3 permission does not steal card | 2 (`card_slot_occupied`) + 4 restore |
| §4 focus table, Send now only focused, footer, no Ctrl-; | 1, 3 |
| §4 click row focuses; unfocused outside click | 4 |
| §4 Down last row unfocuses | 3 |
| §6 NullView | 4 (existing test) |
| §7 listed tests | 1–4 |

## Out of scope

Routing, echo, steer leases, Grok dock, Ctrl-;, Send now tutorial toast, transcript preview strip.
