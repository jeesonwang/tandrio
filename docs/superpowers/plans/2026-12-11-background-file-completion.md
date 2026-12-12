# 大工作区文件补全 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 将 `@` 文件补全改造为按查询目录前缀作用域缓存、带 Git 脏文件与最近文件加权、1.5 秒单次查询限时与浅层目录回退的非阻塞后台搜索。

**Architecture:** 将 `file_mentions` 拆分为纯算法/缓存层（目录前缀解析、有界 top-25 排名、Git 脏/最近文件同分加权、2 秒 TTL / 100 条 FIFO 目录缓存及每个目录作用域下的小型预排结果缓存）与后台 worker 层（全部枚举、匹配、排序均在后台执行；单次查询自提交起算 1.5 秒深层截止，底层遍历继续完成以填充缓存；仅重开弹窗或切换作用域时取消上一轮遍历）。`TuiView` 通过递增 `query_id` 绑定工作区与父/子输入框，精准命中预排缓存时 O(1) 即显（不在 UI 线程做匹配排序），否则由后台结果替换，按精确路径保留选中项并保护等待态 `Enter` 语义。

**Tech Stack:** Rust 2021、Tokio / 后台工作线程、Git CLI（`ls-files` 与 `status --porcelain=v1 -z`）、现有 `protocol::file_mention` 与 `InputBox`。

