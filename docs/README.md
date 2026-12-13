# s3-vnrt documentation

s3-vnrt is an S3-compatible object storage service written in Rust. It is a learning
project designed to run as a real service on a client's private OpenStack cloud.

## Reading order

1. [Design overview](design/overview.md): problem, scope, requirements, stack,
   architecture, write path, modules, data model, known gaps.
2. [HTTP API reference](reference/http-api.md): what the server answers **today**,
   operation by operation, with headers, error codes and limits.
3. [Phases](phases.md): the plan, and the status of each phase with the evidence that
   justifies it.
4. [Architecture Decision Records](adr/): why each key decision was made.

If you want to know whether something exists, read the API reference. If you want to
know whether it is proven, read the status table in [phases.md](phases.md). A feature
that appears in the design but not in the API reference is a plan, not behaviour.

## Architecture Decision Records

| ADR | Title | Status |
|---|---|---|
| [0001](adr/0001-hexagonal-architecture.md) | Hexagonal architecture with storage traits | Accepted |
| [0002](adr/0002-redb-metadata-store.md) | redb as the metadata store | Accepted |
| [0003](adr/0003-data-before-metadata-write-order.md) | Write data before metadata, collect orphans | Accepted |
| [0004](adr/0004-hyper-without-web-framework.md) | hyper without a web framework | Accepted |
| [0005](adr/0005-path-style-addressing-first.md) | Path-style addressing first, virtual-host optional | Accepted |
| [0006](adr/0006-sigv4-authentication-modes.md) | SigV4 authentication modes and the anonymous opt-out | Accepted |
| [0007](adr/0007-listing-cursors.md) | Listing cursors and delimiter roll-up | Accepted |
| [0008](adr/0008-versioning-by-default.md) | Versioning enabled by default | Accepted |
| [0009](adr/0009-tls-terminated-by-proxy.md) | TLS terminated by a proxy in front | Accepted |
| [0010](adr/0010-credentials-file.md) | Credentials in a file, reloaded on SIGHUP | Superseded by 0011 |
| [0011](adr/0011-credentials-encrypted-at-rest.md) | Credentials encrypted at rest, not hashed | Accepted |

## Task records

`odd/tasks/` holds one document per work unit: the specs it must satisfy, the tasks it
was split into, and a log of what was decided or discovered while doing it. They are
the audit trail behind the commits.

## How to add an ADR

Copy the structure of an existing ADR (Context, Decision, Alternatives, Consequences),
number it sequentially, and add it to the table above. ADRs are never edited to change
a decision: a new ADR supersedes the old one and both statuses are updated.
