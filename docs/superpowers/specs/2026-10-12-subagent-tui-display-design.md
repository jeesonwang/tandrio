# 子代理 TUI 显示

- 初稿 2026-10-12，更新 2026-12-18
- 范围为交互式 TUI 的父转录、回信、等待、失败详情和子转录入口。
- 工具参数、返回值和消息交付遵循 [MultiAgent V2 设计](2026-11-18-multiagent-v2-design.md)。命令、焦点和输入路由见 [子代理列表、子会话交互与代理角色目录](2026-12-07-tui-agents-and-subagents-design.md)。

## 1. 目标

父转录为每个子代理保留一条任务行，在派发位置就地更新。用户可以从这一行判断谁在工作、正在做什么、花了多久，也可以展开已收到的回信或进入子转录。回信、临时等待和调用失败各有独立的显示规则。

模型继续收到原有的结构化结果。父转录不展示这五个工具的通用工具卡、原始工具名、参数 JSON 或内部会话 ID。此设计不改变 headless 的 stderr 生命周期和 stdout 最终文本。

## 2. 父转录

### 2.1 任务行与动效

标题直接取现有 `task_name`，例如 `/root/reviewer-tests` 显示为 `Agent "reviewer-tests"`。保留名称中的连字符和下划线。`spawn_agent` 不新增 `description` 参数。任务指令、角色名和回信正文均不作为标题。

```text
⠋ Agent "reviewer-correctness" running · 32s  · Read src/main.rs
⠹ Agent "reviewer-tests" running · 28s  · Run cargo test  · steer
⠴ Agent "reviewer-architecture" running · 26s  · Search AgentPath
```

| 快照状态 | 父转录状态词 | 行首与默认颜色 |
| --- | --- | --- |
| `PendingInit` | `starting` | 蓝色静态 `◇` |
| `Running` | `running` | 蓝色旋转点阵 |
| `Completed` | `finished` | 绿色静态 `◈` |
| `Errored` | `failed` | 红色静态 `◈` |
| `Interrupted` | `interrupted` | 灰色静态 `◇` |
| `Shutdown` | `shutdown` | 红色静态 `◈` |

- **点阵动画**按 `⠋ ⠙ ⠹ ⠸ ⠼ ⠴ ⠦ ⠧ ⠇ ⠏` 循环，每 100 ms 一帧，并行任务错开起始帧。只刷新可见且正在运行的任务行。图标占一列，动画不移动选中项或滚动位置。离开运行态立即停止动画。
- **任务行**从左到右依次显示图标、`Agent "任务名"`、状态、耗时、最近动作和投递方式。标题和状态用主文字色，耗时和投递方式用淡色。缺失字段连同分隔点一起省略。相邻任务连续排列，每行不换行。窄屏优先保留状态和任务名，长名称从中间截断。若完整格式留给长名称的空间不足 6 列，省去 `Agent` 和引号，优先保留名称末尾，例如 `◇ …cture interrupted`。
- **每轮独立计时**，运行中实时更新。结束后冻结耗时并随快照保存为 `segment_elapsed_ms`。显示格式如 `<1s`、`32s`、`7m 26s`、`1h 02m 03s`。旧记录缺少可靠耗时就省略该字段，禁止用打开会话的时间减去历史开始时间。
- **最近动作**只展示本轮最近一次已开始的工具短标签和目标摘要，如 `Read src/auth.rs`。多行摘要只取第一行。结束后清除动作和投递方式。子代理的思考、流式正文和工具输出留在子转录中。

### 2.2 五个协调工具

