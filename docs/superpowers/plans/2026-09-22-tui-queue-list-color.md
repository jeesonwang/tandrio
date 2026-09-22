# Queue list color Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Paint queued-follow-up previews in near-white italic `FG`, paint `steer` / `steering` / `editing` in roman `WRITING`, and stop drawing a `skill` suffix.

**Architecture:** Stay in `render_list` / `row_detail`. `plain_selection_row_with_detail` still truncates and still emits at most two body spans (preview, then `" {detail}"`). `render_list` overwrites those spans' colors. The selected-row pass only adds `SLASH_SEL` background onto the existing style.

**Tech Stack:** Rust, ratatui `Line` / `Span` / `Style` / `Modifier`, existing `rgb` / `FG` / `DIM` / `WRITING` / `SLASH_SEL`. No new crates. No shell changes.

**Spec:** [2026-09-21-tui-queue-list-color-design.md](../specs/2026-09-21-tui-queue-list-color-design.md). Read it before coding. §5's test wording in that file is the source of truth (two `render_list` calls for steering vs editing; do not treat `text.contains("skill")` as a positive assertion; do not edit `render_list_editing_suffix_covers_skill`).

## Global Constraints

- Spec: `docs/superpowers/specs/2026-09-21-tui-queue-list-color-design.md`
- Preview: `FG` `#E6E6E6` (`(0xE6, 0xE6, 0xE6)`) + `ITALIC`. Prefix `  ↳ ` and hint `    ↑ to review`: `DIM` `#6A6A6A`, no italic. Title stays `• ` `DIM` + `Queued follow-up inputs` `FG`.
- Suffixes: only `steer` / `steering` / `editing`, roman, `WRITING` `#E3B341`. Priority: editing, then `leased` → `steering`, then `inject` → `steer`, else `""`. Delete the `QueuedKind::Skill` → `"skill"` arm.
- The suffix is the helper's `" {detail}"` immediately after the preview. One leading space. Do not right-align, pad, or insert extra spaces. The wide gaps in the spec's §3 examples are comment alignment.
- `Style.fg` is `Option<Color>`. Compare with `span.style.fg == Some(rgb(FG))` (and the same for `DIM`, `WRITING`, `SLASH_SEL` on `bg`). Do not compare a `Style` field to the `(u8, u8, u8)` constant.
- Selected row: keep the existing loop `span.style = span.style.bg(rgb(SLASH_SEL))`. That preserves fg and italic. Do not rebuild the style with `Style::default().bg(...)`.
- Do not edit `crates/nanobuild/src/tui/card.rs`. Do not change `QueuedKind`, actor Skill execution, Send now, layout, keys, footer, or theme tokens.
- One cargo invocation per step, one test filter. `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target`. `--offline`. `cargo test -p nanobuild --lib`. Never `cargo test --workspace`. Never `cargo test --bin nanobuild`.
- If cargo reports a stale `shell` rlib or a wrong type from another worktree, touch `crates/nanobuild/src/tui/overlays/queue.rs` and rerun the same command. Do not commit a whitespace-only touch.
- Stage explicit paths. Commit `<type>: <description>`. No co-author trailer.

## File map

| File | Responsibility |
| --- | --- |
| `crates/nanobuild/src/tui/overlays/queue.rs` | `row_detail` drops `skill`; `render_list` overwrites preview / suffix colors; unit tests |

Do not modify `card.rs`, `theme.rs`, shell, or session UI.

---

### Task 1: Preview FG, status suffix WRITING, no skill badge

**Files:**
- Modify: `crates/nanobuild/src/tui/overlays/queue.rs` (`row_detail` ~101, `render_list` body loop ~158, tests ~298)
- Test: same file, `mod tests`

**Interfaces:**
- Consumes: `plain_selection_row_with_detail(label, detail, inner_width, show_detail) -> Line<'static>` (span 0 = truncated preview, optional span 1 = `" {detail}"`), `rgb`, `FG`, `DIM`, `WRITING`, `SLASH_SEL`, `QueuedPromptView`, `QueuedKind`
- Produces: unchanged `render_list(...) -> Vec<Line<'static>>` signature. No new public types.

- [ ] **Step 1: Write the failing tests and retarget the two badge asserts**

In `mod tests`, add `use crate::tui::{DIM, FG, SLASH_SEL, WRITING};` next to the existing imports (`Modifier` and `QueuedKind` are already imported there).

Replace `queue_row_leased_badge_is_steering` and `queue_row_inject_badge_is_steer_over_skill` with the functions below. These two already pass on today's code: leased / inject already hide the `skill` badge, and preview `alpha` never contains that word. A green run of these two does **not** prove the `skill` arm is gone.

Do **not** edit `render_list_editing_suffix_covers_skill`. Its preview is `/skill review`, so `!text.contains("skill")` would fail even after this change. Leave the existing `editing` + `content.trim() == "skill"` asserts as they are.

