# Session UX Alignment Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 在现有 nanobuild MVP 上落地规格 `docs/superpowers/specs/2026-08-19-session-ux-alignment-design.md` 的 7 点：bash 会话态、后台任务、权限中间档、SystemReminder、compact、prompt 队列、bash 流式输出。

**Architecture:** 不改 crate 依赖方向。会话态 / 任务表挂在已有的那一份 `Arc<ToolBridge>` 上。Reminder 是 `ConversationItem` 新变体，出网仍编成 user。Compact 与队列进 `nanobuild-shell`：手动 compact 在 actor 内串行，队列状态以 actor 快照为准。权限 grant 进 `PermissionHandle`。tools 通过 `ToolContext.output` 推字节，不依赖 `SessionEvent`。

**Tech Stack:** 现有 workspace（Rust 1.85 / edition 2021 / tokio / serde_json / clap / tempfile）。不新增 crate。后台与前台共用现有 `process_group(0)` + `libc::kill(-pgid, …)`。

**grok-build reference baseline（只参考语义，不产生依赖）：** shell 状态保密原则见 `crates/codegen/xai-grok-tools/src/computer/local/shell_state.rs` 的私有 pipe；后台 timeout / 转后台 deadline 见 `crates/codegen/xai-grok-tools/src/implementations/grok_build/bash/mod.rs`；任务终态与通知见 `crates/codegen/xai-grok-shell/src/terminal/background_task.rs`；actor 权威队列快照见 `crates/codegen/xai-grok-shell/src/session/prompt_queue.rs` 与 `crates/codegen/xai-grok-pager/src/app/dispatch/queue.rs`。nanobuild 只移植这些约束，保留本规格的薄实现。

## Global Constraints

- 独立仓库，不依赖 grok crate；符号用 MVP 名
- 只做 macOS / Linux
- 同轮 tool call **仍然串行**
- `search_replace` 空 `old_string` 仍然非法
- 工具名保持 `bash` / `write_file`；新增第七工具 `await_bash`（自动放行）
- 文件类工具路径仍相对**会话 cwd**；只有 bash 用 `ShellState.cwd`
- `bash` timeout 仍是毫秒，上限 `300000`。纯前台和 `block_until_ms>0` 省略/0 时默认 `120000`；立即后台省略/0 时无 deadline；任何显式正数 timeout 在转后台后仍生效
- 无头 Default 对需确认的工具仍回 `Cancelled` 并结束 turn
- 交互 `N` = Deny 并继续；Ctrl-C = Cancel（并清空尚未开始的队列、只杀前台 bash）
- stationarity：相同 tool 8 次 nudge、16 次停；纯 `true` 4 次停（判定看用户原始 command）
- `--max-turns` 语义不变
- 重试策略不变；上下文超限每个 Prompt 最多 compact+重试 1 次
- `SessionEvent` 仍是单消费者 `mpsc`；第一轮 `Prompt` 前恰好 `subscribe()` 一次
- UI 的 running/queued 状态只来自 actor 发布的 `PromptQueueState`；不得从 `PromptQueued` / `TurnEnded` 自行计数
- JSONL 追加成功才算写入；`replace_items` 走已有 rewrite+rename
- 每个 session 只构造一次 `ToolBridge`
- 测试用 `uv` 无关；一律 `cargo test` / `cargo test -p <crate> --offline`
- 真模型 E2E 不是合并门槛
- 历史 plan `docs/superpowers/plans/2026-08-18-nanobuild-mvp.md` 不改写

---

## File Structure

```text
crates/nanobuild-types/src/conversation.rs          # +SystemReminder
crates/nanobuild-types/src/conversation/{chat_completions,responses,messages}.rs
crates/nanobuild-types/tests/{chat_completions,responses,messages}.rs
crates/nanobuild-chat/src/{handle,commands,actor,persist}.rs
crates/nanobuild-chat/src/compact.rs                 # NEW: split_for_compact
crates/nanobuild-chat/tests/persist.rs
crates/nanobuild-tools/src/{lib,tool,permission,bridge,dispatch}.rs
crates/nanobuild-tools/src/shell_state.rs            # NEW
crates/nanobuild-tools/src/tasks.rs                  # NEW
crates/nanobuild-tools/src/implementations/{bash,await_bash,mod}.rs
crates/nanobuild-tools/tests/{bash,bridge,edit_tools}.rs
crates/nanobuild-agent/src/{config,prompt}.rs
crates/nanobuild-agent/tests/prompt.rs
crates/nanobuild-shell/src/session/{mod,actor,commands,events,turn,tool_calls,stationarity}.rs
crates/nanobuild-shell/src/session/compact.rs        # NEW
crates/nanobuild-shell/tests/{turn_loop,cancel}.rs
crates/nanobuild-sampler/src/scripted.rs             # +测试用 gated response
crates/nanobuild/src/{cli,lib,session_ui,input,permission_ui,permission_headless,headless}.rs
crates/nanobuild/tests/{cli_config,session_ui,headless}.rs
README.md  README.zh-CN.md
docs/superpowers/specs/2026-08-18-nanobuild-mvp-design.md
```

---

### Task 1: bash 会话态（cwd + export）

**Files:**
- Create: `crates/nanobuild-tools/src/shell_state.rs`
- Modify: `crates/nanobuild-tools/src/lib.rs`
- Modify: `crates/nanobuild-tools/src/bridge.rs`（`ToolBridge` 持有 `Arc<Mutex<ShellState>>`）
- Modify: `crates/nanobuild-tools/src/implementations/bash.rs`（包装命令、结束后 `apply_dump`）
- Test: `crates/nanobuild-tools/tests/bash.rs`

**Interfaces:**
- Consumes: 现有 `BashTool` / `BashRegistry` / `ToolContext.cwd`（会话根）
- Produces:
  ```rust
  pub struct ShellState {
      pub cwd: PathBuf,
      pub exports: String,
  }
  impl ShellState {
      pub fn new(session_cwd: PathBuf) -> Self;
      pub fn wrap_command(&self, command: &str, state_path: &Path) -> String;
      pub fn apply_dump(&mut self, dump: &str) -> bool; // true = 更新成功
  }
  pub fn private_state_file() -> std::io::Result<tempfile::NamedTempFile>;
  impl ToolBridge {
      pub fn shell_state(&self) -> Arc<Mutex<ShellState>>;
  }
  ```
  `ToolBridge::mvp()` / `new()` 在第一次 `bash` 前必须能拿到 state。`new()` 还没有会话 cwd：`BashTool` 在 `run` 里若 state.cwd 为空则用 `ctx.cwd` 初始化。

- [ ] **Step 1: 写失败测试**

在 `crates/nanobuild-tools/tests/bash.rs` 追加：

