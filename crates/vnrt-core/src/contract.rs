//! Reusable contract suite for the two storage ports.
//!
//! Every adapter — in-memory, filesystem, redb, and later the replicated and tiered
//! backends — must satisfy the same observable contract. Writing it once, above the
//! implementations, is what makes the ports meaningful (ADR-0001): a new backend is
//! accepted only when this suite passes against it.
//!
//! ```ignore
//! #[tokio::test]
//! async fn local_filesystem_satisfies_the_contract() {
//!     let store = LocalBlobs::open(temp_dir).await.expect("open");
//!     vnrt_core::contract::blob_store_contract(&store).await;
//! }
//! ```
//!
//! The suite asserts what a client can observe. It never inspects internal state,
//! so it stays valid when an implementation changes strategy.

use std::collections::BTreeMap;
use std::time::SystemTime;

use bytes::Bytes;
use futures_util::{StreamExt as _, stream};

use crate::digest::ContentDigests;
use crate::error::Error;
use crate::model::{BlobId, BucketName, EntityTag, NewObject, ObjectKey, ObjectMeta, VersionId};
use crate::store::{
    BlobStore, ByteRange, ByteStream, DeleteOutcome, ListQuery, MetadataStore, ObjectPage,
};

const PAYLOAD: &[u8] = b"hello world";
const PAYLOAD_MD5: &str = "5eb63bbbe01eeed093cb22bb8f5acdc3";

fn stream_of(payload: &'static [u8]) -> ByteStream {
    Box::pin(stream::once(async move { Ok(Bytes::from_static(payload)) }))
}

async fn drain(mut body: ByteStream) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(chunk) = body.next().await {
        out.extend_from_slice(&chunk.expect("body chunk"));
    }
    out
}

/// Checks every behaviour a [`BlobStore`] must provide.
pub async fn blob_store_contract<S: BlobStore>(store: &S) {
    round_trip_preserves_bytes_and_reports_digests(store).await;
    ranges_are_inclusive_and_clamped(store).await;
    out_of_bounds_ranges_are_rejected(store).await;
    deleting_twice_is_not_an_error(store).await;
}

async fn round_trip_preserves_bytes_and_reports_digests<S: BlobStore>(store: &S) {
    let stored = store.put(stream_of(PAYLOAD)).await.expect("put");

    let read_back = drain(store.get(&stored.id, None).await.expect("get")).await;
    let mut expected = ContentDigests::new();
    expected.update(PAYLOAD);

    assert_eq!(read_back, PAYLOAD, "bytes must survive the round trip");
    assert_eq!(stored.digests.size, PAYLOAD.len() as u64);
    assert_eq!(stored.digests.md5_hex, PAYLOAD_MD5);
    assert_eq!(stored.digests, expected.finish());
}

async fn ranges_are_inclusive_and_clamped<S: BlobStore>(store: &S) {
    let stored = store.put(stream_of(PAYLOAD)).await.expect("put");

    let middle = drain(
        store
            .get(
                &stored.id,
                Some(ByteRange {
                    start: 6,
                    end: Some(10),
                }),
            )
            .await
            .expect("ranged get"),
    )
    .await;
    let open_ended = drain(
        store
            .get(
                &stored.id,
                Some(ByteRange {
                    start: 6,
                    end: None,
                }),
            )
            .await
            .expect("open-ended get"),
    )
    .await;
    let oversized_end = drain(
        store
            .get(
                &stored.id,
                Some(ByteRange {
                    start: 0,
                    end: Some(999),
                }),
            )
            .await
            .expect("clamped get"),
    )
    .await;

    assert_eq!(middle, b"world", "an inclusive range is start..=end");
    assert_eq!(open_ended, b"world", "a missing end means to the end");
    assert_eq!(oversized_end, PAYLOAD, "an oversized end is clamped");
}

async fn out_of_bounds_ranges_are_rejected<S: BlobStore>(store: &S) {
    let stored = store.put(stream_of(PAYLOAD)).await.expect("put");

    let past_the_end = store
        .get(
            &stored.id,
            Some(ByteRange {
                start: 99,
                end: None,
            }),
        )
        .await;
    let inverted = store
        .get(
            &stored.id,
            Some(ByteRange {
                start: 3,
                end: Some(1),
            }),
        )
        .await;

    assert!(
        matches!(past_the_end, Err(Error::InvalidRange)),
        "a range that starts past the payload must be rejected"
    );
    assert!(
        matches!(inverted, Err(Error::InvalidRange)),
        "an end before the start must be rejected"
    );
}

