# Status-line same-hue label sweep Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Paint the one-line turn-status activity label as a same-hue brightness band that travels left to right, sharing the spinner's phase accent.

**Architecture:** TUI-only. `VisibleLine` carries an unpulsed `accent` RGB. `sweep_spans` colors each visible character along `trough`→`accent` with a cosine band driven by `animation_tick`. `line()` keeps today's truncate / right-side / spinner paint and replaces the single `DIM` label span.

**Tech Stack:** Rust, ratatui `Span`/`Style`/`Color::Rgb`, `unicode_width`, `nanobuild` lib tests in `turn_status.rs`. No new crates.

**Spec:** [2026-09-21-tui-status-label-sweep-design.md](../specs/2026-09-21-tui-status-label-sweep-design.md). Read it before coding.

## Global Constraints

- Spec: `docs/superpowers/specs/2026-09-21-tui-status-label-sweep-design.md`
- One row. Spinner (or permission `◆`) keeps today's phase color. Label sweep uses that same `accent`.
- Right side elapsed / token / `Ctrl+C stop` stays `DIM`.
- Every `line()`-visible state sweeps, including cancel, approval, compact, rewind, load/clear.
- Waiting-for-response `accent` stays `DIM` (gray band). Permission spinner stays `pulse_color`; label uses unpulsed `BRANCH`.
- Reuse `STATUS_ANIMATION_INTERVAL` (133ms) and `animation_tick`. Period 15 ticks. Tick 0: band center at the label's left edge.
- No rainbow, no two-line Working chrome, no spinner sweep, no config, no `NO_COLOR` fork, no new timer.
- Do not change copy, priority, elapsed clocks, `allocate_screen`, actor, queue list, footer, or transcript diamonds.
- One cargo invocation, at most one TESTNAME. `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target`. `--offline`. `cargo test -p nanobuild --lib -- <filter>` (library tests; never `--bin nanobuild`, never `--workspace`).
- Stage explicit paths. Commit `<type>: <description>`. No co-author trailer.

## File map

| File | Responsibility |
| --- | --- |
| `crates/nanobuild/src/tui/turn_status.rs` | `sweep_spans`, `VisibleLine.accent`, `line()` label paint, unit tests |

Task order: 1 → 2. Same file; do not start Task 2 until Task 1 is committed.

---

### Task 1: `sweep_spans`

**Files:**
- Modify: `crates/nanobuild/src/tui/turn_status.rs`

**Interfaces:**
- Consumes: `blend_channel`, `UnicodeWidthStr` / `UnicodeWidthChar`, `BACKGROUND`, `BRANCH`
- Produces:

```rust
const SWEEP_TICKS: u64 = 15;

fn sweep_spans(text: &str, accent: (u8, u8, u8), tick: u64) -> Vec<Span<'static>>;
```

Empty `text` → empty `Vec`. Otherwise one span per `char`. Column width matches `truncate_cols`. Geometry and color formulas are spec §4 (copy them; do not invent a rainbow).

- [ ] **Step 1: Write the failing tests** at the end of `turn_status.rs` `mod tests`, after the existing tests. Add helpers in that module:

