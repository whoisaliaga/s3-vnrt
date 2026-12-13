//! End-to-end tests: a real TCP listener, the real server loop, a hyper client.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt as _, Full};
use hyper::body::Incoming;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use vnrt_core::memory::{InMemoryBlobs, InMemoryMetadata};
use vnrt_core::{
    BlobId, BlobRef, BlobStore, BucketInfo, BucketName, ByteRange, ByteStream, DeleteOutcome,
    Error, ListQuery, MetadataStore, NewObject, ObjectKey, ObjectMeta, ObjectPage, Result,
    VersionId,
};
use vnrt_http::{App, Limits};

/// A running server and a client pointed at it.
struct Harness {
    addr: std::net::SocketAddr,
    base: String,
    client: Client<HttpConnector, Full<Bytes>>,
}

/// What a test reads back from a response.
struct Reply {
    status: StatusCode,
    headers: http::HeaderMap,
    body: Bytes,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(|v| v.to_str().expect("ascii"))
    }

    fn text(&self) -> String {
        String::from_utf8(self.body.to_vec()).expect("utf-8 body")
    }
}

impl Harness {
    async fn start(meta: Arc<dyn MetadataStore>, blobs: Arc<dyn BlobStore>) -> Self {
        Self::start_with(meta, blobs, Limits::default()).await
    }

    async fn start_with(
        meta: Arc<dyn MetadataStore>,
        blobs: Arc<dyn BlobStore>,
        limits: Limits,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(App::new(meta, blobs).with_limits(limits).serve(listener));

        Self {
            addr,
            base: format!("http://{addr}"),
            client: Client::builder(TokioExecutor::new()).build_http(),
        }
    }