```rust
#[tokio::test]
async fn second_call_sees_cd_and_exported_var() {
    let dir = tempfile::tempdir().unwrap();
    let nested = dir.path().join("nested");
    std::fs::create_dir(&nested).unwrap();
    let registry = Arc::new(BashRegistry::new());
    let state = Arc::new(std::sync::Mutex::new(
        nanobuild_tools::ShellState::new(dir.path().to_path_buf()),
    ));
    let tool = BashTool {
        registry,
        state: state.clone(),
    };
    let ctx = ToolContext {
        cwd: dir.path().to_path_buf(),
        cancel: CancellationToken::new(),
        output: None,
    };
    let first = tool
        .run(
            &ctx,
            BashArgs {
                command: format!("cd '{}' && export FOO=bar", nested.display()),
                timeout: Some(5_000),
                description: None,
                background: None,
                block_until_ms: None,
            },
        )
        .await;
    assert!(first.ok, "{}", first.prompt_text);
    let second = tool
        .run(
            &ctx,
            BashArgs {
                command: "pwd; printf '%s' \"$FOO\"".into(),
                timeout: Some(5_000),
                description: None,
                background: None,
                block_until_ms: None,
            },
        )
        .await;
    assert!(second.ok, "{}", second.prompt_text);
    assert!(
        second.prompt_text.contains("nested"),
        "{}",
        second.prompt_text
    );
    assert!(second.prompt_text.contains("bar"), "{}", second.prompt_text);
}

#[test]
fn apply_dump_drops_internal_nanobuild_vars() {
    let mut state = nanobuild_tools::ShellState::new(std::env::temp_dir());
    let dump = format!(
        "{}\nexport FOO='ok'\nexport NANOBUILD_SHELL_STATE='/tmp/x'\nexport SHLVL='2'\n",
        std::env::temp_dir().display()
    );
    assert!(state.apply_dump(&dump));
    assert!(state.exports.contains("FOO="));
    assert!(!state.exports.contains("NANOBUILD_SHELL_STATE"));
    assert!(!state.exports.contains("SHLVL="));
}

#[cfg(unix)]
#[test]
fn private_state_file_is_mode_0600_and_removed_on_drop() {
    use std::os::unix::fs::PermissionsExt;

    let file = nanobuild_tools::private_state_file().unwrap();
    let path = file.path().to_path_buf();
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    drop(file);
    assert!(!path.exists());
}
```

本任务 Step 1 先把 `background` / `block_until_ms` / `output` 加成 `#[serde(default)]` 字段，值忽略，避免后面任务改测试签名。`ToolContext.output` 本任务就加上，类型：

```rust
pub struct ToolOutputDelta {
    pub text: String,
}
pub struct ToolContext {
    pub cwd: PathBuf,
    pub cancel: CancellationToken,
    pub output: Option<tokio::sync::mpsc::UnboundedSender<ToolOutputDelta>>,
}
```

所有现存 `ToolContext { cwd, cancel }` 构造点补 `output: None`（`crates/nanobuild-tools/tests/*`、`crates/nanobuild-shell/src/session/tool_calls.rs`）。

- [ ] **Step 2: 跑测试，确认失败**

```bash
cargo test -p nanobuild-tools --offline --test bash second_call_sees_cd_and_exported_var
```

Expected: FAIL（`BashTool` 没有 `state`，或第二次 `pwd` 回到会话根）。

- [ ] **Step 3: 最小实现**

`shell_state.rs`：

```rust
use std::path::{Path, PathBuf};

const DROP_PREFIX: &str = "NANOBUILD_";
const DROP_EXACT: &[&str] = &["_", "SHLVL", "PPID", "PWD", "OLDPWD", "PS1", "PS2"];

pub struct ShellState {
    pub cwd: PathBuf,
    pub exports: String,
}

impl ShellState {
    pub fn new(session_cwd: PathBuf) -> Self {
        Self {
            cwd: session_cwd,
            exports: String::new(),
        }
    }

    pub fn wrap_command(&self, command: &str, state_path: &Path) -> String {
        let cwd = shell_single_quote(&self.cwd.to_string_lossy());
        let state = shell_single_quote(&state_path.to_string_lossy());
        let mut script = format!("cd {cwd} || exit 1\n");
        if !self.exports.is_empty() {
            script.push_str(&self.exports);
            if !self.exports.ends_with('\n') {
                script.push('\n');
            }
        }
        script.push_str(command);
        script.push('\n');
        script.push_str(&format!(
            "status=$?\n{{ pwd; export -p; }} > {state}\nexit \"$status\"\n"
        ));
        script
    }

    pub fn apply_dump(&mut self, dump: &str) -> bool {
        let mut lines = dump.lines();
        let Some(cwd) = lines.next() else {
            return false;
        };
        let cwd = PathBuf::from(cwd);
        if !cwd.is_absolute() || !cwd.is_dir() {
            return false;
        }
        let mut kept = String::new();
        for line in lines {
            if let Some(name) = export_name(line) {
                if DROP_EXACT.contains(&name) || name.starts_with(DROP_PREFIX) {
                    continue;
                }
            }
            kept.push_str(line);
            kept.push('\n');
        }
        self.cwd = cwd;
        self.exports = kept;
        true
    }
}

fn export_name(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("export ")?;
    rest.split('=').next()
}

fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}
```

`BashTool` 增加 `state: Arc<Mutex<ShellState>>`。`private_state_file()` 用 `tempfile::Builder` / `NamedTempFile` 创建文件；Unix 下创建时明确 `.mode(0o600)`。`run` 里：

1. `let mut guard = self.state.lock()`；若 `cwd` 仍是占位空路径则设为 `ctx.cwd`。
2. `let state_file = private_state_file()?; let state_path = state_file.path().to_path_buf();`。guard 必须一直活到 dump 读取完成，禁止先拼普通 `/tmp` 路径让 shell 创建。
3. `let wrapped = guard.wrap_command(&args.command, &state_path);` 后立刻 drop shell-state guard（不是 `state_file`）。
4. 现有 spawn 逻辑把 `args.command` 换成 `wrapped`。
5. 结束后 `if let Ok(dump) = std::fs::read_to_string(&state_path) { self.state.lock()....apply_dump(&dump); }`，随后 drop `state_file`。成功、spawn 失败、timeout、Cancel 都必须走同一 RAII 清理。

`ToolBridge::new` 创建 `state: Arc::new(Mutex::new(ShellState::new(PathBuf::new())))`，`register(BashTool { registry, state })`。

`tempfile` 已在 workspace 中，直接作为 `nanobuild-tools` 的普通 dependency 使用（不能只放 dev-dependencies）。

- [ ] **Step 4: 跑测试，确认通过**

```bash
cargo test -p nanobuild-tools --offline --test bash
cargo test -p nanobuild-shell --offline
```

Expected: PASS。现有 bash timeout/cancel 测试不得回归。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild-tools crates/nanobuild-shell/src/session/tool_calls.rs
git commit -m "$(cat <<'EOF'
feat(tools): persist bash cwd and exported env across calls

