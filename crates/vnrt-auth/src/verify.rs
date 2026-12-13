//! Verification of header-signed and presigned requests.

use std::fmt;
use std::time::{Duration, SystemTime};

use crate::canonical::{ALGORITHM, RequestHead, TERMINATOR, canonical_request, string_to_sign};
use crate::credentials::{CredentialSet, SharedCredentials};
use crate::crypto::{constant_time_eq, signature, signing_key};
use crate::time::parse_amz_date;

/// The only service this verifier accepts in a credential scope.
pub const SERVICE: &str = "s3";

/// Largest clock difference tolerated between client and server.
pub const MAX_CLOCK_SKEW: Duration = Duration::from_secs(15 * 60);

/// Longest validity of a presigned URL: seven days, as in S3.
pub const MAX_PRESIGNED_EXPIRES: u64 = 604_800;

/// The payload-hash value meaning "the body is not covered by the signature".
pub const UNSIGNED_PAYLOAD: &str = "UNSIGNED-PAYLOAD";

/// Header carrying the hashed payload.
pub const CONTENT_SHA256: &str = "x-amz-content-sha256";

/// Header carrying the request timestamp.
pub const AMZ_DATE: &str = "x-amz-date";

/// A secret access key. Its `Debug` output never shows the secret.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretKey(String);

impl SecretKey {
    /// Wraps a secret.
    pub fn new(secret: impl Into<String>) -> Self {
        Self(secret.into())
    }

    /// The secret itself. Only the signer needs it.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretKey(<redacted>)")
    }
}

impl std::str::FromStr for SecretKey {
    type Err = std::convert::Infallible;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Ok(Self::new(text))
    }
}

/// What the signature says about the body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Payload {
    /// The body is not covered: `UNSIGNED-PAYLOAD`, or a missing hash when that
    /// is explicitly allowed.
    Unsigned,
    /// The body must hash to this lowercase hexadecimal SHA-256. The caller checks
    /// it once the body has streamed through.
    Sha256(String),
}

/// A request whose signature checked out.
///
/// It proves who signed the request, never what they may do (phase 3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verified {
    /// The access key that signed the request.
    pub access_key: String,
    /// The promise the signature makes about the body.
    pub payload: Payload,
}

/// Why a request was not authenticated.
///
/// Every variant names one S3 error; the HTTP layer maps it to the status and
/// code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthError {
    /// No `Authorization` header and no presigned query parameters.
    Missing,
    /// Both an `Authorization` header and presigned query parameters.
    Ambiguous,
    /// The `Authorization` header does not parse (`AuthorizationHeaderMalformed`).
    HeaderMalformed(String),
    /// The presigned query parameters do not parse
    /// (`AuthorizationQueryParametersError`).
    QueryMalformed(String),
    /// A malformed or wrong-scope credential, a missing date, or an expired or
    /// not-yet-valid presigned URL (`AccessDenied`).
    AccessDenied(String),
    /// The access key is not configured (`InvalidAccessKeyId`).
    UnknownAccessKey,
    /// The signature does not match (`SignatureDoesNotMatch`).
    SignatureMismatch,
    /// The request time is more than [`MAX_CLOCK_SKEW`] away from the server's
    /// (`RequestTimeTooSkewed`).
    TimeTooSkewed,
    /// No `x-amz-content-sha256` and unsigned payloads are not allowed
    /// (`InvalidRequest`).
    MissingPayloadHash,
    /// `x-amz-content-sha256` is neither a SHA-256 nor a known keyword
    /// (`InvalidArgument`).
    InvalidPayloadHash,
    /// A signed streaming body (`STREAMING-*`), which is not implemented yet
    /// (`NotImplemented`).
    StreamingUnsupported,
}

impl fmt::Display for AuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => f.write_str("Access Denied."),
            Self::Ambiguous => f.write_str(
                "Only one auth mechanism allowed; only the X-Amz-Algorithm query \
                 parameter or the Authorization header should be specified.",
            ),
            Self::HeaderMalformed(reason) => {
                write!(f, "The authorization header is malformed; {reason}")
            }
            Self::QueryMalformed(reason) => {
                write!(f, "Query-string authentication is malformed; {reason}")
            }
            Self::AccessDenied(reason) => f.write_str(reason),
            Self::UnknownAccessKey => {
                f.write_str("The AWS Access Key Id you provided does not exist in our records.")
            }
            Self::SignatureMismatch => f.write_str(
                "The request signature we calculated does not match the signature you \
                 provided. Check your key and signing method.",
            ),
            Self::TimeTooSkewed => f.write_str(
                "The difference between the request time and the current time is too large.",
            ),
            Self::MissingPayloadHash => {
                f.write_str("Missing required header for this request: x-amz-content-sha256.")
            }
            Self::InvalidPayloadHash => f.write_str(
                "x-amz-content-sha256 must be UNSIGNED-PAYLOAD or a valid SHA-256 value.",
            ),
            Self::StreamingUnsupported => {
                f.write_str("Signed streaming uploads (aws-chunked) are not implemented yet.")
            }
        }
    }
}

