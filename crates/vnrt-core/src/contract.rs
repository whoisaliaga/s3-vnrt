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
use crate::model::{BlobId, BucketName, EntityTag, ObjectKey, ObjectMeta};
use crate::store::{BlobStore, ByteRange, ByteStream, ListQuery, MetadataStore, ObjectPage};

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

fn object_meta(owner: &BucketName, name: &ObjectKey) -> ObjectMeta {
    ObjectMeta {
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
    deleting_an_object_returns_its_metadata(store).await;
    listing_is_ordered_filtered_and_paginated(store).await;
    listing_scopes_by_bucket(store).await;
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
            .get_object(&owner, &member)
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
            .get_object(&ghost, &member)
            .await
            .expect("get")
            .is_none(),
        "the refused write must not create an object"
    );
}

async fn deleting_an_object_returns_its_metadata<S: MetadataStore>(store: &S) {
    let owner = bucket("contract-delete");
    let member = key("report.pdf");
    store.create_bucket(&owner).await.expect("create");
    let meta = object_meta(&owner, &member);
    store.put_object(&meta).await.expect("put object");

    let removed = store.delete_object(&owner, &member).await.expect("delete");
    let again = store
        .delete_object(&owner, &member)
        .await
        .expect("delete again");

    assert_eq!(
        removed.expect("metadata returned").blob,
        meta.blob,
        "the removed metadata is returned so its blob can be cleaned up"
    );
    assert!(again.is_none(), "deleting a missing object returns nothing");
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
