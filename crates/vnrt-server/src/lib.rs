//! The binary's wiring: reads configuration, builds the chosen adapters, and
//! hands them to the HTTP layer.
//!
//! This crate is the only place that knows which concrete adapters exist;
//! everything else depends on the traits (ADR-0001). The wiring lives in this
//! library so tests can build exactly the application the binary runs.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context as _;
use clap::Parser;
use tokio::net::TcpListener;
use vnrt_blob::LocalBlobs;
use vnrt_http::App;
use vnrt_meta::RedbMetadata;

/// Name of the metadata database inside the data directory.
pub const METADATA_FILE: &str = "meta.redb";

/// Command-line configuration.
#[derive(Debug, Clone, Parser)]
#[command(name = "vnrt-server", version, about = "S3-compatible object storage")]
pub struct Config {
    /// Address to listen on.
    #[arg(long, default_value = "127.0.0.1:9000")]
    pub listen: SocketAddr,

    /// Directory holding blobs (`blobs/`, `tmp/`) and the metadata database.
    #[arg(long, default_value = "./data")]
    pub data_dir: PathBuf,
}

/// Builds the application over the local filesystem and redb, both under
/// `data_dir`.
pub async fn build_app(data_dir: &Path) -> anyhow::Result<App> {
    // Opening the blob store creates the data directory, so the metadata
    // database can be created inside it.
    let blobs = LocalBlobs::open(data_dir)
        .await
        .with_context(|| format!("opening blob store in {}", data_dir.display()))?;
    let meta_path = data_dir.join(METADATA_FILE);
    let meta = RedbMetadata::open(&meta_path)
        .await
        .with_context(|| format!("opening metadata store {}", meta_path.display()))?;

    Ok(App::new(Arc::new(meta), Arc::new(blobs)))
}

/// Runs the server until `Ctrl-C`.
pub async fn run(config: Config) -> anyhow::Result<()> {
    let app = build_app(&config.data_dir).await?;
    let listener = TcpListener::bind(config.listen)
        .await
        .with_context(|| format!("binding {}", config.listen))?;
    tracing::info!(data_dir = %config.data_dir.display(), "data directory ready");

    tokio::select! {
        served = app.serve(listener) => served.context("serving")?,
        signal = tokio::signal::ctrl_c() => {
            signal.context("waiting for Ctrl-C")?;
            tracing::info!("shutting down");
        }
    }
    Ok(())
}
