# `/permissions` 命令设计文档

日期：2026-12-12  
状态：已确认  
规模：小改动（Small change）

## 1. 意图与背景（Intent & Why）

之前会话权限模式分散在 `/accept-edits`、`/auto`、`/always-approve` 三个独立的开关式斜杠命令中，占用了顶层斜杠命令空间且不直观。现将这三个顶层斜杠命令统一收拢为一个 `/permissions` 命令：无参执行时在输入框上方弹出四档权限模式选择卡，直观展示并切换 `default`、`accept-edits`、`auto`、`always-approve`；同时也支持 `/permissions <mode>` 直接切换。

## 2. 目标、非目标与反目标（Goals, Non-goals, Anti-goals）

- **目标（Goals）**
  - 新增共享斜杠命令语法：`/permissions [default|accept-edits|auto|always-approve]`。
  - 移除顶层斜杠命令 `/accept-edits`、`/auto`、`/always-approve`（从共享解析器、`BUILTIN_SLASH_NAMES`、`BUILTIN_COMMANDS`、TUI 斜杠菜单、`/help` 列表和 ACP 命令目录中一并移除）。
  - TUI 无参执行 `/permissions` 时，在输入框上方打开与 `/effort`、`/fork` 同款的 4 行底部选择卡（标题 `Permissions`），`›` 标记当前生效档位，初始光标停在当前档位，每行右侧带简短说明。
  - 支持 `/permissions <mode>` 直接切换到目标档位（TUI、无 TUI `NullView` 及 ACP 均走同一套解析语法）；ACP 无参执行 `/permissions` 返回当前档位 `permission mode <mode>`。
- **非目标（Non-goals）**
  - 不改变 `Shift+Tab` 快捷键循环和 `/settings` 中 `Permission mode` 项的现有行为。
  - 不改变 CLI 启动参数（`--accept-edits`、`--always-approve` / `--bypass` / `--yolo`）。
  - 不将会话权限模式持久化写入 `config.toml`（仍仅作用于当前进程/会话）。
- **反目标（Anti-goals）**
  - 不为固定 4 个选项引入带搜索框的居中大模态窗（`ModalWindow`）。
  - 不保留 `/accept-edits`、`/auto`、`/always-approve` 作为隐藏兼容别名（输入旧命令统一按 `unknown command` 处理）。
  - 不允许在子代理（subagent）视图中使用 `/permissions`（保持与原权限命令一致的 root-only 作用域）。

## 3. 约束与语义（Constraints）

- **模式映射与顺序**：固定四行顺序 `default` → `accept-edits` → `auto` → `always-approve`，分别对应 `PermissionMode::{Default, AcceptEdits, Auto, Bypass}`。
- **参数校验**：多于一个参数或未知模式名时返回 `SlashCommand::InvalidUsage`，用法提示为 `/permissions [default|accept-edits|auto|always-approve]`；参数末尾多余空白照常忽略，前导非 `/` 仍按普通 Prompt 处理。
- **TUI 选择卡交互**：
  - `↑/↓`、`j/k`、`PageUp/PageDown` 及鼠标滚轮/点击移动或触发选择，`Esc` 关闭卡片。
  - `Enter` 选中当前已是 `›` 的档位时直接关闭卡片，不重复刷 toast；选中其他档位时发出 `InputEvent::Line("/permissions <mode>")` 切换权限、关闭卡片、刷新生效权限视图（含底栏与打开中的 `/settings` 快照）并显示对应权限通知 toast（复用 `permission_cycle_notice` / `permission_cycle_kind`）。
  - 无浮层宿主（`OverlayAck::Unhosted` / `NullView`）执行无参 `/permissions` 时，按 `/effort` 同款风格通过 `view.system` 输出四档列表并用 `› ` 标记当前档位；带参切换后在无浮层宿主下输出系统提示，有浮层宿主下弹 toast。
- **子代理作用域**：`SlashCommand::Permissions` 不加入 `is_subagent_allowed_command`；子代理视图下 `/` 菜单隐藏 `/permissions` 及参数 ghost，手动提交返回 `"Only available in root session"`。
- **ACP 兼容**：ACP 的 `CommandExecutor` 处理 `SlashCommand::Permissions { mode: None }` 返回当前 `permission mode <default|accept-edits|auto|always-approve>`；`Some(mode)` 调用 `cell.apply_config("mode", ...)`（内部 `Bypass` 仍映射 ACP config `"bypass"`）并返回 `permission mode <default|accept-edits|auto|always-approve>`。

## 4. 备选方案与取舍（Approaches）

- **方案 A（已选）：底部选择卡 + 可选直达参数 `/permissions [mode]`**
  - 与 `/model`、`/effort` 完全同构：选择卡 `Enter` 直接复用 `/permissions <mode>` 命令通道，无需新增专用 `InputEvent`，且同时满足 TUI 弹窗选择、熟手命令行直达以及 ACP / 非 TUI 环境下的权限查看与切换。
- **方案 B（未选）：纯无参 `/permissions` 弹窗 + 专用 `InputEvent`**
  - 命令语法不带参数，但需在 TUI 额外维护专用输入事件分支，且去掉旧的三个命令后，ACP 与非 TUI 模式将无法通过斜杠命令切换权限档位。
- **居中搜索模态窗（已排除）**：对固定 4 项单选而言交互层级过重，且与 `/effort`、`/fork` 的底部卡片范式不一致。

## 5. 已确认的决策（Decided by User）

- 选择卡包含全部四档：`default`、`accept-edits`、`auto`、`always-approve`。
- 移除原有的 `/accept-edits`、`/auto`、`/always-approve` 三个斜杠命令，统一收进 `/permissions`。
- 采用方案 A（输入框上方底部选择卡 + 支持 `/permissions [mode]` 可选参数）。

## 6. 留给实现者的细节（Left to Builder）

- TUI 斜杠补全项文案：`/permissions`，help 文案 `"Switch permission mode for this session"`，tab `"/permissions "`，ghost `" [default|accept-edits|auto|always-approve]"`（与 `BUILTIN_COMMANDS` 的 `Some("[default|accept-edits|auto|always-approve]")` 对齐）。
- 底部选择卡四行右侧简短说明文案：
  - `default`：`Ask before edits and commands`
  - `accept-edits`：`Auto-approve file edits`
  - `auto`：`Auto-approve workspace edits and safe tools`
  - `always-approve`：`Skip all permission prompts`
- 新增 `crates/tandrio/src/tui/overlays/permissions.rs`（注意与现有工具审批弹窗 `overlays/permission.rs` 区分命名），接入 `OverlayKind::Permissions`、`OverlayOpen::Permissions { current }`、`OverlayLayout::permissions_rows`、鼠标点击命中及单元测试更新。
