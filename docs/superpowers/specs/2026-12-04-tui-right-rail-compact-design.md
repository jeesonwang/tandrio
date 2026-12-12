# TUI 右侧栏：紧凑清单与活动/全部视图

- 日期：2026-12-04（2026-12-12 修订）
- 状态：已合入 `main` 并按 2026-12-12 拍板修订
- 范围：右侧栏 `Subagents`、`Background Tasks` 的单行样式、等待审批标识、紧凑耗时、同名消歧、两级高度分配、分组折叠及活动/全部切换；不改代理或后台进程执行逻辑，上下文占用维持在页脚状态行显示。

## 1. 意图与用户决定

现有右栏已从三行日志形态收敛为单行紧凑形态：一个状态图标加易读名称（运行及等待审批项带紧凑耗时、重名时带极短消歧后缀），每条严格一行。

以下决策均已在 2026-12-04 与 2026-12-12 拍板确认：

1. 有活动项时，分组默认展开，只展示正在活动的条目；等待审批的子代理属于需关注项，纳入默认活动视图并标为警告色。
2. 点击 `See all`，在原分组内展开全部条目，包括已完成项及 `interrupted`；`interrupted` 不进默认活动视图（三种来源均有调用方/用户已知悉且不会自动消失，避免在默认视图积存死行）。
3. `Subagents` 和 `Background Tasks` 使用相同折叠/过滤状态机；标题数字取**当前范围内总条目数**（不改用活动数，活动数通过默认视图可见行数直接读取）。
4. 仅运行中、收尾中及等待审批的活动项在名称后附加紧凑耗时（如 `45s`、`3m`、`1h2m`），从当前轮次/任务开始时间计算；不在栏内展开工具动作或模型名。
5. 用户显式手动折叠优先级高于新活动自动展开，不因每帧刷新或新代理启动重置用户选择。
6. 右栏中的子代理条目行支持鼠标点击直接进入对应子会话转录视图；后台任务条目点击暂后置，继续使用 `/tasks` 查看日志与操作。
7. 上下文占用（`used / window` 及两档阈值变色）维持在页脚状态行展示，不进入右栏。

**“结束后隐藏”指默认活动视图的过滤，不是从全部列表移除或删除记录。** 本稿替代 `2026-10-13-tui-right-rail-design.md` 中 Subagents 三行显示、Running 名称，以及对应区块只读且不可折叠的旧约定。

## 2. 方案取舍

| 方案 | 内容 | 取舍 |
| --- | --- | --- |
| A（已采纳并修订） | 单行图标 + 名称 + 活动项紧凑耗时；默认活动项（含等待审批），`See all` 显示全部；重名时按需追加短后缀 | 低噪声，无需扩行即可感知卡死信号与审批阻塞，需要时可看历史 |
| B（未选择） | 运行项再加第二行状态与工具动作 | 占行过多、挤压高度且更像工具日志 |

本次不新增为每个代理生成标题的模型请求；复用现有名称和状态信息。

## 3. 共同展示与交互

### 3.1 标题、计数和条目

- 标题为 `Subagents {n}`、`Background Tasks {n}`，右侧带可点击展开/收起箭头（`▾` / `▸`）。
- 数字有意采用**总条目数**，不是当前活动数；切换过滤或条目完成不改变总数，新增身份/任务或记录被保留上限淘汰时才改变总数。例如总共 23 个子代理、仅 1 个活动时，标题仍显示 `Subagents 23`。
- `Background Tasks` 元数据正在加载或加载失败时，标题省略数字（仅显示 `Background Tasks`），不在标题上伪造 `0` 或拿轻量活动数冒充总数，并在标题下固定展示一行 `Loading` / `Tasks unavailable`。
- 每条严格占一行，内容预算为 27 列，格式为：
  `{icon} {name}[ ({disambiguator})][ {elapsed}]`
  - 首列为单列状态图标，后接 1 个空格，再接名称；仅当同一组当前列表内存在同名（`label` 完全相同）条目时，才在名称后追加极短消歧后缀 `({disambiguator})`；唯一名称不加任何后缀。
  - 仅活动项（`pending_init` 且有开始时间、`running`、`draining`、`waiting_approval`）且存在有效开始时间时，在行尾附加紧凑耗时：
    - `< 60s`：`{s}s`（如 `0s`、`45s`）
    - `60s .. 3600s`：`{m}m`（如 `3m`）
    - `>= 3600s`：`{h}h`（整小时）或 `{h}h{m}m`（如 `1h`、`1h2m`）
    - 未来时间按 `0s` 计；开始时间缺失或无法解析时省略耗时后缀。
  - 截断优先级：先按显示列保留图标、消歧后缀与紧凑耗时，再对名称本身用 `…` 截断；若窄预算下消歧后缀加上耗时已无力容纳名称，优先保留耗时、省去消歧后缀再截断名称。
