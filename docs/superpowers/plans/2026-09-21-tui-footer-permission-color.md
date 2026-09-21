# Footer permission-mode colors Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Color the current permission-mode word in the screen footer: `always-approve` in `FAILED` red, `accept-edits` in `WRITING` gold; `default` and every other footer segment stay `DIM`.

**Architecture:** Keep `render_footer` as a `String`. After `draw_at` finishes hint/compact/mode-preserve, `paint_footer` splits that string into spans (header-paint style). The footer `Paragraph` stays right-aligned and no longer applies a widget-level `DIM` that would wash the accent.

**Tech Stack:** Rust, ratatui `Line`/`Span`/`Paragraph`/`Alignment::Right`, existing `rgb` / `DIM` / `FAILED` / `WRITING`. No new crates.

**Spec:** [2026-09-21-tui-footer-permission-color-design.md](../specs/2026-09-21-tui-footer-permission-color-design.md). Read it before coding.

## Global Constraints

- Spec: `docs/superpowers/specs/2026-09-21-tui-footer-permission-color-design.md`
- Only the current permission word is colored. Model, ` · `, queued / steer, overlay hints stay `DIM`.
- `always-approve` → `FAILED` `#F85149`. `accept-edits` → `WRITING` `#E3B341`. `default` → `DIM`.
- Bypass wins, same as `permission_label`. No `BOLD`, no background, no new theme tokens.
- Do not change `render_footer` copy, compact logic, Shift+Tab, toast, `/status`, Help, slash list, `allocate_screen`, composer, status-line sweep, queue list, or actor.
- One cargo invocation, at most one TESTNAME. `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target`. `--offline`. `cargo test -p nanobuild --lib -- <filter>` (library tests; never `--bin nanobuild`, never `--workspace`).
- Stage explicit paths. Commit `<type>: <description>`. No co-author trailer. Do not stage leftover compaction spec/plan files.

## File map

| File | Responsibility |
| --- | --- |
| `crates/nanobuild/src/tui/app.rs` | `paint_footer`, `permission_mode_range`, `draw_at` Paragraph wiring, unit + draw tests |

Task order: 1 → 2. Do not start Task 2 until Task 1 is committed.

---

### Task 1: `paint_footer`

**Files:**
- Modify: `crates/nanobuild/src/tui/app.rs`

**Interfaces:**
- Consumes: `super::permission_label`, `rgb`, `DIM`, `FAILED`, `WRITING`
- Produces:

```rust
fn paint_footer(footer: &str, bypass: bool, accept_edits: bool) -> Line<'static>
fn permission_mode_range(footer: &str, mode: &str) -> Option<(usize, usize)>
```

Place both immediately after `paint_header` (the function that ends around line 4233). Do **not** change the footer `Paragraph` in `draw_at` yet.

A non-test `cargo check -p nanobuild --lib` may warn `dead_code` on these fns until Task 2. Do not add `#[allow(dead_code)]`.

- [ ] **Step 1: Write the failing tests** in `mod tests`, immediately before `ux_fix_footer_preserves_approval_mode` (around line 18795). Reuse `span_containing` and `assert_fg_only` already in that module.

