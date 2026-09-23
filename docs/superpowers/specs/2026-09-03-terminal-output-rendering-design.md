# nanobuild TUI 工具展示与终端输出渲染设计

日期：2026-09-03  
修订：`todo_write` 不使用本文的工具卡片。清单画在输入框上方，见 `2026-09-23-todo-write-design.md`。

## 背景

nanobuild 当前对展开工具卡片做了有限的语义着色：Bash 命令只识别路径，普通输出使用次级灰色，Bash 输出中的 `git diff` 由 TUI 根据 `diff --git`、`@@`、`+`、`-` 等文本再次分类。转录层还会删除控制字符并把 `\r` 改成换行，因此 ANSI SGR、擦除、光标移动和原地刷新的进度输出在进入渲染器前已经丢失。

Grok Build 的目标体验由两类颜色组成：命令行由 TUI 做 Bash 语法高亮；输出正文采用主前景色，并仅解释命令实际输出的 ANSI 终端序列。普通 `git diff` 在管道输出中通常没有 ANSI，因此保持普通前景色；只有 `git diff --color=always` 或等价配置产生的颜色才会显示。

本设计采用这一边界，不再为普通 Bash `git diff` 添加 nanobuild 自己的语义颜色。

但 Bash 只是工具展示体系中的一种。Grok Build 会按工具语义分别展示 Execute、Edit、Read、Search、List 等内容；nanobuild 当前主要依赖工具名、摘要和纯文本预览，由通用渲染分支推断展示方式。这种方式无法可靠表达 Edit hunk、Read 行号范围、Search 文件分组和后台任务状态，也容易让不同工具的展开内容退化为相同的灰色文本块。

因此本设计把原来的“Bash 输出优化”扩展为“统一工具展示层”：公共卡片负责状态、边框、折叠、间距、滚动和选择，各工具 renderer 只负责自身内容语义。

## 目标

1. `$ command` 至少区分命令、参数、字符串、变量、操作符和路径，并支持多行软换行。
2. 展开工具输出的普通正文使用主前景色；灰色只用于 `$`、截断提示、隐藏行提示等辅助信息。
3. 保持现有 stdout/stderr 管道执行模型，在显示侧用 VTE 解释命令实际输出的 ANSI SGR、回车覆盖、擦除和有限光标移动。
4. 普通 `git diff` 不进行 TUI 二次着色；显式 ANSI diff 保留 Git 自己的颜色。
5. 鼠标选择和复制只产生终端最终可见的纯文本，不包含 ANSI 转义序列，也不复制被 `\r` 覆盖掉的旧内容。
6. 保持当前工具边框、展开/折叠、首尾截断、软换行和滚动缓存行为。
7. 为 nanobuild 当前 8 个工具提供对应的结构化展开视图，并为未来工具保留安全的 Generic 兜底。
8. 工具展示使用类型化数据契约，不通过解析自然语言 `summary` 猜测路径、行号、diff 或任务状态。

## 非目标

- 不给 Bash 子进程分配 PTY。
- 不支持交互式全屏终端程序，也不把 stdin 转交给子进程。
- 不强制命令输出颜色，不设置 `color.ui=always`、`CLICOLOR_FORCE` 或类似环境变量。
- 不为普通 `git diff`、测试日志或编译输出建立新的文本语义分类器。
- 不照搬 Grok Build 的完整主题系统，只复用它的行为边界。
- 不提前实现 nanobuild 尚未注册的 Web、Memory、Hook 等 Grok Build 工具。
- 不改变工具给模型返回的文本协议；展示数据是面向 TUI 的旁路信息。

## 用户可见行为

