# 子代理 TUI 显示

- 日期：2026-10-12
- 状态：V1 已实施。工具合同、状态词和 `/agents` 列表以 [MultiAgent V2 设计](2026-11-18-multiagent-v2-design.md) 第 3、5、8 节为准。
- 范围：交互式 TUI 里父 scrollback 的子代理行、`/agents` 列表，以及按回车打开的子代理记录画面。

本文保留 V1 设计记录。父 scrollback 单代理一行、独立等待行、子记录隔离和只读交互仍适用。现行 TUI 采用 V2 六种状态词和树形代理列表。任务引号跟随快照，运行中 `steer` 受理后可更新引号，`queue` 等到下一轮接手才更新。

本说明只改人看到的画面。`spawn_subagent`、`send_subagent_message`、`wait_subagent`、`interrupt_subagent`、`list_subagents` 的参数、返回值和父转录里的 `SubagentNotice` 保持 `docs/superpowers/plans/2026-10-08-subagent.md` 的合同。headless 的 stderr 生命周期和 stdout 父最终文本不变。

它替换该计划第 7 节里这两句显示决定：父转录中的 `SubagentNotice` 画成独立通知卡片；`/agents` 按字段逐行展开 ID、状态、驻留、可再加载、世代和摘要。计划里的工具、通知持久化、压缩、权限和只读列表仍然有效。

## 1. 目标

父 scrollback 里每个子代理只占一行。这一行停在它出现的位置，并就地更新状态。任务用第一句认人，不把十六进制 id 或工具 JSON 铺在父画面上。

选中这一行按回车，当前窗口的滚动区换成该子代理自己的记录。`Esc` 回到父 scrollback，选中仍停在这一行。父会话、输入框和底部状态栏不切换。

`/agents` 仍是只读列表。选中一行再按回车，打开同一幅子记录。

## 2. 父 scrollback

### 2.1 一行的样子

行首使用现有工具卡的 `◆`。`spawn_subagent` 没有单独的短标签，动词固定为 `Subagent`。引号使用 `“` 和 `”`。任务文本取该段消息的第一行，去掉首尾空白；一行放不下时用现有省略号截断。没有任务文本时不画引号。

正在执行，并且已经有最近一次工具动作：

```text
◆ Subagent  running  “看一下认证中间件”  · Read src/auth.rs
```

这一段同时又有追加投递时，投递方式跟在动作后面：

```text
◆ Subagent  running  “看一下认证中间件”  · Read src/auth.rs  · steer
```

片段顺序固定为状态、任务引号、最近动作、投递方式。某一段不存在时，它两侧不留下空的 `·`。终态不保留 `steer` 或 `queue`。快照状态仍是 `Pending` 时，父行和 `/agents` 都显示 `running`。该段尚无工具动作时，不留空的动作 `·`。

终态：

```text
◆ Subagent  completed in 43s  “看一下认证中间件”
◆ Subagent  failed in 12s  “看一下认证中间件”
◆ Subagent  cancelled in 5s  “看一下认证中间件”
◆ Subagent  interrupted  “看一下认证中间件”
```

`running` 使用现有工具卡 running 的菱形动效。`completed` 使用成功色。`failed` 和 `cancelled` 使用错误色。`interrupted` 使用结束态的淡色，不用错误色。耗时使用现有思考标题的时长格式，写在 `in` 后面。没有开始时间时不写 `in …`，崩溃恢复后的 Interrupted 属于这种情况。

最近动作只来自子代理当前段最后一次已开始的工具：现有工具短标签加一个短目标，例如 `Read src/auth.rs`、`Run cargo test`。子代理的正文、思考和工具输出不进入父 scrollback，也不变成父助手文本。

同一 `agent_id` 在父 scrollback 里只有一行，表示当前这段。新的一段把这一行改回 `running`，引号换成新任务的第一句，耗时重新计算。合并进当前段的 steer 不新开一行，引号仍是当前段的任务。已经结束的段落留在子记录里，也留在父转录的 `SubagentNotice` 里，但不再另画通知卡。

