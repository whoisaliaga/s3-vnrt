//! [`MetadataStore`] adapter backed by redb (ADR-0002).
//!
//! The index is three tables:
//!
//! - `buckets`: `name -> BucketInfo`
//! - `objects`: `(bucket, key, version_id) -> ObjectMeta`, every version of every
//!   object, delete markers included (ADR-0008)
//! - `current`: `(bucket, key) -> version_id`, the version a read without a
//!   version id resolves to
//!
//! Every write touches `objects` and `current` in one transaction, so `current`
//! never names a version that does not exist.
//!
//! The composite keys are the reason prefix listing costs a range scan instead of
//! a full table walk: redb keeps keys in byte order, so every key of a bucket
//! sharing a prefix is one contiguous run of `current`, and every version of a
//! key is one contiguous run of `objects`.
//!
//! A database written before versioning has an `objects` table keyed
//! `(bucket, key)`. [`RedbMetadata::open`] migrates it once, in a single
//! transaction: every object becomes the version `null` of its key and the
//! current one. A crash during the migration leaves the old database untouched.
//!
//! redb is synchronous, so every call runs on the blocking pool. That keeps the
//! async runtime free for network work and avoids the classic mistake of doing
//! blocking I/O inside a future.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use redb::{Database, ReadableTable as _, TableDefinition, TableError, WriteTransaction};
use serde::Deserialize;
use tokio::task::spawn_blocking;

use vnrt_core::error::{Error, Result};
use vnrt_core::model::{
    BlobId, BucketInfo, BucketName, EntityTag, NewObject, ObjectKey, ObjectMeta, VersionId,
};
use vnrt_core::store::{DeleteOutcome, ListQuery, MetadataStore, ObjectPage};

const BUCKETS: TableDefinition<&str, &[u8]> = TableDefinition::new("buckets");
const OBJECTS: TableDefinition<(&str, &str, &str), &[u8]> = TableDefinition::new("objects");
const CURRENT: TableDefinition<(&str, &str), &str> = TableDefinition::new("current");

/// The `objects` table as it was before versioning: one row per key.
const UNVERSIONED_OBJECTS: TableDefinition<(&str, &str), &[u8]> = TableDefinition::new("objects");
/// Where the unversioned table is moved while its rows are copied.
const MIGRATING_OBJECTS: TableDefinition<(&str, &str), &[u8]> =
    TableDefinition::new("objects-unversioned");

/// The record layout of objects stored before versioning, frozen so those rows
/// can still be decoded. postcard encodes fields by position: never reorder,
/// rename the type of, add, or remove a field here.
#[derive(Deserialize)]
struct UnversionedObject {
    bucket: BucketName,
    key: ObjectKey,
    size: u64,
    etag: EntityTag,
    content_type: Option<String>,
    user_metadata: BTreeMap<String, String>,
    checksum_crc32c: Option<String>,
    blob: BlobId,
    modified_at: SystemTime,
}

impl UnversionedObject {
    /// The version this object is adopted as: `null`, which is also current.
    fn adopt(self) -> ObjectMeta {
        NewObject {
            bucket: self.bucket,
            key: self.key,
            size: self.size,
            etag: self.etag,
            content_type: self.content_type,
            user_metadata: self.user_metadata,
            checksum_crc32c: self.checksum_crc32c,
            blob: self.blob,
            modified_at: self.modified_at,
        }
        .into_version(VersionId::null())
    }
}

/// A [`MetadataStore`] persisting to one redb file.
#[derive(Debug, Clone)]
pub struct RedbMetadata {
    db: Arc<Database>,
}

impl RedbMetadata {
    /// Opens (or creates) the database at `path`, migrating a database written
    /// before versioning.
    ///
    /// Every table is created up front so later reads never need to treat a
    /// missing table as a special case.
    pub async fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();

        let db = spawn_blocking(move || -> Result<Database> {
            let db = Database::create(&path).map_err(metadata_failure)?;

            let write = db.begin_write().map_err(metadata_failure)?;
            {
                write.open_table(BUCKETS).map_err(metadata_failure)?;
                match write.open_table(OBJECTS) {
                    Ok(_) => {}
                    Err(TableError::TableTypeMismatch { .. }) => migrate_unversioned(&write)?,
                    Err(error) => return Err(metadata_failure(error)),
                }
                write.open_table(OBJECTS).map_err(metadata_failure)?;
                write.open_table(CURRENT).map_err(metadata_failure)?;
            }
            write.commit().map_err(metadata_failure)?;

            Ok(db)
        })
        .await
        .map_err(join_failure)??;

