//! Filesystem backend tests: the shared port contract plus the durability rules
//! that only this adapter can be held to (ADR-0003).

use std::fs;

use bytes::Bytes;
use futures_util::stream;
use tempfile::TempDir;
use vnrt_blob::LocalBlobs;
use vnrt_core::contract;
use vnrt_core::store::ByteStream;
use vnrt_core::{BlobStore, Error};

async fn open_temp() -> (TempDir, LocalBlobs) {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = LocalBlobs::open(dir.path()).await.expect("open store");
    (dir, store)
}

fn body(payload: &'static [u8]) -> ByteStream {
    Box::pin(stream::once(async move { Ok(Bytes::from_static(payload)) }))
}

async fn drain(mut stream: ByteStream) -> Vec<u8> {
    use futures_util::StreamExt as _;

    let mut out = Vec::new();
    while let Some(chunk) = stream.next().await {
        out.extend_from_slice(&chunk.expect("body chunk"));
    }
    out
}

fn files_in(dir: &std::path::Path) -> usize {
    fs::read_dir(dir)
        .map(|entries| entries.count())
        .unwrap_or(0)
}

#[tokio::test]
async fn local_filesystem_satisfies_the_blob_contract() {
    let (_dir, store) = open_temp().await;

    contract::blob_store_contract(&store).await;
}

#[tokio::test]
async fn a_committed_blob_survives_reopening_the_store() {
    let (dir, store) = open_temp().await;
    let stored = store.put(body(b"hello world")).await.expect("put");

    drop(store);
    let reopened = LocalBlobs::open(dir.path()).await.expect("reopen");
    let read_back = drain(reopened.get(&stored.id, None).await.expect("get")).await;

    assert_eq!(read_back, b"hello world");
    assert_eq!(
        files_in(reopened.tmp_dir()),
        0,
        "a committed write leaves nothing in tmp"
    );
}

#[tokio::test]
async fn blobs_are_sharded_two_levels_deep() {
    let (dir, store) = open_temp().await;
    let stored = store.put(body(b"payload")).await.expect("put");
    let name = stored.id.to_string();

    let expected = dir
        .path()
        .join("blobs")
        .join(&name[..2])
        .join(&name[2..4])
        .join(&name);

    assert_eq!(store.blob_path(&stored.id), expected);
    assert!(expected.is_file(), "the blob sits at its sharded path");
}

#[tokio::test]
async fn a_failed_upload_leaves_no_blob_and_no_partial_file() {
    let (_dir, store) = open_temp().await;
    let broken: ByteStream = Box::pin(stream::iter(vec![
        Ok(Bytes::from_static(b"half of the body")),
        Err(Error::Blob("connection dropped".into())),
    ]));

    let result = store.put(broken).await;

    assert!(result.is_err(), "a broken body cannot produce a blob");
    assert_eq!(
        files_in(store.tmp_dir()),
        0,
        "the partial file is removed, not left for the next restart"
    );
    assert_eq!(
        files_in(store.blobs_dir()),
        0,
        "nothing uncommitted is published under blobs"
    );
}

#[tokio::test]
async fn opening_the_store_sweeps_partial_writes_from_a_previous_run() {
    let dir = tempfile::tempdir().expect("temp dir");
    let tmp = dir.path().join("tmp");
    fs::create_dir_all(&tmp).expect("create tmp");
    let leftover = tmp.join("00000000000000000000000000000000.part");
    fs::write(&leftover, b"crashed write").expect("write leftover");
    // A file we did not create must be left alone.
    let foreign = tmp.join("notes.txt");
    fs::write(&foreign, b"keep me").expect("write foreign file");

    let store = LocalBlobs::open(dir.path()).await.expect("open store");

    assert!(
        !leftover.exists(),
        "partial writes are discarded on startup"
    );
    assert!(foreign.exists(), "unrelated files are not touched");
    assert_eq!(files_in(store.tmp_dir()), 1);
}

#[tokio::test]
async fn a_multi_chunk_stream_is_written_and_hashed_in_one_pass() {
    let (_dir, store) = open_temp().await;
    let chunks: Vec<Result<Bytes, Error>> = (0..256)
        .map(|_| Ok(Bytes::from_static(b"0123456789abcdef")))
        .collect();
    let stream: ByteStream = Box::pin(stream::iter(chunks));

    let stored = store.put(stream).await.expect("put");
    let read_back = drain(store.get(&stored.id, None).await.expect("get")).await;

    assert_eq!(read_back.len(), 256 * 16, "every chunk is written");
    assert_eq!(stored.digests.size, 256 * 16, "the digest sees every chunk");
}
