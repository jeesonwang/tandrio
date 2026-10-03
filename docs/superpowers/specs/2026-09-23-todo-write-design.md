# `todo_write`

日期：2026-09-23  
状态：清单卡片已落地。2026-10-04 的收起摘要和工具反馈已认可，代码尚未改。  
实施计划：[2026-09-23-todo-write.md](../plans/2026-09-23-todo-write.md)（原卡片）。2026-10-04 修订的实施计划尚未另写文件。  
范围：内置工具 `todo_write`，以及交互 TUI 里输入框上方的当前清单。  
参考：Grok `xai-grok-tools` 的 `todo_write`（`merge`、按 id 合并、四种状态、重复 id 拒绝、只改状态时的自动合并）。Codex `update_plan` 只作对照，不采用它的工具名、`explanation`、无 id 的整表 `plan`，也不限制同时只有一个 `in_progress`。界面位置对齐本仓库队列列表：有内容就画在 composer 上方，调用成功后原地替换。收起后的一行和成功结果里的变更说明参考 Crush 的任务胶囊和 `todos` 工具反馈，不采用它的 `active_form`、40 列上限、进行中转圈，也不在全部完成时把摘要藏起来。  
姊妹 spec：`2026-09-20-queue-inline-list-design.md`（队列带仍在 todo 带下面）、`2026-08-23-session-tui-design.md`（会话壳）、`2026-09-03-terminal-output-rendering-design.md`（工具卡片；本文不给 `todo_write` 加卡）、`2026-09-08-tui-activity-group-design.md`（不产生条目，因此不拆组）、`2026-09-08-mcp-skills-design.md`（无 Skill 时内置工具由 8 个变为 9 个）。  
修订：新主题加一个 `Palette` 常量，并在 `palette()` 里加一支。清单颜色由 `Palette::todo()` 从基础色派生。绘制仍调用 `todo_palette(theme)`。见 `2026-09-26-tui-theme-palette.md`。2026-10-04：Ctrl+T 收起后保留一行进度；成功的 `prompt_text` 在清单前写明这次改了什么。

## 1. 目标与非目标

### 目标

- 模型用 `todo_write` 维护一份会话内清单。用户在输入框上方看到当前这一份，成功调用后原地更新。
- Ctrl+T 收起卡片后，非空清单仍留下一行进度摘要。
- 成功结果在清单正文之前写明这次创建、清空或状态变化。短摘要仍是单词 `todos`。
- 语义与 Grok 的合并、替换、缺省和重复 id 规则一致，使已经会调用 `todo_write` 的模型不用改参数。
- 工具不读不写工作区，默认不弹权限卡。
- 滚动区不留 `todo_write` 工具卡。交给模型的结果文本仍写入会话，压缩和恢复时与其他工具结果同一路径。

### 非目标

- 搜索、过滤、隐藏已完成项、聚焦、键盘改条目。
- 在滚动区追加 Codex 式 “Updated Plan” 历史块，或用一条工具卡展示本次变更。
- 收起行上的转圈、Crush 的 `active_form`，以及把任务名限制在 40 列。
- 同时只允许一个 `in_progress`。
- `explanation`、优先级、`meta`。
- 几轮未调用就提醒模型，或压缩时单独注入未完成项。
- 把清单写进文件。`/rewind` 不把清单退回较早的快照。`/resume` 不从历史工具结果重建输入框上方的清单。
- 改队列列表的绘制、抢键和 footer。

## 2. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 工具名 | `todo_write` | 与 Grok 同名，模型已经按这个名字调用 |
| 参数 | `merge` 缺省 `true`，`todos` 为 `{ id, content?, status? }` | 与 Grok 的入参一致 |
| 状态 | `pending` / `in_progress` / `completed` / `cancelled` | 比 Codex 多一个取消态；允许多个 `in_progress` |
| 存放 | 当前 `ToolBridge` 里的一份有序列表 | 与 bash 任务表一样随 bridge 走，不新加依赖 |
| 界面 | 状态行和队列列表之间的卡片 | 有条目才占行；成功后整表替换，不往滚动区堆卡 |
| 显示开关 | Ctrl+T 在展开卡片和一行摘要之间切换 | 仍是同一份清单。非空时收起占 1 行；空清单不占行 |
| 权限 | 列入 `AUTO_ALLOW_TOOLS` | 无文件副作用 |
| 回放 | 结果文本进会话；清单面板只认本进程的 `TodosUpdated` | 恢复后模型仍看得见上次的 `prompt_text`，面板等下一次成功调用 |

