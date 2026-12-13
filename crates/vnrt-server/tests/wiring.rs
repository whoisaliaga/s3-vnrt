//! The binary's wiring over the real adapters, including a restart.

use std::path::{Path, PathBuf};

use bytes::Bytes;
use clap::Parser as _;
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt as _, Full};
use vnrt_blob::LocalBlobs;
use vnrt_core::{BlobRef, BlobStore as _};
use vnrt_http::Limits;
use vnrt_server::{Config, EXPOSURE_WARNING, METADATA_FILE, build_app, exposure_warning};

async fn call(
    app: &vnrt_http::App,
    method: Method,
    path: &str,
    body: &[u8],
) -> (StatusCode, Bytes) {
    call_with(app, method, path, &[], body).await
}

/// Calls the app directly. No `Content-Length` is set, so from the handler's
/// point of view the body has an undeclared length, like a chunked upload.
async fn call_with(
    app: &vnrt_http::App,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> (StatusCode, Bytes) {
    let mut builder = Request::builder().method(method).uri(path);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let request = builder
        .body(Full::new(Bytes::copy_from_slice(body)))
        .expect("request");
    let response = app.handle(request).await;
    let status = response.status();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    (status, body)
}

#[tokio::test]
async fn objects_survive_a_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data_dir = dir.path().join("data");

    {
        let app = build_app(&data_dir).await.expect("first start");
        assert_eq!(
            call(&app, Method::PUT, "/keep", b"").await.0,
            StatusCode::OK
        );
        assert_eq!(
            call(&app, Method::PUT, "/keep/a.txt", b"durable").await.0,
            StatusCode::OK
        );
    }
    assert!(data_dir.join(METADATA_FILE).is_file());
    assert!(data_dir.join("blobs").is_dir());

    let app = build_app(&data_dir).await.expect("second start");
    let (status, body) = call(&app, Method::GET, "/keep/a.txt", b"").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.as_ref(), b"durable");
}

#[test]
fn cli_defaults_and_overrides() {
    let defaults = Config::try_parse_from(["vnrt-server"]).expect("defaults");
    assert_eq!(defaults.listen.to_string(), "127.0.0.1:9000");
    assert_eq!(defaults.data_dir, std::path::PathBuf::from("./data"));

    let custom = Config::try_parse_from([
        "vnrt-server",
        "--listen",
        "0.0.0.0:8080",
        "--data-dir",
        "/srv/s3",
    ])
    .expect("overrides");
    assert_eq!(custom.listen.to_string(), "0.0.0.0:8080");
    assert_eq!(custom.data_dir, std::path::PathBuf::from("/srv/s3"));

    assert!(Config::try_parse_from(["vnrt-server", "--listen", "nope"]).is_err());
}

#[test]
fn cli_limits_default_to_the_s3_single_put_limit() {
    let defaults = Config::try_parse_from(["vnrt-server"]).expect("defaults");
    assert_eq!(defaults.max_object_size_bytes, 5_368_709_120);
    assert_eq!(defaults.max_connections.get(), 256);
    assert_eq!(defaults.limits(), Limits::default());

    let custom = Config::try_parse_from([
        "vnrt-server",
        "--max-object-size-bytes",
        "1024",
        "--max-connections",
        "8",
    ])
    .expect("overrides");
    let limits = custom.limits();
    assert_eq!(limits.max_object_size, 1024);
    assert_eq!(limits.max_connections, 8);
    assert_eq!(
        limits.header_read_timeout,
        Limits::default().header_read_timeout
    );

    assert!(Config::try_parse_from(["vnrt-server", "--max-connections", "0"]).is_err());
    assert!(Config::try_parse_from(["vnrt-server", "--max-object-size-bytes", "-1"]).is_err());
}

