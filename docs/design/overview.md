# Design overview

Status: draft for phase 1. Owner: project author.

## 1. Problem

The client runs a basic OpenStack private cloud with no usable object storage.
Applications store files on VM disks or inside the database, which is fragile, hard
to share, and does not scale.

We will provide an S3-compatible service that is simple to operate, multi-tenant, and
adds features S3 does not offer well. A second goal is learning how to build storage
systems properly.

## 2. Scope

### Phase 1 goals

Status of each item is tracked in [phases.md](../phases.md); the current HTTP surface
is documented operation by operation in
[reference/http-api.md](../reference/http-api.md).

- Buckets: create, delete, list, `HEAD`. Done.
- Objects: `PUT`, `GET` (including ranges), `HEAD`, `DELETE`, `ListObjectsV2` with
  prefix, delimiter and pagination. Done. `CopyObject` is still to come.
- Complete multipart upload. Pending.
- SigV4 authentication, including presigned URLs and signed streaming uploads.
  Header signatures and presigned URLs are in place (phase 1c, ADR-0006); signed
  streaming uploads (`aws-chunked`) are still to come and answer `501` today.
- Request limits and upload integrity: maximum object size, connection cap, header
  timeout, `Content-MD5` and CRC32C verification. Done.
- Single node with durable writes. Done.

### Non-goals

- No full AWS IAM policy language. A simpler policy model arrives in phase 4.
- No ACLs (AWS itself discourages them).
- No S3 Select, Object Lock, cross-region replication, or billing.
- No 100% API coverage. The target is the subset used in practice by the AWS SDKs,
  the AWS CLI, and rclone.

## 3. Non-functional requirements

| Requirement | Concrete definition | Design consequence |
|---|---|---|
| Durability | A `200 OK` response means the data survives a power loss | `fsync` before responding, atomic writes |
| Consistency | A read after a write returns the latest write | Transactional metadata |
| Bounded memory | Uploading 5 GB does not use 5 GB of RAM | End-to-end streaming, never buffer whole bodies |
| Compatibility | Works with `aws s3`, the official SDK, and rclone | Tests run against real clients |
| Security | No request without a valid signature reaches data | Authentication is a mandatory layer: SigV4 is verified before routing and before the body is read; the server refuses to start without credentials, and anonymous access needs an explicit, logged `--allow-anonymous` (ADR-0006) |
| Observability | Operators know what happens without logging into the VM | Structured logs and metrics from day one |

## 4. Constraints

- Language: Rust.
- Deployment: OpenStack VMs, most likely on Cinder volumes.
- Team: one developer who is learning; simplicity wins over elegance.
- The client has PostgreSQL on a VM, but the service will not depend on it: storage
  must not need another VM to work (see ADR-0002).

### Storage backing options

| Option | Durability provided by | Trade-off |
|---|---|---|
| A. Single node on a Ceph-backed Cinder volume | Ceph (3 replicas) | Simple and safe; higher write latency |
| B. Several VMs on local hypervisor disks | s3-vnrt replication or erasure coding | Fastest; we own durability; needs anti-affinity |
| C. Hybrid: metadata and cold data on Ceph, hot data on local disks | Both | Best balance; enables storage classes and tiering |

Start with A. The storage traits (ADR-0001) let the project grow to C without
rewriting the core. Never stack redundancy: replicating 3x on top of Ceph's 3x
stores 9 copies.

## 5. Stack

| Need | Choice | Reason |
|---|---|---|
| Async runtime | tokio | Standard; many concurrent connections with few threads |
| HTTP | hyper, no framework | S3 routing is unusual and streaming must stay visible (ADR-0004) |
| XML | quick-xml + serde | The S3 API speaks XML |
| Metadata | redb | Embedded, pure Rust, ACID, ordered B-tree for prefix listing (ADR-0002) |
| Crypto | hmac, sha2, md-5 | SigV4 and ETags |
| Checksums | crc32c, crc64nvme | Current SDKs send them by default |
| Observability | tracing + metrics (Prometheus exporter) | Per-request context and metrics |
| Config / CLI | clap + toml + serde | Simple |
| Errors | thiserror in libraries, anyhow in the binary | Typed errors where they matter |
| Tests | aws-sdk-s3 as client, proptest, ceph s3-tests | Test against real clients, not our own interpretation |

Crate versions are pinned when the workspace is created.

## 6. Architecture

The service follows a hexagonal (ports and adapters) architecture (ADR-0001).

The domain crate `vnrt-core` knows nothing about HTTP, XML, redb, or the filesystem.
It declares what it needs through traits (`MetadataStore`, `BlobStore`). Adapter crates
implement those traits. Dependencies always point inward: adapters depend on the core,
never the opposite.

Benefits:

- The core is testable in memory, without a server or a disk.
- Storage backends can change (`LocalFs`, then `Replicated`, then `Tiered`) without
  touching domain logic.
- The compiler enforces boundaries because each layer is its own crate.

### Write path (`PUT`)

1. `vnrt-http` receives the request; `vnrt-auth` verifies the signature and the
   credential scope before anything else runs, and before a single body byte is read.
2. `vnrt-s3` translates it into `PutObject { bucket, key, metadata, body: stream }`.
3. The handler checks the bucket exists, parses the integrity headers, and refuses an
   oversized `Content-Length` — all before consuming the body.
4. `BlobStore` streams the body into a temporary file while computing MD5, SHA-256
   and CRC32C in the same pass, then calls `fsync`, renames the file to its final
   path, and calls `fsync` on the parent directory.
