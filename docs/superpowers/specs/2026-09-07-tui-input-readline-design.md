# TUI 输入框 readline 编辑与 Esc 策略

日期：2026-09-07  
状态：已确认  
范围：nanobuild TUI 输入框的命令行编辑快捷键、Ctrl-Z undo、Esc 双击清空或打开 rewind。  
修订：`/rewind` 若带参数，按 `2026-09-24-rewind-picker-only-design.md` 拒绝。Esc 仍发出无参数的 `Line("/rewind")`。  
参考：Grok Build `xai-ratatui-textarea` 的 `classify_key_event` / undo 分批，以及 `AgentView::try_handle_esc_policy`。  
取代：`2026-08-26-tui-interaction-and-rendering-design.md` §5.2 中「Input 下无斜杠卡时 Esc 进入 Scrollback」和「Scrollback 下 Esc 一律返回 Input」两条。Tab 进出滚动区、斜杠卡 Esc 关卡留 buffer 的行为不变。

## 背景

`TuiView::handle_crossterm` 把所有带 `CONTROL` 的按键拦在输入框之前：只处理权限卡 Ctrl-F、Ctrl-C、Ctrl-D，其余直接丢掉。因此 Ctrl-A / Ctrl-E / Ctrl-W / Ctrl-U 等 readline 编辑键不会到达 `InputBox`。`InputBox` 目前只有按字符移动、逻辑行首尾（Home/End）、退格删除、历史和斜杠补全。Esc 在输入焦点下除关闭斜杠浮层外无操作，不能清空草稿。

Grok Build 把编辑交给 textarea 的 `EditCommand`，Esc 走独立双击策略：有草稿则 800ms 内再按一次清空，空框且有对话则再按一次打开 rewind。nanobuild 不引入该 textarea crate，在现有 `InputBox` 上复刻同一套语义。

## 目标

1. 输入焦点下提供与 Grok Build composer 同款的 readline / Emacs 编辑键。
2. Esc 双击按内容分流：有草稿则清空；空框且 transcript 中至少有一条 User 则打开 rewind。
3. Ctrl-Z / Cmd-Z 撤销输入框编辑，Ctrl-Shift-Z / Cmd-Shift-Z 重做。
4. 权限卡 Ctrl-F、Ctrl-C 中断、空缓冲 Ctrl-D 为 EOF 的现有会话语义保持可用。
5. 不把整段脚本、路径或 diff 塞进输入框标题；本设计只改输入框与 Esc 路由。

## 非目标

- 不引入、不 vendoring `xai-ratatui-textarea`。
- 不做 kill-ring、Ctrl-Y yank、stash、Ctrl-S 找回草稿。
- 不用 Esc 取消正在进行的 turn；取消仍是 Ctrl-C。
- 不改权限卡、斜杠命令集合、`/rewind` 的 session 侧语义。
- 不做 Windows AltGr 专项、不引入 grapheme cluster 光标（继续按现有 UTF-8 `char` 边界）。
- 不把 Ctrl-R 绑成 redo（Grok 的 prompt 也不占用 Ctrl-R）。

## 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 实现位置 | 扩展现有 `InputBox` + `TuiView` 路由 | 斜杠、历史、`\` 续行已绑在 `InputBox`；textarea 过重 |
| 打开 rewind | 发出 `InputEvent::Line("/rewind")` | 复用 `session_ui` 拉 rewind 点、busy 拒绝、空列表报错；不进输入历史 |
| 空框 Esc-Esc | 打开 rewind（Grok 行为 B） | 用户确认；`/rewind` 仍可用 |
| 无 User 的空会话 | 吞掉 Input 上的 Esc；Scrollback 上的 Esc 仍回到 Input | 对齐 Grok 的 `turn_count == 0` 不打开 picker，同时避免空会话困在滚动区 |
| Ctrl-D | 非空向前删一字，空则 `Eof` | readline 惯例；改掉「Ctrl-D 永远 EOF」 |
| Ctrl-C | 始终 `InputEvent::CtrlC` | 不学 Grok「先清空再取消」 |
| Ctrl-F | 权限卡打开时展开/折叠；否则前进一格 | 与现有权限卡手势共存 |
| 找回误清的草稿 | Esc-Esc 清空作为可 undo 的一步 | nanobuild 没有 stash |
| 滚动区 Esc | 有草稿：回 Input；空框+有 User：参与 rewind 双击 | 用户确认对齐 Grok rewind；Tab 仍进出滚动区 |

