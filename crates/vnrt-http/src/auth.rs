//! The authentication layer: runs before routing, before any handler, and before
//! a single body byte is read.
//!
//! It turns the request head into a [`vnrt_auth::RequestHead`], lets the
//! [`Verifier`] decide, and maps every refusal to the S3 error clients expect. A
//! signed body hash is handed to the handlers as a [`SignedPayload`] request
//! extension, so the `PUT` path can compare it once the body has streamed into
//! the blob store.

use std::sync::Arc;
use std::time::SystemTime;

use http::Request;
use vnrt_auth::{AuthError, Header, Payload, RequestHead, Verifier};
use vnrt_s3::S3Error;

/// Whether requests must be signed: the explicit switch in the app state.
#[derive(Debug, Clone, Default)]
pub enum Authentication {
    /// Every request is served unsigned. This is what [`crate::App::new`] starts
    /// with, so the storage paths can be tested in isolation; the server binary
    /// only allows it behind `--allow-anonymous`.
    #[default]
    Anonymous,
    /// Every request must carry a valid SigV4 signature.
    SigV4(Arc<Verifier>),
}

impl Authentication {
    /// SigV4 with `verifier`.
    pub fn sigv4(verifier: Verifier) -> Self {
        Self::SigV4(Arc::new(verifier))
    }

    /// Whether requests are served without a signature.
    pub fn is_anonymous(&self) -> bool {
        matches!(self, Self::Anonymous)
    }
}

/// The SHA-256 a request's signature promises for its body, as lowercase hex.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SignedPayload(pub(crate) String);

/// Authenticates `request` at the current time.
///
/// On success the request may carry a [`SignedPayload`] extension. On failure
/// nothing else runs: no routing, no storage call, no body read.
pub(crate) fn authenticate<B>(
    authentication: &Authentication,
    request: &mut Request<B>,
) -> Result<(), S3Error> {
    let Authentication::SigV4(verifier) = authentication else {
        return Ok(());
    };

    let headers: Vec<Header<'_>> = request
        .headers()
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_bytes()))
        .collect();
    let head = RequestHead {
        method: request.method().as_str(),
        path: request.uri().path(),
        query: request.uri().query().unwrap_or_default(),
        headers: &headers,
    };

    let verified = verifier
        .verify(&head, SystemTime::now())
        .map_err(|error| rejection(&error))?;
    tracing::trace!(access_key = %verified.access_key, "authenticated");

    if let Payload::Sha256(hash) = verified.payload {
        request.extensions_mut().insert(SignedPayload(hash));
    }
    Ok(())
}

/// The S3 error for an authentication failure.
fn rejection(error: &AuthError) -> S3Error {
    let message = error.to_string();
    match error {
        AuthError::Missing
        | AuthError::AccessDenied(_)
        | AuthError::UnknownAccessKey
        | AuthError::SignatureMismatch => {
            let code = match error {
                AuthError::UnknownAccessKey => "InvalidAccessKeyId",
                AuthError::SignatureMismatch => "SignatureDoesNotMatch",
                _ => "AccessDenied",
            };
            S3Error::new(403, code, message)
        }
        AuthError::HeaderMalformed(_) => S3Error::new(400, "AuthorizationHeaderMalformed", message),
        AuthError::QueryMalformed(_) => {
            S3Error::new(400, "AuthorizationQueryParametersError", message)
        }
        AuthError::TimeTooSkewed => S3Error::new(400, "RequestTimeTooSkewed", message),
        AuthError::MissingPayloadHash => S3Error::new(400, "InvalidRequest", message),
        AuthError::Ambiguous | AuthError::InvalidPayloadHash => S3Error::invalid_argument(message),
        AuthError::StreamingUnsupported => S3Error::new(501, "NotImplemented", message),
    }
}

/// The body did not hash to what the signature promised.
pub(crate) fn payload_mismatch(expected: &str, computed: &str) -> S3Error {
    S3Error::new(
        400,
        "XAmzContentSHA256Mismatch",
        format!(
            "The provided 'x-amz-content-sha256' header does not match what was computed: \
             expected {expected}, computed {computed}."
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_refusal_maps_to_its_s3_code() {
        for (error, status, code) in [
            (AuthError::Missing, 403, "AccessDenied"),
            (AuthError::AccessDenied("x".into()), 403, "AccessDenied"),
            (AuthError::UnknownAccessKey, 403, "InvalidAccessKeyId"),
            (AuthError::SignatureMismatch, 403, "SignatureDoesNotMatch"),
            (
                AuthError::HeaderMalformed("x".into()),
                400,
                "AuthorizationHeaderMalformed",
            ),
            (
                AuthError::QueryMalformed("x".into()),
                400,
                "AuthorizationQueryParametersError",
            ),
            (AuthError::TimeTooSkewed, 400, "RequestTimeTooSkewed"),
            (AuthError::MissingPayloadHash, 400, "InvalidRequest"),
            (AuthError::InvalidPayloadHash, 400, "InvalidArgument"),
            (AuthError::Ambiguous, 400, "InvalidArgument"),
            (AuthError::StreamingUnsupported, 501, "NotImplemented"),
        ] {
            let mapped = rejection(&error);
            assert_eq!(
                (mapped.status(), mapped.code()),
                (status, code),
                "{error:?}"
            );
        }
    }
}
