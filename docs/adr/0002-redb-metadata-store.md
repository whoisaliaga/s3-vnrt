# ADR-0002: redb as the metadata store

Status: Accepted

## Context

Metadata needs ACID transactions (read-after-write consistency), ordered keys for
prefix listing, and must not add an external dependency that can fail independently.

## Decision

Use redb, an embedded pure-Rust key-value store with ACID transactions and an ordered
B-tree, behind the `MetadataStore` trait.

## Alternatives

- fjall (LSM tree): higher write throughput, more complex compaction behavior.
  Reconsider if metadata writes become the bottleneck.
- PostgreSQL on the client's existing VM: familiar and queryable, but adds a network
  hop and a second machine that can take the service down.
- RocksDB: proven, but a C++ dependency with a heavier build.

## Consequences

- No external process to operate for metadata.
- Single-writer model is enough for one node; distribution (phase 5) needs a
  replicated metadata design.
- Switching engines later only requires a new `MetadataStore` adapter.
