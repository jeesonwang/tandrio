# TUI / session_ui 分层

日期：2026-09-16  
状态：已确认  
范围：`crates/nanobuild` 内把会话循环、overlay 协议、TUI 表面拆开。行为不变。  
参考：Grok pager 的 `views/` 按面板切；Codex 的 `chatwidget` / `bottom_pane` / `resume_picker`。不移植 Grok Action / Effect / dispatch，不抽独立 TUI crate。  
不取代任何既有 overlay 功能规格（modal window、resume fullscreen、queue pane、copy/status/model 等）。那些文档仍管**画什么、键做什么**；本文件只管**代码住哪、谁拥有状态**。  
修订：`OverlayKind` / `OverlayAck` 锁定 `Copy + Debug + PartialEq + Eq`；`OverlayCommand` / `Open` / `Refresh` 锁定 `Clone + Debug + PartialEq + Eq`。`NullView` 留在 `tui`，继续持有 `TranscriptModel`（`ui/` 不能依赖 tui）。`OverlayCtx` 不含 `modal_list` / `modal_chrome`；slash/mention 关闭由 `TuiView` 包装。跨 overlay / 鼠标命中 / 整屏像素测试留在 `app.rs`。  
修订：`/rewind` 不接受编号参数，斜杠路径不再 `Open(RewindConfirm)`。见 `2026-09-24-rewind-picker-only-design.md`。

## 1. 目标与非目标

### 目标

- 循环不再构造带 `selected` 的 UI 结构体，不再镜像 `mcps_open` / `delete_overlay_open` 这类视图开关。
- `TuiView` 不再同时实现 12 个 overlay 的状态、按键、绘制。
- `session_ui.rs` 的 `select!` 局部变量收进 `SessionRuntime`；斜杠副作用仍在 runtime。
- 拆掉 `session_ui` ↔ `tui` 的模块环：协议放到 `ui/`。
- 测试注入 `InputEvent` 的路径不变；`NullView` 仍不托管 overlay。`Open + Unhosted` 时 runtime 调 `view.system(…)`，`NullView` 把这些行写进自己的 `TranscriptModel`（不是静默 sink）。
- 可分步合入，每步 `cargo test -p nanobuild` 通过。

### 非目标

- 不抽 `nanobuild-tui` crate，不改 workspace 成员。
- 不上 Grok 的 Action / Effect / dispatch，不引入新的事件总线。
- 不改 `shell` / `chat` / `tools` / `mcp` / `skills` 的会话协议。
- 不改 `-p` 无头路径。
- 不改 overlay 视觉、键位、优先级、Esc/Ctrl+C 语义。
- 不改 `transcript.rs` / `render.rs` / `tool_renderers/` 的职责边界。
- 不把权限卡、斜杠补全、`@` mention 收进 `OverlayCommand`。
- 不为 rename / model 提交新增 `InputEvent` 变体。
- 不把 rewind picker 与 help 改成互斥 enum（今天允许短暂共存，按键 rewind 优先）。

## 2. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 切分深度 | crate 内三层：runtime / 协议 / TUI | 用户选 B；crate 图已经够用 |
| 学谁 | Codex 表面切分 + Grok `views/` | 不学 Grok Elm 架构 |
| overlay 所有权 | TUI 持有 selected / 搜索 / 展开 / 滚动 | 消灭镜像状态 |
| 协议 | `OverlayCommand` + 现有 `InputEvent` | 打开用领域快照；意图回传不另起总线 |
| 枚举 derive | `OverlayKind`/`OverlayAck`：`Copy, Clone, Debug, PartialEq, Eq`；`OverlayCommand`/`Open`/`Refresh`：`Clone, Debug, PartialEq, Eq`（含 `String`/`Vec`，不 `Copy`） | 测试 `assert_eq!`、T4 比较 `OverlayKind` |
| 打开未托管 | 仅 `Open + Unhosted` dump | `Refresh`/`Close` 未打开是 no-op，禁止 dump |
| 循环里仍留的意图 | `pending_rewind`、`pending_delete` | 确认前的会话意图，不是 UI 副本 |
| OverlayHost | 结构体 + `Option` 字段，不是互斥 enum | 保持现有共存与按键优先级 |
| 权限卡 | `SessionView::set_permission_*` + `overlays/permission.rs` | ask 来自 channel，与 modal 共存 |
| 落地 | 五步，旧 setter 过渡期转调 `overlay()` | 避免一次改 2 万行还行为漂移 |

