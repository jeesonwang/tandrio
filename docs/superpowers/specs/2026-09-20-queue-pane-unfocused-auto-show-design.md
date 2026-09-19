# 队列卡：入队自动显示、不抢输入焦点

日期：2026-09-20  
状态：已选定方案 B，待实现  
范围：上一轮还在跑时 Enter 入队后，自动亮出已有 8 行 Queue 卡，但 **composer 继续收键**（对齐 Grok `QueuePane::sync_from_merged` 的 auto-show：只设 `visible`，不设 `focused`）。  
参考：Grok `crates/codegen/xai-grok-pager/src/views/queue_pane.rs`（`prev_len` 边沿、`reset_auto_show_edge`）；`agent_view/queue.rs`（`try_focus_queue_from_prompt`、`hide_queue_pane`）；nanobuild `tui/overlays/queue.rs`、`OverlayHost`、`TuiView::set_queue` / `dispatch_key` / `modal_overlay_open`。  
姊妹 spec：`2026-09-11-tui-queue-pane-design.md`（卡内 `e`/`d`/`j`/`k`/Send now）；`2026-09-19-follow-up-queue-steer-design.md`（默认 Queue、延迟 echo）。本文改的是 **何时亮卡、谁收键**。路由、注入、echo 不变。  
不抄：Grok 双队列 / dock 常驻区 / Ctrl-; 开关 / 第一次排队 Send now 教学 toast / 卡内原地编辑。

## 1. 目标

Turn 进行中发出去的 follow-up 仍默认进等待队列、不立刻画 user 气泡。发出去之后用户能 **立刻看见** 队列卡，同时可以继续在输入框打下一句。

成功标准：

- 运行中 Enter 入队 → 卡出现，光标留在 composer，键进输入框。
- 空输入 `↑` 或 `/queue` → 卡聚焦，键进卡（与今日 `/queue` 相同）。
- 队列空 → 卡消失。
- 不把 Queue 卡做成 transcript 里的常驻预览条。

## 2. 状态

今日 `overlays.queue: Option<QueueState>` 表示「可见且抢键」。拆成：

| 状态 | `queue` | `focused` | composer | `modal_overlay_open`（就 Queue 这一项） |
| --- | --- | --- | --- | --- |
| Hidden | `None` | — | 收键 | 否 |
| VisibleUnfocused | `Some` | `false` | **收键** | **否** |
| VisibleFocused | `Some` | `true` | 不收键 | 是（与今日 `/queue` 相同） |

`QueueState` 增加 `focused: bool`。`Some` = 画卡。

更高层 permission / delete / rewind / help / resume / mcps / skills 仍先于 Queue。copy / status / model / rename 与 Queue **仍互斥**（同一底卡槽）。

## 3. 自动显示

触发只在 TUI `set_queue`，不新增 `OverlayCommand`。session_ui 入队路径保持今日：`view.set_queue`，**不要** 为了自动显示去 `Open(Queue)`（那会聚焦）。

对齐 Grok 边沿（`prev_len`）：

1. `queued.len() == 0` → Hidden，并把边沿钉成 0。
2. Hidden 且 `new_len > 0` 且（边沿为 0 **或** `new_len > prev_len`）且当前没有占用底卡/全屏的更高叠层 → **VisibleUnfocused**。选中刚入队的最后一条（用户刚发出去的那条）。**不** 改 `Focus::Input`。
3. 已是 VisibleUnfocused / VisibleFocused：只刷新列表；`selected` clamp；**不** 自动改 `focused`。
4. 用户 Esc 从 VisibleFocused 关卡 → Hidden，并 `reset_auto_show_edge`（下一轮入队还能再亮）。Ctrl+C 关卡同样 reset。
5. 因互斥卡或 slash/@ 暂时让出底卡：**不是** 用户关掉。记住 Yielded；那些叠层关掉后若 `queued.len() > 0` 且用户没有在此期间 Esc 关过队列，则回到 VisibleUnfocused。不要用「同长度不增长就不亮」把这次让出当成永久隐藏。

