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
mod question_ui;
mod rolling_log;
mod session_ui;
#[cfg(test)]
mod session_ui_tests;
mod settings_menu;
mod subagent_resolve;
mod tui;
mod ui;
mod worktree;

use std::io::{self, IsTerminal};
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
    acp_conflict, config_flag_conflict, launch_plan, login_conflict, lookup_resume_path,
    lookup_resume_path_in_tandrio_dir, permission_conflict, permission_mode_from_cli,
    provider_flag_conflict, resolve_resume_path, resolve_session_id, worktree_conflict, Cli,
    CliCommand, LaunchPlan, ResumeError, WorktreeCliArgs, WorktreeSubcommand,
};
pub use config::{
    config_path, emit_startup_config_diagnostic, load_acp_config, load_config,
    load_config_from_path, load_config_with_dir, load_model_catalog, load_provider_catalog,
    load_startup_config, print_config_error, read_startup_model, resolve_config_path,
    resolve_model_token, resolve_tandrio_dir, sanitize_config_diagnostic,
    session_policy_from_app_config, write_config_atomic, write_follow_up_behavior,
    write_skills_disabled, write_top_level_string, write_top_level_u8, write_worktree_clone_deps,
    write_worktree_mode, AcpConfig, AppConfig, ConfigDiagnostic, ConfigError, ConfigLocation,
    ConfigValueOrigin, ConfigWriteError, EnvSnapshot, FollowUpBehavior, HelperBinding,
    ModelCapabilities, ModelCatalogEntry, ModelCatalogLoad, ModelTokenError, ProcessEndpointInputs,
    ProviderCatalog, ProviderDefinition, ResolvedModel, RunEditCards, ShowTimestamps,
    SkillsDisabledError, StartupConfigDiagnostic, ThemePreference, WorkspaceProfileConfig,
    WorktreeConfig, WorktreePreference,
};
pub use headless::{
    merge_stdin_prompt, read_bounded_stdin, run_headless, run_headless_exit,
    run_headless_with_event_observer, run_headless_with_event_observer_exit, HeadlessExit,
    MAX_STDIN_PROMPT_BYTES,
};
pub use input::{parse_input, split_continuation, InputPolicy, ParsedInput, SlashCommand};
pub use permission_headless::HeadlessPermission;
pub use permission_ui::{InteractivePermission, PermissionAsk};
pub use protocol::{default_auth_scheme, ApiBackend, AuthScheme};
pub use question_ui::{InteractiveQuestion, QuestionAsk};
pub use session_ui::{
    handle_clear, handle_exit, input_event_channel, run_session_loop, run_session_ui_with_input,
    run_session_ui_with_input_options, run_session_ui_with_options, ComposerDraft, InputEvent,
    InputEventReceiver, InputEventSender, PromptQueueView, QueuedKind, QueuedPromptView,
    SessionPickerEntry, SessionUiOptions, Submission,
};
pub use skills::SkillsConfig;
pub use subagent_resolve::{resolve_child_config_with_live_policy, tighten_session_policy};

pub fn session_wiring_from_app_config(
    cfg: &AppConfig,
    cwd: &Path,
    provider_scope: ProviderScope,
) -> Result<SessionWiring, ConfigError> {
    let policy = session_policy_from_app_config(cfg, cwd)?;
    Ok(session_wiring_with_policy(cfg, provider_scope, policy)
        .with_restore_persisted_permission_mode(false))
}

pub fn interactive_session_wiring(wiring: SessionWiring) -> SessionWiring {
    wiring.with_session_creation_source(protocol::SessionCreationSource::Interactive)
}