否决：方案 1（只切文件、协议不动）；方案 2（只抽 Runtime、SessionView 仍胖）；独立 TUI crate。

## 3. 分层与模块

```text
session_ui/     select!、斜杠副作用、SessionHandle、oneshot、replace
      │         OverlayCommand（领域快照）
      │         SessionEvent / 队列 / header / permission ask
      ▼
ui/             SessionView、OverlayCommand、InputEvent、NullView、快照类型
      ▲         （无 ratatui、无 tokio 会话）
      │         InputEvent（用户意图）
tui/            TuiView 壳 + overlays/* ；transcript / render 不动
```

依赖只准向下：`session_ui` → `ui` + `tui`，`tui` → `ui`。今天 overlay 类型住在 `session_ui`、trait 住在 `tui`，两边互相 `use`，这个环要拆掉。

### 目标目录

```text
src/ui/
  mod.rs                 再导出
  session_view.rs        SessionView trait（不含 NullView）
  overlay.rs             OverlayCommand / OverlayOpen / OverlayRefresh / OverlayKind / OverlayAck
  input_event.rs         现有 InputEvent
  snapshots.rs           SessionPickerEntry、RewindPick、McpsServerSnapshot、
                         SkillsOverlayItem、PromptQueueView、UiOperation
src/session_ui/
  mod.rs                 run_session_ui* 再导出
  loop.rs                select!
  runtime.rs             SessionRuntime
  commands.rs            handle_line 斜杠
  input.rs               dispatch_input
  session_ops.rs         replace / clear / delete / rewind / exit
  overlay_build.rs       从 handle 拼 OverlayOpen 快照
src/tui/app.rs           终端、主布局、SessionView、全局键、dispatch_key 路由
src/tui/overlays/
  mod.rs                 OverlayHost
  help.rs resume.rs mcps.rs skills.rs
  copy.rs status.rs model.rs rename.rs queue.rs
  rewind.rs delete.rs permission.rs
src/tui/transcript.rs    边界不动
src/tui/render.rs        边界不动
src/tui/tool_renderers/  不动
```

`ui/` 可以依赖本 crate 已有的 `mcp` / `skills` / `protocol` / `config` 类型（`McpServerStatus`、`ModelCatalogEntry` 等）。它不能 `use crate::tui` 或 `crate::session_ui`。`session_ui/mod.rs` 继续再导出 `InputEvent` 等现有 pub 类型，crate 外 / 测试的 `use crate::session_ui::…` 不必改名。

`NullView` **留在 `tui/`**（继续持有 `TranscriptModel`），由 `tui/mod.rs` 再导出。`SessionView` trait 在 `ui/`。这样 `Open + Unhosted` 的 `view.system(…)` 仍进 transcript，且 `ui/` 不依赖 `tui`。

`OverlayKind::Rewind` 同时覆盖 picker 和 confirm：`overlay_open(Rewind)` 在两种形态下都为 true，`Close(Rewind)` 两种都关。

### 所有权

| 状态 | 留下的地方 |
| --- | --- |
| `SessionHandle`、queue、oneshot、replace_phase、catalog、mcp/skills 缓存 | `SessionRuntime` |
| rewind 目标 index（确认后才发命令） | runtime `pending_rewind: Option<u64>` |
| 删除确认尚未提交 | runtime `pending_delete: bool` |
| overlay 的 selected / 搜索 / 展开 / 滚动 / modal_list | `tui/overlays/*` |
| 权限 ask 的 oneshot | runtime `active_ask` |
| 权限卡绘制与按键 | `overlays/permission.rs`，字段仍挂在 `TuiView` |

删除：`McpsSkillsUi`、`delete_overlay_open`、runtime 里那份 overlay 结构体克隆。MCP 重连「开着 toast、关着 system」改为当场 `view.overlay_open(OverlayKind::Mcps)`。

TUI **不**发 `SessionCommand`。

## 4. Overlay 协议

