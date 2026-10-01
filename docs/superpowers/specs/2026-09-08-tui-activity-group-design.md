# TUI 只读活动组（verb-run）展示设计

日期：2026-09-08  
状态：审核修订完成，待实现

范围：nanobuild TUI 中连续只读工具调用（Read / List / Search）的分组、折叠组头、两级展开与选择。  
参考：Grok Build `xai-grok-pager` 的 `verb_group.rs`、`VerbGroupKind`、展开组截图（组头 `⌄` + muted 成员一行）。  
扩展：`2026-09-03-terminal-output-rendering-design.md` 的工具卡片层；单文件 Read 的 3a 规则（无组 chrome、行号 gutter 为数字 + 两空格）保持不变。2026-09-22：展开的工具卡使用静态左轨，标题保持亮，折叠才变暗。2026-09-23：这条左轨是 `FRAME` `#343048`（Grok Oscura `selection_border`）。单卡和活动组里展开的 Read / List / Search 同一套：动词 `FG`，路径 `TOOL_PATH`，Search pattern `WRITING`，范围和计数 `DIM`。组头、折叠成员和 Thought 无左轨。Search 命中在行号后空两格。2026-09-23：折叠且未选中的工具标题和活动组头使用 `MUTED` `#81868F`（Grok Oscura `gray`）。展开标题里的范围、条目数、匹配数仍是 `DIM`。左轨是 `FRAME` `#343048`。Thought 标题保持 `DIM`。`write_file` 默认折叠，只显示标题；`search_replace` 与 `bash` 的内建默认仍是展开。该默认可在 `/settings` 改为折叠，见 `2026-09-23-tui-settings-design.md`。
取代：`scrollback.rs` 里「仅连续同名 `read_file` / `list_dir` 且 `ToolStatus::Ok` 才合成 `*_group`」的分组规则。  
修订：`todo_write` 不产生滚动区条目，因此既不加入活动组，也不把两侧的 Read / List / Search 拆开。见 `2026-09-23-todo-write-design.md`。

## 背景

当前 TUI 只把连续、已完成、同名的 `read_file` 或 `list_dir` 合成一条 `read_file_group` / `list_dir_group`。`grep` 不进组；Read 夹 List 会拆成两段；展开组把所有成员 body 拼在一张带左轨的卡片里。`set_selected_collapsed` 会把组内每个成员的 `collapsed` 设成同一个值，所以无法「先展开组、再打开某一个成员」。

Grok Build 把一段连续的非破坏性调用收成 verb-run：折叠一行汇总，展开后组头留着、成员各自折叠一行，再按成员打开正文。Bash / Edit 打断这段 run。本设计对齐这一可见行为，不搬它的 layout fold、truncation “N more”、Hook 汇总或 Web/MCP/Subagent 桶。

## 目标

1. 连续只读活动（`read_file`、`list_dir`、`grep`）合成**混合种类**的一组，折叠标签按种类分桶：`Listed 1 dir, Searched 7 patterns, Read 14 files`。
2. **两级展开**：新建且未被用户操作的成员默认折叠；展开组后按各成员已有的 `collapsed` 显示标题或正文，不重置用户操作。
3. 折叠组头用 `›`（U+203A），展开组头用 `⌄`（U+2304）。未选中的只读行用 `◆`；选中后换成开合符。
4. 单条 Read / List / Search 不成组，继续各自现有单卡（Read 走已落地的 3a，并在展开时带左轨）。未选中仍是 `◆`；选中折叠换成 `›`，选中展开换成 `⌄`。单卡与组内展开的工具都有左轨；活动组头和折叠成员无左轨。
5. 工具标题普通文案默认 muted；选中后恢复路径 / pattern 等语义色。运行和失败提示不受 muted 限制，窄屏优先保留。
6. 所有已完成的 Thought 均可吸入活动组，不论是否展开；不进组头计数，按 transcript 原顺序排列，保留其正文展开状态。

## 非目标

- 不把 `bash`、`write_file`、`search_replace`、`get_task_output`、`kill_task`、未知工具收进活动组。
- 不把单条 Read 折成 `Read 1 file`。
- 不给活动组头、折叠成员和 Thought 画 `ToolFrame` 左轨；不在行号 gutter 里画 `│`。组内展开的工具与单卡共用同一条左轨。
- 不实现 Grok 的 Hook 后缀（`[hooks: N]`）、Web/MCP/Memory/Subagent 桶、truncation “N more”、`group_tool_verbs` 开关。
- 不把运行中的 Thought（`Thinking…`）吞进折叠组。
- 不改工具给模型的 `prompt_text`，不改 session 事件协议。
- 不把 Bash / Edit / Thought 单卡的 `◆` 改成 `›` / `⌄`。
- 不把展开后的代码、diff、Search 命中、Bash 输出整段改成 DIM；muted 只作用于工具调用的**标题行**。
- 不引入 Grok 的「打开成员 0 就暂时退出 run、组头重锚」行为。打开的成员仍留在组里。