async fn deleting_twice_is_not_an_error<S: BlobStore>(store: &S) {
    let stored = store.put(stream_of(PAYLOAD)).await.expect("put");

    store.delete(&stored.id).await.expect("first delete");
    store.delete(&stored.id).await.expect("second delete");

    assert!(
        store.get(&stored.id, None).await.is_err(),
        "a deleted blob must not be readable"
    );
}

fn bucket(name: &str) -> BucketName {
    BucketName::parse(name).expect("valid bucket name")
}

fn key(name: &str) -> ObjectKey {
    ObjectKey::parse(name).expect("valid key")
}

fn object_meta(owner: &BucketName, name: &ObjectKey) -> NewObject {
    NewObject {
        bucket: owner.clone(),
        key: name.clone(),
        size: PAYLOAD.len() as u64,
        etag: EntityTag::from_md5_hex(PAYLOAD_MD5),
        content_type: Some("text/plain".into()),
        user_metadata: BTreeMap::from([("owner".to_string(), "contract".to_string())]),
        checksum_crc32c: None,
        blob: BlobId::random(),
        modified_at: SystemTime::now(),
    }
}

fn names(page: &ObjectPage) -> Vec<String> {
    page.objects
        .iter()
        .map(|meta| meta.key.to_string())
        .collect()
}

/// Checks every behaviour a [`MetadataStore`] must provide.
///
/// Each case uses its own bucket, so one store instance can run the whole suite.
pub async fn metadata_store_contract<S: MetadataStore>(store: &S) {
    buckets_are_unique_until_deleted(store).await;
    a_bucket_with_objects_cannot_be_deleted(store).await;
    objects_cannot_land_in_a_missing_bucket(store).await;
    deleting_a_named_version_returns_its_record(store).await;
    listing_is_ordered_filtered_and_paginated(store).await;
    listing_scopes_by_bucket(store).await;
    every_put_creates_a_new_version(store).await;
    deleting_without_a_version_creates_a_marker(store).await;
    removing_current_versions_restores_the_previous_ones(store).await;
    removing_an_old_version_keeps_the_current_one(store).await;
    unknown_versions_are_absent_and_change_nothing(store).await;
    deleting_in_a_missing_bucket_is_refused(store).await;
    a_bucket_holding_only_a_marker_cannot_be_deleted(store).await;
    listing_skips_delete_markers_without_false_truncation(store).await;
}

async fn buckets_are_unique_until_deleted<S: MetadataStore>(store: &S) {
    let logs = bucket("contract-buckets");
    store.create_bucket(&logs).await.expect("create");

    let created = store
        .get_bucket(&logs)
        .await
        .expect("get")
        .expect("bucket exists");
    let duplicate = store.create_bucket(&logs).await;

    assert_eq!(created.name, logs);
    assert!(
        matches!(duplicate, Err(Error::BucketAlreadyExists(_))),
        "a duplicate bucket must be rejected"
    );

    store.delete_bucket(&logs).await.expect("delete");

    assert!(store.get_bucket(&logs).await.expect("get").is_none());
}

async fn a_bucket_with_objects_cannot_be_deleted<S: MetadataStore>(store: &S) {
    let owner = bucket("contract-nonempty");
    let member = key("2026/access.log");
    store.create_bucket(&owner).await.expect("create");
    store
        .put_object(&object_meta(&owner, &member))
        .await
        .expect("put object");

    let deletion = store.delete_bucket(&owner).await;

    assert!(
        matches!(deletion, Err(Error::BucketNotEmpty(_))),
        "deleting a bucket with objects must be refused"
    );
    assert!(
        store
            .get_object(&owner, &member, None)
            .await
            .expect("get")
            .is_some(),
        "the refused deletion must not remove the object"
    );
}

async fn objects_cannot_land_in_a_missing_bucket<S: MetadataStore>(store: &S) {
    let ghost = bucket("contract-ghost");
    let member = key("orphan");

    let written = store.put_object(&object_meta(&ghost, &member)).await;

    assert!(
        matches!(written, Err(Error::NoSuchBucket(_))),
        "an object in a missing bucket must be refused"
    );
    assert!(
        store
            .get_object(&ghost, &member, None)
            .await
            .expect("get")
            .is_none(),
        "the refused write must not create an object"
    );
}