| 工具 | 调用中 | 调用结束后的父转录 |
| --- | --- | --- |
| `spawn_agent` | 按调用顺序预留位置，后续父输出排在其后 | 受理后在原位显示任务行。状态取最新快照，先完成的任务也保留原派发顺序 |
| `send_agent_message` | 不显示独立发送卡片 | 在已有任务行上按投递模式更新，见下表。收到回信时按第 2.3 节独立展示 |
| `wait_agent` | 临时显示 `◆ Waiting for agents`，表示调用方等待代理活动 | 正常返回或超时后就地移除。输入打断或取消等待时保留 `◆ Wait interrupted`。等待结束不改变子代理状态 |
| `interrupt_agent` | 保留目标当前状态 | 不新增记录。收到实际中断状态后，原行变为 `◇ Agent "reviewer-tests" interrupted · 32s`，仍可进入子转录。目标已空闲时不改写已有终态 |
| `list_agents` | 静默查询 | 不新增转录行，不自动打开列表。用户可从右栏或 `/subagents` 查看实例 |

输入框上方的状态栏在准备和执行期间显示以下动作，保留原有的计时和停止提示。子代理调用这五个工具时，父转录的最近动作、子转录顶栏和 `/subagents` 列表沿用同一文案，省去末尾的省略号。

| 工具 | 状态栏示例 |
| --- | --- |
| `spawn_agent` | `Starting agent "reviewer-tests"…` |
| `send_agent_message` | `Sending message to "reviewer-tests"…` |
| `wait_agent` | `Waiting for agents…` |
| `interrupt_agent` | `Interrupting agent "reviewer-tests"…` |
| `list_agents` | `Listing agents…` |

仅从结构化摘要的 `task_name` 或 `target` 提取有效任务名。参数还在生成、目标缺失或无法安全显示时只显示动作，例如 `Sending message…`。这些位置均不显示原始工具名、参数 JSON、内部 ID 或消息正文。

`send_agent_message` 的回执只确认投递。何时进入新一轮由目标代理的状态更新决定。

| 模式 | 目标正在运行 | 目标空闲 |
| --- | --- | --- |
| `steer` | 追加到当前轮，行尾标记 `· steer`，保留本轮计时 | 确认新一轮启动后原行变为 `running`，重新计时 |
| `queue` | 行尾标记 `· queue`，当前轮继续运行，下一轮接手时重新计时 | 确认新一轮启动后更新原行 |
| `note` | 仅投递消息，保留目标状态，不添加投递标记 | 保持空闲，不唤醒目标 |

等待行与任何单个子代理都没有绑定关系，按 Enter 不打开子转录。多次正常等待或超时不留下 `Wait finished`、`Wait timed out` 记录。调用本身报错时按第 2.4 节处理。

### 2.3 收到回信

收件会话确认保存消息后，非空的回合结果在对应任务行上方显示为独立的折叠行。普通来信在收到的位置显示。发送方使用去掉 `/root/` 前缀的路径，例如 `@build/recovery`。同一个 `message_id` 只显示一次。没有正文时不生成空回信，也不根据任务完成状态或等待摘要构造回信。

默认折叠。只有选中回信且宽度足够时，才显示 `· Enter expand` 或 `· Enter collapse`。展开后用 Markdown 渲染收到的正文，已截断的消息保留 `[truncated]` 标记。

```text
› Message from @reviewer-tests · Enter expand
◈ Agent "reviewer-tests" finished · 7m 26s
```

按 Enter 展开后的同一组记录如下。

```text
⌄ Message from @reviewer-tests · Enter collapse
  │ 已完成测试覆盖率审核，发现两个问题。
  │
  │ 1. 缺少异常退出的测试
  │ 2. 缺少并发取消的测试
◈ Agent "reviewer-tests" finished · 7m 26s
```

### 2.4 调用失败

五个工具调用失败时都在调用位置保留一条失败记录，图标和 `failed` 使用错误色。派发未获受理时不创建运行中的任务行。向已有代理发送消息、请求中断或查询失败时，目标任务行保留实际状态。子代理执行本身出错则直接更新任务行，停止动画并保留本轮耗时。

```text
◈ Agent "review--tests" failed · task name rejected
◈ Agent "reviewer-architecture" failed · not resumable
◈ Agent wait failed · session closed
◈ Agent failed · capacity exceeded
```

