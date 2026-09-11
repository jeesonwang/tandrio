# TUI `/rename` Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Session titles stay the first user line unless `/rename` appends JSONL `session_meta`; resume picker and `/rename` prefill use the last effective meta.

**Architecture:** New `ConversationItem::SessionMeta`. Every exhaustive match skips it (encoders, compact `format_item`, transcript, rewind). `session_picker_title` scans the whole file with the existing 64 KiB line cap. Compact rewrite copies all `session_meta` rows after System.

**Tech Stack:** serde tagged enum, existing JSONL persist, 8-row overlay (single-line editor).

## Global Constraints

- Spec: `docs/superpowers/specs/2026-09-11-tui-session-rename-design.md`
- Slash slot: after `/model`, before `/queue` (queue may not exist yet — insert before `/exit`).
- `title` None/null/blank last meta → first user preview. Empty sessions still hidden.
- `/rename` is allowed while busy.
- Title max 120 chars (`SESSION_PREVIEW_TITLE_CHARS`).
- Do not add LLM auto-naming. Do not write `summary.json`.

---

### Task 1: `SessionMeta` variant + skip on encode/render/compact

**Files:**
- Modify: `crates/nanobuild-types/src/conversation.rs`
- Modify: `crates/nanobuild-types/src/conversation/{chat_completions,messages,responses}.rs` (`SessionMeta(_) => None` / continue)
- Modify: `crates/nanobuild-shell/src/session/compact.rs` — `format_item` must **omit** `SessionMeta` (do not emit an empty string; `pieces.join("\n")` would leave blank lines in the summarizer prompt). Filter metas out of the prefix text iterator.
- Modify: `crates/nanobuild/src/tui/transcript.rs` match arm: ignore
- Modify: rewind candidate builder in `session_ui.rs` (skip)
- Test: types encode test with a meta row in the middle; transcript replace_items does not panic; compact format does not contain the title text

**Interfaces:**
- Produces:

```rust
SessionMeta(SessionMetaItem),
pub struct SessionMetaItem {
    pub title: Option<String>,
    #[serde(default)]
    pub manual: bool,
}
```

JSON: `{"type":"session_meta","title":"Fix picker wrap","manual":true}` and `{"type":"session_meta","title":null,"manual":false}`. Do **not** `skip_serializing_if` on `title` so reset keeps explicit null.

- [ ] **Step 1: Failing tests**
  - serde roundtrip including `title: null`
  - `encode_chat_completions` items `[system, user, session_meta, assistant]` has no extra message for meta
  - old skip-me unknown type test still passes

- [ ] **Step 2: FAIL (non-exhaustive matches)**

- [ ] **Step 3: Add the variant and `SessionMeta` arms everywhere the compiler points.** `format_item` skips meta (no empty piece). Encoders: `SessionMeta(_) => None` / continue. Transcript/rewind: ignore.

- [ ] **Step 4: `cargo test --workspace --lib` PASS**

- [ ] **Step 5: Commit** `feat(types): add session_meta JSONL item`

---

### Task 2: `session_picker_title`

**Files:**
- Modify: `crates/nanobuild-chat/src/session_preview.rs`
- Modify: `crates/nanobuild/src/session_ui.rs` `resume_picker_entries` to use it
- Test: `session_preview.rs`

**Interfaces:**
- Produces: `pub fn session_picker_title(path: &Path) -> Option<String>`
- Last non-empty trimmed `session_meta.title` (120 chars) wins; else first `title_from_user`; else None
- Scan whole file, 64 KiB/line cap, skip overlong/malformed
- `first_user_preview` 64-line helper can stay for unused-session detection — do **not** use it for picker titles anymore

- [ ] **Step 1: Failing test** — write JSONL: schema, system, user `hello`, 80 dummy tool/assistant lines, `session_meta title=Renamed`. `session_picker_title` == `Renamed`. After a trailing `title: null` meta, title == `hello`. Meta-only file (no user) → None.

- [ ] **Step 2: FAIL**

- [ ] **Step 3: Implement full-file scan.**

- [ ] **Step 4: PASS** plus existing empty-session picker tests still hide unused files.

- [ ] **Step 5: Commit** `feat(chat): resume titles prefer last session_meta`

---

### Task 3: `/rename` parse + append

**Files:**
- Modify: `crates/nanobuild/src/input.rs`, `tui/slash.rs` (`BUILTIN_SLASH_NAMES` + COMMANDS)
- Modify: `crates/nanobuild-chat/src/handle.rs` `push_item(SessionMeta)`
- Modify: `crates/nanobuild/src/session_ui.rs` handle slash: `/rename --reset` appends null title `manual: false`; `/rename Foo Bar` uses `strip_prefix("/rename")` rest (spaces preserved); toast `renamed` / `title reset`
- Test: `input.rs`, `session_ui_tests.rs`

**Interfaces:**
- `SlashCommand::Rename { title: Option<String>, reset: bool }`
- `/rename` → overlay (title None, reset false)
- `/rename --reset` only → reset
- `/rename --reset extra` → InvalidUsage
- `/rename Fix picker wrap` → title `Fix picker wrap`
- empty title after prefix → InvalidUsage except bare `/rename`

- [ ] **Step 1: Failing parse tests** (`Fix picker wrap` must not become `Fix`)

- [ ] **Step 2: FAIL**

- [ ] **Step 3: Implement like `/compact` strip_prefix.** Persist via `chat.push_item`.

- [ ] **Step 4: PASS**

- [ ] **Step 5: Commit** `feat(tui): parse /rename and append session_meta`

---

### Task 4: Rename overlay

**Files:**
- Modify: `crates/nanobuild/src/tui/mod.rs` `set_rename_overlay(...) -> bool`
- Modify: `crates/nanobuild/src/session_ui.rs` `RenameOverlay { buffer, cursor }` prefilled with `session_picker_title` of current path (or first user in memory)
- Modify: `crates/nanobuild/src/tui/app.rs` — group with copy/status/model; **Paste writes the title buffer**; Enter empty = close no write; Enter nonempty = `InputEvent::Line(format!("/rename {title}"))`. Also `slash_rows.max(rename_rows)` in `allocate_screen`, `modal_overlay_open`, click/paste/`input_focused` (paste is the exception: do **not** swallow).
- Test: empty Enter does not append; Paste is not swallowed (unlike copy)

- [ ] **Step 1: Failing tests**

- [ ] **Step 2: FAIL**

- [ ] **Step 3: Implement.** NullView `/rename` with no args prints `title: {current}` and usage.

- [ ] **Step 4: PASS**

- [ ] **Step 5: Commit** `feat(tui): add /rename overlay`

---

### Task 5: Compact keeps `session_meta` + README

**Files:**
- Modify: `crates/nanobuild-shell/src/session/compact.rs` rewrite path — after building the compacted item list, splice **all original `SessionMeta` items** (original relative order) immediately after the System item
- Test: compact a chat that has user/assistant + a rename meta; JSONL/`items()` still contains the last meta title
- Modify: `README.md`, `README.zh-CN.md`

- [ ] **Step 1: Failing compact test**

- [ ] **Step 2: FAIL**

- [ ] **Step 3: Implement keep-meta. Rewind already truncates items; metas after the cut go away naturally.**

- [ ] **Step 4: PASS**

- [ ] **Step 5: Commit** `feat(session): preserve session_meta across compact`

- [ ] **Step 6: README** — resume title comes from last `/rename`, else first user line. Commit `docs: document /rename`
