# Task3A → 3B/3C/4 接口交接

本文件记录实际实现，不是整项 Task3 的完成声明。3A 基线为 `abdc3e76d6a09cb51dcae47007c13fc3e99b02b7`，工作分支 `codex/acp-agent`。3B/3C 未在此阶段实现。

## 真实传输完成

- SDK `TransportTermination::{Closed, Failed}` 经 `TransportBudgetHook::transport_terminated` 发布。唯一生产发布者为实际 outgoing writer actor：等待 inner actor 返回后发布；其 sink 已结束，返回错误发布 Failed。取消请求、输入 EOF、future Drop 都不发布。
- `Lines` 的输入错误或 bridge 错误请求 finish 后继续 poll outgoing；`poll_close = Pending` 不结束 driver。Gateway `transport_stop` 通过 `StopRead` 关闭输入准入，再 await SDK 完整 driver；不再 select 丢掉 writer future。
- `SdkTransportControl::wait_receipt(ticket)` 无人工期限，返回 `WriteReceipt::Written` 或 `TransportEnded(reason)`；`wait_termination()` 只等待真实 writer。原 `written(ticket)` 保留十秒调用方期限，只有 Written 才 Ok。`ticket_flush` 不因终止伪造。
- 终止会回退未写出的 SDK admission、清理 outbox reservation；已写出元数据保留当前旧策略，Task4 必须负责同账计量和安全退休。不能把超时或取消当作退款证据。
- SDK `ResponseBatchId` 是单调 checked-add、不可复用、不可外构的 Copy opaque key；不强引用 batch accumulator、不包含内容。`Responder::batch_id()` 从真实 ResponseDestination 取得。新 key 的元数据计账交 Task4；不得改成 raw JSON 猜测或只用 is_batch。

## 唯一 pending owner

`LifecycleInner.receipts` 是唯一 pending 集合，实现在 `session_receipts.rs`；Session 只经现有 Weak `ServiceLink` 访问，不创建第二账本。

- `retain_receipt(rpc, session, ReceiptOwner)` 在第一个可取消 await 前接管实际 TurnGuard、ForegroundOwner、TurnLease、SessionSetup。条目包含完整 owners、准确 tickets、operation_active、closing、batch key；不是仅保存 busy 标志。
- `bind_receipt_batch` 在提交副作用前绑定真实请求 group。v1 prompt、v2 foreground 与 setup 最终响应都已接线；非请求原生 queue 没有虚构 group。
- `submit_receipt` 提交该 owner 的完整终态票据集；票据仍不完整时不能调用。3B 的 source/child receipts 应保留自己的完整责任，并在准确 admission 后再接入。
- v1 `ReceiptOperation` 和 v2 `ForegroundShare` 是弱完成通知 handle，实际 guard/lease 均在集合。操作结束与准确 Written 两条件满足才正常释放；局部命令的 deferred action 仍执行时，即使 idle 已写出，也保持 foreground。
- v2 明确未进入 actor 提交的 prepare 错误可释放空 foreground；实际提交后 future Drop 只标记操作 future 结束，不证明 actor 结束。无终态票据继续 pending，直到真实 transport + actor 停止，或显式 close 确认清理。
- 所有者不从集合 take 后跨 await，不在 std Mutex 内 await。watcher 常态仅持 Weak service、control、notify、stop；真实终止时暂时升级 service，用 cleanup_hard 约束 actor seal。
- `finish_ready_receipt` 可同步结算准确已写出的票据。`enter_mutation` 与 lifecycle `operation` 也调用 `settle_written_receipts(session)`，仅对同 session、operation 已结束、非 closing、准确 tickets 全 Written 的条目回收；未知票据不会借此释放。新增真实 SDK 回归不 yield 即发起下一准入，先 RED 后 GREEN。

## close authority 与失败清理

- `close_request(id, batch)` 只用于带真实 responder 上下文的 close 路由；内部/独立 close 使用 `close(id)` → batch None。
- 同 group 的活跃未提交终态或未写出终态不能等待自己的 batch slot，立即返回可重试错误。不同 group / 独立 turn close 允许在 cleanup_hard 内停 actor、等待准确票据。setup 未写出保持其准确 operation authority 并返回可重试。
- close 从 entry 复用同一 `Arc<OwnedMutexGuard<()>>`，不抢自身锁；同 session close gate 防止并行重复操作。失败/期限保留真实 owner；成功后统一清除该 session entries。closing entry 的 Written 不重新 activate_live。
- 真实 transport ended 的 watcher 先 `seal_transport_ended` 封锁准入并确认 root/subagent shutdown，再释放 turn owner。未确认就保留 entry，后续显式 close 可重试。
- `SessionCell::close` 在 actor 和 pump 已停止、且 control 有真实 termination 时，可丢弃 failed_consumer 的源接收器作为失败清理；不能标 Written。journal flush 失败仍保留 append 责任，不因 transport ended 擦除。

