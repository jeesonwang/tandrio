//! Runtime slash commands. Parsing stays in `shell::slash_commands`.

use agent_client_protocol::schema::{v1, v2};
use protocol::{DisplayKind, DisplayRecord, DisplaySource, ExecutionOwner};
use serde_json::{json, Value};
use shell::slash_commands::{
    parse_input, ParsedInput, SlashCommand, BUILTIN_SLASH_NAMES, SKILL_GONE,
};
use shell::{PermissionMode, SessionCommand, SessionHandle, SkillInfo};

use crate::error::{AcpResult, ProtocolError};
use crate::factory::SessionSetup;
use crate::session::SessionCell;
use crate::session_lifecycle::{SessionLifecycleService, SessionOrigin};

use shell::slash_commands::BUILTIN_COMMANDS as BUILTINS;

pub struct AvailableCommand {
    pub name: String,
    pub description: String,
    pub hint: Option<String>,
}
impl AvailableCommand {
    pub fn v1(&self) -> v1::AvailableCommand {
        command_v1(&self.name, &self.description, self.hint.as_deref())
    }
    pub fn v2(&self) -> v2::AvailableCommand {
        command_v2(&self.name, &self.description, self.hint.as_deref())
    }
}
fn command_v1(name: &str, description: &str, hint: Option<&str>) -> v1::AvailableCommand {
    let mut command = v1::AvailableCommand::new(name, description);
    if let Some(hint) = hint {
        command = command.input(v1::AvailableCommandInput::Unstructured(
            v1::UnstructuredCommandInput::new(hint),
        ));
    }
    command
}
fn command_v2(name: &str, description: &str, hint: Option<&str>) -> v2::AvailableCommand {
    let mut command = v2::AvailableCommand::new(name, description);
    if let Some(hint) = hint {
        command = command.input(v2::AvailableCommandInput::Text(v2::TextCommandInput::new(
            hint,
        )));
    }
    command
}
pub(crate) fn v1_catalog_commands(
    commands: &[shell::slash_commands::AvailableCommand],
) -> Vec<v1::AvailableCommand> {
    commands
        .iter()
        .map(|command| command_v1(&command.name, &command.description, command.hint.as_deref()))
        .collect()
}
pub(crate) fn v2_catalog_commands(
    commands: &[shell::slash_commands::AvailableCommand],
) -> Vec<v2::AvailableCommand> {
    commands
        .iter()
        .map(|command| command_v2(&command.name, &command.description, command.hint.as_deref()))
        .collect()
}

pub struct CommandCatalog;
impl CommandCatalog {
    pub fn build(_runtime: &SessionHandle, skills: &[SkillInfo]) -> Vec<AvailableCommand> {
        Self::from_skills(skills)
    }
    pub fn from_skills(skills: &[SkillInfo]) -> Vec<AvailableCommand> {
        shell::slash_commands::command_fields(skills.iter(), None)
            .map(|(name, description, hint)| AvailableCommand {
                name: name.to_owned(),
                description: description.to_owned(),
                hint: hint.map(str::to_owned),
            })
            .collect()
    }
}
fn commands_from_skills(skills: &[SkillInfo]) -> Vec<AvailableCommand> {
    CommandCatalog::from_skills(skills)
}

pub enum DeferredCommandAction {
    Close,
    Delete,
    Enqueue { text: String },
    ActivateNotifications { setup: SessionSetup },
}

pub struct CommandResult {
    pub reply: Vec<DisplayRecord>,
    pub after_flush: Option<DeferredCommandAction>,
}

