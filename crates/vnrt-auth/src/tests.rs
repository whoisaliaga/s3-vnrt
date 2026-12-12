//! The published AWS examples, and the verifier's rules.
//!
//! Vector sources (values transcribed from the AWS documentation, not generated
//! by this crate):
//!
//! - AWS Signature Version 4 test suite (`aws-sig-v4-test-suite`, cases
//!   `get-vanilla` and `get-vanilla-query-order-key-case`): key `AKIDEXAMPLE`,
//!   secret `wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY`, region `us-east-1`,
//!   service `service`, time `20150830T123600Z`.
//! - AWS General Reference, "Examples of how to derive a signing key for
//!   Signature Version 4" (`iam`, `20150830`).
//! - Amazon S3 API Reference, "Examples: Signature Calculations in AWS Signature
//!   Version 4 (Authorization header)": GET Object, PUT Object, GET Bucket
//!   Lifecycle, and GET Bucket (List Objects); and "Authenticating Requests: Using
//!   Query Parameters" (presigned GET). Key `AKIAIOSFODNN7EXAMPLE`, secret
//!   `wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY`, region `us-east-1`, service `s3`,
//!   time `20130524T000000Z`.

use std::time::{Duration, SystemTime};

use super::*;

const SUITE_SECRET: &str = "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY";
const S3_KEY: &str = "AKIAIOSFODNN7EXAMPLE";
const S3_SECRET: &str = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
const S3_TIME: &str = "20130524T000000Z";
const S3_HOST: &str = "examplebucket.s3.amazonaws.com";
const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

fn at(timestamp: &str) -> SystemTime {
    parse_amz_date(timestamp).expect("valid timestamp")
}

fn s3_verifier() -> Verifier {
    Verifier::new("us-east-1").with_key(S3_KEY, SecretKey::new(S3_SECRET))
}

fn suite_signature(method: &str, path: &str, query: &str) -> String {
    let headers: [Header<'_>; 2] = [
        ("Host", b"example.amazonaws.com"),
        ("X-Amz-Date", b"20150830T123600Z"),
    ];
    let head = RequestHead {
        method,
        path,
        query,
        headers: &headers,
    };
    Signer::new(
        "AKIDEXAMPLE",
        SecretKey::new(SUITE_SECRET),
        "us-east-1",
        "service",
    )
    .signature(
        &head,
        "20150830T123600Z",
        "host;x-amz-date",
        EMPTY_SHA256,
        false,
    )
}

#[test]
fn sig_v4_test_suite_get_vanilla() {
    let headers: [Header<'_>; 2] = [
        ("Host", b"example.amazonaws.com"),
        ("X-Amz-Date", b"20150830T123600Z"),
    ];
    let head = RequestHead {
        method: "GET",
        path: "/",
        query: "",
        headers: &headers,
    };
    let canonical = canonical_request(&head, "host;x-amz-date", EMPTY_SHA256, false);
    assert_eq!(
        String::from_utf8(canonical.clone()).unwrap(),
        "GET\n/\n\nhost:example.amazonaws.com\nx-amz-date:20150830T123600Z\n\n\
         host;x-amz-date\n\
         e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        string_to_sign(
            "20150830T123600Z",
            "20150830/us-east-1/service/aws4_request",
            &canonical
        ),
        "AWS4-HMAC-SHA256\n20150830T123600Z\n20150830/us-east-1/service/aws4_request\n\
         bb579772317eb040ac9ed261061d46c1f17a8133879d6129b6e1c25292927e63"
    );
    assert_eq!(
        suite_signature("GET", "/", ""),
        "5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31"
    );
}

#[test]
fn sig_v4_test_suite_get_vanilla_query_order_key_case() {
    assert_eq!(
        suite_signature("GET", "/", "Param2=value2&Param1=value1"),
        "b97d918cfa904a5beff61c982a1b6f458b799221646efd99d3219ec94cdf2500"
    );
}

#[test]
fn derives_the_documented_signing_key() {
    assert_eq!(
        crypto::hex(&signing_key(SUITE_SECRET, "20150830", "us-east-1", "iam")),
        "c4afb1cc5771d871763a393e44b703571b55cc28424d1a5e86da6ed3c154a4b9"
    );
}

