# Tandrio 后台任务生命周期与通知设计

日期：2026-11-14（2026-11-15 审校修订）

状态：已定稿，已有[实施计划](../plans/2026-11-15-background-task-lifecycle.md)。第 10 节的 `/tasks` 和 `Ctrl+B` 已交付，任务面板支持按所属会话列出任务、读取日志和停止任务。本文保留设计时的背景、默认值与阶段边界。

范围：本地 Bash 后台任务的启动、转后台、输出、完成事件、模型和用户通知、取消、会话结束与恢复、工作区并发，以及任务管理界面。子代理沿用自身会话边界；ACP 对接以现有运行时事件为接口，不在本文新增 ACP 协议。

源码基线：Tandrio `b10a6cec249d`；对照的 grok-build `2bdd1d6a6369`。本文以 Tandrio 的产品语义为准，Grok 仅作为任务通知、日志和生命周期处理的参考。

## 1. 背景与目标

Tandrio 已支持 `bash` 的 `background=true` 和 `block_until_ms`、后台任务 ID、`get_task_output`、`kill_task`、输出增量、运行中列表和会话关闭时的进程清理。上下文压缩也会把部分任务状态带回模型。

当前缺口是生命周期没有形成闭环：

1. 后台 Bash 返回任务 ID 时产生的 `ToolFinished` 表示工具调用结束，不表示进程已经退出。任务真正完成后，运行列表会更新，但没有单独的完成事件主动通知用户和模型。
2. 主 shell 退出后仍无界等待 stdout／stderr EOF。后代继承管道时，已有的命令 deadline 可能不再约束这段等待。使用实际 `BashTool` 的定向复现中，`sleep 1.2 &` 配置 100ms 前台超时，却约 1.2 秒后返回成功。
3. 立即后台（`block_until_ms=0`）过去默认无任务超时，一旦后台命令死锁就会永久占住 1 个活跃槽位；而 `block_until_ms>0` 转后台后却继承启动时的前台默认 120 秒 deadline，两者容易混淆且缺乏统一的后台总运行上限（如 Grok 的 10 小时后台上限 `BACKGROUND_MAX_RUNTIME`）。
4. 输出主要是有限的内存头尾快照；增量是尽力发送，长日志的中间部分不能可靠找回。
5. 任务元数据、停止原因、通知去重、历史分支和恢复语义不足；后台进程释放工具锁后仍可能写工作区；此外 `SessionHandle` 在等待 `oneshot` 回执时缺乏默认超时，若对端既不回复也不关闭通道会导致调用方永久挂起。

目标是让一次后台命令从启动到终止都可识别、可查询、可停止，并在适当时机让用户和模型知道结果。保留长任务与后续工作的并发能力，不靠周期性让模型轮询维持流程。

### 交付范围与顺序

本文描述完整目标，分两阶段实施；阶段是依赖顺序，不把第二阶段的体验写成第一阶段已经完成。

| 阶段 | 交付 |
| --- | --- |
| 第一阶段：生命周期可靠性 | 统一任务状态与完成事件、通知及去重、管道收尾、超时语义、有限日志与读取、恢复和取消、回退及工作区边界、非交互模式清理 |
| 第二阶段：用户管理 | 任务面板、用户直接查看／停止任务、前台 Bash 的 `Ctrl+B` 转后台及其按键冲突处理 |

第一阶段的验收不依赖任务面板或 `Ctrl+B`；只有两阶段均完成，才能声称本文的全部目标已交付。

### 非目标与边界

- 不增加 PTY、交互式 stdin、全屏终端或进程脱离 Tandrio 后继续存活的承诺。
- 不实现通用作业调度、跨机器任务迁移或重启后接管旧进程；不会重启用户的命令。
- 不复制 grok-build 的全部工具集、传输协议、桌面通知或 hook。
- 不把任意 Bash 文件写入纳入 `FileOpLock` 的隔离保证；也不承诺监控或撤销 shell 的所有文件变更。
- 不改变 `/rewind` 现有的产品语义：它回退会话历史，不恢复工作区文件。
- 不在未协商能力时向 ACP 客户端发送私有事件；未落地的 ACP 设计不作为本次依赖。

## 2. 方案选择

| 方案 | 行为与取舍 |
| --- | --- |
| A. 仅在现有 waiter 结束时发一条界面通知 | 改动小，但管道悬挂会阻止通知，模型唤醒、日志丢失及取消竞态仍无合同。 |
| B. 沿用会话 actor 与工具体系，建立任务生命周期、完成事件和受控交付（采用） | 复用现有 `TaskRegistry`、会话队列和工具结果；需要协调进程、持久化与事件顺序，但能够覆盖已确认的问题。 |
| C. 引入独立常驻任务服务，由其跨会话／进程托管命令 | 可以进一步支持跨进程接管，但会引入服务生命周期和协议，不符合当前需求。 |

选择 B。下文的结构和行为是在方案 B 基础上结合代码库审校后确定的完整实现设计与约束。

## 3. 架构与不变量

```text
bash / 用户转后台
       │
       ▼
会话内任务管理：ID、进程所有权、输出与状态
       │
       ├── 已提交的启动／结束事件 ──► 会话事件 ──► TUI / headless
       │
       ├── 当前输出预览 + 有界日志 ──► get_task_output / 任务面板
       │
       └── 完成待交付集合 ──► SessionActor 串行准入 ──► 系统提醒 / 自动唤醒
```