- 能识别目标时显示任务名。无目标的等待失败使用 `Agent wait failed`，其他无目标失败使用 `Agent failed`。不用 `Spawn`、`Message`、`Interrupt`、`List agents` 等通用工具标题。
- 默认给简短原因留出空间，必要时缩短任务名。极窄时优先保留任务名末尾和 `failed`。只要有原因，选中后按 Enter 就能展开或收起完整原因，包括单行短错误。调整窗口大小、打开侧栏或恢复历史后仍可展开。`NotResumable` 摘要写作 `not resumable`。避免展示原始 JSON、密钥和配置正文。
- `Persistence` 错误保留具体校验规则或 I/O 错误及涉及的本地路径。模型收到的工具结果、`tracing::warn!` 日志和界面摘要使用同一份具体原因。摘要按列宽截断时，展开详情可查看完整原因。

### 2.5 交互与历史恢复

| 焦点或选中项 | Enter 行为 |
| --- | --- |
| 输入框 | 按当前会话的输入规则提交，不触发转录行操作 |
| 任务行 | 打开对应子转录，见第 4 节 |
| 回信或带详情的失败行 | 展开或收起正文，不进入子会话 |
| 等待行 | 不打开子转录，不展开正文 |

按 Tab 从输入框进入转录区，用 ↑/↓ 选择。首次单击选中，再次点击已选中的行执行对应操作。←/→ 不打开子转录。`Ctrl+O` 保留原有的输入投递行为。

历史恢复时按代理身份合并任务行，优先放在原 `spawn_agent` 调用处。派发记录已压缩时，用该代理最近一条可用的回合结果定位。以最新快照更新状态，回信仍独立折叠。反复重载不重复插入任务行或回信，也不恢复已经结束的正常等待或超时行。

### 2.6 并行审核示例

两个代理已回复，第三个仍在工作，父代理正在等待。

```text
› Message from @reviewer-correctness
◈ Agent "reviewer-correctness" finished · 2m 36s
› Message from @reviewer-tests
◈ Agent "reviewer-tests" finished · 3m 12s
⠹ Agent "reviewer-architecture" running · 3m 45s  · Read manager.rs
◆ Waiting for agents
```

最后一条结果送达、等待正常返回后，前两组保持原位，第三组显示回信和终态。

```text
› Message from @reviewer-correctness
◈ Agent "reviewer-correctness" finished · 2m 36s
› Message from @reviewer-tests
◈ Agent "reviewer-tests" finished · 3m 12s
› Message from @reviewer-architecture
◈ Agent "reviewer-architecture" finished · 4m 08s
```

## 3. 实例列表与角色目录

`/subagents` 打开当前代理树的实例列表，`/agents` 浏览可用角色。模型调用 `list_agents` 不触发这两个面板。命令分工与导航细节见[列表与角色目录规范](2026-12-07-tui-agents-and-subagents-design.md)。

`Subagents` 列表每个已登记的子代理占一行，按树展示路径、角色、状态、任务摘要和驻留或恢复信息。保留最近动作、具体恢复失败原因或 `resident` 标记，优先展示最近动作，其次是恢复原因。不得展示密钥或原始配置正文。

空列表显示 `No subagents`。↑/↓、`j` / `k` 或翻页键移动高亮，Enter 关闭列表并进入子转录，Esc 关闭列表。列表高亮不触发投递、中断或关闭操作。

## 4. 子转录

### 4.1 打开和返回

从任务行或 `/subagents` 进入子转录。顶栏显示去掉 `/root/` 前缀的代理路径、状态和可用的耗时。窄屏优先保留任务名和状态。

```text
reviewer-tests · finished · 7m 26s
```

滚动区展示子会话自己的用户任务、思考、工具卡和助手正文。驻留时实时更新，已卸载时从会话文件回放。用户明确发送消息且重载成功后，原地切换到实时视图。文件不存在、还没写出或路径不能安全打开时，滚动区显示以下提示。

```text
No transcript
```

Esc 优先关闭前景面板或补全卡。没有前景面板时按代理树逐层返回，恢复上层转录的滚动位置和对应任务行的选中状态。从列表进入时，列表已经关闭，上层没有对应任务行也可以正常返回。

