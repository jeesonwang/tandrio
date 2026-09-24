# 队列：输入框上方的轻量列表

日期：2026-09-20  
状态：已选定 Codex 式轻量列表，待实现  
范围：排队 follow-up 的 **TUI 绘制与抢键**。入队后在 turn status 和 composer 之间画一份无边框列表，不弹 `Queue` 底卡。  
参考：Codex `pending_input_preview.rs`（`• Queued follow-up inputs` + `↳` 暗斜体、无框、叠在 composer 之上）；nanobuild `tui/overlays/queue.rs`、`TuiView::set_queue`、`allocate_screen`。  
姊妹 spec：`2026-09-11-tui-queue-pane-design.md`（`e`/`d`/`j`/`k`/Send now/Ctrl+C）；`2026-09-19-follow-up-queue-steer-design.md`（默认 Queue、延迟 echo）；`2026-09-20-queue-pane-unfocused-auto-show-design.md`（Hidden / Unfocused / Focused 与 auto-show 边沿）。本文覆盖 **画什么、Esc 是否关掉、Queue 是否还占底卡槽**。路由、lease、echo 不变。  
不抄：Codex 双队列三段标题、`⌥ + ↑` / `⇧ + ←` 取回最后一条、Grok `#1` 紫色行、Grok dock、第一次 Send now toast。不在列表单元格里改字；`e` 用 composer，保存时原位写回（见 `2026-09-21-queue-edit-in-place-design.md`）。  
修订：条目正文 `FG` 斜体、旁注 `steer` / `steering` / `editing` 用 `WRITING`、不再画 `skill` 旁注，见 `2026-09-21-tui-queue-list-color-design.md`。`•` / `↳` / hint / `SLASH_SEL` 底仍以本文 §3 为准。  
修订：Ctrl+C 不再 Hidden / 丢队；列表留在 Unfocused，见 `2026-09-21-tui-ctrl-c-keep-queue-design.md`。  
修订：普通 Ctrl+C 改为拼回 composer，列表随空队列消失，见 `2026-09-22-tui-ctrl-c-restore-queue-design.md`。  
修订：聚焦 footer 去掉 `Ctrl+Enter steer`。Unfocused 且 turn 正在跑时，空 Enter / 空 Ctrl+Enter 是 Send now 队头。列表聚焦时 Ctrl+Enter / Ctrl+O 为 noop。见 `2026-09-19-follow-up-queue-steer-design.md`（2026-09-22 修订）。编辑中的空 Enter 仍不发送。  
修订：状态行与 queue list 之间增加 todo 带。矮终端先把 todo 带压到 0，再压缩 `queue_list`。见 `2026-09-23-todo-write-design.md`。  
修订：绘制改为圆角卡片，标题嵌在上边框，未聚焦提示嵌在下边框，最多 5 条，滚轮滚动卡片，颜色来自 `queue_palette`。见 `2026-09-24-tui-queue-card-design.md`。本文 §2 的高度、滚动条和 §3 的无框标题被该文覆盖。抢键、FIFO、Esc 与底卡槽仍以本文为准。

## 1. 目标

Turn 进行中发出去的 follow-up 仍默认进等待队列、不立刻画 user 气泡。发出去之后用户立刻看见 **输入框上方的轻量列表**，同时可以继续在 composer 打下一句。

成功标准：

- 运行中 Enter 入队 → 列表出现，无圆角框、无 `Queue` 标题；光标留在 composer。
- 空输入 `↑` 或 `/queue` → 同一份列表聚焦，键进列表（`e`/`d`/`j`/`k`/Enter Send now）。
- 聚焦后 `e` 把选中条全文放进 composer，**行留在原下标**；Enter 原位保存，不 append。见 `2026-09-21-queue-edit-in-place-design.md`。
- 队列空 → 列表消失。
- 不把队列画进 transcript。

## 2. 布局

垂直顺序（有排队时）：

```
transcript
[底卡：slash / @ / copy / status / model / rename，与今日相同]
turn status          ⠋ Waiting for response…    8.0s  Ctrl+C stop
queue list           • Queued follow-up inputs
                     ↳ please also fix the tests
                     ↳ and then run cargo test          steer
                       ↑ to review
composer             ╭─────────────────────────────────╮
                     │›                                │
                     ╰─────────────────────────────────╯
footer
```

Queue **不再**走 `layout_card`，不再占用 copy/status/model/rename 那张底卡槽。那些卡互斥关系不变。

高度：1 行标题 + 最多 8 行条目 + Unfocused 时 1 行 hint。条目超过 8 行时只滚条目区（标题和 hint 不动）；Focused 且 `n > 8` 时条目区右侧画现有 overlay 滚动条。

