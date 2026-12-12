//! The binary's wiring: reads configuration, builds the chosen adapters, and
//! hands them to the HTTP layer.
//!
//! This crate is the only place that knows which concrete adapters exist;
//! everything else depends on the traits (ADR-0001). The wiring lives in this
//! library so tests can build exactly the application the binary runs.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context as _;
use clap::Parser;
use tokio::net::TcpListener;
use vnrt_auth::{SecretKey, Verifier};
use vnrt_blob::LocalBlobs;
use vnrt_http::{App, Authentication, Limits};
use vnrt_meta::RedbMetadata;

/// Name of the metadata database inside the data directory.
pub const METADATA_FILE: &str = "meta.redb";

/// Warning logged at startup when the service runs with `--allow-anonymous` and
/// listens on an address other than loopback.
pub const EXPOSURE_WARNING: &str = "anonymous mode: authentication is disabled by \
     --allow-anonymous, and this address is not loopback, so every client that can reach it \
     can read, write, and delete all data";

/// Warning logged on every start with `--allow-anonymous`, whatever the address.
pub const ANONYMOUS_WARNING: &str = "--allow-anonymous is set: requests are not \
     authenticated, and every client that can reach the service can read, write, and \
     delete all data";

/// Warning logged on every start with `--allow-unsigned-payload`.
pub const UNSIGNED_PAYLOAD_WARNING: &str = "--allow-unsigned-payload is set: request \
     bodies without x-amz-content-sha256 are not covered by their signature, so anyone on \
     the network path can rewrite them";

/// Why the server refuses to start without credentials.
pub const NO_CREDENTIALS: &str = "no credentials configured: pass --access-key and \
     --secret-key (or set VNRT_ACCESS_KEY and VNRT_SECRET_KEY), or pass \
     --allow-anonymous to run without authentication";

/// Default region of credential scopes.
pub const DEFAULT_REGION: &str = "us-east-1";

/// Command-line configuration.
#[derive(Debug, Clone, Parser)]
#[command(
    name = "vnrt-server",
    version,
    about = "S3-compatible object storage",
    after_help = "Every request must carry a SigV4 signature (Authorization header or \
                  presigned URL) made with one of the configured --access-key/--secret-key \
                  pairs; without credentials the server refuses to start. With \
                  --allow-anonymous, requests are not authenticated: every client that can \
                  reach the listen address can read, write, and delete all data, and the \
                  server warns about it at every start."
)]
pub struct Config {
    /// Address to listen on.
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

    /// Access key ID clients sign with. Repeat it to configure several keys; each
    /// pairs with the --secret-key in the same position.
    #[arg(long = "access-key", value_name = "ID", env = "VNRT_ACCESS_KEY")]
    pub access_keys: Vec<String>,

    /// Secret access key of the --access-key in the same position.
    #[arg(
        long = "secret-key",
        value_name = "SECRET",
        env = "VNRT_SECRET_KEY",
        hide_env_values = true
    )]
    pub secret_keys: Vec<SecretKey>,

    /// Region that credential scopes must name.
    #[arg(long, default_value = DEFAULT_REGION)]
    pub region: String,

    /// Serve every request without authentication. Only for local experiments:
    /// the server warns about it at every start.
    #[arg(long, conflicts_with_all = ["access_keys", "secret_keys"])]
    pub allow_anonymous: bool,

    /// Accept header-signed requests that omit x-amz-content-sha256, treating
    /// their bodies as unsigned. Off by default, because an unsigned body can be
    /// rewritten by anyone on the network path.
    #[arg(long)]
    pub allow_unsigned_payload: bool,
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

    /// The authentication mode this configuration asks for.
    ///
    /// Fails without credentials unless `--allow-anonymous` is set, and on
    /// unpaired, empty, or duplicate keys or an empty region.
    pub fn authentication(&self) -> anyhow::Result<Authentication> {
        if self.allow_anonymous {
            anyhow::ensure!(
                self.access_keys.is_empty() && self.secret_keys.is_empty(),
                "--allow-anonymous cannot be combined with credentials"
            );
            return Ok(Authentication::Anonymous);
        }
        anyhow::ensure!(
            !(self.access_keys.is_empty() && self.secret_keys.is_empty()),
            NO_CREDENTIALS
        );
        anyhow::ensure!(
            self.access_keys.len() == self.secret_keys.len(),
            "every --access-key needs exactly one --secret-key: got {} access keys and {} \
             secret keys",
            self.access_keys.len(),
            self.secret_keys.len()
        );
        anyhow::ensure!(!self.region.is_empty(), "--region must not be empty");

        let mut verifier =
            Verifier::new(self.region.clone()).allow_unsigned_payload(self.allow_unsigned_payload);
        let mut seen = HashSet::new();
        for (access_key, secret) in self.access_keys.iter().zip(&self.secret_keys) {
            anyhow::ensure!(
                !access_key.is_empty() && !access_key.contains('/'),
                "an access key must be non-empty and must not contain '/'"
            );
            anyhow::ensure!(
                !secret.expose().is_empty(),
                "a secret key must not be empty"
            );
            anyhow::ensure!(
                seen.insert(access_key.as_str()),
                "access key {access_key} is configured twice"
            );
            verifier = verifier.with_key(access_key.clone(), secret.clone());
        }
        Ok(Authentication::sigv4(verifier))
    }
}

fn default_max_connections() -> NonZeroUsize {
    NonZeroUsize::new(vnrt_http::DEFAULT_MAX_CONNECTIONS).expect("default is not zero")
}

/// The warning to log for `addr` in anonymous mode: `Some` unless it is a
/// loopback address.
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
///
/// The authentication configuration is checked first, so a server without
/// credentials refuses to start before it touches the data directory.
pub async fn run(config: Config) -> anyhow::Result<()> {
    let authentication = config.authentication()?;
    let limits = config.limits();
    let app = build_app(&config.data_dir)
        .await?
        .with_limits(limits)
        .with_authentication(authentication.clone());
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
    match &authentication {
        Authentication::Anonymous => {
            tracing::warn!("{ANONYMOUS_WARNING}");
            if let Some(warning) = exposure_warning(config.listen) {
                tracing::warn!(listen = %config.listen, "{warning}");
            }
        }
        Authentication::SigV4(verifier) => {
            tracing::info!(
                region = verifier.region(),
                access_keys = verifier.key_count(),
                allow_unsigned_payload = verifier.allows_unsigned_payload(),
                "SigV4 authentication enabled"
            );
            if verifier.allows_unsigned_payload() {
                tracing::warn!("{UNSIGNED_PAYLOAD_WARNING}");
            }
        }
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
