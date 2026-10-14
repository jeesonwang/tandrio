# TUI 右栏实施计划

> **供后续实施者阅读：**用户确认本计划后，使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans` 按任务执行。用 `- [ ]` 跟踪进度。第 1–9 节保留原实施方案；2026-10-14 用户已授权执行第 10、11、12 节的修复、测试、文档同步及本地提交，不推送。

**Goal（目标）：**宽窗口在有内容时，于页脚上方分出 30 列右栏。栏内从上到下是活着的 subagent、Todo、整个聊天会话累计的文件改动、还在跑的后台命令。Changes 显示总文件数、总增删行数和逐文件明细，关闭后恢复继续累计。页脚仍占完整内宽。窄窗口和空内容时栏消失，Todo 回到输入框上方。

**Architecture（架构）：**`allocate_screen` 只负责矩形。是否开栏由候选分配与最终排版决定：先按左栈宽度估算高度，再用纯函数做高度让步，放不下就整栏取消并按全内宽重算。右栏文字在新的 `rail.rs`。后台命令来自任务登记的轻量快照。Changes 以稳定的 `parent_session_id` 管理运行时记录及私有附属账本，观察 `write_file` 和 `search_replace` 的确认写入，并把同一修订的文件统计交给视图。恢复加载原基线，切换只清展示；它不进入 rewind checkpoint、会话正文或模型上下文。

**Tech Stack（技术栈）：**Rust、Tokio、ratatui、现有 `similar` 文本 diff。不新增依赖。

**Spec（设计依据）：**工作区里的 `docs/superpowers/specs/2026-10-13-tui-right-rail-design.md`。以包含 2026-10-14 显示与交互修订的工作区文本为准。

**初始日期：**2026-10-13。**修复日期：**2026-10-14。原右栏实现已合并；本次在 `/Users/wjs/work/ossp/nanobuild` 当前 main 工作区修复并本地提交，不推送。

## 全局约束

- 界面文案使用英文：`Subagents`、`running`、`steer`、`queue`、`Todos`、`Changes`、`files`、`more`、`Running`、`Run`、状态字母 `A` `M` `D` `?`。不出现模型名、`stop`、`Watchers`、`Monitor`。
- 不改对话里的 subagent 行、等待行、`/agents`、队列卡片、页脚文案、bash 后台合同和 `SubagentSnapshot` 字段。
- 不新增模型可调用的工具。headless 的 stdout 和 stderr 不变。
- `Ctrl+C`、对话行上的 Enter、`Ctrl+T` 的偏好含义保持现状。`Ctrl+T` 仍只切换 Todo 的卡片和摘要。
- rustc 1.98。不写 let-chain，不用 `is_multiple_of`。
- 验证每次只运行一个包和一条测试过滤，带 `--offline` 与 `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target`。不使用 `cargo test --workspace`、`cargo test --bin nanobuild` 或 `cargo clippy --workspace`。告警检查使用 `cargo rustc -p <crate> --lib --offline -- -D warnings`。
- 本文中的测试命令是后续验证要求，不能据此宣称已经测试通过。
- 保留现有工作区修改。本次整合已有弹层背景布局、补全和权限卡修补，只暂存与当前修复阶段相关且已验证的代码、测试、spec 和 plan。
- Changes 统计身份是父会话 id，不是一次 TUI 绑定。新会话开始新账本，同 id 的恢复加载原账本；头两行显示文件总数和全体文件增删，不只统计可见三行。最多保留单文件每版 1 MiB、整个会话基线及最新版本共 16 MiB。

## 审核重点

- 恢复同一会话不能用当前磁盘或 HEAD 重取基线；第 8 节以重启后再写入测试验证。
- 被前三行省掉的文件也必须计入总量；未知行数不能变成零或已知小计；第 2 节验证。
- 最后一次写入已经发生而 diff 未完成时，重启不能丢文件或误认精确数字；第 8 节验证。
- 切换后的旧会话事件、父子重复调用及过期结果不能污染另一份账本；第 7、8 节验证。
- 保存失败、历史账本缺失或损坏不能被新空文件覆盖，也不能让工具变成失败；第 8 节验证。

## 1. 分栏矩形

**文件：**`crates/nanobuild/src/tui/card.rs`。

**产出：**`LayoutRequest` 增加 `rail_cols: u16`。现有调用点传 `0`。`0` 时矩形和今天一致，`rail` 的宽和高都是 0。

`rail_cols` 为 30 时：

- 左右空隙仍只按整个终端宽度调用一次 `outer_hpad`。不要对变窄后的左栈再算一遍空隙。
- 内宽是 `width - 2 * pad`。左栈宽是 `内宽 - 30`。左栈宽小于 44 时，这次分配退回 `rail_cols = 0`，避免调用方画出被挤坏的左栈。
- 卡片、确认、提示、toast、状态、Todo、队列、输入框使用左栈宽。对话正文预留左栈最右一列供选框绘制，按左栈宽减一换行；子记录和其滚动操作使用同一正文宽度。页脚使用完整内宽，x 仍是左空隙。
- `rail` 的 x 紧挨左栈右缘，宽 30。它的顶是 header 折叠之后的对话顶，底是输入框底。页脚存在时，栏在页脚之上。
- `fold_header_into_status_row` 移动右栏，和移动对话、输入框的方式相同。
- `heights_sum` 不加右栏高度。现有高度断言保持有效。

这一节不决定栏里有什么，也不做两趟分配。

- [ ] 在 `card.rs` 的布局测试里增加 `allocate_screen_opens_a_30_col_rail_at_80`、`allocate_screen_keeps_the_footer_on_the_full_inner_width`、`allocate_screen_hides_the_rail_when_the_left_stack_would_be_under_44` 和 `allocate_screen_rail_is_outside_heights_sum`。80×24 且 `rail_cols = 30` 时，左栈宽 46，页脚宽 76，栏顶在一行留白之下，栏底在页脚之上。77 列及更窄时栏的宽和高为 0。78 列、内宽 74 时左栈可以是 44。
- [ ] 运行 `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- allocate_screen_opens_a_30_col_rail`，确认失败。
- [ ] 实现矩形。现有 `LayoutRequest` 字面量补上 `rail_cols: 0`。
- [ ] 再运行 `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- allocate_screen_`。然后运行 `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo rustc -p nanobuild --lib --offline -- -D warnings`。

## 2. 栏内文字和高度让步

**文件：**新建 `crates/nanobuild/src/tui/rail.rs`，在 `tui/mod.rs` 声明模块。Changes 的显示数据类型先放在新建的 `crates/tools/src/changes.rs`，从 `crates/tools/src/lib.rs` 导出，供本节 fixtures 和第 7、8 节共用。

**产出：**不接触终端的纯函数。输入是四份已经准备好的快照、Todo 的用户偏好、一个固定的「现在」，以及候选栏高。输出是本帧要画的行，以及「整栏关闭」。

行宽按 27 列内容预算。第 1 列分隔线及左右各一列留白不在这些字符串里；绘制从右栏第 3 列开始，Todo 命中使用同一内容矩形。截断使用现有的按显示列截断和 `…`。中文、emoji、制表符和控制字符不能超出 27 列。

Subagents 按 spec 3.1：只留 `Pending` 和 `Running`，保留传入顺序，不另排序。`Pending` 画 `running`。用时格式是 `0s`、`59s`、`1m00s`、`6m47s`、`59m59s`、`1h00m`、`1h02m`。开始时间缺失、不是 RFC3339，或晚于现在时，按 spec 处理。任务空行不画。动作和 `steer` / `queue` 的取舍按 spec。

Todo 不在这里重画卡片。本函数只报告 Todo 本帧是完整卡片、一行摘要，还是因为整栏关闭而回到左栈。完整卡片的期望高度仍是现有 `todo_list_rows`，最多七行。

Changes 按 spec 3.3 的显示规则：`Changes {n} files` 标题、全体文件增删总量、按路径排好的最多三行文件、剩余文件的 `+N more`，完整块最多六行。单文件使用 `Changes 1 file`。总量使用英文千位分隔，包含省略掉的文件；任何文件统计未知时是 `+? -?`。高度摘要仍单独一行，不另留总量行。状态和已知数字优先保留，路径从中间缩短。loading、unavailable、not saved 文案依 spec，不画成零文件。

**接口：**在 `tools::changes` 定义 `FileChangeStatus::{Added, Modified, Deleted, Unknown}`、`ChangesAvailability::{Ready, Loading, Unavailable}`；`FileChangeSnapshot` 含 `path: String`、`status`、`additions: Option<usize>`、`deletions: Option<usize>`。`SessionChangesSnapshot` 含 `parent_session_id: String`、`revision: u64`、`availability`、`durable: bool`、`files: Vec<FileChangeSnapshot>`。`SessionChangesSnapshot::totals(&self) -> Option<(usize, usize)>` 只在 Ready、没有 Unknown 状态且所有条目的两个行数都已知时返回整份列表的 checked-add 和，其他情况返回 None。它不依赖 TUI，不携带基线或正文。统计身份与当前视图的绑定世代分开。

Running 按 spec 3.4：`Run ` 加命令第一行。命令空则只有 `Run`。不写 task id。

让步顺序严格按 spec 第 4 节：先去空行，再去无记录 Unavailable 附属提示，再去 Running，再把 Changes 收成摘要，再整块去掉 Changes，然后才把 Todo 收成摘要，最后仍放不下就关闭。Changes 不能把本来放得下的 Todo 卡片挤成摘要。每一步能放下就停。没有可见块时关闭，不留空标题。

- [ ] 在 `rail.rs` 的单元测试里增加 `rail_subagent_paints_task_status_and_activity`、`rail_elapsed_formats_whole_seconds`、`rail_changes_keeps_three_files_and_the_rest_as_more`、`rail_changes_shortens_a_long_path_from_the_middle`、`rail_fit_drops_running_before_the_todo_card` 和 `rail_fit_closes_when_only_running_does_not_fit`。用时测试传入固定的现在，覆盖 spec 第 7 节列出的 `0s`、`59s`、`1m00s`、`59m59s`、`1h00m` 和未来开始时间。长路径测试要留住状态和精确数字，同名文件留住相对目录，中文和 emoji 不越出 27 列。
- [ ] 增加 `rail_changes_totals_include_hidden_files`、`rail_changes_unknown_totals_are_not_zero` 和 `rail_changes_loading_is_not_an_empty_list`。14 文件 fixture 的前三条分别是 `+127 -0`、`+171 -0`、`+95 -0`，后面包含 `+1,404 -5` 和十个已知空文件新增；断言标题 `Changes 14 files`、总量 `+1,797 -5`、`+11 more`，完整块高六行。把一个条目的行数改为 None 后总量必须是 `+? -?`。单文件标题不用复数，loading/unavailable 不宣称零文件。
- [ ] 运行 `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- rail_`，确认失败。
- [ ] 实现纯函数。
- [ ] 再运行同一条命令。

## 3. 候选分配与最终排版，并绘制 Todo 和 Subagents

**文件：**`crates/nanobuild/src/tui/app/frame.rs`，`frame_commit.rs`，`crates/nanobuild/src/tui/app.rs` 里 Todo 滚动所用的矩形，`crates/nanobuild/src/tui/mod.rs`。测试放在 `crates/nanobuild/src/tui/app/tests/` 里新的 `rail.rs`，避免加进已经有本地修改的 `rendering.rs`。

**产出：**一帧里的分配顺序按 spec 2.1。

1. 用第 2 节的内容判断有没有候选。没有内容，或分出 30 列后左栈会小于 44，直接按今天的全内宽分配，`rail_cols = 0`。
2. 有候选时，输入框行数和权限正文行数按左栈宽度估算，不能沿用全内宽的行数。补全也按左栈宽度绘制，但高度只占用既有背景区域；非权限弹层不触发 `SlashTiny`，一至两行的卡片优先保留可选条目。左右空隙不对左栈再算。
3. 候选请求里左栈的 `todo_list_rows` 为 0，`rail_cols` 为 30。
4. 候选结果若是 `PermissionTiny` 或 `SlashTiny`，或者第 2 节对候选栏高返回关闭，就丢掉这组矩形，恢复 Todo 的左栈预算，按全内宽重新分配。本帧不再试第二次开栏。
5. 最终列宽确定后同步对话缓存，按可见源码锚点恢复阅读位置，再决定 Jump to bottom 并完成高度分配。正文预留一列选框位置，其他左栈区域用左栈宽，页脚用全内宽。输入、正文与页脚不能共用一个宽度。

Changes 的 loading、not saved 和带文件记录的 unavailable 按一行内容参与候选及高度分配；无记录 unavailable 只能依附其他可见内容，不能独立开栏，去掉块间空行后先让位给实际内容。Ready 且可靠空列表没有 Changes。隐藏无记录 unavailable 不改变其内部状态，错误或加载状态不能伪造零文件。not saved 本帧不列明细，摘要的单文件文案仍用 `Changes 1 file`。

绘制顺序是左栈和右栏在下，弹层在上。分隔线 `│` 用 DIM `#6A6A6A`，画在右栏第 1 列。`running` 用 RUNNING `#79C0FF`。Changes 的增删数字用 `theme.rs` 里现有的 diff 插入色和删除色，`?` 用 MUTED。标题用 FG，不加粗。