```rust
    fn span_rgb(span: &Span<'_>) -> (u8, u8, u8) {
        match span.style.fg {
            Some(Color::Rgb(r, g, b)) => (r, g, b),
            other => panic!("expected rgb, got {other:?} in {span:?}"),
        }
    }

    fn dist2(a: (u8, u8, u8), b: (u8, u8, u8)) -> u32 {
        let dr = i32::from(a.0) - i32::from(b.0);
        let dg = i32::from(a.1) - i32::from(b.1);
        let db = i32::from(a.2) - i32::from(b.2);
        (dr * dr + dg * dg + db * db) as u32
    }

    fn trough(accent: (u8, u8, u8)) -> (u8, u8, u8) {
        let bg = crate::tui::BACKGROUND;
        (
            blend_channel(accent.0, bg.0, 1, 2),
            blend_channel(accent.1, bg.1, 1, 2),
            blend_channel(accent.2, bg.2, 1, 2),
        )
    }

    fn on_accent_segment(rgb: (u8, u8, u8), accent: (u8, u8, u8)) -> bool {
        let t = trough(accent);
        let channel = |p, a, b| {
            let lo = a.min(b).saturating_sub(1);
            let hi = a.max(b).saturating_add(1);
            p >= lo && p <= hi
        };
        channel(rgb.0, t.0, accent.0)
            && channel(rgb.1, t.1, accent.1)
            && channel(rgb.2, t.2, accent.2)
    }

    fn brightest_col(spans: &[Span<'_>], accent: (u8, u8, u8)) -> usize {
        let mut col = 0usize;
        let mut best_col = 0usize;
        let mut best = u32::MAX;
        for span in spans {
            let d = dist2(span_rgb(span), accent);
            if d < best {
                best = d;
                best_col = col;
            }
            col += UnicodeWidthStr::width(span.content.as_ref());
        }
        best_col
    }

    #[test]
    fn sweep_spans_tick_zero_peaks_on_the_left() {
        let spans = sweep_spans("Thinking…", BRANCH, 0);
        assert!(!spans.is_empty());
        let joined: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(joined, "Thinking…");
        assert_eq!(spans.len(), "Thinking…".chars().count());
        let first = span_rgb(&spans[0]);
        let last = span_rgb(spans.last().expect("last"));
        assert!(
            dist2(first, BRANCH) < dist2(last, BRANCH),
            "tick 0 must peak on the left: first={first:?} last={last:?}"
        );
        for span in &spans {
            let rgb = span_rgb(span);
            assert!(
                on_accent_segment(rgb, BRANCH),
                "off-segment {rgb:?} for {span:?}"
            );
        }
    }

    #[test]
    fn sweep_spans_band_moves_right() {
        let zero = sweep_spans("Thinking…", BRANCH, 0);
        let half = sweep_spans("Thinking…", BRANCH, 7);
        let c0 = brightest_col(&zero, BRANCH);
        let c7 = brightest_col(&half, BRANCH);
        assert!(
            c7 > c0,
            "band must travel right: tick0={c0} tick7={c7}"
        );
    }

    #[test]
    fn sweep_spans_empty_is_empty() {
        assert!(sweep_spans("", BRANCH, 0).is_empty());
    }

    #[test]
    fn sweep_spans_fullwidth_uses_column_centers() {
        let spans = sweep_spans("中文", BRANCH, 0);
        assert_eq!(spans.len(), 2);
        let left = span_rgb(&spans[0]);
        let right = span_rgb(&spans[1]);
        assert!(
            dist2(left, BRANCH) < dist2(right, BRANCH),
            "tick 0 must light the left fullwidth char: left={left:?} right={right:?}"
        );
        assert!(on_accent_segment(left, BRANCH));
        assert!(on_accent_segment(right, BRANCH));
    }
```

`mod tests` already has `use super::*;`. That brings in `sweep_spans` once it exists. Also import `BACKGROUND` in the parent file so `trough` compiles (`use super::{..., BACKGROUND, ...}` at the top of `turn_status.rs`). `blend_channel` is in the same module.

- [ ] **Step 2: Run one test and confirm it fails**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline sweep_spans_tick_zero_peaks_on_the_left
```

Expected: compile error `cannot find function sweep_spans` (or similar). Do not stub a rainbow.

- [ ] **Step 3: Implement `sweep_spans`**

Add `BACKGROUND` to the `use super::{...}` import at the top of `turn_status.rs`.

Place these next to `pulse_color` / `blend_channel`:

```rust
const SWEEP_TICKS: u64 = 15;

