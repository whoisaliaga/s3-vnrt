//! Validated value types of the domain.
//!
//! Every type here is constructed through a validating constructor such as
//! [`BucketName::parse`]. Once a value exists, the rest of the program may trust
//! it: validation happens at the boundary, exactly once.
//!
//! `Serialize` and `Deserialize` are derived for storage. `Deserialize` builds the
//! inner field directly and therefore skips validation; that is acceptable because
//! only our own adapters write these values, into storage that only we control.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::hex;

/// Shortest allowed bucket name, in bytes.
const MIN_BUCKET_NAME_LEN: usize = 3;
/// Longest allowed bucket name, in bytes.
const MAX_BUCKET_NAME_LEN: usize = 63;
/// Longest allowed object key, in bytes, matching the S3 limit.
const MAX_KEY_LEN: usize = 1024;

/// A validated bucket name.
///
/// Rules, matching the S3 subset we support: 3 to 63 bytes, lowercase ASCII
/// letters, digits, hyphens and dots, starting and ending with a letter or digit,
/// without consecutive dots, and not formatted like an IP address (virtual-host
/// addressing would be ambiguous).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct BucketName(String);

impl BucketName {
    /// Validates `raw` and builds a bucket name.
    pub fn parse(raw: impl Into<String>) -> Result<Self> {
        let raw = raw.into();
        let len = raw.len();

        if !(MIN_BUCKET_NAME_LEN..=MAX_BUCKET_NAME_LEN).contains(&len) {
            return Err(Error::InvalidBucketName(format!(
                "length must be {MIN_BUCKET_NAME_LEN}..={MAX_BUCKET_NAME_LEN} bytes, got {len}"
            )));
        }

        let bytes = raw.as_bytes();
        let is_edge = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
        if !is_edge(bytes[0]) || !is_edge(bytes[len - 1]) {
            return Err(Error::InvalidBucketName(
                "must start and end with a lowercase letter or a digit".into(),
            ));
        }

        let mut previous_was_dot = false;
        for &byte in bytes {
            match byte {
                b'a'..=b'z' | b'0'..=b'9' | b'-' => previous_was_dot = false,
                b'.' if previous_was_dot => {
                    return Err(Error::InvalidBucketName("must not contain '..'".into()));
                }
                b'.' => previous_was_dot = true,
                _ => {
                    return Err(Error::InvalidBucketName(format!(
                        "contains a forbidden byte: {byte:#04x}"
                    )));
                }
            }
        }

        let looks_like_ip = raw
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()));
        if looks_like_ip {
            return Err(Error::InvalidBucketName(
                "must not be formatted as an IP address".into(),
            ));
        }

        Ok(Self(raw))
    }
}

impl BucketName {
    /// Borrows the name as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for BucketName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl AsRef<str> for BucketName {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// A validated object key.
///
/// A key is an opaque identifier, not a filesystem path: keys are stored as
/// metadata and point at blobs by id, so values such as `../etc/passwd` are inert
/// and never resolved against the filesystem.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ObjectKey(String);

impl ObjectKey {
    /// Validates `raw` and builds an object key.
    pub fn parse(raw: impl Into<String>) -> Result<Self> {
        let raw = raw.into();

        if raw.is_empty() {
            return Err(Error::InvalidObjectKey("must not be empty".into()));
        }
        if raw.len() > MAX_KEY_LEN {
            return Err(Error::InvalidObjectKey(format!(
                "length must be at most {MAX_KEY_LEN} bytes, got {}",
                raw.len()
            )));
        }
        if raw.as_bytes().contains(&0) {
            return Err(Error::InvalidObjectKey("must not contain NUL".into()));
        }

        Ok(Self(raw))
    }
}

impl ObjectKey {
    /// Borrows the key as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ObjectKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Entity tag of an object, as defined by the S3 contract.
///
/// For a simple `PUT` this is the MD5 of the body. Multipart uploads use a
/// different formula and are handled in phase 1d.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct EntityTag(String);

impl EntityTag {
    /// Builds a tag from an already lowercase hexadecimal MD5 digest.
    pub fn from_md5_hex(hex_digest: impl Into<String>) -> Self {
        Self(hex_digest.into())
    }

    /// Borrows the tag body, without quotes.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Renders the tag as HTTP does: between double quotes.
impl fmt::Display for EntityTag {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "\"{}\"", self.0)
    }
}

/// Identity of a blob: the bytes of one object version.
///
/// The id is opaque to the domain. Adapters generate it; nothing outside storage
/// may depend on its internal layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct BlobId([u8; 16]);

impl BlobId {
    /// Builds an id from raw bytes.
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    /// Builds a fresh random id.
    pub fn random() -> Self {
        Self(*uuid::Uuid::new_v4().as_bytes())
    }

    /// Borrows the raw bytes.
    pub const fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    /// Parses a 32-character lowercase hexadecimal id.
    pub fn parse_hex(input: &str) -> Result<Self> {
        hex::decode_16(input)
            .map(Self)
            .ok_or_else(|| Error::Blob(format!("malformed blob id: {input}")))
    }
}

impl fmt::Display for BlobId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&hex::encode(&self.0))
    }
}

