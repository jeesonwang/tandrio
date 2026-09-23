# `/settings` Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add a `/settings` modal with six preferences: session permission mode, follow-up behavior, startup model, auto-compact threshold, Run/Edit default fold, and theme.

**Architecture:** Persisted enums live in `config.rs` and load with the existing CLI > env > file > default order. A pure `settings_menu` module owns row order and cycling. The session runtime applies a cycle, writes the file when that row is persisted, and refreshes an open Help-style modal. `TranscriptModel` reads `run_edit_cards` only when a `bash` or `search_replace` card is created or replayed. `terminal` theme changes the frame clear, assistant body foreground, and three `#030304` blends; every other color stays on the Oscura constants.

**Tech Stack:** Rust, `toml_edit`, ratatui `Color` / `Style`, existing `ModalListState` and `ModalWindowState`. No new crates.

**Spec:** [2026-09-23-tui-settings-design.md](../specs/2026-09-23-tui-settings-design.md). Read it before coding. Its §5 is the behavior source of truth and §7 names the tests.

修订：TUI 按键、粘贴和滚轮要在 `TuiView` 里把 Settings 接到和 Help 相同的路径。`/new` 与 `/resume` 的新采样器继承本进程当前压缩阈值。`theme` 用 `toml::Value` 接收，非字符串落入 `oscura`。打开设置时重复模型 id 走 `/model` 的 warning toast。`StreamingTail` 前景混色两个主题都保持现状。

## Global Constraints

- Labels and values are English: `Permission mode`, `Follow-up behavior`, `Startup model`, `Auto-compact threshold`, `Run and Edit cards`, `Theme`.
- Groups, in order: Agent, Models, Compaction, Appearance. Leaves in that same order.
- Permission cycle is exclusive and session-only: `default → accept-edits → always-approve → default`. Do not write a permission key. Reuse `cycle_permission_mode`, `permission_cycle_notice`, and `permission_cycle_kind`.
- Follow-up writes `follow_up_behavior` (`queue` / `steer`) and updates the in-memory route. Queued rows stay on their current channel.
- Startup model writes top-level `model` only. Do not call `SamplerHandle::update_model` or `view.set_model`.
- Threshold steps are `70, 80, 85, 90, 95`. Built-in default stays `85`. A value outside that list displays as-is; Enter picks the smallest step strictly greater than it, or `70` when none exists.
- `run_edit_cards` is `expanded` (default) or `collapsed`. It applies only to new and replayed `bash` and `search_replace`, including running, failed, and cancelled cards. Do not walk existing entries.
- `theme` is `oscura` (default) or `terminal`. Unknown strings load as the default and do not fail config load.
- Write failure toast is Danger: `config.toml: {error}`. The in-memory value stays put. Permission and follow-up keep their existing success toasts. The other four rows have no success toast.
- Startup load order stays CLI > `NANOBUILD_*` > file > built-in default. A cycle updates the file and this process. The next process still lets the CLI win.
- `terminal` sets the frame background to `Color::Reset` and assistant `LineStyle::Plain` / `LineStyle::Heading` foreground to `Color::Reset`. User-bar text stays `FG` `#E6E6E6` on `USER_BG` `#2A2F38`. Failed / writing / running / permission / syntax colors stay on the Oscura constants. `StreamingTail` foreground keeps today's blend, including the mix with `BACKGROUND` `#030304`, in both themes.
- One cargo invocation per step, one filter. `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target`. `--offline`. Never `cargo test --workspace`. Never `cargo test --bin nanobuild`.
- If cargo reports a stale `shell` rlib, touch the shell or nanobuild file you are already editing and rerun the same command. Do not commit a whitespace-only touch.
- Stage explicit paths. Commit `<type>: <description>`. No co-author trailer.
- rustc 1.85: name closure types when inference fails, and name lifetimes on returned spans.

## File map

| File | Responsibility |
| --- | --- |
| `crates/nanobuild/src/config.rs` | `ThemePreference`, `RunEditCards`, load fallback, top-level writes, startup-model read |
| `crates/nanobuild/src/settings_menu.rs` | Row order, labels, cycle functions, snapshot |
| `crates/nanobuild/src/input.rs` | `SlashCommand::Settings` |
| `crates/nanobuild/src/tui/slash.rs` | Slash palette entry |
| `crates/sampler/src/handle.rs` | `set_auto_compact_threshold_percent` on the shared runtime mutex |
| `crates/shell/src/session/commands.rs` | `SessionCommand::SetAutoCompactThreshold` |
| `crates/shell/src/session/actor.rs` | Apply that command on `turn_ctx.sampler` only |
| `crates/shell/src/session/handle.rs` | `SessionHandle::set_auto_compact_threshold` |
| `crates/nanobuild/src/ui/input_event.rs` | `InputEvent::CycleSetting` |
| `crates/nanobuild/src/ui/overlay.rs` | `OverlayKind::Settings`, open and refresh payloads |
| `crates/nanobuild/src/session_ui/runtime.rs` | Hold startup model, theme, run/edit, and the live compact percent |
| `crates/nanobuild/src/session_ui/session_ops.rs` | Factory copies the live compact percent into each new session |
| `crates/nanobuild/src/session_ui/commands.rs` | Open the modal, apply a cycle, refresh |
| `crates/nanobuild/src/tui/overlays/settings.rs` | Modal keys and paint |
| `crates/nanobuild/src/tui/overlays/mod.rs` | Host the modal next to Help |
| `crates/nanobuild/src/tui/app.rs` | Open/close/draw, `modal_is_open`, theme-aware paint |
| `crates/nanobuild/src/tui/turn_status.rs` | Sweep trough uses the active theme |
| `crates/nanobuild/src/tui/transcript.rs` | Create/replay fold bit |
| `crates/nanobuild/src/lib.rs` | Pass loaded prefs into `SessionUiOptions`; re-export new types |
| `README.md` | Slash list and config keys |

Do not add a permission key, a syntax-theme switch, or a second palette.

---

### Task 1: Load and write `theme` and `run_edit_cards`

**Files:**
- Modify: `crates/nanobuild/src/config.rs` (`AppConfig`, `FileConfig`, `load_config_with_dir`, new writers next to `write_follow_up_behavior`)
- Modify: `crates/nanobuild/src/lib.rs` (re-export the two enums and the writers)
- Test: `crates/nanobuild/src/config.rs` `mod tests`

**Interfaces:**
- Consumes: `write_config_atomic`, `ConfigWriteError`, `DEFAULT_MODEL` (`"grok-4"`)
- Produces:
  - `ThemePreference::{Oscura, Terminal}` with `as_str()` → `"oscura"` / `"terminal"` and `parse(&str) -> Self` (anything other than `terminal`, any case, is `Oscura`)
  - `RunEditCards::{Expanded, Collapsed}` with `as_str()` → `"expanded"` / `"collapsed"` and `parse` (only `collapsed` selects `Collapsed`)
  - `AppConfig.theme: ThemePreference`, `AppConfig.run_edit_cards: RunEditCards`
  - `write_top_level_string(path, key, value) -> Result<(), ConfigWriteError>`
  - `write_top_level_u8(path, key, value) -> Result<(), ConfigWriteError>`
  - `read_startup_model(path) -> Result<String, ConfigWriteError>` — missing file or missing `model` key returns `Ok("grok-4")`; invalid TOML is `Err(InvalidToml)`

- [ ] **Step 1: Write the failing tests**

Add these next to the existing `follow_up_behavior` tests:

```rust
fn settings_cli() -> crate::cli::Cli {
    crate::cli::Cli::try_parse_from(["nanobuild"]).unwrap()
}

fn settings_env() -> EnvSnapshot {
    EnvSnapshot {
        api_key: Some("test-key".into()),
        ..Default::default()
    }
}

#[test]
fn settings_unknown_theme_and_run_edit_fall_back() {
    let cfg = load_config(
        &settings_cli(),
        &settings_env(),
        Some("theme = true\nrun_edit_cards = true\n"),
    )
    .expect("non-string theme and run_edit_cards must not fail load");
    assert_eq!(cfg.theme, ThemePreference::Oscura);
    assert_eq!(cfg.run_edit_cards, RunEditCards::Expanded);

    let cfg = load_config(
        &settings_cli(),
        &settings_env(),
        Some("theme = 1\nrun_edit_cards = \"collapsed\"\n"),
    )
    .expect("integer theme must not fail load");
    assert_eq!(cfg.theme, ThemePreference::Oscura);
    assert_eq!(cfg.run_edit_cards, RunEditCards::Collapsed);

    let cfg = load_config(
        &settings_cli(),
        &settings_env(),
        Some("theme = \"terminal\"\nrun_edit_cards = \"collapsed\"\n"),
    )
    .unwrap();
    assert_eq!(cfg.theme, ThemePreference::Terminal);
    assert_eq!(cfg.run_edit_cards, RunEditCards::Collapsed);
}

#[test]
fn settings_write_theme_preserves_other_keys() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "model = \"grok-4\"\napi_key = \"secret\"\n").unwrap();
    write_top_level_string(&path, "theme", "terminal").unwrap();
    write_top_level_string(&path, "run_edit_cards", "collapsed").unwrap();
    write_top_level_u8(&path, "auto_compact_threshold_percent", 90).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("model = \"grok-4\""));
    assert!(text.contains("api_key = \"secret\""));
    assert!(text.contains("theme = \"terminal\""));
    assert!(text.contains("run_edit_cards = \"collapsed\""));
    assert!(text.contains("auto_compact_threshold_percent = 90"));
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn settings_read_startup_model_defaults_and_rejects_bad_toml() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.toml");
    assert_eq!(read_startup_model(&missing).unwrap(), "grok-4");
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "api_key = \"x\"\n").unwrap();
    assert_eq!(read_startup_model(&path).unwrap(), "grok-4");
    std::fs::write(&path, "model = \"grok-3\"\n").unwrap();
    assert_eq!(read_startup_model(&path).unwrap(), "grok-3");
    std::fs::write(&path, "model = [\n").unwrap();
    assert_eq!(read_startup_model(&path), Err(ConfigWriteError::InvalidToml));
}
```

`settings_cli` and `settings_env` match `follow_up_behavior_non_string_toml_falls_back_to_queue`: a parsed `Cli` and an `EnvSnapshot` whose `api_key` is `Some("test-key")`. There is no `empty_cli` or `empty_env` helper. Import `std::os::unix::fs::PermissionsExt` inside the write test, matching `write_config_atomic`.

- [ ] **Step 2: Run the tests and confirm they fail to compile**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- settings_`

Expected: FAIL to compile because `ThemePreference`, `write_top_level_string`, and `read_startup_model` are missing.

- [ ] **Step 3: Implement load and write**

Add the enums and put both fields on `AppConfig`. On `FileConfig`, both `theme` and `run_edit_cards` are `Option<toml::Value>`, not `Option<String>`. A boolean or integer must deserialize and then fall back. In `load_config_with_dir`, parse them the same way `parse_follow_up_behavior` ignores non-strings:

```rust
fn parse_theme(value: Option<&toml::Value>) -> ThemePreference {
    match value.and_then(|value| value.as_str()) {
        Some(raw) => ThemePreference::parse(raw),
        None => ThemePreference::Oscura,
    }
}

fn parse_run_edit_cards(value: Option<&toml::Value>) -> RunEditCards {
    match value.and_then(|value| value.as_str()) {
        Some(raw) => RunEditCards::parse(raw),
        None => RunEditCards::Expanded,
    }
}
```

`ThemePreference` and `RunEditCards` implement `Default` as `Oscura` and `Expanded`.

`write_top_level_string` / `write_top_level_u8` clone `write_follow_up_behavior`: read the file, `DocumentMut::new()` when missing, parse error → `InvalidToml`, assign `doc[key] = toml_edit::value(...)`, then `write_config_atomic` with `has_key` true when the original text or the document contains `api_key`. `read_startup_model` uses the same parse. A missing file or a missing/blank `model` key returns `DEFAULT_MODEL`.

Re-export `ThemePreference`, `RunEditCards`, `write_top_level_string`, `write_top_level_u8`, and `read_startup_model` from `lib.rs` next to `FollowUpBehavior`.

- [ ] **Step 4: Re-run the tests**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- settings_`

Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/config.rs crates/nanobuild/src/lib.rs
git commit -m "feat(config): load and write theme and run-edit cards"
```

---

### Task 2: Pure settings rows and cycles

**Files:**
- Create: `crates/nanobuild/src/settings_menu.rs`
- Modify: `crates/nanobuild/src/lib.rs` (`mod settings_menu;`)
- Test: `crates/nanobuild/src/settings_menu.rs` `mod tests`

**Interfaces:**
- Consumes: `FollowUpBehavior`, `ThemePreference`, `RunEditCards`, `cycle_permission_mode`
- Produces:
  - `SettingId::{Permission, FollowUp, StartupModel, Threshold, RunEdit, Theme}`
  - `SettingsSnapshot { permission_bypass: bool, permission_accept_edits: bool, follow_up: FollowUpBehavior, startup_model: String, startup_choices: Vec<String>, threshold: u8, run_edit: RunEditCards, theme: ThemePreference }`
  - `fn rows() -> &'static [(&'static str, SettingId)]` in spec order
  - `fn group_of(id: SettingId) -> &'static str`
  - Display the permission word with `crate::tui::permission_label`. It is already `pub` in `tui/render.rs`. Do not copy the match.
  - `fn cycle(snapshot: &SettingsSnapshot, id: SettingId) -> SettingsSnapshot`
  - `fn next_threshold(current: u8) -> u8`
  - `fn startup_choices(file_model: &str, catalog_ids: &[String]) -> Vec<String>` — catalog order, with `file_model` inserted at index 0 when it is absent

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn settings_modal_lists_six_rows_in_group_order() {
    let rows = rows();
    assert_eq!(
        rows.iter().map(|(label, _)| *label).collect::<Vec<_>>(),
        vec![
            "Permission mode",
            "Follow-up behavior",
            "Startup model",
            "Auto-compact threshold",
            "Run and Edit cards",
            "Theme",
        ]
    );
    assert_eq!(group_of(SettingId::Permission), "Agent");
    assert_eq!(group_of(SettingId::FollowUp), "Agent");
    assert_eq!(group_of(SettingId::StartupModel), "Models");
    assert_eq!(group_of(SettingId::Threshold), "Compaction");
    assert_eq!(group_of(SettingId::RunEdit), "Appearance");
    assert_eq!(group_of(SettingId::Theme), "Appearance");
}