- 不显示十六进制 ID（除同名任务必需的短 `task.id` 消歧）、工具 JSON、角色标签、模型名、重复的 `running` 文案或额外 `Run` 前缀。
- 保留终端等宽布局及现有调色板；无头像、卡片套卡片或独立条目底色。

### 3.2 状态机、视图与交互

分组状态由 `(filter, expanded_override)` 控制：`filter ∈ {Active, All}`（默认 `Active`），`expanded_override ∈ {None, Some(true), Some(false)}`（默认 `None`）。实际展开判定：

`expanded = expanded_override.unwrap_or(has_active || filter == All)`

（`Background Tasks` 存在 `Loading` / `Tasks unavailable` 状态行时视同需要展示的 `has_active`）。完整转移表如下：

| 当前状态 / 事件 | `filter` | `expanded_override` | 结果展示 |
| --- | --- | --- | --- |
| 初始（有活动项） | `Active` | `None` | 展开，列活动项 + 底部 `See all` |
| 初始（无活动、有历史） | `Active` | `None` | 折叠为标题行 + `▸` |
| 点击标题/箭头（当前展开） | 保持 | `Some(false)` | 收起为标题行；**之后新活动到达也不自动展开** |
| 点击标题/箭头（当前折叠） | 保持 | `Some(true)` | 展开；若在 `Active` 且无活动项，列出 `No active subagents` / `No active tasks` + `See all` |
| 活动项全部结束（原未手动展开） | `Active` | `None` | 自动收起，保留标题与总数 |
| 活动项全部结束（此前手动展开） | `Active` | `Some(true)` | **保持展开**，列表区显示 `No active subagents` / `No active tasks` |
| 在 `All` 下活动项结束 | `All` | 保持（不强制退出 `All`） | 该行留在全部列表并原地更新为终态图标、去掉耗时 |
| 点击 `See all` | `All` | `None`（滚动归零） | 无论之前是否手动折叠，均切到全部视图并展开，底部改为 `See less` |
| 点击 `See less` | `Active` | `None`（滚动归零） | 恢复为活动驱动展开（有活动则展开，无活动则自动收起） |
| 某分组从未有条目 / 总数为零且无加载/失败态 | - | - | 不显示该分组 |

其他交互与边界规则：

- **点击与焦点**：
  - `Subagents` / `Background Tasks` 标题、箭头及 `See all` / `See less` 保留点击命中区。
  - `Subagents` 列表中实际子代理条目行可点击，点击后打开对应子代理转录视图（复用 `subagent_open_request` 路径）；占位提示行（`No active subagents`）不可点击。`Background Tasks` 条目点击暂不启用。
  - 自动展开与刷新不能每帧重置 `expanded_override` 或 `filter`；切换根会话后按新会话重建。
- **键盘与降级入口**：
  - 不抢占父输入框的输入、提交、`Ctrl+C`、`Ctrl+T` 或全局 `Tab` 行为，不新增独立右栏键盘焦点模式。
  - 键盘访问等价入口保持不变：通过 `/subagents` 或对话正文按 `Enter` 打开子代理，通过 `/tasks` 管理后台任务。
  - 当端子过窄（分栏后左栈不足 44 列）或处于 `PermissionTiny` / `SlashTiny` 布局时，右栏宽为 0，Todo 回到左栈。
- **滚动与文本安全**：全部列表超出可用高度时组内有界滚动，标题与切换链接保持可达，鼠标滚轮只在列表中滚动、不泄漏到对话或选中复制。

## 4. Subagents

- **数据源与归属**：来自当前根会话代理树视图快照（包含已卸载、可恢复及历史身份，排除 `/root`，不得用仅含驻留代理的 `list_agents` 工具替代）。即使用户钻入某个子会话视图，右栏仍展示**根会话整棵代理树**的数据，不替换为当前子会话视角。
- **默认活动态**：`pending_init`、`running` 及 `waiting_approval`（来自 `AgentSnapshot.waiting_for_approval`，即代理当前有未决权限请求等待审批）。
- **终态/非默认态**：`completed`、`errored`、`interrupted`、`shutdown` 仅出现在 `See all` 全部视图中。
- **图标与配色**：
  - 等待审批：`◆`（`WRITING` 警告色，静态符号，不在默认视图被误当成正常干活）。
  - 初始化：`◌`（`MUTED`）。
  - 运行中：单列旋转帧 `⠋⠙⠹…`（`RUNNING`）。
  - 终态与停滞：`completed` 为 `✓`（`ACCENT_SUCCESS`）、`errored` 为 `!`（`ACCENT_ERROR`）、`interrupted` 为 `∥`（`MUTED`）、`shutdown` 为 `×`（`MUTED`）。
