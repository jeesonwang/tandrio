# TUI 只读活动组（verb-run）展示设计

日期：2026-09-08  
状态：待确认  
范围：nanobuild TUI 中连续只读工具调用（Read / List / Search）的分组、折叠组头、两级展开与选择。  
参考：Grok Build `xai-grok-pager` 的 `verb_group.rs`、`VerbGroupKind`、展开组截图（组头 `⌄` + muted 成员一行）。  
扩展：`2026-09-03-terminal-output-rendering-design.md` 的工具卡片层；单文件 Read 的 3a 规则（无组 chrome、无左轨、行号 gutter 为数字 + 两空格）保持不变。  
取代：`scrollback.rs` 里「仅连续同名 `read_file` / `list_dir` 且 `ToolStatus::Ok` 才合成 `*_group`」的分组规则。

## 背景

当前 TUI 只把连续、已完成、同名的 `read_file` 或 `list_dir` 合成一条 `read_file_group` / `list_dir_group`。`grep` 不进组；Read 夹 List 会拆成两段；展开组把所有成员 body 拼在一张带左轨的卡片里。`set_selected_collapsed` 会把组内每个成员的 `collapsed` 设成同一个值，所以无法「先展开组、再打开某一个成员」。

Grok Build 把一段连续的非破坏性调用收成 verb-run：折叠一行汇总，展开后组头留着、成员各自折叠一行，再按成员打开正文。Bash / Edit 打断这段 run。本设计对齐这一可见行为，不搬它的 layout fold、truncation “N more”、Hook 汇总或 Web/MCP/Subagent 桶。

## 目标

1. 连续只读活动（`read_file`、`list_dir`、`grep`）合成**混合种类**的一组，折叠标签按种类分桶：`Listed 1 dir, Searched 7 patterns, Read 14 files`。
2. **两级展开**：展开组只露出成员折叠行；再打开某个成员才画出该成员正文。
3. 折叠组头用 `›`（U+203A），展开组头用 `⌄`（U+2304）。未选中的只读行用 `◆`；选中后换成开合符。
4. 单条 Read / List / Search 不成组，继续各自现有单卡（Read 走已落地的 3a）。未选中仍是 `◆`；选中折叠换成 `›`，选中展开换成 `⌄`。无左轨。
5. 所有工具调用行默认 muted；选中后变亮，并带上路径 / pattern / 失败等语义色。
6. 已完成且折叠的 Thought 吸进相邻活动组：不进组头计数，展开后按原顺序插在成员之间。

## 非目标

- 不把 `bash`、`write_file`、`search_replace`、`get_task_output`、`kill_task`、未知工具收进活动组。
- 不把单条 Read 折成 `Read 1 file`。
- 不给活动组或组内 Read 画 `ToolFrame` 左轨；不在行号 gutter 里画 `│`。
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
| 组头符号 | 折叠 `›`，展开 `⌄`（不论是否选中） | 用户指定；`⌄` 与 `›` 同为细线 1 列，不用实心 `▾`/`▼` |
| 只读行符号 | 未选中 `◆`；选中折叠 `›`；选中已展开 `⌄` | 组成员和单条 Read/List/Search 同一套；选中才露出开合 |
| 其他单卡 | Bash / Edit / Thought 仍用 `◆` | 破坏性操作和思考不是活动组开合列表 |
| 工具行亮度 | 未选中整行 muted（DIM）；选中变亮并上语义色 | 对齐 Grok `muted_collapsed`；展开正文本身已有色，不整段抹灰 |
| 成组门槛 | 至少 2 个工具成员；Thought 不计入门槛 | 保住单文件 Read 的 3a 路径头 |
| 运行/失败 | 运行中和失败的只读工具都进组 | 避免第二条调用进来时卡片跳变；失败用 ` · N failed` |
| Thought | 已完成的吸入（不论是否展开过正文）；`live` 的打断 run | 避免把 `Thinking…` 藏进折叠组头；组内展开 Thought 与展开 Read 同一套两级 |
| 实现载体 | 仍用一条 `DisplayEntry` 表示整个 run，另存组展开状态 | 不搬 Grok 整套 layout fold；成员 `collapsed` 只控制该成员正文 |

## 用户可见行为

### 折叠

```text
› Searched 5 patterns, Read 7 files
```