| 输入 | 预期显示 |
|---|---|
| `$ cd /tmp && git diff --stat` | `$` 为辅助灰色；命令、参数、路径和操作符使用 Bash 语法色 |
| 普通 `git diff` | `diff --git`、`+++`、`@@`、`+/-` 均为主前景色，无新增/删除背景 |
| `git diff --color=always` | 按 Git 输出的 ANSI 显示元数据、青色 hunk、红色删除和绿色新增 |
| `printf '\r10%%'; printf '\r20%%\n'` | 最终只显示 `20%` |
| 带 ANSI 的普通日志 | 保留前景色、背景色、粗体、暗色、斜体、下划线和反显 |
| 未知或不完整转义序列 | 安全忽略控制效果，不能 panic，也不能把原始 ESC 复制到剪贴板 |
| `search_replace` | 显示文件、`+N/-M`、hunk、双侧行号、代码语法色以及新增/删除背景 |
| `write_file` | 显示新建或覆盖状态、路径和行数；没有 before 内容时不伪造 diff |
| `read_file` | 显示文件、读取范围、绝对行号和按扩展名选择的代码语法色 |
| `grep` | 按文件分组，区分路径、行号、命中片段、上下文及截断提示 |
| `list_dir` | 以树形层级区分目录和文件，并显示条目数与截断状态 |
| `get_task_output` | 显示任务 ID、运行状态、退出信息，并按终端输出规则渲染任务内容 |
| `kill_task` | 紧凑显示任务 ID 与终止结果，不展开为空泛的大文本块 |

## 总体架构

```text
工具执行结果 + ToolDisplayData
        │
        ▼
SessionEvent：模型文本与展示数据分离传递
        │
        ▼
TranscriptModel：保存结构化展示数据及有界原始内容
        │
        ▼
ToolRenderer 分派
        ├── Execute ──► Bash 高亮 + VTE
        ├── Edit ─────► 结构化 diff renderer
        ├── Read ─────► 行号 + 代码高亮
        ├── Search ───► 文件分组 + 命中强调
        ├── List ─────► 树形 renderer
        ├── Task ─────► 状态 + VTE
        └── Generic ──► 安全纯文本
                    │
                    ▼
          公共换行、截断、选择、缓存和绘制
```

命令行高亮是独立路径：工具摘要中的原始命令进入 Bash 语法高亮器，再进入现有 span 软换行逻辑。它不依赖命令实际输出，也不影响工具执行。

## 方案选择

### 方案 A：TUI 按工具名解析 summary/preview

改动最少，但路径、diff、行号和状态都依赖脆弱的字符串格式。`write_file` 当前没有可供展示的 before 内容，renderer 也无法可靠区分结构字段与普通输出。只适合作为短期补丁，不作为本设计方案。

### 方案 B：类型化展示契约 + 分类 renderer（采用）

在不改变模型工具结果文本的前提下，为 session/TUI 增加 `ToolDisplayData`。工具执行层产生结构化展示数据，TUI 根据枚举变体选择 renderer。它能保证数据来源可靠，也允许各工具独立演进。

### 方案 C：完整复制 Grok Build ToolCallBlock 层级

视觉能力最完整，但会同时引入 nanobuild 不存在的工具、状态机和内部抽象，耦合及迁移成本过高。本轮只对齐可见行为和必要数据边界，不复制其完整类层级。

## 组件设计

### 1. 类型化工具展示契约

新增类似以下的展示枚举；最终字段名可在实现阶段按现有 crate 边界调整：

```rust
enum ToolDisplayData {
    Execute { command, output, task_id, status },
    Edit { path, kind, hunks, additions, deletions },
    Read { path, start_line, total_lines, content },
    Search { pattern, scope, groups, truncated },
    List { root, entries, truncated },
    Task { tasks, output },
    Generic { summary, text },
}
```

约束如下：

- `SessionEvent` 在保留现有 `name`、`summary`、`preview` 的同时，可选携带展示数据；非 TUI 消费者不需要理解它。
- 工具给模型的文本结果保持不变，避免展示优化改变 agent 行为或上下文 token。
- 展示数据在工具执行完成时生成；流式 Bash/任务输出仍通过增量事件追加。
- 历史会话缺少展示数据时回退到 Generic 或现有兼容 renderer，不能导致旧会话无法恢复。
- TUI 不从自然语言 summary 反向解析结构字段。

### 2. 公共卡片框架

