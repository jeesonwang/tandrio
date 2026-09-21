# Toast kind colors and streaming cursor Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Color TUI toasts by call-site kind (and refresh permission-mode copy), and paint a light same-hue breathing caret at the end of a live Responding assistant line without adding a row.

**Architecture:** `ToastKind` rides on `SessionView::toast`. After `truncate_cols`, `paint_toast` is one foreground span. Permission helpers return copy plus kind (ON matches footer red/gold; OFF/Default are Info purple). Assistant gets `live` like Thought. `painted_assistant` either appends a 1-col `StreamingCursor` space or tags the last grapheme `StreamingTail` — never a new `PaintedLine`. `paint_entry_line` pulses from `TurnStatus::animation_tick` only while `streaming_reply_active()`.

**Tech Stack:** Rust, ratatui `Line`/`Span`/`Paragraph`, existing `rgb` / `blend_channel` / `BRANCH` / `FAILED` / `WRITING` / `RUNNING` / `BACKGROUND` / `FG`. No new crates.

**Spec:** [2026-09-21-tui-toast-kind-and-streaming-cursor-design.md](../specs/2026-09-21-tui-toast-kind-and-streaming-cursor-design.md). Read it before coding.

## Global Constraints

- Spec: `docs/superpowers/specs/2026-09-21-tui-toast-kind-and-streaming-cursor-design.md`
- Toast: whole-line fg, no BOLD, no bg, no extra glyph column, TTL/layout/`allocate_screen` unchanged.
- `Info` → `BRANCH` `#C4B5FD`. `Danger` → `FAILED` `#F85149`. `Permission` → `WRITING` `#E3B341`.
- Permission copy (U+26A0 / U+2713): ON always-approve `Danger`; ON accept-edits `Permission`; OFF and Default `Info`. Never `auto-approve`. Dump/NullView still `system(..., Info|Error)` — do not add `SystemKind` variants.
- Cursor: no extra `PaintedLine`; do not wrap live text at `width-1`. Padding cell = bg wash only (`fg = FG`). Full line = last grapheme fg only. 15-tick cosine, tick 0 = trough. Peak 55% `BACKGROUND→RUNNING`, trough 15%.
- Visible status must be `Responding…` (`TurnStatus::streaming_reply_active`) to pulse. Thought / tools / composer / history assistants stay unchanged.
- Do not change footer permission-word colors, Shift+Tab order, `permission_label`, status-line sweep, queue list, or actor.
- One cargo invocation per step, at most one TESTNAME (shared prefix allowed). `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target`. `--offline`. `cargo test -p nanobuild --lib -- <filter>` (never `--bin nanobuild`, never `--workspace`).
- Stage explicit paths. Commit `<type>: <description>`. No co-author trailer. Do not stage leftover compaction or unrelated queue spec/plan files.
- rustc 1.85: type closures that would hit E0282; name lifetimes on returned spans if E0106.

## File map

| File | Responsibility |
| --- | --- |
| `crates/nanobuild/src/ui/snapshots.rs` | `ToastKind` next to `SystemKind` |
| `crates/nanobuild/src/ui/session_view.rs` | `toast(..., kind: ToastKind)` |
| `crates/nanobuild/src/tui/mod.rs` | Re-export `ToastKind`; `NullView::toast` |
| `crates/nanobuild/src/tui/app.rs` | `Toast.kind`, `paint_toast`, `draw_at`, `paint_entry_line` pulse, call sites, tests |
| `crates/nanobuild/src/tui/render.rs` | Notice copy, `permission_*_kind`, `painted_assistant` caret |
| `crates/nanobuild/src/tui/markdown.rs` | `SpanRole::StreamingCursor` / `StreamingTail` |
| `crates/nanobuild/src/tui/transcript.rs` | `Assistant.live`, `finish_assistant` |
| `crates/nanobuild/src/tui/turn_status.rs` | `animation_tick()`, `streaming_reply_active()` |
| `crates/nanobuild/src/session_ui/overlay_build.rs` | `ephemeral_info` kind; `model_notice` Danger; `notify_user` map |
| `crates/nanobuild/src/session_ui/commands.rs` | Permission + `/steer` kinds |
| `crates/nanobuild/src/session_ui/input.rs` | Cycle kind + busy/rewind Danger |
| `crates/nanobuild/src/session_ui/mod.rs` | `ModelProbe::toast`; notice tests |
| `crates/nanobuild/src/session_ui_tests.rs` | `RecordingView::toast`; slash/Shift+Tab copy |
| `crates/nanobuild/src/extensions_e2e_tests.rs` | `CaptureView::toast` |

Task order: 1 → 2 → 3 → 4 → 5 → 6. Do not start a task until the previous is committed.

---

### Task 1: `ToastKind` + `paint_toast`

**Files:**
- Modify: `crates/nanobuild/src/ui/snapshots.rs`
- Modify: `crates/nanobuild/src/tui/mod.rs` (re-export only)
- Modify: `crates/nanobuild/src/tui/app.rs`

**Interfaces:**
- Consumes: `rgb`, `BRANCH`, `FAILED`, `WRITING`
- Produces:

```rust
pub enum ToastKind { Info, Danger, Permission }

fn paint_toast(text: &str, kind: ToastKind) -> Line<'static>
```

Do **not** change `SessionView::toast` or `draw_at` yet.

