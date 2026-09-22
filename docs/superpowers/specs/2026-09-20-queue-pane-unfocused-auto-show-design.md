# 队列卡：入队自动显示、不抢输入焦点

日期：2026-09-20  
状态：Hidden / Unfocused / Focused 与 auto-show 边沿仍有效。**绘制**改为输入框上方轻量列表，见 `2026-09-20-queue-inline-list-design.md`（不再弹 `Queue` 底卡；Focused 时 Esc 回到 Unfocused，不关列表）。  
范围：上一轮还在跑时 Enter 入队后，自动亮出队列 UI，但 **composer 继续收键**（对齐 Grok `QueuePane::sync_from_merged` 的 auto-show：只设 `visible`，不设 `focused`）。  
参考：Grok `crates/codegen/xai-grok-pager/src/views/queue_pane.rs`（`prev_len` 边沿、`reset_auto_show_edge`）；`agent_view/queue.rs`（`try_focus_queue_from_prompt`、`hide_queue_pane`）；nanobuild `tui/overlays/queue.rs`、`OverlayHost`、`TuiView::set_queue` / `dispatch_key` / `modal_overlay_open`。  
姊妹 spec：`2026-09-11-tui-queue-pane-design.md`（`e`/`d`/`j`/`k`/Send now）；`2026-09-19-follow-up-queue-steer-design.md`（默认 Queue、延迟 echo）；`2026-09-20-queue-inline-list-design.md`（Codex 式轻量列表）。本文改的是 **何时亮、谁收键**。路由、注入、echo 不变。  
不抄：Grok 双队列 / dock 常驻区 / Ctrl-; 开关 / 第一次排队 Send now 教学 toast / 卡内原地编辑。  
修订：Ctrl+C 不再清空队列、也不 `reset_auto_show_edge` 藏列表，见 `2026-09-21-tui-ctrl-c-keep-queue-design.md`。`/new` `/exit` 仍 Hidden。  
修订：Unfocused 且 turn 正在跑时，空 Enter 改为 Send now 队头；列表聚焦时 Ctrl+Enter 不再 `QueueSteer`。见 `2026-09-19-follow-up-queue-steer-design.md`（2026-09-22 修订）。

## 1. 目标

Turn 进行中发出去的 follow-up 仍默认进等待队列、不立刻画 user 气泡。发出去之后用户能 **立刻看见** 队列列表，同时可以继续在输入框打下一句。画什么见 inline-list spec。

成功标准：

- 运行中 Enter 入队 → 列表出现，光标留在 composer，键进输入框。
- 空输入 `↑` 或 `/queue` → 列表聚焦，键进列表（与今日 `/queue` 相同）。
- 队列空 → 列表消失。
- 不把队列做成 transcript 里的常驻预览条。

## 2. 状态

今日 `overlays.queue: Option<QueueState>` 表示「可见且抢键」。拆成：

| 状态 | `queue` | `focused` | composer | `modal_overlay_open`（就 Queue 这一项） |
| --- | --- | --- | --- | --- |
| Hidden | `None` | — | 收键 | 否 |
| VisibleUnfocused | `Some` | `false` | **收键** | **否** |
| VisibleFocused | `Some` | `true` | 不收键 | 是（与今日 `/queue` 相同） |

`QueueState` 增加 `focused: bool`。`Some` = 列表存在（绘制见 inline-list spec，不再等于画底卡）。

更高层 permission / delete / rewind / help / resume / mcps / skills 仍先于 Queue。copy / status / model / rename 仍互斥占用底卡槽；Queue **不再**加入该槽。那些卡打开时队列列表 Yielded，见 inline-list spec §7。

## 3. 自动显示

触发只在 TUI `set_queue`，不新增 `OverlayCommand`。session_ui 入队路径保持今日：`view.set_queue`，**不要** 为了自动显示去 `Open(Queue)`（那会聚焦）。

对齐 Grok 边沿（`prev_len`）：

1. `queued.len() == 0` → Hidden，并把边沿钉成 0。
2. Hidden 且 `new_len > 0` 且（边沿为 0 **或** `new_len > prev_len`）且当前没有占用底卡/全屏的更高叠层 → **VisibleUnfocused**。选中刚入队的最后一条（用户刚发出去的那条）。**不** 改 `Focus::Input`。
3. 已是 VisibleUnfocused / VisibleFocused：只刷新列表；`selected` clamp；**不** 自动改 `focused`。
4. 用户 Esc 从 VisibleFocused → VisibleUnfocused（列表仍在）。Ctrl+C 清空队列 → Hidden，并 `reset_auto_show_edge`。
5. 因底卡或 slash/@ / 全屏 modal 暂时让出列表：**不是** 用户关掉。那些叠层关掉后只要 `queued.len() > 0` → VisibleUnfocused：已有 `Some` 则清 yielded；从未创建则 auto-show。不要用「同长度不增长就不亮」把这次让出当成永久隐藏。

