# TUI 只读活动组 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 落地混合只读活动组、两级展开、稳定导航和默认开合规则，使 Edit / Write / Bash 默认展开，Read / List / Search / Thought 正文及普通组默认折叠。

**Architecture:** transcript 保留原始条目及成员 `collapsed`，新增纯函数活动分组模块与 TUI 持有的独立组状态。缓存根据带类型的组头 / 成员目标生成行、命中和来源锚点，绘制阶段再应用选中符号与颜色。保留现有单工具结构化 renderer，组内逐成员调用，取消旧合并正文路径。

**Tech Stack:** Rust、现有 ratatui / crossterm、unicode-width / unicode-segmentation；沿用现有 Rust 单元测试，不新增运行时依赖。

**Spec:** [2026-09-08-tui-activity-group-design.md](../specs/2026-09-08-tui-activity-group-design.md)。执行前完整阅读，本文任务编号映射 spec 的 25 项测试要求。

## Global Constraints

- 不改工具给模型的 `prompt_text`，不改 session 事件协议。
- 不把 `bash`、`write_file`、`search_replace`、`get_task_output`、`kill_task`、未知工具收进活动组。
- 成组门槛：工具成员数 ≥ 2；Thought 不计入门槛。
- 组开合不得改写任何成员的 `collapsed`。
- 不给活动组或组内 Read 画 `ToolFrame` 左轨；不在行号 gutter 里画 `│`。
- 普通新组默认折叠；动态迁移保留需要保持可见的成员，不覆盖用户开合。
- 单条和组内 Search 完整展示已有结果，保留工具截断标记；Bash 保留输出预算、显示长度限制和截断提示。
- 未选中普通标题 muted，运行 / 失败保留状态色，正文不随标题变灰。
- 不实现 Hook 后缀、Web/MCP/Subagent 桶、成员省略 “N more”、全新 session 协议或配置开关。
- 本文只规划；开始实现前遵守执行时的工作区隔离要求。本次工作区已有大量未提交改动，不能从纯 HEAD 起步而丢失当前 Read 3a / session 改动，不能重置或覆盖它们。
- 下列路径均相对仓库根目录。每任务提交是执行阶段检查点，须先确认暂存 diff 仅包含该任务；共享脏文件用 `git add -p`，不要整仓 `git add .`。

## 复核结论与当前实现证据

显示设计可实施：高信息量的 Edit / Bash 默认展开，重复检索默认收起；组头可独立导航；展开状态与选中态分离；失败和运行提示不因弱化标题消失。视觉示例中的省略成员 / Bash 正文仅为说明，真实渲染按 spec 显示。

2026-09-08 本地核对：图项目 `nanobuild`，Tier 2，图 generation `2026-09-04T17:13:25Z`，相关源码 metadata 已改变，图定位后已回读当前源码。执行时重新检查最新 diff 和覆盖率，以下用符号定位，不依赖旧行号。

| 当前边界 | 执行含义 |
| --- | --- |
| `transcript.rs::readonly_tool` 已将 Read / List / Search 初始化折叠；ToolStarted、权限预览、历史重建均有入口 | 补齐默认矩阵和状态保留测试，不另造默认设置系统 |
| `collapse_failed_edit` 在 `permission_resolved` 和 `finish_running` 路径强制 `collapsed = true` | 按新规则去掉强制收起，保留错误信息与预览，更新原自动折叠测试 |
| `scrollback.rs::display_entries` 只分组同名完成工具，snapshot 决定整体折叠 | 替换为混合扫描 + 独立组状态 |
| `sync_with_cwd` 仅按 model 渲染版本和显示环境提前返回 | 必须纳入组状态版本、会话身份 |
| `line_hit` 返回整组 id，`sync_scrollback` 将选择压回 `representative_id` | 全链路迁移目标身份，不能仅更换导航列表 |
| `PaintedLine.anchor_entry_id` 仅能表示成员数字 id | Header 也需带组 / 成员目标，正文保留 region / offset |
| `render.rs::SEARCH_OUTPUT_VISIBLE_LINES = 16`；`TOOL_OUTPUT_VISIBLE_LINES = 8` | 移除 Search 显示裁剪，不误删 Bash 8 行策略 |
| `Tool` 没有独立 command 或每条 render_revision 字段 | 缓存比较真实字段，命令来自 display / summary；模型版本是整体版本 |
| `TranscriptEntry` 还含 `Worked` / `System` | 它们必须打断 run，不能漏掉错误消息或跨轮次汇总 |

