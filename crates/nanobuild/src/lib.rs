mod cli;
mod config;

use std::path::PathBuf;

pub use cli::{launch_plan, resolve_resume_path, Cli, LaunchPlan, ResumeError};
pub use config::{
    config_path, load_config, print_config_error, write_config_atomic, AppConfig, ConfigError,
    EnvSnapshot,
};
pub use nanobuild_types::{default_auth_scheme, ApiBackend, AuthScheme};

/// Load config, resolve resume once, then branch on `-p` vs session UI.
///
/// Task 17 wires `latest_session_path`; Task 16 stubs the two entry points.
#[allow(clippy::unused_async)]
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

    // Task 17: when `--continue`, resolve latest_session_path.
    let latest = None;
    let plan = match launch_plan(&cli, latest) {
        Ok(plan) => plan,
        Err(ResumeError::NotFound) => {
            eprintln!("no session to continue in this directory");
            return 2;
        }
    };

    let _cfg = cfg;
    if plan.print {
        println!("nanobuild print mode is not implemented yet");
    } else {
        println!("nanobuild session UI is not implemented yet");
    }
    0
}
