//! Contract tests for the storage ports, run against the in-memory adapters.
//!
//! The suite itself lives in [`vnrt_core::contract`] so every backend runs the same
//! assertions; this file only supplies the adapters.

use vnrt_core::contract;
use vnrt_core::memory::{InMemoryBlobs, InMemoryMetadata};

#[tokio::test]
async fn in_memory_blob_store_satisfies_the_contract() {
    contract::blob_store_contract(&InMemoryBlobs::new()).await;
}

#[tokio::test]
async fn in_memory_metadata_store_satisfies_the_contract() {
    contract::metadata_store_contract(&InMemoryMetadata::new()).await;
}

#[tokio::test]
async fn in_memory_metadata_store_keeps_listing_consistent_across_pages() {
    // Guards the cursor rule that the contract suite only samples: walking every
    // page must yield each key exactly once, whatever the page size.
    use vnrt_core::{BucketName, ListQuery, MetadataStore, ObjectKey, ObjectMeta};

    let store = InMemoryMetadata::new();
    let owner = BucketName::parse("paging").expect("valid name");
    store.create_bucket(&owner).await.expect("create");
    for index in 0..25 {
        let name = ObjectKey::parse(format!("item-{index:03}")).expect("valid key");
        store
            .put_object(&ObjectMeta {
                bucket: owner.clone(),
                key: name,
                size: 0,
                etag: vnrt_core::EntityTag::from_md5_hex("d41d8cd98f00b204e9800998ecf8427e"),
                content_type: None,
                user_metadata: Default::default(),
                checksum_crc32c: None,
                blob: vnrt_core::BlobId::random(),
                modified_at: std::time::SystemTime::now(),
            })
            .await
            .expect("put");
    }

    let mut seen = Vec::new();
    let mut cursor: Option<ObjectKey> = None;
    loop {
        let page = store
            .list_objects(ListQuery {
                bucket: &owner,
                prefix: "",
                start_after: cursor.as_ref(),
                limit: 7,
            })
            .await
            .expect("page");
        seen.extend(page.objects.iter().map(|meta| meta.key.to_string()));
        match page.next_after {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }

    assert_eq!(seen.len(), 25, "every key is returned exactly once");
    assert!(
        seen.windows(2).all(|pair| pair[0] < pair[1]),
        "strictly ordered"
    );
}
