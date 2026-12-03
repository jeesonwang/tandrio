use clap::Parser;
use tandrio::{Cli, EnvSnapshot};

fn main() {
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let pattern = args
        .iter()
        .filter(|arg| arg.as_os_str() == "--pattern-worker")
        .count();
    let terminal = args
        .iter()
        .filter(|arg| arg.as_os_str() == tandrio::TERMINAL_LOGIN_ARG)
        .count();
    if pattern > 1 || terminal > 1 || (pattern > 0 && terminal > 0) {
        eprintln!("conflicting private workers");
        std::process::exit(2);
    }
    if pattern > 0 {
        if args.get(1).map(std::ffi::OsString::as_os_str)
            != Some(std::ffi::OsStr::new("--pattern-worker"))
        {
            eprintln!("invalid pattern worker invocation");
            std::process::exit(2);
        }
        std::process::exit(tools::run_pattern_worker());
    }
    if terminal > 0 {
        std::process::exit(terminal_main(&args));
    }
    if let Ok(path) = std::env::current_exe() {
        tools::interaction::set_pattern_worker(path);
    }
    let cli = Cli::parse();
    if let Some(message) = tandrio::permission_conflict(&cli) {
        eprintln!("{message}");
        std::process::exit(2);
    }
    if cli.acp_login {
        if let Some(message) = tandrio::login_conflict(&cli) {
            eprintln!("{message}");
            std::process::exit(2);
        }
        std::process::exit(tandrio::run_public_login(&cli));
    }
    std::process::exit(runtime_main(cli));
}

fn terminal_main(args: &[std::ffi::OsString]) -> i32 {
    tandrio::run_terminal_login(args)
}

#[tokio::main]
async fn runtime_main(cli: Cli) -> i32 {
    tandrio::run_standalone(cli, EnvSnapshot::from_env(), dirs::home_dir()).await
}