        Ok(Self { db: Arc::new(db) })
    }
}

/// Moves every row of the unversioned `objects` table into the versioned one,
/// as version `null`, inside the caller's transaction.
///
/// Rows are copied one at a time, so memory stays bounded by one record however
/// large the database is.
fn migrate_unversioned(write: &WriteTransaction) -> Result<()> {
    write
        .rename_table(UNVERSIONED_OBJECTS, MIGRATING_OBJECTS)
        .map_err(metadata_failure)?;
    {
        let unversioned = write
            .open_table(MIGRATING_OBJECTS)
            .map_err(metadata_failure)?;
        let mut objects = write.open_table(OBJECTS).map_err(metadata_failure)?;
        let mut current = write.open_table(CURRENT).map_err(metadata_failure)?;
        let null = VersionId::null();

        for entry in unversioned.iter().map_err(metadata_failure)? {
            let (_, value) = entry.map_err(metadata_failure)?;
            let unversioned: UnversionedObject = decode(value.value())?;
            let meta = unversioned.adopt();
            let encoded = encode(&meta)?;
            let (bucket, key) = (meta.bucket.as_str(), meta.key.as_str());
            objects
                .insert((bucket, key, null.as_str()), encoded.as_slice())
                .map_err(metadata_failure)?;
            current
                .insert((bucket, key), null.as_str())
                .map_err(metadata_failure)?;
        }
    }
    write
        .delete_table(MIGRATING_OBJECTS)
        .map_err(metadata_failure)?;
    Ok(())
}

/// Fails with [`Error::NoSuchBucket`] unless `bucket` exists in this transaction.
fn require_bucket(write: &WriteTransaction, bucket: &BucketName) -> Result<()> {
    let buckets = write.open_table(BUCKETS).map_err(metadata_failure)?;
    let exists = buckets
        .get(bucket.as_str())
        .map_err(metadata_failure)?
        .is_some();
    if exists {
        Ok(())
    } else {
        Err(Error::NoSuchBucket(bucket.to_string()))
    }
}