EOF
)"
```

---

### Task 2: 后台 bash + `await_bash`

**Files:**
- Create: `crates/nanobuild-tools/src/tasks.rs`
- Create: `crates/nanobuild-tools/src/implementations/await_bash.rs`
- Modify: `crates/nanobuild-tools/src/implementations/mod.rs`
- Modify: `crates/nanobuild-tools/src/implementations/bash.rs`
- Modify: `crates/nanobuild-tools/src/bridge.rs`（`TaskRegistry`；`kill_all_background`）
- Modify: `crates/nanobuild-tools/src/permission.rs`（`AUTO_ALLOW_TOOLS` 加 `await_bash`）
- Modify: `crates/nanobuild-agent/src/config.rs`（builtin tools 加 `await_bash`）
- Modify: `crates/nanobuild-agent/src/prompt.rs`（prompt 补一句）
- Modify: `crates/nanobuild-shell/src/session/actor.rs`（Shutdown 调 `bridge.kill_all_background()`）
- Test: `crates/nanobuild-tools/tests/bash.rs`
- Test: `crates/nanobuild-shell/tests/cancel.rs`（idle Shutdown 后台清理）
- Test: `crates/nanobuild-agent/tests/prompt.rs`（若断言工具列表）

**Interfaces:**
- Consumes: Task 1 的 `ShellState`；现有 `kill_pgid` / `read_capped`
- Produces:
  ```rust
  pub enum TaskStatus {
      Running,
      Exited(i32),
      Signaled(i32),
      Killed,
  }
  pub struct TaskSnapshot {
      pub id: String,
      pub command: String,
      pub status: TaskStatus,
      pub output: String,
  }
  pub struct TaskRegistry { /* Arc<Mutex<HashMap<String, BackgroundTask>>> */ }
  impl TaskRegistry {
      pub fn insert(&self, task: BackgroundTask) -> String;
      pub fn snapshot(&self, id: &str) -> Option<TaskSnapshot>;
      pub async fn wait(&self, id: &str, timeout_ms: u64) -> Option<TaskSnapshot>;
      pub async fn kill_all(&self);
  }
  pub struct BashArgs {
      pub command: String,
      pub timeout: Option<u64>,
      pub description: Option<String>,
      #[serde(default)] pub background: Option<bool>,
      #[serde(default, deserialize_with = "...option_u64")]
      pub block_until_ms: Option<u64>,
  }
  impl ToolBridge {
      pub async fn kill_all_background(&self);
  }
  ```
  `await_bash` id = `"await_bash"`。参数 `{ "task_id": string, "timeout": integer }`。

- [ ] **Step 1: 写失败测试**

```rust
#[tokio::test]
async fn background_returns_task_id_without_waiting() {
    let dir = tempfile::tempdir().unwrap();
    let bridge = ToolBridge::mvp(); // BashTool 用 ctx.cwd 初始化空 ShellState
    let start = Instant::now();
    let out = bridge
        .call(
            ToolContext {
                cwd: dir.path().to_path_buf(),
                cancel: CancellationToken::new(),
                output: None,
            },
            "bash",
            serde_json::json!({"command": "sleep 30", "background": true}),
            "c-bg",
        )
        .await;
    assert!(start.elapsed() < Duration::from_secs(2));
    assert!(out.ok, "{}", out.prompt_text);
    assert!(out.prompt_text.contains("task_id:"), "{}", out.prompt_text);
    bridge.kill_all_background().await;
}

#[tokio::test]
async fn block_until_then_background() {
    let dir = tempfile::tempdir().unwrap();
    let bridge = live_bridge(dir.path());
    let out = bridge
        .call(
            ctx(dir.path()),
            "bash",
            serde_json::json!({
                "command": "sleep 30",
                "block_until_ms": 200
            }),
            "c-block",
        )
        .await;
    assert!(out.ok, "{}", out.prompt_text);
    assert!(out.prompt_text.contains("task_id:"));
    bridge.kill_all_background().await;
}

#[tokio::test]
async fn timeout_shorter_than_block_until_kills() {
    let out = run_on(
        "sleep 30",
        serde_json::json!({"timeout": 200, "block_until_ms": 5000}),
    )
    .await;
    assert!(!out.ok);
    assert!(out.prompt_text.to_lowercase().contains("timeout"));
    assert!(!out.prompt_text.contains("task_id:"));
}

#[tokio::test]
async fn await_bash_snapshot_and_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let bridge = live_bridge(dir.path());
    let started = bridge
        .call(ctx(dir.path()), "bash", serde_json::json!({"command":"sleep 30","background":true}), "c")
        .await;
    let id = started
        .prompt_text
        .lines()
        .find_map(|l| l.strip_prefix("task_id: "))
        .unwrap()
        .trim()
        .to_string();
    let snap = bridge
        .call(ctx(dir.path()), "await_bash", serde_json::json!({"task_id": id, "timeout": 0}), "w")
        .await;
    assert!(snap.ok);
    assert!(snap.prompt_text.contains("running"));
    let missing = bridge
        .call(ctx(dir.path()), "await_bash", serde_json::json!({"task_id":"b-nope"}), "w2")
        .await;
    assert!(!missing.ok);
    assert!(missing.prompt_text.contains("unknown task"));
    bridge.kill_all_background().await;
}

#[tokio::test]
async fn explicit_timeout_still_kills_immediate_background_task() {
    let dir = tempfile::tempdir().unwrap();
    let bridge = live_bridge(dir.path());
    let started = bridge.call(
        ctx(dir.path()),
        "bash",
        serde_json::json!({"command":"sleep 30","background":true,"timeout":200}),
        "c-timeout",
    ).await;
    let id = task_id(&started.prompt_text);
    let done = bridge.call(
        ctx(dir.path()),
        "await_bash",
        serde_json::json!({"task_id":id,"timeout":2_000}),
        "w-timeout",
    ).await;
    assert!(done.prompt_text.contains("killed") || done.prompt_text.contains("signal"));
}

#[tokio::test]
async fn block_until_background_keeps_original_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let bridge = live_bridge(dir.path());
    let started = bridge.call(
        ctx(dir.path()),
        "bash",
        serde_json::json!({"command":"sleep 30","timeout":500,"block_until_ms":100}),
        "c-block-deadline",
    ).await;
    let id = task_id(&started.prompt_text);
    let done = bridge.call(
        ctx(dir.path()),
        "await_bash",
        serde_json::json!({"task_id":id,"timeout":2_000}),
        "w-block-deadline",
    ).await;
    assert!(done.prompt_text.contains("killed") || done.prompt_text.contains("signal"));
}

#[tokio::test]
async fn idle_shutdown_kills_and_reaps_background_tasks() {
    // 用 shell 把 $$ 写入测试目录的 pid 文件，再 sleep 30 并立即后台。
    // 不启动前台 turn；等待 pid 文件出现后向 SessionActor 发 Shutdown，并 await actor join。
    // 最后用 kill(pid, 0) 断言 ESRCH；这同时覆盖 idle 分支和 wait/reap 完成后才返回。
}
```

`explicit_timeout_still_kills_immediate_background_task` 与 `block_until_background_keeps_original_deadline` 放 `crates/nanobuild-tools/tests/bash.rs`；`idle_shutdown_kills_and_reaps_background_tasks` 放 `crates/nanobuild-shell/tests/cancel.rs`。辅助函数 `live_bridge` / `ctx` 写在对应测试文件里。`ToolBridge::mvp()` 必须 register `AwaitBashTool`。

- [ ] **Step 2: 跑测试，确认失败**

```bash
cargo test -p nanobuild-tools --offline --test bash background_returns_task_id_without_waiting
```

Expected: FAIL（`background` 被忽略，`sleep 30` 走到默认 120s 或测试超时前被现有 timeout 杀掉且无 `task_id`）。

- [ ] **Step 3: 最小实现**

`tasks.rs`：每个后台任务保存 `pgid`、`command`、`Arc<Mutex<String>>` 累计输出、显式 `TaskStatus`、`Arc<Notify>` 和负责 `wait` 的 join handle。spawn 后把 stdout/stderr 继续 `read_capped` 追加进累计缓冲。完成路径先写终态再 `notify_waiters`；`wait` 必须先创建 `notified()` future，再检查终态，避免完成发生在检查与订阅之间。

后台 bash 用启动时复制的 `ShellState` 只生成 `cd` + exports + 用户命令，不调用会写状态文件的前台 wrapper；它既不需要 dump，也不回写会话 cwd/exports。

`kill_all().await`：快照仍 running 的 pgid 并发 `SIGTERM`，等 200ms，再向仍 running 的进程组 `SIGKILL`，最后对 join handle 做有界 wait/reap。重复调用必须幂等。

`bash.rs` 决策：

```text
immediate_bg = args.background == Some(true) || args.block_until_ms == Some(0)
block_ms = args.block_until_ms.filter(|ms| *ms > 0)
timeout_ms = match (immediate_bg, args.timeout.unwrap_or(0)) {
    (true, 0) => None,
    (_, 0) => Some(120_000),
    (_, n) => Some(n.min(300_000)),
}
deadline_at = timeout_ms.map(|ms| spawned_at + Duration::from_millis(ms))

