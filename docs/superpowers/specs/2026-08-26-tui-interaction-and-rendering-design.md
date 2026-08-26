# TUI 交互与渲染增强

日期：2026-08-26
状态：已确认，待实施
范围：在现有全屏轻量 TUI 上补齐操作生命周期、独立卡片、可交互 transcript 块、Markdown 混合样式和长会话导航。
扩展：`2026-08-23-session-tui-design.md`。本文与旧设计冲突时，以本文为准。

## 1. 目标与非目标

### 目标

1. 所有可能让用户等待的会话操作都有准确、持续、可动画的状态，不再靠 TUI 推测，也不阻塞主事件循环。
2. 权限确认和斜杠命令使用独立卡片，重要内容与操作键始终可见。
3. 工具调用和思考过程成为可选择、可折叠、可展开、可复制的 transcript 块。
4. Assistant Markdown 在同一可视行内保留混合样式，且只有链接使用下划线。
5. 用户离开底部后能看到新输出提示，并能按页、按回合和按可交互块导航。

### 非目标

- 不做工具、思考或 Assistant 消息的全屏查看器。
- 不移植 Grok Build 的多 pane、子代理、媒体、任务面板或完整 pager 架构。
- 不增加鼠标打开链接、图片、表格、语法高亮或 Markdown 编辑能力。
- 不改变 `-p` 无头模式的输出协议。
- 不在本次增加队列查看、编辑、删除或重排界面。
- 不把完整工具结果复制进 UI 事件；复制以 TUI 已缓存的有界预览为边界。

## 2. 总体方案

采用现有架构上的轻量扩展，不复制 Grok Build 的完整 `ScrollbackState`：

- `nanobuild-shell` 只提供 actor 实际掌握的操作事件和现有采样、工具事件。
- `session_ui` 负责把 `/resume`、`/clear` 等 UI 编排操作转换为显式 view 状态，并确保等待过程仍在 `tokio::select!` 内并发推进。
- `TranscriptModel` 管理稳定条目 ID、内容、完成状态和默认折叠状态，不管理终端坐标。
- `TuiView` 管理焦点、选择、滚动锚点、卡片、鼠标命中区、短暂提示和实际绘制。
- Markdown 解析器输出带样式 span；包装器在按显示宽度折行时保留每个 span 的样式。

核心原则：actor 状态、UI 编排状态、transcript 内容状态和终端布局状态分开建模，禁止由画面文本反推业务状态。

## 3. 操作状态生命周期

### 3.1 操作类型与事件

actor 能观察的操作使用 shell 事件：

```rust
pub enum SessionOperation {
    Compacting,
    Rewinding,
}

pub enum SessionEvent {
    // existing variants...
    OperationStarted { operation: SessionOperation },
    OperationFinished { operation: SessionOperation },
}
```

- 手动 compact、自动 compact 和 rewind 在真正开始工作前发送 `OperationStarted`。
- 成功、失败或取消的所有终止路径都发送一次匹配的 `OperationFinished`。
- `OperationFinished` 只收口状态；现有 oneshot 结果和 System 成功、失败文案继续承担业务结果。
- headless 消费者允许忽略这两个展示事件。

UI 自己掌握的操作不伪造 shell 事件，使用同一状态 reducer 的 view 入口：

```rust
pub enum UiOperation {
    LoadingSession,
    ClearingSession,
}

trait SessionView {
    fn set_ui_operation(&mut self, operation: Option<UiOperation>);
}
```

`NullView` 为空实现。`TuiView` 将 shell operation 与 UI operation 归一成 `TurnStatus` 的 operation 状态。

### 3.2 非阻塞会话替换

当前 `/resume` 和 `/clear` 会在输入处理分支内等待 `new_session`。实施后：

1. 输入处理只校验 busy 状态、设置 `UiOperation`，并创建一个保存在协调循环状态中的会话替换 future。
2. 主 `tokio::select!` 增加该 future 的完成分支；等待期间 tick、键盘、resize、权限和 session event 继续被消费。
3. 操作期间允许编辑输入草稿，但 Enter 不发送 prompt，改为显示短暂的 `session operation in progress` 提示。
4. 新会话创建成功后再关闭旧 handle、替换 event receiver、回放 items、刷新 header/usage/queue，并清除 operation。
5. 创建失败时保留旧会话，清除 operation，显示现有 System error。
6. `LoadingSession` 和 `ClearingSession` 本次视为不可取消；状态行不显示 stop 提示。模型回合、compact、rewind 和 cancelling 仍使用现有 Ctrl-C 语义。

这样既避免 TUI 停帧，也避免中途取消导致已创建的新 actor 泄漏。

### 3.3 状态优先级与文案

从高到低：

