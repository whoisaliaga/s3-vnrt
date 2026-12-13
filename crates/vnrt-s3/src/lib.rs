//! S3 protocol layer: request parsing, XML serialization, and error mapping.
//!
//! Domain errors ([`vnrt_core::Error`]) become S3 error codes and status codes
//! here. The crate deliberately does not depend on the `http` crate: statuses are
//! plain `u16` values, so the transport stays a detail of `vnrt-http`.
//!
//! - [`error`] maps domain errors to S3 error responses ([`S3Error`]).
//! - [`range`] parses the `Range` header ([`parse_range`]).
//! - [`path`] percent-decodes path segments ([`decode_path_segment`]).
//! - [`checksum`] parses and renders the `Content-MD5` and
//!   `x-amz-checksum-crc32c` integrity headers.
//! - [`list`] parses `ListObjectsV2` queries, mints continuation tokens, and
//!   writes the `ListBuckets` and `ListObjectsV2` documents.
//! - [`version`] reads `?versionId=` and names the versioning headers
//!   (ADR-0008).
//! - [`xml`] is the single XML escaping helper and timestamp renderer.

pub mod checksum;
pub mod error;
pub mod list;
pub mod path;
pub mod range;
pub mod version;
pub mod xml;

pub use error::S3Error;
pub use list::{ListObjectsV2Page, ListObjectsV2Request};
pub use path::decode_path_segment;
pub use range::{RangeSpec, parse_range};
pub use version::version_id_from_query;