/// Text of the reserved version id that objects stored before versioning
/// (ADR-0008) were adopted under, as S3 reports unversioned objects.
const NULL_VERSION: &str = "null";

/// Hexadecimal digits of the time prefix of a minted version id.
const VERSION_TIME_DIGITS: usize = 16;
/// Hexadecimal digits of the random suffix of a minted version id.
const VERSION_RANDOM_DIGITS: usize = 8;
/// Length of a minted version id.
const VERSION_LEN: usize = VERSION_TIME_DIGITS + VERSION_RANDOM_DIGITS;

/// Last time prefix handed out, so minted ids strictly increase within a
/// process even when the clock stands still or steps back.
static LAST_VERSION_MICROS: AtomicU64 = AtomicU64::new(0);

/// Identity of one version of an object (ADR-0008).
///
/// Version ids are minted by the server, never supplied by clients, and are
/// opaque to them. A minted id is 24 lowercase hexadecimal characters: 16 for
/// the microseconds since the Unix epoch, strictly increasing within a
/// process, then 8 random ones. Minted ids therefore sort by age, byte-wise.
///
/// The one other valid id is the reserved `null`, adopted by every object stored
/// before versioning existed. It is older than every minted id: [`Ord`] puts it
/// first, although it sorts last byte-wise.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct VersionId(String);

impl VersionId {
    /// Mints a fresh version id, newer than every id minted before it by this
    /// process.
    pub fn generate() -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| {
                u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX)
            });
        let mut previous = LAST_VERSION_MICROS.load(AtomicOrdering::Relaxed);
        let micros = loop {
            let next = now.max(previous.saturating_add(1));
            match LAST_VERSION_MICROS.compare_exchange_weak(
                previous,
                next,
                AtomicOrdering::Relaxed,
                AtomicOrdering::Relaxed,
            ) {
                Ok(_) => break next,
                Err(actual) => previous = actual,
            }
        };
        let random = uuid::Uuid::new_v4().as_bytes()[..4]
            .iter()
            .fold(0u32, |acc, byte| (acc << 8) | u32::from(*byte));
        Self(format!("{micros:016x}{random:08x}"))
    }

    /// The reserved id of objects stored before versioning.
    pub fn null() -> Self {
        Self(NULL_VERSION.to_owned())
    }

    /// Validates a version id received from a client.
    ///
    /// Only `null` and the shape [`VersionId::generate`] mints are accepted, so
    /// a malformed id is refused before it reaches storage.
    pub fn parse(raw: impl Into<String>) -> Result<Self> {
        let raw = raw.into();
        let minted = raw.len() == VERSION_LEN
            && raw
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
        if raw == NULL_VERSION || minted {
            Ok(Self(raw))
        } else {
            Err(Error::InvalidVersionId(raw))
        }
    }

    /// Whether this is the reserved id of objects stored before versioning.
    pub fn is_null(&self) -> bool {
        self.0 == NULL_VERSION
    }

    /// Borrows the id as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Ord for VersionId {
    /// Orders by age: `null` first, then minted ids by their time prefix.
    fn cmp(&self, other: &Self) -> Ordering {
        match (self.is_null(), other.is_null()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (false, false) => self.0.cmp(&other.0),
        }
    }
}

impl PartialOrd for VersionId {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for VersionId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// A bucket and when it was created.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BucketInfo {
    /// Name of the bucket.
    pub name: BucketName,
    /// Creation time, as reported by `ListBuckets`.
    pub created_at: SystemTime,
}

/// An object about to be stored: everything a `PUT` knows before the metadata
/// store assigns it a [`VersionId`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewObject {
    /// Bucket that owns the object.
    pub bucket: BucketName,
    /// Key inside the bucket.
    pub key: ObjectKey,
    /// Size of the blob in bytes.
    pub size: u64,
    /// Entity tag reported to clients.
    pub etag: EntityTag,
    /// Value of `Content-Type`, when the client sent one.
    pub content_type: Option<String>,
    /// Client-supplied metadata, that is, the `x-amz-meta-*` headers.
    pub user_metadata: BTreeMap<String, String>,
    /// Base64 CRC32C of the body, when the client supplied or required one.
    pub checksum_crc32c: Option<String>,
    /// Blob holding the bytes, already durable (ADR-0003).
    pub blob: BlobId,
    /// Last modification time, as reported by `Last-Modified`.
    pub modified_at: SystemTime,
}

impl NewObject {
    /// The version record this object becomes under `version_id`.
    pub fn into_version(self, version_id: VersionId) -> ObjectMeta {
        ObjectMeta {
            bucket: self.bucket,
            key: self.key,
            version_id,
            is_delete_marker: false,
            size: self.size,
            etag: self.etag,
            content_type: self.content_type,
            user_metadata: self.user_metadata,
            checksum_crc32c: self.checksum_crc32c,
            blob: Some(self.blob),
            modified_at: self.modified_at,
        }
    }
}

