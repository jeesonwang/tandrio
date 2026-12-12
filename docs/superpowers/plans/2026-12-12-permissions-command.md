# `/permissions` Command Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add a `/permissions [default|accept-edits|auto|always-approve]` slash command with a 4-row TUI bottom selection card, replacing the removed `/accept-edits`, `/auto`, and `/always-approve` top-level slash commands.

**Architecture:** Mirror the existing `/effort` and `/model` bottom selection card pattern: `OverlayOpen::Permissions { current: PermissionMode }` opens a 4-row `Permissions` card above the composer that marks the active mode with `› ` and emits `InputEvent::Line("/permissions <mode>")` on `Enter` (or closes silently when confirming the already-active row). `crates/shell` owns shared parsing (`SlashCommand::Permissions { mode: Option<PermissionMode> }`) and catalog entries, while `crates/acp` and `crates/tandrio` execute idempotent mode updates through their existing config/effective-permission pipelines.

**Tech Stack:** Rust, Ratatui, Crossterm, Tokio (`crates/shell`, `crates/acp`, `crates/tandrio`).

**Spec:** `docs/superpowers/specs/2026-12-12-permissions-command-design.md`

## Global Constraints

- Exact slash usage string: `/permissions [default|accept-edits|auto|always-approve]`.
- Exact four mode rows in order:
  1. `default` — `Ask before edits and commands` (`PermissionMode::Default`)
  2. `accept-edits` — `Auto-approve file edits` (`PermissionMode::AcceptEdits`)
  3. `auto` — `Auto-approve workspace edits and safe tools` (`PermissionMode::Auto`)
  4. `always-approve` — `Skip all permission prompts` (`PermissionMode::Bypass`)
- Exact TUI slash entry: command `"/permissions"`, help `"Switch permission mode for this session"`, tab `"/permissions "`, ghost `" [default|accept-edits|auto|always-approve]"`.
- Exact shared `BUILTIN_COMMANDS` entry: `("permissions", "Show or set permission mode", Some("[default|accept-edits|auto|always-approve]"))`.
- Remove `/always-approve`, `/accept-edits`, and `/auto` from `SlashCommand`, `BUILTIN_SLASH_NAMES`, `BUILTIN_COMMANDS`, and TUI `COMMANDS`; no hidden backwards-compatibility aliases.
- Root-only in subagent views (`is_subagent_allowed_command` returns `false` for `SlashCommand::Permissions`); never persist permission mode to `config.toml`; keep `Shift+Tab` and `/settings` unchanged.
- Follow `rust-dev` budget: one `cargo` process at a time, `--message-format short`, targeted `-p` test filters during iteration, no `--release` or `cargo clean`.

## Review Focus

