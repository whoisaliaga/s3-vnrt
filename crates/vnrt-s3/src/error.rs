//! S3 error responses.
//!
//! Every failure a client sees is an [`S3Error`]: an HTTP status, a stable S3
//! error code that SDKs match on, and a human-readable message. The body is the
//! XML document existing S3 clients already parse.

use std::fmt;

use vnrt_core::Error;

use crate::xml::{DECLARATION, escape};

/// Message shown for every internal failure.
///
/// Internal details (paths, backend errors) are logged by the server, never sent
/// to the client.
const INTERNAL_MESSAGE: &str = "We encountered an internal error. Please try again.";

/// An error as the S3 protocol reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct S3Error {
    status: u16,
    code: &'static str,
    message: String,
}

impl S3Error {
    /// Builds an error from its three parts.
    pub fn new(status: u16, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }

    /// Maps a domain error to the S3 error a client expects.
    pub fn from_domain(error: &Error) -> Self {
        match error {
            Error::NoSuchBucket(_) => {
                Self::new(404, "NoSuchBucket", "The specified bucket does not exist.")
            }
            Error::BucketAlreadyExists(_) => Self::new(
                409,
                "BucketAlreadyExists",
                "The requested bucket name is not available.",
            ),
            Error::BucketNotEmpty(_) => Self::new(
                409,
                "BucketNotEmpty",
                "The bucket you tried to delete is not empty.",
            ),
            Error::InvalidBucketName(reason) => Self::new(
                400,
                "InvalidBucketName",
                format!("The specified bucket is not valid: {reason}."),
            ),
            Error::InvalidObjectKey(reason) => Self::new(
                400,
                "InvalidArgument",
                format!("The specified key is not valid: {reason}."),
            ),
            Error::InvalidVersionId(_) => {
                Self::new(400, "InvalidArgument", "Invalid version id specified.")
            }
            Error::InvalidRange => Self::new(
                416,
                "InvalidRange",
                "The requested range is not satisfiable.",
            ),
            Error::EntityTooLarge { size, limit } => Self::new(
                400,
                "EntityTooLarge",
                format!(
                    "Your proposed upload exceeds the maximum allowed object size: \
                     {size} bytes, the limit is {limit} bytes."
                ),
            ),
            Error::ChecksumMismatch { .. } | Error::Metadata(_) | Error::Blob(_) => {
                Self::internal()
            }
        }
    }

    /// The object key does not exist.
    pub fn no_such_key() -> Self {
        Self::new(404, "NoSuchKey", "The specified key does not exist.")
    }

    /// The named version of an object does not exist, or is a delete marker
    /// and so has no bytes to read.
    pub fn no_such_version() -> Self {
        Self::new(
            404,
            "NoSuchVersion",
            "The specified version does not exist.",
        )
    }

    /// A request argument (header or parameter) is malformed.
    pub fn invalid_argument(message: impl Into<String>) -> Self {
        Self::new(400, "InvalidArgument", message)
    }

    /// The body does not match the digest the client sent in `header`.
    ///
    /// `expected` is the value the client sent and `computed` the same digest of
    /// the bytes actually received, in the header's encoding.
    pub fn bad_digest(header: &str, expected: &str, computed: &str) -> Self {
        Self::new(
            400,
            "BadDigest",
            format!(
                "The {header} you specified did not match what we received: \
                 expected {expected}, computed {computed}."
            ),
        )
    }

    /// A digest header such as `Content-MD5` is malformed.
    pub fn invalid_digest(message: impl Into<String>) -> Self {
        Self::new(400, "InvalidDigest", message)
    }

    /// The request URI cannot be parsed.
    pub fn invalid_uri(message: impl Into<String>) -> Self {
        Self::new(400, "InvalidURI", message)
    }

    /// The operation exists in S3 but this service does not implement it.
    pub fn not_implemented() -> Self {
        Self::new(
            501,
            "NotImplemented",
            "A header or operation you provided implies functionality that is not implemented.",
        )
    }

    /// An unexpected failure inside the service.
    pub fn internal() -> Self {
        Self::new(500, "InternalError", INTERNAL_MESSAGE)
    }

    /// HTTP status code.
    pub fn status(&self) -> u16 {
        self.status
    }