fn sweep_spans(text: &str, accent: (u8, u8, u8), tick: u64) -> Vec<Span<'static>> {
    if text.is_empty() {
        return Vec::new();
    }
    let label_width = UnicodeWidthStr::width(text) as f64;
    let half = (label_width * 0.1).max(3.0);
    let period = label_width + 2.0 * half;
    let t = (tick % SWEEP_TICKS) as f64 / SWEEP_TICKS as f64;
    let pos = t * period;
    let trough = (
        blend_channel(accent.0, BACKGROUND.0, 1, 2),
        blend_channel(accent.1, BACKGROUND.1, 1, 2),
        blend_channel(accent.2, BACKGROUND.2, 1, 2),
    );
    let mut col = 0.0;
    let mut spans = Vec::new();
    for ch in text.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0) as f64;
        let center = col + w / 2.0;
        let dist = ((center - pos).abs() / half).min(1.0);
        let intensity = 0.5 * (1.0 + (std::f64::consts::PI * dist).cos());
        let num = (intensity * 256.0).round() as u64;
        let num = num.min(256);
        let rgb = (
            blend_channel(trough.0, accent.0, num, 256),
            blend_channel(trough.1, accent.1, num, 256),
            blend_channel(trough.2, accent.2, num, 256),
        );
        spans.push(Span::styled(
            ch.to_string(),
            Style::default().fg(Color::Rgb(rgb.0, rgb.1, rgb.2)),
        ));
        col += w;
    }
    spans
}
```

Do **not** call `line()` yet. Do **not** change the `DIM` label span.

- [ ] **Step 4: Run the four new tests, one invocation each**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline sweep_spans_tick_zero_peaks_on_the_left
```

Expected: PASS

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline sweep_spans_band_moves_right
```

Expected: PASS

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline sweep_spans_empty_is_empty
```

Expected: PASS

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline sweep_spans_fullwidth_uses_column_centers
```

Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/turn_status.rs
git commit -m "feat: add same-hue sweep_spans for status labels"
```

---

### Task 2: Wire `line()` and `VisibleLine.accent`

**Files:**
- Modify: `crates/nanobuild/src/tui/turn_status.rs`

**Interfaces:**
- Consumes: `sweep_spans`, `pulse_color`, `activity_style_and_label`, `ui_operation_style`, `shell_operation_style`
- Produces:

```rust
struct VisibleLine {
    spinner: &'static str,
    color: Color,
    accent: (u8, u8, u8),
    label: String,
    started_at: Instant,
    show_stop: bool,
    operation: bool,
}
```

Every `VisibleLine { ... }` sets `accent` from spec §3. Permission: `accent: BRANCH`, `color: pulse_color(...)`. Others: `accent` is the tuple passed to `rgb(...)`.

`line()` after truncate:

```rust
        let mut spans = vec![Span::styled(
            spinner_text,
            Style::default()
                .fg(visible.color)
                .add_modifier(Modifier::BOLD),
        )];
        spans.extend(sweep_spans(&label, visible.accent, self.animation_tick));
        if pad > 0 || !right.is_empty() {
            spans.push(Span::styled(
                format!("{}{right}", " ".repeat(pad)),
                Style::default().fg(rgb(DIM)),
            ));
        }
```

- [ ] **Step 1: Write the failing tests** in the same `mod tests`, reusing Task 1 helpers. Add:

```rust
    fn label_spans(line: &Line<'_>) -> &[Span<'_>] {
        let rest = line.spans.get(1..).unwrap_or(&[]);
        match rest.split_last() {
            Some((last, mid))
                if last.style.fg == Some(rgb(DIM))
                    && (last.content.contains("Ctrl+C stop")
                        || last.content.contains(".0s")
                        || last.content.contains("m")
                        || last.content.starts_with(' ')) =>
            {
                mid
            }
            _ => rest,
        }
    }

    #[test]
    fn thinking_line_sweeps_branch_keeps_spinner_and_stop_dim() {
        let t0 = Instant::now();
        let mut status = TurnStatus::default();
        status.begin_turn(t0);
        status.set_activity(ActivityKind::Thinking, t0);
        let line = status.line(t0, 80, None).expect("thinking");
        let spinner = &line.spans[0];
        assert!(spinner.content.as_ref().contains('⠋') || spinner.content.as_ref().contains('◆'));
        assert_eq!(spinner.style.fg, Some(rgb(BRANCH)));
        assert!(spinner.style.add_modifier.contains(Modifier::BOLD));
        let stop = line
            .spans
            .iter()
            .find(|s| s.content.contains("Ctrl+C stop"))
            .expect("stop");
        assert_eq!(stop.style.fg, Some(rgb(DIM)));
        let labels = label_spans(&line);
        assert!(!labels.is_empty());
        let joined: String = labels.iter().map(|s| s.content.as_ref()).collect();
        assert!(joined.contains("Thinking…"), "{joined:?}");
        assert!(
            labels.iter().any(|s| span_rgb(s) != DIM),
            "label must not be a single DIM run: {labels:?}"
        );
        for span in labels {
            assert!(
                on_accent_segment(span_rgb(span), BRANCH),
                "thinking label off-segment {span:?}"
            );
        }
    }

    #[test]
    fn cancelling_line_sweeps_failed() {
        let t0 = Instant::now();
        let mut status = TurnStatus::default();
        status.set_cancelling(t0);
        let line = status.line(t0, 80, None).expect("cancel");
        assert_eq!(line.spans[0].style.fg, Some(rgb(FAILED)));
        let labels = label_spans(&line);
        let joined: String = labels.iter().map(|s| s.content.as_ref()).collect();
        assert!(joined.contains("Cancelling…"), "{joined:?}");
        for span in labels {
            assert!(
                on_accent_segment(span_rgb(span), FAILED),
                "cancel label off-segment {span:?}"
            );
        }
    }

    #[test]
    fn permission_line_pulses_spinner_sweeps_unpulsed_branch() {
        let t0 = Instant::now();
        let mut status = TurnStatus::default();
        status.set_permission_waiting(true, t0);
        let line = status.line(t0, 80, None).expect("permission");
        assert!(line.spans[0].content.as_ref().contains('◆'));
        assert_eq!(
            line.spans[0].style.fg,
            Some(pulse_color(0, BRANCH)),
            "spinner stays pulse_color at tick 0"
        );
        let labels = label_spans(&line);
        let joined: String = labels.iter().map(|s| s.content.as_ref()).collect();
        assert!(joined.contains("Waiting for approval…"), "{joined:?}");
        for span in labels {
            let rgb = span_rgb(span);
            assert!(
                on_accent_segment(rgb, BRANCH),
                "approval label must use unpulsed BRANCH, got {rgb:?}"
            );
        }
    }

    #[test]
    fn truncated_label_is_swept_char_by_char() {
        let t0 = Instant::now();
        let mut status = TurnStatus::default();
        status.begin_turn(t0);
        status.set_activity(ActivityKind::Thinking, t0);
        // spinner_text "⠋ " is 2 cols; width 6 drops the right side and budgets 4 cols.
        let line = status.line(t0, 6, None).expect("narrow");
        let joined: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        let expected = truncate_cols("Thinking…", 4);
        assert!(
            joined.contains(&expected),
            "truncated text must match truncate_cols: joined={joined:?} expected={expected:?}"
        );
        let labels = label_spans(&line);
        assert_eq!(
            labels.len(),
            expected.chars().count(),
            "one span per visible label char: {labels:?}"
        );
    }
```

`thinking_line_sweeps_branch_keeps_spinner_and_stop_dim`: spinner glyph is `STATUS_SPINNER_FRAMES[0]` (`⠋`) plus a space. Assert `line.spans[0].content.as_ref() == "⠋ "` (tick 0). The `contains('⠋')` fallback is only if the constant changes; prefer the exact `"⠋ "`.

`label_spans` must not swallow the activity text when there is no right span (narrow test). After rights are dropped, `line.spans` is `[spinner, ...label chars]` with no DIM pad. `split_last` then looks at the last **label** char: its fg is a BRANCH blend, not `rgb(DIM)`, so the function returns `rest`. Good.

If a last label char somehow equals `DIM` gray (waiting-for-response peak), `label_spans` could mis-trim. These four tests do not use waiting-for-response.