1. **Legacy commands & near-miss mode tokens (`/auto`, `/always-approve`, `/accept-edits`, `/permissions bypass`, `/permissions AUTO`)**: Old commands parse as `SlashCommand::Unknown` (`unknown command: /auto`) rather than being sent to the LLM as user prompts; non-canonical mode tokens (`bypass`, `always-allow`, `accept-edit`, uppercase `AUTO`, or extra tokens) return `SlashCommand::InvalidUsage` with `/permissions [default|accept-edits|auto|always-approve]`. (Pinned in Task 2 `parse_permissions_and_reject_removed_permission_commands` and Task 3 `slash_permissions_sets_modes_idempotently_and_rejects_removed_commands`.)
2. **Idempotent direct `/permissions <mode>` vs old toggle behavior**: Running `/permissions auto` twice in a row keeps `auto` active instead of toggling back to `default`, and closes any open `Permissions` card. (Pinned in Task 2 `acp_permissions_command_reads_and_sets_modes_idempotently` and Task 3 `slash_permissions_sets_modes_idempotently_and_rejects_removed_commands`.)
3. **Untrusted workspace effective-mode downgrade (`WorkspaceTrust::Untrusted`)**: Opening `/permissions` in an untrusted workspace marks `› default` (the effective mode, not a suppressed configured flag), and running `/permissions always-approve` refreshes trust and toasts `✓ Permission mode: Default` instead of falsely claiming `⚠ Always-approve ON`. (Pinned in Task 3 `permissions_command_respects_untrusted_workspace_effective_mode`.)
4. **Subagent view isolation**: In an active subagent view, `/` completion and argument ghost hide `/permissions`, and manually submitting `/permissions` or `/permissions auto` toasts `"Only available in root session"` while preserving the composer draft and root permission flags. (Pinned in Task 2 `parse_subagents_and_agents_reject_extra_args_and_filter_subagent_scope` and Task 3 `subagent_slash_menu_filters_forbidden_and_blocks_manual_forbidden_submit`.)
5. **Overlay collisions, resize, mouse click/wheel & `Shift+Tab` sync**: Opening `Permissions` dismisses peer cards/modals; incoming tool permission prompts, `/rewind`, `/delete`, `Ctrl+C`, or `Shift+Tab` (`InputEvent::CyclePermission`) dismiss `Permissions` so a stale `› ` marker never lingers; mouse clicks select the clicked row accurately. (Pinned in Task 1 `modal_cases`, `permissions_card_mouse_click_and_enter_behavior`, and Task 3 `shift_tab_closes_open_permissions_card`.)

## File Structure

- Create: `crates/tandrio/src/tui/overlays/permissions.rs` — 4-row `PermissionsState` bottom card state, key handler, mouse-aligned row renderer, and `PERMISSION_CHOICES` table.
- Modify: `crates/shell/src/session/config_commit.rs` — `PermissionMode::as_slash_str` and `PermissionMode::parse_slash` helpers.
- Modify: `crates/shell/src/slash_commands.rs` — Replace `AlwaysApprove` / `AcceptEdits` / `Auto` with `Permissions { mode: Option<PermissionMode> }` in `SlashCommand`, `parse_input`, `BUILTIN_SLASH_NAMES`, `BUILTIN_COMMANDS`, and unit tests.
- Modify: `crates/shell/tests/auto_mode_transition.rs` — Update `/auto` parser assertion to `/permissions auto`.
- Modify: `crates/acp/src/commands.rs` & `crates/acp/tests/auto_and_small_model.rs` — Execute `SlashCommand::Permissions { mode }` in ACP (query when `None`, idempotent set when `Some`) and update ACP integration test.
- Modify: `crates/tandrio/src/ui/overlay.rs`, `crates/tandrio/src/tui/overlays/mod.rs`, `crates/tandrio/src/tui/app.rs`, `crates/tandrio/src/tui/app/{cards.rs,chrome.rs,completion.rs,frame.rs,input.rs,mouse.rs,mouse_selection.rs,overlay_commands.rs,policy.rs,session_view.rs,terminal_event.rs}` — Wire `OverlayKind::Permissions`, `OverlayOpen::Permissions`, `OverlayLayout::permissions_rows`, card rendering, action hints, peer dismissal, and mouse/key routing.
- Modify: `crates/tandrio/src/tui/slash.rs`, `crates/tandrio/src/session_ui/{commands.rs,input.rs}`, and TUI/session tests (`tui/input_box.rs`, `tui/app/tests/{composer.rs,hints.rs,modals.rs,overlay_layout.rs,subagents.rs}`, `session_ui/mod.rs`, `session_ui_tests.rs`) — Replace the three removed TUI slash entries with `/permissions`, handle `/permissions` in `SessionRuntime`, and cover all 5 Review Focus cases.

---

### Task 1: TUI `Permissions` Bottom Selection Card Overlay

