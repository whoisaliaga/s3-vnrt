//! In-memory adapters.
//!
//! They implement the same ports as the real backends, so the domain can be tested
//! without a disk, and so the service can run with `--storage memory` while
//! experimenting. Nothing persisted here survives a restart: this is not durable
//! storage and must never be used for client data.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::time::SystemTime;

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::StreamExt as _;

use crate::digest::ContentDigests;
use crate::error::{Error, Result};
use crate::model::{BlobId, BucketInfo, BucketName, NewObject, ObjectKey, ObjectMeta, VersionId};
use crate::store::{
    BlobRef, BlobStore, ByteRange, ByteStream, DeleteOutcome, ListQuery, MetadataStore, ObjectPage,
};

/// A [`MetadataStore`] kept in `BTreeMap`s.
///
/// The key ordering of the maps reproduces the ordering contract of the trait, so
/// tests exercise the same listing and versioning semantics as the real backend.
#[derive(Debug, Default)]
pub struct InMemoryMetadata {
    state: Mutex<MetadataState>,
}

#[derive(Debug, Default)]
struct MetadataState {
    buckets: BTreeMap<BucketName, BucketInfo>,
    /// Every version of every object, oldest first within a key.
    versions: BTreeMap<(BucketName, ObjectKey, VersionId), ObjectMeta>,
    /// The version a read without a version id resolves to.
    current: BTreeMap<(BucketName, ObjectKey), VersionId>,
}

impl MetadataState {
    fn require_bucket(&self, bucket: &BucketName) -> Result<()> {
        if self.buckets.contains_key(bucket) {
            Ok(())
        } else {
            Err(Error::NoSuchBucket(bucket.to_string()))
        }
    }

    /// Stores `meta` as a new version and makes it current.
    fn add_version(&mut self, meta: ObjectMeta) {
        let (bucket, key, version) = (
            meta.bucket.clone(),
            meta.key.clone(),
            meta.version_id.clone(),
        );
        self.current
            .insert((bucket.clone(), key.clone()), version.clone());
        self.versions.insert((bucket, key, version), meta);
    }

    /// The newest remaining version of a key: `null` is the oldest possible id,
    /// so the range covers every version of the key and nothing else.
    fn newest_version(&self, bucket: &BucketName, key: &ObjectKey) -> Option<VersionId> {
        self.versions
            .range((bucket.clone(), key.clone(), VersionId::null())..)
            .take_while(|((owner, name, _), _)| owner == bucket && name == key)
            .last()
            .map(|((_, _, version), _)| version.clone())
    }
}