## 文件分工与依赖

| 文件 | 责任 |
| --- | --- |
| 新建 `crates/nanobuild/src/tui/activity.rs` | run 扫描、typed target、独立状态迁移；不绘制、不执行工具 |
| 新建 `crates/nanobuild/src/tui/activity_header.rs` | 分桶文案、状态区、单行宽度预算；不管理焦点 |
| 修改 `crates/nanobuild/src/tui/mod.rs` | 注册两个模块及内部导出 |
| 修改 `crates/nanobuild/src/tui/transcript.rs` | 失败 Edit 保留开合；默认值和事件回归 |
| 修改 `crates/nanobuild/src/tui/scrollback.rs` | DisplayEntry、缓存失效、目标行范围、来源锚点、两级渲染接入 |
| 修改 `crates/nanobuild/src/tui/render.rs` | 分离成员头 / body，Search 裁剪、header metadata、单卡一致性 |
| 修改 `crates/nanobuild/src/tui/tool_display.rs`、`tool_renderers/mod.rs` | 复用单成员结构化正文，移除旧组专属拼接 |
| 修改 `crates/nanobuild/src/tui/tool_renderers/read.rs` | 移除被替代的旧组路径头拼接，保留单 Read 3a |
| 修改 `crates/nanobuild/src/tui/markdown.rs` | 增加仅供标题使用的状态 / 指示符 role，更新穷尽匹配 |
| 修改 `crates/nanobuild/src/tui/app.rs` | TUI 组状态、键鼠路由、滚动、绘制样式、会话清理 |
| 现有各文件 `#[cfg(test)] mod tests` | 就近添加单元 / 集成行为测试；不单独创建二进制或公共测试 API |

任务顺序：1 → 2 → 3 → 4 → 5 → 6 → 7。任务 2/3 的纯模块可独立验证；任务 4/5 才接入真实 UI。不要为并行而同时改同一个 `app.rs` / `scrollback.rs`。

## Task 1：锁定默认开合及失败 Edit 行为

**Files:** Modify/Test `crates/nanobuild/src/tui/transcript.rs`。

**Interfaces:** 沿用 `TranscriptModel::apply_event`、`set_collapsed`、`replace_items`。将 `collapse_failed_edit` 更名为 `record_failed_edit(summary: &mut String, output: &mut String, display: &Option<ToolDisplayData>, fallback_reason: &str)`，保留整理 summary / 错误原因的逻辑，不再接收或修改 collapsed。

- [ ] 在原 `tests` 模块加入矩阵回归，使用原有 `now()` / `tick()`：

```rust
#[test]
fn activity_defaults_cover_live_tools() {
    for (name, expected) in [
        ("bash", false), ("write_file", false), ("search_replace", false),
        ("read_file", true), ("list_dir", true), ("grep", true),
    ] {
        let mut model = TranscriptModel::default();
        model.apply_event(&SessionEvent::ToolStarted {
            call_id: "c".into(), name: name.into(),
            summary: "example".into(), display: None,
        }, now(), tick());
        assert!(matches!(&model.entries()[0],
            TranscriptEntry::Tool { collapsed, .. } if *collapsed == expected));
    }
}

#[test]
fn activity_denied_edit_keeps_expansion() {
    let mut model = TranscriptModel::default();
    model.set_permission_preview("search_replace", &permission_edit_preview());
    let id = model.entries()[0].id();
    model.set_collapsed(id, false);
    model.permission_resolved(false);
    assert!(matches!(model.entry(id), Some(TranscriptEntry::Tool {
        collapsed: false, status: ToolStatus::Failed, ..
    })));
}
```

- [ ] 运行 `cargo test -p nanobuild --bin nanobuild activity_`。默认矩阵可能已通过；权限拒绝展开测试应因当前强制折叠失败，记录实际断言，不能把已有通过当作新增行为证据。
- [ ] 去掉 `record_failed_edit` 的 collapsed 参数及赋值，修改两个调用点；删除调用处不再需要的字段绑定。保留错误文本、display hunks、call_id 匹配和状态更新。
- [ ] 将矩阵复制到历史构造入口（按现有 `readonly_tools_default_collapsed` 的 `ConversationItem` 构造方式）；为 false / true 两种用户状态分别发送 `ToolOutputDelta`、`ToolFinished { ok: false }` 并断言状态不变。更新原取消预览测试名称及期望，保留 hunks 和 cancelled 断言。Thought 用现有 ReasoningDelta / 完成测试验证默认折叠且手动展开保留。
- [ ] 运行 `cargo test -p nanobuild --bin nanobuild tui::transcript::tests`；全部通过后审查局部 diff，按执行授权提交检查点 `fix(tui): preserve tool expansion through failures`。