/// GET Object with a `Range` header: canonical request, string to sign, and
/// signature as published, then the whole request through the verifier.
#[test]
fn s3_example_get_object() {
    let headers: [Header<'_>; 4] = [
        ("Host", S3_HOST.as_bytes()),
        ("Range", b"bytes=0-9"),
        ("x-amz-content-sha256", EMPTY_SHA256.as_bytes()),
        ("x-amz-date", S3_TIME.as_bytes()),
    ];
    let head = RequestHead {
        method: "GET",
        path: "/test.txt",
        query: "",
        headers: &headers,
    };
    let signed_headers = "host;range;x-amz-content-sha256;x-amz-date";
    let canonical = canonical_request(&head, signed_headers, EMPTY_SHA256, false);
    assert_eq!(
        sha256_hex(&canonical),
        "7344ae5b7ee6c3e7e6b0fe0640412a37625d1fbfff95c48bbb2dc43964946972"
    );
    let expected = "f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41";
    let signer = Signer::new(S3_KEY, SecretKey::new(S3_SECRET), "us-east-1", "s3");
    assert_eq!(
        signer.signature(&head, S3_TIME, signed_headers, EMPTY_SHA256, false),
        expected
    );

    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={S3_KEY}/20130524/us-east-1/s3/aws4_request,\
         SignedHeaders={signed_headers},Signature={expected}"
    );
    let mut with_auth = headers.to_vec();
    with_auth.push(("Authorization", authorization.as_bytes()));
    let head = RequestHead {
        headers: &with_auth,
        ..head
    };
    assert_eq!(
        s3_verifier().verify(&head, at(S3_TIME)),
        Ok(Verified {
            access_key: S3_KEY.to_owned(),
            payload: Payload::Sha256(EMPTY_SHA256.to_owned()),
        })
    );
}

#[test]
fn s3_example_put_object() {
    let body_hash = "44ce7dd67c959e0d3524ffac1771dfbba87d2b6b4b4e99e42034a8b803f8b072";
    assert_eq!(sha256_hex(b"Welcome to Amazon S3."), body_hash);
    let signature = "98ad721746da40c64f1a55b78f14c238d841ea1380cd77a1b5971af0ece108bd";
    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={S3_KEY}/20130524/us-east-1/s3/aws4_request,\
         SignedHeaders=date;host;x-amz-content-sha256;x-amz-date;x-amz-storage-class,\
         Signature={signature}"
    );
    let headers: [Header<'_>; 6] = [
        ("Host", S3_HOST.as_bytes()),
        ("Date", b"Fri, 24 May 2013 00:00:00 GMT"),
        ("Authorization", authorization.as_bytes()),
        ("x-amz-date", S3_TIME.as_bytes()),
        ("x-amz-storage-class", b"REDUCED_REDUNDANCY"),
        ("x-amz-content-sha256", body_hash.as_bytes()),
    ];
    let head = RequestHead {
        method: "PUT",
        path: "/test$file.text",
        query: "",
        headers: &headers,
    };
    assert_eq!(
        s3_verifier().verify(&head, at(S3_TIME)).map(|v| v.payload),
        Ok(Payload::Sha256(body_hash.to_owned()))
    );
}

fn s3_get_bucket(query: &str, signature: &str) -> Result<Verified, AuthError> {
    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={S3_KEY}/20130524/us-east-1/s3/aws4_request,\
         SignedHeaders=host;x-amz-content-sha256;x-amz-date,Signature={signature}"
    );
    let headers: [Header<'_>; 4] = [
        ("Host", S3_HOST.as_bytes()),
        ("Authorization", authorization.as_bytes()),
        ("x-amz-date", S3_TIME.as_bytes()),
        ("x-amz-content-sha256", EMPTY_SHA256.as_bytes()),
    ];
    let head = RequestHead {
        method: "GET",
        path: "/",
        query,
        headers: &headers,
    };
    s3_verifier().verify(&head, at(S3_TIME))
}

#[test]
fn s3_example_get_bucket_lifecycle() {
    assert!(
        s3_get_bucket(
            "lifecycle",
            "fea454ca298b7da1c68078a5d1bdbfbbe0d65c699e0f91ac7a200a0136783543"
        )
        .is_ok()
    );
}

