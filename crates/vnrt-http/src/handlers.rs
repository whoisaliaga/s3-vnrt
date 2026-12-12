//! Request handlers: one function per implemented S3 operation.
//!
//! Handlers return `Result<Response, S3Error>`; [`handle`] renders every error as
//! the S3 XML document, so clients always receive a parseable error body.

use std::collections::BTreeMap;
use std::time::SystemTime;

use bytes::Bytes;
use http::header::{
    ACCEPT_RANGES, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG, HeaderMap, HeaderValue,
    LAST_MODIFIED, LOCATION, RANGE,
};
use http::{Method, Request, Response, StatusCode};
use hyper::body::Body;
use vnrt_core::{BucketName, ByteRange, EntityTag, Error, ObjectKey, ObjectMeta};
use vnrt_s3::{S3Error, parse_range};

use crate::App;
use crate::body::{self, ResponseBody};
use crate::router::{Route, route};

/// Prefix of user metadata headers.
const USER_META_PREFIX: &str = "x-amz-meta-";

/// `Content-Type` reported for objects stored without one, as S3 does.
const DEFAULT_CONTENT_TYPE: &str = "binary/octet-stream";

type HandlerResult = Result<Response<ResponseBody>, S3Error>;

/// Routes and handles one request, rendering any failure as an S3 error.
pub(crate) async fn handle<B>(app: &App, request: Request<B>) -> Response<ResponseBody>
where
    B: Body<Data = Bytes> + Send + 'static,
    B::Error: std::fmt::Display,
{
    let is_head = request.method() == Method::HEAD;
    let method = request.method().clone();
    let path = request.uri().path().to_owned();

    let result = match route(&request) {
        Ok(route) => dispatch(app, route, request).await,
        Err(error) => Err(error),
    };

    match result {
        Ok(response) => {
            tracing::debug!(%method, %path, status = response.status().as_u16(), "request");
            response
        }
        Err(error) => {
            tracing::debug!(%method, %path, status = error.status(), code = error.code(), "request failed");
            error_response(&error, is_head)
        }
    }
}

async fn dispatch<B>(app: &App, route: Route, request: Request<B>) -> HandlerResult
where
    B: Body<Data = Bytes> + Send + 'static,
    B::Error: std::fmt::Display,
{
    match route {
        Route::CreateBucket(bucket) => create_bucket(app, bucket).await,
        Route::DeleteBucket(bucket) => delete_bucket(app, bucket).await,
        Route::PutObject(bucket, key) => put_object(app, bucket, key, request).await,
        Route::GetObject(bucket, key) => {
            read_object(app, bucket, key, request.headers(), true).await
        }
        Route::HeadObject(bucket, key) => {
            read_object(app, bucket, key, request.headers(), false).await
        }
        Route::DeleteObject(bucket, key) => delete_object(app, bucket, key).await,
    }
}

async fn create_bucket(app: &App, bucket: BucketName) -> HandlerResult {
    app.meta.create_bucket(&bucket).await.map_err(domain)?;

    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(LOCATION, header_value(&format!("/{bucket}"))?)
        .body(body::empty())
        .expect("valid response"))
}

async fn delete_bucket(app: &App, bucket: BucketName) -> HandlerResult {
    app.meta.delete_bucket(&bucket).await.map_err(domain)?;
    Ok(no_content())
}

/// Stores an object: blob first, metadata second, response last (ADR-0003).
async fn put_object<B>(
    app: &App,
    bucket: BucketName,
    key: ObjectKey,
    request: Request<B>,
) -> HandlerResult
where
    B: Body<Data = Bytes> + Send + 'static,
    B::Error: std::fmt::Display,
{
    // Refuse before reading a single body byte: a missing bucket must not cost a
    // blob write (and, with `Expect: 100-continue`, not even the upload).
    if app
        .meta
        .get_bucket(&bucket)
        .await
        .map_err(domain)?
        .is_none()
    {
        return Err(domain(Error::NoSuchBucket(bucket.to_string())));
    }

    let (parts, request_body) = request.into_parts();
    let content_type = parts
        .headers
        .get(CONTENT_TYPE)
        .map(|value| header_text(CONTENT_TYPE.as_str(), value))
        .transpose()?;
    let user_metadata = user_metadata(&parts.headers)?;

    let blob = app
        .blobs
        .put(body::request_stream(request_body))
        .await
        .map_err(domain)?;

    let meta = ObjectMeta {
        bucket,
        key,
        size: blob.digests.size,
        etag: EntityTag::from_md5_hex(blob.digests.md5_hex.clone()),
        content_type,
        user_metadata,
        checksum_crc32c: None,
        blob: blob.id,
        modified_at: SystemTime::now(),
    };

    if let Err(error) = app.meta.put_object(&meta).await {
        // Nothing points at the new blob: remove it rather than leak it. If that
        // fails too, the orphan is left for garbage collection.
        if let Err(cleanup) = app.blobs.delete(&blob.id).await {
            tracing::warn!(blob = %blob.id, error = %cleanup, "could not remove orphan blob");
        }
        return Err(domain(error));
    }

    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(ETAG, header_value(&meta.etag.to_string())?)
        .body(body::empty())
        .expect("valid response"))
}