```rust
    #[test]
    fn paint_footer_always_approve_uses_failed() {
        let line = paint_footer("instruct_model · always-approve", true, false);
        assert_fg_only(span_containing(&line, "always-approve"), FAILED);
        assert_fg_only(span_containing(&line, "instruct_model"), DIM);
        assert_fg_only(span_containing(&line, " · "), DIM);
        let both = paint_footer("instruct_model · always-approve", true, true);
        assert_fg_only(span_containing(&both, "always-approve"), FAILED);
    }

    #[test]
    fn paint_footer_accept_edits_uses_writing() {
        let line = paint_footer("instruct_model · accept-edits", false, true);
        assert_fg_only(span_containing(&line, "accept-edits"), WRITING);
        assert_fg_only(span_containing(&line, "instruct_model"), DIM);
        assert_fg_only(span_containing(&line, " · "), DIM);
    }

    #[test]
    fn paint_footer_default_stays_dim() {
        let line = paint_footer("model · default", false, false);
        assert_eq!(line.spans.len(), 1);
        assert_fg_only(&line.spans[0], DIM);
        assert_eq!(line.spans[0].content.as_ref(), "model · default");
    }

    #[test]
    fn paint_footer_queued_and_steer_stay_dim() {
        let line = paint_footer("model · accept-edits · steer · queued 2", false, true);
        assert_fg_only(span_containing(&line, "accept-edits"), WRITING);
        assert_fg_only(span_containing(&line, "model"), DIM);
        assert_fg_only(span_containing(&line, "steer"), DIM);
        assert_fg_only(span_containing(&line, "queued 2"), DIM);
    }

    #[test]
    fn paint_footer_hint_prefix_keeps_mode_color() {
        let line = paint_footer(
            "Enter submit · Esc · Tab · always-approve",
            true,
            false,
        );
        assert_fg_only(span_containing(&line, "always-approve"), FAILED);
        assert_fg_only(span_containing(&line, "Enter submit"), DIM);
        assert_fg_only(span_containing(&line, "Tab"), DIM);
    }

    #[test]
    fn paint_footer_truncated_mode_keeps_accent() {
        let line = paint_footer("always-appr\u{2026}", true, false);
        assert_eq!(line.spans.len(), 1);
        assert_fg_only(&line.spans[0], FAILED);
        assert_eq!(line.spans[0].content.as_ref(), "always-appr\u{2026}");
    }

    #[test]
    fn paint_footer_prefix_without_ellipsis_stays_dim() {
        let line = paint_footer("hint · always", true, false);
        assert_eq!(line.spans.len(), 1);
        assert_fg_only(&line.spans[0], DIM);
        assert_eq!(line.spans[0].content.as_ref(), "hint · always");
    }
```

`mod tests` already has `use super::*;`, so `paint_footer` is in scope once it exists. `assert_fg_only` already forbids `BOLD` / `DIM` modifier / background.

- [ ] **Step 2: Run one test and confirm it fails**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline paint_footer_always_approve_uses_failed
```

Expected: compile error `cannot find function paint_footer` (or similar). Do not stub a whole-line `FAILED` paint.

- [ ] **Step 3: Implement `permission_mode_range` and `paint_footer`**

Insert after `paint_header`:

```rust
fn permission_mode_range(footer: &str, mode: &str) -> Option<(usize, usize)> {
    if let Some(i) = footer.rfind(mode) {
        return Some((i, i + mode.len()));
    }
    let segment = footer.rsplit_once(" · ").map(|(_, s)| s).unwrap_or(footer);
    let stripped = segment.strip_suffix('\u{2026}')?;
    if stripped.is_empty() || !mode.starts_with(stripped) {
        return None;
    }
    let start = footer.len() - segment.len();
    Some((start, footer.len()))
}

fn paint_footer(footer: &str, bypass: bool, accept_edits: bool) -> Line<'static> {
    let dim = Style::default().fg(rgb(DIM));
    let accent = if bypass {
        Some(FAILED)
    } else if accept_edits {
        Some(WRITING)
    } else {
        None
    };
    let Some(accent) = accent else {
        return Line::from(Span::styled(footer.to_string(), dim));
    };
    let mode = super::permission_label(bypass, accept_edits);
    let Some((start, end)) = permission_mode_range(footer, mode) else {
        return Line::from(Span::styled(footer.to_string(), dim));
    };
    let mut spans = Vec::new();
    if start > 0 {
        spans.push(Span::styled(footer[..start].to_string(), dim));
    }
    spans.push(Span::styled(
        footer[start..end].to_string(),
        Style::default().fg(rgb(accent)),
    ));
    if end < footer.len() {
        spans.push(Span::styled(footer[end..].to_string(), dim));
    }
    Line::from(spans)
}
```

Do **not** touch the `Paragraph::new(footer).style(DIM)` call yet.

- [ ] **Step 4: Run the seven new tests** (one cargo invocation; the filter matches all seven)

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline paint_footer_
```

