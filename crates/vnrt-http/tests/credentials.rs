//! End-to-end authentication against a credential set that reloads (ADR-0011): a
//! real listener whose verifier reads `SharedCredentials`, so a reload changes
//! which signatures are accepted without restarting anything.

use std::sync::Arc;
use std::time::SystemTime;

use bytes::Bytes;
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt as _, Full};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use tokio::net::TcpListener;
use vnrt_auth::{
    CredentialsFile, Entry, Header, MasterKey, RequestHead, SecretKey, SharedCredentials, Signer,
    UNSIGNED_PAYLOAD, Verifier, format_amz_date, load_credentials,
};
use vnrt_core::memory::{InMemoryBlobs, InMemoryMetadata};
use vnrt_http::{App, Authentication};

const REGION: &str = "us-east-1";

fn master() -> MasterKey {
    MasterKey::parse(&[42; 32]).expect("master key")
}

fn file(entries: &[&Entry]) -> String {
    let mut text = "version = 1\n".to_owned();
    for entry in entries {
        text.push('\n');
        text.push_str(&entry.to_toml_block());
    }
    text
}

struct Harness {
    host: String,
    client: Client<HttpConnector, Full<Bytes>>,
}

impl Harness {
    async fn start(credentials: SharedCredentials) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let host = listener.local_addr().expect("addr").to_string();
        let verifier = Verifier::new(REGION).with_credentials(credentials);
        let app = App::new(
            Arc::new(InMemoryMetadata::default()),
            Arc::new(InMemoryBlobs::default()),
        )
        .with_authentication(Authentication::sigv4(verifier));
        tokio::spawn(app.serve(listener));
        Self {
            host,
            client: Client::builder(TokioExecutor::new()).build_http(),
        }
    }

    /// `GET /` signed with `access_key`/`secret`; returns the status and body.
    async fn get(&self, access_key: &str, secret: &str) -> (StatusCode, String) {
        let timestamp = format_amz_date(SystemTime::now());
        let headers: Vec<Header<'_>> = vec![
            ("host", self.host.as_bytes()),
            ("x-amz-content-sha256", UNSIGNED_PAYLOAD.as_bytes()),
            ("x-amz-date", timestamp.as_bytes()),
        ];
        let head = RequestHead {
            method: "GET",
            path: "/",
            query: "",
            headers: &headers,
        };
        let authorization = Signer::new(access_key, SecretKey::new(secret), REGION, "s3")
            .authorization(
                &head,
                &timestamp,
                "host;x-amz-content-sha256;x-amz-date",
                UNSIGNED_PAYLOAD,
            );
        let request = Request::builder()
            .method(Method::GET)
            .uri(format!("http://{}/", self.host))
            .header("host", &self.host)
            .header("x-amz-content-sha256", UNSIGNED_PAYLOAD)
            .header("x-amz-date", &timestamp)
            .header("authorization", authorization)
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
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    async fn status(&self, access_key: &str, secret: &str) -> StatusCode {
        self.get(access_key, secret).await.0
    }
}

#[tokio::test]
async fn created_rotated_and_removed_keys_follow_the_reloaded_file() {
    let master = master();
    let created = SecretKey::new("created-secret");
    let rotated = SecretKey::new("rotated-secret");
    let other = SecretKey::new("other-secret");
    let ops = Entry::encrypt(&master, "ops", "team", &created);
    let ops_rotated = Entry::encrypt(&master, "ops", "team", &rotated);
    let second = Entry::encrypt(&master, "second", "team", &other);

    let shared = SharedCredentials::new(load_credentials(&file(&[&ops]), &master).expect("loads"));
    let harness = Harness::start(shared.clone()).await;

    // A created key authenticates; nothing else does.
    assert_eq!(
        harness.status("ops", "created-secret").await,
        StatusCode::OK
    );
    let (status, body) = harness.get("second", "other-secret").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(body.contains("<Code>InvalidAccessKeyId</Code>"), "{body}");

    // A rotated key authenticates with both secrets during the overlap.
    shared
        .reload(&file(&[&ops, &ops_rotated, &second]), &master)
        .expect("reload");
    assert_eq!(
        harness.status("ops", "created-secret").await,
        StatusCode::OK
    );
    assert_eq!(
        harness.status("ops", "rotated-secret").await,
        StatusCode::OK
    );
    assert_eq!(
        harness.status("second", "other-secret").await,
        StatusCode::OK
    );

    // A bad file and a wrong master key keep the previous set.
    let wrong = MasterKey::parse(&[1; 32]).expect("master key");
    assert!(shared.reload("version = 1\n[[key]\n", &master).is_err());
    assert!(shared.reload(&file(&[&ops_rotated]), &wrong).is_err());
    assert_eq!(
        harness.status("ops", "created-secret").await,
        StatusCode::OK
    );
    assert_eq!(
        harness.status("second", "other-secret").await,
        StatusCode::OK
    );

    // Removing the old entry ends the overlap; removing a key ends that key.
    shared
        .reload(&file(&[&ops_rotated]), &master)
        .expect("reload");
    let (status, body) = harness.get("ops", "created-secret").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(
        body.contains("<Code>SignatureDoesNotMatch</Code>"),
        "{body}"
    );
    assert_eq!(
        harness.status("ops", "rotated-secret").await,
        StatusCode::OK
    );
    let (status, body) = harness.get("second", "other-secret").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(body.contains("<Code>InvalidAccessKeyId</Code>"), "{body}");
}

#[tokio::test]
async fn a_wrong_master_key_never_yields_a_set_to_serve() {
    let master = master();
    let entry = Entry::encrypt(&master, "ops", "team", &SecretKey::new("s"));
    let text = file(&[&entry]);
    assert!(CredentialsFile::parse(&text).is_ok());
    let wrong = MasterKey::parse(&[7; 32]).expect("master key");
    // Fail closed: there is no partial set to start a server with.
    let error = load_credentials(&text, &wrong).expect_err("wrong master key");
    assert_eq!(
        error.to_string(),
        "key entry 1 (access key ops) does not decrypt with this master key"
    );

    // A server whose handle never loaded anything refuses every request.
    let harness = Harness::start(SharedCredentials::default()).await;
    assert_eq!(harness.status("ops", "s").await, StatusCode::FORBIDDEN);
}
