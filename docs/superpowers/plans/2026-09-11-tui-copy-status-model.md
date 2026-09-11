# TUI `/copy` `/status` `/model` Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Users copy an assistant reply from an 8-row card, inspect session status on a read-only card, and switch the current session model from `[[models]]` in `config.toml` without writing the file back.

**Architecture:** Parse `[[models]]` independently of startup `model`. `SessionCommand::SetModel` updates session `ProviderScope.model` and `SamplerCommand::UpdateModel`. TUI overlays follow `set_help_overlay`: `set_copy_overlay` / `set_status_overlay` / `set_model_overlay`. Clipboard reuses `tui/clipboard.rs`.

**Tech Stack:** Existing slash table, 8-row cards, sampler actor, ratatui.

## Global Constraints

- Spec: `docs/superpowers/specs/2026-09-11-tui-copy-status-model-design.md`
- Depends on chrome scrollbar helper `scrollbar_thumb`. If chrome is not merged yet, draw these cards with `MAX_BODY_ROWS` and no gutter; chrome’s later wiring will pick them up the same way as help/resume.
- Do not fetch `{base_url}/models` for the picker. `model_discovery` still only fills the **selected** model's window.
- Do not write `config.toml` on switch. No Ctrl+M (TTY maps it to Enter).
- Overlay group: copy / status / model / rename / queue are mutually exclusive. This plan only adds the first three. For **each** new overlay, update all of: `modal_overlay_open`, `slash_card_open` (must stay false while these are open), `dispatch_key` (after skills), `footer_context_hint`, `allocate_screen` `slash_rows: … .max(copy_rows).max(status_rows).max(model_rows)` (forgetting this clips the card to 0), paste swallow, `begin_text_selection` early return, `input_focused`, outside-click swallow. Insert after skills, before slash.
- Slash order after this plan (rename/queue still missing): `… /skills /copy /status /model /exit`
- Busy = `PromptQueueView::busy` or compact/rewind/skills reload.

---

### Task 1: `[[models]]` catalog load

**Files:**
- Modify: `crates/nanobuild/src/config.rs`
- Test: `crates/nanobuild/tests/cli_config.rs` (or `config` unit tests in `config.rs`)

**Interfaces:**
- Consumes: `~/.nanobuild/config.toml`
- Produces:

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelCatalogEntry {
    pub id: String,
    pub name: String,
    pub context_window: Option<u64>,
    pub max_completion_tokens: Option<u32>,
}

