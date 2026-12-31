use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agent::{AgentCapabilities, AgentRole, PromptBundle, PromptProfile, RoleCatalog};
use protocol::{
    AgentMessageItem, AgentMessageKind, ApiBackend, ConversationItem, ConversationRequest,
    ImageRef, ReasoningRequest, ThinkingLevel, ToolSpec, TurnAbortedItem,
};
use sampler::estimate_request_token_budget;
use tools::{FileOpLock, ForkTurns, SessionPolicy, SubagentError, ToolBridge, ToolScope};

use super::config::{
    default_child_role, definition_fingerprint, ChildSessionConfig, ConfigRef, ConfigSourceRef,
    CredentialRef, ForkRequestSurface, PersistedChildConfig, PersistedRouteSettings,
    PersistedSessionPolicy, SubagentOrigins,
};
use crate::session::RouteSnapshot;

const DRY_RUN_TINY_PNG_DATA_URL: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreflightBudgetReport {
    pub skeleton_tokens: u64,
    pub full_tokens: u64,
    pub exceeds_full_window: bool,
}

pub fn resolve_role(
    catalog: &RoleCatalog,
    agent_type: Option<&str>,
) -> Result<AgentRole, SubagentError> {
    match agent_type {
        None => Ok(catalog
            .get("default")
            .cloned()
            .unwrap_or_else(default_child_role)),
        Some(name) => catalog
            .get(name)
            .cloned()
            .ok_or_else(|| SubagentError::InvalidArguments(format!("unknown agent_type '{name}'"))),
    }
}

pub fn resolve_child_tool_scope(parent_scope: &ToolScope, role: &AgentRole) -> ToolScope {
    parent_scope.intersect(&role.tool_scope())
}

/// A background process needs a way to collect its output and to stop it.
pub(crate) fn supports_background_bash(scope: &ToolScope) -> bool {
    ["bash", "get_task_output", "kill_task"]
        .iter()
        .all(|name| scope.allows(name))
}

pub fn resolve_can_background_bash(
    parent_can_background_bash: bool,
    role: &AgentRole,
    effective_scope: &ToolScope,
) -> bool {
    parent_can_background_bash
        && role.can_background_bash
        && supports_background_bash(effective_scope)
}

pub fn tighten_scope_for_background_bash(scope: ToolScope, can_background_bash: bool) -> ToolScope {
    if can_background_bash {
        scope
    } else {
        scope.intersect(&ToolScope::Exclude(BTreeSet::from([
            "get_task_output".to_string(),
            "kill_task".to_string(),
        ])))
    }
}

pub fn tighten_scope_for_max_resident(
    scope: ToolScope,
    max_resident_subagents: usize,
) -> ToolScope {
    if max_resident_subagents == 0 {
        scope.without_tool("spawn_agent")
    } else {
        scope
    }
}

pub(crate) fn complete_allowset_deferred_bridge(
    scope: ToolScope,
    parent_scope: &ToolScope,
    disallowed_tools: &BTreeSet<String>,
    tools_config: &tools::ToolsConfig,
    inherited_declared_names: Option<&BTreeSet<String>>,
) -> ToolScope {
    let ToolScope::AllowSet(mut set) = scope else {
        return scope;
    };
    if disallowed_tools.contains("tool_search")
        || disallowed_tools.contains("tool_call")
        || !parent_scope.allows("tool_search")
        || !parent_scope.allows("tool_call")
    {
        return ToolScope::AllowSet(set);
    }
    let needs_deferred_bridge = set.iter().any(|name| match inherited_declared_names {
        Some(declared) => {
            !declared.contains(name.as_str())
                && !matches!(name.as_str(), "tool_search" | "tool_call")
        }
        None => tools_config.may_defer_tool_name(name),
    });
    if needs_deferred_bridge {
        set.insert("tool_search".to_string());
        set.insert("tool_call".to_string());
    }
    ToolScope::AllowSet(set)
}

