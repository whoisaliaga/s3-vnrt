# versioning — every write keeps its predecessor

Implements ADR-0008. This is the largest change to the metadata port so far, and it
lands before any client data exists precisely because it is irreversible once data is
stored without it.

## Specs

S1 (ADR-0008 §1): "Every bucket is versioned. There is no unversioned mode to opt
into."

S2 (ADR-0008 §2): "Every `PUT` creates a new immutable version with its own blob,
metadata and `version_id`. The version id is opaque to clients and reported as
`x-amz-version-id`."

S3 (ADR-0008 §3): "A `DELETE` of a key creates a **delete marker** version instead of
destroying data. `GET`/`HEAD` then answer `404`, with `x-amz-delete-marker: true`, and
the earlier versions remain readable through `?versionId=`."

S4 (ADR-0008 §5): "A bucket cannot be deleted while any version, including a delete
marker, remains: `409 BucketNotEmpty`."

S5 (ADR-0008 §6): "Current version and version history are kept in the same metadata
transaction, so a crash cannot leave a key pointing at a version that does not exist."

S6 (ADR-0003): "Data is written before metadata." A new version's blob is durable
before its metadata row exists, and a rejected write leaves no version.

S7 (user, 2026-12-12): "siempre debemos ver la eficiencia ... no importa que se
demore, la idea es que sigamos trabajando"

S8 (ADR-0008 consequences): "Listing returns only current versions; a full history
needs `ListObjectVersions`, which is not implemented yet and answers `501`." Say 501
explicitly rather than returning something that looks like a history.

## Mechanism (fixed, do not redesign)

- Metadata tables: `objects` keyed by `(bucket, key, version_id)` holding the version
  record, plus `current` keyed by `(bucket, key)` holding the version id that reads
  resolve to. Both are written in the same transaction (S5).
- A version record carries `is_delete_marker: bool`; a marker owns no blob.
- Version ids are opaque, sortable strings minted by the server (time prefix plus a
  short random suffix), never client-supplied.
- `list_objects` returns one entry per key: the current version, skipping delete
  markers, so listing keeps the semantics the contract already pins.
- Blob deletion happens only for a version the API explicitly removes. Today that is a
  named-version `DELETE`; the garbage collector (phase 2) owns the rest.

## Tasks

T1 route crates/vnrt-core, commit parent — `VersionId`, `is_delete_marker` on the
version record, and the port changes: create a version, read current or a named
version, delete as a marker or as a named version, and report the outcome.
T2 route crates/vnrt-meta + crates/vnrt-core contract, commit parent — the two tables
in one transaction, migration of an existing database that has no version ids, and the
contract suite extended so every adapter is held to the new semantics.
T3 route crates/vnrt-s3 + crates/vnrt-http, commit parent — `?versionId=` on `GET`,
`HEAD` and `DELETE`, `x-amz-version-id` and `x-amz-delete-marker` headers, the delete
marker response, `501` for `ListObjectVersions`, and bucket deletion refusing while any
version remains.
T4 route crates/vnrt-http + crates/vnrt-server, commit parent — end-to-end tests:
overwrite keeps the old bytes readable by version id, delete then read creates a marker
and leaves the history, recover an earlier version, bucket delete refused with only a
marker present, and a legacy database opened without version ids still serves its
objects.

## Log

L1 (user, 2026-12-12): "1. Lo hacemos por defecto, la forma más segura."

L2 (parent): this unit precedes multipart and streaming because adding versioning over
existing client data would mean rewriting stored objects or accepting that old writes
are unversioned forever.