矮终端：`allocate_stacked_screen` 不够高时 **先压缩 `queue_list`（可到 0）**，再把 composer 压到最少 3 行。不要先砍 input 再留着完整列表。

## 3. 绘制

Unfocused（入队自动出现；键还在 composer）：

| 行 | 文案 | 样式 |
| --- | --- | --- |
| 标题 | `• Queued follow-up inputs` | `•` 与空格 DIM；标题 FG |
| 条目 | `  ↳ {preview}` | `↳` DIM；preview DIM + italic。旁注 `steer` / `steering` / `skill` 仍为 DIM 正体，贴在 preview 后（与今日卡内旁注同一套规则：steer 盖过 skill） |
| hint | `    ↑ to review` | 整行 DIM。仅 Unfocused 且队列非空 |

Focused：同一标题和条目；**不**画 `↑ to review`。选中行用现有 `SLASH_SEL` 底，无 `(●)` 圆点。未选中行无底。Unfocused **不**画选中底（内部仍记住 `selected`，聚焦后用）。入队和条数增长时内部选中 **最后一条**（刚打的）。空输入 `↑` / `/queue` **不要**改成队头：聚焦后高亮仍在最后一条，因此 `e` 编辑刚打的，Enter Send now 也发刚打的（不是 FIFO 队头）。点某一行则选中该行。Send now 的对象永远是选中条，与 09-11 相同。

不画：圆角边框、标题 `Queue`、Grok `#1` 前缀、Codex `⌥ + ↑ edit last queued message`。

steer 与 queue 仍是一条 FIFO，不拆成 Codex 的「after next tool call / end of turn / follow-up」三段。

## 4. 状态

`overlays.queue: Option<QueueState>` 表示列表是否存在；`QueueState.focused` 决定抢键。

| 状态 | `queue` | `focused` | 画列表 | composer | `modal_overlay_open`（就 Queue） |
| --- | --- | --- | --- | --- | --- |
| Hidden | `None` | — | 否 | 收键 | 否 |
| VisibleUnfocused | `Some` | `false` | 是 | **收键** | **否** |
| VisibleFocused | `Some` | `true` | 是 | 不收键 | 是 |
| Yielded | `Some`（记住） | `false` | **否** | 收键 | 否 |

`Some` 不再等于「画底卡」。

## 5. 自动显示

仍只在 TUI `set_queue` 触发，不要为了显示去 `Open(Queue)`。边沿与 `2026-09-20-queue-pane-unfocused-auto-show-design.md` §3 相同：

1. `queued.len() == 0` → Hidden，边沿钉 0。
2. Hidden 且条数从 0 增长（或边沿 0 且 `new_len > 0`），且当前没有更高叠层 → VisibleUnfocused。内部选中最后一条。不改 `Focus::Input`。
3. 已是 Unfocused / Focused：刷新列表，`selected` clamp，不自动改 `focused`。条数增长时选中新的最后一条。
4. 让出层关掉后：只要 `queued.len() > 0` 且没有更高叠层 → **VisibleUnfocused**。已有 `Some`（Yielded）则清 yielded；入队时被挡住从未 `Some` 则 **auto-show**。不要用「同长度不增长就不亮」把让出当成永久隐藏。

Steer / Ctrl+Enter 注入条同样走自动显示。

## 6. 聚焦与按键

| 操作 | 结果 |
| --- | --- |
| 运行中 Enter / Ctrl+Enter 入队 | VisibleUnfocused |
| `/queue` 且队列非空 | VisibleFocused（空则仍 toast `queue empty`） |
| 空输入 `↑` 且队列非空 | 已可见则 Focused；Hidden 则打开 Focused。队列空仍是输入历史 |
| 点击某一行 | VisibleFocused，选中该行 |
| Focused 时点击 composer | VisibleUnfocused，焦点回输入框；该次点击不插入字符 |
| Focused 时点击 transcript | VisibleUnfocused，再按今日 scrollback 点击 |
| Focused 时 Esc | **VisibleUnfocused**（列表仍在）。不武装 rewind / clear |
| Focused 且选中最后一行再 `↓` | VisibleUnfocused，焦点回 composer |
| Unfocused 时 Esc | **不**关列表；走今日 composer Esc（clear / rewind 武装） |
| `e` 编辑 | 行留在原位；全文进 composer；已有草稿 stash。编辑中挡住 drip-feed。Enter 原位保存，Esc 放弃并还草稿；若当时无 running 再 `start_next_queued`。见 `2026-09-21-queue-edit-in-place-design.md` |
| Send now 成功 | 剩余 → Unfocused；空 → Hidden |
| Ctrl+C | Hidden（整队丢掉，与今日相同） |