async fn deleting_a_named_version_returns_its_record<S: MetadataStore>(store: &S) {
    let owner = bucket("contract-delete");
    let member = key("report.pdf");
    store.create_bucket(&owner).await.expect("create");
    let meta = object_meta(&owner, &member);
    let version = store.put_object(&meta).await.expect("put object");

    let removed = store
        .delete_object(&owner, &member, Some(&version))
        .await
        .expect("delete");
    let again = store
        .delete_object(&owner, &member, Some(&version))
        .await
        .expect("delete again");

    assert_eq!(
        removed,
        DeleteOutcome::VersionRemoved(meta.clone().into_version(version.clone())),
        "the removed record is returned so its blob can be cleaned up"
    );
    assert_eq!(
        again,
        DeleteOutcome::VersionNotFound,
        "removing a missing version reports it and removes nothing"
    );
    assert!(
        store
            .get_object(&owner, &member, None)
            .await
            .expect("get")
            .is_none(),
        "removing the only version removes the key"
    );
    store
        .delete_bucket(&owner)
        .await
        .expect("no version remains, so the bucket can go");
}

async fn listing_is_ordered_filtered_and_paginated<S: MetadataStore>(store: &S) {
    let owner = bucket("contract-listing");
    store.create_bucket(&owner).await.expect("create");
    for name in [
        "a.log",
        "logs/2026-01.log",
        "logs/2026-02.log",
        "logs/2026-03.log",
        "other.txt",
    ] {
        store
            .put_object(&object_meta(&owner, &key(name)))
            .await
            .expect("put object");
    }

    let first = store
        .list_objects(ListQuery {
            bucket: &owner,
            prefix: "logs/",
            start_after: None,
            limit: 2,
        })
        .await
        .expect("first page");
    let second = store
        .list_objects(ListQuery {
            bucket: &owner,
            prefix: "logs/",
            start_after: first.next_after.as_ref(),
            limit: 2,
        })
        .await
        .expect("second page");

    assert_eq!(
        names(&first),
        ["logs/2026-01.log", "logs/2026-02.log"],
        "the prefix filters and the page respects the limit"
    );
    assert_eq!(
        first.next_after.as_ref().map(ToString::to_string),
        Some("logs/2026-02.log".to_string()),
        "the cursor is the last returned key"
    );
    assert_eq!(
        names(&second),
        ["logs/2026-03.log"],
        "the next page continues after the cursor without skipping"
    );
    assert!(second.next_after.is_none(), "the last page has no cursor");
}

async fn listing_scopes_by_bucket<S: MetadataStore>(store: &S) {
    let alpha = bucket("contract-alpha");
    let beta = bucket("contract-beta");
    store.create_bucket(&alpha).await.expect("create alpha");
    store.create_bucket(&beta).await.expect("create beta");
    for (owner, name) in [(&beta, "z"), (&alpha, "y"), (&alpha, "x")] {
        store
            .put_object(&object_meta(owner, &key(name)))
            .await
            .expect("put object");
    }

    let listed = store
        .list_objects(ListQuery {
            bucket: &alpha,
            prefix: "",
            start_after: None,
            limit: 10,
        })
        .await
        .expect("list");

    assert_eq!(
        names(&listed),
        ["x", "y"],
        "listing returns one bucket, in key order"
    );
}

/// Reads one version, panicking when it is absent.
async fn version_of<S: MetadataStore>(
    store: &S,
    owner: &BucketName,
    member: &ObjectKey,
    version: Option<&VersionId>,
) -> ObjectMeta {
    store
        .get_object(owner, member, version)
        .await
        .expect("get")
        .expect("version exists")
}

async fn every_put_creates_a_new_version<S: MetadataStore>(store: &S) {
    let owner = bucket("contract-versions");
    let member = key("notes.txt");
    store.create_bucket(&owner).await.expect("create");
    let written: Vec<NewObject> = (0..3).map(|_| object_meta(&owner, &member)).collect();
    let mut versions = Vec::new();
    for object in &written {
        versions.push(store.put_object(object).await.expect("put"));
    }

    assert!(
        versions[0] != versions[1] && versions[1] != versions[2] && versions[0] != versions[2],
        "every put mints its own version id: {versions:?}"
    );
    assert!(
        versions.windows(2).all(|pair| pair[0] < pair[1]),
        "later versions sort after earlier ones"
    );
    assert_eq!(
        version_of(store, &owner, &member, None).await,
        written[2].clone().into_version(versions[2].clone()),
        "a plain read resolves to the newest version"
    );
    for (object, version) in written.iter().zip(&versions) {
        assert_eq!(
            version_of(store, &owner, &member, Some(version)).await,
            object.clone().into_version(version.clone()),
            "every earlier version stays readable, unchanged"
        );
    }
}

