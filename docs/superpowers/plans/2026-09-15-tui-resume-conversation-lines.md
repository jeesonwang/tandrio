# TUI Resume Conversation 六行源文本 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: 使用 superpowers:subagent-driven-development（推荐）或 superpowers:executing-plans 按任务执行。步骤用 checkbox 跟踪。

**Goal:** Resume 展开的 Conversation 预览对齐 Codex：最多 6 行非空源文本，而不是 6 条完整消息；展开块不加视口限高。

**Architecture:** 只改 `transcript_preview_from_tail` 的收集规则（消息新→旧，每条再按 `text.lines()` 从后往前填名额）。`resume_expanded_detail_lines` 继续按行 wrap，不截成 N 格高。TUI 用真实 jsonl 锁「长提示不能铺满、邻条仍在」。

**Tech Stack:** 现有 `chat` / `protocol` / ratatui；不新增 crate。

**Spec:** [2026-09-14-tui-modal-window-design.md](../specs/2026-09-14-tui-modal-window-design.md) §5.3 Conversation / W19；[2026-09-15-tui-resume-fullscreen-design.md](../specs/2026-09-15-tui-resume-fullscreen-design.md) R3。

## Global Constraints

- `TRANSCRIPT_PREVIEW_MAX_LINES = 6`。6 是 trim 后非空的源文本行，不是消息条数，不是终端绘制行数，更不是展开块视口高度。
- 从文件尾部按新→旧走 User / Assistant；跳过 environment-context User、整条 content trim 为空、ToolResult / Reasoning / System / SessionMeta。
- 每条消息按 `text.lines().rev().map(trim).filter(!empty)` 填剩余名额；凑满 6 行即停；最后 `preview.reverse()` 成旧→新。
- 每条 `TranscriptPreviewLine.text` 不含 `\n`。绘制时按 `列表内宽 - 4` 换行，画出的行数可以大于 6。
- **不要**把整条消息当一行塞进去。**不要**给 `resume_expanded_detail_lines` 加 N 格高 clamp。
- `TRANSCRIPT_PREVIEW_SCAN_BYTES` 仍是 `1024 * 1024`。不要改尾扫。
- 不移植 Codex `render_assistant` markdown。User 斜体 `FG`，Assistant `DIM`。
- 不改 `full()` 几何、标题 pin、滚动条按叶子、`←`/`→`、点选、Enter、搜索、删除。
- 工作目录：仓库根 `/Users/wjs/work/ossp/nanobuild`。
- 测试：`cargo test -p chat --offline <filter>` / `cargo test -p nanobuild --lib --offline <filter>`（filter 不要有空格；多个测试名不要写在 `--` 前面）。
- 每个任务单独提交；不要 `git add .`。不要加入 `docs/superpowers/plans/2026-09-15-tui-modal-unselected-fg.md`。

---

## 文件结构

| 路径 | 职责 |
| --- | --- |
| `crates/chat/src/session_preview.rs` | 抽取：6 行源文本；常量改名 |
| `crates/chat/src/lib.rs` | 重导出 `TRANSCRIPT_PREVIEW_MAX_LINES` |
| `crates/nanobuild/src/tui/app.rs` | TUI 回归：长提示展开后邻条仍在 |
| `crates/nanobuild/src/tui/modal_window.rs` | **不改** painter（已按 `TranscriptPreviewLine` wrap） |

执行顺序：**T1 → T2**。T2 的 TUI 测在 T1 落地后应直接绿；不要用绘制侧截断去「修」它。

---

### Task 1: 抽取改为最多 6 行源文本

**Files:**
- Modify: `crates/chat/src/session_preview.rs`（常量、`transcript_preview_from_tail`、tests）
- Modify: `crates/chat/src/lib.rs`（重导出）
- Test: `crates/chat/src/session_preview.rs` `mod tests`

