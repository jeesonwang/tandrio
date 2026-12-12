# TUI reading polish implementation plan

> **For agentic workers:** Use superpowers:executing-plans to implement this plan task by task. User has authorized all seven findings and their regression coverage.

**Goal:** Fix the seven confirmed TUI issues without changing session lifecycle behavior.

**Architecture:** Retain the existing ratatui layout, overlay host, span source mapping and syntax highlighter. Fix wrapping and popup clearing in their shared primitives, then extend status details and Markdown presentation within those boundaries.

**Tech Stack:** Rust 2021, ratatui 0.29, crossterm 0.28, unicode-segmentation, unicode-width, syntect.

**Spec:** The seven findings in the preceding audit, explicitly approved by the user's latest request.

## Global constraints

- Prioritize the first five findings before code-block and table improvements.
- Preserve source ranges, clipboard contents, overlay Esc behavior and retained user drafts.
- Use existing dependencies and target directory, with one Cargo process at a time.
- Preserve unrelated untracked files. Leave implementation changes uncommitted for review.

## Review focus

- Mixed CJK/Latin text, punctuation and styled spans must retain their complete content.
- Popup boundaries must not retain half of a wide glyph on either side, including after resizing and closing.
- Status details must be readable and copyable after paging, resizing and returning to the list.
- Empty states must fit 42x12 and 52x18 and show complete setup guidance.
- Markdown code and narrow table fallbacks must retain selectable source text and fit their column budgets.

### Task 1: CJK wrapping, popup boundaries and mention height

**Files:** `tui/wrap.rs`, `tui/render.rs`, `tui/markdown.rs`, `tui/modal_window.rs`, `tui/card.rs`, `tui/app/frame.rs`, `tui/app/tests/reading_polish.rs` under `crates/tandrio/src/`.

- [x] Add failing tests for CJK words after a space, numbered-list continuation indentation, wide glyphs at both popup edges, and a scrollable mention menu retaining transcript space at 52x18.
- [x] Run the named regressions and confirm expected failures.
- [x] Use legal CJK break positions, retain Markdown hanging indent, clear intersecting wide glyphs before popup painting, and apply the short-screen completion limit to file mentions.
- [x] Run focused regressions and existing wrapping/layout tests.

### Task 2: Complete error details and compact empty overlays

**Files:** `tui/overlays/{status,mod,mcps,skills,tasks,resume}.rs`, `tui/app/{cards,chrome,frame,mouse,policy}.rs`, `tui/modal_window.rs`, `tui/app/tests/reading_polish.rs`.

- [x] Add failing tests proving long status values can expand, scroll, return and copy, and empty overlays retain all guidance in compact windows.
- [x] Run those regressions and confirm expected failures.
- [x] Keep Enter copying status values, add Right/Left or Space for details and scrolling, and show ellipsis plus a status hint for truncated errors.
- [x] Share content-sized empty-modal rendering with wrapped guidance, Esc and only useful empty-state shortcuts.
- [x] Run focused regressions, including empty-to-populated refresh and existing clipboard/overlay tests.

### Task 3: Code blocks and narrow tables

**Files:** `tui/{markdown,render,syntax_highlight,wrap}.rs` and their tests.

- [x] Add failing tests for fenced language headers, syntax colors, indented marked code continuations, intact source selection, and readable six-column tables at 42 columns.
- [x] Run the named regressions and confirm expected failures.
- [x] Reuse syntect for fenced code, keep a code-specific continuation prefix and indentation, and use labeled record rows when meaningful table column widths cannot fit.
- [x] Run Markdown, render and selection regressions.

### Task 4: Final verification

- [x] Run `cargo test --offline -p tandrio --lib --features test-support --message-format short -- --quiet`.
- [x] Run `cargo clippy --offline -p tandrio --all-targets --features test-support --message-format short -- -D warnings` and formatting/whitespace checks.
- [x] Rebuild the disposable TUI fixture and inspect 42x12, 52x18, 80x24 and 118x34 captures without a real provider request.
- [x] Review the final diff against all seven findings and report evidence and any remaining limitations.

## Execution ledger

- Ruling: Continue in the user's current checkout, preserving their untracked work, because this is an explicitly authorized continuation of the fixes in this chat.
- Ruling: No additional design-approval round is needed because the user explicitly approved every audit item and asked for implementation.
- Pre-flight: Tasks 1 and 3 share Markdown line metadata and wrapping. Task 3 must preserve the hanging indentation and source-range contracts established by Task 1.

- Task 1: complete. CJK/list wrapping, both wide-glyph boundaries, resize/close redraw, and completion menus with multiline drafts are covered.
- Task 2: complete. Status detail scrolling/copy/back, multiline summaries, compact setup guidance, tiny-screen fallback and real-search empty refresh are covered.
- Task 3: complete. Code uses whitespace-preserving wrapping with separate display chrome; table records retain independent source anchors after wrapping.
- Ruling: A narrow-to-wide-to-narrow table transition preserves the current record; a grid row combines its fields, so restoring that record's first field is valid.
- Ruling: Repeated table labels have no original source range. Record titles and empty values carry explicit MdLine source anchors, applied after wrapping so empty spans cannot be discarded.
- Final validation: 19 focused regressions passed. The full tandrio library suite passed 1,897 tests with 1 ignored. Clippy all-targets with test-support and -D warnings passed. Formatting and git diff whitespace checks passed.
- Terminal validation: disposable, provider-free TUI captures checked 42x12, 52x18, 80x24 and 118x34. Final error detail expansion, resize and two-stage Esc assertions passed.
- Independent read-only review found additional edge conditions; they were reproduced, repaired and verified. No commit or push was made for this implementation.
