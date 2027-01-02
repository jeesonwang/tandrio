# Tandrio TUI baselines

These are **current behavior** snapshots from the Ratatui test backend.
Commit `4a3c4de8` preserves the original frames from `03985ba5`. Each UI fix
updates only the affected frames.

Each file is one complete frame. The filename includes the terminal dimensions
in columns × rows. The `01|` prefix is a one-based row number outside the
terminal. Leading spaces and empty rows are significant. Trailing padding and
continuation cells of wide glyphs are omitted. Use a monospace font with CJK
support and disable line wrapping to inspect a frame.

| Frames | What to inspect |
| --- | --- |
| `idle`, `commands`, `model` | Empty composer, command completion at 40 columns, current model versus highlighted row |
| `streaming` | Partial reply, subagent rail, queue, multiline draft and follow-up hints |
| `todos`, `todos-folded` | The same reply at 78 and 77 columns, then 55×14 before and after Ctrl+T |
| `command-restricted`, `command-session` | Review paging, three versus four options and available shortcuts |
| `edit-restricted`, `edit-session`, `edit-denied` | Pending edit with todos, wide diff, then rejection of that edit |
| `provider-error`, `provider-recovery` | Wrapped error with a draft, then recovery shortcuts when the failed prompt can be recalled |

The restricted edit frame yields the sidebar to the pending diff and restores
it after review. At 40×12 and 55×14 a one-row scrollable list leaves the end
of the completed reply visible. Ctrl+T expands this list for the current reply.
Pressing it again folds the list to a summary, even without resizing.
The edit and command headers show `awaiting approval` during review. A refusal
keeps the same card and shows `denied` separately from an execution failure.
Paging is optional. A `[-]` marks an unavailable choice when the request cannot be presented.
Plain Deny remains available with `n` or `Esc`.

## Run from the repository root

```sh
cargo test --locked -p tandrio --lib tui::app::tests::baselines::
cargo test --locked -p tandrio --lib tui::
# Unix only, using a local mock server and a real child process
cargo test --locked -p tandrio --test integration model_switch_pty::
```

[The view tests](../../../src/tui/app/tests/baselines.rs) use a fixed display
path, model and token budget. They disable user timestamps and control the time
used to render elapsed durations. Separate assertions cover colors, cursor
position, focus, keyboard and mouse actions. The [PTY test](../../integration/model_switch_pty.rs)
checks both workspace trust states with temporary homes and workspaces. It
denies the test command in both cases. A separate PTY check returns HTTP 400
and verifies that recalling the prompt for editing sends no second request.

## Review an intentional change

Run the failing test normally and compare expected and actual rows first.
To regenerate only the frames owned by one test, set the update flag on a
single command, for example:

```sh
UPDATE_TUI_BASELINES=1 cargo test --locked -p tandrio --lib tui::app::tests::baselines::idle_commands_and_model_picker -- --exact
git diff -- crates/tandrio/tests/fixtures/tui
git status --short -- crates/tandrio/tests/fixtures/tui
cargo test --locked -p tandrio --lib tui::app::tests::baselines::
```

Check every changed frame, including new or obsolete sizes. Normal runs
read the fixtures and fail on missing files or mismatches.
