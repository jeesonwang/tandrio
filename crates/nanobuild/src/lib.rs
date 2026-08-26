mod cli;
mod config;
mod headless;
mod input;
mod permission_headless;
mod permission_ui;
mod session_ui;
mod tui;

use std::io::{self, IsTerminal, Read};
use std::path::PathBuf;
use std::sync::Arc;

use nanobuild_agent::{AgentDefinition, PermissionMode};
use nanobuild_sampler::{derive_provider_scope, SamplerConfig};
use nanobuild_shell::{AgentHost, SessionWiring};
use nanobuild_tools::PermissionHandle;
use tokio_util::sync::CancellationToken;

pub use cli::{
    launch_plan, lookup_resume_path, resolve_resume_path, resolve_session_id, Cli, LaunchPlan,
    ResumeError,
};
pub use config::{
    config_path, load_config, print_config_error, session_policy_from_app_config,
    write_config_atomic, AppConfig, ConfigError, EnvSnapshot,
};
pub use headless::{merge_stdin_prompt, run_headless};
pub use input::{parse_input, split_continuation, InputPolicy, ParsedInput, SlashCommand};
pub use nanobuild_types::{default_auth_scheme, ApiBackend, AuthScheme};
pub use permission_headless::HeadlessPermission;
pub use permission_ui::{InteractivePermission, PermissionAsk};
pub use session_ui::{
    handle_clear, handle_exit, resolve_slash_resume, run_session_loop,
    run_session_loop_with_factory, run_session_ui, run_session_ui_with_input,
    run_session_ui_with_input_options, run_session_ui_with_options, InputEvent, PreparedSession,
    PromptQueueView, SessionFactory, SessionUiOptions, TerminalEvents, UiOperation,
    UninstalledHandleGuard,
};
pub use tui::{NullView, SessionView, SystemKind};

/// Load config, resolve resume once, then branch on `-p` vs session UI.
pub async fn run(cli: Cli, env: EnvSnapshot, home: Option<PathBuf>) -> i32 {
    let file = home.as_ref().and_then(|dir| {
        let path = config_path(dir);
        std::fs::read_to_string(path).ok()
    });
    let cfg = match load_config(&cli, &env, file.as_deref()) {
        Ok(cfg) => cfg,
        Err(err) => {
            print_config_error(&err);
            return 2;
        }
    };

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
    let policy = match session_policy_from_app_config(&cfg, &cwd) {
        Ok(policy) => policy,
        Err(err) => {
            print_config_error(&err);
            return 2;
        }
    };
    let wiring = SessionWiring::new(provider_scope.clone()).with_policy(policy);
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