pub fn headless_session_wiring(wiring: SessionWiring) -> SessionWiring {
    let updated_scope = wiring.tool_scope().without_tool("ask_user");
    wiring
        .with_interaction_mode(agent::InteractionMode::Headless)
        .with_session_creation_source(protocol::SessionCreationSource::Headless)
        .with_tool_scope(updated_scope)
        .with_background_task_auto_wake(false)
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
            headers: config::merge_headers(&provider.headers, &model.headers),
            header_values: sampler::HeaderValues::Config,
            command_cwd: None,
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
            headers: config::merge_headers(&provider.headers, &model.headers),
            header_values: sampler::HeaderValues::Config,
            command_cwd: None,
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
            header_values: sampler::HeaderValues::Config,
            command_cwd: None,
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
            "mcp server '{}': {} ({}). Check this server's entry under mcp_servers in config.toml.",
            diagnostic.server, diagnostic.error, diagnostic.field
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessExit {
    Code(i32),
    Sigpipe,
}

impl ProcessExit {
    pub fn into_exit_code(self) -> i32 {
        match self {
            Self::Code(code) => code,
            Self::Sigpipe => 1,
        }
    }
}

/// Load config, resolve resume once, then branch on `-p` vs session UI.
pub async fn run(cli: Cli, env: EnvSnapshot, home: Option<PathBuf>) -> i32 {
    run_with_tracing(cli, env, home, false)
        .await
        .into_exit_code()
}

/// Run the standalone binary with opt-in stderr diagnostics.
pub async fn run_standalone(cli: Cli, env: EnvSnapshot, home: Option<PathBuf>) -> i32 {
    run_standalone_exit(cli, env, home).await.into_exit_code()
}

/// Run the standalone binary and report whether `-p` terminated on a broken stdout pipe.
pub async fn run_standalone_exit(cli: Cli, env: EnvSnapshot, home: Option<PathBuf>) -> ProcessExit {
    run_with_tracing(cli, env, home, true).await
}

async fn run_with_tracing(
    cli: Cli,
    env: EnvSnapshot,
    home: Option<PathBuf>,
    standalone: bool,
) -> ProcessExit {
    if let Some(message) = permission_conflict(&cli) {
        eprintln!("{message}");
        return ProcessExit::Code(2);
    }
    if let Some(message) = config_flag_conflict(&cli) {
        eprintln!("{message}");
        return ProcessExit::Code(2);
    }
    if let Some(message) = provider_flag_conflict(&cli) {
        eprintln!("{message}");
        return ProcessExit::Code(2);
    }
    if let Some(message) = login_conflict(&cli) {
        eprintln!("{message}");
        return ProcessExit::Code(2);
    }
    if let Some(message) = worktree_conflict(&cli) {
        eprintln!("{message}");
        return ProcessExit::Code(2);
    }
    let tandrio_dir = config::resolve_tandrio_dir(&env, home.as_deref());
    if let Some(CliCommand::Worktree(wt_args)) = cli.command {
        let mut stdout = io::stdout();
        let mut stderr = io::stderr();
        return ProcessExit::Code(run_worktree_cli_in_tandrio_dir(
            wt_args,
            tandrio_dir,
            &mut stdout,
            &mut stderr,
        ));
    }
    if cli.acp_login {
        return ProcessExit::Code(acp_login::run_public_login(&cli));
    }
    if cli.acp || cli.acp_state_dir.is_some() {
        return ProcessExit::Code(acp_factory::run_acp(cli, env, home).await);
    }
    let active_config_path = tandrio_dir.as_ref().map(|dir| dir.join("config.toml"));
    let config_dir = tandrio_dir.clone();
    let cfg = match config::load_startup_for_display(&cli, &env, home.as_deref()) {
        Ok(cfg) => cfg,
        Err(err) => {
            err.emit(&mut io::stderr().lock());
            return ProcessExit::Code(2);
        }
    };
    if standalone || cli.log_file.is_some() {
        if let Err(err) = acp_factory::install_standalone_tracing(
            &cfg,
            cli.log_file.as_deref(),
            cli.print,
            tandrio_dir.as_deref(),
        ) {
            eprintln!("{err}");
            return ProcessExit::Code(2);
        }
    }
    print_mcp_diagnostics(&cfg.mcp_diagnostics);

    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(err) => {
            eprintln!("cannot open the current directory: {err}. Change to an accessible directory and retry.");
            return ProcessExit::Code(2);
        }
    };

    let resume_path =
        match cli::lookup_resume_path_in_tandrio_dir(tandrio_dir.as_deref(), &cwd, &cli.resume) {
            Ok(path) => path,
            Err(ResumeError::NotFound) => {
                eprintln!("{}", ResumeError::NotFound);
                return ProcessExit::Code(2);
            }
            Err(err) => {
                eprintln!("{err}");
                return ProcessExit::Code(2);
            }
        };
    let plan = LaunchPlan {
        print: cli.print,
        resume_path,
    };

    if !plan.print
        && !crate::tui::can_start_interactive_tui(
            io::stdin().is_terminal(),
            io::stdout().is_terminal(),
        )
    {
        eprintln!("tandrio interactive UI requires a TTY; use -p");
        return ProcessExit::Code(2);
    }

    let headless_prompt = if plan.print {
        match read_merged_prompt(cli.prompt.clone()) {
            Ok(prompt) => Some(prompt),
            Err(err) => {
                eprintln!("{err}");
                return ProcessExit::Code(2);
            }
        }
    } else {
        None
    };

    let (effective_cwd, startup_worktree_rollback, startup_notices) = if cli.worktree {
        let Some(ref data_dir) = tandrio_dir else {
            eprintln!("cannot create worktree: home directory unavailable. Set HOME or run without --worktree.");
            return ProcessExit::Code(2);
        };
        let worktrees_base = data_dir.join("worktrees");
        let source_cwd = cwd.clone();
        let clone_deps = cfg.worktree.clone_deps;
        let wt_res = tokio::task::spawn_blocking(move || {
            let dirty = worktree::is_git_dirty(&source_cwd);
            worktree::create_detached_worktree_with_options(
                &worktrees_base,
                &source_cwd,
                clone_deps,
            )
            .map(|created| (created, dirty))
        })
        .await;
        let (created, source_dirty) = match wt_res {
            Ok(Ok(pair)) => pair,
            Ok(Err(err)) => {
                eprintln!("{err}");
                return ProcessExit::Code(2);
            }
            Err(err) => {
                eprintln!("worktree task failed: {err}. Check git worktree list before retrying.");
                return ProcessExit::Code(2);
            }
        };
        let clean_cmd = worktree::shell_quote_path(&created.root);
        let dirty_note = if source_dirty {
            format!(" · uncommitted changes stay in {}", cwd.display())
        } else {
            String::new()
        };
        let mut notices = vec![format!(
            "Started in worktree {} (return from {} via /resume; cleanup: `git worktree remove {clean_cmd}`{dirty_note})",
            created.cwd.display(),
            cwd.display()
        )];
        for warning in created.setup.warnings {
            notices.push(format!("worktree warning: {warning}"));
        }
        let rollback = (created.source_root, created.root);
        (created.cwd, Some(rollback), notices)
    } else {
        (cwd, None, Vec::new())
    };

    let rollback_startup_worktree = |rollback: Option<(PathBuf, PathBuf)>| async move {
        if let Some((source_root, wt_root)) = rollback {
            match tokio::task::spawn_blocking(move || {
                worktree::remove_worktree(&source_root, &wt_root)
            })
            .await
            {
                Ok(Ok(())) => None,
                Ok(Err(err)) => Some(err),
                Err(err) => Some(format!("worktree rollback task failed: {err}")),
            }
        } else {
            None
        }
    };

    let provider_scope =
        match derive_provider_scope(cfg.api, None, cfg.model.clone(), &cfg.base_url) {
            Ok(scope) => scope,
            Err(err) => {
                if let Some(cleanup_err) =
                    rollback_startup_worktree(startup_worktree_rollback).await
                {
                    eprintln!("{err} (worktree cleanup unconfirmed: {cleanup_err})");
                } else {
                    eprintln!("{err}");
                }
                return ProcessExit::Code(2);
            }
        };
    let wiring = match session_wiring_from_app_config(&cfg, &effective_cwd, provider_scope.clone())
    {
        Ok(wiring) => {
            let skill_home = home.clone().or_else(dirs::home_dir);
            let skill_user_dir = tandrio_dir
                .clone()
                .or_else(|| skill_home.as_ref().map(|dir| dir.join(".tandrio")));
            let trust_source = Arc::new(config::UserWorkspaceTrustSource::new(
                active_config_path.clone(),
            ));
            wiring
                .with_permission_mode(permission_mode_from_cli(&cli))
                .with_workspace_trust_source(trust_source)
                .with_skill_roots(skill_user_dir, skill_home, config_dir)
        }
        Err(err) => {
            emit_startup_config_diagnostic(&err, false, &mut io::stderr().lock());
            if let Some(cleanup_err) = rollback_startup_worktree(startup_worktree_rollback).await {
                eprintln!("worktree cleanup unconfirmed: {cleanup_err}");
            }
            return ProcessExit::Code(2);
        }
    };
    let sampler = SamplerConfig {
        base_url: cfg.base_url,
        api_key: cfg.api_key,
        model: cfg.model,
        api_backend: cfg.api,
        auth_scheme: cfg.auth,
        headers: cfg.headers,
        header_values: sampler::HeaderValues::Config,
        command_cwd: Some(effective_cwd.clone()),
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
        let (permission, asks) = InteractivePermission::pair();
        apply_cli_permission_flags(permission.as_ref(), &cli);
        let endpoint_inputs = config::ProcessEndpointInputs::from_startup(&cli, &env);
        let code = run_session_ui_with_options(
            effective_cwd,
            sampler,
            permission,
            asks,
            SessionUiOptions {
                resume_path: plan.resume_path,
                first_prompt: cli.prompt,
                max_turns: cli.max_turns,
                wiring: interactive_session_wiring(wiring.clone()),
                config_path: active_config_path,
                follow_up_behavior: cfg.follow_up_behavior,
                theme: cfg.theme,
                run_edit_cards: cfg.run_edit_cards,
                show_timestamps: cfg.show_timestamps,
                provider_catalog: Some(cfg.catalog.clone()),
                endpoint_override_notice: cfg.endpoint_override_notice,
                endpoint_inputs,
                writable_roots: cfg.writable_roots.clone(),
                worktree: cfg.worktree,
                startup_notices,
                startup_worktree_rollback,
            },
        )
        .await;
        return ProcessExit::Code(code);
    }

    let prompt = headless_prompt.expect("headless prompt prepared when plan.print");
    for warning in &cfg.catalog.warnings {
        eprintln!("warning: {}", config::catalog_warning(warning));
    }

    let permission = Arc::new(HeadlessPermission::new(cli.bypass));
    apply_cli_permission_flags(permission.as_ref(), &cli);
    let interrupt = CancellationToken::new();
    let sig = interrupt.clone();
    let sig_task = tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            let mut sigterm = signal(SignalKind::terminate()).ok();
            let mut sighup = signal(SignalKind::hangup()).ok();
            let mut sigint = signal(SignalKind::interrupt()).ok();
            async fn next_term_signal(
                sigterm: &mut Option<tokio::signal::unix::Signal>,
                sighup: &mut Option<tokio::signal::unix::Signal>,
                sigint: &mut Option<tokio::signal::unix::Signal>,
            ) -> i32 {
                let term = async {
                    match sigterm.as_mut() {
                        Some(s) => s.recv().await,
                        None => std::future::pending().await,
                    }
                };
                let hup = async {
                    match sighup.as_mut() {
                        Some(s) => s.recv().await,
                        None => std::future::pending().await,
                    }
                };
                let int = async {
                    match sigint.as_mut() {
                        Some(s) => s.recv().await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    Some(()) = term => libc::SIGTERM,
                    Some(()) = hup => libc::SIGHUP,
                    Some(()) = int => libc::SIGINT,
                    else => std::future::pending().await,
                }
            }
            let _first = next_term_signal(&mut sigterm, &mut sighup, &mut sigint).await;
            sig.cancel();
            let second = next_term_signal(&mut sigterm, &mut sighup, &mut sigint).await;
            unsafe {
                libc::signal(second, libc::SIG_DFL);
                let mut set: libc::sigset_t = std::mem::zeroed();
                if libc::sigemptyset(&mut set) == 0 && libc::sigaddset(&mut set, second) == 0 {
                    libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
                }
                libc::raise(second);
            }
            std::process::exit(128 + second);
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
            sig.cancel();
            let _ = tokio::signal::ctrl_c().await;
            std::process::exit(130);
        }
    });

    let headless_wiring = headless_session_wiring(wiring);

    let exit = match AgentHost::new_session_with_max_turns(
        effective_cwd,
        sampler,
        permission,
        plan.resume_path,
        cli.max_turns,
        headless_wiring,
    )
    .await
    {
        Ok(handle) => {
            for notice in &startup_notices {
                eprintln!("{notice}");
            }
            let mut stdout = io::stdout();
            let mut stderr = io::stderr();
            match run_headless_exit(handle, prompt, &mut stdout, &mut stderr, interrupt).await {
                HeadlessExit::Code(code) => ProcessExit::Code(code),
                HeadlessExit::BrokenPipe => ProcessExit::Sigpipe,
            }
        }
        Err(err) => {
            if let Some(cleanup_err) = rollback_startup_worktree(startup_worktree_rollback).await {
                eprintln!("{err} (worktree cleanup unconfirmed: {cleanup_err})");
            } else {
                eprintln!("{err}");
            }
            ProcessExit::Code(2)
        }
    };
    sig_task.abort();
    exit
}