## Task 2：混合 run、独立目标与状态迁移纯模块

**Files:** Create/Test `crates/nanobuild/src/tui/activity.rs`; Modify `crates/nanobuild/src/tui/mod.rs`。

**Interfaces（新增类型，全为 pub(crate)）：**

```rust
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use super::transcript::{EntryId, TranscriptEntry};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum InteractionTarget {
    GroupHeader(EntryId),
    Member(EntryId),
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ActivityRun {
    pub group_id: EntryId,
    pub members: Vec<EntryId>,
    pub entry_range: Range<usize>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ActivityUnit {
    Single(usize),
    Group(ActivityRun),
}
#[derive(Clone, Debug, Default)]
pub(crate) struct ActivityState {
    expanded: HashMap<EntryId, bool>,
    revision: u64,
}
```

提供以下方法：`scan_activity(&[TranscriptEntry]) -> Vec<ActivityUnit>`；`ActivityState::{revision(&self) -> u64, expanded(&self, EntryId) -> bool, set_expanded(&mut self, EntryId, bool), clear(&mut self)}`；`reconcile(&mut self, previous: &[ActivityUnit], current: &[ActivityUnit], entries: &[TranscriptEntry], keep_visible: &HashSet<EntryId>) -> HashMap<InteractionTarget, InteractionTarget>`。返回映射覆盖旧组头；成员存在则身份不变。调用层在变化前计算 keep_visible，状态模块不读屏幕。

- [ ] 用真实 model 创建条目，避免构造私有 `EntryId(u64)`；先添加测试：

```rust
#[test]
fn activity_mixed_run_uses_first_tool_id() {
    use chrono::Local;
    use shell::SessionEvent;
    use std::time::Instant;
    use super::super::transcript::TranscriptModel;
    let mut model = TranscriptModel::default();
    for (i, name) in ["read_file", "grep", "list_dir"].iter().enumerate() {
        model.apply_event(&SessionEvent::ToolStarted {
            call_id: i.to_string(), name: (*name).into(),
            summary: "x".into(), display: None,
        }, Local::now(), Instant::now());
    }
    let units = scan_activity(model.entries());
    let ActivityUnit::Group(run) = &units[0] else { panic!("expected group") };
    assert_eq!(units.len(), 1);
    assert_eq!(run.members.len(), 3);
    assert_eq!(run.group_id, model.entries()[0].id());
    assert_ne!(InteractionTarget::GroupHeader(run.group_id),
               InteractionTarget::Member(run.group_id));
}
```

- [ ] 注册模块，运行 `cargo test -p nanobuild --bin nanobuild activity::tests`，确认新接口尚未实现时失败。
- [ ] 按扫描白名单实现：Read/List/Grep 与已完成 Thought 延伸片段；所有其他 variant 打断。片段工具计数少于 2 时逐条 Single。保存原顺序，group_id 跳过领先 Thought，成员引用范围不能漏尾 Thought。
- [ ] 实现状态方法，重复 set 不增加 revision。reconcile 对新旧成员集合求交：多来源优先合并；单来源继承；无来源以已有展开成员或 keep_visible 初始化。只用旧组 expanded 判断旧组是否开启，不能用其中隐藏成员的 collapsed 重开它；完成迁移后丢弃不再存在的组键。
- [ ] 加入表驱动断言覆盖 spec 3–5、7、9–11：两个关闭来源 + 未阅读 Thought 合并仍关；任一来源开则开；阅读 Thought 合并开；拆组继承；代表删除重键；clear 后同 id 不继承。可将真实 model 条目 clone 为 Vec 后修改 Thought live 或删除条目，测试纯迁移，不给生产 model 增加测试专用变更 API。
- [ ] 运行本模块测试通过，检查只扫描一次、不复制正文进入 ActivityRun；检查点 `feat(tui): model mixed activity runs and group state`。

## Task 3：组标签、状态区与窄屏预算

