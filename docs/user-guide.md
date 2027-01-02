# Tandrio User Guide

This guide covers the keyboard controls in Tandrio's interactive TUI. Tandrio
shows a contextual action bar at the bottom of the screen. The bar changes with
the focused pane, the current turn, and the open overlay.

For the live shortcut list, press `Ctrl+.` at the main prompt. You can also
press `?` when the prompt is empty and no overlay is open. The help overlay is
searchable and includes the available slash commands.

## Reading the tables

`Ctrl+X` means hold `Ctrl` and press `X`. `Shift+Enter` and `Alt+Enter` both
insert a newline in the prompt. A key shown in a modal footer applies to that
modal while it has focus.

## Quick reference

| Key | Action |
| --- | --- |
| `Enter` | Send the prompt when idle. During a turn, follow the configured follow-up behavior |
| `Ctrl+Enter` or `Ctrl+O` | Steer the current turn immediately, or send when idle |
| `Ctrl+Q` | Queue the prompt during a turn, or send it when idle |
| `Shift+Enter` or `Alt+Enter` | Insert a newline |
| `Tab` | Move between the prompt and scrollback. From the prompt, jump to the first unread agent reply when one exists |
| `Shift+Tab` | Cycle `default`, `accept-edits`, `auto`, and `always-approve` permission modes |
| `Ctrl+C` | Close a completion or information overlay. In the main session, stop the current turn and restore queued input. When idle, clear the main draft. In a [child view](#subagent-transcript-view), stop the child and cancel pending follow-ups |
| `Esc` | Follow the current context's cancel, close, focus, clear, or rewind behavior |
| `Ctrl+.` | Open the searchable keyboard help overlay |
| `?` | Open keyboard help when the prompt is empty and no overlay is open |
| `Ctrl+R` | Open prompt history when no modal overlay is open |
| `F5` | Retry loading history when the outdated-history notice is shown |
| `Ctrl+T` | Show or hide the todo list |
| `Ctrl+D` | Exit when the prompt is empty and no modal is open |
| `Ctrl+V` or `Alt+V` | Read an image from the system clipboard and attach it, when the prompt has focus |

`Shift+Tab` is available in the root session, except while most overlays are
open (`/permissions` still cycles). `Ctrl+.` does not open help while a
permission, delete, or rewind card is up. The effective permission mode can
still be limited by workspace trust.

## Prompt input

### Sending and focus

| Key | Action |
| --- | --- |
| `Enter` | Send the prompt when idle. During an active turn, use the configured follow-up behavior, which defaults to steering |
| `Ctrl+Enter` | Steer the current turn without stopping it, or send when idle |
| `Ctrl+O` | Steer the current turn without stopping it, or send when idle |
| `Ctrl+Q` | Queue the current draft until the turn ends, or send when idle |
| `Shift+Enter` or `Alt+Enter` | Insert a newline |
| `Tab` | Focus the scrollback pane, landing on the first unread agent reply when one exists |
| `↑` or `↓` | Move within a multiline draft. At the first or last visual row, recall the previous or next prompt from history instead. With an empty prompt and queued messages, `↑` opens the queue first |
| `PageUp` or `PageDown` | Scroll the transcript by one page |
| `Ctrl+R` | Search prompts from the current workspace. `↑` and `↓` select a result, `Enter` replaces the draft, and `Esc` closes the history picker |
| `@` | Open workspace file completion when it starts a whitespace-delimited token |
| `/` | Open slash command completion when the whole draft is a `/` command with no spaces |

When a completion list is open, `↑` and `↓` move through its entries. `PageUp`
and `PageDown` move by a page. `Tab`, `Right`, or `Enter` completes the
selected entry where the footer offers that action. `Ctrl+Enter` runs the
selected command or inserts the selected file, like `Enter`; `Ctrl+O` and
`Ctrl+Q` do nothing while a completion list is open. `Esc` dismisses the list.

### Editing the draft

| Key | Action |
| --- | --- |
| `←` or `→` | Move by one character |
| `Home` or `Ctrl+A` | Move to the start of the current line |
| `End` or `Ctrl+E` | Move to the end of the current line |
| `Control+B` | Move left by one character, even while a foreground command runs |
| `Ctrl+F` | Move right by one character |
| `Alt+B`, `Ctrl+←`, or `Alt+←` | Move left by one word |
| `Alt+F`, `Ctrl+→`, or `Alt+→` | Move right by one word |
| `Backspace` or `Ctrl+H` | Delete behind the cursor |
| `Delete` or `Ctrl+D` | Delete ahead of the cursor |
| `Alt+Backspace` or `Ctrl+Backspace` | Delete the previous word |
| `Alt+D`, `Super+D`, or `Ctrl+Delete` | Delete the next word |
| `Ctrl+W` | Cut back to the previous whitespace-delimited word |
| `Ctrl+U` | Cut back to the start of the line. At the start of a line, join it to the previous line |
| `Ctrl+K` | Cut forward to the end of the line. At the end of a line, join the next line |
| `Ctrl+Y` | Insert the last cut text at the cursor |
| `Ctrl+Z` or `Super+Z` | Undo the last edit |
| `Ctrl+Shift+Z` or `Super+Shift+Z` | Redo an edit |
| `Ctrl+P` or `Ctrl+N` | Move vertically through a multiline draft |

The `Ctrl+D` behavior depends on the draft. With text in the prompt it deletes
the next character. With an empty prompt it exits the TUI when no modal is open.

## Escape behavior

`Esc` is context-sensitive. The following rules apply in the main session.

| State | Key sequence | Result |
| --- | --- | --- |
| Completion list open | `Esc` | Dismiss the completion list |
| Queue focused | `Esc` | Unfocus the queue and return to the composer |
| Queue item being edited | `Esc` | Cancel the edit and restore the previous draft |
| Prompt focused with a non-empty draft | `Esc`, then `Esc` within 800 ms | Clear the draft |
| Empty prompt with conversation history | `Esc`, then `Esc` within 800 ms | Open the rewind picker |
| Scrollback focused with a draft | `Esc` | Return focus to the prompt |
| Scrolled away from the latest output | `Esc` | Return to the latest output when the footer offers that action |
| Modal or search overlay open | `Esc` | Clear the search query or leave search mode first, then close the overlay |
| Prompt history picker open | `Esc` | Close the picker immediately, without clearing the query first |

Returning to the latest output takes priority: while scrolled away, the first
`Esc` goes back to the bottom before any draft-clear or rewind action arms.
The first press in a two-press action displays a short hint. A single `Esc`
does not cancel an active turn. Use `Ctrl+C` to stop it. When idle with a
draft, `Ctrl+C` clears the draft instead.

## Scrollback navigation

Press `Tab` from the prompt to focus the scrollback. Printable characters return
focus to the prompt and insert the character.

| Key | Action |
| --- | --- |
| `↑` or `↓` | Select the previous or next transcript entry |
| `Enter` | Collapse or expand the selected entry |
| `←` or `→` | Collapse or expand the selected entry, or move between a group header and its first item |
| `Home` | Scroll to the top |
| `End` | Follow the latest output |
| `[` or `]` | Jump to the previous or next user prompt |
| `PageUp` or `PageDown` | Scroll by one page |
| `Tab` | Return focus to the prompt |

## Follow-ups and the queue

Tandrio separates a follow-up that should run after the current turn from a
steering message that should be delivered at the next safe opportunity.

| Key | Action |
| --- | --- |
| `Enter` | Use the configured follow-up behavior. The default is steer |
| `Ctrl+Q` | Queue the draft explicitly during a turn, or send it when idle |
| `Ctrl+O` or `Ctrl+Enter` | Steer the current turn explicitly, or send when idle |
| `↑` on an empty prompt | Open the queue when pending messages exist |
| `/queue` | Open the queue explicitly. With an empty queue it only shows a hint |

When the queue is focused, use the following controls.

| Key | Action |
| --- | --- |
| `↑` or `↓` | Select a queued message |
| `j` or `k` (also `J` or `K`) | Move the selected message down or up |
| `Enter` | Steer the selected prompt when the action is available. While editing a queued prompt, save the edit |
| `e` or `E` | Edit the selected queued prompt |
| `d` or `D` | Delete the selected queued prompt |
| `x` | Ask for confirmation before stopping the current task and running the selected message |
| `y` | Confirm the interrupt-and-run action |
| `n` or `Esc` | Cancel the interrupt confirmation |
| `PageUp` or `PageDown` | Move by one page |
| `Esc` | Unfocus the queue |

Queued messages that are already being delivered are locked: they cannot be
edited or deleted, and reordering is unavailable while any message is locked.
A narrow terminal can hide queue actions. Resize the terminal when the footer
asks you to review the selected row.

## Help, commands, and file completion

The slash and file completion cards use the same navigation pattern.

| Key | Action |
| --- | --- |
| `↑` or `↓` | Select an entry |
| `PageUp` or `PageDown` | Move by one page |
| `Tab` | Complete the selected slash command or file mention |
| `Right` | Insert the selected file mention |
| `Enter` | Run the selected slash command or insert the selected file mention |
| `Esc` | Dismiss the completion card |

The `Ctrl+.` help overlay adds these controls.

| Key | Action |
| --- | --- |
| `↑` or `↓` | Select a help row |
| `PageUp` or `PageDown` | Move by one page |
| `←` or `→` | Collapse or expand a help group or row |
| Type text or `/` | Search the help rows |
| `Backspace` | Remove the last search character |
| `Esc` | Clear the search or leave search mode, then close the help overlay |

## Permission prompts

When a permission card appears while you have a draft in the composer or the
queue is focused, focus stays where it is so in-flight typing is not captured
by the card. Press `Tab` to move focus into the card; the choice keys below
apply once the card has focus. With an empty composer, the card takes focus
immediately. The available choices depend on the requested action and
workspace policy.

You can answer the active request from any conversation. The tool line identifies
the requester. A subagent's session grant applies only to that subagent.
`N more pending` counts other requests still waiting, excluding the current one.
On narrow screens the count shortens to `N more` or `+N`.

Press `F6` or click its label to go to the conversation that requested
approval. `F6 View agent` opens the requesting subagent. `F6 View root`
takes you to root only when root made the request. Once there, the label
disappears and pressing `F6` again has no effect. After the pending requests
are resolved, use the sidebar or `/subagents` to navigate elsewhere.

On narrow screens the labels shorten to `F6 Agent` and `F6 Root`. When
neither the header nor the footer has room for the label, you can still
press `F6` to reach the requester, including from a historical conversation.
Only visible labels are clickable.

Switching conversations keeps the request open and preserves your place
in the card as far as the new layout allows. Keystrokes and clicks from
the previous view are ignored. If a shortcut was held during the switch,
release it, wait one second and try again. A fresh `Ctrl+C` can still
interrupt the current conversation while the new view is waiting to draw.

| Key | Action |
| --- | --- |
| `↑` or `↓` | Select a choice. While reviewing an edit preview, scroll the transcript instead |
| `j` or `k` | Select a choice, or scroll while reviewing an edit preview |
| `1` through `4` | Choose the displayed numbered option |
| `y` | Allow once when available |
| `a` | Allow for this session when available |
| `n` | Deny |
| `c` | Deny and enter guidance when available |
| `Enter` | Submit the selected choice |
| `←` or `→` | Collapse or expand the classifier's reason when one is shown |
| `PageUp` or `PageDown` | Review more of the request |
| `Ctrl+F` | Expand or collapse request details |
| `Tab` | Move focus into the permission card when it appeared behind a draft or the queue. No action while editing guidance |
| `Esc` | Deny the request, or leave the guidance editor |
| `Ctrl+C` | Cancel the request |

You can allow a command or edit from the first page. On a small screen,
the first page may show only a warning or explanation. Use `PageUp` and
`PageDown` to inspect the full command or edit.
Paging and switching conversations do not change the available choices.
Keyboard shortcuts work even when a choice is outside the visible area.

If the card says `Resize`, enlarge the terminal to show the request.
`Incomplete arguments` means the MCP request lacks displayable argument
values. You can still deny either request with `n` or `Esc`, but you
cannot allow it while that warning is shown.

While editing guidance, use `Backspace`, `Delete`, `←`, `→`, `Home` and
`End` to edit the text. Press `Enter` to submit non-empty guidance and
`Esc` to leave the guidance editor.

For how Tandrio remembers trusted and restricted directories, see
[Workspace trust](configuration.md#workspace-trust).

## Common overlays

Most list overlays show their own footer. The common pattern uses `↑` and `↓`
for selection, `PageUp` and `PageDown` for paging, `←` and `→` for collapsing or
expanding details, `Enter` to choose, and `Esc` to close. Searchable overlays
activate search as soon as you type (`/` also focuses the search bar as an
optional prefix). On toggleable lists (`/skills`, `/settings`, and `/model`), `Space`
toggles or opens the selected row when the list is focused and inserts a space
while typing in search; other searchable overlays ignore `Space` on an empty
query and append it once a search is active. Reload/reconnect actions in
`/skills` and `/mcps` use `Ctrl+R`. In `/model`, `Space` sets or clears the
`[small]` small-model role without changing the main model, and `Ctrl+X` clears
it directly (also available via `/model --small <model>` and
`/model --small none`). `Esc` clears the query before it closes the
overlay. While a search is active, `Enter` moves the selection instead of
choosing (except in `/settings`), and `Esc` steps back one layer at a time:
out of a value picker, detail view, or pending delete confirmation before
closing. `PageUp` and `PageDown` scroll expanded details before paging the
list.

| Overlay | Useful keys |
| --- | --- |
| `/resume` | `↑/↓` select, `←/→` or `Tab` switch page, `PageUp/PageDown` inspect details, `Enter` resume, `Delete` then `y` delete (only while search is inactive) |
| `/settings` | `↑/↓` select, `←/→` show details, `Enter` or `Space` open the value picker or choose a value, `Esc` leave the picker, then close |
| `/model` | `↑/↓` select, type or `/` to search, `→` show details, `←` or `Esc` leave details, `Enter` choose main model outside the detail view, `Space` set or clear `[small]` model, `Ctrl+X` clear `[small]` model, `Esc` close (or `/model --small <model\|none>`) |
| `/effort` | `↑/↓` or `j/k` select, `PageUp/PageDown` page, `Enter` choose, `Esc` close |
| `/permissions` | `↑/↓` or `j/k` select, `Enter` choose a mode, `Shift+Tab` cycle modes, `Esc` close |
| `/skills` | `↑/↓` select, `Space` toggle, `Enter` fold or unfold a group, `Ctrl+R` reload, `←/→` expand, `Esc` close |
| `/mcps` | `↑/↓` select, `Enter` show tools, `Ctrl+R` reconnect, `←/→` expand, `Esc` close |
| `/copy` | `↑/↓` or `j/k` select a reply, `Enter` copy it, `Esc` close |
| `/tasks` | `↑/↓` or `j/k` select, `Enter` open a task log, `x`, `s`, or `Delete` stop the task, `PageUp/PageDown` page the log, `r` retry a failed page, `q` or `Esc` go back |
| `/changes` | `↑/↓` or `j/k` scroll, `Home/End` jump, `→` show paths, `←` or `Esc` return |
| `/status` and detail lists | `↑/↓` or `j/k` select, `Enter` copy, `→` open details, `←` or `Esc` return |
| `/context` | `↑/↓` select a source or prompt, `Enter` expands or collapses details, `Page Up/Page Down` scroll, `Esc` closes |
| `/agents` | Browse role definitions, `Enter` show role details, `Esc` clear the search or close |
| `/subagents` | Inspect running and completed tasks, `↑/↓` or `j/k` select, `PageUp/PageDown` page, `Enter` open the selected child, `Esc` close |
| `/subagents close <session_id>` | From the root composer, close a completed resident child using its full session ID. Tasks already handed to the parent keep running. |

Confirmation cards use `y` to confirm and `n` or `Esc` to cancel unless the
footer shows a different choice. Cards with a choice list also accept `↑`/`↓`
plus `Enter`, and default to Cancel.

To choose the startup model and set its default thinking level, see
[Model selection and reasoning](configuration.md#model-selection-and-reasoning).

## Background commands

Use `/tasks` to inspect output or stop a running task. The agent chooses how long to wait when it calls `bash`. Editing the draft leaves foreground commands running in the foreground.

| `block_until_ms` | Behavior | Default total time limit |
| --- | --- | --- |
| Omitted | Wait up to 30 seconds, then move to the background if still running. | 10 hours |
| `0` | Start in the background immediately. | 10 hours |
| Positive | Wait that many milliseconds, then move to the background only if still running. | 10 hours |

Foreground-only roles keep the 120-second default and reject explicit `block_until_ms`. When background execution is available, a new stall alert can return a task ID before the requested wait ends. Silence is measured from command start or the last new output, including foreground time.

A positive Bash `timeout` covers the whole command, including foreground time and output draining. Tandrio caps values above 300000 ms at 300000 ms. A lower host limit also applies to background-capable Bash. Omitting `timeout` or passing `0` uses the host limit (normally 10 hours) or 120 seconds for foreground-only roles. The 300000 ms cap applies only to `timeout`.

If the total deadline arrives before or at the same time as a move to the background, Tandrio stops the command without returning a running task ID. Moving a task to the background, querying it, handing it off or retaining it keeps the original deadline.

A background launch receipt shows `task_id` and `auto_wake`. Older transcripts can also show `detached: false`. Use the task ID to follow the command. Check `wait_reason`, `background_ms`, `output_bytes`, `stall_count` and `stalled` when assessing progress.

Bash uses the confirmed process start when the backend provides one. For a remote command with no trustworthy start time, the foreground wait and total runtime budgets begin when the host dispatches the request. Silence is measured only from the first observed output or receipt of the command handle, whichever comes first. Each new output restarts the silence timer.

### Verify a test run

For example, these Bash arguments give a test run 30 seconds in the foreground. Choose an interval that suits the command.

```json
{"command":"cargo test"}
```

If Bash returns a `task_id`, use it in `get_task_output`. Replace the example ID with the returned value.

```json
{"task_ids":["b-42"],"timeout":60000}
```

This example waits up to 60 seconds for all listed tasks (up to 20 IDs). The query caps positive `timeout` values at 300000 ms. Omitting it or setting it to `0` gives a snapshot. A query deadline leaves the process running. Choose a wait based on how long the work normally takes. Check each final status and exit code before reporting success. A successful query can show `exit: 7`, which means the command failed. For more output, use `read_file` on the returned `output_file` when available. Wait before reading generated files or writing to the same build directory. Background work can continue changing the workspace even after `/rewind`, which rolls back conversation history without stopping processes or restoring files.

After 120 seconds without new output, `suspected_stall` ends a blocking query early. A running task marked `peer_stalled` has no alert of its own. Another task in the same query triggered the return. Finished tasks keep their real results. A query that expires reports `deadline` or, if output arrived since the previous blocking observation, `deadline_with_output`.

Alerts recur every 120 seconds of continuous silence. Even repeated output resets the interval. A snapshot may show `stalled: true` without consuming the alert. Concurrent waits can each return once for the same alert. Later waits continue normally.

For snapshot-only ACP terminals, Tandrio checks progress every 30 seconds and samples again before a conditional stop. An unavailable, incomplete or timed-out snapshot yields `progress_unknown`. Treat that as insufficient evidence of a hang.

Inspect output, logs or source before diagnosing a hang. A silent build can be healthy. The current owner can stop a confirmed hang even before the first alert or close a healthy service with `kill_task({"task_id":"b-42"})`. No extra snapshot is required. Tandrio rejects stale requests when progress resumes, monitoring becomes unreliable or ownership changes. Reassess the current state before making a new request. Users can stop individual tasks in `/tasks`. Verify the actual exit status and cleanup after a stop.

If `kill_task` reports an unconfirmed result, wait with a positive `get_task_output` timeout. If the stop request was accepted, the current owner can retry `kill_task` with the same bare task ID to check the original stop without sending another signal. Cleanup can also remain unconfirmed after a natural exit. Check the exit reason and cleanup before reporting the outcome.

A wait can expire or be cancelled just before Tandrio reads an exit status. If the result shows `wait_reason: deadline` or `wait_reason: cancelled`, use a fresh snapshot to confirm the exit before reporting success.

### Keep a development server running

Start a development server in the interactive root session with these Bash arguments.

```json
{"command":"npm run dev","block_until_ms":0}
```

You can also ask a subagent to start the service in a persistent workspace, run the tests and leave the service running. The child should check readiness and wait for the tests to finish. After the host transfers the running process, the parent can query and close it using the original ID in a new request. A handoff leaves the test outcome to be checked separately.

Bash rejects both boolean values of the retired `detach` argument before launch. Use `get_task_output({"task_ids":["b-42"],"timeout":0})` with the returned ID to inspect the startup log. Check readiness separately, for example by requesting the service’s health endpoint. Keep the task ID and stop the service with `kill_task` when finished. See [Background tasks and services](subagents.md#background-tasks-and-services).

### When a turn ends

An interactive root can keep a service running across turns. You can ask for this in ordinary language. Tandrio supplies the agent with the current list of running tasks. The agent confirms every listed ID exactly once in its final response, for example when the only listed ID is `b-42`.

```json
{"answer":"The tests passed. The development server is still running.","retain_task_ids":["b-42"]}
```

Tandrio shows the answer and lists retained tasks as pending. If the list changes or the reply is incomplete, the agent must answer again using the latest list. Mentioning an ID in prose does not retain it. A streamed draft can be superseded. When the list is empty, ordinary replies work as usual.

The owner must settle stopped or exited tasks first. Completion requires a real terminal result, drained output, confirmed cleanup and delivery to the owner’s session. A failed test still counts as a finished command. Children should finish their tests before handing off remaining processes. Headless roots must resolve all tasks before finishing. Waiting and querying never trigger end-of-turn reminders.

A stall can wake an eligible idle owner once per period of continuous silence. A transferred or retained task’s final result can wake it separately, even with ordinary [automatic wake-up](configuration.md#background-tasks) disabled. An active turn receives updates directly. After you interrupt, pending work stays visible until you send another message.

Closing the root ends running tasks across the tree, including retained services. On resume, check the recorded exit and any unconfirmed cleanup before retrying. Tandrio does not reattach to a process using a saved PID.

Headless `-p` runs one turn. If the prompt is rejected before sampling starts, Tandrio reports the error on `stderr` and exits with code 1. A normal answer goes to `stdout`. Slow progress output on `stderr` preserves an already queued completion for the same prompt. A verification error leaves the proposed answer off `stdout`, prints the reason and task list to `stderr` and exits with code 1. Legacy detached services appear on `stderr` when still running or finished with an unread result. On exit Tandrio attempts to stop tasks across the entire agent tree, including detached services. Unconfirmed cleanup also changes a successful exit to code 1.

The TUI and ACP display the host’s task report separately from the agent’s reply. Check the owner and task ID before following up. If Tandrio cannot verify the origin of a restored task, it warns you and excludes that task from verification. Inspect it in `/tasks` before relying on its results.

## Subagent transcript view

The sidebar counts subagents that have not been closed. Use `See all` to
include historical rows marked `○ closed`. A red `! failed` indicates an
error, and a gray `■ interrupted` indicates an interrupted turn.

In the sidebar, `N waiting` counts subagents waiting for approval. On the
approval card, `+N` counts requests after the current one. For example, if
two subagents have four pending requests between them, the sidebar shows
`2 waiting` and the card shows `+3`. When nobody is waiting, the heading
shows how many subagents are running or, if none are running, starting.

Open `/subagents` and select a child to follow its work. In a headless `-p` run, unfinished subagent work detected just before session cleanup produces a warning on stderr and exit code 1. The parent answer may already be on stdout. See [collecting results](subagents.md#send-follow-ups-and-collect-results).

When a child session is open, `Tab` moves between the child composer and its
transcript. While the composer has focus, `↑`, `↓`, `Home`, and `End` keep
their composer behavior; while the transcript has focus, `↑`, `↓`, `Home`,
`End`, `PageUp`, and `PageDown` scroll or select in the child transcript.
`Enter` on a selected subagent row opens that nested child; on other entries
it toggles collapse, as do `←` and `→`. `Esc` returns to the parent session.

Sending works the same for `Enter`, `Ctrl+Enter` and `Ctrl+O`. The message
goes to the child with no steer/queue distinction. `Ctrl+C` first closes an
open delete or rewind card. Otherwise, cancelling the active child stops its
turn and cleans up the tasks it still owns. Tasks already handed off remain
with their new owner. If the child is idle, cancellation clears pending
follow-ups only. The parent’s queue and your draft stay intact.

Root-session actions such as `Ctrl+Q`, `Shift+Tab`, and `Ctrl+R` are unavailable
while viewing a child transcript.

See [Subagents](subagents.md) for how to delegate work and collect results.
You can also [adjust capacity and wait times](configuration.md#subagent-limits)
or [define custom roles](configuration.md#custom-subagent-roles).

## Terminal and layout notes

- The bottom action bar is the best reference for the current state. It may
  replace a long label with a compact form on a narrow terminal.
- Resize the terminal when a modal footer says an action is unavailable because
  the selected content is off screen.
- `Ctrl+Q` can be intercepted by terminal software. Use `/queue` to review
  messages and `/settings` or `/steer` to change follow-up behavior when that
  happens.
- `Ctrl+V` and `Alt+V` read an image from the system clipboard when pressed
  with the prompt focused; they do not wait for a terminal paste event. Plain
  text paste continues to use the terminal paste event.
- Tandrio also supports the mouse. The wheel scrolls the surface under the
  pointer, dragging selects text and copies it on release, and transcript
  entries and the prompt can be clicked.

## Related documentation

| Guide | What you'll find |
| --- | --- |
| [Interactive usage](usage.md) | Interactive workflows and slash commands |
| [Configuration](configuration.md) | Settings, defaults and TOML examples for permissions, workspace trust and follow-ups |
| [Subagents](subagents.md) | Delegating tasks, sending messages and managing child sessions |
| [Skills](skills.md) | Installing, discovering and reloading skills |
| [MCP](mcp.md) | Configuring MCP servers and using their tools |
