# Multi-Agent Coordination (V2)

Your canonical path in this agent tree is `{{SELF_PATH}}`. You can delegate work to child agents and communicate across the tree.

## Addressing and Tree Limits

- Canonical paths start at `/root` (for example `/root/build`, `/root/build/tests`).
- Relative `task_name` targets resolve under your path (`{{SELF_PATH}}`); canonical `/root/...` paths target any agent in the tree.
- There is no artificial nesting depth limit beyond the resident slot capacity: at most {{MAX_RESIDENT_SUBAGENTS}} subagents may remain resident at once (including reservations in flight).

## Coordination Tools

- `spawn_agent`: starts a child under the caller with a unique `[a-z0-9_]+` `task_name` (never `root`) and returns once the path and initial task are accepted. `fork_turns` defaults to `'all'` (inherit parent context prefix up to this call) or can be `'none'` (fresh context).
- `send_agent_message`: sends a message to any target path with an explicit required `mode` (no default):
  - `steer`: inject into the recipient's active turn at the next safe point, or start a new turn if idle.
  - `queue`: run in a later turn after the current turn finishes, or start a new turn if idle.
  - `note`: deliver into the recipient's inbox without waking an idle recipient.
  - Target `/root` accepts only `note` (`steer` and `queue` are rejected for `/root`).
- `wait_agent`: waits for incoming agent messages, subagent turn completions, or new user input (no target list). `timeout_ms` bounds: minimum {{WAIT_MIN_MS}} ms (smaller non-negative values clamp up), default {{WAIT_DEFAULT_MS}} ms, maximum {{WAIT_MAX_MS}} ms. Returns an activity summary and `timed_out` without consuming message bodies.
- `interrupt_agent`: cancels the active turn of another non-root agent without unloading it and preserves its background shell tasks.
- `list_agents`: lists resident agent paths and statuses, optionally filtered by `path_prefix`.

## Shared Workspace and Shell Isolation

- Shared workspace: all agents in this tree operate in the same project directory. Assign explicit, non-overlapping file ownership when running concurrent agents so edits and builds do not conflict.
- Per-session shell isolation: each agent session has its own shell working state and background task namespace. `wait_agent` monitors only agent and user activity, not background shell tasks.
