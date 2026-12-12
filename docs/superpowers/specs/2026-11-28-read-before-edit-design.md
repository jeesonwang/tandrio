# 文件编辑前置读取与过期拦截（Read-Before-Edit & Staleness Guard）设计

日期：2026-11-28  
状态：待评审  
范围：`crates/tools`、`crates/agent`、`crates/shell`  
参考：`qwen-code (HEAD 4e151380)`（`packages/harness/core/src/utils/fileStateCache.ts`、`src/tools/edit.ts`、`src/tools/write-file.ts`、`src/attachments/transcript-state.ts`）

## 1. 背景与动机（Intent & Why）

当前 `tandrio` 对文件编辑没有运行时的“先读后改”硬性约束，也缺少基于读取基线的外部变更过期校验：

1. **`edit_file` 允许盲改**（`crates/tools/src/implementations/edit_file.rs`）：只要 `old_string` 在磁盘文件中恰好匹配一次即可落盘，不要求本会话曾调用 `read_file`。当模型凭记忆、`grep` 局部片段或压缩摘要发起替换时，容易在错误的上下文位置改坏代码。
2. **`write_file` 仅靠描述提示**（`crates/tools/src/implementations/write_file.rs`）：目前只在工具描述中写有 `Writing to an existing path replaces the file — read it first with the read_file tool.`，运行时对已存在文件直接覆写。模型未读或仅读取了部分行即可覆写整份文件，极易静默抹掉未看到的代码。
3. **缺少外部修改（staleness）检测**：模型读完文件后，如果用户在 IDE 中保存了修改、外部格式化器改写了文件，或模型自身通过 `bash` 工具（如 `sed -i`、`cargo fmt`）修改了磁盘文件，后续 `edit_file` / `write_file` 仍可能基于过期假设直接写入或覆盖他人改动。
4. **未读拦截时机过晚会打扰用户**：在默认需要用户授权的权限模式下，如果前置条件（未读 / 已过期 / 未全量读）在执行阶段才报错，系统会先弹出权限确认卡，用户点同意后才失败，体验割裂。

对照参考 `qwen-code`（`packages/harness/core`）的会话级 `FileStateCache` 与“权限确认前预检 + 持锁执行复检”双阶段拦截设计，但 `tandrio` 在前置读策略上做出了**比 `qwen-code` 更严格的自有选择**：在 `qwen-code` 中，`edit` 工具对未读文件本身不拦截，仅在读过且文件此后被修改（过期）时拦截，`readPermission.autoAllowed`（`edit.ts:840`）豁免的是**过期拦截**而非未读拦截；`write` 工具仅在未读、部分视图（`isPartialView`）或过期时拦截，显式局部读过且文件未变可直接覆写（并不要求读全），同时对非 `.ipynb` 文件保留了 `permission.autoAllowed`（`write-file.ts:285`）的未读豁免。`tandrio` 则统一采用更严格的守卫：`edit_file` 强制要求本会话先有任意合法读且内容未过期（不因自动放行权限豁免过期校验），`write_file` 覆写已有文件剔除未读豁免且进一步要求全文已读（`full_read == true`）。

---

## 2. 目标、非目标与反目标

### 目标（Goals）

1. 在 `crates/tools` 引入会话级 `FileReadState`（上限 `4096` 条，仅保留元数据与归一化内容 `SHA-256`，不长期驻留原始文件正文），统一追踪本会话的已读 / 已写文件基线。
2. 建立**双阶段硬拦截**：
   - 在 `preflight_one` 中、**弹出权限确认询问之前**完成前置校验；未通过时直接返回 `InvocationOutcome::Failed` 工具错误，不弹权限卡；
   - 在 `edit_file` / `write_file` 持有 `FileOpLock` 执行时二次复检，消除等待用户授权期间或并发调用导致的 TOCTOU 窗口。
3. 按工具破坏力分级校验读取完整度：
   - **新建文件**（磁盘路径不存在）：`write_file` 直接放行（`edit_file` 因禁止空 `old_string` 仍走既有读盘失败路径）。
   - **`edit_file`（局部精确替换）**：要求本会话曾通过合法读入口读取过该文件（允许带 `offset`/`limit` 的局部读、触发默认 1000 行分页的读，或超过 `MAX_DISPLAY_BYTES` 截断的读），且磁盘内容自读取/写入后未发生实质变化。
   - **`write_file`（覆写已有文件）**：严格要求 `full_read == true`（文件的 `1..=total_lines` 全部行均已无截断地送达模型上下文；支持基于同一内容版本通过多次分段 `read_file` 的行区间并集凑满全文；`0` 行空文件视为 `full_read == true`）。