pub fn load_model_catalog(path: &Path, current_model: &str) -> Result<Vec<ModelCatalogEntry>, String>
```

- Missing file → `Ok(vec![ModelCatalogEntry { id: current_model, name: current_model, ..None }])`
- Bad TOML / all empty ids → `Err(short message)`
- Duplicate ids: last wins; caller toasts `duplicate model id: {id}` once (return the list plus a `Vec<String>` of duplicate ids, or include duplicates in the error-free list and a `warnings: Vec<String>`). Prefer:

```rust
pub struct ModelCatalogLoad {
    pub entries: Vec<ModelCatalogEntry>,
    pub warnings: Vec<String>,
}
```

`id` trim nonempty required. `name` defaults to `id`.

- [ ] **Step 1: Write failing tests** with a temp toml containing two `[[models]]` and a duplicate id; missing file; invalid toml.

- [ ] **Step 2: Run `cargo test -p nanobuild --test cli_config` (or lib) to see FAIL**

- [ ] **Step 3: Implement `FileConfig.models: Vec<ModelFileEntry>`** (`id`, optional `name`, optional windows). Do not change startup `AppConfig.model` resolution.

- [ ] **Step 4: Tests PASS**

- [ ] **Step 5: Commit** `feat(config): load [[models]] catalog from config.toml`

---

### Task 2: Slash parse + menu + help

**Files:**
- Modify: `crates/nanobuild/src/input.rs` (`SlashCommand`, `parse_input`, `BUILTIN_SLASH_NAMES`)
- Modify: `crates/nanobuild/src/tui/slash.rs` (`COMMANDS`)
- Test: `crates/nanobuild/src/input.rs`, `slash.rs`, `session_ui_tests.rs`

**Interfaces:**
- Produces:

```rust
SlashCommand::Copy, // /copy and /copy last both open the same card (newest focused)
SlashCommand::Status,
SlashCommand::Model { id: Option<String> },
```

`/copy` and `/copy last` → `Copy`. `/copy foo` → `InvalidUsage { command: "/copy", usage: "/copy [last]" }`.
`/status` extra args → `InvalidUsage { command: "/status", usage: "/status" }`.
`/model` → `Model { id: None }`. `/model grok-3` → `Model { id: Some("grok-3") }`. Two tokens after command → InvalidUsage `/model [id]`.

- [ ] **Step 1: Failing parse + `slash_matches("/")` contains `/copy` `/status` `/model` before `/exit`**

- [ ] **Step 2: Run FAIL**

- [ ] **Step 3: Implement.** Help overlay picks commands from `slash_commands()`, so `/help` updates automatically.

- [ ] **Step 4: PASS** including `BUILTIN_SLASH_NAMES` contains `copy`,`status`,`model`

- [ ] **Step 5: Commit** `feat(tui): parse /copy /status /model slash commands`

---

### Task 3: `SetModel` through session + sampler

**Files:**
- Modify: `crates/nanobuild-sampler/src/handle.rs` (`SamplerCommand::UpdateModel { model, context_window, max_completion_tokens }`)
- Modify: `crates/nanobuild-sampler/src/actor.rs` (apply onto `config` after discovery finished; if `context_window`/`max_completion_tokens` Some, set runtime + overridden flags; if both None, keep window and optionally re-run discovery for the new id using existing discovery path)
- Modify: `crates/nanobuild-shell/src/session/commands.rs` (`SessionCommand::SetModel { model, context_window, max_completion_tokens, respond_to: oneshot::Sender<Result<(), String>> }`)
- Modify: `crates/nanobuild-shell/src/session/actor.rs` (busy → `Err("busy")`; else update `turn_ctx` provider_scope.model and sampler)
- Modify: `crates/nanobuild-shell/src/session/handle.rs` (public `set_model` wrapper)
- Modify: `crates/nanobuild-shell/src/session/mod.rs` / actor — `TurnCtx.provider_scope` is already a field; update it on the actor. Running turns already cloned it.
- Test: `crates/nanobuild-shell/tests/turn_loop.rs` or a focused session test: idle SetModel then next prompt uses new model id in the encoded request; busy SetModel returns `busy`.

**Interfaces:**
- Consumes: catalog entry
- Produces: next `ConversationRequest.model` == new id; TUI `set_model`

Look up where `TurnCtx` stores `ProviderScope` (likely `turn_ctx.provider_scope`). Update it in the actor mailbox thread. `build_request` must read the updated scope.

`TurnCtx.provider_scope` is an owned `ProviderScope` on the session actor (not `Arc<Mutex<_>>`). Running turns receive a clone at `start_turn`; SetModel only affects the **next** turn. Do not wrap it in a mutex.

Sampler `config` is `None` until `DiscoveryFinished`. `UpdateModel` must queue if `config` is still `None`. When `DiscoveryFinished` arrives, apply any **pending** `UpdateModel` **after** storing `discovered` so startup discovery cannot revert a user switch (patch `discovered.model` / `provider_scope.model` and optional window fields, then `config = Some(discovered)`).

- [ ] **Step 1: Failing test** — after SetModel, `ConversationRequest.model` on the next sample is the new id.

- [ ] **Step 2: FAIL**

- [ ] **Step 3: Implement commands. Do not persist to config.toml.**

- [ ] **Step 4: PASS**

- [ ] **Step 5: Commit** `feat(session): switch model for the current session`

---

### Task 4: Copy overlay + clipboard

**Files:**
- Modify: `crates/nanobuild/src/tui/mod.rs` (`SessionView::set_copy_overlay(&mut self, overlay: Option<CopyOverlay>) -> bool` default false)
- Modify: `crates/nanobuild/src/session_ui.rs` (`CopyOverlay { selected: usize, items: Vec<String> }` — full assistant contents, newest first, skip empty)
- Modify: `crates/nanobuild/src/tui/app.rs` (state, `modal_overlay_open`, dispatch after skills, draw card title `Copy`, Enter copies `items[selected]` via existing clipboard worker, toast `Copied assistant reply` / clipboard errors, Esc closes)
- Modify: `crates/nanobuild/src/session_ui.rs` handle `SlashCommand::Copy` — if TUI returns true, don't dump; else clipboard last assistant or system `no assistant reply to copy`
- Test: `crates/nanobuild/src/tui/app.rs`

**Interfaces:**
- Consumes: transcript ConversationItems
- Produces: clipboard text = full assistant content

- [ ] **Step 1: Failing tests**
  - no assistant → toast `no assistant reply to copy`, overlay None
  - two assistants → overlay open, selected 0 is the newest
  - Enter calls clipboard with the newest full content (not truncated preview)
  - overlay is `modal_overlay_open` (Ctrl+D does not EOF; outside click swallowed)

- [ ] **Step 2: FAIL**

- [ ] **Step 3: Implement.** Collect assistants from `transcript` items newest-first. Preview = first line truncated to inner width. `j`/`k`/arrows/page move selection.

- [ ] **Step 4: PASS**

- [ ] **Step 5: Commit** `feat(tui): add /copy overlay for assistant replies`

---

### Task 5: Status overlay

**Files:**
- Modify: `crates/nanobuild/src/tui/mod.rs` `set_status_overlay`
- Modify: `crates/nanobuild/src/session_ui.rs` build six rows from live session (model, permission label via existing helper, tokens, jsonl stem, shortened cwd, `Url::parse(base_url).host_str()`)
- Modify: `crates/nanobuild/src/tui/app.rs`
- Test: `app.rs` — rows contain host, do not contain api key even if `base_url` has userinfo; extra `/status x` is InvalidUsage

**Interfaces:**
- `StatusOverlay { selected: usize, lines: Vec<(String, String)> }` label/value

- [ ] **Step 1: Failing tests** for six labels and secret stripping (`https://user:secret@api.example.com/v1` → host `api.example.com`, no `secret`)

