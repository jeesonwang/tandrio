# TUI `@` 提及芯片改 Grok 路径色

日期：2026-09-16  
状态：待审核  
范围：输入框里 **已完成 FileRef** 的路径色。谁算芯片、光标、整段删见 `2026-09-16-tui-input-elements-design.md`。  
参考：Grok `styled_file_ref` / `file_ref_display`（`@` muted、路径 `theme.path`、无背景；`:range` 冒号 muted、数字 gray_bright）。不移植 Codex 文件名优先、不移植紫底 pill。  
修订：`2026-09-11-tui-file-mentions-design.md` §3.3 芯片视觉。该节原先规定 `INPUT_FOCUS` 底 + `FG` 字；本文件覆盖那一句。同日晚：补 API、range 取最后一段 `:`、禁止 `Modifier::DIM`。再晚：上色范围改为仅 FileRef element，打字中的 `@token` 不上色（见 input-elements spec）。行号语法、附件编码仍以 09-11 为准。

## 1. 目标与非目标

### 目标

- 输入框里的 `@rel/path` 看起来像 Grok 的 file-ref：完整相对路径留下，不要紫底色块。
- `@` 用 `DIM`，路径用已有 `TOOL_PATH`（`#A7D7A0`，与工具输出路径同色，有意共用）。
- 合法 `:start` / `:start-end` 的 `:` 用 `DIM`，数字（含中间 `-`）用 `TOOL_NUMBER`。

### 非目标

- 不改 `@` 下拉（仍 `slash_row` + `SLASH_SEL`）。不做 Codex 文件名主列 / 目录次列。
- 不缩短、不省略路径。不把芯片显示成文件名。
- 不新增主题常量。不用琥珀/青。
- 不改 buffer / JSONL / 历史 / 队列 `e`。底层仍是字面 `@path`。
- 不改提交时读盘、`<attached_file>`、权限跳过 toast。
- 不把芯片画进 transcript User 条。
- 不把显示字符串和 buffer 分家（不显示成文件名）。原子 element 见 input-elements spec。
- 不合并 `shell::session::mentions` 里那份 `parse_range_suffix`（附件解析，本任务不动）。
- 输入框聚焦描边仍是 `INPUT_FOCUS`。只是芯片不再用这个色当背景。
- 不上色 `foo@bar`（token 必须以 `@` 起头）。

## 2. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 形态 | 完整 `@rel/path`，语法高亮，无背景 | 紫底和输入框描边同色，整行像一块大 pill |
| 上色范围 | 仅 `complete_mention` 登记的 FileRef element | 打字中的 `@对吧` / `@src` 是普通文字；见 input-elements spec |
| 路径色 | `TOOL_PATH` | 工具输出里的路径已经是这个绿 |
| 行号 | 与 `mention_filter_needle` 同一套合法 range 才拆开画 | 非法 / 半截 `:foo` `:0-1` `:10-` 整段当路径 |
| 颜色手段 | `Style::fg(rgb(...))`，不设 `bg`，不加 `Modifier::DIM` / bold / underline | 本 TUI 的 `DIM` 是 RGB `#6A6A6A`，不是 ANSI dim |
| 实现 | `file_mentions` 导出拆分；`layout_input` 按 grapheme 上色 | 拆分跟过滤共用 range 函数；绘制仍只在 `layout_input` |

否决：浅底 `SELECT_BG`。谁上色由 input-elements spec 的 FileRef 决定（取代「所有 `@token`」）。

## 3. 视觉

输入框一行（`› ` 前缀仍 `FG`，无背景）：

```text
› @docs/superpowers/plans/2026-09-15-tui-modal-unselected-fg.md
  ^ DIM  ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^ TOOL_PATH
```

有合法行号：

```text
› @src/main.rs:10-50
  ^ DIM ^^^^^^^^^^ TOOL_PATH
              ^ DIM
               ^^^^^ TOOL_NUMBER（含中间的 `-`）
```

打字中（下拉还开着、尚未选中）**不上色**，与正文一样：

```text
› @src
  ^^^^ 默认 FG
```

| 片段 | fg | bg | modifier |
| --- | --- | --- | --- |
| 前缀 `› ` / 续行 `  ` / 非 `@token` 正文 | `FG`（或 Paragraph 默认） | 无 | 无 |
| token 的 `@` | `rgb(DIM)` | 无 | 无 |
| 路径（去掉合法 range 后） | `rgb(TOOL_PATH)` | 无 | 无 |
| 合法 range 的 `:` | `rgb(DIM)` | 无 | 无 |
| 合法 range 的 `10` / `10-50` | `rgb(TOOL_NUMBER)` | 无 | 无 |
| ghost 占位 | `rgb(DIM)`（现有） | 无 | 无 |

「无背景」= span 不设 `bg`。不要用 `BACKGROUND` 去盖。

换行后各片段保持自己的色；不要因为折到第二行就整段变回 `FG`。`› ` 宽 1+1；续行缩进仍是两空格。

## 4. 拆分规则

token = `mention_chip_ranges` 给出的那段，含前导 `@`，中间无空白。换行也是空白：`@a.rs\n@b.rs` 是两颗。

