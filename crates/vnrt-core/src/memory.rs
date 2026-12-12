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
use crate::model::{BlobId, BucketInfo, BucketName, ObjectKey, ObjectMeta};
use crate::store::{
    BlobRef, BlobStore, ByteRange, ByteStream, ListQuery, MetadataStore, ObjectPage,
};

/// A [`MetadataStore`] kept in a `BTreeMap`.
///
/// The key ordering of the map reproduces the ordering contract of the trait, so
/// tests exercise the same listing semantics as the real backend.
#[derive(Debug, Default)]
pub struct InMemoryMetadata {
    state: Mutex<MetadataState>,
}

#[derive(Debug, Default)]
struct MetadataState {
    buckets: BTreeMap<BucketName, BucketInfo>,
    objects: BTreeMap<(BucketName, ObjectKey), ObjectMeta>,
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
        if !state.buckets.contains_key(bucket) {
            return Err(Error::NoSuchBucket(bucket.to_string()));
        }
        if state.objects.keys().any(|(owner, _)| owner == bucket) {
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

    async fn put_object(&self, meta: &ObjectMeta) -> Result<()> {
        let mut state = self.lock();
        if !state.buckets.contains_key(&meta.bucket) {
            return Err(Error::NoSuchBucket(meta.bucket.to_string()));
        }
        state
            .objects
            .insert((meta.bucket.clone(), meta.key.clone()), meta.clone());
        Ok(())
    }

    async fn get_object(&self, bucket: &BucketName, key: &ObjectKey) -> Result<Option<ObjectMeta>> {
        Ok(self
            .lock()
            .objects
            .get(&(bucket.clone(), key.clone()))
            .cloned())
    }

    async fn delete_object(
        &self,
        bucket: &BucketName,
        key: &ObjectKey,
    ) -> Result<Option<ObjectMeta>> {
        Ok(self.lock().objects.remove(&(bucket.clone(), key.clone())))
    }

    async fn list_objects(&self, query: ListQuery<'_>) -> Result<ObjectPage> {
        let state = self.lock();

        let mut matching = state
            .objects
            .iter()
            .filter(|((bucket, _), _)| bucket == query.bucket)
            .filter(|((_, key), _)| key.as_str().starts_with(query.prefix))
            .filter(|((_, key), _)| {
                query
                    .start_after
                    .is_none_or(|after| key.as_str() > after.as_str())
            })
            .map(|(_, meta)| meta.clone());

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