if immediate_bg {
    spawn; register with optional deadline watchdog; return ok + task_id + 已有输出
}
if let Some(block_ms) = block_ms {
    select child exit, sleep(block_ms), and sleep_until(deadline_at)
    if child exits { return foreground result }
    if deadline fires { kill + reap; return timeout without task_id }
    if block budget fires { register as bg, keeping deadline_at; return ok + task_id }
}
else {
    wait until child exit or deadline_at; on deadline kill + reap
}
```

`AwaitBashTool::run`：`timeout.unwrap_or(0)`，`0` → `snapshot`；`>0` → `wait`。

`SessionActor` 提取统一的 `shutdown_session().await`：先清 queued oneshot，再取消/等待前台 turn，然后无条件 `turn_ctx.bridge.kill_all_background().await`。mailbox `None`、显式 `Shutdown`、`/clear`、`/exit` 都调用它；后台清理不能藏在 `shutdown_running` 的 `self.running.is_none()` 提前返回之后。若 `/clear` 还要继续当前 session，则复用“取消前台 + 清队列 + kill background”的 helper，但不关闭 actor。

Prompt 追加一句：`Use background=true or block_until_ms on bash for long jobs; wait with await_bash.`

- [ ] **Step 4: 跑测试**

```bash
cargo test -p nanobuild-tools --offline --test bash
cargo test -p nanobuild-agent --offline
cargo test -p nanobuild-shell --offline
```

Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild-tools crates/nanobuild-agent crates/nanobuild-shell/src/session/actor.rs
git commit -m "$(cat <<'EOF'
feat(tools): background bash and await_bash

EOF
)"
```

---

### Task 3: 权限 sticky allow + AcceptEdits

**Files:**
- Modify: `crates/nanobuild-agent/src/config.rs`
- Modify: `crates/nanobuild-tools/src/permission.rs`
- Modify: `crates/nanobuild-tools/src/lib.rs`（re-export `PermissionGrant` / `is_edit_tool`）
- Modify: `crates/nanobuild-shell/src/session/tool_calls.rs`
- Modify: `crates/nanobuild/src/{cli,lib,permission_ui,permission_headless,session_ui,input}.rs`
- Modify: `crates/nanobuild-shell/tests/turn_loop.rs`（`ScriptedPermission` 补新方法）
- Modify: `crates/nanobuild/tests/{session_ui,cli_config,headless}.rs`
- Test: `crates/nanobuild-shell/tests/turn_loop.rs` 新用例

**Interfaces:**
- Consumes: 现有 `PermissionHandle::{request,set_bypass,bypass}`
- Produces:
  ```rust
  pub enum PermissionMode { Default, AcceptEdits, BypassPermissions }
  pub enum PermissionGrant {
      Path { tool: String, path: String },
      Command { command: String },
  }
  pub fn is_edit_tool(name: &str) -> bool {
      matches!(name, "write_file" | "search_replace")
  }
  pub fn grant_for(cwd: &Path, name: &str, args: &serde_json::Value) -> Option<PermissionGrant>;
  pub trait PermissionHandle {
      async fn request(
          &self,
          name: &str,
          summary: &str,
          grant: Option<PermissionGrant>,
      ) -> PermissionDecision;
      fn set_bypass(&self, on: bool);
      fn bypass(&self) -> bool;
      fn set_accept_edits(&self, on: bool);
      fn accept_edits(&self) -> bool;
      fn grant(&self, grant: PermissionGrant);
      fn is_granted(&self, grant: &PermissionGrant) -> bool;
  }
  ```
  CLI：`#[arg(long = "accept-edits")] pub accept_edits: bool`
  Slash：`SlashCommand::AcceptEdits`
  `AgentHost::finish_session`：`PermissionMode::AcceptEdits` → `set_accept_edits(true)`

- [ ] **Step 1: 写失败测试**

`crates/nanobuild-shell/tests/turn_loop.rs`：

```rust
struct RecordingPermission {
    inner: AtomicPermission,
    seen: Mutex<Vec<String>>,
}

#[async_trait]
impl PermissionHandle for RecordingPermission {
    async fn request(
        &self,
        name: &str,
        summary: &str,
        grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        self.seen.lock().unwrap().push(name.to_string());
        self.inner.request(name, summary, grant).await
    }
    fn set_bypass(&self, on: bool) { self.inner.set_bypass(on); }
    fn bypass(&self) -> bool { self.inner.bypass() }
    fn set_accept_edits(&self, on: bool) { self.inner.set_accept_edits(on); }
    fn accept_edits(&self) -> bool { self.inner.accept_edits() }
    fn grant(&self, g: PermissionGrant) { self.inner.grant(g); }
    fn is_granted(&self, g: &PermissionGrant) -> bool { self.inner.is_granted(g) }
}

#[tokio::test]
async fn accept_edits_skips_write_but_asks_bash() {
    // scripted: assistant calls write_file then bash then text
    // permission.accept_edits = true, request 默认 Deny
    // 断言 seen == ["bash"]，write 执行成功
}

#[tokio::test]
async fn granted_path_is_not_asked_again() {
    let perm = Arc::new(RecordingPermission { inner: AtomicPermission::deny_by_default(), .. });
    perm.grant(PermissionGrant::Path {
        tool: "write_file".into(),
        path: /* resolved dest */,
    });
    // scripted two write_file to same path
    // seen is empty
}
```

`crates/nanobuild/tests/cli_config.rs`：

```rust
#[test]
fn cli_parses_accept_edits() {
    let cli = Cli::try_parse_from(["nanobuild", "--accept-edits"]).unwrap();
    assert!(cli.accept_edits);
}
```

`crates/nanobuild/tests/session_ui.rs` 给 `parse_input("/accept-edits")` 断言 `SlashCommand::AcceptEdits`。

把 `ScriptedPermission` / `HeadlessPermission` / `InteractivePermission` / `AtomicPermission` 全部补上新方法，否则编译不过。TDD 这一步：先改 trait（让编译红在测试断言，而不是缺方法）。若希望测试先红：先写测试里对 `accept_edits()` 的行为断言，再实现自动过行逻辑。