#[test]
fn settings_cycles_each_row() {
    let mut snap = SettingsSnapshot {
        permission_bypass: false,
        permission_accept_edits: false,
        follow_up: FollowUpBehavior::Queue,
        startup_model: "grok-4".into(),
        startup_choices: vec!["grok-4".into(), "grok-3".into()],
        threshold: 85,
        run_edit: RunEditCards::Expanded,
        theme: ThemePreference::Oscura,
    };
    snap = cycle(&snap, SettingId::Permission);
    assert!(snap.permission_accept_edits && !snap.permission_bypass);
    snap = cycle(&snap, SettingId::Permission);
    assert!(snap.permission_bypass && !snap.permission_accept_edits);
    snap = cycle(&snap, SettingId::Permission);
    assert!(!snap.permission_bypass && !snap.permission_accept_edits);

    snap = cycle(&snap, SettingId::FollowUp);
    assert_eq!(snap.follow_up, FollowUpBehavior::Steer);
    snap = cycle(&snap, SettingId::StartupModel);
    assert_eq!(snap.startup_model, "grok-3");
    snap = cycle(&snap, SettingId::Threshold);
    assert_eq!(snap.threshold, 90);
    snap = cycle(&snap, SettingId::RunEdit);
    assert_eq!(snap.run_edit, RunEditCards::Collapsed);
    snap = cycle(&snap, SettingId::Theme);
    assert_eq!(snap.theme, ThemePreference::Terminal);
}

#[test]
fn settings_threshold_outside_steps_jumps_forward() {
    assert_eq!(next_threshold(73), 80);
    assert_eq!(next_threshold(95), 70);
    assert_eq!(next_threshold(96), 70);
    assert_eq!(next_threshold(85), 90);
}

#[test]
fn settings_startup_choices_keep_unknown_file_model_first() {
    let choices = startup_choices("custom", &["grok-4".into(), "grok-3".into()]);
    assert_eq!(choices, vec!["custom", "grok-4", "grok-3"]);
}
```

- [ ] **Step 2: Run the tests and confirm they fail to compile**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- settings_modal_lists_six_rows_in_group_order`

Expected: FAIL to compile because `settings_menu` does not exist.

- [ ] **Step 3: Implement the module**

`cycle` clones the snapshot and changes one field. Permission uses `cycle_permission_mode(bypass, accept_edits)` and stores the returned pair. Threshold uses `next_threshold`. Startup model uses `(index + 1) % choices.len()` after `startup_choices` has placed the current id in the list; an empty choice list stays on `startup_model`. Follow-up, run/edit, and theme flip their two variants.

Declare `mod settings_menu;` in `lib.rs`.

- [ ] **Step 4: Re-run the four tests under one prefix**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- settings_`

Expected: PASS, including Task 1's tests.

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/settings_menu.rs crates/nanobuild/src/lib.rs
git commit -m "feat(settings): cycle the six preference rows"
```

---

### Task 3: `/settings` slash command

**Files:**
- Modify: `crates/nanobuild/src/input.rs` (`SlashCommand`, `parse_input`, `BUILTIN_SLASH_NAMES`)
- Modify: `crates/nanobuild/src/tui/slash.rs` (`COMMANDS`)
- Test: `crates/nanobuild/src/input.rs` and `crates/nanobuild/src/tui/slash.rs`

**Interfaces:**
- Consumes: `SlashCommand::InvalidUsage`
- Produces: `SlashCommand::Settings`. Bare `/settings` parses to it. Any extra argument is `InvalidUsage { command: "/settings", usage: "/settings" }`. Palette entry help `Change session preferences`, tab `/settings `, ghost `""`.

- [ ] **Step 1: Write the failing tests**

In `input.rs` tests:

```rust
#[test]
fn settings_parses_bare_command_and_rejects_args() {
    assert!(matches!(
        parse_input("/settings"),
        ParsedInput::Slash(SlashCommand::Settings)
    ));
    match parse_input("/settings theme") {
        ParsedInput::Slash(SlashCommand::InvalidUsage { command, usage }) => {
            assert_eq!(command, "/settings");
            assert_eq!(usage, "/settings");
        }
        other => panic!("{other:?}"),
    }
}
```

In `slash.rs` tests, extend the existing description test or add:

```rust
#[test]
fn settings_slash_entry_help_and_tab() {
    let entry = slash_commands()
        .iter()
        .find(|entry| entry.command == "/settings")
        .unwrap();
    assert_eq!(entry.help, "Change session preferences");
    assert_eq!(entry.tab, "/settings ");
    assert_eq!(entry.ghost, "");
}
```

Add `"settings"` to `BUILTIN_SLASH_NAMES` or the builtin-coverage test will fail once the parser knows the command. Do that in the implementation step, not by weakening the coverage test.

- [ ] **Step 2: Run the parser test**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- settings_parses_bare_command_and_rejects_args`

Expected: FAIL to compile (`SlashCommand::Settings` missing).

- [ ] **Step 3: Implement the command**

Match `/settings` the same way `/status` does: no extra token → `Settings`, otherwise `InvalidUsage`. Insert the `COMMANDS` entry immediately before `/exit`. Help modal command rows come from this table, so `/help` picks the row up without a second list. Add `"settings"` to `BUILTIN_SLASH_NAMES`.

`session_ui/commands.rs` matches `SlashCommand` exhaustively. Add this arm in the same step. Task 5 replaces the body with `show_settings`.

```rust
ParsedInput::Slash(SlashCommand::Settings) => {
    view.system("settings require a TUI", SystemKind::Info);
}
```

- [ ] **Step 4: Run both new tests**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- settings_parses_bare_command`

Then: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- settings_slash_entry_help_and_tab`

Expected: both PASS. Then run `builtin_slash_names_cover_parse_aliases` as its own invocation if the `settings_parses` filter did not already run it. Do not pass two test names to one `cargo test`.

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/input.rs crates/nanobuild/src/tui/slash.rs crates/nanobuild/src/session_ui/commands.rs
git commit -m "feat(tui): accept the /settings command"
```

---

### Task 4: Live auto-compact threshold on the sampler

**Files:**
- Modify: `crates/sampler/src/handle.rs`
- Modify: `crates/shell/src/session/commands.rs`
- Modify: `crates/shell/src/session/handle.rs`
- Modify: `crates/shell/src/session/actor.rs` (every exhaustive `SessionCommand` match)
- Test: `crates/sampler/src/handle.rs` `mod tests`

**Interfaces:**
- Consumes: `SamplerHandle.runtime` mutex, `lock_runtime`, `SessionActor.turn_ctx.sampler`
- Produces:
  - `SamplerHandle::set_auto_compact_threshold_percent(&self, percent: u8)`
  - `SessionCommand::SetAutoCompactThreshold { percent: u8 }`
  - `SessionHandle::set_auto_compact_threshold(&self, percent: u8)`

`sync_runtime` does not copy `auto_compact_threshold_percent`. Discovery must keep not writing that field. The setter only stores the byte on the mutex. It does not send `SamplerCommand` and does not start a compact. The turn loop already reads `ctx.sampler.auto_compact_threshold_percent()` at the next decision (`turn.rs`), so an in-flight compact keeps the percent it already compared.

- [ ] **Step 1: Write the failing sampler test**

```rust
#[test]
fn set_auto_compact_threshold_updates_runtime() {
    let config = sampler_config(ProviderScope::new(
        ApiBackend::Responses,
        "provider",
        "expected-model",
    ));
    let handle = SamplerHandle::spawn(config);
    assert_eq!(handle.auto_compact_threshold_percent(), 85);
    handle.set_auto_compact_threshold_percent(90);
    assert_eq!(handle.auto_compact_threshold_percent(), 90);
}
```

`sampler_config` in this module already sets the percent to `DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT` (85).

