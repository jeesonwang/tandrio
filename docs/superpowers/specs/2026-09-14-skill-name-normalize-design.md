# Skill 名加载时规范化

日期：2026-09-14  
状态：已批准，实施中  
范围：Skill 发现/解析/查找时的 `name` 处理；`[skills].disabled`、slash、`load_skill` 的按名匹配。  
参考：Grok Build `normalize_skill_name`（`crates/codegen/xai-grok-tools/src/implementations/skills/discovery.rs`）。Codex 运行时不 slugify、原样保留 Title Case；本变更不对齐 Codex 标识符。  
修订：`2026-09-08-mcp-skills-design.md` 的 S2 名字规则，以及 README / README.zh-CN 的 `name` 行。叠层规格 `2026-09-11-tui-mcps-skills-overlay-design.md` §4.2 用 `Presentations` 当 `InvalidName` 的示例作废。

## 1. 目标与非目标

### 目标

- 生态 SKILL.md（如 `~/.agents/skills/presentations/SKILL.md` 的 `name: Presentations`）能进入 catalog，可 slash / `load_skill` / Space 开关。
- catalog 键、模型目录、叠层展示名、`[skills].disabled` 写入值，仍是 kebab-case 规范名。
- 调用侧（slash、`load_skill`、disabled 配置、会话缓存按名查找）对**用户原文**做同一套规范化后再匹配，因此 `/Presentations` 与 `/presentations` 打到同一条。

### 非目标

- 不保留 Codex 式 Title Case 标识符，不读 `agents/openai.yaml` 的 `display_name`。
- 不为「已从 Presentations 改名」增加诊断行（否则 ready 技能仍占 overlay 的 diagnostic）。
- 不改发现根、覆盖优先级、YAML 语法失败即无效、description 规则、执行字段警告。
- 不改 MCP 工具名规则（仍拒绝非法名、不清洗）。
- 不做插件限定名（`plugin:skill`）、文件监听、条件 `paths`。

## 2. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 策略 | 加载时 slugify，不原样收 Title Case | nanobuild 对齐 Grok 源码边界；规范名保持现有 slash / disabled / 去重键 |
| 算法 | 逐字复制 Grok `normalize_skill_name` | 避免「看起来像 Grok」却在 Unicode / 连续连字符上分叉 |
| 非法 name | 视为该候选失败，试父目录名 | Grok：坏 `name:` 不丢掉还能用的目录；`Presentations`+目录 `presentations` 即此路径的特例 |
| 查找 | `SkillCatalog::get` / `resolve` / `user_invocable` / `with_skill_enabled` 先规范化查询串 | 单一入口；slash 与 `load_skill` 不必各写一套 |
| 会话缓存 | 凡 `skill.name == query` 必须对 query 用同一函数 | `session_ui` 的 `/Presentations` 与 Space 不能只比原文 |
| 改写诊断 | 不报 | 大小写/下划线成功加载后应出现在 ready 行，而不是 diagnostic |
| 错误文案 | `invalid skill name '{raw}'` 用**规范化前的原文** | 避免 CJK 洗成空串后变成 `invalid skill name ''` |
| 超长 / 首尾 `-` | 先规范化再校验；规范化后仍非法才失败该候选 | `-review-` → `review`；65 个 `a` 非法后若目录合法则回退目录 |

## 3. 规范化函数

新增并导出 `skills::normalize_skill_name(name: &str) -> String`，语义锁定为 Grok 当前实现：

1. `name.trim()`。
2. 对每个 Unicode 标量：`to_ascii_lowercase`（只折叠 A–Z，不跑 Unicode case fold）。
3. 若不是 ASCII `[a-z0-9]`，换成 `-`。
4. 写入时若当前结果已以 `-` 结尾，则跳过这个 `-`（折叠连续连字符）。
5. 去掉结果的首尾 `-`。

`is_valid_skill_name` 仍检验**规范化之后**的字符串：长度 `1..=MAX_SKILL_NAME_LEN`（64 字节；规范化后只含 ASCII，字节数等于字符数）、全部为 `[a-z0-9-]`、首尾不是 `-`。不另加「禁止 `--`」——规范化已经折叠。

对照：

| 原文 | 规范名 | 随后校验 |
| --- | --- | --- |
| `Presentations` | `presentations` | 合法 |
| `my cool skill` | `my-cool-skill` | 合法 |
| `re_view` | `re-view` | 合法 |
| `tool-v1.2` | `tool-v1-2` | 合法 |
| `-review-` / ` review- ` | `review` | 合法 |
| `日本語` / `***` / `---` | 空 | 非法 |
| 65 个 `A` | 65 个 `a` | 非法（超长） |

空串规范化后仍为空，非法。

## 4. 解析顺序

`parse_skill` / `parse_skill_with_diagnostics` 选名：

1. 若 frontmatter 有 `name` 且 YAML 读出后非空（trim 前按现有 `optional_string`；空字符串与缺省一样不作为候选），把**原文**记为候选 A。
2. 父目录 `file_name` 能转成 UTF-8 且非空，记为候选 B。
3. 按 A 然后 B 的顺序：`normalize_skill_name` → `is_valid_skill_name`，第一个合法的作为 `SkillInfo.name`。
4. 两个候选都没有或都非法：`SkillError::InvalidName`。`message` 为 `invalid skill name '{raw}'`，`raw` 取第一个存在的候选原文（有 A 用 A，否则用 B）。没有目录名时保持今日文案 `skill name is missing and path has no directory`。

YAML 不是 mapping、未闭合、`name` 不是字符串：仍 `InvalidMetadata`，不走规范化。description 规则不变。