## 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 分组模型 | 混合种类 verb-run，不是按工具名各折一摞 | 对齐 Grok 与用户给出的折叠文案 |
| 展开模型 | 两级：组 → 成员一行 → 成员正文 | 14 个 Read + 7 次 Search 不能一次倒 body |
| 组头符号 | 正常宽度下折叠 `›`，展开 `⌄`（不论是否选中）；极窄屏优先状态 | 用户指定；`⌄` 与 `›` 同为细线 1 列，不用实心 `▾`/`▼` |
| 只读行符号 | 未选中 `◆`；选中折叠 `›`；选中已展开 `⌄` | 组成员和单条 Read/List/Search 同一套；选中才露出开合 |
| 其他单卡 | Bash / Edit / Thought 仍用 `◆` | 破坏性操作和思考不是活动组开合列表 |
| 工具行亮度 | 未选中普通文案 muted；运行 / 失败提示保留状态色 | 降低标题噪声，同时保留异常和进度可见性 |
| 成组门槛 | 至少 2 个工具成员；Thought 不计入门槛 | 保住单文件 Read 的 3a 路径头 |
| 运行/失败 | 运行中和失败的只读工具都进组 | 状态更新不拆组；成组时按状态迁移规则保留正在阅读的内容 |
| Thought | 已完成的吸入（不论是否展开过正文）；`live` 的打断 run | 避免把 `Thinking…` 藏进折叠组头；组内展开 Thought 与展开 Read 同一套两级 |
| 实现载体 | 仍用一条 `DisplayEntry` 表示整个 run，另存组展开状态 | 不搬 Grok 整套 layout fold；成员 `collapsed` 只控制该成员正文 |

## 用户可见行为

### 默认开合状态

以下规则用于首次创建条目或组、尚无已有 UI 开合状态时：

| 类型 | 工具名 / 对象 | 默认状态 |
| --- | --- | --- |
| Edit | `search_replace` | 展开（`collapsed = false`），直接展示已有 diff |
| Write | `write_file` | 折叠（`collapsed = true`），仅显示标题 |
| Bash | `bash` | 展开（`collapsed = false`），展示命令和已有输出 |
| Read / List / Search | `read_file` / `list_dir` / `grep` | 折叠（`collapsed = true`），仅显示标题 |
| Activity Group | 连续只读活动组 | 折叠（`group_expanded = false`），仅显示汇总及运行 / 失败状态 |
| Thought | 独立或组内 Thought | 正文折叠（`collapsed = true`）；live 时仍显示 `Thinking…` 标题 |

默认状态只在初始化时应用。工具开始、流式输出、完成或失败，以及焦点切换、窗口缩放，都不得重新套用默认值覆盖用户手动开合。恢复历史时，没有已有 UI 状态的条目按本表初始化；存在已有状态时按状态迁移规则保留。其他未列出的工具沿用现有默认行为。失败 / 取消的 Edit 也保留当前开合状态：取消或拒绝权限时保留失败提示和原预览，不再强制折叠；预览不代表修改已执行。

组默认折叠不覆盖动态迁移：用户已展开并正在查看的 Read 被吸入新组时，新组保持展开，保留正文、焦点和锚点。其他需要保持可见的成员及合组场景统一按“动态分组与状态迁移”处理；普通新组仍默认折叠。

Bash 默认展开不等于无限展示输出：保留现有输出预算、显示长度限制和截断提示；尚无输出时显示已有命令 / 状态，不生成占位正文。Edit 默认展开，Write 默认折叠。两者展示已有 renderer 提供的内容，不因开合而生成或请求额外数据。

### 折叠

```text
› Searched 5 patterns, Read 7 files
```

一行，无左轨，无成员，无正文。标签只含工具桶，不含 Thought。

### 展开组（第一级，对齐参考截图）

以下示例以成员全部折叠为前提；已有展开成员按其状态恢复正文。示例仅列部分成员，组头计数表示整个 run；实际组展开后列出全部成员，不省略成员。

```text
⌄ Searched 5 patterns, Read 7 files
◆ Search  "chevron|caret" in **/*.rs in crates/nanobuild/src/tui
◆ Search  "◆|›" in **/*.rs in crates/nanobuild/src (31 matches in 5 files)
◆ Thought for 2.6s
◆ Read  scrollback_pane.rs  (1271-1320 of 1419)
◆ Read  app.rs  (2889-2918 of 8146)
◆ Thought for 1.3s
◆ Read  glyphs.rs  (311-340 of 727)
```

- 只有组头用 `⌄`。
- 成员是各自的折叠一行：`◆` 与组头 `›`/`⌄` **同一列**，不额外缩进。
- 未选中成员普通文案 muted，运行 / 失败提示保留状态色；选中行恢复语义色。展开组头保持亮，即使焦点在某个成员上。
- 成员之间无空行。
- 无左轨，无 `[hooks: …]`。

选中某个折叠的 Read / List / Search 成员时，仅该行把 `◆` 换成 `›`：

```text
⌄ Searched 5 patterns, Read 7 files
◆ Search  "chevron|caret" in **/*.rs in crates/nanobuild/src/tui
› Read  scrollback_pane.rs  (1271-1320 of 1419)
◆ Read  app.rs  (2889-2918 of 8146)
```

### 展开成员（第二级）

操作只切换选中成员的正文，不改变其他成员状态；允许多个成员同时展开。下例中其他成员尚未展开。组头仍是 `⌄`，选中且已展开的 Read 成员用 `⌄`：

