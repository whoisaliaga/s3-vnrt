//! `vnrt-server`: the S3-compatible service.
//!
//! Logging is configured through `RUST_LOG` (default `info`).

use clap::Parser as _;
use tracing_subscriber::EnvFilter;
use vnrt_server::Config;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    vnrt_server::run(Config::parse()).await
}
