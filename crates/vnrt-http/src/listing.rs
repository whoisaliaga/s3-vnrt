//! `ListObjectsV2`: walks the ordered index page by page and rolls keys up.
//!
//! The scan asks the metadata port for pages of at most `max-keys + 1` objects
//! and stops as soon as `max-keys` entries (contents plus common prefixes) are
//! complete and one more entry is known to exist. It never collects the bucket:
//! memory is bounded by one port page plus the entries being returned.
//!
//! A common prefix is only emitted once its last member has been scanned, so a
//! page boundary never splits a group, and the cursor (the last raw key the scan
//! consumed) resumes exactly where this page ended.

use vnrt_core::{BucketName, ListQuery, MetadataStore, ObjectKey, ObjectMeta, Result};
use vnrt_s3::ListObjectsV2Request;

/// One finished page of a listing.
#[derive(Debug, Default)]
pub(crate) struct Listing {
    /// Objects, in key order.
    pub contents: Vec<ObjectMeta>,
    /// Common prefixes, in key order.
    pub common_prefixes: Vec<String>,
    /// Last raw key consumed, when the listing is truncated.
    pub next_after: Option<ObjectKey>,
}

/// Lists one page of `bucket` as `request` asks.
pub(crate) async fn list_objects(
    meta: &dyn MetadataStore,
    bucket: &BucketName,
    request: &ListObjectsV2Request,
) -> Result<Listing> {
    if request.max_keys == 0 {
        return Ok(Listing::default());
    }

    let mut rollup = Rollup::new(request);
    // One object beyond `max-keys` is enough to know whether the listing is
    // truncated when no common prefixes are involved.
    let page_size = request.max_keys.saturating_add(1);
    let mut cursor = request.cursor.clone();
    loop {
        let page = meta
            .list_objects(ListQuery {
                bucket,
                prefix: &request.prefix,
                start_after: cursor.as_ref(),
                limit: page_size,
            })
            .await?;
        for object in page.objects {
            if rollup.offer(object) == Step::Full {
                return Ok(rollup.finish(true));
            }
        }
        match page.next_after {
            Some(next) => cursor = Some(next),
            None => return Ok(rollup.finish(false)),
        }
    }
}

/// Whether the scan may continue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// The object was consumed.
    Continue,
    /// `max-keys` entries are complete and the offered object starts another;
    /// it was not consumed.
    Full,
}

/// Accumulates scanned objects into contents and common prefixes.
struct Rollup<'a> {
    prefix: &'a str,
    delimiter: Option<&'a str>,
    max_keys: usize,
    contents: Vec<ObjectMeta>,
    common_prefixes: Vec<String>,
    /// The common prefix whose members are being scanned.
    open_group: Option<String>,
    last_consumed: Option<ObjectKey>,
}

impl<'a> Rollup<'a> {
    fn new(request: &'a ListObjectsV2Request) -> Self {
        Self {
            prefix: &request.prefix,
            delimiter: request.delimiter.as_deref(),
            max_keys: request.max_keys,
            contents: Vec::new(),
            common_prefixes: Vec::new(),
            open_group: None,
            last_consumed: None,
        }
    }

    /// The common prefix `key` rolls up into, if any: the key up to and
    /// including the first delimiter after the prefix.
    fn group_len(&self, key: &str) -> Option<usize> {
        let delimiter = self.delimiter?;
        let rest = key.get(self.prefix.len()..)?;
        rest.find(delimiter)
            .map(|at| self.prefix.len() + at + delimiter.len())
    }

    fn offer(&mut self, object: ObjectMeta) -> Step {
        let group_len = self.group_len(object.key.as_str());
        let group = group_len.map(|len| &object.key.as_str()[..len]);

        if let Some(open) = &self.open_group {
            if group == Some(open.as_str()) {
                self.last_consumed = Some(object.key);
                return Step::Continue;
            }
            // A key outside the group: its last member has been scanned.
            if let Some(closed) = self.open_group.take() {
                self.common_prefixes.push(closed);
            }
        }

        if self.contents.len() + self.common_prefixes.len() >= self.max_keys {
            return Step::Full;
        }

        match group {
            Some(group) => {
                self.open_group = Some(group.to_owned());
                self.last_consumed = Some(object.key);
            }
            None => {
                self.last_consumed = Some(object.key.clone());
                self.contents.push(object);
            }
        }
        Step::Continue
    }

