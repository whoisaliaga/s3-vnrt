//! End-to-end tests: a real TCP listener, the real server loop, a hyper client.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use bytes::Bytes;
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt as _, Full};
use hyper::body::Incoming;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use tokio::net::TcpListener;
use vnrt_core::memory::{InMemoryBlobs, InMemoryMetadata};
use vnrt_core::{
    BlobId, BlobRef, BlobStore, BucketInfo, BucketName, ByteRange, ByteStream, Error, ListQuery,
    MetadataStore, ObjectKey, ObjectMeta, ObjectPage, Result,
};
use vnrt_http::App;

/// A running server and a client pointed at it.
struct Harness {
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
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(App::new(meta, blobs).serve(listener));

        Self {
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
    harness.put("/docs/abc", b"data").await;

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
        (Method::GET, "/", vec![]),
        (Method::GET, "/docs", vec![]),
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
    async fn put_object(&self, _meta: &ObjectMeta) -> Result<()> {
        Err(Error::Metadata("disk full".into()))
    }
    async fn get_object(&self, bucket: &BucketName, key: &ObjectKey) -> Result<Option<ObjectMeta>> {
        self.inner.get_object(bucket, key).await
    }
    async fn delete_object(
        &self,
        bucket: &BucketName,
        key: &ObjectKey,
    ) -> Result<Option<ObjectMeta>> {
        self.inner.delete_object(bucket, key).await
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
async fn deleting_an_object_deletes_its_blob() {
    let blobs = Arc::new(RecordingBlobs::default());
    let harness = Harness::start(Arc::new(InMemoryMetadata::new()), blobs.clone()).await;
    harness.create_bucket("docs").await;
    harness.put("/docs/key", b"payload").await;

    let reply = harness.send(Method::DELETE, "/docs/key", &[], b"").await;

    assert_eq!(reply.status, StatusCode::NO_CONTENT);
    assert_eq!(
        *blobs.deleted.lock().unwrap(),
        *blobs.written.lock().unwrap()
    );
}
