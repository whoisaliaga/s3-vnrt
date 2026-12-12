//! HTTP server on hyper: routing and streaming bodies (ADR-0004).
//!
//! [`App`] holds the two storage ports and turns S3 path-style requests
//! (ADR-0005) into calls on them. There is no web framework: the router is
//! [`router::route`], the handlers live in [`handlers`], and bodies stream through
//! the adapters in [`body`] without ever being collected in memory.
//!
//! Requests are not authenticated yet; SigV4 arrives in phase 1c.

pub mod body;
mod handlers;
pub mod router;

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::{Request, Response};
use hyper::body::Body;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use vnrt_core::{BlobStore, MetadataStore};

pub use body::ResponseBody;

/// Pause after a failed `accept`, so a resource shortage such as running out of
/// file descriptors does not turn the accept loop into a busy loop.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);

/// The HTTP application: the storage ports plus the S3 request handling.
#[derive(Clone)]
pub struct App {
    meta: Arc<dyn MetadataStore>,
    blobs: Arc<dyn BlobStore>,
}

impl App {
    /// Builds the application over a metadata store and a blob store.
    pub fn new(meta: Arc<dyn MetadataStore>, blobs: Arc<dyn BlobStore>) -> Self {
        Self { meta, blobs }
    }

    /// Accepts connections on `listener` and serves them until the task is
    /// dropped. Each connection runs on its own task.
    pub async fn serve(self, listener: TcpListener) -> std::io::Result<()> {
        if let Ok(addr) = listener.local_addr() {
            tracing::info!(%addr, "listening");
        }

        loop {
            let (stream, peer) = match listener.accept().await {
                Ok(accepted) => accepted,
                Err(error) => {
                    tracing::warn!(%error, "accept failed");
                    tokio::time::sleep(ACCEPT_BACKOFF).await;
                    continue;
                }
            };

            let app = self.clone();
            tokio::spawn(async move {
                let service = service_fn(move |request| {
                    let app = app.clone();
                    async move { Ok::<_, Infallible>(app.handle(request).await) }
                });
                if let Err(error) = http1::Builder::new()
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
