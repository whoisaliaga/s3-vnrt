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
use vnrt_core::{
    BlobId, BucketName, ByteRange, DeleteOutcome, Digests, EntityTag, Error, NewObject, ObjectKey,
    VersionId,
};
use vnrt_s3::checksum::{self, CHECKSUM_CRC32C, CONTENT_MD5};
use vnrt_s3::list::{list_buckets_xml, list_objects_v2_xml};
use vnrt_s3::version::{DELETE_MARKER_HEADER, VERSION_ID_HEADER};
use vnrt_s3::{ListObjectsV2Page, ListObjectsV2Request, S3Error, parse_range};

use crate::App;
use crate::auth::{self, SignedPayload};
use crate::body::{self, ResponseBody};
use crate::listing;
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

    // Authentication comes first: a refused request never reaches the router, a
    // handler, a store, or its own body.
    let mut request = request;
    let result = match auth::authenticate(&app.authentication, &mut request) {
        Ok(()) => match route(&request) {
            Ok(route) => dispatch(app, route, request).await,
            Err(error) => Err(error),
        },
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
        Route::ListBuckets => list_buckets(app).await,
        Route::HeadBucket(bucket) => head_bucket(app, bucket).await,
        Route::ListObjectsV2(bucket, listing) => list_objects_v2(app, bucket, listing).await,
        Route::CreateBucket(bucket) => create_bucket(app, bucket).await,
        Route::DeleteBucket(bucket) => delete_bucket(app, bucket).await,
        Route::PutObject(bucket, key) => put_object(app, bucket, key, request).await,
        Route::GetObject(bucket, key, version) => {
            read_object(app, bucket, key, version, request.headers(), true).await
        }
        Route::HeadObject(bucket, key, version) => {
            read_object(app, bucket, key, version, request.headers(), false).await
        }
        Route::DeleteObject(bucket, key, version) => delete_object(app, bucket, key, version).await,
    }
}

/// `GET /`: every bucket, sorted by name.
async fn list_buckets(app: &App) -> HandlerResult {
    let mut buckets = app.meta.list_buckets().await.map_err(domain)?;
    buckets.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(xml_response(list_buckets_xml(&buckets)))
}

/// `HEAD /{bucket}`: `200` when the bucket exists, `404 NoSuchBucket` otherwise.
async fn head_bucket(app: &App, bucket: BucketName) -> HandlerResult {
    require_bucket(app, &bucket).await?;
    Ok(Response::builder()
        .status(StatusCode::OK)
        .body(body::empty())
        .expect("valid response"))
}

/// `GET /{bucket}?list-type=2`: one page of the bucket's keys.
async fn list_objects_v2(
    app: &App,
    bucket: BucketName,
    request: ListObjectsV2Request,
) -> HandlerResult {
    require_bucket(app, &bucket).await?;
    let listing = listing::list_objects(app.meta.as_ref(), &bucket, &request)
        .await
        .map_err(domain)?;
    Ok(xml_response(list_objects_v2_xml(&ListObjectsV2Page {
        bucket: bucket.as_str(),
        request: &request,
        contents: &listing.contents,
        common_prefixes: &listing.common_prefixes,
        next_after: listing.next_after.as_ref(),
    })))
}

/// Fails with `404 NoSuchBucket` unless `bucket` exists.
async fn require_bucket(app: &App, bucket: &BucketName) -> Result<(), S3Error> {
    match app.meta.get_bucket(bucket).await.map_err(domain)? {
        Some(_) => Ok(()),
        None => Err(domain(Error::NoSuchBucket(bucket.to_string()))),
    }
}

/// A `200` carrying a generated XML document.
fn xml_response(xml: String) -> Response<ResponseBody> {
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "application/xml")
        .body(body::full(xml))
        .expect("valid response")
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

/// Digests a client asked the service to verify, parsed before the upload.
struct ExpectedDigests {
    /// Raw MD5 bytes from `Content-MD5`.
    md5: Option<[u8; 16]>,
    /// The `x-amz-checksum-crc32c` value as sent, and the CRC32C it encodes.
    crc32c: Option<(String, u32)>,
}

