use clap::Parser;
use std::path::PathBuf;

/// Passes notices of Spaces on to Apple and Google, for phones that agreed to it. It cannot read
/// them.
#[derive(Parser)]
#[command(version)]
struct Args {
    /// Where it listens, what it may use at Apple and Google, and where it keeps its state.
    #[arg(long, value_name = "FILE")]
    config: PathBuf,
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let args = Args::parse();
    let config = sei_push::Config::read(&args.config)?;
    let listener = tokio::net::TcpListener::bind(config.listen).await?;
    let tls = sei_push::native_tls()?;
    let gateway = sei_push::Gateway::open(&config, tls)?;
    eprintln!("sei-push listens on {}", listener.local_addr()?);
    gateway.serve(listener).await;
    Ok(())
}