- [ ] **Step 1: Add the enum** in `snapshots.rs` immediately after `SystemKind`:

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastKind {
    Info,
    Danger,
    Permission,
}
```

In `crates/nanobuild/src/tui/mod.rs` change `pub use crate::ui::{SessionView, SystemKind};` to also export `ToastKind`. Add `ToastKind` to `app.rs` `use super::{ ... SystemKind, ...}` (same list as `SystemKind`).

- [ ] **Step 2: Write the failing tests** in `app.rs` `mod tests`, immediately before `paint_footer_always_approve_uses_failed`. Reuse `assert_fg_only` / `span_containing`.

```rust
    #[test]
    fn paint_toast_info_uses_branch() {
        let line = paint_toast("Copied selection", ToastKind::Info);
        assert_eq!(line.spans.len(), 1);
        assert_eq!(line.spans[0].content.as_ref(), "Copied selection");
        assert_fg_only(&line.spans[0], BRANCH);
    }

    #[test]
    fn paint_toast_danger_uses_failed() {
        let line = paint_toast("rewind cannot be stopped", ToastKind::Danger);
        assert_eq!(line.spans.len(), 1);
        assert_fg_only(&line.spans[0], FAILED);
    }

    #[test]
    fn paint_toast_always_approve_on_uses_failed() {
        let line = paint_toast(
            "\u{26A0} Always-approve ON: all tool actions auto-run",
            ToastKind::Danger,
        );
        assert_fg_only(span_containing(&line, "Always-approve"), FAILED);
        assert_fg_only(&line.spans[0], FAILED);
    }

    #[test]
    fn paint_toast_accept_edits_on_uses_writing() {
        let line = paint_toast(
            "\u{26A0} Accept-edits ON: file edits auto-run",
            ToastKind::Permission,
        );
        assert_eq!(line.spans.len(), 1);
        assert_fg_only(&line.spans[0], WRITING);
    }

    #[test]
    fn paint_toast_permission_off_uses_branch() {
        let line = paint_toast("\u{2713} Always-approve: off", ToastKind::Info);
        assert_eq!(line.spans.len(), 1);
        assert_fg_only(&line.spans[0], BRANCH);
    }

    #[test]
    fn paint_toast_truncated_keeps_kind() {
        let line = paint_toast("\u{26A0} Always-appr\u{2026}", ToastKind::Danger);
        assert_eq!(line.spans.len(), 1);
        assert_fg_only(&line.spans[0], FAILED);
        assert_eq!(line.spans[0].content.as_ref(), "\u{26A0} Always-appr\u{2026}");
    }
```

- [ ] **Step 3: Run one test and confirm it fails**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline paint_toast_info_uses_branch
```

Expected: compile error `cannot find function paint_toast`. Do not stub a DIM paint.

- [ ] **Step 4: Implement `paint_toast`** immediately after `paint_footer` (same `rgb` helper):

```rust
fn paint_toast(text: &str, kind: ToastKind) -> Line<'static> {
    let color = match kind {
        ToastKind::Info => BRANCH,
        ToastKind::Danger => FAILED,
        ToastKind::Permission => WRITING,
    };
    Line::from(Span::styled(
        text.to_string(),
        Style::default().fg(rgb(color)),
    ))
}
```

- [ ] **Step 5: Run the six new tests** (shared prefix)

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline paint_toast_
```

Expected: 6 passed.

- [ ] **Step 6: Commit**

```bash
git add crates/nanobuild/src/ui/snapshots.rs crates/nanobuild/src/tui/mod.rs crates/nanobuild/src/tui/app.rs
git commit -m "feat: add paint_toast by ToastKind"
```

---

### Task 2: Wire toast kind through `SessionView` and `draw_at`

**Files:**
- Modify: `crates/nanobuild/src/ui/session_view.rs`
- Modify: `crates/nanobuild/src/tui/app.rs`
- Modify: `crates/nanobuild/src/tui/mod.rs`
- Modify: `crates/nanobuild/src/tui/render.rs` (kind helpers only; **do not** change notice strings yet)
- Modify: `crates/nanobuild/src/session_ui/overlay_build.rs`
- Modify: `crates/nanobuild/src/session_ui/commands.rs`
- Modify: `crates/nanobuild/src/session_ui/input.rs`
- Modify: `crates/nanobuild/src/session_ui/mod.rs`
- Modify: `crates/nanobuild/src/session_ui_tests.rs`
- Modify: `crates/nanobuild/src/extensions_e2e_tests.rs`

**Interfaces:**
- Consumes: `paint_toast`, `ToastKind`
- Produces:

```rust
fn toast(&mut self, text: &str, duration: Duration, kind: ToastKind);
pub fn permission_toggle_kind(always_approve: bool, on: bool) -> ToastKind
pub fn permission_cycle_kind(bypass: bool, accept_edits: bool) -> ToastKind
pub(crate) fn ephemeral_info(view: &mut dyn SessionView, text: &str, kind: ToastKind)
```

- [ ] **Step 1: Write the failing draw test** in `app.rs` `mod tests`, immediately after the `paint_toast_*` block. `fg_of_text` / `find_row` already exist.

```rust
    #[test]
    fn toast_paints_kind_colors() {
        let mut v = TuiView::headless_for_test(80, 24);

        v.toast("Copied selection", Duration::from_secs(2), ToastKind::Info);
        v.draw().unwrap();
        let y = find_row(&v, "Copied selection").expect("info toast");
        assert_eq!(fg_of_text(&v, y, "Copied selection"), rgb(BRANCH));

        v.toast(
            "rewind cannot be stopped",
            Duration::from_secs(2),
            ToastKind::Danger,
        );
        v.draw().unwrap();
        let y = find_row(&v, "rewind cannot be stopped").expect("danger toast");
        assert_eq!(fg_of_text(&v, y, "rewind cannot be stopped"), rgb(FAILED));

        v.toast(
            "\u{26A0} Accept-edits ON: file edits auto-run",
            Duration::from_secs(2),
            ToastKind::Permission,
        );
        v.draw().unwrap();
        let y = find_row(&v, "Accept-edits").expect("permission toast");
        assert_eq!(fg_of_text(&v, y, "Accept-edits"), rgb(WRITING));

        v.apply_event(&SessionEvent::Notice {
            text: "skipped binary: bin.dat".into(),
        });
        v.draw().unwrap();
        let y = find_row(&v, "skipped binary: bin.dat").expect("notice toast");
        assert_eq!(fg_of_text(&v, y, "skipped binary: bin.dat"), rgb(BRANCH));

        v.toast(
            "\u{26A0} Always-approve ON: all tool actions auto-run",
            Duration::from_secs(2),
            ToastKind::Danger,
        );
        v.draw().unwrap();
        let y = find_row(&v, "Always-approve ON").expect("always-approve on");
        assert_eq!(fg_of_text(&v, y, "Always-approve ON"), rgb(FAILED));

        v.toast(
            "\u{2713} Always-approve: off",
            Duration::from_secs(2),
            ToastKind::Info,
        );
        v.draw().unwrap();
        let y = find_row(&v, "Always-approve: off").expect("always-approve off");
        assert_eq!(fg_of_text(&v, y, "Always-approve: off"), rgb(BRANCH));
    }
