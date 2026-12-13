# Phases

Each phase has a deliverable, a verifiable done criterion, and a learning goal.
A phase starts only after the previous one meets its done criterion.

## Plan

| Phase | Deliverable | Done when | Learning goal |
|---|---|---|---|
| 1a | Write path: `PUT`/`GET`/`DELETE`/`HEAD` | `curl` uploads and downloads files; a crash test leaves no corrupt object | Streaming, atomic I/O, hexagonal design |
| 1b | Buckets and object listings | Prefix, delimiter and cursor paging agree with the S3 contract | B-trees, cursor pagination |
| 1c | SigV4: header, presigned, then signed streaming | A modern SDK works with credentials; invalid signatures return `403` | Applied cryptography, canonicalization |
| 1d | Multipart upload and `CopyObject` | A 5 GB upload through the SDK keeps memory bounded | Concurrency, resource usage |
| 1e | Compatibility suite | A defined subset of ceph s3-tests passes | Testing against a standard |
| 2 | Operations: single binary, `/metrics`, health checks, orphan garbage collection, minimal admin panel | Deployed on an OpenStack VM with Prometheus scraping it | Operating software |
| 3 | Multi-tenancy: tenants, access keys, quotas, usage metering | Two tenants are isolated; an exceeded quota returns an error | Authorization, isolation |
| 4 | Metadata search, readable policies, access simulator | Queries by tag and attribute run without a full `LIST` | Secondary indexes, DSL design |
| 5 | Distribution and tiering: replication across VMs, anti-affinity, repair, `Tiered` backend | Stopping one VM loses neither data nor availability | Distributed systems (quorum, Raft) |
| 6 | Events and webhooks, snapshots, semantic search | Each feature has its own done criterion, defined before it starts | Integrations, copy-on-write, embeddings |

## Client adoption

The client can start using the service after phase 3, on a Ceph-backed volume, with
non-critical data first (secondary backups, regenerable files).

## Status

What is done is what the evidence column proves, nothing more.

| Phase | State | Evidence |
|---|---|---|
| 1a | Done | Six operations answer real `curl` traffic; a `kill -9` during a 20 MB upload left no committed blob and no corrupt object, and the partial write was swept on restart |
| 1a hardening | Done | An independent verifier's medium findings are closed: `Content-MD5` and CRC32C are enforced (`400 BadDigest`), oversized uploads are refused (`400 EntityTooLarge`), there is a connection cap and a header timeout, and a non-loopback bind without authentication warns at startup |
| 1b | Done | `ListObjectsV2` with prefix, delimiter roll-up and cursors; walking every page at `max-keys=2` returned each of six keys exactly once, and every listing body parses as XML. Verified with `curl` and an XML parser, **not** with `aws s3 ls`, which is not installed here |
| 1c | Partially done | Header signatures and presigned URLs are verified (ADR-0006) and interoperate with two independent implementations: `curl 8.20 --aws-sigv4` and a from-spec Python signer. A tampered body returns `400 XAmzContentSHA256Mismatch` and leaves no object; a wrong secret, an unknown key and an unsigned request return `403`. `aws-chunked` signed streaming is **not** implemented and answers `501`, so no modern SDK can upload yet |
| Versioning (ADR-0008) | Done | Every `PUT` adds a version, a plain `DELETE` adds a delete marker, and `?versionId=` reads or removes one version. Checked with `curl` against the built binary: three `PUT`s of one key gave three distinct ids, each body read back by id, a delete answered `404` with `x-amz-delete-marker: true` while the last body still read by id, and the bucket refused deletion with `409`. A database written by the previous binary still served its object, as version `null`, after the upgrade. `ListObjectVersions` answers `501` |
| Credentials (ADR-0011) | Done | `--credentials-file` loads XChaCha20-Poly1305-encrypted secrets with a separate master key; both files must be `0600`. `vnrt-admin key create\|rotate\|list` manages the file. Automated tests drive the built binaries with SigV4-signed requests: a created key answers `200`, a key added and reloaded with `SIGHUP` answers `200` without a restart, a rotated key answers with both secrets, a broken file keeps the previous keys, a removed key answers `403` after reload, and a `0644` file or a wrong master key stops the start. A manual `curl --aws-sigv4` run against the binary confirmed it end to end: a created key answered `200`, `SIGHUP` made the rotated secret and a second key work without a restart, a revoked key answered `403` while the survivor kept answering `200`, and both a `0644` file and a wrong master key refused to start naming the culprit. Known gap: the `0600` mode is enforced, the *ownership* check from ADR-0011 §3 is not, because checking the effective user would need a new dependency |
| 1d-6 | Pending | |

Counts as of the credentials change: 195 tests, `clippy -D warnings` clean, `cargo fmt
--check` clean.
