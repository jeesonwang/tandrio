# TUI Run 标题与状态菱形设计

日期：2026-09-10  
状态：已审核，待实现

范围：nanobuild TUI 中 `bash` 工具卡的展示动词、状态菱形，以及所有展开工具左轨的颜色。  
参考：Grok Build execute 单卡 Label 风格（`Run` + 状态色菱形）；Recap 中性暗色左轨。  
取代：`2026-09-03-tool-frame-rendering-design.md` 中「完成态轨道紫色、运行态蓝波纹、失败态红色」；该文档示例里的 `◆ Bash`。  
修订：`2026-09-08-tui-activity-group-design.md` 中 Bash 单卡标题的文字状态后缀约定——bash 改为由菱形承载状态，不再写 ` running` / ` failed`。活动组、只读行开合符、Edit / Search / List 后缀不受影响。

## 背景

当前 TUI 把 `bash` 画成 `◆ Bash  <摘要>`。未选中标题整行 `DIM`；运行和失败靠文字后缀 ` running` / ` failed` 以及按状态上色的左轨。成功左轨是紫色 `BRANCH`，成功标题不写绿色 `ok`。

Grok Build 的 execute 单卡动词是固定的 `Run`（不是 `Running` / `Ran`；时态只用在命令组头）。菱形随状态变色。Nanobuild 的 bash 会打断活动组，不会出现命令组头，因此单卡一律 `Run`。左轨不跟 Grok execute 的绿/品红/红，统一做成 Recap 那种静态暗色，状态只留在 bash 菱形上。

## 目标

1. 展示动词：`bash` → `Run`。内部工具名、协议、权限规则仍是 `bash`。
2. 只有 bash 单卡的 `◆` 按 `ToolStatus` 上色，且不依赖选中。
3. bash 标题去掉 ` running` / ` failed`。
4. 所有展开工具左轨改为静态 `FRAME` `#343048`；折叠无轨。2026-09-22 起单条展开的 Read，以及活动组里展开的工具，也使用这条左轨。活动组头、折叠成员和 Thought 仍然无轨。2026-09-23：左轨从 `DIM` `#6A6A6A` 改成 Grok Oscura `selection_border`，与 User / Assistant 选中框同一颜色。
5. 权限卡、复制等所有走 `tool_label` 的表面一起变成 `Run`。

## 非目标

- 不实现 `Running` / `Ran` 时态。
- 不增加 Label / Shell 标题配置；不把标题改成 `$ command`。展开正文仍按现有 execute renderer 画 `$ command`。
- 不给 Edit / Search / List / Thought / 活动组的菱形按状态上色。
- 不去掉其它工具的 ` running` / ` failed` 后缀，也不改它们的窄屏 `!` / `~`。
- 不把 bash 收进活动组，不改分组打断规则。
- 不改 `TranscriptEntry`、工具执行、session 事件、输出预算。
- 不给成功标题加绿色 `ok` 字样。
- 不把选中 bash 的菱形改回 `FG`；选中高亮只靠行背景。

## 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 动词 | 一律 `Run` | 对齐 Grok execute 单卡；bash 不成组，没有 `Running N commands` |
| 标题风格 | 固定 `◆ Run  …`，无 `$`/`Run` 开关 | 展开后已有 `$ command` 正文；不做 appearance 配置 |
| 状态载体 | 仅 bash 菱形 | 扫读成败；成功仍不加 `ok` |
| 运行动画 | 现有蓝色亮度波纹，未选中也作用在菱形上 | 不是终端闪烁，也不是 Grok 品红 |
| 文字后缀 | bash 去掉；其它工具保留 | 菱形已表达 bash 状态，避免重复 |
| 左轨 | 全部展开轨静态 `FRAME` `#343048` | 轨只做分组边框；比 `DIM` 淡，对齐 Grok 选中框 |
| 选中 | 菱形保持状态色 | 行背景承担选中；状态不被 `FG` 盖掉 |
| 实现 | 绘制层最小改动 | 不新增 span role，不搬 Grok execute 整块 |

## 用户可见行为

展开：

```text
◆ Run  cargo test -p nanobuild --lib
│  $ cargo test -p nanobuild --lib
│
│  running 12 tests
```

折叠：只有标题行，无左轨。