**Files:**
- Create: `crates/tandrio/src/tui/overlays/permissions.rs`
- Modify: `crates/shell/src/session/config_commit.rs:20-45`
- Modify: `crates/tandrio/src/tui/mod.rs:38-45`
- Modify: `crates/tandrio/src/ui/overlay.rs:16-36,95-150`
- Modify: `crates/tandrio/src/tui/overlays/mod.rs`
- Modify: `crates/tandrio/src/tui/app.rs:757-777`
- Modify: `crates/tandrio/src/tui/app/{cards.rs,chrome.rs,completion.rs,frame.rs,input.rs,mouse.rs,mouse_selection.rs,overlay_commands.rs,policy.rs,session_view.rs,terminal_event.rs}`
- Test: `crates/tandrio/src/tui/app/tests/{modals.rs,hints.rs,overlay_layout.rs,rendering.rs}`

**Interfaces:**
- Consumes: `shell::PermissionMode::{Default, AcceptEdits, Auto, Bypass}`, `crate::tui::card::plain_selection_row_with_detail`.
- Produces:
  - `shell::PermissionMode::as_slash_str(self) -> &'static str` and `shell::PermissionMode::parse_slash(raw: &str) -> Option<Self>` in `crates/shell/src/session/config_commit.rs`
  - `OverlayKind::Permissions` and `OverlayOpen::Permissions { current: shell::PermissionMode }` in `crates/tandrio/src/ui/overlay.rs`
  - `pub(crate) mod permissions;` + `PermissionsState` + `PERMISSION_CHOICES: [(shell::PermissionMode, &'static str, &'static str); 4]` in `crates/tandrio/src/tui/overlays/permissions.rs` (re-exported as `pub(crate) use overlays::permissions::PERMISSION_CHOICES;` in `crates/tandrio/src/tui/mod.rs`)
  - `OverlayHost::permissions: Option<PermissionsState>` and `OverlayLayout::permissions_rows: usize`

- [ ] **Step 1: Write failing unit tests for `PermissionMode` slash tokens and the `Permissions` TUI card**

Add to `crates/tandrio/src/tui/app/tests/modals.rs`:
```rust
#[test]
fn permissions_card_enter_on_current_closes_without_command() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Permissions {
        current: shell::PermissionMode::Auto,
    }));
    let _ = v.draw();
    assert!(buffer_has(&v, "Permissions"), "{}", v.test_backend());
    assert!(buffer_has(&v, "› auto"), "{}", v.test_backend());
    assert!(
        buffer_has(&v, "Auto-approve workspace edits and safe tools"),
        "{}",
        v.test_backend()
    );
    assert!(v.handle_crossterm(key_enter()).is_none());
    assert!(v.overlays.permissions.is_none());
}

#[test]
fn permissions_card_mouse_click_and_enter_behavior() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.overlay(OverlayCommand::Open(OverlayOpen::Permissions {
        current: shell::PermissionMode::Default,
    }));
    let _ = v.draw();
    let layout = v.geometry.card_layout.clone().expect("permissions card layout");
    assert_eq!(layout.row_hits.len(), 4);
    let (_, row_rect) = layout.row_hits[3];
    assert!(v
        .handle_crossterm(mouse_down(row_rect.x + 1, row_rect.y))
        .is_none());
    assert_eq!(v.overlays.permissions.as_ref().map(|s| s.selected), Some(3));
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::Line(ref line)) if line == "/permissions always-approve"
    ));
}
```
Also add `(OverlayKind::Permissions, OverlayOpen::Permissions { current: shell::PermissionMode::Auto })` to `modal_cases()` and `OverlayKind::Permissions` to `lightweight_operation_cards_stay_above_the_composer` in `crates/tandrio/src/tui/app/tests/overlay_layout.rs`, add `OverlayOpen::Permissions { current: shell::PermissionMode::Auto }` to `operation_cards_keep_expected_placement_and_mouse_targets_aligned` in `crates/tandrio/src/tui/app/tests/rendering.rs`, and assert `action_text(&v, 80) == "Enter select · Esc close"` when `v.overlays.permissions` is open in `crates/tandrio/src/tui/app/tests/hints.rs`.

- [ ] **Step 2: Run targeted TUI tests to verify compilation fails on missing `OverlayOpen::Permissions`**