## 测试 seams 与已知边界

- `tests/receipt_lifecycle.rs` 使用实际 Gateway/SDK。与旧 fork mutation 测试复用 `tests/common/write_gate.rs` 的 ResponseWriter 只在指定 final response 或 idle 的物理 poll_write 处 Pending，虚拟时间跨十一秒；放行或 BrokenPipe 后断言实际准入/队列/close。
- v1 模型回合在 final response 卡住时向真实 actor 排队第二轮：期限内 sampler 次数保持 1；Written 后才到 2；Failed 后先停 actor，仍保持 1。不是只修改账本计数的测试。
- fork/resume 覆盖 v1/v2，目标已建立且启动流量已 drain 后仅阻塞 final response；close 返回可重试、最终写出后用保留 authority 重入。
- 同 batch prompt+close、不同 batch 的活动 turn close、独立 envelope 的 concurrency 原断言均覆盖。null/string 等准确 ticket 绑定沿 `sdk_compat` 验证。
- `session_receipt_tests.rs` 是私有模块测试，建立真实 SDK initialize/new、真实 ClientSubmission 和 actor，验证 Written 后 deferred operation 保持，以及 actor 已提交后 abort future 保持 owner。
- 新测试不依赖 v1 live 用户 echo 推进；父 Task8 将移除该重复 echo。commands 的同步修正只针对 v2：本 session 当前 user_message 之后的 idle，不用初始化/上一轮 idle。
- SDK 自身 `cargo test -p agent-client-protocol` 的 lib tests 仍有既有 dev-dependency/旧构造签名编译问题；3A 用 ACP 集成入口运行真实 SDK，不声称 SDK lib tests 通过。

## 后续明确未完成

3B：exact-envelope 的单一 source token 事务、cursor 全 admission 提交、child receipt 与 tickets 共同持有、journal/body 实际副本同账预留、notify 成功后不可失败 commit、append 失败保额并停 consume。当前 projection/subagents 生产未改。

3C：真正持有 history writer 的退出/close 确认、CLI exit、真实 stdio 与 Task3 综合故障/预算矩阵。现有 `shutdown_history` 调用仍沿原实现，不声称已补真正退出 owner。

Task4：pending tickets/batch key/完成元数据及 SDK 所有原始副本的完整预算、退休、late admission 一致性。3A 只建立真实完成接口，不扩大为全面 SDK 预算重构。

Task8：保留前 Task2 的 `connection_states_and_budget` unknown/expired response BrokenPipe 失败验收；本阶段未把该组当成通过。完整默认 39+2 及最终验收仍由父按计划执行。

## 3A 自审新发现：setup 前置登记尚未闭合（父已裁决新实现者继续）

当前 `publish_session_response` 登记完整 setup，但 7 个路由在调用它之前先 await `config_view`；`SessionLifecycleService::resume/load` 在 `restore` 返回 setup 之后还 await `publish_session_info` / replay / Written。这些等待期间 setup/lifecycle guard 仍只有局部 owner，future Drop 可早释放。现有 final-response gate / deadline 测试不覆盖此处，所以不能把当前版本标成 3A 完整通过。

最小后续方向是把真实 setup 的 receipt 身份与 owner 登记提到创建/restore/fork 完成后首次后续 await 之前，并让 publish 复用同 token 与真实 batch group。必须区分内部 `recreate` 非 RPC setup，不能给它挂永远没有 RPC 票据的责任。还需确定 API owner 在 load/replay 错误及取消后的可达 close/termination 出口。这是 3A 剩余项，不移交 3B 以缩范围。

## 冻结检查点

生产/测试 commit `67601caca7a638f9ab7d76021b8305df65b41f0b` 明确 INCOMPLETE；不是3A签收。下一实现者只续 setup 前置登记窗口及其回归，然后统一审核 BASE 到最终 HEAD。父已批准并完成旧 v1 usage 夹具修正：初始256000断言保留，以当前session新WINDOW事件取代sleep，v1_turn 7/7。关联覆盖合计99项通过，原失败日志保留；严格lint仍有旧源码诊断，详report。无运行中Cargo，所有权已交回父。
