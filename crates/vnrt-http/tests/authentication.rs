//! End-to-end authentication: a real listener with SigV4 switched on, requests
//! signed by `vnrt_auth::Signer`, and stores that count every call so a refused
//! request provably reached nothing.

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use bytes::Bytes;
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt as _, Full};
use hyper::body::{Body, Frame, Incoming};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use tokio::net::TcpListener;
use vnrt_auth::{
    Header, RequestHead, SecretKey, Signer, UNSIGNED_PAYLOAD, Verifier, format_amz_date, sha256_hex,
};
use vnrt_core::memory::{InMemoryBlobs, InMemoryMetadata};
use vnrt_core::{
    BlobId, BlobRef, BlobStore, BucketInfo, BucketName, ByteRange, ByteStream, DeleteOutcome,
    ListQuery, MetadataStore, NewObject, ObjectKey, ObjectMeta, ObjectPage, Result, VersionId,
};
use vnrt_http::{App, Authentication};

const ACCESS_KEY: &str = "test-access-key";
const SECRET: &str = "test-secret-key";
const REGION: &str = "us-east-1";

/// Counts every call into the metadata store.
#[derive(Default)]
struct CountingMetadata {
    inner: InMemoryMetadata,
    calls: AtomicUsize,
    object_writes: AtomicUsize,
}

impl CountingMetadata {
    fn tick(&self) {
        self.calls.fetch_add(1, Ordering::SeqCst);
    }
}

#[async_trait]
impl MetadataStore for CountingMetadata {
    async fn create_bucket(&self, bucket: &BucketName) -> Result<()> {
        self.tick();
        self.inner.create_bucket(bucket).await
    }
    async fn delete_bucket(&self, bucket: &BucketName) -> Result<()> {
        self.tick();
        self.inner.delete_bucket(bucket).await
    }
    async fn get_bucket(&self, bucket: &BucketName) -> Result<Option<BucketInfo>> {
        self.tick();
        self.inner.get_bucket(bucket).await
    }
    async fn list_buckets(&self) -> Result<Vec<BucketInfo>> {
        self.tick();
        self.inner.list_buckets().await
    }
    async fn put_object(&self, meta: &NewObject) -> Result<VersionId> {
        self.tick();
        self.object_writes.fetch_add(1, Ordering::SeqCst);
        self.inner.put_object(meta).await
    }
    async fn get_object(
        &self,
        bucket: &BucketName,
        key: &ObjectKey,
        version: Option<&VersionId>,
    ) -> Result<Option<ObjectMeta>> {
        self.tick();
        self.inner.get_object(bucket, key, version).await
    }
    async fn delete_object(
        &self,
        bucket: &BucketName,
        key: &ObjectKey,
        version: Option<&VersionId>,
    ) -> Result<DeleteOutcome> {
        self.tick();
        self.inner.delete_object(bucket, key, version).await
    }
    async fn list_objects(&self, query: ListQuery<'_>) -> Result<ObjectPage> {
        self.tick();
        self.inner.list_objects(query).await
    }
}

/// Counts blob writes and deletions.
#[derive(Default)]
struct CountingBlobs {
    inner: InMemoryBlobs,
    calls: AtomicUsize,
    puts: AtomicUsize,
    deletes: AtomicUsize,
}

#[async_trait]
impl BlobStore for CountingBlobs {
    async fn put(&self, body: ByteStream) -> Result<BlobRef> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.puts.fetch_add(1, Ordering::SeqCst);
        self.inner.put(body).await
    }
    async fn get(&self, id: &BlobId, range: Option<ByteRange>) -> Result<ByteStream> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.get(id, range).await
    }
    async fn delete(&self, id: &BlobId) -> Result<()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.deletes.fetch_add(1, Ordering::SeqCst);
        self.inner.delete(id).await
    }
}

struct Reply {
    status: StatusCode,
    body: Bytes,
}

impl Reply {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    fn assert_error(&self, status: StatusCode, code: &str) {
        assert_eq!(self.status, status, "{}", self.text());
        assert!(
            self.text().contains(&format!("<Code>{code}</Code>")),
            "{}",
            self.text()
        );
    }
}

/// How a test request is authenticated.
enum Auth<'a> {
    None,
    /// Header-signed with this key pair, time, and `x-amz-content-sha256`
    /// (`None` leaves the header out).
    Header {
        access_key: &'a str,
        secret: &'a str,
        time: SystemTime,
        content_sha256: Option<String>,
    },
}

impl Auth<'_> {
    /// Signed now with the configured key, promising the hash of `body`.
    fn signed(body: &[u8]) -> Self {
        Auth::Header {
            access_key: ACCESS_KEY,
            secret: SECRET,
            time: SystemTime::now(),
            content_sha256: Some(sha256_hex(body)),
        }
    }
}

