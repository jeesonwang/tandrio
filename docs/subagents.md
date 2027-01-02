# Subagents

A subagent works in its own conversation and shares the project directory with its parent. File edits are visible to both. Give each child a clear task and coordinate edits to shared files. Open `/subagents` to inspect running and completed tasks. Select a child and press Enter to open its conversation. Use `/agents` to browse role definitions.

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

Several queued messages can arrive together in the next turn. Check what the child completed before waiting for more results. A single turn can answer several messages.

Tandrio saves pending child results and notes accepted for unloaded agents. When you resume the original session, the recipient can receive these messages on its next turn. A restored note does not start a turn. Cancelling a turn after a coordination tool has taken effect keeps the tool’s receipt in the conversation.

Use `wait_agent` when blocked on a message or a direct child's completion. Read both `message` and `timed_out`. A timeout leaves the child running. New user input in the waiting agent’s own session can interrupt its wait with `timed_out = false`, so check the message before treating the work as complete. The child receives stall alerts and diagnoses its own commands. Wait for its report.

By default, omitting `timeout_ms` waits up to **30 seconds**. Tandrio raises values from 0 through 9,999 to **10 seconds**. It rejects negative values and values above **3,600,000 ms** (1 hour). A message or completion can end the wait earlier. See [subagent limits](configuration.md#subagent-limits) to change these defaults.

Use `list_agents` to inspect resident agents. For finished turns it includes `last_turn_id` and, when available, the last 32 KiB of `last_message`. Check `truncated` before relying on the excerpt. Set `path_prefix` to inspect a subtree if the full listing exceeds 64 KiB.

After resuming a session, an unloaded agent can be absent from `agents`. Query its exact path with `list_agents`, for example `{"path_prefix":"/root/review"}`. If the agent can be restored, the response includes `"resumable_path":"/root/review"` alongside the resident list. The query leaves the agent unloaded. Use the returned path with `send_agent_message` to continue work. The host checks the saved configuration, available capacity and current model restrictions when you send the task.

In a single-turn `-p` run, have the parent wait for all required results. A single wait can return when a child sends a `note` while still working, or when just one of several children finishes. Exiting stops remaining work throughout the tree. After a successful parent turn, the CLI checks for unfinished work just before it starts retiring the session. If any work is pending at that check, the CLI keeps the parent answer on stdout, warns on stderr and exits with code 1, even if the last child finishes during cleanup. Use an interactive session to keep working while children run.

## Background tasks and services

Ask a child to start a service, run integration tests and keep the service running. The child should check readiness, wait for its tests, investigate hangs and report the actual results. A ready service or a successful [background command](user-guide.md#background-commands) launch says nothing about whether tests passed.

When the child submits its answer, Tandrio handles each remaining process separately.

- A running task can move to the direct parent. If the task has a current stall alert, the first submission in that period of silence prompts the child to investigate. The next submission can transfer the still-running task. New output starts a new period.
- An exited, stopping or draining task stays with its owner for verification. Before reporting a command as finished, check its actual result, output draining, cleanup and delivery to that session.
- A transfer needs a live parent with access to both built-in task tools and a workspace that survives the child. If one task cannot transfer, the child receives its ID and reason. Other transfers stand. In an isolated workspace, wait for finite jobs and close services before finishing.

A successful transfer adds an entry to `background_tasks.handoffs` with the commit ID, original task identity, previous session and new owner. The command keeps its process, log, deadline and alert history. The parent uses the same bare ID with `get_task_output` or `kill_task` after the transfer. The previous owner loses control. If a parent is itself a subagent, it can later hand the task up one more level.

Only the interactive root can [keep running tasks across turns](user-guide.md#when-a-turn-ends). The agent confirms the exact host list in its final answer. Each confirmed ID appears in `retained_task_ids` and remains in `unresolved`. A headless root must settle every task.

A valid stall alert can wake an idle owner once per continuous period of silence, including immediately after transfer. A transferred or retained task’s final result can wake the owner separately. Busy owners receive updates in the current turn. A user interruption defers automatic wake-up until the next user input.

A history fork may show earlier task reports. The original session keeps responsibility for unread results and running processes. A child that inherits the transcript can summarize those reports without taking over the tasks. When an older fork is reopened, Tandrio uses the saved fork identities or the verified child boundary to distinguish inherited reports from new results. Replaying an inherited report cannot acknowledge the original delivery.

Old handoff receipts and any previous permissions are historical records only. Restoring a transcript cannot transfer a task or grant control. Earlier reports can include `detached_running` and `detached_finished`. New Bash calls reject `detach` even when set to false.

A bare task ID belongs to the current session. A direct parent with the corresponding tools can inspect a resident child’s task with the absolute owner path and ID. For example, to check the latest output of `b-42` from `/root/worker`, call `get_task_output` with one qualified ID and no blocking wait.

```json
{"task_ids":["/root/worker:b-42"],"timeout":0}
```

Qualified IDs are read-only. A parent cannot interrupt an agent with active commands or acknowledge its results. Siblings cannot use this address. Wait for the child’s report.

The current owner can close a healthy service or stop a confirmed hang using only the task ID. Inspect logs, output or source before concluding a task is stuck. Silence and expired waits alone are insufficient. A diagnosis can precede the first alert.

~~~json
{"task_id":"b-42"}
~~~

The host checks the original request against live progress. An old alert cannot be reused after new output. Without an alert, the host checks progress from the first receipt of the call. New output, uncertain monitoring or an ownership change can prevent a stop. After handoff the new owner must issue a fresh request. Verify terminal status and cleanup. Users can still stop one task from `/tasks`.

When a child ends with an error or a final permission denial, Tandrio tries to transfer eligible running tasks to the direct parent and cleans up the remaining owned work. A denial followed by guidance continues in the same child. A turn limit affects only tasks launched or taken over by that turn. Work inherited while idle or owned by another turn remains with its owner.

A trusted cancellation takes effect when the host accepts it. It closes admission and cleans up tasks the child still owns, including inherited tasks. A transfer committed before acceptance stays with the new owner. If parent capacity is full, the child retains responsibility. Wait for finite jobs or close services that are no longer needed before retrying.

## Delegation and capacity

A child can delegate when its [role](configuration.md#custom-subagent-roles) permits delegation and it has access to `spawn_agent`. A grandchild such as `/root/review/tests` shares the same capacity limit as its parent.

The default is **6 resident subagents** across the tree. The root is excluded. Idle residents and pending slot reservations count toward the limit. Tandrio can unload an eligible idle agent to make room. Automatic eviction skips agents with active commands. If no slot is available and no agent can be unloaded, a new spawn can fail. Set `[subagents]` → `max_resident = 0` to disable spawning.

An unloaded agent can resume on a follow-up if Tandrio can rebuild its saved configuration and obtain a slot. If the saved configuration can no longer be restored, start a new child and include the context it needs.

## Interrupt, rewind and delete

### Close a completed child

In the root conversation, open `/subagents` and select the completed, resident child. Copy the full session ID from the title, press **Esc**, then enter `/subagents close <session_id>` directly in the root composer. Close any remaining child sessions first. The host rejects active turns and pending work. A successful close leaves tasks already transferred to the parent under the parent’s control. Use the original task ID in the parent conversation to check or stop the service and verify its final result.

### Interrupt an agent

Press **Ctrl+C** in an active child conversation to cancel that child and clean up the tasks it still owns. On an idle child this clears pending follow-ups. Interrupting only the root’s response, cancelling a query or ending a wait leaves the child’s tasks alone.

An agent can call `interrupt_agent` for a direct child using its `target` path. The tool refuses interruption while the target has active commands. It cannot take over or stop a child’s tasks. A successful tool call stops the target’s current turn and cancels pending follow-ups from agents. This includes `queue` messages, undelivered `steer` messages and follow-ups claimed for a turn that has yet to start. The tool cannot target the calling agent or `/root`.

The tool result includes `previous_status` and `dropped_followups`. For example, interrupting a running turn with two queued tasks returns `{"previous_status":"running","dropped_followups":2}`. The count excludes the running turn and steers already delivered to it. Each sender gets a cancellation notice identifying the original `message_id`. Check the activity summary from `wait_agent` for that ID. The running turn reports its own result separately.

A cancelled turn leaves the agent `interrupted` unless other work starts. Clearing only pending messages, including a claimed follow-up waiting to start, preserves the last turn's status and result and adds no rewind checkpoint taint. An active turn can be interrupted regardless of who started it. An empty queue on an idle agent gives a count of zero. Interrupting an unloaded agent never loads it.

The agent retains its history, notes and results. Its descendants keep running. Send a new `steer` to continue in the same context. Messages accepted after the interrupt takes effect remain eligible to run.

A message you submit in a running child view steers the current turn. If that turn is cancelled before the correction is injected, the view reports the rejection and keeps your draft. It never starts a new turn with that correction. A delayed Ctrl+C for an earlier turn cannot cancel a newer turn or its pending work. In the main session, Ctrl+C still restores queued input to the composer.

### Rewind and delete

- An open subtree can block a parent rewind. A refused rewind leaves running children active. Once the children finish or are interrupted, a rewind across their work can succeed with a warning. Rewinding the conversation leaves workspace files unchanged.
- Deleting the parent session also removes its child records after shutdown.
