use clap::Parser;
use tandrio::{Cli, EnvSnapshot};

#[tokio::main]
async fn main() {
    let code = tandrio::run(Cli::parse(), EnvSnapshot::from_env(), dirs::home_dir()).await;
    std::process::exit(code);
}
