# TUI Codex 风 User 条与上下留白

日期：2026-09-11  
状态：已实现  
范围：User 行改成 Codex 那种 `› ` 前缀 + 折行悬挂 + 更明显底色；屏幕上下各 1 行（矮窗口不留）。状态行贴着输入框上沿，中间不空行。  
参考：Codex `UserHistoryCell` 的 `› ` / `  ` 与 12% 白混底；Grok `outer_vpad` 在 `height <= 16` 收掉；Grok 状态行紧贴 composer 的 `╭`。  
姊妹：`2026-09-11-tui-outer-inset-design.md`（左右 inset，已落地）。不替代 transcript chrome 钟点 spec。

## 1. 目标与非目标

### 目标

- User 正文行左侧 `› `（U+203A + 空格），折行悬挂两个空格。
- User 底色比今日 `#1B1F27` 更抬一点，扫一眼能从 assistant 正文里分开。权限卡仍用原来的面板底，不跟 User 条共用。
- 复制 / 划选跳过 `› ` 和悬挂空格，只出用户原文。
- 高 ≥ 16：顶、底各空 1 行。status 贴着输入框 `╭` 上沿，不另插空行。
- 高 < 16：不加垂直 pad，20×6 / 40×10 布局不被吃掉。

### 非目标

- 不画 Grok 那种 `┃` 左边条。
- 不给 User 块再叠一层「色块内上下空行」（scrollback 已有 `gap_after`；再加会让连续 User 变得很稀）。
- 不把模型名搬进输入框，不加 `You` 标签。
- 不改权限卡形态（仍是 `┃` 强调条）、工具 `›`/`⌄`/`◆`、输入框里现有的 `› ` 提示符。

## 2. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 前缀 | 与输入框相同的 `› `，历史行用 DIM+BOLD | Codex 提交后的回放就是 dim `› `；和 composer 同一符号 |
| 折行 | 先按「内容宽 − 2」折，再给首行加 `› `、续行加 `  ` | 和 Codex wrap-then-prefix 一致 |
| 复制 | 前缀 `SpanRole::ToolIndicator`，走现有 chrome skip | 不必新 role |
| 底色 | `USER_BG = #2A2F38`（仅 User 行） | 约等于深色底上 12% 白。权限卡继续用 `PERMISSION_BG = #1B1F27`。选中条是另一层 overlay，不拿来卡 User 条亮度 |
| 垂直 pad | `height >= 16` 才 1 | 对齐 Grok `SHORT_TERMINAL_ROWS = 16` |
| 状态行与输入框 | 紧贴，不插空行 | Grok 截图里 `Thinking…` 下面直接是 `╭`；分隔靠输入框上边框 |
| 权限/slash tiny | 不加 vpad | 这两档已经在抢行 |

## 3. User 行

`painted_user`：

- `inner = show_time ? content_width(width) : width`
- `wrap_w = inner.saturating_sub(2).max(1)`（`inner < 2` 则不加前缀）
- `wrap_plain` 之后插入前缀 span（无 `source_range`，`ToolIndicator`）
- 有钟点时再 `apply_timestamp`，pad 目标是 `wrap_w + 2`

首行：`› ` + 正文 + 右钟点。续行：`  ` + 正文。整行 `USER_BG`。

## 4. 屏幕垂直

`outer_vpad(height)`：`height >= 16 → 1`，否则 `0`。

Normal 模式可分配高度 = `height - 2 * vpad`。`stack_screen`：`y` 从 `vpad` 起，底留 `vpad`。status 的下一行就是 input，中间不插 spacer。Grok 在 scrollback 和 turn status 之间才空 1 行（nanobuild 已有条目 `gap_after`）。

PermissionTiny / SlashTiny 不加 vpad。overlay 卡放不进 base transcript 时，把已经堆好的 fallback 按 Tiny 再 `stack_screen` 一次（vpad=0，收回的行加给卡），保留 composer，不要只改 `mode` 标签。

## 5. 测试

- `outer_vpad(80×24 的高 24) == 1`，`outer_vpad(10) == 0`，`outer_vpad(16) == 1`。
- `allocate_screen(80, 24)`：header.y == 1；有 status 时 `input.y == status.bottom()`。
- `allocate_screen(20, 6)`：header.y == 0。
- overlay 失败的 80×16 permission/slash：mode 是 Tiny，第一段 `y == 0`，input 仍在，最后一段 `bottom() == 16`。
- 宽屏 echo User：内容列先是 `›`，正文从 `› ` 之后开始；折行续行前两个空格。
- 划选 / 复制不含 `›`。
- 现有 header 行 0、`hello-gutter` 第 2 列是 `h` 的断言改成跟 header 区域 / 前缀对齐。

## 6. README

不改。
