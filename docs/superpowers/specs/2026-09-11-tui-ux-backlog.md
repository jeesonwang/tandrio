# TUI UX 缺口备忘

日期：2026-09-11  
状态：第二档 spec + plan 已写，未实现  
来源：对照 Grok Build / Codex 后的 TUI 审核。Resume 列表打磨见 `2026-09-11-tui-resume-picker-polish-design.md`。交互不一致见 `2026-09-11-tui-interaction-consistency-design.md`（已落地）。`/mcps` `/skills` 叠层见 `2026-09-11-tui-mcps-skills-overlay-design.md`（已落地）。以上都不在本表。

nanobuild 会话壳已经齐（顶栏、transcript 块、权限卡、rewind、resume 叠层、readline、Esc 双击）。不抄 dashboard、欢迎屏、多 agent、worktree、command palette、vim、keymap remap、theme live preview、statusline 脚本、图片粘贴、fork、plan mode。

视觉间距 A 档（全屏左右 inset + 圆角输入框）见 `2026-09-11-tui-outer-inset-design.md`。Codex 风 User 条 + 上下留白见 `2026-09-11-tui-user-bar-vpad-design.md`。B 档其余（模型名进输入框）尚未写 spec。

## 第二档能力（规格已写）

深度对齐 Grok/Codex（自动命名除外：标题默认第一句 User，只有 `/rename` 改）。实现顺序：chrome → copy/status/model → rename → `@` → queue。

| 项 | spec | plan |
| --- | --- | --- |
| 回放钟点、token 两档变色、8 行滚动条 | `2026-09-11-tui-transcript-chrome-design.md` | `../plans/2026-09-11-tui-transcript-chrome.md` |
| `/copy`、`/status`、`/model`（`[[models]]` 本地名单） | `2026-09-11-tui-copy-status-model-design.md` | `../plans/2026-09-11-tui-copy-status-model.md` |
| `/rename` + JSONL `session_meta` | `2026-09-11-tui-session-rename-design.md` | `../plans/2026-09-11-tui-session-rename.md` |
| `@` 文件芯片与提交时已读 | `2026-09-11-tui-file-mentions-design.md` | `../plans/2026-09-11-tui-file-mentions.md` |
| 队列窗格（改/删/重排/Send now） | `2026-09-11-tui-queue-pane-design.md` | `../plans/2026-09-11-tui-queue-pane.md` |