Todo 卡片和 `render_todo_summary` 仍用现有函数，画进栏的内容矩形。自动跟随看这块矩形，不再看高度为 0 的左栈 Todo。`todo_hidden`、`todo_scroll`、`todo_scroll_manual` 在左右搬动和自动降级时保持。完整卡片上的滚轮才改这两个滚动字段。用户折叠的一行摘要和高度降级的一行摘要都只消费滚轮。自动降级期间 `Ctrl+T` 只改偏好，不硬画出放不下的卡片。

这一节的 Changes 和 Running 可以先用测试直接塞进视图的列表。真实来源在第 6、7、8 节。

- [ ] 增加 `rail_layout_puts_the_todo_card_in_the_column`、`rail_layout_recomputes_after_a_tiny_candidate`、`rail_layout_uses_the_left_width_for_the_composer` 和 `rail_ctrl_t_collapses_inside_the_column`。80×24 有一条 Todo 时，栏宽 30，左栈宽 46，页脚宽 76，左栈 Todo 高度为 0，卡片文字出现在栏内。77 列时卡片回到左栈。候选分栏变成 Tiny 时，最终矩形是全内宽，不留下候选栏。
- [ ] 运行 `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- rail_layout_`，确认失败。
- [ ] 实现候选分配、最终提示行分配和绘制。
- [ ] 再运行 `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- rail_`。

