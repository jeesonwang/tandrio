# TUI UX 缺口备忘

日期：2026-09-11  
状态：记录，未排期  
来源：对照 Grok Build / Codex 后的 TUI 审核。Resume 列表打磨见 `2026-09-11-tui-resume-picker-polish-design.md`，不在本表。`/mcps` `/skills` 叠层在工作树上，规格见 `2026-09-11-tui-mcps-skills-overlay-design.md`，也不在本表。

nanobuild 会话壳已经齐（顶栏、transcript 块、权限卡、rewind、resume 叠层、readline、Esc 双击）。下面只记**两边都有、这边还缺或行为不一致**的点。不抄 dashboard、欢迎屏、多 agent、worktree、command palette、vim、keymap remap、theme live preview、statusline 脚本、图片粘贴、fork、plan mode。

## 交互不一致

| 项 | 现状 | Grok / Codex |
| --- | --- | --- |
| `/help` | 自称 keyboard shortcuts，只往 transcript 打斜杠表 | Codex `?` 两列 overlay；Grok `Ctrl+.` |
| 权限 Esc | 无绑定，只能 `n` | Grok 把焦点停到滚动区；Codex Esc 取消 |
| `/always-approve` `/accept-edits` | 只能开不能关 | Grok 再跑一次切回 ask |
| README 权限键 | 只写 `y/a/n` | 代码已有 `w` Always |
| 斜杠匹配 | 前缀匹配，无参数幽灵字 | 模糊匹配 + 描述 |
| `/quit` | 规格第一版故意没有 | 两边都是 `/exit` 别名 |
| footer | 固定 `model · permission` | 随 overlay / 焦点换 hint |
| Ctrl+R | 空着（不做 redo） | Grok 开 resume |
| picker 里 Ctrl+D | 全局当成空输入 EOF | 应留给叠层或忽略 |
| PageUp / PageDown | resume / rewind / slash 吞掉无分页 | 可后做「选中滚一页」 |

## 第二档能力

| 项 | 现状 | 备注 |
| --- | --- | --- |
| `/copy` 最后一条回复 | 只有拖选复制；Ctrl+C 是取消 turn | Codex `/copy`、Grok `/copy` |
| `/status` / `/session-info` | 散在 header/footer，`/help` 才露 session id | 一张卡即可 |
| `/model` | 只能启动旗标 / 配置 | 两边都有列表切换 |
| `@` 文件提及 | 无 | 两边都有下拉 |
| 会话标题 | 永远第一句 User | Grok 自动命名 + `/rename` |
| 回放时间戳 | 回放 `time: None` | resume 后右侧钟点空白 |
| 队列可编辑 | 只能看 `queued N` | Grok pane / Codex Tab+preview |
| token 阈值变色 | header 纯文本 | Grok 接近压缩阈值变色 |
| 8 行卡无滚动条 | 多会话只能靠把选中滚进视口 | 有过滤后压力会小一些 |