5. The digests are checked against `Content-MD5`, `x-amz-checksum-crc32c` and
   `x-amz-content-sha256`. A mismatch deletes the fresh blob and refuses the write.
6. `MetadataStore` points `bucket/key` at the new blob in one transaction.
7. Only then does the service respond `200 OK`.

Data is written before metadata (ADR-0003). A crash between steps 4 and 6 leaves an
orphan blob, which garbage collection removes. The reverse order would leave metadata
pointing at a missing file, which is corruption. Garbage is always preferred over
corruption.

Steps 3 and 5 are why a rejected upload costs no metadata write and no surviving
blob, while an existing object under the same key stays untouched.

## 7. Modules

Cargo workspace:

| Crate | Responsibility | Depends on |
|---|---|---|
| `vnrt-core` | Domain types, rules, digest pass, storage ports | nothing in the project |
| `vnrt-meta` | `MetadataStore` on redb: ordered `(bucket, key)` index | core |
| `vnrt-blob` | `BlobStore` on the filesystem: sharded, durable, atomic | core |
| `vnrt-s3` | Protocol: errors and XML, `Range` parsing, listing parameters, checksum headers | core |
| `vnrt-auth` | SigV4: canonical request, signing key, header and presigned verification | core (crypto only) |
| `vnrt-http` | hyper server, router, auth step, handlers, streaming body adapters | s3, auth, core |
| `vnrt-server` | Binary: clap configuration, limits, wiring, startup checks | all |

Seven crates is the ceiling for phase 1. Later phases add `vnrt-tenant`, `vnrt-admin`,
`vnrt-cluster`, and `vnrt-events` only when needed.

### Where each concern lives

| Concern | File |
|---|---|
| Routing, connection cap, header timeout | `crates/vnrt-http/src/lib.rs`, `router.rs` |
| Authentication step | `crates/vnrt-http/src/auth.rs` |
| Operations, headers, digests | `crates/vnrt-http/src/handlers.rs` |
| Listing scan and delimiter roll-up | `crates/vnrt-http/src/listing.rs` |
| Body streaming adapters | `crates/vnrt-http/src/body.rs` |
| SigV4 algorithm | `crates/vnrt-auth/src/{canonical,crypto,verify,sign}.rs` |
| Error codes and XML | `crates/vnrt-s3/src/error.rs`, `xml.rs` |
| Listing XML and cursors | `crates/vnrt-s3/src/list.rs` |
| Durable blob writes | `crates/vnrt-blob/src/lib.rs` |
| Ordered metadata index | `crates/vnrt-meta/src/lib.rs` |
| Ports and value types | `crates/vnrt-core/src/{store,model,digest}.rs` |

## 8. Data model

### Metadata tables (redb)

```
buckets:       name -> { created_at, owner, versioning, ... }
objects:       (bucket, key) -> { version_id, size, etag, content_type,
                                  user_metadata, checksum, blob_id, modified_at }
uploads:       upload_id -> { bucket, key, initiated_at, metadata }
upload_parts:  (upload_id, part_number) -> { size, etag, blob_id }
```

The ordered `(bucket, key)` key makes `ListObjectsV2` with a prefix a range scan on
the B-tree.

### On-disk layout

```
data/blobs/ab/cd/<blob-id>   two sharding levels keep each directory small
data/tmp/<blob-id>.part      in-flight writes, swept on startup
data/meta.redb
```

Writing a blob is: stream into `tmp/`, `fsync` the file, rename it into `blobs/`,
`fsync` the directory that now holds it. Only then is the metadata written, so a
crash can leave an orphan blob but never an object pointing at missing bytes.

## 9. Known risks and open gaps

- **Streaming SigV4 (open).** SDKs send `aws-chunked` bodies with a signature per
  chunk and, by default today, checksum trailers at the end of the body. This server
  answers `501` for those today, so a modern SDK cannot upload yet even though header
  signatures already interop with `curl` and an independent implementation.
- **ETag semantics.** A simple `PUT` uses the MD5 of the object. Multipart uses
  `md5(concatenated part MD5s)-N`. Clients verify it.
- **No TLS.** The server speaks plain HTTP and expects to sit behind a proxy that
  terminates TLS. Anything on the network path before that proxy can read credentials.
- **No authorization.** A valid signature proves who signed, not what they may touch:
  any configured credential reaches every bucket. Isolation is phase 3.
- **Orphan blobs (open).** Overwrites and failed metadata writes leave blobs with no
  metadata. They are reclaimed by the garbage collector, which is phase 2, so until
  then they occupy disk that the API cannot free.
- **HEAD reads metadata only**, so a blob removed outside the API keeps answering
  `200` on `HEAD` while `GET` returns `500`. Reading the blob on every `HEAD` would
  cost an open per request; phase 2 observability catches the inconsistency instead.
- **Scope creep.** Many features are planned. Phases are strict: a phase starts only
  after the previous one meets its done criteria.

## 10. Verification status

The behaviour described here is backed by 157 automated tests, `clippy -D warnings`,
and two independent SigV4 implementations (`curl --aws-sigv4` and a from-spec Python
signer) accepting this server's responses. Claims in this document without that kind
of evidence are marked as gaps above.
- **Real durability.** `fsync` the file and also the parent directory after `rename`.
- **Scope creep.** Many features are planned. Phases are strict: a phase starts only
  after the previous one meets its done criteria.
