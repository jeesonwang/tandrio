# 精确文件引用 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 从补全选中文件到模型收到附件，始终使用同一个精确路径和已验证的行范围。

**Architecture:** `protocol` 提供不访问文件系统的引用语法，`shell` 保留读取权限、附件大小及读取凭据的决定权。TUI 将补全结果编码到用户文本并恢复现有文件 chip，CLI、队列和 steer 在实际派发时解析同一文本。

**Tech Stack:** Rust 1.88.0、Cargo、现有 `ImageSpan`、`ReadPathGuard`、文件读取快照、mock provider。

**Spec:** [第一批 §1](../specs/2026-12-10-session-ux-and-reliability-design.md#1-选中的文件准确进入模型请求)。本计划可独立实施。

## Global Constraints

- 补全始终生成 `@"docs/design notes.md"`。`@"docs/design notes.md":3-8` 和 `@"docs/design notes.md":L3-L8` 都引用第 3 至第 8 行，两个 `L` 独立可选。兼容裸引用的 `:3`。引号内支持 `\"` 和 `\\`，`@"notes:3"` 指字面文件名。
- 缺失、歧义、无法解析的引用按原文发送。二进制、超限、无权读取和无效范围省略相应附件及凭据。显式范围满足 `1 ≤ 起点 ≤ 终点 ≤ 文件行数`，整份空文件有效。正文和其他有效附件照常发送。
- 只扫描本地 TUI、`-p`、队列及 steer 的用户提示词或 skill 参数。跳过图片跨度、展开的模板正文、工具输出和后台唤醒。沿用 ACP 结构化内容、收据及非本地工作区读取边界。
- 新增测试名称、夹具正文和断言消息优先使用英文。保留文件名边界所需的特殊字符。按 `rust-dev` 串行运行现有 Cargo 目标，每个任务只暂存所列文件。

## Review Focus

- `@"notes:3"` 与 `@notes:3` 同时可解析时，前者指向 `notes:3`，后者读取 `notes` 第三行。见 Task 1。
- 手写 `@docs/design notes.md` 同时匹配两个文件时，整段留在正文，显式的 `@"docs/design" notes.md` 仍附上短路径。见 Task 1。
- 即时、排队、已持久化和 steer 的 skill 都只扫描完整用户实参。图片跨度切断扫描，跨度两侧不能组成一个引用。见 Task 1。
- 原生读取分块处理，256 KiB 约束附件正文。大于该上限的源文件仍可附带有效的小行范围，附件与凭据取自同一次读取。见 Task 1。
- Git 和目录遍历的候选路径、模型附件标签与读取凭据都要区分 Unix 的 `a\b.rs` 与 `a/b.rs`。候选跳过无法无损表示或含控制字符的路径。见 Task 2。
- 用户排队后文件被删除，派发时保留缺失引用原文以及其他有效附件。见 Task 2。

---

## 文件分工

| 文件 | 职责 |
| --- | --- |
| `crates/protocol/src/file_mention.rs`、`lib.rs` | 扫描、范围语法、转义编码及 UTF-8 字节位置 |
| `crates/shell/src/session/{actor,commands,turn,steer}.rs` | 在提交、排队、预先持久化和 steer 之间传递精确的扫描输入 |
| `crates/shell/src/session/mentions.rs`、`crates/tools/src/file_read_state.rs` | 安全读取、附件路径标签和可增量计算的读取凭据 |
| `crates/tandrio/src/tui/{file_mentions,input_box}.rs` | 原样枚举路径、生成引用、恢复 chip，复用现有编辑和图片跨度 |

### Task 1 — 共享解析与实际请求的附件

**Files:** 新建 `crates/protocol/src/file_mention.rs`，在 `crates/protocol/src/lib.rs` 导出模块。修改 `crates/shell/src/session/{actor,commands,mentions,turn,steer}.rs`、`crates/tools/src/{lib,file_read_state}.rs`。测试放在新模块、`mentions.rs` 和 `file_read_state.rs` 的单测，以及 `crates/shell/tests/image_prompt.rs` 的采样器夹具。变更内部提交字段时同步更新其现有构造点。

**Interfaces:** `pub fn scan_mentions(text: &str) -> impl Iterator<Item = FileMention<'_>>`，`FileMention<'a> { span: Range<usize>, path: Cow<'a, str>, quoted: bool, lines: MentionLines }`，`MentionLines::{Whole, Inclusive { start: u32, end: u32 }, Invalid}`。`pub fn parse_line_suffix(suffix: &str) -> Option<MentionLines>` 接受冒号后的文本，区分非范围与非法数字范围。`pub fn encode_quoted_mention(path: &str, suffix: &str) -> String` 接收含冒号的原始后缀或空串。在 `mentions.rs` 定义 `MentionInput { text: String, spans: Vec<Range<usize>> }`，其中 `text` 是原始提示词或完整 skill 参数，`spans` 是相对于该文本验证过的图片字节范围。普通提示词可借用或移交已有文本。`attach_for_turn(ctx: &TurnCtx, cancel: &CancellationToken, input: &MentionInput) -> AttachResult` 对跨度之间的连续片段独立扫描，裸路径的歧义探测也止于当前片段。后台唤醒和 ACP 结构化入站不提供 `MentionInput`。

- [ ] **写失败测试。** 在 `file_mention.rs` 固定裸、引号、行号与 UTF-8 位置。在 `mentions.rs` 用临时目录和现有 `attach_mentions` 验证附件及 `AttachResult.reads`。在 `image_prompt.rs` 复用提交及请求捕获，验证实际 provider 请求只附上正确内容。以下断言中的文本与统计来自这些夹具。

```rust
// quoted_mention_attaches_only_the_selected_range
assert_eq!(&input[mention.span.clone()], r#"@"docs/design notes.md":3-8"#);
assert_eq!(mention.lines, MentionLines::Inclusive { start: 3, end: 8 });
assert_eq!(covered_range, Some(3..=8));
assert_eq!(attachment_body, "picked-3\npicked-4\npicked-5\npicked-6\npicked-7\npicked-8");
assert!(!provider_text.contains("WRONG_PREFIX_FILE"));
// quoted_numeric_filename_and_legacy_single_line / ambiguous_bare_mention_is_prose
assert_eq!(quoted_path, "notes:3");
assert_eq!(legacy_range, Some(3..=3));
assert!(ambiguous.blocks.is_empty() && ambiguous.reads.is_empty());
assert_eq!(explicit.blocks.len(), 1);
// out_of_bounds_mention_does_not_record_coverage / skill_mentions_only_use_supplied_arguments
assert!(invalid.blocks.is_empty() && invalid.reads.is_empty());
assert_eq!(whole_empty.blocks.len(), 1);
assert!(provider_text.contains("ARG_ATTACHMENT") && !provider_text.contains("TEMPLATE_ATTACHMENT"));
```

  对相同选择参数化 `:3-8`、`:L3-L8`、`:3-L8`、`:L3-8`。对非法范围参数化 `:0`、`:9-10`、`:3-9`、`:8-3`、`:4294967296` 和空文件 `:1`。为单独的 `@`、邮箱、`\@`、未闭合引号和缺失的带引号及裸路径断言原文保留，无额外读取。检查路径越界、符号链接越界、被策略禁止、二进制及超限旁边的有效附件仍可发送。

  用 `mention_skill_arguments_survive_persisted_queue_and_steer` 参数化即时、已排队、编辑队列、预先持久化和 steer，验证超出 `args_preview` 截断位置的真实引用进入同一轮的模型请求，展开模板含有的引用不产生读取。把图片放在 `@` 与文件名之间，以及一个带引号的路径内部，准备会因拼接而误命中的文件。断言候选从未读取，图片及已持久化消息结构保持原样。

  用 `mention_native_range_keeps_bounded_buffer_and_full_file_evidence` 检查大于 256 KiB 的文件能附上有效的小范围，整份或超大范围只省略该附件，且一次读取同时生成完整摘要、总行数和所选范围。用可控分块读取器覆盖超长单行、UTF-8、BOM 和跨块 CRLF、无结尾换行、取消及读中失败。断言工作缓冲有界，无效范围、失败或取消均无 `Read` 凭据。
- [ ] **确认失败。** 串行运行 `cargo test -p protocol --lib file_mention::`、`cargo test -p shell --lib session::mentions::`、`cargo test -p shell --test image_prompt mention`。现有接口缺失先用声明接通。确认用例在前缀误读、范围或来源断言上失败。
- [ ] **传递扫描输入。** 用共享扫描替换 `mentions.rs` 的 `split_whitespace` 和重复范围解析。仅对旧式裸引用检查同一连续片段、同一行里的后续字面文本，先做工作区和读取策略检查，再探测。遇到歧义跳过整个引用。

  在准备本地提交时从已验证的原始文本确定参数起点，把落在参数内的图片范围换算到参数坐标。保留完整参数和图片位置，经 `TurnRequest::Skill` 或其内部派发数据传到 `PreparedTurnInput`，包括已有 `persisted_prompt_index` 的分支。队列编辑用改后的原文和跨度重新生成扫描输入。Actor 构造 skill 的 `SteerPayload` 时把同一数据送入 lease，`inject_pending_steers_with_empty_pause` 直接消费。普通 steer 用 `item.text` 和它的图片范围。消息正文仍按原路径写入。附件扫描不从 `args_preview`、`expanded_text`、剥掉占位符后拼接的文本或持久化历史反推参数。保留 ACP 的结构化入站及 `PromptAccepted` 边界。
- [ ] **接入有界原生读取。** 在受保护的原生路径上沿用工作区与读取策略校验，参考 `crates/tools/src/backends/native_fs.rs` 的打开后有界读法。使用阻塞工作线程做分块 I/O，先打开一次常规文件，按打开时的长度限定本次读取总字节，使用固定 64 KiB 工作块并逐块检查取消。检测到提前 EOF 或读中增长时省略对应附件及凭据。完整附件或选定行范围的正文最多缓冲 256 KiB，超限立即省略该附件。长行也按块处理。选定正文未超上限时，允许读取大于 256 KiB 的源文件。已有后端的读取上限照常应用。

  从同一文件句柄增量校验 UTF-8、执行现有 NUL 检查、统计全文件行数并生成 `file_read_digest`。在 `file_read_state.rs` 共享摘要规则，跨块保留必要的 BOM、CRLF 和 UTF-8 边界状态。范围合法且读到 EOF 后才发布附件和完整文件凭据，避免凭据只覆盖选段却声称知道全文件摘要。读失败、取消或越界时丢弃对应结果，其余有效引用照常处理。逻辑后端沿用受保护的快照接口。
- [ ] **验证。** 重跑三条测试，逐个确认新增用例运行且通过。另跑 `cargo test -p tools --lib file_read_state` 与 `cargo test -p shell --test prompt_acceptance`，逐块对照原摘要并确认结构化输入及收据边界。
- [ ] **提交。** 只暂存 Task 1 文件，提交 `fix(shell): resolve exact file mentions at dispatch`。

### Task 2 — 文件候选、编辑器回填与发送入口

**Files:** `crates/shell/src/session/mentions.rs`、`crates/tandrio/src/tui/{file_mentions,input_box}.rs`、`crates/tandrio/src/tui/app/tests/composer.rs`、`crates/shell/tests/image_prompt.rs`、`crates/tandrio/tests/small_model_and_auto_cli.rs`。

**Interfaces:** 沿用 `list_mention_files(cwd: &Path) -> (Vec<String>, bool)`、`InputBox::complete_mention(&mut self, path: &str)`、`InputBox::restore_draft(&mut self, text: &str, spans: &[ImageSpan], image_counter: usize)`、`Submission` 和现有队列派发接口。消费 Task 1 的编码与扫描。预设文本经过 `set_text`、历史回填或队列编辑时按引用字节跨度恢复 chip。

- [ ] **写失败测试。** 改用引号产物更新已有补全、单行范围和原子编辑断言。Git 和非 Git 用同一组 Unix 路径夹具，Windows 以原生组件连接为 `/`。用 `image_prompt.rs` 覆盖队列编辑、删除后派发和 steer，用现有 `MockLlmServer` 跑打包 CLI `-p`。

```rust
// completed_mention_survives_history_yank_and_queue_edit
assert_eq!(submitted_text, r#"@"docs/design notes.md":L3-L8 "#);
assert_eq!(file_ref_ranges, vec![(0, submitted_text.len() - 1)]);
assert_eq!(restored_image_spans, original_image_spans);
// git_and_walk_preserve_distinct_unix_paths
assert!(candidates.iter().any(|path| path == r"a\b.rs"));
assert!(candidates.iter().any(|path| path == "a/b.rs"));
assert!(!candidates.iter().any(|path| path.contains('\u{fffd}') || path.contains('\n')));
// unix_mention_labels_match_their_own_body_and_read_evidence
assert_eq!(provider_attachments, [(r"a\b.rs", "backslash file"), ("a/b.rs", "nested file")]);
assert_ne!(backslash_read_key, nested_read_key);
// deleted_queued_mention_is_sent_as_prose / headless_quoted_mention_exits_successfully
assert!(provider_text.contains(r#"@"docs/deleted.md""#));
assert!(provider_text.contains("STILL_PRESENT_ATTACHMENT"));
assert!(headless_provider_text.contains("picked-3"));
assert!(!headless_provider_text.contains("WRONG_PREFIX_FILE"));
assert_eq!(headless_output.status.code(), Some(0));
```

  复制同一引用到历史、Ctrl+U/K/W → Ctrl+Y、撤销、队列编辑和 steer 夹具。对实际模型请求断言附件路径和所选行。在同一次发送中引用两个 Unix 测试文件，逐个对应到原文、附件标签和当前工作区的 `FileReadKey`。为引号、反斜杠、空格、Unicode、图片 chip 紧邻文件 chip、文件名含冒号分别断言完整跨度与解码路径。
- [ ] **确认失败。** 串行运行 `cargo test -p tandrio --lib file_mentions::`、`cargo test -p tandrio --lib mention`、`cargo test -p shell --test image_prompt mention`、`cargo test -p tandrio --test small_model_and_auto_cli headless_quoted_mention`。确认候选身份或补全原文断言失败。Task 1 已通过的派发测试作为基线。
- [ ] **接入候选与编辑器。** `list_git_mention_files` 按 NUL 拆分字节后逐项严格解码，`relative_posix` 按 `Path::components` 连接平台真实目录分隔符。两个来源过滤不可无损表示、含控制字符和越界候选。`complete_mention` 编码精确候选，复用原有范围输入，不以排名标签替代路径。回填、回插、撤销、范围追加和输入光标迁移共用解析的字节跨度，保持真实 `ImageSpan` 与传输结构。把已有旧裸引用按共享语法重建。

  在 `mentions.rs` 的原生和逻辑附件标签入口共享一条路径显示规则。基于实际解析路径及工作区根生成相对标签，Unix 保留组件里的字面 `\`，Windows 按本机路径组件以 `/` 拼接。保留原有读路径和凭据键，适配仅限附件标签，避免改变全局 `path_to_unix` 的其他调用方。
- [ ] **验证。** 重跑上述四条测试。另跑 `cargo test -p tandrio --lib input_box::`、`cargo test -p shell --test image_prompt`、`cargo fmt --all --check`。确认 `Ctrl+R`、`Ctrl+Y`、`Ctrl+Z`、`Ctrl+Delete` 相关既有测试通过。
- [ ] **提交。** 只暂存 Task 2 文件，提交 `fix(tui): preserve exact file reference chips`。
