//! Contract tests for the storage ports, run against the in-memory adapters.
//!
//! Every adapter must pass this suite, so the same file will later run against the
//! filesystem and redb backends. That is the payoff of the ports (ADR-0001): the
//! contract is written once, above any particular backend.

use std::collections::BTreeMap;
use std::time::SystemTime;

use bytes::Bytes;
use futures_util::{StreamExt as _, stream};
use vnrt_core::memory::{InMemoryBlobs, InMemoryMetadata};
use vnrt_core::{
    BlobStore, BucketName, ByteRange, ByteStream, ContentDigests, EntityTag, Error, ListQuery,
    MetadataStore, ObjectKey, ObjectMeta,
};

fn bucket(name: &str) -> BucketName {
    BucketName::parse(name).expect("valid bucket name")
}

fn key(name: &str) -> ObjectKey {
    ObjectKey::parse(name).expect("valid key")
}

fn body(payload: &'static [u8]) -> ByteStream {
    Box::pin(stream::once(async move { Ok(Bytes::from_static(payload)) }))
}

async fn drain(mut stream: ByteStream) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(chunk) = stream.next().await {
        out.extend_from_slice(&chunk.expect("body chunk"));
    }
    out
}

fn object_meta(bucket: &BucketName, key: &ObjectKey, blob: vnrt_core::BlobId) -> ObjectMeta {
    ObjectMeta {
        bucket: bucket.clone(),
        key: key.clone(),
        size: 11,
        etag: EntityTag::from_md5_hex("2aae6c35c94fcfb415dbe95f408b9ce91ee846ed"),
        content_type: Some("text/plain".into()),
        user_metadata: BTreeMap::from([("owner".to_string(), "tests".to_string())]),
        checksum_crc32c: None,
        blob,
        modified_at: SystemTime::now(),
    }
}

#[tokio::test]
async fn blob_round_trip_preserves_bytes_and_reports_digests() {
    let blobs = InMemoryBlobs::new();

    let stored = blobs.put(body(b"hello world")).await.expect("put");
    let read_back = drain(blobs.get(&stored.id, None).await.expect("get")).await;

    assert_eq!(read_back, b"hello world");
    assert_eq!(stored.digests.size, 11);
    assert_eq!(stored.digests.md5_hex, "5eb63bbbe01eeed093cb22bb8f5acdc3");
    let mut expected = ContentDigests::new();
    expected.update(b"hello world");
    assert_eq!(stored.digests, expected.finish());
}