- 一个任务属于启动它的逻辑会话；任务 ID、工具调用 ID、所属会话和启动它的历史分支分别记录，不能拿工具调用 ID 冒充任务 ID。子会话的任务由子会话负责，不能误唤醒或终止父／兄弟会话的任务。
- 任务 ID 在可观察到的启动结果或完成事件之前分配并登记。启动失败不留下伪造的运行中任务。**极快命令及并发管道顺序不变量**：`ToolOutputDelta` 转发泵必须在工具执行前就绪并在后台登记前保留所有权，避免尾部输出在返回前被提前丢弃；且任何已登记任务均须保证 `TaskStarted` 先于该任务的 `TaskCompleted` 提交至会话事件流，即使进程在 `bash` 工具结果落盘前已经退出，也不能丢失关联或倒置事件顺序。
- 运行状态、终止原因和完成事件只有一个权威来源。自然退出、显式停止、超时、会话关闭的竞态只能由唯一的终态收敛点提交一次终态转换；状态不能从终态退回运行中，禁止在未到达信号/退出确认边界前预先覆盖终态。
- 会话事件的 `TaskStarted`／`TaskCompleted` 与 `ToolStarted`／`ToolFinished` 独立。`ToolFinished` 保留现有含义；不得把它当作后台进程完成。
- 用户可见完成事件与模型提醒分别消费。同一任务在一个存活会话内，完成状态只发布一次；模型的结果交付最多提交一次。跨进程崩溃、远端模型请求超时的外部处理次数不承诺 exactly-once。
- 进程所有权、日志和通知互不依赖 TUI 是否订阅；没有界面消费者不能阻塞终止、回收或模型任务队列。

## 4. 任务状态和生命周期

### 4.1 记录

`TaskRegistry` 的任务记录增加以下概念；具体 Rust 类型名可由实现者调整：

- `task_id`、`tool_call_id`、`owner_session_id`、启动时的 turn／历史归属、命令、可选描述、启动 cwd。
- 启动／结束时间；运行态和最终终止原因：`Exited(code)`、`Signaled(signal)`、`TimedOut`、`UserStopped`、`ModelStopped`、`SessionClosed`、`InterruptedOnRestart`、`WaitError`。无法确定原因时用明确的未知状态，不伪造退出码。
- 输出快照、总输出字节、日志可用性与截断／丢失原因；发生管道收尾超时或后代进程无法确认清理时单独标记。
- 完成结果对模型的交付状态，以及该任务是否仍属于当前可见历史分支。

状态在概念上按 `Starting → Running → Draining → Terminal` 前进。`Draining` 表示主 shell 已退出（已记录候选自然退出码/信号）、正在收尾输出及清理受控进程组；它不是完成事件。即使管道已 EOF，也须先完成第 4.2 节的后代清理。当且仅当任务仍处于活跃 `Draining` 阻塞等待管道或受控后代期间收到显式 timeout／停止请求时，收尾被缩短并终止为对应 `TimedOut`／`UserStopped`／`ModelStopped`；一旦收尾与清理先完成并进入 `Terminal`（含无阻塞后代时的瞬时自然退出），自然退出结果不可被晚到的停止请求覆盖。对外可展示为“收尾中”，不能一直伪称主 shell 正在运行。

### 4.2 创建、停止与回收

- 显式后台和带 `block_until_ms` 的调用在启动前预约任务容量；无法登记时给工具明确错误，不先启动一个无法管理的进程。纯前台调用无需预留后台容量；第二阶段按 `Ctrl+B` 时原子申请容量，失败则保持前台执行。带等待参数的调用若一直以前台完成，释放其预留槽位。
- `kill_task` 保留现有任务 ID 接口和 `killed`／`already_exited`／`not found` 区分。用户界面和模型停止使用同一终止路径，但记录不同来源（`UserStopped` vs `ModelStopped`）；终止入口只登记停止意图并驱动有界终止流程，**必须由第 3 节唯一终态收敛点在确认退出状态或信号回收边界后再统一写入终态并回报结果**（若进程在信号生效前已自然退出且无可取消的阻塞收尾，或已先行收敛至 `Terminal`，应保留自然退出原因并向 `kill_task` 返回 `already_exited`，不得覆写已定格的自然终态；若正因管道/后代处于活跃 `Draining` 且被停止意图先截断，则返回 `killed` 并收敛为对应停止来源）。
- 超时、停止、关闭均按进程组发送终止信号，经过有界宽限后对仍可确认归属的进程组升级强制终止。不得仅凭一个已经失去可靠所有权的旧 PGID 发送信号，避免误杀复用该 ID 的进程。归属或清理无法确认时显示诊断，不能报告确定已清理。
- 已通过 `setsid` 等脱离受控进程组的后代不保证被终止；这属于公开限制。任务结束和会话关闭也不能假装已经回收脱离管理的进程。
- 在正常会话关闭／删除时，先停止准入，再并发清理该会话任务并等待有界收尾；后台进程不得因 UI 先退出而丢失清理路径。进程完成、关闭和任务停止竞争时遵守单次终态规则。
- 主 shell 已退出且 stdout／stderr 均已 EOF，并不代表同进程组的后代已经退出：例如 `sleep 600 >/dev/null 2>&1 &`。**自然退出也必须处理剩余受控后代**：完成事件与终态容量释放前，对仍在原受控进程组中的后代执行有界终止／回收；不能因主 shell 成功或管道 EOF 直接丢弃进程组管理责任。
- **跨平台可验证 PGID 所有权（退出感知与 `wait` 收尸分离）**：在 macOS／Unix 上（无通用 `PR_SET_CHILD_SUBREAPER` 且孙子进程退出后过继给 PID 1），只要主 shell（`pid == pgid`）被 `wait()` 回收，内核即可复用该 `pgid`；另一方面，任何“辅助锚点进程”若自身位于同一 `-pgid` 内，会在 `kill(-pgid, SIGKILL)` 时连带自杀而引发误判。因此进程执行器应脱离 `tokio::process::Command::kill_on_drop(true)` 隐式收割器，改用受控 `std::process::Command` + 非阻塞异步管道，并在**不释放 PID 的方式下等待/感知主 shell 退出状态**（如在阻塞等待线程中使用带 `EINTR` 重试的 `waitid(P_PID, pid, ..., WEXITED | WNOWAIT)` 获知退出码并暂不回收僵尸 `Child` 句柄）；在此期间由未收尸的 leader 僵尸句柄在内核层面持续锚定该 `pgid` 的唯一归属，再按平台核验受控后代清零状态（macOS XNU 下仅有僵尸 leader 时 `kill(-pgid, 0)` 返回 `EPERM`；Linux 结合 `/proc/<pid>/stat` 末个 `)` 后的状态字符排除 zombie 成员），确认向 `-pgid` 完成有界 `SIGTERM -> SIGKILL` 及残留清零核验**之后**，才最终 `wait()` 回收主 shell 释放 PID 并确认 `ESRCH`。所有相关操作必须约束在不可因 panic/abort 提前泄露的 `Child` 所有权守卫内；若运行期间发现主进程句柄意外提前消失、所有权失效或 `SIGKILL` 后仍无法确认组内残留成员已清空，标记 `cleanup_unconfirmed` 并记录诊断，绝不在失去所有权后按旧 PGID 发送延迟信号。
- 这是有意的托管语义：命令不能通过在 shell 内追加 `&` 和重定向来让同进程组的后代在任务完成后继续运行。需要长期运行时，应将实际长任务直接作为命令并使用 `block_until_ms=0`；已脱离受控进程组的后代仍只按上述公开限制处理。

