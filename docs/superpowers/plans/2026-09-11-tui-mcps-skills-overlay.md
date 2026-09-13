# TUI MCP / Skills 叠层 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: 使用 superpowers:subagent-driven-development（推荐）或 superpowers:executing-plans 按任务执行。步骤用 checkbox 跟踪。

**Goal:** 把 `/mcps` 与 `/skills` 从 transcript dump 换成 `/resume` 同款卡片叠层；统一斜杠命令；Space 把 Skill 开关写回个人 `[skills].disabled`。

**Architecture:** 纯函数表格与路径/诊断文案放在 `extensions_ui`。解析与内置撞名集合放在 `input`。catalog 原地打标 + actor 同步命令放在 shell。个人配置用 `toml_edit` 只改 `disabled`。`session_ui` 打开叠层或回退打印表格，并做调用预检。`TuiView` 画卡片、吞键、把 r/Enter/Space 变成 `InputEvent`。动态 Skill 行注入现有 slash 浮层。

**Tech Stack:** 现有 ratatui/crossterm TUI；workspace 新增 `toml_edit = "0.22"`（与 Grok Build 同主版本），仅 `nanobuild` crate 使用。

**Spec:** [2026-09-11-tui-mcps-skills-overlay-design.md](../specs/2026-09-11-tui-mcps-skills-overlay-design.md)

## Global Constraints

- 不移植 Grok 多 tab 扩展 modal；不从 TUI 增删 MCP、不做 OAuth、不持久化 MCP `enabled`。
- 不改 `user-invocable` / `disable-model-invocation` frontmatter，不改 `[skills].enabled` 总开关。
- `/mcps` 正名；`/mcp` 隐藏别名；删除 `/skill`；`/skills` 仅保留字 `reload`。
- 一条可选中项 = 卡片一行。描述做同行 DIM 详情。
- 撞名集合是 `parse_input` 的全部内置/别名，不是 `/` 菜单静态表。
- 叠层内 reconnect/reload/toggle 用 toast + 就地刷新；禁止把目录 dump 进 transcript。今日 `/skills reload` 成功后的 `format_skills_status` 循环必须删掉。
- toggle busy：turn / 队列 / compact / rewind / 进行中的 skills reload。MCP initialize/reconnect **不**挡 Space。
- 先写个人配置再打内存 catalog。配置路径是启动时 `config_path(home)`，经 `SessionUiOptions` 传入，禁止 toggle 时再猜 `dirs::home_dir()`。
- `SessionView::set_mcps_overlay` / `set_skills_overlay` 返回是否承接。`TuiView` true；`NullView` 与 session 测试假视图 false，走回退表格。
- 每个任务单独提交；不要 `git add .`；不要把无关的 tui-activity-group / compaction 文档塞进本功能提交。
- 工作目录：仓库根 `/Users/wjs/work/ossp/nanobuild`。测试用 `cargo test -p <crate> …`，先 `cd` 到仓库根。

---

## 文件结构

| 路径 | 职责 |
| --- | --- |
| `crates/nanobuild/src/extensions_ui.rs` | 回退表格、徽章、诊断文案、路径缩短、截断、MCP 工具名聚合 |
| `crates/nanobuild/src/input.rs` | `/mcps` 解析、`/skills <name>` 调用、`/skill` 迁移提示、内置撞名集合 |
| `crates/nanobuild/src/tui/slash.rs` | 静态 `/mcps` `/skills`；动态 Skill 行匹配 |
| `crates/nanobuild-skills/src/catalog.rs` | `with_skill_enabled` 克隆目录打标 |
| `crates/nanobuild-shell/src/session/{mod,commands,handle,actor}.rs` | `SetSkillEnabled`、内存 `disabled` + `publish_skills` |
| `crates/nanobuild/src/config.rs` | `write_skills_disabled`（toml_edit + 原子写） |
| `crates/nanobuild/src/session_ui.rs` | 叠层类型、打开/刷新/关闭、预检、回执、toggle 写盘 |
| `crates/nanobuild/src/tui/{mod,app}.rs` | SessionView 新方法；卡片绘制与键盘 |
| `README.md` / `README.zh-CN.md` | 公开命令表 |

执行顺序：**T1 → T2 → T3 → T4 → T5 → T6 → T7**。

## 计划审核订正（执行前必读）

1. **`extensions_ui` 禁止 `use crate::tui::…`。** `tui/app.rs` 会反过来用 `extensions_ui`（徽章/截断），再引用 `tui` 会模块循环。`compact_source` 的 `~` 规则在 `extensions_ui` 内写 10 行（`strip_prefix(cwd)`，否则 `strip_prefix(home)` → `~/…`），不要调 `shorten_cwd`。
2. **T1 截断测试不要用「Triggers on:」靠前的 description。** 60 列截断后那段话仍可能含 `Triggers on:`。改成前 60 列没有该子串的长 description（例如前缀 80 个 `x` 再接 `Triggers on:`）。
3. **`SessionCommand` exhaustive match 共两处 mailbox，不是「idle/busy」口头两处：** `actor.rs` 主循环 `run()`（约 688 行）以及 **`run_manual_compact` 内层**（约 574 行）。compact 内层对 `SetSkillEnabled` 回 `Err("busy")`。漏一处编不过。`session_ui_tests.rs` 里还有多处假 actor match（搜 `SessionCommand::SkillsReload`）。
4. **`InputBox::selected_slash` 今天返回 `Option<&'static SlashEntry>`。** T7 动态 Skill 不能是 `'static`。必须改成拥有数据的 `SlashEntryView { command, help, tab: String }`（或 `Cow<'static, str>`），`tab_complete` / `entry_for` / `overlay_open` 一起改。
5. **叠层开着时 `SessionEvent::McpServersUpdated` 要刷新 MCP 叠层**（保住 selected name 与 expanded）。只在 reconnect 完成时刷新不够，Connecting→Ready 也要变。
6. **T5 的 session_ui 测试必须抄现有注入夹具**（`slash_help_then_exit_returns_zero` / RecordingView），禁止只写注释。`SessionUiOptions` 还要改 `crates/nanobuild/tests/mcp_config.rs` 两处。`/mcp` 仍是别名，e2e 里的 `Line("/mcp")` 可保留。
7. **T6 Esc 必须在 `try_handle_esc_policy` 之前处理**（与 slash 卡相同），否则第一下 Esc 会武装 rewind 而不是关叠层。滚轮走现有 `handle_wheel` 的 picker 分支，把 mcps/skills 加进去。