- **名称与同名消歧**：取 `task_line` 第一行去首尾空白；为空回退 `task_name`，再回退 `canonical_path`。组内存在相同显示名称时，以 `canonical_path` 末段作短消歧后缀（若末段仍碰撞，改用去掉 `/root/` 前缀的相对路径）。
- **耗时基准**：从当前轮次开始时间 `segment_started_at` 计算；子代理等待审批行同样带耗时，且只要栏内可见带耗时的活动行，视图每秒按墙钟时间触发一次刷新。
- **稳定排序**：按规范路径各段字典序升序排列；同一代理跨多轮复跑只占一条，不重复计数。

## 5. Background Tasks

- **数据源与归属**：标题固定为 `Background Tasks`，仅包含当前绑定根会话自身的后台命令（沿用父注册表口径；跨子代理树级查看与停用仍用 `/tasks`）。进入子会话视图时右栏仍显示根会话任务。
- **活动判据与保留上限**：活动态为 `Starting`、`Running`、`Draining`（尚未完成输出收尾不能提前标为完成）；终态为成功 `Exited(0)`、错误 `Exited(!=0)/Signaled/TimedOut/WaitError`、中断 `UserStopped/ModelStopped/InterruptedOnRestart`、关闭 `SessionClosed` 及 `Unknown`。保留容量沿用 `TaskRegistry` 上限：`MAX_ACTIVE_TASKS = 32`、`MAX_UNDELIVERED_TASKS = 256`、`MAX_COMPLETED_TASKS = 64`（已投递终态按完成序号淘汰，淘汰后标题总数随之减少）。
- **稳定排序**：活动项（`Starting`/`Running`/`Draining`）排在前面，按 `task.id` 升序；终态项排在后面，按 `finished_at_ms`（缺省回退 `started_at_ms`）**降序**排列，使刚结束的任务紧跟在活动项下方、不会埋在历史中间（时间戳相同时按 `task.id` 升序）。
- **名称、同名消歧与耗时**：优先命令第一行去首尾空白，回退 `description` 与 `"Background task"`；不读大日志构建侧栏。组内名称碰撞时以 `task.id` 作消歧后缀。活动项从 `started_at_ms`（同时补入轻量 `RunningTaskSnapshot`）计算紧凑耗时。
- **加载与失败态**：异步、有界查询全部任务元数据；加载中或失败时标题隐藏数字，并在标题下固定一行 `Loading` / `Tasks unavailable`，同时保留轻量 `RunningTaskSnapshot` 补充的活动条目，不伪造零总数、不阻塞输入。

## 6. 示意

默认视图（总共 3 个子代理：1 个等待审批、1 个运行中、1 个已完成隐藏；总共 3 个后台任务：1 个运行中、2 个已结束隐藏）：

```text
│ Subagents 3             ▾
│ ◆ Inspect auth flow…  2m
│ ⠋ Sampler & Config…  45s
│ See all
│
│ Background Tasks 3      ▾
│ ⠋ cargo test --works… 1m
│ See all
```

`Subagents` 点击 `See all`（含同名消歧与 `interrupted` 可见），且未显式关闭时的效果：

```text
│ Subagents 3             ▾
│ ◆ Inspect auth flow…  2m
│ ⠋ Reviewer (a1)      45s
│ ∥ Reviewer (b2)
│ See less
```

默认视图下全部结束（`expanded_override == None`）：

```text
│ Subagents 3             ▸
│
│ Background Tasks 3      ▸
```

## 7. 约束与高度分配

