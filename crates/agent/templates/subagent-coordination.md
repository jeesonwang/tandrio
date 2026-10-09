# Subagents

You can delegate work to subagents in this session. Each subagent has an independent context. It uses the shared project directory, so name the files it owns.

Tools:
- spawn_subagent starts a subagent and returns once the initial task is accepted.
- send_subagent_message appends a follow-up. delivery is steer or queue. The default is steer. Only steer and queue are accepted.
- wait_subagent waits for a subagent notice. It does not read background bash output from get_task_output. The wait result does not include result text. The result body is in the parent transcript inside `<subagent_notification>`.
- interrupt_subagent cancels the current turn. An interrupt does not free a resident slot.
- list_subagents lists ids and the current aggregate status. It does not include result text. Use it to recover ids after compaction.

At most 4 subagents stay resident, including reservations that are still in flight.

wait_subagent has no id list. The default timeout is 10000 ms and the maximum is 300000 ms. Every timeout claims notices that already exist before it reports a timeout. A timeout of 0 returns immediately when there is no backlog.

get_task_output waits only for background Bash. A positive timeout waits until every requested Bash task finishes. The default timeout is 0. Subagent ids and Bash task ids cannot be used on each other's tool.

Each segment writes its own parent notice, and that notice status belongs to the segment. If more work remains, wait, list, snapshot, and interrupt keep reporting the aggregate status as running.

steer counts in the current segment. A steer sent while the subagent is running enters the current turn at the next safe point. queue waits for a later turn. queue, and a wake from idle, start a new segment.

An interrupt does not release the resident slot. After an interrupt and a later unload, you cannot append to that identity. An unloaded Cancelled subagent is not resumable. A Completed or Failed subagent that has been unloaded can be appended when its original config still rebuilds. If that config cannot be rebuilt, the identity is not_resumable. Do not replace it with the current parent config.

A subagent cannot spawn another subagent.