4. 实现 **`mtime + len` 快路径 + 归一化内容 `SHA-256` 慢路径** 的双重过期校验：剥离首部 UTF-8 BOM `\u{FEFF}` 并统一 `\r\n -> \n` 后计算摘要；容忍仅变更修改时间的等价保存（如 `touch`），精准拦截真实内容变更（含外部编辑与会话内 `bash` 改写）。
5. 写入成功后原地刷新基线：`write_file` 写入后记录 `full_read = true`；`edit_file` 写入后更新 `content_hash`、`mtime`、`len` 并**继承修改前的 `full_read` 标志**，保证连续多轮编辑同一文件无需反复重读。
6. 纳入用户 `@file` 提及（`mentions.rs`）：当轮成功内联进上下文的 `@path` 记为全文已读，`@path:start-end` 记为对应行区间局部已读。
7. 覆盖完整会话生命周期：同批次流式提前派发的顺序依赖、`spawn_agent` 父子继承（`fork_turns = "all"` vs `"none"`）、`/compact` 裁剪、`/rewind` 重建与 `/resume`（含冷重载）对账恢复。

### 非目标（Non-Goals）

1. 不新增磁盘 sidecar 持久化文件，也不修改 `.jsonl` schema 版本（`JSONL_SCHEMA_VERSION` 保持不变）。
2. 不解析 `bash` 命令文本把 `cat` / `head` / `sed -n` 等 shell 命令算作已读，也不通过正则猜测 `bash` 是否改写了文件（`bash` 改写文件由下一次编辑时的 `SHA-256` staleness 校验天然拦截）。
3. 不在本次设计中引入重复 `read_file` 返回“文件未变更”空响应的去重逻辑（避免与 `truncate_head_tail` 历史截断交互导致模型上下文丢失代码）。
4. 不为图片等非文本 `read_file` 结果登记文本编辑基线。

### 反目标（Anti-Goals）

1. **禁止**按自动放行权限豁免前置读或过期校验（即不照搬 `qwen-code` 在 `write-file.ts:285` 的 `permission.autoAllowed` 未读豁免，也不照搬 `edit.ts:840` 的 `readPermission.autoAllowed` 过期豁免）：无论文件是否在工作区内、也无论当前是否开启 `/accept-edits` 或 `/always-approve`，未读修改或基于过期基线修改已有文件一律拦截。
2. **禁止**将“局部读 + 一次 `edit_file` 成功”提权为 `full_read = true`：防止模型局部读取 10 行并替换 1 行后，下一轮调用 `write_file` 抹掉未曾读过的其余内容。
3. **禁止**在策略 `Deny` 或可写边界检查之前运行未读/过期检查：命中 `RuleAction::Deny`（如 `**/.env`）或超出可写根目录的路径，必须优先返回 `"permission denied"`（`InvocationOutcome::Denied`），严禁提前读盘或泄露文件存在性与修改状态。
4. **禁止**在 `FileReadState` 中缓存原始文件正文字符串，防止大仓库长会话内存膨胀。

---

## 3. 约束条件（Constraints）

- **符号链接与路径归一化一致性**：`tandrio` 在启用守卫时通过 `open_guarded` 与 `write_nofollow` 拒绝跟随叶子符号链接（防止 symlink swap TOCTOU），但允许中间目录符号链接（例如 macOS `/var -> /private/var`）。因此 `FileReadState` 的路径键必须仅对父目录执行 `canonicalize_nearest_existing` 并保留叶子文件名（不跟随叶子软链），使 `./a.rs`、绝对路径与软链工作区根目录统一映射到同一键，同时不被叶子软链欺骗。
- **底层工具单测向后兼容**：`ToolContext::new(...)` 默认 `file_reads: None`（与 `read_guard: None`、`write_guard: None` 风格一致），纯参数/展示类工具单测不受未注入会话态的干扰；所有真实会话在 `crates/shell` 的 `guarded_context` 中统一注入 `Some(FileReadState)`。
- **同批次流式提前派发无竞态**：`StreamToolDispatcher` 会将批次头部连续的 `read_file` 提前异步派发（`EarlyState::Running`）。当同一批次紧跟针对同一路径的 `edit_file` 或 `write_file` 时，`finish_batch` 必须在执行编辑工具的 `preflight_one` 之前等待前序冲突槽位完成（同时响应取消信号），避免假阴性“未读”误报。
- **多代理共享工作区安全**：父子与兄弟代理共享工作目录，各自持有独立的 `FileOpLock` 与独立的 `FileReadState` 副本。一旦某一代理改写了共享文件，另一代理持有的旧 `content_hash` 会在其下次编辑时触发 staleness 拦截，防止并发盲目覆写。

