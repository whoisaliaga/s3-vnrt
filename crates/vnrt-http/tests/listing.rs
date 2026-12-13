//! Listings end to end: `ListBuckets`, `HeadBucket`, and `ListObjectsV2` over a
//! real TCP listener. Every listing body is checked for well-formedness.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use bytes::Bytes;
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt as _, Full};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use tokio::net::TcpListener;
use vnrt_core::memory::{InMemoryBlobs, InMemoryMetadata};
use vnrt_core::{
    BucketInfo, BucketName, DeleteOutcome, ListQuery, MetadataStore, NewObject, ObjectKey,
    ObjectMeta, ObjectPage, Result, VersionId,
};
use vnrt_http::App;

/// The keys of the reference bucket, in index order.
const KEYS: &[&str] = &[
    "a.txt",
    "logs/2026-01.log",
    "logs/2026-02.log",
    "logs/2026-03.log",
    "logs/nested/deep.log",
    "z&<>\"name.txt",
];

struct Harness {
    base: String,
    client: Client<HttpConnector, Full<Bytes>>,
}

struct Reply {
    status: StatusCode,
    headers: http::HeaderMap,
    body: String,
}

impl Harness {
    async fn start(meta: Arc<dyn MetadataStore>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(App::new(meta, Arc::new(InMemoryBlobs::new())).serve(listener));
        Self {
            base: format!("http://{addr}"),
            client: Client::builder(TokioExecutor::new()).build_http(),
        }
    }

    async fn in_memory() -> Self {
        Self::start(Arc::new(InMemoryMetadata::new())).await
    }

    async fn send(&self, method: Method, path: &str) -> Reply {
        let request = Request::builder()
            .method(method)
            .uri(format!("{}{path}", self.base))
            .body(Full::new(Bytes::from_static(b"x")))
            .expect("request");
        let response = self.client.request(request).await.expect("response");
        let (parts, body) = response.into_parts();
        let body = body.collect().await.expect("body").to_bytes();
        Reply {
            status: parts.status,
            headers: parts.headers,
            body: String::from_utf8(body.to_vec()).expect("utf-8 body"),
        }
    }

    async fn ok(&self, method: Method, path: &str) {
        let reply = self.send(method, path).await;
        assert_eq!(reply.status, StatusCode::OK, "{path}: {}", reply.body);
    }

    /// Creates `bucket` holding [`KEYS`].
    async fn reference_bucket(&self, bucket: &str) {
        self.ok(Method::PUT, &format!("/{bucket}")).await;
        for key in KEYS {
            self.ok(Method::PUT, &format!("/{bucket}/{}", encode(key)))
                .await;
        }
    }

    /// Lists and checks the response is a well-formed `ListBucketResult`.
    async fn list(&self, bucket: &str, query: &str) -> Page {
        let reply = self
            .send(Method::GET, &format!("/{bucket}?list-type=2{query}"))
            .await;
        assert_eq!(reply.status, StatusCode::OK, "{query}: {}", reply.body);
        assert_eq!(
            reply.headers.get("content-type").unwrap(),
            "application/xml"
        );
        assert_well_formed(&reply.body);
        Page::parse(&reply.body)
    }

    /// Follows continuation tokens to the end, returning every page.
    async fn list_all(&self, bucket: &str, query: &str) -> Vec<Page> {
        let mut pages = vec![self.list(bucket, query).await];
        while let Some(token) = pages.last().unwrap().next_token.clone() {
            assert!(pages.len() < 50, "pagination does not terminate");
            let page = self
                .list(
                    bucket,
                    &format!("{query}&continuation-token={}", encode(&token)),
                )
                .await;
            pages.push(page);
        }
        pages
    }
}

/// Percent-encodes everything but unreserved characters.
fn encode(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (byte as char).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect()
}

