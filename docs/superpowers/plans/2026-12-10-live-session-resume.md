# 会话现场扫描与恢复 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 让正式加载器可恢复的有效用户会话出现在正确的恢复入口，并让每次打开的选择器反映当前日志。

**Architecture:** `chat` 共享 JSONL 解码和完整校验，为加载器提供转录，为列表提供轻量结果。`--resume` 从新到旧核实候选，`/resume` 在后台分批扫描，通过会话 ID 固定选中项。转录预览仅在用户显式展开后读取。

**Tech Stack:** Rust 1.88.0、Serde JSON、Tokio、现有 JSONL v1–v4 读取器及 TUI overlay 协议。

**Spec:** [第一批 §3](../specs/2026-12-10-session-ux-and-reliability-design.md#3-长提示词会话也能列出和恢复)。本计划可独立实施。

## Global Constraints

- 采用正式加载器单行正文 `16 MiB` 上限，LF 和 CRLF 一致。移除前 64 条与单行 `64 KiB` 恢复资格限制。继续使用正式读取器的版本、坏行、坏尾行、v4 结构与身份校验规则。
- 每次打开 `/resume` 现场扫描当前 JSONL。无持久化索引，`.manifest.json` 不扩展。已有日志缺失来源时沿用原列表及无 ID 恢复资格。
- 标题优先有效显式重命名，再用当前日志首个有效用户回合，最后回退 `Untitled session`。图片独占有效。当前工作区的根会话依据活动时间、文件名倒序排序，TUI 再排除当前会话。
- 无 ID 的 `--resume` 默认排除 headless。`/resume` 默认 `Sessions`，另有 `Headless` 页。加载与空状态使用 `Scanning sessions…`、`No sessions`、`No headless sessions`、`No matching sessions`。
- 新增测试名称、夹具正文和断言消息优先使用英文。按 `rust-dev` 串行运行 Cargo，每个任务只暂存所列文件。

## Review Focus

- 第一条有效提示词之后的 v4 记录有无效工具身份绑定时，扫描也报告不可读。见 Task 1。
- 图片独占用户回合没有可用摘要，仍可恢复。严格资格只用于本地恢复入口，ACP 标题和首条提示预览保留各自语义。见 Task 1。
- 较新的已标记 headless 日志数据段损坏时，裸 `--resume` 仍找到最新交互会话。损坏的交互候选则需给出显式 ID 提示。见 Task 2。
- 同一名字的会话在压缩、回退或等长重写后再次打开选择器，行采用当前正文和标题。从 headless 或旧无来源会话在 TUI fork，副本按交互入口登记。见 Task 2。
- 单条合法记录跨过 1 MiB 尾部窗口时，展开仍能显示有界预览。迟到预览只在当前展开请求匹配时显示。见 Task 3。
- 反复打开时只有一轮正在读目录，其余请求合并为最新一轮。目录枚举失败和部分日志不可读分别展示。见 Task 3。

---

## 文件分工

| 文件 | 职责 |
| --- | --- |
| `crates/chat/src/{persist,identity_batch,session_preview}.rs` | 有界读取、共享结构校验、收集最少的列表数据 |
| `crates/protocol/src/conversation.rs`、`crates/chat/src/{handle,compact,session_id}.rs` | 记录来源、保留重命名与来源、枚举并统一排序 |
| `crates/tandrio/src/session_ui/session_ops.rs`、`crates/shell/src/fork.rs`、`crates/chat/src/{commands,actor,session_transactions}.rs` | 在 fork 日志发布事务内设置新会话来源 |
| `crates/shell/src/host.rs`、`crates/tandrio/src/{lib,cli}.rs` | 设置新建方式，按工作区和来源选择 CLI 恢复目标 |
| `crates/tandrio/src/{session_ui/overlay_build.rs,session_ui/event_loop.rs,session_ui/input.rs,ui/overlay.rs,ui/snapshots.rs,tui/overlays/resume.rs}` | 扫描更新、分页、预览请求与结果保护 |

### Task 1 — 从同一个读取器获得恢复资格

**Files:** `crates/chat/src/{lib,persist,identity_batch,session_preview}.rs`，测试放在 `crates/chat/tests/persist.rs`、`crates/chat/tests/session_catalog.rs` 和 `session_preview.rs` 原有测试模块。

**Interfaces:** `pub enum ResumeEligibility { Resumable(SessionPickerMeta), NoValidUserTurn, Unreadable(ChatError) }` 与 `pub fn inspect_resume_log(path: &Path) -> ResumeEligibility` 定义在 `session_preview.rs`。`persist.rs` 的 `visit_history_records(path: &Path, max_schema_version: u32, sink: &mut impl HistoryRecordSink) -> ChatResult<()>` 共用有界物理行解析、v4 record 解码与读取终态。`HistoryRecordSink` 的 `record(&mut self, record: DecodedHistoryRecord) -> ChatResult<ControlFlow<()>>` 接受已解码记录，`finish(&mut self) -> ChatResult<()>` 在完整读到 EOF 后完成校验。`visit_history_records` 遇到 `Break` 直接返回，Task 1 的两个 sink 均继续到 EOF。读取器的尾部修复数据继续只交给正式加载器。严格资格和恢复行的元数据由 `inspect_resume_log` 提取，Task 2 的两条本地入口显式调用。`session_picker_meta`、`session_picker_title` 和 `first_user_preview` 保留原有轻量读取与展示语义，供 ACP 目录、ACP 标题、其他旧调用方和 `latest_session_path` 继续使用。`first_user_preview` 始终描述首条提示，显式标题由标题入口处理。

- [ ] **写失败测试。** 用同一夹具分别走正式加载与恢复资格，保留已有修复尾行测试。每一项都比较加载器是否接受与共享分类。覆盖先读到用户之后出现的坏 v4 记录，以及有语法效力但工具绑定错位的 v4 记录。使用 JSON padding 构造正文大小精确的物理行。

```rust
// long_first_prompt_and_late_user_turn_are_resumable
assert!(matches!(scan_70_kib, ResumeEligibility::Resumable(_)));
assert!(matches!(scan_user_on_line_66, ResumeEligibility::Resumable(_)));
// resume_eligibility_matches_loader_after_first_user_message
assert_eq!(line_limit, 16 * 1024 * 1024);
assert!(exact_lf_is_resumable && exact_crlf_is_resumable);
assert!(matches!(extra_byte, ResumeEligibility::Unreadable(_)));
assert!(matches!(invalid_v4_binding, ResumeEligibility::Unreadable(_)));
assert!(matches!(system_only, ResumeEligibility::NoValidUserTurn));
assert_eq!(image_only_title, "Untitled session");
```

  为旧版本中间坏行、可容忍坏尾行、v4 坏尾行、超出支持版本和 v4 watermark／批次身份缺损分别固定正式加载结果及扫描分类。图片独占与空白纯文本分别断言有效与空启动行为，避免用摘要有无作为资格判定。用 `legacy_title_and_first_user_preview_keep_display_semantics` 对同一份含短提示、显式标题及后段坏 v4 记录的日志断言严格入口报不可读，既有标题入口仍给标题，`first_user_preview` 仍给首条提示。同时保留现有宽松标题测试的断言。
- [ ] **确认失败。** 串行运行 `cargo test -p chat --test session_catalog resum` 和 `cargo test -p chat --lib session_preview::`。确认现有 70 KiB 与第 66 条物理记录才出现有效回合的夹具暴露旧恢复预览的遗漏。用新接口声明接通差异测试再确认红灯。
- [ ] **迁移读取器。** 从 `read_history_transcript_with_max` 提取共享循环及终态验证。沿用 `MAX_JSONL_LINE_BYTES`、`line_content`、版本检查、旧记录容错和 v4 全文件规则。对 v4 共享身份验证所需的顺序、记录类型、assistant call ID、批次和结果绑定信息，覆盖 `identity_batch::validate_history_identities` 的全部输入及约束。正式加载器保留完整 item，列表只保留小型校验投影、首个有效回合摘要和元数据，尽早释放已解析的长正文、图片与工具 payload。不得在找到首个用户回合时提前成功。
- [ ] **验证。** 串行运行 `cargo test -p chat --test session_catalog`、`cargo test -p chat --test persist`、`cargo test -p chat --test blank_eof_boundary`、`cargo test -p chat --lib session_preview::` 和 `cargo test -p chat --lib identity_batch`，确认旧历史还能正式打开，扫描不变更尾行或日志。
- [ ] **提交。** 只暂存 Task 1 文件，提交 `fix(chat): share session resume and transcript validation`。

### Task 2 — 现场列表、显式标题和 headless 来源

**Files:** `crates/protocol/src/conversation.rs`、`crates/chat/src/{lib,handle,commands,actor,session_preview,session_id,compact,session_transactions}.rs`、`crates/shell/src/{host,fork}.rs`、`crates/tandrio/src/{lib,cli}.rs`、`crates/tandrio/src/session_ui/{overlay_build,session_ops}.rs`、`crates/tandrio/src/ui/snapshots.rs`。迁移 `SessionMetaItem` 及 `SessionPickerEntry` 的构造点。共用 fixture 放在 `crates/tandrio/tests/cli_config.rs` 和 `crates/tandrio/src/session_ui_tests.rs`。

**Interfaces:** `protocol::SessionCreationSource::{Interactive, Headless}` 以 `interactive`、`headless` 序列化，`SessionMetaItem.creation_source: Option<SessionCreationSource>` 缺失时默认 None。`SessionWiring::with_session_creation_source(self, source: SessionCreationSource) -> Self` 用于宿主初始化新日志。TUI fork 将 `Some(Interactive)` 沿 `ForkHandle`、`ChatStateHandle::fork_with_children`、`ChatCommand::ForkSession` 和复制事务选项传入。使用独立可选参数传递来源，沿用现有会话描述和 manifest 格式。`SessionPickerMeta` 和 `SessionPickerEntry` 同名 `creation_source` 字段。保持 `chat::list_session_paths(dir: &Path) -> io::Result<Vec<PathBuf>>` 顺序。新增 `chat::latest_interactive_session_path(dir: &Path) -> ChatResult<Option<PathBuf>>`。该函数使用 `inspect_resume_candidate(path: &Path, exclude_headless: bool) -> Option<ResumeEligibility>`，`None` 表示读到有效的 headless 来源后被过滤，`Some` 携带共享资格结果。`inspect_resume_log` 默认检查完整日志。保留 `latest_session_path` 既有消费者和显式 ID 路由。

- [ ] **写失败测试。** 将 70 KiB、图片独占、空启动、旧无来源、headless 和不可读的交互日志放进现有工作区测试目录。TUI 打开列表并验证同一日志的标题、资格与当前会话排除。重写、压缩、回退和删除后再次打开，检查结果随现场内容变化并检查 manifest 字节。

```rust
// resume_without_id_skips_headless_sessions
assert_eq!(bare_resume_path, latest_interactive_path);
assert_eq!(explicit_resume_path, headless_path);
assert_eq!(headless_entry.creation_source, Some(SessionCreationSource::Headless));
assert_eq!(legacy_entry.creation_source, None);
// long_first_prompt_is_resumable_from_both_entry_points
assert_eq!(bare_resume_for_long_fixture, long_prompt_path);
assert!(picker_has_long_prompt_session);
// unreadable_newest_candidate_is_reported
assert!(cli_error.contains(unreadable_id) && cli_error.contains("--resume <id>"));
assert!(picker_has_older_valid_session && picker_reports_partial_history);
// reopening_resume_picker_reads_current_session_logs
assert_eq!(reopened_title, "Second actual user prompt");
assert_eq!(manual_title_after_compaction, "Manual title");
assert_eq!(manifest_after_scan, manifest_before_scan);
```

  为最近的已标记 headless 日志追加 v4 坏记录，断言裸恢复跳到最近的交互会话。在保留来源的压缩、回退、恢复重载以及活动时间相同的文件上分别核对来源与文件名倒序。对恢复 ID 仍使用原工作区校验。用 `interactive_fork_sets_its_own_creation_source` 从显式恢复的 headless 会话及旧无来源会话分别 fork。验证新日志首次发布时已有交互来源、原日志字节和所属页保持原样、新副本有资格进入 `Sessions` 及无 ID 恢复。另在副本重命名、压缩和回退后验证来源仍是 `Interactive`，v4 绑定保持有效。
- [ ] **确认失败。** 串行运行 `cargo test -p tandrio --test cli_config resume`、`cargo test -p tandrio --lib resume_picker_entries` 与 `cargo test -p chat --lib compact`，再跑 `cargo test -p tandrio --lib interactive_fork_sets_its_own_creation_source`。确认旧裸恢复选错 headless 或忽略错误，且未命名重写后的摘要断言可观测。
- [ ] **记录来源与派发选择。** 在本地 TUI 与 `-p` 的根会话新建分支通过 `SessionWiring` 注入来源，使用 `ChatStateHandle` 的现有初始写入边界，在第一条实际用户记录前写入 `SessionMeta { title: None, manual: false, creation_source: Some(source) }`。恢复路径不补写来源。`compact`、重写与回退要独立保留来源和最后有效的手工重命名，来源记录不能覆盖标题。让 `inspect_resume_candidate` 用同一记录流识别来源，CLI 模式遇到前置、有效的 headless 元数据时返回 `None`。遇到不可读的交互或来源未知候选时报出该候选及 `--resume <id>`；跳过无有效用户回合。TUI 使用同一资格和排序继续列出其他行，并保留不可读计数供提示。对扫描中已删除的文件沿用目录枚举的正常消失语义。
- [ ] **在 fork 事务中记录来源。** 在 `session_ops.rs` 的交互 fork 入口设置来源，沿 Shell 与 Chat 的 fork 接口传到 `session_transactions.rs`。从源转录复制并为新会话重映射 v4 身份后，在暂存日志中生成或改写创建来源元数据，随副本一次发布。保留复制后的显式标题与历史来源关系；源日志完整保留。处理随 fork 复制的回退历史，避免继承的来源在副本回退时覆盖新值。若增加前置记录，保持 v4 绑定和 watermark 与对应记录对齐。新来源在返回已发布路径前可读，打开该路径时只按正常恢复处理。pi 的 `core/session-manager.ts` 用新会话头和 `parentSession` 分别承载新会话身份和父会话关系，可参照这一边界。
- [ ] **验证。** 重跑首次验收的四条命令，再运行 `cargo test -p chat --test session_catalog` 和 `cargo test -p tandrio --lib resume_picker`，另跑 `cargo test -p chat --lib session_transactions`。确认同步列表按来源分组，副本可恢复且沿用已存在的 fork、回退和删除约束。
- [ ] **提交。** 只暂存 Task 2 文件，提交 `fix(resume): resolve live session eligibility and creation source`。

### Task 3 — 分页、后台分批扫描与按需预览

**Files:** `crates/chat/src/{persist,session_id,session_preview}.rs`，以及 `crates/tandrio/src/{session_ui/runtime.rs,session_ui/overlay_build.rs,session_ui/input.rs,session_ui/event_loop.rs,ui/overlay.rs,ui/input_event.rs,ui/snapshots.rs,tui/overlays/resume.rs,tui/app/overlay_commands.rs,tui/app/tests/modals.rs,session_ui_tests.rs}`。

**Interfaces:** `ResumePage::{Sessions, Headless}`，`ResumeScanUpdate { generation: u64, status: ResumeScanStatus }` 与 `ResumeScanStatus::{Batch(Vec<SessionPickerEntry>), Finished { unreadable: usize }, DirectoryError(String)}`，`ResumePreviewRequest { generation: u64, session_id: String, request_id: u64 }`。`open_session_picker(runtime: &mut SessionRuntime, view: &mut dyn SessionView) -> bool` 分配新 generation 并向每个运行时的单一后台扫描 worker 提交最新目录请求。`ResumeState::apply_scan(&mut self, update: ResumeScanUpdate) -> bool` 只接受当前 generation。`ResumeState::apply_preview(&mut self, request: ResumePreviewRequest, result: Result<Vec<chat::TranscriptPreviewLine>, String>) -> bool` 只接受仍展开的相同请求。通过现有 `InputEvent` 请求预览，通过 `OverlayRefresh::Resume` 传回更新，可见 session ID 映射到当前工作区的实际路径。`chat::transcript_preview_from_tail` 继续返回有界的 `Vec<TranscriptPreviewLine>`，底层使用与正式读取器同上限的物理行读取。

- [ ] **写失败测试。** 用 channel 或 barrier 延后两个扫描分批和旧预览，避免靠 sleep。复用 `modals.rs` 的键鼠与鼠标行定位夹具。验证当前行在早到结果插入排序前部时仍按 ID 选中，且没有转录读取。用当前工作区切换与同一会话重新展开验证 generation 和 `request_id` 两层约束。用 `resume_reopen_cancels_old_scan_and_keeps_latest_request` 阻塞第一个候选的读取，连续关闭重开并切换工作区，断言扫描并发峰值为 1、老扫描在取消点结束、中间请求被替换且最新扫描执行。用 `resume_directory_error_is_distinct_from_empty_and_unreadable` 注入顶层枚举失败和单日志损坏，分别检查错误、正常空页和部分不可读提示。

```rust
// resume_batches_keep_selection_by_id_and_preview_is_explicit
assert_eq!(selected_after_batch, previously_selected_id);
assert_eq!(preview_reads_after_arrow_down, 0);
assert_eq!(preview_reads_after_right, 1);
// resume_tabs_reset_search_and_ignore_stale_previews
assert_eq!(current_page, ResumePage::Headless);
assert_eq!(query_after_switch, "");
assert!(!switched_page_accepts_old_preview && !reexpanded_row_accepts_old_request);
assert!(!switched_workspace_accepts_old_scan);
// resume_picker_distinguishes_loading_empty_and_no_matches
assert_eq!(status_labels, ["Scanning sessions…", "No sessions", "No headless sessions", "No matching sessions"]);
```

  用 `transcript_preview_includes_record_crossing_tail_window` 从只含一条大于 1 MiB 的合法用户记录打开并展开转录。再覆盖记录恰好从窗口边界开始、合法 16 MiB LF／CRLF、超限行、扫描后文件被改坏或删除、v4 普通用户与助手记录。核对能显示的正文被现有显示规则截断，遇读错得到预览错误，仅含超限行时有界跳过并结束。

  覆盖 Tab 和点击页签、搜索只过滤当前页、← 收起、→ 展开、Enter 恢复、确认删除后重扫、Esc 关闭，并断言打开列表时不会清空 composer 草稿。
- [ ] **确认失败。** 串行运行 `cargo test -p tandrio --lib resume_`、`cargo test -p tandrio --lib resume_picker` 和 `cargo test -p chat --lib transcript_preview`。分别观察旧全量扫描、目录错误通道和跨尾部窗口长记录的失败。
- [ ] **接入可取消的后台扫描。** 打开时分配新 generation，先显示 `Scanning sessions…`。每个 `SessionRuntime` 只运行一个目录扫描。worker 读完或观察到取消后取最新请求，中间的等待请求由新请求替换。关闭、切换工作区、删除后重扫或退出时取消旧扫描并立即使其 generation 失效。目录枚举在目录项之间检查取消。给目录枚举器和 Task 1 的共享记录读取器传入取消检查，资格扫描在文件之间及有界读取循环中检查取消，将取消与不可读分开返回。已开始的阻塞 I/O 自然返回后观察取消，替换请求在 worker 内等待，事件循环继续运行。取消不改变日志，也不计入不可读数。

  逐批发送已确认行，保持排序与按 ID 选择。所有结果均校验 generation 及当前工作区。目录枚举完成后开始扫描日志；顶层枚举失败用 `DirectoryError` 显示原因并结束加载。单日志读错累加 `unreadable` 并继续。成功完成后按原文案显示空页、无匹配或部分历史不可读。目录消失沿用现有 `list_session_paths` 的处理。保留现有删除恢复在枚举之前的顺序及显式恢复的路径校验。目录枚举失败显示 `Could not read sessions` 和此次失败的原因。
- [ ] **接入有界转录预览。** 仅在 → 或显式展开时读取。保留现有 1 MiB 尾部窗口作为选取起点。在起点前按固定块向前查找换行，向前搜索最多一个正式物理行的上限和 LF／CRLF 分隔字节。找到行首就完整解码这条跨界记录，再读窗口内的其余记录。已在行首时直接读取；找不到边界时视作超限片段并按块略过。复用正式读取器的有界行读取和 LF／CRLF 判定，按已支持的格式提取消息，每次只保留需要展示的截断文本和有限行数。遇超限或解析失败沿用预览的跳过策略，I/O 错误返回预览错误。读取离开事件循环，←、切页、切工作区及关闭立即使旧预览失效；结果须同时匹配 generation、会话 ID 和仍展开的 request ID。
- [ ] **验证。** 串行运行 `cargo test -p chat --lib transcript_preview`、`cargo test -p tandrio --lib resume_picker`、`cargo test -p tandrio --lib resume_`、`cargo test -p tandrio --test cli_config resume`、`cargo check -p chat -p shell -p tandrio --message-format short` 和 `cargo fmt --all --check`。确认所有新测试实际运行。
- [ ] **提交。** 只暂存 Task 3 文件，提交 `feat(tui): scan and preview resume sessions on demand`。
