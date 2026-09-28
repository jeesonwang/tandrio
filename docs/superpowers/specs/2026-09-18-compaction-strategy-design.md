# nanobuild 压缩策略：预采样闸 + 骨架拟合 + 会话 suppress

日期：2026-09-18（闸门修订 2026-09-21）  
状态：第 1 层骨架 / suppress / Hard 整窗预检已落地；第 2 层结构化 verbatim / fitted / lossy 阶梯已落地。**§3 / §11 闸门修订已落地**（同轮 85% 再压、occupancy 口径、上下文超限 Hard、权威用量超窗收轮 resample、tool result 16KiB 首尾顶）。第 3 层 two-pass / prefire 规格写死，默认不开。旧「+2 节 / 第 4 刀」仍属延后，不是本层。  
范围：何时压、压完怎么装得下、失败怎么停；第 2 层摘要请求形状与骨架结构化 fit。不改 full-replace 骨架语义、不改 85% 阈值、不做 two-pass / prefire、不把 5 节 prompt 扩到 9 节。  
修订：85 仍是内建默认。百分比改由 `/settings` 写入，比较时用本会话当前值。见 `2026-09-23-tui-settings-design.md`。次数、Hard 和 suppress 仍以本文为准。  
修订：用户不再用 `/rewind 2` 这种编号。压缩后的轮次从 picker 选中。见 `2026-09-24-rewind-picker-only-design.md`。actor 的 `target` 仍以本文 §2.2 为准。  
修订：全量压缩后的记录保留压缩前最后一条 `route`。见 `2026-09-28-providers-and-effort-design.md`。  
取代：`2026-09-09-compaction-full-replace-design.md` 里「每条 Prompt 最多成功 compact 一次」与「自动失败只 suppress 本轮 bool」两条；该文摘要阶梯已改为本文 §2 / 该文「输入降级」所述结构化三档。2026-09-21 起再取代本文旧「Auto 每 Prompt 最多一次、第二票只留给整窗 Hard」——见 §3 / §11。  
参考：本仓 `crates/shell/src/session/compact_policy.rs` / `turn.rs` / `compact.rs`；`crates/chat/src/compact.rs`。Grok：`xai-grok-shell` `compaction.rs` `check_auto_compact_needed` / `check_preflight_overflow`；Codex：`session/turn.rs` MidTurn / PostTurn。不抄 Grok two-pass prefire、Codex token-budget 换窗。

## 1. 目标与架构

**Goal：** 在本地 / 兼容模型、单 sampler、无远端换窗的前提下，让长编码回合能反复把窗口压回去；失败按类型停手；压完仍能 `/rewind` 到被丢掉的 user 轮次。不恢复工作区文件。

**Architecture：** 压缩仍是 full-replace。

| 存储 | 职责 |
| --- | --- |
| live JSONL | 模型上下文。压完通常只留最后一条 User + working tail / 摘要 / reminder |
| `*.jsonl.rewind_history` sidecar | 对话 rewind 档案。compact 开始时捕获完整 live，压完仍可回到 u1/u2 |

LLM 摘要继续只走 `compact_chat`（当前会话模型；附带会话 ToolSpec，`tool_choice = none`；永不执行 summarizer tool_calls）。第 1 层是统一预采样闸、骨架拟合、会话级 Turn / Sticky suppress；第 2 层是结构化三档输入与骨架 working-tail 结构化 fit。

产品闸门文案：

> 用量到窗口 85% 自动压缩。压缩成功后若用量再次上升（current > last_after）且仍 ≥ 85%，同一轮允许再压；总成功不超过 2 次。估计或权威用量超过整窗走 Hard。上下文窗口超限（413 / overflow hint / `ContextWindowExceeded`）走 Hard 并 resample。输出长度上限（`MaxTokensTruncation`）结束本轮，不 compact。无 tool_calls 的 Completed 仅在 persist 后 **ledger effective（含权威总量）> 窗口** 时 Hard+resample；仅 conservative 超窗的有效完成保留。确定性压不瘦时本会话不再自动压缩，直到 rewind、换模型或手动 `/compact`。压缩只瘦模型上下文，`/rewind` 仍可回到压缩前的 user 轮次；工作区文件不变。

