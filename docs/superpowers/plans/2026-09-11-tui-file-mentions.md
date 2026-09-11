# TUI `@` File Mentions Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Typing `@` lists workspace files; selecting one inserts an `@path` chip; submitting that prompt attaches file contents to the **current** User encode only, without writing them to JSONL.

**Architecture:** Pure functions parse `@token`s and read files under cwd. TUI dropdown is not a modal. Turn preparation appends `<attached_file>` blocks to the in-memory User content used for `ConversationRequest`, leaving persisted `User.content` as the original `@path` text.

**Tech Stack:** `git ls-files`, walkdir or manual `read_dir`, existing `read_file` path policy, input_box.

## Global Constraints

- Spec: `docs/superpowers/specs/2026-09-11-tui-file-mentions-design.md`
- Chips are visual only; buffer == `@path` or `@path:10-50`.
- Submit parsing is the same for TUI and headless.
- History User `@path`s are **not** re-attached on later turns.
- Skip binary / >256 KiB / denied / missing (missing = not an attachment, no toast).
- Do not prompt the permission card on submit.
- Slash overlay wins if the buffer is a slash prefix.

---

### Task 1: Mention parse + attach reader

**Files:**
- Create: `crates/nanobuild-shell/src/session/mentions.rs` (or `crates/nanobuild-tools/src/mentions.rs` if you need it from TUI without shell cycles — TUI already depends on shell. Prefer `nanobuild-tools` if headless `-p` goes through shell turn anyway. Put helpers in `nanobuild-shell/src/session/mentions.rs` and `pub(crate) use` them from turn.rs. TUI listing can live in `crates/nanobuild/src/tui/file_mentions.rs` separately.)
- Test: `mentions.rs`

**Interfaces:**
- Produces:

```rust
pub struct FileMention {
    pub path: String,          // relative posix
    pub start: Option<u32>,    // 1-based
    pub end: Option<u32>,
}

pub fn parse_file_mentions(text: &str) -> Vec<FileMention> // whitespace tokens starting with @

pub enum AttachSkip {
    Binary,
    TooLarge,
    Denied,
    // missing/escape: not returned; just omitted
}

pub struct AttachResult {
    pub blocks: Vec<String>,           // <attached_file ...> bodies
    pub skips: Vec<(String, AttachSkip)>,
}

pub fn attach_mentions(cwd: &Path, policy: &SessionPolicy, text: &str) -> AttachResult
```

Rules: no `..` segments; canonicalize must stay under cwd. Range `:start` or `:start-end`. Invalid range → treat whole token as path (usually omit). 256 KiB UTF-8 of file or slice. NUL in first 8 KiB or invalid UTF-8 → Binary.

Block:

```text
<attached_file path="src/main.rs" lines="10-50">
...
</attached_file>
```

Omit `lines` when no range.

- [ ] **Step 1: Failing tests** — `@src/a.rs:2-3` slices those lines; `../etc/passwd` omitted; 256 KiB+1 → TooLarge; NUL → Binary; `user@example.com` omitted if not a file.

- [ ] **Step 2: FAIL**

- [ ] **Step 3: Implement.** Denied: use the same workspace/deny helpers as `read_file` without going through the permission UI (check policy / path rules directly).

- [ ] **Step 4: PASS**

- [ ] **Step 5: Commit** `feat(session): parse @ file mentions and attach contents`

---

### Task 2: Workspace file listing

**Files:**
- Create: `crates/nanobuild/src/tui/file_mentions.rs` `list_mention_files(cwd) -> (Vec<String>, bool truncated)`
- Test: same module with temp dirs

**Interfaces:**
- Git: `git -C cwd ls-files -co --exclude-standard -- .` ; keep files under cwd; posix relative paths
- Non-git: walk, skip `.git` `node_modules` `target` `.venv` `dist` `build` `__pycache__` and dotfiles/dirs
- Cap 5000; truncated=true
- Filter: case-insensitive substring on relative path; needle is text after `@` with trailing `:range` stripped

