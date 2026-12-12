# Tandrio 输入、授权与会话恢复设计

2026-12-10 · 提案 · Tandrio 基线 `2cb3e7560f40`

建议首批分别修复三件事：选择哪个文件就把哪个文件交给模型，批准一次操作能看清授权范围，已经发送过长提示词的会话可以从列表恢复。这三项彼此独立。第二批再改善变更查看、文件搜索和命令行反馈。

`Ctrl+R` 已经打开自己发过的提示词列表，选中后回填编辑器。`/resume` 打开会话。`Ctrl+Y` 回插、`Ctrl+Z` 撤销、`Ctrl+Delete` 向右删词也已实现，作为以下方案的回归基线。[提示词列表](../../../crates/tandrio/src/tui/overlays/prompt_history.rs) · [编辑键与帮助](../../../crates/tandrio/src/tui/slash.rs)

## 参考实现与取舍

下表对照本地 Codex `90b9cdaa1fb2` 和 oh-my-pi `10dc0ddc68bb` 的源码。会话恢复一节另对照 pi `ff8cfd1f17f2`、Qwen Code `4e151380dc5a` 和 Grok Build `2bdd1d6a6369`。oh-my-pi 链接指向本地源码，行号按上述提交核对。其他参考源码链接固定到对应提交。

