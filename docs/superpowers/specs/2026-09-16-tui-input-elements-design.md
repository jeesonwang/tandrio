# TUI 输入框原子 element（FileRef 芯片）

日期：2026-09-16  
状态：待审核  
范围：在现有 `InputBox` 上加通用原子 element；第一颗 kind 是 FileRef（`@` 选中的文件）。绘制、光标、删除、undo 都走 element 边界。  
参考：Grok `KIND_FILE_REF` + `replace_range_with_element`（buffer 仍是 `@path`，光标进不去、Backspace 整颗删、只有选中后才上色）。不移植 `xai-ratatui-textarea`，不移植行选择器。  
修订：覆盖 `2026-09-16-tui-mention-chip-style-design.md` 的「所有 `@token` 都上色」；覆盖 `2026-09-11-tui-file-mentions-design.md` §3.3 的「单 bool 已完成芯片」。`mention_chip_parts` 色值和拆分算法仍以 09-16 为准。提交附件仍以 09-11 §4 为准。  
修订：Image 芯片、队列 `e` 与 Ctrl+C 拼回时恢复 Image 芯片，见 `2026-09-24-image-input-design.md`。历史 ↑ 与 JSONL 仍不恢复 FileRef。FileRef 的绘制和删除仍以本文为准。

## 1. 目标与非目标

### 目标

- 只有 **Tab/Enter 选中** 的文件是芯片：上色、整段删、光标整颗跳过。
- 打字中的 `@对吧`、`@src`、Esc 留下的 `@...` 是普通文字：默认前景，逐字删。
- 多颗芯片同时存在；空格后再编辑，已选芯片仍是芯片。
- 抽象是通用 `InputElement`，不是 mention 专用 bool。以后粘贴块/图片芯片加 kind，不另挖一套区间。

### 非目标

- 不引入 `xai-ratatui-textarea`，不换掉 `InputBox`。
- 不把 display 字符串和 buffer 分家（不显示成文件名）。element **不**存 `Line`；绘制仍从 buffer 切片 + `mention_chip_parts`。
- 不移植 Grok 行选择器（`:` / Ctrl-L popup）。`:range` 仍手打。
- Tab/Enter 选中文件后，在 FileRef **后面**插入一个普通空格（Grok `accept_file_search_result_inner`：`replace_range_with_element` 再 `insert_str(" ")`）。空格不是芯片；第一次 Backspace 先删空格，第二次删整颗。
- 历史 ↑、队列 `e`、JSONL **不**恢复 element（仍是纯字符串）。
- 不改提交附件解析、下拉样子（`slash_row`）、`shell::session::mentions`。
- 不改折行算法：长路径仍按 grapheme 切开，不整颗芯片换行。
- 不新增点击定位光标（输入框点击目前只聚焦）。
- 不新增主题 token。

## 2. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 抽象 | `InputBox` 持有 `Vec<InputElement>` | Grok 的 element 原语；不特判 mention bool |
| 谁变成芯片 | 仅 `complete_mention` | 对上「选中才变色 / 整段删」 |
| buffer | 仍是字面 `@rel/path` | 提交、历史、附件不用第二份文本 |
| 光标 | 只能停在 element 的 start 或 end | Grok；避免走进路径再 Backspace 整段消失 |
| 上色 | 只画 FileRef 区间 | `@对吧` 不再绿 |
| 折行 | 仍 grapheme 切 | 长路径整颗换行会撑爆输入框 |
| 持久化 | undo 快照带 elements；历史不带 | 第一期最小；列表已在编辑器状态里 |

否决：方案 A（mention 专用区间，下一颗芯片还要再写一遍）；整段替换 textarea。

## 3. Element 模型

