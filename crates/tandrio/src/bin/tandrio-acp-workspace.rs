use clap::Parser;
#[tokio::main]
async fn main() {
    let args = tandrio::acp_workspace_service::WorkspaceServiceArgs::parse();
    if let Err(error) = tandrio::acp_workspace_service::run_stdio(args).await {
        eprintln!("tandrio-acp-workspace: {error}");
        std::process::exit(1);
    }
}
