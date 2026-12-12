//! [`MetadataStore`] adapter backed by redb (ADR-0002).
//!
//! The index is two tables:
//!
//! - `buckets`: `name -> BucketInfo`
//! - `objects`: `(bucket, key) -> ObjectMeta`
//!
//! The composite key is the reason prefix listing costs a range scan instead of a
//! full table walk: redb keeps keys in byte order, so every object of a bucket
//! sharing a prefix is one contiguous run.
//!
//! redb is synchronous, so every call runs on the blocking pool. That keeps the
//! async runtime free for network work and avoids the classic mistake of doing
//! blocking I/O inside a future.

use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use redb::{Database, ReadableTable as _, TableDefinition};
use tokio::task::spawn_blocking;

use vnrt_core::error::{Error, Result};
use vnrt_core::model::{BucketInfo, BucketName, ObjectKey, ObjectMeta};
use vnrt_core::store::{ListQuery, MetadataStore, ObjectPage};

const BUCKETS: TableDefinition<&str, &[u8]> = TableDefinition::new("buckets");
const OBJECTS: TableDefinition<(&str, &str), &[u8]> = TableDefinition::new("objects");

/// A [`MetadataStore`] persisting to one redb file.
#[derive(Debug, Clone)]
pub struct RedbMetadata {
    db: Arc<Database>,
}

impl RedbMetadata {
    /// Opens (or creates) the database at `path`.
    ///
    /// Both tables are created up front so later reads never need to treat a
    /// missing table as a special case.
    pub async fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();

        let db = spawn_blocking(move || -> Result<Database> {
            let db = Database::create(&path).map_err(metadata_failure)?;

            let write = db.begin_write().map_err(metadata_failure)?;
            {
                write.open_table(BUCKETS).map_err(metadata_failure)?;
                write.open_table(OBJECTS).map_err(metadata_failure)?;
            }
            write.commit().map_err(metadata_failure)?;

            Ok(db)
        })
        .await
        .map_err(join_failure)??;

        Ok(Self { db: Arc::new(db) })
    }
}