- [ ] **Step 2: 跑测试，确认失败**

```bash
cargo test -p nanobuild-shell --offline --test turn_loop accept_edits_skips_write_but_asks_bash
```

Expected: FAIL（write_file 仍走 `request`，被 Deny）。

- [ ] **Step 3: 最小实现**

`AtomicPermission` 加 `accept_edits: AtomicBool`、`grants: Mutex<HashSet<GrantKey>>`。`GrantKey` 用 `enum` + `Hash`。

`tool_calls.rs` 在 `request` 之前：

```rust
let grant = grant_for(&ctx.cwd, &call.name, &args);
let auto = is_auto_allow(&call.name)
    || ctx.permission.bypass()
    || (ctx.permission.accept_edits() && is_edit_tool(&call.name))
    || grant.as_ref().is_some_and(|g| ctx.permission.is_granted(g));
```

`grant_for`：

- `write_file` → `args["path"]`
- `search_replace` → `args["file_path"]`
- `bash` → `args["command"]` 字符串
- 路径用 `resolve_path(cwd, raw)` 再 `canonicalize`，失败则用 unresolved

`session_ui.rs` 权限回答：

```rust
"y" | "Y" => Allow,
"a" | "A" => {
    if let Some(g) = /* 需要把 grant 放进 PermissionAsk */ {
        permission.grant(g);
    }
    Allow
}
"n" | "N" | "" => Deny,
```

因此 `PermissionAsk` 增加 `pub grant: Option<PermissionGrant>`，并把 grant 通过唯一选定的三参数接口传给交互实现：

```rust
async fn request(&self, name: &str, summary: &str, grant: Option<PermissionGrant>) -> PermissionDecision;
```

所有 impl 与测试一起改；不增加 `last_offer` 这类旁路状态。`InteractivePermission` 把同一个 `grant` 放进 `PermissionAsk`。

提示文案：`allow? y=once  a=this session  n=deny`。

`run()`：`if cli.accept_edits { definition.permission_mode = PermissionMode::AcceptEdits; permission.set_accept_edits(true); }`

- [ ] **Step 4: 跑测试**

```bash
cargo test --workspace --offline
```

Expected: PASS。`deny_does_not_execute_but_loop_continues` 仍过。`default_cancels_write_and_bash_without_yes` 仍过。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild-agent crates/nanobuild-tools crates/nanobuild-shell crates/nanobuild
git commit -m "$(cat <<'EOF'
feat: AcceptEdits and per-session permission grants

EOF
)"
```

---

### Task 4: SystemReminder 一等 item

**Files:**
- Modify: `crates/nanobuild-types/src/conversation.rs`
- Modify: `crates/nanobuild-types/src/conversation/{chat_completions,responses,messages}.rs`
- Modify: `crates/nanobuild-types/tests/{chat_completions,responses,messages}.rs`
- Create fixtures or在现有测试里追加一条 reminder
- Modify: `crates/nanobuild-chat/src/{handle,commands,actor}.rs`
- Modify: `crates/nanobuild-shell/src/session/turn.rs`（nudge 改 `push_system_reminder`）
- Modify: `crates/nanobuild-shell/src/session/stationarity.rs`（`stationarity_nudge` 返回**裸正文**，不含标签；包装放 encoder）
- Test: `crates/nanobuild-shell/tests/turn_loop.rs` 的 `eighth_identical_tool_call_injects_nudge_before_next_sample`：断言 `items()` 里存在 `SystemReminder`，且没有相同正文的 `User`

**Interfaces:**
- Consumes: 现有 `ConversationItem` tagged serde（`rename_all = "snake_case"` → JSONL `"type":"system_reminder"`）
- Produces:
  ```rust
  pub struct SystemReminderItem { pub content: String }
  ConversationItem::SystemReminder(SystemReminderItem)
  ConversationItem::system_reminder(content) -> Self
  pub fn wrap_system_reminder(content: &str) -> String; // types 或 chat
  impl ChatStateHandle {
      pub async fn push_system_reminder(&self, text: String) -> ChatResult<()>;
  }
  ```

出网包装函数放 `nanobuild-types/src/conversation.rs`：

```rust
pub fn wrap_system_reminder(content: &str) -> String {
    if content.contains("<system-reminder>") {
        content.to_string()
    } else {
        format!("<system-reminder>\n{content}\n</system-reminder>")
    }
}
```

三个 encoder 对 `SystemReminder(s)` 编成与 `User` 相同形状，但 `content = wrap_system_reminder(&s.content)`。

- [ ] **Step 1: 写失败测试**

`crates/nanobuild-types/tests/chat_completions.rs`：

```rust
#[test]
fn system_reminder_encodes_as_wrapped_user() {
    let req = ConversationRequest {
        model: "grok-4".into(),
        tools: vec![],
        items: vec![
            ConversationItem::system("sys"),
            ConversationItem::system_reminder("stop looping"),
        ],
    };
    let got = encode_chat_completions(&req);
    assert_eq!(got["messages"][1]["role"], "user");
    let content = got["messages"][1]["content"].as_str().unwrap();
    assert!(content.contains("<system-reminder>"));
    assert!(content.contains("stop looping"));
}
```

对 responses / messages 各写一条同样断言（responses 看 `input` 里 role=user 的 `input_text`）。

`turn_loop.rs` 现有 eighth nudge 测试末尾加：

```rust
let items = chat.items().await.unwrap();
assert!(items.iter().any(|i| matches!(i, ConversationItem::SystemReminder(_))));
assert!(!items.iter().any(|i| matches!(i, ConversationItem::User(u) if u.content.contains("system-reminder"))));
```

该测试当前用独立 `ChatStateHandle`——按现有测试拿 handle 的方式取 `items`。若测试拿不到 chat，改为 `AgentHost` 测完后从 session 文件读 JSONL，断言 `"type":"system_reminder"`。

- [ ] **Step 2: 跑测试，确认失败**

```bash
cargo test -p nanobuild-types --offline --test chat_completions system_reminder_encodes_as_wrapped_user
```

Expected: FAIL（没有 `system_reminder` 变体）。

- [ ] **Step 3: 最小实现**

加 enum 臂；三套 encoder 补 match 臂（漏了编不过）。`jsonl_tagged_roundtrip` 单元测试加上 reminder。`stationarity_nudge` 改成不含标签的正文。`turn.rs`：

```rust
ctx.chat.push_system_reminder(stationarity_nudge(...)).await
```

- [ ] **Step 4: 跑测试**

```bash
cargo test -p nanobuild-types --offline
cargo test -p nanobuild-chat --offline
cargo test -p nanobuild-shell --offline
```

Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild-types crates/nanobuild-chat crates/nanobuild-shell
git commit -m "$(cat <<'EOF'
feat: persist stationarity nudges as SystemReminder

EOF
)"
```

---

### Task 5: `/compact` + 上下文超限 compact 一次再采样

**Files:**
- Create: `crates/nanobuild-chat/src/compact.rs`
- Modify: `crates/nanobuild-chat/src/{lib,handle,commands,actor}.rs`（`Replace` 命令）
- Create: `crates/nanobuild-shell/src/session/compact.rs`
- Modify: `crates/nanobuild-shell/src/session/{mod,actor,commands,turn}.rs`
- Modify: `crates/nanobuild/src/{input,session_ui}.rs`
- Modify: `crates/nanobuild-sampler/src/scripted.rs`（仅增加测试可控的 gated response）
- Test: `crates/nanobuild-chat/tests/persist.rs` 或 `crates/nanobuild-chat/src/compact.rs` 的 `#[cfg(test)]`
- Test: `crates/nanobuild-shell/tests/turn_loop.rs`

