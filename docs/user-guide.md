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
| `Tab` | Move between the prompt and scrollback |
| `Shift+Tab` | Cycle `default`, `accept-edits`, `auto`, and `always-approve` permission modes |
| `Ctrl+C` | Close a completion or information overlay. In the composer or queue, stop the current turn and restore queued input |
| `Esc` | Follow the current context's cancel, close, focus, clear, or rewind behavior |
| `Ctrl+.` | Open the searchable keyboard help overlay |
| `?` | Open keyboard help when the prompt is empty and no overlay is open |
| `Ctrl+R` | Open prompt history |
| `Ctrl+T` | Show or hide the todo list |
| `Ctrl+D` | Exit when the prompt is empty and no modal is open |
| `Ctrl+V` or `Alt+V` | Paste a clipboard image when the terminal delivers an image paste event |
| `Ctrl+B` | Send the active Bash command to the background when the footer offers this action |

`Shift+Tab` is available in the root session. The effective permission mode can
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
| `Tab` | Focus the scrollback pane |
| `↑` or `↓` | Move within a multiline draft. With an empty prompt, `↑` opens the queue when queued messages are available |
| `Ctrl+R` | Search prompts from the current workspace. `↑` and `↓` select a result, `Enter` replaces the draft, and `Esc` closes the history picker |
| `@` | Open workspace file completion |
| `/` | Open slash command completion |

When a completion list is open, `↑` and `↓` move through its entries. `PageUp`
and `PageDown` move by a page. `Tab`, `Right`, or `Enter` completes the
selected entry where the footer offers that action. `Esc` dismisses the list.

### Editing the draft

| Key | Action |
| --- | --- |
| `←` or `→` | Move by one character |
| `Home` or `Ctrl+A` | Move to the start of the current line |
| `End` or `Ctrl+E` | Move to the end of the current line |
| `Ctrl+B` | Move left by one character. When an active Bash command is available, the footer action takes priority |
| `Ctrl+F` | Move right by one character |
| `Alt+B` or `Ctrl+←` | Move left by one word |
| `Alt+F` or `Ctrl+→` | Move right by one word |
| `Backspace` or `Ctrl+H` | Delete behind the cursor |
| `Delete` or `Ctrl+D` | Delete ahead of the cursor |
| `Alt+Backspace` or `Ctrl+Backspace` | Delete the previous word |
| `Alt+D` or `Ctrl+Delete` | Delete the next word |
| `Ctrl+W` | Cut back to the previous whitespace-delimited word |
| `Ctrl+U` | Cut back to the start of the line |
| `Ctrl+K` | Cut forward to the end of the line |
| `Ctrl+Y` | Insert the last cut text at the cursor |
| `Ctrl+Z` | Undo the last edit |
| `Ctrl+Shift+Z` | Redo an edit |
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
| Modal or search overlay open | `Esc` | Clear the search query first, then close the overlay |

The first press in a two-press action displays a short hint. A single `Esc`
does not cancel an active turn. Use `Ctrl+C` to stop it.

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
| `/queue` | Open the queue explicitly |

When the queue is focused, use the following controls.

| Key | Action |
| --- | --- |
| `↑` or `↓` | Select a queued message |
| `j` or `k` | Move the selected message down or up |
| `Enter` | Steer the selected prompt when the action is available |
| `e` | Edit the selected queued prompt |
| `d` | Delete the selected queued prompt |
| `x` | Ask for confirmation before stopping the current task and running the selected message |
| `y` | Confirm the interrupt-and-run action |
| `n` or `Esc` | Cancel the interrupt confirmation |
| `PageUp` or `PageDown` | Move by one page |
| `Esc` | Unfocus the queue |

Queued messages that are already being delivered are locked. A narrow terminal
can hide queue actions. Resize the terminal when the footer asks you to review
the selected row.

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
| `Esc` | Clear the search, then close the help overlay |

## Permission prompts

Permission cards take priority over the composer. The available choices depend
on the requested action and workspace policy.