```rust
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OverlayCommand {
    Open(OverlayOpen),
    Refresh(OverlayRefresh),
    Close(OverlayKind),
    CloseAll,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayKind {
    Help,
    Resume,
    Mcps,
    Skills,
    Copy,
    Status,
    Model,
    Rename,
    Queue,
    Rewind,
    Delete,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayAck {
    Hosted,
    Unhosted,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OverlayOpen {
    Help { session_id: String },
    Resume { entries: Vec<SessionPickerEntry> },
    Mcps { servers: Vec<McpsServerSnapshot> },
    Skills { items: Vec<SkillsOverlayItem> },
    Copy { items: Vec<String> },
    Status { lines: Vec<(String, String)> },
    Model { current: String, entries: Vec<ModelCatalogEntry> },
    Rename { initial: String },
    Queue,
    RewindPicker { points: Vec<RewindPick> },
    RewindConfirm { target: u64, preview: String },
    Delete,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OverlayRefresh {
    Mcps { servers: Vec<McpsServerSnapshot> },
    Skills { items: Vec<SkillsOverlayItem> },
    Resume { entries: Vec<SessionPickerEntry> },
}
```

`Open` 重置该面板 chrome（选中、搜索、展开）。Rewind picker 默认选**最后一项**，与现在 `RewindOverlay::picker` 一致。`Refresh` 保留选中 / 展开 / 搜索，按新数据 clamp，丢掉已经不存在的展开 key；面板没开着则 no-op。`Close` 没开着也是 no-op。

**只有 `Open + Unhosted` 才 dump。** `TuiView` 对任何 `Open` 都返回 `Hosted`（copy 空列表仍 Hosted：自己 toast「no assistant reply」，不 dump）。`NullView` 对 `Open` 返回 `Unhosted`。

`SessionView` overlay 相关收成：

```rust
fn overlay(&mut self, cmd: OverlayCommand) -> OverlayAck;
fn overlay_open(&self, kind: OverlayKind) -> bool { false }
fn hosts_overlays(&self) -> bool { false } // 原 hosts_extension_overlays
```

流式画面方法保留：`echo_user` / `echo_skill_user` / `begin_turn` / `apply_event` / `system` / `set_permission_ask` / `set_permission_preview` / `permission_resolved` / `set_permission_mode` / `set_cancelling` / `set_queue` / `set_model` / `set_header` / `set_context_window` / `set_auto_compact_threshold_percent` / `replace_items` / `reset_usage` / `frame_interval` / `needs_frame` / `tick` / `input_is_empty` / `clear_input` / `set_input` / `set_ui_operation` / `set_session_replace_pending` / `toast` / `set_skill_slash_entries`。

删除所有 `set_*_overlay`、`set_session_picker`、`set_queue_pane`、`mcps_overlay_is_open`、`skills_overlay_is_open`、`hosts_extension_overlays`。过渡期（落地第 1–3 步）旧方法可以留着，内部转调 `overlay()`；第 5 步删掉。

权限卡、斜杠补全、`@` mention 不是 `OverlayCommand`。

### `InputEvent`

已有变体保留，并增加 `QueueBeginEdit` / `QueueAbortEdit` / `QueueEdit`（原位编辑排队行，见 `2026-09-21-queue-edit-in-place-design.md`）：`Line`、`ResumeSession`、`DeleteListedSession`、`RewindConfirm` / `RewindCancel`、`DeleteConfirm` / `DeleteCancel`、`McpsReconnect`、`SkillsReload` / `SkillsToggle`、`QueueRemove` / `QueueReorder` / `QueueTake` / `QueueBeginEdit` / `QueueAbortEdit` / `QueueEdit` / `QueueSendNow`、`CtrlC`、`Eof`、`Error`。

rename / model 提交仍是 `Line("/rename …")`、`Line("/model {id}")`。

## 5. 数据流

### 打开

```text
/mcps
  → overlay_build 从 handle 做成 McpsServerSnapshot
  → view.overlay(Open(Mcps { servers }))
       TuiView: Hosted，dismiss 其它 modal，重置选中
       NullView: Unhosted → format_mcp_status dump
```

空 resume 列表、空 queue：runtime **先**判断，不发 `Open`，按今天文案 `system` / toast。

`/rewind` 不接受参数：设 `pending_rewind = Some(last)`，再 `Open(RewindPicker { points })`。带参数是 `InvalidUsage`，不设 `pending_rewind`，不发 overlay。NullView 未托管时 `pending_rewind` 仍在，测试继续 `Line("y")`/`Line("n")`。

Rewind picker 里按 Enter 切到 confirm **只改 TUI 本地状态**，不经过 runtime、不发 `OverlayCommand`。斜杠路径不再 `Open(RewindConfirm)`。确认后 TUI 发已有的 `RewindConfirm { target }`（target 来自 TUI 当前选中，不必等于 `pending_rewind`）；runtime 用事件里的 target，并清掉 `pending_rewind`。

