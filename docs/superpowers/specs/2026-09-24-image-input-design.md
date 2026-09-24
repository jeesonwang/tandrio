# 图片输入

日期：2026-09-24  
状态：待审核  
范围：输入框接受剪贴板图片和粘贴的本地图片路径；`read_file` 与 MCP 图片块把图片交给模型。三个 API 在发请求时编码。会话 JSONL 只记路径或远程 URL。  
参考：Codex `paste_image_to_temp_png`（文件列表优先于位图，Ctrl+V / Alt+V）和粘贴路径变成附件。Grok 的 `ToolResultItem.images`，以及 Chat Completions、Responses、Messages 三条有图时的内容块。  
姊妹 spec：`2026-09-16-tui-input-elements-design.md`（Image 芯片）、`2026-09-11-tui-file-mentions-design.md`（`@` 仍是文本）、`2026-09-19-follow-up-queue-steer-design.md`（通道不变，载荷带图）、`2026-09-21-queue-edit-in-place-design.md`、`2026-09-22-tui-ctrl-c-restore-queue-design.md`、`2026-09-08-mcp-skills-design.md`（M5 的图片块）、`2026-09-11-empty-session-discard-design.md`（有图即非空会话）。  
不抄：Grok 把 data URL 写进会话记录。Codex 的临时文件不挂在会话旁边。终端拖拽。PDF。

## 1. 目标与非目标

### 目标

- Ctrl+V 或 Alt+V 把系统剪贴板里的图片放进输入框。终端自己吃掉 Cmd+V，只贴文本；截图走 Ctrl+V。macOS 上 Option+V 常常变成一个字符而不是 Alt 修饰键，这时不读剪贴板。
- 粘贴的整段文本若每一段都是图片文件，就换成图片芯片。夹在句子里的路径仍是文字。
- `@` 选中的图片仍是 FileRef 文本芯片。模型要看像素时走 `read_file`。
- `read_file` 读到 PNG、JPEG、GIF、WebP 时，工具结果带上这张图。MCP 的 image 块同样带上。音频和非图片 blob 仍是省略说明。
- Chat Completions、Responses、Messages 都会把图发给模型。无图的消息保持今天的纯文本形状。
- 队列、steer、原位编辑、Ctrl+C 拼回都带着这些图。只有图片、没有别的字，也可以发送。

### 非目标

- Headless `-p` 不新增图片参数。没有芯片的提交，`images` 为空。
- 不在 TUI 里画图像素。滚动区、队列和工具卡片只显示文字。
- 不把终端拖进来的文件当成附件。
- 不转发 PDF、SVG、音频、非图片 blob。
- `@` 不因为目标是图片就自动变成图片附件。
- 不下载 `https` 图片，也不改用户工作区里的原文件。
- 压缩摘要不描述像素。被留下的尾部条目原样带着 `ImageRef`。
- `/rewind` 不恢复工作区文件，也不删除 `{session}.images`。

## 2. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 会话里存什么 | `ImageRef::Path` 或 `ImageRef::Url` | JSONL 不涨到每张截图几 MB。旧的 URL 字符串仍能读 |
| 剪贴板和 MCP 字节 | 先适配，再写入 `{session_path}.images/` | 剪贴板和工具结果没有稳定原文件 |
| 用户粘贴的路径 | 记绝对路径，不复制 | 原文件被用户自己保存；请求时再读 |
| 编码时机 | sampler 发 HTTP 前，在副本上把路径换成 data URL | 三个编码器保持纯转换。文件不见了就失败，不发残缺请求 |
| 本地路径怎么读 | 最终组件 `open_leaf_nofollow` | 发送前文件被换成符号链接时，这一轮失败，而不是跟着读走 |
| 截图按键 | Ctrl+V 与 Alt+V，不插入文本 | 与 Codex 相同。文本粘贴仍是终端自己的 Cmd+V / 括号粘贴 |
| 粘贴路径 | 整段都是图片才变成芯片 | 句子里的路径继续当文字 |
| `@` | 仍是 FileRef | 已选定的入口。看像素交给 `read_file` |
| 工具结果里的图 | 跟文本在同一次工具结果里 | 与 Grok 相同，不另插一条用户消息 |
| 大小 | 最长边 ≤ 2048，编码 ≤ 5 MiB，解码像素 ≤ 48×1024×1024 | 挡住解压炸弹，又让普通截图能发出去 |

## 3. `ImageRef` 与会话文件

```rust
enum ImageRef {
    Path { path: String },
    Url { url: String },
}
```

`UserItem.images` 与 `ToolResultItem.images` 都是 `Vec<ImageRef>`。空向量不写入 JSONL。新写入的元素是对象：

```json
{"kind":"path","path":"/abs/shot.png"}
{"kind":"url","url":"https://x/i.png"}
```