**Interfaces:**
- Consumes: 现有 `transcript_preview_from_tail(path) -> io::Result<Vec<TranscriptPreviewLine>>`、`TRANSCRIPT_PREVIEW_SCAN_BYTES`、`write_preview_jsonl` / `item_line` / `env_user`
- Produces:
```rust
pub const TRANSCRIPT_PREVIEW_MAX_LINES: usize = 6;
// 删除 TRANSCRIPT_PREVIEW_MAX_MESSAGES

fn append_transcript_preview_text(
    lines: &mut Vec<TranscriptPreviewLine>,
    speaker: TranscriptSpeaker,
    text: &str,
);
```
- `TranscriptPreviewLine` 字段不变。`nanobuild` 只通过 `transcript_preview_from_tail` 拿预览，不直接引用该常量。

- [ ] **Step 1: 写失败单测**

在 `transcript_preview_from_tail_returns_last_six_messages` **后面**加两个测试（先不要改生产代码）。现有 `returns_last_six_messages` 先留着：8 条各 1 行的消息在新规则下结果相同，落地后应仍绿。

```rust
    #[test]
    fn transcript_preview_from_tail_keeps_last_six_source_lines_of_one_message() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let mut body = String::new();
        for i in 1..=20 {
            if i == 10 {
                body.push('\n');
            }
            body.push_str(&format!("line-{i:02}\n"));
        }
        write_preview_jsonl(
            &path,
            [
                br#"{"schema_version":2}"#.to_vec(),
                item_line(ConversationItem::system("sys")),
                item_line(ConversationItem::assistant(body, Vec::new())),
            ],
        );
        let preview = transcript_preview_from_tail(&path).expect("preview");
        let texts: Vec<&str> = preview.iter().map(|line| line.text.as_str()).collect();
        assert_eq!(
            texts,
            vec!["line-15", "line-16", "line-17", "line-18", "line-19", "line-20"],
            "{preview:?}"
        );
        assert!(
            preview
                .iter()
                .all(|line| line.speaker == TranscriptSpeaker::Assistant && !line.text.contains('\n')),
            "{preview:?}"
        );
    }

    #[test]
    fn transcript_preview_from_tail_fills_line_budget_across_two_messages() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let older = (1..=10)
            .map(|i| format!("old-{i:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        write_preview_jsonl(
            &path,
            [
                br#"{"schema_version":2}"#.to_vec(),
                item_line(ConversationItem::system("sys")),
                item_line(ConversationItem::assistant(older, Vec::new())),
                item_line(ConversationItem::user("new-a\n\nnew-b")),
            ],
        );
        let preview = transcript_preview_from_tail(&path).expect("preview");
        let texts: Vec<&str> = preview.iter().map(|line| line.text.as_str()).collect();
        assert_eq!(
            texts,
            vec!["old-07", "old-08", "old-09", "old-10", "new-a", "new-b"],
            "{preview:?}"
        );
        assert_eq!(preview[4].speaker, TranscriptSpeaker::User);
        assert_eq!(preview[5].speaker, TranscriptSpeaker::User);
        assert!(
            preview[..4]
                .iter()
                .all(|line| line.speaker == TranscriptSpeaker::Assistant),
            "{preview:?}"
        );
    }
```

- [ ] **Step 2: 跑测确认失败**

Run: `cargo test -p chat --offline transcript_preview_from_tail_keeps_last_six_source_lines_of_one_message -- --nocapture`

Expected: FAIL。今日实现把整条 assistant 当成 1 条 `TranscriptPreviewLine`，`preview.len() == 1` 且 `text` 含 `line-01`。不要在这一步改生产代码。

再跑：`cargo test -p chat --offline transcript_preview_from_tail_fills_line_budget_across_two_messages -- --nocapture`

Expected: FAIL。今日是 2 条完整消息（older 全文 + `new-a\n\nnew-b`），不是 6 行源文本。

- [ ] **Step 3: 最小实现**

1. `crates/chat/src/session_preview.rs` 把

```rust
pub const TRANSCRIPT_PREVIEW_MAX_MESSAGES: usize = 6;
```

改成

```rust
pub const TRANSCRIPT_PREVIEW_MAX_LINES: usize = 6;
```

