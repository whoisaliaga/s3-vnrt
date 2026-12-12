//! [`BlobStore`] adapter backed by the local filesystem.
//!
//! The durability contract of ADR-0003 lives here: a blob is written to `tmp/`,
//! `fsync`ed, renamed into `blobs/`, and the directory that now holds it is
//! `fsync`ed as well. Only then does `put` return, so a `200 OK` sent afterwards
//! cannot lie about data that is still in a page cache.
//!
//! Layout under the configured root:
//!
//! ```text
//! root/tmp/<hex>.part        in-flight writes, swept on startup
//! root/blobs/ab/cd/<hex>     committed blobs, two sharding levels
//! ```
//!
//! Two levels keep any single directory small even with millions of blobs, which
//! matters more on the ext4-over-Ceph volumes we target than on a local NVMe.

use std::io;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use futures_util::StreamExt as _;
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _, AsyncWriteExt as _};
use tokio_util::io::ReaderStream;
use vnrt_core::ContentDigests;
use vnrt_core::error::{Error, Result};
use vnrt_core::model::BlobId;
use vnrt_core::store::{BlobRef, BlobStore, ByteRange, ByteStream};

/// Suffix of a file that is still being written.
const PARTIAL_SUFFIX: &str = "part";

/// A [`BlobStore`] on the local filesystem.
#[derive(Debug, Clone)]
pub struct LocalBlobs {
    tmp_dir: PathBuf,
    blobs_dir: PathBuf,
}

impl LocalBlobs {
    /// Opens (or creates) a blob store rooted at `root`.
    ///
    /// Any partial file left behind by a previous run is removed: an interrupted
    /// write has no metadata pointing at it, so it can only be garbage.
    pub async fn open(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref();
        let tmp_dir = root.join("tmp");
        let blobs_dir = root.join("blobs");

        for dir in [root, tmp_dir.as_path(), blobs_dir.as_path()] {
            tokio::fs::create_dir_all(dir).await.map_err(io_failure)?;
        }

        let store = Self { tmp_dir, blobs_dir };
        store.sweep_partial_writes().await?;
        Ok(store)
    }

    /// Directory holding in-flight writes.
    pub fn tmp_dir(&self) -> &Path {
        &self.tmp_dir
    }

    /// Directory holding committed blobs.
    pub fn blobs_dir(&self) -> &Path {
        &self.blobs_dir
    }

    /// Path a blob lives at, with its two sharding levels.
    pub fn blob_path(&self, id: &BlobId) -> PathBuf {
        let name = id.to_string();
        self.blobs_dir
            .join(&name[..2])
            .join(&name[2..4])
            .join(&name)
    }

    /// Removes partial files a previous process could not finish.
    async fn sweep_partial_writes(&self) -> Result<usize> {
        let mut removed = 0;
        let mut entries = tokio::fs::read_dir(&self.tmp_dir)
            .await
            .map_err(io_failure)?;

        while let Some(entry) = entries.next_entry().await.map_err(io_failure)? {
            let path = entry.path();
            let is_partial = path.extension().and_then(|ext| ext.to_str()) == Some(PARTIAL_SUFFIX);
            if is_partial && tokio::fs::remove_file(&path).await.is_ok() {
                removed += 1;
            }
        }

        if removed > 0 {
            tracing::debug!(removed, "discarded partial writes left by a previous run");
        }
        Ok(removed)
    }

    /// Creates the sharding directories for `id`, making each new entry durable.
    async fn ensure_shard_dirs(&self, id: &BlobId) -> Result<()> {
        let name = id.to_string();
        let first = self.blobs_dir.join(&name[..2]);
        let second = first.join(&name[2..4]);

        ensure_dir_durable(&first).await?;
        ensure_dir_durable(&second).await?;
        Ok(())
    }
}

#[async_trait]
impl BlobStore for LocalBlobs {
    async fn put(&self, mut body: ByteStream) -> Result<BlobRef> {
        let id = BlobId::random();
        let temp_path = self.tmp_dir.join(format!("{id}.{PARTIAL_SUFFIX}"));
        let destination = self.blob_path(&id);

        // If anything fails below, including a dropped future, the partial file is
        // removed by the guard instead of lingering until the next restart.
        let mut pending = PartialWrite::new(temp_path.clone());

        let mut file = tokio::fs::File::create(&temp_path)
            .await
            .map_err(io_failure)?;
        let mut digests = ContentDigests::new();

        while let Some(chunk) = body.next().await {
            // A transport error aborts the whole write: there is no partial object.
            let chunk = chunk?;
            digests.update(&chunk);
            file.write_all(&chunk).await.map_err(io_failure)?;
        }

        // The durability step of ADR-0003: bytes reach the disk before anything can
        // point at them.
        file.sync_all().await.map_err(io_failure)?;
        drop(file);

        let digests = digests.finish();
        self.ensure_shard_dirs(&id).await?;

        // `rename` inside one filesystem is atomic: readers see either no file or
        // the complete file, never a half-written one.
        tokio::fs::rename(&temp_path, &destination)
            .await
            .map_err(io_failure)?;
        pending.commit();

        // The new directory entry is only durable once its directory is synced.
        if let Some(parent) = destination.parent() {
            sync_dir(parent).await?;
        }

        Ok(BlobRef { id, digests })
    }

    async fn get(&self, id: &BlobId, range: Option<ByteRange>) -> Result<ByteStream> {
        let path = self.blob_path(id);
        let mut file = tokio::fs::File::open(&path).await.map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                missing_blob(id)
            } else {
                io_failure(error)
            }
        })?;

        let len = file.metadata().await.map_err(io_failure)?.len();

        let reader = match range {
            None => file.take(len),
            Some(range) => {
                let (start, end) = range.resolve(len)?;
                file.seek(io::SeekFrom::Start(start))
                    .await
                    .map_err(io_failure)?;
                file.take(end - start + 1)
            }
        };

        Ok(Box::pin(
            ReaderStream::new(reader).map(|chunk| chunk.map_err(io_failure)),
        ))
    }

    async fn delete(&self, id: &BlobId) -> Result<()> {
        match tokio::fs::remove_file(self.blob_path(id)).await {
            Ok(()) => Ok(()),
            // Deleting twice must be safe so cleanup can be retried.
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(io_failure(error)),
        }
    }
}

/// Removes the temporary file unless the write completed.
struct PartialWrite {
    path: PathBuf,
    committed: bool,
}

impl PartialWrite {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            committed: false,
        }
    }

    fn commit(&mut self) {
        self.committed = true;
    }
}

impl Drop for PartialWrite {
    fn drop(&mut self) {
        if !self.committed {
            // `Drop` cannot await, so this is best effort; the startup sweep catches
            // whatever a failure here leaves behind.
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn io_failure(error: io::Error) -> Error {
    Error::Blob(error.to_string())
}

fn missing_blob(id: &BlobId) -> Error {
    Error::Blob(format!("blob does not exist: {id}"))
}

/// Flushes a directory entry to disk.
///
/// Syncing the file alone is not enough: the file's *name* lives in its directory,
/// and a crash can lose the name while the data survives.
async fn sync_dir(path: &Path) -> Result<()> {
    let dir = tokio::fs::File::open(path).await.map_err(io_failure)?;
    dir.sync_all().await.map_err(io_failure)
}

/// Creates `path` if needed, syncing its parent so the new entry survives a crash.
async fn ensure_dir_durable(path: &Path) -> Result<()> {
    match tokio::fs::create_dir(path).await {
        Ok(()) => match path.parent() {
            Some(parent) => sync_dir(parent).await,
            None => Ok(()),
        },
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(io_failure(error)),
    }
}