#[test]
fn non_loopback_listen_addresses_are_warned_about() {
    for loopback in ["127.0.0.1:9000", "[::1]:9000"] {
        assert_eq!(
            exposure_warning(loopback.parse().unwrap()),
            None,
            "{loopback}"
        );
    }
    for exposed in ["0.0.0.0:9000", "[::]:9000", "10.0.0.5:9000"] {
        assert_eq!(
            exposure_warning(exposed.parse().unwrap()),
            Some(EXPOSURE_WARNING),
            "{exposed}"
        );
    }
    assert!(EXPOSURE_WARNING.contains("authentication is disabled"));

    let help = <Config as clap::CommandFactory>::command()
        .render_long_help()
        .to_string();
    assert!(help.contains("not authenticated"), "{help}");
    assert!(help.contains("--max-object-size-bytes"), "{help}");
    assert!(help.contains("--max-connections"), "{help}");
}

/// Every regular file under `root`, recursively.
fn files_under(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).expect("read_dir") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                pending.push(path);
            } else {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

fn is_blob_name(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.len() == 32 && name.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[tokio::test]
async fn path_like_keys_stay_metadata_only() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data_dir = dir.path().join("data");
    let app = build_app(&data_dir).await.expect("start");
    assert_eq!(
        call(&app, Method::PUT, "/keys", b"").await.0,
        StatusCode::OK
    );

    let keys = [
        ("/keys/..%2F..%2Fescape.txt", b"dot-dot".as_slice()),
        ("/keys/%2Fetc%2Fescape.txt", b"absolute".as_slice()),
        ("/keys/a/../../../escape.txt", b"raw".as_slice()),
    ];
    for (path, body) in keys {
        assert_eq!(
            call(&app, Method::PUT, path, body).await.0,
            StatusCode::OK,
            "{path}"
        );
    }
    for (path, body) in keys {
        let (status, got) = call(&app, Method::GET, path, b"").await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(got.as_ref(), body, "{path}");
    }

    // The keys only exist in the metadata: on disk there is the database and one
    // opaque, hex-named blob per object, all inside the data directory.
    let files = files_under(dir.path());
    let (database, blobs): (Vec<_>, Vec<_>) = files
        .iter()
        .partition(|path| **path == data_dir.join(METADATA_FILE));
    assert_eq!(database.len(), 1, "{files:?}");
    assert_eq!(blobs.len(), keys.len(), "{files:?}");
    for blob in blobs {
        assert!(blob.starts_with(data_dir.join("blobs")), "{blob:?}");
        assert!(is_blob_name(blob), "{blob:?}");
    }
}

#[tokio::test]
async fn rejected_uploads_leave_no_blob_on_disk() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data_dir = dir.path().join("data");
    let app = build_app(&data_dir)
        .await
        .expect("start")
        .with_limits(Limits {
            max_object_size: 16,
            ..Limits::default()
        });
    assert_eq!(
        call(&app, Method::PUT, "/keep", b"").await.0,
        StatusCode::OK
    );
    assert_eq!(
        call(&app, Method::PUT, "/keep/a.txt", b"original").await.0,
        StatusCode::OK
    );
    let blobs_before = files_under(&data_dir.join("blobs"));
    assert_eq!(blobs_before.len(), 1);

    // Over the limit with no declared length: cut off while streaming.
    let (status, body) = call(&app, Method::PUT, "/keep/a.txt", &[b'x'; 64]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(String::from_utf8_lossy(&body).contains("<Code>EntityTooLarge</Code>"));

    // A wrong digest: written, then deleted.
    let (status, body) = call_with(
        &app,
        Method::PUT,
        "/keep/a.txt",
        &[("content-md5", "AAAAAAAAAAAAAAAAAAAAAA==")],
        b"replacement",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(String::from_utf8_lossy(&body).contains("<Code>BadDigest</Code>"));

    assert_eq!(files_under(&data_dir.join("blobs")), blobs_before);
    assert!(files_under(&data_dir.join("tmp")).is_empty());
    let (status, body) = call(&app, Method::GET, "/keep/a.txt", b"").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.as_ref(), b"original");
}

/// Unescaped text of every `<tag>…</tag>` element, in document order.
fn texts(xml: &str, tag: &str) -> Vec<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    xml.split(open.as_str())
        .skip(1)
        .map(|chunk| {
            chunk
                .split(close.as_str())
                .next()
                .unwrap()
                .replace("&lt;", "<")
                .replace("&gt;", ">")
                .replace("&quot;", "\"")
                .replace("&amp;", "&")
        })
        .collect()
}