---

### Task 1: 回退表格与展示纯函数

**Files:**
- Modify: `crates/nanobuild/src/extensions_ui.rs`
- Test: 同文件 `#[cfg(test)]`

**Interfaces:**
- Produces:
  - `pub fn format_mcp_status(servers: &[McpServerInfo]) -> Vec<String>`
  - `pub fn format_skills_status(skills: &[SkillInfo], diagnostics: &[SkillDiagnostic], cwd: &Path, home: Option<&Path>) -> Vec<String>`
  - `pub fn skill_badge(skill: &SkillInfo) -> &'static str`
  - `pub fn diagnostic_kind_label(kind: SkillDiagnosticKind) -> &'static str`
  - `pub fn compact_source(path: &Path, cwd: &Path, home: Option<&Path>) -> String`
  - `pub fn truncate_ellipsis(text: &str, max: usize) -> String`
  - `pub fn mcp_tools_by_server(snapshot: &McpRuntimeSnapshot) -> BTreeMap<String, Vec<String>>`

- [ ] **Step 1: 改空 MCP / 空 Skill 与诊断断言，确认旧实现失败**

在 `extensions_ui.rs` 测试里把 `empty_status_explains_no_servers` 改成两行英文空态（与 spec 4.1），并新增：

```rust
#[test]
fn skills_fallback_truncates_description_and_labels_diagnostics() {
    use nanobuild_skills::{SkillDiagnostic, SkillDiagnosticKind};
    use std::path::PathBuf;
    let skill = SkillInfo {
        name: "codebase-memory".into(),
        description: format!("{}Triggers on: explore the codebase", "x".repeat(80)),
        path: PathBuf::from("/Users/me/.agents/skills/codebase-memory/SKILL.md"),
        base_directory: PathBuf::from("/Users/me/.agents/skills/codebase-memory"),
        source: "/Users/me/.agents/skills".into(),
        hash: "h".into(),
        enabled: true,
        user_invocable: true,
        disable_model_invocation: false,
        argument_hint: None,
    };
    let diag = SkillDiagnostic {
        path: PathBuf::from("/Users/me/.agents/skills/presentations/SKILL.md"),
        kind: SkillDiagnosticKind::InvalidName,
        message: "invalid skill name 'Presentations'".into(),
    };
    let cwd = PathBuf::from("/repo");
    let home = PathBuf::from("/Users/me");
    let lines = format_skills_status(&[skill], &[diag], &cwd, Some(&home));
    let joined = lines.join("\n");
    assert!(!joined.contains("InvalidName"), "{joined}");
    assert!(joined.contains("invalid name"), "{joined}");
    assert!(joined.contains("~/"), "{joined}");
    assert!(!joined.contains("Triggers on:"), "{joined}");
    assert!(joined.contains("user/model"), "{joined}");
}

#[test]
fn compact_source_prefers_cwd_then_home() {
    use std::path::Path;
    let cwd = Path::new("/repo");
    let home = Path::new("/Users/me");
    assert_eq!(
        compact_source(Path::new("/repo/.nanobuild/skills"), cwd, Some(home)),
        ".nanobuild/skills"
    );
    assert_eq!(
        compact_source(Path::new("/Users/me/.agents/skills"), cwd, Some(home)),
        "~/.agents/skills"
    );
}
```

把 `format_skills_status` 的现有调用先改成传入 `Path::new("/")`, `None` 才能编译；本步先让新断言失败。

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p nanobuild --lib extensions_ui -- --nocapture`

Expected: `skills_fallback_truncates_description_and_labels_diagnostics` 因仍含 `InvalidName` 或整段 description 而 FAIL。

- [ ] **Step 3: 实现纯函数**

`truncate_ellipsis`：按 grapheme + `unicode-width`，超出则留 `max-1` 列再加 `…`（U+2026）。`max == 0` 返回空串。

`compact_source`：`strip_prefix(cwd)` 成功则相对路径（cwd 自身为 `.`）；否则若 `strip_prefix(home)` 成功则 `~/` + 其余（home 自身为 `~`）；再否则 `display()`。不要 `use crate::tui`。

`skill_badge`：`!enabled` → `"disabled"`；否则 `user` / `model` 用 `/` 拼接；都没有 → `"none"`。disabled 时不要 `user/model`。

`diagnostic_kind_label`：按 spec 4.2 表（`invalid name` 等），禁止 `{:?}`。

`format_mcp_status` 空态：

```text
No MCP servers configured
Add [mcp_servers.<name>] in ~/.nanobuild/config.toml
```

有服务器：`{name}  {status}  {n} tools` 加截断错误。status 文案沿用现有 `status_label`（含 `auth required`）。

`format_skills_status`：Skill 一行 `name  badge  compact_source(source)  truncated description`；空 Skill 两行空态（spec 4.2）；其后可有 `Diagnostics` 标题再诊断行（回退表格允许分区标题）。描述截到 60。

`mcp_tools_by_server`：遍历 `snapshot.registrations`，`ToolOrigin::Mcp { server, tool, .. }` 按 server 聚合 tool 名并排序。

同步更新本文件旧测试：`empty_status_explains_no_servers` 两行；`format_skills_status(&[], &[])` 改为带 cwd/home，断言 `No skills found`。

本任务内同步改 `session_ui.rs` 两处 `format_skills_status(...)` 调用（约 970、1908 行），补上 `&handle.cwd()` 与 `dirs::home_dir().as_deref()`，否则 workspace 编不过。reload 成功后的 dump 循环仍先保留，T5 再删。

- [ ] **Step 4: 跑测试确认通过**

Run: `cargo test -p nanobuild --lib extensions_ui`

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/extensions_ui.rs crates/nanobuild/src/session_ui.rs
git commit -m "$(cat <<'EOF'
feat: format MCP and skills status as truncated tables

EOF
)"
```

---

### Task 2: 斜杠解析与静态菜单

**Files:**
- Modify: `crates/nanobuild/src/input.rs`
- Modify: `crates/nanobuild/src/tui/slash.rs`
- Modify: `crates/nanobuild/src/session_ui_tests.rs`（`parse_slash_commands`）
- Test: `crates/nanobuild/src/input.rs` 现有 `#[cfg(test)]`