#[test]
fn s3_example_list_objects() {
    let signature = "34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7";
    assert!(s3_get_bucket("max-keys=2&prefix=J", signature).is_ok());
    // Parameter order on the wire does not matter.
    assert!(s3_get_bucket("prefix=J&max-keys=2", signature).is_ok());
    // A changed parameter does.
    assert_eq!(
        s3_get_bucket("max-keys=3&prefix=J", signature),
        Err(AuthError::SignatureMismatch)
    );
}

const S3_PRESIGNED_QUERY: &str = "X-Amz-Algorithm=AWS4-HMAC-SHA256\
    &X-Amz-Credential=AKIAIOSFODNN7EXAMPLE%2F20130524%2Fus-east-1%2Fs3%2Faws4_request\
    &X-Amz-Date=20130524T000000Z&X-Amz-Expires=86400&X-Amz-SignedHeaders=host\
    &X-Amz-Signature=aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404";

fn presigned(query: &str, now: SystemTime) -> Result<Verified, AuthError> {
    let headers: [Header<'_>; 1] = [("Host", S3_HOST.as_bytes())];
    let head = RequestHead {
        method: "GET",
        path: "/test.txt",
        query,
        headers: &headers,
    };
    s3_verifier().verify(&head, now)
}

#[test]
fn s3_example_presigned_get() {
    assert_eq!(
        presigned(S3_PRESIGNED_QUERY, at(S3_TIME) + Duration::from_secs(3600)),
        Ok(Verified {
            access_key: S3_KEY.to_owned(),
            payload: Payload::Unsigned,
        })
    );

    let signer = Signer::new(S3_KEY, SecretKey::new(S3_SECRET), "us-east-1", "s3");
    assert_eq!(
        signer.presign_query("GET", "/test.txt", "", S3_HOST, at(S3_TIME), 86400),
        S3_PRESIGNED_QUERY
    );
}

#[test]
fn presigned_urls_expire_and_are_not_valid_early() {
    let start = at(S3_TIME);
    assert!(presigned(S3_PRESIGNED_QUERY, start + Duration::from_secs(86400)).is_ok());
    assert_eq!(
        presigned(S3_PRESIGNED_QUERY, start + Duration::from_secs(86401)),
        Err(AuthError::AccessDenied("Request has expired.".to_owned()))
    );
    assert!(presigned(S3_PRESIGNED_QUERY, start - MAX_CLOCK_SKEW).is_ok());
    assert_eq!(
        presigned(
            S3_PRESIGNED_QUERY,
            start - MAX_CLOCK_SKEW - Duration::from_secs(1)
        ),
        Err(AuthError::AccessDenied(
            "Request is not valid yet.".to_owned()
        ))
    );
}

#[test]
fn presigned_parameters_are_validated() {
    let now = at(S3_TIME);
    let too_long = S3_PRESIGNED_QUERY.replace("X-Amz-Expires=86400", "X-Amz-Expires=604801");
    assert!(matches!(
        presigned(&too_long, now),
        Err(AuthError::QueryMalformed(_))
    ));
    let missing = S3_PRESIGNED_QUERY.replace("&X-Amz-SignedHeaders=host", "");
    assert!(matches!(
        presigned(&missing, now),
        Err(AuthError::QueryMalformed(_))
    ));
    let algorithm = S3_PRESIGNED_QUERY.replace("AWS4-HMAC-SHA256", "AWS4-HMAC-SHA512");
    assert!(matches!(
        presigned(&algorithm, now),
        Err(AuthError::QueryMalformed(_))
    ));
    let tampered = format!("{S3_PRESIGNED_QUERY}&response-content-type=text%2Fhtml");
    assert_eq!(presigned(&tampered, now), Err(AuthError::SignatureMismatch));
}

/// A header-signed request built by [`Signer`] for the verifier tests.
struct Signed {
    headers: Vec<(String, Vec<u8>)>,
}

impl Signed {
    fn new(
        access_key: &str,
        secret: &str,
        region: &str,
        timestamp: &str,
        content_sha256: Option<&str>,
    ) -> Self {
        let mut headers: Vec<(String, Vec<u8>)> = vec![
            ("host".into(), b"localhost:9000".to_vec()),
            ("x-amz-date".into(), timestamp.as_bytes().to_vec()),
        ];
        let mut signed_headers = "host;x-amz-date".to_owned();
        let payload_line = content_sha256.unwrap_or(UNSIGNED_PAYLOAD);
        if let Some(hash) = content_sha256 {
            headers.push(("x-amz-content-sha256".into(), hash.as_bytes().to_vec()));
            signed_headers = "host;x-amz-content-sha256;x-amz-date".to_owned();
        }
        let borrowed: Vec<Header<'_>> = headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_slice()))
            .collect();
        let head = RequestHead {
            method: "PUT",
            path: "/bucket/key",
            query: "",
            headers: &borrowed,
        };
        let authorization = Signer::new(access_key, SecretKey::new(secret), region, "s3")
            .authorization(&head, timestamp, &signed_headers, payload_line);
        headers.push(("authorization".into(), authorization.into_bytes()));
        Self { headers }
    }

    fn verify(&self, verifier: &Verifier, now: SystemTime) -> Result<Verified, AuthError> {
        let borrowed: Vec<Header<'_>> = self
            .headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_slice()))
            .collect();
        verifier.verify(
            &RequestHead {
                method: "PUT",
                path: "/bucket/key",
                query: "",
                headers: &borrowed,
            },
            now,
        )
    }
}