struct Harness {
    host: String,
    client: Client<HttpConnector, Full<Bytes>>,
    meta: Arc<CountingMetadata>,
    blobs: Arc<CountingBlobs>,
}

impl Harness {
    async fn start() -> Self {
        Self::start_with(Verifier::new(REGION).with_key(ACCESS_KEY, SecretKey::new(SECRET))).await
    }

    async fn start_with(verifier: Verifier) -> Self {
        let meta = Arc::new(CountingMetadata::default());
        let blobs = Arc::new(CountingBlobs::default());
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let host = listener.local_addr().expect("addr").to_string();
        let app = App::new(meta.clone(), blobs.clone())
            .with_authentication(Authentication::sigv4(verifier));
        tokio::spawn(app.serve(listener));
        Self {
            host,
            client: Client::builder(TokioExecutor::new()).build_http(),
            meta,
            blobs,
        }
    }

    fn store_calls(&self) -> usize {
        self.meta.calls.load(Ordering::SeqCst) + self.blobs.calls.load(Ordering::SeqCst)
    }

    /// Sends `method target` (path plus optional query) with `body`.
    async fn send(&self, method: Method, target: &str, auth: Auth<'_>, body: &[u8]) -> Reply {
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let mut headers: Vec<(String, String)> = vec![("host".into(), self.host.clone())];
        if let Auth::Header {
            access_key,
            secret,
            time,
            content_sha256,
        } = auth
        {
            let timestamp = format_amz_date(time);
            headers.push(("x-amz-date".into(), timestamp.clone()));
            let mut signed_headers = "host;x-amz-date".to_owned();
            if let Some(hash) = &content_sha256 {
                headers.push(("x-amz-content-sha256".into(), hash.clone()));
                signed_headers = "host;x-amz-content-sha256;x-amz-date".to_owned();
            }
            let borrowed: Vec<Header<'_>> = headers
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_bytes()))
                .collect();
            let head = RequestHead {
                method: method.as_str(),
                path,
                query,
                headers: &borrowed,
            };
            let authorization = Signer::new(access_key, SecretKey::new(secret), REGION, "s3")
                .authorization(
                    &head,
                    &timestamp,
                    &signed_headers,
                    content_sha256.as_deref().unwrap_or(UNSIGNED_PAYLOAD),
                );
            headers.push(("authorization".into(), authorization));
        }

        let mut builder = Request::builder()
            .method(method)
            .uri(format!("http://{}{target}", self.host));
        for (name, value) in &headers {
            builder = builder.header(name, value);
        }
        let request = builder
            .body(Full::new(Bytes::copy_from_slice(body)))
            .expect("request");
        let response: Response<Incoming> = self.client.request(request).await.expect("response");
        let status = response.status();
        let body = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        Reply { status, body }
    }

    /// A presigned URL target for `method path`.
    fn presign(&self, method: &str, path: &str, time: SystemTime, expires: u64) -> String {
        let query = Signer::new(ACCESS_KEY, SecretKey::new(SECRET), REGION, "s3")
            .presign_query(method, path, "", &self.host, time, expires);
        format!("{path}?{query}")
    }

    async fn create_bucket(&self, name: &str) {
        let path = format!("/{name}");
        let reply = self.send(Method::PUT, &path, Auth::signed(b""), b"").await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    }
}

#[tokio::test]
async fn header_signed_requests_reach_the_data() {
    let harness = Harness::start().await;
    harness.create_bucket("signed").await;

    let put = harness
        .send(
            Method::PUT,
            "/signed/hello.txt",
            Auth::signed(b"hello"),
            b"hello",
        )
        .await;
    assert_eq!(put.status, StatusCode::OK, "{}", put.text());

    let get = harness
        .send(Method::GET, "/signed/hello.txt", Auth::signed(b""), b"")
        .await;
    assert_eq!(get.status, StatusCode::OK, "{}", get.text());
    assert_eq!(get.body.as_ref(), b"hello");

    let list = harness
        .send(
            Method::GET,
            "/signed?list-type=2&prefix=hel",
            Auth::signed(b""),
            b"",
        )
        .await;
    assert_eq!(list.status, StatusCode::OK, "{}", list.text());
    assert!(
        list.text().contains("<Key>hello.txt</Key>"),
        "{}",
        list.text()
    );

    // UNSIGNED-PAYLOAD is accepted: the body is not covered by the signature.
    let unsigned = harness
        .send(
            Method::PUT,
            "/signed/unsigned.txt",
            Auth::Header {
                access_key: ACCESS_KEY,
                secret: SECRET,
                time: SystemTime::now(),
                content_sha256: Some(UNSIGNED_PAYLOAD.to_owned()),
            },
            b"anything",
        )
        .await;
    assert_eq!(unsigned.status, StatusCode::OK, "{}", unsigned.text());
}