- **列宽与降级**：保留总宽 30 列、内容 27 列、最小主栏宽度（左栈至少 44 列）和 `PermissionTiny` / `SlashTiny` 下右栏宽为 0 的降级约束。清理控制字符并按显示列处理中文与 emoji。
- **两级高度分配与保底规则**：当候选项总高度超过右栏可用高度时，按以下严格顺序让步，每步满足即止，**`Changes` 摘要与 `Todo` 摘要均保底不被删除**（无文件记录且无 `turn_id` 的空 `Unavailable` 状态行仍作为附属提示最先让步）：
  1. **一级列表缩容**：将已展开的活动分组（`Subagents` 与 `Background Tasks`）按**水位线均分（water-filling）**策略压缩列表可视行数，各自保底不少于 **3 条内容行**（不足 3 条时保底其全部条目；不含标题、可选状态行和 `See all`/`See less` 控件行）。
  2. **去空行**：去掉区块之间的空白分隔行。
  3. **附属空 `Unavailable` 让步**：若有无记录、无 `turn_id` 的 `Changes unavailable` 附属提示，去掉该提示。
  4. **`Changes` 徽章转 1 行摘要**：若 `Changes` 为带边框徽章（3 行），降级为 1 行无边框摘要并保底保留。
  5. **`Todo` 卡片转 1 行摘要**：若 `Todo` 为展开卡片，降级为 1 行摘要（不修改用户 `todo_hidden` 偏好）并保底保留。
  6. **二级极矮列表缩容**：若仍超高，继续对已展开的活动分组按**水位线均分**缩容至各自保底 **1 条内容行**。
  7. **整栏关闭**：极矮终端下连“1 条内容行 + 保底摘要”都放不下时，整栏关闭（宽高置 0），`Todo` 退回左栈；高度恢复后按用户当前偏好自动恢复。
- **性能与不变量**：`WaitingApproval` 与活动项存在紧凑耗时时每秒最多触发一次耗时刷新，静止时不重绘，不因日志增长重绘侧栏。

## 8. 验收要点

1. **默认视图与 `See all`**：默认仅展示活动项（含 `WaitingApproval`）并随活动结束实时移出；`interrupted` 不进默认视图，仅在 `See all` 可见；`See all` 与 `See less` 在两组之间互相独立。
2. **总数口径与加载态**：标题显示总条目数（允许大于默认可见行数）；同一代理多轮不重复计数；`Background Tasks` 在 Loading/Failed 时不显示总数，固定展示 `Loading` / `Tasks unavailable` 并继续体现轻量活动项。
3. **折叠 × 过滤状态机**：手动折叠（`expanded_override = Some(false)`）后新活动到达保持折叠；手动展开在无活动时显示 `No active ...`，活动结束后保持展开；`See all` 可重开手动折叠分组，`See less` 清除临时覆盖恢复活动驱动。
4. **等待审批与 `interrupted`**：`WaitingApproval` 子代理进入默认视图，绘制 `◆` 图标与 `WRITING` 警告色，并在 `AgentSnapshot.waiting_for_approval` 变更时实时切换；`interrupted` 绘制 `∥` 且仅出现于全部视图。
5. **紧凑耗时与定时刷新**：运行中及等待审批条目按 `45s` / `3m` / `1h` / `1h2m` 格式显示耗时，未来时间戳钳为 `0s`，缺失则省略；子代理使用 `segment_started_at`、后台任务使用 `started_at_ms`；仅存在静态 `WaitingApproval` + 耗时时 `needs_frame()` 仍为 true 并每秒刷新，全部行宽严格 ≤ 27 列。
6. **两级高度分配**：
   - 80×24 等有限高度下：先均分压缩 `Subagents` 与 `Background Tasks` 列表到每组 3 条 → 去空行 → `Changes` 转 1 行摘要 → `Todo` 转 1 行摘要 → 再压缩列表到每组 1 条 → 仍放不下才关栏；**不直接删除实有 `Changes` 摘要或 `Todo` 摘要**。
   - 高度回升后自动恢复原块与块间空行，不改写 `todo_hidden`。
7. **子代理行点击跳转与同名消歧**：点击子代理实际条目行设置跳转目标并打开子会话视图，点击占位提示行无动作；同组名称碰撞时追加极短后缀（非重叠名称不加），且后缀与耗时在截断前预留列宽不被裁掉。
8. **排序、归属与上限**：`Background Tasks` 列表活动项按 `id` 升序在前、终态项按完成时间倒序在后；打开子会话视图时右栏保持根会话数据且 `Subagents` 显示整棵非根代理树；`TaskRegistry` 遵循 32/256/64 上限并在淘汰后更新总数。
9. **兼容与降级**：`PermissionTiny` / `SlashTiny` 及窄终端下右栏宽为 0；上下文占用维持在页脚显示；鼠标/滚轮、复制、输入与 `/subagents`、`/tasks`、`Enter` 键盘路径保持正常。