const NOW: &str = "20261212T120000Z";

fn local_verifier() -> Verifier {
    Verifier::new("us-east-1").with_key("local", SecretKey::new("local-secret"))
}

#[test]
fn accepts_a_signed_request_and_reports_the_payload_promise() {
    let hash = sha256_hex(b"body");
    let request = Signed::new("local", "local-secret", "us-east-1", NOW, Some(&hash));
    assert_eq!(
        request.verify(&local_verifier(), at(NOW)),
        Ok(Verified {
            access_key: "local".to_owned(),
            payload: Payload::Sha256(hash),
        })
    );

    let unsigned = Signed::new(
        "local",
        "local-secret",
        "us-east-1",
        NOW,
        Some(UNSIGNED_PAYLOAD),
    );
    assert_eq!(
        unsigned
            .verify(&local_verifier(), at(NOW))
            .map(|v| v.payload),
        Ok(Payload::Unsigned)
    );
}

#[test]
fn rejects_wrong_secrets_unknown_keys_and_wrong_scopes() {
    let now = at(NOW);
    let verifier = local_verifier();
    let wrong_secret = Signed::new("local", "guess", "us-east-1", NOW, Some(UNSIGNED_PAYLOAD));
    assert_eq!(
        wrong_secret.verify(&verifier, now),
        Err(AuthError::SignatureMismatch)
    );

    let unknown = Signed::new(
        "stranger",
        "local-secret",
        "us-east-1",
        NOW,
        Some(UNSIGNED_PAYLOAD),
    );
    assert_eq!(
        unknown.verify(&verifier, now),
        Err(AuthError::UnknownAccessKey)
    );

    let region = Signed::new(
        "local",
        "local-secret",
        "eu-west-1",
        NOW,
        Some(UNSIGNED_PAYLOAD),
    );
    assert!(matches!(
        region.verify(&verifier, now),
        Err(AuthError::AccessDenied(reason)) if reason.contains("eu-west-1")
    ));
}

#[test]
fn rejects_clocks_more_than_fifteen_minutes_apart() {
    let verifier = local_verifier();
    let request = Signed::new(
        "local",
        "local-secret",
        "us-east-1",
        NOW,
        Some(UNSIGNED_PAYLOAD),
    );
    let now = at(NOW);
    assert!(request.verify(&verifier, now + MAX_CLOCK_SKEW).is_ok());
    assert!(request.verify(&verifier, now - MAX_CLOCK_SKEW).is_ok());
    let beyond = MAX_CLOCK_SKEW + Duration::from_secs(1);
    assert_eq!(
        request.verify(&verifier, now + beyond),
        Err(AuthError::TimeTooSkewed)
    );
    assert_eq!(
        request.verify(&verifier, now - beyond),
        Err(AuthError::TimeTooSkewed)
    );
}