有模型描述时标题用描述，命令仍在展开正文的 `$` 行（现有 `split_tool_header` / execute renderer，不改结构）。

### bash 菱形

| 状态 | 菱形 | 标题其余部分 |
| --- | --- | --- |
| `Ok` | 基色 `ACCENT_SUCCESS`（Grok Oscura `#50B48C`）。**展开**（bash 默认）或选中：满色。**折叠且未选中**：按 Grok `dim_accent=0.5` 与 `#030304` 混合（`#2A5C48`） | **展开**或选中：动词 `FG` + bold，摘要 `FG`。**折叠且未选中**：`MUTED` `#81868F` |
| `Running` | 蓝色亮度波纹（`RUNNING` `#79C0FF`，现有 `running_wave_color`） | 同上；无 ` running` |
| `Failed` | 基色 `ACCENT_ERROR`（Grok Oscura `#DC5A64`）。**展开**或选中：满色。**折叠且未选中**：50% 混向 `#030304`（`#702F34`） | 同上；无 ` failed` |

bash **默认展开**，不改成 Grok / Codex 的折叠默认。展开正文（`$` 行之外的命令输出）用次要色 `TOOL_OUTPUT`（`#8A8A8A`），对齐 Codex 把 stdout 画成 DIM；标题保持主色。运行蓝菱形未选中不减半（走波纹）。Edit / Search 的 ` failed` 后缀、系统错误和状态行仍用 `FAILED`（`#F85149`）。

权限等待中的 transcript bash 仍是 `Running`，蓝波纹。拒绝、取消、非零退出都是 `Failed`，红菱形。

bash 单卡保持 `◆`，选中也不换成 `›` / `⌄`。

### 左轨

| 情况 | 轨 |
| --- | --- |
| 折叠任意工具 | 无 |
| 单条 Read | 展开有 `│` 静态 `FRAME` `#343048`；折叠无。展开的单卡（含 List / Search / Write）未选中时标题保持亮；折叠且未选中整行 `MUTED` |
| 活动组头 / 折叠成员 / Thought | 无 |
| 组内展开的 Read / List / Search | `│` 静态 `FRAME` `#343048`；标题与单卡展开相同。折叠后整行 `MUTED`、无轨 |
| 其余展开工具（含 bash / Edit，以及单卡展开的 Search / List；Thought 本来无轨） | `│` 静态 `FRAME` `#343048`，不随状态变色、不波动 |

2026-09-22：单条 Read 并入「其余展开工具」的左轨，并与展开的 Edit 一样在未选中时保持亮标题。组内展开的 Read / List / Search 同样保持亮标题并使用这条左轨。组头、折叠成员和 Thought 不在此列。

### 其它表面

| 表面 | 行为 |
| --- | --- |
| 权限卡标题 | `tool_label` → `Run`；确认框本身不画状态菱形 |
| 复制 | 跳过 `◆` 和 `│`；可见标题为 `Run  …`，不含状态词 |
| 状态行 | 现有 `Running {subject}…` / `Writing command…` 不改 |
| Edit / Search / List | 动词、菱形、` running` / ` failed`、窄屏 `!` / `~` 均不改 |
| 窄屏 bash | 不再为状态后缀留列；多出的列给命令 / 描述。bash 不用 `!` / `~` 代替菱形 |

## 架构

只改 TUI 绘制。内部名 `bash`、`ToolStatus`、默认开合（bash 仍默认展开）不变。

### 标签

`tool_label("bash")` 返回 `"Run"`。标题、权限卡、复制和测试夹具凡是展示名都走这里，不要在绘制处写死 `"Bash"`。

### 菱形

`HeaderPresentation` 增加 `status_diamond: bool`。`annotate_card_lines` 在 `name == "bash"` 时为 true，其余工具、Thought、活动组、skill 用户卡为 false。

`compose_header_style` 在把未选中标题打成 `MUTED`、把选中 `ToolIndicator` 打成 `FG` 之前，若 `status_diamond && role == ToolIndicator`，按该行 `LineStyle::ToolHeader(status)` 上色：

- `Ok` → 展开或选中 `ACCENT_SUCCESS`（`#50B48C`）；折叠未选中 50% 混向 `#030304`
- `Failed` → 展开或选中 `ACCENT_ERROR`（`#DC5A64`）；折叠未选中 50% 混向 `#030304`
- `Running` → 占位 `RUNNING`；真正波纹在 `paint_entry_line` 用 `running_wave_color(animation_tick)` 覆盖