**Interfaces:**
- Consumes: Task 4 的 `SystemReminder`、`ChatStateHandle::items`、`SamplerHandle::submit`
- Produces:
  ```rust
  pub struct CompactSplit {
      pub system: ConversationItem,
      pub prefix: Vec<ConversationItem>,
      pub tail: Vec<ConversationItem>,
  }
  pub fn split_for_compact(items: &[ConversationItem], keep_user_turns: usize) -> Option<CompactSplit>;
  impl ChatStateHandle {
      pub async fn replace_items(&self, items: Vec<ConversationItem>) -> ChatResult<()>;
  }
  pub const COMPACT_KEEP_USER_TURNS: usize = 2;
  pub const COMPACT_ITEM_CHARS: usize = 2000;
  pub const COMPACT_PREFIX_CHARS: usize = 80_000;
  pub const COMPACT_STUB: &str = "Earlier turns were dropped after a context overflow.";
  pub async fn compact_chat(chat: &ChatStateHandle, sampler: &SamplerHandle, model: &str, cancel: &CancellationToken) -> Result<bool, ChatError>;
  // false = nothing to compact
  SessionCommand::Compact { respond_to: oneshot::Sender<Result<bool, String>> }
  SlashCommand::Compact
  // scripted.rs；测试确定性地控制某次采样何时开始/结束
  ScriptedResponse::Gated {
      started: Arc<Notify>,
      release: Arc<Notify>,
      events: Vec<SamplingEvent>,
  }
  ```

`compact_chat` 用**单独** `sampler.subscribe()` 会破坏「只订阅一次」约定。必须走 turn 已有的 `SharedSamplerEvents`，或给 compact 用 `submit` 后在 `TurnCtx.sampler_events` 上 drain 同一个 receiver（与 turn 互斥：`/compact` 仅 idle；超限发生在 turn 的 `drain_sample` 里，receiver 正被占用——直接在 `drain_sample` 返回 `SampleOut::ContextOverflow`，由 `process_conversation_turn` 调 compact 再 `continue`，compact 的采样也走同一个 `drain_sample`）。

**选定：** compact 采样复用 `drain_sample` / `SharedSamplerEvents`，不新开 subscribe。

- [ ] **Step 1: 写失败测试**

`crates/nanobuild-chat/src/compact.rs`：

```rust
#[test]
fn keeps_system_and_last_two_user_turns() {
    let items = vec![
        ConversationItem::system("sys"),
        ConversationItem::user("u1"),
        ConversationItem::assistant("a1", vec![]),
        ConversationItem::user("u2"),
        ConversationItem::assistant("a2", vec![]),
        ConversationItem::user("u3"),
        ConversationItem::assistant("a3", vec![]),
        ConversationItem::user("u4"),
        ConversationItem::assistant("a4", vec![]),
        ConversationItem::user("u5"),
        ConversationItem::assistant("a5", vec![]),
    ];
    let split = split_for_compact(&items, 2).unwrap();
    assert!(matches!(split.system, ConversationItem::System(_)));
    assert!(split.prefix.iter().any(|i| matches!(i, ConversationItem::User(u) if u.content == "u1")));
    assert!(!split.tail.iter().any(|i| matches!(i, ConversationItem::User(u) if u.content == "u1")));
    let users: Vec<_> = split.tail.iter().filter_map(|i| match i {
        ConversationItem::User(u) => Some(u.content.as_str()),
        _ => None,
    }).collect();
    assert_eq!(users, ["u4", "u5"]);
}

#[test]
fn does_not_split_tool_pair() {
    let items = vec![
        ConversationItem::system("sys"),
        ConversationItem::user("u1"),
        ConversationItem::assistant("", vec![ToolCall { id: "c".into(), name: "bash".into(), arguments: "{}".into() }]),
        ConversationItem::tool_result("c", "out"),
        ConversationItem::user("u2"),
        ConversationItem::assistant("done", vec![]),
    ];
    let split = split_for_compact(&items, 1).unwrap();
    assert!(matches!(split.tail[0], ConversationItem::User(_)));
    assert!(split.prefix.iter().any(|i| matches!(i, ConversationItem::ToolResult(_))));
}

#[test]
fn too_short_is_none() {
    let items = vec![
        ConversationItem::system("sys"),
        ConversationItem::user("u1"),
        ConversationItem::assistant("a1", vec![]),
    ];
    assert!(split_for_compact(&items, 2).is_none());
}
```

`turn_loop.rs`：

```rust
#[tokio::test]
async fn context_overflow_compacts_once_then_resamples() {
    let (sampler, _) = scripted_handle(vec![
        ScriptedResponse::Events(vec![SamplingEvent::Error {
            request_id: String::new(),
            error: SamplingError::ContextOverflow { message: "too long".into() },
        }]),
        completed_text("sum"),
        completed_text("after compact"),
    ]);
    // seed chat with 5 user turns so split_for_compact is Some
    // Prompt "go"
    // outcome Completed { final_text: "after compact" }
    // items: System, SystemReminder, last two user turns, 新的 user "go", assistant
}

#[tokio::test]
async fn manual_compact_serializes_prompt_behind_history_rewrite() {
    // seed 5 个 user turn。
    // compact summary 使用 ScriptedResponse::Gated；等 started 后发送一个新 Prompt。
    // release 前断言新 Prompt 的采样尚未 submit，且 respond_to 尚未完成。
    // release 后 compact 返回成功，再允许 Prompt 的 completed_text("after compact")。
    // 最终历史同时包含 compact reminder、新 Prompt 和它的 assistant 回复。
}
```

scripted sampler 必须按 submit 顺序吐事件；现有 `scripted_handle` 已是队列。compact 自己会 `submit` 一次——所以脚本顺序是：

1. 用户 turn 第一次采样 → ContextOverflow
2. compact 采样 → Completed { content: "sum" }（无 tool）
3. 用户 turn 第二次采样 → Completed { "after compact" }

`scripted_handle` 要准备 3 个响应。若 compact 因历史太短跳过，测试必须先 `push` 足够 item。

- [ ] **Step 2: 跑测试，确认失败**

```bash
cargo test -p nanobuild-chat --offline keeps_system_and_last_two_user_turns
```

Expected: FAIL（没有 `split_for_compact`）。

- [ ] **Step 3: 最小实现**

`split_for_compact`：从 `items[1..]` 自右向左数 `User`，第 `keep_user_turns` 个 User 的下标是 `cut`。`prefix = items[1..cut]`，`tail = items[cut..]`。`prefix.is_empty()` → None。

`replace_items`：actor `ChatCommand::Replace { items, reply }` 调 `persistence.rewrite`，成功后替换内存 `items`。

`session/compact.rs` 的 `compact_chat` 构造 `ConversationRequest { tools: vec![], items: [system(summarizer), user(truncated prefix)] }`，`submit` + 传入的 `drain` 闭包或直接在 `turn.rs` 里写：

