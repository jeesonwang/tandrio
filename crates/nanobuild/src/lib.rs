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
mod tui;
mod ui;

use std::io::{self, IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agent::{AgentDefinition, PermissionMode};
use protocol::ProviderScope;
use sampler::{derive_provider_scope, SamplerConfig};
use shell::{AgentHost, SessionWiring};
use tokio_util::sync::CancellationToken;
use tools::PermissionHandle;

pub use cli::{
    launch_plan, lookup_resume_path, resolve_resume_path, resolve_session_id, Cli, LaunchPlan,
    ResumeError,
};
pub use config::{
    config_path, load_config, load_config_with_dir, load_model_catalog, load_provider_catalog,
    print_config_error, read_startup_model, resolve_model_token, session_policy_from_app_config,
    write_config_atomic, write_follow_up_behavior, write_skills_disabled, write_top_level_string,
    write_top_level_u8, AppConfig, ConfigDiagnostic, ConfigError, ConfigWriteError, EnvSnapshot,
    FollowUpBehavior, ModelCapabilities, ModelCatalogEntry, ModelCatalogLoad, ModelTokenError,
    ProviderCatalog, ProviderDefinition, ResolvedModel, RunEditCards, SkillsDisabledError,
    ThemePreference,
};
pub use headless::{merge_stdin_prompt, run_headless};
pub use input::{parse_input, split_continuation, InputPolicy, ParsedInput, SlashCommand};
pub use permission_headless::HeadlessPermission;
pub use permission_ui::{InteractivePermission, PermissionAsk};
pub use protocol::{default_auth_scheme, ApiBackend, AuthScheme};
pub use session_ui::{
    handle_clear, handle_exit, run_session_loop, run_session_ui, run_session_ui_with_input,
    run_session_ui_with_input_options, run_session_ui_with_options, ComposerDraft, InputEvent,
    PromptQueueView, QueuedKind, QueuedPromptView, SessionPickerEntry, SessionUiOptions,
    Submission,
};
pub use skills::SkillsConfig;

pub fn session_wiring_from_app_config(
    cfg: &AppConfig,
    cwd: &Path,
    provider_scope: ProviderScope,
) -> Result<SessionWiring, ConfigError> {
    let policy = session_policy_from_app_config(cfg, cwd)?;
    Ok(SessionWiring::new(provider_scope)
        .with_policy(policy)
        .with_mcp_servers(cfg.mcp_servers.clone())
        .with_skills(cfg.skills.clone()))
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
    let (file, config_dir) = match home.as_ref() {
        Some(dir) => {
            let path = config_path(dir);
            let parent = path.parent().map(PathBuf::from);
            (std::fs::read_to_string(&path).ok(), parent)
        }
        None => (None, None),
    };
    let cfg = match load_config_with_dir(&cli, &env, file.as_deref(), config_dir.as_deref()) {
        Ok(cfg) => cfg,
        Err(err) => {
            print_config_error(&err);
            return 2;
        }
    };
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

    let mut definition = AgentDefinition::builtin();
    if cli.accept_edits {
        definition.permission_mode = PermissionMode::AcceptEdits;
    }
    if cli.bypass {
        definition.permission_mode = PermissionMode::BypassPermissions;
    }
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
            let skill_user_dir = match std::env::var_os("NANOBUILD_HOME") {
                Some(path) if !path.is_empty() => Some(PathBuf::from(path)),
                _ => skill_home.as_ref().map(|dir| dir.join(".nanobuild")),
            };
            wiring.with_skill_roots(skill_user_dir, skill_home, config_dir)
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
        query_params: cfg.query_params,
        context_window: cfg.context_window,
        context_window_overridden: cfg.context_window_overridden,
        max_completion_tokens: cfg.max_completion_tokens,
        max_completion_tokens_overridden: cfg.max_completion_tokens_overridden,
        auto_compact_threshold_percent: cfg.auto_compact_threshold_percent,
        model_discovery: cfg.model_discovery,
        models_url: cfg.models_url,
        models_inherit_request_config: cfg.models_inherit_request_config,
        include_stream_options: cfg.include_stream_options,
        accepts_images: true,
        generation: 0,
        provider_scope,
    };

    if !plan.print {
        if !crate::tui::can_start_interactive_tui(
            io::stdin().is_terminal(),
            io::stdout().is_terminal(),
        ) {
            eprintln!("nanobuild interactive UI requires a TTY; use -p");
            return 2;
        }
        let (permission, asks) = InteractivePermission::pair();
        if cli.bypass {
            permission.set_bypass(true);
        }
        if cli.accept_edits {
            permission.set_accept_edits(true);
        }
        return run_session_ui_with_options(
            cwd,
            definition,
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

    let permission = Arc::new(HeadlessPermission::new(cli.bypass));
    if cli.accept_edits {
        permission.set_accept_edits(true);
    }
    let interrupt = CancellationToken::new();
    let sig = interrupt.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        sig.cancel();
    });

    match AgentHost::new_session_with_max_turns(
        cwd,
        definition,
        sampler,
        permission,
        plan.resume_path,
        cli.max_turns,
        wiring,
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