#[tokio::test]
async fn a_tampered_body_is_rejected_after_streaming_and_never_committed() {
    let harness = Harness::start().await;
    harness.create_bucket("tamper").await;
    let writes_before = harness.meta.object_writes.load(Ordering::SeqCst);

    // The signature covers the hash of "original"; the body that arrives differs.
    let reply = harness
        .send(
            Method::PUT,
            "/tamper/key",
            Auth::signed(b"original"),
            b"tampered",
        )
        .await;
    reply.assert_error(StatusCode::BAD_REQUEST, "XAmzContentSHA256Mismatch");

    // The body streamed into a blob, which was then discarded; no metadata.
    assert_eq!(harness.blobs.puts.load(Ordering::SeqCst), 1);
    assert_eq!(harness.blobs.deletes.load(Ordering::SeqCst), 1);
    assert_eq!(
        harness.meta.object_writes.load(Ordering::SeqCst),
        writes_before
    );
    harness
        .send(Method::GET, "/tamper/key", Auth::signed(b""), b"")
        .await
        .assert_error(StatusCode::NOT_FOUND, "NoSuchKey");
}

#[tokio::test]
async fn wrong_keys_wrong_secrets_and_skewed_clocks_reach_nothing() {
    let harness = Harness::start().await;

    let unknown = harness
        .send(
            Method::GET,
            "/",
            Auth::Header {
                access_key: "nobody",
                secret: SECRET,
                time: SystemTime::now(),
                content_sha256: Some(sha256_hex(b"")),
            },
            b"",
        )
        .await;
    unknown.assert_error(StatusCode::FORBIDDEN, "InvalidAccessKeyId");

    let wrong_secret = harness
        .send(
            Method::GET,
            "/",
            Auth::Header {
                access_key: ACCESS_KEY,
                secret: "not-the-secret",
                time: SystemTime::now(),
                content_sha256: Some(sha256_hex(b"")),
            },
            b"",
        )
        .await;
    wrong_secret.assert_error(StatusCode::FORBIDDEN, "SignatureDoesNotMatch");

    for skew in [
        SystemTime::now() - Duration::from_secs(20 * 60),
        SystemTime::now() + Duration::from_secs(20 * 60),
    ] {
        let skewed = harness
            .send(
                Method::GET,
                "/",
                Auth::Header {
                    access_key: ACCESS_KEY,
                    secret: SECRET,
                    time: skew,
                    content_sha256: Some(sha256_hex(b"")),
                },
                b"",
            )
            .await;
        skewed.assert_error(StatusCode::BAD_REQUEST, "RequestTimeTooSkewed");
    }

    assert_eq!(harness.store_calls(), 0);
}

#[tokio::test]
async fn a_missing_payload_hash_is_refused_unless_allowed() {
    let without_hash = |time| Auth::Header {
        access_key: ACCESS_KEY,
        secret: SECRET,
        time,
        content_sha256: None,
    };

    let strict = Harness::start().await;
    strict
        .send(Method::GET, "/", without_hash(SystemTime::now()), b"")
        .await
        .assert_error(StatusCode::BAD_REQUEST, "InvalidRequest");
    assert_eq!(strict.store_calls(), 0);

    let lenient = Harness::start_with(
        Verifier::new(REGION)
            .with_key(ACCESS_KEY, SecretKey::new(SECRET))
            .allow_unsigned_payload(true),
    )
    .await;
    let reply = lenient
        .send(Method::GET, "/", without_hash(SystemTime::now()), b"")
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
}

#[tokio::test]
async fn signed_streaming_uploads_are_not_implemented_yet() {
    let harness = Harness::start().await;
    harness
        .send(
            Method::PUT,
            "/bucket/key",
            Auth::Header {
                access_key: ACCESS_KEY,
                secret: SECRET,
                time: SystemTime::now(),
                content_sha256: Some("STREAMING-AWS4-HMAC-SHA256-PAYLOAD".to_owned()),
            },
            b"",
        )
        .await
        .assert_error(StatusCode::NOT_IMPLEMENTED, "NotImplemented");
    assert_eq!(harness.store_calls(), 0);
}

