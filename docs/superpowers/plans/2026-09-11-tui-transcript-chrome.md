# TUI Transcript Chrome Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** New User/Assistant rows store UTC `created_at` and show a local clock in replay; header token counts warn then error near compact/window limits; 8-row overlay cards draw a scrollbar when they have more than 8 rows.

**Architecture:** Stamp time in `nanobuild-chat` persist `push`. Render clock in transcript user/assistant headers. Color only the `used / window` span in `paint_header`. Add `scrollbar_thumb` + gutter in `card.rs` and pass a narrower inner width from every `MAX_BODY_ROWS` list overlay.

**Tech Stack:** Rust, serde JSONL, ratatui, workspace `chrono`.

## Global Constraints

- Spec: `docs/superpowers/specs/2026-09-11-tui-transcript-chrome-design.md`
- Do not change resume-list relative mtime.
- Do not timestamp tool/system/thought rows.
- Do not change `should_auto_compact`.
- `ConversationItem::user()` / `assistant()` stay `created_at: None`; persist `push` fills `None` with UTC now.
- Error color: `used * 100 >= window * 95`, or (`window > 32768` and `used + 32768 > window`). Warn: `used * 100 >= window * threshold`.
- Scrollbar only when `n > 8`. Permission option list is out of scope.
- Later specs (copy/status/model/rename/queue) reuse the scrollbar helper; do not add those commands here.

---

### Task 1: `created_at` on User/Assistant + persist stamp

**Files:**
- Modify: `crates/nanobuild-types/src/conversation.rs` (`UserItem`, `AssistantItem`, `user` / `indexed_user` / `assistant` helpers)
- Modify: `crates/nanobuild-chat/Cargo.toml` (add `chrono = { workspace = true }`)
- Modify: `crates/nanobuild-chat/src/actor.rs` (`push` — stamp **before** `persistence.append`; there is no `persist::push`. Serializer is `write_item`.)
- Modify: every `UserItem {` / `AssistantItem {` struct literal in the workspace (compiler will list them). At least: `crates/nanobuild-shell/src/session/turn.rs`, `compact.rs`, `crates/nanobuild-chat/src/session_preview.rs` tests, `crates/nanobuild/src/tui/{app,transcript,render}.rs` tests, `crates/nanobuild-types/tests/*.rs`, `crates/nanobuild-shell/tests/skills_history.rs`

**Interfaces:**
- Consumes: existing `ConversationItem` serde tag
- Produces: `created_at: Option<String>` on User/Assistant; persist fills RFC3339 `Z` on append

- [ ] **Step 1: Write the failing persist test**

In `crates/nanobuild-chat/src/persist.rs` tests, after an append through `ChatStateHandle::push_user_message`:

```rust
#[tokio::test]
async fn push_user_message_writes_created_at() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into()).await.unwrap();
    chat.push_user_message("hi".into()).await.unwrap();
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(raw.contains(r#""created_at":"#), "{raw}");
    assert!(raw.contains('Z'), "{raw}");
}

#[test]
fn old_user_json_without_created_at_still_loads() {
    let json = r#"{"type":"user","content":"hi"}"#;
    let item: ConversationItem = serde_json::from_str(json).unwrap();
    let ConversationItem::User(user) = item else { panic!() };
    assert_eq!(user.content, "hi");
    assert_eq!(user.created_at, None);
}
```

- [ ] **Step 2: Run tests to verify they fail**

Run **one filter per invocation** (cargo only accepts a single TESTNAME):

`cargo test -p nanobuild-chat --lib push_user_message_writes_created_at -- --nocapture`

then

`cargo test -p nanobuild-chat --lib old_user_json_without_created_at_still_loads -- --nocapture`

Put the tokio test on `ChatStateHandle` in `handle.rs` or `persist.rs` tests that already use the handle — not a fictional `ChatStateHandle::create`.

Expected: compile fail (no `created_at`) or test fail (no field in JSON).

- [ ] **Step 3: Implement the field and stamp**

```rust
// UserItem + AssistantItem
#[serde(default, skip_serializing_if = "Option::is_none")]
pub created_at: Option<String>,
```

Helpers set `created_at: None`. In `actor::push`, stamp a **local** `item` before `persistence.append(&item)` so memory and disk match:

```rust
fn stamp_created_at(item: &mut ConversationItem) {
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    match item {
        ConversationItem::User(u) if u.created_at.is_none() => u.created_at = Some(now),
        ConversationItem::Assistant(a) if a.created_at.is_none() => a.created_at = Some(now),
        _ => {}
    }
}
```

