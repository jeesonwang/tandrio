# TUI `@` 文件提及

日期：2026-09-11  
状态：待审核  
范围：输入 `@` 的工作区文件下拉；路径芯片；提交时把文件内容作为当轮附件读给模型。  
参考：Grok file chip（附加的是文件内容）；Codex `@` / mention 把工作区文件挂到当轮。  
姊妹 spec：`2026-09-11-tui-transcript-chrome-design.md`、`2026-09-11-tui-copy-status-model-design.md`（叠层优先级）、`2026-09-11-tui-session-rename-design.md`、`2026-09-11-tui-queue-pane-design.md`。  
修订：芯片视觉以色值为 `2026-09-16-tui-mention-chip-style-design.md`；谁是芯片、光标整颗跳过、整段删以 `2026-09-16-tui-input-elements-design.md` 为准。§3.3 的 `INPUT_FOCUS` 底 + `FG` 字作废。

## 1. 目标与非目标

### 目标

- 输入 `@` 打开 8 行文件下拉，选中后在输入框里变成路径芯片。
- 提交时会话在采样前读取这些文件，把内容放进当轮模型上下文。
- transcript 与 JSONL User 文本保留 `@path`（可带行号），不把全文渲成 User 条。
- resume 后按路径再读磁盘；文件已变以磁盘为准。

### 非目标

- 全盘索引、ripgrep 内容搜索、图片/二进制内联、拖放文件夹。
- 改 `read_file` 工具本身；附件失败后模型仍可用 `read_file`。
- 把附件写成 JSONL 里的第二份正文。
- `@` 提及 MCP 资源或 Skill。

## 2. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 形态 | 芯片 + 提交时强制已读 | Grok/Codex 都是「模型对着文件内容干活」，不是只塞路径字符串 |
| 名单 | cwd 工作区；git 则 `tracked + untracked` 且尊重 ignore；否则遍历并跳过常见依赖目录 | 刚写未 add 的文件要能 `@` 到 |
| 失败 | 单文件跳过 + toast，不挡整句提交 | 一个坏文件不应卡住发送 |
| 上限 | 每文件（或行号切片）256 KiB UTF-8 | 硬顶，避免一次贴爆窗口 |
| 下拉 | 不算 `modal_overlay_open` | Esc 只关下拉，输入仍聚焦 |

## 3. 下拉与芯片

### 3.1 打开

输入框内，光标处于「提及 token」中时打开下拉：token 以 `@` 起头，中间无空白。行首 `/` 的 slash 卡优先：buffer 被 slash 叠层接管时不打开 `@`。

其它 modal（permission … rename）开着时不打开 `@`。

### 3.2 文件名单

相对 **session cwd**。路径用 `/` 分隔的相对 posix 形式（Windows 也存 `/`）。

**Git 仓库**（在 **session cwd** 下 `git rev-parse --is-inside-work-tree` 成功）：`git -C <cwd> ls-files -co --exclude-standard -- .`，丢掉目录项，路径相对 cwd。仓库根在 cwd 之上时，只保留 cwd 子树内的文件。失败则退回非 git 遍历。

**非 git**：从 cwd 向下走，不跟随符号链接。跳过目录名（任意深度）：`.git`、`node_modules`、`target`、`.venv`、`dist`、`build`、`__pycache__`。跳过点文件/点目录（除显式需要的 tracked git 文件——非 git 模式跳过点路径）。

最多收集 **5000** 条后停止，toast 一次 `file list truncated`。名单在**本次下拉打开时**构建；输入过滤不重新扫盘。关下拉后再 `@` 会重扫。

过滤：针为 `@` 之后的字面（去掉末尾 `:行号` 段再滤）。大小写无关子串匹配相对路径。空针列出全部（仍最多 8 行可视）。

8 行卡画在输入框上方（与 slash 同锚点）。滚动条见 chrome spec。↑↓ / Tab / Enter 选中。Enter 或 Tab：用选中路径替换当前提及 token，变成芯片，光标放在芯片后。Esc：关下拉，留下已打的 `@...` 文本。