### 4.3 退出后的管道收尾

主 shell 退出后，继续读取已有 stdout／stderr，默认最多等待 2 秒；若更早到达显式任务 deadline、用户停止或会话关闭，优先处理对应终止原因。收尾结束后仍未 EOF，关闭受管理的读取端，以已收集的输出结束任务，并标记 `output_drain_incomplete`。不得无限等待 reader 或 pump，也不能把等待管道误报为命令仍在执行；异步读取泵向磁盘/日志队列投递时必须采用非阻塞有界投递（队满时丢弃/截断磁盘追加并标记日志不完整），严禁因慢磁盘背压阻塞管道排空计时窗口。

**停止与关闭时的收尾预算区分**：触发 `UserStopped` 或 `SessionClosed` 并对进程组升级 `SIGKILL` 后（此时可能存在已 `setsid` 的脱离后代永久持有管道写端），不再按每个任务额外苦等 2 秒管道读完：`UserStopped` 下 `SIGKILL` 后仅保留极短读取收尾窗口（如不超过 200ms），`SessionClosed` 下全会话所有运行中任务**并发**执行终止与收尾、共享有界会话关闭预算，避免 32 个任务串行拖长关闭退出时间。

若后代仍可确认属于该任务的受控进程组，收尾超限时走同一有界终止与回收路径；不能确认时记录“后代清理未确认”。即使主 shell 的退出码为 0，也要在任务结果和用户完成行中保留该诊断，不能把它呈现为无条件的完整成功。`block_until_ms` 已负责后台化；模型提示仍告知通常不需要额外使用 shell `&`。

前台、立即后台（`block_until_ms=0`）和先等待后转后台（`block_until_ms>0`）共用这套收尾规则。`sleep 1.2 &` 配合 `timeout=100ms` 必须在有界时间内返回超时，而不是等待 1.2 秒后报告成功。后台任务在同样条件下也必须最终进入 `TimedOut`，不能永久停在 `Running`。

## 5. 参数与超时合同

`timeout` 表示从进程启动起的总运行 deadline，单位毫秒；`block_until_ms` 表示调用最多在前台等待多久。两者独立。正的 `timeout` 无论最终处于前台还是后台都生效，仍沿用目前 300000ms 上限。当后台任务未提供正 `timeout` 时，参考 `grok-build` 的 `BACKGROUND_MAX_RUNTIME = Duration::from_secs(36_000)`（10 小时，`36_000_000ms`），为其施加**后台默认总运行上限**（`DEFAULT_BACKGROUND_MAX_RUNTIME = 10h`，测试可注入短值），避免死锁后台任务永久占用 32 个活跃槽位之一。

| 输入 | 建议行为 |
| --- | --- |
| 未提供 `block_until_ms` 和正 `timeout` | 前台执行，默认总超时 120000ms；超时终止。 |
| `block_until_ms=0`，未提供正 `timeout` | 立即返回任务 ID；不套用前台 120s 默认值，而是受**后台默认总运行上限 `DEFAULT_BACKGROUND_MAX_RUNTIME = 10h`（从进程启动起计时）**、显式停止和会话关闭约束。到达上限时按超时终止（`TimedOut`）、释放活跃槽位并通知模型。 |
| `block_until_ms>0`，未提供正 `timeout` | 最多前台等待该时间；仍在运行则返回任务 ID，不继承前台默认 120 秒 deadline，转后台后同样受**后台默认总运行上限 `DEFAULT_BACKGROUND_MAX_RUNTIME = 10h`（从进程启动起计时）**约束。 |
| 任一模式显式提供正 `timeout` | 从启动起计时，直到任务终态，包含转后台和输出收尾；最大 300000ms。deadline 先于等待期结束时终止并返回超时。 |
| `timeout=0` | 与该行未提供正 `timeout` 相同：纯前台使用默认值 120000ms；选择后台（`block_until_ms=0`）、等待后转后台（`block_until_ms>0`）或 `Ctrl+B` 转后台时使用后台默认总运行上限 `10h`。 |

这是对现有 `block_until_ms>0` 隐式 120s deadline 与无界后台任务的有意行为变更；需同步更新 `BashArgs` 的 `timeout` schema 描述（移除旧的“仅针对前台生效”文案并写明后台 10h 默认总上限）、模型提示、工具描述、文档及依赖旧语义的测试。显式正 `timeout` 的含义不变。纯前台默认仍为 120 秒，本设计不引入 Grok `current` 的 30 秒默认自动转后台，也不把 15 秒预算说成超时前警告。

为保持调用接口简洁（对齐 Grok `current` 单旋钮 `block_until_ms` 思路），`BashArgs` 不保留 `background` 参数及 `is_background` 别名，公开 JSON Schema 只保留 `block_until_ms`（`0` 即立即后台，正值先等待再转后台）。其他已支持的参数别名（如 `get_task_output` 的 `task_id`、`timeout_ms`）保持各自策略。