## 3. 工具契约

注册到 `AgentDefinition::builtin()` 的工具表末尾，顺序在 `kill_task` 之后。`ToolBridge::mvp()` 因此比现在多一个定义。有模型可调用 Skill 时，`load_skill` 仍按原规则另加，不改变它的条件。

说明文本：

```text
Create and manage a structured task list. The user sees this list live — it is your primary way to show progress.

Use for any task with 3+ steps. Skip for trivial single-step work.
```

参数说明：

| 字段 | 类型 | 说明 |
| --- | --- | --- |
| `merge` | bool，缺省 `true` | Optional. When true (default), merges the provided todos into the existing list by id — send only the items you are changing, and to flip status without changing content send just id + status. When false, the provided todos replace the existing list. |
| `todos` | 数组，必填 | Array of todo items to write to the workspace |
| `todos[].id` | string，必填 | Unique identifier for the todo item |
| `todos[].content` | string，可缺省 | The description/content of the todo item |
| `todos[].status` | 枚举，可缺省 | The status of the todo item: pending, in_progress, completed, or cancelled |

这句 “write to the workspace” 只是给模型的字段说明，工具不创建文件。未知字段忽略。`merge`、`todos` 或 `id` 缺失或类型不对，以及 `status` 不是这四个值时，走现有非法参数结果：交给模型的 `prompt_text` 和结果上的短摘要都是 `invalid arguments`，清单不变，不发 `TodosUpdated`。`content: null` 和 `status: null` 视为缺省。`merge: null` 是非法参数。

空字符串 `id` 允许，并按普通 id 参与去重。只含空白的 `content` 算有内容。`content` 缺省或 `""` 才算没有内容。

### 3.1 应用规则

同一次请求里的 `id` 先查重。有重复则失败，清单不变，不发 `TodosUpdated`。`prompt_text` 为：

```text
Duplicate todo ID in request: "{id}". Each todo item must have a unique ID.
```

`{id}` 是第一次重复出现的那个 id。结果上的短摘要用同一句。

通过查重后：

- 有效合并为真时按 id 合并。已有项留在原位置：有内容则替换内容，没有则保留；带了 `status` 则替换状态，没带则保留。新 id 追加到末尾。新项没有内容时用 `id` 当内容，没带状态时是 `pending`。
- 有效合并为假时清空，再按请求顺序放入。没有内容的项用 `id` 当内容，没带状态的项是 `pending`。

有效合并为真的条件：请求里的 `merge` 为真，或者清单非空、`todos` 非空、且每一项都没有内容并且 id 都已存在。后一种情况即使请求写了 `merge: false` 也合并，避免只改状态时把整表换成一组没有正文的项。只要有一项带了内容，或有一个新 id，写明的 `merge: false` 就仍是整表替换。

`merge: true` 且 `todos` 为空：清单不变。`merge: false` 且 `todos` 为空：清单清空。

成功时交给模型的 `prompt_text` 由变更说明和清单正文组成。清单正文的规则不变：结果清单为空时，正文是 `No tasks currently tracked.`，后面不加换行。否则每个条目一行，行末有换行：`- [pending] {id}: {content}`。方括号里的词是 `pending`、`in_progress`、`completed`、`cancelled`。内容原样写入，不转义。

变更说明在调用前克隆旧列表，按 id 和调用后的列表比较。任务名里的换行和制表符先改成空格，再放进直双引号，不额外转义。`{done}` 只数 `completed`，`{total}` 是结果清单的条数。`{n}` 也是结果条数。匹配按下面的顺序，命中一条就停：

