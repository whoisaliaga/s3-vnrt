//! Error type shared by the domain and every adapter.
//!
//! Errors are domain errors, not HTTP errors. Mapping them to S3 error codes and
//! status codes is the job of the protocol layer (`vnrt-s3`), because the order
//! never asks "what status code is this?" but an HTTP handler always does.

use thiserror::Error;

/// Result alias for domain operations.
pub type Result<T> = std::result::Result<T, Error>;

/// Everything that can go wrong inside the domain or in an adapter.
#[derive(Debug, Error)]
pub enum Error {
    /// The bucket does not exist.
    #[error("bucket does not exist: {0}")]
    NoSuchBucket(String),

    /// The bucket already exists.
    #[error("bucket already exists: {0}")]
    BucketAlreadyExists(String),

    /// The bucket still holds objects and cannot be removed.
    #[error("bucket is not empty: {0}")]
    BucketNotEmpty(String),

    /// The bucket name violates the naming rules.
    #[error("invalid bucket name: {0}")]
    InvalidBucketName(String),

    /// The object key is empty or too long.
    #[error("invalid object key: {0}")]
    InvalidObjectKey(String),

    /// A client-supplied version id is not one this service could have minted.
    #[error("invalid version id: {0}")]
    InvalidVersionId(String),

    /// The requested byte range does not fit the object.
    #[error("invalid byte range")]
    InvalidRange,

    /// The metadata backend failed.
    #[error("metadata store failure: {0}")]
    Metadata(String),

    /// The blob backend failed.
    #[error("blob store failure: {0}")]
    Blob(String),

    /// A stored blob does not match the digest recorded for it.
    #[error("checksum mismatch: expected {expected}, got {actual}")]
    ChecksumMismatch {
        /// Digest recorded in metadata.
        expected: String,
        /// Digest recomputed while reading the blob.
        actual: String,
    },

    /// A payload is larger than the configured maximum object size.
    ///
    /// Raised before reading the body when the declared length is already too
    /// large, or while streaming once the received bytes cross the limit; in the
    /// second case `size` is the number of bytes received so far.
    #[error("entity too large: {size} bytes exceeds the limit of {limit} bytes")]
    EntityTooLarge {
        /// Declared or received size of the payload, in bytes.
        size: u64,
        /// Configured maximum object size, in bytes.
        limit: u64,
    },
}