**Interfaces:**
- Consumes: 无
- Produces:
  - `parse_input("/mcps")` / `"/mcp"` → `McpList`
  - `parse_input("/mcps reconnect docs")` → `McpReconnect("docs")`
  - InvalidUsage.command 对 MCP 一律 `"/mcps"`，usage `"/mcps [reconnect <server>]"`
  - `parse_input("/skills review a  \"b c\"")` → `SkillInvoke { name: review, args: a  "b c" }`
  - `parse_input("/skills reload extra")` → InvalidUsage，usage `"/skills [reload | <name> [args]]"`
  - `parse_input("/skill")` 与 `"/skill review"` → `Unknown("/skill")` 或专用 Unknown，**不得** `SkillInvoke { name: "skill" }`
  - `pub const BUILTIN_SLASH_NAMES: &[&str]`
  - 静态 COMMANDS：`/mcps`、`/skills`，删除 `/mcp`、`/skill`

- [ ] **Step 1: 写失败的解析测试**

替换 `input.rs` 里 `parse_mcp_list_and_reconnect` / `parse_skill_keeps_original_spaces` / `parse_skills_list_and_reload`：

```rust
#[test]
fn parse_mcps_and_hidden_mcp_alias() {
    assert!(matches!(parse_input("/mcps"), ParsedInput::Slash(SlashCommand::McpList)));
    assert!(matches!(parse_input("/mcp"), ParsedInput::Slash(SlashCommand::McpList)));
    assert!(matches!(
        parse_input("/mcps reconnect docs"),
        ParsedInput::Slash(SlashCommand::McpReconnect(ref s)) if s == "docs"
    ));
    match parse_input("/mcp reconnect") {
        ParsedInput::Slash(SlashCommand::InvalidUsage { command, usage }) => {
            assert_eq!(command, "/mcps");
            assert_eq!(usage, "/mcps [reconnect <server>]");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn parse_skills_invoke_and_reject_skill_command() {
    assert!(matches!(
        parse_input("/skills review a  \"b c\""),
        ParsedInput::Slash(SlashCommand::SkillInvoke { ref name, ref args })
            if name == "review" && args == "a  \"b c\""
    ));
    assert!(matches!(
        parse_input("/skills reload extra"),
        ParsedInput::Slash(SlashCommand::InvalidUsage { command: "/skills", .. })
    ));
    assert!(matches!(
        parse_input("/skill"),
        ParsedInput::Slash(SlashCommand::Unknown(ref s)) if s == "/skill"
    ));
    assert!(matches!(
        parse_input("/skill review"),
        ParsedInput::Slash(SlashCommand::Unknown(ref s)) if s.starts_with("/skill")
    ));
}
```

`slash.rs` 把 `command_descriptions_follow_grok_build_style_without_renaming_commands` 期望改成 `/mcps` 与 `/skills`（无 `/mcp` `/skill`）。静态表原 12 项（含 `/mcp` 与 `/skill`），删 `/skill`、`/mcp`→`/mcps` 后为 11。`slash_matches("/").len()` 与 `slash_prefix_exits_only` 里的 `12` 改为 `11`。

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p nanobuild --lib input::tests slash::tests parse_slash_commands`

Expected: FAIL（仍解析 `/skill review` 为 SkillInvoke，菜单仍是 `/mcp`）。

- [ ] **Step 3: 实现解析与静态表**

`input.rs`：

```rust
const MCP_USAGE: &str = "/mcps [reconnect <server>]";
const SKILLS_USAGE: &str = "/skills [reload | <name> [args]]";
const SKILL_GONE: &str = "unknown command: /skill; use /skills <name> [args] or /<name>";

pub const BUILTIN_SLASH_NAMES: &[&str] = &[
    "help", "exit", "always-approve", "accept-edits", "new", "clear",
    "delete", "compact", "rewind", "resume", "mcp", "mcps", "skills", "skill",
];
```

`parse_input`：`"/mcps" | "/mcp" => parse_mcp_command(parts)`；`"/skills" => parse_skills_command(line, parts)`；`"/skill" => SlashCommand::Unknown(line.to_string())`（整行，含参数）。

`parse_mcp_command` 的 InvalidUsage.command 一律 `"/mcps"`。

`parse_skills_command`：无参数 → List；`reload` 且无后续 → Reload；`reload` 有后续 → InvalidUsage；其它第一个 token 为 name，name 后原始空白保留（从 `line.strip_prefix("/skills")` 再 trim_start，再 split_once 空白），与今日 `/skill` 相同。

`session_ui` 对 `Unknown` 若 `cmd == "/skill" || cmd.starts_with("/skill ")` 打印 `SKILL_GONE`（T5 接线；本任务若 `unknown command: /skill` 已满足 spec 固定提示，可在 Unknown 分支 T5 再换成完整句子）。本任务解析层输出 `Unknown("/skill")` / `Unknown("/skill review")`。

T5 会把提示文案钉成 spec 原句。本任务 `session_ui` Unknown 仍是 `unknown command: {cmd}`，因此 `/skill` 已显示 `unknown command: /skill`。T5 再换成完整 `use /skills…` 句。

`slash.rs` COMMANDS：`/mcp` → `/mcps`（help 不变语义：`List MCP servers or reconnect one`）；删除整个 `/skill` 条目；`/skills` help 改为 `List skills, reload, or invoke one`。

- [ ] **Step 4: 跑测试确认通过**

Run: `cargo test -p nanobuild --lib input::tests tui::slash::tests parse_slash_commands`

Expected: PASS。再 `cargo test -p nanobuild --lib` 修因 `/skill` 解析变化而红的测试。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/input.rs crates/nanobuild/src/tui/slash.rs crates/nanobuild/src/session_ui_tests.rs
git commit -m "$(cat <<'EOF'
feat: parse /mcps and /skills invoke; drop /skill

EOF
)"
```

---

### Task 3: catalog 打标与 SetSkillEnabled

**Files:**
- Modify: `crates/nanobuild-skills/src/catalog.rs`
- Modify: `crates/nanobuild-shell/src/session/mod.rs`（`ExtensionOps`）
- Modify: `crates/nanobuild-shell/src/session/commands.rs`
- Modify: `crates/nanobuild-shell/src/session/handle.rs`
- Modify: `crates/nanobuild-shell/src/session/actor.rs`（idle 与 busy 两处 exhaustive match）
- Modify: 所有 exhaustive `match SessionCommand`（`crates/nanobuild/src/session_ui_tests.rs` 多处、`crates/nanobuild/src/extensions_e2e_tests.rs` 若有）
- Test: `crates/nanobuild-skills/src/catalog.rs`；`crates/nanobuild/tests/skills_cli.rs`