## 用户可见行为

| 输入 | 预期 |
| --- | --- |
| `hello-world` 后 Ctrl-W | 变成空；`git commit -m hello-world` 后 Ctrl-W 变成 `git commit -m ` |
| 多行中间一行 Ctrl-A / Ctrl-E / Ctrl-U / Ctrl-K | 只动当前逻辑行 |
| 输入 `abc` 后 Ctrl-Z | 回到空（或上一 undo 步）；Ctrl-Shift-Z 恢复 `abc` |
| 有草稿，Esc | toast `press again to clear`；800ms 内再 Esc 清空，可用 Ctrl-Z 找回 |
| 斜杠浮层开着，Esc | 只关浮层，不清空，不进入双击计时 |
| 空框 + 至少一条 User，Esc Esc | 第一次静默，第二次打开现有 rewind 浮层 |
| 空会话（无 User），Esc Esc | 不打开 rewind，不报错 |
| 权限卡打开，Ctrl-F | 仍展开/折叠命令，不移动输入光标 |
| 空输入框 Ctrl-D | `InputEvent::Eof` |
| 非空输入框 Ctrl-D | 删除光标后一个字符，不退出 |
| 滚动区 + 有草稿，Esc | 回到输入框，草稿不变 |
| 滚动区 + 空框 + 有 User，Esc Esc | 打开 rewind，不先回到输入框 |

## 总体架构

```text
crossterm KeyEvent
        │
        ▼
TuiView::handle_crossterm
        ├── Release → 忽略（已有）
        ├── 权限卡 Ctrl-F / 全局 Ctrl-C
        ├── 空缓冲 Ctrl-D → Eof
        ├── 权限 / rewind / picker 浮层 → 现有 handler
        ├── 斜杠浮层 Esc → 关卡
        ├── 无修饰 Esc → Esc 策略（Clear / Rewind / 回 Input / 吞掉）
        └── 输入焦点 → InputBox 编辑命令 / undo / 历史 / 提交
```

`InputBox` 负责缓冲、光标、词/行编辑、undo 栈。`TuiView` 负责浮层优先、Ctrl 白名单、Esc 双击状态。rewind 数据仍由 `session_ui` 在收到 `Line("/rewind")` 后填充。

## 编辑命令

`InputBox` 在现有 `insert` / `insert_str` / `backspace` / `delete` / `move_left` / `move_right` / `move_home` / `move_end` / `move_vertical` / `history` 上增加：

```rust
pub enum WordStyle {
    /// 字母数字与 `_` 为一类，其余非空白为标点一类。
    Small,
    /// 非空白即一词（unix rubout）。
    WhitespaceDelimited,
}

impl InputBox {
    pub fn delete_word_backward(&mut self, style: WordStyle);
    pub fn delete_word_forward(&mut self, style: WordStyle);
    pub fn move_word_left(&mut self, style: WordStyle);
    pub fn move_word_right(&mut self, style: WordStyle);
    pub fn kill_to_line_start(&mut self);
    pub fn kill_to_line_end(&mut self);
    pub fn undo(&mut self) -> bool;
    pub fn redo(&mut self) -> bool;
    pub fn can_undo(&self) -> bool;
    pub fn can_redo(&self) -> bool;
}
```

`move_home` / `move_end` 已按当前逻辑行实现，Ctrl-A / Ctrl-E 直接调用。

### 词边界

光标按现有 `char` 边界移动，不引入 `unicode-segmentation`。

**WhitespaceDelimited（Ctrl-W）**

从光标向左：先跳过空白，再跳过连续非空白，删除该区间。换行视为空白，因此可以删过行边界。

钉死用例：`git commit -m hello-world|` → `git commit -m `；再一次 → `git commit `。

**Small（Alt-B/F、Ctrl-←/→、Alt-D、Ctrl-Backspace）**

字符三类：空白；`is_alphanumeric() || c == '_'` 为词；其余为标点。移动/删除吃掉当前位置的一类 run，并跳过间隔空白，行为与常见 Emacs 分词一致。

钉死用例：`hello-world|` 向后 Small 删词 → `hello-|`。