## 2. 分层与已落地部分

| 层 | 内容 | 状态 |
| --- | --- | --- |
| 0 | full-replace 骨架（working tail + AGENTS / runtime reminder） | 已落地 |
| 0.5 | 跨压对话 rewind（`*.jsonl.rewind_history` sidecar） | 已落地 |
| 1 | 预采样闸 + 骨架拟合 + Turn / Sticky suppress | 已落地；**§11 闸门修订待实现** |
| 2 | 结构化 verbatim / fitted / lossy + 末尾 User 指令 + 会话 tools/`tool_choice=none` + 骨架结构化 fit tail | 已落地 |
| 3 | two-pass / prefire | 默认不做 |

### 2.1 Layer 0 骨架（已交付）

成功后的 live 形状：

`[System, 最后一条真实 User, ≤16k working tail, SystemReminder(continuation 摘要), 可选 AGENTS.md / 运行时 reminder]`

- working tail：last User 之后的 Assistant / ToolResult / Reasoning / BackendToolCall；旧 SystemReminder 不进 tail；超预算或会留下孤儿 ToolResult 时整段丢掉
- 手动 `/compact [焦点]`、85% 自动、采样超限共用 `compact_chat`
- 摘要失败不写 stub；输入阶梯为三档结构化请求（Verbatim → Fitted → Lossy）；清洗后 &lt; 500 字当瞬时失败

细节见 `2026-09-09-compaction-full-replace-design.md` 的组装与「输入降级」节。

### 2.2 Layer 0.5 跨压 rewind（已交付）

1. `compact_full_replace` 在拟合 / `replace_items` **之前**调用 `chat.capture_rewind_history(&items)`，`items` 是 compact **开始**时的完整 live，不是组装后的骨架，也不是拟合后的结果。
2. `merge_rewind_history(archive, live)`：archive 空则整份 live；否则保留到最后一条已归档 User，再按重叠合并同一 prompt 的 assistant/tool 增量以及更新的 User；跳过 System / env / SessionMeta / 所有 SystemReminder。working tail 是预算后缀，合并时取最长 `archive_suffix == live_prefix`，禁止盲拼接。
3. sidecar 原子写（compact capture：tmp+rename）。`/rewind` 把 sidecar 当作 journal 一等文件（tmp + backup + `history_applied`）；未标记 applied 的崩溃恢复必须回滚，不能 `finish_committed`。列入 `session_artifact_paths`。
4. `/rewind` picker 与 `run_rewind` 查 `overlay_live_envelope(merge_rewind_history(archive, live), live)`。
5. 截到 target User 之前写回 live；`commit_rewind` 同步截断 sidecar。
6. 工作区文件仍不恢复。

| 操作 | 结果 |
| --- | --- |
| compact 后 live JSONL | 通常只剩最后一条 User + tail / 摘要 |
| `/rewind` picker | 列出 sidecar∪live 里的 User（含 u1/u2） |
| picker 选中 prompt_index 为 2 的那一轮（含压掉的轮次） | 成功；live 截到 u2 之前 |
| 工作区文件 | 不恢复 |

## 3. Layer 1：何时压

统一预采样闸，放在 `process_conversation_turn` 每次 loop 顶部、`build_request` 估点之后、`submit` 之前。工具跑完 `Continue` 回到同一套闸，不另写工具后 compact 现场。413 / `is_context_overflow_hint()`（含 `SamplingError::ContextWindowExceeded`）当作 Hard 的估计偏差兜底。输出上限 `MaxTokensTruncation` 不 compact。无 tool_calls 的 Completed 若 persist 后 `ledger.effective_input_tokens` > 窗口，走 Hard 并 `continue` resample（见 §11 H4）。

