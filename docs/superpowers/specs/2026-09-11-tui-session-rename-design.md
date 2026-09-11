# TUI 会话标题与 `/rename`

日期：2026-09-11  
状态：待审核  
范围：JSONL `session_meta`；`/rename` 输入卡与参数；resume 列表标题。  
参考：Codex 默认用第一句用户话作标题、`/rename`（或同等命令）才改；不搬 Grok 的 LLM 自动命名。  
姊妹 spec：`2026-09-11-tui-transcript-chrome-design.md`（`created_at`）、`2026-09-11-tui-copy-status-model-design.md`（叠层）、`2026-09-11-tui-file-mentions-design.md`、`2026-09-11-tui-queue-pane-design.md`。

## 1. 目标与非目标

### 目标

- 默认标题仍是第一句 User（现有 `first_user_preview` 规则）。
- `/rename` 把标题写入当前会话 JSONL；resume 列表立刻用新标题。
- `/rename --reset` 取消手改，回到第一句 User。

### 非目标

- LLM 自动命名、前几轮刷新、冻结策略。
- 旁路 `summary.json` 或改 `{id}.jsonl.meta.json`（账本文件仍只记账本）。
- 在 resume 列表里就地改名。
- 给空会话（无 User）自动起名；它们仍从 picker 隐藏，见 empty-session-discard spec。

## 2. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 落盘 | JSONL 新类型 `session_meta`，只追加，最后一条生效 | 用户要求对齐 Codex 会话文件，不写旁路 |
| 默认 | 无有效 `session_meta.title` 时 = 第一句 User | 旧会话与未改名会话行为不变 |
| 手改 | `manual` 仅作记录；标题是否生效只看最后一条的 `title` | `--reset` 用 `title = null` 表达 |
| 无参数 | 一行输入卡，预填当前标题 | 对齐 Grok/Codex 的改名交互 |
| 空提交 | 取消，不写盘 | 避免把标题改成空白 |

## 3. JSONL

第一行仍是 `{"schema_version":2}`。

`ConversationItem` 增加：

```rust
SessionMeta(SessionMetaItem),

pub struct SessionMetaItem {
    pub title: Option<String>,
    #[serde(default)]
    pub manual: bool,
}
```

serde tag 仍是 `type` = `session_meta`。

写入示例：

```json
{"type":"session_meta","title":"Fix picker wrap","manual":true}
{"type":"session_meta","title":null,"manual":false}
```

旧二进制：未知 `type` 已按坏行跳过（`{"type":"skip-me"}` 测试），整份会话不读挂。新二进制必须识别该变体。

**凡穷尽匹配 `ConversationItem` 的路径都要有 `SessionMeta` 臂，且默认跳过：** 三套 encoder（`chat_completions` / `messages` / `responses`）、`format_item` / compact 摘要、TUI transcript、rewind 候选、`validate_jsonl_items`。不送模型、不画行、不计入 User 轮次。`conversation_has_user_turn` / `conversation_is_unused` 仍只看 User。

压缩若重写 JSONL：必须保留全部 `session_meta` 行（可紧挨 System 之后按原相对顺序写出）。丢掉它们等于改名丢失。Rewind 截断边界之后的 `session_meta` 随其它行一起丢掉（改名发生在被剪掉的未来里，标题回退到截断后仍存在的最后一条 meta，否则第一句 User）。

多次 `/rename` 各追加一行。有效标题 = 文件中**最后一条** `session_meta`：

- `title` 为非空字符串（trim 后）→ 手改标题，截断到 120 字符（与 `SESSION_PREVIEW_TITLE_CHARS` 相同）。
- `title` 为 `null`、缺省或 trim 后空 → 视为 reset，回退第一句 User。

`manual`：`/rename` 写 `true`；`--reset` 写 `false`。读取标题时忽略 `manual`。

## 4. 斜杠

`COMMANDS` 增加：

| command | help | tab | ghost |
| --- | --- | --- | --- |
| `/rename` | `Rename this session` | `/rename ` | ` [title \| --reset]` |

`BUILTIN_SLASH_NAMES` 增加 `rename`。

| 输入 | 结果 |
| --- | --- |
| `/rename` | 打开输入卡 |
| `/rename --reset` | 追加 reset `session_meta`，关卡，toast `title reset` |
| `/rename --reset` 另带 token | `InvalidUsage` |
| `/rename <标题>` | 标题为 `/rename` 之后的**整段原始子串**（与 `/compact` 一样用 `strip_prefix`，保留内部空格，trim 两端）；立刻追加。不得 `split_whitespace` 只取第一个词 |
| 标题 trim 后为空（无参数除外） | `InvalidUsage`，usage：`/rename [title \| --reset]` |

无 TTY：无参数不打开卡，system 打印 `title: {当前标题}` 与 usage。

## 5. 输入卡

标题 `Rename`。单行输入，预填**当前展示标题**（手改或第一句 User；空会话预填空）。Paste 写入该输入（这是本组 overlay 唯一接受 Paste 的卡）。Enter：trim 后为空则关卡不写盘；否则追加 `session_meta` 并 toast `renamed`。Esc 关卡不写盘。

叠层优先级与 copy/status/model 同一组，见 copy-status-model spec §3。`SessionView::set_rename_overlay`，返回 bool。`modal_overlay_open` 为真。PageUp/Down 无列表可滚，吞掉。插入 `/` 菜单位置见 copy-status-model spec 终态表序（`/model` 之后、`/queue` 之前）。

忙时（turn / 队列 / compact / rewind）：`/rename` 仍允许写 `session_meta`（只追加一行，不改采样中的 messages 发送集）。不 toast `busy`。

## 6. Resume 列表标题

现有 `first_user_preview` 只扫前 64 行，且停在第一句 User。`session_meta` 在改名之后还会继续追加 User/Assistant，不能只看文件头或文件尾。

新增 `session_picker_title(path) -> Option<String>`：

- 按现有 per-line 64 KiB 上限顺序扫**整份**文件（无 64 行上限）。超长行跳过。
- 记录第一条可用 User 标题（`title_from_user`）。
- 记录最后一条 `session_meta` 的有效规则（§3）。
- 返回：最后一条有效手改标题，否则第一句 User，否则 `None`。

`resume_picker_entries` 的 `title` 改走 `session_picker_title`。过滤仍只匹配 `title`。隐藏无 User 的 Untitled 规则不变：`session_picker_title` 为 `None` 的文件不进列表（仅有 `session_meta`、没有 User 的文件也不进）。

当前会话 header 不强制显示标题（今日没有会话名槽）。只影响 picker 与 `/rename` 预填、`/rename` 无参数回退打印。

## 7. 测试

- 反序列化 `session_meta`；旧 reader 跳过该行的行为由现有 skip 测试覆盖。
- 追加两次 rename，picker 用后者；再 `--reset` 回到第一句 User。
- 标题截断 120；空 Enter 不写盘。
- 采样夹具含 `session_meta` 时请求 messages 不含该行。
- 压缩重写后 JSONL 仍含最后一条手改 `session_meta`。
- `session_picker_title` 在 User 之后 80 行才出现的 `session_meta` 仍能读到（超过旧 64 行窗）。

## 8. README

`/resume` 说明改为：标题来自最后一次 `/rename`，否则第一句用户话。命令表补 `/rename`。