#[tokio::test]
async fn byte_ranges_are_inclusive_and_clamped_to_the_payload() {
    let blobs = InMemoryBlobs::new();
    let stored = blobs.put(body(b"hello world")).await.expect("put");

    let middle = drain(
        blobs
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
    let to_the_end = drain(
        blobs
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
    let clamped = drain(
        blobs
            .get(
                &stored.id,
                Some(ByteRange {
                    start: 0,
                    end: Some(999),
                }),
            )
            .await
            .expect("oversized end"),
    )
    .await;

    assert_eq!(middle, b"world");
    assert_eq!(to_the_end, b"world");
    assert_eq!(clamped, b"hello world");
}

#[tokio::test]
async fn out_of_bounds_ranges_are_rejected() {
    let blobs = InMemoryBlobs::new();
    let stored = blobs.put(body(b"hello")).await.expect("put");

    let past_the_end = blobs
        .get(
            &stored.id,
            Some(ByteRange {
                start: 99,
                end: None,
            }),
        )
        .await;
    let inverted = blobs
        .get(
            &stored.id,
            Some(ByteRange {
                start: 3,
                end: Some(1),
            }),
        )
        .await;

    assert!(matches!(past_the_end, Err(Error::InvalidRange)));
    assert!(matches!(inverted, Err(Error::InvalidRange)));
}

#[tokio::test]
async fn deleting_a_missing_blob_is_not_an_error() {
    let blobs = InMemoryBlobs::new();
    let stored = blobs.put(body(b"payload")).await.expect("put");

    blobs.delete(&stored.id).await.expect("first delete");
    blobs.delete(&stored.id).await.expect("second delete");

    assert!(blobs.get(&stored.id, None).await.is_err());
}

#[tokio::test]
async fn buckets_are_unique_and_survive_until_deleted() {
    let metadata = InMemoryMetadata::new();
    let logs = bucket("logs");

    metadata.create_bucket(&logs).await.expect("create");
    let created = metadata
        .get_bucket(&logs)
        .await
        .expect("get")
        .expect("exists");
    let duplicate = metadata.create_bucket(&logs).await;

    assert_eq!(created.name, logs);
    assert!(matches!(duplicate, Err(Error::BucketAlreadyExists(_))));
    assert_eq!(metadata.list_buckets().await.expect("list").len(), 1);

    metadata.delete_bucket(&logs).await.expect("delete");

    assert!(metadata.get_bucket(&logs).await.expect("get").is_none());
    assert!(metadata.list_buckets().await.expect("list").is_empty());
}

#[tokio::test]
async fn a_bucket_with_objects_cannot_be_deleted() {
    let metadata = InMemoryMetadata::new();
    let blobs = InMemoryBlobs::new();
    let logs = bucket("logs");
    let access = key("2026/access.log");

    metadata.create_bucket(&logs).await.expect("create");
    let stored = blobs.put(body(b"hello world")).await.expect("put blob");
    metadata
        .put_object(&object_meta(&logs, &access, stored.id))
        .await
        .expect("put object");

    let deletion = metadata.delete_bucket(&logs).await;

    assert!(matches!(deletion, Err(Error::BucketNotEmpty(_))));
    assert_eq!(
        metadata
            .get_object(&logs, &access)
            .await
            .expect("get")
            .expect("still there")
            .blob,
        stored.id
    );
}

#[tokio::test]
async fn objects_cannot_land_in_a_missing_bucket() {
    let metadata = InMemoryMetadata::new();
    let ghost = bucket("ghost");
    let key_one = key("a");

    let written = metadata
        .put_object(&object_meta(&ghost, &key_one, vnrt_core::BlobId::random()))
        .await;

    assert!(matches!(written, Err(Error::NoSuchBucket(_))));
    assert!(
        metadata
            .get_object(&ghost, &key_one)
            .await
            .expect("get")
            .is_none()
    );
}

#[tokio::test]
async fn deleting_an_object_returns_its_metadata() {
    let metadata = InMemoryMetadata::new();
    let blobs = InMemoryBlobs::new();
    let data = bucket("data");
    let report = key("report.pdf");

    metadata.create_bucket(&data).await.expect("create");
    let stored = blobs.put(body(b"hello world")).await.expect("put blob");
    metadata
        .put_object(&object_meta(&data, &report, stored.id))
        .await
        .expect("put object");

    let removed = metadata
        .delete_object(&data, &report)
        .await
        .expect("delete");
    let again = metadata
        .delete_object(&data, &report)
        .await
        .expect("delete again");

    assert_eq!(removed.expect("metadata returned").blob, stored.id);
    assert!(again.is_none());
}

#[tokio::test]
async fn listing_is_ordered_filtered_and_paginated() {
    let metadata = InMemoryMetadata::new();
    let blobs = InMemoryBlobs::new();
    let data = bucket("data");

    metadata.create_bucket(&data).await.expect("create");
    for name in [
        "a.log",
        "logs/2026-01.log",
        "logs/2026-02.log",
        "logs/2026-03.log",
        "other.txt",
    ] {
        let stored = blobs.put(body(b"hello world")).await.expect("put blob");
        metadata
            .put_object(&object_meta(&data, &key(name), stored.id))
            .await
            .expect("put object");
    }

    let first_page = metadata
        .list_objects(ListQuery {
            bucket: &data,
            prefix: "logs/",
            start_after: None,
            limit: 2,
        })
        .await
        .expect("first page");
    let second_page = metadata
        .list_objects(ListQuery {
            bucket: &data,
            prefix: "logs/",
            start_after: first_page.next_after.as_ref(),
            limit: 2,
        })
        .await
        .expect("second page");

    let names = |page: &vnrt_core::ObjectPage| {
        page.objects
            .iter()
            .map(|meta| meta.key.to_string())
            .collect::<Vec<_>>()
    };

    assert_eq!(names(&first_page), ["logs/2026-01.log", "logs/2026-02.log"]);
    assert_eq!(
        first_page.next_after.as_ref().map(ToString::to_string),
        Some("logs/2026-02.log".into())
    );
    assert_eq!(names(&second_page), ["logs/2026-03.log"]);
    assert!(second_page.next_after.is_none());
}

#[tokio::test]
async fn listing_scopes_and_orders_by_bucket() {
    let metadata = InMemoryMetadata::new();
    let blobs = InMemoryBlobs::new();
    let alpha = bucket("alpha");
    let beta = bucket("beta");

    metadata.create_bucket(&alpha).await.expect("create alpha");
    metadata.create_bucket(&beta).await.expect("create beta");
    for (owner, name) in [(&beta, "z"), (&alpha, "y"), (&alpha, "x")] {
        let stored = blobs.put(body(b"hello world")).await.expect("put blob");
        metadata
            .put_object(&object_meta(owner, &key(name), stored.id))
            .await
            .expect("put object");
    }

    let listed = metadata
        .list_objects(ListQuery {
            bucket: &alpha,
            prefix: "",
            start_after: None,
            limit: 10,
        })
        .await
        .expect("list");

    let names: Vec<_> = listed.objects.iter().map(|m| m.key.to_string()).collect();
    assert_eq!(names, ["x", "y"]);
}