`/delete`：设 `pending_delete = true`，再 `Open(Delete)`。

### 刷新

```text
McpServersUpdated / skills reload 完成 / 列出会话被删
  → overlay(Refresh(…))
       开着：换数据、保留 chrome
       关着：no-op
```

队列内容变化仍走 `set_queue`（TUI 在 queue pane 开着时 clamp 选中），不走 `Refresh`。

### TUI 内关闭

Esc 关掉 help / resume / mcps / skills / copy / status / model / rename / queue：**不**发 `InputEvent`。runtime 不再需要 `sync_from_view`。

Esc 关掉 rewind / delete：仍发 `RewindCancel` / `DeleteCancel`，runtime 清 `pending_*`。

Ctrl+C：TUI 仍发 `InputEvent::CtrlC`（并关掉 help/mcps/skills/resume/copy/status/model/rename/queue）。runtime：

1. 若 `pending_rewind`：清掉并 `Close(Rewind)`，return
2. 若 `active_ask`：关掉 delete 确认（与现在 `dismiss_delete_overlay` 相同）
3. 否则若 `pending_delete`：清掉并 `Close(Delete)`，**不**取消 turn
4. 否则走现在的取消 / 清输入 / 退出

### 换会话

`apply_replaced_session_to_view` 改为一次 `overlay(CloseAll)`，再加上今天已有的 `set_permission_ask(None)` / `replace_items` / `reset_usage` 等。打开一个 modal 时，**TUI 自己** `dismiss_peer_modals`。清的集合与今天相同：help / mcps / skills / resume 互斥，并清 copy / status / model / rename / queue / slash / mention。**不清** rewind / delete / permission。runtime 不为「打开 help」发 10 条 `Close`。

### 快照建造

`resume_picker_entries`、`rewind_picks_from_items`、`copy` 文本列表、`status` 行、MCP rows、skills items 仍在 `session_ui/overlay_build.rs`。结果是 `OverlayOpen`，不再带 `selected`。help 行仍由 TUI 从 `session_id` + `slash_commands()` 生成。

`RenameOverlay` 的 grapheme 编辑方法从 `session_ui` 搬到 `tui/overlays/rename.rs`。

## 6. SessionRuntime

`run_session_loop_with_max_turns` 里那些局部变量变成一个结构体。`select!` 只做多路复用：

- `on_session_event`
- `on_permission_ask`
- `on_input` → `dispatch_input` / `handle_line`
- `on_terminal` → `view.handle_terminal`
- `on_tick`
- oneshot 完成（compact / rewind / delete / mcp / skills / cancel ack / replace）

`handle_line` 不再吃二十个参数。斜杠副作用（发 compact、改 permission mode、打开面板）留在 runtime。

`notify_user(view, overlay_open, …)` 的 `overlay_open` 改为 `view.overlay_open(kind)`，不再读 runtime 缓存。

## 7. TUI 内部

`TuiView` 留下：终端、transcript / input / scrollback / turn_status、主布局、`SessionView`、`handle_crossterm` 里与 overlay 无关的全局键（Ctrl+C / Ctrl+D / Ctrl+R / Ctrl+T 切换 todo 卡片 / `?` / Ctrl+`.` / resize / paste 分发）。

```text
TuiView
  transcript, input, scrollback, permission, OverlayHost
OverlayHost
  help / resume / mcps / skills / copy / status / model
  rename / queue / rewind / delete
  共用 ModalListState + ModalWindowState
  （help、mcps、skills、resume 共用；切换时重置）
```

权限卡字段留在 `TuiView`：与 modal 共存，按键优先级最高。斜杠补全和 `@` mention 仍在 `InputBox`。

### 按键优先级（锁死，与现在相同）

1. permission
2. delete
3. rewind
4. 过小终端 + 全屏 modal → Esc 关掉
5. modal 搜索框吃字符
6. resume → help → mcps → skills
7. copy → status → model → rename → queue
8. slash / mention Esc
9. Esc 武装 rewind/clear
10. slash / mention 卡片
11. 输入盒 / scrollback

每个 overlay 文件导出 `handle_key`。`OverlayCtx` 只含 `TuiView` 上与 `OverlayHost` **不相交**的只读字段：`width` / `height` / `page_step` / `queued` / `cwd`。**不含** `modal_list` / `modal_chrome`（它们属于 `OverlayHost`，放进 ctx 再 `handle_key(&mut self, ctx)` 会双重可变借用）。`OverlayHost::handle_key` 内部拆借自己的字段再调用各面板。不要传入整个 `TuiView`（permission 除外，见下）。

