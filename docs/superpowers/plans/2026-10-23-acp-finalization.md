# ACP 最终验收修复与完整交付计划

**Goal:** 在现有 `codex/acp-agent` 工作树修复 2026-10-23 验收报告的全部确认问题、验证未证实候选、补齐缺失实现与真实联调，并重新执行原 spec 的完整 24 组验收。不得缩减范围。
**Spec:** `docs/superpowers/specs/2026-10-14-acp-agent-design.md`；原施工计划 `docs/superpowers/plans/2026-10-14-acp-agent.md` 继续有效。
**输入报告:** `/private/tmp/acp-final-acceptance-20261023/验收报告.md`、同目录 protocol-review.md、auth-backends-review.md、requirements-matrix.md 与全部原始日志。
**Baseline:** `af0fc8142f9f9ee9342421e9a8e2d7c99ca8195b`；工作树 `/Users/wjs/work/ossp/tandrio/.worktrees/acp-agent`；保留 nanobuild 名称和已有未跟踪目录。
**Architecture:** 继续复用唯一 SessionHandle/actor/sampler；在现有预算、回执、凭据和后端接口上补齐所有权，避免平行状态机；协议 SDK 类型不进入 tools/shell/chat/sampler。

## Global Constraints

- 用户已明确授权全部修复、缺失实现、测试和联调，现有 spec/设计是约束；无需再次请求设计或基线失败确认。例行可逆实现决策写 Ruling，持续执行。
- 不缩减原 24 组与真实 IDE/provider/shared-terminal/remote-helper 验收；fixture、官方 SDK、真实 IDE、真实 provider、真实后端分别记证据。
- stdout 只含 ACP；API key、MCP env/headers、私有 helper 状态不进协议错误、日志、模型或历史。内部 provider 错误分类、overflow/retry 保持准确。
- 无凭据也能纯配置 initialize，零生成/发现 HTTP；实际 login/begin_turn 校验凭据。logout/overlay/运行中旧许可的快照合同保持。
- v1 response 与 v2 idle 只有真实写出或实际 transport 终止后才能归还对应租约、源 credit、生命周期 guard。超时不是写出、不是丢弃、不是进程停止。
- 所有 SDK raw/parsed/batch/outgoing/retained journal 分配接同一 512 MiB 内容预算，outbox 1024 项/128 MiB，控制保留 32 项/256 KiB 包含于总额；限额前预留、实际所有者释放。
- frame 128 MiB，合法 32 MiB 单图/64 MiB 总 raw/20 图、2 MiB text/4 MiB metadata/256 块继续支持；不得用极小 frame 或禁用 batch 回避问题。
- 每连接驻留 16 会话/前台 4；每会话 16 交互/每连接 64 reverse RPC。短 RPC 30 秒不适用于命令完成或用户权限等待；输出停滞 30 秒、清理软5/硬30秒。
- 双 fs 文本保持编辑器来源，目录/二进制用同 namespace 的可信补充后端；非共享远端不凭本机同名路径证明安全，不假称 CAS，不弱化 Deny/敏感路径/sandbox。
- 新用例先确认行为 RED，再实现和验证 GREEN；保留真实故障断言，不靠放大 sleep/超时、删除断言、allow warnings 或假 fixture bool 通过。
- 一个生产实现者独占写入；其他代理只能只读准备。每任务独立 spec+quality 审核、仅提交该任务验证文件；不 push/merge，不改 main，不误删用户 worktree。
- 固定 Rust1.88 和 Cargo.lock，优先 `/private/tmp/acp-cargo-low-disk`（可执行文件），编译缓存可低 debug、不改断言。未跑/失败写实，全部门槛通过才标完成。

## 文件责任

