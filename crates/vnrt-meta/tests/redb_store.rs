//! redb backend tests: the shared port contract plus what only a persistent store
//! can be held to.

use std::collections::BTreeMap;
use std::time::SystemTime;

use tempfile::TempDir;
use vnrt_core::contract;
use vnrt_core::{
    BlobId, BucketName, DeleteOutcome, EntityTag, ListQuery, MetadataStore, NewObject, ObjectKey,
    VersionId,
};
use vnrt_meta::RedbMetadata;

async fn open_temp() -> (TempDir, RedbMetadata) {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = RedbMetadata::open(dir.path().join("meta.redb"))
        .await
        .expect("open database");
    (dir, store)
}

fn object_meta(owner: &BucketName, name: &str) -> NewObject {
    NewObject {
        bucket: owner.clone(),
        key: ObjectKey::parse(name).expect("valid key"),
        size: 11,
        etag: EntityTag::from_md5_hex("5eb63bbbe01eeed093cb22bb8f5acdc3"),
        content_type: Some("text/plain".into()),
        user_metadata: BTreeMap::from([("owner".to_string(), "redb-tests".to_string())]),
        checksum_crc32c: Some("cbf43926".into()),
        blob: BlobId::random(),
        modified_at: SystemTime::now(),
    }
}

#[tokio::test]
async fn redb_metadata_store_satisfies_the_contract() {
    let (_dir, store) = open_temp().await;

    contract::metadata_store_contract(&store).await;
}

#[tokio::test]
async fn entries_survive_reopening_the_database() {
    let (dir, store) = open_temp().await;
    let owner = BucketName::parse("persisted").expect("valid name");
    store.create_bucket(&owner).await.expect("create");
    let meta = object_meta(&owner, "notes/today.md");
    let first = store.put_object(&meta).await.expect("put");
    let second = store
        .put_object(&object_meta(&owner, "notes/today.md"))
        .await
        .expect("put again");
    let DeleteOutcome::MarkerCreated(marker) = store
        .delete_object(&owner, &meta.key, None)
        .await
        .expect("mark")
    else {
        panic!("expected a marker");
    };

    drop(store);
    let reopened = RedbMetadata::open(dir.path().join("meta.redb"))
        .await
        .expect("reopen");

    let read_back = reopened
        .get_object(&owner, &meta.key, Some(&first))
        .await
        .expect("get")
        .expect("object is still indexed");
    assert_eq!(read_back, meta.clone().into_version(first));
    let current = reopened
        .get_object(&owner, &meta.key, None)
        .await
        .expect("get")
        .expect("current version is still indexed");
    assert!(current.is_delete_marker);
    assert_eq!(current.version_id, marker);
    // Removing the marker after the restart restores the newest data version.
    reopened
        .delete_object(&owner, &meta.key, Some(&marker))
        .await
        .expect("remove marker");
    assert_eq!(
        reopened
            .get_object(&owner, &meta.key, None)
            .await
            .expect("get")
            .expect("restored")
            .version_id,
        second
    );
    assert!(reopened.get_bucket(&owner).await.expect("get").is_some());
}

#[tokio::test]
async fn prefix_scanning_stops_at_the_bucket_boundary() {
    let (_dir, store) = open_temp().await;
    // These two names share a prefix in sort order, which is exactly where a naive
    // implementation leaks the next bucket into the listing.
    let alpha = BucketName::parse("scan-alpha").expect("valid name");
    let beta = BucketName::parse("scan-beta").expect("valid name");
    store.create_bucket(&alpha).await.expect("create alpha");
    store.create_bucket(&beta).await.expect("create beta");
    store
        .put_object(&object_meta(&alpha, "zzz/last"))
        .await
        .expect("put alpha");
    store
        .put_object(&object_meta(&beta, "aaa/first"))
        .await
        .expect("put beta");

    let listed = store
        .list_objects(ListQuery {
            bucket: &alpha,
            prefix: "",
            start_after: None,
            limit: 10,
        })
        .await
        .expect("list");

    let names: Vec<_> = listed.objects.iter().map(|m| m.key.to_string()).collect();
    assert_eq!(names, ["zzz/last"]);
}

#[tokio::test]
async fn a_refused_write_leaves_the_database_unchanged() {
    let (_dir, store) = open_temp().await;
    let ghost = BucketName::parse("refused").expect("valid name");
    let meta = object_meta(&ghost, "orphan");

    let rejected = store.put_object(&meta).await;
    store.create_bucket(&ghost).await.expect("create");
    let rejected_again = store.create_bucket(&ghost).await;

    assert!(rejected.is_err(), "an object needs an existing bucket");
    assert!(
        rejected_again.is_err(),
        "the first refused write did not create anything"
    );
    assert!(
        store
            .get_object(&ghost, &meta.key, None)
            .await
            .expect("get")
            .is_none(),
        "the refused object was never written"
    );
}

/// The tables and record layout of a database written before versioning
/// (ADR-0008), reproduced byte for byte: the `objects` table keyed by
/// `(bucket, key)`, holding postcard-encoded records without version fields.
mod unversioned {
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::time::SystemTime;