1. 权限等待：`Waiting for approval…`
2. 取消：`Cancelling…`
3. UI/shell operation：`Loading session…`、`Clearing session…`、`Compacting…`、`Rewinding…`
4. 运行工具：`Running {subject}…`
5. 模型活动：`Waiting for response…`、`Thinking…`、`Responding…`、`Writing edit…` 等

状态行左侧继续使用按状态着色的 Braille spinner；权限等待继续使用脉冲菱形。右侧：

- 显示整个 turn 或 operation 的耗时，而不是只显示当前 phase 的耗时。
- 有有效 `Usage` 时显示当前上下文 token，例如 `⇣158K`；不把它描述为精确的单回合 token。
- 可取消状态显示 `Ctrl+C stop`；不可取消的 load/clear 不显示。
- 终端太窄时依次丢弃 stop 提示、token、总耗时，左侧状态文案做显示宽度截断；spinner 永远保留。
- 空闲且没有 toast、新输出提示或卡片时，状态区域高度为零。

## 4. 独立卡片

### 4.1 共用布局，不共用业务状态

新增轻量 `CardLayout`/`CardLine` 渲染辅助，只负责：

- 带标题的边框；
- 按显示宽度包装；
- 固定 header/footer，滚动 body；
- 窄、高度不足时的降级；
- 记录可点击行的 `Rect`。

权限卡、斜杠卡分别持有自己的状态和按键处理。不存在通用 modal 栈，也不让一个卡片的选择索引泄漏到另一个卡片。

### 4.2 权限卡

示意：

```text
╭ Permission required ─────────────────────╮
│ Bash                                     │
│ cargo test --workspace                   │
│                                          │
│ [y] Allow once  [a] This session [n] Deny│
╰──────────────────────────────────────────╯
```

行为：

- title 固定为 `Permission required`。
- 第一行显示友好的工具 label，body 显示完整 permission summary。
- body 最多 8 个可视行；超过时保留完整文本并允许 PageUp/PageDown、鼠标滚轮滚动卡片 body。
- footer 操作行始终保留，不随 body 滚动；高度不足时优先裁掉 body，禁止裁掉 footer。
- `y/a/n` 继续直接提交现有 `InputEvent::Line`，无需 Enter。
- Enter、普通字符、粘贴不进入输入框。Ctrl-C 继续走现有拒绝并取消 turn 的路径。
- 卡片打开时斜杠卡隐藏；权限结束时 body scroll 清零。
- permission summary 仍保留在对应 Tool transcript 条目中，卡片不是唯一审计记录。

### 4.3 斜杠命令卡

示意：

```text
╭ Commands ────────────────────────────────╮
│ › /compact       compact conversation   │
│   /rewind        rewind history         │
╰──────────────────────────────────────────╯
```

行为：

- title 固定为 `Commands`。
- 最多 8 个可视命令行，命令列与说明列按显示宽度布局；窄终端先截断说明。
- Up/Down 移动选择；Tab 用所选命令补全；Enter 提交所选命令；Esc 关闭卡片但保留 buffer。
- 鼠标滚轮移动选择，点击行只选择，双击或点击后 Enter 执行；单击不得直接执行破坏性命令。
- 继续使用现有前缀匹配和命令集合，不在本次增加 fuzzy search。

## 5. 可交互 transcript 块

### 5.1 稳定 ID 与条目状态

`TranscriptModel` 为每个条目分配单调递增的 `EntryId`。会话回放或 clear 可重建 ID，但一次 view 生命周期内 ID 不复用。

思考条目扩展为：

```rust
Thought {
    id: EntryId,
    text: String,
    duration: Option<Duration>,
    live: bool,
    collapsed: bool,
}
```

- `ReasoningDelta.text` 追加到当前 live Thought；不再丢弃推理正文。
- live Thought 默认折叠，header 为 `◆ Thinking…`，用户可以在运行中展开。
- Thought 收口后默认折叠，header 必须为 `◆ Thought: 3.2s`；没有时长时为 `◆ Thought`。
- 展开时 header 下方显示完整已缓存思考文本。
- 历史 `ConversationItem::Reasoning` 回放为完成且默认折叠的 Thought。

工具条目增加 `id` 与 `collapsed`：

- 运行工具默认展开，展示最近最多 8 个可视输出行。
- 工具完成后保留当时的展开/折叠选择，不自动收起。
- 回放工具默认展开，并沿用当前有界 preview 规则。
- 折叠时只显示 header；展开时显示 header、截断提示和预览行。
- Tool/Thought 以外的条目本次不可选择、不可折叠。

### 5.2 焦点与键盘

```rust
enum Focus {
    Input,
    Scrollback,
}
```

