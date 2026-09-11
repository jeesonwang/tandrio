# Empty Session Discard Implementation Plan

> **For agentic workers:** Execute in this session with TDD. Tasks are coupled around one predicate (`conversation_has_user_turn` / `first_user_preview`).

**Goal:** Abandoned empty sessions are deleted; leftover Untitled files stay on disk but disappear from `/resume` and from `nanobuild --resume` without an id.

**Architecture:** Shared User-turn helpers in `nanobuild-chat`. Picker and `latest_session_path` filter with `first_user_preview`. UI abandons the current empty session on successful `/resume`, no-ops `/new`/`/clear` when empty, and `Delete`s on exit.

**Tech Stack:** Rust, existing JSONL session files, `SessionCommand::Delete`.

## Global Constraints

- Empty = no User with non-whitespace content or images.
- Historical Untitled files: hide, do not delete.
- Delete current empty file only after successful session replace, or on exit via actor Delete.
- `--resume <id>` still opens an empty file.

---

### Task 1: User-turn helpers + latest_session_path

**Files:**
- Create: `crates/nanobuild-chat/src/session_preview.rs`
- Modify: `crates/nanobuild-chat/src/lib.rs`, `crates/nanobuild-chat/src/session_id.rs`, `crates/nanobuild-chat/src/persist.rs` (`remove_session_artifacts`), `crates/nanobuild-chat/src/actor.rs`
- Test: `crates/nanobuild-chat/src/session_preview.rs`, `crates/nanobuild-chat/src/session_id.rs`, `crates/nanobuild/tests/cli_config.rs`

- [ ] Helpers + tests (TDD)
- [ ] `latest_session_path` skips files with no user preview
- [ ] `remove_session_artifacts` extracted from actor delete

### Task 2: Picker hides empty sessions

**Files:**
- Modify: `crates/nanobuild/src/session_ui.rs` (`resume_picker_entries`, `session_preview_title`)
- Test: `crates/nanobuild/src/session_ui_tests.rs`

### Task 3: Abandon on /resume, reuse on /new, delete on exit

**Files:**
- Modify: `crates/nanobuild/src/session_ui.rs`
- Test: `crates/nanobuild/src/session_ui_tests.rs`
- Docs: `README.md`, `README.zh-CN.md`

- [ ] `/resume` successful replace deletes abandoned empty current
- [ ] `/new`/`/clear` on empty does not create a new JSONL
- [ ] `/exit` on empty deletes artifacts; with User keeps them
