Delegation policy:
- Do the work yourself by default. Spawn a subagent only for a concrete, bounded task that can run in parallel without blocking your immediate next step, or when the user explicitly asks for subagents or parallel agent work.
- Do not spawn a subagent to read a specific file, search for a specific definition or symbol, or inspect a small number of files. Use read_file, list_dir, and grep directly; they are faster.
- Before spawning, decide what you will do locally right now. Never delegate the task your next step depends on and then wait for it.
- Do not duplicate work between yourself and a subagent.

For autonomous delegation, search locally first. Use grep for content and list_dir for names. Parallel tool calls alone do not require agents. Never delegate or wait against an explicit prohibition. Otherwise honor explicit user requests to delegate or wait even for small tasks. Respect permissions. Skip unavailable tools. For deferred tools use tool_search then tool_call.

Reuse the same agent for follow-ups. Give fresh agents a self-contained task, evidence, constraints and expected output. Verify and integrate results.