Fill every struct literal with `created_at: None` (or `..` if you add Default — do **not** add Default if it hides missing fields).

- [ ] **Step 4: Run tests to verify they pass**

Run the two filters separately. Expected: PASS. Then `cargo test --workspace --lib` and fix remaining struct literals.

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild-types crates/nanobuild-chat crates/nanobuild-shell crates/nanobuild
git commit -m "feat(chat): stamp created_at on persisted user and assistant rows"
```

---

### Task 2: Local clock on User/Assistant headers

**Files:**
- Modify: `crates/nanobuild/src/tui/transcript.rs` (user/assistant header line)
- Test: same file `#[cfg(test)]`

**Interfaces:**
- Consumes: `UserItem.created_at` / `AssistantItem.created_at`
- Produces: `format_replay_clock(created_at: &str, now_local: chrono::DateTime<chrono::Local>) -> Option<String>`

- [ ] **Step 1: Write failing tests**

Do **not** hard-code `2026-09-11T07:04:00Z` against a local calendar day — UTC vs local can flip the date. Use a Local `now`, convert that instant to UTC RFC3339 (`Z`) for “today”, and `now - 36 hours` for “other day”:

```rust
#[test]
fn replay_clock_today_is_hh_mm() {
    let now = chrono::Local.with_ymd_and_hms(2026, 9, 11, 15, 4, 0).unwrap();
    let raw = now
        .with_timezone(&chrono::Utc)
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let shown = format_replay_clock(&raw, now).unwrap();
    assert_eq!(shown.chars().filter(|c| *c == ':').count(), 1);
    assert!(!shown.contains('-'));
}

#[test]
fn replay_clock_other_day_is_mm_dd_hh_mm() {
    let now = chrono::Local.with_ymd_and_hms(2026, 9, 11, 15, 4, 0).unwrap();
    let earlier = now - chrono::TimeDelta::hours(36);
    let raw = earlier
        .with_timezone(&chrono::Utc)
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let shown = format_replay_clock(&raw, now).unwrap();
    assert!(shown.contains('-'), "{shown}");
}

#[test]
fn replay_clock_none_or_junk_is_none() {
    let now = chrono::Local::now();
    assert_eq!(format_replay_clock("not-a-time", now), None);
}
```

Also a render test: `replace_items` with a User that has `created_at`, snapshot the header line contains the clock; a User with `None` matches today's layout (no extra clock token).

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p nanobuild --lib tui::transcript::tests::replay_clock -- --nocapture`

Expected: FAIL (function missing).

- [ ] **Step 3: Implement**

Parse RFC3339 → `DateTime<Local>`. If local date == `now.date_naive()`: `format!("%H:%M")`. Else `format!("%m-%d %H:%M")`. DIM span on the same header line as the role label, right-aligned or immediately after the role name; if the row is too narrow, drop the clock rather than wrapping.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test -p nanobuild --lib tui::transcript::tests::replay_clock -- --nocapture`

Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/transcript.rs
git commit -m "feat(tui): show local clocks on user and assistant headers"
```

---

### Task 3: Header token warn/error colors

**Files:**
- Modify: `crates/nanobuild-shell/src/session/compact.rs` (`pub const SUMMARY_BUDGET_RESERVE_TOKENS`)
- Modify: `crates/nanobuild-shell/src/session/mod.rs` (re-export)
- Modify: `crates/nanobuild-shell/src/lib.rs` (re-export)
- Modify: `crates/nanobuild/src/tui/render.rs` (`token_usage_style` or similar)
- Modify: `crates/nanobuild/src/tui/app.rs` (`paint_header` takes used/window/threshold; `TuiApp` already has `used_tokens`, `context_window`; add `auto_compact_threshold_percent: u8` default 85, set from sampler/session at startup)
- Test: `crates/nanobuild/src/tui/app.rs` existing header tests + new color tests

**Interfaces:**
- Consumes: `used`, `window`, `threshold`
- Produces: `fn token_usage_style(used: u64, window: u64, threshold: u8) -> Option<(u8,u8,u8)>` — `None` means keep FG; `Some(WRITING)` warn; `Some(ACCENT_ERROR)` error

- [ ] **Step 1: Write failing tests**

```rust
#[test]
fn token_usage_style_warns_at_threshold() {
    assert_eq!(token_usage_style(85, 100, 85), Some(WRITING));
    assert_eq!(token_usage_style(84, 100, 85), None);
}