## 4. 宽度变化、阅读位置和选区

**文件：**`crates/nanobuild/src/tui/scrollback.rs`，`crates/nanobuild/src/tui/app/frame_commit.rs`，`navigation.rs`，`viewport_render.rs`，`text_selection.rs`。测试仍放在 `app/tests/rail.rs`。当前修复保留既有置顶问题行为和工作区修改，按第 10 节在当前工作区验证。

**产出：**右栏出现、消失和 77/78 列之间的缩放都走现有的宽度变化路径。`follow` 开着时仍贴在末尾。正在阅读历史时，用现有 `ScrollAnchor` 恢复消息和文本位置，不保留旧宽度下的视觉行偏移。选中的工具行或 subagent 行仍指向同一个目标。重新换行不能因此打开另一条子记录。

文本选区的缓存世代因宽度变化失效时，清掉该选区。这次拖动剩下的移动和抬起只做结束清理：不按旧坐标复制，不打开 subagent。下一次新手势使用新矩形。

- [ ] 增加 `rail_resize_keeps_the_reading_anchor` 和 `rail_resize_drops_a_stale_text_selection_without_copying`。跟随开启时，栏开关后仍在底部。跟随关闭时，缩放前后锚住的是同一条消息，而不是同一个视觉行号。拖动中的选区在宽度变化后的抬起不产生复制，也不打开 subagent。
- [ ] 运行 `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- rail_resize_`，确认失败。
- [ ] 接上现有源码锚点和选区世代。宽度变化前保存置顶区下第一条可见正文的锚点，用最终页高恢复；提示行只在最终宽度缓存同步后分配，不依赖下一帧修正。
- [ ] 再运行同一条命令。

## 5. 鼠标手势和弹层

**文件：**`crates/nanobuild/src/tui/app/mouse.rs`，`mouse_selection.rs`，`terminal_event.rs`，`frame.rs`。测试放在 `app/tests/rail.rs`。

