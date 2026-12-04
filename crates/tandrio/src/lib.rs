mod acp_factory;
mod acp_helper;
mod acp_login;
#[cfg(unix)]
mod acp_terminal_handoff;
pub mod acp_workspace_service;
mod cli;
mod config;
#[cfg(test)]
mod extensions_e2e_tests;
mod extensions_ui;
mod headless;
mod input;
mod permission_headless;
mod permission_ui;
mod session_ui;
#[cfg(test)]
mod session_ui_tests;
mod settings_menu;
mod subagent_resolve;
mod tui;
mod ui;
mod worktree;

use std::io::{self, IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use protocol::ProviderScope;
use sampler::{derive_provider_scope, EndpointUpdate, SamplerConfig};
use shell::{AgentHost, RouteSnapshot, SessionWiring, SmallModelRoute};
use tokio_util::sync::CancellationToken;
use tools::PermissionHandle;

pub use acp_factory::{format_acp_shutdown, wait_for_acp_cleanup, AcpCleanupClock};
pub use acp_helper::run_acp_helper;
#[cfg(all(unix, any(test, feature = "test-support")))]
#[doc(hidden)]
pub use acp_helper::{
    helper_reap_recorded_job, helper_recorded_pid, helper_release_token, helper_signal_targets,
};
pub use acp_login::{
    normalize_terminal_args, run_masked_login, run_public_login, run_terminal_login,
    save_provider_key, LoginRequest, TERMINAL_LOGIN_ARG,
};
pub use cli::{
    acp_conflict, launch_plan, login_conflict, lookup_resume_path, permission_conflict,
    permission_mode_from_cli, resolve_resume_path, resolve_session_id, Cli, LaunchPlan,
    ResumeError,
};
pub use config::{
    config_path, load_acp_config, load_config, load_config_with_dir, load_model_catalog,
    load_provider_catalog, print_config_error, read_startup_model, resolve_model_token,
    session_policy_from_app_config, write_config_atomic, write_follow_up_behavior,
    write_skills_disabled, write_top_level_string, write_top_level_u8, AcpConfig, AppConfig,
    ConfigDiagnostic, ConfigError, ConfigWriteError, EnvSnapshot, FollowUpBehavior, HelperBinding,
    ModelCapabilities, ModelCatalogEntry, ModelCatalogLoad, ModelTokenError, ProcessEndpointInputs,
    ProviderCatalog, ProviderDefinition, ResolvedModel, RunEditCards, ShowTimestamps,
    SkillsDisabledError, ThemePreference, WorkspaceProfileConfig,
};
pub use headless::{merge_stdin_prompt, run_headless, run_headless_with_event_observer};
pub use input::{parse_input, split_continuation, InputPolicy, ParsedInput, SlashCommand};
pub use permission_headless::HeadlessPermission;
pub use permission_ui::{InteractivePermission, PermissionAsk};
pub use protocol::{default_auth_scheme, ApiBackend, AuthScheme};
pub use session_ui::{
    handle_clear, handle_exit, run_session_loop, run_session_ui_with_input,
    run_session_ui_with_input_options, run_session_ui_with_options, ComposerDraft, InputEvent,
    PromptQueueView, QueuedKind, QueuedPromptView, SessionPickerEntry, SessionUiOptions,
    Submission,
};
pub use skills::SkillsConfig;
pub use subagent_resolve::{
    load_config_from_path, load_startup_config, resolve_child_config_with_live_policy,
    tighten_session_policy,
};

pub fn session_wiring_from_app_config(
    cfg: &AppConfig,
    cwd: &Path,
    provider_scope: ProviderScope,
) -> Result<SessionWiring, ConfigError> {
    let policy = session_policy_from_app_config(cfg, cwd)?;
    Ok(session_wiring_with_policy(cfg, provider_scope, policy)
        .with_restore_persisted_permission_mode(false))
}

pub(crate) fn session_wiring_with_policy(
    cfg: &AppConfig,
    provider_scope: ProviderScope,
    policy: tools::SessionPolicy,
) -> SessionWiring {
    let (startup, routes) = route_snapshots(cfg);
    let live = Arc::new(Mutex::new(startup.clone()));
    let auto_wake = cfg.background_task_auto_wake.unwrap_or(true);
    let task_limit_bytes = cfg
        .task_log_limit_mib
        .map(|mib| mib.saturating_mul(1024 * 1024));
    let session_limit_bytes = cfg
        .task_log_session_limit_mib
        .map(|mib| mib.saturating_mul(1024 * 1024));
    let small_model = match cfg.small_model.clone() {
        Some(route) => SmallModelRoute::Available(route),
        None => SmallModelRoute::Unconfigured,
    };
    SessionWiring::new(provider_scope)
        .with_policy(policy)
        .with_mcp_servers(cfg.mcp_servers.clone())
        .with_skills(cfg.skills.clone())
        .with_route_catalog(routes, cfg.catalog.default_thinking_level)
        .with_route_slots(startup.clone(), live)
        .with_active_route(startup)
        .with_persisted_routes(true)
        .with_small_model(small_model)
        .with_child_config_resolver(cfg.child_config_resolver())
        .with_subagent_origins(cfg.subagent_origins().clone())
        .with_background_task_auto_wake(auto_wake)
        .with_task_log_limits(task_limit_bytes, session_limit_bytes)
        .with_max_resident_subagents(cfg.max_resident_subagents)
        .with_wait_bounds(cfg.wait_bounds)
        .with_role_catalog(cfg.role_catalog.clone())
        .with_tools_config(cfg.tools.clone())
}

fn route_snapshots(cfg: &AppConfig) -> (RouteSnapshot, Vec<RouteSnapshot>) {
    let mut routes = Vec::new();
    for provider in &cfg.catalog.providers {
        for model in &provider.models {
            let selected = provider.route_name == cfg.route_name && model.id == cfg.model;
            routes.push(catalog_route_snapshot(cfg, provider, model, selected));
        }
    }
    let startup = match routes
        .iter()
        .find(|route| route.route_name == cfg.route_name && route.model_id == cfg.model)
    {
        Some(route) => route.clone(),
        None => {
            let startup = startup_route_from_config(cfg);
            routes.push(startup.clone());
            startup
        }
    };
    (startup, routes)
}

pub(crate) fn route_snapshots_from_catalog(
    catalog: &config::ProviderCatalog,
) -> Vec<RouteSnapshot> {
    let mut routes = Vec::new();
    for provider in &catalog.providers {
        for model in &provider.models {
            routes.push(route_snapshot_for_model(catalog, provider, model));
        }
    }
    routes
}

pub(crate) fn route_snapshot_for_model(
    catalog: &config::ProviderCatalog,
    provider: &config::ProviderDefinition,
    model: &config::ModelCapabilities,
) -> RouteSnapshot {
    let implicit = provider.route_name == "default";
    let (
        context_window,
        context_window_overridden,
        max_completion_tokens,
        max_completion_tokens_overridden,
    ) = config::resolved_model_windows(
        implicit,
        model.context_window,
        model.max_completion_tokens,
        catalog.implicit_context_window,
        catalog.implicit_max_completion_tokens,
    );
    RouteSnapshot {
        route_name: provider.route_name.clone(),
        model_id: model.id.clone(),
        endpoint: EndpointUpdate {
            base_url: provider.base_url.clone(),
            api_key: provider.api_key.clone(),
            api_backend: provider.api,
            auth_scheme: provider.auth,
            headers: provider.headers.clone(),
            header_values: Default::default(),
            query_params: provider.query_params.clone(),
            model: model.id.clone(),
            context_window,
            max_completion_tokens,
            context_window_overridden,
            max_completion_tokens_overridden,
            parallel_tool_calls: model.parallel_tool_calls,
            parallel_tool_calls_overridden: model.parallel_tool_calls.is_some(),
            model_discovery: provider.model_discovery,
            models_url: provider.models_url.clone(),
            models_inherit_request_config: provider.models_inherit_request_config,
            prompt_cache: model.prompt_cache.clone(),
            prompt_cache_overrides: model.prompt_cache_overrides.clone(),
            include_stream_options: provider.include_stream_options,
            accepts_images: model.accepts_images,
        },
        parallel_tool_calls: model.parallel_tool_calls,
        reasoning: model.reasoning,
        startup_thinking: model.startup_thinking,
        thinking_map: model.thinking_map.clone(),
    }
}

fn catalog_route_snapshot(
    cfg: &AppConfig,
    provider: &config::ProviderDefinition,
    model: &config::ModelCapabilities,
    selected: bool,
) -> RouteSnapshot {
    let implicit = provider.route_name == "default";
    let (resolved_context, resolved_context_overridden, resolved_max, resolved_max_overridden) =
        config::resolved_model_windows(
            implicit,
            model.context_window,
            model.max_completion_tokens,
            cfg.catalog.implicit_context_window,
            cfg.catalog.implicit_max_completion_tokens,
        );
    let context_window = if selected {
        cfg.context_window
    } else {
        resolved_context
    };
    let context_window_overridden = if selected {
        cfg.context_window_overridden
    } else {
        resolved_context_overridden
    };
    let max_completion_tokens = if selected {
        cfg.max_completion_tokens
    } else {
        resolved_max
    };
    let max_completion_tokens_overridden = if selected {
        cfg.max_completion_tokens_overridden
    } else {
        resolved_max_overridden
    };
    let accepts_images = if selected {
        cfg.accepts_images
    } else {
        model.accepts_images
    };
    let reasoning = if selected {
        cfg.reasoning
    } else {
        model.reasoning
    };
    let startup_thinking = if selected {
        cfg.thinking_level
    } else {
        model.startup_thinking
    };
    let parallel_tool_calls = if selected {
        cfg.parallel_tool_calls
    } else {
        model.parallel_tool_calls
    };
    RouteSnapshot {
        route_name: provider.route_name.clone(),
        model_id: model.id.clone(),
        endpoint: EndpointUpdate {
            base_url: provider.base_url.clone(),
            api_key: provider.api_key.clone(),
            api_backend: provider.api,
            auth_scheme: provider.auth,
            headers: provider.headers.clone(),
            header_values: Default::default(),
            query_params: provider.query_params.clone(),
            model: model.id.clone(),
            context_window,
            max_completion_tokens,
            context_window_overridden,
            max_completion_tokens_overridden,
            parallel_tool_calls,
            parallel_tool_calls_overridden: parallel_tool_calls.is_some(),
            model_discovery: provider.model_discovery,
            models_url: provider.models_url.clone(),
            models_inherit_request_config: provider.models_inherit_request_config,
            prompt_cache: model.prompt_cache.clone(),
            prompt_cache_overrides: model.prompt_cache_overrides.clone(),
            include_stream_options: provider.include_stream_options,
            accepts_images,
        },
        parallel_tool_calls,
        reasoning,
        startup_thinking,
        thinking_map: model.thinking_map.clone(),
    }
}

fn startup_route_from_config(cfg: &AppConfig) -> RouteSnapshot {
    RouteSnapshot {
        route_name: cfg.route_name.clone(),
        model_id: cfg.model.clone(),
        endpoint: EndpointUpdate {
            base_url: cfg.base_url.clone(),
            api_key: cfg.api_key.clone(),
            api_backend: cfg.api,
            auth_scheme: cfg.auth,
            headers: cfg.headers.clone(),
            header_values: Default::default(),
            query_params: cfg.query_params.clone(),
            model: cfg.model.clone(),
            context_window: cfg.context_window,
            max_completion_tokens: cfg.max_completion_tokens,
            context_window_overridden: cfg.context_window_overridden,
            max_completion_tokens_overridden: cfg.max_completion_tokens_overridden,
            parallel_tool_calls: cfg.parallel_tool_calls,
            parallel_tool_calls_overridden: cfg.parallel_tool_calls.is_some(),
            model_discovery: cfg.model_discovery,
            models_url: cfg.models_url.clone(),
            models_inherit_request_config: cfg.models_inherit_request_config,
            prompt_cache: cfg.prompt_cache.clone(),
            prompt_cache_overrides: cfg.prompt_cache_overrides.clone(),
            include_stream_options: cfg.include_stream_options,
            accepts_images: cfg.accepts_images,
        },
        parallel_tool_calls: cfg.parallel_tool_calls,
        reasoning: cfg.reasoning,
        startup_thinking: cfg.thinking_level,
        thinking_map: cfg.thinking_map.clone(),
    }
}

fn print_mcp_diagnostics(diagnostics: &[ConfigDiagnostic]) {
    for diagnostic in diagnostics {
        eprintln!(
            "mcp server '{}': {} ({})",
            diagnostic.server, diagnostic.error, diagnostic.field
        );
    }
}

/// Load config, resolve resume once, then branch on `-p` vs session UI.
pub async fn run(cli: Cli, env: EnvSnapshot, home: Option<PathBuf>) -> i32 {
    run_with_tracing(cli, env, home, false).await
}

/// Run the standalone binary with opt-in stderr diagnostics.
pub async fn run_standalone(cli: Cli, env: EnvSnapshot, home: Option<PathBuf>) -> i32 {
    run_with_tracing(cli, env, home, true).await
}

async fn run_with_tracing(
    cli: Cli,
    env: EnvSnapshot,
    home: Option<PathBuf>,
    standalone: bool,
) -> i32 {
    if let Some(message) = permission_conflict(&cli) {
        eprintln!("{message}");
        return 2;
    }
    if let Some(message) = login_conflict(&cli) {
        eprintln!("{message}");
        return 2;
    }
    if cli.acp_login {
        return acp_login::run_public_login(&cli);
    }
    if cli.acp || cli.acp_state_dir.is_some() {
        return acp_factory::run_acp(cli, env, home).await;
    }
    let config_dir = home
        .as_ref()
        .and_then(|dir| config_path(dir).parent().map(PathBuf::from));
    let cfg = match load_startup_config(&cli, &env, home.as_deref()) {
        Ok(cfg) => cfg,
        Err(err) => {
            print_config_error(&err);
            return 2;
        }
    };
    if standalone {
        acp_factory::install_cache_tracing(&cfg);
    }
    print_mcp_diagnostics(&cfg.mcp_diagnostics);

    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(err) => {
            eprintln!("{err}");
            return 2;
        }
    };

    let resume_path = match lookup_resume_path(home.as_deref(), &cwd, &cli.resume) {
        Ok(path) => path,
        Err(ResumeError::NotFound) => {
            eprintln!("no session to resume in this directory");
            return 2;
        }
        Err(err) => {
            eprintln!("{err}");
            return 2;
        }
    };
    let plan = LaunchPlan {
        print: cli.print,
        resume_path,
    };

    let provider_scope =
        match derive_provider_scope(cfg.api, None, cfg.model.clone(), &cfg.base_url) {
            Ok(scope) => scope,
            Err(err) => {
                eprintln!("{err}");
                return 2;
            }
        };
    let wiring = match session_wiring_from_app_config(&cfg, &cwd, provider_scope.clone()) {
        Ok(wiring) => {
            let skill_home = home.clone().or_else(dirs::home_dir);
            let skill_user_dir = match std::env::var_os("TANDRIO_HOME") {
                Some(path) if !path.is_empty() => Some(PathBuf::from(path)),
                _ => skill_home.as_ref().map(|dir| dir.join(".tandrio")),
            };
            wiring
                .with_permission_mode(permission_mode_from_cli(&cli))
                .with_skill_roots(skill_user_dir, skill_home, config_dir)
        }
        Err(err) => {
            print_config_error(&err);
            return 2;
        }
    };
    let sampler = SamplerConfig {
        base_url: cfg.base_url,
        api_key: cfg.api_key,
        model: cfg.model,
        api_backend: cfg.api,
        auth_scheme: cfg.auth,
        headers: cfg.headers,
        header_values: Default::default(),
        query_params: cfg.query_params,
        context_window: cfg.context_window,
        context_window_overridden: cfg.context_window_overridden,
        max_completion_tokens: cfg.max_completion_tokens,
        max_completion_tokens_overridden: cfg.max_completion_tokens_overridden,
        parallel_tool_calls: cfg.parallel_tool_calls,
        parallel_tool_calls_overridden: cfg.parallel_tool_calls.is_some(),
        auto_compact_threshold_percent: cfg.auto_compact_threshold_percent,
        model_discovery: cfg.model_discovery,
        models_url: cfg.models_url,
        models_inherit_request_config: cfg.models_inherit_request_config,
        prompt_cache: cfg.prompt_cache.clone(),
        prompt_cache_overrides: cfg.prompt_cache_overrides.clone(),
        include_stream_options: cfg.include_stream_options,
        accepts_images: cfg.accepts_images,
        generation: 0,
        provider_scope,
    };

    if !plan.print {
        if !crate::tui::can_start_interactive_tui(
            io::stdin().is_terminal(),
            io::stdout().is_terminal(),
        ) {
            eprintln!("tandrio interactive UI requires a TTY; use -p");
            return 2;
        }
        let (permission, asks) = InteractivePermission::pair();
        apply_cli_permission_flags(permission.as_ref(), &cli);
        let endpoint_inputs = config::ProcessEndpointInputs::from_startup(&cli, &env);
        return run_session_ui_with_options(
            cwd,
            sampler,
            permission,
            asks,
            SessionUiOptions {
                resume_path: plan.resume_path,
                first_prompt: cli.prompt,
                max_turns: cli.max_turns,
                wiring: wiring.clone(),
                config_path: home.as_deref().map(config_path),
                follow_up_behavior: cfg.follow_up_behavior,
                theme: cfg.theme,
                run_edit_cards: cfg.run_edit_cards,
                show_timestamps: cfg.show_timestamps,
                provider_catalog: Some(cfg.catalog.clone()),
                endpoint_override_notice: cfg.endpoint_override_notice,
                endpoint_inputs,
                writable_roots: cfg.writable_roots.clone(),
            },
        )
        .await;
    }

    let prompt = match read_merged_prompt(cli.prompt.clone()) {
        Ok(prompt) => prompt,
        Err(err) => {
            eprintln!("{err}");
            return 2;
        }
    };
    for warning in &cfg.catalog.warnings {
        eprintln!("warning: {warning}");
    }

    let permission = Arc::new(HeadlessPermission::new(cli.bypass));
    apply_cli_permission_flags(permission.as_ref(), &cli);
    let interrupt = CancellationToken::new();
    let sig = interrupt.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        sig.cancel();
    });

    let updated_scope = wiring.tool_scope().without_tool("ask_user");
    let headless_wiring = wiring
        .with_interaction_mode(agent::InteractionMode::Headless)
        .with_tool_scope(updated_scope)
        .with_background_task_auto_wake(false);

    match AgentHost::new_session_with_max_turns(
        cwd,
        sampler,
        permission,
        plan.resume_path,
        cli.max_turns,
        headless_wiring,
    )
    .await
    {
        Ok(handle) => {
            let mut stdout = io::stdout();
            let mut stderr = io::stderr();
            run_headless(handle, prompt, &mut stdout, &mut stderr, interrupt).await
        }
        Err(err) => {
            eprintln!("{err}");
            2
        }
    }
}