impl ExpectedDigests {
    /// Parses the integrity headers; a malformed value is `400 InvalidDigest`.
    fn parse(headers: &HeaderMap) -> Result<Self, S3Error> {
        let md5 = headers
            .get(CONTENT_MD5)
            .map(|value| {
                header_digest(CONTENT_MD5, value)
                    .and_then(|text| checksum::parse_content_md5(&text))
            })
            .transpose()?;
        let crc32c = headers
            .get(CHECKSUM_CRC32C)
            .map(|value| {
                let text = header_digest(CHECKSUM_CRC32C, value)?;
                let crc32c = checksum::parse_checksum_crc32c(&text)?;
                Ok::<_, S3Error>((text, crc32c))
            })
            .transpose()?;
        Ok(Self { md5, crc32c })
    }

    /// Compares the expectations with the digests computed while streaming.
    fn verify(&self, digests: &Digests) -> Result<(), S3Error> {
        if let Some(expected) = &self.md5 {
            let computed = md5_bytes(&digests.md5_hex).ok_or_else(|| {
                tracing::error!(md5 = %digests.md5_hex, "blob store reported a malformed MD5");
                S3Error::internal()
            })?;
            if *expected != computed {
                return Err(S3Error::bad_digest(
                    "Content-MD5",
                    &checksum::encode_md5(expected),
                    &checksum::encode_md5(&computed),
                ));
            }
        }
        if let Some((sent, expected)) = &self.crc32c
            && *expected != digests.crc32c
        {
            return Err(S3Error::bad_digest(
                CHECKSUM_CRC32C,
                sent,
                &checksum::encode_crc32c(digests.crc32c),
            ));
        }
        Ok(())
    }
}

/// Stores a new version of an object: blob first, metadata second, response
/// last (ADR-0003). The response names the new version in `x-amz-version-id`.
///
/// Every refusal after the blob write (a body that does not match its signed
/// `x-amz-content-sha256`, a digest mismatch, a failed metadata write) deletes
/// the fresh blob and leaves no version behind; earlier versions under the key
/// are never touched (ADR-0008).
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
    let expected = ExpectedDigests::parse(&parts.headers)?;
    let signed_payload = parts.extensions.get::<SignedPayload>().cloned();

    // A declared length over the limit is refused before reading the body; the
    // stream limit below catches bodies that never declared one.
    let limit = app.limits.max_object_size;
    if let Some(declared) = parts
        .headers
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|text| text.parse::<u64>().ok())
        && declared > limit
    {
        return Err(domain(Error::EntityTooLarge {
            size: declared,
            limit,
        }));
    }

    let stream = body::limit_size(body::request_stream(request_body), limit);
    let blob = app.blobs.put(stream).await.map_err(domain)?;

    // The body was hashed while it streamed into the blob store; a body that is
    // not the one the client signed is discarded before any metadata points at it.
    if let Some(SignedPayload(signed)) = &signed_payload
        && *signed != blob.digests.sha256_hex
    {
        discard_blob(app, &blob.id).await;
        return Err(auth::payload_mismatch(signed, &blob.digests.sha256_hex));
    }
    if let Err(error) = expected.verify(&blob.digests) {
        discard_blob(app, &blob.id).await;
        return Err(error);
    }

    let object = NewObject {
        bucket,
        key,
        size: blob.digests.size,
        etag: EntityTag::from_md5_hex(blob.digests.md5_hex.clone()),
        content_type,
        user_metadata,
        checksum_crc32c: expected.crc32c.map(|(sent, _)| sent),
        blob: blob.id,
        modified_at: SystemTime::now(),
    };

    let version = match app.meta.put_object(&object).await {
        Ok(version) => version,
        Err(error) => {
            discard_blob(app, &blob.id).await;
            return Err(domain(error));
        }
    };

    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(ETAG, header_value(&object.etag.to_string())?)
        .header(VERSION_ID_HEADER, header_value(version.as_str())?);
    if let Some(crc32c) = &object.checksum_crc32c {
        builder = builder.header(CHECKSUM_CRC32C, header_value(crc32c)?);
    }
    Ok(builder.body(body::empty()).expect("valid response"))
}

/// Removes a blob nothing points at, rather than leak it. If that fails too, the
/// orphan is left for garbage collection.
async fn discard_blob(app: &App, id: &BlobId) {
    if let Err(error) = app.blobs.delete(id).await {
        tracing::warn!(blob = %id, %error, "could not remove orphan blob");
    }
}