**产出：**没有弹层接管时，按 spec 第 5 节处理右栏。

- 滚轮先看现有弹层捕获。没有捕获时，完整 Todo 卡片的实际矩形才滚动 Todo。摘要矩形只有一行，消费滚轮，不改 `todo_scroll`、`todo_scroll_manual` 和对话跟随。分隔线、Subagents、Changes、Running 和栏内其他空白滚动当前对话区。子记录开着时走现有的子记录滚动。
- 从右栏按下的左键一直忽略到抬起。拖回左侧，或拖动期间右栏关闭，这次手势仍不建立选区、不复制、不移动焦点、不打开 subagent。
- 从左侧对话区开始的拖动可以进入右栏坐标，但命中夹在左侧对话矩形的右边界和上下边界。松开时复制的是夹取后的左侧文本，不含右栏文字，并释放拖动状态。没有非空选区时不复制，也不打开子记录。
- 权限卡、斜杠和文件补全留在左栈。所有模态弹层以 `[0, rail.x)` 为可用宽度，居中卡片在其中居中；右栏关闭时恢复全屏宽度。尺寸、详情分页、输入与鼠标上下文共用该范围，右栏不被覆盖。模态捕获阻止滚轮穿透到 Todo、队列与对话，整个按下到抬起手势由弹层拥有，关闭后不重放。

- [ ] 增加 `rail_wheel_over_subagents_scrolls_the_transcript`、`rail_press_never_selects_even_if_the_rail_closes`、`rail_drag_from_the_transcript_clamps_at_the_rail` 和 `rail_modal_keeps_hits_in_the_left_column`。
- [ ] 运行 `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- rail_wheel_`，确认失败。
- [ ] 实现手势状态和绘制顺序。
- [ ] 再运行 `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- rail_`。

## 6. 后台命令的轻量快照和采样

**文件：**`crates/tools/src/tasks.rs`，`crates/tools/src/lib.rs`，`crates/shell/src/session/handle.rs`，`crates/nanobuild/src/ui/session_view.rs`，`crates/nanobuild/src/tui/app/session_view.rs`，`crates/nanobuild/src/session_ui/event_loop.rs`，`session_ops.rs`。工具测试放在 `crates/tools` 里紧挨任务登记的现有测试。会话采样测试放在 `crates/nanobuild/src/session_ui_tests.rs` 或现有事件循环测试旁。画面测试仍用 `app/tests/rail.rs`。

**产出：**

- `RunningTaskSnapshot` 只有 `id` 和 `command`。
- `TaskRegistry::running_snapshots()` 只返回 `TaskStatus::Running`，按 id 升序，和 `snapshots()` 的 id 顺序一致。实现不能先构造带输出的 `TaskSnapshot` 再丢掉输出。活任务和终态任务的输出都不复制。
- `SessionHandle::running_tasks()` 从该句柄的 `ToolBridge.tasks` 调用上面的方法。没有 bridge 时返回空列表，不把 registry 交出去改。
- `SessionView::set_running_tasks` 默认空实现。TUI 用新列表整体替换。空列表清掉旧条目。id、命令和顺序都相同的重复投递不标记 dirty。
- `SessionView::needs_running_task_poll` 默认 false。TUI 的逻辑列表非空时返回 true，即使右栏因为宽度或高度没显示 Running。

事件循环：

- 现有帧时钟的条件改成 `needs_frame() || needs_running_task_poll()`。进入后先 `running_tasks()`，再 `set_running_tasks`，然后才 `tick`。
- 初始化、成功重新绑定句柄，以及可能引发绘制的会话事件和终端事件之前，也发布一次。后台命令首次登记后，随工具结果到达的会话事件完成第一次发布。
- 列表变化会改变可见文字或布局时标记 dirty，包括最后一条任务退出导致右栏关闭。`tick` 紧接着要画出这次变化。之后列表为空，轮询条件变回 false。
- 右栏可见且有活着的 subagent 时，`needs_frame` 为真还不够。`tick` 里决定调用 `draw_frame` 的条件也要包含用时前进。用时仍在绘制时从 `segment_started_at` 计算。只有 Todo 或 Changes 时不为此增加定时重画。只有后台任务且列表没变时，不反复重画。
- 父回合结束后，没有键盘鼠标时，任务退出仍必须在下一次帧采样后的绘制里消失。不能靠分支轮询、下一次工具结果或按键来清。
- headless 保持默认空实现和 false，不启动这路轮询。

会话替换成功时先清视图里的旧后台列表，再发布新句柄的列表，然后才允许画新会话。替换失败继续用原句柄。恢复历史不从工具结果里的 task id 造出 Running。rewind 不改写 registry。打开子记录时右栏仍用父会话的 registry，不合并子代理自己的后台命令。

- [ ] 在 tools 测试增加 `running_snapshots_skip_output_and_finished_tasks`。一条 Running 和一条 Exited 同时在登记里时，结果只有 Running 的 id 和命令。把该任务的输出扩到很大，快照的大小不跟着长。
- [ ] 运行 `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p tools --lib --offline -- running_snapshots_skip_output`，确认失败。
- [ ] 实现查询、句柄方法和视图方法。
- [ ] 再运行同一条命令。然后增加 `rail_running_line_uses_the_registry` 和 `rail_running_task_clears_after_the_parent_turn`。父回合已经结束、没有输入时，任务变为 Exited 后的下一帧不再显示；它是唯一内容时，同一帧关闭右栏。相同列表重复投递不增加绘制次数。
- [ ] 运行 `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- rail_running_`。
- [ ] 运行 `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo rustc -p tools --lib --offline -- -D warnings` 和 `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo rustc -p shell --lib --offline -- -D warnings`。

