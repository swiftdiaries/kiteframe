use kiteframe::{HarnessConfig, server};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    if let Some(version) = server::standalone_version(std::env::args_os()) {
        println!("{version}");
        return Ok(());
    }
    server::init_logging();
    server::run(HarnessConfig::from_env()?).await
}