#[tokio::test]
async fn presigned_urls_work_until_they_expire() {
    let harness = Harness::start().await;
    harness.create_bucket("shared").await;
    let put = harness
        .send(
            Method::PUT,
            "/shared/doc.txt",
            Auth::signed(b"shared"),
            b"shared",
        )
        .await;
    assert_eq!(put.status, StatusCode::OK, "{}", put.text());

    let valid = harness.presign("GET", "/shared/doc.txt", SystemTime::now(), 300);
    let reply = harness.send(Method::GET, &valid, Auth::None, b"").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    assert_eq!(reply.body.as_ref(), b"shared");

    // A presigned PUT carries UNSIGNED-PAYLOAD by default.
    let upload = harness.presign("PUT", "/shared/up.txt", SystemTime::now(), 300);
    let reply = harness.send(Method::PUT, &upload, Auth::None, b"up").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());

    let calls_before = harness.store_calls();
    let expired = harness.presign(
        "GET",
        "/shared/doc.txt",
        SystemTime::now() - Duration::from_secs(3600),
        60,
    );
    harness
        .send(Method::GET, &expired, Auth::None, b"")
        .await
        .assert_error(StatusCode::FORBIDDEN, "AccessDenied");

    // The signature covers the method and the path.
    let other_key = valid.replace("doc.txt", "up.txt");
    harness
        .send(Method::GET, &other_key, Auth::None, b"")
        .await
        .assert_error(StatusCode::FORBIDDEN, "SignatureDoesNotMatch");
    harness
        .send(Method::DELETE, &valid, Auth::None, b"")
        .await
        .assert_error(StatusCode::FORBIDDEN, "SignatureDoesNotMatch");

    let too_long = harness.presign("GET", "/shared/doc.txt", SystemTime::now(), 604_801);
    harness
        .send(Method::GET, &too_long, Auth::None, b"")
        .await
        .assert_error(StatusCode::BAD_REQUEST, "AuthorizationQueryParametersError");
    assert_eq!(harness.store_calls(), calls_before);
}

#[tokio::test]
async fn requests_without_credentials_reach_nothing() {
    let harness = Harness::start().await;
    for (method, target) in [
        (Method::GET, "/"),
        (Method::PUT, "/bucket"),
        (Method::PUT, "/bucket/key"),
        (Method::GET, "/bucket/key"),
        (Method::GET, "/bucket?list-type=2"),
        (Method::DELETE, "/bucket/key"),
        (Method::POST, "/bucket/key?uploads"),
    ] {
        harness
            .send(method, target, Auth::None, b"payload")
            .await
            .assert_error(StatusCode::FORBIDDEN, "AccessDenied");
    }
    let head = harness.send(Method::HEAD, "/bucket", Auth::None, b"").await;
    assert_eq!(head.status, StatusCode::FORBIDDEN);
    assert!(head.body.is_empty());

    let malformed = harness
        .send_raw_authorization("AWS4-HMAC-SHA256 Credential=only")
        .await;
    malformed.assert_error(StatusCode::BAD_REQUEST, "AuthorizationHeaderMalformed");

    assert_eq!(harness.store_calls(), 0);
}

impl Harness {
    async fn send_raw_authorization(&self, authorization: &str) -> Reply {
        let request = Request::builder()
            .method(Method::GET)
            .uri(format!("http://{}/", self.host))
            .header("authorization", authorization)
            .header("x-amz-date", format_amz_date(SystemTime::now()))
            .body(Full::new(Bytes::new()))
            .expect("request");
        let response = self.client.request(request).await.expect("response");
        let status = response.status();
        let body = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        Reply { status, body }
    }
}

/// A request body that records whether anything ever polled it.
struct WatchedBody {
    polled: Arc<AtomicBool>,
}

impl Body for WatchedBody {
    type Data = Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<std::result::Result<Frame<Bytes>, Self::Error>>> {
        self.polled.store(true, Ordering::SeqCst);
        Poll::Ready(Some(Ok(Frame::data(Bytes::from_static(b"payload")))))
    }
}

#[tokio::test]
async fn a_refused_upload_never_reads_its_body() {
    let meta = Arc::new(CountingMetadata::default());
    let blobs = Arc::new(CountingBlobs::default());
    let app = App::new(meta.clone(), blobs.clone()).with_authentication(Authentication::sigv4(
        Verifier::new(REGION).with_key(ACCESS_KEY, SecretKey::new(SECRET)),
    ));

    let polled = Arc::new(AtomicBool::new(false));
    let request = Request::builder()
        .method(Method::PUT)
        .uri("/bucket/key")
        .header("host", "localhost")
        .body(WatchedBody {
            polled: polled.clone(),
        })
        .expect("request");
    let response = app.handle(request).await;

    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(!polled.load(Ordering::SeqCst), "the body was read");
    assert_eq!(
        meta.calls.load(Ordering::SeqCst) + blobs.calls.load(Ordering::SeqCst),
        0
    );
}

#[tokio::test]
async fn app_new_stays_anonymous_until_switched() {
    let app = App::new(
        Arc::new(InMemoryMetadata::new()),
        Arc::new(InMemoryBlobs::new()),
    );
    assert!(app.authentication().is_anonymous());
    let response = app
        .handle(
            Request::builder()
                .method(Method::GET)
                .uri("/")
                .body(Full::new(Bytes::new()))
                .expect("request"),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);

    let app = app.with_authentication(Authentication::sigv4(Verifier::new(REGION)));
    assert!(!app.authentication().is_anonymous());
}