| 顺序 | 条件 | 第一行 |
| --- | --- | --- |
| 1 | 调用前非空，调用后为空 | `Cleared all tasks.` |
| 2 | 调用前为空，调用后非空，且结果里有 `in_progress` | `Created {n} tasks, starting "{内容}".` |
| 3 | 调用前为空，调用后非空，没有 `in_progress` | `Created {n} tasks.` |
| 4 | 调用前就是空的，调用后仍为空 | 没有变更说明，整段就是 `No tasks currently tracked.` |
| 5 | id、顺序、正文、状态都没变 | `Todo list unchanged.` |
| 6 | 既有新完成，也有新开始 | `{done}/{total} · completed {k}, starting "{内容}".` |
| 7 | 有新完成，且每一项都是 `completed` | `{done}/{total} · completed all.` |
| 8 | 有新完成 | `{done}/{total} · completed {k}.` |
| 9 | 有新开始 | `{done}/{total} · starting "{内容}".` |
| 10 | 有新取消 | `{done}/{total} · cancelled {k}.` |
| 11 | 其余成功改动 | `{done}/{total} · updated.` |

新完成：该 id 调用前已存在，调用前不是 `completed`，调用后是 `completed`。新开始：调用后是 `in_progress`，并且调用前不存在或不是 `in_progress`。新取消：该 id 调用前已存在，调用前不是 `cancelled`，调用后是 `cancelled`。`{k}` 是这一类的个数。第 2、6、9 行引号里的内容，是结果列表里第一个符合该句条件的 `in_progress` 项。因此摘要行上的第一项进行中任务，和句子里刚开始的那一项，可以不是同一条。

结果清单非空时，第一行后面换行，再写一行四个数字都保留的计数，然后空一行，再写清单正文：

```text
Created 2 tasks, starting "paint".
Status: 1 pending, 1 in progress, 0 completed, 0 cancelled.

- [pending] a: read
- [in_progress] b: paint
```

清空没有 Status 行，第二行就是空清单正文：

```text
Cleared all tasks.
No tasks currently tracked.
```

状态行用的短摘要是单词 `todos`，开始事件和成功结果都用它。工具运行期间状态行因此是 `Running todos…`，`-p` 的开始行是 `todo_write: todos`。参数还在写入时，状态文案是 `Updating todos…`。短摘要不是 `prompt_text`。`-p` 在成功时打印的是带变更说明的整段 `prompt_text`。

`tool_label("todo_write")` 为 `Todos`。这只用于万一有标题要画的路径；正常路径不画卡片。

## 4. 会话状态与事件

清单存在创建这次 `ToolBridge` 的那份状态里，进程内按调用顺序更新。查找按 id，顺序按插入。不引入 `indexmap`。

每次成功调用发出：

```text
SessionEvent::TodosUpdated { items, prompt_text }
```

`items` 是更新后的完整列表，元素含 `id`、`content`、`status`。`prompt_text` 与交给模型的那段相同，含变更说明和清单正文。失败不发这个事件。

同一次成功里，`TodosUpdated` 和这次调用的 `ToolFinished` 都在下一段助手文本之前送达。面板用 `items`，不解析 `prompt_text`。

`/new`、`/clear`、`/resume` 换上新的 bridge，并走 `apply_replaced_session_to_view`。这一步清空界面上的清单。旧会话里的 `prompt_text` 仍在那份会话的工具结果中。`/rewind` 和压缩留在同一个 bridge、同一个界面：`replace_items` 只重建滚动区，不碰清单，也不从历史工具结果把清单填回来。权限拒绝，或调用在写入清单之前被取消，清单不变，不发 `TodosUpdated`。

并行的两次 `todo_write` 串行更新同一份清单。面板显示后到达的那次快照。

## 5. TUI

垂直顺序：

```text
transcript
turn status
todo list
queue list
composer
footer
```

队列列表的标题、条目、hint 和抢键不变。todo 带是一张圆角卡片，不能聚焦，不进入 `modal_overlay_open`，不改变 footer。空输入 `↑` 仍聚焦队列，不进入 todo 带。点击卡片不改变焦点，也不选中滚动区里的块。