行首/行尾/缓冲两端的移动和删除是空操作。

### 行内 kill

逻辑行由 `\n` 分割，与现有 `move_home` / `move_end` 相同，忽略软换行。

- Ctrl-U：删除当前逻辑行首到光标。光标已在行首且不是缓冲开头时，删除前一个 `\n`（与 Grok `kill_to_beginning_of_line` 一致）。
- Ctrl-K：删除光标到当前逻辑行尾。光标已在行尾且后面还有 `\n` 时，删除该 `\n`。

不做 kill-ring：删除的文本不进入可粘贴缓冲区。

### 按键映射

仅在输入焦点、且无权限/rewind/picker 浮层时生效。斜杠浮层打开时，Up/Down/Tab/Enter/Esc 仍走斜杠 handler；其余编辑键落到 `InputBox`（与现在「未匹配则 `handle_key`」一致）。

| 按键 | 动作 |
| --- | --- |
| Ctrl-A | `move_home` |
| Ctrl-E | `move_end` |
| Ctrl-B；部分终端的裸 `\u{0002}` | `move_left` |
| Ctrl-F（无权限卡） | `move_right` |
| Ctrl-H | `backspace` |
| Ctrl-D（缓冲非空） | `delete` |
| Ctrl-W | `delete_word_backward(WhitespaceDelimited)` |
| Ctrl-U | `kill_to_line_start` |
| Ctrl-K | `kill_to_line_end` |
| Ctrl-← / Alt-B | `move_word_left(Small)` |
| Ctrl-→ / Alt-F | `move_word_right(Small)` |
| Alt-D | `delete_word_forward(Small)` |
| Ctrl-Backspace / Alt-Backspace | `delete_word_backward(Small)` |
| Ctrl-P / Ctrl-N | 与 Up / Down 相同：斜杠移动、多行走行、单行走历史 |
| Ctrl-Z / Cmd-Z（`Char('z')` + CONTROL / SUPER / META，无 SHIFT） | `undo` |
| Ctrl-Shift-Z / Cmd-Shift-Z | `redo`。终端可能报 `Char('Z')`，也可能报 `Char('z')` + SHIFT；两种都认。 |

字母键大小写：Ctrl-A 与 Ctrl-a 同等（`Char('a' \| 'A')` + CONTROL），与现有 Ctrl-C/F 一致。undo 例外：小写 `z` 且无 SHIFT 才是 undo；带 SHIFT 的 `z`/`Z` 是 redo。macOS 的 Cmd 可能是 `SUPER` 或 `META`，与现有复制快捷键一样两种都认。

### 路由白名单

`handle_crossterm` 不再对所有 `CONTROL` 键提前 `return`。改为：

1. `KeyEventKind::Release` 忽略。
2. 权限卡打开且 Ctrl-F → 展开/折叠，结束。
3. Ctrl-C → `InputEvent::CtrlC`，结束。
4. Ctrl-D 且 `input.is_empty()` → `InputEvent::Eof`，结束。
5. 其余键进入现有 `dispatch_key`。

`is_empty()` 已包含 `pending_cont`：有未完成续行时 Ctrl-D 删除而不是 EOF。

权限 / rewind / session picker 打开时，带 `CONTROL`、`ALT`、`SUPER` 或 `META` 的字符键不得当作 `y` / `a` / `n` 或数字选项。今天这些浮层按 `KeyCode::Char` 匹配、不看修饰键；放开顶层 CONTROL 拦截后，若不加这道过滤，Ctrl-A / Ctrl-N 会误触 Accept / No。白名单仍只有权限卡 Ctrl-F 与全局 Ctrl-C。

输入焦点下，映射表以外的 CONTROL / ALT / SUPER / META 字符键吞掉，不得插入对应字母。Grok textarea 对未分类和弦返回 `None`；nanobuild 去掉顶层 CONTROL 拦截后，若仍走现有 `Char(c) if !c.is_control()`，Ctrl-L / Ctrl-R 会把 `l`/`r` 打进缓冲。

## Undo / Redo

快照为 `(buffer, cursor)`。深度上限 100，超出丢最旧。新编辑清空 redo。

分批规则对齐 Grok textarea：

