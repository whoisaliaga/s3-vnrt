//! Content digests computed during the write pass.
//!
//! Writing a blob already streams every byte once, so the digests are computed in
//! that same pass instead of reading the data a second time. Adapters call
//! [`ContentDigests::update`] for each chunk they write, then [`finish`] once.
//!
//! There are two digests because they answer different questions:
//!
//! - **MD5** is what the S3 contract exposes as the `ETag`. Clients compare it, so
//!   it is part of the protocol, not an integrity feature.
//! - **CRC32C** is what we use to detect corruption on read.

use md5::{Digest as _, Md5};

use crate::hex;

/// Digests of a fully written payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Digests {
    /// Number of bytes hashed.
    pub size: u64,
    /// Lowercase hexadecimal MD5, used as the `ETag`.
    pub md5_hex: String,
    /// CRC32C of the payload, used for integrity checks.
    pub crc32c: u32,
}

/// Incremental digest state for one payload.
#[derive(Debug, Default)]
pub struct ContentDigests {
    size: u64,
    md5: Md5,
    crc32c: u32,
}

impl ContentDigests {
    /// Starts a new digest state.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds one chunk to every digest.
    pub fn update(&mut self, chunk: &[u8]) -> &mut Self {
        self.size += chunk.len() as u64;
        self.md5.update(chunk);
        self.crc32c = crc32c::crc32c_append(self.crc32c, chunk);
        self
    }

    /// Closes the digest state and reports the results.
    pub fn finish(self) -> Digests {
        Digests {
            size: self.size,
            md5_hex: hex::encode(&self.md5.finalize()),
            crc32c: self.crc32c,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HELLO_WORLD: &[u8] = b"hello world";

    #[test]
    fn computes_md5_of_the_payload() {
        let mut digests = ContentDigests::new();
        digests.update(HELLO_WORLD);

        let finished = digests.finish();

        assert_eq!(finished.md5_hex, "5eb63bbbe01eeed093cb22bb8f5acdc3");
        assert_eq!(finished.size, 11);
    }

    #[test]
    fn splitting_a_payload_into_chunks_gives_the_same_digests() {
        let mut whole = ContentDigests::new();
        whole.update(HELLO_WORLD);
        let whole = whole.finish();

        let mut split = ContentDigests::new();
        split.update(b"hello");
        split.update(b" ");
        split.update(b"world");
        let split = split.finish();

        assert_eq!(whole, split);
    }

    #[test]
    fn empty_payload_has_the_empty_md5() {
        let finished = ContentDigests::new().finish();

        assert_eq!(finished.md5_hex, "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(finished.size, 0);
    }
}
