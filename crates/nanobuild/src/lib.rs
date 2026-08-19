mod cli;
mod config;
mod headless;
mod input;
mod permission_headless;
mod permission_ui;
mod session_ui;

use std::io::{self, IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nanobuild_agent::{AgentDefinition, PermissionMode};
use nanobuild_sampler::SamplerConfig;
use nanobuild_shell::AgentHost;
use tokio_util::sync::CancellationToken;

pub use cli::{launch_plan, resolve_resume_path, Cli, LaunchPlan, ResumeError};
pub use config::{
    config_path, load_config, print_config_error, write_config_atomic, AppConfig, ConfigError,
    EnvSnapshot,
};
pub use headless::{merge_stdin_prompt, run_headless};
pub use input::{parse_input, split_continuation, InputPolicy, ParsedInput, SlashCommand};
pub use nanobuild_types::{default_auth_scheme, ApiBackend, AuthScheme};
pub use permission_headless::HeadlessPermission;
pub use permission_ui::{InteractivePermission, PermissionAsk};
pub use session_ui::{
    handle_clear, handle_exit, run_session_loop, run_session_ui, run_session_ui_with_input,
    run_session_ui_with_input_options, run_session_ui_with_options, InputEvent, SessionUiOptions,
};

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

    let latest = if cli.r#continue {
        match lookup_latest_session(home.as_deref()) {
            Ok(path) => path,
            Err(err) => {
                eprintln!("{err}");
                return 2;
            }
        }
    } else {
        None
    };
    let plan = match launch_plan(&cli, latest) {
        Ok(plan) => plan,
        Err(ResumeError::NotFound) => {
            eprintln!("no session to continue in this directory");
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

    let mut definition = AgentDefinition::builtin();
    if cli.yes {
        definition.permission_mode = PermissionMode::BypassPermissions;
    }
    let sampler = SamplerConfig {
        base_url: cfg.base_url,
        api_key: cfg.api_key,
        model: cfg.model,
        api_backend: cfg.api,
        auth_scheme: cfg.auth,
    };

    if !plan.print {
        let (permission, asks) = InteractivePermission::pair();
        if cli.yes {
            permission.set_bypass(true);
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

    let permission = Arc::new(HeadlessPermission::new(cli.yes));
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

fn lookup_latest_session(home: Option<&Path>) -> Result<Option<PathBuf>, String> {
    let Some(home) = home else {
        return Ok(None);
    };
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let dir = nanobuild_chat::sessions_dir(home, &cwd).map_err(|e| e.to_string())?;
    nanobuild_chat::latest_session_path(&dir).map_err(|e| e.to_string())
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