Expected: 7 passed.

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/app.rs
git commit -m "feat: add paint_footer for permission-mode colors"
```

---

### Task 2: Wire `draw_at`

**Files:**
- Modify: `crates/nanobuild/src/tui/app.rs`

**Interfaces:**
- Consumes: `paint_footer(footer, self.bypass, self.accept_edits) -> Line<'static>`
- Produces: footer `Paragraph` painted from that `Line`, right-aligned, **without** widget-level `fg(rgb(DIM))`

Leave the string assembly above it unchanged (`render_footer`, hint prefix, compact, force-keep mode).

- [ ] **Step 1: Write the failing test** in `mod tests`, immediately after `ux_fix_footer_preserves_approval_mode` (around line 18804). `fg_of_text` and `find_row` already exist in that module.

```rust
    #[test]
    fn footer_paints_permission_mode_colors() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_model("instruct_model");

        v.set_permission_mode(true, false);
        v.draw().unwrap();
        let y = find_row(&v, "always-approve").expect("always-approve footer");
        assert_eq!(fg_of_text(&v, y, "always-approve"), rgb(FAILED));
        assert_eq!(fg_of_text(&v, y, "instruct_model"), rgb(DIM));

        v.set_permission_mode(false, true);
        v.draw().unwrap();
        let y = find_row(&v, "accept-edits").expect("accept-edits footer");
        assert_eq!(fg_of_text(&v, y, "accept-edits"), rgb(WRITING));
        assert_eq!(fg_of_text(&v, y, "instruct_model"), rgb(DIM));

        v.set_permission_mode(false, false);
        v.draw().unwrap();
        let y = find_row(&v, "instruct_model · default").expect("default footer");
        assert_eq!(fg_of_text(&v, y, "default"), rgb(DIM));
        assert_eq!(fg_of_text(&v, y, "instruct_model"), rgb(DIM));
    }
```

- [ ] **Step 2: Run the test and confirm it fails**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline footer_paints_permission_mode_colors
```

Expected: FAIL — `always-approve` cells are still `DIM` (`assert_eq!(fg_of_text(...), rgb(FAILED))`).

- [ ] **Step 3: Wire the Paragraph**

In `draw_at`, replace:

```rust
                if footer_a.height > 0 {
                    f.render_widget(
                        Paragraph::new(footer)
                            .alignment(Alignment::Right)
                            .style(Style::default().fg(rgb(DIM))),
                        footer_a,
                    );
                }
```

with:

```rust
                if footer_a.height > 0 {
                    f.render_widget(
                        Paragraph::new(paint_footer(&footer, self.bypass, self.accept_edits))
                            .alignment(Alignment::Right),
                        footer_a,
                    );
                }
```

Do not add a widget-level `fg`. Spans carry `DIM` / `FAILED` / `WRITING` themselves. Do not change string assembly, `render_footer`, or `permission_label`.

- [ ] **Step 4: Run the new draw test**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline footer_paints_permission_mode_colors
```

Expected: PASS

- [ ] **Step 5: Run the existing text-preservation test**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline ux_fix_footer_preserves_approval_mode
```

Expected: PASS

- [ ] **Step 6: Commit**

```bash
git add crates/nanobuild/src/tui/app.rs
git commit -m "feat: color footer permission mode in the TUI"
```

---

## Spec coverage

| Spec | Task |
| --- | --- |
| §1 one-line right-aligned footer; only the mode word colored | Task 2 wiring + Task 1 spans |
| §2 decision table (FAILED / WRITING / DIM, bypass wins, no widget DIM) | Task 1 `paint_footer` + Task 2 Paragraph |
| §3 color table, no BOLD | Task 1 (`assert_fg_only`) |
| §4.1 span split, no empty before/after | Task 1 |
| §4.2 `rfind` + truncated U+2026 suffix only | Task 1 `permission_mode_range` |
| §5 tests 1–7 | Task 1 |
| §5 test 8 draw cells (`fg_of_text`) | Task 2 |
| §6 non-goals | no other files |