## 7. 整会话改动账本与写入观察

**文件：**新建 `crates/shell/src/session/changes.rs`，在 `session/mod.rs` 接上；扩展第 2 节的 `crates/tools/src/changes.rs`，并修改 `crates/tools/src/tool.rs`、`implementations/write_file.rs` 和 `implementations/search_replace.rs`。工具回归放在 `crates/tools/tests/edit_tools.rs`，运行时测试紧邻 `changes.rs`。

**接口：**消费第 2 节的显示类型。产出 `ChangesLedger::new(parent_session_id: String, cwd: PathBuf) -> Arc<ChangesLedger>`、`snapshot(&self) -> SessionChangesSnapshot`、`encode(&self) -> Result<Vec<u8>, ChangesError>`、`restore(parent_session_id: &str, cwd: &Path, bytes: &[u8]) -> Result<Arc<ChangesLedger>, ChangesError>`。编码包含基线、最新版本、待完成操作、连续性和修订，restore 校验 schema、身份、路径和预算。文件存取在第 8 节接入，本节以无磁盘的记录和编码回放测试完成独立验证。

在 tools 定义可选的 `FileChangeObserver`：`before_write(&self, ctx: &ToolContext, path: &Path) -> Option<FileChangeToken>` 和 `after_write(&self, ctx: &ToolContext, token: FileChangeToken, write_ok: bool)` 使用 async-trait；token 是记录内部生成的操作标识。`ToolContext` 增加此观察器。before/after 都在现有同路径操作锁的范围内执行，写入前后权限仍由现有 guard 决定。没有观察器时不额外读取文件。

**产出：**语义按 spec 3.3 和 6.4。稳定统计身份是父会话 id，后续回合与恢复都不能换基线；TUI 绑定世代仅用于展示过滤。

- 只观察父工作目录内受支持的普通文件；不猜 bash、MCP 或用户编辑的文件。观察器失败不改变原工具结果。
- 成功且确认写入后登记真实后版本；写入返回错误但已有可验证部分写入时也登记。拒绝、无落盘取消和同内容写入不登记。不能只以 `write_ok` 决定有没有变化。
- 同一规范路径的最初基线只建立一次。每个新回合比较该基线与最近确认版本，不累加工具 diff。净零只移除可见条目，基线、存在性和最近版本仍进入编码，关闭再恢复也能继续使用。
- 文件行数、末尾换行、空文件、二进制及 1 MiB / 16 MiB 预算完全按 spec。版本链断开后保持 `?`，不靠恢复会话重取基线。未知使整块总量为 `+? -?`，已知明细仍可显示。
- diff 在有界后台任务计算。任务用父会话 id 和文件版本校验，过期结果不覆盖新版本；它不能以视图绑定世代决定是否保存原会话的有效结果。
- 操作身份包含实际执行会话、prompt/turn 身份和调用 id，父子或不同回合复用 call id 不会相互去重。展示重放不触发第二次写入登记。
- 使用独立的父展示事件发布完整元数据快照；不发文件正文、基线或完整 diff，不唤醒模型，不开始回合。

- [ ] 增加 `session_changes_net_diff_uses_the_first_baseline`、`session_changes_zero_net_keeps_the_baseline`、`session_changes_marks_a_broken_chain_unknown`、`session_changes_marks_over_budget_unknown`、`session_changes_ignores_stale_diff_results` 和 `session_changes_same_call_id_in_another_turn_is_distinct`。断言已有十行未提交内容时只计本次新增两行；A → B → C 算 A → C；归零后仍存 A；末尾换行替换为 `+1 -1`；新建空文件是 `A` 且已知 `+0 -0`；未知文件与总量都不伪装成零。
- [ ] 运行 `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --lib --offline -- session_changes_`，确认失败。
- [ ] 实现记录、编码/校验及两个写工具的可选观察接口。
- [ ] 再运行同一条命令。
- [ ] 在 `edit_tools.rs` 增加 `changes_observer_records_only_confirmed_writes`、`changes_observer_records_verified_partial_write`、`changes_observer_failure_preserves_tool_result`。用可控写入失败及已有字节变化验证部分写入；没有观察器时结果不变，不额外读取文件，路径 guard 不被绕过。
- [ ] 运行 `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p tools --test edit_tools --offline -- changes_observer_`，确认失败，完成观察接入后再运行。
- [ ] 分别运行 shell 和 tools 的 `cargo rustc -p <crate> --lib --offline -- -D warnings`。

## 8. 持久化、恢复与会话绑定

**文件：**新建 `crates/chat/src/changes.rs`，在 `crates/chat/src/lib.rs` 导出；修改 `crates/chat/src/persist.rs` 的 `session_artifact_paths` 和清理。接入 `crates/shell/src/session/changes.rs`、`spawn.rs`、`handle.rs`、`tool_calls.rs`、`events.rs`、`rewind_cmd.rs` 和 `crates/shell/src/subagents/manager.rs`。视图侧修改 `crates/nanobuild/src/ui/session_view.rs`、`tui/app/session_view.rs`、`session_ui/event_loop.rs`、`session_ui/session_ops.rs`。测试放在上述模块现有测试旁，以及 `app/tests/rail.rs`。

**接口：**chat 提供 `changes_path_for(session_path: &Path) -> PathBuf`、`read_changes_bytes(session_path: &Path) -> io::Result<Option<Vec<u8>>>`、`write_changes_bytes_atomic(session_path: &Path, bytes: &[u8]) -> io::Result<()>`。路径只在文件名后追加 `.changes.json`，不要替换 `.jsonl` 扩展名。原子保存复用 `persist::write_private_bytes_atomic`；读取有大小限制、拒绝符号链接，状态校验交给第 7 节的 restore。会话级写锁覆盖读取、合并和原子提交，不新增依赖，也不能用多个进程的最后一次写入覆盖前一次。