**Interfaces:**
- Produces:
```rust
impl SkillCatalog {
    pub fn with_skill_enabled(&self, name: &str, enabled: bool) -> Self { /* clone + set */ }
}
impl ExtensionOps {
    pub fn set_skill_enabled(&self, name: &str, enabled: bool) { /* disabled list + catalog + 不 publish */ }
    // publish 仍由 actor 调 publish_skills(&self.turn_ctx.bridge)
}
SessionCommand::SetSkillEnabled {
    name: String,
    enabled: bool,
    respond_to: oneshot::Sender<Result<(), String>>,
}
impl SessionHandle {
    pub fn submit_set_skill_enabled(&self, name: String, enabled: bool) -> SubmittedOperation
}
```

Actor：`running.is_some() || skills_reload.is_some()` → `Err("busy")`。**不要**因 `extension_op`（MCP）返回 busy。否则 `extensions.set_skill_enabled` + `publish_skills` + `Ok(())`。同步完成，不 spawn。

- [ ] **Step 1: catalog 单测（先失败）**

```rust
#[test]
fn with_skill_enabled_toggles_only_that_name() {
    let mut cat = SkillCatalog::default();
    // 用现有 info() helper 插入 on/off
    cat.skills.insert("on".into(), info("on", "d", true, false));
    cat.skills.insert("off".into(), info("off", "d", false, false));
    let next = cat.with_skill_enabled("on", false);
    assert!(!next.get("on").unwrap().enabled);
    assert!(!next.get("off").unwrap().enabled);
    assert!(cat.get("on").unwrap().enabled); // 原 catalog 不变
    assert!(next.user_invocable("on").is_none());
    assert!(!next.has_model_invocable());
}
```

`SkillCatalog` 的 `skills` 是 `pub(crate)`，测试在同一模块即可。

- [ ] **Step 2: 跑 catalog 测试确认失败**

Run: `cargo test -p nanobuild-skills --lib catalog::tests::with_skill_enabled_toggles_only_that_name`

Expected: FAIL（方法不存在）。

- [ ] **Step 3: 实现 `with_skill_enabled` 与 ExtensionOps/actor**

`with_skill_enabled`：clone `skills` + `diagnostics`；若 name 存在则改 `enabled`；不存在则原样返回（no-op）。

`ExtensionOps::set_skill_enabled`：锁 `skills_config`，enable 则 `disabled.retain(|n| n != name)`，disable 则若不在则 `push`；然后 `replace_skills(Arc::new(self.skills().with_skill_enabled(name, enabled)))`。

`handle.submit_set_skill_enabled`：与 `submit_skills_reload` 相同的 oneshot 形状，不需要 operation_id 也可沿用 `SubmittedOperation { operation_id: name.clone(), completion }`（operation_id 仅日志；用 uuid 更稳）。

actor **两处** `mailbox.recv` match 都要加臂：

- `run()` 主循环：`running.is_some() || skills_reload.is_some()` → `Err("busy")`；否则 `set_skill_enabled` + `publish_skills` + `Ok(())`。**不要**因 `extension_op` busy。
- `run_manual_compact` 内层（与现有 `SkillsReload => EXTENSION_BUSY` 放一起）：`SetSkillEnabled` → `Err("busy")`。

`rg 'SessionCommand::SkillsReload' --glob '*.rs'` 补每一处 exhaustive match。

所有测试里的 exhaustive match 加：

```rust
SessionCommand::SetSkillEnabled { respond_to, .. } => {
    let _ = respond_to.send(Err("busy".into()));
}
```

假 actor 若要测成功路径，T5 再写；本任务 `skills_cli.rs` 用真 `AgentHost`。

- [ ] **Step 4: skills_cli 集成测试**

```rust
#[tokio::test]
async fn set_skill_enabled_hides_user_and_model_entry() {
    let cwd = leak_tempdir();
    write_skill(&cwd, "review", "name: review\ndescription: Review the diff.", "BODY");
    let handle = spawn_host(cwd.clone(), wiring_from_toml(None, &cwd), vec![completed("ok")]).await;
    assert!(handle.skills_status().iter().any(|s| s.name == "review" && s.enabled));
    let submitted = handle.submit_set_skill_enabled("review".into(), false);
    timeout(Duration::from_secs(5), submitted.completion).await.unwrap().unwrap().unwrap();
    let review = handle.skills_status().into_iter().find(|s| s.name == "review").unwrap();
    assert!(!review.enabled);
    handle.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn set_skill_enabled_busy_during_turn() {
    // 复制 reload_busy_while_turn_running：HangUntilCancel + Prompt 后 submit_set_skill_enabled
    // 断言 completion == Err("busy")
}
```

- [ ] **Step 5: 跑测试**

Run:

```bash
cargo test -p nanobuild-skills --lib catalog::tests::with_skill_enabled_toggles_only_that_name
cargo test -p nanobuild --test skills_cli set_skill_enabled
cargo test -p nanobuild-shell --lib
cargo test -p nanobuild --lib
```

Expected: PASS。

- [ ] **Step 6: Commit**

```bash
git add crates/nanobuild-skills/src/catalog.rs \
  crates/nanobuild-shell/src/session/mod.rs \
  crates/nanobuild-shell/src/session/commands.rs \
  crates/nanobuild-shell/src/session/handle.rs \
  crates/nanobuild-shell/src/session/actor.rs \
  crates/nanobuild/src/session_ui_tests.rs \
  crates/nanobuild/src/extensions_e2e_tests.rs \
  crates/nanobuild/tests/skills_cli.rs
git commit -m "$(cat <<'EOF'
feat: toggle skill enabled in the live catalog

EOF
)"
```

只 add 实际改过的文件。

---

### Task 4: toml_edit 写 `[skills].disabled`

**Files:**
- Modify: `Cargo.toml`（workspace.dependencies 加 `toml_edit = "0.22"`）
- Modify: `crates/nanobuild/Cargo.toml` 依赖 `toml_edit = { workspace = true }`
- Modify: `crates/nanobuild/src/config.rs`
- Modify: `crates/nanobuild/src/lib.rs`（re-export `write_skills_disabled`）
- Test: `crates/nanobuild/tests/cli_config.rs` 或同文件 `config.rs` 的 `#[cfg(test)]`