```rust
match drain_sample(...) {
    SampleOut::ContextOverflow { message } if !compacted => {
        compacted = true;
        let _ = compact_chat(...).await; // summary 失败时内部落固定 stub
        continue;
    }
    SampleOut::ContextOverflow { message } => {
        return TurnOutcome::Error { message };
    }
    other => { /* 保持现有处理 */ }
}
```

把 `SamplingError::ContextOverflow` 从现在的 `TurnOutcome::Error` 里拆出来：`handle_sample_event` 对它返回 `SampleOut::ContextOverflow`。

`ScriptedResponse::Gated` 在 sampler actor 收到该响应时先 `started.notify_one()`（保留 permit，避免测试晚一步订阅丢通知），然后 `tokio::select!` 等待 `release.notified()` 或既有 `cancel.cancelled()`：release 后按顺序发送 `events`，Cancel 则发送 `SamplingError::Cancelled`。它只用于测试，不改变产品 sampler 合同。

`/compact`：UI 在本地已知 busy 时仍可直接提示不可 compact，但正确性由 actor 保证。actor 仅在 `running.is_none()` 且 `queued.is_empty()` 时接受；随后在 `SessionCommand::Compact` 分支内直接 `await compact_chat` 并回复，禁止 `tokio::spawn`。actor 在 await 期间不读 mailbox，所以后来到达的 Prompt 只能在 `replace_items` 成功/失败落定后启动，不会并发读取 `SharedSamplerEvents` 或被旧历史覆盖。有 running/queued 时 reply `Err("a turn or queued prompt is already pending")`。

- [ ] **Step 4: 跑测试**

```bash
cargo test -p nanobuild-chat --offline
cargo test -p nanobuild-shell --offline
cargo test -p nanobuild --offline
```

Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild-chat crates/nanobuild-shell crates/nanobuild
git commit -m "$(cat <<'EOF'
feat: compact history and retry once on context overflow

EOF
)"
```

---

### Task 6: Prompt 队列

**Files:**
- Modify: `crates/nanobuild-shell/src/session/{actor,commands,events}.rs`
- Modify: `crates/nanobuild/src/{input,session_ui,headless}.rs`
- Test: `crates/nanobuild-shell/tests/{turn_loop,cancel,subscribe}.rs`
- Test: `crates/nanobuild/tests/session_ui.rs`（`InputPolicy` / 排队文案）

**Interfaces:**
- Consumes: 现有 `SessionCommand::Prompt` / `RunningTurn`
- Produces:
  ```rust
  SessionEvent::PromptQueued { prompt_id: String, preview: String }
  SessionEvent::PromptQueueState {
      running_prompt_id: Option<String>,
      queued_count: usize,
  }
  SessionEvent::TurnEnded {
      prompt_id: String,
      outcome: TurnOutcome,
  }
  // actor.queued: VecDeque<QueuedPrompt>
  impl InputPolicy { pub fn can_submit(&self) -> bool { true } }
  ```
  `preview` = 第一个非空行，最多 80 字符。
  Cancel / Shutdown / `/clear` / `/exit`：把队列里每个 `respond_to` 发 `TurnOutcome::Cancelled`，然后 `queued.clear()`。

- [ ] **Step 1: 写失败测试**

```rust
#[tokio::test]
async fn second_prompt_queues_and_runs_after_first() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (sampler, _) = scripted_handle(vec![
        ScriptedResponse::Gated {
            started: started.clone(),
            release: release.clone(),
            events: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse {
                    content: "one".into(),
                    tool_calls: vec![],
                },
            }],
        },
        completed_text("two"),
    ]);
    // 先发 Prompt A；等待 started，采样被 gate 挂起
    // 再发 Prompt B；B 的 oneshot 尚未完成
    // release.notify_one()
    // A → Completed "one"；然后 B → Completed "two"
    // 事件里有 PromptQueued { prompt_id: B }
}

#[tokio::test]
async fn cancel_drops_queued_prompt() {
    // A 挂起时入队 B；Cancel A
    // B 的 oneshot == Cancelled
    // PromptQueueState 先出现 queued_count=0，最终 running_prompt_id=None
}
```

复用 Task 5 的 `ScriptedResponse::Gated`，不要在 Task 6 再造另一套阻塞 helper。

`input.rs` 测试（若有）或 `session_ui.rs`：

```rust
assert!(InputPolicy { turn_running: true }.can_submit());

#[test]
fn authoritative_queue_state_recovers_after_ctrl_c() {
    // UI 先收到 running=A, queued=2，再收到 Ctrl-C 后 actor 的 running=A, queued=0，
    // 最后收到 running=None, queued=0；断言最终 can_submit=true / busy=false。
    // 不要求被丢弃的 B/C 各自产生 TurnEnded。
}
```

- [ ] **Step 2: 跑测试，确认失败**

```bash
cargo test -p nanobuild-shell --offline --test turn_loop second_prompt_queues_and_runs_after_first
```

Expected: FAIL（现在 actor 对第二条回 `Error { "a turn is already running" }`）。

- [ ] **Step 3: 最小实现**

`actor.rs` `Prompt` 分支：

```rust
if self.running.is_some() {
    let preview = first_line_truncated(&text, 80);
    let _ = self.turn_ctx.events.send(SessionEvent::PromptQueued {
        prompt_id: prompt_id.clone(),
        preview,
    });
    self.queued.push_back(QueuedPrompt { prompt_id, text, respond_to });
    continue;
}
```

`finished_rx` 处理完当前 turn 后 `start_next_queued()`。

`Cancel`：`self.fail_queue(TurnOutcome::Cancelled)`。

actor 增加 `publish_queue_state()`，快照从 `self.running.as_ref().map(|r| r.prompt_id.clone())` 和 `self.queued.len()` 直接生成。必须在以下状态变化后发送：首个 Prompt start、enqueue、dequeue/start、Cancel 清队列、`/clear`、`/exit`、Shutdown。A finish 时先发带 `prompt_id=A` 的 `TurnEnded` 并完成 reply；若队列非空，立即 pop/start B 后只发布 `running=B` 的最终快照，禁止在两轮之间短暂发布 idle；若队列为空才发布 `running=None, queued=0`。Cancel 时先清 queued 并发 `running=A, queued=0`，当前 turn 真正结束后再发 `running=None, queued=0`。`TurnEnded` 只表示某条已启动 Prompt 的结果，不承担队列计数职责。

`session_ui`：删掉 “wait for the turn…” 分支；收到 `PromptQueued` 只打印 `queued: {preview}`。UI 保存最近一次 `PromptQueueState`，`busy = running_prompt_id.is_some() || queued_count > 0`；不得在 `PromptQueued` 或 `TurnEnded` 上增减本地计数。发 Prompt 后可以暂时乐观置 busy，下一次 actor 快照负责校正。

UI 不再用单个、会被后续输入覆盖的 `prompt_rx` 驱动状态。每次 `send_prompt` 返回的 oneshot 都交给一个轻量 `tokio::spawn(async move { let _ = rx.await; })` 消费，避免 sender 侧无接收者；可见结果统一来自带 `prompt_id` 的 `TurnEnded`，排队项被 Cancel 时则由 `PromptQueueState` 收敛 UI。oneshot 只保持 API 回复合同，不能反向用于推断 running/queued。

- [ ] **Step 4: 跑测试**

```bash
cargo test -p nanobuild-shell --offline
cargo test -p nanobuild --offline
```

Expected: PASS。`/clear` 在 turn+队列时仍先 Cancel（队列被清空），再开新会话。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild-shell crates/nanobuild
git commit -m "$(cat <<'EOF'
feat: queue prompts submitted during a running turn

EOF
)"
```

