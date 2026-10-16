#[tokio::main]
async fn main() {
    let code = nanobuild::run_acp_helper().await;
    std::process::exit(code);
}