`CompactPolicy::begin_prompt` **只**在 `process_conversation_turn` 入口、与 `rewind.begin_prompt` 并列调用一次。禁止放进 sample / tool loop（否则 Turn 会在同 Prompt 下一次迭代被清掉）。

闸门 occupancy（`current_estimate`）取

```text
max(ledger.effective_input_tokens(request.input_tokens()),
    request.input_tokens(),
    request.conservative_input_tokens())
```

有权威 `total_tokens` 时 `effective` 已是权威基线 + 自上次 response 的增量；再与本次请求 bytes/4 和 conservative 取 max，避免低估把 Hard/Auto 漏掉。Header `emit_usage` 继续用 `effective_input_tokens(items_estimate)`，与闸门同一 ledger，不另造口径。

两个触发：

| 触发 | 条件 | 被谁挡住 |
| --- | --- | --- |
| Auto | `should_auto_compact(occupancy, window, 85)` | Sticky、Turn。`successful >= 1` 时还要求 `occupancy > last_after`（有新内容） |
| Hard | `occupancy > context_window` | Sticky、成功次数、无进展。**不看 Turn**。`successful >= 1` 时还要求 `occupancy > last_after` |

同一轮 loop 里 `auto \|\| hard` 只调用一次 `compact_chat`。

成功次数：每条 Prompt 最多 **2** 次 `CompactOutcome::Compacted`。第二次还要求上一趟 `after_tokens < before_tokens`（有进展）。`NothingToCompact` / `Failed` / `Cancelled` 不占成功次数。取消结束 turn，不 suppress。

**防循环（修订后）：** 16k tail + AGENTS 在小窗上很容易仍 ≥ 85%。禁止「无增长立刻再 Auto」（`occupancy <= last_after`），**允许**工具结果 / 权威用量上升后再 Auto。`last_after` 与闸门同一套 occupancy（含 conservative），避免中文 conservative 高于 ledger bytes/4 时无新内容也立刻再压。这与 Grok 每次采样前 `check_auto_compact_needed`、成功后清 suppress 对齐；增长门替代旧的「Auto 终身一次」。Hard 覆盖整窗与 413 / 上下文超限，不覆盖输出长度上限。

**为什么 Hard 要 `occupancy > last_after`：** `reseed_after_compaction` 后 ledger 仍可能 ≥ 窗口。没有「有新内容」约束时，第一次 compact 的 `continue` 会立刻 Hard。

### 3.1 CompactTurnState::allow

```rust
pub const MAX_SUCCESSFUL_COMPACTS_PER_PROMPT: u8 = 2;

pub fn allow(&self, trigger: CompactTrigger, suppressed: u8, current_estimate: u64) -> bool {
    if suppressed == SUPPRESS_STICKY {
        return false;
    }
    if trigger == CompactTrigger::Auto && suppressed == SUPPRESS_TURN {
        return false;
    }
    if self.successful >= MAX_SUCCESSFUL_COMPACTS_PER_PROMPT {
        return false;
    }
    if self.successful >= 1 && !self.made_progress() {
        return false;
    }
    if self.successful >= 1 && current_estimate <= self.last_after {
        return false;
    }
    true
}
```

`successful >= 1 && current <= last_after` 对 Auto 和 Hard 同样生效。旧代码把 Auto 在 `successful >= 1` 时直接拒掉，那条删除。

## 4. Layer 1：失败怎么停

会话级 `CompactPolicy`（`Arc`，跟 `TurnCtx` 走；内存-only，不写 sidecar；进程重启当 None）：

