//! Adapters between hyper bodies and the domain's [`ByteStream`].
//!
//! Bodies are never collected: request frames flow into the blob store one chunk
//! at a time, and blob chunks flow out to the client the same way, so memory use
//! stays bounded whatever the object size.

use std::pin::Pin;
use std::sync::Mutex;
use std::task::{Context, Poll};

use bytes::Bytes;
use futures_util::{StreamExt as _, future};
use http_body_util::{BodyExt as _, BodyStream, Empty, Full};
use hyper::body::{Body, Frame, SizeHint};
use vnrt_core::{ByteStream, Error};

/// Body of every response the service sends.
pub type ResponseBody = http_body_util::combinators::BoxBody<Bytes, Error>;

/// Turns a request body into a domain byte stream.
///
/// Data frames are forwarded as they arrive. Trailers are dropped for now:
/// checksum trailers arrive with signed streaming uploads in a later phase. A
/// transport error becomes [`Error::Blob`], which aborts the write.
pub fn request_stream<B>(body: B) -> ByteStream
where
    B: Body<Data = Bytes> + Send + 'static,
    B::Error: std::fmt::Display,
{
    Box::pin(BodyStream::new(body).filter_map(|frame| {
        future::ready(match frame {
            Ok(frame) => frame.into_data().ok().map(Ok),
            Err(error) => Some(Err(Error::Blob(format!("request body: {error}")))),
        })
    }))
}

/// Caps a byte stream at `limit` bytes.
///
/// Chunks pass through untouched until the running total crosses `limit`; the
/// chunk that crosses it is replaced by [`Error::EntityTooLarge`], which aborts the
/// blob write before the excess reaches storage. This is what bounds a chunked
/// upload that never declared its length.
pub fn limit_size(stream: ByteStream, limit: u64) -> ByteStream {
    let mut received: u64 = 0;
    Box::pin(stream.map(move |chunk| {
        let chunk = chunk?;
        received = received.saturating_add(chunk.len() as u64);
        if received > limit {
            return Err(Error::EntityTooLarge {
                size: received,
                limit,
            });
        }
        Ok(chunk)
    }))
}

/// A response body streaming a [`ByteStream`] of known length.
///
/// The stream sits in a `Mutex` only to make the body `Sync`, which
/// [`ResponseBody`] requires; `poll_frame` has exclusive access and uses
/// `Mutex::get_mut`, so the lock is never taken.
struct StreamingBody {
    stream: Mutex<ByteStream>,
    remaining: u64,
}

impl Body for StreamingBody {
    type Data = Bytes;
    type Error = Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Error>>> {
        let this = self.get_mut();
        let stream = this
            .stream
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        match stream.as_mut().poll_next(cx) {
            Poll::Ready(Some(Ok(chunk))) => {
                this.remaining = this.remaining.saturating_sub(chunk.len() as u64);
                Poll::Ready(Some(Ok(Frame::data(chunk))))
            }
            Poll::Ready(Some(Err(error))) => Poll::Ready(Some(Err(error))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.remaining)
    }
}

/// Streams `stream`, which must yield exactly `len` bytes, to the client.
pub fn streaming(stream: ByteStream, len: u64) -> ResponseBody {
    StreamingBody {
        stream: Mutex::new(stream),
        remaining: len,
    }
    .boxed()
}

/// An empty body.
pub fn empty() -> ResponseBody {
    Empty::<Bytes>::new()
        .map_err(|never| match never {})
        .boxed()
}

/// A body held fully in memory; only used for small generated documents.
pub fn full(bytes: impl Into<Bytes>) -> ResponseBody {
    Full::new(bytes.into())
        .map_err(|never| match never {})
        .boxed()
}