---

## 4. 方案对比与选型（Approaches）

| 决策点 | 方案 A（选定） | 方案 B（放弃） | 权衡与理由 |
| --- | --- | --- | --- |
| **拦截阶段** | `preflight_one` 权限询问前预检 + `Tool::run` 持 `FileOpLock` 二次复检 | 仅在 `Tool::run` 执行阶段拦截 | 方案 B 在默认模式下会先弹权限确认卡、用户批准后再失败，体验差；方案 A 兼顾无打扰拦截与 TOCTOU 防护 |
| **局部读与大文件处理** | `edit_file` 认任意有效读；`write_file` 要求区间并集凑满全文且未受 16KiB 截断 | 所有编辑一律要求全量无截断读完 | `tandrio` 历史结果有 `MAX_DISPLAY_BYTES`（16KiB）截断且项目存在数千行大文件；一律全量读会导致 `edit_file` 无法处理大文件 |
| **跨会话持久化** | 纯内存 `FileReadState`，`/resume` 通过历史全文工具演进并与当前磁盘 `SHA-256` 对账恢复 | 新增 `.reads.json` sidecar 持久化文件 | 方案 B 增加一套磁盘事务与删会话清理成本，且重启后仍必须校验磁盘是否已外部变更，收益极低 |

---

## 5. 详细设计（Chosen Design）

### 5.1 `crates/tools`：`FileReadState`、归一化 Hash 与校验原语

新增模块 `crates/tools/src/file_read_state.rs`（并在 `crates/tools/Cargo.toml` 引入 workspace 依赖 `sha2`）：

1. **路径键与归一化摘要**：
   - `hash_normalized_text(text: &str) -> [u8; 32]`：流式计算 SHA-256（无整串拷贝分配）；若文本以 UTF-8 BOM `\u{FEFF}` 开头则跳过首部 BOM，并在逐字节扫描中跳过紧邻 `\n` 之前的 `\r`（统一 `\r\n -> \n`）。
   - `track_key(cwd: &Path, path: &Path) -> PathBuf`：以 `resolve_path(cwd, ...)` 解析并执行 `normalize_lexically`；若存在父目录且有 `file_name`，仅对父目录调用 `canonicalize_nearest_existing` 再拼回原始叶子名，确保目录软链归一且不跟随叶子软链。

2. **数据结构与容量淘汰**：
   - `EditOpKind`：`EditFile` | `WriteFile`。
   - `EditGuardRejection`：`{ pub prompt_text: String, pub summary: String }`。
   - `FileReadEntry`：
     - `content_hash: [u8; 32]`
     - `mtime: Option<SystemTime>`
     - `len: u64`
     - `full_read: bool`
     - `total_lines: usize`
     - `covered_lines: Vec<(usize, usize)>`（1-based 闭区间有序不重叠合并列表）
     - `stamp: u64`（单调递增访问戳）
   - `FileReadSnapshot`：可克隆的值快照（用于子代理 fork 继承与 `/compact` 过滤）。
   - `FileReadState`：`Arc<Mutex<FileReadInner>>`，容量上限 `MAX_TRACKED_FILES = 4096`；超限插入新键时淘汰 `stamp` 最小的条目，并记录 `history_restored: bool`（与 `AgentsMdTracker` 同款懒恢复标记）。