`paint_entry_line` 的波纹条件改为：

- 标题状态为 `Running`，且
- `selected || header.status_diamond`

波纹仍只作用在 `ToolIndicator` 和已有的 `ToolRunning` 后缀上。这样 bash 未选中也会波纹；其它工具未选中行为不变。

bash 标题组装（`painted_tool_status_header` / `status_suffix_span` 的 bash 路径）不附加 ` running` / ` failed`。列宽预算不再减去后缀。其它工具继续调用现有后缀。

### 左轨

`apply_tool_frame` 给 `│` 固定 `FRAME` `#343048`，忽略 `ToolFrame::Rail.status` 和 `animation_tick`。`Rail.status` 字段可暂留，避免无关重构；不得再用于着色。

### 绘制顺序

1. 保留其它工具的 `ToolFailed` / `ToolRunning` 后缀色。
2. bash `ToolIndicator` 按状态上色（运行再套波纹）。
3. 展开组头常亮、选中语义色。
4. 未选中普通标题片段 `MUTED`（不得盖掉步骤 2 的菱形）。

## 边界

- 取消或拒绝权限的 bash：`Failed`，红菱形，标题无 `failed`；正文仍按现有失败 / 未执行展示。
- 成功非零退出已是 `Failed`，同样红菱形。
- 无描述、无输出：标题 `◆ Run  <command>`；展开不编造占位正文（现有行为）。
- 多条同时运行的 bash 共用 `animation_tick`，各自菱形波纹。
- 用户选中运行中的 bash：菱形继续波纹，不切 `FG`。
- 宽度 0 / 1：现有截断与轨优先一列的规则仍适用；bash 只是没有后缀可抢列。

## 测试要求

动态场景按事件顺序构建。至少覆盖：

1. 运行 / 成功 / 失败 bash 标题含 `Run`，不含 `Bash`，不含 `running` / `failed` / `ok`。
2. **展开**未选中成功菱形为满色 `#50B48C`、失败菱形为满色 `#DC5A64`；**折叠**未选中成功菱形为 `#2A5C48`、失败菱形为 `#702F34`，都不是 `DIM`。未选中运行菱形随 tick 在波纹范围内变化（与现有 `running_wave_color` 一致），不固定 `DIM`，也不减半。展开未选中标题为 `FG`，折叠未选中标题为 `MUTED`。命令输出 Plain 为 `TOOL_OUTPUT`。
3. 选中成功菱形为满色 `#50B48C`；选中失败为满色 `#DC5A64`；选中运行仍是状态色，不是 `FG`。
4. 展开 bash / Edit 等带轨卡片的 `│` 为 `FRAME` `#343048`；运行和失败也不把轨画成蓝波纹或红。折叠 bash 无轨。
5. 单条展开 Read 和组内展开的工具有静态 `FRAME` 左轨，折叠无轨，展开未选中标题为亮、折叠未选中标题为 `MUTED`；活动组头、折叠成员和 Thought 无轨。
6. Edit / Search 成功无状态词、失败仍以 `failed` 结尾、运行仍以 `running` 结尾；折叠且未选中的菱形为 `MUTED`，展开未选中的菱形为 `FG`。
7. 权限卡可见 `Run`；复制文本含 `Run`、不含 `◆`、不含 `│`、不含 `Bash`。
8. 现有 bash 命令 / 输出 / 截断 / 默认展开 / 手动折叠保持的测试更新文案后仍通过。

## 验收标准

1. 屏幕上的 bash 工具卡标题为 `◆ Run  …`，权限卡和复制一致。
2. 仅 bash 菱形表达成功绿、运行蓝波纹、失败红；未选中和选中都成立。
3. bash 标题没有 `running` / `failed` / `ok`。
4. 所有展开左轨为静态 `FRAME` `#343048`，含单条展开的 Read 和组内展开的工具；活动组头、折叠成员和 Thought 仍然无轨。
5. Edit / Search / List / Thought / 活动组的符号、后缀和开合行为保持 `2026-09-08-tui-activity-group-design.md` 的既有约定。
6. 不改工具协议与执行路径。