```text
⌄ Searched 5 patterns, Read 7 files
◆ Search  "chevron|caret" in **/*.rs in crates/nanobuild/src/tui
│ ⌄ Read  scrollback_pane.rs  (1271-1320 of 1419)
│
│   1271  fn paint_expandable_indicator(
│   1272
│   1273      let ch = if point_down {

◆ Read  app.rs  (2889-2918 of 8146)
```

Read 正文规则与单卡 3a 相同：路径只在成员头上；body 的行号 gutter 是右对齐数字 + 两个空格，空行也保留行号。展开的 Read、Search、Edit / Write 与 List 在标题和已有正文之间留一行空白；折叠时不添加正文或空行。展开的 Read 成员标题保留完整路径，单卡与成员 Search 标题保留完整 pattern / scope；标题过长时换行，折叠标题仍保持单行紧凑。List 正文先画完整根目录（`- path/`），再画缩进的子项；标题仍显示路径和条目数，正文不重复条目数。List 正文的根目录、目录、文件、摘要和提示都用统一的普通输出色，不使用路径语义色或加亮。展开成员的正文末尾与下一成员之间留一行空白；单卡和组末使用条目间距，组内插入一行，不叠加成两行。全部成员折叠时仍紧凑排列。Search 正文从文件分组开始，Write 预览只画文件内容；两者不把标题里的 pattern 或行数再画一行。Thought 画思考正文。展开的工具成员使用与单卡相同的静态 `FRAME` `#343048` 左轨：标题是 `│` 加一格缩进，正文是 `│` 加三格缩进。折叠成员、组头和 Thought 不画这条轨。未选中的展开工具标题与单卡一样保持亮。

### 与单卡、破坏性工具的关系

下图仅示意标题与分组边界，省略 Bash / Edit 默认展开的正文；实际仍按默认开合表显示。

```text
◆ Read  input_box.rs (1-3 of 3)          ← 单条，未选中
› Read  input_box.rs (1-3 of 3)          ← 同一条，选中且折叠
⌄ Read  src/tui/input_box.rs (1-3 of 3)  ← 同一条，选中且展开（正文有左轨）

› Listed 1 dir, Searched 1 pattern, Read 2 files

◆ Bash  cargo test -p nanobuild --lib

◆ Edit  scrollback.rs  +12/-4

› Read 2 files
```

Bash / Edit / User / Assistant / Worked / System / 运行中的 Thought 打断 run。打断之后重新计一段。连续折叠的活动组之间不加空行；与 Bash / Edit / 展开单卡之间仍留一行空行（沿用现有 `gap_after`）。

## 分组规则

从 transcript 顺序向前扫描，一段 **run** 是极大的连续片段，满足：

**工具成员（计入门槛与组头）：** 名为 `read_file`、`list_dir`、`grep` 的 `TranscriptEntry::Tool`，不论 `Ok` / `Running` / `Failed`。

**Thought 成员（吸入、不计门槛、不进组头）：** `TranscriptEntry::Thought` 且 `live == false`。`collapsed` 只控制组展开后是否画出思考正文，不决定它是否属于这段 run。

**打断：** User、Assistant、Worked、System、`bash` / `write_file` / `search_replace` / `get_task_output` / `kill_task` / 未知工具、`live == true` 的 Thought。展开某个 Thought 成员时它仍留在组里，只是多画正文，不拆组。

仅当该 run 的**工具成员数 ≥ 2** 时才合成活动组。否则每条工具 / Thought 仍是独立 DisplayEntry。

例子：

| 序列 | 结果 |
| --- | --- |
| Read, Grep, List, Read | 一组 |
| Read, Read, Bash, Read | 一组 + Bash 单卡 + Read 单卡 |
| Read, Thought（已完成折叠）, Read | 一组，展开后 Thought 夹在两个 Read 之间 |
| Read, Thinking…（live）, Read | 两段单卡，中间 `Thinking…` |
| Read, Thought | 不成组（只有 1 个工具成员） |
| 单个 Read | 不成组；未选中 `◆ Read  basename (range)`，选中折叠 `› Read  …` |

run 的 `group_id` 取第一个**工具**成员的 `EntryId`，但组头与该工具使用不同的带类型交互目标。领先和末尾已完成的 Thought 都属于该极大 run，按原顺序出现在成员列表里；Thought-only run 不成组。

## 组头标签

按工具种类**第一次出现的顺序**分桶，同类调用次数累加，不对文件路径或 pattern 去重；`files` / `patterns` / `dirs` 表示对应调用次数，不表示唯一资源数。

| 种类 | 完成 | 运行中（组内任一该种类仍在跑） | 1 个 | 多个 |
| --- | --- | --- | --- | --- |
| `read_file` | Read | Reading | file | files |
| `grep` | Searched | Searching | pattern | patterns |
| `list_dir` | Listed | Listing | dir | dirs |

桶内时态：该种类只要有一个成员 `Running`，整桶用现在时，否则用过去时。

拼接：桶用 `, ` 分隔，桶之间无多余空格。运行成员数 `R > 0` 时追加 ` · R running`；失败成员数 `F > 0` 时再追加 ` · F failed`。这是独立状态区，先分桶，再统一计数，不按桶拆状态。桶的现在时仍保留。

例子：

