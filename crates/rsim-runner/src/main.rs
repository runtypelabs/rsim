mod hosted_turn;
mod inference;
mod protocol;
mod serve;

use anyhow::Result;
use clap::Parser;
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "rsim-runner", version, about = "Hosted HTTP/NDJSON container runner for rsim")]
struct Args {
    /// Optional legacy `serve` positional word (ignored for convenience).
    #[arg(hide = true)]
    mode: Option<String>,
    #[arg(long)]
    host: Option<String>,
    #[arg(long)]
    port: Option<u16>,
    #[arg(long)]
    data_dir: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    #[cfg(unix)]
    rsim_core::file_limit::raise_open_file_limit();
    let host = args.host.or_else(|| std::env::var("HOST").ok()).unwrap_or_else(|| "0.0.0.0".to_string());
    let port = args.port.or_else(|| std::env::var("PORT").ok().and_then(|s| s.parse().ok())).unwrap_or(8080);
    let data_dir = args
        .data_dir
        .or_else(|| std::env::var("RSIM_DATA_DIR").ok().map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("/tmp/rsim-runner"));
    serve::run_http_server(&host, port, data_dir).await
}