/// The fields of a `ListBucketResult` the tests look at.
#[derive(Debug)]
struct Page {
    keys: Vec<String>,
    common_prefixes: Vec<String>,
    key_count: usize,
    max_keys: usize,
    truncated: bool,
    next_token: Option<String>,
    xml: String,
}

impl Page {
    fn parse(xml: &str) -> Self {
        let field = |tag: &str| texts(xml, tag).into_iter().next();
        let common_prefixes = xml
            .split("<CommonPrefixes>")
            .skip(1)
            .map(|chunk| texts(chunk, "Prefix").remove(0))
            .collect();
        Self {
            keys: texts(xml, "Key"),
            common_prefixes,
            key_count: field("KeyCount").unwrap().parse().unwrap(),
            max_keys: field("MaxKeys").unwrap().parse().unwrap(),
            truncated: field("IsTruncated").unwrap() == "true",
            next_token: field("NextContinuationToken"),
            xml: xml.to_owned(),
        }
    }
}

/// Unescaped text of every `<tag>…</tag>` element, in document order.
fn texts(xml: &str, tag: &str) -> Vec<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    xml.split(open.as_str())
        .skip(1)
        .map(|chunk| unescape(chunk.split(close.as_str()).next().unwrap()))
        .collect()
}

fn unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// A minimal XML 1.0 well-formedness check: declaration, one root, balanced
/// tags, quoted attributes, and only valid entity or character references.
fn assert_well_formed(xml: &str) {
    let body = xml
        .strip_prefix("<?xml version=\"1.0\" encoding=\"UTF-8\"?>")
        .unwrap_or_else(|| panic!("missing declaration: {xml}"));
    let mut stack: Vec<&str> = Vec::new();
    let mut roots = 0;
    let mut rest = body;
    while let Some(ch) = rest.chars().next() {
        match ch {
            '<' => {
                let end = rest.find('>').unwrap_or_else(|| panic!("open tag: {xml}"));
                let tag = &rest[1..end];
                assert!(!tag.contains('<'), "'<' inside a tag: {xml}");
                if let Some(name) = tag.strip_prefix('/') {
                    assert_eq!(stack.pop(), Some(name), "unbalanced tags: {xml}");
                } else {
                    let name = tag.split_whitespace().next().unwrap();
                    assert!(!name.is_empty(), "empty tag: {xml}");
                    // Attributes: name="value" pairs, values free of '<' and raw '&'.
                    let attributes = &tag[name.len()..];
                    assert_eq!(attributes.matches('"').count() % 2, 0, "{xml}");
                    if stack.is_empty() {
                        roots += 1;
                    }
                    if !tag.ends_with('/') {
                        stack.push(name);
                    }
                }
                rest = &rest[end + 1..];
            }
            '&' => {
                let end = rest
                    .find(';')
                    .unwrap_or_else(|| panic!("open entity: {xml}"));
                let entity = &rest[1..end];
                let valid = matches!(entity, "amp" | "lt" | "gt" | "quot" | "apos")
                    || entity
                        .strip_prefix("#x")
                        .is_some_and(|hex| u32::from_str_radix(hex, 16).is_ok())
                    || entity
                        .strip_prefix('#')
                        .is_some_and(|dec| dec.parse::<u32>().is_ok());
                assert!(valid, "bad entity &{entity}; in {xml}");
                rest = &rest[end + 1..];
            }
            other => {
                assert!(
                    !stack.is_empty() || other.is_whitespace(),
                    "text outside the root: {xml}"
                );
                rest = &rest[other.len_utf8()..];
            }
        }
    }
    assert!(stack.is_empty(), "unclosed tags {stack:?}: {xml}");
    assert_eq!(roots, 1, "exactly one root: {xml}");
}

fn assert_error(reply: &Reply, status: StatusCode, code: &str) {
    assert_eq!(reply.status, status, "{}", reply.body);
    assert!(
        reply.body.contains(&format!("<Code>{code}</Code>")),
        "{}",
        reply.body
    );
}