- `Read, Grep, Read, List` → `Read 2 files, Searched 1 pattern, Listed 1 dir`
- 组里 Search 仍在跑 → `Read 1 file, Searching 1 pattern · 1 running`
- 3 个 Read 里 2 个失败 → `Read 3 files · 2 failed`

组头完整行：

- 折叠：`› {label}`
- 展开：`⌄ {label}`

`›` / `⌄` 后面一个空格。标签本身不再加 `◆`，也不再出现 `Read  3 files` 这种工具名单卡前缀。

窄终端：标题始终单行，按终端显示列宽分配预算，不按字节或字符数硬切。桶文案不是路径，不使用路径中间截断策略。

1. 宽度足够时绘制 `开合符 + 空格 + 桶标签 + 状态区`。先预留状态区，再将剩余桶标签从右侧截断并加 `…`；桶顺序不变。
2. 连完整状态区也放不下时，去掉桶文案，将状态区改为紧凑形式 `!F ~R`（失败在前；零计数的项省略）。若计数仍放不下，退化为 `!~`、`!` 或 `~`。`!` 表示存在失败，`~` 表示仍在运行。
3. `W >= 5` 至少容纳 `› !~`，同时有失败和运行时不得丢掉任一状态。`W = 2..4` 且有状态时优先绘制状态，省略开合符和空格；无状态时保留开合符并按剩余列宽截断普通标签；`W = 1` 时优先 `!`，其次 `~`，无状态则仅画开合符。`W = 0` 不绘制。极窄宽度下组开关仍可用键盘和可见标题行点击操作；零宽时仅保留键盘目标。
4. 未选中时 `!` / `failed` 仍用 `FAILED`，`~` / `running` 仍用 `RUNNING`。折叠的单卡与成员标题也先保留状态再截断路径 / pattern / range，使用同样的紧凑状态退化规则。

例如存在失败且仍运行的组，在宽度 5 时显示 `› !~`；宽度 2 时显示 `!~`；宽度 1 时显示 `!`。复制得到实际可见标签 / 状态文本，不含开合符，不扩写被截断的内容。

## 成员折叠行

组展开后，每个成员一行，文案与该种类**单卡折叠头去掉 `◆ ` 后的部分**相同，再在行首加成员符号：

| 成员 | 行文案（符号之后） |
| --- | --- |
| Read | `Read  {basename}  ({range})`，`range` 沿用现有 `read_range_text` |
| List | `List  {path}  ({N entries})`，沿用现有 List 折叠头 |
| Search | `Search  {compact summary}`，沿用现有 `compact_search_summary`（pattern / scope / matches） |
| Thought | `Thought for {duration}` 或无时长时 `Thought` |
| 失败工具 | 行尾 ` failed`（与单卡失败头一致） |
| 运行中工具 | 行尾 ` running`，未选中也保留 `RUNNING` 色；选中时波纹仅作用于该标题行 |

路径、pattern、range 必须来自 `ToolDisplayData`，禁止从自然语言 `summary` 反推。没有 display 时退回该成员已有的折叠 summary，与 Generic 单卡一致。

## 交互

### 目标身份与键盘顺序

TUI 使用带类型的交互目标：`GroupHeader(group_id)` 与 `Member(entry_id)`。这里 `Member` 也表示独立 Tool / Thought 单卡；它是条目目标，不要求当前属于某个组。两种目标即使内部数字相同也不相等，不新增 transcript 事件或伪造工具调用。

选择序列（以 `interactive_targets()` 取代当前仅返回 `EntryId` 的 `interactive_ids()`）：

- 组折叠：只有 `GroupHeader(group_id)`。
- 组展开：先 `GroupHeader(group_id)`，再按 transcript 顺序列出所有 `Member(entry_id)`，含 Thought。
- 单卡：`Member(entry_id)`。User / Assistant 沿用已有非工具导航规则。

打开组时焦点留在组头，Down 进入第一个成员；从第一个成员 Up 回到组头，再 Up 才离开组。导航不循环。展开组头无论是否选中都保持展开符 `⌄` 和亮标题（极窄屏符号省略按窄终端规则）；焦点通过现有选择高亮区分。

点击未选中的组头或成员头只把焦点放到该目标。该行已经是 scrollback 选中项时，再点击才切换：组头切换组，成员头切换该成员正文。输入焦点下不画选中，这时单击只选中。成员正文区域不切换折叠；选择文字和拖拽复制沿用现有规则，拖拽结束不触发点击开合。选中块时停止 follow。

| 焦点 | Enter | Right | Left | 点击该行头 |
| --- | --- | --- | --- | --- |
| 折叠组头 | 展开组，焦点留在组头 | 同 Enter | 无操作 | 已选中时同 Enter，否则只选中 |
| 展开组头 | 折叠组，焦点留在组头 | 进入第一个成员 | 折叠组，焦点留在组头 | 已选中时同 Enter，否则只选中 |
| 折叠成员 | 打开该成员正文 | 同 Enter | 折叠整组，焦点回组头 | 已选中时同 Enter，否则只选中 |
| 已展开成员 | 只收该成员正文 | 无操作 | 只收该成员正文 | 已选中时同 Enter，否则只选中 |