/// Runs one synchronous database operation on the blocking pool.
async fn run<T, F>(db: Arc<Database>, operation: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce(&Database) -> Result<T> + Send + 'static,
{
    spawn_blocking(move || operation(&db))
        .await
        .map_err(join_failure)?
}

#[async_trait]
impl MetadataStore for RedbMetadata {
    async fn create_bucket(&self, bucket: &BucketName) -> Result<()> {
        let owner = bucket.clone();

        run(self.db.clone(), move |db| {
            let encoded = encode(&BucketInfo {
                name: owner.clone(),
                created_at: SystemTime::now(),
            })?;

            let write = db.begin_write().map_err(metadata_failure)?;
            {
                let mut table = write.open_table(BUCKETS).map_err(metadata_failure)?;
                let exists = table
                    .get(owner.as_str())
                    .map_err(metadata_failure)?
                    .is_some();
                if exists {
                    // Returning without committing discards the transaction.
                    return Err(Error::BucketAlreadyExists(owner.to_string()));
                }
                table
                    .insert(owner.as_str(), encoded.as_slice())
                    .map_err(metadata_failure)?;
            }
            write.commit().map_err(metadata_failure)?;
            Ok(())
        })
        .await
    }

    async fn delete_bucket(&self, bucket: &BucketName) -> Result<()> {
        let owner = bucket.clone();

        run(self.db.clone(), move |db| {
            let write = db.begin_write().map_err(metadata_failure)?;
            {
                let mut buckets = write.open_table(BUCKETS).map_err(metadata_failure)?;
                let exists = buckets
                    .get(owner.as_str())
                    .map_err(metadata_failure)?
                    .is_some();
                if !exists {
                    return Err(Error::NoSuchBucket(owner.to_string()));
                }

                // A bucket is deleted empty or not at all: one range probe is enough
                // to know whether it still owns objects.
                let objects = write.open_table(OBJECTS).map_err(metadata_failure)?;
                let occupied = {
                    let mut range = objects
                        .range((owner.as_str(), "")..)
                        .map_err(metadata_failure)?;
                    match range.next() {
                        Some(entry) => {
                            let (key, _) = entry.map_err(metadata_failure)?;
                            key.value().0 == owner.as_str()
                        }
                        None => false,
                    }
                };
                drop(objects);

                if occupied {
                    return Err(Error::BucketNotEmpty(owner.to_string()));
                }

                buckets.remove(owner.as_str()).map_err(metadata_failure)?;
            }
            write.commit().map_err(metadata_failure)?;
            Ok(())
        })
        .await
    }

    async fn get_bucket(&self, bucket: &BucketName) -> Result<Option<BucketInfo>> {
        let owner = bucket.clone();

        run(self.db.clone(), move |db| {
            let read = db.begin_read().map_err(metadata_failure)?;
            let table = read.open_table(BUCKETS).map_err(metadata_failure)?;
            match table.get(owner.as_str()).map_err(metadata_failure)? {
                Some(value) => Ok(Some(decode(value.value())?)),
                None => Ok(None),
            }
        })
        .await
    }

    async fn list_buckets(&self) -> Result<Vec<BucketInfo>> {
        run(self.db.clone(), move |db| {
            let read = db.begin_read().map_err(metadata_failure)?;
            let table = read.open_table(BUCKETS).map_err(metadata_failure)?;

            let mut buckets = Vec::new();
            for entry in table.iter().map_err(metadata_failure)? {
                let (_, value) = entry.map_err(metadata_failure)?;
                buckets.push(decode(value.value())?);
            }
            Ok(buckets)
        })
        .await
    }

    async fn put_object(&self, meta: &ObjectMeta) -> Result<()> {
        let meta = meta.clone();

        run(self.db.clone(), move |db| {
            let encoded = encode(&meta)?;

            let write = db.begin_write().map_err(metadata_failure)?;
            {
                let buckets = write.open_table(BUCKETS).map_err(metadata_failure)?;
                let exists = buckets
                    .get(meta.bucket.as_str())
                    .map_err(metadata_failure)?
                    .is_some();
                drop(buckets);
                if !exists {
                    return Err(Error::NoSuchBucket(meta.bucket.to_string()));
                }

                let mut objects = write.open_table(OBJECTS).map_err(metadata_failure)?;
                objects
                    .insert(
                        (meta.bucket.as_str(), meta.key.as_str()),
                        encoded.as_slice(),
                    )
                    .map_err(metadata_failure)?;
            }
            write.commit().map_err(metadata_failure)?;
            Ok(())
        })
        .await
    }

    async fn get_object(&self, bucket: &BucketName, key: &ObjectKey) -> Result<Option<ObjectMeta>> {
        let (owner, name) = (bucket.clone(), key.clone());

        run(self.db.clone(), move |db| {
            let read = db.begin_read().map_err(metadata_failure)?;
            let table = read.open_table(OBJECTS).map_err(metadata_failure)?;
            match table
                .get((owner.as_str(), name.as_str()))
                .map_err(metadata_failure)?
            {
                Some(value) => Ok(Some(decode(value.value())?)),
                None => Ok(None),
            }
        })
        .await
    }

    async fn delete_object(
        &self,
        bucket: &BucketName,
        key: &ObjectKey,
    ) -> Result<Option<ObjectMeta>> {
        let (owner, name) = (bucket.clone(), key.clone());

        run(self.db.clone(), move |db| {
            let write = db.begin_write().map_err(metadata_failure)?;
            let removed = {
                let mut table = write.open_table(OBJECTS).map_err(metadata_failure)?;
                match table
                    .remove((owner.as_str(), name.as_str()))
                    .map_err(metadata_failure)?
                {
                    Some(value) => Some(decode(value.value())?),
                    None => None,
                }
            };
            write.commit().map_err(metadata_failure)?;
            Ok(removed)
        })
        .await
    }

    async fn list_objects(&self, query: ListQuery<'_>) -> Result<ObjectPage> {
        let owner = query.bucket.clone();
        let prefix = query.prefix.to_string();
        let start_after = query.start_after.map(ToString::to_string);
        let limit = query.limit;

        run(self.db.clone(), move |db| {
            let read = db.begin_read().map_err(metadata_failure)?;
            let table = read.open_table(OBJECTS).map_err(metadata_failure)?;

            let mut objects: Vec<ObjectMeta> = Vec::new();
            let mut page_is_full = false;

            for entry in table
                .range((owner.as_str(), prefix.as_str())..)
                .map_err(metadata_failure)?
            {
                let (key, value) = entry.map_err(metadata_failure)?;
                let (bucket, object) = key.value();

                // The range is ordered, so the first key outside the bucket or the
                // prefix ends the scan instead of filtering the rest of the table.
                if bucket != owner.as_str() || !object.starts_with(prefix.as_str()) {
                    break;
                }
                if let Some(cursor) = start_after.as_deref()
                    && object <= cursor
                {
                    continue;
                }
                if objects.len() == limit {
                    page_is_full = true;
                    break;
                }

                objects.push(decode(value.value())?);
            }

            // The cursor is the last key this page returns, and it is exclusive.
            let next_after = if page_is_full {
                objects.last().map(|meta| meta.key.clone())
            } else {
                None
            };

            Ok(ObjectPage {
                objects,
                next_after,
            })
        })
        .await
    }
}

fn encode<T: serde::Serialize>(value: &T) -> Result<Vec<u8>> {
    postcard::to_stdvec(value).map_err(|error| Error::Metadata(format!("cannot encode: {error}")))
}

fn decode<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    postcard::from_bytes(bytes).map_err(|error| Error::Metadata(format!("cannot decode: {error}")))
}

fn metadata_failure(error: impl std::fmt::Display) -> Error {
    Error::Metadata(error.to_string())
}

fn join_failure(error: tokio::task::JoinError) -> Error {
    Error::Metadata(format!("metadata task failed: {error}"))
}