一行，无左轨，无成员，无正文。标签只含工具桶，不含 Thought。

### 展开组（第一级，对齐参考截图）

```text
⌄ Searched 5 patterns, Read 7 files
◆ Search  "chevron|caret" in **/*.rs in crates/nanobuild/src/tui
◆ Search  "◆|›" in **/*.rs in crates/nanobuild/src (31 matches in 5 files)
◆ Thought: 2.6s
◆ Read  scrollback_pane.rs  (1271-1320 of 1419)
◆ Read  app.rs  (2889-2918 of 8146)
◆ Thought: 1.3s
◆ Read  glyphs.rs  (311-340 of 727)
```

- 只有组头用 `⌄`。
- 成员是各自的折叠一行：`◆` 与组头 `›`/`⌄` **同一列**，不额外缩进。
- 未选中成员整行 muted；选中行变亮并带语义色。展开组头保持亮，即使焦点在某个成员上。
- 成员之间无空行。
- 无左轨，无 `[hooks: …]`。

选中某个折叠成员时，仅该行把 `◆` 换成 `›`：

```text
⌄ Searched 5 patterns, Read 7 files
◆ Search  "chevron|caret" in **/*.rs in crates/nanobuild/src/tui
› Read  scrollback_pane.rs  (1271-1320 of 1419)
◆ Read  app.rs  (2889-2918 of 8146)
```

### 展开成员（第二级）

只打开选中成员的正文。组头仍是 `⌄`，其他成员仍是 muted 一行。选中且已展开的成员用 `⌄`：

```text
⌄ Searched 5 patterns, Read 7 files
◆ Search  "chevron|caret" in **/*.rs in crates/nanobuild/src/tui
⌄ Read  scrollback_pane.rs  (1271-1320 of 1419)
  1271  fn paint_expandable_indicator(
  1272
  1273      let ch = if point_down {
◆ Read  app.rs  (2889-2918 of 8146)
```

Read 正文规则与单卡 3a 相同：路径只在成员头上；body 只有行号 gutter（右对齐数字 + 两个空格，没有 `│`）；空行也保留行号。List 画目录树，Search 画按文件分组的命中，Thought 画思考正文。成员正文相对成员头悬挂缩进，与现有 renderer 的 hanging indent 一致，不引入组级左轨。

### 与单卡、破坏性工具的关系

```text
◆ Read  input_box.rs (1-3 of 3)          ← 单条，未选中
› Read  input_box.rs (1-3 of 3)          ← 同一条，选中且折叠
⌄ Read  src/tui/input_box.rs (1-3 of 3)  ← 同一条，选中且展开（无左轨）

› Listed 1 dir, Searched 1 pattern, Read 2 files

◆ Bash  cargo test -p nanobuild --lib

◆ Edit  scrollback.rs  +12/-4

› Read  2 files
```

Bash / Edit / User / Assistant / 运行中的 Thought 打断 run。打断之后重新计一段。连续折叠的活动组之间不加空行；与 Bash / Edit / 展开单卡之间仍留一行空行（沿用现有 `gap_after`）。

## 分组规则

从 transcript 顺序向前扫描，一段 **run** 是极大的连续片段，满足：

**工具成员（计入门槛与组头）：** 名为 `read_file`、`list_dir`、`grep` 的 `TranscriptEntry::Tool`，不论 `Ok` / `Running` / `Failed`。

**Thought 成员（吸入、不计门槛、不进组头）：** `TranscriptEntry::Thought` 且 `live == false`。`collapsed` 只控制组展开后是否画出思考正文，不决定它是否属于这段 run。

**打断：** User、Assistant、`bash` / `write_file` / `search_replace` / `get_task_output` / `kill_task` / 未知工具、`live == true` 的 Thought。展开某个 Thought 成员时它仍留在组里，只是多画正文，不拆组。

仅当该 run 的**工具成员数 ≥ 2** 时才合成活动组。否则每条工具 / Thought 仍是独立 DisplayEntry。

例子：

| 序列 | 结果 |
| --- | --- |
| Read, Grep, List, Read | 一组 |
| Read, Read, Bash, Read | 两组，中间 Bash 单独 |
| Read, Thought（已完成折叠）, Read | 一组，展开后 Thought 夹在两个 Read 之间 |
| Read, Thinking…（live）, Read | 两段单卡，中间 `Thinking…` |
| Read, Thought | 不成组（只有 1 个工具成员） |
| 单个 Read | 不成组；未选中 `◆ Read  basename (range)`，选中折叠 `› Read  …` |