表中的成员 Left 收组仅适用于组内成员；独立单卡折叠时 Left 无操作。组开合**不得**改写任何成员的 `collapsed`。新建且未操作的只读工具 / Thought 默认折叠；已有展开成员被吸入组时保留其正文状态。把组折上再展开后恢复全部成员状态，不保证只出现成员标题。

### 动态分组与状态迁移

每次 transcript 结构或 Thought `live` 改变时，先计算新旧 run 的成员对应关系，再迁移组状态、焦点与滚动锚点，最后生成布局。相同 `group_id` 且成员不变的组保留原状态；工具完成 / 失败、正文更新和窗口缩放均不自行开合组。

“需要保持可见”的条目须在变化前独立展示或位于展开组内（不要求当时位于屏幕内），并满足以下任一条件：正文已展开，或它是当前键盘焦点 / 手动滚动锚点目标。被用户明确折叠的旧组内部隐藏正文不算需要保持可见，不能仅因成员 `collapsed == false` 就自动重开旧组。

| 变化 | 新组展开状态 | 焦点处理 |
| --- | --- | --- |
| 初次加载 / 恢复历史 | 默认折叠；若加载出的成员已有 `collapsed == false` 则展开 | 沿用加载入口的焦点策略，不主动跳入组 |
| 单卡升格为组 | 若任一原单卡需要保持可见则展开，否则折叠 | 原单卡焦点保留为同一 `Member` |
| 组尾追加工具或吸入新完成的 Thought | 继承旧组状态；新增条目原先需要保持可见时改为展开 | 原焦点不变 |
| Thought 完成或删除打断条目使两段合并 | 任一来源组展开或任一来源单卡需要保持可见时展开，否则折叠；新 id 为最早工具 id | 来源组头映射到新组头；来源成员仍选中原成员 |
| 删除 / 替换局部条目导致拆组或代表工具消失 | 各后继组继承唯一来源旧组的状态；无来源按初次加载规则 | 存活成员保留；旧组头映射到包含最早存活旧成员的后继组头或单卡 |
| 组退化为单卡 | 保留该条目 `collapsed`，不为隐藏正文改写它 | 原组头映射到最早存活旧成员 |
| 完整会话替换 / 清空 | 清除全部组状态，按新会话重新初始化 | 清除旧焦点、命中缓存、文字选择与滚动锚点，不复用数字相同的 id |

合组规则优先于追加 / 拆组规则：一个新 run 来自多个旧 run 时统一按合组处理。

迁移仅对本次结构变化涉及的 run 执行；用户刚主动折叠组后，普通状态更新不得按“需要保持可见”再次展开它。旧组状态在迁移结束后清理，只保留当前有效组；UI 状态不写入 session 协议。

### 锚点和视口

- 组头锚点为 `GroupHeader(group_id) + Header`；成员头为 `Member(entry_id) + Header`；正文锚点为 `Member(entry_id) + region + source_offset`。不能仅用数字 id 和 `Header` 区分两行。
- 手动滚动时，追加 / 合组 / 拆组优先维持原成员或组头在屏幕上的行位置；正文偏移已失效时回退到该成员头。组头迁移使用上表；被折叠隐藏的成员回退到所在组头。
- 用户开合组时尽量将该组头留在原屏幕行，开合成员时尽量保留成员头位置。若折叠后行数不足，按合法滚动范围夹取，不承诺超出布局范围的位置。
- 目标被删除且无对应后继时，按旧 transcript 顺序选最近存活的可交互目标，距离相同时优先后方；没有候选则清空选择并将手动滚动位置夹取到有效范围。
- 自动跟随底部与手动锚定分开：流式更新在 follow 模式下继续跟随底部；显式开合或键盘选择进入手动浏览，应用上述锚点策略；返回底部命令恢复 follow。
- `interactive_in_view`、`line_hit`、`entry_span`、选择高亮和滚动定位都以实际目标 / 成员行范围为准。同步时保留仍可见的 `Member`，不能无条件调用旧 `representative_id` 把选择压回组头。

## 架构

```text
TranscriptEntry（工具/Thought 仍各自一条）
        │
        ▼
display_entries：扫描混合活动 run
        │
        ├── 工具成员 < 2 → 现有 single_display_entry
        └── 工具成员 ≥ 2 → ActivityGroup DisplayEntry
                ├── snapshot：展示用组头（非真实工具名）
                ├── members：原工具 + 吸入的 Thought，顺序与 transcript 一致
                └── group_expanded：独立于 member.collapsed
        │
        ▼
渲染
        ├── 组折叠 → 一行 › 标签
        └── 组展开 → ⌄ 标签 + 按成员画折叠行
                        └── 某成员 collapsed == false → 再画该成员 renderer body
        │
        ▼
选择 / 点击 / 缓存
        ├── 组头 → GroupHeader(group_id)，独立导航 / 点击 / 锚点
        ├── 成员头/正文 → Member(entry_id) + 来源位置
        └── 组状态版本 + transcript 渲染版本 → 缓存失效
```

### DisplayEntry

废弃按工具伪造的 `read_file_group` / `list_dir_group` 作为混合组的名字。混合 run 的 snapshot `name` 固定为 `activity_group`（仅 TUI 展示名，不进入工具执行）。纯 Read 或纯 List 的 2+ 组也走 `activity_group`，组头用分桶标签，不再用 `◆ Read  3 files` / `◆ List  2 directories`。