- [ ] **Step 2: Run it**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p sampler --lib --offline -- set_auto_compact_threshold_updates_runtime`

Expected: FAIL to compile because the setter is missing.

- [ ] **Step 3: Implement the setter and the session command**

```rust
pub fn set_auto_compact_threshold_percent(&self, percent: u8) {
    lock_runtime(&self.runtime).auto_compact_threshold_percent = percent;
}
```

`SessionHandle::set_auto_compact_threshold` sends `SessionCommand::SetAutoCompactThreshold { percent }` and ignores a disconnected sender.

In `actor.rs`, the cancel-episode match may keep deferring the new variant through its existing `other` arm. Every exhaustive match gets:

```rust
SessionCommand::SetAutoCompactThreshold { percent } => {
    self.turn_ctx
        .sampler
        .set_auto_compact_threshold_percent(percent);
}
```

Use `Some(SessionCommand::SetAutoCompactThreshold { percent })` in the `mailbox.recv()` match. Do not call `run_manual_compact` or `compact_chat`.

- [ ] **Step 4: Re-run the sampler test and check the shell crate**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p sampler --lib --offline -- set_auto_compact_threshold_updates_runtime`

Expected: PASS.

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo check -p shell --offline`

Expected: success. Fix every non-exhaustive match the compiler names. Do not run `cargo test -p shell` in this step.

- [ ] **Step 5: Commit**

```bash
git add crates/sampler/src/handle.rs crates/shell/src/session/commands.rs crates/shell/src/session/handle.rs crates/shell/src/session/actor.rs
git commit -m "feat(sampler): update the auto-compact threshold in process"
```

---

### Task 5: Apply a cycle and open the modal from the session

**Files:**
- Modify: `crates/nanobuild/src/ui/input_event.rs`
- Modify: `crates/nanobuild/src/ui/overlay.rs`
- Modify: `crates/nanobuild/src/session_ui/mod.rs` (`SessionUiOptions`)
- Modify: `crates/nanobuild/src/session_ui/runtime.rs` (`SessionRuntime` fields)
- Modify: `crates/nanobuild/src/session_ui/commands.rs`
- Modify: `crates/nanobuild/src/session_ui/event_loop.rs` (initial `view.set_theme` / `view.set_run_edit_cards`, factory `Arc`)
- Modify: `crates/nanobuild/src/session_ui/session_ops.rs` (`host_session_factory` reads the live percent inside the closure)
- Modify: `crates/shell/src/session/commands.rs`, `handle.rs`, `actor.rs` (`ReadAutoCompactThreshold`)
- Modify: `crates/nanobuild/src/ui/session_view.rs` (two new setters with no-op defaults)
- Modify: `crates/nanobuild/src/lib.rs` (fill the new `SessionUiOptions` fields from `AppConfig`)
- Modify: `crates/nanobuild/src/tui/app.rs` and `crates/nanobuild/src/tui/mod.rs` (`NullView`) only enough to store the prefs and compile `OverlayOpen::Settings`. Full paint is Task 6 and Task 8.
- Test: `crates/nanobuild/src/session_ui_tests.rs`

**Interfaces:**
- Consumes: `SettingsSnapshot`, `SettingId`, `cycle`, `read_startup_model`, `load_model_catalog`, `write_top_level_string`, `write_top_level_u8`, `write_follow_up_behavior`, `SessionHandle::set_auto_compact_threshold`, `cycle_permission_mode`
- Produces:
  - `InputEvent::CycleSetting(SettingId)`
  - `OverlayOpen::Settings { snapshot: SettingsSnapshot }`
  - `OverlayRefresh::Settings { snapshot: SettingsSnapshot }`
  - `OverlayKind::Settings`
  - `SessionView::set_theme(&mut self, theme: ThemePreference)`
  - `SessionView::set_run_edit_cards(&mut self, cards: RunEditCards)`
  - `SessionRuntime` fields `startup_model: String`, `startup_choices: Vec<String>`, `theme: ThemePreference`, `run_edit: RunEditCards`
  - `fn show_settings(rt: &mut SessionRuntime, view: &mut dyn SessionView)`
  - `fn apply_setting_cycle(rt: &mut SessionRuntime, id: SettingId, view: &mut dyn SessionView)`

`SessionUiOptions` gains `theme: ThemePreference` and `run_edit_cards: RunEditCards`. Every struct literal, including the two `FollowUpBehavior::Queue` defaults in `session_ui/mod.rs` and the one in `lib.rs`, must set `ThemePreference::Oscura` and `RunEditCards::Expanded` except `lib.rs`, which copies `cfg.theme` and `cfg.run_edit_cards`.

- [ ] **Step 1: Write the failing session tests**

Use `test_runtime()` and `RecordingView::new()` in `session_ui_tests.rs`. `RecordingView::overlay` already sends unknown `Open` variants to `NullView`, which returns `Unhosted`. Extend `RecordingView::toast` so it also pushes `kind` into a `toast_kinds: Arc<Mutex<Vec<ToastKind>>>` field. Add this helper next to `test_runtime`:

```rust
fn runtime_at(path: &Path) -> SessionRuntime {
    let mut rt = test_runtime();
    rt.config_path = Some(path.to_path_buf());
    rt.startup_model = "grok-4".into();
    rt.startup_choices = vec!["grok-4".into()];
    rt.theme = ThemePreference::Oscura;
    rt.run_edit = RunEditCards::Expanded;
    rt.live_auto_compact_threshold = Arc::new(AtomicU8::new(85));
    rt
}
```

`test_runtime()` itself must grow those fields (`startup_model: "grok-4"`, `startup_choices: vec!["grok-4".into()]`, `theme: Oscura`, `run_edit: Expanded`, `live_auto_compact_threshold: Arc::new(AtomicU8::new(85))`) or it will not compile. `runtime_with_mailbox` stays as it is and is used by the threshold test so the command is visible on `cmd_rx`.

```rust
#[test]
fn settings_null_view_does_not_write() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "model = \"grok-4\"\n").unwrap();
    let mut rt = runtime_at(path.as_path());
    let mut view = RecordingView::new();
    show_settings(&mut rt, &mut view);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "model = \"grok-4\"\n");
    let systems = view.systems.lock().expect("systems");
    assert!(systems.iter().any(|line| line == "settings require a TUI"));
}

#[test]
fn settings_permission_cycle_is_exclusive_and_session_only() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "model = \"grok-4\"\n").unwrap();
    let mut rt = runtime_at(path.as_path());
    let mut view = RecordingView::new();
    apply_setting_cycle(&mut rt, SettingId::Permission, &mut view);
    assert!(rt.permission.accept_edits() && !rt.permission.bypass());
    apply_setting_cycle(&mut rt, SettingId::Permission, &mut view);
    assert!(rt.permission.bypass() && !rt.permission.accept_edits());
    apply_setting_cycle(&mut rt, SettingId::Permission, &mut view);
    assert!(!rt.permission.bypass() && !rt.permission.accept_edits());
    assert!(!std::fs::read_to_string(&path).unwrap().contains("permission"));
}

#[test]
fn settings_follow_up_persists_and_updates_live_route() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "model = \"grok-4\"\n").unwrap();
    let mut rt = runtime_at(path.as_path());
    rt.running_key = Some(TurnKey {
        prompt_id: "prior".into(),
        generation: 1,
    });
    let mut view = RecordingView::new();
    apply_setting_cycle(&mut rt, SettingId::FollowUp, &mut view);
    assert_eq!(rt.follow_up, FollowUpBehavior::Steer);
    assert!(matches!(
        rt.route_for_submit(false),
        FollowUpRoute::SteerCurrent { .. }
    ));
    assert!(std::fs::read_to_string(&path)
        .unwrap()
        .contains("follow_up_behavior = \"steer\""));
}

#[test]
fn settings_startup_model_writes_file_and_leaves_session_model() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        "model = \"grok-4\"\n\n[[models]]\nid = \"grok-4\"\n\n[[models]]\nid = \"grok-3\"\n",
    )
    .unwrap();
    let mut rt = runtime_at(path.as_path());
    rt.status.model = "session-model".into();
    rt.startup_choices = vec!["grok-4".into(), "grok-3".into()];
    let mut view = RecordingView::new();
    apply_setting_cycle(&mut rt, SettingId::StartupModel, &mut view);
    assert_eq!(rt.startup_model, "grok-3");
    assert_eq!(rt.status.model, "session-model");
    assert!(std::fs::read_to_string(&path).unwrap().contains("model = \"grok-3\""));
}