async fn deleting_without_a_version_creates_a_marker<S: MetadataStore>(store: &S) {
    let owner = bucket("contract-marker");
    let member = key("draft.md");
    store.create_bucket(&owner).await.expect("create");
    let object = object_meta(&owner, &member);
    let data = store.put_object(&object).await.expect("put");

    let outcome = store
        .delete_object(&owner, &member, None)
        .await
        .expect("delete");

    let DeleteOutcome::MarkerCreated(marker) = outcome else {
        panic!("a delete without a version creates a marker, got {outcome:?}");
    };
    assert_ne!(marker, data, "the marker is a version of its own");
    let current = version_of(store, &owner, &member, None).await;
    assert!(current.is_delete_marker, "the marker is now current");
    assert_eq!(current.version_id, marker);
    assert_eq!(current.blob, None, "a marker owns no blob");
    assert_eq!(
        version_of(store, &owner, &member, Some(&marker)).await,
        current
    );
    assert_eq!(
        version_of(store, &owner, &member, Some(&data)).await,
        object.into_version(data),
        "the data behind the marker is still readable by version"
    );
    let listed = store
        .list_objects(ListQuery {
            bucket: &owner,
            prefix: "",
            start_after: None,
            limit: 10,
        })
        .await
        .expect("list");
    assert!(listed.objects.is_empty(), "listing hides a marked key");
    assert!(listed.next_after.is_none());
    assert!(
        matches!(
            store.delete_bucket(&owner).await,
            Err(Error::BucketNotEmpty(_))
        ),
        "versions behind a marker keep the bucket non-empty"
    );
}

async fn removing_current_versions_restores_the_previous_ones<S: MetadataStore>(store: &S) {
    let owner = bucket("contract-restore");
    let member = key("state.json");
    store.create_bucket(&owner).await.expect("create");
    let first = store
        .put_object(&object_meta(&owner, &member))
        .await
        .expect("put first");
    let second = store
        .put_object(&object_meta(&owner, &member))
        .await
        .expect("put second");
    let DeleteOutcome::MarkerCreated(marker) = store
        .delete_object(&owner, &member, None)
        .await
        .expect("mark")
    else {
        panic!("expected a marker");
    };

    let unmarked = store
        .delete_object(&owner, &member, Some(&marker))
        .await
        .expect("remove marker");
    let DeleteOutcome::VersionRemoved(removed_marker) = unmarked else {
        panic!("removing the marker removes a version, got {unmarked:?}");
    };
    assert!(removed_marker.is_delete_marker);
    assert_eq!(removed_marker.blob, None, "there is no blob to clean up");
    assert_eq!(
        version_of(store, &owner, &member, None).await.version_id,
        second,
        "removing the marker restores the newest data version"
    );

    store
        .delete_object(&owner, &member, Some(&second))
        .await
        .expect("remove second");
    assert_eq!(
        version_of(store, &owner, &member, None).await.version_id,
        first,
        "removing the current version falls back to the previous one"
    );

    store
        .delete_object(&owner, &member, Some(&first))
        .await
        .expect("remove first");
    assert!(
        store
            .get_object(&owner, &member, None)
            .await
            .expect("get")
            .is_none(),
        "with no version left the key is gone"
    );
    store
        .delete_bucket(&owner)
        .await
        .expect("an emptied bucket can be deleted");
}

async fn removing_an_old_version_keeps_the_current_one<S: MetadataStore>(store: &S) {
    let owner = bucket("contract-prune");
    let member = key("log");
    store.create_bucket(&owner).await.expect("create");
    let old = store
        .put_object(&object_meta(&owner, &member))
        .await
        .expect("put old");
    let new = store
        .put_object(&object_meta(&owner, &member))
        .await
        .expect("put new");

    store
        .delete_object(&owner, &member, Some(&old))
        .await
        .expect("remove old");

    assert_eq!(
        version_of(store, &owner, &member, None).await.version_id,
        new
    );
    assert!(
        store
            .get_object(&owner, &member, Some(&old))
            .await
            .expect("get")
            .is_none(),
        "exactly the named version is gone"
    );
}