    use redb::{Database, TableDefinition};
    use serde::Serialize;
    use vnrt_core::{BlobId, BucketInfo, BucketName, EntityTag, ObjectKey};

    const BUCKETS: TableDefinition<&str, &[u8]> = TableDefinition::new("buckets");
    const OBJECTS: TableDefinition<(&str, &str), &[u8]> = TableDefinition::new("objects");

    /// `ObjectMeta` exactly as it was serialized before versioning.
    #[derive(Serialize)]
    pub struct Object {
        pub bucket: BucketName,
        pub key: ObjectKey,
        pub size: u64,
        pub etag: EntityTag,
        pub content_type: Option<String>,
        pub user_metadata: BTreeMap<String, String>,
        pub checksum_crc32c: Option<String>,
        pub blob: BlobId,
        pub modified_at: SystemTime,
    }

    /// Writes a database the way the previous release did.
    pub fn write(path: &Path, bucket: &BucketName, objects: &[Object]) {
        let db = Database::create(path).expect("create legacy database");
        let write = db.begin_write().expect("begin");
        {
            let mut buckets = write.open_table(BUCKETS).expect("buckets");
            let info = BucketInfo {
                name: bucket.clone(),
                created_at: SystemTime::now(),
            };
            buckets
                .insert(
                    bucket.as_str(),
                    postcard::to_stdvec(&info).expect("encode").as_slice(),
                )
                .expect("insert bucket");
            let mut table = write.open_table(OBJECTS).expect("objects");
            for object in objects {
                table
                    .insert(
                        (object.bucket.as_str(), object.key.as_str()),
                        postcard::to_stdvec(object).expect("encode").as_slice(),
                    )
                    .expect("insert object");
            }
        }
        write.commit().expect("commit");
    }
}

fn unversioned_object(owner: &BucketName, name: &str) -> unversioned::Object {
    let meta = object_meta(owner, name);
    unversioned::Object {
        bucket: meta.bucket,
        key: meta.key,
        size: meta.size,
        etag: meta.etag,
        content_type: meta.content_type,
        user_metadata: meta.user_metadata,
        checksum_crc32c: meta.checksum_crc32c,
        blob: meta.blob,
        modified_at: meta.modified_at,
    }
}

#[tokio::test]
async fn an_unversioned_database_is_adopted_as_the_null_version() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("meta.redb");
    let owner = BucketName::parse("legacy").expect("valid name");
    let legacy = [
        unversioned_object(&owner, "a/one.txt"),
        unversioned_object(&owner, "b/two.txt"),
    ];
    unversioned::write(&path, &owner, &legacy);

    let store = RedbMetadata::open(&path).await.expect("open and migrate");

    for object in &legacy {
        let current = store
            .get_object(&owner, &object.key, None)
            .await
            .expect("get")
            .expect("legacy object still served");
        let named = store
            .get_object(&owner, &object.key, Some(&VersionId::null()))
            .await
            .expect("get null")
            .expect("legacy object is version null");
        assert_eq!(current, named);
        assert!(current.version_id.is_null());
        assert!(!current.is_delete_marker);
        assert_eq!(current.blob, Some(object.blob));
        assert_eq!(current.size, object.size);
        assert_eq!(current.etag, object.etag);
        assert_eq!(current.content_type, object.content_type);
        assert_eq!(current.user_metadata, object.user_metadata);
        assert_eq!(current.checksum_crc32c, object.checksum_crc32c);
        assert_eq!(current.modified_at, object.modified_at);
    }
    let listed = store
        .list_objects(ListQuery {
            bucket: &owner,
            prefix: "",
            start_after: None,
            limit: 10,
        })
        .await
        .expect("list");
    let names: Vec<_> = listed.objects.iter().map(|m| m.key.to_string()).collect();
    assert_eq!(names, ["a/one.txt", "b/two.txt"]);

    // A new write after the migration is newer than the adopted version, and
    // removing it brings the adopted version back.
    let key = &legacy[0].key;
    let newer = store
        .put_object(&object_meta(&owner, key.as_str()))
        .await
        .expect("put after migration");
    assert_eq!(
        store
            .get_object(&owner, key, None)
            .await
            .expect("get")
            .expect("current")
            .version_id,
        newer
    );
    store
        .delete_object(&owner, key, Some(&newer))
        .await
        .expect("remove newer");
    assert!(
        store
            .get_object(&owner, key, None)
            .await
            .expect("get")
            .expect("current")
            .version_id
            .is_null(),
        "the adopted version is current again"
    );

    // The migration ran once: reopening keeps every version and the bucket.
    drop(store);
    let reopened = RedbMetadata::open(&path).await.expect("reopen");
    assert!(
        reopened
            .get_object(&owner, &legacy[1].key, Some(&VersionId::null()))
            .await
            .expect("get")
            .is_some()
    );
    assert!(matches!(
        reopened.delete_bucket(&owner).await,
        Err(vnrt_core::Error::BucketNotEmpty(_))
    ));
}