反序列化同时接受这两种对象，以及旧会话里的裸字符串。裸字符串变成 `Url`。`kind` 未知、或 `path` / `url` 缺失时，这一行 JSONL 按现有坏行失败，不把该行悄悄丢掉。不提高 schema 版本。

有图片的用户回合仍算非空会话：`images` 非空即可，元素类型换成 `ImageRef` 之后规则不变。

会话图片目录是 JSONL 路径加上后缀 `.images`，例如 `id.jsonl.images/`。里面的文件名是 uuid，扩展名是 `.png` 或 `.jpg`，权限 `0600`，与现有会话文件一样。`remove_session_artifacts` 在删除 sidecar 之后删除这个目录；目录不存在不算错误。空会话被丢弃时走同一条删除。`/rewind` 不删目录。

没有会话文件的注入式 writer 不能落盘。剪贴板粘贴则提示错误并且不插入芯片。MCP 的这一块退回 §6 的省略说明，调用的其余部分仍可成功。用户粘贴的已有路径仍可附上。

芯片删掉之后不删已经写好的文件。会话删除时整目录一起走。

### 3.1 适配

`protocol` 提供纯函数：输入字节，输出准备好的字节和 MIME。调用方负责读盘和写盘。

接受的文件头：PNG、JPEG、GIF、WebP。其他字节返回 `unsupported image format`。解码像素超过 48×1024×1024 返回 `image is too large`。GIF 只取第一帧，并且总是重新编码，不把动画原字节发出去。

同时满足「最长边 ≤ 2048」和「字节数 ≤ 5×1024×1024」的 PNG、JPEG、WebP 原样返回。否则等比缩小到最长边 2048（不足 2048 的不放大），先编 PNG。PNG 仍超过 5 MiB 时，透明像素合成到白底，再编 JPEG，质量 85。JPEG 仍超过则返回 `image is too large`。

`https` 与 `http` URL 不进入这个函数，原样放进请求。`data:` URL 在发送前先解码，再走同一套适配。

剪贴板和 MCP 在写入 `{session}.images` 之前适配。之后发送时这些文件已经满足限制，就按文件字节发送。文件后来被改坏、超过限制或打不开，这一轮失败。

用户粘贴的路径和 `read_file` 的工作区路径不改原文件。适配发生在 sampler 的内存副本里。

## 4. 输入框

新增 `InputElementKind::Image`。buffer 里的文字是占位符 `[Image: {label}]`。`label` 不含 `]` 和换行；文件名里的这两类字符换成 `_`。label 取文件名，剪贴板图片用 `clipboard`。同一次输入里 label 冲突时追加 ` #2`、` #3`。占位符因此在当前 buffer 里唯一。

路径不写进 buffer，跟 Image element 一一存在平行列表里。光标、Backspace、删除和 undo 与 FileRef 使用同一套区间规则。undo 快照同时恢复这条路径列表。Image 芯片整段用 `FG`，不加新主题色，也不走 `mention_chip_parts`。

只有输入框在接收字符、且没有浮层时，Ctrl+V 和 Alt+V 才读剪贴板。带 Shift 也算。浮层打开或队列列表握着按键时，这两个键留给那个界面。读剪贴板在阻塞线程上进行，超时 1 秒，与现有复制相同。

剪贴板顺序与 Codex 相同：文件列表里第一份能通过文件头嗅探的普通文件优先；没有再取位图，编成 PNG 后适配并落盘。成功后插入芯片，并关掉 `@` 与斜杠下拉。没有图片时提示 `clipboard has no image`，不插入文字。剪贴板打不开是 `clipboard unavailable`，超时是 `clipboard timeout`。macOS 与 Linux 用 arboard。其他系统提示 `clipboard image paste is unsupported`。适配或落盘失败时提示 §8 的对应错误，composer 保持原样。

括号粘贴或 Cmd+V 进来的文本按下面的规则判断，判断失败就按今天的文本粘贴（保留换行和制表符，丢掉其他控制字符）：

- 按 Unicode 空白切开。
- 某一段被成对的 `'` 或 `"` 包住时，去掉这对引号。
- 每一段都是 `file://`（空 host 或 `localhost`，百分号解码）或一条路径。前导 `~` 展开成 home；没有 home 时这一段不合格。相对路径相对会话 cwd，做成绝对路径，不 `canonicalize`。
- 每一段都是普通文件，最终组件能用 `open_leaf_nofollow` 打开，并且文件头是四种图片之一。
- 全部合格才换成芯片，不把原文字留在 buffer 里。任一段不合格，整段仍是文本，不提示错误。
- 带空格又没有引号的路径不会被当成一个文件。

`@` 补全、着色和提交文本都不变。补全到图片文件不会产生 Image 芯片。

