# phase-1b-listing — buckets and object listings

Phase 1b: make the index visible from the outside. Listing is where the ordered
`(bucket, key)` index pays off, so the shape of the query matters as much as the XML.

## Specs

S1 (docs/design/overview.md §2): "Objects: `PUT`, `GET` (including ranges), `HEAD`,
`DELETE`, `CopyObject`, `ListObjectsV2` with prefix, delimiter, and pagination."
This unit delivers `ListObjectsV2`; `CopyObject` stays out (phase 1d).

S2 (docs/design/overview.md §2): "Buckets: create, delete, list, `HEAD`." This unit
adds `GET /` (ListBuckets) and `HEAD /{bucket}` (HeadBucket) to the existing create
and delete.

S3 (docs/design/overview.md §8, the index contract): "The ordered `(bucket, key)`
key makes `ListObjectsV2` with a prefix a range scan on the B-tree."

S4 (docs/design/overview.md §3): "Bounded memory". A listing must not read the whole
bucket: it asks the metadata port for pages and stops as soon as the client's
`max-keys` is satisfied.

S5 (docs/design/overview.md §2, non-goals): "No 100% API coverage." Deliberately out
of scope and answered with an explicit `501 NotImplemented`: `ListObjects` (V1),
`encoding-type=url`, `fetch-owner`, and any other unsupported sub-resource. An
explicit 501 is better than a request silently treated as something else.

S6 (user, 2026-12-12): "siempre debemos ver la eficiencia, hasta en los recursos de
este proyecto, lo que me refiero es no dedicarnos a usar todos los recursos del
equipo para test, no importa que se demore, la idea es que sigamos trabajando"

## Query semantics (fixed, do not redesign)

- `prefix`: only keys starting with it. Empty means the whole bucket.
- `delimiter`: when present, keys that contain the delimiter after the prefix are
  rolled up into one `<CommonPrefixes><Prefix>…</Prefix></CommonPrefixes>` entry per
  distinct group, and `KeyCount` counts contents plus common prefixes.
- `max-keys`: default 1000, zero means an empty page.
- `continuation-token` / `NextContinuationToken`: an opaque token the server mints.
  Use base64url of the last raw key the scan consumed, exclusive. A token that does
  not decode is `400 InvalidArgument`.
- `start-after`: the same cursor, expressed as a plain key, ignored when a
  continuation token is present.
- A common prefix is only emitted once its last member has been scanned, so a page
  boundary can never split a group. This is what makes resuming exact.

## Tasks

T1 route crates/vnrt-s3, commit parent — request parsing for listing parameters
(prefix, delimiter, max-keys, continuation-token, start-after) and the XML writer
for `ListBucketResult` and `ListAllMyBucketsResult`, with escaping and the
continuation token codec.
T2 route crates/vnrt-http, commit parent — `GET /` (ListBuckets), `HEAD /{bucket}`
(HeadBucket), and `GET /{bucket}?list-type=2` (ListObjectsV2) driving the metadata
port page by page, with the roll-up and cursor rules above.
T3 route crates/vnrt-http + crates/vnrt-server, commit parent — tests: prefix
filtering, delimiter roll-up, pagination across page boundaries with a small
`max-keys`, an invalid token, `HEAD` on a missing bucket, the explicit 501s, and an
XML well-formedness check on every listing response.

## Log

L1 (user, 2026-12-12): "Avancemos con todo lo que podamos, para tener el máximo
avance hoy."

L2 (parent): there is no `aws` CLI and no `rclone` on this machine, and any real
client would sign its requests, which only works from phase 1c. Verification is
therefore `curl` plus an XML parse, not the official CLI. Recorded so that "works
with `aws s3 ls`" is not claimed before 1c.
