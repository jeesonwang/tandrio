# TUI 交互与渲染增强

日期：2026-08-26
状态：已确认，待实施
范围：在现有全屏轻量 TUI 上补齐操作生命周期、独立卡片、可交互 transcript 块、Markdown 混合样式和长会话导航。
扩展：`2026-08-23-session-tui-design.md`。本文与旧设计冲突时，以本文为准。  
修订：状态行活动文案着色见 `2026-09-21-tui-status-label-sweep-design.md`（与转圈同一色相的亮带；不再整段 `DIM`）。toast 按 kind 整行上色、权限开关文案、Responding 时 Assistant 行尾块光标见 `2026-09-21-tui-toast-kind-and-streaming-cursor-design.md`。优先级、文案、右侧信息、toast 槽位 / TTL 仍以本文为准。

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
- 成功、失败以及实际支持取消的 operation 的取消路径，都发送一次匹配的 `OperationFinished`。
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

operation 的取消合同固定为：

| operation | 可取消 | Ctrl-C 行为 |
| --- | --- | --- |
| 手动/自动 `Compacting` | 是 | 复用现有 turn/manual compact cancellation token |
| `Rewinding` | 否 | 不发送 `SessionCommand::Cancel`，显示短暂的 `rewind cannot be stopped` |
| `LoadingSession` / `ClearingSession` | 否 | 不发送 cancel，不显示 stop 提示 |

当前 rewind 在 actor 邮箱分支中同步执行，执行期间不能消费 Cancel；本次不把它改造成可中断事务。后续若要支持取消，必须先给 rewind transaction 增加 cancellation token 和明确的 commit point，不能只在 TUI 上增加 stop 文案。

### 3.2 非阻塞会话替换

当前 `/resume` 和 `/clear` 会在输入处理分支内等待 `new_session`。实施后由协调循环持有显式的 replacement 状态：

```rust
struct SessionReplaceRequest {
    operation: UiOperation,
    resume_path: Option<PathBuf>,
}

enum SessionReplacePhase {
    WaitingForOperation(SessionReplaceRequest),
    Cancelling(SessionReplaceRequest),
    Creating(SessionReplaceRequest),
}
```

`Creating` 在实际实现中同时持有一个 pinned/boxed future；上面的形状只表达状态合同，不要求把 future 放进公共类型。

流程：

1. 输入处理校验当前没有另一项 session replacement，然后构造 `SessionReplaceRequest`。
2. 如果 turn、队列或 compact 仍 busy，只发送一次现有 Cancel，将请求保存为 `Cancelling`，状态行显示 `Cancelling…`；此时绝不能创建新 session。
3. 如果不可取消的 rewind 仍 busy，不发送 Cancel，将请求保存为 `WaitingForOperation`；继续显示 `Rewinding…`，等 rewind receiver 收口后再进入 `Creating`。
4. cancel ack 或匹配的 `TurnEnded` 到达后，`Cancelling` 只转换一次为 `Creating`；rewind 收口后，`WaitingForOperation` 只转换一次为 `Creating`。进入 `Creating` 时才设置 `LoadingSession` / `ClearingSession` 并创建 replacement future。idle 时可直接进入 `Creating`。
5. replacement future 完成 `new_session`、subscribe 和 `items()` 回放快照的读取；主 `tokio::select!` 轮询它。等待期间 tick、键盘、resize、旧 session event 和 terminal event 继续被消费。
6. replacement 的三个 phase 期间都允许编辑输入草稿，但 Enter 不发送 prompt，改为显示短暂的 `session operation in progress`；第二个 session replacement 命令也只显示该提示，不覆盖第一个请求。
7. 创建成功后才向旧 handle 发送一次 Shutdown，替换 handle/event receiver，回放 future 返回的 items，刷新 header/usage/queue，并清除 replacement 和 operation。
8. 创建失败时保留旧 handle/event receiver，清除 replacement 和 operation，显示现有 System error。若此前为了 replacement 已取消 turn，该 turn 和已丢弃队列不会被恢复，但旧 session 必须仍可继续接收新 prompt。
9. actor exit、输入源退出和所有提前返回路径都清除 view operation；已创建但尚未安装的新 handle 必须发送 Shutdown，禁止泄漏 actor。