### 2.2 五个工具在画面上的归宿

模型仍收到原来的 JSON。父 scrollback 不再把这五个调用画成通用工具卡。

| 工具 | 画面 |
| --- | --- |
| `spawn_subagent` | 调用开始时先占住位置。接受成功后，这个位置显示为 `running` 行。后面的父输出不能插到它前面 |
| `send_subagent_message` | 更新该子代理已有的行。新段回到 `running`，引号换成新任务第一句。steer 或 queue 以淡色接在行尾，例如 `· steer`。当前段还在跑、只是合并了 steer 时，不改引号 |
| `interrupt_subagent` | 不另起一行。该段取消后，已有行变为 `cancelled` |
| `wait_subagent` | 单独一行，见下节。它不代表某一个子代理 |
| `list_subagents` | 不进入 scrollback |

失败的调用仍在原位置留一行错误，使用现有工具失败的样式，正文是给人看的错误，不是原始 JSON。`NotResumable` 写 `not resumable`。

### 2.3 等待行

等待开始：

```text
◆ Subagent  waiting
```

返回后改为：

```text
◆ Subagent  wait finished
```

超时写 `wait timed out`。被父输入打断写 `wait interrupted`。这一行不能打开子记录。各个子代理的结果已经在它们自己的行上。

### 2.4 选中与回车

这一行可以选中，选中样式与工具卡标题相同。scrollback 拥有焦点时：

- 第一次单击只选中。
- 已经选中时按回车，或在已选中的行上松开鼠标，打开第 4 节的子记录。
- `←` 和 `→` 不打开子记录，也不折叠这一行。父画面没有可折叠的正文。

输入框拥有焦点时，回车仍把输入提交给父会话，即使某一行处于选中状态。

从历史恢复时，这一行放在该子代理 `spawn_subagent` 调用原来的位置。spawn 调用已被压缩掉时，放在该子代理最新一条 `SubagentNotice` 的位置，仍然每个 `agent_id` 只留一行。任务引号优先用快照里的任务第一句；快照没有时，用历史里仍在的 spawn 或 send 参数的第一行。通知正文是结果，不用作任务引号。两者都没有时不画引号。

## 3. `/agents`

弹出卡片的标题仍是 `Subagents`。数据顺序与 `snapshots()` 相同。每个子代理一行，不再一个字段占一行。

```text
Subagents
  Running    “看一下认证中间件”   · Read src/auth.rs
  Completed  “补测试”            resident
  Failed     “查配置”            config source missing
```

状态词与第 2.1 节相同，并使用同样的颜色。正在跑且有最近动作时，行尾是该动作。否则驻留中的行尾是 `resident`。有再加载失败时，行尾是现有的稳定原因，例如 `config source missing`；不显示原始代号、密钥或配置正文。这三项同时存在时只显示最具体的一项，顺序是：最近动作、再加载原因、`resident`。

没有子代理时仍是 `No subagents`。上下键和 `j` / `k` 移动高亮，高亮使用现有列表选中底色。`Esc` 关闭卡片。

选中一行按回车，先关闭这张卡片，再打开第 4 节的子记录。卡片里不能关闭子代理，不能发送消息，也不能切换整个会话。`/agents close` 仍不是命令。

## 4. 子记录画面

### 4.1 打开和返回

子记录替换当前窗口里的滚动区，不替换会话、输入框、底部状态栏，也不新开一条线程。顶上一条是任务第一句和状态：

```text
看一下认证中间件 · running
```

宽度够时，右侧用淡色显示 id 的末尾若干字符，例如 `…fd156033`。放不下时先省略 id。

