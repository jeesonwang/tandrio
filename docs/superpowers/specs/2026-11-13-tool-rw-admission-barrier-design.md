# 工具并发读写栅栏、预约排队与父子锁隔离设计

- 日期：2026-11-13
- 状态：Draft（已结合审核意见、父子会话锁隔离要求、取消即外部释放共享读锁修订）
- 范围：`crates/tools/src/file_op_lock.rs`、`crates/tools/src/lib.rs`、`crates/shell/src/session/tool_calls.rs`、`crates/shell/src/subagents/factory.rs`、`crates/shell/src/host.rs`（及相关测试/调用方）

## 1. 背景与问题

在 `parallel-tool-calls` 分支完成“流式提前派发 + 多工具并行执行”之后，对照 Codex 的 `ToolCallRuntime`（`tokio::sync::RwLock<()>` 准入栅栏），Tandrio 当前的并发锁调度仍存在三个明显缺口：

1. **只读工具未纳入 `FileOpLock` 读写栅栏**
   - 在 [tool_calls.rs](file:///Users/wjs/work/ossp/tandrio/.worktrees/parallel-tool-calls/crates/shell/src/session/tool_calls.rs#L259-L273) 中，`read_file`、`grep`、`list_dir` 当前统一映射为 `MutationLockKey::None`。
   - 尽管 `StreamToolDispatcher::push()` 在遇到首个非只读工具后会将后续工具暂存到 `finish_batch`，但进入 `finish_batch` 后，一旦 `write_file("a.rs")` 或 `bash` 被 `tokio::spawn`（此时可能仍在排队或刚启动），循环立即继续 preflight 并 spawn 紧随其后的 `read_file("a.rs")` / `grep` / `list_dir`。
   - 由于只读工具完全不向 [file_op_lock.rs](file:///Users/wjs/work/ossp/tandrio/.worktrees/parallel-tool-calls/crates/tools/src/file_op_lock.rs) 申请锁，同一批次内的以下组合会发生并发读写竞争：
     - `[write_file("a.rs"), read_file("a.rs")]`：`read_file` 可能与写入同时读盘，读到半写/旧内容；
     - `[read_file("a.rs"), write_file("a.rs")]`：`write_file` 可能先于或并发于 `read_file` 改写文件；
     - `[bash("..."), read_file("a.rs")]`、`[write_file("src/new.rs"), list_dir("src")]`：`read_file` / `list_dir` / `grep` 可能在 `bash` 或写操作完成前并发执行。

2. **`tokio::spawn` 之后再入队导致的排队顺序竞态（Spawn-to-Enqueue Race）**
   - 当前在 [tool_calls.rs](file:///Users/wjs/work/ossp/tandrio/.worktrees/parallel-tool-calls/crates/shell/src/session/tool_calls.rs#L1156-L1170) 中，`wait_for_path` / `wait_for_exclusive` 是在 `tokio::spawn` **内部**的 `execute_prepared` 里才被调用的。
   - 即使上层在 `finish_batch` 按槽位顺序 `0, 1, 2...` 依次 spawn，Tokio 调度器并不保证被 spawn 的 task 按 spawn 顺序首次 poll 到达 `lock_inner()`。一旦后续任务先到达 `FileOpLock`，就会在队列中反超前序任务。

3. **父子会话共享 `FileOpLock` 导致父会话工具锁阻塞子会话执行**
   - 在 [host.rs:769-770](file:///Users/wjs/work/ossp/tandrio/.worktrees/parallel-tool-calls/crates/shell/src/host.rs#L769-L770) 与 [factory.rs:313-314](file:///Users/wjs/work/ossp/tandrio/.worktrees/parallel-tool-calls/crates/shell/src/subagents/factory.rs#L313-L314) 中，父会话目前将其 `FileOpLock` 传入 `ChildSessionFactory` 并共享给所有子会话。
   - 将只读工具纳入读写栅栏后，若父子继续共享同一把 `FileOpLock`，父会话执行一个长耗时 `bash`（`Exclusive`）或持锁写文件时，将直接阻塞正在后台运行的子会话的 `read_file` / `grep` / `list_dir` / `write_file` / `bash` 工具调用。
   - 相比之下，在 Codex 中，`ToolCallRuntime` 的 `parallel_execution: Arc<RwLock<()>>` 是按独立会话的每次采样请求创建的，子代理与父会话各自运行在独立的 `Session` 与锁作用域中，父会话的工具调用永远不会阻塞已启动运行的子会话。

### 为什么不在会话内部直接退化为全局 `tokio::sync::RwLock<()>`

- **路径粒度并发优于全局互斥**：Tandrio 已经支持同一会话内不同路径上的并行写入（例如 `[write_file("a.rs"), write_file("b.rs")]`）以及不相交路径上的并发读写（`[write_file("a.rs"), read_file("b.rs")]`）。若直接退化为单一全局 `RwLock<()>`，会把这些安全并行全部打成串行。

因此，本设计选择：
1. **单会话内**在 `FileOpLock` 上引入“路径共享读 + 路径重叠感知 + 同步预约排队（Reserve-Before-Spawn）”，同时具备 Codex 读写栅栏的安全性与 Tandrio 原有的路径级高并发能力；
2. **跨会话**为每个子会话分配独立的 `FileOpLock::new()`（不再跨父子共享），使子会话工具调用完全不会被父会话工具锁阻塞。

---

## 2. 非目标与已知限制（Non-Goals & Known Limitations）

### 非目标
- 不修改流式阶段的提前派发范围：`StreamToolDispatcher::push()` 仍仅对批次头部连续的 `read_file` / `grep` / `list_dir` 做 stream-time early dispatch；`write_file`、`search_replace`、`bash`、MCP 等仍由 `finish_batch` 统一派发。
- 不为 `bash` 解析命令行路径来降级为单文件路径锁：`bash`、`kill_task` 与所有 MCP 工具继续保持 `Exclusive` 独占屏障语义。
- 不将子代理管理、任务读取与会话内状态工具纳入 `FileOpLock`：详见 4.3 节。

### 已知限制
1. **父子/兄弟会话之间不做跨会话文件锁互斥（与 Codex 一致）**
   - 由于父会话与每个子会话各自持有独立的 `FileOpLock`，如果父会话与子会话（或两个并发子会话）同时读写同一个文件，不会在运行时通过 `FileOpLock` 互相阻塞或序列化，需由任务拆分与调用时序避免写冲突。
   - 若父模型在同一批里返回 `[write_file("a.rs"), spawn_subagent("check a.rs")]`，由于 `spawn_subagent` 为 `MutationLockKey::None`，子代理不会等待同批的 `write_file` 完成才创建；需要依赖先行写入结果时，应先完成写工具再派生子代理。
2. **`bash` 后台模式与超时转后台不持续持有独占锁**
   - 当 `bash` 指定 `background: true` 或运行超时自动转为后台任务时，`bash` 工具调用本身已返回并释放 `Exclusive` 锁，后台进程后续对文件系统的写入不再受 `FileOpLock` 约束。
3. **路径归一化仅基于词法组件（`normalize_path`）**
   - `normalize_path` 仅处理 `.`/`..` 与绝对路径拼接，不解析符号链接（symlink），在 macOS APFS 默认大小写不敏感文件系统上也不会将 `A.rs` 与 `a.rs` 规范为同一键。
4. **被取消的只读工具可能残留一个“僵尸”阻塞线程**
   - `read_file` / `list_dir` / `grep` 在 `async fn run` 内部执行同步阻塞 IO（例如 [read_file.rs:75-111](file:///Users/wjs/work/ossp/tandrio/.worktrees/parallel-tool-calls/crates/tools/src/implementations/read_file.rs#L75-L111) 中的 `open_guarded` + `BufReader::lines`）。`JoinHandle::abort()` 只能在下一个 `.await` 点生效，无法打断正阻塞在系统调用（如读无写端的 FIFO、挂起的网络盘）中的线程。
   - 本设计通过 4.4.3 的“取消即外部释放共享读锁”保证锁不会被僵尸线程长期占用；但该阻塞线程本身仍会继续占用一个 Tokio worker 线程直到系统调用返回，其产生的结果会被丢弃（不会写入会话历史）。这一线程占用问题在本改动之前已经存在，不在本设计范围内。

---

## 3. 核心设计概览

整体改造由四部分构成：

1. **`FileOpLock` 扩展三态读写栅栏与组件边界路径重叠判定**：支持 `SharedPath(path)`、`WritePath(path)`、`Exclusive`，公平排队并允许队中无冲突请求并发推进。
2. **两阶段锁获取（Reserve-Before-Spawn）**：将锁获取拆分为同步 `reserve_*`（返回 `PendingFileOpLock`）与异步 `PendingFileOpLock::wait().await`（返回 `FileOpLockGuard`），保证锁排队序严格等于批内槽位顺序，且具备完整的取消/Drop 安全。
3. **`StreamToolDispatcher` / `Coordinator` 精准接线与 `mutating` 修复**：只读工具通过 `SharedPath` 参与读写栅栏，同时显式保持 `Slot::mutating == false`，确保中断/取消时只读任务在排队阶段和执行阶段均可被安全 abort 并自动释放锁；未识别的新增内置工具默认兜底 `Exclusive`。
4. **父子与子代理间 `FileOpLock` 会话级隔离**：`ChildSessionFactory` 为每次创建/重载的子会话生成独立的 `FileOpLock::new()`，确保子会话工具调用完全不被父会话工具锁阻塞。
5. **取消即外部释放共享读锁（`FileOpLockReleaser`）**：只读槽位被取消/丢弃时，由调度方（而非可能卡在同步 IO 中的任务本身）直接释放其已激活的 `SharedPath` 锁，避免一个永不返回的阻塞读永久堵死后续写工具与 `bash`。

---

## 4. 详细设计

### 4.1 `FileOpLock` 锁模型与冲突规则

#### 4.1.1 锁模式（`WaitKind`）

将 [file_op_lock.rs](file:///Users/wjs/work/ossp/tandrio/.worktrees/parallel-tool-calls/crates/tools/src/file_op_lock.rs) 内部的 `WaitKind` 扩展为三种模式：

```rust
enum WaitKind {
    /// 路径/目录子树共享读：与所有读兼容，与路径重叠的写及独占冲突。
    SharedPath(String),
    /// 路径/目录子树写：与路径重叠的读/写、以及独占冲突。
    WritePath(String),
    /// 全局独占：与一切其他锁模式冲突。
    Exclusive,
}
```

> 注：不引入全局 `SharedRead` 变体。`read_file`、`list_dir` 在缺少必选路径参数时本身就会在参数校验阶段立即失败；让此类必然失败的调用等待全部写锁没有收益，直接在 `MutationLockKey` 中映射为 `None`。

#### 4.1.2 路径重叠判定（`paths_overlap`）

`read_file` 针对单个文件，而 `list_dir` 与 `grep` 针对目录或文件并会递归遍历子树（`WalkBuilder` / `rg`）。若仅比较字符串相等，`list_dir("/ws/src")` 与 `write_file("/ws/src/main.rs")` 将无法识别冲突。

因此定义组件边界感知的重叠函数：

```rust
fn paths_overlap(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let pa = std::path::Path::new(a);
    let pb = std::path::Path::new(b);
    pa.starts_with(pb) || pb.starts_with(pa)
}
```

特性验证：
- `paths_overlap("/ws/src", "/ws/src/main.rs") == true`：目录读与子文件写正确串行；
- `paths_overlap("/ws/src", "/ws/src2/main.rs") == false`：`Path::starts_with` 按路径组件比较，不会误判前缀相似的兄弟目录；
- `paths_overlap("/ws/a.rs", "/ws/b.rs") == false`：不同文件读写/写写继续并行。

#### 4.1.3 两两冲突矩阵

对称关系 `WaitKind::conflicts_with(&self, other: &WaitKind) -> bool`：

| 请求 / 持有 | `SharedPath(b)` | `WritePath(b)` | `Exclusive` |
|---|---|---|---|
| **`SharedPath(a)`** | 兼容 | **`paths_overlap(a, b)`** | **冲突** |
| **`WritePath(a)`** | **`paths_overlap(a, b)`** | **`paths_overlap(a, b)`** | **冲突** |
| **`Exclusive`** | **冲突** | **冲突** | **冲突** |

#### 4.1.4 内部状态表示（支持同路径多读并发）

现有 `locked_files: HashMap<String, u64>` 每条路径仅能记录 1 个持有者，无法表示同一路径上的多个并发 `SharedPath`。将其重构为以请求 `id: u64` 为键的集合：

```rust
struct LockInner {
    active_path_readers: HashMap<u64, String>,
    active_writers: HashMap<u64, String>,
    exclusive_owner: Option<u64>,
    wait_queue: VecDeque<QueuedWaiter>,
}
```

- `activate(id, kind)` 与 `deactivate(id, kind)` 按模式插入或移除对应集合；
- `release_id(id)` 统一清理：
  - `wait_queue.retain(|w| w.id != id)`
  - `active_path_readers.remove(&id)`
  - `active_writers.remove(&id)`
  - 若 `exclusive_owner == Some(id)` 则置 `None`
  - 调用 `process_queue()`。

#### 4.1.5 准入与队列唤醒规则（防止写饥饿与读-写-读乱序）

1. **新请求预约（`reserve_kind(kind)`）**：
   - 检查是否需要等待：
     `needs_wait = inner.conflicts_with_active(&kind) || inner.wait_queue.iter().any(|w| w.kind.conflicts_with(&kind))`
   - 若 `needs_wait == false`：直接 `inner.activate(id, &kind)`，返回已持有状态。
   - 若 `needs_wait == true`：创建 `(tx, rx)` 并 `wait_queue.push_back(...)`。
   - **关键约束**：若队列中已有等待的 `WritePath("a")` 或 `Exclusive`，后续到来的 `SharedPath("a")` 必须入队排在其后，既防止写者饥饿，也保证 `[read("a"), write("a"), read("a")]` 后读不会绕过写者读取旧内容；而此时到来的 `SharedPath("b")` 或 `WritePath("b")` 与队列中在途项均无冲突，可直接获准立即执行。

2. **释放时唤醒（`process_queue()`）**：
   - 从队列索引 `i = 0` 开始向后扫描：
     - 若 `self.exclusive_owner.is_some()`，直接 `break`；
     - 检查 `cand = &self.wait_queue[i]`：
       - `blocked_by_active = self.conflicts_with_active(&cand.kind)`
       - `blocked_by_ahead = self.wait_queue.range(..i).any(|ahead| ahead.kind.conflicts_with(&cand.kind))`
     - 若被阻塞：
       - 若 `matches!(cand.kind, WaitKind::Exclusive)`，后续任何请求均不可越过该独占屏障，直接 `break`；
       - 否则 `i += 1`，继续检查后续等待者（允许不冲突的其他路径请求越过局部阻塞项并发推进）；
     - 若未被阻塞：
       - `let waiter = self.wait_queue.remove(i)`；
       - `self.activate(waiter.id, &waiter.kind)`；
       - 发送 `waiter.tx.send(())`；
       - 若发送失败，立即 `self.deactivate(waiter.id, &waiter.kind)` 并重置 `i = 0` 重扫（队列严格缩短，必终止）。**该分支是纯防御性代码，在当前不变式下不可达**：`PendingFileOpLock::Queued` 被 drop 时，`WaiterTicket::drop` 会在持有 `LockInner` 互斥锁的情况下先执行 `release_id(id)`，把含 `tx` 的等待项从 `wait_queue` 中移除，因此 `process_queue` 永远不会对已关闭的 `rx` 发送。实现者不应把它当作主路径依赖，也无需为它单独编写测试；
       - 若发送成功，由于 `remove(i)` 使原 `i + 1` 元素前移至 `i`，下一轮继续检查同一索引 `i`。

---

### 4.2 两阶段预约接口与 Drop 取消安全

为消除 `tokio::spawn` 调度顺序引发的入队竞态，在 `FileOpLock` 上引入两阶段接口：

```rust
pub struct PendingFileOpLock {
    // 内部状态：
    // - Ready(Option<FileOpLockGuard>)：预约时已直接获批（或 Unlocked）
    // - Queued { ticket: WaiterTicket, rx: oneshot::Receiver<()> }：已占坑入队，等待唤醒
}

impl FileOpLock {
    pub fn reserve_shared_path(&self, path: &str) -> PendingFileOpLock { ... }
    pub fn reserve_write_path(&self, path: &str) -> PendingFileOpLock { ... }
    pub fn reserve_exclusive(&self) -> PendingFileOpLock { ... }

    // 保留并兼容既有 async API（内部委托给 reserve_*().wait().await）：
    pub async fn wait_for_shared_path(&self, path: &str) -> FileOpLockGuard { ... }
    pub async fn wait_for_path(&self, path: &str) -> FileOpLockGuard { ... }
    pub async fn wait_for_exclusive(&self) -> FileOpLockGuard { ... }
}

impl PendingFileOpLock {
    pub async fn wait(self) -> FileOpLockGuard { ... }

    /// 获取一个可在任务之外释放本请求“已激活持有状态”的句柄（见 4.4.3）。
    pub fn releaser(&self) -> FileOpLockReleaser { ... }

    #[cfg(test)]
    pub(crate) fn is_ready(&self) -> bool { ... }
}

#[derive(Clone)]
pub struct FileOpLockReleaser {
    // manager: Arc<Mutex<LockInner>>, id: u64
}

impl FileOpLockReleaser {
    /// 若该 id 当前处于激活持有状态（active_path_readers / active_writers / exclusive_owner），
    /// 则将其移除并仅在确实移除后调用 process_queue()；若仍在 wait_queue 中排队或已释放，则为 no-op。
    pub fn release_if_active(&self) { ... }
}
```

并在 `crates/tools/src/lib.rs` 中补充导出 `PendingFileOpLock` 与 `FileOpLockReleaser`。

**`FileOpLockReleaser` 不变式**：
- 请求 `id` 由单调递增计数器分配、永不复用，因此 `release_if_active` 之后该请求的 `FileOpLockGuard` / `WaiterTicket` 再 drop 时执行的 `release_id(id)` 是幂等 no-op，不会误释放其他请求。
- `release_if_active` **刻意不移除排队中的等待项**：若移除，会关闭其 `tx`，使仍在 `rx.await` 的任务命中 `unreachable!` 而 panic。排队中的任务停在 `.await` 点上，`abort()` 能立即生效并通过 `WaiterTicket::drop` 自行出队，无需外部释放。

**向后兼容语义变化说明**：
- `wait_for_path(&self, path: &str)` 签名保持完全不变，委托给 `self.reserve_write_path(path).wait().await`。其语义从原有的“仅路径字符串完全相等时冲突”统一升级为 `paths_overlap` 目录/子树组件边界重叠冲突（例如 `wait_for_path("/ws/src")` 也会与 `wait_for_path("/ws/src/a.rs")` 串行）。

**`PendingFileOpLock::wait()` 失败契约与 Cancel / Drop 安全性**：
- `PendingFileOpLock::Queued` 内部直接持有 `WaiterTicket`；`PendingFileOpLock::Ready` 内部直接持有 `FileOpLockGuard`。
- 在内部不变式下，只有 `WaiterTicket::drop`（对应 `release_id(id)`）会主动移除尚未激活的等待者，而 `process_queue` 只会在唤醒之前持有或发送 `tx`，因此 `rx.await` 不可能由正常路径导致发送端提前关闭；若 `rx.await` 返回 `Err`，在代码中显式写为 `unreachable!("PendingFileOpLock waiter dropped before activation")`。
- 若调用方完成了 `reserve_*()`（在 `tokio::spawn` 之前），但 spawned task 在 `pending.wait().await` 之前或等待过程中被 `abort()` / `cancel` 取消并 drop：
  - `Ready` 分支 drop `FileOpLockGuard` -> 调用 `release_id(id)` -> 触发 `process_queue()`；
  - `Queued` 分支 drop `WaiterTicket` -> 调用 `release_id(id)` -> 同时移除 `wait_queue` 条目与可能刚被 `process_queue()` 激活的持有状态 -> 触发 `process_queue()`。
- **不变量**：一旦 `reserve_*()` 返回，无论异步任务是否被 poll、何时被 abort，都不可能造成锁泄漏或后续队列饿死。

---

### 4.3 `MutationLockKey` 全工具分类表

在 [tool_calls.rs](file:///Users/wjs/work/ossp/tandrio/.worktrees/parallel-tool-calls/crates/shell/src/session/tool_calls.rs) 中将 `MutationLockKey` 扩展为：

```rust
#[derive(Debug, PartialEq, Eq)]
enum MutationLockKey {
    None,
    SharedPath(String),
    WritePath(String),
    Exclusive,
}

impl MutationLockKey {
    fn is_mutating(&self) -> bool {
        matches!(self, Self::WritePath(_) | Self::Exclusive)
    }
}
```

全量工具映射规则（与各自工具的参数名严格对齐，且采用**未知内置工具默认 `Exclusive`**的安全闭环）：

| 来源 / 工具 ID | 提取路径参数 | 归一化后锁定键 | 缺失路径回退 | `is_mutating()` | 说明 |
|---|---|---|---|---|---|
| `read_file` | `target_file` | `SharedPath(p)` | `None` | `false` | 与 `ReadFileArgs::target_file` 一致；缺参时校验必报错，无需拿锁 |
| `list_dir` | `target_directory` | `SharedPath(p)` | `None` | `false` | 与 `ListDirArgs::target_directory` 一致；缺参时校验必报错 |
| `grep` | `path` (`Option`) | `SharedPath(p)` | `SharedPath(norm_cwd)` | `false` | 与 [grep.rs](file:///Users/wjs/work/ossp/tandrio/.worktrees/parallel-tool-calls/crates/tools/src/implementations/grep.rs#L150-L153) 一致，省略或空字符串默认扫描 `cwd` |
| `write_file` | `path` | `WritePath(p)` | `Exclusive` | `true` | 与 `write_file`、`rules::accesses_for` 一致 |
| `search_replace` | `file_path`, `path` | `WritePath(p)` | `Exclusive` | `true` | 保留既有 `lock_path_key` 兼容 `"file_path"` / `"path"` |
| `todo_write` | - | `None` | - | 特殊(`ordered_todo`) | 由 `finish_batch` 逐个 `wait_for_slot` 串行执行并保证 `generation` 单调 |
| `load_skill` | - | `None` | - | `false` | 内存技能目录只读 |
| `get_task_output` | - | `None` | - | `false` | 内存后台任务输出缓冲只读 |
| `spawn_subagent`, `send_subagent_message`, `wait_subagent`, `interrupt_subagent`, `list_subagents` | - | `None` | - | `false` | 子代理管理/等待工具；不得占用本会话 `FileOpLock`，避免同批 `wait_subagent` 阻塞或序列化其他父工具 |
| `bash`, `kill_task`, 其他未知内置工具 | - | `Exclusive` | - | `true` | 任意命令/进程及未来新增未登记工具默认独占屏障，防止漏加锁 |
| `ToolOrigin::Mcp { .. }` | - | `Exclusive` | - | `true` | 外部状态不可预测，维持独占屏障 |

说明：
- 所有路径均经由 `normalize_path(resolve_path(cwd, raw)).to_string_lossy().into_owned()` 转换，与当前 `lock_path_key` 逻辑一致；对于空字符串路径（如 `target_file: ""`），在提取时视作缺失。
- 与 [rules.rs:779-786](file:///Users/wjs/work/ossp/tandrio/.worktrees/parallel-tool-calls/crates/tools/src/rules.rs#L779-L786) 的 `accesses_for` 差异说明：`accesses_for` 对 `search_replace` 仅检查 `"file_path"`；锁提取保留检查 `&["file_path", "path"]` 属于比策略检查更保守的兼容性处理（二者不冲突）。

---

### 4.4 `StreamToolDispatcher` 与 `Coordinator` 接线

#### 4.4.1 同步预约再 Spawn（消除乱序竞态）

新增辅助函数 `reserve_mutation_lock(lock: &FileOpLock, key: &MutationLockKey) -> Option<PendingFileOpLock>`：
- `None` -> `None`
- `SharedPath(p)` -> `Some(lock.reserve_shared_path(p))`
- `WritePath(p)` -> `Some(lock.reserve_write_path(p))`
- `Exclusive` -> `Some(lock.reserve_exclusive())`

两个 spawn 入口同步改造：
1. **Early Worker（`StreamToolDispatcher::new`）**：
   在收到 `Preflight::Run(prepared)` 后、`tokio::spawn` **之前**，同步调用：
   `let pending_lock = reserve_mutation_lock(worker_ctx.bridge.file_op_lock(), &prepared.lock_key);`
   并将 `pending_lock` move 进 `execute_prepared(ctx_task, *prepared, pending_lock, cancel_task, tools)`。
2. **`finish_batch` 循环**：
   在收到 `Preflight::Run(prepared)` 后、`tokio::spawn` **之前**，同步调用：
   `let pending_lock = reserve_mutation_lock(self.ctx.bridge.file_op_lock(), &prepared.lock_key);`
   并将 `pending_lock` move 进 `execute_prepared`。

`execute_prepared` 内部不再调用 `wait_for_path` / `wait_for_exclusive`，改为等待已预约的 `pending_lock`：

```rust
let _lock = match pending_lock {
    Some(pending) => tokio::select! {
        _ = cancel.cancelled() => return cancelled_execution(&name, &prepared.origin, &prepared.args),
        guard = pending.wait() => Some(guard),
    },
    None => None,
};
```

#### 4.4.2 关键边界修正：`Slot::mutating` 判定

当前 `tool_calls.rs` 在 `finish_batch` 中写成：
```rust
let ordered_todo = prepared.call.name == "todo_write";
let mutating = ordered_todo || !matches!(prepared.lock_key, MutationLockKey::None);
```
`Coordinator::harvest_or_cancel` 依赖 `slot.mutating` 决定在取消/强停时是等待任务自然收尾（`mutating == true`）还是直接 `handle.abort()`（`mutating == false`）。

若只读工具改为 `SharedPath` 后沿用 `!matches!(..., None)`，会导致 `read_file`、`grep`、`list_dir` 被误标为 `mutating = true`，从而在用户按下 `Ctrl+C` 或批次取消时拒绝 `abort()`，转而 `handle.await` 等待正在执行的慢读操作（如读取 FIFO / 大型搜索）自然结束，导致整个批次卡住。

因此提取纯函数：
```rust
fn is_mutating_slot(tool_name: &str, lock_key: &MutationLockKey) -> bool {
    tool_name == "todo_write" || lock_key.is_mutating()
}
```
在 `finish_batch` 中统一写成：
```rust
let ordered_todo = prepared.call.name == "todo_write";
let mutating = is_mutating_slot(&prepared.call.name, &prepared.lock_key);
```
同时在 `EarlyState::Running` 分支保持 `coord.slots[index].mutating = false`（因为 `is_early_eligible` 仅包含 `read_file`、`grep`、`list_dir`）。

`is_mutating_slot` 修正只保证**批次**能及时返回（`harvest_or_cancel` 走 `abort()` + `biased` 的 `ready(())` 分支，不再 `await` 句柄），但并不保证锁被释放：见 4.4.3。

#### 4.4.3 取消即外部释放共享读锁（`FileOpLockReleaser` 接线）

**问题**：只读工具的 IO 是同步阻塞的。`abort()` 之后，如果任务正卡在系统调用里，`execute_prepared` 的 future 不会被 drop，`_lock: FileOpLockGuard` 也就不会释放。在本改动之前只读工具不拿锁，没有影响；本改动之后，一个永不返回的 `read_file(fifo)` 会永久占住 `SharedPath(fifo)`，后续同路径/父目录的写工具以及**所有 `bash`（`Exclusive`）**都会被无限期阻塞。

**为什么外部释放是安全的**：被取消的只读调用其结果一定会被丢弃（槽位已被标记为 cancelled，`finish_once` 保证后到的 completion 被忽略），即使僵尸线程在锁释放后读到写了一半的内容，也不会进入会话历史。写类工具（`WritePath` / `Exclusive`）**绝不**做外部释放，仍保持“等待自然收尾”的语义。

**接线规则**（只对 `!is_mutating_slot(..)` 且 `pending_lock.is_some()` 的槽位，即 `SharedPath` 槽位生效）：

1. **spawn 时记录 releaser**：在 `reserve_mutation_lock` 之后、`tokio::spawn` 之前，仅当 `!mutating` 时取 `let lock_releaser = pending_lock.as_ref().map(PendingFileOpLock::releaser);`，与 `JoinHandle` 一同交由句柄持有方保存：
   - `Slot` 新增字段 `lock_releaser: Option<FileOpLockReleaser>`；
   - `EarlyState::Running(handle)` 改为 `EarlyState::Running { handle, lock_releaser: Option<FileOpLockReleaser> }`，在 `finish_batch` 把早派发任务并入 `Coordinator` 槽位时一并转移到 `coord.slots[index].lock_releaser`；
   - `running_handles: Vec<AbortHandle>` 改为 `Vec<(AbortHandle, Option<FileOpLockReleaser>)>`。
2. **所有 abort 点在 abort 之后释放**：
   - `Coordinator::harvest_or_cancel` 的非 mutating 分支：`handle.abort()` 后进入 `biased` select；若 `joined` 分支命中（任务已自行结束，guard 已正常 drop），不做额外操作；若命中 `ready(())` 分支，**先** `finish_once(index, cancelled)` 把槽位标记为已结束，**再** `lock_releaser.take().map(|r| r.release_if_active())`。顺序保证：锁一旦被外部释放，该槽位的任何后续真实结果都不会被采纳。
   - `StreamToolDispatcher::abort_discard`：对每个 `(abort_handle, lock_releaser)` 先 `abort()` 再 `release_if_active()`（该路径丢弃全部结果）。
   - `finish_batch` 中“早派发但不在 `final_calls` 中”的 `EarlyState::Running { handle, lock_releaser }`：`abort()` 后 `release_if_active()`（该调用被模型撤回，结果丢弃）。
   - `impl Drop for Slot`：`abort()` 后对残留 `lock_releaser` 调 `release_if_active()`（正常结束时 id 早已释放，为 no-op）。
3. **排队中的读不受影响**：若任务仍在 `pending.wait()` 上排队，`release_if_active` 为 no-op，`abort()` 会在该 `.await` 点立即生效并由 `WaiterTicket::drop` 出队。

---

### 4.5 子会话 `FileOpLock` 隔离（对齐 Codex，消除父子阻塞）

为了让子会话工具调用**完全不会被父会话的工具锁阻塞**，彻底取消父子会话及兄弟子会话之间对 `FileOpLock` 的共享：

1. **`ChildSessionFactory` 与 `host.rs`**：
   - 修改 [factory.rs](file:///Users/wjs/work/ossp/tandrio/.worktrees/parallel-tool-calls/crates/shell/src/subagents/factory.rs)：移除 `ChildSessionFactory` 的 `file_op_lock` 字段以及 `ChildSessionFactory::new` 的 `file_op_lock` 参数；在 `ChildSessionFactory::start` 调用 `load_child_chat` 时，固定传入 `FileOpLock::new()`，确保无论是新创建（`create`）还是重载（`reload`）的子会话，都持有自己完全独立的 `FileOpLock`。
   - 更新 [host.rs:769-770](file:///Users/wjs/work/ossp/tandrio/.worktrees/parallel-tool-calls/crates/shell/src/host.rs#L769-L770) 及测试中的 `ChildSessionFactory::new` 调用处（`manager_tests.rs`、`changes.rs`、`tests/subagents.rs`）。
   - [manager.rs:82-84](file:///Users/wjs/work/ossp/tandrio/.worktrees/parallel-tool-calls/crates/shell/src/subagents/manager.rs#L82-L84) 中的 `handle.file_op_lock().ok_or_else(...)` 保留作为对父会话 `ToolBridge` 已初始化的校验，不再用于传递给子会话。
   - [crates/tools/src/bridge.rs](file:///Users/wjs/work/ossp/tandrio/.worktrees/parallel-tool-calls/crates/tools/src/bridge.rs) 的 `ToolBridge::with_file_op_lock` 及其单元测试（`crates/tools/tests/subagents.rs:404-420`）继续保留不变，以保证通过 `SessionWiring::with_file_op_lock` 为单会话注入锁的测试能力正常。
2. **隔离效果验证**：
   - 更新 `crates/shell/tests/subagents.rs` 中的 `child_slots_and_extensions_are_isolated`：从断言 `ptr_eq` 改为断言 `!FileOpLock::ptr_eq(&lock, &empty_child.file_op_lock().unwrap())` 以及兄弟子会话锁也不相等；
   - 新增测试 `child_tools_are_not_blocked_by_parent_tool_lock`：父会话持有 `wait_for_exclusive()` 锁期间，子会话的 `FileOpLock` 仍可在 100ms 内获取独占锁与路径锁（详见 6.3）。

---

## 5. 并发与边界行为分析

### 5.1 权限审批（`AwaitingPermission`）与预约时机

- `reserve_mutation_lock` 发生在 `preflight_one` 返回 `PermissionDecision::Allow` **之后**。
- 当槽位 `i` 阻塞在用户权限弹窗（`AwaitingPermission`）时，槽位 `i` 尚未入队占坑，因此之前已经进入执行的并发任务不会被阻塞，且在用户拒绝或取消时完全不需要解约。
- 由于 `finish_batch` 中 `preflight_one` 按槽位顺序 `0, 1, ...` 推进（且 `Early` 阶段必定在 `finish_batch` 前由 `worker_handle.await` 完结并完成预约），一旦槽位 `i` 获批并完成 `reserve_mutation_lock`，它在队列中的位置必然严格早于槽位 `i + 1`，不存在审批完成后的乱序插队。

### 5.2 典型混合序列推演（单会话内）

| 模型同一轮次返回序列 | 执行时序 |
|---|---|
| `[read("a"), read("a"), grep("src"), list_dir("tests")]` | 全部兼容，立即并发执行 |
| `[read("a"), write("a"), read("a")]` | 读1先执行 -> 写等待读1 -> 读2排在写之后读取新内容（不绕过写） |
| `[write("a"), read("b"), write("c")]` | 路径互不重叠，三者全部并发执行 |
| `[write("src/a.rs"), list_dir("src"), read("tests/t.rs")]` | `list_dir("src")` 因前缀重叠等待 `write("src/a.rs")`；`read("tests/t.rs")` 不等待，直接并发 |
| `[read("a"), bash, read("a"), write("b")]` | 读1执行 -> `bash` 等待读1并独占执行 -> `bash` 完成后 `read("a")` 与 `write("b")` 并发执行 |
| `[write("a"), write("a"), read("b")]` | 第二个 `write("a")` 在队首等待第一个 `write("a")`；`read("b")` 无冲突，可越过等待队列直接与第一个 `write("a")` 并发 |
| `[bash, todo_write, read("a")]` | `bash` 预约 `Exclusive` 并 spawn；`todo_write` 为 `None` 与 `bash` 并发并在该槽位通过 `wait_for_slot` 等待其自身完成；随后 `read("a")` 预约 `SharedPath("a")` 并排在未释放的 `bash` 之后 |
| 父会话持有 `bash` / `Exclusive` 时子会话执行 `[write("a"), read("a")]` | 子会话使用自身独立的 `FileOpLock`，**完全不被父会话的 `bash` 阻塞**；同时子会话内部的 `write("a")` 与 `read("a")` 仍按自身锁顺序严格串行 |

---

## 6. 测试与验证计划

### 6.1 `crates/tools/src/file_op_lock.rs` 单元测试

新增并验证以下单测（使用 `#[cfg(test)] PendingFileOpLock::is_ready()` 做确定性排队断言，避免脆弱的固定时间 sleep 竞争）：
1. `shared_reads_run_concurrently`：多个同路径 `SharedPath("a.rs")` 与包含嵌套路径的 `SharedPath("src")` 同时持有锁、并发执行。
2. `shared_read_waits_behind_queued_writer_for_same_path`：活跃读1 -> 排队写2（`!p_write.is_ready()`）-> 后续读3（`!p_read2.is_ready()`）必须排在写2之后，释放读1后严格按 `writer -> reader2` 获锁。
3. `disjoint_shared_read_and_write_run_concurrently_and_bypass_blocked_writer`：活跃写 `"a.rs"` + 排队写 `"a.rs"` 时，后续 `SharedPath("b.rs")` 与 `WritePath("c.rs")` `is_ready() == true` 并可立即完成。
4. `directory_read_conflicts_with_nested_write_not_sibling_prefix`：`SharedPath("/ws/src")` 与 `WritePath("/ws/src/main.rs")` 串行（`!p_nested.is_ready()`），与 `WritePath("/ws/src2/main.rs")` 并发（立即通过）。
5. `exclusive_acts_as_admission_barrier_around_reads_and_writes`：`[SharedPath("a.rs"), SharedPath("b.rs"), Exclusive, SharedPath("b.rs"), WritePath("c.rs")]` 按阶段栅栏推进。
6. `reserve_preserves_fifo_order_regardless_of_wait_poll_order`：先 `reserve` 后 `.wait()` 的任务即便晚 poll，仍先于后 `reserve` 先 `.wait()` 的任务拿到锁。
7. `dropping_pending_lock_without_waiting_unblocks_queue`：`reserve` 入队后未 `.wait()` 即被 drop（以及刚被唤醒但未 `.wait()` 即 drop，和立即就绪 `PendingFileOpLock` 未 `.wait()` 即 drop），后续等待者能立即被唤醒，无锁泄漏。
8. `releaser_releases_active_holder_and_late_guard_drop_is_noop`：持有 `SharedPath("a.rs")` 的 guard `g`（先取 `r = pending.releaser()` 再 `.wait()`），排队 `WritePath("a.rs")` 的 `w1` 与 `w2`；`r.release_if_active()` 后 `w1` 在 100ms 内获锁；随后 drop `g`，断言 `w2` 仍被 `w1` 阻塞（证明晚到的 `release_id` 未误释放 `w1`）。
9. `releaser_is_noop_for_queued_waiter`：持有 `WritePath("a.rs")`，排队 `p = reserve_shared_path("a.rs")`，调用 `p.releaser().release_if_active()`；释放持有者后 `p.wait()` 在 100ms 内正常获锁（不 panic、不丢失排队位置）。

### 6.2 `crates/shell/src/session/tool_calls.rs` 测试

新增并验证以下测试：
1. `mutation_lock_key_maps_all_tools_accurately`：
   - 覆盖 `read_file`（有/缺参数）、`list_dir`（有/缺参数）、`grep`（带 `path` / 省略 `path` / 空 `path`）、`write_file`、`search_replace`（`file_path` 与 `path`）、`bash`、`kill_task`、MCP、`todo_write`、`load_skill`、`get_task_output`、5 个 subagent 工具及未登记内置工具兜底 `Exclusive`。
   - 遍历 `ToolBridge::mvp().tool_definitions()`（仅含 9 个核心工具：`read_file`、`list_dir`、`grep`、`write_file`、`search_replace`、`bash`、`get_task_output`、`kill_task`、`todo_write`），并补充一份显式名单覆盖不在 `mvp()` 中、由其他路径注册的工具（`register_subagents` 注册的 5 个子代理工具、技能目录注册的 `load_skill`），断言它们都命中表中显式分类而非落入 `_ => Exclusive` 兜底。
   - 该测试的定位：未登记工具默认 `Exclusive` 在**安全**上已经闭环；此测试防的是**性能回退**——即本应 `None` / `SharedPath` 的工具被误判为独占屏障而丢掉并发。
   - 断言纯函数 `is_mutating_slot` 对所有分类的返回值。
2. 批次并发与栅栏集成测试：
   - `same_path_write_then_read_serializes_in_slot_order`：`[write_file("a.txt"), read_file("a.txt")]` 多次压力循环下，`read_file` 始终读到新内容。
   - `read_write_read_same_path_observes_sequential_versions`：`[read_file("a.txt"), write_file("a.txt"), read_file("a.txt")]` 读1为 `"V1"`、读2为 `"V2"`。
   - `disjoint_write_and_read_run_concurrently`：通过返回 `SessionEventReceiver` 的测试上下文辅助函数，外部持有 `"a.txt"` 的写锁并后台执行 `[write_file("a.txt", "A"), read_file("b.txt")]`，验证在释放外部 `"a.txt"` 锁之前即收到 `"c2"` 的 `SessionEvent::ToolFinished`。
   - `bash_serializes_subsequent_read_file`：`[bash("sleep 0.08 && printf AFTER_BASH > a.txt"), read_file("a.txt")]` 中 `read_file` 必定读到 `"AFTER_BASH"`。
3. 取消清理测试：
   - `cancel_queued_read_file_releases_lock`：排队等待外部写锁的 `read_file` 在批次取消时立即终止，释放外部写锁后队列无残留读锁。
   - `cancel_inflight_read_file_aborts_promptly_and_releases_lock`（`#[cfg(unix)]`，**必须** `#[tokio::test(flavor = "multi_thread", worker_threads = 4)]`：阻塞读会占住一个 worker 线程，单线程运行时下整个测试会卡死；与既有 FIFO 测试一致）：让 `read_file` 已持 `SharedPath(fifo)` 锁并阻塞在 FIFO 的 `open` 上（以 `SessionEvent::ToolStarted` 为信号——该事件在拿锁之后发出）时触发 `cancel.cancel()`，验证：
     1. 批次在 500ms 内返回（证明 `is_mutating_slot` 修正生效，没有 `await` 阻塞句柄）；
     2. **在调用 `unblock_fifo` 之前**，`wait_for_path(&norm_fifo)` 即可在 200ms 内获锁（证明 4.4.3 的外部释放生效，锁没有被僵尸线程占住）；
     3. 最后调用 `unblock_fifo` 让僵尸线程退出，作为测试清理。
   - `stream_dispatcher_abort_discard_releases_inflight_read_lock`（`#[cfg(unix)]`，`multi_thread`）：覆盖早派发路径——`StreamToolDispatcher::push(read_file(fifo))` 后等待 `ToolStarted`，调用 `abort_discard()`；断言在 `unblock_fifo` 之前 `wait_for_path(&norm_fifo)` 在 200ms 内获锁，然后 `unblock_fifo` 清理。

### 6.3 `crates/shell/tests/subagents.rs` 测试

1. 更新 `child_slots_and_extensions_are_isolated`：断言父子及兄弟子会话的 `FileOpLock` 彼此独立（`!FileOpLock::ptr_eq`）。
2. 新增 `child_tools_are_not_blocked_by_parent_tool_lock`（锁层面的确定性测试，不依赖脚本化模型驱动子会话）：父会话持有 `parent.file_op_lock().wait_for_exclusive()` 的 guard 期间，通过 `ChildSessionFactory` 创建子会话，断言 `child.file_op_lock().wait_for_exclusive()` 与 `wait_for_path(..)` 均在 100ms 内获锁。由于调度器只通过 `ctx.bridge.file_op_lock()` 拿锁，而子会话的 `ctx.bridge` 正是 `load_child_chat` 构造的子 `ToolBridge`，锁层面不阻塞即等价于子会话工具不被父锁阻塞。

### 6.4 回归命令

执行目标包单测与集成测试（使用 `--offline` 与主仓库共享 `CARGO_TARGET_DIR`）：
- `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools --offline file_op_lock`
- `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools --offline --lib`
- `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools --offline --test subagents`
- `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell --offline tool_calls::tests`
- `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell --offline --test subagents`
- `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell --offline turn_loop`（注：涉及 `wiremock` 监听本地端口的用例需在允许 loopback bind 的环境下运行）
