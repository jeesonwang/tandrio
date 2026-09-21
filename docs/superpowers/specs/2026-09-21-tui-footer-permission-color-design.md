# Footer 权限词着色

日期：2026-09-21  
状态：已选定  
范围：屏幕底栏 **当前权限档那一个词** 的前景色。布局、文案、拼接、窄宽截断、Shift+Tab 循环都不动。  
参考：今日 `TuiView::draw_at` 把 `render_footer` 的整行字符串画成右对齐 `Paragraph`，整行 `DIM`。`permission_label` / `render_footer` 在 `crates/nanobuild/src/tui/render.rs`。  
姊妹 spec：`2026-08-23-session-tui-design.md` §3（footer 文案：`default` / `accept-edits` / `always-approve`，以及 queued / steer 拼接）。本文只覆盖 **权限词怎么上色**；文案和拼接仍以姊妹文为准。  
修订：权限 toast 文案与整行着色见 `2026-09-21-tui-toast-kind-and-streaming-cursor-design.md`。本文仍只管 footer 那个词。

不抄：给整行 footer 换色、给 `default` 上色、给 toast / `/status` / Help / 斜杠列表里的同名命令上色、新色值、动画。

## 1. 目标

Shift+Tab 切到 `accept-edits` 或 `always-approve` 时，底栏那个词立刻能从灰色里跳出来：自动改文件是金黄，跳过全部权限是红。`default` 继续和模型名、分隔点一样灰。

成功标准：

- 仍是一行右对齐 footer。
- 只给当前权限词上色；模型名、` · `、queued / steer、左边快捷键 hint 仍是 `DIM`。
- `always-approve` → `FAILED` `#F85149`。
- `accept-edits` → `WRITING` `#E3B341`。
- `default` 整行 `DIM`。
- 窄宽度截断后，只要还能看见这段权限词（含省略号），颜色跟着走。

## 2. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 上色对象 | 当前权限词一个 span | 模型名和 hint 保持底栏灰 |
| `always-approve` | `FAILED` `#F85149` | 跳过全部权限，用现成失败红 |
| `accept-edits` | `WRITING` `#E3B341` | 自动放行文件写入，和状态栏「正在写」同一金黄 |
| `default` | `DIM` | 每次询问，不额外提醒 |
| 字符串 | `render_footer` 与 `draw_at` 里现有拼接 / 截断不动 | 只改定稿之后怎么画 |
| 查找 | 从右 `rfind` 完整 mode；截断则给最后一段上色 | mode 在 steer / queued 前面，不能当最后一个 token |
| 冲突 | bypass 优先，与 `permission_label` 相同 | 两旗同时开时 footer 本来就是 `always-approve` |
| Paragraph | 右对齐；颜色只写在 span 上 | 避免整行 `DIM` 冲掉金 / 红 |

## 3. 颜色

| 当前 `permission_label` | 权限词前景 | 其余 footer |
| --- | --- | --- |
| `always-approve` | `FAILED` `#F85149` | `DIM` |
| `accept-edits` | `WRITING` `#E3B341` | `DIM` |
| `default` | `DIM` | `DIM` |

权限词不加 `BOLD`。不加背景。

## 4. 绘制

`render_footer` 继续返回 `String`。`draw_at` 里 hint 前缀、窄宽 compact、强制把 `accept-edits` / `always-approve` 留在行里的逻辑全部保持。字符串定稿之后：

```rust
fn paint_footer(footer: &str, bypass: bool, accept_edits: bool) -> Line<'static>
```

放在 `crates/nanobuild/src/tui/app.rs`，与 `paint_header` 同级。`draw_at` 用 `Paragraph::new(paint_footer(...)).alignment(Alignment::Right)`，**不再**给 Paragraph 套一层整行 `DIM`。

### 4.1 切 span

`mode = permission_label(bypass, accept_edits)`。

- `mode == "default"`，或找不到上色区间：整行一个 `DIM` span（与今日观感相同）。
- 否则：`[before DIM] [mode 上色] [after DIM]`；空的 before/after 不要空 span。

### 4.2 上色区间

mode 词是 ASCII。区间用字节下标，对应 `rfind` 的结果。

1. `footer.rfind(mode)` 命中：`i .. i + mode.len()`。从右找，避免模型名碰巧撞上（极少），也避开 hint 里若出现同名。
2. 未命中：只处理 `truncate_ellipsis` 的产物。取最后一个 ` · ` 之后的片段（没有 ` · ` 则整行就是该片段）。该片段必须以 `…`（U+2026）结尾；去掉省略号后非空且是 `mode` 的前缀，则该片段（含省略号）整段上色。没有省略号的前缀（例如最后一段是 `always`）不上色。
3. 仍没有区间：整行 `DIM`。

例：

- `instruct_model · always-approve` → 只给 `always-approve` 涂 `FAILED`。
- `grok-4 · accept-edits · steer · queued 2` → 只给 `accept-edits` 涂 `WRITING`。
- `Enter submit · Esc · Tab · always-approve` → 只给最后的 `always-approve` 上色。
- `always-appr…` 且 bypass → 整段 `FAILED`。
- `hint · always` 且 bypass → 没有省略号，整行 `DIM`。

## 5. 测试

现有文案测试不改断言：`footer_queued_and_modes`、`footer_includes_steer_mode`、`ux_fix_footer_preserves_approval_mode`。

`paint_footer` 用现成的 `assert_fg_only` / `span_containing`（`app.rs` 测试模块）：

1. **`paint_footer_always_approve_uses_failed`**：`instruct_model · always-approve`，`bypass=true`。`always-approve` 的 `fg == rgb(FAILED)`；`instruct_model` 与 ` · ` 为 `DIM`。同一输入再跑一遍 `bypass=true, accept_edits=true`，仍是 `FAILED`（bypass 优先）。
2. **`paint_footer_accept_edits_uses_writing`**：`instruct_model · accept-edits`，`accept_edits=true`。`accept-edits` 的 `fg == rgb(WRITING)`；`instruct_model` 与 ` · ` 为 `DIM`。
3. **`paint_footer_default_stays_dim`**：`model · default` 整行一个 `DIM` span，内容仍是原字符串。
4. **`paint_footer_queued_and_steer_stay_dim`**：`model · accept-edits · steer · queued 2` 只有 `accept-edits` 上色。
5. **`paint_footer_hint_prefix_keeps_mode_color`**：`Enter submit · Esc · Tab · always-approve` 只有 `always-approve` 为 `FAILED`。
6. **`paint_footer_truncated_mode_keeps_accent`**：`always-appr…`（U+2026）、`bypass=true`。可见片段整段 `FAILED`。
7. **`paint_footer_prefix_without_ellipsis_stays_dim`**：`hint · always`、`bypass=true`。`rfind` 未命中且没有 U+2026，整行一个 `DIM` span。

绘制接线，headless `TuiView`：

8. **`footer_paints_permission_mode_colors`**：`set_permission_mode` 后 `draw`。在含该词的那一行用现成的 `fg_of_text` 读单元格：`always-approve` → `FAILED`，`accept-edits` → `WRITING`，`instruct_model · default` 里 `default` 与模型名都是 `DIM`。

测的是上色，不测 Shift+Tab 循环本身。

## 6. 非目标

- 不改 `permission_label` 文案、Shift+Tab 顺序、slash toggle、toast 文案。
- 不改 `/status`、Help、斜杠浮层里的 `/always-approve` / `/accept-edits`。
- 不改 `allocate_screen`、composer、状态行亮带、队列列表。
- 不新增 theme 色值，不读 `NO_COLOR`。