下面使用现有 scrollback 绘制子会话自己的用户任务、思考、工具卡和助手正文。驻留且事件还在继续时，画面继续往下长。打开时已经卸掉的子代理从它的会话文件只读回放，不再更新。画面开着时才卸掉的，保留已经画出的内容，不再追加。文件不存在、还没写出，或路径不能安全打开时，滚动区显示：

```text
No transcript
```

`Esc` 关闭子记录，回到父 scrollback，选中停在打开它的那一行。从 `/agents` 打开时，卡片已经关闭，`Esc` 同样回到父 scrollback，并选中该子代理的行；父 scrollback 里还没有这一行时，只关闭画面。

### 4.2 输入和权限

输入框始终属于父会话。在子记录画面里打字，字符仍进入父输入框。回车把内容提交给父代理，不交给子代理。让子代理改变方向仍由父模型调用 `send_subagent_message`。

`Ctrl+C` 保持父会话现有的含义，不取消子代理的当前回合。

子代理的权限询问继续使用父权限卡，盖在子记录上面。回答之后回到子记录，不把它关掉。父回合结束不清掉仍有效的子权限卡。

### 4.3 记录从哪里来

管理器今天独占子会话的事件订阅。实施时要另给 TUI 一份只读镜像：驻留期间跟着子会话事件更新。镜像不能把子文本、子回合结束或子用量发成父会话的 `TextDelta`、`TurnEnded` 或 `Usage`。

子代理卸掉时，如果子记录画面没有打开，丢掉这份镜像。之后再打开，从会话文件回放。画面开着时卸掉，保留已经画出的内容，不再追加，也不在底下再读一遍文件。

回放不跟随符号链接。检查从子会话所在的 `subagents` 目录开始：这个目录本身、它下面的存储目录，以及会话文件路径的每一级，包括文件本身，都不能是符号链接。这个目录以上的祖先，包括 macOS 的 `/var` 和 `/tmp`，不因此拒绝。文件不存在、还没写出或内容损坏时，也显示 `No transcript`，并保留父画面可用。

最近动作、任务第一句和段开始时间需要随状态一起交给 TUI。段开始时间取该段被接受的时刻。最近动作在新的一段开始时清空。

## 5. 明确不做

- 不把父 TUI 换成子代理的整页会话，不用 `Alt+Left` 或 `Alt+Right` 在会话之间循环。
- 不在子记录里提供关闭、发送或插入消息。
- 不把子代理的类型、persona 或模型画进行里。
- 不因打开或关闭子记录而唤醒父模型，也不自动开始新的父回合。
- 不改变 headless 的输出。

## 6. 测试

显示测试放在现有 Tandrio TUI 测试里，用固定宽度画缓冲区，不断言终端主题的具体颜色值，只断言文本、行数和打开关闭后的选中目标。

- 接受 spawn 后，父 scrollback 在该调用处有一行 `Subagent` 和 `running`，引号内是任务第一行。缓冲区里没有 `spawn_subagent`，也没有 `agent_id` 的 JSON。
- 子代理开始读文件后，同一行出现 `· Read` 和目标路径。父助手文本不含子代理正文。
- 该段完成后，同一行变为 `completed in`，位置不变。父 scrollback 不再追加 `Subagent {id} completed` 通知卡。转录项里的 `SubagentNotice` 仍在。
- 下一段 send 把同一行改回 `running`，引号换成新任务。合并进当前段的 steer 不改引号。
- 选中该行按回车后，滚动区出现子会话的工具卡和正文，顶上有任务第一句。输入框提交的文本进入父会话。`Esc` 后父行仍被选中。
- 卸掉之后再打开，内容来自子会话文件，并且不再增长。缺少文件时缓冲区含 `No transcript`。
- `/agents` 每个子代理一行。空列表是 `No subagents`。回车打开子记录并关掉卡片。`/agents close` 仍是无效用法。
- `wait_subagent` 是一行 `waiting`，返回后是 `wait finished`。这一行的回车不打开子记录。
- `list_subagents` 不增加 scrollback 行。