---

### Task 7: bash 流式输出

**Files:**
- Modify: `crates/nanobuild-tools/src/tool.rs`（Task 1 已加 `ToolOutputDelta` / `output`）
- Modify: `crates/nanobuild-tools/src/implementations/bash.rs`（`read_capped` 边读边 send）
- Modify: `crates/nanobuild-shell/src/session/{events,tool_calls}.rs`
- Modify: `crates/nanobuild/src/{session_ui,headless}.rs`
- Test: `crates/nanobuild-tools/tests/bash.rs`
- Test: `crates/nanobuild/tests/headless.rs` 或 `session_ui.rs`

**Interfaces:**
- Consumes: Task 1 的 `ToolContext.output`；Task 2 后台 reader
- Produces:
  ```rust
  SessionEvent::ToolOutputDelta { name: String, text: String }
  ```
  `read_capped` 增加 `output: Option<&UnboundedSender<ToolOutputDelta>>`。每积累到 `\n` 或 512 字节就 `send`。后台任务的 reader 同样拿着 spawn 时的 sender；`execute_tool_calls` 在后台 `bash` 已经返回后仍要让转发 task 活着——用 `tokio::spawn` 把 `rx` 转到 `ctx.events`，直到 `tx` 被后台 reader drop。

- [ ] **Step 1: 写失败测试**

```rust
#[tokio::test]
async fn bash_emits_output_deltas() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let tool = fg_tool();
    let ctx = ToolContext {
        cwd: std::env::temp_dir(),
        cancel: CancellationToken::new(),
        output: Some(tx),
    };
    let out = tool
        .run(&ctx, BashArgs { command: "printf 'hello\\nworld\\n'".into(), timeout: Some(5_000), description: None, background: None, block_until_ms: None })
        .await;
    assert!(out.ok);
    let mut acc = String::new();
    while let Ok(delta) = rx.try_recv() {
        acc.push_str(&delta.text);
    }
    assert!(acc.contains("hello"), "{acc}");
}
```

`crates/nanobuild/tests/headless.rs`：scripted 一次 `bash` 不够（工具是真跑的）。用真实 `AgentHost` + scripted 模型只返回一次 bash `printf` 再结束，捕获 stderr 含 `hello`。

- [ ] **Step 2: 跑测试，确认失败**

```bash
cargo test -p nanobuild-tools --offline --test bash bash_emits_output_deltas
```

Expected: FAIL（`acc` 为空）。

- [ ] **Step 3: 最小实现**

改 `read_capped` 在写入 `head`/`tail` 的同时维护 `pending: Vec<u8>`，遇到 `\n` 或 `len>=512` 就 `String::from_utf8_lossy` 发出。`execute_tool_calls`：

```rust
let (out_tx, mut out_rx) = mpsc::unbounded_channel();
let name = call.name.clone();
let events = ctx.events.clone();
let pump = tokio::spawn(async move {
    while let Some(delta) = out_rx.recv().await {
        let _ = events.send(SessionEvent::ToolOutputDelta {
            name: name.clone(),
            text: delta.text,
        });
    }
});
// ToolContext.output = Some(out_tx)
// call ...
drop(out_tx);
let _ = pump.await;
```

后台：不要 `await pump` 挡住 turn——`background || 转后台` 时 `std::mem::forget` 不行；把 `JoinHandle` 存进 `TaskRegistry` 或让 `out_tx` clone 进后台 reader，`execute_tool_calls` drop 自己那份 tx 后 pump 仍由 reader 活着。`execute_tool_calls` 对后台 **不要** `pump.await`，改为把 handle 丢给 `bridge.tasks.attach_pump(id, pump)`。

`session_ui`：`ToolOutputDelta` → `print!("{text}")` + flush。`headless`：写 stderr。

- [ ] **Step 4: 跑测试**

```bash
cargo test -p nanobuild-tools --offline --test bash
cargo test -p nanobuild --offline
cargo test --workspace --offline
```

Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild-tools crates/nanobuild-shell crates/nanobuild
git commit -m "$(cat <<'EOF'
feat: stream bash output into the session UI

EOF
)"
```

---

### Task 8: 文档与规格同步

**Files:**
- Modify: `README.md`
- Modify: `README.zh-CN.md`
- Modify: `docs/superpowers/specs/2026-08-18-nanobuild-mvp-design.md`（§2 表、工具数、权限档、turn 中输入、compaction、nudge）
- 不改：`docs/superpowers/plans/2026-08-18-nanobuild-mvp.md`

**Interfaces:**
- Consumes: Task 1–7 已落地的行为
- Produces: 文档与代码一致

- [ ] **Step 1: 改 README 旗标 / 命令 / 工具表**

| 项 | 新文案 |
| --- | --- |
| 工具 | 七个：只读三工具 + write/replace/bash + `await_bash`（自动放行） |
| 旗标 | `--accept-edits`：写/改自动过，bash 仍确认 |
| 斜杠 | `/accept-edits`、`/compact` |
| 权限提问 | `y` 一次 / `a` 本会话这条 / `n` 拒绝 |
| turn 中 | 可排队下一条；Ctrl-C 取消当前 turn 并丢队列 |
| bash | cwd 与 export 跨调用保留；`background` / `block_until_ms`；输出流式打印 |
| 上下文 | `/compact`；超限自动摘要一次再试 |

- [ ] **Step 2: 改 2026-08-18 设计里过时的硬约束**

至少改这些句子：六工具、两档权限、turn 中不能发送、第一版不做 compaction、nudge 当 user 消息、20 次保险丝（若还留着）。

- [ ] **Step 3: 跑全量测试**

```bash
cargo fmt
cargo test --workspace --offline
```

Expected: exit 0。

- [ ] **Step 4: Commit**

```bash
git add README.md README.zh-CN.md docs/superpowers/specs
git commit -m "$(cat <<'EOF'
docs: document session UX alignment

EOF
)"
```

---

## Self-review

1. **Spec coverage:** 规格 §3.1→Task 1；§3.2→Task 2；§3.3→Task 3；§3.4→Task 4；§3.5→Task 5；§3.6→Task 6；§3.7→Task 7；§6→Task 8。
2. **Placeholder scan:** 无 TBD。`live_bridge` 按现有 bridge 测试构造；采样闸门统一用 Task 5 新增的 `ScriptedResponse::Gated`，不得另开 subscribe。
3. **Type consistency:** `PermissionHandle::request` 在 Task 3 改为三参数 `(name, summary, grant)`；`ToolContext.output` 在 Task 1 引入、Task 7 接上；`SessionCommand::Compact` 与 `SessionEvent::{PromptQueued,PromptQueueState,ToolOutputDelta}`、带 `prompt_id` 的 `TurnEnded` 名称在后续任务保持一致；`await_bash` 从 Task 2 起出现在 `AUTO_ALLOW_TOOLS` 与 builtin tools。