impl std::error::Error for AuthError {}

/// The fields every SigV4 form carries, whichever way they arrived.
struct Signed<'a> {
    access_key: &'a str,
    scope_date: &'a str,
    region: &'a str,
    service: &'a str,
    terminator: &'a str,
    signed_headers: String,
    signature: String,
}

/// Verifies SigV4 signatures against a set of configured keys.
///
/// The keys live in a [`SharedCredentials`] handle: a reload through any clone of
/// that handle takes effect for every request that starts afterwards, while a
/// request in flight keeps the snapshot it started with.
#[derive(Debug, Clone)]
pub struct Verifier {
    region: String,
    credentials: SharedCredentials,
    allow_unsigned_payload: bool,
}

impl Verifier {
    /// A verifier for `region` with no keys yet; it rejects every request.
    pub fn new(region: impl Into<String>) -> Self {
        Self {
            region: region.into(),
            credentials: SharedCredentials::default(),
            allow_unsigned_payload: false,
        }
    }

    /// Adds or replaces one access key.
    ///
    /// The verifier gets its own copy of the keys, so a [`SharedCredentials`]
    /// handle passed to [`Verifier::with_credentials`] earlier no longer
    /// reaches it.
    pub fn with_key(mut self, access_key: impl Into<String>, secret: SecretKey) -> Self {
        let mut set: CredentialSet = (*self.credentials.current()).clone();
        set.replace(access_key, secret);
        self.credentials = SharedCredentials::new(set);
        self
    }

    /// Verifies against `credentials`, whose reloads take effect here.
    pub fn with_credentials(mut self, credentials: SharedCredentials) -> Self {
        self.credentials = credentials;
        self
    }

    /// The credential handle this verifier reads.
    pub fn credentials(&self) -> &SharedCredentials {
        &self.credentials
    }

    /// Accepts a header-signed request without `x-amz-content-sha256`, treating
    /// its body as unsigned. Off by default: an unsigned body can be rewritten by
    /// anyone on the network path.
    pub fn allow_unsigned_payload(mut self, allow: bool) -> Self {
        self.allow_unsigned_payload = allow;
        self
    }

    /// The region credentials must be scoped to.
    pub fn region(&self) -> &str {
        &self.region
    }

    /// Number of configured access keys.
    pub fn key_count(&self) -> usize {
        self.credentials.current().len()
    }

    /// Whether a missing `x-amz-content-sha256` is accepted.
    pub fn allows_unsigned_payload(&self) -> bool {
        self.allow_unsigned_payload
    }

    /// Verifies the request head at time `now`. The body is never needed: when
    /// the result is [`Payload::Sha256`], the caller compares the hash after
    /// streaming the body.
    pub fn verify(&self, head: &RequestHead<'_>, now: SystemTime) -> Result<Verified, AuthError> {
        let header = head.header_values("authorization").next();
        let presigned = head.query_pairs().iter().any(|(name, _)| {
            name.eq_ignore_ascii_case(b"X-Amz-Algorithm")
                || name.eq_ignore_ascii_case(b"X-Amz-Signature")
                || name.eq_ignore_ascii_case(b"X-Amz-Credential")
        });
        match (header, presigned) {
            (Some(_), true) => Err(AuthError::Ambiguous),
            (Some(value), false) => self.verify_header(head, value, now),
            (None, true) => self.verify_presigned(head, now),
            (None, false) => Err(AuthError::Missing),
        }
    }

    fn verify_header(
        &self,
        head: &RequestHead<'_>,
        authorization: &[u8],
        now: SystemTime,
    ) -> Result<Verified, AuthError> {
        let malformed = |reason: &str| AuthError::HeaderMalformed(reason.to_owned());
        let authorization =
            std::str::from_utf8(authorization).map_err(|_| malformed("it is not valid text."))?;
        let signed = parse_authorization(authorization)?;

        let timestamp = head.header(AMZ_DATE).ok_or_else(|| {
            AuthError::AccessDenied(
                "AWS authentication requires a valid x-amz-date header.".to_owned(),
            )
        })?;
        let date = parse_amz_date(timestamp).ok_or_else(|| {
            AuthError::AccessDenied(
                "AWS authentication requires a valid x-amz-date header.".to_owned(),
            )
        })?;
        self.check_scope(&signed, timestamp)?;
        let skew = now
            .duration_since(date)
            .unwrap_or_else(|early| early.duration());
        if skew > MAX_CLOCK_SKEW {
            return Err(AuthError::TimeTooSkewed);
        }

        let (payload, payload_line) = match head.header(CONTENT_SHA256) {
            Some(value) => parse_payload_hash(value)?,
            None if head.header_values(CONTENT_SHA256).next().is_some() => {
                return Err(AuthError::InvalidPayloadHash);
            }
            None if self.allow_unsigned_payload => (Payload::Unsigned, UNSIGNED_PAYLOAD),
            None => return Err(AuthError::MissingPayloadHash),
        };

        self.check_signature(head, &signed, timestamp, payload_line, false)?;
        Ok(Verified {
            access_key: signed.access_key.to_owned(),
            payload,
        })
    }