**Files:** Create/Test `crates/nanobuild/src/tui/activity_header.rs`; Modify `crates/nanobuild/src/tui/mod.rs`, `markdown.rs`。

**Interfaces:** 消费真实 `TranscriptEntry`。新增 `ActivityHeader { buckets: Vec<(ActivityKind, usize, bool)>, running: usize, failed: usize }`，`ActivityKind::{Read, Search, List}`；`ActivityHeader::from_members(&[&TranscriptEntry]) -> Self`、`label(&self) -> String`、`spans(&self, expanded: bool, width: usize) -> Vec<MdSpan>`。buckets 的 bool 表示该桶存在 Running。新增 `SpanRole::{ToolIndicator, ToolRunning, ToolFailed}`，仅用于显示，更新所有穷尽 role 匹配，普通 Markdown 不产生这些 role。

- [ ] 添加可直接从字段构造的宽度测试，label 包含状态后缀：

```rust
#[test]
fn activity_status_survives_narrow_width() {
    let h = ActivityHeader {
        buckets: vec![(ActivityKind::Read, 2, false),
                      (ActivityKind::Search, 1, true)],
        running: 1, failed: 1,
    };
    assert_eq!(h.label(), "Read 2 files, Searching 1 pattern · 1 running · 1 failed");
    for (width, expected) in [(5, "› !~"), (2, "!~"), (1, "!"), (0, "")] {
        let text: String = h.spans(false, width).iter().map(|s| s.text.as_str()).collect();
        assert_eq!(text, expected);
    }
}
```

- [ ] 运行 `cargo test -p nanobuild --bin nanobuild activity_header::tests` 确认失败。
- [ ] 使用 Vec 保持首次桶顺序，计数所有状态调用；Thought 忽略。生成动词、名词复数、统一状态后缀，各状态为独立 span，禁止依赖纯字符串后缀猜颜色。
- [ ] 先预留开合符与完整状态，剩余桶右截断加省略号；状态放不下依次用计数紧凑式和符号紧凑式。宽度 2–4 有状态时省略指示符；宽度 1 失败优先；0 返回空。按 grapheme 与 `UnicodeWidthStr` 累加，不拆 emoji / 中文。普通单卡标题在 Task 4 复用相同预算算法，路径部分才允许中间截断。
- [ ] 增加 80/20/5/4/2/1/0、多个失败计数、无状态、单状态、首次 List / 重复同路径测试；断言列宽不超预算、状态 role 不丢。所有穷尽匹配编译通过，检查点 `feat(tui): render bounded activity summaries`。

## Task 4：接入两级渲染与缓存版本

**Files:** Modify/Test `scrollback.rs`, `render.rs`, `tool_display.rs`, `tool_renderers/mod.rs`, `tool_renderers/read.rs`（均位于 `crates/nanobuild/src/tui/`）。

**Interfaces:** 消费 Task 2/3。`ScrollbackCache::sync_activity(&mut self, model: &TranscriptModel, width: usize, cwd: Option<&Path>, units: &[ActivityUnit], state: &ActivityState, session_epoch: u64)` 为新增生产同步入口。新增 `render_activity_member(entry: &TranscriptEntry, width: usize, cwd: Option<&Path>) -> Vec<PaintedLine>`，输出一个单行头及按 collapsed 决定的 body。`PaintedLine` 增加 `target: Option<InteractionTarget>` 与 `header: Option<HeaderPresentation>`；`HeaderPresentation { readonly: bool, expanded: bool, group: bool }`，derive Clone/Copy/Debug/PartialEq/Eq。旧单卡 renderer 继续可用，但必须填入相同 metadata。

- [ ] 在原 scrollback tests 使用已有 `finish_tool` / `flatten`，增加纯组状态刷新测试：

```rust
#[test]
fn activity_toggle_invalidates_without_model_change() {
    use crate::tui::activity::{scan_activity, ActivityState, ActivityUnit};
    let mut model = TranscriptModel::default();
    finish_tool(&mut model, "a", "read_file", "a.rs");
    finish_tool(&mut model, "b", "grep", "needle");
    let units = scan_activity(model.entries());
    let ActivityUnit::Group(run) = &units[0] else { panic!("group") };
    let mut state = ActivityState::default();
    let mut cache = ScrollbackCache::new();
    cache.sync_activity(&model, 80, None, &units, &state, 1);
    let before = cache.total_lines();
    let revision = model.render_revision();
    state.set_expanded(run.group_id, true);
    cache.sync_activity(&model, 80, None, &units, &state, 1);
    assert_eq!(revision, model.render_revision());
    assert!(cache.total_lines() > before);
    state.set_expanded(run.group_id, false);
    cache.sync_activity(&model, 80, None, &units, &state, 1);
    assert_eq!(cache.total_lines(), before);
}
```