### 4.2 输入和权限

子转录的输入区标明当前子代理。向正在运行的子代理提交消息时使用 `steer`，空闲时开启新一轮。Ctrl+C 中断当前子代理的活动回合，取消尚未投递的 `queue` 和 `steer`，逐条通知发起者。返回父会话后恢复父输入和队列。具体按键优先级见[子会话交互规范](2026-12-07-tui-agents-and-subagents-design.md)。

子代理的权限询问继续使用父权限卡，覆盖在子转录上方。回答后回到子转录。父回合结束不清除仍有效的子权限卡。

### 4.3 记录从哪里来

管理器订阅子会话事件，TUI 在驻留期间通过只读镜像跟随更新。镜像不能把子文本、子回合结束或子用量发成父会话的 `TextDelta`、`TurnEnded` 或 `Usage`。

子代理卸载时，未打开的子转录丢弃镜像，下次打开时从会话文件回放。已打开的子转录保留现有内容，停止追加，不重复读取文件。

回放不跟随符号链接。从 `subagents` 目录到会话文件的每一级都不能是符号链接，包括目录本身和文件本身。检查不延伸到该目录以上的祖先，包括 macOS 的 `/var` 和 `/tmp`。文件缺失或损坏时显示 `No transcript`，父画面保持可用。

快照向 TUI 提供本轮开始时间、已保存的终态耗时和最近动作。新一轮受理时重置计时并清空上一轮的动作。回信的展开或收起不影响任务状态。

## 5. 明确不做

- 不把父 TUI 换成子代理的整页会话，不用 `Alt+Left` 或 `Alt+Right` 在会话之间循环。
- 不在任务行或回信行增加关闭代理或发送消息的快捷操作。
- 任务行不展示子代理的类型、persona 或模型。
- 不因打开或关闭子转录而唤醒父模型，也不自动开始新的父回合。
- 不改变 headless 的输出。

## 6. 验收场景

使用固定宽度的 TUI 测试缓冲区，分别检查普通窗口和带侧栏的窄窗口。颜色按当前主题的状态色验证。

| 场景 | 预期结果 |
| --- | --- |
| 并行派发，回执乱序 | 按调用顺序保留任务行，每个身份一行。标题只取 `task_name`，工具参数不含 `description`，父转录不出现原始调用或长提示词 |
| 运行与终态 | 十帧点阵每 100 ms 切换，并行任务错开。动作摘要只取首行。终态图标、颜色和状态词符合第 2.1 节，动作与投递标记消失 |
| 发送 `steer`、`queue`、`note` | 前两种按第 2.2 节显示标记，只有新一轮开始时重置耗时。给空闲代理发送 `note` 不改变其状态 |
| 回信与去重 | 相同消息重复到达或重载时只出现一次。默认折叠，选中时按可用宽度显示提示。Enter 展开 Markdown，再按收起。父助手文本不含子代理正文 |
| 等待正常返回、超时、被打断 | 前两种移除临时行，打断保留 `Wait interrupted`。等待行不能打开子转录，超时不把子代理标为失败 |
| 中断目标 | 受理请求不新增卡片，实际中断后原行冻结耗时并显示灰色 `◇`。仍可进入该子转录 |
| 查询列表 | `list_agents` 成功时不增加转录行、不打开面板。`/subagents` 打开实例列表，空列表显示 `No subagents`，`/agents` 打开角色目录 |
| 五种调用失败 | 失败留在调用处，摘要和展开详情符合第 2.4 节。校验、权限和持久化错误可辨认。失败的协调调用不覆盖目标任务状态 |
| 进入和返回子转录 | Enter 打开任务对应的子转录，输入定向到当前子代理。Esc 返回上层并恢复选中项。未驻留时从文件回放，缺失文件显示 `No transcript` |
| 历史恢复 | 已保存的 `446250` ms 显示为 `7m 26s`。只有开始时间的旧中断记录在数日后重开仍省略耗时。压缩或重连不重复展示任务、回信或等待结果 |
