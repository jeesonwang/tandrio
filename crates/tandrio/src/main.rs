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
    if let Some(message) = tandrio::config_flag_conflict(&cli) {
        eprintln!("{message}");
        std::process::exit(2);
    }
    if let Some(message) = tandrio::provider_flag_conflict(&cli) {
        eprintln!("{message}");
        std::process::exit(2);
    }
    if let Some(message) = tandrio::worktree_conflict(&cli) {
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
    match runtime_main(cli) {
        tandrio::ProcessExit::Code(code) => std::process::exit(code),
        tandrio::ProcessExit::Sigpipe => terminate_with_sigpipe(),
    }
}

fn terminal_main(args: &[std::ffi::OsString]) -> i32 {
    tandrio::run_terminal_login(args)
}

fn runtime_main(cli: Cli) -> tandrio::ProcessExit {
    let interactive = !cli.acp && !cli.print && cli.command.is_none();
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("failed to start runtime: {error}");
            return tandrio::ProcessExit::Code(1);
        }
    };
    let exit = runtime.block_on(async {
        tandrio::run_standalone_exit(cli, EnvSnapshot::from_env(), dirs::home_dir()).await
    });
    if interactive {
        // Dropping a runtime otherwise waits forever for detached blocking I/O
        // even after the interactive shutdown deadline has expired.
        runtime.shutdown_timeout(std::time::Duration::from_millis(100));
    }
    exit
}

#[cfg(unix)]
fn terminate_with_sigpipe() -> ! {
    // SAFETY: `runtime_main` has already returned and dropped the Tokio runtime, so all
    // asynchronous shutdown and cleanup have completed. Restoring `SIG_DFL` and unblocking
    // `SIGPIPE` on the current thread ensures `raise(SIGPIPE)` terminates with signal 13 (141).
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        let mut set: libc::sigset_t = std::mem::zeroed();
        if libc::sigemptyset(&mut set) == 0 && libc::sigaddset(&mut set, libc::SIGPIPE) == 0 {
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
        }
        libc::raise(libc::SIGPIPE);
    }
    std::process::exit(128 + libc::SIGPIPE);
}

#[cfg(not(unix))]
fn terminate_with_sigpipe() -> ! {
    std::process::exit(1);
}