**后台默认总运行上限（`DEFAULT_BACKGROUND_MAX_RUNTIME = 10h`）**：每个后台任务（无论是 `block_until_ms=0` 启动、`block_until_ms>0` 等待期满转后台，还是纯前台在无显式正 `timeout` 下经 `Ctrl+B` 转入后台）即使未传显式 `timeout`，都具备从进程启动起算的总运行上限（默认 10 小时 = `36_000s`，`BashTool` 支持注入自定义 `background_max_runtime` 以便单测用毫秒级阈值快速验证）。一旦死锁任务跑满该上限，立即走统一超时收尾路径（`SIGTERM -> SIGKILL` + 有界管道排空 + 受控进程组回收 + 唯一终态收敛为 `TerminationReason::TimedOut`），**释放其占用的活跃槽位（`active_count -= 1`）**，并通过完成事件与 `BackgroundTaskNotice` 通知模型与用户，绝不永久泄漏活跃槽位。

## 6. 日志和输出读取

### 6.1 存储与上限

保留已有约 32 KiB 的 stdout／stderr 头尾内存预览及实时 `ToolOutputDelta`；它们是预览，允许有界丢弃，不代表完整日志。对有持久化会话路径的任务，按会话生成独立日志文件并保存到该会话的私有 sidecar 目录：目录按用户私有权限创建，文件使用私有权限。按任务 ID 建立映射，不接受把任意路径当作任务日志读取。

建议默认单任务保留最多 64 MiB、单会话最多 256 MiB，可由现有配置体系扩展覆盖。达到上限时保留已经写入的连续前缀，继续排空进程管道但停止追加日志；记录总输出字节和 `truncated=limit`，不因日志过多自动杀任务。并发任务共享会话配额，必须原子预约字节，不能竞态超额。

日志队列和单次读取有界。磁盘慢导致有界队列满时不无限堆积或堵住生命周期：停止后续文件追加并明确标记日志不完整；磁盘打开、写入、flush 失败同样记录错误并在工具结果／界面显示。预览仍可继续，不能声称可从磁盘恢复完整输出。无持久化路径的注入式／内存会话使用现有有界内存预览，返回 `log_unavailable`；不自动在任意位置创建长期日志。

日志按被采集到的字节顺序保存；stdout 与 stderr 的跨管道绝对时序不作保证。模型文本继续使用安全的 UTF-8 解码与有界输出。文件路径、命令输出等不应作为持久化 `ConversationItem::User`（用户消息）进入对话历史。

### 6.2 查询与保留

`get_task_output` 的既有单／多 ID、非阻塞快照和正 `timeout` 等待全部任务的接口保持兼容。新增按任务 ID 查询日志的可选字节 `offset`／`length` 参数并补充公开 Schema 与冲突校验；只允许单任务分页，单次最多返回 64 KiB，并返回下一 offset、当前文件长度、是否完成及日志完整性。多个 ID 与分页参数同时出现时返回明确错误。读取不消耗日志，也不允许通过 offset 访问别的会话。

会话持久化任务元数据，完成任务在重开会话后可查询到保留状态与仍在配额内的日志。按完成时间优先清理已交付任务的旧日志；已清理记录返回 `log_evicted`，不能把空日志当完整日志。所有会话关闭路径（不仅限于显式删除）在停稳后台任务后均须显式关停、等待异步日志 writer 完成收尾（`quiesce`），防止父会话清理由子会话生成的目录（`remove_subagent_tree`）时出现文件写入竞态；在此基础上，会话删除按“停止任务准入 → 并发有界终止后台任务 → 确认日志 writer quiesce → 先删 `.tasks/` sidecar 与日志、后删主会话 `.jsonl` 与头元数据”的顺序通过 `session_artifact_paths`／`remove_session_artifacts` 一并清理；若任务 sidecar 删除失败或存在未确认残留进程，必须保留可识别该会话残留清理目标的重试入口与明确错误信息，避免主 `.jsonl` 删空后留下无主的孤儿日志目录；非删除关闭保留侧目录供重开读取。元数据、日志清理与现有会话删除、子会话清理和失败重试的生命周期一并处理。

## 7. 完成事件、模型交付与 TUI

### 7.1 事件与用户可见结果

任务状态真正到达终态、日志写入与有界收尾结束后发布 `TaskCompleted`。事件至少携带会话 ID、任务 ID、工具调用 ID、描述或命令、耗时、终止原因和日志可用性；只携带有界摘要，不内联大日志。用户看到与启动任务对应的一条“完成／失败／超时／已停止／清理未确认”记录，含退出码或原因；不只依赖运行项消失。

开始和完成事件必须处理极快命令：即使完成早于原 `bash` 工具结果落入历史，也要先建立任务身份、正确关联，不能丢掉完成或把终态覆盖成运行态。UI 重放或切换会话不能重复追加同一完成行。

### 7.2 模型自动唤醒

TUI 主会话默认开启自动唤醒；其配置应可关闭。只为当前会话且属于当前可见历史的完成任务创建系统生成的通知项。

