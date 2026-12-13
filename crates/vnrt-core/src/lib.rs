//! Domain core for s3-vnrt.
//!
//! This crate holds the rules of object storage and nothing about how they are
//! exposed or stored. It must never depend on HTTP, XML, redb, or the filesystem:
//! adapters depend on this crate, never the other way around (ADR-0001).
//!
//! - [`model`] holds the validated value types: [`BucketName`], [`ObjectKey`],
//!   [`ObjectMeta`], [`NewObject`], [`VersionId`], [`BlobId`], [`EntityTag`].
//! - [`store`] declares the ports every backend implements: [`MetadataStore`]
//!   and [`BlobStore`].
//! - [`digest`] computes the content digests the S3 contract requires.
//! - [`memory`] provides in-memory adapters for tests and local development.

pub mod contract;
pub mod digest;
pub mod error;
mod hex;
pub mod memory;
pub mod model;
pub mod store;

pub use digest::{ContentDigests, Digests};
pub use error::{Error, Result};
pub use model::{
    BlobId, BucketInfo, BucketName, EntityTag, NewObject, ObjectKey, ObjectMeta, VersionId,
};
pub use store::{
    BlobRef, BlobStore, ByteRange, ByteStream, DeleteOutcome, ListQuery, MetadataStore, ObjectPage,
};