Run: `cargo test -p tandrio --lib tui::app::tests::modals::permissions_card --message-format short`
Expected: FAIL to compile (`no variant or associated item named Permissions found for enum OverlayOpen`).

- [ ] **Step 3: Implement `PermissionMode::{as_slash_str, parse_slash}` and wire `PermissionsState` across TUI overlays**

1. In `crates/shell/src/session/config_commit.rs`, add `pub const fn as_slash_str(self) -> &'static str` (`"default"`, `"accept-edits"`, `"auto"`, `"always-approve"`) and `pub fn parse_slash(raw: &str) -> Option<Self>` matching those exact four strings.
2. Create `crates/tandrio/src/tui/overlays/permissions.rs` modeled on `overlays/effort.rs`:
   - `pub const PERMISSION_CHOICES: [(shell::PermissionMode, &'static str, &'static str); 4]` with the 4 modes and exact descriptions from Global Constraints.
   - `PermissionsState { pub current: shell::PermissionMode, pub selected: usize }` with `PermissionsState::new(current)` selecting the index matching `current`.
   - `handle_key` (`Up`/`k`/`K`, `Down`/`j`/`J`, `PageUp`, `PageDown`, `Esc`, `Enter`), `move_selection`, `is_current`, `submit` (returns `None` if current, else `Some(InputEvent::Line(format!("/permissions {}", mode.as_slash_str())))`), and `render(state, content_w)` formatting `label` as `format!("{prefix}{token:<15}")` when `content_w > 18` else `format!("{prefix}{token}")` via `plain_selection_row_with_detail(&label, detail, content_w, true)`.
3. Wire `OverlayKind::Permissions`, `OverlayOpen::Permissions { current: shell::PermissionMode }`, `OverlayHost::permissions`, and `OverlayLayout::permissions_rows` in every place `overlays.effort` participates: `ui/overlay.rs`, `tui/overlays/mod.rs` (`open`, `close`, `close_all`, `is_open`, `handle_key` with `close_current` on `Enter` / `Esc`, `move_selection`, `layout`, `dismiss_peers`), `tui/app/cards.rs` (`card_title = "Permissions"`), `tui/app/frame.rs` (`fixed_slash_rows.max(permissions_rows)` and `use super::overlays::permissions as permissions_overlay` if needed in `app.rs`), `tui/app/overlay_commands.rs`, `tui/app/policy.rs`, `tui/app/completion.rs`, `tui/app/input.rs`, `tui/app/terminal_event.rs` (ALL THREE places where `self.overlays.effort` appears: subagent `Ctrl+C`, root `Ctrl+C`, and `Event::Paste(_)`), `tui/app/mouse.rs` (wheel + `idx < 4` click), `tui/app/mouse_selection.rs`, `tui/app/chrome.rs` (`"Enter select"` / `"Esc close"`), `tui/app/session_view.rs`, and `tui/app.rs`.

- [ ] **Step 4: Run targeted TUI tests to verify they pass**

Run: `cargo test -p tandrio --lib tui::app::tests::modals::permissions_card --message-format short && cargo test -p tandrio --lib tui::app::tests::overlay_layout:: --message-format short && cargo test -p tandrio --lib tui::app::tests::rendering::operation_cards_keep_expected_placement_and_mouse_targets_aligned -- --exact --message-format short && cargo test -p tandrio --lib tui::app::tests::hints::model_and_effort_hints_only_advertise_select_and_close --message-format short`
Expected: PASS (all named tests run and succeed).

- [ ] **Step 5: Commit Task 1**

```bash
git add crates/shell/src/session/config_commit.rs crates/tandrio/src/ui/overlay.rs crates/tandrio/src/tui/
git commit -m "feat(tui): add Permissions bottom selection card overlay"
```

---

### Task 2: Shared `/permissions` Parser, Catalog & ACP Command Execution