`OverlayHost::dismiss_peers(keep)` 只清 overlay 字段并重置共用 chrome。slash / mention 关闭由 `TuiView` 包装：

```rust
fn dismiss_peer_modals(&mut self, keep: OverlayKind) {
    self.overlays.dismiss_peers(keep);
    self.input.dismiss_slash();
    self.input.dismiss_mention();
    self.sync_mention_list();
}
```

### 绘制

`draw_at` 继续算分区。`OverlayHost` 报告行数需求（copy 条数、rewind 行数等），现有 `allocate_screen` 排版。每个 overlay 在分到的 `Rect` 里自己画。`card.rs` / `modal_window.rs` / `modal_list.rs` 仍是共享原语。

`TuiView::overlay(Open(_))` 走 `TuiView::dismiss_peer_modals` + 重置该面板。`overlay_open` 读 `OverlayHost`（Delete/Rewind 看对应 `Option`）。`hosts_overlays` 对 `TuiView` 为 true。

## 8. 错误与降级

- `Open + Unhosted` → runtime 按今天规则 dump（help 命令表、mcp 状态、status 行、rename usage、queue 列表、model catalog…）。
- copy 空列表：TUI toast，Ack 仍 `Hosted`。
- resume 列目录失败：`system(err)`，不 `Open`。
- `Refresh` / `Close` 未打开：no-op。
- `draw_if_dirty` 仍忽略绘制错误；`Drop` / panic hook 仍恢复终端。
- 不引入新错误类型。

## 9. 测试

`InputEvent` 注入路径不变。`NullView` 不托管 overlay。

`app.rs` 约 385 个测试**默认留在 `app.rs`**。`overlays/<name>.rs` 只收不碰 `TuiView` 私有字段的纯状态/按键测试（例如 `HelpState` + `handle_key`）。跨 overlay、鼠标命中、`v.help` / `v.modal_chrome` / `v.focus` / `v.header_hits` 等整屏像素测试必须留在 `app.rs`（兄弟模块读不到 `tui::app` 的私有字段）。不要为搬家把 overlay 字段改 `pub`。若某条纯逻辑测试确需看 host 状态，再加窄的 `#[cfg(test)] pub(crate)` getter，不要提前设计一整套测试接口。

测试里 `set_help_overlay(Some(HelpOverlay { session_id, selected: 0 }))` 换成 `overlay(Open(Help { session_id }))`。`TuiView::headless_for_test` 保留。`session_ui_tests.rs` 的 `InputEvent` 注入不变；`RecordingView` 改记 Delete 是否打开。

`session_ui.rs` 里现有 `#[cfg(test)]` 跟着拆到对应模块。

## 10. 落地顺序

一次 spec，分步合入。每步 `cargo test -p nanobuild`。

1. 抽出 `ui/`：把 `InputEvent`、快照类型、`SessionView` trait 挪过去。`NullView` 留在 `tui`。旧 `set_*_overlay` 暂时留在 trait 上。
2. `session_ui/` 拆文件 + `SessionRuntime`。行为不变，仍走旧 setter。
3. 加上 `OverlayCommand`。runtime 改为 `overlay()`。删 `McpsSkillsUi`。`pending_delete` 替换 `delete_overlay_open`。
4. 建 `OverlayHost`。按 help → 其它全屏 modal → 底卡（copy/status/model/rename/queue）→ 确认卡（rewind/delete）→ permission 搬。整屏/鼠标测试留在 `app.rs`。
5. 从 `SessionView` 删除旧 setter 与 `hosts_extension_overlays`。

不改 `shell` / `chat`，不改 `-p`。

## 11. 验收

- `TuiView` 不再包含各 overlay 的 `handle_*_key` / `render_*_modal` 实现。
- `session_ui` 不再出现 `HelpOverlay { selected: … }` 这类 UI 字段赋值。
- `session_ui` 与 `tui` 都只依赖 `ui`，彼此不再为 overlay 类型互相 `use`。
- 现有 TUI 与 session_ui 测试通过；无头 `-p` 测试通过。
- 手测：`/help` `/resume` `/mcps` `/skills` `/copy` `/status` `/model` `/rename` `/queue` `/rewind` `/delete`、权限卡、Ctrl+C、Esc 武装，与改前一致。
