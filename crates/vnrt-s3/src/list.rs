//! Listings: `ListBuckets` and `ListObjectsV2`.
//!
//! This module parses the `ListObjectsV2` query once, at the boundary, mints and
//! reads continuation tokens, and writes both result documents. Walking the
//! index page by page and rolling keys up into common prefixes is the HTTP
//! layer's job; it hands the finished page to [`list_objects_v2_xml`].
//!
//! A continuation token is the base64url (no padding) of the last raw key the
//! scan consumed. Resuming is strictly after that key.

use std::fmt::Write as _;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use percent_encoding::percent_decode_str;
use vnrt_core::{BucketInfo, ObjectKey, ObjectMeta};

use crate::S3Error;
use crate::xml::{DECLARATION, S3_NAMESPACE, escape, iso8601};

/// `max-keys` when the client sends none, and the largest page S3 returns.
pub const MAX_KEYS_LIMIT: usize = 1000;

/// Owner reported by `ListBuckets`. There are no accounts yet.
pub const OWNER: &str = "vnrt";

/// Storage class reported for every object.
pub const STORAGE_CLASS: &str = "STANDARD";

/// A parsed `GET /{bucket}?list-type=2` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListObjectsV2Request {
    /// Only keys starting with this prefix; empty means the whole bucket.
    pub prefix: String,
    /// Rolls keys up into common prefixes; `None` when absent or empty.
    pub delimiter: Option<String>,
    /// Entries (contents plus common prefixes) to return, at most 1000.
    pub max_keys: usize,
    /// The `continuation-token` as sent, echoed in the response.
    pub continuation_token: Option<String>,
    /// The `start-after` as sent, echoed in the response.
    pub start_after: Option<String>,
    /// Where the scan resumes, exclusive: the decoded token, else `start-after`.
    pub cursor: Option<ObjectKey>,
}

impl ListObjectsV2Request {
    /// Parses the query string of a `ListObjectsV2` request.
    ///
    /// Fails with `501 NotImplemented` when `list-type` is not `2` or when
    /// `encoding-type` or `fetch-owner` is present, and with
    /// `400 InvalidArgument` for a malformed `max-keys`, `start-after`, or
    /// continuation token. Parameters this service ignores are ignored.
    pub fn parse(query: Option<&str>) -> Result<Self, S3Error> {
        let mut list_type = None;
        let mut prefix = None;
        let mut delimiter = None;
        let mut max_keys = None;
        let mut continuation_token = None;
        let mut start_after = None;

        for pair in query.unwrap_or_default().split('&') {
            if pair.is_empty() {
                continue;
            }
            let (raw_name, raw_value) = pair.split_once('=').unwrap_or((pair, ""));
            let name = decode_query_component(raw_name)?;
            let slot = match name.as_str() {
                "list-type" => &mut list_type,
                "prefix" => &mut prefix,
                "delimiter" => &mut delimiter,
                "max-keys" => &mut max_keys,
                "continuation-token" => &mut continuation_token,
                "start-after" => &mut start_after,
                "encoding-type" | "fetch-owner" => return Err(S3Error::not_implemented()),
                _ => continue,
            };
            // The first occurrence of a parameter wins.
            if slot.is_none() {
                *slot = Some(decode_query_component(raw_value)?);
            }
        }

        if list_type.as_deref() != Some("2") {
            return Err(S3Error::not_implemented());
        }

        let max_keys = max_keys
            .as_deref()
            .map(parse_max_keys)
            .transpose()?
            .unwrap_or(MAX_KEYS_LIMIT);

        let cursor = match (&continuation_token, &start_after) {
            (Some(token), _) => Some(decode_continuation_token(token)?),
            (None, Some(after)) if !after.is_empty() => Some(
                ObjectKey::parse(after.as_str())
                    .map_err(|_| S3Error::invalid_argument("The start-after key is not valid."))?,
            ),
            (None, _) => None,
        };

        Ok(Self {
            prefix: prefix.unwrap_or_default(),
            delimiter: delimiter.filter(|delimiter| !delimiter.is_empty()),
            max_keys,
            continuation_token,
            start_after,
            cursor,
        })
    }
}