导出（`file_mentions.rs`）：

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MentionChipPart {
    At,
    Path,
    RangeSep,
    Range,
}

/// `token` 须以 `@` 开头。否则返回空。
pub(crate) fn mention_chip_parts(token: &str) -> Vec<(&str, MentionChipPart)>
```

算法（禁止再写一套 rsplit）：

1. 无前导 `@` → 空 vec。
2. 推 `("@", At)`。若 token 只有 `@`，结束。
3. `rest = &token[1..]`。`path = mention_filter_needle(token)`（已去掉 `@` 和合法尾 range）。
4. 若 `path == rest`：推 `(rest, Path)`。覆盖非法 / 半截 range：`:foo`、`:0-1`、`:`、`:10-`、`:10-3`（end < start）。
5. 否则 `rest` 必为 `{path}:{suffix}`，且 `suffix` 对现有 `parse_range_suffix` 合法。推 `(path, Path)`、`(":", RangeSep)`、`(suffix, Range)`。`suffix` 可以是 `10` 或 `10-50`；`-` 属于 `Range`，不是 `RangeSep`。

合法 range 只认 **最后一个** `:` 后面那一段（`mention_filter_needle` 用 `rsplit_once`）。因此 `@foo:bar:2` → Path `foo:bar` + Range `2`；`@foo:bar:0` 非法 → Path `foo:bar:0`。这与 `shell` 附件解析一致，但本任务不改 shell。

`foo@bar`：`mention_chip_ranges` 不会给出这段，不上色。

`@@foo`：At `@` + Path `@foo`。

## 5. 实现边界

| 路径 | 职责 |
| --- | --- |
| `crates/nanobuild/src/tui/file_mentions.rs` | 新增 `MentionChipPart`、`mention_chip_parts`。内部继续用现有私有 `parse_range_suffix` / `strip_trailing_range`，只通过 `mention_filter_needle` 暴露合法 path。不要 `pub` `parse_range_suffix`。 |
| `crates/nanobuild/src/tui/app.rs` `layout_input` | 只给 FileRef element 区间走 `mention_chip_parts`。`› ` / 续行缩进 part=`None`。芯片 span 不得带 `INPUT_FOCUS`。 |
| `crates/nanobuild/src/tui/input_box.rs` | FileRef 区间由 element 提供，见 input-elements spec。`mention_chip_ranges` 不再用于绘制。 |

`layout_input(..., file_refs)` 的 `inner_width` 含前缀列。折行测试必须把 `max_rows` 设到够显示续行。无 FileRef 时 `@token` 不上色。

crate 名 `nanobuild`。测试：`cargo test -p nanobuild --lib --offline <filter>`。

## 6. 测试

拆分（`file_mentions.rs`）：

- `@src/main.rs` → `("@", At)` + `("src/main.rs", Path)`
- `@src/main.rs:10-50` → At / Path `src/main.rs` / RangeSep `:` / Range `10-50`
- `@src/main.rs:10` → Range `10`
- `@src/main.rs:foo`、`:0-1`、`:`、`:10-`、`:10-3` → `@` + 其余整段 Path
- `@foo:bar:2` → Path `foo:bar` + Range `2`
- `@` → 只有 At
- `src/main.rs`（无 `@`）→ 空
- `mention_filter_needle("@src/a.rs:10-50")` 仍是 `src/a.rs`（回归，拆分不得改过滤）

绘制（`app.rs` `layout_input`）。必须传入 FileRef 区间；**不要**再断言存在一个 span 的 `content` 等于整段 `@src/main.rs`。

- `@src/main.rs` 且 `file_refs=[(0, len)]`、`inner_width=40`、`max_rows=1`：
  - 含 `@` 的 span：`fg=Some(rgb(DIM))`，`bg=None`，无 BOLD / DIM modifier
  - 含 `src/main.rs` 的 span：`fg=Some(rgb(TOOL_PATH))`，`bg=None`
  - 任何 span 的 `bg` 都不是 `INPUT_FOCUS`
  - 前缀 `› ` 的 `fg` 不是 `TOOL_PATH`
- `see @src/a.rs x`：`see ` 与 ` x` 无路径色；只有中间 token 上色
- `@a.rs @b.rs`：两颗都是 At+Path，中间空格 `FG`
- `@src/main.rs:2-3`：`:` 为 `DIM`，`2-3` 为 `TOOL_NUMBER`，皆 `bg=None`
- `@src/main.rs:10-`：冒号及之后整段 `TOOL_PATH`，没有 `TOOL_NUMBER`
- 折行：`inner_width=8`，前缀宽 2，内容宽 6 → 第一行 `@src/m`、第二行 `ain.rs`。`max_rows` 必须够看见续行（满行会多一格 caret 时用 3，否则 2）。两行路径片段都是 `TOOL_PATH`；`@` 仍 `DIM`。必须传入覆盖该 token 的 FileRef。

现有 `input_layout_paints_mention_tokens` 按上面第一条改写。芯片删除、Tab 插入 `@rel/path` 的行为测试不改。