- **协议项身份与持久化契约**：在内部会话历史模型（`ConversationItem`）层面，后台任务完成通知**必须使用区别于 `ConversationItem::User` 的独立结构化通知项或专用系统通知变体**（建议比照现有 `ConversationItem::SubagentNotice` 模式新增带稳定 `notice_seq`／`task_id` 标识的 `BackgroundTaskNotice`，或在独立持久化账本下写入带专属分类的结构化系统提醒），**严禁写入为 `ConversationItem::User` 伪用户消息**。向各模型供应商（Messages／Responses／Chat Completions）编码时，遵循现有 `SystemReminder`／`SubagentNotice` 规则映射为协议支持的消息片段，且**必须纳入同 `normalize_subagent_notices` 的工具调用组后置延迟重排规则**，保证通知不会破坏并发 `tool_use`／`tool_result` 配对。通知内容包含任务 ID、终止状态、耗时、可选描述和 `get_task_output` 指引，不携带完整日志。
- **合成 follow-up turn 的入口与索引约束**：当会话空闲、没有排队真实用户输入且触发自动唤醒时，运行层需提供**不写入 `ConversationItem::User`、不分配用户 `prompt_index`** 的系统合成跟进 turn 入口，以免制造虚假的用户问题气泡或污染 `/rewind` 用户选择点；该合成 turn 期间的工具执行结果与文件变更归入最近一次已提交用户回合锚点或独立内部归属，同时向外同步 `PromptQueueState` 的运行中活动状态标识，确保 TUI 底部交互提示、`Esc` 取消以及用户队列／转向（`Steer` vs `Queue`）路由在合成唤醒期间同样准确，保证重启恢复与 `/rewind` 索引定位准确。
- 任务在模型仍工作时完成：先记录待交付，等当前 turn 完整结束和最终化屏障后再准入，不中断正在进行的采样、工具、权限等待或 compact。
- 已排队的真实用户输入优先；在开始用户 turn 前，将尚未消费的完成摘要按批次上限注入该 turn（随本次用户提交落盘绑定交付），并取消对应合成唤醒。
- 当前会话空闲、没有更高优先级用户输入时，可启动一个系统生成的后续 turn；多个已完成任务可以合并为一个有界通知，**且若待交付任务超出单次通知字节／条数预算，仅将实际完整写入该条通知的那批任务设为 `Reserved -> Delivered`，未能装入本次摘要的其余已完成任务必须保留 `Pending` 并在末尾提示尚余未交付数量**，等待后续唤醒或下一次用户输入继续分批交付，不得整批标为已交付而静默丢弃任务。
- 自动唤醒关闭时不丢结果；待交付摘要在下一次真实用户 turn 开始前注入。纯 headless `-p` 默认不自动启动新 turn，保持首轮结束后返回的接口行为。**子会话（`subagent`）默认关闭 `background_task_auto_wake`**（若未来通过配置显式开启，其合成唤醒轮次仍须受子会话 `max_turns` 预算约束，避免子会话无界续跑）。
- 会话处于取消、回退、关闭或其他不允许启动 turn 的操作期间，不启动合成 turn。取消会使已有及本次取消期间到达的自动唤醒暂停，直到下一条真实用户输入；界面仍可收到任务状态。
- 用户从界面停止任务且模型尚未获知时，提醒应基于结构化 `UserStopped` 原因说明由用户停止，不能自动重启。模型自己的 `kill_task`（`ModelStopped`）结果已实际交付时不再重复唤醒。

### 7.3 去重、排队与失败

`SessionActor` 是模型交付准入的唯一协调者，以任务 ID 建立 `Pending → Reserved → Delivered` 状态。完成事件、查询／kill 工具结果和新用户输入的竞争经 actor 串行化；不得由多个后台回调各自启动 turn。每次有效交付（无论是系统通知落盘，还是终态工具结果提交）均须记录**不随上下文压缩与 `rewind_history` 漂移的稳定交付凭证标识**（对应系统通知的 `notice_seq`／`delivery_id`，或对应工具结果的 `tool_call_id`）及提交时所在回合信息，不得单独依赖可变内存数组下标 `item_index` 作为唯一锚点。

- `get_task_output` 返回终态或 `kill_task` 返回终止结果，**且该工具结果已成功写入模型会话历史**时，才视为模型已经收到该任务结果；查询超时仍为运行中、结果被取消或写入失败均不视为已交付。与任务完成事件竞争时，先提交的有效交付占用该任务的交付权。
- 合成通知／注入提醒在实际写入会话历史成功后标记 `Delivered`（按第 7.2 节仅标记实际装入该条消息的任务子集）；发送到队列、开始写入或仅显示在 UI 都不是交付成功。写入失败解除 reservation、保留 pending 并向用户显示错误，不能丢事件或空转重试。
- 使用稳定任务／通知标识（对齐 `NoticeBook` 持久化去重序列机制）使持久化会话恢复时能够识别已提交通知；若进程在持久化和外部模型请求之间崩溃，只保证本地记录可去重，不保证外部模型执行 exactly-once。非持久化会话只提供进程内保证。
- 运行时对未交付完成项设上限；不得静默丢弃尚未交付的任务。容量不足时在启动可后台化任务前拒绝准入并给出原因。第一阶段未交付容量的正常消费出口为：自动唤醒交付、模型通过 `get_task_output`／`kill_task` 查询终态或停止，以及用户发送下一条 prompt 注入消费（或通过 `/rewind` 裁掉被回退分支的未交付项）；第二阶段 `/tasks` 面板上线后再补充界面直接查看、停止与显式消费入口。

## 8. 回退、压缩和工作区并发

后台任务释放 Bash 工具调用的 `Exclusive` 锁后仍可运行；这是现有 `FileOpLock` 设计的明确边界。后续 `read_file`／`write_file` 与后台进程可能并发，Tandrio 无法从任意 shell 命令准确推导读写路径。`get_task_output` 与 `kill_task` 在 `FileOpLock` 读写栅栏中继续保持 `MutationLockKey::None`，确保前序或运行中操作持锁时仍可随时查询输出与终止任务。模型提示、工具描述和任务界面必须说明：对依赖写入结果的操作，先等待相应任务；不要将后台任务运行中的工作区视为静态快照（即使同一批工具调用内同时发出 `bash(block_until_ms=0)` 与 `read_file`／`write_file`，后者也会在 `bash` 返回 `task_id` 释放锁后立即执行）。不得让长驻服务持有全局工具锁到退出。

`/rewind` 沿用现有“只回退会话历史、不恢复工作区文件”的语义，也不隐式停止后台进程。**正式启用现有的 `CheckpointTaint::BackgroundTask`**：当某用户回合内启动了后台 Bash（含转后台成功）或该回合期间仍有活跃后台 Bash 运行时，为该回退点记录 `CheckpointTaint::BackgroundTask`；与 `CheckpointTaint::Subagent` 不同，`BackgroundTask` **不阻断 `/rewind` 执行会话历史回退**，而是作为 `/rewind` 确认提示与结果报告中的明确警示依据，提醒用户关联后台任务可能已修改或仍在修改工作区。回退提交后：