/// Percent-decodes one query component; `+` is a space, as in form encoding.
pub(crate) fn decode_query_component(raw: &str) -> Result<String, S3Error> {
    let spaced = raw.replace('+', " ");
    percent_decode_str(&spaced)
        .decode_utf8()
        .map(|decoded| decoded.into_owned())
        .map_err(|_| S3Error::invalid_argument("A query parameter is not valid UTF-8."))
}

/// Parses `max-keys`: a non-negative integer, capped at [`MAX_KEYS_LIMIT`].
fn parse_max_keys(value: &str) -> Result<usize, S3Error> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(S3Error::invalid_argument(
            "Provided max-keys not an integer or within integer range.",
        ));
    }
    // An all-digit value too large for `usize` is still a request for "many".
    Ok(value
        .parse::<usize>()
        .unwrap_or(usize::MAX)
        .min(MAX_KEYS_LIMIT))
}

/// Mints the continuation token that resumes strictly after `last_key`.
pub fn encode_continuation_token(last_key: &ObjectKey) -> String {
    URL_SAFE_NO_PAD.encode(last_key.as_str())
}

/// Reads a continuation token back into the key the scan resumes after.
///
/// Anything that is not unpadded base64url of a valid key is
/// `400 InvalidArgument`.
pub fn decode_continuation_token(token: &str) -> Result<ObjectKey, S3Error> {
    let invalid = || S3Error::invalid_argument("The continuation token provided is incorrect.");
    let bytes = URL_SAFE_NO_PAD.decode(token).map_err(|_| invalid())?;
    let key = String::from_utf8(bytes).map_err(|_| invalid())?;
    ObjectKey::parse(key).map_err(|_| invalid())
}

/// One finished page of `ListObjectsV2`, ready to be written.
#[derive(Debug, Clone, Copy)]
pub struct ListObjectsV2Page<'a> {
    /// Bucket that was listed.
    pub bucket: &'a str,
    /// The request the page answers.
    pub request: &'a ListObjectsV2Request,
    /// Objects, in key order.
    pub contents: &'a [ObjectMeta],
    /// Common prefixes, in key order.
    pub common_prefixes: &'a [String],
    /// Last raw key the scan consumed, when more entries remain.
    pub next_after: Option<&'a ObjectKey>,
}

/// Writes the `ListBucketResult` document of a `ListObjectsV2` page.
pub fn list_objects_v2_xml(page: &ListObjectsV2Page<'_>) -> String {
    let request = page.request;
    let mut xml = String::with_capacity(256 + 256 * page.contents.len());
    xml.push_str(DECLARATION);
    let _ = write!(xml, "<ListBucketResult xmlns=\"{S3_NAMESPACE}\">");
    element(&mut xml, "Name", page.bucket);
    element(&mut xml, "Prefix", &request.prefix);
    if let Some(delimiter) = &request.delimiter {
        element(&mut xml, "Delimiter", delimiter);
    }
    element(&mut xml, "MaxKeys", &request.max_keys.to_string());
    element(
        &mut xml,
        "KeyCount",
        &(page.contents.len() + page.common_prefixes.len()).to_string(),
    );
    element(
        &mut xml,
        "IsTruncated",
        if page.next_after.is_some() {
            "true"
        } else {
            "false"
        },
    );
    if let Some(token) = &request.continuation_token {
        element(&mut xml, "ContinuationToken", token);
    }
    if let Some(next) = page.next_after {
        element(
            &mut xml,
            "NextContinuationToken",
            &encode_continuation_token(next),
        );
    }
    if let Some(after) = &request.start_after {
        element(&mut xml, "StartAfter", after);
    }
    for object in page.contents {
        xml.push_str("<Contents>");
        element(&mut xml, "Key", object.key.as_str());
        element(&mut xml, "LastModified", &iso8601(object.modified_at));
        element(&mut xml, "ETag", &object.etag.to_string());
        element(&mut xml, "Size", &object.size.to_string());
        element(&mut xml, "StorageClass", STORAGE_CLASS);
        xml.push_str("</Contents>");
    }
    for prefix in page.common_prefixes {
        xml.push_str("<CommonPrefixes>");
        element(&mut xml, "Prefix", prefix);
        xml.push_str("</CommonPrefixes>");
    }
    xml.push_str("</ListBucketResult>");
    xml
}