#[test]
fn settings_startup_model_toasts_duplicate_id() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        "model = \"grok-4\"\n\n[[models]]\nid = \"grok-4\"\n\n[[models]]\nid = \"grok-4\"\n",
    )
    .unwrap();
    let mut rt = runtime_at(path.as_path());
    let mut view = RecordingView::new();
    view.hosted = true;
    show_settings(&mut rt, &mut view);
    let texts = view.toasts.lock().expect("toasts");
    assert!(
        texts.iter().any(|text| text == "duplicate model id: grok-4"),
        "{texts:?}"
    );
}

#[tokio::test]
async fn settings_threshold_updates_header_and_next_check() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "auto_compact_threshold_percent = 73\n").unwrap();
    let (mut rt, mut cmd_rx) = runtime_with_mailbox();
    rt.config_path = Some(path.clone());
    rt.status.auto_compact_threshold_percent = 73;
    let mut view = RecordingView::new();
    apply_setting_cycle(&mut rt, SettingId::Threshold, &mut view);
    assert_eq!(rt.status.auto_compact_threshold_percent, 80);
    assert!(std::fs::read_to_string(&path)
        .unwrap()
        .contains("auto_compact_threshold_percent = 80"));
    assert!(matches!(
        cmd_rx.recv().await,
        Some(SessionCommand::SetAutoCompactThreshold { percent: 80 })
    ));
}

#[test]
fn settings_write_failure_keeps_follow_up() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "follow_up_behavior = [\n").unwrap();
    let mut rt = runtime_at(path.as_path());
    let mut view = RecordingView::new();
    apply_setting_cycle(&mut rt, SettingId::FollowUp, &mut view);
    assert_eq!(rt.follow_up, FollowUpBehavior::Queue);
    let kinds = view.toast_kinds.lock().expect("kinds");
    let texts = view.toasts.lock().expect("toasts");
    assert!(texts.iter().any(|text| text.starts_with("config.toml:")));
    assert!(kinds.iter().any(|kind| *kind == ToastKind::Danger));
}
```

Do not start a sampler and do not call `compact_chat`. Task 4 already proved the actor only stores the percent. This task only proves the session sends `SetAutoCompactThreshold`.

- [ ] **Step 2: Run the null-view test**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- settings_null_view_does_not_write`

Expected: FAIL to compile because `show_settings` is missing.

- [ ] **Step 3: Implement apply and show**

`show_settings` builds a `SettingsSnapshot` from the runtime. Permission flags come from `rt.permission`. Follow-up, threshold, theme, and run/edit come from memory. Startup model is `rt.startup_model`. Choices are `rt.startup_choices`, rebuilt on open:

```rust
match rt.config_path.as_deref() {
    Some(path) => match read_startup_model(path) {
        Ok(model) => {
            rt.startup_model = model;
            rt.startup_choices = match load_model_catalog(path, &rt.startup_model) {
                Ok(load) => {
                    for warning in &load.warnings {
                        model_notice(view, warning);
                    }
                    startup_choices(
                        &rt.startup_model,
                        &load.entries.iter().map(|entry| entry.id.clone()).collect::<Vec<_>>(),
                    )
                }
                Err(err) => {
                    model_notice(view, &format!("config.toml: {err}"));
                    rt.startup_choices.clone()
                }
            };
        }
        Err(err) => {
            view.toast(&format!("config.toml: {err}"), Duration::from_secs(2), ToastKind::Danger);
        }
    },
    None => {}
}
```

Then `view.overlay(OverlayCommand::Open(OverlayOpen::Settings { snapshot }))`. On `OverlayAck::Unhosted`, `view.system("settings require a TUI", SystemKind::Info)` and return. Do not write.

`apply_setting_cycle` computes `let next = cycle(&current, id)` and then:

| Id | Disk | Live update on success |
| --- | --- | --- |
| Permission | none | `set_bypass` / `set_accept_edits` from `next`, `view.set_permission_mode`, permission-cycle toast |
| FollowUp | `write_follow_up_behavior` | `rt.follow_up`, `view.set_follow_up_behavior`, the existing steer on/off toast |
| StartupModel | `write_top_level_string(path, "model", &next.startup_model)` | `rt.startup_model` only |
| Threshold | `write_top_level_u8(path, "auto_compact_threshold_percent", next.threshold)` | `rt.status.auto_compact_threshold_percent`, `rt.live_auto_compact_threshold.store`, `view.set_auto_compact_threshold_percent`, `handle.set_auto_compact_threshold` |
| RunEdit | `write_top_level_string(path, "run_edit_cards", next.run_edit.as_str())` | `rt.run_edit`, `view.set_run_edit_cards` |
| Theme | `write_top_level_string(path, "theme", next.theme.as_str())` | `rt.theme`, `view.set_theme` |

When `config_path` is `None`, skip the disk write and still apply the live update. Startup model with no path toasts `config.toml: missing config path` and does not change `startup_model`. When the write returns `Err`, toast `config.toml: {err}` as Danger and do not apply the live update.

Duplicate catalog ids use `model_notice`, the same helper `/model` uses (`overlay_build.rs`). That is a Danger toast when the view hosts overlays. Do not drop `load.warnings`.

`/new` and `/resume` build the next session from `host_session_factory`, which today clones the startup `SamplerConfig`. Carry an `Arc<AtomicU8>` named `live_auto_compact_threshold`, created from `sampler.auto_compact_threshold_percent` at both production `host_session_factory` call sites (`session_ui/mod.rs` and `session_ui/event_loop.rs`). Update every other call, including `replace_session_keeps_empty_config_policy`, so the new `Arc<AtomicU8>` argument is present. Pass that `Arc` into the factory and store it on `SessionRuntime`. Inside the factory closure, after `sampler.clone()` and before `AgentHost::new_session_with_max_turns`:

```rust
let mut sampler = sampler.clone();
sampler.auto_compact_threshold_percent = live.load(Ordering::SeqCst);
```

A successful threshold cycle stores the new percent into that `Arc` and still sends `SetAutoCompactThreshold` to the current handle. The next `/new` or `/resume` is born with the stored percent. `apply_replaced_session_to_view` does not clear the header percent; do not reset the view there.

Add `SessionCommand::ReadAutoCompactThreshold { respond_to: oneshot::Sender<u8> }` and `SessionHandle::auto_compact_threshold_percent(&self) -> impl Future<Output = Result<u8, String>>`. The actor replies with `self.turn_ctx.sampler.auto_compact_threshold_percent()` and does not start a compact. The cancel-episode match may keep deferring it through `other`.

Add this test next to `replace_session_keeps_empty_config_policy` in `session_ui/mod.rs`. `model_discovery` on `unused_sampler_config` is already `false`.

```rust
#[tokio::test]
async fn settings_replaced_session_inherits_threshold() {
    let dir = tempfile::tempdir().unwrap();
    let resume = dir.path().join("session.jsonl");
    write_resume_jsonl(&resume);
    let live = Arc::new(AtomicU8::new(85));
    let factory = host_session_factory(
        dir.path().to_path_buf(),
        AgentDefinition::builtin(),
        unused_sampler_config(),
        InteractivePermission::pair().0,
        None,
        empty_config_wiring(dir.path()),
        live.clone(),
    );
    live.store(90, Ordering::SeqCst);
    let prepared = factory(Some(resume)).await.expect("prepare replacement");
    let handle = prepared.guard.handle.as_ref().expect("handle");
    let percent = handle.auto_compact_threshold_percent().await.unwrap();
    assert_eq!(percent, 90);
}
```

