//! The ports of the architecture: what the domain needs from storage.
//!
//! Two ports cover object storage: [`BlobStore`] holds bytes, [`MetadataStore`]
//! holds the index that says which bytes belong to which object. They are separate
//! because they scale differently and may live on different backends: metadata is
//! small and critical, blobs are large and cold-friendly (see the storage options
//! in `docs/design/overview.md`).
//!
//! A crash can leave a blob without metadata (garbage) but never the opposite
//! (corruption); see ADR-0003.

use std::pin::Pin;

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::Stream;

use crate::digest::Digests;
use crate::error::Result;
use crate::model::{BlobId, BucketInfo, BucketName, NewObject, ObjectKey, ObjectMeta, VersionId};

/// A stream of body bytes, as it arrives from the network or leaves for a client.
///
/// The stream is boxed so the domain does not depend on the transport, and so a
/// body of any size can be processed with constant memory.
pub type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes>> + Send + 'static>>;

/// The result of storing a payload: where it went and what it hashed to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobRef {
    /// Identity the blob can be read back with.
    pub id: BlobId,
    /// Digests computed while the payload was written.
    pub digests: Digests,
}

/// A requested slice of a blob, as expressed by `Range: bytes=start-end`.
///
/// Both bounds are inclusive, matching the HTTP header. `end` is optional because
/// `bytes=100-` means "from 100 to the end".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    /// First byte to return.
    pub start: u64,
    /// Last byte to return, inclusive.
    pub end: Option<u64>,
}

impl ByteRange {
    /// Resolves the range against a known payload length.
    ///
    /// Returns inclusive `(start, end)` bounds. Fails when the range starts beyond
    /// the payload or ends before it starts, and clamps an oversized `end` to the
    /// last byte, exactly as S3 does.
    pub fn resolve(&self, len: u64) -> Result<(u64, u64)> {
        let last = len
            .checked_sub(1)
            .ok_or(crate::error::Error::InvalidRange)?;

        if self.start > last {
            return Err(crate::error::Error::InvalidRange);
        }

        let end = match self.end {
            None => last,
            Some(end) if end < self.start => return Err(crate::error::Error::InvalidRange),
            Some(end) => end.min(last),
        };

        Ok((self.start, end))
    }
}

/// Stores object bytes and reads them back.
#[async_trait]
pub trait BlobStore: Send + Sync + 'static {
    /// Streams `body` to durable storage and reports where it landed.
    ///
    /// The implementation must not answer before the data survives a crash: write
    /// to a temporary file, `fsync` it, rename it into place, then `fsync` the
    /// directory (ADR-0003).
    async fn put(&self, body: ByteStream) -> Result<BlobRef>;

    /// Opens a blob for reading, optionally sliced to `range`.
    async fn get(&self, id: &BlobId, range: Option<ByteRange>) -> Result<ByteStream>;

    /// Removes a blob.
    ///
    /// Deleting a blob that is already gone is not an error, so garbage collection
    /// and cleanup can be retried safely.
    async fn delete(&self, id: &BlobId) -> Result<()>;
}

/// A request for one page of object listing.
#[derive(Debug, Clone, Copy)]
pub struct ListQuery<'a> {
    /// Bucket to list.
    pub bucket: &'a BucketName,
    /// Only keys starting with this prefix are returned.
    pub prefix: &'a str,
    /// Resume strictly after this key, which is how pagination works.
    pub start_after: Option<&'a ObjectKey>,
    /// Maximum number of objects to return.
    pub limit: usize,
}

/// What [`MetadataStore::delete_object`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeleteOutcome {
    /// No version was named: a delete marker with this id is now the current
    /// version, and every earlier version is untouched.
    MarkerCreated(VersionId),
    /// The named version was removed for good. Its record is returned so the
    /// caller can delete the blob it owned, if any, now that nothing points at it.
    VersionRemoved(ObjectMeta),
    /// The named version does not exist under this key; nothing changed.
    VersionNotFound,
}

/// One page of a listing, plus where the next page starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectPage {
    /// Objects in lexicographic key order.
    pub objects: Vec<ObjectMeta>,
    /// Key to pass as `start_after` for the next page, if any.
    pub next_after: Option<ObjectKey>,
}

/// Holds buckets and the index of object versions to blobs.
///
/// Every bucket is versioned (ADR-0008): a write never replaces a version, it
/// adds one. Each key has a *current* version, the one a read without a version
/// id resolves to; the version history and the current pointer change in the
/// same transaction, so the pointer never names a version that does not exist.
///
/// Every method is transactional from the caller's point of view: a concurrent
/// read sees either the state before a write or the state after it.
#[async_trait]
pub trait MetadataStore: Send + Sync + 'static {
    /// Creates an empty bucket.
    async fn create_bucket(&self, bucket: &BucketName) -> Result<()>;

    /// Deletes an empty bucket.
    ///
    /// Fails with [`crate::Error::BucketNotEmpty`] while any version remains,
    /// delete markers included, so a client can never delete data by accident.
    async fn delete_bucket(&self, bucket: &BucketName) -> Result<()>;

    /// Returns the bucket, or `None` when it does not exist.
    async fn get_bucket(&self, bucket: &BucketName) -> Result<Option<BucketInfo>>;

    /// Lists every bucket, in name order.
    async fn list_buckets(&self) -> Result<Vec<BucketInfo>>;

    /// Stores `object` as a new version, makes it current, and returns the
    /// version id it minted. Earlier versions of the key are never touched.
    ///
    /// Fails with [`crate::Error::NoSuchBucket`], storing nothing, when the
    /// bucket does not exist.
    async fn put_object(&self, object: &NewObject) -> Result<VersionId>;

    /// Returns one version of an object: the named `version`, or the current one
    /// when `version` is `None`. `None` means no such version or key.
    ///
    /// The current version may be a delete marker; callers check
    /// [`ObjectMeta::is_delete_marker`] before reading a blob.
    async fn get_object(
        &self,
        bucket: &BucketName,
        key: &ObjectKey,
        version: Option<&VersionId>,
    ) -> Result<Option<ObjectMeta>>;

    /// Deletes an object without destroying data, or one named version for good.
    ///
    /// Without `version`, a delete marker becomes the current version and
    /// nothing is removed. With it, exactly that version is removed; when it was
    /// current, the newest remaining version becomes current, and when none
    /// remains the key disappears. Only a removed version's blob may then be
    /// deleted, by the caller.
    ///
    /// Fails with [`crate::Error::NoSuchBucket`] when the bucket does not exist.
    async fn delete_object(
        &self,
        bucket: &BucketName,
        key: &ObjectKey,
        version: Option<&VersionId>,
    ) -> Result<DeleteOutcome>;

    /// Lists at most `query.limit` objects of one bucket: the current version of
    /// each key, skipping keys whose current version is a delete marker.
    ///
    /// Keys come back in lexicographic UTF-8 byte order, which is the order S3
    /// guaranteed long before it promised list consistency. Callers resume with
    /// `query.start_after` set to the returned [`ObjectPage::next_after`].
    async fn list_objects(&self, query: ListQuery<'_>) -> Result<ObjectPage>;
}