| 档 | 何时 | 清掉 |
| --- | --- | --- |
| None | 默认 | — |
| Turn | 空摘要、退化、5xx、timeout、缺 System 等瞬时失败 | 下一条 Prompt 的 `begin_prompt` |
| Sticky | 阶梯用尽仍 overflow、压完拟合后请求估计仍 > 窗口、Hard 触发时 `NothingToCompact`、手动 `/compact` 的 Size 失败 | rewind 成功、`SetModel` 成功、手动 `/compact` 得到 `Compacted`（若拟合后仍超窗则立刻再 sticky） |

- 手动 `/compact` 忽略 suppress 去跑；不走 `CompactTurnState`
- Turn 档仍允许 Hard；Sticky 时 Auto 和 Hard 都不试
- 不引入 credit / auth 档
- `Failed { message, kind }`：`CompactFailKind::Transient` / `Size` 由阶梯旗标赋值，不解析 message 字符串

## 5. Layer 1：压完怎么装得下

顺序必须是：

1. `assemble_compacted_history_with` + `splice_session_meta` + `apply_environment_context` → `new_items`
2. `ctx.chat.capture_rewind_history(&items)` — compact **开始**快照
3. 拟合 `new_items`（无 LLM）
4. `replace_items(fitted)` → `reseed_after_compaction` → `after_tokens`

拟合估点用候选 items + tools + extension 合成 `ConversationRequest`，再 `estimate_request_token_budget`。**禁止**拟合循环读压前 `ledger.effective_input_tokens`（此时尚未 replace / reseed）。

拟合步骤：

1. 请求估计 ≤ 窗口：原样提交
2. 否则 `fit_skeleton_working_tail`：只收缩 last User 与 continuation 之间的 keepable working tail（与 summarizer Fitted 同款 `fit_conversation_to_budget`：整轮丢最旧、不拆 tool 对、必要时截断末轮文本）；保护 last User + continuation，以及 AGENTS / runtime / env / session_meta
3. 仍超：`drop_extra_compaction_reminders`（丢掉 AGENTS / runtime 前缀的 reminder；continuation 摘要留下）——第二道阀
4. 提交拟合后的骨架。若请求估计仍 > 窗口：本次仍算 `Compacted`，调用方 `suppress_sticky`

成功路径不再整段 `drop_working_tail`；`drop_working_tail` 仅作辅助 / 测试保留。组装时的 16k `select_working_tail` 预算不变。

`after_tokens`（事件 / `record_success`）保持 replace+reseed 后的 ledger 口径。Sticky「骨架仍超窗」看拟合循环的**请求估计**，不要拿 ledger `after_tokens` 和窗口比。`SessionEvent::CompactionCompleted` 字段形状不变（只发 `before_tokens` / `after_tokens`）；`request_tokens` 仅内部给 sticky 判定。

## 6. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 防循环 | 总成功 ≤ 2 + 第二次 `after < before` + **Auto/Hard 在 `successful >= 1` 时都须 `occupancy > last_after`** + 拟合后仍超窗 Sticky | 只拆 `compacted` 布尔会在 `continue` 后立刻重入；旧「Auto 终身一次」会在 85%～整窗之间把同轮工具回填漏掉（§11） |
| 闸门位置 | 只放采样前；工具后 `Continue` 复用；Completed 且 occupancy > 窗则 Hard+continue | 比 Grok 三现场简单；Hard 仍覆盖 Turn suppress 与截断收轮 |
| Hard vs Auto | Hard = occupancy > 整窗，忽略 Turn；Auto 可在用量上升后再次 ≥ 85% | 对齐 Grok 可重入 85% Auto + 整窗 preflight；Occupancy 取 ledger/请求估计/conservative 的 max |
| suppress | 会话级 Turn / Sticky，无 credit/auth；内存-only | nanobuild 没有账号闸；size 必须跨 Prompt |
| 骨架超窗 | 先结构化 fit tail，再丢 extra reminder，不回滚摘要 | 无 LLM；与 summarizer Fitted 同切点；16k assemble tail 仍保留 |
| 拟合估点 | 候选 `ConversationRequest`，不读 ledger | 拟合发生在 replace/reseed 前 |
| capture | compact 开始的 `&items` | 捕获骨架会丢掉 u1/u2；捕获拟合后会丢掉 tail |
| 跨压 rewind | sidecar JSONL（已实现） | 不抄 Grok checkpoint；与闸门正交 |
| Failed kind | 阶梯旗标，不解析 message | 避免中英文案耦合 |

