# `/rewind` 只打开选择列表

日期：2026-09-24  
状态：待审核  
修订：非法参数先于 busy 拒绝；仅尾随空白仍打开 picker；保留 `OverlayOpen::RewindConfirm`；旧的 `unknown command: /rewind` 不再使用。  
范围：交互斜杠 `/rewind` 不再接受编号。回到某一轮仍用现有 picker 和确认卡。解析与 `session_ui` 共用，无头路径提交同一行时同样拒绝编号。  
参考：`crates/nanobuild/src/input.rs` 的 `SlashCommand::Rewind`，`session_ui/commands.rs` 的打开路径，`tui/slash.rs` 的幽灵字。  
取代：下列文档里把 `/rewind N` 或 `/rewind [N]` 写成用户入口的句子。内部 `SessionCommand::Rewind { target }`、rewind sidecar、压缩后仍可回到被丢掉的 user 轮次，仍以 `2026-09-18-compaction-strategy-design.md` 与 `2026-09-09-compaction-full-replace-design.md` 为准。

- `2026-09-16-tui-session-ui-layering-design.md` §5：有参数则 `Open(RewindConfirm)`
- `2026-09-11-tui-interaction-consistency-design.md` §4：幽灵字 ` [N]`
- `2026-08-23-session-tui-design.md` 斜杠表：restore to prompt N
- `2026-08-18-nanobuild-mvp-design.md` 斜杠列表：`/rewind [N]`
- `2026-09-07-tui-input-readline-design.md`：`/rewind` 的非法参数沿用旧报错

## 1. 背景

`/rewind 1` 把 `1` 当成 `User.prompt_index` 去 rewind 历史里查找。picker 不显示这个编号，会话里的编号也不按可见轮次从 1 排。找不到就固定报 `rewind target is not present in the remaining conversation; it may have been compacted`。只输入 `/rewind`，再在列表里选择，用的是该行自己的 `prompt_index`，可以成功。

## 2. 目标与非目标

### 目标

- 只输入 `/rewind` 时，与现在的无参数路径相同：有可回退的 user 轮次就打开 picker，默认选中最近一轮。
- `/rewind` 后面还有参数（`/rewind 1`、`/rewind 25`、`/rewind abc`、`/rewind 1 extra`）都拒绝。不打开 picker，不打开确认卡，不按编号查找。只有尾随空白时仍打开 picker。turn 进行中也先报非法用法。
- 拒绝文案与 `/new`、`/delete` 相同：`invalid usage for /rewind; usage: /rewind`，`SystemKind::Error`。
- 斜杠幽灵字去掉 ` [N]`。Tab 仍补成 `/rewind `。帮助文案仍是 `Rewind to a previous turn`。
- picker 里选中一轮并确认后，仍按该行的 `prompt_index` rewind。压缩前写入 sidecar 的轮次仍出现在列表里，选中后仍可回去。
- NullView 与现有测试保持无参数路径：`/rewind` 把 `pending_rewind` 设为最后一轮，随后 `y` / `n` 确认或取消。

### 非目标

- 不改 picker 的行内容、默认选中、确认卡，以及 `y` / `n` / Esc。
- 不在列表上打印 `prompt_index`。
- 不把参数解释成「列表第 N 行」或「往回 N 轮」。
- 不改 `run_rewind`、rewind journal、sidecar 合并，也不恢复工作区文件。
- 不改 Esc-Esc、无参数时的 busy 拒绝、空列表 `no rewind points recorded yet`。

## 3. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 编号参数 | 拒绝 | 编号是内部 `prompt_index`，列表不显示，输入 `1` 对不上可见的第一轮 |
| 拒绝形态 | `InvalidUsage { command: "/rewind", usage: "/rewind" }` | 与其它无参数斜杠命令同一句 |
| 无参数 | 打开 picker | 这是现在能选中历史消息并成功 rewind 的路径 |
| 确认目标 | 选中行的 `prompt_index` | 压缩后的历史轮次继续从列表回去 |
| `Open(RewindConfirm)` | 斜杠路径不再发送；变体和 TUI 处理保留 | 确认卡仍由 picker 在 TUI 本地切过去；测试仍直接打开确认卡 |