/// Writes the `ListAllMyBucketsResult` document; `buckets` are written in the
/// order given, which callers keep sorted by name.
pub fn list_buckets_xml(buckets: &[BucketInfo]) -> String {
    let mut xml = String::with_capacity(256 + 128 * buckets.len());
    xml.push_str(DECLARATION);
    let _ = write!(xml, "<ListAllMyBucketsResult xmlns=\"{S3_NAMESPACE}\">");
    xml.push_str("<Owner>");
    element(&mut xml, "ID", OWNER);
    element(&mut xml, "DisplayName", OWNER);
    xml.push_str("</Owner><Buckets>");
    for bucket in buckets {
        xml.push_str("<Bucket>");
        element(&mut xml, "Name", bucket.name.as_str());
        element(&mut xml, "CreationDate", &iso8601(bucket.created_at));
        xml.push_str("</Bucket>");
    }
    xml.push_str("</Buckets></ListAllMyBucketsResult>");
    xml
}

/// Appends `<name>escaped text</name>`.
fn element(xml: &mut String, name: &str, text: &str) {
    let _ = write!(xml, "<{name}>{}</{name}>", escape(text));
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::{Duration, UNIX_EPOCH};

    use vnrt_core::{BlobId, BucketName, EntityTag, VersionId};

    use super::*;

    fn parse(query: &str) -> Result<ListObjectsV2Request, S3Error> {
        ListObjectsV2Request::parse(Some(query))
    }

    fn key(raw: &str) -> ObjectKey {
        ObjectKey::parse(raw).unwrap()
    }

    #[test]
    fn defaults() {
        let request = parse("list-type=2").unwrap();

        assert_eq!(
            request,
            ListObjectsV2Request {
                prefix: String::new(),
                delimiter: None,
                max_keys: 1000,
                continuation_token: None,
                start_after: None,
                cursor: None,
            }
        );
    }

    #[test]
    fn decodes_every_parameter() {
        let request = parse(
            "list-type=2&prefix=logs%2F2026+x&delimiter=%2F&max-keys=7&start-after=a%26b&x-id=ListObjectsV2",
        )
        .unwrap();

        assert_eq!(request.prefix, "logs/2026 x");
        assert_eq!(request.delimiter.as_deref(), Some("/"));
        assert_eq!(request.max_keys, 7);
        assert_eq!(request.start_after.as_deref(), Some("a&b"));
        assert_eq!(request.cursor, Some(key("a&b")));
    }

    #[test]
    fn empty_delimiter_is_no_delimiter_and_max_keys_is_capped() {
        let request = parse("list-type=2&delimiter=&max-keys=5000").unwrap();

        assert_eq!(request.delimiter, None);
        assert_eq!(request.max_keys, 1000);
        assert_eq!(parse("list-type=2&max-keys=0").unwrap().max_keys, 0);
    }

    #[test]
    fn malformed_max_keys_is_invalid_argument() {
        for value in ["", "-1", "abc", "1.5"] {
            let error = parse(&format!("list-type=2&max-keys={value}")).unwrap_err();
            assert_eq!((error.status(), error.code()), (400, "InvalidArgument"));
        }
    }

    #[test]
    fn token_wins_over_start_after() {
        let token = encode_continuation_token(&key("logs/b"));
        let request = parse(&format!(
            "list-type=2&start-after=zzz&continuation-token={token}"
        ))
        .unwrap();

        assert_eq!(request.cursor, Some(key("logs/b")));
        assert_eq!(request.continuation_token.as_deref(), Some(token.as_str()));
        assert_eq!(request.start_after.as_deref(), Some("zzz"));
    }

    #[test]
    fn token_round_trips_any_key() {
        for raw in ["a", "z&<>\"name.txt", "café/日本", "a+b/c?d=e"] {
            let token = encode_continuation_token(&key(raw));
            assert!(!token.contains('='), "{token}");
            assert_eq!(decode_continuation_token(&token).unwrap(), key(raw));
        }
    }

    #[test]
    fn garbage_token_is_invalid_argument() {
        // Not base64url, padded, invalid UTF-8 (0xFF), empty, and a NUL key.
        for token in ["!!!", "YQ==", "_w", "", "AA"] {
            let error = decode_continuation_token(token).unwrap_err();
            assert_eq!((error.status(), error.code()), (400, "InvalidArgument"));
        }
        let error = parse("list-type=2&continuation-token=%25%25").unwrap_err();
        assert_eq!(error.code(), "InvalidArgument");
    }

    #[test]
    fn unsupported_listing_forms_are_not_implemented() {
        for query in [
            "",
            "prefix=a",
            "list-type=1",
            "list-type=2&encoding-type=url",
            "list-type=2&fetch-owner=true",
        ] {
            let error = parse(query).unwrap_err();
            assert_eq!((error.status(), error.code()), (501, "NotImplemented"));
        }
        assert_eq!(
            ListObjectsV2Request::parse(None).unwrap_err().code(),
            "NotImplemented"
        );
    }

    fn object(raw: &str) -> ObjectMeta {
        ObjectMeta {
            bucket: BucketName::parse("docs").unwrap(),
            key: key(raw),
            version_id: VersionId::null(),
            is_delete_marker: false,
            size: 5,
            etag: EntityTag::from_md5_hex("5d41402abc4b2a76b9719d911017c592"),
            content_type: None,
            user_metadata: BTreeMap::new(),
            checksum_crc32c: None,
            blob: Some(BlobId::from_bytes([0; 16])),
            modified_at: UNIX_EPOCH + Duration::from_millis(1_769_850_307_042),
        }
    }

    #[test]
    fn writes_list_bucket_result_with_escaping() {
        let request = parse("list-type=2&prefix=z%26&delimiter=%3C").unwrap();
        let contents = [object("z&<>\"name.txt")];
        let prefixes = ["z&a<".to_owned()];
        let next = key("z&b");
        let xml = list_objects_v2_xml(&ListObjectsV2Page {
            bucket: "docs",
            request: &request,
            contents: &contents,
            common_prefixes: &prefixes,
            next_after: Some(&next),
        });

        assert_eq!(
            xml,
            format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                 <ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
                 <Name>docs</Name><Prefix>z&amp;</Prefix><Delimiter>&lt;</Delimiter>\
                 <MaxKeys>1000</MaxKeys><KeyCount>2</KeyCount><IsTruncated>true</IsTruncated>\
                 <NextContinuationToken>{}</NextContinuationToken>\
                 <Contents><Key>z&amp;&lt;&gt;&quot;name.txt</Key>\
                 <LastModified>2026-01-31T09:05:07.042Z</LastModified>\
                 <ETag>&quot;5d41402abc4b2a76b9719d911017c592&quot;</ETag>\
                 <Size>5</Size><StorageClass>STANDARD</StorageClass></Contents>\
                 <CommonPrefixes><Prefix>z&amp;a&lt;</Prefix></CommonPrefixes>\
                 </ListBucketResult>",
                encode_continuation_token(&next)
            )
        );
    }

    #[test]
    fn untruncated_page_has_no_next_token() {
        let request = parse("list-type=2").unwrap();
        let xml = list_objects_v2_xml(&ListObjectsV2Page {
            bucket: "docs",
            request: &request,
            contents: &[],
            common_prefixes: &[],
            next_after: None,
        });

        assert!(xml.contains("<KeyCount>0</KeyCount><IsTruncated>false</IsTruncated>"));
        assert!(!xml.contains("NextContinuationToken"));
        assert!(!xml.contains("<Delimiter>"));
    }

    #[test]
    fn writes_list_all_my_buckets_result() {
        let buckets = [BucketInfo {
            name: BucketName::parse("photos").unwrap(),
            created_at: UNIX_EPOCH,
        }];

        assert_eq!(
            list_buckets_xml(&buckets),
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <ListAllMyBucketsResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
             <Owner><ID>vnrt</ID><DisplayName>vnrt</DisplayName></Owner>\
             <Buckets><Bucket><Name>photos</Name>\
             <CreationDate>1970-01-01T00:00:00.000Z</CreationDate></Bucket></Buckets>\
             </ListAllMyBucketsResult>"
        );
    }
}