    /// S3 error code, such as `NoSuchKey`.
    pub fn code(&self) -> &'static str {
        self.code
    }

    /// Human-readable message.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Renders the XML body of the error response.
    pub fn to_xml(&self) -> String {
        format!(
            "{DECLARATION}<Error><Code>{}</Code><Message>{}</Message></Error>",
            self.code,
            escape(&self.message)
        )
    }
}

impl fmt::Display for S3Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} {}: {}", self.status, self.code, self.message)
    }
}

impl std::error::Error for S3Error {}

impl From<&Error> for S3Error {
    fn from(error: &Error) -> Self {
        Self::from_domain(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mapped(error: Error) -> (u16, &'static str) {
        let s3 = S3Error::from_domain(&error);
        (s3.status(), s3.code())
    }

    #[test]
    fn maps_every_domain_error() {
        assert_eq!(
            mapped(Error::NoSuchBucket("b".into())),
            (404, "NoSuchBucket")
        );
        assert_eq!(
            mapped(Error::BucketAlreadyExists("b".into())),
            (409, "BucketAlreadyExists")
        );
        assert_eq!(
            mapped(Error::BucketNotEmpty("b".into())),
            (409, "BucketNotEmpty")
        );
        assert_eq!(
            mapped(Error::InvalidBucketName("x".into())),
            (400, "InvalidBucketName")
        );
        assert_eq!(
            mapped(Error::InvalidObjectKey("x".into())),
            (400, "InvalidArgument")
        );
        assert_eq!(
            mapped(Error::InvalidVersionId("x".into())),
            (400, "InvalidArgument")
        );
        assert_eq!(mapped(Error::InvalidRange), (416, "InvalidRange"));
        assert_eq!(
            mapped(Error::EntityTooLarge {
                size: 2048,
                limit: 1024
            }),
            (400, "EntityTooLarge")
        );
        assert_eq!(
            mapped(Error::ChecksumMismatch {
                expected: "a".into(),
                actual: "b".into()
            }),
            (500, "InternalError")
        );
        assert_eq!(mapped(Error::Metadata("x".into())), (500, "InternalError"));
        assert_eq!(mapped(Error::Blob("x".into())), (500, "InternalError"));
    }

    #[test]
    fn internal_errors_do_not_leak_details() {
        let s3 = S3Error::from_domain(&Error::Blob("/secret/path".into()));

        assert!(!s3.to_xml().contains("/secret/path"));
    }

    #[test]
    fn renders_s3_shaped_xml() {
        let xml = S3Error::no_such_key().to_xml();

        assert_eq!(
            xml,
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>NoSuchKey</Code>\
             <Message>The specified key does not exist.</Message></Error>"
        );
    }

    #[test]
    fn escapes_the_message() {
        let xml = S3Error::invalid_argument("a<b & \"c\"").to_xml();

        assert!(xml.contains("<Message>a&lt;b &amp; &quot;c&quot;</Message>"));
    }

    #[test]
    fn malformed_request_constructors() {
        assert_eq!(S3Error::invalid_argument("x").status(), 400);
        assert_eq!(S3Error::invalid_uri("x").code(), "InvalidURI");
        assert_eq!(S3Error::not_implemented().status(), 501);
        assert_eq!(S3Error::not_implemented().code(), "NotImplemented");
        assert_eq!(S3Error::invalid_digest("x").status(), 400);
        assert_eq!(S3Error::invalid_digest("x").code(), "InvalidDigest");
        assert_eq!(S3Error::no_such_version().status(), 404);
        assert_eq!(S3Error::no_such_version().code(), "NoSuchVersion");
    }

    #[test]
    fn entity_too_large_names_size_and_limit() {
        let s3 = S3Error::from_domain(&Error::EntityTooLarge {
            size: 2048,
            limit: 1024,
        });

        assert!(s3.message().contains("2048"), "{}", s3.message());
        assert!(s3.message().contains("1024"), "{}", s3.message());
    }

    #[test]
    fn bad_digest_names_expected_and_computed() {
        let s3 = S3Error::bad_digest("Content-MD5", "AAAA", "BBBB");

        assert_eq!((s3.status(), s3.code()), (400, "BadDigest"));
        assert_eq!(
            s3.message(),
            "The Content-MD5 you specified did not match what we received: \
             expected AAAA, computed BBBB."
        );
    }
}