    fn verify_presigned(
        &self,
        head: &RequestHead<'_>,
        now: SystemTime,
    ) -> Result<Verified, AuthError> {
        let malformed = |reason: String| AuthError::QueryMalformed(reason);
        let pairs = head.query_pairs();
        let param = |name: &str| -> Result<String, AuthError> {
            let mut values = pairs
                .iter()
                .filter(|(key, _)| key.as_slice() == name.as_bytes());
            let value = values
                .next()
                .ok_or_else(|| malformed(format!("{name} is required.")))?;
            if values.next().is_some() {
                return Err(malformed(format!("{name} is repeated.")));
            }
            String::from_utf8(value.1.clone())
                .map_err(|_| malformed(format!("{name} is not valid text.")))
        };

        if param("X-Amz-Algorithm")? != ALGORITHM {
            return Err(malformed(format!("X-Amz-Algorithm must be {ALGORITHM}.")));
        }
        let credential = param("X-Amz-Credential")?;
        let timestamp = param("X-Amz-Date")?;
        let expires = param("X-Amz-Expires")?;
        let signed_headers = param("X-Amz-SignedHeaders")?;
        let signature = param("X-Amz-Signature")?;

        let date = parse_amz_date(&timestamp)
            .ok_or_else(|| malformed("X-Amz-Date must be in the ISO8601 basic format.".into()))?;
        let expires: u64 = expires
            .parse()
            .ok()
            .filter(|seconds| (1..=MAX_PRESIGNED_EXPIRES).contains(seconds))
            .ok_or_else(|| {
                malformed(format!(
                    "X-Amz-Expires must be between 1 and {MAX_PRESIGNED_EXPIRES} seconds."
                ))
            })?;
        check_signed_headers(&signed_headers).map_err(malformed)?;
        if !is_signature(&signature) {
            return Err(malformed(
                "X-Amz-Signature must be 64 hexadecimal digits.".into(),
            ));
        }

        let signed = Signed {
            signed_headers,
            signature,
            ..parse_credential(&credential)?
        };
        self.check_scope(&signed, &timestamp)?;
        if date > now + MAX_CLOCK_SKEW {
            return Err(AuthError::AccessDenied(
                "Request is not valid yet.".to_owned(),
            ));
        }
        if now > date + Duration::from_secs(expires) {
            return Err(AuthError::AccessDenied("Request has expired.".to_owned()));
        }

        let (payload, payload_line) = match head.header(CONTENT_SHA256) {
            Some(value) => parse_payload_hash(value)?,
            None => (Payload::Unsigned, UNSIGNED_PAYLOAD),
        };

        self.check_signature(head, &signed, &timestamp, payload_line, true)?;
        Ok(Verified {
            access_key: signed.access_key.to_owned(),
            payload,
        })
    }

    /// The credential scope must name this service, this region, the
    /// terminator, and the same day as the request timestamp.
    fn check_scope(&self, signed: &Signed<'_>, timestamp: &str) -> Result<(), AuthError> {
        let denied = |reason: String| Err(AuthError::AccessDenied(reason));
        if signed.terminator != TERMINATOR {
            return denied(format!("Credential scope must end with {TERMINATOR}."));
        }
        if signed.service != SERVICE {
            return denied(format!(
                "Credential should be scoped to the correct service: '{SERVICE}'."
            ));
        }
        if signed.region != self.region {
            return denied(format!(
                "Credential should be scoped to a valid region, not '{}'; expecting '{}'.",
                signed.region, self.region
            ));
        }
        if !timestamp.starts_with(signed.scope_date) {
            return denied(format!(
                "Credential date '{}' does not match the request date.",
                signed.scope_date
            ));
        }
        Ok(())
    }