Insert the five new tests immediately after `render_list_editing_suffix_covers_skill`.

```rust
    #[test]
    fn queue_row_leased_badge_is_steering() {
        let mut leased = item("a", "alpha");
        leased.leased = true;
        leased.inject = true;
        leased.kind = QueuedKind::Skill;
        let line = &render_list(&[leased], 40, false, 0, 0, 8, None)[1];
        let text = line_text(line);
        assert!(
            text.contains("steering"),
            "leased rows must badge steering: {text}"
        );
        assert!(
            !line.spans.iter().any(|span| span.content.trim() == "skill"),
            "{text}"
        );
    }

    #[test]
    fn queue_row_inject_badge_is_steer_over_skill() {
        let mut inject = item("a", "alpha");
        inject.inject = true;
        inject.kind = QueuedKind::Skill;
        let line = &render_list(&[inject], 40, false, 0, 0, 8, None)[1];
        let text = line_text(line);
        assert!(text.contains("steer"), "inject rows must badge steer: {text}");
        assert!(
            !text.contains("steering"),
            "unleased inject is steer, not steering: {text}"
        );
        assert!(
            !line.spans.iter().any(|span| span.content.trim() == "skill"),
            "{text}"
        );
    }

    #[test]
    fn render_list_preview_uses_fg_italic() {
        let lines = render_list(&[item("a", "继续")], 40, false, 0, 0, 8, None);
        let row = &lines[1];
        let prefix = row
            .spans
            .iter()
            .find(|span| span.content.contains('↳'))
            .expect("prefix");
        assert_eq!(prefix.style.fg, Some(rgb(DIM)));
        assert!(!prefix.style.add_modifier.contains(Modifier::ITALIC));
        let preview = row
            .spans
            .iter()
            .find(|span| span.content.contains("继续"))
            .expect("preview");
        assert_eq!(preview.style.fg, Some(rgb(FG)));
        assert!(preview.style.add_modifier.contains(Modifier::ITALIC));
        let hint = lines.last().expect("hint");
        assert_eq!(line_text(hint).trim(), "↑ to review");
        assert_eq!(hint.spans[0].style.fg, Some(rgb(DIM)));
        assert!(!hint.spans[0].style.add_modifier.contains(Modifier::ITALIC));
    }

    #[test]
    fn render_list_steer_suffix_uses_writing() {
        let mut steer = item("s", "继续");
        steer.inject = true;
        let row = &render_list(&[steer], 40, false, 0, 0, 8, None)[1];
        let text = line_text(row);
        assert!(
            text.contains("继续 steer"),
            "suffix stays one space after the preview, not right-aligned: {text}"
        );
        let preview = row
            .spans
            .iter()
            .find(|span| span.content.contains("继续"))
            .expect("preview");
        assert_eq!(preview.style.fg, Some(rgb(FG)));
        assert!(preview.style.add_modifier.contains(Modifier::ITALIC));
        let badge = row
            .spans
            .iter()
            .find(|span| span.content.trim() == "steer")
            .expect("steer");
        assert_eq!(badge.style.fg, Some(rgb(WRITING)));
        assert!(!badge.style.add_modifier.contains(Modifier::ITALIC));
    }

    #[test]
    fn render_list_steering_and_editing_use_writing() {
        let mut leased = item("l", "夏季");
        leased.leased = true;
        leased.inject = true;
        let leased_row = &render_list(&[leased], 40, false, 0, 0, 8, None)[1];
        let steering = leased_row
            .spans
            .iter()
            .find(|span| span.content.trim() == "steering")
            .expect("steering");
        assert_eq!(steering.style.fg, Some(rgb(WRITING)));
        assert!(!steering.style.add_modifier.contains(Modifier::ITALIC));
        assert!(
            !leased_row
                .spans
                .iter()
                .any(|span| span.content.trim() == "steer"),
            "leased wins over inject"
        );

        let mut editing = item("e", "记");
        editing.leased = true;
        editing.inject = true;
        let editing_row = &render_list(&[editing], 40, false, 0, 0, 8, Some("e"))[1];
        let badge = editing_row
            .spans
            .iter()
            .find(|span| span.content.trim() == "editing")
            .expect("editing");
        assert_eq!(badge.style.fg, Some(rgb(WRITING)));
        assert!(!badge.style.add_modifier.contains(Modifier::ITALIC));
        assert!(
            !editing_row.spans.iter().any(|span| {
                let trimmed = span.content.trim();
                trimmed == "steering" || trimmed == "steer"
            }),
            "editing covers lease and inject"
        );
    }

    #[test]
    fn render_list_skill_kind_has_no_skill_suffix() {
        let mut skill = item("s", "/skill review");
        skill.kind = QueuedKind::Skill;
        let row = &render_list(&[skill], 40, false, 0, 0, 8, None)[1];
        let text = line_text(row);
        assert!(text.contains("/skill review"), "{text}");
        assert!(
            !row.spans.iter().any(|span| span.content.trim() == "skill"),
            "{text}"
        );
        let body: Vec<_> = row
            .spans
            .iter()
            .filter(|span| !span.content.contains('↳'))
            .collect();
        assert_eq!(body.len(), 1, "only the preview body span: {text}");
        assert!(body[0].content.contains("/skill review"));
    }

    #[test]
    fn render_list_focused_selected_keeps_fg_on_slash_sel() {
        let row = &render_list(&[item("a", "继续")], 40, true, 0, 0, 8, None)[1];
        let preview = row
            .spans
            .iter()
            .find(|span| span.content.contains("继续"))
            .expect("preview");
        assert_eq!(preview.style.fg, Some(rgb(FG)));
        assert!(preview.style.add_modifier.contains(Modifier::ITALIC));
        assert_eq!(preview.style.bg, Some(rgb(SLASH_SEL)));

        // §4: the SLASH_SEL pass must not rebuild styles. Prefix stays DIM, suffix stays WRITING.
        let mut steer = item("s", "继续");
        steer.inject = true;
        let selected = &render_list(&[steer], 40, true, 0, 0, 8, None)[1];
        let prefix = selected
            .spans
            .iter()
            .find(|span| span.content.contains('↳'))
            .expect("prefix");
        assert_eq!(prefix.style.fg, Some(rgb(DIM)));
        assert!(!prefix.style.add_modifier.contains(Modifier::ITALIC));
        assert_eq!(prefix.style.bg, Some(rgb(SLASH_SEL)));
        let body = selected
            .spans
            .iter()
            .find(|span| span.content.contains("继续"))
            .expect("preview");
        assert_eq!(body.style.fg, Some(rgb(FG)));
        assert!(body.style.add_modifier.contains(Modifier::ITALIC));
        assert_eq!(body.style.bg, Some(rgb(SLASH_SEL)));
        let badge = selected
            .spans
            .iter()
            .find(|span| span.content.trim() == "steer")
            .expect("steer");
        assert_eq!(badge.style.fg, Some(rgb(WRITING)));
        assert!(!badge.style.add_modifier.contains(Modifier::ITALIC));
        assert_eq!(badge.style.bg, Some(rgb(SLASH_SEL)));
    }
```