- [ ] 运行 `cargo test -p nanobuild --bin nanobuild activity_toggle_invalidates_without_model_change` 确认新接口 / 行数断言失败。
- [ ] DisplayEntry 由 ActivityUnit 投影，组 snapshot 名称为 `activity_group`，members 指向原条目。group_expanded 来自 state；绝不调用 all(tool_collapsed)。组头用 Task 3，展开时逐成员画头，只有展开成员调用原 body renderer。
- [ ] 抽取单成员 head/body 边界，不通过“渲染整张卡后删第一行”复用。Read body 直接走现有 render_display 代码行，不调用 read_path_line 重复路径；List/Search/Thought 在组内去掉框线及组内卡片间空行。结构化内容的 source offset 以成员为局部起点，不以组拼接位置为起点。
- [ ] 缓存同步签名包含 state.revision、session_epoch 与原有 model/environment 版本；成员 cache key 可直接保存完整 TranscriptEntry clone 并比较（延续当前快照策略）。复用比较必须含组状态与有序成员；只在变化后更新 generation。旧 sync 测试便利入口内部创建默认状态调用新入口，不能在生产路径每帧创建默认状态。
- [ ] 移除 Search head/tail 裁剪分支：`grep` 与 Read/List 一样不裁剪已返回 body；保持 Bash `TOOL_OUTPUT_VISIBLE_LINES`。结构化和 Generic 截断标记保留。为 24 行 Search 比较单卡与组内内容；断言单 Read 路径出现一次，两个展开 Read 正文同时存在，收组后消失再展开恢复。
- [ ] 迁移旧同名组测试到 activity_group；在生产引用移除后清理旧 `read_file_group` / `list_dir_group` 专用拼接和死代码。不要为了保留旧截图期望再留一套并行分组模型。
- [ ] 运行 `cargo test -p nanobuild --bin nanobuild tui::scrollback::tests` 和 `cargo test -p nanobuild --bin nanobuild tui::render::tests`，完成后检查点 `feat(tui): render two-level activity groups`。

## Task 5：目标导航、点击与滚动锚点统一

**Files:** Modify/Test `crates/nanobuild/src/tui/app.rs`, `scrollback.rs`。

**Interfaces:** `TuiView` 持有 `ActivityState`、上一版 `Vec<ActivityUnit>` 和 `session_epoch: u64`，selection 改为 `Option<InteractionTarget>`。缓存新增 `interactive_targets() -> Vec<InteractionTarget>`、`target_span(InteractionTarget) -> Option<(usize, usize)>`；`interactive_in_view` 返回 typed target；`LineHit` 携带 `target: InteractionTarget`。`ScrollAnchor` 的身份改为 target，保留现有 AnchorPoint 与 visual generation。非交互文本锚点仍用 `Member(id)` 作为条目来源，但不加入交互序列。

- [ ] 在 scrollback 测试基于 Task 4 fixture 增加真实导航断言：

```rust
// 置于 Task 4 的组创建和展开测试中，展开同步完成后：
let expected: Vec<_> = std::iter::once(
    InteractionTarget::GroupHeader(run.group_id)
).chain(run.members.iter().copied().map(InteractionTarget::Member)).collect();
assert_eq!(cache.interactive_targets(), expected);
assert_ne!(cache.target_span(expected[0]), cache.target_span(expected[1]));
let (head, _) = cache.target_span(expected[0]).unwrap();
let (member, _) = cache.target_span(expected[1]).unwrap();
assert_eq!(cache.line_hit(head).unwrap().target, expected[0]);
assert_eq!(cache.line_hit(member).unwrap().target, expected[1]);
```