**Interfaces:**
- Produces:
```rust
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SkillsDisabledError {
    #[error("{0}")]
    Io(String),
    #[error("config is not valid TOML")]
    InvalidToml,
    #[error("skills.disabled is not an array")]
    DisabledNotArray,
}

pub fn write_skills_disabled(path: &Path, name: &str, enabled: bool) -> Result<(), SkillsDisabledError>
```

语义按 spec 5.3：文件不存在则创建 `[skills]\ndisabled = ["name"]`；保留注释；`disabled` 非数组则 `DisabledNotArray` 且不写；空数组保留 `disabled = []`；含 `api_key` 时 `write_config_atomic(..., true)`。

- [ ] **Step 1: 写失败测试**

```rust
#[test]
fn write_skills_disabled_preserves_comments_and_other_keys() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "# keep me\napi_key = \"x\"\n\n[skills]\n# paths stay\npaths = [\"~/extra\"]\n").unwrap();
    write_skills_disabled(&path, "review", false).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("# keep me"), "{text}");
    assert!(text.contains("paths = [\"~/extra\"]"), "{text}");
    assert!(text.contains("review"), "{text}");
    write_skills_disabled(&path, "review", true).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("disabled"), "{text}");
    assert!(!text.contains("\"review\""), "{text}");
}

#[test]
fn write_skills_disabled_rejects_non_array_disabled() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "[skills]\ndisabled = \"review\"\n").unwrap();
    let err = write_skills_disabled(&path, "other", false).unwrap_err();
    assert!(matches!(err, SkillsDisabledError::DisabledNotArray));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "[skills]\ndisabled = \"review\"\n");
}

#[test]
fn write_skills_disabled_creates_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(".nanobuild").join("config.toml");
    write_skills_disabled(&path, "review", false).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("[skills]"), "{text}");
    assert!(text.contains("review"), "{text}");
}
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p nanobuild --test cli_config write_skills_disabled -- --nocapture`

Expected: FAIL（符号不存在）。若测试放在 `config.rs` 内：`cargo test -p nanobuild --lib config::`

- [ ] **Step 3: 实现**

Workspace `Cargo.toml` `[workspace.dependencies]` 加 `toml_edit = "0.22"`。`nanobuild` crate 依赖它。

```rust
pub fn write_skills_disabled(path: &Path, name: &str, enabled: bool) -> Result<(), SkillsDisabledError> {
    let original = match std::fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(SkillsDisabledError::Io(err.to_string())),
    };
    let mut doc = match original.as_deref() {
        None => toml_edit::DocumentMut::new(),
        Some(text) => text.parse::<toml_edit::DocumentMut>().map_err(|_| SkillsDisabledError::InvalidToml)?,
    };
    let skills = doc.entry("skills").or_insert(toml_edit::Item::Table(toml_edit::Table::new()));
    let table = skills.as_table_mut().ok_or(SkillsDisabledError::InvalidToml)?;
    if table.contains_key("disabled") && !table["disabled"].is_array() {
        return Err(SkillsDisabledError::DisabledNotArray);
    }
    let disabled = table.entry("disabled").or_insert(toml_edit::value(toml_edit::Array::new()));
    let arr = disabled.as_array_mut().ok_or(SkillsDisabledError::DisabledNotArray)?;
    if enabled {
        arr.retain(|v| v.as_str() != Some(name));
    } else if !arr.iter().any(|v| v.as_str() == Some(name)) {
        arr.push(name);
    }
    let has_key = original.as_deref().is_some_and(|t| t.contains("api_key"))
        || doc.get("api_key").is_some();
    write_config_atomic(path, &doc.to_string(), has_key)
        .map_err(|err| SkillsDisabledError::Io(err.to_string()))
}
```

含 `api_key` 的 Unix 0600 断言可复用 `cli_config.rs` 里现有 `write_config_with_key_is_0600` 模式。

- [ ] **Step 4: 跑测试确认通过**

Run: `cargo test -p nanobuild --lib config::` 以及 `cargo test -p nanobuild --test cli_config write_skills_disabled`

Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add Cargo.toml crates/nanobuild/Cargo.toml Cargo.lock crates/nanobuild/src/config.rs crates/nanobuild/src/lib.rs crates/nanobuild/tests/cli_config.rs
git commit -m "$(cat <<'EOF'
feat: persist skills.disabled with toml_edit

EOF
)"
```

---

### Task 5: session_ui 叠层类型、回退、预检、回执

**Files:**
- Modify: `crates/nanobuild/src/session_ui.rs`
- Modify: `crates/nanobuild/src/tui/mod.rs`（`SessionView` 默认方法）
- Modify: `crates/nanobuild/src/tui/app.rs`（TuiView 先返回 true 的空实现也可放到 T6；本任务 TuiView 可仍默认 false，T6 再改 true——**本任务 TuiView 保持 false**，避免半成品叠层）
- Modify: `crates/nanobuild/src/lib.rs`（`SessionUiOptions` 加 `config_path: Option<PathBuf>`，`run()` 传入 `home.as_ref().map(config_path)`）
- Modify: `crates/nanobuild/src/session_ui_tests.rs`、`extensions_e2e_tests.rs` 的 `SessionView` impl
- Test: `session_ui_tests.rs` 注入 `/mcps` `/skills` `/skills nosuch`

**Interfaces:**
- Produces:
```rust
pub struct McpsOverlayRow {
    pub name: String,
    pub status: McpServerStatus,
    pub tool_count: usize,
    pub last_error: Option<String>,
    pub tools: Vec<String>,
}
pub struct McpsOverlay {
    pub servers: Vec<McpsOverlayRow>,
    pub selected: usize,
    pub expanded: BTreeSet<String>,
}
pub enum SkillsOverlayItem {
    Skill(SkillInfo),
    Diagnostic(SkillDiagnostic),
}
pub struct SkillsOverlay {
    pub items: Vec<SkillsOverlayItem>,
    pub selected: usize,
}
// InputEvent:
McpsReconnect { server: String },
SkillsReload,
SkillsToggle { name: String },

impl SessionView {
    fn set_mcps_overlay(&mut self, overlay: Option<McpsOverlay>) -> bool { let _ = overlay; false }
    fn set_skills_overlay(&mut self, overlay: Option<SkillsOverlay>) -> bool { let _ = overlay; false }
    fn set_skill_slash_entries(&mut self, entries: &[SkillSlashEntry]) { let _ = entries; }
}