- [ ] **Step 1: Failing tests** in a temp git repo (ignored file absent, untracked present) and a temp non-git tree (`node_modules/x` absent)

- [ ] **Step 2: FAIL**

- [ ] **Step 3: Implement.** Timeout git at ~500ms; on failure fall back to walk.

- [ ] **Step 4: PASS**

- [ ] **Step 5: Commit** `feat(tui): list workspace files for @ mentions`

---

### Task 3: Input chips + dropdown

**Files:**
- Modify: `crates/nanobuild/src/tui/input_box.rs` — detect mention token at cursor; Backspace/delete on a chip deletes the whole `@token`; `overlay_open` stays slash-only; add `mention_open()`
- Modify: `crates/nanobuild/src/tui/app.rs` — draw 8-row card above input (same anchor as slash) when mention token active and no modal/slash; Tab/Enter replace token with `@rel/path`; Esc closes list leaving typed text; not `modal_overlay_open`
- Modify: `layout_input` / input render to paint mention tokens with `INPUT_FOCUS` bg + `FG`
- Test: `input_box.rs`, `app.rs`

**Interfaces:**
- Token = `@` + non-whitespace run containing the cursor
- Slash prefix (`is_slash_prefix`) suppresses mention overlay

- [ ] **Step 1: Failing tests** — type `@src` opens list; Tab inserts `@src/main.rs` (use a temp cwd on the view); Backspace once removes the whole chip; Esc leaves `@src`; empty input `↑` still history

- [ ] **Step 2: FAIL**

- [ ] **Step 3: Implement.** Rebuild file list when the overlay opens, not on every keystroke. Filter in memory. `no files` DIM row. Truncation toast `file list truncated` once per open.

- [ ] **Step 4: PASS**

- [ ] **Step 5: Commit** `feat(tui): add @ file mention chips and dropdown`

---

### Task 4: Attach on the current User only

**Files:**
- Modify: `crates/nanobuild-shell/src/session/turn.rs` after persisting the User with **original** text, when building the sample request, clone items and append attach blocks to **that** User's `content` (the last user with this prompt_index) **in the request only**
- Headless `-p` uses the same path
- Toast skips via `SessionEvent::Error` or a lightweight notice — TUI already shows `Error { message }` as toast in some paths. Prefer a dedicated `SessionEvent::Notice { text }` **only if** Error would look like a failure. Check how MCP toasts work. If Error paints as a red system line, add `SessionEvent::Toast { text: String }` consumed by session_ui → `view` toast. Keep it small: reuse existing toast channel from session_ui when skips nonempty (`skipped binary: path`).

Inspect `SessionEvent::Error` handling in `session_ui.rs`. If it dumps into transcript, do **not** use it. session_ui can toast from a new event or from turn completion side-channel. Simplest: return skips on `PreparedTurnInput` and have session_ui… but turn is inside the actor. Emit `SessionEvent::Notice { text }` and in `TuiApp::apply_event` / session_ui `apply_event`, if Notice → `view` toast. Add the event.

- Test: `crates/nanobuild-shell/tests/turn_loop.rs` or types encode: persisted JSONL User.content is `@src/a.rs`; encoded request user content contains `<attached_file path="src/a.rs">`. Second turn with a new user does not include the first file block.

- [ ] **Step 1: Failing integration test** with a temp file

- [ ] **Step 2: FAIL**

- [ ] **Step 3: Implement request-only mutation. Never `push_item` the attached text.**

- [ ] **Step 4: PASS**

- [ ] **Step 5: Commit** `feat(session): attach @ files to the current user encode`

---

### Task 5: README

**Files:** `README.md`, `README.zh-CN.md`

- [ ] `@` mentions workspace files; contents go to the model on submit; oversize/binary skipped with a toast.

- [ ] Commit `docs: document @ file mentions`