这样既避免 TUI 停帧，也保留“可取消的 busy 工作先收 cancel ack、不可取消的 rewind 先自然收口，再换会话”的顺序。

### 3.3 状态优先级与文案

从高到低：

1. 权限等待：`Waiting for approval…`
2. 取消：`Cancelling…`
3. UI/shell operation：`Loading session…`、`Clearing session…`、`Compacting…`、`Rewinding…`
4. 运行工具：`Running {subject}…`
5. 模型活动：`Waiting for response…`、`Thinking…`、`Responding…`、`Writing edit…` 等

`TurnStatus` 分层保存 `turn_started_at`、activity、running tools、permission、cancelling 和 operation；operation 还区分 `Shell(SessionOperation)` 与 `Ui(UiOperation)` 来源。高优先级状态只遮盖低优先级状态，不删除它。`OperationStarted` 只设置带 `started_at` 的 shell operation，匹配的 `OperationFinished` 只清除 shell operation；重复或不匹配的 finish 是 no-op。这样自动 compact 完成后可以恢复其下的 `Waiting for response…`，而不是回到空闲。`TurnEnded` 可以清除 turn/activity 和 shell operation，但不得清除正在创建新会话的 UI operation；UI operation 只由 replacement 状态机或 view replace 收口。

状态行左侧继续使用按状态着色的 Braille spinner；权限等待继续使用脉冲菱形。活动文案与 spinner 同一阶段色相，用亮度亮带从左扫到右（见 `2026-09-21-tui-status-label-sweep-design.md`），不再整段 `DIM`。右侧：

- operation 可见时显示 operation 耗时；否则优先显示整个 turn 耗时，而不是当前 phase/tool 的耗时。没有 turn 时才使用 permission/cancelling 自己的起点。
- 有有效 `Usage` 时显示当前上下文 token，例如 `⇣158K`；不把它描述为精确的单回合 token。
- 模型回合和 compact 显示 `Ctrl+C stop`；rewind、load、clear 不显示。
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

terminal event 先处理全局安全键（Ctrl-C/Ctrl-D），再按权限卡 → 斜杠卡 → 当前 Focus 的顺序分派。卡片拥有的滚轮、PageUp/PageDown 或点击必须被消费，禁止继续落到 transcript/input；没有卡片时，鼠标滚轮始终归 transcript，普通键盘事件才按 Scrollback/Input focus 分派。卡片自己的 hit rect 与 Tool/Thought hit rect 分开保存。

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

- 正常布局 title 固定为 `Permission required`；带左右边框后放不下完整 title 的 tiny terminal 使用 `Permission`，禁止截成不可辨认的半个单词。
- 第一行显示友好的工具 label，body 显示完整 permission summary。
- body 最多 8 个可视行；超过时保留完整文本并允许 PageUp/PageDown、鼠标滚轮滚动卡片 body。
- footer 操作区始终保留，不随 body 滚动；高度不足时优先裁掉 body，禁止裁掉 footer。宽度足够时使用单行完整文案；20 列级别的窄终端压成不超过两行的 `y once · n deny` / `a session`，更窄时只显示 `y / a / n`，禁止横向溢出。
- `y/a/n` 继续直接提交现有 `InputEvent::Line`，无需 Enter。
- Enter、普通字符、粘贴不进入输入框。Ctrl-C 继续走现有拒绝并取消 turn 的路径。
- 卡片打开时斜杠卡隐藏；权限结束时 body scroll 清零。
- permission summary 仍保留在对应 Tool transcript 条目中，卡片不是唯一审计记录。
- 当 terminal 高度无法同时容纳权限卡、input 和 transcript 时，权限卡进入 tiny modal：隐藏 screen header、transcript、status、input 和 footer，把整个 terminal 交给卡片。`20x6` 至少保留 card title、工具 label、一行 permission summary 和不超过两行的紧凑 action；只有 terminal 高度低于 6 时才继续裁掉 body/tool label，card title 和 action 最后保留。权限卡期间 input 本来就不可编辑，因此 tiny modal 不丢失可用操作。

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
- 鼠标滚轮移动选择，点击行只选择，执行仍需 Enter；鼠标点击不得直接执行命令。
- 继续使用现有前缀匹配和命令集合，不在本次增加 fuzzy search。
- tiny terminal 下保留至少一条选中命令和 3 行 input，隐藏命令说明、screen header/footer、status 和 transcript；此时 transcript 允许为 0 行。