## 7. 非目标（禁止再塞）

- 改 85% 阈值、改 16k working tail 预算
- two-pass / prefire / 后台 summarizer
- 把 5 节 prompt 扩到 9 节 Grok prompt（含旧「+2 节 / 第 4 刀」延后项）
- 远端 compact、token-budget 换窗
- Grok `segment_*.md` / updates.jsonl replay
- rewind 恢复工作区文件
- 专用 compaction 模型；执行 summarizer 返回的 tool_calls
- 改 TUI transcript 回放
- 改 `CompactionCompleted` 字段形状
- 把 Sticky 写进 sidecar / 跨进程恢复
- 重做或回滚已落地的 `merge_rewind_history` sidecar

## 8. 第 2 / 3 层

**第 2 层（已落地）：** 结构化 verbatim / fitted / lossy 请求；末尾 User 挂 5 节指令（可选 `/compact` 焦点）；会话 tools + `tool_choice=none`；骨架 overflow 用 `fit_skeleton_working_tail` 再丢 extra reminder。Fitted 预算 `window − 32_768 − tool_tokens`，Lossy `window×70% − tool_tokens`；一档一次 fit，不加档内循环。开启新一轮的 User 入列时先 `fill_missing_tool_results` 写回 live，再 append；compact 只 pop 末尾未完成的 Assistant `tool_calls`。细节见 `2026-09-09`「输入降级」与本文 §5。

旧「在 5 节上加 Constraints and Decisions、Pending Work；输入阶梯第 4 刀」**不是**本层，仍延后；有「摘要丢约束」实测再开。

**第 3 层（默认不开）：** 同步 two-pass，再考虑 75% 后台 pass-1。没有 two-pass 就做 prefire，等于提前跑一次会过期的整段摘要。仅当 compact 阻塞采样成为实测痛点才启动。

## 9. 与旧规格的关系

本文取代 `2026-09-09-compaction-full-replace-design.md` 中：

- 「每条 Prompt 最多成功 compact 一次」防死循环合同
- 「确定性失败置本轮 `auto_compact_suppressed`」单 bool 语义

该文的 full-replace 判定、骨架组装、working tail、结构化摘要阶梯、跨压 rewind sidecar 合同仍然有效；读闸门与 suppress、骨架 fit 时以本文为准。

## 10. 测试合同（Layer 1 / 2；§11 新增项待实现）

第 1 层闸门 / 拟合与第 2 层骨架 fit 的回归钉（从执行方案蒸馏；名称以仓库现状为准）：