run 的代表 id 是第一个**工具**成员的 `EntryId`。领先的 Thought 仍按原顺序出现在展开后的成员列表里。

## 组头标签

按工具种类**第一次出现的顺序**分桶，同类次数累加。

| 种类 | 完成 | 运行中（组内任一该种类仍在跑） | 1 个 | 多个 |
| --- | --- | --- | --- | --- |
| `read_file` | Read | Reading | file | files |
| `grep` | Searched | Searching | pattern | patterns |
| `list_dir` | Listed | Listing | dir | dirs |

桶内时态：该种类只要有一个成员 `Running`，整桶用现在时，否则用过去时。

拼接：`, ` 分隔，桶之间无多余空格。失败成员数 `F > 0` 时追加 ` · F failed`（先分桶，再统一写失败数，不按桶拆失败）。

例子：

- `Read, Grep, Read, List` → `Read 2 files, Searched 1 pattern, Listed 1 dir`
- 组里 Search 仍在跑 → `Read 1 file, Searching 1 pattern`
- 3 个 Read 里 2 个失败 → `Read 3 files · 2 failed`

组头完整行：

- 折叠：`› {label}`
- 展开：`⌄ {label}`

`›` / `⌄` 后面一个空格。标签本身不再加 `◆`，也不再出现 `Read  3 files` 这种工具名单卡前缀。

窄终端：组头单行截断（中间截断路径式标签，优先保住左侧动词桶）；不折成多行。

## 成员折叠行

组展开后，每个成员一行，文案与该种类**单卡折叠头去掉 `◆ ` 后的部分**相同，再在行首加成员符号：

| 成员 | 行文案（符号之后） |
| --- | --- |
| Read | `Read  {basename}  ({range})`，`range` 沿用现有 `read_range_text` |
| List | `List  {path}  ({N entries})`，沿用现有 List 折叠头 |
| Search | `Search  {compact summary}`，沿用现有 `compact_search_summary`（pattern / scope / matches） |
| Thought | `Thought: {duration}` 或无时长时 `Thought` |
| 失败工具 | 行尾 ` failed`（与单卡失败头一致） |
| 运行中工具 | 行尾 ` running`，并走现有运行色波纹（只作用在该成员行） |

路径、pattern、range 必须来自 `ToolDisplayData`，禁止从自然语言 `summary` 反推。没有 display 时退回该成员已有的折叠 summary，与 Generic 单卡一致。

## 交互

代表 id 是第一个工具成员的 `EntryId`，它同时也是该成员自己的 id，因此**展开后组头不能再占用这个 id 作为独立选择槽**。

选择单位：

- 组折叠：一条，id = 代表 id。
- 组展开：`interactive_ids()` = 成员 id 列表（工具 + 吸入的 Thought，transcript 顺序）。组头行仍绘制、仍可点击，但不出现在 Up/Down 序列里。

刚展开组时，选中移到第一个成员，组头留在视口原行。Up 从第一个成员再往上：若上面还有别的卡片就离开本组，否则停在第一个成员。

点击：组头命中区切换**组**展开/折叠；成员头命中区切换**该成员**正文。成员正文区域不切换折叠。

| 焦点 | Enter | Right | Left | 点击该行头 |
| --- | --- | --- | --- | --- |
| 折叠组 | 展开组，选中第一个成员 | 同 Enter | 无操作 | 同 Enter |
| 展开组头（仅鼠标） | — | — | — | 整组折回一行，选中回到代表 id |
| 折叠成员 | 打开该成员正文 | 同 Enter | 整组折回一行，选中回到代表 id | 打开该成员正文 |
| 已展开成员 | 只收该成员正文，组仍展开 | 无操作 | 只收该成员正文，组仍展开 | 只收该成员正文 |

组展开/折叠**不得**改写成员的 `collapsed`。第一次展开组时成员默认都是折叠的，所以只看到一行一行；若用户打开过某成员正文，把组折上再展开，该成员按自己的 `collapsed` 恢复（组级状态与成员级状态独立）。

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
        ├── 组折叠时：representative id，整行是组开关
        ├── 组头行（展开时）：可点击折组，不进入 interactive_ids
        └── 成员头/正文 → 该成员 EntryId（CachedLine.anchor_entry_id）