## 5. 提交、队列、steer、Ctrl+C

提交时从左到右收集 Image 芯片。用户消息的 `content` 保留占位符，`images` 与占位符同序。

有 Image 芯片时，先去掉这些区间，把因此留下的连续空白收成一个空格，再 trim 两端。用这个字符串做 `parse_input`：

- 结果是 `SkillInvoke`：仍走 skill。`name` 和 `args` 从这条 trim 后的字符串解析。`original_input` 和队列正文用带占位符的原文。交给模型的 `content` 仍是展开后的技能正文，不把占位符塞进正文。多张图按芯片顺序附在正文之后。`images` 在同一条 `UserItem` 上。
- 结果是其他斜杠命令：不执行。带占位符的原文作为普通 Prompt。
- 结果是 Empty：带占位符的原文作为 Prompt。
- 结果是 Prompt：带占位符的原文作为 Prompt。

没有芯片时，解析和提交与现在相同。

有占位符的输入框不算空。运行中的空 Enter / 空 Ctrl+Enter 仍是 Send now 队头；只有芯片时这两个键提交这条带图的消息，不发送队头。

`TurnRequest::Prompt`、`TurnRequest::Skill`、`SessionCommand::Prompt`、`SessionCommand::SkillPrompt`、`SteerPayload`、`QueuedPromptView`、`RestoredQueueItem` 都带上 `images`。队列 preview 仍是正文第一行，截断 80 字；占位符就是这一行时，列表显示占位符。通道、插入位置、lease 和 echo 时机都不变。steer 注入的用户条目带上该条的 `images`。

`e` 编辑时，按该行正文里的占位符从左到右与 `images` 配对，能配上的重建 Image 芯片。多出来的占位符留作普通文字。多出来的图片不进入 composer，保存后也不再附带。保存时从芯片重新收集 `images`。Skill 行的 `kind` 与 `name` 不变；`args` 用与提交相同的去芯片规则得到的文本，再按现有规则更新；`original_input` 是带占位符的 buffer。

Ctrl+C 拼回时按段绑定。每一段用上面的配对规则，段与段之间用 `\n`。正在 `e` 编辑的那一段用按下时 composer 里的正文和芯片，不用该行入队时的旧 `images`；stash 里的旧草稿带着它自己的芯片接在后面。不在编辑时，草稿 D 里已经有的芯片留在草稿区间里，只把前缀长度加到它们的区间上。不把下一段的图片配到上一段的占位符。拼回之后不自动提交。

删除会话、`/new`、`/exit` 仍只丢队列，不把图片放进 composer。

## 6. `read_file` 与 MCP

权限检查在嗅探之前，与现在的读路径相同。被拒绝的调用没有 `ImageRef`。

文件头是四种图片之一时，不再按行读。`offset` 和 `limit` 不改变结果。`prompt_text` 是两行：第一行 `{mime} {width}x{height}`，宽高是解码后的原始尺寸；第二行是现有的工作区显示路径。`ImageRef::Path` 使用这次解析后的绝对路径。结果摘要是 `{display_path} (image)`。卡片仍用 `ReadDisplay`，正文就是这两行，不画像素。原图超过 §3.1 时，`read_file` 仍成功并附上路径；能缩小的在发送时缩小，缩小后仍超限才让这一轮失败。打不开或文件头对了但解不出尺寸时，沿用 `failed to read {path}: {err}`，`ok` 为假，没有图片。

其他文件仍按行读。非图片的二进制仍因非法 UTF-8 失败。

MCP 按块顺序处理。text 块照旧拼接。image 块先做 base64 解码和适配，成功则写入会话图片目录，`images` 追加 `Path`，并在 `prompt_text` 里加一行 `[image {mime}]`，`mime` 以嗅探结果为准。解码失败、适配失败、落盘失败或没有会话文件时，这一块写成 `[omitted image {mime}]`，`mime` 用协议里声明的类型；工具结果的其余部分照常成功。音频块和非图片 blob 仍是现在的省略说明。一张 MCP 结果里的多张图都附上，顺序与块顺序一致。

`todo_write` 的结果文本不截断。其他工具结果的文本截断规则不变。图片引用不放进被截断的 `prompt_text` 里，单独待在 `images` 上。

## 7. 发给模型

sampler 在 HTTP 之前复制 items，把每个 `Path` 的最终组件以 `O_NOFOLLOW` 打开（规则与 `open_leaf_nofollow` 相同）并适配成 `data:{mime};base64,{payload}` 的 `Url`。已经满足 §3.1 的字节原样进入 data URL，不二次压缩。`http` / `https` 不动。`data:` 先适配再写回副本。副本不写回会话。编码器若直接看见 `Path`，返回错误，不把本地路径写进 URL 字段。