Steer / Ctrl+Enter 注入条也在 `queued` 里（`inject: true`），条数增长同样走自动显示。注入成功后该条离开；若队列空则关卡，否则卡留着。

权限卡开着时不抢底卡：入队仍进 `queued`（footer `queued N`），权限关掉后再按 §3.2/§3.5 决定是否亮卡。

## 4. 聚焦与还键

| 操作 | 结果 |
| --- | --- |
| 运行中 Enter / Ctrl+Enter 入队 | 自动 VisibleUnfocused（§3） |
| `/queue` 且队列非空 | VisibleFocused（空则仍 toast `queue empty`） |
| 空输入 `↑` 且队列非空 | 已可见则改为 Focused；Hidden 则打开 Focused。队列空仍是输入历史 |
| 点击队列卡某一行 | VisibleFocused，选中该行 |
| 卡 Focused 时 Esc | Hidden + reset 边沿；**不** 武装 rewind / clear |
| 卡 Focused 且选中最后一行再 `↓` | 变为 Unfocused，焦点回 composer（对齐 Grok Down off last row） |
| 卡 Unfocused 时 Esc | **不** 关卡；走今日 composer Esc 政策（clear / rewind 武装） |
| Send now 成功 | 关卡（与今日相同） |
| `e` Take | 关卡，文本进 composer（与今日相同） |

Unfocused 时 **不要** 把空 composer 的 Enter 当成 Send now。Send now 只在 VisibleFocused。空 composer + Ctrl+Enter / Ctrl+O 仍是提升队头（composer 语义，不依赖卡聚焦）。

Unfocused 时：字符、换行、提交、Tab、粘贴、Ctrl+Enter 全走 composer。`j`/`k`/`d`/`e` 当普通字符进输入框，不操作队列。

Focused 时：今日卡内键表不变（含 Ctrl+Enter 对选中行 `QueueSteer`）。footer 用队列 hint。Unfocused 时 footer 仍是 model · permission · 可选 `steer` · `queued N`，**不要** 换成队列 hint。

`modal_overlay_open`：仅 VisibleFocused 的 Queue 为真。Unfocused 时 Ctrl+D 空输入仍可 EOF；点击 transcript / 输入框不被卡吞掉。Focused 时点击窗外仍吞掉不关（与 copy 组相同）。

不新增 Ctrl-;。关掉 Unfocused 卡的办法：空输入 `↑` 聚焦再 Esc，或把队列清空。

## 5. 让出底卡

slash 下拉、`@` 下拉、copy/status/model/rename、全屏 modal：打开时 Queue 让出底卡（Yielded）。它们关掉后按 §3.5 恢复 Unfocused（若仍有排队且未 Esc 关过）。

`/queue` 在已是 Unfocused 时：只把 `focused=true`，不要先关再开把选中重置丢了。

## 6. 明确不做

- 不把 Queue 画进 transcript 当常驻预览条。
- 不抄 Grok dock 第二块布局、Ctrl-;、combine follow-ups、第一次 Send now toast。
- 不改默认 Queue 路由、延迟 echo、lease / Send now 语义。
- NullView：无卡。运行中 `/queue` 仍打印 `1. {preview}`。

## 7. 测试

- 运行中 Enter 入队：卡可见、`focused=false`、随后按字符进 composer、不 echo user。
- 再入一条：卡仍 Unfocused，选中新条。
- 空输入 `↑`：聚焦；Esc：关卡；再入队：又自动 Unfocused。
- Unfocused 时空 Enter **不是** Send now；Focused 时 Enter 是 Send now。
- Unfocused 时 footer 含 `queued N`、不含 `send now` hint。
- 队列空：卡关闭。
- slash 打开时卡让出；关掉 slash 且仍有排队：Unfocused 回来。
- `/queue` 把已可见的 Unfocused 变成 Focused。
- `modal_overlay_open`：Unfocused 为假，Focused 为真。
- NullView 无卡、不回归。