    /// Looks the key up first, then computes and compares the signature in
    /// constant time. During a rotation an access key has several secrets; the
    /// request is accepted when any of them produces the signature.
    fn check_signature(
        &self,
        head: &RequestHead<'_>,
        signed: &Signed<'_>,
        timestamp: &str,
        payload_line: &str,
        presigned: bool,
    ) -> Result<(), AuthError> {
        let credentials = self.credentials.current();
        let secrets = credentials
            .secrets(signed.access_key)
            .ok_or(AuthError::UnknownAccessKey)?;

        let canonical = canonical_request(head, &signed.signed_headers, payload_line, presigned);
        let scope = format!(
            "{}/{}/{}/{}",
            signed.scope_date, signed.region, signed.service, signed.terminator
        );
        let to_sign = string_to_sign(timestamp, &scope, &canonical);
        let provided = signed.signature.to_ascii_lowercase();

        // Every secret is tried, without stopping at the first match.
        let matched = secrets.iter().fold(false, |matched, secret| {
            let key = signing_key(
                secret.expose(),
                signed.scope_date,
                signed.region,
                signed.service,
            );
            let expected = signature(&key, &to_sign);
            matched | constant_time_eq(expected.as_bytes(), provided.as_bytes())
        });
        if matched {
            Ok(())
        } else {
            Err(AuthError::SignatureMismatch)
        }
    }
}

/// Parses `AWS4-HMAC-SHA256 Credential=..., SignedHeaders=..., Signature=...`.
fn parse_authorization(value: &str) -> Result<Signed<'_>, AuthError> {
    let malformed = |reason: String| AuthError::HeaderMalformed(reason);
    let rest = value
        .strip_prefix(ALGORITHM)
        .filter(|rest| rest.starts_with(' '))
        .ok_or_else(|| malformed(format!("the algorithm must be {ALGORITHM}.")))?;

    let (mut credential, mut signed_headers, mut signature) = (None, None, None);
    for component in rest.split(',') {
        let (name, value) = component
            .trim()
            .split_once('=')
            .ok_or_else(|| malformed(format!("'{}' is not name=value.", component.trim())))?;
        let slot = match name {
            "Credential" => &mut credential,
            "SignedHeaders" => &mut signed_headers,
            "Signature" => &mut signature,
            other => return Err(malformed(format!("unknown component '{other}'."))),
        };
        if slot.replace(value).is_some() {
            return Err(malformed(format!("{name} is repeated.")));
        }
    }

    let credential = credential.ok_or_else(|| malformed("Credential is missing.".into()))?;
    let signed_headers =
        signed_headers.ok_or_else(|| malformed("SignedHeaders is missing.".into()))?;
    let signature = signature.ok_or_else(|| malformed("Signature is missing.".into()))?;
    check_signed_headers(signed_headers).map_err(malformed)?;
    if !is_signature(signature) {
        return Err(malformed("Signature must be 64 hexadecimal digits.".into()));
    }

    Ok(Signed {
        signed_headers: signed_headers.to_owned(),
        signature: signature.to_owned(),
        ..parse_credential(credential)?
    })
}

/// Splits `AKID/YYYYMMDD/region/service/aws4_request`. A malformed credential is
/// `AccessDenied`, like a wrong scope.
fn parse_credential(credential: &str) -> Result<Signed<'_>, AuthError> {
    let parts: Vec<&str> = credential.split('/').collect();
    let [access_key, scope_date, region, service, terminator] = parts[..] else {
        return Err(AuthError::AccessDenied(
            "The credential is malformed; expecting \
             '<AccessKeyId>/<YYYYMMDD>/<region>/<service>/aws4_request'."
                .to_owned(),
        ));
    };
    if access_key.is_empty()
        || scope_date.len() != 8
        || !scope_date.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(AuthError::AccessDenied(
            "The credential is malformed.".to_owned(),
        ));
    }
    Ok(Signed {
        access_key,
        scope_date,
        region,
        service,
        terminator,
        signed_headers: String::new(),
        signature: String::new(),
    })
}

/// `SignedHeaders` must be non-empty, lowercase, and include `host`.
fn check_signed_headers(signed_headers: &str) -> Result<(), String> {
    let names: Vec<&str> = signed_headers.split(';').collect();
    if names.iter().any(|name| {
        name.is_empty()
            || name
                .bytes()
                .any(|byte| byte.is_ascii_uppercase() || byte == b' ')
    }) {
        return Err("SignedHeaders must be lowercase names separated by ';'.".to_owned());
    }
    if !names.contains(&"host") {
        return Err("SignedHeaders must include host.".to_owned());
    }
    Ok(())
}

fn is_signature(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Reads `x-amz-content-sha256`: the payload promise and the line to sign.
fn parse_payload_hash(value: &str) -> Result<(Payload, &str), AuthError> {
    if value == UNSIGNED_PAYLOAD {
        Ok((Payload::Unsigned, value))
    } else if value.starts_with("STREAMING-") {
        Err(AuthError::StreamingUnsupported)
    } else if value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Ok((Payload::Sha256(value.to_ascii_lowercase()), value))
    } else {
        Err(AuthError::InvalidPayloadHash)
    }
}