## 5. 可交互 transcript 块

### 5.1 稳定 ID 与条目状态

`TranscriptModel` 为每个条目分配单调递增的 `EntryId`。会话回放或 clear 可重建 ID，但一次 view 生命周期内 ID 不复用。

思考条目扩展为：

```rust
Thought {
    id: EntryId,
    text: Option<String>,
    duration: Option<Duration>,
    live: bool,
    collapsed: bool,
}
```

- live Thought 以 `text = Some(String::new())` 开始，`ReasoningDelta.text` 追加到其中；不再丢弃推理正文。
- live Thought 默认折叠，header 为 `◆ Thinking…`，用户可以在运行中展开。
- Thought 收口后默认折叠，header 必须为 `◆ Thought for 3.2s`（`Thought` 为加粗动词，` for 3.2s` 为暗色说明）；没有时长时为 `◆ Thought`。
- 展开时 header 下方显示完整已缓存思考文本。
- 历史 `ConversationItem::Reasoning` 回放为完成且默认折叠的 Thought；非空 `ReasoningItem.text` 复制正文，`None` 或空文本（只有 encrypted/raw provider state）统一保存为 `text = None`。展开这类条目显示暗色 `Thought details unavailable`。

工具条目增加 `id`、`collapsed` 与 `output_base_offset`。`output_base_offset` 表示有界 output 当前首字节在该调用规范化输出流中的绝对位置，前缀被淘汰时按 UTF-8/grapheme 边界单调推进：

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

- 左键点击 header：焦点切到 Scrollback 并选中。标题在按下时已经是 scrollback 选中项，松开才切换折叠；未选中（含输入焦点下残留的 selection）只选中。拖选不切换。
- 点击正文只选择，不切换。
- 滚轮按“权限卡 → 斜杠卡 → transcript”的顺序路由：权限卡滚 body，斜杠卡移动选择，只有没有卡片拥有事件时才滚 transcript 并关闭 follow。
- resize 或模型更新后重建命中区；旧 Rect 不得跨帧复用。

### 5.4 复制

引入可注入 `Clipboard` trait，测试使用内存实现。复制不得在 terminal event handler 中同步等待外部进程：TUI 产生 copy request，由 `spawn_blocking`/专用 worker 执行，结果经内部 channel 返回并在后续 tick 转换成 toast。worker 调用外部命令必须有 1 秒超时；超时后终止子进程并按失败收口，禁止卡住主事件循环。

生产实现：

- macOS 优先 `pbcopy`；
- Linux 优先 `wl-copy`，再尝试 `xclip`/`xsel`；
- 都不可用时返回错误，不影响 TUI 主循环。

复制内容：

- Thought：原始 reasoning 文本，不包含 header 和计时。`text = None` 时不调用 clipboard，显示约 2 秒 `Thought details unavailable`。
- Tool：工具 label/summary，加 TUI 已缓存的完整 preview；不只复制当前 8 个可视行。
- preview 已在 shell 侧截断时，复制内容末尾追加一行明确的 `[output truncated]`。

成功显示约 1.5 秒 `Copied thought` / `Copied tool output`；失败显示约 2 秒 `Clipboard unavailable`。toast 不写入 transcript，不改变空闲/运行状态。

## 6. Markdown 混合样式

### 6.1 数据结构

由单一 `PaintedLine { text, mark }` 改为保留 span：

```rust
enum SpanRole {
    Plain,
    InlineCode,
    CodeBlock,
    Link,
}

struct SpanStyle {
    role: SpanRole,
    bold: bool,
    italic: bool,
    dim: bool,
}

struct PaintedSpan {
    text: String,
    style: SpanStyle,
    source_range: Option<Range<u64>>,
}

struct PaintedLine {
    spans: Vec<PaintedSpan>,
    timestamp: Option<String>,
    style: LineStyle,
}
```

