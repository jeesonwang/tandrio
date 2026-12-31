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

Children always run with automatic wake-up disabled. For ordinary [background commands](user-guide.md#background-commands), the child must receive the final status before finishing. A completed turn can still report failed tests. Read the result and check the exit code.

A history fork may show earlier task reports. The original session keeps responsibility for unread results and running processes. A child that inherits the transcript can summarize those reports without taking over the tasks. When an older fork is reopened, Tandrio uses the saved fork identities or the verified child boundary to distinguish inherited reports from new results. Replaying an inherited report cannot acknowledge the original delivery.

For most workflows, start long-lived services in the interactive root session. A host embedding Tandrio may authorize a specific running child task for retention. The direct parent must have access to the task tools, capacity for the incoming service and a workspace that will survive the child. Without that authorization, children must verify all ordinary commands before reporting.

When a child starts a service and runs integration tests, it must first observe the tests’ actual results, including failures. A hung test still requires diagnosis by the child. A successful handoff moves only the running service. The parent receives a `background_tasks.handoffs` entry with a commit ID, original task identity, previous session and new owner. The service keeps its process, log, timeout and alert history. The parent uses the bare ID for `get_task_output` and `kill_task` and verifies the final result. A receipt alone says nothing about the exit code. Interruption, refusal, an error or an unavailable receiver leaves the task with the child.

Saved `background_tasks` reports may include `detached_running` and `detached_finished` for earlier services. Check `owner_agent_path` and task IDs. Reading a report does not restart or stop a service. New Bash calls reject `detach` even when set to false.

A bare task ID belongs to the current session. A direct parent with the corresponding tools can inspect a resident child’s task with the absolute owner path and ID. For example, to check the latest output of `b-42` from `/root/worker`, call `get_task_output` with one qualified ID and no blocking wait.

```json
{"task_ids":["/root/worker:b-42"],"timeout":0}
```

Qualified IDs are read-only. A parent cannot interrupt an agent with active commands or acknowledge its results. Siblings cannot use this address. Wait for the child’s report.

After a stall alert the owner inspects the output and relevant source. If it confirms a hang, it calls `kill_task` with the local ID.

~~~json
{"task_id":"b-42"}
~~~

The host checks the original request against live progress. New output or uncertain observation prevents the stop. The owner must verify terminal status and cleanup. Users can still stop tasks from `/tasks`.

If an interrupted or failed child cannot continue, a trusted host may grant its direct parent one emergency stop for a specific task. The parent uses the bare task ID. An earlier request, new output, loss of monitoring, revocation, a new session instance or a resumed child invalidates that permission. Supervision gives no additional access to logs. The original owner retains the verification duty.

## Delegation and capacity

A child can delegate when its [role](configuration.md#custom-subagent-roles) permits delegation and it has access to `spawn_agent`. A grandchild such as `/root/review/tests` shares the same capacity limit as its parent.

The default is **6 resident subagents** across the tree. The root is excluded. Idle residents and pending slot reservations count toward the limit. Tandrio can unload an eligible idle agent to make room. Automatic eviction skips agents with active commands. If no slot is available and no agent can be unloaded, a new spawn can fail. Set `[subagents]` → `max_resident = 0` to disable spawning.

An unloaded agent can resume on a follow-up if Tandrio can rebuild its saved configuration and obtain a slot. If the saved configuration can no longer be restored, start a new child and include the context it needs.

## Interrupt, rewind and delete

### Interrupt an agent

Press **Ctrl+C** in a child conversation or call `interrupt_agent` with another agent's `target` path. The model tool refuses interruption while the target has active commands. A successful interrupt stops the child’s current turn and cancels all pending follow-ups from agents. This includes `queue` messages, undelivered `steer` messages and follow-ups claimed for a turn that has yet to start. The tool cannot target the calling agent or `/root`.

The tool result includes `previous_status` and `dropped_followups`. For example, interrupting a running turn with two queued tasks returns `{"previous_status":"running","dropped_followups":2}`. The count excludes the running turn and steers already delivered to it. Each sender gets a cancellation notice identifying the original `message_id`. Check the activity summary from `wait_agent` for that ID. The running turn reports its own result separately.

A cancelled turn leaves the agent `interrupted` unless other work starts. Clearing only pending messages, including a claimed follow-up waiting to start, preserves the last turn's status and result and adds no rewind checkpoint taint. An active turn can be interrupted regardless of who started it. An empty queue on an idle agent gives a count of zero. Interrupting an unloaded agent never loads it.

The agent retains its history, notes, results and background tasks, including pending completion notices. Its descendants keep running. Send a new `steer` to continue in the same context. Messages accepted after the interrupt takes effect remain eligible to run.

A message you submit in a running child view steers the current turn. If that turn is cancelled before the correction is injected, the view reports the rejection and keeps your draft. It never starts a new turn with that correction. A delayed Ctrl+C for an earlier turn cannot cancel a newer turn or its pending work. In the main session, Ctrl+C still restores queued input to the composer.

### Rewind and delete

- An open subtree can block a parent rewind. A refused rewind leaves running children active. Once the children finish or are interrupted, a rewind across their work can succeed with a warning. Rewinding the conversation leaves workspace files unchanged.
- Deleting the parent session also removes its child records after shutdown.
