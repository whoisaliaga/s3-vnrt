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

pub mod checksum;
pub mod error;
pub mod path;
pub mod range;

pub use error::S3Error;
pub use path::decode_path_segment;
pub use range::{RangeSpec, parse_range};
