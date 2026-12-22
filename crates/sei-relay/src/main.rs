use clap::Parser;
use std::net::SocketAddr;

/// Joins devices with the Spaces they are paired with. It cannot read what passes through it.
#[derive(Parser)]
#[command(version)]
struct Args {
    #[arg(long, value_name = "ADDRESS", default_value = "127.0.0.1:8443")]
    listen: SocketAddr,
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let args = Args::parse();
    let listener = tokio::net::TcpListener::bind(args.listen).await?;
    eprintln!("sei-relay listens on {}", listener.local_addr()?);
    sei_relay::serve(listener).await;
    Ok(())
}
