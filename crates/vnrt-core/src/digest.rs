//! Content digests computed during the write pass.
//!
//! Writing a blob already streams every byte once, so the digests are computed in
//! that same pass instead of reading the data a second time. Adapters call
//! [`ContentDigests::update`] for each chunk they write, then [`finish`] once.
//!
//! There are three digests because they answer different questions:
//!
//! - **MD5** is what the S3 contract exposes as the `ETag`. Clients compare it, so
//!   it is part of the protocol, not an integrity feature.
//! - **CRC32C** is what we use to detect corruption on read.
//! - **SHA-256** is what a SigV4 client signs as `x-amz-content-sha256`. Computing
//!   it in the same pass lets the HTTP layer reject a body that does not match its
//!   signature without buffering the body or reading it twice.

use md5::{Digest as _, Md5};
use sha2::Sha256;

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
    /// Lowercase hexadecimal SHA-256, compared with a signed
    /// `x-amz-content-sha256`.
    pub sha256_hex: String,
}

/// Incremental digest state for one payload.
#[derive(Debug, Default)]
pub struct ContentDigests {
    size: u64,
    md5: Md5,
    crc32c: u32,
    sha256: Sha256,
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
        self.sha256.update(chunk);
        self
    }

    /// Closes the digest state and reports the results.
    pub fn finish(self) -> Digests {
        Digests {
            size: self.size,
            md5_hex: hex::encode(&self.md5.finalize()),
            crc32c: self.crc32c,
            sha256_hex: hex::encode(&self.sha256.finalize()),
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

    fn sha256_of(chunks: &[&[u8]]) -> String {
        let mut digests = ContentDigests::new();
        for chunk in chunks {
            digests.update(chunk);
        }
        digests.finish().sha256_hex
    }

    /// FIPS 180-2 Appendix B examples, plus the empty message.
    #[test]
    fn computes_sha256_of_the_fips_examples() {
        assert_eq!(
            sha256_of(&[]),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_of(&[b"abc"]),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_of(&[b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"]),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        let thousand = [b'a'; 1000];
        let million: Vec<&[u8]> = std::iter::repeat_n(&thousand[..], 1000).collect();
        assert_eq!(
            sha256_of(&million),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
    }

    #[test]
    fn sha256_does_not_depend_on_chunk_boundaries() {
        let payload: Vec<u8> = (0..=255u8).cycle().take(1000).collect();
        let whole = sha256_of(&[&payload]);
        for split in [1, 55, 56, 63, 64, 65, 127, 128, 999] {
            let (head, tail) = payload.split_at(split);
            assert_eq!(sha256_of(&[head, tail]), whole, "split at {split}");
        }
        let bytes: Vec<&[u8]> = payload.chunks(1).collect();
        assert_eq!(sha256_of(&bytes), whole);
    }
}