```

- [ ] **Step 2: Run the test and confirm it fails to compile**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline toast_paints_kind_colors
```

Expected: E0061 extra/missing argument on `toast` (still `(text, duration)`).

- [ ] **Step 3: Change the trait and struct**

`session_view.rs`: import `ToastKind` next to `SystemKind`. Signature:

```rust
fn toast(&mut self, text: &str, duration: Duration, kind: ToastKind);
```

`app.rs` `Toast`:

```rust
pub(crate) struct Toast {
    text: String,
    until: Instant,
    kind: ToastKind,
}
```

`TuiView::toast`:

```rust
fn toast(&mut self, text: &str, duration: Duration, kind: ToastKind) {
    self.toast = Some(Toast {
        text: text.to_string(),
        until: Instant::now() + duration,
        kind,
    });
    self.dirty = true;
}
```

`draw_at` replace the DIM toast `Line` with:

```rust
        let toast_line = self.toast.as_ref().map(|toast| {
            paint_toast(&truncate_cols(&toast.text, width), toast.kind)
        });
```

`apply_event` Notice arm: `self.toast(text, Duration::from_secs(2), ToastKind::Info);`

`NullView`, `RecordingView`, `ModelProbe`, `CaptureView`: add the `kind` parameter (ignore it except forwarding). `ModelProbe` / `RecordingView` still push `text` only.

- [ ] **Step 4: Kind helpers** in `render.rs` next to `permission_cycle_notice`. Re-export is already `pub use render::*` from `tui/mod.rs`.

```rust
pub fn permission_toggle_kind(always_approve: bool, on: bool) -> ToastKind {
    match (always_approve, on) {
        (true, true) => ToastKind::Danger,
        (false, true) => ToastKind::Permission,
        (_, false) => ToastKind::Info,
    }
}

pub fn permission_cycle_kind(bypass: bool, accept_edits: bool) -> ToastKind {
    match permission_label(bypass, accept_edits) {
        "always-approve" => ToastKind::Danger,
        "accept-edits" => ToastKind::Permission,
        _ => ToastKind::Info,
    }
}
```

Import `ToastKind` in `render.rs` (add to the `super::{..., SystemKind, ...}` list).

- [ ] **Step 5: Update every `toast(` / `ephemeral_info(` call** so the crate compiles. Kind table:

| Kind | Copy / helper |
| --- | --- |
| `Danger` | `session operation in progress`, `delete already in progress`, `rewind cannot be stopped`, `Clipboard unavailable`, `Clipboard timeout`, `model_notice` |
| `Info` | Esc hints, `Copied selection` / `Copied assistant reply`, `file list truncated`, `session deleted`, `already on this session`, `queue empty`, `renamed` / `title reset`, `rewound`, `replaced draft`, `queued prompt is no longer in the queue`, `no assistant reply to copy`, `/steer` on/off, mcp/skills progress+success, existing `app.rs` tests that only check visibility |
| mapped | `notify_user`: `SystemKind::Error` → `Danger`, `Info` → `Info` |
| helpers | `/always-approve` `/accept-edits` → `permission_toggle_notice` + `permission_toggle_kind`; Shift+Tab → `permission_cycle_notice` + `permission_cycle_kind` |

`ephemeral_info`:

```rust
pub(crate) fn ephemeral_info(view: &mut dyn SessionView, text: &str, kind: ToastKind) {
    if view.hosts_overlays() {
        view.toast(text, Duration::from_secs(2), kind);
    } else {
        view.system(text, SystemKind::Info);
    }
}
```

Dump path stays `SystemKind::Info` even when TUI kind is `Danger` (spec). `model_notice` TUI branch uses `ToastKind::Danger`.

Existing `app.rs` tests that call `v.toast("...", Duration::from_secs(2))` add `ToastKind::Info` except `rewind cannot be stopped` visibility tests which use `Danger` (same copy, still visible).

Do **not** change `permission_toggle_notice` / `permission_cycle_notice` strings in this task.

- [ ] **Step 6: Run the draw test**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline toast_paints_kind_colors
```

Expected: PASS

- [ ] **Step 7: Run idle toast TTL**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline toast_renders_when_idle_and_expires_on_tick
```

Expected: PASS

- [ ] **Step 8: Commit**