- [ ] **Step 2: Run the new preview test and confirm it fails**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- render_list_preview_uses_fg_italic
```

Expected: FAIL. Preview fg is still `DIM`:

```text
assertion `left == right` failed
  left: Some(Rgb(106, 106, 106))
 right: Some(Rgb(230, 230, 230))
```

Italic on that preview already exists, so the failure is the color, not the modifier. Do not stub a second paint path. Do not run a second cargo in this step. `render_list_skill_kind_has_no_skill_suffix` is also red until Step 3 (body spans are preview + `skill`); Step 4 covers it.

- [ ] **Step 3: Drop the skill arm and overwrite body colors**

Change the crate-level import. After this, production code no longer names `QueuedKind` (`mod tests` still imports it):

```rust
use crate::tui::{DIM, FG, SLASH_SEL, WRITING};
use shell::QueuedPromptView;
```

Replace `row_detail`:

```rust
fn row_detail(item: &QueuedPromptView, editing: bool) -> &'static str {
    if editing {
        "editing"
    } else if item.leased {
        "steering"
    } else if item.inject {
        "steer"
    } else {
        ""
    }
}
```

In `render_list`, keep the `plain_selection_row_with_detail` call and the prefix span. Replace only the body-span loop:

```rust
        for (i, span) in body.spans.into_iter().enumerate() {
            let style = if i == 0 {
                Style::default()
                    .fg(rgb(FG))
                    .add_modifier(Modifier::ITALIC)
            } else {
                Style::default().fg(rgb(WRITING))
            };
            spans.push(Span::styled(span.content, style));
        }
```

Leave the selected-row block as it is today, including the padding span and this assignment (it keeps fg and italic):

```rust
            for span in &mut line.spans {
                span.style = span.style.bg(rgb(SLASH_SEL));
            }
```

Do not edit `card.rs`. Do not reserve width so a long preview keeps its suffix; the helper's existing budget stays.

- [ ] **Step 4: Run the queue overlay tests**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- overlays::queue::tests
```

Expected: `ok`. 16 passed (11 existing + 5 new). That includes the untouched `render_list_editing_suffix_covers_skill`, `render_list_steer_suffix_is_not_italic`, and the two retargeted badge tests.

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/overlays/queue.rs
git commit -m "feat(tui): color queue preview and status suffixes"
```

Do not stage `card.rs`, shell, or unrelated spec/plan files.