Steer / Ctrl+Enter 注入条也在 `queued` 里（`inject: true`），条数增长同样走自动显示。注入成功后该条离开；若队列空则隐藏列表，否则列表留着。

权限卡开着时列表 Yielded：入队仍进 `queued`（footer `queued N`），权限关掉后再按 §3.2/§3.5 决定是否亮列表。

## 4. 聚焦与还键

| 操作 | 结果 |
| --- | --- |
| 运行中 Enter / Ctrl+Enter 入队 | 自动 VisibleUnfocused（§3） |
| `/queue` 且队列非空 | VisibleFocused（空则仍 toast `queue empty`） |
| 空输入 `↑` 且队列非空 | 已可见则改为 Focused；Hidden 则打开 Focused。队列空仍是输入历史 |
| 点击某一行 | VisibleFocused，选中该行 |
| Focused 时点击 composer | VisibleUnfocused，焦点回输入框 |
| 列表 Focused 时 Esc | VisibleUnfocused；**不** 武装 rewind / clear |
| 列表 Focused 且选中最后一行再 `↓` | 变为 Unfocused，焦点回 composer |
| 列表 Unfocused 时 Esc | **不** 关列表；走今日 composer Esc 政策（clear / rewind 武装） |
| Send now 成功 | 剩余 → Unfocused；空 → Hidden |
| `e` 编辑 | 行留在原位；全文进 composer；列表 Unfocused。保存 / Esc 见 `2026-09-21-queue-edit-in-place-design.md` |

Unfocused、turn 正在跑、不在 `e` 编辑时，空 composer 的 Enter 与 Ctrl+Enter / Ctrl+O 是 Send now **队头**（composer 语义，不依赖列表聚焦）。没有 running 时不要把空 Enter 当成 Send now。选中条的 Send now 只在 VisibleFocused。

Unfocused 时：字符、换行、提交、Tab、粘贴、Ctrl+Enter 全走 composer。`j`/`k`/`d`/`e` 当普通字符进输入框，不操作队列。

Focused 时：列表键表里 Ctrl+Enter / Ctrl+O 是 noop，不再对选中行 `QueueSteer`。footer 用队列 hint，且不含 `Ctrl+Enter`。Unfocused 时 footer 仍是 model · permission · 可选 `steer` · `queued N`，**不要** 换成队列 hint。

`modal_overlay_open`：仅 VisibleFocused 的 Queue 为真。Unfocused 时 Ctrl+D 空输入仍可 EOF；点击 transcript / 输入框不被列表吞掉。Focused 时点击 composer → Unfocused 并还键；点击 transcript → Unfocused 再走 scrollback 点击。

不新增 Ctrl-;。非空 Unfocused 列表没有关闭键；一直亮到队列空或被 Yielded。

## 5. 让出

slash 下拉、`@` 下拉、copy/status/model/rename、全屏 modal：打开时队列列表 Yielded。它们关掉后按 §3.5 恢复 Unfocused（若仍有排队）。

`/queue` 在已是 Unfocused 时：只把 `focused=true`，不要先关再开把选中重置丢了。

## 6. 明确不做

- 不把队列画进 transcript 当常驻预览条。绘制形态见 inline-list spec。
- 不抄 Grok dock 第二块布局、Ctrl-;、combine follow-ups、第一次 Send now toast。
- 不改默认 Queue 路由、延迟 echo、lease / Send now 语义。
- NullView：无列表。运行中 `/queue` 仍打印 `1. {preview}`。

## 7. 测试

- 运行中 Enter 入队：列表可见、`focused=false`、随后按字符进 composer、不 echo user。
- 再入一条：仍 Unfocused，选中新条。
- 空输入 `↑`：聚焦；Esc：回到 Unfocused，列表仍在。
- Unfocused、有 running、不在编辑：空 Enter 是 Send now 队头。没有 running 时空 Enter 不是 Send now。Focused 时 Enter 是 Send now 选中条。
- Unfocused 时 footer 含 `queued N`、不含 `send now` hint。
- 队列空：列表关闭。
- slash 打开时列表让出；关掉 slash 且仍有排队：Unfocused 回来。
- `/queue` 把已可见的 Unfocused 变成 Focused。
- `modal_overlay_open`：Unfocused 为假，Focused 为真。
- NullView 无列表、不回归。