- [ ] 运行 `cargo test -p nanobuild --bin nanobuild activity_` 确认未迁移目标的测试失败，再实现按目标建立行范围。Header 查找必须同时匹配 target 和 AnchorPoint::Header；正文定位匹配 target/region/offset，不能回退为整组 start_line。
- [ ] `sync_scrollback` 顺序：从旧布局及当前 selection/anchor 取 keep_visible → 扫描新 units → reconcile → 映射 focus/anchor → sync_activity → 解析新行位置。后续普通重绘不重置组状态。彻底移除无条件 representative_id 重映射。
- [ ] 键盘按 spec 表路由，核心动作按以下分支组织；`id` / `group_id` 从当前 target 和 units 取得，不通过数字相等推断类型：

```rust
match target {
    InteractionTarget::GroupHeader(group_id) => {
        let expanded = self.activity_state.expanded(group_id);
        self.activity_state.set_expanded(group_id, !expanded);
    }
    InteractionTarget::Member(id) => {
        self.transcript.toggle_collapsed(id);
    }
}
```

Enter 使用上述 toggle；Right/Left 使用明确状态判定。展开组头 Right 进入首成员；成员折叠 Left 收组；单卡折叠 Left 无操作。保留 Up/Down 不循环、组头独立槽与 Home/End 用户跳转行为。
- [ ] 鼠标释放时根据未拖拽的 header hit 切换目标；正文 / gutter / gap 不切组。改造现有鼠标测试，分别点击数字 id 相同的组头和首成员。拖拽选择必须抑制 toggle，不能 mouse-down 先收组破坏复制。
- [ ] 手动开合保存目标头屏幕行，内容锚定保存来源偏移；折叠隐藏回组头，删除回最近存活条目，距离相同优先后方；夹取合法 scroll。选择另一个目标时使其标题可见；若滚动定位与旧锚点冲突，以显式导航目标可见为准。流式 follow 保持底部，显式操作退出，End 恢复。
- [ ] 完整 replace_items 清状态、上一布局、selection、text_selection、命中/anchor，增加 session_epoch；局部变更使用 reconcile，不当作全会话替换。扩展现有 `replace_items_clears_selection_hits_and_anchor_late_copy_only_toasts` 验证同数字 id 也不泄漏。
- [ ] 运行 `cargo test -p nanobuild --bin nanobuild tui::app::tests` 与 scrollback tests；检查点 `feat(tui): navigate activity headers and members independently`。

## Task 6：选中符号、标题亮度与复制一致性

**Files:** Modify/Test `crates/nanobuild/src/tui/app.rs`, `render.rs`, `scrollback.rs`；消费 Task 3 的 role 与 Task 4 的 HeaderPresentation。

**Interfaces:** 将绘制调用改为 `paint_entry_line(line: PaintedLine, width: usize, animation_tick: u64, selected: bool) -> Line<'static>`。selected 由 typed hit + scrollback focus 在绘制前决定；`compose_style` 增加 `header: Option<HeaderPresentation>, selected: bool` 参数。没有 header 时完整沿用正文样式。

- [ ] 新增以下样式断言，放入 app tests，使用原模块导入的 Style/颜色工具：

```rust
#[test]
fn activity_unselected_status_is_not_dimmed() {
    let header = Some(HeaderPresentation { readonly: true, expanded: false, group: false });
    let path = SpanStyle { role: SpanRole::ToolPath, ..SpanStyle::default() };
    let failed = SpanStyle { role: SpanRole::ToolFailed, ..SpanStyle::default() };
    assert_eq!(compose_style(LineStyle::ToolHeader(ToolStatus::Failed), &path, header, false).fg,
               Some(rgb(DIM)));
    assert_eq!(compose_style(LineStyle::ToolHeader(ToolStatus::Failed), &failed, header, false).fg,
               Some(rgb(FAILED)));
    assert_eq!(compose_style(LineStyle::ToolHeader(ToolStatus::Ok), &path, header, true).fg,
               Some(rgb(TOOL_PATH)));
}
```