`PreparedSession.guard.handle` is private. If the test cannot see it, call `install_prepared_session` the same way `replace_session_keeps_empty_config_policy` does, then read the percent from the installed `handle`. Do not leave the session running; send `SessionCommand::Shutdown` before the test returns. The assertion is the spawned sampler's percent, not only the `AtomicU8`.

After a successful apply, if the settings overlay is open, `OverlayCommand::Refresh(OverlayRefresh::Settings { snapshot })`.

Wire `SlashCommand::Settings` to `show_settings` and `InputEvent::CycleSetting(id)` to `apply_setting_cycle`. Initialize `startup_model` at session start with `read_startup_model` when `config_path` is `Some`, otherwise `"grok-4"`. Call `view.set_theme` and `view.set_run_edit_cards` next to the existing `set_follow_up_behavior` call, before the resume `replace_items` path runs.

`TuiView::set_theme` stores the enum for Task 8. `TuiView::set_run_edit_cards` calls `self.transcript.set_run_edit_cards` from Task 7. Until Task 7, store the value on `TuiView` and add the transcript call in Task 7. `NullView` setters are empty. `NullView::overlay` already returns `Unhosted` for every `Open`.

For `OverlayOpen::Settings` and `OverlayKind::Settings`, add match arms that compile. Task 6 fills in the real host. In this task, `TuiView::overlay` for `Open(Settings)` may store a `settings: Option<SettingsSnapshot>` on `OverlayHost` and return `Hosted`, and `Refresh` replaces that snapshot without clearing `modal_list`.

- [ ] **Step 4: Run the session tests**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- settings_`

Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/ui/input_event.rs crates/nanobuild/src/ui/overlay.rs crates/nanobuild/src/ui/session_view.rs crates/nanobuild/src/session_ui/mod.rs crates/nanobuild/src/session_ui/runtime.rs crates/nanobuild/src/session_ui/commands.rs crates/nanobuild/src/session_ui/event_loop.rs crates/nanobuild/src/session_ui/session_ops.rs crates/nanobuild/src/session_ui_tests.rs crates/nanobuild/src/lib.rs crates/nanobuild/src/tui/app.rs crates/nanobuild/src/tui/mod.rs crates/nanobuild/src/tui/overlays/mod.rs crates/shell/src/session/commands.rs crates/shell/src/session/handle.rs crates/shell/src/session/actor.rs
git commit -m "feat(session): apply /settings cycles to the live session"
```

---

### Task 6: Settings modal

**Files:**
- Create: `crates/nanobuild/src/tui/overlays/settings.rs`
- Modify: `crates/nanobuild/src/tui/overlays/mod.rs`
- Modify: `crates/nanobuild/src/tui/app.rs` (`modal_is_open`, `close_modal`, draw branch, `OverlayCommand` match)
- Test: `crates/nanobuild/src/tui/overlays/settings.rs`

**Interfaces:**
- Consumes: `SettingsSnapshot`, `SettingId`, `rows`, `group_of`, `permission_label` / the menu's label helper, `paint_modal_leaf`, `ModalListRightAlign::Trailing`, `ModalSizing::Large`, Help's search and fold key pattern
- Produces: `settings::handle_key(...) -> Option<InputEvent>` and `settings::render(...)`. List-focused Enter and Space on a leaf return `InputEvent::CycleSetting(id)` and do not close the modal. Search-focused Space appends to the query. Search-focused Enter clears `search_active` and selects the first visible leaf without returning `CycleSetting`.

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn settings_enter_and_space_cycle_without_closing() {
    let snap = sample_snapshot();
    let mut list = ModalListState::new();
    let mut chrome = ModalWindowState::new();
    let event = handle_key(&snap, key(KeyCode::Enter), &mut list, &mut chrome);
    assert_eq!(event, Some(InputEvent::CycleSetting(SettingId::Permission)));
    let event = handle_key(&snap, key(KeyCode::Char(' ')), &mut list, &mut chrome);
    assert_eq!(event, Some(InputEvent::CycleSetting(SettingId::Permission)));
}

#[test]
fn settings_search_space_does_not_cycle() {
    let snap = sample_snapshot();
    let mut list = ModalListState::new();
    list.search_active = true;
    let mut chrome = ModalWindowState::new();
    let event = handle_key(&snap, key(KeyCode::Char(' ')), &mut list, &mut chrome);
    assert_eq!(event, None);
    assert_eq!(list.query, " ");
}
```

`sample_snapshot()` uses the Task 2 default snapshot. `key` builds a `KeyEvent` with empty modifiers. Render test:

```rust
#[test]
fn settings_render_shows_group_and_value() {
    let lines = render_lines(&sample_snapshot(), 80);
    let text = lines.join("\n");
    assert!(text.contains("Agent"));
    assert!(text.contains("Permission mode"));
    assert!(text.contains("default"));
    assert!(text.contains("Theme"));
    assert!(text.contains("oscura"));
}
```

`render_lines` calls the same row painter the modal uses, at width 80, with no selection search. Right-hand values use `paint_modal_leaf(..., ModalListRightAlign::Trailing, ...)`.

- [ ] **Step 2: Run the key test**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- settings_enter_and_space_cycle_without_closing`

Expected: FAIL to compile because `overlays/settings.rs` does not exist.

- [ ] **Step 3: Implement the modal**

Copy Help's Up / Down / PageUp / PageDown / Left / Right / Backspace / Esc arms from `overlays/help.rs` `handle_key`. Replace Enter and Space with:

```rust
KeyCode::Enter => {
    if modal_list.search_active {
        let rows = visible_rows(&groups, modal_list);
        modal_list.search_active = false;
        if let Some(index) = rows
            .iter()
            .position(|row| matches!(row, VisibleRow::Leaf { .. }))
        {
            modal_list.selected = index;
            ensure_visible(modal_list, rows.len(), list_view_rows);
        }
    } else if let Some(VisibleRow::Header { group_id, .. }) = selected_row(&old, modal_list) {
        toggle_fold(modal_list, group_id);
    } else if let Some(VisibleRow::Leaf { item_id, .. }) = selected_row(&old, modal_list) {
        return Some(InputEvent::CycleSetting(id_from(item_id)));
    }
}
KeyCode::Char(' ') => {
    if modal_list.search_active {
        push_query_char(modal_list, ' ');
    } else if let Some(VisibleRow::Leaf { item_id, .. }) = selected_row(&old, modal_list) {
        return Some(InputEvent::CycleSetting(id_from(item_id)));
    }
}
```

`id_from` maps the leaf id string (`"permission"`, `"follow-up"`, `"startup-model"`, `"threshold"`, `"run-edit"`, `"theme"`) to `SettingId`. Groups use `group_of`. A group's search text is the group label plus each visible leaf's label and current value. Value text:

| Id | Text |
| --- | --- |
| Permission | `permission_label(bypass, accept_edits)` |
| FollowUp | `follow_up.as_str()` |
| StartupModel | `startup_model` |
| Threshold | `format!("{threshold}%")` |
| RunEdit | `run_edit.as_str()` |
| Theme | `theme.as_str()` |

Window title is `Settings`. Shortcuts are `↑/↓ nav`, `←/→ fold`, `Enter cycle`, `Esc close`. Sizing is `ModalSizing::Large`, the same call Help uses.

Host changes:

- `OverlayHost.settings: Option<SettingsSnapshot>`
- `close(Settings)` clears it and resets `modal_list` / `modal_chrome`, in the same `matches!` arm as Help
- `close_all` clears it
- `dismiss_peers` clears it unless `keep == Settings`
- `is_open` reports it
- Key dispatch sits directly after the Help block and uses Help's `esc_closes` condition
- `app.rs` `modal_is_open` and `close_modal` include settings
- Draw it when `overlays.settings` is `Some` and no permission card is open, same guard as Help
- `TuiView::overlay` `Open(Settings)` dismisses peer modals, stores the snapshot, resets the modal list, returns `Hosted`
- `Refresh(Settings)` replaces the snapshot and does not reset search or selection

`TuiView` does not reach `OverlayHost::handle_key` unless Settings is listed next to Help. Add `self.overlays.settings.is_some()` everywhere `self.overlays.help.is_some()` already gates input. The current sites are:

| Site | What breaks if Settings is missing |
| --- | --- |
| `dispatch_key` overlay list (`app.rs` around the `resume` / `help` / `mcps` check) | Enter falls through to the composer and submits the draft. Space never cycles |
| `dispatch_key` search branch that calls `push_query_chars` | Covered once `modal_is_open` includes Settings, but `push_query_chars` still drops the character |
| `Event::Paste` arm that calls `push_query_chars` | Paste goes into the composer |
| `handle_wheel` list that calls `move_selection` | Wheel scrolls the transcript behind the modal |
| `move_selection` in `overlays/mod.rs` | Wheel arrives and does nothing |
| `push_query_chars` in `overlays/mod.rs` | Search text is discarded |
| `modal_overlay_open` | `?` and Ctrl+D still see the composer |
| `begin_text_selection` | A drag starts a transcript selection under the modal |
| `card_slot_occupied` and `dropdown_needs_queue_slot` | The queue list draws over the modal |
| `footer_context_hint` | The composer footer replaces the modal's own hint |

`push_query_chars` and `move_selection` get a Settings arm that calls the same helpers the key handler uses (`push_query_char` / `move_selection` on `ModalListState` with the settings groups). Paste of several characters must append all of them.

Search-focused Enter is rewritten to Down for every open modal before `handle_key`. Settings must not use that rewrite, or the "first visible leaf, do not cycle" rule never runs. In that match, when `self.overlays.settings.is_some()` and the key is Enter, leave `key.code` as Enter and fall through to `handle_key`. Space while search is active still takes the existing `KeyCode::Char` path into `push_query_chars` and returns `None`.

Add these `TuiView` tests in `app.rs`. Open the overlay with `OverlayCommand::Open(OverlayOpen::Settings { snapshot })`, put `draft` in the composer with `set_input`, then `handle_crossterm`.

```rust
#[test]
fn settings_tui_enter_cycles_and_does_not_submit() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_input("draft");
    v.overlay(OverlayCommand::Open(OverlayOpen::Settings {
        snapshot: sample_snapshot(),
    }));
    let event = v.handle_crossterm(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    assert_eq!(event, Some(InputEvent::CycleSetting(SettingId::Permission)));
    assert_eq!(v.input_text(), "draft");
}

#[test]
fn settings_tui_search_space_paste_and_wheel_stay_in_the_modal() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_input("draft");
    v.overlay(OverlayCommand::Open(OverlayOpen::Settings {
        snapshot: sample_snapshot(),
    }));
    v.handle_crossterm(Event::Key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE)));
    let event = v.handle_crossterm(Event::Key(KeyEvent::new(
        KeyCode::Char(' '),
        KeyModifiers::NONE,
    )));
    assert_eq!(event, None);
    assert_eq!(v.overlays.modal_list.query, " ");
    v.handle_crossterm(Event::Paste("theme".into()));
    assert_eq!(v.overlays.modal_list.query, " theme");
    assert_eq!(v.input_text(), "draft");
    let before = v.overlays.modal_list.selected;
    v.handle_wheel(1);
    assert_ne!(v.overlays.modal_list.selected, before);
}
```

`sample_snapshot()` is the Task 2 default snapshot. `modal_list` is `pub` on `OverlayHost`. Wheel moves the selection only when more than one row is visible; the six-row snapshot satisfies that. If `/` is handled inside `settings::handle_key` the same way Help starts search, the query assertions follow that path. If the test's `/` does not set `search_active`, fix the key handler so `/` does, matching Help, and keep the assertions. `handle_wheel` is private to the `app` module; the test lives in that module.

- [ ] **Step 4: Re-run the modal tests**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- settings_enter_and_space_cycle_without_closing`

Then: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- settings_search_space_does_not_cycle`

Then: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- settings_render_shows_group_and_value`

Then: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- settings_tui_enter_cycles_and_does_not_submit`

Then: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- settings_tui_search_space_paste_and_wheel_stay_in_the_modal`

Expected: PASS. Each command is its own invocation.

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/overlays/settings.rs crates/nanobuild/src/tui/overlays/mod.rs crates/nanobuild/src/tui/app.rs
git commit -m "feat(tui): open /settings in the help-style modal"
```

---

### Task 7: Run and Edit default fold

**Files:**
- Modify: `crates/nanobuild/src/tui/transcript.rs` (`TranscriptModel`, `default_collapsed`, four call sites)
- Modify: `crates/nanobuild/src/tui/app.rs` (`set_run_edit_cards` forwards to the transcript)
- Test: `crates/nanobuild/src/tui/transcript.rs` `mod tests`

**Interfaces:**
- Consumes: `RunEditCards`
- Produces: `TranscriptModel::set_run_edit_cards(&mut self, cards: RunEditCards)`. The setter assigns the field and does not iterate `entries`. `default_collapsed(name, display, cards)` returns `true` for `bash` and `search_replace` when `cards == Collapsed`. Every other name keeps today's result.

- [ ] **Step 1: Write the failing test**

```rust
#[test]
fn settings_run_edit_collapsed_applies_to_new_and_replay_only() {
    let mut live = TranscriptModel::default();
    start_named_tool(&mut live, "bash-open", "bash");
    live.set_run_edit_cards(RunEditCards::Collapsed);
    assert!(matches!(
        &live.entries()[0],
        TranscriptEntry::Tool { name, collapsed: false, .. } if name == "bash"
    ));
    start_named_tool(&mut live, "bash-new", "bash");
    start_named_tool(&mut live, "edit-new", "search_replace");
    start_named_tool(&mut live, "write-new", "write_file");
    start_named_tool(&mut live, "read-new", "read_file");
    assert!(tool_collapsed(&live, "bash-new"));
    assert!(tool_collapsed(&live, "edit-new"));
    assert!(tool_collapsed(&live, "write-new"));
    assert!(tool_collapsed(&live, "read-new"));
    assert!(!tool_collapsed(&live, "bash-open"));

    let mut replay = TranscriptModel::default();
    replay.set_run_edit_cards(RunEditCards::Collapsed);
    replay.replace_items(&[
        ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                id: "replay-bash".into(),
                name: "bash".into(),
                arguments: "{}".into(),
            }],
        ),
        ConversationItem::tool_result("replay-bash", "ok"),
    ]);
    assert!(tool_collapsed(&replay, "replay-bash"));
}
```

`start_named_tool` already exists in this module. Add `tool_collapsed` locally: find the entry whose `call_id` matches and return its `collapsed` flag. The first `bash-open` card must stay expanded after the setter. `write_file` and `read_file` stay collapsed, which is today's default, so the asserts still hold.