impl CommandResult {
    pub fn text(&self) -> String {
        self.reply
            .iter()
            .filter_map(|record| record.payload.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

pub enum LineKind {
    Prompt,
    Local(SlashCommand),
    Skill { name: String, args: String },
}

pub fn pure_text(blocks: &[Value]) -> Option<String> {
    if blocks.len() != 1 {
        return None;
    }
    let block = &blocks[0];
    if block.get("type").and_then(Value::as_str) != Some("text") {
        return None;
    }
    block
        .get("text")
        .and_then(Value::as_str)
        .map(str::to_string)
}

pub fn resolve_line(line: &str, skills: &[SkillInfo]) -> LineKind {
    match parse_input(line) {
        ParsedInput::Empty | ParsedInput::Prompt(_) => LineKind::Prompt,
        ParsedInput::Slash(SlashCommand::Unknown(raw)) => {
            if let Some((name, args)) = skill_parts(&raw) {
                if name != "skill"
                    && !BUILTIN_SLASH_NAMES.contains(&name.as_str())
                    && skills
                        .iter()
                        .any(|skill| skill.name == name && skill.enabled && skill.user_invocable)
                {
                    return LineKind::Skill { name, args };
                }
            }
            LineKind::Local(SlashCommand::Unknown(raw))
        }
        ParsedInput::Slash(command) => LineKind::Local(command),
    }
}

fn skill_parts(line: &str) -> Option<(String, String)> {
    let rest = line.trim().strip_prefix('/')?;
    let (name, args) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    if name.is_empty() {
        return None;
    }
    Some((name.to_string(), args.trim().to_string()))
}

pub struct CommandExecutor {
    lifecycle: SessionLifecycleService,
}

impl CommandExecutor {
    pub fn new(lifecycle: std::sync::Arc<SessionLifecycleService>) -> Self {
        Self {
            lifecycle: (*lifecycle).clone(),
        }
    }

    pub fn from_service(lifecycle: SessionLifecycleService) -> Self {
        Self { lifecycle }
    }

    pub async fn execute(&self, input: &str, cell: &SessionCell) -> AcpResult<CommandResult> {
        let skills = cell.handle().skills_status();
        match resolve_line(input, &skills) {
            LineKind::Prompt => Err(ProtocolError::invalid_request("not a slash command")),
            LineKind::Skill { .. } => {
                Err(ProtocolError::invalid_request("skill prompts are turns"))
            }
            LineKind::Local(command) => self.execute_command_with_prompt(command, cell, None).await,
        }
    }

    pub(crate) async fn execute_command_with_prompt(
        &self,
        command: SlashCommand,
        cell: &SessionCell,
        local_prompt_id: Option<&str>,
    ) -> AcpResult<CommandResult> {
        match command {
            SlashCommand::Help => Ok(done(help_text())),
            SlashCommand::Exit => {
                cell.arm_lifecycle_hold();
                Ok(later(
                    "Close requested. It runs after this reply is written.",
                    DeferredCommandAction::Close,
                ))
            }
            SlashCommand::Permissions { mode } => self.permissions(cell, mode).await,
            SlashCommand::New {
                worktree: Some(true),
            } => Ok(done(
                "worktree creation is not supported via ACP /new; create the worktree on the client and call session/new with its cwd"
                    .into(),
            )),
            SlashCommand::New {
                worktree: None | Some(false),
            }
            | SlashCommand::Clear => self.create_session(cell).await,
            SlashCommand::Delete => {
                cell.arm_lifecycle_hold();
                Ok(later(
                    "Delete requested. It runs after this reply is written.",
                    DeferredCommandAction::Delete,
                ))
            }
            SlashCommand::Compact { focus } => self.compact(cell, focus).await,
            SlashCommand::Rewind => self.rewind_menu(cell).await,
            SlashCommand::Resume => self.resume_list(cell),
            SlashCommand::Fork { .. } => Ok(done(
                "use session/fork to fork this session (slash flags and title are ignored; create any worktree on the client, pass its cwd, and use /rename afterwards)"
                    .into(),
            )),
            SlashCommand::Worktree(_) => Ok(done(
                "use `tandrio worktree list` or `tandrio worktree prune` from the CLI to manage worktrees"
                    .into(),
            )),
            SlashCommand::McpList => Ok(done(mcp_text(cell))),
            SlashCommand::McpReconnect(server) => self.reconnect(cell, server).await,
            SlashCommand::SkillsList => Ok(done(skills_text(cell))),
            SlashCommand::SkillsReload => self.reload_skills(cell).await,
            SlashCommand::Reload => self.reload_resources(cell, local_prompt_id).await,
            SlashCommand::SkillInvoke { .. } => {
                Err(ProtocolError::invalid_request("skill prompts are turns"))
            }
            SlashCommand::Copy => Ok(done(copy_text(cell).await?)),
            SlashCommand::Status => Ok(done(status_text(cell).await?)),
            SlashCommand::Context => {
                let report = cell
                    .handle()
                    .context_snapshot()
                    .await
                    .map_err(ProtocolError::internal)?;
                Ok(done(cell.context_text(&report)?))
            }
            SlashCommand::Model { id } => self.model(cell, id).await,
            SlashCommand::SmallModel { .. } => Ok(done(
                "configure [small_model] in config.toml or from the TUI via /model --small <model>"
                    .into(),
            )),
            SlashCommand::Effort { level } => self.effort(cell, level).await,
            SlashCommand::Rename { title, reset } => self.rename(cell, title, reset).await,
            SlashCommand::Queue => Ok(done(queue_text(cell))),
            SlashCommand::Steer => Ok(done(
                "steer does not change later prompts; call the negotiated _tandrio/steer method"
                    .into(),
            )),
            SlashCommand::Settings => Ok(done(settings_text(cell).await?)),
            SlashCommand::Subagents => Ok(done(subagents_text(cell).await)),
            SlashCommand::Agents => Ok(done(roles_text(cell))),
            SlashCommand::Tasks => Ok(done(tasks_text(cell).await)),
            SlashCommand::InvalidUsage { command, usage } => {
                let text = format!("invalid usage for {command}; usage: {usage}");
                if command == "/context" {
                    cell.check_context_text(&text)?;
                }
                Ok(done(text))
            }
            SlashCommand::Unknown(raw) => Ok(done(unknown_text(&raw))),
        }
    }

    async fn create_session(&self, cell: &SessionCell) -> AcpResult<CommandResult> {
        let origin = self
            .lifecycle
            .origin(&cell.handle().session_id())
            .ok_or_else(|| ProtocolError::internal("session create context is unavailable"))?;
        let setup = self.lifecycle.recreate(origin).await?;
        let id = setup.session.handle.session_id();
        self.lifecycle.remember_origin(
            &id,
            self.lifecycle
                .origin(&cell.handle().session_id())
                .unwrap_or(SessionOrigin {
                    cwd: cell.handle().cwd(),
                    additional: Vec::new(),
                    mcp: Vec::new(),
                }),
        );
        Ok(later(
            format!("created session {id}"),
            DeferredCommandAction::ActivateNotifications { setup },
        ))
    }

    async fn permissions(
        &self,
        cell: &SessionCell,
        mode: Option<PermissionMode>,
    ) -> AcpResult<CommandResult> {
        let Some(target) = mode else {
            let snapshot = cell
                .handle()
                .config_snapshot()
                .await
                .map_err(ProtocolError::internal)?;
            return Ok(done(format!(
                "permission mode {}",
                snapshot.mode.as_slash_str()
            )));
        };
        let config_val = match target {
            PermissionMode::Bypass => "bypass",
            other => other.as_slash_str(),
        };
        cell.apply_config("mode", config_val).await?;
        Ok(done(format!("permission mode {}", target.as_slash_str())))
    }

    async fn compact(&self, cell: &SessionCell, focus: Option<String>) -> AcpResult<CommandResult> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        cell.handle().send(SessionCommand::Compact {
            focus,
            respond_to: tx,
        });
        match rx.await {
            Ok(Ok(changed)) => Ok(done(if changed {
                "compacted".into()
            } else {
                "nothing to compact".into()
            })),
            Ok(Err(error)) if error == "compact cancelled" => {
                Err(ProtocolError::new(ProtocolError::REQUEST_CANCELLED, error))
            }
            Ok(Err(error)) => Err(ProtocolError::invalid_request(error)),
            Err(_) => Err(ProtocolError::internal("session actor closed")),
        }
    }

    async fn rewind_menu(&self, cell: &SessionCell) -> AcpResult<CommandResult> {
        let items = cell
            .handle()
            .rewind_history()
            .await
            .map_err(ProtocolError::internal)?;
        let picks: Vec<(u64, String)> = items
            .iter()
            .filter_map(|item| {
                if item.is_environment_context() {
                    return None;
                }
                let protocol::ConversationItem::User(user) = item else {
                    return None;
                };
                let index = user.prompt_index?;
                let preview = user
                    .content
                    .lines()
                    .find(|line| !line.trim().is_empty())
                    .unwrap_or("(no preview)");
                Some((index, preview.chars().take(80).collect()))
            })
            .collect();
        if picks.is_empty() {
            cell.clear_rewind_choice();
            return Ok(done("no rewind points recorded yet".into()));
        }
        let epoch = cell.history_epoch();
        let token = format!("rw-{epoch}-{}", cell.handle().session_id());
        let mut lines = vec!["rewind points:".to_string()];
        for (index, preview) in &picks {
            lines.push(format!("{index} {preview}"));
            lines.push(format!("select {token} {index}"));
        }
        cell.arm_rewind_choice(
            token,
            epoch,
            picks.into_iter().map(|(index, _)| index).collect(),
        );
        Ok(done(lines.join("\n")))
    }

    pub async fn rewind_to(
        &self,
        cell: &SessionCell,
        index: u64,
        epoch: u64,
        armed: &[u64],
        generation: u64,
    ) -> AcpResult<CommandResult> {
        let _gate = cell.enter_mutation()?;
        if cell.rewind_generation_cancelled(generation) {
            cell.clear_rewind_choice();
            return Err(ProtocolError::invalid_request(
                "rewind selection was cancelled",
            ));
        }
        let actor_epoch = cell
            .handle()
            .history_epoch()
            .await
            .map_err(ProtocolError::internal)?;
        let current = cell
            .handle()
            .rewind_history()
            .await
            .map_err(ProtocolError::internal)?;
        let current = rewind_candidate_indexes(&current);
        if actor_epoch != epoch
            || armed.is_empty()
            || !current.starts_with(armed)
            || !armed.contains(&index)
        {
            cell.clear_rewind_choice();
            return Err(ProtocolError::invalid_request("rewind selection is stale"));
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        cell.handle().send(SessionCommand::Rewind {
            target: Some(index),
            respond_to: tx,
        });
        let report = rx
            .await
            .map_err(|_| ProtocolError::internal("session actor closed"))?;
        if report.message != "rewound"
            && report.target.is_none()
            && !report.message.is_empty()
            && report.conflicts.is_empty()
        {
            return Err(ProtocolError::invalid_request(report.message));
        }
        if !report.conflicts.is_empty() {
            return Err(ProtocolError::invalid_request(report.message));
        }
        if report.message != "rewound" && report.target.is_none() {
            return Err(ProtocolError::invalid_request(
                if report.message.is_empty() {
                    "rewind failed".into()
                } else {
                    report.message
                },
            ));
        }
        let epoch = cell
            .handle()
            .history_epoch()
            .await
            .map_err(ProtocolError::internal)?;
        cell.set_history_epoch(epoch);
        cell.clear_rewind_choice();
        Ok(done(format!("rewound to {index}; history epoch {epoch}")))
    }

    fn resume_list(&self, cell: &SessionCell) -> AcpResult<CommandResult> {
        let cwd = cell.handle().cwd();
        let page = self.lifecycle.catalog()?.list_in_namespace(
            Some(&cwd),
            None,
            &self.lifecycle.namespace(),
            None,
            cell.connection_id(),
        )?;
        let mut lines: Vec<_> = page
            .items
            .iter()
            .map(|item| {
                format!(
                    "{} {}",
                    item.session_id,
                    item.title.clone().unwrap_or_else(|| "(untitled)".into())
                )
            })
            .collect();
        if lines.is_empty() {
            lines.push("no resumable sessions".into());
        }
        lines.extend(page.diagnostics);
        Ok(done(lines.join("\n")))
    }

    async fn reconnect(&self, cell: &SessionCell, server: String) -> AcpResult<CommandResult> {
        let submitted = cell.handle().submit_mcp_reconnect(server.clone());
        match submitted.completion.await {
            Ok(Ok(())) => Ok(done(format!("reconnected {server}"))),
            Ok(Err(error)) => Err(extension_operation_error(error)),
            Err(_) => Err(ProtocolError::internal("session actor closed")),
        }
    }

    async fn reload_skills(&self, cell: &SessionCell) -> AcpResult<CommandResult> {
        let submitted = cell.handle().submit_skills_reload();
        match submitted.completion.await {
            Ok(Ok(())) => Ok(done("skills reloaded".into())),
            Ok(Err(error)) => Err(extension_operation_error(error)),
            Err(_) => Err(ProtocolError::internal("session actor closed")),
        }
    }

    async fn reload_resources(
        &self,
        cell: &SessionCell,
        local_prompt_id: Option<&str>,
    ) -> AcpResult<CommandResult> {
        let submitted = cell
            .handle()
            .submit_reload_resources_with_local_hold(local_prompt_id.map(str::to_string));
        match submitted.completion.await {
            Ok(Ok(summary)) => Ok(done(summary)),
            Ok(Err(error)) => Err(extension_operation_error(error)),
            Err(_) => Err(ProtocolError::internal("session actor closed")),
        }
    }

    async fn model(&self, cell: &SessionCell, id: Option<String>) -> AcpResult<CommandResult> {
        let snapshot = cell
            .handle()
            .config_snapshot()
            .await
            .map_err(ProtocolError::internal)?;
        let Some(id) = id else {
            let mut lines = vec![format!(
                "model {}/{}",
                snapshot.route.route_name, snapshot.route.model_id
            )];
            for route in &snapshot.routes {
                lines.push(format!("available {}/{}", route.route_name, route.model_id));
            }
            return Ok(done(lines.join("\n")));
        };
        let Some((provider, model)) = id.split_once('/') else {
            return Ok(done(
                "invalid usage for /model; usage: /model [provider/id]".into(),
            ));
        };
        if provider.is_empty() || model.is_empty() {
            return Ok(done(
                "invalid usage for /model; usage: /model [provider/id]".into(),
            ));
        }
        let value = serde_json::to_string(&(provider, model))
            .map_err(|_| ProtocolError::internal("model id encoding failed"))?;
        cell.apply_config("model", &value).await?;
        Ok(done(format!("model {provider}/{model}")))
    }

    async fn effort(&self, cell: &SessionCell, level: Option<String>) -> AcpResult<CommandResult> {
        let snapshot = cell
            .handle()
            .config_snapshot()
            .await
            .map_err(ProtocolError::internal)?;
        let Some(level) = level else {
            let current = if snapshot.effort_auto {
                "auto".into()
            } else {
                snapshot
                    .effort
                    .map(|level| level.as_str().to_string())
                    .unwrap_or_else(|| "(unset)".into())
            };
            return Ok(done(format!("effort {current}")));
        };
        cell.apply_config("effort", &level).await?;
        Ok(done(format!("effort {level}")))
    }

    async fn rename(
        &self,
        cell: &SessionCell,
        title: Option<String>,
        reset: bool,
    ) -> AcpResult<CommandResult> {
        if reset {
            cell.handle()
                .push_item(protocol::ConversationItem::SessionMeta(
                    protocol::SessionMetaItem {
                        title: None,
                        manual: false,
                        creation_source: None,
                    },
                ))
                .await
                .map_err(ProtocolError::internal)?;
            cell.publish_session_info().await?;
            return Ok(done("title reset".into()));
        }
        let Some(title) = title.filter(|title| !title.is_empty()) else {
            return Ok(done(format!("title: {}", current_title(cell).await)));
        };
        let title: String = title
            .chars()
            .take(chat::SESSION_PREVIEW_TITLE_CHARS)
            .collect();
        cell.handle()
            .push_item(protocol::ConversationItem::SessionMeta(
                protocol::SessionMetaItem {
                    title: Some(title.clone()),
                    manual: true,
                    creation_source: None,
                },
            ))
            .await
            .map_err(ProtocolError::internal)?;
        cell.publish_session_info().await?;
        Ok(done(format!("title: {title}")))
    }
}

fn done(text: String) -> CommandResult {
    record(text, None)
}

fn later(text: impl Into<String>, action: DeferredCommandAction) -> CommandResult {
    record(text.into(), Some(action))
}

fn record(text: String, after_flush: Option<DeferredCommandAction>) -> CommandResult {
    CommandResult {
        reply: vec![DisplayRecord {
            id: String::new(),
            kind: DisplayKind::Assistant,
            source: DisplaySource {
                owner: ExecutionOwner {
                    session_id: String::new(),
                    executor_id: None,
                    turn_id: None,
                },
                history_epoch: 0,
            },
            payload: json!({"text": text}),
        }],
        after_flush,
    }
}

fn extension_operation_error(error: String) -> ProtocolError {
    if error == "cancelled" {
        ProtocolError::new(ProtocolError::REQUEST_CANCELLED, error)
    } else {
        ProtocolError::invalid_request(error)
    }
}

fn help_text() -> String {
    BUILTINS
        .iter()
        .map(|(name, description, hint)| match hint {
            Some(hint) => format!("/{name} {hint} — {description}"),
            None => format!("/{name} — {description}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn unknown_text(raw: &str) -> String {
    if raw.split_whitespace().next() == Some("/skill") {
        return SKILL_GONE.to_string();
    }
    format!("unknown command: {raw}")
}

fn mcp_text(cell: &SessionCell) -> String {
    let servers = cell.handle().mcp_status();
    if servers.is_empty() {
        return "no MCP servers".into();
    }
    servers
        .into_iter()
        .map(|server| {
            format!(
                "{} {:?} tools={}",
                server.name, server.status, server.tool_count
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn skills_text(cell: &SessionCell) -> String {
    let mut lines: Vec<_> = cell
        .handle()
        .skills_status()
        .into_iter()
        .map(|skill| {
            format!(
                "{} enabled={} user={}",
                skill.name, skill.enabled, skill.user_invocable
            )
        })
        .collect();
    for diagnostic in cell.handle().skills_diagnostics() {
        lines.push(format!("diagnostic: {}", diagnostic.message));
    }
    if lines.is_empty() {
        "no skills".into()
    } else {
        lines.join("\n")
    }
}

async fn copy_text(cell: &SessionCell) -> AcpResult<String> {
    let items = cell
        .handle()
        .items_owned()
        .await
        .map_err(ProtocolError::internal)?;
    let text = items.iter().rev().find_map(|item| match item {
        protocol::ConversationItem::Assistant(message) if !message.content.is_empty() => {
            Some(message.content.clone())
        }
        _ => None,
    });
    Ok(text.unwrap_or_else(|| "no assistant reply to copy".into()))
}

async fn status_text(cell: &SessionCell) -> AcpResult<String> {
    let snapshot = cell
        .handle()
        .config_snapshot()
        .await
        .map_err(ProtocolError::internal)?;
    let effort = if snapshot.effort_auto {
        "auto".into()
    } else {
        snapshot
            .effort
            .map(|level| level.as_str().to_string())
            .unwrap_or_else(|| "(unset)".into())
    };
    Ok(format!(
        "session {}\nmodel {}/{}\nmode {:?}\neffort {effort}\nbusy {}",
        cell.handle().session_id(),
        snapshot.route.route_name,
        snapshot.route.model_id,
        snapshot.mode,
        cell.is_busy()
    ))
}

async fn settings_text(cell: &SessionCell) -> AcpResult<String> {
    let snapshot = cell
        .handle()
        .config_snapshot()
        .await
        .map_err(ProtocolError::internal)?;
    let window = snapshot
        .known_context_window()
        .map_or_else(|| "unknown".to_owned(), |n| n.to_string());
    Ok(format!(
        "model {}/{}\nmode {:?}\ncompact {}%\nwindow {window}\nmax output {}",
        snapshot.route.route_name,
        snapshot.route.model_id,
        snapshot.mode,
        snapshot.compact_threshold,
        snapshot.max_output
    ))
}

async fn subagents_text(cell: &SessionCell) -> String {
    match cell.handle().agent_snapshots().await {
        Ok(agents) => {
            let children: Vec<_> = agents
                .into_iter()
                .filter(|agent| agent.session_id != agent.root_session_id)
                .collect();
            if children.is_empty() {
                "no subagents".into()
            } else {
                children
                    .into_iter()
                    .map(|agent| {
                        format!(
                            "{} {:?} resident={} resumable={}",
                            agent.canonical_path, agent.status, agent.resident, agent.resumable
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            }
        }
        Err(error) => format!("subagents unavailable: {error}"),
    }
}

fn role_source_kind_label(kind: agent::RoleSourceKind) -> &'static str {
    match kind {
        agent::RoleSourceKind::Project => "project",
        agent::RoleSourceKind::User => "user",
        agent::RoleSourceKind::Config => "config",
        agent::RoleSourceKind::BuiltIn => "built-in",
        agent::RoleSourceKind::Other => "other",
    }
}

fn roles_text(cell: &SessionCell) -> String {
    let catalog_lock = cell.handle().role_catalog();
    let catalog = catalog_lock.read().unwrap_or_else(|p| p.into_inner());
    let mut roles = catalog.roles();
    roles.sort_by(|a, b| a.name.cmp(&b.name));
    if roles.is_empty() {
        return "no agent roles".into();
    }
    roles
        .into_iter()
        .map(|role| {
            let (kind, location) = match catalog.source(&role.name) {
                Some(source) => (
                    role_source_kind_label(source.kind),
                    source.location.as_str(),
                ),
                None => ("other", "unknown"),
            };
            let desc = role.description.trim();
            if desc.is_empty() {
                format!("{} [{kind}: {location}]", role.name)
            } else {
                format!("{} [{kind}: {location}] — {desc}", role.name)
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

async fn tasks_text(cell: &SessionCell) -> String {
    match cell.handle().list_tree_tasks().await {
        Ok(tasks) if tasks.is_empty() => "no background tasks".into(),
        Ok(tasks) => tasks
            .into_iter()
            .map(|task| {
                let desc = task.description.as_deref().unwrap_or(&task.command);
                let owner = task
                    .owner_agent_path
                    .as_deref()
                    .filter(|path| !path.is_empty())
                    .unwrap_or("/root");
                format!("{} [{}]: {} [{:?}]", task.id, owner, desc, task.phase)
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Err(error) => format!("background tasks unavailable: {error}"),
    }
}

fn queue_text(cell: &SessionCell) -> String {
    let queued = cell.handle().queued_previews();
    if queued.is_empty() {
        "queue empty".into()
    } else {
        queued
            .iter()
            .enumerate()
            .map(|(index, preview)| format!("{}. {preview}", index + 1))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

async fn current_title(cell: &SessionCell) -> String {
    let items = cell.handle().items_owned().await.unwrap_or_default();
    items
        .iter()
        .rev()
        .find_map(|item| match item {
            protocol::ConversationItem::SessionMeta(meta) => meta.title.clone(),
            _ => None,
        })
        .unwrap_or_else(|| "(untitled)".into())
}

fn rewind_candidate_indexes(items: &[protocol::ConversationItem]) -> Vec<u64> {
    items
        .iter()
        .filter_map(|item| {
            if item.is_environment_context() {
                return None;
            }
            let protocol::ConversationItem::User(user) = item else {
                return None;
            };
            user.prompt_index
        })
        .collect()
}

pub fn parse_rewind_choice(text: &str) -> Option<(String, u64)> {
    let mut parts = text.split_whitespace();
    // Accept replies copied from older rewind menus.
    if !matches!(parts.next()?, "select" | "选择") {
        return None;
    }
    let token = parts.next()?.to_string();
    let index = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((token, index))
}

pub fn v2_commands(commands: &[AvailableCommand]) -> Vec<v2::AvailableCommand> {
    commands.iter().map(AvailableCommand::v2).collect()
}

pub fn catalog_for_handle(handle: &SessionHandle) -> Vec<AvailableCommand> {
    CommandCatalog::build(handle, &handle.skills_status())
}

pub fn available_command_names(skills: &[SkillInfo]) -> Vec<String> {
    commands_from_skills(skills)
        .into_iter()
        .map(|command| command.name)
        .collect()
}

pub fn literal(text: String) -> CommandResult {
    record(text, None)
}