3. **记录与区间合并语义**：
   - `record_read(cwd, path, content_hash, mtime, len, total_lines, covered_range, truncated_for_context)`：
     - 若已有同键记录且 `content_hash` 相同，保留并合并既有 `covered_lines` 与 `full_read`；若 `content_hash` 已变更，则以新版本重置。
     - 当 `!truncated_for_context` 时，将 `covered_range` 插入 `covered_lines` 并合并重叠或相邻（`next.start <= cur.end + 1`）区间；若 `total_lines == 0` 或合并后区间覆盖 `(1, total_lines)`，置 `full_read = true`。
   - `record_write_file(cwd, path, content, mtime, len)`：以新内容计算 `content_hash`，置 `full_read = true`，并按总行数填充 `covered_lines`。
   - `record_edit_file(cwd, path, new_content, mtime, len)`：读取既有同键记录的 `full_read`（默认 `false`）；更新 `content_hash`、`mtime`、`len` 并**严格保持**原 `full_read` 不变（防止局部读后经 `edit_file` 误升格为可整文件覆写）。

4. **前置校验逻辑（`validate_edit_precondition`）**：
   - 调用 `std::fs::symlink_metadata(path)`：
     - 若返回 `NotFound`：判定为新建文件，直接返回 `Ok(None)`；
     - 若为其他 I/O 错误或 `meta.is_dir()`：返回 `Ok(None)`，交由工具后续既有错误处理流程报错（保持原有错误语义）。
   - 按 `track_key(&ctx.cwd, path)` 查找基线记录：
     - **未找到记录**：直接拒绝（`Err(EditGuardRejection)`），提示先调用 `read_file` 读取后再编辑/覆写。
     - **快路径**：若 `entry.mtime.is_some()` 且当前 `meta.modified().ok() == entry.mtime` 且 `meta.len() == entry.len`，直接认定未过期。
     - **慢路径**：
       - 在 `ReadGuardPhase::Preview` 且 `ctx.read_guard` 拦截该路径（例如 `RuleAction::Ask` 尚未放行的受保护文件）时，禁止在预检阶段擅自读取正文：若 `meta.len() != entry.len` 直接报过期；否则暂缓至执行阶段持权限令牌后再比对内容。
       - 其余情况调用 `ctx.read_to_string_guarded(path)`：若底层因权限/叶子软链拦截等失败返回 `Err(_)`，返回 `Ok(None)` 让工具自身的 `open_guarded` / `write_nofollow` 输出精确的底层错误；若读取成功则计算 `disk_hash = hash_normalized_text(&disk_text)`：
         - `disk_hash != entry.content_hash` -> 返回 `Err(EditGuardRejection)`（文件自上次读取后已被修改，要求重新 `read_file`）；
         - `disk_hash == entry.content_hash` -> 原地刷新 `entry.mtime` 与 `entry.len`，并向上返回 `Ok(Some(disk_text))` 供 `edit_file` 直接复用，避免重复读盘。
     - **全量读校验**：对于 `EditOpKind::WriteFile`，若确认未过期后 `entry.full_read == false`，返回 `Err(EditGuardRejection)`，引导模型改用 `edit_file` 做局部修改或用 `read_file` 读完剩余部分后再覆写。

5. **上下文与桥接注入**：
   - `ToolContext`（`crates/tools/src/tool.rs`）新增 `pub file_reads: Option<FileReadState>`，`ToolContext::new(...)` 默认置 `None`，并提供 `.with_file_reads(...)` 构造器；
   - `ToolBridge`（`crates/tools/src/bridge.rs`）持有 `file_reads: FileReadState`（每个 session 独立实例），并暴露 `pub fn file_reads(&self) -> &FileReadState`。

### 5.2 内置文件工具接入（`read_file`、`edit_file`、`write_file`）与 Prompt 对齐

1. **`read_file`（`crates/tools/src/implementations/read_file.rs`）**：
   - 在通过 `open_guarded` 打开的同一个 `File` 句柄上通过 `file.metadata()` 读取 `(mtime, len)`，杜绝读盘后再 `stat` 的竞态。
   - 使用 `read_to_string` 读取完整 UTF-8 原文（替代逐行分配的 `BufReader::lines` 收集），在保留精确换行语义的前提下计算 `hash_normalized_text(&raw_text)`，同时用 `raw_text.lines().collect::<Vec<&str>>()` 维持与既有 `LINE_NUMBER|` 输出及 `offset` / `limit` 切片完全一致的行为。
   - 仅当文本为空（`lines.is_empty()`）或实际返回了非空行区间（`start < end`，即 `offset` 未越过 EOF）时写入 `FileReadState`，并以 `prompt_text.len() > MAX_DISPLAY_BYTES` 判断 `truncated_for_context`（与 `tool_calls.rs` 写入历史前按 `MAX_DISPLAY_BYTES` 执行 `truncate_head_tail` 的阈值一致）。