用 `with_changes_lock<T>(session_path: &Path, update: impl FnOnce() -> io::Result<T>) -> io::Result<T>` 包住完整存储事务，在有界阻塞任务中执行。每次事务读取最新修订，只合并这次操作，再原子保存下一修订；不能拿过期的整份内存编码直接覆盖其他写入者已提交的路径。锁与原子保存是两件事，单独使用 rename 不满足并发要求。

`SessionHandle::changes() -> SessionChangesSnapshot` 提供当前父会话的只读快照；`SessionView::set_changes(&SessionChangesSnapshot)` 默认空实现。同 id 恢复复用持久修订，新绑定先清视图并处于 Loading，再发布恢复结果。新建入口和恢复入口必须明确区分，不以“附属文件恰好不存在”判断是新会话。

**产出：**

- 新会话先初始化空账本；恢复则加载该父 id 的旧账本。保存最初基线及 pending 操作后才观察实际写入，确认后保存新版本，diff 完成再更新统计。普通工具完成及关闭等待已确认版本保存结果，保存失败保留原文件并发布 `Changes not saved`，不改变工具的实际结果。
- 保存私有权限、同目录临时文件、flush/sync、原子替换和目录同步沿用会话附属文件规则。账本及锁、临时文件不计入 Changes，删除会话时统一清理，关闭和切换只清视图。
- 新建及恢复的持久化父会话都装入观察器。`guarded_context` 给父工具装入记录，子代理管理器把同一份 Arc 交给归属该父会话的子句柄。headless 也维护已有账本，只是不绘制右栏或增加任务轮询。
- 切换成功加载另一个父 id 的账本；恢复原 id 读回原统计。旧会话的事件不更新当前视图，仍有效的统计只保存到原账本。切换失败继续原记录。回合结束和压缩不清账本。
- 未完成但版本完整的 diff 在恢复后重新算；pending 操作没有确认后版本时是 `?`。旧历史没有账本、损坏、未来 schema、错误 id/工作目录、非法路径或预算超限都返回 Unavailable，不覆盖成新空记录，不重放工具或改磁盘。
- `run_rewind` 只依据已确认的实际恢复版本更新已登记路径，保存结果。只回退对话不清文件记录；原基线仍是整会话首次版本。无法确认时为 `?`，未登记文件不从历史 diff 补入。
- UI 第一份可靠快照就有恢复后的文件数、总增删和明细；不能先闪一个零统计。完整块用第 2 节的六行预算，可靠空列表关闭块；无记录 unavailable 不独立开栏，内部状态仍为未知。不在帧里读附属文件。

- [ ] 在 chat 模块增加 `session_changes_store_roundtrips_private_bytes`、`session_changes_store_atomic_failure_preserves_previous_file`、`session_changes_store_rejects_symlink` 和 `session_changes_store_delete_cleans_sidecar`。断言 `<id>.jsonl.changes.json` 路径、原文件在替换失败后不变、Unix 权限为 0600、删除清理附属文件且幂等。
- [ ] 运行 `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p chat --lib --offline -- session_changes_store_`，确认失败，实现存取及删除接入后再运行。
- [ ] 在 shell 增加 `session_changes_resume_keeps_original_baseline`、`session_changes_resume_keeps_zero_net_baseline`、`session_changes_resume_recomputes_pending_diff`、`session_changes_resume_pending_write_is_unknown`、`session_changes_invalid_store_is_unavailable`。先保存、销毁整个运行时，再以同一 id 恢复；初始统计不能归零，继续修改仍算首次基线。版本不完整不能从当前磁盘补出精确结果。
- [ ] 运行 `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --lib --offline -- session_changes_resume_`，确认失败，接上初始化、恢复、保存和 writer 排他后再运行。
- [ ] 增加 `session_changes_parent_and_children_share_durable_ledger`、`session_changes_old_parent_cannot_overwrite_current_view`、`session_changes_rewind_follows_restored_bytes`、`session_changes_headless_continues_same_ledger` 和 `session_changes_concurrent_writers_do_not_lose_revision`。覆盖父子同路径去重、跨进程写锁、切换失败保留记录、恢复跳过、原会话有效结果只写原账本。
- [ ] 运行 `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --lib --offline -- session_changes_`，确认新增测试失败，完成父子/事件/rewind 接入后再运行。
- [ ] 在 nanobuild 增加 `rail_changes_resume_first_snapshot_has_saved_totals`、`rail_changes_switch_and_return_keeps_the_session`、`rail_changes_loading_and_save_failure_are_explicit`。恢复第一份 Ready 快照包含总数及总量，切换到新会话为空，返回旧会话读回原值；缺失历史账本保留 unavailable，无记录时不独立开栏；保存失败显示 not saved。只清视图的世代，不清持久统计。
- [ ] 运行 `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- rail_changes_`，确认失败，接入视图方法和纯函数后再运行。
- [ ] 分别运行 chat、shell、tools 和 nanobuild 的 `cargo rustc -p <crate> --lib --offline -- -D warnings`。

## 9. 收口

**文件：**前面各节已经列出的文件。本节省下的是跨节行为，不再加新模块。

**产出：**把 spec 第 7 节里还没有落到前面命令里的组合检查补上。