`members` 继续指向原始 transcript 条目。缓存 identity 包含组展开状态、有序成员身份和各成员所有影响渲染的字段，详见缓存失效契约；不能仅比较工具输出。

### 组展开状态与缓存失效契约

状态由 `TuiView` 持有，键为当前会话内 `group_id`，值为是否展开；`ScrollbackCache` 接收只读组状态和单调递增的 `group_state_revision`。组状态变更、迁移或清空都更新该版本。缓存不反向修改 transcript 或组状态。

`set_selected_collapsed` / 点击分支依据目标类型：

- `GroupHeader` 只修改组状态及其版本。
- `Member` 只对该条目调用 `transcript.set_collapsed`。
- Left 落在组内折叠成员上是明确的收组动作，只修改组状态，并把焦点设为组头。

不再批量对 `member_ids` 调用 `set_collapsed`。负责迁移的 TUI 同步流程先计算 run，再将已迁移的状态传入缓存，避免渲染过程中产生新状态。

缓存须满足两个层次：

1. **同步入口：**只有 transcript 的 `render_revision`、`group_state_revision`、宽度、cwd、renderer 样式版本和会话身份都不变时才可跳过布局同步。仅设置 `dirty` 不足以使缓存失效；组操作即使 transcript 完全不变也必须生效。
2. **条目复用：**比较 `group_id`、`group_expanded`、有序成员 id、标题数据、间距、所有影响成员渲染的字段。工具包括名称、summary、status、collapsed、display（含已有命令信息）、output 及其 base offset / truncated 标记；Thought 包括 text、duration、live、collapsed。可直接比较完整渲染输入快照，不能依赖并不存在的每成员 `render_revision` 或只比较 output。

布局变化后更新行范围、命中目标、锚点映射和缓存 generation；使旧文字选择失效，不能继续使用旧行坐标复制。纯焦点切换在绘制阶段更新标题色和选择高亮，无需重建正文；动画 tick 同样只触发需要的重绘。组内工具完成 / 失败时，即使 output 不变也要刷新状态区和标题色。

### 渲染与框架

- 活动组头的 `ToolFrame` 为 `None`。折叠成员和 Thought 也不画左轨。组内展开的工具成员使用与单卡相同的标题轨和正文轨。
- 组头由 scrollback/render 画，不经单个 tool renderer。
- 成员行带 `Member(entry_id)` 目标和正文来源锚点；组头带 `GroupHeader(group_id)`。行命中、选择高亮和锚点恢复使用同一套目标身份。
- 成员正文调用现有 `tool_renderers::{read,list,search}` 或 Thought 渲染；Read 成员在组内仍走 `render_display`（代码行），路径只出现在成员头，不在 body 里重复 `path_line`。
- 单条和组内 `grep` 使用同一展开策略：均取消 TUI 的 Search head/tail 裁剪（当前 `SEARCH_OUTPUT_VISIBLE_LINES = 16`），完整展示当前已有的结构化 body。保留 `SearchDisplay.truncated` 对应的 `… truncated` 标记；“完整”不承诺工具未返回的结果，不重新执行工具，也不扩大工具输出预算。无结构化 display 时，同样不做 Search 专属行数裁剪，展示已有 Generic 输出并保留原有截断标记。
- 复制：组头可选范围为标签文本，不含 `›`/`⌄`；成员头和单条 Read/List/Search 头也不含行首符号。单条和组内展开工具的可见左轨都不进入复制。组头、折叠成员和 Thought 没有左轨。

### 符号

| 字符 | Unicode | 用途 |
| --- | --- | --- |
| `›` | U+203A | 折叠组头；选中且折叠的只读行（组成员或单条 Read/List/Search） |
| `⌄` | U+2304 | 展开组头；选中且已展开的只读行 |
| `◆` | U+25C6 | 未选中的只读行；Bash / Edit / Thought 单卡 |

三个符号都必须是 1 列宽。不需要 Windows ConHost 回退路径（nanobuild TUI 目标环境不是 ConHost）。

开合符是**选中态叠在子弹上的替换**，不是第二种卡片类型：未选中的只读行（无论单卡还是组成员）始终画 `◆`；选中后按折叠/展开换成 `›` / `⌄`。活动组头例外：它没有 `◆`，正常宽度下折叠为 `›`、展开为 `⌄`。以上符号规则在极窄宽度下让位于状态提示，具体按窄终端预算规则省略，不额外占列。

## 色与亮度

工具调用的**标题行**（活动组头、组内成员头、单条 Read / List / Search / Bash / Edit）的普通文案默认 muted；当前选中行恢复语义色。未选中时路径、pattern、+/- 不上色，运行和失败状态始终保留状态色。展开组头保持亮是一项明确例外。2026-09-22：展开的工具卡（单卡和活动组里的 Read、List、Search、Write，以及其余工具卡）未选中也保持亮：动词 `FG`，路径 `TOOL_PATH`，Search pattern `WRITING`，范围、条目数和匹配数 `DIM`。折叠后普通文案为 `MUTED` `#81868F`。Thought 标题保持 `DIM`。

范围：标题行。User / Assistant 不变。Thought 单卡继续现有 DIM 文案。展开后的代码、diff、Search 命中、Bash 输出仍走各自 renderer 的语义色，不随标题 muted。