**Files:**
- Modify: `crates/shell/src/slash_commands.rs:4-224,413-505,565-605,986-1022`
- Modify: `crates/shell/tests/auto_mode_transition.rs:1072-1080`
- Modify: `crates/acp/src/commands.rs:197-200,267-290`
- Modify: `crates/acp/tests/commands.rs:36-67`
- Modify: `crates/acp/tests/auto_and_small_model.rs:454-466`

**Interfaces:**
- Consumes: `crate::PermissionMode::{as_slash_str, parse_slash}` from Task 1.
- Produces:
  - `pub const PERMISSIONS_USAGE: &str = "/permissions [default|accept-edits|auto|always-approve]";` in `crates/shell/src/slash_commands.rs`
  - `SlashCommand::Permissions { mode: Option<crate::PermissionMode> }` (replacing removed `AlwaysApprove`, `AcceptEdits`, `Auto`)
  - Updated `BUILTIN_SLASH_NAMES` & `BUILTIN_COMMANDS` (`"permissions"` added; `"always-approve"`, `"accept-edits"`, `"auto"` removed)
  - `CommandExecutor::permissions(&self, cell: &SessionCell, mode: Option<PermissionMode>) -> AcpResult<CommandResult>` in `crates/acp/src/commands.rs`

- [ ] **Step 1: Write failing parser and ACP tests for `/permissions` and removed commands**

1. In `crates/shell/src/slash_commands.rs` (`mod tests`), add `parse_permissions_and_reject_removed_permission_commands`:
   - `/permissions` and `/permissions   ` -> `SlashCommand::Permissions { mode: None }`
   - `/permissions default`, `/permissions accept-edits`, `/permissions auto`, `/permissions always-approve` -> matching `Some(PermissionMode::...)`
   - `/permissions bypass`, `/permissions always-allow`, `/permissions accept-edit`, `/permissions AUTO`, `/permissions auto extra` -> `SlashCommand::InvalidUsage { command: "/permissions", usage: PERMISSIONS_USAGE }`
   - `/auto`, `/accept-edits`, `/always-approve` -> `SlashCommand::Unknown(...)`
   - Update `shared_parser_preserves_whitespace_and_permissive_commands`, `builtin_slash_names_cover_parse_aliases`, and `parse_subagents_and_agents_reject_extra_args_and_filter_subagent_scope` (assert `!is_subagent_allowed_command` for `/permissions` and `/permissions auto`).
   - Update `crates/shell/tests/auto_mode_transition.rs:1073-1079` to assert `parse_input("/permissions auto")` -> `SlashCommand::Permissions { mode: Some(PermissionMode::Auto) }` and `BUILTIN_SLASH_NAMES.contains(&"permissions")` + `!BUILTIN_SLASH_NAMES.contains(&"auto")`.
2. In `crates/acp/tests/commands.rs:36-67` (`commands_and_skills_refresh_catalog`), assert `"permissions"` is present with hint `Some("[default|accept-edits|auto|always-approve]")` and `"auto"`, `"accept-edits"`, `"always-approve"` are absent from `catalog_names`.
3. In `crates/acp/tests/auto_and_small_model.rs:454-461`, replace `/auto` toggle assertions with `acp_permissions_command_reads_and_sets_modes_idempotently` checks:
   - `executor.execute("/permissions", &cell)` -> `"permission mode default"`
   - `executor.execute("/permissions auto", &cell)` -> `"permission mode auto"` (`snap.mode == PermissionMode::Auto`)
   - Second `executor.execute("/permissions auto", &cell)` -> still `"permission mode auto"` (idempotent, does not toggle off!)
   - `executor.execute("/permissions always-approve", &cell)` -> `"permission mode always-approve"` (`snap.mode == PermissionMode::Bypass`)
   - `executor.execute("/permissions default", &cell)` -> `"permission mode default"` (`snap.mode == PermissionMode::Default`)
   - `executor.execute("/auto", &cell)` -> `"unknown command: /auto"`

- [ ] **Step 2: Run `shell` and `acp` tests to verify they fail**

