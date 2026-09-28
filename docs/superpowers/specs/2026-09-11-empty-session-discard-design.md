# 空会话不保留设计

日期：2026-09-11  
状态：已实现  
范围：启动产生的无 User 会话在放弃时删除；`/resume` picker 与 `--resume`（无 id）不展示/不选中这类会话。历史 Untitled 文件只藏不删。  
参考：Codex resume listing `preview <> ''`；Grok welcome-first + dashboard 藏 untitled idle。nanobuild 无 welcome，启动即建 JSONL。  
修订：`images` 的元素类型见 `2026-09-24-image-input-design.md`。非空文本或 `images` 非空仍算有效 User，空会话的删除范围仍以本文为准。  
修订：`route` 条目不使会话变为非空。见 `2026-09-28-providers-and-effort-design.md`。

## 1. 目标与非目标

### 目标

- 「空」= 内存 items 里已有 System，且没有有效 User 回合（`content` 去空白后非空，或 `images` 非空）。仅 schema 头 + System（及空白 User）算空。空 item 列表不算（测试假 actor / 加载失败不得被丢掉）。
- 当前会话为空时：`/resume` 成功切走后删除当前 JSONL 与 sidecar；`/new`/`/clear` 不建第二份文件；`/exit`、EOF、输入通道关闭时删除当前文件。
- `/resume` picker 不列出没有有效 User 的文件（含已经堆在磁盘上的 Untitled）。
- `nanobuild --resume`（无 id）跳过空文件，取最新一份有 User 的会话。`--resume <id>` 仍可按 id 打开空文件。

### 非目标

- 不扫描、不批量删除历史 Untitled 文件。
- 不做 welcome 屏、不改成懒持久化（仍启动即建文件）。
- 不改 `/delete` 确认流；空会话放弃是静默删除，无确认卡。
- 不把 CLI `--resume <id>` 拒绝空会话。

## 2. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 空的定义 | 无有效 User（非空文本或图片） | 与 picker 标题同源；spawn 必写 schema+System |
| 历史 Untitled | 列表藏起，磁盘保留 | 用户指定 |
| `/new` 时空会话 | 不调用 factory，复用当前文件 | 避免第二份空 JSONL |
| `/resume` 切走 | 新会话安装成功后再删旧空文件 | 失败时仍留在原会话 |
| 退出 | actor 仍活着时 `Delete`，再 Shutdown | 复用已有 sidecar 清理 |
| `--resume` 无 id | `latest_session_path` 跳过无 User 文件 | 否则 leftover 会挡住真正的最近会话 |

## 3. 行为

### 3.1 picker

`resume_picker_entries` 排除当前路径之后，再排除 `first_user_preview(path).is_none()`。全部被滤掉时仍提示 `no previous session to resume`。标题不再需要 `Untitled session` 回退。

### 3.2 放弃当前空会话

| 动作 | 当前有 User | 当前无 User |
| --- | --- | --- |
| `/resume` 选中另一份且安装成功 | 保留当前文件 | 删除当前 JSONL + `.meta.json` + `.rewind_points` + `.rewind_txn.json` |
| `/resume` 安装失败 | 不变 | 不变 |
| `/new` `/clear` | 建新文件，旧文件保留 | 不建新文件，不 Shutdown |
| `/exit` / EOF / 输入结束 | Shutdown | Delete 成功后再 Shutdown；Delete 失败仍 Shutdown |

### 3.3 CLI

`--resume` 无 id 使用跳过空文件后的最新路径；目录里只剩空文件时与「没有会话」相同（`NotFound`）。

## 4. 测试

- `conversation_has_user_turn`：仅 System；空白 User；有文本；仅图片。
- `first_user_preview`：spawn 后无 User 为 None；有 User 为规范化标题。
- picker 同目录下空文件 + 有 User 文件，只列出后者。
- `latest_session_path` 跳过更新的空文件，落到较旧的有 User 文件。
- `/resume` 从空当前切到有内容会话后，空文件消失，目标仍在。
- `/new` 在空会话上不增加 JSONL 数量。
- `/exit` 从未发 User 则文件消失；发过 User 则保留。