pub fn run_worktree_cli_to(
    args: WorktreeCliArgs,
    home: Option<PathBuf>,
    stdout: &mut impl io::Write,
    stderr: &mut impl io::Write,
) -> i32 {
    run_worktree_cli_in_tandrio_dir(args, home.map(|dir| dir.join(".tandrio")), stdout, stderr)
}

fn run_worktree_cli_in_tandrio_dir(
    args: WorktreeCliArgs,
    tandrio_dir: Option<PathBuf>,
    stdout: &mut impl io::Write,
    stderr: &mut impl io::Write,
) -> i32 {
    let Some(tandrio_dir) = tandrio_dir else {
        let _ = writeln!(stderr, "cannot locate home directory for managed worktrees");
        return 2;
    };
    match args.command {
        WorktreeSubcommand::List { json } => match worktree::list_managed_worktrees(&tandrio_dir) {
            Ok(entries) => {
                let text = if json {
                    match serde_json::to_string_pretty(&entries) {
                        Ok(s) => s,
                        Err(err) => {
                            let _ = writeln!(stderr, "failed to serialize worktree list: {err}");
                            return 1;
                        }
                    }
                } else {
                    worktree::format_worktree_list(&entries)
                };
                if let Err(err) = writeln!(stdout, "{text}") {
                    if err.kind() == io::ErrorKind::BrokenPipe {
                        return 0;
                    }
                    let _ = writeln!(stderr, "failed to write output: {err}");
                    return 1;
                }
                0
            }
            Err(err) => {
                let _ = writeln!(stderr, "{err}");
                1
            }
        },
        WorktreeSubcommand::Prune { dry_run, json } => {
            match worktree::prune_managed_worktrees(&tandrio_dir, dry_run) {
                Ok(report) => {
                    let has_failures = !report.failed.is_empty();
                    let text = if json {
                        match serde_json::to_string_pretty(&report) {
                            Ok(s) => s,
                            Err(err) => {
                                let _ = writeln!(stderr, "failed to serialize prune report: {err}");
                                return 1;
                            }
                        }
                    } else {
                        worktree::format_prune_report(&report)
                    };
                    if let Err(err) = writeln!(stdout, "{text}") {
                        if err.kind() == io::ErrorKind::BrokenPipe {
                            return if has_failures { 1 } else { 0 };
                        }
                        let _ = writeln!(stderr, "failed to write output: {err}");
                        return 1;
                    }
                    if has_failures {
                        1
                    } else {
                        0
                    }
                }
                Err(err) => {
                    let _ = writeln!(stderr, "{err}");
                    1
                }
            }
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
        headless::read_bounded_stdin(io::stdin().lock(), headless::MAX_STDIN_PROMPT_BYTES)?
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

#[cfg(test)]
mod header_route_tests {
    use super::*;
    use clap::Parser;
    use sampler::{scripted_handle, HeaderValues, ScriptedResponse};
    use shell::sampler_config_from_route;
    use std::collections::BTreeMap;
    use tools::AtomicPermission;

    use crate::session_ui::{handle_model_command, RouteMemory, StatusSnapshot};
    use crate::tui::NullView;
    use crate::ui::PromptQueueView;

    fn status_for(route: &RouteSnapshot, small_model: SmallModelRoute) -> StatusSnapshot {
        StatusSnapshot {
            model: route.model_id.clone(),
            route_name: route.route_name.clone(),
            model_id: route.model_id.clone(),
            reasoning: route.reasoning,
            thinking: route.startup_thinking,
            effort_auto: false,
            thinking_map: route.thinking_map.clone(),
            accepts_images: route.endpoint.accepts_images,
            max_completion_tokens: route.endpoint.max_completion_tokens,
            used_tokens: None,
            cache_usage: Default::default(),
            prompt_cache_enabled: route.endpoint.prompt_cache.enabled,
            context_window: route
                .endpoint
                .context_window_overridden
                .then_some(route.endpoint.context_window)
                .filter(|&w| w > 0),
            auto_compact_threshold_percent: 85,
            base_url: route.endpoint.base_url.clone(),
            small_model,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn headers_catalog_and_small_model_routes_merge_config() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.toml");
        let initial = r#"
provider = "relay"
model = "m1"

[[providers]]
id = "relay"
api = "chat_completions"
base_url = "https://relay.example/v1"
auth = "none"
model_discovery = false
headers = { "X-Provider" = "p-val", "X-Override" = "from-provider" }

[[providers.models]]
id = "m1"
headers = { "x-override" = "from-m1", "X-M1" = "only-m1" }

[[providers.models]]
id = "m2"
headers = { "x-override" = "from-m2", "X-M2" = "only-m2" }

[small_model]
provider = "relay"
model = "m2"
"#;
        std::fs::write(&cfg_path, initial).unwrap();

        let cli = Cli::try_parse_from(["tandrio"]).unwrap();
        let cfg = load_config_from_path(&cli, &EnvSnapshot::default(), &cfg_path).unwrap();

        let expected_m1 = vec![
            ("x-override".to_string(), "from-m1".to_string()),
            ("X-Provider".to_string(), "p-val".to_string()),
            ("X-M1".to_string(), "only-m1".to_string()),
        ];
        let expected_m2 = vec![
            ("x-override".to_string(), "from-m2".to_string()),
            ("X-Provider".to_string(), "p-val".to_string()),
            ("X-M2".to_string(), "only-m2".to_string()),
        ];

        // 1. Startup route, catalog_route_snapshot, and [small_model] merge headers and use Config mode.
        let startup = startup_route_from_config(&cfg);
        assert_eq!(startup.endpoint.header_values, HeaderValues::Config);
        assert_eq!(startup.endpoint.headers, expected_m1);

        let relay = &cfg.catalog.providers[0];
        let cat_m1 = catalog_route_snapshot(&cfg, relay, &relay.models[0], true);
        let cat_m2 = catalog_route_snapshot(&cfg, relay, &relay.models[1], false);
        assert_eq!(cat_m1.endpoint.header_values, HeaderValues::Config);
        assert_eq!(cat_m1.endpoint.headers, expected_m1);
        assert_eq!(cat_m2.endpoint.header_values, HeaderValues::Config);
        assert_eq!(cat_m2.endpoint.headers, expected_m2);

        let small_route = cfg.small_model.clone().expect("small_model configured");
        assert_eq!(small_route.route_name, "relay");
        assert_eq!(small_route.model_id, "m2");
        assert_eq!(small_route.endpoint.header_values, HeaderValues::Config);
        assert_eq!(small_route.endpoint.headers, expected_m2);

        // 2. Rebuild catalog via /model and switch to m2.
        let mut catalog = cfg.catalog.clone();
        let wiring = session_wiring_from_app_config(
            &cfg,
            dir.path(),
            ProviderScope::new(cfg.api, cfg.route_name.clone(), cfg.model.clone()),
        )
        .unwrap()
        .with_sampler_override(scripted_handle(vec![ScriptedResponse::HangUntilCancel]).0);
        let route = wiring.routing().active_route.clone().unwrap();
        let sampler = sampler_config_from_route(&route, 85).unwrap();
        assert_eq!(sampler.header_values, HeaderValues::Config);
        assert_eq!(sampler.headers, expected_m1);

        let mut memory = RouteMemory::from_wiring(&wiring, &sampler);
        memory.endpoint_inputs = ProcessEndpointInputs::from_startup(&cli, &EnvSnapshot::default());
        let mut status = status_for(&route, wiring.small_model().clone());
        let parent_path = dir.path().join("parent.jsonl");
        std::fs::write(&parent_path, "").unwrap();
        let handle = AgentHost::new_session(
            dir.path().to_path_buf(),
            sampler,
            Arc::new(AtomicPermission::deny_by_default()),
            Some(parent_path),
            wiring,
        )
        .await
        .unwrap();

        let updated = r#"
provider = "relay"
model = "m1"

[[providers]]
id = "relay"
api = "chat_completions"
base_url = "https://relay.example/v1"
auth = "none"
model_discovery = false
headers = { "X-Provider" = "p-reloaded", "X-Override" = "from-provider" }

[[providers.models]]
id = "m1"
headers = { "x-override" = "from-m1", "X-M1" = "only-m1" }

[[providers.models]]
id = "m2"
headers = { "x-override" = "from-m2-reloaded", "X-M2" = "only-m2", "X-Extra" = "new" }
"#;
        std::fs::write(&cfg_path, updated).unwrap();
        let mut view = NullView::default();
        let queue = PromptQueueView::default();
        handle_model_command(
            &handle,
            None,
            &queue,
            &None,
            &None,
            &None,
            &None,
            Some(&cfg_path),
            &mut catalog,
            &mut memory,
            &mut status,
            &mut view,
        )
        .await;
        handle_model_command(
            &handle,
            Some("relay/m2".into()),
            &queue,
            &None,
            &None,
            &None,
            &None,
            Some(&cfg_path),
            &mut catalog,
            &mut memory,
            &mut status,
            &mut view,
        )
        .await;

        let expected_m2_reloaded = vec![
            ("x-override".to_string(), "from-m2-reloaded".to_string()),
            ("X-Provider".to_string(), "p-reloaded".to_string()),
            ("X-Extra".to_string(), "new".to_string()),
            ("X-M2".to_string(), "only-m2".to_string()),
        ];
        let switched_snap = handle.snapshot_for_subagent().await.unwrap();
        assert_eq!(switched_snap.route.model_id, "m2");
        assert_eq!(
            switched_snap.route.endpoint.header_values,
            HeaderValues::Config
        );
        assert_eq!(switched_snap.route.endpoint.headers, expected_m2_reloaded);
        assert_eq!(
            memory.configuration_for_call(false).chosen.endpoint.headers,
            expected_m2_reloaded
        );
        assert_eq!(
            memory
                .configuration_for_call(false)
                .chosen
                .endpoint
                .header_values,
            HeaderValues::Config
        );

        // 3a. Removing config triggers current-only fallback keeping Config mode and m2's headers.
        std::fs::remove_file(&cfg_path).unwrap();
        handle_model_command(
            &handle,
            None,
            &queue,
            &None,
            &None,
            &None,
            &None,
            Some(&cfg_path),
            &mut catalog,
            &mut memory,
            &mut status,
            &mut view,
        )
        .await;
        let fallback_routes = memory.routes();
        assert_eq!(fallback_routes.len(), 1);
        assert_eq!(
            fallback_routes[0].endpoint.header_values,
            HeaderValues::Config
        );
        assert_eq!(fallback_routes[0].endpoint.headers, expected_m2_reloaded);
        let after_fallback = handle.snapshot_for_subagent().await.unwrap();
        assert_eq!(
            after_fallback.route.endpoint.header_values,
            HeaderValues::Config
        );
        assert_eq!(after_fallback.route.endpoint.headers, expected_m2_reloaded);
        let _ = handle.shutdown().await;

        // 3b. Current-only fallback with a Literal active route preserves raw headers and Literal mode.
        let lit_dir = tempfile::tempdir().unwrap();
        let missing_cfg = lit_dir.path().join("missing.toml");
        let literal_headers = vec![
            ("X-Raw".to_string(), "!echo must-not-run".to_string()),
            ("X-Env".to_string(), "TANDRIO_UNSET_VAR".to_string()),
        ];
        let lit_scope = ProviderScope::new(ApiBackend::ChatCompletions, "acp-overlay", "overlay-m");
        let lit_route = RouteSnapshot {
            route_name: "acp-overlay".into(),
            model_id: "overlay-m".into(),
            endpoint: EndpointUpdate {
                base_url: "https://overlay.example/v1".into(),
                api_key: None,
                api_backend: ApiBackend::ChatCompletions,
                auth_scheme: AuthScheme::None,
                headers: literal_headers.clone(),
                header_values: HeaderValues::Literal,
                command_cwd: None,
                query_params: Vec::new(),
                model: "overlay-m".into(),
                context_window: 128_000,
                max_completion_tokens: 4096,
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
                accepts_images: false,
            },
            parallel_tool_calls: None,
            reasoning: false,
            startup_thinking: None,
            thinking_map: BTreeMap::new(),
        };
        let lit_sampler = sampler_config_from_route(&lit_route, 85).unwrap();
        let lit_live = Arc::new(Mutex::new(lit_route.clone()));
        let lit_wiring = SessionWiring::new(lit_scope)
            .with_storage(chat::SessionStorageLayout {
                root: lit_dir.path().join("storage"),
            })
            .with_route_catalog(vec![lit_route.clone()], protocol::ThinkingLevel::Medium)
            .with_route_slots(lit_route.clone(), lit_live)
            .with_active_route(lit_route.clone())
            .with_sampler_override(scripted_handle(vec![ScriptedResponse::HangUntilCancel]).0);
        let mut lit_memory = RouteMemory::from_wiring(&lit_wiring, &lit_sampler);
        let mut lit_status = status_for(&lit_route, SmallModelRoute::Unconfigured);
        let mut lit_catalog = ProviderCatalog {
            prompt_cache_enabled: true,
            providers: Vec::new(),
            warnings: Vec::new(),
            default_thinking_level: protocol::ThinkingLevel::Medium,
            implicit_context_window: None,
            implicit_max_completion_tokens: None,
        };
        let lit_handle = AgentHost::new_session(
            lit_dir.path().to_path_buf(),
            lit_sampler,
            Arc::new(AtomicPermission::deny_by_default()),
            None,
            lit_wiring,
        )
        .await
        .unwrap();
        handle_model_command(
            &lit_handle,
            None,
            &queue,
            &None,
            &None,
            &None,
            &None,
            Some(&missing_cfg),
            &mut lit_catalog,
            &mut lit_memory,
            &mut lit_status,
            &mut view,
        )
        .await;
        let lit_routes = lit_memory.routes();
        assert_eq!(lit_routes.len(), 1);
        assert_eq!(lit_routes[0].endpoint.header_values, HeaderValues::Literal);
        assert_eq!(lit_routes[0].endpoint.headers, literal_headers);
        let lit_after = lit_handle.config_snapshot().await.unwrap();
        assert_eq!(
            lit_after.route.endpoint.header_values,
            HeaderValues::Literal
        );
        assert_eq!(lit_after.route.endpoint.headers, literal_headers);
        let _ = lit_handle.shutdown().await;
    }
}

#[cfg(test)]
mod cli_worktree_tests {
    use super::*;
    use clap::Parser;
    use std::process::Command;

    #[test]
    fn worktree_cli_subcommands_list_and_prune_without_config() {
        let home = tempfile::tempdir().unwrap();
        let repo_dir = tempfile::tempdir().unwrap();
        let repo = repo_dir.path().join("demo");
        std::fs::create_dir_all(&repo).unwrap();
        Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["init"])
            .output()
            .unwrap();
        Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["config", "user.name", "Test"])
            .output()
            .unwrap();
        Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["config", "user.email", "t@example.com"])
            .output()
            .unwrap();
        std::fs::write(repo.join("a.txt"), "hi\n").unwrap();
        Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["add", "."])
            .output()
            .unwrap();
        Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["commit", "-m", "init"])
            .output()
            .unwrap();

        let wt_base = home.path().join(".tandrio").join("worktrees");
        let created = worktree::create_detached_worktree_with_options(&wt_base, &repo, false)
            .expect("create worktree");

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let list_cli = Cli::try_parse_from(["tandrio", "worktree", "list", "--json"]).unwrap();
        let Some(CliCommand::Worktree(list_args)) = list_cli.command else {
            panic!("expected worktree list");
        };
        let code = run_worktree_cli_to(
            list_args,
            Some(home.path().to_path_buf()),
            &mut stdout,
            &mut stderr,
        );
        assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&stderr));
        let json_out = String::from_utf8(stdout).unwrap();
        assert!(
            json_out.contains(&created.root.display().to_string()),
            "{json_out}"
        );

        let mut p_out = Vec::new();
        let mut p_err = Vec::new();
        let prune_cli = Cli::try_parse_from(["tandrio", "worktree", "prune", "--json"]).unwrap();
        let Some(CliCommand::Worktree(prune_args)) = prune_cli.command else {
            panic!("expected worktree prune");
        };
        let code = run_worktree_cli_to(
            prune_args,
            Some(home.path().to_path_buf()),
            &mut p_out,
            &mut p_err,
        );
        assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&p_err));
        assert!(
            !created.root.exists(),
            "orphan clean worktree must be pruned"
        );
    }

    #[tokio::test]
    async fn cli_worktree_flag_outside_git_repo_fails_without_creating_worktrees() {
        let plain = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let worktrees_dir = home.path().join(".tandrio").join("worktrees");
        let source_cwd = plain.path().to_path_buf();
        let err = tokio::task::spawn_blocking(move || {
            worktree::create_detached_worktree_with_options(&worktrees_dir, &source_cwd, true)
        })
        .await
        .unwrap()
        .expect_err("plain dir must fail");
        assert!(err.contains("not in a git repository"), "{err}");
    }
}