新建 `crates/nanobuild/src/tui/text_element.rs`：

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InputElementKind {
    FileRef,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct InputElement {
    pub kind: InputElementKind,
    pub start: usize, // inclusive byte
    pub end: usize,   // exclusive byte
}
```

不变量：`start < end`，`start`/`end` 是 char boundary，区间互不重叠，按 `start` 升序。`InputBox` 在每次改 buffer 后维护。

光标相对一颗 element：

| 位置 | 含义 |
| --- | --- |
| `cursor == start` | 合法：芯片头（`@` 前） |
| `start < cursor < end` | **内部**，非法，必须吸附 |
| `cursor == end` | 合法：芯片尾 |

`cursor` 同时等于前一颗的 `end` 和后一颗的 `start` 时（两颗紧贴）：算后一颗的头。Tab/Enter 会在芯片后插空格，所以连续选中两颗不会紧贴；若用户删掉中间空格，一颗 FileRef 后面紧贴另一颗或普通字是允许的。

## 4. 光标

所有把 `cursor` 放进 buffer 的入口，结束后不得停在 **开区间** `(start, end)`。`start` 和 `end` 都是合法停靠点。

左右分两步，第二步只处理开区间，避免「芯片后一个空格按 ←」连空格带芯片一起跳过，或「芯片前一个字按 →」整颗飞走：

- `move_left`：若已在 `(start, end]`（含尾），一步到 `start`。否则先退一 grapheme；**仅当**落到 `(start, end)` 再到 `start`。因此：在尾上 ← 跳整颗；在尾后的空格上 ← 先落到尾。
- `move_right`：若已在 `[start, end)`（含头），一步到 `end`。否则先进一 grapheme；**仅当**落到 `(start, end)` 再到 `end`。因此：在头上 → 跳整颗；在头前一个字上 → 先落到头。
- `move_home` / `move_end` / `move_word_*` / `move_visual_vertical`：先按现有规则落地，若在开区间内再按方向吸到 `start`（向左/上）或 `end`（向右/下）。

## 5. 编辑

`after_edit` **不得**清空 `elements`（这是现在单 bool 丢芯片的原因）。

### 5.1 登记

`complete_mention` 用 `@path` + 已打的 range 后缀替换当前提及 token，然后 `push` 一颗 `FileRef { start, end: start + replacement.len() }`，再在 `end` 插入一个**不属于** FileRef 的空格，光标放空格后，`mention_dismissed = true`。已有 element 按替换点平移。空格与芯片同一 undo 步。在芯片尾手打 `:range` 仍会拉长 FileRef（先 ← 落到 `end`，再打 `:`）。

### 5.2 插入

在 `at` 插入长度为 `n` 的文本：

1. 若 `at` 等于某颗 `FileRef.end`，且插入后 `[start, at+n)` 仍是同一 `@token`（无空白）且 `mention_range_being_appended(rest)` 为真（含刚打出的 `:`、半截 `:10-`）：插入并 `end += n`。下拉保持关闭。
2. 否则：插入；所有 `start ≥ at` 的 element 整体 `+= n`。`end == at` 的那颗 **不** 拉长（芯片后面的普通字）。

`insert` / `insert_str` 共用这条。

### 5.3 删除

Backspace：若 `start < cursor ≤ end`，删掉 `[start, end)`，去掉该 element，光标到 `start`，后面的 element `-=` 长度。  
Delete：若 `start ≤ cursor < end`，同样整颗删。

未命中 element：按 grapheme 删，再对后面的 element 做 `shift_elements_delete`。

`delete_word_*`、`kill_to_line_start`、`kill_to_line_end`：先算出要删的 `[s, e)`，再扩成所有与之相交的 element 的并集，然后一次删掉。禁止留下半截 FileRef。

### 5.4 清空

`clear`、`set_text`、`submit`、`tab_complete`（整缓冲换成 slash）、历史召回：`elements.clear()`。

`dismiss_mention`（Esc）只关下拉，**不**删已有 FileRef。

### 5.5 undo

`UndoEntry` 增加 `elements: Vec<InputElement>`。`snapshot` / `restore` 一起读写。restore 后不要走「清空再 keep bool」的 `after_edit` 逻辑。

## 6. 绘制

`layout_input` 增加 `file_refs: &[(usize, usize)]`，只给这些区间走 `mention_chip_parts` 上色。空切片 = 全部默认前景。

生产路径传 `InputBox` 里 kind 为 `FileRef` 的区间。不要再用 `mention_chip_ranges`（它扫所有 `@token`）。

色值不变（09-16）：`At`/`RangeSep` `DIM` `#6A6A6A`，`Path` `TOOL_PATH` `#A7D7A0`，合法 `Range` `TOOL_NUMBER` `#7DD3FC`，无 `bg`，无 `Modifier::DIM`。半截 range 整段 Path。`foo@bar` 不是 token，也不是 element。

`› ` / 续行缩进 / 非 FileRef 正文：`Span::raw`。

## 7. 下拉

`mention_open`：现有「光标在 `@token` 里、非 slash、未 dismiss」**并且** `cursor` 不落在任何 FileRef 的 `[start, end]`（含两端）。站在已选芯片上（含尾）不开下拉。

过滤、8 行卡、Esc 留下 `@...` 不变。Esc 后那段不是 element，不上色，逐字删。

## 8. 文件

| 路径 | 职责 |
| --- | --- |
| `crates/nanobuild/src/tui/text_element.rs` | `InputElementKind`、`InputElement`、平移 / 吸附 / 删除并集。无 UI。 |
| `crates/nanobuild/src/tui/input_box.rs` | 持有 `elements`；complete / 插入增长 / 原子删 / 光标跳过 / undo。删掉 `mention_chip_completed`。 |
| `crates/nanobuild/src/tui/app.rs` | `layout_input` 只画 FileRef 区间。 |
| `crates/nanobuild/src/tui/file_mentions.rs` | `mention_chip_parts` 不动。 |

`mention_chip_ranges` 可留着，绘制不再调用。

## 9. 测试

`text_element.rs`：插入前/中/后平移；删除重叠去掉 element；`expand_range_to_elements`；`snap_left` / `snap_right`。

`input_box.rs`：

- `@src` 逐字 Backspace，无 element。
- `complete_mention("src/main.rs")` 后有一颗 FileRef，buffer 为 `@src/main.rs `（尾空格不在 element 里）；第一次 Backspace 删空格，第二次清空芯片。
- 选中 → 空格 → 再 Backspace（空格）→ 再 Backspace：**整颗芯片没了**（替换 `mention_chip_delete_clears_after_further_edits`）。
- 两颗芯片：删后面一颗，前面区间仍是原来的 `(start, end)`。
- 选中后 `mention_open() == false`（光标在头或尾都如此）。
- 在 end 打 `:2-3`：element 拉长；再 Backspace 一次清空。
- 在 end 打 `x`：element 长度不变；Backspace 先删 `x`，再删整颗。
- 在 end 按 ← 到 start，再 → 回到 end；`cursor` 从不在 `(start, end)` 内部。
- 站在芯片上 `mention_open() == false`。
- undo 恢复 buffer **和** FileRef 区间。

`app.rs` `layout_input`：

- 无 `file_refs`：`@对吧`、`@src/main.rs` 都没有 `TOOL_PATH`。
- 有 FileRef 覆盖 `@src/main.rs`：与 09-16 相同的 `@` DIM / 路径 TOOL_PATH / 无紫底。
- `see @src/a.rs x` 只在 element 区间上色。
- 两颗 element、合法 `:2-3`、半截 `:10-`、折行保持路径色：只在传入的区间上成立。
- `foo@bar` 仍不上色。

芯片删除 / Tab 插入回归：`mention_backspace_deletes_whole_chip`、`mention_enter_inserts_at_rel_path`。

crate `nanobuild`。测试：`cargo test -p nanobuild --lib --offline <filter>`。

## 10. 与旧 spec

- 09-16 §2「上色范围 = 所有 `@token`」作废，改由本文件 §6。
- 09-11 §3.3「删除键一次删掉整个 token」保留，实现改为 FileRef element，且 **多颗、跨空格仍有效**；光标规则见本文件 §4。
- 09-11 §4 附件仍从 User 文本解析 `@token`，不要求是 element。手打 `@src/main.rs` 提交仍可附上文件，只是输入框里不是芯片。