    async fn in_memory() -> Self {
        Self::start(
            Arc::new(InMemoryMetadata::new()),
            Arc::new(InMemoryBlobs::new()),
        )
        .await
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> Reply {
        let mut builder = Request::builder()
            .method(method)
            .uri(format!("{}{path}", self.base));
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let request = builder
            .body(Full::new(Bytes::copy_from_slice(body)))
            .expect("request");

        let response: Response<Incoming> = self.client.request(request).await.expect("response");
        let (parts, body) = response.into_parts();
        Reply {
            status: parts.status,
            headers: parts.headers,
            body: body.collect().await.expect("body").to_bytes(),
        }
    }

    async fn create_bucket(&self, name: &str) {
        let reply = self.send(Method::PUT, &format!("/{name}"), &[], b"").await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    }

    async fn put(&self, path: &str, body: &[u8]) -> Reply {
        self.send(Method::PUT, path, &[], body).await
    }

    async fn get(&self, path: &str) -> Reply {
        self.send(Method::GET, path, &[], b"").await
    }
}

fn assert_xml_error(reply: &Reply, status: StatusCode, code: &str) {
    assert_eq!(reply.status, status, "{}", reply.text());
    assert_eq!(reply.header("content-type"), Some("application/xml"));
    let text = reply.text();
    assert!(
        text.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error>"),
        "{text}"
    );
    assert!(text.contains(&format!("<Code>{code}</Code>")), "{text}");
    assert!(text.contains("<Message>"), "{text}");
}

#[tokio::test]
async fn bucket_create_reports_location_and_rejects_duplicates() {
    let harness = Harness::in_memory().await;

    let created = harness.send(Method::PUT, "/photos", &[], b"").await;
    assert_eq!(created.status, StatusCode::OK);
    assert_eq!(created.header("location"), Some("/photos"));

    let duplicate = harness.send(Method::PUT, "/photos", &[], b"").await;
    assert_xml_error(&duplicate, StatusCode::CONFLICT, "BucketAlreadyExists");

    let invalid = harness.send(Method::PUT, "/Bad_Name", &[], b"").await;
    assert_xml_error(&invalid, StatusCode::BAD_REQUEST, "InvalidBucketName");
}

#[tokio::test]
async fn object_round_trip_preserves_bytes_and_headers() {
    let harness = Harness::in_memory().await;
    harness.create_bucket("photos").await;

    let put = harness
        .send(
            Method::PUT,
            "/photos/2026/cat.txt",
            &[
                ("content-type", "text/plain"),
                ("x-amz-meta-Owner", "alice"),
            ],
            b"hello world",
        )
        .await;
    assert_eq!(put.status, StatusCode::OK, "{}", put.text());
    assert_eq!(
        put.header("etag"),
        Some("\"5eb63bbbe01eeed093cb22bb8f5acdc3\"")
    );

    let get = harness.get("/photos/2026/cat.txt").await;
    assert_eq!(get.status, StatusCode::OK);
    assert_eq!(get.body.as_ref(), b"hello world");
    assert_eq!(
        get.header("etag"),
        Some("\"5eb63bbbe01eeed093cb22bb8f5acdc3\"")
    );
    assert_eq!(get.header("content-type"), Some("text/plain"));
    assert_eq!(get.header("content-length"), Some("11"));
    assert_eq!(get.header("accept-ranges"), Some("bytes"));
    assert_eq!(get.header("x-amz-meta-owner"), Some("alice"));
    let modified = get.header("last-modified").expect("last-modified");
    httpdate::parse_http_date(modified).expect("http date");
}

#[tokio::test]
async fn large_bodies_round_trip() {
    let harness = Harness::in_memory().await;
    harness.create_bucket("big").await;
    let payload: Vec<u8> = (0..3 * 1024 * 1024).map(|i| (i % 251) as u8).collect();

    let put = harness.put("/big/blob.bin", &payload).await;
    assert_eq!(put.status, StatusCode::OK);

    let get = harness.get("/big/blob.bin").await;
    assert_eq!(get.status, StatusCode::OK);
    assert_eq!(get.body.len(), payload.len());
    assert!(get.body.as_ref() == payload.as_slice());
}

#[tokio::test]
async fn ranged_get_returns_partial_content() {
    let harness = Harness::in_memory().await;
    harness.create_bucket("docs").await;
    harness.put("/docs/abc", b"0123456789").await;

    let middle = harness
        .send(Method::GET, "/docs/abc", &[("range", "bytes=2-5")], b"")
        .await;
    assert_eq!(middle.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(middle.body.as_ref(), b"2345");
    assert_eq!(middle.header("content-range"), Some("bytes 2-5/10"));
    assert_eq!(middle.header("content-length"), Some("4"));
    assert_eq!(middle.header("accept-ranges"), Some("bytes"));

    let suffix = harness
        .send(Method::GET, "/docs/abc", &[("range", "bytes=-3")], b"")
        .await;
    assert_eq!(suffix.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(suffix.body.as_ref(), b"789");
    assert_eq!(suffix.header("content-range"), Some("bytes 7-9/10"));

    let open = harness
        .send(Method::GET, "/docs/abc", &[("range", "bytes=8-")], b"")
        .await;
    assert_eq!(open.body.as_ref(), b"89");
    assert_eq!(open.header("content-range"), Some("bytes 8-9/10"));

    let beyond = harness
        .send(Method::GET, "/docs/abc", &[("range", "bytes=10-")], b"")
        .await;
    assert_xml_error(&beyond, StatusCode::RANGE_NOT_SATISFIABLE, "InvalidRange");

    let malformed = harness
        .send(Method::GET, "/docs/abc", &[("range", "bytes=x-y")], b"")
        .await;
    assert_eq!(malformed.status, StatusCode::OK);
    assert_eq!(malformed.body.as_ref(), b"0123456789");
}

#[tokio::test]
async fn head_reports_headers_without_a_body() {
    let harness = Harness::in_memory().await;
    harness.create_bucket("docs").await;
    harness.put("/docs/abc", b"0123456789").await;

    let head = harness.send(Method::HEAD, "/docs/abc", &[], b"").await;
    assert_eq!(head.status, StatusCode::OK);
    assert!(head.body.is_empty());
    assert_eq!(head.header("content-length"), Some("10"));
    assert_eq!(
        head.header("etag"),
        Some("\"781e5e245d69b566979b86e28d23f2c7\"")
    );
    assert!(head.header("last-modified").is_some());

    let missing = harness.send(Method::HEAD, "/docs/nope", &[], b"").await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert!(missing.body.is_empty());
}

#[tokio::test]
async fn missing_objects_and_buckets_are_404_xml() {
    let harness = Harness::in_memory().await;
    harness.create_bucket("docs").await;

    assert_xml_error(
        &harness.get("/docs/missing").await,
        StatusCode::NOT_FOUND,
        "NoSuchKey",
    );
    assert_xml_error(
        &harness.get("/ghost/missing").await,
        StatusCode::NOT_FOUND,
        "NoSuchBucket",
    );
    assert_xml_error(
        &harness.send(Method::DELETE, "/ghost", &[], b"").await,
        StatusCode::NOT_FOUND,
        "NoSuchBucket",
    );
    assert_xml_error(
        &harness.send(Method::DELETE, "/ghost/key", &[], b"").await,
        StatusCode::NOT_FOUND,
        "NoSuchBucket",
    );
}

#[tokio::test]
async fn deleting_a_non_empty_bucket_is_a_conflict() {
    let harness = Harness::in_memory().await;
    harness.create_bucket("docs").await;
    let put = harness.put("/docs/abc", b"data").await;

    let refused = harness.send(Method::DELETE, "/docs", &[], b"").await;
    assert_xml_error(&refused, StatusCode::CONFLICT, "BucketNotEmpty");
    // The refused delete left the object in place.
    assert_eq!(harness.get("/docs/abc").await.body.as_ref(), b"data");

    let deleted = harness.send(Method::DELETE, "/docs/abc", &[], b"").await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    let again = harness.send(Method::DELETE, "/docs/abc", &[], b"").await;
    assert_eq!(again.status, StatusCode::NO_CONTENT);
    assert_xml_error(
        &harness.get("/docs/abc").await,
        StatusCode::NOT_FOUND,
        "NoSuchKey",
    );

    // Every bucket is versioned (ADR-0008 §5): the data version and both
    // delete markers remain, so the bucket is still not empty.
    let still_refused = harness.send(Method::DELETE, "/docs", &[], b"").await;
    assert_xml_error(&still_refused, StatusCode::CONFLICT, "BucketNotEmpty");
    for reply in [&put, &deleted, &again] {
        let version = reply.header("x-amz-version-id").expect("version id");
        let removed = harness
            .send(
                Method::DELETE,
                &format!("/docs/abc?versionId={version}"),
                &[],
                b"",
            )
            .await;
        assert_eq!(removed.status, StatusCode::NO_CONTENT);
    }

    let bucket = harness.send(Method::DELETE, "/docs", &[], b"").await;
    assert_eq!(bucket.status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn keys_are_percent_decoded() {
    let harness = Harness::in_memory().await;
    harness.create_bucket("docs").await;

    let put = harness.put("/docs/a%20b%2Fc%C3%A9.txt", b"x").await;
    assert_eq!(put.status, StatusCode::OK);
    // The same key, encoded differently.
    let get = harness.get("/docs/a%20b/c%c3%a9.txt").await;
    assert_eq!(get.status, StatusCode::OK);
    assert_eq!(get.body.as_ref(), b"x");

    let invalid = harness.put("/docs/bad%FF", b"x").await;
    assert_xml_error(&invalid, StatusCode::BAD_REQUEST, "InvalidURI");
}

#[tokio::test]
async fn unsupported_operations_are_not_implemented() {
    let harness = Harness::in_memory().await;
    harness.create_bucket("docs").await;

    for (method, path, headers) in [
        (Method::GET, "/docs", vec![]),
        (Method::GET, "/docs?list-type=2&encoding-type=url", vec![]),
        (Method::POST, "/docs/key?uploads", vec![]),
        (Method::PUT, "/docs/key?partNumber=1&uploadId=x", vec![]),
        (
            Method::PUT,
            "/docs/copy",
            vec![("x-amz-copy-source", "/docs/other")],
        ),
    ] {
        let reply = harness.send(method.clone(), path, &headers, b"x").await;
        assert_xml_error(&reply, StatusCode::NOT_IMPLEMENTED, "NotImplemented");
    }
    // None of the refused requests stored an object.
    assert_xml_error(
        &harness.get("/docs/key").await,
        StatusCode::NOT_FOUND,
        "NoSuchKey",
    );
}

/// A blob store that records which blobs were written and deleted.
#[derive(Default)]
struct RecordingBlobs {
    inner: InMemoryBlobs,
    written: Mutex<Vec<BlobId>>,
    deleted: Mutex<Vec<BlobId>>,
}

#[async_trait]
impl BlobStore for RecordingBlobs {
    async fn put(&self, body: ByteStream) -> Result<BlobRef> {
        let blob = self.inner.put(body).await?;
        self.written.lock().unwrap().push(blob.id);
        Ok(blob)
    }

    async fn get(&self, id: &BlobId, range: Option<ByteRange>) -> Result<ByteStream> {
        self.inner.get(id, range).await
    }

    async fn delete(&self, id: &BlobId) -> Result<()> {
        self.deleted.lock().unwrap().push(*id);
        self.inner.delete(id).await
    }
}

/// A metadata store whose object writes always fail.
#[derive(Default)]
struct FailingObjectWrites {
    inner: InMemoryMetadata,
}

#[async_trait]
impl MetadataStore for FailingObjectWrites {
    async fn create_bucket(&self, bucket: &BucketName) -> Result<()> {
        self.inner.create_bucket(bucket).await
    }
    async fn delete_bucket(&self, bucket: &BucketName) -> Result<()> {
        self.inner.delete_bucket(bucket).await
    }
    async fn get_bucket(&self, bucket: &BucketName) -> Result<Option<BucketInfo>> {
        self.inner.get_bucket(bucket).await
    }
    async fn list_buckets(&self) -> Result<Vec<BucketInfo>> {
        self.inner.list_buckets().await
    }
    async fn put_object(&self, _meta: &NewObject) -> Result<VersionId> {
        Err(Error::Metadata("disk full".into()))
    }
    async fn get_object(
        &self,
        bucket: &BucketName,
        key: &ObjectKey,
        version: Option<&VersionId>,
    ) -> Result<Option<ObjectMeta>> {
        self.inner.get_object(bucket, key, version).await
    }
    async fn delete_object(
        &self,
        bucket: &BucketName,
        key: &ObjectKey,
        version: Option<&VersionId>,
    ) -> Result<DeleteOutcome> {
        self.inner.delete_object(bucket, key, version).await
    }
    async fn list_objects(&self, query: ListQuery<'_>) -> Result<ObjectPage> {
        self.inner.list_objects(query).await
    }
}

#[tokio::test]
async fn put_into_a_missing_bucket_writes_no_blob() {
    let blobs = Arc::new(RecordingBlobs::default());
    let harness = Harness::start(Arc::new(InMemoryMetadata::new()), blobs.clone()).await;

    let reply = harness.put("/ghost/key", b"payload").await;

    assert_xml_error(&reply, StatusCode::NOT_FOUND, "NoSuchBucket");
    assert!(blobs.written.lock().unwrap().is_empty());
}

#[tokio::test]
async fn failed_metadata_write_deletes_the_blob() {
    let blobs = Arc::new(RecordingBlobs::default());
    let harness = Harness::start(Arc::new(FailingObjectWrites::default()), blobs.clone()).await;
    harness.create_bucket("docs").await;

    let reply = harness.put("/docs/key", b"payload").await;

    assert_xml_error(&reply, StatusCode::INTERNAL_SERVER_ERROR, "InternalError");
    assert!(!reply.text().contains("disk full"));
    let written = blobs.written.lock().unwrap().clone();
    assert_eq!(written.len(), 1);
    assert_eq!(*blobs.deleted.lock().unwrap(), written);
}

#[tokio::test]
async fn only_removing_a_version_deletes_its_blob() {
    let blobs = Arc::new(RecordingBlobs::default());
    let harness = Harness::start(Arc::new(InMemoryMetadata::new()), blobs.clone()).await;
    harness.create_bucket("docs").await;
    let put = harness.put("/docs/key", b"payload").await;
    let version = put.header("x-amz-version-id").expect("version id");

    // A plain delete only hides the object behind a marker (ADR-0008 §3).
    let marked = harness.send(Method::DELETE, "/docs/key", &[], b"").await;
    assert_eq!(marked.status, StatusCode::NO_CONTENT);
    assert!(blobs.deleted.lock().unwrap().is_empty());

    let removed = harness
        .send(
            Method::DELETE,
            &format!("/docs/key?versionId={version}"),
            &[],
            b"",
        )
        .await;

    assert_eq!(removed.status, StatusCode::NO_CONTENT);
    assert_eq!(removed.header("x-amz-version-id"), Some(version));
    assert_eq!(removed.header("x-amz-delete-marker"), None);
    assert_eq!(
        *blobs.deleted.lock().unwrap(),
        *blobs.written.lock().unwrap()
    );
}

/// MD5 of `hello world`, as `Content-MD5` carries it.
const HELLO_MD5: &str = "XrY7u+Ae7tCTyyK7j1rNww==";
/// CRC32C of `hello world`, as `x-amz-checksum-crc32c` carries it.
const HELLO_CRC32C: &str = "yZRlqg==";

#[tokio::test]
async fn matching_content_md5_is_accepted() {
    let harness = Harness::in_memory().await;
    harness.create_bucket("docs").await;

    let put = harness
        .send(
            Method::PUT,
            "/docs/hello",
            &[("content-md5", HELLO_MD5)],
            b"hello world",
        )
        .await;

    assert_eq!(put.status, StatusCode::OK, "{}", put.text());
    assert_eq!(
        harness.get("/docs/hello").await.body.as_ref(),
        b"hello world"
    );
}

#[tokio::test]
async fn wrong_content_md5_is_bad_digest_and_keeps_nothing() {
    let blobs = Arc::new(RecordingBlobs::default());
    let harness = Harness::start(Arc::new(InMemoryMetadata::new()), blobs.clone()).await;
    harness.create_bucket("docs").await;

    let reply = harness
        .send(
            Method::PUT,
            "/docs/hello",
            &[("content-md5", "AAAAAAAAAAAAAAAAAAAAAA==")],
            b"hello world",
        )
        .await;

    assert_xml_error(&reply, StatusCode::BAD_REQUEST, "BadDigest");
    assert!(
        reply.text().contains(&format!(
            "expected AAAAAAAAAAAAAAAAAAAAAA==, computed {HELLO_MD5}"
        )),
        "{}",
        reply.text()
    );
    // The fresh blob was deleted and no metadata points at anything.
    let written = blobs.written.lock().unwrap().clone();
    assert_eq!(written.len(), 1);
    assert_eq!(*blobs.deleted.lock().unwrap(), written);
    assert_xml_error(
        &harness.get("/docs/hello").await,
        StatusCode::NOT_FOUND,
        "NoSuchKey",
    );
}

#[tokio::test]
async fn bad_digest_leaves_an_existing_object_untouched() {
    let harness = Harness::in_memory().await;
    harness.create_bucket("docs").await;
    harness.put("/docs/key", b"original").await;

    for (name, value) in [
        ("content-md5", "AAAAAAAAAAAAAAAAAAAAAA=="),
        ("x-amz-checksum-crc32c", "AAAAAA=="),
    ] {
        let reply = harness
            .send(Method::PUT, "/docs/key", &[(name, value)], b"replacement")
            .await;
        assert_xml_error(&reply, StatusCode::BAD_REQUEST, "BadDigest");
    }

    let get = harness.get("/docs/key").await;
    assert_eq!(get.status, StatusCode::OK);
    assert_eq!(get.body.as_ref(), b"original");
    assert!(get.header("x-amz-checksum-crc32c").is_none());
}

#[tokio::test]
async fn malformed_digest_headers_are_invalid_digest_before_any_write() {
    let blobs = Arc::new(RecordingBlobs::default());
    let harness = Harness::start(Arc::new(InMemoryMetadata::new()), blobs.clone()).await;
    harness.create_bucket("docs").await;

    for (name, value) in [
        ("content-md5", "not base64!"),
        ("content-md5", "AAAA"),
        ("x-amz-checksum-crc32c", "%%%"),
        ("x-amz-checksum-crc32c", HELLO_MD5),
    ] {
        let reply = harness
            .send(Method::PUT, "/docs/key", &[(name, value)], b"hello world")
            .await;
        assert_xml_error(&reply, StatusCode::BAD_REQUEST, "InvalidDigest");
    }

    assert!(blobs.written.lock().unwrap().is_empty());
    assert_xml_error(
        &harness.get("/docs/key").await,
        StatusCode::NOT_FOUND,
        "NoSuchKey",
    );
}

#[tokio::test]
async fn crc32c_is_verified_stored_and_reported() {
    let harness = Harness::in_memory().await;
    harness.create_bucket("docs").await;

    let put = harness
        .send(
            Method::PUT,
            "/docs/hello",
            &[("x-amz-checksum-crc32c", HELLO_CRC32C)],
            b"hello world",
        )
        .await;
    assert_eq!(put.status, StatusCode::OK, "{}", put.text());
    assert_eq!(put.header("x-amz-checksum-crc32c"), Some(HELLO_CRC32C));

    let get = harness.get("/docs/hello").await;
    assert_eq!(get.body.as_ref(), b"hello world");
    assert_eq!(get.header("x-amz-checksum-crc32c"), Some(HELLO_CRC32C));
    let head = harness.send(Method::HEAD, "/docs/hello", &[], b"").await;
    assert_eq!(head.status, StatusCode::OK);
    assert_eq!(head.header("x-amz-checksum-crc32c"), Some(HELLO_CRC32C));

    let wrong = harness
        .send(
            Method::PUT,
            "/docs/other",
            &[("x-amz-checksum-crc32c", "AAAAAA==")],
            b"hello world",
        )
        .await;
    assert_xml_error(&wrong, StatusCode::BAD_REQUEST, "BadDigest");
    assert!(
        wrong
            .text()
            .contains(&format!("expected AAAAAA==, computed {HELLO_CRC32C}")),
        "{}",
        wrong.text()
    );
    assert_xml_error(
        &harness.get("/docs/other").await,
        StatusCode::NOT_FOUND,
        "NoSuchKey",
    );
}

fn limited(max_object_size: u64) -> Limits {
    Limits {
        max_object_size,
        ..Limits::default()
    }
}

#[tokio::test]
async fn declared_oversized_upload_is_refused_before_the_body() {
    let blobs = Arc::new(RecordingBlobs::default());
    let harness =
        Harness::start_with(Arc::new(InMemoryMetadata::new()), blobs.clone(), limited(8)).await;
    harness.create_bucket("docs").await;

    let at_limit = harness.put("/docs/fits", b"12345678").await;
    assert_eq!(at_limit.status, StatusCode::OK, "{}", at_limit.text());

    let over = harness.put("/docs/big", b"123456789").await;
    assert_xml_error(&over, StatusCode::BAD_REQUEST, "EntityTooLarge");
    assert_eq!(
        blobs.written.lock().unwrap().len(),
        1,
        "only the fitting one"
    );
    assert_xml_error(
        &harness.get("/docs/big").await,
        StatusCode::NOT_FOUND,
        "NoSuchKey",
    );
}

/// Sends raw bytes on a fresh connection and reads until the server closes it.
async fn raw_exchange(addr: std::net::SocketAddr, request: &[u8]) -> String {
    let mut stream = TcpStream::connect(addr).await.expect("connect");
    stream.write_all(request).await.expect("write");
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut response))
        .await
        .expect("server closes the connection")
        .expect("read");
    String::from_utf8(response).expect("utf-8 response")
}

#[tokio::test]
async fn chunked_oversized_upload_is_cut_off_while_streaming() {
    let blobs = Arc::new(RecordingBlobs::default());
    let harness = Harness::start_with(
        Arc::new(InMemoryMetadata::new()),
        blobs.clone(),
        limited(16),
    )
    .await;
    harness.create_bucket("docs").await;

    // No Content-Length: only the stream limit can catch it.
    let request = b"PUT /docs/big HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\
                    Transfer-Encoding: chunked\r\n\r\n\
                    10\r\n0123456789abcdef\r\n10\r\n0123456789abcdef\r\n0\r\n\r\n";
    let response = raw_exchange(harness.addr, request).await;

    assert!(response.starts_with("HTTP/1.1 400"), "{response}");
    assert!(
        response.contains("<Code>EntityTooLarge</Code>"),
        "{response}"
    );
    assert!(blobs.written.lock().unwrap().is_empty());
    assert_xml_error(
        &harness.get("/docs/big").await,
        StatusCode::NOT_FOUND,
        "NoSuchKey",
    );
}

#[tokio::test]
async fn idle_connections_are_closed_after_the_header_timeout() {
    let harness = Harness::start_with(
        Arc::new(InMemoryMetadata::new()),
        Arc::new(InMemoryBlobs::new()),
        Limits {
            header_read_timeout: Duration::from_millis(200),
            ..Limits::default()
        },
    )
    .await;

    // Silent, and stalled in the middle of a request head.
    for request in [&b""[..], b"GET /docs/key HTTP/1.1\r\nHost: te"] {
        let mut stream = TcpStream::connect(harness.addr).await.expect("connect");
        stream.write_all(request).await.expect("write");
        let mut sink = Vec::new();
        let closed =
            tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut sink)).await;
        assert!(closed.is_ok(), "connection still open after 5 s");
    }
}

/// Reads one response head from a kept-alive connection.
async fn read_head(stream: &mut TcpStream) -> String {
    let mut head = Vec::new();
    let mut byte = [0; 1];
    while !head.ends_with(b"\r\n\r\n") {
        let read = stream.read(&mut byte).await.expect("read");
        assert_eq!(read, 1, "closed before a full response head");
        head.push(byte[0]);
    }
    String::from_utf8(head).expect("utf-8 head")
}

#[tokio::test]
async fn connections_beyond_the_cap_are_closed() {
    let harness = Harness::start_with(
        Arc::new(InMemoryMetadata::new()),
        Arc::new(InMemoryBlobs::new()),
        Limits {
            max_connections: 1,
            ..Limits::default()
        },
    )
    .await;
    let request = b"PUT /docs HTTP/1.1\r\nHost: test\r\nContent-Length: 0\r\n\r\n";

    // The first connection is served and stays open.
    let mut first = TcpStream::connect(harness.addr).await.expect("connect");
    first.write_all(request).await.expect("write");
    assert!(read_head(&mut first).await.starts_with("HTTP/1.1 200"));

    // The second is closed without an answer instead of waiting.
    let mut second = TcpStream::connect(harness.addr).await.expect("connect");
    let _ = second.write_all(request).await;
    let mut sink = Vec::new();
    let closed = tokio::time::timeout(Duration::from_secs(5), second.read_to_end(&mut sink))
        .await
        .expect("over-cap connection closed promptly");
    assert!(closed.map_or(true, |_| sink.is_empty()), "got an answer");

    // Releasing the slot lets a new connection in.
    drop(first);
    let mut served = false;
    for _ in 0..50 {
        let response = raw_exchange(
            harness.addr,
            b"DELETE /docs HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n",
        )
        .await;
        if response.starts_with("HTTP/1.1 204") {
            served = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(served, "slot was never released");
}

#[test]
fn default_limits_match_the_s3_single_put_limit() {
    let limits = Limits::default();

    assert_eq!(limits.max_object_size, 5_368_709_120);
    assert_eq!(limits.max_connections, 256);
    assert_eq!(limits.header_read_timeout, Duration::from_secs(30));
}

/// A blob store whose reads fail with a detail clients must never see.
#[derive(Default)]
struct FailingReads {
    inner: InMemoryBlobs,
}

const SECRET_DETAIL: &str = "open /srv/vnrt/blobs/ab/cd: permission denied";

#[async_trait]
impl BlobStore for FailingReads {
    async fn put(&self, body: ByteStream) -> Result<BlobRef> {
        self.inner.put(body).await
    }

    async fn get(&self, _id: &BlobId, _range: Option<ByteRange>) -> Result<ByteStream> {
        Err(Error::Blob(SECRET_DETAIL.into()))
    }

    async fn delete(&self, id: &BlobId) -> Result<()> {
        self.inner.delete(id).await
    }
}

#[tokio::test]
async fn internal_read_failures_hide_their_details() {
    let harness = Harness::start(
        Arc::new(InMemoryMetadata::new()),
        Arc::new(FailingReads::default()),
    )
    .await;
    harness.create_bucket("docs").await;
    harness.put("/docs/key", b"payload").await;

    let reply = harness.get("/docs/key").await;

    assert_xml_error(&reply, StatusCode::INTERNAL_SERVER_ERROR, "InternalError");
    let text = reply.text();
    assert!(!text.contains("/srv/vnrt"), "{text}");
    assert!(!text.contains("permission denied"), "{text}");
}

#[tokio::test]
async fn overwrite_serves_the_latest_bytes() {
    let harness = Harness::in_memory().await;
    harness.create_bucket("docs").await;
    harness.put("/docs/key", b"first version").await;

    let second = harness.put("/docs/key", b"hello world").await;
    assert_eq!(second.status, StatusCode::OK);

    let get = harness.get("/docs/key").await;
    assert_eq!(get.body.as_ref(), b"hello world");
    assert_eq!(
        get.header("etag"),
        Some("\"5eb63bbbe01eeed093cb22bb8f5acdc3\"")
    );
    assert_eq!(get.header("content-length"), Some("11"));
}

#[tokio::test]
async fn head_on_a_missing_bucket_is_404_without_a_body() {
    let harness = Harness::in_memory().await;

    let reply = harness.send(Method::HEAD, "/ghost/key", &[], b"").await;

    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert!(reply.body.is_empty());
}

/// The `x-amz-version-id` a reply carries.
fn version_of(reply: &Reply) -> String {
    reply
        .header("x-amz-version-id")
        .unwrap_or_else(|| panic!("no x-amz-version-id: {:?}", reply.headers))
        .to_owned()
}

#[tokio::test]
async fn overwrites_keep_every_version_readable_by_id() {
    let harness = Harness::in_memory().await;
    harness.create_bucket("docs").await;
    let bodies: [&[u8]; 3] = [b"first", b"second body", b"third"];
    let mut versions = Vec::new();
    for body in bodies {
        let put = harness.put("/docs/key", body).await;
        assert_eq!(put.status, StatusCode::OK, "{}", put.text());
        versions.push(version_of(&put));
    }

    assert!(
        versions[0] != versions[1] && versions[1] != versions[2] && versions[0] != versions[2],
        "{versions:?}"
    );
    let current = harness.get("/docs/key").await;
    assert_eq!(current.status, StatusCode::OK);
    assert_eq!(current.body.as_ref(), b"third");
    assert_eq!(version_of(&current), versions[2]);
    for (body, version) in bodies.iter().zip(&versions) {
        let path = format!("/docs/key?versionId={version}");
        let get = harness.get(&path).await;
        assert_eq!(get.status, StatusCode::OK, "{}", get.text());
        assert_eq!(get.body.as_ref(), *body);
        assert_eq!(version_of(&get), *version);

        let head = harness.send(Method::HEAD, &path, &[], b"").await;
        assert_eq!(head.status, StatusCode::OK);
        assert_eq!(version_of(&head), *version);
        assert_eq!(
            head.header("content-length"),
            Some(body.len().to_string().as_str())
        );
    }
    // A ranged read of an old version slices that version's bytes.
    let ranged = harness
        .send(
            Method::GET,
            &format!("/docs/key?versionId={}", versions[1]),
            &[("range", "bytes=0-5")],
            b"",
        )
        .await;
    assert_eq!(ranged.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(ranged.body.as_ref(), b"second");

    // Listing still shows the key once, as its current version.
    let listing = harness.get("/docs?list-type=2").await.text();
    assert_eq!(listing.matches("<Key>key</Key>").count(), 1, "{listing}");
    assert!(listing.contains("<Size>5</Size>"), "{listing}");
}

#[tokio::test]
async fn deleting_creates_a_marker_and_keeps_the_history() {
    let harness = Harness::in_memory().await;
    harness.create_bucket("docs").await;
    let data = version_of(&harness.put("/docs/key", b"kept bytes").await);

    let deleted = harness.send(Method::DELETE, "/docs/key", &[], b"").await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    assert_eq!(deleted.header("x-amz-delete-marker"), Some("true"));
    let marker = version_of(&deleted);
    assert_ne!(marker, data);

    let get = harness.get("/docs/key").await;
    assert_xml_error(&get, StatusCode::NOT_FOUND, "NoSuchKey");
    assert_eq!(get.header("x-amz-delete-marker"), Some("true"));
    assert_eq!(version_of(&get), marker);
    let head = harness.send(Method::HEAD, "/docs/key", &[], b"").await;
    assert_eq!(head.status, StatusCode::NOT_FOUND);
    assert!(head.body.is_empty());
    assert_eq!(head.header("x-amz-delete-marker"), Some("true"));
    assert_eq!(version_of(&head), marker);

    let old = harness.get(&format!("/docs/key?versionId={data}")).await;
    assert_eq!(old.status, StatusCode::OK);
    assert_eq!(old.body.as_ref(), b"kept bytes");
    assert_eq!(old.header("x-amz-delete-marker"), None);

    let named_marker = harness.get(&format!("/docs/key?versionId={marker}")).await;
    assert_xml_error(&named_marker, StatusCode::NOT_FOUND, "NoSuchVersion");
    assert_eq!(named_marker.header("x-amz-delete-marker"), Some("true"));
    assert_eq!(version_of(&named_marker), marker);

    let unknown = harness
        .get("/docs/key?versionId=0000000000000001deadbeef")
        .await;
    assert_xml_error(&unknown, StatusCode::NOT_FOUND, "NoSuchVersion");
    assert_eq!(unknown.header("x-amz-delete-marker"), None);
    let malformed = harness.get("/docs/key?versionId=not-a-version").await;
    assert_xml_error(&malformed, StatusCode::BAD_REQUEST, "InvalidArgument");
    assert_xml_error(
        &harness.get(&format!("/ghost/key?versionId={data}")).await,
        StatusCode::NOT_FOUND,
        "NoSuchBucket",
    );

    let listing = harness.get("/docs?list-type=2").await.text();
    assert!(listing.contains("<KeyCount>0</KeyCount>"), "{listing}");
}

#[tokio::test]
async fn removing_the_marker_recovers_the_previous_version() {
    let harness = Harness::in_memory().await;
    harness.create_bucket("docs").await;
    harness.put("/docs/key", b"older").await;
    let newest = version_of(&harness.put("/docs/key", b"newest").await);
    let marker = version_of(&harness.send(Method::DELETE, "/docs/key", &[], b"").await);

    let removed = harness
        .send(
            Method::DELETE,
            &format!("/docs/key?versionId={marker}"),
            &[],
            b"",
        )
        .await;
    assert_eq!(removed.status, StatusCode::NO_CONTENT);
    assert_eq!(version_of(&removed), marker);
    assert_eq!(removed.header("x-amz-delete-marker"), Some("true"));

    let get = harness.get("/docs/key").await;
    assert_eq!(get.status, StatusCode::OK);
    assert_eq!(get.body.as_ref(), b"newest");
    assert_eq!(version_of(&get), newest);

    // Removing the newest data version falls back to the one before it.
    harness
        .send(
            Method::DELETE,
            &format!("/docs/key?versionId={newest}"),
            &[],
            b"",
        )
        .await;
    assert_eq!(harness.get("/docs/key").await.body.as_ref(), b"older");
}

#[tokio::test]
async fn a_lone_delete_marker_keeps_the_bucket() {
    let harness = Harness::in_memory().await;
    harness.create_bucket("docs").await;
    let data = version_of(&harness.put("/docs/key", b"payload").await);
    let marker = version_of(&harness.send(Method::DELETE, "/docs/key", &[], b"").await);
    let removed = harness
        .send(
            Method::DELETE,
            &format!("/docs/key?versionId={data}"),
            &[],
            b"",
        )
        .await;
    assert_eq!(removed.status, StatusCode::NO_CONTENT);
    assert_xml_error(
        &harness.get(&format!("/docs/key?versionId={data}")).await,
        StatusCode::NOT_FOUND,
        "NoSuchVersion",
    );

    let refused = harness.send(Method::DELETE, "/docs", &[], b"").await;
    assert_xml_error(&refused, StatusCode::CONFLICT, "BucketNotEmpty");

    harness
        .send(
            Method::DELETE,
            &format!("/docs/key?versionId={marker}"),
            &[],
            b"",
        )
        .await;
    let deleted = harness.send(Method::DELETE, "/docs", &[], b"").await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn removing_an_unknown_version_changes_nothing() {
    let blobs = Arc::new(RecordingBlobs::default());
    let harness = Harness::start(Arc::new(InMemoryMetadata::new()), blobs.clone()).await;
    harness.create_bucket("docs").await;
    let data = version_of(&harness.put("/docs/key", b"payload").await);
    let unknown = "0000000000000001deadbeef";

    let reply = harness
        .send(
            Method::DELETE,
            &format!("/docs/key?versionId={unknown}"),
            &[],
            b"",
        )
        .await;

    assert_eq!(reply.status, StatusCode::NO_CONTENT);
    assert_eq!(version_of(&reply), unknown);
    assert!(blobs.deleted.lock().unwrap().is_empty());
    let get = harness.get("/docs/key").await;
    assert_eq!(get.body.as_ref(), b"payload");
    assert_eq!(version_of(&get), data);
}

#[tokio::test]
async fn a_rejected_upload_leaves_no_version() {
    let harness = Harness::in_memory().await;
    harness.create_bucket("docs").await;
    let original = version_of(&harness.put("/docs/key", b"original").await);

    let rejected = harness
        .send(
            Method::PUT,
            "/docs/key",
            &[("content-md5", "AAAAAAAAAAAAAAAAAAAAAA==")],
            b"replacement",
        )
        .await;

    assert_xml_error(&rejected, StatusCode::BAD_REQUEST, "BadDigest");
    assert_eq!(rejected.header("x-amz-version-id"), None);
    let get = harness.get("/docs/key").await;
    assert_eq!(get.body.as_ref(), b"original");
    assert_eq!(version_of(&get), original, "no new version became current");
}

#[tokio::test]
async fn list_object_versions_is_not_implemented() {
    let harness = Harness::in_memory().await;
    harness.create_bucket("docs").await;
    harness.put("/docs/key", b"payload").await;

    for path in ["/docs?versions", "/docs?versions&prefix=k"] {
        assert_xml_error(
            &harness.get(path).await,
            StatusCode::NOT_IMPLEMENTED,
            "NotImplemented",
        );
    }
    assert_xml_error(
        &harness
            .send(Method::PUT, "/docs/key?versionId=null", &[], b"x")
            .await,
        StatusCode::NOT_IMPLEMENTED,
        "NotImplemented",
    );
}
