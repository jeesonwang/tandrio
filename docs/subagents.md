# Subagents

A subagent works in its own conversation and shares the project directory with its parent. File edits are visible to both. Give each child a clear task and coordinate edits to shared files. Open `/agents` in an interactive session to inspect the agents.

## Start a child

The parent calls `spawn_agent` with a short `task_name` and a nonblank `message`. For example, to ask the built-in reviewer to check a change in a fresh context, the parent can send these arguments.

```json
{
  "task_name": "review",
  "agent_type": "reviewer",
  "message": "Review the current diff for regressions and report the affected files.",
  "fork_turns": "none"
}
```

The call returns before the task finishes. Save the returned `task_name`, which contains the child's path, such as `/root/review`. Active names are reserved and reused names can acquire a suffix. Use the returned path for later calls. Relative paths such as `review` resolve from the calling agent.

Choose how much context to share.

- Omit `fork_turns` to follow the role. The built-in `default` role inherits the conversation. The built-in `explorer` and `reviewer` start fresh.
- Use `"none"` for an independent task. Include the files, constraints and expected result in the message. A fresh child can use a different model.
- Use `"all"` when the child needs the parent conversation. It inherits the parent model and rejects an explicit `model` argument.

The host resolves specific model requests from the user's instructions. When available, the tool's `model` argument accepts the grades `small` and `default`. See [subagent model selection](configuration.md#subagent-model-selection) for precedence and fallback behavior.

## Send follow-ups and collect results

Call `send_agent_message` with `target`, `message` and `mode`. The response includes `accepted` and `message_id`. It acknowledges delivery separately from task completion.

| Mode | When to use it |
| --- | --- |
| `steer` | Redirect work in progress or start a turn on an idle child. |
| `queue` | Give the child another task to process after the current one. |
| `note` | Provide information without starting a turn. Only this mode can target `/root`. |

Use `wait_agent` when blocked on a message or a direct child's completion. Read both `message` and `timed_out`. A timeout leaves the child running. New user input can interrupt a wait at `/root` with `timed_out = false`, so check the message before treating the work as complete. Use `get_task_output` separately for background Bash tasks.

By default, omitting `timeout_ms` waits up to **30 seconds**. Tandrio raises values from 0 through 9,999 to **10 seconds**. It rejects negative values and values above **3,600,000 ms** (1 hour). A message or completion can end the wait earlier. See [subagent limits](configuration.md#subagent-limits) to change these defaults.

Use `list_agents` to inspect resident agents. For finished turns it includes `last_turn_id` and, when available, the last 32 KiB of `last_message`. Check `truncated` before relying on the excerpt. Set `path_prefix` to inspect a subtree if the full listing exceeds 64 KiB.

## Delegation and capacity

A child can delegate when its [role](configuration.md#custom-subagent-roles) permits delegation and it has access to `spawn_agent`. A grandchild such as `/root/review/tests` shares the same capacity limit as its parent.

The default is **6 resident subagents** across the tree. The root is excluded. Idle residents and pending slot reservations count toward the limit. Tandrio can unload an eligible idle agent to make room. If no slot is available and no agent can be unloaded, a new spawn can fail. Set `[subagents]` → `max_resident = 0` to disable spawning.

An unloaded agent can resume on a follow-up if Tandrio can rebuild its saved configuration and obtain a slot. If the saved configuration can no longer be restored, start a new child and include the context it needs.

## Interrupt, rewind and delete

- `interrupt_agent` takes a `target` path and cancels another agent's current turn. The agent stays loaded and its background tasks continue. You cannot target `/root`.
- An open subtree can block a parent rewind. A refused rewind leaves running children active. Once the children finish or are interrupted, a rewind across their work can succeed with a warning. Rewinding the conversation leaves workspace files unchanged.
- Deleting the parent session also removes its child records after shutdown.