卡片颜色不写在绘制函数里，来自当前主题的 `TodoPalette`（`tui/theme.rs` 的 `todo_palette`）。`oscura` 和 `terminal` 现在共用这一套：边框 `INPUT_FOCUS`（`#5B4D82`），标题里的 `≡` 和 `{completed}/{total} done` 为 `BRANCH` 加粗，`Todos` 也是 `BRANCH` 加粗，待办 `FG`，进行中 `TODO_IN_PROGRESS`（`#A78BFA`）加粗，完成和取消 `DIM`。完成项不加删除线。取消项保留删除线，靠 `✗` 区分。新主题在 `todo_palette` 里加一支，设置里切换 `theme` 后下一帧就用新配色。已完成只数 `completed`。界面上的文字用英文。

标题嵌在上边框里，不单独占一行：`╭─ ≡ Todos 2/5 done ──╮`。宽度不够时先逐字缩短 `Todos`，再裁进度文字，左右角 `╭` `╮` 始终占满这一行。空清单不画卡片，也不画收起摘要。

Ctrl+T 在展开和收起之间切换，输入焦点、滚动区焦点、队列焦点和已经打开的叠层都吃这个键。清单非空时，收起传给布局的行数是 1，画一行没有边框的摘要：`≡ Todos {completed}/{total} done`。`≡`、`Todos` 和 `{completed}/{total} done` 都用标题的 `BRANCH` 加粗。存在 `in_progress` 时，后面接 ` · ▶ {content}`。`·` 是 `DIM`。`▶` 和正文用进行中的 `#A78BFA` 加粗。内容取列表顺序里的第一项进行中任务，不看它是不是这次刚开始的。没有进行中任务时只画计数，不把待办、完成或取消项升上来。全部完成或全部取消也留着这一行。换行和制表符先改成空格。宽度不够时先用 `…` 截断任务名；计数本身放不下时，再从行尾截断整行。这一行不加转圈。

收起不改 `todo_scroll`，也不跑展开卡片里“跟着进行中项滚动”的逻辑。鼠标滚轮落在这一行上时不滚动清单。点击这一行不改变焦点，也不选中滚动区。再按一次按收起前的偏移把卡片画回来。收起期间新的 `TodosUpdated` 更新条目和这一行，不把卡片展开。这一行始终显示更新后的计数，以及更新后列表里的第一项进行中任务；没有进行中任务时不显示任务名。这个开关不随 `/new`、`/clear`、`/resume` 重置。帮助里的说明是英文 `collapse or expand the todo list`。按键不往输入框插入字符，也不发出 `InputEvent`。

终端把已经展开的卡片压到 3 行以下时，仍走原来的矮卡片绘制，不改用收起摘要。矮终端在压缩队列列表之前，先把 todo 带逐行降到 0，收起的那一行也一样可以被降掉。权限卡和斜杠菜单的窄布局继续把 todo 带清零。

`items` 为空时高度为 0，什么都不画。展开且非空时，每个条目前缀两个空格、图标、再一个空格，然后是一行正文。换行和制表符先改成空格，再按显示列截断；截断后的正文以 `…` 结尾。宽度不够放下前缀时，从前缀末尾裁掉，不换行。

| 状态 | 图标 | 样式 |
| --- | --- | --- |
| `pending` | □ | 图标和正文都是 `FG` |
| `in_progress` | ▶ | 图标和正文都是 `#A78BFA` 加粗 |
| `completed` | ✔ | 图标和正文都是 `DIM`，不加删除线 |
| `cancelled` | ✗ | 图标和正文都是 `DIM` 加删除线 |

`pending` 用正文色 `FG`，还没做的条目保持可读。`in_progress` 用 `#A78BFA` 加粗。和标题的 `BRANCH` `#C4B5FD` 同一段紫，饱和度更高，不再用蓝色。完成项用 `DIM` 和 `✔`，正文保持可读。取消项用 `DIM` 加删除线。

全部完成或取消的条目仍留在列表里，直到一次成功调用把它们替换或合并掉。