- 没有 Todo、活着的 subagent、Running，且 Changes 为 Ready 的可靠空列表时，宽终端右栏为 0；loading、not saved 和带文件记录的 unavailable 仍可独立显示；无记录 unavailable 只能依附其他可见内容。
- 四块都偏高时，让步停在第一个放得下的形态。高度恢复后，被省掉的 Running、Changes 完整块和空行回来，Todo 偏好不被改写。
- 打开子记录时，右栏仍是父会话的四份数据。子记录滚动不滚动父对话。
- 父代理和两个子代理写同一规范路径只计一个文件。等价的相对路径和绝对路径不重复。
- headless 跑一次会写文件、会把命令放进后台的现有路径，stdout 和 stderr 不新增右栏文本，也不多一轮后台轮询；恢复同一父 id 的 Changes 账本可看到该确认写入。用现有 headless 测试的过滤，不新开一套输出格式。
- 14 文件展示与用户截图同样包含总数、全体文件总增删、前三条明细和剩余 11 文件计数；回合结束保留，关闭后恢复继续累计。保存与统计恢复是实际代码行为，不能只在测试里塞一份假快照。

- [ ] 增加 `rail_closes_when_nothing_is_live`、`rail_restores_sections_when_height_returns` 和 `rail_child_view_keeps_the_parent_column`。
- [ ] 运行 `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- rail_`。
- [ ] 运行 `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --lib --offline -- session_changes_`。
- [ ] 运行 `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p chat --lib --offline -- session_changes_store_`。
- [ ] 运行 `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p tools --lib --offline -- running_snapshots_skip_output`。
- [ ] 运行四个包的 `cargo rustc -p <crate> --lib --offline -- -D warnings`，包是 `nanobuild`、`shell`、`tools` 和 `chat`。四次分开运行。

原实施阶段已经合并；本次按第 10 节完成修复并验证后，本地提交，不推送。

## 10. 2026-10-14 显示与交互回归修复

**范围与位置：**在当前 main（ef8d713）工作区完成用户授权的十项修复，保留并整合已有弹层布局修补。第 1–9 节是历史实施方案，不重新执行；本节覆盖其过时的隔离与不提交约束。依次使用正式回归测试确认失败、修复、验证通过。

- [x] 1. 消息选择框的绘制边界与左栏命中范围一致，不跨过右栏。
- [x] 2. 问题置顶时，右栏开关和终端缩放恢复实际可见正文的源码锚点；更新失效的阅读锚点测试。
- [x] 3. 最终正文列宽的换行与阅读位置确定后再计算 Jump to bottom，同一状态的首帧和后续帧一致。
- [x] 4. 所有模态弹层统一捕获滚轮，不能滚动底层 Todo 或队列。
- [x] 5. 居中卡片和浮动补全卡片捕获整个鼠标手势，即使弹层在抬起前关闭也不能重放到底层。
- [x] 6. 完整 Todo 卡片按实际可见容量回写手动滚动位置，扩容后首次向上滚轮立即生效；摘要不改偏好。
- [x] 7. Todo 完整卡片和摘要都清理 CR、ESC 等控制字符，保留正常 Unicode 文本与列宽约束。
- [x] 8. 初始空账本保存失败可在后续成功保存后恢复 durable，同时保留未被覆盖的其他写入失败。
- [x] 9. Unknown 文件名中类似 +12 -34 的后缀保持路径样式，不误画为统计。
- [x] 10. Help、Settings、Resume、Skills、MCP、Agents、Status、Model、Effort、Copy、Rename、Delete、Rewind 等弹层均以左侧主区域布局；关闭右栏后恢复全屏可用宽度。绘制、最小尺寸、分页和鼠标命中统一使用同一矩形。打开、过滤和关闭弹层不得改变背景阅读位置与布局；极矮窗口也保留弹层预留的通知行，其绘制与背景计高分离。

**验证：**使用共享 target，串行运行 nanobuild 的 display_、rail_、overlay_layout 回归及 tui:: 全量测试；shell 的 session_changes_ 测试；按失败影响扩展包级验证。逐包执行 cargo rustc --lib --offline -- -D warnings，最后 cargo fmt --all -- --check 和 git diff --check。提交前记录实际结果，不以预期替代运行。

**交付：**同步 spec 的左栏弹层、首帧一致性、可见锚点、手势捕获、Todo 清理/滚动及 Changes 保存恢复规则；审核最终 diff，暂存本次相关文件并本地提交，报告提交号与验证结果。

### 实际验证（2026-10-14）

新增 `app/tests/display_regressions.rs`、`app/tests/overlay_layout.rs` 和 Changes 保存恢复用例。正式定向测试先复现 9 项 TUI 失败及 1 项保存恢复失败，再修复到通过；更新原先要求弹层盖住右栏、挤压背景以及旧正文宽度的失效断言。独立复核补出的「左栈同宽但正文宽度变化」「补全关闭后的鼠标抬起穿透」「极矮模态通知丢失」均另行验证先失败后通过，复核已无未解决问题。

以下 Cargo 命令均串行执行，使用 `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target`：

| 验证 | 实际结果 |
| --- | --- |
| `cargo test -p nanobuild --lib --offline -- --quiet` | 1,627 通过，包含全部 TUI 和新增回归 |
| `cargo test -p shell --lib --offline -- --quiet` | 157 通过，包含全部 32 项 session_changes 测试 |
| `cargo rustc -p nanobuild --lib --offline -- -D warnings` | 通过 |
| `cargo rustc -p shell --lib --offline -- -D warnings` | 通过 |
| `cargo rustc -p tools --lib --offline -- -D warnings` | 通过 |
| `cargo rustc -p chat --lib --offline -- -D warnings` | 通过 |
| `cargo fmt --all -- --check` | 通过 |
| `git diff --check` | 通过 |

