# 按访问路径动态发现 AGENTS.md

日期：2026-08-23  
状态：已确认

## 目标

会话启动后，工具第一次访问初始 cwd→git 根链之外的目录时，发现尚未加载的 `AGENTS.md`，以 **路径-only** system reminder 通知模型；模型自行决定是否 `read_file`。

## 对齐与收窄

对齐 Grok Build 的 `AgentsMdTracker` 语义，并补上其生产路径未接线的缺口。第一版只认文件名 `AGENTS.md`。

| 项 | 行为 |
| --- | --- |
| 启动 | home `~/.nanobuild/AGENTS.md`（可用 `NANOBUILD_HOME` 覆盖）在前，然后 git 根→cwd 的 `AGENTS.md` 拼进 system prompt |
| 无 git 根 | 启动只读 cwd；**运行时发现关闭** |
| 运行时 | 从访问路径向上走到 git 根，最多 10 层；目标不在 git 根下则跳过 |
| 文件名 | 只认 `AGENTS.md`（不扫 `AGENT.md` / `CLAUDE.md` / rules 目录） |
| 注入 | 只报路径，不注入正文；独立 `SystemReminder` |
| gitignore | **仅运行时**跳过命中仓库根 `.gitignore` 的文件；启动扫描不过滤 |
| 去重 | canonicalize 后的路径；启动已注入的不再提醒 |
| compact | 清已提醒/已扫描目录，保留启动集合，下次访问再报 |
| resume | 从历史 discovery reminder 重建已提醒集合 |

## 非目标

Claude/Cursor 兼容、`.grok/rules/`、把规则接到 tool output、注入正文、无 git 时仍发现子目录。