2. 在 `transcript_preview_from_tail` **上面**加：

```rust
fn append_transcript_preview_text(
    lines: &mut Vec<TranscriptPreviewLine>,
    speaker: TranscriptSpeaker,
    text: &str,
) {
    let remaining = TRANSCRIPT_PREVIEW_MAX_LINES.saturating_sub(lines.len());
    if remaining == 0 {
        return;
    }
    lines.extend(
        text.lines()
            .rev()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .take(remaining)
            .map(|line| TranscriptPreviewLine {
                speaker,
                text: line.to_string(),
            }),
    );
}
```

3. 把 `transcript_preview_from_tail` 里从 `let mut preview = Vec::new();` 到 `preview.reverse();` 整段换成：

```rust
    let mut preview = Vec::new();
    for item in items.iter().rev() {
        match item {
            ConversationItem::User(user) if !item.is_environment_context() => {
                append_transcript_preview_text(
                    &mut preview,
                    TranscriptSpeaker::User,
                    &user.content,
                );
            }
            ConversationItem::Assistant(assistant) => {
                append_transcript_preview_text(
                    &mut preview,
                    TranscriptSpeaker::Assistant,
                    &assistant.content,
                );
            }
            _ => continue,
        }
        if preview.len() == TRANSCRIPT_PREVIEW_MAX_LINES {
            break;
        }
    }
    preview.reverse();
```

尾扫 seek / 1 MiB / 跳过非 UTF-8 / 非 ConversationItem 的循环不要动。

4. `crates/chat/src/lib.rs` 把 `TRANSCRIPT_PREVIEW_MAX_MESSAGES` 换成 `TRANSCRIPT_PREVIEW_MAX_LINES`。仓库里不要留旧常量名（历史 plan md 除外）。

5. 把旧测试改名为 `transcript_preview_from_tail_returns_last_six_source_lines`，断言保持不变（8 条单行消息仍是 `assistant-2` … `user-7`）。

- [ ] **Step 4: 跑测确认通过**

Run: `cargo test -p chat --offline transcript_preview_from_tail -- --nocapture`

Expected: PASS（含旧 8 条消息、空 user、以及 Step 1 两条新测试）。

- [ ] **Step 5: Commit**

```bash
git add crates/chat/src/session_preview.rs crates/chat/src/lib.rs
git commit -m "fix(chat): cap resume transcript preview at six source lines"
```

---

### Task 2: TUI 回归——长提示不能铺满

**Files:**
- Modify: `crates/nanobuild/src/tui/app.rs`（只加测试）
- Test: 同文件 `mod tests`（`resume_arrow_right_expands_codex_details_and_left_collapses` 附近）
- 不要改 `resume_expanded_detail_lines`。它已经对每条 `TranscriptPreviewLine` 做 `wrap_card_lines`。加 clamp 算失败。

**Interfaces:**
- Consumes: T1 的 `transcript_preview_from_tail`（`SessionPickerState::load_transcript` 展开时调用）
- Produces: 无新 API

- [ ] **Step 1: 写 TUI 测试**

在 `resume_expanded_missing_preview_keeps_conversation_header` 后面加。用真实 jsonl，不要往 `transcript_cache` 里塞已经截好的 6 行（那测不到抽取）。

