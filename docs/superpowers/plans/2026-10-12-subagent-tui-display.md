# 子代理 TUI 显示实施计划

> **供后续实施者阅读：**用户确认本计划后，使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans` 按任务执行。用 `- [ ]` 跟踪进度。本文件的生成只代表交付计划，不代表授权实施、提交或推送。

**Goal（目标）：**父 scrollback 里每个子代理只留一行，就地显示任务第一句和状态。回车在当前窗口打开该子代理自己的记录，`Esc` 回到父会话。`/agents` 改成只读的一人一行，回车打开同一幅记录。

**Architecture（架构）：**工具合同和父转录里的 `SubagentNotice` 不变。管理器在现有快照上增加任务第一句、最近动作和段开始时间，并把子会话里用于显示的事件包进新的父事件，不把它们当成父会话的文本、回合或用量。TUI 用这些事件画一行，并把子记录放在单独的滚动区里。headless 忽略新事件，stderr 和 stdout 保持现状。

**Tech Stack（技术栈）：**Rust、Tokio、Serde、现有 JSONL 与 ratatui。不新增依赖。

**Spec（设计依据）：**`docs/superpowers/specs/2026-10-12-subagent-tui-display-design.md`。

**日期：**2026-10-12。**实现位置：**`/Users/wjs/work/ossp/nanobuild/.worktrees/subagents` 的 `feat/subagents`。不推送，不合并到本地 `main`。

## 全局约束

- 五个模型工具的参数、返回值和错误类别不变。父通知仍在接受终态后写入父转录，压缩和 wait 仍读这些通知。本计划只改人看到的画面。
- 界面文案使用英文：`Subagent`、`running`、`completed`、`failed`、`cancelled`、`interrupted`、`waiting`、`wait finished`、`wait timed out`、`wait interrupted`、`resident`、`not resumable`、`No subagents`、`No transcript`、`steer`、`queue`。
- 不实现会话切换、`Alt+Left` / `Alt+Right`、从子记录发送或关闭，也不改 headless。
- `Ctrl+C` 仍作用于父会话，不取消子代理当前回合。
- rustc 1.98。不写 let-chain，不用 `is_multiple_of`。
- 验证每次只运行一个包和一条测试过滤，带 `--offline` 与 `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target`。不使用 `cargo test --workspace`、`cargo test --bin nanobuild` 或 `cargo clippy --workspace`。告警检查使用 `cargo rustc -p <crate> --lib --offline -- -D warnings`。
- 本文中的测试命令是后续验证要求，不能据此宣称已经测试通过。
- 现有 `docs/superpowers/plans/2026-10-08-subagent.md` 的任务复选框不要改。

## 1. 快照上的显示事实

**文件：**`crates/tools/src/subagents.rs`，`crates/shell/src/subagents/manager.rs`、`store.rs`，`crates/shell/src/subagents/manager_tests.rs`，`crates/tools/tests/subagents.rs`。

**产出：**`SubagentSnapshot` 增加四个带默认值的字段，旧元数据仍能读出。短标签留在 TUI，不放进 shell。

- `task_line: Option<String>`：该段消息的第一行，去掉首尾空白。空消息是 `None`。写入磁盘。
- `activity_name: Option<String>` 和 `activity_summary: Option<String>`：当前段最近一次 `ToolStarted` 的工具名和该事件已有的 `summary`，例如 `read_file` 与 `src/auth.rs`。TUI 再用现有 `tool_label` 拼成 `Read src/auth.rs`。新段开始时两个都清空。只存在于内存快照，不写入磁盘。
- `segment_started_at: Option<String>`：该段被接受时的 UTC 时间，格式与现有记录时间相同。写入磁盘。终态行用它和现在的时刻算耗时。没有这个字段时不画 `in …`。
- `follow_up: Option<SubagentDelivery>`：最近一次追加是 `steer` 还是 `queue`。该段进入终态后清空。只存在于内存快照。合并进当前段的 steer 也写上，但不改 `task_line`。

`record_accept` 今天只接收 `submission_id`。任务正文在 `accept_initial` 和 `submit_resident`。新段接受时，由这两处把消息第一行和开始时间交给记录更新。`submit_resident` 若发现返回的 `submission_id` 与当前段相同，只写 `follow_up`，不改 `task_line` 和 `segment_started_at`。

`supervise_child` 看到子会话的 `ToolStarted` 时，把 `name` 和 `summary` 写入上面两个动作字段，再发 `SubagentUpdated`。不在 shell 里调用 `tool_label`。`TextDelta`、`ReasoningDelta` 和 `Usage` 仍不进入父快照正文。`PromptStarted` 清空两个动作字段。

- [x] 在 `manager_tests` 增加 `segment_display_tracks_the_accepted_task`。接受一段任务后，快照的 `task_line` 是第一行，`segment_started_at` 有值，两个动作字段为空。随后一条子会话 `ToolStarted { name: "read_file", summary: "src/auth.rs" }` 使 `activity_name` 为 `read_file`、`activity_summary` 为 `src/auth.rs`。下一段新 `submission_id` 替换任务句并清空动作。同一段的 steer 保留任务句和开始时间，并让 `follow_up` 成为 `Steer`。
- [x] 运行 `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --lib --offline -- segment_display_tracks_the_accepted_task`，确认失败。
- [x] 实现字段、serde 默认值和上述更新。磁盘上的旧记录缺少这些字段时读成 `None`。
- [x] 再运行同一条命令。然后运行 `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo rustc -p tools --lib --offline -- -D warnings` 和 `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo rustc -p shell --lib --offline -- -D warnings`。

## 2. 子记录镜像

**文件：**`crates/shell/src/session/events.rs`，`crates/shell/src/subagents/manager.rs`、`control_slot.rs`，`crates/shell/src/session/handle.rs`，`crates/tools/src/subagents.rs`，`crates/tools/tests/subagents.rs`，`crates/nanobuild/src/headless.rs`，`crates/nanobuild/src/tui/turn_status.rs`，`activity.rs`，`transcript.rs`，`scrollback.rs`，`crates/shell/src/subagents/manager_tests.rs`。其余穷尽匹配 `SessionEvent` 的位置由编译一起找出来。

**产出：**父事件增加 `SessionEvent::SubagentTranscript { agent_id, event: Box<SessionEvent> }`。内部事件不能直接嵌套，必须放进 `Box`。`event` 只携带子会话里已经存在的显示事件：`PromptStarted`、`TextDelta`、`ReasoningDelta`、`ToolCallPrepared`、`ToolStarted`、`ToolFinished`、`TurnEnded`。父会话的 `apply_event` 必须单独匹配这层包装，不能让里面的文本或工具落到父转录。

每一个穷尽的 `SessionEvent` 匹配都要加上这个变体。`turn_status`、活动分组、父 scrollback 和 headless 都忽略它。只有第 5 节的子记录画面消费它。带 `_` 的匹配如果不会误把包装事件当成父文本，可以保持忽略。

`supervise_child` 在处理原有状态和通知之外，把这些事件装箱后发给父事件通道。新段的 `PromptStarted` 对镜像来说就是清空当前段显示的信号。`Usage` 不转发。

TUI 为每个驻留子代理保留这份镜像。子代理卸掉且子记录画面没有打开时，丢掉对应缓冲；之后打开走文件回放。画面开着时卸掉，保留已经收到的事件，不再追加，也不再读文件。

卸掉或尚未驻留时，TUI 需要只读回放。在 `SubagentControl` 上增加 `read_transcript(&self, id: &str) -> Result<Vec<ConversationItem>, SubagentError>`。`control_slot` 和所有测试替身一起实现。读取从该子代理记录里的 `session_path` 打开 JSONL。打开前用 `symlink_metadata` 检查，范围从 `subagents` 目录开始：该目录本身、下面的存储目录，以及会话路径的每一级，包括文件本身。任何一级是符号链接就返回错误，不跟随。`subagents` 以上的祖先，包括 macOS 的 `/var` 和 `/tmp`，不因此拒绝。文件不存在、还没写出或内容损坏也返回错误。调用方把这些错误显示成 `No transcript`。

headless 的 `write_headless_event` 对 `SubagentTranscript` 走现有的忽略分支，不新增 stderr 行。

- [x] 在 `manager_tests` 增加 `child_transcript_is_mirrored_without_parent_text`。子会话发出文本和 `ToolStarted` 后，父测试订阅能收到对应的 `SubagentTranscript`，父 `items()` 里没有这段子文本。符号链接路径的 `read_transcript` 返回错误，链接对面的文件仍在。
- [x] 运行 `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --lib --offline -- child_transcript_is_mirrored_without_parent_text`，确认失败。
- [x] 实现镜像、只读回放和 headless 忽略。
- [x] 再运行同一条命令。然后运行 `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --test subagents_cli --offline -- subagent_headless`，确认 stderr 没有新的镜像文本。

## 3. 父 scrollback 的一行

**文件：**`crates/nanobuild/src/tui/transcript.rs`，`render.rs`，`scrollback.rs`，`crates/nanobuild/src/tui/app/tests/subagents.rs`。

**产出：**新的转录项 `SubagentRow` 和 `SubagentWait`。五个管理工具不再生成 `TranscriptEntry::Tool`。

实时路径：

- 五个管理工具在 `ToolCallPrepared` 时都先占住调用位置，后面的父输出不能插到这个位置前面。`list_subagents` 的占位不显示，成功后直接去掉。
- `wait_subagent` 的占位立即显示 `waiting`。`ToolFinished` 按结果 JSON 把同一行改成 `wait finished`、`wait timed out` 或 `wait interrupted`。
- `spawn_subagent` 成功时，占位变成 `SubagentRow`，不另起一行。身份来自结果 JSON 的 `agent_id`，任务第一句来自调用参数。快照状态是 `Pending` 或 `Running` 时都画 `running`。随后的 `SubagentUpdated` 只更新这一行的状态、动作、耗时和 `follow_up`，不移动它。
- `send_subagent_message` 成功时去掉占位，并更新已有行。新段替换任务句并回到 `running`。同一段的 steer 只加上 `· steer` 或 `· queue`，不改引号。
- `interrupt_subagent` 成功时去掉占位，不另起一行。目标行等 `SubagentUpdated` 变成 `cancelled`。
- 这五个工具失败时，占位换成一行现有失败样式。正文取错误 JSON 的 `message`。`not_resumable` 显示 `not resumable`。不显示原始 JSON。

绘制使用现有 `◆`、工具标题选中样式和 `format_thought`。`running` 走现有 running 菱形动效。`completed` 用成功色，`failed` 与 `cancelled` 用错误色，`interrupted` 用结束态淡色。有 `segment_started_at` 且状态已终态时画 `in {duration}`。动作字段齐全时，用 `tool_label(activity_name)` 和 `activity_summary` 画 `· Read src/auth.rs` 这种片段。`follow_up` 画在动作之后；终态清空后不再出现。

`replace_items_with_subagents` 按同样规则投影历史。`spawn_subagent` 工具调用决定行的位置。同一 `agent_id` 只留一行。任务引号优先用快照的 `task_line`，否则用历史里仍在的 spawn 或 send 参数第一行，不用 `SubagentNotice` 的正文。历史里的 `SubagentNotice` 不再生成 `TranscriptEntry::SubagentNotice`。spawn 调用已被压缩、只剩通知时，把这一行放在该 `agent_id` 最新一条通知的位置。

选中规则与工具卡标题相同。scrollback 拥有焦点时，回车和已选中行上的松开鼠标打开第 5 节的子记录。`←` 和 `→` 不打开，也不折叠。`SubagentWait` 的回车是空操作。输入框拥有焦点时，回车仍提交给父会话。

更新 `subagent_view_isolated_from_parent`：父缓冲区含 `Subagent` 和 `running`，不含子正文，也不再要求独立通知卡。通知项仍能从 `items()` 读到。

- [x] 在 `crates/nanobuild/src/tui/app/tests/subagents.rs` 增加 `subagent_row_replaces_the_tool_card`、`subagent_row_updates_in_place`、`subagent_row_wait_does_not_open` 和 `subagent_row_list_adds_no_row`。四个名字都含 `subagent_row`。断言覆盖规格第 6 节里关于父 scrollback 的条目，包括占位不落到末尾、`Pending` 画成 `running`，以及动作和 `· steer` 的顺序。
- [x] 运行 `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- subagent_row`，确认失败。
- [x] 实现转录项、调用位置占位、隐藏五个工具卡、历史投影和绘制。
- [x] 再运行同一条命令，然后运行 `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- subagent_view_isolated_from_parent`。

## 4. `/agents` 一人一行

**文件：**`crates/nanobuild/src/tui/overlays/subagents.rs`，`crates/nanobuild/src/tui/app/cards.rs`，`crates/nanobuild/src/tui/app/tests/subagents.rs`。

**产出：**`render_lines` 每个快照一行。顺序仍是 `snapshots()` 的顺序。行内是状态词、任务引号，以及一个行尾。行尾只取一项，优先级是 `activity`、再加载原因的现有稳定标签、`resident`。没有这三项时行尾为空。空列表仍是 `No subagents`。

颜色与第 3 节的状态色相同。高亮仍用现有列表选中底色。`Esc` 关闭卡片。回车先关闭卡片，再按第 5 节打开该 `agent_id` 的子记录。

`subagent_view_agents_list_scrolls_to_later_id` 现在靠一字段一行堆出滚动。改成用足够多的子代理使目标行落在首屏之外，再断言滚动后可见且被选中。

- [x] 改写 `subagent_view_agents_list_scrolls_to_later_id`，并增加 `subagent_agents_list_is_one_row`。断言没有逐字段的 `session_path`，有任务引号和 `resident` 或动作。滚动测试用足够多的子代理让目标行落在首屏之外。
- [x] 运行 `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- subagent_agents_list_is_one_row`，确认失败。
- [x] 实现一行绘制。回车的打开动作在第 5 节接通；这一步先让回车发出一个可测试的打开请求。
- [x] 再运行同一条命令，然后运行 `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- subagent_view_agents_list_scrolls_to_later_id`。

## 5. 子记录画面

**文件：**`crates/nanobuild/src/tui/app.rs`，`app/frame.rs`，`app/session_view.rs`，`session_ui/event_loop.rs`，`crates/nanobuild/src/tui/app/tests/subagents.rs`。

**产出：**TUI 持有一个可选的子记录视图，记录 `agent_id` 和一份独立的 `Transcript`。它替换滚动区，不替换输入框、底部状态栏或父会话。

打开时：

- 顶上画 `{task_line} · {status}`。宽度够时右侧淡色显示 id 末尾，放不下就先省略 id。
- 父事件里的 `SubagentTranscript` 先进入该 `agent_id` 的驻留镜像。当前打开的就是这个子代理时，同步追加到独立转录。
- 子代理卸掉且画面没有打开时丢掉镜像。之后打开调用 `read_transcript`。成功则用这些会话项填充独立转录，并且不再接受后续实时事件。符号链接、缺文件或损坏都使滚动区只有 `No transcript`。
- 画面开着时子代理卸掉，保留已经画出的内容，不再追加，也不再读文件。

`Esc` 关闭视图。父 scrollback 选中第 3 节里该 `agent_id` 的行。没有这一行时只关闭视图。滚动键滚动子记录。字母键进入父输入框。输入框回车提交给父会话。`Ctrl+C` 不在这里被截获。

权限卡继续画在最上面。回答后子记录仍打开。父回合结束不清掉仍有效的子权限卡；现有测试 `subagent_view_isolated_from_parent` 里关于权限的断言保持成立。

- [x] 增加 `subagent_transcript_opens_and_returns` 与 `subagent_transcript_replays_file`。覆盖回车、`Esc`、父输入框提交、卸掉后的回放和 `No transcript`。
- [x] 运行 `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- subagent_transcript`，确认失败。
- [x] 实现视图、事件路由和 `/agents` 回车接通。
- [x] 再运行同一条命令。然后运行 `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- subagent_view`。
- [x] 运行 `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo rustc -p nanobuild --lib --offline -- -D warnings`。

## 6. 收尾

- [x] 把规格状态改成已实施，并在 `docs/superpowers/plans/2026-10-08-subagent.md` 第 7 节加一句指向本计划的显示替换说明。不勾选那份计划里任务 1–7 的复选框。
- [x] 全文检索 `TranscriptEntry::SubagentNotice` 的绘制调用，确认父 scrollback 不再使用它。类型可以留下，直到没有编译引用再删。
- [ ] 手工看一条正在跑的子代理：父行停在原处，动作随工具变化；回车能看到子工具卡；`Esc` 回到原行。再看 `/agents` 的一行和窄宽度下的省略。
