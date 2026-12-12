//! The binary's wiring: reads configuration, builds the chosen adapters, and
//! hands them to the HTTP layer.
//!
//! This crate is the only place that knows which concrete adapters exist;
//! everything else depends on the traits (ADR-0001). The wiring lives in this
//! library so tests can build exactly the application the binary runs.

use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context as _;
use clap::Parser;
use tokio::net::TcpListener;
use vnrt_blob::LocalBlobs;
use vnrt_http::{App, Limits};
use vnrt_meta::RedbMetadata;

/// Name of the metadata database inside the data directory.
pub const METADATA_FILE: &str = "meta.redb";

/// Warning logged at startup, and shown in `--help`, when the service listens on
/// an address other than loopback.
pub const EXPOSURE_WARNING: &str = "authentication is not implemented yet: \
     every client that can reach this address can read, write, and delete all data";

/// Command-line configuration.
#[derive(Debug, Clone, Parser)]
#[command(
    name = "vnrt-server",
    version,
    about = "S3-compatible object storage",
    after_help = "Requests are not authenticated yet. Listening on a non-loopback \
                  address leaves the data plane open to everyone who can reach it, \
                  and the server warns about it at startup."
)]
pub struct Config {
    /// Address to listen on. Requests are not authenticated yet: a non-loopback
    /// address exposes the data plane to every client that can reach it.
    #[arg(long, default_value = "127.0.0.1:9000")]
    pub listen: SocketAddr,

    /// Directory holding blobs (`blobs/`, `tmp/`) and the metadata database.
    #[arg(long, default_value = "./data")]
    pub data_dir: PathBuf,

    /// Largest object a single PUT may store, in bytes. The default is 5 GiB,
    /// the S3 single-PUT limit.
    #[arg(long, default_value_t = vnrt_http::DEFAULT_MAX_OBJECT_SIZE)]
    pub max_object_size_bytes: u64,

    /// Connections served at once; a connection beyond the cap is closed.
    #[arg(long, default_value_t = default_max_connections())]
    pub max_connections: NonZeroUsize,
}

impl Config {
    /// The resource limits this configuration asks for.
    pub fn limits(&self) -> Limits {
        Limits {
            max_object_size: self.max_object_size_bytes,
            max_connections: self.max_connections.get(),
            ..Limits::default()
        }
    }
}

fn default_max_connections() -> NonZeroUsize {
    NonZeroUsize::new(vnrt_http::DEFAULT_MAX_CONNECTIONS).expect("default is not zero")
}

/// The warning to log for `addr`: `Some` unless it is a loopback address.
pub fn exposure_warning(addr: SocketAddr) -> Option<&'static str> {
    (!addr.ip().is_loopback()).then_some(EXPOSURE_WARNING)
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
    let limits = config.limits();
    let app = build_app(&config.data_dir).await?.with_limits(limits);
    let listener = TcpListener::bind(config.listen)
        .await
        .with_context(|| format!("binding {}", config.listen))?;
    tracing::info!(data_dir = %config.data_dir.display(), "data directory ready");
    tracing::info!(
        max_object_size_bytes = limits.max_object_size,
        max_connections = limits.max_connections,
        header_read_timeout_secs = limits.header_read_timeout.as_secs(),
        "limits"
    );
    if let Some(warning) = exposure_warning(config.listen) {
        tracing::warn!(listen = %config.listen, "{warning}");
    }

    tokio::select! {
        served = app.serve(listener) => served.context("serving")?,
        signal = tokio::signal::ctrl_c() => {
            signal.context("waiting for Ctrl-C")?;
            tracing::info!("shutting down");
        }
    }
    Ok(())
}