Run: `cargo test -p shell --lib slash_commands --message-format short`
Expected: FAIL to compile (`no variant named Permissions found for enum SlashCommand`).

- [ ] **Step 3: Implement `/permissions` in `crates/shell/src/slash_commands.rs` and `crates/acp/src/commands.rs`**

1. In `crates/shell/src/slash_commands.rs`:
   - Remove `AlwaysApprove`, `AcceptEdits`, `Auto` from `SlashCommand`; add `Permissions { mode: Option<crate::PermissionMode> }`.
   - Define `pub const PERMISSIONS_USAGE: &str = "/permissions [default|accept-edits|auto|always-approve]";`.
   - In `parse_input`, remove `"/always-approve"`, `"/accept-edits"`, `"/auto"` arms and add `"/permissions"` matching `(parts.next(), parts.next())`: `(None, _)` -> `Permissions { mode: None }`, `(Some(raw), None)` -> `PermissionMode::parse_slash(raw).map(|m| Permissions { mode: Some(m) }).unwrap_or(InvalidUsage { command: "/permissions", usage: PERMISSIONS_USAGE })`, `_` -> `InvalidUsage`.
   - Replace `"always-approve"`, `"accept-edits"`, `"auto"` with `"permissions"` in `BUILTIN_SLASH_NAMES` and with `("permissions", "Show or set permission mode", Some("[default|accept-edits|auto|always-approve]"))` in `BUILTIN_COMMANDS`.
2. In `crates/acp/src/commands.rs`:
   - Replace `AlwaysApprove` / `AcceptEdits` / `Auto` arms and `toggle_mode` with `SlashCommand::Permissions { mode } => self.permissions(cell, mode).await`.
   - `permissions`: when `mode` is `None`, read `cell.handle().config_snapshot().await` and return `Ok(done(format!("permission mode {}", snapshot.mode.as_slash_str())))`; when `Some(target)`, map `target` to ACP config `"mode"` value (`Bypass` -> `"bypass"`, others `target.as_slash_str()`), call `cell.apply_config("mode", config_val).await?`, and return `Ok(done(format!("permission mode {}", target.as_slash_str())))`.

- [ ] **Step 4: Run `shell` and `acp` tests to verify they pass**

Run: `cargo test -p shell --lib slash_commands --message-format short && cargo test -p shell --test auto_mode_transition layer3_never_passes_automatic_only_fence_and_child_inherits_auto -- --exact --message-format short && cargo test -p acp --test commands commands_and_skills_refresh_catalog -- --exact --message-format short && cargo test -p acp --test auto_and_small_model acp_projects_small_model_separates_attachments_and_verifies_remote_edits -- --exact --message-format short`
Expected: PASS.

- [ ] **Step 5: Commit Task 2**

```bash
git add crates/shell/src/slash_commands.rs crates/shell/tests/auto_mode_transition.rs crates/acp/src/commands.rs crates/acp/tests/commands.rs crates/acp/tests/auto_and_small_model.rs
git commit -m "feat(slash): replace legacy permission toggles with /permissions in shell and acp"
```

---

### Task 3: TUI Slash Menu, `SessionRuntime` `/permissions` Wiring & Full Verification

**Files:**
- Modify: `crates/tandrio/src/tui/slash.rs:110-128,590-667,759-791,1092-1113,1178-1222`
- Modify: `crates/tandrio/src/session_ui/commands.rs:615-645`
- Modify: `crates/tandrio/src/session_ui/input.rs:712-727`
- Test: `crates/tandrio/src/tui/input_box.rs:1944-2014`
- Test: `crates/tandrio/src/tui/app/tests/{composer.rs,subagents.rs}`
- Test: `crates/tandrio/src/session_ui/mod.rs:3757-3776`
- Test: `crates/tandrio/src/session_ui_tests.rs:1502-1530,4420-4582`