| 任务 | 主要责任路径 |
|---|---|
|1|sampler actor/events/retry/stream 错误边界、对应回归；必要 protocol neutral 错误 DTO |
|2|nanobuild config/acp_factory/acp_auth/acp_login/main、ACP auth_wire/auth、进程/PTY测试 |
|3|acp session/agent/subagents/projection/resources/session_lifecycle，SDK/gateway 最小真实终止确认接口及受影响 shell 中立回执、CLI 实际退出/history writer 关闭接口、对应测试 |
|4|vendor SDK incoming/outgoing/batch、acp sdk_transport/transport/gateway/limits、protocol 共享预算、typed handler 所有权接缝及 sampler HTTP 缓冲边界和预算测试 |
|5|acp client_terminal/resources、必要 tools/mcp helper 生命周期接口、terminal测试 |
|6|tools backends、acp client_fs/gateway/factory、mcp workspace transport、nanobuild config/acp_factory/service、后端测试 |
|7|tools interaction/pattern/ask_user、acp interaction/auth、nanobuild acp_auth/acp_login、mcp interaction/scope/client/transport及必要SDK诊断边界，真实反向交互测试 |
|8|method_matrix/common/fixtures、全部实际红测试对应所有者、全 workspace clippy 必要修复 |
|9|scripts/acp_interop.py/reference_client、真实IDE隔离driver、远端临时部署、docs/acp、原计划进度与24组证据 |

## Task 1: provider 错误去密（ACP-01）

- [x] 复核 401 合成 key 复现与 sampler→shell→ACP 错误路径，确认 HTTP/stream/retry/transport/error_code/Debug 的公开与内部边界。
- [x] 在自然错误边界增加 RED 回归：v1/v2、短key/headers/query/URL、in-band stream、retry、持久化与高日志等级均不泄漏；保留 status、retry、context overflow 语义。
- [x] 实现 protocol-neutral 去密，避免只修 v1 RPC 或仅过滤单一固定 canary；不让完整原错误进入 durable state 后才脱敏显示。
- [x] 跑受影响 sampler/shell/acp 测试及实际 fixture canary，审核后提交。

## Task 2: 可启动、可认证的实际入口（ACP-02/03/15）

- [x] 无key的空HOME及缺key配置 initialize v1/v2 成功且零HTTP；login准确报 AuthRequired，不建sampler假成功。
- [x] AppCredentialSource 的 NotFound 与启动 loader 一致，保留其他I/O错误；真实纯环境凭据登录成功，不写入假配置。ACP启动前解析错误/非法URL/TOML源片段不得回显API key等秘密，诊断保留安全类别。
- [x] 生产广告 terminal args 与原 `--acp --acp-state-dir` 等支持参数组合原样可用；严格规范化、隐私、显式save和原CLI互斥保持。
- [x] 用实际 initialize 返回参数执行PTY，覆盖 Unicode/backspace/EOF/cancel、配置并发保存；在session/new/list副作用前提供真实AuthRequired门，让现有IDE触发标准authenticate，再允许操作；不得自动login绕过连接撤销。审核后提交。

## Task 3: 写出回执、batch、子会话与 journal（ACP-04/06/12/13/14）

执行拆分（总范围不变，全部通过才标Task3完成）：3A transport/batch/pending lifecycle与完整turn/setup所有权；3B exact-envelope事务、child回执与journal保额；3C实际history退出及Task3整合/stdio验证。各阶段顺序实现、独立审核，3B/3C不能以3A通过而延期出本轮。

阶段状态：3A已通过独立审核及Fix1复审（`abdc3e7..26cd170`，固定Rust1.88关联83/83、同提交Linux20/20）；3B与3C继续执行，Task3整体尚未签收。

- [ ] 同batch两session /help/prompt 不依赖10秒超时推进；gate仅保护精确response绑定/提交，不持锁等batchflush。
- [ ] 最终response及fork/resume写出超时保留 TurnLease/lifecycle guard/tickets/source credit，实际写出或确认关闭才清理并释放；close可重试。
- [ ] SourceCursor 开始/终态提交与出站 admission 事务一致，按现有exact EventWriteToken重入且缓存译码/后缀，失败重试不丢开始、正文、终态、不重复journal；child receipt随实际tickets保留至Written或真实终止。
- [ ] child/public journal在notify前预留payload；成功通知后入队不可再失败，append失败保额并停止消费；不能靠归还source credit制造免费副本。消除ForegroundShare mem::forget，以Weak service边界的可释放pending owner同时持TurnGuard/TurnLease/setup，close重入不互锁。
- [ ] 修复会话实际退出/关闭链中未确认history writer结束就允许恢复的竞态；保持actor采样shutdown与history所有权API的正确职责，不用测试sleep掩盖WriterActive。
- [ ] 最小增加由物理writer完成所有者发布的TransportTermination/receipt确认；取消请求、incoming EOF、Future Drop均不等于writer终止，physical poll_close Pending时必须保额。实际SDK v1/v2故障/重试/batch测试与真实stdio probe，审核后提交。