发现层：`InvalidName` 仍变成 `SkillDiagnosticKind::InvalidName`，不进 catalog。规范化成功的条目进 catalog，**不**额外产生 UnknownField / 改写诊断。

同名去重改在规范名上：`Presentations` 与 `presentations` 是同一键。优先级与今日相同（先到的来源赢；同优先级 Conflict）。不实现 Grok 的目录重命名救回。

## 5. 查找与配置

`SkillCatalog` 的 BTreeMap 键与 `SkillInfo.name` 都是规范名。

查询串处理：

1. `let key = normalize_skill_name(query)`。
2. `key` 为空：`get` 返回 `None`；`resolve` 返回 `NotFound(query.to_string())`（保留用户原文，避免空名字）。
3. 否则用 `key` 查表。`Disabled` / `NotFound` 成功走到表项时，错误里的名字用**表中规范名**；未命中时 `NotFound` 用 `key`（已规范化、非空）。

必须走这条路径的入口：

- `SkillCatalog::get` / `resolve` / `user_invocable` / `with_skill_enabled`
- `prepare_skill_call` / `load_skill`（经由 `resolve`）
- `[skills].disabled`：构建 HashSet 前对每条配置做 `normalize_skill_name`，空结果丢弃（不匹配任何 skill，不报错）
- 写入 `[skills].disabled`（叠层 Space）必须写规范名
- `session_ui` 里对 `skills_cache` 的 `skill.name == name`（至少 `/<name>` 调用与 Space toggle）改为与规范名比较

slash 解析仍切出用户原文；规范化发生在查 catalog 时。`/skills Presentations`、`/Presentations`、`load_skill({ "name": "Presentations" })`、`disabled = ["Presentations"]` 均命中 `presentations`。

内置命令仍先于 Skill。规范名 `help` 的 Skill 只能 `/skills help`，与今日相同。`name: Help` 规范化后也是 `help`，不新增一条大小写变体。

模型目录 XML 里的 `<name>` 已是规范名。`load_skill` 的 schema 文案可继续写 catalog 名；规范化只是兼容层。

## 6. 展示与文档

叠层 ready 行显示规范名（`presentations`），不是 `Presentations`。诊断行规则不变；只有规范化后仍无合法候选的文件才出现 `invalid name`。

`2026-09-11-tui-mcps-skills-overlay-design.md` §4.2 示例：

```text
   presentations    invalid name  invalid skill name 'Presentations'
```

改为一个**两边都非法**的例子（目录名规范化后也非法），例如目录 `日本語`、frontmatter `name: 日本語`：

```text
   日本語    invalid name  invalid skill name '日本語'
```

实现时同步改 `extensions_ui` / overlay 测试夹具里的 `Presentations` InvalidName 样本。

README 与 README.zh-CN 的 `name` 行改为：先按本节算法规范化，再要求 `1..=64` 个 `[a-z0-9-]`、首尾不是 `-`；缺省或规范化后非法时用父目录名（同样规范化）。

## 7. 测试

`crates/skills/tests/parse.rs`：

- `Presentations` → `presentations`；`Review` → `review`；`re_view` → `re-view`；`my cool skill` → `my-cool-skill`；`tool-v1.2` → `tool-v1-2`；`-review-` → `review`。
- 今日 `invalid_name_is_rejected` 里对 `Review` / `re_view` / `-review` / `review-` / `""` 的拒绝断言作废（路径 `/skills/review/SKILL.md` 时它们都会得到 `review`）。
- frontmatter `日本語`（或 65 个 `a`）+ 目录 `validdir` → `validdir`。
- frontmatter `日本語` + 目录 `スライド` → `InvalidName`，message 含原文 `日本語`，不含 `invalid skill name ''`。
- 缺 name、目录合法 → 目录规范名（目录 `My_Skill` → `my-skill`）。
- 65 个 `a` 且目录也非法 → `InvalidName`。

`crates/skills/tests/discovery.rs`（或 catalog 单测）：

- `disabled = ["Presentations"]` 关掉规范名为 `presentations` 的条目。
- `resolve("Presentations")` 命中 `presentations`；`resolve("!!!")` 为 `NotFound` 且 message 带 `!!!`。

nanobuild 层必须有一条：输入 `/Presentations`（缓存里只有规范名 `presentations`）走 Skill 调用，而不是 `unknown command`。

## 8. 行为变化摘要

| 今日 | 之后 |
| --- | --- |
| `name: Presentations` → 诊断，不进 catalog | 进 catalog，名为 `presentations` |
| `name: Review` / `re_view` / `-review` 解析失败 | 成功，规范名 `review` / `re-view` / `review` |
| 超长 name 解析失败 | 若目录名合法则回退目录 |
| `/Presentations`、`load_skill(Presentations)` | 命中 `presentations` |
| 叠层诊断行 `invalid skill name 'Presentations'` | 该文件变为 ready 行 `presentations` |

## 9. PR Plan

单 PR 即可，无前置依赖。

- **标题：** `fix(skills): normalize skill names like Grok on load`
- **改动：** `crates/skills/src/{parse,catalog,discovery,lib}.rs` 及 skills 测试；`session_ui` 按名比较；叠层/extensions 夹具；S2 / README `name` 行；本规格所列 overlay 示例。
- **验收：** `Presentations` fixture 进 catalog；`cargo test -p skills`；覆盖 session_ui 或 skills_cli 的按名查找；现有合法 kebab-case 测试仍绿。

## 10. Open Questions

无。加载策略已选 Grok slugify；Codex 原样 Title Case 与「只回退目录、不 slugify」已否决。