#[tokio::test]
async fn listings_page_through_the_redb_index_after_a_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data_dir = dir.path().join("data");
    let keys = [
        "a.txt",
        "logs/2026-01.log",
        "logs/2026-02.log",
        "logs/nested/deep.log",
        "z&<>\"name.txt",
    ];

    {
        let app = build_app(&data_dir).await.expect("first start");
        assert_eq!(
            call(&app, Method::PUT, "/list", b"").await.0,
            StatusCode::OK
        );
        for key in keys {
            let path = format!(
                "/list/{}",
                key.replace('&', "%26")
                    .replace('<', "%3C")
                    .replace('>', "%3E")
                    .replace('"', "%22")
            );
            assert_eq!(call(&app, Method::PUT, &path, b"x").await.0, StatusCode::OK);
        }
    }

    let app = build_app(&data_dir).await.expect("second start");

    let (status, body) = call(&app, Method::GET, "/", b"").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(texts(std::str::from_utf8(&body).unwrap(), "Name"), ["list"]);

    assert_eq!(
        call(&app, Method::HEAD, "/list", b"").await.0,
        StatusCode::OK
    );
    assert_eq!(
        call(&app, Method::HEAD, "/ghost", b"").await.0,
        StatusCode::NOT_FOUND
    );

    // Two entries per page, rolled up on `/`, resumed with the minted token.
    let mut seen_keys = Vec::new();
    let mut seen_prefixes = Vec::new();
    let mut query = "/list?list-type=2&delimiter=/&max-keys=2".to_owned();
    for _ in 0..10 {
        let (status, body) = call(&app, Method::GET, &query, b"").await;
        assert_eq!(status, StatusCode::OK);
        let xml = std::str::from_utf8(&body).unwrap();
        seen_keys.extend(texts(xml, "Key"));
        seen_prefixes.extend(
            xml.split("<CommonPrefixes>")
                .skip(1)
                .map(|chunk| texts(chunk, "Prefix").remove(0)),
        );
        match texts(xml, "NextContinuationToken").pop() {
            Some(token) => {
                query =
                    format!("/list?list-type=2&delimiter=/&max-keys=2&continuation-token={token}")
            }
            None => break,
        }
    }
    assert_eq!(seen_keys, ["a.txt", "z&<>\"name.txt"]);
    assert_eq!(seen_prefixes, ["logs/"]);

    let (status, body) = call(&app, Method::GET, "/list?list-type=2&prefix=logs/", b"").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        texts(std::str::from_utf8(&body).unwrap(), "Key"),
        [
            "logs/2026-01.log",
            "logs/2026-02.log",
            "logs/nested/deep.log"
        ]
    );
}

/// Calls the app and keeps the response headers.
async fn call_headers(
    app: &vnrt_http::App,
    method: Method,
    path: &str,
    body: &[u8],
) -> (StatusCode, http::HeaderMap, Bytes) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .body(Full::new(Bytes::copy_from_slice(body)))
        .expect("request");
    let response = app.handle(request).await;
    let (parts, body) = response.into_parts();
    let body = body.collect().await.expect("body").to_bytes();
    (parts.status, parts.headers, body)
}

fn version_header(headers: &http::HeaderMap) -> &str {
    headers
        .get("x-amz-version-id")
        .expect("x-amz-version-id")
        .to_str()
        .expect("ascii")
}