#[test]
fn the_well_formedness_check_rejects_broken_documents() {
    for broken in [
        "<a><b></a>",
        "<a>x & y</a>",
        "<a>&bogus;</a>",
        "<a></a><b></b>",
        "<a>",
    ] {
        let doc = format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>{broken}");
        assert!(
            std::panic::catch_unwind(|| assert_well_formed(&doc)).is_err(),
            "{broken}"
        );
    }
}

#[tokio::test]
async fn list_buckets_is_sorted_with_a_fixed_owner() {
    let harness = Harness::in_memory().await;
    for name in ["zeta", "alpha", "mid.dle"] {
        harness.ok(Method::PUT, &format!("/{name}")).await;
    }

    let reply = harness.send(Method::GET, "/").await;

    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        reply.headers.get("content-type").unwrap(),
        "application/xml"
    );
    assert_well_formed(&reply.body);
    assert!(reply.body.contains(
        "<ListAllMyBucketsResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
         <Owner><ID>vnrt</ID><DisplayName>vnrt</DisplayName></Owner><Buckets><Bucket>"
    ));
    assert_eq!(texts(&reply.body, "Name"), ["alpha", "mid.dle", "zeta"]);
    for date in texts(&reply.body, "CreationDate") {
        // 2026-01-31T09:05:07.042Z
        assert_eq!(date.len(), 24, "{date}");
        assert_eq!(&date[10..11], "T");
        assert!(date.ends_with('Z'), "{date}");
    }
}

#[tokio::test]
async fn list_buckets_with_no_buckets_is_an_empty_list() {
    let harness = Harness::in_memory().await;

    let reply = harness.send(Method::GET, "/").await;

    assert_eq!(reply.status, StatusCode::OK);
    assert_well_formed(&reply.body);
    assert!(reply.body.contains("<Buckets></Buckets>"), "{}", reply.body);
}

#[tokio::test]
async fn head_bucket_reports_existence_without_a_body() {
    let harness = Harness::in_memory().await;
    harness.ok(Method::PUT, "/docs").await;

    let found = harness.send(Method::HEAD, "/docs").await;
    assert_eq!(found.status, StatusCode::OK);
    assert!(found.body.is_empty());

    let missing = harness.send(Method::HEAD, "/ghost").await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert!(missing.body.is_empty());
}

#[tokio::test]
async fn lists_every_key_with_its_attributes() {
    let harness = Harness::in_memory().await;
    harness.reference_bucket("docs").await;

    let page = harness.list("docs", "").await;

    assert_eq!(page.keys, KEYS);
    assert_eq!(page.key_count, 6);
    assert_eq!(page.max_keys, 1000);
    assert!(!page.truncated);
    assert_eq!(page.next_token, None);
    assert!(page.xml.contains("<Name>docs</Name><Prefix></Prefix>"));
    // The PUT body is "x".
    assert!(page.xml.contains(
        "<ETag>&quot;9dd4e461268c8034f5c8564e155c67a6&quot;</ETag><Size>1</Size>\
         <StorageClass>STANDARD</StorageClass>"
    ));
    assert!(
        page.xml.contains("<Key>z&amp;&lt;&gt;&quot;name.txt</Key>"),
        "{}",
        page.xml
    );
}

#[tokio::test]
async fn prefix_filters_keys() {
    let harness = Harness::in_memory().await;
    harness.reference_bucket("docs").await;

    let page = harness.list("docs", "&prefix=logs/").await;

    assert_eq!(
        page.keys,
        [
            "logs/2026-01.log",
            "logs/2026-02.log",
            "logs/2026-03.log",
            "logs/nested/deep.log"
        ]
    );
    assert!(page.xml.contains("<Prefix>logs/</Prefix>"));

    let escaped = harness
        .list("docs", &format!("&prefix={}", encode("z&<")))
        .await;
    assert_eq!(escaped.keys, ["z&<>\"name.txt"]);
    assert!(escaped.xml.contains("<Prefix>z&amp;&lt;</Prefix>"));

    let none = harness.list("docs", "&prefix=nope").await;
    assert!(none.keys.is_empty());
    assert_eq!(none.key_count, 0);
}

