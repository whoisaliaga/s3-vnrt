//! `BlobStore` adapter backed by the local filesystem.
//!
//! Not implemented yet: it lands in work unit 2 of phase 1a. It will stream into
//! `data/tmp/`, `fsync` the file, rename it into `data/blobs/` and `fsync` the
//! directory before answering (ADR-0003).