`SpanRole` 与 modifier 分开，因此 heading/link、bold/link 等组合不会被互斥枚举压掉。`LineStyle` 只表达 Tool 输出、System、User 背景和 heading base modifier 等行级用途，不能替代 inline style。`source_range = None` 只用于列表符号、工具输出前缀等合成文本；真实正文 span 必须携带稳定的源范围，供语义滚动锚点使用。

最终 ratatui style 的合成顺序固定为：line foreground/background/base modifiers → span role 的颜色 → span modifiers。只有 `SpanRole::Link` 增加 underline；`InlineCode` / `CodeBlock` 只应用代码配色，即使与 bold/italic 组合也不得获得 underline。

### 6.2 解析与包装

- 保留现有浅 Markdown 范围：标题、无序/有序列表、粗体、斜体、行内代码、fenced code block。
- 新增 `[label](url)` 的展示解析；显示 label，role 为 `SpanRole::Link`。
- Link 使用下划线；InlineCode/CodeBlock 只使用代码颜色，绝不使用下划线。标题中的 inline 内容继承 heading bold modifier，并保留各自 role。
- fenced code block 保留内部空格和缩进，不解析 inline Markdown；语言标记本次不显示。
- 未闭合 inline 标记或 fence 不 panic；无法确认的标记按普通文本展示。
- 不增加图片和表格解析。

新增 `wrap_spans`：使用 `unicode-segmentation` 按 extended grapheme cluster 遍历，再用 cluster 的 `UnicodeWidthStr` 显示宽度折行；优先在普通空格断行，同时把样式切片带到对应输出行。ZWJ emoji、旗帜、肤色修饰符和组合字符不得从 grapheme 中间拆开；样式边界也必须落在 grapheme 边界。单个 grapheme 宽于可用区域时允许单独占一行，但不得产生无效 UTF-8 或死循环。

时间戳仍占右侧 11 列，但只追加在第一条可视行；不得污染前一 span 的 modifier。

## 7. 离开底部反馈与导航锚点

### 7.1 新输出提示

`TranscriptModel` 维护单调递增的 content revision：新增/删除/替换条目，以及 Assistant、Thought、Tool 正文 delta 都递增；滚动、选择、折叠、resize、animation tick 和纯样式重建不递增。

当 `follow == false` 且 content revision 超过离底时记录的 seen revision，设置 `new_output = true`。输入区上方显示：

```text
↓ New output · End to follow
```

- 仅滚动、折叠或 resize 不算新输出。
- 回到底部、发送新的用户 prompt、clear/resume/rewind 替换历史时清除提示。
- card 打开时 card 优先占位；新输出提示暂时隐藏但状态保留，card 关闭后继续显示。
- 提示不包含不稳定的行数，避免 resize 或 Markdown 重排后计数误导。
- 正常高度下 active status 与 new-output cue 分占两行并同时可见；只有高度不足以同时保留时，才按 status → cue 的顺序降级。不得因为 turn 正在流式输出而永久遮住 cue。

### 7.2 语义滚动锚点

`follow == false` 时，不只保存绝对行 offset，而保存：

```rust
enum AnchorPoint {
    Header,
    Content {
        region: ContentRegion,
        source_offset: u64,
    },
}

enum ContentRegion {
    Body,
    ToolOutput,
}

struct ScrollAnchor {
    entry_id: EntryId,
    point: AnchorPoint,
}
```

每个可渲染内容 span 保留其原始条目正文中的 UTF-8 byte source range；每条渲染缓存记录“可视行起点 → AnchorPoint”的映射。User/Assistant/Thought 使用 `Body`，Tool 预览使用 `ToolOutput`，header/summary 使用 `Header`。用户离底时，把 viewport 第一条可视行转换成 region 内的绝对 source offset；resize 或内容重排后，通过新缓存把相同 source position 映射回 offset。Markdown delimiter 或 link URL 即使不显示，也不能让相邻可见 span 丢失 source range。可视 `row_in_entry` 和重排后的纯文本 offset 都不能作为持久锚点。