| 突变种类 | 分批 |
| --- | --- |
| Insert（`insert` / `insert_str` / 粘贴） | 连续插入合成一步；空白 ↔ 非空白断开 |
| Delete（`backspace` / `delete`） | 连续同类合成一步 |
| Kill（词删除、Ctrl-U/K） | 每一下独立一步 |
| Replace（`set_text`、历史换稿、`tab_complete`、`clear`） | 每一下独立一步 |

光标在两次突变之间被移动过（箭头、Home/End、鼠标点输入框若将来支持）则下一步开启新组。实现上记录 `last_kind` 与 `last_cursor`（突变完成后的光标）；`pre_mutate` 在 kind 变化、光标跳变、或 kind 为 Kill/Replace 时压栈。

生命周期：

- `submit()` 在取走文本后清空 undo/redo（新上下文）。续行中间那次 `submit()` 返回 `None` 时也清空：续行是提交姿态，不能 undo 回上一行。
- Esc-Esc `clear()` 先按 Replace 压栈再清空，因此 Ctrl-Z 能找回误清的草稿和 pending continuation。
- 历史 Up/Down 换稿是 Replace，可 undo 回浏览前的草稿。

`undo` / `redo` 只恢复 `buffer` 与 `cursor`。不恢复 `slash_idx`、`hist_idx`；恢复后走现有 `after_edit`，斜杠浮层按新文本重新计算。`pending_cont` 是 Replace 快照的一部分：Esc-Esc 清空前若存在续行，undo 必须一并恢复。

为此 `UndoEntry` 保存：

```rust
struct UndoEntry {
    buffer: String,
    cursor: usize,
    pending_cont: Option<String>,
}
```

`hist_idx` / `hist_draft` 不进快照：undo 视为 live 编辑，调用现有 `edit_live()`。

## Esc 策略

常量：`ESC_DOUBLE_PRESS_TTL = 800ms`。

```rust
enum EscArm {
    Clear,
    Rewind,
}

struct PendingEsc {
    arm: EscArm,
    until: Instant,
}
```

只处理无修饰、非 Release 的 `KeyCode::Esc`。其它键（含带修饰的 Esc）取消 `pending_esc`；若取消的是 `Clear`，同时清掉 `press again to clear` toast。提交、打开权限/rewind/picker、`set_input` / `clear_input` 同样取消 arm 并清 toast。

判断「有草稿」：`!self.input.is_empty()`（buffer 或 pending continuation）。

判断「有 User」：`transcript.entries()` 中存在 `TranscriptEntry::User`。回放的历史 User 算。仅有 System / Tool / Thought 不算。

优先级（从上到下，命中即止）：

1. 权限卡 / rewind 浮层 / session picker：现有 Esc（关卡或 `RewindCancel`）。不进入双击。
2. 斜杠浮层：`dismiss_slash()`。不进入双击。
3. 已有未过期且按键仍是 Esc：
   - `Clear` → `input.clear()`，取消 arm，结束。
   - `Rewind` → 取消 arm，返回 `Some(InputEvent::Line("/rewind".into()))`。
4. 有草稿且 `focus == Input`：toast `press again to clear`，时长 800ms，arm `Clear`。
5. 有草稿且 `focus == Scrollback`：`focus = Input`，不 arm。
6. 空框且有 User：静默 arm `Rewind`（不 toast）。Input 与 Scrollback 均可。
7. 空框且无 User：
   - Input：吞掉。
   - Scrollback：`focus = Input`。

过期的 arm 在下一次 Esc 或任意键时丢弃，视作没有 pending。不另开定时器。

第一次 Clear 的提示用现有 `toast`，文案固定 `press again to clear`。Rewind 第一次无提示。

`Line("/rewind")` 不经过 `InputBox::submit`，因此不写入输入历史。`session_ui` 对 busy、无 rewind 点的既有报错保持不变。`/rewind` 后面若还有参数，报 `invalid usage for /rewind; usage: /rewind`，不打开 picker。对话进行中发出 `/rewind` 若被 busy 拒绝，表现为现有 system 错误，而不是用 Esc 取消 turn。

## 错误与边界