/// Writes `meta.redb` exactly as the release before versioning (ADR-0008) did:
/// an `objects` table keyed `(bucket, key)` holding records without version
/// fields.
fn write_unversioned_database(path: &Path, bucket: &str, key: &str, blob: &BlobRef) {
    use redb::{Database, TableDefinition};
    use vnrt_core::{BucketInfo, BucketName, EntityTag, ObjectKey};

    const BUCKETS: TableDefinition<&str, &[u8]> = TableDefinition::new("buckets");
    const OBJECTS: TableDefinition<(&str, &str), &[u8]> = TableDefinition::new("objects");

    /// `ObjectMeta` exactly as it was serialized before versioning.
    #[derive(serde::Serialize)]
    struct UnversionedObject {
        bucket: BucketName,
        key: ObjectKey,
        size: u64,
        etag: EntityTag,
        content_type: Option<String>,
        user_metadata: std::collections::BTreeMap<String, String>,
        checksum_crc32c: Option<String>,
        blob: vnrt_core::BlobId,
        modified_at: std::time::SystemTime,
    }

    let owner = BucketName::parse(bucket).expect("bucket");
    let info = BucketInfo {
        name: owner.clone(),
        created_at: std::time::SystemTime::now(),
    };
    let object = UnversionedObject {
        bucket: owner.clone(),
        key: ObjectKey::parse(key).expect("key"),
        size: blob.digests.size,
        etag: EntityTag::from_md5_hex(blob.digests.md5_hex.clone()),
        content_type: Some("text/plain".into()),
        user_metadata: Default::default(),
        checksum_crc32c: None,
        blob: blob.id,
        modified_at: std::time::SystemTime::now(),
    };

    let db = Database::create(path).expect("create legacy database");
    let write = db.begin_write().expect("begin");
    {
        let mut buckets = write.open_table(BUCKETS).expect("buckets");
        buckets
            .insert(
                bucket,
                postcard::to_stdvec(&info).expect("encode").as_slice(),
            )
            .expect("insert bucket");
        let mut objects = write.open_table(OBJECTS).expect("objects");
        objects
            .insert(
                (bucket, key),
                postcard::to_stdvec(&object).expect("encode").as_slice(),
            )
            .expect("insert object");
    }
    write.commit().expect("commit");
}

#[tokio::test]
async fn a_database_from_before_versioning_still_serves_its_objects() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data_dir = dir.path().join("data");
    let blob = {
        let blobs = LocalBlobs::open(&data_dir).await.expect("blob store");
        let body: vnrt_core::ByteStream = Box::pin(futures_util::stream::once(async {
            Ok(Bytes::from_static(b"stored before versioning"))
        }));
        blobs.put(body).await.expect("legacy blob")
    };
    write_unversioned_database(
        &data_dir.join(METADATA_FILE),
        "legacy",
        "old/report.txt",
        &blob,
    );

    let app = build_app(&data_dir)
        .await
        .expect("start on a legacy database");

    let (status, headers, body) =
        call_headers(&app, Method::GET, "/legacy/old/report.txt", b"").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.as_ref(), b"stored before versioning");
    assert_eq!(version_header(&headers), "null");
    let (status, _, body) = call_headers(
        &app,
        Method::GET,
        "/legacy/old/report.txt?versionId=null",
        b"",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.as_ref(), b"stored before versioning");
    let (_, body) = call(&app, Method::GET, "/legacy?list-type=2", b"").await;
    assert_eq!(
        texts(std::str::from_utf8(&body).unwrap(), "Key"),
        ["old/report.txt"]
    );

    // New writes stack on top of the adopted version, and a delete hides both.
    let (status, headers, _) =
        call_headers(&app, Method::PUT, "/legacy/old/report.txt", b"rewritten").await;
    assert_eq!(status, StatusCode::OK);
    assert_ne!(version_header(&headers), "null");
    let (status, headers, _) =
        call_headers(&app, Method::DELETE, "/legacy/old/report.txt", b"").await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(
        headers
            .get("x-amz-delete-marker")
            .map(|v| v.to_str().unwrap()),
        Some("true")
    );
    assert_eq!(
        call(&app, Method::GET, "/legacy/old/report.txt", b"")
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    drop(app);

    // The migration is durable: after a restart the adopted version still reads.
    let app = build_app(&data_dir).await.expect("restart");
    let (status, body) = call(
        &app,
        Method::GET,
        "/legacy/old/report.txt?versionId=null",
        b"",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.as_ref(), b"stored before versioning");
    assert_eq!(
        call(&app, Method::DELETE, "/legacy", b"").await.0,
        StatusCode::CONFLICT,
        "versions remain, so the bucket stays"
    );
}