/// Serves `GET` (with `with_body`) and `HEAD` for an object.
async fn read_object(
    app: &App,
    bucket: BucketName,
    key: ObjectKey,
    headers: &HeaderMap,
    with_body: bool,
) -> HandlerResult {
    let meta = match app.meta.get_object(&bucket, &key).await.map_err(domain)? {
        Some(meta) => meta,
        None => return Err(missing_object(app, &bucket).await),
    };

    // A malformed or multi-range header is ignored and the whole object served.
    let range = headers
        .get(RANGE)
        .and_then(|value| value.to_str().ok())
        .and_then(parse_range)
        .map(|spec| spec.resolve(meta.size))
        .transpose()
        .map_err(domain)?;

    let mut builder = Response::builder()
        .header(ETAG, header_value(&meta.etag.to_string())?)
        .header(
            CONTENT_TYPE,
            header_value(meta.content_type.as_deref().unwrap_or(DEFAULT_CONTENT_TYPE))?,
        )
        .header(LAST_MODIFIED, httpdate::fmt_http_date(meta.modified_at))
        .header(ACCEPT_RANGES, "bytes");
    for (name, value) in &meta.user_metadata {
        builder = builder.header(format!("{USER_META_PREFIX}{name}"), header_value(value)?);
    }

    let (status, len, blob_range) = match range {
        Some((start, end)) => {
            builder = builder.header(CONTENT_RANGE, format!("bytes {start}-{end}/{}", meta.size));
            let range = ByteRange {
                start,
                end: Some(end),
            };
            (StatusCode::PARTIAL_CONTENT, end - start + 1, Some(range))
        }
        None => (StatusCode::OK, meta.size, None),
    };

    let response_body = if with_body {
        let stream = app
            .blobs
            .get(&meta.blob, blob_range)
            .await
            .map_err(domain)?;
        body::streaming(stream, len)
    } else {
        body::empty()
    };

    Ok(builder
        .status(status)
        .header(CONTENT_LENGTH, len)
        .body(response_body)
        .expect("valid response"))
}

/// Deletes an object and then its blob. Deleting a missing key succeeds.
async fn delete_object(app: &App, bucket: BucketName, key: ObjectKey) -> HandlerResult {
    match app
        .meta
        .delete_object(&bucket, &key)
        .await
        .map_err(domain)?
    {
        Some(meta) => {
            // The metadata is gone, so the object is deleted. A blob that cannot be
            // removed now is an orphan for garbage collection, not an error.
            if let Err(error) = app.blobs.delete(&meta.blob).await {
                tracing::warn!(blob = %meta.blob, %error, "could not remove deleted object's blob");
            }
        }
        None => {
            if app
                .meta
                .get_bucket(&bucket)
                .await
                .map_err(domain)?
                .is_none()
            {
                return Err(domain(Error::NoSuchBucket(bucket.to_string())));
            }
        }
    }
    Ok(no_content())
}

/// Chooses between `NoSuchBucket` and `NoSuchKey` for a missing object.
async fn missing_object(app: &App, bucket: &BucketName) -> S3Error {
    match app.meta.get_bucket(bucket).await {
        Ok(Some(_)) => S3Error::no_such_key(),
        Ok(None) => domain(Error::NoSuchBucket(bucket.to_string())),
        Err(error) => domain(error),
    }
}

/// Collects `x-amz-meta-*` headers, keyed by the lowercase suffix.
fn user_metadata(headers: &HeaderMap) -> Result<BTreeMap<String, String>, S3Error> {
    let mut metadata = BTreeMap::new();
    for (name, value) in headers {
        // `http` stores header names in lowercase already.
        if let Some(suffix) = name.as_str().strip_prefix(USER_META_PREFIX) {
            let text = header_text(name.as_str(), value)?;
            metadata.insert(suffix.to_owned(), text);
        }
    }
    Ok(metadata)
}

fn header_text(name: &str, value: &HeaderValue) -> Result<String, S3Error> {
    value
        .to_str()
        .map(str::to_owned)
        .map_err(|_| S3Error::invalid_argument(format!("Header {name} must be visible ASCII.")))
}

fn header_value(text: &str) -> Result<HeaderValue, S3Error> {
    HeaderValue::from_str(text).map_err(|_| {
        tracing::error!(value = text, "stored value is not a valid header value");
        S3Error::internal()
    })
}

/// Maps a domain error, logging the details internal errors hide from clients.
fn domain(error: Error) -> S3Error {
    let mapped = S3Error::from_domain(&error);
    if mapped.status() >= 500 {
        tracing::error!(%error, "internal error");
    }
    mapped
}

fn no_content() -> Response<ResponseBody> {
    Response::builder()
        .status(StatusCode::NO_CONTENT)
        .body(body::empty())
        .expect("valid response")
}

/// Renders an S3 error. `HEAD` responses carry no body, only the status.
fn error_response(error: &S3Error, is_head: bool) -> Response<ResponseBody> {
    let status = StatusCode::from_u16(error.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let builder = Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/xml");
    let response_body = if is_head {
        body::empty()
    } else {
        body::full(error.to_xml())
    };
    builder.body(response_body).expect("valid response")
}
