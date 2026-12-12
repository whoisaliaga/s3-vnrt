//! redb backend tests: the shared port contract plus what only a persistent store
//! can be held to.

use std::collections::BTreeMap;
use std::time::SystemTime;

use tempfile::TempDir;
use vnrt_core::contract;
use vnrt_core::{BlobId, BucketName, EntityTag, ListQuery, MetadataStore, ObjectKey, ObjectMeta};
use vnrt_meta::RedbMetadata;

async fn open_temp() -> (TempDir, RedbMetadata) {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = RedbMetadata::open(dir.path().join("meta.redb"))
        .await
        .expect("open database");
    (dir, store)
}

fn object_meta(owner: &BucketName, name: &str) -> ObjectMeta {
    ObjectMeta {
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
    store.put_object(&meta).await.expect("put");

    drop(store);
    let reopened = RedbMetadata::open(dir.path().join("meta.redb"))
        .await
        .expect("reopen");

    let read_back = reopened
        .get_object(&owner, &meta.key)
        .await
        .expect("get")
        .expect("object is still indexed");
    assert_eq!(read_back, meta);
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
            .get_object(&ghost, &meta.key)
            .await
            .expect("get")
            .is_none(),
        "the refused object was never written"
    );
}
