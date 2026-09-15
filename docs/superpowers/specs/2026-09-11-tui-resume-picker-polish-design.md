# TUI Resume 列表打磨

日期：2026-09-11  
状态：已实现；展示形态被后续规格取代  
范围：`/resume` 叠层的副标题、即输即滤、列表内删除。  
参考：Grok Build session picker（相对时间、substring 过滤、`d` 再 `y`）；Codex resume picker（相对时间、键入即搜）。  
修订：2026-09-14，展示改为浮窗，见 `2026-09-14-tui-modal-window-design.md`。相对时间（折叠行右侧短串）、只搜标题、`j`/`k` 不进查询、`d` 再 `y` 删除其它会话、删空文案，本文仍有效。2026-09-15：时间分组（Today / This week / Older）以 modal-window spec 为准，不再画组头；会话可 `←`/`→` 展开 Codex 详情块。同日晚：Resume 近全屏、详情不内滚，见 `2026-09-15-tui-resume-fullscreen-design.md`。

## 1. 目标与非目标

### 目标

- 每行副标题从会话 UUID 改为相对时间（文件 mtime，与列表排序同源）。
- 打开列表后直接打字，按标题大小写无关子串过滤。
- `d` 再 `y` 删除选中的**其它**会话（JSONL + sidecar），刷新列表；不是当前会话的 `/delete`。

### 非目标

- 不分页、不做内容全文搜索、不展开 Recap 卡。近全屏浮窗（仍用 nanobuild chrome，不是 Codex 无边框 picker）见 fullscreen spec。
- 不在副标题里显示 cwd / branch / model / token。
- 不从列表删除当前会话（本来就不在列表里）。
- 不批量 GC 历史 Untitled（仍只藏不删）。
- 不把 `j` / `k` / `d` 写进过滤串（与导航、删除手势共用键）。

## 2. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 时间来源 | JSONL `mtime`，打开列表时格式化一次 | 与 `list_session_paths` 排序一致；打开后不跳动 |
| 文案 | Grok 桶：`just now` / `Nm ago` / `Nh ago` / `Nd ago` / `Nmo ago` | 中英混排 TUI 里 Grok 这套最短 |
| 过滤字段 | 只匹配 `title`（首条 User） | 匹配 `ago` 会全中 |
| `j` `k` | 始终移动选中，两端 clamp | 刚修好的导航；`json` 仍能靠子串 `son` 命中 |
| 删除手势 | 与 Grok 相同：`d` 武装，`y` 确认，`n` / Esc / 其它键解除 | 不复用当前会话 `/delete` 卡（那会退出 TUI） |
| 删盘 | `remove_session_artifacts`，不走当前 actor `Delete` | actor Delete 删的是当前会话并准备退出 |
| 删空 | 关闭叠层，提示 `no previous session to resume` | 与「打开时没有任何可恢复会话」同一句 |

## 3. 相对时间

`format_time_ago(modified, now)`：

| 间隔 | 文案 |
| --- | --- |
| `now < modified` 或 `< 60s` | `just now` |
| `< 60min` | `{n}m ago` |
| `< 24h` | `{n}h ago` |
| `< 30d` | `{n}d ago` |
| 其它 | `{n}mo ago`（`days/30`，至少 1） |

`resume_picker_entries` 在列出时写入 `SessionPickerEntry.detail`。TUI 仍用现有 `plain_selection_row_with_detail`（标题 + 暗色副标题）。

## 4. 过滤

`SessionPickerState` 持有完整 `entries`、`query`、以及**可见列表**下标 `selected`。

- 无修饰的可打印字符（除 `j` `k` `d`，以及武装删除时的 `y` `n`）追加到 `query`。
- Backspace 删一个 Unicode 标量；query 已空则无操作。
- 粘贴进叠层时写入 `query`（去掉控制字符），不再整段丢弃。
- 匹配：`title.to_lowercase().contains(query.to_lowercase())`。
- query 变化后把 `selected` clamp 到可见范围；可见为空时 `selected = 0`，Enter / `d` 无操作。
- Esc：武装删除 → 解除；否则 query 非空 → 清空 query 并恢复完整列表；否则关闭叠层。
- 卡标题：默认 `Resume session · type to filter · d delete`；有 query 时 `Resume session · “{query}”`。

## 5. 列表内删除

- `d`：对当前可见选中行武装删除；可见为空则忽略。移动选中（↑↓ / `j` `k` / 滚轮）解除武装。
- 武装时标题：`Delete this session? · y / n`。列表仍在。
- `y`：发出 `InputEvent::DeleteListedSession(path)`，**叠层先不关**。`session_ui` 调用 `remove_session_artifacts`，成功则 toast `session deleted` 并 `open_session_picker` 刷新；失败则 system error，列表保持。
- 刷新结果为空：`set_session_picker(None)` + `no previous session to resume`。
- `replace` / 当前会话 `/delete` 进行中：toast `session operation in progress`，不删。
- 路径若等于当前会话（不应出现）：toast `already on this session`，不删。
- Ctrl+C：与现在一样关掉整个 picker（含武装状态），仍发出 `CtrlC`。

当前会话的 `/delete` 确认卡与退出语义不变。

## 6. 测试

- `format_time_ago` 各桶 + 时钟回拨。
- `resume_picker_entries` 的 `detail` 是 `just now`（刚写入的文件），不是 UUID。
- 打字过滤隐藏不匹配行；Backspace 恢复；Esc 先清 query 再关。
- 可见为空时 Enter 不发出 `ResumeSession`。
- `j` 仍下移，不进 query。
- `d` 再 `y` 发出 `DeleteListedSession`；`d` 再 `n` 留在列表。
- `session_ui`：删除列出的会话后文件与 sidecar 消失，picker 只剩其余项；删光则关闭 picker。