/// Stores `meta` as a new version and makes it current, in the caller's
/// transaction. A version is never overwritten: an id that already exists
/// aborts the transaction.
fn add_version(write: &WriteTransaction, meta: &ObjectMeta) -> Result<()> {
    let encoded = encode(meta)?;
    let (bucket, key, version) = (
        meta.bucket.as_str(),
        meta.key.as_str(),
        meta.version_id.as_str(),
    );

    let mut objects = write.open_table(OBJECTS).map_err(metadata_failure)?;
    let replaced = objects
        .insert((bucket, key, version), encoded.as_slice())
        .map_err(metadata_failure)?
        .is_some();
    if replaced {
        // Returning without committing discards the transaction.
        return Err(Error::Metadata(format!(
            "version {version} of {bucket}/{key} already exists"
        )));
    }
    let mut current = write.open_table(CURRENT).map_err(metadata_failure)?;
    current
        .insert((bucket, key), version)
        .map_err(metadata_failure)?;
    Ok(())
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
                // to know whether it still owns a version, delete markers included.
                let objects = write.open_table(OBJECTS).map_err(metadata_failure)?;
                let occupied = {
                    let mut range = objects
                        .range((owner.as_str(), "", "")..)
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

    async fn put_object(&self, object: &NewObject) -> Result<VersionId> {
        let object = object.clone();

        run(self.db.clone(), move |db| {
            let write = db.begin_write().map_err(metadata_failure)?;
            require_bucket(&write, &object.bucket)?;
            let version = VersionId::generate();
            add_version(&write, &object.into_version(version.clone()))?;
            write.commit().map_err(metadata_failure)?;
            Ok(version)
        })
        .await
    }

    async fn get_object(
        &self,
        bucket: &BucketName,
        key: &ObjectKey,
        version: Option<&VersionId>,
    ) -> Result<Option<ObjectMeta>> {
        let (owner, name, version) = (bucket.clone(), key.clone(), version.cloned());

        run(self.db.clone(), move |db| {
            let read = db.begin_read().map_err(metadata_failure)?;
            let version = match version {
                Some(version) => version.as_str().to_owned(),
                None => {
                    let current = read.open_table(CURRENT).map_err(metadata_failure)?;
                    match current
                        .get((owner.as_str(), name.as_str()))
                        .map_err(metadata_failure)?
                    {
                        Some(value) => value.value().to_owned(),
                        None => return Ok(None),
                    }
                }
            };

            let objects = read.open_table(OBJECTS).map_err(metadata_failure)?;
            match objects
                .get((owner.as_str(), name.as_str(), version.as_str()))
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
        version: Option<&VersionId>,
    ) -> Result<DeleteOutcome> {
        let (owner, name, version) = (bucket.clone(), key.clone(), version.cloned());

        run(self.db.clone(), move |db| {
            let write = db.begin_write().map_err(metadata_failure)?;
            require_bucket(&write, &owner)?;

            let Some(version) = version else {
                let marker = VersionId::generate();
                add_version(
                    &write,
                    &ObjectMeta::delete_marker(owner, name, marker.clone(), SystemTime::now()),
                )?;
                write.commit().map_err(metadata_failure)?;
                return Ok(DeleteOutcome::MarkerCreated(marker));
            };

            let removed: ObjectMeta = {
                let mut objects = write.open_table(OBJECTS).map_err(metadata_failure)?;
                let removed = objects
                    .remove((owner.as_str(), name.as_str(), version.as_str()))
                    .map_err(metadata_failure)?;
                match removed {
                    Some(value) => decode(value.value())?,
                    // Nothing changed; dropping the transaction discards it.
                    None => return Ok(DeleteOutcome::VersionNotFound),
                }
            };

            let was_current = {
                let current = write.open_table(CURRENT).map_err(metadata_failure)?;
                current
                    .get((owner.as_str(), name.as_str()))
                    .map_err(metadata_failure)?
                    .is_some_and(|value| value.value() == version.as_str())
            };
            if was_current {
                let newest = newest_version(&write, &owner, &name)?;
                let mut current = write.open_table(CURRENT).map_err(metadata_failure)?;
                match newest {
                    Some(newest) => current
                        .insert((owner.as_str(), name.as_str()), newest.as_str())
                        .map(drop),
                    None => current.remove((owner.as_str(), name.as_str())).map(drop),
                }
                .map_err(metadata_failure)?;
            }

            write.commit().map_err(metadata_failure)?;
            Ok(DeleteOutcome::VersionRemoved(removed))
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
            let current = read.open_table(CURRENT).map_err(metadata_failure)?;
            let versions = read.open_table(OBJECTS).map_err(metadata_failure)?;

            let mut objects: Vec<ObjectMeta> = Vec::new();
            let mut page_is_full = false;

            for entry in current
                .range((owner.as_str(), prefix.as_str())..)
                .map_err(metadata_failure)?
            {
                let (key, version) = entry.map_err(metadata_failure)?;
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

                let record = versions
                    .get((bucket, object, version.value()))
                    .map_err(metadata_failure)?
                    .ok_or_else(|| {
                        Error::Metadata(format!(
                            "{bucket}/{object} points at missing version {}",
                            version.value()
                        ))
                    })?;
                let meta: ObjectMeta = decode(record.value())?;
                // A marked key is not listed; it is not another page either.
                if meta.is_delete_marker {
                    continue;
                }
                if objects.len() == limit {
                    page_is_full = true;
                    break;
                }

                objects.push(meta);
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

/// The newest version left under a key, in the caller's transaction.
///
/// Minted ids are lowercase hexadecimal and sort by age byte-wise; the reserved
/// `null` sorts after them byte-wise yet is the oldest version. So the newest is
/// the last minted id of the key's run, or `null` when only that one remains.
/// Two probes from the end of the run, however many versions the key has.
fn newest_version(
    write: &WriteTransaction,
    bucket: &BucketName,
    key: &ObjectKey,
) -> Result<Option<String>> {
    let objects = write.open_table(OBJECTS).map_err(metadata_failure)?;
    let null = VersionId::null();
    let mut run = objects
        .range((bucket.as_str(), key.as_str(), "")..=(bucket.as_str(), key.as_str(), null.as_str()))
        .map_err(metadata_failure)?;

    let last = match run.next_back() {
        Some(entry) => entry.map_err(metadata_failure)?.0.value().2.to_owned(),
        None => return Ok(None),
    };
    if last != null.as_str() {
        return Ok(Some(last));
    }
    match run.next_back() {
        Some(entry) => Ok(Some(
            entry.map_err(metadata_failure)?.0.value().2.to_owned(),
        )),
        None => Ok(Some(last)),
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