pub fn tighten_session_policy(saved: &SessionPolicy, live_root: &SessionPolicy) -> SessionPolicy {
    saved.tighten_with(live_root)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RoleModelFallback {
    pub role_name: String,
    pub requested_model: String,
    pub fallback_model: String,
    pub fell_back_to_parent: bool,
    pub inherited_parent_history: bool,
}

impl RoleModelFallback {
    pub(crate) fn format_notice(&self) -> String {
        if self.inherited_parent_history {
            format!(
                "Role '{}' model '{}' not found; fell back to parent model '{}' (fork_turns='all', inheriting full parent history).",
                self.role_name, self.requested_model, self.fallback_model
            )
        } else if self.fell_back_to_parent {
            format!(
                "Role '{}' model '{}' not found; fell back to parent model '{}'.",
                self.role_name, self.requested_model, self.fallback_model
            )
        } else {
            format!(
                "Role '{}' model '{}' not found; fell back to model '{}'.",
                self.role_name, self.requested_model, self.fallback_model
            )
        }
    }
}

pub(crate) struct ResolvedChildRoute {
    pub route: RouteSnapshot,
    pub thinking_level: Option<ThinkingLevel>,
    pub from_catalog: bool,
    pub role_model_fallback: Option<RoleModelFallback>,
}

enum RouteLookupError {
    Invalid(SubagentError),
    Unknown(String),
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn resolve_child_route_and_effort(
    parent_route: &RouteSnapshot,
    parent_thinking: Option<ThinkingLevel>,
    routes: &[RouteSnapshot],
    role: &AgentRole,
    fork_turns: ForkTurns,
    explicit_model: Option<&str>,
    explicit_reasoning_effort: Option<&str>,
    default_thinking_level: ThinkingLevel,
) -> Result<(RouteSnapshot, Option<ThinkingLevel>), SubagentError> {
    let resolved = resolve_child_route_detailed(
        parent_route,
        parent_thinking,
        routes,
        role,
        fork_turns,
        explicit_model,
        explicit_reasoning_effort,
        default_thinking_level,
    )?;
    Ok((resolved.route, resolved.thinking_level))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_child_route_and_effort_with_source(
    parent_route: &RouteSnapshot,
    parent_thinking: Option<ThinkingLevel>,
    routes: &[RouteSnapshot],
    role: &AgentRole,
    fork_turns: ForkTurns,
    explicit_model: Option<&str>,
    explicit_reasoning_effort: Option<&str>,
    default_thinking_level: ThinkingLevel,
) -> Result<(RouteSnapshot, Option<ThinkingLevel>, bool), SubagentError> {
    let resolved = resolve_child_route_detailed(
        parent_route,
        parent_thinking,
        routes,
        role,
        fork_turns,
        explicit_model,
        explicit_reasoning_effort,
        default_thinking_level,
    )?;
    Ok((
        resolved.route,
        resolved.thinking_level,
        resolved.from_catalog,
    ))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_child_route_detailed(
    parent_route: &RouteSnapshot,
    parent_thinking: Option<ThinkingLevel>,
    routes: &[RouteSnapshot],
    role: &AgentRole,
    fork_turns: ForkTurns,
    explicit_model: Option<&str>,
    explicit_reasoning_effort: Option<&str>,
    default_thinking_level: ThinkingLevel,
) -> Result<ResolvedChildRoute, SubagentError> {
    resolve_child_route_with_fallback(
        parent_route,
        parent_thinking,
        routes,
        role,
        fork_turns,
        explicit_model,
        None,
        explicit_reasoning_effort,
        default_thinking_level,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_child_route_with_fallback(
    parent_route: &RouteSnapshot,
    parent_thinking: Option<ThinkingLevel>,
    routes: &[RouteSnapshot],
    role: &AgentRole,
    fork_turns: ForkTurns,
    explicit_model: Option<&str>,
    caller_fallback_model: Option<&str>,
    explicit_reasoning_effort: Option<&str>,
    default_thinking_level: ThinkingLevel,
) -> Result<ResolvedChildRoute, SubagentError> {
    if fork_turns == ForkTurns::All && explicit_model.is_some() {
        return Err(SubagentError::InvalidArguments(
            "explicit `model` (including \"inherit\" or empty) is not allowed when `fork_turns` is \"all\""
                .into(),
        ));
    }
    // At this boundary the host has resolved the requested grade or user directive.
    let (selected_route, from_catalog, role_model_fallback, switched_model) = match fork_turns {
        ForkTurns::All => (parent_route.clone(), false, None, false),
        ForkTurns::None => {
            if let Some(role_token) = super::model::fixed_role_model(role) {
                match lookup_route_by_token(routes, parent_route, role_token) {
                    Ok(route) => (route, !routes.is_empty(), None, true),
                    Err(RouteLookupError::Unknown(missing)) => {
                        if let Some(token) = caller_fallback_model.map(str::trim).filter(|name| {
                            !name.is_empty() && !name.eq_ignore_ascii_case("inherit")
                        }) {
                            let route = lookup_route_by_token(routes, parent_route, token)
                                .map_err(|err| match err {
                                    RouteLookupError::Invalid(e) => e,
                                    RouteLookupError::Unknown(t) => {
                                        SubagentError::InvalidArguments(format!(
                                            "unknown model '{t}'"
                                        ))
                                    }
                                })?;
                            let fallback_model = super::model::route_token(&route);
                            (
                                route,
                                !routes.is_empty(),
                                Some(RoleModelFallback {
                                    role_name: role.name.clone(),
                                    requested_model: missing,
                                    fallback_model,
                                    fell_back_to_parent: false,
                                    inherited_parent_history: false,
                                }),
                                true,
                            )
                        } else {
                            (
                                parent_route.clone(),
                                false,
                                Some(RoleModelFallback {
                                    role_name: role.name.clone(),
                                    requested_model: missing,
                                    fallback_model: super::model::route_token(parent_route),
                                    fell_back_to_parent: true,
                                    inherited_parent_history: false,
                                }),
                                false,
                            )
                        }
                    }
                    Err(RouteLookupError::Invalid(err)) => return Err(err),
                }
            } else if let Some(token) = explicit_model
                .map(str::trim)
                .filter(|name| !name.is_empty() && !name.eq_ignore_ascii_case("inherit"))
            {
                let route =
                    lookup_route_by_token(routes, parent_route, token).map_err(
                        |err| match err {
                            RouteLookupError::Invalid(e) => e,
                            RouteLookupError::Unknown(t) => {
                                SubagentError::InvalidArguments(format!("unknown model '{t}'"))
                            }
                        },
                    )?;
                (route, !routes.is_empty(), None, true)
            } else {
                (parent_route.clone(), false, None, false)
            }
        }
    };

    if let Some(raw_effort) = explicit_reasoning_effort {
        let trimmed = raw_effort.trim();
        let level = ThinkingLevel::parse(trimmed).ok_or_else(|| {
            SubagentError::InvalidArguments(format!("unknown reasoning_effort '{raw_effort}'"))
        })?;
        if !selected_route.reasoning {
            return Err(SubagentError::InvalidArguments(format!(
                "model '{}' does not support reasoning_effort",
                selected_route.model_id
            )));
        }
        if !selected_route.thinking_map.contains_key(&level) {
            return Err(SubagentError::InvalidArguments(format!(
                "reasoning_effort '{}' is not supported by model '{}'",
                level.as_str(),
                selected_route.model_id
            )));
        }
        return Ok(ResolvedChildRoute {
            route: selected_route,
            thinking_level: Some(level),
            from_catalog,
            role_model_fallback,
        });
    }

    if !selected_route.reasoning {
        return Ok(ResolvedChildRoute {
            route: selected_route,
            thinking_level: None,
            from_catalog,
            role_model_fallback,
        });
    }

    let available: Vec<ThinkingLevel> = ThinkingLevel::ORDER
        .iter()
        .copied()
        .filter(|level| selected_route.thinking_map.contains_key(level))
        .collect();
    let preferred = match fork_turns {
        ForkTurns::All => parent_thinking.or(selected_route.startup_thinking),
        ForkTurns::None if switched_model => role
            .default_reasoning_effort
            .or(selected_route.startup_thinking)
            .or(parent_thinking),
        ForkTurns::None => role
            .default_reasoning_effort
            .or(parent_thinking)
            .or(selected_route.startup_thinking),
    }
    .unwrap_or(default_thinking_level);

    let resolved = protocol::clamp_thinking_level(preferred, &available);
    Ok(ResolvedChildRoute {
        route: selected_route,
        thinking_level: resolved,
        from_catalog,
        role_model_fallback,
    })
}

fn lookup_route_by_token(
    routes: &[RouteSnapshot],
    parent_route: &RouteSnapshot,
    raw_token: &str,
) -> Result<RouteSnapshot, RouteLookupError> {
    let token = raw_token.trim();
    if token.is_empty() {
        return Err(RouteLookupError::Invalid(SubagentError::InvalidArguments(
            "model must not be empty".to_string(),
        )));
    }

    let candidates = if routes.is_empty() {
        std::slice::from_ref(parent_route)
    } else {
        routes
    };
    match super::model::resolve_route_preferring_provider(
        candidates,
        Some(parent_route.route_name.as_str()),
        token,
    ) {
        Ok(route) => Ok(route.clone()),
        Err(protocol::ModelTokenError::Ambiguous { choices, .. }) => Err(
            RouteLookupError::Invalid(SubagentError::InvalidArguments(format!(
                "ambiguous model '{token}'; specify provider/model (candidates: {})",
                choices.join(", ")
            ))),
        ),
        Err(protocol::ModelTokenError::Unknown { .. }) => {
            // Preserve the legacy single-model provider alias for role files only.
            if !token.contains('/') {
                let mut matching = candidates.iter().filter(|r| r.route_name == token);
                if let (Some(route), None) = (matching.next(), matching.next()) {
                    return Ok(route.clone());
                }
            }
            Err(RouteLookupError::Unknown(token.to_string()))
        }
    }
}

pub fn build_child_capabilities(
    config: &ChildSessionConfig,
    agent_path: &str,
    bridge: &ToolBridge,
    role_catalog: &RoleCatalog,
) -> AgentCapabilities {
    let registered_tools: BTreeSet<String> = bridge.callable_tool_names();
    let deferred_tools: BTreeSet<String> = bridge.hidden_deferred_names();
    let can_background_bash = config.can_background_bash
        && bridge.can_background_bash()
        && registered_tools.contains("bash");
    let max_resident_subagents = config.reload_spec.max_resident_subagents;
    let can_spawn = registered_tools.contains("spawn_agent") && max_resident_subagents > 0;
    let available_roles = if can_spawn {
        role_catalog.roles().into_iter().cloned().collect()
    } else {
        Vec::new()
    };
    AgentCapabilities {
        self_path: agent_path.to_string(),
        role_name: config.role.name.clone(),
        role_instructions: config.role.instructions.clone(),
        registered_tools,
        deferred_tools,
        auto_wake: bridge.background_policy().auto_wake,
        service_handoff: bridge.background_policy().service_handoff,
        can_background_bash,
        max_resident_subagents,
        wait_bounds: config.reload_spec.wait_bounds,
        available_roles,
        available_models: Vec::new(),
        role_output: config.role.output.clone(),
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_child_config_for_spawn(
    parent_config: &ChildSessionConfig,
    parent_origins: &SubagentOrigins,
    role: AgentRole,
    fork_turns: ForkTurns,
    route: RouteSnapshot,
    thinking_level: Option<ThinkingLevel>,
    live_root_policy: Option<&Arc<std::sync::RwLock<SessionPolicy>>>,
) -> ChildSessionConfig {
    build_child_config_for_spawn_with_source(
        parent_config,
        parent_origins,
        role,
        fork_turns,
        route,
        thinking_level,
        live_root_policy,
        false,
        None,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_child_config_for_spawn_with_source(
    parent_config: &ChildSessionConfig,
    parent_origins: &SubagentOrigins,
    role: AgentRole,
    fork_turns: ForkTurns,
    route: RouteSnapshot,
    thinking_level: Option<ThinkingLevel>,
    live_root_policy: Option<&Arc<std::sync::RwLock<SessionPolicy>>>,
    route_from_catalog: bool,
    fork_surface: Option<ForkRequestSurface>,
    explicit_reasoning_effort: bool,
) -> ChildSessionConfig {
    let base_scope = resolve_child_tool_scope(&parent_config.effective_tool_scope, &role)
        .without_tool("ask_user");
    let can_background_bash =
        resolve_can_background_bash(parent_config.can_background_bash, &role, &base_scope);
    let narrowed_scope = tighten_scope_for_max_resident(
        tighten_scope_for_background_bash(base_scope, can_background_bash),
        parent_config.reload_spec.max_resident_subagents,
    );
    let inherited_declared: Option<BTreeSet<String>> = fork_surface
        .as_ref()
        .map(|surface| surface.tool_specs.iter().map(|t| t.name.clone()).collect());
    let effective_tool_scope = complete_allowset_deferred_bridge(
        narrowed_scope,
        &parent_config.effective_tool_scope,
        &role.disallowed_tools,
        &parent_config.reload_spec.tools_config,
        inherited_declared.as_ref(),
    );
    let can_delegate = role.can_delegate && effective_tool_scope.allows("spawn_agent");

    let child_profile = PromptProfile {
        base: role.prompt_base(fork_turns),
        interaction_mode: parent_config.prompt_profile.interaction_mode,
        include_agents_md: parent_config.prompt_profile.include_agents_md,
    };

    let policy = match live_root_policy {
        Some(live) => tighten_session_policy(
            &parent_config.policy,
            &live.read().unwrap_or_else(|poisoned| poisoned.into_inner()),
        ),
        None => parent_config.policy.clone(),
    };

    let (effective_thinking, persisted_route) = match fork_surface.as_ref() {
        Some(surface) => {
            let chosen_thinking = if explicit_reasoning_effort {
                thinking_level
            } else {
                surface.effective_thinking_level
            };
            let mut persisted = surface.effective_route.clone();
            persisted.thinking_level = chosen_thinking;
            (chosen_thinking, persisted)
        }
        None => (
            thinking_level,
            PersistedRouteSettings::from_route(&route, thinking_level),
        ),
    };

    let mut reload_spec: PersistedChildConfig = parent_config.reload_spec.clone();
    reload_spec.version = super::store::AGENT_RECORD_VERSION;
    reload_spec.definition =
        super::config::PersistedAgentDefinition::from_prompt_profile(&child_profile);
    reload_spec.policy = PersistedSessionPolicy::from_policy(&policy);
    reload_spec.route = persisted_route;
    if let Some(origin) = (route_from_catalog || route.route_name != parent_config.route.route_name)
        .then(|| parent_origins.providers.get(&route.route_name))
        .flatten()
    {
        reload_spec.provider = origin.config_ref.clone();
        reload_spec.credential_refs = origin.credential_refs.clone();
    } else if route.route_name != parent_config.route.route_name {
        reload_spec.provider = ConfigRef {
            source: ConfigSourceRef::Ephemeral,
            selector: format!("provider:{}", route.route_name),
            revision: definition_fingerprint(""),
        };
        reload_spec.credential_refs = if route.endpoint.auth_scheme == protocol::AuthScheme::None {
            Vec::new()
        } else {
            vec![CredentialRef::Unavailable]
        };
    }
    let max_turns = match role.max_turns {
        Some(cap) => parent_config.max_turns.min(cap.max(1)),
        None => parent_config.max_turns,
    };
    reload_spec.max_turns = max_turns;
    reload_spec.role_name = role.name.clone();
    reload_spec.role_instructions = role.instructions.clone();
    reload_spec.effective_tool_scope = effective_tool_scope.clone();
    reload_spec.can_delegate = can_delegate;
    reload_spec.can_background_bash = can_background_bash;
    reload_spec.fork_turns = fork_turns;
    reload_spec.output = role.output.clone();
    reload_spec.fork_surface_path = None;

    ChildSessionConfig {
        cwd: parent_config.cwd.clone(),
        prompt_profile: child_profile,
        route,
        routes: parent_config.routes.clone(),
        thinking_level: effective_thinking,
        policy,
        mcp_servers: parent_config.mcp_servers.clone(),
        skills: parent_config.skills.clone(),
        discovery_roots: parent_config.discovery_roots.clone(),
        auto_compact_threshold_percent: parent_config.auto_compact_threshold_percent,
        max_turns,
        role,
        effective_tool_scope,
        can_background_bash,
        service_handoff: parent_config.service_handoff,
        initial_items: None,
        fork_surface,
        reload_spec,
    }
}

#[derive(Clone)]
pub(crate) struct ChildBridgeOverrides {
    pub files: Option<Arc<dyn tools::FileBackend>>,
    pub native_shell_files: Option<Arc<tools::NativeFileBackend>>,
    pub commands: Option<Arc<dyn tools::CommandBackend>>,
    pub remote_workspace: bool,
    pub agents_text: Option<String>,
    pub agents_ranges: Option<Vec<(String, std::ops::Range<usize>)>>,
    pub agent_paths: Option<(Vec<PathBuf>, Option<PathBuf>, Vec<PathBuf>)>,
    pub interaction: Option<Arc<dyn tools::interaction::InteractionHandle>>,
}

#[cfg(test)]
pub(crate) fn build_child_tool_bridge_and_prompt(
    config: &ChildSessionConfig,
    file_op_lock: FileOpLock,
    agent_path: &str,
    role_catalog: &RoleCatalog,
    child_control_slot: Option<Arc<dyn tools::AgentControl>>,
) -> (PromptBundle, Arc<ToolBridge>) {
    build_child_tool_bridge_and_prompt_with(
        config,
        file_op_lock,
        agent_path,
        role_catalog,
        child_control_slot,
        false,
        None,
    )
}

pub(crate) fn build_child_tool_bridge_and_prompt_with(
    config: &ChildSessionConfig,
    file_op_lock: FileOpLock,
    agent_path: &str,
    role_catalog: &RoleCatalog,
    child_control_slot: Option<Arc<dyn tools::AgentControl>>,
    model_grades: bool,
    overrides: Option<ChildBridgeOverrides>,
) -> (PromptBundle, Arc<ToolBridge>) {
    let policy = config.background_policy();
    let ChildBridgeOverrides {
        files,
        native_shell_files,
        commands,
        remote_workspace,
        agents_text,
        agents_ranges,
        agent_paths,
        interaction,
    } = overrides.unwrap_or_else(|| ChildBridgeOverrides {
        files: None,
        native_shell_files: None,
        commands: None,
        remote_workspace: config.policy.policy.uses_remote_paths(),
        agents_text: None,
        agents_ranges: None,
        agent_paths: None,
        interaction: None,
    });
    let bridge = if files.is_some() || commands.is_some() {
        let commands = commands.unwrap_or_else(|| {
            Arc::new(tools::NativeCommandBackend::new()) as Arc<dyn tools::CommandBackend>
        });
        ToolBridge::mvp_with(files, commands, file_op_lock)
            .with_native_shell_files(native_shell_files)
    } else {
        ToolBridge::mvp().with_file_op_lock(file_op_lock)
    };
    let mut bridge = bridge.with_background_policy(policy);
    if let Some(surface) = config
        .fork_surface
        .as_ref()
        .filter(|_| policy.can_background_bash)
    {
        match surface.verified_deferred_tasks(&bridge.snapshot()) {
            Some(specs) => bridge.bind_inherited_task_specs(specs),
            None => {
                tracing::warn!("inherited deferred task declaration mismatch");
                bridge = bridge.with_can_background_bash(false);
            }
        }
    }
    let effective_can_bg = bridge.can_background_bash();
    let effective_scope = tighten_scope_for_max_resident(
        tighten_scope_for_background_bash(config.effective_tool_scope.clone(), effective_can_bg),
        config.reload_spec.max_resident_subagents,
    );
    bridge = bridge
        .with_tool_scope(effective_scope.clone())
        .with_tools_config(config.reload_spec.tools_config.clone());
    if let Some(ref surface) = config.fork_surface {
        let declared = surface
            .tool_specs
            .iter()
            .map(|spec| spec.name.clone())
            .collect();
        bridge.set_inherited_declared_names(Some(declared));
    }
    if let Some(interaction) = interaction {
        bridge.set_interaction(interaction);
    }
    let coord_allowed = tools::AGENT_COORDINATION_TOOLS
        .iter()
        .any(|name| effective_scope.allows(name));
    if coord_allowed {
        if let Some(slot) = child_control_slot {
            bridge.register_agents_with_grades(slot, config.reload_spec.wait_bounds, model_grades);
        }
    }
    let bridge = Arc::new(bridge);
    let dropped_without_bridge = bridge.dropped_without_bridge();
    if !dropped_without_bridge.is_empty() {
        tracing::warn!(
            tools = ?dropped_without_bridge,
            "dropped over-budget tools in subagent because tool_search/tool_call bridge is unavailable"
        );
    }
    let mut prepared_agents = crate::host::prepare_startup_agents_on_bridge(
        bridge.as_ref(),
        crate::host::StartupAgentsInit {
            cwd: &config.cwd,
            profile: &config.prompt_profile,
            user_dir: config.discovery_roots.user_dir.as_deref(),
            session_home: config.discovery_roots.home.as_deref(),
            agents_text,
            agent_paths,
            workspace_git_root: None,
            remote_workspace,
        },
    );
    if let Some(ranges) = agents_ranges {
        prepared_agents.agents_ranges = ranges;
    }
    let mut caps = build_child_capabilities(config, agent_path, &bridge, role_catalog);
    caps.can_background_bash = caps.can_background_bash && effective_can_bg;
    let bundle = crate::host::compile_prompt_with_prepared_bridge(
        &config.cwd,
        &config.prompt_profile,
        bridge.as_ref(),
        caps,
        prepared_agents,
        remote_workspace,
    );
    (bundle, bridge)
}

/// Builds a preview `ToolBridge` + `PromptBundle` with optional remote/discovery overrides
/// to compute the child's exact system prompt, `<environment_context>`, and `ToolSpec`
/// definitions before `spawn_forked`.
pub(crate) fn preview_child_agent_surface_with(
    config: &ChildSessionConfig,
    agent_path: &str,
    role_catalog: &RoleCatalog,
    child_control_slot: Option<Arc<dyn tools::AgentControl>>,
    model_grades: bool,
    overrides: Option<ChildBridgeOverrides>,
) -> (String, String, Vec<ToolSpec>) {
    let (bundle, bridge) = build_child_tool_bridge_and_prompt_with(
        config,
        FileOpLock::new(),
        agent_path,
        role_catalog,
        child_control_slot,
        model_grades,
        overrides,
    );
    let tool_defs = bridge.tool_definitions();
    (bundle.system_prompt, bundle.environment_context, tool_defs)
}

/// Builds a preview `ToolBridge` + `PromptBundle` to compute the child's exact system prompt,
/// `<environment_context>`, and `ToolSpec` definitions before `spawn_forked`.
#[cfg(test)]
pub(crate) fn preview_child_agent_surface(
    config: &ChildSessionConfig,
    agent_path: &str,
    role_catalog: &RoleCatalog,
    child_control_slot: Option<Arc<dyn tools::AgentControl>>,
) -> (String, String, Vec<ToolSpec>) {
    preview_child_agent_surface_with(
        config,
        agent_path,
        role_catalog,
        child_control_slot,
        false,
        None,
    )
}

/// Builds the child's immutable execution restrictions & output schema summary for `<fork_context>`.
pub(crate) fn build_fork_restrictions_summary(config: &ChildSessionConfig) -> Option<String> {
    let base = legacy_restrictions(config).unwrap_or_default();
    let policy = config.background_policy();
    let mut summary = format!(
        "{base}. Host background policy v1. Parent task IDs cannot be reused here. \
         Inherited instructions and tool results describe the parent. This child policy overrides inherited background and service instructions. {}",
        policy.guidance()
    );
    if policy.can_background_bash {
        summary.push_str(" Use get_task_output for a bounded wait (timeout 0 for a snapshot). On suspected_stall inspect the output and source. For a confirmed hang call kill_task with only task_id and verify the final status.");
        if config.fork_surface.as_ref().is_some_and(|surface| {
            ["bash", "get_task_output", "kill_task"]
                .iter()
                .any(|name| !surface.tool_specs.iter().any(|s| s.name == *name))
        }) {
            summary.push_str(" For deferred tools use tool_search then tool_call.");
        }
    }
    summary.push_str(" Your direct parent has read-only access by qualified ID. Diagnose and verify your own tasks.");
    Some(summary)
}

/// Missing results for a mid-turn parent call are repaired on first use.
/// Count stable rows so that repair cannot move the recorded fork point.
pub(crate) fn stable_prefix_len(prefix: &[ConversationItem]) -> usize {
    prefix.iter().filter(|item| {
        !matches!(item, ConversationItem::ToolResult(r) if protocol::is_interrupted_tool_result(&r.content))
    }).count()
}

/// Verify the raw prefix before projecting the effective child restrictions.
/// Compaction moves the retained reminder into the envelope, so its original
/// row is checked against the archive, never against the compacted position.
pub(crate) fn verified_boundary(
    config: &ChildSessionConfig,
    agent_path: &str,
    id: &str,
    original: &[ConversationItem],
) -> Result<(String, String), String> {
    let invalid = || "missing_fork_surface: invalid or ambiguous child fork boundary".to_string();
    let surface = config.fork_surface.as_ref().ok_or_else(invalid)?;
    let mut rows = original
        .iter()
        .enumerate()
        .filter_map(|(index, item)| match item {
            ConversationItem::SystemReminder(r)
                if chat::is_fork_boundary_reminder(item)
                    && r.content
                        .lines()
                        .next()?
                        .contains(&format!(" session_id=\"{id}\" ")) =>
            {
                Some((index, &r.content))
            }
            _ => None,
        });
    let (row, raw) = rows.next().ok_or_else(invalid)?;
    if rows.next().is_some()
        || row < 2
        || original.iter().rposition(chat::is_fork_boundary_reminder) != Some(row)
    {
        return Err(invalid());
    }
    let contract = build_fork_restrictions_summary(config);
    let render = |task: &str, restrictions: Option<&str>| {
        agent::render_fork_boundary_message_with_restrictions(
            agent_path,
            id,
            &config.role.name,
            task,
            restrictions,
        )
    };
    let first = original
        .iter()
        .enumerate()
        .find_map(|(idx, item)| match item {
            ConversationItem::AgentMessage(m) if m.recipient_session_id == id => Some((idx, m)),
            _ => None,
        });
    if let Some(table) = surface.origins.as_ref().filter(|t| !t.legacy()) {
        if !table.matches_boundary(id, stable_prefix_len(&original[..row]), raw) {
            return Err(invalid());
        }
        // A stricter current host may further limit a saved role.
        if let Some((_, msg)) = first {
            let projected = render(&msg.body, contract.as_deref());
            if raw
                .split_once("\n         - Execution restrictions:")
                .map(|x| x.0)
                == projected
                    .split_once("\n         - Execution restrictions:")
                    .map(|x| x.0)
            {
                return Ok((raw.clone(), projected));
            }
        }
        // Compaction can remove the original followup. Keep the authenticated
        // task preview intact and project only the host restrictions, never
        // restore a saved host's capability from the archived reminder.
        let marker = "\n         - Execution restrictions: ";
        let template = render("", contract.as_deref());
        let (_, suffix) = template.rsplit_once(marker).ok_or_else(invalid)?;
        let (prefix, _) = raw
            .rsplit_once("\n\nNote: Inherited tool calls")
            .ok_or_else(invalid)?;
        let prefix = prefix.rsplit_once(marker).map_or(prefix, |(head, _)| head);
        return Ok((raw.clone(), format!("{prefix}{marker}{suffix}")));
    }
    let (index, msg) = first.ok_or_else(invalid)?;
    if index != row + 1
        || msg.recipient_path != agent_path
        || msg.kind != protocol::AgentMessageKind::Followup
        || *raw != render(&msg.body, legacy_restrictions(config).as_deref())
    {
        return Err(invalid());
    }
    Ok((raw.clone(), render(&msg.body, contract.as_deref())))
}

fn legacy_restrictions(config: &ChildSessionConfig) -> Option<String> {
    let mut parts = Vec::new();
    match &config.effective_tool_scope {
        ToolScope::All => {
            parts.push(
                "ask_user is unavailable; otherwise parent-permitted tools apply".to_string(),
            );
        }
        ToolScope::AllowSet(set) => {
            let list: Vec<&str> = set.iter().map(String::as_str).collect();
            parts.push(format!(
                "allowed tools restricted to [{}]; ask_user and all other tools are disallowed",
                list.join(", ")
            ));
        }
        ToolScope::Exclude(set) => {
            let list: Vec<&str> = set.iter().map(String::as_str).collect();
            parts.push(format!("disallowed tools: [{}]", list.join(", ")));
        }
    }
    if !config.reload_spec.can_delegate {
        parts.push("subagent delegation disabled (can_delegate=false)".to_string());
    }
    if !config.can_background_bash {
        parts.push("background bash disabled".to_string());
    }
    if let Some(ref output) = config.role.output {
        parts.push(format!(
            "required JSON output schema: {} (return only the JSON value)",
            output.render_summary()
        ));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("; "))
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn build_child_initial_items(
    child_system_prompt: String,
    child_env_context: String,
    agent_path: &str,
    child_session_id: &str,
    role_name: &str,
    initial_task: &str,
    fork_turns: ForkTurns,
    parent_items: &[ConversationItem],
    parent_is_mid_turn: bool,
) -> Result<Vec<ConversationItem>, SubagentError> {
    build_child_initial_items_with_rows(
        child_system_prompt,
        child_env_context,
        agent_path,
        child_session_id,
        role_name,
        initial_task,
        fork_turns,
        parent_items,
        &BTreeSet::new(),
        parent_is_mid_turn,
        None,
    )
    .map(|(items, _)| items)
}

pub(crate) type ForkedHistoryItems = (Vec<ConversationItem>, Vec<(usize, usize)>);

pub(crate) fn omit_replayed_task_messages(items: &mut [ConversationItem]) {
    const OMITTED: &str = "[task omitted at the fork boundary]";
    for item in items {
        let ConversationItem::Assistant(assistant) = item else {
            continue;
        };
        for call in &mut assistant.tool_calls {
            let deferred_spawn = call.name == "tool_call"
                && tools::resolve_persisted_tool_call(call, None).0 == "spawn_agent";
            if call.name != "spawn_agent" && !deferred_spawn {
                continue;
            }
            let mut args = serde_json::from_str::<serde_json::Value>(&call.arguments)
                .ok()
                .or_else(|| {
                    protocol::repaired_tool_arguments(&call.arguments).and_then(|repaired| {
                        serde_json::from_str::<serde_json::Value>(&repaired).ok()
                    })
                })
                .unwrap_or_else(|| serde_json::json!({}));
            let task_args = if deferred_spawn {
                args.get_mut("arguments")
                    .and_then(serde_json::Value::as_object_mut)
            } else {
                args.as_object_mut()
            };
            if let Some(task_args) = task_args {
                task_args.insert("message".into(), OMITTED.into());
                call.arguments = args.to_string();
            } else {
                call.arguments = "{}".into();
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_child_initial_items_with_rows(
    child_system_prompt: String,
    child_env_context: String,
    agent_path: &str,
    child_session_id: &str,
    role_name: &str,
    initial_task: &str,
    fork_turns: ForkTurns,
    parent_items: &[ConversationItem],
    excluded_prompt_indexes: &BTreeSet<u64>,
    parent_is_mid_turn: bool,
    execution_restrictions: Option<&str>,
) -> Result<ForkedHistoryItems, SubagentError> {
    let mut items = vec![
        ConversationItem::system(child_system_prompt),
        ConversationItem::user(child_env_context),
    ];

    let mut copied = Vec::new();
    if fork_turns == ForkTurns::None {
        return Ok((items, copied));
    }

    // Use the parent's visibility filter without renumbering rows needed for
    // file-read proof and tool-result bindings.
    for parent_row in
        protocol::RequestBuilder::selected_indices(parent_items, excluded_prompt_indexes)
    {
        let item = &parent_items[parent_row];
        match item {
            ConversationItem::System(_)
            | ConversationItem::SessionMeta(_)
            | ConversationItem::Route(_) => continue,
            ConversationItem::User(_) if item.is_environment_context() => continue,
            ConversationItem::User(user) => {
                let mut cloned = user.clone();
                cloned.prompt_index = None;
                items.push(ConversationItem::User(cloned));
            }
            other => items.push(other.clone()),
        }
        copied.push((parent_row, items.len() - 1));
    }

    if parent_is_mid_turn {
        items.push(ConversationItem::TurnAborted(TurnAbortedItem {
            reason: "fork_boundary".to_string(),
        }));
    }

    let boundary = agent::render_fork_boundary_message_with_restrictions(
        agent_path,
        child_session_id,
        role_name,
        initial_task,
        execution_restrictions,
    );
    items.push(ConversationItem::system_reminder(boundary));

    Ok((items, copied))
}

pub fn items_have_path_images(items: &[ConversationItem]) -> bool {
    items.iter().any(|item| match item {
        ConversationItem::User(user) => user
            .images
            .iter()
            .any(|img| matches!(img, ImageRef::Path { .. })),
        ConversationItem::ToolResult(tool) => tool
            .images
            .iter()
            .any(|img| matches!(img, ImageRef::Path { .. })),
        _ => false,
    })
}

#[cfg(test)]
pub fn copy_inherited_images_nofollow(
    items: &mut [ConversationItem],
    parent_session_path: &Path,
    child_images_dir: &Path,
) -> Result<(), SubagentError> {
    let mut allowed_roots = Vec::new();
    if let Some(parent_dir) = parent_session_path.parent() {
        if !parent_dir.as_os_str().is_empty() {
            allowed_roots.push(parent_dir.to_path_buf());
        }
    }
    copy_inherited_images_nofollow_with_roots(
        items,
        parent_session_path,
        &allowed_roots,
        child_images_dir,
    )
}

pub fn copy_inherited_images_nofollow_with_roots(
    items: &mut [ConversationItem],
    parent_session_path: &Path,
    allowed_roots: &[PathBuf],
    child_images_dir: &Path,
) -> Result<(), SubagentError> {
    if !items_have_path_images(items) {
        return Ok(());
    }

    ensure_private_real_dir(child_images_dir)?;

    let mut copied: HashMap<PathBuf, PathBuf> = HashMap::new();
    let mut used_names: HashSet<String> = HashSet::new();

    for item in items {
        let images = match item {
            ConversationItem::User(user) => &mut user.images,
            ConversationItem::ToolResult(tool) => &mut tool.images,
            _ => continue,
        };
        for image in images.iter_mut() {
            let ImageRef::Path { path } = image else {
                continue;
            };
            let src = resolve_source_image_path(Path::new(path.as_str()), parent_session_path);
            let dst = if let Some(existing) = copied.get(&src) {
                existing.clone()
            } else {
                let file_name = src
                    .file_name()
                    .and_then(|name| name.to_str())
                    .filter(|name| !name.is_empty() && *name != "." && *name != "..")
                    .ok_or_else(|| {
                        SubagentError::Persistence(format!(
                            "invalid inherited image file name: {}",
                            src.display()
                        ))
                    })?;
                let target_name = allocate_unique_filename(file_name, &mut used_names);
                let dst = child_images_dir.join(target_name);
                copy_image_file_nofollow(&src, allowed_roots, child_images_dir, &dst)?;
                copied.insert(src, dst.clone());
                dst
            };
            *path = dst.to_string_lossy().into_owned();
        }
    }

    Ok(())
}

fn resolve_source_image_path(src: &Path, parent_session_path: &Path) -> PathBuf {
    if src.is_absolute() {
        src.to_path_buf()
    } else if let Some(parent) = parent_session_path.parent() {
        parent.join(src)
    } else {
        src.to_path_buf()
    }
}

fn allocate_unique_filename(base: &str, used: &mut HashSet<String>) -> String {
    if used.insert(base.to_string()) {
        return base.to_string();
    }
    let mut counter = 1usize;
    loop {
        let candidate = format!("{counter}-{base}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        counter += 1;
    }
}

fn ensure_private_real_dir(dir: &Path) -> Result<(), SubagentError> {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(SubagentError::Persistence(format!(
                    "image directory is a symlink or not a directory: {}",
                    dir.display()
                )));
            }
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                std::fs::DirBuilder::new()
                    .mode(0o700)
                    .create(dir)
                    .map_err(|e| {
                        SubagentError::Persistence(format!(
                            "cannot create child image directory {}: {e}",
                            dir.display()
                        ))
                    })?;
            }
            #[cfg(not(unix))]
            {
                std::fs::create_dir(dir).map_err(|e| {
                    SubagentError::Persistence(format!(
                        "cannot create child image directory {}: {e}",
                        dir.display()
                    ))
                })?;
            }
            let meta = std::fs::symlink_metadata(dir).map_err(|e| {
                SubagentError::Persistence(format!(
                    "cannot stat child image directory {}: {e}",
                    dir.display()
                ))
            })?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(SubagentError::Persistence(format!(
                    "image directory is a symlink or not a directory: {}",
                    dir.display()
                )));
            }
            Ok(())
        }
        Err(err) => Err(SubagentError::Persistence(format!(
            "cannot stat child image directory {}: {err}",
            dir.display()
        ))),
    }
}

fn copy_image_file_nofollow(
    src: &Path,
    allowed_roots: &[PathBuf],
    child_images_dir: &Path,
    dst: &Path,
) -> Result<(), SubagentError> {
    let mut bytes_opt = None;
    for root in allowed_roots {
        match tools::read_regular_bounded_nofollow(root, src, protocol::MAX_RAW_IMAGE_BYTES) {
            Ok(tools::BoundedRegularRead::Bytes(bytes)) => {
                bytes_opt = Some(bytes);
                break;
            }
            Ok(tools::BoundedRegularRead::NotUnderRoot) => continue,
            Ok(tools::BoundedRegularRead::NotRegularFile) => {
                return Err(SubagentError::Persistence(format!(
                    "inherited image is not a regular file: {}",
                    src.display()
                )));
            }
            Ok(tools::BoundedRegularRead::TooLarge { limit }) => {
                return Err(SubagentError::Persistence(format!(
                    "inherited image exceeds maximum size ({limit} bytes): {}",
                    src.display()
                )));
            }
            Err(err) => {
                return Err(SubagentError::Persistence(format!(
                    "failed to read inherited image {}: {err}",
                    src.display()
                )));
            }
        }
    }
    let Some(bytes) = bytes_opt else {
        return Err(SubagentError::Persistence(format!(
            "inherited image path is outside trusted roots: {}",
            src.display()
        )));
    };
    tools::write_nofollow_with_mode(child_images_dir, dst, &bytes, Some(0o600)).map_err(|err| {
        SubagentError::Persistence(format!(
            "cannot write inherited image {}: {err}",
            dst.display()
        ))
    })
}

#[allow(clippy::too_many_arguments)]
pub fn preflight_child_request(
    initial_items: &[ConversationItem],
    fork_turns: ForkTurns,
    route: &RouteSnapshot,
    thinking_level: Option<ThinkingLevel>,
    tool_defs: &[ToolSpec],
    agent_path: &str,
    child_session_id: &str,
    parent_session_id: &str,
    parent_path: &str,
    initial_task: &str,
) -> Result<PreflightBudgetReport, SubagentError> {
    let provider_scope = sampler::derive_provider_scope(
        route.endpoint.api_backend,
        None,
        route.model_id.clone(),
        &route.endpoint.base_url,
    )
    .map_err(|err| SubagentError::InvalidArguments(err.to_string()))?;

    let followup_placeholder = ConversationItem::AgentMessage(AgentMessageItem {
        notice_seq: u64::MAX,
        message_id: "preflight-followup".to_string(),
        sender_session_id: parent_session_id.to_string(),
        sender_path: parent_path.to_string(),
        recipient_session_id: child_session_id.to_string(),
        recipient_path: agent_path.to_string(),
        kind: AgentMessageKind::Followup,
        turn_id: Some("preflight-turn".to_string()),
        status: None,
        body: initial_task.to_string(),
        background_tasks: None,
        truncated: false,
    });

    // 1. Validate structural encoding of the full staged candidate request.
    let mut staged_items = initial_items.to_vec();
    staged_items.push(followup_placeholder.clone());
    chat::fill_missing_tool_results(&mut staged_items);
    let filtered_full =
        protocol::filter_images_for_model(&staged_items, route.endpoint.accepts_images);
    let full_budget_req = ConversationRequest::new(
        provider_scope.clone(),
        filtered_full.items.clone(),
        tool_defs.to_vec(),
    );
    let full_tokens = estimate_request_token_budget(&full_budget_req).input_tokens();

    let mut dry_run_items = filtered_full.items;
    replace_path_images_with_dry_run_url(&mut dry_run_items);
    let reasoning = reasoning_request_for_route(route, thinking_level);
    let dry_run_req =
        ConversationRequest::new(provider_scope.clone(), dry_run_items, tool_defs.to_vec())
            .with_reasoning(reasoning);
    dry_run_encode(route, &dry_run_req)?;

    // 2. Validate that the minimum non-compactable skeleton fits within the child's context_window.
    let min_envelope_len = match fork_turns {
        ForkTurns::None => 2,
        ForkTurns::All => 3,
    };
    if initial_items.len() < min_envelope_len {
        return Err(SubagentError::InvalidArguments(
            "child initial items missing required system/environment envelope".into(),
        ));
    }
    let mut skeleton_items = vec![initial_items[0].clone(), initial_items[1].clone()];
    if fork_turns == ForkTurns::All {
        let Some(boundary) = initial_items
            .last()
            .filter(|item| chat::is_fork_boundary_reminder(item))
        else {
            return Err(SubagentError::InvalidArguments(
                "child initial items missing required fork_context boundary".into(),
            ));
        };
        skeleton_items.push(boundary.clone());
    }
    skeleton_items.push(followup_placeholder);
    let filtered_skeleton =
        protocol::filter_images_for_model(&skeleton_items, route.endpoint.accepts_images);
    let skeleton_req =
        ConversationRequest::new(provider_scope, filtered_skeleton.items, tool_defs.to_vec());
    let skeleton_tokens = estimate_request_token_budget(&skeleton_req).input_tokens();

    let window = route.endpoint.context_window;
    if window > 0 && skeleton_tokens > window {
        return Err(SubagentError::InvalidArguments(format!(
            "child minimum context skeleton ({skeleton_tokens} tokens) exceeds model '{}' context_window ({window})",
            route.model_id
        )));
    }

    Ok(PreflightBudgetReport {
        skeleton_tokens,
        full_tokens,
        exceeds_full_window: window > 0 && full_tokens > window,
    })
}

fn replace_path_images_with_dry_run_url(items: &mut [ConversationItem]) {
    for item in items {
        let images = match item {
            ConversationItem::User(user) => &mut user.images,
            ConversationItem::ToolResult(tool) => &mut tool.images,
            _ => continue,
        };
        for image in images.iter_mut() {
            if matches!(image, ImageRef::Path { .. }) {
                *image = ImageRef::Url {
                    url: DRY_RUN_TINY_PNG_DATA_URL.to_string(),
                };
            }
        }
    }
}

fn reasoning_request_for_route(
    route: &RouteSnapshot,
    thinking_level: Option<ThinkingLevel>,
) -> ReasoningRequest {
    let Some(level) = thinking_level else {
        return ReasoningRequest::Omit;
    };
    let Some(effort) = route.thinking_map.get(&level).cloned() else {
        return ReasoningRequest::Omit;
    };
    match route.endpoint.api_backend {
        ApiBackend::Messages => {
            if level == ThinkingLevel::Off {
                ReasoningRequest::MessagesDisabled
            } else {
                ReasoningRequest::MessagesAdaptive { effort }
            }
        }
        ApiBackend::ChatCompletions | ApiBackend::Responses => ReasoningRequest::Effort(effort),
    }
}

fn dry_run_encode(route: &RouteSnapshot, req: &ConversationRequest) -> Result<(), SubagentError> {
    let max_tokens = Some(route.endpoint.max_completion_tokens);
    let encoded = match route.endpoint.api_backend {
        ApiBackend::ChatCompletions => {
            protocol::conversation::chat_completions::encode_chat_completions_with_options(
                req,
                max_tokens,
                route.endpoint.include_stream_options,
            )
        }
        ApiBackend::Responses => {
            protocol::conversation::responses::encode_responses_with_options(req, max_tokens)
        }
        ApiBackend::Messages => {
            protocol::conversation::messages::encode_messages_with_options(req, max_tokens)
        }
    };
    encoded
        .map(|_| ())
        .map_err(|err| SubagentError::InvalidArguments(format!("preflight encode failed: {err}")))
}

#[cfg(test)]
struct DummyAgentControl;

#[cfg(test)]
#[async_trait::async_trait]
impl tools::AgentControl for DummyAgentControl {
    async fn spawn_agent(
        &self,
        _task_name: &str,
        _message: String,
        _agent_type: Option<&str>,
        _fork_turns: Option<ForkTurns>,
        _model: Option<&str>,
        _reasoning_effort: Option<&str>,
        _caller_turn_id: Option<&str>,
        _caller_call_id: &str,
        _cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<tools::AgentSpawnResult, SubagentError> {
        Err(SubagentError::Runtime("preview control".into()))
    }

    async fn send_agent_message(
        &self,
        _target: &str,
        _message: String,
        _mode: tools::AgentMessageMode,
        _caller_turn_id: Option<&str>,
        _caller_call_id: &str,
        _cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<tools::AgentSendResult, SubagentError> {
        Err(SubagentError::Runtime("preview control".into()))
    }

    async fn interrupt_agent(
        &self,
        _target: &str,
        _caller_turn_id: Option<&str>,
        _caller_call_id: &str,
        _cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<tools::AgentInterruptResult, SubagentError> {
        Err(SubagentError::Runtime("preview control".into()))
    }

    async fn list_agents(
        &self,
        _path_prefix: Option<&str>,
    ) -> Result<tools::AgentListResult, SubagentError> {
        Err(SubagentError::Runtime("preview control".into()))
    }

    async fn wait_agent(
        &self,
        _timeout_ms: u64,
        _cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<tools::AgentWaitResult, SubagentError> {
        Err(SubagentError::Runtime("preview control".into()))
    }

    async fn terminate_agent(
        &self,
        _target_path: &str,
    ) -> Result<tools::TreeCleanupReport, SubagentError> {
        Err(SubagentError::Runtime("preview control".into()))
    }

    async fn shutdown_descendants(&self) -> Result<tools::TreeCleanupReport, SubagentError> {
        Err(SubagentError::Runtime("preview control".into()))
    }

    async fn snapshots(&self) -> Result<Vec<tools::AgentSnapshot>, SubagentError> {
        Err(SubagentError::Runtime("preview control".into()))
    }

    fn has_open_agents(&self) -> bool {
        false
    }

    fn read_transcript(&self, _target_path: &str) -> Result<Vec<ConversationItem>, SubagentError> {
        Err(SubagentError::Runtime("preview control".into()))
    }

    async fn list_tree_tasks(&self) -> Result<Vec<tools::TaskRecordSnapshot>, SubagentError> {
        Err(SubagentError::Runtime("preview control".into()))
    }

    async fn read_tree_task_log_page(
        &self,
        _owner_session_id: Option<&str>,
        _task_id: &str,
        _offset: u64,
        _length: usize,
    ) -> Result<tools::TaskLogPage, SubagentError> {
        Err(SubagentError::Runtime("preview control".into()))
    }

    async fn kill_tree_task(
        &self,
        _owner_session_id: Option<&str>,
        _task_id: &str,
    ) -> Result<tools::KillOutcome, SubagentError> {
        Err(SubagentError::Runtime("preview control".into()))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use agent::{AgentRole, RoleCatalog};
    use chat::ChatStateHandle;
    use protocol::{
        AgentMessageDraft, AgentMessageItem, AgentMessageKind, ApiBackend, AuthScheme,
        ConversationItem, ImageRef, RouteItem, SessionMetaItem, ThinkingLevel, ToolCall, ToolSpec,
        TurnAbortedItem, UserItem,
    };
    use sampler::EndpointUpdate;
    use tools::{
        BashEnforcement, ForkTurns, PermissionPolicy, PermissionRule, RuleAction, RuleTool,
        SessionPolicy, SubagentError, ToolScope, AGENT_COORDINATION_TOOLS,
    };

    use super::*;
    use crate::session::RouteSnapshot;

    #[test]
    fn fork_replay_omits_deferred_spawn_messages_but_keeps_tool_ids_and_other_arguments() {
        let mut items = [ConversationItem::assistant(
            "",
            vec![
                ToolCall {
                    id: "delegate".into(),
                    name: "tool_call".into(),
                    arguments: r#"{"name":"spawn_agent","arguments":{"task_name":"review","message":"Inspect the parser tests."}}"#.into(),
                },
                ToolCall {
                    id: "read".into(),
                    name: "tool_call".into(),
                    arguments: r#"{"name":"read_file","arguments":{"file_path":"parser.rs"}}"#.into(),
                },
            ],
        )];
        omit_replayed_task_messages(&mut items);
        let ConversationItem::Assistant(row) = &items[0] else {
            unreachable!()
        };
        assert_eq!(row.tool_calls[0].id, "delegate");
        let args: serde_json::Value = serde_json::from_str(&row.tool_calls[0].arguments).unwrap();
        assert_eq!(args["name"], "spawn_agent");
        assert_eq!(args["arguments"]["task_name"], "review");
        assert_eq!(
            args["arguments"]["message"],
            "[task omitted at the fork boundary]"
        );
        assert!(row.tool_calls[1].arguments.contains("parser.rs"));

        let mut repaired_items = [ConversationItem::assistant(
            "",
            vec![ToolCall {
                id: "repaired".into(),
                name: "tool_call".into(),
                arguments: "{\"name\":\"spawn_agent\",\"arguments\":{\"task_name\":\"review\",\"message\":\"Secret\ntask body.\"}}".into(),
            }],
        )];
        omit_replayed_task_messages(&mut repaired_items);
        let ConversationItem::Assistant(repaired_row) = &repaired_items[0] else {
            unreachable!()
        };
        let repaired_args: serde_json::Value =
            serde_json::from_str(&repaired_row.tool_calls[0].arguments).unwrap();
        assert_eq!(repaired_args["name"], "spawn_agent");
        assert_eq!(repaired_args["arguments"]["task_name"], "review");
        assert_eq!(
            repaired_args["arguments"]["message"],
            "[task omitted at the fork boundary]"
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn test_route(
        route_name: &str,
        model_id: &str,
        backend: ApiBackend,
        reasoning: bool,
        startup_thinking: Option<ThinkingLevel>,
        efforts: &[ThinkingLevel],
        context_window: u64,
        accepts_images: bool,
    ) -> RouteSnapshot {
        let mut thinking_map = BTreeMap::new();
        for &lvl in efforts {
            thinking_map.insert(lvl, lvl.as_str().to_string());
        }
        RouteSnapshot {
            route_name: route_name.to_string(),
            model_id: model_id.to_string(),
            endpoint: EndpointUpdate {
                base_url: "https://test.example/v1".to_string(),
                api_key: None,
                api_backend: backend,
                auth_scheme: AuthScheme::None,
                headers: Vec::new(),
                header_values: Default::default(),
                command_cwd: None,
                query_params: Vec::new(),
                model: model_id.to_string(),
                context_window,
                max_completion_tokens: 1024,
                context_window_overridden: false,
                max_completion_tokens_overridden: false,
                parallel_tool_calls: None,
                parallel_tool_calls_overridden: false,
                model_discovery: false,
                models_url: None,
                models_inherit_request_config: false,
                prompt_cache: Default::default(),
                prompt_cache_overrides: Default::default(),
                include_stream_options: false,
                accepts_images,
            },
            parallel_tool_calls: None,
            reasoning,
            startup_thinking,
            thinking_map,
        }
    }

    #[tokio::test]
    async fn fork_all_places_system_reminder_boundary_retains_unclosed_calls_strips_meta_route_prompt_index_and_copies_images(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let parent_jsonl = dir.path().join("parent-1.jsonl");
        let parent_img_dir = chat::image_dir_for(&parent_jsonl);
        std::fs::create_dir_all(&parent_img_dir).unwrap();
        let img1_path = parent_img_dir.join("img1.png");
        let tiny_png: [u8; 69] = [
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 2, 0, 0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99, 224, 81,
            178, 0, 0, 0, 164, 0, 103, 152, 208, 224, 152, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96,
            130,
        ];
        std::fs::write(&img1_path, tiny_png).unwrap();

        let sub_dir = dir.path().join("subagents").join("parent-1");
        std::fs::create_dir_all(&sub_dir).unwrap();
        let child_id = "0193a2b4-1234-7000-8000-000000000099";
        let child_jsonl = sub_dir.join(format!("{child_id}.jsonl"));
        let child_img_dir = chat::image_dir_for(&child_jsonl);

        let parent_items = vec![
            ConversationItem::system("PARENT-SYSTEM"),
            ConversationItem::user("<environment_context>\nparent-env\n</environment_context>"),
            ConversationItem::SessionMeta(SessionMetaItem {
                title: Some("parent-title".to_string()),
                manual: false,
                creation_source: None,
            }),
            ConversationItem::Route(RouteItem {
                provider: "openai".to_string(),
                model: "gpt-5".to_string(),
                thinking: Some(ThinkingLevel::High),
            }),
            ConversationItem::AgentMessage(AgentMessageItem {
                notice_seq: 7,
                message_id: "prior-msg-1".to_string(),
                sender_session_id: "other".to_string(),
                sender_path: "/root/other".to_string(),
                recipient_session_id: "parent-1".to_string(),
                recipient_path: "/root".to_string(),
                kind: AgentMessageKind::Message,
                turn_id: None,
                status: None,
                body: "prior note".to_string(),
                background_tasks: None,
                truncated: false,
            }),
            ConversationItem::User(UserItem {
                content: "inspect this image".to_string(),
                images: vec![ImageRef::path(img1_path.to_string_lossy().into_owned())],
                prompt_index: Some(1),
                skill_invocation: None,
                created_at: None,
                interjection: false,
                client_message: None,
                user_authored_text: None,
            }),
            ConversationItem::assistant(
                "",
                vec![
                    ToolCall {
                        id: "c_read".to_string(),
                        name: "read_file".to_string(),
                        arguments: "{\"path\":\"README.md\"}".to_string(),
                    },
                    ToolCall {
                        id: "c_spawn".to_string(),
                        name: "spawn_agent".to_string(),
                        arguments: "{\"task_name\":\"build\",\"message\":\"go\"}".to_string(),
                    },
                ],
            ),
        ];

        let mut initial_items = build_child_initial_items(
            "CHILD-SYSTEM".to_string(),
            "<environment_context>\nchild-env\n</environment_context>".to_string(),
            "/root/build",
            child_id,
            "default",
            "investigate failure",
            ForkTurns::All,
            &parent_items,
            true,
        )
        .unwrap();

        copy_inherited_images_nofollow(&mut initial_items, &parent_jsonl, &child_img_dir).unwrap();

        assert_eq!(initial_items[0], ConversationItem::system("CHILD-SYSTEM"));
        assert_eq!(
            initial_items[1],
            ConversationItem::user("<environment_context>\nchild-env\n</environment_context>")
        );
        // Stripped items: parent System, parent env User, SessionMeta, Route.
        assert!(!initial_items.iter().any(
            |item| matches!(item, ConversationItem::System(s) if s.content == "PARENT-SYSTEM")
        ));
        assert!(!initial_items.iter().any(
            |item| matches!(item, ConversationItem::User(u) if u.content.contains("parent-env"))
        ));
        assert!(!initial_items
            .iter()
            .any(|item| matches!(item, ConversationItem::SessionMeta(_))));
        assert!(!initial_items
            .iter()
            .any(|item| matches!(item, ConversationItem::Route(_))));

        // Inherited User has prompt_index == None and image path rewritten to child.jsonl.images/.
        let inherited_user = initial_items
            .iter()
            .find_map(|item| match item {
                ConversationItem::User(u) if u.content == "inspect this image" => Some(u),
                _ => None,
            })
            .expect("inherited user item present");
        assert_eq!(inherited_user.prompt_index, None);
        assert_eq!(inherited_user.images.len(), 1);
        let ImageRef::Path { path: copied_path } = &inherited_user.images[0] else {
            panic!("expected ImageRef::Path");
        };
        let copied_pb = PathBuf::from(copied_path);
        assert_eq!(copied_pb.parent(), Some(child_img_dir.as_path()));
        assert_eq!(std::fs::read(&copied_pb).unwrap(), tiny_png);

        // Trailing items: TurnAborted("fork_boundary") after Assistant([c_read, c_spawn]), followed by <fork_context> SystemReminder at the end.
        let len = initial_items.len();
        assert!(matches!(
            &initial_items[len - 3],
            ConversationItem::Assistant(a) if a.tool_calls.len() == 2
        ));
        assert_eq!(
            initial_items[len - 2],
            ConversationItem::TurnAborted(TurnAbortedItem {
                reason: "fork_boundary".to_string(),
            })
        );
        match &initial_items[len - 1] {
            ConversationItem::SystemReminder(rem) => {
                assert!(rem.content.starts_with("<fork_context"));
                assert!(rem.content.contains(
                    "Inherited parent conversation history ends at this spawn point; everything after this block belongs to this child session."
                ));
                assert!(rem.content.contains(child_id));
                assert!(rem.content.contains("/root/build"));
                assert!(rem.content.contains("default"));
                assert!(rem.content.contains("investigate failure"));
            }
            other => panic!("expected SystemReminder at [len - 1], got {other:?}"),
        }
        // No initial Followup baked in.
        assert!(!initial_items.iter().any(|item| matches!(
            item,
            ConversationItem::AgentMessage(m) if m.kind == AgentMessageKind::Followup
        )));

        // Subsequent spawn_forked + append_agent_message assigns strictly monotonic high_water + 1 (= 8).
        let chat = ChatStateHandle::spawn_forked(child_jsonl.clone(), initial_items.clone())
            .await
            .unwrap();
        let receipt = chat
            .append_agent_message(AgentMessageDraft {
                message_id: "followup-1".to_string(),
                sender_session_id: "parent-1".to_string(),
                sender_path: "/root".to_string(),
                recipient_session_id: child_id.to_string(),
                recipient_path: "/root/build".to_string(),
                kind: AgentMessageKind::Followup,
                turn_id: Some("turn-1".to_string()),
                status: None,
                body: "investigate failure".to_string(),
                background_tasks: None,
                truncated: false,
            })
            .await
            .unwrap();
        assert_eq!(receipt.notice_seq, 8);
        drop(chat);

        // Symlinked image fails with Err without fallback to empty.
        #[cfg(unix)]
        {
            let secret = dir.path().join("secret.png");
            std::fs::write(&secret, b"secret").unwrap();
            let symlink_img = parent_img_dir.join("evil-link.png");
            std::os::unix::fs::symlink(&secret, &symlink_img).unwrap();
            let mut bad_items = vec![ConversationItem::User(UserItem {
                content: "bad".to_string(),
                images: vec![ImageRef::path(symlink_img.to_string_lossy().into_owned())],
                prompt_index: None,
                skill_invocation: None,
                created_at: None,
                interjection: false,
                client_message: None,
                user_authored_text: None,
            })];
            let err = copy_inherited_images_nofollow(&mut bad_items, &parent_jsonl, &child_img_dir)
                .unwrap_err();
            assert!(matches!(err, SubagentError::Persistence(_)));
        }
    }

    #[test]
    fn role_tool_scope_strips_coordination_when_can_delegate_false_tightens_policy_and_enforces_model_effort_precedence(
    ) {
        let leaf_none_tools = AgentRole {
            name: "leaf".to_string(),
            description: "Leaf role".to_string(),
            instructions: String::new(),
            allowed_tools: None,
            default_model: None,
            default_reasoning_effort: None,
            can_delegate: false,
            can_background_bash: true,
            ..Default::default()
        };
        let leaf_scope = resolve_child_tool_scope(&ToolScope::All, &leaf_none_tools);
        for coord_tool in AGENT_COORDINATION_TOOLS {
            assert!(
                !leaf_scope.allows(coord_tool),
                "{coord_tool} must be excluded when can_delegate=false"
            );
        }
        assert!(leaf_scope.allows("read_file"));
        assert!(leaf_scope.allows("bash"));

        // Grandchild intersection keeps ancestor restriction even when grandchild role can_delegate=true.
        let catalog = RoleCatalog::builtin();
        let default_role = catalog.get("default").unwrap();
        let grandchild_scope = resolve_child_tool_scope(&leaf_scope, default_role);
        for coord_tool in AGENT_COORDINATION_TOOLS {
            assert!(
                !grandchild_scope.allows(coord_tool),
                "grandchild must inherit ancestor restriction on {coord_tool}"
            );
        }
        assert!(grandchild_scope.allows("read_file"));
        assert!(grandchild_scope.allows("mcp__server__tool"));

        let reviewer_role = catalog.get("reviewer").unwrap();
        let reviewer_scope = resolve_child_tool_scope(&leaf_scope, reviewer_role);
        assert!(reviewer_scope.allows("read_file"));
        assert!(!reviewer_scope.allows("mcp__server__tool"));

        // Unknown agent_type -> Err(InvalidArguments).
        assert!(matches!(
            resolve_role(&catalog, Some("does_not_exist")),
            Err(SubagentError::InvalidArguments(_))
        ));

        // Model & reasoning_effort precedence.
        let parent_route = test_route(
            "openai",
            "gpt-5",
            ApiBackend::Responses,
            true,
            Some(ThinkingLevel::Medium),
            &[
                ThinkingLevel::Low,
                ThinkingLevel::Medium,
                ThinkingLevel::High,
            ],
            128_000,
            true,
        );
        let non_reasoning_route = test_route(
            "fast",
            "fast-plain",
            ApiBackend::ChatCompletions,
            false,
            None,
            &[],
            64_000,
            false,
        );
        let limited_reasoning_route = test_route(
            "mini",
            "mini-reason",
            ApiBackend::Messages,
            true,
            Some(ThinkingLevel::Low),
            &[ThinkingLevel::Low, ThinkingLevel::Medium],
            64_000,
            false,
        );
        let routes = vec![
            parent_route.clone(),
            non_reasoning_route.clone(),
            limited_reasoning_route.clone(),
        ];

        let role_with_defaults = AgentRole {
            name: "specialist".to_string(),
            description: "Specialist".to_string(),
            instructions: String::new(),
            allowed_tools: None,
            default_model: Some("mini-reason".to_string()),
            default_reasoning_effort: Some(ThinkingLevel::Low),
            can_delegate: true,
            can_background_bash: true,
            ..Default::default()
        };

        // ForkTurns::All inherits parent route & thinking level; explicit model (including "inherit" or blank) is rejected.
        let (r_all, e_all) = resolve_child_route_and_effort(
            &parent_route,
            Some(ThinkingLevel::High),
            &routes,
            &role_with_defaults,
            ForkTurns::All,
            None,
            None,
            ThinkingLevel::Medium,
        )
        .unwrap();
        assert_eq!(r_all.model_id, "gpt-5");
        assert_eq!(e_all, Some(ThinkingLevel::High));
        for rejected in ["fast-plain", "inherit", "", "   "] {
            let err = resolve_child_route_and_effort(
                &parent_route,
                Some(ThinkingLevel::High),
                &routes,
                &role_with_defaults,
                ForkTurns::All,
                Some(rejected),
                None,
                ThinkingLevel::Medium,
            )
            .unwrap_err();
            assert!(
                matches!(err, SubagentError::InvalidArguments(_)),
                "expected InvalidArguments for fork_turns=All with model={rejected:?}"
            );
        }

        // A fresh context honors the configured role model.
        let (r_none, e_none) = resolve_child_route_and_effort(
            &parent_route,
            Some(ThinkingLevel::High),
            &routes,
            &role_with_defaults,
            ForkTurns::None,
            None,
            None,
            ThinkingLevel::Medium,
        )
        .unwrap();
        assert_eq!(r_none.model_id, "mini-reason");
        assert_eq!(e_none, Some(ThinkingLevel::Low));

        // A resolved grade never overrides a pinned role.
        let (r_pinned, e_pinned) = resolve_child_route_and_effort(
            &parent_route,
            Some(ThinkingLevel::High),
            &routes,
            &role_with_defaults,
            ForkTurns::None,
            Some("fast-plain"),
            None,
            ThinkingLevel::Medium,
        )
        .unwrap();
        assert_eq!(r_pinned.model_id, "mini-reason");
        assert_eq!(e_pinned, Some(ThinkingLevel::Low));

        // Overriding model under ForkTurns::None to a different-effort route while omitting reasoning_effort resolves cleanly via target default / clamp.
        let (r_diff, e_diff) = resolve_child_route_and_effort(
            &parent_route,
            Some(ThinkingLevel::High),
            &routes,
            default_role,
            ForkTurns::None,
            Some("mini-reason"),
            None,
            ThinkingLevel::Medium,
        )
        .unwrap();
        assert_eq!(r_diff.model_id, "mini-reason");
        assert!(matches!(
            e_diff,
            Some(ThinkingLevel::Low | ThinkingLevel::Medium)
        ));

        // Explicitly requesting unsupported reasoning_effort -> Err(InvalidArguments).
        let err_non_reason = resolve_child_route_and_effort(
            &parent_route,
            Some(ThinkingLevel::High),
            &routes,
            default_role,
            ForkTurns::None,
            Some("fast-plain"),
            Some("high"),
            ThinkingLevel::Medium,
        )
        .unwrap_err();
        assert!(matches!(err_non_reason, SubagentError::InvalidArguments(_)));

        let err_unsupported_effort = resolve_child_route_and_effort(
            &parent_route,
            Some(ThinkingLevel::High),
            &routes,
            default_role,
            ForkTurns::None,
            Some("mini-reason"),
            Some("high"),
            ThinkingLevel::Medium,
        )
        .unwrap_err();
        assert!(matches!(
            err_unsupported_effort,
            SubagentError::InvalidArguments(_)
        ));

        // Legacy inherit selects the parent only when the role has no fixed model.
        let mut inherit_role = role_with_defaults.clone();
        inherit_role.default_model = Some("INHERIT".to_string());
        let (r_role_inherit, _) = resolve_child_route_and_effort(
            &parent_route,
            Some(ThinkingLevel::High),
            &routes,
            &inherit_role,
            ForkTurns::None,
            None,
            None,
            ThinkingLevel::Medium,
        )
        .unwrap();
        assert_eq!(r_role_inherit.model_id, "gpt-5");

        let (r_explicit_inherit, _) = resolve_child_route_and_effort(
            &parent_route,
            Some(ThinkingLevel::High),
            &routes,
            &role_with_defaults,
            ForkTurns::None,
            Some("inherit"),
            None,
            ThinkingLevel::Medium,
        )
        .unwrap();
        assert_eq!(r_explicit_inherit.model_id, "mini-reason");

        // Unknown fixed role model falls back to parent model with RoleModelFallback,
        // while an unknown explicit model fails loudly.
        let missing_role = AgentRole {
            name: "missing_model_role".to_string(),
            description: "Role with unavailable fixed model".to_string(),
            default_model: Some("nonexistent-model".to_string()),
            ..Default::default()
        };
        let resolved_fb = resolve_child_route_detailed(
            &parent_route,
            Some(ThinkingLevel::High),
            &routes,
            &missing_role,
            ForkTurns::None,
            None,
            None,
            ThinkingLevel::Medium,
        )
        .unwrap();
        assert_eq!(resolved_fb.route.model_id, parent_route.model_id);
        assert_eq!(resolved_fb.thinking_level, Some(ThinkingLevel::High));
        assert!(!resolved_fb.from_catalog);
        assert_eq!(
            resolved_fb.role_model_fallback,
            Some(RoleModelFallback {
                role_name: "missing_model_role".to_string(),
                requested_model: "nonexistent-model".to_string(),
                fallback_model: crate::subagents::model::route_token(&parent_route),
                fell_back_to_parent: true,
                inherited_parent_history: false,
            })
        );
        let fallback_grade_fb = resolve_child_route_with_fallback(
            &parent_route,
            Some(ThinkingLevel::High),
            &routes,
            &missing_role,
            ForkTurns::None,
            None,
            Some("mini-reason"),
            None,
            ThinkingLevel::Medium,
        )
        .unwrap();
        assert_eq!(fallback_grade_fb.route.model_id, "mini-reason");
        assert!(fallback_grade_fb.from_catalog);
        assert_eq!(
            fallback_grade_fb.role_model_fallback,
            Some(RoleModelFallback {
                role_name: "missing_model_role".to_string(),
                requested_model: "nonexistent-model".to_string(),
                fallback_model: "mini/mini-reason".to_string(),
                fell_back_to_parent: false,
                inherited_parent_history: false,
            })
        );
        let explicit_missing = resolve_child_route_detailed(
            &parent_route,
            Some(ThinkingLevel::High),
            &routes,
            default_role,
            ForkTurns::None,
            Some("nonexistent-model"),
            None,
            ThinkingLevel::Medium,
        )
        .err()
        .unwrap();
        assert!(matches!(
            explicit_missing,
            SubagentError::InvalidArguments(msg) if msg.contains("unknown model")
        ));

        // Ambiguous bare model prefers parent provider, otherwise errors with candidates.
        let mut alt_provider_parent = parent_route.clone();
        alt_provider_parent.route_name = "anthropic".to_string();
        let openai_shared = test_route(
            "openai",
            "shared-m",
            ApiBackend::ChatCompletions,
            true,
            None,
            &[ThinkingLevel::Medium],
            64_000,
            false,
        );
        let mut anthropic_shared = openai_shared.clone();
        anthropic_shared.route_name = "anthropic".to_string();
        let mut azure_shared = openai_shared.clone();
        azure_shared.route_name = "azure".to_string();
        let shared_routes = [openai_shared.clone(), anthropic_shared];
        let shared_role = AgentRole {
            name: "shared_role".to_string(),
            description: "Shared bare model".to_string(),
            default_model: Some("shared-m".to_string()),
            ..Default::default()
        };
        let preferred = resolve_child_route_detailed(
            &alt_provider_parent,
            Some(ThinkingLevel::Medium),
            &shared_routes,
            &shared_role,
            ForkTurns::None,
            None,
            None,
            ThinkingLevel::Medium,
        )
        .unwrap();
        assert_eq!(preferred.route.route_name, "anthropic");
        assert!(preferred.role_model_fallback.is_none());

        let foreign_routes = [openai_shared, azure_shared];
        let ambiguous_err = resolve_child_route_detailed(
            &alt_provider_parent,
            Some(ThinkingLevel::Medium),
            &foreign_routes,
            &shared_role,
            ForkTurns::None,
            None,
            None,
            ThinkingLevel::Medium,
        )
        .err()
        .unwrap();
        assert!(matches!(
            ambiguous_err,
            SubagentError::InvalidArguments(msg)
                if msg.contains("ambiguous model 'shared-m'")
                    && msg.contains("openai/shared-m")
                    && msg.contains("azure/shared-m")
        ));

        // tighten_session_policy verification.
        let tmp = tempfile::tempdir().unwrap();
        let root_a = tmp.path().join("workspace");
        let root_b = root_a.join("sub");
        std::fs::create_dir_all(&root_b).unwrap();

        let saved = SessionPolicy {
            policy: PermissionPolicy::compile(&[PermissionRule {
                tool: RuleTool::Bash,
                pattern: Some("ls*".to_string()),
                action: RuleAction::Ask,
            }])
            .unwrap(),
            writable_roots: vec![root_a.clone()],
            enforce_workspace_boundary: false,
            bash_enforcement: BashEnforcement::Unrestricted,
            sandbox_available: true,
        };
        let live_root = SessionPolicy {
            policy: PermissionPolicy::compile(&[
                PermissionRule {
                    tool: RuleTool::Bash,
                    pattern: Some("ls*".to_string()),
                    action: RuleAction::Allow, // Looser Allow must be ignored!
                },
                PermissionRule {
                    tool: RuleTool::Bash,
                    pattern: Some("rm*".to_string()),
                    action: RuleAction::Deny, // Stricter Deny must be merged!
                },
            ])
            .unwrap(),
            writable_roots: vec![root_b.clone()],
            enforce_workspace_boundary: true,
            bash_enforcement: BashEnforcement::RequireSandbox,
            sandbox_available: false,
        };

        let tightened = tighten_session_policy(&saved, &live_root);
        assert_eq!(tightened.bash_enforcement, BashEnforcement::RequireSandbox);
        assert!(!tightened.sandbox_available);
        assert!(tightened.enforce_workspace_boundary);
        assert_eq!(
            tightened.writable_roots,
            vec![std::fs::canonicalize(&root_b).unwrap()]
        );
        // Deny from live_root applies, while Allow from live_root does NOT loosen saved Ask!
        let ls_verdict = tightened
            .policy
            .evaluate(&tools::ToolAccess::Bash("ls -la".to_string()), &root_b);
        assert!(matches!(ls_verdict, Some(tools::PolicyVerdict::Ask(_))));
        let rm_verdict = tightened
            .policy
            .evaluate(&tools::ToolAccess::Bash("rm -rf /".to_string()), &root_b);
        assert!(matches!(rm_verdict, Some(tools::PolicyVerdict::Deny(_))));
        assert_eq!(tightened.policy.source_rule_layers().len(), 2);
        let rules = tightened.policy.source_rules();
        assert!(rules
            .iter()
            .any(|r| r.action == RuleAction::Deny && r.pattern.as_deref() == Some("rm*")));
        assert!(rules
            .iter()
            .any(|r| r.action == RuleAction::Ask && r.pattern.as_deref() == Some("ls*")));
    }

    #[test]
    fn preflight_rejects_oversized_skeleton_and_accepts_oversized_inherited_history_for_compaction()
    {
        let route_tiny = test_route(
            "openai",
            "tiny-model",
            ApiBackend::ChatCompletions,
            false,
            None,
            &[],
            50, // Too small even for skeleton
            false,
        );
        let route_medium = test_route(
            "openai",
            "medium-model",
            ApiBackend::ChatCompletions,
            false,
            None,
            &[],
            1_000, // Skeleton fits, large inherited history exceeds -> allowed for auto/hard compaction
            false,
        );
        let tool_defs: Vec<ToolSpec> = Vec::new();
        let initial_none = build_child_initial_items(
            "sys".to_string(),
            "<environment_context>env</environment_context>".to_string(),
            "/root/a",
            "sess-1",
            "default",
            "do work",
            ForkTurns::None,
            &[],
            false,
        )
        .unwrap();
        assert_eq!(initial_none.len(), 2);

        let err = preflight_child_request(
            &initial_none,
            ForkTurns::None,
            &route_tiny,
            None,
            &tool_defs,
            "/root/a",
            "sess-1",
            "root-1",
            "/root",
            "do work",
        )
        .unwrap_err();
        assert!(matches!(err, SubagentError::InvalidArguments(_)));

        let large_parent = vec![
            ConversationItem::User(UserItem {
                content: "X".repeat(8_000),
                images: Vec::new(),
                prompt_index: Some(1),
                skill_invocation: None,
                created_at: None,
                interjection: false,
                client_message: None,
                user_authored_text: None,
            }),
            ConversationItem::assistant(
                "",
                vec![ToolCall {
                    id: "c_open".to_string(),
                    name: "read_file".to_string(),
                    arguments: "{}".to_string(),
                }],
            ),
        ];
        let initial_all = build_child_initial_items(
            "sys".to_string(),
            "<environment_context>env</environment_context>".to_string(),
            "/root/a",
            "sess-1",
            "default",
            "do work",
            ForkTurns::All,
            &large_parent,
            true,
        )
        .unwrap();

        let report = preflight_child_request(
            &initial_all,
            ForkTurns::All,
            &route_medium,
            None,
            &tool_defs,
            "/root/a",
            "sess-1",
            "root-1",
            "/root",
            "do work",
        )
        .unwrap();
        assert!(report.skeleton_tokens <= 1_000);
        assert!(report.exceeds_full_window);
    }

    #[test]
    fn role_max_turns_clamps_to_min_of_parent_and_at_least_one() {
        let dir = tempfile::tempdir().unwrap();
        let route = test_route(
            "openai",
            "gpt-5",
            ApiBackend::ChatCompletions,
            false,
            None,
            &[],
            64_000,
            false,
        );
        let mut parent = crate::subagents::config::ChildSessionConfig {
            cwd: dir.path().to_path_buf(),
            prompt_profile: agent::PromptProfile::default(),
            route: route.clone(),
            routes: vec![route.clone()],
            thinking_level: None,
            policy: SessionPolicy::default(),
            mcp_servers: BTreeMap::new(),
            skills: skills::SkillsConfig::default(),
            discovery_roots: skills::DiscoveryRoots::default(),
            auto_compact_threshold_percent: 85,
            max_turns: 50,
            role: crate::subagents::config::default_child_role(),
            effective_tool_scope: ToolScope::All,
            can_background_bash: true,
            service_handoff: false,
            initial_items: None,
            fork_surface: None,
            reload_spec: crate::subagents::config::PersistedChildConfig {
                version: crate::AGENT_RECORD_VERSION,
                cwd: dir.path().to_path_buf(),
                definition: crate::subagents::config::PersistedAgentDefinition::from_prompt_profile(
                    &agent::PromptProfile::default(),
                ),
                policy: crate::subagents::config::PersistedSessionPolicy::from_policy(
                    &SessionPolicy::default(),
                ),
                skills: skills::SkillsConfig::default(),
                discovery_roots: skills::DiscoveryRoots::default(),
                auto_compact_threshold_percent: 85,
                max_turns: 50,
                route: crate::subagents::config::PersistedRouteSettings::from_route(&route, None),
                provider: crate::subagents::config::ConfigRef {
                    source: crate::subagents::config::ConfigSourceRef::Ephemeral,
                    selector: "gpt-5".to_string(),
                    revision: "rev-1".to_string(),
                },
                mcp: BTreeMap::new(),
                credential_refs: Vec::new(),
                role_name: "default".to_string(),
                role_instructions: String::new(),
                effective_tool_scope: ToolScope::All,
                tools_config: tools::ToolsConfig::default(),
                can_delegate: true,
                can_background_bash: true,
                fork_turns: ForkTurns::None,
                output: None,
                fork_surface_path: None,
                wait_bounds: tools::WaitBounds::default(),
                max_resident_subagents: crate::subagents::config::DEFAULT_MAX_RESIDENT_SUBAGENTS,
            },
        };
        let origins = SubagentOrigins::default();

        for (cap, expected) in [(Some(5), 5), (Some(0), 1), (Some(200), 50), (None, 50)] {
            let role = AgentRole {
                name: "capped".into(),
                max_turns: cap,
                ..Default::default()
            };
            let cfg = build_child_config_for_spawn_with_source(
                &parent,
                &origins,
                role,
                ForkTurns::None,
                route.clone(),
                None,
                None,
                false,
                None,
                false,
            );
            assert_eq!(cfg.max_turns, expected, "cap={cap:?}");
            assert_eq!(cfg.reload_spec.max_turns, expected, "cap={cap:?}");
        }
        parent.max_turns = 1;
        let role = AgentRole {
            name: "tight".into(),
            max_turns: Some(10),
            ..Default::default()
        };
        let cfg = build_child_config_for_spawn_with_source(
            &parent,
            &origins,
            role,
            ForkTurns::None,
            route,
            None,
            None,
            false,
            None,
            false,
        );
        assert_eq!(cfg.max_turns, 1);
    }

    #[test]
    fn preview_and_live_builder_match_identically_for_none_and_some_control_slot() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = RoleCatalog::builtin();
        let default_role = catalog.get("default").unwrap().clone();
        let explorer = catalog.get("explorer").unwrap().clone();
        let route = test_route(
            "openai",
            "gpt-5",
            ApiBackend::ChatCompletions,
            false,
            None,
            &[],
            64_000,
            false,
        );
        let parent_cfg = crate::subagents::config::ChildSessionConfig {
            cwd: dir.path().to_path_buf(),
            prompt_profile: agent::PromptProfile::default(),
            route: route.clone(),
            routes: vec![route.clone()],
            thinking_level: None,
            policy: SessionPolicy::default(),
            mcp_servers: BTreeMap::new(),
            skills: skills::SkillsConfig::default(),
            discovery_roots: skills::DiscoveryRoots::default(),
            auto_compact_threshold_percent: 85,
            max_turns: 100,
            role: crate::subagents::config::default_child_role(),
            effective_tool_scope: ToolScope::All,
            can_background_bash: true,
            service_handoff: false,
            initial_items: None,
            fork_surface: None,
            reload_spec: crate::subagents::config::PersistedChildConfig {
                version: crate::AGENT_RECORD_VERSION,
                cwd: dir.path().to_path_buf(),
                definition: crate::subagents::config::PersistedAgentDefinition::from_prompt_profile(
                    &agent::PromptProfile::default(),
                ),
                policy: crate::subagents::config::PersistedSessionPolicy::from_policy(
                    &SessionPolicy::default(),
                ),
                skills: skills::SkillsConfig::default(),
                discovery_roots: skills::DiscoveryRoots::default(),
                auto_compact_threshold_percent: 85,
                max_turns: 100,
                route: crate::subagents::config::PersistedRouteSettings::from_route(&route, None),
                provider: crate::subagents::config::ConfigRef {
                    source: crate::subagents::config::ConfigSourceRef::Ephemeral,
                    selector: "gpt-5".to_string(),
                    revision: "rev-1".to_string(),
                },
                mcp: BTreeMap::new(),
                credential_refs: Vec::new(),
                role_name: "default".to_string(),
                role_instructions: String::new(),
                effective_tool_scope: ToolScope::All,
                tools_config: tools::ToolsConfig::default(),
                can_delegate: true,
                can_background_bash: true,
                fork_turns: ForkTurns::All,
                output: None,
                fork_surface_path: None,
                wait_bounds: tools::WaitBounds::default(),
                max_resident_subagents: crate::subagents::config::DEFAULT_MAX_RESIDENT_SUBAGENTS,
            },
        };

        let worker_cfg = build_child_config_for_spawn(
            &parent_cfg,
            &SubagentOrigins::default(),
            default_role,
            ForkTurns::None,
            route.clone(),
            None,
            None,
        );
        // 1. child_control_slot == None: neither preview nor live advertises/registers coordination tools.
        let (prev_none_sys, prev_none_env, prev_none_defs) =
            preview_child_agent_surface(&worker_cfg, "/root/w", &catalog, None);
        let (live_none_bundle, live_none_bridge) = build_child_tool_bridge_and_prompt(
            &worker_cfg,
            FileOpLock::new(),
            "/root/w",
            &catalog,
            None,
        );
        assert_eq!(prev_none_sys, live_none_bundle.system_prompt);
        assert_eq!(prev_none_env, live_none_bundle.environment_context);
        assert_eq!(prev_none_defs, live_none_bridge.tool_definitions());
        for coord in AGENT_COORDINATION_TOOLS {
            assert!(!prev_none_defs.iter().any(|t| t.name == *coord));
            assert!(!live_none_bundle.system_prompt.contains(coord));
        }

        // 2. child_control_slot == Some(...): both preview and live advertise/register coordination tools.
        let slot: Arc<dyn tools::AgentControl> = Arc::new(DummyAgentControl);
        let (prev_some_sys, prev_some_env, prev_some_defs) =
            preview_child_agent_surface(&worker_cfg, "/root/w", &catalog, Some(Arc::clone(&slot)));
        let (live_some_bundle, live_some_bridge) = build_child_tool_bridge_and_prompt(
            &worker_cfg,
            FileOpLock::new(),
            "/root/w",
            &catalog,
            Some(Arc::clone(&slot)),
        );
        assert_eq!(prev_some_sys, live_some_bundle.system_prompt);
        assert_eq!(prev_some_env, live_some_bundle.environment_context);
        assert_eq!(prev_some_defs, live_some_bridge.tool_definitions());
        for coord in AGENT_COORDINATION_TOOLS {
            assert!(prev_some_defs.iter().any(|t| t.name == *coord));
            assert!(live_some_bundle.system_prompt.contains(coord));
        }

        // 3. can_delegate == false still excludes coordination tools even when slot is Some.
        let explorer_cfg = build_child_config_for_spawn(
            &parent_cfg,
            &SubagentOrigins::default(),
            explorer,
            ForkTurns::None,
            route.clone(),
            None,
            None,
        );
        let (exp_sys, _, exp_defs) = preview_child_agent_surface(
            &explorer_cfg,
            "/root/e",
            &catalog,
            Some(Arc::clone(&slot)),
        );
        for coord in AGENT_COORDINATION_TOOLS {
            assert!(!exp_defs.iter().any(|t| t.name == *coord));
            assert!(!exp_sys.contains(coord));
        }
        assert!(!exp_sys.contains("- Available roles:"), "{exp_sys}");
        assert!(!exp_sys.contains("- Available models:"), "{exp_sys}");
        assert!(!exp_sys.contains("# Multi-Agent Coordination"), "{exp_sys}");

        // 4. default with can_delegate = false omits spawn_agent and role/model catalogs.
        let mut non_delegating_worker = catalog.get("default").unwrap().clone();
        non_delegating_worker.can_delegate = false;
        let nd_worker_cfg = build_child_config_for_spawn(
            &parent_cfg,
            &SubagentOrigins::default(),
            non_delegating_worker,
            ForkTurns::None,
            route.clone(),
            None,
            None,
        );
        let (_, nd_bridge) = build_child_tool_bridge_and_prompt(
            &nd_worker_cfg,
            FileOpLock::new(),
            "/root/nd_w",
            &catalog,
            Some(Arc::clone(&slot)),
        );
        let nd_caps = build_child_capabilities(&nd_worker_cfg, "/root/nd_w", &nd_bridge, &catalog);
        assert!(nd_caps.available_roles.is_empty());
        assert!(nd_caps.available_models.is_empty());

        // 5. Coordinator child with ["send_agent_message", "wait_agent", "list_agents"] (no spawn_agent)
        //    omits role/model catalogs and spawn_agent, while keeping # Multi-Agent Coordination.
        let mut coord_parent_cfg = parent_cfg.clone();
        coord_parent_cfg.effective_tool_scope = ToolScope::AllowSet(BTreeSet::from([
            "read_file".to_string(),
            "send_agent_message".to_string(),
            "wait_agent".to_string(),
            "list_agents".to_string(),
        ]));
        let default_role = catalog.get("default").unwrap().clone();
        let coord_child_cfg = build_child_config_for_spawn(
            &coord_parent_cfg,
            &SubagentOrigins::default(),
            default_role.clone(),
            ForkTurns::None,
            route.clone(),
            None,
            None,
        );
        let (coord_bundle, coord_bridge) = build_child_tool_bridge_and_prompt(
            &coord_child_cfg,
            FileOpLock::new(),
            "/root/coord_child",
            &catalog,
            Some(Arc::clone(&slot)),
        );
        let coord_caps = build_child_capabilities(
            &coord_child_cfg,
            "/root/coord_child",
            &coord_bridge,
            &catalog,
        );
        assert!(coord_caps.available_roles.is_empty());
        assert!(coord_caps.available_models.is_empty());
        assert!(!coord_bundle.system_prompt.contains("- Available roles:"));
        assert!(!coord_bundle.system_prompt.contains("- Available models:"));
        assert!(!coord_bundle.system_prompt.contains("spawn_agent"));
        assert!(!coord_bundle.system_prompt.contains("interrupt_agent"));
        assert!(coord_bundle
            .system_prompt
            .contains("# Multi-Agent Coordination"));
        assert!(coord_bundle
            .system_prompt
            .contains("Target `/root` accepts only `note`"));

        // 6. Child with max_resident_subagents == 0 excludes spawn_agent from bridge & prompt,
        //    keeps remaining coordination tools, and omits catalogs + "at most 0 subagents".
        let mut zero_parent_cfg = parent_cfg.clone();
        zero_parent_cfg.reload_spec.max_resident_subagents = 0;
        let zero_child_cfg = build_child_config_for_spawn(
            &zero_parent_cfg,
            &SubagentOrigins::default(),
            default_role,
            ForkTurns::None,
            route.clone(),
            None,
            None,
        );
        assert!(!zero_child_cfg.effective_tool_scope.allows("spawn_agent"));
        assert!(zero_child_cfg
            .effective_tool_scope
            .allows("send_agent_message"));
        let (zero_bundle, zero_bridge) = build_child_tool_bridge_and_prompt(
            &zero_child_cfg,
            FileOpLock::new(),
            "/root/zero_child",
            &catalog,
            Some(Arc::clone(&slot)),
        );
        let zero_names: BTreeSet<String> = zero_bridge
            .tool_definitions()
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert!(!zero_names.contains("spawn_agent"), "{zero_names:?}");
        for kept in [
            "send_agent_message",
            "wait_agent",
            "interrupt_agent",
            "list_agents",
        ] {
            assert!(zero_names.contains(kept), "missing {kept}: {zero_names:?}");
        }
        let zero_caps =
            build_child_capabilities(&zero_child_cfg, "/root/zero_child", &zero_bridge, &catalog);
        assert!(zero_caps.available_roles.is_empty());
        assert!(zero_caps.available_models.is_empty());
        assert!(!zero_bundle.system_prompt.contains("spawn_agent"));
        assert!(!zero_bundle.system_prompt.contains("at most 0 subagents"));
        assert!(!zero_bundle.system_prompt.contains("- Available roles:"));
        assert!(!zero_bundle.system_prompt.contains("- Available models:"));
        assert!(zero_bundle
            .system_prompt
            .contains("# Multi-Agent Coordination"));

        // 7. Custom role with can_delegate = false and explicit non-spawn coordination tools
        //    registers those tools via effective_tool_scope while excluding spawn_agent and catalogs.
        let non_delegating_coord_role = agent::AgentRole {
            name: "coordinator_only".to_string(),
            description: "Coordinates without spawning".to_string(),
            instructions: String::new(),
            allowed_tools: Some(vec![
                "read_file".to_string(),
                "send_agent_message".to_string(),
                "wait_agent".to_string(),
                "list_agents".to_string(),
            ]),
            default_model: None,
            default_reasoning_effort: None,
            can_delegate: false,
            can_background_bash: false,
            ..Default::default()
        };
        let non_delegating_coord_cfg = build_child_config_for_spawn(
            &parent_cfg,
            &SubagentOrigins::default(),
            non_delegating_coord_role,
            ForkTurns::None,
            route,
            None,
            None,
        );
        assert!(!non_delegating_coord_cfg.reload_spec.can_delegate);
        assert!(!non_delegating_coord_cfg
            .effective_tool_scope
            .allows("spawn_agent"));
        for kept in ["send_agent_message", "wait_agent", "list_agents"] {
            assert!(
                non_delegating_coord_cfg.effective_tool_scope.allows(kept),
                "effective_tool_scope should allow {kept}"
            );
        }
        let (nd_coord_bundle, nd_coord_bridge) = build_child_tool_bridge_and_prompt(
            &non_delegating_coord_cfg,
            FileOpLock::new(),
            "/root/coord_only",
            &catalog,
            Some(slot),
        );
        let nd_coord_names: BTreeSet<String> = nd_coord_bridge
            .tool_definitions()
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert!(
            !nd_coord_names.contains("spawn_agent"),
            "{nd_coord_names:?}"
        );
        for kept in ["send_agent_message", "wait_agent", "list_agents"] {
            assert!(
                nd_coord_names.contains(kept),
                "bridge should register {kept}: {nd_coord_names:?}"
            );
        }
        let nd_coord_caps = build_child_capabilities(
            &non_delegating_coord_cfg,
            "/root/coord_only",
            &nd_coord_bridge,
            &catalog,
        );
        assert!(nd_coord_caps.available_roles.is_empty());
        assert!(nd_coord_caps.available_models.is_empty());
        assert!(nd_coord_bundle
            .system_prompt
            .contains("# Multi-Agent Coordination"));
        assert!(!nd_coord_bundle.system_prompt.contains("spawn_agent"));
        assert!(!nd_coord_bundle.system_prompt.contains("- Available roles:"));
        assert!(!nd_coord_bundle
            .system_prompt
            .contains("- Available models:"));
    }

    #[cfg(unix)]
    #[test]
    fn copy_inherited_images_rejects_fifo_without_blocking() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::OpenOptionsExt;

        let dir = tempfile::tempdir().unwrap();
        let parent_jsonl = dir.path().join("parent-fifo.jsonl");
        let parent_img_dir = chat::image_dir_for(&parent_jsonl);
        std::fs::create_dir_all(&parent_img_dir).unwrap();
        let fifo_path = parent_img_dir.join("hang.png");
        let c_fifo = std::ffi::CString::new(fifo_path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);

        let child_img_dir = dir.path().join("child-fifo.jsonl.images");
        let mut items = vec![ConversationItem::User(UserItem {
            content: "fifo".to_string(),
            images: vec![ImageRef::path(fifo_path.to_string_lossy().into_owned())],
            prompt_index: None,
            skill_invocation: None,
            created_at: None,
            interjection: false,
            client_message: None,
            user_authored_text: None,
        })];

        let (tx, rx) = std::sync::mpsc::channel();
        let parent_jsonl_bg = parent_jsonl.clone();
        let child_img_dir_bg = child_img_dir.clone();
        let join = std::thread::spawn(move || {
            let res =
                copy_inherited_images_nofollow(&mut items, &parent_jsonl_bg, &child_img_dir_bg);
            let _ = tx.send(res);
        });

        match rx.recv_timeout(std::time::Duration::from_millis(500)) {
            Ok(res) => {
                join.join().unwrap();
                let err = res.expect_err("FIFO image must be rejected");
                assert!(
                    matches!(err, SubagentError::Persistence(_)),
                    "expected SubagentError::Persistence, got {err:?}"
                );
            }
            Err(_) => {
                // Unblock the hung open(O_RDONLY) in RED phase so the test process exits cleanly.
                let _ = std::fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&fifo_path);
                let _ = join.join();
                panic!("copy_inherited_images_nofollow blocked on FIFO open");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn copy_inherited_images_rejects_oversized_file() {
        let dir = tempfile::tempdir().unwrap();
        let parent_jsonl = dir.path().join("parent-huge.jsonl");
        let parent_img_dir = chat::image_dir_for(&parent_jsonl);
        std::fs::create_dir_all(&parent_img_dir).unwrap();
        let huge_path = parent_img_dir.join("oversized.png");
        let oversized = vec![0u8; protocol::MAX_RAW_IMAGE_BYTES + 1];
        std::fs::write(&huge_path, &oversized).unwrap();

        let child_img_dir = dir.path().join("child-huge.jsonl.images");
        let mut items = vec![ConversationItem::User(UserItem {
            content: "huge".to_string(),
            images: vec![ImageRef::path(huge_path.to_string_lossy().into_owned())],
            prompt_index: None,
            skill_invocation: None,
            created_at: None,
            interjection: false,
            client_message: None,
            user_authored_text: None,
        })];

        let err = copy_inherited_images_nofollow(&mut items, &parent_jsonl, &child_img_dir)
            .expect_err("oversized inherited image must be rejected");
        assert!(
            matches!(err, SubagentError::Persistence(_)),
            "expected SubagentError::Persistence, got {err:?}"
        );
        assert!(!child_img_dir.join("oversized.png").exists());
    }

    #[cfg(unix)]
    #[test]
    fn copy_inherited_images_rejects_symlinked_intermediate_dir_across_separate_roots() {
        let src_dir = tempfile::tempdir().unwrap();
        let outside_dir = tempfile::tempdir().unwrap();
        let outside_nested = outside_dir.path().join("nested");
        std::fs::create_dir_all(&outside_nested).unwrap();
        let secret_img = outside_nested.join("img.png");
        std::fs::write(&secret_img, b"OUTSIDE-IMAGE-SECRET").unwrap();

        let sub_link = src_dir.path().join("sub_link");
        std::os::unix::fs::symlink(outside_dir.path(), &sub_link).unwrap();
        let escaped_img = sub_link.join("nested").join("img.png");

        let parent_jsonl = src_dir.path().join("parent.jsonl");
        // Separate filesystem root (`/tmp` vs `tempfile::tempdir()` `/var/folders/...` on macOS).
        let dst_root = tempfile::Builder::new()
            .prefix("tandrio-fork-dst-")
            .tempdir_in("/tmp")
            .unwrap();
        let child_img_dir = dst_root.path().join("child.jsonl.images");

        let mut items = vec![ConversationItem::User(UserItem {
            content: "escaped".to_string(),
            images: vec![ImageRef::path(escaped_img.to_string_lossy().into_owned())],
            prompt_index: None,
            skill_invocation: None,
            created_at: None,
            interjection: false,
            client_message: None,
            user_authored_text: None,
        })];

        let err = copy_inherited_images_nofollow(&mut items, &parent_jsonl, &child_img_dir)
            .expect_err("symlinked intermediate directory must be rejected across roots");
        assert!(
            matches!(err, SubagentError::Persistence(_)),
            "expected SubagentError::Persistence, got {err:?}"
        );
        assert!(!child_img_dir.join("img.png").exists());
    }

    #[test]
    fn build_child_config_uses_catalog_origin_when_explicit_model_shares_parent_provider() {
        let dir = tempfile::tempdir().unwrap();
        let parent_route = test_route(
            "openai",
            "gpt-5",
            ApiBackend::ChatCompletions,
            true,
            None,
            &[ThinkingLevel::Low, ThinkingLevel::Medium],
            64_000,
            false,
        );
        let mut sibling_route = test_route(
            "openai",
            "gpt-5-mini",
            ApiBackend::ChatCompletions,
            true,
            None,
            &[ThinkingLevel::Low, ThinkingLevel::Medium],
            64_000,
            false,
        );
        sibling_route.endpoint.base_url = "https://v2.openai.example/v1".into();

        let parent_cfg = crate::subagents::config::ChildSessionConfig {
            cwd: dir.path().to_path_buf(),
            prompt_profile: agent::PromptProfile::default(),
            route: parent_route.clone(),
            routes: vec![sibling_route],
            thinking_level: Some(ThinkingLevel::Medium),
            policy: SessionPolicy::default(),
            mcp_servers: BTreeMap::new(),
            skills: skills::SkillsConfig::default(),
            discovery_roots: skills::DiscoveryRoots::default(),
            auto_compact_threshold_percent: 85,
            max_turns: 100,
            role: crate::subagents::config::default_child_role(),
            effective_tool_scope: ToolScope::All,
            can_background_bash: true,
            service_handoff: false,
            initial_items: None,
            fork_surface: None,
            reload_spec: crate::subagents::config::PersistedChildConfig {
                version: crate::AGENT_RECORD_VERSION,
                cwd: dir.path().to_path_buf(),
                definition: crate::subagents::config::PersistedAgentDefinition::from_prompt_profile(
                    &agent::PromptProfile::default(),
                ),
                policy: crate::subagents::config::PersistedSessionPolicy::from_policy(
                    &SessionPolicy::default(),
                ),
                skills: skills::SkillsConfig::default(),
                discovery_roots: skills::DiscoveryRoots::default(),
                auto_compact_threshold_percent: 85,
                max_turns: 100,
                route: crate::subagents::config::PersistedRouteSettings::from_route(
                    &parent_route,
                    Some(ThinkingLevel::Medium),
                ),
                provider: ConfigRef {
                    source: ConfigSourceRef::File {
                        path: dir.path().join("config.toml"),
                    },
                    selector: "provider:openai".into(),
                    revision: "rev-v1".into(),
                },
                mcp: BTreeMap::new(),
                credential_refs: Vec::new(),
                role_name: "default".into(),
                role_instructions: String::new(),
                effective_tool_scope: ToolScope::All,
                tools_config: tools::ToolsConfig::default(),
                can_delegate: true,
                can_background_bash: true,
                fork_turns: ForkTurns::All,
                output: None,
                fork_surface_path: None,
                wait_bounds: tools::WaitBounds::default(),
                max_resident_subagents: crate::subagents::config::DEFAULT_MAX_RESIDENT_SUBAGENTS,
            },
        };

        let mut origins = SubagentOrigins::default();
        origins.providers.insert(
            "openai".into(),
            crate::ProviderOrigin {
                config_ref: ConfigRef {
                    source: ConfigSourceRef::File {
                        path: dir.path().join("config.toml"),
                    },
                    selector: "provider:openai".into(),
                    revision: "rev-v2".into(),
                },
                credential_refs: vec![CredentialRef::Env {
                    name: "OPENAI_API_KEY".into(),
                }],
            },
        );

        let role = RoleCatalog::builtin().get("default").unwrap().clone();
        let (picked_route, picked_effort, from_catalog) =
            resolve_child_route_and_effort_with_source(
                &parent_cfg.route,
                parent_cfg.thinking_level,
                &parent_cfg.routes,
                &role,
                ForkTurns::None,
                Some("openai/gpt-5-mini"),
                None,
                ThinkingLevel::Medium,
            )
            .unwrap();
        assert!(from_catalog);
        let child_cfg = build_child_config_for_spawn_with_source(
            &parent_cfg,
            &origins,
            role.clone(),
            ForkTurns::None,
            picked_route,
            picked_effort,
            None,
            from_catalog,
            None,
            false,
        );
        assert_eq!(child_cfg.reload_spec.provider.revision, "rev-v2");

        let (inherited_route, inherited_effort, inherited_from_catalog) =
            resolve_child_route_and_effort_with_source(
                &parent_cfg.route,
                parent_cfg.thinking_level,
                &parent_cfg.routes,
                &role,
                ForkTurns::All,
                None,
                None,
                ThinkingLevel::Medium,
            )
            .unwrap();
        assert!(!inherited_from_catalog);
        let inherited_cfg = build_child_config_for_spawn_with_source(
            &parent_cfg,
            &origins,
            role,
            ForkTurns::All,
            inherited_route,
            inherited_effort,
            None,
            inherited_from_catalog,
            None,
            false,
        );
        assert_eq!(inherited_cfg.reload_spec.provider.revision, "rev-v1");
    }

    #[test]
    fn inherit_explicit_and_role_model_normalize_to_parent_route_and_effort() {
        let parent_route = test_route(
            "openai",
            "gpt-5",
            ApiBackend::ChatCompletions,
            true,
            None,
            &[ThinkingLevel::Low, ThinkingLevel::High],
            64_000,
            false,
        );
        let alt_route = test_route(
            "anthropic",
            "claude-sonnet",
            ApiBackend::Messages,
            true,
            None,
            &[ThinkingLevel::Low, ThinkingLevel::High],
            64_000,
            false,
        );
        let mut role = RoleCatalog::builtin().get("default").unwrap().clone();
        role.default_model = Some("inherit".into());

        let (route, effort, from_catalog) = resolve_child_route_and_effort_with_source(
            &parent_route,
            Some(ThinkingLevel::High),
            &[parent_route.clone(), alt_route],
            &role,
            ForkTurns::None,
            Some("inherit"),
            None,
            ThinkingLevel::Low,
        )
        .unwrap();
        assert!(!from_catalog);
        assert_eq!(route.model_id, "gpt-5");
        assert_eq!(effort, Some(ThinkingLevel::High));
    }

    #[test]
    fn new_child_from_historical_or_non_default_parent_rebuilds_fresh_v1_definition() {
        let dir = tempfile::tempdir().unwrap();
        let route = test_route(
            "openai",
            "gpt-5",
            ApiBackend::ChatCompletions,
            false,
            None,
            &[],
            64_000,
            false,
        );
        let parent_profile = agent::PromptProfile::default();
        let legacy_parent_persisted = crate::subagents::config::PersistedAgentDefinition {
            name: "legacy-parent".to_string(),
            description: "Legacy parent description".to_string(),
            prompt_mode: "full".to_string(),
            custom_system_prompt: Some("Legacy parent prompt".to_string()),
            permission_mode: "bypass_permissions".to_string(),
            tools: vec!["read_file".to_string()],
            agents_md: false,
            model: Some("legacy-parent-model".to_string()),
        };
        let parent_cfg = crate::subagents::config::ChildSessionConfig {
            cwd: dir.path().to_path_buf(),
            prompt_profile: parent_profile,
            route: route.clone(),
            routes: vec![route.clone()],
            thinking_level: None,
            policy: SessionPolicy::default(),
            mcp_servers: BTreeMap::new(),
            skills: skills::SkillsConfig::default(),
            discovery_roots: skills::DiscoveryRoots::default(),
            auto_compact_threshold_percent: 85,
            max_turns: 50,
            role: crate::subagents::config::default_child_role(),
            effective_tool_scope: ToolScope::All,
            can_background_bash: true,
            service_handoff: false,
            initial_items: None,
            fork_surface: None,
            reload_spec: crate::subagents::config::PersistedChildConfig {
                version: crate::AGENT_RECORD_VERSION,
                cwd: dir.path().to_path_buf(),
                definition: legacy_parent_persisted,
                policy: crate::subagents::config::PersistedSessionPolicy::from_policy(
                    &SessionPolicy::default(),
                ),
                skills: skills::SkillsConfig::default(),
                discovery_roots: skills::DiscoveryRoots::default(),
                auto_compact_threshold_percent: 85,
                max_turns: 50,
                route: crate::subagents::config::PersistedRouteSettings::from_route(&route, None),
                provider: ConfigRef {
                    source: ConfigSourceRef::Ephemeral,
                    selector: "provider:openai".to_string(),
                    revision: "rev-1".to_string(),
                },
                mcp: BTreeMap::new(),
                credential_refs: Vec::new(),
                role_name: "default".to_string(),
                role_instructions: String::new(),
                effective_tool_scope: ToolScope::All,
                tools_config: tools::ToolsConfig::default(),
                can_delegate: true,
                can_background_bash: true,
                fork_turns: ForkTurns::None,
                output: None,
                fork_surface_path: None,
                wait_bounds: tools::WaitBounds::default(),
                max_resident_subagents: crate::subagents::config::DEFAULT_MAX_RESIDENT_SUBAGENTS,
            },
        };
        let role = RoleCatalog::builtin().get("explorer").unwrap().clone();
        let child_cfg = build_child_config_for_spawn_with_source(
            &parent_cfg,
            &SubagentOrigins::default(),
            role,
            ForkTurns::None,
            route,
            None,
            None,
            false,
            None,
            false,
        );
        assert_eq!(child_cfg.reload_spec.definition.name, "Tandrio");
        assert_eq!(
            child_cfg.reload_spec.definition.description,
            "CLI coding assistant"
        );
        assert_eq!(child_cfg.reload_spec.definition.permission_mode, "default");
        assert_eq!(
            child_cfg.reload_spec.definition.tools,
            agent::DEFAULT_MVP_PROMPT_TOOLS
                .iter()
                .map(|s| (*s).to_string())
                .collect::<Vec<_>>()
        );
        assert_eq!(child_cfg.reload_spec.definition.model, None);
    }

    #[test]
    fn full_role_uses_effective_fork_turns() {
        let dir = tempfile::tempdir().unwrap();
        let route = test_route(
            "openai",
            "gpt-5",
            ApiBackend::ChatCompletions,
            false,
            None,
            &[],
            64_000,
            false,
        );
        let parent_profile = agent::PromptProfile::default()
            .with_interaction_mode(agent::InteractionMode::Headless)
            .with_agents_md(false);
        let parent_cfg = crate::subagents::config::ChildSessionConfig {
            cwd: dir.path().to_path_buf(),
            prompt_profile: parent_profile.clone(),
            route: route.clone(),
            routes: vec![route.clone()],
            thinking_level: None,
            policy: SessionPolicy::default(),
            mcp_servers: BTreeMap::new(),
            skills: skills::SkillsConfig::default(),
            discovery_roots: skills::DiscoveryRoots::default(),
            auto_compact_threshold_percent: 85,
            max_turns: 50,
            role: crate::subagents::config::default_child_role(),
            effective_tool_scope: ToolScope::All,
            can_background_bash: true,
            service_handoff: false,
            initial_items: None,
            fork_surface: None,
            reload_spec: crate::subagents::config::PersistedChildConfig {
                version: crate::AGENT_RECORD_VERSION,
                cwd: dir.path().to_path_buf(),
                definition: crate::subagents::config::PersistedAgentDefinition::from_prompt_profile(
                    &parent_profile,
                ),
                policy: crate::subagents::config::PersistedSessionPolicy::from_policy(
                    &SessionPolicy::default(),
                ),
                skills: skills::SkillsConfig::default(),
                discovery_roots: skills::DiscoveryRoots::default(),
                auto_compact_threshold_percent: 85,
                max_turns: 50,
                route: crate::subagents::config::PersistedRouteSettings::from_route(&route, None),
                provider: ConfigRef {
                    source: ConfigSourceRef::Ephemeral,
                    selector: "provider:openai".to_string(),
                    revision: "rev-1".to_string(),
                },
                mcp: BTreeMap::new(),
                credential_refs: Vec::new(),
                role_name: "default".to_string(),
                role_instructions: String::new(),
                effective_tool_scope: ToolScope::All,
                tools_config: tools::ToolsConfig::default(),
                can_delegate: true,
                can_background_bash: true,
                fork_turns: ForkTurns::All,
                output: None,
                fork_surface_path: None,
                wait_bounds: tools::WaitBounds::default(),
                max_resident_subagents: crate::subagents::config::DEFAULT_MAX_RESIDENT_SUBAGENTS,
            },
        };

        let full_role_default_all = AgentRole {
            name: "full_all".to_string(),
            description: "Full role defaulting to all".to_string(),
            instructions: "CUSTOM-FULL-ROLE-BODY".to_string(),
            fork_turns: Some(ForkTurns::All),
            prompt_mode: Some(agent::PromptMode::Full),
            ..Default::default()
        };
        let full_role_default_none = AgentRole {
            name: "full_none".to_string(),
            description: "Full role defaulting to none".to_string(),
            instructions: "CUSTOM-FULL-ROLE-BODY".to_string(),
            fork_turns: Some(ForkTurns::None),
            prompt_mode: Some(agent::PromptMode::Full),
            ..Default::default()
        };
        let full_role_default_omitted = AgentRole {
            name: "full_omitted".to_string(),
            description: "Full role with omitted fork_turns".to_string(),
            instructions: "CUSTOM-FULL-ROLE-BODY".to_string(),
            fork_turns: None,
            prompt_mode: Some(agent::PromptMode::Full),
            ..Default::default()
        };

        let mut catalog = RoleCatalog::builtin();
        catalog.register(full_role_default_all.clone()).unwrap();
        catalog.register(full_role_default_none.clone()).unwrap();
        catalog.register(full_role_default_omitted.clone()).unwrap();

        // 1. Explicit `none` overriding role default `all` uses Custom and persists `full`.
        let effective_none = Some(ForkTurns::None)
            .or(full_role_default_all.fork_turns)
            .unwrap_or(ForkTurns::All);
        assert_eq!(effective_none, ForkTurns::None);
        let none_cfg = build_child_config_for_spawn_with_source(
            &parent_cfg,
            &SubagentOrigins::default(),
            full_role_default_all,
            effective_none,
            route.clone(),
            None,
            None,
            false,
            None,
            false,
        );
        assert_eq!(
            none_cfg.prompt_profile.base,
            agent::SystemPromptBase::Custom("CUSTOM-FULL-ROLE-BODY".to_string())
        );
        assert_eq!(
            none_cfg.prompt_profile.interaction_mode,
            agent::InteractionMode::Headless
        );
        assert!(!none_cfg.prompt_profile.include_agents_md);
        assert_eq!(none_cfg.reload_spec.definition.prompt_mode, "full");
        assert_eq!(
            none_cfg
                .reload_spec
                .definition
                .custom_system_prompt
                .as_deref(),
            Some("CUSTOM-FULL-ROLE-BODY")
        );
        assert!(!none_cfg.reload_spec.definition.agents_md);
        assert_eq!(
            none_cfg.reload_spec.definition.to_prompt_profile().unwrap(),
            agent::PromptProfile::default()
                .with_base(agent::SystemPromptBase::Custom(
                    "CUSTOM-FULL-ROLE-BODY".to_string()
                ))
                .with_agents_md(false)
        );
        let (none_sys, _, _) = preview_child_agent_surface(&none_cfg, "/root/none", &catalog, None);
        assert!(
            none_sys.starts_with("CUSTOM-FULL-ROLE-BODY\n\n## Host Security Invariants"),
            "expected Custom base without built-in template:\n{none_sys}"
        );
        assert!(!none_sys.contains("You are a Tandrio subagent"));
        assert!(!none_sys.contains("## Role Instructions"));

        // 2. Explicit `all` overriding role default `none`, and both omitted (`all`), use Builtin and persist `extend`.
        for (label, role, explicit) in [
            ("override_all", full_role_default_none, Some(ForkTurns::All)),
            ("omitted_all", full_role_default_omitted, None),
        ] {
            let effective = explicit.or(role.fork_turns).unwrap_or(ForkTurns::All);
            assert_eq!(effective, ForkTurns::All, "{label}");
            let cfg = build_child_config_for_spawn_with_source(
                &parent_cfg,
                &SubagentOrigins::default(),
                role,
                effective,
                route.clone(),
                None,
                None,
                false,
                None,
                false,
            );
            assert_eq!(
                cfg.prompt_profile.base,
                agent::SystemPromptBase::Builtin,
                "{label}"
            );
            assert_eq!(cfg.reload_spec.definition.prompt_mode, "extend", "{label}");
            assert_eq!(
                cfg.reload_spec.definition.custom_system_prompt, None,
                "{label}"
            );
            assert_eq!(
                cfg.reload_spec.definition.to_prompt_profile().unwrap(),
                agent::PromptProfile::default().with_agents_md(false),
                "{label}"
            );
            let (preview_sys, _, _) =
                preview_child_agent_surface(&cfg, "/root/all", &catalog, None);
            assert!(
                preview_sys.contains("You are a Tandrio subagent"),
                "{label}: {preview_sys}"
            );
            assert!(
                preview_sys.contains("## Role Instructions\n\nCUSTOM-FULL-ROLE-BODY"),
                "{label}: {preview_sys}"
            );
        }
    }

    #[test]
    fn fork_restrictions_summary_includes_output_only_when_declared() {
        let dir = tempfile::tempdir().unwrap();
        let route = test_route(
            "openai",
            "gpt-5",
            ApiBackend::ChatCompletions,
            false,
            None,
            &[],
            64_000,
            false,
        );
        let parent_profile = agent::PromptProfile::default()
            .with_interaction_mode(agent::InteractionMode::Headless)
            .with_agents_md(false);
        let parent_cfg = crate::subagents::config::ChildSessionConfig {
            cwd: dir.path().to_path_buf(),
            prompt_profile: parent_profile.clone(),
            route: route.clone(),
            routes: vec![route.clone()],
            thinking_level: None,
            policy: SessionPolicy::default(),
            mcp_servers: BTreeMap::new(),
            skills: skills::SkillsConfig::default(),
            discovery_roots: skills::DiscoveryRoots::default(),
            auto_compact_threshold_percent: 85,
            max_turns: 50,
            role: crate::subagents::config::default_child_role(),
            effective_tool_scope: ToolScope::All,
            can_background_bash: true,
            service_handoff: false,
            initial_items: None,
            fork_surface: None,
            reload_spec: crate::subagents::config::PersistedChildConfig {
                version: crate::AGENT_RECORD_VERSION,
                cwd: dir.path().to_path_buf(),
                definition: crate::subagents::config::PersistedAgentDefinition::from_prompt_profile(
                    &parent_profile,
                ),
                policy: crate::subagents::config::PersistedSessionPolicy::from_policy(
                    &SessionPolicy::default(),
                ),
                skills: skills::SkillsConfig::default(),
                discovery_roots: skills::DiscoveryRoots::default(),
                auto_compact_threshold_percent: 85,
                max_turns: 50,
                route: crate::subagents::config::PersistedRouteSettings::from_route(&route, None),
                provider: ConfigRef {
                    source: ConfigSourceRef::Ephemeral,
                    selector: "provider:openai".to_string(),
                    revision: "rev-1".to_string(),
                },
                mcp: BTreeMap::new(),
                credential_refs: Vec::new(),
                role_name: "default".to_string(),
                role_instructions: String::new(),
                effective_tool_scope: ToolScope::All,
                tools_config: tools::ToolsConfig::default(),
                can_delegate: true,
                can_background_bash: true,
                fork_turns: ForkTurns::All,
                output: None,
                fork_surface_path: None,
                wait_bounds: tools::WaitBounds::default(),
                max_resident_subagents: crate::subagents::config::DEFAULT_MAX_RESIDENT_SUBAGENTS,
            },
        };

        let reviewer = RoleCatalog::builtin().get("reviewer").unwrap().clone();
        assert!(reviewer.output.is_none());
        let reviewer_cfg = build_child_config_for_spawn_with_source(
            &parent_cfg,
            &SubagentOrigins::default(),
            reviewer,
            ForkTurns::All,
            route.clone(),
            None,
            None,
            false,
            None,
            false,
        );
        let reviewer_summary =
            build_fork_restrictions_summary(&reviewer_cfg).expect("reviewer summary");
        assert!(
            !reviewer_summary.contains("required JSON output schema"),
            "{reviewer_summary}"
        );

        let schema = agent::RoleOutputSchema::from_json(serde_json::json!({
            "type": "object",
            "properties": { "verdict": { "type": "string" } },
            "required": ["verdict"],
            "additionalProperties": false
        }))
        .unwrap();
        let structured_role = AgentRole {
            name: "structured_auditor".to_string(),
            description: "Audit with JSON output".to_string(),
            output: Some(schema),
            ..Default::default()
        };
        let structured_cfg = build_child_config_for_spawn_with_source(
            &parent_cfg,
            &SubagentOrigins::default(),
            structured_role,
            ForkTurns::All,
            route,
            None,
            None,
            false,
            None,
            false,
        );
        let structured_summary =
            build_fork_restrictions_summary(&structured_cfg).expect("structured summary");
        assert!(
            structured_summary.contains("required JSON output schema: ")
                && structured_summary.contains("(return only the JSON value)"),
            "{structured_summary}"
        );
    }
}