#[test]
fn payload_hash_rules() {
    let now = at(NOW);
    let missing = Signed::new("local", "local-secret", "us-east-1", NOW, None);
    assert_eq!(
        missing.verify(&local_verifier(), now),
        Err(AuthError::MissingPayloadHash)
    );
    assert_eq!(
        missing
            .verify(&local_verifier().allow_unsigned_payload(true), now)
            .map(|v| v.payload),
        Ok(Payload::Unsigned)
    );

    let streaming = Signed::new(
        "local",
        "local-secret",
        "us-east-1",
        NOW,
        Some("STREAMING-AWS4-HMAC-SHA256-PAYLOAD"),
    );
    assert_eq!(
        streaming.verify(&local_verifier(), now),
        Err(AuthError::StreamingUnsupported)
    );

    let garbage = Signed::new("local", "local-secret", "us-east-1", NOW, Some("abc"));
    assert_eq!(
        garbage.verify(&local_verifier(), now),
        Err(AuthError::InvalidPayloadHash)
    );
}

fn verify_raw(headers: &[Header<'_>], query: &str) -> Result<Verified, AuthError> {
    local_verifier().verify(
        &RequestHead {
            method: "GET",
            path: "/",
            query,
            headers,
        },
        at(NOW),
    )
}

#[test]
fn malformed_or_missing_authentication_is_rejected() {
    assert_eq!(verify_raw(&[("host", b"h")], ""), Err(AuthError::Missing));

    let date: Header<'_> = ("x-amz-date", NOW.as_bytes());
    for header in [
        "AWS AKIAIOSFODNN7EXAMPLE:frJIUN8DYpKDtOLCwo//yllqDzg=",
        "AWS4-HMAC-SHA256",
        "AWS4-HMAC-SHA256 Credential=local/20261212/us-east-1/s3/aws4_request",
        "AWS4-HMAC-SHA256 Credential=a, Credential=b, SignedHeaders=host, Signature=00",
        "AWS4-HMAC-SHA256 Credential=local/20261212/us-east-1/s3/aws4_request, \
         SignedHeaders=x-amz-date, Signature=0000000000000000000000000000000000000000000000000000000000000000",
        "AWS4-HMAC-SHA256 Credential=local/20261212/us-east-1/s3/aws4_request, \
         SignedHeaders=host, Signature=xyz",
    ] {
        assert!(
            matches!(
                verify_raw(&[("authorization", header.as_bytes()), date], ""),
                Err(AuthError::HeaderMalformed(_))
            ),
            "{header}"
        );
    }

    let signature = "0".repeat(64);
    for credential in [
        "local/20261212/us-east-1/s3",
        "local/2026121/us-east-1/s3/aws4_request",
        "local/20261212/us-east-1/ec2/aws4_request",
        "local/20261211/us-east-1/s3/aws4_request",
        "local/20261212/us-east-1/s3/aws5_request",
    ] {
        let header = format!(
            "AWS4-HMAC-SHA256 Credential={credential}, SignedHeaders=host, Signature={signature}"
        );
        assert!(
            matches!(
                verify_raw(&[("authorization", header.as_bytes()), date], ""),
                Err(AuthError::AccessDenied(_))
            ),
            "{credential}"
        );
    }

    let header = format!(
        "AWS4-HMAC-SHA256 Credential=local/20261212/us-east-1/s3/aws4_request, \
         SignedHeaders=host, Signature={signature}"
    );
    assert!(matches!(
        verify_raw(&[("authorization", header.as_bytes())], ""),
        Err(AuthError::AccessDenied(_))
    ));
    assert_eq!(
        verify_raw(
            &[("authorization", header.as_bytes()), date],
            "X-Amz-Algorithm=AWS4-HMAC-SHA256"
        ),
        Err(AuthError::Ambiguous)
    );
}

#[test]
fn equivalent_path_spellings_verify_alike() {
    let signer = Signer::new("local", SecretKey::new("local-secret"), "us-east-1", "s3");
    let sign = |path: &str| {
        let headers: [Header<'_>; 1] = [("host", b"localhost")];
        let head = RequestHead {
            method: "GET",
            path,
            query: "",
            headers: &headers,
        };
        signer.signature(&head, NOW, "host", UNSIGNED_PAYLOAD, false)
    };
    assert_eq!(sign("/b/a~b%20c"), sign("/b/a%7Eb%20c"));
    assert_ne!(sign("/b/a"), sign("/b/A"));
}

#[test]
fn secrets_never_appear_in_debug_output() {
    let verifier = local_verifier();
    let debug = format!("{verifier:?}");
    assert!(!debug.contains("local-secret"), "{debug}");
    assert!(debug.contains("<redacted>"), "{debug}");
}