#[tokio::test]
async fn delimiter_rolls_keys_up_into_common_prefixes() {
    let harness = Harness::in_memory().await;
    harness.reference_bucket("docs").await;

    let top = harness.list("docs", "&delimiter=/").await;
    assert_eq!(top.keys, ["a.txt", "z&<>\"name.txt"]);
    assert_eq!(top.common_prefixes, ["logs/"]);
    assert_eq!(top.key_count, 3);
    assert!(top.xml.contains("<Delimiter>/</Delimiter>"));

    let logs = harness.list("docs", "&prefix=logs/&delimiter=/").await;
    assert_eq!(
        logs.keys,
        ["logs/2026-01.log", "logs/2026-02.log", "logs/2026-03.log"]
    );
    assert_eq!(logs.common_prefixes, ["logs/nested/"]);
    assert_eq!(logs.key_count, 4);

    // A delimiter that must be escaped in the document.
    let odd = harness
        .list("docs", &format!("&delimiter={}", encode("<")))
        .await;
    assert_eq!(odd.common_prefixes, ["z&<"]);
    assert!(odd.xml.contains("<Delimiter>&lt;</Delimiter>"));
    assert!(
        odd.xml
            .contains("<CommonPrefixes><Prefix>z&amp;&lt;</Prefix></CommonPrefixes>")
    );
}

#[tokio::test]
async fn pagination_reaches_every_key_exactly_once() {
    let harness = Harness::in_memory().await;
    harness.reference_bucket("docs").await;

    let pages = harness.list_all("docs", "&max-keys=2").await;

    assert_eq!(pages.len(), 3);
    for (index, page) in pages.iter().enumerate() {
        assert_eq!(page.max_keys, 2);
        assert_eq!(page.key_count, 2);
        assert_eq!(page.truncated, index < 2);
    }
    let keys: Vec<String> = pages.iter().flat_map(|page| page.keys.clone()).collect();
    assert_eq!(keys, KEYS);
}

#[tokio::test]
async fn pagination_with_a_delimiter_never_splits_a_group() {
    let harness = Harness::in_memory().await;
    harness.reference_bucket("docs").await;

    let pages = harness.list_all("docs", "&delimiter=/&max-keys=1").await;
    let entries: Vec<(Vec<String>, Vec<String>)> = pages
        .iter()
        .map(|page| (page.keys.clone(), page.common_prefixes.clone()))
        .collect();
    assert_eq!(
        entries,
        [
            (vec!["a.txt".to_owned()], vec![]),
            (vec![], vec!["logs/".to_owned()]),
            (vec!["z&<>\"name.txt".to_owned()], vec![]),
        ]
    );

    let nested = harness
        .list_all("docs", "&prefix=logs/&delimiter=/&max-keys=3")
        .await;
    assert_eq!(nested.len(), 2);
    assert_eq!(nested[0].keys.len(), 3);
    assert_eq!(nested[1].common_prefixes, ["logs/nested/"]);
    assert!(!nested[1].truncated);
}

#[tokio::test]
async fn start_after_resumes_after_a_plain_key() {
    let harness = Harness::in_memory().await;
    harness.reference_bucket("docs").await;

    let page = harness
        .list(
            "docs",
            &format!("&start-after={}", encode("logs/2026-02.log")),
        )
        .await;

    assert_eq!(
        page.keys,
        ["logs/2026-03.log", "logs/nested/deep.log", "z&<>\"name.txt"]
    );
    assert!(
        page.xml
            .contains("<StartAfter>logs/2026-02.log</StartAfter>")
    );

    // A continuation token wins over start-after.
    let first = harness.list("docs", "&max-keys=1").await;
    let token = first.next_token.unwrap();
    let resumed = harness
        .list(
            "docs",
            &format!("&max-keys=1&start-after=zzz&continuation-token={token}"),
        )
        .await;
    assert_eq!(resumed.keys, ["logs/2026-01.log"]);
}