所有 renderer 复用同一套：状态 rail、header、展开/折叠、内容前后空行、首尾截断、软换行、鼠标选择、复制和滚动缓存。公共框架负责可见行布局，工具 renderer 只返回带语义角色的逻辑行。

卡片正文默认使用主前景色。辅助灰色只用于提示符、范围说明、行号、截断、等待时间和次要状态；成功/失败颜色只标记状态，不给整段正文染色。

### 3. 工具映射与专用 renderer

| nanobuild 工具 | renderer | 展开内容 |
|---|---|---|
| `bash` | Execute | Bash 命令高亮、终端输出、退出状态、后台任务 ID |
| `search_replace` | Edit | 文件、变更统计、hunk、双侧行号、语法色、增删背景 |
| `write_file` | Edit | 新建/覆盖、路径、行数；只有工具提供 before/after 时才显示 diff |
| `read_file` / `read_file_group` | Read | 路径、读取范围、绝对行号、代码高亮 |
| `grep` | Search | 查询、范围、按文件分组的命中行及上下文 |
| `list_dir` / `list_dir_group` | List | 根目录、树形条目、数量、截断信息 |
| `get_task_output` | Task | 单个或多个任务状态、输出、退出信息 |
| `kill_task` | Task | 被终止任务及最终结果的紧凑状态行 |
| 未知工具 | Generic | summary 与安全纯文本输出 |

普通 Bash `git diff` 属于 Execute 输出，保持命令自身的颜色行为；`search_replace` 属于结构化 Edit 数据，因此应由 Edit renderer 主动使用 diff 语义色。两者不是同一条着色规则。

### 4. Edit renderer

- header 显示动作、文件路径及 `+N/-M`；创建、更新、删除使用文字说明，不仅依赖颜色。
- 展开区显示 hunk header、旧/新行号 gutter、代码正文；新增和删除使用克制的前景色及背景色，context 使用主前景色。
- 代码部分根据文件扩展名高亮；diff 标记和代码 token 样式按明确优先级合成，保证新增背景不会覆盖代码可读性。
- 不连续 hunk 之间显示辅助省略标记。
- `write_file` 没有旧内容时显示创建/覆盖摘要与可选新内容预览，不从当前磁盘状态反推一个伪 diff。

### 5. Read renderer

- header 显示路径和 `start-end / total` 范围。
- 展开区使用绝对行号；gutter 使用辅助色，正文使用主前景色和代码语法色。
- 超长行继续走公共软换行；续行与代码列对齐，不重复行号。
- grouped read 仍可合并连续调用，但每个文件或范围保留清晰分隔。

### 6. Search renderer

- 显示搜索模式、pattern 和 scope，结果按文件分组。
- 文件路径使用路径强调色，行号使用辅助强调色，实际命中片段高亮，上下文行弱化但保持可读。
- 保留 `rg --color=never` 的工具契约，由结构化结果而非 ANSI 表达语义。
- 没有结果、错误和截断使用独立辅助状态行。

### 7. List renderer

- 使用稳定树形缩进和连接符，目录与文件采用不同语义样式。
- header 显示根路径和条目数；被截断时显示剩余数量或明确的截断提示。
- grouped list 保持逐根目录边界，避免多个列表粘成一个树。

### 8. Task renderer

- `get_task_output` 显示任务 ID、running/completed/failed/killed 状态以及退出码或信号。
- 捕获自 Bash 的任务输出走与 Execute 相同的 VTE 解析器，不能产生另一套 ANSI 行为。
- 多任务结果按任务分节；`kill_task` 默认使用紧凑结果，只有存在诊断文本时才出现展开正文。

### 9. Generic renderer

未知工具保留统一 header、主前景正文、安全控制字符清洗和截断。Generic 不尝试猜测 diff、路径或搜索结果，为未来新增工具提供可接受的降级体验。

### 10. Bash 命令语法高亮

新增一个小型命令高亮模块，使用 `syntect` 的 Bash grammar，并用 `OnceLock` 或等价全局缓存复用 syntax set。每次渲染只创建单行高亮状态，不重复加载 grammar。

