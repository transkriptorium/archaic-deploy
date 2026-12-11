#[tokio::main]
async fn main() {
    let code = archaic_deploy_cli::run(std::env::args().collect(), &mut std::io::stdout()).await;
    std::process::exit(code);
}
