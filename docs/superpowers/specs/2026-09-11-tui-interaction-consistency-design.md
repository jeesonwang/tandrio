# TUI 交互不一致修复

日期：2026-09-11  
状态：已实现  
修订：`/rewind` 的幽灵字改为空。见 `2026-09-24-rewind-picker-only-design.md`。  
范围：`2026-09-11-tui-ux-backlog.md` 里「交互不一致」整表。不包含第二档能力，不包含工作树上的 `/mcps` `/skills` 叠层。  
参考：Grok Build / Codex 同位置手势；nanobuild 已有 8 行卡片叠层、Esc 关叠层、权限单键。

## 1. 目标与非目标

### 目标

- `/help` 在交互 TUI 打开快捷键 + 命令叠层，不再把目录 dump 进 transcript。
- 权限卡 Esc 拒绝（与 `n` 相同）。
- `/always-approve`、`/accept-edits` 再跑一次切回关。
- README 写上权限键 `w`。
- 斜杠：命令名模糊匹配、描述子串、输入盒参数幽灵字。
- `/quit` 作为 `/exit` 隐藏别名。
- footer 随叠层 / 焦点换 hint。
- Ctrl+R 打开 resume。
- 叠层开着时 Ctrl+D 不 EOF。
- resume / rewind / slash / help 的 PageUp / PageDown 把选中滚一页。

### 非目标

- `/copy`、`/status`、`/model`、`@`、rename、回放时间戳、队列编辑、token 变色、8 行滚动条。
- 改 `/mcp` `/skill` 命令名或 MCP/Skills 叠层。
- Grok `Ctrl+.` 专属帮助和弦以外再做 keymap remap、vim、palette。

## 2. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 帮助形态 | `/resume` 同款卡片；TUI 承接则不 dump | 已有 picker；Codex 两列全屏超出本仓库 |
| 打开帮助 | `/help`；空输入 `?`；`Ctrl+.` | Codex `?`、Grok `Ctrl+.`，斜杠入口保留 |
| 无 TTY / NullView | 仍 `system` 打 `session <id>` + 命令表 | 测试与假视图不断 |
| 权限 Esc | 提交 `n` | 与 rewind/delete Esc 取消一致；不搬 Grok 焦点停滚动区 |
| 模式开关 | 命令是 toggle；bypass 与 accept-edits 独立 | 再跑一次切回；关 bypass 后若 accept-edits 仍开则 footer 显示它 |
| `/quit` | 解析成 Exit，不进 `/` 菜单 | 与 `/clear` → `/new` 相同隐藏别名 |
| 斜杠匹配 | `/` 原表顺序；前缀优先；否则命令名大小写无关子序列；针长 ≥ 3 再匹配 help 子串 | `/ex` 仍只中 `/exit`；`/ae` 能中 `/accept-edits`；`/skip` 中 always-approve |
| 幽灵字 | 仅当 buffer 是选中命令前缀：补全剩余命令名 + `ghost` | 不写进 buffer；Tab 仍用 `tab` |
| Ctrl+R | 发出 `Line("/resume")`；权限/delete/rewind 开着时吞掉 | 走现有 picker 路径 |
| Ctrl+D | 权限/delete/rewind/picker/help 开着时忽略 | 空输入 EOF 只在无模态叠层时 |
| 翻页步长 | `MAX_BODY_ROWS`（8），两端 clamp | 与卡片可视行一致 |
| footer | 叠层 hint 在左，`model · permission · queued` 仍在右 | 空闲 footer 不变 |

## 3. `/help` 叠层

`SessionView::set_help_overlay(Option<HelpOverlay>) -> bool`。`TuiView` 返回 true；默认 false 后走今日 dump。

```text
Help
  session <id>
  Keyboard
    Esc                dismiss overlay; empty input arms rewind / clear
    Esc Esc            rewind or clear draft
    Enter              submit
    Shift+Enter        newline
    Tab                complete slash / focus scrollback
    ↑/↓                move overlay or cursor
    PageUp/PageDown    page overlay or transcript
    Ctrl+C             cancel turn
    Ctrl+D             exit when input is empty
    Ctrl+R             resume session
    Ctrl+Z             undo
    ?                  this help (empty input)
    y / a / w / n      permission once / session / always / deny
  Commands
    /help              …
```

优先级（输入）：权限 > delete > rewind > session picker > **help** > slash。Esc 关帮助，不武装 rewind。↑↓/`j`/`k`/滚轮/PageUp/PageDown 移动选中。Enter / 其它键吞掉。Paste 吞掉。Ctrl+C 关帮助并仍发 `CtrlC`。

打开帮助时关掉 session picker。权限/delete/rewind/picker 打开时清掉 help。

## 4. 斜杠匹配与幽灵字

`SlashEntry` 增加 `ghost: &'static str`：

- `/compact` → ` [focus]`
- `/rewind` → `""`
- `/mcp` → ` [reconnect <server>]`
- `/skill` → ` <name>`
- 其余 `""`

输入盒在光标位于末尾且斜杠叠层开着时，把 `slash_ghost(buffer, selected)` 画成 DIM，不进入 `buffer`。

`/always-approve` / `/accept-edits` 的 help 改为 Toggle 措辞。

## 5. footer hint

| 状态 | hint |
| --- | --- |
| 权限 | `y once · a session · w always · n/Esc deny` |
| delete | `y delete · n/Esc cancel` |
| rewind picker | `↑/↓ · Enter · Esc` |
| rewind confirm | `y rewind · n/Esc cancel` |
| resume pending delete | `y delete · n cancel` |
| resume | `type to filter · d delete · Enter · Esc` |
| help | `↑/↓ · Esc close` |
| slash | `↑/↓ · Tab · Enter · Esc` |
| scrollback 焦点 | 今日已有 `↑/↓ select · ←/→ fold · Tab/Esc input` |
| 空闲 | 无 hint |

## 6. 测试要点

- `parse_input("/quit")` → Exit；斜杠菜单仍无 `/quit`
- `/always-approve` 两次后 `bypass() == false`；accept-edits 同理
- 权限 Esc → `Line("n")`
- `/ae` 匹配 `/accept-edits`；`/skip` 匹配 always-approve；`/ex` 仍只 `/exit`
- `/comp` 输入行能看到 `act [focus]` 幽灵字；buffer 仍是 `/comp`
- 空输入 `?` 与 `Ctrl+.` 发 `/help`；有草稿时 `?` 插入字符
- Ctrl+R 发 `/resume`；权限开着时不发
- picker/help 开着且输入空，Ctrl+D 不是 Eof
- 10 条 rewind picker 上 PageUp 把 selected 减 8 并 clamp
- TUI `set_help_overlay` 画出 Keyboard / Commands，Esc 关闭且 transcript 无 dump
- NullView `/help` 仍 dump 命令表

## 7. README

两语种：权限键 `y/a/w/n` 与 Esc 拒绝；`/quit`；`/always-approve` `/accept-edits` 可关；`/help` 叠层、空输入 `?`、Ctrl+R。