#[tokio::test]
async fn zero_max_keys_is_an_empty_page() {
    let harness = Harness::in_memory().await;
    harness.reference_bucket("docs").await;

    let page = harness.list("docs", "&max-keys=0").await;

    assert!(page.keys.is_empty());
    assert_eq!(page.key_count, 0);
    assert_eq!(page.max_keys, 0);
}

#[tokio::test]
async fn invalid_arguments_are_400() {
    let harness = Harness::in_memory().await;
    harness.reference_bucket("docs").await;

    for query in [
        "&continuation-token=not*base64",
        "&continuation-token=YQ%3D%3D",
        "&continuation-token=",
        "&max-keys=-1",
        "&max-keys=ten",
    ] {
        let reply = harness
            .send(Method::GET, &format!("/docs?list-type=2{query}"))
            .await;
        assert_error(&reply, StatusCode::BAD_REQUEST, "InvalidArgument");
        assert_well_formed(&reply.body);
    }
}

#[tokio::test]
async fn listing_a_missing_bucket_is_no_such_bucket() {
    let harness = Harness::in_memory().await;

    let reply = harness.send(Method::GET, "/ghost?list-type=2").await;

    assert_error(&reply, StatusCode::NOT_FOUND, "NoSuchBucket");
}

#[tokio::test]
async fn unsupported_listing_forms_are_501() {
    let harness = Harness::in_memory().await;
    harness.reference_bucket("docs").await;

    for path in [
        "/docs",
        "/docs?prefix=logs/",
        "/docs?list-type=1",
        "/docs?list-type=2&encoding-type=url",
        "/docs?list-type=2&fetch-owner=true",
        "/docs?list-type=2&versions",
        "/docs?acl",
        "/?list-type=2",
    ] {
        let reply = harness.send(Method::GET, path).await;
        assert_error(&reply, StatusCode::NOT_IMPLEMENTED, "NotImplemented");
    }
}

/// A metadata store that records the size of every listing page it serves.
#[derive(Default)]
struct CountingMetadata {
    inner: InMemoryMetadata,
    pages: Mutex<Vec<(usize, usize)>>,
}

#[async_trait]
impl MetadataStore for CountingMetadata {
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
    async fn put_object(&self, meta: &NewObject) -> Result<VersionId> {
        self.inner.put_object(meta).await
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
        let page = self.inner.list_objects(query).await?;
        self.pages
            .lock()
            .unwrap()
            .push((query.limit, page.objects.len()));
        Ok(page)
    }
}

#[tokio::test]
async fn the_scan_stops_at_max_keys_instead_of_reading_the_bucket() {
    let meta = Arc::new(CountingMetadata::default());
    let harness = Harness::start(meta.clone()).await;
    harness.ok(Method::PUT, "/big").await;
    for index in 0..200 {
        harness.ok(Method::PUT, &format!("/big/k{index:03}")).await;
    }

    let page = harness.list("big", "&max-keys=2").await;
    assert_eq!(page.keys, ["k000", "k001"]);
    assert!(page.truncated);
    // One port page of max-keys + 1 objects, not 200.
    assert_eq!(*meta.pages.lock().unwrap(), [(3, 3)]);

    // A group larger than a page is walked page by page, never collected.
    meta.pages.lock().unwrap().clear();
    let rolled = harness.list("big", "&delimiter=k&max-keys=2").await;
    assert_eq!(rolled.common_prefixes, ["k"]);
    let pages = meta.pages.lock().unwrap().clone();
    assert!(
        pages
            .iter()
            .all(|&(limit, served)| limit == 3 && served <= 3)
    );
    assert_eq!(pages.iter().map(|&(_, served)| served).sum::<usize>(), 200);
}