```rust
    #[test]
    fn resume_expand_shows_last_six_source_lines_not_whole_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("long.jsonl");
        let mut body = String::new();
        for i in 1..=20 {
            body.push_str(&format!("prompt-line-{i:02}\n"));
        }
        let mut out = b"{\"schema_version\":2}\n".to_vec();
        out.extend(serde_json::to_vec(&protocol::ConversationItem::system("sys")).unwrap());
        out.push(b'\n');
        out.extend(serde_json::to_vec(&protocol::ConversationItem::user(body)).unwrap());
        out.push(b'\n');
        std::fs::write(&path, out).unwrap();

        let long = picker_entry(path.to_str().unwrap(), "long prompt session", "1h ago");
        let neighbor = picker_entry("/tmp/neighbor.jsonl", "Neighbor session", "2h ago");
        let mut v = TuiView::headless_for_test(80, 28);
        v.set_session_picker(Some(&[long, neighbor]));
        assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
        let _ = v.draw();
        assert!(buffer_has(&v, "Conversation:"), "{}", v.test_backend());
        assert!(buffer_has(&v, "prompt-line-20"), "{}", v.test_backend());
        assert!(buffer_has(&v, "prompt-line-15"), "{}", v.test_backend());
        assert!(
            !buffer_has(&v, "prompt-line-01"),
            "must not dump the whole user prompt\n{}",
            v.test_backend()
        );
        assert!(
            !buffer_has(&v, "prompt-line-14"),
            "seventh oldest source line must be dropped\n{}",
            v.test_backend()
        );
        assert!(
            buffer_has(&v, "Neighbor session"),
            "six source lines must leave the next session visible\n{}",
            v.test_backend()
        );
    }
```

终端用 `80×28`：`full()` 后列表大约 19 行。标题+7 行元数据+Conversation 头 ≈ 9 行。

- 旧 dump（整条 20 行消息 wrap）：窗口里会看到 `prompt-line-01`，看不到 `prompt-line-20`，邻条被底边裁掉。
- 新抽取（最后 6 行短文本）：`prompt-line-15..20` 都在，邻条还在。

`!buffer_has("prompt-line-14")` **不能**拿来区分旧 dump：80×28 上旧实现也画不到第 14 行。它只锁「不要抽成 7 行」。区分旧实现靠 `prompt-line-01` / `prompt-line-20` / `Neighbor session`。

邻条可见只证明这组 **6 行短文本** 没铺满窗口，**不是**「任何展开都必须露出下一条」。fullscreen spec 仍允许详情太长时裁邻条。不要为了这条断言去加 painter clamp。

- [ ] **Step 2: 跑测**

Run: `cargo test -p nanobuild --lib --offline resume_expand_shows_last_six_source_lines_not_whole_prompt -- --nocapture`

Expected: PASS（T1 已改抽取）。若 FAIL 且缓冲里有 `prompt-line-01`，回去查 `load_transcript` 是否仍走旧函数，**不要**在 painter 里 `.take(6)` 或按窗口高度截 Conversation。

再跑：`cargo test -p nanobuild --lib --offline -- resume_`

Expected: 既有 Resume 测仍绿（空预览头、`←`/`→`、点选、pin、滚动条）。

- [ ] **Step 3: Commit**

```bash
git add crates/nanobuild/src/tui/app.rs
git commit -m "test(tui): keep resume neighbors visible when a prompt is long"
```

---

## Spec 覆盖

| 锁 | 任务 |
| --- | --- |
| 6 = 非空源文本行，不是消息 | T1 `keeps_last_six_source_lines_of_one_message` |
| 新消息从后往前填名额，再 reverse | T1 `fills_line_budget_across_two_messages` |
| 8 条单行消息仍留最新 6 行 | T1 改名后的 `returns_last_six_source_lines` |
| 跳过 env / 空 content / 其它类型 | 既有 `returns_last_six_*` + `blank_user_is_empty` |
| 1 MiB 尾扫 | 不改 `TRANSCRIPT_PREVIEW_SCAN_BYTES` |
| 每条预览行无 `\n`，绘制可再 wrap | T1 断言 `!contains('\n')`；painter 不改 |
| 不做展开块 N 格 clamp | T2 禁止改 `resume_expanded_detail_lines` |
| R3 长提示不能铺满、邻条能露 | T2 |
| 常量改名 `TRANSCRIPT_PREVIEW_MAX_LINES` | T1 `lib.rs` |
| `full()` / pin / 滚动条 / 键位 | 不改 |

## 自审

- 无 TBD / 「类似 T1」。
- T2 不引入新函数名；T1 的 `append_transcript_preview_text` 只在 `session_preview.rs` 私有。
- 历史 plan 里的 `TRANSCRIPT_PREVIEW_MAX_MESSAGES` 不要改。