1. `compact_turn_state_allow_table`（lib）：None+Auto 允许；Turn+Auto 拒、Turn+Hard 允；Sticky 全拒；`successful=2` 拒；`successful=1` 且 `after≥before` 拒；有进展且 `current>last_after` 时 **Auto 与 Hard 都允**；`current≤last_after` 时 Auto/Hard 都拒。
2. `auto_then_tool_overflow_compacts_second_time`：85% Auto 成功 → 工具写出超窗 → 同 Prompt 第二次 compact → Completed。
3. `auto_then_tool_refill_past_threshold_compacts_second_time`（新增）：85% Auto 成功 → 工具回填使 occupancy ≥85% 且 ≤ 窗口 → 同 Prompt 第二次 **Auto** compact → Completed。不得要求先超整窗。
4. `hard_preflight_without_413_when_estimate_exceeds_window`：估计 > window 则首次采样前 compact，不得先付 413。
5. `fit_shrinks_working_tail_when_assembled_exceeds_window`（+ chat `fit_skeleton_*`）：组装超窗时结构化收缩 working tail；live 仍可保留被截断的 Assistant/Tool；last User + continuation 必须留下；**不得**改写 rewind sidecar 里压缩前的 tool id / 旧 assistant/tool。
6. `sticky_size_failure_skips_auto_on_next_prompt`：Size 失败后下一条 Prompt 不再因 85% 打 summarizer；rewind / `SetModel` / 成功手动 compact 可清 sticky。
7. `auto_compact_does_not_reenter_while_still_over_threshold`：85% compact 成功后骨架仍 ≥85% 但 occupancy **未增长** → 下一次 loop 直接采样，不得立刻第二次 Auto。
8. `context_overflow_compacts_once_then_resamples`：413 → 一次 compact → 再采样成功（仍只要一次 compact；另有「两次」用例，勿把本条改成两次）。
9. `max_tokens_truncation_hard_compacts_and_resamples`（新增）：`SamplingError::MaxTokensTruncation` 走 Hard compact + continue，不得直接 `TurnOutcome::Error`。
10. `complete_over_window_without_tools_hard_compacts_and_resamples`（新增）：persist 后 occupancy > 窗口且无 tool_calls → Hard compact + continue，不得以残缺文本 Completed。
11. `tool_result_prompt_text_clamped_to_cap`（新增）：写入历史的 tool result `content` 超过 `MAX_DISPLAY_BYTES` 时截断并带标记；TUI display 口径不变。

另：`auto_failure_still_allows_hard_compact`（Turn suppress 后 Hard 仍可压）闸门逻辑已实现（`Failed{Transient}` → Turn；Hard 仍 `allow`），但 **integration 测试未加**：`--test turn_loop` 链的是非 `cfg(test)` lib，退化摘要重试每次睡 3s，无法在超时内构造。相关路径由 allow 表 + Transient suppress 单测覆盖。

## 11. 2026-09-21 闸门修订（现场 77K/56K）

### 11.1 为何初稿没写成洞

Layer 1 初稿把「Auto 每 Prompt 一次」写成**防循环特性**，不是待证风险：

- §6 旧行：16k tail + AGENTS 压完后仍可能 ≥ 85%，`continue` 会立刻烧掉第二张票，所以第二票只留给「工具再灌爆**整窗**」的 Hard。
- 测试 `auto_compact_does_not_reenter_while_still_over_threshold` 把「压完仍 ≥85% 且未增长 → 不再 Auto」钉成正确行为，没有第二条钉「压完后用量上升且仍 ≥85% → 必须再 Auto」。
- `auto_then_tool_overflow_compacts_second_time` 只覆盖回填**超过整窗**，不覆盖 85%～100% 这段。
- 对照 Grok 时对齐了整窗 `check_preflight_overflow`，没有把 Grok 成功压缩后清 `SUPPRESS_NONE`、每次采样前再跑 `check_auto_compact_needed` 写成合同。Codex MidTurn 在 `token_limit_reached` 且仍 follow-up 时可循环压缩，同样没写进闸门。
- 默认 `DEFAULT_CONTEXT_WINDOW = 256_000`，16k tail 约占 6%。用户 `context_window = 56000` 时 16k tail 约占 29%，加上 continuation 摘要（现场约 11K）和并行 `read_file`，同轮会重新摸到 85% 却摸不到 Hard。
- 本地 `bytes/4` 与服务端 `total_tokens` 可差约 40%（现场 54003 vs 76636）。闸门看偏低估计，header 看权威总量。
- 兼容服务端常把超窗收成 `finish_reason=stop` + 残缺文本（现场最后一条 assistant 为字面量 `` `<tool_call>` ``），不走 413，Hard overflow 兜底进不去。