**Interfaces:**
- Consumes: `OverlayKind::Permissions`, `OverlayOpen::Permissions`, `crate::tui::PERMISSION_CHOICES` from Task 1; `SlashCommand::Permissions { mode }` and `PERMISSIONS_USAGE` from Task 2.
- Produces: Complete end-to-end `/permissions` picker & direct mode switching in `tandrio` TUI and `NullView`.

- [ ] **Step 1: Update existing slash tests and write failing runtime tests for `/permissions`**

1. Update TUI slash table tests for the 24-entry `COMMANDS` table (`/permissions` replacing `/always-approve`, `/accept-edits`, `/auto`):
   - `crates/tandrio/src/tui/slash.rs`: `slash_matches_root_prioritizes_session_commands` (`names.len() == 24`), `slash_fuzzy_matches_command_subsequence_not_help` (`/ae` matches `["/subagents", "/agents", "/rename", "/changes"]`; `/pm` matches `/permissions`; `/permissions ` argument ghost is `"[default|accept-edits|auto|always-approve]"`), `command_descriptions_match_expected_copy_without_renaming_commands`, `slash_matches_includes_skill_rows_after_builtins` (`/re` matches `["/resume", "/rewind", "/reload", "/rename", "/review"]`), `slash_matches_for_subagent_hides_root_only_commands` (assert `/permissions` hidden and `slash_argument_ghost_for_scope("/permissions ", 13, true) == ""`).
   - `crates/tandrio/src/tui/input_box.rs`: replace `/accept-edits` with `/permissions` in `slash_select_changes_index_without_submitting` and drop the `/always-approve` step from `/re` in `slash_overlay_includes_skill_rows`.
   - `crates/tandrio/src/tui/app/tests/composer.rs`: update `slash_fuzzy_accept_edits_and_argument_ghost` to verify `/pm` fuzzy-matches `/permissions` and `/permissions ` renders the argument ghost `[default|accept-edits|auto|always-approve]`.
   - `crates/tandrio/src/tui/app/tests/subagents.rs`: replace `"/always-approve"` with `"/permissions"` in `forbidden` and add `"/permissions"` and `"/permissions auto"` to `forbidden_cmd`.
   - `crates/tandrio/src/session_ui/mod.rs:3757-3776`: replace `"/always-approve"` -> `"/permissions default"` and `"/accept-edits"` -> `"/permissions accept-edits"`.
2. In `crates/tandrio/src/session_ui_tests.rs`, update `parse_slash_commands` and replace lines `4420-4581` with comprehensive tests:
   - `slash_permissions_sets_modes_idempotently_and_rejects_removed_commands`: verifies `/permissions always-approve`, `/permissions auto` (twice in a row stays `auto`), `/permissions accept-edits`, `/permissions default`, `/permissions` (in `NullView` prints the 4 choices with `› default`), and `/auto` / `/accept-edits` / `/always-approve` emit `"unknown command: ..."` without changing permission flags or sending model turns.
   - `permissions_command_respects_untrusted_workspace_effective_mode`: in an untrusted workspace (`WorkspaceTrust::Untrusted`) started with `bypass = true`, `/permissions` opens `OverlayOpen::Permissions { current: PermissionMode::Default }`, and `/permissions always-approve` records `"✓ Permission mode: Default"` instead of `"⚠ Always-approve ON"`.
   - `shift_tab_closes_open_permissions_card`: opening `/permissions` on a `TuiView` and dispatching `InputEvent::CyclePermission` closes `OverlayKind::Permissions` so no stale `› ` marker remains open.

- [ ] **Step 2: Run `tandrio` check to verify failure before runtime implementation**

Run: `cargo check -p tandrio --tests --message-format short`
Expected: FAIL in `crates/tandrio/src/session_ui/commands.rs` (`AlwaysApprove` / `AcceptEdits` / `Auto` removed and `SlashCommand::Permissions` unhandled).

- [ ] **Step 3: Implement `/permissions` in `crates/tandrio/src/tui/slash.rs`, `session_ui/commands.rs`, and `session_ui/input.rs`**