无 `images` 时，三种编码与现在相同：用户消息和工具结果都是字符串。

有 `images` 时，文字在前，图片按向量顺序在后。用户 `content` 为空时不发空文本块。工具结果总是先发它的文本，再发图片。

| Backend | 用户消息 | 工具结果 |
| --- | --- | --- |
| Chat Completions | `content` 为数组。文本块 `{type:text,text}`。图片块 `{type:image_url,image_url:{url}}` | 该条 `role:tool` 的 `content` 改成同样的数组。无图时仍是字符串 |
| Responses | `content` 里文本为 `input_text`，图片为 `input_image`，`image_url` 是字符串，`detail` 为 `auto` | `function_call_output.output` 改成 `input_text` 加 `input_image` 的数组。无图时 `output` 仍是字符串 |
| Messages | 文本块照旧。`https` / `http` 用 `source.type = url`。data URL 拆成 `source.type = base64`、`media_type` 和去掉前缀的 payload | 该条 `tool_result.content` 改成文本块加图片块的数组。无图时 `content` 仍是字符串 |

同一轮里多个工具结果的打包方式不变：Messages 仍并进一条 user 消息，Chat Completions 与 Responses 仍是一条结果一条消息。只有带着图片的那一条换成数组。

token 估算保持每张图 1200 字符。`crates/chat/src/usage.rs` 和 `crates/sampler/src/budget.rs` 对用户消息已经这么算；工具结果的 `images` 用同一个常量。

压缩留下的尾部 User 和 ToolResult 原样带着 `ImageRef`，下一次请求会再编码。摘要条目不带图片。

## 8. 失败

这些字符串就是用户能看到的错误，不附加文件内容：

| 情况 | 文本 |
| --- | --- |
| 剪贴板没有图片 | `clipboard has no image` |
| 剪贴板打不开 | `clipboard unavailable` |
| 读剪贴板超时 | `clipboard timeout` |
| 当前系统没有图片剪贴板 | `clipboard image paste is unsupported` |
| 文件头不是四种图片 | `unsupported image format` |
| 像素或编码超过上限 | `image is too large` |
| 路径打不开或不存在 | `image file missing: {path}` |

剪贴板失败用现有 error toast，不写入会话。粘贴路径不合格时不提示，原文留下。

发送前适配或读文件失败时，sampler 不发 HTTP。这一轮以 `SessionEvent::Error` 结束，消息就是上面的文本。已经写入的用户条目和工具结果留在会话里。不追加一条假的助手消息。

## 9. 帮助与 README

帮助浮窗 Keyboard 段、`Ctrl+C` 那一行之前，加一行：label `Ctrl+V / Alt+V`，detail `paste a clipboard image`。

`README.md` 里 “native image/audio forwarding” 改为 “native audio forwarding”。`README.zh-CN.md` 里「图像/音频原生转发」改为「音频原生转发」。两份 README 都不另写使用说明。

## 10. 测试

用临时图片和假剪贴板。测试不读本机真实剪贴板。

- 旧 JSONL 的裸 URL 字符串读成 `Url`。新的 `path` / `url` 对象往返。空 `images` 不出现在序列化结果里。未知 `kind` 让该行失败。
- 三种编码器：无图时用户消息和工具结果仍是字符串。`https` 用户图走各自的 URL 字段。准备好的 data URL 在 Messages 上变成 base64 source。工具结果有图时变成数组，无图时仍是字符串。编码器收到 `Path` 时返回错误。
- 适配：小 PNG 原样；最长边超过 2048 的图被缩小；超限 JPEG 返回 `image is too large`；坏文件头返回 `unsupported image format`；GIF 发出的是第一帧的静态图。
- `read_file`：PNG 返回两行说明和 `Path`，`offset` 不切图。权限拒绝没有图片。普通文本文件的结果不变。
- MCP：合法 image 块变成会话文件和 `[image …]` 行。坏 base64、音频、blob 仍是省略说明，调用仍可成功。
- 帮助 Keyboard 段含 `Ctrl+V / Alt+V`。
- 输入框：整段图片路径变成芯片，提交载荷带绝对路径。句子里的路径仍是文本。`@` 图片仍是 FileRef。假剪贴板有图时 Ctrl+V 插入芯片；无图时不插入文字。带芯片的 `/compact` 变成普通 Prompt。带芯片的 `/skills name` 仍是 skill，`args` 不含占位符，`images` 留在用户条目上。
- 队列：入队、`e` 保存、steer 注入和 Ctrl+C 交回的条目都带着与占位符配对的图片。段与段之间的配对不串。
- 删除会话时 `{id}.jsonl.images` 被删掉；目录本来没有也不报错。只有图片、没有文字的用户条目不算空会话。