| 行 | 未选中 | 选中 |
| --- | --- | --- |
| 折叠活动组头 | 普通文案 `MUTED`；状态区保留状态色 | 普通标签 `FG` + bold；状态区保留状态色 |
| 展开活动组头 | 普通标签 `FG` + bold；状态区保留状态色 | 相同颜色，另加选择高亮 |
| 展开的单条或组内 Read / List / Search / Write | 动词 `FG`，路径 `TOOL_PATH`，Search pattern `WRITING`，范围 / 条目数 / 匹配数 `DIM` | 相同颜色，另加选择高亮 |
| 折叠的组内只读成员 / 折叠的单条 Read·List·Search | 普通文案 `MUTED`；状态提示保留状态色 | 开合符与动词 `FG` + bold；其他片段见下表 |
| 展开的单条或组内 Bash / Edit | 动词 `FG`，路径 `TOOL_PATH`，Edit `+N` / `-M` 为 `DIFF_INSERT` / `DIFF_DELETE`，辅助片段 `DIM`；`failed` 保留 `FAILED` | 相同颜色，另加选择高亮 |
| 折叠的 Bash / Edit | 普通文案 `MUTED`；状态提示保留状态色 | 动词 `FG` + bold；其他片段见下表 |
| 展开的运行中标题 | `running` 为 `RUNNING`；其余按展开亮度（展开组头与展开工具卡保持语义色，不整行 `DIM`；Thought 仍为 `DIM`） | 现有波纹仅作用于该标题行，失败片段始终保留 `FAILED` |
| 折叠的运行中标题 | `running` 为 `RUNNING`，其余普通文案 `MUTED` | 现有波纹仅作用于该标题行，失败片段始终保留 `FAILED` |

标题语义色使用现有 theme token。展开且未选中的工具卡与展开组头保持下表语义色；折叠且未选中时普通片段为 `MUTED` `#81868F`。运行 / 失败片段始终保留状态色：

| 片段 | token |
| --- | --- |
| 动词 / 开合符 / 组头标签 | `FG`，动词 bold |
| 路径 | `TOOL_PATH` |
| Search pattern | `WRITING`（现有 `ToolString`） |
| 范围、匹配数、entries、辅助后缀 | `DIM`（选中时细节仍低于正文，对齐 Grok `dim_details`） |
| `failed` / ` · N failed` / 窄屏 `!` | `FAILED`（不依赖选中） |
| `running` / ` · N running` / 窄屏 `~` | `RUNNING`（不依赖选中） |
| Edit `+N` / `-M` | `DIFF_INSERT` / `DIFF_DELETE` |

绘制时必须能区分标题的交互目标、是否选中、是否为展开组头或展开工具卡以及状态片段。`compose_style` 的输入或调用层需提供这些信息：先保留运行 / 失败 role，再处理展开组头、展开工具卡常亮和选中语义色，最后将仍未点亮的普通标题片段设为 `MUTED`。选中样式在绘制阶段应用，不依赖工具输出变化，也不改变正文语义色。Thought 成员与单卡保持 `◆`，选中时高亮标题；Left / Right 行为与其他成员一致。

## 与单文件 Read 3a 的边界

| | 单条 Read | 活动组里的 Read 成员 |
| --- | --- | --- |
| 折叠未选中 | `◆ Read  basename (range)` | 组折叠时不可见；组展开未选中时 `◆ Read  basename  (range)` |
| 折叠选中 | `› Read  basename (range)` | `› Read  basename  (range)` |
| 展开选中 | `⌄ Read  {workspace path} (range)`，body 只有代码 | 成员头 `⌄ Read  …`，body 只有代码 |
| 左轨 | 展开有，折叠无 | 展开有，折叠无 |
| gutter | `{:>w$}  `（数字 + 两空格） | 相同 |
| 不成组 | 始终 | 仅当 run 工具数 ≥ 2 |

## 测试要求

实现时至少覆盖以下场景；动态场景必须按事件顺序构建，不能只断言最终静态截图。