- [ ] 运行 `cargo test -p nanobuild --bin nanobuild activity_unselected_status_is_not_dimmed` 确认失败。
- [ ] 绘制前判定 selected；ToolIndicator span 才可替换 `◆` / `›` / `⌄`，不能全行字符串 replace。Thought/Bash/Edit 保持 `◆`；组头仅取自身 expanded。三个符号同列宽，所以纯选中不重排正文。极窄屏未产生指示符 span 时不补画字符。
- [ ] 样式优先级：状态 role → 展开组头常亮 → 选中语义色 → 普通未选中标题 DIM → 原正文处理。明确清理 inherited dim modifier，防止 FAILED 已上色仍变暗。Running 动画仅选中标题使用，失败片段不被波纹覆盖；不要将整张 ToolOutput 变灰。
- [ ] 生成 SelectableLine 时从来源范围排除 ToolIndicator 和 Read gutter；组头复制实际可见标签/状态，成员 body 保留原 joiner 与源偏移。单行标题截断时复制不恢复隐藏字符串；纯选中变符号不改可复制文本。
- [ ] 加入正文颜色不变、焦点从 Read 到 Search 恢复语义色、展开组头不选中仍亮、错误和运行共存、中文/emoji 窄标题、跨成员复制与拖拽回归。运行 app/render/scrollback 三组测试；检查点 `feat(tui): style selected activity titles without dimming output`。

## Task 7：端到端回归、视觉检查及范围收尾

**Files:** Test 上述模块的现有 tests；仅在发现实际缺陷时修改对应实现。不得修改 shell session 协议来让 TUI 测试通过。

- [ ] 执行前记录基线：`git status --short`、`git diff --stat`，确认已有改动已保留。新增缺陷测试必须先失败再修复；已有默认行为测试允许直接通过，不为制造红灯破坏正确代码。
- [ ] 以真实 SessionEvent 顺序驱动现有 TuiView 测试夹具：Read 开始→手动展开→Grep 开始→合组保持内容→Thought live→手动打开 Thought→下一 ToolStarted 完成 Thought→合组→收组→输出更新→再次展开。分别断言 targets、正文、组状态版本和手动锚点，不仅比较文本。
- [ ] 在现有 ratatui Buffer/测试绘制入口检查 80×24 和 40×12：默认 Bash/Edit 有正文；默认只读组一行；组展开后有成员；成员展开后只增加其正文；组头滚出视口后仍能选择中间 Search。禁止实际执行有副作用 Bash/Edit 来生成测试数据。
- [ ] 检查可复制结果。Read body 不含行号 gutter，标题无指示符，错误消息和取消原因仍能阅读。窄屏 20/5/4/2/1/0 为纯 renderer 测试，不要求真实终端能调到 0 列。
- [ ] 运行聚焦与整体验证（本 crate 是 bin，不能用不存在的 `--lib`）：

```bash
cargo test -p nanobuild --bin nanobuild tui::
cargo fmt --all -- --check
cargo clippy -p nanobuild --all-targets -- -D warnings
cargo test -p nanobuild
cargo test --workspace
git diff --check
```

预期命令全部退出 0；若基线已有无关失败，记录原始失败和当前复现，不扩大修改范围，也不宣称全绿。重复广泛测试仅在后续代码变更或新失败需要时执行。

- [ ] 使用最终 diff 核查没有遗留旧 `*_group` 生产分支、没有所有成员批量 set_collapsed、没有更新时重置组状态。字符串扫描仅用于清理确认，不以零命中证明运行正确。
- [ ] 对照下表逐项记录测试名及结果。更新文档状态只能在实现和验证实际完成后执行；当前 Plan 编写不改变实现状态。最终提交仅包含本任务已核实更改，报告 commit / 未提交状态和测试限制。

## Spec 覆盖矩阵

| Spec 测试编号 | 落地任务 | 核心证据 |
| --- | --- | --- |
| 1、3、4 | 2、3、4 | 白名单扫描、门槛、顺序、Worked/System 边界 |
| 2、6、8 | 4、5、6 | 单卡与两级正文、多个成员恢复、Left |
| 5、7、9、10、11 | 2、5、7 | 流式迁移、focus/anchor、会话替换 |
| 12、13、14、15 | 5、7 | typed targets、点击、可见范围、follow |
| 16、17 | 4、7 | 纯组版本、字段变化、文字选择失效 |
| 18、19、20 | 3、6、7 | 状态优先、选中语义色、宽度预算 |
| 21、22 | 4、6、7 | Search 完整已有结果、来源复制 |
| 23、24、25 | 1、4、7 | 默认矩阵、失败保持开合、Bash 限制 |

## 执行交接

本文只交付计划，尚未运行上述实现测试，也未修改 Rust 实现。默认可在当前任务使用 executing-plans 按任务执行；如用户选择 subagent-driven-development，再按该技能分配任务并逐项审核。执行时不要把规划文档中的建议提交当成可以夹带已有工作区改动的授权。