| 用户动作 | Codex | oh-my-pi | Tandrio 的选择 |
| --- | --- | --- | --- |
| 选择 `@` 文件 | 普通文件替换为路径文本，必要时加引号。可识别的图片单独附加。[路径替换](https://github.com/openai/codex/blob/90b9cdaa1fb2/codex-rs/tui/src/bottom_pane/chat_composer.rs#L2679) | 补全生成 `@` 引用，发送时解析带引号的路径并精确查找。找不到的名字可以作为正文。[补全](/Users/wjs/work/ossp/oh-my-pi/packages/coding-agent/src/autocomplete/mentions/sources/files.ts:50) · [读取](/Users/wjs/work/ossp/oh-my-pi/packages/coding-agent/src/utils/file-mentions.ts:47) | 精确找到文件且能读取时自动附加。找不到的名字按原文发送。 |
| 连续输入文件名 | 搜索会话跟随目录，结果携带 query，弹窗校验当前查询。[搜索会话](https://github.com/openai/codex/blob/90b9cdaa1fb2/codex-rs/tui/src/file_search.rs#L59) · [弹窗](https://github.com/openai/codex/blob/90b9cdaa1fb2/codex-rs/tui/src/bottom_pane/file_search_popup.rs#L70) | 模糊搜索等待 120 毫秒仍未完成时，先尝试展示当前目录的匹配项，再交付正式结果。模糊匹配为空时回退到目录列表。同一匹配等级内，脏文件排在最近文件之前，两者都排在其他文件之前。[渐进结果](/Users/wjs/work/ossp/oh-my-pi/packages/coding-agent/src/autocomplete/mentions/sources/files.ts:474) · [目录回退](/Users/wjs/work/ossp/oh-my-pi/packages/coding-agent/src/autocomplete/mentions/sources/files.ts:537) · [候选排序](/Users/wjs/work/ossp/oh-my-pi/packages/coding-agent/src/autocomplete/mentions/sources/files.ts:544) | 限时后台搜索，先显示缓存候选，截止时保留已找到的最佳候选。按匹配质量排序，同等匹配时加权。深层搜索正常完成或到达截止时间时，若无深层候选则回退到当前目录。 |
| 批准调用 | 按请求生成选项，文案写出当前命令、会话或将添加的前缀规则。[审批选项](https://github.com/openai/codex/blob/90b9cdaa1fb2/codex-rs/tui/src/bottom_pane/approval_overlay.rs#L888) | ACP 的部分缓存键按工具或操作类别生成。`bash` 按工具名缓存，粒度比 Tandrio 的具体授权目标更粗。[ACP 缓存键](/Users/wjs/work/ossp/oh-my-pi/packages/coding-agent/src/session/acp-permission-gate.ts:53) | `a` 沿用 Tandrio 的细粒度授权键，整体模式使用独立入口。 |
| 找回提示词或会话 | 输入历史可恢复当前会话的富文本；恢复选择器按页列会话，转录预览按需读取。[输入历史](https://github.com/openai/codex/blob/90b9cdaa1fb2/codex-rs/tui/src/bottom_pane/chat_composer_history.rs#L38) · [选择器](https://github.com/openai/codex/blob/90b9cdaa1fb2/codex-rs/tui/src/resume_picker.rs#L1252) · [预览](https://github.com/openai/codex/blob/90b9cdaa1fb2/codex-rs/tui/src/resume_picker_transcript_preview.rs#L27) | History 把选中的提示词放回编辑器。会话选择器另有标题索引，能先给出目录行再补内容。[History](/Users/wjs/work/ossp/oh-my-pi/packages/coding-agent/src/ui/overlays/pickers/history-search.tsx:34) · [标题索引](/Users/wjs/work/ossp/oh-my-pi/packages/coding-agent/src/session/session-index.ts:2) | 保留提示词历史和会话恢复两个入口。打开恢复列表时现场扫描会话目录，从日志计算恢复资格和标题。 |
| 检查修改 | 本轮 tracker 从已应用的补丁计算净差异。`/diff` 则单独查询 Git，能包含用户之前的改动。[本轮 tracker](https://github.com/openai/codex/blob/90b9cdaa1fb2/codex-rs/core/src/turn_diff_tracker.rs#L47) · [Git diff](https://github.com/openai/codex/blob/90b9cdaa1fb2/codex-rs/tui/src/get_git_diff.rs#L118) | 有前后内容的工具调用可按文件合并，过滤改回原样的文件，对 diff 计算和展示设上限。[变更卡片](/Users/wjs/work/ossp/oh-my-pi/packages/coding-agent/src/tools/file-changes.ts:64) | 首版提供已观察到的本轮文件清单。逐行 diff 需要可归属的前后内容。 |

## 第一批 · 正确性

### 1. 选中的文件准确进入模型请求

假设仓库同时有 `docs/design` 和 `docs/design notes.md`。今天选择后者，输入框显示完整路径，发送端却按空白拆词，可能把前者交给模型。普通提交和队列编辑都已经传递文本与图片跨度。建议让文件引用自身可以从文本还原，使用一个共享的编码和解析实现，供补全、回填与发送使用。[补全与提交](../../../crates/tandrio/src/tui/input_box.rs) · [提交数据](../../../crates/tandrio/src/ui/input_event.rs) · [附件读取](../../../crates/shell/src/session/mentions.rs)

- **补全产物。** 始终写入 `@"docs/design notes.md"`，行范围在引号外。两个端点的 `L` 前缀均可选，例如 `@"docs/design notes.md":3-8` 和 `@"docs/design notes.md":L3-L8` 都引用第 3 至第 8 行。引号内的 `\"`、`\\` 分别表示字面引号和反斜杠。文件名以数字后缀结尾也可消歧，例如 `@"notes:3"`。终端脚本可写 `tandrio -p 'Read @"docs/design notes.md":3-8'`。选中项、剪切回插和撤销仍按整个引用操作，图片保留原 `ImageSpan`。
- **枚举时保留文件身份。** Git 的 NUL 分隔输出逐项解码，目录遍历按原生路径组件取名，只转换平台真正的目录分隔符。Unix 的 `a\b.rs` 与 `a/b.rs` 要能分别选中。首版引用文本使用 UTF-8，候选省略无法无损表示的名字以及含控制字符的名字，禁止用替换字符或经显示层截断的标签读文件。Git 与非 Git 目录各跑一组同名冲突用例。[当前两条枚举路径](../../../crates/tandrio/src/tui/file_mentions.rs)
- **手写与旧历史。** `@src/lib.rs:2-3` 和 `@src/lib.rs:L2-L3` 都引用第 2 至第 3 行。旧式单行写法 `@src/lib.rs:3` 继续引用第 3 行。裸引用与同一行后续文字若能组成另一个现存文件名，例如上例手写 `@docs/design notes.md`，整段作为正文发送，用户可加引号指定目标。歧义检查仅限旧式裸引用、当前输入给出的路径及工作区允许读取的范围。邮箱、单独的 `@` 和转义的 `\@` 按正文处理。旧记录在被取出并重新提交时解析。
- **精确解析与正文回退。** 找不到文件时原样发送 `@` 文本。规则同样适用于带引号的名字、带扩展名或行号的路径，以及从补全选中后又被删除的文件。未闭合引号等无法解析的文本也原样发送。禁止按前缀或相似度换一个文件。若内容超限、为二进制或行范围无效，只跳过该附件，正文和其他可读附件照常发送。读取继续受工作区策略约束，非本地工作区沿用其读取能力边界。
- **行范围与读取凭据。** 行号从 1 开始，两端均包含。单行按起止相同处理。对同一次读取所得内容验证 `1 ≤ 起点 ≤ 终点 ≤ 文件行数`，越界、倒序或行号超出可表示范围时保留原文，并跳过该附件及其读取凭据。整份空文件有效，带行号的空文件引用无效。附件正文和读取凭据均使用同一个已校验范围。[当前切片与凭据](../../../crates/shell/src/session/mentions.rs#L204)
- **从普通发送到追问。** 在准备实际模型输入时，用一次受策略约束的读取生成附件正文和读取凭据。排队时保存引用，派发时按当时的工作区解析。普通发送、队列、steer 和 `-p` 都把未匹配的 `@` 文本交给模型。队列状态、提示词历史和 `-p` 退出码跟随实际发送结果。[普通回合](../../../crates/shell/src/session/turn.rs) · [steer](../../../crates/shell/src/session/steer.rs)

首批在本地 TUI、`-p`、它们派发的队列和 steer 上执行上述契约。扫描范围是用户实际输入的提示词或 skill 参数，跳过图片跨度、模板正文、工具输出和后台唤醒。ACP 的结构化内容和客户端收据沿用现有协议。[客户端接收路径](../../../crates/shell/src/session/actor.rs)

**验收。** 给两个前缀相同的文件写不同哨兵，对同一带引号的路径分别使用 `:3-8` 和 `:L3-L8`，检查 mock provider 收到的附件都是所选文件的第 3 至第 8 行，且读取凭据覆盖这六行。引用经过回插、历史回填和队列编辑后仍指向同一文件与行范围，历史里的 `:3` 仍可用。将缺失的裸路径、带引号的路径及入队后被删除的文件分别与有效附件混发，确认原文与有效附件都进模型请求。覆盖起点越界、终点越界、零行号、倒序范围和空文件，验证无效范围保留原文且不生成附件或凭据，整份空文件仍可附加。覆盖无权读取的路径、steer 接收情况以及 `-p` 在模型正常完成时返回 0。例 `quoted_mention_attaches_only_the_selected_range`、`missing_mention_is_sent_as_prose`、`out_of_bounds_mention_does_not_record_coverage`。

### 2. 审批卡片写清授权范围

本设计不在审批卡片上提供一键进入全局放行的入口。Tandrio 的 bypass 是整体权限模式，用户可以通过模式切换、设置、`/always-approve` 或 CLI 的 `--bypass` 明确开启。当前卡片的 `w / Always allow` 会切换到该模式。采用新设计后，旧 `w` 键让当前请求保持待处理。键盘、鼠标和行输入共用下列选项。[现有选项](../../../crates/tandrio/src/tui/card.rs) · [应答处理](../../../crates/tandrio/src/session_ui/commands.rs) · [CLI 模式](../../../crates/tandrio/src/cli.rs)

| 选项 | 用户可以预期的效果 |
| --- | --- |
| `y` Allow once | 只批准当前显示的请求 ID。 |
| `a` Allow for this session | 存在可复用 grant 时显示。授权目标以卡片上显示的工具与规范路径、完整命令或 MCP 服务器与工具名为准。MCP 授权只覆盖所显示服务器上的这一个工具，同服务器的其他工具仍须分别确认。长目标可以展开查看。授权只保存在实际执行会话的内存中，不落盘，会话结束即失效。 |
| `n` Deny | 拒绝当前调用并结束当前轮次。 |
| `c` Deny and tell it what to do differently | 输入希望模型改用的做法。提交后拒绝当前调用并结束当前轮次，再用这段指引作为新的用户消息开启下一轮。 |

这把 hooks/skills 的 session 规则所表达的「本会话内允许相同操作」直接开放到确认卡片。Tandrio 已有 `a` 和 `AllowSession` 路径，本次用它明确展示授权对象和有效期。展示和接收 `a` 都要检查请求可复用且携带 grant。上表的选项文案固定，卡片上随请求变化的授权目标从该 grant 生成。现有执行会话边界、硬性拒绝和仅限一次确认规则继续生效。过期、关闭或切换后的审批不能写入授权。ACP 有独立的记忆作用域与 wire ID，卡片改动针对 TUI 及其行输入。[TUI 请求与 grant](../../../crates/tandrio/src/permission_ui.rs) · [授权键](../../../crates/tools/src/permission.rs) · [ACP 选项与应答](../../../crates/acp/src/permission.rs)

**窄屏选项。** `a` 和 `c` 的完整文案优先换行，选项区高度跟随实际行数。窄到无法同时容纳所有选项时，选项区可滚动并保持键盘选中项可见。每个选项的续行与首行使用同一选中状态和点击区域。[现有选项渲染](../../../crates/tandrio/src/tui/card.rs#L380)

**输入替代做法。** 按 `c` 后在审批卡内打开独立输入框，原请求保持待处理。输入框接管键盘焦点，`y/a/n/c`、数字和 `j/k` 按普通文字输入。`Ctrl+C` 保留复制选中文本的行为。只有含非空白字符的指引可用 Enter 提交，空指引时保持输入框打开。指引输入框显示 `Esc back`，Esc 只返回审批选项，普通输入框里的草稿保留。审批选项显示 `Esc deny`，在选项界面重新按 Esc 才拒绝当前调用。消费已用于切换或提交的按键，按住 Esc 或 Enter 产生的重复事件不能触发返回后的选项，也不能提交下一张卡片。[现有审批按键](../../../crates/tandrio/src/tui/overlays/permission.rs#L105) · [现有复制键](../../../crates/tandrio/src/tui/overlays/permission.rs#L457)

`c` 绑定到发起调用的会话、轮次和审批请求，存在活动模型轮次时显示。这类审批如果仅可单次批准，就提供 `y`、`n`、`c`。发起调用的会话调度器以同一次应答校验并消费审批请求，同时登记该轮次的待派发指引。每个旧轮次最多接受一条待派发指引，过期、重复或指向其他会话的提交不产生新的用户消息。[现有审批应答](../../../crates/tandrio/src/session_ui/commands.rs#L385)

**结束当前轮次。** `n` 和 `c` 都记录当前调用为拒绝，按现有规则跳过同批尚未开始的调用，收齐已发起调用的结果，再以 `PermissionDenied` 结束当前轮次。`n` 只负责拒绝并结束当前轮次。`c` 由同一个会话调度器在旧轮次以 `PermissionDenied` 完成收尾后消费指引，先于已有队列和后台唤醒派发，作为同一会话下一轮的一条普通用户消息。已有排队消息保持彼此的顺序，普通追问的 steer 或排队设置均不改变这条规则。收尾期间如果关闭或删除会话、取消胜出，或旧轮次因收尾失败以其他状态结束，则清除待派发指引。父会话和子会话使用同一规则。[现有批次拒绝测试](../../../crates/shell/tests/tool_lifecycle.rs#L874) · [批次终态](../../../crates/shell/src/session/tool_calls.rs#L5826) · [会话调度边界](../../../crates/shell/src/session/actor.rs#L4428)

**卡片详情。** 显示 `a` 时，优先沿用卡片上已清楚显示的授权目标，省略重复的 `Applies to` 行。仅在现有内容无法明确授权范围时，用 `Session approval: …` 补充说明。MCP 卡片在服务器名和工具名下用 `Current arguments: …` 显示本次调用参数。例如授权目标为 `notes / search_notes`，参数行只描述当前这次查询。超出卡片可用空间时截断并标记省略。展开后可查看更长的参数预览和 `a` 对应的授权范围。如果参数仍超过底层预览上限，展开状态继续标明省略。首版仅支持展开查看，左右方向键不用于调节授权范围。[MCP 审批预览](../../../crates/tools/src/preview.rs#L122) · [MCP 参数预览上限](../../../crates/tools/src/presentation.rs#L115)

oh-my-pi 的 ACP 可以把一条 `bash` 命令显示在审批提示里，但 `Always allow` 的缓存键只有 `bash`。同一 ACP 会话内，后续所有可复用该缓存的 `bash` 命令都会跳过重复审批，和原命令内容无关。Tandrio 的 `a` 必须用现有 `PermissionGrant` 的完整命令匹配。文件调用按工具和路径匹配。MCP 使用 `PermissionGrant::McpTool`，服务器名、工具名和配置指纹三项都要匹配。[oh-my-pi 的键生成](/Users/wjs/work/ossp/oh-my-pi/packages/coding-agent/src/session/acp-permission-gate.ts:53) · [oh-my-pi 的缓存命中](/Users/wjs/work/ossp/oh-my-pi/packages/coding-agent/src/session/session-tools.ts:1464) · [Tandrio 授权键](../../../crates/tools/src/permission.rs#L40)

**工作区信任来源。** 本地 TUI 与 `-p` 按实际执行会话的规范化工作区根目录查找用户级信任设置，或使用宿主对同一工作区身份的明确可信绑定。工作区配置、hook、skill、模式切换和 CLI 权限参数均不能授予工作区信任。信任应在会话绑定时解析，并在首次审批判定和执行前复核时按当前绑定与信任状态计算，覆盖父子会话。目录切换、信任撤销或无法解析目录身份时重新判定。Codex 的参考是先从可信配置来源解析项目的信任状态，再决定是否加载项目配置。[Codex 项目信任来源](https://github.com/openai/codex/blob/90b9cdaa1fb2/codex-rs/config/src/loader/mod.rs#L1546)

**不受信任目录兜底。** 既有硬性拒绝继续生效。对本来需要审批的操作，不受信任或未知状态强制使用「每次都问」。这个判定优先于静态 `Allow`、记忆的允许、会话授权、AUTO、bypass 和其他自动放行入口，首次判定和执行前复核共用同一优先级。只有当前请求的有效单次确认可以通过。卡片和行输入均不接受 `a`，`c` 属于拒绝。无交互确认入口时，需确认的调用按拒绝处理。界面显示实际生效的「每次都问」模式。[首次许可判定](../../../crates/shell/src/session/tool_calls.rs#L3119) · [执行前复核](../../../crates/shell/src/session/tool_calls.rs#L3236)

**验收。** 在受信任目录批准本会话 `write_file · a.rs`，本会话内相同调用自动通过，写 `b.rs`、改用 `edit_file` 或结束会话后重新询问。对一条需要审批的 `bash` 命令按 `a`，验证重复同一命令可以复用授权，而另一条需要审批的命令仍会询问。触发一次带长参数的 MCP 调用，验证卡片显示本次参数的截断预览，展开可查看参数详情，按左右键或展开均不改变授权范围。在同一会话中对 `notes / search_notes` 按 `a` 后，以不同参数再次调用 `search_notes` 应复用授权，调用同一服务器的 `notes / create_note` 应再次询问。覆盖独立子会话、fork、MCP 配置变化、迟到的应答和旧 `w` 键。在不受信任目录分别尝试通过模式入口启用 bypass 或复用 `a`，验证同一操作连续两次都要确认。例 `session_grant_matches_exact_bash_command`、`session_grant_expires_when_session_ends`、`mcp_session_grant_does_not_cover_other_tools_on_the_same_server`、`mcp_approval_previews_current_call_arguments`、`untrusted_workspace_asks_on_every_call`。

信任验收另覆盖静态 `Allow`、已记忆的允许、已有会话 grant、AUTO 和 `--bypass -p`。在首次判定后撤销信任，验证执行前复核要求单次确认。检查硬性拒绝及卡片上显示的实际模式。

验证 `y/a/n/c` 的按键、鼠标和行输入入口。按 `c` 输入 `Inspect the file in read-only mode first.`，验证被拒绝的调用未执行，旧轮次以 `PermissionDenied` 结束，mock provider 随后在同一会话的新轮次中收到恰好一条普通用户消息。已有排队消息、后台唤醒或启用普通追问的 steer 时，指引仍是下一轮的输入，原队列顺序不变。按 `n` 验证拒绝并结束轮次，该应答不派发新消息。覆盖窄屏完整文案、续行点击与选中项、MCP 授权目标与本次参数清楚区分、卡片已显示授权范围时省略重复说明，以及参数超过底层预览上限后展开仍显示省略。输入指引时覆盖快捷键字母和数字、复制选区、纯空白指引、Esc 返回及 Esc／Enter 按键重复。另覆盖迟到或重复提交、子会话目标、仅允许单次确认的卡片，以及收尾期间的取消、关闭、删除和失败。例 `deny_with_guidance_starts_the_next_turn`、`deny_without_guidance_ends_the_turn`、`cancel_during_denied_turn_cleanup_discards_guidance`。

### 3. 长提示词会话也能列出和恢复

`--resume` 从最前 64 条记录找用户预览，`/resume` 扫元数据会跳过超过 64 KiB 的单行，正式加载器允许单行 16 MiB。一个首条提示词为 70 KiB 的会话能按 ID 打开，却可能从两个列表入口消失。恢复资格应取决于有效用户回合，标题只是展示字段。[最近会话](../../../crates/chat/src/session_id.rs) · [预览读取](../../../crates/chat/src/session_preview.rs) · [正式读取上限](../../../crates/chat/src/persist.rs) · [选择器](../../../crates/tandrio/src/session_ui/overlay_build.rs)

**2026-12-10 决定。** 每次打开 `/resume` 都重新扫描会话目录，从当前 JSONL 计算恢复资格与标题。本次不扩展 `.manifest.json`，也不为恢复列表新增持久化索引。

pi 现场枚举 JSONL，流式读取日志，提取会话名和首条提示词，并按批次发布列表。Qwen Code 的轻量列表直接读取 JSONL，小文件全读，大文件各读取首尾 64 KiB，抽查未见有效消息时保留 `unknown`。Grok Build 现场扫会话目录后读取持久化的 `summary.json`，最近会话路径可以排除 headless。Tandrio 采用现场枚举与分批展示，并以当前 JSONL 和正式加载规则逐个核实资格。[pi 目录扫描](https://github.com/earendil-works/pi/blob/ff8cfd1f17f2/packages/coding-agent/src/core/session-manager.ts#L953) · [pi 日志提取](https://github.com/earendil-works/pi/blob/ff8cfd1f17f2/packages/coding-agent/src/core/session-manager.ts#L804) · [Qwen Code 轻量读取](https://github.com/QwenLM/qwen-code/blob/4e151380dc5a/packages/harness/core/src/services/transcript/session-catalog.ts#L389) · [Grok Build 列表](https://github.com/xai-org/grok-build/blob/2bdd1d6a6369/crates/codegen/xai-grok-shell/src/session/storage/jsonl/mod.rs#L281) · [Grok Build 近期筛选](https://github.com/xai-org/grok-build/blob/2bdd1d6a6369/crates/codegen/xai-grok-shell/src/session/storage/jsonl/mod.rs#L343)

1. **统一读取与判错规则。** 资格扫描与正式加载器共用 JSONL 解码和校验规则，包括单行正文的 16 MiB 上限、LF／CRLF 边界、支持的版本、旧版本坏行与坏尾行的容错、v4 结构及记录校验。移除前 64 条和单行 64 KiB 的预览限制。找到首个用户回合后继续校验余下记录，读取结果区分可恢复、无有效用户回合、不可读。扫描只收集列表所需字段和校验状态。标题和转录预览可按显示需要截断。[当前预览限制](../../../crates/chat/src/session_preview.rs#L230) · [正式读取与校验](../../../crates/chat/src/persist.rs#L1449)
2. **现场计算资格与标题。** `--resume` 和 `/resume` 共用工作区、根会话资格及排序规则，选择器额外排除当前会话。图片独占输入也算用户回合，只有启动与环境记录的会话继续隐藏。标题优先取日志中的有效显式重命名，其次取当前日志中首个有效用户回合的摘要，最后回退 `Untitled session`。压缩时保留显式重命名元数据。未命名会话如果压缩后只保留第二个用户回合，下次打开列表时用第二条生成摘要。活动时间相同时沿用文件名倒序。[选择器](../../../crates/tandrio/src/session_ui/overlay_build.rs) · [压缩保留的用户回合](../../../crates/chat/src/compact.rs)
3. **Headless 分页。** 无 ID 的 `--resume` 默认排除 headless 会话，`/resume` 在单独的 `Headless` 页列出以 `-p` 创建的会话。选择器默认打开 `Sessions` 页，浏览列表时用 Tab 或点击页签切换，并在界面上标出当前页。搜索只过滤当前页，切换页时清空查询并收起预览。新会话在日志元数据中记录创建来源，恢复原会话或重写日志时保留该来源。旧日志缺失来源时沿用原来的列表和无 ID 恢复资格。符合原工作区校验的 headless 会话可用 `--resume <id>` 恢复。[CLI 恢复入口](../../../crates/tandrio/src/cli.rs#L164)
4. **扫描与展示。** 选择器打开时启动后台扫描，分批显示已确认的列表项，用会话 ID 固定选中项。上下方向键移动选中项，`→` 显式展开并加载该会话的转录预览，`←` 收起，Enter 恢复选中的会话。预览结果只更新当前打开的选择器中仍展开的同一会话。当前页尚无可显示条目且扫描未完成时显示 `Scanning sessions…`。扫描完成后，空页显示 `No sessions` 或 `No headless sessions`，有会话但搜索无匹配时显示 `No matching sessions`。关闭弹窗或切换工作区后丢弃旧扫描结果。无 ID 的 `--resume` 从新到旧核实当前工作区的根会话，先排除明确属于 headless 的候选，再按读取结果跳过无有效用户回合的会话。遇到挡在首个可恢复会话之前的不可读候选时报告错误，并提示可按 ID 选择其他会话。选择器仍列出其他正常会话，并提示部分历史不可读。[现有选择器按键](../../../crates/tandrio/src/tui/overlays/resume.rs#L32)

**验收。** 正式加载、无 ID 的 `--resume` 和 `/resume` 使用同一组夹具，核对三种读取结果与入口各自的筛选规则。覆盖首条提示词为 70 KiB、首个有效用户回合在第 65 行以后、恰好到 16 MiB 的 LF 与 CRLF 记录、超限一字节、图片独占和空启动。覆盖旧版本允许跳过的坏行与坏尾行、有效用户回合后的 v4 坏记录和不支持的版本。重命名、压缩、回退、同尺寸重写或删除后再次打开列表，验证资格和标题来自当前日志，扫描本身不写入 `.manifest.json`。当较新的有效会话由 `-p` 创建时，无 ID 的 `--resume` 选中最新交互会话，`Headless` 页列出该 `-p` 会话，显式 ID 通过原工作区校验后仍能打开它。来源缺失的旧会话仍能从原入口恢复。例 `long_first_prompt_is_resumable_from_both_entry_points`、`resume_eligibility_matches_loader_after_first_user_message`、`reopening_resume_picker_reads_current_session_logs`、`resume_without_id_skips_headless_sessions`、`unreadable_newest_candidate_is_reported`。

界面验收覆盖 Tab 和点击切换页签、搜索仅过滤当前页、加载与两类空状态。移动选中项时不加载转录预览，显式展开时加载；切页或收起后返回的旧预览不影响当前行。

## 第二批 · 变更查看、补全与运行反馈

### 本轮修改清单

右栏保留一行摘要，点击打开 `Changes this turn`；键盘和窄屏用 `/changes` 打开同一面板，入口列在 `/help`。每行显示路径、增加／修改／删除／未知，能取得行数时显示 `+n −m`。清单按路径排序并可滚动，Esc 回到原输入位置。区分正在加载、无已记录修改和快照不可用。面板说明覆盖范围为本轮写入和编辑工具记录的文件。[快照与观察器](../../../crates/tools/src/changes.rs) · [本轮快照存储](../../../crates/shell/src/session/changes/turn_diff.rs) · [右栏](../../../crates/tandrio/src/tui/rail.rs)

首版消费当前绑定父会话的 `TurnDiffSnapshot`。在子会话界面打开面板时，在标题下显示 `Parent session · <name>`，没有可用名称时显示父会话 ID。按快照所属轮次显示 `Current turn` 或 `Last completed turn`。新轮次开始后，在对应快照到达前显示加载状态。切换会话或开始新轮时跟随新快照，丢弃过期更新。工作区中用户原有的修改、任意 shell 写入都不能从 Git 状态推断为本轮贡献。逐行 diff 另行交付，前提是能在工具执行时保存有界的前后内容，并识别期间的其他写入者。面板为只读，回退操作走已有 `/rewind` 检查点及冲突处理流程。[父会话快照绑定](../../../crates/tandrio/src/tui/rail.rs#L18) · [工作区检查点](../../../crates/chat/src/rewind.rs)

**验收。** 同一文件改两次只列一行；工作区原先的脏文件或单独由 shell 写入的文件不会冒充已观察修改。在子会话中打开面板，校验父会话名称或 ID 与快照归属一致，覆盖进行中、轮次完成和新轮次等待快照时的状态。另覆盖无行数、乱序快照、窄屏和非 Git 目录。例：`changes_panel_shows_only_observed_turn_files`。

### 大工作区文件补全

设计基线中，首次打开补全会在 UI 调用链等待 Git，超时后退回目录遍历，先截取 5,000 个文件再按查询排名。文件补全改为使用短期缓存的后台搜索。[补全入口](../../../crates/tandrio/src/tui/app/completion.rs) · [枚举与排序](../../../crates/tandrio/src/tui/file_mentions.rs)

首版采用 1.5 秒深层搜索时限、25 条候选显示上限、2 秒目录缓存有效期和 100 个目录范围的缓存上限，均参考 oh-my-pi 的对应设置。深层搜索时限可按测量调整。[oh-my-pi 常量](/Users/wjs/work/ossp/oh-my-pi/packages/coding-agent/src/autocomplete/mentions/sources/files.ts:27) · [目录缓存](/Users/wjs/work/ossp/oh-my-pi/packages/coding-agent/src/autocomplete/mentions/sources/files.ts:204) · [目录淘汰](/Users/wjs/work/ossp/oh-my-pi/packages/coding-agent/src/autocomplete/mentions/sources/files.ts:234) · [模糊搜索](/Users/wjs/work/ossp/oh-my-pi/packages/coding-agent/src/autocomplete/mentions/sources/files.ts:463) · [候选上限](/Users/wjs/work/ossp/oh-my-pi/packages/coding-agent/src/autocomplete/mentions/sources/files.ts:534)

- **后台搜索。** 枚举、匹配和排序都在 UI 调用链之外执行。深层搜索复用现有忽略规则和匹配规则，在搜索范围内的全部合规文件中匹配，只维护有界的最佳候选供显示。输入完整路径仍走工作区的精确解析，即使该文件未出现在候选中。到达截止时间时停止深层搜索，保留截止前已找到的最佳候选。截止后才产生的深层候选以及已取消任务的结果均丢弃。等待期间仍可继续输入、移动光标和退出补全。
- **同等匹配时加权。** 候选先按现有规则判断是否匹配，再按匹配质量排序。质量相同时，有未提交修改的文件优先，其次是本会话最近读写过的文件，同一优先级内沿用现有顺序。两个信号同时存在时按未提交修改处理。脏文件信号取自当前 Git 工作区的状态，最近文件信号取自当前会话的读写记录。Git 状态在后台获取，排序使用当次可用的信号。候选资格由匹配结果决定，权重只影响已匹配候选的顺序。[oh-my-pi 的 Git 状态](/Users/wjs/work/ossp/oh-my-pi/packages/coding-agent/src/autocomplete/mentions/sources/vcs.ts:281) · [oh-my-pi 的信号接入](/Users/wjs/work/ossp/oh-my-pi/packages/coding-agent/src/autocomplete/mentions/engine.ts:86) · [oh-my-pi 的排序比较](/Users/wjs/work/ossp/oh-my-pi/packages/coding-agent/src/autocomplete/mentions/sources/files.ts:544)
- **无匹配时回退到当前目录。** 深层搜索正常完成或到达截止时间时，只要深层候选为零且查询仍有效，就按查询对当前目录直接子项的名称做浅层匹配，覆盖深层枚举可能漏掉的合规点文件和目录名。缓存中有完整且有效的目录条目时直接复用，否则在后台对当前目录做一次非递归读取。浅层匹配可以在深层搜索截止后完成，沿用同一查询编号和排序规则，候选总数最多 25 条。[oh-my-pi 的目录名称匹配](/Users/wjs/work/ossp/oh-my-pi/packages/coding-agent/src/autocomplete/mentions/sources/files.ts:274) · [oh-my-pi 的目录回退](/Users/wjs/work/ossp/oh-my-pi/packages/coding-agent/src/autocomplete/mentions/sources/files.ts:537)
- **短期缓存。** 按工作区和目录范围保存已完成的扫描结果，仅在进程内复用。每组工作区和目录范围占一个条目，最多缓存 100 个条目。条目写入 2 秒后过期，写入新条目时先清理过期条目，仍超限时淘汰最早写入的条目。弹窗打开期间，同一范围的查询可复用进行中的遍历或有效缓存。重新打开弹窗时启动新遍历，确保新结果反映新增、重命名和删除的文件。只有启动新遍历时才主动取消上一轮遍历。编辑查询、关闭弹窗或切换输入框会使旧查询失效。
- **候选更新。** 每次查询分配递增编号，并绑定当前工作区和父或子输入框。输入或光标改变补全目标、关闭弹窗或切换工作区及输入框时，旧候选立即失去选择资格。已有符合当前查询及目录范围的缓存候选时，立即将其显示为本次查询的候选。后台结果到达后整体替换。若深层搜索到达截止时间且无匹配，浅层回退也未找到候选，则保留本次查询仍然有效的缓存候选。编号、工作区或输入框与当前查询不符的结果直接丢弃。
- **选中项与发送。** 更新候选时按精确文件路径保留选中项。如果路径仍存在且匹配，即使新排名跌出前 25 名，也为该项保留 25 个显示名额中的一个，直到用户移动选择。此时按排名至多再显示 24 条其他候选。路径失效或不再匹配时清除原选中项。等待新结果时显示 `Searching…`，包括等待浅层匹配时。有有效选中项时，Enter 补全该路径。显示 `Searching…` 且没有可选项时，Enter 保留当前输入并继续等待。按 Esc 退出补全后，再按 Enter 正常发送。查询在深层搜索结束后发布候选，触发目录回退时则等浅层匹配完成。查询结束且无可选项时，才显示 `No matching files` 并沿用普通发送。[现有补全取项](../../../crates/tandrio/src/tui/app/completion.rs#L90) · [现有 Enter 分支](../../../crates/tandrio/src/tui/app/input.rs#L407)

**验收。**

- **规模与延迟。** 用同一组十万条合成路径做改动前后测量，记录首次结果时间、搜索完成时间和输入到重绘的 p95。验证枚举顺序在 5,000 以后的匹配文件仍可找到，候选显示最多 25 条，未列出的完整路径仍能按工作区规则精确解析。
- **排序与目录回退。** 对同等匹配的文件，分别以 Git 状态和当前会话的读写记录验证脏文件和最近文件排在普通候选之前。验证权重无法让不匹配的文件出现在候选中，或让较弱的匹配排在较强匹配之前。分别让深层搜索正常返回空结果和零候选超时，验证两者都能给出当前目录内匹配的点文件和目录名，且总数最多 25 条。无可用目录缓存时验证只额外读取一次当前目录，再验证两层均无匹配或当前目录为空时显示 `No matching files`。
- **等待与过期。** 用可控的慢枚举器验证等待时仍可输入、移动光标和退出。让枚举器先给出部分匹配再超过截止时间，验证直接显示截止前的最佳候选，且丢弃截止后才产生的深层候选。输入 `a`、`ab`、`a` 时复用同一次遍历，让第一次 `a` 的结果最后返回，验证它被丢弃。覆盖取消、切换工作区及输入框后的迟到结果，验证关闭弹窗使旧查询失效，启动新遍历才主动取消旧遍历。浅层匹配晚于深层截止时间返回时，验证当前查询能接收结果，已失效的查询丢弃结果。
- **选中与按键。** 让后台结果替换缓存候选，并使原选中项跌出前 25 名。验证包含保留项在内仍只显示 25 条，Enter 补全原先选中的精确路径。等待且无可选项时按 Enter，确认输入留在编辑器，再按 Esc 和 Enter 验证正常发送。覆盖深层超时后浅层匹配尚未完成时继续显示 `Searching…`，并按等待时的 Enter 规则处理。两层结束后分别验证有效缓存候选的保留，以及无可选项时显示 `No matching files` 并允许正常发送。
- **缓存与刷新。** 验证同一目录范围短期复用扫描，命中候选时先显示缓存结果，再由当前查询的后台结果替换。用可控时钟验证 2 秒过期，并在 100 个条目均未过期时写入第 101 个，确认只保留 100 个条目且最早写入的条目被淘汰。再次查询过期或被淘汰的范围时，验证重新扫描。新增、重命名及删除文件后立即重新打开弹窗，验证后台重新扫描并正确更新候选。

### `-p`、配置和重试反馈

| 场景 | 建议行为与验收 |
| --- | --- |
| 最终答案写入 stdout 失败 | `Completed` 和 `WaitingUser` 的写入与 flush 都成功才可返回 0。Unix 下 `BrokenPipe` 在收尾完成后按 `SIGPIPE` 默认行为终止，shell 将其表示为退出状态 `141`。其他 stdout 错误退出 1，尽可能向 stderr 给出诊断。验证 stderr 写失败时仍能消费轮次结束事件并完成收尾。[Tandrio 输出](../../../crates/tandrio/src/headless.rs) |
| `--config` 用错入口 | `--config` 供 `--acp-login` 使用。其他入口收到该参数时，在加载配置前退出 2。[CLI 契约](../../../crates/tandrio/src/cli.rs) |
| 429 或短暂网络故障 | sampler 计算一次实际等待时长。安排重试时先在重试状态中记录该时长和等待开始时间，再向会话发布请求 ID、重试序号、上限、等待信息和安全的原因类别。TUI 由这份状态计算剩余等待时间，例如 `Rate limited · retry 2/3 in 4s`。`-p` 每次安排重试时向 stderr 写一行。序号统计原始请求之后的重试。日志省略 provider 原始响应正文。[sampler](../../../crates/sampler/src/actor.rs#L1036) · [会话事件](../../../crates/shell/src/session/turn.rs#L2529) · [TUI 状态行](../../../crates/tandrio/src/tui/turn_status.rs#L145) · [oh-my-pi 的 stderr](/Users/wjs/work/ossp/oh-my-pi/packages/coding-agent/src/modes/print-mode.ts:405) |

退避结束、sampler 发起下一次请求时，按请求 ID 和重试序号结束倒计时，TUI 转回等待响应。该状态切换发生在 provider 返回响应之前。轮次结束、取消、切换会话或请求被替换时清除对应状态，丢弃旧请求或旧序号的事件。验收用可控时钟验证 `Retry-After`、记录的等待时长和倒计时，并让第二次请求在退避结束后继续等待 provider，确认界面已经退出 `in 0s`。再覆盖最终失败、取消、成功及请求被替换。[当前流开始事件](../../../crates/sampler/src/actor.rs#L1141)

`141` 是 Tandrio 自行选择与 shell 惯例对齐的结果（`128 + SIGPIPE(13)`）。oh-my-pi 在退出前等待输出 drain，提供的是写入完成的参考。[oh-my-pi 输出](/Users/wjs/work/ossp/oh-my-pi/packages/coding-agent/src/modes/print-mode.ts:135)

实现时，Unix 的 `-p` 在写入、flush 和收尾期间保持忽略 `SIGPIPE`，把 stdout 的 `EPIPE` 记为待处理结果。等会话关闭、子任务收尾和剩余事件处理完成后，由 CLI 顶层将 `SIGPIPE` 恢复为 `SIG_DFL`，确保当前线程可接收该信号，再向自身重新发送 `SIGPIPE`。进程由系统按信号终止，shell 报 `141`。验收同时检查子进程确由 `SIGPIPE` 终止、shell 看到 `141`，以及退出前已执行收尾。

#### 配置缺失与损坏

- **配置文件缺失。** 普通 TUI 和 `-p` 读取用户目录里的 `.tandrio/config.toml`，ACP 从所选状态目录读取同一相对路径，每次启动各读取一份 TOML。自动查找返回 `NotFound` 时使用空文件配置，按已有的环境、CLI 和默认值规则正常启动。[普通启动读取](../../../crates/tandrio/src/config/mod.rs#L83) · [ACP 启动读取](../../../crates/tandrio/src/config/mod.rs#L97) · [Codex 文件配置读取](https://github.com/openai/codex/blob/90b9cdaa1fb2/codex-rs/config/src/loader/layer_io.rs#L150)
- **TOML 解析失败。** 返回 `InvalidData`，程序在启动会话前以非零状态退出。损坏的文件留在原处，不创建备份，也不回退到默认配置继续启动。从同一次文件读取保留来源路径，以解析器 `span()` 计算从 1 开始的行列，缺少跨度时回退到 `1:1`。诊断使用解析器的 `message()`，其中的原始配置值和凭据必须先脱敏。Codex 的 `ConfigLoadError` 使用 `message()` 生成结构化诊断，其文件读取层的日志还会直接格式化解析错误。Tandrio 的输出统一使用脱敏后的诊断。[Tandrio 文档解析](../../../crates/tandrio/src/config/document.rs#L16) · [Codex 诊断格式](https://github.com/openai/codex/blob/90b9cdaa1fb2/codex-rs/config/src/diagnostics.rs#L71) · [Codex 解析器消息](https://github.com/openai/codex/blob/90b9cdaa1fb2/codex-rs/config/src/diagnostics.rs#L123) · [Codex 读取层日志](https://github.com/openai/codex/blob/90b9cdaa1fb2/codex-rs/config/src/loader/layer_io.rs#L168)
- **启动诊断出口。** 普通和 ACP 启动入口共用同一份安全诊断，在运行期日志初始化之前也能记录一次 error 级事件。已有独立启动日志出口时记录到该出口，并向 stderr 输出一行 `{文件路径}:{行}:{列}: {错误信息}`。没有独立出口时，该行 stderr 同时作为启动错误日志。stderr 与日志均省略 TOML 原文、错误行摘录、原始解析错误链和凭据，ACP 的诊断也走 stderr。[普通启动错误出口](../../../crates/tandrio/src/lib.rs#L371) · [ACP 启动错误出口](../../../crates/tandrio/src/acp_factory.rs#L846)
- **合并后校验失败。** 当前按实际生效值追溯来源。由 TOML 字段造成的错误，用同一份 `ConfigDocument` 的字段跨度定位文件和行列。由环境或 CLI 覆盖造成的错误，标明对应来源。如果错误只在多个来源组合后出现，报告合并校验错误及可定位的来源。将来若引入多个文件层，再按实际合并顺序逐层复查，优先报告首个能定位的具体文件和字段。Codex 的逐层复查用于它已有的配置栈。[Tandrio 配置文档与跨度](../../../crates/tandrio/src/config/document.rs#L9) · [Codex 分层错误定位](https://github.com/openai/codex/blob/90b9cdaa1fb2/codex-rs/config/src/diagnostics.rs#L207)

**验收。** 普通 TUI、`-p` 和 ACP 分别覆盖默认路径缺失、TOML 语法错误、文件可解析但有效配置校验失败。损坏用例在出错行放入英文凭据哨兵，验证非零退出、未启动会话、诊断包含路径和行列、stderr 及日志均无哨兵，并确认原文件内容完整且未创建备份。覆盖启动日志未初始化时的单行 stderr，以及独立启动日志的脱敏。校验失败用例分别验证文件字段定位、环境或 CLI 来源，以及只能定位到来源组合的错误。

## 交付顺序

1. **文件引用、审批卡、会话恢复各自作为独立改动。** 文件引用先用同名前缀文件在 provider 请求端锁定复现，再贯通编辑器与派发。审批验证匹配授权、信任降级、`n` 的轮次结束和 `c` 在调度边界的优先派发。会话恢复先统一读取上限和判错语义，再用历史格式夹具核对 CLI 和 TUI 的现场扫描结果。
2. **先发布 `/changes` 的文件清单，再扩展搜索和运行反馈。** stdout 失败、配置加载诊断和重试事件可分别发布。逐行 diff 单独评估存储和来源；大仓库补全先保留同一工作负载的前后测量。

所有新增测试名称、夹具正文和断言消息优先使用英文；涉及 Unicode、空格和特殊字符的路径保留对应测试数据。
