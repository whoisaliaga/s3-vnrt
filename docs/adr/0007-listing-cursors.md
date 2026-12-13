# ADR-0007: Listing cursors and delimiter roll-up

Status: Accepted

## Context

`ListObjectsV2` has to satisfy three things at once: return objects in key order,
optionally collapse groups into common prefixes when a delimiter is given, and let a
client resume exactly where the previous page stopped. The metadata port returns
flat pages of objects, so pagination and roll-up interact: if a page boundary falls
inside a delimiter group, a naive cursor can either split the group across two pages
or lose its members.

## Decision

1. A page is built by scanning the ordered index in pages of `max-keys + 1`, stopping
   as soon as `max-keys` entries are complete and one more entry is known to exist.
   The scan never reads the whole bucket.
2. A common prefix is emitted only after a key outside its group has been seen, so no
   page can split a group.
3. The continuation token is opaque (base64url, unpadded) and carries the last raw
   key the scan consumed, exclusively. A malformed token is `400 InvalidArgument`.
4. `start-after` is the same cursor expressed as a plain key, and is ignored when a
   token is present.
5. `KeyCount` counts contents plus common prefixes, as S3 does.

## Alternatives

- **Offset-based paging.** Cheap to write, wrong under concurrent writes: an insert
  shifts every later page and duplicates or skips entries.
- **Returning the last emitted key as the cursor.** It looks equivalent, but with a
  delimiter the last emitted entry is a common prefix, which is not a real key, so
  resuming from it needs a second decoding rule and a special case.
- **Rolling up inside the metadata adapter.** It would keep pagination exact in one
  place, but it pushes a protocol concept (delimiter) into storage, which the
  hexagonal boundary (ADR-0001) exists to prevent.

## Consequences

- Resuming is exact and cheap: one ordered range scan per page, no client state.
- A very large delimiter group is read page by page and cannot be seeked past, so a
  listing over a huge flat prefix costs more than it ideally would. Accepted: the
  alternative is a protocol concept inside the storage port.
- The cursor is a server-owned format. Changing it later invalidates in-flight
  listings, which is why it is opaque to clients.