首次完整 nanobuild 验证有 5 项测试因沙箱禁止写入 `~/.nanobuild/sessions` 而失败；允许测试所需目录访问后完整重跑通过。没有跳过或禁用这些测试；未运行 workspace 全量测试、bin 测试或 clippy。

## 11. 尺寸边界复核修复（2026-10-14，基线 de94ed2）

用户已授权本节四项修复、spec/plan 同步、回归验证及本地提交；在当前 main 执行，不推送。按 `superpowers:executing-plans` 和 TDD 执行，保留前十节历史记录。

- [x] 权限确认与绘制复用最终分栏/回退布局，包含 Todo、队列、多行输入和通知预算。正文不可见时阻止键盘和鼠标确认，保留取消与放大后的恢复。
- [x] Model 三行卡片优先保留可选项；选中行可见并具有鼠标命中区。
- [x] Rename 的文字窗口和光标共用实际 body 宽度，覆盖无边框短卡片及中文/emoji。
- [x] 仅改变高度、置顶问题显示/隐藏时保留实际可见正文；短到零行后放大恢复阅读位置，首帧与重绘稳定。
- [x] 正式回归先失败后通过；nanobuild 库完整测试、单包告警检查、格式与 diff 检查均通过，核对本次九个文件的提交范围。

测试集中在 `app/tests/size_regressions.rs`，补齐原尺寸用例未覆盖的组合；本节记录随本次代码一起本地提交。

### 本轮验证记录

新增 6 项正式回归，首次运行均在预期缺陷处失败（权限键盘、权限鼠标、尺寸矩阵、Model、Rename、阅读锚点），修复后 6 项全部通过。测试不跳过取消/恢复流程，也覆盖 Resize 后尚未绘制时的确认事件。原有测试无需删除或放宽断言。

- `cargo test -p nanobuild --lib --offline -- --quiet`：1,633 项通过，0 失败。
- `cargo rustc -p nanobuild --lib --offline -- -D warnings`：通过。首次检查暴露只剩测试调用的 `TurnStatus::line` 包装方法 dead_code，将该默认主题包装方法限定为测试使用后复验通过；生产代码继续使用 `line_for_theme`。
- `cargo fmt --all -- --check` 与 `git diff --check`：通过。

Cargo 命令串行执行，使用本计划约定的共享 target。完整库测试使用获准的沙箱外文件权限，以运行会在 `~/.nanobuild/sessions` 创建临时文件的既有会话测试。未修改其他 crate，未运行 workspace 测试或推送。独立收尾复核未发现新的 P1/P2/P3 问题；已核查权限布局、紧凑弹层、阅读锚点及普通重绘的交互路径。

## 12. Changes 空状态与右栏留白修复（2026-10-14，基线 b16f6ed）

用户已授权两项修复、文档同步、回归验证及本地提交。在当前 main 执行，不推送。前 1–11 节的验证记录保留，通用宽度和状态规则同步到当前 spec。

**文件与接口：**`crates/nanobuild/src/tui/rail.rs` 调整 `plan_rail` 的无记录 Unavailable 候选及高度让步规则，`RAIL_CONTENT_COLS` 改为 27；`app/frame.rs` 增加统一内容矩形 `rail_content_rect(rail: Rect) -> Rect`，用于绘制、Todo 命中及内容宽度。`app/tests/rail.rs` 与 `rail.rs` 的测试覆盖显示及交互；同步既有依赖旧边距的断言。

- [x] 新增 `rail_presentation_` 回归：无记录 Unavailable 不开栏，有 Todo/Running 时显示提示，清空内容后关闭且不伪造零统计；高度不足时提示先让位，不能留下提示独占。
- [x] 新增同前缀回归：78/80/120 列、多种高度、完整/折叠 Todo 及 Changes 各状态，两侧空白、长中文/emoji/路径、数字保留、缩放恢复。滚轮在留白无效、在 Todo 内正常生效。
- [x] 运行 `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline rail_presentation_`，确认预期失败后实现修复，再运行到通过。
- [x] 串行运行 nanobuild 库完整测试和 `cargo rustc -p nanobuild --lib --offline -- -D warnings`，完成格式/diff 检查及独立复核，记录实际结果。
- [x] 核对本轮五个文件的提交范围；代码、测试、spec 和 plan 随本轮修复一起本地提交。

不改变账本内容、不新建详情功能，不修改右栏总宽、左栏开栏阈值或持久化语义。无记录 Unavailable 仅依附其他内容，空间不足时在删减实际内容前让位；已有记录的不可用状态、加载和保存失败提示保持原有语义。


### 本轮验证记录

- 新增 5 项 `rail_presentation_` 回归首次均失败，修复后全部通过；同时更新 27 列宽度、Todo 坐标及无记录 Unavailable 的旧断言。测试坐标辅助函数改用 Unicode 显示列，清空 Todo 的事件使用递增 generation，以真实输入约定验证交互。
- `cargo test -p nanobuild --lib --offline rail_`：51 项通过。
- `cargo test -p nanobuild --lib --offline -- --quiet`：1,638 项通过，0 失败。
- `cargo rustc -p nanobuild --lib --offline -- -D warnings`：通过。
- `cargo fmt --all -- --check`、`git diff --check`：通过。

Cargo 使用共享 target 串行执行；完整库测试获准访问既有测试使用的会话目录。独立只读复核未发现新的 P1/P2/P3 问题。仅修改 nanobuild 的显示代码、相关测试及本 spec/plan。