pub struct SkillSlashEntry {
    pub command: String,
    pub help: String,
    pub tab: String,
}
```

`open_mcps_overlay(view, servers, tools_by_server)`：构造 `McpsOverlay`（selected 钳在 `0..len`，空则 selected=0）；若 `set_mcps_overlay(Some(..))` 为 false，则 `format_mcp_status` 逐行 `system` Info，并 `set_skills_overlay(None)`。TUI 承接则禁止 system dump，且关掉 skills 叠层。

`open_skills_overlay` 对称。items = 全部 Skill（含 disabled）再接 diagnostics。

调用：抽出 `fn preview_skill_invoke(cache, name) -> Result<(), &'static str>`，在 `SkillInvoke` 与 `Unknown` 且 catalog 有该名时调用。错误 TUI toast、回退 `system` Error。不 `echo_skill_user`。`Unknown` 且 catalog 无该名：若整行是 `/skill` 或 `/skill …` → spec 迁移句；否则 `unknown command: {cmd}`。

reload 完成：若 `hosts`（本任务假视图 false）则 `system("skills reloaded")` + 回退表格；**删除**今日成功后无条件 dump。reconnect 完成：假视图仍 `system("mcp reconnect completed")`。

`InputEvent::SkillsToggle`：`session_busy || skills_rx.is_some()` → toast/system `busy`，不写盘。无 `config_path` → `no user config path`。否则 `write_skills_disabled`；失败 toast/system 且不 submit；成功 `submit_set_skill_enabled`，把 completion 放进新的 `skill_toggle_rx`（或复用一个 oneshot 槽）。完成后续 `skills_cache = handle.skills_status()`，刷新 slash entries 与开着的叠层（假视图无叠层）。actor busy：`saved to config; press r to apply`。

`InputEvent::McpsReconnect` / `SkillsReload`：与现有 slash 分支同一 busy 检查。

`/new` `/clear` resume 换会话、delete 确认：`set_mcps_overlay(None); set_skills_overlay(None)`。

`SessionEvent::McpServersUpdated` 在更新 `mcp_cache` 之后：若 `mcps_overlay_open`，用新 cache + `mcp_tools_by_server(handle.mcp_snapshot())` 重建 overlay，按 server name 保住 `selected` 与 `expanded`。Connecting→Ready 必须反映在开着的叠层上。

启动与每次 skills_cache 更新：`view.set_skill_slash_entries(&skill_slash_entries(&skills_cache))`。`skill_slash_entries` 本任务可返回空 vec，T7 填逻辑；或本任务就实现过滤 `enabled && user_invocable && !BUILTIN_SLASH_NAMES.contains(name)`，T7 只接线 slash 匹配。**本任务实现 `skill_slash_entries`。**

```rust
pub fn skill_slash_entries(skills: &[SkillInfo]) -> Vec<SkillSlashEntry> {
    let mut rows: Vec<_> = skills.iter()
        .filter(|s| s.enabled && s.user_invocable && !BUILTIN_SLASH_NAMES.contains(&s.name.as_str()))
        .map(|s| SkillSlashEntry {
            command: format!("/{}", s.name),
            help: truncate_ellipsis(&s.description, 60),
            tab: if s.argument_hint.is_some() { format!("/{} ", s.name) } else { format!("/{}", s.name) },
        })
        .collect();
    rows.sort_by(|a, b| a.command.cmp(&b.command));
    rows
}
```

`SkillSlashEntry` 与 `skill_slash_entries` 放 `crates/nanobuild/src/tui/slash.rs`。T7 使用。

`SessionUiOptions.config_path: Option<PathBuf>`。所有构造处补 `config_path: None`（测试）或 `home.map(config_path)`（`run()`）。

- [ ] **Step 1: 写 session_ui 失败测试**

不要抄 `slash_help_then_exit_returns_zero`（它不捕获 `system`）。抄 **`/mcp reconnect` 悬挂测试**（约 2980 行）：`RecordingView` + `run_session_loop_with_factory`，从 `view.systems` 读行。最小骨架：

```rust
#[tokio::test]
async fn mcps_lists_without_single_line_dump() {
    // 复用 session_ui_tests 里 RecordingView + run_session_loop_with_factory 的 spawn。
    // input_tx.send("/mcps"); input_tx.send("/exit");
    let lines = systems.lock().unwrap().join("\n");
    assert!(lines.contains("No MCP servers configured"), "{lines}");
    assert!(lines.contains("[mcp_servers.<name>]"), "{lines}");
}
```

具体 spawn 参数从同文件 `/mcp reconnect docs` 测试抄，不要发明新的 session 启动方式。

`skills_unknown_does_not_echo_user`：同样夹具发 `/skills nosuch`，断言 systems 含 `unknown skill: nosuch`，且 transcript 无对应 user echo（`turn_ended` 仍 0）。

`skill_command_prints_migration_hint`：发 `/skill review`，systems 含 `use /skills <name> [args] or /<name>`。

`SessionUiOptions` 所有字面量补 `config_path: None`：`session_ui.rs` 两个 helper、`lib.rs` 的 `run()`（那里用 `home.as_ref().map(config_path)`）、`crates/nanobuild/tests/mcp_config.rs` 两处。`Line("/mcp")` 的 e2e/mcp_config 测试保留（别名）。把 `parse_slash_commands` 与 session_ui 里 `/skill review` 调用测试改 `/skills review`。

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p nanobuild --lib mcps_lists_without_single_line_dump skills_unknown_does_not_echo_user skill_command_prints_migration_hint`

Expected: FAIL。

- [ ] **Step 3: 实现 session_ui 接线**

按 Interfaces 改 `handle_parsed_line`、reload/reconnect 完成臂、`install_prepared_session`、`InputEvent` match。`preview_skill_invoke`：

```rust
fn preview_skill_invoke(skills: &[SkillInfo], name: &str) -> Result<(), &'static str> {
    match skills.iter().find(|s| s.name == name) {
        Some(s) if s.enabled && s.user_invocable => Ok(()),
        Some(s) if !s.enabled => Err("skill is disabled"),
        Some(_) => Err("skill is not user-invocable"),
        None => Err("unknown skill"),
    }
}
```

未知 skill 的完整句：`format!("unknown skill: {name}")`。

Unknown `/<name>`：先 `unknown_skill_parts`；若 catalog 有该名则预检（disabled 不再说 unknown command）；无该名保持 `unknown command`。

- [ ] **Step 4: 跑测试**

Run: `cargo test -p nanobuild --lib` 与 `cargo test -p nanobuild --test skills_cli`

Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/session_ui.rs crates/nanobuild/src/tui/mod.rs crates/nanobuild/src/lib.rs crates/nanobuild/src/session_ui_tests.rs crates/nanobuild/src/extensions_e2e_tests.rs crates/nanobuild/src/tui/slash.rs
git commit -m "$(cat <<'EOF'
feat: gate skill invoke and list MCP/skills as tables

EOF
)"
```