| Key | Action |
| --- | --- |
| `↑` or `↓` | Select a choice |
| `j` or `k` | Select a choice |
| `1` through `4` | Choose the displayed numbered option |
| `y` | Allow once when available |
| `a` | Allow for this session when available |
| `n` | Deny |
| `c` | Deny and enter guidance when available |
| `Enter` | Submit the selected choice |
| `PageUp` or `PageDown` | Review more of the request |
| `Ctrl+F` | Expand or collapse request details |
| `Tab` | Move from the guidance editor to the permission choices |
| `Esc` | Deny the request, or leave the guidance editor |
| `Ctrl+C` | Cancel the request |

While editing guidance, normal text editing keys apply. Press `Enter` to submit
the guidance and `Esc` to leave the guidance editor.

## Common overlays

Most list overlays show their own footer. The common pattern uses `↑` and `↓`
for selection, `PageUp` and `PageDown` for paging, `←` and `→` for collapsing or
expanding details, `Enter` to choose, and `Esc` to close. Searchable overlays
activate search as soon as you type (`/` also focuses the search bar as an
optional prefix). On toggleable lists (`/skills` and `/settings`), `Space`
toggles or opens the selected row when the list is focused and inserts a space
while typing in search; other searchable overlays ignore `Space` on an empty
query and append it once a search is active. Reload/reconnect actions in
`/skills` and `/mcps` use `Ctrl+R`. `Esc` clears the query before it closes the
overlay.

| Overlay | Useful keys |
| --- | --- |
| `/resume` | `↑/↓` select, `Tab` switch page, `←/→` expand, `PageUp/PageDown` inspect details, `Enter` resume, `Delete` then `y` delete |
| `/settings` | `↑/↓` select, `←/→` show details, `Enter` or `Space` choose a value, `Esc` close |
| `/model` | `↑/↓` select, type or `/` to search, `→` show details, `Enter` choose, `Esc` close |
| `/effort` | `↑/↓` or `j/k` select, `PageUp/PageDown` page, `Enter` choose, `Esc` close |
| `/permissions` | `↑/↓` or `j/k` select, `Enter` choose a mode, `Esc` close |
| `/skills` | `↑/↓` select, `Space` toggle, `Ctrl+R` reload, `←/→` expand, `Esc` close |
| `/mcps` | `↑/↓` select, `Enter` show tools, `Ctrl+R` reconnect, `←/→` expand, `Esc` close |
| `/copy` | `↑/↓` or `j/k` select a reply, `Enter` copy it, `Esc` close |
| `/tasks` | `↑/↓` or `j/k` select, `Enter` open a task log, `r` retry a failed page, `q` or `Esc` go back |
| `/changes` | `↑/↓` or `j/k` scroll, `Home/End` jump, `→` show paths, `←` or `Esc` return |
| `/status` and detail lists | `↑/↓` or `j/k` select, `Enter` copy, `→` open details, `←` or `Esc` return |
| `/subagents` | `↑/↓` or `j/k` select, `PageUp/PageDown` page, `Enter` open the selected child, `Esc` close |

Confirmation cards use `y` to confirm and `n` or `Esc` to cancel unless the
footer shows a different choice.

## Subagent transcript view

When a child session is open, the child transcript receives the navigation
keys. `Esc` returns to the parent session. `Tab` moves between the child
transcript and its composer. `↑`, `↓`, `Home`, `End`, `PageUp`, and `PageDown`
scroll the child transcript. `Enter` toggles the selected entry, while `←` and
`→` collapse or expand it.

`Ctrl+C` targets the active child turn. `Ctrl+B` backgrounds an active Bash
command in the child when available. Root-session actions such as `Ctrl+Q`,
`Shift+Tab`, and `Ctrl+R` are unavailable while viewing a child transcript.

## Terminal and layout notes

- The bottom action bar is the best reference for the current state. It may
  replace a long label with a compact form on a narrow terminal.
- Resize the terminal when a modal footer says an action is unavailable because
  the selected content is off screen.
- `Ctrl+Q` can be intercepted by terminal software. Use `/queue` to review
  messages and `/settings` or `/steer` to change follow-up behavior when that
  happens.
- `Ctrl+V` and `Alt+V` are recognized for clipboard image paste. Plain text
  paste continues to use the terminal paste event.
- Tandrio also supports mouse selection, scrolling, and clicking the prompt.
  Mouse behavior follows the same focused-pane rules as the keyboard.

For the broader interactive workflow, see [Interactive usage](usage.md). For
permission modes, trust, and follow-up configuration, see
[Configuration](configuration.md).