```bash
git add crates/nanobuild/src/ui/session_view.rs crates/nanobuild/src/tui/app.rs crates/nanobuild/src/tui/mod.rs crates/nanobuild/src/tui/render.rs crates/nanobuild/src/session_ui/overlay_build.rs crates/nanobuild/src/session_ui/commands.rs crates/nanobuild/src/session_ui/input.rs crates/nanobuild/src/session_ui/mod.rs crates/nanobuild/src/session_ui_tests.rs crates/nanobuild/src/extensions_e2e_tests.rs
git commit -m "feat: color TUI toasts by ToastKind"
```

---

### Task 3: Permission toast copy

**Files:**
- Modify: `crates/nanobuild/src/tui/render.rs`
- Modify: `crates/nanobuild/src/session_ui/mod.rs`
- Modify: `crates/nanobuild/src/session_ui_tests.rs`

**Interfaces:**
- Consumes: `permission_toggle_kind` / `permission_cycle_kind` from Task 2
- Produces: notice strings from spec §4

- [ ] **Step 1: Point the existing string assertions at the new copy** (tests fail first).

In `render.rs` `footer_queued_and_modes` (the block that currently expects `"always-approve on · skip all prompts"` etc.):

```rust
        assert_eq!(
            permission_toggle_notice(true, true),
            "\u{26A0} Always-approve ON: all tool actions auto-run"
        );
        assert_eq!(
            permission_toggle_notice(true, false),
            "\u{2713} Always-approve: off"
        );
        assert_eq!(
            permission_toggle_notice(false, true),
            "\u{26A0} Accept-edits ON: file edits auto-run"
        );
        assert_eq!(
            permission_toggle_notice(false, false),
            "\u{2713} Accept-edits: off"
        );
        assert!(
            !permission_toggle_notice(true, true).contains("auto-approve"),
            "scrollback/toast copy must use always-approve, not auto-approve"
        );
        assert_eq!(
            permission_toggle_kind(true, true),
            ToastKind::Danger
        );
        assert_eq!(
            permission_toggle_kind(false, true),
            ToastKind::Permission
        );
        assert_eq!(
            permission_toggle_kind(true, false),
            ToastKind::Info
        );
        assert_eq!(
            permission_cycle_notice(false, true),
            "\u{26A0} Accept-edits ON: file edits auto-run"
        );
        assert_eq!(
            permission_cycle_notice(true, false),
            "\u{26A0} Always-approve ON: all tool actions auto-run"
        );
        assert_eq!(
            permission_cycle_notice(false, false),
            "\u{2713} Permission mode: Default"
        );
        assert_eq!(
            permission_cycle_kind(false, false),
            ToastKind::Info
        );
```

Keep the `cycle_permission_mode` asserts in that test unchanged.

`permission_toggle_toasts_in_tui_and_dumps_without_auto_approve`: hosted toasts / dump systems become the five new sentences (ON always-approve, OFF always-approve, ON accept-edits, OFF accept-edits; dump pair ON always-approve + OFF accept-edits). Add `permission_toggle_kind(...)` as the third `ephemeral_info` argument (already required since Task 2).

`slash_permission_modes_notice_uses_always_approve_not_auto_approve`: `wait_for_recorded` the new ON/OFF strings.

`shift_tab_cycle_notices_land_on_each_mode`: accept-edits ON, always-approve ON, then `"\u{2713} Permission mode: Default"`.

- [ ] **Step 2: Run one test and confirm it fails**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline footer_queued_and_modes
```

Expected: FAIL on `permission_toggle_notice(true, true)` string mismatch.

- [ ] **Step 3: Replace the notice bodies**

```rust
pub fn permission_toggle_notice(always_approve: bool, on: bool) -> &'static str {
    match (always_approve, on) {
        (true, true) => "\u{26A0} Always-approve ON: all tool actions auto-run",
        (true, false) => "\u{2713} Always-approve: off",
        (false, true) => "\u{26A0} Accept-edits ON: file edits auto-run",
        (false, false) => "\u{2713} Accept-edits: off",
    }
}

pub fn permission_cycle_notice(bypass: bool, accept_edits: bool) -> &'static str {
    match permission_label(bypass, accept_edits) {
        "always-approve" => permission_toggle_notice(true, true),
        "accept-edits" => permission_toggle_notice(false, true),
        _ => "\u{2713} Permission mode: Default",
    }
}
```

Do not change `permission_label` or Shift+Tab order.

- [ ] **Step 4: Run the render notice test**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline footer_queued_and_modes
```

Expected: PASS

- [ ] **Step 5: Run the hosted/dump notice test**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline permission_toggle_toasts_in_tui_and_dumps_without_auto_approve
```

Expected: PASS

- [ ] **Step 6: Run slash toggle copy**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline slash_permission_modes_notice_uses_always_approve_not_auto_approve
```

Expected: PASS