```

### DisplayEntry

废弃按工具伪造的 `read_file_group` / `list_dir_group` 作为混合组的名字。混合 run 的 snapshot `name` 固定为 `activity_group`（仅 TUI 展示名，不进入工具执行）。纯 Read 或纯 List 的 2+ 组也走 `activity_group`，组头用分桶标签，不再用 `◆ Read  3 files` / `◆ List  2 directories`。

`members` 继续指向原始 transcript 条目，缓存 identity 仍含每个成员的 id、`display`、output、`render_revision`。Thought 成员没有 `ToolDisplayData`，按其 Thought 字段纳入 cache key。

### 组展开状态

存在 TUI 侧（`TuiView` 或 `ScrollbackCache` 的伴随状态），键为 run 代表 id，值为是否展开组。不要把「组是否展开」编码进所有成员的 `collapsed`。

`set_selected_collapsed` / 点击命中必须分支：

- 选中代表 id 且组仍折叠，或点击展开态组头 → 只改组展开状态。
- 选中某个成员（组已展开）→ 只 `transcript.set_collapsed(member_id, …)`。
- Left 落在折叠成员上 → 只改组展开状态（整组折回），不改该成员 `collapsed`。

当前「对 `member_ids` 一律 `set_collapsed`」的实现与两级展开冲突，必须改掉。

### 渲染与框架

- `activity_group` 的 `ToolFrame` 为 `None`。组头、成员行、成员正文都不画左轨。
- 组头由 scrollback/render 画，不经单个 tool renderer。
- 成员折叠行是组渲染器输出的逻辑行，带该成员的 `anchor_entry_id`。
- 成员正文调用现有 `tool_renderers::{read,list,search}` 或 Thought 渲染；Read 成员在组内仍走 `render_display`（代码行），路径只出现在成员头，不在 body 里重复 `path_line`。
- `grep` 在组内展开时取消现有 8 行 Search 截断，与 Read/List 一样画完整结构化 body（组已经把默认折叠压成一行，展开成员就是用户要看全文）。
- 复制：组头可选范围为标签文本，不含 `›`/`⌄`；成员头和单条 Read/List/Search 头也不含行首符号。左轨本来就不存在。

### 符号

| 字符 | Unicode | 用途 |
| --- | --- | --- |
| `›` | U+203A | 折叠组头；选中且折叠的只读行（组成员或单条 Read/List/Search） |
| `⌄` | U+2304 | 展开组头；选中且已展开的只读行 |
| `◆` | U+25C6 | 未选中的只读行；Bash / Edit / Thought 单卡 |

三个符号都必须是 1 列宽。不需要 Windows ConHost 回退路径（nanobuild TUI 目标环境不是 ConHost）。

开合符是**选中态叠在子弹上的替换**，不是第二种卡片类型：未选中的只读行（无论单卡还是组成员）始终画 `◆`；选中后按折叠/展开换成 `›` / `⌄`。活动组头例外：它没有 `◆`，折叠永远 `›`、展开永远 `⌄`。

## 色与亮度

所有工具调用的**标题行**（活动组头、组内成员头、单条 Read / List / Search / Bash / Edit）默认 muted；当前选中行变亮，并带语义色。对齐 Grok 的 `muted_collapsed`：未选中时路径、pattern、+/- 都不上色。

范围：标题行。User / Assistant 不变。Thought 单卡继续现有 DIM 文案。展开后的代码、diff、Search 命中、Bash 输出仍走各自 renderer 的语义色，不随标题 muted。

| 行 | 未选中 | 选中 |
| --- | --- | --- |
| 折叠活动组头 | 整行 `DIM`（含 `›` 和标签） | `FG` + bold；` · N failed` 用 `FAILED` |
| 展开活动组头 | `FG` + bold（组已打开，标题保持亮，即使焦点在成员上） | 组头不是键盘选择槽；点击折叠时同折叠选中 |
| 组成员 / 单条 Read·List·Search | 整行 `DIM`（含 `◆`） | 开合符与动词 `FG` + bold；见下表语义色 |
| Bash / Edit 标题 | 整行 `DIM`（含 `◆`） | 动词 `FG` + bold；见下表语义色 |
| 运行中标题 | 整行 `DIM` | 现有 `RUNNING` 波纹作用在该标题行 |

选中标题的语义色（现有 theme token，未选中时全部压成 `DIM`）：

| 片段 | token |
| --- | --- |
| 动词 / 开合符 / 组头标签 | `FG`，动词 bold |
| 路径 | `TOOL_PATH` |
| Search pattern | `WRITING`（现有 `ToolString`） |
| 范围、匹配数、entries、辅助后缀 | `DIM`（选中时细节仍低于正文，对齐 Grok `dim_details`） |
| `failed` / ` · N failed` | `FAILED` |
| Edit `+N` / `-M` | `DIFF_INSERT` / `DIFF_DELETE` |

绘制时必须能区分「当前选中的标题行」。`compose_style` 对工具标题在未选中时忽略路径 / pattern / diffstat 等 role，一律 `DIM`；选中后再按上表上色。子弹 `◆` 未选中也是 `DIM`，不再单独把 `◆` 画成灰、把后面的字画成亮。

## 与单文件 Read 3a 的边界

| | 单条 Read | 活动组里的 Read 成员 |
| --- | --- | --- |
| 折叠未选中 | `◆ Read  basename (range)` | 组折叠时不可见；组展开未选中时 `◆ Read  basename  (range)` |
| 折叠选中 | `› Read  basename (range)` | `› Read  basename  (range)` |
| 展开选中 | `⌄ Read  {workspace path} (range)`，body 只有代码 | 成员头 `⌄ Read  …`，body 只有代码 |
| 左轨 | 无 | 无 |
| gutter | `{:>w$}  `（数字 + 两空格） | 相同 |
| 不成组 | 始终 | 仅当 run 工具数 ≥ 2 |

## 测试要求

至少覆盖：

1. 连续 Read+Grep+List 折叠为一行 `› Listed …, Searched …, Read …`，顺序为首次出现顺序。
2. 单条 Read 不成组，无左轨；未选中 `◆ Read  …`，选中折叠 `› Read  …`，选中展开 `⌄ Read  …`。单条 List / Search 同样换符。
3. Bash / Edit 打断：两侧各自成组或成单卡。
4. 两个 Read 夹一条已完成折叠 Thought：成一组；折叠看不到 Thought；展开后 Thought 行夹在两个 Read 之间。
5. `Thinking…` 打断 run。
6. 展开组不画出任何成员 body；再展开一个 Read 成员只出现该文件代码行。
7. 打开成员后再 Left：先收正文，组仍展开；再 Left：整组折叠，成员路径从画面消失。
8. 组展开/折叠不把其他成员的 `collapsed` 改掉。
9. 失败成员：组头 ` · N failed`，该成员行带 ` failed`。
10. 运行中成员：组头该桶为现在时。
11. 选择复制组头不含 `›`/`⌄`；Read 成员代码复制不含 `│`。
12. `interactive_ids` 在组折叠时只有代表 id；组展开后是成员 id 列表（含 Thought，不含单独的组头槽），Up/Down 能停在中间某个 Search 行。
13. 未选中的 Read/Search/Bash/Edit 标题整行是 `DIM`，路径不上 `TOOL_PATH`；选中后路径为 `TOOL_PATH`，Search pattern 为 `WRITING`，失败为 `FAILED`。
14. 展开组里未选中成员 muted，选中成员亮；组头保持亮。

## 验收标准

1. 折叠混合组与用户指定文案一致：`› Listed 1 dir, Searched 7 patterns, Read 14 files` 这种分桶标签。
2. 展开组视觉与参考截图同构：仅组头 `⌄` 且保持亮，成员 `◆` 一行、同列、未选中 muted、无左轨、Thought 按顺序插入；选中成员变亮并带路径/pattern 色。
3. 两级展开可用键盘（Enter / Left / Right）和点击组头/成员头完成。
4. 单文件 Read 3a 行为不被组逻辑改回去；选中时换 `›`/`⌄`，未选中仍是 `◆`，始终无左轨。
5. 未选中工具标题无语义色；选中后路径、pattern、失败、Edit +/- 上色。展开后的代码 / diff / Bash 输出不上 DIM 抹灰。
6. 现有 Bash / Edit 单卡、选择、滚动锚点、非组工具测试仍通过。