1. In `crates/tandrio/src/tui/slash.rs`, replace the `/always-approve`, `/accept-edits`, and `/auto` entries in `COMMANDS` with:
   ```rust
   SlashEntry {
       command: "/permissions",
       help: "Switch permission mode for this session",
       tab: "/permissions ",
       ghost: " [default|accept-edits|auto|always-approve]",
   },
   ```
2. In `crates/tandrio/src/session_ui/commands.rs`:
   - Remove now-unused imports `permission_auto_kind`, `permission_auto_notice`, `permission_toggle_kind`, `permission_toggle_notice` (lines 20-21) so `cargo clippy -- -D warnings` stays clean (keep the `pub fn` helpers in `crates/tandrio/src/tui/render.rs` untouched).
   - In `handle_line_with_route`, replace the `AlwaysApprove`, `AcceptEdits`, and `Auto` match arms with `ParsedInput::Slash(SlashCommand::Permissions { mode })`:
     - `None`:
       - `let (eff, _) = self.refresh_and_sync_effective_permission(view).await;`
       - `let current = shell::PermissionMode::from_flags(eff.0, eff.1, eff.2);`
       - Open `OverlayOpen::Permissions { current }`; if `OverlayAck::Unhosted`, emit each `(choice_mode, token, detail)` in `crate::tui::PERMISSION_CHOICES` via `view.system` (`"› {token} — {detail}"` for `current`, `"  {token} — {detail}"` otherwise).
     - `Some(target)`:
       - `let (bypass, accept_edits, auto_approve) = target.flags();`
       - `self.permission.apply_flags(bypass, accept_edits, auto_approve);`
       - `let (eff, _) = self.refresh_and_sync_effective_permission(view).await;`
       - `let _ = view.overlay(OverlayCommand::Close(OverlayKind::Permissions));`
       - `refresh_settings_if_open(self, view);`
       - `ephemeral_info(view, permission_cycle_notice(eff.0, eff.1, eff.2), permission_cycle_kind(eff.0, eff.1, eff.2));`
3. In `crates/tandrio/src/session_ui/input.rs` (`InputEvent::CyclePermission`), only add `let _ = view.overlay(OverlayCommand::Close(OverlayKind::Permissions));` so `Shift+Tab` never leaves a stale `Permissions` card open (do not call private `refresh_settings_if_open` from `input.rs`).

- [ ] **Step 4: Run targeted tests, then full verification (`check`, `test`, `clippy`, `fmt`)**

Run sequentially (one `cargo` invocation at a time):
1. `cargo test -p tandrio --lib tui::slash:: --message-format short`
2. `cargo test -p tandrio --lib tui::input_box::tests::slash_ --message-format short`
3. `cargo test -p tandrio --lib tui::app::tests::subagents::subagent_slash_menu_filters_forbidden_and_blocks_manual_forbidden_submit -- --exact --message-format short`
4. `cargo test -p tandrio --lib session_ui_tests::slash_permissions_sets_modes_idempotently_and_rejects_removed_commands -- --exact --message-format short`
5. `cargo test -p tandrio --lib session_ui_tests::permissions_command_respects_untrusted_workspace_effective_mode -- --exact --message-format short`
6. `cargo test -p tandrio --lib session_ui_tests::shift_tab_closes_open_permissions_card -- --exact --message-format short`
7. `cargo test -p tandrio --lib session_ui::tests::replacement_preserves_live_permission_mode -- --exact --message-format short`
8. `cargo clippy -p shell -p acp -p tandrio --all-targets --message-format short -- -D warnings`
9. `cargo fmt --check`
Expected: PASS with zero warnings and clean formatting.

- [ ] **Step 5: Commit Task 3**

```bash
git add crates/tandrio/ docs/superpowers/specs/2026-12-12-permissions-command-design.md docs/superpowers/plans/2026-12-12-permissions-command.md
git commit -m "feat(tandrio): add /permissions command picker and remove legacy permission toggles"
```
