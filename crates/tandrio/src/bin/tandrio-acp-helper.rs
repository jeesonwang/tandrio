#[tokio::main]
async fn main() {
    let code = tandrio::run_acp_helper().await;
    std::process::exit(code);
}