2026-09-21 会话 `01a0c299-11cc-7e53-841c-5026013493a1`：compact **已成功**（continuation + 1.6MB rewind sidecar），同轮并行 read 回填后 sidecar `authoritative_total=76636`、`estimate_at_last_response=54003`、窗口 56000，Worked 收轮。

### 11.2 必须修（本修订范围）

| ID | 洞 | 合同 |
| --- | --- | --- |
| H1 | Auto 在 `successful >= 1` 时直接拒，85%～整窗无压缩 | §3.1：`successful >= 1` 时 Auto/Hard 都只要求 `occupancy > last_after` + 各自阈值。无增长仍禁止再 Auto（H1 不得破坏「无增长不重入」） |
| H2 | 闸门用偏低 `bytes/4`，header 用权威 `total_tokens` | occupancy = max(effective, request.input, request.conservative)。`RequestTokenEstimate::conservative_input_tokens()` 公开 |
| H3 | 上下文超限 Fatal 不走 Hard；输出上限被误当成溢出 | `ModelContextWindowExceeded` → `SamplingError::ContextWindowExceeded`，`is_context_overflow_hint()` 为真，允许 Hard 则 compact + continue。`StopReason::MaxTokens` / `MaxTokensTruncation`（配置的输出上限）结束本轮，不 compact |
| H4 | 无 tool_calls 的 Completed 已超窗仍 `Worked` | `persist_sample_response` 之后、判 Completed 之前：`ledger.effective_input_tokens` > 窗口且 `allow(Hard)` → compact + continue。仅 conservative 超窗的有效完成保留，不 resample |
| H5 | `read_file` 等 `prompt_text` 全文进历史，display 才 `MAX_DISPLAY_BYTES`（16KiB） | 写入 `ToolResultItem.content` 前用 16KiB **head/tail**（`truncate_head_tail`）+ 中段截断标记。bash 32KiB 再夹到 16KiB 时仍保留 stderr / 退出码所在的尾部。默认 1000 行大文件不再单条 ~40K |

H1+H4 同时需要：现场若在最后一次采样前 occupancy 已 ≥85%，H1 会先压；若低估导致仍送出超窗请求并「成功」收轮，H4 在 persist 权威用量后补压并 resample。

### 11.3 记录但不改（本修订非目标）

| ID | 现象 | 原因 |
| --- | --- | --- |
| D1 | Size-fail 立刻 Sticky，同轮 413 Hard 也被挡住 | `compact_chat` 同一条阶梯再跑仍会 Size-fail。Sticky 语义保留。下一条 Prompt 仍须 rewind / `set_model` / 手动 `/compact` |
| D2 | Fitted 预算 `window − 32768 − tool_tokens` 在 56K 窗上极窄 | 小窗上 Verbatim/Fitted 常 skip-on-estimate，Lossy 才是有效档。不改 32K reserve、不改 16k working tail |
| D3 | 无 Codex PostTurn（仅收轮后压、不 resample） | H4 在超窗时 resample，已覆盖「Idle 红字 77K/56K」的超窗子集。≤ 窗但 ≥85% 的收轮后压缩下一轮 Auto 会做（`begin_prompt` 清 Turn、successful 归零） |
| D4 | Grok `apply_turn_request_pruning`：过半窗 soft-trim **旧** tool result | 比 H5 单条顶更能抑制「很多条 14K read」。单独做请求侧 prune，不塞进本修订 |
| D5 | Grok 从 413 元数据回写 `context_window` | `SamplingError` 无 `model_metadata`。加字段再回写是 sampler 合同，另开 |

### 11.4 与 Grok / Codex 对齐后仍明确不做

- two-pass / prefire / 后台 summarizer（Layer 3）
- Codex `start_new_context_window` token-budget 换窗
- 取消总成功 ≤ 2（小窗上仍要硬顶，防 Lossy 压不瘦时循环）
- 改 85% 阈值或 16k working tail 预算
