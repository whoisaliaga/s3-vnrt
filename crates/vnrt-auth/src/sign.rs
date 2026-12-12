//! The client side of SigV4: producing signatures.
//!
//! The service only verifies, but tests and tools need to sign, and signing with
//! the very functions the verifier uses keeps both sides on one definition. The
//! published AWS examples pin that definition from the outside.

use std::time::SystemTime;

use crate::canonical::{ALGORITHM, RequestHead, TERMINATOR, canonical_request, string_to_sign};
use crate::crypto::{signature, signing_key};
use crate::time::format_amz_date;
use crate::verify::SecretKey;

/// Signs requests with one access key, for one region and service.
#[derive(Debug, Clone)]
pub struct Signer {
    access_key: String,
    secret: SecretKey,
    region: String,
    service: String,
}

impl Signer {
    /// A signer for `service` in `region`.
    pub fn new(
        access_key: impl Into<String>,
        secret: SecretKey,
        region: impl Into<String>,
        service: impl Into<String>,
    ) -> Self {
        Self {
            access_key: access_key.into(),
            secret,
            region: region.into(),
            service: service.into(),
        }
    }

    /// The credential scope `YYYYMMDD/region/service/aws4_request` for a
    /// timestamp.
    pub fn scope(&self, timestamp: &str) -> String {
        format!(
            "{}/{}/{}/{TERMINATOR}",
            &timestamp[..8.min(timestamp.len())],
            self.region,
            self.service
        )
    }

    /// The hex signature of `head`.
    ///
    /// `timestamp` is the `x-amz-date` value, `signed_headers` the
    /// `;`-separated lowercase names, `payload_hash` the hashed-payload line.
    pub fn signature(
        &self,
        head: &RequestHead<'_>,
        timestamp: &str,
        signed_headers: &str,
        payload_hash: &str,
        presigned: bool,
    ) -> String {
        let canonical = canonical_request(head, signed_headers, payload_hash, presigned);
        let to_sign = string_to_sign(timestamp, &self.scope(timestamp), &canonical);
        let key = signing_key(
            self.secret.expose(),
            &timestamp[..8.min(timestamp.len())],
            &self.region,
            &self.service,
        );
        signature(&key, &to_sign)
    }

    /// The `Authorization` header value for `head`, whose headers must already
    /// include every name in `signed_headers` (normally `host`, `x-amz-date` and
    /// `x-amz-content-sha256`).
    pub fn authorization(
        &self,
        head: &RequestHead<'_>,
        timestamp: &str,
        signed_headers: &str,
        payload_hash: &str,
    ) -> String {
        format!(
            "{ALGORITHM} Credential={}/{}, SignedHeaders={signed_headers}, Signature={}",
            self.access_key,
            self.scope(timestamp),
            self.signature(head, timestamp, signed_headers, payload_hash, false)
        )
    }

    /// The query string of a presigned URL for `method path?query`, valid for
    /// `expires` seconds from `time`, signing only the `host` header.
    ///
    /// The result already carries `X-Amz-Signature`; `query` is the request's
    /// own raw query, or empty.
    pub fn presign_query(
        &self,
        method: &str,
        path: &str,
        query: &str,
        host: &str,
        time: SystemTime,
        expires: u64,
    ) -> String {
        let timestamp = format_amz_date(time);
        let credential = crate::canonical::uri_encode(
            format!("{}/{}", self.access_key, self.scope(&timestamp)).as_bytes(),
            true,
        );
        let mut signed_query = format!(
            "X-Amz-Algorithm={ALGORITHM}&X-Amz-Credential={credential}\
             &X-Amz-Date={timestamp}&X-Amz-Expires={expires}&X-Amz-SignedHeaders=host"
        );
        if !query.is_empty() {
            signed_query = format!("{query}&{signed_query}");
        }
        let headers = [("host", host.as_bytes())];
        let head = RequestHead {
            method,
            path,
            query: &signed_query,
            headers: &headers,
        };
        let signature = self.signature(
            &head,
            &timestamp,
            "host",
            crate::verify::UNSIGNED_PAYLOAD,
            true,
        );
        format!("{signed_query}&X-Amz-Signature={signature}")
    }
}