Tool 的有界 output 额外保存单调递增的 `output_base_offset`；从缓存前部淘汰字节时按 UTF-8/grapheme 边界推进 base，因此旧 anchor 可以判断自己是否已经被淘汰。Assistant/Thought 只在尾部追加，不重写既有 source offset。

折叠或有界 preview 淘汰内容时按以下规则收口：

- anchor 指向的 Tool/Thought 被折叠：回退到该条目的 Header。
- live tool 的前缀被有界缓存淘汰：回退到该条目当前 `output_base_offset`；没有正文则回退 Header。
- 内容变短导致 source position 越界：clamp 到同一条目最后一个存活 grapheme 的 source range。

若 anchor 条目被会话替换删除：

- resume/clear/rewind 明确把视图重置到底部；
- 普通局部更新选择离原索引最近的存活条目；
- 无条目时回到 offset 0。

缓存条目同时记录累计起始行和 source-position 映射，viewport 提取和块跳转不再每帧从第一行线性 `skip`。本次不做完整虚拟渲染，但应避免 spinner 每帧重复扫描整份 transcript 来定位可见区。

## 8. 布局优先级

正常高度从上到下：header、transcript、card、new-output cue、toast/status、input、footer。动态区域遵循：

1. 没有 card 时 input 至少保留 3 行（含边框），transcript 至少保留 1 行。
2. card 的标题和 action/footer 优先于 card body；body 高度在 0 到 8 个可视行之间。
3. 高度允许时 active status 与 new-output cue 同时分配；不足时先保留 status，再保留 cue，toast 最先隐藏。隐藏 cue 只影响绘制，不清除 `new_output`。
4. 无内容的动态区域高度为零。

tiny-terminal 使用显式模式，不再试图同时满足互斥的最小高度：

- 权限卡：卡片独占 terminal，input 和 transcript 可为 0；`20x6` 下 card title、工具 label、至少一行 body 和 action/footer 必须可见。高度低于 6 时按 body → tool label 的顺序继续降级，card title/action 最后保留。
- 斜杠卡：input 保持至少 3 行，card 至少显示一条选中命令；transcript 可为 0，说明列可隐藏。
- 无 card：input 保持至少 3 行，transcript 保持至少 1 行。
- screen header/footer、toast、cue、status 和 card body 按上述模式裁剪，任何分支都禁止总约束高度超过 terminal area。

