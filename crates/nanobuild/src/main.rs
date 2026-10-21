use clap::Parser;
use nanobuild::{Cli, EnvSnapshot};

fn main() {
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let pattern = args
        .iter()
        .filter(|arg| arg.as_os_str() == "--pattern-worker")
        .count();
    let terminal = args
        .iter()
        .filter(|arg| arg.as_os_str() == nanobuild::TERMINAL_LOGIN_ARG)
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
    std::process::exit(runtime_main());
}

fn terminal_main(args: &[std::ffi::OsString]) -> i32 {
    match nanobuild::normalize_terminal_args(args) {
        Ok(request) => nanobuild::run_masked_login(&request),
        Err(error) => {
            eprintln!("{error}");
            2
        }
    }
}

#[tokio::main]
async fn runtime_main() -> i32 {
    nanobuild::run(Cli::parse(), EnvSnapshot::from_env(), dirs::home_dir()).await
}