1. Read→Grep→List 折叠为 `› Read 1 file, Searched 1 pattern, Listed 1 dir`；List→Grep→Read 则按该首次顺序分桶；同类累加调用次数，不对路径 / pattern 去重。
2. 单条 Read / List / Search 不成组；只读符号依选中和折叠状态变化。单条和组内展开的 Read 都有左轨，折叠无轨；活动组头无左轨。Read 行号 gutter 不含 `│`。
3. `Read, Read, Bash, Read` 得到一组 + Bash + 单 Read；Edit、Worked、System 同样打断，System 错误消息不被组隐藏。
4. 两 Read 之间、之前和之后的已完成 Thought 按原顺序归组，不计工具门槛或组头桶；Thought-only 和 Read+Thought 不成组。展开 Thought 的符号仍为 `◆`。
5. live Thought 打断 run；用户展开 live Thought 后使其完成并归组，正文与焦点保持可见，不改写 `collapsed`。
6. 全部成员均未操作且折叠时，首次展开组只有标题；再打开一个 Read 只增加该成员正文。
7. 已展开单 Read 后追加第二个工具，新组自动展开并保留原正文、焦点和手动锚点；未选中且未展开的单卡升格则默认折叠。
8. 可同时打开多个成员；收组再展开恢复全部成员状态。Left 在展开成员上先收正文，再 Left 收组，焦点回组头。
9. 展开组尾部追加默认折叠成员，原成员状态不变；用户已收组且内部保留隐藏展开状态时，普通输出 / 完成事件不得重开组。
10. Thought 完成导致两组合并：覆盖开+关、关+开、关+关；任一来源组展开则合组展开；双关且中间 Thought 不需要保持可见时保持折叠，中间 Thought 正在阅读时则展开。旧组头目标迁移到新组头，存活成员焦点与正文锚点不变。
11. 删除代表工具、拆组、退化单卡、删除焦点条目分别验证状态继承和锚点回退；完整会话替换即使复用数字 id 也不得继承旧组状态。
12. 组折叠时选择序列仅组头，展开后为组头 + 全部成员；首成员 Up 到组头，再 Up 离组，组头 Down / Right 到首成员。
13. 组头与首工具数字 id 相同仍有不同命中、Header 锚点和高亮；点击组头只切组，点击成员头只切成员，正文拖拽不切换。
14. 组头不在视口但中间 Search 可见时，`interactive_in_view` 和导航定位使用成员行范围；普通同步不把所选成员变成组头。
15. 手动开合、流式追加、窗口缩放验证锚点位置与合法范围夹取；follow 更新保持底部，显式交互退出 follow，返回底部恢复。
16. transcript 和宽度完全不变时连续切换组状态，缓存仍正确展开 / 折叠；全部输入不变则复用缓存。
17. 工具只变 status / collapsed，Thought 只变 duration / live / text / collapsed，均刷新对应布局或标题；布局变化后的旧文字选择不可用于复制。
18. 纯焦点切换恢复路径 `TOOL_PATH`、Search pattern `WRITING`、Edit +/- 语义色；未选中的折叠普通标题为 `MUTED`，失败 / 运行片段始终有状态色，正文不随标题变灰。
19. 运行桶使用现在时并有 ` · R running`，失败计数使用 ` · F failed`；两状态共存时均可见，未选中和展开组头都保留状态色。
20. 宽度 80、20、5、4、2、1、0 以及中文 / emoji 路径时组头标题不超显示列宽、不折行、不切坏字符；最后一个桶运行且存在失败时，窄屏优先保留状态。宽度 5 为 `› !~`，2 为 `!~`，1 为 `!`。展开的 Search 和成员 Read 标题可换行，复制时保留完整 pattern / 路径。
21. 同一份超过当前 16 行限制的 Search 结果在单卡和组内展开显示同样的完整已有结果；结构化 `truncated` 和 Generic 输出截断标记均保留，不重新请求工具。
22. 复制可见组头 / 成员头不含开合符或 `◆`；Read 代码复制不含 gutter；正文跨成员边界保持正确换行。窄屏复制只包含可见文本。
23. 首次创建 Edit / Bash 时默认展开；Write / Read / List / Search / Thought 正文及普通活动组默认折叠。历史重建无已有 UI 状态时同样遵循默认表。
24. 手动收起 Bash / Edit 后收到输出、完成或失败事件仍保持折叠；Edit 展开时失败 / 取消 / 权限拒绝也不得自动收起，保留失败提示和未执行的预览；手动展开 Read 后更新结果仍保持展开。组状态迁移保留正在查看的成员，不重新套用默认值。
25. Bash 默认展开的大输出仍受现有显示长度和输出预算限制，并保留截断提示；无输出时不生成占位正文。Run 的任务 ID 与截断提示保持在已有输出之后，裁剪中段时也不提前到输出前。

## 验收标准

1. 无状态异常且宽度足够时，折叠混合组使用首次出现顺序的分桶标签，例如 `› Listed 1 dir, Searched 7 patterns, Read 14 files`。
2. 组展开且成员仍折叠时，视觉为亮组头 + 同列成员标题，无左轨，Thought 顺序不变。成员再展开后，该工具使用与单卡相同的亮标题和左轨。已有展开正文恢复，多个成员可同时打开。
3. 键盘和鼠标都能独立操作组头 / 成员，数字 id 重合不串动作；导航、命中、焦点高亮和滚动锚点使用一致目标身份。
4. 单卡升格、追加、合组、拆组和会话替换满足迁移表，不覆盖用户成员状态；缓存能感知纯组状态变化。
5. 单文件 Read 3a 的路径头和正文 gutter 保留。单条和组内展开的工具都有左轨，标题保持亮，折叠未选中为 `MUTED` 且无轨。组头和 Thought 无左轨，Thought 标题保持 `DIM`。Search 命中行号后空两格，与 Read / Edit 一致。单条和组内 Search 的展开内容一致，工具截断提示保留。
6. 未选中普通标题弱化，但运行 / 失败仍可辨认；窄屏按预算保留状态，展开正文保留语义色。
7. 现有 Bash / Edit 内容渲染、文字复制和非组工具行为保持；被本 spec 明确调整的标题色、选择目标与导航测试按新契约更新，其余相关测试仍通过。
8. 默认开合符合默认表：Edit / Bash 展开，Write 与其余列出的只读条目、Thought 正文和普通组折叠；后续更新不覆盖用户操作，动态成组保留正在查看的内容，Bash 输出限制保持。
