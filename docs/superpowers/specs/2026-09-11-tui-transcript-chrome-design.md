# TUI 回放钟点、token 变色、8 行滚动条

日期：2026-09-11  
状态：待审核  
范围：transcript 里 User/Assistant 的本地钟点；header「已用 / 窗口」两档变色；所有 8 行 overlay 的滚动条。  
参考：Grok / Codex 回放时间与 context 预警；nanobuild 已有 `mtime` 相对时间（resume 列表）和 `MAX_BODY_ROWS = 8`。  
姊妹 spec：`2026-09-11-tui-copy-status-model-design.md`、`2026-09-11-tui-session-rename-design.md`、`2026-09-11-tui-file-mentions-design.md`、`2026-09-11-tui-queue-pane-design.md`。

## 1. 目标与非目标

### 目标

- 新写入的 User / Assistant JSONL 行带 `created_at`。回放消息头显示本地钟点。
- header 的「已用 / 窗口」在接近自动压缩、接近窗口耗尽时变色。
- 所有 8 行 overlay（含已有 help / resume / rewind / mcps / skills，以及即将加入的 copy / status / model / queue / rename）在条目超过 8 行时画右侧滚动条。

### 非目标

- 不改 resume 列表右侧的相对 mtime（仍是文件 mtime）。
- 不给工具行、系统行、Thought、Skill 调用条加钟点。
- 不写旁路 `summary.json`；标题落盘见 rename spec。
- 不改 `should_auto_compact` 公式、压缩触发、token 估算。
- 不做连续渐变、footer 模型名变色、dashboard。

## 2. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 时刻落盘 | `User` / `Assistant` 可选 `created_at`（UTC RFC3339，`Z` 结尾） | 对齐 Codex 把钟点写进会话行；旧行缺字段则不画 |
| 显示 | 本地时区；当天 `HH:MM`，跨天 `MM-DD HH:MM` | 8 列预算内；完整 ISO 太长 |
| resume 列表 | 仍用 JSONL `mtime` 相对时间 | 「上次打开」≠「第一条消息何时写」 |
| 警告色 | `used * 100 >= window * threshold`（与 `should_auto_compact` 同一比较） | 和自动压缩同一条线 |
| 错误色 | `used * 100 >= window * 95`，或（仅当 `window > 32768`）`used + 32768 > window` | 95% 对齐 Grok 危急档；大窗口下剩余不足压缩保留（32768）也进危急档。小窗口不做保留判断，否则 32k 模型一开始就全红 |
| 滚动条 | `n > 8` 才画，所有 8 行卡共用 `card.rs` | 不足 8 行画细线会吵 |

## 3. `created_at`

`UserItem` 与 `AssistantItem` 增加：

```rust
#[serde(default, skip_serializing_if = "Option::is_none")]
pub created_at: Option<String>,
```

写入时机：`push_user` / `push_assistant`（及 session 里同等追加）填 `Utc::now()` 的 RFC3339（`2026-09-11T08:15:00Z`）。`ConversationItem::user()` / `assistant()` 测试助手保持 `created_at: None`。不回填旧行。Resume 加载后新产生的行继续带时刻。

未知字段：现有 serde 默认忽略多余键，旧二进制读新文件不挂。缺 `created_at` 的旧行反序列化为 `None`。

`session_meta` 行不使用本字段（见 rename spec）。采样、压缩、rewind 把 `created_at` 当纯元数据，不送进模型。

## 4. 回放显示

User / Assistant 块的标题行（角色名同一行）右侧或角色名后追加 DIM 钟点：

- `created_at` 为 `None` 或解析失败：不画钟点，布局与今日相同。
- 解析成功后转到本地偏移。
- 本地日历日等于「现在」：`HH:MM`（24 小时，零填充）。
- 否则：`MM-DD HH:MM`。不跨年显示年份（回放宽度不够；跨年仍 `MM-DD`）。

测试用固定 `now` 与固定 `created_at`，不依赖机器时区墙钟。

## 5. Token 两档变色

只改 header 里「已用 / 窗口」那一组数字（含 `K` 后缀）。slash、`/`、cwd、branch、footer 模型名不变。

`window == 0` 或尚未收到 usage：保持今日颜色。

设 `threshold` 为当前会话的 `auto_compact_threshold_percent`（默认 85）。

| 条件（先匹配错误） | 颜色 |
| --- | --- |
| `used * 100 >= window * 95`，或 `window > 32768` 且 `used + 32768 > window` | `ACCENT_ERROR` |
| `used * 100 >= window * threshold` | `WRITING`（已有琥珀） |
| 其它 | 今日 header 数字色 |

`32768` 必须与 `nanobuild-shell` 的 `SUMMARY_BUDGET_RESERVE_TOKENS` 同源（抽成共享常量或测试锁定同一字面量），避免压缩预算改了颜色线没改。

## 6. 8 行滚动条

`draw_*_card` 共用一条 gutter：

- 可见行数 `MAX_BODY_ROWS`（8）。
- `entries.len() <= 8`：不画滚动条，内容区宽度与今日相同。
- `entries.len() > 8`：内容区右缘留 1 列。轨道 DIM，滑块 `FG`。
- 滑块行号：`thumb = selected * (8 - thumb_h) / (n - 1)`，`thumb_h = max(1, 8 * 8 / n)`。`selected` 与现有 clamp 导航相同。
- 不引入鼠标拖动滑块；滚轮 / ↑↓ / `j` `k` / PageUp / PageDown 仍只改 `selected`。

覆盖所有使用 `MAX_BODY_ROWS` 列表的 overlay：help、session picker、rewind picker、mcps、skills、copy、status、model、queue、rename。权限卡选项列表不在此列。

## 7. 测试

- persist：新 User/Assistant JSON 含 `created_at`；缺字段的旧行仍能读。
- 渲染：当天 / 跨天 / `None` 三种钟点；固定 clock。
- header：阈值以下不变色；等于阈值警告色；95% 错误色；窗口 256000 时 `used + 32768 > window`（约 87%）也是错误色；窗口 32768 时 `used = 1` 仍不是错误色（小窗口不做保留判断）。
- 卡片：7 行无 gutter 字符；9 行有；`selected` 从 0 拉到末行滑块移动。

## 8. README

交互模式一节补：回放 User/Assistant 显示本地钟点（旧会话可能空白）；header token 在自动压缩阈值变警告色、接近窗口耗尽变错误色。不单独开滚动条用户文档。
