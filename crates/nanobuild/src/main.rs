use clap::Parser;
use nanobuild::{Cli, EnvSnapshot};

#[tokio::main]
async fn main() {
    let code = nanobuild::run(Cli::parse(), EnvSnapshot::from_env(), dirs::home_dir()).await;
    std::process::exit(code);
}