impl InMemoryMetadata {
    /// Builds an empty store.
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, MetadataState> {
        // A poisoned mutex means another test panicked while holding it; the state
        // is still readable and this is a test double, so recover instead of panic.
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[async_trait]
impl MetadataStore for InMemoryMetadata {
    async fn create_bucket(&self, bucket: &BucketName) -> Result<()> {
        let mut state = self.lock();
        if state.buckets.contains_key(bucket) {
            return Err(Error::BucketAlreadyExists(bucket.to_string()));
        }
        state.buckets.insert(
            bucket.clone(),
            BucketInfo {
                name: bucket.clone(),
                created_at: SystemTime::now(),
            },
        );
        Ok(())
    }

    async fn delete_bucket(&self, bucket: &BucketName) -> Result<()> {
        let mut state = self.lock();
        state.require_bucket(bucket)?;
        if state.versions.keys().any(|(owner, _, _)| owner == bucket) {
            return Err(Error::BucketNotEmpty(bucket.to_string()));
        }
        state.buckets.remove(bucket);
        Ok(())
    }

    async fn get_bucket(&self, bucket: &BucketName) -> Result<Option<BucketInfo>> {
        Ok(self.lock().buckets.get(bucket).cloned())
    }

    async fn list_buckets(&self) -> Result<Vec<BucketInfo>> {
        Ok(self.lock().buckets.values().cloned().collect())
    }

    async fn put_object(&self, object: &NewObject) -> Result<VersionId> {
        let mut state = self.lock();
        state.require_bucket(&object.bucket)?;
        let version = VersionId::generate();
        state.add_version(object.clone().into_version(version.clone()));
        Ok(version)
    }

    async fn get_object(
        &self,
        bucket: &BucketName,
        key: &ObjectKey,
        version: Option<&VersionId>,
    ) -> Result<Option<ObjectMeta>> {
        let state = self.lock();
        let version = match version {
            Some(version) => version.clone(),
            None => match state.current.get(&(bucket.clone(), key.clone())) {
                Some(current) => current.clone(),
                None => return Ok(None),
            },
        };
        Ok(state
            .versions
            .get(&(bucket.clone(), key.clone(), version))
            .cloned())
    }

    async fn delete_object(
        &self,
        bucket: &BucketName,
        key: &ObjectKey,
        version: Option<&VersionId>,
    ) -> Result<DeleteOutcome> {
        let mut state = self.lock();
        state.require_bucket(bucket)?;

        let Some(version) = version else {
            let marker = VersionId::generate();
            state.add_version(ObjectMeta::delete_marker(
                bucket.clone(),
                key.clone(),
                marker.clone(),
                SystemTime::now(),
            ));
            return Ok(DeleteOutcome::MarkerCreated(marker));
        };

        let Some(removed) = state
            .versions
            .remove(&(bucket.clone(), key.clone(), version.clone()))
        else {
            return Ok(DeleteOutcome::VersionNotFound);
        };
        let pointer = (bucket.clone(), key.clone());
        if state.current.get(&pointer) == Some(version) {
            match state.newest_version(bucket, key) {
                Some(newest) => state.current.insert(pointer, newest),
                None => state.current.remove(&pointer),
            };
        }
        Ok(DeleteOutcome::VersionRemoved(removed))
    }

    async fn list_objects(&self, query: ListQuery<'_>) -> Result<ObjectPage> {
        let state = self.lock();

        let mut matching = state
            .current
            .iter()
            .filter(|((bucket, _), _)| bucket == query.bucket)
            .filter(|((_, key), _)| key.as_str().starts_with(query.prefix))
            .filter(|((_, key), _)| {
                query
                    .start_after
                    .is_none_or(|after| key.as_str() > after.as_str())
            })
            .filter_map(|((bucket, key), version)| {
                state
                    .versions
                    .get(&(bucket.clone(), key.clone(), version.clone()))
            })
            .filter(|meta| !meta.is_delete_marker)
            .cloned();

        // One extra object tells us whether another page exists without a second
        // query, which is the same trick the real backend will use.
        let mut objects: Vec<ObjectMeta> = matching.by_ref().take(query.limit + 1).collect();
        let next_after = if objects.len() > query.limit {
            // Drop the peeking object: it belongs to the next page, not this one.
            objects.pop();
            // The cursor is the last object this page actually returns, and it is
            // exclusive, so the next page starts right after it.
            objects.last().map(|meta| meta.key.clone())
        } else {
            None
        };

        Ok(ObjectPage {
            objects,
            next_after,
        })
    }
}

/// A [`BlobStore`] kept in memory.
#[derive(Debug, Default)]
pub struct InMemoryBlobs {
    blobs: Mutex<HashMap<BlobId, Bytes>>,
}

impl InMemoryBlobs {
    /// Builds an empty store.
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<BlobId, Bytes>> {
        self.blobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[async_trait]
impl BlobStore for InMemoryBlobs {
    async fn put(&self, mut body: ByteStream) -> Result<BlobRef> {
        let mut digests = ContentDigests::new();
        let mut payload = Vec::new();

        while let Some(chunk) = body.next().await {
            let chunk = chunk?;
            digests.update(&chunk);
            payload.extend_from_slice(&chunk);
        }

        let id = BlobId::random();
        let digests = digests.finish();
        self.lock().insert(id, Bytes::from(payload));

        Ok(BlobRef { id, digests })
    }

    async fn get(&self, id: &BlobId, range: Option<ByteRange>) -> Result<ByteStream> {
        // Clone the handle out of the lock: `Bytes` is reference counted, so this
        // copies no payload bytes.
        let blob = self
            .lock()
            .get(id)
            .cloned()
            .ok_or_else(|| Error::Blob(format!("blob does not exist: {id}")))?;

        let slice = match range {
            None => blob,
            Some(range) => {
                let (start, end) = range.resolve(blob.len() as u64)?;
                blob.slice(start as usize..=end as usize)
            }
        };

        Ok(Box::pin(futures_util::stream::once(
            async move { Ok(slice) },
        )))
    }

    async fn delete(&self, id: &BlobId) -> Result<()> {
        self.lock().remove(id);
        Ok(())
    }
}