async fn unknown_versions_are_absent_and_change_nothing<S: MetadataStore>(store: &S) {
    let owner = bucket("contract-unknown");
    let member = key("kept");
    store.create_bucket(&owner).await.expect("create");
    let kept = store
        .put_object(&object_meta(&owner, &member))
        .await
        .expect("put");
    let unknown = VersionId::generate();

    let read = store
        .get_object(&owner, &member, Some(&unknown))
        .await
        .expect("get");
    let other_key = store
        .get_object(&owner, &key("other"), Some(&kept))
        .await
        .expect("get other key");
    let deleted = store
        .delete_object(&owner, &member, Some(&unknown))
        .await
        .expect("delete");

    assert!(read.is_none(), "an unknown version is not found");
    assert!(
        other_key.is_none(),
        "a version id belongs to its key, not to the bucket"
    );
    assert_eq!(deleted, DeleteOutcome::VersionNotFound);
    assert_eq!(
        version_of(store, &owner, &member, None).await.version_id,
        kept,
        "the existing version is untouched"
    );
}

async fn deleting_in_a_missing_bucket_is_refused<S: MetadataStore>(store: &S) {
    let ghost = bucket("contract-ghost-delete");
    let member = key("anything");

    let marker = store.delete_object(&ghost, &member, None).await;
    let named = store
        .delete_object(&ghost, &member, Some(&VersionId::generate()))
        .await;

    assert!(matches!(marker, Err(Error::NoSuchBucket(_))), "{marker:?}");
    assert!(matches!(named, Err(Error::NoSuchBucket(_))), "{named:?}");
    assert!(
        store
            .get_object(&ghost, &member, None)
            .await
            .expect("get")
            .is_none(),
        "no marker was created"
    );
}

async fn a_bucket_holding_only_a_marker_cannot_be_deleted<S: MetadataStore>(store: &S) {
    let owner = bucket("contract-only-marker");
    let member = key("gone");
    store.create_bucket(&owner).await.expect("create");
    let data = store
        .put_object(&object_meta(&owner, &member))
        .await
        .expect("put");
    let DeleteOutcome::MarkerCreated(marker) = store
        .delete_object(&owner, &member, None)
        .await
        .expect("mark")
    else {
        panic!("expected a marker");
    };
    store
        .delete_object(&owner, &member, Some(&data))
        .await
        .expect("remove data");

    let refused = store.delete_bucket(&owner).await;

    assert!(
        matches!(refused, Err(Error::BucketNotEmpty(_))),
        "a lone delete marker keeps the bucket: {refused:?}"
    );
    store
        .delete_object(&owner, &member, Some(&marker))
        .await
        .expect("remove marker");
    store
        .delete_bucket(&owner)
        .await
        .expect("nothing remains, so the bucket can go");
}

async fn listing_skips_delete_markers_without_false_truncation<S: MetadataStore>(store: &S) {
    let owner = bucket("contract-list-markers");
    store.create_bucket(&owner).await.expect("create");
    for name in ["a", "b", "c", "d"] {
        store
            .put_object(&object_meta(&owner, &key(name)))
            .await
            .expect("put");
    }
    // A second version of `a` must still list once.
    store
        .put_object(&object_meta(&owner, &key("a")))
        .await
        .expect("overwrite");
    for name in ["b", "d"] {
        store
            .delete_object(&owner, &key(name), None)
            .await
            .expect("mark");
    }

    let whole = store
        .list_objects(ListQuery {
            bucket: &owner,
            prefix: "",
            start_after: None,
            limit: 2,
        })
        .await
        .expect("list");
    let first = store
        .list_objects(ListQuery {
            bucket: &owner,
            prefix: "",
            start_after: None,
            limit: 1,
        })
        .await
        .expect("first page");
    let second = store
        .list_objects(ListQuery {
            bucket: &owner,
            prefix: "",
            start_after: first.next_after.as_ref(),
            limit: 1,
        })
        .await
        .expect("second page");

    assert_eq!(names(&whole), ["a", "c"], "one entry per live key");
    assert!(
        whole.next_after.is_none(),
        "a trailing marker is not another page"
    );
    assert_eq!(names(&first), ["a"]);
    assert_eq!(
        first.next_after.as_ref().map(ToString::to_string),
        Some("a".into())
    );
    assert_eq!(names(&second), ["c"], "the cursor skips the marked key");
    assert!(second.next_after.is_none());
}