- 空 undo / redo：对应按键吞掉，不报错。
- 缓冲为空时 Ctrl-W / Ctrl-U / Ctrl-K / 词移动：空操作。
- 未映射的 CONTROL / ALT / SUPER / META 字符键：吞掉，不插入、不报错。
- 权限卡打开时 Ctrl-A/E/W/U/Z 不改输入框（浮层拥有除白名单外的键，与现在一致：未匹配则 `None`）。`set_permission_ask` 与 `set_permission_preview` 打开权限卡时都取消 Esc arm。
- 终端把 Ctrl-Z 当 SIGTSTP：raw mode 下 crossterm 应收成按键；本设计不改信号。
- 800ms 用 `Instant` 比较；测试通过写入已过期的 `until` 覆盖，不 `sleep`。

## 测试

全部走现有 `cargo test -p nanobuild --lib`。不强制 PTY。

**`input_box.rs`**

- Ctrl-W：`git commit -m hello-world` 两次 rubout。
- Small 删词：`hello-world` 停在连字符。
- Ctrl-U / Ctrl-K 只改当前逻辑行；行首 Ctrl-U 删上一换行；行尾 Ctrl-K 删下一换行。
- 连续插入合成一步；插入空格后继续打字断开为两步。
- 两次插入之间若移动过光标，则分成两步。
- 连续退格合成一步；Kill 每下独立。
- undo 恢复 cursor 与 `pending_cont`；redo 对称。
- 深度超过 100 时最旧丢失。
- `submit()` 之后 `can_undo() == false`。
- `clear()` 之后 Ctrl-Z 恢复清空前的 buffer 与 `pending_cont`。

**`app.rs` / `TuiView`**

- Ctrl-A / Ctrl-E / Ctrl-W 到达输入框，不再被顶层 CONTROL 分支吞掉。
- 未映射的 Ctrl-L 不插入 `l`。
- 权限卡打开时 Ctrl-F 仍切换展开。
- 空缓冲 Ctrl-D 仍是 `Eof`；非空 Ctrl-D 删除且不产生 `Eof`。
- Ctrl-C 在有草稿时仍是 `CtrlC`（不先清空）。
- 权限卡打开时 Ctrl-A 不产生 Allow / Accept 类 `InputEvent`。
- rewind 确认卡打开时 Ctrl-N 不产生 `RewindCancel`。
- 斜杠打开时第一次 Esc 关卡且 buffer 仍在；第二次才进入 Clear arm。
- 仅有 System、没有 User 的 transcript：两次 Esc 不产生 `/rewind`。
- 有草稿：Esc 出现 `press again to clear`；800ms 内再 Esc 后 `input_is_empty()`。
- 有草稿：第一次 Esc 后等待超过 TTL，再 Esc 仍只是重新 arm，不清空。
- 空框 + 注入一条 User：第一次 Esc 无 overlay、无 toast；第二次产生 `InputEvent::Line("/rewind")`。
- 空 transcript：两次 Esc 不产生 `/rewind`。
- Scrollback + 有草稿：Esc 回到 Input，不清空。
- Scrollback + 空框 + User：两次 Esc 产生 `/rewind`。
- undo：键入后 Ctrl-Z 恢复；Esc-Esc 清空后 Ctrl-Z 恢复草稿。

现有 `ctrl_c_and_ctrl_d_always_become_input_events` 拆成：Ctrl-C 始终是事件；Ctrl-D 仅空缓冲是 EOF。

## 文件

| 文件 | 职责 |
| --- | --- |
| `crates/nanobuild/src/tui/input_box.rs` | 词/行编辑、undo 栈、`WordStyle` |
| `crates/nanobuild/src/tui/app.rs` | CONTROL 白名单、Esc 状态机、按键到 `InputBox` 的映射 |
| `crates/nanobuild/src/tui/transcript.rs` | 如需，提供 `has_user_entry()`；也可在 app 侧直接扫描 `entries()` |
| 本 spec | 行为契约 |

不新增 `InputEvent` 变体。不改 `session_ui` 的 `/rewind` 处理，除非现有 busy/空列表路径在 TUI 双击下缺少覆盖测试。

## 实现约束

- 编辑语义以 Grok Build `classify_key_event` 与 textarea undo 分批为准，但代码留在 nanobuild 树内。
- 不解析 `summary` / `prompt_text` 做展示（本功能不触及工具卡）。
- 提交前 `cargo fmt`、`cargo test -p nanobuild --lib tui::`、`cargo clippy -p nanobuild --all-targets -- -D warnings`。