- [ ] **Step 2: Run the test**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- settings_run_edit_collapsed_applies_to_new_and_replay_only`

Expected: FAIL to compile because `set_run_edit_cards` is missing.

- [ ] **Step 3: Implement the fold bit**

Add `run_edit_cards: RunEditCards` to `TranscriptModel`, default `Expanded`. Pass `self.run_edit_cards` into every `default_collapsed` call (tool start, replay, and the other two sites the compiler names). `TuiView::set_run_edit_cards` calls `self.transcript.set_run_edit_cards(cards)` and sets `self.dirty = true`.

- [ ] **Step 4: Re-run the fold test and the old default-expanded test**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- settings_run_edit_collapsed_applies_to_new_and_replay_only`

Expected: PASS.

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- bash_running_and_replay_tools_default_expanded`

Expected: PASS. That test covers the built-in `expanded` default.

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/transcript.rs crates/nanobuild/src/tui/app.rs
git commit -m "feat(tui): fold new Run and Edit cards from settings"
```

---

### Task 8: `terminal` theme paint

**Files:**
- Modify: `crates/nanobuild/src/tui/app.rs` (`reset_bg` call in `draw`, `compose_body_style`, `cursor_pulse_bg`, `dim_accent`)
- Modify: `crates/nanobuild/src/tui/turn_status.rs` (`sweep_spans`)
- Test: `crates/nanobuild/src/tui/app.rs` `mod tests`

**Interfaces:**
- Consumes: `TuiView.theme: ThemePreference` from Task 5, `Color::Reset`, `BACKGROUND`, `FG`, `USER_BG`, `FAILED`, `RUNNING`
- Produces: no new public type. `oscura` paint stays byte-identical. `terminal` changes only the sites below.

Paint rules:

| Site | `oscura` | `terminal` |
| --- | --- | --- |
| Frame clear in `draw` (`Block` bg/fg around `app.rs` 2153) | `reset_bg()` and `rgb(FG)` | `Color::Reset` and `Color::Reset` |
| `LineStyle::Plain` and `LineStyle::Heading` foreground | `rgb(FG)` | `Color::Reset` |
| `LineStyle::User` | `rgb(FG)` on `rgb(USER_BG)` | unchanged |
| Footer `always-approve` | `FAILED` | `FAILED` |
| `sweep_spans` trough | `blend(accent, BACKGROUND, 1, 2)` | `blend(accent, (0, 0, 0), 1, 2)` |
| `dim_accent` | mix with `ACCENT_BLEND_BG` | mix the accent with `(0, 0, 0)` by the same 50% `dim_channel` weights |
| `StreamingCursor` background | `cursor_pulse_bg` as today | `Color::Reset` |
| `StreamingTail` foreground | today's blend of `FG` toward a peak that mixes `BACKGROUND` and `RUNNING` | the same formula. Do not branch on theme |

Pass `theme` into `sweep_spans` from the status draw call. Do not pass `theme` into the `StreamingTail` block. Do not change `FG`, `BACKGROUND`, or `BG_RESET` constants. Do not retint syntax highlighting. The cursor cell's foreground breath stays on the tail span; only that cell's background becomes `Color::Reset`.

- [ ] **Step 1: Write the failing test**

```rust
#[test]
fn settings_terminal_theme_resets_bg_and_body_fg() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_user("user-body");
    v.apply_event(&SessionEvent::TextDelta {
        text: "assistant-body".into(),
    });
    v.set_permission_mode(true, false);
    v.set_theme(ThemePreference::Terminal);
    v.tick(Instant::now());

    assert_eq!(fg_of_text(&v, user_row(&v, "user-body"), "user-body"), rgb(FG));
    assert_eq!(
        fg_of_text(&v, assistant_row(&v, "assistant-body"), "assistant-body"),
        Color::Reset
    );
    assert_eq!(fg_of_text(&v, footer_row(&v), "always-approve"), rgb(FAILED));
    let blank = first_blank_cell(&v);
    assert_eq!(v.test_backend().buffer()[blank].bg, Color::Reset);
}
```

`user_row` / `assistant_row` / `footer_row` scan `buffer_row` the way `header_y` already finds a row. `first_blank_cell` is the first cell whose symbol is a space and whose row is not the header, user bar, assistant line, or footer. Add a second assertion block that sets `ThemePreference::Oscura`, ticks again, and expects that blank cell's bg to be `rgb(BACKGROUND)` and the assistant text's fg to be `rgb(FG)`.

- [ ] **Step 2: Run the test**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- settings_terminal_theme_resets_bg_and_body_fg`

Expected: FAIL because assistant text is still `rgb(FG)` and the blank cell is still `rgb(BACKGROUND)`.

- [ ] **Step 3: Implement the theme branches**

Capture `let theme = self.theme;` before the `terminal.draw` closure and use it for the clear `Block`. Thread `theme` into `compose_body_style` via `compose_style`. Add the `theme` argument to `cursor_pulse_bg`, `dim_accent`, and the streaming-tail peak block. `TurnStatus::line` or its render caller receives `theme` and passes it to `sweep_spans`.

- [ ] **Step 4: Re-run the theme test and one oscura regression**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- settings_terminal_theme_resets_bg_and_body_fg`

Expected: PASS.

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- paint_footer_always_approve_uses_failed`

Expected: PASS. That locks the permission word color on the default theme.

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/app.rs crates/nanobuild/src/tui/turn_status.rs
git commit -m "feat(tui): paint the terminal theme without retinting status colors"
```

---

### Task 9: README

**Files:**
- Modify: `README.md` (the slash-command sentence and the config sample)

**Interfaces:**
- Consumes: the six rows and the file keys from the spec
- Produces: user-facing docs only

- [ ] **Step 1: Update the docs**

In the interactive-mode paragraph, add `/settings` to the slash list immediately after `/steer`. Add one sentence after the `/model` sentence:

`/settings` opens a centered preferences modal. Permission mode changes this session only. Follow-up behavior, the startup `model`, the auto-compact threshold, Run and Edit cards, and theme are written back to `config.toml`.

In the config sample, add:

```toml
# theme = "oscura"                 # or "terminal"
# run_edit_cards = "expanded"      # or "collapsed"; bash and search_replace only
```

Under the priority paragraph, add: `/settings` writes `follow_up_behavior`, `model`, `auto_compact_threshold_percent`, `theme`, and `run_edit_cards`. CLI flags and `NANOBUILD_*` still win on the next launch.

- [ ] **Step 2: Commit**

```bash
git add README.md
git commit -m "docs: document /settings and the new config keys"
```

No cargo run. The sentence is the verification.

---

## Spec coverage

| Spec section | Task |
| --- | --- |
| §3 command, invalid usage, help row, NullView line | Task 3 and Task 5 |
| §4 modal order, search Space, list Enter/Space, TUI key/paste/wheel | Task 2 and Task 6 |
| §5.1 permission | Task 2 and Task 5 |
| §5.2 follow-up | Task 5 |
| §5.3 startup model, duplicate-id toast | Task 1 and Task 5 |
| §5.4 threshold, 73 → 80, no in-flight compact, `/new` and `/resume` inherit it | Task 2, Task 4, Task 5 |
| §5.5 Run/Edit | Task 7 |
| §5.6 theme, `StreamingTail` unchanged | Task 8 |
| §6 keys, fallback, write failure, README | Task 1, Task 5, Task 9 |
| §7 tests | Named across Tasks 1–8 |

## Self-review notes

- Permission success uses the existing cycle toast. Follow-up success uses the existing steer toast. The other rows do not toast on success.
- `terminal` does not change `FG` itself, so tool titles and the user bar stay `#E6E6E6`.
- The sampler setter does not enqueue `Compact`. The next turn decision reads the mutex. `/new` and `/resume` copy `live_auto_compact_threshold` into the new `SamplerConfig` before spawn.
- `StreamingTail` foreground is not theme-dependent.
- Existing `bash_running_and_replay_tools_default_expanded` stays valid because the transcript default is `Expanded`.