没有「关掉非空 Unfocused 列表」的键。列表一直亮到队列空，或被更高叠层 Yielded。

Unfocused、turn 正在跑、不在 `e` 编辑时，空 composer 的 Enter 与 Ctrl+Enter / Ctrl+O 是 Send now **队头**。没有 running 时不要把空 Enter 当成 Send now。选中条的 Send now 只在 VisibleFocused。

Unfocused：字符、换行、提交、Tab、粘贴、Ctrl+Enter 全走 composer。`j`/`k`/`d`/`e` 当普通字符进输入框。

Focused：↑↓ 选中、`j`/`k` 重排、`d` 删、`e` 进入原位编辑、Enter Send now 选中条、PageUp/Down。Ctrl+Enter / Ctrl+O 是 noop，不是 `QueueSteer`，也不是 Send now。leased 行规则不变。编辑会话中 composer Enter / Esc / Ctrl+Enter 见 queue-edit-in-place spec。

Footer：Unfocused 仍是 model · permission · 可选 `steer` · `queued N`。Focused：

- 宽：`↑/↓ · j/k reorder · e edit · d delete · Enter send now · Esc back`
- 窄：`Enter send · Esc back · ↑↓ · j/k · e · d`

不要写 `Esc close`：Esc 只取消聚焦，列表仍在。

不新增 `⌥ + ↑` / `⇧ + ←`。取回编辑只走聚焦后的 `e`（选中哪条取哪条）。Help Keyboard：

- 增加 `empty ↑` → `focus queued follow-ups`
- Esc 行改为 `dismiss overlay or unfocus queue; draft arms clear; empty input arms rewind`
- 不写 Alt+Up

## 7. 让出

slash、`@`、copy/status/model/rename、权限卡、全屏 modal 打开时：列表不画（已有则 Yielded；还没有则保持 Hidden）。它们关掉后按 §5.4：只要仍有排队就 VisibleUnfocused。

`/queue` 在已是 Unfocused 时：只把 `focused=true`，不要重建把选中丢掉。

## 8. 明确不做

- 不把队列画进 transcript。
- 不抄 Codex 双队列三段、`⌥ + ↑ edit last queued message`、终端探测、`⇧ + ←` 兜底。
- 不抄 Grok `#1` 行、dock、Ctrl-;、combine follow-ups、第一次 Send now toast。
- 不在列表里原地改字。
- 不改默认 Queue 路由、延迟 echo、lease / Send now actor 语义。
- NullView：无列表。运行中 `/queue` 仍打印 `1. {preview}`。

## 9. 测试

- 运行中 Enter 入队：画出 `Queued follow-up inputs` 与 `↳` preview，无 `Queue` 标题、无圆角框；`focused=false`；随后按字符进 composer；不 echo user；hint 含 `↑ to review`。
- 再入一条：仍 Unfocused，内部选中新条，无选中底。
- 空输入 `↑`：聚焦最后一条，出现选中底，hint 消失，footer 含 `Esc back` 不含 `Esc close`；Esc：回到 Unfocused，列表仍在，hint 回来。
- Unfocused、有 running、不在编辑：空 Enter 是 Send now 队头。没有 running 时空 Enter 不是 Send now。Focused 时 Enter 是 Send now 选中条。Focused 的 Ctrl+Enter 不是 Send now，footer 不含 `Ctrl+Enter`。
- Focused `e`：composer 得到全文；该行仍在原下标；列表 Unfocused。编辑中 turn 结束不开下一轮；Enter 原位保存后若无 running 则开队头。见 `2026-09-21-queue-edit-in-place-design.md`。
- 不存在 `⌥ + ↑` / `⇧ + ←` 取回路径；Unfocused 按 `e` 把字母打进 composer。
- slash 打开时列表不画；关掉 slash 且仍有排队：Unfocused 回来（入队发生在 slash 开着时、当时没有 `Some` 也要 auto-show）。copy/status 打开时同样让出；Queue 不再因为 copy 而走「同一底卡槽互斥关掉」。
- Help 含 `empty ↑` / unfocus queue；不含 Alt+Up。
- `/queue` 把已可见 Unfocused 变成 Focused。
- Focused 时点击 composer：回到 Unfocused，光标在输入框。
- `modal_overlay_open`：Unfocused 为假，Focused 为真。
- 队列空：列表关闭。
- NullView 无列表、不回归。