- Input 焦点下，Esc 先关闭斜杠卡；没有斜杠卡时进入 Scrollback。
- 进入 Scrollback 时选择 viewport 内离底部最近的可交互块；没有可交互块则保持无选择。
- `j/k` 和 Up/Down：上一个、下一个 Tool/Thought。
- Enter 或 Right：展开；Left：折叠。Enter 在展开块上再次按下会折叠。
- `y`：复制所选块。
- Esc：返回 Input，输入草稿和光标不变。
- PageUp/PageDown：翻页；Home 或 `g`：顶部；End 或 `G`：底部并恢复 follow。
- `[`/`]`：跳到上一个、下一个 User 条目的首行，作为按回合导航。
- Input 焦点下 Home/End 继续只移动输入光标，不改变 transcript。

### 5.3 鼠标与命中区

每帧只为可见 Tool/Thought header 建立 `(EntryId, Rect)` 命中区：

- 左键点击 header：选择该块并切换折叠状态，同时把焦点切到 Scrollback。
- 点击正文只选择，不切换。
- 滚轮在权限卡上滚卡片；否则滚 transcript 并关闭 follow。
- resize 或模型更新后重建命中区；旧 Rect 不得跨帧复用。

### 5.4 复制

引入可注入 `Clipboard` trait，测试使用内存实现。生产实现：

- macOS 优先 `pbcopy`；
- Linux 优先 `wl-copy`，再尝试 `xclip`/`xsel`；
- 都不可用时返回错误，不影响 TUI 主循环。

复制内容：

- Thought：原始 reasoning 文本，不包含 header 和计时。
- Tool：工具 label/summary，加 TUI 已缓存的完整 preview；不只复制当前 8 个可视行。
- preview 已在 shell 侧截断时，复制内容末尾追加一行明确的 `[output truncated]`。

成功显示约 1.5 秒 `Copied thought` / `Copied tool output`；失败显示约 2 秒 `Clipboard unavailable`。toast 不写入 transcript，不改变空闲/运行状态。

## 6. Markdown 混合样式

### 6.1 数据结构

由单一 `PaintedLine { text, mark }` 改为保留 span：

```rust
struct PaintedSpan {
    text: String,
    mark: Mark,
}

struct PaintedLine {
    spans: Vec<PaintedSpan>,
    timestamp: Option<String>,
    mark: LineMark,
}
```

`Mark` 至少包含 `Plain`、`Bold`、`Italic`、`InlineCode`、`CodeBlock`、`Link`、`Dim`。行级用途（Tool 输出、System、User 背景）与 Markdown inline mark 分开，避免第一个 span 覆盖整行。

### 6.2 解析与包装

- 保留现有浅 Markdown 范围：标题、无序/有序列表、粗体、斜体、行内代码、fenced code block。
- 新增 `[label](url)` 的展示解析；显示 label，Mark 为 Link。
- Link 使用下划线；InlineCode/CodeBlock 只使用代码颜色，绝不使用下划线。
- fenced code block 保留内部空格和缩进，不解析 inline Markdown；语言标记本次不显示。
- 未闭合 inline 标记或 fence 不 panic；无法确认的标记按普通文本展示。
- 不增加图片和表格解析。

新增 `wrap_spans`：逐 span、逐 Unicode scalar 计算显示宽度，优先在普通空格断行，同时把样式切片带到对应输出行。零宽组合字符随前一个可见字符保留；宽字符不得被拆成无效 UTF-8。

时间戳仍占右侧 11 列，但只追加在第一条可视行；不得污染前一 span 的 modifier。

## 7. 离开底部反馈与导航锚点

### 7.1 新输出提示

当 `follow == false` 且 transcript revision 增加时，设置 `new_output = true`。输入区上方显示：

```text
↓ New output · End to follow
```

- 仅滚动、折叠或 resize 不算新输出。
- 回到底部、发送新的用户 prompt、clear/resume/rewind 替换历史时清除提示。
- card 打开时 card 优先占位；新输出提示暂时隐藏但状态保留，card 关闭后继续显示。
- 提示不包含不稳定的行数，避免 resize 或 Markdown 重排后计数误导。

### 7.2 语义滚动锚点

`follow == false` 时，不只保存绝对行 offset，而保存：

```rust
struct ScrollAnchor {
    entry_id: EntryId,
    row_in_entry: usize,
}
```

每次宽度、折叠状态或内容高度变化后，通过缓存的 entry 起始行重新解析 offset。若 anchor 条目被会话替换删除：

- resume/clear/rewind 明确把视图重置到底部；
- 普通局部更新选择离原索引最近的存活条目；
- 无条目时回到 offset 0。

缓存条目同时记录累计起始行，viewport 提取和块跳转不再每帧从第一行线性 `skip`。本次不做完整虚拟渲染，但应避免 spinner 每帧重复扫描整份 transcript 来定位可见区。

