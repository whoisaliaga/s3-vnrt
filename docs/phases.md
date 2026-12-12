# Phases

Each phase has a deliverable, a verifiable done criterion, and a learning goal.
A phase starts only after the previous one meets its done criterion.

| Phase | Deliverable | Done when | Learning goal |
|---|---|---|---|
| 1a | `PUT`/`GET`/`DELETE`/`HEAD` without authentication | `curl` uploads and downloads files; a simulated crash test leaves no corrupt object | Streaming, atomic I/O, hexagonal design |
| 1b | Buckets and listing | `aws s3 ls` with prefixes and pagination matches expected results | B-trees, cursor pagination |
| 1c | Complete SigV4 | `aws s3 cp` and the official SDK work with credentials; invalid signatures return `403` | Applied cryptography, canonicalization |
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

| Phase | State | Evidence |
|---|---|---|
| 1a | Done | Six operations answer real `curl` traffic; a `kill -9` during a 20 MB upload left no committed blob and no corrupt object, and the partial write was swept on restart |
| 1b | Done | `ListObjectsV2` with prefix, delimiter roll-up and cursors; walking every page at `max-keys=2` returned each of six keys exactly once, and every listing body parses as XML |
| 1c | Partially done | Header-signed requests and presigned URLs are verified (ADR-0006); signed streaming bodies (`aws-chunked`) are still to come. curl 8.20 `--aws-sigv4` against the binary: a signed `PUT` and `GET` and a signed `ListObjectsV2` returned `200`; a tampered body returned `400 XAmzContentSHA256Mismatch` and left no object; a wrong secret, an unknown key, and an unsigned request returned `403`. The published AWS SigV4 examples pass as unit tests |
| 1c-6 | Pending | |