高亮结果转换为 nanobuild 的通用样式 span，保留文字顺序和原始命令文本。无法找到 grammar 或解析失败时，整条命令回退到主前景色，不能影响工具卡片渲染。

现有 `$ ` 前缀继续使用辅助灰色；后续软换行保持悬挂缩进，并继续支持选择和复制。

### 11. 通用终端样式

现有 `SpanStyle` 只有语义角色和少量修饰，无法承载 ANSI 16 色、256 色、真彩色及背景色。扩展样式模型，使 span 可选携带：

- 前景色覆盖；
- 背景色覆盖；
- 粗体、暗色、斜体、下划线、反显；
- 恢复到基础样式的语义。

普通语义角色仍由主题决定；显式终端样式只覆盖命令真实指定的属性。这样搜索路径、工具状态等现有角色不需要改写为 ANSI 样式。

### 12. VTE 终端流解析

新增 `terminal_output` 模块，使用 `vte` parser 将 Bash 原始输出转换为有界、行导向的终端转录：

- 支持 SGR reset、16 色、亮色、256 色和 24-bit RGB；
- 支持 `\r`、换行、退格、常用光标移动和行擦除；
- 每个可见单元保留字符及最终样式；
- 行列数量设置硬上限，避免恶意光标跳转导致无界分配；
- 每次渲染从确定状态重新解析，保证相同输入得到相同输出。

解析结果同时提供 styled spans 和 plain text。styled spans 用于 TUI；plain text 用于选择、复制、搜索和高度计算，避免不同路径对控制序列产生不同解释。

### 13. 转录存储与截断

`TranscriptModel` 需要区分普通文本输出和终端流输出：

- 普通工具继续执行现有安全清洗；
- Bash 保留 VTE 需要的 ESC、`\r` 和相关控制字节，不再提前把 `\r` 转换为换行；
- 仍按字节上限保存尾部，并保证 UTF-8 边界安全；
- 从中间截断到不完整转义序列时，VTE 解析器必须安全恢复，截断提示仍使用辅助灰色；
- `output_base_offset` 继续表示已丢弃的原始字节数量。

可见文本与原始字节不再是一一对应关系。选择模型应以 VTE 解析后的可见文本为准，而不是把原始 ANSI 字节范围直接送入剪贴板。普通工具仍可继续使用现有源范围。

### 14. 正文层级

`LineStyle::ToolOutput` 的基础前景色改为主前景色 `FG`。以下元素显式使用 `DIM`：

- `$ ` 提示符；
- `… output truncated`；
- `… +N lines`；
- 无内容、等待、时间等辅助状态。

路径、搜索行号以及命令/ANSI 的显式颜色可以覆盖基础前景色。工具 rail 和状态色不受影响。

### 15. Diff 行为

Bash 输出路径删除 `DiffState` 和基于文本的 diff 分类，不再生成 `ToolDiffMeta`、`ToolDiffHunk`、`ToolDiffInsert`、`ToolDiffDelete`，也不再为 Bash diff 行设置新增/删除背景。

diff 样式角色仅由 Edit renderer 使用；普通 Bash 输出不得触发它们。

## 数据一致性与缓存

- 渲染、高度计算和选择必须调用同一个终端解析入口。
- 缓存键至少包含工具输出修订号、显示宽度和主题/颜色能力；输出变化时失效。
- 命令高亮结果可按原始命令字符串缓存，与输出缓存分离。
- 结构化工具行可按展示数据修订号、宽度和主题缓存；不同 renderer 共享统一失效规则。
- VTE 解析完成后再执行软换行和首尾可见行截断，确保控制序列本身不参与宽度计算。
- ANSI 颜色量化应依据终端颜色能力统一完成，避免真彩色、256 色和 16 色路径产生不同的基础前景行为。

## 错误与安全处理