## Task 4: SDK 全路径内容预算（ACP-05、D04/D31等报告关联项）

- [ ] 为真实raw读取、解析Value/batch、内部排队、自动错误、响应聚合、编码副本建立同一预算所有权，分配前预留；扫描/解析成本有界。
- [ ] 不用脱离生产hook的手动charge单测，不把128MiB frame替代512MiB总预算；确认取消/控制流不会被满额正文饿死。
- [ ] 小限额确定性RED/GREEN与最大合法图片实际SDK帧、密集batch、慢writer、取消/EOF、短写、关闭重试和内存峰值证据。
- [ ] 修复本任务涉及的泄漏、无界map/queue、虚假refund/flush；实际 receipt owner 可退休的完成metadata、控制解析额度都纳入同一总账。sampler 非200/请求编码副本同样在实际分配前预算，保持Task1分类与去密。审核后提交。

## Task 5: 终端命令时限与确认清理（ACP-07/08）

- [ ] wait_for_exit 服从命令deadline/取消，合法长前台及无限后台不受短RPC误杀；create/output/kill/release仍有合理短期限。
- [ ] kill/release 单独记录进行中/已确认/未确认失败，重复调用共享真实回执或重试；错误/超时不能下一次直接假成功。
- [ ] 明确latecreate/断线/超时/多次release/本机helper回收的资源所有者；真实长命令和受控客户端回归，审核后提交。

## Task 6: 同源补充文件后端与完整远端 profile（ACP-09/10）

- [ ] 双fs文本继续用未保存缓冲区，目录/二进制/metadata用可信同namespace native/MCP补充；四能力组合、preview/commit/history一致。
- [ ] 可信 profile.service 真正组装 workspace MCP/helper，支持明确远端namespace；请求meta不能扩权，本机路径不能证明远端权限。
- [ ] 实际Agent配置→远端service→工具→helper执行/状态回传/清理全链，不保留未接线service字段或无条件workspace_mcp=None。
- [ ] 补本地隔离和实际远端后端测试与文档，保留server身份/路径/授权/CAS合同；审核后提交。

## Task 7: 可用安全交互与实际预算（ACP-16及报告候选）

- [ ] 修复已实证的MCP诊断泄密：HTTP bearer/header/query与stdio env从logging notification经rmcp INFO原文进入stderr。明确中立MCP/SDK诊断发布边界，防TRACE通用Value绕过private Debug；覆盖动态会话凭据、SSE/injected真实路径及实际v1/v2，正常工具正文保持。helper原始RPC/transport错误与startup401 challenge是待验证候选，先实证再修，不能把HTTP工具401阴性改报漏洞。

- [ ] 修复已实证的terminal登录完成缺口：实际PTY按广告追加参数save并退出0后，客户端按标准重连/reinitialize，直接重试new/list成功，无需额外agent式authenticate或私有成功信号；与配置/环境凭据、连接grant及logout语义分开，普通启动不隐式绕过授权，初始化仍零HTTP。补v1/v2完整流程、取消/失败/并发/错误provider/config身份和logout回归。

- [ ] 移除占位安全URL，接实际配置授权的URL/登录入口；缺少安全入口时明确SecureInteractionUnavailable，不向form/chat索密。
- [ ] 验证并修复pattern编译的连接scope/预算/worker配额接线、provider set取消与terminal lease增长候选；结论和证据明确。
- [ ] 实际QuickJS进程、真实stdio/HTTP/injected MCP反向elicitation、form/url/fallback/cancel/late completion/logout路径，审核后提交。