/// Decodes the lowercase hexadecimal MD5 the blob store reports.
fn md5_bytes(hex: &str) -> Option<[u8; 16]> {
    let mut bytes = [0; 16];
    if hex.len() != 32 {
        return None;
    }
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(hex.get(2 * index..2 * index + 2)?, 16).ok()?;
    }
    Some(bytes)
}

/// Serves `GET` (with `with_body`) and `HEAD` for the current version of an
/// object, or for the named `version`.
///
/// A delete marker has no bytes: as the current version it is `404 NoSuchKey`,
/// named it is `404 NoSuchVersion`, and both carry `x-amz-delete-marker: true`
/// and the marker's id. A named version that does not exist under the key is
/// `404 NoSuchVersion`.
async fn read_object(
    app: &App,
    bucket: BucketName,
    key: ObjectKey,
    version: Option<VersionId>,
    headers: &HeaderMap,
    with_body: bool,
) -> HandlerResult {
    let missing = || match version {
        Some(_) => S3Error::no_such_version(),
        None => S3Error::no_such_key(),
    };
    let meta = match app
        .meta
        .get_object(&bucket, &key, version.as_ref())
        .await
        .map_err(domain)?
    {
        Some(meta) => meta,
        None => return Err(missing_object(app, &bucket, missing()).await),
    };
    if meta.is_delete_marker {
        let mut response = error_response(&missing(), !with_body);
        let headers = response.headers_mut();
        headers.insert(DELETE_MARKER_HEADER, HeaderValue::from_static("true"));
        headers.insert(VERSION_ID_HEADER, header_value(meta.version_id.as_str())?);
        return Ok(response);
    }
    let Some(blob) = meta.blob else {
        tracing::error!(bucket = %bucket, key = %key, version = %meta.version_id, "data version without a blob");
        return Err(S3Error::internal());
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
        .header(ACCEPT_RANGES, "bytes")
        .header(VERSION_ID_HEADER, header_value(meta.version_id.as_str())?);
    if let Some(crc32c) = &meta.checksum_crc32c {
        builder = builder.header(CHECKSUM_CRC32C, header_value(crc32c)?);
    }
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
        let stream = app.blobs.get(&blob, blob_range).await.map_err(domain)?;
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

/// Deletes an object without destroying data, or one named version for good.
///
/// Without `version`, a delete marker becomes the current version and every
/// byte stays recoverable (ADR-0008 §3); the response names the marker. With
/// it, exactly that version's metadata is removed first and only then its blob,
/// so a crash leaves an orphan blob, never a version without bytes (ADR-0003).
/// Removing a version that does not exist succeeds and changes nothing.
async fn delete_object(
    app: &App,
    bucket: BucketName,
    key: ObjectKey,
    version: Option<VersionId>,
) -> HandlerResult {
    let outcome = app
        .meta
        .delete_object(&bucket, &key, version.as_ref())
        .await
        .map_err(domain)?;

    let (version, is_delete_marker) = match outcome {
        DeleteOutcome::MarkerCreated(marker) => (marker, true),
        DeleteOutcome::VersionRemoved(removed) => {
            // The version is gone, so it is deleted. A blob that cannot be removed
            // now is an orphan for garbage collection, not an error.
            if let Some(blob) = removed.blob
                && let Err(error) = app.blobs.delete(&blob).await
            {
                tracing::warn!(%blob, %error, "could not remove deleted version's blob");
            }
            (removed.version_id, removed.is_delete_marker)
        }
        DeleteOutcome::VersionNotFound => match version {
            Some(version) => (version, false),
            None => return Ok(no_content()),
        },
    };

    let mut response = no_content();
    let headers = response.headers_mut();
    headers.insert(VERSION_ID_HEADER, header_value(version.as_str())?);
    if is_delete_marker {
        headers.insert(DELETE_MARKER_HEADER, HeaderValue::from_static("true"));
    }
    Ok(response)
}

/// Chooses between `NoSuchBucket` and `not_found` for a missing object or
/// version.
async fn missing_object(app: &App, bucket: &BucketName, not_found: S3Error) -> S3Error {
    match app.meta.get_bucket(bucket).await {
        Ok(Some(_)) => not_found,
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

/// Reads a digest header; a value that is not visible ASCII is `InvalidDigest`.
fn header_digest(name: &str, value: &HeaderValue) -> Result<String, S3Error> {
    value
        .to_str()
        .map(str::to_owned)
        .map_err(|_| S3Error::invalid_digest(format!("Header {name} must be visible ASCII.")))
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
