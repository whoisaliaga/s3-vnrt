# ADR-0001: Hexagonal architecture with storage traits

Status: Accepted

## Context

The storage backend will change over the project's life: a single local filesystem
first, then replication across VMs, then tiering between local disks and Ceph. The
domain rules (buckets, objects, multipart) must not change when it does, and must be
testable without a server or a disk.

## Decision

Use ports and adapters. `vnrt-core` defines the domain and the traits
`MetadataStore` and `BlobStore`. Adapter crates (`vnrt-meta`, `vnrt-blob`, and later
`Replicated` and `Tiered` backends) implement them. `vnrt-server` wires the chosen
adapters at startup. Each layer is a separate crate so the compiler enforces the
dependency direction.

## Alternatives

- Single crate with modules: faster to start, but boundaries depend on discipline.
- Layered architecture with direct calls to redb and the filesystem: simpler, but
  every backend change touches domain code.

## Consequences

- The core is unit-testable with in-memory adapters.
- Backends are swappable without rewriting domain logic.
- More crates and some trait boilerplate; capped at seven crates in phase 1.