- [ ] **Step 2: Run one test and confirm it fails**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline thinking_line_sweeps_branch_keeps_spinner_and_stop_dim
```

Expected: FAIL — label is still one `DIM` span (`labels.iter().any(|s| span_rgb(s) != DIM)` is false, or `on_accent_segment` fails).

- [ ] **Step 3: Implement `accent` + `line()`**

Struct:

```rust
struct VisibleLine {
    spinner: &'static str,
    color: Color,
    accent: (u8, u8, u8),
    label: String,
    started_at: Instant,
    show_stop: bool,
    operation: bool,
}
```

Fill every constructor in `visible_line()`:

```rust
        if let Some(started_at) = self.permission_started_at {
            return Some(VisibleLine {
                spinner: "◆",
                color: pulse_color(self.animation_tick, BRANCH),
                accent: BRANCH,
                label: "Waiting for approval…".to_string(),
                started_at,
                show_stop: false,
                operation: false,
            });
        }
        if let Some(started_at) = self.cancelling_started_at {
            return Some(VisibleLine {
                spinner,
                color: rgb(FAILED),
                accent: FAILED,
                label: "Cancelling…".to_string(),
                started_at,
                show_stop: false,
                operation: false,
            });
        }
        if let Some(op) = self.ui_operation.as_ref() {
            let (color, label, show_stop) = ui_operation_style(op.kind);
            return Some(VisibleLine {
                spinner,
                color: rgb(color),
                accent: color,
                label,
                started_at: op.started_at,
                show_stop,
                operation: true,
            });
        }
        if let Some(op) = self.shell_operation.as_ref() {
            let (color, label, show_stop) = shell_operation_style(op.kind);
            return Some(VisibleLine {
                spinner,
                color: rgb(color),
                accent: color,
                label,
                started_at: op.started_at,
                show_stop,
                operation: true,
            });
        }
        if let Some(tool) = self.running_tools.last() {
            return Some(VisibleLine {
                spinner,
                color: rgb(OK),
                accent: OK,
                label: running_tool_label(tool),
                started_at: tool.started_at,
                show_stop: true,
                operation: false,
            });
        }
        let activity = self.activity.as_ref()?;
        let (color, label) = activity_style_and_label(&activity.kind);
        Some(VisibleLine {
            spinner,
            color: rgb(color),
            accent: color,
            label,
            started_at: activity.started_at,
            show_stop: true,
            operation: false,
        })
```

Replace the `Span::styled(label, DIM)` pair as shown in **Produces**. Keep spinner BOLD and right-side `DIM`. Pass `self.animation_tick` into `sweep_spans`.

- [ ] **Step 4: Run the four new tests, then one existing spinner-color test**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline thinking_line_sweeps_branch_keeps_spinner_and_stop_dim
```

Expected: PASS

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline cancelling_line_sweeps_failed
```

Expected: PASS

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline permission_line_pulses_spinner_sweeps_unpulsed_branch
```

Expected: PASS

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline truncated_label_is_swept_char_by_char
```

Expected: PASS

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline compacting_status_keeps_context_and_stop_hint
```

Expected: PASS (spinner at `content_x` is still `BRANCH`; this lives in `app.rs`).

If `label_spans` misfires on the thinking line because the pad span is not the last span, fix the helper: skip `spans[0]`, then skip a trailing span only when `fg == rgb(DIM)` **and** its content contains `Ctrl+C stop` or matches `format_elapsed` (`0.0s` / `N.Ns` / `NmNNs`) or is only padding spaces plus those tokens. Do not skip a span whose content is part of `Thinking…`.

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/turn_status.rs
git commit -m "feat: sweep turn-status labels with the spinner accent"
```

---

## Spec coverage

| Spec | Task |
| --- | --- |
| §1 one-line layout, idle none | Task 2 (unchanged `allocate_screen` / `line() == None`) |
| §2 spinner phase color, all states, 15-tick period, tick 0 left | Task 1 geometry + Task 2 wiring |
| §3 accent table | Task 2 `visible_line` |
| §4 `sweep_spans` geometry + trough blend | Task 1 |
| §5 reuse `advance`, permission dual animation, right DIM | Task 2 |
| §6 TUI-only file | both |
| §7 tests 1, 2, 7, 8 | Task 1 |
| §7 tests 3, 4, 5, 6 | Task 2 |
| §8 non-goals | no other files |