fn apply_cli_permission_flags(permission: &dyn PermissionHandle, cli: &Cli) {
    permission.set_bypass(cli.bypass);
    permission.set_auto_approve(cli.auto);
    permission.set_accept_edits(cli.accept_edits);
}

fn read_merged_prompt(cli_prompt: Option<String>) -> Result<String, String> {
    let stdin_is_tty = io::stdin().is_terminal();
    let stdin = if stdin_is_tty {
        String::new()
    } else {
        let mut buf = Vec::new();
        io::stdin()
            .read_to_end(&mut buf)
            .map_err(|e| e.to_string())?;
        String::from_utf8(buf).map_err(|_| "refusing to merge binary stdin".to_string())?
    };
    merge_stdin_prompt(cli_prompt, stdin_is_tty, &stdin)
}

pub mod acp_auth;

#[cfg(test)]
mod cli_auto_tests {
    use super::*;
    use clap::Parser;
    use shell::PermissionMode;

    #[test]
    fn tui_and_headless_auto_cli_flags_wire_permission_mode_exclusively() {
        let cli = Cli::try_parse_from(["tandrio", "--auto"]).expect("parse --auto");
        assert!(permission_conflict(&cli).is_none());
        let mode = permission_mode_from_cli(&cli);
        assert_eq!(mode, PermissionMode::Auto);

        let (tui_perm, _asks) = InteractivePermission::pair();
        apply_cli_permission_flags(tui_perm.as_ref(), &cli);
        assert!(tui_perm.auto_approve());
        assert!(!tui_perm.bypass());
        assert!(!tui_perm.accept_edits());

        let headless_perm = HeadlessPermission::new(cli.bypass);
        apply_cli_permission_flags(&headless_perm, &cli);
        assert!(headless_perm.auto_approve());
        assert!(!headless_perm.bypass());
        assert!(!headless_perm.accept_edits());
    }
}