1. 以被裁去的真实历史归属判断任务，而不是仅按全局 epoch 把回退点之前的任务一起失效（即使任务在合成 wake turn 启动并借用了前序用户 `prompt_index`，也结合发起该任务的 `bash` `tool_call_id` 是否仍在回退后保留历史中，以及显式区分 `started_turn_prompt_index` 为 `None` 的情况，不得对 `Option<u64>` 直接依赖 `None < Some(_)` 的默认排序）。
2. 属于被裁去历史的任务标记为“历史已回退，进程仍受会话管理”；若仍运行，继续显示、允许查询和停止，会话关闭时仍清理。
3. 属于被裁去历史的任务不再产生面向模型的自动唤醒；清除其尚未提交的旧分支通知，释放未交付预约。
4. **保留历史分支中的任务继续按正常规则通知；若保留分支任务在回退点之前启动、但其唯一已交付凭证（对应 `notice_seq` 的系统通知或对应 `tool_call_id` 的终态工具结果）已不在回退保留下来的可见历史集合中（被 `/rewind` 裁去），回退提交时必须将其交付状态从 `Delivered` 重置回 `Pending`**，使新分支上的模型不会因历史已被截断而永久失去该任务结果（并遵循第 7.2 节用户输入优先与自动唤醒配置）。
5. 来源无法确定时（如未形成可识别历史归属的 `None` 锚点）保守地不自动唤醒，并显示诊断；不能把旧结果当成新分支自己的命令结果。
6. 回退与任务完成／通知提交竞争必须有同一个提交顺序：回退事务 `guard.commit()` 与协调器状态更新必须在串行协调边界下原子/代际隔离推进，回退提交期间及之后到达的完成事件不得按旧分支归属或写入旧分支通知；回退失败不改变任务归属。

任务会继续改变工作区，因此即使回退历史成功，文件也可能在回退前后变化；UI 和文档不能声称它回滚了这些变化。上下文压缩按以下规则处理任务与通知：

- 运行时状态摘要（`runtime_compaction_reminder`）继续保留有界任务清单，但**必须按“运行中／收尾中 → 未交付完成项 → 最近已完成任务”的优先级截取**，避免大量已完成旧任务直接挤掉活动或未交付任务。
- **后台任务完成通知在压缩与 `/rewind` 历史合并（`merge_rewind_history`）中比照 `SubagentNotice` 处理**：不得采用会被 `skip_rewind_history_item` 或 `is_keepable_tail_item` 静默丢弃的通用临时 `SystemReminder` 路径；未纳入摘要的近期通知留在工作尾受保护，已纳入摘要或已被裁剪者依赖持久化去重账本保持状态，压缩不得抹掉 `Pending` 状态，也不得对已进入摘要/已交付项重复唤醒。

## 9. 保留、容量和恢复

- 建议同时运行／预约的后台任务上限为每会话 32；未交付容量上限为 256。显式后台或带 `block_until_ms` 的任务在启动前，同时预约运行容量和一个未来的未交付容量；纯前台任务在 `Ctrl+B` 成功转后台前才原子预约。已预约且尚未终态的前台／后台任务、待交付项及已保留待提交项合计不得超过 256，每个任务只计一次。容量检查和预约串行化，因此所有已准入任务都能写入自己的终态，不因后来队列满而丢失完成。带等待参数的任务若以前台完成，或发生启动失败、完成结果交付、历史归属失效，释放相应未交付预约；运行容量在以前台完成、任务进入终态或启动失败时释放。**若 `/rewind` 因裁掉保留任务的交付凭证而将已 `Delivered` 任务重置回 `Pending` 并导致当前未交付总数达到或临时超过 256，`/rewind` 本身必须正常完成且不得丢弃该任务，仅阻止后续新后台任务的准入直到未交付项消费降至 256 以下。**
- 现有的内存已完成任务上限（如 `TaskRegistry` 的 `MAX_COMPLETED_TASKS = 64`）**仅可裁剪“已终态 + 已交付（或历史已裁去不再需交付）+ `active_waiters == 0`”的内存预览快照**；处于 `Pending`／`Reserved` 状态以及活动等待者依赖的任务记录**严禁**被该内存淘汰移除。持久化元数据和日志按第 6 节配额与保留策略单独管理。
- 会话正常关闭时记录可确认的停止原因；再次打开时仅恢复历史与记录，不恢复进程句柄。异常退出后没有可信终态的记录标记 `InterruptedOnRestart`／状态未知，并保留可读取的已有日志；不根据旧 PID 猜测或终止当前系统进程，也不自动唤醒模型或重跑命令。
- 存储写入失败时保持内存内可操作并显示持久化失败；不能因记录失败而停止读取管道或遗失进程清理责任。会话删除须按第 6.2 节顺序（终止并发任务 → quiesce 日志 writer → 清理 sidecar → 删主会话文件），删除失败返回可诊断错误并保留可重试清理入口。
- 单次事件和通知都设有界大小；排队已满、日志不完整、元数据未持久化和无法确认进程清理分别有可观察状态，不能统统显示成成功。
- **`SessionHandle` 回执等待默认超时（防控制面永久挂起）**：参考 `grok-build` 对会话回执设置 `ONESHOT_TIMEOUT`／`PERSIST_ACK_TIMEOUT` 的思路，并将其推广至 `SessionHandle`（`crates/shell/src/session/handle.rs`）中**所有等待 `oneshot`（或 `ShutdownGate` watch）回执的方法**（含 `list_tasks`、`read_task_log_page`、`kill_task_from_ui`、`background_active_bash`、`snapshot_for_subagent`、`items`、`delete`、`set_model`、`replace_routes`、`replace_routes_with_provider_origins`、`set_route`、`set_effort`、`auto_compact_threshold_percent`、`shutdown`、`shutdown_with_report`）。每个方法均设置默认等待时间上限（普通状态/配置回执默认 `DEFAULT_HANDLE_RECEIPT_TIMEOUT = 5s`；涉及有界进程组回收、日志 quiesce 与子会话关闭的 `kill_task_from_ui`、`delete`、`shutdown_with_report` 默认 `DEFAULT_HANDLE_CLEANUP_TIMEOUT = 15s`，并支持在 `SessionHandle` 上通过 `with_receipt_timeout`／`set_receipt_timeout` 覆写以便测试快速验证）。当对端既不 drop 通道又不回复时，调用不再永久挂起，而是在时限内响亮失败并返回明确的超时错误（如 `"session actor timed out waiting for <op> receipt after ..."`，`background_active_bash` 返回 `TransferError::Other(...)`）。

