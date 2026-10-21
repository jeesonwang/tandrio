use clap::Parser;
use nanobuild::{Cli, EnvSnapshot};

fn main() {
    if std::env::args().nth(1).as_deref() == Some("--pattern-worker") {
        std::process::exit(tools::run_pattern_worker());
    }
    if let Ok(path) = std::env::current_exe() {
        tools::interaction::set_pattern_worker(path);
    }
    std::process::exit(runtime_main());
}

#[tokio::main]
async fn runtime_main() -> i32 {
    nanobuild::run(Cli::parse(), EnvSnapshot::from_env(), dirs::home_dir()).await
}