## 8. 布局优先级

从上到下：header、transcript、card、new-output/toast/status、input、footer。动态区域遵循：

1. input 至少保留 3 行（含边框）；
2. card footer 和标题优先于 card body；
3. active status 优先于 new-output cue，toast 优先级低于权限卡；
4. transcript 至少保留 1 行；
5. 无内容的动态区域高度为零。

高度极小时允许隐藏 footer、card body 和 header，但禁止让约束总高度溢出 terminal area。所有高度计算使用 saturating arithmetic，并增加 `20x6`、`40x10`、`80x24` 的 headless 布局测试。

## 9. 模块边界

预计新增或调整：

```text
crates/nanobuild-shell/src/session/events.rs    SessionOperation 与 operation events
crates/nanobuild-shell/src/session/{compact,rewind,...}.rs
                                                actor lifecycle emission
crates/nanobuild/src/session_ui.rs              非阻塞 session replace、UiOperation
crates/nanobuild/src/tui/app.rs                 焦点、命中区、锚点、动态布局
crates/nanobuild/src/tui/card.rs                共用 card 几何与渲染
crates/nanobuild/src/tui/clipboard.rs           可注入剪贴板
crates/nanobuild/src/tui/transcript.rs          EntryId、折叠、reasoning 正文
crates/nanobuild/src/tui/turn_status.rs         operation/turn 总状态
crates/nanobuild/src/tui/markdown.rs            span 解析
crates/nanobuild/src/tui/wrap.rs                span-aware wrapping
crates/nanobuild/src/tui/render.rs              rich spans、折叠块、提示
```

若实施时现有 compact/rewind 文件边界不同，operation event 放在真正拥有起止路径的 actor 模块中；不得为了匹配本表做无关拆分。

## 10. 错误与状态收口

- operation 的成功、失败、取消路径都必须清除 operation；重复 finish 是幂等 no-op。
- `TurnEnded`、session actor 意外退出和 view 替换会清除权限、取消、工具、operation、selection 和鼠标命中区。
- card body 的 scroll、slash selection 和 transcript selection 分开清理。
- 剪贴板失败只生成 toast。
- Markdown 解析错误或未闭合结构退化为普通文本。
- ToolFinished 找不到运行条目时继续安全忽略；不得错误折叠另一个同名并发工具。
- 并发工具继续按 call ID 管理；状态行显示最近启动且仍运行的工具，完成其中一个不会提前退出 running 状态。

## 11. 测试与验证

所有行为按 TDD 实施，先见失败再写实现。

### shell/session

- compact、rewind 的 started/finished 顺序和所有错误、取消终止路径。
- UI operation 等待期间 tick 和输入分支仍能推进。
- resume/clear 失败保留旧 handle，成功后只关闭旧 handle 一次。

### card

- 权限标题、完整摘要包装、8 行 body、footer 常驻、PageUp/PageDown。
- 权限卡屏蔽 Enter、普通字符和 paste；y/a/n/Ctrl-C 保持合同。
- slash 8 行、选择、Tab、Enter、Esc、鼠标选择和窄宽截断。

### transcript block

- reasoning deltas 保存正文，完成 header 精确为 `Thought: 3.2s`。
- live/completed/replay Thought 默认折叠。
- 工具运行默认展开，完成保持用户折叠状态。
- 并发同名工具按 call ID 更新。
- 键盘和鼠标折叠、选择；session replace 后 selection 安全清理。
- 复制 Thought、Tool、truncated marker；剪贴板错误 toast。

### Markdown

- 以下输入在同一行产生 Plain、Bold、InlineCode 三种样式：

  ```markdown
  plain **bold** and `code`
  ```
- `[label](url)` 只有 label 使用 Link/underline。
- fenced code block 不下划线并保留缩进。
- 混合 span 跨折行继续保留样式；CJK、emoji、组合字符不越界。
- 未闭合 fence/inline 标记不 panic。

### 滚动与布局

- 离底后新 delta 显示 cue，单纯 resize/折叠不显示。
- End/G 恢复 follow 并清 cue；Home/g、PageUp/PageDown、`[`/`]` 锚到正确条目。
- resize、追加 live output、折叠切换后语义 anchor 保持。
- 20x6、40x10、80x24 不 panic，输入和必要操作行可见。
- offscreen running tool 不触发无意义的工具行动画重绘。

### 完整门槛

```bash
cargo fmt --all -- --check
cargo check --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
git diff --check
```

本设计涉及交互合同，除单元测试外应至少保留一组 `TestBackend` 画面断言，覆盖权限卡、斜杠卡、折叠块、状态行和新输出提示在同一布局中的优先级。
