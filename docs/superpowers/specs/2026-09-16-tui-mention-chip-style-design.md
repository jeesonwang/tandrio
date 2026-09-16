# TUI `@` 提及芯片改 Grok 路径色

日期：2026-09-16  
状态：待审核  
范围：只改输入框里 `@token` 的绘制。buffer、删除芯片、下拉、提交附件不变。  
参考：Grok `styled_file_ref` / `file_ref_display`（`@` muted、路径 `theme.path`、无背景；`:range` 冒号 muted、数字 gray_bright）。不移植 Codex 文件名优先、不移植紫底 pill。  
修订：`2026-09-11-tui-file-mentions-design.md` §3.3 芯片视觉。该节原先规定 `INPUT_FOCUS` 底 + `FG` 字；本文件覆盖那一句。行号语法、芯片删除、附件编码仍以 09-11 为准。

## 1. 目标与非目标

### 目标

- 选中（以及任何已在 buffer 里的）`@rel/path` 看起来像 Grok 的 file-ref：完整相对路径留下，不要紫底色块。
- `@` 用 `DIM`，路径用已有 `TOOL_PATH`（`#A7D7A0`）。
- 合法 `:start` / `:start-end` 的 `:` 用 `DIM`，数字用 `TOOL_NUMBER`。

### 非目标

- 不改 `@` 下拉（仍 `slash_row` + `SLASH_SEL`）。不做 Codex 文件名主列 / 目录次列。
- 不缩短、不省略路径。不把芯片显示成文件名。
- 不新增主题常量。不用琥珀/青，就用现成 `TOOL_PATH`。
- 不改 buffer / JSONL / 历史 / 队列 `e`。底层仍是字面 `@path`。
- 不改 Backspace/Delete 一次删整颗已完成芯片。
- 不改提交时读盘、`<attached_file>`、权限跳过 toast。
- 不把芯片画进 transcript User 条。
- 不引入 textarea element / display Line 与 buffer 分家。
- 输入框聚焦描边仍是 `INPUT_FOCUS`。只是芯片不再用这个色当背景。

## 2. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 形态 | 完整 `@rel/path`，语法高亮，无背景 | 用户选 Grok 式；紫底和输入框描边同色，整行像一块大 pill |
| 上色范围 | 所有空白分隔的 `@token`，与现有 `mention_chip_ranges` 一致 | 现有绘制已经对所有 `@token` 上色；这次只换配色，不改芯片寿命 |
| 路径色 | `TOOL_PATH` | 工具输出里的路径已经是这个绿；不新增 token |
| 行号 | 与 `file_mentions::mention_filter_needle` 同一套合法 range 才拆开画 | 非法 `:foo` / `:0-1` 当路径，和附件解析一致 |
| 实现 | 只改 `layout_input` 的 span 分类 | 不改 `InputEvent`、不改 session mentions |

否决：仅已完成芯片上色（方案 B，多传 completed range）；浅底 `SELECT_BG`（方案 C，仍是色块）。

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
               ^^^^^ TOOL_NUMBER
```

| 片段 | fg | bg |
| --- | --- | --- |
| 前缀 `› ` / 续行 `  ` / 非 `@token` 正文 | `FG`（或 Paragraph 默认） | 无 |
| token 的 `@` | `DIM` | 无 |
| 路径（去掉合法 range 后） | `TOOL_PATH` | 无 |
| 合法 range 的 `:` | `DIM` | 无 |
| 合法 range 的 `10` / `10-50` | `TOOL_NUMBER` | 无 |
| ghost 占位 | `DIM`（现有） | 无 |

「无背景」= span 不设 `bg`。不要用 `BACKGROUND` 去盖。

换行后各片段保持自己的色；不要因为折到第二行就整段变回 `FG`。

## 4. 拆分规则

token = `mention_chip_ranges` 给出的那段，含前导 `@`，中间无空白。

1. 第一个字符是 `@` → `At`。
2. 其余调用与 `mention_filter_needle` 相同的 range 剥离：
   - 合法 `:start` 或 `:start-end`（1-based，含端点；`start >= 1`；若有 `end` 则 `end >= start`；两端都是 ASCII 数字）→ 冒号前是 `Path`，`:` 是 `RangeSep`，冒号后是 `Range`。
   - 否则整段其余都是 `Path`（包括 `@src/a.rs:foo`、`@src/a.rs:0-1`、`@src/a.rs:`、`@src/a.rs:10-`）。
3. 仅 `@`：只有 `At`。
4. 一个 buffer 里多颗 `@a.rs @b.rs`：各自拆，中间空格是普通正文。

`@src/a.rs:10` 的 `10` 整段 `TOOL_NUMBER`，不要把每位数字拆成独立语义（绘制上相邻同色 span 合并即可）。

## 5. 实现边界

| 路径 | 职责 |
| --- | --- |
| `crates/nanobuild/src/tui/file_mentions.rs` | 导出拆分：给定 `@token`，得到 `At` / `Path` / 可选 `RangeSep`+`Range`。range 语法与现有私有 `parse_range_suffix` 同一函数，禁止复制一份。 |
| `crates/nanobuild/src/tui/app.rs` `layout_input` | 按 grapheme 归属上色；相邻同色合并。`› ` 不是 chip。 |
| `crates/nanobuild/src/tui/input_box.rs` `mention_chip_ranges` | 不动。仍提供 token 字节范围。 |

`layout_input` 里现在的 `in_chip: bool` + `FG`/`INPUT_FOCUS` 换成按片段分类。不要把 `INPUT_FOCUS` 留在芯片 span 上。

单测放在 `file_mentions`（拆分）和 `app.rs` 现有 `input_layout_paints_mention_tokens`（绘制）。crate 名 `nanobuild`。测试：`cargo test -p nanobuild --lib --offline <filter>`。

## 6. 测试

拆分：

- `@src/main.rs` → `("@", At)` + `("src/main.rs", Path)`
- `@src/main.rs:10-50` → At / Path `src/main.rs` / RangeSep `:` / Range `10-50`
- `@src/main.rs:10` → Range `10`
- `@src/main.rs:foo`、`@src/main.rs:0-1`、`@src/main.rs:` → `@` + 其余整段 Path
- `@` → 只有 At

绘制（`layout_input`）：

- `@src/main.rs`：含 `@` 的 span `fg=DIM`、`bg=None`；含 `src/main.rs` 的 span `fg=TOOL_PATH`、`bg=None`。不再出现 `INPUT_FOCUS` 背景。
- 前缀 `› ` 不是 `TOOL_PATH`。
- `@src/main.rs:2-3`：`:` 为 `DIM`，`2-3` 为 `TOOL_NUMBER`，皆无背景。
- 窄宽折行后路径片段仍是 `TOOL_PATH`。

现有 `input_layout_paints_mention_tokens` 里 `FG` + `INPUT_FOCUS` 的断言改成上面两条。芯片删除、Tab 插入 `@rel/path` 的行为测试不改。