所有高度计算使用 saturating arithmetic。`20x6` 测试分别覆盖权限卡、斜杠卡和无卡片三个模式；`40x10`、`80x24` 继续覆盖正常布局以及 status + new-output cue 同时出现。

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
Cargo.toml / crates/nanobuild/Cargo.toml         `unicode-segmentation` 与剪贴板 worker 所需依赖
```

若实施时现有 compact/rewind 文件边界不同，operation event 放在真正拥有起止路径的 actor 模块中；不得为了匹配本表做无关拆分。

## 10. 错误与状态收口

- operation 的所有实际终止路径都必须发送 finish 并清除 operation；重复或不匹配的 finish 是幂等 no-op。不可取消的 rewind 不虚构 cancelled 路径。
- `TurnEnded` 会清除权限、取消、工具、turn/activity 和 shell operation，但不得清除 UI operation；session actor 意外退出和 view replace 才清除两类 operation、selection 和鼠标命中区。operation 暂时遮盖底层 activity 时不得提前删除 activity。
- session replacement 的 `WaitingForOperation`、`Cancelling`、`Creating` 在成功、失败、actor exit、input exit 和 future 被丢弃时都要收口；尚未安装的新 handle 必须 Shutdown。
- rewind 运行期间 Ctrl-C 只显示 `rewind cannot be stopped`，不发送延迟生效的 Cancel 命令。
- card body 的 scroll、slash selection 和 transcript selection 分开清理。
- 剪贴板不可用、进程失败或超时只生成 toast；worker 结果晚于 session replace 到达时仍可显示 toast，但不得恢复旧 selection。
- 无明文正文的 Thought 展开显示 unavailable 文案，复制不调用 clipboard。
- Markdown 解析错误或未闭合结构退化为普通文本。
- ToolFinished 找不到运行条目时继续安全忽略；不得错误折叠另一个同名并发工具。
- 并发工具继续按 call ID 管理；状态行显示最近启动且仍运行的工具，完成其中一个不会提前退出 running 状态。
- content revision 只由 transcript 内容变化推进；语义 anchor 的所有失效路径按 §7.2 clamp，禁止回退到未校验的绝对 offset。

## 11. 测试与验证

所有行为按 TDD 实施，先见失败再写实现。

### shell/session

- compact 的 started/finished 顺序以及成功、失败、取消路径；rewind 的 started/finished 顺序以及成功、失败路径。
- operation 遮盖 activity 后，finish 恢复底层 turn/activity；不匹配和重复 finish 不清错状态。
- rewind 状态不显示 stop；Ctrl-C 不向 actor 发送 Cancel，只产生 toast。
- busy resume/clear 在 cancel ack 前不调用 session factory；不可取消 rewind 期间进入 `WaitingForOperation`，rewind 收口后才创建 session。
- replacement 的三个 phase 期间 tick、terminal event 和输入编辑仍能推进，Enter 和第二个 replacement 不覆盖请求。
- resume/clear 失败保留旧 handle；成功只关闭旧 handle 一次；未安装的新 handle 在所有提前返回路径关闭。

### card

- 权限标题、完整摘要包装、8 行 body、footer 常驻、PageUp/PageDown。
- 权限卡屏蔽 Enter、普通字符和 paste；y/a/n/Ctrl-C 保持合同。
- slash 8 行、选择、Tab、Enter、Esc、鼠标选择和窄宽截断。
- terminal event 在全局安全键之后严格按 permission → slash → active focus 路由；无卡片滚轮归 transcript，一个事件只能被一层消费。
- 20x6 权限 tiny modal 保留 title/tool/一行 summary/actions 且隐藏 input/transcript；20x6 slash tiny mode 保留一条命令和 3 行 input。

### transcript block

- reasoning deltas 保存正文，完成 header 精确为 `Thought for 3.2s`。回放使用 `ReasoningItem.duration_ms`；没有该字段时 header 为 `Thought`。
- live/completed/replay Thought 默认折叠。
- 工具运行默认展开，完成保持用户折叠状态。
- 并发同名工具按 call ID 更新。
- 键盘和鼠标折叠、选择；session replace 后 selection 安全清理。
- 复制 Thought、Tool、truncated marker；剪贴板错误 toast。
- `ReasoningItem.text = None` 回放、展开和复制走 details-unavailable 合同。
- clipboard worker 成功、命令不可用和 1 秒超时都异步收口，terminal event handler 不阻塞。

### Markdown

- 以下输入在同一行产生 Plain、Bold、InlineCode 三种样式：

  ```markdown
  plain **bold** and `code`
  ```
- `[label](url)` 只有 label 使用 Link/underline。
- heading 中的 link、bold link 保留组合 modifiers，且仍只有 Link role 下划线。
- Markdown delimiter、隐藏的 link URL 和跨 span 折行仍产生正确的 source range/anchor 映射。
- fenced code block 不下划线并保留缩进。
- 混合 span 跨折行继续保留样式；CJK、ZWJ emoji、旗帜、肤色修饰符和组合字符不拆 grapheme、不越界。
- 未闭合 fence/inline 标记不 panic。

### 滚动与布局

- 离底后新 delta 显示 cue，单纯 resize/折叠不显示。
- active status 与 cue 在正常高度下同时可见；tiny mode 隐藏 cue 后仍保留 `new_output`。
- End/G 恢复 follow 并清 cue；Home/g、PageUp/PageDown、`[`/`]` 锚到正确条目。
- resize 通过 source position 保持 anchor；追加 live output、preview 淘汰和折叠切换按 §7.2 映射或 clamp。
- 20x6 的 permission/slash/no-card 三种模式以及 40x10、80x24 不 panic，模式规定的必要操作行可见。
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