---

### Task 6: TuiView 叠层绘制与键盘

**Files:**
- Modify: `crates/nanobuild/src/tui/app.rs`
- Modify: `crates/nanobuild/src/tui/mod.rs`（若类型 re-export）
- Test: `app.rs` 内现有 `headless_for_test` 测试模块（对齐 `resume_picker_overlays_history_and_emits_selected_path`）

**Interfaces:**
- Consumes: `McpsOverlay` / `SkillsOverlay` / `InputEvent::{McpsReconnect,SkillsReload,SkillsToggle}`
- Produces: `TuiView::set_mcps_overlay` / `set_skills_overlay` 返回 `true`；Esc 关叠层无 `InputEvent`；↑↓ 改 selected；MCP Enter 切换 `expanded`；MCP `r` → `McpsReconnect`；Skills `r` → `SkillsReload`；Skills Enter 对 `Skill` 项 → `Line("/skills {name}")` 并关叠层；Skills Space 对 `Skill` 项 → `SkillsToggle { name }`；诊断项 Enter/Space 无事件；MCP Space 无事件；未绑定键 / Paste 吞掉

绘制：标题按 spec 4.1/4.2；行用 `plain_selection_row_with_detail`（name+badge 做 label，source+description 或 error 做 detail）。MCP 状态色：`Ready=ACCENT_SUCCESS`、`Connecting=RUNNING`、`AuthRequired=WRITING`、`Failed=FAILED`、其它 `DIM`。展开工具行缩进、不可选，计入 `slash_rows`。

优先级：permission > delete > rewind > session picker > **mcps/skills** > slash。`slash_card_open` 在 mcps/skills 开着时为 false。`dispatch_key`：**在 `try_handle_esc_policy` 之前**处理 mcps/skills 的 Esc（与 `slash_card_open && Esc` 相同），否则 Esc 会武装 rewind。↑↓/`handle_wheel` 在 picker 分支旁加上 mcps/skills。`allocate_screen.slash_rows` 加上 overlay 可视行数。Paste 与 picker 一样在 `handle_crossterm` 顶部吞掉。

`set_mcps_overlay(Some)` 时 `set_skills_overlay` 内部清掉，反之亦然。`selected` 越界钳位。刷新时按 name 保住 selected 与 expanded。

- [ ] **Step 1: 写 TuiView 失败测试**

```rust
#[test]
fn mcps_overlay_lists_servers_and_reconnects_selected() {
    let mut v = TuiView::headless_for_test(80, 24);
    let overlay = McpsOverlay {
        servers: vec![
            McpsOverlayRow {
                name: "docs".into(),
                status: McpServerStatus::Ready,
                tool_count: 2,
                last_error: None,
                tools: vec!["echo".into(), "search".into()],
            },
        ],
        selected: 0,
        expanded: BTreeSet::new(),
    };
    assert!(v.set_mcps_overlay(Some(overlay)));
    let _ = v.draw();
    assert!(buffer_has(&v, "MCP servers"));
    assert!(buffer_has(&v, "docs"));
    assert!(buffer_has(&v, "ready"));
    assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());
    let _ = v.draw();
    assert!(buffer_has(&v, "echo"));
    assert!(matches!(
        v.handle_crossterm(key('r')),
        Some(InputEvent::McpsReconnect { ref server }) if server == "docs"
    ));
    assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    let _ = v.draw();
    assert!(!buffer_has(&v, "MCP servers"));
}

#[test]
fn skills_overlay_enter_invokes_and_space_toggles() {
    let mut v = TuiView::headless_for_test(80, 24);
    let skill = SkillInfo { name: "review".into(), description: "Review the diff.".into(),
        path: PathBuf::from("/repo/.nanobuild/skills/review/SKILL.md"),
        base_directory: PathBuf::from("/repo/.nanobuild/skills/review"),
        source: "/repo/.nanobuild/skills".into(), hash: "h".into(),
        enabled: true, user_invocable: true, disable_model_invocation: false, argument_hint: None };
    assert!(v.set_skills_overlay(Some(SkillsOverlay {
        items: vec![SkillsOverlayItem::Skill(skill)],
        selected: 0,
    })));
    assert!(matches!(
        v.handle_crossterm(key(' ')),
        Some(InputEvent::SkillsToggle { ref name }) if name == "review"
    ));
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::Line(ref s)) if s == "/skills review"
    ));
}

#[test]
fn mcps_overlay_swallows_space_and_paste() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_mcps_overlay(Some(McpsOverlay { servers: vec![], selected: 0, expanded: BTreeSet::new() }));
    assert!(v.handle_crossterm(key(' ')).is_none());
    assert!(v.handle_crossterm(Event::Paste("secret".into())).is_none());
    assert!(!buffer_has(&v, "secret"));
}
```

`handle_crossterm` 已收 `Event`（现有 paste 测试同样写法）。空 MCP 叠层上按 `r` 无 `InputEvent`。把 `Event::Paste` 加进 `dispatch` 里与 session picker 相同的吞掉分支（`self.mcps.is_some() || self.skills.is_some()`）。

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p nanobuild --lib mcps_overlay_lists_servers skills_overlay_enter mcps_overlay_swallows`

Expected: FAIL（`set_mcps_overlay` 仍 false）。

- [ ] **Step 3: 实现绘制与键盘**

照抄 `handle_session_picker_key` / 绘制分支。注意 `slash_rows`：`servers.len() + expanded_tool_lines` 或 `items.len()`，空态至少 2 行正文。

刷新 helper（供 TuiView 内部 `set_*`）：

```rust
fn retain_overlay_selection(old_name: Option<&str>, names: impl Iterator<Item = String>) -> usize
```

TuiView 存 `mcps: Option<McpsOverlay>`、`skills: Option<SkillsOverlay>`。`set_mcps_overlay(Some)` 时 `self.skills = None`。

- [ ] **Step 4: 跑测试确认通过**

Run: `cargo test -p nanobuild --lib mcps_overlay skills_overlay resume_picker slash_card`

Expected: PASS。现有 picker/slash 测试不得红。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/app.rs crates/nanobuild/src/tui/mod.rs
git commit -m "$(cat <<'EOF'
feat: render MCP and skills picker overlays

EOF
)"
```

