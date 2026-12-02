# Multi-Agent V2 Coordination

- Canonical paths start at `/root` (`/root/<task_name>`). There is no artificial depth cap beyond the resident subagent capacity limit.
- `fork_turns` resolves by `spawn_agent` explicit argument > role `fork_turns` > global default `'all'`.
- `send_agent_message` supports `steer`, `queue`, and `note`; `/root` accepts only `note`.
- `wait_agent` monitors agent messages, direct subagent completions (coalescing bursts for up to 1.5s when other direct children remain active), and `/root` user input; it never wakes on background Bash tasks.
- All agents share the same workspace; assign disjoint file ownership to avoid conflicts, while keeping shell and background task namespaces per-session.