    fn finish(mut self, truncated: bool) -> Listing {
        if let Some(open) = self.open_group.take() {
            self.common_prefixes.push(open);
        }
        Listing {
            contents: self.contents,
            common_prefixes: self.common_prefixes,
            next_after: if truncated { self.last_consumed } else { None },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::SystemTime;

    use vnrt_core::memory::InMemoryMetadata;
    use vnrt_core::{BlobId, EntityTag, NewObject};

    use super::*;

    fn bucket() -> BucketName {
        BucketName::parse("docs").unwrap()
    }

    async fn store(keys: &[&str]) -> InMemoryMetadata {
        let meta = InMemoryMetadata::new();
        meta.create_bucket(&bucket()).await.unwrap();
        for key in keys {
            meta.put_object(&NewObject {
                bucket: bucket(),
                key: ObjectKey::parse(*key).unwrap(),
                size: 1,
                etag: EntityTag::from_md5_hex("00"),
                content_type: None,
                user_metadata: BTreeMap::new(),
                checksum_crc32c: None,
                blob: BlobId::from_bytes([0; 16]),
                modified_at: SystemTime::UNIX_EPOCH,
            })
            .await
            .unwrap();
        }
        meta
    }

    fn request(query: &str) -> ListObjectsV2Request {
        ListObjectsV2Request::parse(Some(&format!("list-type=2&{query}"))).unwrap()
    }

    fn keys(listing: &Listing) -> Vec<&str> {
        listing.contents.iter().map(|m| m.key.as_str()).collect()
    }

    /// Lists every page, returning each page's (contents, prefixes).
    async fn all_pages(meta: &InMemoryMetadata, query: &str) -> Vec<(Vec<String>, Vec<String>)> {
        let mut pages = Vec::new();
        let mut request = request(query);
        loop {
            let listing = list_objects(meta, &bucket(), &request).await.unwrap();
            pages.push((
                keys(&listing).into_iter().map(str::to_owned).collect(),
                listing.common_prefixes.clone(),
            ));
            match listing.next_after {
                Some(next) => request.cursor = Some(next),
                None => return pages,
            }
            assert!(pages.len() < 100, "pagination does not terminate");
        }
    }

    #[tokio::test]
    async fn groups_are_never_split_across_pages() {
        let meta = store(&["a/1", "a/2", "a/3", "b", "c/1", "c/2", "d"]).await;

        let pages = all_pages(&meta, "delimiter=/&max-keys=1").await;

        let expected: Vec<(Vec<String>, Vec<String>)> = vec![
            (vec![], vec!["a/".into()]),
            (vec!["b".into()], vec![]),
            (vec![], vec!["c/".into()]),
            (vec!["d".into()], vec![]),
        ];
        assert_eq!(pages, expected);
    }

    #[tokio::test]
    async fn last_entry_does_not_report_a_false_truncation() {
        let meta = store(&["a", "b"]).await;

        let listing = list_objects(&meta, &bucket(), &request("max-keys=2"))
            .await
            .unwrap();

        assert_eq!(keys(&listing), ["a", "b"]);
        assert_eq!(listing.next_after, None);
    }

    #[tokio::test]
    async fn zero_max_keys_is_an_empty_page() {
        let meta = store(&["a"]).await;

        let listing = list_objects(&meta, &bucket(), &request("max-keys=0"))
            .await
            .unwrap();

        assert!(listing.contents.is_empty() && listing.common_prefixes.is_empty());
        assert_eq!(listing.next_after, None);
    }

    #[tokio::test]
    async fn multi_byte_delimiter_after_the_prefix() {
        let meta = store(&["p::x::1", "p::x::2", "p::y", "q::z"]).await;

        let listing = list_objects(
            &meta,
            &bucket(),
            &request("prefix=p%3A%3A&delimiter=%3A%3A"),
        )
        .await
        .unwrap();

        assert_eq!(keys(&listing), ["p::y"]);
        assert_eq!(listing.common_prefixes, ["p::x::"]);
    }
}