- [ ] **Step 2: FAIL**

- [ ] **Step 3: Implement.** Read-only; Enter swallowed. NullView: system lines of the same six fields.

- [ ] **Step 4: PASS**

- [ ] **Step 5: Commit** `feat(tui): add /status overlay`

---

### Task 6: Model overlay + reload + `/model <id>`

**Files:**
- Modify: `crates/nanobuild/src/tui/mod.rs` `set_model_overlay`
- Modify: `crates/nanobuild/src/session_ui.rs` — keep `ModelCatalogLoad` in UI state; on `/model` reload from `config_path`; on `/model id` call `SetModel` if id in catalog or equals current
- Modify: `crates/nanobuild/src/tui/app.rs`
- Test: reload sees a newly written `[[models]]` without restarting the process; unknown id toasts `unknown model`; busy toasts `busy`; switching current id only closes the card

- [ ] **Step 1: Failing tests** with temp HOME / `NANOBUILD_HOME`

- [ ] **Step 2: FAIL**

- [ ] **Step 3: Implement.** Catalog empty/missing → single current model, no toast. Bad toml → toast `config.toml: …`, keep last good catalog. Duplicate warning toast once. Current row prefix `› `. Footer `set_model` immediately on success.

- [ ] **Step 4: PASS** including “Ctrl+M is still Enter” regression: `ctrl_char(..., 'm')` is **not** bound.

- [ ] **Step 5: Commit** `feat(tui): add /model overlay from [[models]]`

---

### Task 7: README

**Files:** `README.md`, `README.zh-CN.md`

- [ ] Document `[[models]]`, `/copy`, `/status`, `/model` session-only, catalog from file not URL.

- [ ] Commit `docs: document /copy /status /model and [[models]]`
