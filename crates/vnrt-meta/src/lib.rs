//! `MetadataStore` adapter backed by redb (ADR-0002).
//!
//! Not implemented yet: it lands in work unit 3 of phase 1a. It will own the
//! tables `buckets`, `objects`, `uploads` and `upload_parts`, and turn a prefix
//! listing into a range scan on the ordered `(bucket, key)` key.