---

### Task 7: 动态 slash、toggle 联通、文档

**Files:**
- Modify: `crates/nanobuild/src/tui/slash.rs`（`slash_matches_with`）
- Modify: `crates/nanobuild/src/tui/input_box.rs`（`slash_matches` / `overlay_open` / Tab 必须看见动态 Skill，否则 `/review` 对内置表匹配为空，浮层不会出现）
- Modify: `crates/nanobuild/src/tui/app.rs`（`set_skill_slash_entries` 写入 InputBox + 自己的副本）
- Modify: `crates/nanobuild/src/session_ui.rs`（叠层开着时 reload/reconnect/toggle 完成走 toast + `refresh_*_overlay`；`hosts` 为 true）
- Modify: `README.md`、`README.zh-CN.md` 命令表
- Test: `slash.rs`；`app.rs` slash 动态行；`session_ui_tests` 若有 TUI 则不强制 PTY

**Interfaces:**
- Consumes: T5 的 `skill_slash_entries`、`BUILTIN_SLASH_NAMES`
- Produces: 输入 `/rev` 同时出现 `/rewind` 与 Skill `/review`；disable 后 `/review` 从菜单消失（session_ui 刷新 entries）

叠层开着的回执（TuiView 已 hosts=true）：

- reconnect 开始：`view.toast("reconnecting docs", 2s)`，不要 `system("reconnecting …")`
- reconnect 完成：toast `mcp reconnect completed` 或错误；刷新 mcps overlay（用最新 cache + `mcp_tools_by_server`）
- reload 完成：toast `skills reloaded`；**禁止** `format_skills_status` 循环；刷新 skills overlay 与 slash entries

`session_ui` 需要知道叠层是否开着才能选 toast vs system。用 `set_*` 返回值记 `mcps_overlay_open: bool` / `skills_overlay_open: bool` 局部变量：每次 `set_mcps_overlay(Some)` 成功则 true，`None` 则 false。

- [ ] **Step 1: 动态 slash 失败测试**

```rust
#[test]
fn slash_matches_includes_skill_rows_after_builtins() {
    let skills = vec![SkillSlashEntry {
        command: "/review".into(),
        help: "Review the diff.".into(),
        tab: "/review ".into(),
    }];
    let names: Vec<_> = slash_matches_with("/rev", &skills).into_iter().map(|e| e.command().to_string()).collect();
    assert_eq!(names, vec!["/rewind".to_string(), "/review".to_string()]);
}

#[test]
fn slash_static_table_excludes_mcp_and_skill() {
    assert!(!slash_commands().iter().any(|e| e.command == "/mcp" || e.command == "/skill"));
    assert!(slash_commands().iter().any(|e| e.command == "/mcps"));
}
```

`SlashEntry` 保持 `'static` 内置表。新增：

```rust
pub struct SlashEntryView {
    pub command: String,
    pub help: String,
    pub tab: String,
}
pub fn slash_matches_with(buffer: &str, skills: &[SkillSlashEntry]) -> Vec<SlashEntryView>
```

先静态 COMMANDS（仍 `'static`）再 skills。`InputBox::selected_slash` / `entry_for` / `tab_complete` 改为 `Option<SlashEntryView>`（拥有 String），禁止继续返回 `&'static SlashEntry`。

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p nanobuild --lib slash_matches_includes_skill_rows slash_static_table_excludes`

Expected: FAIL。

- [ ] **Step 3: 实现匹配与 TuiView 存储**

`InputBox` 持有 `skill_slash: Vec<SkillSlashEntry>`。`overlay_open`、`move_slash`、Tab 补全、`slash_visible` 全部走 `slash_matches_with(buffer, &self.skill_slash)`。只改 `app.rs` 的绘制匹配不够：`/review` 对静态表为零命中，浮层根本不会打开。

`TuiView::set_skill_slash_entries` 写入 InputBox 并 `dirty = true`。绘制 slash 卡用同一份 matches（`command` / `help` / `tab`）。Skill 行 Tab 填 `tab`（有 `argument_hint` 时带尾空格）。

- [ ] **Step 4: 叠层回执 toast + README**

README 两语种：公开命令改为 `/mcps`、`/mcps reconnect <server>`、`/skills`、`/skills reload`、`/skills <name> [args]`、`/<name>`；注明 `/mcp` 隐藏别名；删除 `/skill`；Space 写 `[skills].disabled`。只改命令/Skills 操作段，不顺手改无关章节。

- [ ] **Step 5: 跑测试**

Run:

```bash
cargo test -p nanobuild --lib
cargo test -p nanobuild --test skills_cli
cargo test -p nanobuild-shell --lib
cargo test -p nanobuild-skills --lib catalog
```

Expected: PASS。

- [ ] **Step 6: Commit**

```bash
git add crates/nanobuild/src/tui/slash.rs crates/nanobuild/src/tui/app.rs crates/nanobuild/src/tui/input_box.rs crates/nanobuild/src/session_ui.rs README.md README.zh-CN.md
git commit -m "$(cat <<'EOF'
feat: advertise invocable skills in the slash menu

EOF
)"
```

---

## Spec 覆盖

| Spec | 任务 |
| --- | --- |
| 3.1 解析 / `/mcps` 别名 / 删除 `/skill` | T2 |
| 3.2 `/` 菜单静态 + 动态 Skill + 撞名集合 | T2、T5 `skill_slash_entries`、T7 |
| 3.4 调用预检 | T5 |
| 4 叠层一行一项、互斥、吞键、换会话关闭 | T6、T5 关闭 |
| 4.1 MCP 行/色/展开/r/toast | T1 文案、T6 绘制、T7 回执 |
| 4.2 Skills 行/徽章/诊断/Enter/Space/r | T1、T5、T6、T7 |
| 4.3 回退表格 | T1、T5 |
| 5 toggle 写盘 + catalog + busy 拆分 | T3、T4、T5 |
| 6 SessionView / InputEvent / toml_edit | T4–T7 |
| 8 测试清单 | 各任务 Step 1 |
| 9 README | T7 |
| A1–A11 | T5–T7 联通 |

不在本计划：MCP 增删/OAuth、`/help` 换皮、PTY 手测。
