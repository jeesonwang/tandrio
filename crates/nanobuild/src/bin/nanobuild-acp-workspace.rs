use clap::Parser;
#[tokio::main]
async fn main() {
    let args = nanobuild::acp_workspace_service::WorkspaceServiceArgs::parse();
    if let Err(error) = nanobuild::acp_workspace_service::run_stdio(args).await {
        eprintln!("nanobuild-acp-workspace: {error}");
        std::process::exit(1);
    }
}
