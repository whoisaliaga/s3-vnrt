//! SigV4 authentication: header-signed requests and presigned URLs.
//!
//! This crate is its own adapter (ADR-0001): it depends on crypto crates only and
//! knows nothing about HTTP, storage, or S3 protocol types. The HTTP layer hands it
//! a [`RequestHead`] (method, raw path, raw query, headers) and maps the
//! [`AuthError`] it gets back to an S3 error.
//!
//! - [`Verifier`] checks a request at a given time: it parses the credential, the
//!   scope and the timestamp, looks the access key up, then recomputes the
//!   signature and compares it in constant time. It never sees the body: a signed
//!   payload hash comes back as [`Payload::Sha256`] for the caller to compare
//!   once the body has streamed through.
//! - [`Signer`] produces signatures, for tests and tools.
//! - The primitives ([`canonical_request`], [`string_to_sign`], [`signing_key`],
//!   [`signature`]) are public so the published AWS examples can pin them.
//!
//! - [`credentials`] reads the credentials file of ADR-0011: secrets encrypted
//!   under a [`MasterKey`], decrypted once at load into a [`CredentialSet`], and
//!   swapped atomically through [`SharedCredentials`] on reload. A [`Verifier`]
//!   built [`with_credentials`](Verifier::with_credentials) sees every reload.
//!
//! A valid signature proves who signed a request, never what they may do;
//! authorization arrives in phase 3. Signed streaming bodies (`aws-chunked`) are
//! not implemented yet and are refused.

mod canonical;
pub mod credentials;
mod crypto;
mod sign;
mod time;
mod verify;

pub use canonical::{
    ALGORITHM, Header, RequestHead, SIGNATURE_PARAM, TERMINATOR, canonical_request, canonical_uri,
    percent_decode, string_to_sign, uri_encode,
};
pub use credentials::{
    CredentialError, CredentialSet, CredentialsFile, Entry, MasterKey, SharedCredentials,
    load_credentials,
};
pub use crypto::{constant_time_eq, hmac_sha256, sha256_hex, signature, signing_key};
pub use sign::Signer;
pub use time::{format_amz_date, parse_amz_date};
pub use verify::{
    AMZ_DATE, AuthError, CONTENT_SHA256, MAX_CLOCK_SKEW, MAX_PRESIGNED_EXPIRES, Payload, SERVICE,
    SecretKey, UNSIGNED_PAYLOAD, Verified, Verifier,
};

#[cfg(test)]
mod credentials_tests;
#[cfg(test)]
mod tests;
