//! HTTP server on hyper: routing and streaming bodies (ADR-0004).
//!
//! [`App`] holds the two storage ports and turns S3 path-style requests
//! (ADR-0005) into calls on them. There is no web framework: the router is
//! [`router::route`], the handlers live in [`handlers`], listings are walked in
//! [`listing`], and bodies stream through the adapters in [`body`] without ever
//! being collected in memory.
//!
//! Every request passes the authentication layer in [`auth`] first: with
//! [`Authentication::SigV4`], a request without a valid signature is refused
//! before routing, before any handler, and before its body is read. [`App::new`]
//! starts with [`Authentication::Anonymous`]; the server binary only keeps it
//! behind `--allow-anonymous` (ADR-0006). [`Limits`] bound object size,
//! concurrent connections, and the time to send a request head.

mod auth;
pub mod body;
mod handlers;
mod listing;
pub mod router;

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::{Request, Response};
use hyper::body::Body;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use vnrt_core::{BlobStore, MetadataStore};

pub use auth::Authentication;
pub use body::ResponseBody;

/// Pause after a failed `accept`, so a resource shortage such as running out of
/// file descriptors does not turn the accept loop into a busy loop.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);

/// Largest object a single `PUT` may store by default: 5 GiB, the S3 single-PUT
/// limit.
pub const DEFAULT_MAX_OBJECT_SIZE: u64 = 5 * 1024 * 1024 * 1024;

/// Concurrent connections served by default.
pub const DEFAULT_MAX_CONNECTIONS: usize = 256;

/// Time a client gets to send a complete request head by default.
pub const DEFAULT_HEADER_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Resource limits that keep one client from exhausting the service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Largest object a single `PUT` may store, in bytes. Enforced from
    /// `Content-Length` before the body is read, and again while streaming.
    pub max_object_size: u64,
    /// Connections served at once. A connection accepted beyond the cap is
    /// closed immediately rather than queued.
    pub max_connections: usize,
    /// Time a client gets to send a complete request head, on a new connection
    /// and between requests on a kept-alive one. An idle connection is closed
    /// when it expires.
    pub header_read_timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_object_size: DEFAULT_MAX_OBJECT_SIZE,
            max_connections: DEFAULT_MAX_CONNECTIONS,
            header_read_timeout: DEFAULT_HEADER_READ_TIMEOUT,
        }
    }
}

/// The HTTP application: the storage ports plus the S3 request handling.
#[derive(Clone)]
pub struct App {
    meta: Arc<dyn MetadataStore>,
    blobs: Arc<dyn BlobStore>,
    limits: Limits,
    authentication: Authentication,
}

impl App {
    /// Builds the application over a metadata store and a blob store, with the
    /// default [`Limits`] and [`Authentication::Anonymous`].
    pub fn new(meta: Arc<dyn MetadataStore>, blobs: Arc<dyn BlobStore>) -> Self {
        Self {
            meta,
            blobs,
            limits: Limits::default(),
            authentication: Authentication::Anonymous,
        }
    }

    /// Replaces the authentication mode.
    pub fn with_authentication(mut self, authentication: Authentication) -> Self {
        self.authentication = authentication;
        self
    }

    /// The authentication mode in force.
    pub fn authentication(&self) -> &Authentication {
        &self.authentication
    }

    /// Replaces the resource limits.
    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    /// The resource limits in force.
    pub fn limits(&self) -> Limits {
        self.limits
    }

    /// Accepts connections on `listener` and serves them until the task is
    /// dropped. Each connection runs on its own task.
    ///
    /// At most [`Limits::max_connections`] connections are served at once; one
    /// accepted beyond that is closed straight away, so neither tasks nor file
    /// descriptors pile up behind a flood of clients.
    pub async fn serve(self, listener: TcpListener) -> std::io::Result<()> {
        if let Ok(addr) = listener.local_addr() {
            tracing::info!(%addr, "listening");
        }

        let slots = Arc::new(Semaphore::new(
            self.limits.max_connections.min(Semaphore::MAX_PERMITS),
        ));

        loop {
            let (stream, peer) = match listener.accept().await {
                Ok(accepted) => accepted,
                Err(error) => {
                    tracing::warn!(%error, "accept failed");
                    tokio::time::sleep(ACCEPT_BACKOFF).await;
                    continue;
                }
            };

            let Ok(slot) = Arc::clone(&slots).try_acquire_owned() else {
                tracing::warn!(
                    %peer,
                    limit = self.limits.max_connections,
                    "connection limit reached, closing the new connection"
                );
                drop(stream);
                continue;
            };

            let app = self.clone();
            let header_read_timeout = self.limits.header_read_timeout;
            tokio::spawn(async move {
                // Held for the life of the connection.
                let _slot = slot;
                let service = service_fn(move |request| {
                    let app = app.clone();
                    async move { Ok::<_, Infallible>(app.handle(request).await) }
                });
                if let Err(error) = http1::Builder::new()
                    .timer(TokioTimer::new())
                    .header_read_timeout(header_read_timeout)
                    .serve_connection(TokioIo::new(stream), service)
                    .await
                {
                    tracing::debug!(%peer, %error, "connection ended with an error");
                }
            });
        }
    }

    /// Handles one request. Every failure is already rendered as an S3 XML
    /// error response, so this never fails.
    pub async fn handle<B>(&self, request: Request<B>) -> Response<ResponseBody>
    where
        B: Body<Data = Bytes> + Send + 'static,
        B::Error: std::fmt::Display,
    {
        handlers::handle(self, request).await
    }
}