无匹配：卡片一行 DIM `no files`。

### 3.3 芯片

输入框视觉：Tab/Enter 选中后登记为 FileRef element。`@src/main.rs` 或 `@src/main.rs:10-50` 按 grapheme cluster 宽度占位；颜色见 `2026-09-16-tui-mention-chip-style-design.md`。光标进不去芯片、删除一次整颗、多颗并存：见 `2026-09-16-tui-input-elements-design.md`。底层 buffer **就是**这段字面文本，提交、历史 ↑、队列 `e` 都看到同一字符串（历史不恢复 element）。

行号：`:start` 或 `:start-end`，1-based 含端点。`start < 1`、`end < start`、非数字 → 不当行号，整段当路径（多半解析不到文件，提交时不当附件）。

## 4. 提交时附件

芯片只是输入框视觉；buffer 与 JSONL 都是字面 `@path`。提交时**只从 User 文本**解析提及（TUI 与 headless 同一函数），不另存芯片标记。

解析规则：按空白切 token；去掉前导 `@` 与可选 `:range`。路径禁止 `..` 段，禁止绝对路径逃出 cwd（canonicalize 后必须等于 cwd 或在其下）。不存在的路径：不是附件，无 toast（可能是 `@someone` 闲聊）。

对每个有效文件：

1. 读字节。前 8 KiB 含 NUL 或整份不是合法 UTF-8 → toast `skipped binary: {path}`，跳过。
2. 若有行号：按 UTF-8 行切片；缺行则夹到文件实际行数。切片后字节数 > 256 KiB → toast `skipped (too large): {path}`，跳过。
3. 无行号且 UTF-8 字节 > 256 KiB → 同样跳过 toast。
4. 成功：该文件进入当轮附件列表。

多文件互不影响。全部失败时 User 仍提交。

### 4.1 送给模型

附件**不**写入 JSONL。采样前只改**本轮正在发送的那条 User** 的编码内容：在 `u.content` 后追加一个空行再追加附件块（三套 encoder 都走现有 User 臂，不新增 ConversationItem）。块格式固定：

```text
<attached_file path="src/main.rs" lines="10-50">
...utf-8...
</attached_file>
```

无行号则省略 `lines`。多个文件按芯片在原文中出现的顺序。Resume / 新 turn：只对**本轮正在发送的那条 User** 重新读盘；历史 User 里的 `@path` 不再次内联（避免每轮把旧附件叠进去）。历史轮次模型若需要文件，用 `read_file`。

本轮附件读失败的文件不出现在 `<attached_file>` 里，User 文本里的 `@path` 仍在。

### 4.2 Headless

`-p` / 管道没有芯片。仍按 §4 从文本解析能落到工作区文件的 `@token` 并附加。假阳性（邮件地址）因「必须是 cwd 下文件」被滤掉。

## 5. 错误与权限

读文件走与 `read_file` 相同的工作区边界 / deny 规则。被策略拒绝：toast `skipped (denied): {path}`，跳过，不弹权限卡（提交路径上弹卡会卡住队列）。用户需要该文件时再用工具触发权限。

## 6. 测试

- gitignore：ignored 文件不在名单；未 tracked 的新文件在。
- 非 git：`node_modules` 下文件不在名单。
- 芯片：Tab 选中后 buffer 为 `@rel/path`；Backspace 一次删掉。
- 256 KiB + 1 跳过仍提交；二进制 NUL 跳过。
- `@src/a.rs:2-3` 只附加那两行。
- `../etc/passwd` 不是附件。
- 采样夹具：User.content 仍是 `@src/a.rs`，请求里含 `<attached_file path="src/a.rs">`。
- 第二轮历史 User 的 `@` 不再次内联。

## 7. README

交互模式补：`@` 提及工作区文件，提交时把内容交给模型；超限或二进制会跳过并提示。
