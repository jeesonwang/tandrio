# TUI Resume Picker Polish Implementation Plan

> **For agentic workers:** Execute in this session with TDD. Do not commit unless asked.

**Goal:** `/resume` rows show relative mtime, type-to-filter titles, and `d` then `y` deletes the listed session.

**Architecture:** `format_time_ago` lives next to session ranking in `nanobuild-chat`. The TUI picker keeps the full entry list plus a query and a pending-delete flag, emitting `DeleteListedSession` for `session_ui` to unlink artifacts and refresh.

**Tech Stack:** Existing ratatui overlay, `SessionPickerEntry`, `remove_session_artifacts`.

## Global Constraints

- Detail is relative time, never UUID.
- Filter matches title only; `j`/`k`/`d` are not query characters.
- Listed delete must not use the current-session actor `Delete`.
- Empty refresh closes the overlay with `no previous session to resume`.

---

### Task 1: Relative time helper + picker detail

**Files:**
- Modify: `crates/nanobuild-chat/src/session_id.rs`, `crates/nanobuild-chat/src/lib.rs`, `crates/nanobuild/src/session_ui.rs`, `crates/nanobuild/src/session_ui_tests.rs`

- [x] Failing `format_time_ago` bucket tests, then implement
- [x] `resume_picker_entries` writes `just now` (not UUID) for a freshly written session

### Task 2: Type-to-filter in the overlay

**Files:**
- Modify: `crates/nanobuild/src/tui/app.rs`

- [x] Failing tests: filter, backspace, Esc clears query then closes, Enter on no matches is a no-op, `j` still moves
- [x] `SessionPickerState` query + visible selection; paste appends to query

### Task 3: Delete from the list

**Files:**
- Modify: `crates/nanobuild/src/session_ui.rs`, `crates/nanobuild/src/tui/app.rs`, `crates/nanobuild/src/session_ui_tests.rs`, README.md, README.zh-CN.md

- [x] Failing tests: `d` then `y` emits `DeleteListedSession`; `d` then `n` stays; session_ui unlinks and refreshes; last item closes picker
- [x] `open_session_picker` on empty list calls `set_session_picker(None)`
