# Subagents

A subagent has its own conversation. It shares the project directory and inherits the configuration and permissions in effect when it was created. It does not receive a copy of the parent's history. Depth is 1: a child cannot start another child. At most 4 runtimes stay resident, including a create that is still being admitted. Each segment allows 100 model sampling loops. A steer sent to a running child counts toward the current segment. A queued follow-up, or a turn started after the child is idle, gets its own 100.

The parent can call five subagent tools:

- `spawn_subagent` accepts an initial task and returns the child id. It does not wait for the work to finish.
- `send_subagent_message` sends a follow-up. `delivery` is `steer` or `queue` and defaults to `steer`. Steer enters the current turn at the next safe point and does not cancel it. Queue waits for a later turn.
- `wait_subagent` takes only a timeout. It returns ids and the current aggregate status, not the result text.
- `interrupt_subagent` cancels the current turn. It does not publish `Interrupted` and does not free the resident slot.
- `list_subagents` lists this session's children and their current status, without result text.

`wait_subagent` is not `get_task_output`. `get_task_output` waits only for background Bash. A positive timeout waits until every requested Bash task finishes. The default Bash timeout is 0. Subagent ids and Bash task ids are not interchangeable.

`wait_subagent` claims a backlog before it waits. A timeout of 0 returns immediately when nothing is waiting. The default timeout is 10000 milliseconds and the maximum is 300000. Each finished segment writes one notice into the parent transcript, even if more work is queued. That notice is the segment result. Wait, list, snapshot, and interrupt report the current aggregate status, which stays running while work remains. A parent notice does not wake the parent model.

An idle completed or failed runtime can be unloaded. A later send loads it again only when the original config rebuilds. If that rebuild fails, the error is `not_resumable`. After an interrupt, unloading a cancelled agent makes it not resumable.

Parent rewind refuses when the target range contains `CheckpointTaint::Subagent`, and the children keep running. A clean rewind restores only the conversation and usage, not workspace files. An internal stop does not clear older checkpoint marks and does not undo files. Deleting a parent removes that parent's child records.