2. **`edit_file`（`crates/tools/src/implementations/edit_file.rs`）**：
   - 在 `read_guard` 与 `write_guard` 检查之后执行 `validate_edit_precondition(..., EditOpKind::EditFile)`，命中慢路径时直接复用返回的源码文本；写盘成功后取最新 `symlink_metadata` 调用 `record_edit_file`。
   - 更新工具 `description()`，明确说明修改已有文件前须在本会话先通过 `read_file` 读取（若文件被外部修改须重新读取）。
3. **`write_file`（`crates/tools/src/implementations/write_file.rs`）**：
   - 在 `write_guard` 检查之后执行 `validate_edit_precondition(..., EditOpKind::WriteFile)`；写盘成功后取最新 `symlink_metadata` 调用 `record_write_file`。
   - 更新工具 `description()`，明确说明覆写已有文件前须通过 `read_file` 完整读取全文，局部改动应优先使用 `edit_file`。
4. **系统提示词（`crates/agent/src/prompt.rs`）**：
   - 仅在 `render_tools_section` 中当 `has_read && (has_write || has_replace)` 时补充简短约束说明（已有文件须先 `read_file` 再改，覆写须读全文件），保持只读角色（如 `explorer`）提示词输出完全不变。

### 5.3 `crates/shell`：预检拦截、同批顺序、`@file` 提及与生命周期同步

1. **预检与执行双接线（`crates/shell/src/session/tool_calls.rs`）**：
   - `guarded_context` 统一注入 `.with_file_reads(Some(ctx.bridge.file_reads().clone()))`。
   - 在 `preflight_one` 中：`evaluate_effective_policy` 判定通过之后、`permission_preview_for` 与 `ctx.permission.request_preview` 之前，对内置 `edit_file`（且 `old_string` 非空、`read_guard` 未拦截 preview 读取）与 `write_file` 调用 `validate_edit_precondition`。未通过直接返回 `Preflight::Ready`（`InvocationOutcome::Failed`），**不弹出权限确认框**。
2. **同批次冲突槽位等待（`finish_batch`）**：
   - 当批内某个编辑工具进入处理时（例如 `[read_file("a.rs"), edit_file("a.rs", ...)]` 或 `[write_file("a.rs", "1"), write_file("a.rs", "2")]`），在调用 `preflight_one` 前先检查 `0..index` 中尚未完成且与目标路径存在冲突的前序槽位（包括重叠路径的 `read_file`/`list_dir`/`grep`/`write_file`/`edit_file`，以及 `Exclusive` 槽位如 `bash` 与 MCP），等待其完成后再做 preflight；等待过程中持续响应 `batch_cancel` 与 `parent_cancel`。
3. **用户 `@file` 提及登记（`mentions.rs`、`turn.rs`、`steer.rs`）**：
   - `attach_mentions` 对成功生成 `<attached_file>` 块的 UTF-8 文本文件同步构造 `AttachedFileRead`（无行号范围记为全量覆盖 `1..=total_lines` 或空文件，带 `:start-end` 记为裁剪后的对应闭区间）。
   - 仅在当轮 `UserItem` 或 `steer` 批次确认落盘后调用 `record_attached_reads` 写入 `FileReadState`。
4. **`/compact` 压缩同步（`compact.rs`）**：
   - 压缩提交前采集 `pre_compact_reads = ctx.bridge.file_reads().snapshot()`；
   - `commit_compact` 成功后扫描 `committed`（即保留的 `working_tail`）中未失败的工具调用：
     - 保留仍有 `write_file` 或未截断全文 `read_file` 的键及其 `full_read` 状态；
     - 仅剩局部 `read_file` 或 `edit_file` 的键保留基线但强制降级 `full_read = false`；
     - 已被摘要丢弃的其余文件基线全部清除，迫使模型重读后再改。