- [ ] **Step 7: Run Shift+Tab cycle copy**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline shift_tab_cycle_notices_land_on_each_mode
```

Expected: PASS

- [ ] **Step 8: Commit**

```bash
git add crates/nanobuild/src/tui/render.rs crates/nanobuild/src/session_ui/mod.rs crates/nanobuild/src/session_ui_tests.rs
git commit -m "feat: refresh permission-mode toast copy"
```

---

### Task 4: `Assistant.live` + `finish_assistant`

**Files:**
- Modify: `crates/nanobuild/src/tui/transcript.rs`

**Interfaces:**
- Consumes: existing `finish_thought` call sites
- Produces: `TranscriptEntry::Assistant { live: bool, .. }`, `finish_assistant(&mut self)`

- [ ] **Step 1: Write the failing tests** in `transcript.rs` `mod tests`, immediately after `text_deltas_merge_then_tool_opens_new_assistant`.

```rust
    #[test]
    fn assistant_live_after_text_delta() {
        let mut t = TranscriptModel::default();
        t.apply_event(&SessionEvent::TextDelta { text: "Hi".into() }, now(), tick());
        match &t.entries()[0] {
            TranscriptEntry::Assistant { text, live: true, .. } => assert_eq!(text, "Hi"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn assistant_live_clears_on_turn_ended() {
        let mut t = TranscriptModel::default();
        t.apply_event(&SessionEvent::TextDelta { text: "Hi".into() }, now(), tick());
        t.apply_event(
            &SessionEvent::TurnEnded {
                prompt_id: "1".into(),
                outcome: TurnOutcome::Completed {
                    final_text: "Hi".into(),
                },
            },
            now(),
            tick(),
        );
        let assistant = t
            .entries()
            .iter()
            .find(|e| matches!(e, TranscriptEntry::Assistant { .. }))
            .expect("assistant");
        match assistant {
            TranscriptEntry::Assistant { live: false, .. } => {}
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn assistant_live_clears_when_thought_starts() {
        let mut t = TranscriptModel::default();
        t.apply_event(&SessionEvent::TextDelta { text: "Hi".into() }, now(), tick());
        t.apply_event(
            &SessionEvent::ReasoningDelta {
                text: "plan".into(),
            },
            now(),
            tick(),
        );
        match &t.entries()[0] {
            TranscriptEntry::Assistant { live: false, .. } => {}
            other => panic!("{other:?}"),
        }
        match &t.entries()[1] {
            TranscriptEntry::Thought { live: true, .. } => {}
            other => panic!("{other:?}"),
        }
    }
```

Also extend `text_deltas_merge_then_tool_opens_new_assistant`: first assistant `live == false` after the tool, third entry `live == true`.

- [ ] **Step 2: Run one test and confirm it fails**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline assistant_live_after_text_delta
```

Expected: compile error on `live:` (field does not exist). Do not add `live` without wiring `finish_assistant`.

- [ ] **Step 3: Add `live` and `finish_assistant`**

On the enum:

```rust
    Assistant {
        id: EntryId,
        text: String,
        time: Option<String>,
        live: bool,
    },
```

`append_assistant`: merge path leaves `live = true`; new entry `live: true`. `replace_items` history: `live: false`.

```rust
    fn finish_assistant(&mut self) {
        let mut finished = false;
        for entry in self.entries.iter_mut().rev() {
            if let TranscriptEntry::Assistant { live, .. } = entry {
                if *live {
                    *live = false;
                    finished = true;
                    break;
                }
            }
        }
        if finished {
            self.bump_revision();
        }
    }
```

Call `self.finish_assistant();` together with `finish_thought`:

- `ReasoningDelta`: **before** `ensure_live_thought`
- `ToolCallPrepared` / `ToolStarted`: next to `finish_thought`
- `TurnEnded`: next to `finish_thought`

Any other `Assistant { ... }` struct literal in this file gets `live: false`.

- [ ] **Step 4: Run the three new tests** (shared prefix)

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline assistant_live_
```

Expected: 3 passed.

- [ ] **Step 5: Run the merge/tool test**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline text_deltas_merge_then_tool_opens_new_assistant
```

Expected: PASS

- [ ] **Step 6: Commit**

```bash
git add crates/nanobuild/src/tui/transcript.rs
git commit -m "feat: track live streaming Assistant entries"
```

---

### Task 5: Insert `StreamingCursor` / `StreamingTail` (no extra line)

**Files:**
- Modify: `crates/nanobuild/src/tui/markdown.rs`
- Modify: `crates/nanobuild/src/tui/render.rs`
- Modify: `crates/nanobuild/src/tui/app.rs` (`compose_body_style` catch-all only)

**Interfaces:**
- Consumes: `Assistant.live` from Task 4
- Produces: `SpanRole::StreamingCursor`, `SpanRole::StreamingTail`; `painted_assistant(..., live: bool)`

- [ ] **Step 1: Add the roles** at the end of `SpanRole` in `markdown.rs`:

```rust
    StreamingCursor,
    StreamingTail,
```

In `compose_body_style` (`app.rs`), add both to the existing no-op arm with `Plain` / `ToolIndicator` so the crate compiles. Do **not** pulse yet.

- [ ] **Step 2: Write the failing render tests** in `render.rs` `mod tests` (same module as `timestamps_require_forty_paint_columns`). Use `TranscriptModel` + `apply_event` so `live` is set for real.

```rust
    fn live_assistant(text: &str) -> TranscriptEntry {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::TextDelta {
                text: text.into(),
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        t.entries()[0].clone()
    }

    fn finished_assistant(text: &str) -> TranscriptEntry {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::TextDelta {
                text: text.into(),
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        t.apply_event(
            &SessionEvent::TurnEnded {
                prompt_id: "1".into(),
                outcome: shell::TurnOutcome::Completed {
                    final_text: text.into(),
                },
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        t.entries()
            .iter()
            .find(|e| matches!(e, TranscriptEntry::Assistant { .. }))
            .expect("assistant")
            .clone()
    }

    #[test]
    fn live_assistant_appends_streaming_cursor_span() {
        let live = render_entry_painted(&live_assistant("Hi"), 80);
        let dead = render_entry_painted(&finished_assistant("Hi"), 80);
        assert_eq!(live.len(), dead.len(), "must not add a PaintedLine: {live:?}");
        let last = live.last().expect("line");
        let span = last.spans.last().expect("cursor span");
        assert_eq!(span.text, " ");
        assert_eq!(span.style.role, SpanRole::StreamingCursor);
        assert_eq!(span.source_range, None);
    }

    #[test]
    fn finished_assistant_has_no_streaming_cursor() {
        let dead = render_entry_painted(&finished_assistant("Hi"), 80);
        for line in &dead {
            assert!(
                line.spans.iter().all(|s| !matches!(
                    s.style.role,
                    SpanRole::StreamingCursor | SpanRole::StreamingTail
                )),
                "{line:?}"
            );
        }
    }

    #[test]
    fn live_assistant_full_width_pulses_last_grapheme() {
        let text = "xxxxxxxxxxxxxxxxxxxx";
        let width = 20;
        let live = render_entry_painted(&live_assistant(text), width);
        let dead = render_entry_painted(&finished_assistant(text), width);
        assert_eq!(live.len(), dead.len(), "full width must not wrap a caret row");
        let last = live.last().expect("line");
        let span = last.spans.last().expect("tail");
        assert_eq!(span.text, "x");
        assert_eq!(span.style.role, SpanRole::StreamingTail);
        assert!(span.source_range.is_some(), "{span:?}");
    }

    #[test]
    fn live_assistant_cursor_leaves_timestamp() {
        let live = render_entry_painted(&live_assistant("Hi"), 80);
        assert!(live[0].timestamp.is_some(), "wide paint keeps timestamp");
        assert!(
            live[0]
                .spans
                .iter()
                .all(|s| s.style.role != SpanRole::StreamingTail
                    || s.text != live[0].timestamp.as_deref().unwrap_or("")),
            "tail must not be the timestamp: {:?}",
            live[0]
        );
        let cursor = live[0]
            .spans
            .iter()
            .find(|s| s.style.role == SpanRole::StreamingCursor)
            .expect("cursor in content");
        assert_eq!(cursor.text, " ");
    }
```

If width 20 + `time: Some` still shows a timestamp (`width >= 40` is the gate; 20 does not), full-width uses wrap_w = 20. `"xxxxxxxxxxxxxxxxxxxx"` is 20 ASCII cols. If markdown wrap splits it, bump the fixture to whatever `dead.last()` content width equals `width` (plain x's, no spaces).

- [ ] **Step 3: Run one test and confirm it fails**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline live_assistant_appends_streaming_cursor_span
```

Expected: FAIL — last span is not `StreamingCursor`.

- [ ] **Step 4: Implement insert** in `render.rs`. Change the Assistant arm:

```rust
        TranscriptEntry::Assistant {
            text,
            time,
            live,
            ..
        } => painted_assistant(text, time.as_deref(), width, *live),
```

```rust
fn line_content_cols(line: &PaintedLine) -> usize {
    line.spans
        .iter()
        .map(|s| UnicodeWidthStr::width(s.text.as_str()))
        .sum()
}

fn streaming_cursor_span() -> PaintedSpan {
    PaintedSpan {
        text: " ".into(),
        style: SpanStyle {
            role: SpanRole::StreamingCursor,
            ..SpanStyle::default()
        },
        source_range: None,
    }
}

fn attach_streaming_caret(lines: &mut Vec<PaintedLine>, budget: usize) {
    if lines.is_empty() {
        lines.push(painted_line(vec![streaming_cursor_span()], LineStyle::Plain));
        return;
    }
    let last = lines.last_mut().unwrap();
    if line_content_cols(last) < budget {
        last.spans.push(streaming_cursor_span());
        return;
    }
    split_last_grapheme_as_tail(last);
}

fn split_last_grapheme_as_tail(line: &mut PaintedLine) {
    while line
        .spans
        .last()
        .is_some_and(|s| s.text.is_empty())
    {
        line.spans.pop();
    }
    let Some(span) = line.spans.pop() else {
        line.spans.push(streaming_cursor_span());
        return;
    };
    let mut graphemes: Vec<&str> = span.text.graphemes(true).collect();
    let Some(last) = graphemes.pop() else {
        line.spans.push(streaming_cursor_span());
        return;
    };
    let prefix_len: usize = graphemes.iter().map(|g| g.len()).sum();
    if !graphemes.is_empty() {
        let prefix = span.text[..prefix_len].to_string();
        let prefix_range = span.source_range.as_ref().map(|r| r.start..r.start + prefix_len as u64);
        line.spans.push(PaintedSpan {
            text: prefix,
            style: span.style,
            source_range: prefix_range,
        });
    }
    let tail_range = span.source_range.as_ref().map(|r| {
        let start = r.start + prefix_len as u64;
        start..r.end
    });
    line.spans.push(PaintedSpan {
        text: last.to_string(),
        style: SpanStyle {
            role: SpanRole::StreamingTail,
            ..span.style
        },
        source_range: tail_range,
    });
}

fn painted_assistant(text: &str, time: Option<&str>, width: usize, live: bool) -> Vec<PaintedLine> {
    let show_time = width >= 40 && time.is_some();
    let wrap_w = if show_time {
        content_width(width)
    } else {
        width
    };
    let mut lines: Vec<PaintedLine> = Vec::new();
    for row in parse_markdown_lines(text) {
        let line_style = if row.heading {
            LineStyle::Heading
        } else {
            LineStyle::Plain
        };
        lines.extend(wrap_span_rows(&row.spans, wrap_w, line_style, true));
    }
    if live {
        attach_streaming_caret(&mut lines, wrap_w);
    }
    if show_time {
        if let Some(stamp) = time {
            apply_timestamp(&mut lines, stamp, wrap_w);
        }
    }
    lines
}
```

Attach **before** `apply_timestamp` so timestamp padding is not “content”. Never push a new line when the last line is full. `unicode_segmentation` is already imported in `render.rs`.

- [ ] **Step 5: Run the four insert tests** (shared prefix)

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline live_assistant_
```

Expected: 3 passed (`live_assistant_appends_*`, `live_assistant_full_width_*`, `live_assistant_cursor_*`).

- [ ] **Step 6: Run the finished-entry test**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline finished_assistant_has_no_streaming_cursor
```

Expected: PASS

- [ ] **Step 7: Commit**

```bash
git add crates/nanobuild/src/tui/markdown.rs crates/nanobuild/src/tui/render.rs crates/nanobuild/src/tui/app.rs
git commit -m "feat: reserve streaming caret on live assistant lines"
```

---

### Task 6: Pulse the caret from `TurnStatus`

**Files:**
- Modify: `crates/nanobuild/src/tui/turn_status.rs`
- Modify: `crates/nanobuild/src/tui/app.rs`

**Interfaces:**
- Consumes: `SpanRole::StreamingCursor` / `StreamingTail`, existing `blend_channel` in `app.rs`
- Produces:

```rust
impl TurnStatus {
    pub(crate) fn animation_tick(&self) -> u64
    pub(crate) fn streaming_reply_active(&self) -> bool
}
fn cursor_pulse_intensity(status_tick: u64) -> u64
fn cursor_pulse_bg(status_tick: u64) -> Color
fn paint_entry_line(..., animation_tick: u64, status_tick: u64, streaming_reply: bool, selected: bool)
```

- [ ] **Step 1: Write the failing pulse + draw tests** in `app.rs` `mod tests`, next to `toast_paints_kind_colors`.

```rust
    fn cursor_cell_after(v: &TuiView, needle: &str) -> (Color, Color) {
        let y = find_row(v, needle).expect(needle);
        let buf = v.test_backend().buffer();
        let mut assembled = String::new();
        let mut starts = Vec::new();
        for x in 0..buf.area().width {
            let symbol = buf[(x, y)].symbol();
            if symbol.is_empty() {
                continue;
            }
            starts.push((assembled.len(), x));
            assembled.push_str(symbol);
        }
        let byte_at = assembled.find(needle).expect(needle) + needle.len();
        let x = starts
            .iter()
            .find(|(start, _)| *start == byte_at)
            .map(|(_, x)| *x)
            .expect("column after needle");
        (buf[(x, y)].fg, buf[(x, y)].bg)
    }

    #[test]
    fn streaming_cursor_pulse_peaks_at_half_period() {
        let trough = (
            blend_channel(BACKGROUND.0, RUNNING.0, 15, 100),
            blend_channel(BACKGROUND.1, RUNNING.1, 15, 100),
            blend_channel(BACKGROUND.2, RUNNING.2, 15, 100),
        );
        assert_eq!(cursor_pulse_bg(0), rgb(trough));
        let peak = (
            blend_channel(BACKGROUND.0, RUNNING.0, 55, 100),
            blend_channel(BACKGROUND.1, RUNNING.1, 55, 100),
            blend_channel(BACKGROUND.2, RUNNING.2, 55, 100),
        );
        let at_eight = cursor_pulse_bg(8);
        let dist_peak = {
            let Color::Rgb(r, g, b) = at_eight else {
                panic!("{at_eight:?}")
            };
            (r as i32 - peak.0 as i32).abs()
                + (g as i32 - peak.1 as i32).abs()
                + (b as i32 - peak.2 as i32).abs()
        };
        let dist_trough = {
            let Color::Rgb(r, g, b) = at_eight else {
                panic!("{at_eight:?}")
            };
            (r as i32 - trough.0 as i32).abs()
                + (g as i32 - trough.1 as i32).abs()
                + (b as i32 - trough.2 as i32).abs()
        };
        assert!(
            dist_peak < dist_trough,
            "tick 8 should sit near the peak: {at_eight:?}"
        );
    }

    #[test]
    fn streaming_cursor_paints_while_responding() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.apply_event(&SessionEvent::TextDelta { text: "Hi".into() });
        v.draw().unwrap();
        let (fg, bg) = cursor_cell_after(&v, "Hi");
        assert_eq!(fg, rgb(FG));
        assert_ne!(bg, Color::Reset);
        assert_ne!(bg, rgb(BG_RESET.unwrap_or(BACKGROUND)));

        v.apply_event(&SessionEvent::TurnEnded {
            prompt_id: "1".into(),
            outcome: shell::TurnOutcome::Completed {
                final_text: "Hi".into(),
            },
        });
        v.draw().unwrap();
        let (fg, bg) = cursor_cell_after(&v, "Hi");
        assert_eq!(fg, rgb(FG));
        assert!(
            bg == Color::Reset || bg == rgb(BG_RESET.unwrap_or(BACKGROUND)),
            "caret bg must clear after TurnEnded: {bg:?}"
        );
    }

    #[test]
    fn thought_does_not_paint_streaming_cursor() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.apply_event(&SessionEvent::ReasoningDelta {
            text: "plan".into(),
        });
        v.draw().unwrap();
        assert!(
            find_row(&v, "Thinking").is_some() || buffer_has(&v, "Thinking"),
            "thought header should paint\n{}",
            v.test_backend()
        );
        let buf = v.test_backend().buffer();
        for y in 0..buf.area().height {
            for x in 0..buf.area().width {
                let cell = &buf[(x, y)];
                if cell.symbol() == " " {
                    assert!(
                        cell.bg == Color::Reset || cell.bg == rgb(BG_RESET.unwrap_or(BACKGROUND)),
                        "thought must not wash a caret cell at ({x},{y}): {:?}",
                        cell.bg
                    );
                }
            }
        }
    }
```

`blend_channel` is crate-private in `app.rs`; tests in the same module can call it. Import `BACKGROUND` in the `use super::{...}` list. `BG_RESET` is already imported. If `BG_RESET` is `None`, compare `Color::Reset` only.

If `cursor_cell_after` cannot find a column whose `assembled` offset equals `needle.len()` (timestamp padding), walk `starts` for the first column with `start >= byte_at`.

- [ ] **Step 2: Run one test and confirm it fails**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline streaming_cursor_pulse_peaks_at_half_period
```

Expected: compile error `cannot find function cursor_pulse_bg`.

- [ ] **Step 3: Implement pulse + TurnStatus getters**

`turn_status.rs`:

```rust
    pub(crate) fn animation_tick(&self) -> u64 {
        self.animation_tick
    }

    pub(crate) fn streaming_reply_active(&self) -> bool {
        if self.permission_started_at.is_some()
            || self.cancelling_started_at.is_some()
            || self.ui_operation.is_some()
            || self.shell_operation.is_some()
            || !self.running_tools.is_empty()
        {
            return false;
        }
        matches!(
            self.activity.as_ref().map(|a| &a.kind),
            Some(ActivityKind::Responding)
        )
    }
```

`app.rs` next to `blend_channel`:

```rust
fn cursor_pulse_intensity(status_tick: u64) -> u64 {
    let t = (status_tick % 15) as f64 / 15.0;
    let intensity = 0.5 * (1.0 - (std::f64::consts::PI * 2.0 * t).cos());
    (intensity * 256.0).round().min(256.0) as u64
}

fn cursor_pulse_bg(status_tick: u64) -> Color {
    let num = cursor_pulse_intensity(status_tick);
    let trough = (
        blend_channel(BACKGROUND.0, RUNNING.0, 15, 100),
        blend_channel(BACKGROUND.1, RUNNING.1, 15, 100),
        blend_channel(BACKGROUND.2, RUNNING.2, 15, 100),
    );
    let peak = (
        blend_channel(BACKGROUND.0, RUNNING.0, 55, 100),
        blend_channel(BACKGROUND.1, RUNNING.1, 55, 100),
        blend_channel(BACKGROUND.2, RUNNING.2, 55, 100),
    );
    Color::Rgb(
        blend_channel(trough.0, peak.0, num, 256),
        blend_channel(trough.1, peak.1, num, 256),
        blend_channel(trough.2, peak.2, num, 256),
    )
}
```

Change `paint_entry_line` to take `status_tick: u64` and `streaming_reply: bool` after `animation_tick`. Inside the span map, after `compose_style`:

```rust
            if streaming_reply && span.style.role == SpanRole::StreamingCursor {
                style = style.fg(rgb(FG)).bg(cursor_pulse_bg(status_tick));
            } else if streaming_reply && span.style.role == SpanRole::StreamingTail {
                let num = cursor_pulse_intensity(status_tick);
                let peak = (
                    blend_channel(BACKGROUND.0, RUNNING.0, 55, 100),
                    blend_channel(BACKGROUND.1, RUNNING.1, 55, 100),
                    blend_channel(BACKGROUND.2, RUNNING.2, 55, 100),
                );
                style = style.fg(Color::Rgb(
                    blend_channel(FG.0, peak.0, num, 256),
                    blend_channel(FG.1, peak.1, num, 256),
                    blend_channel(FG.2, peak.2, num, 256),
                ));
            }
```

`cursor_pulse_bg` should call the same `cursor_pulse_intensity`:

```rust
fn cursor_pulse_intensity(status_tick: u64) -> u64 {
    let t = (status_tick % 15) as f64 / 15.0;
    let intensity = 0.5 * (1.0 - (std::f64::consts::PI * 2.0 * t).cos());
    (intensity * 256.0).round().min(256.0) as u64
}
```

Tail blends `FG` toward **peak_bg** (55% RUNNING), not toward the current wash color.

`visible_transcript_lines`:

```rust
                let rendered = paint_entry_line(
                    line.clone(),
                    width,
                    self.animation_tick,
                    self.turn_status.animation_tick(),
                    self.turn_status.streaming_reply_active(),
                    selected,
                );
```

Update the other `paint_entry_line(...)` call sites in `app.rs` tests to pass `0, false` for the two new args (keep existing `animation_tick` / `selected`).

When `streaming_reply` is false, leave compose_style output (cursor space is `FG`, no bg).

- [ ] **Step 4: Run the pulse unit test**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline streaming_cursor_pulse_peaks_at_half_period
```

Expected: PASS

- [ ] **Step 5: Run the responding draw test**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline streaming_cursor_paints_while_responding
```

Expected: PASS

- [ ] **Step 6: Run the thought test**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline thought_does_not_paint_streaming_cursor
```

Expected: PASS

- [ ] **Step 7: Commit**

```bash
git add crates/nanobuild/src/tui/turn_status.rs crates/nanobuild/src/tui/app.rs
git commit -m "feat: pulse streaming caret on Responding assistant text"
```

---

## Self-review (plan vs spec)

- Toast whole-line colors, required kind, Dump `system` Info, Notice → Info: Tasks 1–2.
- Permission five strings + ON footer-aligned kinds + OFF/Default Info: Task 3 (kinds in Task 2).
- `Assistant.live` / `finish_assistant` sites: Task 4.
- No extra line; cursor space vs last grapheme; timestamp untouched: Task 5.
- 15-tick cosine, tick 0 trough, 15%/55% BACKGROUND→RUNNING, bg-only padding cell, fg-only tail, `streaming_reply_active`: Task 6.
- Footer / Shift+Tab / `permission_label` / sweep / queue / actor: never in file map as behavior changes.