#[test]
fn token_usage_style_errors_at_95_percent() {
    assert_eq!(token_usage_style(95, 100, 85), Some(ACCENT_ERROR));
}

#[test]
fn token_usage_style_errors_when_reserve_exhausted_on_large_window() {
    let window = 256_000;
    let used = window - nanobuild_shell::SUMMARY_BUDGET_RESERVE_TOKENS + 1;
    assert_eq!(token_usage_style(used, window, 85), Some(ACCENT_ERROR));
}

#[test]
fn token_usage_style_small_window_does_not_use_reserve() {
    assert_eq!(token_usage_style(1, 32_768, 85), None);
}
```

Headless render: after `set_context_window(256_000)` and usage at threshold, the `used / window` span uses `WRITING`, not the cwd span.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p nanobuild --lib tui::app::tests::token_usage_style -- --nocapture`

Expected: FAIL.

- [ ] **Step 3: Implement**

Make `SUMMARY_BUDGET_RESERVE_TOKENS` public and re-export. `paint_header` splits the token substring and colors only that span. `window == 0` or `used == None` → no color change.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test -p nanobuild --lib token_usage_style -- --nocapture` then `cargo test -p nanobuild --lib header -- --nocapture` (one filter each).

Expected: PASS. Existing `header.contains("12K")` still passes.

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild-shell/src/session/compact.rs crates/nanobuild-shell/src/session/mod.rs crates/nanobuild-shell/src/lib.rs crates/nanobuild/src/tui/render.rs crates/nanobuild/src/tui/app.rs
git commit -m "feat(tui): color header token counts at compact and window limits"
```

---

### Task 4: Overlay scrollbar when n > 8

**Files:**
- Modify: `crates/nanobuild/src/tui/card.rs` (new helpers)
- Modify: `crates/nanobuild/src/tui/app.rs` (help, session picker, rewind picker, mcps, skills draw paths — shrink `inner_width` by 1 and paint gutter when `n > 8`)
- Test: `crates/nanobuild/src/tui/card.rs`

**Interfaces:**
- Consumes: `selected`, `n`, `MAX_BODY_ROWS` (8)
- Produces:

```rust
pub(crate) fn scrollbar_thumb(selected: usize, n: usize, view: usize) -> Option<(usize, usize)> {
    // None if n <= view
    // Some((thumb_y, thumb_h)) with thumb_h = max(1, view * view / n)
    // thumb_y = selected * (view - thumb_h) / (n - 1) when n > 1
}
```

- [ ] **Step 1: Write failing tests**

```rust
#[test]
fn scrollbar_absent_when_eight_or_fewer() {
    assert_eq!(scrollbar_thumb(0, 8, 8), None);
    assert_eq!(scrollbar_thumb(0, 7, 8), None);
}

#[test]
fn scrollbar_present_when_nine() {
    let (y, h) = scrollbar_thumb(0, 9, 8).unwrap();
    assert_eq!(y, 0);
    assert!(h >= 1);
    let (y2, _) = scrollbar_thumb(8, 9, 8).unwrap();
    assert!(y2 > y);
}
```

Render test on help overlay with >8 rows: the body right column is not empty; with 7 command rows and no extra, no gutter character on the last column of the card body.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p nanobuild --lib tui::card::tests::scrollbar -- --nocapture`

Expected: FAIL.

- [ ] **Step 3: Implement**

When drawing a list card, if `scrollbar_thumb` is `Some`, `inner_width = width - 1`, paint DIM track and FG thumb in the last column of the body. Wire help / resume / rewind / mcps / skills. Do not change permission options.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test -p nanobuild --lib tui::card::tests::scrollbar -- --nocapture`

Expected: PASS. Also `cargo test -p nanobuild --lib tui::app::tests::help_overlay tui::app::tests::resume -- --nocapture` for no layout regressions.

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/card.rs crates/nanobuild/src/tui/app.rs
git commit -m "feat(tui): draw overlay scrollbars when lists exceed eight rows"
```

---

### Task 5: README

**Files:**
- Modify: `README.md`, `README.zh-CN.md`

- [ ] **Step 1: Document clocks and token colors** (no separate scrollbar docs)

English: replay User/Assistant show a local clock when `created_at` exists (older sessions may omit it). Header `used / window` turns warning color at the auto-compact threshold and error color near window exhaustion.

- [ ] **Step 2: Commit**

```bash
git add README.md README.zh-CN.md
git commit -m "docs: mention replay clocks and token-usage colors"
```