## 4. 解析与打开

`/rewind` 在 `trim_end` 之后没有其它空白分隔的参数，解析为不带目标的 `SlashCommand::Rewind`。`SlashCommand::Rewind` 去掉 `target` 字段。Tab 补出的 `/rewind ` 只有尾随空白，仍算无参数，打开 picker。

`/rewind` 后还有任何参数，包括 `/rewind 1 extra`，解析为 `InvalidUsage`。`session_ui` 走现有 `InvalidUsage` 分支：`view.system`，不 toast，不读 rewind 历史，不设 `pending_rewind`。这一支先于 `session_busy`。turn 进行中提交 `/rewind 1` 得到非法用法，不得到 busy 拒绝。无参数的 `/rewind` 在 busy 时仍用现有 rewind 拒绝文案。

无参数且有可回退轮次：`pending_rewind = Some(最后一轮的 prompt_index)`，再 `Open(RewindPicker { points })`。列表为空时仍报 `no rewind points recorded yet`。

picker 里按 Enter 切到确认卡，只改 TUI 本地状态，不发 `OverlayCommand`。确认后仍发 `RewindConfirm { target }`，`target` 来自当前选中行。runtime 用事件里的 target，并清掉 `pending_rewind`。`OverlayOpen::RewindConfirm` 和 TUI 对它的处理保留，测试仍可直接打开确认卡。斜杠命令不再发送它。

退役斜杠上的两句旧报错：非数字参数的 `unknown command: /rewind`（`SystemKind::Info`），以及按编号找不到目标时的 `rewind target is not present in the remaining conversation; it may have been compacted`。后一句只留在 actor。

## 5. 界面

`tui/slash.rs` 里 `/rewind` 的 `ghost` 改为 `""`。`/help` 命令行不再附带 ` [N]`。

README.md 与 README.zh-CN.md 各有两处要改：功能列表里的 `/rewind [N]`，以及后面那一段「跳过 picker，直接确认 `User.prompt_index`」和「target 不在 rewind 历史里时确认前拒绝」。编号入口和确认前按编号拒绝的用户说明删掉。保留：picker、默认最近一轮、压缩后仍可回到被丢掉的 user 轮次、确认卡不写入 transcript、成功 toast `rewound`、只截断会话历史、工作区文件不变、未完成事务从 journal 恢复。

## 6. 仍然保留的回退

`SessionCommand::Rewind { target: Option<u64> }` 与 `run_rewind` 保持按 `prompt_index` 在 rewind history 里截断。`parity_matrix::rewind_target_uses_prompt_index_not_user_ordinal` 继续用 `target: Some(2)` 证明压缩后能截到 u2 之前。这是 actor 命令，不是斜杠参数。

找不到目标时，actor 仍可返回 `rewind target is not present in the remaining conversation; it may have been compacted`。斜杠输入不再走到这句。

## 7. 测试

- `input.rs` 的 `parse_rewind_optional_target` 与 `session_ui_tests.rs` 里的同一组断言一起改。`parse_input("/rewind")` 与 `parse_input("/rewind ")` 都是无目标的 `SlashCommand::Rewind`。
- `parse_input("/rewind 1")`、`/rewind 3`、`/rewind abc`、`/rewind 1 extra` 都是 `InvalidUsage`，`command` 与 `usage` 都是 `/rewind`。
- 提交带参数的 `/rewind` 不打开 overlay，不 toast。system 文本为 `invalid usage for /rewind; usage: /rewind`，kind 为 Error。不再出现 `unknown command: /rewind`。
- turn 进行中提交 `/rewind 1` 仍是非法用法。无参数 `/rewind` 在 busy 时仍是现有 busy 文案。
- `tui/slash.rs` 的 `command_descriptions_follow_grok_build_style_without_renaming_commands` 里，`/rewind` 的 ghost 改为 `""`。帮助行不含 `[N]`。
- 无参数仍打开 picker。NullView 上 `/rewind` 然后 `y` 仍回退最近一轮，`n` 仍不启动 rewind。