卡片同时最多画出 5 条。超过 5 条时，鼠标滚轮在展开的卡片上按一条滚动，不改滚动区的滚动位置。卡片高度是可见条目行数再加 2：带标题的上边框和下边框。分配到的高度小于期望行数时，只画期望行的前若干行。

## 6. 滚动区、回放、无界面

`ToolCallPrepared`、`ToolStarted`、`ToolFinished`、`ToolOutputDelta` 在工具名是 `todo_write` 时不插入、不更新滚动区条目。`Prepared` 和 `Started` 仍结束正在闪的助手正文和 Thought，避免光标在这次调用期间继续跳。

因此 `todo_write` 不加入活动组，也不充当拆组边界。它两侧的 Read / List / Search 仍按中间没有别的工具条目来成组。

回放会话时，名为 `todo_write` 的工具结果不生成卡片，也不填充 todo 带。结果正文仍留在会话里给模型。展示快照即使写进了工具结果的 `display`，回放也忽略它。

`-p` 不画清单。成功时除现有的 `todo_write: todos` 和 `todo_write ok` 两行外，把 `prompt_text` 写到 stderr；末尾没有换行时补一个换行。失败时除现有的 `todo_write failed` 外，把错误 `prompt_text` 写到 stderr，末尾同样保证有换行。

## 7. 验收

工具：

- 替换按请求顺序建立清单，再次替换清掉上一份。
- 合并只改状态时保留原文和位置；新 id 追加；新项缺内容时用 id，缺状态时为 `pending`。
- 已有项的 `content: ""` 保留原文。
- 缺省 `merge` 为合并。清单非空且每项都是已有 id、没有内容时，写明 `merge: false` 也合并。有内容或有新 id 时，`merge: false` 整表替换。
- 请求内重复 id 失败且清单不变。空 `todos` 在合并时不变，在替换时清空。
- 非法 `status`、缺 `todos`、`merge` 不是布尔，都不改清单。
- 调用前已空、调用后仍空时，`prompt_text` 只有 `No tasks currently tracked.`，没有末尾换行。清空非空清单时，第一行是 `Cleared all tasks.`，第二行是这句正文，中间一个换行，没有 Status 行。
- 结果非空时，变更说明按第 3.1 节的顺序命中一行，接着是四个数字都保留的 `Status:` 行、一个空行，然后每条清单行以换行结束。状态词在方括号里，正文不转义。
- 新完成、新开始、新取消的判定与第 3.1 节一致。只追加一条已完成的新 id 时，第一行是 `{done}/{total} · updated.`，不把它算成新完成。
- 短摘要始终是 `todos`，非法参数和重复 id 除外。

会话：

- 同一个 bridge 上的连续成功调用看见上一份清单。
- 成功发出 `TodosUpdated`，`items` 顺序与 `prompt_text` 里清单正文的行顺序一致。失败不发。

界面：

- 四种状态的图标、颜色、加粗和删除线符合第 5 节。
- 空快照不占行。展开时超过 5 条只画 5 行窗口，滚轮按一条滚动，不另画 `… N more`。
- 矮终端先把 todo 带降到 0，再压缩队列列表。
- `todo_write` 的开始和结束不增加滚动区条目，并收起直播助手光标。
- 回放含 `todo_write` 结果的会话时没有卡片，todo 带仍空。
- 点击 todo 带不选中滚动区。
- Ctrl+T 收起非空清单后高度为 1，能看到 `≡ Todos {completed}/{total} done`。有进行中任务时，同一行还有 `· ▶` 和列表中第一项进行中正文。没有进行中任务时不出现任务名。输入框和焦点不变，滚动偏移不变。再按一次恢复展开前的窗口。
- 收起期间后到的快照不展开卡片。摘要行改成更新后的计数；有进行中任务时显示其中第一项的正文，没有则不显示任务名。
- 全部完成时收起行仍是 `≡ Todos {n}/{n} done`。空快照不占行。
- 帮助里的 Ctrl+T 说明是 `collapse or expand the todo list`。