## 10. 第二阶段：任务面板与前台转后台

增加 `/tasks` 打开会话任务面板，按运行中、收尾中、终态显示任务 ID、描述／命令、耗时、结果与日志状态；支持查看有界输出和直接停止选中任务（停止快捷键选用 `x`／`s`／`Delete`，面板不启用直接字符输入过滤，以避开 `j`／`k` 列表导航与停止键冲突）。停止操作走第 4 节同一接口；用户看到的终态更新来自同一完成事件。子会话任务按会话归属区分，不提供跨会话误杀路径。

TUI 仅在同时满足以下条件时，精确匹配的 `Ctrl+B`（即无多余修饰键的 `\u{0002}` 或仅含 `CONTROL` 修饰键的 `Ctrl+b`/`Ctrl+B`，排除 `Ctrl+Alt+B` 等组合键）在主输入框按键入口前请求转后台：**无模态层、主输入焦点处于 `Input`（非 `Scrollback`）、未打开 `/` 或 `@` 补全浮层、未处于队列编辑态（`editing_queue`）、主输入框为空、未查看子会话（`SubagentTranscript`）、且主会话恰有单一已 spawn 运行中的前台 Bash（处于 `AwaitingPermission` 等尚未创建进程的等待阶段不可转后台）**。不满足上述任一条件时，保留现有 `composer_keys.rs` 的 readline 光标左移行为。转后台快捷键提示只在满足可转移条件时显示；存在并发或归属不明时不猜测目标，保持原按键行为并给出适当状态说明。

转后台必须扩展现网仅保存单个裸 PGID 的 `BashRegistry`（通过 `ToolContext` 并覆盖真实会话 `ToolSnapshot`/`tool_calls.rs` 与 `ToolBridge::call` 两条路径透传 `call_id`、增加关联 `call_id` 与一次性原子所有权转移状态机，并用 RAII 清理守卫确保异常早退不泄露前台登记状态），把现有进程、reader、deadline、输出、**前台创建的 `private_state_file` 临时句柄**与取消所有权一次转移到任务管理器，产生任务 ID 并结束原 Bash 工具调用，不重启命令、不重复输出。与退出、deadline、取消、重复按键及关闭竞争时只允许一个结果：已经结束的命令不再转后台；转移成功后原前台取消不能误杀新后台任务；容量不足则保持前台执行并显示原因。已转后台命令**跳过 `apply_state_dump`，不在日后把其 shell cwd／exports 写回当前会话**，但必须将 `private_state_file` 句柄移交后台 waiter 持有至任务终态再删除，防止转后台时提前删临时文件导致主 shell 退出时执行 `> state_path` 重新写出孤儿文件。

## 11. 兼容与变更点

- `crates/tools`：统一终态与唯一终态收敛提交、基于 `std::process::Child` 的跨平台未收尸 PGID 所有权锚点（含开启 `tools` 所需的 Tokio 非阻塞管道特性）、管道收尾上限与 `SessionClosed`/`UserStopped`/`ModelStopped` 短宽限、移除 `BashArgs` 的 `background`/`is_background` 统一为 `block_until_ms`、后台任务默认总运行上限 `DEFAULT_BACKGROUND_MAX_RUNTIME = 10h`（防死锁任务永久占满活跃槽位）、分页 `get_task_output`、透传通用 `call_id` 的 `ToolContext`/`ToolBridge`，以及 `BashRegistry` 可转移句柄与 RAII 守卫。
- `crates/shell`：后台事件桥接与 `TaskStarted`/`TaskCompleted` 序列化、`SessionActor` 交付状态机与无 `prompt_index` 合成唤醒 turn 入口（含 `PromptQueueState` 同步及 rewind/compact 期间串行化）、基于稳定持久化标识的 `/rewind` 跨分支交付重置与 `CheckpointTaint::BackgroundTask`、优先排序的活动任务压缩摘要、经 `tool_calls.rs` 向 `ToolContext` 注入真实 `call_id`、保留 `SessionHandle::shutdown() -> Result<(), String>` 兼容签名并新增 `shutdown_with_report()` 的并发清理（所有会话关闭均 quiesce 日志 writer），以及 **`SessionHandle` 全方法 `oneshot`／`ShutdownGate` 回执默认超时（对端既不 drop 又不回复时有界超时响亮报错）**。
- `crates/protocol`、`crates/sampler` & `crates/chat`：新增或区分非 `ConversationItem::User` 的持久化后台任务通知项，补齐 `sampler/budget.rs`、`chat/usage.rs`、`chat/actor.rs`（含全部 `notice_seq`／快照校验／聚合助手）、`chat/persist.rs`（`repair_unfinished_tool_calls`）及 `compact.rs`/`merge_rewind_history` 的一等处理；会话任务 sidecar 存储、异步 writer quiesce 与删净顺序。
- `crates/tandrio`：TUI 完成行、配置与第二阶段任务面板／精确 `Ctrl+B` 完整前置条件；`/new`、`/resume`、`/clear` 切换/清空会话时同样显式等待旧会话有界清理确认，不再 fire-and-forget `Shutdown`；headless `-p` 保持首轮结束即返回，在现有 `shutdown_subagents().await` 之后（无论子代理清理是否报错）**仍必须显式调用并等待 `SessionHandle::shutdown_with_report()` 完成有界后台任务清理**；当后台清理出现 `cleanup_unconfirmed` 时，与现有 `subagent cleanup failed` 对齐——向 `stderr` 输出含任务 ID 的诊断并在原退出码为 `0` 时返回 `1`（非零退出码保持原值）。
- 旧会话没有任务元数据或日志时正常恢复；不从历史文本猜测完整日志或活进程。当前 `get_task_output` 和 `kill_task` 常见参数与返回用途保持兼容。
- 已有 `2026-11-13-tool-rw-admission-barrier-design.md` 的锁范围仍有效（`bash` 释放 `Exclusive` 锁后不长期持有、`get_task_output`/`kill_task` 为 `MutationLockKey::None`、父子会话各自独立持有 `FileOpLock`）；本设计补充后台锁释放后的生命周期。
- 后续 ACP 设计可以消费统一的会话事件、任务 ID 和清理接口；协议能力、客户端终端后端和重连映射由 ACP 工作另行约束。