## Task 8: 全方法执行器、39个红测试与严格质量门

- [ ] 修复真实IDE v1普通prompt用户正文重复：v1 Client已显示本次输入，不再将root live PromptStarted重复发user_message_chunk；v1历史用户回放、v2插入回执/live用户回显、子会话输入和本地命令持久化/投影身份合同保持。验收按实际用户/助手DOM逐条核对正文，不用全页关键词计数代替。

- [ ] 修复真实IDE选择reject_once/reject_always而未发送session/cancel时仍返回stopReason=cancelled的语义合并：保留工具Denied/后续Skipped、停止本回合且不执行被拒绝写入，协议取消与权限拒绝分开；沿shell中立结果和v1/v2终态验证，不仅在wire根据文案猜测。

- [ ] 全方法矩阵真正对每个declared method运行成功/非法参数/状态/未知资源/取消/能力安全合同；通知零响应按ID/实际协议行为验证，不读手填bool当结果。
- [ ] 完整消费原39失败及3个ignored入口；诊断并修复其根因/过期fixture，保留用户可观察语义与确定性调度。
- [ ] 修复严格Clippy所有触及workspace必要项，不能用大范围allow、禁用target、仅串行或删除测试绕过。
- [ ] 默认完整 workspace/alltargets/no-fail-fast、fmt、严格clippy全通过，记录资源峰值和真实命令，审核后提交。

## Task 9: 真实联调与24组重新签收

- [ ] 使用隔离IDE profile真实UI发prompt，完成v1文本/工具/4权限/取消/未保存文件/终端/模型/思考/load-resume；v2官方SDK全生命周期，不伪造IDE支持。
- [ ] 读取已有配置凭据仅在受控进程内实际provider验证文本/工具/图片/thinking，证据不含密钥/payload；客户端不支持的能力实际验证fallback。
- [ ] 共享terminal-only及非共享namespace的helper真实临时部署/收发/断线/清理，记录客户端版本与实际caps。用户已指定使用本机Docker Linux容器替代144外部主机；Agent不得靠本机同名路径证明容器权限，service/helper在容器内真实执行。
- [ ] 更新全部24组逐条方法/字段/caps/运行时/测试/interop矩阵，补齐Task1-8引入或遗留缺口；重复原全workspace质量门。
- [ ] 最后独立整分支审核，修复确认问题后精确重验；全部完成才更新原计划完成状态，保留工作树，不推送/合并。

## 2026-10-26 用户确认的批次与最终提交规则

- 沿用当前acp-agent工作树；原spec、plan、24组全文/范围不变。阶段聚焦结果不能填最终PASS。
- 修复阶段只运行对应真实RED/GREEN和明确受影响的必要回归；接口稳定后合并相关targets为一次默认并发批次。同源码/命令/工具链/能力环境的已绿结果不无故重跑；新修改、失败或明确覆盖缺口才重验，并写原因。无需每次“单项→12项→全target→再12项”重复。
- 全部实现、测试驱动、联调驱动和静态文档输入稳定并完成必要审核后冻结一个最终verified_revision。最终质量门、各类真实联调及24组证据必须全部对应该提交与准确binary/source归档hash；不拿旧阶段SHA代替。收证和生成汇总不改变验收对象。若发现需改代码/测试驱动，则新提交重新冻结，旧结果降为阶段证据，最终门在新提交完成。
- 最终合并批次覆盖实际CLI/helper/service/reference构建、workspace/all-targets/no-fail-fast、fmt/严格clippy、Python驱动、60方法执行、各协议stdio/官方SDK、真实IDE/provider/共享terminal-only/Docker helper及24组全部合同。每项保命令/退出码/环境/版本/能力/准确提交、原日志和未验证项；未跑/失败/缺证据不得PASS。
- Linux全部本机Docker：固定quality镜像、只读已提交源码归档、独立cargo/target卷；当前runner需--quality-image。不得转SSH源码上传。