5. **`/rewind` 回滚同步（`rewind_cmd.rs`）**：
   - `commit_rewind` 完成文件回滚与历史截断后，基于 `surviving_items` 调用历史重建函数并与当前磁盘 `SHA-256` 对账，清除未来时间线残留的已读基线。
6. **`/resume` 与冷重载历史对账重建（`tool_calls.rs`）**：
   - 仿照 `restore_agents_md_history` 在 `finish_batch` 中懒执行一次 `rebuild_file_reads_from_items`：
     - 按时间顺序回放历史中已成功的 `write_file`、未截断且 `start_line == 1` 覆盖全行的 `read_file`、以及基于上述前驱演进的 `edit_file`；
     - 回放结束后逐个核对当前磁盘文件（未被 `ReadPathGuard` 拒绝的前提下）：仅当当前磁盘内容的归一化 `SHA-256` 与回放预期文本一致（对来自去除了单末尾换行符的 `read_file` 行拼接结果同时兼容末尾 `\n`）时，以当前磁盘 `(mtime, len)` 恢复 `full_read = true` 基线；
     - 历史中的局部读、已被 16KiB 截断的读、以及历史用户消息中的 `@file` 均不恢复（因历史 `@file` 不随后续轮次重新内联）。
7. **子代理派生继承（`commands.rs`、`actor.rs`、`subagents/factory.rs`、`subagents/manager.rs`）**：
   - `ForkSnapshot` 携带父会话 `file_reads: FileReadSnapshot`。
   - `fork_turns = "all"` 继承父快照；若 `parent_is_mid_turn` 为 `true`，自动剔除父会话末尾未闭合 `AssistantItem` 中仍在进行的写/改目标路径，防止子代理继承未落盘的脏基线。
   - `fork_turns = "none"` 清空基线并标记 `history_restored = true`，子代理必须自行 `read_file` 后才能修改文件。

---

## 6. 留给实现者的细节与验证范围（Left to Builder）

### 既有测试适配说明
以下两处现有集成测试为了测试“路径级权限缓存”或“子代理独立权限弹窗”，存在直接对磁盘上已存在且未读的文件调用 `write_file` 的构造，实现时须顺带微调前置条件而不削弱原权限断言：
- `crates/shell/tests/turn_loop.rs::granted_path_is_not_asked_again`：在基于 `cwd.join("out.txt")` 计算完规范路径并注册 `PermissionGrant::Path` 后，先移除种子文件让首次 `write_file` 走新建文件流程，第二次 `write_file` 继续验证免重复询问。
- `crates/shell/tests/multiagent_acceptance.rs::s9_2` 的 `fork:none` 子代理脚本：在 `cn-write` 之前先加一步 `read_file("parent-seeded.txt")`，确保仍独立触发 `write_file` 权限询问断言。

### 建议测试覆盖范围
1. **`crates/tools/tests/edit_tools.rs`**：BOM/CRLF 归一化 hash 一致性；分页读取区间并集触发 `full_read = true`；局部读后 `edit_file` 不升格 `full_read`；外部变更（`mtime + hash`）拦截与纯 `touch` 放行。
2. **`crates/shell/tests/read_before_edit.rs`**：
   - 未读已有文件的 `edit_file` 与 `write_file` 在**不触发 `PermissionHandle::request_preview`** 的前提下直接失败且不改动磁盘；
   - 新建文件允许直接 `write_file` 并在同会话内连续编辑；
   - 局部读 / 超 1000 行默认分页 / 超 16KiB 截断读与 `edit_file` / `write_file` 的分级放行与拦截；
   - 外部修改与 `bash` 改写文件触发 staleness 拦截，重新 `read_file` 后恢复；
   - 同批次 `[read_file("a.txt"), edit_file("a.txt", ...)]` 与 `[read_file("a.txt"), write_file("a.txt", ...)]` 确定性成功；
   - `@a.txt` 与 `@a.txt:1-2` 提及对本轮编辑的差异化授权；
   - `/compact`、`/rewind`、`/resume` 与 `spawn_agent(fork_turns="all" | "none")` 及父子/兄弟并发修改触发 staleness；
   - 命中 `RuleAction::Deny`（如 `**/.env`）时仍优先返回 `"permission denied"`（`InvocationOutcome::Denied`），不泄露未读状态。
3. **全量验证命令**：`cargo test -p tools -p agent -p shell -p tandrio`。