/// One version of an object: everything the service knows about it beyond its
/// bytes.
///
/// A version is either data, owning exactly one blob, or a delete marker
/// (ADR-0008 §3), which owns no blob, has size 0 and an empty entity tag, and
/// makes a plain read of its key answer `404`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectMeta {
    /// Bucket that owns the object.
    pub bucket: BucketName,
    /// Key inside the bucket.
    pub key: ObjectKey,
    /// Identity of this version.
    pub version_id: VersionId,
    /// Whether this version is a delete marker rather than data.
    pub is_delete_marker: bool,
    /// Size of the blob in bytes.
    pub size: u64,
    /// Entity tag reported to clients.
    pub etag: EntityTag,
    /// Value of `Content-Type`, when the client sent one.
    pub content_type: Option<String>,
    /// Client-supplied metadata, that is, the `x-amz-meta-*` headers.
    pub user_metadata: BTreeMap<String, String>,
    /// Base64 CRC32C of the body, when the client supplied or required one.
    pub checksum_crc32c: Option<String>,
    /// Blob holding the bytes; `None` exactly for a delete marker.
    pub blob: Option<BlobId>,
    /// Last modification time, as reported by `Last-Modified`.
    pub modified_at: SystemTime,
}

impl ObjectMeta {
    /// A delete marker for `key`, created at `modified_at`.
    pub fn delete_marker(
        bucket: BucketName,
        key: ObjectKey,
        version_id: VersionId,
        modified_at: SystemTime,
    ) -> Self {
        Self {
            bucket,
            key,
            version_id,
            is_delete_marker: true,
            size: 0,
            etag: EntityTag::from_md5_hex(String::new()),
            content_type: None,
            user_metadata: BTreeMap::new(),
            checksum_crc32c: None,
            blob: None,
            modified_at,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_valid_bucket_names() {
        for name in [
            "abc",
            "my-bucket",
            "logs.2026",
            "a1.b2.c3",
            "x".repeat(63).as_str(),
        ] {
            assert!(
                BucketName::parse(name).is_ok(),
                "expected {name} to be valid"
            );
        }
    }

    #[test]
    fn rejects_invalid_bucket_names() {
        for name in [
            "",             // empty
            "ab",           // too short
            "My-Bucket",    // uppercase
            "-bucket",      // leading hyphen
            "bucket-",      // trailing hyphen
            "buck et",      // space
            "bucket..name", // consecutive dots
            "192.168.0.1",  // looks like an IP
            "bucket_name",  // underscore
        ] {
            assert!(
                BucketName::parse(name).is_err(),
                "expected {name} to be rejected"
            );
        }
        assert!(BucketName::parse("x".repeat(64)).is_err(), "too long");
    }

    #[test]
    fn rejects_invalid_object_keys() {
        assert!(ObjectKey::parse("").is_err());
        assert!(ObjectKey::parse("a".repeat(1025)).is_err());
        assert!(ObjectKey::parse("a\0b").is_err());
    }

    #[test]
    fn object_keys_may_look_like_paths() {
        // Keys are identifiers, never filesystem paths.
        let key = ObjectKey::parse("../../etc/passwd").expect("valid key");

        assert_eq!(key.as_str(), "../../etc/passwd");
    }

    #[test]
    fn renders_entity_tag_quoted() {
        let tag = EntityTag::from_md5_hex("5eb63bbbe01eeed093cb22bb8f5acdc3");

        assert_eq!(tag.to_string(), "\"5eb63bbbe01eeed093cb22bb8f5acdc3\"");
    }

    #[test]
    fn minted_version_ids_are_distinct_valid_and_increasing() {
        let ids: Vec<VersionId> = (0..64).map(|_| VersionId::generate()).collect();

        for pair in ids.windows(2) {
            assert!(pair[0] < pair[1], "{} < {}", pair[0], pair[1]);
            assert!(
                pair[0].as_str() < pair[1].as_str(),
                "byte order is age order"
            );
        }
        for id in &ids {
            assert_eq!(VersionId::parse(id.as_str()).expect("round trip"), *id);
            assert!(!id.is_null());
        }
    }

    #[test]
    fn null_version_is_the_oldest() {
        let null = VersionId::parse("null").expect("reserved id");

        assert!(null.is_null());
        assert_eq!(null, VersionId::null());
        assert!(null < VersionId::generate());
    }

    #[test]
    fn rejects_malformed_version_ids() {
        for raw in [
            "",
            "NULL",
            "abc",
            "0123456789abcdef0123456g",
            "0123456789ABCDEF01234567",
            "0123456789abcdef012345678",
        ] {
            assert!(
                matches!(VersionId::parse(raw), Err(Error::InvalidVersionId(_))),
                "expected {raw:?} to be rejected"
            );
        }
    }

    #[test]
    fn blob_id_round_trips_through_hex() {
        let id = BlobId::random();
        let parsed = BlobId::parse_hex(&id.to_string()).expect("round trip");

        assert_eq!(parsed, id);
        assert!(BlobId::parse_hex("not-a-hex-id").is_err());
    }
}
