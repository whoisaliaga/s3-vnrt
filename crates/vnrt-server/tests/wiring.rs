//! The binary's wiring over the real adapters, including a restart.

use bytes::Bytes;
use clap::Parser as _;
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt as _, Full};
use vnrt_server::{Config, METADATA_FILE, build_app};

async fn call(
    app: &vnrt_http::App,
    method: Method,
    path: &str,
    body: &[u8],
) -> (StatusCode, Bytes) {
    let request = Request::builder()
        .method(method)
        .uri(path)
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