- 未知 CSI/OSC 序列忽略其控制作用；OSC 内容不得触发外部操作。
- 不实现超链接打开、剪贴板 OSC 52 或标题设置等具有副作用的终端能力。
- 非法 UTF-8 仍沿用工具输出层当前的有损字符串边界，不在 TUI 内引入字节终端 API。
- 光标行列和转录行数设置固定上限；超过上限时截断或钳制，不扩容到攻击者指定的位置。
- 高亮器或解析器的失败回退都是主前景色纯文本，不能导致工具卡片消失。

## 预计代码范围

- 根 `Cargo.toml` 与 `crates/nanobuild/Cargo.toml`：加入 `syntect`、`vte` 依赖。
- `crates/nanobuild-shell/src/session/events.rs` 及工具调用桥接：传递可选 `ToolDisplayData`，保留旧字段兼容。
- `crates/nanobuild-tools`：为 8 个现有工具产生展示元数据，不改变模型可见结果文本。
- `crates/nanobuild/src/tui/tool_display.rs`：展示枚举、renderer 分派和 Generic 回退。
- `crates/nanobuild/src/tui/tool_renderers/`：Execute、Edit、Read、Search、List、Task renderer。
- `crates/nanobuild/src/tui/command_highlight.rs`：Bash 命令高亮与缓存。
- `crates/nanobuild/src/tui/terminal_output.rs`：VTE 解析、styled/plain 双输出和安全上限。
- `crates/nanobuild/src/tui/mod.rs`：注册新模块。
- `crates/nanobuild/src/tui/markdown.rs`：扩展 span 样式承载终端颜色和修饰。
- `crates/nanobuild/src/tui/transcript.rs`：按工具类型保存普通文本或原始终端流。
- `crates/nanobuild/src/tui/render.rs`：接入命令高亮和 VTE，删除 Bash diff 文本分类。
- `crates/nanobuild/src/tui/app.rs`、`theme.rs`：应用颜色覆盖、主正文色和辅助灰色。
- `crates/nanobuild/src/tui/wrap.rs`：仅在测试暴露样式或源范围跨换行问题时做必要适配，不做无关重构。

## 测试策略

实现采用逐项 red-green：每项先加入能在旧实现上明确失败的测试，再写最小实现。

1. 命令高亮：命令、参数、字符串、变量、操作符、路径产生可区分样式；纯文本拼接必须与原命令完全一致。
2. 基础正文：普通 Bash 输出和其他工具正文使用主前景色；提示符和截断标记仍为辅助灰色。
3. 普通 diff：`diff --git`、`+++`、`@@`、`+/-` 全部保持基础正文样式且无背景。
4. ANSI diff：强制色码产生预期前景色，复制结果不含 ESC。
5. 终端控制：覆盖 `\r` 进度更新、退格、行擦除、reset、16/256/真彩色和常用修饰。
6. 安全边界：未知、不完整和超大光标序列不 panic、不越界、不无限分配。
7. 集成回归：展开/折叠、长输出首尾截断、软换行、滚动高度、鼠标选择和复制保持一致。
8. Edit：变更统计、hunk、双侧行号、代码色与增删背景正确；普通 Bash diff 不进入此路径。
9. Read：范围、绝对行号、续行对齐、按扩展名高亮及 grouped read 边界正确。
10. Search/List：文件分组、匹配强调、树形层级、空结果及截断状态正确。
11. Task：单/多任务状态、退出信息及 ANSI/回车输出与 Execute 一致。
12. 兼容性：缺少展示数据的旧事件和未知工具稳定回退 Generic。

完成后执行：

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
git diff --check
```

## 验收标准

- 截图级表现与 Grok Build 一致：命令色彩丰富，输出正文清晰，辅助信息退后。
- 普通 `git diff` 不着色；显式 ANSI diff 正确着色。
- `\r` 进度输出只保留最终可见状态。
- 复制内容是最终可见纯文本，不含 ANSI 或被覆盖的旧字符。
- 所有现有 TUI 布局、换行、折叠、选择和滚动测试继续通过。
- 不改变 Bash 子进程的 PTY、stdin、信号、超时和后台任务语义。
- 当前 8 个工具均有明确 renderer 映射，未知工具有 Generic 回退。
- 展示实现不解析自然语言 summary，不改变模型可见工具结果。
