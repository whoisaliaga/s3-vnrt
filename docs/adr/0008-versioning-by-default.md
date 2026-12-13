# ADR-0008: Versioning enabled by default

Status: Accepted (2026-12-12). Supersedes nothing; extends the data model in
`docs/design/overview.md` §8.

## Context

Without versioning, `PUT` over an existing key replaces the object and the previous
bytes become unreachable. A mistaken overwrite or an application bug destroys data
with no recovery path, and a `DELETE` is equally final. The client's cloud has no
other copy of anything this service holds: whatever we accept, we must be able to
give back.

The project owner's decision: "Lo hacemos por defecto, la forma más segura."

## Decision

1. Every bucket is versioned. There is no unversioned mode to opt into.
2. Every `PUT` creates a new immutable version with its own blob, metadata and
   `version_id`. The version id is opaque to clients and reported as
   `x-amz-version-id`.
3. A `DELETE` of a key creates a **delete marker** version instead of destroying
   data. `GET`/`HEAD` then answer `404`, with `x-amz-delete-marker: true`, and the
   earlier versions remain readable through `?versionId=`.
4. Permanently removing bytes requires deleting a named version or an explicit
   lifecycle rule. Neither path exists yet, so nothing the API can do destroys a
   stored version today.
5. A bucket cannot be deleted while any version, including a delete marker, remains:
   `409 BucketNotEmpty`.
6. Current version and version history are kept in the same metadata transaction, so
   a crash cannot leave a key pointing at a version that does not exist.

## Alternatives

- **Versioning opt-in per bucket (what S3 does).** Fewer surprises for someone who
  expects S3, but the default is the unsafe one: a single forgotten `PUT` bucket
  configuration loses data.
- **No versioning, rely on backups.** Backups are a different failure domain (phase
  2), they are periodic, and they do not answer "restore this one object from ten
  minutes ago".
- **Copy-on-write snapshots of the whole bucket.** Cheaper on metadata churn but it
  does not give per-object recovery, and it does not compose with `?versionId=`.

## Consequences

- An accidental overwrite or delete becomes recoverable, which is the point.
- **Disk grows with every write.** Nothing is reclaimed until lifecycle rules exist
  (phase 4) and the garbage collector (phase 2) runs. This must be stated to the
  client: versioning trades space for safety, and the space needs a retention policy.
- Listing returns only current versions; a full history needs `ListObjectVersions`,
  which is not implemented yet and answers `501`.
- Every read path now has to distinguish "current version" from "a specific version",
  which adds one layer to the metadata port.