**Spec:** [第二批 · 大工作区文件补全](../specs/2026-12-10-session-ux-and-reliability-design.md#大工作区文件补全)。本计划可独立实施。因与计划一共用部分 TUI 文件，须串行执行，推荐顺序：**计划一 → 计划三 → 计划二**。

## Global Constraints

- 常量与上限固定为：深层搜索单次查询时限 `1.5s`（`1500ms`，自该次查询提交时起算）、候选显示上限 `25` 条、目录缓存有效期 `2s`、目录缓存条目上限 `100` 个（按工作区 + 前缀目录计数，写入时先清过期条目，仍超限则淘汰最早写入条目）。
- **目录范围与当前目录定义**：按查询中的目录前缀决定（以最后一个 `/` 切分，归一化前导 `./`）；未敲目录前缀时即工作区根目录；缓存键为 `(workspace_root, dir_prefix)`；深层枚举和浅层回退均作用于该前缀目录；若前缀目录不存在、不是目录或通过 `..` / 绝对路径越出工作区，直接按无匹配处理，绝不退回工作区根目录搜索。
- 枚举、匹配、排序和 Git 状态获取均在 UI 调用链之外执行（UI 线程绝不对目录清单做匹配或排序）；移除旧版 5,000 文件硬截断，深层搜索在作用域内全量合规文件中匹配并只维护有界最佳候选；未列出的完整路径仍走工作区精确解析。
- 候选资格完全由现有 `fuzzy_match` 决定；仅在匹配质量（得分）相同时按「Git 未提交修改 > 本会话最近读写 > 其他」加权，同时命中前两者按未提交修改处理，同优先级内沿用既有顺序。
- 深层搜索正常完成或到达本次查询的 `1.5s` 截止时，若深层候选数为 0 且查询仍有效，则按查询对当前前缀目录的直接子项名称做非递归浅层匹配（覆盖合规点文件与目录名，优先复用有效浅层缓存，否则后台读一次该目录，总候选 ≤ 25，允许在深层截止后完成）。
- 弹窗打开期间同一 `(workspace_root, dir_prefix)` 作用域的查询复用进行中的遍历或有效缓存；底层遍历独立跑完后写入深层缓存（不被单次查询超时中断），只有重新打开弹窗或切换到新作用域启动新遍历时才主动取消上一轮遍历；编辑查询、关闭弹窗或切换工作区/输入框立即使旧查询失效并丢弃迟到结果。
- 更新候选时按精确文件路径保留选中项，即使跌出前 25 也保留 25 个名额之一（其余最多 24 条）直到用户移动选择；等待新结果（含等待浅层回退）时显示 `Searching…` 且无有效可选项时 `Enter` 保留输入继续等待；按 `Esc` 退出后 `Enter` 正常发送；两层均无匹配（且无有效缓存回退）时才显示 `No matching files` 并允许普通发送。
- 改动前后必须用同一组 100,000 条合成路径通过 lib 内部 `#[ignore]` 基准测试测量并记录首次结果时间、搜索完成时间与输入到重绘 p95（记录到本计划末尾测量表与提交说明中）。
- 新增测试名称、夹具正文和断言消息优先使用英文。按 `rust-dev` 串行运行 Cargo，每个任务只暂存所列文件。

## Review Focus

- `a` → `ab` → `a` 连续输入时，两次 `a` 的查询内容相同但 `query_id` 不同：第一次 `a` 迟到返回的结果必须按 `query_id` 被丢弃，不得覆盖第二次 `a` 的状态。见 Task 2、Task 3。
- 查询带目录前缀（如 `@src/foo`、`@src/`）与不存在前缀（如 `@no_such_dir/foo`、`@../escape`）时：有效前缀只搜索该子目录及其浅层回退，不存在或越界前缀直接结束为无匹配，绝不退回工作区根目录。见 Task 1、Task 2。
- 打开弹窗 1.4 秒后再输入新查询 `ab` 时，新查询的 1.5 秒深层时限从 `ab` 提交时重新起算；查询超时仅截断该次查询的深层候选，底层遍历继续完成并填充缓存。见 Task 2。
- 深层搜索超时且浅层目录回退也未找到匹配时，若当前查询原先命中了有效缓存候选，必须保留该有效缓存候选而非切到 `No matching files`；选中项跌出前 25 时总展示条数严格 ≤ 25（1 条保留项 + 至多 24 条高分项），移动选择后按新路径更新锚点。见 Task 2、Task 3。
- 弹窗处于子会话输入框或工作区发生切换（如 `/fork --worktree`、`/resume`）时，旧工作区或旧输入框的后台搜索结果与缓存不得串台；含非 UTF-8 或控制字符的浅层点文件/目录名必须继续过滤。见 Task 1、Task 2、Task 3。

---

## 文件分工

| 文件 | 职责 |
| --- | --- |
| `crates/tandrio/src/tui/file_mentions/mod.rs`（由原 `file_mentions.rs` 拆分） | 公共入口、常量、目录前缀作用域解析、现有 `fuzzy_match` / `mention_chip_parts` / 路径合规过滤 |
| `crates/tandrio/src/tui/file_mentions/cache.rs` | 进程内短期目录缓存（`(workspace_root, dir_prefix)`、2s TTL、100 条先清过期再淘汰最早写入，附带小型每作用域预排查询结果缓存供 O(1) 即显） |
| `crates/tandrio/src/tui/file_mentions/search.rs` | 有界 top-25 选择器、同分加权比较器（Git 脏 > 最近读写 > 其他）、浅层当前目录非递归匹配 |
| `crates/tandrio/src/tui/file_mentions/worker.rs` | 后台搜索调度器、`MentionWorkerHooks` 可控时钟/枚举器/Git 状态钩子、单次查询 1.5s 深层截止、遍历复用与仅重开取消、浅层回退 |
| `crates/tandrio/src/tui/file_mentions/perf_tests.rs` | lib 内部 `#[ignore]` 100,000 合成路径前后对比测量夹具（因 `mod tui` 私有，不放 `tests/`） |
| `crates/tandrio/src/tui/app.rs`、`crates/tandrio/src/tui/app/{completion.rs,cards.rs,input.rs,frame.rs,mouse.rs,session_view.rs,subagent_transcript.rs}`、`crates/tandrio/src/tui/input_box.rs` | `query_id`/工作区/输入框绑定、预排缓存即显与后台替换、精确路径保选、`Searching…`/`No matching files`、等待态 `Enter` 规则、最近读写文件信号采集 |

### Task 1 — 目录前缀作用域、短期缓存、有界排序加权与十万路径基线测量

**Files:**
- Move/Modify: `crates/tandrio/src/tui/file_mentions.rs` → `crates/tandrio/src/tui/file_mentions/mod.rs`
- Create: `crates/tandrio/src/tui/file_mentions/cache.rs`
- Create: `crates/tandrio/src/tui/file_mentions/search.rs`
- Create: `crates/tandrio/src/tui/file_mentions/perf_tests.rs`
- Test: `crates/tandrio/src/tui/file_mentions/{mod.rs,cache.rs,search.rs,perf_tests.rs}`

**Interfaces:**
- Constants in `file_mentions`:
  - `pub(crate) const DEEP_SEARCH_TIMEOUT: Duration = Duration::from_millis(1500);`
  - `pub(crate) const MAX_MENTION_CANDIDATES: usize = 25;`
  - `pub(crate) const DIR_CACHE_TTL: Duration = Duration::from_secs(2);`
  - `pub(crate) const MAX_DIR_CACHE_ENTRIES: usize = 100;`
- `pub(crate) struct MentionScope { pub dir_prefix: String, pub dir_path: PathBuf, pub local_needle: String, pub escaped_workspace: bool }` 与 `pub(crate) fn parse_mention_scope(workspace_root: &Path, raw_needle: &str) -> MentionScope`。
- `pub(crate) struct DirCacheKey { pub workspace_root: PathBuf, pub dir_prefix: String }`
- `pub(crate) struct CachedDirScan { pub deep_files: Option<Arc<Vec<String>>>, pub shallow_entries: Option<Arc<Vec<String>>>, pub ranked_queries: VecDeque<(String, Vec<OwnedMentionHit>)> }`（每个作用域最多保留最近 8 条预排结果，每条 ≤ 25 项）。
- `pub(crate) struct MentionDirCache` with `get(&self, key: &DirCacheKey, now: Instant) -> Option<&CachedDirScan>`、`get_ranked(&self, key: &DirCacheKey, needle: &str, now: Instant) -> Option<Vec<OwnedMentionHit>>`、`insert_deep(&mut self, key: DirCacheKey, files: Vec<String>, now: Instant)`、`insert_shallow(&mut self, key: DirCacheKey, entries: Vec<String>, now: Instant)`、`insert_ranked(&mut self, key: DirCacheKey, needle: String, hits: Vec<OwnedMentionHit>, now: Instant)`、`len(&self) -> usize`。
- `pub(crate) struct MentionRankSignals<'a> { pub dirty_files: &'a HashSet<String>, pub recent_files: &'a HashSet<String> }`
- `pub(crate) struct OwnedMentionHit { pub path: String, pub score: i32, pub indices: Vec<usize>, pub order: usize }`
- `pub(crate) fn rank_bounded_mentions(paths: impl IntoIterator<Item = String>, needle: &str, signals: &MentionRankSignals<'_>, limit: usize, retained_path: Option<&str>) -> Vec<OwnedMentionHit>`
- `pub(crate) fn list_shallow_dir_entries(workspace_root: &Path, dir_prefix: &str, dir_path: &Path) -> Option<Vec<String>>`（当 `dir_path` 不存在或非目录返回 `None`；存在时非递归读取直接子项，返回带 `dir_prefix/` 的工作区相对 POSIX 路径，包含合规点文件与目录名，过滤控制字符、非 UTF-8 与 `.`/`..`）。

- [ ] **Step 1: 创建 100,000 合成路径测量测试并记录改动前基线**

  在 `crates/tandrio/src/tui/file_mentions/perf_tests.rs` 编写 `#[ignore]` 测量测试 `measure_hundred_thousand_paths_baseline`（固定种子生成 100,000 条路径，包含索引 75,000 处的目标路径），运行 `cargo test -p tandrio --lib measure_hundred_thousand_paths_baseline -- --ignored --nocapture`，将旧实现的首次结果时间、搜索完成时间、输入到重绘 p95（以及旧版 5,000 截断遗漏）填入本计划文末的「测量记录」表。不做易抖动的绝对耗时断言。

- [ ] **Step 2: 写失败测试**

  在 `mod.rs`、`cache.rs` 和 `search.rs` 添加单元测试：

```rust
// mod.rs — parse_mention_scope_extracts_prefix_and_rejects_escape
// "@foo" -> dir_prefix == "", local_needle == "foo", escaped == false
// "@src/ui/card" -> dir_prefix == "src/ui", local_needle == "card", escaped == false
// "@./src/" -> dir_prefix == "src", local_needle == "", escaped == false
// "@\"docs/sub dir/note\"" -> dir_prefix == "docs/sub dir", local_needle == "note", escaped == false
// "@../outside/a" or "@/etc/passwd" -> escaped_workspace == true

// cache.rs — dir_cache_expires_after_two_seconds_and_evicts_oldest_at_101
// 1. Insert entry at t0; get at t0 + 1999ms returns Some; get at t0 + 2000ms returns None.
// 2. Insert 100 unexpired entries (distinct (workspace_root, dir_prefix)); insert 101st ->
//    len() == 100, entry 0 evicted, entries 1..=100 retained.
// 3. Expired entries are purged before evicting live entries.

// search.rs — ranking_prefers_dirty_then_recent_only_on_equal_match_score
// 1. Equal fuzzy score: dirty_file < recent_file < plain_file (dirty first).
// 2. File that is both dirty and recent ranks as dirty (ahead of recent-only).
// 3. Non-matching dirty/recent file is NEVER included.
// 4. Weaker fuzzy match with dirty signal NEVER outranks stronger fuzzy match without signal.
// 5. Output length is capped at 25; file at enumeration index 75_000 is found.
// 6. When retained_path matches but ranks 30th, output has 25 items containing retained_path plus top 24 others.

// search.rs — shallow_dir_entries_handle_prefix_dotfiles_dirs_and_missing_dir
// 1. Direct children of `src/` include `src/.env.example` and `src/sub_dir`, exclude nested files & control chars.
// 2. Non-existent `dir_path` returns None (never falls back to workspace_root).
```

- [ ] **Step 3: 确认失败**

  串行运行：`cargo test -p tandrio --lib file_mentions:: --message-format short`。确认新模块/符号缺失导致失败。

- [ ] **Step 4: 拆分模块并实现前缀作用域、缓存、有界排序加权与浅层读取**

  1. 将原 `crates/tandrio/src/tui/file_mentions.rs` 迁移为 `crates/tandrio/src/tui/file_mentions/mod.rs`，保留既有公共函数签名及原有测试，新增 `parse_mention_scope`。
  2. 在 `cache.rs` 实现 `MentionDirCache`：记录 `inserted_at: Instant` 与插入序号 `seq: u64`；读取校验 `< DIR_CACHE_TTL`；写入前清理过期条目，仍达 100 时淘汰最早写入条目；同 key 合并更新 `deep_files` / `shallow_entries` / `ranked_queries`。
  3. 在 `search.rs` 实现有界 top-25 选择器（信号层级 `dirty: 2 > recent: 1 > other: 0`，比较键 `(score DESC, tier DESC, orig_order ASC)`；支持 `retained_path` 占 25 个名额之一）与 `list_shallow_dir_entries`。

- [ ] **Step 5: 验证**

  串行运行：`cargo test -p tandrio --lib file_mentions:: --message-format short`。确认原有与新增测试全部通过。

- [ ] **Step 6: 提交**

  只暂存 Task 1 所列文件，提交 `feat(tui): add prefix-scoped mention cache, bounded ranking, and signal weights`。

### Task 2 — 后台限时搜索调度器、遍历复用与浅层回退

**Files:**
- Create: `crates/tandrio/src/tui/file_mentions/worker.rs`
- Modify: `crates/tandrio/src/tui/file_mentions/mod.rs`
- Test: `crates/tandrio/src/tui/file_mentions/worker.rs`

**Interfaces:**
- Consumes: Task 1 的 `MentionScope`、`parse_mention_scope`、`MentionDirCache`、`DirCacheKey`、`rank_bounded_mentions`、`list_shallow_dir_entries`、`DEEP_SEARCH_TIMEOUT`、`MAX_MENTION_CANDIDATES`。
- Produces:
  - `pub(crate) enum ComposerTarget { Root, Subagent(String) }`
  - `pub(crate) struct MentionQuery { pub query_id: u64, pub walk_generation: u64, pub workspace_root: PathBuf, pub target: ComposerTarget, pub needle: String, pub retained_path: Option<String>, pub recent_files: HashSet<String> }`
  - `pub(crate) enum MentionSearchPhase { Searching, Finished }`
  - `pub(crate) struct MentionSearchUpdate { pub query_id: u64, pub workspace_root: PathBuf, pub target: ComposerTarget, pub hits: Vec<OwnedMentionHit>, pub phase: MentionSearchPhase, pub from_shallow_fallback: bool, pub timed_out: bool, pub preserved_cache_fallback: bool, pub cache_preview: bool }`
  - `#[cfg(test)] pub(crate) struct MentionWorkerHooks`:
    ```rust
    #[cfg(test)]
    pub(crate) struct MentionWorkerHooks {
        /// Emits workspace-relative POSIX paths under `(workspace_root, dir_path)`.
        /// Return `false` from sink to stop early (cancelled); return `true` if walk completed.
        pub enumerate_deep: Arc<dyn Fn(&Path, &Path, &dyn Fn(String) -> bool) -> bool + Send + Sync>,
        pub enumerate_shallow: Arc<dyn Fn(&Path, &str, &Path) -> Option<Vec<String>> + Send + Sync>,
        pub git_dirty: Arc<dyn Fn(&Path) -> HashSet<String> + Send + Sync>,
        pub now: Arc<dyn Fn() -> Instant + Send + Sync>,
    }
    ```
  - `pub(crate) struct MentionSearchEngine` with:
    - `new() -> Self`、`#[cfg(test)] with_hooks(hooks: MentionWorkerHooks) -> Self`
    - `begin_popup_walk(&mut self, workspace_root: PathBuf, dir_prefix: String) -> u64`（仅在弹窗新打开或前缀目录作用域变化时调用；主动取消上一轮遍历并启动新后台遍历）
    - `submit_query(&mut self, query: MentionQuery) -> Option<Vec<OwnedMentionHit>>`（仅 O(1) 查询 `MentionDirCache::get_ranked`：若命中预排结果直接返回 ≤ 25 条候选供即显，**不在 UI 线程做任何匹配或排序**；无论是否命中，均将查询提交后台 worker 匹配/排序并在后台完成后发回更新）
    - `invalidate_query(&mut self)`（关闭弹窗、编辑查询或切输入框时调用：使旧查询失效，**不主动取消**进行中的遍历）
    - `poll_updates(&mut self) -> Vec<MentionSearchUpdate>`
    - `has_in_flight(&self) -> bool`

- [ ] **Step 1: 写失败测试**

  在 `crates/tandrio/src/tui/file_mentions/worker.rs` 使用 `MentionWorkerHooks` + barrier/channel 编写确定性测试（不依赖 `sleep`）：

```rust
// per_query_timeout_starts_on_submit_and_walk_still_finishes_to_populate_cache
// 1. Open popup walk at t0; submit query `a` at t0 + 1400ms.
// 2. Query `a` gets a full 1500ms budget (deadline t0 + 2900ms, NOT t0 + 1500ms).
// 3. When query `a` hits its 1500ms deadline, it publishes only pre-deadline matches and drops late deep items,
//    while the underlying walk continues to finish and populates MentionDirCache for subsequent queries.

// nonexistent_or_escaped_prefix_dir_returns_empty_without_root_fallback
// Query `@missing_dir/foo` and `@../outside/foo`:
// - Deep enumerator is NOT invoked on workspace_root.
// - Shallow fallback does NOT read workspace_root.
// - Publishes Finished with 0 hits immediately.

// zero_deep_matches_and_zero_timeout_both_trigger_shallow_fallback_once
// 1. Normal completion with 0 deep matches in `src/` -> shallow fallback matches `src/.env.example` and `src/sub_dir`, <= 25 items.
// 2. Deadline timeout with 0 deep matches -> shallow fallback still completes after deadline under same query_id;
//    without shallow cache, read_dir runs exactly once; second query within 2s TTL reuses shallow cache.

// query_sequence_reuses_open_walk_and_drops_stale_same_needle_result
// Submit `a` (id 1), `ab` (id 2), `a` (id 3) in same scope while popup open -> enumerator spawned only ONCE;
// release id 1 after id 3 -> id 1 update is discarded, id 3 result wins.

// closing_popup_invalidates_query_without_cancelling_walk_reopen_cancels_previous_walk
// 1. invalidate_query() marks query stale while previous walk's cancel flag stays false.
// 2. begin_popup_walk() cancels previous walk's cancel flag and starts fresh scan reflecting newly created/renamed/deleted files.

// deep_timeout_plus_empty_shallow_preserves_valid_cached_candidates
// When query initially had valid cached candidates, and fresh deep search times out with 0 matches
// and shallow fallback also finds 0, update sets preserved_cache_fallback == true and retains cached hits.
```

- [ ] **Step 2: 确认失败**

  串行运行：`cargo test -p tandrio --lib file_mentions::worker:: --message-format short`。确认编译失败。

- [ ] **Step 3: 实现后台搜索调度器**

  1. **前缀目录校验**：解析 `MentionScope`。若 `escaped_workspace` 或 `dir_path` 不存在/不是目录，直接返回 `Finished` 空结果，绝不回退根目录。
  2. **遍历与查询解耦**：
     - 每次 `begin_popup_walk(workspace_root, dir_prefix)` 分配新的 `walk_generation`，取消上一轮遍历的 `CancellationToken`，在后台线程运行深层枚举（Git 仓库内执行 `git -C <workspace_root> -c core.quotePath=false ls-files -co -z --exclude-standard -- <dir_prefix_or_dot>`，非 Git 目录从 `dir_path` 向下递归，无 5,000 截断），同时后台并行拉取当前工作区 Git 脏文件集合（`git status --porcelain=v1 -z`，非 Git 视为空集）。
     - 进行中的遍历将已发现路径增量写入共享状态并唤醒等待中的查询；遍历完整结束时写入 `MentionDirCache::insert_deep`。
     - 每次 `submit_query` 在后台任务上以**本次查询提交时刻**起算 `DEEP_SEARCH_TIMEOUT`（1.5 秒）：
       - 若目录缓存中已有未过期的 `deep_files` 但本轮弹窗的新遍历尚未结束，后台先用缓存的 `deep_files` 计算一次候选并以 `cache_preview: true, phase: Searching` 推送（所有匹配与排序仍在后台线程完成，UI 线程零排序），等新遍历完成后再以新结果替换并写回 `ranked_queries`。
       - 若本轮查询在 1.5 秒截止前新遍历已完成，则用完整结果排名并发布 `Finished`；若到达 1.5 秒截止，停止接收本次查询的深层增量，保留截止前最佳候选（不中断底层遍历）。
  3. **浅层回退**：当查询的深层结果为空（正常完成或 1.5 秒超时）且该 `query_id` 仍有效时，若缓存中有有效 `shallow_entries` 直接在后台匹配，否则后台调用一次 `list_shallow_dir_entries` 并写入缓存；按同一 `query_id` 和排序规则发布最多 25 条候选（若浅层也为空且本次查询已有有效缓存候选，则设 `preserved_cache_fallback = true` 保留缓存候选）。
  4. 所有更新携带 `(query_id, workspace_root, target)`，发送前与 `poll_updates` 时双重校验有效性。

- [ ] **Step 4: 验证**

  串行运行：`cargo test -p tandrio --lib file_mentions:: --message-format short`。确认全部并发、目录前缀、超时、取消、缓存与浅层回退测试稳定通过。

- [ ] **Step 5: 提交**

  只暂存 Task 2 所列文件，提交 `feat(tui): add background file mention worker with per-query deadline and prefix fallback`。

### Task 3 — TUI 补全状态机集成、保选与等待态按键语义 + 100k 性能对比

**Files:**
- Modify: `crates/tandrio/src/tui/app.rs`
- Modify: `crates/tandrio/src/tui/app/completion.rs`
- Modify: `crates/tandrio/src/tui/app/cards.rs`
- Modify: `crates/tandrio/src/tui/app/input.rs`
- Modify: `crates/tandrio/src/tui/app/frame.rs`
- Modify: `crates/tandrio/src/tui/app/mouse.rs`
- Modify: `crates/tandrio/src/tui/app/session_view.rs`
- Modify: `crates/tandrio/src/tui/app/subagent_transcript.rs`
- Modify: `crates/tandrio/src/tui/input_box.rs`
- Modify: `crates/tandrio/src/tui/file_mentions/perf_tests.rs`
- Test: `crates/tandrio/src/tui/app/tests/composer.rs`、`crates/tandrio/src/tui/app/tests/session.rs`

**Interfaces:**
- Consumes: Task 2 的 `MentionSearchEngine`、`MentionWorkerHooks`、`MentionQuery`、`MentionSearchUpdate`、`MentionSearchPhase`、`ComposerTarget`。
- Produces:
  - `TuiView` 补全状态：`mention_engine: MentionSearchEngine`、`mention_query_id: u64`、`mention_walk_scope: Option<(PathBuf, String, ComposerTarget)>`、`mention_hits: Vec<OwnedMentionHit>`、`mention_searching: bool`、`mention_selected_path: Option<String>`、`recent_session_files: HashSet<String>`。
  - `TuiView::poll_mention_updates(&mut self)`（在 `draw_at` 与 `tick` 中调用；`needs_frame()` 在 `mention_engine.has_in_flight()` 时保持活跃）。
  - 测试钩子：
    - `#[cfg(test)] pub(super) fn install_mention_worker_hooks(&mut self, hooks: MentionWorkerHooks)`：供异步/超时/屏障测试注入可控后端。
    - `#[cfg(test)] pub(super) fn stub_mention_listing(&mut self, files: Vec<String>, truncated: bool)`：保留既有调用点，内部通过 `MentionWorkerHooks` 注入同步返回 `files` 的枚举器并在测试模式下排空当次更新，使既有 `composer.rs` / `session.rs` 用例无需 `sleep` 即可保持绿灯。

- [ ] **Step 1: 写失败测试**

  在 `crates/tandrio/src/tui/app/tests/composer.rs` 编写测试：

```rust
// composer.rs — searching_enter_keeps_draft_and_esc_then_enter_submits
// 1. While mention search is waiting (Searching…) with 0 candidates, pressing Enter keeps text in composer
//    and returns None (does not submit).
// 2. Typing or moving cursor while waiting continues to work smoothly.
// 3. Pressing Esc dismisses popup; pressing Enter afterwards submits the prompt normally.
// 4. After deep timeout while shallow fallback is still pending, popup keeps showing "Searching…"
//    and Enter still keeps draft; once both layers finish with 0 items, popup shows "No matching files"
//    and Enter submits normally.

// composer.rs — background_replace_preserves_selected_path_even_outside_top_25
// 1. Cached results show `target.rs` selected.
// 2. Background result arrives with 30 higher-scoring files plus `target.rs` (which still matches at rank 31).
// 3. Displayed list has exactly 25 items and still includes and selects `target.rs`; Enter completes `target.rs`.
// 4. Moving selection with Down releases the pinned path; invalidating or editing so `target.rs` no longer matches clears selection.

// composer.rs — stale_results_from_switched_workspace_or_composer_are_dropped
// Switching cwd via set_header or switching between root and subagent composer immediately invalidates
// old candidates and ignores late updates from the old workspace/target.

// composer.rs — reopen_popup_scans_new_renamed_deleted_files
// After creating, renaming, and deleting files on disk and reopening `@`, fresh background walk updates candidates.

// composer.rs — unlisted_full_path_still_resolves_via_workspace_mentions
// Even when displayed candidates are capped at 25, typing a full valid path beyond top 25
// still resolves and attaches via shell::session::mentions exact lookup.
```

- [ ] **Step 2: 确认失败**

  串行运行：`cargo test -p tandrio --lib searching_enter_keeps_draft_and_esc_then_enter_submits --message-format short`。确认旧同步补全与 `no files` / `Enter` 分支不符合预期。

- [ ] **Step 3: 集成后台补全状态机到 `TuiView`**

  1. **最近读写文件信号**：在 `session_view.rs` 的 `apply_event`（`SessionEvent::ToolFinished { ok: true, display: Some(ToolDisplayData::Read(r) | ToolDisplayData::Edit(e)), .. }`）、`replace_items`（扫描已有成功读/写工具结果）以及 `set_changes`（已记录文件路径）中，将工作区相对 POSIX 路径记录进 `self.recent_session_files`；切换会话或 `set_header` 更换工作区时清空。
  2. **查询生命周期（`completion.rs`）**：
     - 弹窗从关闭变为打开，或 `(cwd, dir_prefix, target)` 相对当前 `mention_walk_scope` 发生变化时，调用 `mention_engine.begin_popup_walk(cwd, dir_prefix)`。
     - `(cwd, target, needle)` 变化时递增 `mention_query_id`，立即清空旧候选的可选资格，调用 `mention_engine.submit_query(...)`。若 O(1) 命中预排结果则写入 `mention_hits` 并保持 `mention_searching = true` 等待后台刷新；否则清空 `mention_hits` 并置 `mention_searching = true`。
     - 弹窗关闭（含 `Esc` 或删除 `@`）时调用 `mention_engine.invalidate_query()`（不主动取消进行中的遍历），清空 `mention_hits`、`mention_selected_path`、`mention_searching`、`mention_walk_scope`。
  3. **更新与保选（`poll_mention_updates`）**：
     - 丢弃 `query_id`、`workspace_root` 或 `target` 不匹配的更新。
     - 若 `update.preserved_cache_fallback` 且当前仍有缓存候选，保留现有候选并置 `mention_searching = false`；否则整体替换为 `update.hits`（≤ 25 条）。
     - 若原 `mention_selected_path` 在新列表中仍存在，调用 `input.select_mention(idx, hits.len())` 定位到该路径；若不存在或不再匹配，清除 `mention_selected_path` 并重置选中项为 0。
     - 用户显式按 `↑`/`↓`/`PageUp`/`PageDown` 或鼠标点选移动选中项时，更新 `mention_selected_path` 为当前新选中项路径。
  4. **渲染与按键（`cards.rs`、`input.rs`、`frame.rs`）**：
     - `cards.rs`：当 `mention_hits.is_empty()` 时，若 `self.mention_searching` 渲染 `"Searching…"`，否则渲染 `"No matching files"`（移除旧 `"no files"` 与 `"file list truncated"` toast）。
     - `input.rs`：在 `handle_mention_key` 中：
       - `n > 0`：`Enter` / `Tab` / `Right` 补全该精确路径。
       - `n == 0 && self.mention_searching`：`Enter` 返回 `None`（保留输入继续等待）。
       - `n == 0 && !self.mention_searching`：`Enter` 落回普通发送分支。
       - `Esc` 关闭补全弹窗并使查询失效，之后按 `Enter` 正常发送。
  5. 在 `crates/tandrio/src/tui/file_mentions/perf_tests.rs` 补充改动后测量测试 `measure_hundred_thousand_paths_async_completion`（复用 Task 1 的同一组 100,000 条合成路径），运行并记录结果。

- [ ] **Step 4: 验证与 100k 性能对比**

  串行运行：
  - `cargo test -p tandrio --lib file_mentions:: --message-format short`
  - `cargo test -p tandrio --lib tui::app::tests::composer --message-format short`
  - `cargo test -p tandrio --lib tui::app::tests::session --message-format short`
  - `cargo test -p tandrio --lib measure_hundred_thousand_paths_async_completion -- --ignored --nocapture`（记录数据到下表与提交说明）
  - `cargo clippy -p tandrio --all-targets --message-format short -- -D warnings`
  - `cargo fmt --check`
  确认全部通过。

- [ ] **Step 5: 提交**

  只暂存 Task 3 所列文件，提交 `feat(tui): integrate async file mention completion with selection retention`。

---

## 测量记录（100,000 合成路径）

| 阶段 | 首次结果时间 | 搜索完成时间 | 输入到重绘 p95 | 索引 > 5,000 哨兵命中 |
| --- | --- | --- | --- | --- |
| 改动前基线（Task 1 Step 1 实测填入） | 7.16 ms（`@` 无匹配；5k 截断 7.30 ms） | 97.81 ms（`sentinel75k` 单次全排；UI 步 `289.02 ms`；5k 截断 `16.22 ms`） | 394.16 ms（100k 同步 UI；5k 截断 `19.65 ms`） | 否（5,000 截断） |
| 改动后实测（Task 3 Step 4 实测填入） | 20.76 ms（UI 首帧非阻塞 `2.32 ms`） | 151.41 ms（`sentinel75k` 后台全量有界 top-25 完成） | 2.32 ms（100k 异步非阻塞 UI） | 是 |