## 12. 验收与测试

第一阶段至少覆盖：

1. `block_until_ms=0`、正等待值、纯前台、`timeout` 缺省／0／正数／上限，以及公开 Schema 不包含 `background`/`is_background` 字段；用短时长证明转后台无隐式 120 秒前台 deadline、显式正 `timeout` 仍生效，且未传显式 `timeout` 的后台任务（含 `block_until_ms=0`、`block_until_ms>0` 转后台及 `Ctrl+B` 转后台）受后台默认总运行上限 `DEFAULT_BACKGROUND_MAX_RUNTIME`（默认 10h，测试注入短阈值）约束，到期自动杀掉进程组、收敛为 `TimedOut`、释放活跃槽位并通知模型。更新旧的“转后台保留默认 120s deadline”与旧 `timeout` Schema 文案预期。
2. 成功、非零退出、信号、超时（明确 `TimedOut` 而非 `Killed`）、模型停止、UI 停止、关闭和 wait 错误分别产生唯一正确终态；快速完成先于启动结果时仍保证 `TaskStarted` 先于 `TaskCompleted`、`ToolOutputDelta` 不截断、自然退出与 `kill_task`/timeout 并发只由唯一收敛点产生一次终态和完成事件。
3. 后代继承管道的前台／后台复现：deadline 在主 shell 退出后仍有效，2 秒收尾上限生效，`UserStopped`/`SessionClosed` 并发受控收尾不拖成 32×2 秒；reader、pump、取消、所有权意外失效和 `setsid` 脱离进程组不造成无限等待或误报已清理。另以前台和后台运行 `sleep 600 >/dev/null 2>&1 &`，验证主 shell 退出且管道立即 EOF 时，未提前收尸的 PGID 锚点保证同进程组剩余后代在完成事件和容量释放前被有界清理，最后才 `wait()` 回收 leader；所有权意外提前失效时不向失去可靠归属的旧 PGID 发信号并标记 `cleanup_unconfirmed`。
4. 每个会话的任务完成行一次；模型空闲唤醒（不写伪 `User`、不分配 `prompt_index`）、忙时排队、多任务分批合并（仅实际列入者转 `Delivered`，溢出保持 `Pending` 分批续传）、真实用户优先、auto-wake 关闭后的下次输入交付；终态查询或 kill 结果已持久化时不重复唤醒，不破坏并发工具组配对。
5. 查询超时、查询结果未持久化、通知写入失败、用户取消、Send now、回退、关闭与完成同时发生时不丢失可交付结果、不恢复旧工作。测试真实的 actor／chat 提交边界，而不是只测格式化字符串。
6. 远超内存预算的输出可在配额内按 offset 找回（含多 ID + 分页冲突与 Schema 检查）；单任务／会话超额、慢磁盘、写入错误、无持久化路径、清理和多任务并发均明确报告日志完整性，输出管道始终可收尾；异步日志 writer 在会话删除前 quiesce 完成且删除按先 sidecar 后主会话顺序支持失败重试。
7. 会话关闭／删除、异常重开、旧历史、子会话隔离、任务上限（32）与未交付上限（256），验证后台任务默认总运行上限到期后正确释放 32 个活跃槽位以允许第 33 个任务准入，且验证 `MAX_COMPLETED_TASKS = 64` 内存裁剪不会逐出 `Pending`/`Reserved` 项；不重新执行旧命令，不以旧 PID 清理新进程。
8. `/rewind` 裁去分支任务（含在合成唤醒 turn 启动及 `started_turn_prompt_index` 为 `None` 的任务）不再唤醒、保留分支任务若交付凭证已被 `/rewind` 裁出保留历史则重置 `Pending` 并重新交付（含达到 256 边界时 `/rewind` 不失败且阻塞新准入）；验证 `CheckpointTaint::BackgroundTask` 记录并在提示中警示但不阻断回退；验证压缩优先保留运行中／未交付任务且 `merge_rewind_history`/工作尾与 `sampler` 配额计算均保留后台任务通知；验证后台进程仍可能写工作区，不把历史回退当文件恢复。
9. headless `-p` 保持首轮返回与 stdout 格式，完成通知不启动额外 turn，退出时显式等待 `SessionHandle::shutdown_with_report()` 完成有界后台清理，并在 `cleanup_unconfirmed` 时打印 `stderr` 诊断且将 `0` 退出码转为 `1`；`/new`／`/resume`／`/clear` 切换会话前等待有界清理；TUI 切换／重连不重复完成行；**验证 `SessionHandle` 各回执等待方法在对端持有通道但既不回复也不 drop 时，均在默认超时内返回明确超时错误而不永久挂起**。

第二阶段至少覆盖面板状态、日志分页和停止（含 `x`/`s` 停止快捷键不冲突 `j`/`k`）；`Ctrl+B` 的焦点（`Input` vs `Scrollback`）／精确修饰键（排除 `Ctrl+Alt+B`）／补全浮层／`editing_queue`／`AwaitingPermission`／`SubagentTranscript`／空输入条件、原有光标左移、成功转移（含 `BashRegistry` 状态机、`ToolContext`/`ToolBridge` `call_id` 透传、RAII 防泄露与 `private_state_file` 句柄移交并跳过 `apply_state_dump`）、容量不足、退出／超时／取消竞态及不重复执行。测试使用事件、barrier 和短的可控 deadline，避免依赖长时间 sleep。
